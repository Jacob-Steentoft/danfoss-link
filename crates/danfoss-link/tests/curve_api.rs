//! Tests of the curve API written for this crate: key handling, point validation, point
//! arithmetic, ECDH and ECDSA edge cases. (The OpenSSL and Wycheproof comparisons are in
//! `curve_oracle.rs` and `wycheproof.rs`.)

mod common;

use common::{TestRng, hex, unhex};
use danfoss_link::curve::{
    CurveError, HashAlg, POINT_LEN, Point, PrivateKey, PublicKey, SCALAR_LEN, Scalar, params,
};

fn g_bytes() -> Vec<u8> {
    let mut v = vec![0x04];
    v.extend(unhex(params::GX_HEX));
    v.extend(unhex(params::GY_HEX));
    v
}

fn scalar(n: u64) -> Scalar {
    Scalar::from_be_bytes_reduced(&n.to_be_bytes()).unwrap()
}

/// Big-endian addition of small number to a 40-byte value (no overflow expected).
fn add_small(bytes: &[u8], n: u8) -> Vec<u8> {
    let mut out = bytes.to_vec();
    let mut carry = n as u16;
    for b in out.iter_mut().rev() {
        let sum = *b as u16 + carry;
        *b = sum as u8;
        carry = sum >> 8;
    }
    assert_eq!(carry, 0);
    out
}

// ---------------------------------------------------------------- point validation

#[test]
fn a_valid_point_round_trips() {
    let g = g_bytes();
    let p = Point::from_uncompressed(&g).unwrap();
    assert_eq!(p.to_uncompressed().unwrap().to_vec(), g);
    assert_eq!(POINT_LEN, 81);
    assert_eq!(SCALAR_LEN, 40);
}

#[test]
fn wrong_length_is_refused() {
    let g = g_bytes();
    for len in [0, 1, 40, 41, 80] {
        assert_eq!(
            Point::from_uncompressed(&g[..len]),
            Err(CurveError::PointLength),
            "len {len}"
        );
    }
    let mut long = g.clone();
    long.push(0);
    assert_eq!(
        Point::from_uncompressed(&long),
        Err(CurveError::PointLength)
    );
}

#[test]
fn wrong_prefix_is_refused() {
    // Compressed (02, 03), hybrid (06, 07), the identity marker (00) and junk, all at the length
    // of an uncompressed point so that only the prefix is wrong.
    for prefix in [0x00u8, 0x01, 0x02, 0x03, 0x05, 0x06, 0x07, 0xff] {
        let mut g = g_bytes();
        g[0] = prefix;
        assert_eq!(
            Point::from_uncompressed(&g),
            Err(CurveError::PointPrefix),
            "prefix {prefix:02x}"
        );
    }
    // A real compressed encoding of G (41 bytes) is refused on length first.
    let mut compressed = vec![0x02];
    compressed.extend(unhex(params::GX_HEX));
    assert_eq!(
        Point::from_uncompressed(&compressed),
        Err(CurveError::PointLength)
    );
}

#[test]
fn coordinates_not_below_p_are_refused() {
    // x = p (the same residue as 0) and x = p + 1: out of range even though they would
    // be congruent to something.
    let p = unhex(params::P_HEX);
    for x in [p.clone(), add_small(&p, 1), vec![0xff; 40]] {
        let mut bytes = vec![0x04];
        bytes.extend(&x);
        bytes.extend(unhex(params::GY_HEX));
        assert_eq!(
            Point::from_uncompressed(&bytes),
            Err(CurveError::CoordinateOutOfRange)
        );
    }
    // y = p + 3 (so y mod p = 3): out of range as well.
    let mut bytes = g_bytes();
    bytes[1 + 40..].copy_from_slice(&add_small(&p, 3));
    assert_eq!(
        Point::from_uncompressed(&bytes),
        Err(CurveError::CoordinateOutOfRange)
    );
}

#[test]
fn off_curve_points_are_refused() {
    let g = g_bytes();
    // y changed by one.
    let mut bad = g.clone();
    bad[POINT_LEN - 1] ^= 1;
    assert_eq!(Point::from_uncompressed(&bad), Err(CurveError::NotOnCurve));
    // x changed by one.
    let mut bad = g.clone();
    bad[40] ^= 1;
    assert_eq!(Point::from_uncompressed(&bad), Err(CurveError::NotOnCurve));
    // x and y swapped.
    let mut swapped = vec![0x04];
    swapped.extend(unhex(params::GY_HEX));
    swapped.extend(unhex(params::GX_HEX));
    assert_eq!(
        Point::from_uncompressed(&swapped),
        Err(CurveError::NotOnCurve)
    );
    // (0, 0) is where an all-zero "identity" encoding would land; it is not on this curve.
    let mut zero = vec![0u8; POINT_LEN];
    zero[0] = 0x04;
    assert_eq!(Point::from_uncompressed(&zero), Err(CurveError::NotOnCurve));
    // The NIST P-256 generator, zero-padded to our coordinate size.
    let mut p256 = vec![0x04];
    for c in [
        "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296",
        "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5",
    ] {
        p256.extend([0u8; 8]);
        p256.extend(unhex(c));
    }
    assert_eq!(Point::from_uncompressed(&p256), Err(CurveError::NotOnCurve));
}

#[test]
fn the_identity_is_never_a_key_and_cannot_be_encoded() {
    let id = Point::identity();
    assert!(id.is_identity());
    assert_eq!(id.to_uncompressed(), Err(CurveError::Identity));
    assert_eq!(PublicKey::from_point(id), Err(CurveError::Identity));
    // The single-byte SEC1 identity encoding is refused as a wrong length.
    assert_eq!(Point::from_uncompressed(&[0]), Err(CurveError::PointLength));
    // G + (-G) is the identity: (n - 1) * G + G.
    let n_minus_1 = add_small(&unhex(params::N_HEX), 0);
    let mut m = n_minus_1;
    *m.last_mut().unwrap() -= 1; // n - 1 (n ends in 0x11)
    let minus_g = Point::mul_generator(&Scalar::from_be_bytes_reduced(&m).unwrap());
    assert!(minus_g.add(&Point::generator()).is_identity());
}

// ---------------------------------------------------------------- scalars and points

#[test]
fn scalars_reduce_modulo_the_group_order() {
    let n = unhex(params::N_HEX);
    assert!(
        Scalar::from_be_bytes_reduced(&n).unwrap().is_zero(),
        "n reduces to 0"
    );
    assert!(Scalar::from_be_bytes_reduced(&[0]).unwrap().is_zero());
    let n_plus_5 = add_small(&n, 5);
    assert_eq!(Scalar::from_be_bytes_reduced(&n_plus_5).unwrap(), scalar(5));
    // The largest 40-byte number is below 2n, so it reduces to itself minus n.
    let max = vec![0xffu8; 40];
    let reduced = Scalar::from_be_bytes_reduced(&max).unwrap();
    let back = reduced.to_be_bytes();
    // reduced + n must be 2^320 - 1: add byte-wise with carry.
    let mut sum = [0u8; 41];
    let mut carry = 0u16;
    for i in (0..40).rev() {
        let t = back[i] as u16 + n[i] as u16 + carry;
        sum[i + 1] = t as u8;
        carry = t >> 8;
    }
    sum[0] = carry as u8;
    assert_eq!(sum[0], 0, "no overflow beyond 320 bits");
    assert_eq!(&sum[1..], &max[..]);
    // Short input is left-padded, wrong sizes are refused.
    assert_eq!(Scalar::from_be_bytes_reduced(&[7]).unwrap(), scalar(7));
    assert!(Scalar::from_be_bytes_reduced(&[]).is_err());
    assert!(Scalar::from_be_bytes_reduced(&[1u8; 41]).is_err());
}

#[test]
fn point_arithmetic_obeys_the_group_laws() {
    let g = Point::generator();
    // 2G = G + G, 5G = 2G + 3G, (a + b)G = aG + bG.
    assert_eq!(Point::mul_generator(&scalar(2)), g.add(&g));
    assert_eq!(
        Point::mul_generator(&scalar(5)),
        Point::mul_generator(&scalar(2)).add(&Point::mul_generator(&scalar(3)))
    );
    assert_eq!(Point::mul_generator(&scalar(1)), g);
    assert!(Point::mul_generator(&scalar(0)).is_identity());
    assert_eq!(g.mul(&scalar(7)), Point::mul_generator(&scalar(7)));
    assert_eq!(Point::identity().add(&g), g);
    assert_eq!(g.add(&Point::identity()), g);

    // The pairing step: G' = s*G + H, then k*G'.  k*(s*G + h*G) = (k*s + k*h)*G.
    let (s, h, k) = (scalar(1_000_003), scalar(77), scalar(123_456_789));
    let h_point = Point::mul_generator(&h);
    let g_prime = Point::mul_generator(&s).add(&h_point);
    let k_g_prime = g_prime.mul(&k);
    let by_parts = Point::mul_generator(&scalar(123_456_789u64 * 1_000_003))
        .add(&Point::mul_generator(&scalar(123_456_789u64 * 77)));
    assert_eq!(k_g_prime, by_parts);
    // Results are valid keys that survive encode/decode.
    let bytes = k_g_prime.to_uncompressed().unwrap();
    assert_eq!(Point::from_uncompressed(&bytes).unwrap(), k_g_prime);
}

// ---------------------------------------------------------------- private keys

#[test]
fn private_key_ranges() {
    let n = unhex(params::N_HEX);
    assert_eq!(
        PrivateKey::from_be_bytes(&[]).err(),
        Some(CurveError::InvalidScalar)
    );
    assert_eq!(
        PrivateKey::from_be_bytes(&[0; 40]).err(),
        Some(CurveError::InvalidScalar)
    );
    assert_eq!(
        PrivateKey::from_be_bytes(&[0]).err(),
        Some(CurveError::InvalidScalar)
    );
    assert_eq!(
        PrivateKey::from_be_bytes(&n).err(),
        Some(CurveError::InvalidScalar)
    );
    assert_eq!(
        PrivateKey::from_be_bytes(&add_small(&n, 1)).err(),
        Some(CurveError::InvalidScalar)
    );
    assert_eq!(
        PrivateKey::from_be_bytes(&[0xff; 40]).err(),
        Some(CurveError::InvalidScalar)
    );
    assert_eq!(
        PrivateKey::from_be_bytes(&[1; 41]).err(),
        Some(CurveError::InvalidScalar)
    );
    let mut n_minus_1 = n.clone();
    *n_minus_1.last_mut().unwrap() -= 1;
    PrivateKey::from_be_bytes(&n_minus_1).expect("n - 1 is the largest valid key");
    // d = 1 is accepted as one byte and gives G.
    let one = PrivateKey::from_be_bytes(&[1]).unwrap();
    assert_eq!(one.public_key().to_uncompressed().to_vec(), g_bytes());
    assert_eq!(one.to_scalar(), scalar(1));
}

#[test]
fn generated_keys_are_valid_distinct_and_repeatable_from_the_same_source() {
    let a = PrivateKey::generate(&mut TestRng::new("a"));
    let a_again = PrivateKey::generate(&mut TestRng::new("a"));
    let b = PrivateKey::generate(&mut TestRng::new("b"));
    assert_eq!(a.to_be_bytes()[..], a_again.to_be_bytes()[..]);
    assert_ne!(a.to_be_bytes()[..], b.to_be_bytes()[..]);
    // The public key decodes again with full validation and matches d * G.
    let pk = a.public_key();
    assert_eq!(
        PublicKey::from_uncompressed(&pk.to_uncompressed()).unwrap(),
        pk
    );
    assert_eq!(pk.point(), Point::mul_generator(&a.to_scalar()));
    // A stream of keys never gives zero or out-of-range keys.
    let mut rng = TestRng::new("many");
    for _ in 0..20 {
        let k = PrivateKey::generate(&mut rng);
        PrivateKey::from_be_bytes(&*k.to_be_bytes()).expect("generated key is in range");
    }
    // Debug output never shows the key.
    assert_eq!(format!("{a:?}"), "PrivateKey(..)");
    assert_eq!(format!("{:?}", a.to_scalar()), "Scalar(..)");
}

#[test]
fn ecdh_is_symmetric_and_is_the_x_coordinate() {
    let a = PrivateKey::generate(&mut TestRng::new("alice"));
    let b = PrivateKey::generate(&mut TestRng::new("bob"));
    let ab = a.ecdh(&b.public_key());
    let ba = b.ecdh(&a.public_key());
    assert_eq!(ab[..], ba[..]);
    let shared_point = b.public_key().point().mul(&a.to_scalar());
    assert_eq!(ab[..], shared_point.to_uncompressed().unwrap()[1..41]);
}

// ---------------------------------------------------------------- ECDSA

#[test]
fn sign_then_verify_both_hashes_and_deterministic() {
    let key = PrivateKey::generate(&mut TestRng::new("signer"));
    let public = key.public_key();
    for alg in [HashAlg::Sha256, HashAlg::Sha384] {
        let sig = key.sign(alg, b"message");
        assert_eq!(sig, key.sign(alg, b"message"), "deterministic");
        assert_ne!(sig, key.sign(alg, b"message2"));
        public.verify(alg, b"message", &sig).unwrap();
        assert_eq!(
            public.verify(alg, b"message2", &sig),
            Err(CurveError::BadSignature)
        );
        let other = PrivateKey::generate(&mut TestRng::new("other")).public_key();
        assert_eq!(
            other.verify(alg, b"message", &sig),
            Err(CurveError::BadSignature)
        );
        // Prehash variants agree with the convenience ones.
        assert_eq!(key.sign_prehash(alg, &alg.digest(b"message")), sig);
        public
            .verify_prehash(&alg.digest(b"message"), &sig)
            .unwrap();
    }
    // The hash used for the nonce differs, so SHA-256 and SHA-384 signatures differ.
    assert_ne!(
        key.sign(HashAlg::Sha256, b"m"),
        key.sign(HashAlg::Sha384, b"m")
    );
}

/// Parse `30 len 02 lr r 02 ls s` into (r, s) byte vectors (as written, with padding).
fn split_sig(sig: &[u8]) -> (Vec<u8>, Vec<u8>) {
    assert_eq!(sig[0], 0x30);
    let (body, rest) = if sig[1] & 0x80 == 0 {
        (&sig[2..], sig[1] as usize)
    } else {
        (&sig[3..], sig[2] as usize)
    };
    assert_eq!(body.len(), rest);
    assert_eq!(body[0], 0x02);
    let lr = body[1] as usize;
    let r = body[2..2 + lr].to_vec();
    assert_eq!(body[2 + lr], 0x02);
    let ls = body[3 + lr] as usize;
    let s = body[4 + lr..4 + lr + ls].to_vec();
    (r, s)
}

fn der(r: &[u8], s: &[u8]) -> Vec<u8> {
    let mut body = vec![0x02, r.len() as u8];
    body.extend(r);
    body.extend([0x02, s.len() as u8]);
    body.extend(s);
    let mut out = vec![0x30, body.len() as u8];
    out.extend(body);
    out
}

fn int_bytes(v: &[u8]) -> Vec<u8> {
    // Minimal DER INTEGER content for an unsigned big-endian number.
    let mut v: Vec<u8> = v.iter().copied().skip_while(|b| *b == 0).collect();
    if v.is_empty() {
        v.push(0);
    }
    if v[0] & 0x80 != 0 {
        v.insert(0, 0);
    }
    v
}

#[test]
fn high_s_signatures_are_accepted() {
    // (r, n - s) is as valid as (r, s). We do not normalise (see PublicKey::verify).
    let key = PrivateKey::generate(&mut TestRng::new("signer"));
    let public = key.public_key();
    let sig = key.sign(HashAlg::Sha256, b"high or low");
    let (r, s) = split_sig(&sig);
    // n - s, computed with the u128 chunks avoided: do it byte-wise.
    let n = unhex(params::N_HEX);
    let mut s40 = vec![0u8; 40 - s.iter().skip_while(|b| **b == 0).count()];
    s40.extend(s.iter().skip_while(|b| **b == 0));
    let mut flipped = vec![0u8; 40];
    let mut borrow = 0i16;
    for i in (0..40).rev() {
        let mut d = n[i] as i16 - s40[i] as i16 - borrow;
        borrow = 0;
        if d < 0 {
            d += 256;
            borrow = 1;
        }
        flipped[i] = d as u8;
    }
    let other = der(&r, &int_bytes(&flipped));
    assert_ne!(other, sig);
    public
        .verify(HashAlg::Sha256, b"high or low", &other)
        .expect("the other S form verifies");
    public
        .verify(HashAlg::Sha256, b"high or low", &sig)
        .unwrap();
}

#[test]
fn malformed_signatures_are_rejected() {
    let key = PrivateKey::generate(&mut TestRng::new("signer"));
    let public = key.public_key();
    let msg = b"sig parsing";
    let sig = key.sign(HashAlg::Sha256, msg);
    public.verify(HashAlg::Sha256, msg, &sig).unwrap();
    let (r, s) = split_sig(&sig);
    let n = unhex(params::N_HEX);
    let mut bad: Vec<(&str, Vec<u8>)> = vec![];
    bad.push(("empty", vec![]));
    bad.push(("one byte", vec![0x30]));
    bad.push(("truncated", sig[..sig.len() - 1].to_vec()));
    let mut t = sig.clone();
    t.push(0);
    bad.push(("trailing byte", t));
    let mut t = sig.clone();
    t[0] = 0x31;
    bad.push(("SET instead of SEQUENCE", t));
    let mut t = sig.clone();
    t[2] = 0x03;
    bad.push(("BIT STRING instead of INTEGER", t));
    // Wrong overall length (too long / too short by one).
    let mut t = sig.clone();
    t[1] += 1;
    bad.push(("length too long", t));
    let mut t = sig.clone();
    t[1] -= 1;
    bad.push(("length too short", t));
    // Long-form length where the short form is required (BER, not DER).
    let mut t = vec![0x30, 0x81, sig[1]];
    t.extend(&sig[2..]);
    bad.push(("long-form length for a short value", t));
    // Indefinite length.
    let mut t = vec![0x30, 0x80];
    t.extend(&sig[2..]);
    t.extend([0, 0]);
    bad.push(("indefinite length", t));
    // Non-minimal integers: an extra leading zero byte.
    let mut padded_r = vec![0];
    padded_r.extend(&r);
    bad.push(("r with a redundant leading zero", der(&padded_r, &s)));
    let mut padded_s = vec![0];
    padded_s.extend(&s);
    bad.push(("s with a redundant leading zero", der(&r, &padded_s)));
    // Negative integer: r with the top bit set and no padding byte.
    bad.push(("negative r", der(&[0x80, 1, 2], &s)));
    bad.push(("empty r", der(&[], &s)));
    bad.push(("r = 0", der(&[0], &s)));
    bad.push(("s = 0", der(&r, &[0])));
    bad.push(("r = n", der(&int_bytes(&n), &s)));
    bad.push(("s = n", der(&r, &int_bytes(&n))));
    bad.push(("r = 2^320 - 1", der(&int_bytes(&[0xff; 40]), &s)));
    bad.push(("r too long (41 bytes)", der(&int_bytes(&[0x7f; 41]), &s)));
    // Plain 80-byte r||s (the P1363 form) is not DER.
    let mut p1363 = vec![0u8; 80];
    p1363[40 - r.iter().skip_while(|b| **b == 0).count()..40].copy_from_slice(
        &r.iter()
            .copied()
            .skip_while(|b| *b == 0)
            .collect::<Vec<_>>(),
    );
    bad.push(("raw r||s", p1363));
    for (what, sig) in bad {
        let err = public.verify(HashAlg::Sha256, msg, &sig).err();
        assert_eq!(
            err,
            Some(CurveError::MalformedSignature),
            "{what}: {}",
            hex(&sig)
        );
    }
    // A well-formed signature with values in range but wrong is BadSignature, not Malformed.
    assert_eq!(
        public.verify(
            HashAlg::Sha256,
            msg,
            &der(&int_bytes(&[5]), &int_bytes(&[6]))
        ),
        Err(CurveError::BadSignature)
    );
}
