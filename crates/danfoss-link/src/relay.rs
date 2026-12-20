//! The connection to the vendor's relay and the routed hop to the controller.
//!
//! ```text
//!   us ──TLS (control profile)──► relay      who we are, "connect me to peer X"
//!   us ──plain TCP, then TLS (app profile)──► router ══► controller
//! ```
//!
//! Translated from `client.py` of the reference integration (`_ControlConnection`,
//! `_connect_control`, `_await_control`, `_handle_control`, `_open_tunnel`, `_connect_router`).
//!
//! **The control connection runs as a small task** that belongs to the [`Control`] handle: it
//! answers the relay's pings and matches replies to our requests while the rest of the program
//! waits for something else. The Python has no task; it answers pings only when a request comes
//! (`service_control`). The task is aborted when the handle is dropped.
//!
//! **The relay is not trusted.** The control leg uses
//! [`PeerPolicy::AcceptAndReport`]: we do not know the relay's key (the vendor's CA is not
//! something this client trusts), so any brainpoolP320r1 certificate is accepted. The relay only
//! routes: the tunnel to the controller is a second, end-to-end TLS session pinned to the
//! controller's key (and key identifier). A false relay can refuse to connect the client; it
//! cannot read or change what is sent.

use crate::cert::Identity;
use crate::error::Error;
use crate::proto::control::{self, Incoming, Routing};
use crate::proto::frame::{FrameBuffer, encode_tagged};
use crate::proto::routing::{self, MAX_ROUTING_HOLDS, RMT_HANDSHAKE};
use crate::tls::{PeerPolicy, Profile, TlsConfig, TlsError, TlsStream};
use crate::wire_record::{ConnKind, WireRecorder, WireStream, tcp_connect};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};

/// `MDG_HOSTS` and `MDG_PORT` (client.py:49-50): the vendor's four relay addresses.
pub const DEFAULT_RELAY_ADDRS: [([u8; 4], u16); 4] = [
    ([77, 66, 11, 90], 443),
    ([77, 66, 11, 92], 443),
    ([5, 179, 92, 180], 443),
    ([5, 179, 92, 182], 443),
];
/// `CONTROL_SERVER_NAME` (client.py:51): sent as the TLS server name to the relay.
pub const CONTROL_SERVER_NAME: &str = "mdg-danfoss.hosted.trifork.com";

/// The relay's default addresses as socket addresses.
pub fn default_relay_addrs() -> Vec<SocketAddr> {
    DEFAULT_RELAY_ADDRS
        .iter()
        .map(|(ip, port)| SocketAddr::from((*ip, *port)))
        .collect()
}

/// Time limits for every step. The defaults are the Python's and the spec's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// Opening a TCP connection (the Python's `DEFAULT_TIMEOUT`, 20 s).
    pub connect: Duration,
    /// A TLS handshake (20 s, like the Python's socket timeout).
    pub tls_handshake: Duration,
    /// The relay's answer to a request on the control connection (spec 2.6: 9 s).
    pub control_reply: Duration,
    /// Waiting for each routing frame, `GoAhead` or `PleaseHold` (spec 3: 10 s).
    pub routing_step: Duration,
    /// The controller's answer to a request in the tunnel, and each step of pairing (20 s).
    pub request: Duration,
    /// The relay's answer to a ping of ours (spec 2.4: 5 s).
    pub ping_reply: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(20),
            tls_handshake: Duration::from_secs(20),
            control_reply: Duration::from_secs(9),
            routing_step: Duration::from_secs(10),
            request: Duration::from_secs(20),
            ping_reply: Duration::from_secs(5),
        }
    }
}

/// Where the relay is and how long to wait for it.
#[derive(Debug, Clone)]
pub struct RelayOptions {
    /// The relay addresses, tried in this order until one works.
    pub addrs: Vec<SocketAddr>,
    /// The TLS server name sent to the relay.
    pub server_name: String,
    pub timeouts: Timeouts,
    /// Send our own ping on the control connection this often (the spec says the app does, every
    /// 108 s from the last message sent; the Python does not). `None` (the default) means we only
    /// answer the relay's pings.
    pub client_ping: Option<Duration>,
    /// Record every byte of every TCP connection (below TLS) to a file, for working out what
    /// went wrong with a connection nobody has seen before. `None` (the default) records nothing.
    /// See [`crate::wire_record`].
    pub wire_record: Option<WireRecorder>,
}

impl Default for RelayOptions {
    fn default() -> Self {
        Self {
            addrs: default_relay_addrs(),
            server_name: CONTROL_SERVER_NAME.to_owned(),
            timeouts: Timeouts::default(),
            client_ping: None,
            wire_record: None,
        }
    }
}

/// The ping interval of the app: 0.9 * 120 s (spec 2.4).
pub const SPEC_PING_INTERVAL: Duration = Duration::from_secs(108);

// ------------------------------------------------------------------------------ small helpers

/// The text of an error and of everything it was caused by.
pub(crate) fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        text.push_str(" (caused by: ");
        text.push_str(&s.to_string());
        text.push(')');
        source = s.source();
    }
    text
}

/// Log, as one sentence, which step failed and why.
pub(crate) fn log_failure(step: &str, e: &(dyn std::error::Error + 'static)) {
    tracing::warn!("FAILED while {step}: {}", error_chain(e));
}

/// Log what a finished TLS handshake negotiated and who the other end is (nothing secret: the
/// certificate is public).
pub(crate) fn log_tls(what: &str, stream: &TlsStream<WireStream>, controller: bool) {
    let n = stream.negotiated();
    let cert = stream.peer_certificate();
    let subject =
        crate::diag::certificate_subject(cert.der()).unwrap_or_else(|| "(unreadable)".into());
    let spki = hex::encode(Sha256::digest(cert.spki_der()));
    let mut text = format!(
        "{what}: TLS handshake complete: cipher suite {:?}, key exchange group {:?}, server signature hash {:?}, extended master secret {}; certificate subject {subject}, SubjectPublicKeyInfo SHA-256 {spki}",
        n.cipher_suite,
        n.group,
        n.signature_hash,
        if n.extended_master_secret {
            "yes"
        } else {
            "no"
        },
    );
    if controller {
        let key_id = cert
            .subject_key_identifier()
            .map_or_else(|| "(none)".to_owned(), crate::cert::colon_hex);
        text.push_str(&format!(
            ", key identifier {key_id}, curve {}",
            crate::diag::curve_encoding(cert.spki_der())
        ));
    }
    tracing::info!("{text}");
}

/// Log a control frame that goes out or comes in. Pings are routine and only for DEBUG.
fn log_control_frame(direction: &str, tag: u8, payload_len: usize) {
    let name = control::tag_name(tag);
    if matches!(tag, control::MT_PING | control::MT_PING_REPLY) {
        tracing::debug!(
            "control frame {direction}: tag {tag} ({name}), payload {payload_len} bytes"
        );
    } else {
        tracing::info!(
            "control frame {direction}: tag {tag} ({name}), payload {payload_len} bytes"
        );
    }
}

/// `write_tagged` on the control connection, logged.
async fn write_control(
    stream: &mut TlsStream<WireStream>,
    tag: u8,
    payload: &[u8],
) -> Result<(), Error> {
    log_control_frame("sent", tag, payload.len());
    write_tagged(stream, tag, payload).await
}

/// An id the relay may leave out, for a log line ("unknown", never a raw `Some(..)`).
fn number(id: Option<u64>) -> String {
    id.map_or_else(|| "unknown".to_owned(), |n| n.to_string())
}

/// What an incoming control message says, in words (no secrets: the relay's replies hold none).
fn describe_incoming(m: &Incoming) -> String {
    match m {
        Incoming::Handshake => "the relay's handshake".into(),
        Incoming::Bye { reason, text } => format!(
            "bye: reason {reason} ({}){}",
            control::bye_reason_name(*reason),
            text.as_deref()
                .map(|t| format!(", text {t:?}"))
                .unwrap_or_default()
        ),
        Incoming::Reconnect => "reconnect".into(),
        Incoming::Ping { id } => format!("ping {id}"),
        Incoming::PingReply { id } => format!("ping reply {}", number(*id)),
        Incoming::PlaceCallReply(r) | Incoming::PlacePairingCallReply(r) => {
            let routing = match &r.routing {
                Some(g) => format!(
                    ", routing: {} router(s), token {} bytes",
                    g.routers.len(),
                    g.token.len()
                ),
                None => ", no routing information".into(),
            };
            format!(
                "reply to request {}: result {} ({}){}{routing}",
                number(r.req_id),
                r.result,
                control::result_name(r.result),
                r.text
                    .as_deref()
                    .filter(|t| !t.is_empty())
                    .map(|t| format!(", text {t:?}"))
                    .unwrap_or_default()
            )
        }
        Incoming::IncomingCall { id } => format!("incoming call {id} (we refuse it)"),
        Incoming::WhitelistReply { req_id } => {
            format!("whitelist confirmed (request {})", number(*req_id))
        }
        Incoming::Other(tag) => format!("a message of unknown tag {tag}, ignored"),
    }
}

/// Read some bytes from the TLS stream into the frame buffer. `Ok(false)`: clean end.
pub(crate) async fn fill_buffer(
    stream: &mut TlsStream<WireStream>,
    buf: &mut FrameBuffer,
) -> Result<bool, TlsError> {
    let mut chunk = [0u8; 4096];
    let n = stream.read(&mut chunk).await?;
    buf.extend(&chunk[..n]);
    Ok(n > 0)
}

/// Read the next `[u16][tag][protobuf]` frame (the pairing exchange uses this).
pub(crate) async fn read_tagged(
    stream: &mut TlsStream<WireStream>,
    buf: &mut FrameBuffer,
) -> Result<(u8, Vec<u8>), Error> {
    loop {
        if let Some(frame) = buf.next_tagged()? {
            return Ok(frame);
        }
        match fill_buffer(stream, buf).await {
            Ok(true) => {}
            Ok(false) => {
                return Err(Error::ConnectionLost(
                    "the other side closed the connection".into(),
                ));
            }
            Err(e) => return Err(Error::ConnectionLost(e.to_string())),
        }
    }
}

/// Read the next `[u16][JSON]` frame.
pub(crate) async fn read_json_frame(
    stream: &mut TlsStream<WireStream>,
    buf: &mut FrameBuffer,
) -> Result<Vec<u8>, Error> {
    loop {
        if let Some(body) = buf.next_body() {
            return Ok(body);
        }
        match fill_buffer(stream, buf).await {
            Ok(true) => {}
            Ok(false) => {
                return Err(Error::ConnectionLost(
                    "the controller closed the connection".into(),
                ));
            }
            Err(e) => return Err(Error::ConnectionLost(e.to_string())),
        }
    }
}

pub(crate) async fn write_tagged(
    stream: &mut TlsStream<WireStream>,
    tag: u8,
    payload: &[u8],
) -> Result<(), Error> {
    let frame = encode_tagged(tag, payload)?;
    stream
        .write_all(&frame)
        .await
        .map_err(|e| Error::ConnectionLost(e.to_string()))
}

// --------------------------------------------------------------------------- control connection

type Reply = Result<Incoming, Error>;

struct Command {
    tag: u8,
    payload: Box<dyn FnOnce(u64) -> Vec<u8> + Send>,
    want: u8,
    reply: oneshot::Sender<Reply>,
}

struct Pending {
    req_id: u64,
    want: u8,
    reply: oneshot::Sender<Reply>,
}

#[derive(Default)]
struct Shared {
    dead: AtomicBool,
}

/// A live control connection to the relay. Dropping it stops its task.
pub struct Control {
    tx: mpsc::Sender<Command>,
    shared: Arc<Shared>,
    task: JoinHandle<()>,
    timeouts: Timeouts,
    /// The wire recorder of the options this was connected with (the routed connections use it).
    pub(crate) recorder: Option<WireRecorder>,
    /// Which relay address this is.
    pub addr: SocketAddr,
}

impl Drop for Control {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Control {
    /// Is the session still up?
    pub fn is_alive(&self) -> bool {
        !self.shared.dead.load(Ordering::Acquire) && !self.task.is_finished()
    }

    /// Connect to the first relay address that works, do the handshake and tell the relay which
    /// controllers may call us (`whitelist`, as `aa:bb:..` text). `client.py:_connect`.
    pub async fn connect(
        identity: &Arc<Identity>,
        whitelist: &[String],
        opts: &RelayOptions,
    ) -> Result<Self, Error> {
        let mut problems = Vec::new();
        let mut refused = None;
        for addr in &opts.addrs {
            tracing::info!("trying the relay at {addr}");
            match Self::connect_one(*addr, identity, whitelist, opts).await {
                Ok(c) => return Ok(c),
                Err(e) => {
                    tracing::warn!("the relay at {addr} did not work out: {}", error_chain(&e));
                    problems.push(format!("{addr}: {e}"));
                    if matches!(e, Error::RelayRefused(_)) {
                        refused = Some(e);
                    }
                }
            }
        }
        if let Some(e) = refused {
            return Err(e);
        }
        Err(Error::RelayUnreachable(if problems.is_empty() {
            "no relay address is configured".into()
        } else {
            problems.join("; ")
        }))
    }

    async fn connect_one(
        addr: SocketAddr,
        identity: &Arc<Identity>,
        whitelist: &[String],
        opts: &RelayOptions,
    ) -> Result<Self, Error> {
        let t = opts.timeouts;
        let recorder = opts.wire_record.as_ref();
        let tcp = match tcp_connect(
            &addr.ip().to_string(),
            addr.port(),
            t.connect,
            recorder.map(|r| (r, ConnKind::Control)),
        )
        .await
        {
            Ok(tcp) => tcp,
            Err(e) => {
                let e = Error::RelayUnreachable(e);
                log_failure(
                    &format!("opening the TCP connection to the relay at {addr}"),
                    &e,
                );
                return Err(e);
            }
        };
        tracing::info!("relay {addr}: TCP connection open");
        let config = TlsConfig::new(Profile::Control, PeerPolicy::AcceptAndReport)
            .with_server_name(opts.server_name.clone())
            .with_identity(identity.clone());
        tracing::info!(
            "relay {addr}: starting the TLS handshake (control profile, server name {})",
            opts.server_name
        );
        let mut stream = match timeout(t.tls_handshake, TlsStream::connect(tcp, config)).await {
            Err(_) => {
                let e = Error::RelayUnreachable("the TLS handshake timed out".into());
                log_failure(&format!("the TLS handshake with the relay at {addr}"), &e);
                return Err(e);
            }
            Ok(Err(e)) => {
                log_failure(&format!("the TLS handshake with the relay at {addr}"), &e);
                return Err(Error::RelayUnreachable(format!(
                    "TLS handshake failed: {e}"
                )));
            }
            Ok(Ok(s)) => s,
        };
        log_tls(&format!("relay {addr}"), &stream, false);
        // client.py:201-206: the handshake goes out at once, without waiting for the relay.
        let sent = timeout(
            t.request,
            write_control(&mut stream, control::MT_HANDSHAKE, &control::handshake()),
        )
        .await;
        match sent {
            Err(_) => {
                let e = Error::RelayUnreachable("sending the handshake timed out".into());
                log_failure("sending our handshake to the relay", &e);
                return Err(e);
            }
            Ok(Err(e)) => {
                log_failure("sending our handshake to the relay", &e);
                return Err(Error::RelayUnreachable(format!(
                    "sending the handshake failed: {e}"
                )));
            }
            Ok(Ok(())) => {}
        }

        let (tx, rx) = mpsc::channel(8);
        let shared = Arc::new(Shared::default());
        let task = tokio::spawn(run_control(
            stream,
            rx,
            shared.clone(),
            opts.client_ping,
            t.ping_reply,
        ));
        let control = Self {
            tx,
            shared,
            task,
            timeouts: t,
            recorder: opts.wire_record.clone(),
            addr,
        };
        tracing::info!(
            "relay {addr}: telling the relay which controllers may call us ({} peer ID(s))",
            whitelist.len()
        );
        if let Err(e) = control.set_whitelist(whitelist).await {
            log_failure("setting the whitelist on the relay", &e);
            return Err(e);
        }
        tracing::info!("relay {addr}: the control connection is ready");
        Ok(control)
    }

    /// Send a request and wait for the reply of type `want` (limited by `control_reply`).
    async fn call(
        &self,
        tag: u8,
        want: u8,
        payload: impl FnOnce(u64) -> Vec<u8> + Send + 'static,
        what: &'static str,
    ) -> Result<Incoming, Error> {
        let (reply, answer) = oneshot::channel();
        let command = Command {
            tag,
            payload: Box::new(payload),
            want,
            reply,
        };
        self.tx
            .send(command)
            .await
            .map_err(|_| Error::ConnectionLost("the control connection has ended".into()))?;
        match timeout(self.timeouts.control_reply, answer).await {
            Err(_) => {
                tracing::warn!(
                    "FAILED while {what}: no answer from the relay within {} s",
                    self.timeouts.control_reply.as_secs()
                );
                Err(Error::Timeout(what))
            }
            Ok(Err(_)) => Err(Error::ConnectionLost(
                "the control connection has ended".into(),
            )),
            Ok(Ok(reply)) => reply,
        }
    }

    /// `set_whitelist` (client.py:216-225).
    pub async fn set_whitelist(&self, peers: &[String]) -> Result<(), Error> {
        let peers = peers.to_vec();
        self.call(
            control::MT_SET_PEER_WHITELIST,
            control::MT_SET_PEER_WHITELIST_REPLY,
            move |id| {
                let refs: Vec<&str> = peers.iter().map(String::as_str).collect();
                control::set_peer_whitelist(id, &refs)
            },
            "waiting for the relay to confirm the whitelist",
        )
        .await
        .map(|_| ())
    }

    /// Ask for a call to `peer_id` (`aa:bb:..` text); returns where to go (client.py:260-300).
    pub async fn place_call(&self, peer_id: &str) -> Result<Routing, Error> {
        let peer = peer_id.to_owned();
        let reply = self
            .call(
                control::MT_PLACE_CALL,
                control::MT_PLACE_CALL_REPLY,
                move |id| control::place_call(id, &peer),
                "waiting for the relay to place the call",
            )
            .await?;
        let Incoming::PlaceCallReply(reply) = reply else {
            return Err(Error::Protocol(
                "the relay's answer was not a place_call reply".into(),
            ));
        };
        match reply.result {
            control::RESULT_OK => {}
            control::RESULT_PEER_NOT_AVAILABLE => {
                return Err(Error::PeerNotAvailable(reply.failure_text()));
            }
            _ => {
                return Err(Error::RelayRefused(format!(
                    "place_call failed: {}",
                    reply.failure_text()
                )));
            }
        }
        let routing = reply.routing.ok_or_else(|| {
            Error::Protocol("place_call reply without routing information".into())
        })?;
        if routing.routers.is_empty() {
            return Err(Error::Protocol("place_call reply without a router".into()));
        }
        log_routing(&routing);
        Ok(routing)
    }

    /// Ask for a pairing call with the CC that shows `pair_id` (pairing.py:211-241). A reply
    /// of "peer not available" is returned as [`Error::PeerNotAvailable`]; the pairing code
    /// turns that into "code expired".
    pub async fn place_pairing_call(&self, pair_id: &str) -> Result<Routing, Error> {
        let pair = pair_id.to_owned();
        let reply = self
            .call(
                control::MT_PLACE_PAIRING_CALL,
                control::MT_PLACE_PAIRING_CALL_REPLY,
                move |id| control::place_pairing_call(id, &pair),
                "waiting for the relay to place the pairing call",
            )
            .await?;
        let Incoming::PlacePairingCallReply(reply) = reply else {
            return Err(Error::Protocol(
                "the relay's answer was not a place_pairing_call reply".into(),
            ));
        };
        match reply.result {
            control::RESULT_OK => {}
            control::RESULT_PEER_NOT_AVAILABLE => {
                return Err(Error::PeerNotAvailable(reply.failure_text()));
            }
            _ => {
                return Err(Error::RelayRefused(format!(
                    "place_pairing_call failed: {}",
                    reply.failure_text()
                )));
            }
        }
        let routing = reply
            .routing
            .filter(|r| !r.routers.is_empty())
            .ok_or_else(|| Error::Protocol("place_pairing_call reply without a router".into()))?;
        log_routing(&routing);
        Ok(routing)
    }

    /// Say goodbye properly (close_notify) and wait a moment for the task to finish.
    pub async fn close(mut self) {
        // Dropping the sender is the task's signal to close TLS and end.
        let (closed, _) = mpsc::channel(1);
        drop(std::mem::replace(&mut self.tx, closed));
        let _ = timeout(Duration::from_millis(1500), &mut self.task).await;
    }
}

/// Where the relay says to go next.
fn log_routing(routing: &Routing) {
    let routers: Vec<String> = routing
        .routers
        .iter()
        .map(|r| format!("{}:{}", r.host, r.port))
        .collect();
    tracing::info!(
        "the relay named the router(s) {} and gave a routing token of {} bytes",
        routers.join(", "),
        routing.token.len()
    );
}

async fn run_control(
    mut stream: TlsStream<WireStream>,
    mut rx: mpsc::Receiver<Command>,
    shared: Arc<Shared>,
    ping_interval: Option<Duration>,
    ping_timeout: Duration,
) {
    let mut buf = FrameBuffer::new();
    let mut pending: Vec<Pending> = Vec::new();
    let mut next_req: u64 = 0;
    let mut last_sent = Instant::now();
    // A ping of ours that has not been answered: (its id, the deadline).
    let mut ping_out: Option<(u64, Instant)> = None;

    let end: Error = loop {
        pending.retain(|p| !p.reply.is_closed());
        let deadline = match (ping_out, ping_interval) {
            (Some((_, d)), _) => Some(d),
            (None, Some(every)) => Some(last_sent + every),
            (None, None) => None,
        };
        let wake = async {
            match deadline {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            command = rx.recv() => {
                let Some(command) = command else {
                    // The handle is gone: say goodbye.
                    let _ = timeout(Duration::from_secs(1), stream.shutdown()).await;
                    shared.dead.store(true, Ordering::Release);
                    return;
                };
                next_req += 1;
                let payload = (command.payload)(next_req);
                match write_control(&mut stream, command.tag, &payload).await {
                    Ok(()) => {
                        last_sent = Instant::now();
                        pending.push(Pending { req_id: next_req, want: command.want, reply: command.reply });
                    }
                    Err(e) => {
                        let text = e.to_string();
                        let _ = command.reply.send(Err(e));
                        break Error::ConnectionLost(text);
                    }
                }
            }
            read = fill_buffer(&mut stream, &mut buf) => {
                match read {
                    Ok(true) => {}
                    Ok(false) => break Error::ConnectionLost("the relay closed the connection".into()),
                    Err(e) => break Error::ConnectionLost(e.to_string()),
                }
                let mut ended = None;
                loop {
                    match buf.next_tagged() {
                        Ok(None) => break,
                        Ok(Some((tag, payload))) => {
                            let mut ctx = Ctx { pending: &mut pending, ping_out: &mut ping_out, last_sent: &mut last_sent };
                            if let Err(e) = handle_frame(&mut stream, tag, &payload, &mut ctx).await {
                                ended = Some(e);
                                break;
                            }
                        }
                        Err(e) => {
                            ended = Some(Error::Protocol(e.0));
                            break;
                        }
                    }
                }
                if let Some(e) = ended {
                    break e;
                }
            }
            () = wake => {
                if ping_out.is_some() {
                    break Error::ConnectionLost("the relay did not answer our ping".into());
                }
                next_req += 1;
                match write_control(&mut stream, control::MT_PING, &control::ping(next_req)).await {
                    Ok(()) => {
                        last_sent = Instant::now();
                        ping_out = Some((next_req, Instant::now() + ping_timeout));
                    }
                    Err(e) => break e,
                }
            }
        }
    };
    shared.dead.store(true, Ordering::Release);
    log_failure(
        "using the control connection to the relay (it has ended)",
        &end,
    );
    for p in pending {
        let _ = p.reply.send(Err(clone_error(&end)));
    }
}

/// The few error kinds the task can end with, copied for each waiting request.
fn clone_error(e: &Error) -> Error {
    match e {
        Error::RelayRefused(t) => Error::RelayRefused(t.clone()),
        Error::Protocol(t) => Error::Protocol(t.clone()),
        other => Error::ConnectionLost(match other {
            Error::ConnectionLost(t) => t.clone(),
            o => o.to_string(),
        }),
    }
}

struct Ctx<'a> {
    pending: &'a mut Vec<Pending>,
    ping_out: &'a mut Option<(u64, Instant)>,
    last_sent: &'a mut Instant,
}

impl Ctx<'_> {
    /// `msg.int(1) in (req_id, None)` of `_await_control`: a reply without an id answers the
    /// oldest waiter for that kind of reply.
    fn deliver(&mut self, want: u8, req_id: Option<u64>, message: Incoming) {
        if let Some(i) = self
            .pending
            .iter()
            .position(|p| p.want == want && req_id.is_none_or(|r| r == p.req_id))
        {
            let _ = self.pending.remove(i).reply.send(Ok(message));
        } else {
            tracing::debug!("ignoring a reply of type {want} that nobody waits for");
        }
    }
}

/// `_handle_control` and the reply matching of `_await_control` (client.py:145-180). An error
/// ends the session.
async fn handle_frame(
    stream: &mut TlsStream<WireStream>,
    tag: u8,
    payload: &[u8],
    ctx: &mut Ctx<'_>,
) -> Result<(), Error> {
    log_control_frame("received", tag, payload.len());
    let message = control::parse(tag, payload)?;
    if !matches!(message, Incoming::Ping { .. } | Incoming::PingReply { .. }) {
        tracing::info!("the relay says: {}", describe_incoming(&message));
    }
    match message {
        Incoming::Ping { id } => {
            write_control(stream, control::MT_PING_REPLY, &control::ping_reply(id)).await?;
            *ctx.last_sent = Instant::now();
        }
        Incoming::IncomingCall { id } => {
            // We never accept calls; say so instead of leaving the relay waiting.
            let reply = control::incoming_call_reply(id);
            write_control(stream, control::MT_INCOMING_CALL_REPLY, &reply).await?;
            *ctx.last_sent = Instant::now();
        }
        Incoming::Bye { reason, text } => {
            return Err(Error::RelayRefused(format!(
                "the relay ended the session ({}{})",
                control::bye_reason_name(reason),
                text.map(|t| format!(": {t}")).unwrap_or_default()
            )));
        }
        Incoming::Reconnect => {
            return Err(Error::RelayRefused(
                "the relay asked us to reconnect".into(),
            ));
        }
        Incoming::PingReply { id } => {
            if ctx
                .ping_out
                .is_some_and(|(want, _)| id.is_none_or(|i| i == want))
            {
                *ctx.ping_out = None;
            }
        }
        Incoming::PlaceCallReply(r) => {
            let id = r.req_id;
            ctx.deliver(
                control::MT_PLACE_CALL_REPLY,
                id,
                Incoming::PlaceCallReply(r),
            );
        }
        Incoming::PlacePairingCallReply(r) => {
            let id = r.req_id;
            ctx.deliver(
                control::MT_PLACE_PAIRING_CALL_REPLY,
                id,
                Incoming::PlacePairingCallReply(r),
            );
        }
        Incoming::WhitelistReply { req_id } => {
            ctx.deliver(
                control::MT_SET_PEER_WHITELIST_REPLY,
                req_id,
                Incoming::WhitelistReply { req_id },
            );
        }
        Incoming::Handshake | Incoming::Other(_) => {}
    }
    Ok(())
}

// --------------------------------------------------------------------------------- the hop

/// How the TLS session with the controller is to be checked.
#[derive(Debug, Clone)]
pub enum Trust {
    /// The controller's key is known: the SubjectPublicKeyInfo must be exactly this, and the
    /// certificate's key identifier must be this peer ID (`aa:bb:..`).
    Pinned { spki: Vec<u8>, peer_id: String },
    /// Pairing: learn the key (it is authenticated by the PACE exchange that follows).
    Learn,
}

/// The plain hop (`_connect_router`, client.py:314-357): connect, `Handshake`, wait for `GoAhead`.
/// Returns the connection and the bytes that came after the `GoAhead` frame (the start of TLS).
pub(crate) async fn hop(
    host: &str,
    port: u16,
    token: &[u8],
    t: &Timeouts,
    recorder: Option<&WireRecorder>,
) -> Result<(WireStream, Vec<u8>), Error> {
    tracing::info!("router {host}:{port}: opening a TCP connection");
    let mut tcp = tcp_connect(
        host,
        port,
        t.connect,
        recorder.map(|r| (r, ConnKind::Router)),
    )
    .await
    .map_err(|e| Error::Tunnel(format!("router {host}:{port}: {e}")))
    .inspect_err(|e| {
        log_failure(
            &format!("opening the TCP connection to the router {host}:{port}"),
            e,
        );
    })?;
    tracing::info!("router {host}:{port}: TCP connection open");
    let hello = encode_tagged(RMT_HANDSHAKE, &routing::handshake(token))?;
    tracing::info!(
        "router {host}:{port}: sending the routing handshake (frame of {} bytes, token {} bytes)",
        hello.len(),
        token.len()
    );
    timeout(t.request, tcp.write_all(&hello))
        .await
        .map_err(|_| Error::Timeout("sending the routing handshake"))
        .and_then(|r| r.map_err(|e| Error::Tunnel(format!("router {host}:{port}: {e}"))))
        .inspect_err(|e| {
            log_failure(
                &format!("sending the routing handshake to {host}:{port}"),
                e,
            )
        })?;
    let mut buf = FrameBuffer::new();
    let mut holds = 0usize;
    for _ in 0..MAX_ROUTING_HOLDS {
        let step = timeout(t.routing_step, async {
            loop {
                if let Some(frame) = buf.next_tagged()? {
                    return Ok::<_, Error>(frame);
                }
                let mut chunk = [0u8; 4096];
                let n = tcp
                    .read(&mut chunk)
                    .await
                    .map_err(|e| Error::Tunnel(format!("router {host}:{port}: {e}")))?;
                if n == 0 {
                    return Err(Error::Tunnel("the router closed the connection".into()));
                }
                buf.extend(&chunk[..n]);
            }
        })
        .await
        .map_err(|_| Error::Timeout("waiting for the router to let us through"))
        .and_then(|r| r);
        let (tag, payload) = step.inspect_err(|e| {
            log_failure(
                &format!(
                    "waiting for the router {host}:{port} to let us through (after {holds} PleaseHold frame(s))"
                ),
                e,
            );
        })?;
        tracing::debug!(
            "router {host}:{port}: frame received: tag {tag} ({}), payload {} bytes",
            routing::tag_name(tag),
            payload.len()
        );
        match routing::parse(tag, &payload).inspect_err(|e| {
            log_failure("reading a frame from the router", e);
        })? {
            routing::Reply::GoAhead => {
                let rest = buf.into_rest();
                tracing::info!(
                    "router {host}:{port}: GoAhead received after {holds} PleaseHold frame(s); {} byte(s) arrived after it, before TLS starts",
                    rest.len()
                );
                return Ok((tcp, rest));
            }
            routing::Reply::Error(code) => {
                let e = Error::Routing {
                    code,
                    text: routing::error_name(code),
                };
                log_failure(
                    &format!("being let through by the router {host}:{port}"),
                    &e,
                );
                return Err(e);
            }
            routing::Reply::Wait => {
                if tag == routing::RMT_PLEASE_HOLD {
                    holds += 1;
                }
            }
        }
    }
    let e = Error::Tunnel("the controller did not answer the call".into());
    log_failure(
        &format!("waiting for the router {host}:{port} ({holds} PleaseHold frame(s), no GoAhead)"),
        &e,
    );
    Err(e)
}

/// The TLS handshake with the controller on a connection the router has let through.
pub(crate) async fn tls_to_controller(
    tcp: WireStream,
    rest: Vec<u8>,
    identity: &Arc<Identity>,
    trust: &Trust,
    t: &Timeouts,
) -> Result<TlsStream<WireStream>, Error> {
    let policy = match trust {
        Trust::Pinned { spki, .. } => PeerPolicy::Pinned(spki.clone()),
        Trust::Learn => PeerPolicy::AcceptAndReport,
    };
    let mut config = TlsConfig::new(Profile::App, policy).with_identity(identity.clone());
    config.initial_data = rest;
    tracing::info!(
        "starting the TLS handshake with the controller (app profile, {})",
        match trust {
            Trust::Pinned { .. } => "its key must match the one we paired with",
            Trust::Learn => "pairing: its key is learnt here and checked by PACE after",
        }
    );
    let stream = match timeout(t.tls_handshake, TlsStream::connect(tcp, config)).await {
        Err(_) => {
            let e = Error::Timeout("during the TLS handshake with the controller");
            log_failure("the TLS handshake with the controller", &e);
            return Err(e);
        }
        Ok(Err(TlsError::PeerNotPinned {
            presented_spki_sha256,
        })) => {
            let e = Error::WrongController(format!(
                "its public key info has SHA-256 {presented_spki_sha256}"
            ));
            log_failure("the TLS handshake with the controller", &e);
            return Err(e);
        }
        Ok(Err(e)) => {
            log_failure("the TLS handshake with the controller", &e);
            return Err(Error::Tunnel(format!(
                "TLS handshake with the controller failed: {e}"
            )));
        }
        Ok(Ok(s)) => s,
    };
    log_tls("controller", &stream, true);
    if let Trust::Pinned { peer_id, .. } = trust {
        let presented = stream.peer_certificate().peer_id();
        if presented != *peer_id {
            let e =
                Error::WrongController(format!("its key identifier is {presented}, not {peer_id}"));
            log_failure("checking the controller's key identifier", &e);
            return Err(e);
        }
        tracing::info!("the controller's key and key identifier are the ones we paired with");
    }
    Ok(stream)
}

/// Open a tunnel: place the call, then try each router in order (client.py:260-312). A pinned
/// controller that presents another key stops everything at once.
pub(crate) async fn open_tunnel(
    control: &Control,
    identity: &Arc<Identity>,
    peer_id: &str,
    trust: &Trust,
    t: &Timeouts,
) -> Result<TlsStream<WireStream>, Error> {
    // A relay that does not answer the call at all is, most likely, a connection that has died
    // without telling us (a NAT forgetting it, say); the error says so, and the caller should replace it.
    tracing::info!("asking the relay to place a call to the controller {peer_id}");
    let routing = match control.place_call(peer_id).await.inspect_err(|e| match e {
        // Normal and expected: the controller drops off the relay for a minute or two every few
        // hours. Not a warning.
        Error::PeerNotAvailable(_) => tracing::info!("{e}"),
        _ => log_failure("asking the relay to place the call", e),
    }) {
        Err(Error::Timeout(_)) => {
            return Err(Error::ConnectionLost(
                "the relay did not answer the call; the connection to it is presumed dead".into(),
            ));
        }
        other => other?,
    };
    let mut last = None;
    for router in &routing.routers {
        let attempt = async {
            let (tcp, rest) = hop(
                &router.host,
                router.port,
                &routing.token,
                t,
                control.recorder.as_ref(),
            )
            .await?;
            tls_to_controller(tcp, rest, identity, trust, t).await
        };
        match attempt.await {
            Ok(stream) => {
                tracing::info!(
                    "tunnel to the controller open via {}:{}",
                    router.host,
                    router.port
                );
                return Ok(stream);
            }
            Err(e @ Error::WrongController(_)) => return Err(e),
            Err(e) => {
                tracing::warn!(
                    "router {}:{} did not work out: {}",
                    router.host,
                    router.port,
                    error_chain(&e)
                );
                last = Some(e);
            }
        }
    }
    Err(last.unwrap_or_else(|| Error::Tunnel("no router".into())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::curve::rand_core::UnwrapErr;
    use crate::tls::testing::{ServerConfig, TestServer};
    use std::time::SystemTime;
    use tokio::net::{TcpListener, TcpStream};

    fn identity(name: &str) -> Arc<Identity> {
        let mut rng = UnwrapErr(getrandom::SysRng);
        Arc::new(Identity::generate(&mut rng, name, SystemTime::now()).unwrap())
    }

    /// A controller that presents `controller`, for one connection.
    async fn serve_once(controller: Arc<Identity>) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut cfg = ServerConfig::real_controller(controller);
            cfg.request_client_certificate = true;
            if let Ok(mut conn) = TestServer::accept(tcp, cfg).await {
                let mut b = [0u8; 1];
                let _ = conn.read(&mut b).await;
            }
        });
        addr
    }

    // ---- certificates made to tell the two checks apart

    /// DER length bytes.
    fn der_len(n: usize) -> Vec<u8> {
        if n < 128 {
            vec![n as u8]
        } else if n < 256 {
            vec![0x81, n as u8]
        } else {
            vec![0x82, (n >> 8) as u8, n as u8]
        }
    }

    /// The (header length, content length) of the DER element at the start of `der`.
    fn tlv(der: &[u8]) -> (usize, usize) {
        match der[1] {
            n if n < 128 => (2, usize::from(n)),
            0x81 => (3, usize::from(der[2])),
            0x82 => (4, usize::from(der[2]) << 8 | usize::from(der[3])),
            other => panic!("unexpected DER length byte {other:#x}"),
        }
    }

    /// A certificate signed by `signer`'s key that carries `signer`'s public key, but whose
    /// SubjectKeyIdentifier is the one of `donor`: the same certificate as `signer`'s own, with the
    /// 20 identifier bytes swapped and the signature made again (built by hand from the DER).
    fn with_identifier_of(signer: &Identity, donor: &Identity) -> Arc<Identity> {
        let der = signer.certificate().der();
        let (outer_head, _) = tlv(der);
        let rest = &der[outer_head..];
        let (tbs_head, tbs_len) = tlv(rest);
        let mut tbs = rest[..tbs_head + tbs_len].to_vec();
        let after_tbs = &rest[tbs_head + tbs_len..];
        let (alg_head, alg_len) = tlv(after_tbs);
        let sig_alg = after_tbs[..alg_head + alg_len].to_vec();

        let old = signer
            .certificate()
            .subject_key_identifier()
            .unwrap()
            .to_vec();
        let new = donor
            .certificate()
            .subject_key_identifier()
            .unwrap()
            .to_vec();
        assert_eq!(old.len(), 20);
        let at = tbs
            .windows(20)
            .position(|w| w == old.as_slice())
            .expect("the identifier is in the certificate");
        tbs[at..at + 20].copy_from_slice(&new);

        let signature = signer.key().sign(crate::curve::HashAlg::Sha256, &tbs);
        let mut bits = vec![0x03];
        bits.extend(der_len(signature.len() + 1));
        bits.push(0);
        bits.extend(&signature);
        let mut body = tbs;
        body.extend(sig_alg);
        body.extend(bits);
        let mut forged = vec![0x30];
        forged.extend(der_len(body.len()));
        forged.extend(body);

        let pem = crate::cert::pem_encode("CERTIFICATE", &forged);
        Arc::new(Identity::from_pem(&pem, &signer.key_pem()).expect("a usable identity"))
    }

    async fn try_pinned(
        server: Arc<Identity>,
        pinned_spki: Vec<u8>,
        pinned_peer_id: String,
    ) -> Result<(), Error> {
        let me = identity("me");
        let addr = serve_once(server).await;
        let tcp = WireStream::plain(TcpStream::connect(addr).await.unwrap());
        let trust = Trust::Pinned {
            spki: pinned_spki,
            peer_id: pinned_peer_id,
        };
        tls_to_controller(tcp, vec![], &me, &trust, &Timeouts::default())
            .await
            .map(|_| ())
    }

    /// Each of the two checks on its own: with the other one made to pass, the one under test
    /// still refuses.
    #[tokio::test]
    async fn the_pin_and_the_key_identifier_each_refuse_on_their_own() {
        let (controller, impostor) = (identity("CC"), identity("impostor"));
        let spki = controller.certificate().spki_der().to_vec();
        let id = controller.certificate().peer_id();

        // Another key in a certificate that claims the controller's key identifier: the
        // identifier check would pass, so only the pin can refuse it.
        let forged = with_identifier_of(&impostor, &controller);
        assert_eq!(
            forged.certificate().peer_id(),
            id,
            "the identifier is copied"
        );
        assert_ne!(forged.certificate().spki_der(), spki.as_slice());
        let err = try_pinned(forged.clone(), spki.clone(), id.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(&err, Error::WrongController(m) if m.contains("SHA-256")),
            "the pin must refuse: {err}"
        );
        // Proof that it was the pin: pinned to the forged key, the same certificate is accepted
        // (its identifier is the stored one).
        try_pinned(
            forged.clone(),
            forged.certificate().spki_der().to_vec(),
            id.clone(),
        )
        .await
        .expect("the identifier alone does not refuse it");

        // The controller's own key in a certificate with another key identifier: the pin passes,
        // so only the identifier check can refuse it.
        let relabelled = with_identifier_of(&controller, &impostor);
        assert_eq!(relabelled.certificate().spki_der(), spki.as_slice());
        let err = try_pinned(relabelled.clone(), spki.clone(), id.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(&err, Error::WrongController(m) if m.contains("key identifier")),
            "the identifier check must refuse: {err}"
        );
        // And it was that check: told the identifier it carries, the same certificate is accepted.
        try_pinned(
            relabelled.clone(),
            spki.clone(),
            relabelled.certificate().peer_id(),
        )
        .await
        .expect("the pin alone does not refuse it");

        // Both right: accepted.
        try_pinned(controller.clone(), spki, id)
            .await
            .expect("accepted");
    }

    /// Bytes worked out by hand from `client.py:326-334` (and the spec, section 3): the routing
    /// handshake for the token "tok", as it goes out on the wire.
    #[tokio::test]
    async fn the_routing_handshake_on_the_wire() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut got = vec![0u8; 26];
            tcp.read_exact(&mut got).await.unwrap();
            // PleaseHold (empty), then GoAhead.
            let mut reply = vec![0, 1, 1, 0, 10, 2, 0x0A, 7];
            reply.extend(b"tlsv1_2");
            tcp.write_all(&reply).await.unwrap();
            got
        });
        let t = Timeouts::default();
        let (_tcp, rest) = hop("127.0.0.1", addr.port(), b"tok", &t, None)
            .await
            .unwrap();
        assert!(rest.is_empty());
        let want: Vec<u8> = vec![
            0x00, 0x18, // 24 bytes follow: the tag and 23 of protobuf
            0x00, // routing tag 0: Handshake
            0x0D, 0x95, 0x8C, 0x9D, 0xF0, // field 1, fixed32: 0xF09D8C95 little-endian
            0x10, 0x01, // field 2, varint 1
            0x18, 0x00, // field 3, varint 0
            0x22, 0x03, b't', b'o', b'k', // field 4, bytes: the token
            0x2A, 0x07, b't', b'l', b's', b'v', b'1', b'_', b'2', // field 5: "tlsv1_2"
        ];
        assert_eq!(router.await.unwrap(), want);
    }

    #[tokio::test]
    async fn the_certificates_key_identifier_must_be_the_stored_peer_id() {
        let (controller, me) = (identity("CC"), identity("me"));
        let spki = controller.certificate().spki_der().to_vec();
        let t = Timeouts::default();

        // The right key but a peer ID that is not its identifier: refused, and the message says so.
        let addr = serve_once(controller.clone()).await;
        let tcp = WireStream::plain(TcpStream::connect(addr).await.unwrap());
        let trust = Trust::Pinned {
            spki: spki.clone(),
            peer_id: vec!["11"; 20].join(":"),
        };
        let err = tls_to_controller(tcp, vec![], &me, &trust, &t)
            .await
            .err()
            .unwrap();
        assert!(
            matches!(&err, Error::WrongController(m) if m.contains("key identifier")),
            "{err}"
        );

        // The same with the right peer ID is accepted.
        let addr = serve_once(controller.clone()).await;
        let tcp = WireStream::plain(TcpStream::connect(addr).await.unwrap());
        let trust = Trust::Pinned {
            spki,
            peer_id: controller.certificate().peer_id(),
        };
        tls_to_controller(tcp, vec![], &me, &trust, &t)
            .await
            .expect("accepted");

        // Another key altogether is refused by the pin, before any key identifier is looked at.
        let addr = serve_once(identity("impostor")).await;
        let tcp = WireStream::plain(TcpStream::connect(addr).await.unwrap());
        let trust = Trust::Pinned {
            spki: controller.certificate().spki_der().to_vec(),
            peer_id: controller.certificate().peer_id(),
        };
        let err = tls_to_controller(tcp, vec![], &me, &trust, &t)
            .await
            .err()
            .unwrap();
        assert!(
            matches!(&err, Error::WrongController(m) if m.contains("SHA-256")),
            "{err}"
        );
    }
}
