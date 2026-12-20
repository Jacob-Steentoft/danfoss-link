//! Project Wycheproof test vectors (Google/C2SP, Apache-2.0, see tests/vectors/README.md) for
//! brainpoolP320r1: ECDH and ECDSA. They are written to catch the classic mistakes: missing
//! point validation, sloppy DER, range checks, wrong truncation of long hashes.
//!
//! The expected behaviour is: every `valid` vector passes, every `invalid` one is rejected;
//! `acceptable` vectors (only the ECDH file has any) may go either way, and the numbers are
//! printed and pinned here.

mod common;

use common::{hex, unhex};
use danfoss_link::cert::{CertError, parse_spki};
use danfoss_link::curve::{CurveError, HashAlg, PrivateKey, PublicKey};
use serde_json::Value;
use sha3::{Digest, Sha3_384};
use std::collections::BTreeMap;

fn load(name: &str) -> Value {
    let text = std::fs::read_to_string(format!("tests/vectors/{name}")).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_else(|| panic!("no {key} in {v}"))
}

/// Wycheproof writes integers as big-endian two's complement hex of any length.
fn int_to_bytes(hexstr: &str) -> Vec<u8> {
    let padded = if hexstr.len() % 2 == 1 {
        format!("0{hexstr}")
    } else {
        hexstr.to_string()
    };
    let bytes = unhex(&padded);
    let first = bytes.iter().position(|b| *b != 0).unwrap_or(bytes.len());
    bytes[first..].to_vec()
}

#[derive(Default, Debug)]
struct Tally {
    valid_ok: usize,
    invalid_rejected: usize,
    acceptable_accepted: usize,
    acceptable_rejected: usize,
    acceptable_by_flag: BTreeMap<String, (usize, usize)>,
}

#[test]
fn ecdh_brainpoolp320r1() {
    let doc = load("ecdh_brainpoolP320r1_test.json");
    let mut tally = Tally::default();
    let mut total = 0;
    let mut rejection_reasons: BTreeMap<String, usize> = BTreeMap::new();
    for group in doc["testGroups"].as_array().unwrap() {
        assert_eq!(s(group, "curve"), "brainpoolP320r1");
        assert_eq!(
            s(group, "encoding"),
            "asn",
            "every vector carries an ASN.1 SubjectPublicKeyInfo"
        );
        for t in group["tests"].as_array().unwrap() {
            total += 1;
            let id = t["tcId"].as_u64().unwrap();
            let flags: Vec<&str> = t["flags"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f.as_str().unwrap())
                .collect();
            let result = s(t, "result");
            let public = parse_spki(&unhex(s(t, "public")));
            let private = PrivateKey::from_be_bytes(&int_to_bytes(s(t, "private")));
            let shared = s(t, "shared");
            // The result of our ECDH, if the public key was accepted.
            let ours = match (&public, &private) {
                (Ok(p), Ok(k)) => Some(hex(&*k.ecdh(p))),
                _ => None,
            };
            if let Err(e) = &public {
                let reason = match e {
                    CertError::PublicKey(CurveError::NotOnCurve) => {
                        "point not on the curve".to_string()
                    }
                    CertError::PublicKey(other) => format!("{other}"),
                    CertError::ParameterMismatch(what) => {
                        format!("explicit parameters differ: {what}")
                    }
                    CertError::UnsupportedCurve(_) => "other curve".to_string(),
                    CertError::Der(_) => "malformed DER".to_string(),
                    other => format!("{other}"),
                };
                *rejection_reasons.entry(reason).or_default() += 1;
            }
            match result {
                "valid" => {
                    let k = private
                        .as_ref()
                        .unwrap_or_else(|e| panic!("tc {id}: private key refused: {e}"));
                    let p = public
                        .as_ref()
                        .unwrap_or_else(|e| panic!("tc {id}: valid public key refused: {e}"));
                    assert_eq!(hex(&*k.ecdh(p)), shared, "tc {id} {flags:?}");
                    tally.valid_ok += 1;
                }
                "invalid" => {
                    assert!(
                        ours.is_none(),
                        "tc {id} {flags:?}: invalid vector was accepted"
                    );
                    // And it is the public key that was refused, not (by accident) the private
                    // key: Wycheproof's private keys are all fine.
                    assert!(
                        private.is_ok() && public.is_err(),
                        "tc {id} {flags:?}: refused for the wrong reason"
                    );
                    tally.invalid_rejected += 1;
                }
                "acceptable" => {
                    let flag = flags.join("+");
                    let entry = tally.acceptable_by_flag.entry(flag).or_default();
                    match ours {
                        Some(x) => {
                            assert_eq!(
                                x, shared,
                                "tc {id} {flags:?}: accepted but a different result"
                            );
                            tally.acceptable_accepted += 1;
                            entry.0 += 1;
                        }
                        None => {
                            tally.acceptable_rejected += 1;
                            entry.1 += 1;
                        }
                    }
                }
                other => panic!("unknown result {other}"),
            }
        }
    }
    eprintln!("ECDH: {total} vectors: {tally:#?}\nrejected because: {rejection_reasons:#?}");
    assert_eq!(total, 771);
    assert_eq!(tally.valid_ok, 489, "valid vectors");
    assert_eq!(tally.invalid_rejected, 52, "invalid vectors");
    // 230 "acceptable" vectors: 222 with malformed ASN.1 (various BER/DER deviations), 1
    // compressed public key, and 7 with explicit parameters that differ from the curve's
    // (modified generator, order, cofactor, ...). We refuse all of them: stricter is fine here.
    assert_eq!(tally.acceptable_accepted, 0);
    assert_eq!(tally.acceptable_rejected, 230);
}

fn der_int(v: &[u8]) -> Vec<u8> {
    let mut v: Vec<u8> = v.iter().copied().skip_while(|b| *b == 0).collect();
    if v.is_empty() {
        v.push(0);
    }
    if v[0] & 0x80 != 0 {
        v.insert(0, 0);
    }
    let mut out = vec![0x02, v.len() as u8];
    out.extend(v);
    out
}

/// r || s (two halves) as DER; `None` for any other length (such a signature is invalid anyway).
fn p1363_to_der(sig: &[u8]) -> Option<Vec<u8>> {
    if sig.len() != 80 {
        return None;
    }
    let mut body = der_int(&sig[..40]);
    body.extend(der_int(&sig[40..]));
    let mut out = vec![0x30, body.len() as u8];
    out.extend(body);
    Some(out)
}

fn run_ecdsa(file: &str, convert_p1363: bool) -> (usize, usize) {
    let doc = load(file);
    let (mut valid, mut invalid) = (0, 0);
    for group in doc["testGroups"].as_array().unwrap() {
        assert_eq!(s(&group["publicKey"], "curve"), "brainpoolP320r1");
        // The key is available as a plain point and as a SubjectPublicKeyInfo: both must give
        // the same key.
        let from_point =
            PublicKey::from_uncompressed(&unhex(s(&group["publicKey"], "uncompressed"))).unwrap();
        let from_der = parse_spki(&unhex(s(group, "publicKeyDer"))).unwrap();
        assert_eq!(from_point, from_der);
        let sha = s(group, "sha");
        for t in group["tests"].as_array().unwrap() {
            let id = t["tcId"].as_u64().unwrap();
            let msg = unhex(s(t, "msg"));
            let sig = unhex(s(t, "sig"));
            let sig = if convert_p1363 {
                p1363_to_der(&sig)
            } else {
                Some(sig)
            };
            let accepted = match (&sig, sha) {
                (None, _) => false,
                (Some(sig), "SHA-384") => from_point.verify(HashAlg::Sha384, &msg, sig).is_ok(),
                (Some(sig), "SHA3-384") => from_point
                    .verify_prehash(&Sha3_384::digest(&msg), sig)
                    .is_ok(),
                (_, other) => panic!("hash {other}"),
            };
            match s(t, "result") {
                "valid" => {
                    assert!(
                        accepted,
                        "{file} tc {id} {:?}: valid signature rejected",
                        t["flags"]
                    );
                    valid += 1;
                }
                "invalid" => {
                    assert!(
                        !accepted,
                        "{file} tc {id} {:?} ({}): invalid signature accepted",
                        t["flags"],
                        s(t, "comment")
                    );
                    invalid += 1;
                }
                other => panic!(
                    "{file}: unexpected result {other} (this file has no acceptable vectors)"
                ),
            }
        }
    }
    eprintln!("{file}: {valid} valid accepted, {invalid} invalid rejected");
    (valid, invalid)
}

#[test]
fn ecdsa_brainpoolp320r1_sha384_der() {
    assert_eq!(
        run_ecdsa("ecdsa_brainpoolP320r1_sha384_test.json", false),
        (179, 310)
    );
}

#[test]
fn ecdsa_brainpoolp320r1_sha3_384_der() {
    assert_eq!(
        run_ecdsa("ecdsa_brainpoolP320r1_sha3_384_test.json", false),
        (185, 304)
    );
}

#[test]
fn ecdsa_brainpoolp320r1_sha384_p1363() {
    // The same checks on the raw r||s form (converted to DER before our verify; vectors whose
    // length is not 80 bytes count as rejected).
    assert_eq!(
        run_ecdsa("ecdsa_brainpoolP320r1_sha384_p1363_test.json", true),
        (178, 87)
    );
}
