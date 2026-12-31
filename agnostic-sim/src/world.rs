use std::{
  any::Any,
  cell::{Cell, RefCell},
  collections::{BTreeMap, BTreeSet, VecDeque},
  fmt,
  future::Future,
  pin::Pin,
  rc::Rc,
  sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
  task::{Wake, Waker},
  thread::{self, ThreadId},
  time::Duration,
};

use crate::{
  net::{NetEvent, NetState, Plan},
  options::Options,
  rng::{Dice, Digest, Xoshiro, between, nanos},
  task::SimJoinError,
  tcp::flush_down_segments_locked,
};

/// A run begins with the machine up for a day, or an `Instant` an hour ago would not exist.
pub(crate) const BOOT: Duration = Duration::from_secs(86_400);
/// The number of the scenario's own task.
pub(crate) const MAIN: u64 = 0;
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
  pub(crate) cancels: Vec<u64>,
  pub(crate) threads: usize,
  pub(crate) busy: usize,
  pub(crate) line: VecDeque<(u64, Duration)>,
  pub(crate) longest_line: usize,
  pub(crate) longest_wait: Duration,
  pub(crate) faults: BTreeMap<&'static str, u64>,
  pub(crate) record: Option<Vec<(u64, Duration, &'static str, u64)>>,
  pub(crate) net: NetState,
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
    let threads = options
      .blocking_threads
      .unwrap_or_else(|| [1, 4, 32, 512][closures.below(4) as usize]);
    let mut digest = Digest::new();
    digest.feed(b'S', seed);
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
      threads,
      busy: 0,
      line: VecDeque::new(),
      longest_line: 0,
      longest_wait: Duration::ZERO,
      faults: BTreeMap::new(),
      record: record.then(Vec::new),
      net: NetState::new(seed),
      over: false,
    };
    let weight = state.draw_weight();
    state.weights.insert(MAIN, weight);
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

  pub(crate) fn count(&mut self, fault: &'static str) {
    *self.faults.entry(fault).or_insert(0) += 1;
  }

  fn draw_weight(&mut self) -> u32 {
    if self.weighted {
      [1, 10, 100][self.order.below(3) as usize]
    } else {
      1
    }
  }

  pub(crate) fn new_task(&mut self) -> u64 {
    let id = self.next_id();
    let weight = self.draw_weight();
    self.weights.insert(id, weight);
    self.digest.feed(b's', id);
    self.note(Note::Spawn(id));
    id
  }

  pub(crate) fn queue_closure(&mut self, id: u64) {
    self.digest.feed(b'q', id);
    self.note(Note::Closure(id));
    if self.busy < self.threads {
      self.busy += 1;
      self.schedule_begin(id);
    } else {
      self.line.push_back((id, self.now));
      self.longest_line = self.longest_line.max(self.line.len());
    }
  }

  fn schedule_begin(&mut self, id: u64) {
    let wait = between(&mut self.closures, Duration::ZERO..Duration::from_millis(1));
    self.digest.feed(b'b', nanos(wait));
    let key = (self.now + wait, self.next_id());
    self.due.insert(key, Due::Begin(id));
  }

  pub(crate) fn schedule_done(&mut self, id: u64) {
    let took = if self.closures.below(64) == 0 {
      self.count("a closure took a second");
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

  /// A closure's thread is free again, and the first in the line takes it.
  pub(crate) fn release_thread(&mut self) {
    self.busy = self.busy.saturating_sub(1);
    if let Some((next, since)) = self.line.pop_front() {
      self.busy += 1;
      self.longest_wait = self.longest_wait.max(self.now.saturating_sub(since));
      self.schedule_begin(next);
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
    Arc::new(Self {
      woken: Mutex::new(Woken {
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

  pub(crate) fn wake(&self, id: u64) {
    let mut woken = lock(&self.woken);
    if !woken.over {
      woken.ids.insert(id);
    }
  }

  pub(crate) fn waker(self: &Arc<Self>, id: u64) -> Waker {
    Waker::from(Arc::new(TaskWaker {
      id,
      shared: Arc::downgrade(self),
    }))
  }

  /// The seed picks one of the tasks that have been woken.
  pub(crate) fn pick(&self) -> Option<u64> {
    let ids: Vec<u64> = {
      let woken = lock(&self.woken);
      if woken.ids.is_empty() {
        return None;
      }
      woken.ids.iter().copied().collect()
    };
    let id = self.with(|st| {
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
      id
    });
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
    woken.ids.insert(self.id);
  }
}

pub(crate) type LocalFuture = Pin<Box<dyn Future<Output = ()>>>;
pub(crate) type Publish = Box<dyn FnOnce()>;
/// A closure of `spawn_blocking`: it runs, and hands back what tells its end, with the message
/// of its panic if it had one.
pub(crate) type Body = Box<dyn FnOnce() -> (Publish, Option<String>)>;

pub(crate) struct Task {
  pub(crate) future: Option<LocalFuture>,
  pub(crate) fail: Option<Box<dyn FnOnce(SimJoinError)>>,
  pub(crate) waker: Waker,
  pub(crate) kind: &'static str,
}

/// What lives in the thread of a run and nowhere else: the futures, which need not be `Send`.
pub(crate) struct Run {
  pub(crate) shared: Arc<Shared>,
  pub(crate) tasks: RefCell<BTreeMap<u64, Task>>,
  pub(crate) closures: RefCell<BTreeMap<u64, Body>>,
  pub(crate) finishing: RefCell<BTreeMap<u64, Publish>>,
  pub(crate) in_closure: Cell<bool>,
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
      in_closure: Cell::new(false),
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
    self.shared.with(|st| {
      st.net.default_plan = plan;
      st.net.links.clear();
      flush_down_segments_locked(st, None, None);
    });
  }

  /// Sets the directional [`Plan`] for packets travelling from `from` to `to`.
  pub fn set_plan_between_addrs(&self, from: std::net::IpAddr, to: std::net::IpAddr, plan: Plan) {
    self.shared.with(|st| {
      st.net.links.insert((from, to), plan);
      flush_down_segments_locked(st, Some(from), Some(to));
    });
  }

  /// Restores healthy links everywhere and allows `fill_random` again.
  pub fn heal(&self) {
    self.shared.with(|st| {
      st.no_chance = false;
      st.net.default_plan = Plan::new();
      st.net.links.clear();
      flush_down_segments_locked(st, None, None);
    });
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
