//! A certificate somebody else made (the controller's, or one of ours read back).

use super::{
    CertError, OID_ECDSA_SHA256, OID_ECDSA_SHA384, OID_SUBJECT_KEY_IDENTIFIER, colon_hex,
    pem::pem_blocks,
    spki_params::{parse_spki, spki_to_pem},
};
use crate::curve::{CurveError, HashAlg, PublicKey};
use der::{Decode, Reader, SliceReader, Tag, TagNumber, asn1::OctetString};
use sha1::{Digest, Sha1};
use spki::SubjectPublicKeyInfoOwned;
use x509_cert::Certificate;

/// The signature algorithms we can check: ECDSA with SHA-256 or SHA-384 (RFC 5758).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureAlgorithm {
    EcdsaSha256,
    EcdsaSha384,
}

impl SignatureAlgorithm {
    /// The hash that goes with the algorithm.
    pub fn hash(self) -> HashAlg {
        match self {
            Self::EcdsaSha256 => HashAlg::Sha256,
            Self::EcdsaSha384 => HashAlg::Sha384,
        }
    }
}

/// A parsed certificate with a brainpoolP320r1 public key.
///
/// This is a reader for a certificate whose key we already trust by other means (the controller's
/// key is pinned during pairing). It does **not** check validity dates, the issuer, name
/// constraints or the critical bit: extensions other than the SubjectKeyIdentifier are ignored,
/// even if they are marked critical. Do not use it as a general certificate validator.
///
/// Parsing keeps the exact bytes of the parts the protocol cares about; they are never produced
/// by re-encoding.
#[derive(Debug, Clone)]
pub struct PeerCertificate {
    der: Vec<u8>,
    spki_der: Vec<u8>,
    tbs_der: Vec<u8>,
    public_key: PublicKey,
    subject_key_identifier: Option<Vec<u8>>,
    signature_algorithm: Result<SignatureAlgorithm, CertError>,
    signature: Vec<u8>,
}

/// Cut out, without re-encoding, the to-be-signed part and the public key info of a certificate:
///
/// `Certificate ::= SEQUENCE { tbsCertificate SEQUENCE { [0] version, serial, signature, issuer,
/// validity, subject, subjectPublicKeyInfo, ... }, signatureAlgorithm, signatureValue }`.
fn locate(der: &[u8]) -> Result<(&[u8], &[u8]), CertError> {
    let mut outer = SliceReader::new(der)?;
    let result = outer.sequence(|cert| {
        let tbs = cert.tlv_bytes()?;
        let mut tbs_reader = SliceReader::new(tbs)?;
        let spki = tbs_reader.sequence(|t| {
            // Optional explicit version [0], then serial, signature, issuer, validity, subject.
            if Tag::peek(t)? == TagNumber(0).context_specific(true) {
                t.tlv_bytes()?;
            }
            for _ in 0..5 {
                t.tlv_bytes()?;
            }
            let spki = t.tlv_bytes()?;
            t.drain(t.remaining_len())?;
            Ok::<_, der::Error>(spki)
        })?;
        cert.drain(cert.remaining_len())?;
        Ok::<_, der::Error>((tbs, spki))
    })?;
    outer.finish()?;
    Ok(result)
}

impl PeerCertificate {
    /// Parse a DER certificate. Fails unless its public key is a valid brainpoolP320r1 key (named
    /// or with matching explicit parameters); see [`parse_spki`].
    pub fn from_der(der: &[u8]) -> Result<Self, CertError> {
        let cert = Certificate::from_der(der)?;
        let (tbs_der, spki_der) = locate(der)?;
        let public_key = parse_spki(spki_der)?;

        let tbs = cert.tbs_certificate();
        // Belt and braces: the bytes cut out by `locate` must be the public key info that the
        // certificate parser found too (two independent walks over the same bytes).
        if SubjectPublicKeyInfoOwned::from_der(spki_der)? != *tbs.subject_public_key_info() {
            return Err(CertError::Der(
                "the public key info is not where the certificate parser found it".into(),
            ));
        }
        let mut subject_key_identifier = None;
        for ext in tbs.extensions().into_iter().flatten() {
            if ext.extn_id == OID_SUBJECT_KEY_IDENTIFIER {
                if subject_key_identifier.is_some() {
                    // RFC 5280, 4.2: an extension appears at most once.
                    return Err(CertError::Der(
                        "the SubjectKeyIdentifier extension appears twice".into(),
                    ));
                }
                let id = OctetString::from_der(ext.extn_value.as_bytes())?;
                subject_key_identifier = Some(id.as_bytes().to_vec());
            }
        }

        // The signature algorithm is stored twice (inside and outside the signed part); they
        // must agree. An unsupported one is not an error until somebody asks for the signature
        // to be checked: reading the public key out of the certificate does not need it.
        let outer_oid = cert.signature_algorithm().oid;
        let signature_algorithm = if tbs.signature().oid != outer_oid {
            Err(CertError::Der(
                "the two signature algorithm fields differ".into(),
            ))
        } else if outer_oid == OID_ECDSA_SHA256 {
            Ok(SignatureAlgorithm::EcdsaSha256)
        } else if outer_oid == OID_ECDSA_SHA384 {
            Ok(SignatureAlgorithm::EcdsaSha384)
        } else {
            Err(CertError::UnsupportedSignatureAlgorithm(
                outer_oid.to_string(),
            ))
        };
        let signature = cert
            .signature()
            .as_bytes()
            .ok_or_else(|| CertError::Der("signature bit string has unused bits".into()))?
            .to_vec();

        Ok(Self {
            der: der.to_vec(),
            spki_der: spki_der.to_vec(),
            tbs_der: tbs_der.to_vec(),
            public_key,
            subject_key_identifier,
            signature_algorithm,
            signature,
        })
    }

    /// Parse the first `CERTIFICATE` block of a PEM text.
    pub fn from_pem(pem: &str) -> Result<Self, CertError> {
        let (_, der) = pem_blocks(pem)?
            .into_iter()
            .find(|(label, _)| label == "CERTIFICATE")
            .ok_or_else(|| CertError::Pem("no CERTIFICATE block found".into()))?;
        Self::from_der(&der)
    }

    /// The whole certificate as it was given.
    pub fn der(&self) -> &[u8] {
        &self.der
    }

    /// The `SubjectPublicKeyInfo` bytes exactly as they appear in the certificate (the pairing
    /// hashes these; they are never re-encoded).
    pub fn spki_der(&self) -> &[u8] {
        &self.spki_der
    }

    /// The public key info as PEM, the same text as the Python `public_key_pem`.
    pub fn public_key_pem(&self) -> String {
        spki_to_pem(&self.spki_der)
    }

    /// The validated public key.
    pub fn public_key(&self) -> &PublicKey {
        &self.public_key
    }

    /// The SubjectKeyIdentifier extension value, if the certificate has one.
    pub fn subject_key_identifier(&self) -> Option<&[u8]> {
        self.subject_key_identifier.as_deref()
    }

    /// SHA-1 of the public key bits (the 81-byte point): what the controller requires the
    /// SubjectKeyIdentifier to be (RFC 5280, 4.2.1.2, method 1).
    pub fn computed_key_identifier(&self) -> [u8; 20] {
        Sha1::digest(self.public_key.to_uncompressed()).into()
    }

    /// The controller's "peer ID": the SubjectKeyIdentifier as `aa:bb:...` lowercase hex, or, if
    /// the certificate has none, the SHA-1 of the public key (as the Python code does).
    pub fn peer_id(&self) -> String {
        match &self.subject_key_identifier {
            Some(id) => colon_hex(id),
            None => colon_hex(&self.computed_key_identifier()),
        }
    }

    /// Check that the SubjectKeyIdentifier extension exists and is the SHA-1 of the public key
    /// bits. The controller checks exactly this on every connection.
    pub fn verify_subject_key_identifier(&self) -> Result<(), CertError> {
        match &self.subject_key_identifier {
            None => Err(CertError::MissingKeyIdentifier),
            Some(id) if id[..] == self.computed_key_identifier()[..] => Ok(()),
            Some(_) => Err(CertError::KeyIdentifierMismatch),
        }
    }

    /// The signature algorithm, or the reason it cannot be used.
    pub fn signature_algorithm(&self) -> Result<SignatureAlgorithm, CertError> {
        self.signature_algorithm.clone()
    }

    /// Check the certificate's signature against its own public key (a self-signed certificate
    /// is signed by the key it contains). Works on the original to-be-signed bytes.
    pub fn verify_self_signature(&self) -> Result<(), CertError> {
        let alg = self.signature_algorithm()?;
        self.public_key
            .verify(alg.hash(), &self.tbs_der, &self.signature)
            .map_err(|e| match e {
                CurveError::BadSignature | CurveError::MalformedSignature => {
                    CertError::BadSignature
                }
                other => CertError::PublicKey(other),
            })
    }
}
