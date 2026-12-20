//! Known answers from the vendor relay: its certificate and its CA's, as the relay sends them in the
//! clear, read by this crate's code. The files are in `tests/fixtures/captured/` (see its README).
//! Nothing here talks to a network.

use danfoss_link::cert::PeerCertificate;
use danfoss_link::curve::HashAlg;
use danfoss_link::diag;
use sha2::Digest as _;
use sha2::Sha256;
use x509_cert::Certificate;
use x509_cert::der::{Decode, Encode};

fn file(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/fixtures/captured/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn x509(name: &str) -> Certificate {
    Certificate::from_der(&file(name)).unwrap()
}

fn peer(name: &str) -> PeerCertificate {
    PeerCertificate::from_der(&file(name)).unwrap()
}

#[test]
fn the_vendor_relays_real_certificate_and_its_ca() {
    let relay = peer("relay_certificate.der");
    assert_eq!(
        hex::encode(Sha256::digest(relay.spki_der())),
        "ce6f6a7140e6a4f6ef23ca5fda3f1f0eb4c607535fb2ea4540dae69c1e8d3096"
    );
    assert_eq!(
        hex::encode(relay.subject_key_identifier().unwrap()),
        "1aa01e4f65da1c49ea84188bcf6e06269dd4af28"
    );
    assert_eq!(
        relay.subject_key_identifier().unwrap(),
        relay.computed_key_identifier()
    );
    relay.verify_subject_key_identifier().unwrap();
    assert_eq!(
        diag::curve_encoding(relay.spki_der()),
        "described with explicit parameters (all the numbers spelled out)"
    );
    let x = x509("relay_certificate.der");
    let t = x.tbs_certificate();
    assert_eq!(
        t.subject().to_string(),
        "CN=MDG Control v2,O=Trifork A/S,C=DK"
    );
    assert_eq!(
        t.issuer().to_string(),
        "CN=MDG CA,O=Trifork A/S,L=Aarhus,C=DK"
    );
    assert_eq!(hex::encode(t.serial_number().as_bytes()), "02");
    assert_eq!(t.validity().not_before.to_string(), "2015-09-07T08:59:13Z");
    assert_eq!(t.validity().not_after.to_string(), "2125-03-14T08:59:13Z");

    // The CA signed itself (an ECDSA-with-SHA-256 signature over a brainpoolP320r1 key, made by
    // the vendor's software, checked by this crate) ...
    let ca = peer("relay_ca_certificate.der");
    assert_eq!(
        hex::encode(Sha256::digest(ca.spki_der())),
        "5d65855c1ba1f2cb9301a0d274f5d3803f1bfa1be0e1ed0e8e05d60e593eeadf"
    );
    ca.verify_self_signature().unwrap();
    ca.verify_subject_key_identifier().unwrap();
    let xca = x509("relay_ca_certificate.der");
    assert_eq!(
        xca.tbs_certificate().subject(),
        xca.tbs_certificate().issuer()
    );
    assert_eq!(
        hex::encode(xca.tbs_certificate().serial_number().as_bytes()),
        "00a0a2b8190df2b0e2"
    );
    // ... and the relay's certificate names it as its issuer and verifies under its key (the
    // authority key identifier is the CA's key identifier).
    let tbs = x.tbs_certificate().to_der().unwrap();
    let signature = x.signature().as_bytes().unwrap();
    ca.public_key()
        .verify(HashAlg::Sha256, &tbs, signature)
        .unwrap();
    let mut spoiled = tbs.clone();
    spoiled[100] ^= 1;
    assert!(
        ca.public_key()
            .verify(HashAlg::Sha256, &spoiled, signature)
            .is_err()
    );
    // Not under its own key.
    assert!(relay.verify_self_signature().is_err());
}
