use core::{
  pin::Pin,
  task::{Context, Poll},
};

use tokio::task::{JoinError, JoinHandle};

use crate::{
  AfterHandleError, AsyncAfterSpawner,
  after::{AfterControl, AfterCore, AfterTask, checked_deadline},
  spawner::{AfterHandle, Canceled},
};

use super::{super::RuntimeLite, *};

/// The handle returned by [`RuntimeLite::spawn_after`] or [`RuntimeLite::spawn_after_at`].
#[pin_project::pin_project]
pub struct TokioAfterHandle<O>
where
  O: 'static,
{
  #[pin]
  core: AfterCore<::tokio::time::Instant, JoinHandle<Result<O, Canceled>>>,
}

impl<O: 'static> Future for TokioAfterHandle<O> {
  type Output = Result<O, AfterHandleError<JoinError>>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    self.project().core.poll_join(cx)
  }
}

impl<O> AfterHandle<O> for TokioAfterHandle<O>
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
    self.core.abort_with(|h| h.abort());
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
  start: ::tokio::time::Instant,
  deadline: Option<::tokio::time::Instant>,
  future: F,
) -> TokioAfterHandle<F::Output>
where
  F::Output: Send + 'static,
  F: Future + Send + 'static,
{
  let control = AfterControl::new(start, deadline);
  let task = AfterTask::<_, TokioSleep, _>::new(
    std::sync::Arc::clone(&control),
    future,
    ::tokio::time::Instant::now,
  );
  let handle = TokioRuntime::spawn(task);
  TokioAfterHandle {
    core: AfterCore::new(control, handle),
  }
}

impl AsyncAfterSpawner for TokioSpawner {
  type Instant = ::tokio::time::Instant;

  type JoinHandle<O>
    = TokioAfterHandle<O>
  where
    O: Send + 'static;

  fn spawn_after<F>(duration: core::time::Duration, future: F) -> Self::JoinHandle<F::Output>
  where
    F::Output: Send + 'static,
    F: Future + Send + 'static,
  {
    let start = ::tokio::time::Instant::now();
    spawn_after_inner(start, checked_deadline(start, duration), future)
  }

  fn spawn_after_at<F>(instant: Self::Instant, future: F) -> Self::JoinHandle<F::Output>
  where
    F::Output: Send + 'static,
    F: Future + Send + 'static,
  {
    spawn_after_inner(::tokio::time::Instant::now(), Some(instant), future)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn test_after_handle() {
    crate::tests::spawn_after_unittest::<TokioRuntime>().await;
  }

  #[tokio::test]
  async fn test_after_drop() {
    crate::tests::spawn_after_drop_unittest::<TokioRuntime>().await;
  }

  #[tokio::test]
  async fn test_after_cancel() {
    crate::tests::spawn_after_cancel_unittest::<TokioRuntime>().await;
  }

  #[tokio::test]
  async fn test_after_abort() {
    crate::tests::spawn_after_abort_unittest::<TokioRuntime>().await;
  }

  #[tokio::test]
  async fn test_after_reset_to_pass() {
    crate::tests::spawn_after_reset_to_pass_unittest::<TokioRuntime>().await;
  }

  #[tokio::test]
  async fn test_after_reset_to_future() {
    crate::tests::spawn_after_reset_to_future_unittest::<TokioRuntime>().await;
  }
}
