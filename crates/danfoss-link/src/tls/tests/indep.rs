//! The client against `tests/fixtures/tls/indep_server.py`: a TLS 1.2 server written
//! in a different language, from the RFCs, sharing no code with this crate (not even
//! AES or the curves). It serves a brainpoolP320r1 certificate with explicit parameters (as the
//! device does), which stock OpenSSL cannot. This is the only handshake of the client with
//! a peer that its author did not write. All tests are `#[ignore]`d: they start `python`
//! (3.9+, standard library only; set `PYTHON` to choose the program).
//!
//! The Python server checks, byte by byte, everything the client sends (record versions and
//! packing, ClientKeyExchange framing, the CertificateVerify algorithm, length and the signed
//! hash, the Finished values, the explicit nonces) and fails the handshake if one is wrong. The
//! Rust side checks the data path and what the server reports.
//!
//! Run: `cargo test --all-features -- --ignored tls::tests::indep`.

use super::util::{TestRng, client_identity, timed};
use crate::cert::PeerCertificate;
use crate::tls::{PeerPolicy, Profile, TlsConfig, TlsStream};
use std::path::PathBuf;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};

fn fixture(name: &str) -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.push("tests/fixtures");
    p.push(name);
    p
}

struct Server {
    child: Child,
    lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    port: u16,
}

async fn start(args: &[&str]) -> Server {
    let python = std::env::var("PYTHON").unwrap_or_else(|_| "python".into());
    let mut child = Command::new(python)
        .arg("-I")
        .arg(fixture("tls/indep_server.py"))
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("python must be on the PATH for these tests");
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let first = lines.next_line().await.unwrap().expect("no PORT line");
    let port = first
        .strip_prefix("PORT ")
        .unwrap_or_else(|| panic!("unexpected first line {first:?}"))
        .parse()
        .unwrap();
    Server { child, lines, port }
}

fn server_certificate() -> PeerCertificate {
    PeerCertificate::from_pem(
        &std::fs::read_to_string(fixture("openssl_explicit_cert.pem")).unwrap(),
    )
    .unwrap()
}

struct Case {
    profile: Profile,
    suite: &'static str,
    ems: bool,
    client_cert: bool,
    hash: &'static str,
    split: bool,
    extra_certs: u32,
    pinned: bool,
    payload: usize,
}

impl Case {
    fn new(profile: Profile) -> Self {
        Self {
            profile,
            suite: "c02b",
            ems: false,
            client_cert: true,
            hash: "sha256",
            split: false,
            extra_certs: 0,
            pinned: true,
            payload: 20_000,
        }
    }
}

/// Run one handshake and data exchange; returns the server's report lines.
async fn run(case: Case) -> Vec<String> {
    let profile = match case.profile {
        Profile::App => "app",
        Profile::Control => "control",
    };
    let extra = case.extra_certs.to_string();
    let mut args = vec![
        "--profile",
        profile,
        "--suite",
        case.suite,
        "--hash",
        case.hash,
        "--extra-certs",
        &extra,
    ];
    if case.ems {
        args.push("--ems");
    }
    if case.client_cert {
        args.push("--client-cert");
    }
    if case.split {
        args.push("--split");
    }
    let mut server = start(&args).await;
    let policy = if case.pinned {
        PeerPolicy::Pinned(server_certificate().spki_der().to_vec())
    } else {
        PeerPolicy::AcceptAndReport
    };
    let mut config = TlsConfig::new(case.profile, policy).with_rng(TestRng::new(77));
    if case.profile == Profile::Control {
        config = config.with_server_name("relay.example.test");
    }
    if case.client_cert {
        config = config.with_identity(client_identity());
    }
    let tcp = TcpStream::connect(("127.0.0.1", server.port))
        .await
        .unwrap();
    timed(async {
        let mut tls = TlsStream::connect(tcp, config)
            .await
            .unwrap_or_else(|e| panic!("handshake with the independent server failed: {e}"));
        assert_eq!(tls.peer_certificate().der(), server_certificate().der());
        assert_eq!(
            tls.negotiated().extended_master_secret,
            case.ems && case.profile == Profile::Control
        );
        let data: Vec<u8> = (0..case.payload).map(|i| (i * 7 + i / 251) as u8).collect();
        tls.write_all(&data).await.unwrap();
        let mut echoed = vec![0u8; data.len()];
        tls.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, data);
        tls.shutdown().await.unwrap();
        let mut rest = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            let n = tls.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            rest.extend_from_slice(&buf[..n]);
        }
        assert!(rest.is_empty());
    })
    .await;
    let mut report = Vec::new();
    while let Some(line) = timed(server.lines.next_line()).await.unwrap() {
        report.push(line);
    }
    let status = server.child.wait().await.unwrap();
    assert!(
        status.success() && report.iter().any(|l| l == "OK"),
        "the independent server reported: {report:#?}"
    );
    report
}

fn flight(report: &[String]) -> String {
    report
        .iter()
        .find_map(|l| l.strip_prefix("FLIGHT_RECORDS "))
        .expect("a FLIGHT_RECORDS line")
        .to_string()
}

#[tokio::test]
#[ignore = "starts python"]
async fn independent_server_app_profile() {
    for (suite, client_cert) in [("c02b", true), ("c02c", true), ("c02b", false)] {
        let mut case = Case::new(Profile::App);
        case.suite = suite;
        case.client_cert = client_cert;
        let report = run(case).await;
        // One handshake record (Certificate, ClientKeyExchange, CertificateVerify, or just the
        // ClientKeyExchange), the ChangeCipherSpec, the encrypted Finished (8 + 16 + 16 bytes),
        // all with record version 0x0303, as in the reference.
        let f = flight(&report);
        let parts: Vec<&str> = f.split(' ').collect();
        assert_eq!(parts.len(), 3, "{f}");
        assert!(parts[0].starts_with("22/0303/"), "{f}");
        assert_eq!(parts[1], "20/0303/1", "{f}");
        assert_eq!(parts[2], "22/0303/40", "{f}");
        assert_eq!(
            client_cert,
            report.iter().any(|l| l == "CERTIFICATE_VERIFY_OK")
        );
    }
}

#[tokio::test]
#[ignore = "starts python"]
async fn independent_server_control_profile() {
    for (suite, ems) in [
        ("c02b", true),
        ("c02c", true),
        ("c02b", false),
        ("c02c", false),
    ] {
        let mut case = Case::new(Profile::Control);
        case.suite = suite;
        case.ems = ems;
        let report = run(case).await;
        assert_eq!(flight(&report).split(' ').count(), 3);
    }
}

#[tokio::test]
#[ignore = "starts python"]
async fn independent_server_every_signature_hash_and_odd_framings() {
    // ServerKeyExchange signed with each of the five hashes (SHA-384 and SHA-512 digests are
    // longer than the 320-bit group order and are truncated by the ECDSA rule), the server's
    // flight in separate records, and extra certificates in the Certificate message.
    for hash in ["sha1", "sha224", "sha256", "sha384", "sha512"] {
        for profile in [Profile::App, Profile::Control] {
            let mut case = Case::new(profile);
            case.hash = hash;
            case.split = hash == "sha384";
            case.extra_certs = if hash == "sha512" { 2 } else { 0 };
            case.client_cert = false;
            case.payload = 100;
            run(case).await;
        }
    }
}

#[tokio::test]
#[ignore = "starts python"]
async fn independent_server_unpinned_and_large_data() {
    let mut case = Case::new(Profile::App);
    case.pinned = false;
    case.payload = 40_000; // three records each way
    run(case).await;
}

#[tokio::test]
#[ignore = "starts python"]
async fn independent_server_rejects_the_wrong_pin() {
    let mut server = start(&["--profile", "app"]).await;
    let other = crate::tls::tests::util::other_server_identity();
    let policy = PeerPolicy::Pinned(other.certificate().spki_der().to_vec());
    let tcp = TcpStream::connect(("127.0.0.1", server.port))
        .await
        .unwrap();
    let err = timed(TlsStream::connect(
        tcp,
        TlsConfig::new(Profile::App, policy),
    ))
    .await
    .err()
    .expect("a wrong pin must fail");
    assert!(
        matches!(err, crate::tls::TlsError::PeerNotPinned { .. }),
        "{err}"
    );
    server.child.kill().await.ok();
}
