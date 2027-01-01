use core::{
  future::Future,
  pin::Pin,
  task::{Context, Poll, Waker},
};
use std::{
  collections::{BTreeMap, VecDeque},
  fmt,
  net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
  rc::Rc,
  sync::Arc,
  time::Duration,
};

use crate::world::{Fault, LocalFuture, SCENARIO_HOST, Shared, State, current};

pub(crate) type ProgramFactory = Rc<dyn Fn() -> LocalFuture>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostAction {
  /// Graceful process kill: close sockets cleanly (or reset if unread), drop tasks.
  Kill,
  /// Sudden power loss: machine goes dark silently; old streams see resets only after restart.
  CutPower,
  /// Start (or restart) the host's program at its address.
  Start,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HeldClosure {
  Begin(u64),
  Done(u64),
}

#[derive(Debug)]
pub(crate) struct HostState {
  #[allow(dead_code)]
  pub(crate) id: u64,
  pub(crate) name: String,
  /// External IPv4/IPv6 visible to other hosts (changes on [`Host::rebind`]).
  pub(crate) v4: Ipv4Addr,
  pub(crate) v6: Ipv6Addr,
  /// Internal interface IPv4/IPv6 known to the machine itself (unchanged by [`Host::rebind`]).
  pub(crate) internal_v4: Ipv4Addr,
  pub(crate) internal_v6: Ipv6Addr,
  pub(crate) alive: bool,
  pub(crate) dead_silently: bool,
  pub(crate) held: bool,
  pub(crate) started_gen: u64,
  pub(crate) ended_gen: u64,
  pub(crate) pending_starts: usize,
  pub(crate) root_task: Option<u64>,
  pub(crate) ended_waiters: BTreeMap<u64, (u64, Waker)>,
  pub(crate) threads: usize,
  pub(crate) busy: usize,
  pub(crate) line: VecDeque<(u64, Duration)>,
  pub(crate) held_closures: VecDeque<HeldClosure>,
}

/// One live resource still owned by a non-scenario host at the end of a scenario.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Living {
  /// Name of the host that owns the resource.
  pub host: String,
  /// Resource kind (`"task"`, `"tcp_listener"`, `"tcp_stream"`, `"udp_socket"`).
  pub kind: &'static str,
  /// Identifier or local address detail.
  pub detail: String,
}

/// Handle to a simulated machine created with [`World::host`](crate::World::host).
#[derive(Clone)]
pub struct Host {
  pub(crate) id: u64,
  pub(crate) shared: Arc<Shared>,
}

impl fmt::Debug for Host {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Host")
      .field("id", &self.id)
      .finish_non_exhaustive()
  }
}

struct EndedFuture {
  host_id: u64,
  target_gen: u64,
  token: Option<u64>,
  shared: Arc<Shared>,
}

impl Drop for EndedFuture {
  fn drop(&mut self) {
    if let Some(token) = self.token.take() {
      let old = self.shared.with(|st| {
        st.hosts
          .get_mut(&self.host_id)
          .and_then(|h| h.ended_waiters.remove(&token))
      });
      drop(old);
    }
  }
}

impl Future for EndedFuture {
  type Output = ();

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
    let this = self.get_mut();
    let host_id = this.host_id;
    let target_gen = this.target_gen;
    let token_slot = &mut this.token;
    let (ready, old) = this.shared.with(|st| {
      let Some(h) = st.hosts.get_mut(&host_id) else {
        return (true, None);
      };
      if h.ended_gen >= target_gen {
        let old = token_slot
          .take()
          .and_then(|tok| h.ended_waiters.remove(&tok));
        return (true, old);
      }
      let token = match *token_slot {
        Some(t) => t,
        None => {
          let t = st.next_id();
          *token_slot = Some(t);
          t
        }
      };
      let old = st
        .hosts
        .get_mut(&host_id)
        .unwrap()
        .ended_waiters
        .insert(token, (target_gen, cx.waker().clone()));
      (false, old)
    });
    drop(old);
    if ready {
      Poll::Ready(())
    } else {
      Poll::Pending
    }
  }
}

impl Host {
  /// The host's current IPv4 address (`10.0.0.1`, `10.0.0.2`, …; changes on [`Host::rebind`]).
  pub fn address(&self) -> IpAddr {
    self.shared.with(|st| {
      st.hosts
        .get(&self.id)
        .map_or(IpAddr::V4(Ipv4Addr::LOCALHOST), |h| IpAddr::V4(h.v4))
    })
  }

  /// The host's current IPv6 address (`fd00::1`, `fd00::2`, …; changes on [`Host::rebind`]).
  pub fn address_v6(&self) -> IpAddr {
    self.shared.with(|st| {
      st.hosts
        .get(&self.id)
        .map_or(IpAddr::V6(Ipv6Addr::LOCALHOST), |h| IpAddr::V6(h.v6))
    })
  }

  /// Kills the host's process: marks it dead immediately, closes its sockets (what was already
  /// written still travels), and drops its tasks.
  pub fn kill(&self) {
    self.shared.with(|st| {
      if let Some(h) = st.hosts.get_mut(&self.id) {
        h.alive = false;
        h.dead_silently = false;
        h.held = false;
      }
      st.host_actions.push((self.id, HostAction::Kill));
      st.digest.feed(b'K', self.id);
      st.count(Fault::HostKilled);
    });
  }

  /// Cuts power to the machine: it vanishes silently without sending FIN or RST. After a later
  /// [`Host::start`], packets arriving for old streams receive a reset.
  pub fn cut_power(&self) {
    self.shared.with(|st| {
      if let Some(h) = st.hosts.get_mut(&self.id) {
        h.alive = false;
        h.dead_silently = true;
        h.held = false;
      }
      st.host_actions.push((self.id, HostAction::CutPower));
      st.digest.feed(b'Z', self.id);
      st.count(Fault::HostPowerCut);
    });
  }

  /// Starts the host's program anew at the same address (clearing previous state).
  pub fn start(&self) {
    self.shared.with(|st| {
      if let Some(h) = st.hosts.get_mut(&self.id) {
        h.dead_silently = false;
        h.pending_starts += 1;
      }
      st.host_actions.push((self.id, HostAction::Start));
      st.digest.feed(b'A', self.id);
      st.count(Fault::HostStarted);
    });
  }

  /// Pauses all tasks and blocking closures of this host while simulated time and the network
  /// continue.
  pub fn hold(&self) {
    self.shared.with(|st| {
      if let Some(h) = st.hosts.get_mut(&self.id) {
        h.held = true;
      }
      st.digest.feed(b'H', self.id);
      st.count(Fault::HostHeld);
    });
  }

  /// Resumes a host previously paused with [`Host::hold`].
  pub fn go_on(&self) {
    self.shared.with(|st| {
      if let Some(h) = st.hosts.get_mut(&self.id) {
        h.held = false;
      }
      st.resume_held_closures(self.id);
      st.digest.feed(b'G', self.id);
    });
  }

  /// Simulates NAT rebinding: assigns the host a fresh external IPv4 and IPv6 address. The
  /// machine itself does not hear of it (`local_addr` and received `to` stay as before), its
  /// UDP sockets and TCP listeners are found under the new address, and existing TCP streams are
  /// parted.
  pub fn rebind(&self) {
    self.shared.with(|st| {
      let (new_v4, new_v6) = alloc_host_ips(st);
      if let Some(h) = st.hosts.get_mut(&self.id) {
        let old_v4 = IpAddr::V4(h.v4);
        let old_v6 = IpAddr::V6(h.v6);
        h.v4 = new_v4;
        h.v6 = new_v6;
        st.ip_to_host.remove(&old_v4);
        st.ip_to_host.remove(&old_v6);
        st.ip_to_host.insert(IpAddr::V4(new_v4), self.id);
        st.ip_to_host.insert(IpAddr::V6(new_v6), self.id);
      }
      // Existing TCP streams on this host are parted: peer writes lead nowhere until timeout,
      // and writes from this host come from an unknown address and are answered with a reset.
      for s in st.net.tcp_streams.values_mut() {
        for side in 0..2 {
          if s.ends[side].host == self.id {
            s.ends[side].rebound = true;
          }
        }
      }
      st.digest.feed(b'N', self.id);
      st.count(Fault::HostRebound);
    });
  }

  /// Resolves once the host's current program generation has returned (or been killed), even if a
  /// later generation has already started.
  pub fn ended(&self) -> impl Future<Output = ()> + Send + '_ {
    let target_gen = self.shared.with(|st| {
      st.hosts
        .get(&self.id)
        .map_or(0, |h| h.started_gen.saturating_add(h.pending_starts as u64))
    });
    EndedFuture {
      host_id: self.id,
      target_gen,
      token: None,
      shared: self.shared.clone(),
    }
  }
}

pub(crate) fn alloc_host_ips(st: &mut State) -> (Ipv4Addr, Ipv6Addr) {
  let idx = st.next_host_ip;
  st.next_host_ip = st.next_host_ip.wrapping_add(1);
  let b3 = ((idx >> 16) & 0xff) as u8;
  let b2 = ((idx >> 8) & 0xff) as u8;
  let b1 = (idx & 0xff) as u8;
  let v4 = Ipv4Addr::new(10, b3, b2, b1);
  let v6 = Ipv6Addr::new(
    0xfd00,
    0,
    0,
    0,
    0,
    0,
    (idx >> 16) as u16,
    (idx & 0xffff) as u16,
  );
  (v4, v6)
}

pub(crate) fn current_host_id() -> u64 {
  current().current_host.get()
}

/// The single liveness check asked by every spawn, bind, and connect path.
pub(crate) fn host_is_alive(st: &State, host_id: u64) -> bool {
  if host_id == SCENARIO_HOST {
    return true;
  }
  st.hosts.get(&host_id).is_some_and(|h| h.alive)
}

pub(crate) fn host_is_silent(st: &State, host_id: u64) -> bool {
  !host_is_alive(st, host_id)
}

pub(crate) fn host_default_ip(st: &State, host_id: u64, ipv6: bool) -> IpAddr {
  if host_id != SCENARIO_HOST
    && let Some(h) = st.hosts.get(&host_id)
  {
    if ipv6 {
      IpAddr::V6(h.internal_v6)
    } else {
      IpAddr::V4(h.internal_v4)
    }
  } else if ipv6 {
    IpAddr::V6(Ipv6Addr::LOCALHOST)
  } else {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
  }
}

/// Maps `addr` from `src_host` to the destination host: loopback and `0.0.0.0`/`::` lead to
/// `src_host`, a host's external address leads to that host, and every other IP leads nowhere.
pub(crate) fn route_host(st: &State, src_host: u64, addr: SocketAddr) -> Option<u64> {
  if addr.ip().is_loopback() || addr.ip().is_unspecified() {
    return Some(src_host);
  }
  st.ip_to_host.get(&addr.ip()).copied()
}

/// Returns `true` when `host_id` lost power (`cut_power`) and therefore answers nothing.
pub(crate) fn host_is_dark(st: &State, host_id: u64) -> bool {
  host_id != SCENARIO_HOST && st.hosts.get(&host_id).is_some_and(|h| h.dead_silently)
}

/// Translates an external destination `target` routed to `dst_host` into the address the host
/// itself sees (undoing NAT rebinding and canonicalising `0.0.0.0`/`::`).
pub(crate) fn to_internal_addr(st: &State, dst_host: u64, target: SocketAddr) -> SocketAddr {
  if target.ip().is_unspecified() {
    return match target.ip() {
      IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), target.port()),
      IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), target.port()),
    };
  }
  if let Some(h) = st.hosts.get(&dst_host) {
    if target.ip() == IpAddr::V4(h.v4) {
      return SocketAddr::new(IpAddr::V4(h.internal_v4), target.port());
    }
    if target.ip() == IpAddr::V6(h.v6) {
      return SocketAddr::new(IpAddr::V6(h.internal_v6), target.port());
    }
  }
  target
}

/// External source address seen by `dst_host` for a packet/connection sent from `src_host`'s
/// `local_addr` toward `target`.
pub(crate) fn external_from_addr(
  st: &State,
  src_host: u64,
  dst_host: Option<u64>,
  local_addr: SocketAddr,
  target: SocketAddr,
) -> SocketAddr {
  if dst_host == Some(src_host) {
    return match local_addr.ip() {
      IpAddr::V4(v4) if v4.is_unspecified() => {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), local_addr.port())
      }
      IpAddr::V6(v6) if v6.is_unspecified() => {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), local_addr.port())
      }
      _ => local_addr,
    };
  }
  if let Some(h) = st.hosts.get(&src_host) {
    let ip = if target.is_ipv6() {
      IpAddr::V6(h.v6)
    } else {
      IpAddr::V4(h.v4)
    };
    return SocketAddr::new(ip, local_addr.port());
  }
  local_addr
}

/// External IP representing `host_id` for link-plan lookup (`set_plan_between`).
pub(crate) fn host_plan_ip(st: &State, host_id: u64, addr_ip: IpAddr) -> IpAddr {
  if host_id != SCENARIO_HOST
    && !addr_ip.is_loopback()
    && let Some(h) = st.hosts.get(&host_id)
  {
    return if addr_ip.is_ipv6() {
      IpAddr::V6(h.v6)
    } else {
      IpAddr::V4(h.v4)
    };
  }
  addr_ip
}

/// Validates `addr` for binding on `host_id`, preserving wildcard addresses (`0.0.0.0` / `::`)
/// and rejecting IPs that do not belong to the calling host with `AddrNotAvailable`.
pub(crate) fn resolve_bind_addr(
  st: &State,
  host_id: u64,
  addr: SocketAddr,
) -> std::io::Result<SocketAddr> {
  if host_id == SCENARIO_HOST {
    if addr.ip().is_unspecified() || addr.ip().is_loopback() {
      return Ok(addr);
    }
    return Err(std::io::Error::new(
      std::io::ErrorKind::AddrNotAvailable,
      format!("address not available on host: {addr}"),
    ));
  }
  let Some(h) = st.hosts.get(&host_id) else {
    return Err(std::io::Error::new(
      std::io::ErrorKind::AddrNotAvailable,
      format!("unknown host for bind: {addr}"),
    ));
  };
  let ip = addr.ip();
  if ip.is_unspecified()
    || ip.is_loopback()
    || ip == IpAddr::V4(h.internal_v4)
    || ip == IpAddr::V6(h.internal_v6)
    || ip == IpAddr::V4(h.v4)
    || ip == IpAddr::V6(h.v6)
  {
    Ok(addr)
  } else {
    Err(std::io::Error::new(
      std::io::ErrorKind::AddrNotAvailable,
      format!("address not available on host `{}`: {addr}", h.name),
    ))
  }
}

pub(crate) fn host_name(st: &State, host_id: u64) -> String {
  if host_id == SCENARIO_HOST {
    "scenario".to_owned()
  } else {
    st.hosts
      .get(&host_id)
      .map_or_else(|| format!("host-{host_id}"), |h| h.name.clone())
  }
}

pub(crate) fn build_host_future<F, P>(program: P) -> ProgramFactory
where
  P: Fn() -> F + 'static,
  F: Future<Output = ()> + 'static,
{
  Rc::new(move || Box::pin(program()))
}
