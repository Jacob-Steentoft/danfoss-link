//! The messages of the pairing exchange (PACE) inside the tunnel.
//!
//! From `pairing.py` of the reference integration, lines 32-39 and 232-262. Frames are the same
//! `[u16 length][u8 tag][protobuf]` as on the relay.
//!
//! ```text
//! client_hello (1) ->     <- server_hello (2) {salt, iv, z}
//! xy (3)           ->     <- xy (3)
//! pk (4)           ->     <- pk (4)
//! proof (5)        ->     <- proof (5)
//! contact_info (6) ->     <- contact_info (6)
//! ```

use super::{ProtoError, pb};

pub const PT_CLIENT_HELLO: u8 = 1;
pub const PT_SERVER_HELLO: u8 = 2;
pub const PT_XY: u8 = 3;
pub const PT_PK: u8 = 4;
pub const PT_PROOF: u8 = 5;
pub const PT_CONTACT_INFO: u8 = 6;

/// The name of a pairing message's tag, for logs.
pub fn tag_name(tag: u8) -> &'static str {
    match tag {
        PT_CLIENT_HELLO => "client_hello",
        PT_SERVER_HELLO => "server_hello",
        PT_XY => "xy",
        PT_PK => "pk",
        PT_PROOF => "proof",
        PT_CONTACT_INFO => "contact_info",
        _ => "unknown",
    }
}

/// `PACE_MAGIC` (pairing.py:84). On the wire: `A7 8C 9D F0`.
pub const PACE_MAGIC: u32 = 0xF09D_8CA7;
/// `PACE_VERSION` (pairing.py:85).
pub const PACE_VERSION: (u64, u64) = (1, 0);

/// pairing.py:237-241: `fixed32(1, magic) + varint(2, 1) + varint(3, 0)`.
pub fn client_hello() -> Vec<u8> {
    pb::Writer::new()
        .fixed32(1, PACE_MAGIC)
        .varint(2, PACE_VERSION.0)
        .varint(3, PACE_VERSION.1)
        .finish()
}

/// `xy`, `pk` and `proof` all have one field: pairing.py:252-258, `bytes_field(1, value)`.
pub fn single_bytes(value: &[u8]) -> Vec<u8> {
    pb::Writer::new().bytes(1, value).finish()
}

/// `contact_info` (pairing.py:329): `bytes_field(1, name)`.
pub fn contact_info(name: &str) -> Vec<u8> {
    pb::Writer::new().text(1, name).finish()
}

/// The first field of a message that has just one, such as `xy`.
pub fn first_bytes(payload: &[u8]) -> Result<Vec<u8>, ProtoError> {
    Ok(pb::Message::parse(payload)?
        .bytes(1)
        .unwrap_or_default()
        .to_vec())
}

/// The controller's side of the greeting (pairing.py:243-247, 250).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerHello {
    pub version: (Option<u64>, Option<u64>),
    pub salt: Vec<u8>,
    /// Field 4: sent by the controller, unused (a comment in the Python: "iv is unused").
    pub iv: Vec<u8>,
    /// Field 5: the nonce, encrypted.
    pub z: Vec<u8>,
}

pub fn parse_server_hello(payload: &[u8]) -> Result<ServerHello, ProtoError> {
    let m = pb::Message::parse(payload)?;
    Ok(ServerHello {
        version: (m.int(1), m.int(2)),
        salt: m.bytes(3).unwrap_or_default().to_vec(),
        iv: m.bytes(4).unwrap_or_default().to_vec(),
        z: m.bytes(5).unwrap_or_default().to_vec(),
    })
}

/// The name from a `contact_info` message, if any.
pub fn parse_contact_info(payload: &[u8]) -> Result<Option<String>, ProtoError> {
    Ok(pb::Message::parse(payload)?.text(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_hello_bytes() {
        // pairing.py:237-241. 0xF09D8CA7 little-endian: A7 8C 9D F0; version 1.0.
        assert_eq!(
            client_hello(),
            [0x0D, 0xA7, 0x8C, 0x9D, 0xF0, 0x10, 0x01, 0x18, 0x00]
        );
    }

    #[test]
    fn single_field_messages() {
        assert_eq!(single_bytes(&[1, 2, 3]), [0x0A, 0x03, 1, 2, 3]);
        assert_eq!(first_bytes(&[0x0A, 0x03, 1, 2, 3]).unwrap(), [1, 2, 3]);
        assert_eq!(first_bytes(&[]).unwrap(), Vec::<u8>::new());
        assert_eq!(contact_info("Me"), [0x0A, 0x02, b'M', b'e']);
        assert_eq!(
            parse_contact_info(&contact_info("Me")).unwrap().as_deref(),
            Some("Me")
        );
    }

    #[test]
    fn server_hello() {
        let payload = pb::Writer::new()
            .varint(1, 1)
            .varint(2, 0)
            .bytes(3, b"1234")
            .bytes(4, &[1, 2])
            .bytes(5, &[9; 48])
            .finish();
        let h = parse_server_hello(&payload).unwrap();
        assert_eq!(h.version, (Some(1), Some(0)));
        assert_eq!(h.salt, b"1234");
        assert_eq!(h.z.len(), 48);
    }
}
