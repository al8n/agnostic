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
  host::{current_host_id, host_default_ip, host_is_silent, host_unreachable, resolve_bind_addr},
  net::{
    ConnectOutcome, DEFAULT_BACKLOG, End, Is, Line, ListenerState, NetEvent, NetState,
    PendingAccept, Piece, StreamState, What, dummy_listener,
  },
  runtime::SimRuntime,
  world::{Due, Note, SCENARIO_HOST, Shared, State, current},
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
          if let Some(w) = ln.accept_waker.take() {
            wakers.push(w);
          }
          true
        } else {
          false
        }
      } else {
        false
      };
      if remove && let Some(ln) = st.net.tcp_listeners.remove(&self.id) {
        if st.net.tcp_bind_index.get(&ln.addr) == Some(&self.id) {
          st.net.tcp_bind_index.remove(&ln.addr);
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
    match poll_accept_id(&self.listener.shared, self.listener.id, cx) {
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
    match poll_accept_id(&self.listener.shared, self.listener.id, cx) {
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
) -> Poll<io::Result<(SimTcpStream, SocketAddr)>> {
  let (res, old_waker) = shared.with(|st| {
    let Some(ln) = st.net.tcp_listeners.get_mut(&id) else {
      return (
        Poll::Ready(Err(io::Error::new(
          io::ErrorKind::InvalidInput,
          "listener closed",
        ))),
        None,
      );
    };
    if let Some(pending) = ln.queue.pop_front() {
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
        None,
      );
    }
    let old = ln.accept_waker.replace(cx.waker().clone());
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
        let candidate = resolve_bind_addr(st, host_id, raw_candidate)?;
        let actual_addr = if candidate.port() == 0 {
          let Some(ephemeral) = st.net.alloc_tcp_ephemeral(candidate.ip()) else {
            return Err(io::Error::new(
              io::ErrorKind::AddrNotAvailable,
              "no ephemeral ports available",
            ));
          };
          st.net.release_tcp_addr(ephemeral);
          ephemeral
        } else {
          if st.net.tcp_addr_conflicts(candidate) {
            return Err(io::Error::new(
              io::ErrorKind::AddrInUse,
              format!("address already in use: {candidate}"),
            ));
          }
          candidate
        };
        let id = st.next_id();
        st.net.tcp_bind_index.insert(actual_addr, id);
        st.net.tcp_listeners.insert(
          id,
          ListenerState {
            host_id,
            addr: actual_addr,
            ttl: 64,
            ref_count: 1,
            closed: false,
            backlog: DEFAULT_BACKLOG,
            queue: VecDeque::new(),
            accept_waker: None,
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
    poll_fn(|cx| poll_accept_id(&self.shared, self.id, cx)).await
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
    poll_read_id(&self.shared, self.stream, self.side, cx, buf, false)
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
    match poll_read_id(&self.shared, self.stream, self.side, cx, unfilled, false) {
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
    poll_read_id(&self.shared, self.stream, self.side, cx, buf, false)
  }
}

impl ::tokio::io::AsyncRead for SimOwnedReadHalf {
  fn poll_read(
    self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut ::tokio::io::ReadBuf<'_>,
  ) -> Poll<io::Result<()>> {
    let unfilled = buf.initialize_unfilled();
    match poll_read_id(&self.shared, self.stream, self.side, cx, unfilled, false) {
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
    poll_fn(|cx| poll_read_id(&self.shared, self.stream, self.side, cx, buf, true)).await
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
    poll_fn(|cx| poll_read_id(&self.shared, self.stream, self.side, cx, buf, true)).await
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
  shared.with(|st| {
    let s = st
      .net
      .tcp_streams
      .get(&stream)
      .filter(|s| !matches!(s.ends[side].is, Is::Gone | Is::Forgotten))
      .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "stream closed"))?;
    Ok(s.ends[1 - side].address)
  })
}

async fn connect_one(shared: &Arc<Shared>, raw_target: SocketAddr) -> io::Result<SimTcpStream> {
  let client_host_id = current_host_id();
  let attempt_id = shared.with(|st| {
    let target = if raw_target.ip().is_unspecified() && client_host_id != SCENARIO_HOST {
      SocketAddr::new(
        host_default_ip(st, client_host_id, raw_target.is_ipv6()),
        raw_target.port(),
      )
    } else {
      NetState::canonical_target(raw_target)
    };
    let local_ip = if client_host_id != SCENARIO_HOST {
      host_default_ip(st, client_host_id, target.is_ipv6())
    } else {
      NetState::default_local_ip(target)
    };
    let Some(client_addr) = st.net.alloc_tcp_ephemeral(local_ip) else {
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
    let plan_fwd = st.net.plan_for(client_addr.ip(), target.ip());
    let plan_rev = st.net.plan_for(target.ip(), client_addr.ip());
    let target_dark = host_unreachable(st, target.ip());
    let delay = if plan_fwd.down || plan_rev.down || target_dark {
      st.count("connect timed out (link down)");
      st.net.draw_connect_timeout()
    } else {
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
        let old = self
          .shared
          .with(|st| st.net.tcp_connects.remove(&self.attempt_id));
        drop(old);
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
    id: stream_id,
    shared: shared.clone(),
    closed_handle: false,
  })
}

fn poll_read_id(
  shared: &Arc<Shared>,
  id: u64,
  cx: &mut Context<'_>,
  buf: &mut [u8],
  peek: bool,
) -> Poll<io::Result<usize>> {
  let (poll, wakers, old_waker) = shared.with(|st| {
    let mut wakers = Vec::new();
    let Some((read_open, peer_reset, timed_out, peer_fin, read_len, local_ip, peer_ip, peer_id)) =
      st.net.tcp_endpoints.get(&id).map(|ep| {
        (
          ep.read_open,
          ep.peer_reset,
          ep.timed_out,
          ep.peer_fin,
          ep.read_buf.len(),
          ep.local_addr.ip(),
          ep.peer_addr.ip(),
          ep.peer_id,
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
      );
    };

    if !read_open {
      return (Poll::Ready(Ok(0)), wakers, None);
    }

    if peer_reset && (read_len == 0 || st.net.rst_discards_unread) {
      if st.net.rst_discards_unread
        && let Some(ep) = st.net.tcp_endpoints.get_mut(&id)
      {
        ep.read_buf.clear();
      }
      return (
        Poll::Ready(Err(io::Error::new(
          io::ErrorKind::ConnectionReset,
          "connection reset by peer",
        ))),
        wakers,
        None,
      );
    }

    if timed_out && read_len == 0 {
      return (
        Poll::Ready(Err(io::Error::new(
          io::ErrorKind::TimedOut,
          "connection timed out",
        ))),
        wakers,
        None,
      );
    }

    if read_len > 0 {
      let plan_rev = st.net.plan_for(peer_ip, local_ip);
      if plan_rev.cuts && !peek && st.net.link_rng.below(4) == 0 {
        st.count("tcp read cut (Pending)");
        cx.waker().wake_by_ref();
        return (Poll::Pending, wakers, None);
      }

      if buf.is_empty() {
        return (Poll::Ready(Ok(0)), wakers, None);
      }

      let mut want = buf.len().min(read_len);
      if plan_rev.cuts && !peek && want > 1 {
        want = 1 + (st.net.link_rng.below(want as u64) as usize);
        st.count("tcp short read");
      }

      let ep = st.net.tcp_endpoints.get_mut(&id).unwrap();
      if peek {
        for (dst, &src) in buf[..want].iter_mut().zip(ep.read_buf.iter().take(want)) {
          *dst = src;
        }
      } else {
        for dst in &mut buf[..want] {
          *dst = ep.read_buf.pop_front().unwrap();
        }
        if let Some(pid) = peer_id
          && let Some(peer) = st.net.tcp_endpoints.get_mut(&pid)
          && let Some(w) = peer.write_waker.take()
        {
          wakers.push(w);
        }
        st.digest.feed(b'R', want as u64);
      }
      return (Poll::Ready(Ok(want)), wakers, None);
    }

    if peer_fin {
      return (Poll::Ready(Ok(0)), wakers, None);
    }

    let old = st
      .net
      .tcp_endpoints
      .get_mut(&id)
      .unwrap()
      .read_waker
      .replace(cx.waker().clone());
    (Poll::Pending, wakers, old)
  });
  drop(old_waker);
  wake_all(wakers);
  poll
}

fn poll_write_vectored_id(
  shared: &Arc<Shared>,
  id: u64,
  cx: &mut Context<'_>,
  bufs: &[io::IoSlice<'_>],
) -> Poll<io::Result<usize>> {
  let total: usize = bufs.iter().map(|b| b.len()).sum();
  if total == 0 {
    return poll_write_id(shared, id, cx, &[]);
  }
  let mut joined = Vec::with_capacity(total);
  for b in bufs {
    joined.extend_from_slice(b);
  }
  poll_write_id(shared, id, cx, &joined)
}

fn poll_write_id(
  shared: &Arc<Shared>,
  id: u64,
  cx: &mut Context<'_>,
  buf: &[u8],
) -> Poll<io::Result<usize>> {
  let (poll, wakers, old_waker) = shared.with(|st| {
    let mut wakers = Vec::new();
    let Some(ep) = st.net.tcp_endpoints.get_mut(&id) else {
      return (
        Poll::Ready(Err(io::Error::new(
          io::ErrorKind::NotConnected,
          "stream closed",
        ))),
        wakers,
        None,
      );
    };

    if ep.peer_reset {
      let kind = if ep.reset_error_delivered {
        io::ErrorKind::BrokenPipe
      } else {
        ep.reset_error_delivered = true;
        io::ErrorKind::ConnectionReset
      };
      return (Poll::Ready(Err(io::Error::from(kind))), wakers, None);
    }

    if ep.timed_out {
      return (
        Poll::Ready(Err(io::Error::new(
          io::ErrorKind::TimedOut,
          "connection timed out",
        ))),
        wakers,
        None,
      );
    }

    if !ep.write_open {
      return (
        Poll::Ready(Err(io::Error::new(
          io::ErrorKind::BrokenPipe,
          "write half closed",
        ))),
        wakers,
        None,
      );
    }

    if buf.is_empty() {
      return (Poll::Ready(Ok(0)), wakers, None);
    }

    let local_ip = ep.local_addr.ip();
    let peer_ip = ep.peer_addr.ip();
    let peer_id = ep.peer_id;
    let in_flight = ep.in_flight_out;
    let plan = st.net.plan_for(local_ip, peer_ip);

    let peer_queued = peer_id
      .and_then(|pid| st.net.tcp_endpoints.get(&pid))
      .map_or(0, |p| p.read_buf.len());
    let avail = plan
      .buffer
      .saturating_sub(peer_queued.saturating_add(in_flight));
    if avail == 0 {
      let old = st
        .net
        .tcp_endpoints
        .get_mut(&id)
        .and_then(|e| e.write_waker.replace(cx.waker().clone()));
      return (Poll::Pending, wakers, old);
    }

    if plan.cuts && st.net.link_rng.below(4) == 0 {
      st.count("tcp write cut (Pending)");
      cx.waker().wake_by_ref();
      return (Poll::Pending, wakers, None);
    }

    let mut take = buf.len().min(avail);
    if plan.cuts && take > 1 {
      take = 1 + (st.net.link_rng.below(take as u64) as usize);
      st.count("tcp short write");
    }

    let piece = buf[..take].to_vec();
    st.digest.feed(b'W', take as u64);
    st.digest.bytes(&piece);

    // Mid-stream spurious reset from the link plan.
    if plan.resets_ppm > 0 && st.net.link_rng.below(1_000_000) < u64::from(plan.resets_ppm) {
      st.count("tcp link reset");
      let tell_both = st.net.link_rng.below(2) == 1;
      if let Some(pid) = peer_id {
        schedule_segment_locked(st, id, pid, TcpSegment::Reset, 0);
      }
      if tell_both {
        if let Some(e) = st.net.tcp_endpoints.get_mut(&id) {
          e.peer_reset = true;
          e.reset_error_delivered = true;
          if let Some(w) = e.read_waker.take() {
            wakers.push(w);
          }
        }
        return (
          Poll::Ready(Err(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "connection reset on link",
          ))),
          wakers,
          None,
        );
      }
      return (Poll::Ready(Ok(take)), wakers, None);
    }

    if let Some(pid) = peer_id {
      if plan.down {
        let now = st.now;
        let schedule_timeout = if let Some(e) = st.net.tcp_endpoints.get_mut(&id) {
          e.in_flight_out = e.in_flight_out.saturating_add(take);
          e.held_while_down.push(TcpSegment::Data(piece));
          if e.write_stuck_since.is_none() {
            e.write_stuck_since = Some(now);
            Some((now, e.down_timeout))
          } else {
            None
          }
        } else {
          None
        };
        if let Some((stuck_since, timeout)) = schedule_timeout {
          let key = (now.saturating_add(timeout), st.next_id());
          st.due.insert(
            key,
            Due::Net(NetEvent::TcpDownTimeout {
              endpoint_id: id,
              stuck_since,
            }),
          );
        }
      } else {
        if let Some(e) = st.net.tcp_endpoints.get_mut(&id) {
          e.in_flight_out = e.in_flight_out.saturating_add(take);
        }
        schedule_segment_locked(st, id, pid, TcpSegment::Data(piece), take);
      }
    } else {
      // Peer already gone: if the remote host is powered off (cut_power) or the link is down,
      // nobody answers; once it restarts (or on normal close), a reset arrives one RTT later.
      let peer_dark = host_unreachable(st, peer_ip);
      let plan_rev_down = st.net.plan_for(peer_ip, local_ip).down;
      if !peer_dark && !plan.down && !plan_rev_down {
        let rtt = st.net.draw_delay(&plan).saturating_mul(2);
        let at = st.now.saturating_add(rtt);
        let key = (at, st.next_id());
        st.due.insert(
          key,
          Due::Net(NetEvent::TcpDeliver {
            src_id: 0,
            dst_id: id,
            segment: TcpSegment::Reset,
            wire_len: 0,
          }),
        );
      }
    }

    (Poll::Ready(Ok(take)), wakers, None)
  });
  drop(old_waker);
  wake_all(wakers);
  poll
}

pub(crate) fn schedule_segment_locked(
  st: &mut State,
  src_id: u64,
  dst_id: u64,
  segment: TcpSegment,
  wire_len: usize,
) {
  let Some((local_ip, peer_ip, mut busy, last_arrival)) =
    st.net.tcp_endpoints.get(&src_id).map(|e| {
      (
        e.local_addr.ip(),
        e.peer_addr.ip(),
        e.send_busy_until,
        e.last_send_arrival,
      )
    })
  else {
    return;
  };
  let plan = st.net.plan_for(local_ip, peer_ip);
  let now = st.now;
  let arrival = st
    .net
    .draw_tcp_flight(&plan, now, wire_len, &mut busy, &mut st.faults)
    .max(last_arrival);
  if let Some(e) = st.net.tcp_endpoints.get_mut(&src_id) {
    e.send_busy_until = busy;
    e.last_send_arrival = arrival;
  }
  let key = (arrival, st.next_id());
  st.due.insert(
    key,
    Due::Net(NetEvent::TcpDeliver {
      src_id,
      dst_id,
      segment,
      wire_len,
    }),
  );
}

fn shutdown_locked(st: &mut State, id: u64, how: Shutdown, wakers: &mut Vec<Waker>) {
  let is_silent = st
    .net
    .tcp_endpoints
    .get(&id)
    .is_some_and(|e| host_is_silent(st, e.host_id));
  if is_silent {
    return;
  }
  let send_fin = if let Some(ep) = st.net.tcp_endpoints.get_mut(&id) {
    let mut fin_peer = None;
    if matches!(how, Shutdown::Read | Shutdown::Both) {
      ep.read_open = false;
      if let Some(w) = ep.read_waker.take() {
        wakers.push(w);
      }
    }
    if matches!(how, Shutdown::Write | Shutdown::Both) && ep.write_open {
      ep.write_open = false;
      fin_peer = ep.peer_id;
      if let Some(w) = ep.write_waker.take() {
        wakers.push(w);
      }
    }
    fin_peer
  } else {
    None
  };
  if let Some(pid) = send_fin {
    let plan_down = st
      .net
      .tcp_endpoints
      .get(&id)
      .is_some_and(|e| st.net.plan_for(e.local_addr.ip(), e.peer_addr.ip()).down);
    if plan_down {
      if let Some(e) = st.net.tcp_endpoints.get_mut(&id) {
        e.held_while_down.push(TcpSegment::Fin);
      }
    } else {
      schedule_segment_locked(st, id, pid, TcpSegment::Fin, 0);
    }
  }
}

fn release_endpoint_ref_locked(
  st: &mut State,
  id: u64,
  close_read: bool,
  close_write: bool,
  wakers: &mut Vec<Waker>,
) {
  let Some(host_id) = st.net.tcp_endpoints.get(&id).map(|ep| ep.host_id) else {
    return;
  };
  if host_is_silent(st, host_id) {
    return;
  }
  let should_remove = if let Some(ep) = st.net.tcp_endpoints.get_mut(&id) {
    if close_read {
      ep.read_refs = ep.read_refs.saturating_sub(1);
      if ep.read_refs == 0 {
        ep.read_open = false;
      }
    }
    ep.refs = ep.refs.saturating_sub(1);
    ep.refs == 0
  } else {
    false
  };
  if should_remove {
    let force_reset = st
      .net
      .tcp_endpoints
      .get(&id)
      .is_some_and(|ep| !ep.read_buf.is_empty() || ep.linger == Some(Duration::ZERO));
    if !force_reset && close_write {
      shutdown_locked(st, id, Shutdown::Write, wakers);
    }
    close_endpoint_locked(st, id, force_reset, wakers);
  }
}

pub(crate) fn close_endpoint_locked(
  st: &mut State,
  id: u64,
  force_reset: bool,
  wakers: &mut Vec<Waker>,
) {
  close_endpoint_mode_locked(st, id, force_reset, false, wakers);
}

pub(crate) fn close_endpoint_mode_locked(
  st: &mut State,
  id: u64,
  force_reset: bool,
  silent: bool,
  wakers: &mut Vec<Waker>,
) {
  let Some(mut ep) = st.net.tcp_endpoints.remove(&id) else {
    return;
  };
  st.net.release_tcp_addr(ep.local_addr);
  if let Some(w) = ep.read_waker.take() {
    wakers.push(w);
  }
  if let Some(w) = ep.write_waker.take() {
    wakers.push(w);
  }
  if let Some(pid) = ep.peer_id {
    if let Some(peer) = st.net.tcp_endpoints.get_mut(&pid)
      && peer.peer_id == Some(id)
    {
      peer.peer_id = None;
    }
    if silent {
      return;
    }
    let seg = if force_reset {
      st.count("tcp drop sent reset");
      TcpSegment::Reset
    } else if ep.write_open {
      TcpSegment::Fin
    } else {
      return;
    };
    let plan = st.net.plan_for(ep.local_addr.ip(), ep.peer_addr.ip());
    if !plan.down {
      let arrival = st
        .now
        .saturating_add(st.net.draw_delay(&plan))
        .max(ep.last_send_arrival);
      let key = (arrival, st.next_id());
      st.due.insert(
        key,
        Due::Net(NetEvent::TcpDeliver {
          src_id: id,
          dst_id: pid,
          segment: seg,
          wire_len: 0,
        }),
      );
    }
  }
}

/// Flushes segments queued while a link was down once a new plan brings it back up.
pub(crate) fn flush_down_segments_locked(st: &mut State, from: Option<IpAddr>, to: Option<IpAddr>) {
  let ids: Vec<u64> = st
    .net
    .tcp_endpoints
    .iter()
    .filter_map(|(&id, ep)| {
      if ep.held_while_down.is_empty() {
        return None;
      }
      if let (Some(f), Some(t)) = (from, to)
        && (ep.local_addr.ip() != f || ep.peer_addr.ip() != t)
      {
        return None;
      }
      let plan = st.net.plan_for(ep.local_addr.ip(), ep.peer_addr.ip());
      (!plan.down).then_some(id)
    })
    .collect();

  for id in ids {
    let (peer_id, segments) = {
      let Some(ep) = st.net.tcp_endpoints.get_mut(&id) else {
        continue;
      };
      ep.write_stuck_since = None;
      (ep.peer_id, std::mem::take(&mut ep.held_while_down))
    };
    let Some(pid) = peer_id else {
      continue;
    };
    let recovery = st.net.draw_recovery_delay();
    let now = st.now;
    let mut arrival = now.saturating_add(recovery);
    for seg in segments {
      let wire_len = match &seg {
        TcpSegment::Data(b) => b.len(),
        TcpSegment::Fin | TcpSegment::Reset => 0,
      };
      if let Some(ep) = st.net.tcp_endpoints.get_mut(&id) {
        arrival = arrival.max(ep.last_send_arrival);
        ep.last_send_arrival = arrival;
      }
      let key = (arrival, st.next_id());
      st.due.insert(
        key,
        Due::Net(NetEvent::TcpDeliver {
          src_id: id,
          dst_id: pid,
          segment: seg,
          wire_len,
        }),
      );
    }
  }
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
  if !st.net.tcp_connects.contains_key(&attempt_id) {
    st.net.release_tcp_addr(client_addr);
    return;
  }

  let plan_fwd = st.net.plan_for(client_addr.ip(), target.ip());
  let plan_rev = st.net.plan_for(target.ip(), client_addr.ip());
  let target_dark = host_unreachable(st, target.ip());
  if plan_fwd.down || plan_rev.down || target_dark {
    st.net.release_tcp_addr(client_addr);
    if let Some(entry) = st.net.tcp_connects.get_mut(&attempt_id) {
      entry.result = Some(Err(io::ErrorKind::TimedOut));
      if let Some(w) = entry.waker.take() {
        wakers.push(w);
      }
    }
    return;
  }

  let Some(listener_id) = st.net.find_tcp_listener(target) else {
    st.net.release_tcp_addr(client_addr);
    st.count("connect refused");
    if let Some(entry) = st.net.tcp_connects.get_mut(&attempt_id) {
      entry.result = Some(Err(io::ErrorKind::ConnectionRefused));
      if let Some(w) = entry.waker.take() {
        wakers.push(w);
      }
    }
    return;
  };

  let (queue_full, server_host_id) = st
    .net
    .tcp_listeners
    .get(&listener_id)
    .map_or((false, SCENARIO_HOST), |ln| {
      (ln.queue.len() >= ln.backlog, ln.host_id)
    });
  if queue_full {
    if retries_left > 0 {
      let backoff_secs = match retries_left {
        3 => 1,
        2 => 3,
        _ => 7,
      };
      st.count("connect backlog retry");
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
    st.net.release_tcp_addr(client_addr);
    if let Some(entry) = st.net.tcp_connects.get_mut(&attempt_id) {
      entry.result = Some(Err(io::ErrorKind::TimedOut));
      if let Some(w) = entry.waker.take() {
        wakers.push(w);
      }
    }
    return;
  }

  let client_id = st.next_id();
  let server_id = st.next_id();
  let down_timeout_c = st.net.draw_down_timeout();
  let down_timeout_s = st.net.draw_down_timeout();
  let now = st.now;
  let only_v6 = target.is_ipv6();

  st.net.tcp_endpoints.insert(
    client_id,
    Endpoint {
      id: client_id,
      host_id: client_host_id,
      peer_id: Some(server_id),
      local_addr: client_addr,
      peer_addr: target,
      refs: 1,
      read_refs: 1,
      read_open: true,
      write_open: true,
      peer_fin: false,
      peer_reset: false,
      reset_error_delivered: false,
      timed_out: false,
      read_buf: VecDeque::new(),
      in_flight_out: 0,
      write_stuck_since: None,
      down_timeout: down_timeout_c,
      send_busy_until: now,
      last_send_arrival: now,
      read_waker: None,
      write_waker: None,
      ttl: 64,
      nodelay: false,
      linger: None,
      only_v6,
      held_while_down: Vec::new(),
    },
  );
  st.net.tcp_endpoints.insert(
    server_id,
    Endpoint {
      id: server_id,
      host_id: server_host_id,
      peer_id: Some(client_id),
      local_addr: target,
      peer_addr: client_addr,
      refs: 1,
      read_refs: 1,
      read_open: true,
      write_open: true,
      peer_fin: false,
      peer_reset: false,
      reset_error_delivered: false,
      timed_out: false,
      read_buf: VecDeque::new(),
      in_flight_out: 0,
      write_stuck_since: None,
      down_timeout: down_timeout_s,
      send_busy_until: now,
      last_send_arrival: now,
      read_waker: None,
      write_waker: None,
      ttl: 64,
      nodelay: false,
      linger: None,
      only_v6,
      held_while_down: Vec::new(),
    },
  );

  if let Some(ln) = st.net.tcp_listeners.get_mut(&listener_id) {
    ln.queue.push_back(PendingAccept {
      server_stream_id: server_id,
      peer_addr: client_addr,
    });
    if let Some(w) = ln.accept_waker.take() {
      wakers.push(w);
    }
  }

  if let Some(entry) = st.net.tcp_connects.get_mut(&attempt_id) {
    entry.result = Some(Ok(client_id));
    if let Some(w) = entry.waker.take() {
      wakers.push(w);
    }
  }
}

pub(crate) fn handle_tcp_deliver(
  st: &mut State,
  src_id: u64,
  dst_id: u64,
  segment: TcpSegment,
  wire_len: usize,
  wakers: &mut Vec<Waker>,
) {
  if wire_len > 0
    && let Some(src) = st.net.tcp_endpoints.get_mut(&src_id)
  {
    src.in_flight_out = src.in_flight_out.saturating_sub(wire_len);
    if let Some(w) = src.write_waker.take() {
      wakers.push(w);
    }
  }

  let dst_missing_or_closed_read = match st.net.tcp_endpoints.get(&dst_id) {
    None => true,
    Some(dst) => !dst.read_open && matches!(segment, TcpSegment::Data(ref b) if !b.is_empty()),
  };

  if dst_missing_or_closed_read {
    if matches!(segment, TcpSegment::Data(ref b) if !b.is_empty())
      && src_id != 0
      && let Some((peer_ip, local_ip)) = st
        .net
        .tcp_endpoints
        .get(&src_id)
        .map(|s| (s.peer_addr.ip(), s.local_addr.ip()))
    {
      let plan_rev = st.net.plan_for(peer_ip, local_ip);
      if !host_unreachable(st, peer_ip) && !plan_rev.down {
        // Data arriving at a closed endpoint triggers a RST back to sender one way later.
        let delay = st.net.draw_delay(&plan_rev);
        let key = (st.now.saturating_add(delay), st.next_id());
        st.due.insert(
          key,
          Due::Net(NetEvent::TcpDeliver {
            src_id: dst_id,
            dst_id: src_id,
            segment: TcpSegment::Reset,
            wire_len: 0,
          }),
        );
      }
    }
    return;
  }

  let Some(dst) = st.net.tcp_endpoints.get_mut(&dst_id) else {
    return;
  };
  match segment {
    TcpSegment::Data(bytes) => {
      if dst.peer_reset {
        return;
      }
      dst.read_buf.extend(bytes);
      if let Some(w) = dst.read_waker.take() {
        wakers.push(w);
      }
    }
    TcpSegment::Fin => {
      dst.peer_fin = true;
      if let Some(w) = dst.read_waker.take() {
        wakers.push(w);
      }
    }
    TcpSegment::Reset => {
      dst.peer_reset = true;
      if let Some(w) = dst.read_waker.take() {
        wakers.push(w);
      }
      if let Some(w) = dst.write_waker.take() {
        wakers.push(w);
      }
    }
  }
}

pub(crate) fn handle_tcp_down_timeout(
  st: &mut State,
  endpoint_id: u64,
  stuck_since: Duration,
  wakers: &mut Vec<Waker>,
) {
  let Some((local_ip, peer_ip)) = st
    .net
    .tcp_endpoints
    .get(&endpoint_id)
    .filter(|ep| ep.write_stuck_since == Some(stuck_since))
    .map(|ep| (ep.local_addr.ip(), ep.peer_addr.ip()))
  else {
    return;
  };
  let plan = st.net.plan_for(local_ip, peer_ip);
  if !plan.down {
    return;
  }
  if let Some(ep) = st.net.tcp_endpoints.get_mut(&endpoint_id) {
    ep.timed_out = true;
    ep.held_while_down.clear();
    if let Some(w) = ep.write_waker.take() {
      wakers.push(w);
    }
    if let Some(w) = ep.read_waker.take() {
      wakers.push(w);
    }
  }
  st.count("tcp write timed out (link down)");
}

pub(crate) fn wake_all(wakers: Vec<Waker>) {
  for w in wakers {
    w.wake();
  }
}
