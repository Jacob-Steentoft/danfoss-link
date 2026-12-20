//! A TLS 1.2 client for the Danfoss Link protocol: ECDSA certificates on brainpoolP320r1 with the
//! curve spelled out, and a ClientHello byte-identical to the app's. It implements only what that
//! protocol uses. The reference says some controllers also do their key exchange on
//! brainpoolP320r1 under the TLS group number 29 (the number of x25519); a controller with firmware
//! 4.2.1797 does not (see below).
//!
//! The logic is translated from `custom_components/danfoss_link/api/tls.py` of the reference
//! integration (see `NOTICE.md`), which is known to work against the device, and tightened
//! where TLS allows. What is supported:
//!
//! * TLS 1.2 only, cipher suites `TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256` (0xC02B) and
//!   `..._AES_256_GCM_SHA384` (0xC02C), a full handshake with ECDSA certificates on
//!   brainpoolP320r1, optionally with the extended master secret (RFC 7627, control profile);
//! * a client certificate, sent when the server asks for one;
//! * no resumption, no session tickets, no renegotiation (a HelloRequest is answered with a
//!   `no_renegotiation` warning and ignored), no heartbeat answers, no compression.
//!
//! The two profiles ([`Profile`]) differ in the ClientHello and in the key exchange: the app
//! profile (the tunnel to the controller) accepts ECDHE on NIST P-256 (group 23, a 65-byte point:
//! what a controller with firmware 4.2.1797 does) or on brainpoolP320r1 under group number 29 (an
//! 81-byte point: what the reference describes; never seen); the control profile (the vendor's
//! relay) does ECDHE on NIST P-256 only and offers the extended master secret (the vendor relay does
//! not use it). [`Negotiated::group`] says which was used.
//!
//! **Who is on the other end** is decided by a [`PeerPolicy`], checked right after the server's
//! Certificate message: either the certificate's public key info must equal a pinned value, or any
//! certificate is accepted and the caller looks at [`TlsStream::peer_certificate`] afterwards (for
//! the first pairing). There is no certificate chain validation, as in the reference: the vendor's
//! CA is not something this client trusts, only a pinned key is.
//!
//! Where this is stricter than the Python:
//! the server's messages must come in the standard order (the Python takes any order);
//! the ServerHello is checked against what we offered (cipher, compression, extensions); the
//! record versions and sizes are enforced; alerts are read properly (the Python stops at the first
//! alert it sees and ignores handshake messages in the data phase); the server's Finished must be
//! exactly one message in its own record.
//! Where it reproduces the Python exactly: the point-format extension of the app
//! hello, the CertificateVerify that always uses SHA-256 with signature algorithm 0x0403, and the
//! client flight sent as one record. See the comments at each place.

mod crypto;
mod error;
mod handshake;
mod hello;
mod record;
mod stream;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod wire;

#[cfg(test)]
mod tests;

pub use crypto::CipherSuite;
pub use error::{AlertDescription, AlertLevel, TlsError};
pub use stream::TlsStream;

use crate::cert::Identity;
use crate::curve::rand_core::{CryptoRng, UnwrapErr};
use std::sync::Arc;

/// Which of the two connections this is. They differ in the ClientHello and the key exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// The tunnel to the controller: the app's ClientHello; the key exchange is secp256r1 (group
    /// 23, as a controller with firmware 4.2.1797 does) or brainpoolP320r1 under group 29 (as the reference
    /// describes); the groups the hello offers are the app's whole list.
    App,
    /// The connection to the vendor's relay: a ClientHello with SNI and the extended master
    /// secret, ECDHE on NIST P-256.
    Control,
}

/// Who may be on the other end (decided right after the Certificate message).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerPolicy {
    /// The certificate's `SubjectPublicKeyInfo` (DER, as in [`crate::cert::PeerCertificate::spki_der`])
    /// must be exactly these bytes.
    Pinned(Vec<u8>),
    /// Any certificate with a brainpoolP320r1 key is accepted; the caller reads
    /// [`TlsStream::peer_certificate`] and decides (first pairing, first contact with the relay).
    AcceptAndReport,
}

/// The key exchange group that was used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyExchangeGroup {
    /// brainpoolP320r1, sent as group number 29. Only the app profile accepts it; a controller
    /// with firmware 4.2.1797 does not use it.
    BrainpoolP320r1,
    /// NIST P-256 (secp256r1), group number 23, a 65-byte point: the control profile's group and
    /// what a controller with firmware 4.2.1797 uses on the app profile too.
    Secp256r1,
}

/// The hash the server named for its ServerKeyExchange signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureHash {
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
}

/// What was agreed, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Negotiated {
    pub cipher_suite: CipherSuite,
    pub group: KeyExchangeGroup,
    /// The hash of the server's ServerKeyExchange signature.
    pub signature_hash: SignatureHash,
    /// Whether the extended master secret (RFC 7627) is in use.
    pub extended_master_secret: bool,
}

/// The random source type: any cryptographically secure generator of the `rand_core` 0.10 family.
pub type BoxedRng = Box<dyn CryptoRng + Send>;

/// How to connect.
pub struct TlsConfig {
    pub profile: Profile,
    /// The host name for the SNI extension (control profile only; ignored for the app profile,
    /// which sends none). At most 255 bytes.
    pub server_name: Option<String>,
    /// Our certificate and key, sent if the server asks for a client certificate. Without one,
    /// an empty Certificate message is sent in answer to a request.
    pub identity: Option<Arc<Identity>>,
    pub peer_policy: PeerPolicy,
    /// Where the random numbers come from. [`TlsConfig::new`] uses the operating system's.
    pub rng: BoxedRng,
    /// Bytes the caller already read off the stream that belong to TLS (the reference's
    /// `initial_data`); normally empty.
    pub initial_data: Vec<u8>,
}

impl TlsConfig {
    /// A configuration with the operating system's random numbers, no identity, no server name.
    pub fn new(profile: Profile, peer_policy: PeerPolicy) -> Self {
        Self {
            profile,
            server_name: None,
            identity: None,
            peer_policy,
            rng: Box::new(UnwrapErr(getrandom::SysRng)),
            initial_data: Vec::new(),
        }
    }

    /// Set the host name for SNI.
    pub fn with_server_name(mut self, name: impl Into<String>) -> Self {
        self.server_name = Some(name.into());
        self
    }

    /// Set our certificate and key.
    pub fn with_identity(mut self, identity: Arc<Identity>) -> Self {
        self.identity = Some(identity);
        self
    }

    /// Use another random source (tests use a deterministic one).
    pub fn with_rng(mut self, rng: impl CryptoRng + Send + 'static) -> Self {
        self.rng = Box::new(rng);
        self
    }
}
