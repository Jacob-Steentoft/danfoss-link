//! Tests of the keys and certificates module against OpenSSL-made files, the reference
//! repository's fixtures and our own output.

mod common;

use common::{TestRng, hex, unhex};
use danfoss_link::cert::{
    CertError, Identity, PeerCertificate, SignatureAlgorithm, build_self_signed_certificate,
    load_private_key, parse_spki, pem_blocks, pem_encode, spki_to_pem,
};
use danfoss_link::curve::{CurveError, PrivateKey, params};
use der::{Decode, Encode};
use sha1::{Digest, Sha1};
use std::time::{Duration, UNIX_EPOCH};

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("tests/fixtures/{name}"))
        .unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn cert(name: &str) -> PeerCertificate {
    PeerCertificate::from_pem(&fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn der_of(name: &str) -> Vec<u8> {
    pem_blocks(&fixture(name)).unwrap().remove(0).1
}

/// Position of `needle` in `haystack` (must occur exactly once).
fn find_once(haystack: &[u8], needle: &[u8]) -> usize {
    let hits: Vec<usize> = haystack
        .windows(needle.len())
        .enumerate()
        .filter(|(_, w)| *w == needle)
        .map(|(i, _)| i)
        .collect();
    assert_eq!(
        hits.len(),
        1,
        "expected exactly one occurrence, found {}",
        hits.len()
    );
    hits[0]
}

// ------------------------------------------------------------ reference repository fixtures

#[test]
fn the_reference_app_certificate_and_key_belong_together() {
    // app_brainpool_cert.pem / app_brainpool_key.pem come from ha-danfoss-link's tests: a
    // certificate with EXPLICIT curve parameters and a PKCS#8 key with explicit parameters whose
    // inner SEC1 key carries no parameters, only the public key.
    let id = Identity::from_pem(
        &fixture("app_brainpool_cert.pem"),
        &fixture("app_brainpool_key.pem"),
    )
    .expect("key and certificate match");
    let c = id.certificate();
    assert_eq!(id.key().public_key(), *c.public_key());
    c.verify_subject_key_identifier()
        .expect("SKI is SHA-1 of the key");
    assert_eq!(c.signature_algorithm(), Ok(SignatureAlgorithm::EcdsaSha256));
    c.verify_self_signature().expect("self signature");
    assert_eq!(id.peer_id().len(), 59, "20 bytes as aa:bb:..");

    // A key from another file does not belong to it.
    let other = fixture("openssl_named_key.pem");
    assert_eq!(
        Identity::from_pem(&fixture("app_brainpool_cert.pem"), &other).err(),
        Some(CertError::KeyMismatch)
    );
}

#[test]
fn exact_spki_bytes_and_pem_text() {
    let c = cert("app_brainpool_cert.pem");
    let der = c.der();
    // The SPKI is a verbatim slice of the certificate (never re-encoded) ...
    let at = find_once(der, c.spki_der());
    assert_eq!(c.spki_der()[0], 0x30);
    // ... 373 bytes of content plus the 4-byte header, as `openssl asn1parse` reports it.
    assert_eq!(c.spki_der().len(), 377);
    assert!(at > 100);
    // PEM: label, 64-column lines, trailing newline, and decodes back to the same bytes.
    let pem = c.public_key_pem();
    assert!(
        pem.starts_with("-----BEGIN PUBLIC KEY-----\n")
            && pem.ends_with("-----END PUBLIC KEY-----\n")
    );
    for line in pem.lines().filter(|l| !l.starts_with("-----")) {
        assert!(line.len() <= 64);
    }
    assert_eq!(
        pem_blocks(&pem).unwrap(),
        vec![("PUBLIC KEY".to_string(), c.spki_der().to_vec())]
    );
    assert_eq!(pem, spki_to_pem(c.spki_der()));
}

// ------------------------------------------------------------ OpenSSL-made certificates

#[test]
fn openssl_named_curve_certificate() {
    let c = cert("openssl_named_cert.pem");
    c.verify_subject_key_identifier().unwrap();
    c.verify_self_signature().unwrap();
    // spki_to_pem gives the very text OpenSSL writes for `-pubkey`.
    assert_eq!(c.public_key_pem(), fixture("openssl_named_pubkey.pem"));
    // The key file in all its forms: SEC1, PKCS#8, and with a leading EC PARAMETERS block.
    for key in [
        "openssl_named_key.pem",
        "openssl_named_key_pkcs8.pem",
        "openssl_named_key_with_params_block.pem",
    ] {
        let id = Identity::from_pem(&fixture("openssl_named_cert.pem"), &fixture(key));
        // The third file is a different key (made separately), so only the first two match.
        match key {
            "openssl_named_key_with_params_block.pem" => {
                assert_eq!(id.err(), Some(CertError::KeyMismatch))
            }
            _ => {
                id.unwrap_or_else(|e| panic!("{key}: {e}"));
            }
        }
    }
    // The key with the parameters block loads on its own (the block is skipped).
    load_private_key(&fixture("openssl_named_key_with_params_block.pem")).unwrap();
}

#[test]
fn openssl_explicit_parameters_certificate() {
    let c = cert("openssl_explicit_cert.pem");
    c.verify_subject_key_identifier().unwrap();
    c.verify_self_signature().unwrap();
    // The SPKI is the explicit form, byte for byte as in the certificate.
    assert!(c.spki_der().len() > 300);
    find_once(c.der(), c.spki_der());
    // SEC1 key with explicit parameters inside, and the same key as PKCS#8 with explicit
    // parameters.
    for key in ["openssl_explicit_key.pem", "openssl_explicit_key_pkcs8.pem"] {
        Identity::from_pem(&fixture("openssl_explicit_cert.pem"), &fixture(key))
            .unwrap_or_else(|e| panic!("{key}: {e}"));
    }
}

#[test]
fn a_certificate_on_another_curve_is_refused() {
    let err = PeerCertificate::from_pem(&fixture("openssl_p256_cert.pem")).unwrap_err();
    assert_eq!(
        err,
        CertError::UnsupportedCurve("1.2.840.10045.3.1.7".into())
    );
    let err = load_private_key(&fixture("openssl_p256_key.pem")).unwrap_err();
    assert_eq!(
        err,
        CertError::UnsupportedCurve("1.2.840.10045.3.1.7".into())
    );
}

#[test]
fn explicit_parameters_must_match_in_every_number() {
    let original = der_of("openssl_explicit_cert.pem");
    assert!(PeerCertificate::from_der(&original).is_ok());

    let flip = |needle: Vec<u8>, byte_in_needle: usize| {
        let mut der = original.clone();
        let at = find_once(&der, &needle) + byte_in_needle;
        der[at] ^= 0x01;
        PeerCertificate::from_der(&der).err()
    };
    let mut generator = vec![0x04];
    generator.extend(unhex(params::GX_HEX));
    generator.extend(unhex(params::GY_HEX));
    // The case the Python code misses: everything equal except the generator.
    assert_eq!(
        flip(generator.clone(), 1),
        Some(CertError::ParameterMismatch("generator point"))
    );
    assert_eq!(
        flip(generator.clone(), 80),
        Some(CertError::ParameterMismatch("generator point"))
    );
    assert_eq!(
        flip(unhex(params::P_HEX), 39),
        Some(CertError::ParameterMismatch("prime p"))
    );
    assert_eq!(
        flip(unhex(params::A_HEX), 0),
        Some(CertError::ParameterMismatch("coefficient a"))
    );
    assert_eq!(
        flip(unhex(params::B_HEX), 20),
        Some(CertError::ParameterMismatch("coefficient b"))
    );
    // The order appears once as a number inside the parameters (the key's own coordinates are
    // different numbers).
    assert_eq!(
        flip(unhex(params::N_HEX), 39),
        Some(CertError::ParameterMismatch("order"))
    );

    // Version 1 -> 2 and cofactor 1 -> 2: edit the two small INTEGERs around the known neighbours.
    let params_start = find_once(&original, &[0x30, 0x82, 0x01, 0x10, 0x02, 0x01, 0x01]);
    let mut der = original.clone();
    der[params_start + 6] = 2;
    assert_eq!(
        PeerCertificate::from_der(&der).err(),
        Some(CertError::ParameterMismatch("version is not 1"))
    );
    let n = unhex(params::N_HEX);
    let n_at = find_once(&original, &n);
    assert_eq!(
        &original[n_at + 40..n_at + 43],
        &[0x02, 0x01, 0x01],
        "cofactor INTEGER follows the order"
    );
    let mut der = original.clone();
    der[n_at + 42] = 2;
    assert_eq!(
        PeerCertificate::from_der(&der).err(),
        Some(CertError::ParameterMismatch("cofactor"))
    );

    // A public key that is not on the curve is refused even with right parameters.
    let mut der = original.clone();
    let last_point_byte = find_once(&original, &{
        let k = cert("openssl_explicit_cert.pem")
            .public_key()
            .to_uncompressed();
        k.to_vec()
    }) + 80;
    der[last_point_byte] ^= 1;
    assert_eq!(
        PeerCertificate::from_der(&der).err(),
        Some(CertError::PublicKey(CurveError::NotOnCurve))
    );
}

#[test]
fn damaged_input_is_refused() {
    let der = der_of("openssl_named_cert.pem");
    assert!(PeerCertificate::from_der(&der).is_ok());
    assert!(PeerCertificate::from_der(&[]).is_err());
    assert!(PeerCertificate::from_der(&der[..der.len() - 1]).is_err());
    let mut longer = der.clone();
    longer.push(0);
    assert!(
        PeerCertificate::from_der(&longer).is_err(),
        "trailing bytes"
    );
    assert!(PeerCertificate::from_der(b"not a certificate").is_err());
    assert!(matches!(
        PeerCertificate::from_pem("hello"),
        Err(CertError::Pem(_))
    ));
    assert!(parse_spki(&[0x30, 0x00]).is_err());
}

#[test]
fn a_tampered_certificate_fails_the_self_signature_and_the_key_identifier_check() {
    let original = der_of("openssl_named_cert.pem");
    // Change a letter of the subject name: the signed part changes, the signature does not.
    let mut der = original.clone();
    // The name occurs twice (issuer, subject); change the first.
    let at = der
        .windows(18)
        .position(|w| w == b"openssl-made-named")
        .unwrap()
        + 3;
    der[at] ^= 0x01;
    let c = PeerCertificate::from_der(&der).expect("still parses");
    assert_eq!(c.verify_self_signature(), Err(CertError::BadSignature));
    // Change the SubjectKeyIdentifier: the key identifier check fails (the signature too).
    let c0 = PeerCertificate::from_der(&original).unwrap();
    let ski = c0.subject_key_identifier().unwrap().to_vec();
    assert_eq!(ski.len(), 20);
    let mut der = original.clone();
    // (OpenSSL also copies the same 20 bytes into an AuthorityKeyIdentifier; take the first.)
    let at = der.windows(20).position(|w| w == &ski[..]).unwrap();
    der[at] ^= 0x80;
    let c = PeerCertificate::from_der(&der).unwrap();
    assert_eq!(
        c.verify_subject_key_identifier(),
        Err(CertError::KeyIdentifierMismatch)
    );
    assert_eq!(c.verify_self_signature(), Err(CertError::BadSignature));
}

// ------------------------------------------------------------ our own identity

const KEY_HEX: &str =
    "11e82538633ad29a0300892ec9d62c8a62a0adc5679be84b7e6f28aa4998450577a37c4e259a94da";
const SERIAL: u64 = 3068571300123771585;
const NOW: u64 = 1797422400;

fn our_identity() -> Identity {
    let key = PrivateKey::from_be_bytes(&unhex(KEY_HEX)).unwrap();
    Identity::from_key(key, "Home Assistant", SERIAL, NOW).unwrap()
}

#[test]
fn our_certificate_is_reproduced_byte_for_byte_and_openssl_accepted_it() {
    let id = our_identity();
    // Same key, serial and date -> the very same certificate and key files as when OpenSSL
    // checked them (tests/fixtures/our_identity_*).
    assert_eq!(id.cert_pem(), fixture("our_identity_cert.pem"));
    assert_eq!(*id.key_pem(), fixture("our_identity_key_sec1.pem"));
    assert_eq!(*id.key_pem_pkcs8(), fixture("our_identity_key_pkcs8.pem"));
    assert_eq!(
        id.certificate().public_key_pem(),
        fixture("our_identity_pubkey.pem")
    );
    // What OpenSSL said at fixture time.
    assert_eq!(
        fixture("our_identity_openssl_verify.txt").trim(),
        "self: OK"
    );
    let text = fixture("our_identity_openssl_text.txt");
    for expected in [
        "Version: 3 (0x2)",
        "Serial Number: 3068571300123771585 (0x2a95c156e7d602c1)",
        "Signature Algorithm: ecdsa-with-SHA256",
        "Issuer: CN=Home Assistant",
        "Subject: CN=Home Assistant",
        "Not Before: Dec 15 12:00:00 2026 GMT",
        "Not After : Dec 16 12:00:00 2126 GMT",
        "ASN1 OID: brainpoolP320r1",
        "X509v3 Subject Key Identifier:",
    ] {
        assert!(text.contains(expected), "openssl text lacks {expected:?}");
    }
    assert!(!text.contains("Basic Constraints"), "only one extension");
    // Doing it again, even through a different path, gives the same bytes.
    let again = build_self_signed_certificate(id.key(), "Home Assistant", SERIAL, NOW).unwrap();
    assert_eq!(again, id.certificate().der());
}

#[test]
fn our_certificate_has_the_shape_the_python_code_makes() {
    let id = our_identity();
    let c = id.certificate();
    c.verify_subject_key_identifier().unwrap();
    c.verify_self_signature().unwrap();
    let point = id.key().public_key().to_uncompressed();
    assert_eq!(
        c.subject_key_identifier().unwrap(),
        &Sha1::digest(point)[..]
    );
    assert_eq!(c.peer_id().len(), 59);
    assert_eq!(c.peer_id(), c.peer_id().to_lowercase());

    let x = x509_cert::Certificate::from_der(c.der()).unwrap();
    let tbs = x.tbs_certificate();
    assert_eq!(tbs.version(), x509_cert::certificate::Version::V3);
    assert_eq!(tbs.serial_number().as_bytes(), &SERIAL.to_be_bytes()[..]);
    assert_eq!(tbs.issuer(), tbs.subject());
    assert_eq!(tbs.signature().oid.to_string(), "1.2.840.10045.4.3.2");
    assert!(
        tbs.signature().parameters.is_none(),
        "no parameters, as RFC 5758 wants"
    );
    use x509_cert::time::Time;
    assert!(matches!(tbs.validity().not_before, Time::UtcTime(_)));
    assert!(matches!(tbs.validity().not_after, Time::GeneralTime(_)));
    assert_eq!(
        tbs.validity().not_before.to_unix_duration(),
        Duration::from_secs(NOW - 86400)
    );
    let exts = tbs.extensions().unwrap();
    assert_eq!(exts.len(), 1);
    assert!(!exts[0].critical);
    assert_eq!(exts[0].extn_id.to_string(), "2.5.29.14");
    // The extension is DER `04 14 <20 bytes>` inside its own octet string, and `critical` is
    // absent from the encoding (DER omits a value equal to the default FALSE).
    assert_eq!(exts[0].extn_value.as_bytes().len(), 22);
    let ext_der = exts[0].to_der().unwrap();
    assert!(
        !ext_der.windows(3).any(|w| w == [0x01, 0x01, 0x00]),
        "no BOOLEAN FALSE"
    );
    // The key info is the named curve + the 81-byte point.
    let spki = c.spki_der();
    assert_eq!(&spki[..2], &[0x30, 0x6a]);
    assert_eq!(&spki[spki.len() - 81..], &point[..]);
}

#[test]
fn feb_29_and_the_serial_range() {
    let key = PrivateKey::from_be_bytes(&unhex(KEY_HEX)).unwrap();
    // 2000-02-29 00:00:00 UTC: 2100 is not a leap year, so Python's `replace(year + 100)` would
    // raise; here the end date becomes 28 February.
    let leap = 951782400;
    let der = build_self_signed_certificate(&key, "x", 1, leap).unwrap();
    let x = x509_cert::Certificate::from_der(&der).unwrap();
    let end = x.tbs_certificate().validity().not_after.to_date_time();
    assert_eq!((end.year(), end.month(), end.day()), (2100, 2, 28));
    for bad in [0u64, 1 << 63, u64::MAX] {
        assert!(matches!(
            build_self_signed_certificate(&key, "x", bad, NOW),
            Err(CertError::Invalid(_))
        ));
    }
    assert!(build_self_signed_certificate(&key, "x", (1 << 63) - 1, NOW).is_ok());
    // A name with characters that would need escaping in RFC 4514 text is just stored.
    let weird = "Home, Assistant=\"1\" +é";
    let der = build_self_signed_certificate(&key, weird, 5, NOW).unwrap();
    assert!(PeerCertificate::from_der(&der).is_ok());
}

#[test]
fn generated_identities_round_trip_through_pem() {
    let now = UNIX_EPOCH + Duration::from_secs(NOW);
    let a = Identity::generate(&mut TestRng::new("id-a"), "Home Assistant", now).unwrap();
    let b = Identity::generate(&mut TestRng::new("id-b"), "Home Assistant", now).unwrap();
    assert_ne!(a.cert_pem(), b.cert_pem());
    assert_ne!(a.peer_id(), b.peer_id());
    // Serial: positive, odd, below 2^63.
    let serial = x509_cert::Certificate::from_der(a.certificate().der()).unwrap();
    let s = serial.tbs_certificate().serial_number().as_bytes().to_vec();
    assert!(s.len() <= 8 && s[0] != 0 || s.len() == 1);
    assert_eq!(s.last().unwrap() & 1, 1, "odd");
    assert!(s.len() < 8 || s[0] < 0x80, "below 2^63");

    for key_pem in [a.key_pem(), a.key_pem_pkcs8()] {
        let again = Identity::from_pem(&a.cert_pem(), &key_pem).unwrap();
        assert_eq!(again.certificate().der(), a.certificate().der());
        assert_eq!(
            hex(&*again.key().to_be_bytes()),
            hex(&*a.key().to_be_bytes())
        );
        assert_eq!(again.cert_pem(), a.cert_pem());
        assert_eq!(*again.key_pem(), *a.key_pem());
    }
    assert!(a.key_pem().starts_with("-----BEGIN EC PRIVATE KEY-----\n"));
    assert!(
        a.key_pem_pkcs8()
            .starts_with("-----BEGIN PRIVATE KEY-----\n")
    );
    assert!(a.cert_pem().starts_with("-----BEGIN CERTIFICATE-----\n"));
    // A's key with B's certificate: refused.
    assert_eq!(
        Identity::from_pem(&b.cert_pem(), &a.key_pem()).err(),
        Some(CertError::KeyMismatch)
    );
}

#[test]
fn key_files_with_a_wrong_public_key_or_nothing_usable_are_refused() {
    let sec1 = fixture("our_identity_key_sec1.pem");
    // Flip one base64 character inside the public key part of the SEC1 file.
    let mut lines: Vec<String> = sec1.lines().map(str::to_string).collect();
    let target = &mut lines[3];
    let c = target.remove(5);
    target.insert(5, if c == 'A' { 'B' } else { 'A' });
    let broken = lines.join("\n") + "\n";
    assert!(load_private_key(&broken).is_err());
    assert!(matches!(
        load_private_key("nothing here"),
        Err(CertError::Pem(_))
    ));
    assert!(matches!(
        load_private_key(&fixture("openssl_named_cert.pem")),
        Err(CertError::Pem(_))
    ));
}

#[test]
fn pem_encoding_matches_the_python_helper() {
    // 100 bytes -> 136 base64 characters -> lines of 64, 64, 8.
    let text = pem_encode("TEST", &[0xabu8; 100]);
    let lines: Vec<&str> = text.split('\n').collect();
    assert_eq!(lines[0], "-----BEGIN TEST-----");
    assert_eq!(lines[1].len(), 64);
    assert_eq!(lines[2].len(), 64);
    assert_eq!(lines[3].len(), 8);
    assert_eq!(lines[4], "-----END TEST-----");
    assert_eq!(lines[5], "");
    // And the block reader takes it back.
    assert_eq!(
        pem_blocks(&text).unwrap(),
        vec![("TEST".to_string(), vec![0xab; 100])]
    );
    assert!(pem_blocks("-----BEGIN X-----\n!!!!\n-----END X-----\n").is_err());
    assert!(pem_blocks("-----BEGIN X-----\nAAAA\n").is_err());
}
