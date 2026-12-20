//! Look at what a relay's TLS handshake negotiates, and nothing more.
//!
//! Connects to ONE relay address given on the command line (there is no default),
//! does only the TLS handshake of the control profile with a freshly made identity (accepting
//! whatever certificate the server shows), prints what was negotiated and what the server's
//! certificate looks like, then says goodbye (close_notify) and exits. **It sends no protocol
//! message**: no handshake, no whitelist, no call.
//!
//! ```text
//! cargo run --example relay_probe -- 127.0.0.1:14443
//! ```
//!
//! Run it against `fake_grid` first.
//!
//! If the handshake fails, the error is printed as exactly as the TLS layer can say it (an alert
//! is named), followed by the first bytes the server sent, in hex.

#[path = "common/mod.rs"]
mod common;

use danfoss_link::cert::{Identity, PeerCertificate};
use danfoss_link::curve::rand_core::UnwrapErr;
use danfoss_link::relay::CONTROL_SERVER_NAME;
use danfoss_link::tls::{PeerPolicy, Profile, TlsConfig, TlsStream};
use danfoss_link::wire_record::{ConnKind, WireStream};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use x509_cert::Certificate;
use x509_cert::der::{Decode, Tag, Tagged};
use x509_cert::spki::SubjectPublicKeyInfoOwned;

const USAGE: &str = "\
relay_probe: do the TLS handshake with one relay address and report what was negotiated

USAGE:
    relay_probe <HOST:PORT> [--server-name <NAME>] [--verbose] [--record <FILE>]

There is no default address. Nothing but the TLS handshake (and a close_notify) is sent.

    --verbose        log in more detail (DEBUG); RUST_LOG overrides
    --record <FILE>  write every byte sent and received (below TLS) to FILE, as JSON lines.
                     Refuses to replace an existing file. Read it with `show_record`.";

/// Remembers the first bytes read from the server, for the error report.
struct Recorder {
    inner: WireStream,
    seen: Arc<Mutex<Vec<u8>>>,
    /// The first bytes this tool sent (its ClientHello, mostly), for the same report.
    sent: Arc<Mutex<Vec<u8>>>,
}

impl AsyncRead for Recorder {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &r {
            let mut seen = self.seen.lock().unwrap();
            let room = 512usize.saturating_sub(seen.len());
            let new = &buf.filled()[before..];
            seen.extend_from_slice(&new[..new.len().min(room)]);
        }
        r
    }
}

impl AsyncWrite for Recorder {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &r {
            let mut sent = self.sent.lock().unwrap();
            let room = 512usize.saturating_sub(sent.len());
            sent.extend_from_slice(&buf[..(*n).min(room)]);
        }
        r
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

fn describe_certificate(cert: &PeerCertificate) {
    if let Ok(parsed) = Certificate::from_der(cert.der()) {
        let tbs = parsed.tbs_certificate();
        println!("  subject:            {}", tbs.subject());
        println!("  issuer:             {}", tbs.issuer());
        println!(
            "  not before / after: {} / {}",
            tbs.validity().not_before,
            tbs.validity().not_after
        );
    }
    match cert.subject_key_identifier() {
        Some(id) => println!(
            "  key identifier:     {}",
            danfoss_link::cert::colon_hex(id)
        ),
        None => println!("  key identifier:     (the certificate has none)"),
    }
    println!(
        "  SHA-1 of key bits:  {} (what the key identifier should be)",
        danfoss_link::cert::colon_hex(&cert.computed_key_identifier())
    );
    println!(
        "  SHA-256 of its SubjectPublicKeyInfo: {}",
        hex::encode(Sha256::digest(cert.spki_der()))
    );
    let params = SubjectPublicKeyInfoOwned::from_der(cert.spki_der())
        .ok()
        .and_then(|s| s.algorithm.parameters)
        .map(|p| p.tag());
    let how = match params {
        Some(Tag::ObjectIdentifier) => "by name (object identifier)",
        Some(Tag::Sequence) => "with explicit parameters (all the numbers listed)",
        _ => "in an unexpected way",
    };
    println!("  curve:              brainpoolP320r1, described {how}");
    println!(
        "  self-signature:     {}",
        match cert.verify_self_signature() {
            Ok(()) => "valid".to_owned(),
            Err(e) => format!("not valid ({e})"),
        }
    );
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut address = None;
    let mut server_name = CONTROL_SERVER_NAME.to_owned();
    let (mut verbose, mut record) = (false, None::<PathBuf>);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            "--server-name" => server_name = it.next().cloned().unwrap_or_default(),
            "--verbose" | "-v" => verbose = true,
            "--record" => record = it.next().map(PathBuf::from),
            other if other.starts_with('-') => {
                eprintln!("unknown option {other}\n\n{USAGE}");
                std::process::exit(2);
            }
            other if address.is_none() => address = Some(other.to_owned()),
            _ => {
                eprintln!("only one address is accepted\n\n{USAGE}");
                std::process::exit(2);
            }
        }
    }
    let Some(address) = address else {
        eprintln!("an address is required (there is no default)\n\n{USAGE}");
        std::process::exit(2);
    };

    common::init_logging(verbose);
    if record.is_none() && args.iter().any(|a| a == "--record") {
        eprintln!("--record needs a file name\n\n{USAGE}");
        std::process::exit(2);
    }
    let recorder = match common::open_recorder(&record) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };

    println!(
        "connecting to {address} (TLS handshake only, control profile, server name {server_name})"
    );
    let name = recorder.as_ref().map(|r| r.name_for(ConnKind::Control));
    let tcp =
        match tokio::time::timeout(Duration::from_secs(20), TcpStream::connect(&address)).await {
            Err(_) => {
                if let (Some(r), Some(n)) = (&recorder, &name) {
                    r.connect_failed(n, &address, "timed out");
                }
                return fail("the TCP connection timed out");
            }
            Ok(Err(e)) => {
                if let (Some(r), Some(n)) = (&recorder, &name) {
                    r.connect_failed(n, &address, &e.to_string());
                }
                return fail(&format!("cannot connect: {e}"));
            }
            Ok(Ok(s)) => s,
        };
    let tcp = match (&recorder, &name) {
        (Some(r), Some(n)) => r.wrap(tcp, n),
        _ => WireStream::plain(tcp),
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sent = Arc::new(Mutex::new(Vec::new()));
    let io = Recorder {
        inner: tcp,
        seen: seen.clone(),
        sent: sent.clone(),
    };

    let identity = Identity::generate(
        &mut UnwrapErr(getrandom::SysRng),
        "relay probe",
        SystemTime::now(),
    )
    .expect("a fresh identity can be made");
    let config = TlsConfig::new(Profile::Control, PeerPolicy::AcceptAndReport)
        .with_server_name(server_name)
        .with_identity(Arc::new(identity));
    let mut stream = match tokio::time::timeout(
        Duration::from_secs(20),
        TlsStream::connect(io, config),
    )
    .await
    {
        Err(_) => return fail("the TLS handshake timed out"),
        Ok(Err(e)) => {
            eprintln!("the TLS handshake failed: {e}");
            eprintln!("  (in detail: {e:?})");
            let ours = sent.lock().unwrap().clone();
            eprintln!(
                "  the first {} bytes we sent: {}",
                ours.len(),
                hex::encode(ours)
            );
            let bytes = seen.lock().unwrap().clone();
            if bytes.is_empty() {
                eprintln!("  the server sent nothing before that");
            } else {
                eprintln!(
                    "  the first {} bytes the server sent: {}",
                    bytes.len(),
                    hex::encode(bytes)
                );
            }
            if let Some(r) = &recorder {
                eprintln!(
                    "  the wire record is in {} (read it with: cargo run --example show_record -- {})",
                    r.path().display(),
                    r.path().display()
                );
            }
            std::process::exit(1);
        }
        Ok(Ok(s)) => s,
    };

    let n = stream.negotiated();
    println!("handshake complete");
    println!("  cipher suite:       {:?}", n.cipher_suite);
    println!("  key exchange group: {:?}", n.group);
    println!("  signature hash:     {:?}", n.signature_hash);
    println!(
        "  extended master secret: {}",
        if n.extended_master_secret {
            "yes"
        } else {
            "no"
        }
    );
    println!("the server's certificate:");
    describe_certificate(stream.peer_certificate());
    match stream.shutdown().await {
        Ok(()) => println!("close_notify sent; nothing else was sent"),
        Err(e) => println!("(closing failed: {e})"),
    }
}

fn fail(message: &str) {
    eprintln!("{message}");
    std::process::exit(1);
}
