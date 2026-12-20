//! Further tests of the TLS client (see also `indep.rs`).

use super::util::{Setup, timed};
use crate::tls::{Profile, TlsError, TlsStream, testing::TestServer};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};

/// A stream whose `flush` and `shutdown` can be made to fail, to stand for a broken socket.
struct Breakable {
    inner: DuplexStream,
    broken: Arc<AtomicBool>,
}

impl AsyncRead for Breakable {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Breakable {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.broken.load(Ordering::SeqCst) {
            return Poll::Ready(Err(io::Error::other("flush failed")));
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.broken.load(Ordering::SeqCst) {
            return Poll::Ready(Err(io::Error::other("shutdown failed")));
        }
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

async fn connected_breakable() -> (
    TlsStream<Breakable>,
    TestServer<DuplexStream>,
    Arc<AtomicBool>,
) {
    let setup = Setup::new(Profile::App);
    let broken = Arc::new(AtomicBool::new(false));
    let (a, b) = tokio::io::duplex(1 << 20);
    let a = Breakable {
        inner: a,
        broken: broken.clone(),
    };
    let (c, s) = timed(async {
        tokio::join!(
            TlsStream::connect(a, setup.client_config()),
            TestServer::accept(b, setup.server_config())
        )
    })
    .await;
    (c.unwrap(), s.unwrap(), broken)
}

/// Every error ends the stream: after a failed `flush` the stream refuses reads and writes.
#[tokio::test]
async fn a_failed_flush_ends_the_stream() {
    let (mut client, _server, broken) = connected_breakable().await;
    broken.store(true, Ordering::SeqCst);
    assert!(matches!(client.flush().await, Err(TlsError::Io(_))));
    let mut buf = [0u8; 4];
    let read = tokio::time::timeout(Duration::from_secs(5), client.read(&mut buf))
        .await
        .expect("a read after a failed flush must not wait for the peer");
    assert!(matches!(read, Err(TlsError::Closed)), "{read:?}");
    assert!(matches!(
        client.write_all(b"x").await,
        Err(TlsError::Closed)
    ));
    assert!(matches!(client.flush().await, Err(TlsError::Closed)));
}

/// A `shutdown` that cannot reach the peer ends the stream too.
#[tokio::test]
async fn a_failed_shutdown_ends_the_stream() {
    let (mut client, _server, broken) = connected_breakable().await;
    broken.store(true, Ordering::SeqCst);
    assert!(matches!(client.shutdown().await, Err(TlsError::Io(_))));
    let mut buf = [0u8; 4];
    let read = tokio::time::timeout(Duration::from_secs(5), client.read(&mut buf))
        .await
        .expect("a read after a failed shutdown must not wait for the peer");
    assert!(matches!(read, Err(TlsError::Closed)), "{read:?}");
}

/// This layer has no timers: the caller puts `tokio::time::timeout` around `connect`. That is
/// safe: dropping the handshake future drops the stream (the peer sees the connection end), and
/// nothing is left running.
#[tokio::test]
async fn a_stalled_handshake_can_be_cancelled_by_the_caller() {
    use tokio::io::AsyncReadExt;
    let (a, mut b) = tokio::io::duplex(1 << 16);
    let setup = Setup::new(Profile::Control);
    let result = tokio::time::timeout(
        Duration::from_millis(300),
        TlsStream::connect(a, setup.client_config()),
    )
    .await;
    assert!(
        result.is_err(),
        "nobody answered, so the handshake cannot finish"
    );
    // The peer reads the ClientHello (it was sent), then end of stream: the stream was dropped.
    let mut all = Vec::new();
    timed(b.read_to_end(&mut all)).await.unwrap();
    assert_eq!(all[0], 22, "a handshake record");
    assert_eq!(all[5], 1, "a ClientHello");
}

/// Hands on one byte per poll and answers every other poll with `Pending`.
struct Trickle {
    inner: DuplexStream,
    flip: bool,
}

impl AsyncRead for Trickle {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.flip = !self.flip;
        if self.flip {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let mut one = [0u8; 1];
        let mut small = ReadBuf::new(&mut one);
        match Pin::new(&mut self.inner).poll_read(cx, &mut small) {
            Poll::Ready(Ok(())) => {
                buf.put_slice(small.filled());
                Poll::Ready(Ok(()))
            }
            other => other,
        }
    }
}

impl AsyncWrite for Trickle {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// `read` can be dropped at any await point, including in the middle of a record that arrives
/// one byte at a time, without losing or repeating a byte (the claim in the docs of `TlsStream`).
#[tokio::test]
async fn read_is_cancel_safe_in_the_middle_of_a_record() {
    let setup = Setup::new(Profile::App);
    let (a, b) = tokio::io::duplex(1 << 20);
    let a = Trickle {
        inner: a,
        flip: false,
    };
    let (c, s) = timed(async {
        tokio::join!(
            TlsStream::connect(a, setup.client_config()),
            TestServer::accept(b, setup.server_config())
        )
    })
    .await;
    let (mut client, mut server) = (c.unwrap(), s.unwrap());
    let message: Vec<u8> = (0..3000u32).map(|i| (i * 13 % 251) as u8).collect();
    server.write_all(&message).await.unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 100];
    let mut cancelled = 0;
    while got.len() < message.len() {
        // Poll the read once and drop it if it is not ready: a cancellation at every await point.
        let mut read = Box::pin(client.read(&mut buf));
        let polled = std::future::poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx))).await;
        drop(read);
        tokio::task::yield_now().await; // let the runtime reset its cooperative budget
        match polled {
            Poll::Ready(n) => got.extend_from_slice(&buf[..n.unwrap()]),
            Poll::Pending => cancelled += 1,
        }
    }
    assert!(
        cancelled > 100,
        "the reads were cancelled {cancelled} times"
    );
    assert!(got == message, "bytes were lost or repeated");
}
