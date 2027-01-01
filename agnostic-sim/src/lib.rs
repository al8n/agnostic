#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![deny(warnings, missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(docsrs, allow(unused_attributes))]

mod clock;
mod options;
mod rng;
mod runtime;
mod sim;
mod task;
mod world;

pub use clock::{SimDelay, SimInstant, SimInterval, SimSleep, SimTimeout};
pub use options::Options;
pub use rng::Dice;
pub use runtime::SimRuntime;
pub use sim::{Report, Sim, same, seeds};
pub use task::{
  SimAfterHandle, SimBlockingHandle, SimJoinError, SimJoinHandle, SimLocalJoinHandle, SimSpawner,
};
pub use world::World;
