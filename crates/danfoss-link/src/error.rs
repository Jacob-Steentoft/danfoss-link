//! The errors of the connection to the controller, each saying in one sentence what happened.
//!
//! They are separate cases: "the controller is not on the relay right now" is
//! something to retry in a minute, "the controller presented another key" is something to stop and
//! look at, and "the relay is unreachable" says nothing about the controller at all.

use serde_json::Value;

/// What can go wrong when talking to the controller through the relay.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// None of the relay's addresses could be reached (or their TLS handshake failed). The text
    /// lists what happened at each address.
    #[error("the relay could not be reached: {0}")]
    RelayUnreachable(String),

    /// The relay answered but would not serve us: it ended the session, or said "server error".
    #[error("the relay refused us: {0}")]
    RelayRefused(String),

    /// The relay is fine, but the controller is not connected to it right now (it is offline, or
    /// it does not know us). Trying again later may work.
    #[error("the controller is not on the relay right now ({0})")]
    PeerNotAvailable(String),

    /// The router did not connect us to the controller. `code` is the router's error number (4
    /// means the controller did not pick up the call).
    #[error("the router did not connect us to the controller: {text}")]
    Routing { code: Option<u64>, text: String },

    /// Opening the tunnel failed for another reason (the router was unreachable, the TLS
    /// handshake with the controller failed).
    #[error("the tunnel to the controller could not be opened: {0}")]
    Tunnel(String),

    /// Something at the other end presented another public key (or key identifier) than the
    /// controller we paired with. We stop at once: this is never retried.
    #[error("the controller presented another key than the one we paired with: {0}")]
    WrongController(String),

    /// The controller answered, but with an error status.
    #[error("{method} {uri} failed with status {status}")]
    Request {
        method: String,
        uri: String,
        status: i64,
        /// The body of the answer, if it had one.
        content: Option<Value>,
    },

    /// The other side sent something that does not fit the protocol (the text says what).
    #[error("unexpected answer: {0}")]
    Protocol(String),

    /// The connection broke while we were using it.
    #[error("the connection was lost: {0}")]
    ConnectionLost(String),

    /// A step took longer than its time limit.
    #[error("timed out {0}")]
    Timeout(&'static str),

    /// The client is read-only, so nothing was sent.
    #[error("this client is read-only; nothing was sent")]
    ReadOnly,

    /// A value that must not be sent.
    #[error("not sent: {0}")]
    InvalidValue(String),

    /// A request that changes something was written to the tunnel, and then the tunnel failed
    /// or the answer was unusable: **it may or may not have been carried out**. It is never
    /// repeated automatically; read the state back before deciding what to do. (Of the other
    /// errors of a write, `Request` means the controller answered and refused it, and every one
    /// else, `ReadOnly` and `InvalidValue` included, means nothing was sent.)
    #[error(
        "the outcome is unknown: the request was sent but the answer did not come back properly ({0})"
    )]
    OutcomeUnknown(String),
}

impl Error {
    /// Is this the kind of failure that a dead tunnel causes, so that one fresh tunnel is worth a
    /// try? (The Python retries on `OSError`, `CannotConnect` and `ValueError`: the same set.)
    pub(crate) fn is_tunnel_failure(&self) -> bool {
        matches!(
            self,
            Self::ConnectionLost(_) | Self::Timeout(_) | Self::Protocol(_)
        )
    }
}

impl From<crate::proto::ProtoError> for Error {
    fn from(e: crate::proto::ProtoError) -> Self {
        Self::Protocol(e.0)
    }
}
