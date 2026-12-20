//! OpenSSL as an independent judge of the curve code.
//!
//! `tests/fixtures/curve_oracle.json` was made once with the OpenSSL command line (see
//! `tests/fixtures/README.md` for the exact commands). It holds key pairs, ECDH results and
//! signatures that OpenSSL produced, plus signatures that our code produced and OpenSSL (and a
//! separate Python implementation of RFC 6979) confirmed. These tests do not need OpenSSL.

mod common;

use common::{hex, unhex};
use danfoss_link::curve::{HashAlg, PrivateKey, PublicKey};
use serde_json::Value;

fn oracle() -> Value {
    serde_json::from_str(include_str!("fixtures/curve_oracle.json")).unwrap()
}

fn alg(name: &str) -> HashAlg {
    match name {
        "sha256" => HashAlg::Sha256,
        "sha384" => HashAlg::Sha384,
        other => panic!("{other}"),
    }
}

fn key_pair(doc: &Value, i: u64) -> (PrivateKey, PublicKey) {
    let k = &doc["keys"][i as usize];
    let private = PrivateKey::from_be_bytes(&unhex(k["private"].as_str().unwrap())).unwrap();
    let public = PublicKey::from_uncompressed(&unhex(k["public"].as_str().unwrap())).unwrap();
    (private, public)
}

#[test]
fn private_scalar_gives_the_public_point_openssl_printed() {
    let doc = oracle();
    let keys = doc["keys"].as_array().unwrap();
    assert!(keys.len() >= 5);
    for (i, k) in keys.iter().enumerate() {
        let private = PrivateKey::from_be_bytes(&unhex(k["private"].as_str().unwrap())).unwrap();
        assert_eq!(
            hex(&private.public_key().to_uncompressed()),
            k["public"].as_str().unwrap(),
            "key {i}"
        );
        // And the private key writes back to the same 40 bytes.
        assert_eq!(hex(&*private.to_be_bytes()), k["private"].as_str().unwrap());
    }
}

#[test]
fn ecdh_equals_openssl_pkeyutl_derive() {
    let doc = oracle();
    let cases = doc["ecdh"].as_array().unwrap();
    assert!(cases.len() >= 5);
    for c in cases {
        let (private, _) = key_pair(&doc, c["private_of"].as_u64().unwrap());
        let (_, public) = key_pair(&doc, c["public_of"].as_u64().unwrap());
        assert_eq!(hex(&*private.ecdh(&public)), c["shared"].as_str().unwrap());
    }
}

#[test]
fn we_verify_signatures_made_by_openssl() {
    let doc = oracle();
    let sigs = doc["openssl_signatures"].as_array().unwrap();
    assert!(sigs.len() >= 10);
    let (mut sha256, mut sha384) = (0, 0);
    for s in sigs {
        let (_, public) = key_pair(&doc, s["key"].as_u64().unwrap());
        let hash = s["hash"].as_str().unwrap();
        let message = unhex(s["message"].as_str().unwrap());
        let signature = unhex(s["signature"].as_str().unwrap());
        public
            .verify(alg(hash), &message, &signature)
            .unwrap_or_else(|e| panic!("{e}: {s}"));
        match hash {
            "sha256" => sha256 += 1,
            _ => sha384 += 1,
        }
        // The same signature must not verify for another message or the other hash.
        let mut other = message.clone();
        other.push(0);
        assert!(public.verify(alg(hash), &other, &signature).is_err());
        let other_hash = if hash == "sha256" {
            HashAlg::Sha384
        } else {
            HashAlg::Sha256
        };
        assert!(public.verify(other_hash, &message, &signature).is_err());
    }
    assert!(sha256 >= 5 && sha384 >= 5, "{sha256} {sha384}");
}

#[test]
fn our_signatures_are_still_byte_for_byte_the_ones_openssl_verified() {
    let doc = oracle();
    let sigs = doc["our_signatures"].as_array().unwrap();
    assert!(sigs.len() >= 5);
    let (mut sha256, mut sha384) = (0, 0);
    for s in sigs {
        let (private, public) = key_pair(&doc, s["key"].as_u64().unwrap());
        let hash = s["hash"].as_str().unwrap();
        let message = unhex(s["message"].as_str().unwrap());
        let ours = private.sign(alg(hash), &message);
        assert_eq!(hex(&ours), s["signature"].as_str().unwrap());
        public.verify(alg(hash), &message, &ours).unwrap();
        match hash {
            "sha256" => sha256 += 1,
            _ => sha384 += 1,
        }
    }
    assert!(sha256 >= 2 && sha384 >= 2);
}
