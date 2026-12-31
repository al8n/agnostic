use core::{
  future::Future,
  ops::{Add, AddAssign, Sub, SubAssign},
  pin::Pin,
  task::{Context, Poll, Waker},
  time::Duration,
};
use std::{
  sync::{Arc, Mutex, OnceLock},
  time::Instant as StdInstant,
};

use agnostic_lite::time::{
  AsyncLocalDelay, AsyncLocalDelayExt, AsyncLocalInterval, AsyncLocalIntervalExt, AsyncLocalSleep,
  AsyncLocalSleepExt, AsyncLocalTimeout, AsyncTimeout, Elapsed, Instant,
};
use futures_util::stream::Stream;

use crate::world::{Due, Shared, current, lock};

/// One process-wide base so [`SimInstant`] can convert to [`std::time::Instant`] and back, as
/// [`agnostic_lite::time::Instant`] requires under `std`, without ever underflowing.
fn std_base() -> StdInstant {
  static BASE: OnceLock<StdInstant> = OnceLock::new();
  *BASE.get_or_init(StdInstant::now)
}

/// An instant on the simulator's monotonic clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SimInstant(pub(crate) Duration);

impl SimInstant {
  /// The uptime represented by this instant.
  #[inline]
  pub(crate) const fn uptime(self) -> Duration {
    self.0
  }
}

impl From<StdInstant> for SimInstant {
  fn from(instant: StdInstant) -> Self {
    Self(instant.saturating_duration_since(std_base()))
  }
}

impl From<SimInstant> for StdInstant {
  fn from(instant: SimInstant) -> Self {
    std_base() + instant.0
  }
}

impl Add<Duration> for SimInstant {
  type Output = Self;

  fn add(self, rhs: Duration) -> Self::Output {
    self
      .checked_add(rhs)
      .expect("overflow when adding duration to SimInstant")
  }
}

impl AddAssign<Duration> for SimInstant {
  fn add_assign(&mut self, rhs: Duration) {
    *self = *self + rhs;
  }
}

impl Sub<Duration> for SimInstant {
  type Output = Self;

  fn sub(self, rhs: Duration) -> Self::Output {
    self
      .checked_sub(rhs)
      .expect("underflow when subtracting duration from SimInstant")
  }
}

impl SubAssign<Duration> for SimInstant {
  fn sub_assign(&mut self, rhs: Duration) {
    *self = *self - rhs;
  }
}

impl Sub<SimInstant> for SimInstant {
  type Output = Duration;

  fn sub(self, rhs: SimInstant) -> Self::Output {
    self.saturating_duration_since(rhs)
  }
}

impl Instant for SimInstant {
  fn now() -> Self {
    let run = current();
    let d = run.shared.with(|st| {
      if st.creeping {
        st.now = st.now.saturating_add(Duration::from_nanos(1));
      }
      st.now
    });
    Self(d)
  }

  fn elapsed(&self) -> Duration {
    Self::now().saturating_duration_since(*self)
  }

  fn checked_add(&self, duration: Duration) -> Option<Self> {
    self.0.checked_add(duration).map(Self)
  }

  fn checked_sub(&self, duration: Duration) -> Option<Self> {
    self.0.checked_sub(duration).map(Self)
  }

  fn checked_duration_since(&self, earlier: Self) -> Option<Duration> {
    self.0.checked_sub(earlier.0)
  }
}

/// A sleep future on the simulator's clock.
pub struct SimSleep {
  shared: Arc<Shared>,
  deadline: SimInstant,
  key: Option<(Duration, u64)>,
}

impl core::fmt::Debug for SimSleep {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    f.debug_struct("SimSleep")
      .field("deadline", &self.deadline)
      .finish_non_exhaustive()
  }
}

impl SimSleep {
  pub(crate) fn new(deadline: SimInstant) -> Self {
    let run = current();
    Self {
      shared: run.shared.clone(),
      deadline,
      key: None,
    }
  }

  pub(crate) fn deadline(&self) -> SimInstant {
    self.deadline
  }

  pub(crate) fn clear_timer(&mut self) {
    let Some(key) = self.key.take() else {
      return;
    };
    let removed = self.shared.with(|st| st.due.remove(&key));
    drop(removed);
  }
}

impl Drop for SimSleep {
  fn drop(&mut self) {
    self.clear_timer();
  }
}

impl Future for SimSleep {
  type Output = SimInstant;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let this = self.get_mut();
    let (ready, removed) = this.shared.with(|st| {
      if st.over {
        return (false, None);
      }
      if st.now >= this.deadline.0 {
        let old = this.key.take().and_then(|k| st.due.remove(&k));
        return (true, old);
      }
      let old = this.key.take().and_then(|k| st.due.remove(&k));
      let id = st.next_id();
      let key = (this.deadline.0, id);
      st.due.insert(key, Due::Timer(cx.waker().clone()));
      this.key = Some(key);
      (false, old)
    });
    drop(removed);
    if ready {
      Poll::Ready(this.deadline)
    } else {
      Poll::Pending
    }
  }
}

impl AsyncLocalSleep for SimSleep {
  type Instant = SimInstant;

  fn reset(self: Pin<&mut Self>, deadline: Self::Instant) {
    let this = self.get_mut();
    this.clear_timer();
    this.deadline = deadline;
  }
}

impl AsyncLocalSleepExt for SimSleep {
  fn sleep_local(after: Duration) -> Self {
    let deadline = SimInstant::now() + after;
    Self::new(deadline)
  }

  fn sleep_local_until(deadline: Self::Instant) -> Self {
    Self::new(deadline)
  }
}

/// A periodic interval on the simulator's clock. Missed ticks fire one after the other and each
/// tick returns the instant at which it was due.
#[derive(Debug)]
pub struct SimInterval {
  sleep: SimSleep,
  period: Duration,
}

impl SimInterval {
  pub(crate) fn new(start: SimInstant, period: Duration) -> Self {
    assert!(!period.is_zero(), "interval period must be non-zero");
    Self {
      sleep: SimSleep::new(start),
      period,
    }
  }
}

impl Stream for SimInterval {
  type Item = SimInstant;

  fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    self.get_mut().poll_tick(cx).map(Some)
  }
}

impl AsyncLocalInterval for SimInterval {
  type Instant = SimInstant;

  fn reset(&mut self, interval: Duration) {
    let next = SimInstant::now() + interval;
    Pin::new(&mut self.sleep).reset(next);
  }

  fn reset_at(&mut self, instant: Self::Instant) {
    Pin::new(&mut self.sleep).reset(instant);
  }

  fn poll_tick(&mut self, cx: &mut Context<'_>) -> Poll<Self::Instant> {
    match Pin::new(&mut self.sleep).poll(cx) {
      Poll::Ready(due) => {
        let next = SimInstant(due.uptime().saturating_add(self.period));
        Pin::new(&mut self.sleep).reset(next);
        Poll::Ready(due)
      }
      Poll::Pending => Poll::Pending,
    }
  }
}

impl AsyncLocalIntervalExt for SimInterval {
  fn interval_local(period: Duration) -> Self {
    let start = SimInstant::now() + period;
    Self::new(start, period)
  }

  fn interval_local_at(start: Self::Instant, period: Duration) -> Self {
    Self::new(start, period)
  }
}

pin_project_lite::pin_project! {
  /// A timeout future on the simulator's clock. The wrapped future is always polled before the
  /// deadline is checked.
  #[derive(Debug)]
  pub struct SimTimeout<F> {
    #[pin]
    future: F,
    #[pin]
    sleep: SimSleep,
  }
}

impl<F: Future> Future for SimTimeout<F> {
  type Output = Result<F::Output, Elapsed>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let this = self.project();
    if let Poll::Ready(output) = this.future.poll(cx) {
      return Poll::Ready(Ok(output));
    }
    if this.sleep.poll(cx).is_ready() {
      Poll::Ready(Err(Elapsed))
    } else {
      Poll::Pending
    }
  }
}

impl<F: Future> AsyncLocalTimeout<F> for SimTimeout<F> {
  type Instant = SimInstant;

  fn timeout_local(timeout: Duration, fut: F) -> Self {
    Self {
      future: fut,
      sleep: SimSleep::sleep_local(timeout),
    }
  }

  fn timeout_local_at(deadline: Self::Instant, fut: F) -> Self {
    Self {
      future: fut,
      sleep: SimSleep::sleep_local_until(deadline),
    }
  }
}

impl<F: Future + Send> AsyncTimeout<F> for SimTimeout<F> {
  type Instant = SimInstant;

  fn timeout(timeout: Duration, fut: F) -> Self {
    <Self as AsyncLocalTimeout<F>>::timeout_local(timeout, fut)
  }

  fn timeout_at(deadline: Self::Instant, fut: F) -> Self {
    <Self as AsyncLocalTimeout<F>>::timeout_local_at(deadline, fut)
  }
}

struct DelayControl {
  aborted: bool,
  canceled: bool,
  waker: Option<Waker>,
}

pin_project_lite::pin_project! {
  /// A delayed future on the simulator's clock.
  pub struct SimDelay<F> {
    #[pin]
    future: F,
    #[pin]
    sleep: SimSleep,
    control: Arc<Mutex<DelayControl>>,
  }
}

impl<F: Future> Future for SimDelay<F> {
  type Output = Result<F::Output, agnostic_lite::time::Aborted>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let mut this = self.project();
    let (aborted, canceled) = {
      let guard = lock(this.control);
      (guard.aborted, guard.canceled)
    };
    if aborted {
      return Poll::Ready(Err(agnostic_lite::time::Aborted));
    }
    if !canceled {
      match this.sleep.as_mut().poll(cx) {
        Poll::Pending => {
          let old = {
            let mut guard = lock(this.control);
            if guard.aborted {
              return Poll::Ready(Err(agnostic_lite::time::Aborted));
            }
            guard.waker.replace(cx.waker().clone())
          };
          drop(old);
          return Poll::Pending;
        }
        Poll::Ready(_) => {
          lock(this.control).canceled = true;
        }
      }
    }
    this.future.poll(cx).map(Ok)
  }
}

impl<F: Future> AsyncLocalDelay<F> for SimDelay<F> {
  type Instant = SimInstant;

  fn abort(&self) {
    let waker = {
      let mut guard = lock(&self.control);
      guard.aborted = true;
      guard.waker.take()
    };
    if let Some(w) = waker {
      w.wake();
    }
  }

  fn cancel(&self) {
    let waker = {
      let mut guard = lock(&self.control);
      guard.canceled = true;
      guard.waker.take()
    };
    if let Some(w) = waker {
      w.wake();
    }
  }

  fn reset(self: Pin<&mut Self>, dur: Duration) {
    self.project().sleep.reset(SimInstant::now() + dur);
  }

  fn reset_at(self: Pin<&mut Self>, at: Self::Instant) {
    self.project().sleep.reset(at);
  }
}

impl<F: Future> AsyncLocalDelayExt<F> for SimDelay<F> {
  fn delay(dur: Duration, fut: F) -> Self {
    Self::delay_at(SimInstant::now() + dur, fut)
  }

  fn delay_at(at: Self::Instant, fut: F) -> Self {
    Self {
      future: fut,
      sleep: SimSleep::new(at),
      control: Arc::new(Mutex::new(DelayControl {
        aborted: false,
        canceled: false,
        waker: None,
      })),
    }
  }
}
