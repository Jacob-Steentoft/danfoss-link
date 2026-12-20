//! The data phase: byte streams in both directions, sizes, closing, and everything the record
//! layer must refuse.

use super::util::{Setup, connected, timed};
use crate::tls::{AlertDescription, AlertLevel, Profile, TlsError, testing::ServerError};

fn pattern(len: usize, salt: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(salt))
        .collect()
}

#[tokio::test]
async fn several_megabytes_in_both_directions() {
    for (profile, suite) in [(Profile::App, 0xC02C), (Profile::Control, 0xC02B)] {
        let mut s = Setup::new(profile);
        s.suite = suite;
        let (mut client, mut server) = connected(&s).await;
        let up = pattern(5 * 1024 * 1024 + 123, 1);
        let down = pattern(4 * 1024 * 1024 + 7, 2);
        let (up_len, down_len) = (up.len(), down.len());
        let client_side = async {
            client.write_all(&up).await.unwrap();
            let mut got = vec![0u8; down_len];
            client.read_exact(&mut got).await.unwrap();
            got
        };
        let server_side = async {
            let mut got = vec![0u8; up_len];
            server.read_exact(&mut got).await.unwrap();
            server.write_all(&down).await.unwrap();
            got
        };
        let (got_down, got_up) = timed(async { tokio::join!(client_side, server_side) }).await;
        assert!(got_up == up, "client to server data differs");
        assert!(got_down == down, "server to client data differs");
    }
}

#[tokio::test]
async fn one_byte_writes_and_reads() {
    let (mut client, mut server) = connected(&Setup::new(Profile::Control)).await;
    let data = pattern(3000, 9);
    timed(async {
        for b in &data {
            client.write_all(std::slice::from_ref(b)).await.unwrap();
        }
        let mut got = Vec::new();
        let mut one = [0u8; 1];
        while got.len() < data.len() {
            server.read_exact(&mut one).await.unwrap();
            got.push(one[0]);
        }
        assert_eq!(got, data);
        // And the other way, with the client reading one byte at a time.
        server.write_all(&data).await.unwrap();
        let mut back = Vec::new();
        while back.len() < data.len() {
            let n = client.read(&mut one).await.unwrap();
            assert_eq!(n, 1);
            back.push(one[0]);
        }
        assert_eq!(back, data);
    })
    .await;
}

#[tokio::test]
async fn an_empty_write_sends_nothing_and_an_empty_read_buffer_reads_nothing() {
    let (mut client, mut server) = connected(&Setup::new(Profile::App)).await;
    timed(async {
        client.write_all(&[]).await.unwrap();
        client.write_all(b"x").await.unwrap();
        let mut b = [0u8; 1];
        server.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"x");
        assert_eq!(client.read(&mut []).await.unwrap(), 0);
    })
    .await;
}

#[tokio::test]
async fn close_notify_is_a_clean_end_and_stays_one() {
    let (mut client, mut server) = connected(&Setup::new(Profile::Control)).await;
    timed(async {
        server.write_all(b"last words").await.unwrap();
        server.shutdown().await.unwrap();
        let mut buf = [0u8; 64];
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"last words");
        assert_eq!(client.read(&mut buf).await.unwrap(), 0);
        assert_eq!(client.read(&mut buf).await.unwrap(), 0);
        // read_exact on a cleanly closed stream: the data the caller wanted is missing
        assert!(matches!(
            client.read_exact(&mut buf).await,
            Err(TlsError::Truncated)
        ));
        // our own shutdown still works, twice
        client.shutdown().await.unwrap();
        client.shutdown().await.unwrap();
        assert!(matches!(
            client.write_all(b"x").await,
            Err(TlsError::Closed)
        ));
    })
    .await;
}

#[tokio::test]
async fn our_shutdown_sends_close_notify() {
    let (mut client, mut server) = connected(&Setup::new(Profile::App)).await;
    timed(async {
        client.write_all(b"bye").await.unwrap();
        client.shutdown().await.unwrap();
        let mut buf = [0u8; 8];
        let n = server.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"bye");
        assert_eq!(server.read(&mut buf).await.unwrap(), 0);
    })
    .await;
}

/// Run `act` on the server, then read on the client and return what the client says.
async fn client_read_error<F, Fut>(profile: Profile, act: F) -> TlsError
where
    F: FnOnce(crate::tls::testing::TestServer<tokio::io::DuplexStream>) -> Fut,
    Fut: std::future::Future<Output = crate::tls::testing::TestServer<tokio::io::DuplexStream>>,
{
    let (mut client, server) = connected(&Setup::new(profile)).await;
    timed(async {
        let server = act(server).await;
        let mut buf = [0u8; 16];
        let err = client.read(&mut buf).await.expect_err("the read must fail");
        // A failed connection stays failed: no retry, no second chance.
        assert!(matches!(client.read(&mut buf).await, Err(TlsError::Closed)));
        assert!(matches!(
            client.write_all(b"x").await,
            Err(TlsError::Closed)
        ));
        drop(server);
        err
    })
    .await
}

fn protocol_message(e: &TlsError) -> (&AlertDescription, &str) {
    match e {
        TlsError::Protocol { alert, message } => (alert, message),
        other => panic!("expected a protocol violation, got: {other}"),
    }
}

#[tokio::test]
async fn truncation_is_an_error_not_a_clean_end() {
    let e = client_read_error(Profile::Control, |mut s| async move {
        s.drop_connection().await;
        s
    })
    .await;
    assert!(matches!(e, TlsError::Truncated), "{e}");
}

#[tokio::test]
async fn a_fatal_alert_is_reported_by_name() {
    let e = client_read_error(Profile::App, |mut s| async move {
        s.send_alert(AlertLevel::Fatal, AlertDescription::HANDSHAKE_FAILURE)
            .await
            .unwrap();
        s
    })
    .await;
    match e {
        TlsError::AlertReceived { level, description } => {
            assert_eq!(level, AlertLevel::Fatal);
            assert_eq!(description.name(), "handshake_failure");
            assert!(
                e_text(&TlsError::AlertReceived { level, description })
                    .contains("handshake_failure")
            );
        }
        other => panic!("{other}"),
    }
}

fn e_text(e: &TlsError) -> String {
    e.to_string()
}

#[tokio::test]
async fn a_warning_other_than_close_notify_is_an_error_that_names_it() {
    let e = client_read_error(Profile::Control, |mut s| async move {
        s.send_alert(AlertLevel::Warning, AlertDescription::NO_RENEGOTIATION)
            .await
            .unwrap();
        s
    })
    .await;
    match e {
        TlsError::AlertReceived { level, description } => {
            assert_eq!(level, AlertLevel::Warning);
            assert_eq!(description, AlertDescription::NO_RENEGOTIATION);
        }
        other => panic!("{other}"),
    }
}

#[tokio::test]
async fn a_flipped_ciphertext_bit_fails_the_tag_and_is_answered_with_bad_record_mac() {
    let (mut client, mut server) = connected(&Setup::new(Profile::Control)).await;
    timed(async {
        server.send_corrupted(b"tampered").await.unwrap();
        let mut buf = [0u8; 16];
        assert!(matches!(
            client.read(&mut buf).await,
            Err(TlsError::DecryptFailed)
        ));
        // The server receives our alert.
        match server.read(&mut buf).await {
            Err(ServerError::Alert { level, description }) => {
                assert_eq!(level, AlertLevel::Fatal);
                assert_eq!(description, AlertDescription::BAD_RECORD_MAC);
            }
            other => panic!("expected bad_record_mac, got {other:?}"),
        }
        assert!(matches!(client.read(&mut buf).await, Err(TlsError::Closed)));
    })
    .await;
}

#[tokio::test]
async fn a_replayed_record_is_refused() {
    let (mut client, mut server) = connected(&Setup::new(Profile::App)).await;
    timed(async {
        server.send_replayed(b"once only").await.unwrap();
        let mut buf = [0u8; 32];
        let n = client.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"once only");
        assert!(matches!(
            client.read(&mut buf).await,
            Err(TlsError::DecryptFailed)
        ));
    })
    .await;
}

#[tokio::test]
async fn an_oversized_record_is_record_overflow() {
    let e = client_read_error(Profile::Control, |mut s| async move {
        s.send_oversized(16385).await.unwrap();
        s
    })
    .await;
    let (alert, message) = protocol_message(&e);
    assert_eq!(*alert, AlertDescription::RECORD_OVERFLOW);
    assert!(message.contains("16385"), "{message}");
}

#[tokio::test]
async fn the_largest_allowed_record_is_fine() {
    let (mut client, mut server) = connected(&Setup::new(Profile::Control)).await;
    timed(async {
        server.write_all(&vec![7u8; 16384]).await.unwrap();
        let mut got = vec![0u8; 16384];
        client.read_exact(&mut got).await.unwrap();
        assert!(got.iter().all(|b| *b == 7));
    })
    .await;
}

#[tokio::test]
async fn a_ciphertext_longer_than_any_record_may_be_is_record_overflow() {
    let e = client_read_error(Profile::App, |mut s| async move {
        // header: application data, 0x0303, 20000 bytes (the body never needs to follow)
        s.send_raw(&[23, 3, 3, 0x4e, 0x20]).await.unwrap();
        s
    })
    .await;
    assert_eq!(*protocol_message(&e).0, AlertDescription::RECORD_OVERFLOW);
}

#[tokio::test]
async fn a_record_with_the_wrong_version_is_refused() {
    let e = client_read_error(Profile::App, |mut s| async move {
        s.send_raw(&[23, 3, 2, 0, 24]).await.unwrap();
        s
    })
    .await;
    let (alert, message) = protocol_message(&e);
    assert_eq!(*alert, AlertDescription::PROTOCOL_VERSION);
    assert!(message.contains("0x0302"), "{message}");
}

#[tokio::test]
async fn unknown_record_types_and_heartbeats_are_refused() {
    let e = client_read_error(Profile::App, |mut s| async move {
        s.send_raw(&[99, 3, 3, 0, 1, 0]).await.unwrap();
        s
    })
    .await;
    assert!(protocol_message(&e).1.contains("unknown type 99"));
    let e = client_read_error(Profile::App, |mut s| async move {
        s.send_raw(&[24, 3, 3, 0, 1, 0]).await.unwrap();
        s
    })
    .await;
    assert!(protocol_message(&e).1.contains("heartbeat"));
}

#[tokio::test]
async fn a_change_cipher_spec_after_the_handshake_is_refused() {
    let e = client_read_error(Profile::Control, |mut s| async move {
        s.send_record_of_type(20, &[1]).await.unwrap();
        s
    })
    .await;
    assert!(protocol_message(&e).1.contains("ChangeCipherSpec"));
}

#[tokio::test]
async fn an_unsolicited_session_ticket_is_refused() {
    let e = client_read_error(Profile::Control, |mut s| async move {
        // NewSessionTicket (type 4): lifetime hint 0, an empty ticket
        s.send_record_of_type(22, &[4, 0, 0, 6, 0, 0, 0, 0, 0, 0])
            .await
            .unwrap();
        s
    })
    .await;
    let (alert, message) = protocol_message(&e);
    assert_eq!(*alert, AlertDescription::UNEXPECTED_MESSAGE);
    assert!(message.contains("type 4"), "{message}");
}

#[tokio::test]
async fn a_hello_request_is_answered_with_no_renegotiation_and_ignored() {
    let (mut client, mut server) = connected(&Setup::new(Profile::Control)).await;
    timed(async {
        server.send_hello_request().await.unwrap();
        server.write_all(b"carry on").await.unwrap();
        let mut buf = [0u8; 8];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"carry on");
        match server.read(&mut buf).await {
            Err(ServerError::Alert { level, description }) => {
                assert_eq!(level, AlertLevel::Warning);
                assert_eq!(description, AlertDescription::NO_RENEGOTIATION);
            }
            other => panic!("expected the no_renegotiation warning, got {other:?}"),
        }
    })
    .await;
}

#[tokio::test]
async fn a_malformed_alert_is_refused() {
    let e = client_read_error(Profile::App, |mut s| async move {
        s.send_record_of_type(21, &[2]).await.unwrap();
        s
    })
    .await;
    assert!(
        protocol_message(&e)
            .1
            .contains("alert record must be 2 bytes")
    );
}

#[tokio::test]
async fn the_write_sequence_number_never_wraps() {
    let (mut client, mut server) = connected(&Setup::new(Profile::Control)).await;
    timed(async {
        // The last usable number is one below the maximum.
        client.conn_mut().set_write_seq(u64::MAX - 1);
        client.write_all(b"last one").await.unwrap();
        let mut buf = [0u8; 8];
        // (the server's own read counter is at 0, so it would reject this record; we only
        // care about what the client does)
        let _ = server.read(&mut buf).await;
        let e = client.write_all(b"one too many").await.unwrap_err();
        assert!(protocol_message(&e).1.contains("sequence number"), "{e}");
    })
    .await;
}

#[tokio::test]
async fn the_read_sequence_number_never_wraps() {
    let (mut client, mut server) = connected(&Setup::new(Profile::Control)).await;
    timed(async {
        client.conn_mut().set_read_seq(u64::MAX);
        server.write_all(b"x").await.unwrap();
        let mut buf = [0u8; 8];
        let e = client.read(&mut buf).await.unwrap_err();
        assert!(protocol_message(&e).1.contains("sequence number"), "{e}");
    })
    .await;
}
