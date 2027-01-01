//! Section 11.3 of `agnostic-sim`'s design ("The same seed, the same digest"):
//! verifies determinism twice in one process (`same()`), across two separate OS processes, and
//! against the checked-in 20-seed reference file (`digests.txt`) across Linux, macOS, and Windows.

use core::time::Duration;
use std::{
  env,
  net::{Shutdown, SocketAddr},
  process::Command,
};

use agnostic_lite::{LocalRuntimeLite, RuntimeLite};
use agnostic_net::{TcpListener, TcpStream, UdpSocket};
use agnostic_sim::{
  Ecn, Message, Options, Plan, Sim, SimRuntime, SimTcpListener, SimTcpStream, SimUdpSocket, same,
};
use futures_util::{AsyncReadExt, AsyncWriteExt};

const CHILD_ENV: &str = "AGNOSTIC_SIM_DIGEST_CHILD";
const GOLDEN_DIGESTS: &str = include_str!("digests.txt");
const SEED_COUNT: u64 = 20;

fn parse_golden_digests() -> Vec<u64> {
  let mut out = Vec::with_capacity(SEED_COUNT as usize);
  for line in GOLDEN_DIGESTS.lines() {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
      continue;
    }
    let mut parts = line.split_whitespace();
    let seed: u64 = parts.next().expect("seed column").parse().unwrap();
    let hex = parts
      .next()
      .expect("hex digest column")
      .strip_prefix("0x")
      .expect("0x prefix");
    assert_eq!(seed as usize, out.len(), "digests.txt seeds must be 0..20");
    out.push(u64::from_str_radix(hex, 16).unwrap());
  }
  assert_eq!(out.len(), SEED_COUNT as usize);
  out
}

fn run_canonical(seed: u64) -> u64 {
  let (_, report) = Sim::new(Options::new(seed)).run(|world| async move {
    let server = world.host("server", || async {
      let ln = SimTcpListener::bind("0.0.0.0:8080").await.unwrap();
      let udp = SimUdpSocket::bind("0.0.0.0:8081").await.unwrap();
      let udp_task = SimRuntime::spawn(async move {
        let mut buf = [0u8; 64];
        if let Ok((n, from)) = udp.recv_from(&mut buf).await {
          let _ = udp.send_to(&buf[..n], from).await;
        }
      });
      if let Ok((mut s, _)) = ln.accept().await {
        let mut req = [0u8; 8];
        if s.read_exact(&mut req).await.is_ok() {
          let _ = s.write_all(&req).await;
          let _ = s.shutdown(Shutdown::Write);
        }
      }
      let _ = udp_task.await;
    });

    let srv_v4 = server.address();
    world.name("app.sim", [srv_v4]);

    let client = world.host("client", move || async move {
      let mut rnd = [0u8; 16];
      SimRuntime::fill_random(&mut rnd).unwrap();
      let blocking_val = SimRuntime::spawn_blocking(move || u64::from(rnd[0]) + 7)
        .await
        .unwrap();
      SimRuntime::yield_now().await;

      let udp = SimUdpSocket::bind("0.0.0.0:0").await.unwrap();
      let _ = udp.try_send_message(&Message {
        to: SocketAddr::new(srv_v4, 8081),
        from: None,
        ecn: Some(Ecn::Ect0),
        segment: None,
        octets: &blocking_val.to_le_bytes(),
      });

      if let Ok(mut s) = SimTcpStream::connect("app.sim:8080").await
        && s.write_all(&blocking_val.to_le_bytes()).await.is_ok()
      {
        let mut resp = [0u8; 8];
        let _ = s.read_exact(&mut resp).await;
      }
    });

    let mut dice = world.dice();
    world.set_plan(Plan::draw(&mut dice));
    SimRuntime::sleep(dice.between(Duration::from_millis(5)..Duration::from_millis(50))).await;
    world.heal();
    let _ = SimRuntime::timeout(Duration::from_secs(10), client.ended()).await;
    server.kill();
    server.ended().await;
    client.kill();
    client.ended().await;
  });
  report.digest()
}

#[test]
fn three_seeds_match_digests_txt() {
  let golden = parse_golden_digests();
  for seed in 0..3u64 {
    let d = run_canonical(seed);
    assert_eq!(
      d, golden[seed as usize],
      "seed {seed} digest drifted from digests.txt (got {d:#018x}, expected {:#018x})",
      golden[seed as usize]
    );
  }
}

#[test]
fn twenty_seeds_same_in_process_and_across_two_processes() {
  if env::var_os(CHILD_ENV).is_some() {
    for seed in 0..SEED_COUNT {
      let digest = run_canonical(seed);
      println!("DIGEST {seed} {digest:#018x}");
    }
    return;
  }

  // 1. Twice in the same process + verified against `digests.txt`.
  let golden = parse_golden_digests();
  let mut parent_digests = Vec::with_capacity(SEED_COUNT as usize);
  for seed in 0..SEED_COUNT {
    let d1 = run_canonical(seed);
    let d2 = run_canonical(seed);
    assert_eq!(
      d1, d2,
      "same seed {seed} differed across two runs in one process"
    );
    parent_digests.push(d1);
  }
  for seed in 0..SEED_COUNT {
    let d1 = parent_digests[seed as usize];
    if d1 != golden[seed as usize] {
      for (i, d) in parent_digests.iter().enumerate() {
        eprintln!("{i} {d:#018x}");
      }
      assert_eq!(
        d1, golden[seed as usize],
        "seed {seed} digest drifted from digests.txt (got {d1:#018x}, expected {:#018x})",
        golden[seed as usize]
      );
    }
  }

  // Also verify `same()` itself on a multi-task scenario.
  for seed in 0..5 {
    let rep = same(Options::new(seed), |world| async move {
      let mut dice = world.dice();
      let delay = dice.between(Duration::from_millis(1)..Duration::from_millis(20));
      let h = SimRuntime::spawn(async move {
        SimRuntime::sleep(delay).await;
        let mut b = [0u8; 4];
        SimRuntime::fill_random(&mut b).unwrap();
        u32::from_le_bytes(b)
      });
      h.await.unwrap()
    });
    assert!(rep.steps() > 0);
  }

  // 2. Across two separate OS processes.
  let exe = env::current_exe().expect("test binary path");
  let output = Command::new(exe)
    .env(CHILD_ENV, "1")
    .args([
      "--exact",
      "twenty_seeds_same_in_process_and_across_two_processes",
      "--nocapture",
    ])
    .output()
    .expect("spawn child test process");
  assert!(
    output.status.success(),
    "child process failed: {}",
    String::from_utf8_lossy(&output.stderr)
  );

  let stdout = String::from_utf8_lossy(&output.stdout);
  let mut child_digests = Vec::with_capacity(SEED_COUNT as usize);
  for line in stdout.lines() {
    if let Some(rest) = line.strip_prefix("DIGEST ") {
      let mut parts = rest.split_whitespace();
      let seed: u64 = parts.next().unwrap().parse().unwrap();
      let hex = parts.next().unwrap().strip_prefix("0x").unwrap();
      let digest = u64::from_str_radix(hex, 16).unwrap();
      assert_eq!(seed as usize, child_digests.len());
      child_digests.push(digest);
    }
  }
  assert_eq!(
    child_digests.len(),
    SEED_COUNT as usize,
    "expected {SEED_COUNT} digests from child, stdout was:\n{stdout}"
  );
  assert_eq!(
    parent_digests, child_digests,
    "digests differed across two OS processes"
  );
}
