//! Just enough protobuf wire format to speak the relay's and the controller's messages.
//!
//! Translated from `custom_components/danfoss_link/api/protobuf.py` of the reference integration.
//! The `.proto` files are not public, so messages are built and read by field number.
//!
//! What is understood: varints (wire type 0), 64-bit values (1), length-delimited byte strings
//! (2) and 32-bit values (5). Anything else (the old "group" types) is an error, as in the
//! Python. Reading is tolerant in the way protobuf is meant to be: a field nobody asked about is
//! simply left alone, and if a field appears several times the last one counts.
//!
//! Safety: lengths are checked against the data that is really there before anything is
//! allocated or sliced, a varint may have at most 10 bytes, and reading never calls itself, so a
//! hostile message cannot make this code run long or deep.

use super::ProtoError;

const WT_VARINT: u8 = 0;
const WT_FIXED64: u8 = 1;
const WT_BYTES: u8 = 2;
const WT_FIXED32: u8 = 5;

// ---------------------------------------------------------------------------------- writing

/// Builds a message one field at a time, in the order the calls are made (the order matters:
/// the controller's parser is the app's own, and we send what the app sends).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Writer(Vec<u8>);

/// Append `value` as a varint.
pub fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn put_key(out: &mut Vec<u8>, field: u32, wire_type: u8) {
    put_varint(out, u64::from(field) << 3 | u64::from(wire_type));
}

impl Writer {
    pub fn new() -> Self {
        Self::default()
    }

    /// `varint_field` of protobuf.py.
    pub fn varint(mut self, field: u32, value: u64) -> Self {
        put_key(&mut self.0, field, WT_VARINT);
        put_varint(&mut self.0, value);
        self
    }

    /// `fixed32_field` of protobuf.py: four bytes, little-endian.
    pub fn fixed32(mut self, field: u32, value: u32) -> Self {
        put_key(&mut self.0, field, WT_FIXED32);
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }

    /// `bytes_field` of protobuf.py (also used for text and for nested messages).
    pub fn bytes(mut self, field: u32, value: &[u8]) -> Self {
        put_key(&mut self.0, field, WT_BYTES);
        put_varint(&mut self.0, value.len() as u64);
        self.0.extend_from_slice(value);
        self
    }

    /// A text field (UTF-8 bytes).
    pub fn text(self, field: u32, value: &str) -> Self {
        self.bytes(field, value.as_bytes())
    }

    /// The finished message.
    pub fn finish(self) -> Vec<u8> {
        self.0
    }
}

// ---------------------------------------------------------------------------------- reading

/// One value of a field, borrowed from the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Value<'a> {
    Varint(u64),
    Fixed64(u64),
    Fixed32(u32),
    Bytes(&'a [u8]),
}

/// A message that has been taken apart: every field in the order it appeared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message<'a> {
    fields: Vec<(u32, Value<'a>)>,
}

fn read_varint(data: &[u8], pos: &mut usize) -> Result<u64, ProtoError> {
    let mut result: u64 = 0;
    for i in 0..10u32 {
        let byte = *data
            .get(*pos)
            .ok_or_else(|| ProtoError::new("a number in the message is cut off"))?;
        *pos += 1;
        // The tenth byte can only carry the top bit of a 64-bit number.
        if i == 9 && byte > 1 {
            return Err(ProtoError::new("a number in the message is too big"));
        }
        result |= u64::from(byte & 0x7F) << (7 * i);
        if byte & 0x80 == 0 {
            return Ok(result);
        }
    }
    Err(ProtoError::new("a number in the message is too long"))
}

fn take<'a>(data: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8], ProtoError> {
    let end = pos
        .checked_add(n)
        .filter(|end| *end <= data.len())
        .ok_or_else(|| ProtoError::new("a field in the message is longer than the message"))?;
    let slice = &data[*pos..end];
    *pos = end;
    Ok(slice)
}

impl<'a> Message<'a> {
    /// Take a message apart. Fails if it is cut off, has a field number of 0 or one that is too
    /// big, or uses a wire type this subset does not know.
    pub fn parse(data: &'a [u8]) -> Result<Self, ProtoError> {
        let mut fields = Vec::new();
        let mut pos = 0;
        while pos < data.len() {
            let key = read_varint(data, &mut pos)?;
            let field = u32::try_from(key >> 3)
                .ok()
                .filter(|f| (1..1 << 29).contains(f))
                .ok_or_else(|| ProtoError::new("a field in the message has a bad number"))?;
            let value = match (key & 7) as u8 {
                WT_VARINT => Value::Varint(read_varint(data, &mut pos)?),
                WT_FIXED64 => {
                    let b = take(data, &mut pos, 8)?;
                    Value::Fixed64(u64::from_le_bytes(b.try_into().expect("8 bytes")))
                }
                WT_BYTES => {
                    let len = read_varint(data, &mut pos)?;
                    let len = usize::try_from(len)
                        .map_err(|_| ProtoError::new("a field in the message is too long"))?;
                    Value::Bytes(take(data, &mut pos, len)?)
                }
                WT_FIXED32 => {
                    let b = take(data, &mut pos, 4)?;
                    Value::Fixed32(u32::from_le_bytes(b.try_into().expect("4 bytes")))
                }
                other => {
                    return Err(ProtoError::new(format!(
                        "a field in the message has the unsupported wire type {other}"
                    )));
                }
            };
            fields.push((field, value));
        }
        Ok(Self { fields })
    }

    fn last(&self, field: u32) -> Option<Value<'a>> {
        self.fields
            .iter()
            .rev()
            .find(|(f, _)| *f == field)
            .map(|(_, v)| *v)
    }

    /// `Message.int`: the last value of the field if it is a number (a varint or a fixed-size
    /// number), else `None`. (Like the Python, a field of the wrong type counts as absent.)
    pub fn int(&self, field: u32) -> Option<u64> {
        match self.last(field)? {
            Value::Varint(v) | Value::Fixed64(v) => Some(v),
            Value::Fixed32(v) => Some(u64::from(v)),
            Value::Bytes(_) => None,
        }
    }

    /// `Message.bytes`: the last value of the field if it is a byte string.
    pub fn bytes(&self, field: u32) -> Option<&'a [u8]> {
        match self.last(field)? {
            Value::Bytes(b) => Some(b),
            _ => None,
        }
    }

    /// `Message.str`: like [`bytes`](Self::bytes), read as text (bad UTF-8 is replaced, not refused).
    pub fn text(&self, field: u32) -> Option<String> {
        self.bytes(field)
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }

    /// `Message.message`: the last value of the field read as a nested message.
    pub fn message(&self, field: u32) -> Result<Option<Message<'a>>, ProtoError> {
        self.bytes(field).map(Message::parse).transpose()
    }

    /// `Message.messages`: every value of the field that is a byte string, each read as a message.
    pub fn messages(&self, field: u32) -> Result<Vec<Message<'a>>, ProtoError> {
        self.fields
            .iter()
            .filter(|(f, _)| *f == field)
            .filter_map(|(_, v)| match v {
                Value::Bytes(b) => Some(Message::parse(b)),
                _ => None,
            })
            .collect()
    }

    /// Every byte-string value of the field, in order (the whitelist's `peer_name` entries).
    pub fn all_bytes(&self, field: u32) -> Vec<&'a [u8]> {
        self.fields
            .iter()
            .filter(|(f, _)| *f == field)
            .filter_map(|(_, v)| match v {
                Value::Bytes(b) => Some(*b),
                _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_examples() {
        let enc = |v| {
            let mut o = Vec::new();
            put_varint(&mut o, v);
            o
        };
        assert_eq!(enc(0), [0x00]);
        assert_eq!(enc(1), [0x01]);
        assert_eq!(enc(127), [0x7F]);
        assert_eq!(enc(128), [0x80, 0x01]);
        assert_eq!(enc(300), [0xAC, 0x02]);
        assert_eq!(
            enc(u64::MAX),
            [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01]
        );
    }

    #[test]
    fn writer_matches_python_helpers() {
        // protobuf.py: varint_field(1, 150) = encode_varint(1<<3|0) + encode_varint(150)
        assert_eq!(Writer::new().varint(1, 150).finish(), [0x08, 0x96, 0x01]);
        // fixed32_field(1, 0xF09D8CA8) = encode_varint(1<<3|5) + struct.pack("<I", ...)
        assert_eq!(
            Writer::new().fixed32(1, 0xF09D_8CA8).finish(),
            [0x0D, 0xA8, 0x8C, 0x9D, 0xF0]
        );
        // bytes_field(2, "ab") = encode_varint(2<<3|2) + encode_varint(2) + b"ab"
        assert_eq!(
            Writer::new().text(2, "ab").finish(),
            [0x12, 0x02, b'a', b'b']
        );
    }

    #[test]
    fn reads_what_it_writes_and_skips_unknown_fields() {
        let data = Writer::new()
            .varint(1, 7)
            .bytes(9, b"unknown")
            .fixed32(3, 5)
            .text(2, "hi")
            .varint(1, 8)
            .finish();
        let m = Message::parse(&data).unwrap();
        assert_eq!(m.int(1), Some(8), "the last one counts");
        assert_eq!(m.int(3), Some(5));
        assert_eq!(m.text(2).as_deref(), Some("hi"));
        assert_eq!(m.int(2), None, "a byte string is not a number");
        assert_eq!(m.bytes(1), None);
        assert_eq!(m.int(77), None);
    }

    #[test]
    fn hostile_input_is_an_error_not_a_panic() {
        for bad in [
            &[0x80][..],                               // cut-off varint
            &[0x08][..],                               // key without value
            &[0x12, 0x05, b'a'][..],                   // length beyond the data
            &[0x12, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F][..], // huge length
            &[0x0B, 0x00][..],                         // start-group wire type
            &[0x00, 0x01][..],                         // field number 0
            &[0x0D, 0x01, 0x02][..],                   // short fixed32
            &[0x09, 1, 2, 3][..],                      // short fixed64
            &[
                0x08, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x7F,
            ][..], // too big
            &[
                0x08, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x01,
            ][..], // too long
        ] {
            assert!(Message::parse(bad).is_err(), "{bad:02x?}");
        }
    }

    #[test]
    fn nested_messages() {
        let inner = Writer::new().text(1, "127.0.0.1").varint(2, 4433).finish();
        let outer = Writer::new().bytes(4, &inner).bytes(4, &inner).finish();
        let m = Message::parse(&outer).unwrap();
        let routers = m.messages(4).unwrap();
        assert_eq!(routers.len(), 2);
        assert_eq!(routers[0].int(2), Some(4433));
        let broken = Writer::new().bytes(4, &[0x80]).finish();
        assert!(Message::parse(&broken).unwrap().messages(4).is_err());
    }
}
