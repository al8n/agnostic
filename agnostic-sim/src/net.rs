use core::{ops::Range, time::Duration};
use std::{
  collections::{BTreeMap, VecDeque},
  net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
  sync::OnceLock,
  task::Waker,
};

use crate::{
  rng::{Dice, Xoshiro, between, nanos},
  world::Fault,
};

/// Dummy OS listener backing the `AsFd` / `AsSocket` trait bounds on simulated sockets.
/// Options set on it have no effect; reading/writing it is unsupported.
pub(crate) fn dummy_listener() -> &'static std::net::TcpListener {
  static DUMMY: OnceLock<std::net::TcpListener> = OnceLock::new();
  DUMMY.get_or_init(|| {
    std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
      .expect("failed to bind process-wide dummy listener for agnostic-sim")
  })
}

/// Explicit Congestion Notification codepoint on a simulated datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Ecn {
  /// Non-ECT (`0b00`).
  NonEct,
  /// ECT(1) (`0b01`).
  Ect1,
  /// ECT(0) (`0b10`).
  Ect0,
  /// Congestion Experienced (`0b11`).
  Ce,
}

/// Fault and timing plan for one direction of a simulated network link.
///
/// [`Plan::new`] produces a good link: 0.1 to 0.3 ms latency and no faults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
  pub(crate) delay: Range<Duration>,
  pub(crate) loss: u16,
  pub(crate) copies: u16,
  pub(crate) flipped_bits: u16,
  pub(crate) ecn_marks: u16,
  pub(crate) mtu: usize,
  pub(crate) rate: u64,
  pub(crate) buffer: usize,
  pub(crate) cuts: bool,
  pub(crate) stalls_ppm: u32,
  pub(crate) stall_duration: Range<Duration>,
  pub(crate) resets_ppm: u32,
  pub(crate) down: bool,
}

impl Default for Plan {
  fn default() -> Self {
    Self::new()
  }
}

impl Plan {
  /// A healthy link: 0.1 to 0.3 ms one-way delay, 64 KiB stream buffer, 65,535 B MTU, and no
  /// faults.
  pub fn new() -> Self {
    Self {
      delay: Duration::from_micros(100)..Duration::from_micros(300),
      loss: 0,
      copies: 0,
      flipped_bits: 0,
      ecn_marks: 0,
      mtu: 65_535,
      rate: 0,
      buffer: 64 * 1024,
      cuts: false,
      stalls_ppm: 0,
      stall_duration: Duration::ZERO..Duration::ZERO,
      resets_ppm: 0,
      down: false,
    }
  }

  /// Draws a random plan from `dice`. Each fault kind is enabled with 50% probability, with
  /// strength drawn on a logarithmic scale so some runs stress one fault heavily and leave others
  /// quiet. Flipped bits are never drawn automatically.
  pub fn draw(dice: &mut Dice) -> Self {
    let mut plan = Self::new();

    if dice.below(2) == 1 {
      let base_us = log_draw(dice, 100, 150_000);
      let jitter_us = log_draw(dice, 10, base_us.max(100));
      plan.delay = Duration::from_micros(base_us)..Duration::from_micros(base_us + jitter_us);
    }
    if dice.below(2) == 1 {
      plan.loss = log_draw(dice, 1, 250) as u16;
    }
    if dice.below(2) == 1 {
      plan.copies = log_draw(dice, 1, 150) as u16;
    }
    if dice.below(2) == 1 {
      plan.ecn_marks = log_draw(dice, 1, 500) as u16;
    }
    if dice.below(2) == 1 {
      plan.mtu = [1200, 1280, 1400, 1500, 4096][dice.below(5) as usize];
    }
    if dice.below(2) == 1 {
      plan.rate = log_draw(dice, 32 * 1024, 50 * 1024 * 1024);
    }
    if dice.below(2) == 1 {
      plan.buffer = log_draw(dice, 1024, 256 * 1024) as usize;
    }
    if dice.below(2) == 1 {
      plan.cuts = true;
    }
    if dice.below(2) == 1 {
      plan.stalls_ppm = log_draw(dice, 500, 80_000) as u32;
      let lo_ms = log_draw(dice, 5, 200);
      let hi_ms = lo_ms + log_draw(dice, 10, 2_000);
      plan.stall_duration = Duration::from_millis(lo_ms)..Duration::from_millis(hi_ms);
    }
    if dice.below(2) == 1 {
      plan.resets_ppm = log_draw(dice, 100, 25_000) as u32;
    }
    plan
  }

  /// One-way latency range for each stream piece or datagram.
  pub fn with_delay(mut self, each: Range<Duration>) -> Self {
    self.delay = each;
    self
  }

  /// Loss rate in per-mille (`0..=1000`): datagrams are dropped; stream pieces suffer
  /// exponential retransmission backoff (`0.2s`, `0.6s`, `1.4s`, …).
  pub fn with_loss(mut self, per_mille: u16) -> Self {
    self.loss = per_mille.min(1000);
    self
  }

  /// Datagram duplication rate in per-mille (`0..=1000`).
  pub fn with_copies(mut self, per_mille: u16) -> Self {
    self.copies = per_mille.min(1000);
    self
  }

  /// Datagram bit-flip rate in per-mille (`0..=1000`). Never drawn by [`Plan::draw`].
  pub fn with_flipped_bits(mut self, per_mille: u16) -> Self {
    self.flipped_bits = per_mille.min(1000);
    self
  }

  /// Rate in per-mille (`0..=1000`) at which ECT-capable datagrams are marked CE.
  pub fn with_ecn_marks(mut self, per_mille: u16) -> Self {
    self.ecn_marks = per_mille.min(1000);
    self
  }

  /// Maximum datagram payload length in octets; longer datagrams are silently dropped.
  pub fn with_mtu(mut self, octets: usize) -> Self {
    self.mtu = octets;
    self
  }

  /// Throughput cap in octets per second (`0` means unlimited).
  pub fn with_rate(mut self, octets_per_second: u64) -> Self {
    self.rate = octets_per_second;
    self
  }

  /// Stream receive-buffer capacity in octets.
  pub fn with_buffer(mut self, octets: usize) -> Self {
    self.buffer = octets.max(1);
    self
  }

  /// When `true`, TCP reads and writes are cut to partial chunks and 1 in 4 calls return
  /// `Poll::Pending` after self-waking.
  pub fn with_cuts(mut self, on: bool) -> Self {
    self.cuts = on;
    self
  }

  /// Temporary link stalls: probability in parts per million (`0..=1_000_000`) and duration range.
  pub fn with_stalls(mut self, per_million: u32, each: Range<Duration>) -> Self {
    self.stalls_ppm = per_million.min(1_000_000);
    self.stall_duration = each;
    self
  }

  /// Spurious mid-stream resets in parts per million (`0..=1_000_000`).
  pub fn with_resets(mut self, per_million: u32) -> Self {
    self.resets_ppm = per_million.min(1_000_000);
    self
  }

  /// Marks this direction of the link as completely down (partitioned).
  pub fn with_down(mut self, down: bool) -> Self {
    self.down = down;
    self
  }
}

fn log_draw(dice: &mut Dice, min: u64, max: u64) -> u64 {
  if max <= min {
    return min;
  }
  let span_bits = 64 - (max - min).leading_zeros();
  let bucket = dice.below(u64::from(span_bits.max(1)));
  let hi = (1u64.checked_shl(bucket as u32).unwrap_or(u64::MAX)).min(max - min);
  let lo = if bucket == 0 {
    0
  } else {
    (1u64 << (bucket - 1)).min(hi)
  };
  min + lo + dice.below(hi - lo + 1)
}

pub(crate) const DEFAULT_BACKLOG: usize = 128;
pub(crate) const DEFAULT_UDP_QUEUE_BYTES: usize = 256 * 1024;
pub(crate) const UDP_DGRAM_OVERHEAD: usize = 576;
const EPHEMERAL_START: u16 = 32_768;
const EPHEMERAL_SPAN: u64 = 32_768;

/// Waiter set for a socket direction: one slot for `poll_*` methods plus an independent list
/// keyed by waiter token for `&self` async futures (`accept`, `recv_from`, `peek`, …).
#[derive(Default)]
pub(crate) struct Waiters {
  slot: Option<Waker>,
  list: BTreeMap<u64, Waker>,
}

impl Waiters {
  pub(crate) fn set_slot(&mut self, waker: Waker) -> Option<Waker> {
    self.slot.replace(waker)
  }

  pub(crate) fn insert(&mut self, token: u64, waker: Waker) -> Option<Waker> {
    self.list.insert(token, waker)
  }

  pub(crate) fn remove(&mut self, token: u64) -> Option<Waker> {
    self.list.remove(&token)
  }

  pub(crate) fn wake_all(&mut self, out: &mut Vec<Waker>) {
    if let Some(w) = self.slot.take() {
      out.push(w);
    }
    out.extend(self.list.values().cloned());
    self.list.clear();
  }
}

/// An inbound TCP connection waiting in a listener's accept queue.
pub(crate) struct PendingAccept {
  pub(crate) stream_id: u64,
  pub(crate) peer_addr: SocketAddr,
}

pub(crate) struct ListenerState {
  pub(crate) host_id: u64,
  pub(crate) addr: SocketAddr,
  pub(crate) ttl: u32,
  pub(crate) only_v6: bool,
  pub(crate) ref_count: usize,
  pub(crate) closed: bool,
  pub(crate) backlog: usize,
  pub(crate) queue: VecDeque<PendingAccept>,
  pub(crate) accept_waiters: Waiters,
}

/// Stays in the table until both ends have no handles, are no longer `Open`, and neither line has
/// anything under way.
pub(crate) struct StreamState {
  pub(crate) ends: [End; 2],
  /// `lines[i]` carries what `ends[i]` writes toward `ends[1 - i]`.
  pub(crate) lines: [Line; 2],
}

pub(crate) struct End {
  pub(crate) host: u64,
  pub(crate) address: SocketAddr,
  pub(crate) peer_address: SocketAddr,
  pub(crate) handles: usize,
  pub(crate) writing: bool,
  pub(crate) reading: bool,
  pub(crate) is: Is,
  pub(crate) rebound: bool,
  pub(crate) ttl: u32,
  pub(crate) nodelay: bool,
  pub(crate) linger: Option<Duration>,
  pub(crate) only_v6: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Is {
  Open,
  /// It has heard a reset.
  Reset {
    told: bool,
  },
  /// Its system has given up.
  TimedOut,
  /// Let go, with a farewell.
  Gone,
  /// Its machine lost its power, or knows nothing of the stream any more.
  Forgotten,
}

pub(crate) struct Line {
  /// Written, in order, not yet arrived.
  pub(crate) under_way: VecDeque<Piece>,
  /// Arrived, not yet read.
  pub(crate) arrived: VecDeque<u8>,
  /// The end (`FIN`) has arrived.
  pub(crate) ended: bool,
  pub(crate) busy_until: Duration,
  pub(crate) last_arrival: Duration,
  pub(crate) stuck_since: Option<Duration>,
  pub(crate) give_up_after: Duration,
  pub(crate) arrive_key: Option<(Duration, u64)>,
  pub(crate) give_up_key: Option<(Duration, u64)>,
  pub(crate) read_waiters: Waiters,
  pub(crate) write_waker: Option<Waker>,
}

pub(crate) struct Piece {
  pub(crate) what: What,
  /// `None`: waits for the line to recover.
  pub(crate) due: Option<Duration>,
}

#[derive(Debug, Clone)]
pub(crate) enum What {
  Octets(Vec<u8>),
  End,
  Reset,
}

#[derive(Debug, Clone)]
pub(crate) struct ConnectOutcome {
  pub(crate) result: Option<Result<u64, std::io::ErrorKind>>,
  pub(crate) waker: Option<Waker>,
}

#[derive(Debug, Clone)]
pub(crate) struct InboundDatagram {
  pub(crate) data: Vec<u8>,
  pub(crate) from: SocketAddr,
  pub(crate) to: SocketAddr,
  pub(crate) ecn: Option<Ecn>,
}

pub(crate) struct UdpState {
  #[allow(dead_code)]
  pub(crate) id: u64,
  pub(crate) host_id: u64,
  pub(crate) addr: SocketAddr,
  pub(crate) connected: Option<SocketAddr>,
  #[allow(dead_code)]
  pub(crate) group_id: Option<u64>,
  pub(crate) ref_count: usize,
  pub(crate) closed: bool,
  pub(crate) recv_buf: VecDeque<InboundDatagram>,
  pub(crate) recv_bytes: usize,
  pub(crate) recv_cap: usize,
  pub(crate) send_cap: usize,
  pub(crate) pending_err: Option<std::io::ErrorKind>,
  pub(crate) recv_waiters: Waiters,
  pub(crate) send_waiters: Waiters,
  pub(crate) ttl: u32,
  pub(crate) broadcast: bool,
  pub(crate) only_v6: bool,
}

/// Network events delivered by the simulator's central event queue.
pub(crate) enum NetEvent {
  /// A TCP `connect()` attempt completes (or retries when backlog was full).
  TcpConnect {
    attempt_id: u64,
    client_host_id: u64,
    client_addr: SocketAddr,
    target: SocketAddr,
    retries_left: u8,
  },
  /// The first piece on `stream`'s `line` arrives at its peer.
  TcpArrive { stream: u64, line: usize },
  /// A TCP write-timeout fires while `stream`'s `line` has remained cut for too long.
  TcpGiveUp {
    stream: u64,
    line: usize,
    since: Duration,
  },
  /// Reset returned to a host that wrote on an old TCP stream after `rebind`.
  TcpRebindReset { stream: u64, end: usize },
  /// A UDP datagram arrives at `to`.
  UdpDeliver {
    src_host: u64,
    src_id: u64,
    from: SocketAddr,
    to: SocketAddr,
    data: Vec<u8>,
    ecn: Option<Ecn>,
  },
  /// Delayed ICMP Port Unreachable error back to a connected UDP sender.
  UdpRefused { src_id: u64 },
}

pub(crate) struct NetState {
  pub(crate) default_plan: Plan,
  pub(crate) links: BTreeMap<(IpAddr, IpAddr), Plan>,
  pub(crate) tcp_listeners: BTreeMap<u64, ListenerState>,
  pub(crate) tcp_bind_index: BTreeMap<(u64, SocketAddr), u64>,
  pub(crate) tcp_streams: BTreeMap<u64, StreamState>,
  pub(crate) tcp_connects: BTreeMap<u64, ConnectOutcome>,
  pub(crate) udp_sockets: BTreeMap<u64, UdpState>,
  /// Per-host bind index: supports SO_REUSEPORT groups (`Vec<u64>` of socket IDs sharing `addr`).
  pub(crate) udp_bind_index: BTreeMap<(u64, SocketAddr), Vec<u64>>,
  /// Directional `(src_host, dst_host)` serialization queue tail for rate-limited UDP datagrams.
  pub(crate) udp_busy_until: BTreeMap<(u64, u64), Duration>,
  /// Tracks `(host_id, local_addr)` ephemeral allocations so ports are not reused while live.
  pub(crate) tcp_in_use: BTreeMap<(u64, SocketAddr), usize>,
  /// Seed-drawn system behaviour: whether unread bytes are lost on RST.
  pub(crate) rst_discards_unread: bool,
  /// Seed-drawn system behaviour: whether a connected UDP socket hears Port Unreachable.
  pub(crate) udp_hears_refused: bool,
  pub(crate) link_rng: Xoshiro,
}

impl NetState {
  pub(crate) fn new(seed: u64) -> Self {
    let mut link_rng = Xoshiro::stream(seed, 6);
    let rst_discards_unread = link_rng.below(2) == 1;
    let udp_hears_refused = link_rng.below(2) == 1;
    Self {
      default_plan: Plan::new(),
      links: BTreeMap::new(),
      tcp_listeners: BTreeMap::new(),
      tcp_bind_index: BTreeMap::new(),
      tcp_streams: BTreeMap::new(),
      tcp_connects: BTreeMap::new(),
      udp_sockets: BTreeMap::new(),
      udp_bind_index: BTreeMap::new(),
      udp_busy_until: BTreeMap::new(),
      tcp_in_use: BTreeMap::new(),
      rst_discards_unread,
      udp_hears_refused,
      link_rng,
    }
  }

  /// Resolves the active [`Plan`] for traffic between `src_host` (`from`) and `dst_host` (`to`).
  /// Self-traffic on a named host uses a healthy [`Plan::new()`] unless an explicit per-link plan
  /// was installed for `(from, to)`.
  pub(crate) fn plan_for_hosts(
    &self,
    src_host: u64,
    from: IpAddr,
    dst_host: u64,
    to: IpAddr,
  ) -> Plan {
    if let Some(plan) = self.links.get(&(from, to)) {
      return plan.clone();
    }
    if src_host == dst_host && src_host != crate::world::SCENARIO_HOST {
      return Plan::new();
    }
    self.default_plan.clone()
  }

  pub(crate) fn tcp_addr_conflicts(&self, host_id: u64, addr: SocketAddr) -> bool {
    if self.tcp_bind_index.contains_key(&(host_id, addr)) {
      return true;
    }
    let port = addr.port();
    let v4_wild = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
    let v6_wild = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port);
    if addr.ip().is_unspecified() {
      if addr.is_ipv4() {
        let same_family = self
          .tcp_bind_index
          .keys()
          .any(|&(h, k)| h == host_id && k.port() == port && k.is_ipv4());
        let dual_v6 = self
          .tcp_bind_index
          .get(&(host_id, v6_wild))
          .and_then(|id| self.tcp_listeners.get(id))
          .is_some_and(|ln| !ln.only_v6);
        same_family || dual_v6
      } else {
        self
          .tcp_bind_index
          .keys()
          .any(|&(h, k)| h == host_id && k.port() == port)
      }
    } else if addr.is_ipv4() {
      self.tcp_bind_index.contains_key(&(host_id, v4_wild))
        || self
          .tcp_bind_index
          .get(&(host_id, v6_wild))
          .and_then(|id| self.tcp_listeners.get(id))
          .is_some_and(|ln| !ln.only_v6)
    } else {
      self.tcp_bind_index.contains_key(&(host_id, v6_wild))
    }
  }

  pub(crate) fn udp_addr_conflicts(&self, host_id: u64, addr: SocketAddr) -> bool {
    if self.udp_bind_index.contains_key(&(host_id, addr)) {
      return true;
    }
    let port = addr.port();
    let v4_wild = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
    let v6_wild = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port);
    if addr.ip().is_unspecified() {
      if addr.is_ipv4() {
        let same_family = self
          .udp_bind_index
          .keys()
          .any(|&(h, k)| h == host_id && k.port() == port && k.is_ipv4());
        let dual_v6 = self
          .udp_bind_index
          .get(&(host_id, v6_wild))
          .is_some_and(|list| {
            list
              .iter()
              .any(|id| self.udp_sockets.get(id).is_some_and(|s| !s.only_v6))
          });
        same_family || dual_v6
      } else {
        self
          .udp_bind_index
          .keys()
          .any(|&(h, k)| h == host_id && k.port() == port)
      }
    } else if addr.is_ipv4() {
      self.udp_bind_index.contains_key(&(host_id, v4_wild))
        || self
          .udp_bind_index
          .get(&(host_id, v6_wild))
          .is_some_and(|list| {
            list
              .iter()
              .any(|id| self.udp_sockets.get(id).is_some_and(|s| !s.only_v6))
          })
    } else {
      self.udp_bind_index.contains_key(&(host_id, v6_wild))
    }
  }

  pub(crate) fn alloc_tcp_ephemeral(&mut self, host_id: u64, ip: IpAddr) -> Option<SocketAddr> {
    let start = self.link_rng.below(EPHEMERAL_SPAN) as u16;
    for offset in 0..EPHEMERAL_SPAN as u16 {
      let port = EPHEMERAL_START.wrapping_add(start.wrapping_add(offset) % (EPHEMERAL_SPAN as u16));
      let addr = SocketAddr::new(ip, port);
      if !self.tcp_in_use.contains_key(&(host_id, addr)) && !self.tcp_addr_conflicts(host_id, addr)
      {
        self.tcp_in_use.insert((host_id, addr), 1);
        return Some(addr);
      }
    }
    None
  }

  pub(crate) fn release_tcp_addr(&mut self, host_id: u64, addr: SocketAddr) {
    if let Some(c) = self.tcp_in_use.get_mut(&(host_id, addr)) {
      *c = c.saturating_sub(1);
      if *c == 0 {
        self.tcp_in_use.remove(&(host_id, addr));
      }
    }
  }

  pub(crate) fn alloc_udp_port(&mut self, host_id: u64, ip: IpAddr) -> Option<u16> {
    let start = self.link_rng.below(EPHEMERAL_SPAN) as u16;
    for offset in 0..EPHEMERAL_SPAN as u16 {
      let port = EPHEMERAL_START.wrapping_add(start.wrapping_add(offset) % (EPHEMERAL_SPAN as u16));
      let addr = SocketAddr::new(ip, port);
      if !self.udp_addr_conflicts(host_id, addr) {
        return Some(port);
      }
    }
    None
  }

  /// Within `dst_host`: exact address, then wildcard of the same family, then `[::]` without
  /// `only_v6`.
  pub(crate) fn find_tcp_listener(&self, dst_host: u64, target: SocketAddr) -> Option<u64> {
    if let Some(&id) = self.tcp_bind_index.get(&(dst_host, target)) {
      return Some(id);
    }
    let wildcard = match target.ip() {
      IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), target.port()),
      IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), target.port()),
    };
    if let Some(&id) = self.tcp_bind_index.get(&(dst_host, wildcard)) {
      return Some(id);
    }
    if target.is_ipv4() {
      let v6_wild = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), target.port());
      if let Some(&id) = self.tcp_bind_index.get(&(dst_host, v6_wild))
        && self.tcp_listeners.get(&id).is_some_and(|ln| !ln.only_v6)
      {
        return Some(id);
      }
    }
    None
  }

  /// Within `dst_host`: exact address, then wildcard of the same family, then `[::]` without
  /// `only_v6`. Connected sockets accept only datagrams from their connected peer.
  pub(crate) fn find_udp_target(
    &self,
    dst_host: u64,
    from: SocketAddr,
    target: SocketAddr,
  ) -> Option<u64> {
    let pick_from = |list: &[u64], require_dual_stack: bool| -> Option<u64> {
      let eligible: Vec<u64> = list
        .iter()
        .copied()
        .filter(|id| {
          self.udp_sockets.get(id).is_some_and(|s| {
            (!require_dual_stack || !s.only_v6)
              && (s.connected.is_none() || s.connected == Some(from))
          })
        })
        .collect();
      if eligible.is_empty() {
        return None;
      }
      if eligible.len() == 1 {
        return Some(eligible[0]);
      }
      let h = udp_sender_hash(from);
      Some(eligible[(h % (eligible.len() as u64)) as usize])
    };

    if let Some(list) = self.udp_bind_index.get(&(dst_host, target))
      && let Some(id) = pick_from(list, false)
    {
      return Some(id);
    }
    let wildcard = match target.ip() {
      IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), target.port()),
      IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), target.port()),
    };
    if let Some(list) = self.udp_bind_index.get(&(dst_host, wildcard))
      && let Some(id) = pick_from(list, false)
    {
      return Some(id);
    }
    if target.is_ipv4() {
      let v6_wild = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), target.port());
      if let Some(list) = self.udp_bind_index.get(&(dst_host, v6_wild))
        && let Some(id) = pick_from(list, true)
      {
        return Some(id);
      }
    }
    None
  }

  /// Draws a one-way travel duration from `plan`.
  pub(crate) fn draw_delay(&mut self, plan: &Plan) -> Duration {
    between(&mut self.link_rng, plan.delay.clone())
  }

  /// Draws a TCP write-timeout duration when a link stays down (`10s..15min`).
  pub(crate) fn draw_down_timeout(&mut self) -> Duration {
    between(
      &mut self.link_rng,
      Duration::from_secs(10)..Duration::from_secs(15 * 60),
    )
  }

  /// Computes transmission time for `len` bytes under `plan.rate`, plus optional stall & loss
  /// retransmission backoff for TCP.
  pub(crate) fn draw_tcp_flight(
    &mut self,
    plan: &Plan,
    now: Duration,
    len: usize,
    busy_until: &mut Duration,
    faults: &mut BTreeMap<Fault, u64>,
  ) -> Duration {
    let mut base = (*busy_until).max(now);
    if plan.rate > 0 && len > 0 {
      let tx_ns = (u128::from(len as u64) * 1_000_000_000) / u128::from(plan.rate);
      base = base.saturating_add(Duration::from_nanos(
        u64::try_from(tx_ns).unwrap_or(u64::MAX),
      ));
    }
    if plan.stalls_ppm > 0 && self.link_rng.below(1_000_000) < u64::from(plan.stalls_ppm) {
      let stall = between(&mut self.link_rng, plan.stall_duration.clone());
      base = base.saturating_add(stall);
      *faults.entry(Fault::LinkStalled).or_insert(0) += 1;
    }
    *busy_until = base;

    let mut arrival = base.saturating_add(self.draw_delay(plan));
    if plan.loss > 0 {
      let mut backoff_ms: u64 = 200;
      let mut drops = 0u32;
      while drops < 6 && self.link_rng.below(1000) < u64::from(plan.loss) {
        arrival = arrival.saturating_add(Duration::from_millis(backoff_ms));
        backoff_ms = backoff_ms.saturating_mul(2).saturating_add(200);
        drops += 1;
        *faults.entry(Fault::TcpSegmentRetransmitted).or_insert(0) += 1;
      }
    }
    arrival
  }

  /// Resolves a connect destination IP: `0.0.0.0` maps to `127.0.0.1`, `::` maps to `::1`.
  pub(crate) fn canonical_target(addr: SocketAddr) -> SocketAddr {
    match addr.ip() {
      IpAddr::V4(v4) if v4.is_unspecified() => {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), addr.port())
      }
      IpAddr::V6(v6) if v6.is_unspecified() => {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), addr.port())
      }
      _ => addr,
    }
  }

  /// Default local IP chosen when connecting to `target`.
  pub(crate) fn default_local_ip(target: SocketAddr) -> IpAddr {
    match target.ip() {
      IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
      IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
    }
  }

  /// Feeds a compact fingerprint of `addr` into `digest`.
  pub(crate) fn digest_addr(digest: &mut crate::rng::Digest, tag: u8, addr: SocketAddr) {
    digest.feed(tag, u64::from(addr.port()));
    match addr.ip() {
      IpAddr::V4(v4) => digest.bytes(&v4.octets()),
      IpAddr::V6(v6) => digest.bytes(&v6.octets()),
    }
  }

  /// Draws connect-timeout duration (`20s..130s`) when the link is down.
  pub(crate) fn draw_connect_timeout(&mut self) -> Duration {
    between(
      &mut self.link_rng,
      Duration::from_secs(20)..Duration::from_secs(130),
    )
  }

  /// Draws recovery delay (`0.2s..60s`) when a down link comes back up.
  pub(crate) fn draw_recovery_delay(&mut self) -> Duration {
    between(
      &mut self.link_rng,
      Duration::from_millis(200)..Duration::from_secs(60),
    )
  }

  pub(crate) fn digest_time(digest: &mut crate::rng::Digest, tag: u8, d: Duration) {
    digest.feed(tag, nanos(d));
  }
}

/// Deterministic FNV-1a hash of a UDP sender address, identical across 32-bit and 64-bit targets.
pub(crate) fn udp_sender_hash(from: SocketAddr) -> u64 {
  let mut h: u64 = 0xcbf2_9ce4_8422_2325;
  match from.ip() {
    IpAddr::V4(v4) => {
      for b in v4.octets() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01B3);
      }
    }
    IpAddr::V6(v6) => {
      for b in v6.octets() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01B3);
      }
    }
  }
  for b in from.port().to_le_bytes() {
    h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01B3);
  }
  h
}

#[cfg(test)]
mod tests {
  use super::udp_sender_hash;
  use std::net::SocketAddr;

  #[test]
  fn udp_sender_hash_and_member_table_are_width_independent() {
    let table: &[(&str, u64, usize, usize)] = &[
      ("10.0.0.1:4000", 0x6afb_b2f7_6e59_4311, 0, 0),
      ("10.0.0.2:4000", 0x8937_8df7_80ad_0cf0, 2, 3),
      ("127.0.0.1:4000", 0x8991_7785_6fc5_81c8, 1, 1),
      ("127.0.0.1:4001", 0x898e_1785_6fc2_a8d1, 1, 2),
      ("[fd00::1]:4000", 0xee8f_0abb_fad2_d0fa, 2, 1),
      ("[::1]:4000", 0x6d1f_3db1_c100_affb, 1, 2),
    ];
    for &(addr_str, expected_hash, expected_of_3, expected_of_5) in table {
      let addr: SocketAddr = addr_str.parse().unwrap();
      let h = udp_sender_hash(addr);
      assert_eq!(h, expected_hash, "hash mismatch for {addr_str}");
      assert_eq!(
        (h % 3) as usize,
        expected_of_3,
        "member of 3 mismatch for {addr_str}"
      );
      assert_eq!(
        (h % 5) as usize,
        expected_of_5,
        "member of 5 mismatch for {addr_str}"
      );
    }
  }
}
