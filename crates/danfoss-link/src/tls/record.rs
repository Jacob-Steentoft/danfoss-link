//! The record layer (RFC 5246, section 6): cutting the byte stream into records, checking
//! their headers and sizes, decrypting them, and writing records out.
//!
//! This is the one place that touches the underlying stream. It knows nothing about what the
//! handshake means; it hands up whole records and, for the handshake, whole handshake messages
//! (several messages in one record and one message over several records both work).

use super::{
    crypto::{RecordCipher, RecordCryptoError},
    error::{AlertDescription, AlertLevel, TlsError},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(crate) const CT_CHANGE_CIPHER_SPEC: u8 = 20;
pub(crate) const CT_ALERT: u8 = 21;
pub(crate) const CT_HANDSHAKE: u8 = 22;
pub(crate) const CT_APPLICATION_DATA: u8 = 23;
const CT_HEARTBEAT: u8 = 24;

/// The most plaintext one record may carry (RFC 5246, section 6.2.1).
pub(crate) const MAX_PLAINTEXT: usize = 16384;
/// The most ciphertext one record may carry: the plaintext plus up to 2048 bytes of overhead
/// (section 6.2.3). Our AES-GCM adds 24, so anything near this is already odd.
const MAX_CIPHERTEXT: usize = MAX_PLAINTEXT + 2048;
/// The longest handshake message we will buffer. Real ones are about a kilobyte; the limit
/// only keeps a hostile peer from making us collect 16 MB.
const MAX_HANDSHAKE_MESSAGE: usize = 64 * 1024;

/// A record after decryption.
pub(crate) struct Record {
    pub content_type: u8,
    pub data: Vec<u8>,
}

/// What an alert record means.
pub(crate) enum AlertEvent {
    /// The peer is done sending (warning, `close_notify`).
    CloseNotify,
    /// Anything else, already turned into the error to return.
    Error(TlsError),
}

/// Read an alert record's two bytes. Fatal alerts, warnings other than `close_notify` and
/// malformed alerts all become errors.
pub(crate) fn interpret_alert(data: &[u8]) -> AlertEvent {
    let [level, description] = *data else {
        return AlertEvent::Error(TlsError::protocol(
            AlertDescription::DECODE_ERROR,
            format!(
                "an alert record must be 2 bytes long, this one is {}",
                data.len()
            ),
        ));
    };
    let description = AlertDescription(description);
    match AlertLevel::from_u8(level) {
        AlertLevel::Warning if description == AlertDescription::CLOSE_NOTIFY => {
            AlertEvent::CloseNotify
        }
        // A warning that is not close_notify: we do not continue after it, because nothing in
        // this protocol is optional enough to survive one.
        level @ (AlertLevel::Warning | AlertLevel::Fatal) => {
            AlertEvent::Error(TlsError::AlertReceived { level, description })
        }
        AlertLevel::Unknown(v) => AlertEvent::Error(TlsError::protocol(
            AlertDescription::ILLEGAL_PARAMETER,
            format!("an alert with the undefined level {v} ({description})"),
        )),
    }
}

/// The stream, the records read off it so far, and the keys of the current epoch.
pub(crate) struct Connection<S> {
    io: S,
    /// Bytes read from the stream that do not yet make a whole record.
    inbuf: Vec<u8>,
    /// Handshake bytes received but not yet handed out as a whole message.
    hs_pending: Vec<u8>,
    reader: Option<RecordCipher>,
    writer: Option<RecordCipher>,
    /// No record has arrived yet: the first one may carry an older record version.
    first_record: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Connection<S> {
    /// `already_read` are bytes the caller took off the stream before handing it over.
    pub(crate) fn new(io: S, already_read: Vec<u8>) -> Self {
        Self {
            io,
            inbuf: already_read,
            hs_pending: Vec::new(),
            reader: None,
            writer: None,
            first_record: true,
        }
    }

    /// From now on, records we read are decrypted with `cipher`.
    pub(crate) fn start_reading_encrypted(&mut self, cipher: RecordCipher) {
        self.reader = Some(cipher);
    }

    /// From now on, records we write are encrypted with `cipher`.
    pub(crate) fn start_writing_encrypted(&mut self, cipher: RecordCipher) {
        self.writer = Some(cipher);
    }

    /// Jump the write sequence number (tests of the wrap-around rule only).
    #[cfg(test)]
    pub(crate) fn set_write_seq(&mut self, seq: u64) {
        if let Some(w) = &mut self.writer {
            w.set_seq(seq);
        }
    }

    /// Jump the read sequence number (tests of the wrap-around rule only).
    #[cfg(test)]
    pub(crate) fn set_read_seq(&mut self, seq: u64) {
        if let Some(r) = &mut self.reader {
            r.set_seq(seq);
        }
    }

    // ---------------------------------------------------------------- reading

    /// Read from the stream until `inbuf` holds at least `n` bytes. End of stream here means
    /// the connection was cut: [`TlsError::Truncated`].
    async fn fill(&mut self, n: usize) -> Result<(), TlsError> {
        while self.inbuf.len() < n {
            self.inbuf.reserve(MAX_CIPHERTEXT + 5);
            if self.io.read_buf(&mut self.inbuf).await? == 0 {
                return Err(TlsError::Truncated);
            }
        }
        Ok(())
    }

    /// Read, check and decrypt the next record.
    pub(crate) async fn read_record(&mut self) -> Result<Record, TlsError> {
        self.fill(5).await?;
        let content_type = self.inbuf[0];
        let version = u16::from_be_bytes([self.inbuf[1], self.inbuf[2]]);
        let length = usize::from(u16::from_be_bytes([self.inbuf[3], self.inbuf[4]]));

        match content_type {
            CT_CHANGE_CIPHER_SPEC | CT_ALERT | CT_HANDSHAKE | CT_APPLICATION_DATA => {}
            CT_HEARTBEAT => {
                return Err(TlsError::protocol(
                    AlertDescription::UNEXPECTED_MESSAGE,
                    "the peer sent a heartbeat record; this client never answers heartbeats",
                ));
            }
            other => {
                return Err(TlsError::protocol(
                    AlertDescription::UNEXPECTED_MESSAGE,
                    format!("a record of unknown type {other}"),
                ));
            }
        }
        // The very first record from the server (ServerHello or an alert) may still carry the
        // version of the ClientHello record (0x0301); every later record must say 0x0303.
        let version_ok =
            version == 0x0303 || (self.first_record && (0x0301..=0x0302).contains(&version));
        if !version_ok {
            return Err(TlsError::protocol(
                AlertDescription::PROTOCOL_VERSION,
                format!("a record with version 0x{version:04X}, expected 0x0303"),
            ));
        }
        let limit = if self.reader.is_some() {
            MAX_CIPHERTEXT
        } else {
            MAX_PLAINTEXT
        };
        if length > limit {
            return Err(TlsError::protocol(
                AlertDescription::RECORD_OVERFLOW,
                format!("a record of {length} bytes, more than the {limit} allowed"),
            ));
        }
        self.fill(5 + length).await?;
        let fragment: Vec<u8> = self.inbuf[5..5 + length].to_vec();
        self.inbuf.drain(..5 + length);
        self.first_record = false;

        let data = match &mut self.reader {
            None => fragment,
            Some(cipher) => cipher.open(content_type, &fragment).map_err(|e| match e {
                RecordCryptoError::BadTag => TlsError::DecryptFailed,
                RecordCryptoError::TooShort => TlsError::protocol(
                    AlertDescription::DECODE_ERROR,
                    "an encrypted record is shorter than its nonce and tag",
                ),
                RecordCryptoError::SequenceExhausted => TlsError::protocol(
                    AlertDescription::INTERNAL_ERROR,
                    "the read sequence number is used up",
                ),
            })?,
        };
        if data.len() > MAX_PLAINTEXT {
            return Err(TlsError::protocol(
                AlertDescription::RECORD_OVERFLOW,
                format!(
                    "a record with {} bytes of plaintext, more than {MAX_PLAINTEXT}",
                    data.len()
                ),
            ));
        }
        if data.is_empty() && content_type != CT_APPLICATION_DATA {
            return Err(TlsError::protocol(
                AlertDescription::DECODE_ERROR,
                "an empty record of a type that must not be empty",
            ));
        }
        Ok(Record { content_type, data })
    }

    /// The next whole handshake message (header included), collecting fragments and splitting
    /// coalesced messages. An alert, a ChangeCipherSpec or application data in between is an
    /// error.
    pub(crate) async fn next_handshake_message(&mut self) -> Result<Vec<u8>, TlsError> {
        loop {
            if self.hs_pending.len() >= 4 {
                let len = usize::from(self.hs_pending[1]) << 16
                    | usize::from(self.hs_pending[2]) << 8
                    | usize::from(self.hs_pending[3]);
                if len > MAX_HANDSHAKE_MESSAGE {
                    return Err(TlsError::protocol(
                        AlertDescription::RECORD_OVERFLOW,
                        format!("a handshake message of {len} bytes is too large"),
                    ));
                }
                if self.hs_pending.len() >= 4 + len {
                    return Ok(self.hs_pending.drain(..4 + len).collect());
                }
            }
            let record = self.read_record().await?;
            match record.content_type {
                CT_HANDSHAKE => self.hs_pending.extend_from_slice(&record.data),
                CT_ALERT => return Err(alert_in_handshake(&record.data)),
                CT_CHANGE_CIPHER_SPEC => {
                    return Err(TlsError::protocol(
                        AlertDescription::UNEXPECTED_MESSAGE,
                        "a ChangeCipherSpec arrived in the middle of the handshake messages",
                    ));
                }
                _ => {
                    return Err(TlsError::protocol(
                        AlertDescription::UNEXPECTED_MESSAGE,
                        "application data arrived during the handshake",
                    ));
                }
            }
        }
    }

    /// Wait for the peer's ChangeCipherSpec. No handshake bytes may be left over before it.
    pub(crate) async fn read_change_cipher_spec(&mut self) -> Result<(), TlsError> {
        if !self.hs_pending.is_empty() {
            return Err(TlsError::protocol(
                AlertDescription::UNEXPECTED_MESSAGE,
                "handshake data was left over when the ChangeCipherSpec was due",
            ));
        }
        let record = self.read_record().await?;
        match record.content_type {
            CT_CHANGE_CIPHER_SPEC if record.data == [1] => Ok(()),
            CT_CHANGE_CIPHER_SPEC => Err(TlsError::protocol(
                AlertDescription::ILLEGAL_PARAMETER,
                "the ChangeCipherSpec message is not the single byte 1",
            )),
            CT_ALERT => Err(alert_in_handshake(&record.data)),
            other => Err(TlsError::protocol(
                AlertDescription::UNEXPECTED_MESSAGE,
                format!("a record of type {other} arrived where the ChangeCipherSpec was due"),
            )),
        }
    }

    /// Bytes of handshake data not yet used (must be none once the handshake is over).
    pub(crate) fn handshake_bytes_pending(&self) -> usize {
        self.hs_pending.len()
    }

    // ---------------------------------------------------------------- writing

    /// Build the bytes of one record (encrypting if a write cipher is active).
    fn encode_record(
        &mut self,
        content_type: u8,
        version: u16,
        data: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), TlsError> {
        debug_assert!(data.len() <= MAX_PLAINTEXT);
        let fragment = match &mut self.writer {
            None => data.to_vec(),
            Some(cipher) => cipher.seal(content_type, data).map_err(|_| {
                TlsError::protocol(
                    AlertDescription::INTERNAL_ERROR,
                    "the write sequence number is used up; a new connection is needed",
                )
            })?,
        };
        out.push(content_type);
        out.extend_from_slice(&version.to_be_bytes());
        out.extend_from_slice(
            &u16::try_from(fragment.len())
                .expect("a record fits 16 bits")
                .to_be_bytes(),
        );
        out.extend_from_slice(&fragment);
        Ok(())
    }

    /// Send one record (`data` at most 16384 bytes).
    pub(crate) async fn send_record(
        &mut self,
        content_type: u8,
        version: u16,
        data: &[u8],
    ) -> Result<(), TlsError> {
        let mut out = Vec::new();
        self.encode_record(content_type, version, data, &mut out)?;
        self.io.write_all(&out).await?;
        Ok(())
    }

    /// Send `data` as application data, cut into records of at most 16384 bytes, in one write.
    pub(crate) async fn send_application_data(&mut self, data: &[u8]) -> Result<(), TlsError> {
        let mut out = Vec::with_capacity(data.len() + data.len() / MAX_PLAINTEXT * 29 + 29);
        for chunk in data.chunks(MAX_PLAINTEXT) {
            self.encode_record(CT_APPLICATION_DATA, 0x0303, chunk, &mut out)?;
        }
        self.io.write_all(&out).await?;
        Ok(())
    }

    /// Send an alert record.
    pub(crate) async fn send_alert(
        &mut self,
        level: AlertLevel,
        description: AlertDescription,
    ) -> Result<(), TlsError> {
        self.send_record(CT_ALERT, 0x0303, &[level.to_u8(), description.0])
            .await
    }

    pub(crate) async fn flush(&mut self) -> Result<(), TlsError> {
        self.io.flush().await?;
        Ok(())
    }

    /// Close the writing half of the stream underneath.
    pub(crate) async fn shutdown_io(&mut self) -> Result<(), TlsError> {
        self.io.shutdown().await?;
        Ok(())
    }
}

/// An alert that arrived while a handshake message was expected: close_notify here is an error
/// too (the handshake did not finish).
fn alert_in_handshake(data: &[u8]) -> TlsError {
    match interpret_alert(data) {
        AlertEvent::CloseNotify => TlsError::AlertReceived {
            level: AlertLevel::Warning,
            description: AlertDescription::CLOSE_NOTIFY,
        },
        AlertEvent::Error(e) => e,
    }
}
