use core::{
  future::Future,
  pin::{Pin, pin},
  task::{Context, Poll},
  time::Duration,
};
use std::{
  collections::BTreeMap,
  env,
  fmt::Write as _,
  panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
  rc::Rc,
  sync::{Mutex, mpsc},
  thread,
};

use crate::{
  host::{HeldClosure, HostAction, host_name},
  net::NetEvent,
  options::Options,
  rng::{between, nanos},
  task::SimJoinError,
  tcp::{
    LetGo, arrive, give_up, handle_tcp_connect, handle_tcp_rebind_reset, let_go, look_again,
    wake_all,
  },
  udp::{handle_udp_deliver, handle_udp_refused},
  world::{
    BOOT, Due, Fault, MAIN, Note, Run, SCENARIO_HOST, Shared, Task, World, enter, leave, lock,
    panic_message, try_current,
  },
};

type TraceLog = Vec<(u64, Duration, &'static str, u64)>;

/// What a finished run has to say about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
  seed: u64,
  steps: u64,
  elapsed: Duration,
  digest: u64,
  faults: BTreeMap<Fault, u64>,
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
  pub fn faults(&self) -> &BTreeMap<Fault, u64> {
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
    check_not_nested("block_on");
    let shared = Shared::new(&self.options, false);
    let run = Rc::new(Run::new(shared.clone(), &self.options));
    let _guard = LeaveGuard { run: run.clone() };
    enter(run.clone());

    let mut output = None;
    {
      let main_fut = pin!(async {
        output = Some(fut.await);
      });
      drive_loop(&run, &self.options, main_fut);
    }
    output.expect("scenario future completed without producing output")
  }

  fn run_inner<F, Fut, T>(self, scenario: F, record: bool) -> (T, Report, TraceLog)
  where
    F: FnOnce(World) -> Fut,
    Fut: Future<Output = T> + 'static,
    T: 'static,
  {
    check_not_nested("Sim::run");
    let shared = Shared::new(&self.options, record);
    let run = Rc::new(Run::new(shared.clone(), &self.options));
    let _guard = LeaveGuard { run: run.clone() };
    enter(run.clone());

    let world = World {
      shared: shared.clone(),
    };
    let fut = scenario(world);
    let mut output = None;
    {
      let main_fut = pin!(async {
        output = Some(fut.await);
      });
      drive_loop(&run, &self.options, main_fut);
    }
    let val = output.expect("scenario future completed without producing output");
    let (report, trace) = build_report(&shared);
    (val, report, trace)
  }
}

pub(crate) fn check_not_nested(caller: &str) {
  if let Some(run) = try_current() {
    if run.in_closure.get() {
      panic!(
        "agnostic-sim: {caller} cannot run inside a spawn_blocking closure (design section 6: \
         the simulator thread is occupied and cannot poll tasks; simulated threads come in part D)"
      );
    }
    panic!("agnostic-sim: {caller} cannot be nested inside a running Sim::run");
  }
}

fn drive_loop(run: &Rc<Run>, options: &Options, mut main_fut: Pin<&mut dyn Future<Output = ()>>) {
  let shared = &run.shared;
  let main_waker = shared.waker(MAIN);
  shared.wake(MAIN);

  loop {
    check_foreign(run);
    drain_host_actions(run);
    drain_cancels(run);
    process_due(run);
    drain_host_actions(run);
    check_foreign(run);

    if let Some(id) = shared.pick() {
      let (step_num, elapsed) = shared.with(|st| {
        st.steps += 1;
        st.note(Note::Pick(id));
        st.trace("pick");
        (st.steps, st.now.saturating_sub(BOOT))
      });
      if step_num > options.max_steps {
        fail(
          run,
          id,
          &format!("exceeded max_steps ({})", options.max_steps),
        );
      }
      if elapsed > options.max_time {
        let waiting = list_waiting(run);
        fail(
          run,
          id,
          &format!(
            "exceeded max_time ({:?}); waiting tasks: {waiting}",
            options.max_time
          ),
        );
      }

      if id == MAIN {
        let prev_host = run.current_host.replace(SCENARIO_HOST);
        let mut cx = Context::from_waker(&main_waker);
        let poll_res = catch_unwind(AssertUnwindSafe(|| main_fut.as_mut().poll(&mut cx)));
        run.current_host.set(prev_host);
        match poll_res {
          Ok(Poll::Ready(())) => {
            shared.retire_task(MAIN);
            shared.with(|st| {
              st.weights.remove(&MAIN);
              st.task_hosts.remove(&MAIN);
            });
            drain_host_actions(run);
            check_invariants(run, SCENARIO_HOST, MAIN);
            return;
          }
          Ok(Poll::Pending) => {
            drain_host_actions(run);
            check_invariants(run, SCENARIO_HOST, MAIN);
          }
          Err(payload) => {
            fail(
              run,
              MAIN,
              &format!("scenario panicked: {}", panic_message(&*payload)),
            );
          }
        }
      } else {
        let host_id = poll_spawned(run, id);
        drain_host_actions(run);
        check_invariants(run, host_id, id);
      }

      advance_step_clock(shared);
      continue;
    }

    if !jump_clock(run, options.max_time) {
      let waiting = list_waiting(run);
      fail(
        run,
        MAIN,
        &format!("run is stuck; waiting tasks: {waiting}"),
      );
    }
  }
}

struct LeaveGuard {
  run: Rc<Run>,
}

impl Drop for LeaveGuard {
  fn drop(&mut self) {
    struct FinishGuard {
      run: Rc<Run>,
    }
    impl Drop for FinishGuard {
      fn drop(&mut self) {
        if thread::panicking() && !self.run.noted.get() {
          self.run.noted.set(true);
          let host_id = self.run.current_host.get();
          let note = format_failure_note(&self.run, host_id, MAIN, "panic during run or teardown");
          eprintln!("{note}");
        }
        leave();
      }
    }
    let _finish = FinishGuard {
      run: self.run.clone(),
    };
    self.run.shared.close();
    for _ in 0..1_000 {
      let tasks = std::mem::take(&mut *self.run.tasks.borrow_mut());
      let closures = std::mem::take(&mut *self.run.closures.borrow_mut());
      let finishing = std::mem::take(&mut *self.run.finishing.borrow_mut());
      let programs = std::mem::take(&mut *self.run.host_programs.borrow_mut());
      let invariants = std::mem::take(&mut *self.run.invariants.borrow_mut());
      if tasks.is_empty()
        && closures.is_empty()
        && finishing.is_empty()
        && programs.is_empty()
        && invariants.is_empty()
      {
        break;
      }
      drop(tasks);
      drop(closures);
      drop(finishing);
      drop(programs);
      drop(invariants);
    }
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
    for (id, fault) in cancels {
      let removed_task = run.tasks.borrow_mut().remove(&id);
      if let Some(mut task) = removed_task {
        run.shared.retire_task(id);
        run.shared.with(|st| {
          if let Some(f) = fault {
            st.count(f);
          }
          st.weights.remove(&id);
          st.task_hosts.remove(&id);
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
      if let Some((hid, gen_num, body)) = removed_closure {
        let removed_due = run.shared.with(|st| {
          if let Some(f) = fault {
            st.count(f);
          }
          st.digest.feed(b'x', id);
          st.note(Note::Cancel(id));
          st.trace("cancel_closure");
          if let Some(h) = st.hosts.get_mut(&hid) {
            if let Some(pos) = h.line.iter().position(|&(queued, _)| queued == id) {
              h.line.remove(pos);
              return None;
            }
            if let Some(pos) = h
              .held_closures
              .iter()
              .position(|ev| matches!(ev, HeldClosure::Begin(cid) if *cid == id))
            {
              h.held_closures.remove(pos);
              if h.started_gen == gen_num {
                st.release_thread(hid);
              }
              return None;
            }
          }
          let begin_key = st
            .due
            .iter()
            .find_map(|(&k, v)| matches!(v, Due::Begin(cid) if *cid == id).then_some(k));
          if let Some(k) = begin_key {
            let item = st.due.remove(&k);
            if st.hosts.get(&hid).is_some_and(|h| h.started_gen == gen_num) {
              st.release_thread(hid);
            }
            item
          } else {
            None
          }
        });
        drop(removed_due);
        let prev_host = run.current_host.replace(hid);
        drop(body);
        run.current_host.set(prev_host);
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
        let meta = run
          .closures
          .borrow()
          .get(&id)
          .map(|(hid, gen_num, _)| (*hid, *gen_num));
        let Some((host_id, host_gen)) = meta else {
          continue;
        };
        let state = run.shared.with(|st| {
          let Some(h) = st.hosts.get_mut(&host_id) else {
            return 0u8; // dead
          };
          if !h.alive || h.started_gen != host_gen {
            return 0;
          }
          if h.held {
            h.held_closures.push_back(HeldClosure::Begin(id));
            return 1; // held
          }
          2 // run now
        });
        if state == 1 {
          continue;
        }
        let Some((_, _, body)) = run.closures.borrow_mut().remove(&id) else {
          continue;
        };
        if state == 0 {
          let prev_host = run.current_host.replace(host_id);
          drop(body);
          run.current_host.set(prev_host);
          continue;
        }
        run.shared.with(|st| {
          st.digest.feed(b'B', id);
          st.note(Note::Begin(id));
          st.trace("closure_begin");
        });
        let prev_host = run.current_host.replace(host_id);
        run.in_closure.set(true);
        run.closure_did_lookup.set(false);
        let (publish, panic_msg) = body();
        let did_lookup = run.closure_did_lookup.replace(false);
        run.in_closure.set(false);
        run.current_host.set(prev_host);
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
        run
          .finishing
          .borrow_mut()
          .insert(id, (host_id, host_gen, publish));
        run.shared.with(|st| st.schedule_done(id, did_lookup));
      }
      Due::Done(id) => {
        let meta = run
          .finishing
          .borrow()
          .get(&id)
          .map(|(hid, gen_num, _)| (*hid, *gen_num));
        let Some((host_id, host_gen)) = meta else {
          continue;
        };
        let state = run.shared.with(|st| {
          let Some(h) = st.hosts.get_mut(&host_id) else {
            return 0u8;
          };
          if !h.alive || h.started_gen != host_gen {
            return 0;
          }
          if h.held {
            h.held_closures.push_back(HeldClosure::Done(id));
            return 1;
          }
          st.digest.feed(b'E', id);
          st.note(Note::Done(id));
          st.trace("closure_done");
          st.release_thread(host_id);
          2
        });
        if state == 1 {
          continue;
        }
        let Some((_, _, publish)) = run.finishing.borrow_mut().remove(&id) else {
          continue;
        };
        if state == 2 {
          publish();
        } else {
          let prev_host = run.current_host.replace(host_id);
          drop(publish);
          run.current_host.set(prev_host);
        }
      }
      Due::Net(event) => {
        let wakers = run.shared.with(|st| {
          let mut wakers = Vec::new();
          match event {
            NetEvent::TcpConnect {
              attempt_id,
              client_host_id,
              client_addr,
              target,
              retries_left,
            } => handle_tcp_connect(
              st,
              attempt_id,
              client_host_id,
              client_addr,
              target,
              retries_left,
              &mut wakers,
            ),
            NetEvent::TcpArrive { stream, line } => arrive(st, stream, line, &mut wakers),
            NetEvent::TcpGiveUp {
              stream,
              line,
              since,
            } => give_up(st, stream, line, since, &mut wakers),
            NetEvent::TcpRebindReset { stream, end } => {
              handle_tcp_rebind_reset(st, stream, end, &mut wakers)
            }
            NetEvent::UdpDeliver {
              src_host,
              src_id,
              from,
              to,
              data,
              ecn,
            } => handle_udp_deliver(st, (src_host, src_id), from, to, data, ecn, &mut wakers),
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

fn poll_spawned(run: &Run, id: u64) -> u64 {
  let Some(mut task) = run.tasks.borrow_mut().remove(&id) else {
    return SCENARIO_HOST;
  };
  let host_id = task.host_id;
  let Some(mut fut) = task.future.take() else {
    return host_id;
  };
  let is_host_root = task.is_host_root;
  let prev_host = run.current_host.replace(host_id);
  let mut cx = Context::from_waker(&task.waker);
  let res = catch_unwind(AssertUnwindSafe(|| fut.as_mut().poll(&mut cx)));
  run.current_host.set(prev_host);

  match res {
    Ok(Poll::Pending) => {
      task.future = Some(fut);
      run.tasks.borrow_mut().insert(id, task);
    }
    Ok(Poll::Ready(())) => {
      run.shared.retire_task(id);
      drop(fut);
      drop(task);
      run.shared.with(|st| {
        st.weights.remove(&id);
        st.task_hosts.remove(&id);
      });
      if is_host_root {
        teardown_host(run, host_id, false);
      }
    }
    Err(payload) => {
      run.shared.retire_task(id);
      drop(fut);
      let msg = panic_message(&*payload);
      let fail_cb = task.fail.take();
      drop(task);
      run.shared.with(|st| {
        st.weights.remove(&id);
        st.task_hosts.remove(&id);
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
        if is_host_root {
          teardown_host(run, host_id, false);
        }
      } else {
        let who = if id == MAIN { "scenario" } else { "task" };
        fail_on(run, host_id, id, &format!("{who} panicked: {msg}"));
      }
    }
  }
  host_id
}

fn drain_host_actions(run: &Run) {
  loop {
    let actions = run.shared.with(|st| std::mem::take(&mut st.host_actions));
    if actions.is_empty() {
      return;
    }
    for (host_id, action) in actions {
      match action {
        HostAction::Kill => teardown_host(run, host_id, false),
        HostAction::CutPower => teardown_host(run, host_id, true),
        HostAction::Start => start_host(run, host_id),
      }
    }
  }
}

fn teardown_host(run: &Run, host_id: u64, silent: bool) {
  // 1. Mark the host dead and bump its ended generation first, and close every socket/listener
  //    owned by it before any of its futures or closures drop.
  let (ended_wakers, net_wakers) = run.shared.with(|st| {
    let mut ended_wakers = Vec::new();
    let Some(h) = st.hosts.get_mut(&host_id) else {
      return (ended_wakers, Vec::new());
    };
    h.alive = false;
    h.dead_silently = silent;
    h.held = false;
    h.root_task = None;
    h.ended_gen = h.started_gen;
    h.busy = 0;
    h.line.clear();
    h.held_closures.clear();
    let ended_gen = h.ended_gen;
    let ready_tokens: Vec<u64> = h
      .ended_waiters
      .iter()
      .filter_map(|(&tok, &(target, _))| (ended_gen >= target).then_some(tok))
      .collect();
    for tok in ready_tokens {
      if let Some((_, w)) = h.ended_waiters.remove(&tok) {
        ended_wakers.push(w);
      }
    }

    let mut wakers = Vec::new();
    let listener_ids: Vec<u64> = st
      .net
      .tcp_listeners
      .iter()
      .filter_map(|(&id, ln)| (ln.host_id == host_id).then_some(id))
      .collect();
    for lid in listener_ids {
      if let Some(mut ln) = st.net.tcp_listeners.remove(&lid) {
        if st.net.tcp_bind_index.get(&(ln.host_id, ln.addr)) == Some(&lid) {
          st.net.tcp_bind_index.remove(&(ln.host_id, ln.addr));
        }
        ln.accept_waiters.wake_all(&mut wakers);
        for pending in ln.queue {
          if let Some(s) = st.net.tcp_streams.get_mut(&pending.stream_id) {
            s.ends[1].handles = 0;
            if !silent {
              s.ends[1].linger = Some(Duration::ZERO);
            }
          }
          let_go(
            st,
            pending.stream_id,
            1,
            if silent { LetGo::Power } else { LetGo::Kill },
            &mut wakers,
          );
        }
      }
    }

    let stream_ends: Vec<(u64, usize)> = st
      .net
      .tcp_streams
      .iter()
      .flat_map(|(&sid, s)| {
        (0..2)
          .filter(move |&side| s.ends[side].host == host_id && s.ends[side].handles > 0)
          .map(move |side| (sid, side))
      })
      .collect();
    for (sid, side) in stream_ends {
      if let Some(s) = st.net.tcp_streams.get_mut(&sid) {
        s.ends[side].handles = 0;
      }
      let_go(
        st,
        sid,
        side,
        if silent { LetGo::Power } else { LetGo::Kill },
        &mut wakers,
      );
    }

    let udp_ids: Vec<u64> = st
      .net
      .udp_sockets
      .iter()
      .filter_map(|(&id, s)| (s.host_id == host_id).then_some(id))
      .collect();
    for uid in udp_ids {
      if let Some(mut sock) = st.net.udp_sockets.remove(&uid) {
        if let Some(list) = st.net.udp_bind_index.get_mut(&(sock.host_id, sock.addr)) {
          list.retain(|&entry| entry != uid);
          if list.is_empty() {
            st.net.udp_bind_index.remove(&(sock.host_id, sock.addr));
          }
        }
        sock.recv_waiters.wake_all(&mut wakers);
        sock.send_waiters.wake_all(&mut wakers);
      }
    }

    (ended_wakers, wakers)
  });

  // 2. Collect every task, queued blocking closure, and unpublished result of this host.
  let task_ids: Vec<u64> = run
    .tasks
    .borrow()
    .iter()
    .filter_map(|(&tid, t)| (t.host_id == host_id).then_some(tid))
    .collect();
  let mut removed_tasks = Vec::with_capacity(task_ids.len());
  {
    let mut tasks = run.tasks.borrow_mut();
    for tid in &task_ids {
      if let Some(t) = tasks.remove(tid) {
        removed_tasks.push(t);
      }
    }
  }
  {
    let mut woken = lock(&run.shared.woken);
    for &tid in &task_ids {
      woken.living.remove(&tid);
      woken.ids.remove(&tid);
    }
  }

  let closure_ids: Vec<u64> = run
    .closures
    .borrow()
    .iter()
    .filter_map(|(&cid, (hid, _, _))| (*hid == host_id).then_some(cid))
    .collect();
  let mut dropped_bodies = Vec::with_capacity(closure_ids.len());
  {
    let mut closures = run.closures.borrow_mut();
    for cid in &closure_ids {
      if let Some((_, _, body)) = closures.remove(cid) {
        dropped_bodies.push(body);
      }
    }
  }

  let finishing_ids: Vec<u64> = run
    .finishing
    .borrow()
    .iter()
    .filter_map(|(&cid, (hid, _, _))| (*hid == host_id).then_some(cid))
    .collect();
  let mut dropped_finishing = Vec::with_capacity(finishing_ids.len());
  {
    let mut finishing = run.finishing.borrow_mut();
    for cid in &finishing_ids {
      if let Some((_, _, publish)) = finishing.remove(cid) {
        dropped_finishing.push(publish);
      }
    }
  }

  for &tid in &task_ids {
    run.shared.retire_task(tid);
  }
  let removed_due = run.shared.with(|st| {
    for &tid in &task_ids {
      st.weights.remove(&tid);
      st.task_hosts.remove(&tid);
    }
    let mut removed = Vec::new();
    for cid in closure_ids {
      if let Some(k) = st
        .due
        .iter()
        .find_map(|(&k, v)| matches!(v, Due::Begin(c) if *c == cid).then_some(k))
        && let Some(item) = st.due.remove(&k)
      {
        removed.push(item);
      }
    }
    for cid in finishing_ids {
      if let Some(k) = st
        .due
        .iter()
        .find_map(|(&k, v)| matches!(v, Due::Done(c) if *c == cid).then_some(k))
        && let Some(item) = st.due.remove(&k)
      {
        removed.push(item);
      }
    }
    removed
  });
  drop(removed_due);

  // 3. Drop tasks, queued closure bodies, and unpublished results with `current_host = host_id`.
  let prev_host = run.current_host.replace(host_id);
  drop(removed_tasks);
  drop(dropped_bodies);
  drop(dropped_finishing);
  run.current_host.set(prev_host);

  wake_all(net_wakers);
  wake_all(ended_wakers);
}

fn start_host(run: &Run, host_id: u64) {
  let already_alive = run
    .shared
    .with(|st| st.hosts.get(&host_id).is_some_and(|h| h.alive));
  if already_alive {
    teardown_host(run, host_id, false);
  }

  let Some(factory) = run.host_programs.borrow().get(&host_id).cloned() else {
    return;
  };

  // Mark the host alive first (preserving `held`), then call the factory outside any borrow.
  let wakers = run.shared.with(|st| {
    let mut wakers = Vec::new();
    if let Some(h) = st.hosts.get_mut(&host_id) {
      h.alive = true;
      h.dead_silently = false;
      h.pending_starts = h.pending_starts.saturating_sub(1);
      h.started_gen = h.started_gen.wrapping_add(1);
    }
    look_again(st, &mut wakers);
    wakers
  });
  wake_all(wakers);

  let prev_host = run.current_host.replace(host_id);
  let fut = factory();
  run.current_host.set(prev_host);

  let task_id = run.shared.with(|st| {
    let tid = st.new_task_on(host_id);
    if let Some(h) = st.hosts.get_mut(&host_id) {
      h.root_task = Some(tid);
    }
    tid
  });
  let waker = run.shared.waker(task_id);
  run.tasks.borrow_mut().insert(
    task_id,
    Task {
      host_id,
      is_host_root: true,
      future: Some(fut),
      fail: None,
      waker,
      kind: "host",
    },
  );
  run.shared.register_task(task_id);
  run.shared.wake(task_id);
}

fn check_invariants(run: &Run, host_id: u64, last_task: u64) {
  let violated = {
    let invs = run.invariants.borrow();
    invs
      .iter()
      .find_map(|(rule, check)| (!check()).then(|| rule.clone()))
  };
  if let Some(rule) = violated {
    fail_on(
      run,
      host_id,
      last_task,
      &format!("invariant violated: {rule}"),
    );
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
    let &(next_at, _) = st.due.keys().next()?;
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
    let waiting = list_waiting(run);
    fail(
      run,
      MAIN,
      &format!("exceeded max_time ({max_time:?}); waiting tasks: {waiting}"),
    );
  }
  true
}

fn list_waiting(run: &Run) -> String {
  let mut parts = vec!["task 0 (scenario) [host=scenario]".to_owned()];
  run.shared.with(|st| {
    for (&id, task) in run.tasks.borrow().iter() {
      let hname = host_name(st, task.host_id);
      parts.push(format!("task {id} ({}) [host={hname}]", task.kind));
    }
    for (&id, (hid, _, _)) in run.closures.borrow().iter() {
      let hname = host_name(st, *hid);
      parts.push(format!("closure {id} (queued, host={hname})"));
    }
    for (&id, (hid, _, _)) in run.finishing.borrow().iter() {
      let hname = host_name(st, *hid);
      parts.push(format!("closure {id} (finishing, host={hname})"));
    }
  });
  if parts.is_empty() {
    "none".to_owned()
  } else {
    parts.join(", ")
  }
}

fn build_report(shared: &Shared) -> (Report, TraceLog) {
  shared.with(|st| {
    let report = Report {
      seed: st.seed,
      steps: st.steps,
      elapsed: st.now.saturating_sub(BOOT),
      digest: st.digest.value(),
      faults: st.faults.clone(),
      blocking_threads: st.hosts.get(&SCENARIO_HOST).map_or(1, |h| h.threads),
      longest_blocking_line: st.longest_line,
      longest_blocking_wait: st.longest_wait,
    };
    let trace = st.record.take().unwrap_or_default();
    (report, trace)
  })
}

fn fail(run: &Run, task_id: u64, reason: &str) -> ! {
  let hid = run.shared.with(|st| {
    st.task_hosts
      .get(&task_id)
      .copied()
      .unwrap_or(SCENARIO_HOST)
  });
  fail_on(run, hid, task_id, reason)
}

fn format_failure_note(run: &Run, host_id: u64, task_id: u64, reason: &str) -> String {
  run.shared.with(|st| {
    let mut out = String::new();
    let elapsed = st.now.saturating_sub(BOOT);
    let hname = host_name(st, host_id);
    let _ = writeln!(out, "agnostic-sim failure: {reason}");
    let _ = writeln!(
      out,
      "seed: 0x{:x} ({})  step: {}  elapsed: {:?}  host: {}  task: {}",
      st.seed, st.seed, st.steps, elapsed, hname, task_id
    );
    let _ = writeln!(out, "last {} events:", st.trail.len());
    for (at, entry) in &st.trail {
      let _ = writeln!(out, "  +{:?}  {entry}", at.saturating_sub(BOOT));
    }
    let _ = writeln!(out, "repeat: AGNOSTIC_SIM_SEED=0x{:x} cargo test", st.seed);
    out
  })
}

fn fail_on(run: &Run, host_id: u64, task_id: u64, reason: &str) -> ! {
  run.noted.set(true);
  let note = format_failure_note(run, host_id, task_id, reason);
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
  let failure: Mutex<Option<(u64, String)>> = Mutex::new(None);
  let scenario_ref = &scenario;
  let failure_ref = &failure;

  thread::scope(|s| {
    let (done_tx, done_rx) = mpsc::channel::<usize>();
    let mut slots: Vec<Option<thread::ScopedJoinHandle<'_, ()>>> =
      (0..limit).map(|_| None).collect();
    let mut free: Vec<usize> = (0..limit).rev().collect();

    for offset in 0..total {
      while let Ok(idx) = done_rx.try_recv() {
        if let Some(h) = slots[idx].take() {
          let _ = h.join();
        }
        free.push(idx);
      }
      if lock(failure_ref).is_some() {
        break;
      }
      let slot_idx = match free.pop() {
        Some(idx) => idx,
        None => {
          let idx = done_rx.recv().expect("worker slot channel closed");
          if let Some(h) = slots[idx].take() {
            let _ = h.join();
          }
          if lock(failure_ref).is_some() {
            break;
          }
          idx
        }
      };

      let seed = from.wrapping_add(offset);
      let tx = done_tx.clone();
      slots[slot_idx] = Some(s.spawn(move || {
        struct NotifyOnDrop {
          tx: mpsc::Sender<usize>,
          idx: usize,
        }
        impl Drop for NotifyOnDrop {
          fn drop(&mut self) {
            let _ = self.tx.send(self.idx);
          }
        }
        let _notify = NotifyOnDrop { tx, idx: slot_idx };
        let res = catch_unwind(AssertUnwindSafe(|| scenario_ref(seed)));
        if let Err(payload) = res {
          let mut slot = lock(failure_ref);
          if slot.is_none() {
            *slot = Some((seed, panic_message(&*payload)));
          }
        }
      }));
    }
    drop(done_tx);
    for handle in slots.into_iter().flatten() {
      let _ = handle.join();
    }
  });

  if let Some((seed, msg)) = lock(&failure).take() {
    panic!("agnostic-sim::seeds failed on seed 0x{seed:x} ({seed}):\n{msg}");
  }
}
