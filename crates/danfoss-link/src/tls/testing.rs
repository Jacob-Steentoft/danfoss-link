//! A TLS 1.2 test server: the server half of the handshake this crate's client speaks, for both
//! profiles, over any stream. It exists so the client can be tested without a real device, and it
//! can misbehave in one chosen way at a time, so that every check the client makes has a test
//! that makes it fail.
//!
//! It is compiled for this crate's own tests and, for other crates' tests, with the cargo feature
//! `testing`. It is **not** a secure server (it checks nothing a real server should check
//! about the client's offer, and it can break the protocol on purpose).
//!
//! The server is written from RFC 5246 (and RFC 7627 for the extended master secret), not by
//! mirroring the client: it has its own record reading and writing and its own message parsing.
//! It shares only the primitives that would otherwise be written twice in the same way: the PRF,
//! the key block, AES-GCM record protection (`tls::crypto`) and the encoding helpers
//! (`tls::wire`).

use super::{
    BoxedRng, CipherSuite, SignatureHash,
    crypto::{MasterSeed, PrfHash, RecordCipher, finished_verify_data, key_block, master_secret},
    error::{AlertDescription, AlertLevel},
    wire::{Reader, handshake_message, put_u8, put_u16, put_vec8, put_vec16, put_vec24},
};
use crate::cert::{Identity, PeerCertificate};
use crate::curve::{
    self, HashAlg,
    rand_core::{CryptoRng, Rng, UnwrapErr},
};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Which ephemeral key exchange the server does. It is independent of the profile the client
/// uses: the client accepts either on the app profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerKx {
    /// brainpoolP320r1 under group number 29 (an 81-byte point). The reference says some
    /// controllers do this on the app profile; no controller seen so far does.
    Brainpool,
    /// NIST P-256, group number 23 (a 65-byte point): the control profile always, and a
    /// controller with firmware 4.2.1797 on the app profile too. This is the
    /// default of [`ServerConfig::real_controller`] and of the fake grid.
    P256,
}

/// The steps of the handshake at which the server can drop out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    ServerHello,
    Certificate,
    ServerKeyExchange,
    ServerHelloDone,
    /// After the client's Finished, in place of our ChangeCipherSpec.
    ChangeCipherSpec,
    /// After our ChangeCipherSpec, in place of our Finished.
    Finished,
}

/// How the server's first flight is cut into records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    /// One record per handshake message.
    OneMessagePerRecord,
    /// All messages in one record.
    Coalesced,
    /// The messages joined and cut into records of at most this many bytes (so messages are
    /// split across records, and the cuts fall anywhere).
    Split(usize),
}

/// One thing the server does wrong, for negative tests.
#[derive(Clone)]
pub enum Misbehaviour {
    /// Name another group in the ServerKeyExchange (the share stays as it is).
    WrongCurveId(u16),
    /// Under group 29, send a 32-byte share (like real x25519) instead of the 81-byte point.
    ShortShareUnderId29,
    /// Send a point that is not on the curve (correctly signed).
    OffCurvePoint,
    /// Cut or pad the key share to this many bytes (correctly signed), whatever the group says:
    /// group 23 with 64 or 66 bytes, say.
    ShareOfLength(usize),
    /// Put this byte first in the key share (04 is "uncompressed"; correctly signed).
    ShareFirstByte(u8),
    /// Spoil the ServerKeyExchange signature (still well-formed DER).
    BadSkeSignature,
    /// Sign the ServerKeyExchange with another key than the certificate's.
    SkeSignedByOtherKey(Arc<Identity>),
    /// Name this hash id in the signature algorithm (the signature itself is made with SHA-256).
    UnsupportedSignatureHashId(u8),
    /// Name this signature algorithm id (not 3, ECDSA).
    NonEcdsaSignatureId(u8),
    /// Send a wrong verify_data in our Finished.
    BadFinished,
    /// Add an extension of this type to the ServerHello.
    UnsolicitedExtension(u16),
    /// Put this version in the ServerHello.
    WrongVersion(u16),
    /// Put this compression method in the ServerHello.
    Compression(u8),
    /// Send a non-empty renegotiation_info extension.
    NonEmptyRenegotiationInfo,
    /// Send the ServerKeyExchange before the Certificate.
    WrongOrder,
    /// Send the CertificateRequest before the ServerKeyExchange.
    RequestBeforeKeyExchange,
    /// Send a fatal handshake_failure alert instead of the message of this stage.
    AlertAt(Stage),
    /// Close the connection without a word instead of sending the message of this stage.
    TruncateAt(Stage),
}

/// Signs an already hashed message with some key; returns a DER ECDSA signature.
pub type DigestSigner = Box<dyn Fn(&[u8]) -> Vec<u8> + Send + Sync>;

/// A server certificate that is not brainpoolP320r1, with the means to sign with its key. Only
/// for tests against other TLS stacks: OpenSSL refuses to run TLS 1.2 with a brainpoolP320r1
/// certificate (the curve has no TLS group number), but will talk to a P-256 one.
pub struct ForeignCertificate {
    /// The certificate, DER.
    pub der: Vec<u8>,
    /// Sign an already hashed message with the certificate's key; returns a DER ECDSA signature.
    pub sign_digest: DigestSigner,
}

/// How the test server behaves.
pub struct ServerConfig {
    /// If set, this certificate and key are used instead of `identity`.
    pub foreign_certificate: Option<ForeignCertificate>,
    /// The server's certificate and key (brainpoolP320r1).
    pub identity: Arc<Identity>,
    pub kx: ServerKx,
    /// The cipher suite the server picks (any number, so an unoffered one can be tried).
    pub suite: u16,
    /// The hash for the ServerKeyExchange signature.
    pub signature_hash: SignatureHash,
    /// Ask the client for a certificate.
    pub request_client_certificate: bool,
    /// With a request: fail the handshake if the client sends none.
    pub require_client_certificate: bool,
    /// Echo the extended master secret if the client offered it.
    pub extended_master_secret: bool,
    /// The signature algorithms listed in the CertificateRequest.
    pub certificate_request_sigalgs: Vec<u16>,
    /// The signature algorithms accepted for the client's CertificateVerify. The default is
    /// only 0x0403 (ECDSA with SHA-256), which is what the reference client and the device use;
    /// other tools (OpenSSL) need more.
    pub accepted_certificate_verify: Vec<u16>,
    pub framing: Framing,
    pub misbehaviour: Option<Misbehaviour>,
    pub rng: BoxedRng,
    /// Length of the session id in the ServerHello (a controller with firmware 4.2.1797 sends none, the vendor
    /// relay 32 bytes). The content is never a resumable session.
    pub session_id_len: usize,
    /// The point formats listed in the ec_point_formats extension (controller: 0, 1, 2;
    /// relay: 0).
    pub ec_point_formats: Vec<u8>,
    /// Echo a heartbeat extension with this mode (a controller sends mode 1).
    pub heartbeat_mode: Option<u8>,
    /// Put renegotiation_info before ec_point_formats (the controller does, the relay does not).
    pub renegotiation_info_first: bool,
    /// The certificate types in the CertificateRequest.
    pub certificate_request_types: Vec<u8>,
    /// If set, the whole CertificateRequest body, as it is (a controller's and the relay's are in
    /// `tests/fixtures/captured/`); the two fields above and `certificate_request_sigalgs` then
    /// have no effect.
    pub certificate_request_body: Option<Vec<u8>>,
}

/// The CertificateRequest body the vendor relay sends (623 bytes: three certificate types, twelve
/// signature algorithms and the names of the CAs it accepts).
pub const REAL_RELAY_CERTIFICATE_REQUEST: &[u8] =
    include_bytes!("../../tests/fixtures/captured/relay_certificate_request.bin");

/// The CertificateRequest body a controller with firmware 4.2.1797 sends (38 bytes: types 1, 2
/// and 64, fifteen signature algorithms, no CA names).
pub const REAL_CONTROLLER_CERTIFICATE_REQUEST: &[u8] =
    include_bytes!("../../tests/fixtures/captured/controller_certificate_request.bin");

impl ServerConfig {
    /// A well-behaved server: AES-128-GCM, SHA-256 signature, extended master secret, no client
    /// certificate request, one record per message.
    pub fn new(identity: Arc<Identity>, kx: ServerKx) -> Self {
        Self {
            foreign_certificate: None,
            identity,
            kx,
            suite: 0xC02B,
            signature_hash: SignatureHash::Sha256,
            request_client_certificate: false,
            require_client_certificate: true,
            extended_master_secret: true,
            certificate_request_sigalgs: vec![0x0403],
            accepted_certificate_verify: vec![0x0403],
            framing: Framing::OneMessagePerRecord,
            misbehaviour: None,
            rng: Box::new(UnwrapErr(getrandom::SysRng)),
            session_id_len: 32,
            ec_point_formats: vec![0],
            heartbeat_mode: None,
            renegotiation_info_first: true,
            certificate_request_types: vec![64],
            certificate_request_body: None,
        }
    }

    /// A server that behaves like a controller with firmware 4.2.1797 (see
    /// `tests/fixtures/captured/`): TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384, key exchange on
    /// P-256 (group 23, 65-byte point) signed with SHA-512, no extended master secret, no session
    /// id, the three extensions renegotiation_info (empty), `ec_point_formats [0, 1, 2]` and
    /// heartbeat (1), and a CertificateRequest with its contents. It asks for a client
    /// certificate only if `request_client_certificate` is set afterwards. The certificate
    /// itself is `identity`'s (brainpoolP320r1).
    pub fn real_controller(identity: Arc<Identity>) -> Self {
        let mut cfg = Self::new(identity, ServerKx::P256);
        cfg.suite = 0xC02C;
        cfg.signature_hash = SignatureHash::Sha512;
        cfg.extended_master_secret = false;
        cfg.session_id_len = 0;
        cfg.ec_point_formats = vec![0, 1, 2];
        cfg.heartbeat_mode = Some(1);
        cfg.renegotiation_info_first = true;
        cfg.certificate_request_body = Some(REAL_CONTROLLER_CERTIFICATE_REQUEST.to_vec());
        cfg
    }

    /// A server that behaves like the vendor relay: AES-256-GCM, P-256 key
    /// exchange signed with SHA-256, **no** extended master secret although the client offers it,
    /// a 32-byte session id, `ec_point_formats [0]` then renegotiation_info, and the
    /// relay's 623-byte CertificateRequest.
    pub fn real_relay(identity: Arc<Identity>) -> Self {
        let mut cfg = Self::new(identity, ServerKx::P256);
        cfg.suite = 0xC02C;
        cfg.signature_hash = SignatureHash::Sha256;
        cfg.extended_master_secret = false;
        cfg.session_id_len = 32;
        cfg.ec_point_formats = vec![0];
        cfg.renegotiation_info_first = false;
        cfg.certificate_request_body = Some(REAL_RELAY_CERTIFICATE_REQUEST.to_vec());
        cfg
    }
}

/// What can stop the test server.
#[derive(Debug)]
pub enum ServerError {
    Io(std::io::Error),
    /// The client broke the rules (the text says how).
    Client(String),
    /// The client sent this alert.
    Alert {
        level: AlertLevel,
        description: AlertDescription,
    },
    /// The server stopped on purpose, as configured by [`Misbehaviour`].
    Aborted,
    /// The client closed the connection without close_notify.
    Truncated,
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "test server I/O error: {e}"),
            Self::Client(m) => write!(f, "the client broke the protocol: {m}"),
            Self::Alert { level, description } => {
                write!(f, "the client sent a {level} alert: {description}")
            }
            Self::Aborted => f.write_str("the test server stopped on purpose"),
            Self::Truncated => f.write_str("the client closed without close_notify"),
        }
    }
}

impl std::error::Error for ServerError {}

impl From<std::io::Error> for ServerError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<super::wire::DecodeError> for ServerError {
    fn from(e: super::wire::DecodeError) -> Self {
        Self::Client(e.0)
    }
}

fn client_broke(message: impl Into<String>) -> ServerError {
    ServerError::Client(message.into())
}

/// What the client's ClientHello said.
#[derive(Debug, Clone)]
pub struct ClientHelloInfo {
    /// The whole handshake message, as received.
    pub raw: Vec<u8>,
    pub version: u16,
    pub random: [u8; 32],
    pub session_id: Vec<u8>,
    pub cipher_suites: Vec<u16>,
    pub compression_methods: Vec<u8>,
    /// Extension types and bodies, in order.
    pub extensions: Vec<(u16, Vec<u8>)>,
}

impl ClientHelloInfo {
    fn parse(message: &[u8]) -> Result<Self, ServerError> {
        let mut r = Reader::new(&message[4..], "ClientHello");
        let version = r.u16()?;
        let random: [u8; 32] = r.take(32)?.try_into().expect("32 bytes");
        let session_id = r.vec8()?.to_vec();
        let suites = r.vec16()?;
        if suites.len() % 2 != 0 {
            return Err(client_broke("an odd-length cipher suite list"));
        }
        let cipher_suites = suites
            .chunks(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        let compression_methods = r.vec8()?.to_vec();
        let mut extensions = Vec::new();
        if r.remaining() > 0 {
            let block = r.vec16()?;
            let mut e = Reader::new(block, "the ClientHello extensions");
            while e.remaining() > 0 {
                let t = e.u16()?;
                extensions.push((t, e.vec16()?.to_vec()));
            }
        }
        r.finish()?;
        Ok(Self {
            raw: message.to_vec(),
            version,
            random,
            session_id,
            cipher_suites,
            compression_methods,
            extensions,
        })
    }

    /// The body of the extension of this type, if present.
    pub fn extension(&self, ext_type: u16) -> Option<&[u8]> {
        self.extensions
            .iter()
            .find(|(t, _)| *t == ext_type)
            .map(|(_, b)| b.as_slice())
    }
}

/// The server's ephemeral key.
enum Ephemeral {
    Brainpool(curve::PrivateKey),
    P256(p256::ecdh::EphemeralSecret),
}

/// A server connection after its handshake. Offers application data in both directions and
/// ways to break the connection on purpose.
pub struct TestServer<S> {
    io: S,
    inbuf: Vec<u8>,
    hs_pending: Vec<u8>,
    reader: Option<RecordCipher>,
    writer: Option<RecordCipher>,
    transcript: Vec<u8>,
    client_hello: ClientHelloInfo,
    client_certificate: Option<PeerCertificate>,
    suite: CipherSuite,
    app_pending: Vec<u8>,
    peer_closed: bool,
    /// No record has been read yet (the ClientHello record may carry 0x0301).
    first_record: bool,
}

const CT_CCS: u8 = 20;
const CT_ALERT: u8 = 21;
const CT_HANDSHAKE: u8 = 22;
const CT_DATA: u8 = 23;

impl<S: AsyncRead + AsyncWrite + Unpin> TestServer<S> {
    // ------------------------------------------------------------ low level

    async fn fill(&mut self, n: usize) -> Result<(), ServerError> {
        while self.inbuf.len() < n {
            if self.io.read_buf(&mut self.inbuf).await? == 0 {
                return Err(ServerError::Truncated);
            }
        }
        Ok(())
    }

    /// The next record, decrypted if the keys are on.
    async fn read_record(&mut self) -> Result<(u8, Vec<u8>), ServerError> {
        self.fill(5).await?;
        let ct = self.inbuf[0];
        let version = u16::from_be_bytes([self.inbuf[1], self.inbuf[2]]);
        let len = usize::from(u16::from_be_bytes([self.inbuf[3], self.inbuf[4]]));
        // The reference client (and so ours) sends 0x0301 on the app profile's ClientHello record
        // only and 0x0303 on every other record, the first record of the control profile included.
        // Checked here because the AAD of encrypted records uses a fixed 0x0303, so a wrong
        // version in the header would not be noticed by the cipher.
        if !(version == 0x0303 || (self.first_record && version == 0x0301)) {
            return Err(client_broke(format!(
                "a record of type {ct} with version 0x{version:04X}"
            )));
        }
        self.first_record = false;
        self.fill(5 + len).await?;
        let fragment: Vec<u8> = self.inbuf[5..5 + len].to_vec();
        self.inbuf.drain(..5 + len);
        let data = match &mut self.reader {
            None => fragment,
            Some(c) => c
                .open(ct, &fragment)
                .map_err(|e| client_broke(format!("a record that does not decrypt ({e:?})")))?,
        };
        Ok((ct, data))
    }

    async fn write_record(&mut self, ct: u8, data: &[u8]) -> Result<(), ServerError> {
        for chunk in data.chunks(16384) {
            let fragment = match &mut self.writer {
                None => chunk.to_vec(),
                Some(c) => c.seal(ct, chunk).expect("sequence number in range"),
            };
            self.write_raw_record(ct, &fragment).await?;
        }
        Ok(())
    }

    async fn write_raw_record(&mut self, ct: u8, fragment: &[u8]) -> Result<(), ServerError> {
        let mut out = vec![ct, 3, 3];
        out.extend_from_slice(&(fragment.len() as u16).to_be_bytes());
        out.extend_from_slice(fragment);
        self.io.write_all(&out).await?;
        Ok(())
    }

    /// The next whole handshake message (header included).
    async fn read_handshake(&mut self) -> Result<Vec<u8>, ServerError> {
        loop {
            if self.hs_pending.len() >= 4 {
                let len = (usize::from(self.hs_pending[1]) << 16)
                    | (usize::from(self.hs_pending[2]) << 8)
                    | usize::from(self.hs_pending[3]);
                if self.hs_pending.len() >= 4 + len {
                    return Ok(self.hs_pending.drain(..4 + len).collect());
                }
            }
            let (ct, data) = self.read_record().await?;
            match ct {
                CT_HANDSHAKE => self.hs_pending.extend_from_slice(&data),
                CT_ALERT => return Err(alert_error(&data)),
                other => {
                    return Err(client_broke(format!(
                        "record type {other} where a handshake message was due"
                    )));
                }
            }
        }
    }

    // ------------------------------------------------------------ handshake

    /// Do the server side of the handshake. Returns the connection for application data, or
    /// an error: the client's mistake, or [`ServerError::Aborted`] when a [`Misbehaviour`] ended
    /// the handshake on purpose.
    pub async fn accept(io: S, mut cfg: ServerConfig) -> Result<Self, ServerError> {
        let mut s = Self {
            io,
            inbuf: Vec::new(),
            hs_pending: Vec::new(),
            reader: None,
            writer: None,
            transcript: Vec::new(),
            client_hello: ClientHelloInfo {
                raw: Vec::new(),
                version: 0,
                random: [0; 32],
                session_id: Vec::new(),
                cipher_suites: Vec::new(),
                compression_methods: Vec::new(),
                extensions: Vec::new(),
            },
            client_certificate: None,
            suite: CipherSuite::EcdheEcdsaAes128GcmSha256,
            app_pending: Vec::new(),
            peer_closed: false,
            first_record: true,
        };

        // ClientHello
        let msg = s.read_handshake().await?;
        if msg[0] != 1 {
            return Err(client_broke(format!(
                "handshake type {} instead of ClientHello",
                msg[0]
            )));
        }
        s.transcript.extend_from_slice(&msg);
        s.client_hello = ClientHelloInfo::parse(&msg)?;
        let client_random = s.client_hello.random;

        let mut server_random = [0u8; 32];
        cfg.rng.fill_bytes(&mut server_random);
        let ems = cfg.extended_master_secret
            && s.client_hello
                .extension(super::hello::EXT_EXTENDED_MASTER_SECRET)
                .is_some();
        let mis = cfg.misbehaviour.clone();

        // The server's first flight, as (stage, message) pairs.
        let server_hello = handshake_message(2, &server_hello_body(&cfg, &server_random, ems));
        let certificate = {
            let mut list = Vec::new();
            match &cfg.foreign_certificate {
                Some(f) => put_vec24(&mut list, &f.der),
                None => put_vec24(&mut list, cfg.identity.certificate().der()),
            }
            let mut body = Vec::new();
            put_vec24(&mut body, &list);
            handshake_message(11, &body)
        };
        let (ske, ephemeral) = server_key_exchange(&mut cfg, &client_random, &server_random);
        let ske = handshake_message(12, &ske);
        let request = cfg.request_client_certificate.then(|| {
            if let Some(body) = &cfg.certificate_request_body {
                return handshake_message(13, body);
            }
            let mut body = Vec::new();
            put_vec8(&mut body, &cfg.certificate_request_types);
            let sigalgs: Vec<u8> = cfg
                .certificate_request_sigalgs
                .iter()
                .flat_map(|a| a.to_be_bytes())
                .collect();
            put_vec16(&mut body, &sigalgs);
            put_vec16(&mut body, &[]); // no CA names
            handshake_message(13, &body)
        });
        let done = handshake_message(14, &[]);

        let mut flight: Vec<(Stage, Vec<u8>)> = vec![(Stage::ServerHello, server_hello)];
        match &mis {
            Some(Misbehaviour::WrongOrder) => {
                flight.push((Stage::ServerKeyExchange, ske));
                flight.push((Stage::Certificate, certificate));
            }
            Some(Misbehaviour::RequestBeforeKeyExchange) => {
                flight.push((Stage::Certificate, certificate));
                if let Some(r) = request.clone() {
                    flight.push((Stage::ServerKeyExchange, r));
                }
                flight.push((Stage::ServerKeyExchange, ske));
            }
            _ => {
                flight.push((Stage::Certificate, certificate));
                flight.push((Stage::ServerKeyExchange, ske));
                if let Some(r) = request {
                    flight.push((Stage::ServerKeyExchange, r));
                }
            }
        }
        flight.push((Stage::ServerHelloDone, done));
        s.send_flight(flight, cfg.framing, mis.as_ref()).await?;

        // Client flight: [Certificate] ClientKeyExchange [CertificateVerify]
        let mut next = s.read_handshake().await?;
        let mut client_cert_present = false;
        if cfg.request_client_certificate {
            if next[0] != 11 {
                return Err(client_broke(
                    "the client did not answer the CertificateRequest with a Certificate",
                ));
            }
            s.transcript.extend_from_slice(&next);
            client_cert_present = s.read_client_certificate(&next[4..])?;
            if !client_cert_present && cfg.require_client_certificate {
                s.fail_with(AlertDescription::HANDSHAKE_FAILURE).await;
                return Err(client_broke("the client sent no certificate"));
            }
            next = s.read_handshake().await?;
        }
        if next[0] != 16 {
            return Err(client_broke(format!(
                "handshake type {} instead of ClientKeyExchange",
                next[0]
            )));
        }
        s.transcript.extend_from_slice(&next);
        let suite =
            CipherSuite::from_id(cfg.suite).unwrap_or(CipherSuite::EcdheEcdsaAes128GcmSha256);
        let hash: PrfHash = suite.prf_hash();
        s.suite = suite;
        let premaster = premaster_secret(ephemeral, &next[4..])?;
        let master = if ems {
            let session_hash = hash.digest(&s.transcript);
            master_secret(hash, &premaster, MasterSeed::SessionHash(&session_hash))
        } else {
            master_secret(
                hash,
                &premaster,
                MasterSeed::Randoms {
                    client_random: &client_random,
                    server_random: &server_random,
                },
            )
        };
        if client_cert_present {
            let cv = s.read_handshake().await?;
            if cv[0] != 15 {
                return Err(client_broke(format!(
                    "handshake type {} instead of CertificateVerify",
                    cv[0]
                )));
            }
            s.check_certificate_verify(&cv[4..], &cfg.accepted_certificate_verify)?;
            s.transcript.extend_from_slice(&cv);
        }
        let keys = key_block(suite, &master, &client_random, &server_random);

        // Client ChangeCipherSpec and Finished
        if !s.hs_pending.is_empty() {
            return Err(client_broke("handshake bytes before the ChangeCipherSpec"));
        }
        let (ct, data) = s.read_record().await?;
        if ct != CT_CCS || data != [1] {
            return Err(client_broke(
                "no ChangeCipherSpec after the client's handshake messages",
            ));
        }
        s.reader = Some(RecordCipher::new(suite, &keys.client_key, keys.client_iv));
        let fin = s.read_handshake().await?;
        let expected = finished_verify_data(hash, &master, b"client finished", &s.transcript);
        if fin[0] != 20 || fin.len() != 16 || fin[4..] != expected[..] {
            s.fail_with(AlertDescription::DECRYPT_ERROR).await;
            return Err(client_broke("the client's Finished message is wrong"));
        }
        s.transcript.extend_from_slice(&fin);

        // Our ChangeCipherSpec and Finished
        if s.misbehaves_at(mis.as_ref(), Stage::ChangeCipherSpec)
            .await?
        {
            return Err(ServerError::Aborted);
        }
        s.write_record(CT_CCS, &[1]).await?;
        s.writer = Some(RecordCipher::new(suite, &keys.server_key, keys.server_iv));
        if s.misbehaves_at(mis.as_ref(), Stage::Finished).await? {
            return Err(ServerError::Aborted);
        }
        let mut verify = finished_verify_data(hash, &master, b"server finished", &s.transcript);
        if matches!(mis, Some(Misbehaviour::BadFinished)) {
            verify[0] ^= 0x01;
        }
        s.write_record(CT_HANDSHAKE, &handshake_message(20, &verify))
            .await?;
        s.io.flush().await?;
        Ok(s)
    }

    /// Send the first flight, honouring the framing and the stage hooks.
    async fn send_flight(
        &mut self,
        flight: Vec<(Stage, Vec<u8>)>,
        framing: Framing,
        mis: Option<&Misbehaviour>,
    ) -> Result<(), ServerError> {
        let mut queued: Vec<Vec<u8>> = Vec::new();
        for (stage, message) in flight {
            if self.misbehaves_before(mis, stage) {
                self.flush_queue(&mut queued, framing).await?;
                self.misbehaves_at(mis, stage).await?;
                return Err(ServerError::Aborted);
            }
            self.transcript.extend_from_slice(&message);
            queued.push(message);
        }
        self.flush_queue(&mut queued, framing).await?;
        self.io.flush().await?;
        Ok(())
    }

    fn misbehaves_before(&self, mis: Option<&Misbehaviour>, stage: Stage) -> bool {
        matches!(mis, Some(Misbehaviour::AlertAt(at) | Misbehaviour::TruncateAt(at)) if *at == stage)
    }

    async fn flush_queue(
        &mut self,
        queued: &mut Vec<Vec<u8>>,
        framing: Framing,
    ) -> Result<(), ServerError> {
        let messages = std::mem::take(queued);
        match framing {
            Framing::OneMessagePerRecord => {
                for m in &messages {
                    self.write_record(CT_HANDSHAKE, m).await?;
                }
            }
            Framing::Coalesced => {
                let all: Vec<u8> = messages.concat();
                self.write_record(CT_HANDSHAKE, &all).await?;
            }
            Framing::Split(n) => {
                let all: Vec<u8> = messages.concat();
                for piece in all.chunks(n.max(1)) {
                    self.write_record(CT_HANDSHAKE, piece).await?;
                }
            }
        }
        Ok(())
    }

    /// If the misbehaviour says to drop out at this stage, do (alert or silence) and say so.
    async fn misbehaves_at(
        &mut self,
        mis: Option<&Misbehaviour>,
        stage: Stage,
    ) -> Result<bool, ServerError> {
        match mis {
            Some(Misbehaviour::AlertAt(at)) if *at == stage => {
                self.send_alert(AlertLevel::Fatal, AlertDescription::HANDSHAKE_FAILURE)
                    .await?;
                self.io.shutdown().await.ok();
                Ok(true)
            }
            Some(Misbehaviour::TruncateAt(at)) if *at == stage => {
                self.io.shutdown().await.ok();
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn fail_with(&mut self, description: AlertDescription) {
        let _ = self.send_alert(AlertLevel::Fatal, description).await;
    }

    /// Read the client's Certificate message body. Returns whether it holds a certificate.
    fn read_client_certificate(&mut self, body: &[u8]) -> Result<bool, ServerError> {
        let mut r = Reader::new(body, "the client's Certificate");
        let list = r.vec24()?;
        r.finish()?;
        if list.is_empty() {
            return Ok(false);
        }
        let mut entries = Reader::new(list, "the client's certificate list");
        let first = entries.vec24()?;
        entries.finish()?; // the client sends exactly one certificate
        self.client_certificate = Some(
            PeerCertificate::from_der(first)
                .map_err(|e| client_broke(format!("the client's certificate: {e}")))?,
        );
        Ok(true)
    }

    /// CertificateVerify (RFC 5246, section 7.4.8): the signature algorithm must be one of
    /// `accepted`; the signature is over the hash named there of everything handshaken so far.
    /// The device (and the reference client) use 0x0403, ECDSA with SHA-256, whatever the
    /// cipher suite.
    fn check_certificate_verify(&self, body: &[u8], accepted: &[u16]) -> Result<(), ServerError> {
        let mut r = Reader::new(body, "the CertificateVerify");
        let alg = r.u16()?;
        let signature = r.vec16()?;
        r.finish()?;
        let hash = SignatureHash::from_id((alg >> 8) as u8).filter(|_| alg & 0xFF == 3);
        let (true, Some(hash)) = (accepted.contains(&alg), hash) else {
            return Err(client_broke(format!(
                "CertificateVerify algorithm 0x{alg:04X}, expected one of {accepted:04X?}"
            )));
        };
        let digest = hash.digest(&self.transcript);
        self.client_certificate
            .as_ref()
            .expect("checked by the caller")
            .public_key()
            .verify_prehash(&digest, signature)
            .map_err(|e| client_broke(format!("the CertificateVerify signature is wrong: {e}")))
    }

    // ---------------------------------------------------------- after the handshake

    /// The ClientHello the client sent.
    pub fn client_hello(&self) -> &ClientHelloInfo {
        &self.client_hello
    }

    /// The certificate the client sent, if it was asked and sent one (its CertificateVerify has
    /// been checked).
    pub fn client_certificate(&self) -> Option<&PeerCertificate> {
        self.client_certificate.as_ref()
    }

    /// The cipher suite in use.
    pub fn suite(&self) -> CipherSuite {
        self.suite
    }

    /// Read application data. `Ok(0)` after the client's `close_notify`; a client that vanishes
    /// without it is [`ServerError::Truncated`]; an alert is [`ServerError::Alert`].
    pub async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ServerError> {
        while self.app_pending.is_empty() {
            if self.peer_closed {
                return Ok(0);
            }
            let (ct, data) = self.read_record().await?;
            match ct {
                CT_DATA => self.app_pending = data,
                CT_ALERT => match &data[..] {
                    [1, 0] => self.peer_closed = true,
                    _ => return Err(alert_error(&data)),
                },
                other => {
                    return Err(client_broke(format!(
                        "record type {other} in the data phase"
                    )));
                }
            }
        }
        let n = buf.len().min(self.app_pending.len());
        buf[..n].copy_from_slice(&self.app_pending[..n]);
        self.app_pending.drain(..n);
        Ok(n)
    }

    /// Read exactly `buf.len()` bytes.
    pub async fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), ServerError> {
        let mut filled = 0;
        while filled < buf.len() {
            let n = self.read(&mut buf[filled..]).await?;
            if n == 0 {
                return Err(ServerError::Truncated);
            }
            filled += n;
        }
        Ok(())
    }

    /// Write application data.
    pub async fn write_all(&mut self, data: &[u8]) -> Result<(), ServerError> {
        self.write_record(CT_DATA, data).await?;
        self.io.flush().await?;
        Ok(())
    }

    /// Send `close_notify` and close our side.
    pub async fn shutdown(&mut self) -> Result<(), ServerError> {
        self.send_alert(AlertLevel::Warning, AlertDescription::CLOSE_NOTIFY)
            .await?;
        self.io.shutdown().await?;
        Ok(())
    }

    /// Send any alert.
    pub async fn send_alert(
        &mut self,
        level: AlertLevel,
        description: AlertDescription,
    ) -> Result<(), ServerError> {
        self.write_record(CT_ALERT, &[level.to_u8(), description.0])
            .await?;
        self.io.flush().await?;
        Ok(())
    }

    /// Close the connection without any alert (a truncation).
    pub async fn drop_connection(&mut self) {
        self.io.shutdown().await.ok();
    }

    /// Send a data record with one ciphertext bit flipped.
    pub async fn send_corrupted(&mut self, data: &[u8]) -> Result<(), ServerError> {
        let cipher = self.writer.as_mut().expect("encryption is on");
        let mut fragment = cipher
            .seal(CT_DATA, data)
            .expect("sequence number in range");
        let middle = fragment.len() / 2;
        fragment[middle] ^= 0x01;
        self.write_raw_record(CT_DATA, &fragment).await?;
        self.io.flush().await?;
        Ok(())
    }

    /// Send a data record, then the very same bytes again (a replay).
    pub async fn send_replayed(&mut self, data: &[u8]) -> Result<(), ServerError> {
        let cipher = self.writer.as_mut().expect("encryption is on");
        let fragment = cipher
            .seal(CT_DATA, data)
            .expect("sequence number in range");
        self.write_raw_record(CT_DATA, &fragment).await?;
        self.write_raw_record(CT_DATA, &fragment).await?;
        self.io.flush().await?;
        Ok(())
    }

    /// Send an authentic data record whose plaintext is `len` bytes (more than 16384: too big).
    pub async fn send_oversized(&mut self, len: usize) -> Result<(), ServerError> {
        let cipher = self.writer.as_mut().expect("encryption is on");
        let fragment = cipher
            .seal(CT_DATA, &vec![b'x'; len])
            .expect("sequence number in range");
        self.write_raw_record(CT_DATA, &fragment).await?;
        self.io.flush().await?;
        Ok(())
    }

    /// Send a HelloRequest (a request to renegotiate).
    pub async fn send_hello_request(&mut self) -> Result<(), ServerError> {
        self.write_record(CT_HANDSHAKE, &handshake_message(0, &[]))
            .await?;
        self.io.flush().await?;
        Ok(())
    }

    /// Send bytes exactly as given, no record framing added.
    pub async fn send_raw(&mut self, bytes: &[u8]) -> Result<(), ServerError> {
        self.io.write_all(bytes).await?;
        self.io.flush().await?;
        Ok(())
    }

    /// Send a valid (encrypted) record of the given content type.
    pub async fn send_record_of_type(
        &mut self,
        content_type: u8,
        data: &[u8],
    ) -> Result<(), ServerError> {
        self.write_record(content_type, data).await?;
        self.io.flush().await?;
        Ok(())
    }

    /// Give back the stream.
    pub fn into_inner(self) -> S {
        self.io
    }
}

fn alert_error(data: &[u8]) -> ServerError {
    match data {
        [level, description] => ServerError::Alert {
            level: AlertLevel::from_u8(*level),
            description: AlertDescription(*description),
        },
        _ => client_broke("a malformed alert"),
    }
}

/// The ServerHello body for the configuration.
fn server_hello_body(cfg: &ServerConfig, server_random: &[u8; 32], ems: bool) -> Vec<u8> {
    let mut body = Vec::new();
    let version = match &cfg.misbehaviour {
        Some(Misbehaviour::WrongVersion(v)) => *v,
        _ => 0x0303,
    };
    put_u16(&mut body, version);
    body.extend_from_slice(server_random);
    put_vec8(&mut body, &vec![0x5a; cfg.session_id_len]); // a session id we will never resume
    put_u16(&mut body, cfg.suite);
    put_u8(
        &mut body,
        match &cfg.misbehaviour {
            Some(Misbehaviour::Compression(c)) => *c,
            _ => 0,
        },
    );
    let mut exts = Vec::new();
    let mut ext = |t: u16, b: &[u8]| {
        put_u16(&mut exts, t);
        put_vec16(&mut exts, b);
    };
    let renegotiation: &[u8] = match &cfg.misbehaviour {
        Some(Misbehaviour::NonEmptyRenegotiationInfo) => &[0x03, 1, 2, 3],
        _ => &[0x00],
    };
    let mut formats = Vec::new();
    put_vec8(&mut formats, &cfg.ec_point_formats);
    if cfg.renegotiation_info_first {
        ext(super::hello::EXT_RENEGOTIATION_INFO, renegotiation);
        ext(super::hello::EXT_EC_POINT_FORMATS, &formats);
    } else {
        ext(super::hello::EXT_EC_POINT_FORMATS, &formats);
        ext(super::hello::EXT_RENEGOTIATION_INFO, renegotiation);
    }
    if let Some(mode) = cfg.heartbeat_mode {
        ext(super::hello::EXT_HEARTBEAT, &[mode]);
    }
    if ems {
        ext(super::hello::EXT_EXTENDED_MASTER_SECRET, &[]);
    }
    if let Some(Misbehaviour::UnsolicitedExtension(t)) = &cfg.misbehaviour {
        ext(*t, &[]);
    }
    put_vec16(&mut body, &exts);
    body
}

/// The ServerKeyExchange body, signed, plus the ephemeral key. Applies the misbehaviours that
/// change the key exchange.
fn server_key_exchange(
    cfg: &mut ServerConfig,
    client_random: &[u8; 32],
    server_random: &[u8; 32],
) -> (Vec<u8>, Ephemeral) {
    let rng: &mut (dyn CryptoRng + Send) = &mut *cfg.rng;
    let (mut group, mut point, ephemeral) = match cfg.kx {
        ServerKx::Brainpool => {
            let key = curve::PrivateKey::generate(rng);
            (
                29u16,
                key.public_key().to_uncompressed().to_vec(),
                Ephemeral::Brainpool(key),
            )
        }
        ServerKx::P256 => {
            let secret =
                <p256::ecdh::EphemeralSecret as elliptic_curve::Generate>::generate_from_rng(rng);
            let point = secret.public_key().to_sec1_bytes().to_vec();
            (23u16, point, Ephemeral::P256(secret))
        }
    };
    match &cfg.misbehaviour {
        Some(Misbehaviour::WrongCurveId(id)) => group = *id,
        Some(Misbehaviour::ShortShareUnderId29) => {
            group = 29;
            point = vec![0x09; 32];
        }
        Some(Misbehaviour::OffCurvePoint) => {
            let last = point.len() - 1;
            point[last] ^= 0x01;
        }
        Some(Misbehaviour::ShareOfLength(n)) => point.resize(*n, 0x11),
        Some(Misbehaviour::ShareFirstByte(b)) => point[0] = *b,
        _ => {}
    }
    let mut params = vec![3];
    put_u16(&mut params, group);
    put_vec8(&mut params, &point);

    let mut signed = client_random.to_vec();
    signed.extend_from_slice(server_random);
    signed.extend_from_slice(&params);
    let digest = cfg.signature_hash.digest(&signed);
    let key = match &cfg.misbehaviour {
        Some(Misbehaviour::SkeSignedByOtherKey(other)) => other.key(),
        _ => cfg.identity.key(),
    };
    let mut signature = match &cfg.foreign_certificate {
        Some(f) => (f.sign_digest)(&digest),
        None => key.sign_prehash(HashAlg::Sha256, &digest),
    };
    if matches!(cfg.misbehaviour, Some(Misbehaviour::BadSkeSignature)) {
        // The last byte is the end of s: still a well-formed signature, but not the right one.
        let last = signature.len() - 1;
        signature[last] ^= 0x01;
    }
    let hash_id = match &cfg.misbehaviour {
        Some(Misbehaviour::UnsupportedSignatureHashId(h)) => *h,
        _ => cfg.signature_hash.id(),
    };
    let sig_id = match &cfg.misbehaviour {
        Some(Misbehaviour::NonEcdsaSignatureId(s)) => *s,
        _ => 3,
    };
    let mut body = params;
    put_u8(&mut body, hash_id);
    put_u8(&mut body, sig_id);
    put_vec16(&mut body, &signature);
    (body, ephemeral)
}

/// The shared secret from our ephemeral key and the client's share (the x coordinate).
fn premaster_secret(
    ephemeral: Ephemeral,
    client_key_exchange: &[u8],
) -> Result<zeroize::Zeroizing<Vec<u8>>, ServerError> {
    let mut r = Reader::new(client_key_exchange, "ClientKeyExchange");
    let share = r.vec8()?;
    r.finish()?;
    match ephemeral {
        Ephemeral::Brainpool(ours) => {
            let theirs = curve::PublicKey::from_uncompressed(share)
                .map_err(|e| client_broke(format!("the client's brainpool share: {e}")))?;
            Ok(zeroize::Zeroizing::new(ours.ecdh(&theirs).to_vec()))
        }
        Ephemeral::P256(ours) => {
            let theirs = p256::PublicKey::from_sec1_bytes(share)
                .map_err(|_| client_broke("the client's P-256 share is not a point"))?;
            Ok(zeroize::Zeroizing::new(
                ours.diffie_hellman(&theirs).raw_secret_bytes().to_vec(),
            ))
        }
    }
}
