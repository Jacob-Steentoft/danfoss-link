//! The plain-TCP hop to the router (spec section 3; `_connect_router` in
//! `client.py`, lines 314-357).
//!
//! We connect to the router the relay named, send one `Handshake` with the token the relay gave
//! us, and wait for `GoAhead`. `PleaseHold` means "the controller has not picked up yet". After
//! `GoAhead` the same TCP connection carries the TLS handshake: anything the router sent after the
//! `GoAhead` frame in the same read already belongs to TLS (the reference's `initial_data`).

use super::{ProtoError, pb};

pub const RMT_HANDSHAKE: u8 = 0;
pub const RMT_PLEASE_HOLD: u8 = 1;
pub const RMT_GO_AHEAD: u8 = 2;
pub const RMT_ROUTING_ERROR: u8 = 3;

/// `ROUTING_MAGIC` (client.py:54). On the wire: `95 8C 9D F0`.
pub const ROUTING_MAGIC: u32 = 0xF09D_8C95;
/// The only protocol we offer (client.py:333, `pb.bytes_field(5, "tlsv1_2")`).
pub const TLS_PROTOCOL: &str = "tlsv1_2";
/// `MAX_ROUTING_HOLDS` (client.py:73): how many frames we wait through before giving up.
pub const MAX_ROUTING_HOLDS: usize = 30;

/// The name of a routing frame's tag, for logs.
pub fn tag_name(tag: u8) -> &'static str {
    match tag {
        RMT_HANDSHAKE => "Handshake",
        RMT_PLEASE_HOLD => "PleaseHold",
        RMT_GO_AHEAD => "GoAhead",
        RMT_ROUTING_ERROR => "RoutingError",
        _ => "unknown",
    }
}

/// The handshake we send (client.py:326-334): `fixed32(1, magic) + varint(2, 1) + varint(3, 0) +
/// bytes(4, token) + bytes(5, "tlsv1_2")`. Sent as a frame with tag [`RMT_HANDSHAKE`].
pub fn handshake(token: &[u8]) -> Vec<u8> {
    pb::Writer::new()
        .fixed32(1, ROUTING_MAGIC)
        .varint(2, 1)
        .varint(3, 0)
        .bytes(4, token)
        .text(5, TLS_PROTOCOL)
        .finish()
}

/// What the router says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// Go on with TLS now. (The selected protocol is ignored, as in the Python.)
    GoAhead,
    /// The router refuses; the code is in the spec: 1 server error, 2 syntax error, 3 invalid
    /// token, 4 the controller did not pick up in time, 5 unsupported version.
    Error(Option<u64>),
    /// Anything else (`PleaseHold`, the router's own handshake): keep waiting.
    Wait,
}

/// Read one routing frame.
pub fn parse(tag: u8, payload: &[u8]) -> Result<Reply, ProtoError> {
    Ok(match tag {
        RMT_GO_AHEAD => Reply::GoAhead,
        RMT_ROUTING_ERROR => Reply::Error(pb::Message::parse(payload)?.int(1)),
        _ => Reply::Wait,
    })
}

/// The words for a routing error code.
pub fn error_name(code: Option<u64>) -> String {
    match code {
        Some(1) => "the router had an internal error".into(),
        Some(2) => "the router did not understand us".into(),
        Some(3) => "the router did not accept the token".into(),
        Some(4) => "the controller did not pick up the call".into(),
        Some(5) => "the router does not support our version".into(),
        Some(n) => format!("routing error {n}"),
        None => "routing error".into(),
    }
}

/// The routing error that means "nobody picked up" (`ROUTING_PEER_TIMEOUT` in pairing.py).
pub const PEER_TIMEOUT: u64 = 4;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::frame::encode_tagged;

    #[test]
    fn handshake_bytes() {
        // client.py:326-334 with the token "tok":
        // 0d 95 8c 9d f0 | 10 01 | 18 00 | 22 03 "tok" (field 4, wire type 2) | 2a 07 "tlsv1_2" (field 5)
        let mut want = vec![
            0x0D, 0x95, 0x8C, 0x9D, 0xF0, 0x10, 0x01, 0x18, 0x00, 0x22, 0x03,
        ];
        want.extend(b"tok");
        want.extend([0x2A, 0x07]);
        want.extend(b"tlsv1_2");
        assert_eq!(handshake(b"tok"), want);
        // Framed with tag 0: length = 1 + payload.
        let framed = encode_tagged(RMT_HANDSHAKE, &want).unwrap();
        assert_eq!(&framed[..3], [0x00, (want.len() + 1) as u8, 0x00]);
    }

    #[test]
    fn replies() {
        assert_eq!(
            parse(RMT_GO_AHEAD, &pb::Writer::new().text(1, "tlsv1_2").finish()).unwrap(),
            Reply::GoAhead
        );
        assert_eq!(parse(RMT_PLEASE_HOLD, &[]).unwrap(), Reply::Wait);
        assert_eq!(parse(RMT_HANDSHAKE, &handshake(b"x")).unwrap(), Reply::Wait);
        assert_eq!(
            parse(RMT_ROUTING_ERROR, &[0x08, 0x04]).unwrap(),
            Reply::Error(Some(4))
        );
        assert_eq!(parse(RMT_ROUTING_ERROR, &[]).unwrap(), Reply::Error(None));
        assert!(parse(RMT_ROUTING_ERROR, &[0x80]).is_err());
    }
}
