use core::{future::Future, time::Duration};
use std::{
  io,
  net::{IpAddr, SocketAddr},
};

use agnostic_lite::{
  LocalRuntimeLite, RandomError, RuntimeLite, Yielder,
  time::{
    AsyncIntervalExt, AsyncLocalDelayExt, AsyncLocalIntervalExt, AsyncLocalSleepExt,
    AsyncLocalTimeout, AsyncSleepExt, AsyncTimeout,
  },
};

use crate::{
  clock::{SimDelay, SimInstant, SimInterval, SimSleep, SimTimeout},
  options::Options,
  sim::Sim,
  task::SimSpawner,
  world::{Note, current, try_current},
};

/// A deterministic single-threaded runtime implementing [`RuntimeLite`].
///
/// The type carries no state; every call reaches the current thread's active [`Sim::run`] run,
/// and panics outside of one (except [`block_on`](LocalRuntimeLite::block_on), which starts a
/// run with seed `0`).
#[derive(Debug, Default, Clone, Copy)]
pub struct SimRuntime;

impl core::fmt::Display for SimRuntime {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    f.write_str("sim")
  }
}

impl LocalRuntimeLite for SimRuntime {
  type LocalSpawner = SimSpawner;
  type BlockingSpawner = SimSpawner;
  type Instant = SimInstant;
  type LocalInterval = SimInterval;
  type LocalSleep = SimSleep;
  type LocalDelay<F>
    = SimDelay<F>
  where
    F: Future;
  type LocalTimeout<F>
    = SimTimeout<F>
  where
    F: Future;

  fn new() -> Self {
    Self
  }

  fn name() -> &'static str {
    "sim"
  }

  fn fqname() -> &'static str {
    "agnostic_sim::SimRuntime"
  }

  fn block_on<F: Future>(f: F) -> F::Output {
    if let Some(run) = try_current() {
      if run.in_closure.get() {
        panic!(
          "agnostic-sim: block_on cannot run inside a spawn_blocking closure (design section 6: \
           the simulator thread is occupied and cannot poll tasks; simulated threads come in part D)"
        );
      }
      panic!("agnostic-sim: block_on cannot be nested inside a running Sim::run");
    }
    // `f` is not required to be `'static` by `LocalRuntimeLite::block_on`; drive it directly on
    // a seed-0 run without boxing it into `'static`.
    Sim::new(Options::new(0)).block_on_unboxed(f)
  }

  fn unix_time() -> Option<Duration> {
    let run = current();
    Some(run.shared.with(|st| st.unix_time()))
  }

  fn fill_random(out: &mut [u8]) -> Result<(), RandomError> {
    let run = current();
    run.shared.with(|st| {
      if st.no_chance {
        st.count(crate::world::Fault::FillRandomRefused);
        st.note(Note::Refused);
        st.trace("fill_random_refused");
        return Err(RandomError::unavailable());
      }
      let mut chunks = out.chunks_exact_mut(8);
      for chunk in chunks.by_ref() {
        chunk.copy_from_slice(&st.program.next_u64().to_le_bytes());
      }
      let rem = chunks.into_remainder();
      if !rem.is_empty() {
        let word = st.program.next_u64().to_le_bytes();
        rem.copy_from_slice(&word[..rem.len()]);
      }
      st.digest.bytes(out);
      st.trace("fill_random");
      Ok(())
    })
  }

  fn lookup(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    let run = current();
    if let Ok(ip) = host.parse::<IpAddr>() {
      return Ok(vec![SocketAddr::new(ip, port)]);
    }
    if run.in_closure.get() {
      run.closure_did_lookup.set(true);
    }
    let resolved = run.shared.with(|st| {
      st.digest.feed(b'L', u64::from(port));
      st.digest.bytes(host.as_bytes());
      st.trace("lookup");
      st.dns.get(host).cloned()
    });
    match resolved {
      Some(ips) if !ips.is_empty() => Ok(
        ips
          .into_iter()
          .map(|ip| SocketAddr::new(ip, port))
          .collect(),
      ),
      _ => Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("failed to lookup address information: unknown host {host}"),
      )),
    }
  }

  fn interval_local(interval: Duration) -> Self::LocalInterval {
    SimInterval::interval_local(interval)
  }

  fn interval_local_at(start: Self::Instant, period: Duration) -> Self::LocalInterval {
    SimInterval::interval_local_at(start, period)
  }

  fn sleep_local(duration: Duration) -> Self::LocalSleep {
    SimSleep::sleep_local(duration)
  }

  fn sleep_local_until(instant: Self::Instant) -> Self::LocalSleep {
    SimSleep::sleep_local_until(instant)
  }

  fn delay_local<F>(duration: Duration, fut: F) -> Self::LocalDelay<F>
  where
    F: Future,
  {
    <SimDelay<F> as AsyncLocalDelayExt<F>>::delay(duration, fut)
  }

  fn delay_local_at<F>(deadline: Self::Instant, fut: F) -> Self::LocalDelay<F>
  where
    F: Future,
  {
    <SimDelay<F> as AsyncLocalDelayExt<F>>::delay_at(deadline, fut)
  }

  fn timeout_local<F>(duration: Duration, future: F) -> Self::LocalTimeout<F>
  where
    F: Future,
  {
    SimTimeout::timeout_local(duration, future)
  }

  fn timeout_local_at<F>(deadline: Self::Instant, future: F) -> Self::LocalTimeout<F>
  where
    F: Future,
  {
    SimTimeout::timeout_local_at(deadline, future)
  }
}

impl RuntimeLite for SimRuntime {
  type Spawner = SimSpawner;
  type AfterSpawner = SimSpawner;
  type Interval = SimInterval;
  type Sleep = SimSleep;
  type Delay<F>
    = SimDelay<F>
  where
    F: Future + Send;
  type Timeout<F>
    = SimTimeout<F>
  where
    F: Future + Send;

  fn yield_now() -> impl Future<Output = ()> + Send {
    SimSpawner::yield_now()
  }

  fn interval(interval: Duration) -> Self::Interval {
    SimInterval::interval(interval)
  }

  fn interval_at(start: Self::Instant, period: Duration) -> Self::Interval {
    SimInterval::interval_at(start, period)
  }

  fn sleep(duration: Duration) -> Self::Sleep {
    SimSleep::sleep(duration)
  }

  fn sleep_until(instant: Self::Instant) -> Self::Sleep {
    SimSleep::sleep_until(instant)
  }

  fn delay<F>(duration: Duration, fut: F) -> Self::Delay<F>
  where
    F: Future + Send,
  {
    <SimDelay<F> as AsyncLocalDelayExt<F>>::delay(duration, fut)
  }

  fn delay_at<F>(deadline: Self::Instant, fut: F) -> Self::Delay<F>
  where
    F: Future + Send,
  {
    <SimDelay<F> as AsyncLocalDelayExt<F>>::delay_at(deadline, fut)
  }

  fn timeout<F>(duration: Duration, future: F) -> Self::Timeout<F>
  where
    F: Future + Send,
  {
    SimTimeout::timeout(duration, future)
  }

  fn timeout_at<F>(deadline: Self::Instant, future: F) -> Self::Timeout<F>
  where
    F: Future + Send,
  {
    SimTimeout::timeout_at(deadline, future)
  }
}
