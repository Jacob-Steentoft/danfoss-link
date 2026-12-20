//! Independent answers for the curve code: `tests/fixtures/curve_vectors.json`,
//! made by `make_curve_vectors.py`. Expected values come from a Python big-integer implementation
//! and from OpenSSL (see the script); nothing here is computed by the code under test.
//!
//! Also the group-law edge cases (identity, negation, doubling, k and n-k) and the odd corners of
//! ECDH and ECDSA (peer key equal to our own key or to the generator, digests of every length).

mod common;

use common::{TestRng, hex, unhex};
use danfoss_link::curve::{
    CurveError, HashAlg, Point, PrivateKey, PublicKey, Scalar, params, rand_core::TryRng,
};
use serde_json::Value;

fn vectors() -> Value {
    let text = std::fs::read_to_string("tests/fixtures/curve_vectors.json").unwrap();
    serde_json::from_str(&text).unwrap()
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_else(|| panic!("no {key} in {v}"))
}

fn scalar(hexstr: &str) -> Scalar {
    Scalar::from_be_bytes_reduced(&unhex(hexstr)).unwrap()
}

fn point_hex(p: &Point) -> Option<String> {
    p.to_uncompressed().ok().map(|b| hex(&b))
}

fn expected(v: &Value, key: &str) -> Option<String> {
    v[key].as_str().map(str::to_string)
}

/// n - 1 as a scalar, which is -1.
fn minus_one() -> Scalar {
    let mut n = unhex(params::N_HEX);
    *n.last_mut().unwrap() -= 1;
    scalar(&hex(&n))
}

#[test]
fn k_times_g_matches_python_and_openssl() {
    let doc = vectors();
    let mut n = 0;
    for t in doc["mul_g"].as_array().unwrap() {
        let k = scalar(s(t, "k"));
        let got = Point::mul_generator(&k);
        assert_eq!(point_hex(&got), expected(t, "point"), "k = {}", s(t, "k"));
        // The same through the general multiplication of the generator point.
        assert_eq!(point_hex(&Point::generator().mul(&k)), expected(t, "point"));
        n += 1;
    }
    assert_eq!(n, 65);
}

#[test]
fn k_times_an_arbitrary_point_matches_python() {
    let doc = vectors();
    for t in doc["mul_p"].as_array().unwrap() {
        let p = Point::mul_generator(&scalar(s(t, "m")));
        let got = p.mul(&scalar(s(t, "k")));
        assert_eq!(
            point_hex(&got),
            expected(t, "point"),
            "m = {}, k = {}",
            s(t, "m"),
            s(t, "k")
        );
        // Re-decoding the encoded point must give the same point (affine round trip).
        let again = Point::from_uncompressed(&got.to_uncompressed().unwrap()).unwrap();
        assert_eq!(again, got);
    }
}

#[test]
fn point_addition_matches_python_including_doubling_and_p_plus_minus_p() {
    let doc = vectors();
    let (mut doublings, mut identities) = (0, 0);
    for t in doc["add"].as_array().unwrap() {
        let (a, b) = (scalar(s(t, "a")), scalar(s(t, "b")));
        let (p, q) = (Point::mul_generator(&a), Point::mul_generator(&b));
        let sum = p.add(&q);
        assert_eq!(point_hex(&sum), expected(t, "sum"), "a = {}", s(t, "a"));
        assert_eq!(point_hex(&q.add(&p)), expected(t, "sum"), "commutative");
        doublings += (p == q) as usize;
        identities += sum.is_identity() as usize;
        if sum.is_identity() {
            assert_eq!(sum, Point::identity());
        }
    }
    assert!(
        doublings >= 3 && identities >= 3,
        "{doublings} {identities}"
    );
}

#[test]
fn scalars_reduce_like_python_integers_do() {
    let doc = vectors();
    for t in doc["reduce"].as_array().unwrap() {
        let got = Scalar::from_be_bytes_reduced(&unhex(s(t, "input"))).unwrap();
        assert_eq!(
            hex(&*got.to_be_bytes()),
            s(t, "expected"),
            "input {}",
            s(t, "input")
        );
    }
}

#[test]
fn ecdh_matches_python_and_openssl() {
    let doc = vectors();
    for t in doc["ecdh"].as_array().unwrap() {
        let d = PrivateKey::from_be_bytes(&unhex(s(t, "d"))).unwrap();
        let m = PrivateKey::from_be_bytes(&unhex(s(t, "peer_m"))).unwrap();
        assert_eq!(
            hex(&*d.ecdh(&m.public_key())),
            s(t, "shared"),
            "d = {}",
            s(t, "d")
        );
        // And the other direction gives the same secret when we have both private keys.
        assert_eq!(hex(&*m.ecdh(&d.public_key())), s(t, "shared"));
    }
}

// ------------------------------------------------------------------------- group laws

#[test]
fn n_minus_one_times_g_is_minus_g_and_k_plus_n_minus_k_is_the_identity() {
    let g = Point::generator();
    let minus_g = Point::mul_generator(&minus_one());
    let (gb, mb) = (
        g.to_uncompressed().unwrap(),
        minus_g.to_uncompressed().unwrap(),
    );
    assert_eq!(gb[..41], mb[..41], "same x");
    assert_ne!(gb[41..], mb[41..], "different y");
    // y + y' = p: the two y values add up to the field prime.
    let mut carry = 0u16;
    let p = unhex(params::P_HEX);
    for i in (0..40).rev() {
        let t = gb[41 + i] as u16 + mb[41 + i] as u16 + carry;
        assert_eq!(t as u8, p[i]);
        carry = t >> 8;
    }
    assert_eq!(carry, 0);
    assert!(g.add(&minus_g).is_identity());
    assert!(minus_g.add(&g).is_identity());

    let mut rng = TestRng::new("k and n-k");
    for _ in 0..8 {
        let key = PrivateKey::generate(&mut rng);
        let k = key.to_scalar();
        let p = Point::mul_generator(&k);
        let minus_p = p.mul(&minus_one());
        assert!(p.add(&minus_p).is_identity(), "P + (-P)");
        assert_eq!(minus_p.add(&p), Point::identity());
        // (-1) * (-P) = P
        assert_eq!(minus_p.mul(&minus_one()), p);
        // doubling: P + P = 2 P, and 2 P + (-P) = P
        let two = Scalar::from_be_bytes_reduced(&[2]).unwrap();
        assert_eq!(p.add(&p), p.mul(&two));
        assert_eq!(p.add(&p).add(&minus_p), p);
    }
}

#[test]
fn identity_and_zero_behave() {
    let g = Point::generator();
    let zero = Scalar::from_be_bytes_reduced(&[0]).unwrap();
    let id = Point::identity();
    assert!(id.add(&id).is_identity());
    assert!(id.mul(&minus_one()).is_identity());
    assert!(g.mul(&zero).is_identity());
    assert!(Point::mul_generator(&zero).is_identity());
    assert_eq!(id.to_uncompressed(), Err(CurveError::Identity));
    assert_eq!(PublicKey::from_point(id), Err(CurveError::Identity));
    // n * G: n reduces to zero.
    let n = Scalar::from_be_bytes_reduced(&unhex(params::N_HEX)).unwrap();
    assert!(Point::mul_generator(&n).is_identity());
    // The all-zero point and other junk with a valid length and prefix are refused, not panics.
    let mut zeros = [0u8; 81];
    zeros[0] = 4;
    assert_eq!(
        Point::from_uncompressed(&zeros),
        Err(CurveError::NotOnCurve)
    );
    let mut ones = [0xffu8; 81];
    ones[0] = 4;
    assert_eq!(
        Point::from_uncompressed(&ones),
        Err(CurveError::CoordinateOutOfRange)
    );
}

// ------------------------------------------------------------------------- ECDH corners

#[test]
fn ecdh_with_our_own_key_its_negative_and_the_generator_does_not_panic() {
    let mut rng = TestRng::new("ecdh corners");
    for _ in 0..4 {
        let key = PrivateKey::generate(&mut rng);
        let d = key.to_scalar();
        let own = key.public_key();
        // d * (d G) = d^2 G
        let d2g = Point::mul_generator(&d).mul(&d);
        let x_d2g = d2g.to_uncompressed().unwrap()[1..41].to_vec();
        assert_eq!(key.ecdh(&own)[..], x_d2g[..]);
        // peer = -own: d * (-dG) = -(d^2 G): the same x
        let minus_own =
            PublicKey::from_point(own.point().mul(&minus_one())).expect("-Q is a valid key");
        assert_ne!(minus_own, own);
        assert_eq!(key.ecdh(&minus_own)[..], x_d2g[..]);
        // peer = G: d G, x of the public key itself
        let g = PublicKey::from_point(Point::generator()).unwrap();
        assert_eq!(key.ecdh(&g)[..], own.to_uncompressed()[1..41]);
    }
    // The extreme private keys 1 and n - 1 against the extreme peers G and -G.
    let one = PrivateKey::from_be_bytes(&[1]).unwrap();
    let mut nm1 = unhex(params::N_HEX);
    *nm1.last_mut().unwrap() -= 1;
    let max = PrivateKey::from_be_bytes(&nm1).unwrap();
    let g = PublicKey::from_point(Point::generator()).unwrap();
    let minus_g = max.public_key();
    assert_eq!(one.ecdh(&g)[..], g.to_uncompressed()[1..41]);
    assert_eq!(max.ecdh(&g)[..], minus_g.to_uncompressed()[1..41]);
    assert_eq!(max.ecdh(&minus_g)[..], g.to_uncompressed()[1..41]);
}

// ------------------------------------------------------------------------- ECDSA

fn key_and_public(doc: &Value, i: u64) -> (PrivateKey, PublicKey) {
    let t = &doc["keys"][i as usize];
    let d = PrivateKey::from_be_bytes(&unhex(s(t, "private"))).unwrap();
    let q = PublicKey::from_uncompressed(&unhex(s(t, "public"))).unwrap();
    assert_eq!(d.public_key(), q);
    (d, q)
}

fn alg(name: &str) -> HashAlg {
    match name {
        "sha256" => HashAlg::Sha256,
        "sha384" => HashAlg::Sha384,
        other => panic!("{other}"),
    }
}

#[test]
fn our_rfc6979_signatures_equal_openssls_deterministic_ones_including_nonce_retries() {
    let doc = vectors();
    let mut retries = 0;
    for t in doc["det_sigs"].as_array().unwrap() {
        let (d, q) = key_and_public(&doc, t["key"].as_u64().unwrap());
        let msg = unhex(s(t, "message"));
        let a = alg(s(t, "hash"));
        let sig = d.sign(a, &msg);
        assert_eq!(
            hex(&sig),
            s(t, "signature"),
            "retries: {}",
            t["nonce_retries"]
        );
        q.verify(a, &msg, &sig).unwrap();
        retries += (t["nonce_retries"].as_u64().unwrap() > 0) as usize;
    }
    assert!(
        retries >= 5,
        "only {retries} messages needed a second RFC 6979 candidate"
    );
}

#[test]
fn we_verify_openssl_signatures_over_digests_of_every_length() {
    let doc = vectors();
    let mut lengths = std::collections::BTreeSet::new();
    for t in doc["hash_sigs"].as_array().unwrap() {
        let (_, q) = key_and_public(&doc, t["key"].as_u64().unwrap());
        let digest = unhex(s(t, "digest"));
        let sig = unhex(s(t, "signature"));
        q.verify_prehash(&digest, &sig)
            .unwrap_or_else(|e| panic!("{} ({} bytes): {e}", s(t, "via"), digest.len()));
        lengths.insert(digest.len());
        // Any change of the digest must be noticed, wherever it is: in the first 40 bytes.
        for at in [0, digest.len().min(40) - 1] {
            let mut bad = digest.clone();
            bad[at] ^= 1;
            assert_eq!(
                q.verify_prehash(&bad, &sig),
                Err(CurveError::BadSignature),
                "{} bit flip at {at}",
                s(t, "via")
            );
        }
        // Digests longer than 40 bytes are cut to their leftmost 40: bytes after that are ignored
        // (this is SEC 1 / FIPS 186 behaviour, and what openssl does).
        if digest.len() > 40 {
            let mut tail = digest.clone();
            *tail.last_mut().unwrap() ^= 0xff;
            q.verify_prehash(&tail, &sig)
                .expect("bytes beyond 320 bits are not part of the number");
        }
    }
    for len in [7, 20, 28, 32, 39, 40, 41, 48, 64] {
        assert!(lengths.contains(&len), "digest length {len} not covered");
    }
}

#[test]
fn we_sign_digests_of_every_length_like_the_reference_and_openssl_accepts_them() {
    let doc = vectors();
    for t in doc["prehash_sigs"].as_array().unwrap() {
        let (d, q) = key_and_public(&doc, t["key"].as_u64().unwrap());
        let digest = unhex(s(t, "digest"));
        let a = alg(s(t, "nonce_hash"));
        let sig = d.sign_prehash(a, &digest);
        assert_eq!(hex(&sig), s(t, "signature"), "{} bytes", digest.len());
        q.verify_prehash(&digest, &sig).unwrap();
    }
}

#[test]
fn degenerate_digests() {
    let key = PrivateKey::generate(&mut TestRng::new("degenerate"));
    let q = key.public_key();
    // Empty: refused when verifying (never a panic) ...
    let sig = key.sign(HashAlg::Sha256, b"x");
    assert_eq!(q.verify_prehash(&[], &sig), Err(CurveError::BadSignature));
    // ... a one-byte digest and an all-zero digest are signed and verified like any number.
    for digest in [
        vec![0u8],
        vec![1u8],
        vec![0u8; 40],
        vec![0xffu8; 40],
        vec![0xffu8; 1000],
    ] {
        for a in [HashAlg::Sha256, HashAlg::Sha384] {
            let sig = key.sign_prehash(a, &digest);
            q.verify_prehash(&digest, &sig).unwrap();
        }
    }
    // A very long digest does not panic either.
    let long = vec![0x5au8; 1 << 20];
    assert_eq!(q.verify_prehash(&long, &sig), Err(CurveError::BadSignature));
}

#[test]
#[should_panic(expected = "the digest is empty")]
fn signing_an_empty_digest_is_a_clear_panic_in_every_build() {
    let key = PrivateKey::generate(&mut TestRng::new("empty"));
    let _ = key.sign_prehash(HashAlg::Sha256, &[]);
}

#[test]
fn a_signature_does_not_verify_under_another_key_hash_or_message() {
    let a = PrivateKey::generate(&mut TestRng::new("a"));
    let b = PrivateKey::generate(&mut TestRng::new("b"));
    let sig = a.sign(HashAlg::Sha384, b"msg");
    assert!(a.public_key().verify(HashAlg::Sha384, b"msg", &sig).is_ok());
    assert_eq!(
        b.public_key().verify(HashAlg::Sha384, b"msg", &sig),
        Err(CurveError::BadSignature)
    );
    assert_eq!(
        a.public_key().verify(HashAlg::Sha256, b"msg", &sig),
        Err(CurveError::BadSignature)
    );
    assert_eq!(
        a.public_key().verify(HashAlg::Sha384, b"msh", &sig),
        Err(CurveError::BadSignature)
    );
}

// ------------------------------------------------------------------------- key generation

#[test]
fn generated_keys_cover_the_whole_range_below_n() {
    // The 320-bit order sits in a 384-bit integer; a bug there would show as keys that never use
    // the top bits, or as a skewed top byte. n starts with 0xd3, so the top byte of a uniform
    // key is at most 0xd3, and the share of keys with the top bit set is (0.826 - 0.5) / 0.826,
    // about 39 percent.
    let mut rng = TestRng::new("range");
    let mut high = 0;
    let mut max_top = 0u8;
    let mut min_top = 0xffu8;
    let total = 400;
    for _ in 0..total {
        let k = PrivateKey::generate(&mut rng);
        let top = k.to_be_bytes()[0];
        high += (top & 0x80 != 0) as usize;
        max_top = max_top.max(top);
        min_top = min_top.min(top);
        assert!(top <= 0xd3);
    }
    assert!(max_top >= 0xc0, "max top byte {max_top:#x}");
    assert!(min_top < 0x10, "min top byte {min_top:#x}");
    let share = high as f64 / total as f64;
    assert!(
        (0.30..0.50).contains(&share),
        "share with top bit set: {share}"
    );
    // The rng trait is only here so the import is used in every configuration.
    let mut b = [0u8; 1];
    rng.try_fill_bytes(&mut b).unwrap();
}
