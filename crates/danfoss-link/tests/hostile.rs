//! Whatever the relay, the router or the controller sends, the parsers return an error or a value:
//! no panic, no huge allocation, no deep recursion. (The TLS layer has its own hostile tests.)

use danfoss_link::proto::frame::FrameBuffer;
use danfoss_link::proto::{control, pairing, pb, routing, tunnel};

/// A small deterministic generator (xorshift64*), so a failure can be reproduced.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
    /// Random bytes, at most `max` of them.
    fn some(&mut self, max: usize) -> Vec<u8> {
        let n = self.next() as usize % max;
        self.bytes(n)
    }
}

/// Valid messages of every kind, to be damaged.
fn samples() -> Vec<Vec<u8>> {
    let router = pb::Writer::new()
        .text(1, "127.0.0.1")
        .varint(2, 4433)
        .finish();
    let routing_info = pb::Writer::new()
        .bytes(3, b"peer")
        .bytes(4, &router)
        .bytes(5, b"token")
        .finish();
    vec![
        control::handshake(),
        control::set_peer_whitelist(7, &["aa:bb", "cc:dd"]),
        control::place_call(3, "aa:bb"),
        control::ping(9),
        pb::Writer::new()
            .varint(1, 3)
            .varint(2, 0)
            .bytes(3, &routing_info)
            .text(4, "text")
            .finish(),
        pb::Writer::new().varint(1, 3).text(2, "bye").finish(),
        pairing::client_hello(),
        pairing::single_bytes(&[4; 81]),
        pb::Writer::new()
            .varint(1, 1)
            .varint(2, 0)
            .bytes(3, b"1234")
            .bytes(4, &[1, 2])
            .bytes(5, &[7; 64])
            .finish(),
        routing::handshake(b"token"),
    ]
}

fn damaged(rng: &mut Rng, from: &[u8]) -> Vec<u8> {
    let mut m = from.to_vec();
    match rng.next() % 5 {
        0 if !m.is_empty() => {
            let at = rng.next() as usize % m.len();
            m[at] ^= 1 << (rng.next() % 8);
        }
        1 if !m.is_empty() => m.truncate(rng.next() as usize % m.len()),
        2 => m.extend(rng.some(40)),
        3 if !m.is_empty() => {
            let at = rng.next() as usize % m.len();
            m[at] = 0xFF;
        }
        _ => m = rng.some(200),
    }
    m
}

#[test]
fn damaged_protobuf_is_an_error_or_a_value() {
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    let samples = samples();
    for round in 0..20_000 {
        let base = &samples[round % samples.len()];
        let m = damaged(&mut rng, base);
        let _ = pb::Message::parse(&m).map(|msg| {
            for f in 0..8 {
                let _ = (msg.int(f), msg.bytes(f), msg.text(f));
                let _ = msg.message(f);
                let _ = msg.messages(f);
                let _ = msg.all_bytes(f);
            }
        });
        for tag in [1u8, 2, 3, 4, 5, 11, 12, 13, 21, 33, 0, 77, 255] {
            let _ = control::parse(tag, &m);
            let _ = routing::parse(tag, &m);
        }
        let _ = pairing::parse_server_hello(&m);
        let _ = pairing::parse_contact_info(&m);
        let _ = pairing::first_bytes(&m);
    }
}

#[test]
fn frames_cut_from_garbage_never_grow_without_bound() {
    let mut rng = Rng(42);
    let mut buf = FrameBuffer::new();
    let mut handed_out = 0usize;
    for _ in 0..2_000 {
        let chunk = rng.some(4096);
        buf.extend(&chunk);
        while let Ok(Some(_)) | Err(_) = buf.next_tagged() {
            handed_out += 1;
            if handed_out > 1_000_000 {
                panic!("endless frames");
            }
            if buf.is_empty() {
                break;
            }
        }
        // A frame is at most 65537 bytes with its length; the rest is whatever one read brought.
        assert!(buf.len() < 2 + 0xFFFF + 4096, "{}", buf.len());
    }
}

#[test]
fn tunnel_json_of_any_shape_is_an_error_or_a_value() {
    // Deeply nested: refused, not a stack overflow.
    let deep = format!("{}{}", "[".repeat(200_000), "]".repeat(200_000));
    assert!(tunnel::parse_message(deep.as_bytes()).is_err());
    let deep_obj = format!("{}1{}", r#"{"a":"#.repeat(100_000), "}".repeat(100_000));
    assert!(tunnel::parse_message(deep_obj.as_bytes()).is_err());
    // Nested just below the limit inside a valid response.
    let nested = format!(
        r#"{{"id":1,"data":{{"type":"JsonWebResponse","data":{{"status":200,"content":{}0{}}}}}}}"#,
        "[".repeat(100),
        "]".repeat(100)
    );
    assert!(tunnel::parse_message(nested.as_bytes()).is_ok());

    // 10 MB of text, of a valid string, and of "content": repeated (the repair must stay linear).
    let big = vec![b'x'; 10 * 1024 * 1024];
    assert!(tunnel::parse_message(&big).is_err());
    let mut broken = Vec::new();
    while broken.len() < 10 * 1024 * 1024 {
        broken.extend_from_slice(br#""content":}}"#);
    }
    let started = std::time::Instant::now();
    assert!(tunnel::parse_message(&broken).is_err());
    assert!(started.elapsed().as_secs() < 30, "{:?}", started.elapsed());

    // Wrong types in every place a field is read.
    for text in [
        r#"{"id":"1","data":{"type":"JsonWebResponse","data":{"status":200}}}"#,
        r#"{"id":1,"data":"x"}"#,
        r#"{"id":1,"data":{"type":5,"data":[]}}"#,
        r#"{"id":1,"data":{"type":"JsonWebResponse","data":{"status":"200","content":null}}}"#,
        r#"{"id":1,"data":{"type":"JsonWebResponse","data":{"status":1e400}}}"#,
        r#"{"id":1,"id":2,"data":{"type":"JsonWebResponse","data":{"status":200,"status":500}}}"#,
        r#"[]"#,
        r#"null"#,
        r#""#,
    ] {
        let _ = tunnel::parse_message(text.as_bytes());
    }
    // Duplicate keys: the last one counts, as in the Python.
    let m = tunnel::parse_message(
        br#"{"id":1,"id":2,"data":{"type":"JsonWebResponse","data":{"status":200,"status":500}}}"#,
    )
    .unwrap();
    assert_eq!((m.id, m.status), (Some(2), Some(500)));

    let mut rng = Rng(7);
    let good = br#"{"id":7,"cc_time":1,"data":{"type":"JsonWebResponse","data":{"status":200,"content":[{"id":1}]}}}"#;
    for _ in 0..20_000 {
        let _ = tunnel::parse_message(&damaged(&mut rng, good));
    }
}
