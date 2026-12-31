use std::{
  future::Future,
  io,
  net::{Ipv4Addr, SocketAddr},
  pin::Pin,
  task::{Context, Poll},
  time::Duration,
};

use agnostic_io::tokio_compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use agnostic_lite::{LocalRuntimeLite, RuntimeLite, tokio::TokioRuntime};
use futures_util::{AsyncReadExt, AsyncWriteExt};

use crate::{ReuniteError, TcpListener, TcpStream, ToSocketAddrs};

#[derive(Debug, Clone, Copy)]
struct LookupRuntime;

impl LocalRuntimeLite for LookupRuntime {
  type LocalSpawner = <TokioRuntime as LocalRuntimeLite>::LocalSpawner;
  type BlockingSpawner = <TokioRuntime as LocalRuntimeLite>::BlockingSpawner;
  type Instant = <TokioRuntime as LocalRuntimeLite>::Instant;
  type LocalInterval = <TokioRuntime as LocalRuntimeLite>::LocalInterval;
  type LocalSleep = <TokioRuntime as LocalRuntimeLite>::LocalSleep;
  type LocalDelay<F>
    = <TokioRuntime as LocalRuntimeLite>::LocalDelay<F>
  where
    F: Future;
  type LocalTimeout<F>
    = <TokioRuntime as LocalRuntimeLite>::LocalTimeout<F>
  where
    F: Future;

  fn new() -> Self {
    Self
  }

  fn name() -> &'static str {
    "lookup-test"
  }

  fn fqname() -> &'static str {
    "lookup-test"
  }

  fn block_on<F: Future>(f: F) -> F::Output {
    TokioRuntime::block_on(f)
  }

  fn lookup(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    if host == "example.invalid" {
      Ok(vec![SocketAddr::from((Ipv4Addr::LOCALHOST, port))])
    } else {
      Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("unknown host: {host}"),
      ))
    }
  }

  fn interval_local(interval: Duration) -> Self::LocalInterval {
    TokioRuntime::interval_local(interval)
  }

  fn interval_local_at(start: Self::Instant, period: Duration) -> Self::LocalInterval {
    TokioRuntime::interval_local_at(start, period)
  }

  fn sleep_local(duration: Duration) -> Self::LocalSleep {
    TokioRuntime::sleep_local(duration)
  }

  fn sleep_local_until(instant: Self::Instant) -> Self::LocalSleep {
    TokioRuntime::sleep_local_until(instant)
  }

  fn delay_local<F: Future>(duration: Duration, fut: F) -> Self::LocalDelay<F> {
    TokioRuntime::delay_local(duration, fut)
  }

  fn delay_local_at<F: Future>(deadline: Self::Instant, fut: F) -> Self::LocalDelay<F> {
    TokioRuntime::delay_local_at(deadline, fut)
  }

  fn timeout_local<F: Future>(duration: Duration, future: F) -> Self::LocalTimeout<F> {
    TokioRuntime::timeout_local(duration, future)
  }

  fn timeout_local_at<F: Future>(deadline: Self::Instant, future: F) -> Self::LocalTimeout<F> {
    TokioRuntime::timeout_local_at(deadline, future)
  }
}

impl RuntimeLite for LookupRuntime {
  type Spawner = <TokioRuntime as RuntimeLite>::Spawner;
  type AfterSpawner = <TokioRuntime as RuntimeLite>::AfterSpawner;
  type Interval = <TokioRuntime as RuntimeLite>::Interval;
  type Sleep = <TokioRuntime as RuntimeLite>::Sleep;
  type Delay<F>
    = <TokioRuntime as RuntimeLite>::Delay<F>
  where
    F: Future + Send;
  type Timeout<F>
    = <TokioRuntime as RuntimeLite>::Timeout<F>
  where
    F: Future + Send;

  fn yield_now() -> impl Future<Output = ()> + Send {
    TokioRuntime::yield_now()
  }

  fn interval(interval: Duration) -> Self::Interval {
    TokioRuntime::interval(interval)
  }

  fn interval_at(start: Self::Instant, period: Duration) -> Self::Interval {
    TokioRuntime::interval_at(start, period)
  }

  fn sleep(duration: Duration) -> Self::Sleep {
    TokioRuntime::sleep(duration)
  }

  fn sleep_until(instant: Self::Instant) -> Self::Sleep {
    TokioRuntime::sleep_until(instant)
  }

  fn delay<F: Future + Send>(duration: Duration, fut: F) -> Self::Delay<F> {
    TokioRuntime::delay(duration, fut)
  }

  fn delay_at<F: Future + Send>(deadline: Self::Instant, fut: F) -> Self::Delay<F> {
    TokioRuntime::delay_at(deadline, fut)
  }

  fn timeout<F: Future + Send>(duration: Duration, future: F) -> Self::Timeout<F> {
    TokioRuntime::timeout(duration, future)
  }

  fn timeout_at<F: Future + Send>(deadline: Self::Instant, future: F) -> Self::Timeout<F> {
    TokioRuntime::timeout_at(deadline, future)
  }
}

struct LookupTcpStream {
  stream: ::tokio::net::TcpStream,
}

impl TryFrom<std::net::TcpStream> for LookupTcpStream {
  type Error = io::Error;

  fn try_from(stream: std::net::TcpStream) -> io::Result<Self> {
    ::tokio::net::TcpStream::from_std(stream).map(|stream| Self { stream })
  }
}

impl_as!(LookupTcpStream.stream);

impl futures_util::AsyncRead for LookupTcpStream {
  fn poll_read(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut [u8],
  ) -> Poll<io::Result<usize>> {
    Pin::new(&mut (&mut self.stream).compat()).poll_read(cx, buf)
  }
}

impl futures_util::AsyncWrite for LookupTcpStream {
  fn poll_write(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &[u8],
  ) -> Poll<io::Result<usize>> {
    Pin::new(&mut (&mut self.stream).compat_write()).poll_write(cx, buf)
  }

  fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    Pin::new(&mut (&mut self.stream).compat_write()).poll_flush(cx)
  }

  fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    Pin::new(&mut (&mut self.stream).compat_write()).poll_close(cx)
  }
}

impl ::tokio::io::AsyncRead for LookupTcpStream {
  fn poll_read(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut ::tokio::io::ReadBuf<'_>,
  ) -> Poll<io::Result<()>> {
    Pin::new(&mut self.stream).poll_read(cx, buf)
  }
}

impl ::tokio::io::AsyncWrite for LookupTcpStream {
  fn poll_write(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &[u8],
  ) -> Poll<io::Result<usize>> {
    Pin::new(&mut self.stream).poll_write(cx, buf)
  }

  fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    Pin::new(&mut self.stream).poll_flush(cx)
  }

  fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    Pin::new(&mut self.stream).poll_shutdown(cx)
  }
}

#[derive(Debug)]
struct LookupReuniteError;

impl core::fmt::Display for LookupReuniteError {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    f.write_str("lookup reunite error")
  }
}

impl core::error::Error for LookupReuniteError {}

impl ReuniteError<LookupTcpStream> for LookupReuniteError {
  fn into_components(self) -> (crate::tokio::OwnedReadHalf, crate::tokio::OwnedWriteHalf) {
    unreachable!()
  }
}

impl TcpStream for LookupTcpStream {
  type Runtime = LookupRuntime;
  type OwnedReadHalf = crate::tokio::OwnedReadHalf;
  type OwnedWriteHalf = crate::tokio::OwnedWriteHalf;
  type ReuniteError = LookupReuniteError;

  async fn connect<A: ToSocketAddrs<Self::Runtime>>(addr: A) -> io::Result<Self>
  where
    Self: Sized,
  {
    let addrs = addr.to_socket_addrs().await?;
    let mut last_err = None;
    for addr in addrs {
      match ::tokio::net::TcpStream::connect(addr).await {
        Ok(stream) => return Ok(Self { stream }),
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

  async fn connect_timeout(addr: &SocketAddr, timeout: Duration) -> io::Result<Self>
  where
    Self: Sized,
  {
    match <Self::Runtime as RuntimeLite>::timeout(timeout, Self::connect(addr)).await {
      Ok(stream) => stream,
      Err(err) => Err(err.into()),
    }
  }

  async fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
    self.stream.peek(buf).await
  }

  fn local_addr(&self) -> io::Result<SocketAddr> {
    self.stream.local_addr()
  }

  fn peer_addr(&self) -> io::Result<SocketAddr> {
    self.stream.peer_addr()
  }

  fn set_ttl(&self, ttl: u32) -> io::Result<()> {
    self.stream.set_ttl(ttl)
  }

  fn ttl(&self) -> io::Result<u32> {
    self.stream.ttl()
  }

  fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
    self.stream.set_nodelay(nodelay)
  }

  fn nodelay(&self) -> io::Result<bool> {
    self.stream.nodelay()
  }

  fn into_split(self) -> (Self::OwnedReadHalf, Self::OwnedWriteHalf) {
    unreachable!()
  }

  fn reunite(_: Self::OwnedReadHalf, _: Self::OwnedWriteHalf) -> Result<Self, Self::ReuniteError> {
    unreachable!()
  }
}

#[test]
fn connect_uses_runtime_lookup_for_host_port_tuple() {
  super::tokio_run(async {
    let listener = crate::tokio::TcpListener::bind("127.0.0.1:0")
      .await
      .unwrap();
    let addr = listener.local_addr().unwrap();
    let port = addr.port();

    let server = async {
      let (mut accepted, _) = listener.accept().await.unwrap();
      let mut req = [0u8; 4];
      accepted.read_exact(&mut req).await.unwrap();
      assert_eq!(&req, b"ping");
      accepted.write_all(b"pong").await.unwrap();
    };

    let client = async {
      let mut stream = LookupTcpStream::connect(("example.invalid", port))
        .await
        .unwrap();
      assert_eq!(stream.peer_addr().unwrap(), addr);
      stream.write_all(b"ping").await.unwrap();
      let mut resp = [0u8; 4];
      stream.read_exact(&mut resp).await.unwrap();
      assert_eq!(&resp, b"pong");
    };

    futures_util::future::join(server, client).await;
  });
}

#[test]
fn connect_uses_runtime_lookup_for_str() {
  super::tokio_run(async {
    let listener = crate::tokio::TcpListener::bind("127.0.0.1:0")
      .await
      .unwrap();
    let addr = listener.local_addr().unwrap();
    let port = addr.port();

    let server = async {
      let (mut accepted, _) = listener.accept().await.unwrap();
      let mut req = [0u8; 4];
      accepted.read_exact(&mut req).await.unwrap();
      assert_eq!(&req, b"ping");
      accepted.write_all(b"pong").await.unwrap();
    };

    let client = async {
      let mut stream = LookupTcpStream::connect(format!("example.invalid:{port}"))
        .await
        .unwrap();
      assert_eq!(stream.peer_addr().unwrap(), addr);
      stream.write_all(b"ping").await.unwrap();
      let mut resp = [0u8; 4];
      stream.read_exact(&mut resp).await.unwrap();
      assert_eq!(&resp, b"pong");
    };

    futures_util::future::join(server, client).await;
  });
}

#[test]
fn connect_propagates_runtime_lookup_error() {
  super::tokio_run(async {
    let err = match LookupTcpStream::connect(("unknown.invalid", 80)).await {
      Ok(_) => panic!("unknown host must fail through runtime lookup"),
      Err(err) => err,
    };
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
  });
}

#[test]
fn str_split_errors_match_std() {
  super::tokio_run(async {
    let missing_colon = <str as ToSocketAddrs<LookupRuntime>>::to_socket_addrs("example.invalid")
      .await
      .unwrap_err();
    assert_eq!(missing_colon.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(missing_colon.to_string(), "invalid socket address");

    let bad_port = <str as ToSocketAddrs<LookupRuntime>>::to_socket_addrs("example.invalid:abc")
      .await
      .unwrap_err();
    assert_eq!(bad_port.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(bad_port.to_string(), "invalid port value");

    let overflow_port =
      <str as ToSocketAddrs<LookupRuntime>>::to_socket_addrs("example.invalid:65536")
        .await
        .unwrap_err();
    assert_eq!(overflow_port.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(overflow_port.to_string(), "invalid port value");
  });
}
