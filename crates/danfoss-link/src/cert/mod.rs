//! Keys and certificates for the Danfoss Link protocol.
//!
//! What the device wants from us, in the words of the reverse-engineered connection notes of the
//! Python integration this is translated from (spec section 4.1):
//!
//! > The CC accepts us only if (`mdg_mdg_peer_comm.lua check_socket`): 1. we present a cert;
//! > 2. `subject_key_identifier(cert) == colonize(lowercase_hex(SHA1(subjectPublicKey BIT STRING)))`
//! > ... i.e. SKI must be the RFC 5280 method-1 hash; 3. the SKI is in the CC's pairing DB **and**
//! > the cert's public key (PEM) equals the stored one.
//!
//! So this module can:
//! * make our own identity: a brainpoolP320r1 key and a self-signed certificate like the one the
//!   Danfoss app makes ([`Identity::generate`]);
//! * save and load that identity as PEM ([`Identity::cert_pem`], [`Identity::from_pem`]), and load
//!   the explicit-parameters key files the Danfoss app itself writes;
//! * read a certificate that someone else made ([`PeerCertificate`]): the controller's, whose exact
//!   public-key bytes the pairing later hashes, and which may describe the curve either by name or
//!   by listing all its parameters;
//! * check a certificate's key identifier and its self-signature.
//!
//! **Which crates:** parsing uses `x509-cert` (plus a small walk with `der` to find the exact bytes
//! of the public key info); the to-be-signed part is built with a small `der::Sequence` in
//! `identity.rs`, reusing `x509-cert`'s name, time and extension types. The encoding is plain DER
//! and is checked against OpenSSL in the tests.

mod identity;
mod peer;
mod pem;
mod spki_params;

pub use identity::{
    Identity, build_self_signed_certificate, load_private_key, private_key_pkcs8_pem,
    private_key_sec1_pem,
};
pub use peer::{PeerCertificate, SignatureAlgorithm};
pub use pem::{pem_blocks, pem_encode};
pub use spki_params::{parse_spki, spki_to_pem};

use crate::curve::CurveError;
use core::fmt;
use der::oid::ObjectIdentifier;

/// `id-ecPublicKey` (RFC 5480): the algorithm of every elliptic-curve public key.
pub(crate) const OID_EC_PUBLIC_KEY: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.10045.2.1");
/// `prime-field` (X9.62): the kind of field in explicit curve parameters.
pub(crate) const OID_PRIME_FIELD: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.10045.1.1");
/// The named curve brainpoolP320r1 (RFC 5639, 4.1).
pub(crate) const OID_BRAINPOOL_P320R1: ObjectIdentifier =
    ObjectIdentifier::new_unwrap(crate::curve::params::OID);
/// `ecdsa-with-SHA256` (RFC 5758).
pub(crate) const OID_ECDSA_SHA256: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.10045.4.3.2");
/// `ecdsa-with-SHA384` (RFC 5758).
pub(crate) const OID_ECDSA_SHA384: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.10045.4.3.3");
/// `id-ce-subjectKeyIdentifier` (RFC 5280).
pub(crate) const OID_SUBJECT_KEY_IDENTIFIER: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("2.5.29.14");
/// `id-at-commonName`.
pub(crate) const OID_COMMON_NAME: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.4.3");

/// What can go wrong reading, checking or making keys and certificates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CertError {
    /// The bytes are not valid DER for what was expected (the text says what and where).
    Der(String),
    /// The PEM text is malformed or has no block of the expected kind.
    Pem(String),
    /// The key or certificate is for another curve (the text gives the object identifier).
    UnsupportedCurve(String),
    /// The curve is described by explicit parameters and one of them differs from
    /// brainpoolP320r1's. The text names the parameter.
    ParameterMismatch(&'static str),
    /// A public key is not an acceptable brainpoolP320r1 point.
    PublicKey(CurveError),
    /// A private key is not acceptable.
    PrivateKey(CurveError),
    /// The private key does not belong to the certificate (or to the public key stored with it).
    KeyMismatch,
    /// The signature algorithm is not ECDSA with SHA-256 or SHA-384.
    UnsupportedSignatureAlgorithm(String),
    /// The self-signature does not verify.
    BadSignature,
    /// The certificate has no SubjectKeyIdentifier extension.
    MissingKeyIdentifier,
    /// The SubjectKeyIdentifier is not the SHA-1 of the public key bits.
    KeyIdentifierMismatch,
    /// Something we were asked to build is out of range (a name, a serial number, a date).
    Invalid(String),
}

impl fmt::Display for CertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Der(m) => write!(f, "malformed DER: {m}"),
            Self::Pem(m) => write!(f, "malformed PEM: {m}"),
            Self::UnsupportedCurve(oid) => write!(
                f,
                "unsupported curve {oid} (only brainpoolP320r1 is accepted)"
            ),
            Self::ParameterMismatch(what) => {
                write!(
                    f,
                    "explicit curve parameters differ from brainpoolP320r1: {what}"
                )
            }
            Self::PublicKey(e) => write!(f, "bad public key: {e}"),
            Self::PrivateKey(e) => write!(f, "bad private key: {e}"),
            Self::KeyMismatch => f.write_str("the private key does not belong to the certificate"),
            Self::UnsupportedSignatureAlgorithm(oid) => {
                write!(
                    f,
                    "unsupported signature algorithm {oid} (only ECDSA with SHA-256 or SHA-384)"
                )
            }
            Self::BadSignature => f.write_str("the certificate's self-signature does not verify"),
            Self::MissingKeyIdentifier => {
                f.write_str("the certificate has no SubjectKeyIdentifier")
            }
            Self::KeyIdentifierMismatch => {
                f.write_str("the SubjectKeyIdentifier is not the SHA-1 of the public key")
            }
            Self::Invalid(m) => write!(f, "invalid input: {m}"),
        }
    }
}

impl std::error::Error for CertError {}

impl From<der::Error> for CertError {
    fn from(e: der::Error) -> Self {
        Self::Der(e.to_string())
    }
}

impl From<CurveError> for CertError {
    fn from(e: CurveError) -> Self {
        Self::PublicKey(e)
    }
}

/// `aa:bb:cc` lowercase hex, the way the controller writes key identifiers ("peer IDs").
pub fn colon_hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}
