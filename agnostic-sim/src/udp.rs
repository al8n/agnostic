use core::{
  future::poll_fn,
  task::{Context, Poll},
  time::Duration,
};
use std::{
  collections::VecDeque,
  fmt, io,
  net::{Ipv4Addr, Ipv6Addr, SocketAddr},
  sync::Arc,
};

use agnostic_net::{ToSocketAddrs, UdpSocket};

use crate::{
  host::{
    current_host_id, external_from_addr, host_is_alive, host_is_dark, host_is_silent, host_plan_ip,
    resolve_bind_addr, route_host, to_internal_addr,
  },
  net::{
    DEFAULT_UDP_QUEUE_BYTES, Ecn, InboundDatagram, NetEvent, NetState, UDP_DGRAM_OVERHEAD,
    UdpState, Waiters, dummy_listener,
  },
  runtime::SimRuntime,
  tcp::wake_all,
  world::{Due, Fault, Note, Shared, State, current},
};

const UDP_MAX_QUEUE_WAIT: Duration = Duration::from_millis(200);

fn dgram_cost(len: usize) -> usize {
  len.saturating_add(UDP_DGRAM_OVERHEAD)
}

#[cfg(unix)]
impl std::os::unix::io::AsFd for SimUdpSocket {
  fn as_fd(&self) -> std::os::unix::io::BorrowedFd<'_> {
    dummy_listener().as_fd()
  }
}

#[cfg(unix)]
impl std::os::unix::io::AsRawFd for SimUdpSocket {
  fn as_raw_fd(&self) -> std::os::unix::io::RawFd {
    dummy_listener().as_raw_fd()
  }
}

#[cfg(windows)]
impl std::os::windows::io::AsSocket for SimUdpSocket {
  fn as_socket(&self) -> std::os::windows::io::BorrowedSocket<'_> {
    dummy_listener().as_socket()
  }
}

#[cfg(windows)]
impl std::os::windows::io::AsRawSocket for SimUdpSocket {
  fn as_raw_socket(&self) -> std::os::windows::io::RawSocket {
    dummy_listener().as_raw_socket()
  }
}

/// Outbound datagram message for [`SimUdpSocket::try_send_message`], matching `quinn-udp`'s
/// transmit metadata (`to`, `from`, `ecn`, `segment`, `octets`).
#[derive(Debug, Clone, Copy)]
pub struct Message<'a> {
  /// Destination address.
  pub to: SocketAddr,
  /// Optional explicit source address.
  pub from: Option<SocketAddr>,
  /// Optional ECN codepoint.
  pub ecn: Option<Ecn>,
  /// Optional GSO segment size: when set, `octets` is split into datagrams of at most `segment`
  /// bytes each.
  pub segment: Option<usize>,
  /// Payload bytes.
  pub octets: &'a [u8],
}

/// Metadata returned by [`SimUdpSocket::poll_recv_message`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Received {
  /// Total bytes written into the caller's buffer.
  pub len: usize,
  /// Length of each individual datagram in the buffer (equals `len` for single-datagram receive).
  pub stride: usize,
  /// Sender address.
  pub from: SocketAddr,
  /// Local destination address.
  pub to: SocketAddr,
  /// ECN codepoint observed on arrival.
  pub ecn: Option<Ecn>,
}

/// Simulated UDP socket implementing [`agnostic_net::UdpSocket`] plus QUIC-style batch/ECN
/// methods (`bind_group`, `try_send_message`, `poll_writable`, `poll_recv_message`).
pub struct SimUdpSocket {
  id: u64,
  shared: Arc<Shared>,
}

impl fmt::Debug for SimUdpSocket {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("SimUdpSocket")
      .field("id", &self.id)
      .finish_non_exhaustive()
  }
}

impl TryFrom<std::net::UdpSocket> for SimUdpSocket {
  type Error = io::Error;

  fn try_from(_: std::net::UdpSocket) -> io::Result<Self> {
    Err(io::Error::new(
      io::ErrorKind::Unsupported,
      "agnostic-sim: cannot wrap a real std::net::UdpSocket",
    ))
  }
}

impl Drop for SimUdpSocket {
  fn drop(&mut self) {
    let wakers = self.shared.with(|st| {
      let mut wakers = Vec::new();
      let remove = if let Some(sock) = st.net.udp_sockets.get_mut(&self.id) {
        sock.ref_count = sock.ref_count.saturating_sub(1);
        if sock.ref_count == 0 {
          sock.closed = true;
          sock.recv_waiters.wake_all(&mut wakers);
          sock.send_waiters.wake_all(&mut wakers);
          true
        } else {
          false
        }
      } else {
        false
      };
      if remove
        && let Some(sock) = st.net.udp_sockets.remove(&self.id)
        && let Some(list) = st.net.udp_bind_index.get_mut(&(sock.host_id, sock.addr))
      {
        list.retain(|&entry| entry != self.id);
        if list.is_empty() {
          st.net.udp_bind_index.remove(&(sock.host_id, sock.addr));
        }
      }
      wakers
    });
    wake_all(wakers);
  }
}

impl SimUdpSocket {
  /// Binds `n` sockets to `address` as a `SO_REUSEPORT`-like group: packets from a given sender
  /// address always route deterministically to the same member.
  pub async fn bind_group(address: SocketAddr, n: usize) -> io::Result<Vec<Self>> {
    if n == 0 {
      return Ok(Vec::new());
    }
    let run = current();
    let host_id = current_host_id();
    let shared = run.shared.clone();
    let ids = shared.with(|st| {
      if !host_is_alive(st, host_id) {
        return Err(io::Error::new(
          io::ErrorKind::BrokenPipe,
          "host is not alive",
        ));
      }
      let address = resolve_bind_addr(st, host_id, address)?;
      let actual_addr = if address.port() == 0 {
        let Some(port) = st.net.alloc_udp_port(host_id, address.ip()) else {
          return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "no ephemeral ports available",
          ));
        };
        SocketAddr::new(address.ip(), port)
      } else {
        if st.net.udp_addr_conflicts(host_id, address) {
          return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("address already in use: {address}"),
          ));
        }
        address
      };

      let group_id = st.next_id();
      let mut ids = Vec::with_capacity(n);
      for _ in 0..n {
        let id = st.next_id();
        st.net.udp_sockets.insert(
          id,
          UdpState {
            id,
            host_id,
            addr: actual_addr,
            connected: None,
            group_id: Some(group_id),
            ref_count: 1,
            closed: false,
            recv_buf: VecDeque::new(),
            recv_bytes: 0,
            recv_cap: DEFAULT_UDP_QUEUE_BYTES,
            send_cap: DEFAULT_UDP_QUEUE_BYTES,
            pending_err: None,
            recv_waiters: Waiters::default(),
            send_waiters: Waiters::default(),
            ttl: 64,
            broadcast: false,
            only_v6: false,
          },
        );
        ids.push(id);
      }
      st.net
        .udp_bind_index
        .insert((host_id, actual_addr), ids.clone());
      NetState::digest_addr(&mut st.digest, b'g', actual_addr);
      st.trace("udp_bind_group");
      Ok(ids)
    })?;
    Ok(
      ids
        .into_iter()
        .map(|id| Self {
          id,
          shared: shared.clone(),
        })
        .collect(),
    )
  }

  /// Sends `message` (splitting by `message.segment` if set) with optional ECN codepoint.
  pub fn try_send_message(&self, message: &Message<'_>) -> io::Result<()> {
    let seg_size = message
      .segment
      .unwrap_or(message.octets.len().max(1))
      .max(1);
    if message.octets.is_empty() {
      send_datagram(
        &self.shared,
        self.id,
        &[],
        message.to,
        message.from,
        message.ecn,
      )?;
      return Ok(());
    }
    for chunk in message.octets.chunks(seg_size) {
      send_datagram(
        &self.shared,
        self.id,
        chunk,
        message.to,
        message.from,
        message.ecn,
      )?;
    }
    Ok(())
  }

  /// Polls until this socket is ready to transmit another datagram.
  pub fn poll_writable(&self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    self.shared.with(|st| {
      if st.net.udp_sockets.contains_key(&self.id) {
        Poll::Ready(Ok(()))
      } else {
        Poll::Ready(Err(io::Error::new(
          io::ErrorKind::InvalidInput,
          "udp socket closed",
        )))
      }
    })
  }

  /// Polls for the next received datagram along with its source, destination, and ECN mark.
  pub fn poll_recv_message(
    &self,
    cx: &mut Context<'_>,
    out: &mut [u8],
  ) -> Poll<io::Result<Received>> {
    let (res, old_waker) = self.shared.with(|st| {
      let Some(sock) = st.net.udp_sockets.get_mut(&self.id) else {
        return (
          Poll::Ready(Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "udp socket closed",
          ))),
          None,
        );
      };
      if let Some(kind) = sock.pending_err.take() {
        return (Poll::Ready(Err(io::Error::from(kind))), None);
      }
      if let Some(dgram) = sock.recv_buf.pop_front() {
        sock.recv_bytes = sock.recv_bytes.saturating_sub(dgram_cost(dgram.data.len()));
        let copy_len = out.len().min(dgram.data.len());
        out[..copy_len].copy_from_slice(&dgram.data[..copy_len]);
        return (
          Poll::Ready(Ok(Received {
            len: copy_len,
            stride: copy_len,
            from: dgram.from,
            to: dgram.to,
            ecn: dgram.ecn,
          })),
          None,
        );
      }
      let old = sock.recv_waiters.set_slot(cx.waker().clone());
      (Poll::Pending, old)
    });
    drop(old_waker);
    res
  }
}

impl UdpSocket for SimUdpSocket {
  type Runtime = SimRuntime;

  async fn bind<A: ToSocketAddrs<Self::Runtime>>(addr: A) -> io::Result<Self> {
    let addrs = addr.to_socket_addrs().await?;
    let run = current();
    let host_id = current_host_id();
    let shared = run.shared.clone();
    let mut last_err = None;
    for raw_candidate in addrs {
      let bound = shared.with(|st| {
        if !host_is_alive(st, host_id) {
          return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "host is not alive",
          ));
        }
        let candidate = resolve_bind_addr(st, host_id, raw_candidate)?;
        let actual_addr = if candidate.port() == 0 {
          let Some(port) = st.net.alloc_udp_port(host_id, candidate.ip()) else {
            return Err(io::Error::new(
              io::ErrorKind::AddrNotAvailable,
              "no ephemeral ports available",
            ));
          };
          SocketAddr::new(candidate.ip(), port)
        } else {
          if st.net.udp_addr_conflicts(host_id, candidate) {
            return Err(io::Error::new(
              io::ErrorKind::AddrInUse,
              format!("address already in use: {candidate}"),
            ));
          }
          candidate
        };
        let id = st.next_id();
        st.net.udp_sockets.insert(
          id,
          UdpState {
            id,
            host_id,
            addr: actual_addr,
            connected: None,
            group_id: None,
            ref_count: 1,
            closed: false,
            recv_buf: VecDeque::new(),
            recv_bytes: 0,
            recv_cap: DEFAULT_UDP_QUEUE_BYTES,
            send_cap: DEFAULT_UDP_QUEUE_BYTES,
            pending_err: None,
            recv_waiters: Waiters::default(),
            send_waiters: Waiters::default(),
            ttl: 64,
            broadcast: false,
            only_v6: false,
          },
        );
        st.net
          .udp_bind_index
          .insert((host_id, actual_addr), vec![id]);
        NetState::digest_addr(&mut st.digest, b'u', actual_addr);
        st.trace("udp_bind");
        Ok(id)
      });
      match bound {
        Ok(id) => return Ok(Self { id, shared }),
        Err(e) => last_err = Some(e),
      }
    }
    Err(last_err.unwrap_or_else(|| {
      io::Error::new(
        io::ErrorKind::InvalidInput,
        "could not resolve to any address",
      )
    }))
  }

  async fn connect<A: ToSocketAddrs<Self::Runtime>>(&self, addr: A) -> io::Result<()> {
    let addrs = addr.to_socket_addrs().await?;
    if let Some(candidate) = addrs.into_iter().next() {
      let target = NetState::canonical_target(candidate);
      return self.shared.with(|st| {
        let sock = st
          .net
          .udp_sockets
          .get_mut(&self.id)
          .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "udp socket closed"))?;
        sock.connected = Some(target);
        Ok(())
      });
    }
    Err(io::Error::new(
      io::ErrorKind::InvalidInput,
      "could not resolve to any address",
    ))
  }

  fn local_addr(&self) -> io::Result<SocketAddr> {
    self.shared.with(|st| {
      st.net
        .udp_sockets
        .get(&self.id)
        .map(|s| s.addr)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "udp socket closed"))
    })
  }

  fn peer_addr(&self) -> io::Result<SocketAddr> {
    self.shared.with(|st| {
      st.net
        .udp_sockets
        .get(&self.id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "udp socket closed"))?
        .connected
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "udp socket is not connected"))
    })
  }

  async fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
    recv_udp_async(&self.shared, self.id, buf, false)
      .await
      .map(|(n, _)| n)
  }

  async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
    recv_udp_async(&self.shared, self.id, buf, false).await
  }

  async fn send(&self, buf: &[u8]) -> io::Result<usize> {
    let target = self.peer_addr()?;
    send_datagram(&self.shared, self.id, buf, target, None, None)
  }

  async fn send_to<A: ToSocketAddrs<Self::Runtime>>(
    &self,
    buf: &[u8],
    target: A,
  ) -> io::Result<usize> {
    let mut addrs = target.to_socket_addrs().await?;
    let Some(dst) = addrs.next() else {
      return Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid socket address",
      ));
    };
    send_datagram(&self.shared, self.id, buf, dst, None, None)
  }

  async fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
    recv_udp_async(&self.shared, self.id, buf, true)
      .await
      .map(|(n, _)| n)
  }

  async fn peek_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
    recv_udp_async(&self.shared, self.id, buf, true).await
  }

  fn join_multicast_v4(&self, _: Ipv4Addr, _: Ipv4Addr) -> io::Result<()> {
    Err(io::Error::new(
      io::ErrorKind::Unsupported,
      "multicast is not supported in agnostic-sim",
    ))
  }

  fn join_multicast_v6(&self, _: &Ipv6Addr, _: u32) -> io::Result<()> {
    Err(io::Error::new(
      io::ErrorKind::Unsupported,
      "multicast is not supported in agnostic-sim",
    ))
  }

  fn leave_multicast_v4(&self, _: Ipv4Addr, _: Ipv4Addr) -> io::Result<()> {
    Err(io::Error::new(
      io::ErrorKind::Unsupported,
      "multicast is not supported in agnostic-sim",
    ))
  }

  fn leave_multicast_v6(&self, _: &Ipv6Addr, _: u32) -> io::Result<()> {
    Err(io::Error::new(
      io::ErrorKind::Unsupported,
      "multicast is not supported in agnostic-sim",
    ))
  }

  fn multicast_loop_v4(&self) -> io::Result<bool> {
    Err(io::Error::new(
      io::ErrorKind::Unsupported,
      "multicast is not supported in agnostic-sim",
    ))
  }

  fn set_multicast_loop_v4(&self, _: bool) -> io::Result<()> {
    Err(io::Error::new(
      io::ErrorKind::Unsupported,
      "multicast is not supported in agnostic-sim",
    ))
  }

  fn multicast_ttl_v4(&self) -> io::Result<u32> {
    Err(io::Error::new(
      io::ErrorKind::Unsupported,
      "multicast is not supported in agnostic-sim",
    ))
  }

  fn set_multicast_ttl_v4(&self, _: u32) -> io::Result<()> {
    Err(io::Error::new(
      io::ErrorKind::Unsupported,
      "multicast is not supported in agnostic-sim",
    ))
  }

  fn multicast_loop_v6(&self) -> io::Result<bool> {
    Err(io::Error::new(
      io::ErrorKind::Unsupported,
      "multicast is not supported in agnostic-sim",
    ))
  }

  fn set_multicast_loop_v6(&self, _: bool) -> io::Result<()> {
    Err(io::Error::new(
      io::ErrorKind::Unsupported,
      "multicast is not supported in agnostic-sim",
    ))
  }

  fn set_ttl(&self, ttl: u32) -> io::Result<()> {
    self.shared.with(|st| {
      let sock = st
        .net
        .udp_sockets
        .get_mut(&self.id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "udp socket closed"))?;
      sock.ttl = ttl;
      Ok(())
    })
  }

  fn ttl(&self) -> io::Result<u32> {
    self.shared.with(|st| {
      st.net
        .udp_sockets
        .get(&self.id)
        .map(|s| s.ttl)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "udp socket closed"))
    })
  }

  fn set_broadcast(&self, broadcast: bool) -> io::Result<()> {
    self.shared.with(|st| {
      let sock = st
        .net
        .udp_sockets
        .get_mut(&self.id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "udp socket closed"))?;
      sock.broadcast = broadcast;
      Ok(())
    })
  }

  fn broadcast(&self) -> io::Result<bool> {
    self.shared.with(|st| {
      st.net
        .udp_sockets
        .get(&self.id)
        .map(|s| s.broadcast)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "udp socket closed"))
    })
  }

  fn try_clone(&self) -> io::Result<Self> {
    self.shared.with(|st| {
      let sock = st
        .net
        .udp_sockets
        .get_mut(&self.id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "udp socket closed"))?;
      sock.ref_count += 1;
      Ok(Self {
        id: self.id,
        shared: self.shared.clone(),
      })
    })
  }

  fn only_v6(&self) -> io::Result<bool> {
    self.shared.with(|st| {
      st.net
        .udp_sockets
        .get(&self.id)
        .map(|s| s.only_v6)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "udp socket closed"))
    })
  }

  fn set_recv_buffer_size(&self, size: usize) -> io::Result<()> {
    self.shared.with(|st| {
      let sock = st
        .net
        .udp_sockets
        .get_mut(&self.id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "udp socket closed"))?;
      sock.recv_cap = size.max(1);
      Ok(())
    })
  }

  fn recv_buffer_size(&self) -> io::Result<usize> {
    self.shared.with(|st| {
      st.net
        .udp_sockets
        .get(&self.id)
        .map(|s| s.recv_cap)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "udp socket closed"))
    })
  }

  fn set_send_buffer_size(&self, size: usize) -> io::Result<()> {
    self.shared.with(|st| {
      let sock = st
        .net
        .udp_sockets
        .get_mut(&self.id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "udp socket closed"))?;
      sock.send_cap = size.max(1);
      Ok(())
    })
  }

  fn send_buffer_size(&self) -> io::Result<usize> {
    self.shared.with(|st| {
      st.net
        .udp_sockets
        .get(&self.id)
        .map(|s| s.send_cap)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "udp socket closed"))
    })
  }

  fn poll_recv_from(
    &self,
    cx: &mut Context<'_>,
    buf: &mut [u8],
  ) -> Poll<io::Result<(usize, SocketAddr)>> {
    poll_recv_udp(&self.shared, self.id, cx, buf, false, None)
  }

  fn poll_send_to(
    &self,
    _cx: &mut Context<'_>,
    buf: &[u8],
    target: SocketAddr,
  ) -> Poll<io::Result<usize>> {
    Poll::Ready(send_datagram(
      &self.shared,
      self.id,
      buf,
      target,
      None,
      None,
    ))
  }
}

async fn recv_udp_async(
  shared: &Arc<Shared>,
  id: u64,
  buf: &mut [u8],
  peek: bool,
) -> io::Result<(usize, SocketAddr)> {
  struct UdpRecvGuard {
    shared: Arc<Shared>,
    id: u64,
    token: Option<u64>,
  }
  impl Drop for UdpRecvGuard {
    fn drop(&mut self) {
      if let Some(tok) = self.token.take() {
        let old = self.shared.with(|st| {
          st.net
            .udp_sockets
            .get_mut(&self.id)
            .and_then(|s| s.recv_waiters.remove(tok))
        });
        drop(old);
      }
    }
  }
  let mut guard = UdpRecvGuard {
    shared: shared.clone(),
    id,
    token: None,
  };
  poll_fn(|cx| {
    poll_recv_udp(
      &guard.shared,
      guard.id,
      cx,
      buf,
      peek,
      Some(&mut guard.token),
    )
  })
  .await
}

fn poll_recv_udp(
  shared: &Arc<Shared>,
  id: u64,
  cx: &mut Context<'_>,
  buf: &mut [u8],
  peek: bool,
  waiter_token: Option<&mut Option<u64>>,
) -> Poll<io::Result<(usize, SocketAddr)>> {
  let (res, old_waker) = shared.with(|st| {
    let Some(sock) = st.net.udp_sockets.get_mut(&id) else {
      return (
        Poll::Ready(Err(io::Error::new(
          io::ErrorKind::InvalidInput,
          "udp socket closed",
        ))),
        None,
      );
    };
    if let Some(kind) = sock.pending_err.take() {
      let old = waiter_token
        .and_then(|slot| slot.take())
        .and_then(|tok| sock.recv_waiters.remove(tok));
      return (Poll::Ready(Err(io::Error::from(kind))), old);
    }
    let connected = sock.connected;
    while let Some(front) = sock.recv_buf.front() {
      if let Some(peer) = connected
        && front.from != peer
      {
        if let Some(dropped) = sock.recv_buf.pop_front() {
          sock.recv_bytes = sock
            .recv_bytes
            .saturating_sub(dgram_cost(dropped.data.len()));
        }
        continue;
      }
      let old = waiter_token
        .and_then(|slot| slot.take())
        .and_then(|tok| sock.recv_waiters.remove(tok));
      let (copy_len, from) = if peek {
        let n = buf.len().min(front.data.len());
        buf[..n].copy_from_slice(&front.data[..n]);
        (n, front.from)
      } else {
        let dgram = sock.recv_buf.pop_front().unwrap();
        sock.recv_bytes = sock.recv_bytes.saturating_sub(dgram_cost(dgram.data.len()));
        let n = buf.len().min(dgram.data.len());
        buf[..n].copy_from_slice(&dgram.data[..n]);
        (n, dgram.from)
      };
      return (Poll::Ready(Ok((copy_len, from))), old);
    }
    let old = match waiter_token {
      Some(slot) => {
        let tok = match *slot {
          Some(t) => t,
          None => {
            let t = st.next_id();
            *slot = Some(t);
            t
          }
        };
        st.net
          .udp_sockets
          .get_mut(&id)
          .unwrap()
          .recv_waiters
          .insert(tok, cx.waker().clone())
      }
      None => sock.recv_waiters.set_slot(cx.waker().clone()),
    };
    (Poll::Pending, old)
  });
  drop(old_waker);
  res
}

fn send_datagram(
  shared: &Arc<Shared>,
  src_id: u64,
  buf: &[u8],
  raw_target: SocketAddr,
  explicit_from: Option<SocketAddr>,
  ecn: Option<Ecn>,
) -> io::Result<usize> {
  let target = NetState::canonical_target(raw_target);
  shared.with(|st| {
    let sock = st
      .net
      .udp_sockets
      .get(&src_id)
      .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "udp socket closed"))?;
    let src_host = sock.host_id;
    let sock_addr = sock.addr;
    if host_is_silent(st, src_host) {
      return Ok(buf.len());
    }
    if let Some(kind) = st
      .net
      .udp_sockets
      .get_mut(&src_id)
      .unwrap()
      .pending_err
      .take()
    {
      return Err(io::Error::from(kind));
    }
    let dst_host = route_host(st, src_host, target);
    let from = explicit_from
      .unwrap_or_else(|| external_from_addr(st, src_host, dst_host, sock_addr, target));
    let plan = if let Some(dh) = dst_host {
      let s_ip = host_plan_ip(st, src_host, from.ip());
      let d_ip = host_plan_ip(st, dh, target.ip());
      st.net.plan_for_hosts(src_host, s_ip, dh, d_ip)
    } else {
      st.net.default_plan.clone()
    };

    st.digest.feed(b'U', buf.len() as u64);
    NetState::digest_addr(&mut st.digest, b'F', from);
    NetState::digest_addr(&mut st.digest, b'T', target);
    st.digest.bytes(buf);
    st.note(Note::UdpSend(buf.len()));

    if plan.down {
      st.count(Fault::UdpDroppedLinkDown);
      return Ok(buf.len());
    }
    if buf.len() > plan.mtu {
      st.count(Fault::UdpDroppedMtu);
      return Ok(buf.len());
    }
    if plan.loss > 0 && st.net.link_rng.below(1000) < u64::from(plan.loss) {
      st.count(Fault::UdpLost);
      return Ok(buf.len());
    }

    let copies = if plan.copies > 0 && st.net.link_rng.below(1000) < u64::from(plan.copies) {
      st.count(Fault::UdpDuplicated);
      2
    } else {
      1
    };

    for _ in 0..copies {
      let mut data = buf.to_vec();
      if plan.flipped_bits > 0
        && !data.is_empty()
        && st.net.link_rng.below(1000) < u64::from(plan.flipped_bits)
      {
        let idx = st.net.link_rng.below(data.len() as u64) as usize;
        let bit = 1u8 << (st.net.link_rng.below(8) as u8);
        data[idx] ^= bit;
        st.count(Fault::UdpBitFlipped);
      }
      let out_ecn = if plan.ecn_marks > 0
        && matches!(ecn, Some(Ecn::Ect0 | Ecn::Ect1 | Ecn::Ce))
        && st.net.link_rng.below(1000) < u64::from(plan.ecn_marks)
      {
        st.count(Fault::UdpEcnMarked);
        Some(Ecn::Ce)
      } else {
        ecn
      };

      let prop_delay = st.net.draw_delay(&plan);
      let mut depart = st.now;
      if plan.rate > 0 {
        let rate_key = (src_host, dst_host.unwrap_or(u64::MAX));
        let busy = st
          .net
          .udp_busy_until
          .get(&rate_key)
          .copied()
          .unwrap_or(st.now)
          .max(st.now);
        if busy.saturating_sub(st.now) > UDP_MAX_QUEUE_WAIT {
          st.count(Fault::UdpDroppedRateQueue);
          continue;
        }
        let tx_ns = if data.is_empty() {
          0
        } else {
          (u128::from(data.len() as u64) * 1_000_000_000) / u128::from(plan.rate)
        };
        depart = busy.saturating_add(Duration::from_nanos(
          u64::try_from(tx_ns).unwrap_or(u64::MAX),
        ));
        st.net.udp_busy_until.insert(rate_key, depart);
      }
      let mut arrival = depart.saturating_add(prop_delay);
      if plan.stalls_ppm > 0 && st.net.link_rng.below(1_000_000) < u64::from(plan.stalls_ppm) {
        let stall = crate::rng::between(&mut st.net.link_rng, plan.stall_duration.clone());
        arrival = arrival.saturating_add(stall);
        st.count(Fault::LinkStalled);
      }

      let key = (arrival, st.next_id());
      st.due.insert(
        key,
        Due::Net(NetEvent::UdpDeliver {
          src_host,
          src_id,
          from,
          to: target,
          data,
          ecn: out_ecn,
        }),
      );
    }

    Ok(buf.len())
  })
}

pub(crate) fn handle_udp_deliver(
  st: &mut State,
  (src_host, src_id): (u64, u64),
  from: SocketAddr,
  to: SocketAddr,
  data: Vec<u8>,
  ecn: Option<Ecn>,
  wakers: &mut Vec<std::task::Waker>,
) {
  let Some(dst_host) = route_host(st, src_host, to) else {
    return;
  };
  if host_is_dark(st, dst_host) {
    return;
  }
  let internal_to = to_internal_addr(st, dst_host, to);
  let Some(dst_id) = st.net.find_udp_target(dst_host, from, internal_to) else {
    // Nobody eligible listening on `to`: if sender is connected and this seed reports ICMP
    // unreachable, queue a delayed ConnectionRefused on the sender.
    let should_refuse = st.net.udp_hears_refused
      && st
        .net
        .udp_sockets
        .get(&src_id)
        .is_some_and(|s| s.connected == Some(to));
    if should_refuse {
      let d_ip = host_plan_ip(st, dst_host, to.ip());
      let s_ip = host_plan_ip(st, src_host, from.ip());
      let plan_rev = st.net.plan_for_hosts(dst_host, d_ip, src_host, s_ip);
      if !plan_rev.down {
        let at = st.now.saturating_add(st.net.draw_delay(&plan_rev));
        let key = (at, st.next_id());
        st.due
          .insert(key, Due::Net(NetEvent::UdpRefused { src_id }));
      }
    }
    return;
  };

  let cost = dgram_cost(data.len());
  let Some(sock) = st.net.udp_sockets.get_mut(&dst_id) else {
    return;
  };
  if sock.recv_bytes.saturating_add(cost) > sock.recv_cap {
    st.count(Fault::UdpDroppedRecvQueueFull);
    return;
  }
  sock.recv_bytes = sock.recv_bytes.saturating_add(cost);
  sock.recv_buf.push_back(InboundDatagram {
    data,
    from,
    to: internal_to,
    ecn,
  });
  sock.recv_waiters.wake_all(wakers);
  st.digest.feed(b'u', dst_id);
  NetState::digest_addr(&mut st.digest, b'f', from);
  NetState::digest_addr(&mut st.digest, b't', internal_to);
}

pub(crate) fn handle_udp_refused(st: &mut State, src_id: u64, wakers: &mut Vec<std::task::Waker>) {
  if let Some(sock) = st.net.udp_sockets.get_mut(&src_id) {
    sock.pending_err = Some(io::ErrorKind::ConnectionRefused);
    sock.recv_waiters.wake_all(wakers);
    sock.send_waiters.wake_all(wakers);
  }
}
