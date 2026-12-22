use std::{
  future::{Future, pending},
  io,
  net::SocketAddr,
  pin::Pin,
  task::{Context, Poll},
  time::Duration,
};

use agnostic_lite::tokio::TokioRuntime;

use crate::{OwnedWriteHalf, ReuniteError, TcpStream, ToSocketAddrs};

/// A stream that keeps every provided method of [`TcpStream`].
struct PlainStream {
  stream: std::net::TcpStream,
}

impl_as!(PlainStream.stream);

impl TryFrom<std::net::TcpStream> for PlainStream {
  type Error = io::Error;

  fn try_from(stream: std::net::TcpStream) -> io::Result<Self> {
    Ok(Self { stream })
  }
}

impl futures_util::AsyncRead for PlainStream {
  fn poll_read(self: Pin<&mut Self>, _: &mut Context<'_>, _: &mut [u8]) -> Poll<io::Result<usize>> {
    unreachable!()
  }
}

impl futures_util::AsyncWrite for PlainStream {
  fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
    unreachable!()
  }

  fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
    unreachable!()
  }

  fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
    unreachable!()
  }
}

impl ::tokio::io::AsyncRead for PlainStream {
  fn poll_read(
    self: Pin<&mut Self>,
    _: &mut Context<'_>,
    _: &mut ::tokio::io::ReadBuf<'_>,
  ) -> Poll<io::Result<()>> {
    unreachable!()
  }
}

impl ::tokio::io::AsyncWrite for PlainStream {
  fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
    unreachable!()
  }

  fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
    unreachable!()
  }

  fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
    unreachable!()
  }
}

/// A write half that keeps every provided method of [`OwnedWriteHalf`].
struct PlainWriteHalf;

impl futures_util::AsyncWrite for PlainWriteHalf {
  fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
    unreachable!()
  }

  fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
    unreachable!()
  }

  fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
    unreachable!()
  }
}

impl ::tokio::io::AsyncWrite for PlainWriteHalf {
  fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
    unreachable!()
  }

  fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
    unreachable!()
  }

  fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
    unreachable!()
  }
}

impl OwnedWriteHalf for PlainWriteHalf {
  type Runtime = TokioRuntime;

  fn forget(self) {}

  fn local_addr(&self) -> io::Result<SocketAddr> {
    unreachable!()
  }

  fn peer_addr(&self) -> io::Result<SocketAddr> {
    unreachable!()
  }
}

#[derive(Debug)]
struct PlainReuniteError;

impl core::fmt::Display for PlainReuniteError {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    f.write_str("plain reunite error")
  }
}

impl core::error::Error for PlainReuniteError {}

impl ReuniteError<PlainStream> for PlainReuniteError {
  fn into_components(self) -> (crate::tokio::OwnedReadHalf, PlainWriteHalf) {
    unreachable!()
  }
}

impl TcpStream for PlainStream {
  type Runtime = TokioRuntime;
  type OwnedReadHalf = crate::tokio::OwnedReadHalf;
  type OwnedWriteHalf = PlainWriteHalf;
  type ReuniteError = PlainReuniteError;

  fn connect<A: ToSocketAddrs<Self::Runtime>>(_: A) -> impl Future<Output = io::Result<Self>> + Send
  where
    Self: Sized,
  {
    pending()
  }

  fn connect_timeout(_: &SocketAddr, _: Duration) -> impl Future<Output = io::Result<Self>> + Send
  where
    Self: Sized,
  {
    pending()
  }

  fn peek(&self, _: &mut [u8]) -> impl Future<Output = io::Result<usize>> + Send {
    pending()
  }

  fn local_addr(&self) -> io::Result<SocketAddr> {
    unreachable!()
  }

  fn peer_addr(&self) -> io::Result<SocketAddr> {
    unreachable!()
  }

  fn set_ttl(&self, _: u32) -> io::Result<()> {
    unreachable!()
  }

  fn ttl(&self) -> io::Result<u32> {
    unreachable!()
  }

  fn set_nodelay(&self, _: bool) -> io::Result<()> {
    unreachable!()
  }

  fn nodelay(&self) -> io::Result<bool> {
    unreachable!()
  }

  fn into_split(self) -> (Self::OwnedReadHalf, Self::OwnedWriteHalf) {
    unreachable!()
  }

  fn reunite(_: Self::OwnedReadHalf, _: Self::OwnedWriteHalf) -> Result<Self, Self::ReuniteError> {
    unreachable!()
  }
}

#[test]
fn is_write_vectored_defaults_to_false() {
  let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
  let stream = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
  let stream = PlainStream::try_from(stream).unwrap();

  assert!(!<PlainStream as TcpStream>::is_write_vectored(&stream));
  assert!(!<PlainWriteHalf as OwnedWriteHalf>::is_write_vectored(
    &PlainWriteHalf
  ));
}
