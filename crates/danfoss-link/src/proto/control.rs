//! The messages of the control connection to the vendor's relay.
//!
//! Translated from `client.py` of the reference integration (the line numbers in the comments are
//! those of that file). Every frame is `[u16 length][u8 tag][protobuf]` (see
//! [`frame`](super::frame)). The relay's `.proto` is not public; field numbers are those the
//! Python uses.
//!
//! | tag | name | direction |
//! |---|---|---|
//! | 1 | handshake | both |
//! | 2 | bye | relay to us |
//! | 3 | reconnect | relay to us |
//! | 4 | ping | both |
//! | 5 | ping reply | both |
//! | 10 / 11 | place_call and its reply | us / relay |
//! | 12 / 13 | incoming_call and its reply | relay / us |
//! | 20 / 21 | set_peer_whitelist and its reply | us / relay |
//! | 32 / 33 | place_pairing_call and its reply | us / relay |

use super::{ProtoError, pb};

pub const MT_HANDSHAKE: u8 = 1;
pub const MT_BYE: u8 = 2;
pub const MT_RECONNECT: u8 = 3;
pub const MT_PING: u8 = 4;
pub const MT_PING_REPLY: u8 = 5;
pub const MT_PLACE_CALL: u8 = 10;
pub const MT_PLACE_CALL_REPLY: u8 = 11;
pub const MT_INCOMING_CALL: u8 = 12;
pub const MT_INCOMING_CALL_REPLY: u8 = 13;
pub const MT_SET_PEER_WHITELIST: u8 = 20;
pub const MT_SET_PEER_WHITELIST_REPLY: u8 = 21;
pub const MT_PLACE_PAIRING_CALL: u8 = 32;
pub const MT_PLACE_PAIRING_CALL_REPLY: u8 = 33;

/// `CONTROL_MAGIC` (client.py:53). On the wire: `A8 8C 9D F0`.
pub const CONTROL_MAGIC: u32 = 0xF09D_8CA8;
/// `CC_PROTOCOL` (client.py:51): the name of the application protocol we ask the relay for.
pub const CC_PROTOCOL: &str = "cc_json";

/// What the relay says about a `place_call` (client.py:72, `PLACE_CALL_RESULTS`).
pub const RESULT_OK: u64 = 0;
pub const RESULT_PEER_NOT_AVAILABLE: u64 = 1;
pub const RESULT_SERVER_ERROR: u64 = 2;

/// The name of a control message's tag, for logs.
pub fn tag_name(tag: u8) -> &'static str {
    match tag {
        MT_HANDSHAKE => "handshake",
        MT_BYE => "bye",
        MT_RECONNECT => "reconnect",
        MT_PING => "ping",
        MT_PING_REPLY => "ping reply",
        MT_PLACE_CALL => "place_call",
        MT_PLACE_CALL_REPLY => "place_call reply",
        MT_INCOMING_CALL => "incoming_call",
        MT_INCOMING_CALL_REPLY => "incoming_call reply",
        MT_SET_PEER_WHITELIST => "set_peer_whitelist",
        MT_SET_PEER_WHITELIST_REPLY => "set_peer_whitelist reply",
        MT_PLACE_PAIRING_CALL => "place_pairing_call",
        MT_PLACE_PAIRING_CALL_REPLY => "place_pairing_call reply",
        _ => "unknown",
    }
}

/// The words for a result code, for messages.
pub fn result_name(result: u64) -> String {
    match result {
        0 => "OK".into(),
        1 => "PEER_NOT_AVAILABLE".into(),
        2 => "SERVER_ERROR".into(),
        other => other.to_string(),
    }
}

// ------------------------------------------------------------------------------ what we send

/// The first message after TLS, sent without waiting for the relay (client.py:203-205):
/// `fixed32(1, magic) + varint(2, 1) + varint(3, 0)`: version 1.0, no properties.
pub fn handshake() -> Vec<u8> {
    pb::Writer::new()
        .fixed32(1, CONTROL_MAGIC)
        .varint(2, 1)
        .varint(3, 0)
        .finish()
}

/// `set_peer_whitelist` (client.py:222-224): `varint(1, req_id)` then one `bytes(2, peer)` each.
/// The peers are the controllers' peer IDs as text (`aa:bb:...`).
pub fn set_peer_whitelist(req_id: u64, peers: &[&str]) -> Vec<u8> {
    peers
        .iter()
        .fold(pb::Writer::new().varint(1, req_id), |w, p| w.text(2, p))
        .finish()
}

/// `place_call` (client.py:268-272): `varint(1, req_id) + bytes(2, peer_id) + bytes(3, "cc_json")`.
pub fn place_call(req_id: u64, peer_id: &str) -> Vec<u8> {
    pb::Writer::new()
        .varint(1, req_id)
        .text(2, peer_id)
        .text(3, CC_PROTOCOL)
        .finish()
}

/// `place_pairing_call` (pairing.py:222-224): `varint(1, req_id) + bytes(2, pair_id)`.
pub fn place_pairing_call(req_id: u64, pair_id: &str) -> Vec<u8> {
    pb::Writer::new()
        .varint(1, req_id)
        .text(2, pair_id)
        .finish()
}

/// A ping, as the spec says the app sends it (spec 2.3, 2.4): `varint(1, id)`.
/// The Python never sends one; we do so only if asked.
pub fn ping(req_id: u64) -> Vec<u8> {
    pb::Writer::new().varint(1, req_id).finish()
}

/// The answer to the relay's ping (client.py:152): `varint(1, id)`, the same id.
pub fn ping_reply(id: u64) -> Vec<u8> {
    pb::Writer::new().varint(1, id).finish()
}

/// Our refusal of an incoming call (client.py:154-157): `varint(1, id) + varint(2, 0)`.
pub fn incoming_call_reply(id: u64) -> Vec<u8> {
    pb::Writer::new().varint(1, id).varint(2, 0).finish()
}

// ----------------------------------------------------------------------------- what we read

/// A router address from a `place_call` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Router {
    pub host: String,
    pub port: u16,
}

/// The routing information of a successful `place_call` (client.py:288-292).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Routing {
    /// Field 3: the peer the call goes to.
    pub peer_name: Vec<u8>,
    /// Field 4, repeated: the routers. Entries without a host or a port are dropped, as in the
    /// Python.
    pub routers: Vec<Router>,
    /// Field 5: the token the router wants to see.
    pub token: Vec<u8>,
}

/// The reply to `place_call` and to `place_pairing_call`: `{1 req_id, 2 result, 3 routing, 4 text}`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CallReply {
    pub req_id: Option<u64>,
    /// 0 when the field is missing (as `reply.int(2, 0)` in the Python).
    pub result: u64,
    pub text: Option<String>,
    pub routing: Option<Routing>,
}

impl CallReply {
    fn parse(payload: &[u8]) -> Result<Self, ProtoError> {
        let m = pb::Message::parse(payload)?;
        let routing = m
            .message(3)?
            .map(|r| -> Result<Routing, ProtoError> {
                let routers = r
                    .messages(4)?
                    .iter()
                    .filter_map(|e| {
                        let host = e.text(1).filter(|h| !h.is_empty())?;
                        let port = e.int(2).filter(|p| *p != 0)?;
                        Some(u16::try_from(port).map(|port| Router { host, port }))
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| ProtoError::new("a router port is not a port number"))?;
                Ok(Routing {
                    peer_name: r.bytes(3).unwrap_or_default().to_vec(),
                    routers,
                    token: r.bytes(5).unwrap_or_default().to_vec(),
                })
            })
            .transpose()?;
        Ok(Self {
            req_id: m.int(1),
            result: m.int(2).unwrap_or(0),
            text: m.text(4),
            routing,
        })
    }

    /// The text to show for a failed call: the relay's own words, else the name of the code
    /// (client.py:281: `reply.str(4) or PLACE_CALL_RESULTS.get(...)`).
    pub fn failure_text(&self) -> String {
        match self.text.as_deref() {
            Some(t) if !t.is_empty() => t.to_owned(),
            _ => result_name(self.result),
        }
    }
}

/// A message from the relay, taken apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incoming {
    /// The relay's own handshake: received and ignored (spec 2.3: "No server field is checked").
    Handshake,
    /// `bye {1 reason, 2 reason_text}`: the relay ends the session.
    Bye {
        reason: u64,
        text: Option<String>,
    },
    /// `reconnect`: the relay wants us to come back (to another host).
    Reconnect,
    /// The relay pings us; answer with [`ping_reply`].
    Ping {
        id: u64,
    },
    /// The answer to a ping of ours.
    PingReply {
        id: Option<u64>,
    },
    PlaceCallReply(CallReply),
    PlacePairingCallReply(CallReply),
    /// A call for us (we never accept one).
    IncomingCall {
        id: u64,
    },
    WhitelistReply {
        req_id: Option<u64>,
    },
    /// A tag this client does not know; ignored like the Python ("Ignoring control message").
    Other(u8),
}

/// Take apart one control frame.
pub fn parse(tag: u8, payload: &[u8]) -> Result<Incoming, ProtoError> {
    Ok(match tag {
        MT_HANDSHAKE => Incoming::Handshake,
        MT_BYE => {
            let m = pb::Message::parse(payload)?;
            Incoming::Bye {
                reason: m.int(1).unwrap_or(0),
                text: m.text(2),
            }
        }
        MT_RECONNECT => Incoming::Reconnect,
        MT_PING => Incoming::Ping {
            id: pb::Message::parse(payload)?.int(1).unwrap_or(0),
        },
        MT_PING_REPLY => Incoming::PingReply {
            id: pb::Message::parse(payload)?.int(1),
        },
        MT_PLACE_CALL_REPLY => Incoming::PlaceCallReply(CallReply::parse(payload)?),
        MT_PLACE_PAIRING_CALL_REPLY => Incoming::PlacePairingCallReply(CallReply::parse(payload)?),
        MT_INCOMING_CALL => Incoming::IncomingCall {
            id: pb::Message::parse(payload)?.int(1).unwrap_or(0),
        },
        MT_SET_PEER_WHITELIST_REPLY => Incoming::WhitelistReply {
            req_id: pb::Message::parse(payload)?.int(1),
        },
        other => Incoming::Other(other),
    })
}

/// The reason codes of a `bye` (spec 2.5), for messages.
pub fn bye_reason_name(reason: u64) -> &'static str {
    match reason {
        0 => "no error",
        1 => "internal error",
        2 => "syntax error",
        3 => "denied",
        4 => "temporarily denied",
        5 => "protocol error",
        6 => "timeout",
        7 => "unsupported version",
        _ => "unknown reason",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::frame::encode_tagged;

    #[test]
    fn handshake_bytes() {
        // client.py:203-205. 0xF09D8CA8 little-endian is A8 8C 9D F0.
        // fixed32 field 1: key (1<<3|5)=0x0d; varint field 2 = 1: 10 01; varint field 3 = 0: 18 00.
        let payload = handshake();
        assert_eq!(
            payload,
            [0x0D, 0xA8, 0x8C, 0x9D, 0xF0, 0x10, 0x01, 0x18, 0x00]
        );
        // _frame: length 9+1 = 10 = 0x000a, tag 1.
        assert_eq!(
            encode_tagged(MT_HANDSHAKE, &payload).unwrap(),
            [
                0x00, 0x0A, 0x01, 0x0D, 0xA8, 0x8C, 0x9D, 0xF0, 0x10, 0x01, 0x18, 0x00
            ]
        );
    }

    #[test]
    fn whitelist_bytes() {
        // client.py:222-224, req_id 1 and the peer text "aa:bb":
        // 08 01 (field 1 varint 1), 12 05 "aa:bb" (field 2, 5 bytes).
        assert_eq!(
            set_peer_whitelist(1, &["aa:bb"]),
            [0x08, 0x01, 0x12, 0x05, b'a', b'a', b':', b'b', b'b']
        );
        // pairing sends an empty whitelist (pairing.py:_PairingClient._whitelist): just the id.
        assert_eq!(set_peer_whitelist(1, &[]), [0x08, 0x01]);
        // Two peers keep their order.
        assert_eq!(
            set_peer_whitelist(2, &["a", "b"]),
            [0x08, 0x02, 0x12, 0x01, b'a', 0x12, 0x01, b'b']
        );
    }

    #[test]
    fn place_call_bytes() {
        // client.py:268-272: 08 03 | 12 05 "aa:bb" | 1a 07 "cc_json" (field 3, wire type 2 = 0x1a)
        let mut want = vec![0x08, 0x03, 0x12, 0x05];
        want.extend(b"aa:bb");
        want.extend([0x1A, 0x07]);
        want.extend(b"cc_json");
        assert_eq!(place_call(3, "aa:bb"), want);
    }

    #[test]
    fn place_pairing_call_bytes() {
        // pairing.py:222-224: 08 04 | 12 07 "0012345"
        let mut want = vec![0x08, 0x04, 0x12, 0x07];
        want.extend(b"0012345");
        assert_eq!(place_pairing_call(4, "0012345"), want);
        // The leading zeros are kept as text.
        assert_eq!(&place_pairing_call(4, "0012345")[4..6], b"00");
    }

    #[test]
    fn ping_and_incoming_call_bytes() {
        // client.py:152 and :154-157
        assert_eq!(ping_reply(77), [0x08, 0x4D]);
        assert_eq!(incoming_call_reply(5), [0x08, 0x05, 0x10, 0x00]);
        assert_eq!(ping(2), [0x08, 0x02]);
        // ids above 127 take two bytes
        assert_eq!(ping_reply(300), [0x08, 0xAC, 0x02]);
    }

    fn routing_payload() -> Vec<u8> {
        let router = pb::Writer::new()
            .text(1, "127.0.0.1")
            .varint(2, 4433)
            .finish();
        let routing = pb::Writer::new()
            .bytes(3, b"aa:bb")
            .bytes(4, &router)
            .bytes(5, b"tok")
            .finish();
        pb::Writer::new()
            .varint(1, 9)
            .varint(2, 0)
            .bytes(3, &routing)
            .finish()
    }

    #[test]
    fn place_call_reply_parsing() {
        let Incoming::PlaceCallReply(r) = parse(MT_PLACE_CALL_REPLY, &routing_payload()).unwrap()
        else {
            panic!()
        };
        assert_eq!(r.req_id, Some(9));
        assert_eq!(r.result, RESULT_OK);
        let routing = r.routing.unwrap();
        assert_eq!(routing.token, b"tok");
        assert_eq!(routing.peer_name, b"aa:bb");
        assert_eq!(
            routing.routers,
            [Router {
                host: "127.0.0.1".into(),
                port: 4433
            }]
        );
    }

    #[test]
    fn peer_not_available_reply() {
        let payload = pb::Writer::new()
            .varint(1, 2)
            .varint(2, 1)
            .text(4, "PEER_NOT_AVAILABLE")
            .finish();
        let Incoming::PlaceCallReply(r) = parse(MT_PLACE_CALL_REPLY, &payload).unwrap() else {
            panic!()
        };
        assert_eq!(r.result, RESULT_PEER_NOT_AVAILABLE);
        assert_eq!(r.failure_text(), "PEER_NOT_AVAILABLE");
        assert!(r.routing.is_none());
        // Without text, the code's name is used.
        let payload = pb::Writer::new().varint(1, 2).varint(2, 2).finish();
        let Incoming::PlaceCallReply(r) = parse(MT_PLACE_CALL_REPLY, &payload).unwrap() else {
            panic!()
        };
        assert_eq!(r.failure_text(), "SERVER_ERROR");
    }

    #[test]
    fn routers_without_host_or_port_are_dropped() {
        let good = pb::Writer::new().text(1, "h").varint(2, 1).finish();
        let no_port = pb::Writer::new().text(1, "h").finish();
        let no_host = pb::Writer::new().varint(2, 5).finish();
        let routing = pb::Writer::new()
            .bytes(4, &no_port)
            .bytes(4, &no_host)
            .bytes(4, &good)
            .finish();
        let payload = pb::Writer::new().bytes(3, &routing).finish();
        let Incoming::PlaceCallReply(r) = parse(MT_PLACE_CALL_REPLY, &payload).unwrap() else {
            panic!()
        };
        assert_eq!(r.routing.unwrap().routers.len(), 1);
        // A port that is not a port number is an error, not a silent wrap.
        let big = pb::Writer::new().text(1, "h").varint(2, 70000).finish();
        let routing = pb::Writer::new().bytes(4, &big).finish();
        let payload = pb::Writer::new().bytes(3, &routing).finish();
        assert!(parse(MT_PLACE_CALL_REPLY, &payload).is_err());
    }

    #[test]
    fn other_messages() {
        assert_eq!(
            parse(MT_PING, &[0x08, 0x4D]).unwrap(),
            Incoming::Ping { id: 77 }
        );
        assert_eq!(parse(MT_PING, &[]).unwrap(), Incoming::Ping { id: 0 });
        assert_eq!(
            parse(MT_BYE, &[0x08, 0x03, 0x12, 0x02, b'n', b'o']).unwrap(),
            Incoming::Bye {
                reason: 3,
                text: Some("no".into())
            }
        );
        assert_eq!(
            parse(MT_HANDSHAKE, &handshake()).unwrap(),
            Incoming::Handshake
        );
        assert_eq!(
            parse(MT_SET_PEER_WHITELIST_REPLY, &[0x08, 0x01]).unwrap(),
            Incoming::WhitelistReply { req_id: Some(1) }
        );
        assert_eq!(parse(99, &[1, 2, 3]).unwrap(), Incoming::Other(99));
        assert!(parse(MT_PING, &[0x80]).is_err());
        assert_eq!(
            parse(MT_INCOMING_CALL, &[0x08, 0x07]).unwrap(),
            Incoming::IncomingCall { id: 7 }
        );
    }
}
