#![cfg(feature = "time")]

#[cfg(feature = "tokio")]
mod tokio_races {
  use std::{
    sync::{
      Arc,
      atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
  };

  use agnostic_lite::{AfterHandle, AsyncAfterSpawner, tokio::TokioSpawner};

  struct DropFlag(Arc<AtomicBool>);
  impl Drop for DropFlag {
    fn drop(&mut self) {
      self.0.store(true, Ordering::SeqCst);
    }
  }

  /// Detaching after reset without yielding must preserve the reset deadline.
  #[tokio::test(start_paused = true)]
  async fn reset_then_detach_preserves_new_deadline() {
    let ran = Arc::new(AtomicBool::new(false));
    let ran_t = Arc::clone(&ran);

    let handle = TokioSpawner::spawn_after(Duration::from_secs(1), async move {
      ran_t.store(true, Ordering::SeqCst);
    });
    handle.reset(Duration::from_secs(10));
    handle.detach();

    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::task::yield_now().await;
    assert!(
      !ran.load(Ordering::SeqCst),
      "detached task must not fire at the discarded 1s deadline"
    );

    tokio::time::advance(Duration::from_secs(8)).await;
    for _ in 0..8 {
      tokio::task::yield_now().await;
      if ran.load(Ordering::SeqCst) {
        break;
      }
    }
    assert!(
      ran.load(Ordering::SeqCst),
      "detached task must fire at the 10s reset deadline"
    );
  }

  /// Dropping the handle right after reset must also preserve the reset deadline.
  #[tokio::test(start_paused = true)]
  async fn reset_then_drop_preserves_new_deadline() {
    let ran = Arc::new(AtomicBool::new(false));
    let ran_t = Arc::clone(&ran);

    let handle = TokioSpawner::spawn_after(Duration::from_secs(1), async move {
      ran_t.store(true, Ordering::SeqCst);
    });
    handle.reset(Duration::from_secs(10));
    drop(handle);

    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::task::yield_now().await;
    assert!(
      !ran.load(Ordering::SeqCst),
      "dropped handle must not discard accepted reset deadline"
    );

    tokio::time::advance(Duration::from_secs(8)).await;
    for _ in 0..8 {
      tokio::task::yield_now().await;
      if ran.load(Ordering::SeqCst) {
        break;
      }
    }
    assert!(ran.load(Ordering::SeqCst));
  }

  /// Cancelling while pending must never turn into detachment when the handle drops.
  #[tokio::test(start_paused = true)]
  async fn cancel_while_waiting_never_detaches() {
    for _ in 0..32 {
      let ran = Arc::new(AtomicBool::new(false));
      let ran_t = Arc::clone(&ran);
      let handle = TokioSpawner::spawn_after(Duration::from_secs(1), async move {
        ran_t.store(true, Ordering::SeqCst);
      });
      // Let the worker poll once and park on the timer.
      tokio::task::yield_now().await;
      assert!(handle.cancel().await.is_none());

      tokio::time::advance(Duration::from_secs(5)).await;
      tokio::task::yield_now().await;
      assert!(
        !ran.load(Ordering::SeqCst),
        "canceled pending task must never run"
      );
    }
  }

  /// Cancelling while the user future is running must drop it and return `None`.
  #[tokio::test(start_paused = true)]
  async fn cancel_while_running_stops_and_drops_future() {
    let started = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicBool::new(false));
    let started_t = Arc::clone(&started);
    let dropped_t = Arc::clone(&dropped);

    let handle = TokioSpawner::spawn_after(Duration::from_millis(10), async move {
      let _guard = DropFlag(dropped_t);
      started_t.store(true, Ordering::SeqCst);
      core::future::pending::<u32>().await
    });

    tokio::time::advance(Duration::from_millis(20)).await;
    for _ in 0..8 {
      tokio::task::yield_now().await;
      if started.load(Ordering::SeqCst) {
        break;
      }
    }
    assert!(started.load(Ordering::SeqCst));
    assert!(handle.is_expired());
    assert!(!handle.is_finished());

    assert!(handle.cancel().await.is_none());
    assert!(
      dropped.load(Ordering::SeqCst),
      "running user future must be dropped on cancel"
    );
  }

  /// When the task completes before cancellation takes effect, `cancel()` must return its output.
  #[tokio::test(start_paused = true)]
  async fn cancel_after_completion_returns_output() {
    let handle = TokioSpawner::spawn_after(Duration::from_millis(5), async { 42u32 });
    tokio::time::advance(Duration::from_millis(10)).await;
    for _ in 0..8 {
      tokio::task::yield_now().await;
      if handle.is_finished() {
        break;
      }
    }
    assert!(handle.is_finished());
    let out = handle.cancel().await;
    assert_eq!(out.expect("completed task must return Some").unwrap(), 42);
  }

  /// Resetting to `Duration::MAX` must not panic; the task waits indefinitely and remains
  /// controllable by a later `reset` or `cancel`.
  #[tokio::test(start_paused = true)]
  async fn reset_duration_max_does_not_panic_and_stays_controllable() {
    // 1. Reset to Duration::MAX, advance far, then pull back to a representable deadline.
    let ran = Arc::new(AtomicBool::new(false));
    let ran_t = Arc::clone(&ran);
    let handle = TokioSpawner::spawn_after(Duration::from_secs(1), async move {
      ran_t.store(true, Ordering::SeqCst);
      7u32
    });
    tokio::task::yield_now().await;
    handle.reset(Duration::MAX);

    tokio::time::advance(Duration::from_secs(1_000)).await;
    for _ in 0..4 {
      tokio::task::yield_now().await;
    }
    assert!(!ran.load(Ordering::SeqCst));
    assert!(!handle.is_finished());
    assert!(!handle.is_expired());

    handle.reset(Duration::from_secs(1_005));
    tokio::time::advance(Duration::from_secs(5)).await;
    assert_eq!(handle.await.unwrap(), 7);
    assert!(ran.load(Ordering::SeqCst));

    // 2. Reset to Duration::MAX, then cancel cleanly.
    let ran2 = Arc::new(AtomicBool::new(false));
    let ran2_t = Arc::clone(&ran2);
    let handle2 = TokioSpawner::spawn_after(Duration::from_secs(1), async move {
      ran2_t.store(true, Ordering::SeqCst);
    });
    tokio::task::yield_now().await;
    handle2.reset(Duration::MAX);
    tokio::task::yield_now().await;
    assert!(handle2.cancel().await.is_none());
    assert!(!ran2.load(Ordering::SeqCst));
  }

  /// `spawn_after(Duration::MAX, ...)` must also wait without panicking and accept a later reset.
  #[tokio::test(start_paused = true)]
  async fn spawn_after_duration_max_waits_and_accepts_reset() {
    let handle = TokioSpawner::spawn_after(Duration::MAX, async { 99u32 });
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::task::yield_now().await;
    assert!(!handle.is_expired());
    assert!(!handle.is_finished());

    handle.reset(Duration::from_secs(61));
    tokio::time::advance(Duration::from_secs(1)).await;
    assert_eq!(handle.await.unwrap(), 99);
  }

  /// Repeated resets while the user future is running must neither panic nor re-run the task.
  #[tokio::test(start_paused = true)]
  async fn repeated_resets_while_running_are_no_ops() {
    let runs = Arc::new(AtomicUsize::new(0));
    let runs_t = Arc::clone(&runs);
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();

    let handle = TokioSpawner::spawn_after(Duration::from_millis(5), async move {
      runs_t.fetch_add(1, Ordering::SeqCst);
      let _ = gate_rx.await;
      123u32
    });

    tokio::time::advance(Duration::from_millis(10)).await;
    for _ in 0..8 {
      tokio::task::yield_now().await;
      if runs.load(Ordering::SeqCst) == 1 {
        break;
      }
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(handle.is_expired());

    for i in 0..2_000u64 {
      handle.reset(Duration::from_millis(i));
    }
    let _ = gate_tx.send(());
    assert_eq!(handle.await.unwrap(), 123);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
  }

  fn max_checked_add_duration(start: tokio::time::Instant) -> Duration {
    let mut lo: u128 = 0;
    let mut hi: u128 = u128::from(u64::MAX) * 1_000_000_000 + 999_999_999;
    while lo < hi {
      let mid = lo + (hi - lo).div_ceil(2);
      let secs = (mid / 1_000_000_000) as u64;
      let nanos = (mid % 1_000_000_000) as u32;
      if start.checked_add(Duration::new(secs, nanos)).is_some() {
        lo = mid;
      } else {
        hi = mid - 1;
      }
    }
    Duration::new((lo / 1_000_000_000) as u64, (lo % 1_000_000_000) as u32)
  }

  /// A deadline at the greatest duration for which `checked_add` succeeds leaves no rounding
  /// headroom for Tokio's timer wheel; both `reset` and `spawn_after` must treat it as "never"
  /// without panicking so a later reset runs the task once.
  #[tokio::test(start_paused = true)]
  async fn near_max_deadline_survives_rounding_and_accepts_reset() {
    let start = tokio::time::Instant::now();
    let max_d = max_checked_add_duration(start);
    assert!(start.checked_add(max_d).is_some());

    // 1. Reset an armed timer to `max_d`, then pull it back to a near deadline.
    let runs = Arc::new(AtomicUsize::new(0));
    let runs_t = Arc::clone(&runs);
    let handle = TokioSpawner::spawn_after(Duration::from_secs(1), async move {
      runs_t.fetch_add(1, Ordering::SeqCst);
      55u32
    });
    tokio::task::yield_now().await;
    handle.reset(max_d);
    for _ in 0..4 {
      tokio::task::yield_now().await;
    }
    assert!(!handle.is_finished());
    assert!(!handle.is_expired());

    handle.reset(Duration::from_secs(2));
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(handle.await.unwrap(), 55);
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    // 2. Spawn directly at the greatest representable duration, then reset to a near deadline.
    let start2 = tokio::time::Instant::now();
    let max_d2 = max_checked_add_duration(start2);
    assert!(start2.checked_add(max_d2).is_some());
    let runs2 = Arc::new(AtomicUsize::new(0));
    let runs2_t = Arc::clone(&runs2);
    let handle2 = TokioSpawner::spawn_after(max_d2, async move {
      runs2_t.fetch_add(1, Ordering::SeqCst);
      66u32
    });
    for _ in 0..4 {
      tokio::task::yield_now().await;
    }
    assert!(!handle2.is_finished());
    assert!(!handle2.is_expired());

    handle2.reset(Duration::from_secs(3));
    tokio::time::advance(Duration::from_secs(3)).await;
    assert_eq!(handle2.await.unwrap(), 66);
    assert_eq!(runs2.load(Ordering::SeqCst), 1);
  }
}

#[cfg(feature = "smol")]
mod smol_races {
  use std::{
    sync::{
      Arc,
      atomic::{AtomicBool, Ordering},
    },
    time::Duration,
  };

  use agnostic_lite::{AfterHandle, AsyncAfterSpawner, smol::SmolSpawner};

  struct DropFlag(Arc<AtomicBool>);
  impl Drop for DropFlag {
    fn drop(&mut self) {
      self.0.store(true, Ordering::SeqCst);
    }
  }

  #[test]
  fn smol_reset_then_detach_preserves_new_deadline() {
    futures::executor::block_on(async {
      let ran = Arc::new(AtomicBool::new(false));
      let ran_t = Arc::clone(&ran);
      let handle = SmolSpawner::spawn_after(Duration::from_millis(50), async move {
        ran_t.store(true, Ordering::SeqCst);
      });
      handle.reset(Duration::from_millis(350));
      handle.detach();

      async_io::Timer::after(Duration::from_millis(150)).await;
      assert!(
        !ran.load(Ordering::SeqCst),
        "smol detached task must not fire at discarded 50ms deadline"
      );

      async_io::Timer::after(Duration::from_millis(350)).await;
      assert!(
        ran.load(Ordering::SeqCst),
        "smol detached task must fire at 350ms reset deadline"
      );
    });
  }

  #[test]
  fn smol_cancel_and_abort_stop_waiting_and_running_tasks() {
    futures::executor::block_on(async {
      // Cancel while waiting.
      let ran = Arc::new(AtomicBool::new(false));
      let ran_t = Arc::clone(&ran);
      let h = SmolSpawner::spawn_after(Duration::from_millis(80), async move {
        ran_t.store(true, Ordering::SeqCst);
      });
      async_io::Timer::after(Duration::from_millis(15)).await;
      assert!(h.cancel().await.is_none());
      async_io::Timer::after(Duration::from_millis(120)).await;
      assert!(!ran.load(Ordering::SeqCst));

      // Cancel while running drops the user future.
      let started = Arc::new(AtomicBool::new(false));
      let dropped = Arc::new(AtomicBool::new(false));
      let started_t = Arc::clone(&started);
      let dropped_t = Arc::clone(&dropped);
      let h2 = SmolSpawner::spawn_after(Duration::from_millis(1), async move {
        let _guard = DropFlag(dropped_t);
        started_t.store(true, Ordering::SeqCst);
        core::future::pending::<u32>().await
      });
      for _ in 0..50 {
        if started.load(Ordering::SeqCst) {
          break;
        }
        async_io::Timer::after(Duration::from_millis(5)).await;
      }
      assert!(started.load(Ordering::SeqCst));
      assert!(h2.cancel().await.is_none());
      assert!(dropped.load(Ordering::SeqCst));

      // Abort while running drops the user future.
      let started2 = Arc::new(AtomicBool::new(false));
      let dropped2 = Arc::new(AtomicBool::new(false));
      let started2_t = Arc::clone(&started2);
      let dropped2_t = Arc::clone(&dropped2);
      let h3 = SmolSpawner::spawn_after(Duration::from_millis(1), async move {
        let _guard = DropFlag(dropped2_t);
        started2_t.store(true, Ordering::SeqCst);
        core::future::pending::<u32>().await
      });
      for _ in 0..50 {
        if started2.load(Ordering::SeqCst) {
          break;
        }
        async_io::Timer::after(Duration::from_millis(5)).await;
      }
      assert!(started2.load(Ordering::SeqCst));
      h3.abort();
      for _ in 0..50 {
        if dropped2.load(Ordering::SeqCst) {
          break;
        }
        async_io::Timer::after(Duration::from_millis(5)).await;
      }
      assert!(dropped2.load(Ordering::SeqCst));
    });
  }

  #[test]
  fn smol_reset_duration_max_then_cancel_does_not_panic() {
    futures::executor::block_on(async {
      let ran = Arc::new(AtomicBool::new(false));
      let ran_t = Arc::clone(&ran);
      let h = SmolSpawner::spawn_after(Duration::from_millis(40), async move {
        ran_t.store(true, Ordering::SeqCst);
      });
      h.reset(Duration::MAX);
      async_io::Timer::after(Duration::from_millis(80)).await;
      assert!(!ran.load(Ordering::SeqCst));
      assert!(!h.is_finished());
      assert!(h.cancel().await.is_none());
      assert!(!ran.load(Ordering::SeqCst));
    });
  }

  /// Polling a smol handle once with a custom `Wake` holding the sole sender of a oneshot channel
  /// awaited by the task, then dropping that waker and detaching the handle, must drop the stored
  /// waker so the detached task can finish.
  #[test]
  fn smol_detach_releases_polled_waker_so_task_finishes() {
    use core::{
      future::Future,
      pin::Pin,
      task::{Context, Waker},
    };
    use std::task::Wake;

    struct HoldingWake(
      #[allow(dead_code)] std::sync::Mutex<Option<futures::channel::oneshot::Sender<()>>>,
    );

    impl Wake for HoldingWake {
      fn wake(self: Arc<Self>) {}
    }

    futures::executor::block_on(async {
      let (tx, rx) = futures::channel::oneshot::channel::<()>();
      let done = Arc::new(AtomicBool::new(false));
      let done_t = Arc::clone(&done);

      let mut h = SmolSpawner::spawn_after(Duration::ZERO, async move {
        let _ = rx.await;
        done_t.store(true, Ordering::SeqCst);
      });

      let waker = Waker::from(Arc::new(HoldingWake(std::sync::Mutex::new(Some(tx)))));
      let mut cx = Context::from_waker(&waker);
      assert!(Pin::new(&mut h).poll(&mut cx).is_pending());

      drop(waker);
      h.detach();

      for _ in 0..200 {
        if done.load(Ordering::SeqCst) {
          break;
        }
        async_io::Timer::after(Duration::from_millis(5)).await;
      }
      assert!(
        done.load(Ordering::SeqCst),
        "detaching a polled handle must release its stored waker so the task finishes"
      );
    });
  }

  #[test]
  fn smol_detached_panicking_output_drop_does_not_abort_executor() {
    use std::sync::atomic::AtomicUsize;

    struct PanicOnDrop(Arc<AtomicUsize>);

    impl Drop for PanicOnDrop {
      fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        panic!("detached output drop panic");
      }
    }

    futures::executor::block_on(async {
      let drops = Arc::new(AtomicUsize::new(0));
      let drops_t = Arc::clone(&drops);
      let handle =
        SmolSpawner::spawn_after(
          Duration::from_millis(5),
          async move { PanicOnDrop(drops_t) },
        );
      handle.detach();

      for _ in 0..200 {
        if drops.load(Ordering::SeqCst) == 1 {
          break;
        }
        async_io::Timer::after(Duration::from_millis(5)).await;
      }
      assert_eq!(drops.load(Ordering::SeqCst), 1);

      let out = SmolSpawner::spawn_after(Duration::from_millis(5), async { 42u32 })
        .await
        .expect("second task must run after detached panicking output drop");
      assert_eq!(out, 42);
    });
  }
}
