//! Tests against OpenSSL, the one independent TLS implementation available here. All of them
//! are `#[ignore]`d (they start `openssl` programs and open local ports); run them with
//! `cargo test --all-features -- --ignored tls::tests::openssl`.
//!
//! **What OpenSSL cannot do.** The device's server certificates use brainpoolP320r1, which has no
//! TLS group number in any RFC (the vendor reuses 29). Stock OpenSSL 3.5 will not run TLS 1.2
//! with such a certificate, in either direction:
//!
//! * `openssl s_server` with a brainpoolP320r1 certificate answers every hello with the alert
//!   `handshake_failure` and logs `no shared cipher`;
//! * `openssl s_client` against a server presenting one fails with
//!   `tls12_check_peer_sigalg:wrong curve` (and sends `illegal_parameter`).
//!
//! (A brainpoolP256r1 certificate is refused too unless the peer lists that group; a P-256
//! certificate works.) So our client cannot complete a handshake with OpenSSL, and what is checked
//! instead is:
//!
//! 1. `s_server` with a P-256 certificate: a real stack accepts both of our ClientHellos and we
//!    can read its ServerHello (extensions and all); the client then stops, correctly, at the
//!    certificate, because it only accepts brainpoolP320r1 keys, and OpenSSL receives our
//!    `bad_certificate` alert.
//! 2. `s_client` against our test server, which for this purpose presents a P-256 certificate
//!    (`ForeignCertificate`): this checks the server half and the shared primitives (PRF, key
//!    block, AES-GCM records, Finished, extended master secret, client certificate with a
//!    brainpoolP320r1 key and its CertificateVerify) against OpenSSL's independent code, for both
//!    suites, with and without the extended master secret and with and without a client
//!    certificate.
//!
//! Together with client-against-test-server this is a chain, not a direct test: **our client has
//! never completed a handshake with code we did not write.**

use super::util::{Setup, server_identity};
use crate::tls::{
    Profile, TlsError, TlsStream,
    testing::{ForeignCertificate, ServerConfig, ServerKx, TestServer},
};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::time::timeout;

fn fixture(name: &str) -> String {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("tests/fixtures");
    p.push(name);
    p.to_string_lossy().into_owned()
}

const CIPHERS: &str = "ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-ECDSA-AES128-GCM-SHA256";

/// A free local port (found by binding and letting go; a race is possible but unlikely).
async fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    l.local_addr().unwrap().port()
}

/// Start `openssl s_server` with the given certificate and wait until it listens.
async fn start_s_server(port: u16, cert: &str, key: &str, extra: &[&str]) -> tokio::process::Child {
    // `-quiet` also makes s_server ignore the end of its (empty) standard input; without it
    // s_server exits as soon as it reads end-of-file from stdin. (With a pipe as stdin it
    // hangs on Windows.) It prints nothing when ready, so poll the port.
    let child = Command::new("openssl")
        .args([
            "s_server",
            "-tls1_2",
            "-accept",
            &format!("127.0.0.1:{port}"),
        ])
        .args(["-cert", &fixture(cert), "-key", &fixture(key)])
        .args([
            "-cipher",
            CIPHERS,
            "-curves",
            "P-256",
            "-no_ticket",
            "-quiet",
        ])
        .args(extra)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("openssl must be on the PATH for these tests");
    timeout(Duration::from_secs(20), async {
        loop {
            if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("s_server did not start");
    child
}

#[tokio::test]
#[ignore = "starts openssl s_server"]
async fn openssl_s_server_cannot_serve_a_brainpool_p320_certificate() {
    // Documented, not a failure of our code. Commands:
    //   openssl s_server -tls1_2 -accept 127.0.0.1:PORT -cert tests/fixtures/tls/server_cert.pem \
    //       -key tests/fixtures/tls/server_key.pem -cipher ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-ECDSA-AES128-GCM-SHA256 \
    //       -curves P-256 -no_ticket
    //   openssl s_client -tls1_2 -connect 127.0.0.1:PORT      (any client, even OpenSSL's own)
    // s_server logs: "error:0A0000C1:SSL routines:tls_post_process_client_hello:no shared cipher"
    // and the client sees "alert handshake failure". A P-256 or brainpoolP256r1 certificate
    // works (the latter only if the client lists brainpoolP256r1 in supported_groups).
    let port = free_port().await;
    let mut server = start_s_server(port, "tls/server_cert.pem", "tls/server_key.pem", &[]).await;
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let config = Setup::new(Profile::Control).client_config();
    let result = timeout(Duration::from_secs(20), TlsStream::connect(tcp, config))
        .await
        .unwrap();
    match result {
        Err(TlsError::AlertReceived { description, .. }) => {
            assert_eq!(description.name(), "handshake_failure")
        }
        other => panic!(
            "expected OpenSSL's handshake_failure alert, got {:?}",
            other.err()
        ),
    }
    server.kill().await.ok();
}

async fn client_against_s_server_with_p256_certificate(profile: Profile) {
    let port = free_port().await;
    let mut server = start_s_server(
        port,
        "tls/p256_server_cert.pem",
        "tls/p256_server_key.pem",
        &[],
    )
    .await;
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let config = Setup::new(profile).client_config();
    let result = timeout(Duration::from_secs(20), TlsStream::connect(tcp, config))
        .await
        .unwrap();
    // OpenSSL accepted the hello and answered with a ServerHello we could read, then a P-256
    // certificate that this client (brainpoolP320r1 only) refuses.
    match result {
        Err(TlsError::Protocol { message, .. }) => {
            assert!(
                message.contains("the server's certificate cannot be used"),
                "unexpected protocol error: {message}"
            );
            println!("{profile:?}: OpenSSL accepted the hello; then we stopped with: {message}");
        }
        other => panic!("expected a certificate refusal, got {:?}", other.err()),
    }
    server.kill().await.ok();
}

#[tokio::test]
#[ignore = "starts openssl s_server"]
async fn openssl_accepts_the_control_hello_and_we_read_its_server_hello() {
    client_against_s_server_with_p256_certificate(Profile::Control).await;
}

#[tokio::test]
#[ignore = "starts openssl s_server"]
async fn openssl_accepts_the_app_hello_and_we_read_its_server_hello() {
    client_against_s_server_with_p256_certificate(Profile::App).await;
}

/// The P-256 certificate of the fixtures, as a test server certificate.
fn p256_certificate() -> ForeignCertificate {
    use p256::ecdsa::{SigningKey, signature::hazmat::PrehashSigner};
    let cert_pem = std::fs::read_to_string(fixture("tls/p256_server_cert.pem")).unwrap();
    let key_pem = std::fs::read_to_string(fixture("tls/p256_server_key.pem")).unwrap();
    let der = crate::cert::pem_blocks(&cert_pem).unwrap().remove(0).1;
    let secret = p256::SecretKey::from_sec1_pem(&key_pem).unwrap();
    let key = SigningKey::from(secret);
    ForeignCertificate {
        der,
        sign_digest: Box::new(move |digest| {
            let sig: p256::ecdsa::DerSignature = key.sign_prehash(digest).unwrap();
            sig.as_bytes().to_vec()
        }),
    }
}

/// `openssl s_client` against our test server, one line each way.
async fn s_client_against_test_server(suite: u16, ems: bool, client_auth: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let cipher = if suite == 0xC02C {
        "ECDHE-ECDSA-AES256-GCM-SHA384"
    } else {
        "ECDHE-ECDSA-AES128-GCM-SHA256"
    };
    let mut args: Vec<String> = vec![
        "s_client".into(),
        "-tls1_2".into(),
        "-connect".into(),
        format!("127.0.0.1:{port}"),
        "-cipher".into(),
        cipher.into(),
        "-curves".into(),
        "P-256".into(),
        "-no_ticket".into(),
        "-client_sigalgs".into(),
        "ECDSA+SHA224".into(),
        "-quiet".into(),
    ];
    if !ems {
        args.push("-no_ems".into());
    }
    if client_auth {
        args.extend([
            "-cert".into(),
            fixture("our_identity_cert.pem"),
            "-key".into(),
            fixture("our_identity_key_sec1.pem"),
        ]);
    }
    let mut child = Command::new("openssl")
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("openssl must be on the PATH for these tests");
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"hello from openssl\n").await.unwrap();

    let (tcp, _) = timeout(Duration::from_secs(20), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut cfg = ServerConfig::new(server_identity(), ServerKx::P256);
    cfg.suite = suite;
    cfg.extended_master_secret = true; // used only if the client offers it
    cfg.request_client_certificate = client_auth;
    cfg.foreign_certificate = Some(p256_certificate());
    // OpenSSL's client signs with a brainpool key under a sigalg that implies no curve only:
    // ECDSA with SHA-224 (0x0303). (The reference and the device use 0x0403.)
    cfg.certificate_request_sigalgs = vec![0x0303];
    cfg.accepted_certificate_verify = vec![0x0303];
    let server = timeout(Duration::from_secs(20), TestServer::accept(tcp, cfg))
        .await
        .unwrap();
    let mut server = match server {
        Ok(s) => s,
        Err(e) => {
            let mut err = String::new();
            child.kill().await.ok();
            let _ = child.stderr.take().unwrap().read_to_string(&mut err).await;
            panic!(
                "the test server could not finish the handshake with OpenSSL: {e}\nopenssl said: {err}"
            );
        }
    };
    assert_eq!(
        server.client_hello().extension(0x0017).is_some(),
        ems,
        "extended master secret offered by openssl"
    );
    if client_auth {
        let cert = server
            .client_certificate()
            .expect("OpenSSL sent its certificate");
        assert!(cert.der().len() > 100);
    }
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while line.last() != Some(&b'\n') {
        timeout(Duration::from_secs(20), server.read_exact(&mut byte))
            .await
            .unwrap()
            .unwrap();
        line.push(byte[0]);
    }
    assert_eq!(line, b"hello from openssl\n");
    server
        .write_all(b"hello from the test server\n")
        .await
        .unwrap();
    server.shutdown().await.unwrap();

    let mut out = String::new();
    timeout(
        Duration::from_secs(20),
        child.stdout.take().unwrap().read_to_string(&mut out),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        out.contains("hello from the test server"),
        "openssl printed: {out:?}"
    );
    drop(stdin);
    child.kill().await.ok();
}

#[tokio::test]
#[ignore = "starts openssl s_client"]
async fn openssl_client_against_our_server_both_suites_with_and_without_ems() {
    for suite in [0xC02B, 0xC02C] {
        for ems in [true, false] {
            s_client_against_test_server(suite, ems, false).await;
        }
    }
}

#[tokio::test]
#[ignore = "starts openssl s_client"]
async fn openssl_client_against_our_server_with_a_brainpool_client_certificate() {
    // OpenSSL signs the CertificateVerify with its brainpoolP320r1 key; our server checks it.
    for suite in [0xC02B, 0xC02C] {
        s_client_against_test_server(suite, true, true).await;
    }
}
