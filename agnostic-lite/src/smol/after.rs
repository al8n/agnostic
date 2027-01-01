use core::{
  pin::Pin,
  task::{Context, Poll},
};

use ::smol::sync::oneshot::Canceled as JoinError;

use crate::{
  AfterHandleError, AsyncAfterSpawner,
  after::{AfterCore, SlotHandle, SlotPair, checked_deadline, new_slot},
  spawner::AfterHandle,
};

use super::{super::RuntimeLite, *};

/// The handle returned by [`RuntimeLite::spawn_after`] or [`RuntimeLite::spawn_after_at`].
#[pin_project::pin_project]
pub struct SmolAfterHandle<O>
where
  O: 'static,
{
  #[pin]
  core: AfterCore<Instant, SlotHandle<O, JoinError>>,
}

impl<O: 'static> Future for SmolAfterHandle<O> {
  type Output = Result<O, AfterHandleError<JoinError>>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    self.project().core.poll_join(cx)
  }
}

impl<O> AfterHandle<O> for SmolAfterHandle<O>
where
  O: Send + 'static,
{
  type JoinError = AfterHandleError<JoinError>;

  async fn cancel(self) -> Option<Result<O, Self::JoinError>> {
    self.core.cancel().await
  }

  fn reset(&self, duration: core::time::Duration) {
    self.core.reset(duration);
  }

  #[inline]
  fn abort(self) {
    self.core.abort();
  }

  #[inline]
  fn is_expired(&self) -> bool {
    self.core.is_expired()
  }

  #[inline]
  fn is_finished(&self) -> bool {
    self.core.is_finished()
  }
}

fn spawn_after_inner<F>(
  start: Instant,
  deadline: Option<Instant>,
  future: F,
) -> SmolAfterHandle<F::Output>
where
  F::Output: Send + 'static,
  F: Future + Send + 'static,
{
  let SlotPair { core, task } =
    new_slot::<_, AsyncIoSleep, _, JoinError>(start, deadline, future, Instant::now);
  SmolRuntime::spawn_detach(task);
  SmolAfterHandle { core }
}

impl AsyncAfterSpawner for SmolSpawner {
  type Instant = Instant;
  type JoinHandle<F>
    = SmolAfterHandle<F>
  where
    F: Send + 'static;

  fn spawn_after<F>(duration: core::time::Duration, future: F) -> Self::JoinHandle<F::Output>
  where
    F::Output: Send + 'static,
    F: Future + Send + 'static,
  {
    let start = Instant::now();
    spawn_after_inner(start, checked_deadline(start, duration), future)
  }

  fn spawn_after_at<F>(instant: Instant, future: F) -> Self::JoinHandle<F::Output>
  where
    F::Output: Send + 'static,
    F: Future + Send + 'static,
  {
    spawn_after_inner(Instant::now(), Some(instant), future)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn test_after_handle() {
    futures::executor::block_on(async {
      crate::tests::spawn_after_unittest::<SmolRuntime>().await;
    });
  }

  #[test]
  fn test_after_drop() {
    futures::executor::block_on(async {
      crate::tests::spawn_after_drop_unittest::<SmolRuntime>().await;
    });
  }

  #[test]
  fn test_after_cancel() {
    futures::executor::block_on(async {
      crate::tests::spawn_after_cancel_unittest::<SmolRuntime>().await;
    });
  }

  #[test]
  fn test_after_abort() {
    futures::executor::block_on(async {
      crate::tests::spawn_after_abort_unittest::<SmolRuntime>().await;
    });
  }

  #[test]
  fn test_after_reset_to_pass() {
    futures::executor::block_on(async {
      crate::tests::spawn_after_reset_to_pass_unittest::<SmolRuntime>().await;
    });
  }

  #[test]
  fn test_after_reset_to_future() {
    futures::executor::block_on(async {
      crate::tests::spawn_after_reset_to_future_unittest::<SmolRuntime>().await;
    });
  }
}
