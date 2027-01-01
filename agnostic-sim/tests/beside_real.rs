//! Section 11.2 of `agnostic-sim`'s design ("Beside the real thing"):
//! ~30 small generic programs covering sections 3 and 5, run over real `tokio`, real `smol`, and
//! `agnostic-sim` across 100 seeds. What either real runtime does must appear among the outcomes
//! produced by the simulation.

use core::{fmt::Debug, future::Future, time::Duration};
use std::{
  collections::BTreeSet,
  io::{self, IoSlice},
  net::{Shutdown, SocketAddr},
  sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
  },
};

use agnostic_lite::{
  JoinHandle, LocalRuntimeLite, RuntimeLite,
  smol::SmolRuntime,
  time::{AsyncDelay as _, AsyncSleep as _, Instant as _},
  tokio::TokioRuntime,
};
use agnostic_net::{
  Net, ReuniteError, TcpListener, TcpStream, UdpSocket, smol::Net as SmolNet,
  tokio::Net as TokioNet,
};
use agnostic_sim::{Options, Sim, SimNet, SimRuntime};
use futures_util::{AsyncReadExt, AsyncWriteExt, StreamExt};

const SIM_SEEDS: u64 = 100;

fn run_tokio<F, Fut, T>(f: F) -> T
where
  F: FnOnce() -> Fut,
  Fut: Future<Output = T>,
{
  let rt = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()
    .unwrap();
  rt.block_on(f())
}

fn run_smol<F, Fut, T>(f: F) -> T
where
  F: FnOnce() -> Fut,
  Fut: Future<Output = T>,
{
  SmolRuntime::block_on(f())
}

fn run_sim_outcomes<F, Fut, T>(mut f: F) -> BTreeSet<T>
where
  F: FnMut() -> Fut,
  Fut: Future<Output = T> + 'static,
  T: Ord + 'static,
{
  let mut outcomes = BTreeSet::new();
  for seed in 0..SIM_SEEDS {
    let (out, _) = Sim::new(Options::new(seed)).run(|_| f());
    outcomes.insert(out);
  }
  outcomes
}

fn assert_beside_real<T>(
  name: &str,
  tokio_out: T,
  smol_out: T,
  sim_outcomes: &BTreeSet<T>,
  extra_allowed: &[(T, &str)],
) where
  T: Ord + Debug,
{
  assert!(
    sim_outcomes.contains(&tokio_out),
    "{name}: tokio outcome {tokio_out:?} not among sim outcomes {sim_outcomes:?}"
  );
  assert!(
    sim_outcomes.contains(&smol_out),
    "{name}: smol outcome {smol_out:?} not among sim outcomes {sim_outcomes:?}"
  );
  for sim in sim_outcomes {
    if sim == &tokio_out || sim == &smol_out {
      continue;
    }
    let allowed = extra_allowed.iter().any(|(val, reason)| {
      assert!(
        !reason.is_empty(),
        "{name}: extra_allowed entry must state a reason"
      );
      val == sim
    });
    assert!(
      allowed,
      "{name}: unexpected sim outcome {sim:?} (neither tokio {tokio_out:?}, smol {smol_out:?}, \
       nor listed in extra_allowed {extra_allowed:?})"
    );
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct IntervalFacts {
  t1_ge_t0: bool,
  t2_ge_t1: bool,
  burst_fast: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct TcpFacts {
  nodelay: bool,
  ttl: u32,
  peer_matches: bool,
  peek_matches: bool,
  read_after_reunite: Vec<u8>,
  read_after_clone_drop: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct UdpFacts {
  foreign_err: io::ErrorKind,
  dup_err: io::ErrorKind,
  peek_data: Vec<u8>,
  peek_from_matches: bool,
  recv_data: Vec<u8>,
  recv_from_matches: bool,
  conn_peek: Vec<u8>,
  conn_recv: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PeerResetOutcome {
  Reset,
  Eof,
  Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ResetAfterDataOutcome {
  ReadDataThenReset,
  ImmediateReset,
  Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum UdpClosedOutcome {
  Refused,
  Silent,
}

fn expect_err<T, E>(res: Result<T, E>) -> E {
  match res {
    Ok(_) => panic!("expected Err"),
    Err(e) => e,
  }
}

fn is_reset_like(kind: io::ErrorKind) -> bool {
  matches!(
    kind,
    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted | io::ErrorKind::BrokenPipe
  )
}

// --- Section 3: Runtime, timers, tasks, clocks, chance, blocking closures ---

#[test]
fn beside_real_01_dropped_handle_covers_tokio_and_smol() {
  async fn prog<R: RuntimeLite>() -> bool {
    let ran = Arc::new(AtomicBool::new(false));
    let ran2 = ran.clone();
    let handle = R::spawn(async move {
      R::sleep(Duration::from_millis(20)).await;
      ran2.store(true, Ordering::SeqCst);
    });
    drop(handle);
    R::sleep(Duration::from_millis(60)).await;
    ran.load(Ordering::SeqCst)
  }

  let t = run_tokio(prog::<TokioRuntime>);
  let s = run_smol(prog::<SmolRuntime>);
  let sim = run_sim_outcomes(prog::<SimRuntime>);
  assert!(t && !s, "expected tokio=true, smol=false; got t={t} s={s}");
  assert_beside_real("dropped_handle", t, s, &sim, &[]);
}

#[test]
fn beside_real_02_detached_handle_runs() {
  async fn prog<R: RuntimeLite>() -> bool {
    let ran = Arc::new(AtomicBool::new(false));
    let ran2 = ran.clone();
    R::spawn(async move {
      R::sleep(Duration::from_millis(10)).await;
      ran2.store(true, Ordering::SeqCst);
    })
    .detach();
    R::sleep(Duration::from_millis(50)).await;
    ran.load(Ordering::SeqCst)
  }

  let sim = run_sim_outcomes(prog::<SimRuntime>);
  assert_beside_real(
    "detached_handle",
    run_tokio(prog::<TokioRuntime>),
    run_smol(prog::<SmolRuntime>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_03_abort_stops_pending_task() {
  async fn prog<R: RuntimeLite>() -> bool {
    let ran = Arc::new(AtomicBool::new(false));
    let ran2 = ran.clone();
    let h = R::spawn(async move {
      R::sleep(Duration::from_secs(10)).await;
      ran2.store(true, Ordering::SeqCst);
    });
    h.abort();
    R::sleep(Duration::from_millis(20)).await;
    !ran.load(Ordering::SeqCst)
  }

  let sim = run_sim_outcomes(prog::<SimRuntime>);
  assert_beside_real(
    "abort_task",
    run_tokio(prog::<TokioRuntime>),
    run_smol(prog::<SmolRuntime>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_04_timeout_ready_future_at_zero() {
  async fn prog<R: RuntimeLite>() -> bool {
    R::timeout(Duration::ZERO, core::future::ready(7u32))
      .await
      .is_ok_and(|v| v == 7)
  }

  let sim = run_sim_outcomes(prog::<SimRuntime>);
  assert_beside_real(
    "timeout_ready_at_zero",
    run_tokio(prog::<TokioRuntime>),
    run_smol(prog::<SmolRuntime>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_05_timeout_pending_future_expires() {
  async fn prog<R: RuntimeLite>() -> bool {
    R::timeout(Duration::from_millis(10), R::sleep(Duration::from_secs(10)))
      .await
      .is_err()
  }

  let sim = run_sim_outcomes(prog::<SimRuntime>);
  assert_beside_real(
    "timeout_pending_expires",
    run_tokio(prog::<TokioRuntime>),
    run_smol(prog::<SmolRuntime>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_06_sleep_zero_completes() {
  async fn prog<R: RuntimeLite>() -> bool {
    R::sleep(Duration::ZERO).await;
    true
  }

  let sim = run_sim_outcomes(prog::<SimRuntime>);
  assert_beside_real(
    "sleep_zero",
    run_tokio(prog::<TokioRuntime>),
    run_smol(prog::<SmolRuntime>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_07_interval_missed_ticks_burst() {
  async fn prog<R: RuntimeLite>() -> IntervalFacts {
    let period = Duration::from_millis(100);
    let start = R::now();
    let mut iv = R::interval_at(start, period);
    let t0 = iv.next().await.unwrap();
    R::sleep(Duration::from_millis(320)).await;
    let before = R::now();
    let t1 = iv.next().await.unwrap();
    let t2 = iv.next().await.unwrap();
    IntervalFacts {
      t1_ge_t0: t1 >= t0,
      t2_ge_t1: t2 >= t1,
      burst_fast: before.elapsed() < Duration::from_millis(150),
    }
  }

  let sim = run_sim_outcomes(prog::<SimRuntime>);
  assert_beside_real(
    "interval_missed_ticks",
    run_tokio(prog::<TokioRuntime>),
    run_smol(prog::<SmolRuntime>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_08_delay_abort_and_cancel() {
  async fn prog<R: RuntimeLite>() -> (bool, u32) {
    let d1 = R::delay(Duration::from_secs(10), async { 1u32 });
    d1.abort();
    let aborted = d1.await.is_err();

    let d2 = R::delay(Duration::from_secs(10), async { 42u32 });
    d2.cancel();
    let val = d2.await.unwrap();
    (aborted, val)
  }

  let sim = run_sim_outcomes(prog::<SimRuntime>);
  assert_beside_real(
    "delay_abort_and_cancel",
    run_tokio(prog::<TokioRuntime>),
    run_smol(prog::<SmolRuntime>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_09_yield_now_completes() {
  async fn prog<R: RuntimeLite>() -> u32 {
    let mut n = 0u32;
    for _ in 0..8 {
      R::yield_now().await;
      n += 1;
    }
    n
  }

  let sim = run_sim_outcomes(prog::<SimRuntime>);
  assert_beside_real(
    "yield_now",
    run_tokio(prog::<TokioRuntime>),
    run_smol(prog::<SmolRuntime>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_10_unix_time_is_present() {
  async fn prog<R: RuntimeLite>() -> bool {
    R::unix_time().is_some_and(|d| d.as_secs() > 1_577_836_800)
  }

  let sim = run_sim_outcomes(prog::<SimRuntime>);
  assert_beside_real(
    "unix_time",
    run_tokio(prog::<TokioRuntime>),
    run_smol(prog::<SmolRuntime>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_11_fill_random_produces_entropy() {
  async fn prog<R: RuntimeLite>() -> bool {
    let mut buf = [0u8; 32];
    R::fill_random(&mut buf).is_ok() && buf.iter().any(|&b| b != 0)
  }

  let sim = run_sim_outcomes(prog::<SimRuntime>);
  assert_beside_real(
    "fill_random",
    run_tokio(prog::<TokioRuntime>),
    run_smol(prog::<SmolRuntime>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_12_spawn_blocking_returns_value() {
  async fn prog<R: RuntimeLite>() -> u32 {
    R::spawn_blocking(|| 19u32 + 23).await.unwrap()
  }

  let sim = run_sim_outcomes(prog::<SimRuntime>);
  assert_beside_real(
    "spawn_blocking",
    run_tokio(prog::<TokioRuntime>),
    run_smol(prog::<SmolRuntime>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_13_spawn_blocking_detach_runs() {
  async fn prog<R: RuntimeLite>() -> bool {
    let done = Arc::new(AtomicBool::new(false));
    let done2 = done.clone();
    R::spawn_blocking_detach(move || {
      done2.store(true, Ordering::SeqCst);
    });
    for _ in 0..40 {
      if done.load(Ordering::SeqCst) {
        return true;
      }
      R::sleep(Duration::from_millis(10)).await;
    }
    done.load(Ordering::SeqCst)
  }

  let sim = run_sim_outcomes(prog::<SimRuntime>);
  assert_beside_real(
    "spawn_blocking_detach",
    run_tokio(prog::<TokioRuntime>),
    run_smol(prog::<SmolRuntime>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_14_spawn_blocking_dropped_handle() {
  async fn prog<R: RuntimeLite>() -> bool {
    let ran = Arc::new(AtomicBool::new(false));
    let ran2 = ran.clone();
    let h = R::spawn_blocking(move || {
      ran2.store(true, Ordering::SeqCst);
    });
    drop(h);
    R::sleep(Duration::from_millis(60)).await;
    ran.load(Ordering::SeqCst)
  }

  let sim = run_sim_outcomes(prog::<SimRuntime>);
  assert_eq!(sim.len(), 2, "sim must exhibit both ran and cancelled");
  assert_beside_real(
    "spawn_blocking_dropped",
    run_tokio(prog::<TokioRuntime>),
    run_smol(prog::<SmolRuntime>),
    &sim,
    &[(
      false,
      "smol cancels a dropped blocking handle if no worker started it yet",
    )],
  );
}

// --- Section 5: TCP & UDP table beside real OS sockets ---

#[test]
fn beside_real_15_tcp_connect_and_echo() {
  async fn prog<N: Net>() -> Vec<u8> {
    let ln = N::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let srv = N::Runtime::spawn(async move {
      let (mut s, _) = ln.accept().await.unwrap();
      let mut buf = [0u8; 5];
      s.read_exact(&mut buf).await.unwrap();
      s.write_all(&buf).await.unwrap();
      s.shutdown(Shutdown::Write).unwrap();
    });

    let mut c = N::TcpStream::connect(addr).await.unwrap();
    c.write_all(b"hello").await.unwrap();
    let mut got = Vec::new();
    c.read_to_end(&mut got).await.unwrap();
    srv.await.unwrap();
    got
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "tcp_connect_and_echo",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_16_tcp_connect_refused_port() {
  async fn prog<N: Net>() -> io::ErrorKind {
    let ln = N::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    drop(ln);
    expect_err(N::TcpStream::connect(addr).await).kind()
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "tcp_connect_refused",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_17_tcp_connect_timeout_succeeds() {
  async fn prog<N: Net>() -> bool {
    let ln = N::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let srv = N::Runtime::spawn(async move {
      let _ = ln.accept().await;
    });
    let ok = N::TcpStream::connect_timeout(&addr, Duration::from_secs(5))
      .await
      .is_ok();
    srv.await.unwrap();
    ok
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "tcp_connect_timeout",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_18_tcp_bind_foreign_ip_addr_not_available() {
  async fn prog<N: Net>() -> io::ErrorKind {
    expect_err(N::TcpListener::bind("1.1.1.1:9999").await).kind()
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "tcp_bind_addr_not_available",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_19_tcp_bind_duplicate_addr_in_use() {
  async fn prog<N: Net>() -> io::ErrorKind {
    let ln = N::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let err = expect_err(N::TcpListener::bind(addr).await);
    drop(ln);
    err.kind()
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "tcp_bind_addr_in_use",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_20_tcp_shutdown_write_delivers_all_then_eof() {
  async fn prog<N: Net>() -> Vec<u8> {
    let ln = N::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let srv = N::Runtime::spawn(async move {
      let (mut s, _) = ln.accept().await.unwrap();
      let mut out = Vec::new();
      s.read_to_end(&mut out).await.unwrap();
      out
    });
    let mut c = N::TcpStream::connect(addr).await.unwrap();
    c.write_all(b"half-close-payload").await.unwrap();
    c.shutdown(Shutdown::Write).unwrap();
    srv.await.unwrap()
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "tcp_shutdown_write",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_21_tcp_drop_write_half_sends_fin_keeps_read() {
  async fn prog<N: Net>() -> (Vec<u8>, Vec<u8>) {
    let ln = N::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let srv = N::Runtime::spawn(async move {
      let (mut s, _) = ln.accept().await.unwrap();
      let mut req = Vec::new();
      s.read_to_end(&mut req).await.unwrap();
      s.write_all(b"reply").await.unwrap();
      s.shutdown(Shutdown::Write).unwrap();
      req
    });

    let c = N::TcpStream::connect(addr).await.unwrap();
    let (mut rh, mut wh) = c.into_split();
    wh.write_all(b"request").await.unwrap();
    drop(wh);
    let mut rep = Vec::new();
    rh.read_to_end(&mut rep).await.unwrap();
    let req = srv.await.unwrap();
    (req, rep)
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "tcp_drop_write_half",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_22_tcp_drop_clean_empty_buffer_gives_eof() {
  async fn prog<N: Net>() -> usize {
    let ln = N::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let srv = N::Runtime::spawn(async move {
      let (mut s, _) = ln.accept().await.unwrap();
      let mut ping = [0u8; 4];
      s.read_exact(&mut ping).await.unwrap();
      // Buffer is now empty; dropping sends FIN.
      drop(s);
    });

    let mut c = N::TcpStream::connect(addr).await.unwrap();
    c.write_all(b"ping").await.unwrap();
    srv.await.unwrap();
    let mut buf = [0u8; 8];
    c.read(&mut buf).await.unwrap()
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "tcp_drop_clean",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_23_tcp_drop_with_unread_octets_sends_reset() {
  async fn prog<N: Net>() -> PeerResetOutcome {
    let ln = N::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let srv = N::Runtime::spawn(async move {
      let (mut s, _) = ln.accept().await.unwrap();
      s.write_all(&[b'u'; 512]).await.unwrap();
      s.flush().await.unwrap();
      let mut buf = [0u8; 8];
      match s.read(&mut buf).await {
        Ok(0) => PeerResetOutcome::Eof,
        Err(e) if is_reset_like(e.kind()) => PeerResetOutcome::Reset,
        _ => PeerResetOutcome::Other,
      }
    });

    let c = N::TcpStream::connect(addr).await.unwrap();
    // Let the bytes arrive in c's receive buffer, then drop without reading.
    N::Runtime::sleep(Duration::from_millis(50)).await;
    drop(c);
    srv.await.unwrap()
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "tcp_drop_with_unread_octets",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_24_tcp_linger_zero_drop_sends_reset() {
  async fn prog<N: Net>() -> PeerResetOutcome {
    let ln = N::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let srv = N::Runtime::spawn(async move {
      let (mut s, _) = ln.accept().await.unwrap();
      let mut buf = [0u8; 8];
      match s.read(&mut buf).await {
        Ok(0) => PeerResetOutcome::Eof,
        Err(e) if is_reset_like(e.kind()) => PeerResetOutcome::Reset,
        _ => PeerResetOutcome::Other,
      }
    });

    let c = N::TcpStream::connect(addr).await.unwrap();
    c.set_linger(Some(Duration::ZERO)).unwrap();
    drop(c);
    srv.await.unwrap()
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "tcp_linger_zero_drop",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_25_tcp_reset_after_data_covers_both_os_behaviours() {
  async fn prog<N: Net>() -> ResetAfterDataOutcome {
    let ln = N::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let srv = N::Runtime::spawn(async move {
      let (mut s, _) = ln.accept().await.unwrap();
      s.write_all(b"already-arrived").await.unwrap();
      s.flush().await.unwrap();
      N::Runtime::sleep(Duration::from_millis(40)).await;
      s.set_linger(Some(Duration::ZERO)).unwrap();
      drop(s);
    });

    let mut c = N::TcpStream::connect(addr).await.unwrap();
    srv.await.unwrap();
    N::Runtime::sleep(Duration::from_millis(40)).await;

    let mut got = Vec::new();
    let mut buf = [0u8; 32];
    loop {
      match c.read(&mut buf).await {
        Ok(0) => return ResetAfterDataOutcome::Other,
        Ok(n) => got.extend_from_slice(&buf[..n]),
        Err(e) if is_reset_like(e.kind()) => {
          return if got.is_empty() {
            ResetAfterDataOutcome::ImmediateReset
          } else if b"already-arrived".starts_with(&got) {
            ResetAfterDataOutcome::ReadDataThenReset
          } else {
            ResetAfterDataOutcome::Other
          };
        }
        Err(_) => return ResetAfterDataOutcome::Other,
      }
    }
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert!(
    sim.contains(&ResetAfterDataOutcome::ReadDataThenReset)
      && sim.contains(&ResetAfterDataOutcome::ImmediateReset),
    "sim must cover both unread-discard and read-before-reset; got {sim:?}"
  );
  assert_beside_real(
    "tcp_reset_after_data",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[
      (
        ResetAfterDataOutcome::ReadDataThenReset,
        "BSD/macOS and Windows may deliver already-buffered bytes before reporting ConnectionReset",
      ),
      (
        ResetAfterDataOutcome::ImmediateReset,
        "Linux discards unread receive-buffer bytes on RST",
      ),
    ],
  );
}

#[test]
fn beside_real_26_tcp_write_after_peer_closed_succeeds_then_errors() {
  async fn prog<N: Net>() -> (bool, bool) {
    let ln = N::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let srv = N::Runtime::spawn(async move {
      let (s, _) = ln.accept().await.unwrap();
      drop(s);
    });

    let mut c = N::TcpStream::connect(addr).await.unwrap();
    srv.await.unwrap();
    N::Runtime::sleep(Duration::from_millis(40)).await;

    let first_ok = c.write(b"late-write").await.is_ok();
    let mut saw_reset_or_pipe = false;
    for _ in 0..10 {
      N::Runtime::sleep(Duration::from_millis(20)).await;
      if let Err(e) = c.write(b"more-write").await
        && is_reset_like(e.kind())
      {
        saw_reset_or_pipe = true;
        break;
      }
    }
    (first_ok, saw_reset_or_pipe)
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "tcp_write_after_peer_closed",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_27_tcp_peek_split_reunite_try_clone_and_options() {
  async fn prog<N: Net>() -> TcpFacts {
    let ln = N::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let srv = N::Runtime::spawn(async move {
      let (mut s1, _) = ln.accept().await.unwrap();
      let (mut s2, _) = ln.accept().await.unwrap();
      let bufs = [IoSlice::new(b"foo"), IoSlice::new(b"bar")];
      let mut wrote = 0usize;
      while wrote < 6 {
        let n = if wrote == 0 {
          s1.write_vectored(&bufs).await.unwrap()
        } else {
          s1.write(&b"foobar"[wrote..]).await.unwrap()
        };
        wrote += n;
      }
      s1.shutdown(Shutdown::Write).unwrap();
      s2.write_all(b"clone-ok").await.unwrap();
      s2.shutdown(Shutdown::Write).unwrap();
    });

    let c1 = N::TcpStream::connect(addr).await.unwrap();
    let c2 = N::TcpStream::connect(addr).await.unwrap();
    c1.set_nodelay(true).unwrap();
    c1.set_ttl(55).unwrap();
    let nodelay = c1.nodelay().unwrap();
    let ttl = c1.ttl().unwrap();
    let peer_matches = c1.peer_addr().unwrap() == addr;

    let mut peek_buf = [0u8; 6];
    let pn = c1.peek(&mut peek_buf).await.unwrap();
    let peek_matches = pn > 0 && b"foobar".starts_with(&peek_buf[..pn]);

    let (r1, w1) = c1.into_split();
    let (r2, w2) = c2.into_split();
    let err = expect_err(N::TcpStream::reunite(r1, w2));
    let (r1, w2) = err.into_components();
    let mut c1 = N::TcpStream::reunite(r1, w1).unwrap();
    let c2 = N::TcpStream::reunite(r2, w2).unwrap();

    let mut b1 = Vec::new();
    c1.read_to_end(&mut b1).await.unwrap();

    // `try_clone` + dropping original must leave the clone able to read all bytes.
    let mut c2_clone = c2.try_clone().unwrap();
    drop(c2);
    let mut b2 = Vec::new();
    c2_clone.read_to_end(&mut b2).await.unwrap();

    srv.await.unwrap();
    TcpFacts {
      nodelay,
      ttl,
      peer_matches,
      peek_matches,
      read_after_reunite: b1,
      read_after_clone_drop: b2,
    }
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "tcp_peek_split_reunite_try_clone_options",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_28_udp_send_recv_peek_connect_and_bind_errors() {
  async fn prog<N: Net>() -> UdpFacts {
    let foreign_err = expect_err(N::UdpSocket::bind("1.1.1.1:9999").await).kind();
    let a = N::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let b = N::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let a_addr = a.local_addr().unwrap();
    let b_addr = b.local_addr().unwrap();
    let dup_err = expect_err(N::UdpSocket::bind(a_addr).await).kind();

    a.send_to(b"dgram", b_addr).await.unwrap();
    let mut buf = [0u8; 16];
    // Upstream `async-net 2.0.0`'s `peek_from` calls the non-blocking socket directly without
    // awaiting readiness and may surface `WouldBlock` on loopback before delivery completes.
    let (pn, pfrom) = loop {
      match b.peek_from(&mut buf).await {
        Ok(res) => break res,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
          N::Runtime::sleep(Duration::from_millis(2)).await;
        }
        Err(e) => panic!("unexpected peek_from error: {e}"),
      }
    };
    let peek_data = buf[..pn].to_vec();
    let peek_from_matches = pfrom == a_addr;
    let (rn, rfrom) = b.recv_from(&mut buf).await.unwrap();
    let recv_data = buf[..rn].to_vec();
    let recv_from_matches = rfrom == a_addr;

    a.connect(b_addr).await.unwrap();
    b.connect(a_addr).await.unwrap();
    a.send(b"conn").await.unwrap();
    let cn = b.peek(&mut buf).await.unwrap();
    let conn_peek = buf[..cn].to_vec();
    let cn2 = b.recv(&mut buf).await.unwrap();
    let conn_recv = buf[..cn2].to_vec();

    UdpFacts {
      foreign_err,
      dup_err,
      peek_data,
      peek_from_matches,
      recv_data,
      recv_from_matches,
      conn_peek,
      conn_recv,
    }
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "udp_send_recv_peek_connect_bind_errors",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_29_udp_connected_to_closed_port_covers_refused_and_silent() {
  async fn prog<N: Net>() -> UdpClosedOutcome {
    let tmp = N::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let dead: SocketAddr = tmp.local_addr().unwrap();
    drop(tmp);

    let c = N::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    c.connect(dead).await.unwrap();
    let _ = c.send(b"ping1").await;
    N::Runtime::sleep(Duration::from_millis(30)).await;
    match c.send(b"ping2").await {
      Ok(_) => UdpClosedOutcome::Silent,
      Err(e)
        if matches!(
          e.kind(),
          io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset
        ) =>
      {
        UdpClosedOutcome::Refused
      }
      Err(_) => UdpClosedOutcome::Silent,
    }
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert!(
    sim.contains(&UdpClosedOutcome::Refused) && sim.contains(&UdpClosedOutcome::Silent),
    "sim must cover both refused and silent UDP closed port; got {sim:?}"
  );
  assert_beside_real(
    "udp_connected_closed_port",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[
      (
        UdpClosedOutcome::Refused,
        "Linux reports ICMP Port Unreachable as ConnectionRefused on connected UDP",
      ),
      (
        UdpClosedOutcome::Silent,
        "some OSes or firewalls stay silent on datagrams to closed UDP ports",
      ),
    ],
  );
}

// --- Additional beside-real programs covering Letter H edge behaviours ---

#[test]
fn beside_real_30_tcp_drop_read_half_keeps_write_open() {
  async fn prog<N: Net>() -> (bool, Vec<u8>) {
    let ln = N::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let srv = N::Runtime::spawn(async move {
      let (mut s, _) = ln.accept().await.unwrap();
      N::Runtime::sleep(Duration::from_millis(15)).await;
      let write_ok = s.write_all(b"ignored-by-peer").await.is_ok();
      let _ = s.flush().await;
      let mut got = [0u8; 10];
      s.read_exact(&mut got).await.unwrap();
      (write_ok, got.to_vec())
    });

    let c = N::TcpStream::connect(addr).await.unwrap();
    let (rh, mut wh) = c.into_split();
    drop(rh);
    N::Runtime::sleep(Duration::from_millis(30)).await;
    wh.write_all(b"still-here").await.unwrap();
    wh.flush().await.unwrap();
    let res = srv.await.unwrap();
    drop(wh);
    res
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "tcp_drop_read_half_keeps_write",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_31_tcp_shutdown_read_discards_arriving_octets() {
  #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
  enum ShutReadOutcome {
    KeptWrite {
      write_ok: bool,
      read_zero: bool,
      reply: Vec<u8>,
    },
    Reset,
  }

  async fn prog<N: Net>() -> ShutReadOutcome {
    let ln = N::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let srv = N::Runtime::spawn(async move {
      let (mut s, _) = ln.accept().await.unwrap();
      N::Runtime::sleep(Duration::from_millis(20)).await;
      let write_ok = s.write_all(b"after-shut-read").await.is_ok();
      let _ = s.flush().await;
      let mut reply = Vec::new();
      match s.read_to_end(&mut reply).await {
        Ok(_) => Ok((write_ok, reply)),
        Err(e) if is_reset_like(e.kind()) => Err(()),
        Err(e) => panic!("unexpected server read error after shutdown(Read): {e:?}"),
      }
    });

    let mut c = N::TcpStream::connect(addr).await.unwrap();
    c.shutdown(Shutdown::Read).unwrap();
    N::Runtime::sleep(Duration::from_millis(40)).await;
    let mut z = [0u8; 8];
    let read_zero = match c.read(&mut z).await {
      Ok(0) => true,
      Ok(_) => false,
      Err(e) if is_reset_like(e.kind()) => {
        let _ = srv.await.unwrap();
        return ShutReadOutcome::Reset;
      }
      Err(e) => panic!("unexpected client read error after shutdown(Read): {e:?}"),
    };
    if let Err(e) = c.write_all(b"client-still-writes").await {
      assert!(
        is_reset_like(e.kind()),
        "unexpected client write error after shutdown(Read): {e:?}"
      );
      let _ = srv.await.unwrap();
      return ShutReadOutcome::Reset;
    }
    let _ = c.shutdown(Shutdown::Write);
    match srv.await.unwrap() {
      Ok((write_ok, reply)) => ShutReadOutcome::KeptWrite {
        write_ok,
        read_zero,
        reply,
      },
      Err(()) => ShutReadOutcome::Reset,
    }
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  #[cfg(not(windows))]
  assert_beside_real(
    "tcp_shutdown_read_and_octets",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
  // Winsock2 resets the TCP connection when peer data arrives after `shutdown(SD_RECEIVE)`,
  // whereas POSIX (and the simulator's section 5 contract) discards arriving octets without RST.
  #[cfg(windows)]
  {
    let expected = ShutReadOutcome::KeptWrite {
      write_ok: true,
      read_zero: true,
      reply: b"client-still-writes".to_vec(),
    };
    assert_eq!(sim, BTreeSet::from([expected.clone()]));
    for real in [run_tokio(prog::<TokioNet>), run_smol(prog::<SmolNet>)] {
      assert!(
        real == expected || real == ShutReadOutcome::Reset,
        "unexpected Windows shutdown(Read) outcome: {real:?}"
      );
    }
  }
}

#[test]
fn beside_real_32_two_tasks_in_accept_both_receive_connections() {
  async fn prog<N: Net>() -> Vec<Vec<u8>> {
    let ln = Arc::new(N::TcpListener::bind("127.0.0.1:0").await.unwrap());
    let addr = ln.local_addr().unwrap();
    let ln1 = ln.clone();
    let ln2 = ln.clone();
    let a1 = N::Runtime::spawn(async move {
      let (mut s, _) = ln1.accept().await.unwrap();
      let mut buf = [0u8; 3];
      s.read_exact(&mut buf).await.unwrap();
      buf.to_vec()
    });
    let a2 = N::Runtime::spawn(async move {
      let (mut s, _) = ln2.accept().await.unwrap();
      let mut buf = [0u8; 3];
      s.read_exact(&mut buf).await.unwrap();
      buf.to_vec()
    });
    N::Runtime::sleep(Duration::from_millis(20)).await;

    let mut c1 = N::TcpStream::connect(addr).await.unwrap();
    c1.write_all(b"one").await.unwrap();
    let mut c2 = N::TcpStream::connect(addr).await.unwrap();
    c2.write_all(b"two").await.unwrap();

    let mut got = vec![a1.await.unwrap(), a2.await.unwrap()];
    got.sort();
    got
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "two_tasks_in_accept",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_33_stranger_cannot_reach_connected_udp_socket() {
  async fn prog<N: Net>() -> (Vec<u8>, bool) {
    let peer = N::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let stranger = N::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let conn = N::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer_addr = peer.local_addr().unwrap();
    let conn_addr = conn.local_addr().unwrap();
    conn.connect(peer_addr).await.unwrap();

    stranger.send_to(b"intruder", conn_addr).await.unwrap();
    N::Runtime::sleep(Duration::from_millis(20)).await;
    peer.send_to(b"friend", conn_addr).await.unwrap();

    let mut buf = [0u8; 16];
    let (n, from) = conn.recv_from(&mut buf).await.unwrap();
    (buf[..n].to_vec(), from == peer_addr)
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "stranger_to_connected_udp",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_34_connect_dropped_after_success_closes_accepted_peer() {
  async fn prog<N: Net>() -> PeerResetOutcome {
    let ln = N::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = ln.local_addr().unwrap();
    let srv = N::Runtime::spawn(async move {
      let (mut s, _) = ln.accept().await.unwrap();
      let mut buf = [0u8; 8];
      match N::Runtime::timeout(Duration::from_secs(2), s.read(&mut buf)).await {
        Ok(Ok(0)) => PeerResetOutcome::Eof,
        Ok(Err(e)) if is_reset_like(e.kind()) => PeerResetOutcome::Reset,
        _ => PeerResetOutcome::Other,
      }
    });

    {
      let mut cfut = std::pin::pin!(N::TcpStream::connect(addr));
      let mut polled = false;
      let ready_stream = core::future::poll_fn(|cx| {
        if polled {
          return core::task::Poll::Ready(None);
        }
        polled = true;
        match cfut.as_mut().poll(cx) {
          core::task::Poll::Ready(res) => core::task::Poll::Ready(Some(res)),
          core::task::Poll::Pending => core::task::Poll::Ready(None),
        }
      })
      .await;
      if let Some(res) = ready_stream {
        drop(res.unwrap());
      } else {
        N::Runtime::sleep(Duration::from_millis(30)).await;
      }
    }

    srv.await.unwrap()
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "connect_dropped_after_success",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_35_sleep_reset_without_repoll_fires_at_new_deadline() {
  use core::{
    pin::Pin,
    task::{Context, Poll},
  };

  struct ResetWithoutRepoll<R: RuntimeLite> {
    sleep: Pin<Box<R::Sleep>>,
    phase: u8,
  }

  impl<R: RuntimeLite> Future for ResetWithoutRepoll<R> {
    type Output = bool;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<bool> {
      match self.phase {
        0 => {
          assert!(self.sleep.as_mut().poll(cx).is_pending());
          let target = R::now() + Duration::from_millis(20);
          self.sleep.as_mut().reset(target);
          self.phase = 1;
          Poll::Pending
        }
        1 => match self.sleep.as_mut().poll(cx) {
          Poll::Ready(_) => Poll::Ready(true),
          Poll::Pending => Poll::Pending,
        },
        _ => unreachable!(),
      }
    }
  }

  async fn prog<R: RuntimeLite>() -> bool {
    let fut = ResetWithoutRepoll::<R> {
      sleep: Box::pin(R::sleep(Duration::from_secs(10))),
      phase: 0,
    };
    R::timeout(Duration::from_secs(2), fut)
      .await
      .unwrap_or(false)
  }

  let sim = run_sim_outcomes(prog::<SimRuntime>);
  assert_beside_real(
    "sleep_reset_without_repoll",
    run_tokio(prog::<TokioRuntime>),
    run_smol(prog::<SmolRuntime>),
    &sim,
    &[],
  );
}

#[test]
fn beside_real_36_empty_udp_datagrams_deliver_zero_length() {
  async fn prog<N: Net>() -> (usize, bool) {
    let a = N::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let b = N::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let a_addr = a.local_addr().unwrap();
    let b_addr = b.local_addr().unwrap();
    a.send_to(&[], b_addr).await.unwrap();
    let mut buf = [0u8; 8];
    let (n, from) = b.recv_from(&mut buf).await.unwrap();
    (n, from == a_addr)
  }

  let sim = run_sim_outcomes(prog::<SimNet>);
  assert_beside_real(
    "empty_udp_datagrams",
    run_tokio(prog::<TokioNet>),
    run_smol(prog::<SmolNet>),
    &sim,
    &[],
  );
}
