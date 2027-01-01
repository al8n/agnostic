# `agnostic-sim`

A deterministic, single-threaded simulated runtime implementing `agnostic-lite`'s `RuntimeLite`.

One seed decides task scheduling order, monotonic and calendar clocks, randomness (`fill_random`),
`spawn_blocking` scheduling and concurrency limits, and dropped-handle semantics (drawing between
tokio-style detachment and smol-style cancellation).

## Usage

```rust
use core::time::Duration;
use agnostic_lite::RuntimeLite;
use agnostic_sim::{Options, Sim, SimRuntime, same, seeds};

let (answer, report) = Sim::new(Options::new(42)).run(|world| async move {
  let mut dice = world.dice();
  let delay = dice.between(Duration::from_millis(1)..Duration::from_millis(50));
  SimRuntime::sleep(delay).await;
  42
});
assert_eq!(answer, 42);
assert!(report.steps() > 0);

same(Options::new(42), |_world| async move {
  SimRuntime::sleep(Duration::from_millis(10)).await;
});

seeds(16, |seed| {
  let (_, report) = Sim::new(Options::new(seed)).run(|_world| async move {
    SimRuntime::yield_now().await;
  });
  assert!(report.steps() > 0);
});
```
