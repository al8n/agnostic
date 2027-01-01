use core::{
  future::{Future, poll_fn},
  time::Duration,
};
use std::{
  collections::BTreeSet,
  io::{self, IoSlice},
  net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr},
  panic::catch_unwind,
};

use agnostic_lite::{LocalRuntimeLite, RuntimeLite};
use agnostic_net::{Net, TcpListener, TcpStream, UdpSocket};
use agnostic_sim::{
  Ecn, Fault, Message, Options, Plan, Sim, SimNet, SimRuntime, SimTcpListener, SimTcpStream,
  SimUdpSocket, same,
};
use futures_util::{
  AsyncReadExt, AsyncWriteExt, StreamExt,
  future::{Either, select},
};

// --- 1. TCP basics, split/reunite, vectored writes, both futures and tokio IO ---

#[test]
fn tcp_echo_and_split_reunite_and_tokio_io() {
  same(Options::new(101), |_world| async move {
    let ln = <SimNet as Net>::TcpListener::bind("127.0.0.1:0")
      .await
      .unwrap();
    let addr = ln.local_addr().unwrap();

    let server = SimRuntime::spawn(async move {
      let (s, _peer) = ln.accept().await.unwrap();
      assert!(s.is_write_vectored());
      let mut peek_buf = [0u8; 5];
      let pn = s.peek(&mut peek_buf).await.unwrap();
      assert!(pn > 0);

      let (mut rh, wh) = s.into_split();
      let mut buf = vec![0u8; 11];
      rh.read_exact(&mut buf).await.unwrap();
      assert_eq!(&buf, b"hello world");

      // Reunite works for matching halves.
      let mut reunited = SimTcpStream::reunite(rh, wh).unwrap();
      let bufs = [IoSlice::new(b"echo:"), IoSlice::new(&buf)];
      let wn = reunited.write_vectored(&bufs).await.unwrap();
      assert_eq!(wn, 16);
      reunited.shutdown(Shutdown::Write).unwrap();
    });

    let mut client = <SimNet as Net>::TcpStream::connect(addr).await.unwrap();
    // Exercise tokio::io::AsyncWrite + AsyncRead too.
    tokio::io::AsyncWriteExt::write_all(&mut client, b"hello world")
      .await
      .unwrap();
    let mut got = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut client, &mut got)
      .await
      .unwrap();
    assert_eq!(got, b"echo:hello world");
    server.await.unwrap();
  });
}

#[test]
fn tcp_reunite_error_and_options_and_try_from_unsupported() {
  Sim::new(Options::new(102)).run(|_| async {
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    ln.set_ttl(42).unwrap();
    assert_eq!(ln.ttl().unwrap(), 42);

    let (c1, s1) = futures_util::future::join(SimTcpStream::connect(addr), ln.accept()).await;
    let c1 = c1.unwrap();
    let (s1, _) = s1.unwrap();
    c1.set_nodelay(true).unwrap();
    assert!(c1.nodelay().unwrap());
    c1.set_ttl(55).unwrap();
    assert_eq!(c1.ttl().unwrap(), 55);
    c1.set_linger(Some(Duration::from_secs(2))).unwrap();
    assert_eq!(c1.linger().unwrap(), Some(Duration::from_secs(2)));

    let (r1, w1) = c1.into_split();
    let (r2, w2) = s1.into_split();
    let err = SimTcpStream::reunite(r1, w2).unwrap_err();
    let (r1, w2) = agnostic_net::ReuniteError::into_components(err);
    assert!(SimTcpStream::reunite(r1, w1).is_ok());
    assert!(SimTcpStream::reunite(r2, w2).is_ok());

    // Binding the same port twice fails with AddrInUse.
    let dup = SimTcpListener::bind(addr).await.unwrap_err();
    assert_eq!(dup.kind(), io::ErrorKind::AddrInUse);

    // Wrapping a real OS listener fails with Unsupported.
    let real = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let err = SimTcpListener::try_from(real).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
  });
}

// --- 2. TCP edge table from design section 5 ---

#[test]
fn tcp_refused_port_and_down_link_timeout() {
  Sim::new(Options::new(201)).run(|world| async move {
    let err = SimTcpStream::connect("127.0.0.1:44444").await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);

    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    world.set_plan(Plan::new().with_down(true));

    let start = SimRuntime::now();
    let err = SimTcpStream::connect(addr).await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    let elapsed = agnostic_lite::time::Instant::elapsed(&start);
    assert!(elapsed >= Duration::from_secs(20) && elapsed <= Duration::from_secs(135));
  });
}

#[test]
fn tcp_drop_with_unread_bytes_sends_reset_to_peer() {
  Sim::new(Options::new(202)).run(|_| async {
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();

    let server = SimRuntime::spawn(async move {
      let (mut s, _) = ln.accept().await.unwrap();
      s.write_all(b"unread payload").await.unwrap();
      // Wait for the client to drop without reading, then read/write should see ConnectionReset.
      let mut b = [0u8; 8];
      let err = s.read(&mut b).await.unwrap_err();
      assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
    });

    let c = SimTcpStream::connect(addr).await.unwrap();
    // Give the server's bytes time to arrive in c's receive buffer, then drop c unread.
    SimRuntime::sleep(Duration::from_millis(10)).await;
    drop(c);
    server.await.unwrap();
  });
}

#[test]
fn tcp_linger_zero_drop_sends_reset_even_when_buffer_empty() {
  Sim::new(Options::new(203)).run(|_| async {
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();

    let server = SimRuntime::spawn(async move {
      let (mut s, _) = ln.accept().await.unwrap();
      let mut b = [0u8; 8];
      let err = s.read(&mut b).await.unwrap_err();
      assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
    });

    let c = SimTcpStream::connect(addr).await.unwrap();
    c.set_linger(Some(Duration::ZERO)).unwrap();
    drop(c);
    server.await.unwrap();
  });
}

#[test]
fn tcp_write_after_peer_closed_succeeds_then_resets() {
  Sim::new(Options::new(204)).run(|_| async {
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();

    let server = SimRuntime::spawn(async move {
      let (s, _) = ln.accept().await.unwrap();
      drop(s);
    });

    let mut c = SimTcpStream::connect(addr).await.unwrap();
    server.await.unwrap();
    SimRuntime::sleep(Duration::from_millis(10)).await;

    // First write succeeds; reset arrives one RTT later, then BrokenPipe on subsequent write.
    assert!(c.write(b"late").await.is_ok());
    SimRuntime::sleep(Duration::from_millis(10)).await;
    let err1 = c.write(b"again").await.unwrap_err();
    assert_eq!(err1.kind(), io::ErrorKind::ConnectionReset);
    let err2 = c.write(b"third").await.unwrap_err();
    assert_eq!(err2.kind(), io::ErrorKind::BrokenPipe);
  });
}

#[test]
fn tcp_down_link_times_out_writer_but_not_passive_reader() {
  Sim::new(Options::new(205)).run(|world| async move {
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();

    let (c, s) = futures_util::future::join(SimTcpStream::connect(addr), ln.accept()).await;
    let mut c = c.unwrap();
    let (mut s, _) = s.unwrap();

    world.set_plan(Plan::new().with_down(true));

    // Writer sends into the down link and eventually sees TimedOut (within 15 min).
    let writer = SimRuntime::spawn(async move {
      let _ = c.write(b"stuck").await.unwrap();
      loop {
        SimRuntime::sleep(Duration::from_secs(5)).await;
        match c.write(b"x").await {
          Ok(_) => {}
          Err(e) => return e.kind(),
        }
      }
    });

    // Passive reader waits 20 minutes without writing: must still be Pending (timeout returns Err).
    let mut buf = [0u8; 8];
    let read_res = SimRuntime::timeout(Duration::from_secs(20 * 60), s.read(&mut buf)).await;
    assert!(
      read_res.is_err(),
      "passive reader must never time out on down link"
    );
    assert_eq!(writer.await.unwrap(), io::ErrorKind::TimedOut);
  });
}

#[test]
fn tcp_down_link_recovers_when_healed() {
  Sim::new(Options::new(206)).run(|world| async move {
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();

    let (c, s) = futures_util::future::join(SimTcpStream::connect(addr), ln.accept()).await;
    let mut c = c.unwrap();
    let (mut s, _) = s.unwrap();

    world.set_plan(Plan::new().with_down(true));
    c.write_all(b"held-bytes").await.unwrap();

    SimRuntime::sleep(Duration::from_secs(2)).await;
    world.heal();

    let mut got = [0u8; 10];
    s.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"held-bytes");
  });
}

#[test]
fn tcp_cuts_loss_rate_and_buffer_preserve_byte_stream_order() {
  let payload: Vec<u8> = (0..16_384).map(|i| (i % 251) as u8).collect();
  let expected = payload.clone();

  let report = same(Options::new(207), move |world| {
    let payload = payload.clone();
    let expected = expected.clone();
    async move {
      let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
      let addr = ln.local_addr().unwrap();
      world.set_plan(
        Plan::new()
          .with_buffer(2048)
          .with_cuts(true)
          .with_loss(50)
          .with_rate(512 * 1024),
      );

      let server = SimRuntime::spawn(async move {
        let (mut s, _) = ln.accept().await.unwrap();
        let mut received = Vec::new();
        s.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, expected);
      });

      let mut c = SimTcpStream::connect(addr).await.unwrap();
      c.write_all(&payload).await.unwrap();
      c.shutdown(Shutdown::Write).unwrap();
      server.await.unwrap();
    }
  });
  assert!(
    report.faults().contains_key(&Fault::TcpShortWrite)
      || report.faults().contains_key(&Fault::TcpShortRead)
  );
}

// --- 3. UDP, QUIC extensions (bind_group, Message, ECN), and fault coverage ---

#[test]
fn udp_send_recv_peek_connect_and_refused_port() {
  let mut saw_refused = false;
  let mut saw_silent = false;

  for seed in 0..40 {
    let (got_refused, _) = Sim::new(Options::new(seed)).run(|_| async {
      let a = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
      let b = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
      let b_addr = b.local_addr().unwrap();

      a.send_to(b"hello", b_addr).await.unwrap();
      let mut buf = [0u8; 16];
      let (pn, from) = b.peek_from(&mut buf).await.unwrap();
      assert_eq!(&buf[..pn], b"hello");
      assert_eq!(from, a.local_addr().unwrap());

      let (rn, from2) = b.recv_from(&mut buf).await.unwrap();
      assert_eq!(&buf[..rn], b"hello");
      assert_eq!(from2, from);

      // Connected socket to closed port: half of seeds hear ConnectionRefused, half silent.
      let c = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
      c.connect("127.0.0.1:44445").await.unwrap();
      c.send(b"ping").await.unwrap();
      SimRuntime::sleep(Duration::from_millis(5)).await;
      let res = c.send(b"ping2").await;
      matches!(res, Err(e) if e.kind() == io::ErrorKind::ConnectionRefused)
    });
    saw_refused |= got_refused;
    saw_silent |= !got_refused;
  }
  assert!(
    saw_refused,
    "half of seeds should report ConnectionRefused for connected UDP"
  );
  assert!(
    saw_silent,
    "half of seeds should silently drop UDP to closed port"
  );
}

#[test]
fn udp_bind_group_routes_sender_consistently_and_gso_ecn_work() {
  Sim::new(Options::new(301)).run(|world| async move {
    let group = SimUdpSocket::bind_group("127.0.0.1:0".parse::<SocketAddr>().unwrap(), 4)
      .await
      .unwrap();
    assert_eq!(group.len(), 4);
    let target = group[0].local_addr().unwrap();
    for sock in &group {
      assert_eq!(sock.local_addr().unwrap(), target);
    }

    world.set_plan(Plan::new().with_ecn_marks(1000));
    let sender = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    poll_fn(|cx| sender.poll_writable(cx)).await.unwrap();

    // Send a 3-segment GSO batch with Ect0; 100% ECN marking turns it into Ce.
    sender
      .try_send_message(&Message {
        to: target,
        from: None,
        ecn: Some(Ecn::Ect0),
        segment: Some(4),
        octets: b"aaaabbbbcccc",
      })
      .unwrap();

    SimRuntime::sleep(Duration::from_millis(5)).await;

    // Exactly one member of the group receives all three datagrams.
    let mut active_members = 0usize;
    for sock in &group {
      let mut got = Vec::new();
      loop {
        let mut out = [0u8; 16];
        match SimRuntime::timeout(
          Duration::from_millis(2),
          poll_fn(|cx| sock.poll_recv_message(cx, &mut out)),
        )
        .await
        {
          Ok(Ok(rec)) => {
            assert_eq!(rec.ecn, Some(Ecn::Ce));
            assert_eq!(rec.to, target);
            got.push(out[..rec.len].to_vec());
          }
          _ => break,
        }
      }
      if !got.is_empty() {
        active_members += 1;
        assert_eq!(got.len(), 3);
        assert!(got.contains(&b"aaaa".to_vec()));
        assert!(got.contains(&b"bbbb".to_vec()));
        assert!(got.contains(&b"cccc".to_vec()));
      }
    }
    assert_eq!(
      active_members, 1,
      "one sender must always land on the same group member"
    );
  });
}

#[test]
fn udp_mtu_loss_copies_and_bit_flip_faults() {
  let (_, report) = Sim::new(Options::new(302)).run(|world| async move {
    let a = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    let b = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    let b_addr = b.local_addr().unwrap();

    world.set_plan(
      Plan::new()
        .with_mtu(100)
        .with_copies(1000)
        .with_flipped_bits(1000),
    );
    // Oversized datagram is silently dropped.
    a.send_to(&[0u8; 200], b_addr).await.unwrap();
    // Normal datagram is duplicated and bit-flipped.
    a.send_to(b"00000000", b_addr).await.unwrap();

    let mut buf = [0u8; 32];
    let (n1, _) = b.recv_from(&mut buf).await.unwrap();
    assert_eq!(n1, 8);
    assert_ne!(&buf[..8], b"00000000", "bit flip must alter payload");
    let (n2, _) = b.recv_from(&mut buf).await.unwrap();
    assert_eq!(n2, 8);
  });
  assert_eq!(report.faults().get(&Fault::UdpDroppedMtu), Some(&1));
  assert_eq!(report.faults().get(&Fault::UdpDuplicated), Some(&1));
  assert_eq!(report.faults().get(&Fault::UdpBitFlipped), Some(&2));
}

#[test]
fn plan_draw_triggers_every_fault_category_across_1000_seeds() {
  let mut saw_delay = false;
  let mut saw_rate = false;
  let mut saw_buffer = false;
  let mut seen: BTreeSet<Fault> = BTreeSet::new();
  let default = Plan::new();

  for seed in 0..1000u64 {
    let mut dice = agnostic_sim::Dice::from_seed(seed);
    let plan = Plan::draw(&mut dice);
    let dbg = format!("{plan:?}");
    if plan != default {
      saw_delay |= !dbg.contains("delay: 100µs..300µs");
      saw_rate |= !dbg.contains("rate: 0,");
      saw_buffer |= !dbg.contains("buffer: 65536,");
    }

    if seed < 64 {
      let (_, rep) = Sim::new(Options::new(seed)).run(|world| async move {
        let mut d = world.dice();
        let p = Plan::draw(&mut d);
        world.set_plan(p);

        let a = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b_addr = b.local_addr().unwrap();
        for _ in 0..25 {
          let _ = a.try_send_message(&Message {
            to: b_addr,
            from: None,
            ecn: Some(Ecn::Ect0),
            segment: None,
            octets: &[7u8; 1600],
          });
          let _ = a.try_send_message(&Message {
            to: b_addr,
            from: None,
            ecn: Some(Ecn::Ect0),
            segment: None,
            octets: &[9u8; 1000],
          });
        }
        SimRuntime::sleep(Duration::from_millis(50)).await;
      });
      seen.extend(rep.faults().keys().copied());
    }

    if seed < 128 {
      let (observed_backpressure, rep) =
        Sim::new(Options::new(seed + 10_000)).run(|world| async move {
          let mut d = world.dice();
          let p = Plan::draw(&mut d);
          world.set_plan(p);
          let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
          let addr = ln.local_addr().unwrap();
          let s = SimRuntime::spawn(async move {
            if let Ok(Ok((mut st, _))) =
              SimRuntime::timeout(Duration::from_secs(30), ln.accept()).await
            {
              let mut buf = [0u8; 512];
              while let Ok(Ok(n)) =
                SimRuntime::timeout(Duration::from_secs(30), st.read(&mut buf)).await
              {
                if n == 0 {
                  break;
                }
              }
            }
          });
          let mut short_or_full = false;
          if let Ok(mut c) = SimTcpStream::connect(addr).await {
            let chunk = [b'x'; 4096];
            for _ in 0..24 {
              match c.write(&chunk).await {
                Ok(n) => {
                  if n < chunk.len() {
                    short_or_full = true;
                  }
                }
                Err(_) => break,
              }
            }
            let _ = c.shutdown(Shutdown::Write);
          }
          let _ = s.await;
          short_or_full
        });
      saw_buffer |= observed_backpressure;
      seen.extend(rep.faults().keys().copied());
    }
  }

  // Trigger the remaining faults that `Plan::draw` does not enable on its own (explicit host
  // actions, handle-drop cancellations, link-down timeouts, flipped bits, spikes, backlog).
  for seed in 0..32u64 {
    let (_, rep) = Sim::new(Options::new(seed + 50_000)).run(|_world| async move {
      let h1 = SimRuntime::spawn(async { core::future::pending::<()>().await });
      let h2 = SimRuntime::spawn_local(async { core::future::pending::<()>().await });
      let h3 = SimRuntime::spawn_blocking(|| ());
      drop(h1);
      drop(h2);
      drop(h3);
      SimRuntime::sleep(Duration::from_millis(1)).await;
    });
    seen.extend(rep.faults().keys().copied());
  }

  let (_, rep_misc) = Sim::new(Options::new(60_001)).run(|world| async move {
    world.no_chance(true);
    let _ = SimRuntime::fill_random(&mut [0u8; 4]);
    world.no_chance(false);

    world.name("spike.example", [IpAddr::V4(Ipv4Addr::new(10, 0, 0, 99))]);
    for _ in 0..256 {
      let _ = SimRuntime::spawn_blocking(|| SimRuntime::lookup("spike.example", 80)).await;
    }
    for _ in 0..512 {
      let _ = SimRuntime::spawn_blocking(|| ()).await;
    }

    let h = world.host("edge", || async { core::future::pending::<()>().await });
    SimRuntime::sleep(Duration::from_millis(1)).await;
    h.hold();
    h.go_on();
    h.rebind();
    h.kill();
    h.ended().await;
    h.start();
    SimRuntime::sleep(Duration::from_millis(1)).await;
    h.cut_power();
    h.ended().await;

    // Refused connect.
    let _ = SimTcpStream::connect("127.0.0.1:49999").await;

    // Drop with unread octets -> TcpDropSentReset.
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let (c, s) = futures_util::future::join(SimTcpStream::connect(addr), ln.accept()).await;
    let mut c = c.unwrap();
    let (s, _) = s.unwrap();
    c.write_all(b"unread").await.unwrap();
    SimRuntime::sleep(Duration::from_millis(5)).await;
    drop(s);
    SimRuntime::sleep(Duration::from_millis(5)).await;
    drop(c);

    // Backlog overflow -> TcpConnectBacklogRetry + TcpConnectTimedOut.
    let mut held = Vec::new();
    for _ in 0..128 {
      held.push(SimTcpStream::connect(addr).await.unwrap());
    }
    let _ = SimTcpStream::connect(addr).await;
    drop(held);
    drop(ln);

    // Flipped bit + recv queue full.
    let u1 = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    let u2 = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    u2.set_recv_buffer_size(600).unwrap();
    let u2_addr = u2.local_addr().unwrap();
    world.set_plan(Plan::new().with_flipped_bits(1000));
    u1.send_to(b"abcd", u2_addr).await.unwrap();
    u1.send_to(b"efgh", u2_addr).await.unwrap();
    SimRuntime::sleep(Duration::from_millis(5)).await;

    // Down link -> UdpDroppedLinkDown + TcpWriteTimedOut.
    world.set_plan(Plan::new());
    let ln2 = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = ln2.local_addr().unwrap();
    let (c2, s2) = futures_util::future::join(SimTcpStream::connect(addr2), ln2.accept()).await;
    let mut c2 = c2.unwrap();
    let (_s2, _) = s2.unwrap();
    world.set_plan(Plan::new().with_down(true));
    u1.send_to(b"drop", u2_addr).await.unwrap();
    c2.write_all(b"stuck").await.unwrap();
    SimRuntime::sleep(Duration::from_secs(16 * 60)).await;
  });
  seen.extend(rep_misc.faults().keys().copied());

  assert!(saw_delay, "Plan::draw must draw non-default delays");
  assert!(saw_rate, "Plan::draw must draw non-zero rates");
  assert!(saw_buffer, "Plan::draw must draw varying buffers");
  let missing: Vec<Fault> = Fault::ALL
    .iter()
    .copied()
    .filter(|f| !seen.contains(f))
    .collect();
  assert!(
    missing.is_empty(),
    "Faults never fired across the fault sweep: {missing:?}"
  );
}

#[test]
fn tcp_incoming_stream_yields_connections() {
  Sim::new(Options::new(401)).run(|_| async {
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let c = SimRuntime::spawn(async move { SimTcpStream::connect(addr).await.unwrap() });
    let mut incoming = ln.incoming();
    let s = incoming.next().await.unwrap().unwrap();
    let c = c.await.unwrap();
    assert_eq!(s.peer_addr().unwrap(), c.local_addr().unwrap());
  });
}

#[test]
fn tcp_reset_covers_both_discard_unread_and_read_before_reset() {
  let mut saw_discarded = false;
  let mut saw_readable_first = false;

  for seed in 0..64 {
    let (read_before_rst, _) = Sim::new(Options::new(seed)).run(|_| async {
      let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
      let addr = ln.local_addr().unwrap();

      let server = SimRuntime::spawn(async move {
        let (mut s, _) = ln.accept().await.unwrap();
        s.write_all(b"already-arrived").await.unwrap();
        SimRuntime::sleep(Duration::from_millis(5)).await;
        s.set_linger(Some(Duration::ZERO)).unwrap();
        drop(s);
      });

      let mut c = SimTcpStream::connect(addr).await.unwrap();
      server.await.unwrap();
      // Wait for both data and RST to reach c before reading.
      SimRuntime::sleep(Duration::from_millis(10)).await;

      let mut buf = [0u8; 32];
      match c.read(&mut buf).await {
        Ok(n) if &buf[..n] == b"already-arrived" => {
          let err = c.read(&mut buf).await.unwrap_err();
          assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
          true
        }
        Err(err) => {
          assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
          false
        }
        other => panic!("unexpected read outcome after RST: {other:?}"),
      }
    });
    saw_readable_first |= read_before_rst;
    saw_discarded |= !read_before_rst;
  }

  assert!(
    saw_discarded,
    "some seeds must discard unread bytes upon RST"
  );
  assert!(
    saw_readable_first,
    "some seeds must deliver already-arrived unread bytes before RST"
  );
}

#[test]
fn udp_multicast_is_unsupported() {
  Sim::new(Options::new(402)).run(|_| async {
    let sock = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    let multi = Ipv4Addr::new(224, 0, 0, 1);
    assert_eq!(
      sock
        .join_multicast_v4(multi, Ipv4Addr::UNSPECIFIED)
        .unwrap_err()
        .kind(),
      io::ErrorKind::Unsupported
    );
    assert_eq!(
      sock
        .leave_multicast_v4(multi, Ipv4Addr::UNSPECIFIED)
        .unwrap_err()
        .kind(),
      io::ErrorKind::Unsupported
    );
    assert_eq!(
      sock.multicast_loop_v4().unwrap_err().kind(),
      io::ErrorKind::Unsupported
    );
  });
}

#[test]
fn bind_rejects_foreign_ip_and_wildcard_port_conflict() {
  Sim::new(Options::new(403)).run(|_| async {
    assert_eq!(
      SimTcpListener::bind("1.1.1.1:9999")
        .await
        .unwrap_err()
        .kind(),
      io::ErrorKind::AddrNotAvailable
    );
    assert_eq!(
      SimUdpSocket::bind("1.1.1.1:9999").await.unwrap_err().kind(),
      io::ErrorKind::AddrNotAvailable
    );

    let wild_tcp = SimTcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = wild_tcp.local_addr().unwrap().port();
    assert_eq!(
      SimTcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .unwrap_err()
        .kind(),
      io::ErrorKind::AddrInUse
    );

    let wild_udp = SimUdpSocket::bind("0.0.0.0:0").await.unwrap();
    let uport = wild_udp.local_addr().unwrap().port();
    assert_eq!(
      SimUdpSocket::bind(SocketAddr::from(([127, 0, 0, 1], uport)))
        .await
        .unwrap_err()
        .kind(),
      io::ErrorKind::AddrInUse
    );
  });
}

#[test]
fn tcp_connect_to_absent_host_times_out_in_20_to_130_seconds() {
  Sim::new(Options::new(404)).run(|_| async {
    let start = SimRuntime::now();
    let err = SimTcpStream::connect("192.0.2.1:80").await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    let elapsed = agnostic_lite::time::Instant::elapsed(&start);
    assert!(
      elapsed >= Duration::from_secs(20) && elapsed <= Duration::from_secs(135),
      "expected 20..130s connect timeout for absent host, got {elapsed:?}"
    );
  });
}

#[test]
fn tcp_backlog_overflow_retries_and_times_out_and_udp_full_queue_drops() {
  let (_, report) = Sim::new(Options::new(405)).run(|_| async {
    // 1. Fill TCP listener backlog (128), then connect one more without accepting -> retries + TimedOut.
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let mut held = Vec::new();
    for _ in 0..128 {
      held.push(SimTcpStream::connect(addr).await.unwrap());
    }
    let start = SimRuntime::now();
    let err = SimTcpStream::connect(addr).await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    let waited = agnostic_lite::time::Instant::elapsed(&start);
    // 1s + 3s + 7s = 11s of retries.
    assert!(
      waited >= Duration::from_secs(10),
      "expected 1+3+7s backlog retry backoff, got {waited:?}"
    );
    drop(held);
    drop(ln);

    // 2. Shrink UDP receive queue and overflow it -> excess datagrams dropped (cost = len + 576).
    let sender = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    let recv = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    recv.set_recv_buffer_size(2 * (8 + 576)).unwrap();
    let dst = recv.local_addr().unwrap();
    for _ in 0..5 {
      sender.send_to(b"01234567", dst).await.unwrap();
    }
    SimRuntime::sleep(Duration::from_millis(5)).await;
  });
  assert_eq!(
    report.faults().get(&Fault::TcpConnectBacklogRetry),
    Some(&3)
  );
  assert_eq!(
    report.faults().get(&Fault::UdpDroppedRecvQueueFull),
    Some(&3)
  );
}

// --- 4. Planted network mistakes (design section 11.4), each found within 1,000 seeds ---

#[test]
fn planted_mistake_octets_lost_in_select_found_within_1000_seeds() {
  let mut caught = None;
  for seed in 0..1000u64 {
    let res = catch_unwind(|| {
      Sim::new(Options::new(seed)).run(|world| async move {
        world.set_plan(
          Plan::new()
            .with_cuts(true)
            .with_delay(Duration::from_micros(100)..Duration::from_micros(300)),
        );
        let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = ln.local_addr().unwrap();

        let expected: Vec<u8> = (0..64u8).collect();
        let to_send = expected.clone();
        let sender = SimRuntime::spawn(async move {
          let mut c = SimTcpStream::connect(addr).await.unwrap();
          for part in to_send.chunks(16) {
            c.write_all(part).await.unwrap();
            SimRuntime::sleep(Duration::from_micros(250)).await;
          }
          c.shutdown(Shutdown::Write).unwrap();
        });

        let (mut s, _) = ln.accept().await.unwrap();
        let mut got = Vec::new();
        // Bug: puts a non-cancel-safe `read_exact` inside `select`, discarding partial bytes
        // whenever the timer fires mid-chunk.
        for _ in 0..16 {
          let mut chunk = [0u8; 32];
          let read_fut = Box::pin(s.read_exact(&mut chunk));
          let tick_fut = Box::pin(SimRuntime::sleep(Duration::from_micros(150)));
          match select(read_fut, tick_fut).await {
            Either::Left((Ok(()), _)) => got.extend_from_slice(&chunk),
            Either::Left((Err(_), _)) => break,
            Either::Right((_, _)) => {}
          }
        }
        sender.await.unwrap();
        assert_eq!(got, expected, "select dropped partial octets");
      });
    });
    if res.is_err() {
      caught = Some(seed);
      break;
    }
  }
  assert!(
    caught.is_some(),
    "octets lost in select must be caught within 1,000 seeds"
  );
}

#[test]
fn planted_mistake_server_closes_with_unread_octets_found_within_1000_seeds() {
  let mut caught = None;
  for seed in 0..1000u64 {
    let res = catch_unwind(|| {
      Sim::new(Options::new(seed)).run(|_| async {
        let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = ln.local_addr().unwrap();

        let server = SimRuntime::spawn(async move {
          let (mut s, _) = ln.accept().await.unwrap();
          let mut head = [0u8; 4];
          s.read_exact(&mut head).await.unwrap();
          assert_eq!(&head, b"POST");
          // Wait for the client's body to sit unread in our receive buffer, then reply and drop.
          SimRuntime::sleep(Duration::from_millis(5)).await;
          s.write_all(b"200 OK").await.unwrap();
          // Bug: drops stream with unread request body still in the receive buffer -> RST.
          drop(s);
        });

        let mut c = SimTcpStream::connect(addr).await.unwrap();
        c.write_all(b"POST").await.unwrap();
        c.write_all(&[b'x'; 64]).await.unwrap();
        server.await.unwrap();
        SimRuntime::sleep(Duration::from_millis(10)).await;

        let mut resp = [0u8; 6];
        c.read_exact(&mut resp)
          .await
          .expect("client expected 200 OK without reset");
        assert_eq!(&resp, b"200 OK");
      });
    });
    if res.is_err() {
      caught = Some(seed);
      break;
    }
  }
  assert!(
    caught.is_some(),
    "server closing with unread octets must be caught within 1,000 seeds"
  );
}

#[test]
fn planted_mistake_pool_hands_out_ended_stream_found_within_1000_seeds() {
  let mut caught = None;
  for seed in 0..1000u64 {
    let res = catch_unwind(|| {
      Sim::new(Options::new(seed)).run(|_| async {
        let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = ln.local_addr().unwrap();

        let server = SimRuntime::spawn(async move {
          let (mut s, _) = ln.accept().await.unwrap();
          let mut req = [0u8; 4];
          s.read_exact(&mut req).await.unwrap();
          s.write_all(b"OK1\n").await.unwrap();
          drop(s);
        });

        let mut c = SimTcpStream::connect(addr).await.unwrap();
        c.write_all(b"REQ1").await.unwrap();
        let mut resp = [0u8; 4];
        c.read_exact(&mut resp).await.unwrap();
        assert_eq!(&resp, b"OK1\n");

        // Buggy pool keeps the idle stream without noticing peer close.
        let mut idle_pool = Some(c);
        server.await.unwrap();
        SimRuntime::sleep(Duration::from_millis(10)).await;

        let mut reused = idle_pool.take().unwrap();
        reused.write_all(b"REQ2").await.unwrap();
        let mut resp2 = [0u8; 4];
        reused
          .read_exact(&mut resp2)
          .await
          .expect("reused pooled stream must answer REQ2");
        assert_eq!(&resp2, b"OK2\n");
      });
    });
    if res.is_err() {
      caught = Some(seed);
      break;
    }
  }
  assert!(
    caught.is_some(),
    "pool handing out an ended stream must be caught within 1,000 seeds"
  );
}

#[test]
fn planted_mistake_farewell_relies_on_being_read_found_within_1000_seeds() {
  let mut caught = None;
  for seed in 0..1000u64 {
    let res = catch_unwind(|| {
      Sim::new(Options::new(seed)).run(|_| async {
        let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = ln.local_addr().unwrap();

        let server = SimRuntime::spawn(async move {
          let (mut s, _) = ln.accept().await.unwrap();
          // Server sends a banner that the client neglects to read before dropping.
          s.write_all(b"banner").await.unwrap();
          SimRuntime::sleep(Duration::from_millis(15)).await;
          let mut bye = [0u8; 3];
          s.read_exact(&mut bye)
            .await
            .expect("server relied on reading farewell");
          assert_eq!(&bye, b"BYE");
        });

        let mut c = SimTcpStream::connect(addr).await.unwrap();
        SimRuntime::sleep(Duration::from_millis(5)).await;
        c.write_all(b"BYE").await.unwrap();
        // Bug: drops without draining unread banner, sending RST behind the farewell.
        drop(c);
        server.await.unwrap();
      });
    });
    if res.is_err() {
      caught = Some(seed);
      break;
    }
  }
  assert!(
    caught.is_some(),
    "farewell relying on being read must be caught within 1,000 seeds"
  );
}

#[test]
fn planted_mistake_timeout_measured_before_connect_found_within_1000_seeds() {
  let mut caught = None;
  for seed in 0..1000u64 {
    let res = catch_unwind(|| {
      Sim::new(Options::new(seed)).run(|world| async move {
        let mut dice = world.dice();
        world.set_plan(Plan::draw(&mut dice));

        let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = ln.local_addr().unwrap();
        let server = SimRuntime::spawn(async move {
          if let Ok((mut s, _)) = ln.accept().await {
            let mut b = [0u8; 1];
            if s.read_exact(&mut b).await.is_ok() {
              let _ = s.write_all(&b).await;
            }
          }
        });

        // Bug: starts the 5 ms exchange deadline before connect() under arbitrary link plans.
        let started = SimRuntime::now();
        let mut c = SimTcpStream::connect(addr).await.unwrap();
        c.write_all(b"p").await.unwrap();
        let mut out = [0u8; 1];
        c.read_exact(&mut out).await.unwrap();
        let elapsed = agnostic_lite::time::Instant::elapsed(&started);
        assert!(
          elapsed < Duration::from_millis(5),
          "exchange exceeded 5 ms budget measured from before connect: {elapsed:?}"
        );
        server.await.unwrap();
      });
    });
    if res.is_err() {
      caught = Some(seed);
      break;
    }
  }
  assert!(
    caught.is_some(),
    "wrong timeout anchor before connect must be caught within 1,000 seeds"
  );
}

// --- 5. Stream line model invariants (round A) ---

#[test]
fn tcp_octets_and_end_written_and_dropped_while_down_arrive_after_heal() {
  Sim::new(Options::new(601)).run(|world| async move {
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let (c, s) = futures_util::future::join(SimTcpStream::connect(addr), ln.accept()).await;
    let mut c = c.unwrap();
    let (mut s, _) = s.unwrap();

    world.set_plan(Plan::new().with_down(true));
    c.write_all(b"after-heal").await.unwrap();
    drop(c);

    SimRuntime::sleep(Duration::from_secs(2)).await;
    world.heal();

    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    assert_eq!(out, b"after-heal");
  });
}

#[test]
fn tcp_partition_intercepts_in_flight_piece_until_heal() {
  Sim::new(Options::new(602)).run(|world| async move {
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let (c, s) = futures_util::future::join(SimTcpStream::connect(addr), ln.accept()).await;
    let mut c = c.unwrap();
    let (mut s, _) = s.unwrap();

    world.set_plan(Plan::new().with_delay(Duration::from_secs(1)..Duration::from_secs(2)));
    c.write_all(b"in-flight").await.unwrap();
    SimRuntime::sleep(Duration::from_millis(100)).await;
    world.set_plan(Plan::new().with_down(true));

    SimRuntime::sleep(Duration::from_secs(4)).await;
    let mut buf = [0u8; 9];
    assert!(
      SimRuntime::timeout(Duration::from_millis(20), s.read(&mut buf))
        .await
        .is_err(),
      "in-flight piece must not arrive while link is down"
    );

    world.heal();
    s.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"in-flight");
  });
}

#[test]
fn tcp_write_timeout_never_delivers_clean_eof_after_losing_octets() {
  Sim::new(Options::new(603)).run(|world| async move {
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let (c, s) = futures_util::future::join(SimTcpStream::connect(addr), ln.accept()).await;
    let mut c = c.unwrap();
    let (mut s, _) = s.unwrap();

    world.set_plan(Plan::new().with_down(true));
    c.write_all(b"lost-bytes").await.unwrap();
    loop {
      SimRuntime::sleep(Duration::from_secs(10)).await;
      match c.write(b"x").await {
        Ok(_) => {}
        Err(e) => {
          assert_eq!(e.kind(), io::ErrorKind::TimedOut);
          break;
        }
      }
    }

    world.heal();
    drop(c);

    let mut buf = [0u8; 8];
    let read_res = SimRuntime::timeout(Duration::from_secs(2), s.read(&mut buf)).await;
    assert!(
      read_res.is_err(),
      "peer must never read clean EOF after sender timed out with lost bytes; got {read_res:?}"
    );
  });
}

#[test]
fn tcp_write_to_closed_peer_does_not_overtake_peers_in_flight_octets() {
  for seed in 0..32u64 {
    Sim::new(Options::new(seed)).run(|world| async move {
      let a_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
      let a_done2 = a_done.clone();
      let a = world.host("a", move || {
        let a_done2 = a_done2.clone();
        async move {
          let ln = SimTcpListener::bind("0.0.0.0:8104").await.unwrap();
          let (mut s, _) = ln.accept().await.unwrap();
          SimRuntime::sleep(Duration::from_millis(20)).await;
          s.write_all(b"final-answer").await.unwrap();
          drop(s);
          a_done2.store(true, std::sync::atomic::Ordering::SeqCst);
        }
      });
      let a_addr = SocketAddr::new(a.address(), 8104);

      let b_res = std::sync::Arc::new(std::sync::Mutex::new(None));
      let b_res2 = b_res.clone();
      let b = world.host("b", move || {
        let b_res2 = b_res2.clone();
        async move {
          SimRuntime::sleep(Duration::from_millis(5)).await;
          let mut c = SimTcpStream::connect(a_addr).await.unwrap();
          // Wait until A has written and dropped while A->B has 1s delay.
          SimRuntime::sleep(Duration::from_millis(30)).await;
          // B writes into the fast B->A direction (1 ms); A is Gone so RST travels on slow A->B.
          c.write_all(b"late").await.unwrap();
          let mut got = [0u8; 12];
          let first = c.read_exact(&mut got).await.map(|()| got);
          let mut tail = [0u8; 4];
          let second = c.read(&mut tail).await.map_err(|e| e.kind());
          *b_res2.lock().unwrap() = Some((first.ok(), second));
        }
      });

      SimRuntime::sleep(Duration::from_millis(10)).await;
      world.set_plan_between(
        &a,
        &b,
        Plan::new().with_delay(Duration::from_secs(1)..Duration::from_millis(1002)),
      );
      world.set_plan_between(
        &b,
        &a,
        Plan::new().with_delay(Duration::from_millis(1)..Duration::from_millis(2)),
      );

      a.ended().await;
      b.ended().await;
      assert!(a_done.load(std::sync::atomic::Ordering::SeqCst));
      let (first, second) = b_res.lock().unwrap().take().unwrap();
      assert_eq!(
        first.as_ref().map(|b| b.as_slice()),
        Some(&b"final-answer"[..]),
        "seed {seed}: peer's in-flight octets must arrive before synthetic reset"
      );
      assert!(
        matches!(second, Ok(0) | Err(io::ErrorKind::ConnectionReset)),
        "seed {seed}: unexpected post-data result: {second:?}"
      );
    });
  }
}

#[test]
fn tcp_write_to_powered_off_host_times_out_and_after_start_resets() {
  // 1. Writing while remote host has no power times out.
  Sim::new(Options::new(605)).run(|world| async move {
    let srv = world.host("srv", || async {
      let ln = SimTcpListener::bind("0.0.0.0:8105").await.unwrap();
      let (_s, _) = ln.accept().await.unwrap();
      SimRuntime::sleep(Duration::from_secs(3600)).await;
    });
    let srv_addr = SocketAddr::new(srv.address(), 8105);
    let err_out = std::sync::Arc::new(std::sync::Mutex::new(None));
    let err_c = err_out.clone();
    let cli = world.host("cli", move || {
      let err_c = err_c.clone();
      async move {
        SimRuntime::sleep(Duration::from_millis(5)).await;
        let mut c = SimTcpStream::connect(srv_addr).await.unwrap();
        SimRuntime::sleep(Duration::from_millis(30)).await;
        c.write_all(b"into-dark").await.unwrap();
        loop {
          SimRuntime::sleep(Duration::from_secs(10)).await;
          if let Err(e) = c.write(b"x").await {
            *err_c.lock().unwrap() = Some(e.kind());
            break;
          }
        }
      }
    });

    SimRuntime::sleep(Duration::from_millis(20)).await;
    srv.cut_power();
    cli.ended().await;
    assert_eq!(*err_out.lock().unwrap(), Some(io::ErrorKind::TimedOut));
    assert!(world.living().is_empty());
  });

  // 2. Writing after the powered-off host starts again receives ConnectionReset.
  Sim::new(Options::new(606)).run(|world| async move {
    let srv = world.host("srv", || async {
      let ln = SimTcpListener::bind("0.0.0.0:8106").await.unwrap();
      let (_s, _) = ln.accept().await.unwrap();
      SimRuntime::sleep(Duration::from_secs(3600)).await;
    });
    let srv_addr = SocketAddr::new(srv.address(), 8106);
    let err_out = std::sync::Arc::new(std::sync::Mutex::new(None));
    let err_c = err_out.clone();
    let cli = world.host("cli", move || {
      let err_c = err_c.clone();
      async move {
        SimRuntime::sleep(Duration::from_millis(5)).await;
        let mut c = SimTcpStream::connect(srv_addr).await.unwrap();
        SimRuntime::sleep(Duration::from_millis(60)).await;
        let _ = c.write(b"after-restart").await;
        SimRuntime::sleep(Duration::from_millis(20)).await;
        let err = c.write(b"more").await.unwrap_err();
        *err_c.lock().unwrap() = Some(err.kind());
      }
    });

    SimRuntime::sleep(Duration::from_millis(20)).await;
    srv.cut_power();
    SimRuntime::sleep(Duration::from_millis(20)).await;
    srv.start();
    cli.ended().await;
    srv.kill();
    srv.ended().await;
    assert_eq!(
      *err_out.lock().unwrap(),
      Some(io::ErrorKind::ConnectionReset)
    );
    assert!(world.living().is_empty());
  });
}

#[test]
fn tcp_drop_with_unread_while_down_loses_reset_and_later_write_resets() {
  Sim::new(Options::new(607)).run(|world| async move {
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let (c, s) = futures_util::future::join(SimTcpStream::connect(addr), ln.accept()).await;
    let mut c = c.unwrap();
    let (s, _) = s.unwrap();

    c.write_all(b"unread").await.unwrap();
    SimRuntime::sleep(Duration::from_millis(10)).await;

    world.set_plan(Plan::new().with_down(true));
    drop(s);
    world.heal();

    // A peer that only reads never hears of the lost reset even after the line heals.
    let mut buf = [0u8; 8];
    assert!(
      SimRuntime::timeout(Duration::from_secs(5), c.read(&mut buf))
        .await
        .is_err(),
      "lost reset must not reach a passive reader after heal"
    );

    // Writing to the gone peer elicits a reset.
    c.write_all(b"probe").await.unwrap();
    SimRuntime::sleep(Duration::from_millis(10)).await;
    let err = c.write(b"again").await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
  });
}

#[test]
fn tcp_plan_with_larger_buffer_wakes_blocked_writer() {
  Sim::new(Options::new(608)).run(|world| async move {
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let (c, s) = futures_util::future::join(SimTcpStream::connect(addr), ln.accept()).await;
    let mut c = c.unwrap();
    let (mut s, _) = s.unwrap();

    world.set_plan(Plan::new().with_buffer(1));
    c.write_all(b"a").await.unwrap();
    SimRuntime::sleep(Duration::from_millis(10)).await;

    let wrote_second = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let w2 = wrote_second.clone();
    let writer = SimRuntime::spawn(async move {
      c.write_all(b"b").await.unwrap();
      w2.store(true, std::sync::atomic::Ordering::SeqCst);
      c.shutdown(Shutdown::Write).unwrap();
    });

    SimRuntime::sleep(Duration::from_millis(50)).await;
    assert!(
      !wrote_second.load(std::sync::atomic::Ordering::SeqCst),
      "writer must block while 1-byte buffer is full"
    );

    world.set_plan(Plan::new().with_buffer(1024));
    SimRuntime::timeout(Duration::from_secs(1), writer)
      .await
      .expect("enlarging buffer must wake blocked writer")
      .unwrap();

    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    assert_eq!(out, b"ab");
  });
}

#[test]
fn tcp_dropped_completed_connect_closes_peer_and_leaves_nothing_living() {
  Sim::new(Options::new(609)).run(|world| async move {
    let srv_got_eof = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let srv_eof2 = srv_got_eof.clone();
    let srv = world.host("srv", move || {
      let srv_eof2 = srv_eof2.clone();
      async move {
        let ln = SimTcpListener::bind("0.0.0.0:8109").await.unwrap();
        let (mut s, _) = ln.accept().await.unwrap();
        let mut out = Vec::new();
        let n = s.read_to_end(&mut out).await.unwrap();
        srv_eof2.store(n == 0, std::sync::atomic::Ordering::SeqCst);
      }
    });
    let srv_addr = SocketAddr::new(srv.address(), 8109);

    let cli = world.host("cli", move || async move {
      SimRuntime::sleep(Duration::from_millis(5)).await;
      {
        let mut fut = std::pin::pin!(SimTcpStream::connect(srv_addr));
        // Poll once to initiate the handshake, then wait until it completes and drop without repolling.
        let mut polled = false;
        poll_fn(|cx| {
          if !polled {
            polled = true;
            assert!(fut.as_mut().poll(cx).is_pending());
          }
          core::task::Poll::Ready(())
        })
        .await;
        SimRuntime::sleep(Duration::from_millis(20)).await;
      }
    });

    cli.ended().await;
    srv.ended().await;
    assert!(
      srv_got_eof.load(std::sync::atomic::Ordering::SeqCst),
      "accepted peer must observe clean EOF when completed connect future is dropped"
    );
    assert_eq!(world.living(), Vec::new());
  });
}

#[test]
fn tcp_dropping_read_half_alone_does_not_reset_peer() {
  Sim::new(Options::new(610)).run(|_| async {
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let (c, s) = futures_util::future::join(SimTcpStream::connect(addr), ln.accept()).await;
    let c = c.unwrap();
    let (mut s, _) = s.unwrap();

    let (rh, mut wh) = c.into_split();
    drop(rh);

    // Server continues writing while client holds write half; must not get reset.
    s.write_all(b"still-alive").await.unwrap();
    SimRuntime::sleep(Duration::from_millis(10)).await;
    s.write_all(b"more-bytes").await.unwrap();

    wh.write_all(b"reply").await.unwrap();
    drop(wh);
    let mut got = Vec::new();
    s.read_to_end(&mut got).await.unwrap();
    assert_eq!(got, b"reply");
  });
}

// --- 6. Independent waiter lists and non-reentrant wakes (round D) ---

#[test]
fn two_tasks_in_accept_and_recv_from_both_wake() {
  Sim::new(Options::new(620)).run(|_| async {
    // 1. Two tasks parked in `accept()` on cloned listeners.
    let ln1 = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let ln2 = ln1.try_clone().unwrap();
    let addr = ln1.local_addr().unwrap();

    let a1 = SimRuntime::spawn(async move { ln1.accept().await.unwrap().0 });
    let a2 = SimRuntime::spawn(async move { ln2.accept().await.unwrap().0 });
    SimRuntime::sleep(Duration::from_millis(5)).await;

    let _c1 = SimTcpStream::connect(addr).await.unwrap();
    let _c2 = SimTcpStream::connect(addr).await.unwrap();

    let _s1 = SimRuntime::timeout(Duration::from_secs(1), a1)
      .await
      .expect("first accept task must wake")
      .unwrap();
    let _s2 = SimRuntime::timeout(Duration::from_secs(1), a2)
      .await
      .expect("second accept task must wake")
      .unwrap();

    // 2. Two tasks parked in `recv_from()` on cloned UDP sockets.
    let u1 = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    let u2 = u1.try_clone().unwrap();
    let uaddr = u1.local_addr().unwrap();

    let r1 = SimRuntime::spawn(async move {
      let mut buf = [0u8; 16];
      let (n, _) = u1.recv_from(&mut buf).await.unwrap();
      buf[..n].to_vec()
    });
    let r2 = SimRuntime::spawn(async move {
      let mut buf = [0u8; 16];
      let (n, _) = u2.recv_from(&mut buf).await.unwrap();
      buf[..n].to_vec()
    });
    SimRuntime::sleep(Duration::from_millis(5)).await;

    let sender = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    sender.send_to(b"one", uaddr).await.unwrap();
    sender.send_to(b"two", uaddr).await.unwrap();

    let mut got = vec![
      SimRuntime::timeout(Duration::from_secs(1), r1)
        .await
        .expect("first recv_from task must wake")
        .unwrap(),
      SimRuntime::timeout(Duration::from_secs(1), r2)
        .await
        .expect("second recv_from task must wake")
        .unwrap(),
    ];
    got.sort();
    assert_eq!(got, vec![b"one".to_vec(), b"two".to_vec()]);
  });
}

#[test]
fn tcp_cuts_do_not_call_waker_while_holding_state_lock() {
  use core::task::{Context, Waker};
  use futures_util::{AsyncRead as _, AsyncWrite as _};
  use std::sync::Arc;

  struct ReentrantWaker(agnostic_sim::World);
  impl std::task::Wake for ReentrantWaker {
    fn wake(self: Arc<Self>) {
      let _ = self.0.elapsed();
    }
    fn wake_by_ref(self: &Arc<Self>) {
      let _ = self.0.elapsed();
    }
  }

  Sim::new(Options::new(621)).run(|world| async move {
    world.set_plan(Plan::new().with_cuts(true));
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let (c, s) = futures_util::future::join(SimTcpStream::connect(addr), ln.accept()).await;
    let mut c = c.unwrap();
    let (mut s, _) = s.unwrap();

    let waker = Waker::from(Arc::new(ReentrantWaker(world.clone())));
    let mut cx = Context::from_waker(&waker);
    for _ in 0..64 {
      let _ = core::pin::Pin::new(&mut c).poll_write(&mut cx, b"abcdef");
    }
    SimRuntime::sleep(Duration::from_millis(5)).await;
    let mut buf = [0u8; 64];
    for _ in 0..64 {
      let _ = core::pin::Pin::new(&mut s).poll_read(&mut cx, &mut buf);
    }
  });
}

// --- Letter E: fault accounting, digest completeness, width-independent group hash, UDP overhead ---

#[test]
fn fault_counters_record_only_realized_tcp_events() {
  // 1. Connect started while link is down, healed before timeout -> succeeds with zero timeout count.
  let (_, rep_connect) = Sim::new(Options::new(710)).run(|world| async move {
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    world.set_plan(Plan::new().with_down(true));
    let heal = SimRuntime::spawn(async move {
      SimRuntime::sleep(Duration::from_secs(1)).await;
      world.heal();
    });
    let (c, s) = futures_util::future::join(SimTcpStream::connect(addr), ln.accept()).await;
    c.expect("connect must succeed when healed before timeout");
    s.expect("accept must succeed");
    heal.await.unwrap();
  });
  assert!(
    !rep_connect
      .faults()
      .contains_key(&Fault::TcpConnectTimedOut),
    "a healed connect must not count TcpConnectTimedOut"
  );

  // 2. Single-byte reads/writes under cuts cannot be shorter than 1 byte.
  let (_, rep_1b) = Sim::new(Options::new(711)).run(|world| async move {
    world.set_plan(Plan::new().with_cuts(true));
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let (c, s) = futures_util::future::join(SimTcpStream::connect(addr), ln.accept()).await;
    let mut c = c.unwrap();
    let (mut s, _) = s.unwrap();
    for _ in 0..32 {
      c.write_all(b"a").await.unwrap();
      let mut one = [0u8; 1];
      s.read_exact(&mut one).await.unwrap();
      assert_eq!(&one, b"a");
    }
  });
  assert!(
    !rep_1b.faults().contains_key(&Fault::TcpShortWrite),
    "1-byte writes must not count TcpShortWrite"
  );
  assert!(
    !rep_1b.faults().contains_key(&Fault::TcpShortRead),
    "1-byte reads must not count TcpShortRead"
  );

  // 3. Dropping with unread bytes while link is down suppresses Reset -> zero TcpDropSentReset.
  let (_, rep_drop) = Sim::new(Options::new(712)).run(|world| async move {
    let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let (c, s) = futures_util::future::join(SimTcpStream::connect(addr), ln.accept()).await;
    let mut c = c.unwrap();
    let (s, _) = s.unwrap();
    c.write_all(b"unread").await.unwrap();
    SimRuntime::sleep(Duration::from_millis(5)).await;
    world.set_plan(Plan::new().with_down(true));
    drop(s);
    SimRuntime::sleep(Duration::from_millis(5)).await;
  });
  assert!(
    !rep_drop.faults().contains_key(&Fault::TcpDropSentReset),
    "a suppressed Reset on a cut link must not count TcpDropSentReset"
  );
}

#[test]
fn digest_distinguishes_udp_recipient_and_tcp_stream_ends() {
  let run_udp = |pick_second: bool| {
    let (_, rep) = Sim::new(Options::new(720)).run(move |_| async move {
      let sender = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
      let b1 = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
      let b2 = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
      let target = if pick_second {
        b2.local_addr().unwrap()
      } else {
        b1.local_addr().unwrap()
      };
      sender.send_to(b"identical", target).await.unwrap();
      SimRuntime::sleep(Duration::from_millis(5)).await;
    });
    rep.digest()
  };
  assert_ne!(
    run_udp(false),
    run_udp(true),
    "UDP digest must distinguish which target socket received the datagram"
  );

  let run_tcp = |write_second: bool| {
    let (_, rep) = Sim::new(Options::new(721)).run(move |_| async move {
      let ln = SimTcpListener::bind("127.0.0.1:0").await.unwrap();
      let addr = ln.local_addr().unwrap();
      let (c1, s1) = futures_util::future::join(SimTcpStream::connect(addr), ln.accept()).await;
      let (c2, s2) = futures_util::future::join(SimTcpStream::connect(addr), ln.accept()).await;
      let mut c1 = c1.unwrap();
      let mut c2 = c2.unwrap();
      let (_s1, _s2) = (s1.unwrap().0, s2.unwrap().0);
      if write_second {
        c2.write_all(b"same").await.unwrap();
      } else {
        c1.write_all(b"same").await.unwrap();
      }
      SimRuntime::sleep(Duration::from_millis(5)).await;
    });
    rep.digest()
  };
  assert_ne!(
    run_tcp(false),
    run_tcp(true),
    "TCP digest must distinguish which stream and line carried the octets"
  );
}

#[test]
fn empty_udp_datagrams_charge_overhead_against_recv_buffer() {
  let (received, rep) = Sim::new(Options::new(730)).run(|_| async {
    let sender = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    let recv = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    recv.set_recv_buffer_size(4 * 576).unwrap();
    let dst = recv.local_addr().unwrap();
    for _ in 0..20 {
      sender.send_to(&[], dst).await.unwrap();
    }
    SimRuntime::sleep(Duration::from_millis(5)).await;
    let mut got = 0usize;
    let mut buf = [0u8; 8];
    for _ in 0..4 {
      let (n, _) = recv.recv_from(&mut buf).await.unwrap();
      assert_eq!(n, 0);
      got += 1;
    }
    got
  });
  assert_eq!(received, 4);
  assert_eq!(rep.faults().get(&Fault::UdpDroppedRecvQueueFull), Some(&16));
}

#[test]
fn udp_bind_group_routes_known_senders_to_width_independent_members() {
  let cases: &[(&str, usize, usize)] = &[
    ("127.0.0.1:4000", 1, 1),
    ("127.0.0.1:4001", 1, 2),
    ("[::1]:4000", 1, 2),
  ];
  for &(sender_str, expected_of_3, expected_of_5) in cases {
    let sender_addr: SocketAddr = sender_str.parse().unwrap();
    let bind_addr = if sender_addr.is_ipv4() {
      "127.0.0.1:0"
    } else {
      "[::1]:0"
    };
    for &(group_size, expected_idx) in &[(3usize, expected_of_3), (5usize, expected_of_5)] {
      let got_idx = Sim::new(Options::new(740)).run(move |_| async move {
        let group = SimUdpSocket::bind_group(bind_addr.parse().unwrap(), group_size)
          .await
          .unwrap();
        let target = group[0].local_addr().unwrap();
        let sender = SimUdpSocket::bind(sender_addr).await.unwrap();
        sender.send_to(b"hi", target).await.unwrap();
        SimRuntime::sleep(Duration::from_millis(5)).await;
        let mut found = None;
        for (i, sock) in group.iter().enumerate() {
          let mut buf = [0u8; 8];
          if SimRuntime::timeout(Duration::from_millis(1), sock.recv_from(&mut buf))
            .await
            .is_ok()
          {
            found = Some(i);
            break;
          }
        }
        found.expect("one group member must receive the datagram")
      });
      assert_eq!(
        got_idx.0, expected_idx,
        "sender {sender_str} in group of {group_size}"
      );
    }
  }
}

// --- Letter G: per-direction UDP rate pacing queue with 200ms drop cap ---

#[test]
fn udp_rate_paces_datagrams_and_drops_when_queue_wait_exceeds_200ms() {
  let ((arrivals, reverse_fast), rep) = Sim::new(Options::new(901)).run(|world| async move {
    let a1 = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    let a2 = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    let b = SimUdpSocket::bind("127.0.0.1:0").await.unwrap();
    let b_addr = b.local_addr().unwrap();

    // 10,000 B/s: each 1,000 B datagram takes 100 ms on the wire.
    // Sending 10 at once across two sockets on the same host shares one directional queue:
    // packets 0 (wait 0ms), 1 (wait 100ms), 2 (wait 200ms) enter the line; packets 3..9 would
    // wait 300ms > 200ms and are dropped.
    world.set_plan(
      Plan::new()
        .with_rate(10_000)
        .with_delay(Duration::from_millis(1)..Duration::from_millis(1)),
    );
    let payload = [b'r'; 1000];
    let start = world.elapsed();
    for i in 0..10 {
      if i % 2 == 0 {
        a1.send_to(&payload, b_addr).await.unwrap();
      } else {
        a2.send_to(&payload, b_addr).await.unwrap();
      }
    }

    let mut times = Vec::new();
    let mut buf = [0u8; 1024];
    while let Ok(Ok((n, _))) =
      SimRuntime::timeout(Duration::from_secs(1), b.recv_from(&mut buf)).await
    {
      assert_eq!(n, 1000);
      times.push(world.elapsed() - start);
    }

    // Separate host pair: forward congestion must not block the reverse direction.
    let reverse_delay = std::sync::Arc::new(std::sync::Mutex::new(None));
    let reverse_delay_tx = reverse_delay.clone();
    let rx_ip_slot = std::sync::Arc::new(std::sync::Mutex::new(None::<IpAddr>));
    let rx_ip_for_tx = rx_ip_slot.clone();
    let tx_ip_slot = std::sync::Arc::new(std::sync::Mutex::new(None::<IpAddr>));
    let tx_ip_for_rx = tx_ip_slot.clone();

    let h_tx = world.host("tx", move || {
      let rx_ip_for_tx = rx_ip_for_tx.clone();
      let reverse_delay_tx = reverse_delay_tx.clone();
      async move {
        let sock = SimUdpSocket::bind("0.0.0.0:9001").await.unwrap();
        SimRuntime::sleep(Duration::from_millis(5)).await;
        let dst_ip = rx_ip_for_tx.lock().unwrap().unwrap();
        let dst = SocketAddr::new(dst_ip, 9000);
        let t0 = SimRuntime::now();
        for _ in 0..8 {
          sock.send_to(&[b'f'; 1000], dst).await.unwrap();
        }
        let mut rbuf = [0u8; 64];
        let (n, _) = sock.recv_from(&mut rbuf).await.unwrap();
        assert_eq!(&rbuf[..n], b"back");
        *reverse_delay_tx.lock().unwrap() = Some(SimRuntime::now() - t0);
      }
    });
    let h_rx = world.host("rx", move || {
      let tx_ip_for_rx = tx_ip_for_rx.clone();
      async move {
        let sock = SimUdpSocket::bind("0.0.0.0:9000").await.unwrap();
        SimRuntime::sleep(Duration::from_millis(6)).await;
        let dst_ip = tx_ip_for_rx.lock().unwrap().unwrap();
        sock
          .send_to(b"back", SocketAddr::new(dst_ip, 9001))
          .await
          .unwrap();
        core::future::pending::<()>().await
      }
    });
    *rx_ip_slot.lock().unwrap() = Some(h_rx.address());
    *tx_ip_slot.lock().unwrap() = Some(h_tx.address());
    world.set_plan_between(
      &h_tx,
      &h_rx,
      Plan::new()
        .with_rate(10_000)
        .with_delay(Duration::from_millis(1)..Duration::from_millis(1)),
    );
    world.set_plan_between(
      &h_rx,
      &h_tx,
      Plan::new()
        .with_rate(10_000)
        .with_delay(Duration::from_millis(1)..Duration::from_millis(1)),
    );
    h_tx.ended().await;
    h_rx.kill();
    h_rx.ended().await;

    let rev = reverse_delay
      .lock()
      .unwrap()
      .expect("tx must receive reverse datagram");
    (times, rev < Duration::from_millis(50))
  });

  assert!(
    reverse_fast,
    "reverse direction must have its own rate queue and not wait behind forward congestion"
  );
  assert_eq!(
    arrivals.len(),
    3,
    "only datagrams waiting <= 200ms should arrive, got {arrivals:?}"
  );
  assert!(
    arrivals[1] >= arrivals[0] + Duration::from_millis(90),
    "second datagram must be paced behind first: {arrivals:?}"
  );
  assert!(
    arrivals[2] >= arrivals[1] + Duration::from_millis(90),
    "third datagram must be paced behind second: {arrivals:?}"
  );
  assert!(
    rep
      .faults()
      .get(&Fault::UdpDroppedRateQueue)
      .copied()
      .unwrap_or(0)
      >= 7,
    "rate-queue overflow must be counted as UdpDroppedRateQueue: {:?}",
    rep.faults().get(&Fault::UdpDroppedRateQueue)
  );
}
