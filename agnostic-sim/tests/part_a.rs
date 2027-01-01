use core::{
  future::Future,
  pin::Pin,
  task::{Context, Poll},
  time::Duration,
};
use std::{
  collections::HashMap,
  panic::{AssertUnwindSafe, catch_unwind},
  sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
  },
  thread,
};

use agnostic_lite::{
  JoinHandle, LocalJoinHandle, LocalRuntimeLite, RuntimeLite,
  smol::SmolRuntime,
  time::{AsyncDelay, AsyncInterval, Instant},
  tokio::TokioRuntime,
};
use agnostic_sim::{Fault, Options, Sim, SimInstant, SimRuntime, same, seeds};
use futures_util::StreamExt;

// --- 1. agnostic_lite::tests over SimRuntime ---

#[test]
fn agnostic_lite_spawn_after_suite_passes_across_seeds() {
  for seed in 0..8 {
    Sim::new(Options::new(seed)).run(|_| async {
      agnostic_lite::tests::spawn_after_unittest::<SimRuntime>().await;
    });
    Sim::new(Options::new(seed)).run(|_| async {
      agnostic_lite::tests::spawn_after_cancel_unittest::<SimRuntime>().await;
    });
    Sim::new(Options::new(seed)).run(|_| async {
      agnostic_lite::tests::spawn_after_drop_unittest::<SimRuntime>().await;
    });
    Sim::new(Options::new(seed)).run(|_| async {
      agnostic_lite::tests::spawn_after_abort_unittest::<SimRuntime>().await;
    });
    Sim::new(Options::new(seed)).run(|_| async {
      agnostic_lite::tests::spawn_after_reset_to_pass_unittest::<SimRuntime>().await;
    });
    Sim::new(Options::new(seed)).run(|_| async {
      agnostic_lite::tests::spawn_after_reset_to_future_unittest::<SimRuntime>().await;
    });
  }
}

// --- 2. Beside the real runtimes (tokio and smol) ---

#[test]
fn dropped_handle_matches_both_tokio_and_smol_outcomes() {
  async fn dropped_task_ran<R: RuntimeLite>() -> bool {
    let ran = Arc::new(AtomicBool::new(false));
    let ran2 = ran.clone();
    let handle = R::spawn(async move {
      R::sleep(Duration::from_millis(20)).await;
      ran2.store(true, Ordering::SeqCst);
    });
    drop(handle);
    R::sleep(Duration::from_millis(60)).await;
    ran.load(Ordering::SeqCst)
  }

  let rt = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()
    .unwrap();
  let tokio_ran = rt.block_on(dropped_task_ran::<TokioRuntime>());
  let smol_ran = SmolRuntime::block_on(dropped_task_ran::<SmolRuntime>());
  assert!(tokio_ran, "tokio lets dropped JoinHandle keep running");
  assert!(!smol_ran, "smol cancels dropped JoinHandle");

  let mut saw_ran = false;
  let mut saw_cancelled = false;
  for seed in 0..100 {
    let (ran, _) = Sim::new(Options::new(seed)).run(|_| dropped_task_ran::<SimRuntime>());
    saw_ran |= ran;
    saw_cancelled |= !ran;
  }
  assert!(saw_ran, "sim must exhibit tokio's keep-running outcome");
  assert!(saw_cancelled, "sim must exhibit smol's cancel outcome");
}

#[test]
fn detached_handle_always_runs_in_tokio_smol_and_sim() {
  async fn detached_task_ran<R: RuntimeLite>() -> bool {
    let ran = Arc::new(AtomicBool::new(false));
    let ran2 = ran.clone();
    R::spawn(async move {
      R::sleep(Duration::from_millis(10)).await;
      ran2.store(true, Ordering::SeqCst);
    })
    .detach();
    R::sleep(Duration::from_millis(50)).await;
    ran.load(Ordering::SeqCst)
  }

  let rt = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()
    .unwrap();
  assert!(rt.block_on(detached_task_ran::<TokioRuntime>()));
  assert!(SmolRuntime::block_on(detached_task_ran::<SmolRuntime>()));

  for seed in 0..100 {
    let (ran, _) = Sim::new(Options::new(seed)).run(|_| detached_task_ran::<SimRuntime>());
    assert!(ran, "detached task must run on seed {seed}");
  }
}

#[test]
fn timeout_polls_future_before_clock_like_real_runtimes() {
  async fn ready_at_zero_timeout<R: RuntimeLite>() -> bool {
    R::timeout(Duration::ZERO, core::future::ready(7u32))
      .await
      .is_ok_and(|v| v == 7)
  }

  let rt = tokio::runtime::Builder::new_current_thread()
    .enable_all()
    .build()
    .unwrap();
  assert!(rt.block_on(ready_at_zero_timeout::<TokioRuntime>()));
  assert!(SmolRuntime::block_on(ready_at_zero_timeout::<SmolRuntime>()));

  for seed in 0..50 {
    let (ok, _) = Sim::new(Options::new(seed)).run(|_| ready_at_zero_timeout::<SimRuntime>());
    assert!(ok, "ready future must win over zero timeout on seed {seed}");
  }
}

#[test]
fn interval_reports_due_time_and_fires_missed_ticks_immediately() {
  for seed in 0..32 {
    Sim::new(Options::new(seed)).run(|_| async {
      let start = SimRuntime::now();
      let period = Duration::from_millis(100);
      let mut iv = SimRuntime::interval_at(start, period);

      let t0 = iv.next().await.unwrap();
      assert_eq!(t0, start);

      // Sleep past three ticks; they must be delivered one after another with their due times.
      SimRuntime::sleep(Duration::from_millis(350)).await;
      let before_burst = SimRuntime::now();
      let t1 = iv.next().await.unwrap();
      let t2 = iv.next().await.unwrap();
      let t3 = iv.next().await.unwrap();
      let after_burst = SimRuntime::now();

      assert_eq!(t1, start + period);
      assert_eq!(t2, start + period * 2);
      assert_eq!(t3, start + period * 3);
      assert!(
        after_burst.saturating_duration_since(before_burst) < Duration::from_millis(10),
        "missed ticks must fire without waiting another period"
      );

      iv.reset(Duration::from_millis(50));
      let reset_at = SimRuntime::now();
      let t4 = iv.next().await.unwrap();
      assert!(t4 >= reset_at + Duration::from_millis(49));
    });
  }
}

// --- 3. Clocks, calendar, chance, lookup, delay, local, block_on ---

#[test]
fn now_twice_in_one_step_covers_both_creeping_and_still() {
  let mut saw_still = false;
  let mut saw_crept = false;
  for seed in 0..100 {
    let ((a, b), _) = Sim::new(Options::new(seed)).run(|_| async {
      let a = SimRuntime::now();
      let b = SimRuntime::now();
      (a, b)
    });
    if a == b {
      saw_still = true;
    } else if b.checked_duration_since(a) == Some(Duration::from_nanos(1)) {
      saw_crept = true;
    } else {
      panic!("unexpected delta between consecutive now() calls: {a:?} -> {b:?}");
    }
  }
  assert!(saw_still, "half of seeds should hold now() still in a step");
  assert!(saw_crept, "half of seeds should creep now() by 1ns");
}

#[test]
fn instant_roundtrips_through_std_instant_and_starts_at_one_day() {
  Sim::new(Options::new(1)).run(|_| async {
    let now = SimRuntime::now();
    assert!(now.checked_sub(Duration::from_secs(3600)).is_some());
    let std_t: std::time::Instant = now.into();
    let back = SimInstant::from(std_t);
    assert_eq!(back, now);
  });
}

#[test]
fn calendar_moves_independently_of_monotonic_clock() {
  Sim::new(Options::new(5).with_calendar(Duration::from_secs(1_700_000_000))).run(
    |world| async move {
      let mono_start = SimRuntime::now();
      assert_eq!(
        SimRuntime::unix_time(),
        Some(Duration::from_secs(1_700_000_000))
      );

      SimRuntime::sleep(Duration::from_secs(10)).await;
      let cal_after = SimRuntime::unix_time().unwrap();
      assert!(cal_after >= Duration::from_secs(1_700_000_010));

      // Move calendar backward by an hour; monotonic clock must not go backward.
      world.move_calendar(Duration::from_secs(1_699_996_400));
      let mono_after = SimRuntime::now();
      assert!(mono_after >= mono_start + Duration::from_secs(10));
      let cal_back = SimRuntime::unix_time().unwrap();
      assert!(cal_back < Duration::from_secs(1_700_000_000));
    },
  );
}

#[test]
fn fill_random_is_isolated_from_dice_and_respects_no_chance() {
  let (bytes_a, _) = Sim::new(Options::new(99)).run(|_world| async move {
    let mut buf = [0u8; 32];
    SimRuntime::fill_random(&mut buf).unwrap();
    buf
  });

  let (bytes_b, rep_b) = Sim::new(Options::new(99)).run(|world| async move {
    // Burn scenario dice; program fill_random stream must stay untouched.
    let mut dice = world.dice();
    for _ in 0..100 {
      let _ = dice.next_u64();
    }
    let mut buf = [0u8; 32];
    SimRuntime::fill_random(&mut buf).unwrap();

    world.no_chance(true);
    assert!(SimRuntime::fill_random(&mut [0u8; 8]).is_err());
    world.no_chance(false);
    SimRuntime::fill_random(&mut [0u8; 8]).unwrap();
    buf
  });

  assert_eq!(bytes_a, bytes_b);
  assert_eq!(rep_b.faults().get(&Fault::FillRandomRefused), Some(&1));
}

#[test]
fn lookup_never_asks_the_real_system() {
  Sim::new(Options::new(11)).run(|_| async {
    let literal = SimRuntime::lookup("127.0.0.1", 8080).unwrap();
    assert_eq!(
      literal,
      vec![std::net::SocketAddr::from(([127, 0, 0, 1], 8080))]
    );

    let err = SimRuntime::lookup("localhost", 80).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
  });
}

#[test]
fn delay_abort_cancel_and_reset_work() {
  Sim::new(Options::new(12)).run(|_| async {
    let d1 = SimRuntime::delay(Duration::from_secs(10), async { 1u32 });
    d1.abort();
    assert!(d1.await.is_err());

    let d2 = SimRuntime::delay(Duration::from_secs(10), async { 2u32 });
    d2.cancel();
    assert_eq!(d2.await.unwrap(), 2);

    let start = SimRuntime::now();
    let d3 = SimRuntime::delay(Duration::from_secs(10), async { 3u32 });
    let mut d3 = Box::pin(d3);
    d3.as_mut().reset(Duration::from_millis(25));
    assert_eq!(d3.await.unwrap(), 3);
    assert!(start.elapsed() < Duration::from_secs(1));
  });
}

#[test]
fn spawn_local_works_and_can_be_disabled_for_smol_compatibility() {
  let (val, _) = Sim::new(Options::new(13)).run(|_| async {
    let local = std::rc::Rc::new(42u32);
    let local2 = local.clone();
    let handle = SimRuntime::spawn_local(async move {
      SimRuntime::sleep_local(Duration::from_millis(5)).await;
      *local2
    });
    handle.await.unwrap()
  });
  assert_eq!(val, 42);

  let res = catch_unwind(|| {
    Sim::new(Options::new(13).with_local_tasks(false)).run(|_| async {
      drop(SimRuntime::spawn_local(async {}));
    });
  });
  assert!(res.is_err(), "spawn_local must panic when disabled");
}

#[test]
fn block_on_outside_starts_seed_zero_and_inside_closure_names_section_6() {
  let val = SimRuntime::block_on(async {
    SimRuntime::sleep(Duration::from_millis(5)).await;
    123u32
  });
  assert_eq!(val, 123);

  let res = catch_unwind(|| {
    Sim::new(Options::new(14)).run(|_| async {
      let _ = SimRuntime::spawn_blocking(|| {
        SimRuntime::block_on(async {});
      })
      .await;
    });
  });
  let msg = panic_str(res.unwrap_err());
  assert!(
    msg.contains("section 6"),
    "block_on inside spawn_blocking must name section 6; got: {msg}"
  );
}

#[test]
fn spawn_blocking_respects_thread_limit_and_drop_semantics() {
  let (done, report) = Sim::new(Options::new(21).with_blocking_threads(2)).run(|_| async {
    let active = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    for i in 0..8usize {
      let active = active.clone();
      handles.push(SimRuntime::spawn_blocking(move || {
        active.fetch_add(1, Ordering::SeqCst);
        i * 2
      }));
    }
    let mut sum = 0;
    for h in handles {
      sum += h.await.unwrap();
    }
    (sum, active.load(Ordering::SeqCst))
  });
  assert_eq!(done, (56, 8));
  assert_eq!(report.blocking_threads(), 2);
  assert!(
    report.longest_blocking_line() >= 6,
    "6 of 8 closures should queue behind 2 threads, got {}",
    report.longest_blocking_line()
  );
  assert!(report.longest_blocking_wait() > Duration::ZERO);

  // Dropped blocking handle: both executed (tokio) and cancelled-before-begin (smol) occur.
  let mut saw_ran = false;
  let mut saw_cancelled = false;
  for seed in 0..100 {
    let (ran, _) = Sim::new(Options::new(seed).with_blocking_threads(1)).run(|_| async {
      let ran = Arc::new(AtomicBool::new(false));
      let ran2 = ran.clone();
      let h = SimRuntime::spawn_blocking(move || {
        ran2.store(true, Ordering::SeqCst);
      });
      drop(h);
      SimRuntime::sleep(Duration::from_secs(2)).await;
      ran.load(Ordering::SeqCst)
    });
    saw_ran |= ran;
    saw_cancelled |= !ran;
  }
  assert!(saw_ran);
  assert!(saw_cancelled);
}

#[test]
fn caught_panics_option_controls_task_and_closure_panics() {
  let failed = catch_unwind(|| {
    Sim::new(Options::new(30)).run(|_| async {
      let h = SimRuntime::spawn(async {
        panic!("boom");
      });
      let _ = h.await;
    });
  });
  let msg = panic_str(failed.unwrap_err());
  assert!(msg.contains("boom"));
  assert!(msg.contains("AGNOSTIC_SIM_SEED=0x1e"));

  let ((task_panic, blocking_panic), _) =
    Sim::new(Options::new(30).with_caught_panics(true)).run(|_| async {
      let h1 = SimRuntime::spawn(async {
        panic!("task boom");
      });
      let h2 = SimRuntime::spawn_blocking(|| {
        panic!("blocking boom");
      });
      let e1 = h1.await.unwrap_err();
      let e2 = h2.await.unwrap_err();
      (e1.is_panic(), e2.is_panic())
    });
  assert!(task_panic);
  assert!(blocking_panic);
}

// --- 4. Determinism, same, seeds, and planted mistakes ---

#[test]
fn same_and_seeds_verify_determinism_across_twenty_seeds() {
  for seed in 0..20 {
    let rep = same(Options::new(seed), |world| async move {
      let mut dice = world.dice();
      let mut handles = Vec::new();
      for i in 0..4u64 {
        let d = dice.between(Duration::from_millis(1)..Duration::from_millis(25));
        handles.push(SimRuntime::spawn(async move {
          SimRuntime::sleep(d).await;
          let mut buf = [0u8; 8];
          SimRuntime::fill_random(&mut buf).unwrap();
          SimRuntime::yield_now().await;
          i + u64::from(buf[0])
        }));
      }
      let bh = SimRuntime::spawn_blocking(|| 99u64);
      let mut acc = bh.await.unwrap();
      for h in handles {
        acc += h.await.unwrap();
      }
      acc
    });
    assert!(rep.steps() > 0);
  }

  let seen = Arc::new(AtomicUsize::new(0));
  let seen2 = seen.clone();
  seeds(16, move |seed| {
    let (_, rep) = Sim::new(Options::new(seed)).run(|_| async {
      SimRuntime::sleep(Duration::from_millis(3)).await;
    });
    assert!(rep.steps() > 0);
    seen2.fetch_add(1, Ordering::Relaxed);
  });
  assert_eq!(seen.load(Ordering::Relaxed), 16);
}

#[test]
fn planted_mistake_lost_wake_fails_with_waiting_task_and_seed() {
  struct LostWake;
  impl Future for LostWake {
    type Output = ();
    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
      Poll::Pending
    }
  }

  let res = catch_unwind(|| {
    Sim::new(Options::new(0xdead)).run(|_| async {
      let h = SimRuntime::spawn(LostWake);
      h.await.unwrap();
    });
  });
  let msg = panic_str(res.unwrap_err());
  assert!(msg.contains("stuck"), "expected stuck message, got: {msg}");
  assert!(
    msg.contains("task 0 (scenario)"),
    "must name scenario: {msg}"
  );
  assert!(
    msg.contains("task 1 (spawn)"),
    "must name waiting task: {msg}"
  );
  assert!(
    msg.contains("AGNOSTIC_SIM_SEED=0xdead"),
    "must print repeat command: {msg}"
  );
}

#[test]
fn planted_mistake_hashmap_order_is_caught_by_same() {
  let caught = (0..64u64).any(|seed| {
    catch_unwind(AssertUnwindSafe(|| {
      same(Options::new(seed), |_world| async move {
        let mut map = HashMap::new();
        for i in 0..8u64 {
          map.insert(i, i);
        }
        let first = *map.keys().next().unwrap();
        SimRuntime::sleep(Duration::from_millis(first + 1)).await;
      });
    }))
    .is_err()
  });
  assert!(caught, "same() must catch HashMap-order nondeterminism");
}

#[test]
fn planted_mistake_dropped_handle_instead_of_detached_found_within_1000_seeds() {
  let mut failed_on = None;
  for seed in 0..1000 {
    let res = catch_unwind(|| {
      Sim::new(Options::new(seed)).run(|_| async {
        let done = Arc::new(AtomicBool::new(false));
        let done2 = done.clone();
        // Bug: forgot `.detach()`, dropping the handle immediately.
        drop(SimRuntime::spawn(async move {
          SimRuntime::sleep(Duration::from_millis(5)).await;
          done2.store(true, Ordering::SeqCst);
        }));
        SimRuntime::sleep(Duration::from_millis(50)).await;
        assert!(done.load(Ordering::SeqCst), "background task never ran");
      });
    });
    if res.is_err() {
      failed_on = Some(seed);
      break;
    }
  }
  assert!(failed_on.is_some(), "bug must be caught within 1000 seeds");
}

#[test]
fn planted_mistake_foreign_thread_wake_fails_the_run() {
  struct ForeignWake(Arc<AtomicBool>);
  impl Future for ForeignWake {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
      if self.0.swap(true, Ordering::SeqCst) {
        return Poll::Ready(());
      }
      let waker = cx.waker().clone();
      thread::spawn(move || waker.wake()).join().unwrap();
      Poll::Pending
    }
  }

  let res = catch_unwind(|| {
    Sim::new(Options::new(77)).run(|_| async {
      ForeignWake(Arc::new(AtomicBool::new(false))).await;
    });
  });
  let msg = panic_str(res.unwrap_err());
  assert!(
    msg.contains("woken by a thread that the run does not know"),
    "expected foreign-wake failure, got: {msg}"
  );
}

#[test]
fn planted_mistake_wrong_deadline_under_starvation_caught_by_weighted_seeds() {
  // Task A yields 20 times assuming it finishes before 200us; weighted scheduling delays it.
  let mut caught = false;
  for seed in 0..1000 {
    let res = catch_unwind(|| {
      Sim::new(Options::new(seed)).run(|_| async {
        let start = SimRuntime::now();
        let h1 = SimRuntime::spawn(async move {
          for _ in 0..20 {
            SimRuntime::yield_now().await;
          }
          assert!(
            start.elapsed() < Duration::from_micros(250),
            "missed tight budget under sibling contention"
          );
        });
        let h2 = SimRuntime::spawn(async {
          for _ in 0..40 {
            SimRuntime::yield_now().await;
          }
        });
        h1.await.unwrap();
        h2.await.unwrap();
      });
    });
    if res.is_err() {
      caught = true;
      break;
    }
  }
  assert!(
    caught,
    "weighted scheduling must catch tight-budget assumption"
  );
}

#[test]
fn abort_drops_future_in_a_later_step_and_local_handle_detach_works() {
  for seed in 0..32 {
    let ((dropped_later, local_ran), _) = Sim::new(Options::new(seed)).run(|_| async {
      let dropped = Arc::new(AtomicBool::new(false));
      struct DropFlag(Arc<AtomicBool>);
      impl Drop for DropFlag {
        fn drop(&mut self) {
          self.0.store(true, Ordering::SeqCst);
        }
      }

      let flag = DropFlag(dropped.clone());
      let h = SimRuntime::spawn(async move {
        let _flag = flag;
        SimRuntime::sleep(Duration::from_secs(10)).await;
      });
      SimRuntime::yield_now().await;
      h.abort();
      let dropped_immediately = dropped.load(Ordering::SeqCst);
      SimRuntime::yield_now().await;
      let dropped_after_yield = dropped.load(Ordering::SeqCst);

      let local_done = Arc::new(AtomicBool::new(false));
      let local_done2 = local_done.clone();
      SimRuntime::spawn_local(async move {
        SimRuntime::sleep_local(Duration::from_millis(5)).await;
        local_done2.store(true, Ordering::SeqCst);
      })
      .detach();
      SimRuntime::sleep(Duration::from_millis(20)).await;

      (
        !dropped_immediately && dropped_after_yield,
        local_done.load(Ordering::SeqCst),
      )
    });
    assert!(
      dropped_later,
      "abort must drop future in a later step on seed {seed}"
    );
    assert!(local_ran, "detached spawn_local must run on seed {seed}");
  }
}

#[test]
fn ten_thousand_steps_smoke_and_max_steps_limit() {
  let (_, report) = Sim::new(Options::new(1)).run(|_| async {
    for _ in 0..10_000 {
      SimRuntime::yield_now().await;
    }
  });
  assert!(report.steps() >= 10_000);

  let limited = catch_unwind(|| {
    Sim::new(Options::new(1).with_max_steps(50)).run(|_| async {
      for _ in 0..100 {
        SimRuntime::yield_now().await;
      }
    });
  });
  let msg = panic_str(limited.unwrap_err());
  assert!(
    msg.contains("max_steps"),
    "expected max_steps failure, got: {msg}"
  );
}

#[test]
fn stale_wake_of_completed_task_does_not_consume_a_step() {
  struct WakeAndReady;
  impl Future for WakeAndReady {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
      cx.waker().wake_by_ref();
      Poll::Ready(())
    }
  }

  for seed in 0..16u64 {
    let (delta, _) = Sim::new(Options::new(seed)).run(|world| async move {
      let before = world.steps();
      for _ in 0..10 {
        let h = SimRuntime::spawn(WakeAndReady);
        h.await.unwrap();
      }
      world.steps() - before
    });
    assert_eq!(
      delta, 20,
      "seed {seed}: stale self-wakes of completed tasks must not cost phantom steps"
    );
  }
}

#[test]
fn dropping_completed_handles_does_not_count_cancelled_faults() {
  for seed in 0..16u64 {
    let (_, report) = Sim::new(Options::new(seed)).run(|_| async {
      let h1 = SimRuntime::spawn(async { 1usize });
      let h2 = SimRuntime::spawn_local(async { 2usize });
      let h3 = SimRuntime::spawn_blocking(|| 3usize);
      // Wait well past completion (even with 1s slow closure spike) before dropping handles.
      SimRuntime::sleep(Duration::from_secs(5)).await;
      drop(h1);
      drop(h2);
      drop(h3);
    });
    assert!(
      !report
        .faults()
        .contains_key(&Fault::DroppedHandleCancelledTask),
      "seed {seed}: finished spawn handle drop must not count as cancelled"
    );
    assert!(
      !report
        .faults()
        .contains_key(&Fault::DroppedLocalHandleCancelledTask),
      "seed {seed}: finished local handle drop must not count as cancelled"
    );
    assert!(
      !report
        .faults()
        .contains_key(&Fault::DroppedBlockingHandleCancelledClosure),
      "seed {seed}: finished blocking handle drop must not count as cancelled"
    );
  }
}

#[test]
fn exceeded_max_time_names_waiting_tasks() {
  let err = catch_unwind(|| {
    Sim::new(Options::new(701).with_max_time(Duration::from_secs(5))).run(|_| async {
      let h = SimRuntime::spawn(async {
        SimRuntime::sleep(Duration::from_secs(100)).await;
      });
      SimRuntime::sleep(Duration::from_secs(100)).await;
      h.await.unwrap();
    });
  })
  .expect_err("sleeping past max_time must fail");
  let msg = panic_str(err);
  assert!(msg.contains("exceeded max_time"), "got: {msg}");
  assert!(msg.contains("waiting tasks:"), "got: {msg}");
  assert!(msg.contains("task 0 (scenario)"), "got: {msg}");
  assert!(msg.contains("task 1 (spawn)"), "got: {msg}");
}

#[test]
fn panic_outside_poll_prints_seed_note_on_stderr() {
  if let Ok(case) = std::env::var("AGNOSTIC_SIM_E5_PANIC_CASE") {
    match case.as_str() {
      "closure" => {
        Sim::new(Options::new(0x1234)).run(|_world| -> core::future::Pending<()> {
          panic!("boom in scenario closure");
        });
      }
      "drop" => {
        Sim::new(Options::new(0x5678)).run(|_| async {
          struct Boom;
          impl Drop for Boom {
            fn drop(&mut self) {
              panic!("boom in teardown drop");
            }
          }
          let boom = Boom;
          let h = SimRuntime::spawn(async move {
            let _keep = boom;
            core::future::pending::<()>().await
          });
          h.detach();
        });
      }
      other => panic!("unexpected case: {other}"),
    }
    return;
  }

  let exe = std::env::current_exe().expect("current test exe");
  for (case, expected_seed) in [
    ("closure", "AGNOSTIC_SIM_SEED=0x1234"),
    ("drop", "AGNOSTIC_SIM_SEED=0x5678"),
  ] {
    let out = std::process::Command::new(&exe)
      .args([
        "--exact",
        "panic_outside_poll_prints_seed_note_on_stderr",
        "--nocapture",
      ])
      .env("AGNOSTIC_SIM_E5_PANIC_CASE", case)
      .output()
      .expect("spawn child test process");
    assert!(
      !out.status.success(),
      "case {case}: child must fail on panic"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
      stderr.contains(expected_seed),
      "case {case}: stderr must contain {expected_seed}, got:\n{stderr}"
    );
  }
}

// --- Letter F: SimSleep::reset, Duration::MAX, bounded seeds, nested Sim::run, drop drain ---

#[test]
fn sleep_reset_rearms_timer_with_saved_waker_without_repoll() {
  use agnostic_lite::time::AsyncLocalSleep;

  struct ResetWithoutRepoll {
    sleep: Pin<Box<agnostic_sim::SimSleep>>,
    phase: u8,
  }

  impl Future for ResetWithoutRepoll {
    type Output = Duration;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
      match self.phase {
        0 => {
          // Arm sleep for 10s, then immediately reset it to +2ms without polling it again.
          assert!(self.sleep.as_mut().poll(cx).is_pending());
          let target = SimInstant::now() + Duration::from_millis(2);
          self.sleep.as_mut().reset(target);
          self.phase = 1;
          Poll::Pending
        }
        1 => {
          // Woken directly by the reset timer!
          assert!(self.sleep.as_mut().poll(cx).is_ready());
          Poll::Ready(SimInstant::now().elapsed())
        }
        _ => unreachable!(),
      }
    }
  }

  let (_, rep) = Sim::new(Options::new(801)).run(|world| async move {
    let before = world.elapsed();
    let sleep = Box::pin(SimRuntime::sleep(Duration::from_secs(10)));
    let _ = ResetWithoutRepoll { sleep, phase: 0 }.await;
    let took = world.elapsed() - before;
    assert!(
      took < Duration::from_secs(1),
      "reset sleep must fire around 2ms, not 10s (took {took:?})"
    );
  });
  assert!(rep.steps() > 0);

  // Also test resetting to an already-passed deadline without repolling.
  struct ResetToPast {
    sleep: Pin<Box<agnostic_sim::SimSleep>>,
    phase: u8,
  }

  impl Future for ResetToPast {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
      match self.phase {
        0 => {
          assert!(self.sleep.as_mut().poll(cx).is_pending());
          let past = SimInstant::now() - Duration::from_millis(1);
          self.sleep.as_mut().reset(past);
          self.phase = 1;
          Poll::Pending
        }
        1 => {
          assert!(self.sleep.as_mut().poll(cx).is_ready());
          Poll::Ready(())
        }
        _ => unreachable!(),
      }
    }
  }

  Sim::new(Options::new(802)).run(|_| async {
    let sleep = Box::pin(SimRuntime::sleep(Duration::from_secs(10)));
    ResetToPast { sleep, phase: 0 }.await;
  });
}

#[test]
fn duration_max_waits_forever_for_timers_while_instant_add_still_panics() {
  use agnostic_lite::{AfterHandle, AsyncAfterSpawner, time::AsyncLocalDelay};
  use futures_util::future::{Either, select};

  Sim::new(Options::new(810)).run(|_| async {
    // 1. sleep(Duration::MAX) waits without panicking.
    let s_max = Box::pin(SimRuntime::sleep(Duration::MAX));
    let s_short = Box::pin(SimRuntime::sleep(Duration::from_millis(5)));
    assert!(matches!(select(s_max, s_short).await, Either::Right(_)));

    // 2. timeout(Duration::MAX, ...) completes cleanly.
    let val = SimRuntime::timeout(Duration::MAX, async {
      SimRuntime::sleep(Duration::from_millis(2)).await;
      42u32
    })
    .await
    .expect("Duration::MAX timeout must not expire");
    assert_eq!(val, 42);

    // 3. delay(Duration::MAX, ...) and delay.reset(Duration::MAX) do not panic.
    let mut d = Box::pin(SimRuntime::delay(Duration::MAX, async { 7u32 }));
    assert!(matches!(
      select(
        d.as_mut(),
        Box::pin(SimRuntime::sleep(Duration::from_millis(1)))
      )
      .await,
      Either::Right(_)
    ));
    d.as_mut().reset(Duration::MAX);
    d.abort();
    assert!(d.await.is_err());

    // 4. interval(Duration::MAX) and interval.reset(Duration::MAX) do not panic.
    let mut iv = SimRuntime::interval(Duration::MAX);
    assert!(matches!(
      select(
        Box::pin(iv.next()),
        Box::pin(SimRuntime::sleep(Duration::from_millis(1)))
      )
      .await,
      Either::Right(_)
    ));
    iv.reset(Duration::MAX);

    // 5. spawn_after(Duration::MAX, ...) and handle.reset(Duration::MAX) do not panic.
    let h = SimRuntime::spawn_after(Duration::MAX, async { 9u32 });
    h.reset(Duration::MAX);
    assert!(h.cancel().await.is_none());

    // 6. SimInstant + Duration::MAX still panics on overflow.
    let overflow = catch_unwind(|| {
      let _ = SimInstant::now() + Duration::MAX;
    });
    assert!(overflow.is_err(), "SimInstant + Duration::MAX must panic");
  });
}

#[test]
fn nested_sim_run_panics_and_preserves_outer_run() {
  Sim::new(Options::new(820)).run(|world| async move {
    let err = catch_unwind(|| {
      Sim::new(Options::new(1)).run(|_| async {});
    })
    .expect_err("nested Sim::run must panic");
    let msg = panic_str(err);
    assert!(msg.contains("cannot be nested"), "got: {msg}");

    // Outer run must still be intact after catching the nested Sim::run panic.
    let t0 = world.elapsed();
    SimRuntime::sleep(Duration::from_millis(5)).await;
    assert!(world.elapsed() >= t0 + Duration::from_millis(5));

    // Sim::run inside a spawn_blocking closure must also panic cleanly.
    let blocking_err = SimRuntime::spawn_blocking(|| {
      let err = catch_unwind(|| {
        Sim::new(Options::new(2)).run(|_| async {});
      })
      .expect_err("Sim::run inside spawn_blocking must panic");
      panic_str(err)
    })
    .await
    .unwrap();
    assert!(
      blocking_err.contains("spawn_blocking"),
      "got: {blocking_err}"
    );
  });
}

#[test]
fn teardown_drains_tasks_spawned_by_drop_before_leaving_thread() {
  let dropped = Arc::new(AtomicUsize::new(0));
  let dropped_outer = dropped.clone();

  Sim::new(Options::new(830)).run(move |_| async move {
    struct SpawnsOnDrop {
      remaining: usize,
      counter: Arc<AtomicUsize>,
    }
    impl Drop for SpawnsOnDrop {
      fn drop(&mut self) {
        // Must still have a live current run when dropped during teardown!
        let _ = SimInstant::now();
        self.counter.fetch_add(1, Ordering::SeqCst);
        if self.remaining > 0 {
          let next = SpawnsOnDrop {
            remaining: self.remaining - 1,
            counter: self.counter.clone(),
          };
          SimRuntime::spawn(async move {
            let _hold = next;
            core::future::pending::<()>().await
          })
          .detach();
        }
      }
    }

    let trigger = SpawnsOnDrop {
      remaining: 3,
      counter: dropped_outer,
    };
    SimRuntime::spawn(async move {
      let _hold = trigger;
      core::future::pending::<()>().await
    })
    .detach();
  });

  assert_eq!(
    dropped.load(Ordering::SeqCst),
    4,
    "teardown must drain chained tasks spawned in Drop before leaving the thread"
  );
}

#[test]
fn seeds_reaps_threads_incrementally_and_block_on_drives_unboxed_futures() {
  let ran = Arc::new(AtomicUsize::new(0));
  let ran_ref = ran.clone();
  seeds(128, move |seed| {
    Sim::new(Options::new(seed)).run(|_| async {
      SimRuntime::sleep(Duration::from_micros(10)).await;
    });
    ran_ref.fetch_add(1, Ordering::SeqCst);
  });
  assert_eq!(ran.load(Ordering::SeqCst), 128);

  let mut local = 0usize;
  SimRuntime::block_on(async {
    SimRuntime::sleep(Duration::from_millis(1)).await;
    local = 99;
  });
  assert_eq!(local, 99);
}

#[test]
#[ignore]
fn one_million_steps_throughput() {
  let started = std::time::Instant::now();
  let (_, rep) = Sim::new(Options::new(1_000_000).with_max_steps(2_000_000)).run(|_| async {
    for _ in 0..1_000_000u64 {
      SimRuntime::yield_now().await;
    }
  });
  let wall = started.elapsed();
  let steps_per_sec = (rep.steps() as f64) / wall.as_secs_f64();
  println!(
    "agnostic-sim throughput: {} steps in {:?} ({:.0} steps/s)",
    rep.steps(),
    wall,
    steps_per_sec
  );
  assert!(rep.steps() >= 1_000_000);
}

fn panic_str(payload: Box<dyn std::any::Any + Send>) -> String {
  if let Some(s) = payload.downcast_ref::<&str>() {
    (*s).to_owned()
  } else if let Some(s) = payload.downcast_ref::<String>() {
    s.clone()
  } else {
    "<non-string panic>".to_owned()
  }
}
