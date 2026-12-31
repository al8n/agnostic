use core::time::Duration;

/// 2027-03-01, 00:00 UTC, in seconds since 1970.
const CALENDAR: Duration = Duration::from_secs(1_803_859_200);

/// How a run is set up. Everything that is not given here, the seed draws.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
  pub(crate) seed: u64,
  pub(crate) max_steps: u64,
  pub(crate) max_time: Duration,
  pub(crate) calendar: Duration,
  pub(crate) blocking_threads: Option<usize>,
  pub(crate) caught_panics: bool,
  pub(crate) local_tasks: bool,
}

impl Options {
  /// A run of `seed`: at most 10 million steps and a day by its own clock, the calendar at
  /// 2027-03-01, a panic of a task fails the run, and `spawn_local` works.
  pub fn new(seed: u64) -> Self {
    Self {
      seed,
      max_steps: 10_000_000,
      max_time: Duration::from_secs(86_400),
      calendar: CALENDAR,
      blocking_threads: None,
      caught_panics: false,
      local_tasks: true,
    }
  }

  /// The seed.
  pub fn seed(&self) -> u64 {
    self.seed
  }

  /// The run fails after `steps` steps.
  pub fn with_max_steps(mut self, steps: u64) -> Self {
    self.max_steps = steps.max(1);
    self
  }

  /// The run fails once its clock has gone on by more than `time`.
  pub fn with_max_time(mut self, time: Duration) -> Self {
    self.max_time = time;
    self
  }

  /// The calendar at the start of the run, as the time since 1970.
  pub fn with_calendar(mut self, since_1970: Duration) -> Self {
    self.calendar = since_1970;
    self
  }

  /// How many closures of `spawn_blocking` run at once; the others wait in the order in which
  /// they came. Without it, the seed draws 1, 4, 32 or 512. At least one.
  pub fn with_blocking_threads(mut self, threads: usize) -> Self {
    self.blocking_threads = Some(threads.max(1));
    self
  }

  /// With `true` a task that panics ends with a [`SimJoinError`](crate::SimJoinError), and the
  /// run goes on, as with tokio. Without it the run fails.
  pub fn with_caught_panics(mut self, caught: bool) -> Self {
    self.caught_panics = caught;
    self
  }

  /// With `false`, `spawn_local` panics, as it always does on smol: for a program that shall
  /// run there too.
  pub fn with_local_tasks(mut self, local: bool) -> Self {
    self.local_tasks = local;
    self
  }
}
