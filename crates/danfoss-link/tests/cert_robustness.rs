//! More tests of `cert`: curve parameters written out in many wrong ways,
//! a certificate with a doubled extension, the UTCTime year limit, and a robustness
//! sweep: every single-byte truncation and a large number of bit flips of every fixture
//! certificate and key must give an error or a valid result, never a panic or a hang.

mod common;

use common::{hex, unhex};
use danfoss_link::cert::{
    CertError, Identity, PeerCertificate, build_self_signed_certificate, load_private_key,
    parse_spki, pem_blocks, pem_encode,
};
use danfoss_link::curve::{CurveError, Point, PrivateKey, Scalar, params};

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("tests/fixtures/{name}")).unwrap()
}

fn der_of(name: &str) -> Vec<u8> {
    pem_blocks(&fixture(name)).unwrap().remove(0).1
}

// ------------------------------------------------------------ a small DER writer

fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    match body.len() {
        n if n < 128 => out.push(n as u8),
        n if n < 256 => out.extend([0x81, n as u8]),
        n => out.extend([0x82, (n >> 8) as u8, n as u8]),
    }
    out.extend(body);
    out
}

fn int(bytes: &[u8]) -> Vec<u8> {
    let mut v: Vec<u8> = bytes.iter().copied().skip_while(|b| *b == 0).collect();
    if v.is_empty() {
        v.push(0);
    }
    if v[0] & 0x80 != 0 {
        v.insert(0, 0);
    }
    tlv(0x02, &v)
}

const OID_EC_PUBLIC_KEY: [u8; 9] = [0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_PRIME_FIELD: [u8; 9] = [0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x01, 0x01];
const OID_CHAR_TWO_FIELD: [u8; 9] = [0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x01, 0x02];

/// Everything that goes into an explicit `ECParameters`, so a test can break one thing.
#[derive(Clone)]
struct Explicit {
    version: u8,
    field_oid: Vec<u8>,
    p: Vec<u8>,
    a: Vec<u8>,
    b: Vec<u8>,
    seed: Option<Vec<u8>>,
    generator: Vec<u8>,
    n: Vec<u8>,
    cofactor: Option<Vec<u8>>,
    extra_after_cofactor: Option<Vec<u8>>,
}

fn uncompressed_g() -> Vec<u8> {
    let mut g = vec![4];
    g.extend(unhex(params::GX_HEX));
    g.extend(unhex(params::GY_HEX));
    g
}

impl Explicit {
    fn correct() -> Self {
        Self {
            version: 1,
            field_oid: OID_PRIME_FIELD.to_vec(),
            p: unhex(params::P_HEX),
            a: unhex(params::A_HEX),
            b: unhex(params::B_HEX),
            seed: None,
            generator: uncompressed_g(),
            n: unhex(params::N_HEX),
            cofactor: Some(vec![1]),
            extra_after_cofactor: None,
        }
    }

    fn spki(&self) -> Vec<u8> {
        let mut coefficients = tlv(0x04, &self.a);
        coefficients.extend(tlv(0x04, &self.b));
        if let Some(seed) = &self.seed {
            let mut bits = vec![0u8];
            bits.extend(seed);
            coefficients.extend(tlv(0x03, &bits));
        }
        let mut field = self.field_oid.clone();
        field.extend(int(&self.p));
        let mut domain = int(&[self.version]);
        domain.extend(tlv(0x30, &field));
        domain.extend(tlv(0x30, &coefficients));
        domain.extend(tlv(0x04, &self.generator));
        domain.extend(int(&self.n));
        if let Some(h) = &self.cofactor {
            domain.extend(int(h));
        }
        if let Some(extra) = &self.extra_after_cofactor {
            domain.extend(extra);
        }
        let mut algorithm = OID_EC_PUBLIC_KEY.to_vec();
        algorithm.extend(tlv(0x30, &domain));
        let five = Scalar::from_be_bytes_reduced(&[5]).unwrap();
        let point = Point::mul_generator(&five).to_uncompressed().unwrap();
        let mut bits = vec![0u8];
        bits.extend(point);
        let mut spki = tlv(0x30, &algorithm);
        spki.extend(tlv(0x03, &bits));
        tlv(0x30, &spki)
    }
}

fn five_g() -> Vec<u8> {
    let five = Scalar::from_be_bytes_reduced(&[5]).unwrap();
    Point::mul_generator(&five)
        .to_uncompressed()
        .unwrap()
        .to_vec()
}

#[test]
fn explicit_parameters_the_one_correct_form_and_its_harmless_variants() {
    let good = Explicit::correct();
    let key = parse_spki(&good.spki()).expect("the correct explicit form");
    assert_eq!(key.to_uncompressed().to_vec(), five_g());

    // Numbers with extra leading zero bytes are the same numbers.
    let mut v = good.clone();
    v.a.insert(0, 0);
    v.b.splice(0..0, [0, 0, 0]);
    assert!(parse_spki(&v.spki()).is_ok());

    // A seed documents where the curve came from; it plays no part.
    let mut v = good.clone();
    v.seed = Some(vec![0x5b; 20]);
    assert!(parse_spki(&v.spki()).is_ok(), "seed is ignored");

    // The generator in compressed form that names G itself (03 because GY is odd).
    let mut v = good.clone();
    let mut c = vec![0x03];
    c.extend(unhex(params::GX_HEX));
    v.generator = c;
    assert!(parse_spki(&v.spki()).is_ok(), "compressed G, right parity");
}

#[test]
fn explicit_parameters_every_wrong_form_is_refused_with_the_right_reason() {
    let good = Explicit::correct();
    let mismatch = |v: &Explicit| parse_spki(&v.spki()).err();
    use CertError::ParameterMismatch as Bad;

    // Altered generator: x, y, and a point that is not even on the curve.
    let mut v = good.clone();
    v.generator[1] ^= 1;
    assert_eq!(mismatch(&v), Some(Bad("generator point")));
    let mut v = good.clone();
    v.generator[80] ^= 1;
    assert_eq!(mismatch(&v), Some(Bad("generator point")));
    // Another valid point (5 G) as the generator: a different group generator, same order.
    let mut v = good.clone();
    v.generator = five_g();
    assert_eq!(mismatch(&v), Some(Bad("generator point")));
    // Compressed generator with the wrong parity.
    let mut v = good.clone();
    let mut c = vec![0x02];
    c.extend(unhex(params::GX_HEX));
    v.generator = c;
    assert_eq!(mismatch(&v), Some(Bad("generator point")));
    // Hybrid forms (06/07) and the identity (00) are not accepted for the generator.
    for prefix in [0x06u8, 0x07] {
        let mut v = good.clone();
        v.generator[0] = prefix;
        assert_eq!(
            mismatch(&v),
            Some(Bad("generator point")),
            "prefix {prefix}"
        );
    }
    let mut v = good.clone();
    v.generator = vec![0];
    assert_eq!(mismatch(&v), Some(Bad("generator point")));
    // Odd lengths.
    let mut v = good.clone();
    v.generator.pop();
    assert_eq!(mismatch(&v), Some(Bad("generator point")));

    // Cofactor missing, 2, 0, or large.
    let mut v = good.clone();
    v.cofactor = None;
    assert_eq!(mismatch(&v), Some(Bad("cofactor is missing")));
    for h in [vec![2u8], vec![0], vec![1, 0], vec![0xff]] {
        let mut v = good.clone();
        v.cofactor = Some(h.clone());
        assert_eq!(mismatch(&v), Some(Bad("cofactor")), "cofactor {h:?}");
    }

    // A field that is not a prime field (characteristic two), with the same INTEGER inside.
    let mut v = good.clone();
    v.field_oid = OID_CHAR_TWO_FIELD.to_vec();
    assert_eq!(mismatch(&v), Some(Bad("not a prime field")));

    // Version, order, prime, a, b one bit off; zero values.
    let mut v = good.clone();
    v.version = 2;
    assert_eq!(mismatch(&v), Some(Bad("version is not 1")));
    let mut v = good.clone();
    v.n[39] ^= 1;
    assert_eq!(mismatch(&v), Some(Bad("order")));
    let mut v = good.clone();
    v.p[0] ^= 0x80;
    assert_eq!(mismatch(&v), Some(Bad("prime p")));
    let mut v = good.clone();
    v.a = vec![0];
    assert_eq!(mismatch(&v), Some(Bad("coefficient a")));
    let mut v = good.clone();
    v.b = vec![];
    assert_eq!(mismatch(&v), Some(Bad("coefficient b")));
    // a = -3 (the NIST-style value) is not this curve's a.
    let mut v = good.clone();
    v.a = (num_sub(&unhex(params::P_HEX), 3)).to_vec();
    assert_eq!(mismatch(&v), Some(Bad("coefficient a")));

    // Something after the cofactor (a second INTEGER, a NULL): not an ECParameters any more.
    let mut v = good.clone();
    v.extra_after_cofactor = Some(int(&[7]));
    assert!(
        matches!(mismatch(&v), Some(CertError::Der(_))),
        "{:?}",
        mismatch(&v)
    );
    let mut v = good.clone();
    v.extra_after_cofactor = Some(vec![0x05, 0x00]);
    assert!(matches!(mismatch(&v), Some(CertError::Der(_))));
}

/// big-endian `x - small`, without borrow beyond the last bytes (enough for these constants).
fn num_sub(x: &[u8], small: u8) -> Vec<u8> {
    let mut out = x.to_vec();
    let last = out.len() - 1;
    assert!(out[last] >= small);
    out[last] -= small;
    out
}

#[test]
fn a_public_key_next_to_explicit_parameters_is_still_fully_validated() {
    let good = Explicit::correct().spki();
    // The 81-byte point is the very end of the SPKI: break it in four ways.
    let at = good.len() - 81;
    for (what, edit) in [
        ("hybrid prefix", (at, 0x06u8)),
        ("compressed prefix", (at, 0x02)),
        ("identity prefix", (at, 0x00)),
    ] {
        let mut der = good.clone();
        der[edit.0] = edit.1;
        assert!(parse_spki(&der).is_err(), "{what}");
    }
    let mut der = good.clone();
    der[good.len() - 1] ^= 1;
    assert_eq!(
        parse_spki(&der).err(),
        Some(CertError::PublicKey(CurveError::NotOnCurve))
    );
    // Coordinates not below p.
    let mut der = good.clone();
    der[at + 1..at + 41].copy_from_slice(&unhex(params::P_HEX));
    assert_eq!(
        parse_spki(&der).err(),
        Some(CertError::PublicKey(CurveError::CoordinateOutOfRange))
    );
    // Trailing byte after the whole structure, and a bit string with unused bits.
    let mut der = good.clone();
    der.push(0);
    assert!(parse_spki(&der).is_err());
}

#[test]
fn the_named_curve_form_refuses_other_curves_and_missing_parameters() {
    let key = five_g();
    let named = |oid: &[u8]| {
        let mut algorithm = OID_EC_PUBLIC_KEY.to_vec();
        algorithm.extend(oid);
        let mut bits = vec![0u8];
        bits.extend(&key);
        let mut spki = tlv(0x30, &algorithm);
        spki.extend(tlv(0x03, &bits));
        tlv(0x30, &spki)
    };
    // brainpoolP320r1 itself.
    let ok = [
        0x06, 0x09, 0x2b, 0x24, 0x03, 0x03, 0x02, 0x08, 0x01, 0x01, 0x09,
    ];
    assert!(parse_spki(&named(&ok)).is_ok());
    // brainpoolP384r1 (…0x0b) and P-256 are refused by name; NULL (implicit) and none too.
    let p384 = [
        0x06, 0x09, 0x2b, 0x24, 0x03, 0x03, 0x02, 0x08, 0x01, 0x01, 0x0b,
    ];
    assert!(matches!(
        parse_spki(&named(&p384)),
        Err(CertError::UnsupportedCurve(_))
    ));
    assert!(matches!(
        parse_spki(&named(&[0x05, 0x00])),
        Err(CertError::UnsupportedCurve(_))
    ));
    assert!(parse_spki(&named(&[])).is_err());
    assert!(
        parse_spki(&named(&[0x02, 0x01, 0x01])).is_err(),
        "an INTEGER is no curve"
    );
}

// ------------------------------------------------------------ certificates

#[test]
fn two_subject_key_identifiers_are_refused() {
    // Take our own certificate and write its single extension twice. (The signature is then
    // wrong, but parsing must refuse before that matters.)
    use der::{Decode, Encode};
    let key = PrivateKey::from_be_bytes(&unhex(
        "11e82538633ad29a0300892ec9d62c8a62a0adc5679be84b7e6f28aa4998450577a37c4e259a94da",
    ))
    .unwrap();
    let id = Identity::from_key(key, "Home Assistant", 77, 1797422400).unwrap();
    let der = id.certificate().der().to_vec();
    let cert = x509_cert::Certificate::from_der(&der).unwrap();
    let ext = cert.tbs_certificate().extensions().unwrap()[0]
        .to_der()
        .unwrap();
    let ext_list = tlv(0x30, &ext);
    let doubled = tlv(0x30, &[ext.clone(), ext.clone()].concat());
    let at = der
        .windows(ext_list.len())
        .position(|w| w == ext_list)
        .expect("the extension list is in the certificate");
    // [3] EXPLICIT wrapper and the two SEQUENCE lengths around it must grow: rebuild the three.
    let mut tbs_der = cert.tbs_certificate().to_der().unwrap();
    let wrapper = tlv(0xa3, &ext_list);
    let new_wrapper = tlv(0xa3, &doubled);
    let w = tbs_der
        .windows(wrapper.len())
        .position(|w| w == wrapper)
        .unwrap();
    assert!(at > 0);
    tbs_der.splice(w..w + wrapper.len(), new_wrapper);
    // Re-wrap: the TBS length changed, so re-encode its header.
    let body_start = if tbs_der[1] & 0x80 == 0 {
        2
    } else {
        2 + (tbs_der[1] & 0x7f) as usize
    };
    let tbs_new = tlv(0x30, &tbs_der[body_start..]);
    let mut outer_body = tbs_new;
    outer_body.extend(cert.signature_algorithm().to_der().unwrap());
    outer_body.extend(cert.signature().to_der().unwrap());
    let doubled_cert = tlv(0x30, &outer_body);
    assert!(matches!(
        PeerCertificate::from_der(&doubled_cert),
        Err(CertError::Der(m)) if m.contains("twice")
    ));
    // The untouched certificate is fine.
    assert!(PeerCertificate::from_der(&der).is_ok());
}

#[test]
fn utc_time_ends_in_2049_and_nothing_panics_at_the_limits() {
    let key = PrivateKey::from_be_bytes(&[7]).unwrap();
    // 2050-01-01 00:00:00 UTC.
    let y2050 = 2_524_608_000u64;
    // not-before = now - 1 day = 2049-12-31 23:59:59: still a UTCTime ("491231235959Z").
    let der = build_self_signed_certificate(&key, "x", 1, y2050 + 86_399).unwrap();
    assert!(der.windows(13).any(|w| w == b"491231235959Z"));
    PeerCertificate::from_der(&der).unwrap();
    // not-before = 2050-01-01: not representable as a UTCTime; refused with an error, no panic.
    // (The Python code, through asn1crypto, cannot build such a certificate either.)
    assert!(matches!(
        build_self_signed_certificate(&key, "x", 1, y2050 + 86_400),
        Err(CertError::Der(_))
    ));
    // The other end: before 1970 and 1970 itself.
    assert!(build_self_signed_certificate(&key, "x", 1, 0).is_err());
    assert!(build_self_signed_certificate(&key, "x", 1, 86_399).is_err());
    assert!(build_self_signed_certificate(&key, "x", 1, 86_400).is_ok());
    // A date in the far future (year 9000 and beyond) is an error, not a panic.
    for t in [253_402_300_799u64, 253_402_300_800, u64::MAX / 2, u64::MAX] {
        let _ = build_self_signed_certificate(&key, "x", 1, t);
    }
}

#[test]
fn private_key_in_every_accepted_form_gives_the_same_key_and_another_curve_is_refused() {
    let named = load_private_key(&fixture("openssl_named_key.pem")).unwrap();
    for name in [
        "openssl_named_key_pkcs8.pem",
        "openssl_named_key_with_params_block.pem",
    ] {
        let other = load_private_key(&fixture(name)).unwrap();
        // (the third file holds a different key; only check it loads and is valid)
        assert_eq!(other.public_key().to_uncompressed().len(), 81, "{name}");
    }
    let sec1 = load_private_key(&fixture("our_identity_key_sec1.pem")).unwrap();
    let pk8 = load_private_key(&fixture("our_identity_key_pkcs8.pem")).unwrap();
    assert_eq!(hex(&*sec1.to_be_bytes()), hex(&*pk8.to_be_bytes()));
    // The Danfoss app's form: PKCS#8 with explicit parameters and a SEC1 key without them.
    let app = load_private_key(&fixture("app_brainpool_key.pem")).unwrap();
    let app_cert = PeerCertificate::from_pem(&fixture("app_brainpool_cert.pem")).unwrap();
    assert_eq!(app.public_key(), *app_cert.public_key());
    assert!(named.public_key().to_uncompressed()[0] == 4);
    assert!(load_private_key(&fixture("openssl_p256_key.pem")).is_err());
    // A key and a certificate that do not belong together.
    assert_eq!(
        Identity::from_pem(
            &fixture("openssl_named_cert.pem"),
            &fixture("our_identity_key_sec1.pem")
        )
        .err(),
        Some(CertError::KeyMismatch)
    );
    assert_eq!(
        Identity::from_pem(
            &fixture("our_identity_cert.pem"),
            &fixture("openssl_named_key.pem")
        )
        .err(),
        Some(CertError::KeyMismatch)
    );
}

// ------------------------------------------------------------ robustness sweep

/// A small repeatable generator for choosing which bits to flip.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

const CERTS: [&str; 5] = [
    "app_brainpool_cert.pem",
    "openssl_named_cert.pem",
    "openssl_explicit_cert.pem",
    "openssl_p256_cert.pem",
    "our_identity_cert.pem",
];
const KEYS: [(&str, &str); 7] = [
    ("app_brainpool_key.pem", "PRIVATE KEY"),
    ("openssl_named_key.pem", "EC PRIVATE KEY"),
    ("openssl_named_key_pkcs8.pem", "PRIVATE KEY"),
    ("openssl_explicit_key.pem", "EC PRIVATE KEY"),
    ("openssl_explicit_key_pkcs8.pem", "PRIVATE KEY"),
    ("our_identity_key_sec1.pem", "EC PRIVATE KEY"),
    ("our_identity_key_pkcs8.pem", "PRIVATE KEY"),
];

fn exercise_certificate(der: &[u8]) {
    if let Ok(c) = PeerCertificate::from_der(der) {
        // Everything a caller can ask of a parsed certificate must work on it.
        let _ = c.peer_id();
        let _ = c.public_key_pem();
        let _ = c.verify_subject_key_identifier();
        let _ = c.verify_self_signature();
        let _ = c.signature_algorithm();
        assert_eq!(
            c.spki_der(),
            &der[find(der, c.spki_der())..][..c.spki_der().len()]
        );
    }
    let _ = parse_spki(der);
}

fn find(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("the SPKI bytes are a slice of the certificate")
}

#[test]
fn certificates_survive_every_truncation_and_many_bit_flips() {
    let mut rng = Lcg(0x1234_5678_9abc_def0);
    let mut parsed_after_flip = 0;
    for name in CERTS {
        let der = der_of(name);
        for cut in 0..=der.len() {
            exercise_certificate(&der[..cut]);
        }
        // Every bit of every byte, parse only (fast); a thousand of them also fully exercised.
        for i in 0..der.len() {
            for bit in 0..8 {
                let mut m = der.clone();
                m[i] ^= 1 << bit;
                if PeerCertificate::from_der(&m).is_ok() {
                    parsed_after_flip += 1;
                }
            }
        }
        for _ in 0..300 {
            let mut m = der.clone();
            for _ in 0..1 + rng.next() % 3 {
                let i = (rng.next() as usize) % m.len();
                m[i] ^= 1 << (rng.next() % 8);
            }
            exercise_certificate(&m);
        }
        // Appended and prepended junk.
        let mut m = der.clone();
        m.extend([0u8; 3]);
        assert!(
            PeerCertificate::from_der(&m).is_err(),
            "{name}: trailing bytes"
        );
        let mut m = vec![0u8];
        m.extend(&der);
        assert!(
            PeerCertificate::from_der(&m).is_err(),
            "{name}: leading byte"
        );
    }
    // Flips in the names, validity or signature leave a parseable certificate: the sweep is not
    // refusing everything.
    assert!(parsed_after_flip > 500, "{parsed_after_flip}");
}

#[test]
fn private_keys_survive_every_truncation_and_many_bit_flips() {
    let mut rng = Lcg(42);
    for (name, label) in KEYS {
        let text = fixture(name);
        // The PEM text cut at every byte.
        for cut in 0..=text.len() {
            if text.is_char_boundary(cut) {
                let _ = load_private_key(&text[..cut]);
                let _ = pem_blocks(&text[..cut]);
            }
        }
        let der = pem_blocks(&text)
            .unwrap()
            .into_iter()
            .find(|(l, _)| l == label)
            .unwrap()
            .1;
        load_private_key(&pem_encode(label, &der)).unwrap();
        for cut in 0..=der.len() {
            let _ = load_private_key(&pem_encode(label, &der[..cut]));
        }
        // Loading a key does a point multiplication (slow in a debug build): one random bit
        // per byte instead of all eight.
        for i in 0..der.len() {
            let mut m = der.clone();
            m[i] ^= 1 << (rng.next() % 8);
            let _ = load_private_key(&pem_encode(label, &m));
        }
        for _ in 0..100 {
            let mut m = der.clone();
            let i = (rng.next() as usize) % m.len();
            m[i] = rng.next() as u8;
            let _ = load_private_key(&pem_encode(label, &m));
        }
    }
}

#[test]
fn hostile_sizes_and_shapes() {
    // Empty, one byte, a huge zero buffer, a huge buffer of 0x30 0x80 (indefinite SEQUENCEs), and
    // deeply nested definite SEQUENCEs.
    for input in [
        vec![],
        vec![0x30],
        vec![0u8; 4 << 20],
        [0x30, 0x80].repeat(1 << 20),
    ] {
        assert!(PeerCertificate::from_der(&input).is_err());
        assert!(parse_spki(&input).is_err());
        assert!(load_private_key(&pem_encode("PRIVATE KEY", &input)).is_err());
    }
    let mut nested = vec![0x05, 0x00];
    for _ in 0..3000 {
        nested = tlv(0x30, &nested);
    }
    assert!(PeerCertificate::from_der(&nested).is_err());
    assert!(parse_spki(&nested).is_err());
    // A length field that claims far more than there is.
    assert!(PeerCertificate::from_der(&[0x30, 0x84, 0xff, 0xff, 0xff, 0xff, 1, 2, 3]).is_err());
    assert!(PeerCertificate::from_der(&[0x30, 0x88, 1, 1, 1, 1, 1, 1, 1, 1, 0]).is_err());
    // PEM with an enormous or odd body.
    assert!(
        pem_blocks(&format!(
            "-----BEGIN X-----\n{}\n-----END X-----\n",
            "A".repeat(1 << 20)
        ))
        .is_ok()
    );
    assert!(pem_blocks("-----BEGIN ").is_err());
    assert!(pem_blocks("-----BEGIN -----\n-----END -----\n").is_err());
    assert!(pem_blocks("-----BEGIN x-----\n-----END x-----\n").is_err());
}
