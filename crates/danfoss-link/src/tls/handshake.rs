//! The client side of the handshake (RFC 5246, section 7.3, full handshake with ECDHE).
//!
//! Translated from `TLSClient.handshake` and the methods around it in `tls.py` of the reference
//! integration, and made stricter in the places the notes at the top of `mod.rs` list. The order
//! is: ClientHello; then ServerHello, Certificate, ServerKeyExchange, optional CertificateRequest
//! and ServerHelloDone, in exactly that order; then our Certificate (only when asked),
//! ClientKeyExchange, CertificateVerify (only when we sent a certificate), ChangeCipherSpec and
//! Finished; then the server's ChangeCipherSpec and Finished.

use super::{
    KeyExchangeGroup, Negotiated, PeerPolicy, Profile, SignatureHash, TlsConfig,
    crypto::{MasterSeed, RecordCipher, finished_verify_data, key_block, master_secret},
    error::{AlertDescription, TlsError},
    hello::{self, HS_SERVER_HELLO, ServerHello},
    record::{CT_CHANGE_CIPHER_SPEC, CT_HANDSHAKE, Connection},
    wire::{Reader, handshake_message, put_vec8, put_vec24},
};
use crate::cert::PeerCertificate;
use crate::curve::{self, HashAlg, rand_core::Rng};
use sha1::Sha1;
use sha2::{Digest, Sha224, Sha256, Sha384, Sha512};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncWrite};
use zeroize::Zeroizing;

const HS_CERTIFICATE: u8 = 11;
const HS_SERVER_KEY_EXCHANGE: u8 = 12;
const HS_CERTIFICATE_REQUEST: u8 = 13;
const HS_SERVER_HELLO_DONE: u8 = 14;
const HS_CERTIFICATE_VERIFY: u8 = 15;
const HS_CLIENT_KEY_EXCHANGE: u8 = 16;
const HS_FINISHED: u8 = 20;

/// The wire id of the brainpoolP320r1 key exchange group in this protocol (the app profile only;
/// a controller with firmware 4.2.1797 does not use it, see `check_group`): the vendor's patched
/// OpenSSL reuses the number of x25519 (spec section 1.1).
pub(crate) const GROUP_ID_BRAINPOOL_P320R1: u16 = 29;
/// secp256r1.
pub(crate) const GROUP_ID_SECP256R1: u16 = 23;

/// What a finished handshake leaves behind.
pub(crate) struct Completed {
    pub negotiated: Negotiated,
    pub peer_certificate: PeerCertificate,
}

fn violation(alert: AlertDescription, message: impl Into<String>) -> TlsError {
    TlsError::protocol(alert, message)
}

fn type_name(t: u8) -> &'static str {
    match t {
        0 => "HelloRequest",
        1 => "ClientHello",
        2 => "ServerHello",
        4 => "NewSessionTicket",
        11 => "Certificate",
        12 => "ServerKeyExchange",
        13 => "CertificateRequest",
        14 => "ServerHelloDone",
        15 => "CertificateVerify",
        16 => "ClientKeyExchange",
        20 => "Finished",
        _ => "an unknown message",
    }
}

/// Read the next handshake message, add it to the transcript, and return `(type, body)`.
async fn read_message<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<S>,
    transcript: &mut Vec<u8>,
) -> Result<(u8, Vec<u8>), TlsError> {
    let message = conn.next_handshake_message().await?;
    transcript.extend_from_slice(&message);
    Ok((message[0], message[4..].to_vec()))
}

fn expected(wanted: &str, got: u8) -> TlsError {
    violation(
        AlertDescription::UNEXPECTED_MESSAGE,
        format!(
            "expected the {wanted} message, but got handshake message type {got} ({})",
            type_name(got)
        ),
    )
}

/// Run the whole handshake. On success the connection is switched to encrypted records.
pub(crate) async fn run<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<S>,
    config: &mut TlsConfig,
) -> Result<Completed, TlsError> {
    let profile = config.profile;
    let mut transcript = Vec::new();

    // ClientHello
    let mut client_random = [0u8; 32];
    config.rng.fill_bytes(&mut client_random);
    let hello = hello::client_hello(profile, &client_random, config.server_name.as_deref());
    transcript.extend_from_slice(&hello);
    conn.send_record(CT_HANDSHAKE, hello::hello_record_version(profile), &hello)
        .await?;

    // ServerHello .. ServerHelloDone
    let server = read_server_flight(
        conn,
        profile,
        config.server_name.is_some(),
        &config.peer_policy,
        &mut transcript,
    )
    .await?;

    // The ServerKeyExchange: check who signed it, then do the key exchange.
    let signed = check_server_key_exchange(
        profile,
        &server.key_exchange,
        &client_random,
        &server.hello.random,
        server.peer_certificate.public_key(),
    )?;
    let (premaster, our_point) = key_exchange(&mut *config.rng, &signed)?;

    // Our flight: Certificate (if asked), ClientKeyExchange.
    let suite = server.hello.suite;
    let hash = suite.prf_hash();
    let mut flight = Vec::new();
    if server.certificate_requested {
        flight.extend_from_slice(&client_certificate_message(config));
    }
    let mut cke = Vec::new();
    put_vec8(&mut cke, &our_point);
    flight.extend_from_slice(&handshake_message(HS_CLIENT_KEY_EXCHANGE, &cke));

    // Keys. The extended master secret (RFC 7627) hashes the transcript up to and including
    // the ClientKeyExchange, so it is computed before the CertificateVerify is added.
    let ems = server.hello.extended_master_secret;
    let master = if ems {
        let mut so_far = transcript.clone();
        so_far.extend_from_slice(&flight);
        let session_hash = hash.digest(&so_far);
        master_secret(hash, &premaster, MasterSeed::SessionHash(&session_hash))
    } else {
        master_secret(
            hash,
            &premaster,
            MasterSeed::Randoms {
                client_random: &client_random,
                server_random: &server.hello.random,
            },
        )
    };
    drop(premaster);
    let keys = key_block(suite, &master, &client_random, &server.hello.random);

    // CertificateVerify: as the reference does, ECDSA with SHA-256 (signature algorithm
    // 0x0403) over the whole transcript so far, whatever the cipher suite's hash is. The device
    // accepts this.
    if server.certificate_requested
        && let Some(identity) = &config.identity
    {
        let mut so_far = transcript.clone();
        so_far.extend_from_slice(&flight);
        let digest = Sha256::digest(&so_far);
        let signature = identity.key().sign_prehash(HashAlg::Sha256, &digest);
        let mut body = vec![0x04, 0x03];
        super::wire::put_vec16(&mut body, &signature);
        flight.extend_from_slice(&handshake_message(HS_CERTIFICATE_VERIFY, &body));
    }
    transcript.extend_from_slice(&flight);
    // The reference sends the whole flight in one record; so do we.
    conn.send_record(CT_HANDSHAKE, 0x0303, &flight).await?;
    conn.send_record(CT_CHANGE_CIPHER_SPEC, 0x0303, &[1])
        .await?;
    conn.start_writing_encrypted(RecordCipher::new(suite, &keys.client_key, keys.client_iv));

    let verify = finished_verify_data(hash, &master, b"client finished", &transcript);
    let finished = handshake_message(HS_FINISHED, &verify);
    conn.send_record(CT_HANDSHAKE, 0x0303, &finished).await?;
    transcript.extend_from_slice(&finished);

    // The server's ChangeCipherSpec and Finished.
    conn.read_change_cipher_spec().await?;
    conn.start_reading_encrypted(RecordCipher::new(suite, &keys.server_key, keys.server_iv));
    let expected_verify = finished_verify_data(hash, &master, b"server finished", &transcript);
    read_server_finished(conn, &expected_verify).await?;

    Ok(Completed {
        negotiated: Negotiated {
            cipher_suite: suite,
            group: signed.group,
            signature_hash: signed.hash,
            extended_master_secret: ems,
        },
        peer_certificate: server.peer_certificate,
    })
}

/// Read the server's Finished (the first encrypted record) and compare it in constant time.
async fn read_server_finished<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<S>,
    expected: &[u8],
) -> Result<(), TlsError> {
    let message = conn.next_handshake_message().await?;
    if message[0] != HS_FINISHED {
        return Err(expected_finished(message[0]));
    }
    if message.len() != 4 + 12 {
        return Err(violation(
            AlertDescription::DECODE_ERROR,
            format!(
                "the server's Finished message has {} bytes, not 12",
                message.len() - 4
            ),
        ));
    }
    if conn.handshake_bytes_pending() != 0 {
        return Err(violation(
            AlertDescription::UNEXPECTED_MESSAGE,
            "extra handshake data followed the server's Finished message",
        ));
    }
    if !bool::from(message[4..].ct_eq(expected)) {
        return Err(TlsError::BadFinished);
    }
    Ok(())
}

fn expected_finished(got: u8) -> TlsError {
    expected("Finished", got)
}

/// What the server's first flight told us.
struct ServerFlight {
    hello: ServerHello,
    peer_certificate: PeerCertificate,
    /// The ServerKeyExchange body.
    key_exchange: Vec<u8>,
    certificate_requested: bool,
}

async fn read_server_flight<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<S>,
    profile: Profile,
    sent_server_name: bool,
    policy: &PeerPolicy,
    transcript: &mut Vec<u8>,
) -> Result<ServerFlight, TlsError> {
    let (t, body) = read_message(conn, transcript).await?;
    if t != HS_SERVER_HELLO {
        return Err(expected("ServerHello", t));
    }
    let hello = hello::parse_server_hello(&body, profile, sent_server_name)?;

    let (t, body) = read_message(conn, transcript).await?;
    if t != HS_CERTIFICATE {
        return Err(expected("Certificate", t));
    }
    let peer_certificate = parse_certificate_message(&body)?;
    // Who is on the other end is decided here, before anything the server sends next is used.
    check_policy(policy, &peer_certificate)?;

    let (t, key_exchange) = read_message(conn, transcript).await?;
    if t != HS_SERVER_KEY_EXCHANGE {
        return Err(expected("ServerKeyExchange", t));
    }

    let (mut t, mut body) = read_message(conn, transcript).await?;
    let certificate_requested = t == HS_CERTIFICATE_REQUEST;
    if certificate_requested {
        check_certificate_request(&body)?;
        (t, body) = read_message(conn, transcript).await?;
    }
    if t != HS_SERVER_HELLO_DONE {
        return Err(expected("ServerHelloDone", t));
    }
    if !body.is_empty() {
        return Err(violation(
            AlertDescription::DECODE_ERROR,
            "the ServerHelloDone message is not empty",
        ));
    }
    if conn.handshake_bytes_pending() != 0 {
        return Err(violation(
            AlertDescription::UNEXPECTED_MESSAGE,
            "extra handshake data followed the ServerHelloDone message",
        ));
    }
    Ok(ServerFlight {
        hello,
        peer_certificate,
        key_exchange,
        certificate_requested,
    })
}

/// Certificate message: a list of certificates; the first is the server's own. The others are
/// checked for well-formed lengths and then ignored (this protocol has no chain to build).
fn parse_certificate_message(body: &[u8]) -> Result<PeerCertificate, TlsError> {
    let mut r = Reader::new(body, "the Certificate message");
    let list = r.vec24()?;
    r.finish()?;
    let mut entries = Reader::new(list, "the certificate list");
    let first = entries.vec24()?;
    while entries.remaining() > 0 {
        entries.vec24()?;
    }
    PeerCertificate::from_der(first).map_err(|e| {
        violation(
            AlertDescription::BAD_CERTIFICATE,
            format!("the server's certificate cannot be used: {e}"),
        )
    })
}

fn check_policy(policy: &PeerPolicy, certificate: &PeerCertificate) -> Result<(), TlsError> {
    match policy {
        PeerPolicy::AcceptAndReport => Ok(()),
        PeerPolicy::Pinned(pinned) => {
            if bool::from(pinned.as_slice().ct_eq(certificate.spki_der())) {
                Ok(())
            } else {
                let digest = Sha256::digest(certificate.spki_der());
                Err(TlsError::PeerNotPinned {
                    presented_spki_sha256: digest.iter().map(|b| format!("{b:02x}")).collect(),
                })
            }
        }
    }
}

/// CertificateRequest: only checked for well-formedness. The reference ignores its contents and
/// answers with its own certificate; so do we.
fn check_certificate_request(body: &[u8]) -> Result<(), TlsError> {
    let mut r = Reader::new(body, "the CertificateRequest message");
    r.vec8()?; // certificate types
    let sigalgs = r.vec16()?;
    if sigalgs.len() % 2 != 0 {
        return Err(violation(
            AlertDescription::DECODE_ERROR,
            "the CertificateRequest signature algorithm list has an odd length",
        ));
    }
    r.vec16()?; // acceptable CA names
    r.finish()?;
    Ok(())
}

/// Our Certificate message: our single certificate, or an empty list if we have none (which
/// is how TLS says "I have no certificate").
fn client_certificate_message(config: &TlsConfig) -> Vec<u8> {
    let mut list = Vec::new();
    if let Some(identity) = &config.identity {
        put_vec24(&mut list, identity.certificate().der());
    }
    let mut body = Vec::new();
    put_vec24(&mut body, &list);
    handshake_message(HS_CERTIFICATE, &body)
}

/// The checked contents of a ServerKeyExchange.
pub(crate) struct SignedKeyExchange {
    pub group: KeyExchangeGroup,
    pub hash: SignatureHash,
    pub point: Vec<u8>,
}

/// Parse the ServerKeyExchange, check the group and the share's size for the profile, and check
/// the signature over `client_random || server_random || params` with the certificate's key.
/// (`pub(crate)` so that the tests can check the signatures of recorded handshakes with
/// exactly this function.)
pub(crate) fn check_server_key_exchange(
    profile: Profile,
    body: &[u8],
    client_random: &[u8],
    server_random: &[u8],
    key: &curve::PublicKey,
) -> Result<SignedKeyExchange, TlsError> {
    let mut r = Reader::new(body, "the ServerKeyExchange message");
    let curve_type = r.u8()?;
    if curve_type != 3 {
        return Err(violation(
            AlertDescription::ILLEGAL_PARAMETER,
            format!("the ServerKeyExchange does not use a named curve (curve type {curve_type})"),
        ));
    }
    let group_id = r.u16()?;
    let point = r.vec8()?;
    let params_len = body.len() - r.remaining();
    let params = &body[..params_len];
    let group = check_group(profile, group_id, point.len())?;
    let hash_id = r.u8()?;
    let sig_id = r.u8()?;
    let signature = r.vec16()?;
    r.finish()?;

    if sig_id != 3 {
        return Err(violation(
            AlertDescription::ILLEGAL_PARAMETER,
            format!(
                "the ServerKeyExchange signature algorithm 0x{hash_id:02X}{sig_id:02X} is not ECDSA"
            ),
        ));
    }
    let hash = SignatureHash::from_id(hash_id).ok_or_else(|| {
        violation(
            AlertDescription::ILLEGAL_PARAMETER,
            format!("the ServerKeyExchange signature uses hash id {hash_id}, which is not one of SHA-1/224/256/384/512"),
        )
    })?;
    let mut signed = Vec::with_capacity(64 + params.len());
    signed.extend_from_slice(client_random);
    signed.extend_from_slice(server_random);
    signed.extend_from_slice(params);
    key.verify_prehash(&hash.digest(&signed), signature)
        .map_err(|e| {
            TlsError::BadSignature(format!(
                "the ServerKeyExchange signature does not verify against the certificate's key: {e}"
            ))
        })?;
    Ok(SignedKeyExchange {
        group,
        hash,
        point: point.to_vec(),
    })
}

/// The group the profile allows, and the share size that goes with it.
fn check_group(
    profile: Profile,
    group_id: u16,
    share_len: usize,
) -> Result<KeyExchangeGroup, TlsError> {
    // Seen on firmware 4.2.1797: the controller answers the app's greeting
    // with ordinary secp256r1 (group 23, the first group the greeting lists), not with the
    // vendor's brainpoolP320r1 under number 29. Both are groups the greeting offers, and the
    // reference client handles both, so the app profile accepts either.
    if profile == Profile::App && group_id == GROUP_ID_SECP256R1 && share_len == 65 {
        return Ok(KeyExchangeGroup::Secp256r1);
    }
    let (group, wanted_id, wanted_len, name) = match profile {
        Profile::App => (
            KeyExchangeGroup::BrainpoolP320r1,
            GROUP_ID_BRAINPOOL_P320R1,
            curve::POINT_LEN,
            "29 with an 81-byte brainpoolP320r1 point (or 23 with a 65-byte secp256r1 point)",
        ),
        Profile::Control => (
            KeyExchangeGroup::Secp256r1,
            GROUP_ID_SECP256R1,
            65,
            "23 (secp256r1) with a 65-byte point",
        ),
    };
    if group_id != wanted_id {
        return Err(violation(
            AlertDescription::ILLEGAL_PARAMETER,
            format!(
                "the server chose key exchange group {group_id} (0x{group_id:04X}) with a {share_len}-byte share; this connection needs group {name}"
            ),
        ));
    }
    if share_len != wanted_len {
        let hint = if group_id == 29 && share_len == 32 {
            " (that looks like a real x25519 share, not the vendor's brainpoolP320r1)"
        } else {
            ""
        };
        return Err(violation(
            AlertDescription::ILLEGAL_PARAMETER,
            format!(
                "the server sent group {group_id} with a {share_len}-byte share{hint}; this connection needs group {name}"
            ),
        ));
    }
    Ok(group)
}

/// Our ephemeral key and the shared secret (the x coordinate: the pre-master secret) for the
/// server's share. Returns `(pre-master secret, our public point)`.
fn key_exchange(
    rng: &mut (dyn curve::rand_core::CryptoRng + Send),
    signed: &SignedKeyExchange,
) -> Result<(Zeroizing<Vec<u8>>, Vec<u8>), TlsError> {
    match signed.group {
        KeyExchangeGroup::BrainpoolP320r1 => {
            let server = curve::PublicKey::from_uncompressed(&signed.point).map_err(|e| {
                violation(
                    AlertDescription::ILLEGAL_PARAMETER,
                    format!("the server's brainpoolP320r1 key share is not a valid point: {e}"),
                )
            })?;
            let ours = curve::PrivateKey::generate(rng);
            let secret = ours.ecdh(&server);
            Ok((
                Zeroizing::new(secret.to_vec()),
                ours.public_key().to_uncompressed().to_vec(),
            ))
        }
        KeyExchangeGroup::Secp256r1 => {
            if signed.point.first() != Some(&0x04) {
                return Err(violation(
                    AlertDescription::ILLEGAL_PARAMETER,
                    "the server's P-256 key share is not an uncompressed point",
                ));
            }
            let server = p256::PublicKey::from_sec1_bytes(&signed.point).map_err(|_| {
                violation(
                    AlertDescription::ILLEGAL_PARAMETER,
                    "the server's P-256 key share is not a valid point on the curve",
                )
            })?;
            let ours =
                <p256::ecdh::EphemeralSecret as elliptic_curve::Generate>::generate_from_rng(rng);
            let secret = ours.diffie_hellman(&server);
            Ok((
                Zeroizing::new(secret.raw_secret_bytes().to_vec()),
                ours.public_key().to_sec1_bytes().to_vec(),
            ))
        }
    }
}

impl SignatureHash {
    /// The TLS hash id (RFC 5246, section 7.4.1.4.1), if it is one we accept.
    pub(crate) fn from_id(id: u8) -> Option<Self> {
        match id {
            2 => Some(Self::Sha1),
            3 => Some(Self::Sha224),
            4 => Some(Self::Sha256),
            5 => Some(Self::Sha384),
            6 => Some(Self::Sha512),
            _ => None,
        }
    }

    /// The hash id on the wire.
    pub fn id(self) -> u8 {
        match self {
            Self::Sha1 => 2,
            Self::Sha224 => 3,
            Self::Sha256 => 4,
            Self::Sha384 => 5,
            Self::Sha512 => 6,
        }
    }

    /// Hash `data`.
    pub(crate) fn digest(self, data: &[u8]) -> Vec<u8> {
        match self {
            Self::Sha1 => Sha1::digest(data).to_vec(),
            Self::Sha224 => Sha224::digest(data).to_vec(),
            Self::Sha256 => Sha256::digest(data).to_vec(),
            Self::Sha384 => Sha384::digest(data).to_vec(),
            Self::Sha512 => Sha512::digest(data).to_vec(),
        }
    }
}
