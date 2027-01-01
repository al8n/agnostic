use std::{
  any::Any,
  cell::{Cell, RefCell},
  collections::{BTreeMap, BTreeSet, VecDeque},
  fmt,
  future::Future,
  net::IpAddr,
  pin::Pin,
  rc::Rc,
  sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
  task::{Wake, Waker},
  thread::{self, ThreadId},
  time::Duration,
};

use crate::{
  host::{
    HeldClosure, Host, HostAction, HostState, Living, ProgramFactory, alloc_host_ips,
    build_host_future, host_name,
  },
  net::{NetEvent, NetState, Plan},
  options::Options,
  rng::{Dice, Digest, Xoshiro, between, nanos},
  task::SimJoinError,
  tcp::{look_again, wake_all},
};

/// A run begins with the machine up for a day, or an `Instant` an hour ago would not exist.
pub(crate) const BOOT: Duration = Duration::from_secs(86_400);
/// The number of the scenario's own task.
pub(crate) const MAIN: u64 = 0;
/// Host ID of the top-level scenario itself.
pub(crate) const SCENARIO_HOST: u64 = 0;
pub(crate) const OUTSIDE: &str = "agnostic-sim: this call needs a run of the simulator on this \
                                  thread (`Sim::run`), and there is none";
const TRAIL: usize = 40;

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
  m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn panic_message(payload: &(dyn Any + Send)) -> String {
  if let Some(s) = payload.downcast_ref::<&str>() {
    (*s).to_owned()
  } else if let Some(s) = payload.downcast_ref::<String>() {
    s.clone()
  } else {
    "a panic without a message".to_owned()
  }
}

/// Simulated faults and notable scheduling or network events recorded in
/// [`Report::faults`](crate::Report::faults).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Fault {
  /// A dropped [`SimJoinHandle`](crate::SimJoinHandle) cancelled its live task.
  DroppedHandleCancelledTask,
  /// A dropped [`SimLocalJoinHandle`](crate::SimLocalJoinHandle) cancelled its live task.
  DroppedLocalHandleCancelledTask,
  /// A dropped [`SimBlockingHandle`](crate::SimBlockingHandle) cancelled a queued closure before it began.
  DroppedBlockingHandleCancelledClosure,
  /// [`SimRuntime::fill_random`](crate::SimRuntime) returned a simulated OS error.
  FillRandomRefused,
  /// A simulated DNS lookup experienced a 5-second slow spike.
  LookupTookFiveSeconds,
  /// A `spawn_blocking` closure experienced a 1-second slow spike.
  ClosureTookOneSecond,
  /// A host was killed via [`Host::kill`](crate::Host::kill).
  HostKilled,
  /// A host lost power via [`Host::cut_power`](crate::Host::cut_power).
  HostPowerCut,
  /// A host was started via [`Host::start`](crate::Host::start).
  HostStarted,
  /// A host was held via [`Host::hold`](crate::Host::hold).
  HostHeld,
  /// A host was rebound to new IP addresses via [`Host::rebind`](crate::Host::rebind).
  HostRebound,
  /// A TCP read returned `Poll::Pending` due to [`Plan::with_cuts`](crate::Plan::with_cuts).
  TcpReadCutPending,
  /// A TCP read returned fewer octets than were immediately available due to cuts.
  TcpShortRead,
  /// A TCP write returned `Poll::Pending` due to [`Plan::with_cuts`](crate::Plan::with_cuts).
  TcpWriteCutPending,
  /// A TCP write accepted fewer octets than buffer and window allowed due to cuts.
  TcpShortWrite,
  /// A TCP segment suffered simulated loss and exponential retransmission backoff.
  TcpSegmentRetransmitted,
  /// A spurious reset was sent on a live TCP stream due to [`Plan::with_resets`](crate::Plan::with_resets).
  TcpLinkReset,
  /// A TCP stream's write side timed out after remaining cut for too long.
  TcpWriteTimedOut,
  /// Dropping or killing a TCP end with unread octets or `linger(0)` sent a reset.
  TcpDropSentReset,
  /// A TCP `connect` attempt timed out because the link was cut, host dark/absent, or backlog full.
  TcpConnectTimedOut,
  /// A TCP `connect` attempt was refused because no listener was bound on the target port.
  TcpConnectRefused,
  /// A TCP `connect` attempt retried after finding the listener backlog full.
  TcpConnectBacklogRetry,
  /// A link stall delayed a TCP segment or UDP datagram.
  LinkStalled,
  /// A UDP datagram was dropped because the link plan was down.
  UdpDroppedLinkDown,
  /// A UDP datagram was dropped because its payload exceeded the link MTU.
  UdpDroppedMtu,
  /// A UDP datagram was dropped by [`Plan::with_loss`](crate::Plan::with_loss).
  UdpLost,
  /// A UDP datagram was duplicated by [`Plan::with_copies`](crate::Plan::with_copies).
  UdpDuplicated,
  /// A UDP datagram had a bit flipped by [`Plan::with_flipped_bits`](crate::Plan::with_flipped_bits).
  UdpBitFlipped,
  /// An ECT-capable UDP datagram was marked CE by [`Plan::with_ecn_marks`](crate::Plan::with_ecn_marks).
  UdpEcnMarked,
  /// A UDP datagram was dropped because the destination receive queue was full.
  UdpDroppedRecvQueueFull,
  /// A UDP datagram was dropped because its directional rate-pacing queue wait exceeded 200 ms.
  UdpDroppedRateQueue,
}

impl Fault {
  /// Every fault kind defined by this crate.
  pub const ALL: &'static [Self] = &[
    Self::DroppedHandleCancelledTask,
    Self::DroppedLocalHandleCancelledTask,
    Self::DroppedBlockingHandleCancelledClosure,
    Self::FillRandomRefused,
    Self::LookupTookFiveSeconds,
    Self::ClosureTookOneSecond,
    Self::HostKilled,
    Self::HostPowerCut,
    Self::HostStarted,
    Self::HostHeld,
    Self::HostRebound,
    Self::TcpReadCutPending,
    Self::TcpShortRead,
    Self::TcpWriteCutPending,
    Self::TcpShortWrite,
    Self::TcpSegmentRetransmitted,
    Self::TcpLinkReset,
    Self::TcpWriteTimedOut,
    Self::TcpDropSentReset,
    Self::TcpConnectTimedOut,
    Self::TcpConnectRefused,
    Self::TcpConnectBacklogRetry,
    Self::LinkStalled,
    Self::UdpDroppedLinkDown,
    Self::UdpDroppedMtu,
    Self::UdpLost,
    Self::UdpDuplicated,
    Self::UdpBitFlipped,
    Self::UdpEcnMarked,
    Self::UdpDroppedRecvQueueFull,
    Self::UdpDroppedRateQueue,
  ];
}

/// One thing that happened, for the note of a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Note {
  Pick(u64),
  Timer,
  Begin(u64),
  Done(u64),
  Spawn(u64),
  Closure(u64),
  Cancel(u64),
  Jump,
  Panic(u64),
  Refused,
  NetAccept(u64),
  UdpSend(usize),
}

impl fmt::Display for Note {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Pick(MAIN) => f.write_str("the scenario ran"),
      Self::Pick(id) => write!(f, "task {id} ran"),
      Self::Timer => f.write_str("a timer ended"),
      Self::Begin(id) => write!(f, "closure {id} began"),
      Self::Done(id) => write!(f, "closure {id} was finished"),
      Self::Spawn(id) => write!(f, "task {id} was born"),
      Self::Closure(id) => write!(f, "closure {id} was handed in"),
      Self::Cancel(id) => write!(f, "{id} was dropped"),
      Self::Jump => f.write_str("the clock jumped to what is due next"),
      Self::Panic(id) => write!(f, "task {id} panicked, and the panic was caught"),
      Self::Refused => f.write_str("fill_random was refused"),
      Self::NetAccept(id) => write!(f, "tcp connection {id} accepted"),
      Self::UdpSend(len) => write!(f, "udp sent {len} octets"),
    }
  }
}

/// What is due at a time.
pub(crate) enum Due {
  Timer(Waker),
  Begin(u64),
  Done(u64),
  Net(NetEvent),
}

pub(crate) struct Woken {
  pub(crate) living: BTreeSet<u64>,
  pub(crate) ids: BTreeSet<u64>,
  pub(crate) foreign: bool,
  pub(crate) over: bool,
}

pub(crate) struct State {
  pub(crate) seed: u64,
  /// How long the machine has been up.
  pub(crate) now: Duration,
  /// In half of the runs each reading of the clock moves it on by a nanosecond.
  pub(crate) creeping: bool,
  pub(crate) calendar_at: Duration,
  pub(crate) calendar_mark: Duration,
  pub(crate) no_chance: bool,
  next_id: u64,
  pub(crate) due: BTreeMap<(Duration, u64), Due>,
  pub(crate) order: Xoshiro,
  pub(crate) times: Xoshiro,
  pub(crate) closures: Xoshiro,
  pub(crate) program: Xoshiro,
  pub(crate) scenario: Xoshiro,
  pub(crate) digest: Digest,
  pub(crate) trail: VecDeque<(Duration, Note)>,
  pub(crate) steps: u64,
  pub(crate) weighted: bool,
  pub(crate) weights: BTreeMap<u64, u32>,
  /// As on smol: a dropped handle cancels its task, and a closure that has not begun.
  pub(crate) drop_cancels: bool,
  pub(crate) cancels: Vec<(u64, Option<Fault>)>,
  pub(crate) blocking_threads_opt: Option<usize>,
  pub(crate) longest_line: usize,
  pub(crate) longest_wait: Duration,
  pub(crate) faults: BTreeMap<Fault, u64>,
  pub(crate) record: Option<Vec<(u64, Duration, &'static str, u64)>>,
  pub(crate) net: NetState,
  pub(crate) hosts: BTreeMap<u64, HostState>,
  pub(crate) ip_to_host: BTreeMap<IpAddr, u64>,
  pub(crate) next_host_ip: u32,
  pub(crate) host_actions: Vec<(u64, HostAction)>,
  pub(crate) task_hosts: BTreeMap<u64, u64>,
  pub(crate) dns: BTreeMap<String, Vec<IpAddr>>,
  pub(crate) over: bool,
}

impl State {
  fn new(options: &Options, record: bool) -> Self {
    let seed = options.seed;
    let mut order = Xoshiro::stream(seed, 0);
    let times = Xoshiro::stream(seed, 1);
    let mut weather = Xoshiro::stream(seed, 2);
    let mut closures = Xoshiro::stream(seed, 3);
    let program = Xoshiro::stream(seed, 4);
    let scenario = Xoshiro::stream(seed, 5);
    let weighted = order.below(2) == 1;
    let creeping = weather.below(2) == 1;
    let drop_cancels = weather.below(2) == 1;
    let scenario_threads = options
      .blocking_threads
      .unwrap_or_else(|| [1, 4, 32, 512][closures.below(4) as usize]);
    let mut digest = Digest::new();
    digest.feed(b'S', seed);
    let mut hosts = BTreeMap::new();
    let scenario_v4 = std::net::Ipv4Addr::new(10, 255, 255, 254);
    let scenario_v6 = std::net::Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0xffff, 0xfffe);
    hosts.insert(
      SCENARIO_HOST,
      HostState {
        id: SCENARIO_HOST,
        name: "scenario".to_owned(),
        v4: scenario_v4,
        v6: scenario_v6,
        internal_v4: std::net::Ipv4Addr::LOCALHOST,
        internal_v6: std::net::Ipv6Addr::LOCALHOST,
        alive: true,
        dead_silently: false,
        held: false,
        started_gen: 1,
        ended_gen: 0,
        pending_starts: 0,
        root_task: Some(MAIN),
        ended_waiters: BTreeMap::new(),
        threads: scenario_threads,
        busy: 0,
        line: VecDeque::new(),
        held_closures: VecDeque::new(),
      },
    );
    let mut ip_to_host = BTreeMap::new();
    ip_to_host.insert(IpAddr::V4(scenario_v4), SCENARIO_HOST);
    ip_to_host.insert(IpAddr::V6(scenario_v6), SCENARIO_HOST);
    let mut state = Self {
      seed,
      now: BOOT,
      creeping,
      calendar_at: options.calendar,
      calendar_mark: BOOT,
      no_chance: false,
      next_id: MAIN,
      due: BTreeMap::new(),
      order,
      times,
      closures,
      program,
      scenario,
      digest,
      trail: VecDeque::with_capacity(TRAIL),
      steps: 0,
      weighted,
      weights: BTreeMap::new(),
      drop_cancels,
      cancels: Vec::new(),
      blocking_threads_opt: options.blocking_threads,
      longest_line: 0,
      longest_wait: Duration::ZERO,
      faults: BTreeMap::new(),
      record: record.then(Vec::new),
      net: NetState::new(seed),
      hosts,
      ip_to_host,
      next_host_ip: 1,
      host_actions: Vec::new(),
      task_hosts: BTreeMap::new(),
      dns: BTreeMap::new(),
      over: false,
    };
    let weight = state.draw_weight();
    state.weights.insert(MAIN, weight);
    state.task_hosts.insert(MAIN, SCENARIO_HOST);
    state
  }

  pub(crate) fn next_id(&mut self) -> u64 {
    self.next_id += 1;
    self.next_id
  }

  pub(crate) fn note(&mut self, note: Note) {
    if self.trail.len() == TRAIL {
      self.trail.pop_front();
    }
    self.trail.push_back((self.now, note));
  }

  pub(crate) fn trace(&mut self, what: &'static str) {
    if let Some(rec) = &mut self.record {
      let elapsed = self.now.saturating_sub(BOOT);
      rec.push((self.steps, elapsed, what, self.digest.value()));
    }
  }

  pub(crate) fn count(&mut self, fault: Fault) {
    *self.faults.entry(fault).or_insert(0) += 1;
  }

  fn draw_weight(&mut self) -> u32 {
    if self.weighted {
      [1, 10, 100][self.order.below(3) as usize]
    } else {
      1
    }
  }

  pub(crate) fn new_task_on(&mut self, host_id: u64) -> u64 {
    let id = self.next_id();
    let weight = self.draw_weight();
    self.weights.insert(id, weight);
    self.task_hosts.insert(id, host_id);
    self.digest.feed(b's', id);
    self.note(Note::Spawn(id));
    id
  }

  pub(crate) fn draw_blocking_threads(&mut self) -> usize {
    self
      .blocking_threads_opt
      .unwrap_or_else(|| [1, 4, 32, 512][self.closures.below(4) as usize])
  }

  pub(crate) fn queue_closure(&mut self, host_id: u64, id: u64) {
    self.digest.feed(b'q', id);
    self.note(Note::Closure(id));
    let now = self.now;
    let mut new_longest = self.longest_line;
    let begin_now = if let Some(h) = self.hosts.get_mut(&host_id) {
      if h.busy < h.threads {
        h.busy += 1;
        true
      } else {
        h.line.push_back((id, now));
        new_longest = new_longest.max(h.line.len());
        false
      }
    } else {
      false
    };
    self.longest_line = new_longest;
    if begin_now {
      self.schedule_begin(id);
    }
  }

  fn schedule_begin(&mut self, id: u64) {
    let wait = between(&mut self.closures, Duration::ZERO..Duration::from_millis(1));
    self.digest.feed(b'b', nanos(wait));
    let key = (self.now + wait, self.next_id());
    self.due.insert(key, Due::Begin(id));
  }

  pub(crate) fn schedule_done(&mut self, id: u64, is_lookup: bool) {
    let took = if is_lookup {
      if self.closures.below(32) == 0 {
        self.count(Fault::LookupTookFiveSeconds);
        Duration::from_secs(5)
      } else {
        between(
          &mut self.closures,
          Duration::from_micros(100)..Duration::from_millis(50),
        )
      }
    } else if self.closures.below(64) == 0 {
      self.count(Fault::ClosureTookOneSecond);
      Duration::from_secs(1)
    } else {
      between(
        &mut self.closures,
        Duration::from_micros(10)..Duration::from_millis(20),
      )
    };
    self.digest.feed(b'e', nanos(took));
    let key = (self.now + took, self.next_id());
    self.due.insert(key, Due::Done(id));
  }

  /// A closure's thread on `host_id` is free again, and the first in that host's line takes it.
  pub(crate) fn release_thread(&mut self, host_id: u64) {
    let now = self.now;
    let next = if let Some(h) = self.hosts.get_mut(&host_id) {
      h.busy = h.busy.saturating_sub(1);
      if let Some((next_id, since)) = h.line.pop_front() {
        h.busy += 1;
        Some((next_id, since))
      } else {
        None
      }
    } else {
      None
    };
    if let Some((next_id, since)) = next {
      self.longest_wait = self.longest_wait.max(now.saturating_sub(since));
      self.schedule_begin(next_id);
    }
  }

  /// Re-schedules blocking closure events that arrived while `host_id` was held, in order.
  pub(crate) fn resume_held_closures(&mut self, host_id: u64) {
    let pending = self
      .hosts
      .get_mut(&host_id)
      .map(|h| std::mem::take(&mut h.held_closures))
      .unwrap_or_default();
    let now = self.now;
    for ev in pending {
      let key = (now, self.next_id());
      match ev {
        HeldClosure::Begin(id) => {
          self.due.insert(key, Due::Begin(id));
        }
        HeldClosure::Done(id) => {
          self.due.insert(key, Due::Done(id));
        }
      }
    }
  }

  pub(crate) fn unix_time(&self) -> Duration {
    self
      .calendar_at
      .saturating_add(self.now.saturating_sub(self.calendar_mark))
  }
}

/// What a run shares with its sockets, timers and handles, which can be dropped at any time and
/// in any place. No waker is called, and nothing of the program is dropped, while one of the
/// two mutexes is held.
pub(crate) struct Shared {
  pub(crate) woken: Mutex<Woken>,
  pub(crate) state: Mutex<State>,
  pub(crate) thread: ThreadId,
}

impl Shared {
  pub(crate) fn new(options: &Options, record: bool) -> Arc<Self> {
    let mut living = BTreeSet::new();
    living.insert(MAIN);
    Arc::new(Self {
      woken: Mutex::new(Woken {
        living,
        ids: BTreeSet::new(),
        foreign: false,
        over: false,
      }),
      state: Mutex::new(State::new(options, record)),
      thread: thread::current().id(),
    })
  }

  pub(crate) fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
    f(&mut lock(&self.state))
  }

  pub(crate) fn register_task(&self, id: u64) {
    let mut woken = lock(&self.woken);
    if !woken.over {
      woken.living.insert(id);
    }
  }

  pub(crate) fn retire_task(&self, id: u64) {
    let mut woken = lock(&self.woken);
    woken.living.remove(&id);
    woken.ids.remove(&id);
  }

  pub(crate) fn wake(&self, id: u64) {
    let mut woken = lock(&self.woken);
    if !woken.over && woken.living.contains(&id) {
      woken.ids.insert(id);
    }
  }

  pub(crate) fn waker(self: &Arc<Self>, id: u64) -> Waker {
    Waker::from(Arc::new(TaskWaker {
      id,
      shared: Arc::downgrade(self),
    }))
  }

  /// The seed picks one of the tasks that have been woken (skipping tasks of held hosts).
  pub(crate) fn pick(&self) -> Option<u64> {
    let woken_ids: Vec<u64> = {
      let woken = lock(&self.woken);
      if woken.ids.is_empty() {
        return None;
      }
      woken.ids.iter().copied().collect()
    };
    let id = self.with(|st| {
      let ids: Vec<u64> = woken_ids
        .into_iter()
        .filter(|id| {
          let hid = st.task_hosts.get(id).copied().unwrap_or(SCENARIO_HOST);
          hid == SCENARIO_HOST || st.hosts.get(&hid).is_some_and(|h| h.alive && !h.held)
        })
        .collect();
      if ids.is_empty() {
        return None;
      }
      let id = if st.weighted {
        let weight = |st: &State, id: u64| u64::from(st.weights.get(&id).copied().unwrap_or(1));
        let total: u64 = ids.iter().map(|&id| weight(st, id)).sum();
        let mut left = st.order.below(total);
        let mut chosen = ids[ids.len() - 1];
        for &id in &ids {
          let w = weight(st, id);
          if left < w {
            chosen = id;
            break;
          }
          left -= w;
        }
        chosen
      } else {
        ids[st.order.below(ids.len() as u64) as usize]
      };
      st.digest.feed(b'p', id);
      Some(id)
    })?;
    lock(&self.woken).ids.remove(&id);
    Some(id)
  }

  /// The run is over: nothing is woken any more, and what is due is dropped.
  pub(crate) fn close(&self) {
    lock(&self.woken).over = true;
    let due = {
      let mut st = lock(&self.state);
      st.over = true;
      st.cancels.clear();
      std::mem::take(&mut st.due)
    };
    drop(due);
  }
}

struct TaskWaker {
  id: u64,
  shared: Weak<Shared>,
}

impl Wake for TaskWaker {
  fn wake(self: Arc<Self>) {
    self.wake_by_ref();
  }

  fn wake_by_ref(self: &Arc<Self>) {
    let Some(shared) = self.shared.upgrade() else {
      return;
    };
    let mut woken = lock(&shared.woken);
    if woken.over {
      return;
    }
    if thread::current().id() != shared.thread {
      woken.foreign = true;
      return;
    }
    if woken.living.contains(&self.id) {
      woken.ids.insert(self.id);
    }
  }
}

pub(crate) type LocalFuture = Pin<Box<dyn Future<Output = ()>>>;
pub(crate) type Publish = Box<dyn FnOnce()>;
/// A closure of `spawn_blocking`: it runs, and hands back what tells its end, with the message
/// of its panic if it had one.
pub(crate) type Body = Box<dyn FnOnce() -> (Publish, Option<String>)>;

pub(crate) struct Task {
  pub(crate) host_id: u64,
  pub(crate) is_host_root: bool,
  pub(crate) future: Option<LocalFuture>,
  pub(crate) fail: Option<Box<dyn FnOnce(SimJoinError)>>,
  pub(crate) waker: Waker,
  pub(crate) kind: &'static str,
}

pub(crate) type Invariant = (String, Box<dyn Fn() -> bool>);

/// What lives in the thread of a run and nowhere else: the futures, which need not be `Send`.
pub(crate) struct Run {
  pub(crate) shared: Arc<Shared>,
  pub(crate) tasks: RefCell<BTreeMap<u64, Task>>,
  pub(crate) closures: RefCell<BTreeMap<u64, (u64, u64, Body)>>,
  pub(crate) finishing: RefCell<BTreeMap<u64, (u64, u64, Publish)>>,
  pub(crate) host_programs: RefCell<BTreeMap<u64, ProgramFactory>>,
  pub(crate) invariants: RefCell<Vec<Invariant>>,
  pub(crate) current_host: Cell<u64>,
  pub(crate) in_closure: Cell<bool>,
  pub(crate) closure_did_lookup: Cell<bool>,
  pub(crate) noted: Cell<bool>,
  pub(crate) caught_panics: bool,
  pub(crate) local_tasks: bool,
}

impl Run {
  pub(crate) fn new(shared: Arc<Shared>, options: &Options) -> Self {
    Self {
      shared,
      tasks: RefCell::new(BTreeMap::new()),
      closures: RefCell::new(BTreeMap::new()),
      finishing: RefCell::new(BTreeMap::new()),
      host_programs: RefCell::new(BTreeMap::new()),
      invariants: RefCell::new(Vec::new()),
      current_host: Cell::new(SCENARIO_HOST),
      in_closure: Cell::new(false),
      closure_did_lookup: Cell::new(false),
      noted: Cell::new(false),
      caught_panics: options.caught_panics,
      local_tasks: options.local_tasks,
    }
  }
}

thread_local! {
  static CURRENT: RefCell<Option<Rc<Run>>> = const { RefCell::new(None) };
}

pub(crate) fn try_current() -> Option<Rc<Run>> {
  CURRENT.try_with(|c| c.borrow().clone()).ok().flatten()
}

pub(crate) fn current() -> Rc<Run> {
  match try_current() {
    Some(run) => run,
    None => panic!("{OUTSIDE}"),
  }
}

pub(crate) fn enter(run: Rc<Run>) {
  CURRENT.with(|c| *c.borrow_mut() = Some(run));
}

pub(crate) fn leave() {
  let old = CURRENT.try_with(|c| c.borrow_mut().take()).ok().flatten();
  drop(old);
}

/// The scenario's handle to its run.
#[derive(Clone)]
pub struct World {
  pub(crate) shared: Arc<Shared>,
}

impl fmt::Debug for World {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("World").finish_non_exhaustive()
  }
}

impl World {
  /// Dice of the scenario's own, from a source of chance that nothing else draws from.
  pub fn dice(&self) -> Dice {
    let seed = self.shared.with(|st| {
      let seed = st.scenario.next_u64();
      st.digest.feed(b'D', seed);
      seed
    });
    Dice::from_seed(seed)
  }

  /// Sets the calendar to `to`, the time since 1970, forward or back, as a time server does.
  /// The other clock does not notice.
  pub fn move_calendar(&self, to: Duration) {
    self.shared.with(|st| {
      st.calendar_at = to;
      st.calendar_mark = st.now;
      st.digest.feed(b'C', nanos(to));
    });
  }

  /// With `true`, `fill_random` fails from now on.
  pub fn no_chance(&self, refused: bool) {
    self.shared.with(|st| st.no_chance = refused);
  }

  /// Sets the default fault/timing [`Plan`] for every simulated link.
  pub fn set_plan(&self, plan: Plan) {
    let wakers = self.shared.with(|st| {
      let mut wakers = Vec::new();
      st.net.default_plan = plan;
      st.net.links.clear();
      look_again(st, &mut wakers);
      wakers
    });
    wake_all(wakers);
  }

  /// Sets the directional [`Plan`] for packets travelling from `from` to `to`.
  pub fn set_plan_between_addrs(&self, from: std::net::IpAddr, to: std::net::IpAddr, plan: Plan) {
    let wakers = self.shared.with(|st| {
      let mut wakers = Vec::new();
      st.net.links.insert((from, to), plan);
      look_again(st, &mut wakers);
      wakers
    });
    wake_all(wakers);
  }

  /// Restores healthy links everywhere, resumes all held hosts, and allows `fill_random` again.
  pub fn heal(&self) {
    let wakers = self.shared.with(|st| {
      let mut wakers = Vec::new();
      st.no_chance = false;
      st.net.default_plan = Plan::new();
      st.net.links.clear();
      let held_ids: Vec<u64> = st
        .hosts
        .iter()
        .filter_map(|(&id, h)| h.held.then_some(id))
        .collect();
      for h in st.hosts.values_mut() {
        h.held = false;
      }
      for hid in held_ids {
        st.resume_held_closures(hid);
      }
      look_again(st, &mut wakers);
      wakers
    });
    wake_all(wakers);
  }

  /// Creates and starts a simulated machine running `program`. The closure may be called again
  /// after [`Host::kill`] or [`Host::cut_power`] via [`Host::start`].
  pub fn host<F, P>(&self, name: &str, program: P) -> Host
  where
    P: Fn() -> F + 'static,
    F: Future<Output = ()> + 'static,
  {
    let run = current();
    let id = self.shared.with(|st| {
      let id = st.next_id();
      let (v4, v6) = alloc_host_ips(st);
      let threads = st.draw_blocking_threads();
      st.hosts.insert(
        id,
        HostState {
          id,
          name: name.to_owned(),
          v4,
          v6,
          internal_v4: v4,
          internal_v6: v6,
          alive: false,
          dead_silently: false,
          held: false,
          started_gen: 0,
          ended_gen: 0,
          pending_starts: 1,
          root_task: None,
          ended_waiters: BTreeMap::new(),
          threads,
          busy: 0,
          line: VecDeque::new(),
          held_closures: VecDeque::new(),
        },
      );
      st.ip_to_host.insert(IpAddr::V4(v4), id);
      st.ip_to_host.insert(IpAddr::V6(v6), id);
      st.host_actions.push((id, HostAction::Start));
      st.digest.feed(b'M', id);
      st.digest.bytes(name.as_bytes());
      id
    });
    run
      .host_programs
      .borrow_mut()
      .insert(id, build_host_future(program));
    Host {
      id,
      shared: self.shared.clone(),
    }
  }

  /// Sets the directional link [`Plan`] from host `from` to host `to` (both IPv4 and IPv6).
  pub fn set_plan_between(&self, from: &Host, to: &Host, plan: Plan) {
    let wakers = self.shared.with(|st| {
      let mut wakers = Vec::new();
      let Some((fv4, fv6)) = st
        .hosts
        .get(&from.id)
        .map(|h| (IpAddr::V4(h.v4), IpAddr::V6(h.v6)))
      else {
        return wakers;
      };
      let Some((tv4, tv6)) = st
        .hosts
        .get(&to.id)
        .map(|h| (IpAddr::V4(h.v4), IpAddr::V6(h.v6)))
      else {
        return wakers;
      };
      st.net.links.insert((fv4, tv4), plan.clone());
      st.net.links.insert((fv6, tv6), plan);
      look_again(st, &mut wakers);
      wakers
    });
    wake_all(wakers);
  }

  /// Registers DNS addresses for `host_name` in the simulator's resolver. Passing an empty
  /// iterator removes the entry.
  pub fn name(&self, host_name: &str, addrs: impl IntoIterator<Item = IpAddr>) {
    let list: Vec<IpAddr> = addrs.into_iter().collect();
    self.shared.with(|st| {
      st.digest.feed(b'n', list.len() as u64);
      st.digest.bytes(host_name.as_bytes());
      if list.is_empty() {
        st.dns.remove(host_name);
      } else {
        st.dns.insert(host_name.to_owned(), list);
      }
    });
  }

  /// Registers an invariant checked after every simulation step. If `check` returns `false`,
  /// the run fails immediately naming `rule`.
  pub fn always(&self, rule: &str, check: impl Fn() -> bool + 'static) {
    let run = current();
    run
      .invariants
      .borrow_mut()
      .push((rule.to_owned(), Box::new(check)));
  }

  /// Returns all tasks and sockets still alive across non-scenario hosts, sorted deterministically.
  /// At the end of a clean scenario this list is empty.
  pub fn living(&self) -> Vec<Living> {
    let run = current();
    let mut out = Vec::new();
    let tasks = run.tasks.borrow();
    self.shared.with(|st| {
      for (&tid, task) in tasks.iter() {
        if task.host_id != SCENARIO_HOST {
          out.push(Living {
            host: host_name(st, task.host_id),
            kind: "task",
            detail: format!("task {tid} ({})", task.kind),
          });
        }
      }
      for ln in st.net.tcp_listeners.values() {
        if ln.host_id != SCENARIO_HOST {
          out.push(Living {
            host: host_name(st, ln.host_id),
            kind: "tcp_listener",
            detail: ln.addr.to_string(),
          });
        }
      }
      for s in st.net.tcp_streams.values() {
        for side in 0..2 {
          let end = &s.ends[side];
          if end.handles > 0 && end.host != SCENARIO_HOST {
            out.push(Living {
              host: host_name(st, end.host),
              kind: "tcp_stream",
              detail: format!("{}->{}", end.address, s.ends[1 - side].address),
            });
          }
        }
      }
      for sock in st.net.udp_sockets.values() {
        if sock.host_id != SCENARIO_HOST {
          out.push(Living {
            host: host_name(st, sock.host_id),
            kind: "udp_socket",
            detail: sock.addr.to_string(),
          });
        }
      }
    });
    out.sort();
    out
  }

  /// The steps so far.
  pub fn steps(&self) -> u64 {
    self.shared.with(|st| st.steps)
  }

  /// How far the clock has gone on since the run began.
  pub fn elapsed(&self) -> Duration {
    self.shared.with(|st| st.now.saturating_sub(BOOT))
  }
}
