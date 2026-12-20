//! A Danfoss Link client in pure Rust: the elliptic curve brainpoolP320r1 ([`curve`]), the keys and
//! certificates ([`cert`]), a TLS 1.2 client for them ([`tls`]), the wire formats ([`proto`]), the
//! vendor's relay ([`relay`]), pairing with a controller ([`pairing`]), the credentials file
//! ([`credentials`]), the client that lists rooms and sets a room's target ([`client`]) and the typed,
//! tolerant reads of everything else the controller shows ([`model`]: system, status, modes,
//! alarms, zones, settings, schedules, and a one-call poll, [`Client::overview`]) and every write
//! the controller is known to take, typed, checked and dry-runnable ([`control`]).
//!
//! Everything is pure Rust (RustCrypto building blocks); there is no C code and no OpenSSL. The
//! protocol knowledge comes from `Ole-JH/ha-danfoss-link`; see `NOTICE.md`. How the relay and the
//! controller behave on the wire, what each endpoint answers and which writes the controller
//! accepts is described in `docs/protocol.md` in the repository.
//!
//! In comments, `client.py`, `pairing.py`, `coordinator.py`, `cc_time.py`, `tls.py`, `tests/*.py`,
//! `spec` (its `docs/connection-spec.md`) and `reference protocol.md` (its `docs/protocol.md`) name
//! files of Ole-JH/ha-danfoss-link, not of this repo.
//!
//! The client reaches the controller only through the vendor's relay on the internet, and needs
//! no other service. With the `testing` feature, the `testing` module provides a fake relay and
//! controller (`FakeGrid`) on 127.0.0.1 for tests.
//!
//! # What this client guarantees
//!
//! * **Who the controller is.** Every tunnel outside pairing is pinned to the stored
//!   `SubjectPublicKeyInfo`, and the certificate's key identifier must be the stored peer ID; either
//!   failing is [`Error::WrongController`] and nothing is sent. The relay and the router are not
//!   trusted (their TLS is accepted as is); they only decide *where* the client connects, so a
//!   router address from the relay may name any host and port: the client connects there, sends
//!   the routing token and a TLS hello (nothing secret), and stops at the pin. During pairing the
//!   controller's key is learnt and authenticated by PACE (a wrong password, or a peer that only
//!   repeats the client's messages back, fails).
//! * **Writes.** The only bytes that change the controller are the requests of [`control::Write`]
//!   (sent by [`Client::apply`] and, for one room's target, [`Client::set_room_setpoint`]), the
//!   pairing messages and the relay whitelist. `read_only` refuses everything but a body-less `GET` in
//!   [`Client::request`] itself. A write is never sent twice: after its bytes are handed to the
//!   tunnel a failure is [`Error::OutcomeUnknown`].

#![forbid(unsafe_code)]

pub mod cert;
pub mod client;
pub mod control;
pub mod credentials;
pub mod curve;
pub mod diag;
pub mod error;
pub mod model;
pub mod pairing;
pub mod proto;
pub mod relay;
pub mod shape;
pub mod survey;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod tls;
pub mod wire_record;

pub use client::{Client, ClientOptions, RawAnswer, Room};
pub use credentials::{Credentials, PeerId};
pub use error::Error;
pub use relay::{RelayOptions, Timeouts};
pub use wire_record::WireRecorder;
