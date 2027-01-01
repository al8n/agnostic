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

/// Shared control block for a scheduled after-task: one lock, one state, one waker.
pub(crate) struct AfterControl<I> {
  state: Mutex<State<I>>,
}

impl<I: Instant> AfterControl<I> {
  pub(crate) fn new(start: I, deadline: Option<I>) -> Arc<Self> {
    Arc::new(Self {
      state: Mutex::new(State {
        start,
        deadline,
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
      st.deadline = st.start.checked_add(duration);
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
    let mut inner = lock(&self.inner);
    if let Some(outcome) = inner.outcome.take() {
      return Poll::Ready(Ok(outcome));
    }
    if inner.closed {
      return Poll::Ready(Err(E::join_error()));
    }
    inner.waker = Some(cx.waker().clone());
    Poll::Pending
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
        let waker = {
          let mut inner = lock(&this.guard.slot);
          inner.outcome = Some(out);
          inner.closed = true;
          inner.waker.take()
        };
        if let Some(w) = waker {
          w.wake();
        }
        Poll::Ready(())
      }
      Poll::Pending => Poll::Pending,
    }
  }
}

#[cfg(any(feature = "smol", feature = "wasm", test))]
pub(crate) fn new_slot<F, S, Now, E>(
  start: S::Instant,
  deadline: Option<S::Instant>,
  future: F,
  now: Now,
) -> (
  AfterCore<S::Instant, SlotHandle<F::Output, E>>,
  SlotTask<AfterTask<F, S, Now>, F::Output>,
)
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
  (AfterCore::new(control, handle), slot_task)
}
