//! Reading and writing the TLS wire format: fixed-size numbers and length-prefixed vectors
//! (RFC 5246, section 4). The client and the test server both use this, so a mistake here
//! would show up on both sides; it is small enough to check by eye.

/// A message was shorter than its own length fields say, or had bytes left over. The text says
/// which message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecodeError(pub String);

/// Append one byte.
pub(crate) fn put_u8(out: &mut Vec<u8>, v: u8) {
    out.push(v);
}

/// Append a 16-bit number, big-endian.
pub(crate) fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}

/// Append a 24-bit number, big-endian. `v` must be below 2^24.
pub(crate) fn put_u24(out: &mut Vec<u8>, v: usize) {
    let v = u32::try_from(v).expect("a 24-bit length");
    assert!(v < 1 << 24, "a 24-bit length");
    out.extend_from_slice(&v.to_be_bytes()[1..]);
}

/// Append `data` with a one-byte length in front (a TLS `opaque x<0..2^8-1>`).
pub(crate) fn put_vec8(out: &mut Vec<u8>, data: &[u8]) {
    put_u8(
        out,
        u8::try_from(data.len()).expect("a vector of at most 255 bytes"),
    );
    out.extend_from_slice(data);
}

/// Append `data` with a two-byte length in front.
pub(crate) fn put_vec16(out: &mut Vec<u8>, data: &[u8]) {
    put_u16(
        out,
        u16::try_from(data.len()).expect("a vector of at most 65535 bytes"),
    );
    out.extend_from_slice(data);
}

/// Append `data` with a three-byte length in front.
pub(crate) fn put_vec24(out: &mut Vec<u8>, data: &[u8]) {
    put_u24(out, data.len());
    out.extend_from_slice(data);
}

/// A handshake message: type, 24-bit length, body (RFC 5246, section 7.4).
pub(crate) fn handshake_message(msg_type: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + body.len());
    put_u8(&mut out, msg_type);
    put_vec24(&mut out, body);
    out
}

/// A cursor over received bytes. Every read checks the length first and says which message
/// was being read when the data ran out.
pub(crate) struct Reader<'a> {
    data: &'a [u8],
    what: &'static str,
}

impl<'a> Reader<'a> {
    /// Start reading `data`, which is the body of the message called `what`.
    pub(crate) fn new(data: &'a [u8], what: &'static str) -> Self {
        Self { data, what }
    }

    fn short(&self) -> DecodeError {
        DecodeError(format!(
            "{} is shorter than its length fields say",
            self.what
        ))
    }

    /// Number of bytes not read yet.
    pub(crate) fn remaining(&self) -> usize {
        self.data.len()
    }

    /// Read `n` bytes.
    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        if self.data.len() < n {
            return Err(self.short());
        }
        let (head, tail) = self.data.split_at(n);
        self.data = tail;
        Ok(head)
    }

    pub(crate) fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn u16(&mut self) -> Result<u16, DecodeError> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    pub(crate) fn u24(&mut self) -> Result<usize, DecodeError> {
        let b = self.take(3)?;
        Ok(usize::from(b[0]) << 16 | usize::from(b[1]) << 8 | usize::from(b[2]))
    }

    /// Read a vector with a one-byte length.
    pub(crate) fn vec8(&mut self) -> Result<&'a [u8], DecodeError> {
        let n = usize::from(self.u8()?);
        self.take(n)
    }

    /// Read a vector with a two-byte length.
    pub(crate) fn vec16(&mut self) -> Result<&'a [u8], DecodeError> {
        let n = usize::from(self.u16()?);
        self.take(n)
    }

    /// Read a vector with a three-byte length.
    pub(crate) fn vec24(&mut self) -> Result<&'a [u8], DecodeError> {
        let n = self.u24()?;
        self.take(n)
    }

    /// Succeed only if everything was read.
    pub(crate) fn finish(&self) -> Result<(), DecodeError> {
        if self.data.is_empty() {
            Ok(())
        } else {
            Err(DecodeError(format!(
                "{} has {} unexpected bytes at the end",
                self.what,
                self.data.len()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let mut out = Vec::new();
        put_u8(&mut out, 7);
        put_u16(&mut out, 0x0102);
        put_u24(&mut out, 0x030405);
        put_vec8(&mut out, b"ab");
        put_vec16(&mut out, b"cde");
        put_vec24(&mut out, b"f");
        assert_eq!(
            out,
            [
                7, 1, 2, 3, 4, 5, 2, b'a', b'b', 0, 3, b'c', b'd', b'e', 0, 0, 1, b'f'
            ]
        );
        let mut r = Reader::new(&out, "test");
        assert_eq!(r.u8().unwrap(), 7);
        assert_eq!(r.u16().unwrap(), 0x0102);
        assert_eq!(r.u24().unwrap(), 0x030405);
        assert_eq!(r.vec8().unwrap(), b"ab");
        assert_eq!(r.vec16().unwrap(), b"cde");
        assert_eq!(r.vec24().unwrap(), b"f");
        r.finish().unwrap();
    }

    #[test]
    fn short_and_long_input_are_errors() {
        let mut r = Reader::new(&[5, 1, 2], "test");
        assert!(r.vec8().is_err());
        let r = Reader::new(&[1], "test");
        assert!(r.finish().is_err());
    }
}
