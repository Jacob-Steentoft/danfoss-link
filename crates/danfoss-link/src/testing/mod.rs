//! A fake of the whole Danfoss network on the local machine, for tests and for trying other clients:
//! the vendor's relay, its router, and a Danfoss Link controller behind them.
//!
//! It is compiled for this crate's tests and, for other crates and the examples, with the cargo
//! feature `testing`. It is **not** a secure server and is meant to bind to `127.0.0.1` only.
//!
//! What it does, as far as the documents say (spec, reference protocol.md and `pairing.py` of the
//! reference integration, see `NOTICE.md`):
//!
//! * **Relay** (`relay.rs`), TLS with the control profile (NIST P-256 key exchange, extended
//!   master secret), a client certificate required: handshake, `set_peer_whitelist`, `place_call`,
//!   `place_pairing_call`, pings.
//! * **Router** (`controller.rs`): the plain hop (`Handshake`, `PleaseHold`, `GoAhead`).
//! * **Controller** (`controller.rs`), TLS with the app profile (P-256 key exchange signed with
//!   SHA-512, like a real one; [`Switches::controller_brainpool_key_exchange`] makes it do
//!   brainpoolP320r1 under group 29 instead, as the reference describes), a
//!   client certificate required, and only from clients it has paired: `GET /api/rooms`,
//!   `GET /api/rooms/{id}`, `PATCH /api/rooms/{id}`, 404s, and the PACE responder (`pace.rs`)
//!   for pairing with a chosen code. With a [`House`] (see `house.rs`, and
//!   [`FakeGrid::seed_from_survey`] for the synthetic survey fixture) it also serves every
//!   other read with the shapes a real controller sends, and takes every write the controller is
//!   known to take (`writes.rs`: each behaviour marked as seen, as the reference's, or a guess).
//!
//! The server side has its own encoders and its own PACE arithmetic (it shares only the curve,
//! the TLS test server and the JSON library with the client).
//!
//! **Misbehaving on purpose:** [`Switches`] turn on one failure each, at run time, for the
//! negative tests.

mod controller;
mod house;
mod pace;
mod relay;
mod rooms;
mod writes;

pub use house::House;
pub use rooms::rooms_fixture;

use crate::cert::Identity;
use crate::credentials::PeerId;
use crate::curve::rand_core::UnwrapErr;
use crate::tls::testing::{ServerConfig, TestServer};
use serde_json::Value;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

/// A function that receives the fake's log lines.
pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;

/// How to start the fake.
#[derive(Clone)]
pub struct GridConfig {
    /// Where the relay listens (port 0: any free port).
    pub relay_addr: SocketAddr,
    /// Where the router listens (only used when `router_on_relay_address` is off).
    pub router_addr: SocketAddr,
    /// The vendor's relay names its own address, port 443, as the router, and one listener
    /// serves both (a TLS hello means the relay, a routing frame the router). On by default; off,
    /// the router listens on `router_addr` and the relay names that.
    pub router_on_relay_address: bool,
    /// The code the controller "shows": the last five characters are the password, the rest the
    /// pair ID. Separators are fine. Must not start with `0000`.
    pub pairing_code: String,
    /// Keep the code valid after any attempt that got as far as `place_pairing_call`. A real
    /// code is used up by that, whether or not the pairing then completes (a second attempt gets
    /// `PEER_NOT_AVAILABLE`). For tests that try several times; [`FakeGrid::reopen_code`] does
    /// it once.
    pub reusable_code: bool,
    /// The name the controller gives in `contact_info` (a real one says "Danfoss CC").
    pub controller_name: String,
    /// Called with one line for every step the fake takes.
    pub log: Option<LogFn>,
}

impl Default for GridConfig {
    fn default() -> Self {
        Self {
            relay_addr: ([127, 0, 0, 1], 0).into(),
            router_addr: ([127, 0, 0, 1], 0).into(),
            router_on_relay_address: true,
            pairing_code: "0012-3456-7890".into(),
            reusable_code: false,
            controller_name: "Danfoss CC".into(),
            log: None,
        }
    }
}

/// One thing the fake does wrong, each on its own. Change them with [`FakeGrid::set`].
#[derive(Debug, Clone, Default)]
pub struct Switches {
    /// The relay answers every `place_call` with PEER_NOT_AVAILABLE.
    pub peer_not_available: bool,
    /// The relay answers the next this-many `place_call`s with PEER_NOT_AVAILABLE, then works.
    pub peer_not_available_times: u32,
    /// The relay ends the session (`bye`, "denied") when it gets the whitelist.
    pub relay_refuses: bool,
    /// After the whitelist the relay pings the client (id 77) and records the answer.
    pub relay_pings: bool,
    /// The router says `PleaseHold` once and then nothing at all.
    pub router_never_go_ahead: bool,
    /// The router says `PleaseHold` again and again and never `GoAhead`.
    pub router_holds_forever: bool,
    /// The relay places calls for clients the controller has not paired (the controller then
    /// refuses them itself).
    pub relay_skips_whitelist_check: bool,
    /// The router answers with this routing error instead of `GoAhead`.
    pub router_error: Option<u64>,
    /// The controller presents another key than the one the client paired with (but still
    /// knows the client).
    pub controller_other_key: bool,
    /// The controller does its key exchange on brainpoolP320r1 under group 29 (an 81-byte
    /// point), as the reference says some do, instead of on P-256 (group 23, 65 bytes).
    pub controller_brainpool_key_exchange: bool,
    /// The controller closes the tunnel, without answering, on each of the next this-many requests.
    pub drop_tunnel_on_requests: u32,
    /// The controller refuses each of the next this-many writes (`PATCH`/`PUT` to a house; see
    /// [`House`]) with 400 and the schema text, whatever they say, and changes nothing.
    pub reject_next_writes: u32,
    /// The controller accepts each of the next this-many writes (answers as it would) and changes
    /// nothing, as if it had silently ignored them.
    pub ignore_next_writes: u32,
    /// The controller accepts every write at once, but applies it only after this long (a real
    /// controller is slow: the reference saw changes show up after up to a minute).
    pub apply_writes_after: Option<Duration>,
    /// The controller answers every request with this status and no body (503 is what it sends
    /// when it is busy).
    pub status_override: Option<u16>,
    /// The controller answers with text that is not JSON.
    pub garbage_json: bool,
    /// The controller sends a message nobody asked for before each answer.
    pub unrelated_message: bool,
    /// The controller answers `PATCH` with an empty body, which makes its JSON invalid
    /// (`"content":}}`, spec 4.4).
    pub empty_content_quirk: bool,
    /// In PACE the controller's proof is wrong.
    pub pace_wrong_proof: bool,
    /// In PACE the controller closes the connection when the client's proof is wrong, without
    /// sending its own first (the alternative is that it sends its proof first).
    pub pace_close_on_bad_proof: bool,
    /// In PACE the controller's point is not on the curve.
    pub pace_off_curve_point: bool,
    /// A party that does not know the code sends the client's own point, key and proof back to it
    /// (a reflection).
    pub pace_reflects: bool,
    /// The relay ends the session when a whitelist that names someone arrives (the empty one of a
    /// pairing is accepted).
    pub relay_refuses_nonempty_whitelist: bool,
    /// The pairing code has expired: the relay cannot place a pairing call.
    pub pairing_code_expired: bool,
    /// The relay waits this long before answering its requests.
    pub relay_delay: Duration,
    /// The router waits this long before `GoAhead`.
    pub router_delay: Duration,
    /// The controller waits this long before each answer (and before its PACE greeting).
    pub controller_delay: Duration,
    /// The controller closes a tunnel that has been quiet for this long (a real one does after
    /// 150 to 200 seconds, spec 5). Read when a tunnel starts waiting for its next request.
    pub controller_idle_close: Option<Duration>,
}

/// What the fake has seen, for tests to look at.
#[derive(Debug, Clone, Default)]
pub struct Stats {
    /// Control connections that completed the TLS handshake.
    pub control_connections: u32,
    pub place_calls: u32,
    pub pairing_calls: u32,
    /// Tunnels to the controller that completed the TLS handshake.
    pub tunnels: u32,
    /// The ids the relay's pings were answered with.
    pub ping_replies: Vec<u64>,
    /// The ids of the pings the client sent to the relay.
    pub client_pings: Vec<u64>,
    /// The whitelist the last client sent, as text.
    pub last_whitelist: Vec<String>,
    /// How many pairings succeeded, and how many failed.
    pub pairings_ok: u32,
    pub pairings_failed: u32,
}

/// A client the controller has paired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedClient {
    /// Its certificate's key identifier (`aa:bb:...`).
    pub peer_id: String,
    /// The name it gave in `contact_info`.
    pub name: Option<String>,
}

/// A request the controller received through a tunnel.
#[derive(Debug, Clone, PartialEq)]
pub struct SeenRequest {
    pub method: String,
    pub uri: String,
    pub content: Option<Value>,
}

pub(crate) struct State {
    pub switches: Switches,
    pub stats: Stats,
    pub rooms: Vec<Value>,
    /// The rest of the house (see [`House`]); `None`: those paths are not served.
    pub house: Option<House>,
    pub paired: Vec<PairedClient>,
    pub requests: Vec<SeenRequest>,
    /// Answers a test has registered for `GET` paths (see [`FakeGrid::set_answer`]).
    pub canned: HashMap<String, Canned>,
    pub tokens: HashMap<Vec<u8>, TokenKind>,
    pub code_open: bool,
    pub wrong_attempts: u32,
}

/// What a test has told the controller to do when a `GET` for one path arrives.
#[derive(Debug, Clone)]
pub(crate) enum Canned {
    /// Answer with this status and JSON body.
    Json(u16, Value),
    /// Answer with a frame that is not JSON.
    Garbage,
    /// Close the tunnel without answering.
    Drop,
}

/// What a routing token was issued for.
#[derive(Debug, Clone)]
pub(crate) enum TokenKind {
    /// A normal call by this client.
    Call,
    /// A pairing call.
    Pairing,
}

pub(crate) struct Inner {
    pub state: Mutex<State>,
    pub relay_identity: Arc<Identity>,
    pub controller_identity: Arc<Identity>,
    pub other_identity: Arc<Identity>,
    pub relay_addr: SocketAddr,
    pub router_addr: SocketAddr,
    pub pair_id: String,
    pub password: String,
    pub reusable_code: bool,
    pub controller_name: String,
    pub log: Option<LogFn>,
}

impl Inner {
    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .expect("the fake's state lock is not poisoned")
    }

    pub fn log(&self, line: impl AsRef<str>) {
        if let Some(f) = &self.log {
            f(line.as_ref());
        }
        tracing::debug!("fake grid: {}", line.as_ref());
    }

    pub fn switches(&self) -> Switches {
        self.lock().switches.clone()
    }

    pub fn new_token(&self, kind: TokenKind) -> Vec<u8> {
        // 8 bytes, like the relay's tokens.
        let mut token = vec![0u8; 8];
        getrandom::fill(&mut token).expect("the operating system's random numbers work");
        self.lock().tokens.insert(token.clone(), kind);
        token
    }
}

/// The running fake. Dropping it stops everything.
pub struct FakeGrid {
    inner: Arc<Inner>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for FakeGrid {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

/// Split a code like the client does: separators out, last five characters the password.
fn split_code(code: &str) -> (String, String) {
    let cleaned: String = code.chars().filter(|c| !"- .,".contains(*c)).collect();
    let cut = cleaned.len().saturating_sub(5);
    (cleaned[..cut].to_owned(), cleaned[cut..].to_owned())
}

impl FakeGrid {
    /// Bind the two listeners, make the three identities and start serving.
    pub async fn start(config: GridConfig) -> std::io::Result<Self> {
        let (pair_id, password) = split_code(&config.pairing_code);
        if pair_id.is_empty() || pair_id.starts_with("0000") || password.len() != 5 {
            return Err(std::io::Error::other(
                "the pairing code needs a pair ID not starting with 0000 and a 5-character password",
            ));
        }
        let relay_listener = TcpListener::bind(config.relay_addr).await?;
        let router_listener = if config.router_on_relay_address {
            None
        } else {
            Some(TcpListener::bind(config.router_addr).await?)
        };
        let mut rng = UnwrapErr(getrandom::SysRng);
        let make = |rng: &mut UnwrapErr<getrandom::SysRng>, cn: &str| {
            Identity::generate(rng, cn, SystemTime::now()).map(Arc::new)
        };
        let inner = Arc::new(Inner {
            state: Mutex::new(State {
                switches: Switches::default(),
                stats: Stats::default(),
                rooms: rooms_fixture(),
                house: None,
                paired: Vec::new(),
                requests: Vec::new(),
                canned: HashMap::new(),
                tokens: HashMap::new(),
                code_open: true,
                wrong_attempts: 0,
            }),
            relay_identity: make(&mut rng, "Fake relay").map_err(std::io::Error::other)?,
            controller_identity: make(&mut rng, "Fake controller")
                .map_err(std::io::Error::other)?,
            other_identity: make(&mut rng, "Some other controller")
                .map_err(std::io::Error::other)?,
            relay_addr: relay_listener.local_addr()?,
            router_addr: match &router_listener {
                Some(l) => l.local_addr()?,
                None => relay_listener.local_addr()?,
            },
            pair_id,
            password,
            reusable_code: config.reusable_code,
            controller_name: config.controller_name,
            log: config.log,
        });
        let mut tasks = Vec::new();
        match router_listener {
            Some(router) => {
                tasks.push(tokio::spawn(accept_loop(
                    relay_listener,
                    inner.clone(),
                    |i, s| Box::pin(relay::serve(i, s)),
                )));
                tasks.push(tokio::spawn(accept_loop(router, inner.clone(), |i, s| {
                    Box::pin(controller::serve_router(i, s))
                })));
            }
            None => tasks.push(tokio::spawn(accept_loop(
                relay_listener,
                inner.clone(),
                |i, s| Box::pin(relay_or_router(i, s)),
            ))),
        }
        Ok(Self { inner, tasks })
    }

    /// Where the relay listens (give this to the client as its only relay address).
    pub fn relay_addr(&self) -> SocketAddr {
        self.inner.relay_addr
    }

    /// Where the router listens (the relay tells clients about it): the relay's own address
    /// unless [`GridConfig::router_on_relay_address`] is off.
    pub fn router_addr(&self) -> SocketAddr {
        self.inner.router_addr
    }

    /// The code to type: pair ID and password, as given in the configuration.
    pub fn pairing_code(&self) -> String {
        format!("{}{}", self.inner.pair_id, self.inner.password)
    }

    /// The controller's `SubjectPublicKeyInfo` (DER).
    pub fn controller_spki(&self) -> Vec<u8> {
        self.inner
            .controller_identity
            .certificate()
            .spki_der()
            .to_vec()
    }

    /// The controller's peer ID.
    pub fn controller_peer_id(&self) -> PeerId {
        self.inner
            .controller_identity
            .certificate()
            .peer_id()
            .parse()
            .expect("our own peer IDs parse")
    }

    /// The key the controller presents under [`Switches::controller_other_key`].
    pub fn other_controller_spki(&self) -> Vec<u8> {
        self.inner.other_identity.certificate().spki_der().to_vec()
    }

    /// Change the switches.
    pub fn set(&self, change: impl FnOnce(&mut Switches)) {
        change(&mut self.inner.lock().switches);
    }

    /// What the fake has seen so far.
    pub fn stats(&self) -> Stats {
        self.inner.lock().stats.clone()
    }

    /// The requests the controller received, in order.
    pub fn requests(&self) -> Vec<SeenRequest> {
        self.inner.lock().requests.clone()
    }

    /// Just the requests that change something (everything but `GET`), in order: method, path and
    /// body as they arrived.
    pub fn writes(&self) -> Vec<SeenRequest> {
        self.inner
            .lock()
            .requests
            .iter()
            .filter(|r| r.method != "GET")
            .cloned()
            .collect()
    }

    /// The controller's rooms as they are now.
    pub fn rooms(&self) -> Vec<Value> {
        self.inner.lock().rooms.clone()
    }

    /// Replace the controller's rooms (room objects as `GET /api/rooms` lists them: `id`, `name`,
    /// `ambientTemperature`, `setpoint`, ...). A `PATCH` finds a room by its `id`. For tests that
    /// need other names than the three the fake starts with.
    pub fn set_rooms(&self, rooms: Vec<Value>) {
        self.inner.lock().rooms = rooms;
    }

    /// Give the controller the rest of a house (system, status, modes, alarms, settings, zones,
    /// on/off devices), served with the shapes a real controller sends. See [`House`].
    pub fn set_house(&self, house: House) {
        self.inner.lock().house = Some(house);
    }

    /// The house as it is now, if one was set.
    pub fn house(&self) -> Option<House> {
        self.inner.lock().house.clone()
    }

    /// Change the house (it must have been set first; does nothing otherwise).
    pub fn update_house(&self, change: impl FnOnce(&mut House)) {
        if let Some(h) = &mut self.inner.lock().house {
            change(h);
        }
    }

    /// Make this stand-in the house of the synthetic survey fixture: its ten rooms (with their
    /// weekly schedules), the system, the modes, the alarms, the settings and the living zone,
    /// read from the files in `dir` (normally [`House::survey_dir`]). Replaces the rooms and the
    /// house.
    pub fn seed_from_survey(&self, dir: &std::path::Path) -> Result<(), String> {
        let (house, rooms) = House::from_survey(dir)?;
        let mut s = self.inner.lock();
        s.rooms = rooms;
        s.house = Some(house);
        Ok(())
    }

    /// Make the controller answer `GET path` (like `/api/alarms`) with this status and JSON body,
    /// instead of what it would say. For a test that needs a path the fake does not model or
    /// wants a failure; it wins over the [`House`] model. `path -> (status, JSON)`. Only `GET`
    /// is affected.
    pub fn set_answer(&self, path: &str, status: u16, body: Value) {
        self.inner
            .lock()
            .canned
            .insert(path.to_owned(), Canned::Json(status, body));
    }

    /// Make the controller answer `GET path` with text that is not JSON.
    pub fn set_garbage_answer(&self, path: &str) {
        self.inner
            .lock()
            .canned
            .insert(path.to_owned(), Canned::Garbage);
    }

    /// Make the controller close the tunnel, without answering, whenever `GET path` arrives.
    pub fn set_drop_answer(&self, path: &str) {
        self.inner
            .lock()
            .canned
            .insert(path.to_owned(), Canned::Drop);
    }

    /// The clients the controller has paired.
    pub fn paired_clients(&self) -> Vec<PairedClient> {
        self.inner.lock().paired.clone()
    }

    /// Make the pairing code valid again (it is single use).
    pub fn reopen_code(&self) {
        let mut s = self.inner.lock();
        s.code_open = true;
        s.wrong_attempts = 0;
    }
}

type Handler =
    fn(Arc<Inner>, TcpStream) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

async fn accept_loop(listener: TcpListener, inner: Arc<Inner>, handler: Handler) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, from)) => {
                    let _ = stream.set_nodelay(true);
                    inner.log(format!("connection from {from} on {}", listener.local_addr().map(|a| a.to_string()).unwrap_or_default()));
                    connections.spawn(handler(inner.clone(), stream));
                }
                Err(_) => return,
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

// ---------------------------------------------------------------- helpers shared by the parts

pub(crate) type Conn = TestServer<TcpStream>;

/// One listener for both: a TLS ClientHello starts with 0x16, a routing frame with the high byte
/// of its length (0x00), so the first byte says who is calling.
async fn relay_or_router(inner: Arc<Inner>, stream: TcpStream) {
    let mut first = [0u8; 1];
    match stream.peek(&mut first).await {
        Ok(1) if first[0] == 0x16 => relay::serve(inner, stream).await,
        Ok(1) => controller::serve_router(inner, stream).await,
        _ => {}
    }
}

/// Accept TLS on `stream`, configured as given: a certificate is required from the client.
pub(crate) async fn accept_tls(stream: TcpStream, mut cfg: ServerConfig) -> Result<Conn, String> {
    cfg.request_client_certificate = true;
    cfg.require_client_certificate = true;
    TestServer::accept(stream, cfg)
        .await
        .map_err(|e| e.to_string())
}

/// Read one `[u16 length][body]` frame.
pub(crate) async fn read_frame(conn: &mut Conn) -> Result<Vec<u8>, String> {
    let mut head = [0u8; 2];
    // A clean goodbye (close_notify) before a frame starts is not an error worth a scary text.
    if conn.read(&mut head[..1]).await.map_err(|e| e.to_string())? == 0 {
        return Err("the other side said goodbye".into());
    }
    conn.read_exact(&mut head[1..])
        .await
        .map_err(|e| e.to_string())?;
    let mut body = vec![0u8; usize::from(u16::from_be_bytes(head))];
    conn.read_exact(&mut body)
        .await
        .map_err(|e| e.to_string())?;
    Ok(body)
}

/// Write one `[u16 length][tag][payload]` frame.
pub(crate) async fn write_tagged(conn: &mut Conn, tag: u8, payload: &[u8]) -> Result<(), String> {
    let mut out = Vec::with_capacity(payload.len() + 3);
    out.extend_from_slice(&((payload.len() + 1) as u16).to_be_bytes());
    out.push(tag);
    out.extend_from_slice(payload);
    conn.write_all(&out).await.map_err(|e| e.to_string())
}

/// Write one `[u16 length][body]` frame.
pub(crate) async fn write_frame(conn: &mut Conn, body: &[u8]) -> Result<(), String> {
    let mut out = Vec::with_capacity(body.len() + 2);
    out.extend_from_slice(&(body.len() as u16).to_be_bytes());
    out.extend_from_slice(body);
    conn.write_all(&out).await.map_err(|e| e.to_string())
}
