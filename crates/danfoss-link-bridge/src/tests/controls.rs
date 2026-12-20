//! The controls: switches, numbers, selects and the button in Home Assistant, and the handle for
//! a program, against the stand-in controller of `danfoss-link` (`FakeGrid` on 127.0.0.1) seeded
//! with the synthetic survey, through the real client and the MQTT side on a fake broker. These run
//! in real time (a real socket), with short gaps; the 30 second rule is tested with a deadline of
//! two seconds.
//!
//! The test's wall clock is fixed: [`FAST`] behind the controller's `systemTime` in the fixture.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use danfoss_link::control::{Clock, Context, Needs, RegulationType, Snapshot as Reads, Write};
use danfoss_link::model::Timestamp;
use danfoss_link::pairing::{PairingOptions, pair};
use danfoss_link::testing::{FakeGrid, GridConfig, House};
use danfoss_link::{ClientOptions, Credentials, Error, RelayOptions, Timeouts};

use super::*;
use crate::bridge::{BoxFuture, ClientSource, ControlTiming, Extra, ExtraAnswer, ExtraConfig};
use crate::controls::Wanted;
use crate::house::utc_text;
use crate::ids::{slug, temperature_text};

mod editor;
mod schedule;

// ---- The fixture ----

struct Fixture {
    house: House,
    rooms: Vec<Value>,
}

/// The synthetic survey that the stand-in controller is seeded with.
fn fixture() -> &'static Fixture {
    static FIXTURE: OnceLock<Fixture> = OnceLock::new();
    FIXTURE.get_or_init(|| {
        let (house, rooms) =
            House::from_survey(&House::survey_dir()).expect("the synthetic survey");
        Fixture { house, rooms }
    })
}

/// A room of the living zone.
const ROOM: i64 = 6;
/// The two rooms in no zone.
const BATH_A: i64 = 8;
const BATH_B: i64 = 4;

fn room(id: i64) -> &'static Value {
    fixture()
        .rooms
        .iter()
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("room {id} in the fixture"))
}

fn name_of(id: i64) -> String {
    room(id)["name"].as_str().expect("a name").to_owned()
}

fn slug_of(id: i64) -> String {
    slug(&name_of(id))
}

/// `danfoss/<room>/<what>`.
fn room_topic(id: i64, what: &str) -> String {
    format!("danfoss/{}/{what}", slug_of(id))
}

fn number(value: &Value) -> f64 {
    value.as_f64().expect("a number")
}

fn sys(name: &str) -> String {
    format!("danfoss/_system/{name}")
}

// ---- The clock ----

/// How far the controller's clock is ahead of the test's wall clock.
const FAST: i64 = 600;

/// The controller's clock in the fixture.
fn system_time() -> Timestamp {
    Timestamp::parse(
        fixture().house.info["systemTime"]
            .as_str()
            .expect("systemTime"),
    )
    .expect("a time")
}

/// The test's wall clock: [`FAST`] behind the controller's.
fn unix_now() -> i64 {
    system_time().unix_seconds() - FAST
}

fn real_now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(u64::try_from(unix_now()).unwrap())
}

/// What the controller is told for a real moment: the client's own conversion, on the fixture's
/// clock.
fn controller_text(real_unix: i64) -> String {
    let clock = Clock::new(system_time(), unix_now());
    assert_eq!(clock.offset.seconds(), FAST);
    clock.controller_text(real_unix)
}

// ---- The stand-in controller and the bridge ----

fn relay_for(grid: &FakeGrid) -> RelayOptions {
    RelayOptions {
        addrs: vec![grid.relay_addr()],
        timeouts: Timeouts {
            connect: secs(5),
            tls_handshake: secs(10),
            control_reply: secs(5),
            routing_step: secs(5),
            request: secs(10),
            ping_reply: secs(2),
        },
        ..RelayOptions::default()
    }
}

async fn paired(grid: &FakeGrid) -> Credentials {
    pair(
        "0012-3456-7890",
        "Test App",
        &PairingOptions {
            relay: relay_for(grid),
        },
    )
    .await
    .expect("pairing against the fake")
}

/// The real client, with switches that make it misbehave at one point.
struct Wrapped {
    inner: ClientSource,
    /// The controller cannot be reached at all.
    down: Arc<AtomicBool>,
    /// The tunnel is cut at the next write (after the request was handed to it).
    cut_next_write: Arc<AtomicBool>,
    /// The read after the next write that is sent fails (once).
    fail_read_back: Arc<AtomicBool>,
    read_back_pending: Arc<AtomicBool>,
    grid: Arc<FakeGrid>,
}

impl Wrapped {
    fn gone() -> Error {
        Error::PeerNotAvailable("the test has taken the controller away".to_owned())
    }
}

impl Source for Wrapped {
    fn rooms(&mut self) -> BoxFuture<'_, Result<Vec<danfoss_link::Room>, Error>> {
        if self.down.load(Ordering::SeqCst) {
            return Box::pin(async { Err(Self::gone()) });
        }
        self.inner.rooms()
    }
    fn set_setpoint(&mut self, room_id: i64, celsius: f64) -> BoxFuture<'_, Result<(), Error>> {
        self.inner.set_setpoint(room_id, celsius)
    }
    fn reopen(&mut self) -> BoxFuture<'_, ()> {
        self.inner.reopen()
    }
    fn close(&mut self) -> BoxFuture<'_, ()> {
        self.inner.close()
    }
    fn reads_extras(&self) -> bool {
        true
    }
    fn extra(&mut self, what: Extra) -> BoxFuture<'_, Result<ExtraAnswer, Error>> {
        if self.down.load(Ordering::SeqCst) {
            return Box::pin(async { Err(Self::gone()) });
        }
        self.inner.extra(what)
    }
    fn wall_clock(&self) -> SystemTime {
        real_now()
    }
    fn read_for(&mut self, needs: &Needs) -> BoxFuture<'_, Result<Reads, Error>> {
        if self.down.load(Ordering::SeqCst) || self.read_back_pending.swap(false, Ordering::SeqCst)
        {
            return Box::pin(async { Err(Self::gone()) });
        }
        self.inner.read_for(needs)
    }
    fn apply(
        &mut self,
        write: &Write,
        ctx: &Context,
    ) -> BoxFuture<'_, Result<danfoss_link::control::Applied, Error>> {
        if self.down.load(Ordering::SeqCst) {
            return Box::pin(async { Err(Self::gone()) });
        }
        if self.fail_read_back.swap(false, Ordering::SeqCst) {
            // The reads before the write are done: the next one is the read-back.
            self.read_back_pending.store(true, Ordering::SeqCst);
        }
        if self.cut_next_write.swap(false, Ordering::SeqCst) {
            self.grid.set(|s| s.drop_tunnel_on_requests = 1);
        }
        self.inner.apply(write, ctx)
    }
}

struct World {
    grid: Arc<FakeGrid>,
    broker: FakeBroker,
    bridge: Bridge,
    log: Log,
    down: Arc<AtomicBool>,
    cut_next_write: Arc<AtomicBool>,
    fail_read_back: Arc<AtomicBool>,
    serving: Option<Serving>,
    _guard: tracing::subscriber::DefaultGuard,
}

struct Opts {
    /// The client is read-only and so is the bridge.
    read_only: bool,
    control: ControlTiming,
    /// Put on the broker before the bridge connects.
    before: fn(&FakeBroker),
    /// Done to the stand-in controller before the bridge connects.
    grid: fn(&FakeGrid),
    /// The broker to use (a fresh one when `None`).
    broker: Option<FakeBroker>,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            read_only: false,
            control: ControlTiming {
                gap: Duration::from_millis(200),
                deadline: secs(30),
                reads_max_age: secs(60),
            },
            before: |_| {},
            grid: |_| {},
            broker: None,
        }
    }
}

impl World {
    async fn new() -> Self {
        Self::with(Opts::default()).await
    }

    async fn with(opts: Opts) -> Self {
        let (log, guard) = capture();
        let grid = Arc::new(FakeGrid::start(GridConfig::default()).await.unwrap());
        grid.seed_from_survey(&House::survey_dir()).unwrap();
        (opts.grid)(&grid);
        let credentials = paired(&grid).await;
        let timing = Timing {
            poll: Duration::from_millis(300),
            retry_first: Duration::from_millis(100),
            retry_max: Duration::from_millis(400),
            peer_retry_max: Duration::from_millis(400),
            jitter: 0.0,
            write_gap: secs(60),
            max_command_age: secs(300),
            readback: Duration::from_millis(100),
            peer_warn_after: secs(600),
        };
        let options = ClientOptions {
            relay: relay_for(&grid),
            read_only: opts.read_only,
            ..ClientOptions::default()
        };
        let down = Arc::new(AtomicBool::new(false));
        let cut_next_write = Arc::new(AtomicBool::new(false));
        let fail_read_back = Arc::new(AtomicBool::new(false));
        let source = Wrapped {
            inner: ClientSource::new(credentials, options)
                .with_extras()
                .with_wall_clock(real_now),
            down: down.clone(),
            cut_next_write: cut_next_write.clone(),
            fail_read_back: fail_read_back.clone(),
            read_back_pending: Arc::new(AtomicBool::new(false)),
            grid: grid.clone(),
        };
        let poll = timing.poll;
        let bridge = Bridge::start_with(
            Box::new(source),
            Config {
                read_only: opts.read_only,
                timing,
            },
            ExtraConfig {
                slow_every: secs(3600),
                slow_per_poll: 12,
            },
        );
        bridge.set_control_timing(opts.control);
        let broker = opts.broker.unwrap_or_default();
        (opts.before)(&broker);
        let serving = Serving::start(&bridge, test_settings(opts.read_only, poll), &broker);
        Self {
            grid,
            broker,
            bridge,
            log,
            down,
            cut_next_write,
            fail_read_back,
            serving: Some(serving),
            _guard: guard,
        }
    }

    /// A world where everything of the first round has been published.
    async fn ready() -> Self {
        let world = Self::new().await;
        world.settled().await;
        world
    }

    async fn settled(&self) {
        self.eventually("the controls are declared and shown", |w| {
            w.state(&sys("living_zone_mode")).is_some()
                && w.state(&sys("vacation_temperature")).is_some()
                && w.state(&sys("ventilation_boost")).is_some()
                && w.state(&room_topic(ROOM, "at_home")).is_some()
                && w.state(&room_topic(BATH_A, "regulation_mode")).is_some()
        })
        .await;
    }

    async fn eventually(&self, what: &str, condition: impl Fn(&Self) -> bool) {
        for _ in 0..1200 {
            if condition(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "never: {what}\n{:?}",
            self.log
                .lines(&["floor heating"])
                .iter()
                .rev()
                .take(15)
                .collect::<Vec<_>>()
        );
    }

    fn state(&self, topic: &str) -> Option<String> {
        retained_text(&self.broker, topic)
    }

    fn config(&self, component: &str, object: &str) -> Value {
        discovered(&self.broker, component, &format!("danfoss_{object}"))
            .unwrap_or_else(|| panic!("no config for {component} danfoss_{object}"))
    }

    fn say(&self, topic: &str, payload: &str) {
        self.broker.publish(Publish::text(topic, payload));
    }

    /// The writes the controller has seen, as `METHOD path body`.
    fn writes(&self) -> Vec<(String, String, Value)> {
        self.grid
            .writes()
            .into_iter()
            .map(|r| (r.method, r.uri, r.content.unwrap_or(Value::Null)))
            .collect()
    }

    async fn after_writes(&self, count: usize) {
        self.eventually("the writes", |w| w.grid.writes().len() >= count)
            .await;
    }

    /// Long enough for several polls and every gap.
    async fn quiet(&self) {
        tokio::time::sleep(Duration::from_millis(1500)).await;
    }

    async fn shut_down(mut self) {
        let serving = self.serving.take().expect("running");
        serving.stop().await.expect("a clean stop");
    }
}

fn put(path: &str, body: Value) -> (String, String, Value) {
    ("PUT".to_owned(), path.to_owned(), body)
}

fn patch(path: &str, body: Value) -> (String, String, Value) {
    ("PATCH".to_owned(), path.to_owned(), body)
}

#[tokio::test]
async fn every_control_has_its_payload_and_its_state_for_the_synthetic_house() {
    within(secs(120), async {
        let world = World::ready().await;
        let fixture = fixture();
        let on = |read: &str| json!({"topic": sys(&format!("online/{read}"))});
        let availability = |read: &str| json!([{"topic": "danfoss/bridge/status"}, on(read)]);
        let device = json!({"identifiers": ["danfoss_link_controller"], "name": "Danfoss Link",
            "manufacturer": "Danfoss", "model": "Danfoss Link CC"});
        let base =
            |name: &str, suffix: &str, state: Option<String>, command: String, read: &str| {
                let mut config = json!({
                    "name": name,
                    "unique_id": format!("danfoss_link_{suffix}"),
                    "device": device,
                    "availability": availability(read),
                    "availability_mode": "all",
                    "command_topic": command,
                });
                if let Some(state) = state {
                    config["state_topic"] = json!(state);
                }
                config
            };
        let with = |mut config: Value, extra: Value| {
            for (key, value) in extra.as_object().unwrap() {
                config[key] = value.clone();
            }
            config
        };
        // The house.
        assert_eq!(
            world.config("switch", "ventilation_boost"),
            with(
                base(
                    "Ventilation boost",
                    "ventilation_boost",
                    Some(sys("ventilation_boost")),
                    sys("ventilation_boost/set"),
                    "control_modes"
                ),
                json!({"icon": "mdi:fan"})
            )
        );
        assert_eq!(
            world.config("switch", "pause_heating"),
            with(
                base(
                    "Pause heating",
                    "pause_heating",
                    Some(sys("pause_heating")),
                    sys("pause_heating/set"),
                    "control_modes"
                ),
                json!({"icon": "mdi:pause-circle-outline"})
            )
        );
        assert_eq!(
            world.config("number", "pause_length"),
            with(
                base(
                    "Pause length",
                    "pause_length",
                    Some(sys("pause_length")),
                    sys("pause_length/set"),
                    "modes"
                ),
                json!({"min": 1, "max": 72, "step": 1, "unit_of_measurement": "h",
                    "device_class": "duration", "mode": "box", "icon": "mdi:timer-outline",
                    "entity_category": "config"})
            )
        );
        assert_eq!(
            world.config("switch", "vacation"),
            with(
                base(
                    "Vacation",
                    "vacation",
                    Some(sys("vacation")),
                    sys("vacation/set"),
                    "control_modes"
                ),
                json!({"icon": "mdi:beach"})
            )
        );
        assert_eq!(
            world.config("number", "vacation_length"),
            with(
                base(
                    "Vacation length",
                    "vacation_length",
                    Some(sys("vacation_length")),
                    sys("vacation_length/set"),
                    "modes"
                ),
                json!({"min": 0, "max": 60, "step": 1, "unit_of_measurement": "d",
                    "device_class": "duration", "mode": "box", "icon": "mdi:calendar-range",
                    "entity_category": "config"})
            )
        );
        let status = world.config("sensor", "vacation_status");
        assert_eq!(status["device_class"], "enum");
        assert_eq!(status["options"], json!(["off", "planned", "active"]));
        assert!(status.get("command_topic").is_none());
        assert_eq!(
            world.config("switch", "home_now"),
            with(
                base(
                    "Home now",
                    "home_now",
                    Some(sys("home_now")),
                    sys("home_now/set"),
                    "control_modes"
                ),
                json!({"icon": "mdi:home-thermometer"})
            )
        );
        let vacation_setting = &fixture.house.temperature_settings["vacationTemperature"];
        assert_eq!(
            world.config("number", "vacation_temperature"),
            with(
                base(
                    "Vacation temperature",
                    "vacation_temperature",
                    Some(sys("vacation_temperature")),
                    sys("vacation_temperature/set"),
                    "settings"
                ),
                json!({"min": vacation_setting["minSetpoint"],
                    "max": vacation_setting["maxSetpoint"], "step": 0.5,
                    "unit_of_measurement": "°C", "device_class": "temperature", "mode": "box",
                    "icon": "mdi:thermometer-low", "entity_category": "config"})
            )
        );
        let button = world.config("button", "mark_alarms_read");
        assert_eq!(
            button,
            with(
                base(
                    "Mark alarms read",
                    "mark_alarms_read",
                    None,
                    sys("mark_alarms_read/set"),
                    "alarms"
                ),
                json!({"icon": "mdi:bell-check-outline"})
            )
        );
        assert_eq!(
            world.config("select", "living_zone_mode"),
            with(
                base(
                    "Living zone mode",
                    "living_zone_mode",
                    Some(sys("living_zone_mode")),
                    sys("living_zone_mode/set"),
                    "zone"
                ),
                json!({"options": ["Schedule", "Manual"], "icon": "mdi:calendar-clock",
                    "entity_category": "config"})
            )
        );
        let boost_end = world.config("sensor", "ventilation_boost_end");
        assert_eq!(boost_end["device_class"], "timestamp");
        assert!(boost_end.get("command_topic").is_none());
        // A room: the numbers for its plan, and (outside the living zone) its mode.
        let (room_slug, room_name) = (slug_of(ROOM), name_of(ROOM));
        assert_eq!(
            world.config("number", &format!("{room_slug}_at_home_temperature")),
            with(
                base(
                    "at-home temperature",
                    &format!("{room_slug}_at_home_temperature"),
                    Some(room_topic(ROOM, "at_home")),
                    room_topic(ROOM, "at_home/set"),
                    "available"
                ),
                json!({"min": room(ROOM)["minSetpoint"], "max": room(ROOM)["maxSetpoint"],
                "step": 0.5, "unit_of_measurement": "°C",
                "device_class": "temperature", "mode": "box", "entity_category": "config",
                "device": {"identifiers": [format!("danfoss_link_{room_slug}")],
                    "name": format!("Danfoss Link {room_name}"),
                    "manufacturer": "Danfoss", "model": "Danfoss Link CC"},
                "availability": [
                    {"topic": "danfoss/bridge/status"},
                    {"topic": room_topic(ROOM, "available")},
                ]})
            )
        );
        assert_eq!(
            world.config("number", &format!("{room_slug}_away_temperature"))["command_topic"],
            json!(room_topic(ROOM, "away/set"))
        );
        let mode = world.config("select", &format!("{}_regulation_mode", slug_of(BATH_A)));
        assert_eq!(mode["options"], json!(["Schedule", "Manual"]));
        assert_eq!(
            mode["command_topic"],
            json!(room_topic(BATH_A, "regulation_mode/set"))
        );
        assert_eq!(mode["name"], "mode");
        assert_eq!(
            mode["device"]["name"],
            json!(format!("Danfoss Link {}", name_of(BATH_A)))
        );
        assert_eq!(mode["entity_category"], "config");
        assert!(
            discovered(
                &world.broker,
                "select",
                &format!("danfoss_{room_slug}_regulation_mode")
            )
            .is_none(),
            "a room in the living zone has the zone's select, not one of its own"
        );

        // What each shows, from the controller.
        let vacation_temperature = temperature_text(number(&vacation_setting["setpoint"]));
        let zone_mode = fixture.house.zones[0]["regulationType"].as_str().unwrap();
        for (topic, value) in [
            ("ventilation_boost", "OFF"),
            ("pause_heating", "OFF"),
            ("pause_length", "2"),
            ("vacation", "OFF"),
            ("vacation_length", "7"),
            ("vacation_status", "off"),
            ("home_now", "OFF"),
            ("vacation_temperature", vacation_temperature.as_str()),
            ("living_zone_mode", zone_mode),
        ] {
            assert_eq!(world.state(&sys(topic)).as_deref(), Some(value), "{topic}");
        }
        assert_eq!(world.state(&sys("ventilation_boost_end")), None);
        let regulation = &room(ROOM)["regulation"];
        assert_eq!(
            world.state(&room_topic(ROOM, "at_home")),
            Some(temperature_text(number(&regulation["atHomeSetpoint"])))
        );
        assert_eq!(
            world.state(&room_topic(ROOM, "away")),
            Some(temperature_text(number(&regulation["awaySetpoint"])))
        );
        for id in [BATH_A, BATH_B] {
            assert_eq!(
                world.state(&room_topic(id, "regulation_mode")).as_deref(),
                room(id)["regulation"]["type"].as_str(),
                "room {id}"
            );
        }
        // Not one write for it: the controls only read until somebody asks.
        assert!(world.writes().is_empty());
        let requests = world.grid.requests();
        assert!(requests.iter().all(|r| r.method == "GET"));
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn requests_per_poll_are_the_same_with_the_controls_declared() {
    within(secs(120), async {
        let world = World::ready().await;
        world.quiet().await;
        let mut polls: Vec<Vec<String>> = Vec::new();
        for r in world.grid.requests() {
            if r.uri == "/api/rooms" {
                polls.push(Vec::new());
            }
            polls.last_mut().expect("the rooms come first").push(r.uri);
        }
        assert!(polls.len() >= 4, "{}", polls.len());
        // (The first poll reads the slow things at once in this setup; the last may be still
        // going on.)
        for poll in &polls[1..polls.len() - 1] {
            assert!(poll.len() <= 6, "{poll:?}");
            assert!(poll.contains(&"/api/modes".to_owned()));
        }
        assert!(world.writes().is_empty());
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn boost_on_and_off_is_one_request_each_and_the_state_is_the_controllers() {
    within(secs(120), async {
        let world = World::ready().await;
        world.say(&sys("ventilation_boost/set"), "ON");
        world
            .eventually("the switch on", |w| {
                w.state(&sys("ventilation_boost")).as_deref() == Some("ON")
            })
            .await;
        assert_eq!(
            world.writes(),
            vec![put(
                "/api/modes/boost",
                json!({"type": "Boost", "state": "Active"})
            )]
        );
        world
            .eventually("the end of the boost", |w| {
                w.state(&sys("ventilation_boost_end")).is_some()
            })
            .await;
        let end = world.state(&sys("ventilation_boost_end")).unwrap();
        assert!(end.ends_with('Z'), "{end}");
        assert!(
            Timestamp::parse(&end).unwrap().unix_seconds() > unix_now(),
            "{end}"
        );
        assert_eq!(world.log.count(&["Home Assistant asks"]), 1);
        assert_eq!(
            world
                .log
                .count(&["Home Assistant: start the ventilation unit's boost", "done"]),
            1
        );

        // On again: nothing to do, nothing sent.
        world.say(&sys("ventilation_boost/set"), "ON");
        world
            .eventually("said that nothing is to be done", |w| {
                w.log.count(&["so already"]) == 1
            })
            .await;
        assert_eq!(world.writes().len(), 1);

        world.say(&sys("ventilation_boost/set"), "OFF");
        world
            .eventually("the switch off", |w| {
                w.state(&sys("ventilation_boost")).as_deref() == Some("OFF")
            })
            .await;
        assert_eq!(world.writes().len(), 2);
        assert_eq!(
            world.writes()[1],
            put(
                "/api/modes/boost",
                json!({"type": "Boost", "state": "Inactive"})
            )
        );
        world
            .eventually("no end shown while it is off", |w| {
                w.state(&sys("online/boost_end")).as_deref() == Some("offline")
            })
            .await;
        // Off while off: nothing.
        world.say(&sys("ventilation_boost/set"), "OFF");
        world.quiet().await;
        assert_eq!(world.writes().len(), 2);
        // Every line of the log is one request and one outcome.
        assert_eq!(world.log.count(&["Home Assistant asks"]), 4);
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_controller_that_says_no_is_one_line_and_the_control_snaps_back() {
    within(secs(120), async {
        let world = World::ready().await;
        world.grid.set(|s| s.reject_next_writes = 1);
        world.say(&sys("ventilation_boost/set"), "ON");
        world
            .eventually("the refusal", |w| w.log.count(&["boost", "refused"]) == 1)
            .await;
        let line = &world.log.lines(&["refused"])[0];
        assert!(line.contains("the controller refused it"), "{line}");
        assert_eq!(world.writes().len(), 1);
        world.quiet().await;
        assert_eq!(world.writes().len(), 1, "never sent again");
        assert_eq!(
            world.state(&sys("ventilation_boost")).as_deref(),
            Some("OFF")
        );
        // Home Assistant is told the state again, even though it did not change.
        let again = world
            .broker
            .published()
            .into_iter()
            .filter(|m| m.topic == sys("ventilation_boost"))
            .count();
        assert!(again >= 2, "published again: {again}");
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_write_that_is_accepted_and_not_applied_is_reported_as_not_taken() {
    within(secs(120), async {
        let world = World::ready().await;
        world.grid.set(|s| s.ignore_next_writes = 1);
        world.say(&sys("ventilation_boost/set"), "ON");
        world
            .eventually("the report", |w| {
                w.log.count(&["accepted but not taken"]) == 1
            })
            .await;
        world.quiet().await;
        assert_eq!(world.writes().len(), 1);
        assert_eq!(
            world.state(&sys("ventilation_boost")).as_deref(),
            Some("OFF"),
            "what the controller shows"
        );
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_connection_cut_before_the_answer_is_read_back_and_never_sent_again() {
    within(secs(120), async {
        let world = World::ready().await;
        world.cut_next_write.store(true, Ordering::SeqCst);
        world.say(&sys("ventilation_boost/set"), "ON");
        world
            .eventually("the outcome", |w| {
                w.log.count(&["outcome unknown"]) + w.log.count(&["the controller shows that"]) >= 1
            })
            .await;
        world.quiet().await;
        // The stand-in records the request when it arrives and then drops the tunnel without
        // applying it: exactly one write was seen, the read-back shows it did not happen, and
        // nothing was sent again.
        assert_eq!(world.writes().len(), 1, "it is never sent again");
        assert_eq!(world.log.count(&["outcome unknown, not sent again"]), 1);
        assert_eq!(world.log.count(&["the controller shows that"]), 0);
        assert_eq!(
            world.state(&sys("ventilation_boost")).as_deref(),
            Some("OFF")
        );
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_command_that_cannot_be_sent_in_time_is_dropped_and_never_sent_late() {
    within(secs(120), async {
        let world = World::with(Opts {
            control: ControlTiming {
                gap: Duration::from_millis(200),
                deadline: secs(2),
                reads_max_age: secs(60),
            },
            ..Opts::default()
        })
        .await;
        world.settled().await;
        world.down.store(true, Ordering::SeqCst);
        world.say(&sys("pause_heating/set"), "ON");
        world
            .eventually("the drop", |w| {
                // (Said at once when the next try would be too late, else after the deadline.)
                w.log.count(&["not sent:", "cannot be reached"])
                    + w.log.count(&["not sent:", "waited more"])
                    == 1
            })
            .await;
        // The controller is back, later than the deadline: nothing is sent for the old command.
        world.down.store(false, Ordering::SeqCst);
        world.quiet().await;
        assert!(world.writes().is_empty(), "{:?}", world.writes());
        assert_eq!(world.state(&sys("pause_heating")).as_deref(), Some("OFF"));
        // And a command asked for now works.
        world.say(&sys("pause_heating/set"), "ON");
        world.after_writes(1).await;
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn two_quick_commands_for_one_control_are_one_request_and_the_last_wins() {
    within(secs(120), async {
        let world = World::with(gapped(3)).await;
        world.settled().await;
        world.say(&sys("ventilation_boost/set"), "ON");
        world.after_writes(1).await;
        // During the gap: off, on, off. Only the last is sent, when the gap is over.
        world.say(&sys("ventilation_boost/set"), "OFF");
        world.say(&sys("ventilation_boost/set"), "ON");
        world.say(&sys("ventilation_boost/set"), "OFF");
        world.after_writes(2).await;
        world.quiet().await;
        assert_eq!(world.writes().len(), 2);
        assert_eq!(world.writes()[1].2["state"], "Inactive");
        assert_eq!(world.log.count(&["replaced by a later request"]), 2);
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_command_retained_at_the_broker_does_nothing_when_the_bridge_connects() {
    within(secs(120), async {
        let world = World::with(Opts {
            before: |broker| {
                let retained = |topic: &str, payload: &str| {
                    broker.publish(
                        Publish::text(topic, payload)
                            .qos(QoS::AtLeastOnce)
                            .retain(true),
                    );
                };
                for topic in [
                    sys("pause_heating/set"),
                    sys("ventilation_boost/set"),
                    room_topic(ROOM, "at_home/set"),
                ] {
                    retained(&topic, "ON");
                }
                retained(&room_topic(ROOM, "at_home/set"), "25");
            },
            ..Opts::default()
        })
        .await;
        world.settled().await;
        world.quiet().await;
        assert!(world.writes().is_empty(), "{:?}", world.writes());
        assert_eq!(world.log.count(&["Home Assistant asks"]), 0);
        world.shut_down().await;
    })
    .await;
}

/// The words of every refusal of a read-only bridge.
fn read_only_detail(detail: &Value) -> bool {
    detail
        .as_str()
        .is_some_and(|d| d.contains("read-only") && d.contains("DANFOSS_READ_ONLY"))
}

#[tokio::test]
async fn a_read_only_bridge_shows_every_control_refuses_every_command_and_sends_nothing() {
    within(secs(120), async {
        let world = World::with(Opts {
            read_only: true,
            ..Opts::default()
        })
        .await;
        // Everything is declared and shows the controller's state.
        world.settled().await;
        for (component, object) in [
            ("switch", "ventilation_boost".to_owned()),
            ("switch", "pause_heating".to_owned()),
            ("number", "pause_length".to_owned()),
            ("switch", "vacation".to_owned()),
            ("switch", "home_now".to_owned()),
            ("number", "vacation_temperature".to_owned()),
            ("button", "mark_alarms_read".to_owned()),
            ("select", "living_zone_mode".to_owned()),
            ("number", format!("{}_at_home_temperature", slug_of(ROOM))),
            ("select", format!("{}_regulation_mode", slug_of(BATH_A))),
            ("climate", slug_of(ROOM)),
        ] {
            world.config(component, &object);
        }
        assert_eq!(
            world.state(&sys("ventilation_boost")).as_deref(),
            Some("OFF")
        );
        assert_eq!(world.state(&sys("pause_length")).as_deref(), Some("2"));
        assert!(world.state(&room_topic(ROOM, "target")).is_some());
        // Each command is refused, and "Last command" says so.
        let at_home = number(&room(ROOM)["regulation"]["atHomeSetpoint"]) + 0.5;
        let target = number(&room(ROOM)["setpoint"]["temperature"]) - 1.0;
        let commands = [
            (sys("ventilation_boost/set"), "ON".to_owned()),
            (sys("pause_heating/set"), "ON".to_owned()),
            (sys("pause_length/set"), "5".to_owned()),
            (sys("vacation/set"), "ON".to_owned()),
            (sys("vacation_length/set"), "3".to_owned()),
            (sys("home_now/set"), "ON".to_owned()),
            (
                sys("vacation_temperature/set"),
                other_vacation_temperature(),
            ),
            (sys("mark_alarms_read/set"), "PRESS".to_owned()),
            (sys("living_zone_mode/set"), "Manual".to_owned()),
            (sys("living_zone_monday/set"), "6-8".to_owned()),
            (room_topic(ROOM, "at_home/set"), at_home.to_string()),
            (
                room_topic(BATH_A, "regulation_mode/set"),
                "Schedule".to_owned(),
            ),
            (room_topic(ROOM, "set"), target.to_string()),
        ];
        let mut last = String::new();
        for (topic, payload) in &commands {
            world.say(topic, payload);
            world
                .eventually(&format!("{topic} is refused"), |w| {
                    w.state(LAST_COMMAND).as_deref() == Some("refused")
                        && w.broker
                            .retained_json(LAST_COMMAND_ATTRIBUTES)
                            .is_some_and(|a| a["command"] != last && read_only_detail(&a["detail"]))
                })
                .await;
            last = world
                .broker
                .retained_json(LAST_COMMAND_ATTRIBUTES)
                .and_then(|a| a["command"].as_str().map(str::to_owned))
                .unwrap_or_default();
        }
        // The handle is refused as well.
        let handle = world.bridge.heating();
        for outcome in [
            handle.ventilation_boost(true).await,
            handle.pause_for(secs(2 * 3600)).await,
            handle.set_room_target(ROOM, 21.5).await,
        ] {
            assert!(
                matches!(&outcome, Err(Failed::Refused(why)) if why.contains("read-only")),
                "{outcome:?}"
            );
        }
        world.quiet().await;
        assert!(world.writes().is_empty(), "{:?}", world.writes());
        // What is shown is still the controller's.
        assert_eq!(world.state(&sys("pause_length")).as_deref(), Some("2"));
        assert_eq!(world.state(&sys("vacation_length")).as_deref(), Some("7"));
        assert_eq!(world.state(&sys("pause_heating")).as_deref(), Some("OFF"));
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_pause_ends_at_now_plus_its_length_on_the_controllers_clock_and_resume_ends_it() {
    within(secs(120), async {
        let world = World::ready().await;
        let end = unix_now() + 2 * 3600;
        world.say(&sys("pause_heating/set"), "ON");
        world
            .eventually("the pause on", |w| {
                w.state(&sys("pause_heating")).as_deref() == Some("ON")
            })
            .await;
        assert_eq!(
            world.writes(),
            vec![put(
                "/api/modes/pause",
                json!({"type": "Pause", "state": "Active", "endTime": controller_text(end)})
            )]
        );
        // The end as a timestamp, in real time, to the minute.
        let minute = utc_text(end)[..17].to_owned();
        world
            .eventually("the end as a timestamp, in real time", |w| {
                w.state(&sys("house_mode_end"))
                    .is_some_and(|t| t.starts_with(&minute))
            })
            .await;
        assert_eq!(world.state(&sys("house_mode")).as_deref(), Some("pause"));
        world.say(&sys("pause_heating/set"), "OFF");
        world
            .eventually("the pause off", |w| {
                w.state(&sys("pause_heating")).as_deref() == Some("OFF")
            })
            .await;
        assert_eq!(
            world.writes()[1],
            put(
                "/api/modes/pause",
                json!({"type": "Pause", "state": "Inactive"})
            )
        );
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn the_pause_length_is_kept_and_a_length_that_makes_no_sense_is_refused_without_a_request() {
    within(secs(120), async {
        let world = World::ready().await;
        world.say(&sys("pause_length/set"), "5");
        world
            .eventually("the length", |w| {
                w.state(&sys("pause_length")).as_deref() == Some("5")
            })
            .await;
        for bad in ["0", "73", "2.5", "soon", "NaN"] {
            world.say(&sys("pause_length/set"), bad);
        }
        world
            .eventually("five refusals", |w| {
                w.log.count(&["for a control is refused"]) == 5
            })
            .await;
        assert_eq!(world.state(&sys("pause_length")).as_deref(), Some("5"));
        world.say(&sys("pause_heating/set"), "ON");
        world.after_writes(1).await;
        let end = unix_now() + 5 * 3600;
        assert_eq!(world.writes()[0].2["endTime"], json!(controller_text(end)));

        // The handle has the same bounds.
        let handle = world.bridge.heating();
        for hours in [0u64, 73, 1000] {
            let outcome = handle.pause_for(secs(hours * 3600)).await;
            assert!(
                matches!(&outcome, Err(Failed::Refused(why)) if why.contains("1 to 72 hours")),
                "{hours}: {outcome:?}"
            );
        }
        let far = real_now() + secs(100 * 3600);
        assert!(matches!(
            handle.pause_until(far).await,
            Err(Failed::Refused(_))
        ));
        assert_eq!(world.writes().len(), 1);
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_vacation_with_no_length_has_no_end_and_one_of_three_days_is_planned() {
    within(secs(120), async {
        let world = World::ready().await;
        // The default length is 7 days (not "no end"); no end is asked for on purpose.
        assert_eq!(world.state(&sys("vacation_length")).as_deref(), Some("7"));
        world.say(&sys("vacation_length/set"), "0");
        world
            .eventually("the length 0", |w| {
                w.state(&sys("vacation_length")).as_deref() == Some("0")
            })
            .await;
        world.say(&sys("vacation/set"), "ON");
        world
            .eventually("the vacation on", |w| {
                w.state(&sys("vacation")).as_deref() == Some("ON")
            })
            .await;
        assert_eq!(
            world.writes(),
            vec![put(
                "/api/modes/vacation",
                json!({"type": "Vacation", "state": "Active"})
            )]
        );
        assert_eq!(
            world.state(&sys("vacation_status")).as_deref(),
            Some("active")
        );
        world.say(&sys("vacation/set"), "OFF");
        world
            .eventually("the vacation off", |w| {
                w.state(&sys("vacation")).as_deref() == Some("OFF")
            })
            .await;
        assert_eq!(
            world.writes()[1],
            put(
                "/api/modes/vacation",
                json!({"type": "Vacation", "state": "Inactive"})
            )
        );
        assert_eq!(world.state(&sys("vacation_status")).as_deref(), Some("off"));

        // Three days: planned from the first whole minute at least a minute ahead.
        world.say(&sys("vacation_length/set"), "3");
        world
            .eventually("the length", |w| {
                w.state(&sys("vacation_length")).as_deref() == Some("3")
            })
            .await;
        world.say(&sys("vacation/set"), "ON");
        world
            .eventually("planned", |w| {
                w.state(&sys("vacation_status")).as_deref() == Some("planned")
            })
            .await;
        assert_eq!(world.state(&sys("vacation")).as_deref(), Some("ON"));
        let write = &world.writes()[2];
        assert_eq!(write.0, "PUT");
        assert_eq!(write.1, "/api/modes/vacation");
        let now = unix_now();
        let start = (now + 60 + 59).div_euclid(60) * 60;
        assert_eq!(write.2["startTime"], json!(controller_text(start)));
        assert_eq!(
            write.2["endTime"],
            json!(controller_text(start + 3 * 86_400))
        );
        // Cancelling a planned one is the same switch.
        world.say(&sys("vacation/set"), "OFF");
        world
            .eventually("cancelled", |w| {
                w.state(&sys("vacation_status")).as_deref() == Some("off")
            })
            .await;
        assert_eq!(world.writes().len(), 4);
        // Too long: refused here, nothing sent.
        world.say(&sys("vacation_length/set"), "61");
        world
            .eventually("refused", |w| {
                w.log.count(&["not a whole number from 0 to 60"]) == 1
            })
            .await;
        assert_eq!(world.state(&sys("vacation_length")).as_deref(), Some("3"));
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn home_now_is_for_the_rooms_of_the_zones_and_a_second_on_is_nothing() {
    within(secs(120), async {
        let world = World::ready().await;
        world.say(&sys("home_now/set"), "ON");
        world
            .eventually("home now on", |w| {
                w.state(&sys("home_now")).as_deref() == Some("ON")
            })
            .await;
        let writes = world.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, "PUT");
        assert_eq!(writes[0].1, "/api/modes/athome");
        assert_eq!(writes[0].2["type"], "AtHome");
        assert_eq!(writes[0].2["state"], "Active");
        // The rooms of the zones, not the rooms in no zone.
        let mut in_zones: Vec<i64> = fixture()
            .house
            .zones
            .iter()
            .flat_map(|z| z["rooms"].as_array().unwrap().iter())
            .map(|id| id.as_i64().unwrap())
            .collect();
        in_zones.sort_unstable();
        in_zones.dedup();
        assert!(!in_zones.contains(&BATH_A) && !in_zones.contains(&BATH_B));
        assert_eq!(writes[0].2["rooms"], json!(in_zones));

        world.say(&sys("home_now/set"), "ON");
        world
            .eventually("nothing to do", |w| w.log.count(&["so already"]) == 1)
            .await;
        assert_eq!(world.writes().len(), 1);

        // A mode cannot be changed while it is on: the client's refusal, the select snaps back.
        world.say(&room_topic(BATH_A, "regulation_mode/set"), "Schedule");
        world.say(&sys("living_zone_mode/set"), "Manual");
        world
            .eventually("both refused", |w| {
                w.log.count(&["home now"]) >= 2 && w.log.count(&["refused: "]) == 2
            })
            .await;
        let line = &world.log.lines(&["refused: "])[0];
        assert!(line.contains("end it first"), "{line}");
        world.quiet().await;
        assert_eq!(world.writes().len(), 1);
        assert_eq!(
            world
                .state(&room_topic(BATH_A, "regulation_mode"))
                .as_deref(),
            Some("Manual")
        );
        assert_eq!(
            world.state(&sys("living_zone_mode")).as_deref(),
            Some("Schedule")
        );

        world.say(&sys("home_now/set"), "OFF");
        world
            .eventually("home now off", |w| {
                w.state(&sys("home_now")).as_deref() == Some("OFF")
            })
            .await;
        assert_eq!(
            world.writes()[1],
            put(
                "/api/modes/athome",
                json!({"type": "AtHome", "state": "Inactive"})
            )
        );
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn the_numbers_of_a_room_and_the_vacation_temperature_write_what_they_say() {
    within(secs(120), async {
        let world = World::ready().await;
        let path = format!("/api/rooms/{ROOM}");
        let regulation = &room(ROOM)["regulation"];
        let at_home = number(&regulation["atHomeSetpoint"]) + 0.5;
        let away = number(&regulation["awaySetpoint"]) - 1.0;
        world.say(&room_topic(ROOM, "at_home/set"), &at_home.to_string());
        world
            .eventually("the at-home temperature", |w| {
                w.state(&room_topic(ROOM, "at_home")) == Some(temperature_text(at_home))
            })
            .await;
        assert_eq!(
            world.writes(),
            vec![patch(
                &path,
                json!({"id": ROOM, "regulation": {"atHomeSetpoint": at_home}})
            )]
        );
        world.say(&room_topic(ROOM, "away/set"), &away.to_string());
        world
            .eventually("the away temperature", |w| {
                w.state(&room_topic(ROOM, "away")) == Some(temperature_text(away))
            })
            .await;
        assert_eq!(
            world.writes()[1],
            patch(
                &path,
                json!({"id": ROOM, "regulation": {"awaySetpoint": away}})
            )
        );
        // The same again: nothing. Out of range or off the step: refused, nothing sent.
        world.say(&room_topic(ROOM, "away/set"), &away.to_string());
        world.say(&room_topic(ROOM, "at_home/set"), "50");
        world.say(&room_topic(ROOM, "at_home/set"), "21.3");
        world.say("danfoss/nowhere/at_home/set", "21");
        world
            .eventually("the lines", |w| {
                w.log.count(&["so already"]) == 1 && w.log.count(&["refused: "]) == 2
            })
            .await;
        world.quiet().await;
        assert_eq!(world.writes().len(), 2);
        assert_eq!(
            world.state(&room_topic(ROOM, "at_home")),
            Some(temperature_text(at_home))
        );

        let vacation =
            number(&fixture().house.temperature_settings["vacationTemperature"]["setpoint"]) + 0.5;
        world.say(&sys("vacation_temperature/set"), &vacation.to_string());
        world
            .eventually("the vacation temperature", |w| {
                w.state(&sys("vacation_temperature")) == Some(temperature_text(vacation))
            })
            .await;
        assert_eq!(
            world.writes()[2],
            patch(
                "/api/settings/temperature",
                json!({"vacationTemperature": {"setpoint": vacation}})
            )
        );
        // A room outside the zone: its mode (to Schedule), and the zone's.
        world.say(&room_topic(BATH_A, "regulation_mode/set"), "Schedule");
        world
            .eventually("the room's mode", |w| {
                w.state(&room_topic(BATH_A, "regulation_mode")).as_deref() == Some("Schedule")
            })
            .await;
        assert_eq!(
            world.writes()[3],
            patch(
                &format!("/api/rooms/{BATH_A}"),
                json!({"id": BATH_A, "regulation": {"type": "Schedule"}})
            )
        );
        world.say(&sys("living_zone_mode/set"), "Manual");
        world
            .eventually("the zone's mode", |w| {
                w.state(&sys("living_zone_mode")).as_deref() == Some("Manual")
            })
            .await;
        assert_eq!(
            world.writes()[4],
            patch(
                "/api/zones/living",
                json!({"name": "Living", "regulationType": "Manual"})
            )
        );
        world.shut_down().await;
    })
    .await;
}

/// The ids of the alarms that are not read in the fixture.
fn unread_alarms() -> Vec<i64> {
    fixture()
        .house
        .alarms
        .iter()
        .filter(|a| a["isRead"] == false)
        .map(|a| a["id"].as_i64().unwrap())
        .collect()
}

#[tokio::test]
async fn the_button_marks_each_unread_alarm_read_one_request_at_a_time() {
    within(secs(120), async {
        let world = World::ready().await;
        let unread = unread_alarms();
        assert!(unread.len() >= 2, "{unread:?}");
        world.say(&sys("mark_alarms_read/set"), "PRESS");
        world.after_writes(unread.len()).await;
        world.quiet().await;
        assert_eq!(
            world.writes(),
            unread
                .iter()
                .map(|id| patch(
                    &format!("/api/alarms/{id}"),
                    json!({"isRead": true, "id": id})
                ))
                .collect::<Vec<_>>()
        );
        assert_eq!(world.log.count(&["Home Assistant asks"]), 1);
        // Nothing unread now.
        world.say(&sys("mark_alarms_read/set"), "PRESS");
        world
            .eventually("nothing to do", |w| w.log.count(&["so already"]) == 1)
            .await;
        assert_eq!(world.writes().len(), unread.len());
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn the_handle_goes_through_the_same_path_and_answers_what_came_of_it() {
    within(secs(120), async {
        let world = World::ready().await;
        let handle = world.bridge.heating();
        assert_eq!(handle.room_id(&name_of(BATH_A)), Some(BATH_A));
        assert_eq!(
            handle.room_id(&name_of(BATH_A).to_lowercase()),
            Some(BATH_A)
        );
        assert_eq!(handle.room_id(&slug_of(BATH_A)), Some(BATH_A));
        assert_eq!(handle.room_id("nowhere"), None);
        assert_eq!(handle.ventilation_boost(true).await, Ok(Done::TookEffect));
        assert_eq!(handle.ventilation_boost(true).await, Ok(Done::AlreadySo));
        assert_eq!(handle.ventilation_boost(false).await, Ok(Done::TookEffect));
        assert_eq!(handle.resume().await, Ok(Done::AlreadySo));
        let end = real_now() + secs(3 * 3600 + 7);
        assert_eq!(handle.pause_until(end).await, Ok(Done::TookEffect));
        assert_eq!(
            world.writes().last().unwrap(),
            &put(
                "/api/modes/pause",
                json!({"type": "Pause", "state": "Active",
                    "endTime": controller_text(unix_now() + 3 * 3600 + 7)})
            )
        );
        // The switch in Home Assistant follows what the handle did.
        world
            .eventually("the switch follows", |w| {
                w.state(&sys("pause_heating")).as_deref() == Some("ON")
            })
            .await;
        // A pause and a boost cannot run together: the client's refusal, in plain words.
        let refused = handle.ventilation_boost(true).await;
        assert!(
            matches!(&refused, Err(Failed::Refused(why)) if why.contains("Pause")),
            "{refused:?}"
        );
        assert_eq!(handle.resume().await, Ok(Done::TookEffect));
        assert_eq!(handle.home_now(true).await, Ok(Done::TookEffect));
        assert_eq!(handle.home_now(false).await, Ok(Done::TookEffect));
        let at_home = number(&room(ROOM)["regulation"]["atHomeSetpoint"]) + 0.5;
        assert_eq!(
            handle.set_room_plan(ROOM, Some(at_home), None).await,
            Ok(Done::TookEffect)
        );
        assert_eq!(
            handle.set_room_plan(ROOM, Some(at_home), None).await,
            Ok(Done::AlreadySo)
        );
        assert_eq!(
            handle.set_room_mode(BATH_A, RegulationType::Schedule).await,
            Ok(Done::TookEffect)
        );
        // The zone's mode is the living zone's.
        assert_eq!(
            handle.set_zone_mode(RegulationType::Manual).await,
            Ok(Done::TookEffect)
        );
        assert_eq!(
            world.writes().last().unwrap(),
            &patch(
                "/api/zones/living",
                json!({"name": "Living", "regulationType": "Manual"})
            )
        );
        assert_eq!(
            handle.set_zone_mode(RegulationType::Schedule).await,
            Ok(Done::TookEffect)
        );
        assert_eq!(handle.vacation_now().await, Ok(Done::TookEffect));
        assert_eq!(handle.vacation_now().await, Ok(Done::AlreadySo));
        assert_eq!(handle.cancel_vacation().await, Ok(Done::TookEffect));
        let start = real_now() + secs(600);
        assert_eq!(
            handle.plan_vacation(start, start + secs(86_400)).await,
            Ok(Done::TookEffect)
        );
        assert_eq!(handle.cancel_vacation().await, Ok(Done::TookEffect));
        assert_eq!(handle.mark_alarms_read().await, Ok(Done::TookEffect));
        // A target of a room (the climate entity's rule, 30 s per room, does not delay the first).
        let target = number(&room(ROOM)["setpoint"]["temperature"]) - 0.5;
        assert_eq!(
            handle.set_room_target(ROOM, target).await,
            Ok(Done::TookEffect)
        );
        assert_eq!(
            world.writes().last().unwrap(),
            &patch(
                &format!("/api/rooms/{ROOM}"),
                json!({"id": ROOM, "setpoint": {"temperature": target}})
            )
        );
        // A refusal by the bridge's own rules, and one by the client's.
        assert!(matches!(
            handle.set_room_target(BATH_A, 99.0).await,
            Err(Failed::Refused(_))
        ));
        assert!(matches!(
            handle.set_room_target(77, 20.0).await,
            Err(Failed::Refused(_))
        ));
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn the_pause_temperature_is_not_written_from_anywhere() {
    within(secs(120), async {
        let world = World::ready().await;
        let (reply, answer) = tokio::sync::oneshot::channel();
        world.bridge.submit(
            "a test",
            Wanted::Write(Write::PauseTemperature { celsius: 9.0 }),
            Some(reply),
        );
        let outcome = answer.await.unwrap();
        assert!(
            matches!(&outcome, Err(Failed::Refused(why)) if why.contains("pause temperature")),
            "{outcome:?}"
        );
        assert!(world.writes().is_empty());
        world.shut_down().await;
    })
    .await;
}

/// A vacation temperature that the controller does not have: half a degree above the fixture's.
fn other_vacation_temperature() -> String {
    (number(&fixture().house.temperature_settings["vacationTemperature"]["setpoint"]) + 0.5)
        .to_string()
}

fn gapped(seconds: u64) -> Opts {
    Opts {
        control: ControlTiming {
            gap: secs(seconds),
            deadline: secs(30),
            reads_max_age: secs(10),
        },
        ..Opts::default()
    }
}

#[tokio::test]
async fn a_command_delivered_twice_is_sent_once() {
    within(secs(120), async {
        let world = World::ready().await;
        world.say(&sys("pause_heating/set"), "ON");
        world.say(&sys("pause_heating/set"), "ON");
        world.after_writes(1).await;
        world.quiet().await;
        assert_eq!(world.writes().len(), 1);
        // The second one is the same request for the same control (it replaced the waiting one,
        // or found the pause running): never a second pause.
        assert_eq!(world.log.count(&["Home Assistant asks"]), 2);
        assert_eq!(world.writes()[0].1, "/api/modes/pause");
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_tap_on_and_off_within_seconds_sends_neither_when_the_on_never_went_out() {
    within(secs(120), async {
        let world = World::with(gapped(3)).await;
        world.settled().await;
        // Something else goes first, so the pause waits its turn.
        world.say(
            &sys("vacation_temperature/set"),
            &other_vacation_temperature(),
        );
        world.after_writes(1).await;
        world.say(&sys("pause_heating/set"), "ON");
        world.say(&sys("pause_heating/set"), "OFF");
        world.quiet().await;
        tokio::time::sleep(secs(4)).await;
        // The "on" was replaced before it was sent; the "off" finds nothing to end.
        assert_eq!(world.writes().len(), 1, "{:?}", world.writes());
        assert_eq!(world.log.count(&["replaced by a later request"]), 1);
        assert_eq!(world.log.count(&["so already"]), 1);
        assert_eq!(world.state(&sys("pause_heating")).as_deref(), Some("OFF"));
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn the_length_that_counts_is_the_one_at_the_tap_not_at_the_send() {
    within(secs(120), async {
        let world = World::with(gapped(3)).await;
        world.settled().await;
        world.say(
            &sys("vacation_temperature/set"),
            &other_vacation_temperature(),
        );
        world.after_writes(1).await;
        world.say(&sys("pause_heating/set"), "ON");
        world.say(&sys("pause_length/set"), "9");
        world.after_writes(2).await;
        let end = unix_now() + 2 * 3600;
        assert_eq!(world.writes()[1].2["endTime"], json!(controller_text(end)));
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_reconnect_to_the_broker_with_a_command_waiting_sends_it_once_and_replays_nothing() {
    within(secs(120), async {
        let world = World::with(gapped(3)).await;
        world.settled().await;
        world.say(&sys("ventilation_boost/set"), "ON");
        world.after_writes(1).await;
        // Waits for the gap; meanwhile the connection to the broker drops, twice.
        world.say(
            &sys("vacation_temperature/set"),
            &other_vacation_temperature(),
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        world.broker.drop_connection();
        world.after_writes(2).await;
        world.broker.drop_connection();
        world.quiet().await;
        tokio::time::sleep(secs(5)).await;
        assert_eq!(world.writes().len(), 2, "{:?}", world.writes());
        assert_eq!(world.log.count(&["Home Assistant asks"]), 2);
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn the_lengths_retained_at_the_broker_survive_a_restart() {
    within(secs(120), async {
        let world = World::ready().await;
        world.say(&sys("pause_length/set"), "5");
        world.say(&sys("vacation_length/set"), "12");
        world
            .eventually("both shown", |w| {
                w.state(&sys("pause_length")).as_deref() == Some("5")
                    && w.state(&sys("vacation_length")).as_deref() == Some("12")
            })
            .await;
        let broker = world.broker.clone();
        world.shut_down().await;
        let world = World::with(Opts {
            broker: Some(broker),
            ..Opts::default()
        })
        .await;
        world.settled().await;
        world.quiet().await;
        assert_eq!(world.state(&sys("pause_length")).as_deref(), Some("5"));
        assert_eq!(world.state(&sys("vacation_length")).as_deref(), Some("12"));
        // And the next pause has that length.
        world.say(&sys("pause_heating/set"), "ON");
        world.after_writes(1).await;
        assert_eq!(
            world.writes()[0].2["endTime"],
            json!(controller_text(unix_now() + 5 * 3600))
        );
        world.shut_down().await;
    })
    .await;
}

/// A second zone, `Upstairs`, with no rooms and the living zone's schedule.
fn with_a_second_zone(grid: &FakeGrid) {
    grid.update_house(|house| {
        let mut zone = house.zones[0].clone();
        zone["name"] = json!("Upstairs");
        zone["rooms"] = json!([]);
        house.zones.push(zone);
    });
}

#[tokio::test]
async fn a_command_for_a_zone_other_than_the_living_zone_is_refused_and_nothing_is_sent() {
    within(secs(120), async {
        let world = World::with(Opts {
            grid: with_a_second_zone,
            ..Opts::default()
        })
        .await;
        world.settled().await;
        world
            .eventually("the second zone's select", |w| {
                w.state(&sys("upstairs_zone_mode")).as_deref() == Some("Schedule")
            })
            .await;
        assert_eq!(
            world.config("select", "upstairs_zone_mode")["name"],
            "Upstairs zone mode"
        );
        let words = "The controller takes changes for the living zone only, not for the zone \
                     Upstairs";
        world.say(&sys("upstairs_zone_mode/set"), "Manual");
        let attributes = world.last_command_is("refused").await;
        assert_eq!(
            attributes["command"],
            "set the upstairs zone's mode to Manual"
        );
        assert_eq!(attributes["detail"], words);
        world.say(&sys("upstairs_zone_monday/set"), "6-8");
        world
            .eventually("the schedule is refused", |w| {
                w.last_command().1.is_some_and(|a| {
                    a["command"]
                        .as_str()
                        .is_some_and(|c| c.starts_with("set the upstairs zone's Monday"))
                        && a["detail"] == words
                })
            })
            .await;
        world.quiet().await;
        assert!(world.writes().is_empty(), "{:?}", world.writes());
        assert_eq!(
            world.state(&sys("upstairs_zone_mode")).as_deref(),
            Some("Schedule")
        );
        world.shut_down().await;
    })
    .await;
}

// ---- The sensors "Last command" and "Last read" ----

const LAST_COMMAND: &str = "danfoss/_system/last_command";
const LAST_COMMAND_ATTRIBUTES: &str = "danfoss/_system/last_command_attributes";
const LAST_READ: &str = "danfoss/_system/last_read";

impl World {
    /// The state and the attributes of "Last command".
    fn last_command(&self) -> (Option<String>, Option<Value>) {
        (
            self.state(LAST_COMMAND),
            self.broker.retained_json(LAST_COMMAND_ATTRIBUTES),
        )
    }

    async fn last_command_is(&self, state: &str) -> Value {
        self.eventually(&format!("Last command is `{state}`"), |w| {
            w.state(LAST_COMMAND).as_deref() == Some(state)
        })
        .await;
        self.broker
            .retained_json(LAST_COMMAND_ATTRIBUTES)
            .expect("its attributes")
    }
}

/// `at` is a UTC time of now, to the second.
fn assert_at_is_now(attributes: &Value) {
    let at = attributes["at"].as_str().unwrap();
    assert!(at.ends_with('Z'), "{at}");
    let then = Timestamp::parse(at).unwrap().unix_seconds();
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    assert!((now - 60..=now + 1).contains(&then), "{at}");
}

#[tokio::test]
async fn last_command_and_last_read_are_declared_as_read_only_sensors_of_the_device() {
    within(secs(120), async {
        let world = World::ready().await;
        let device = json!({"identifiers": ["danfoss_link_controller"], "name": "Danfoss Link",
            "manufacturer": "Danfoss", "model": "Danfoss Link CC"});
        // The bridge's status only: not a topic that goes offline with the controller.
        let availability = json!([{"topic": "danfoss/bridge/status"}]);
        assert_eq!(
            world.config("sensor", "last_command"),
            json!({
                "name": "Last command",
                "unique_id": "danfoss_link_last_command",
                "device": device,
                "availability": availability,
                "availability_mode": "all",
                "state_topic": LAST_COMMAND,
                "json_attributes_topic": LAST_COMMAND_ATTRIBUTES,
            })
        );
        assert_eq!(
            world.config("sensor", "last_read"),
            json!({
                "name": "Last read",
                "unique_id": "danfoss_link_last_read",
                "device": device,
                "availability": availability,
                "availability_mode": "all",
                "state_topic": LAST_READ,
                "device_class": "timestamp",
            })
        );
        // Nothing has been asked yet.
        assert_eq!(
            world.last_command(),
            (
                Some("none".to_owned()),
                Some(json!({"command": "", "detail": "", "at": ""}))
            )
        );
        world
            .eventually("a read", |w| w.state(LAST_READ).is_some())
            .await;
        let read = world.state(LAST_READ).unwrap();
        assert!(read.ends_with('Z') && read.starts_with("20"), "{read}");
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_stale_failure_that_the_broker_kept_is_none_after_a_restart() {
    within(secs(120), async {
        let world = World::with(Opts {
            before: |broker| {
                broker.publish(
                    Publish::text(LAST_COMMAND, "refused")
                        .qos(QoS::AtLeastOnce)
                        .retain(true),
                );
                broker.publish(
                    Publish::text(
                        LAST_COMMAND_ATTRIBUTES,
                        r#"{"command":"old","detail":"old","at":"2020-01-01T00:00:00Z"}"#,
                    )
                    .qos(QoS::AtLeastOnce)
                    .retain(true),
                );
            },
            ..Opts::default()
        })
        .await;
        let attributes = world.last_command_is("none").await;
        assert_eq!(attributes, json!({"command": "", "detail": "", "at": ""}));
        world.shut_down().await;
    })
    .await;
}

const BOOST_WORDS: &str = "start the ventilation unit's boost (the controller gives it two hours; no room's heating \
     changes)";

#[tokio::test]
async fn a_switch_that_took_effect_is_done_and_a_program_asking_does_not_count() {
    within(secs(120), async {
        let world = World::ready().await;
        world.say(&sys("ventilation_boost/set"), "ON");
        let attributes = world.last_command_is("done").await;
        assert_eq!(attributes["command"], BOOST_WORDS);
        assert_eq!(attributes["detail"], "");
        assert_at_is_now(&attributes);
        // On again: the controller is so already, which is done as well.
        world.say(&sys("ventilation_boost/set"), "ON");
        world
            .eventually("said", |w| w.log.count(&["so already"]) == 1)
            .await;
        assert_eq!(world.last_command_is("done").await["detail"], "");
        // A program asks through the handle: that is not a command from Home Assistant.
        let before = world.last_command();
        assert!(
            world
                .bridge
                .heating()
                .ventilation_boost(false)
                .await
                .is_ok()
        );
        world
            .eventually("the boost is off", |w| {
                w.state(&sys("ventilation_boost")).as_deref() == Some("OFF")
            })
            .await;
        assert_eq!(world.last_command(), before);
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn pausing_during_the_boost_is_refused_in_words_a_person_can_act_on() {
    within(secs(120), async {
        let world = World::ready().await;
        world.say(&sys("ventilation_boost/set"), "ON");
        world.last_command_is("done").await;
        world.say(&sys("pause_heating/set"), "ON");
        let attributes = world.last_command_is("refused").await;
        assert_eq!(attributes["command"], "pause the heating for 2 hours");
        assert_eq!(
            attributes["detail"],
            "The ventilation boost is running. Turn it off first, then try again."
        );
        assert_at_is_now(&attributes);
        // The log keeps the client's own words.
        assert_eq!(
            world
                .log
                .count(&["the reference ends it with a request of its own"]),
            1
        );
        // And once the boost is off the same tap works and the sensor is done again.
        world.say(&sys("ventilation_boost/set"), "OFF");
        world
            .eventually("the boost off", |w| {
                w.state(&sys("ventilation_boost")).as_deref() == Some("OFF")
            })
            .await;
        world.say(&sys("pause_heating/set"), "ON");
        world
            .eventually("done again", |w| {
                w.last_command().1.is_some_and(|a| {
                    a["command"] == "pause the heating for 2 hours" && a["detail"] == ""
                })
            })
            .await;
        assert_eq!(world.last_command().0.as_deref(), Some("done"));
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_controller_that_says_no_is_refused_with_what_it_said() {
    within(secs(120), async {
        let world = World::ready().await;
        world.grid.set(|s| s.reject_next_writes = 1);
        world.say(&sys("ventilation_boost/set"), "ON");
        let attributes = world.last_command_is("refused").await;
        assert_eq!(attributes["command"], BOOST_WORDS);
        let detail = attributes["detail"].as_str().unwrap();
        assert!(detail.starts_with("The controller said no: "), "{detail}");
        assert!(detail.len() > "The controller said no: ".len(), "{detail}");
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_controller_that_cannot_be_reached_is_not_sent_and_the_sensors_stay_available() {
    within(secs(120), async {
        let world = World::with(Opts {
            control: ControlTiming {
                gap: Duration::from_millis(200),
                deadline: secs(2),
                reads_max_age: secs(60),
            },
            ..Opts::default()
        })
        .await;
        world.settled().await;
        world
            .eventually("a read", |w| w.state(LAST_READ).is_some())
            .await;
        world.down.store(true, Ordering::SeqCst);
        world.say(&sys("pause_heating/set"), "ON");
        let attributes = world.last_command_is("not sent").await;
        assert_eq!(attributes["command"], "pause the heating for 2 hours");
        assert_eq!(
            "The controller cannot be reached, so the command was not sent. Try again when it \
                 answers (see Last read).",
            attributes["detail"],
            "{attributes}"
        );
        assert_at_is_now(&attributes);
        // Readable: the topic the sensors are available by says online.
        assert_eq!(world.state(STATUS).as_deref(), Some("online"));
        world.down.store(false, Ordering::SeqCst);
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_write_that_is_ignored_or_loses_its_answer_is_not_confirmed() {
    within(secs(120), async {
        let world = World::ready().await;
        world.grid.set(|s| s.ignore_next_writes = 1);
        world.say(&sys("ventilation_boost/set"), "ON");
        let attributes = world.last_command_is("not confirmed").await;
        assert_eq!(
            attributes["detail"],
            "The controller accepted the command but still does not show it. It can take a \
             minute: check the state before trying again."
        );
        // The connection is cut after the request was handed over: it is read back and never sent
        // again; the controller did not apply it.
        world.cut_next_write.store(true, Ordering::SeqCst);
        world.say(&sys("vacation/set"), "ON");
        world
            .eventually("the unknown outcome", |w| {
                w.last_command().1.is_some_and(|a| {
                    a["command"]
                        .as_str()
                        .is_some_and(|c| c.contains("vacation"))
                })
            })
            .await;
        let attributes = world.last_command_is("not confirmed").await;
        assert_eq!(
            attributes["detail"],
            "The command was sent but the controller's answer did not come back, so it may or \
             may not have happened. It is not sent again: check the state before trying again."
        );
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_thermostat_target_lands_in_last_command_too() {
    within(secs(120), async {
        let world = World::ready().await;
        let lower = |id: i64| number(&room(id)["setpoint"]["temperature"]) - 1.0;
        let (low, high) = (
            number(&room(ROOM)["minSetpoint"]),
            number(&room(ROOM)["maxSetpoint"]),
        );
        // Not understood or out of range: refused at once, nothing written.
        world.say(&room_topic(ROOM, "set"), "50");
        let attributes = world.last_command_is("refused").await;
        assert_eq!(
            attributes["command"],
            json!(format!("set {} to 50", name_of(ROOM)))
        );
        assert_eq!(
            attributes["detail"],
            json!(format!(
                "50 is outside the range of the room, {low} to {high}"
            ))
        );
        assert!(world.writes().is_empty());
        // A target that is written and that the next read shows.
        world.say(&room_topic(ROOM, "set"), &lower(ROOM).to_string());
        let attributes = world.last_command_is("done").await;
        assert_eq!(
            attributes["command"],
            json!(format!("set {} to {} C", name_of(ROOM), lower(ROOM)))
        );
        assert_eq!(attributes["detail"], "");
        assert_eq!(world.writes().len(), 1);
        // One that the controller accepts and never shows.
        world.grid.set(|s| s.ignore_next_writes = 1);
        world.say(&room_topic(1, "set"), &lower(1).to_string());
        let attributes = world.last_command_is("not confirmed").await;
        assert_eq!(
            attributes["command"],
            json!(format!("set {} to {} C", name_of(1), lower(1)))
        );
        // A target the controller rejects.
        world.grid.set(|s| s.reject_next_writes = 1);
        world.say(&room_topic(9, "set"), &lower(9).to_string());
        let attributes = world.last_command_is("refused").await;
        assert_eq!(
            attributes["command"],
            json!(format!("set {} to {} C", name_of(9), lower(9)))
        );
        assert!(
            attributes["detail"]
                .as_str()
                .unwrap()
                .starts_with("The controller said no: ")
        );
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_number_that_is_not_understood_is_refused_and_a_length_that_is_kept_is_done() {
    within(secs(120), async {
        let world = World::ready().await;
        world.say(&sys("pause_length/set"), "abc");
        let attributes = world.last_command_is("refused").await;
        assert_eq!(attributes["command"], "set the length of a pause to abc");
        assert_eq!(attributes["detail"], "`abc` is not a number");
        world.say(&sys("pause_length/set"), "3");
        let attributes = world.last_command_is("done").await;
        assert_eq!(
            attributes["command"],
            "set the length of a pause to 3 hours"
        );
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn last_read_moves_with_the_polls_and_stops_while_the_controller_is_down() {
    within(secs(120), async {
        let world = World::ready().await;
        world
            .eventually("two different reads", |w| {
                let mut seen: Vec<Vec<u8>> = w
                    .broker
                    .published()
                    .into_iter()
                    .filter(|m| m.topic == LAST_READ)
                    .map(|m| m.payload)
                    .collect();
                seen.dedup();
                seen.len() >= 2
            })
            .await;
        world.down.store(true, Ordering::SeqCst);
        // Let a poll in flight end, then take the time.
        tokio::time::sleep(Duration::from_millis(1000)).await;
        let frozen = world.state(LAST_READ).unwrap();
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(world.state(LAST_READ).as_deref(), Some(frozen.as_str()));
        // Still available: the bridge's status is online.
        assert_eq!(world.state(STATUS).as_deref(), Some("online"));
        // And it moves again when the controller is back.
        world.down.store(false, Ordering::SeqCst);
        world
            .eventually("a new read", |w| {
                w.state(LAST_READ).as_deref() != Some(frozen.as_str())
            })
            .await;
        world.shut_down().await;
    })
    .await;
}
