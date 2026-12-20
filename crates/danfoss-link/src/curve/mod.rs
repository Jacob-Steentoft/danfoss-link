//! The elliptic curve brainpoolP320r1: keys, ECDH, ECDSA and the point arithmetic the pairing
//! needs.
//!
//! The Danfoss Link controller speaks TLS and a pairing protocol over this one curve (RFC 5639,
//! 320 bits). No mainstream library handles it (OpenSSL 3 can, but is C code, and Python's
//! `cryptography` cannot), so this module builds it from the pure-Rust RustCrypto parts. Those
//! generic types stay inside this module (`arith`); everything outside sees only the small types
//! defined here: [`PrivateKey`], [`PublicKey`], [`Point`], [`Scalar`] and [`HashAlg`].
//!
//! # Timing and secrets
//!
//! Read in the sources of `primeorder` 0.14, `primefield` 0.14 and `crypto-bigint` 0.7 (not
//! measured on hardware):
//!
//! * Operations on secrets are written to be constant time: `Point::mul`/`mul_generator` and the
//!   ECDH and ECDSA-signing multiplications (a signed radix-16 ladder with table lookups that
//!   select by masking, and complete addition formulas); field and scalar arithmetic and
//!   inversion (`crypto-bigint`'s constant-time Montgomery code and safegcd inverter); the
//!   hand-written scalar reduction (a masked conditional subtraction); loading a private key.
//! * The backend name `VariableOnly` in `arith.rs` means "no precomputed table for the base
//!   point", not "variable time": `mul_generator` runs the same constant-time ladder as `mul`.
//! * Variable-time code is used only where all inputs are public: signature verification
//!   (`verify`, `verify_prehash`: wNAF and `invert_vartime`), point decoding and validation.
//! * RFC 6979 candidate nonces that are zero or not below `n` (about 17 percent on this curve)
//!   are discarded and the generator is run again, so signing time depends on how often that
//!   happens. That depends on the nonce candidates only, which are thrown away, and is how every
//!   RFC 6979 implementation behaves.
//! * Not guaranteed: that the compiler keeps the constant-time code constant time on every
//!   target (nothing here was measured), and that no copy of a secret is left on the stack:
//!   `PrivateKey` (and `elliptic_curve::SecretKey` inside it) is wiped on drop, our own
//!   temporaries and the ECDH output are wiped, but the RFC 6979 generator state (`rfc6979`
//!   0.6 keeps its HMAC key and chaining value unwiped), the ECDSA nonce inside `ecdsa` 0.17 and
//!   the copies the multiplication makes cannot be reached. [`Scalar`] is `Copy` (so cannot be
//!   wiped); keep scalars that are secret (the pairing's private exponent) short-lived.
//!
//! Sizes: a number (coordinate, scalar, private key, ECDH result) is [`SCALAR_LEN`] = 40 bytes,
//! big-endian. A point is [`POINT_LEN`] = 81 bytes: `0x04`, x (40 bytes), y (40 bytes).

mod arith;
pub mod params;

#[cfg(test)]
mod tests;

use arith::{AffinePoint, BrainpoolP320r1, FieldElement, ProjectivePoint};
use core::fmt;
use ecdsa::hazmat::{sign_prehashed_rfc6979, verify_prehashed};
use elliptic_curve::{
    Group, NonZeroScalar,
    ff::PrimeField,
    rand_core::CryptoRng,
    sec1::{FromSec1Point, ToSec1Point},
    zeroize::{Zeroize, Zeroizing},
};
use sha2::{Digest, Sha256, Sha384};

pub use elliptic_curve::rand_core;

/// Length in bytes of a coordinate, a scalar, a private key and an ECDH result.
pub const SCALAR_LEN: usize = 40;

/// Length in bytes of an uncompressed point: `0x04 || x || y`.
pub const POINT_LEN: usize = 1 + 2 * SCALAR_LEN;

/// Everything that can go wrong in this module. The messages are written to be shown to a
/// person, so they say what was wrong with the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurveError {
    /// A point was not exactly 81 bytes.
    PointLength,
    /// A point did not start with `0x04` (the compressed and the "identity" forms are refused).
    PointPrefix,
    /// A coordinate was not smaller than the field prime `p`.
    CoordinateOutOfRange,
    /// The coordinates do not satisfy the curve equation.
    NotOnCurve,
    /// The point is the point at infinity, which is never a valid key or a valid ECDH input.
    Identity,
    /// A private key or scalar had a bad length, was zero, or was not smaller than the group order.
    InvalidScalar,
    /// A signature was not valid DER, or its numbers were out of range.
    MalformedSignature,
    /// A signature was well formed but does not match the message and key.
    BadSignature,
}

impl fmt::Display for CurveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::PointLength => "a point must be 81 bytes long",
            Self::PointPrefix => "a point must start with 0x04 (uncompressed form)",
            Self::CoordinateOutOfRange => "a point coordinate is not smaller than the field prime",
            Self::NotOnCurve => "the point is not on the curve brainpoolP320r1",
            Self::Identity => "the point at infinity is not allowed here",
            Self::InvalidScalar => "the number is not a valid private key or scalar",
            Self::MalformedSignature => "the signature is not a well-formed DER ECDSA signature",
            Self::BadSignature => "the signature does not match",
        })
    }
}

impl std::error::Error for CurveError {}

/// The hash used for ECDSA. The Danfoss certificates use SHA-256, the TLS cipher suites with
/// SHA-384 need SHA-384. The same hash also drives the deterministic nonce (RFC 6979), which is
/// what the Python implementation does as well.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashAlg {
    Sha256,
    Sha384,
}

impl HashAlg {
    /// Hash `message` with this algorithm.
    pub fn digest(self, message: &[u8]) -> Vec<u8> {
        match self {
            Self::Sha256 => Sha256::digest(message).to_vec(),
            Self::Sha384 => Sha384::digest(message).to_vec(),
        }
    }
}

/// A number modulo the group order `n`. Used as the multiplier in point arithmetic. It can be
/// zero (for example the result of reducing 0), unlike a [`PrivateKey`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Scalar(arith::Scalar);

impl fmt::Debug for Scalar {
    // Scalars can be secrets (the pairing's private exponent), so they are never printed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Scalar(..)")
    }
}

impl Scalar {
    /// Read a big-endian integer of 1 to 40 bytes and reduce it modulo `n`. This is how a hash
    /// output or a password-derived number becomes a multiplier. Inputs longer than 40 bytes
    /// are refused (hash first, or truncate the way the protocol says).
    pub fn from_be_bytes_reduced(bytes: &[u8]) -> Result<Self, CurveError> {
        if bytes.is_empty() || bytes.len() > SCALAR_LEN {
            return Err(CurveError::InvalidScalar);
        }
        let mut padded = [0u8; SCALAR_LEN];
        padded[SCALAR_LEN - bytes.len()..].copy_from_slice(bytes);
        let field_bytes = arith::FieldBytes::from(padded);
        Ok(Self(<arith::Scalar as elliptic_curve::ops::Reduce<
            arith::FieldBytes,
        >>::reduce(&field_bytes)))
    }

    /// The value as 40 big-endian bytes, fully reduced.
    pub fn to_be_bytes(&self) -> Zeroizing<[u8; SCALAR_LEN]> {
        Zeroizing::new(self.0.to_repr().into())
    }

    /// Is the value zero?
    pub fn is_zero(&self) -> bool {
        self.0.is_zero().into()
    }
}

/// A point on the curve. It may be the point at infinity (the result of, say, `G + (-G)`),
/// which is why this type is separate from [`PublicKey`]; encoding the identity is an error.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Point(ProjectivePoint);

impl Point {
    /// The base point `G` of RFC 5639.
    pub fn generator() -> Self {
        Self(ProjectivePoint::generator())
    }

    /// The point at infinity.
    pub fn identity() -> Self {
        Self(ProjectivePoint::identity())
    }

    /// `scalar * G`.
    pub fn mul_generator(scalar: &Scalar) -> Self {
        Self(ProjectivePoint::generator() * scalar.0)
    }

    /// `scalar * self`.
    pub fn mul(&self, scalar: &Scalar) -> Self {
        Self(self.0 * scalar.0)
    }

    /// `self + other`.
    // Inherent method; `std::ops::Add` is not implemented.
    #[allow(clippy::should_implement_trait)]
    pub fn add(&self, other: &Point) -> Self {
        Self(self.0 + other.0)
    }

    /// Is this the point at infinity?
    pub fn is_identity(&self) -> bool {
        self.0.is_identity().into()
    }

    /// Decode the 81-byte uncompressed form `04 || x || y`, with full validation: exact length,
    /// prefix `0x04`, both coordinates below `p`, the point on the curve, and not the identity.
    /// (Because the cofactor is 1, every point on the curve other than the identity has the
    /// full prime order `n`; no further subgroup check is needed.)
    pub fn from_uncompressed(bytes: &[u8]) -> Result<Self, CurveError> {
        if bytes.len() != POINT_LEN {
            return Err(CurveError::PointLength);
        }
        if bytes[0] != 0x04 {
            return Err(CurveError::PointPrefix);
        }
        // Range check each coordinate separately so the error says which rule was broken.
        let x = &bytes[1..1 + SCALAR_LEN];
        let y = &bytes[1 + SCALAR_LEN..];
        if FieldElement::from_slice(x).is_none() || FieldElement::from_slice(y).is_none() {
            return Err(CurveError::CoordinateOutOfRange);
        }
        let point = elliptic_curve::sec1::Sec1Point::<BrainpoolP320r1>::from_bytes(bytes)
            .map_err(|_| CurveError::PointPrefix)?;
        let affine = Option::<AffinePoint>::from(AffinePoint::from_sec1_point(&point))
            .ok_or(CurveError::NotOnCurve)?;
        let projective = ProjectivePoint::from(affine);
        if projective.is_identity().into() {
            return Err(CurveError::Identity);
        }
        Ok(Self(projective))
    }

    /// Encode as 81 bytes `04 || x || y`. The identity cannot be encoded and gives an error.
    pub fn to_uncompressed(&self) -> Result<[u8; POINT_LEN], CurveError> {
        if self.is_identity() {
            return Err(CurveError::Identity);
        }
        let encoded = self.0.to_affine().to_sec1_point(false);
        encoded
            .as_bytes()
            .try_into()
            .map_err(|_| CurveError::PointLength)
    }
}

/// A public key: a valid point that is not the identity.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PublicKey(Point);

impl PublicKey {
    /// Decode and fully validate an 81-byte uncompressed point (see [`Point::from_uncompressed`]).
    pub fn from_uncompressed(bytes: &[u8]) -> Result<Self, CurveError> {
        Ok(Self(Point::from_uncompressed(bytes)?))
    }

    /// Use a point as a public key; the identity is refused.
    pub fn from_point(point: Point) -> Result<Self, CurveError> {
        if point.is_identity() {
            Err(CurveError::Identity)
        } else {
            Ok(Self(point))
        }
    }

    /// The 81-byte uncompressed encoding.
    pub fn to_uncompressed(&self) -> [u8; POINT_LEN] {
        // A public key is never the identity, so encoding cannot fail.
        self.0
            .to_uncompressed()
            .expect("a public key is never the identity")
    }

    /// The key as a point, for the point arithmetic.
    pub fn point(&self) -> Point {
        self.0
    }

    /// Check an ECDSA signature over `message`, hashed with `alg`. `signature_der` is the usual
    /// DER `SEQUENCE { INTEGER r, INTEGER s }`.
    ///
    /// Malformed DER (wrong lengths, trailing bytes, non-minimal or negative integers) and
    /// `r` or `s` equal to zero or not below `n` are rejected with
    /// [`CurveError::MalformedSignature`]; a well-formed signature that simply does not match
    /// gives [`CurveError::BadSignature`].
    ///
    /// **High-S signatures are accepted.** For every valid `(r, s)` the pair `(r, n - s)` is
    /// also valid, so a signature has two forms. Rejecting the "high" one would be needed only
    /// against malleability attacks on signatures used as identifiers (Bitcoin-style), which
    /// does not apply here, and it would break interoperability: OpenSSL, which signs the
    /// device certificates and the TLS handshakes, does not normalise S, so about half of
    /// the genuine signatures are high-S. Our own signatures are not normalised either.
    ///
    /// A hash longer than the group order (SHA-384 and SHA-512 are 48 and 64 bytes, `n` is
    /// 40) is shortened to its leftmost 320 bits, as FIPS 186-4 and SEC 1 prescribe.
    pub fn verify(
        &self,
        alg: HashAlg,
        message: &[u8],
        signature_der: &[u8],
    ) -> Result<(), CurveError> {
        self.verify_prehash(&alg.digest(message), signature_der)
    }

    /// Like [`verify`](Self::verify), but the message has already been hashed, with any hash:
    /// SHA-1 (20 bytes), SHA-224, SHA-256, SHA-384, SHA-512 or SHA-3 all work, as do the odd
    /// lengths in the tests. A digest longer than 40 bytes is cut to its leftmost 320 bits, a
    /// shorter one is read as the (small) number it spells, exactly as OpenSSL does; an empty
    /// digest gives [`CurveError::BadSignature`].
    pub fn verify_prehash(&self, hash: &[u8], signature_der: &[u8]) -> Result<(), CurveError> {
        if hash.is_empty() {
            return Err(CurveError::BadSignature);
        }
        let signature = ecdsa::Signature::<BrainpoolP320r1>::from_der(signature_der)
            .map_err(|_| CurveError::MalformedSignature)?;
        verify_prehashed::<BrainpoolP320r1>(&(self.0).0, hash, &signature)
            .map_err(|_| CurveError::BadSignature)
    }
}

/// A private key: a number from 1 to `n - 1`. Wiped from memory when dropped.
pub struct PrivateKey(elliptic_curve::SecretKey<BrainpoolP320r1>);

impl fmt::Debug for PrivateKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PrivateKey(..)")
    }
}

impl PrivateKey {
    /// Make a new random key from a cryptographically secure random source. (The caller picks
    /// the source; in production that is the operating system's.)
    pub fn generate<R: CryptoRng + ?Sized>(rng: &mut R) -> Self {
        loop {
            // The generator draws a number in 0..n. Zero (chance 2^-320) is not a key: ask again.
            let key = <elliptic_curve::SecretKey<BrainpoolP320r1> as elliptic_curve::Generate>::generate_from_rng(rng);
            // The temporary copy of the key bytes is wiped as soon as the check is done.
            let bytes = Zeroizing::new(key.to_bytes());
            if bytes.iter().any(|b| *b != 0) {
                return Self(key);
            }
        }
    }

    /// Read a key from 1 to 40 big-endian bytes (shorter input is treated as having leading
    /// zeros). Zero and numbers not below `n` are refused.
    pub fn from_be_bytes(bytes: &[u8]) -> Result<Self, CurveError> {
        if bytes.is_empty() || bytes.len() > SCALAR_LEN {
            return Err(CurveError::InvalidScalar);
        }
        let mut padded = Zeroizing::new([0u8; SCALAR_LEN]);
        padded[SCALAR_LEN - bytes.len()..].copy_from_slice(bytes);
        elliptic_curve::SecretKey::from_slice(&padded[..])
            .map(Self)
            .map_err(|_| CurveError::InvalidScalar)
    }

    /// The key as 40 big-endian bytes.
    pub fn to_be_bytes(&self) -> Zeroizing<[u8; SCALAR_LEN]> {
        Zeroizing::new(self.0.to_bytes().into())
    }

    /// The matching public key, `d * G`.
    pub fn public_key(&self) -> PublicKey {
        let point = ProjectivePoint::from(*self.0.public_key().as_affine());
        PublicKey(Point(point))
    }

    /// The inner RustCrypto key, for writing it out as PKCS#8 or SEC1 (see `cert`).
    pub(crate) fn secret_key(&self) -> &elliptic_curve::SecretKey<BrainpoolP320r1> {
        &self.0
    }

    /// The key as a scalar, for the point arithmetic.
    pub fn to_scalar(&self) -> Scalar {
        Scalar(*self.0.to_nonzero_scalar().as_ref())
    }

    /// ECDH: the x coordinate (40 bytes) of `d * peer`. In TLS this is the pre-master secret.
    ///
    /// The peer key has been validated when it was decoded; with cofactor 1 the product cannot
    /// be the identity.
    pub fn ecdh(&self, peer: &PublicKey) -> Zeroizing<[u8; SCALAR_LEN]> {
        let mut scalar: NonZeroScalar<BrainpoolP320r1> = self.0.to_nonzero_scalar();
        let affine = (peer.0).0.to_affine();
        let shared = elliptic_curve::ecdh::diffie_hellman(scalar, affine);
        // The copy of the key on this stack frame is wiped (best effort: the multiplication
        // itself makes further copies that no crate lets us reach).
        scalar.zeroize();
        Zeroizing::new((*shared.raw_secret_bytes()).into())
    }

    /// Sign `message` (hashed with `alg`) with ECDSA. The nonce is derived deterministically
    /// from the key and the hash (RFC 6979, using the same hash), so the same input always
    /// gives the same signature and a faulty random source cannot leak the key. Returns the
    /// DER `SEQUENCE { INTEGER r, INTEGER s }`. S is not normalised (see [`PublicKey::verify`]).
    pub fn sign(&self, alg: HashAlg, message: &[u8]) -> Vec<u8> {
        self.sign_prehash(alg, &alg.digest(message))
    }

    /// Like [`sign`](Self::sign) for an already hashed message. `hash` can be any length from 1
    /// byte up (a hash longer than 40 bytes is cut to its leftmost 320 bits, a shorter one is
    /// used as the number it spells); `alg` is the hash for the RFC 6979 nonce and need not be
    /// the one that produced `hash`.
    ///
    /// # Panics
    ///
    /// If `hash` is empty: no hash function produces an empty digest, so this is a bug in the
    /// caller. (Before this check the empty digest panicked in debug builds only.)
    pub fn sign_prehash(&self, alg: HashAlg, hash: &[u8]) -> Vec<u8> {
        assert!(!hash.is_empty(), "sign_prehash: the digest is empty");
        let mut d: NonZeroScalar<BrainpoolP320r1> = self.0.to_nonzero_scalar();
        let (signature, _) = match alg {
            HashAlg::Sha256 => sign_prehashed_rfc6979::<BrainpoolP320r1, Sha256>(&d, hash, &[]),
            HashAlg::Sha384 => sign_prehashed_rfc6979::<BrainpoolP320r1, Sha384>(&d, hash, &[]),
        };
        d.zeroize();
        signature.to_der().as_bytes().to_vec()
    }
}
