use core::{
  future::Future,
  pin::Pin,
  task::{Context, Poll, Waker},
  time::Duration,
};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::{
  AfterHandleError,
  spawner::Canceled,
  time::{AsyncLocalSleepExt, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
  Waiting,
  Running,
  Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
  Cancel,
  Abort,
}

struct State<I> {
  start: I,
  deadline: Option<I>,
  phase: Phase,
  expired: bool,
  stop: Option<Stop>,
  waker: Option<Waker>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
  m.lock().unwrap_or_else(|e| e.into_inner())
}

fn register_waker(slot: &mut Option<Waker>, cx: &Context<'_>) {
  match slot {
    Some(w) if w.will_wake(cx.waker()) => {}
    slot => *slot = Some(cx.waker().clone()),
  }
}

/// Minimum headroom required beyond a finite deadline so runtime timer-wheel rounding (e.g.
/// sub-millisecond upward rounding) cannot overflow the clock type.
const DEADLINE_HEADROOM: Duration = Duration::from_secs(1);

#[inline]
fn fit_deadline<I: Instant>(deadline: Option<I>) -> Option<I> {
  let deadline = deadline?;
  deadline.checked_add(DEADLINE_HEADROOM)?;
  Some(deadline)
}

/// Returns `start + duration` when it fits in `I` with at least one second of rounding headroom,
/// otherwise `None` ("never").
#[inline]
pub(crate) fn checked_deadline<I: Instant>(start: I, duration: Duration) -> Option<I> {
  fit_deadline(start.checked_add(duration))
}

/// Shared control block for a scheduled after-task: one lock, one state, one waker.
pub(crate) struct AfterControl<I> {
  state: Mutex<State<I>>,
}

impl<I: Instant> AfterControl<I> {
  pub(crate) fn new(start: I, deadline: Option<I>) -> Arc<Self> {
    Arc::new(Self {
      state: Mutex::new(State {
        start,
        deadline: fit_deadline(deadline),
        phase: Phase::Waiting,
        expired: false,
        stop: None,
        waker: None,
      }),
    })
  }

  /// Resets the deadline relative to `start` while waiting; a no-op once running or done.
  pub(crate) fn reset(&self, duration: Duration) {
    let waker = {
      let mut st = lock(&self.state);
      if st.phase != Phase::Waiting || st.stop.is_some() {
        return;
      }
      st.deadline = checked_deadline(st.start, duration);
      st.waker.take()
    };
    if let Some(w) = waker {
      w.wake();
    }
  }

  /// Records a stop request (`Cancel` or `Abort`) unless already done or stopped, and wakes the
  /// worker task.
  pub(crate) fn request_stop(&self, kind: Stop) {
    let waker = {
      let mut st = lock(&self.state);
      if st.phase == Phase::Done || st.stop.is_some() {
        return;
      }
      st.stop = Some(kind);
      st.waker.take()
    };
    if let Some(w) = waker {
      w.wake();
    }
  }

  #[inline]
  pub(crate) fn is_expired(&self) -> bool {
    lock(&self.state).expired
  }

  #[inline]
  pub(crate) fn is_finished(&self) -> bool {
    lock(&self.state).phase == Phase::Done
  }
}

enum PollStep<I> {
  Canceled,
  Wait(Option<I>),
  Run,
}

struct DoneGuard<I>(Arc<AfterControl<I>>);

impl<I> Drop for DoneGuard<I> {
  fn drop(&mut self) {
    let mut st = lock(&self.0.state);
    st.phase = Phase::Done;
    st.waker = None;
  }
}

/// Hand-polled task future shared across `tokio`, `smol`, and `wasm`.
#[pin_project::pin_project]
pub(crate) struct AfterTask<F, S, Now>
where
  S: AsyncLocalSleepExt,
{
  control: Arc<AfterControl<S::Instant>>,
  now: Now,
  #[pin]
  sleep: Option<S>,
  armed: Option<S::Instant>,
  #[pin]
  future: Option<F>,
  // Declared last so `sleep` and `future` drop before `Phase::Done` is published.
  _done: DoneGuard<S::Instant>,
}

impl<F, S, Now> AfterTask<F, S, Now>
where
  S: AsyncLocalSleepExt,
{
  pub(crate) fn new(control: Arc<AfterControl<S::Instant>>, future: F, now: Now) -> Self {
    let done = DoneGuard(Arc::clone(&control));
    Self {
      control,
      now,
      sleep: None,
      armed: None,
      future: Some(future),
      _done: done,
    }
  }
}

impl<F, S, Now> Future for AfterTask<F, S, Now>
where
  F: Future,
  S: AsyncLocalSleepExt,
  Now: Fn() -> S::Instant,
{
  type Output = Result<F::Output, Canceled>;

  fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    loop {
      let mut this = self.as_mut().project();
      let step = {
        let mut st = lock(&this.control.state);
        match st.phase {
          Phase::Done => return Poll::Ready(Err(Canceled)),
          Phase::Waiting => {
            if matches!(st.stop, Some(Stop::Cancel | Stop::Abort)) {
              st.phase = Phase::Done;
              st.waker = None;
              PollStep::Canceled
            } else if st.deadline.is_some_and(|deadline| deadline <= (this.now)()) {
              st.phase = Phase::Running;
              st.expired = true;
              register_waker(&mut st.waker, cx);
              PollStep::Run
            } else {
              register_waker(&mut st.waker, cx);
              PollStep::Wait(st.deadline)
            }
          }
          Phase::Running => {
            if matches!(st.stop, Some(Stop::Cancel | Stop::Abort)) {
              st.phase = Phase::Done;
              st.waker = None;
              PollStep::Canceled
            } else {
              register_waker(&mut st.waker, cx);
              PollStep::Run
            }
          }
        }
      };

      match step {
        PollStep::Canceled => {
          this.sleep.set(None);
          *this.armed = None;
          this.future.set(None);
          return Poll::Ready(Err(Canceled));
        }
        PollStep::Wait(None) => {
          this.sleep.set(None);
          *this.armed = None;
          return Poll::Pending;
        }
        PollStep::Wait(Some(deadline)) => {
          if *this.armed != Some(deadline) {
            if let Some(sleep) = this.sleep.as_mut().as_pin_mut() {
              sleep.reset(deadline);
            } else {
              this.sleep.set(Some(S::sleep_local_until(deadline)));
            }
            *this.armed = Some(deadline);
          }
          let sleep = this.sleep.as_mut().as_pin_mut().expect("sleep armed above");
          match sleep.poll(cx) {
            Poll::Ready(_) => {
              this.sleep.set(None);
              *this.armed = None;
              continue;
            }
            Poll::Pending => return Poll::Pending,
          }
        }
        PollStep::Run => {
          this.sleep.set(None);
          *this.armed = None;
          let fut = this
            .future
            .as_mut()
            .as_pin_mut()
            .expect("future present while running");
          match fut.poll(cx) {
            Poll::Ready(out) => {
              this.future.set(None);
              let mut st = lock(&this.control.state);
              st.phase = Phase::Done;
              st.waker = None;
              return Poll::Ready(Ok(out));
            }
            Poll::Pending => return Poll::Pending,
          }
        }
      }
    }
  }
}

/// Shared handle core combining [`AfterControl`] with the runtime's join handle.
///
/// Dropping this handle changes nothing in the shared state, so the task runs detached.
#[pin_project::pin_project]
pub(crate) struct AfterCore<I, H> {
  control: Arc<AfterControl<I>>,
  #[pin]
  handle: H,
}

impl<I: Instant, H> AfterCore<I, H> {
  pub(crate) fn new(control: Arc<AfterControl<I>>, handle: H) -> Self {
    Self { control, handle }
  }

  pub(crate) fn poll_join<O, E>(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
  ) -> Poll<Result<O, AfterHandleError<E>>>
  where
    H: Future<Output = Result<Result<O, Canceled>, E>>,
  {
    match self.project().handle.poll(cx) {
      Poll::Ready(Ok(Ok(v))) => Poll::Ready(Ok(v)),
      Poll::Ready(Ok(Err(Canceled))) => Poll::Ready(Err(AfterHandleError::Canceled)),
      Poll::Ready(Err(e)) => Poll::Ready(Err(AfterHandleError::Join(e))),
      Poll::Pending => Poll::Pending,
    }
  }

  pub(crate) async fn cancel<O, E>(self) -> Option<Result<O, AfterHandleError<E>>>
  where
    H: Future<Output = Result<Result<O, Canceled>, E>>,
  {
    self.control.request_stop(Stop::Cancel);
    match self.handle.await {
      Ok(Ok(v)) => Some(Ok(v)),
      Ok(Err(Canceled)) => None,
      Err(e) => Some(Err(AfterHandleError::Join(e))),
    }
  }

  #[inline]
  pub(crate) fn reset(&self, duration: Duration) {
    self.control.reset(duration);
  }

  #[cfg(any(feature = "smol", feature = "wasm", test))]
  #[inline]
  pub(crate) fn abort(self) {
    self.control.request_stop(Stop::Abort);
  }

  #[cfg(feature = "tokio")]
  #[inline]
  pub(crate) fn abort_with(self, f: impl FnOnce(H)) {
    self.control.request_stop(Stop::Abort);
    f(self.handle);
  }

  #[inline]
  pub(crate) fn is_expired(&self) -> bool {
    self.control.is_expired()
  }

  #[inline]
  pub(crate) fn is_finished(&self) -> bool {
    self.control.is_finished()
  }
}

#[cfg(any(feature = "smol", feature = "wasm", test))]
pub(crate) trait JoinErrorFactory {
  fn join_error() -> Self;
}

#[cfg(feature = "smol")]
impl JoinErrorFactory for ::smol::sync::oneshot::Canceled {
  #[inline]
  fn join_error() -> Self {
    Self
  }
}

#[cfg(feature = "wasm")]
impl JoinErrorFactory for crate::spawner::handle::JoinError {
  #[inline]
  fn join_error() -> Self {
    Self::new()
  }
}

#[cfg(any(feature = "smol", feature = "wasm", test))]
struct SlotInner<O> {
  outcome: Option<Result<O, Canceled>>,
  closed: bool,
  handle_dropped: bool,
  waker: Option<Waker>,
}

/// Lock-backed join handle for runtimes that spawn detached tasks (`smol`, `wasm`).
#[cfg(any(feature = "smol", feature = "wasm", test))]
pub(crate) struct SlotHandle<O, E> {
  inner: Arc<Mutex<SlotInner<O>>>,
  _err: core::marker::PhantomData<fn() -> E>,
}

#[cfg(any(feature = "smol", feature = "wasm", test))]
impl<O, E: JoinErrorFactory> Future for SlotHandle<O, E> {
  type Output = Result<Result<O, Canceled>, E>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let mut old_waker = None;
    let poll = {
      let mut inner = lock(&self.inner);
      if let Some(outcome) = inner.outcome.take() {
        Poll::Ready(Ok(outcome))
      } else if inner.closed {
        Poll::Ready(Err(E::join_error()))
      } else {
        let replace = inner
          .waker
          .as_ref()
          .is_none_or(|w| !w.will_wake(cx.waker()));
        if replace {
          old_waker = inner.waker.replace(cx.waker().clone());
        }
        Poll::Pending
      }
    };
    drop(old_waker);
    poll
  }
}

#[cfg(any(feature = "smol", feature = "wasm", test))]
impl<O, E> Drop for SlotHandle<O, E> {
  fn drop(&mut self) {
    let (waker, outcome) = {
      let mut inner = lock(&self.inner);
      inner.handle_dropped = true;
      (inner.waker.take(), inner.outcome.take())
    };
    drop(waker);
    drop(outcome);
  }
}

#[cfg(any(feature = "smol", feature = "wasm", test))]
struct SlotGuard<O> {
  slot: Arc<Mutex<SlotInner<O>>>,
  delivered: bool,
}

#[cfg(any(feature = "smol", feature = "wasm", test))]
impl<O> Drop for SlotGuard<O> {
  fn drop(&mut self) {
    if self.delivered {
      return;
    }
    let waker = {
      let mut inner = lock(&self.slot);
      inner.closed = true;
      inner.waker.take()
    };
    if let Some(w) = waker {
      w.wake();
    }
  }
}

#[cfg(any(feature = "smol", feature = "wasm", test))]
#[pin_project::pin_project]
pub(crate) struct SlotTask<T, O> {
  // Declared before `guard` so `task` (and its `DoneGuard`) drops before `SlotHandle` wakes.
  #[pin]
  task: Option<T>,
  guard: SlotGuard<O>,
}

#[cfg(any(feature = "smol", feature = "wasm", test))]
impl<T, O> Future for SlotTask<T, O>
where
  T: Future<Output = Result<O, Canceled>>,
{
  type Output = ();

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
    let mut this = self.project();
    let Some(task) = this.task.as_mut().as_pin_mut() else {
      return Poll::Ready(());
    };
    match task.poll(cx) {
      Poll::Ready(out) => {
        this.task.set(None);
        this.guard.delivered = true;
        let (waker, unclaimed) = {
          let mut inner = lock(&this.guard.slot);
          inner.closed = true;
          if inner.handle_dropped {
            (inner.waker.take(), Some(out))
          } else {
            inner.outcome = Some(out);
            (inner.waker.take(), None)
          }
        };
        if let Some(w) = waker {
          w.wake();
        }
        drop(unclaimed);
        Poll::Ready(())
      }
      Poll::Pending => Poll::Pending,
    }
  }
}

#[cfg(any(feature = "smol", feature = "wasm", test))]
pub(crate) struct SlotPair<F, S, Now, E>
where
  F: Future,
  S: AsyncLocalSleepExt,
{
  pub(crate) core: AfterCore<S::Instant, SlotHandle<F::Output, E>>,
  pub(crate) task: SlotTask<AfterTask<F, S, Now>, F::Output>,
}

#[cfg(any(feature = "smol", feature = "wasm", test))]
pub(crate) fn new_slot<F, S, Now, E>(
  start: S::Instant,
  deadline: Option<S::Instant>,
  future: F,
  now: Now,
) -> SlotPair<F, S, Now, E>
where
  F: Future,
  S: AsyncLocalSleepExt,
  Now: Fn() -> S::Instant,
{
  let control = AfterControl::new(start, deadline);
  let task = AfterTask::new(Arc::clone(&control), future, now);
  let slot = Arc::new(Mutex::new(SlotInner {
    outcome: None,
    closed: false,
    handle_dropped: false,
    waker: None,
  }));
  let handle = SlotHandle {
    inner: Arc::clone(&slot),
    _err: core::marker::PhantomData,
  };
  let slot_task = SlotTask {
    task: Some(task),
    guard: SlotGuard {
      slot,
      delivered: false,
    },
  };
  SlotPair {
    core: AfterCore::new(control, handle),
    task: slot_task,
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use core::{
    cell::Cell,
    ops::{Add, AddAssign, Sub, SubAssign},
  };
  use std::{
    sync::{
      OnceLock,
      atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::Wake,
    time::Instant as StdInstant,
  };

  use crate::time::AsyncLocalSleep;

  thread_local! {
    static FAKE_NOW: Cell<Duration> = const { Cell::new(Duration::ZERO) };
  }

  fn fake_now() -> FakeInstant {
    FakeInstant(FAKE_NOW.with(Cell::get))
  }

  fn set_fake_now(d: Duration) {
    FAKE_NOW.with(|c| c.set(d));
  }

  fn advance_fake(d: Duration) {
    FAKE_NOW.with(|c| c.set(c.get().saturating_add(d)));
  }

  fn std_base() -> StdInstant {
    static BASE: OnceLock<StdInstant> = OnceLock::new();
    *BASE.get_or_init(StdInstant::now)
  }

  #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
  struct FakeInstant(Duration);

  impl From<StdInstant> for FakeInstant {
    fn from(i: StdInstant) -> Self {
      Self(i.saturating_duration_since(std_base()))
    }
  }

  impl From<FakeInstant> for StdInstant {
    fn from(i: FakeInstant) -> Self {
      std_base() + i.0
    }
  }

  impl Add<Duration> for FakeInstant {
    type Output = Self;
    fn add(self, rhs: Duration) -> Self {
      Self(self.0.checked_add(rhs).expect("FakeInstant overflow"))
    }
  }

  impl AddAssign<Duration> for FakeInstant {
    fn add_assign(&mut self, rhs: Duration) {
      *self = *self + rhs;
    }
  }

  impl Sub<FakeInstant> for FakeInstant {
    type Output = Duration;
    fn sub(self, rhs: FakeInstant) -> Duration {
      self.0.saturating_sub(rhs.0)
    }
  }

  impl Sub<Duration> for FakeInstant {
    type Output = Self;
    fn sub(self, rhs: Duration) -> Self {
      Self(self.0.saturating_sub(rhs))
    }
  }

  impl SubAssign<Duration> for FakeInstant {
    fn sub_assign(&mut self, rhs: Duration) {
      *self = *self - rhs;
    }
  }

  impl Instant for FakeInstant {
    fn now() -> Self {
      fake_now()
    }
    fn elapsed(&self) -> Duration {
      fake_now().0.saturating_sub(self.0)
    }
    fn checked_add(&self, duration: Duration) -> Option<Self> {
      // Cap below Duration::MAX so reset(Duration::MAX) always produces None even at t=0.
      if duration == Duration::MAX {
        return None;
      }
      self.0.checked_add(duration).map(Self)
    }
    fn checked_sub(&self, duration: Duration) -> Option<Self> {
      self.0.checked_sub(duration).map(Self)
    }
    fn checked_duration_since(&self, earlier: Self) -> Option<Duration> {
      self.0.checked_sub(earlier.0)
    }
  }

  struct FakeSleep {
    deadline: FakeInstant,
  }

  impl Future for FakeSleep {
    type Output = FakeInstant;
    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<FakeInstant> {
      if fake_now() >= self.deadline {
        Poll::Ready(self.deadline)
      } else {
        Poll::Pending
      }
    }
  }

  impl AsyncLocalSleep for FakeSleep {
    type Instant = FakeInstant;
    fn reset(mut self: Pin<&mut Self>, deadline: FakeInstant) {
      self.deadline = deadline;
    }
  }

  impl AsyncLocalSleepExt for FakeSleep {
    fn sleep_local(after: Duration) -> Self {
      Self {
        deadline: fake_now() + after,
      }
    }
    fn sleep_local_until(deadline: FakeInstant) -> Self {
      Self { deadline }
    }
  }

  impl JoinErrorFactory for () {
    fn join_error() -> Self {}
  }

  struct CountWaker(AtomicUsize);
  impl CountWaker {
    fn new() -> Arc<Self> {
      Arc::new(Self(AtomicUsize::new(0)))
    }
    fn count(&self) -> usize {
      self.0.load(Ordering::SeqCst)
    }
  }
  impl Wake for CountWaker {
    fn wake(self: Arc<Self>) {
      self.0.fetch_add(1, Ordering::SeqCst);
    }
    fn wake_by_ref(self: &Arc<Self>) {
      self.0.fetch_add(1, Ordering::SeqCst);
    }
  }

  /// Controlled user future that can stay pending, complete with a value, or invoke an on-poll
  /// hook (to exercise races inside `fut.poll()`).
  struct ControlledFut {
    ready: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
    on_poll: Option<Box<dyn FnMut() + Send>>,
    value: u32,
  }

  impl Drop for ControlledFut {
    fn drop(&mut self) {
      self.dropped.store(true, Ordering::SeqCst);
    }
  }

  impl Future for ControlledFut {
    type Output = u32;
    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<u32> {
      self.started.store(true, Ordering::SeqCst);
      if let Some(hook) = self.on_poll.as_mut() {
        hook();
      }
      if self.ready.load(Ordering::SeqCst) {
        Poll::Ready(self.value)
      } else {
        Poll::Pending
      }
    }
  }

  #[test]
  fn manual_reset_before_expiry_wins_atomically_over_stale_sleep_wake() {
    set_fake_now(Duration::ZERO);
    let started = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicBool::new(true));
    let fut = ControlledFut {
      ready,
      started: Arc::clone(&started),
      dropped,
      on_poll: None,
      value: 11,
    };

    let start = fake_now();
    let SlotPair { core: handle, task } = new_slot::<_, FakeSleep, _, ()>(
      start,
      start.checked_add(Duration::from_secs(1)),
      fut,
      fake_now,
    );
    let mut task = std::pin::pin!(task);
    let w = CountWaker::new();
    let waker = Waker::from(Arc::clone(&w));
    let mut cx = Context::from_waker(&waker);

    // Poll at t=0: arms sleep to t=1s.
    assert!(task.as_mut().poll(&mut cx).is_pending());
    assert!(!started.load(Ordering::SeqCst));

    // At t=0.8s, reset to 10s (before the 1s sleep expires).
    set_fake_now(Duration::from_millis(800));
    handle.reset(Duration::from_secs(10));
    assert!(w.count() >= 1);

    // Task does not resume until t=1.1s (past the stale 1s deadline!):
    // under the single lock it must observe deadline = 10s > 1.1s and stay Waiting.
    set_fake_now(Duration::from_millis(1_100));
    assert!(task.as_mut().poll(&mut cx).is_pending());
    assert!(!started.load(Ordering::SeqCst));
    assert!(!handle.is_expired());
    assert!(!handle.is_finished());

    // At t=10s it expires and completes.
    set_fake_now(Duration::from_secs(10));
    assert!(task.as_mut().poll(&mut cx).is_ready());
    assert!(started.load(Ordering::SeqCst));
    assert!(handle.is_expired());
    assert!(handle.is_finished());
    let mut h = std::pin::pin!(handle);
    assert!(matches!(h.as_mut().poll_join(&mut cx), Poll::Ready(Ok(11))));
  }

  #[test]
  fn manual_cancel_loses_race_to_completion_and_returns_value() {
    set_fake_now(Duration::ZERO);
    let started = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(AtomicBool::new(true));

    let start = fake_now();
    let control = AfterControl::new(start, Some(start));
    let control_in_poll = Arc::clone(&control);
    let fut = ControlledFut {
      ready,
      started,
      dropped,
      // Simulate `cancel()` arriving concurrently while `fut.poll()` is finishing with Ready(42).
      on_poll: Some(Box::new(move || {
        control_in_poll.request_stop(Stop::Cancel);
      })),
      value: 42,
    };

    let task = AfterTask::<_, FakeSleep, _>::new(Arc::clone(&control), fut, fake_now);
    let slot = Arc::new(Mutex::new(SlotInner {
      outcome: None,
      closed: false,
      handle_dropped: false,
      waker: None,
    }));
    let handle = AfterCore::new(
      control,
      SlotHandle::<u32, ()> {
        inner: Arc::clone(&slot),
        _err: core::marker::PhantomData,
      },
    );
    let mut task = std::pin::pin!(SlotTask {
      task: Some(task),
      guard: SlotGuard {
        slot,
        delivered: false,
      },
    });
    let w = CountWaker::new();
    let waker = Waker::from(w);
    let mut cx = Context::from_waker(&waker);

    assert!(task.as_mut().poll(&mut cx).is_ready());
    let mut cancel_fut = std::pin::pin!(handle.cancel());
    match cancel_fut.as_mut().poll(&mut cx) {
      Poll::Ready(Some(Ok(42))) => {}
      other => panic!("expected Some(Ok(42)) when completion wins race, got {other:?}"),
    }
  }

  #[test]
  fn manual_detach_cancel_abort_duration_max_and_running_resets() {
    set_fake_now(Duration::ZERO);

    // 1. Reset + detach preserves new deadline.
    let started = Arc::new(AtomicBool::new(false));
    let start = fake_now();
    let SlotPair { core: handle, task } = new_slot::<_, FakeSleep, _, ()>(
      start,
      start.checked_add(Duration::from_secs(1)),
      ControlledFut {
        ready: Arc::new(AtomicBool::new(true)),
        started: Arc::clone(&started),
        dropped: Arc::new(AtomicBool::new(false)),
        on_poll: None,
        value: 1,
      },
      fake_now,
    );
    let mut task = std::pin::pin!(task);
    let w = CountWaker::new();
    let waker = Waker::from(Arc::clone(&w));
    let mut cx = Context::from_waker(&waker);
    handle.reset(Duration::from_secs(5));
    drop(handle);
    set_fake_now(Duration::from_secs(2));
    assert!(task.as_mut().poll(&mut cx).is_pending());
    assert!(!started.load(Ordering::SeqCst));
    set_fake_now(Duration::from_secs(5));
    assert!(task.as_mut().poll(&mut cx).is_ready());
    assert!(started.load(Ordering::SeqCst));

    // 2. Duration::MAX waits forever, then cancel ends it cleanly.
    set_fake_now(Duration::ZERO);
    let started2 = Arc::new(AtomicBool::new(false));
    let start2 = fake_now();
    let SlotPair {
      core: handle2,
      task: task2,
    } = new_slot::<_, FakeSleep, _, ()>(
      start2,
      start2.checked_add(Duration::from_secs(1)),
      ControlledFut {
        ready: Arc::new(AtomicBool::new(true)),
        started: Arc::clone(&started2),
        dropped: Arc::new(AtomicBool::new(false)),
        on_poll: None,
        value: 2,
      },
      fake_now,
    );
    let mut task2 = std::pin::pin!(task2);
    assert!(task2.as_mut().poll(&mut cx).is_pending());
    handle2.reset(Duration::MAX);
    set_fake_now(Duration::from_secs(1_000_000));
    assert!(task2.as_mut().poll(&mut cx).is_pending());
    assert!(!started2.load(Ordering::SeqCst));
    assert!(!handle2.is_expired());
    assert!(!handle2.is_finished());

    let mut cancel2 = std::pin::pin!(handle2.cancel());
    assert!(cancel2.as_mut().poll(&mut cx).is_pending());
    assert!(task2.as_mut().poll(&mut cx).is_ready());
    assert!(matches!(cancel2.as_mut().poll(&mut cx), Poll::Ready(None)));
    assert!(!started2.load(Ordering::SeqCst));

    // 3. Repeated resets while Running are ignored and abort stops before next poll.
    set_fake_now(Duration::ZERO);
    let ready3 = Arc::new(AtomicBool::new(false));
    let dropped3 = Arc::new(AtomicBool::new(false));
    let start3 = fake_now();
    let SlotPair {
      core: handle3,
      task: task3,
    } = new_slot::<_, FakeSleep, _, ()>(
      start3,
      Some(start3),
      ControlledFut {
        ready: ready3,
        started: Arc::new(AtomicBool::new(false)),
        dropped: Arc::clone(&dropped3),
        on_poll: None,
        value: 3,
      },
      fake_now,
    );
    let mut task3 = std::pin::pin!(task3);
    assert!(task3.as_mut().poll(&mut cx).is_pending());
    assert!(handle3.is_expired());
    for i in 0..500u64 {
      handle3.reset(Duration::from_millis(i));
    }
    handle3.abort();
    assert!(task3.as_mut().poll(&mut cx).is_ready());
    assert!(dropped3.load(Ordering::SeqCst));
  }

  /// Ten-line reference model checked against random sequences of reset, cancel, abort, detach,
  /// time advance, task polls, and user-future completion.
  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  struct Model {
    start: Duration,
    deadline: Option<Duration>,
    phase: Phase,
    expired: bool,
    stopped: bool,
    value_ready: bool,
    outcome: Option<Option<u32>>,
  }

  impl Model {
    fn reset(&mut self, d: Duration) {
      if self.phase == Phase::Waiting && !self.stopped {
        self.deadline = (d != Duration::MAX)
          .then(|| self.start.checked_add(d))
          .flatten();
      }
    }
    fn stop(&mut self) {
      if self.phase != Phase::Done {
        self.stopped = true;
      }
    }
    fn poll(&mut self, now: Duration) {
      if self.phase == Phase::Done {
        return;
      }
      if self.stopped {
        self.phase = Phase::Done;
        self.outcome = Some(None);
        return;
      }
      if self.phase == Phase::Waiting && self.deadline.is_some_and(|d| d <= now) {
        self.phase = Phase::Running;
        self.expired = true;
      }
      if self.phase == Phase::Running && self.value_ready {
        self.phase = Phase::Done;
        self.outcome = Some(Some(77));
      }
    }
  }

  #[test]
  fn randomized_sequences_match_ten_line_model() {
    for seed in 0..500u64 {
      let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1);
      let mut next_u64 = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
      };

      set_fake_now(Duration::ZERO);
      let init_ms = (next_u64() % 20) * 10;
      let init_dur = Duration::from_millis(init_ms);
      let ready = Arc::new(AtomicBool::new(false));
      let started = Arc::new(AtomicBool::new(false));
      let dropped = Arc::new(AtomicBool::new(false));
      let start = fake_now();

      let SlotPair { core: handle, task } = new_slot::<_, FakeSleep, _, ()>(
        start,
        start.checked_add(init_dur),
        ControlledFut {
          ready: Arc::clone(&ready),
          started: Arc::clone(&started),
          dropped: Arc::clone(&dropped),
          on_poll: None,
          value: 77,
        },
        fake_now,
      );
      let control = Arc::clone(&handle.control);
      let mut handle = Some(handle);
      type CancelFut = Pin<Box<dyn Future<Output = Option<Result<u32, AfterHandleError<()>>>>>>;
      let mut cancel_fut: Option<CancelFut> = None;
      let mut cancel_outcome: Option<Option<u32>> = None;
      let mut task = std::pin::pin!(task);
      let mut task_done = false;
      let w = CountWaker::new();
      let waker = Waker::from(w);
      let mut cx = Context::from_waker(&waker);

      let mut model = Model {
        start: Duration::ZERO,
        deadline: Some(init_dur),
        phase: Phase::Waiting,
        expired: false,
        stopped: false,
        value_ready: false,
        outcome: None,
      };

      for _ in 0..60 {
        match next_u64() % 8 {
          0 => {
            // Reset to a finite duration relative to start.
            let d = Duration::from_millis((next_u64() % 30) * 10);
            if let Some(h) = handle.as_ref() {
              h.reset(d);
              model.reset(d);
            }
          }
          1 => {
            // Reset to Duration::MAX.
            if let Some(h) = handle.as_ref() {
              h.reset(Duration::MAX);
              model.reset(Duration::MAX);
            }
          }
          2 => {
            // Cancel (consumes handle).
            if let Some(h) = handle.take() {
              let mut cf = Box::pin(h.cancel());
              match cf.as_mut().poll(&mut cx) {
                Poll::Ready(Some(Ok(v))) => cancel_outcome = Some(Some(v)),
                Poll::Ready(None) => cancel_outcome = Some(None),
                Poll::Ready(other) => {
                  panic!("seed {seed}: unexpected immediate cancel outcome {other:?}")
                }
                Poll::Pending => cancel_fut = Some(cf),
              }
              model.stop();
            }
          }
          3 => {
            // Abort (consumes handle).
            if let Some(h) = handle.take() {
              h.abort();
              model.stop();
            }
          }
          4 => {
            // Detach / drop handle (changes nothing in model).
            handle.take();
          }
          5 => {
            // Advance fake clock.
            let dt = Duration::from_millis((next_u64() % 15) * 10);
            advance_fake(dt);
          }
          6 => {
            // Make user future ready.
            ready.store(true, Ordering::SeqCst);
            model.value_ready = true;
          }
          _ => {
            // Poll the task.
            if !task_done {
              if task.as_mut().poll(&mut cx).is_ready() {
                task_done = true;
              }
              model.poll(fake_now().0);
            }
          }
        }

        assert_eq!(control.is_expired(), model.expired, "seed {seed}: expired");
        assert_eq!(
          control.is_finished(),
          model.phase == Phase::Done,
          "seed {seed}: finished"
        );
        assert_eq!(
          started.load(Ordering::SeqCst),
          model.expired,
          "seed {seed}: started"
        );
        if model.phase == Phase::Done {
          assert!(dropped.load(Ordering::SeqCst), "seed {seed}: dropped");
        }
      }

      // Finish driving if stopped or deadline finite & ready, and verify cancel outcome matches.
      if !task_done && (model.stopped || (model.phase == Phase::Running && model.value_ready)) {
        assert!(task.as_mut().poll(&mut cx).is_ready());
        task_done = true;
        model.poll(fake_now().0);
      }
      if task_done {
        if let Some(got) = cancel_outcome {
          assert_eq!(Some(got), model.outcome, "seed {seed}: cancel outcome");
        } else if let Some(cf) = cancel_fut.as_mut() {
          let got = match cf.as_mut().poll(&mut cx) {
            Poll::Ready(Some(Ok(v))) => Some(v),
            Poll::Ready(None) => None,
            other => panic!("seed {seed}: unexpected cancel outcome {other:?}"),
          };
          assert_eq!(Some(got), model.outcome, "seed {seed}: cancel outcome");
        }
        if let Some(h) = handle.as_mut() {
          let mut h = Pin::new(h);
          let got = match h.as_mut().poll_join(&mut cx) {
            Poll::Ready(Ok(v)) => Some(v),
            Poll::Ready(Err(AfterHandleError::Canceled)) => None,
            other => panic!("seed {seed}: unexpected join outcome {other:?}"),
          };
          assert_eq!(Some(got), model.outcome, "seed {seed}: join outcome");
        }
      }
    }
  }

  #[test]
  fn slot_handle_drops_waker_outside_lock_on_replace_and_drop() {
    struct ReentrantWake {
      slot: Arc<Mutex<SlotInner<u32>>>,
      dropped: Arc<AtomicUsize>,
    }

    impl Wake for ReentrantWake {
      fn wake(self: Arc<Self>) {}
    }

    impl Drop for ReentrantWake {
      fn drop(&mut self) {
        // Re-acquiring the slot lock during waker drop deadlocks if dropped while holding it.
        let _guard = lock(&self.slot);
        self.dropped.fetch_add(1, Ordering::SeqCst);
      }
    }

    set_fake_now(Duration::ZERO);
    let SlotPair {
      mut core,
      task: _task,
    } = new_slot::<_, FakeSleep, _, ()>(
      FakeInstant(Duration::ZERO),
      Some(FakeInstant(Duration::from_secs(10))),
      core::future::pending::<u32>(),
      fake_now,
    );

    let slot_ref = Arc::clone(&core.handle.inner);
    let dropped = Arc::new(AtomicUsize::new(0));

    let w1 = Waker::from(Arc::new(ReentrantWake {
      slot: Arc::clone(&slot_ref),
      dropped: Arc::clone(&dropped),
    }));
    let mut cx1 = Context::from_waker(&w1);
    assert!(Pin::new(&mut core).poll_join(&mut cx1).is_pending());

    // Re-polling with a waker that satisfies `will_wake` keeps the stored waker intact.
    let w1_dup = w1.clone();
    let mut cx1_dup = Context::from_waker(&w1_dup);
    assert!(Pin::new(&mut core).poll_join(&mut cx1_dup).is_pending());
    drop(w1_dup);
    drop(w1);
    assert_eq!(dropped.load(Ordering::SeqCst), 0);

    // Replacing with a distinct waker drops the first waker outside the slot lock.
    let w2 = Waker::from(Arc::new(ReentrantWake {
      slot: Arc::clone(&slot_ref),
      dropped: Arc::clone(&dropped),
    }));
    let mut cx2 = Context::from_waker(&w2);
    assert!(Pin::new(&mut core).poll_join(&mut cx2).is_pending());
    assert_eq!(dropped.load(Ordering::SeqCst), 1);

    // Dropping the handle releases the second waker outside the slot lock even while `_task` lives.
    drop(w2);
    drop(core);
    assert_eq!(dropped.load(Ordering::SeqCst), 2);
  }

  #[test]
  fn slot_drops_unclaimed_output_where_noticed_not_on_task_drop() {
    struct PanicOnDrop(Arc<AtomicUsize>);

    impl Drop for PanicOnDrop {
      fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        panic!("unclaimed output drop panic");
      }
    }

    // (a) Handle goes first: the task drops the unclaimed output inside `poll`, not on task drop.
    set_fake_now(Duration::ZERO);
    let drops = Arc::new(AtomicUsize::new(0));
    let SlotPair { core, task } = new_slot::<_, FakeSleep, _, ()>(
      FakeInstant(Duration::ZERO),
      Some(FakeInstant(Duration::ZERO)),
      core::future::ready(PanicOnDrop(Arc::clone(&drops))),
      fake_now,
    );
    drop(core);
    let waker = Waker::from(CountWaker::new());
    let mut cx = Context::from_waker(&waker);
    let mut task = Box::pin(task);
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      let _ = task.as_mut().poll(&mut cx);
    }));
    assert!(
      res.is_err(),
      "dropping unclaimed output must unwind inside poll"
    );
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    drop(task);
    assert_eq!(drops.load(Ordering::SeqCst), 1);

    // (b) Task finishes first, then handle goes: the handle drops the unclaimed output in `Drop`.
    set_fake_now(Duration::ZERO);
    let drops = Arc::new(AtomicUsize::new(0));
    let SlotPair { core, task } = new_slot::<_, FakeSleep, _, ()>(
      FakeInstant(Duration::ZERO),
      Some(FakeInstant(Duration::ZERO)),
      core::future::ready(PanicOnDrop(Arc::clone(&drops))),
      fake_now,
    );
    let mut task = Box::pin(task);
    assert!(task.as_mut().poll(&mut cx).is_ready());
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
      drop(core);
    }));
    assert!(
      res.is_err(),
      "dropping handle with unclaimed output must drop it in handle Drop"
    );
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    drop(task);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
  }
}
