//! Full handshakes between the client and the test server, in all the shapes the protocol has.

use super::util::{Setup, client_identity, connected, handshake, server_identity, timed};
use crate::tls::{
    CipherSuite, KeyExchangeGroup, PeerPolicy, Profile, SignatureHash, TlsConfig, TlsError,
    TlsStream,
    testing::{Framing, ServerConfig, ServerKx, TestServer},
};

const HASHES: [SignatureHash; 5] = [
    SignatureHash::Sha1,
    SignatureHash::Sha224,
    SignatureHash::Sha256,
    SignatureHash::Sha384,
    SignatureHash::Sha512,
];

/// The three shapes a connection can have: the app profile with a controller's P-256 key
/// exchange (the default), the app profile with brainpoolP320r1 under group 29 (the reference's
/// description, never seen), and the control profile.
fn variants() -> [Setup; 3] {
    [
        Setup::new(Profile::App),
        Setup::new(Profile::App).brainpool(),
        Setup::new(Profile::Control),
    ]
}

const FRAMINGS: [Framing; 5] = [
    Framing::OneMessagePerRecord,
    Framing::Coalesced,
    Framing::Split(1),
    Framing::Split(7),
    Framing::Split(100),
];

/// Handshake, then one message each way.
async fn exchange(setup: &Setup) {
    let (mut client, mut server) = connected(setup).await;
    let n = client.negotiated();
    assert_eq!(n.cipher_suite.id(), setup.suite);
    assert_eq!(n.signature_hash, setup.hash);
    assert_eq!(
        n.group,
        match (setup.profile, setup.app_kx) {
            (Profile::App, ServerKx::Brainpool) => KeyExchangeGroup::BrainpoolP320r1,
            _ => KeyExchangeGroup::Secp256r1,
        }
    );
    // The extended master secret is on exactly when the client offered it (control) and the
    // server agreed.
    assert_eq!(
        n.extended_master_secret,
        setup.ems && setup.profile == Profile::Control
    );
    assert_eq!(
        client.peer_certificate().der(),
        server_identity().certificate().der()
    );

    timed(async {
        client.write_all(b"ping").await.unwrap();
        client.flush().await.unwrap();
        let mut buf = [0u8; 4];
        server.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        server.write_all(b"pong!").await.unwrap();
        let mut buf = [0u8; 5];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pong!");
        client.shutdown().await.unwrap();
        assert_eq!(server.read(&mut buf).await.unwrap(), 0);
        server.shutdown().await.unwrap();
        assert_eq!(client.read(&mut buf).await.unwrap(), 0);
    })
    .await;

    if setup.request_client_certificate {
        let seen = server
            .client_certificate()
            .expect("the client sent a certificate");
        assert_eq!(seen.der(), client_identity().certificate().der());
    }
}

#[tokio::test]
async fn both_profiles_both_suites_every_option() {
    let mut count = 0;
    for base in variants() {
        for suite in [0xC02B, 0xC02C] {
            for ems in [true, false] {
                for request in [false, true] {
                    for hash in HASHES {
                        let mut s = base.clone();
                        s.suite = suite;
                        s.ems = ems;
                        s.request_client_certificate = request;
                        s.hash = hash;
                        // Rotate through the framings and alternate the policy so that every
                        // value is met with every other kind of option at least once.
                        s.framing = FRAMINGS[count % FRAMINGS.len()];
                        s.pinned = count % 2 == 0;
                        exchange(&s).await;
                        count += 1;
                    }
                }
            }
        }
    }
    assert_eq!(count, 120);
}

#[tokio::test]
async fn every_framing_with_every_profile() {
    for base in variants() {
        for framing in FRAMINGS {
            let mut s = base.clone();
            s.framing = framing;
            s.request_client_certificate = true;
            exchange(&s).await;
        }
    }
}

#[tokio::test]
async fn the_server_sees_the_hello_the_profile_promises() {
    let (_client, server) = connected(&Setup::new(Profile::Control)).await;
    let hello = server.client_hello();
    assert_eq!(hello.cipher_suites, [0xC02C, 0xC02B]);
    assert!(
        hello.extension(0x0017).is_some(),
        "extended master secret offered"
    );
    // SNI: list length, name type 0, name length, name
    let mut expected = Vec::new();
    expected.extend_from_slice(&(3u16 + 18).to_be_bytes());
    expected.push(0);
    expected.extend_from_slice(&18u16.to_be_bytes());
    expected.extend_from_slice(b"relay.example.test");
    assert_eq!(hello.extension(0x0000).unwrap(), expected.as_slice());
    assert_eq!(hello.extension(0x000A).unwrap(), [0, 2, 0, 0x17]);

    let (_client, server) = connected(&Setup::new(Profile::App)).await;
    let hello = server.client_hello();
    assert_eq!(hello.cipher_suites.len(), 65);
    assert_eq!(hello.cipher_suites.last(), Some(&0x00FF));
    assert!(hello.extension(0x0017).is_none());
    assert_eq!(hello.extension(0x000B).unwrap(), [4, 3, 0, 1, 2]);
}

#[tokio::test]
async fn the_ephemeral_keys_differ_between_connections() {
    // Two connections with different client seeds negotiate different keys: the server sees
    // different client randoms.
    let mut a = Setup::new(Profile::Control);
    let mut b = Setup::new(Profile::Control);
    a.client_seed = 1;
    b.client_seed = 2;
    let (_c1, s1) = connected(&a).await;
    let (_c2, s2) = connected(&b).await;
    assert_ne!(s1.client_hello().random, s2.client_hello().random);
}

#[tokio::test]
async fn a_client_without_identity_gets_through_when_no_certificate_is_requested() {
    let mut s = Setup::new(Profile::Control);
    s.client_has_identity = false;
    exchange(&s).await;
}

#[tokio::test]
async fn a_client_without_identity_sends_an_empty_certificate_and_a_lenient_server_accepts() {
    let mut s = Setup::new(Profile::Control);
    s.client_has_identity = false;
    s.request_client_certificate = true;
    let (a, b) = tokio::io::duplex(1 << 20);
    let mut server_cfg = s.server_config();
    server_cfg.require_client_certificate = false;
    let (client, server) = timed(async {
        tokio::join!(
            TlsStream::connect(a, s.client_config()),
            TestServer::accept(b, server_cfg)
        )
    })
    .await;
    client.unwrap();
    assert!(server.unwrap().client_certificate().is_none());
}

#[tokio::test]
async fn a_server_that_requires_a_certificate_refuses_a_client_without_one() {
    let mut s = Setup::new(Profile::App);
    s.client_has_identity = false;
    s.request_client_certificate = true;
    let (client, server) = handshake(&s).await;
    match client {
        Err(TlsError::AlertReceived { description, .. }) => {
            assert_eq!(description.name(), "handshake_failure")
        }
        Err(other) => panic!("unexpected error {other}"),
        Ok(_) => panic!("the handshake should have failed"),
    }
    assert!(server.is_err());
}

#[tokio::test]
async fn pinned_policy_accepts_exactly_the_pinned_key() {
    for mut s in variants() {
        s.pinned = true;
        exchange(&s).await;
    }
}

#[tokio::test]
async fn invalid_server_names_are_refused_before_anything_is_sent() {
    for name in [String::new(), "a".repeat(256)] {
        let (a, mut b) = tokio::io::duplex(1 << 16);
        let config =
            TlsConfig::new(Profile::Control, PeerPolicy::AcceptAndReport).with_server_name(name);
        let result = TlsStream::connect(a, config).await;
        assert!(matches!(result, Err(TlsError::Config(_))));
        // Nothing was written: the other end sees a clean end of stream.
        let mut buf = [0u8; 1];
        use tokio::io::AsyncReadExt;
        assert_eq!(b.read(&mut buf).await.unwrap(), 0);
    }
}

#[tokio::test]
async fn the_connect_future_can_run_on_another_task() {
    // `TlsStream::connect` must be `Send`, or it could not be used with tokio::spawn.
    let (a, b) = tokio::io::duplex(1 << 20);
    let server = tokio::spawn(async move {
        let cfg = ServerConfig::new(server_identity(), ServerKx::P256);
        TestServer::accept(b, cfg).await.map(|_| ())
    });
    let client = tokio::spawn(async move {
        let config = TlsConfig::new(Profile::Control, PeerPolicy::AcceptAndReport)
            .with_server_name("relay.example.test");
        TlsStream::connect(a, config).await.map(|c| c.negotiated())
    });
    let n = timed(client).await.unwrap().unwrap();
    assert_eq!(n.cipher_suite, CipherSuite::EcdheEcdsaAes128GcmSha256);
    timed(server).await.unwrap().unwrap();
}
