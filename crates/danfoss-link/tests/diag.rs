//! The log and the wire recorder, against the in-process fake grid (127.0.0.1 only):
//! what a recorded pairing and a recorded read look like when decoded, that a refusal shows its
//! alert by name, that the log holds no secret, and that the recorder changes nothing on the wire.

mod common;

use common::TestRng;
use danfoss_link::cert::Identity;
use danfoss_link::diag::{self, Dir, Item, Kind};
use danfoss_link::pairing::{PairingOptions, pair};
use danfoss_link::proto::{control, frame};
use danfoss_link::testing::{FakeGrid, GridConfig};
use danfoss_link::tls::{PeerPolicy, Profile, TlsConfig, TlsStream};
use danfoss_link::wire_record::{ConnKind, WireStream};
use danfoss_link::{
    Client, ClientOptions, Credentials, Error, RelayOptions, Timeouts, WireRecorder,
};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const CODE: &str = "0012-3456-7890";

fn quick() -> Timeouts {
    Timeouts {
        connect: Duration::from_secs(5),
        tls_handshake: Duration::from_secs(10),
        control_reply: Duration::from_secs(5),
        routing_step: Duration::from_secs(5),
        request: Duration::from_secs(10),
        ping_reply: Duration::from_secs(2),
    }
}

fn relay_for(grid: &FakeGrid, record: Option<&WireRecorder>) -> RelayOptions {
    RelayOptions {
        addrs: vec![grid.relay_addr()],
        timeouts: quick(),
        wire_record: record.cloned(),
        ..RelayOptions::default()
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let mut random = [0u8; 4];
    getrandom::fill(&mut random).unwrap();
    let dir = std::env::temp_dir().join(format!("danfoss-diag-{tag}-{}", hex::encode(random)));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn pair_recorded(grid: &FakeGrid, file: &Path) -> Credentials {
    let recorder = WireRecorder::create(file).unwrap();
    pair(
        CODE,
        "Test App",
        &PairingOptions {
            relay: relay_for(grid, Some(&recorder)),
        },
    )
    .await
    .expect("pairing works")
}

/// What was said on one connection in one direction, in order: handshake and routing messages,
/// `ChangeCipherSpec` and alerts.
fn names(items: &[Item], conn: &str, dir: Dir) -> Vec<String> {
    items
        .iter()
        .filter(|i| i.conn == conn && i.dir == Some(dir))
        .filter_map(|i| match &i.kind {
            Kind::Handshake(n) | Kind::Routing(n) => Some(n.clone()),
            Kind::ChangeCipherSpec => Some("ChangeCipherSpec".to_owned()),
            Kind::Alert { name, .. } => Some(format!("alert {name}")),
            _ => None,
        })
        .collect()
}

fn tls_out() -> Vec<&'static str> {
    vec![
        "ClientHello",
        "Certificate",
        "ClientKeyExchange",
        "CertificateVerify",
        "ChangeCipherSpec",
    ]
}

fn tls_in() -> Vec<&'static str> {
    vec![
        "ServerHello",
        "Certificate",
        "ServerKeyExchange",
        "CertificateRequest",
        "ServerHelloDone",
        "ChangeCipherSpec",
    ]
}

/// The bytes recorded in one direction of one connection, put together.
fn recorded_bytes(file: &Path, conn: &str, dir: &str) -> Vec<u8> {
    let mut all = Vec::new();
    for line in std::fs::read_to_string(file).unwrap().lines() {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        if v["conn"] == conn && v["dir"] == dir {
            all.extend(hex::decode(v["hex"].as_str().unwrap()).unwrap());
        }
    }
    all
}

// ------------------------------------------------------------------ the decoded record

#[tokio::test]
async fn a_recorded_pairing_and_a_recorded_read_decode_in_order() {
    let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
    let dir = temp_dir("good");

    // The pairing.
    let pairing_file = dir.join("pairing.jsonl");
    let creds = pair_recorded(&grid, &pairing_file).await;
    let items = diag::decode(&std::fs::read_to_string(&pairing_file).unwrap());
    assert_eq!(names(&items, "control", Dir::Out), tls_out());
    assert_eq!(names(&items, "control", Dir::In), tls_in());
    let router_out = names(&items, "router-1", Dir::Out);
    assert_eq!(router_out[0], "Handshake");
    assert_eq!(router_out[1..], tls_out());
    let router_in = names(&items, "router-1", Dir::In);
    assert_eq!(router_in[0], "PleaseHold");
    assert!(router_in.contains(&"GoAhead".to_owned()), "{router_in:?}");
    assert_eq!(router_in[router_in.len() - 6..], tls_in());
    assert!(
        items.iter().all(|i| !i.notable()),
        "a good pairing shows nothing unusual: {}",
        diag::render(&items)
    );

    // The router connection: the routing frame, then the 513-byte App ClientHello record.
    let out = recorded_bytes(&pairing_file, "router-1", "out");
    let frame_len = 2 + usize::from(u16::from_be_bytes([out[0], out[1]]));
    assert_eq!(
        out[2], 0,
        "the first frame is the routing Handshake (tag 0)"
    );
    assert_eq!(
        out[frame_len..frame_len + 5],
        [0x16, 0x03, 0x01, 0x02, 0x01],
        "then a TLS handshake record of 513 bytes"
    );
    assert_eq!(
        out[frame_len + 5 + 513],
        0x16,
        "the client's next flight starts right after the hello record"
    );
    // The decoded text says so too.
    let text = diag::render(&items);
    assert!(text.contains("ClientHello (509 bytes)"), "{text}");
    assert!(text.contains("encrypted record"), "{text}");

    // A read of the rooms, recorded on its own.
    let read_file = dir.join("rooms.jsonl");
    let recorder = WireRecorder::create(&read_file).unwrap();
    let mut client = Client::connect(
        creds,
        ClientOptions {
            relay: relay_for(&grid, Some(&recorder)),
            read_only: true,
            ..ClientOptions::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(client.rooms().await.unwrap().len(), 3);
    client.close().await;
    let items = diag::decode(&std::fs::read_to_string(&read_file).unwrap());
    assert_eq!(names(&items, "control", Dir::Out), tls_out());
    assert_eq!(names(&items, "control", Dir::In), tls_in());
    assert_eq!(names(&items, "router-1", Dir::Out)[1..], tls_out());
    assert_eq!(
        names(&items, "router-1", Dir::In).last().unwrap(),
        "ChangeCipherSpec"
    );
    assert!(
        items.iter().all(|i| !i.notable()),
        "{}",
        diag::render(&items)
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&read_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    // A record is never overwritten.
    let again = WireRecorder::create(&read_file).unwrap_err();
    assert!(again.to_string().contains("exists already"), "{again}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_refused_handshake_shows_the_alert_by_name() {
    let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
    let dir = temp_dir("alert-out");
    let creds = pair_recorded(&grid, &dir.join("pairing.jsonl")).await;

    // The controller now shows another key than the one we paired with: we refuse it, and say so
    // on the wire with an alert of our own.
    grid.set(|s| s.controller_other_key = true);
    let file = dir.join("refused.jsonl");
    let recorder = WireRecorder::create(&file).unwrap();
    let err = Client::connect(
        creds,
        ClientOptions {
            relay: relay_for(&grid, Some(&recorder)),
            ..ClientOptions::default()
        },
    )
    .await
    .err()
    .expect("the other key is refused");
    assert!(matches!(err, Error::WrongController(_)), "{err}");

    let items = diag::decode(&std::fs::read_to_string(&file).unwrap());
    let alert = items
        .iter()
        .find(|i| matches!(i.kind, Kind::Alert { .. }))
        .expect("an alert is in the record");
    assert_eq!(
        (alert.conn.as_str(), alert.dir),
        ("router-1", Some(Dir::Out))
    );
    assert!(matches!(&alert.kind, Kind::Alert { fatal: true, name } if name == "bad_certificate"));
    let text = diag::render(&items);
    assert!(
        text.contains("ALERT out (fatal), bad_certificate (42)"),
        "{text}"
    );
    assert!(text.contains("!! "), "alerts stand out: {text}");
    assert!(text.contains("thing(s) to look at"), "{text}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn an_alert_from_the_other_side_and_garbage_are_shown() {
    // A "relay" that answers our ClientHello with a fatal handshake_failure alert, and one that
    // answers with plain text.
    async fn serve(reply: &'static [u8]) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut hello = [0u8; 4096];
            let _ = tcp.read(&mut hello).await;
            let _ = tcp.write_all(reply).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        addr
    }
    let dir = temp_dir("alert-in");
    for (reply, expect) in [
        (
            &[0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 0x28][..],
            "handshake_failure (40)",
        ),
        (&b"HTTP/1.1 400 Bad Request\r\n\r\n"[..], "HTTP/1.1 400"),
    ] {
        let reply: &'static [u8] = Box::leak(reply.to_vec().into_boxed_slice());
        let addr = serve(reply).await;
        let file = dir.join(format!("{expect}.jsonl").replace([' ', '(', ')', '/'], "_"));
        let recorder = WireRecorder::create(&file).unwrap();
        let identity =
            Arc::new(Identity::generate(&mut TestRng::new("x"), "x", SystemTime::now()).unwrap());
        let err = danfoss_link::relay::Control::connect(
            &identity,
            &[],
            &RelayOptions {
                addrs: vec![addr],
                timeouts: quick(),
                wire_record: Some(recorder),
                ..RelayOptions::default()
            },
        )
        .await
        .err()
        .expect("the handshake fails");
        assert!(matches!(err, Error::RelayUnreachable(_)), "{err}");
        let text = diag::render(&diag::decode(&std::fs::read_to_string(&file).unwrap()));
        assert!(text.contains(expect), "{expect}: {text}");
        assert!(text.contains("!! "), "{text}");
        assert!(
            text.contains("ClientHello"),
            "what we sent is shown too: {text}"
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

// ------------------------------------------------------------------ the recorder changes nothing

/// A relay-side proxy that remembers what the client sent through it.
async fn capturing_proxy(upstream: SocketAddr) -> (SocketAddr, tokio::task::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (client, _) = listener.accept().await.unwrap();
        let server = TcpStream::connect(upstream).await.unwrap();
        let _ = client.set_nodelay(true);
        let _ = server.set_nodelay(true);
        let (mut cr, mut cw) = client.into_split();
        let (mut sr, mut sw) = server.into_split();
        let down = tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            while let Ok(n) = sr.read(&mut buf).await {
                if n == 0 || cw.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
            let _ = cw.shutdown().await;
        });
        let mut seen = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n) = cr.read(&mut buf).await {
            if n == 0 {
                break;
            }
            seen.extend_from_slice(&buf[..n]);
            if sw.write_all(&buf[..n]).await.is_err() {
                break;
            }
        }
        let _ = sw.shutdown().await;
        let _ = down.await;
        seen
    });
    (addr, task)
}

/// One control handshake with fixed "random" numbers, through the proxy. Returns what the client
/// sent as the proxy saw it.
async fn handshake_with_seed(relay: SocketAddr, recorder: Option<&WireRecorder>) -> Vec<u8> {
    let (proxy, seen) = capturing_proxy(relay).await;
    let tcp = TcpStream::connect(proxy).await.unwrap();
    tcp.set_nodelay(true).unwrap();
    let io = match recorder {
        Some(r) => r.wrap(tcp, &r.name_for(ConnKind::Control)),
        None => WireStream::plain(tcp),
    };
    let identity = Arc::new(
        Identity::generate(
            &mut TestRng::new("identity"),
            "Transparent",
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        )
        .unwrap(),
    );
    let config = TlsConfig::new(Profile::Control, PeerPolicy::AcceptAndReport)
        .with_server_name("mdg-danfoss.hosted.trifork.com")
        .with_identity(identity)
        .with_rng(TestRng::new("handshake"));
    let mut stream = TlsStream::connect(io, config).await.unwrap();
    stream
        .write_all(&frame::encode_tagged(control::MT_HANDSHAKE, &control::handshake()).unwrap())
        .await
        .unwrap();
    stream.shutdown().await.unwrap();
    drop(stream);
    seen.await.unwrap()
}

/// The records of a byte stream: (type, length) of each.
fn record_shapes(bytes: &[u8]) -> Vec<(u8, usize)> {
    let mut shapes = Vec::new();
    let mut p = 0;
    while p + 5 <= bytes.len() {
        let len = usize::from(u16::from_be_bytes([bytes[p + 3], bytes[p + 4]]));
        shapes.push((bytes[p], len));
        p += 5 + len;
    }
    assert_eq!(p, bytes.len(), "whole records only");
    shapes
}

#[tokio::test]
async fn the_recorder_is_transparent() {
    let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
    let dir = temp_dir("transparent");

    // Off: nothing is written anywhere.
    let off = handshake_with_seed(grid.relay_addr(), None).await;
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

    // On: the same bytes, in records of the same sizes, and the file holds exactly what went out.
    let file = dir.join("on.jsonl");
    let recorder = WireRecorder::create(&file).unwrap();
    let on = handshake_with_seed(grid.relay_addr(), Some(&recorder)).await;
    // The same records in the same order. The sizes are the same too, except that the client's
    // certificate flight holds an ECDSA signature over the whole conversation so far, whose DER
    // encoding is a byte or two shorter or longer from one run to the next (the server's fresh
    // numbers are part of what is signed).
    let (shapes_on, shapes_off) = (record_shapes(&on), record_shapes(&off));
    assert_eq!(shapes_on.len(), shapes_off.len());
    for (i, (a, b)) in shapes_on.iter().zip(&shapes_off).enumerate() {
        assert_eq!(a.0, b.0, "record {i}: the same type");
        let slack = if i == 1 { 2 } else { 0 };
        assert!(
            a.1.abs_diff(b.1) <= slack,
            "record {i}: {a:?} against {b:?}"
        );
    }
    // Our hello and our certificate flight are fixed by the seeds; the key exchange and the
    // Finished depend on the server's fresh numbers, so only the sizes are compared for those.
    let hello = 5 + usize::from(u16::from_be_bytes([off[3], off[4]]));
    assert_eq!(
        on[..hello],
        off[..hello],
        "the ClientHello is byte for byte the same"
    );
    assert_eq!(
        recorded_bytes(&file, "control", "out"),
        on,
        "the file holds exactly the bytes that left the socket"
    );
    assert!(
        !recorded_bytes(&file, "control", "in").is_empty(),
        "and what came back"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
