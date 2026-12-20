//! Hostile input. A valid recorded server flight is cut at every point and has every bit flipped
//! in turn; the client must return an error each time, and never panic or complete a handshake.
//!
//! The recording works because the client and the test server are deterministic when seeded: a
//! second client with the same seed makes the same random numbers, ephemeral key and signature,
//! so the recorded server messages (including the Finished that depends on them) fit it exactly.

use super::util::{Setup, TestRng, timed};
use crate::curve::rand_core::Rng;
use crate::tls::{Profile, TlsError, TlsStream, testing::TestServer};
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Wraps a stream and records every byte read from it.
struct Tap<S> {
    inner: S,
    recorded: Arc<Mutex<Vec<u8>>>,
}

impl<S: AsyncRead + Unpin> AsyncRead for Tap<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &result {
            self.recorded
                .lock()
                .unwrap()
                .extend_from_slice(&buf.filled()[before..]);
        }
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Tap<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, data)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// A stream that hands out fixed bytes, then ends, and swallows everything written.
struct Replay {
    data: Vec<u8>,
    pos: usize,
}

impl AsyncRead for Replay {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let n = buf.remaining().min(self.data.len() - self.pos);
        let from = self.pos;
        buf.put_slice(&self.data[from..from + n]);
        self.pos += n;
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Replay {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(data.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

fn setup(profile: Profile) -> Setup {
    let mut s = Setup::new(profile);
    s.request_client_certificate = true;
    s
}

/// Everything the server sends during one complete handshake.
async fn record(setup: &Setup) -> Vec<u8> {
    let (a, b) = tokio::io::duplex(1 << 20);
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let tapped = Tap {
        inner: a,
        recorded: recorded.clone(),
    };
    let (client, server) = timed(async {
        tokio::join!(
            TlsStream::connect(tapped, setup.client_config()),
            TestServer::accept(b, setup.server_config())
        )
    })
    .await;
    client.expect("recording: client");
    server.expect("recording: server");
    recorded.lock().unwrap().clone()
}

/// Run a fresh seeded client on `bytes`.
async fn replay(setup: &Setup, bytes: Vec<u8>) -> Result<(), TlsError> {
    timed(TlsStream::connect(
        Replay {
            data: bytes,
            pos: 0,
        },
        setup.client_config(),
    ))
    .await
    .map(|_| ())
}

#[tokio::test]
async fn the_unmodified_recording_replays_to_a_finished_handshake() {
    for profile in [Profile::App, Profile::Control] {
        let s = setup(profile);
        let bytes = record(&s).await;
        assert!(bytes.len() > 500, "a real flight is recorded");
        replay(&s, bytes)
            .await
            .expect("the replay must succeed: the test relies on it");
    }
}

#[tokio::test]
async fn every_truncation_point_is_an_error() {
    for profile in [Profile::App, Profile::Control] {
        let s = setup(profile);
        let bytes = record(&s).await;
        for cut in 0..bytes.len() {
            let result = replay(&s, bytes[..cut].to_vec()).await;
            assert!(
                result.is_err(),
                "{profile:?}: cut at {cut} of {} completed",
                bytes.len()
            );
        }
    }
}

/// Flip bits of the recording one at a time (the given ones). Exactly one kind of change may
/// still finish a handshake: the version of the very first record, which may legally be 0x0301
/// or 0x0302 (servers copy the ClientHello's record version); nothing else in a record header
/// or body is both unauthenticated and harmless. Returns the flips that were accepted.
async fn flip_bits(
    s: &Setup,
    bytes: &[u8],
    flips: impl Iterator<Item = (usize, u8)>,
) -> Vec<(usize, u8)> {
    let mut accepted = Vec::new();
    for (byte, bit) in flips {
        let mut hostile = bytes.to_vec();
        hostile[byte] ^= 1 << bit;
        if replay(s, hostile).await.is_ok() {
            accepted.push((byte, bit));
        }
    }
    accepted
}

/// Byte 2 is the low byte of the first record's version: 03 -> 02 (bit 0), 03 -> 01 (bit 1).
const TOLERATED: [(usize, u8); 2] = [(2, 0), (2, 1)];

#[tokio::test]
async fn two_thousand_random_bit_flips_are_all_errors() {
    for profile in [Profile::App, Profile::Control] {
        let s = setup(profile);
        let bytes = record(&s).await;
        let mut rng = TestRng::new(7);
        let flips: Vec<(usize, u8)> = (0..1000)
            .map(|_| {
                let mut r = [0u8; 4];
                rng.fill_bytes(&mut r);
                let n = u32::from_be_bytes(r) as usize % (bytes.len() * 8);
                (n / 8, (n % 8) as u8)
            })
            .collect();
        let accepted = flip_bits(&s, &bytes, flips.into_iter()).await;
        assert!(
            accepted.iter().all(|a| TOLERATED.contains(a)),
            "{profile:?}: {accepted:?}"
        );
    }
}

/// All of them, one at a time: slow (about a minute), so it only runs with `--ignored`.
#[tokio::test]
#[ignore = "slow: flips every bit of two recorded handshakes"]
async fn every_single_bit_flip_is_an_error() {
    for profile in [Profile::App, Profile::Control] {
        let s = setup(profile);
        let bytes = record(&s).await;
        let all = (0..bytes.len()).flat_map(|b| (0..8u8).map(move |bit| (b, bit)));
        let accepted = flip_bits(&s, &bytes, all).await;
        assert_eq!(accepted, TOLERATED, "{profile:?}");
    }
}

#[tokio::test]
async fn random_garbage_and_garbled_records_are_errors() {
    let s = setup(Profile::App);
    let mut rng = TestRng::new(99);
    for round in 0..600 {
        let mut len = [0u8; 2];
        rng.fill_bytes(&mut len);
        let len = usize::from(u16::from_be_bytes(len)) % 3000;
        let mut bytes = vec![0u8; len];
        rng.fill_bytes(&mut bytes);
        if round % 2 == 0 && bytes.len() > 5 {
            // plausible headers: a handshake record of the right size around random bytes
            bytes[0] = 22;
            bytes[1] = 3;
            bytes[2] = 3;
            let inner = (bytes.len() - 5) as u16;
            bytes[3..5].copy_from_slice(&inner.to_be_bytes());
        }
        assert!(replay(&s, bytes).await.is_err(), "round {round}");
    }
}
