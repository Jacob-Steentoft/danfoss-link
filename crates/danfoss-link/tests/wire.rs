//! The bytes this client puts on the wire, against bytes worked out BY HAND from the Python
//! reference (`client.py`, `protobuf.py`, `pairing.py`) and the spec. Nothing here uses the crate's
//! own encoders to make the expected values: every expected frame is written out as numbers, with
//! the arithmetic in the comments.
//!
//! The relay frames are captured from a real `Control` talking TLS to a recording server, so what
//! is compared is what actually leaves the socket, including the request counter.

use danfoss_link::cert::Identity;
use danfoss_link::curve::rand_core::UnwrapErr;
use danfoss_link::proto::{frame, pairing as pace_msg, tunnel};
use danfoss_link::relay::{Control, RelayOptions};
use danfoss_link::tls::testing::{ServerConfig, ServerKx, TestServer};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::net::TcpListener;

fn identity(name: &str) -> Arc<Identity> {
    let mut rng = UnwrapErr(getrandom::SysRng);
    Arc::new(Identity::generate(&mut rng, name, SystemTime::now()).unwrap())
}

/// Every frame the client sends, whole (`[u16 length][tag][protobuf]`), in the order received.
type Captured = Arc<Mutex<Vec<Vec<u8>>>>;

/// A relay that records what it is sent and answers as the spec says. After the whitelist it
/// pings the client (id 300) and announces an incoming call (id 7), which the client must answer.
async fn recording_relay() -> (std::net::SocketAddr, Captured) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured: Captured = Captured::default();
    let sink = captured.clone();
    let relay_identity = identity("relay");
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut cfg = ServerConfig::new(relay_identity, ServerKx::P256);
        cfg.request_client_certificate = true;
        let mut conn = TestServer::accept(tcp, cfg).await.unwrap();
        let send = |tag: u8, payload: &[u8]| frame::encode_tagged(tag, payload).unwrap();
        loop {
            let mut head = [0u8; 2];
            if conn.read_exact(&mut head).await.is_err() {
                return;
            }
            let mut body = vec![0u8; usize::from(u16::from_be_bytes(head))];
            if conn.read_exact(&mut body).await.is_err() {
                return;
            }
            let mut whole = head.to_vec();
            whole.extend(&body);
            sink.lock().unwrap().push(whole);
            // The request id is field 1 (a one-byte varint in all of these).
            let id = body.get(2).copied().unwrap_or(0);
            let reply = match body[0] {
                1 => Some(send(
                    1,
                    &[0x0D, 0xA8, 0x8C, 0x9D, 0xF0, 0x10, 0x01, 0x18, 0x00],
                )),
                20 => {
                    // whitelist reply, then a ping and an incoming call
                    let mut out = send(21, &[0x08, id]);
                    out.extend(send(4, &[0x08, 0xAC, 0x02]));
                    out.extend(send(12, &[0x08, 0x07]));
                    Some(out)
                }
                // place_call: result 1 (PEER_NOT_AVAILABLE) with a text; pairing call the same.
                10 => Some(send(11, &[0x08, id, 0x10, 0x01])),
                32 => Some(send(33, &[0x08, id, 0x10, 0x01])),
                _ => None,
            };
            if let Some(r) = reply
                && conn.write_all(&r).await.is_err()
            {
                return;
            }
        }
    });
    (addr, captured)
}

fn options(addr: std::net::SocketAddr) -> RelayOptions {
    RelayOptions {
        addrs: vec![addr],
        ..RelayOptions::default()
    }
}

async fn wait_for(captured: &Captured, count: usize) -> Vec<Vec<u8>> {
    for _ in 0..400 {
        if captured.lock().unwrap().len() >= count {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    captured.lock().unwrap().clone()
}

/// Whole frames of one tag, from the captured ones.
fn with_tag(frames: &[Vec<u8>], tag: u8) -> Vec<&Vec<u8>> {
    frames.iter().filter(|f| f[2] == tag).collect()
}

#[tokio::test]
async fn the_control_frames_on_the_wire() {
    let (addr, captured) = recording_relay().await;
    let me = identity("me");
    let control = Control::connect(&me, &["aa:bb".to_owned()], &options(addr))
        .await
        .unwrap();
    // Peer not available is the answer to both calls: only the request bytes matter here.
    assert!(control.place_call("aa:bb").await.is_err());
    assert!(control.place_pairing_call("0012345").await.is_err());
    let frames = wait_for(&captured, 6).await;

    // handshake (tag 1), client.py:203-205: fixed32 field 1 = 0xF09D8CA8 (key 0x0D, then the four
    // bytes little-endian A8 8C 9D F0), varint field 2 = 1 (10 01), varint field 3 = 0 (18 00).
    // 9 bytes of protobuf + the tag = length 10.
    let handshake = [
        0x00, 0x0A, 0x01, 0x0D, 0xA8, 0x8C, 0x9D, 0xF0, 0x10, 0x01, 0x18, 0x00,
    ];
    assert_eq!(frames[0], handshake);

    // set_peer_whitelist (tag 20 = 0x14), client.py:222-224: varint field 1 = request id 1
    // (08 01), then one bytes field 2 (key 0x12) per peer: 12 05 "aa:bb". 9 + 1 = length 10.
    let whitelist = [
        0x00, 0x0A, 0x14, 0x08, 0x01, 0x12, 0x05, 0x61, 0x61, 0x3A, 0x62, 0x62,
    ];
    assert_eq!(frames[1], whitelist);

    // place_call (tag 10 = 0x0A), client.py:268-272: request id 2 (08 02), bytes field 2 = the
    // peer (12 05 "aa:bb"), bytes field 3 (key 0x1A) = "cc_json" (1A 07 63 63 5F 6A 73 6F 6E).
    // 2 + 7 + 9 = 18 bytes + tag = length 19 = 0x13.
    let place_call = [
        0x00, 0x13, 0x0A, 0x08, 0x02, 0x12, 0x05, 0x61, 0x61, 0x3A, 0x62, 0x62, 0x1A, 0x07, 0x63,
        0x63, 0x5F, 0x6A, 0x73, 0x6F, 0x6E,
    ];
    assert_eq!(with_tag(&frames, 10), [&place_call.to_vec()]);

    // place_pairing_call (tag 32 = 0x20), pairing.py:222-224: request id 3 (08 03), bytes field 2
    // = the pair ID (12 07 "0012345"). 2 + 9 = 11 bytes + tag = length 12.
    let pairing_call = [
        0x00, 0x0C, 0x20, 0x08, 0x03, 0x12, 0x07, 0x30, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35,
    ];
    assert_eq!(with_tag(&frames, 32), [&pairing_call.to_vec()]);

    // The answer to the relay's ping 300 (client.py:152): tag 5, varint field 1 = 300 = AC 02.
    assert_eq!(
        with_tag(&frames, 5),
        [&vec![0x00, 0x04, 0x05, 0x08, 0xAC, 0x02]]
    );
    // The refusal of the incoming call 7 (client.py:154-157): tag 13 = 0x0D, id 7, field 2 = 0.
    assert_eq!(
        with_tag(&frames, 13),
        [&vec![0x00, 0x05, 0x0D, 0x08, 0x07, 0x10, 0x00]]
    );
    // Nothing else was sent (no ping of our own by default).
    assert_eq!(frames.len(), 6, "{frames:02x?}");
}

#[tokio::test]
async fn an_empty_whitelist_is_just_the_request_id() {
    // `_PairingClient._whitelist` returns []: tag 20, request id 1, no peers.
    let (addr, captured) = recording_relay().await;
    let _control = Control::connect(&identity("me"), &[], &options(addr))
        .await
        .unwrap();
    let frames = wait_for(&captured, 2).await;
    assert_eq!(frames[1], [0x00, 0x03, 0x14, 0x08, 0x01]);
}

#[tokio::test]
async fn our_own_ping_when_asked_for() {
    // spec 2.4: tag 4, varint field 1 = the request id (the counter is shared with the requests:
    // whitelist 1, so the first ping is 2).
    let (addr, captured) = recording_relay().await;
    let mut opts = options(addr);
    opts.client_ping = Some(Duration::from_millis(50));
    let _control = Control::connect(&identity("me"), &[], &opts).await.unwrap();
    let frames = wait_for(&captured, 5).await;
    let pings = with_tag(&frames, 4);
    assert!(!pings.is_empty());
    assert_eq!(pings[0], &vec![0x00, 0x03, 0x04, 0x08, 0x02]);
}

#[test]
fn the_tunnel_requests_as_json() {
    // client.py:405-418: json.dumps(..., separators=(",", ":")): no spaces; keys in the order the
    // dicts are built: id, data{type, data{uri, method, headers, port, content}}. `content` only
    // when there is one. The prefix is struct.pack(">H", len(body)).
    let get = br#"{"id":7,"data":{"type":"JsonWebRequest","data":{"uri":"/api/rooms","method":"GET","headers":["Accept: application/json; charset=utf-8"],"port":8000}}}"#;
    let framed = tunnel::encode_request(7, "GET", "/api/rooms", None).unwrap();
    assert_eq!(&framed[..2], (get.len() as u16).to_be_bytes());
    assert_eq!(&framed[2..], get);

    // The setpoint (coordinator.py:307): {"id": 3, "setpoint": {"temperature": 21.5}}. Python
    // writes the float 21.5 as 21.5 and 21.0 as 21.0 (never 21.50 or 21), and so does this.
    let patch = br#"{"id":9,"data":{"type":"JsonWebRequest","data":{"uri":"/api/rooms/3","method":"PATCH","headers":["Accept: application/json; charset=utf-8"],"port":8000,"content":{"id":3,"setpoint":{"temperature":21.5}}}}}"#;
    let body = json!({"id": 3, "setpoint": {"temperature": 21.5}});
    let framed = tunnel::encode_request(9, "PATCH", "/api/rooms/3", Some(&body)).unwrap();
    assert_eq!(&framed[2..], patch);
    let whole = json!({"id": 3, "setpoint": {"temperature": 21.0}});
    assert_eq!(
        whole.to_string(),
        r#"{"id":3,"setpoint":{"temperature":21.0}}"#
    );
    // The largest id the counter reaches is 0x7FFFFFFF, and then it starts again at 1.
    assert_eq!(tunnel::next_id(0), 1);
    assert_eq!(tunnel::next_id(0x7FFF_FFFE), 0x7FFF_FFFF);
    assert_eq!(tunnel::next_id(0x7FFF_FFFF), 1);
}

#[test]
fn the_pairing_frames() {
    // client_hello (tag 1), pairing.py:237-241: fixed32 field 1 = 0xF09D8CA7 (0D A7 8C 9D F0),
    // version 1 (10 01), 0 (18 00): 9 bytes + tag = length 10.
    let hello = frame::encode_tagged(1, &pace_msg::client_hello()).unwrap();
    assert_eq!(
        hello,
        [
            0x00, 0x0A, 0x01, 0x0D, 0xA7, 0x8C, 0x9D, 0xF0, 0x10, 0x01, 0x18, 0x00
        ]
    );

    // xy and pk (tags 3 and 4): bytes field 1 (0A) holding the 81-byte point 04||X||Y (length
    // 0x51): 2 + 81 bytes + tag = length 84 = 0x54.
    let point = [0x04u8; 81];
    let xy = frame::encode_tagged(3, &pace_msg::single_bytes(&point)).unwrap();
    assert_eq!(&xy[..5], [0x00, 0x54, 0x03, 0x0A, 0x51]);
    assert_eq!(&xy[5..], point);

    // proof (tag 5): the 64 lowercase hex characters, as ASCII bytes: 2 + 64 + tag = 67 = 0x43.
    let proof = [b'a'; 64];
    let framed = frame::encode_tagged(5, &pace_msg::single_bytes(&proof)).unwrap();
    assert_eq!(&framed[..5], [0x00, 0x43, 0x05, 0x0A, 0x40]);
    assert_eq!(&framed[5..], proof);

    // contact_info (tag 6): bytes field 1 = the name: "HA" -> 0A 02 48 41; 4 + tag = length 5.
    assert_eq!(
        frame::encode_tagged(6, &pace_msg::contact_info("HA")).unwrap(),
        [0x00, 0x05, 0x06, 0x0A, 0x02, 0x48, 0x41]
    );
}
