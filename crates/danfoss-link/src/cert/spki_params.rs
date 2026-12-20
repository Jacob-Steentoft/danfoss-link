//! Public key info (`SubjectPublicKeyInfo`) of a brainpoolP320r1 key, in both of the ways the
//! curve can be written down.
//!
//! * **Named curve**: the parameters field is just the object identifier of brainpoolP320r1.
//! * **Explicit parameters**: the parameters field lists the field prime, the curve coefficients,
//!   the base point, its order and the cofactor. The Danfoss app writes its own keys and
//!   certificates this way. An explicit description is only accepted when *every* number equals
//!   brainpoolP320r1's. (A certificate could otherwise claim "the same curve" while using a
//!   different generator or order and so a different group. The Python code compares prime,
//!   order, a and b but forgets the generator; this code compares the generator and the
//!   cofactor too.)

use super::{CertError, OID_BRAINPOOL_P320R1, OID_EC_PUBLIC_KEY, OID_PRIME_FIELD, pem::pem_encode};
use crate::curve::{PublicKey, params};
use der::{
    Decode, Sequence, Tag, Tagged,
    asn1::{AnyRef, BitStringRef, ObjectIdentifier, OctetStringRef, UintRef},
};
use spki::SubjectPublicKeyInfoRef;

/// `FieldID ::= SEQUENCE { fieldType OBJECT IDENTIFIER, parameters INTEGER }` for a prime field
/// (X9.62; a binary field would have a SEQUENCE here and fails to decode, which is what we want).
#[derive(Sequence)]
struct FieldId<'a> {
    field_type: ObjectIdentifier,
    prime: UintRef<'a>,
}

/// `Curve ::= SEQUENCE { a OCTET STRING, b OCTET STRING, seed BIT STRING OPTIONAL }`.
/// The seed only documents how a curve was chosen; it plays no part in the arithmetic and is
/// ignored.
#[derive(Sequence)]
struct CurveCoefficients<'a> {
    a: &'a OctetStringRef,
    b: &'a OctetStringRef,
    #[asn1(optional = "true")]
    seed: Option<BitStringRef<'a>>,
}

/// `ECParameters ::= SEQUENCE { version INTEGER (1), fieldID, curve, base OCTET STRING,
/// order INTEGER, cofactor INTEGER OPTIONAL }` (X9.62 / RFC 3279).
#[derive(Sequence)]
struct SpecifiedDomain<'a> {
    version: u8,
    field_id: FieldId<'a>,
    curve: CurveCoefficients<'a>,
    base: &'a OctetStringRef,
    order: UintRef<'a>,
    #[asn1(optional = "true")]
    cofactor: Option<UintRef<'a>>,
}

fn hex_to_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("constants are hex"))
        .collect()
}

fn strip_zeros(bytes: &[u8]) -> &[u8] {
    let first = bytes.iter().position(|b| *b != 0).unwrap_or(bytes.len());
    &bytes[first..]
}

/// Equal as numbers: leading zero bytes do not matter.
fn same_number(found: &[u8], expected_hex: &str) -> bool {
    strip_zeros(found) == strip_zeros(&hex_to_bytes(expected_hex))
}

/// Check the parameters field of a public key or private key container. Accepts the named
/// brainpoolP320r1 or an explicit description that equals it in every parameter.
pub(crate) fn check_ec_parameters(parameters: AnyRef<'_>) -> Result<(), CertError> {
    match parameters.tag() {
        Tag::ObjectIdentifier => {
            let oid: ObjectIdentifier = parameters.decode_as()?;
            if oid == OID_BRAINPOOL_P320R1 {
                Ok(())
            } else {
                Err(CertError::UnsupportedCurve(oid.to_string()))
            }
        }
        Tag::Sequence => check_explicit(parameters.decode_as::<SpecifiedDomain<'_>>()?),
        Tag::Null => Err(CertError::UnsupportedCurve("implicitlyCA (NULL)".into())),
        other => Err(CertError::Der(format!(
            "unexpected {other} in curve parameters"
        ))),
    }
}

fn check_explicit(d: SpecifiedDomain<'_>) -> Result<(), CertError> {
    use CertError::ParameterMismatch as Bad;
    if d.version != 1 {
        return Err(Bad("version is not 1"));
    }
    if d.field_id.field_type != OID_PRIME_FIELD {
        return Err(Bad("not a prime field"));
    }
    if !same_number(d.field_id.prime.as_bytes(), params::P_HEX) {
        return Err(Bad("prime p"));
    }
    if !same_number(d.curve.a.as_bytes(), params::A_HEX) {
        return Err(Bad("coefficient a"));
    }
    if !same_number(d.curve.b.as_bytes(), params::B_HEX) {
        return Err(Bad("coefficient b"));
    }
    // The generator: the full 81-byte form must match exactly. The compressed form (41 bytes) is
    // accepted if it names the same x and the same parity of y.
    let base = d.base.as_bytes();
    let gx = hex_to_bytes(params::GX_HEX);
    let gy = hex_to_bytes(params::GY_HEX);
    let ok = match base.len() {
        81 => base[0] == 0x04 && base[1..41] == gx[..] && base[41..] == gy[..],
        41 => {
            let y_odd = gy[39] & 1 == 1;
            base[0] == if y_odd { 0x03 } else { 0x02 } && base[1..] == gx[..]
        }
        _ => false,
    };
    if !ok {
        return Err(Bad("generator point"));
    }
    if !same_number(d.order.as_bytes(), params::N_HEX) {
        return Err(Bad("order"));
    }
    match d.cofactor {
        Some(h) if h.as_bytes() == [params::COFACTOR as u8] => Ok(()),
        Some(_) => Err(Bad("cofactor")),
        None => Err(Bad("cofactor is missing")),
    }
}

/// Read a DER `SubjectPublicKeyInfo` of a brainpoolP320r1 key and return the validated public
/// key. The algorithm must be `id-ecPublicKey`, the curve must be brainpoolP320r1 (by name or by
/// explicit parameters that all match), and the key must be a valid uncompressed point that is
/// not the identity. Trailing bytes after the structure are an error.
pub fn parse_spki(spki_der: &[u8]) -> Result<PublicKey, CertError> {
    let spki = SubjectPublicKeyInfoRef::from_der(spki_der)?;
    if spki.algorithm.oid != OID_EC_PUBLIC_KEY {
        return Err(CertError::Der(format!(
            "public key algorithm {} is not id-ecPublicKey",
            spki.algorithm.oid
        )));
    }
    let parameters = spki
        .algorithm
        .parameters
        .ok_or_else(|| CertError::Der("missing curve parameters".into()))?;
    check_ec_parameters(parameters)?;
    let point = spki
        .subject_public_key
        .as_bytes()
        .ok_or_else(|| CertError::Der("public key bit string has unused bits".into()))?;
    Ok(PublicKey::from_uncompressed(point)?)
}

/// The public key info as PEM text, label `PUBLIC KEY`, 64 columns: the same text as the Python
/// `public_key_pem` (and OpenSSL's `PEM_write_bio_PUBKEY`). The bytes are used exactly as given,
/// never re-encoded, because the pairing hashes this text.
pub fn spki_to_pem(spki_der: &[u8]) -> String {
    pem_encode("PUBLIC KEY", spki_der)
}
