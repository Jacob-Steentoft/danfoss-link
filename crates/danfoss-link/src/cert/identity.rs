//! Our own identity: a brainpoolP320r1 key and a self-signed certificate, made the way the
//! Python `generate_certificate` makes them, plus reading and writing them as PEM.
//!
//! The certificate is what the Danfoss controller pairs with, so its shape matters
//! (`credentials.py`, `generate_certificate`):
//!
//! * version 3; serial number `random 63-bit number | 1` (positive, odd);
//! * signature `ecdsa-with-SHA256`, deterministic (RFC 6979), no parameters;
//! * issuer = subject = a name with only a `CN` (UTF-8 string);
//! * valid from one day ago (UTCTime) to one hundred years ahead (GeneralizedTime), whole seconds;
//! * public key info: `id-ecPublicKey`, the named curve brainpoolP320r1, the 81-byte uncompressed
//!   point;
//! * one extension, non-critical: SubjectKeyIdentifier = SHA-1 of the 81-byte point (the
//!   controller checks this on every connection, spec 4.1).

use super::{
    CertError, OID_BRAINPOOL_P320R1, OID_COMMON_NAME, OID_EC_PUBLIC_KEY, OID_ECDSA_SHA256,
    OID_SUBJECT_KEY_IDENTIFIER,
    peer::PeerCertificate,
    pem::{pem_encode, secret_pem_blocks},
    spki_params::check_ec_parameters,
};
use crate::curve::{HashAlg, PrivateKey, SCALAR_LEN, rand_core::CryptoRng};
use der::{
    DateTime, Decode, Encode, Sequence,
    asn1::{
        Any, AnyRef, BitString, BitStringRef, GeneralizedTime, OctetString, OctetStringRef,
        SetOfVec, UtcTime, Utf8StringRef,
    },
};
use elliptic_curve::zeroize::Zeroizing;
use sha1::{Digest, Sha1};
use spki::{AlgorithmIdentifierOwned, SubjectPublicKeyInfoOwned};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use x509_cert::{
    attr::AttributeTypeAndValue,
    certificate::Version,
    ext::Extension,
    name::{RdnSequence, RelativeDistinguishedName},
    serial_number::SerialNumber,
    time::{Time, Validity},
};

/// The to-be-signed part of the certificate. `x509-cert` has this type too, but its fields are
/// private, so the few that we need are spelled out here (RFC 5280, 4.1).
#[derive(Sequence)]
struct TbsCertificate {
    #[asn1(context_specific = "0", tag_mode = "EXPLICIT")]
    version: Version,
    serial_number: SerialNumber,
    signature: AlgorithmIdentifierOwned,
    issuer: RdnSequence,
    validity: Validity,
    subject: RdnSequence,
    subject_public_key_info: SubjectPublicKeyInfoOwned,
    #[asn1(context_specific = "3", tag_mode = "EXPLICIT")]
    extensions: Vec<Extension>,
}

/// The whole certificate: the signed part exactly as it was encoded, the algorithm, the signature.
#[derive(Sequence)]
struct SignedCertificate {
    tbs_certificate: Any,
    signature_algorithm: AlgorithmIdentifierOwned,
    signature: BitString,
}

const ONE_DAY: u64 = 24 * 3600;

fn der_error(e: der::Error) -> CertError {
    CertError::Der(e.to_string())
}

/// Build and sign the certificate. Everything that is random or depends on the clock is an
/// argument, so the same inputs always give the same bytes (the tests rely on that):
/// `serial` must be in `1..2^63`, `now_unix` is the current time in seconds since 1970.
pub fn build_self_signed_certificate(
    key: &PrivateKey,
    common_name: &str,
    serial: u64,
    now_unix: u64,
) -> Result<Vec<u8>, CertError> {
    if serial == 0 || serial >= 1 << 63 {
        return Err(CertError::Invalid(
            "the serial number must be in 1..2^63".into(),
        ));
    }
    let point = key.public_key().to_uncompressed();

    // Subject = issuer: a name holding only the common name, as a UTF-8 string.
    let cn = AttributeTypeAndValue {
        oid: OID_COMMON_NAME,
        value: Any::encode_from(&Utf8StringRef::new(common_name).map_err(der_error)?)
            .map_err(der_error)?,
    };
    let rdn = RelativeDistinguishedName::from(SetOfVec::try_from(vec![cn]).map_err(der_error)?);
    let mut rdns = RdnSequence::default();
    rdns.push(rdn);
    let name = rdns;

    // Validity: not before = now - 1 day (UTCTime); not after = the same moment 100 years later
    // (GeneralizedTime). The Python code does `now.replace(year=now.year + 100)`, which fails on
    // 29 February; here that day becomes 28 February.
    let before = now_unix
        .checked_sub(ONE_DAY)
        .ok_or_else(|| CertError::Invalid("the date is before 1970".into()))?;
    let not_before = UtcTime::from_unix_duration(Duration::from_secs(before)).map_err(der_error)?;
    let now_dt = DateTime::from_unix_duration(Duration::from_secs(now_unix)).map_err(der_error)?;
    let later = |day: u8| {
        DateTime::new(
            now_dt.year() + 100,
            now_dt.month(),
            day,
            now_dt.hour(),
            now_dt.minutes(),
            now_dt.seconds(),
        )
    };
    let not_after = later(now_dt.day())
        .or_else(|_| later(28))
        .map_err(der_error)?;
    let validity = Validity::new(
        Time::UtcTime(not_before),
        Time::GeneralTime(GeneralizedTime::from_date_time(not_after)),
    );

    let spki = SubjectPublicKeyInfoOwned {
        algorithm: AlgorithmIdentifierOwned {
            oid: OID_EC_PUBLIC_KEY,
            parameters: Some(Any::encode_from(&OID_BRAINPOOL_P320R1).map_err(der_error)?),
        },
        subject_public_key: BitString::from_bytes(&point).map_err(der_error)?,
    };

    // SubjectKeyIdentifier ::= KeyIdentifier ::= OCTET STRING, wrapped in the extension's own
    // OCTET STRING. `critical` is FALSE, which DER leaves out.
    let key_id = Sha1::digest(point);
    let ski_value = OctetString::new(
        OctetString::new(key_id.as_slice())
            .and_then(|o| o.to_der())
            .map_err(der_error)?,
    )
    .map_err(der_error)?;

    let sha256_ecdsa = AlgorithmIdentifierOwned {
        oid: OID_ECDSA_SHA256,
        parameters: None,
    };

    let mut serial_bytes = serial.to_be_bytes().to_vec();
    while serial_bytes.len() > 1 && serial_bytes[0] == 0 {
        serial_bytes.remove(0);
    }
    let tbs = TbsCertificate {
        version: Version::V3,
        serial_number: SerialNumber::new(&serial_bytes).map_err(der_error)?,
        signature: sha256_ecdsa.clone(),
        issuer: name.clone(),
        validity,
        subject: name,
        subject_public_key_info: spki,
        extensions: vec![Extension {
            extn_id: OID_SUBJECT_KEY_IDENTIFIER,
            critical: false,
            extn_value: ski_value,
        }],
    };
    let tbs_der = tbs.to_der().map_err(der_error)?;
    let signature = key.sign(HashAlg::Sha256, &tbs_der);
    SignedCertificate {
        tbs_certificate: Any::from_der(&tbs_der).map_err(der_error)?,
        signature_algorithm: sha256_ecdsa,
        signature: BitString::from_bytes(&signature).map_err(der_error)?,
    }
    .to_der()
    .map_err(der_error)
}

/// A private key and its certificate: everything needed to authenticate as the paired app.
#[derive(Debug)]
pub struct Identity {
    key: PrivateKey,
    certificate: PeerCertificate,
}

impl Identity {
    /// Make a new identity: a fresh key and a self-signed certificate valid for 100 years,
    /// like the Danfoss app does on first start. `rng` must be cryptographically secure.
    pub fn generate<R: CryptoRng + ?Sized>(
        rng: &mut R,
        common_name: &str,
        now: SystemTime,
    ) -> Result<Self, CertError> {
        let key = PrivateKey::generate(rng);
        let mut serial = [0u8; 8];
        rng.fill_bytes(&mut serial);
        // 63 random bits, with the lowest set: a positive, odd serial number.
        let serial = (u64::from_be_bytes(serial) & (u64::MAX >> 1)) | 1;
        let now_unix = now
            .duration_since(UNIX_EPOCH)
            .map_err(|_| CertError::Invalid("the clock is before 1970".into()))?
            .as_secs();
        Self::from_key(key, common_name, serial, now_unix)
    }

    /// Make the certificate for an existing key, with explicit serial number and time (see
    /// [`build_self_signed_certificate`]). The same arguments give the same bytes.
    pub fn from_key(
        key: PrivateKey,
        common_name: &str,
        serial: u64,
        now_unix: u64,
    ) -> Result<Self, CertError> {
        let der = build_self_signed_certificate(&key, common_name, serial, now_unix)?;
        let certificate = PeerCertificate::from_der(&der)?;
        Ok(Self { key, certificate })
    }

    /// Load an identity from a certificate PEM and a private-key PEM, and check that the key
    /// belongs to the certificate. The key may be PKCS#8 (`PRIVATE KEY`) or SEC1
    /// (`EC PRIVATE KEY`), named curve or explicit parameters (see [`load_private_key`]).
    pub fn from_pem(cert_pem: &str, key_pem: &str) -> Result<Self, CertError> {
        let certificate = PeerCertificate::from_pem(cert_pem)?;
        let key = load_private_key(key_pem)?;
        if key.public_key() != *certificate.public_key() {
            return Err(CertError::KeyMismatch);
        }
        Ok(Self { key, certificate })
    }

    /// The private key.
    pub fn key(&self) -> &PrivateKey {
        &self.key
    }

    /// The certificate.
    pub fn certificate(&self) -> &PeerCertificate {
        &self.certificate
    }

    /// The certificate as PEM text (64-column lines, `-----BEGIN CERTIFICATE-----`).
    pub fn cert_pem(&self) -> String {
        pem_encode("CERTIFICATE", self.certificate.der())
    }

    /// The key as PEM in the SEC1 form `-----BEGIN EC PRIVATE KEY-----` with the named curve
    /// and the public key included: what the Python code's `SigningKey.to_pem(...)` writes.
    pub fn key_pem(&self) -> Zeroizing<String> {
        private_key_sec1_pem(&self.key)
    }

    /// The key as PEM in the PKCS#8 form `-----BEGIN PRIVATE KEY-----`.
    pub fn key_pem_pkcs8(&self) -> Zeroizing<String> {
        private_key_pkcs8_pem(&self.key)
    }

    /// Our peer ID: the SubjectKeyIdentifier of our certificate as `aa:bb:...`.
    pub fn peer_id(&self) -> String {
        self.certificate.peer_id()
    }
}

/// The key as SEC1 PEM (`EC PRIVATE KEY`), with the named curve and the public key.
pub fn private_key_sec1_pem(key: &PrivateKey) -> Zeroizing<String> {
    key.secret_key()
        .to_sec1_pem(elliptic_curve::pkcs8::LineEnding::LF)
        .expect("a valid key can be written as SEC1")
}

/// The key as PKCS#8 PEM (`PRIVATE KEY`), named curve.
pub fn private_key_pkcs8_pem(key: &PrivateKey) -> Zeroizing<String> {
    use elliptic_curve::pkcs8::EncodePrivateKey;
    key.secret_key()
        .to_pkcs8_pem(elliptic_curve::pkcs8::LineEnding::LF)
        .expect("a valid key can be written as PKCS#8")
}

/// SEC1 `ECPrivateKey` (RFC 5915). Spelled out here because the `sec1` crate only knows the named
/// form of the curve parameters, and the Danfoss app's files may carry explicit ones.
#[derive(Sequence)]
struct EcPrivateKey<'a> {
    version: u8,
    private_key: &'a OctetStringRef,
    #[asn1(context_specific = "0", tag_mode = "EXPLICIT", optional = "true")]
    parameters: Option<AnyRef<'a>>,
    #[asn1(context_specific = "1", tag_mode = "EXPLICIT", optional = "true")]
    public_key: Option<BitStringRef<'a>>,
}

fn key_from_sec1_der(der: &[u8]) -> Result<PrivateKey, CertError> {
    let ec = EcPrivateKey::from_der(der)?;
    if ec.version != 1 {
        return Err(CertError::Der("ECPrivateKey version is not 1".into()));
    }
    if let Some(params) = ec.parameters {
        check_ec_parameters(params)?;
    }
    let bytes = ec.private_key.as_bytes();
    if bytes.len() > SCALAR_LEN {
        return Err(CertError::PrivateKey(
            crate::curve::CurveError::InvalidScalar,
        ));
    }
    let key = PrivateKey::from_be_bytes(bytes).map_err(CertError::PrivateKey)?;
    // If the file carries the public key too, it must be the right one.
    if let Some(public) = ec.public_key {
        let stored = public
            .as_bytes()
            .ok_or_else(|| CertError::Der("public key bit string has unused bits".into()))?;
        if stored != key.public_key().to_uncompressed() {
            return Err(CertError::KeyMismatch);
        }
    }
    Ok(key)
}

fn key_from_pkcs8_der(der: &[u8]) -> Result<PrivateKey, CertError> {
    let info = pkcs8::PrivateKeyInfoRef::from_der(der)?;
    if info.algorithm.oid != OID_EC_PUBLIC_KEY {
        return Err(CertError::Der(format!(
            "private key algorithm {} is not id-ecPublicKey",
            info.algorithm.oid
        )));
    }
    let params = info
        .algorithm
        .parameters
        .ok_or_else(|| CertError::Der("missing curve parameters".into()))?;
    check_ec_parameters(params)?;
    key_from_sec1_der(info.private_key.as_bytes())
}

/// Load a private key from PEM text: the first `PRIVATE KEY` (PKCS#8) or `EC PRIVATE KEY` (SEC1)
/// block; other blocks, such as `EC PARAMETERS`, are skipped.
///
/// The curve must be brainpoolP320r1, written as a name or as explicit parameters that all equal
/// brainpoolP320r1's. That includes the form the Danfoss app writes: PKCS#8 with explicit
/// parameters and a SEC1 key inside that carries the public key but no parameters.
pub fn load_private_key(pem: &str) -> Result<PrivateKey, CertError> {
    for (label, der) in secret_pem_blocks(pem)? {
        match label.as_str() {
            "PRIVATE KEY" => return key_from_pkcs8_der(&der),
            "EC PRIVATE KEY" => return key_from_sec1_der(&der),
            _ => continue,
        }
    }
    Err(CertError::Pem(
        "no PRIVATE KEY or EC PRIVATE KEY block found".into(),
    ))
}
