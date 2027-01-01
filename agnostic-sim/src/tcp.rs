use core::{
  future::poll_fn,
  pin::Pin,
  task::{Context, Poll, Waker},
  time::Duration,
};
use std::{
  collections::VecDeque,
  fmt, io,
  net::{IpAddr, Shutdown, SocketAddr},
  sync::Arc,
};

use agnostic_lite::RuntimeLite;
use agnostic_net::{
  OwnedReadHalf, OwnedWriteHalf, ReuniteError, TcpListener, TcpStream, ToSocketAddrs,
};
use futures_util::stream::Stream;

use crate::{
  host::{
    current_host_id, external_from_addr, host_default_ip, host_is_alive, host_is_dark,
    host_is_silent, host_plan_ip, resolve_bind_addr, route_host, to_internal_addr,
  },
  net::{
    ConnectOutcome, DEFAULT_BACKLOG, End, Is, Line, ListenerState, NetEvent, NetState,
    PendingAccept, Piece, StreamState, Waiters, What, dummy_listener,
  },
  runtime::SimRuntime,
  world::{Due, Fault, Note, SCENARIO_HOST, Shared, State, current},
};

#[cfg(unix)]
impl std::os::unix::io::AsFd for SimTcpListener {
  fn as_fd(&self) -> std::os::unix::io::BorrowedFd<'_> {
    dummy_listener().as_fd()
  }
}

#[cfg(unix)]
impl std::os::unix::io::AsRawFd for SimTcpListener {
  fn as_raw_fd(&self) -> std::os::unix::io::RawFd {
    dummy_listener().as_raw_fd()
  }
}

#[cfg(windows)]
impl std::os::windows::io::AsSocket for SimTcpListener {
  fn as_socket(&self) -> std::os::windows::io::BorrowedSocket<'_> {
    dummy_listener().as_socket()
  }
}

#[cfg(windows)]
impl std::os::windows::io::AsRawSocket for SimTcpListener {
  fn as_raw_socket(&self) -> std::os::windows::io::RawSocket {
    dummy_listener().as_raw_socket()
  }
}

#[cfg(unix)]
impl std::os::unix::io::AsFd for SimTcpStream {
  fn as_fd(&self) -> std::os::unix::io::BorrowedFd<'_> {
    dummy_listener().as_fd()
  }
}

#[cfg(unix)]
impl std::os::unix::io::AsRawFd for SimTcpStream {
  fn as_raw_fd(&self) -> std::os::unix::io::RawFd {
    dummy_listener().as_raw_fd()
  }
}

#[cfg(windows)]
impl std::os::windows::io::AsSocket for SimTcpStream {
  fn as_socket(&self) -> std::os::windows::io::BorrowedSocket<'_> {
    dummy_listener().as_socket()
  }
}

#[cfg(windows)]
impl std::os::windows::io::AsRawSocket for SimTcpStream {
  fn as_raw_socket(&self) -> std::os::windows::io::RawSocket {
    dummy_listener().as_raw_socket()
  }
}

/// Simulated TCP listener implementing [`agnostic_net::TcpListener`].
pub struct SimTcpListener {
  id: u64,
  shared: Arc<Shared>,
}

impl fmt::Debug for SimTcpListener {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("SimTcpListener")
      .field("id", &self.id)
      .finish_non_exhaustive()
  }
}

impl TryFrom<std::net::TcpListener> for SimTcpListener {
  type Error = io::Error;

  fn try_from(_: std::net::TcpListener) -> io::Result<Self> {
    Err(io::Error::new(
      io::ErrorKind::Unsupported,
      "agnostic-sim: cannot wrap a real std::net::TcpListener",
    ))
  }
}

impl Drop for SimTcpListener {
  fn drop(&mut self) {
    let wakers = self.shared.with(|st| {
      let mut wakers = Vec::new();
      let remove = if let Some(ln) = st.net.tcp_listeners.get_mut(&self.id) {
        ln.ref_count = ln.ref_count.saturating_sub(1);
        if ln.ref_count == 0 {
          ln.closed = true;
          ln.accept_waiters.wake_all(&mut wakers);
          true
        } else {
          false
        }
      } else {
        false
      };
      if remove && let Some(ln) = st.net.tcp_listeners.remove(&self.id) {
        if st.net.tcp_bind_index.get(&(ln.host_id, ln.addr)) == Some(&self.id) {
          st.net.tcp_bind_index.remove(&(ln.host_id, ln.addr));
        }
        for pending in ln.queue {
          if let Some(s) = st.net.tcp_streams.get_mut(&pending.stream_id) {
            s.ends[1].handles = 0;
            s.ends[1].linger = Some(Duration::ZERO);
          }
          let_go(st, pending.stream_id, 1, LetGo::Drop, &mut wakers);
        }
      }
      wakers
    });
    wake_all(wakers);
  }
}

/// Incoming stream returned by [`TcpListener::incoming`] for [`SimTcpListener`].
pub struct SimIncoming<'a> {
  listener: &'a SimTcpListener,
}

impl fmt::Debug for SimIncoming<'_> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("SimIncoming").finish_non_exhaustive()
  }
}

impl Stream for SimIncoming<'_> {
  type Item = io::Result<SimTcpStream>;

  fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    match poll_accept_id(&self.listener.shared, self.listener.id, cx, None) {
      Poll::Ready(Ok((stream, _))) => Poll::Ready(Some(Ok(stream))),
      Poll::Ready(Err(e)) => Poll::Ready(Some(Err(e))),
      Poll::Pending => Poll::Pending,
    }
  }
}

struct OwnedSimIncoming {
  listener: SimTcpListener,
}

impl Stream for OwnedSimIncoming {
  type Item = io::Result<SimTcpStream>;

  fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
    match poll_accept_id(&self.listener.shared, self.listener.id, cx, None) {
      Poll::Ready(Ok((stream, _))) => Poll::Ready(Some(Ok(stream))),
      Poll::Ready(Err(e)) => Poll::Ready(Some(Err(e))),
      Poll::Pending => Poll::Pending,
    }
  }
}

fn poll_accept_id(
  shared: &Arc<Shared>,
  id: u64,
  cx: &mut Context<'_>,
  waiter_token: Option<&mut Option<u64>>,
) -> Poll<io::Result<(SimTcpStream, SocketAddr)>> {
  let (res, old_waker) = shared.with(|st| {
    if !st.net.tcp_listeners.contains_key(&id) {
      return (
        Poll::Ready(Err(io::Error::new(
          io::ErrorKind::InvalidInput,
          "listener closed",
        ))),
        None,
      );
    }
    let pending = st
      .net
      .tcp_listeners
      .get_mut(&id)
      .and_then(|ln| ln.queue.pop_front());
    if let Some(pending) = pending {
      let old = waiter_token.and_then(|slot| slot.take()).and_then(|tok| {
        st.net
          .tcp_listeners
          .get_mut(&id)
          .and_then(|ln| ln.accept_waiters.remove(tok))
      });
      st.digest.feed(b'a', pending.stream_id);
      st.note(Note::NetAccept(pending.stream_id));
      st.trace("tcp_accept");
      return (
        Poll::Ready(Ok((
          SimTcpStream {
            stream: pending.stream_id,
            side: 1,
            shared: shared.clone(),
            closed_handle: false,
          },
          pending.peer_addr,
        ))),
        old,
      );
    }
    let tok = waiter_token.map(|slot| *slot.get_or_insert_with(|| st.next_id()));
    let ln = st.net.tcp_listeners.get_mut(&id).unwrap();
    let old = match tok {
      Some(t) => ln.accept_waiters.insert(t, cx.waker().clone()),
      None => ln.accept_waiters.set_slot(cx.waker().clone()),
    };
    (Poll::Pending, old)
  });
  drop(old_waker);
  res
}

impl TcpListener for SimTcpListener {
  type Runtime = SimRuntime;
  type Stream = SimTcpStream;
  type Incoming<'a> = SimIncoming<'a>;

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
          let Some(ephemeral) = st.net.alloc_tcp_ephemeral(host_id, candidate.ip()) else {
            return Err(io::Error::new(
              io::ErrorKind::AddrNotAvailable,
              "no ephemeral ports available",
            ));
          };
          st.net.release_tcp_addr(host_id, ephemeral);
          ephemeral
        } else {
          if st.net.tcp_addr_conflicts(host_id, candidate) {
            return Err(io::Error::new(
              io::ErrorKind::AddrInUse,
              format!("address already in use: {candidate}"),
            ));
          }
          candidate
        };
        let id = st.next_id();
        st.net.tcp_bind_index.insert((host_id, actual_addr), id);
        st.net.tcp_listeners.insert(
          id,
          ListenerState {
            host_id,
            addr: actual_addr,
            ttl: 64,
            only_v6: false,
            ref_count: 1,
            closed: false,
            backlog: DEFAULT_BACKLOG,
            queue: VecDeque::new(),
            accept_waiters: Waiters::default(),
          },
        );
        NetState::digest_addr(&mut st.digest, b'l', actual_addr);
        st.trace("tcp_bind");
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

  async fn accept(&self) -> io::Result<(Self::Stream, SocketAddr)> {
    struct AcceptGuard {
      shared: Arc<Shared>,
      id: u64,
      token: Option<u64>,
    }
    impl Drop for AcceptGuard {
      fn drop(&mut self) {
        if let Some(tok) = self.token.take() {
          let old = self.shared.with(|st| {
            st.net
              .tcp_listeners
              .get_mut(&self.id)
              .and_then(|ln| ln.accept_waiters.remove(tok))
          });
          drop(old);
        }
      }
    }
    let mut guard = AcceptGuard {
      shared: self.shared.clone(),
      id: self.id,
      token: None,
    };
    poll_fn(|cx| poll_accept_id(&guard.shared, guard.id, cx, Some(&mut guard.token))).await
  }

  fn incoming(&self) -> Self::Incoming<'_> {
    SimIncoming { listener: self }
  }

  fn into_incoming(self) -> impl Stream<Item = io::Result<Self::Stream>> + Send {
    OwnedSimIncoming { listener: self }
  }

  fn local_addr(&self) -> io::Result<SocketAddr> {
    self.shared.with(|st| {
      st.net
        .tcp_listeners
        .get(&self.id)
        .map(|ln| ln.addr)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "listener closed"))
    })
  }

  fn set_ttl(&self, ttl: u32) -> io::Result<()> {
    self.shared.with(|st| {
      let ln = st
        .net
        .tcp_listeners
        .get_mut(&self.id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "listener closed"))?;
      ln.ttl = ttl;
      Ok(())
    })
  }

  fn ttl(&self) -> io::Result<u32> {
    self.shared.with(|st| {
      st.net
        .tcp_listeners
        .get(&self.id)
        .map(|ln| ln.ttl)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "listener closed"))
    })
  }

  fn try_clone(&self) -> io::Result<Self> {
    self.shared.with(|st| {
      let ln = st
        .net
        .tcp_listeners
        .get_mut(&self.id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "listener closed"))?;
      ln.ref_count += 1;
      Ok(Self {
        id: self.id,
        shared: self.shared.clone(),
      })
    })
  }
}

/// Error returned when [`SimTcpStream::reunite`] is given halves from different streams.
#[derive(Debug)]
pub struct SimReuniteError {
  read: SimOwnedReadHalf,
  write: SimOwnedWriteHalf,
}

impl fmt::Display for SimReuniteError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("tried to reunite halves that are not from the same SimTcpStream")
  }
}

impl core::error::Error for SimReuniteError {}

impl ReuniteError<SimTcpStream> for SimReuniteError {
  fn into_components(self) -> (SimOwnedReadHalf, SimOwnedWriteHalf) {
    (self.read, self.write)
  }
}

/// Simulated TCP stream implementing [`agnostic_net::TcpStream`], both `futures_util::io` and
/// `tokio::io` async read/write traits.
pub struct SimTcpStream {
  stream: u64,
  side: usize,
  shared: Arc<Shared>,
  closed_handle: bool,
}

impl fmt::Debug for SimTcpStream {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("SimTcpStream")
      .field("stream", &self.stream)
      .field("side", &self.side)
      .finish_non_exhaustive()
  }
}

impl TryFrom<std::net::TcpStream> for SimTcpStream {
  type Error = io::Error;

  fn try_from(_: std::net::TcpStream) -> io::Result<Self> {
    Err(io::Error::new(
      io::ErrorKind::Unsupported,
      "agnostic-sim: cannot wrap a real std::net::TcpStream",
    ))
  }
}

impl Drop for SimTcpStream {
  fn drop(&mut self) {
    if self.closed_handle {
      return;
    }
    let wakers = self.shared.with(|st| {
      let mut wakers = Vec::new();
      release_handle_locked(st, self.stream, self.side, &mut wakers);
      wakers
    });
    wake_all(wakers);
  }
}

/// Owned read half of a [`SimTcpStream`].
pub struct SimOwnedReadHalf {
  stream: u64,
  side: usize,
  shared: Arc<Shared>,
  reunited: bool,
}

impl fmt::Debug for SimOwnedReadHalf {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("SimOwnedReadHalf")
      .field("stream", &self.stream)
      .field("side", &self.side)
      .finish_non_exhaustive()
  }
}

impl Drop for SimOwnedReadHalf {
  fn drop(&mut self) {
    if self.reunited {
      return;
    }
    // Dropping the read half alone does nothing while the write half stays alive.
    let wakers = self.shared.with(|st| {
      let mut wakers = Vec::new();
      release_handle_locked(st, self.stream, self.side, &mut wakers);
      wakers
    });
    wake_all(wakers);
  }
}

/// Owned write half of a [`SimTcpStream`].
pub struct SimOwnedWriteHalf {
  stream: u64,
  side: usize,
  shared: Arc<Shared>,
  reunited: bool,
  forgotten: bool,
}

impl fmt::Debug for SimOwnedWriteHalf {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("SimOwnedWriteHalf")
      .field("stream", &self.stream)
      .field("side", &self.side)
      .finish_non_exhaustive()
  }
}

impl Drop for SimOwnedWriteHalf {
  fn drop(&mut self) {
    if self.reunited {
      return;
    }
    let wakers = self.shared.with(|st| {
      let mut wakers = Vec::new();
      if !self.forgotten {
        shutdown_locked(st, self.stream, self.side, Shutdown::Write, &mut wakers);
      }
      release_handle_locked(st, self.stream, self.side, &mut wakers);
      wakers
    });
    wake_all(wakers);
  }
}

impl futures_util::AsyncRead for SimTcpStream {
  fn poll_read(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut [u8],
  ) -> Poll<io::Result<usize>> {
    poll_read_id(&self.shared, self.stream, self.side, cx, buf, false, None)
  }
}

impl futures_util::AsyncWrite for SimTcpStream {
  fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
    poll_write_id(&self.shared, self.stream, self.side, cx, buf)
  }

  fn poll_write_vectored(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    bufs: &[io::IoSlice<'_>],
  ) -> Poll<io::Result<usize>> {
    poll_write_vectored_id(&self.shared, self.stream, self.side, cx, bufs)
  }

  fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    Poll::Ready(Ok(()))
  }

  fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    let wakers = self.shared.with(|st| {
      let mut wakers = Vec::new();
      shutdown_locked(st, self.stream, self.side, Shutdown::Write, &mut wakers);
      wakers
    });
    wake_all(wakers);
    Poll::Ready(Ok(()))
  }
}

impl ::tokio::io::AsyncRead for SimTcpStream {
  fn poll_read(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut ::tokio::io::ReadBuf<'_>,
  ) -> Poll<io::Result<()>> {
    let unfilled = buf.initialize_unfilled();
    match poll_read_id(
      &self.shared,
      self.stream,
      self.side,
      cx,
      unfilled,
      false,
      None,
    ) {
      Poll::Ready(Ok(n)) => {
        buf.advance(n);
        Poll::Ready(Ok(()))
      }
      Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
      Poll::Pending => Poll::Pending,
    }
  }
}

impl ::tokio::io::AsyncWrite for SimTcpStream {
  fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
    poll_write_id(&self.shared, self.stream, self.side, cx, buf)
  }

  fn poll_write_vectored(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    bufs: &[io::IoSlice<'_>],
  ) -> Poll<io::Result<usize>> {
    poll_write_vectored_id(&self.shared, self.stream, self.side, cx, bufs)
  }

  fn is_write_vectored(&self) -> bool {
    true
  }

  fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    Poll::Ready(Ok(()))
  }

  fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    let wakers = self.shared.with(|st| {
      let mut wakers = Vec::new();
      shutdown_locked(st, self.stream, self.side, Shutdown::Write, &mut wakers);
      wakers
    });
    wake_all(wakers);
    Poll::Ready(Ok(()))
  }
}

impl futures_util::AsyncRead for SimOwnedReadHalf {
  fn poll_read(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut [u8],
  ) -> Poll<io::Result<usize>> {
    poll_read_id(&self.shared, self.stream, self.side, cx, buf, false, None)
  }
}

impl ::tokio::io::AsyncRead for SimOwnedReadHalf {
  fn poll_read(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut ::tokio::io::ReadBuf<'_>,
  ) -> Poll<io::Result<()>> {
    let unfilled = buf.initialize_unfilled();
    match poll_read_id(
      &self.shared,
      self.stream,
      self.side,
      cx,
      unfilled,
      false,
      None,
    ) {
      Poll::Ready(Ok(n)) => {
        buf.advance(n);
        Poll::Ready(Ok(()))
      }
      Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
      Poll::Pending => Poll::Pending,
    }
  }
}

impl futures_util::AsyncWrite for SimOwnedWriteHalf {
  fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
    poll_write_id(&self.shared, self.stream, self.side, cx, buf)
  }

  fn poll_write_vectored(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    bufs: &[io::IoSlice<'_>],
  ) -> Poll<io::Result<usize>> {
    poll_write_vectored_id(&self.shared, self.stream, self.side, cx, bufs)
  }

  fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    Poll::Ready(Ok(()))
  }

  fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    let wakers = self.shared.with(|st| {
      let mut wakers = Vec::new();
      shutdown_locked(st, self.stream, self.side, Shutdown::Write, &mut wakers);
      wakers
    });
    wake_all(wakers);
    Poll::Ready(Ok(()))
  }
}

impl ::tokio::io::AsyncWrite for SimOwnedWriteHalf {
  fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
    poll_write_id(&self.shared, self.stream, self.side, cx, buf)
  }

  fn poll_write_vectored(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    bufs: &[io::IoSlice<'_>],
  ) -> Poll<io::Result<usize>> {
    poll_write_vectored_id(&self.shared, self.stream, self.side, cx, bufs)
  }

  fn is_write_vectored(&self) -> bool {
    true
  }

  fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    Poll::Ready(Ok(()))
  }

  fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    let wakers = self.shared.with(|st| {
      let mut wakers = Vec::new();
      shutdown_locked(st, self.stream, self.side, Shutdown::Write, &mut wakers);
      wakers
    });
    wake_all(wakers);
    Poll::Ready(Ok(()))
  }
}

impl OwnedReadHalf for SimOwnedReadHalf {
  type Runtime = SimRuntime;

  fn local_addr(&self) -> io::Result<SocketAddr> {
    end_local_addr(&self.shared, self.stream, self.side)
  }

  fn peer_addr(&self) -> io::Result<SocketAddr> {
    end_peer_addr(&self.shared, self.stream, self.side)
  }

  async fn peek(&mut self, buf: &mut [u8]) -> io::Result<usize> {
    poll_fn(|cx| poll_read_id(&self.shared, self.stream, self.side, cx, buf, true, None)).await
  }
}

impl OwnedWriteHalf for SimOwnedWriteHalf {
  type Runtime = SimRuntime;

  fn forget(mut self) {
    self.forgotten = true;
  }

  fn is_write_vectored(&self) -> bool {
    true
  }

  fn local_addr(&self) -> io::Result<SocketAddr> {
    end_local_addr(&self.shared, self.stream, self.side)
  }

  fn peer_addr(&self) -> io::Result<SocketAddr> {
    end_peer_addr(&self.shared, self.stream, self.side)
  }
}

impl TcpStream for SimTcpStream {
  type Runtime = SimRuntime;
  type OwnedReadHalf = SimOwnedReadHalf;
  type OwnedWriteHalf = SimOwnedWriteHalf;
  type ReuniteError = SimReuniteError;

  async fn connect<A: ToSocketAddrs<Self::Runtime>>(addr: A) -> io::Result<Self> {
    let addrs = addr.to_socket_addrs().await?;
    let shared = current().shared.clone();
    let mut last_err = None;
    for target in addrs {
      match connect_one(&shared, target).await {
        Ok(stream) => return Ok(stream),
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

  async fn connect_timeout(addr: &SocketAddr, timeout: Duration) -> io::Result<Self> {
    match SimRuntime::timeout(timeout, Self::connect(addr)).await {
      Ok(res) => res,
      Err(err) => Err(err.into()),
    }
  }

  async fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
    struct PeekGuard {
      shared: Arc<Shared>,
      stream: u64,
      other: usize,
      token: Option<u64>,
    }
    impl Drop for PeekGuard {
      fn drop(&mut self) {
        if let Some(tok) = self.token.take() {
          let old = self.shared.with(|st| {
            st.net
              .tcp_streams
              .get_mut(&self.stream)
              .and_then(|s| s.lines[self.other].read_waiters.remove(tok))
          });
          drop(old);
        }
      }
    }
    let mut guard = PeekGuard {
      shared: self.shared.clone(),
      stream: self.stream,
      other: 1 - self.side,
      token: None,
    };
    poll_fn(|cx| {
      poll_read_id(
        &guard.shared,
        guard.stream,
        self.side,
        cx,
        buf,
        true,
        Some(&mut guard.token),
      )
    })
    .await
  }

  fn local_addr(&self) -> io::Result<SocketAddr> {
    end_local_addr(&self.shared, self.stream, self.side)
  }

  fn peer_addr(&self) -> io::Result<SocketAddr> {
    end_peer_addr(&self.shared, self.stream, self.side)
  }

  fn set_ttl(&self, ttl: u32) -> io::Result<()> {
    self.shared.with(|st| {
      let end = live_end_mut(st, self.stream, self.side)?;
      end.ttl = ttl;
      Ok(())
    })
  }

  fn ttl(&self) -> io::Result<u32> {
    self
      .shared
      .with(|st| Ok(live_end(st, self.stream, self.side)?.ttl))
  }

  fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
    self.shared.with(|st| {
      let end = live_end_mut(st, self.stream, self.side)?;
      end.nodelay = nodelay;
      Ok(())
    })
  }

  fn nodelay(&self) -> io::Result<bool> {
    self
      .shared
      .with(|st| Ok(live_end(st, self.stream, self.side)?.nodelay))
  }

  fn is_write_vectored(&self) -> bool {
    true
  }

  fn into_split(mut self) -> (Self::OwnedReadHalf, Self::OwnedWriteHalf) {
    self.closed_handle = true;
    self.shared.with(|st| {
      if let Some(s) = st.net.tcp_streams.get_mut(&self.stream) {
        s.ends[self.side].handles += 1;
      }
    });
    (
      SimOwnedReadHalf {
        stream: self.stream,
        side: self.side,
        shared: self.shared.clone(),
        reunited: false,
      },
      SimOwnedWriteHalf {
        stream: self.stream,
        side: self.side,
        shared: self.shared.clone(),
        reunited: false,
        forgotten: false,
      },
    )
  }

  fn shutdown(&self, how: Shutdown) -> io::Result<()> {
    let wakers = self.shared.with(|st| {
      let mut wakers = Vec::new();
      let _ = live_end(st, self.stream, self.side)?;
      shutdown_locked(st, self.stream, self.side, how, &mut wakers);
      Ok::<_, io::Error>(wakers)
    })?;
    wake_all(wakers);
    Ok(())
  }

  fn try_clone(&self) -> io::Result<Self> {
    self.shared.with(|st| {
      let end = live_end_mut(st, self.stream, self.side)?;
      end.handles += 1;
      Ok(Self {
        stream: self.stream,
        side: self.side,
        shared: self.shared.clone(),
        closed_handle: false,
      })
    })
  }

  fn only_v6(&self) -> io::Result<bool> {
    self
      .shared
      .with(|st| Ok(live_end(st, self.stream, self.side)?.only_v6))
  }

  fn linger(&self) -> io::Result<Option<Duration>> {
    self
      .shared
      .with(|st| Ok(live_end(st, self.stream, self.side)?.linger))
  }

  fn set_linger(&self, duration: Option<Duration>) -> io::Result<()> {
    self.shared.with(|st| {
      let end = live_end_mut(st, self.stream, self.side)?;
      end.linger = duration;
      Ok(())
    })
  }

  fn reunite(
    mut read: Self::OwnedReadHalf,
    mut write: Self::OwnedWriteHalf,
  ) -> Result<Self, Self::ReuniteError> {
    if read.stream != write.stream
      || read.side != write.side
      || !Arc::ptr_eq(&read.shared, &write.shared)
    {
      return Err(SimReuniteError { read, write });
    }
    let stream = read.stream;
    let side = read.side;
    let shared = read.shared.clone();
    read.reunited = true;
    write.reunited = true;
    shared.with(|st| {
      if let Some(s) = st.net.tcp_streams.get_mut(&stream) {
        s.ends[side].handles = s.ends[side].handles.saturating_sub(1);
      }
    });
    Ok(Self {
      stream,
      side,
      shared,
      closed_handle: false,
    })
  }
}

fn live_end(st: &State, stream: u64, side: usize) -> io::Result<&End> {
  st.net
    .tcp_streams
    .get(&stream)
    .map(|s| &s.ends[side])
    .filter(|e| !matches!(e.is, Is::Gone | Is::Forgotten))
    .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "stream closed"))
}

fn live_end_mut(st: &mut State, stream: u64, side: usize) -> io::Result<&mut End> {
  st.net
    .tcp_streams
    .get_mut(&stream)
    .map(|s| &mut s.ends[side])
    .filter(|e| !matches!(e.is, Is::Gone | Is::Forgotten))
    .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "stream closed"))
}

fn end_local_addr(shared: &Shared, stream: u64, side: usize) -> io::Result<SocketAddr> {
  shared.with(|st| Ok(live_end(st, stream, side)?.address))
}

fn end_peer_addr(shared: &Shared, stream: u64, side: usize) -> io::Result<SocketAddr> {
  shared.with(|st| Ok(live_end(st, stream, side)?.peer_address))
}

async fn connect_one(shared: &Arc<Shared>, raw_target: SocketAddr) -> io::Result<SimTcpStream> {
  let client_host_id = current_host_id();
  let attempt_id = shared.with(|st| {
    if !host_is_alive(st, client_host_id) {
      return Err(io::Error::new(
        io::ErrorKind::BrokenPipe,
        "host is not alive",
      ));
    }
    let dst_host = route_host(st, client_host_id, raw_target);
    let target = if raw_target.ip().is_unspecified() {
      NetState::canonical_target(raw_target)
    } else {
      raw_target
    };
    let local_ip = if dst_host == Some(client_host_id) && target.ip().is_loopback() {
      NetState::default_local_ip(target)
    } else if client_host_id != SCENARIO_HOST {
      host_default_ip(st, client_host_id, target.is_ipv6())
    } else {
      NetState::default_local_ip(target)
    };
    let Some(client_addr) = st.net.alloc_tcp_ephemeral(client_host_id, local_ip) else {
      return Err(io::Error::new(
        io::ErrorKind::AddrNotAvailable,
        "no ephemeral ports available",
      ));
    };
    let attempt_id = st.next_id();
    st.net.tcp_connects.insert(
      attempt_id,
      ConnectOutcome {
        result: None,
        waker: None,
      },
    );
    let is_cut = line_cut_for_connect(st, client_host_id, client_addr.ip(), dst_host, target.ip());
    let delay = if is_cut {
      st.net.draw_connect_timeout()
    } else {
      let dh = dst_host.unwrap_or(SCENARIO_HOST);
      let src_ip = host_plan_ip(st, client_host_id, client_addr.ip());
      let dst_ip = host_plan_ip(st, dh, target.ip());
      let plan_fwd = st.net.plan_for_hosts(client_host_id, src_ip, dh, dst_ip);
      let plan_rev = st.net.plan_for_hosts(dh, dst_ip, client_host_id, src_ip);
      st.net
        .draw_delay(&plan_fwd)
        .saturating_add(st.net.draw_delay(&plan_rev))
    };
    let at = st.now.saturating_add(delay);
    let key = (at, st.next_id());
    st.due.insert(
      key,
      Due::Net(NetEvent::TcpConnect {
        attempt_id,
        client_host_id,
        client_addr,
        target,
        retries_left: 3,
      }),
    );
    NetState::digest_addr(&mut st.digest, b'c', target);
    NetState::digest_time(&mut st.digest, b'r', delay);
    st.trace("tcp_connect");
    Ok(attempt_id)
  })?;

  struct ConnectGuard {
    attempt_id: u64,
    shared: Arc<Shared>,
    done: bool,
  }
  impl Drop for ConnectGuard {
    fn drop(&mut self) {
      if !self.done {
        let (old, wakers) = self.shared.with(|st| {
          let mut wakers = Vec::new();
          let old = st.net.tcp_connects.remove(&self.attempt_id);
          if let Some(ConnectOutcome {
            result: Some(Ok(stream_id)),
            ..
          }) = &old
          {
            if let Some(s) = st.net.tcp_streams.get_mut(stream_id) {
              s.ends[0].handles = s.ends[0].handles.saturating_sub(1);
            }
            let_go(st, *stream_id, 0, LetGo::Drop, &mut wakers);
          }
          (old, wakers)
        });
        drop(old);
        wake_all(wakers);
      }
    }
  }
  let mut guard = ConnectGuard {
    attempt_id,
    shared: shared.clone(),
    done: false,
  };

  let stream_id = poll_fn(|cx| {
    let (res, old_waker) = shared.with(|st| {
      let Some(entry) = st.net.tcp_connects.get_mut(&attempt_id) else {
        return (
          Poll::Ready(Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "connect aborted",
          ))),
          None,
        );
      };
      if let Some(outcome) = entry.result.take() {
        return (
          Poll::Ready(outcome.map_err(io::Error::from)),
          entry.waker.take(),
        );
      }
      let old = entry.waker.replace(cx.waker().clone());
      (Poll::Pending, old)
    });
    drop(old_waker);
    res
  })
  .await?;

  guard.done = true;
  let old = shared.with(|st| st.net.tcp_connects.remove(&attempt_id));
  drop(old);
  Ok(SimTcpStream {
    stream: stream_id,
    side: 0,
    shared: shared.clone(),
    closed_handle: false,
  })
}

fn poll_read_id(
  shared: &Arc<Shared>,
  stream: u64,
  side: usize,
  cx: &mut Context<'_>,
  buf: &mut [u8],
  peek: bool,
  waiter_token: Option<&mut Option<u64>>,
) -> Poll<io::Result<usize>> {
  let other = 1 - side;
  let (poll, wakers, old_waker, again) = shared.with(|st| {
    let mut wakers = Vec::new();
    let Some((reading, state, arrived_len, ended, local_host, local_ip, peer_host, peer_ip)) =
      st.net.tcp_streams.get(&stream).map(|s| {
        (
          s.ends[side].reading,
          s.ends[side].is,
          s.lines[other].arrived.len(),
          s.lines[other].ended,
          s.ends[side].host,
          s.ends[side].address.ip(),
          s.ends[other].host,
          s.ends[other].address.ip(),
        )
      })
    else {
      return (
        Poll::Ready(Err(io::Error::new(
          io::ErrorKind::NotConnected,
          "stream closed",
        ))),
        wakers,
        None,
        false,
      );
    };

    if matches!(state, Is::Gone | Is::Forgotten) {
      return (
        Poll::Ready(Err(io::Error::new(
          io::ErrorKind::NotConnected,
          "stream closed",
        ))),
        wakers,
        None,
        false,
      );
    }

    if !reading {
      return (Poll::Ready(Ok(0)), wakers, None, false);
    }

    if arrived_len == 0 {
      match state {
        Is::Reset { .. } => {
          return (
            Poll::Ready(Err(io::Error::new(
              io::ErrorKind::ConnectionReset,
              "connection reset by peer",
            ))),
            wakers,
            None,
            false,
          );
        }
        Is::TimedOut => {
          return (
            Poll::Ready(Err(io::Error::new(
              io::ErrorKind::TimedOut,
              "connection timed out",
            ))),
            wakers,
            None,
            false,
          );
        }
        Is::Open => {}
        Is::Gone | Is::Forgotten => unreachable!(),
      }
    }

    if arrived_len > 0 {
      let src_ip = host_plan_ip(st, peer_host, peer_ip);
      let dst_ip = host_plan_ip(st, local_host, local_ip);
      let plan_rev = st.net.plan_for_hosts(peer_host, src_ip, local_host, dst_ip);
      if plan_rev.cuts && !peek && st.net.link_rng.below(4) == 0 {
        st.count(Fault::TcpReadCutPending);
        return (Poll::Pending, wakers, None, true);
      }

      if buf.is_empty() {
        return (Poll::Ready(Ok(0)), wakers, None, false);
      }

      let max_want = buf.len().min(arrived_len);
      let mut want = max_want;
      if plan_rev.cuts && !peek && max_want > 1 {
        want = 1 + (st.net.link_rng.below(max_want as u64) as usize);
        if want < max_want {
          st.count(Fault::TcpShortRead);
        }
      }

      let ln = &mut st.net.tcp_streams.get_mut(&stream).unwrap().lines[other];
      if peek {
        for (dst, &src) in buf[..want].iter_mut().zip(ln.arrived.iter().take(want)) {
          *dst = src;
        }
      } else {
        for dst in &mut buf[..want] {
          *dst = ln.arrived.pop_front().unwrap();
        }
        if let Some(w) = ln.write_waker.take() {
          wakers.push(w);
        }
        st.digest.feed(b'R', want as u64);
      }
      return (Poll::Ready(Ok(want)), wakers, None, false);
    }

    if ended {
      return (Poll::Ready(Ok(0)), wakers, None, false);
    }

    let tok = waiter_token.map(|slot| *slot.get_or_insert_with(|| st.next_id()));
    let ln = &mut st.net.tcp_streams.get_mut(&stream).unwrap().lines[other];
    let old = match tok {
      Some(t) => ln.read_waiters.insert(t, cx.waker().clone()),
      None => ln.read_waiters.set_slot(cx.waker().clone()),
    };
    (Poll::Pending, wakers, old, false)
  });
  drop(old_waker);
  wake_all(wakers);
  if again {
    cx.waker().wake_by_ref();
  }
  poll
}

fn poll_write_vectored_id(
  shared: &Arc<Shared>,
  stream: u64,
  side: usize,
  cx: &mut Context<'_>,
  bufs: &[io::IoSlice<'_>],
) -> Poll<io::Result<usize>> {
  let total: usize = bufs.iter().map(|b| b.len()).sum();
  if total == 0 {
    return poll_write_id(shared, stream, side, cx, &[]);
  }
  let mut joined = Vec::with_capacity(total);
  for b in bufs {
    joined.extend_from_slice(b);
  }
  poll_write_id(shared, stream, side, cx, &joined)
}

fn poll_write_id(
  shared: &Arc<Shared>,
  stream: u64,
  side: usize,
  cx: &mut Context<'_>,
  buf: &[u8],
) -> Poll<io::Result<usize>> {
  let (poll, wakers, old_waker, again) = shared.with(|st| {
    let wakers = Vec::new();
    let Some(s) = st.net.tcp_streams.get_mut(&stream) else {
      return (
        Poll::Ready(Err(io::Error::new(
          io::ErrorKind::NotConnected,
          "stream closed",
        ))),
        wakers,
        None,
        false,
      );
    };

    match s.ends[side].is {
      Is::Reset { told } => {
        let kind = if told {
          io::ErrorKind::BrokenPipe
        } else {
          s.ends[side].is = Is::Reset { told: true };
          io::ErrorKind::ConnectionReset
        };
        return (Poll::Ready(Err(io::Error::from(kind))), wakers, None, false);
      }
      Is::TimedOut => {
        return (
          Poll::Ready(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "connection timed out",
          ))),
          wakers,
          None,
          false,
        );
      }
      Is::Gone | Is::Forgotten => {
        return (
          Poll::Ready(Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "stream closed",
          ))),
          wakers,
          None,
          false,
        );
      }
      Is::Open => {}
    }

    if !s.ends[side].writing {
      return (
        Poll::Ready(Err(io::Error::new(
          io::ErrorKind::BrokenPipe,
          "write half closed",
        ))),
        wakers,
        None,
        false,
      );
    }

    if buf.is_empty() {
      return (Poll::Ready(Ok(0)), wakers, None, false);
    }

    let local_host = s.ends[side].host;
    let local_ip = s.ends[side].address.ip();
    let peer_host = s.ends[1 - side].host;
    let peer_ip = s.ends[1 - side].address.ip();
    let src_plan_ip = host_plan_ip(st, local_host, local_ip);
    let dst_plan_ip = host_plan_ip(st, peer_host, peer_ip);
    let plan = st
      .net
      .plan_for_hosts(local_host, src_plan_ip, peer_host, dst_plan_ip);
    let room = line_room(
      &st.net.tcp_streams.get(&stream).unwrap().lines[side],
      plan.buffer,
    );
    if room == 0 {
      let old = st.net.tcp_streams.get_mut(&stream).unwrap().lines[side]
        .write_waker
        .replace(cx.waker().clone());
      return (Poll::Pending, wakers, old, false);
    }

    if plan.cuts && st.net.link_rng.below(4) == 0 {
      st.count(Fault::TcpWriteCutPending);
      return (Poll::Pending, wakers, None, true);
    }

    let max_take = buf.len().min(room);
    let mut take = max_take;
    if plan.cuts && max_take > 1 {
      take = 1 + (st.net.link_rng.below(max_take as u64) as usize);
      if take < max_take {
        st.count(Fault::TcpShortWrite);
      }
    }

    let piece = buf[..take].to_vec();
    st.digest.feed(b'W', stream);
    st.digest.feed(b'w', side as u64);
    st.digest.feed(b'l', take as u64);
    st.digest.bytes(&piece);

    // Mid-stream spurious reset from the link plan goes through `send` on one line or both.
    if plan.resets_ppm > 0 && st.net.link_rng.below(1_000_000) < u64::from(plan.resets_ppm) {
      let which = st.net.link_rng.below(3);
      let mut sent_any = false;
      if which == 0 || which == 2 {
        sent_any |= send(st, stream, side, What::Reset);
      }
      if which == 1 || which == 2 {
        sent_any |= send(st, stream, 1 - side, What::Reset);
      }
      if sent_any {
        st.count(Fault::TcpLinkReset);
      }
      return (Poll::Ready(Ok(take)), wakers, None, false);
    }

    let _ = send(st, stream, side, What::Octets(piece));
    (Poll::Ready(Ok(take)), wakers, None, false)
  });
  drop(old_waker);
  wake_all(wakers);
  if again {
    cx.waker().wake_by_ref();
  }
  poll
}

/// How an application or host lets go of one end of a TCP stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LetGo {
  /// Normal drop of the last handle (or dropped completed `connect` / listener queue).
  Drop,
  /// Process killed via `Host::kill`.
  Kill,
  /// Sudden power loss via `Host::cut_power`.
  Power,
}

fn line_room(line: &Line, cap: usize) -> usize {
  let under_way: usize = line
    .under_way
    .iter()
    .map(|p| match &p.what {
      What::Octets(b) => b.len(),
      What::End | What::Reset => 0,
    })
    .sum();
  cap.saturating_sub(under_way.saturating_add(line.arrived.len()))
}

fn cancel_due(st: &mut State, key: Option<(Duration, u64)>) {
  if let Some(k) = key {
    let _ = st.due.remove(&k);
  }
}

fn maybe_gc_stream(st: &mut State, stream_id: u64) {
  let should_remove = st.net.tcp_streams.get(&stream_id).is_some_and(|s| {
    s.ends[0].handles == 0
      && s.ends[1].handles == 0
      && s.ends[0].is != Is::Open
      && s.ends[1].is != Is::Open
      && s.lines[0].under_way.is_empty()
      && s.lines[1].under_way.is_empty()
  });
  if should_remove && let Some(s) = st.net.tcp_streams.remove(&stream_id) {
    for line in s.lines {
      cancel_due(st, line.arrive_key);
      cancel_due(st, line.give_up_key);
    }
  }
}

fn line_cut_for_connect(
  st: &State,
  src_host: u64,
  src_ip: IpAddr,
  dst_host: Option<u64>,
  dst_ip: IpAddr,
) -> bool {
  let Some(dh) = dst_host else {
    return true;
  };
  if host_is_dark(st, dh) {
    return true;
  }
  let s_ip = host_plan_ip(st, src_host, src_ip);
  let d_ip = host_plan_ip(st, dh, dst_ip);
  st.net.plan_for_hosts(src_host, s_ip, dh, d_ip).down
    || st.net.plan_for_hosts(dh, d_ip, src_host, s_ip).down
}

/// 1. Whether `line` of `stream_id` is currently cut (either direction down, destination dark,
/// or destination parted by `rebind`).
pub(crate) fn cut(st: &State, stream_id: u64, line: usize) -> bool {
  let Some(s) = st.net.tcp_streams.get(&stream_id) else {
    return true;
  };
  let src = &s.ends[line];
  let dst = &s.ends[1 - line];
  if dst.rebound {
    return true;
  }
  line_cut_for_connect(
    st,
    src.host,
    src.address.ip(),
    Some(dst.host),
    dst.address.ip(),
  )
}

/// 2. Enqueues `what` onto `lines[line]` of `stream_id`. Returns `true` if the piece entered the
/// line, or `false` if a `Reset` met a cut line and was dropped.
pub(crate) fn send(st: &mut State, stream_id: u64, line: usize, what: What) -> bool {
  if !st.net.tcp_streams.contains_key(&stream_id) {
    return false;
  }
  if cut(st, stream_id, line) {
    if matches!(what, What::Reset) {
      return false;
    }
    let now = st.now;
    let schedule_timeout = {
      let s = st.net.tcp_streams.get_mut(&stream_id).unwrap();
      let ln = &mut s.lines[line];
      ln.under_way.push_back(Piece { what, due: None });
      if ln.stuck_since.is_none() {
        ln.stuck_since = Some(now);
        Some((now, ln.give_up_after))
      } else {
        None
      }
    };
    if let Some((since, after)) = schedule_timeout {
      let key = (now.saturating_add(after), st.next_id());
      st.due.insert(
        key,
        Due::Net(NetEvent::TcpGiveUp {
          stream: stream_id,
          line,
          since,
        }),
      );
      if let Some(s) = st.net.tcp_streams.get_mut(&stream_id) {
        s.lines[line].give_up_key = Some(key);
      }
    }
    return true;
  }

  let (src_host, src_ip, dst_host, dst_ip, mut busy, last_arrival) = {
    let s = st.net.tcp_streams.get(&stream_id).unwrap();
    (
      s.ends[line].host,
      s.ends[line].address.ip(),
      s.ends[1 - line].host,
      s.ends[1 - line].address.ip(),
      s.lines[line].busy_until,
      s.lines[line].last_arrival,
    )
  };
  let wire_len = match &what {
    What::Octets(b) => b.len(),
    What::End | What::Reset => 0,
  };
  let s_ip = host_plan_ip(st, src_host, src_ip);
  let d_ip = host_plan_ip(st, dst_host, dst_ip);
  let plan = st.net.plan_for_hosts(src_host, s_ip, dst_host, d_ip);
  let now = st.now;
  let arrival = st
    .net
    .draw_tcp_flight(&plan, now, wire_len, &mut busy, &mut st.faults)
    .max(last_arrival);

  let schedule_first = {
    let s = st.net.tcp_streams.get_mut(&stream_id).unwrap();
    let ln = &mut s.lines[line];
    ln.busy_until = busy;
    ln.last_arrival = arrival;
    ln.under_way.push_back(Piece {
      what,
      due: Some(arrival),
    });
    ln.arrive_key.is_none()
  };
  if schedule_first {
    let key = (arrival, st.next_id());
    st.due.insert(
      key,
      Due::Net(NetEvent::TcpArrive {
        stream: stream_id,
        line,
      }),
    );
    if let Some(s) = st.net.tcp_streams.get_mut(&stream_id) {
      s.lines[line].arrive_key = Some(key);
    }
  }
  true
}

/// 3. Delivers the first piece on `lines[line]` of `stream_id`.
pub(crate) fn arrive(st: &mut State, stream_id: u64, line: usize, wakers: &mut Vec<Waker>) {
  if !st.net.tcp_streams.contains_key(&stream_id) {
    return;
  }
  if let Some(s) = st.net.tcp_streams.get_mut(&stream_id) {
    s.lines[line].arrive_key = None;
    if s.lines[line].under_way.is_empty() {
      maybe_gc_stream(st, stream_id);
      return;
    }
  }

  if cut(st, stream_id, line) {
    let now = st.now;
    let schedule_timeout = {
      let s = st.net.tcp_streams.get_mut(&stream_id).unwrap();
      let ln = &mut s.lines[line];
      ln.under_way.retain(|p| !matches!(p.what, What::Reset));
      for p in &mut ln.under_way {
        p.due = None;
      }
      if !ln.under_way.is_empty() && ln.stuck_since.is_none() {
        ln.stuck_since = Some(now);
        Some((now, ln.give_up_after))
      } else {
        None
      }
    };
    if let Some((since, after)) = schedule_timeout {
      let key = (now.saturating_add(after), st.next_id());
      st.due.insert(
        key,
        Due::Net(NetEvent::TcpGiveUp {
          stream: stream_id,
          line,
          since,
        }),
      );
      if let Some(s) = st.net.tcp_streams.get_mut(&stream_id) {
        s.lines[line].give_up_key = Some(key);
      }
    }
    maybe_gc_stream(st, stream_id);
    return;
  }

  let (piece, next_due) = {
    let s = st.net.tcp_streams.get_mut(&stream_id).unwrap();
    let ln = &mut s.lines[line];
    let Some(piece) = ln.under_way.pop_front() else {
      return;
    };
    let next_due = ln.under_way.front().and_then(|p| p.due);
    (piece, next_due)
  };
  st.digest.feed(b'v', stream_id);
  st.digest.feed(b'V', line as u64);
  if let Some(due) = next_due {
    let at = due.max(st.now);
    let key = (at, st.next_id());
    st.due.insert(
      key,
      Due::Net(NetEvent::TcpArrive {
        stream: stream_id,
        line,
      }),
    );
    if let Some(s) = st.net.tcp_streams.get_mut(&stream_id) {
      s.lines[line].arrive_key = Some(key);
    }
  }

  let dst = 1 - line;
  let (src_rebound, src_host, src_ip, dst_host, dst_ip, dst_state) = {
    let s = st.net.tcp_streams.get(&stream_id).unwrap();
    (
      s.ends[line].rebound,
      s.ends[line].host,
      s.ends[line].address.ip(),
      s.ends[dst].host,
      s.ends[dst].address.ip(),
      s.ends[dst].is,
    )
  };
  if src_rebound {
    // Rebound sender's packet reaches peer from an unknown address: peer ignores it on its own
    // stream and answers directly with a reset back to the sender's new NAT mapping.
    if matches!(piece.what, What::Octets(_))
      && let Some(s) = st.net.tcp_streams.get_mut(&stream_id)
      && let Some(w) = s.lines[line].write_waker.take()
    {
      wakers.push(w);
    }
    if !matches!(piece.what, What::Reset) && !host_is_dark(st, dst_host) {
      let d_ip = host_plan_ip(st, dst_host, dst_ip);
      let s_ip = host_plan_ip(st, src_host, src_ip);
      let plan_rev = st.net.plan_for_hosts(dst_host, d_ip, src_host, s_ip);
      if !plan_rev.down {
        let at = st.now.saturating_add(st.net.draw_delay(&plan_rev));
        let key = (at, st.next_id());
        st.due.insert(
          key,
          Due::Net(NetEvent::TcpRebindReset {
            stream: stream_id,
            end: line,
          }),
        );
      }
    }
    maybe_gc_stream(st, stream_id);
    return;
  }
  match dst_state {
    Is::Open => match piece.what {
      What::Octets(bytes) => {
        let s = st.net.tcp_streams.get_mut(&stream_id).unwrap();
        if s.ends[dst].reading {
          s.lines[line].arrived.extend(bytes);
          s.lines[line].read_waiters.wake_all(wakers);
        } else {
          // Behind `shutdown(Read)`, arriving octets are discarded as if read without a reset.
          if let Some(w) = s.lines[line].write_waker.take() {
            wakers.push(w);
          }
        }
      }
      What::End => {
        let s = st.net.tcp_streams.get_mut(&stream_id).unwrap();
        s.lines[line].ended = true;
        s.lines[line].read_waiters.wake_all(wakers);
      }
      What::Reset => {
        let discard = st.net.rst_discards_unread;
        let (dst_arrive_key, dst_give_up_key) = {
          let s = st.net.tcp_streams.get_mut(&stream_id).unwrap();
          s.ends[dst].is = Is::Reset { told: false };
          if discard {
            s.lines[line].arrived.clear();
          }
          s.lines[line].read_waiters.wake_all(wakers);
          s.lines[dst].under_way.clear();
          s.lines[dst].stuck_since = None;
          if let Some(w) = s.lines[dst].write_waker.take() {
            wakers.push(w);
          }
          (
            s.lines[dst].arrive_key.take(),
            s.lines[dst].give_up_key.take(),
          )
        };
        cancel_due(st, dst_arrive_key);
        cancel_due(st, dst_give_up_key);
      }
    },
    Is::Gone => match piece.what {
      What::Octets(_) => {
        if let Some(s) = st.net.tcp_streams.get_mut(&stream_id)
          && let Some(w) = s.lines[line].write_waker.take()
        {
          wakers.push(w);
        }
        let _ = send(st, stream_id, dst, What::Reset);
      }
      What::End | What::Reset => {}
    },
    Is::Reset { .. } | Is::TimedOut | Is::Forgotten => match piece.what {
      What::Octets(_) => {
        if let Some(s) = st.net.tcp_streams.get_mut(&stream_id)
          && let Some(w) = s.lines[line].write_waker.take()
        {
          wakers.push(w);
        }
        let _ = send(st, stream_id, dst, What::Reset);
      }
      What::End => {
        let _ = send(st, stream_id, dst, What::Reset);
      }
      What::Reset => {}
    },
  }

  maybe_gc_stream(st, stream_id);
}

/// 4. Called after every plan change, `heal`, and `Host::start`: resumes waiting pieces on lines
/// that are no longer cut and wakes any writer whose line now has room.
pub(crate) fn look_again(st: &mut State, wakers: &mut Vec<Waker>) {
  let ids: Vec<u64> = st.net.tcp_streams.keys().copied().collect();
  for stream_id in ids {
    for line in 0..2 {
      let has_untimed = st
        .net
        .tcp_streams
        .get(&stream_id)
        .is_some_and(|s| s.lines[line].under_way.iter().any(|p| p.due.is_none()));
      if has_untimed && !cut(st, stream_id, line) {
        let recovery = st.net.draw_recovery_delay();
        let now = st.now;
        let (give_up_key, schedule_at) = {
          let s = st.net.tcp_streams.get_mut(&stream_id).unwrap();
          let ln = &mut s.lines[line];
          ln.stuck_since = None;
          let gkey = ln.give_up_key.take();
          let t = now.saturating_add(recovery).max(ln.last_arrival);
          for p in &mut ln.under_way {
            if p.due.is_none() {
              p.due = Some(t);
            }
          }
          ln.last_arrival = ln.last_arrival.max(t);
          let sched = if ln.arrive_key.is_none() {
            ln.under_way.front().and_then(|p| p.due)
          } else {
            None
          };
          (gkey, sched)
        };
        cancel_due(st, give_up_key);
        if let Some(at) = schedule_at {
          let key = (at.max(now), st.next_id());
          st.due.insert(
            key,
            Due::Net(NetEvent::TcpArrive {
              stream: stream_id,
              line,
            }),
          );
          if let Some(s) = st.net.tcp_streams.get_mut(&stream_id) {
            s.lines[line].arrive_key = Some(key);
          }
        }
      }

      if let Some((src_host, src_ip, dst_host, dst_ip)) =
        st.net.tcp_streams.get(&stream_id).map(|s| {
          (
            s.ends[line].host,
            s.ends[line].address.ip(),
            s.ends[1 - line].host,
            s.ends[1 - line].address.ip(),
          )
        })
      {
        let s_ip = host_plan_ip(st, src_host, src_ip);
        let d_ip = host_plan_ip(st, dst_host, dst_ip);
        let plan = st.net.plan_for_hosts(src_host, s_ip, dst_host, d_ip);
        if let Some(s) = st.net.tcp_streams.get_mut(&stream_id)
          && line_room(&s.lines[line], plan.buffer) > 0
          && let Some(w) = s.lines[line].write_waker.take()
        {
          wakers.push(w);
        }
      }
    }
  }
}

/// 5. Write-timeout event: if `stuck_since` still matches `since`, clears `under_way` and marks
/// the writing end `TimedOut`.
pub(crate) fn give_up(
  st: &mut State,
  stream_id: u64,
  line: usize,
  since: Duration,
  wakers: &mut Vec<Waker>,
) {
  let matches = st
    .net
    .tcp_streams
    .get(&stream_id)
    .is_some_and(|s| s.lines[line].stuck_since == Some(since));
  if !matches {
    return;
  }

  let (arrive_key, give_up_key) = {
    let s = st.net.tcp_streams.get_mut(&stream_id).unwrap();
    let ln = &mut s.lines[line];
    ln.stuck_since = None;
    ln.under_way.clear();
    let akey = ln.arrive_key.take();
    let gkey = ln.give_up_key.take();
    if s.ends[line].is == Is::Open {
      s.ends[line].is = Is::TimedOut;
      s.ends[line].writing = false;
      if let Some(w) = s.lines[line].write_waker.take() {
        wakers.push(w);
      }
      s.lines[1 - line].read_waiters.wake_all(wakers);
    }
    (akey, gkey)
  };
  cancel_due(st, arrive_key);
  cancel_due(st, give_up_key);
  st.count(Fault::TcpWriteTimedOut);
  maybe_gc_stream(st, stream_id);
}

/// 6. Releases one end of `stream_id` due to handle drop, host kill, or power loss.
pub(crate) fn let_go(
  st: &mut State,
  stream_id: u64,
  end: usize,
  how: LetGo,
  wakers: &mut Vec<Waker>,
) {
  let Some((host, addr, was_state, was_writing, linger, unread)) =
    st.net.tcp_streams.get(&stream_id).map(|s| {
      let e = &s.ends[end];
      (
        e.host,
        e.address,
        e.is,
        e.writing,
        e.linger,
        !s.lines[1 - end].arrived.is_empty(),
      )
    })
  else {
    return;
  };
  if matches!(was_state, Is::Gone | Is::Forgotten) {
    return;
  }
  if how == LetGo::Drop && host_is_silent(st, host) {
    return;
  }

  st.net.release_tcp_addr(host, addr);
  let other = 1 - end;
  {
    let s = st.net.tcp_streams.get_mut(&stream_id).unwrap();
    s.ends[end].handles = 0;
    s.ends[end].reading = false;
    s.ends[end].writing = false;
    s.lines[other].read_waiters.wake_all(wakers);
    if let Some(w) = s.lines[end].write_waker.take() {
      wakers.push(w);
    }
    if !s.lines[other].arrived.is_empty() {
      s.lines[other].arrived.clear();
      if let Some(w) = s.lines[other].write_waker.take() {
        wakers.push(w);
      }
    }
  }

  match how {
    LetGo::Power => {
      let give_up_key = {
        let s = st.net.tcp_streams.get_mut(&stream_id).unwrap();
        let ln = &mut s.lines[end];
        ln.under_way.retain(|p| p.due.is_some());
        ln.stuck_since = None;
        s.ends[end].is = Is::Forgotten;
        ln.give_up_key.take()
      };
      cancel_due(st, give_up_key);
    }
    LetGo::Drop | LetGo::Kill => {
      let force_reset = unread || linger == Some(Duration::ZERO);
      if force_reset {
        let give_up_key = {
          let s = st.net.tcp_streams.get_mut(&stream_id).unwrap();
          let ln = &mut s.lines[end];
          ln.under_way.retain(|p| p.due.is_some());
          ln.stuck_since = None;
          ln.give_up_key.take()
        };
        cancel_due(st, give_up_key);
        if was_state == Is::Open && send(st, stream_id, end, What::Reset) {
          st.count(Fault::TcpDropSentReset);
        }
      } else if was_state == Is::Open && was_writing {
        let _ = send(st, stream_id, end, What::End);
      }
      if let Some(s) = st.net.tcp_streams.get_mut(&stream_id) {
        s.ends[end].is = Is::Gone;
      }
    }
  }

  maybe_gc_stream(st, stream_id);
}

fn shutdown_locked(
  st: &mut State,
  stream_id: u64,
  side: usize,
  how: Shutdown,
  wakers: &mut Vec<Waker>,
) {
  let Some((host, state)) = st
    .net
    .tcp_streams
    .get(&stream_id)
    .map(|s| (s.ends[side].host, s.ends[side].is))
  else {
    return;
  };
  if host_is_silent(st, host) || matches!(state, Is::Gone | Is::Forgotten) {
    return;
  }

  let send_end = {
    let s = st.net.tcp_streams.get_mut(&stream_id).unwrap();
    if matches!(how, Shutdown::Read | Shutdown::Both) {
      s.ends[side].reading = false;
      s.lines[1 - side].read_waiters.wake_all(wakers);
    }
    if matches!(how, Shutdown::Write | Shutdown::Both) && s.ends[side].writing {
      s.ends[side].writing = false;
      if let Some(w) = s.lines[side].write_waker.take() {
        wakers.push(w);
      }
      s.ends[side].is == Is::Open
    } else {
      false
    }
  };
  if send_end {
    let _ = send(st, stream_id, side, What::End);
  }
}

fn release_handle_locked(st: &mut State, stream_id: u64, side: usize, wakers: &mut Vec<Waker>) {
  let Some(host) = st
    .net
    .tcp_streams
    .get(&stream_id)
    .map(|s| s.ends[side].host)
  else {
    return;
  };
  if host_is_silent(st, host) {
    return;
  }
  let last = if let Some(s) = st.net.tcp_streams.get_mut(&stream_id) {
    s.ends[side].handles = s.ends[side].handles.saturating_sub(1);
    s.ends[side].handles == 0
  } else {
    false
  };
  if last {
    let_go(st, stream_id, side, LetGo::Drop, wakers);
  }
}

pub(crate) fn handle_tcp_rebind_reset(
  st: &mut State,
  stream_id: u64,
  end: usize,
  wakers: &mut Vec<Waker>,
) {
  let discard = st.net.rst_discards_unread;
  let keys = if let Some(s) = st.net.tcp_streams.get_mut(&stream_id)
    && s.ends[end].is == Is::Open
  {
    let other = 1 - end;
    s.ends[end].is = Is::Reset { told: false };
    if discard {
      s.lines[other].arrived.clear();
    }
    s.lines[other].read_waiters.wake_all(wakers);
    s.lines[end].under_way.clear();
    s.lines[end].stuck_since = None;
    if let Some(w) = s.lines[end].write_waker.take() {
      wakers.push(w);
    }
    Some((
      s.lines[end].arrive_key.take(),
      s.lines[end].give_up_key.take(),
    ))
  } else {
    None
  };
  if let Some((akey, gkey)) = keys {
    cancel_due(st, akey);
    cancel_due(st, gkey);
  }
  maybe_gc_stream(st, stream_id);
}

pub(crate) fn handle_tcp_connect(
  st: &mut State,
  attempt_id: u64,
  client_host_id: u64,
  client_addr: SocketAddr,
  target: SocketAddr,
  retries_left: u8,
  wakers: &mut Vec<Waker>,
) {
  if !st.net.tcp_connects.contains_key(&attempt_id) || !host_is_alive(st, client_host_id) {
    st.net.release_tcp_addr(client_host_id, client_addr);
    return;
  }

  let dst_host = route_host(st, client_host_id, target);
  if line_cut_for_connect(st, client_host_id, client_addr.ip(), dst_host, target.ip()) {
    st.net.release_tcp_addr(client_host_id, client_addr);
    st.count(Fault::TcpConnectTimedOut);
    if let Some(entry) = st.net.tcp_connects.get_mut(&attempt_id) {
      entry.result = Some(Err(io::ErrorKind::TimedOut));
      if let Some(w) = entry.waker.take() {
        wakers.push(w);
      }
    }
    return;
  }
  let server_host_id = dst_host.unwrap();
  let internal_target = to_internal_addr(st, server_host_id, target);

  let Some(listener_id) = st.net.find_tcp_listener(server_host_id, internal_target) else {
    st.net.release_tcp_addr(client_host_id, client_addr);
    st.count(Fault::TcpConnectRefused);
    if let Some(entry) = st.net.tcp_connects.get_mut(&attempt_id) {
      entry.result = Some(Err(io::ErrorKind::ConnectionRefused));
      if let Some(w) = entry.waker.take() {
        wakers.push(w);
      }
    }
    return;
  };

  let queue_full = st
    .net
    .tcp_listeners
    .get(&listener_id)
    .is_some_and(|ln| ln.queue.len() >= ln.backlog);
  if queue_full {
    if retries_left > 0 {
      let backoff_secs = match retries_left {
        3 => 1,
        2 => 3,
        _ => 7,
      };
      st.count(Fault::TcpConnectBacklogRetry);
      let at = st.now.saturating_add(Duration::from_secs(backoff_secs));
      let key = (at, st.next_id());
      st.due.insert(
        key,
        Due::Net(NetEvent::TcpConnect {
          attempt_id,
          client_host_id,
          client_addr,
          target,
          retries_left: retries_left - 1,
        }),
      );
      return;
    }
    st.net.release_tcp_addr(client_host_id, client_addr);
    st.count(Fault::TcpConnectTimedOut);
    if let Some(entry) = st.net.tcp_connects.get_mut(&attempt_id) {
      entry.result = Some(Err(io::ErrorKind::TimedOut));
      if let Some(w) = entry.waker.take() {
        wakers.push(w);
      }
    }
    return;
  }

  let stream_id = st.next_id();
  let give_up_0 = st.net.draw_down_timeout();
  let give_up_1 = st.net.draw_down_timeout();
  let now = st.now;
  let only_v6 = target.is_ipv6();
  let peer_from_client = external_from_addr(
    st,
    client_host_id,
    Some(server_host_id),
    client_addr,
    target,
  );

  let new_end = |host, address, peer_address| End {
    host,
    address,
    peer_address,
    handles: 1,
    writing: true,
    reading: true,
    is: Is::Open,
    rebound: false,
    ttl: 64,
    nodelay: false,
    linger: None,
    only_v6,
  };
  let new_line = |give_up_after| Line {
    under_way: VecDeque::new(),
    arrived: VecDeque::new(),
    ended: false,
    busy_until: now,
    last_arrival: now,
    stuck_since: None,
    give_up_after,
    arrive_key: None,
    give_up_key: None,
    read_waiters: Waiters::default(),
    write_waker: None,
  };

  st.net.tcp_streams.insert(
    stream_id,
    StreamState {
      ends: [
        new_end(client_host_id, client_addr, target),
        new_end(server_host_id, internal_target, peer_from_client),
      ],
      lines: [new_line(give_up_0), new_line(give_up_1)],
    },
  );

  if let Some(ln) = st.net.tcp_listeners.get_mut(&listener_id) {
    ln.queue.push_back(PendingAccept {
      stream_id,
      peer_addr: peer_from_client,
    });
    ln.accept_waiters.wake_all(wakers);
  }

  if let Some(entry) = st.net.tcp_connects.get_mut(&attempt_id) {
    entry.result = Some(Ok(stream_id));
    if let Some(w) = entry.waker.take() {
      wakers.push(w);
    }
  }
}

pub(crate) fn wake_all(wakers: Vec<Waker>) {
  for w in wakers {
    w.wake();
  }
}
