//! The client: reading the controller's rooms and setting a room's temperature, through the
//! vendor's relay.
//!
//! ```text
//!   Client ──► relay (control connection, kept up by a small task)
//!          ──► router ══ tunnel (TLS, pinned to the controller's key) ══► controller's REST interface
//! ```
//!
//! Translated from `DanfossLinkClient` in `client.py` of the reference integration (see
//! `NOTICE.md`) and `coordinator.py` for how rooms are read and a setpoint written.
//!
//! What it does for you:
//!
//! * **One tunnel, reused.** The first request opens the tunnel; later requests use it. A tunnel
//!   that has been idle for longer than [`ClientOptions::tunnel_idle_limit`] (50 s by default; the
//!   app closes an idle tunnel after 60 s, the controller after 150 to 200 s, spec 5) is not
//!   trusted: a fresh one is opened first.
//! * **One automatic retry, for reads only.** If the tunnel turns out to be dead (the connection
//!   breaks, the answer does not come, the answer is garbage), a new tunnel is opened and a `GET`
//!   is sent once more; then the error is returned. **A request that changes something is never
//!   sent twice**: once its bytes have been handed to the tunnel, any failure is reported as
//!   [`Error::OutcomeUnknown`] (the reference retries those too; this client does not, so the caller always knows whether a
//!   write may have happened). A dead tunnel is noticed *before* a request
//!   is written when the controller has already closed it, so this is rare.
//! * **The relay is kept up.** The control connection answers the relay's pings by itself, in a
//!   task that stops when the [`Client`] is dropped. If you ask for it
//!   ([`RelayOptions::client_ping`]), it also sends the app's own ping every 108 s; the
//!   reference does not, so by default it does not.
//! * **Nothing is trusted but the controller's key.** The tunnel is pinned to the public key
//!   stored in the [`Credentials`] at pairing, and the key identifier in its certificate must be
//!   the stored peer ID. If either differs the call fails with [`Error::WrongController`] and is
//!   never retried. The pin is checked when a tunnel is *opened*: a tunnel that is already open
//!   is trusted until it ends (idle for [`ClientOptions::tunnel_idle_limit`], or closed by
//!   either end), so a controller whose key changed is noticed at the next new tunnel, not in
//!   the middle of one. The same holds for the stand-in in [`testing`](crate::testing).
//! * **Read-only means read-only.** With [`ClientOptions::read_only`] set, [`Client::request`]
//!   itself refuses everything but a `GET` without a body, so it cannot be used to get round it.
//! * **Time limits** on every step ([`Timeouts`](crate::relay::Timeouts)), and everything stops if you drop the future.
//!
//! Requests take `&mut self`: one request at a time, as in the reference ("calls must not
//! overlap"). Share a client between tasks with a `tokio::sync::Mutex`.

use crate::credentials::Credentials;
use crate::error::Error;
use crate::proto::frame::FrameBuffer;
use crate::proto::tunnel;
use crate::relay::{self, Control, RelayOptions, Trust};
use crate::tls::TlsStream;
use crate::wire_record::WireStream;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::time::{Instant, timeout};

/// How many unrelated messages we skip while waiting for an answer (client.py:421).
const MAX_UNRELATED: usize = 50;

/// Setpoints the controller accepts when the room's own limits are not known (the app's
/// `minSetpoint` default is 6.0, `maxSetpoint` 35.0; this client uses 5 to 35).
pub const DEFAULT_MIN_SETPOINT: f64 = 5.0;
pub const DEFAULT_MAX_SETPOINT: f64 = 35.0;

/// Settings of a [`Client`].
#[derive(Debug, Clone)]
pub struct ClientOptions {
    /// The relay addresses, time limits and the optional ping.
    pub relay: RelayOptions,
    /// If set, [`Client::request`] (and so every write: [`Client::set_room_setpoint`],
    /// `Client::apply`) refuses everything but a `GET` without a body and sends nothing.
    pub read_only: bool,
    /// A tunnel idle for longer than this is replaced before the next request.
    pub tunnel_idle_limit: Duration,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            relay: RelayOptions::default(),
            read_only: false,
            tunnel_idle_limit: Duration::from_secs(50),
        }
    }
}

/// A room's current setpoint (`setpoint` in the room object).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Setpoint {
    pub temperature: Option<f64>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
}

/// How a room is regulated (`regulation` in the room object).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Regulation {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub at_home_setpoint: Option<f64>,
    pub away_setpoint: Option<f64>,
    pub manual_setpoint: Option<f64>,
}

/// One room, as `GET /api/rooms` lists it (reference protocol.md, "Room object"). Fields we do not
/// know are ignored; the whole object is kept in [`raw`](Self::raw).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Room {
    pub id: i64,
    #[serde(default)]
    pub name: String,
    /// The measured temperature; the controller sends `null` when there is no reading.
    pub ambient_temperature: Option<f64>,
    pub setpoint: Option<Setpoint>,
    pub min_setpoint: Option<f64>,
    pub max_setpoint: Option<f64>,
    pub regulation: Option<Regulation>,
    pub regulation_state: Option<String>,
    pub state: Option<String>,
    pub zone: Option<String>,
    /// The room's JSON exactly as the controller sent it.
    #[serde(skip)]
    pub raw: Value,
}

impl Room {
    /// The temperature the room is heating to now.
    pub fn setpoint_temperature(&self) -> Option<f64> {
        self.setpoint.as_ref().and_then(|s| s.temperature)
    }

    /// The setpoint is `Fixed`: during a pause it is, for every room.
    pub fn is_held_fixed(&self) -> bool {
        self.setpoint.as_ref().and_then(|s| s.kind.as_deref()) == Some("Fixed")
    }

    fn from_json(raw: Value) -> Result<Self, Error> {
        let mut room: Room = serde_json::from_value(raw.clone())
            .map_err(|e| Error::Protocol(format!("a room in the list is not as expected: {e}")))?;
        room.raw = raw;
        Ok(room)
    }
}

/// What [`Client::get_raw`] returns: the controller's answer to a `GET`, whatever its status.
#[derive(Debug, Clone, PartialEq)]
pub struct RawAnswer {
    /// The HTTP status the controller reports (`None` if the message had none).
    pub status: Option<i64>,
    /// The response body as JSON; `None` if the message had no `content`.
    pub content: Option<Value>,
    /// The whole message exactly as it arrived (the length prefix excluded): the JSON envelope
    /// with `id`, `cc_time`, `data.data.headers`, `status` and the body as `content`.
    pub frame: Vec<u8>,
    /// The message was not valid JSON until the app's repair of an empty `content` was applied.
    pub repaired: bool,
}

impl RawAnswer {
    /// The whole message as JSON (with the empty-content repair applied if it was needed).
    pub fn envelope(&self) -> Option<Value> {
        serde_json::from_slice(&tunnel::repair_empty_content(&self.frame)).ok()
    }
}

struct Tunnel {
    stream: TlsStream<WireStream>,
    buf: FrameBuffer,
    last_used: Instant,
}

impl Tunnel {
    /// Has the other end closed the connection (or has it failed)? Looks at what has already
    /// arrived without waiting: one poll. Bytes that arrived are kept for the next read.
    async fn looks_alive(&mut self) -> bool {
        match timeout(
            Duration::ZERO,
            relay::fill_buffer(&mut self.stream, &mut self.buf),
        )
        .await
        {
            Err(_) => true,       // nothing there: still open
            Ok(Ok(open)) => open, // `false`: a clean close
            Ok(Err(_)) => false,  // broken
        }
    }
}

/// A connection to one controller. See the [module documentation](self).
pub struct Client {
    credentials: Credentials,
    options: ClientOptions,
    control: Option<Control>,
    tunnel: Option<Tunnel>,
    next_id: u64,
    tunnels_opened: u64,
    /// Each room's limits, learnt from the last room list.
    limits: HashMap<i64, (f64, f64)>,
    /// Rooms whose setpoint was `Fixed` in the last room list: the house is paused.
    fixed: HashSet<i64>,
}

impl Client {
    /// Connect to the relay and open a tunnel to the controller (`DanfossLinkClient.connect`).
    ///
    /// Errors: [`Error::RelayUnreachable`], [`Error::RelayRefused`], [`Error::PeerNotAvailable`],
    /// [`Error::Routing`], [`Error::Tunnel`], [`Error::WrongController`].
    pub async fn connect(credentials: Credentials, options: ClientOptions) -> Result<Self, Error> {
        let mut client = Self::new(credentials, options);
        if let Err(e) = client.ensure_tunnel().await {
            // A relay connection that came up before the failure is closed properly.
            client.close().await;
            return Err(e);
        }
        Ok(client)
    }

    /// A client that has not connected yet; the first request connects.
    pub fn new(credentials: Credentials, options: ClientOptions) -> Self {
        Self {
            credentials,
            options,
            control: None,
            tunnel: None,
            next_id: 0,
            tunnels_opened: 0,
            limits: HashMap::new(),
            fixed: HashSet::new(),
        }
    }

    /// The credentials this client uses.
    pub fn credentials(&self) -> &Credentials {
        &self.credentials
    }

    /// Is a tunnel open right now?
    pub fn is_connected(&self) -> bool {
        self.tunnel.is_some()
    }

    /// Was this client made read-only?
    pub fn is_read_only(&self) -> bool {
        self.options.read_only
    }

    /// How many tunnels this client has opened so far.
    pub fn tunnels_opened(&self) -> u64 {
        self.tunnels_opened
    }

    /// Close the tunnel and the relay connection politely.
    pub async fn close(mut self) {
        if let Some(mut t) = self.tunnel.take() {
            let _ = timeout(Duration::from_secs(1), t.stream.shutdown()).await;
        }
        if let Some(c) = self.control.take() {
            c.close().await;
        }
    }

    // ------------------------------------------------------------------ the connection

    fn trust(&self) -> Trust {
        Trust::Pinned {
            spki: self.credentials.controller_spki().to_vec(),
            peer_id: self.credentials.controller_peer_id().to_colon_hex(),
        }
    }

    async fn connect_control(&mut self) -> Result<(), Error> {
        self.control = None;
        let whitelist = vec![self.credentials.controller_peer_id().to_colon_hex()];
        tracing::info!(
            "connecting to the relay for the controller {}",
            self.credentials.controller_peer_id()
        );
        let control =
            Control::connect(self.credentials.identity(), &whitelist, &self.options.relay).await?;
        self.control = Some(control);
        Ok(())
    }

    /// Open a tunnel on the existing control connection, or on a new one if that has gone.
    async fn open_tunnel(&mut self) -> Result<(), Error> {
        self.tunnel = None;
        for attempt in 0..2 {
            if !self.control.as_ref().is_some_and(Control::is_alive) {
                self.connect_control().await?;
            }
            let control = self.control.as_ref().expect("just connected");
            let result = relay::open_tunnel(
                control,
                self.credentials.identity(),
                &self.credentials.controller_peer_id().to_colon_hex(),
                &self.trust(),
                &self.options.relay.timeouts,
            )
            .await;
            match result {
                Ok(stream) => {
                    self.tunnel = Some(Tunnel {
                        stream,
                        buf: FrameBuffer::new(),
                        last_used: Instant::now(),
                    });
                    self.tunnels_opened += 1;
                    tracing::info!("the tunnel is ready; asking the controller");
                    return Ok(());
                }
                // The control connection died under us: one fresh one (client.py:`request`). A dead
                // one is never kept, so the next request starts with a new one.
                Err(Error::ConnectionLost(why)) => {
                    self.control = None;
                    if attempt != 0 {
                        return Err(Error::ConnectionLost(why));
                    }
                    tracing::warn!("the relay connection was lost ({why}); reconnecting");
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!("the second attempt returns")
    }

    async fn ensure_tunnel(&mut self) -> Result<(), Error> {
        if let Some(t) = &self.tunnel
            && t.last_used.elapsed() > self.options.tunnel_idle_limit
        {
            tracing::info!("the tunnel has been idle for a while; opening a fresh one");
            self.tunnel = None;
        }
        // A tunnel the controller has already closed (or that sent something while we were not
        // looking) is found out now, before a request is written to it, not after.
        if let Some(t) = &mut self.tunnel
            && !t.looks_alive().await
        {
            tracing::info!("the tunnel was closed from the other end; opening a fresh one");
            self.tunnel = None;
        }
        if self.tunnel.is_none() {
            self.open_tunnel().await?;
        }
        Ok(())
    }

    // ----------------------------------------------------------------------- requests

    /// Send one REST request to the controller and return the status and the JSON body (`null`
    /// if there was none). Statuses of 400 and above are an [`Error::Request`] (as in the
    /// reference). `uri` must start with `/`, like `/api/rooms` (the controller reads a uri
    /// starting with `:` as "another local port", which this client does not allow).
    ///
    /// * In a read-only client only a `GET` without a body is accepted ([`Error::ReadOnly`]).
    /// * If the tunnel turns out to be dead, a `GET` is sent again on one fresh tunnel. Any other
    ///   method is not: if its failure happened after the request was written the error is
    ///   [`Error::OutcomeUnknown`]; any other error means it was not sent.
    pub async fn request(
        &mut self,
        method: &str,
        uri: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Value), Error> {
        let method = self.check_request(method, uri, body)?;
        let message = self.send(&method, uri, body).await?;
        // client.py:182-184: `status is None or status >= 400` is a failure (status 0 if missing).
        match message.status {
            Some(status) if status < 400 => Ok((
                u16::try_from(status).unwrap_or(0),
                message.content.unwrap_or(Value::Null),
            )),
            status => Err(Error::Request {
                method,
                uri: uri.to_owned(),
                status: status.unwrap_or(0),
                content: message.content,
            }),
        }
    }

    /// `GET` a path and hand back the answer whatever its status, with the message exactly as it
    /// arrived. For tools that record what the controller says (the `survey` module); an
    /// error status is **not** an error here, only a broken connection or an unusable message is.
    ///
    /// It can only send a `GET` without a body, so it is allowed in a read-only client. The same
    /// retry as for [`request`](Self::request) applies: a dead tunnel is replaced once.
    pub async fn get_raw(&mut self, uri: &str) -> Result<RawAnswer, Error> {
        let method = self.check_request("GET", uri, None)?;
        let message = self.send(&method, uri, None).await?;
        Ok(RawAnswer {
            status: message.status,
            content: message.content,
            frame: message.raw,
            repaired: message.repaired,
        })
    }

    /// The checks before anything is sent; returns the method in capitals.
    fn check_request(
        &self,
        method: &str,
        uri: &str,
        body: Option<&Value>,
    ) -> Result<String, Error> {
        let is_get = method.eq_ignore_ascii_case("GET");
        if self.options.read_only && !(is_get && body.is_none()) {
            return Err(Error::ReadOnly);
        }
        if method.is_empty() || !method.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Err(Error::InvalidValue(format!(
                "{method:?} is not an HTTP method"
            )));
        }
        // The controller wants the method in capitals, as the app writes it.
        let method = method.to_ascii_uppercase();
        if !uri.starts_with('/') {
            return Err(Error::InvalidValue(format!(
                "the uri {uri:?} does not start with '/'"
            )));
        }
        // Too large? Found out before anything is touched (the id's width does not change it).
        tunnel::encode_request(0, &method, uri, body).map_err(|e| Error::InvalidValue(e.0))?;
        Ok(method)
    }

    /// Send a checked request, with the retry rules of [`request`](Self::request), and return the
    /// controller's message whatever its status.
    async fn send(
        &mut self,
        method: &str,
        uri: &str,
        body: Option<&Value>,
    ) -> Result<tunnel::Message, Error> {
        let is_get = method == "GET";
        let mut attempt = 0;
        tracing::info!("request: {method} {uri}");
        loop {
            attempt += 1;
            self.ensure_tunnel().await?;
            match self.exchange(method, uri, body).await {
                Ok(message) => return Ok(message),
                Err((e, written)) if e.is_tunnel_failure() => {
                    crate::relay::log_failure(
                        &format!("sending {method} {uri} through the tunnel (attempt {attempt})"),
                        &e,
                    );
                    self.tunnel = None;
                    if written && !is_get {
                        return Err(Error::OutcomeUnknown(e.to_string()));
                    }
                    if attempt >= 2 {
                        return Err(e);
                    }
                }
                Err((e, _)) => return Err(e),
            }
        }
    }

    /// One request on the open tunnel (`_exchange`). The tunnel is taken out while it is used, so
    /// a cancelled or failed exchange never leaves a half-used tunnel behind. On failure the
    /// second value says whether any bytes of the request were handed to the tunnel.
    async fn exchange(
        &mut self,
        method: &str,
        uri: &str,
        body: Option<&Value>,
    ) -> Result<tunnel::Message, (Error, bool)> {
        self.next_id = tunnel::next_id(self.next_id);
        let id = self.next_id;
        let framed = tunnel::encode_request(id, method, uri, body)
            .map_err(|e| (Error::InvalidValue(e.0), false))?;
        let mut tunnel = self.tunnel.take().expect("ensure_tunnel opened one");
        let limit = self.options.relay.timeouts.request;
        let mut written = false;
        let message = timeout(
            limit,
            wait_for_answer(&mut tunnel, id, &framed, &mut written),
        )
        .await
        .map_err(|_| {
            (
                Error::Timeout("waiting for the controller's answer"),
                written,
            )
        })?
        .map_err(|e| (e, written))?;
        tunnel.last_used = Instant::now();
        self.tunnel = Some(tunnel);

        if message.kind.as_deref() != Some("JsonWebResponse") {
            return Err((
                Error::Protocol(format!(
                    "unexpected reply type {:?} from the controller",
                    message.kind
                )),
                true,
            ));
        }
        tracing::info!(
            "the controller answered {method} {uri} with status {}",
            message
                .status
                .map_or_else(|| "unknown".to_owned(), |s| s.to_string())
        );
        Ok(message)
    }

    /// `GET /api/rooms`: all rooms. (A room without an `id` is skipped, as in `coordinator.py`.)
    pub async fn rooms(&mut self) -> Result<Vec<Room>, Error> {
        let (_, content) = self.request("GET", "/api/rooms", None).await?;
        let rooms = parse_rooms(content)?;
        self.limits = rooms
            .iter()
            .filter_map(|r| Some((r.id, (r.min_setpoint?, r.max_setpoint?))))
            .collect();
        self.fixed = rooms
            .iter()
            .filter(|r| r.is_held_fixed())
            .map(|r| r.id)
            .collect();
        Ok(rooms)
    }

    /// Set a room's current setpoint: `PATCH /api/rooms/{id}` with
    /// `{"id": id, "setpoint": {"temperature": celsius}}` (`coordinator.py` `async_set_setpoint`).
    /// In schedule mode this is a temporary override of the current period; the comfort
    /// temperature is not touched (reference protocol.md).
    ///
    /// Nothing is sent, and an error returned, if the client is read-only, if `celsius` is not a
    /// multiple of 0.5, or if it is outside the room's `minSetpoint`..`maxSetpoint` (known from
    /// the last [`rooms`](Self::rooms) call) or, for a room we have not listed, 5 to 35.
    pub async fn set_room_setpoint(&mut self, room_id: i64, celsius: f64) -> Result<(), Error> {
        if self.options.read_only {
            return Err(Error::ReadOnly);
        }
        if !celsius.is_finite() || (celsius * 2.0).fract() != 0.0 {
            return Err(Error::InvalidValue(format!(
                "{celsius} is not a multiple of 0.5 degrees"
            )));
        }
        // -0.0 would be written as "-0.0"; it is the same temperature as 0.0.
        let celsius = if celsius == 0.0 { 0.0 } else { celsius };
        let (min, max) = self
            .limits
            .get(&room_id)
            .copied()
            .unwrap_or((DEFAULT_MIN_SETPOINT, DEFAULT_MAX_SETPOINT));
        if celsius < min || celsius > max {
            return Err(Error::InvalidValue(format!(
                "{celsius} is outside the allowed range {min} to {max} degrees"
            )));
        }
        // During a pause every room's setpoint is `Fixed`. Nothing is known of
        // what the controller does with a target then, so none is sent. This is what the last room
        // list said; a pause that ended since is seen at the next list.
        if self.fixed.contains(&room_id) {
            return Err(Error::InvalidValue(format!(
                "the house is paused: room {room_id} is held at the pause temperature (setpoint type Fixed), so its target is not set until the pause ends"
            )));
        }
        let body = json!({"id": room_id, "setpoint": {"temperature": celsius}});
        self.request("PATCH", &format!("/api/rooms/{room_id}"), Some(&body))
            .await
            .map(|_| ())
    }
}

/// The room list from the body of `GET /api/rooms`. A room without an `id` is skipped (as in
/// `coordinator.py`); a room whose fields have the wrong types is an error for the whole list.
fn parse_rooms(content: Value) -> Result<Vec<Room>, Error> {
    let items = match content {
        Value::Null => Vec::new(),
        Value::Array(items) => items,
        other => {
            return Err(Error::Protocol(format!(
                "the room list is not a list but {}",
                json_kind(&other)
            )));
        }
    };
    items
        .into_iter()
        .filter(|r| r.get("id").is_some())
        .map(Room::from_json)
        .collect()
}

fn json_kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "text",
        Value::Array(_) => "a list",
        Value::Object(_) => "an object",
    }
}

/// Send the request and read messages until the one with our id arrives (`_exchange`).
async fn wait_for_answer(
    tunnel: &mut Tunnel,
    id: u64,
    framed: &[u8],
    written: &mut bool,
) -> Result<tunnel::Message, Error> {
    // From here on the request may reach the controller, even if this future is dropped.
    *written = true;
    tunnel
        .stream
        .write_all(framed)
        .await
        .map_err(|e| Error::ConnectionLost(e.to_string()))?;
    for _ in 0..MAX_UNRELATED {
        let body = relay::read_json_frame(&mut tunnel.stream, &mut tunnel.buf).await?;
        let message = tunnel::parse_message(&body)?;
        if message.id == Some(id) {
            return Ok(message);
        }
        tracing::debug!("ignoring an unrelated message from the controller");
    }
    Err(Error::Protocol("no matching cc_json response".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostile_room_lists_are_errors_or_skipped_never_panics() {
        // Fine: nothing, a room with null readings, a room without an id (skipped), extra fields.
        assert!(parse_rooms(Value::Null).unwrap().is_empty());
        assert!(
            parse_rooms(json!([1, "x", null])).unwrap().is_empty(),
            "not rooms: skipped"
        );
        let rooms = parse_rooms(json!([
            {"id": 1, "name": "Hall", "ambientTemperature": null, "setpoint": {"temperature": null},
             "unknown": {"deeper": [1, 2, 3]}},
            {"name": "no id: skipped"},
            {"id": 2, "setpoint": null, "minSetpoint": 6, "maxSetpoint": 28.5},
        ]))
        .unwrap();
        assert_eq!(rooms.len(), 2);
        assert_eq!(rooms[0].ambient_temperature, None);
        assert_eq!(rooms[0].setpoint_temperature(), None);
        assert_eq!(rooms[1].min_setpoint, Some(6.0));
        // Wrong shapes: an error each, with a sentence.
        for bad in [
            json!({"id": 1}),
            json!("rooms"),
            json!(5),
            json!([{"id": "one"}]),
            json!([{"id": 1.5}]),
            json!([{"id": 1, "name": 5}]),
            json!([{"id": 1, "ambientTemperature": "warm"}]),
            json!([{"id": 1, "setpoint": {"temperature": "21"}}]),
            json!([{"id": 1, "setpoint": [1]}]),
            json!([{"id": 9223372036854775808u64}]),
        ] {
            let err = parse_rooms(bad.clone()).unwrap_err();
            assert!(matches!(err, Error::Protocol(_)), "{bad}: {err}");
        }
    }

    #[test]
    fn setpoint_body_is_exactly_what_the_python_sends() {
        // coordinator.py:307: {"id": room_id, "setpoint": {"temperature": value}}
        let body = json!({"id": 3, "setpoint": {"temperature": 21.5}});
        assert_eq!(
            body.to_string(),
            r#"{"id":3,"setpoint":{"temperature":21.5}}"#
        );
        // A whole number of degrees keeps its ".0", as Python's float does.
        assert_eq!(
            json!({"id": 3, "setpoint": {"temperature": 21.0}}).to_string(),
            r#"{"id":3,"setpoint":{"temperature":21.0}}"#
        );
    }
}
