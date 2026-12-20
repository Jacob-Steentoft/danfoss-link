//! The reads besides the rooms, made by the bridge's task on the same tunnel, right after each
//! successful read of the rooms.
//!
//! **Every poll** (a minute): `GET /api/system/info`, `/api/system/status`, `/api/modes` and
//! `/api/alarms`, one after the other: four requests, so a poll is five requests with the rooms.
//!
//! **About once an hour, and once at the start**, the slow things: the zones, the
//! temperature settings and each room with its weekly schedule (two requests and one per room).
//! They are spread: one per poll (see [`ExtraConfig::slow_per_poll`]), so a poll is never more
//! than six requests, and a round takes as many polls as it has reads. A room that appears later is read at once
//! (one per poll as well).
//!
//! **When something fails.** The reads only start after the rooms were read, so there is a
//! tunnel and the gate (see [`super::bridge::Timing`]) is open; a read that fails with a
//! connection error ends this poll's extras (nothing more is asked of a connection that just
//! failed) and a slow read that had not been done waits for the next poll. A failure is logged
//! once per outage of that read, counted (`Bridge::stats`), and does nothing to the room
//! path: the gate and the failure count of the rooms are not touched. What failed is simply
//! unknown (or keeps its old value, with its old `read_at`) in the [`HouseView`].
//!
//! **A read that does not answer** is given up after [`READ_TIMEOUT`] (25 s; the client's own limit
//! is 20 s a try and it tries twice) and counts as a failed connection, so the room path waits for
//! it for 25 s at most. **Connection failures are one outage**, not one per read: the first read
//! that a lost connection ends is said, the others that fail with it are only counted. A read
//! that ends the connection [`STRIKES`] (10) polls in a row although the reads before it worked
//! is left alone for an hour ([`MUTE_FOR`]), so a read that kills the tunnel cannot make a new
//! connection every minute for ever. Nothing here shuts the gate: the extras only run after a
//! successful read of the rooms, so while the relay or the controller is away they are not asked
//! at all and the back-off of the rooms is the only one.
//!
//! **The controller's clock** is measured at every poll, but an offset that moved by 3 s or
//! less is the same one (the measure is off by a second either way), so the end of a mode, which
//! is real time worked out with it, does not change by a second at every poll.
//!
//! **A list with an item that cannot be read** (an alarm, a mode) keeps what was known of the
//! others: the change log must not say they are gone and then new.
//!
//! **Texts it has no name for** (a house state, a mode, an alarm level, a room mode that is
//! `Other(..)`) are passed on as they came and logged once.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

use danfoss_link::Room;
use danfoss_link::control::{Needs, Snapshot as Reads};
use danfoss_link::model::{
    Alarm, HouseMode, Listing, ModeKind, RoomDetail, SystemInfo, SystemStatus, TemperatureSettings,
    Timestamp, Zone,
};
use tokio::sync::Notify;
use tokio::time::{Instant, timeout};

use super::bridge::{Kind, Source};
use super::house::{
    HouseView, Stamped, alarm_facts, mode_facts, mode_kind_text, mode_state_text, room_facts,
    room_mode_text, settings_facts, status_facts, system_facts, zone_facts,
};

/// The longest one read besides the rooms may take before it is given up on (the client's own limit
/// is 20 s a try and it tries twice; a source that never answers must not hold the room path).
pub const READ_TIMEOUT: Duration = Duration::from_secs(25);

/// A read that has dropped the connection this many polls in a row, although the reads before it
/// in the same poll worked, is left alone for [`MUTE_FOR`].
pub const STRIKES: u32 = 10;

/// How long a read that [`STRIKES`] times dropped the connection is left alone.
pub const MUTE_FOR: Duration = Duration::from_secs(60 * 60);

/// A clock offset that moved by no more than this since it was taken is the same one: the
/// measure is off by a second either way, and a mode's time must not wobble with it.
const OFFSET_NOISE: i64 = 3;

/// One read besides the rooms.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Extra {
    Info,
    Status,
    Modes,
    Alarms,
    Zones,
    Settings,
    Room(i64),
}

impl Extra {
    /// The quick ones are read at every poll.
    #[must_use]
    pub fn is_slow(&self) -> bool {
        matches!(self, Self::Zones | Self::Settings | Self::Room(_))
    }

    /// What it reads, for the counts in `Stats`.
    #[must_use]
    pub fn group(&self) -> &'static str {
        match self {
            Self::Info => "system info",
            Self::Status => "status",
            Self::Modes => "modes",
            Self::Alarms => "alarms",
            Self::Zones => "zones",
            Self::Settings => "temperature settings",
            Self::Room(_) => "room schedules",
        }
    }

    fn label(&self, rooms: &[Room]) -> String {
        match self {
            Self::Room(id) => match rooms.iter().find(|r| r.id == *id) {
                Some(room) => format!("the schedule of {}", room.name),
                None => format!("the schedule of room {id}"),
            },
            other => format!("the {}", other.group()),
        }
    }
}

/// What a read gave.
#[derive(Debug)]
pub enum ExtraAnswer {
    Info(SystemInfo),
    Status(SystemStatus),
    Modes(Listing<HouseMode>),
    Alarms(Listing<Alarm>),
    Zones(Listing<Zone>),
    Settings(TemperatureSettings),
    /// Boxed: a week's schedule makes them the largest of the answers.
    Room(Box<RoomDetail>),
}

/// How the slow reads are spread. [`ExtraConfig::default`] has the production values.
#[derive(Debug, Clone)]
pub struct ExtraConfig {
    /// A round of the slow reads starts this long after the one before started.
    pub slow_every: Duration,
    /// At most this many slow reads in one poll.
    pub slow_per_poll: usize,
}

impl Default for ExtraConfig {
    fn default() -> Self {
        Self {
            slow_every: Duration::from_secs(60 * 60),
            slow_per_poll: 1,
        }
    }
}

/// What one poll's extras came to.
#[derive(Debug, Default)]
pub struct Report {
    /// The new picture, when something was read.
    pub view: Option<HouseView>,
    pub ok: u64,
    /// The groups ([`Extra::group`]) of the reads that failed.
    pub failed: Vec<String>,
    /// The program is ending.
    pub stopped: bool,
    /// The outdoor temperature read in this poll.
    pub outdoor: Option<f64>,
}

/// A failure that means there is no working tunnel: asking again at once would only wait for
/// the same time-outs.
fn is_connect_failure(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::RelayUnreachable
            | Kind::RelayRefused
            | Kind::PeerNotAvailable
            | Kind::Routing
            | Kind::Tunnel
            | Kind::WrongController
            | Kind::ConnectionLost
            | Kind::Timeout
    )
}

/// A read that is failing, and whether the log has said so.
#[derive(Debug, Clone, Copy)]
struct Outage {
    /// It failed for want of a connection (not because the controller refused it).
    connect: bool,
    said: bool,
}

/// The state of the extra reads: what is waiting, what is failing, what was said.
pub struct Extras {
    config: ExtraConfig,
    view: HouseView,
    queue: VecDeque<Extra>,
    next_round: Option<Instant>,
    round_open: bool,
    seen_rooms: BTreeSet<i64>,
    failing: BTreeMap<Extra, Outage>,
    /// Reads that failed with a connection error the last time: they are asked last, so that
    /// a read that drops the connection every time cannot keep the others from being asked.
    last: BTreeSet<Extra>,
    /// Polls in a row that this read dropped the connection after others had worked.
    strikes: BTreeMap<Extra, u32>,
    /// Reads that are left alone until then.
    muted: BTreeMap<Extra, Instant>,
    said: BTreeSet<String>,
    controller_time: Option<Timestamp>,
    offset: Option<danfoss_link::model::ClockOffset>,
}

impl Extras {
    #[must_use]
    pub fn new(config: ExtraConfig) -> Self {
        Self {
            config,
            view: HouseView::default(),
            queue: VecDeque::new(),
            next_round: None,
            round_open: false,
            seen_rooms: BTreeSet::new(),
            failing: BTreeMap::new(),
            last: BTreeSet::new(),
            strikes: BTreeMap::new(),
            muted: BTreeMap::new(),
            said: BTreeSet::new(),
            controller_time: None,
            offset: None,
        }
    }

    /// Queues the slow reads that are due: a whole round when its time has come, and a room
    /// that was not there before.
    fn plan_slow(&mut self, now: Instant, rooms: &[Room]) {
        let fresh: Vec<i64> = rooms
            .iter()
            .map(|r| r.id)
            .filter(|id| !self.seen_rooms.contains(id))
            .collect();
        self.seen_rooms.extend(rooms.iter().map(|r| r.id));
        // What the controller no longer lists is no longer in the picture, nor waiting.
        let listed: BTreeSet<i64> = rooms.iter().map(|r| r.id).collect();
        self.view.rooms.retain(|id, _| listed.contains(id));
        self.queue
            .retain(|e| !matches!(e, Extra::Room(id) if !listed.contains(id)));
        if !self.round_open && self.next_round.is_none_or(|at| now >= at) {
            self.round_open = true;
            self.next_round = Some(now + self.config.slow_every);
            self.queue.clear();
            self.queue.push_back(Extra::Zones);
            self.queue.push_back(Extra::Settings);
            self.queue.extend(rooms.iter().map(|r| Extra::Room(r.id)));
        } else {
            for id in fresh {
                let read = Extra::Room(id);
                if !self.queue.contains(&read) {
                    self.queue.push_back(read);
                    self.round_open = true;
                }
            }
        }
    }

    /// Makes a read due at the next poll (the zones' or a room's schedule after a write to it),
    /// ahead of the hourly round, so that what Home Assistant shows is what the controller has
    /// whatever came of the write.
    pub fn refresh(&mut self, read: Extra) {
        self.muted.remove(&read);
        if !self.queue.contains(&read) {
            self.queue.push_front(read);
        }
    }

    fn say_once(&mut self, key: String, line: impl FnOnce() -> String) {
        if self.said.insert(key) {
            tracing::info!("floor heating: {}", line());
        }
    }

    /// Passes a text that the client has no name for on, and says so once.
    fn unknown(&mut self, what: &str, text: &str) {
        self.say_once(format!("{what}={text}"), || {
            format!(
                "the controller sent {what} `{text}`, which this bridge has no name for; it is \
                 passed on as it is"
            )
        });
    }

    fn skipped(&mut self, what: &str, count: usize) {
        if count > 0 {
            self.say_once(format!("skipped {what}={count}"), || {
                format!(
                    "{count} item(s) in the controller's {what} could not be read and are left \
                     out"
                )
            });
        }
    }

    /// The reads of one poll. `rooms` is what the rooms read gave a moment ago.
    pub async fn run(
        &mut self,
        source: &mut dyn Source,
        rooms: &[Room],
        now: Instant,
        stop: &Notify,
    ) -> Report {
        let mut report = Report::default();
        self.plan_slow(now, rooms);
        self.muted.retain(|_, until| *until > now);
        let mut todo: VecDeque<Extra> =
            VecDeque::from([Extra::Info, Extra::Status, Extra::Modes, Extra::Alarms]);
        for _ in 0..self.config.slow_per_poll {
            match self.queue.pop_front() {
                Some(read) => todo.push_back(read),
                None => break,
            }
        }
        // A read that keeps dropping the connection is left alone for a while (see `STRIKES`).
        todo.retain(|e| !self.muted.contains_key(e));
        // Stable: what dropped the connection last time goes to the end.
        todo.make_contiguous()
            .sort_by_key(|e| self.last.contains(e));
        let mut changed = false;
        while let Some(what) = todo.pop_front() {
            let answer = {
                let stopped = stop.notified();
                tokio::select! {
                    // No answer at all is an error too: the room path must not wait for it.
                    answer = timeout(READ_TIMEOUT, source.extra(what.clone())) => {
                        answer.unwrap_or(Err(danfoss_link::Error::Timeout(
                            "waiting for a read besides the rooms",
                        )))
                    }
                    () = stopped => {
                        report.stopped = true;
                        break;
                    }
                }
            };
            let at = Instant::now();
            match answer {
                Ok(answer) => {
                    let wall = source.wall_clock();
                    self.apply(answer, at, wall, rooms, &mut report);
                    report.ok += 1;
                    changed = true;
                    self.last.remove(&what);
                    self.strikes.remove(&what);
                    if self.failing.remove(&what).is_some_and(|outage| outage.said) {
                        tracing::info!("floor heating: {} can be read again", what.label(rooms));
                    }
                }
                Err(error) => {
                    let kind = Kind::of(&error);
                    report.failed.push(what.group().to_owned());
                    let connect = is_connect_failure(kind);
                    // A lost connection is one outage however many reads it ends: said once
                    // (by the first read it ended), not once per read.
                    let first = !self.failing.contains_key(&what);
                    let say =
                        first && !(connect && self.failing.values().any(|o| o.connect && o.said));
                    if first {
                        self.failing
                            .insert(what.clone(), Outage { connect, said: say });
                    }
                    if say {
                        tracing::warn!(
                            "floor heating: reading {} failed ({}): {error}; what it showed \
                             before is kept, the room readings go on (further failures of this \
                             kind are counted, not logged)",
                            what.label(rooms),
                            kind.name()
                        );
                    }
                    if connect {
                        self.last.insert(what.clone());
                        // The reads before it worked, so it is this read that ended the
                        // connection: too many times in a row and it is left alone.
                        if report.ok > 0 {
                            let strikes = self.strikes.entry(what.clone()).or_default();
                            *strikes += 1;
                            if *strikes >= STRIKES {
                                self.muted.insert(what.clone(), at + MUTE_FOR);
                                tracing::warn!(
                                    "floor heating: reading {} has ended the connection {} \
                                     polls in a row while the other reads worked; it is not \
                                     asked again for an hour",
                                    what.label(rooms),
                                    *strikes
                                );
                            }
                        }
                        // Nothing more is asked of a connection that just failed; the slow
                        // reads that were not done wait for the next poll.
                        let mut back: Vec<Extra> = vec![what];
                        back.extend(todo.drain(..));
                        for read in back.into_iter().rev().filter(Extra::is_slow) {
                            self.queue.push_front(read);
                        }
                        break;
                    }
                }
            }
        }
        if self.round_open && self.queue.is_empty() {
            self.round_open = false;
            if !self.view.complete {
                self.view.complete = true;
                changed = true;
            }
        }
        if changed {
            report.view = Some(self.view.clone());
        }
        report
    }

    /// What a control has just read (see [`Needs`]) put in the picture of the house, so that
    /// what Home Assistant shows follows a write at once and not at the next poll. Returns the new
    /// picture. The system info is always in it (the clock first: the times of the modes need
    /// it); the status is not read for a control and stays as it was.
    pub fn absorb(
        &mut self,
        reads: &Reads,
        needs: &Needs,
        at: Instant,
        wall: std::time::SystemTime,
        rooms: &[Room],
    ) -> Option<HouseView> {
        let mut report = Report::default();
        let mut any = false;
        let mut answers: Vec<ExtraAnswer> = Vec::new();
        if let Some(info) = &reads.info {
            answers.push(ExtraAnswer::Info(info.clone()));
        }
        if needs.modes {
            answers.push(ExtraAnswer::Modes(Listing {
                items: reads.modes.clone(),
                skipped: Vec::new(),
            }));
        }
        if needs.alarms {
            answers.push(ExtraAnswer::Alarms(Listing {
                items: reads.alarms.clone(),
                skipped: Vec::new(),
            }));
        }
        if needs.zones && !reads.zones.is_empty() {
            answers.push(ExtraAnswer::Zones(Listing {
                items: reads.zones.clone(),
                skipped: Vec::new(),
            }));
        }
        if needs.settings
            && let Some(settings) = &reads.settings
        {
            answers.push(ExtraAnswer::Settings(settings.clone()));
        }
        // A room read for its own weekly schedule (a schedule edit of a room outside the living
        // zone): what it says is what the schedule entities show, right after the write.
        for id in &needs.room_details {
            if let Some(room) = reads.room(*id)
                && room.schedule.is_some()
            {
                answers.push(ExtraAnswer::Room(Box::new(room.clone())));
            }
        }
        for answer in answers {
            self.apply(answer, at, wall, rooms, &mut report);
            any = true;
        }
        any.then(|| self.view.clone())
    }

    fn apply(
        &mut self,
        answer: ExtraAnswer,
        at: Instant,
        wall: std::time::SystemTime,
        rooms: &[Room],
        report: &mut Report,
    ) {
        match answer {
            ExtraAnswer::Info(info) => {
                let mut facts = system_facts(&info, wall);
                self.controller_time = info.system_time.clone();
                // The measure is off by a second either way: the offset that is shown and used
                // for the times of the modes is only replaced by one that has really moved, so
                // that a mode's end does not change by a second at every poll.
                if let Some(measured) = facts.clock_offset {
                    let same = self
                        .offset
                        .is_some_and(|o| (measured.seconds() - o.seconds()).abs() <= OFFSET_NOISE);
                    if !same {
                        self.offset = Some(measured);
                    }
                    facts.clock_offset = self.offset;
                } else {
                    self.offset = None;
                }
                self.view.system = Some(Stamped {
                    value: facts,
                    read_at: at,
                });
            }
            ExtraAnswer::Status(status) => {
                let facts = status_facts(&status);
                if let Some(state) = facts.house_state.as_ref().filter(|s| !s.is_known()) {
                    let text = state.to_string();
                    self.unknown("the house state", &text);
                }
                report.outdoor = facts.outdoor_temperature;
                self.view.status = Some(Stamped {
                    value: facts,
                    read_at: at,
                });
            }
            ExtraAnswer::Modes(list) => {
                self.skipped("modes", list.skipped.len());
                let mut facts: Vec<_> = list
                    .items
                    .iter()
                    .map(|m| mode_facts(m, self.controller_time.as_ref(), self.offset))
                    .collect();
                // A list with an item that could not be read does not say that the others are
                // gone: what was known of them stays (or the change log would call it a
                // disappearance and then a new one).
                if !list.skipped.is_empty()
                    && let Some(before) = &self.view.modes
                {
                    for old in &before.value {
                        if !facts.iter().any(|m| m.kind == old.kind) {
                            facts.push(old.clone());
                        }
                    }
                }
                for (mode, item) in facts.iter().zip(&list.items) {
                    // A boost that is on and has no end: said once, with what the controller
                    // gave (a boost started at the unit has been seen with none).
                    if mode.kind == ModeKind::Boost && mode.is_active() && mode.end.is_none() {
                        let given = |t: &Option<Timestamp>| {
                            t.as_ref()
                                .map_or_else(|| "none".to_owned(), |t| t.text.clone())
                        };
                        let line = format!(
                            "the ventilation boost is on and the controller gives it no end \
                             (start {}, end {}): no end is shown for it",
                            given(&item.start_time),
                            given(&item.end_time)
                        );
                        self.say_once(format!("boost without end {line}"), || line.clone());
                    }
                    if !mode.kind.is_known() {
                        let text = mode_kind_text(&mode.kind);
                        self.unknown("the house mode", &text);
                    }
                    if let Some(state) = mode.state.as_ref().filter(|s| !s.is_known()) {
                        let text = mode_state_text(Some(state));
                        self.unknown("the state of a house mode", &text);
                    }
                }
                self.view.modes = Some(Stamped {
                    value: facts,
                    read_at: at,
                });
            }
            ExtraAnswer::Alarms(list) => {
                self.skipped("alarms", list.skipped.len());
                let mut facts: Vec<_> = list.items.iter().map(|a| alarm_facts(a, rooms)).collect();
                // As for the modes: an unreadable item is not a reason to call the rest gone.
                if !list.skipped.is_empty()
                    && let Some(before) = &self.view.alarms
                {
                    for old in &before.value {
                        if !facts.iter().any(|a| a.id == old.id) {
                            facts.push(old.clone());
                        }
                    }
                }
                for alarm in &facts {
                    if let Some(level) = alarm.level.as_ref().filter(|l| !l.is_known()) {
                        let text = level.to_string();
                        self.unknown("the alarm level", &text);
                    }
                    // Counted as a problem all the same (see `AlarmFacts::is_problem`).
                    if alarm.level.is_none() {
                        self.say_once(format!("alarm {} has no level", alarm.id), || {
                            format!(
                                "the alarm {} at the controller has no level; it counts as a \
                                 problem",
                                alarm.id
                            )
                        });
                    }
                }
                self.view.alarms = Some(Stamped {
                    value: facts,
                    read_at: at,
                });
            }
            ExtraAnswer::Zones(zones) => {
                let facts: Vec<_> = zones.items.iter().map(zone_facts).collect();
                for mode in facts.iter().filter_map(|z| z.mode.as_ref()) {
                    if !mode.is_known() {
                        let text = room_mode_text(Some(mode));
                        self.unknown("a zone's mode", &text);
                    }
                }
                self.view.zones = Some(Stamped {
                    value: facts,
                    read_at: at,
                });
            }
            ExtraAnswer::Settings(settings) => {
                self.view.settings = Some(Stamped {
                    value: settings_facts(&settings),
                    read_at: at,
                });
            }
            ExtraAnswer::Room(room) => {
                let facts = room_facts(&room);
                if let Some(mode) = facts.mode.as_ref().filter(|m| !m.is_known()) {
                    let text = room_mode_text(Some(mode));
                    self.unknown("a room's mode", &text);
                }
                self.view.rooms.insert(
                    facts.id,
                    Stamped {
                        value: facts,
                        read_at: at,
                    },
                );
            }
        }
    }
}
