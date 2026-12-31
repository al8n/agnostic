use core::{
  future::Future,
  pin::pin,
  task::{Context, Poll},
  time::Duration,
};
use std::{
  cell::RefCell,
  collections::BTreeMap,
  env,
  fmt::Write as _,
  panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
  rc::Rc,
  sync::{Condvar, Mutex},
  thread,
};

use crate::{
  net::NetEvent,
  options::Options,
  rng::{between, nanos},
  task::SimJoinError,
  tcp::{handle_tcp_connect, handle_tcp_deliver, handle_tcp_down_timeout, wake_all},
  udp::{handle_udp_deliver, handle_udp_refused},
  world::{BOOT, Due, MAIN, Note, Run, Shared, Task, World, enter, leave, lock, panic_message},
};

/// What a finished run has to say about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
  seed: u64,
  steps: u64,
  elapsed: Duration,
  digest: u64,
  faults: BTreeMap<&'static str, u64>,
  blocking_threads: usize,
  longest_blocking_line: usize,
  longest_blocking_wait: Duration,
}

impl Report {
  /// The seed that drove this run.
  pub fn seed(&self) -> u64 {
    self.seed
  }

  /// How many task polls happened.
  pub fn steps(&self) -> u64 {
    self.steps
  }

  /// How far the simulated clock moved from the start of the run.
  pub fn elapsed(&self) -> Duration {
    self.elapsed
  }

  /// Deterministic digest over every pick, time, closure and random octet of the run.
  pub fn digest(&self) -> u64 {
    self.digest
  }

  /// How often each simulated fault or edge behaviour happened.
  pub fn faults(&self) -> &BTreeMap<&'static str, u64> {
    &self.faults
  }

  /// How many blocking threads the run had available for `spawn_blocking`.
  pub fn blocking_threads(&self) -> usize {
    self.blocking_threads
  }

  /// Maximum number of closures waiting in the `spawn_blocking` queue at once.
  pub fn longest_blocking_line(&self) -> usize {
    self.longest_blocking_line
  }

  /// Longest simulated time any `spawn_blocking` closure waited in the queue before starting.
  pub fn longest_blocking_wait(&self) -> Duration {
    self.longest_blocking_wait
  }
}

/// One simulated run.
#[derive(Debug, Clone)]
pub struct Sim {
  options: Options,
}

impl Sim {
  /// Prepares a run from `options`.
  pub fn new(options: Options) -> Self {
    Self { options }
  }

  /// Runs `scenario` to completion on the current thread and returns its output and [`Report`].
  pub fn run<F, Fut, T>(self, scenario: F) -> (T, Report)
  where
    F: FnOnce(World) -> Fut,
    Fut: Future<Output = T> + 'static,
    T: 'static,
  {
    let (out, report, _) = self.run_inner(scenario, false);
    (out, report)
  }

  /// Used by `SimRuntime::block_on` outside of a run, where `fut` need not be `'static`.
  pub(crate) fn block_on_unboxed<F: Future>(self, fut: F) -> F::Output {
    let shared = Shared::new(&self.options, false);
    let run = Rc::new(Run::new(shared.clone(), &self.options));
    let _guard = LeaveGuard { run: run.clone() };
    enter(run.clone());

    let mut fut = pin!(fut);
    let main_waker = shared.waker(MAIN);
    shared.wake(MAIN);

    loop {
      check_foreign(&run);
      drain_cancels(&run);
      process_due(&run);
      check_foreign(&run);

      if let Some(id) = shared.pick() {
        let step_num = shared.with(|st| {
          st.steps += 1;
          st.note(Note::Pick(id));
          st.steps
        });
        if step_num > self.options.max_steps {
          fail(
            &run,
            id,
            &format!("exceeded max_steps ({})", self.options.max_steps),
          );
        }
        let elapsed = shared.with(|st| st.now.saturating_sub(BOOT));
        if elapsed > self.options.max_time {
          fail(
            &run,
            id,
            &format!("exceeded max_time ({:?})", self.options.max_time),
          );
        }

        if id == MAIN {
          let mut cx = Context::from_waker(&main_waker);
          match catch_unwind(AssertUnwindSafe(|| fut.as_mut().poll(&mut cx))) {
            Ok(Poll::Ready(val)) => return val,
            Ok(Poll::Pending) => {}
            Err(payload) => {
              fail(
                &run,
                MAIN,
                &format!("scenario panicked: {}", panic_message(&*payload)),
              );
            }
          }
        } else {
          poll_spawned(&run, id);
        }

        advance_step_clock(&shared);
        continue;
      }

      if !jump_clock(&run, self.options.max_time) {
        let waiting = list_waiting(&run, true);
        fail(
          &run,
          MAIN,
          &format!("run is stuck; waiting tasks: {waiting}"),
        );
      }
    }
  }

  fn run_inner<F, Fut, T>(
    self,
    scenario: F,
    record: bool,
  ) -> (T, Report, Vec<(u64, Duration, &'static str, u64)>)
  where
    F: FnOnce(World) -> Fut,
    Fut: Future<Output = T> + 'static,
    T: 'static,
  {
    let shared = Shared::new(&self.options, record);
    let run = Rc::new(Run::new(shared.clone(), &self.options));
    let _guard = LeaveGuard { run: run.clone() };
    enter(run.clone());

    let output: Rc<RefCell<Option<T>>> = Rc::new(RefCell::new(None));
    let output_slot = output.clone();
    let world = World {
      shared: shared.clone(),
    };
    let fut = scenario(world);
    let main_waker = shared.waker(MAIN);
    let main_fut = Box::pin(async move {
      let val = fut.await;
      *output_slot.borrow_mut() = Some(val);
    });
    run.tasks.borrow_mut().insert(
      MAIN,
      Task {
        future: Some(main_fut),
        fail: None,
        waker: main_waker,
        kind: "scenario",
      },
    );
    shared.wake(MAIN);

    loop {
      check_foreign(&run);
      drain_cancels(&run);
      process_due(&run);
      check_foreign(&run);

      if let Some(val) = output.borrow_mut().take() {
        let (report, trace) = build_report(&shared);
        return (val, report, trace);
      }

      if let Some(id) = shared.pick() {
        let (step_num, elapsed) = shared.with(|st| {
          st.steps += 1;
          st.note(Note::Pick(id));
          st.trace("pick");
          (st.steps, st.now.saturating_sub(BOOT))
        });
        if step_num > self.options.max_steps {
          fail(
            &run,
            id,
            &format!("exceeded max_steps ({})", self.options.max_steps),
          );
        }
        if elapsed > self.options.max_time {
          fail(
            &run,
            id,
            &format!("exceeded max_time ({:?})", self.options.max_time),
          );
        }

        poll_spawned(&run, id);
        advance_step_clock(&shared);
        continue;
      }

      if !jump_clock(&run, self.options.max_time) {
        let waiting = list_waiting(&run, false);
        fail(
          &run,
          MAIN,
          &format!("run is stuck; waiting tasks: {waiting}"),
        );
      }
    }
  }
}

struct LeaveGuard {
  run: Rc<Run>,
}

impl Drop for LeaveGuard {
  fn drop(&mut self) {
    self.run.shared.close();
    let tasks = std::mem::take(&mut *self.run.tasks.borrow_mut());
    let closures = std::mem::take(&mut *self.run.closures.borrow_mut());
    let finishing = std::mem::take(&mut *self.run.finishing.borrow_mut());
    drop(tasks);
    drop(closures);
    drop(finishing);
    leave();
  }
}

fn check_foreign(run: &Run) {
  if lock(&run.shared.woken).foreign {
    fail(
      run,
      MAIN,
      "a task was woken by a thread that the run does not know; from here on it could not be \
       repeated",
    );
  }
}

fn drain_cancels(run: &Run) {
  loop {
    let cancels = run.shared.with(|st| std::mem::take(&mut st.cancels));
    if cancels.is_empty() {
      return;
    }
    for id in cancels {
      let removed_task = run.tasks.borrow_mut().remove(&id);
      if let Some(mut task) = removed_task {
        lock(&run.shared.woken).ids.remove(&id);
        run.shared.with(|st| {
          st.weights.remove(&id);
          st.digest.feed(b'x', id);
          st.note(Note::Cancel(id));
          st.trace("cancel");
        });
        let fail_cb = task.fail.take();
        drop(task);
        if let Some(cb) = fail_cb {
          cb(SimJoinError::canceled());
        }
        continue;
      }

      let removed_closure = run.closures.borrow_mut().remove(&id);
      if let Some(body) = removed_closure {
        let removed_due = run.shared.with(|st| {
          st.digest.feed(b'x', id);
          st.note(Note::Cancel(id));
          st.trace("cancel_closure");
          if let Some(pos) = st.line.iter().position(|&(queued, _)| queued == id) {
            st.line.remove(pos);
            return None;
          }
          let begin_key = st
            .due
            .iter()
            .find_map(|(&k, v)| matches!(v, Due::Begin(cid) if *cid == id).then_some(k));
          if let Some(k) = begin_key {
            let item = st.due.remove(&k);
            st.release_thread();
            item
          } else {
            None
          }
        });
        drop(removed_due);
        drop(body);
      }
    }
  }
}

fn process_due(run: &Run) {
  loop {
    let next = run.shared.with(|st| {
      let first_key = st.due.keys().next().copied()?;
      if first_key.0 > st.now {
        return None;
      }
      let item = st.due.remove(&first_key)?;
      st.digest.feed(b'd', nanos(first_key.0));
      Some(item)
    });
    let Some(item) = next else {
      return;
    };
    match item {
      Due::Timer(waker) => {
        run.shared.with(|st| {
          st.note(Note::Timer);
          st.trace("timer");
        });
        waker.wake();
      }
      Due::Begin(id) => {
        let body = run.closures.borrow_mut().remove(&id);
        let Some(body) = body else {
          run.shared.with(|st| st.release_thread());
          continue;
        };
        run.shared.with(|st| {
          st.digest.feed(b'B', id);
          st.note(Note::Begin(id));
          st.trace("closure_begin");
        });
        run.in_closure.set(true);
        let (publish, panic_msg) = body();
        run.in_closure.set(false);
        if let Some(msg) = panic_msg {
          if !run.caught_panics {
            drop(publish);
            fail(run, id, &format!("spawn_blocking closure panicked: {msg}"));
          }
          run.shared.with(|st| {
            st.digest.feed(b'P', id);
            st.note(Note::Panic(id));
            st.trace("closure_panic");
          });
        }
        run.finishing.borrow_mut().insert(id, publish);
        run.shared.with(|st| st.schedule_done(id));
      }
      Due::Done(id) => {
        let publish = run.finishing.borrow_mut().remove(&id);
        run.shared.with(|st| {
          st.digest.feed(b'E', id);
          st.note(Note::Done(id));
          st.trace("closure_done");
          st.release_thread();
        });
        if let Some(publish) = publish {
          publish();
        }
      }
      Due::Net(event) => {
        let wakers = run.shared.with(|st| {
          let mut wakers = Vec::new();
          match event {
            NetEvent::TcpConnect {
              attempt_id,
              client_addr,
              target,
              retries_left,
            } => handle_tcp_connect(
              st,
              attempt_id,
              client_addr,
              target,
              retries_left,
              &mut wakers,
            ),
            NetEvent::TcpDeliver {
              src_id,
              dst_id,
              segment,
              wire_len,
            } => handle_tcp_deliver(st, src_id, dst_id, segment, wire_len, &mut wakers),
            NetEvent::TcpDownTimeout {
              endpoint_id,
              stuck_since,
            } => handle_tcp_down_timeout(st, endpoint_id, stuck_since, &mut wakers),
            NetEvent::UdpDeliver {
              src_id,
              from,
              to,
              data,
              ecn,
            } => handle_udp_deliver(st, src_id, from, to, data, ecn, &mut wakers),
            NetEvent::UdpRefused { src_id } => handle_udp_refused(st, src_id, &mut wakers),
          }
          wakers
        });
        wake_all(wakers);
      }
    }
    drain_cancels(run);
  }
}

fn poll_spawned(run: &Run, id: u64) {
  let Some(mut task) = run.tasks.borrow_mut().remove(&id) else {
    return;
  };
  let Some(mut fut) = task.future.take() else {
    return;
  };
  let mut cx = Context::from_waker(&task.waker);
  match catch_unwind(AssertUnwindSafe(|| fut.as_mut().poll(&mut cx))) {
    Ok(Poll::Pending) => {
      task.future = Some(fut);
      run.tasks.borrow_mut().insert(id, task);
    }
    Ok(Poll::Ready(())) => {
      drop(fut);
      drop(task);
      run.shared.with(|st| {
        st.weights.remove(&id);
      });
    }
    Err(payload) => {
      drop(fut);
      let msg = panic_message(&*payload);
      let fail_cb = task.fail.take();
      drop(task);
      run.shared.with(|st| {
        st.weights.remove(&id);
      });
      if run.caught_panics && id != MAIN {
        run.shared.with(|st| {
          st.digest.feed(b'P', id);
          st.note(Note::Panic(id));
          st.trace("task_panic");
        });
        if let Some(cb) = fail_cb {
          cb(SimJoinError::panicked(msg));
        }
      } else {
        let who = if id == MAIN { "scenario" } else { "task" };
        fail(run, id, &format!("{who} panicked: {msg}"));
      }
    }
  }
}

fn advance_step_clock(shared: &Shared) {
  shared.with(|st| {
    let cost = between(
      &mut st.times,
      Duration::from_micros(1)..Duration::from_micros(20),
    );
    st.now = st.now.saturating_add(cost);
    st.digest.feed(b't', nanos(cost));
  });
}

fn jump_clock(run: &Run, max_time: Duration) -> bool {
  let jumped = run.shared.with(|st| {
    let Some(&(next_at, _)) = st.due.keys().next() else {
      return None;
    };
    if next_at > st.now {
      st.now = next_at;
    }
    st.digest.feed(b'j', nanos(st.now));
    st.note(Note::Jump);
    st.trace("jump");
    Some(st.now.saturating_sub(BOOT))
  });
  let Some(elapsed) = jumped else {
    return false;
  };
  if elapsed > max_time {
    fail(run, MAIN, &format!("exceeded max_time ({max_time:?})"));
  }
  true
}

fn list_waiting(run: &Run, include_main: bool) -> String {
  let mut parts = Vec::new();
  if include_main {
    parts.push("task 0 (scenario)".to_owned());
  }
  for (&id, task) in run.tasks.borrow().iter() {
    parts.push(format!("task {id} ({})", task.kind));
  }
  for &id in run.closures.borrow().keys() {
    parts.push(format!("closure {id} (queued)"));
  }
  for &id in run.finishing.borrow().keys() {
    parts.push(format!("closure {id} (finishing)"));
  }
  if parts.is_empty() {
    "none".to_owned()
  } else {
    parts.join(", ")
  }
}

fn build_report(shared: &Shared) -> (Report, Vec<(u64, Duration, &'static str, u64)>) {
  shared.with(|st| {
    let report = Report {
      seed: st.seed,
      steps: st.steps,
      elapsed: st.now.saturating_sub(BOOT),
      digest: st.digest.value(),
      faults: st.faults.clone(),
      blocking_threads: st.threads,
      longest_blocking_line: st.longest_line,
      longest_blocking_wait: st.longest_wait,
    };
    let trace = st.record.take().unwrap_or_default();
    (report, trace)
  })
}

fn fail(run: &Run, task_id: u64, reason: &str) -> ! {
  let note = run.shared.with(|st| {
    let mut out = String::new();
    let elapsed = st.now.saturating_sub(BOOT);
    let _ = writeln!(out, "agnostic-sim failure: {reason}");
    let _ = writeln!(
      out,
      "seed: 0x{:x} ({})  step: {}  elapsed: {:?}  task: {}",
      st.seed, st.seed, st.steps, elapsed, task_id
    );
    let _ = writeln!(out, "last {} events:", st.trail.len());
    for (at, entry) in &st.trail {
      let _ = writeln!(out, "  +{:?}  {entry}", at.saturating_sub(BOOT));
    }
    let _ = writeln!(out, "repeat: AGNOSTIC_SIM_SEED=0x{:x} cargo test", st.seed);
    out
  });
  panic!("{note}");
}

/// Runs `scenario` twice with `options`, each time on a fresh thread, and asserts that both runs
/// produce the exact same sequence of steps, times and digest.
///
/// If the two runs diverge, panics with the first step where they parted and what each run did.
pub fn same<F, Fut, T>(options: Options, scenario: F) -> Report
where
  F: Fn(World) -> Fut + Sync,
  Fut: Future<Output = T> + 'static,
  T: 'static,
{
  let run_once = || {
    let opts = options.clone();
    thread::scope(|s| {
      let handle = s.spawn(|| {
        let (_out, report, trace) = Sim::new(opts).run_inner(&scenario, true);
        (report, trace)
      });
      match handle.join() {
        Ok(res) => res,
        Err(payload) => resume_unwind(payload),
      }
    })
  };

  let (rep_a, trace_a) = run_once();
  let (rep_b, trace_b) = run_once();

  if rep_a.digest() != rep_b.digest() || trace_a != trace_b {
    let seed = options.seed();
    let min_len = trace_a.len().min(trace_b.len());
    let diff_idx = (0..min_len).find(|&i| trace_a[i] != trace_b[i]);
    let mut msg = String::new();
    let _ = writeln!(
      msg,
      "agnostic-sim::same: two runs with seed 0x{seed:x} diverged"
    );
    match diff_idx {
      Some(i) => {
        let (sa, ta, wa, da) = trace_a[i];
        let (sb, tb, wb, db) = trace_b[i];
        let _ = writeln!(msg, "first difference at event {i} (step {sa} vs {sb}):");
        let _ = writeln!(msg, "  run 1: +{ta:?}  {wa}  (digest 0x{da:016x})");
        let _ = writeln!(msg, "  run 2: +{tb:?}  {wb}  (digest 0x{db:016x})");
      }
      None => {
        let _ = writeln!(
          msg,
          "traces differed in length ({} vs {}), final digest 0x{:016x} vs 0x{:016x}",
          trace_a.len(),
          trace_b.len(),
          rep_a.digest(),
          rep_b.digest()
        );
      }
    }
    let _ = writeln!(msg, "repeat: AGNOSTIC_SIM_SEED=0x{seed:x} cargo test");
    panic!("{msg}");
  }

  rep_a
}

fn parse_seed_env(name: &str) -> Option<u64> {
  let raw = env::var(name).ok()?;
  let trimmed = raw.trim();
  if let Some(hex) = trimmed
    .strip_prefix("0x")
    .or_else(|| trimmed.strip_prefix("0X"))
  {
    Some(
      u64::from_str_radix(hex, 16)
        .unwrap_or_else(|e| panic!("invalid hex value in {name}={trimmed:?}: {e}")),
    )
  } else {
    Some(
      trimmed
        .parse::<u64>()
        .unwrap_or_else(|e| panic!("invalid integer value in {name}={trimmed:?}: {e}")),
    )
  }
}

/// Runs `scenario` over `count` seeds on parallel threads — one fresh thread per seed — honouring
/// `AGNOSTIC_SIM_SEED`, `AGNOSTIC_SIM_FROM`, and `AGNOSTIC_SIM_COUNT`.
pub fn seeds<F>(count: u64, scenario: F)
where
  F: Fn(u64) + Sync,
{
  if let Some(single) = parse_seed_env("AGNOSTIC_SIM_SEED") {
    thread::scope(|s| {
      let handle = s.spawn(|| scenario(single));
      if let Err(payload) = handle.join() {
        resume_unwind(payload);
      }
    });
    return;
  }

  let from = parse_seed_env("AGNOSTIC_SIM_FROM").unwrap_or(0);
  let total = parse_seed_env("AGNOSTIC_SIM_COUNT").unwrap_or(count);
  if total == 0 {
    return;
  }

  let limit = thread::available_parallelism()
    .map(usize::from)
    .unwrap_or(1)
    .max(1);
  let gate = (Mutex::new(0usize), Condvar::new());
  let failure: Mutex<Option<(u64, String)>> = Mutex::new(None);
  let scenario_ref = &scenario;
  let gate_ref = &gate;
  let failure_ref = &failure;

  thread::scope(|s| {
    let mut handles = Vec::new();
    for offset in 0..total {
      if lock(failure_ref).is_some() {
        break;
      }
      let seed = from.wrapping_add(offset);
      {
        let mut active = lock(&gate_ref.0);
        while *active >= limit {
          active = gate_ref
            .1
            .wait(active)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        *active += 1;
      }
      handles.push(s.spawn(move || {
        let res = catch_unwind(AssertUnwindSafe(|| scenario_ref(seed)));
        {
          let mut active = lock(&gate_ref.0);
          *active = active.saturating_sub(1);
          gate_ref.1.notify_one();
        }
        if let Err(payload) = res {
          let mut slot = lock(failure_ref);
          if slot.is_none() {
            *slot = Some((seed, panic_message(&*payload)));
          }
        }
      }));
    }
    for handle in handles {
      let _ = handle.join();
    }
  });

  if let Some((seed, msg)) = lock(&failure).take() {
    panic!("agnostic-sim::seeds failed on seed 0x{seed:x} ({seed}):\n{msg}");
  }
}
