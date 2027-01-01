use core::{
  future::Future,
  pin::Pin,
  task::{Context, Poll, Waker},
  time::Duration,
};
use std::{
  cell::RefCell,
  fmt, io,
  panic::{AssertUnwindSafe, catch_unwind},
  rc::Rc,
  sync::{Arc, Mutex},
};

use agnostic_lite::{
  AfterHandle, AfterHandleError, AsyncAfterSpawner, AsyncBlockingSpawner, AsyncLocalSpawner,
  AsyncSpawner, JoinHandle, LocalJoinHandle, Yielder,
  time::{AsyncLocalSleep, Instant},
};

use crate::{
  clock::{SimInstant, SimSleep},
  host::{current_host_id, host_is_alive},
  world::{Shared, Task, current, lock, panic_message},
};

/// Why a simulated task or blocking closure did not return a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimJoinError {
  kind: JoinErrorKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum JoinErrorKind {
  Canceled,
  Panicked(String),
}

impl SimJoinError {
  pub(crate) fn canceled() -> Self {
    Self {
      kind: JoinErrorKind::Canceled,
    }
  }

  pub(crate) fn panicked(message: String) -> Self {
    Self {
      kind: JoinErrorKind::Panicked(message),
    }
  }

  /// `true` if the task was aborted or cancelled.
  pub fn is_cancelled(&self) -> bool {
    matches!(self.kind, JoinErrorKind::Canceled)
  }

  /// `true` if the task ended with a panic that the run caught.
  pub fn is_panic(&self) -> bool {
    matches!(self.kind, JoinErrorKind::Panicked(_))
  }
}

impl fmt::Display for SimJoinError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match &self.kind {
      JoinErrorKind::Canceled => f.write_str("simulated task was cancelled"),
      JoinErrorKind::Panicked(msg) => write!(f, "simulated task panicked: {msg}"),
    }
  }
}

impl core::error::Error for SimJoinError {}

impl From<SimJoinError> for io::Error {
  fn from(err: SimJoinError) -> Self {
    io::Error::other(err)
  }
}

struct Slot<O> {
  result: Option<Result<O, SimJoinError>>,
  waker: Option<Waker>,
}

impl<O> Slot<O> {
  fn new() -> Self {
    Self {
      result: None,
      waker: None,
    }
  }
}

fn finish_sync<O>(slot: &Mutex<Slot<O>>, result: Result<O, SimJoinError>) {
  let (old, waker) = {
    let mut guard = lock(slot);
    let old = guard.result.replace(result);
    (old, guard.waker.take())
  };
  drop(old);
  if let Some(w) = waker {
    w.wake();
  }
}

fn poll_sync<O>(slot: &Mutex<Slot<O>>, cx: &mut Context<'_>) -> Poll<Result<O, SimJoinError>> {
  let mut guard = lock(slot);
  if let Some(res) = guard.result.take() {
    return Poll::Ready(res);
  }
  let old = guard.waker.replace(cx.waker().clone());
  drop(guard);
  drop(old);
  Poll::Pending
}

fn request_cancel(shared: &Shared, id: u64, from_drop: bool, fault: Option<crate::world::Fault>) {
  shared.with(|st| {
    if st.over {
      return;
    }
    if from_drop && !st.drop_cancels {
      return;
    }
    st.cancels.push((id, if from_drop { fault } else { None }));
  });
}

/// Handle to a task spawned with [`RuntimeLite::spawn`](agnostic_lite::RuntimeLite::spawn).
pub struct SimJoinHandle<O> {
  id: u64,
  shared: Arc<Shared>,
  slot: Arc<Mutex<Slot<O>>>,
  detached: bool,
}

impl<O> fmt::Debug for SimJoinHandle<O> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("SimJoinHandle")
      .field("id", &self.id)
      .finish_non_exhaustive()
  }
}

impl<O> Future for SimJoinHandle<O> {
  type Output = Result<O, SimJoinError>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    poll_sync(&self.slot, cx)
  }
}

impl<O> Drop for SimJoinHandle<O> {
  fn drop(&mut self) {
    if !self.detached {
      request_cancel(
        &self.shared,
        self.id,
        true,
        Some(crate::world::Fault::DroppedHandleCancelledTask),
      );
    }
  }
}

impl<O> JoinHandle<O> for SimJoinHandle<O> {
  type JoinError = SimJoinError;

  fn abort(mut self) {
    self.detached = true;
    request_cancel(&self.shared, self.id, false, None);
  }

  fn detach(mut self) {
    self.detached = true;
  }
}

/// Handle to a `!Send` task spawned with
/// [`LocalRuntimeLite::spawn_local`](agnostic_lite::LocalRuntimeLite::spawn_local).
pub struct SimLocalJoinHandle<O> {
  id: u64,
  shared: Arc<Shared>,
  slot: Rc<RefCell<Slot<O>>>,
  detached: bool,
}

impl<O> fmt::Debug for SimLocalJoinHandle<O> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("SimLocalJoinHandle")
      .field("id", &self.id)
      .finish_non_exhaustive()
  }
}

impl<O> Future for SimLocalJoinHandle<O> {
  type Output = Result<O, SimJoinError>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let mut guard = self.slot.borrow_mut();
    if let Some(res) = guard.result.take() {
      return Poll::Ready(res);
    }
    let old = guard.waker.replace(cx.waker().clone());
    drop(guard);
    drop(old);
    Poll::Pending
  }
}

impl<O> Drop for SimLocalJoinHandle<O> {
  fn drop(&mut self) {
    if !self.detached {
      request_cancel(
        &self.shared,
        self.id,
        true,
        Some(crate::world::Fault::DroppedLocalHandleCancelledTask),
      );
    }
  }
}

impl<O> LocalJoinHandle<O> for SimLocalJoinHandle<O> {
  type JoinError = SimJoinError;

  fn detach(mut self) {
    self.detached = true;
  }
}

/// Handle to a closure submitted to
/// [`LocalRuntimeLite::spawn_blocking`](agnostic_lite::LocalRuntimeLite::spawn_blocking).
pub struct SimBlockingHandle<R> {
  id: u64,
  shared: Arc<Shared>,
  slot: Arc<Mutex<Slot<R>>>,
  detached: bool,
}

impl<R> fmt::Debug for SimBlockingHandle<R> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("SimBlockingHandle")
      .field("id", &self.id)
      .finish_non_exhaustive()
  }
}

impl<R> Future for SimBlockingHandle<R> {
  type Output = Result<R, SimJoinError>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    poll_sync(&self.slot, cx)
  }
}

impl<R> Drop for SimBlockingHandle<R> {
  fn drop(&mut self) {
    if !self.detached {
      request_cancel(
        &self.shared,
        self.id,
        true,
        Some(crate::world::Fault::DroppedBlockingHandleCancelledClosure),
      );
    }
  }
}

impl<R> JoinHandle<R> for SimBlockingHandle<R> {
  type JoinError = SimJoinError;

  fn abort(mut self) {
    self.detached = true;
    request_cancel(&self.shared, self.id, false, None);
  }

  fn detach(mut self) {
    self.detached = true;
  }
}

struct AfterShared<O> {
  started: SimInstant,
  deadline: Option<SimInstant>,
  expired: bool,
  finished: bool,
  canceled: bool,
  aborted: bool,
  result: Option<Result<O, AfterHandleError<SimJoinError>>>,
  handle_waker: Option<Waker>,
  task_waker: Option<Waker>,
}

/// Handle returned by [`RuntimeLite::spawn_after`](agnostic_lite::RuntimeLite::spawn_after) and
/// [`RuntimeLite::spawn_after_at`](agnostic_lite::RuntimeLite::spawn_after_at). Dropping the
/// handle detaches the task.
pub struct SimAfterHandle<O> {
  shared: Arc<Mutex<AfterShared<O>>>,
}

impl<O> fmt::Debug for SimAfterHandle<O> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("SimAfterHandle").finish_non_exhaustive()
  }
}

impl<O> Future for SimAfterHandle<O> {
  type Output = Result<O, AfterHandleError<SimJoinError>>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    let mut guard = lock(&self.shared);
    if let Some(res) = guard.result.take() {
      return Poll::Ready(res);
    }
    let old = guard.handle_waker.replace(cx.waker().clone());
    drop(guard);
    drop(old);
    Poll::Pending
  }
}

impl<O: Send + 'static> AfterHandle<O> for SimAfterHandle<O> {
  type JoinError = AfterHandleError<SimJoinError>;

  async fn cancel(self) -> Option<Result<O, Self::JoinError>> {
    let (finished_res, task_waker) = {
      let mut guard = lock(&self.shared);
      if guard.finished {
        (guard.result.take(), None)
      } else {
        guard.canceled = true;
        (None, guard.task_waker.take())
      }
    };
    if let Some(w) = task_waker {
      w.wake();
    }
    finished_res
  }

  fn reset(&self, duration: Duration) {
    let task_waker = {
      let mut guard = lock(&self.shared);
      guard.deadline = guard.started.checked_add(duration);
      guard.task_waker.take()
    };
    if let Some(w) = task_waker {
      w.wake();
    }
  }

  fn abort(self) {
    let task_waker = {
      let mut guard = lock(&self.shared);
      guard.aborted = true;
      guard.task_waker.take()
    };
    if let Some(w) = task_waker {
      w.wake();
    }
  }

  fn is_expired(&self) -> bool {
    lock(&self.shared).expired
  }

  fn is_finished(&self) -> bool {
    lock(&self.shared).finished
  }
}

pin_project_lite::pin_project! {
  struct AfterTask<F: Future> {
    #[pin]
    sleep: SimSleep,
    #[pin]
    future: F,
    shared: Arc<Mutex<AfterShared<F::Output>>>,
  }
}

impl<F: Future> Future for AfterTask<F> {
  type Output = ();

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
    let mut this = self.project();
    loop {
      let (stop, expired, deadline, old_waker) = {
        let mut guard = lock(this.shared);
        let stop = guard.aborted || guard.canceled;
        let old = if stop {
          None
        } else {
          guard.task_waker.replace(cx.waker().clone())
        };
        (stop, guard.expired, guard.deadline, old)
      };
      drop(old_waker);

      if stop {
        let waker = {
          let mut guard = lock(this.shared);
          if guard.result.is_none() {
            guard.result = Some(Err(AfterHandleError::Canceled));
          }
          guard.handle_waker.take()
        };
        if let Some(w) = waker {
          w.wake();
        }
        return Poll::Ready(());
      }

      if !expired {
        if this.sleep.deadline() != deadline {
          this.sleep.as_mut().get_mut().reset_opt(deadline);
        }
        match this.sleep.as_mut().poll(cx) {
          Poll::Pending => return Poll::Pending,
          Poll::Ready(_) => {
            lock(this.shared).expired = true;
            continue;
          }
        }
      }

      return match this.future.as_mut().poll(cx) {
        Poll::Pending => Poll::Pending,
        Poll::Ready(out) => {
          let waker = {
            let mut guard = lock(this.shared);
            guard.finished = true;
            guard.result = Some(Ok(out));
            guard.handle_waker.take()
          };
          if let Some(w) = waker {
            w.wake();
          }
          Poll::Ready(())
        }
      };
    }
  }
}

struct YieldNow {
  yielded: bool,
}

impl Future for YieldNow {
  type Output = ();

  fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
    if self.yielded {
      Poll::Ready(())
    } else {
      self.yielded = true;
      cx.waker().wake_by_ref();
      Poll::Pending
    }
  }
}

/// Spawner for [`SimRuntime`](crate::SimRuntime).
#[derive(Debug, Default, Clone, Copy)]
pub struct SimSpawner;

impl Yielder for SimSpawner {
  fn yield_now() -> impl Future<Output = ()> + Send {
    YieldNow { yielded: false }
  }

  fn yield_now_local() -> impl Future<Output = ()> {
    YieldNow { yielded: false }
  }
}

impl AsyncSpawner for SimSpawner {
  type JoinHandle<O>
    = SimJoinHandle<O>
  where
    O: Send + 'static;

  fn spawn<F>(future: F) -> Self::JoinHandle<F::Output>
  where
    F::Output: Send + 'static,
    F: Future + Send + 'static,
  {
    let run = current();
    let host_id = current_host_id();
    let id = run.shared.with(|st| {
      if !host_is_alive(st, host_id) {
        return None;
      }
      let id = st.new_task_on(host_id);
      st.trace("spawn");
      Some(id)
    });
    let slot = Arc::new(Mutex::new(Slot::new()));
    let Some(id) = id else {
      finish_sync(&slot, Err(SimJoinError::canceled()));
      return SimJoinHandle {
        id: 0,
        shared: run.shared.clone(),
        slot,
        detached: true,
      };
    };
    let slot_ok = slot.clone();
    let slot_err = slot.clone();
    let waker = run.shared.waker(id);
    let wrapped = Box::pin(async move {
      let out = future.await;
      finish_sync(&slot_ok, Ok(out));
    });
    run.tasks.borrow_mut().insert(
      id,
      Task {
        host_id,
        is_host_root: false,
        future: Some(wrapped),
        fail: Some(Box::new(move |err| finish_sync(&slot_err, Err(err)))),
        waker,
        kind: "spawn",
      },
    );
    run.shared.register_task(id);
    run.shared.wake(id);
    SimJoinHandle {
      id,
      shared: run.shared.clone(),
      slot,
      detached: false,
    }
  }

  fn spawn_detach<F>(future: F)
  where
    F::Output: Send + 'static,
    F: Future + Send + 'static,
  {
    Self::spawn(future).detach();
  }
}

impl AsyncLocalSpawner for SimSpawner {
  type JoinHandle<O>
    = SimLocalJoinHandle<O>
  where
    O: 'static;

  fn spawn_local<F>(future: F) -> Self::JoinHandle<F::Output>
  where
    F::Output: 'static,
    F: Future + 'static,
  {
    let run = current();
    assert!(
      run.local_tasks,
      "agnostic-sim: spawn_local is disabled (Options::with_local_tasks(false))"
    );
    let host_id = current_host_id();
    let id = run.shared.with(|st| {
      if !host_is_alive(st, host_id) {
        return None;
      }
      let id = st.new_task_on(host_id);
      st.trace("spawn_local");
      Some(id)
    });
    let slot = Rc::new(RefCell::new(Slot::new()));
    let Some(id) = id else {
      slot.borrow_mut().result = Some(Err(SimJoinError::canceled()));
      return SimLocalJoinHandle {
        id: 0,
        shared: run.shared.clone(),
        slot,
        detached: true,
      };
    };
    let slot_ok = slot.clone();
    let slot_err = slot.clone();
    let waker = run.shared.waker(id);
    let wrapped = Box::pin(async move {
      let out = future.await;
      let (old, w) = {
        let mut g = slot_ok.borrow_mut();
        (g.result.replace(Ok(out)), g.waker.take())
      };
      drop(old);
      if let Some(w) = w {
        w.wake();
      }
    });
    run.tasks.borrow_mut().insert(
      id,
      Task {
        host_id,
        is_host_root: false,
        future: Some(wrapped),
        fail: Some(Box::new(move |err| {
          let (old, w) = {
            let mut g = slot_err.borrow_mut();
            (g.result.replace(Err(err)), g.waker.take())
          };
          drop(old);
          if let Some(w) = w {
            w.wake();
          }
        })),
        waker,
        kind: "spawn_local",
      },
    );
    run.shared.register_task(id);
    run.shared.wake(id);
    SimLocalJoinHandle {
      id,
      shared: run.shared.clone(),
      slot,
      detached: false,
    }
  }

  fn spawn_local_detach<F>(future: F)
  where
    F::Output: 'static,
    F: Future + 'static,
  {
    Self::spawn_local(future).detach();
  }
}

impl AsyncBlockingSpawner for SimSpawner {
  type JoinHandle<R>
    = SimBlockingHandle<R>
  where
    R: Send + 'static;

  fn spawn_blocking<F, R>(f: F) -> Self::JoinHandle<R>
  where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
  {
    let run = current();
    let host_id = current_host_id();
    let started = run.shared.with(|st| {
      if !host_is_alive(st, host_id) {
        return None;
      }
      let host_gen = st.hosts.get(&host_id).map_or(0, |h| h.started_gen);
      let id = st.next_id();
      st.queue_closure(host_id, id);
      st.trace("spawn_blocking");
      Some((id, host_gen))
    });
    let slot = Arc::new(Mutex::new(Slot::new()));
    let Some((id, host_gen)) = started else {
      finish_sync(&slot, Err(SimJoinError::canceled()));
      return SimBlockingHandle {
        id: 0,
        shared: run.shared.clone(),
        slot,
        detached: true,
      };
    };
    let slot_pub = slot.clone();
    let body = Box::new(move || match catch_unwind(AssertUnwindSafe(f)) {
      Ok(val) => {
        let publish: crate::world::Publish = Box::new(move || finish_sync(&slot_pub, Ok(val)));
        (publish, None)
      }
      Err(payload) => {
        let msg = panic_message(&*payload);
        let msg_for_slot = msg.clone();
        let publish: crate::world::Publish =
          Box::new(move || finish_sync(&slot_pub, Err(SimJoinError::panicked(msg_for_slot))));
        (publish, Some(msg))
      }
    });
    run
      .closures
      .borrow_mut()
      .insert(id, (host_id, host_gen, body));
    SimBlockingHandle {
      id,
      shared: run.shared.clone(),
      slot,
      detached: false,
    }
  }

  fn spawn_blocking_detach<F, R>(f: F)
  where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
  {
    Self::spawn_blocking(f).detach();
  }
}

impl AsyncAfterSpawner for SimSpawner {
  type Instant = SimInstant;

  type JoinHandle<F>
    = SimAfterHandle<F>
  where
    F: Send + 'static;

  fn spawn_after<F>(duration: Duration, future: F) -> Self::JoinHandle<F::Output>
  where
    F::Output: Send + 'static,
    F: Future + Send + 'static,
  {
    let now = SimInstant::now();
    spawn_after_inner(now, now.checked_add(duration), future)
  }

  fn spawn_after_detach<F>(duration: Duration, future: F)
  where
    F::Output: Send + 'static,
    F: Future + Send + 'static,
  {
    Self::spawn_after(duration, future).detach();
  }

  fn spawn_after_at<F>(instant: Self::Instant, future: F) -> Self::JoinHandle<F::Output>
  where
    F::Output: Send + 'static,
    F: Future + Send + 'static,
  {
    spawn_after_inner(SimInstant::now(), Some(instant), future)
  }

  fn spawn_after_at_detach<F>(instant: Self::Instant, future: F)
  where
    F::Output: Send + 'static,
    F: Future + Send + 'static,
  {
    Self::spawn_after_at(instant, future).detach();
  }
}

fn spawn_after_inner<F>(
  started: SimInstant,
  deadline: Option<SimInstant>,
  future: F,
) -> SimAfterHandle<F::Output>
where
  F: Future + Send + 'static,
  F::Output: Send + 'static,
{
  let run = current();
  let host_id = current_host_id();
  let id = run.shared.with(|st| {
    if !host_is_alive(st, host_id) {
      return None;
    }
    let id = st.new_task_on(host_id);
    st.trace("spawn_after");
    Some(id)
  });
  let Some(id) = id else {
    let shared = Arc::new(Mutex::new(AfterShared {
      started,
      deadline,
      expired: false,
      finished: true,
      canceled: true,
      aborted: false,
      result: Some(Err(AfterHandleError::Canceled)),
      handle_waker: None,
      task_waker: None,
    }));
    return SimAfterHandle { shared };
  };
  let shared = Arc::new(Mutex::new(AfterShared {
    started,
    deadline,
    expired: false,
    finished: false,
    canceled: false,
    aborted: false,
    result: None,
    handle_waker: None,
    task_waker: None,
  }));
  let waker = run.shared.waker(id);
  let task_shared = shared.clone();
  let fail_shared = shared.clone();
  let task_fut = Box::pin(AfterTask {
    sleep: SimSleep::new_opt(deadline),
    future,
    shared: task_shared,
  });
  run.tasks.borrow_mut().insert(
    id,
    Task {
      host_id,
      is_host_root: false,
      future: Some(task_fut),
      fail: Some(Box::new(move |err| {
        let w = {
          let mut guard = lock(&fail_shared);
          guard.finished = true;
          guard.result = Some(Err(AfterHandleError::Join(err)));
          guard.handle_waker.take()
        };
        if let Some(w) = w {
          w.wake();
        }
      })),
      waker,
      kind: "spawn_after",
    },
  );
  run.shared.register_task(id);
  run.shared.wake(id);
  SimAfterHandle { shared }
}
