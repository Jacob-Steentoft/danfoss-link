//! Cutting messages out of a byte stream.
//!
//! Everything in this protocol is length-prefixed with an unsigned 16-bit big-endian number
//! (spec section 0: "`[len]` = u16 big-endian length of the following payload,
//! always"):
//!
//! * relay, router and pairing frames: `[u16 length][u8 tag][protobuf]`, where the length counts the
//!   tag byte too (`_frame` in `client.py`: `struct.pack(">H", len(payload) + 1) + bytes([type_code]) + payload`);
//! * tunnel frames: `[u16 length][JSON]`, no tag.

use super::ProtoError;

/// The most a 16-bit length can announce.
pub const MAX_FRAME: usize = 0xFFFF;

/// Encode a tagged frame (`_frame` of `client.py`, line 76). Fails if it would not fit.
pub fn encode_tagged(tag: u8, payload: &[u8]) -> Result<Vec<u8>, ProtoError> {
    let len = payload.len() + 1;
    if len > MAX_FRAME {
        return Err(ProtoError::new("message too large for a frame"));
    }
    let mut out = Vec::with_capacity(2 + len);
    out.extend_from_slice(&(len as u16).to_be_bytes());
    out.push(tag);
    out.extend_from_slice(payload);
    Ok(out)
}

/// Encode an untagged frame (the tunnel's JSON messages). Fails if it would not fit.
pub fn encode_plain(body: &[u8]) -> Result<Vec<u8>, ProtoError> {
    if body.len() > MAX_FRAME {
        return Err(ProtoError::new("message too large for a frame"));
    }
    let mut out = Vec::with_capacity(2 + body.len());
    out.extend_from_slice(&(body.len() as u16).to_be_bytes());
    out.extend_from_slice(body);
    Ok(out)
}

/// Collects bytes as they arrive and hands out whole frames.
#[derive(Debug, Default)]
pub struct FrameBuffer {
    buf: Vec<u8>,
}

impl FrameBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add bytes that arrived.
    pub fn extend(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// The next whole frame's content (without the length), if it has arrived.
    pub fn next_body(&mut self) -> Option<Vec<u8>> {
        if self.buf.len() < 2 {
            return None;
        }
        let len = usize::from(u16::from_be_bytes([self.buf[0], self.buf[1]]));
        if self.buf.len() < 2 + len {
            return None;
        }
        let body = self.buf[2..2 + len].to_vec();
        self.buf.drain(..2 + len);
        Some(body)
    }

    /// The next whole tagged frame as `(tag, payload)`. An empty frame (no tag) is an error, as
    /// in `_ControlConnection.recv`.
    pub fn next_tagged(&mut self) -> Result<Option<(u8, Vec<u8>)>, ProtoError> {
        match self.next_body() {
            None => Ok(None),
            Some(body) => match body.split_first() {
                None => Err(ProtoError::new("an empty frame arrived")),
                Some((tag, rest)) => Ok(Some((*tag, rest.to_vec()))),
            },
        }
    }

    /// Everything not yet handed out (after the router's `GoAhead` this is the start of the TLS
    /// handshake, which goes to [`TlsConfig::initial_data`](crate::tls::TlsConfig)).
    pub fn into_rest(self) -> Vec<u8> {
        self.buf
    }

    /// How many bytes are waiting.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tagged_frame_bytes() {
        // client.py:76: struct.pack(">H", len(payload)+1) + bytes([type_code]) + payload.
        // payload of 3 bytes, tag 4: length 4 -> 00 04 04 aa bb cc
        assert_eq!(
            encode_tagged(4, &[0xAA, 0xBB, 0xCC]).unwrap(),
            [0x00, 0x04, 0x04, 0xAA, 0xBB, 0xCC]
        );
        // an empty payload is a frame of length 1
        assert_eq!(encode_tagged(2, &[]).unwrap(), [0x00, 0x01, 0x02]);
    }

    #[test]
    fn size_limits() {
        assert!(encode_tagged(1, &vec![0; 0xFFFE]).is_ok());
        assert!(encode_tagged(1, &vec![0; 0xFFFF]).is_err());
        assert!(encode_plain(&vec![0; 0xFFFF]).is_ok());
        assert!(encode_plain(&vec![0; 0x10000]).is_err());
    }

    #[test]
    fn reassembles_across_reads_and_keeps_the_rest() {
        let mut stream = encode_tagged(1, b"ab").unwrap();
        stream.extend(encode_tagged(2, b"").unwrap());
        stream.extend([0x16, 0x03]); // the start of something else (TLS)
        let mut buf = FrameBuffer::new();
        buf.extend(&stream[..4]);
        assert_eq!(buf.next_tagged().unwrap(), None);
        buf.extend(&stream[4..]);
        assert_eq!(buf.next_tagged().unwrap(), Some((1, b"ab".to_vec())));
        assert_eq!(buf.next_tagged().unwrap(), Some((2, vec![])));
        assert_eq!(buf.next_tagged().unwrap(), None);
        assert_eq!(buf.into_rest(), [0x16, 0x03]);
    }

    #[test]
    fn empty_frame_is_an_error() {
        let mut buf = FrameBuffer::new();
        buf.extend(&[0, 0]);
        assert!(buf.next_tagged().is_err());
    }
}
