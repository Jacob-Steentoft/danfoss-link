//! [`TlsStream`]: the connected stream, after the handshake.

use super::{
    Negotiated, Profile, TlsConfig,
    error::{AlertDescription, AlertLevel, TlsError},
    handshake,
    record::{
        AlertEvent, CT_ALERT, CT_APPLICATION_DATA, CT_CHANGE_CIPHER_SPEC, CT_HANDSHAKE, Connection,
        interpret_alert,
    },
};
use crate::cert::PeerCertificate;
use tokio::io::{AsyncRead, AsyncWrite};

/// Where the connection stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Open,
    /// The peer sent `close_notify`: reads give end of stream.
    PeerClosed,
    /// An error ended the connection.
    Failed,
}

/// A TLS 1.2 connection over any stream. Create it with [`TlsStream::connect`].
///
/// Reading and writing take `&mut self`, so one task uses it at a time. `read` can be dropped
/// (cancelled) safely, a half-finished `write_all` cannot: the connection must then be
/// dropped.
///
/// Dropping the stream without [`shutdown`](Self::shutdown) closes it without `close_notify`,
/// which the other side sees as a truncation.
pub struct TlsStream<S> {
    conn: Connection<S>,
    peer_certificate: PeerCertificate,
    negotiated: Negotiated,
    /// Decrypted application data not yet read.
    pending: Vec<u8>,
    pending_pos: usize,
    state: State,
    /// We have sent our `close_notify`.
    write_closed: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin> TlsStream<S> {
    /// Run the TLS handshake over `stream`. On failure a fatal alert is sent where the
    /// connection allows it, and the error says what was wrong.
    pub async fn connect(stream: S, mut config: TlsConfig) -> Result<Self, TlsError> {
        if let Some(name) = &config.server_name
            && (name.is_empty() || name.len() > 255)
        {
            return Err(TlsError::Config(
                "the server name must be 1 to 255 bytes long".into(),
            ));
        }
        if config.profile == Profile::App {
            // The app hello has no server name extension.
            config.server_name = None;
        }
        let mut conn = Connection::new(stream, std::mem::take(&mut config.initial_data));
        match handshake::run(&mut conn, &mut config).await {
            Ok(done) => Ok(Self {
                conn,
                peer_certificate: done.peer_certificate,
                negotiated: done.negotiated,
                pending: Vec::new(),
                pending_pos: 0,
                state: State::Open,
                write_closed: false,
            }),
            Err(e) => {
                send_fatal_alert(&mut conn, &e).await;
                Err(e)
            }
        }
    }

    /// The certificate the server presented (already checked against the [`PeerPolicy`](super::PeerPolicy)
    /// and used to verify the key exchange).
    pub fn peer_certificate(&self) -> &PeerCertificate {
        &self.peer_certificate
    }

    /// What was agreed in the handshake.
    pub fn negotiated(&self) -> Negotiated {
        self.negotiated
    }

    /// Read decrypted data into `buf`. Returns the number of bytes, at least 1 unless `buf`
    /// is empty, or 0 when the peer closed the connection cleanly with `close_notify`. A
    /// connection that ends without it is [`TlsError::Truncated`].
    pub async fn read(&mut self, buf: &mut [u8]) -> Result<usize, TlsError> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.pending_pos < self.pending.len() {
                let n = buf.len().min(self.pending.len() - self.pending_pos);
                buf[..n].copy_from_slice(&self.pending[self.pending_pos..self.pending_pos + n]);
                self.pending_pos += n;
                return Ok(n);
            }
            match self.state {
                State::PeerClosed => return Ok(0),
                State::Failed => return Err(TlsError::Closed),
                State::Open => {}
            }
            if let Err(e) = self.next_application_data().await {
                return Err(self.fail(e).await);
            }
        }
    }

    /// Read exactly `buf.len()` bytes. A clean close before that is [`TlsError::Truncated`]:
    /// the data the caller expected is missing.
    pub async fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), TlsError> {
        let mut filled = 0;
        while filled < buf.len() {
            let n = self.read(&mut buf[filled..]).await?;
            if n == 0 {
                return Err(TlsError::Truncated);
            }
            filled += n;
        }
        Ok(())
    }

    /// Write all of `data` (as records of at most 16384 bytes, in one write to the stream).
    pub async fn write_all(&mut self, data: &[u8]) -> Result<(), TlsError> {
        if self.state == State::Failed || self.write_closed {
            return Err(TlsError::Closed);
        }
        match self.conn.send_application_data(data).await {
            Ok(()) => Ok(()),
            Err(e) => Err(self.fail(e).await),
        }
    }

    /// Flush the stream underneath.
    pub async fn flush(&mut self) -> Result<(), TlsError> {
        if self.state == State::Failed {
            return Err(TlsError::Closed);
        }
        match self.conn.flush().await {
            Ok(()) => Ok(()),
            // A stream that cannot be flushed is broken: no further use.
            Err(e) => {
                self.state = State::Failed;
                Err(e)
            }
        }
    }

    /// Say goodbye: send `close_notify` and close the writing half of the stream. Reading can
    /// continue until the peer's own `close_notify` arrives. Calling it twice does nothing.
    pub async fn shutdown(&mut self) -> Result<(), TlsError> {
        if self.write_closed || self.state == State::Failed {
            return Ok(());
        }
        self.write_closed = true;
        let result = async {
            self.conn
                .send_alert(AlertLevel::Warning, AlertDescription::CLOSE_NOTIFY)
                .await?;
            self.conn.flush().await?;
            self.conn.shutdown_io().await
        }
        .await;
        if result.is_err() {
            // The goodbye did not go out: the stream underneath is broken.
            self.state = State::Failed;
        }
        result
    }

    /// Mark the connection dead, tell the peer why if we can, and hand the error back.
    async fn fail(&mut self, error: TlsError) -> TlsError {
        self.state = State::Failed;
        send_fatal_alert(&mut self.conn, &error).await;
        error
    }

    /// Read records until one carries application data (or the peer closes).
    async fn next_application_data(&mut self) -> Result<(), TlsError> {
        let record = self.conn.read_record().await?;
        match record.content_type {
            CT_APPLICATION_DATA => {
                self.pending = record.data;
                self.pending_pos = 0;
            }
            CT_ALERT => match interpret_alert(&record.data) {
                AlertEvent::CloseNotify => self.state = State::PeerClosed,
                AlertEvent::Error(e) => return Err(e),
            },
            CT_HANDSHAKE => self.handle_post_handshake_message(&record.data).await?,
            CT_CHANGE_CIPHER_SPEC => {
                return Err(TlsError::protocol(
                    AlertDescription::UNEXPECTED_MESSAGE,
                    "a ChangeCipherSpec arrived after the handshake",
                ));
            }
            other => {
                return Err(TlsError::protocol(
                    AlertDescription::UNEXPECTED_MESSAGE,
                    format!("a record of type {other} arrived in the data phase"),
                ));
            }
        }
        Ok(())
    }

    /// Renegotiation is not supported. A HelloRequest (the server asking for one) is answered
    /// with a `no_renegotiation` warning and ignored, as RFC 5246 section 7.2.2 describes; it
    /// must arrive whole in a record of its own. Any other handshake message (a NewSessionTicket
    /// we never asked for, say) is an error.
    async fn handle_post_handshake_message(&mut self, data: &[u8]) -> Result<(), TlsError> {
        if data == [0, 0, 0, 0] {
            return self
                .conn
                .send_alert(AlertLevel::Warning, AlertDescription::NO_RENEGOTIATION)
                .await;
        }
        Err(TlsError::protocol(
            AlertDescription::UNEXPECTED_MESSAGE,
            format!(
                "a handshake message (type {}) arrived after the handshake; only a HelloRequest is tolerated",
                data.first().copied().unwrap_or(0)
            ),
        ))
    }
}

/// Best effort: tell the peer why we are closing. Errors are ignored; there is nothing more to
/// do about a connection that is already broken.
async fn send_fatal_alert<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<S>,
    error: &TlsError,
) {
    if let Some(description) = error.alert_to_send() {
        let _ = conn.send_alert(AlertLevel::Fatal, description).await;
        let _ = conn.flush().await;
    }
}

#[cfg(test)]
impl<S: AsyncRead + AsyncWrite + Unpin> TlsStream<S> {
    pub(crate) fn conn_mut(&mut self) -> &mut Connection<S> {
        &mut self.conn
    }
}
