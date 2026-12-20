//! The part of the bridge that talks to the controller.
//!
//! [`Bridge::start`] spawns one task that owns the [`Source`] (the client of the controller).
//! It polls the rooms, and it does the writes that the MQTT side and the [`crate::Heating`]
//! handle ask for. What it knows it publishes as a [`Snapshot`] on a `watch` channel; everything
//! else only reads that. The controller allows few connections, so there is one bridge per
//! controller and every call goes through its task, one at a time.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::hash::{BuildHasher, Hasher};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use danfoss_link::control::{Applied, Needs, Snapshot as Reads, Verdict, Write};
use danfoss_link::{Client, ClientOptions, Credentials, Error, Room};
use tokio::sync::{Notify, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout};

use super::changes;
use super::controls::{self, ControlKey, Done, Failed, Outcome, Wanted};
use super::extras::Extras;
pub use super::extras::{Extra, ExtraAnswer, ExtraConfig};
use super::house::HouseView;
use super::last_command::{self, CommandReport, CommandState, HOME_ASSISTANT};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Where the rooms come from and where a setpoint goes: the client of the controller, or in
/// tests something that plays it.
pub trait Source: Send + 'static {
    fn rooms(&mut self) -> BoxFuture<'_, Result<Vec<Room>, Error>>;
    fn set_setpoint(&mut self, room_id: i64, celsius: f64) -> BoxFuture<'_, Result<(), Error>>;
    /// Forget the connection (closing it politely if it can be): the next call starts a
    /// fresh one.
    fn reopen(&mut self) -> BoxFuture<'_, ()>;
    /// The program is ending: close the connection politely.
    fn close(&mut self) -> BoxFuture<'_, ()> {
        self.reopen()
    }
    /// Does this source answer [`extra`](Self::extra)? Only the real client does, and only
    /// when it was asked to ([`ClientSource::with_extras`]); a source that does not reads
    /// nothing but the rooms.
    fn reads_extras(&self) -> bool {
        false
    }
    /// One of the reads besides the rooms (system, status, modes, alarms, the living zone, the
    /// temperature settings, one room with its schedule): all are `GET`s.
    fn extra(&mut self, _what: Extra) -> BoxFuture<'_, Result<ExtraAnswer, Error>> {
        Box::pin(async {
            Err(Error::Protocol(
                "this source does not read the extras".to_owned(),
            ))
        })
    }
    /// The real time now, for measuring how far the controller's clock is off. A test gives
    /// its own.
    fn wall_clock(&self) -> SystemTime {
        SystemTime::now()
    }
    /// The reads a control is planned, verified and refreshed from (`GET`s only, and the system
    /// info, which holds the controller's clock). The real client does; the stand-ins of the
    /// older tests do not, and then a control is refused with that as the reason.
    fn read_for(&mut self, _needs: &Needs) -> BoxFuture<'_, Result<Reads, Error>> {
        Box::pin(async {
            Err(Error::Protocol(
                "this source does not read for controls".to_owned(),
            ))
        })
    }
    /// Sends one checked write, once, as the client's `apply` does: never again when the outcome
    /// is unknown.
    fn apply(
        &mut self,
        _write: &Write,
        _ctx: &danfoss_link::control::Context,
    ) -> BoxFuture<'_, Result<Applied, Error>> {
        Box::pin(async {
            Err(Error::Protocol(
                "this source does not send controls".to_owned(),
            ))
        })
    }
}

/// The real source: one [`Client`], made on the first call (the client itself connects on its
/// first request) and made again only when [`reopen`](Source::reopen) says it is worth it.
pub struct ClientSource {
    credentials: Credentials,
    options: ClientOptions,
    client: Option<Client>,
    extras: bool,
    wall_clock: Option<Arc<dyn Fn() -> SystemTime + Send + Sync>>,
}

impl ClientSource {
    #[must_use]
    pub fn new(credentials: Credentials, options: ClientOptions) -> Self {
        Self {
            credentials,
            options,
            client: None,
            extras: false,
            wall_clock: None,
        }
    }

    /// Also answers the extra reads ([`Source::extra`]): system, status, modes, alarms and, now
    /// and then, the zone, the settings and each room's schedule. Off by default.
    #[must_use]
    pub fn with_extras(mut self) -> Self {
        self.extras = true;
        self
    }

    /// Measures the controller's clock against this instead of the system clock (for tests).
    #[must_use]
    pub fn with_wall_clock(
        mut self,
        clock: impl Fn() -> SystemTime + Send + Sync + 'static,
    ) -> Self {
        self.wall_clock = Some(Arc::new(clock));
        self
    }

    fn client(&mut self) -> &mut Client {
        let (credentials, options) = (&self.credentials, &self.options);
        self.client
            .get_or_insert_with(|| Client::new(credentials.clone(), options.clone()))
    }
}

impl Source for ClientSource {
    fn rooms(&mut self) -> BoxFuture<'_, Result<Vec<Room>, Error>> {
        Box::pin(async move { self.client().rooms().await })
    }

    fn set_setpoint(&mut self, room_id: i64, celsius: f64) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { self.client().set_room_setpoint(room_id, celsius).await })
    }

    fn reopen(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(client) = self.client.take() {
                client.close().await;
            }
        })
    }

    fn reads_extras(&self) -> bool {
        self.extras
    }

    fn extra(&mut self, what: Extra) -> BoxFuture<'_, Result<ExtraAnswer, Error>> {
        Box::pin(async move {
            let client = self.client();
            match what {
                Extra::Info => client.system_info().await.map(ExtraAnswer::Info),
                Extra::Status => client.system_status().await.map(ExtraAnswer::Status),
                Extra::Modes => client.modes().await.map(ExtraAnswer::Modes),
                Extra::Alarms => client.alarms().await.map(ExtraAnswer::Alarms),
                Extra::Zones => client.zones().await.map(ExtraAnswer::Zones),
                Extra::Settings => client
                    .temperature_settings()
                    .await
                    .map(ExtraAnswer::Settings),
                Extra::Room(id) => client
                    .room(id)
                    .await
                    .map(|room| ExtraAnswer::Room(Box::new(room))),
            }
        })
    }

    fn wall_clock(&self) -> SystemTime {
        self.wall_clock
            .as_ref()
            .map_or_else(SystemTime::now, |clock| clock())
    }

    fn read_for(&mut self, needs: &Needs) -> BoxFuture<'_, Result<Reads, Error>> {
        let now = self.wall_clock();
        let needs = needs.clone();
        Box::pin(async move { self.client().read_snapshot(&needs, now).await })
    }

    fn apply(
        &mut self,
        write: &Write,
        ctx: &danfoss_link::control::Context,
    ) -> BoxFuture<'_, Result<Applied, Error>> {
        let (write, ctx) = (write.clone(), ctx.clone());
        Box::pin(async move { self.client().apply(&write, &ctx).await })
    }
}

/// What a failure of the controller connection is called in the log and in the summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    RelayUnreachable,
    RelayRefused,
    PeerNotAvailable,
    Routing,
    Tunnel,
    WrongController,
    Request,
    Protocol,
    ConnectionLost,
    Timeout,
    Other,
}

impl Kind {
    #[must_use]
    pub fn of(error: &Error) -> Self {
        match error {
            Error::RelayUnreachable(_) => Self::RelayUnreachable,
            Error::RelayRefused(_) => Self::RelayRefused,
            Error::PeerNotAvailable(_) => Self::PeerNotAvailable,
            Error::Routing { .. } => Self::Routing,
            Error::Tunnel(_) => Self::Tunnel,
            Error::WrongController(_) => Self::WrongController,
            Error::Request { .. } => Self::Request,
            Error::Protocol(_) => Self::Protocol,
            Error::ConnectionLost(_) => Self::ConnectionLost,
            Error::Timeout(_) => Self::Timeout,
            _ => Self::Other,
        }
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::RelayUnreachable => "relay unreachable",
            Self::RelayRefused => "relay refused",
            Self::PeerNotAvailable => "controller not on the relay",
            Self::Routing => "routing failed",
            Self::Tunnel => "tunnel failed",
            Self::WrongController => "wrong controller",
            Self::Request => "controller answered with an error",
            Self::Protocol => "unexpected answer",
            Self::ConnectionLost => "connection lost",
            Self::Timeout => "timeout",
            Self::Other => "other",
        }
    }
}

/// How the bridge polls and writes. [`Timing::new`] has the production values.
///
/// # How often the relay is asked (the hard floor)
///
/// Every call to the controller goes through the one task of [`Bridge`], one at a time, and a
/// call that failed raises a **gate** that nothing passes until it is open again: a poll, a
/// write and a read-back all wait for it. The gate opens `retry_first` after the first failure
/// of a run (15 s: never more often than that), twice as long after each further failure up
/// to `retry_max` (10 minutes), and `peer_retry_max` for "the controller is not on the relay"
/// (which is one message on a connection that is already up). A random part of up to `jitter`
/// is *added*, never taken away, so that the floor holds. One success closes the gate and
/// starts the count again. Polls are `poll` apart, counted from the end of the last call: a
/// slow answer or an outage never causes a burst afterwards.
#[derive(Debug, Clone)]
pub struct Timing {
    /// Between two polls of the rooms.
    pub poll: Duration,
    /// The shortest time between a failed call and the next one (the floor).
    pub retry_first: Duration,
    /// The longest the gate stays shut after a failure (long outages).
    pub retry_max: Duration,
    /// The same for "not on the relay".
    pub peer_retry_max: Duration,
    /// Up to this fraction of the wait is added at random (0.25: up to a quarter more).
    pub jitter: f64,
    /// At most one write per room in this time; later commands replace the one waiting.
    pub write_gap: Duration,
    /// A command that has waited longer than this is dropped, not sent: a stale setpoint is
    /// worse than none.
    pub max_command_age: Duration,
    /// After a write the rooms are read again after this long.
    pub readback: Duration,
    /// "Not on the relay" is expected for a minute or two; a warning only after this.
    pub peer_warn_after: Duration,
}

impl Timing {
    #[must_use]
    pub fn new(poll: Duration) -> Self {
        Self {
            poll,
            retry_first: Duration::from_secs(15),
            retry_max: Duration::from_secs(600),
            peer_retry_max: (poll * 2).max(Duration::from_secs(60)),
            jitter: 0.25,
            write_gap: Duration::from_secs(30),
            max_command_age: Duration::from_secs(5 * 60),
            readback: Duration::from_secs(3),
            peer_warn_after: Duration::from_secs(10 * 60),
        }
    }

    /// How long the gate stays shut after the `failures`th failure in a row (1 for the
    /// first), without the random part.
    #[must_use]
    pub fn retry_after(&self, failures: u32, peer_not_available: bool) -> Duration {
        let doublings = failures.saturating_sub(1).min(20);
        let cap = if peer_not_available {
            self.peer_retry_max
        } else {
            self.retry_max
        };
        self.retry_first
            .saturating_mul(1 << doublings)
            .min(cap.max(self.retry_first))
    }
}

/// How the controls (everything but the climate entities' targets) are written. The defaults
/// are the production values, [`Bridge::set_control_timing`] changes them (tests).
#[derive(Debug, Clone)]
pub struct ControlTiming {
    /// At least this long between two writes of controls (any two, so a burst of different
    /// controls is spread out too). A room's target written by a program also keeps
    /// [`Timing::write_gap`] for that room, the climate entity's rule.
    pub gap: Duration,
    /// A control command that cannot be sent within this long of arriving is dropped, never sent
    /// late: a pause or a vacation must not start minutes after it was asked for.
    pub deadline: Duration,
    /// Reads made for an earlier control are used again for the next one up to this age (and
    /// not after a poll, which may have seen something new). See [`CONTROL_READS_MAX_AGE`].
    pub reads_max_age: Duration,
}

/// Why every command is refused when the bridge is read-only (`DANFOSS_READ_ONLY`).
pub const READ_ONLY: &str =
    "the bridge is read-only (DANFOSS_READ_ONLY is set): nothing is sent to the controller";

/// The production values of [`ControlTiming`].
pub const CONTROL_GAP: Duration = Duration::from_secs(5);
pub const CONTROL_DEADLINE: Duration = Duration::from_secs(30);
/// How old a read made for an earlier control may be to plan the next one: about the gap between
/// two controls in a row (their read-back is the next one's read).
pub const CONTROL_READS_MAX_AGE: Duration = Duration::from_secs(10);
impl Default for ControlTiming {
    fn default() -> Self {
        Self {
            gap: CONTROL_GAP,
            deadline: CONTROL_DEADLINE,
            reads_max_age: CONTROL_READS_MAX_AGE,
        }
    }
}

/// Seconds since 1970 of a moment.
fn unix_seconds(at: SystemTime) -> i64 {
    at.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

/// A fraction in `0..1` that is not predictable (std's randomly keyed hasher).
fn random_fraction() -> f64 {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(COUNT.fetch_add(1, Ordering::Relaxed));
    // 53 bits, the width of an f64's mantissa; the shifted value is below 2^53, so it is exact.
    #[allow(clippy::cast_precision_loss)]
    {
        (hasher.finish() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// What the bridge is started with.
#[derive(Debug, Clone)]
pub struct Config {
    /// Nothing is ever written to the controller: every command is refused (and the client is
    /// read-only too).
    pub read_only: bool,
    /// How the bridge polls and writes.
    pub timing: Timing,
}

/// What a write came to.
#[derive(Debug, Clone, PartialEq)]
pub enum WriteOutcome {
    /// The controller accepted it (what it now says comes with the next read).
    Done,
    /// The request was written, then the connection failed: it may have happened.
    Unknown(String),
    /// Nothing was sent, or the controller said no.
    Failed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct WriteReport {
    /// Counts up with every write, so a report is seen once.
    pub seq: u64,
    pub room_id: i64,
    pub celsius: f64,
    pub outcome: WriteOutcome,
}

/// A control (anything but a climate target) that came to an end, so that the entity of it can
/// show what the controller says again.
#[derive(Debug, Clone, PartialEq)]
pub struct ControlReport {
    /// Counts up with every report, so a report is seen once.
    pub seq: u64,
    pub key: ControlKey,
    /// It took effect, or the controller was so already: nothing to put right.
    pub ok: bool,
}

/// What the controller connection is failing with, if it is.
#[derive(Debug, Clone, PartialEq)]
pub struct Failing {
    pub kind: Kind,
    /// Since the first failure of this outage.
    pub since: Instant,
}

/// What the bridge knows now.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// Counts up with every change.
    pub rev: u64,
    /// The rooms as of the last successful poll (kept through an outage).
    pub rooms: Vec<Room>,
    /// When that poll was.
    pub read_at: Option<Instant>,
    pub failing: Option<Failing>,
    /// The last control that came to an end (see [`ControlReport`]).
    pub control: Option<ControlReport>,
    /// Set for good when the controller presented another key: nothing is read or written
    /// any more.
    pub halted: Option<String>,
    pub write: Option<WriteReport>,
    /// What came of the last command from Home Assistant (see [`last_command`]); `None` until
    /// there is one since the program started.
    pub command: Option<CommandReport>,
    /// When (seconds since 1970, UTC) the rooms were last read successfully.
    pub read_unix: Option<i64>,
}

/// Counted since the bridge started.
#[derive(Debug, Clone, Default)]
pub struct Stats {
    /// When the bridge started.
    pub started: Option<Instant>,
    pub polls_ok: u64,
    pub polls_failed: BTreeMap<Kind, u64>,
    pub longest_outage: Duration,
    /// Time of finished runs of "not on the relay".
    pub off_relay: Duration,
    peer_run_start: Option<Instant>,
    outage_start: Option<Instant>,
    /// Reads besides the rooms that worked, and the ones that failed (by what they read).
    pub extras_ok: u64,
    pub extras_failed: BTreeMap<String, u64>,
    /// The lowest and the highest outdoor temperature read.
    pub outdoor_range: Option<(f64, f64)>,
}

impl Stats {
    #[must_use]
    pub fn polls_failed_total(&self) -> u64 {
        self.polls_failed.values().sum()
    }

    #[must_use]
    pub fn extras_failed_total(&self) -> u64 {
        self.extras_failed.values().sum()
    }

    /// The longest outage, an outage that is still going on included.
    #[must_use]
    pub fn longest_outage_at(&self, now: Instant) -> Duration {
        let current = self.outage_start.map_or(Duration::ZERO, |s| now - s);
        self.longest_outage.max(current)
    }

    /// Time the controller was not on the relay, a run that is still going on included.
    #[must_use]
    pub fn off_relay_at(&self, now: Instant) -> Duration {
        self.off_relay + self.peer_run_start.map_or(Duration::ZERO, |s| now - s)
    }

    fn note_peer(&mut self, now: Instant, not_on_relay: bool) {
        match (not_on_relay, self.peer_run_start) {
            (true, None) => self.peer_run_start = Some(now),
            (false, Some(start)) => {
                self.off_relay += now - start;
                self.peer_run_start = None;
            }
            _ => {}
        }
    }
}

/// How long the tunnel to the controller may sit unused before a fresh one is opened. Longer
/// than the longest poll interval in normal use (60 s), shorter than the controller's own limit.
pub const TUNNEL_IDLE_LIMIT: Duration = Duration::from_secs(120);

/// The options of the real client: **`read_only` is the bridge's own `read_only`**, so that a
/// read-only bridge cannot write even through a bug (the client refuses any request but a
/// `GET`).
#[must_use]
pub fn client_options(read_only: bool, relay: Option<danfoss_link::RelayOptions>) -> ClientOptions {
    let mut options = ClientOptions {
        read_only,
        // The tunnel to the controller is kept between the polls: the controller closes a
        // tunnel after a few minutes of silence, and the client looks before each request
        // whether it has. With the client's own default (50 s) every poll would place a new
        // call through the relay and do a new handshake with the controller.
        tunnel_idle_limit: TUNNEL_IDLE_LIMIT,
        ..ClientOptions::default()
    };
    // The relay cuts a control connection that has sent nothing for five minutes, without a
    // goodbye; one that pings every 108 s, as the vendor's app does, stays open. Every new
    // tunnel needs a control connection, so the bridge pings.
    options.relay.client_ping = Some(danfoss_link::relay::SPEC_PING_INTERVAL);
    if let Some(relay) = relay {
        options.relay = relay;
    }
    options
}

/// A command that waits for its turn: the setpoint, and when it was asked for.
#[derive(Debug, Clone, Copy)]
struct Command {
    celsius: f64,
    asked_at: Instant,
}

pub(super) struct Shared {
    pub timing: Timing,
    pub read_only: bool,
    snapshot: watch::Sender<Arc<Snapshot>>,
    /// The picture of the house besides the rooms (see [`HouseView`]).
    house: watch::Sender<Arc<HouseView>>,
    stats: Mutex<Stats>,
    /// The last command per room. Bounded by the number of rooms, so a flood of commands
    /// cannot grow it: a later one replaces the earlier.
    commands: Mutex<HashMap<i64, Command>>,
    /// Something changed in `commands`.
    wake: Notify,
    /// The program is ending.
    stop: Notify,
    /// The waiting controls, one per [`ControlKey`] (bounded: a later one replaces).
    controls: Mutex<HashMap<ControlKey, Pending>>,
    control_timing: Mutex<ControlTiming>,
    control_seq: AtomicU64,
    command_seq: AtomicU64,
    /// How many control lines the log has had in this minute (see [`Shared::may_log_line`]).
    control_log: Mutex<ControlLog>,
    /// The task has ended: a request now is answered `Stopped` and never waits.
    ended: Mutex<bool>,
    task: Mutex<Option<JoinHandle<()>>>,
    /// What the log has said about the house so far (changes are said once).
    pub(super) changes: Mutex<changes::State>,
}

/// The most rooms a command is kept for (a controller has ten; this is a bound, not a limit
/// anyone meets).
const MAX_COMMAND_ROOMS: usize = 64;

/// The bridge: cheap to clone, shared by the MQTT side and the handle. See the module docs.
#[derive(Clone)]
pub struct Bridge {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Bridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bridge")
            .field("read_only", &self.shared.read_only)
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Bridge {
    /// Starts the task that owns `source` and polls it. Must be called in a Tokio runtime.
    /// `read_only` is for the log and for refusing writes here as well; the source of a
    /// read-only bridge must be a read-only client.
    ///
    /// The task is supervised: if it panics, that is logged and published as `halted`, and
    /// the bridge stays down until the program is restarted.
    #[must_use]
    pub fn start(source: Box<dyn Source>, config: Config) -> Self {
        Self::start_with(source, config, ExtraConfig::default())
    }

    /// [`start`](Self::start) with the timing of the extra reads given (tests shorten the hour).
    #[must_use]
    pub fn start_with(source: Box<dyn Source>, config: Config, extras: ExtraConfig) -> Self {
        let Config { read_only, timing } = config;
        let (snapshot, _) = watch::channel(Arc::new(Snapshot::default()));
        let (house, _) = watch::channel(Arc::new(HouseView::default()));
        let shared = Arc::new(Shared {
            timing,
            read_only,
            snapshot,
            house,
            stats: Mutex::new(Stats {
                started: Some(Instant::now()),
                ..Stats::default()
            }),
            commands: Mutex::new(HashMap::new()),
            wake: Notify::new(),
            stop: Notify::new(),
            controls: Mutex::new(HashMap::new()),
            control_timing: Mutex::new(ControlTiming::default()),
            control_seq: AtomicU64::new(0),
            command_seq: AtomicU64::new(0),
            control_log: Mutex::new(ControlLog::default()),
            ended: Mutex::new(false),
            task: Mutex::new(None),
            changes: Mutex::new(changes::State::default()),
        });
        let supervisor = tokio::spawn(supervise(source, shared.clone(), extras));
        *lock(&shared.task) = Some(supervisor);
        Self { shared }
    }

    /// The real thing: a client of the controller with these credentials.
    #[must_use]
    pub fn with_credentials(
        credentials: Credentials,
        relay: Option<danfoss_link::RelayOptions>,
        config: Config,
    ) -> Self {
        let options = client_options(config.read_only, relay);
        // The real client reads the extras (the picture of the house): see `extras`.
        Self::start(
            Box::new(ClientSource::new(credentials, options).with_extras()),
            config,
        )
    }

    #[must_use]
    pub fn read_only(&self) -> bool {
        self.shared.read_only
    }

    #[must_use]
    pub fn timing(&self) -> &Timing {
        &self.shared.timing
    }

    /// What is known now.
    #[must_use]
    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.shared.snapshot.borrow().clone()
    }

    /// A receiver that wakes at every change of the snapshot.
    #[must_use]
    pub fn watch(&self) -> watch::Receiver<Arc<Snapshot>> {
        self.shared.snapshot.subscribe()
    }

    /// The latest picture of the house besides the rooms: house state, outdoor temperature,
    /// modes, alarms, the clock, the living zone, the schedules. Parts not read are unknown
    /// (see [`HouseView`]).
    #[must_use]
    pub fn house(&self) -> Arc<HouseView> {
        self.shared.house.borrow().clone()
    }

    /// A receiver that wakes at every poll that read something.
    #[must_use]
    pub fn watch_house(&self) -> watch::Receiver<Arc<HouseView>> {
        self.shared.house.subscribe()
    }

    #[must_use]
    pub fn stats(&self) -> Stats {
        lock(&self.shared.stats).clone()
    }

    pub(super) fn shared(&self) -> &Shared {
        &self.shared
    }

    /// Asks for the room's setpoint to be written. It is done by the bridge's own task, so it
    /// is not lost when a generation ends; the later command for the same room replaces one
    /// that is still waiting, at most one write per room goes out per [`Timing::write_gap`],
    /// and one that has waited longer than [`Timing::max_command_age`] (the controller is
    /// out of reach) is dropped and reported, never sent late. What happens comes back as
    /// `Snapshot::write`.
    pub fn write(&self, room_id: i64, celsius: f64) {
        {
            let mut commands = lock(&self.shared.commands);
            if commands.len() >= MAX_COMMAND_ROOMS && !commands.contains_key(&room_id) {
                return;
            }
            commands.insert(
                room_id,
                Command {
                    celsius,
                    asked_at: Instant::now(),
                },
            );
        }
        self.shared.wake.notify_one();
    }

    /// How many commands wait (for the tests: it is bounded by the number of rooms).
    #[cfg(test)]
    pub(super) fn pending_commands(&self) -> usize {
        lock(&self.shared.commands).len()
    }

    /// Changes how the controls are written (see [`ControlTiming`]); for tests.
    pub fn set_control_timing(&self, timing: ControlTiming) {
        *lock(&self.shared.control_timing) = timing;
    }

    /// How the controls are written.
    #[must_use]
    pub fn control_timing(&self) -> ControlTiming {
        lock(&self.shared.control_timing).clone()
    }

    /// Asks for a control (see [`controls`]): checked against the bridge's own limits at once, then
    /// written by the task when its turn comes, if that is within [`ControlTiming::deadline`].
    /// One line in the log for the request and one for what came of it. A request for a control
    /// that has one waiting replaces it. `reply` hears the outcome.
    pub(super) fn submit(
        &self,
        who: &str,
        wanted: Wanted,
        reply: Option<oneshot::Sender<Outcome>>,
    ) {
        let log = self.shared.may_log_line();
        let key = wanted.key();
        let what = wanted.describe();
        if log {
            tracing::info!("floor heating: {who} asks: {what}");
        }
        let asked = Asked {
            who: who.to_owned(),
            what,
            key,
            reply,
            log,
        };
        if self.shared.read_only {
            self.shared
                .finish(asked, Err(Failed::Refused(READ_ONLY.to_owned())));
            return;
        }
        if let Err(why) = wanted.check_local() {
            self.shared.finish(asked, Err(Failed::Refused(why)));
            return;
        }
        let replaced = {
            let mut controls = lock(&self.shared.controls);
            if *lock(&self.shared.ended) {
                drop(controls);
                self.shared.finish(
                    asked,
                    Err(Failed::Stopped("the bridge has stopped".to_owned())),
                );
                return;
            }
            if controls.len() >= MAX_COMMAND_ROOMS * 4 && !controls.contains_key(&key) {
                drop(controls);
                self.shared.finish(
                    asked,
                    Err(Failed::Dropped("too many controls are waiting".to_owned())),
                );
                return;
            }
            controls.insert(
                key,
                Pending {
                    wanted,
                    asked_at: Instant::now(),
                    asked,
                },
            )
        };
        if let Some(old) = replaced {
            self.shared.finish(old.asked, Err(Failed::Replaced));
        }
        self.shared.wake.notify_one();
    }

    /// Says what came of a command from Home Assistant that never reached the write path
    /// (refused at once, or only a setting of the program): it is what the sensor "Last command"
    /// shows.
    pub(super) fn note_command(&self, command: String, state: CommandState, detail: String) {
        self.shared.note_command(command, state, detail);
    }

    /// Ends the task and closes the connection to the controller politely (waits up to five
    /// seconds for that). For the end of the program.
    pub async fn shutdown(&self) {
        self.shared.stop.notify_one();
        let task = lock(&self.shared.task).take();
        if let Some(task) = task
            && timeout(Duration::from_secs(5), task).await.is_err()
        {
            tracing::warn!("floor heating: the bridge did not stop in five seconds");
        }
    }
}

/// Who asked for a control, and what became of the request: kept until it is finished.
struct Asked {
    who: String,
    what: String,
    key: ControlKey,
    reply: Option<oneshot::Sender<Outcome>>,
    /// Whether the log has room for this one's lines (see [`Shared::may_log_line`]).
    log: bool,
}

/// A control that waits for its turn.
struct Pending {
    wanted: Wanted,
    asked_at: Instant,
    asked: Asked,
}

/// Control lines are put in the log at most this many per minute (a request and its outcome are
/// one pair, so five pairs): a broken automation or a loop of retained messages is one warning,
/// not thousands of lines.
const CONTROL_LINES_PER_MINUTE: u32 = 10;
/// A failure (a refusal, a drop, an unknown outcome) is put in the log even when its request was
/// left out, up to this many a minute: the cap on requests must not hide what the user needs to
/// see, and still a loop of refusals is only so many lines.
const CONTROL_FAILURE_LINES_PER_MINUTE: u32 = 30;

/// What the log has had of control lines in the current minute.
#[derive(Default)]
struct ControlLog {
    start: Option<Instant>,
    requests: u32,
    left_out: u32,
    failures: u32,
}

impl ControlLog {
    /// Starts a new minute when the last has passed (saying how many requests it left out).
    fn roll(&mut self, now: Instant) {
        if self
            .start
            .is_none_or(|start| now - start >= Duration::from_secs(60))
        {
            if self.left_out > 0 {
                tracing::warn!(
                    "floor heating: {} control requests were left out of the log in the last \
                     minute (failures of them are still logged)",
                    self.left_out
                );
            }
            *self = Self {
                start: Some(now),
                ..Self::default()
            };
        }
    }
}

impl Shared {
    /// Whether this request may be put in the log (see [`CONTROL_LINES_PER_MINUTE`]). The outcome
    /// follows the request's own answer.
    fn may_log_line(&self) -> bool {
        let now = Instant::now();
        let mut state = lock(&self.control_log);
        state.roll(now);
        if state.requests < CONTROL_LINES_PER_MINUTE {
            state.requests += 1;
            true
        } else {
            state.left_out += 1;
            false
        }
    }

    /// Whether a failure whose request was left out may still be put in the log.
    fn may_log_failure(&self) -> bool {
        let mut state = lock(&self.control_log);
        state.roll(Instant::now());
        if state.failures < CONTROL_FAILURE_LINES_PER_MINUTE {
            state.failures += 1;
            true
        } else {
            false
        }
    }

    /// A request has come to an end: one line, the reply, and the report that makes the entity
    /// show what the controller says.
    fn finish(&self, asked: Asked, outcome: Outcome) {
        let log = asked.log
            || (outcome.is_err()
                && !matches!(outcome, Err(Failed::Replaced))
                && self.may_log_failure());
        if log {
            let line = format!(
                "floor heating: {}: {}: {}",
                asked.who,
                asked.what,
                controls::outcome_text(&outcome)
            );
            match &outcome {
                Ok(_) => tracing::info!("{line}"),
                Err(_) => tracing::warn!("{line}"),
            }
        }
        if asked.who == HOME_ASSISTANT
            && let Some((state, detail)) = last_command::of_outcome(&outcome)
        {
            self.note_command(asked.what.clone(), state, detail);
        }
        let ok = matches!(outcome, Ok(Done::TookEffect | Done::AlreadySo));
        let seq = self.control_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let key = asked.key;
        if let Some(reply) = asked.reply {
            // The asker may be gone: nothing to do about that.
            let _ = reply.send(outcome);
        }
        self.publish(|snapshot| snapshot.control = Some(ControlReport { seq, key, ok }));
    }

    /// The outcome of a command from Home Assistant, for the sensor "Last command".
    fn note_command(&self, command: String, state: CommandState, detail: String) {
        let seq = self.command_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let report = CommandReport {
            seq,
            state,
            command,
            detail,
            at_unix: last_command::unix_now(),
        };
        self.publish(|snapshot| snapshot.command = Some(report));
    }

    /// The task is gone (the program ends, or it panicked): everything that waits is answered, and
    /// nothing that comes later waits for an answer that cannot come.
    fn stop_controls(&self, why: &str) {
        let waiting: Vec<Pending> = {
            let mut controls = lock(&self.controls);
            *lock(&self.ended) = true;
            controls.drain().map(|(_, pending)| pending).collect()
        };
        for pending in waiting {
            self.finish(pending.asked, Err(Failed::Stopped(why.to_owned())));
        }
    }

    fn publish_house(&self, mut view: HouseView) {
        self.house.send_modify(|current| {
            view.rev = current.rev + 1;
            *current = Arc::new(view);
        });
    }

    fn publish(&self, change: impl FnOnce(&mut Snapshot)) {
        self.snapshot.send_modify(|snapshot| {
            let mut next = (**snapshot).clone();
            change(&mut next);
            next.rev += 1;
            *snapshot = Arc::new(next);
        });
    }
}

/// Runs the poller in a task of its own and watches it: a panic is contained, logged and
/// shown as `halted`, and the bridge stays down.
async fn supervise(source: Box<dyn Source>, shared: Arc<Shared>, extras: ExtraConfig) {
    let worker = tokio::spawn(poller(source, shared.clone(), extras));
    match worker.await {
        Ok(()) => {}
        Err(error) if error.is_panic() => {
            tracing::error!(
                "floor heating: STOPPED. The task that reads the controller panicked; nothing \
                 more is read or written until the program is restarted. Look at the log above \
                 this line"
            );
            shared.publish(|snapshot| {
                snapshot.halted = Some("the bridge's own task panicked".to_owned());
            });
            shared.stop_controls("the bridge's own task panicked");
        }
        Err(_) => {}
    }
}

/// The task. It owns the source, so there is one client and one request at a time.
struct Poller {
    source: Box<dyn Source>,
    shared: Arc<Shared>,
    /// Failures in a row.
    failures: u32,
    /// Nothing is asked of the controller before this: the gate (see [`Timing`]).
    gate: Instant,
    /// The kinds that were already logged in this outage.
    logged: Vec<Kind>,
    warned_long_peer: bool,
    last_write: HashMap<i64, Instant>,
    write_seq: u64,
    halted: bool,
    /// The reads besides the rooms; `None` when the source does not read them.
    extras: Option<Extras>,
    /// What the last control was planned from: when, which reads, and what they said.
    reads: Option<(Instant, Needs, Reads)>,
    /// When the last control was written (they keep [`ControlTiming::gap`]).
    last_control_write: Option<Instant>,
    /// A control that was sent and whose answer did not come back: what the controller shows is
    /// read once the gate is open and the outcome reported. Nothing else is written until then.
    followup: Option<Followup>,
    /// A thermostat target that the controller accepted and whose read-back is awaited (only the
    /// newest is followed: "Last command" is about the last).
    confirm: Option<TargetCheck>,
}

/// How many reads of the rooms after a write may show the old target before the sensor says
/// "not confirmed" (the first is the read-back three seconds after the write, the second the
/// next regular poll: the controller can take a minute).
const CONFIRM_POLLS: u8 = 2;
/// The reads of the rooms may fail for this long after a write before it is "not confirmed".
const CONFIRM_GIVE_UP: Duration = Duration::from_secs(300);

/// A target written to the controller, waiting for a read that shows it.
struct TargetCheck {
    room_id: i64,
    celsius: f64,
    since: Instant,
    polls: u8,
}

/// A write whose outcome is not known yet (see [`Poller::followup`]).
struct Followup {
    asked: Asked,
    write: Write,
    needs: Needs,
    due: Instant,
    why: String,
    tries: u32,
}

async fn poller(source: Box<dyn Source>, shared: Arc<Shared>, extras: ExtraConfig) {
    let extras = source.reads_extras().then(|| Extras::new(extras));
    let mut poller = Poller {
        source,
        shared,
        extras,
        failures: 0,
        gate: Instant::now(),
        logged: Vec::new(),
        warned_long_peer: false,
        last_write: HashMap::new(),
        write_seq: 0,
        halted: false,
        reads: None,
        last_control_write: None,
        followup: None,
        confirm: None,
    };
    let mut next_poll = Instant::now();
    // The commands are looked at no more than once a second, whatever the clock says: if the
    // two places that decide when a command is due ever disagree, this is a slow loop and
    // not a spin that starves the rest of the program.
    let mut last_command_check = Instant::now();
    loop {
        poller.expire_commands();
        poller.expire_controls();
        let wake_at = [poller.next_command_event(), poller.next_control_event()]
            .into_iter()
            .flatten()
            .min()
            .map(|at| at.max(last_command_check + Duration::from_secs(1)));
        let poll_at = next_poll.max(poller.gate);
        let shared = poller.shared.clone();
        let stop = shared.stop.notified();
        let wake = shared.wake.notified();
        tokio::select! {
            () = stop => break,
            () = sleep_until(poll_at), if !poller.halted => {
                let Some(next) = poller.poll().await else { break };
                next_poll = next;
            }
            () = sleep_until(wake_at.unwrap_or(poll_at)), if wake_at.is_some() => {
                last_command_check = Instant::now();
                if let Some(soon) = poller.write_due().await {
                    next_poll = next_poll.min(soon);
                }
                if let Some(soon) = poller.control_due().await {
                    next_poll = next_poll.min(soon);
                }
            }
            () = wake => {}
        }
    }
    if let Some(followup) = poller.followup.take() {
        shared_finish_unknown(&poller.shared, followup);
    }
    poller.shared.stop_controls("the bridge has stopped");
    poller.source.close().await;
}

/// The program ends while a write's outcome is still not known.
fn shared_finish_unknown(shared: &Shared, followup: Followup) {
    shared.finish(
        followup.asked,
        Err(Failed::Unknown(format!(
            "{}; the program ended before it could be read back",
            followup.why
        ))),
    );
}

impl Poller {
    fn publish(&self, change: impl FnOnce(&mut Snapshot)) {
        self.shared.publish(change);
    }

    /// Opens the gate `after` (plus the random part) from `now`, but never earlier than it
    /// was.
    fn shut_gate(&mut self, now: Instant, wait: Duration) {
        let wait = wait + wait.mul_f64(self.shared.timing.jitter.max(0.0) * random_fraction());
        self.gate = self.gate.max(now + wait);
    }

    /// Drops the commands that have waited too long, and says so.
    fn expire_commands(&mut self) {
        let max = self.shared.timing.max_command_age;
        let now = Instant::now();
        let old: Vec<(i64, Command)> = {
            let mut commands = lock(&self.shared.commands);
            let old: Vec<i64> = commands
                .iter()
                .filter(|(_, c)| now.saturating_duration_since(c.asked_at) > max)
                .map(|(room, _)| *room)
                .collect();
            old.into_iter()
                .filter_map(|room| commands.remove(&room).map(|c| (room, c)))
                .collect()
        };
        for (room_id, command) in old {
            tracing::warn!(
                room_id,
                "floor heating: the command to set {} was dropped, not sent: it waited more                  than {} for the controller, and a setpoint that old may no longer be wanted",
                command.celsius,
                changes::minutes(max)
            );
            self.note_target(
                room_id,
                command.celsius,
                Err(Failed::Dropped(format!(
                    "it waited more than {} for the controller",
                    changes::minutes(max)
                ))),
            );
            self.report(
                room_id,
                command.celsius,
                WriteOutcome::Failed(format!(
                    "not sent: it waited more than {} for the controller",
                    changes::minutes(max)
                )),
            );
        }
    }

    /// When the next waiting command is due or runs out of time.
    fn next_command_event(&self) -> Option<Instant> {
        let timing = &self.shared.timing;
        let commands = lock(&self.shared.commands);
        commands
            .iter()
            .map(|(room, command)| {
                let due = self
                    .last_write
                    .get(room)
                    .map_or(command.asked_at, |at| *at + timing.write_gap)
                    .max(self.gate);
                due.min(command.asked_at + timing.max_command_age + Duration::from_millis(1))
            })
            .min()
    }

    /// One poll; returns when the next one is due, or `None` when the program is ending.
    async fn poll(&mut self) -> Option<Instant> {
        let timing = self.shared.timing.clone();
        // A poll is let go of at once when the program ends; a write is not (see `write_due`).
        let result = {
            let stop = self.shared.stop.notified();
            tokio::select! {
                result = self.source.rooms() => result,
                () = stop => return None,
            }
        };
        let now = Instant::now();
        Some(match result {
            Ok(rooms) => {
                let listed = self.extras.is_some().then(|| rooms.clone());
                self.succeeded(now, rooms);
                if let Some(rooms) = listed
                    && self.read_extras(&rooms).await
                {
                    return None;
                }
                // The rhythm of the room polls is the one it always was (counted from the answer
                // of the rooms); only if the extras took longer than a poll is there a gap.
                (now + timing.poll).max(Instant::now() + timing.poll.min(timing.retry_first))
            }
            Err(error) => {
                self.failed(now, &error).await;
                // The gate holds the next call back; this is the earliest it may be.
                now + timing.poll.min(timing.retry_first)
            }
        })
    }

    /// The reads besides the rooms, right after a successful read of the rooms (so the tunnel
    /// is up and the gate is open). Returns `true` when the program is ending. A failure here
    /// is logged once per outage, counted, and does nothing to the room path: the gate and the
    /// failure count are not touched.
    async fn read_extras(&mut self, rooms: &[Room]) -> bool {
        let Some(extras) = self.extras.as_mut() else {
            return false;
        };
        let report = extras
            .run(&mut *self.source, rooms, Instant::now(), &self.shared.stop)
            .await;
        {
            let mut stats = lock(&self.shared.stats);
            stats.extras_ok += report.ok;
            for label in &report.failed {
                *stats.extras_failed.entry(label.clone()).or_default() += 1;
            }
            if let Some(t) = report.outdoor {
                stats.outdoor_range = Some(
                    stats
                        .outdoor_range
                        .map_or((t, t), |(lo, hi)| (lo.min(t), hi.max(t))),
                );
            }
        }
        if let Some(view) = report.view {
            self.shared.publish_house(view);
        }
        report.stopped
    }

    fn succeeded(&mut self, now: Instant, rooms: Vec<Room>) {
        let outage = {
            let mut stats = lock(&self.shared.stats);
            stats.polls_ok += 1;
            stats.note_peer(now, false);
            let outage = stats.outage_start.take().map(|start| now - start);
            if let Some(outage) = outage {
                stats.longest_outage = stats.longest_outage.max(outage);
            }
            outage
        };
        if let Some(outage) = outage {
            tracing::info!(
                after_seconds = outage.as_secs(),
                "floor heating: the controller answers again after {}",
                changes::minutes(outage)
            );
        }
        self.failures = 0;
        self.gate = now;
        self.logged.clear();
        self.warned_long_peer = false;
        // A poll may have seen something new: the next control reads for itself.
        self.reads = None;
        self.publish(|snapshot| {
            snapshot.rooms = rooms;
            snapshot.read_at = Some(now);
            snapshot.read_unix = Some(last_command::unix_now());
            snapshot.failing = None;
        });
        self.check_confirm(now, true);
    }

    async fn failed(&mut self, now: Instant, error: &Error) {
        self.check_confirm(now, false);
        let kind = Kind::of(error);
        self.failures += 1;
        let (outage_start, peer_run) = {
            let mut stats = lock(&self.shared.stats);
            *stats.polls_failed.entry(kind).or_default() += 1;
            let start = *stats.outage_start.get_or_insert(now);
            stats.note_peer(now, kind == Kind::PeerNotAvailable);
            (start, stats.peer_run_start)
        };
        if kind == Kind::WrongController {
            self.halted = true;
            self.source.reopen().await;
            tracing::error!(
                "floor heating: STOPPED. The party at the other end is not our controller: \
                 {error}. Nothing more is read or written until the program is restarted. \
                 Look at this before restarting: the controller's key has changed, or \
                 somebody else answers on the relay"
            );
            self.publish(|snapshot| snapshot.halted = Some(error.to_string()));
            return;
        }
        let wait = self
            .shared
            .timing
            .retry_after(self.failures, kind == Kind::PeerNotAvailable);
        self.shut_gate(now, wait);
        match kind {
            Kind::PeerNotAvailable => {
                if !self.logged.contains(&kind) {
                    tracing::info!(
                        "floor heating: the controller is not on the relay right now (it drops \
                         off for a minute or two every few hours); trying again"
                    );
                }
                let since = peer_run.unwrap_or(outage_start);
                if !self.warned_long_peer && now - since > self.shared.timing.peer_warn_after {
                    self.warned_long_peer = true;
                    tracing::warn!(
                        "floor heating: the controller has been off the relay for {}, which is \
                         longer than usual",
                        changes::minutes(now - since)
                    );
                }
            }
            _ if !self.logged.contains(&kind) => {
                tracing::warn!(
                    "floor heating: reading the controller failed ({}): {error}; keeping the \
                     last values and trying again (further failures of this kind in this \
                     outage are not logged here, they are counted in the daily summary)",
                    kind.name()
                );
            }
            _ => {}
        }
        if !self.logged.contains(&kind) {
            self.logged.push(kind);
        }
        // A connection that keeps failing in a way a fresh one might cure.
        if kind != Kind::PeerNotAvailable && self.failures.is_multiple_of(3) {
            self.source.reopen().await;
        }
        self.publish(|snapshot| {
            snapshot.failing = Some(Failing {
                kind,
                since: outage_start,
            });
        });
    }

    /// Does one write whose room's gap has passed and whose turn has come (the gate is
    /// open). Returns when to read the rooms again.
    async fn write_due(&mut self) -> Option<Instant> {
        let timing = self.shared.timing.clone();
        self.expire_commands();
        if self.halted || self.shared.read_only {
            // Refused at once, whatever the gate and the gap between writes.
            let (room_id, command) = {
                let mut commands = lock(&self.shared.commands);
                let room = *commands.keys().next()?;
                (room, commands.remove(&room)?)
            };
            let celsius = command.celsius;
            let (why, failed) = if self.halted {
                let why = "the bridge has stopped (wrong controller)";
                (why, Failed::Stopped(why.to_owned()))
            } else {
                (READ_ONLY, Failed::Refused(READ_ONLY.to_owned()))
            };
            self.note_target(room_id, celsius, Err(failed));
            self.report(room_id, celsius, WriteOutcome::Failed(why.to_owned()));
            return None;
        }
        let now = Instant::now();
        if now < self.gate {
            return None;
        }
        let (room_id, command) = {
            let mut commands = lock(&self.shared.commands);
            let room = *commands.keys().find(|room| {
                self.last_write
                    .get(room)
                    .is_none_or(|at| *at + timing.write_gap <= now)
            })?;
            (room, commands.remove(&room)?)
        };
        let celsius = command.celsius;
        let known = self
            .shared
            .snapshot
            .borrow()
            .rooms
            .iter()
            .find(|room| room.id == room_id)
            .and_then(Room::setpoint_temperature);
        if known == Some(celsius) {
            tracing::info!(
                room_id,
                "floor heating: the controller already has {celsius} for the room; no write"
            );
            self.note_target(room_id, celsius, Ok(Done::AlreadySo));
            return None;
        }
        self.last_write.insert(room_id, now);
        let outcome = match self.source.set_setpoint(room_id, celsius).await {
            Ok(()) => {
                tracing::info!(room_id, "floor heating: setpoint {celsius} written");
                self.failures = 0;
                // "Done" for the sensor only when a read shows it (see `check_confirm`).
                self.confirm = Some(TargetCheck {
                    room_id,
                    celsius,
                    since: Instant::now(),
                    polls: 0,
                });
                WriteOutcome::Done
            }
            Err(Error::OutcomeUnknown(why)) => {
                tracing::warn!(
                    room_id,
                    "floor heating: setpoint {celsius} was sent but the answer did not come \
                     back ({why}); reading the room to see what happened"
                );
                self.after_failed_write(&Error::OutcomeUnknown(why.clone()));
                self.note_target(room_id, celsius, Err(Failed::Unknown(why.clone())));
                WriteOutcome::Unknown(why)
            }
            Err(error) => {
                tracing::warn!(
                    room_id,
                    "floor heating: setpoint {celsius} not written: {error}"
                );
                self.after_failed_write(&error);
                let failed = match &error {
                    Error::Request { .. } => Failed::Refused(format!(
                        "the controller refused it: {}",
                        error.rejection_text().unwrap_or_else(|| error.to_string())
                    )),
                    Error::InvalidValue(why) => Failed::Refused(why.clone()),
                    Error::ReadOnly => Failed::Refused(READ_ONLY.to_owned()),
                    other => Failed::Dropped(format!("not sent: {other}")),
                };
                self.note_target(room_id, celsius, Err(failed));
                WriteOutcome::Failed(error.to_string())
            }
        };
        self.report(room_id, celsius, outcome);
        Some(Instant::now() + timing.readback)
    }

    /// What came of a thermostat target from Home Assistant, for the sensor "Last command".
    fn note_target(&self, room_id: i64, celsius: f64, outcome: Outcome) {
        let Some((state, detail)) = last_command::of_outcome(&outcome) else {
            return;
        };
        let name = self
            .shared
            .snapshot
            .borrow()
            .rooms
            .iter()
            .find(|room| room.id == room_id)
            .map_or_else(|| format!("room {room_id}"), |room| room.name.clone());
        self.shared
            .note_command(format!("set {name} to {celsius} C"), state, detail);
    }

    /// After a read of the rooms (or a failed one): is the target that was written there now?
    fn check_confirm(&mut self, now: Instant, read_ok: bool) {
        let Some(mut check) = self.confirm.take() else {
            return;
        };
        if read_ok {
            let shows = self
                .shared
                .snapshot
                .borrow()
                .rooms
                .iter()
                .find(|room| room.id == check.room_id)
                .and_then(Room::setpoint_temperature)
                == Some(check.celsius);
            if shows {
                self.note_target(check.room_id, check.celsius, Ok(Done::TookEffect));
                return;
            }
            check.polls += 1;
            if check.polls < CONFIRM_POLLS {
                self.confirm = Some(check);
                return;
            }
        } else if now.saturating_duration_since(check.since) < CONFIRM_GIVE_UP {
            self.confirm = Some(check);
            return;
        }
        self.note_target(
            check.room_id,
            check.celsius,
            Err(Failed::NotTaken(String::new())),
        );
    }

    /// A write that failed on the connection counts like a failed poll for the gate: the
    /// read-back and every other call wait for it. (A refusal made here, or the controller
    /// saying no, says nothing about the connection.)
    fn after_failed_write(&mut self, error: &Error) {
        if matches!(
            error,
            Error::ReadOnly | Error::InvalidValue(_) | Error::Request { .. }
        ) {
            return;
        }
        self.failures += 1;
        let wait = self
            .shared
            .timing
            .retry_after(self.failures, matches!(error, Error::PeerNotAvailable(_)));
        self.shut_gate(Instant::now(), wait);
    }

    // ---- Controls: everything but a climate target (see `controls`) ----

    /// The earliest moment a waiting control can be sent: the gate, the gap after the last control
    /// write, a write in flight whose outcome is still being read, and, for a room's target, the
    /// climate entities' gap for that room. Returns the moment and whether the room's gap is what
    /// decides it.
    fn earliest_send(&self, pending: &Pending, control: &ControlTiming) -> (Instant, bool) {
        let mut due = pending.asked_at.max(self.gate);
        if let Some(at) = self.last_control_write {
            due = due.max(at + control.gap);
        }
        if let Some(followup) = &self.followup {
            due = due.max(followup.due);
        }
        let mut by_room = false;
        if let ControlKey::Target(room) = pending.asked.key
            && let Some(at) = self.last_write.get(&room)
        {
            let room_due = *at + self.shared.timing.write_gap;
            if room_due > due {
                due = room_due;
                by_room = true;
            }
        }
        (due, by_room)
    }

    /// Drops the controls that have waited longer than [`ControlTiming::deadline`]: one that
    /// cannot be sent within that long of arriving is not sent at all. And at once, with the
    /// reason, one that already cannot be sent in time (the controller is known to be out of reach
    /// for longer than that, or the room was written to too recently): the asker hears now and not
    /// after the deadline.
    fn expire_controls(&mut self) {
        let control = lock(&self.shared.control_timing).clone();
        let deadline = control.deadline;
        let now = Instant::now();
        let old: Vec<(Pending, String, bool)> = {
            let mut controls = lock(&self.shared.controls);
            let mut gone: Vec<(ControlKey, String, bool)> = Vec::new();
            for (key, p) in controls.iter() {
                let deadline = key.deadline(deadline);
                let age = now.saturating_duration_since(p.asked_at);
                if age > deadline {
                    let why = if self.failures > 0 {
                        format!(
                            "it waited more than {} s and the controller cannot be reached",
                            deadline.as_secs()
                        )
                    } else {
                        format!("it waited more than {} s for its turn", deadline.as_secs())
                    };
                    gone.push((*key, why, false));
                    continue;
                }
                let (due, by_room) = self.earliest_send(p, &control);
                // A room written to less than its gap ago is refused at once, whatever the
                // deadline: the asker is told to try later and does not wait to be sent late.
                if by_room && due > now || due > p.asked_at + deadline {
                    let wait = due.saturating_duration_since(now).as_secs();
                    gone.push(if by_room {
                        (
                            *key,
                            format!(
                                "too soon after the last change of this room (one every {} s); \
                                 try again in about {wait} s",
                                self.shared.timing.write_gap.as_secs()
                            ),
                            true,
                        )
                    } else {
                        (
                            *key,
                            format!(
                                "the controller cannot be reached (the next try is in about \
                                 {wait} s): it could not be sent within the {} s a command may \
                                 wait",
                                deadline.as_secs()
                            ),
                            false,
                        )
                    });
                }
            }
            gone.into_iter()
                .filter_map(|(key, why, room)| controls.remove(&key).map(|p| (p, why, room)))
                .collect()
        };
        for (pending, why, refused) in old {
            let failed = if refused {
                Failed::Refused(why)
            } else {
                Failed::Dropped(why)
            };
            self.shared.finish(pending.asked, Err(failed));
        }
    }

    /// When the next waiting control is due, or runs out of time.
    fn next_control_event(&self) -> Option<Instant> {
        let control = lock(&self.shared.control_timing).clone();
        if let Some(followup) = &self.followup {
            return Some(followup.due.max(self.gate));
        }
        let controls = lock(&self.shared.controls);
        controls
            .values()
            .map(|pending| {
                let (due, _) = self.earliest_send(pending, &control);
                due.min(
                    pending.asked_at
                        + pending.asked.key.deadline(control.deadline)
                        + Duration::from_millis(1),
                )
            })
            .min()
    }

    /// Does one control whose turn has come (the gate is open, the gap has passed). Returns when
    /// to read the rooms again.
    async fn control_due(&mut self) -> Option<Instant> {
        self.expire_controls();
        let now = Instant::now();
        if let Some(followup) = self.followup.take() {
            if now >= followup.due.max(self.gate) {
                return self.finish_followup(followup).await;
            }
            self.followup = Some(followup);
            return None;
        }
        if now < self.gate {
            return None;
        }
        let control = lock(&self.shared.control_timing).clone();
        if self
            .last_control_write
            .is_some_and(|at| now < at + control.gap)
        {
            return None;
        }
        let write_gap = self.shared.timing.write_gap;
        let pending = {
            let mut controls = lock(&self.shared.controls);
            let key = controls
                .iter()
                .filter(|(key, _)| match key {
                    ControlKey::Target(room) => self
                        .last_write
                        .get(room)
                        .is_none_or(|at| *at + write_gap <= now),
                    _ => true,
                })
                .min_by_key(|(_, pending)| pending.asked_at)
                .map(|(key, _)| *key)?;
            controls.remove(&key)?
        };
        self.execute(pending).await
    }

    /// The reads a control needs: those of an earlier control if they are young enough and cover
    /// it, else new ones. A failed read is a failed call like any other.
    ///
    /// `fresh`: never reuse earlier reads (a schedule edit is judged on what the controller has
    /// now).
    async fn reads_for(&mut self, needs: &Needs, fresh: bool) -> Result<Reads, Error> {
        let max_age = lock(&self.shared.control_timing).reads_max_age;
        if !fresh
            && let Some((at, have, reads)) = &self.reads
            && at.elapsed() <= max_age
            && have.union(needs) == *have
        {
            return Ok(reads.clone());
        }
        let reads = self.read_fresh(needs).await?;
        self.reads = Some((Instant::now(), needs.clone(), reads.clone()));
        Ok(reads)
    }

    /// Reads for a control, now; what they say is put in the picture of the house as well.
    async fn read_fresh(&mut self, needs: &Needs) -> Result<Reads, Error> {
        let reads = timeout(Duration::from_secs(60), self.source.read_for(needs))
            .await
            .unwrap_or(Err(Error::Timeout("waiting for the reads of a control")))?;
        self.absorb(&reads, needs);
        Ok(reads)
    }

    /// What was read (or what the controller's answer to a write carried) put in the picture of
    /// the house.
    fn absorb(&mut self, reads: &Reads, needs: &Needs) {
        if let Some(extras) = self.extras.as_mut() {
            let rooms = self.shared.snapshot.borrow().rooms.clone();
            let wall = self.source.wall_clock();
            if let Some(view) = extras.absorb(reads, needs, Instant::now(), wall, &rooms) {
                self.shared.publish_house(view);
            }
        }
    }

    /// After a write to a weekly schedule, whatever came of it: the schedule is read again at the
    /// next poll, so that the entities show what the controller has and not an old text for up to
    /// an hour.
    fn refresh_schedule(&mut self, write: &Write) {
        let read = match write {
            Write::ZoneSchedule { .. } => Extra::Zones,
            Write::RoomSchedule { room, .. } => Extra::Room(*room),
            _ => return,
        };
        if let Some(extras) = self.extras.as_mut() {
            extras.refresh(read);
        }
    }

    /// A connection error in the middle of a control: counted like a failed poll (the gate
    /// shuts), and for another key at the other end the bridge stops, as it does for a poll.
    async fn control_failed(&mut self, error: &Error) {
        if Kind::of(error) == Kind::WrongController {
            self.failed(Instant::now(), error).await;
        } else {
            self.after_failed_write(error);
        }
    }

    /// One control, from the reads to the answer to the read-back. See the module docs of
    /// [`controls`] for the rules; nothing is sent twice, ever.
    #[allow(clippy::too_many_lines)]
    async fn execute(&mut self, pending: Pending) -> Option<Instant> {
        let shared = self.shared.clone();
        // Kept whole until the controller has been read: a read that fails for want of a
        // connection puts it back, to be tried again when the gate opens, until it is too late.
        let again = Pending {
            wanted: pending.wanted.clone(),
            asked_at: pending.asked_at,
            asked: Asked {
                who: String::new(),
                what: String::new(),
                key: pending.asked.key,
                reply: None,
                log: false,
            },
        };
        let Pending {
            wanted,
            asked_at,
            mut asked,
        } = pending;
        let control = lock(&shared.control_timing).clone();
        let timing = shared.timing.clone();
        if self.halted {
            shared.finish(
                asked,
                Err(Failed::Stopped(
                    "the bridge has stopped (wrong controller)".to_owned(),
                )),
            );
            return None;
        }
        let needs = wanted.needs();
        let reads = match self.reads_for(&needs, asked.key.is_schedule()).await {
            Ok(reads) => reads,
            Err(error) => {
                self.reads = None;
                self.control_failed(&error).await;
                let connection = matches!(
                    Kind::of(&error),
                    Kind::RelayUnreachable
                        | Kind::RelayRefused
                        | Kind::PeerNotAvailable
                        | Kind::Routing
                        | Kind::Tunnel
                        | Kind::ConnectionLost
                        | Kind::Timeout
                );
                if connection && !self.halted {
                    // Another try when the gate is open, if it is still in time.
                    let mut controls = lock(&shared.controls);
                    if let std::collections::hash_map::Entry::Vacant(slot) =
                        controls.entry(asked.key)
                    {
                        slot.insert(Pending { asked, ..again });
                        return None;
                    }
                }
                shared.finish(
                    asked,
                    Err(Failed::Dropped(format!(
                        "the controller could not be read first: {error}"
                    ))),
                );
                return None;
            }
        };
        let now_unix = unix_seconds(self.source.wall_clock());
        let resolved = match wanted.resolve(&reads, now_unix) {
            Ok(Some(resolved)) => resolved,
            Ok(None) => {
                shared.finish(asked, Ok(Done::AlreadySo));
                return None;
            }
            Err(why) => {
                shared.finish(asked, Err(Failed::Refused(why)));
                return None;
            }
        };
        let write = resolved.write.clone();
        if controls::already_so(&write, &reads) {
            shared.finish(asked, Ok(Done::AlreadySo));
            return None;
        }
        let ctx = controls::context(&reads, now_unix, resolved.open_vacation);
        if let Err(why) = write.request(&ctx) {
            shared.finish(asked, Err(Failed::Refused(why.to_string())));
            return None;
        }
        if shared.read_only {
            shared.finish(asked, Err(Failed::Refused(READ_ONLY.to_owned())));
            return None;
        }
        // The last look at the clock before sending: reads can take a while when the controller
        // is slow, and a command that is late is not sent.
        let deadline = asked.key.deadline(control.deadline);
        if Instant::now().saturating_duration_since(asked_at) > deadline {
            shared.finish(
                asked,
                Err(Failed::Dropped(format!(
                    "it waited more than {} s before it could be sent",
                    deadline.as_secs()
                ))),
            );
            return None;
        }
        let sent_at = Instant::now();
        self.last_control_write = Some(sent_at);
        if let ControlKey::Target(room) = asked.key {
            self.last_write.insert(room, sent_at);
        }
        let outcome: Outcome = match self.source.apply(&write, &ctx).await {
            Ok(applied) => {
                self.failures = 0;
                self.reads = None;
                let answered = applied.read_back_from_answer(&reads);
                let by_answer = write.verify(&answered);
                match self.read_fresh(&needs).await {
                    Ok(fresh) => {
                        let verdict = write.verify(&fresh);
                        self.reads = Some((Instant::now(), needs.clone(), fresh));
                        match verdict {
                            Verdict::TookEffect => Ok(Done::TookEffect),
                            Verdict::NotYet(why) | Verdict::Contradicted(why) => {
                                Err(Failed::NotTaken(why))
                            }
                        }
                    }
                    Err(error) => {
                        self.control_failed(&error).await;
                        if by_answer == Verdict::TookEffect {
                            // The read-back failed but the answer carries the new schedule: show
                            // it (the schedule is read again at the next poll anyway).
                            if asked.key.is_schedule() {
                                self.absorb(&answered, &needs);
                            }
                            Ok(Done::TookEffect)
                        } else {
                            Err(Failed::Unknown(format!(
                                "the controller accepted it, but reading it back failed: {error}"
                            )))
                        }
                    }
                }
            }
            Err(Error::OutcomeUnknown(why)) => {
                self.reads = None;
                self.refresh_schedule(&write);
                self.after_failed_write(&Error::OutcomeUnknown(why.clone()));
                self.followup = Some(Followup {
                    asked,
                    write,
                    needs,
                    due: Instant::now() + timing.readback,
                    why,
                    tries: 0,
                });
                return None;
            }
            Err(error @ Error::Request { .. }) => {
                let text = error.rejection_text().unwrap_or_else(|| error.to_string());
                Err(Failed::Refused(format!(
                    "the controller refused it: {text}"
                )))
            }
            Err(Error::InvalidValue(why)) => Err(Failed::Refused(why)),
            Err(Error::ReadOnly) => Err(Failed::Refused(READ_ONLY.to_owned())),
            Err(error) => {
                self.reads = None;
                self.control_failed(&error).await;
                Err(Failed::Dropped(format!("not sent: {error}")))
            }
        };
        self.refresh_schedule(&write);
        // More unread alarms: the next one is a request of its own after the gap, not a new
        // command (it is asked for again with the time of now, and the same reply).
        if outcome.is_ok() && resolved.more > 0 {
            let next = Pending {
                wanted: Wanted::MarkAlarmsRead,
                asked_at: Instant::now(),
                asked: Asked {
                    who: std::mem::take(&mut asked.who),
                    what: std::mem::take(&mut asked.what),
                    key: asked.key,
                    reply: asked.reply.take(),
                    log: asked.log,
                },
            };
            lock(&shared.controls).entry(next.asked.key).or_insert(next);
            shared.wake.notify_one();
        } else {
            shared.finish(asked, outcome);
        }
        Some(Instant::now() + timing.readback)
    }

    /// The read after a write whose outcome was not known: it says whether it happened. The write
    /// is not sent again whatever it says.
    async fn finish_followup(&mut self, mut followup: Followup) -> Option<Instant> {
        let shared = self.shared.clone();
        self.refresh_schedule(&followup.write);
        match self.read_fresh(&followup.needs).await {
            Ok(fresh) => {
                let verdict = followup.write.verify(&fresh);
                self.reads = Some((Instant::now(), followup.needs.clone(), fresh));
                let outcome = if verdict == Verdict::TookEffect {
                    tracing::info!(
                        "floor heating: the controller shows that the control whose answer was \
                         lost ({}) did happen",
                        followup.why
                    );
                    Ok(Done::TookEffect)
                } else {
                    Err(Failed::Unknown(format!(
                        "{}; read back, the controller does not show it (yet): {verdict}",
                        followup.why
                    )))
                };
                shared.finish(followup.asked, outcome);
            }
            Err(error) => {
                self.control_failed(&error).await;
                followup.tries += 1;
                if followup.tries >= 3 {
                    shared.finish(
                        followup.asked,
                        Err(Failed::Unknown(format!(
                            "{}; reading it back failed too: {error}",
                            followup.why
                        ))),
                    );
                } else {
                    followup.due = Instant::now() + shared.timing.readback;
                    self.followup = Some(followup);
                }
            }
        }
        Some(Instant::now() + shared.timing.readback)
    }

    fn report(&mut self, room_id: i64, celsius: f64, outcome: WriteOutcome) {
        self.write_seq += 1;
        let seq = self.write_seq;
        self.publish(|snapshot| {
            snapshot.write = Some(WriteReport {
                seq,
                room_id,
                celsius,
                outcome,
            });
        });
    }
}
