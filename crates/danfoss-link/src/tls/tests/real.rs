//! Known answers from the vendor relay: the unencrypted handshake messages it sent, recorded in
//! `tests/fixtures/captured/flights.json` (see the README there), run through this client's code.
//!
//! The ServerKeyExchange signatures were made by the vendor's software over a brainpoolP320r1 key
//! and are checked here by this crate; the whole server flights, in the chunks they arrived in,
//! must take the client up to the point where it sends its own flight. The test code reads the
//! records with its own small parser (not the client's).

use super::util::{TestRng, client_identity};
use crate::cert::PeerCertificate;
use crate::curve::HashAlg;
use crate::curve::rand_core::{TryCryptoRng, TryRng};
use crate::tls::handshake::check_server_key_exchange;
use crate::tls::{
    KeyExchangeGroup, PeerPolicy, Profile, SignatureHash, TlsConfig, TlsError, TlsStream,
};
use sha2::{Digest, Sha256, Sha512};
use std::collections::VecDeque;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;

const FLIGHTS: &str = include_str!("../../../tests/fixtures/captured/flights.json");
const RELAY_CERT: &[u8] = include_bytes!("../../../tests/fixtures/captured/relay_certificate.der");
const RELAY_CA_CERT: &[u8] =
    include_bytes!("../../../tests/fixtures/captured/relay_ca_certificate.der");
const RELAY_NAME: &str = "mdg-danfoss.hosted.trifork.com";

const RELAY_SPKI_SHA256: &str = "ce6f6a7140e6a4f6ef23ca5fda3f1f0eb4c607535fb2ea4540dae69c1e8d3096";
const RELAY_CA_SPKI_SHA256: &str =
    "5d65855c1ba1f2cb9301a0d274f5d3803f1bfa1be0e1ed0e8e05d60e593eeadf";

/// One recorded connection: our ClientHello record and the server's first flight, in the chunks
/// that were read off the socket.
struct Flight {
    name: String,
    profile: Profile,
    client_hello: Vec<u8>,
    chunks: Vec<Vec<u8>>,
}

impl Flight {
    /// The server's handshake messages (type, body), cut out by a reader of our own.
    fn messages(&self) -> Vec<(u8, Vec<u8>)> {
        let data: Vec<u8> = self.chunks.concat();
        let (mut records, mut p) = (Vec::new(), 0);
        while p < data.len() {
            let len = usize::from(u16::from_be_bytes([data[p + 3], data[p + 4]]));
            assert_eq!(data[p], 22, "only handshake records in the first flight");
            assert_eq!(data[p + 1..p + 3], [3, 3]);
            records.extend_from_slice(&data[p + 5..p + 5 + len]);
            p += 5 + len;
        }
        assert_eq!(p, data.len(), "the flight ends on a record boundary");
        let (mut messages, mut q) = (Vec::new(), 0);
        while q < records.len() {
            let len = (usize::from(records[q + 1]) << 16)
                | (usize::from(records[q + 2]) << 8)
                | usize::from(records[q + 3]);
            messages.push((records[q], records[q + 4..q + 4 + len].to_vec()));
            q += 4 + len;
        }
        assert_eq!(q, records.len());
        messages
    }

    fn message(&self, wanted: u8) -> Vec<u8> {
        self.messages()
            .into_iter()
            .find(|(t, _)| *t == wanted)
            .unwrap_or_else(|| panic!("{}: no message of type {wanted}", self.name))
            .1
    }

    /// Our random, from the ClientHello record (5 + 4 + 2 bytes in).
    fn client_random(&self) -> [u8; 32] {
        self.client_hello[11..43].try_into().unwrap()
    }

    fn server_random(&self) -> [u8; 32] {
        self.message(2)[2..34].try_into().unwrap()
    }

    fn certificate_der(&self) -> Vec<u8> {
        let body = self.message(11);
        let first_len =
            (usize::from(body[3]) << 16) | (usize::from(body[4]) << 8) | usize::from(body[5]);
        body[6..6 + first_len].to_vec()
    }
}

fn flights() -> Vec<Flight> {
    let json: serde_json::Value = serde_json::from_str(FLIGHTS).unwrap();
    let un = |v: &serde_json::Value| hex::decode(v.as_str().unwrap()).unwrap();
    json.as_object()
        .unwrap()
        .iter()
        .map(|(name, v)| Flight {
            name: name.clone(),
            profile: Profile::Control,
            client_hello: un(&v["client_hello"]),
            chunks: v["server_chunks"]
                .as_array()
                .unwrap()
                .iter()
                .map(un)
                .collect(),
        })
        .collect()
}

#[test]
fn there_are_four_recorded_relay_flights_and_each_carries_the_relays_certificate() {
    let all = flights();
    let names: Vec<&str> = all.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "relay_pairing1",
            "relay_pairing2",
            "relay_pairing3",
            "relay_rooms1",
        ]
    );
    for f in &all {
        assert_eq!(f.certificate_der(), RELAY_CERT, "{}", f.name);
        let cert = PeerCertificate::from_der(RELAY_CERT).unwrap();
        assert_eq!(
            hex::encode(Sha256::digest(cert.spki_der())),
            RELAY_SPKI_SHA256
        );
        // The messages come in the standard order.
        let order: Vec<u8> = f.messages().iter().map(|(t, _)| *t).collect();
        assert_eq!(order, [2, 11, 12, 13, 14], "{}", f.name);
        // Every first record is a ClientHello with record version 0x0303.
        assert_eq!(f.client_hello[0], 22);
        assert_eq!(f.client_hello[1..3], [3, 3], "{}", f.name);
    }
}

/// The key exchange parts of one flight: the body, the randoms, the certificate's key.
fn parts(f: &Flight) -> (Vec<u8>, [u8; 32], [u8; 32], PeerCertificate) {
    (
        f.message(12),
        f.client_random(),
        f.server_random(),
        PeerCertificate::from_der(&f.certificate_der()).unwrap(),
    )
}

#[test]
fn every_real_server_key_exchange_signature_verifies_with_the_function_the_handshake_uses() {
    for f in flights() {
        let (ske, cr, sr, cert) = parts(&f);
        let checked = check_server_key_exchange(f.profile, &ske, &cr, &sr, cert.public_key())
            .unwrap_or_else(|e| panic!("{}: {e}", f.name));
        // The relay's key exchange is on secp256r1, signed with SHA-256.
        assert_eq!(checked.group, KeyExchangeGroup::Secp256r1, "{}", f.name);
        assert_eq!(checked.point.len(), 65, "{}", f.name);
        assert_eq!(checked.point[0], 4);
        assert_eq!(checked.hash, SignatureHash::Sha256, "{}", f.name);
        // Independently: hash `client_random || server_random || params` here and hand the
        // digest to the curve code.
        let params_len = 4 + 65; // curve type, group, length byte, the point
        let params = &ske[..params_len];
        let mut signed = cr.to_vec();
        signed.extend_from_slice(&sr);
        signed.extend_from_slice(params);
        assert_eq!(&ske[params_len..params_len + 2], [4, 3]);
        let signature_len = usize::from(u16::from_be_bytes([
            ske[params_len + 2],
            ske[params_len + 3],
        ]));
        let signature = &ske[params_len + 4..];
        assert_eq!(signature.len(), signature_len);
        assert!(
            (86..=88).contains(&signature_len),
            "{}: {signature_len}",
            f.name
        );
        let (right, wrong) = (
            Sha256::digest(&signed).to_vec(),
            Sha512::digest(&signed).to_vec(),
        );
        cert.public_key().verify_prehash(&right, signature).unwrap();
        // Only the named hash is the right one.
        assert!(
            cert.public_key().verify_prehash(&wrong, signature).is_err(),
            "{}",
            f.name
        );
        // The same through the one-shot API, which hashes the message itself.
        cert.public_key()
            .verify(HashAlg::Sha256, &signed, signature)
            .unwrap();
    }
}

#[test]
fn changing_one_byte_of_what_was_signed_or_of_the_signature_breaks_it() {
    for f in flights() {
        let (ske, cr, sr, cert) = parts(&f);
        let check = |ske: &[u8], cr: &[u8; 32], sr: &[u8; 32]| {
            check_server_key_exchange(f.profile, ske, cr, sr, cert.public_key())
        };
        check(&ske, &cr, &sr).unwrap();
        let broken = |e: Result<_, TlsError>, what: &str| match e {
            Err(TlsError::BadSignature(_)) => {}
            Err(other) => panic!("{}: {what}: another error: {other}", f.name),
            Ok(_) => panic!("{}: {what}: still verifies", f.name),
        };
        // A byte of our random, and of the server's.
        for i in [0usize, 15, 31] {
            let mut c = cr;
            c[i] ^= 0x01;
            broken(check(&ske, &c, &sr), "client_random");
            let mut s = sr;
            s[i] ^= 0x80;
            broken(check(&ske, &cr, &s), "server_random");
        }
        // A byte of the key share (offsets 4..69 in the body), and of the signature after it.
        for i in [5usize, 36, 68] {
            let mut b = ske.clone();
            b[i] ^= 0x01;
            broken(check(&b, &cr, &sr), "the key share");
        }
        let signature_start = 69 + 4;
        for i in [signature_start + 5, signature_start + 40, ske.len() - 1] {
            let mut b = ske.clone();
            b[i] ^= 0x01;
            broken(check(&b, &cr, &sr), "the signature");
        }
        // The hash id is not part of the signed bytes, but it picks the digest: naming another
        // hash makes the same signature fail.
        let mut b = ske.clone();
        b[69] = 6;
        broken(check(&b, &cr, &sr), "the hash id");
        // Another key (the relay's CA) does not verify it.
        let other = PeerCertificate::from_der(RELAY_CA_CERT).unwrap();
        assert!(matches!(
            check_server_key_exchange(f.profile, &ske, &cr, &sr, other.public_key()),
            Err(TlsError::BadSignature(_))
        ));
    }
}

// ------------------------------------------------------------------------- replaying a flight

/// How the recorded bytes are handed to the client.
#[derive(Clone, Copy, Debug)]
enum Delivery {
    /// The reads as recorded, one chunk each.
    AsRecorded,
    /// Everything at once.
    OneChunk,
    /// One byte per read.
    ByteByByte,
}

/// A stream that plays back recorded server bytes, remembers what the client writes, and then
/// never answers (it tells `stalled` that the client is waiting for the server's Finished).
struct Replay {
    chunks: VecDeque<Vec<u8>>,
    written: Arc<Mutex<Vec<u8>>>,
    stalled: Arc<Notify>,
}

impl AsyncRead for Replay {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let Some(front) = self.chunks.front_mut() else {
            self.stalled.notify_one();
            return Poll::Pending;
        };
        let n = front.len().min(buf.remaining());
        buf.put_slice(&front[..n]);
        front.drain(..n);
        if front.is_empty() {
            self.chunks.pop_front();
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Replay {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.written.lock().unwrap().extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// A random source that first hands out the recorded client random and then test numbers.
struct RecordedThenTest {
    first: Vec<u8>,
    rest: TestRng,
}

impl TryRng for RecordedThenTest {
    type Error = Infallible;
    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        let mut b = [0u8; 4];
        self.try_fill_bytes(&mut b)?;
        Ok(u32::from_be_bytes(b))
    }
    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        let mut b = [0u8; 8];
        self.try_fill_bytes(&mut b)?;
        Ok(u64::from_be_bytes(b))
    }
    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Infallible> {
        let n = dst.len().min(self.first.len());
        dst[..n].copy_from_slice(&self.first[..n]);
        self.first.drain(..n);
        self.rest.try_fill_bytes(&mut dst[n..])
    }
}

impl TryCryptoRng for RecordedThenTest {}

/// What came of a replay.
struct Outcome {
    /// `Some` when the client gave up with an error; `None` when it stalled waiting for the
    /// server's ChangeCipherSpec, which is the point of the exercise.
    error: Option<TlsError>,
    /// Everything the client wrote.
    written: Vec<u8>,
}

async fn replay(f: &Flight, delivery: Delivery, policy: PeerPolicy) -> Outcome {
    let flat: Vec<u8> = f.chunks.concat();
    let chunks: VecDeque<Vec<u8>> = match delivery {
        Delivery::AsRecorded => f.chunks.iter().cloned().collect(),
        Delivery::OneChunk => VecDeque::from([flat]),
        Delivery::ByteByByte => flat.iter().map(|b| vec![*b]).collect(),
    };
    let written = Arc::new(Mutex::new(Vec::new()));
    let stalled = Arc::new(Notify::new());
    let stream = Replay {
        chunks,
        written: written.clone(),
        stalled: stalled.clone(),
    };
    let config = TlsConfig::new(f.profile, policy)
        .with_identity(client_identity())
        .with_rng(RecordedThenTest {
            first: f.client_random().to_vec(),
            rest: TestRng::new(77),
        })
        .with_server_name(RELAY_NAME);
    let error = tokio::select! {
        r = TlsStream::connect(stream, config) => Some(match r {
            Err(e) => e,
            Ok(_) => panic!("{}: the handshake cannot complete without the server's Finished", f.name),
        }),
        () = stalled.notified() => None,
        () = tokio::time::sleep(std::time::Duration::from_secs(60)) => panic!("{}: hung", f.name),
    };
    let written = written.lock().unwrap().clone();
    Outcome { error, written }
}

/// The TLS records in `bytes`: (type, version, body).
fn records(bytes: &[u8]) -> Vec<(u8, [u8; 2], Vec<u8>)> {
    let (mut out, mut p) = (Vec::new(), 0);
    while p < bytes.len() {
        let len = usize::from(u16::from_be_bytes([bytes[p + 3], bytes[p + 4]]));
        out.push((
            bytes[p],
            [bytes[p + 1], bytes[p + 2]],
            bytes[p + 5..p + 5 + len].to_vec(),
        ));
        p += 5 + len;
    }
    assert_eq!(p, bytes.len());
    out
}

/// What the client must have sent after consuming the flight: its own ClientHello (the very bytes
/// of the recorded one), then Certificate + ClientKeyExchange + CertificateVerify in one record, a
/// ChangeCipherSpec, and an encrypted Finished (8 + 16 + 16 bytes).
fn check_our_flight(f: &Flight, written: &[u8]) {
    let hello_len = f.client_hello.len();
    assert_eq!(
        &written[..hello_len],
        f.client_hello.as_slice(),
        "{}: our hello",
        f.name
    );
    let rest = records(&written[hello_len..]);
    assert_eq!(rest.len(), 3, "{}: records after the hello", f.name);

    let (ct, version, body) = &rest[0];
    assert_eq!((*ct, *version), (22, [3, 3]));
    let (mut types, mut q, mut cke, mut verify) = (Vec::new(), 0, Vec::new(), Vec::new());
    while q < body.len() {
        let len = (usize::from(body[q + 1]) << 16)
            | (usize::from(body[q + 2]) << 8)
            | usize::from(body[q + 3]);
        let msg = &body[q + 4..q + 4 + len];
        match body[q] {
            16 => cke = msg.to_vec(),
            15 => verify = msg.to_vec(),
            _ => {}
        }
        types.push(body[q]);
        q += 4 + len;
    }
    assert_eq!(
        types,
        [11, 16, 15],
        "{}: Certificate, ClientKeyExchange, CertificateVerify",
        f.name
    );
    // 65-byte uncompressed P-256 point in a 1-byte-length vector.
    assert_eq!(cke.len(), 66, "{}", f.name);
    assert_eq!(cke[..2], [65, 4]);
    // ECDSA with SHA-256 (0x0403) whatever the suite.
    assert_eq!(verify[..2], [4, 3]);
    assert_eq!(
        usize::from(u16::from_be_bytes([verify[2], verify[3]])),
        verify.len() - 4
    );

    assert_eq!(
        rest[1],
        (20, [3, 3], vec![1]),
        "{}: ChangeCipherSpec",
        f.name
    );
    let (ct, version, body) = &rest[2];
    assert_eq!(
        (*ct, *version, body.len()),
        (22, [3, 3], 40),
        "{}: Finished",
        f.name
    );
}

#[tokio::test]
async fn the_client_gets_through_every_recorded_relay_flight_to_its_own_flight() {
    for f in flights() {
        for delivery in [
            Delivery::AsRecorded,
            Delivery::OneChunk,
            Delivery::ByteByByte,
        ] {
            let out = replay(&f, delivery, PeerPolicy::AcceptAndReport).await;
            if let Some(e) = &out.error {
                panic!("{} ({delivery:?}): {e}", f.name);
            }
            check_our_flight(&f, &out.written);
        }
    }
}

#[tokio::test]
async fn pinned_to_the_relays_key_the_flight_passes_and_to_another_it_does_not() {
    let relay = PeerCertificate::from_der(RELAY_CERT).unwrap();
    let ca = PeerCertificate::from_der(RELAY_CA_CERT).unwrap();
    assert_eq!(
        hex::encode(Sha256::digest(ca.spki_der())),
        RELAY_CA_SPKI_SHA256
    );
    for f in flights() {
        let out = replay(
            &f,
            Delivery::AsRecorded,
            PeerPolicy::Pinned(relay.spki_der().to_vec()),
        )
        .await;
        assert!(out.error.is_none(), "{}: {:?}", f.name, out.error);
        check_our_flight(&f, &out.written);

        // The wrong key: refused right after the Certificate message, with the hash of what was
        // presented, and after the hello the client sends only a fatal alert.
        let out = replay(
            &f,
            Delivery::AsRecorded,
            PeerPolicy::Pinned(ca.spki_der().to_vec()),
        )
        .await;
        match out.error {
            Some(TlsError::PeerNotPinned {
                presented_spki_sha256,
            }) => {
                assert_eq!(presented_spki_sha256, RELAY_SPKI_SHA256, "{}", f.name);
            }
            other => panic!(
                "{}: expected PeerNotPinned (pinned {RELAY_CA_SPKI_SHA256}), got {other:?}",
                f.name
            ),
        }
        let rest = records(&out.written[f.client_hello.len()..]);
        assert_eq!(rest.len(), 1, "{}: only an alert follows the hello", f.name);
        assert_eq!(
            (rest[0].0, rest[0].2[0]),
            (21, 2),
            "{}: a fatal alert",
            f.name
        );
    }
}
