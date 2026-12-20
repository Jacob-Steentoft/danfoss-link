//! A server that misbehaves in one way at a time. Each must give the specific error, never a
//! panic and never a hang (`handshake` has a timeout).

use super::util::{Setup, client_error, handshake, other_server_identity, server_identity, timed};
use crate::tls::{
    AlertDescription, AlertLevel, PeerPolicy, Profile, SignatureHash, TlsConfig, TlsError,
    TlsStream,
    testing::{Misbehaviour, ServerConfig, ServerError, ServerKx, Stage, TestServer},
};

const STAGES: [Stage; 6] = [
    Stage::ServerHello,
    Stage::Certificate,
    Stage::ServerKeyExchange,
    Stage::ServerHelloDone,
    Stage::ChangeCipherSpec,
    Stage::Finished,
];

async fn with(profile: Profile, m: Misbehaviour) -> TlsError {
    let mut s = Setup::new(profile);
    s.misbehaviour = Some(m);
    client_error(&s).await
}

/// A protocol violation whose message contains `needle`, answered with `alert`.
fn assert_violation(e: TlsError, alert: AlertDescription, needle: &str) {
    match e {
        TlsError::Protocol { alert: a, message } => {
            assert_eq!(a, alert, "alert for: {message}");
            assert!(
                message.contains(needle),
                "{message:?} does not contain {needle:?}"
            );
        }
        other => panic!("expected a protocol violation about {needle:?}, got: {other:?}"),
    }
}

/// The error of a handshake with a server whose key exchange is `kx` and that misbehaves in `m`.
async fn with_kx(profile: Profile, kx: ServerKx, m: Misbehaviour) -> TlsError {
    let mut s = Setup::new(profile);
    s.app_kx = kx;
    s.control_kx = kx;
    s.misbehaviour = Some(m);
    client_error(&s).await
}

#[tokio::test]
async fn the_app_profile_accepts_exactly_two_key_exchanges_and_no_mixture() {
    // Both complete (a controller with firmware 4.2.1797 does the first, the reference describes
    // the second) ...
    for kx in [ServerKx::P256, ServerKx::Brainpool] {
        let mut s = Setup::new(Profile::App);
        s.app_kx = kx;
        super::util::connected(&s).await;
    }
    // ... and the control profile only the first.
    let mut s = Setup::new(Profile::Control);
    s.control_kx = ServerKx::Brainpool;
    let e = client_error(&s).await;
    assert_violation(e, AlertDescription::ILLEGAL_PARAMETER, "group 29");

    for kx in [ServerKx::P256, ServerKx::Brainpool] {
        for profile in [Profile::App, Profile::Control] {
            // Groups nobody offered a share for: 24 (secp384r1) and 25 (secp521r1), whatever the
            // size of the share is.
            for group in [24u16, 25] {
                let e = with_kx(profile, kx, Misbehaviour::WrongCurveId(group)).await;
                assert_violation(
                    e,
                    AlertDescription::ILLEGAL_PARAMETER,
                    &format!("key exchange group {group}"),
                );
            }
            // Group 0 and an unknown one.
            for group in [0u16, 0xFFFF] {
                let e = with_kx(profile, kx, Misbehaviour::WrongCurveId(group)).await;
                assert_violation(e, AlertDescription::ILLEGAL_PARAMETER, "key exchange group");
            }
        }
    }
}

#[tokio::test]
async fn group_and_share_size_must_belong_together() {
    // Group 23 is a 65-byte point. A controller's 65 bytes pass (see above); an 81-byte
    // brainpool point, or a share cut or padded by one byte, under group 23 does not, on both
    // profiles.
    for profile in [Profile::App, Profile::Control] {
        let e = with_kx(profile, ServerKx::Brainpool, Misbehaviour::WrongCurveId(23)).await;
        assert_violation(e, AlertDescription::ILLEGAL_PARAMETER, "81-byte share");
        for len in [0usize, 1, 32, 64, 66, 81] {
            let e = with_kx(profile, ServerKx::P256, Misbehaviour::ShareOfLength(len)).await;
            assert_violation(
                e,
                AlertDescription::ILLEGAL_PARAMETER,
                &format!("{len}-byte share"),
            );
        }
        // Group 29 is the 81-byte point (app profile only). A 65-byte P-256 point under 29 is
        // refused on both: on the app profile because it is not 81 bytes, on the control profile
        // because the group is wrong.
        let e = with_kx(profile, ServerKx::P256, Misbehaviour::WrongCurveId(29)).await;
        assert_violation(e, AlertDescription::ILLEGAL_PARAMETER, "65-byte share");
        // And the other way round on the app profile: 81 bytes with the right group but cut.
        if profile == Profile::App {
            for len in [64usize, 65, 80, 82] {
                let e = with_kx(
                    profile,
                    ServerKx::Brainpool,
                    Misbehaviour::ShareOfLength(len),
                )
                .await;
                assert_violation(
                    e,
                    AlertDescription::ILLEGAL_PARAMETER,
                    &format!("{len}-byte share"),
                );
            }
        }
    }
}

#[tokio::test]
async fn a_real_x25519_sized_share_under_id_29() {
    for profile in [Profile::App, Profile::Control] {
        let e = with(profile, Misbehaviour::ShortShareUnderId29).await;
        assert_violation(e, AlertDescription::ILLEGAL_PARAMETER, "32-byte share");
    }
}

#[tokio::test]
async fn off_curve_and_unusable_points_on_both_key_exchanges() {
    for profile in [Profile::App, Profile::Control] {
        for kx in [ServerKx::P256, ServerKx::Brainpool] {
            // (the control profile with brainpool is refused for its group before the point)
            if profile == Profile::Control && kx == ServerKx::Brainpool {
                continue;
            }
            let e = with_kx(profile, kx, Misbehaviour::OffCurvePoint).await;
            assert_violation(e, AlertDescription::ILLEGAL_PARAMETER, "not a valid point");
        }
        // A P-256 point that is compressed (02/03), or has a bad first byte, is refused.
        for first in [0x02u8, 0x03, 0x00, 0x05] {
            let e = with_kx(profile, ServerKx::P256, Misbehaviour::ShareFirstByte(first)).await;
            assert_violation(
                e,
                AlertDescription::ILLEGAL_PARAMETER,
                "not an uncompressed point",
            );
        }
    }
}

#[tokio::test]
async fn bad_server_key_exchange_signature() {
    for profile in [Profile::App, Profile::Control] {
        let e = with(profile, Misbehaviour::BadSkeSignature).await;
        assert!(matches!(e, TlsError::BadSignature(_)), "{e:?}");
    }
}

#[tokio::test]
async fn signature_by_another_key_than_the_certificates() {
    for profile in [Profile::App, Profile::Control] {
        let e = with(
            profile,
            Misbehaviour::SkeSignedByOtherKey(other_server_identity()),
        )
        .await;
        assert!(matches!(e, TlsError::BadSignature(_)), "{e:?}");
    }
}

#[tokio::test]
async fn unsupported_signature_hash_and_algorithm() {
    // hash id 1 is MD5, 7 and 8 do not exist for us
    for id in [0u8, 1, 7, 8] {
        let e = with(
            Profile::Control,
            Misbehaviour::UnsupportedSignatureHashId(id),
        )
        .await;
        assert_violation(
            e,
            AlertDescription::ILLEGAL_PARAMETER,
            &format!("hash id {id}"),
        );
    }
    // signature algorithm 1 is RSA, 2 is DSA
    for id in [1u8, 2, 64] {
        let e = with(Profile::App, Misbehaviour::NonEcdsaSignatureId(id)).await;
        assert_violation(e, AlertDescription::ILLEGAL_PARAMETER, "not ECDSA");
    }
}

#[tokio::test]
async fn wrong_server_finished() {
    for profile in [Profile::App, Profile::Control] {
        let e = with(profile, Misbehaviour::BadFinished).await;
        assert!(matches!(e, TlsError::BadFinished), "{e:?}");
    }
}

#[tokio::test]
async fn unsolicited_extensions() {
    // The extended master secret was not offered on the app profile: echoing it is an error.
    let e = with(Profile::App, Misbehaviour::UnsolicitedExtension(0x0017)).await;
    assert_violation(e, AlertDescription::ILLEGAL_PARAMETER, "0x0017");
    // Something nobody knows, and a session ticket extension (never offered).
    for t in [0x1234u16, 0x0023, 0x0010] {
        for profile in [Profile::App, Profile::Control] {
            let e = with(profile, Misbehaviour::UnsolicitedExtension(t)).await;
            assert_violation(e, AlertDescription::ILLEGAL_PARAMETER, "did not offer");
        }
    }
}

#[tokio::test]
async fn a_non_empty_renegotiation_info() {
    let e = with(Profile::Control, Misbehaviour::NonEmptyRenegotiationInfo).await;
    assert_violation(e, AlertDescription::ILLEGAL_PARAMETER, "renegotiation_info");
}

#[tokio::test]
async fn wrong_version_and_compression() {
    for v in [0x0302u16, 0x0304, 0x0300, 0xFEFD] {
        let e = with(Profile::Control, Misbehaviour::WrongVersion(v)).await;
        assert_violation(e, AlertDescription::PROTOCOL_VERSION, "version");
    }
    let e = with(Profile::App, Misbehaviour::Compression(1)).await;
    assert_violation(
        e,
        AlertDescription::ILLEGAL_PARAMETER,
        "compression method 1",
    );
}

#[tokio::test]
async fn ciphers_we_did_not_offer_or_do_not_support() {
    // 0xC02F (ECDHE-RSA-AES128-GCM) was not offered by the control profile...
    let mut s = Setup::new(Profile::Control);
    s.suite = 0xC02F;
    assert_violation(
        client_error(&s).await,
        AlertDescription::ILLEGAL_PARAMETER,
        "did not offer",
    );
    // ... was offered by the app profile (it is in the app's list) but is not one we can do.
    let mut s = Setup::new(Profile::App);
    s.suite = 0xC02F;
    assert_violation(
        client_error(&s).await,
        AlertDescription::ILLEGAL_PARAMETER,
        "only 0xC02B and 0xC02C",
    );
    // A TLS 1.3 suite was offered by nobody.
    let mut s = Setup::new(Profile::App);
    s.suite = 0x1301;
    assert_violation(
        client_error(&s).await,
        AlertDescription::ILLEGAL_PARAMETER,
        "did not offer",
    );
}

#[tokio::test]
async fn messages_in_the_wrong_order() {
    let e = with(Profile::Control, Misbehaviour::WrongOrder).await;
    assert_violation(
        e,
        AlertDescription::UNEXPECTED_MESSAGE,
        "expected the Certificate message",
    );
    let mut s = Setup::new(Profile::App);
    s.request_client_certificate = true;
    s.misbehaviour = Some(Misbehaviour::RequestBeforeKeyExchange);
    assert_violation(
        client_error(&s).await,
        AlertDescription::UNEXPECTED_MESSAGE,
        "expected the ServerKeyExchange message",
    );
}

#[tokio::test]
async fn a_fatal_alert_at_each_stage() {
    for profile in [Profile::App, Profile::Control] {
        for stage in STAGES {
            let e = with(profile, Misbehaviour::AlertAt(stage)).await;
            match e {
                TlsError::AlertReceived { level, description } => {
                    assert_eq!(level, AlertLevel::Fatal, "{stage:?}");
                    assert_eq!(description.name(), "handshake_failure", "{stage:?}");
                }
                other => panic!("{stage:?}: {other:?}"),
            }
        }
    }
}

#[tokio::test]
async fn truncation_at_each_stage() {
    for profile in [Profile::App, Profile::Control] {
        for stage in STAGES {
            let e = with(profile, Misbehaviour::TruncateAt(stage)).await;
            assert!(matches!(e, TlsError::Truncated), "{stage:?}: {e:?}");
        }
    }
}

#[tokio::test]
async fn a_pinned_key_that_does_not_match() {
    for profile in [Profile::App, Profile::Control] {
        let mut s = Setup::new(profile);
        s.pinned = true;
        let (a, b) = tokio::io::duplex(1 << 20);
        // The server shows another certificate than the one pinned.
        let mut server = s.server_config();
        server.identity = other_server_identity();
        let (client, server) = timed(async {
            tokio::join!(
                TlsStream::connect(a, s.client_config()),
                TestServer::accept(b, server)
            )
        })
        .await;
        match client {
            Err(TlsError::PeerNotPinned {
                presented_spki_sha256,
            }) => {
                assert_eq!(presented_spki_sha256.len(), 64);
            }
            other => panic!("expected PeerNotPinned, got {:?}", other.err()),
        }
        // The client tells the server why, with bad_certificate, and goes no further.
        match server {
            Err(ServerError::Alert { description, .. }) => {
                assert_eq!(description, AlertDescription::BAD_CERTIFICATE)
            }
            other => panic!("expected a bad_certificate alert, got {:?}", other.err()),
        }
    }
}

#[tokio::test]
async fn the_pin_is_checked_before_the_key_exchange_is_used() {
    // The server presents the wrong certificate AND has a broken ServerKeyExchange. The client
    // must report the pin, which proves the policy runs before anything of the key exchange.
    for m in [
        Misbehaviour::BadSkeSignature,
        Misbehaviour::OffCurvePoint,
        Misbehaviour::WrongCurveId(23),
        Misbehaviour::ShortShareUnderId29,
    ] {
        let mut s = Setup::new(Profile::App);
        s.pinned = true;
        s.misbehaviour = Some(m);
        let (a, b) = tokio::io::duplex(1 << 20);
        let mut server = s.server_config();
        server.identity = other_server_identity();
        let (client, _server) = timed(async {
            tokio::join!(
                TlsStream::connect(a, s.client_config()),
                TestServer::accept(b, server)
            )
        })
        .await;
        assert!(matches!(client.err(), Some(TlsError::PeerNotPinned { .. })));
    }
}

#[tokio::test]
async fn a_pin_of_the_wrong_length_or_content_never_matches() {
    for pin in [
        vec![],
        vec![0u8; 10],
        server_identity().certificate().der().to_vec(),
    ] {
        let (a, b) = tokio::io::duplex(1 << 20);
        let config = TlsConfig::new(Profile::Control, PeerPolicy::Pinned(pin))
            .with_server_name("relay.example.test");
        let server = ServerConfig::new(server_identity(), ServerKx::P256);
        let (client, _server) = timed(async {
            tokio::join!(TlsStream::connect(a, config), TestServer::accept(b, server))
        })
        .await;
        assert!(matches!(client.err(), Some(TlsError::PeerNotPinned { .. })));
    }
}

#[tokio::test]
async fn every_hash_is_checked_against_the_certificate_key() {
    // A signature made with one hash but announced as another does not verify.
    for named in [
        SignatureHash::Sha1,
        SignatureHash::Sha224,
        SignatureHash::Sha384,
        SignatureHash::Sha512,
    ] {
        let mut s = Setup::new(Profile::Control);
        s.hash = SignatureHash::Sha256;
        s.misbehaviour = Some(Misbehaviour::UnsupportedSignatureHashId(named.id()));
        // The server hashes with SHA-256 but names `named`: the client checks with `named`.
        let e = client_error(&s).await;
        assert!(matches!(e, TlsError::BadSignature(_)), "{named:?}: {e:?}");
    }
}

#[tokio::test]
async fn the_failure_alerts_the_client_sends() {
    // A bad ServerKeyExchange signature is answered with decrypt_error, a bad point with
    // illegal_parameter: check what the server received.
    for (m, want) in [
        (
            Misbehaviour::BadSkeSignature,
            AlertDescription::DECRYPT_ERROR,
        ),
        (
            Misbehaviour::OffCurvePoint,
            AlertDescription::ILLEGAL_PARAMETER,
        ),
        (Misbehaviour::BadFinished, AlertDescription::DECRYPT_ERROR),
    ] {
        let mut s = Setup::new(Profile::App);
        s.misbehaviour = Some(m);
        let (client, server) = handshake(&s).await;
        assert!(client.is_err());
        // A server that only sends a bad Finished is "done" before it hears our alert.
        let server = match server {
            Ok(mut done) => {
                let mut buf = [0u8; 1];
                done.read(&mut buf).await.map(|_| done)
            }
            Err(e) => Err(e),
        };
        match server {
            Err(ServerError::Alert { level, description }) => {
                assert_eq!(level, AlertLevel::Fatal);
                assert_eq!(description, want);
            }
            other => panic!("expected an alert, got {:?}", other.err()),
        }
    }
}
