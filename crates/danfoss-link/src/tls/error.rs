//! What can go wrong with a TLS connection, and the alerts (RFC 5246, section 7.2) that go
//! with it.

use core::fmt;

/// The level byte of an alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertLevel {
    /// Level 1: advice, the connection may continue (only `close_notify` is accepted here).
    Warning,
    /// Level 2: the connection is over.
    Fatal,
    /// Any other value (which is itself a protocol violation).
    Unknown(u8),
}

impl AlertLevel {
    pub(crate) fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Warning,
            2 => Self::Fatal,
            other => Self::Unknown(other),
        }
    }

    pub(crate) fn to_u8(self) -> u8 {
        match self {
            Self::Warning => 1,
            Self::Fatal => 2,
            Self::Unknown(v) => v,
        }
    }
}

impl fmt::Display for AlertLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Warning => f.write_str("warning"),
            Self::Fatal => f.write_str("fatal"),
            Self::Unknown(v) => write!(f, "unknown level {v}"),
        }
    }
}

/// The description byte of an alert. The values are the IANA registry's; the associated
/// constants cover the ones this crate sends or expects, and [`name`](Self::name) knows the
/// others that are common in practice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlertDescription(pub u8);

impl AlertDescription {
    pub const CLOSE_NOTIFY: Self = Self(0);
    pub const UNEXPECTED_MESSAGE: Self = Self(10);
    pub const BAD_RECORD_MAC: Self = Self(20);
    pub const RECORD_OVERFLOW: Self = Self(22);
    pub const HANDSHAKE_FAILURE: Self = Self(40);
    pub const BAD_CERTIFICATE: Self = Self(42);
    pub const ILLEGAL_PARAMETER: Self = Self(47);
    pub const DECODE_ERROR: Self = Self(50);
    pub const DECRYPT_ERROR: Self = Self(51);
    pub const PROTOCOL_VERSION: Self = Self(70);
    pub const INTERNAL_ERROR: Self = Self(80);
    pub const NO_RENEGOTIATION: Self = Self(100);
    pub const UNSUPPORTED_EXTENSION: Self = Self(110);

    /// The registry name, or `"unknown"`.
    pub fn name(self) -> &'static str {
        match self.0 {
            0 => "close_notify",
            10 => "unexpected_message",
            20 => "bad_record_mac",
            21 => "decryption_failed_RESERVED",
            22 => "record_overflow",
            30 => "decompression_failure",
            40 => "handshake_failure",
            41 => "no_certificate_RESERVED",
            42 => "bad_certificate",
            43 => "unsupported_certificate",
            44 => "certificate_revoked",
            45 => "certificate_expired",
            46 => "certificate_unknown",
            47 => "illegal_parameter",
            48 => "unknown_ca",
            49 => "access_denied",
            50 => "decode_error",
            51 => "decrypt_error",
            60 => "export_restriction_RESERVED",
            70 => "protocol_version",
            71 => "insufficient_security",
            80 => "internal_error",
            86 => "inappropriate_fallback",
            90 => "user_canceled",
            100 => "no_renegotiation",
            110 => "unsupported_extension",
            _ => "unknown",
        }
    }
}

impl fmt::Display for AlertDescription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.name(), self.0)
    }
}

/// Everything that can end a TLS connection or stop a handshake.
#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    /// The network (or the stream underneath) failed.
    #[error("network error: {0}")]
    Io(#[from] std::io::Error),

    /// The other side sent an alert. Fatal alerts end the connection; so does a warning other
    /// than `close_notify`, which this client does not accept.
    #[error("the peer sent a {level} alert: {description}")]
    AlertReceived {
        level: AlertLevel,
        description: AlertDescription,
    },

    /// The other side broke the rules of TLS (or of this protocol's narrow use of it). `message`
    /// says exactly what was wrong; `alert` is the fatal alert this client sent in answer.
    #[error("TLS protocol violation: {message}")]
    Protocol {
        alert: AlertDescription,
        message: String,
    },

    /// The server's certificate is not the pinned one. `presented_spki_sha256` is the SHA-256
    /// of the public key info it presented, in lowercase hex, for the log.
    #[error(
        "the server is not the pinned one (its public key info has SHA-256 {presented_spki_sha256})"
    )]
    PeerNotPinned { presented_spki_sha256: String },

    /// A signature that must verify did not (the ServerKeyExchange signature); the text says
    /// which and why.
    #[error("bad signature: {0}")]
    BadSignature(String),

    /// The server's Finished message did not carry the value we computed: the handshake was
    /// tampered with, or the two sides disagree about the keys.
    #[error(
        "the server's Finished message is wrong (the handshake was tampered with or the keys differ)"
    )]
    BadFinished,

    /// A record failed its authentication check. Never retried: the connection is over.
    #[error("a record could not be decrypted (bad authentication tag)")]
    DecryptFailed,

    /// The connection ended without the peer's `close_notify`: the data may have been cut
    /// short by someone in between.
    #[error("the connection ended without a close_notify (possible truncation)")]
    Truncated,

    /// The configuration cannot be used.
    #[error("invalid TLS configuration: {0}")]
    Config(String),

    /// The connection has already failed or been closed on our side.
    #[error("the TLS connection is closed")]
    Closed,
}

impl TlsError {
    /// A protocol violation with the alert we answer it with.
    pub(crate) fn protocol(alert: AlertDescription, message: impl Into<String>) -> Self {
        Self::Protocol {
            alert,
            message: message.into(),
        }
    }

    /// The fatal alert to send to the peer before closing, if any. Nothing is sent after an
    /// alert from the peer, a transport failure or a truncation (there is nobody to tell).
    pub(crate) fn alert_to_send(&self) -> Option<AlertDescription> {
        match self {
            Self::Protocol { alert, .. } => Some(*alert),
            Self::PeerNotPinned { .. } => Some(AlertDescription::BAD_CERTIFICATE),
            Self::BadSignature(_) | Self::BadFinished => Some(AlertDescription::DECRYPT_ERROR),
            Self::DecryptFailed => Some(AlertDescription::BAD_RECORD_MAC),
            Self::Io(_)
            | Self::AlertReceived { .. }
            | Self::Truncated
            | Self::Config(_)
            | Self::Closed => None,
        }
    }
}

impl From<crate::tls::wire::DecodeError> for TlsError {
    fn from(e: crate::tls::wire::DecodeError) -> Self {
        Self::protocol(AlertDescription::DECODE_ERROR, e.0)
    }
}
