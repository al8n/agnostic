use crate::{
  AfterHandleError, AsyncAfterSpawner,
  after::{AfterCore, SlotHandle, SlotPair, checked_deadline, new_slot},
  spawner::AfterHandle,
};

use super::{Context, Duration, Future, Instant, JoinError, Pin, Poll, WasmSleep, WasmSpawner};

/// The handle returned by [`RuntimeLite::spawn_after`] or [`RuntimeLite::spawn_after_at`].
#[pin_project::pin_project]
pub struct WasmAfterHandle<O>
where
  O: 'static,
{
  #[pin]
  core: AfterCore<Instant, SlotHandle<O, JoinError>>,
}

impl<O: 'static> Future for WasmAfterHandle<O> {
  type Output = Result<O, AfterHandleError<JoinError>>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    self.project().core.poll_join(cx)
  }
}

impl<O> AfterHandle<O> for WasmAfterHandle<O>
where
  O: Send + 'static,
{
  type JoinError = AfterHandleError<JoinError>;

  async fn cancel(self) -> Option<Result<O, Self::JoinError>> {
    self.core.cancel().await
  }

  fn reset(&self, duration: Duration) {
    self.core.reset(duration);
  }

  #[inline]
  fn is_finished(&self) -> bool {
    self.core.is_finished()
  }

  #[inline]
  fn is_expired(&self) -> bool {
    self.core.is_expired()
  }

  #[inline]
  fn abort(self) {
    self.core.abort();
  }
}

fn spawn_after_inner<F>(
  start: Instant,
  deadline: Option<Instant>,
  future: F,
) -> WasmAfterHandle<F::Output>
where
  F::Output: Send + 'static,
  F: Future + Send + 'static,
{
  let SlotPair { core, task } =
    new_slot::<_, WasmSleep, _, JoinError>(start, deadline, future, Instant::now);
  wasm::spawn_local(task);
  WasmAfterHandle { core }
}

impl AsyncAfterSpawner for WasmSpawner {
  type Instant = Instant;
  type JoinHandle<F>
    = WasmAfterHandle<F>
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

#[cfg(all(test, target_arch = "wasm32"))]
mod tests {
  use super::super::WasmRuntime;
  use wasm_bindgen_test::*;

  #[wasm_bindgen_test]
  async fn test_after_handle() {
    crate::tests::spawn_after_unittest::<WasmRuntime>().await;
  }

  #[wasm_bindgen_test]
  async fn test_after_drop() {
    crate::tests::spawn_after_drop_unittest::<WasmRuntime>().await;
  }

  #[wasm_bindgen_test]
  async fn test_after_cancel() {
    crate::tests::spawn_after_cancel_unittest::<WasmRuntime>().await;
  }

  #[wasm_bindgen_test]
  async fn test_after_abort() {
    crate::tests::spawn_after_abort_unittest::<WasmRuntime>().await;
  }

  #[wasm_bindgen_test]
  async fn test_after_reset_to_pass() {
    crate::tests::spawn_after_reset_to_pass_unittest::<WasmRuntime>().await;
  }

  #[wasm_bindgen_test]
  async fn test_after_reset_to_future() {
    crate::tests::spawn_after_reset_to_future_unittest::<WasmRuntime>().await;
  }
}
