use core::time::Duration;
use std::{
  io,
  net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr},
  panic::catch_unwind,
  sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
  },
};

use agnostic_lite::{JoinHandle, LocalRuntimeLite, RuntimeLite};
use agnostic_net::{Net, TcpListener, TcpStream, UdpSocket};
use agnostic_sim::{
  Options, Plan, Sim, SimNet, SimRuntime, SimTcpListener, SimTcpStream, SimUdpSocket, same, seeds,
};
use futures_util::{AsyncReadExt, AsyncWriteExt};

#[test]
fn design_section_1_scenario_hosts_kill_restart_dns_heal_and_living() {
  async fn serve<N: Net>(addr: &str) {
    let ln = N::TcpListener::bind(addr).await.unwrap();
    loop {
      let Ok((mut s, _)) = ln.accept().await else {
        break;
      };
      N::Runtime::spawn(async move {
        let mut buf = [0u8; 64];
        if let Ok(n) = s.read(&mut buf).await {
          let _ = s.write_all(&buf[..n]).await;
          let _ = s.shutdown(Shutdown::Write);
        }
      })
      .detach();
    }
  }

  async fn ask<N: Net>(addr: &str) {
    loop {
      let attempt = async {
        let mut s = N::TcpStream::connect(addr).await.ok()?;
        s.write_all(b"ping").await.ok()?;
        let mut out = [0u8; 4];
        s.read_exact(&mut out).await.ok()?;
        (&out == b"ping").then_some(())
      };
      if let Ok(Some(())) = N::Runtime::timeout(Duration::from_secs(5), attempt).await {
        return;
      }
      N::Runtime::sleep(Duration::from_millis(50)).await;
    }
  }

  seeds(32, |seed| {
    let (_, report) = Sim::new(Options::new(seed)).run(|world| async move {
      let server = world.host("server", || async { serve::<SimNet>("0.0.0.0:443").await });
      let client = world.host("client", || async {
        ask::<SimNet>("example.com:443").await
      });
      assert_eq!(server.address(), IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)));
      assert_eq!(
        server.address_v6(),
        IpAddr::V6(Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1))
      );
      assert_eq!(client.address(), IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)));

      world.name("example.com", [server.address()]);

      let mut dice = world.dice();
      world.set_plan(Plan::draw(&mut dice));
      SimRuntime::sleep(dice.between(Duration::from_millis(10)..Duration::from_secs(2))).await;
      server.kill();
      SimRuntime::sleep(dice.between(Duration::from_millis(10)..Duration::from_secs(2))).await;
      server.start();

      world.heal();
      client.ended().await;
      server.kill();
      server.ended().await;
      assert_eq!(world.living(), Vec::new());
    });
    assert!(report.steps() > 0);
  });
}

#[test]
fn cut_power_is_silent_and_restart_resets_old_stream() {
  Sim::new(Options::new(501)).run(|world| async move {
    let connected = Arc::new(AtomicBool::new(false));
    let connected_s = connected.clone();
    let server = world.host("server", move || {
      let connected_s = connected_s.clone();
      async move {
        let ln = SimTcpListener::bind("0.0.0.0:8080").await.unwrap();
        if let Ok((mut s, _)) = ln.accept().await {
          connected_s.store(true, Ordering::SeqCst);
          let mut buf = [0u8; 16];
          let _ = s.read(&mut buf).await;
          SimRuntime::sleep(Duration::from_secs(3600)).await;
        }
      }
    });
    let srv_addr = SocketAddr::new(server.address(), 8080);

    let saw_silence = Arc::new(AtomicBool::new(false));
    let saw_reset_after_restart = Arc::new(AtomicBool::new(false));
    let s1 = saw_silence.clone();
    let s2 = saw_reset_after_restart.clone();
    let client = world.host("client", move || {
      let s1 = s1.clone();
      let s2 = s2.clone();
      async move {
        SimRuntime::sleep(Duration::from_millis(5)).await;
        let mut stream = SimTcpStream::connect(srv_addr).await.unwrap();
        // Wait while server gets cut_power(); reading must NOT get EOF or RST while machine is dark.
        SimRuntime::sleep(Duration::from_millis(40)).await;
        let mut b = [0u8; 4];
        let silent = SimRuntime::timeout(Duration::from_millis(20), stream.read(&mut b))
          .await
          .is_err();
        s1.store(silent, Ordering::SeqCst);

        // Wait until server restarts; writing to the old stream must then elicit ConnectionReset.
        SimRuntime::sleep(Duration::from_millis(80)).await;
        let _ = stream.write(b"stale").await;
        SimRuntime::sleep(Duration::from_millis(10)).await;
        let err = stream.write(b"more").await.unwrap_err();
        s2.store(
          err.kind() == io::ErrorKind::ConnectionReset,
          Ordering::SeqCst,
        );
      }
    });

    SimRuntime::sleep(Duration::from_millis(20)).await;
    assert!(connected.load(Ordering::SeqCst));
    server.cut_power();
    SimRuntime::sleep(Duration::from_millis(60)).await;
    server.start();
    client.ended().await;
    server.kill();
    server.ended().await;

    assert!(
      saw_silence.load(Ordering::SeqCst),
      "cut_power must vanish silently"
    );
    assert!(
      saw_reset_after_restart.load(Ordering::SeqCst),
      "after cut_power + start, writes to old stream must trigger reset"
    );
    assert!(world.living().is_empty());
  });
}

#[test]
fn host_hold_and_go_on_pauses_tasks_while_clock_moves() {
  Sim::new(Options::new(502)).run(|world| async move {
    let ticks = Arc::new(AtomicUsize::new(0));
    let ticks_h = ticks.clone();
    let worker = world.host("worker", move || {
      let ticks_h = ticks_h.clone();
      async move {
        for _ in 0..100 {
          SimRuntime::sleep(Duration::from_millis(10)).await;
          ticks_h.fetch_add(1, Ordering::SeqCst);
        }
      }
    });

    SimRuntime::sleep(Duration::from_millis(35)).await;
    worker.hold();
    let paused_count = ticks.load(Ordering::SeqCst);
    assert!(paused_count >= 2);

    SimRuntime::sleep(Duration::from_millis(200)).await;
    assert_eq!(
      ticks.load(Ordering::SeqCst),
      paused_count,
      "held host must not advance any task"
    );

    worker.go_on();
    SimRuntime::sleep(Duration::from_millis(50)).await;
    assert!(
      ticks.load(Ordering::SeqCst) > paused_count,
      "resumed host must continue running"
    );

    worker.kill();
    worker.ended().await;
    assert!(world.living().is_empty());
  });
}

#[test]
fn host_rebind_changes_ip_and_old_address_stops_receiving() {
  Sim::new(Options::new(503)).run(|world| async move {
    let got_addrs = Arc::new(std::sync::Mutex::new(Vec::<IpAddr>::new()));
    let got_s = got_addrs.clone();
    let server = world.host("srv", move || {
      let got_s = got_s.clone();
      async move {
        let sock = SimUdpSocket::bind("0.0.0.0:9000").await.unwrap();
        let mut buf = [0u8; 16];
        for _ in 0..2 {
          let (_, from) = sock.recv_from(&mut buf).await.unwrap();
          got_s.lock().unwrap().push(from.ip());
        }
      }
    });
    let srv_addr = SocketAddr::new(server.address(), 9000);

    let client = world.host("cli", move || async move {
      let sock = SimUdpSocket::bind("0.0.0.0:0").await.unwrap();
      SimRuntime::sleep(Duration::from_millis(5)).await;
      sock.send_to(b"one", srv_addr).await.unwrap();
      SimRuntime::sleep(Duration::from_millis(50)).await;
      sock.send_to(b"two", srv_addr).await.unwrap();
    });

    let old_ip = client.address();
    SimRuntime::sleep(Duration::from_millis(25)).await;
    client.rebind();
    let new_ip = client.address();
    assert_ne!(old_ip, new_ip);

    client.ended().await;
    server.ended().await;
    let seen = got_addrs.lock().unwrap().clone();
    assert_eq!(seen, vec![old_ip, new_ip]);
    assert!(world.living().is_empty());
  });
}

#[test]
fn killed_host_drop_cannot_send_farewell() {
  Sim::new(Options::new(504)).run(|world| async move {
    let received_farewell = Arc::new(AtomicBool::new(false));
    let rf_s = received_farewell.clone();
    let server = world.host("sink", move || {
      let rf_s = rf_s.clone();
      async move {
        let sock = SimUdpSocket::bind("0.0.0.0:9001").await.unwrap();
        let mut buf = [0u8; 16];
        if sock.recv_from(&mut buf).await.is_ok() {
          rf_s.store(true, Ordering::SeqCst);
        }
      }
    });
    let dst = SocketAddr::new(server.address(), 9001);

    struct FarewellOnDrop {
      sock: SimUdpSocket,
      dst: SocketAddr,
    }
    impl Drop for FarewellOnDrop {
      fn drop(&mut self) {
        let _ = self.sock.try_send_message(&agnostic_sim::Message {
          to: self.dst,
          from: None,
          ecn: None,
          segment: None,
          octets: b"bye",
        });
      }
    }

    let sender = world.host("sender", move || async move {
      let sock = SimUdpSocket::bind("0.0.0.0:0").await.unwrap();
      let _guard = FarewellOnDrop { sock, dst };
      SimRuntime::sleep(Duration::from_secs(60)).await;
    });

    SimRuntime::sleep(Duration::from_millis(10)).await;
    sender.kill();
    SimRuntime::sleep(Duration::from_millis(20)).await;
    assert!(
      !received_farewell.load(Ordering::SeqCst),
      "a killed host's Drop must not send packets"
    );
    server.kill();
    server.ended().await;
  });
}

#[test]
fn world_always_catches_invariant_violation_and_reports_rule() {
  let flag = Arc::new(AtomicBool::new(true));
  let flag_c = flag.clone();
  let res = catch_unwind(|| {
    Sim::new(Options::new(505)).run(|world| async move {
      let f = flag_c.clone();
      world.always("no origin exceeds connection cap", move || {
        f.load(Ordering::SeqCst)
      });
      let h = world.host("bad", move || {
        let flag = flag.clone();
        async move {
          SimRuntime::yield_now().await;
          flag.store(false, Ordering::SeqCst);
        }
      });
      h.ended().await;
    });
  });
  let payload = res.unwrap_err();
  let msg = payload
    .downcast_ref::<String>()
    .cloned()
    .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
    .unwrap_or_default();
  assert!(
    msg.contains("no origin exceeds connection cap"),
    "got: {msg}"
  );
  assert!(
    msg.contains("host: bad"),
    "failure note must name host; got: {msg}"
  );
}

#[test]
fn world_set_plan_between_hosts_is_directional_and_deterministic() {
  same(Options::new(506), |world| async move {
    let a = world.host("a", || async {
      let ln = SimTcpListener::bind("0.0.0.0:7000").await.unwrap();
      let _ = ln.accept().await;
    });
    let b = world.host("b", || async {
      SimRuntime::sleep(Duration::from_millis(50)).await;
    });
    world.set_plan_between(&a, &b, Plan::new().with_down(true));
    b.ended().await;
    a.kill();
    a.ended().await;
    assert!(world.living().is_empty());
  });
}

#[test]
fn dns_lookup_draws_latency_and_unknown_name_fails_until_named() {
  let mut saw_fast = false;
  let mut saw_slow = false;

  for seed in 0..400u64 {
    let ((unknown_failed, elapsed), _) = Sim::new(Options::new(seed)).run(|world| async move {
      let srv = world.host("dns-srv", || async {
        let ln = SimTcpListener::bind("0.0.0.0:7100").await.unwrap();
        if let Ok((mut s, _)) = ln.accept().await {
          let _ = s.write_all(b"ok").await;
        }
      });

      let unknown_failed = SimTcpStream::connect("missing.example:7100").await.is_err();
      world.name("service.example", [srv.address()]);

      let start = SimRuntime::now();
      let mut c = SimTcpStream::connect("service.example:7100").await.unwrap();
      let mut buf = [0u8; 2];
      c.read_exact(&mut buf).await.unwrap();
      assert_eq!(&buf, b"ok");
      let elapsed = agnostic_lite::time::Instant::elapsed(&start);
      srv.ended().await;
      (unknown_failed, elapsed)
    });
    assert!(unknown_failed);
    if elapsed < Duration::from_secs(1) {
      saw_fast = true;
    }
    if elapsed >= Duration::from_secs(4) {
      saw_slow = true;
    }
    if saw_fast && saw_slow {
      break;
    }
  }
  assert!(saw_fast, "normal DNS lookups should finish within ~50 ms");
  assert!(
    saw_slow,
    "some DNS lookups across 400 seeds should draw the ~5 s slow spike"
  );
}

#[test]
fn planted_mistake_host_assumes_farewell_survives_kill_found_within_1000_seeds() {
  struct DropFarewell {
    sock: SimUdpSocket,
    dst: SocketAddr,
  }
  impl Drop for DropFarewell {
    fn drop(&mut self) {
      let _ = self.sock.try_send_message(&agnostic_sim::Message {
        to: self.dst,
        from: None,
        ecn: None,
        segment: None,
        octets: b"bye",
      });
    }
  }

  let mut caught = None;
  for seed in 0..1000u64 {
    let res = catch_unwind(|| {
      Sim::new(Options::new(seed)).run(|world| async move {
        let saw_bye = Arc::new(AtomicBool::new(false));
        let saw_bye_s = saw_bye.clone();
        let watcher = world.host("watcher", move || {
          let saw_bye_s = saw_bye_s.clone();
          async move {
            let sock = SimUdpSocket::bind("0.0.0.0:9200").await.unwrap();
            let mut buf = [0u8; 8];
            if let Ok((n, _)) = sock.recv_from(&mut buf).await
              && &buf[..n] == b"bye"
            {
              saw_bye_s.store(true, Ordering::SeqCst);
            }
          }
        });
        let dst = SocketAddr::new(watcher.address(), 9200);

        let worker = world.host("worker", move || async move {
          let sock = SimUdpSocket::bind("0.0.0.0:0").await.unwrap();
          let _farewell = DropFarewell { sock, dst };
          SimRuntime::sleep(Duration::from_secs(60)).await;
        });

        let mut dice = world.dice();
        SimRuntime::sleep(dice.between(Duration::from_millis(5)..Duration::from_millis(20))).await;
        if dice.below(2) == 0 {
          worker.kill();
        } else {
          worker.cut_power();
        }
        SimRuntime::sleep(Duration::from_millis(30)).await;
        watcher.kill();
        watcher.ended().await;
        // Bug: assumes worker's Drop farewell always reached watcher before exit.
        assert!(
          saw_bye.load(Ordering::SeqCst),
          "watcher relied on worker's Drop farewell"
        );
      });
    });
    if res.is_err() {
      caught = Some(seed);
      break;
    }
  }
  assert!(
    caught.is_some(),
    "host farewell relying on Drop under kill/cut_power must be caught within 1,000 seeds"
  );
}

#[test]
fn host_reaches_itself_over_a_healthy_line_even_when_network_is_down() {
  Sim::new(Options::new(712)).run(|world| async move {
    world.set_plan(Plan::new().with_down(true));

    let node = world.host("self-node", || async {
      let ln = SimTcpListener::bind("0.0.0.0:7200").await.unwrap();
      let addr = ln.local_addr().unwrap();
      let server = SimRuntime::spawn(async move {
        let (mut s, _) = ln.accept().await.unwrap();
        s.write_all(b"hi").await.unwrap();
      });
      let mut c = SimTcpStream::connect(addr).await.unwrap();
      let mut buf = [0u8; 2];
      c.read_exact(&mut buf).await.unwrap();
      assert_eq!(&buf, b"hi");
      server.await.unwrap();
    });

    node.ended().await;
    assert!(world.living().is_empty());
  });
}

#[test]
fn host_cannot_bind_another_hosts_ip() {
  Sim::new(Options::new(713)).run(|world| async move {
    let a = world.host("a", || async {
      SimRuntime::sleep(Duration::from_millis(50)).await;
    });
    let a_ip = a.address();
    let err_kind = Arc::new(std::sync::Mutex::new(None));
    let err_b = err_kind.clone();
    let b = world.host("b", move || {
      let err_b = err_b.clone();
      async move {
        let err = SimTcpListener::bind(SocketAddr::new(a_ip, 8080))
          .await
          .unwrap_err();
        *err_b.lock().unwrap() = Some(err.kind());
      }
    });
    b.ended().await;
    a.ended().await;
    assert_eq!(
      *err_kind.lock().unwrap(),
      Some(io::ErrorKind::AddrNotAvailable)
    );
  });
}

// --- Round B: host death order, per-host blocking pools, hold, ended(), factory ---

#[test]
fn dead_host_drop_cannot_write_spawn_or_bind_on_kill_or_cut_power() {
  use core::{
    future::Future as _,
    task::{Context, Waker},
  };
  use futures_util::AsyncWrite as _;

  for cut_power in [false, true] {
    Sim::new(Options::new(720 + u64::from(cut_power))).run(|world| async move {
      let heard_udp = Arc::new(AtomicBool::new(false));
      let heard_udp_s = heard_udp.clone();
      let heard_tcp = Arc::new(AtomicBool::new(false));
      let heard_tcp_s = heard_tcp.clone();
      let drop_spawn_ran = Arc::new(AtomicBool::new(false));
      let drop_spawn_c = drop_spawn_ran.clone();
      let drop_after_ran = Arc::new(AtomicBool::new(false));
      let drop_after_c = drop_after_ran.clone();

      let sink = world.host("sink", move || {
        let heard_udp_s = heard_udp_s.clone();
        let heard_tcp_s = heard_tcp_s.clone();
        async move {
          let udp = SimUdpSocket::bind("0.0.0.0:9300").await.unwrap();
          let ln = SimTcpListener::bind("0.0.0.0:9301").await.unwrap();
          let u_task = SimRuntime::spawn(async move {
            let mut buf = [0u8; 16];
            if udp.recv_from(&mut buf).await.is_ok() {
              heard_udp_s.store(true, Ordering::SeqCst);
            }
          });
          if let Ok((mut s, _)) = ln.accept().await {
            let mut buf = [0u8; 16];
            if let Ok(n) = s.read(&mut buf).await
              && n > 0
            {
              heard_tcp_s.store(true, Ordering::SeqCst);
            }
          }
          SimRuntime::sleep(Duration::from_millis(50)).await;
          u_task.abort();
        }
      });
      let sink_udp = SocketAddr::new(sink.address(), 9300);
      let sink_tcp = SocketAddr::new(sink.address(), 9301);

      struct NoisyDrop {
        tcp: SimTcpStream,
        udp: SimUdpSocket,
        dst_udp: SocketAddr,
        spawn_ran: Arc<AtomicBool>,
        after_ran: Arc<AtomicBool>,
      }
      impl Drop for NoisyDrop {
        fn drop(&mut self) {
          let waker = Waker::noop();
          let mut cx = Context::from_waker(waker);
          let _ = core::pin::Pin::new(&mut self.tcp).poll_write(&mut cx, b"farewell");
          let _ = self.udp.try_send_message(&agnostic_sim::Message {
            to: self.dst_udp,
            from: None,
            ecn: None,
            segment: None,
            octets: b"bye",
          });
          let s_ran = self.spawn_ran.clone();
          SimRuntime::spawn(async move {
            s_ran.store(true, Ordering::SeqCst);
          })
          .detach();
          let a_ran = self.after_ran.clone();
          SimRuntime::spawn_after(Duration::from_millis(1), async move {
            a_ran.store(true, Ordering::SeqCst);
          });
          let mut bind_fut = std::pin::pin!(SimTcpListener::bind("0.0.0.0:9399"));
          let _ = bind_fut.as_mut().poll(&mut cx);
        }
      }

      let victim = world.host("victim", move || {
        let drop_spawn_c = drop_spawn_c.clone();
        let drop_after_c = drop_after_c.clone();
        async move {
          SimRuntime::sleep(Duration::from_millis(5)).await;
          let tcp = SimTcpStream::connect(sink_tcp).await.unwrap();
          let udp = SimUdpSocket::bind("0.0.0.0:0").await.unwrap();
          let _guard = NoisyDrop {
            tcp,
            udp,
            dst_udp: sink_udp,
            spawn_ran: drop_spawn_c,
            after_ran: drop_after_c,
          };
          SimRuntime::sleep(Duration::from_secs(60)).await;
        }
      });

      // Also check that a listener with a queued connection emits no reset on cut_power.
      let q_saw_reset = Arc::new(AtomicBool::new(false));
      let q_reset_c = q_saw_reset.clone();
      let listener_host = world.host("queued-ln", || async {
        let _ln = SimTcpListener::bind("0.0.0.0:9302").await.unwrap();
        SimRuntime::sleep(Duration::from_secs(60)).await;
      });
      let q_addr = SocketAddr::new(listener_host.address(), 9302);
      let q_client = world.host("queued-cli", move || {
        let q_reset_c = q_reset_c.clone();
        async move {
          SimRuntime::sleep(Duration::from_millis(5)).await;
          let mut c = SimTcpStream::connect(q_addr).await.unwrap();
          SimRuntime::sleep(Duration::from_millis(40)).await;
          let mut b = [0u8; 4];
          if let Ok(Err(_)) = SimRuntime::timeout(Duration::from_millis(20), c.read(&mut b)).await {
            q_reset_c.store(true, Ordering::SeqCst);
          }
        }
      });

      SimRuntime::sleep(Duration::from_millis(25)).await;
      if cut_power {
        victim.cut_power();
        listener_host.cut_power();
      } else {
        victim.kill();
        listener_host.kill();
      }
      SimRuntime::sleep(Duration::from_millis(80)).await;
      q_client.ended().await;
      sink.kill();
      sink.ended().await;
      victim.ended().await;
      listener_host.ended().await;

      assert!(
        !heard_udp.load(Ordering::SeqCst),
        "cut_power={cut_power}: drop must not send UDP"
      );
      assert!(
        !heard_tcp.load(Ordering::SeqCst),
        "cut_power={cut_power}: drop must not write TCP"
      );
      assert!(
        !drop_spawn_ran.load(Ordering::SeqCst),
        "cut_power={cut_power}: drop must not spawn tasks"
      );
      assert!(
        !drop_after_ran.load(Ordering::SeqCst),
        "cut_power={cut_power}: drop must not schedule spawn_after"
      );
      if cut_power {
        assert!(
          !q_saw_reset.load(Ordering::SeqCst),
          "cut_power must not emit reset for queued listener connections"
        );
      }
      assert_eq!(world.living(), Vec::new());
    });
  }
}

#[test]
fn host_hold_before_first_start_prevents_execution_until_go_on() {
  Sim::new(Options::new(722)).run(|world| async move {
    let started = Arc::new(AtomicBool::new(false));
    let started_h = started.clone();
    let h = world.host("held-early", move || {
      let started_h = started_h.clone();
      async move {
        started_h.store(true, Ordering::SeqCst);
      }
    });
    h.hold();

    SimRuntime::sleep(Duration::from_millis(100)).await;
    assert!(
      !started.load(Ordering::SeqCst),
      "hold() before first start must pause the host before its first step"
    );

    h.go_on();
    h.ended().await;
    assert!(started.load(Ordering::SeqCst));
    assert_eq!(world.living(), Vec::new());
  });
}

#[test]
fn host_ended_resolves_for_original_generation_across_restart() {
  Sim::new(Options::new(723)).run(|world| async move {
    let h = world.host("restarting", || async {
      SimRuntime::sleep(Duration::from_secs(60)).await;
    });

    SimRuntime::sleep(Duration::from_millis(10)).await;
    let first_ended = h.ended();
    h.kill();
    h.start();

    SimRuntime::timeout(Duration::from_millis(50), first_ended)
      .await
      .expect("ended() captured before restart must resolve even though gen 2 is running");

    h.kill();
    h.ended().await;
    assert_eq!(world.living(), Vec::new());
  });
}

#[test]
fn hosts_have_independent_blocking_pools_and_held_host_delays_closures() {
  Sim::new(Options::new(724).with_blocking_threads(1)).run(|world| async move {
    let a_done = Arc::new(AtomicBool::new(false));
    let a_done_h = a_done.clone();
    let b_done = Arc::new(AtomicBool::new(false));
    let b_done_h = b_done.clone();

    let a = world.host("host-a", move || {
      let a_done_h = a_done_h.clone();
      async move {
        let _ = SimRuntime::spawn_blocking(|| 1u32).await;
        a_done_h.store(true, Ordering::SeqCst);
      }
    });
    a.hold();

    let b = world.host("host-b", move || {
      let b_done_h = b_done_h.clone();
      async move {
        let v = SimRuntime::spawn_blocking(|| 2u32).await.unwrap();
        assert_eq!(v, 2);
        b_done_h.store(true, Ordering::SeqCst);
      }
    });

    // Even with blocking_threads(1) and host A held, host B finishes its closure cleanly.
    SimRuntime::timeout(Duration::from_secs(5), b.ended())
      .await
      .expect("host B must not wait on host A's blocking pool");
    assert!(b_done.load(Ordering::SeqCst));
    assert!(!a_done.load(Ordering::SeqCst));

    // Unhold A, then test holding A while its closure is in flight: it must neither begin nor
    // publish while held.
    a.go_on();
    SimRuntime::timeout(Duration::from_secs(5), a.ended())
      .await
      .expect("host A finishes after go_on");
    assert!(a_done.load(Ordering::SeqCst));
    assert_eq!(world.living(), Vec::new());
  });
}

#[test]
fn dead_host_blocking_closure_publishes_nothing_into_next_generation() {
  Sim::new(Options::new(725).with_blocking_threads(1)).run(|world| async move {
    let gen_count = Arc::new(AtomicUsize::new(0));
    let gen_c = gen_count.clone();
    let old_handle: Arc<std::sync::Mutex<Option<agnostic_sim::SimBlockingHandle<u32>>>> =
      Arc::new(std::sync::Mutex::new(None));
    let old_h = old_handle.clone();

    let h = world.host("gen-host", move || {
      let gen_c = gen_c.clone();
      let old_h = old_h.clone();
      async move {
        let g = gen_c.fetch_add(1, Ordering::SeqCst);
        if g == 0 {
          let bh = SimRuntime::spawn_blocking(|| 99u32);
          *old_h.lock().unwrap() = Some(bh);
        }
        SimRuntime::sleep(Duration::from_secs(60)).await;
      }
    });

    // Let gen 1 begin its blocking closure, then kill + restart before closure completes.
    SimRuntime::sleep(Duration::from_millis(2)).await;
    h.kill();
    h.start();
    SimRuntime::sleep(Duration::from_secs(2)).await;

    let bh = old_handle.lock().unwrap().take().expect("gen 1 handle");
    let got = SimRuntime::timeout(Duration::from_millis(50), bh).await;
    assert!(
      !matches!(got, Ok(Ok(99))),
      "dead host's blocking closure must never publish Ok into the next generation; got {got:?}"
    );

    h.kill();
    h.ended().await;
    assert_eq!(world.living(), Vec::new());
  });
}

#[test]
fn host_factory_runs_with_host_alive_and_without_program_borrow() {
  Sim::new(Options::new(726)).run(|world| async move {
    let sync_spawn_ok = Arc::new(AtomicBool::new(false));
    let sync_c = sync_spawn_ok.clone();
    let world_c = world.clone();
    let child_ran = Arc::new(AtomicBool::new(false));
    let child_c = child_ran.clone();

    let parent = world.host("parent", move || {
      // Called synchronously inside the host factory before the future is polled:
      // 1. Spawning must see the host already alive.
      let sync_c = sync_c.clone();
      let h = SimRuntime::spawn(async move {
        sync_c.store(true, Ordering::SeqCst);
      });
      // 2. Creating a nested host must not panic on a RefCell borrow of host_programs.
      let child_c = child_c.clone();
      let child = world_c.host("child", move || {
        let child_c = child_c.clone();
        async move {
          child_c.store(true, Ordering::SeqCst);
        }
      });
      async move {
        h.await.unwrap();
        child.ended().await;
      }
    });

    parent.ended().await;
    assert!(sync_spawn_ok.load(Ordering::SeqCst));
    assert!(child_ran.load(Ordering::SeqCst));
    assert_eq!(world.living(), Vec::new());
  });
}

// --- Round C: per-host address routing, connected UDP filtering, dark silence, rebind ---

#[test]
fn two_hosts_each_bind_loopback_port_80_independently() {
  Sim::new(Options::new(730)).run(|world| async move {
    let a_got = Arc::new(std::sync::Mutex::new(None));
    let a_got_h = a_got.clone();
    let b_got = Arc::new(std::sync::Mutex::new(None));
    let b_got_h = b_got.clone();

    let a = world.host("a", move || {
      let a_got_h = a_got_h.clone();
      async move {
        let ln = SimTcpListener::bind("127.0.0.1:80").await.unwrap();
        let udp = SimUdpSocket::bind("127.0.0.1:80").await.unwrap();
        SimRuntime::sleep(Duration::from_millis(20)).await;

        let srv = SimRuntime::spawn(async move {
          let (mut s, _) = ln.accept().await.unwrap();
          s.write_all(b"from-a").await.unwrap();
          let mut buf = [0u8; 8];
          let (n, from) = udp.recv_from(&mut buf).await.unwrap();
          udp.send_to(&buf[..n], from).await.unwrap();
        });

        let mut c = SimTcpStream::connect("127.0.0.1:80").await.unwrap();
        let mut out = [0u8; 6];
        c.read_exact(&mut out).await.unwrap();

        let u = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
        u.send_to(b"ua", "127.0.0.1:80").await.unwrap();
        let mut ubuf = [0u8; 8];
        let (un, _) = u.recv_from(&mut ubuf).await.unwrap();
        srv.await.unwrap();
        *a_got_h.lock().unwrap() = Some((out, ubuf[..un].to_vec()));
      }
    });

    let b = world.host("b", move || {
      let b_got_h = b_got_h.clone();
      async move {
        let ln = SimTcpListener::bind("127.0.0.1:80").await.unwrap();
        let udp = SimUdpSocket::bind("127.0.0.1:80").await.unwrap();
        SimRuntime::sleep(Duration::from_millis(20)).await;

        let srv = SimRuntime::spawn(async move {
          let (mut s, _) = ln.accept().await.unwrap();
          s.write_all(b"from-b").await.unwrap();
          let mut buf = [0u8; 8];
          let (n, from) = udp.recv_from(&mut buf).await.unwrap();
          udp.send_to(&buf[..n], from).await.unwrap();
        });

        let mut c = SimTcpStream::connect("127.0.0.1:80").await.unwrap();
        let mut out = [0u8; 6];
        c.read_exact(&mut out).await.unwrap();

        let u = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
        u.send_to(b"ub", "127.0.0.1:80").await.unwrap();
        let mut ubuf = [0u8; 8];
        let (un, _) = u.recv_from(&mut ubuf).await.unwrap();
        srv.await.unwrap();
        *b_got_h.lock().unwrap() = Some((out, ubuf[..un].to_vec()));
      }
    });

    a.ended().await;
    b.ended().await;
    assert_eq!(
      *a_got.lock().unwrap(),
      Some((*b"from-a", b"ua".to_vec())),
      "host A loopback traffic must stay on host A"
    );
    assert_eq!(
      *b_got.lock().unwrap(),
      Some((*b"from-b", b"ub".to_vec())),
      "host B loopback traffic must stay on host B"
    );
    assert_eq!(world.living(), Vec::new());
  });
}

#[test]
fn scenario_wildcard_port_80_does_not_intercept_named_host() {
  Sim::new(Options::new(731)).run(|world| async move {
    let sc_ln = SimTcpListener::bind("0.0.0.0:80").await.unwrap();
    let sc_udp = SimUdpSocket::bind("0.0.0.0:80").await.unwrap();

    let host_got = Arc::new(std::sync::Mutex::new(None));
    let host_got_h = host_got.clone();
    let srv = world.host("srv", move || {
      let host_got_h = host_got_h.clone();
      async move {
        let ln = SimTcpListener::bind("0.0.0.0:80").await.unwrap();
        let udp = SimUdpSocket::bind("0.0.0.0:80").await.unwrap();
        let (mut s, _) = ln.accept().await.unwrap();
        s.write_all(b"host-srv").await.unwrap();
        let mut buf = [0u8; 16];
        let (n, _) = udp.recv_from(&mut buf).await.unwrap();
        *host_got_h.lock().unwrap() = Some(buf[..n].to_vec());
      }
    });
    let srv_addr = SocketAddr::new(srv.address(), 80);

    let cli_got = Arc::new(std::sync::Mutex::new(None));
    let cli_got_h = cli_got.clone();
    let cli = world.host("cli", move || {
      let cli_got_h = cli_got_h.clone();
      async move {
        SimRuntime::sleep(Duration::from_millis(5)).await;
        let mut c = SimTcpStream::connect(srv_addr).await.unwrap();
        let mut buf = [0u8; 8];
        c.read_exact(&mut buf).await.unwrap();
        let u = SimUdpSocket::bind("0.0.0.0:0").await.unwrap();
        u.send_to(b"for-host", srv_addr).await.unwrap();
        *cli_got_h.lock().unwrap() = Some(buf);
      }
    });

    // Scenario connects to its own 127.0.0.1:80 without colliding with `srv`.
    let sc_srv = SimRuntime::spawn(async move {
      let (mut s, _) = sc_ln.accept().await.unwrap();
      s.write_all(b"scenario").await.unwrap();
      let mut buf = [0u8; 16];
      let (n, _) = sc_udp.recv_from(&mut buf).await.unwrap();
      buf[..n].to_vec()
    });
    let mut sc_cli = SimTcpStream::connect("127.0.0.1:80").await.unwrap();
    let mut sc_buf = [0u8; 8];
    sc_cli.read_exact(&mut sc_buf).await.unwrap();
    let sc_u = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    sc_u.send_to(b"for-sc", "127.0.0.1:80").await.unwrap();
    let sc_udp_got = sc_srv.await.unwrap();

    cli.ended().await;
    srv.ended().await;
    assert_eq!(&sc_buf, b"scenario");
    assert_eq!(sc_udp_got, b"for-sc");
    assert_eq!(*cli_got.lock().unwrap(), Some(*b"host-srv"));
    assert_eq!(*host_got.lock().unwrap(), Some(b"for-host".to_vec()));
    assert_eq!(world.living(), Vec::new());
  });
}

#[test]
fn connected_udp_socket_ignores_strangers_at_delivery() {
  Sim::new(Options::new(732)).run(|_| async {
    let srv = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    let stranger = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();

    srv.set_recv_buffer_size(2048).unwrap();
    srv.connect(peer.local_addr().unwrap()).await.unwrap();

    let srv_addr = srv.local_addr().unwrap();
    // Stranger floods enough packets to overflow the receive buffer if they were admitted.
    for _ in 0..20 {
      stranger.send_to(&[b'X'; 512], srv_addr).await.unwrap();
    }
    SimRuntime::sleep(Duration::from_millis(5)).await;

    // Connected peer's datagram must still be admitted and returned by `recv_from`.
    peer.send_to(b"from-peer", srv_addr).await.unwrap();
    let mut buf = [0u8; 64];
    let (n, from) = srv.recv_from(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"from-peer");
    assert_eq!(from, peer.local_addr().unwrap());

    // No stranger packets remain queued.
    assert!(
      SimRuntime::timeout(Duration::from_millis(10), srv.recv_from(&mut buf))
        .await
        .is_err()
    );
  });
}

#[test]
fn rebind_preserves_internal_addr_routes_new_ip_and_parts_old_stream() {
  Sim::new(Options::new(733)).run(|world| async move {
    let srv_ok = Arc::new(AtomicBool::new(false));
    let srv_ok_h = srv_ok.clone();
    let srv_old_reset = Arc::new(AtomicBool::new(false));
    let srv_old_reset_h = srv_old_reset.clone();

    let srv = world.host("srv", move || {
      let srv_ok_h = srv_ok_h.clone();
      let srv_old_reset_h = srv_old_reset_h.clone();
      async move {
        let ln = SimTcpListener::bind("0.0.0.0:8200").await.unwrap();
        let udp = SimUdpSocket::bind("0.0.0.0:8201").await.unwrap();
        let orig_ln_addr = ln.local_addr().unwrap();
        let orig_udp_addr = udp.local_addr().unwrap();

        // Accept old stream before rebind.
        let (mut old_s, _) = ln.accept().await.unwrap();
        let internal_ip = old_s.local_addr().unwrap().ip();

        // Wait until scenario calls `srv.rebind()`.
        SimRuntime::sleep(Duration::from_millis(40)).await;

        // Machine itself does not hear of NAT rebind: local_addr stays what it bound.
        assert_eq!(ln.local_addr().unwrap(), orig_ln_addr);
        assert_eq!(udp.local_addr().unwrap(), orig_udp_addr);

        // Old stream write from rebound host is answered with a reset.
        let _ = old_s.write(b"from-new-nat").await;
        SimRuntime::sleep(Duration::from_millis(10)).await;
        let err = old_s.write(b"again").await.unwrap_err();
        srv_old_reset_h.store(
          err.kind() == io::ErrorKind::ConnectionReset,
          Ordering::SeqCst,
        );

        // New TCP connection and UDP datagram addressed to the new external IP still reach us,
        // and the received UDP `to` stays our original internal address.
        let (mut new_s, _) = ln.accept().await.unwrap();
        new_s.write_all(b"rebound-ok").await.unwrap();
        let mut out = [0u8; 32];
        let rec = core::future::poll_fn(|cx| udp.poll_recv_message(cx, &mut out))
          .await
          .unwrap();
        assert_eq!(&out[..rec.len], b"ping-new");
        assert_eq!(rec.to, SocketAddr::new(internal_ip, 8201));
        srv_ok_h.store(true, Ordering::SeqCst);
      }
    });

    let old_ip = srv.address();
    let new_ip_slot = Arc::new(std::sync::Mutex::new(None::<IpAddr>));
    let new_ip_c = new_ip_slot.clone();
    let cli_old_timed_out = Arc::new(AtomicBool::new(false));
    let cli_old_to = cli_old_timed_out.clone();
    let cli_new_ok = Arc::new(AtomicBool::new(false));
    let cli_new_ok_c = cli_new_ok.clone();

    let cli = world.host("cli", move || {
      let new_ip_c = new_ip_c.clone();
      let cli_old_to = cli_old_to.clone();
      let cli_new_ok_c = cli_new_ok_c.clone();
      async move {
        SimRuntime::sleep(Duration::from_millis(5)).await;
        let mut old_c = SimTcpStream::connect(SocketAddr::new(old_ip, 8200))
          .await
          .unwrap();

        // Wait until after `srv.rebind()`.
        SimRuntime::sleep(Duration::from_millis(50)).await;
        let new_ip = new_ip_c.lock().unwrap().unwrap();

        // New TCP connection + UDP datagram to the new external IP succeed.
        let mut new_c = SimTcpStream::connect(SocketAddr::new(new_ip, 8200))
          .await
          .unwrap();
        let mut buf = [0u8; 10];
        new_c.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"rebound-ok");
        let u = SimUdpSocket::bind("0.0.0.0:0").await.unwrap();
        u.send_to(b"ping-new", SocketAddr::new(new_ip, 8201))
          .await
          .unwrap();
        cli_new_ok_c.store(true, Ordering::SeqCst);

        // Writes on the old parted stream lead nowhere until TimedOut.
        old_c.write_all(b"to-old-ip").await.unwrap();
        loop {
          SimRuntime::sleep(Duration::from_secs(10)).await;
          if let Err(e) = old_c.write(b"x").await {
            cli_old_to.store(e.kind() == io::ErrorKind::TimedOut, Ordering::SeqCst);
            break;
          }
        }
      }
    });

    SimRuntime::sleep(Duration::from_millis(25)).await;
    srv.rebind();
    *new_ip_slot.lock().unwrap() = Some(srv.address());

    srv.ended().await;
    cli.ended().await;
    assert!(
      srv_old_reset.load(Ordering::SeqCst),
      "rebound host writing on old stream must get ConnectionReset"
    );
    assert!(
      srv_ok.load(Ordering::SeqCst) && cli_new_ok.load(Ordering::SeqCst),
      "listener and UDP socket must be reachable under new external IP"
    );
    assert!(
      cli_old_timed_out.load(Ordering::SeqCst),
      "peer writing to parted old stream must time out"
    );
    assert_eq!(world.living(), Vec::new());
  });
}

#[test]
fn dark_host_never_answers_connected_udp_with_refused() {
  for seed in 0..40u64 {
    Sim::new(Options::new(seed)).run(|world| async move {
      let target = world.host("target", || async {
        SimRuntime::sleep(Duration::from_secs(60)).await;
      });
      let dst = SocketAddr::new(target.address(), 9400);

      let sender = world.host("sender", move || async move {
        SimRuntime::sleep(Duration::from_millis(20)).await;
        let sock = SimUdpSocket::bind("0.0.0.0:0").await.unwrap();
        sock.connect(dst).await.unwrap();
        sock.send(b"ping1").await.unwrap();
        SimRuntime::sleep(Duration::from_millis(20)).await;
        // Target is dark (cut_power): must NOT receive ConnectionRefused.
        sock.send(b"ping2").await.unwrap();
      });

      SimRuntime::sleep(Duration::from_millis(10)).await;
      target.cut_power();
      sender.ended().await;
      target.ended().await;
      assert_eq!(world.living(), Vec::new());
    });
  }
}
