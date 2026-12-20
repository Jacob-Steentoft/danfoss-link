//! The wire formats of the Danfoss Link network, all of them small and all of them written by
//! hand (no protobuf library, no code generator).
//!
//! There are four layers, from the outside in:
//!
//! * [`pb`]: the little bit of protobuf the vendor's relay and the controller speak: whole
//!   numbers, byte strings and a fixed 32-bit number. Reading is forgiving (fields we do not know
//!   are skipped) but every length is checked, and nothing is read recursively.
//! * [`frame`]: how a message is cut out of a byte stream: `[u16 big-endian length][u8 tag][protobuf]`
//!   on the relay and during pairing, and `[u16 length][JSON]` inside the tunnel to the controller.
//! * [`control`], [`routing`], [`pairing`]: the messages themselves, for the control connection to
//!   the relay, for the plain hop to the router, and for the pairing exchange inside the tunnel.
//! * [`tunnel`]: the JSON envelope that carries the controller's REST interface.
//!
//! The field numbers, types and order are those of `custom_components/danfoss_link/api/client.py`,
//! `pairing.py` and `protobuf.py` of the reference integration (see `NOTICE.md`). Each encoder
//! says which Python line it follows, and the tests compare against bytes worked out by hand
//! from those lines.

pub mod control;
pub mod frame;
pub mod pairing;
pub mod pb;
pub mod routing;
pub mod tunnel;

/// Something received did not have the shape the protocol says. The text says what.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ProtoError(pub String);

impl ProtoError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}
