#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
#![deny(warnings, missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(docsrs, allow(unused_attributes))]

mod clock;
mod host;
mod net;
mod options;
mod rng;
mod runtime;
mod sim;
mod task;
mod tcp;
mod udp;
mod world;

pub use clock::{SimDelay, SimInstant, SimInterval, SimSleep, SimTimeout};
pub use host::{Host, Living};
pub use net::{Ecn, Plan};
pub use options::Options;
pub use rng::Dice;
pub use runtime::SimRuntime;
pub use sim::{Report, Sim, same, seeds};
pub use task::{
  SimAfterHandle, SimBlockingHandle, SimJoinError, SimJoinHandle, SimLocalJoinHandle, SimSpawner,
};
pub use tcp::{
  SimIncoming, SimOwnedReadHalf, SimOwnedWriteHalf, SimReuniteError, SimTcpListener, SimTcpStream,
};
pub use udp::{Message, Received, SimUdpSocket};
pub use world::{Fault, World};

/// Simulated network stack implementing [`agnostic_net::Net`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SimNet;

impl agnostic_net::Net for SimNet {
  type Runtime = SimRuntime;
  type TcpListener = SimTcpListener;
  type TcpStream = SimTcpStream;
  type UdpSocket = SimUdpSocket;
}
