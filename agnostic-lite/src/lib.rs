#![doc = include_str!("../README.md")]
#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]
#![deny(warnings, missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(docsrs, allow(unused_attributes))]

#[cfg(all(feature = "alloc", not(feature = "std")))]
extern crate alloc as std;

#[cfg(feature = "std")]
extern crate std;

macro_rules! cfg_time_with_docsrs {
  ($($item:item)*) => {
    $(
      #[cfg(feature = "time")]
      #[cfg_attr(docsrs, doc(cfg(feature = "time")))]
      $item
    )*
  };
}

macro_rules! cfg_time {
  ($($item:item)*) => {
    $(
      #[cfg(feature = "time")]
      $item
    )*
  };
}

use core::future::Future;

cfg_time_with_docsrs!(
  /// Time related traits
  pub mod time;
);

/// Macro to conditionally compile items for `tokio` feature
#[macro_export]
macro_rules! cfg_tokio {
  ($($item:item)*) => {
    $(
      #[cfg(feature = "tokio")]
      #[cfg_attr(docsrs, doc(cfg(feature = "tokio")))]
      $item
    )*
  };
  (@no_doc_cfg $($item:item)*) => {
    $(
      #[cfg(feature = "tokio")]
      $item
    )*
  };
}

/// Macro to conditionally compile items for `smol` feature
#[macro_export]
macro_rules! cfg_smol {
  ($($item:item)*) => {
    $(
      #[cfg(feature = "smol")]
      #[cfg_attr(docsrs, doc(cfg(feature = "smol")))]
      $item
    )*
  };
  (@no_doc_cfg $($item:item)*) => {
    $(
      #[cfg(feature = "smol")]
      $item
    )*
  };
}

/// Macro to conditionally compile items for `unix` system
#[macro_export]
macro_rules! cfg_unix {
  ($($item:item)*) => {
    $(
      #[cfg(feature = "unix")]
      #[cfg_attr(docsrs, doc(cfg(feature = "unix")))]
      $item
    )*
  };
  (@no_doc_cfg $($item:item)*) => {
    $(
      #[cfg(feature = "unix")]
      $item
    )*
  };
}

/// Macro to conditionally compile items for `windows` system
#[macro_export]
macro_rules! cfg_windows {
  ($($item:item)*) => {
    $(
      #[cfg(feature = "windows")]
      #[cfg_attr(docsrs, doc(cfg(feature = "windows")))]
      $item
    )*
  };
  (@no_doc_cfg $($item:item)*) => {
    $(
      #[cfg(feature = "windows")]
      $item
    )*
  };
}

/// Macro to conditionally compile items for `linux` system
#[macro_export]
macro_rules! cfg_linux {
  ($($item:item)*) => {
    $(
      #[cfg(target_os = "linux")]
      #[cfg_attr(docsrs, doc(cfg(target_os = "linux")))]
      $item
    )*
  };
  (@no_doc_cfg $($item:item)*) => {
    $(
      #[cfg(target_os = "linux")]
      $item
    )*
  };
}

#[macro_use]
mod spawner;

#[cfg(all(
  feature = "time",
  feature = "std",
  any(feature = "tokio", feature = "smol", feature = "wasm")
))]
mod after;

/// Concrete runtime implementations based on [`tokio`] runtime.
///
/// [`tokio`]: https://docs.rs/tokio
#[cfg(feature = "tokio")]
#[cfg_attr(docsrs, doc(cfg(feature = "tokio")))]
pub mod tokio;

/// Concrete runtime implementations based on [`smol`] runtime.
///
/// [`smol`]: https://docs.rs/smol
#[cfg(feature = "smol")]
#[cfg_attr(docsrs, doc(cfg(feature = "smol")))]
pub mod smol;

/// Concrete runtime implementations based on [`wasm-bindgen-futures`].
///
/// [`wasm-bindgen-futures`]: https://docs.rs/wasm-bindgen-futures
#[cfg(feature = "wasm")]
#[cfg_attr(docsrs, doc(cfg(feature = "wasm")))]
pub mod wasm;

/// Concrete runtime implementations based on the [`embassy-executor`] runtime.
///
/// This is the only `no_std` runtime backend. It requires `alloc` (futures are boxed) and a
/// running [`embassy-executor`] executor. Because [`embassy-executor`] allocates task storage
/// statically and spawns through a `Send` spawner, this backend is necessarily a degraded fit for
/// the [`RuntimeLite`] contract:
///
/// - You **must** call [`embassy::init`] once, from within a running executor, to install the
///   global spawner before spawning anything.
/// - The number of concurrently-alive spawned tasks is bounded by [`embassy::TASK_POOL_SIZE`];
///   exceeding it makes the returned handle resolve to an error.
/// - [`block_on`](embassy::block_on) busy-polls (it does not sleep the CPU).
/// - [`spawn_blocking`](LocalRuntimeLite::spawn_blocking) and local spawning
///   ([`spawn_local`](LocalRuntimeLite::spawn_local)) **panic**: the global spawner is `Send`-only, so
///   `!Send` local tasks cannot be spawned through it.
///
/// [`embassy-executor`]: https://docs.rs/embassy-executor
#[cfg(feature = "embassy")]
#[cfg_attr(docsrs, doc(cfg(feature = "embassy")))]
pub mod embassy;

/// Time related traits concrete implementations for runtime based on [`async-io`](::async_io), e.g. [`smol`].
///
/// [`smol`]: https://docs.rs/smol
#[cfg(feature = "async-io")]
#[cfg_attr(docsrs, doc(cfg(feature = "async-io")))]
pub mod async_io;

pub use spawner::*;

/// Error returned by [`LocalRuntimeLite::fill_random`] when the runtime's
/// randomness source fails or is unavailable.
#[cfg(feature = "random")]
#[cfg_attr(docsrs, doc(cfg(feature = "random")))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RandomError(RandomErrorKind);

#[cfg(feature = "random")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RandomErrorKind {
  Unavailable,
  Getrandom(getrandom::Error),
}

#[cfg(feature = "random")]
impl RandomError {
  /// Creates an error indicating that no randomness source is available.
  #[inline]
  pub const fn unavailable() -> Self {
    Self(RandomErrorKind::Unavailable)
  }
}

#[cfg(feature = "random")]
impl core::fmt::Display for RandomError {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    match self.0 {
      RandomErrorKind::Unavailable => f.write_str("random source unavailable"),
      RandomErrorKind::Getrandom(err) => core::fmt::Display::fmt(&err, f),
    }
  }
}

#[cfg(feature = "random")]
impl core::error::Error for RandomError {}

#[cfg(all(feature = "random", feature = "std"))]
impl From<RandomError> for std::io::Error {
  fn from(err: RandomError) -> Self {
    std::io::Error::other(err)
  }
}

/// Yielder hints the runtime to execution back
pub trait Yielder {
  /// Yields execution back to the runtime.
  fn yield_now() -> impl Future<Output = ()> + Send;

  /// Yields execution back to the runtime.
  fn yield_now_local() -> impl Future<Output = ()>;
}

/// The **thread-pinned half** of a runtime: construction, `block_on`, local and
/// blocking spawning, and the `!Send`-tolerant time family.
///
/// This is everything a consumer needs to host futures on the **current
/// thread**. A thread-pinned host — a `LocalSet`-shaped executor, or any
/// runtime whose timers and join handles are deliberately `!Send` — can
/// implement this trait even though it can never satisfy [`RuntimeLite`]'s
/// `Send` family; that family lives on [`RuntimeLite`], the extension of this
/// trait.
///
/// Deliberately **out of scope**: completion-based (proactor) runtimes such
/// as `compio`. Their I/O model wants a native driver integration of its own,
/// not a reactor-shaped runtime abstraction wrapped around it — this crate
/// does not target them, and the split does not promise them.
///
/// The marker type itself is still `Send + Sync + Copy`: it is a zero-sized
/// tag naming the runtime, not a value of it, so it stays thread-mobile even
/// when everything it spawns is pinned.
pub trait LocalRuntimeLite: Sized + Unpin + Copy + Send + Sync + 'static {
  /// The local spawner type for this runtime
  ///
  /// Note: an implementation may **panic** when the current thread has no
  /// local-executor context to target — see [`AsyncLocalSpawner`]'s contract
  /// note for the per-runtime behavior.
  type LocalSpawner: AsyncLocalSpawner;
  /// The blocking spawner type for this runtime
  type BlockingSpawner: AsyncBlockingSpawner;

  cfg_time_with_docsrs!(
    /// The instant type for this runtime
    type Instant: time::Instant;

    /// The local interval type for this runtime
    type LocalInterval: time::AsyncLocalInterval<Instant = Self::Instant>;

    /// The local sleep type for this runtime
    type LocalSleep: time::AsyncLocalSleep<Instant = Self::Instant>;

    /// The local delay type for this runtime
    type LocalDelay<F>: time::AsyncLocalDelay<F, Instant = Self::Instant>
    where
      F: Future;

    /// The local timeout type for this runtime
    type LocalTimeout<F>: time::AsyncLocalTimeout<F, Instant = Self::Instant>
    where
      F: Future;
  );

  /// Create a new instance of the runtime
  fn new() -> Self;

  /// Returns the name of the runtime
  ///
  /// See also fully qualified name of the runtime
  fn name() -> &'static str;

  /// Returns the fully qualified name of the runtime
  ///
  /// See also [`name`](LocalRuntimeLite::name) of the runtime
  fn fqname() -> &'static str;

  /// Spawn a future onto the local runtime
  fn spawn_local<F>(future: F) -> <Self::LocalSpawner as AsyncLocalSpawner>::JoinHandle<F::Output>
  where
    F: Future + 'static,
    F::Output: 'static,
  {
    <Self::LocalSpawner as AsyncLocalSpawner>::spawn_local(future)
  }

  /// Spawn a future onto the local runtime and detach it
  fn spawn_local_detach<F>(future: F)
  where
    F: Future + 'static,
    F::Output: 'static,
  {
    <Self::LocalSpawner as AsyncLocalSpawner>::spawn_local_detach(future)
  }

  /// Spawn a blocking function onto the runtime
  fn spawn_blocking<F, R>(f: F) -> <Self::BlockingSpawner as AsyncBlockingSpawner>::JoinHandle<R>
  where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
  {
    <Self::BlockingSpawner as AsyncBlockingSpawner>::spawn_blocking(f)
  }

  /// Spawn a blocking function onto the runtime and detach it
  fn spawn_blocking_detach<F, R>(f: F)
  where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
  {
    <Self::BlockingSpawner as AsyncBlockingSpawner>::spawn_blocking_detach(f);
  }

  /// Block the current thread on the given future
  fn block_on<F: Future>(f: F) -> F::Output;

  /// The time since 1970 by the system's calendar. `None` without one, or if it stands before that.
  fn unix_time() -> Option<core::time::Duration> {
    #[cfg(all(
      feature = "std",
      not(all(target_arch = "wasm32", target_os = "unknown"))
    ))]
    {
      std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
    }
    #[cfg(not(all(
      feature = "std",
      not(all(target_arch = "wasm32", target_os = "unknown"))
    )))]
    {
      None
    }
  }

  /// Fills `out` with octets that nobody can guess.
  #[cfg(feature = "random")]
  #[cfg_attr(docsrs, doc(cfg(feature = "random")))]
  fn fill_random(out: &mut [u8]) -> Result<(), RandomError> {
    getrandom::fill(out).map_err(|err| RandomError(RandomErrorKind::Getrandom(err)))
  }

  /// The addresses of a host name, as the system finds them. It blocks its thread, so async code calls it through
  /// [`spawn_blocking`](Self::spawn_blocking).
  #[cfg(feature = "std")]
  #[cfg_attr(docsrs, doc(cfg(feature = "std")))]
  fn lookup(host: &str, port: u16) -> std::io::Result<std::vec::Vec<std::net::SocketAddr>> {
    std::net::ToSocketAddrs::to_socket_addrs(&(host, port)).map(Iterator::collect)
  }

  cfg_time_with_docsrs!(
    /// Returns an instant corresponding to "now".
    fn now() -> Self::Instant {
      <Self::Instant as time::Instant>::now()
    }

    /// Create a new interval that starts at the current time and
    /// yields every `period` duration
    fn interval_local(interval: core::time::Duration) -> Self::LocalInterval;

    /// Create a new interval that starts at the given instant and
    /// yields every `period` duration
    fn interval_local_at(start: Self::Instant, period: core::time::Duration)
    -> Self::LocalInterval;

    /// Create a new sleep future that completes after the given duration
    /// has elapsed
    fn sleep_local(duration: core::time::Duration) -> Self::LocalSleep;

    /// Create a new sleep future that completes at the given instant
    /// has elapsed
    fn sleep_local_until(instant: Self::Instant) -> Self::LocalSleep;

    /// Like [`delay`](RuntimeLite::delay), but does not require the `fut` to be `Send`.
    /// Create a new delay future that runs the `fut` after the given duration
    /// has elapsed. The `Future` will never be polled until the duration has
    /// elapsed.
    ///
    /// The behavior of this function may different in different runtime implementations.
    fn delay_local<F>(duration: core::time::Duration, fut: F) -> Self::LocalDelay<F>
    where
      F: Future;

    /// Like [`delay_at`](RuntimeLite::delay_at), but does not require the `fut` to be `Send`.
    /// Create a new timeout future that runs the `future` after the given deadline
    /// The `Future` will never be polled until the deadline has reached.
    ///
    /// The behavior of this function may different in different runtime implementations.
    fn delay_local_at<F>(deadline: Self::Instant, fut: F) -> Self::LocalDelay<F>
    where
      F: Future;

    /// Like [`timeout`](RuntimeLite::timeout), but does not requrie the `future` to be `Send`.
    /// Requires a `Future` to complete before the specified duration has elapsed.
    ///
    /// The behavior of this function may different in different runtime implementations.
    fn timeout_local<F>(duration: core::time::Duration, future: F) -> Self::LocalTimeout<F>
    where
      F: Future;

    /// Like [`timeout_at`](RuntimeLite::timeout_at), but does not requrie the `future` to be `Send`.
    /// Requires a `Future` to complete before the specified duration has elapsed.
    ///
    /// The behavior of this function may different in different runtime implementations.
    fn timeout_local_at<F>(deadline: Self::Instant, future: F) -> Self::LocalTimeout<F>
    where
      F: Future;
  );
}

/// Runtime trait: the **`Send` extension** of [`LocalRuntimeLite`].
///
/// Split in 0.7: the thread-pinned half — construction, `block_on`, local and
/// blocking spawning, and the `Local*` time family — lives on
/// [`LocalRuntimeLite`]; this trait adds the multithread-spawnable family
/// (`Send` futures, `Send` timers, the after-spawner).
///
/// # 0.7 source compatibility
///
/// **Generic** consumers are unaffected: with an `R: RuntimeLite` bound, every
/// former item still resolves through the same `R::` paths via the supertrait.
/// Two invocation forms ARE source-breaking and need a one-line migration:
///
/// - a **concrete-type** call of a moved member (`SmolRuntime::block_on(..)`)
///   needs [`LocalRuntimeLite`] in scope — supertrait items do not come into
///   scope by importing the subtrait;
/// - a **UFCS** call through this trait (`<R as RuntimeLite>::name()`) must
///   name the trait that now owns the member
///   (`<R as LocalRuntimeLite>::name()`).
///
/// Implementors provide the two impl blocks separately. A runtime that can
/// only pin work to the current thread implements [`LocalRuntimeLite`] alone.
pub trait RuntimeLite: LocalRuntimeLite {
  /// The spawner type for this runtime
  type Spawner: AsyncSpawner;

  cfg_time_with_docsrs!(
    /// The after spawner type for this runtime
    type AfterSpawner: AsyncAfterSpawner<Instant = Self::Instant>;

    /// The interval type for this runtime
    type Interval: time::AsyncInterval<Instant = Self::Instant>;

    /// The sleep type for this runtime
    type Sleep: time::AsyncSleep<Instant = Self::Instant>;

    /// The delay type for this runtime
    type Delay<F>: time::AsyncDelay<F, Instant = Self::Instant>
    where
      F: Future + Send;

    /// The timeout type for this runtime
    type Timeout<F>: time::AsyncTimeout<F, Instant = Self::Instant>
    where
      F: Future + Send;
  );

  /// Spawn a future onto the runtime
  fn spawn<F>(future: F) -> <Self::Spawner as AsyncSpawner>::JoinHandle<F::Output>
  where
    F::Output: Send + 'static,
    F: Future + Send + 'static,
  {
    <Self::Spawner as AsyncSpawner>::spawn(future)
  }

  /// Spawn a future onto the runtime and detach it
  fn spawn_detach<F>(future: F)
  where
    F::Output: Send + 'static,
    F: Future + Send + 'static,
  {
    <Self::Spawner as AsyncSpawner>::spawn_detach(future);
  }

  /// Yield the current task
  fn yield_now() -> impl Future<Output = ()> + Send;

  cfg_time_with_docsrs!(
    /// Spawn a future onto the runtime and run the given future after the given duration
    fn spawn_after<F>(
      duration: core::time::Duration,
      future: F,
    ) -> <Self::AfterSpawner as AsyncAfterSpawner>::JoinHandle<F::Output>
    where
      F::Output: Send + 'static,
      F: Future + Send + 'static,
    {
      <Self::AfterSpawner as AsyncAfterSpawner>::spawn_after(duration, future)
    }

    /// Spawn a future onto the runtime and run the given future after the given instant.
    fn spawn_after_at<F>(
      at: Self::Instant,
      future: F,
    ) -> <Self::AfterSpawner as AsyncAfterSpawner>::JoinHandle<F::Output>
    where
      F::Output: Send + 'static,
      F: Future + Send + 'static,
    {
      <Self::AfterSpawner as AsyncAfterSpawner>::spawn_after_at(at, future)
    }

    /// Create a new interval that starts at the current time and
    /// yields every `period` duration
    fn interval(interval: core::time::Duration) -> Self::Interval;

    /// Create a new interval that starts at the given instant and
    /// yields every `period` duration
    fn interval_at(start: Self::Instant, period: core::time::Duration) -> Self::Interval;

    /// Create a new sleep future that completes after the given duration
    /// has elapsed
    fn sleep(duration: core::time::Duration) -> Self::Sleep;

    /// Create a new sleep future that completes at the given instant
    /// has elapsed
    fn sleep_until(instant: Self::Instant) -> Self::Sleep;

    /// Create a new delay future that runs the `fut` after the given duration
    /// has elapsed. The `Future` will never be polled until the duration has
    /// elapsed.
    ///
    /// The behavior of this function may different in different runtime implementations.
    fn delay<F>(duration: core::time::Duration, fut: F) -> Self::Delay<F>
    where
      F: Future + Send;

    /// Create a new timeout future that runs the `future` after the given deadline.
    /// The `Future` will never be polled until the deadline has reached.
    ///
    /// The behavior of this function may different in different runtime implementations.
    fn delay_at<F>(deadline: Self::Instant, fut: F) -> Self::Delay<F>
    where
      F: Future + Send;

    /// Requires a `Future` to complete before the specified duration has elapsed.
    ///
    /// The behavior of this function may different in different runtime implementations.
    fn timeout<F>(duration: core::time::Duration, future: F) -> Self::Timeout<F>
    where
      F: Future + Send;

    /// Requires a `Future` to complete before the specified instant in time.
    ///
    /// The behavior of this function may different in different runtime implementations.
    fn timeout_at<F>(deadline: Self::Instant, future: F) -> Self::Timeout<F>
    where
      F: Future + Send;
  );
}

/// Unit test for the [`RuntimeLite`]
///
/// These helpers exercise the time-related runtime methods, so they require the `time` feature.
#[cfg(all(any(test, feature = "test"), feature = "std", feature = "time"))]
#[cfg_attr(docsrs, doc(cfg(all(any(test, feature = "test"), feature = "time"))))]
pub mod tests {
  use core::sync::atomic::{AtomicUsize, Ordering};

  use std::{sync::Arc, time::Duration};

  use super::{AfterHandle, RuntimeLite};

  /// Unit test for the [`RuntimeLite::spawn_after`] function
  pub async fn spawn_after_unittest<R: RuntimeLite>() {
    let ctr = Arc::new(AtomicUsize::new(1));
    let ctr1 = ctr.clone();
    let handle = R::spawn_after(Duration::from_secs(1), async move {
      ctr1.fetch_add(1, Ordering::SeqCst);
    });

    R::sleep(Duration::from_millis(500)).await;
    assert_eq!(ctr.load(Ordering::SeqCst), 1);

    handle.await.unwrap();
    assert_eq!(ctr.load(Ordering::SeqCst), 2);
  }

  /// Unit test for the [`RuntimeLite::spawn_after`] function
  ///
  /// The task will be canceled before it completes
  pub async fn spawn_after_cancel_unittest<R: RuntimeLite>() {
    let ctr = Arc::new(AtomicUsize::new(1));
    let ctr1 = ctr.clone();
    let handle = R::spawn_after(Duration::from_secs(1), async move {
      ctr1.fetch_add(1, Ordering::SeqCst);
    });

    R::sleep(Duration::from_millis(500)).await;
    assert_eq!(ctr.load(Ordering::SeqCst), 1);

    let o = handle.cancel().await;
    assert!(o.is_none());
    assert_eq!(ctr.load(Ordering::SeqCst), 1);
  }

  /// Unit test for the [`RuntimeLite::spawn_after`] function
  ///
  /// The [`AfterHandle`] will be dropped immediately after it is created
  pub async fn spawn_after_drop_unittest<R: RuntimeLite>() {
    let ctr = Arc::new(AtomicUsize::new(1));
    let ctr1 = ctr.clone();
    drop(R::spawn_after(Duration::from_secs(1), async move {
      ctr1.fetch_add(1, Ordering::SeqCst);
    }));

    R::sleep(Duration::from_millis(500)).await;
    assert_eq!(ctr.load(Ordering::SeqCst), 1);

    R::sleep(Duration::from_millis(1000)).await;
    assert_eq!(ctr.load(Ordering::SeqCst), 2);
  }

  /// Unit test for the [`RuntimeLite::spawn_after`] function
  ///
  /// The [`AfterHandle`] will be abort after it is created, and the task will not be executed.
  pub async fn spawn_after_abort_unittest<R: RuntimeLite>() {
    let ctr = Arc::new(AtomicUsize::new(1));
    let ctr1 = ctr.clone();
    let handle = R::spawn_after(Duration::from_secs(1), async move {
      ctr1.fetch_add(1, Ordering::SeqCst);
    });

    R::sleep(Duration::from_millis(500)).await;
    assert_eq!(ctr.load(Ordering::SeqCst), 1);

    handle.abort();
    R::sleep(Duration::from_millis(600)).await;
    assert_eq!(ctr.load(Ordering::SeqCst), 1);
  }

  /// Unit test for the [`RuntimeLite::spawn_after`] function
  ///
  /// The [`AfterHandle`] will be reset to passed than the original duration after it is created, and the task will be executed after the reset duration.
  pub async fn spawn_after_reset_to_pass_unittest<R: RuntimeLite>() {
    let ctr = Arc::new(AtomicUsize::new(1));
    let ctr1 = ctr.clone();
    let handle = R::spawn_after(Duration::from_secs(1), async move {
      ctr1.fetch_add(1, Ordering::SeqCst);
    });

    R::sleep(Duration::from_millis(500)).await;
    assert_eq!(ctr.load(Ordering::SeqCst), 1);

    handle.reset(Duration::from_millis(250));
    // The reset deadline is already due; grant scheduling grace, but stay under
    // the original 1s deadline so a no-op reset still fails this assert.
    R::sleep(Duration::from_millis(250)).await;
    assert_eq!(ctr.load(Ordering::SeqCst), 2);
  }

  /// Unit test for the [`RuntimeLite::spawn_after`] function
  ///
  /// The [`AfterHandle`] is reset to a later duration than the original after it is created; the
  /// task must not run before the reset deadline and must run once it passes.
  pub async fn spawn_after_reset_to_future_unittest<R: RuntimeLite>() {
    let ctr = Arc::new(AtomicUsize::new(1));
    let ctr1 = ctr.clone();
    let handle = R::spawn_after(Duration::from_secs(1), async move {
      ctr1.fetch_add(1, Ordering::SeqCst);
    });

    R::sleep(Duration::from_millis(500)).await;
    assert_eq!(ctr.load(Ordering::SeqCst), 1);

    handle.reset(Duration::from_millis(2000)); // now delay 2s from start (1.5s left)
    // Still before the reset deadline (500ms + 750ms = 1250ms < 2000ms) and past the original
    // 1s deadline: the task must not have run on reset or at the old deadline.
    R::sleep(Duration::from_millis(750)).await;
    assert_eq!(ctr.load(Ordering::SeqCst), 1);

    // 750ms remain to the reset deadline, plus scheduling grace for the after-task to actually run.
    R::sleep(Duration::from_millis(750 + 500)).await;
    assert_eq!(ctr.load(Ordering::SeqCst), 2);
  }
}

#[cfg(all(test, feature = "tokio", feature = "time"))]
mod calendar_and_chance_tests {
  use core::{future::Future, time::Duration};

  use crate::{LocalRuntimeLite, tokio::TokioRuntime};

  #[derive(Debug, Clone, Copy)]
  struct DeterministicRuntime;

  impl LocalRuntimeLite for DeterministicRuntime {
    type LocalSpawner = <TokioRuntime as LocalRuntimeLite>::LocalSpawner;
    type BlockingSpawner = <TokioRuntime as LocalRuntimeLite>::BlockingSpawner;
    type Instant = <TokioRuntime as LocalRuntimeLite>::Instant;
    type LocalInterval = <TokioRuntime as LocalRuntimeLite>::LocalInterval;
    type LocalSleep = <TokioRuntime as LocalRuntimeLite>::LocalSleep;
    type LocalDelay<F>
      = <TokioRuntime as LocalRuntimeLite>::LocalDelay<F>
    where
      F: Future;
    type LocalTimeout<F>
      = <TokioRuntime as LocalRuntimeLite>::LocalTimeout<F>
    where
      F: Future;

    fn new() -> Self {
      Self
    }

    fn name() -> &'static str {
      "deterministic"
    }

    fn fqname() -> &'static str {
      "deterministic"
    }

    fn block_on<F: Future>(f: F) -> F::Output {
      TokioRuntime::block_on(f)
    }

    fn unix_time() -> Option<Duration> {
      Some(Duration::from_secs(1_700_000_000))
    }

    #[cfg(feature = "random")]
    fn fill_random(out: &mut [u8]) -> Result<(), crate::RandomError> {
      for (i, byte) in out.iter_mut().enumerate() {
        *byte = (i as u8).wrapping_mul(31).wrapping_add(7);
      }
      Ok(())
    }

    fn lookup(host: &str, port: u16) -> std::io::Result<std::vec::Vec<std::net::SocketAddr>> {
      if host == "example.invalid" {
        Ok(std::vec![std::net::SocketAddr::from((
          [127, 0, 0, 1],
          port
        ))])
      } else {
        Err(std::io::Error::new(
          std::io::ErrorKind::NotFound,
          "unknown host",
        ))
      }
    }

    fn interval_local(interval: Duration) -> Self::LocalInterval {
      TokioRuntime::interval_local(interval)
    }

    fn interval_local_at(start: Self::Instant, period: Duration) -> Self::LocalInterval {
      TokioRuntime::interval_local_at(start, period)
    }

    fn sleep_local(duration: Duration) -> Self::LocalSleep {
      TokioRuntime::sleep_local(duration)
    }

    fn sleep_local_until(instant: Self::Instant) -> Self::LocalSleep {
      TokioRuntime::sleep_local_until(instant)
    }

    fn delay_local<F: Future>(duration: Duration, fut: F) -> Self::LocalDelay<F> {
      TokioRuntime::delay_local(duration, fut)
    }

    fn delay_local_at<F: Future>(deadline: Self::Instant, fut: F) -> Self::LocalDelay<F> {
      TokioRuntime::delay_local_at(deadline, fut)
    }

    fn timeout_local<F: Future>(duration: Duration, future: F) -> Self::LocalTimeout<F> {
      TokioRuntime::timeout_local(duration, future)
    }

    fn timeout_local_at<F: Future>(deadline: Self::Instant, future: F) -> Self::LocalTimeout<F> {
      TokioRuntime::timeout_local_at(deadline, future)
    }
  }

  fn read_unix_time<R: LocalRuntimeLite>() -> Option<Duration> {
    R::unix_time()
  }

  #[test]
  fn default_unix_time_returns_system_clock() {
    let now = read_unix_time::<TokioRuntime>().expect("std runtime has a calendar");
    assert!(now.as_secs() > 1_700_000_000);
  }

  #[test]
  fn runtime_can_override_unix_time() {
    assert_eq!(
      read_unix_time::<DeterministicRuntime>(),
      Some(Duration::from_secs(1_700_000_000))
    );
  }

  #[cfg(feature = "random")]
  #[test]
  fn default_fill_random_produces_distinct_entropy() {
    let mut empty = [];
    TokioRuntime::fill_random(&mut empty).expect("empty slice succeeds");

    let mut a = [0u8; 32];
    let mut b = [0u8; 32];
    TokioRuntime::fill_random(&mut a).expect("first fill succeeds");
    TokioRuntime::fill_random(&mut b).expect("second fill succeeds");
    assert_ne!(a, [0u8; 32]);
    assert_ne!(a, b);
  }

  #[cfg(feature = "random")]
  #[test]
  fn runtime_can_override_fill_random_and_report_unavailable() {
    fn draw<R: LocalRuntimeLite>(out: &mut [u8]) -> Result<(), crate::RandomError> {
      R::fill_random(out)
    }

    let mut a = [0u8; 16];
    let mut b = [0u8; 16];
    draw::<DeterministicRuntime>(&mut a).expect("deterministic fill succeeds");
    draw::<DeterministicRuntime>(&mut b).expect("deterministic repeat succeeds");
    assert_eq!(a, b);
    assert_eq!(a[0], 7);
    assert_eq!(a[1], 38);

    let err = crate::RandomError::unavailable();
    assert!(!err.to_string().is_empty());
    let io_err: std::io::Error = err.into();
    assert_eq!(io_err.kind(), std::io::ErrorKind::Other);
  }

  #[test]
  fn default_lookup_resolves_loopback_literal() {
    let addrs = TokioRuntime::lookup("127.0.0.1", 8080).expect("loopback literal resolves");
    assert_eq!(
      addrs,
      std::vec![std::net::SocketAddr::from(([127, 0, 0, 1], 8080))]
    );
  }

  #[test]
  fn runtime_can_override_lookup() {
    fn resolve<R: LocalRuntimeLite>(
      host: &str,
      port: u16,
    ) -> std::io::Result<std::vec::Vec<std::net::SocketAddr>> {
      R::lookup(host, port)
    }

    let addrs = resolve::<DeterministicRuntime>("example.invalid", 443)
      .expect("overridden lookup resolves example.invalid");
    assert_eq!(
      addrs,
      std::vec![std::net::SocketAddr::from(([127, 0, 0, 1], 443))]
    );

    let err = resolve::<DeterministicRuntime>("other.invalid", 443)
      .expect_err("unknown host returns runtime error");
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
  }
}
