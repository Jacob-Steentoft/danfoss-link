//! The bridge with its MQTT side, against a fake MQTT broker and, for most tests, a scripted
//! controller on the paused clock. The tests in `grid` use the stand-in relay and controller of
//! `danfoss-link` (`FakeGrid`) on 127.0.0.1, in real time, to prove the real client's wiring.

use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crabode_mqtt::testing::FakeBroker;
use crabode_mqtt::{Publish, QoS};
use danfoss_link::Room;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::Level;
use tracing_subscriber::fmt::MakeWriter;

use super::app::{self, RunError};
use super::bridge::{Bridge, Config, Source, Timing};
use super::cli::RunSettings;
use super::ids::Naming;
use super::*;

pub(crate) const DAY: Duration = Duration::from_secs(24 * 3600);

pub(crate) fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

/// Runs `body`, which must end within `limit` of the (paused) clock.
pub(crate) async fn within<T>(limit: Duration, body: impl Future<Output = T>) -> T {
    tokio::time::timeout(limit, body)
        .await
        .expect("the test did not end in time")
}

/// The topic of the bridge status with the default prefix.
pub(crate) const STATUS: &str = "danfoss/bridge/status";
/// The topic of the owner mark with the default prefix.
pub(crate) const OWNER: &str = "danfoss/bridge/owner";
/// The topic of the heartbeat with the default prefix.
pub(crate) const HEARTBEAT: &str = "danfoss/bridge/heartbeat";

/// An entity's config as Home Assistant reads it out of its device's retained config: the
/// component with the device's `device` mapping and without `platform`. Panics when two devices
/// have it.
pub(crate) fn discovered(broker: &FakeBroker, component: &str, object_id: &str) -> Option<Value> {
    let mut found = broker.all_retained().into_iter().filter_map(|message| {
        message.topic.strip_prefix("homeassistant/device/")?;
        let device: Value = serde_json::from_slice(&message.payload).ok()?;
        let mut config = device["components"].get(object_id)?.clone();
        if config["platform"] != component {
            return None;
        }
        let map = config.as_object_mut()?;
        map.remove("platform");
        map.insert("device".into(), device["device"].clone());
        Some(config)
    });
    let config = found.next();
    assert!(found.next().is_none(), "{object_id} is on two devices");
    config
}

/// Every component of every retained device config: the device's object id, the component's
/// object id and its config as [`discovered`] gives it, with `platform`.
pub(crate) fn all_discovered(broker: &FakeBroker) -> Vec<(String, String, Value)> {
    let mut all = Vec::new();
    for message in broker.all_retained() {
        let Some(rest) = message.topic.strip_prefix("homeassistant/device/") else {
            continue;
        };
        let device_id = rest.trim_end_matches("/config").to_owned();
        let device: Value = serde_json::from_slice(&message.payload).unwrap();
        for (id, component) in device["components"].as_object().unwrap() {
            let mut config = component.clone();
            config["device"] = device["device"].clone();
            all.push((device_id.clone(), id.clone(), config));
        }
    }
    all
}

/// The object ids of the components of a device's retained config.
pub(crate) fn components(broker: &FakeBroker, device: &str) -> Vec<String> {
    broker
        .retained_json(&format!("homeassistant/device/{device}/config"))
        .and_then(|config| Some(config["components"].as_object()?.keys().cloned().collect()))
        .unwrap_or_default()
}

/// What is retained on a topic, as text.
pub(crate) fn retained_text(broker: &FakeBroker, topic: &str) -> Option<String> {
    broker
        .retained(topic)
        .map(|m| String::from_utf8_lossy(&m.payload).into_owned())
}

// ---- The log ----

#[derive(Clone, Default)]
pub(crate) struct Log(Arc<Mutex<Vec<u8>>>);

impl io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Log {
    type Writer = Log;
    fn make_writer(&self) -> Log {
        self.clone()
    }
}

impl Log {
    /// The lines of the log that contain every one of `words`.
    pub(crate) fn lines(&self, words: &[&str]) -> Vec<String> {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .lines()
            .filter(|line| words.iter().all(|word| line.contains(word)))
            .map(str::to_owned)
            .collect()
    }

    pub(crate) fn count(&self, words: &[&str]) -> usize {
        self.lines(words).len()
    }

    /// How many lines at exactly `level` contain every one of `words` (`[""]` for any line).
    pub(crate) fn count_at(&self, level: Level, words: &[&str]) -> usize {
        self.lines(words)
            .iter()
            .filter(|line| line.trim_start().starts_with(level.as_str()))
            .count()
    }
}

/// Captures the log of this thread (the tests' runtime runs every task on it).
pub(crate) fn capture() -> (Log, tracing::subscriber::DefaultGuard) {
    let log = Log::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(log.clone())
        .with_ansi(false)
        .without_time()
        .with_max_level(tracing::Level::INFO)
        .finish();
    (log, tracing::subscriber::set_default(subscriber))
}

// ---- A scripted controller ----

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Fail {
    Peer,
    Timeout,
    Wrong,
    /// The relay cannot be reached.
    Relay,
    /// A bug in the source: it panics.
    Panic,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum WriteResult {
    Ok,
    Unknown,
    Failed,
}

#[derive(Default)]
pub(crate) struct ScriptState {
    pub(crate) rooms: Vec<Value>,
    pub(crate) failing: Option<Fail>,
    pub(crate) reads: Vec<Instant>,
    pub(crate) writes: Vec<(i64, f64)>,
    pub(crate) write_results: VecDeque<WriteResult>,
    pub(crate) reopens: u32,
    /// Times of every call of the source, reads and writes.
    pub(crate) calls: Vec<Instant>,
    /// How long a read takes (the slow answer of a controller).
    pub(crate) delay: Duration,
    pub(crate) active: u32,
    pub(crate) max_active: u32,
    pub(crate) closes: u32,
}

#[derive(Clone, Default)]
pub(crate) struct Script(Arc<Mutex<ScriptState>>);

impl Script {
    pub(crate) fn with<T>(&self, change: impl FnOnce(&mut ScriptState) -> T) -> T {
        change(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub(crate) fn reads(&self) -> usize {
        self.with(|s| s.reads.len())
    }

    /// When the source was called (reads and writes).
    pub(crate) fn calls(&self) -> Vec<Instant> {
        self.with(|s| s.calls.clone())
    }

    pub(crate) fn writes(&self) -> Vec<(i64, f64)> {
        self.with(|s| s.writes.clone())
    }

    pub(crate) fn room(&self, id: i64, change: impl FnOnce(&mut Value)) {
        self.with(|s| {
            let room = s.rooms.iter_mut().find(|r| r["id"] == id).expect("a room");
            change(room);
        });
    }

    pub(crate) fn set_ambient(&self, id: i64, celsius: f64) {
        self.room(id, |r| r["ambientTemperature"] = json!(celsius));
    }

    pub(crate) fn fail(&self, fail: Option<Fail>) {
        self.with(|s| s.failing = fail);
    }
}

pub(crate) struct Scripted(pub(crate) Script);

impl Source for Scripted {
    fn rooms(&mut self) -> bridge::BoxFuture<'_, Result<Vec<Room>, danfoss_link::Error>> {
        Box::pin(async move {
            let delay = self.0.with(|s| {
                s.reads.push(Instant::now());
                s.calls.push(Instant::now());
                s.active += 1;
                s.max_active = s.max_active.max(s.active);
                s.delay
            });
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            self.0.with(|s| {
                s.active -= 1;
                match s.failing {
                    Some(Fail::Peer) => {
                        Err(danfoss_link::Error::PeerNotAvailable("scripted".into()))
                    }
                    Some(Fail::Timeout) => Err(danfoss_link::Error::Timeout("scripted")),
                    Some(Fail::Wrong) => {
                        Err(danfoss_link::Error::WrongController("scripted".into()))
                    }
                    Some(Fail::Relay) => {
                        Err(danfoss_link::Error::RelayUnreachable("scripted".into()))
                    }
                    Some(Fail::Panic) => panic!("a bug in the source (scripted)"),
                    None => Ok(s
                        .rooms
                        .iter()
                        .map(|r| serde_json::from_value::<Room>(r.clone()).expect("a room"))
                        .collect()),
                }
            })
        })
    }

    fn set_setpoint(
        &mut self,
        room_id: i64,
        celsius: f64,
    ) -> bridge::BoxFuture<'_, Result<(), danfoss_link::Error>> {
        Box::pin(async move {
            self.0.with(|s| {
                s.calls.push(Instant::now());
                // A controller that cannot be reached cannot be written to either.
                match s.failing {
                    Some(Fail::Peer) => {
                        return Err(danfoss_link::Error::PeerNotAvailable("scripted".into()));
                    }
                    Some(Fail::Timeout) => return Err(danfoss_link::Error::Timeout("scripted")),
                    Some(Fail::Relay) => {
                        return Err(danfoss_link::Error::RelayUnreachable("scripted".into()));
                    }
                    _ => {}
                }
                s.writes.push((room_id, celsius));
                let result = s.write_results.pop_front().unwrap_or(WriteResult::Ok);
                if matches!(result, WriteResult::Ok | WriteResult::Unknown) {
                    let room = s.rooms.iter_mut().find(|r| r["id"] == room_id).unwrap();
                    room["setpoint"]["temperature"] = json!(celsius);
                }
                match result {
                    WriteResult::Ok => Ok(()),
                    WriteResult::Unknown => {
                        Err(danfoss_link::Error::OutcomeUnknown("scripted".into()))
                    }
                    WriteResult::Failed => Err(danfoss_link::Error::Request {
                        method: "PATCH".into(),
                        uri: "/api/rooms/0".into(),
                        status: 500,
                        content: None,
                    }),
                }
            })
        })
    }

    fn reopen(&mut self) -> bridge::BoxFuture<'_, ()> {
        Box::pin(async move { self.0.with(|s| s.reopens += 1) })
    }

    fn close(&mut self) -> bridge::BoxFuture<'_, ()> {
        Box::pin(async move { self.0.with(|s| s.closes += 1) })
    }
}

pub(crate) fn room_json(
    id: i64,
    name: &str,
    ambient: Option<f64>,
    setpoint: f64,
    min: f64,
    max: f64,
) -> Value {
    json!({
        "id": id, "name": name, "ambientTemperature": ambient,
        "setpoint": {"temperature": setpoint, "type": "Adjustable"},
        "regulation": {"type": "Schedule"},
        "minSetpoint": min, "maxSetpoint": max,
        "regulationState": "Idle", "state": "Normal",
    })
}

/// Living room (0) and Kitchen (1), as the controller lists them.
pub(crate) fn two_rooms() -> Vec<Value> {
    vec![
        room_json(0, "Living room", Some(20.6), 21.0, 5.0, 28.0),
        room_json(1, "Kitchen", Some(22.0), 22.0, 5.0, 35.0),
    ]
}

/// The settings of `run` for a test: the defaults, the broker is the fake.
pub(crate) fn test_settings(read_only: bool, poll: Duration) -> RunSettings {
    RunSettings {
        broker: "fake".to_owned(),
        user: None,
        password: None,
        client_id: "danfoss-link-bridge".to_owned(),
        credentials: PathBuf::new(),
        relay: None,
        poll,
        read_only,
        naming: Naming::default(),
        discovery_prefix: "homeassistant".to_owned(),
    }
}

// ---- The program ----

/// The MQTT side running next to a bridge, until stopped.
pub(crate) struct Serving {
    stop: Option<oneshot::Sender<()>>,
    run: Option<JoinHandle<Result<(), RunError>>>,
}

impl Serving {
    /// Starts [`app::serve`] for `bridge` on `broker`.
    pub(crate) fn start(bridge: &Bridge, settings: RunSettings, broker: &FakeBroker) -> Self {
        let (stop, stopped) = oneshot::channel::<()>();
        let bridge = bridge.clone();
        let connector = broker.connector();
        let run = tokio::spawn(async move {
            app::serve(&bridge, &settings, connector, async {
                let _ = stopped.await;
            })
            .await
        });
        Self {
            stop: Some(stop),
            run: Some(run),
        }
    }

    /// Stops it and waits for the end; `Err` is what the MQTT side ended with.
    pub(crate) async fn stop(mut self) -> Result<(), RunError> {
        drop(self.stop.take());
        self.run
            .take()
            .expect("running")
            .await
            .expect("the MQTT side did not panic")
    }

    /// Whether it has ended by itself.
    pub(crate) fn ended(&self) -> bool {
        self.run.as_ref().is_none_or(JoinHandle::is_finished)
    }
}

/// The bridge with a scripted controller and its MQTT side on a fake broker, on the paused
/// clock.
pub(crate) struct Rig {
    pub(crate) broker: FakeBroker,
    pub(crate) script: Script,
    pub(crate) bridge: Bridge,
    pub(crate) log: Log,
    serving: Option<Serving>,
    _guard: tracing::subscriber::DefaultGuard,
}

impl Rig {
    /// Living room and Kitchen; no random part in the waits, so that these tests are exact (the
    /// random part has its own test).
    pub(crate) async fn new(read_only: bool) -> Self {
        let timing = Timing {
            jitter: 0.0,
            ..Timing::new(secs(60))
        };
        Self::with_timing(read_only, timing).await
    }

    pub(crate) async fn with_timing(read_only: bool, timing: Timing) -> Self {
        let script = Script::default();
        script.with(|s| s.rooms = two_rooms());
        Self::launch(FakeBroker::new(), script, read_only, timing).await
    }

    /// Starts the bridge on a broker that the caller has made ready.
    pub(crate) async fn launch(
        broker: FakeBroker,
        script: Script,
        read_only: bool,
        timing: Timing,
    ) -> Self {
        let (log, guard) = capture();
        let poll = timing.poll;
        let bridge = Bridge::start(
            Box::new(Scripted(script.clone())),
            Config { read_only, timing },
        );
        let serving = Serving::start(&bridge, test_settings(read_only, poll), &broker);
        let rig = Self {
            broker,
            script,
            bridge,
            log,
            serving: Some(serving),
            _guard: guard,
        };
        rig.pass(secs(1)).await;
        rig
    }

    /// Lets `time` of the paused clock pass, with everything that wakes in it.
    pub(crate) async fn pass(&self, time: Duration) {
        tokio::time::sleep(time).await;
        self.broker.settle().await;
    }

    /// Stops the MQTT side and the bridge.
    pub(crate) async fn shut_down(mut self) {
        let serving = self.serving.take().expect("running");
        serving.stop().await.expect("a clean stop");
    }

    pub(crate) fn broker(&self) -> &FakeBroker {
        &self.broker
    }

    pub(crate) fn retained(&self, topic: &str) -> Option<String> {
        retained_text(&self.broker, topic)
    }

    /// Home Assistant sends a target to a room.
    pub(crate) async fn command(&self, slug: &str, payload: &str) {
        self.publish(&format!("danfoss/{slug}/set"), payload).await;
    }

    /// Somebody publishes (not retained), and a second passes.
    pub(crate) async fn publish(&self, topic: &str, payload: &str) {
        self.broker.publish(Publish::text(topic, payload));
        self.pass(secs(1)).await;
    }

    /// Somebody publishes a retained message, and a second passes.
    pub(crate) async fn publish_retained(&self, topic: &str, payload: &str) {
        self.broker.publish(
            Publish::text(topic, payload)
                .qos(QoS::AtLeastOnce)
                .retain(true),
        );
        self.pass(secs(1)).await;
    }

    /// What was published on `topic` since the last [`take_published`](Self::take_published).
    pub(crate) fn published_on(&self, topic: &str) -> Vec<String> {
        self.broker
            .published()
            .into_iter()
            .filter(|p| p.topic == topic)
            .map(|p| String::from_utf8_lossy(&p.payload).into_owned())
            .collect()
    }

    /// Forgets what was published so far.
    pub(crate) fn take_published(&self) {
        drop(self.broker.take_published());
    }

    pub(crate) fn log_lines(&self, words: &[&str]) -> Vec<String> {
        self.log.lines(words)
    }

    pub(crate) fn log_count(&self, words: &[&str]) -> usize {
        self.log.count(words)
    }

    pub(crate) fn log_count_at(&self, level: Level, words: &[&str]) -> usize {
        self.log.count_at(level, words)
    }

    /// Whether the MQTT side has ended by itself.
    pub(crate) fn ended(&self) -> bool {
        self.serving.as_ref().is_none_or(Serving::ended)
    }
}

// ---- The bridge and its controller ----

#[tokio::test(start_paused = true)]
async fn the_bridge_reads_every_minute_and_publishes_the_climate_entities() {
    let rig = Rig::new(false).await;
    rig.pass(secs(600)).await;
    // One poll a minute, from the start.
    assert!(
        (9..=12).contains(&rig.script.reads()),
        "{}",
        rig.script.reads()
    );
    assert!(rig.script.writes().is_empty());
    assert_eq!(rig.log_count(&["the controller has 2 rooms"]), 1);
    assert_eq!(rig.log_count(&["2 climate entities declared"]), 1);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_controller_off_the_relay_is_expected_and_comes_back() {
    let rig = Rig::new(false).await;
    rig.script.fail(Some(Fail::Peer));
    rig.pass(secs(4 * 60)).await;
    // Said once, at info level, not a warning; the last values stay.
    assert_eq!(
        rig.log_count_at(Level::INFO, &["not on the relay right now"]),
        1
    );
    assert_eq!(rig.log_count_at(Level::WARN, &[""]), 0);
    assert_eq!(rig.bridge.snapshot().rooms.len(), 2);
    rig.script.fail(None);
    // It is noticed within the longest wait for "not on the relay": two polls, 2 min.
    rig.pass(secs(160)).await;
    assert_eq!(rig.log_count(&["the controller answers again after"]), 1);
    let stats = rig.bridge.stats();
    assert!(stats.off_relay >= secs(3 * 60), "{:?}", stats.off_relay);
    assert!(stats.polls_failed.values().sum::<u64>() >= 4);
    assert!(stats.longest_outage >= secs(3 * 60));
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn off_the_relay_for_over_ten_minutes_is_a_warning_once() {
    let rig = Rig::new(false).await;
    rig.script.fail(Some(Fail::Peer));
    rig.pass(secs(9 * 60)).await;
    assert_eq!(rig.log_count_at(Level::WARN, &[""]), 0);
    rig.pass(secs(15 * 60)).await;
    assert_eq!(rig.log_count_at(Level::WARN, &["off the relay for"]), 1);
    assert_eq!(
        rig.log_count(&["not on the relay right now"]),
        1,
        "info line once"
    );
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn another_failure_is_logged_once_per_kind_and_outage_and_retried_with_backoff() {
    // With the random part: up to a quarter more, never less.
    let rig = Rig::with_timing(true, Timing::new(secs(60))).await;
    let before = rig.script.reads();
    rig.script.fail(Some(Fail::Timeout));
    rig.pass(secs(20 * 60)).await;
    assert_eq!(
        rig.log_count_at(Level::WARN, &["reading the controller failed (timeout)"]),
        1
    );
    // The retries go 15, 30, 60, 120, 240 seconds (and up to a quarter more, at random):
    // never closer than 15 seconds, and further apart as the outage goes on.
    let reads = rig.script.with(|s| s.reads.clone());
    let gaps: Vec<Duration> = reads[before..].windows(2).map(|w| w[1] - w[0]).collect();
    assert!(gaps.len() >= 5, "{gaps:?}");
    assert!(gaps.iter().all(|d| *d >= secs(15)), "{gaps:?}");
    for (gap, base) in gaps.iter().zip([15u64, 30, 60, 120, 240, 480]) {
        assert!(
            *gap >= secs(base) && *gap <= secs(base * 5 / 4 + 1),
            "{gaps:?}"
        );
    }
    // A fresh connection is tried after a few failures in a row.
    assert!(rig.script.with(|s| s.reopens) >= 2);
    // A second outage is said again.
    rig.script.fail(None);
    rig.pass(secs(800)).await; // the gate is at most 10 min and a quarter
    rig.script.fail(Some(Fail::Timeout));
    rig.pass(secs(120)).await;
    assert_eq!(
        rig.log_count_at(Level::WARN, &["reading the controller failed (timeout)"]),
        2
    );
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_controller_with_another_key_stops_the_bridge_for_good() {
    let rig = Rig::new(false).await;
    rig.script.fail(Some(Fail::Wrong));
    rig.pass(secs(70)).await;
    assert_eq!(
        rig.log_count_at(Level::ERROR, &["STOPPED", "not our controller"]),
        1
    );
    let reads = rig.script.reads();
    // It is not asked again, also when the controller looks right again.
    rig.script.fail(None);
    rig.pass(secs(3600)).await;
    assert_eq!(rig.script.reads(), reads);
    assert!(rig.bridge.snapshot().halted.is_some());
    // The rooms are shown as unavailable.
    assert_eq!(
        rig.retained("danfoss/living_room/available").as_deref(),
        Some("offline")
    );
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn rooms_that_appear_disappear_or_are_renamed_are_said_once() {
    let rig = Rig::new(false).await;
    rig.pass(secs(70)).await;
    rig.script.with(|s| {
        s.rooms
            .push(room_json(5, "Loft", Some(19.0), 18.0, 5.0, 35.0));
    });
    rig.script.room(1, |r| r["name"] = json!("Dining room"));
    rig.pass(secs(300)).await;
    assert_eq!(
        rig.log_count(&["a room appeared at the controller: Loft (id 5, slug loft)"]),
        1
    );
    assert_eq!(
        rig.log_count(&["Kitchen (id 1) is now called Dining room"]),
        1
    );
    // A new room gets an entity of its own, by the same rule as the others.
    assert!(discovered(rig.broker(), "climate", "danfoss_loft").is_some());
    assert!(discovered(rig.broker(), "climate", "danfoss_dining_room").is_some());
    rig.script.with(|s| s.rooms.retain(|r| r["id"] != 5));
    rig.pass(secs(300)).await;
    assert_eq!(rig.log_count(&["Loft (id 5) is no longer listed"]), 1);
    // The entity of a room that is gone is unavailable, and so is the old name's.
    assert_eq!(
        rig.retained("danfoss/loft/available").as_deref(),
        Some("offline")
    );
    assert_eq!(
        rig.retained("danfoss/kitchen/available").as_deref(),
        Some("offline")
    );
    rig.shut_down().await;
}

// ---- The climate entities ----

/// The discovery config of a room's climate entity, written out by hand for `Kitchen` (slug
/// `kitchen`).
fn expected_config_for_kitchen() -> Value {
    json!({
        "name": null,
        "unique_id": "danfoss_link_kitchen",
        "device": {
            "identifiers": ["danfoss_link_kitchen"],
            "name": "Danfoss Link Kitchen",
            "manufacturer": "Danfoss",
            "model": "Danfoss Link CC",
        },
        "availability": [
            {"topic": "danfoss/bridge/status"},
            {"topic": "danfoss/kitchen/available"},
        ],
        "availability_mode": "all",
        "modes": ["heat"],
        "current_temperature_topic": "danfoss/kitchen/current",
        "temperature_state_topic": "danfoss/kitchen/target",
        "temperature_command_topic": "danfoss/kitchen/set",
        "action_topic": "danfoss/kitchen/action",
        "min_temp": 5, "max_temp": 35, "temp_step": 0.5, "precision": 0.1,
        "temperature_unit": "C",
    })
}

#[tokio::test(start_paused = true)]
async fn the_climate_discovery_config_is_exactly_this() {
    let rig = Rig::new(false).await;
    rig.pass(secs(5)).await;
    let actual = discovered(rig.broker(), "climate", "danfoss_kitchen").expect("a retained config");
    assert_eq!(actual, expected_config_for_kitchen());
    // The config is published under the room's device.
    assert!(
        rig.broker()
            .retained("homeassistant/device/danfoss_link_kitchen/config")
            .is_some()
    );
    // Per room limits from the controller: the living room's own 5 to 28.
    let living = discovered(rig.broker(), "climate", "danfoss_living_room").unwrap();
    assert_eq!(
        (living["min_temp"].clone(), living["max_temp"].clone()),
        (json!(5), json!(28))
    );
    assert_eq!(living["unique_id"], "danfoss_link_living_room");
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn states_are_published_after_a_poll() {
    let rig = Rig::new(false).await;
    rig.pass(secs(5)).await;
    assert_eq!(
        rig.retained("danfoss/living_room/current").as_deref(),
        Some("20.6")
    );
    assert_eq!(
        rig.retained("danfoss/living_room/target").as_deref(),
        Some("21")
    );
    assert_eq!(
        rig.retained("danfoss/living_room/available").as_deref(),
        Some("online")
    );
    assert_eq!(
        rig.retained("danfoss/living_room/action").as_deref(),
        Some("idle")
    );
    assert_eq!(
        rig.retained("danfoss/kitchen/current").as_deref(),
        Some("22")
    );
    assert_eq!(rig.retained(STATUS).as_deref(), Some("online"));
    // A change at the controller shows at the next poll; heating shows as the action.
    rig.script.set_ambient(0, 20.9);
    rig.script
        .room(0, |r| r["regulationState"] = json!("Heating"));
    rig.pass(secs(61)).await;
    assert_eq!(
        rig.retained("danfoss/living_room/current").as_deref(),
        Some("20.9")
    );
    assert_eq!(
        rig.retained("danfoss/living_room/action").as_deref(),
        Some("heating")
    );
    // The controller away for a long time: the room is shown as unavailable.
    rig.script.fail(Some(Fail::Peer));
    rig.pass(secs(11 * 60)).await;
    assert_eq!(
        rig.retained("danfoss/living_room/available").as_deref(),
        Some("offline")
    );
    rig.script.fail(None);
    rig.pass(secs(160)).await; // within the longest wait for "not on the relay"
    assert_eq!(
        rig.retained("danfoss/living_room/available").as_deref(),
        Some("online")
    );
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_command_reaches_the_controller_once_and_only_the_read_back_is_published() {
    let rig = Rig::new(false).await;
    rig.pass(secs(5)).await;
    rig.command("living_room", "22").await;
    assert_eq!(rig.script.writes(), vec![(0, 22.0)]);
    // Not published optimistically.
    assert_eq!(
        rig.retained("danfoss/living_room/target").as_deref(),
        Some("21")
    );
    rig.pass(secs(5)).await;
    assert_eq!(
        rig.retained("danfoss/living_room/target").as_deref(),
        Some("22")
    );
    rig.pass(secs(200)).await;
    assert_eq!(rig.script.writes().len(), 1, "once");
    // The value the controller has already is not written (21.9 rounds to 22).
    rig.command("living_room", "22").await;
    rig.command("living_room", "21.9").await;
    rig.pass(secs(60)).await;
    assert_eq!(rig.script.writes().len(), 1);
    // Rounded to halves: 21.3 is 21.5.
    rig.command("living_room", "21.3").await;
    rig.pass(secs(1)).await;
    assert_eq!(rig.script.writes(), vec![(0, 22.0), (0, 21.5)]);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn at_most_one_write_per_room_per_thirty_seconds_and_the_last_command_wins() {
    let rig = Rig::new(false).await;
    rig.pass(secs(5)).await;
    rig.command("living_room", "22").await;
    assert_eq!(rig.script.writes(), vec![(0, 22.0)]);
    rig.pass(secs(4)).await;
    rig.command("living_room", "23").await;
    rig.pass(secs(4)).await;
    rig.command("living_room", "24").await;
    // Another room is not held up by this one.
    rig.command("kitchen", "23").await;
    assert_eq!(rig.script.writes(), vec![(0, 22.0), (1, 23.0)]);
    rig.pass(secs(15)).await;
    assert_eq!(rig.script.writes().len(), 2, "still inside the 30 seconds");
    rig.pass(secs(15)).await;
    assert_eq!(rig.script.writes(), vec![(0, 22.0), (1, 23.0), (0, 24.0)]);
    rig.pass(secs(100)).await;
    assert_eq!(rig.script.writes().len(), 3, "23 was never written");
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn an_invalid_command_is_refused_and_the_real_value_is_published_again() {
    let rig = Rig::new(false).await;
    rig.pass(secs(5)).await;
    for bad in ["abc", "NaN", "inf", "", "99", "4", "29"] {
        rig.take_published();
        rig.command("living_room", bad).await;
        // Exactly once, and it is the real value.
        assert_eq!(
            rig.published_on("danfoss/living_room/target"),
            ["21"],
            "{bad:?}"
        );
    }
    assert!(rig.script.writes().is_empty());
    assert_eq!(rig.log_count(&["is refused"]), 7);
    // A command for a room that does not exist is ignored.
    rig.command("garage", "20").await;
    assert!(rig.script.writes().is_empty());
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_write_whose_outcome_is_unknown_is_read_back_and_a_failed_one_snaps_back() {
    let rig = Rig::new(false).await;
    rig.pass(secs(5)).await;
    // The request went out, the answer did not come back, and the controller took it.
    rig.script
        .with(|s| s.write_results.push_back(WriteResult::Unknown));
    rig.command("living_room", "23").await;
    // The read-back waits for the gate that a failed write shuts (15 s and a little).
    rig.pass(secs(5)).await;
    assert_eq!(
        rig.retained("danfoss/living_room/target").as_deref(),
        Some("21")
    );
    rig.pass(secs(25)).await;
    assert_eq!(
        rig.log_count_at(Level::WARN, &["whether 23 was set is not known"]),
        1
    );
    assert_eq!(rig.script.writes(), vec![(0, 23.0)], "never repeated");
    assert_eq!(
        rig.retained("danfoss/living_room/target").as_deref(),
        Some("23")
    );
    // A write the controller refuses: the real value is published again.
    rig.script
        .with(|s| s.write_results.push_back(WriteResult::Failed));
    rig.pass(secs(30)).await;
    rig.take_published();
    rig.command("living_room", "24").await;
    rig.pass(secs(5)).await;
    assert_eq!(rig.log_count_at(Level::WARN, &["24 was not set"]), 1);
    // Only the real value (23) is published again, never the 24 that was asked for.
    assert_eq!(rig.published_on("danfoss/living_room/target"), ["23"]);
    assert_eq!(
        rig.retained("danfoss/living_room/target").as_deref(),
        Some("23")
    );
    rig.shut_down().await;
}

// ---- Read-only ----

#[tokio::test(start_paused = true)]
async fn a_read_only_bridge_shows_everything_and_refuses_every_command() {
    let rig = Rig::new(true).await;
    rig.pass(secs(5)).await;
    // The entities are there, with their state.
    assert!(discovered(rig.broker(), "climate", "danfoss_living_room").is_some());
    assert_eq!(
        rig.retained("danfoss/living_room/target").as_deref(),
        Some("21")
    );
    rig.take_published();
    rig.command("living_room", "23").await;
    rig.pass(secs(120)).await;
    assert!(rig.script.writes().is_empty());
    // Refused, and said so in "Last command"; the real value is published again.
    assert_eq!(
        rig.retained("danfoss/_system/last_command").as_deref(),
        Some("refused")
    );
    let attributes: Value = serde_json::from_str(
        &rig.retained("danfoss/_system/last_command_attributes")
            .unwrap(),
    )
    .unwrap();
    assert!(
        attributes["detail"].as_str().unwrap().contains("read-only"),
        "{attributes}"
    );
    assert_eq!(rig.published_on("danfoss/living_room/target"), ["21"]);
    // The handle is refused as well, at once.
    let outcome = rig.bridge.heating().ventilation_boost(true).await;
    assert!(
        matches!(&outcome, Err(Failed::Refused(why)) if why.contains("read-only")),
        "{outcome:?}"
    );
    // And a direct write.
    rig.bridge.write(0, 25.0);
    rig.pass(secs(60)).await;
    assert!(rig.script.writes().is_empty());
    rig.shut_down().await;
}

// ---- The bridge status, the last will and the shutdown ----

#[tokio::test(start_paused = true)]
async fn the_status_is_online_with_a_last_will_and_offline_after_a_clean_stop() {
    let rig = Rig::new(false).await;
    rig.pass(secs(5)).await;
    assert_eq!(rig.retained(STATUS).as_deref(), Some("online"));
    // The check for another bridge connects first, without a last will; the bridge's own
    // connection has the last will `offline` on the status topic, retained.
    let connects = rig.broker().connects();
    assert_eq!(connects.len(), 2, "{connects:?}");
    assert!(connects[0].will.is_none());
    let will = connects
        .last()
        .and_then(|c| c.will.clone())
        .expect("a last will");
    assert_eq!(will.topic, STATUS);
    assert_eq!(will.payload, b"offline");
    assert!(will.retain);
    // The connection breaks: the broker says `offline`; the client comes back and says
    // `online` again.
    rig.broker().drop_connection();
    rig.broker().settle().await;
    assert_eq!(rig.retained(STATUS).as_deref(), Some("offline"));
    assert_eq!(rig.broker().delivered_wills().len(), 1);
    rig.pass(secs(5)).await;
    assert_eq!(rig.retained(STATUS).as_deref(), Some("online"));
    assert_eq!(rig.log_count(&["STANDING BACK"]), 0);
    // A clean stop: `offline`, then a clean disconnect.
    let broker = rig.broker.clone();
    let script = rig.script.clone();
    rig.shut_down().await;
    assert_eq!(retained_text(&broker, STATUS).as_deref(), Some("offline"));
    assert_eq!(
        broker.clean_disconnects(),
        2,
        "the check's connection and the bridge's"
    );
    assert_eq!(script.with(|s| s.closes), 1, "the controller's tunnel too");
}

#[tokio::test(start_paused = true)]
async fn the_owner_mark_is_retained_and_written_before_online() {
    let rig = Rig::new(false).await;
    rig.pass(secs(5)).await;
    let mark = rig.retained(OWNER).expect("a mark");
    assert!(mark.starts_with("danfoss-link-bridge "), "{mark}");
    let topics: Vec<String> = rig
        .broker()
        .published()
        .into_iter()
        .map(|p| p.topic)
        .collect();
    let owner = topics.iter().position(|t| t == OWNER).unwrap();
    let status = topics.iter().position(|t| t == STATUS).unwrap();
    assert!(owner < status, "mark first: {topics:?}");
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_refused_login_ends_the_mqtt_side_with_an_error() {
    use crabode_mqtt::Refusal;
    let broker = FakeBroker::new();
    broker.refuse_logins_with(Some(Refusal::NotAuthorized));
    let script = Script::default();
    script.with(|s| s.rooms = two_rooms());
    let (_log, _guard) = capture();
    let bridge = Bridge::start(
        Box::new(Scripted(script.clone())),
        Config {
            read_only: false,
            timing: Timing::new(secs(60)),
        },
    );
    let result = within(secs(60), async {
        app::serve(
            &bridge,
            &test_settings(false, secs(60)),
            broker.connector(),
            std::future::pending(),
        )
        .await
    })
    .await;
    assert!(
        matches!(&result, Err(RunError::Live(live::MqttError::Closed(_)))),
        "{result:?}"
    );
    // The bridge was shut down with it.
    assert_eq!(script.with(|s| s.closes), 1);
}

#[tokio::test(start_paused = true)]
async fn another_prefix_and_device_name_move_the_topics_not_the_ids() {
    let (_log, _guard) = capture();
    let broker = FakeBroker::new();
    let script = Script::default();
    script.with(|s| s.rooms = two_rooms());
    let bridge = Bridge::start(
        Box::new(Scripted(script.clone())),
        Config {
            read_only: false,
            timing: Timing::new(secs(60)),
        },
    );
    let settings = RunSettings {
        naming: Naming::new("heating", "Floor"),
        discovery_prefix: "ha".to_owned(),
        ..test_settings(false, secs(60))
    };
    let serving = Serving::start(&bridge, settings, &broker);
    tokio::time::sleep(secs(5)).await;
    broker.settle().await;
    assert_eq!(
        retained_text(&broker, "heating/bridge/status").as_deref(),
        Some("online")
    );
    assert_eq!(
        retained_text(&broker, "heating/living_room/target").as_deref(),
        Some("21")
    );
    let device = broker
        .retained_json("ha/device/danfoss_link_living_room/config")
        .expect("the room's device under the other discovery prefix");
    assert_eq!(device["device"]["name"], "Floor Living room");
    let climate = &device["components"]["danfoss_living_room"];
    assert_eq!(climate["unique_id"], "danfoss_link_living_room");
    assert_eq!(
        climate["temperature_command_topic"],
        "heating/living_room/set"
    );
    assert_eq!(
        climate["availability"],
        json!([{"topic": "heating/bridge/status"}, {"topic": "heating/living_room/available"}])
    );
    assert!(broker.retained("danfoss/bridge/status").is_none());
    // A command on the other prefix is carried out.
    broker.publish(Publish::text("heating/living_room/set", "23"));
    tokio::time::sleep(secs(2)).await;
    assert_eq!(script.writes(), vec![(0, 23.0)]);
    serving.stop().await.unwrap();
}

// ---- Never two publishers ----

/// A rig with `online` (and, if given, an owner mark) already retained at the broker.
async fn rig_with_online(owner: Option<&str>) -> Rig {
    let broker = FakeBroker::new();
    broker.publish(
        Publish::text(STATUS, "online")
            .qos(QoS::AtLeastOnce)
            .retain(true),
    );
    if let Some(owner) = owner {
        broker.publish(
            Publish::text(OWNER, owner)
                .qos(QoS::AtLeastOnce)
                .retain(true),
        );
    }
    let script = Script::default();
    script.with(|s| s.rooms = two_rooms());
    Rig::launch(broker, script, false, Timing::new(secs(60))).await
}

fn declared(rig: &Rig) -> bool {
    discovered(rig.broker(), "climate", "danfoss_living_room").is_some()
}

impl Rig {
    /// Whether the MQTT side has ended by itself; then what it ended with.
    async fn ended_with(&mut self) -> Option<Result<(), RunError>> {
        if !self.serving.as_ref().is_some_and(Serving::ended) {
            return None;
        }
        Some(self.serving.take().expect("running").stop().await)
    }
}

/// Whether every `CONNECT` so far came without a last will.
fn no_will_yet(broker: &FakeBroker) -> bool {
    broker.connects().iter().all(|c| c.will.is_none())
}

#[tokio::test(start_paused = true)]
async fn a_second_bridge_ends_with_an_error_and_never_connects_with_a_last_will() {
    let mut rig = rig_with_online(Some("danfoss-link-bridge 0a1b2c3d")).await;
    rig.pass(secs(60)).await;
    assert!(rig.ended_with().await.is_none(), "it listens first");
    let lines = rig.log_lines(&["STANDING BACK"]);
    assert_eq!(lines.len(), 1, "said once: {lines:?}");
    assert!(lines[0].contains("0a1b2c3d"), "the other's mark: {lines:?}");
    assert_eq!(rig.log_count_at(Level::WARN, &["STANDING BACK"]), 1);
    // A command goes to the other one, not to this.
    rig.command("living_room", "25").await;
    // The other bridge publishes a room's state: this one ends, with the reason.
    rig.publish("danfoss/living_room/current", "20.6").await;
    let ended = rig.ended_with().await.expect("ended by itself");
    match &ended {
        Err(RunError::Live(live::MqttError::AnotherBridge(why))) => {
            assert!(why.contains("0a1b2c3d"), "the other's mark: {why}");
            assert!(why.contains("TOPIC_PREFIX"), "{why}");
        }
        other => panic!("{other:?}"),
    }
    assert!(!declared(&rig), "nothing published");
    assert!(
        rig.broker()
            .retained("danfoss/living_room/target")
            .is_none()
    );
    assert_eq!(rig.retained(STATUS).as_deref(), Some("online"));
    assert_eq!(
        rig.retained(OWNER).as_deref(),
        Some("danfoss-link-bridge 0a1b2c3d")
    );
    assert!(rig.script.writes().is_empty());
    let connects = rig.broker().connects();
    assert_eq!(connects.len(), 1, "{connects:?}");
    assert!(no_will_yet(rig.broker()), "{connects:?}");
    assert_ne!(
        connects[0].client_id, "danfoss-link-bridge",
        "its own client id"
    );
    assert!(rig.broker().delivered_wills().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_connection_lost_while_checking_leaves_the_other_bridge_online() {
    let mut rig = rig_with_online(Some("danfoss-link-bridge 0a1b2c3d")).await;
    rig.pass(secs(30)).await;
    // The checking connection breaks (as when the program is killed): it has no last will.
    rig.broker().drop_connection();
    rig.pass(secs(30)).await;
    assert!(rig.broker().delivered_wills().is_empty());
    assert_eq!(rig.retained(STATUS).as_deref(), Some("online"));
    // A live `online` of the other bridge is a sign of it, too.
    rig.publish(STATUS, "online").await;
    assert!(matches!(
        rig.ended_with().await,
        Some(Err(RunError::Live(live::MqttError::AnotherBridge(_))))
    ));
    assert!(no_will_yet(rig.broker()));
}

#[tokio::test(start_paused = true)]
async fn a_stale_online_is_waited_out_for_three_heartbeats() {
    // An `online` is retained but nobody publishes (a program without a last will, a broker
    // that kept it): after the wait the bridge starts, on a new connection with its last will.
    let rig = rig_with_online(Some("danfoss-link-bridge 0a1b2c3d")).await;
    rig.pass(rival::WINDOW - secs(10)).await;
    assert!(!declared(&rig));
    assert!(no_will_yet(rig.broker()));
    assert_eq!(rig.log_count_at(Level::WARN, &["STANDING BACK"]), 1);
    assert!(rig.published_on(HEARTBEAT).is_empty(), "nothing sent yet");
    rig.pass(secs(40)).await;
    assert!(declared(&rig));
    let own = rig.retained(OWNER).expect("its own mark");
    assert_ne!(own, "danfoss-link-bridge 0a1b2c3d");
    assert_eq!(rig.published_on(HEARTBEAT).first(), Some(&own));
    let connects = rig.broker().connects();
    assert!(connects[0].will.is_none(), "{connects:?}");
    let last = connects.last().expect("connected");
    assert_eq!(last.client_id, "danfoss-link-bridge");
    assert_eq!(
        last.will
            .as_ref()
            .map(|w| (w.topic.as_str(), w.payload.as_slice())),
        Some((STATUS, b"offline".as_slice()))
    );
    assert_eq!(rig.log_count(&["no other bridge is heard"]), 1);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_running_bridge_sends_its_mark_as_a_heartbeat() {
    let rig = Rig::new(false).await;
    rig.pass(secs(5)).await;
    let mark = rig.retained(OWNER).expect("its mark");
    rig.take_published();
    rig.pass(rival::HEARTBEAT * 4).await;
    let beats = rig.published_on(HEARTBEAT);
    assert_eq!(beats.len(), 4, "{beats:?}");
    assert!(beats.iter().all(|beat| *beat == mark), "{beats:?}");
    assert!(
        rig.broker()
            .published()
            .iter()
            .filter(|p| p.topic == HEARTBEAT)
            .all(|p| !p.retain && p.qos == QoS::AtMostOnce)
    );
    assert!(rig.broker().retained(HEARTBEAT).is_none());
    assert_eq!(rig.log_count(&["STANDING BACK"]), 0);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_second_bridge_stops_at_once_next_to_a_quiet_healthy_one() {
    // The first bridge runs; nothing changes in the house, so it publishes no states.
    let first = Rig::new(false).await;
    first.pass(secs(10 * 60)).await;
    let mark = first.retained(OWNER).expect("the first one's mark");
    first.take_published();
    // A second bridge with the same settings (and client id) starts on the same broker.
    let script = Script::default();
    script.with(|s| s.rooms = two_rooms());
    let bridge = Bridge::start(
        Box::new(Scripted(script.clone())),
        Config {
            read_only: false,
            timing: Timing::new(secs(60)),
        },
    );
    let second = Serving::start(&bridge, test_settings(false, secs(60)), first.broker());
    let started = Instant::now();
    while !second.ended() {
        assert!(
            started.elapsed() <= rival::HEARTBEAT,
            "it heard the first one within one heartbeat"
        );
        first.pass(secs(1)).await;
    }
    match second.stop().await {
        Err(RunError::Live(live::MqttError::AnotherBridge(why))) => {
            assert!(why.contains(&mark), "the other's mark: {why}");
            assert!(why.contains("TOPIC_PREFIX"), "{why}");
        }
        other => panic!("{other:?}"),
    }
    // The second one published nothing; the first is still the owner and online, and was
    // never knocked off the broker.
    let published = first.broker().published();
    assert!(
        published.iter().all(|p| p.topic != OWNER
            && p.topic != STATUS
            && !p.topic.starts_with("homeassistant/")
            && (p.topic != HEARTBEAT || p.payload == mark.as_bytes())),
        "{published:?}"
    );
    assert_eq!(first.retained(OWNER).as_deref(), Some(mark.as_str()));
    assert_eq!(first.retained(STATUS).as_deref(), Some("online"));
    assert!(first.broker().delivered_wills().is_empty());
    let connects = first.broker().connects();
    assert_eq!(
        connects.len(),
        3,
        "the first, its check and the second's check: {connects:?}"
    );
    assert!(script.writes().is_empty());
    first.pass(secs(120)).await;
    assert_eq!(
        first.log_count(&["STANDING BACK"]),
        1,
        "only the second one"
    );
    first.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_bridge_on_a_room_named_bridge_is_still_heard_by_its_heartbeat() {
    let broker = FakeBroker::new();
    let script = Script::default();
    script.with(|s| {
        s.rooms = vec![
            room_json(0, "Bridge", Some(20.6), 21.0, 5.0, 28.0),
            room_json(1, "Kitchen", Some(22.0), 22.0, 5.0, 35.0),
        ];
    });
    let first = Rig::launch(broker, script, false, Timing::new(secs(60))).await;
    first.pass(secs(5 * 60)).await;
    assert_eq!(
        first.retained("danfoss/bridge/current").as_deref(),
        Some("20.6")
    );
    assert_eq!(first.retained(STATUS).as_deref(), Some("online"));
    let mark = first.retained(OWNER).expect("its mark");
    assert!(
        first
            .published_on(HEARTBEAT)
            .iter()
            .all(|beat| *beat == mark),
        "only the mark on the heartbeat topic"
    );
    let script = Script::default();
    script.with(|s| s.rooms = two_rooms());
    let bridge = Bridge::start(
        Box::new(Scripted(script)),
        Config {
            read_only: false,
            timing: Timing::new(secs(60)),
        },
    );
    let second = Serving::start(&bridge, test_settings(false, secs(60)), first.broker());
    first.pass(rival::HEARTBEAT + secs(1)).await;
    assert!(second.ended());
    assert!(matches!(
        second.stop().await,
        Err(RunError::Live(live::MqttError::AnotherBridge(_)))
    ));
    first.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn an_offline_while_checking_lets_the_bridge_start() {
    let rig = rig_with_online(Some("danfoss-link-bridge 0a1b2c3d")).await;
    rig.pass(secs(60)).await;
    assert!(!declared(&rig));
    // The other one stops: it says offline, and this one starts.
    rig.publish_retained(STATUS, "offline").await;
    rig.pass(secs(31)).await;
    assert!(declared(&rig));
    assert_eq!(rig.retained(STATUS).as_deref(), Some("online"));
    assert_ne!(
        rig.retained(OWNER).as_deref(),
        Some("danfoss-link-bridge 0a1b2c3d"),
        "its own mark"
    );
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn another_mark_written_while_checking_stops_the_bridge_before_it_publishes() {
    let mut rig = rig_with_online(None).await;
    rig.pass(secs(60)).await;
    // Another bridge went ahead meanwhile and wrote its mark (a retained message is no sign of
    // life by itself).
    rig.publish_retained(OWNER, "danfoss-link-bridge 99aa99aa")
        .await;
    rig.pass(secs(6 * 60)).await;
    match rig.ended_with().await {
        Some(Err(RunError::Live(live::MqttError::AnotherBridge(why)))) => {
            assert!(why.contains("99aa99aa"), "{why}");
        }
        other => panic!("{other:?}"),
    }
    assert!(!declared(&rig));
    assert_eq!(
        rig.retained(OWNER).as_deref(),
        Some("danfoss-link-bridge 99aa99aa")
    );
    // It connected with its last will only to read the owner, and left cleanly.
    assert!(rig.broker().delivered_wills().is_empty());
}

#[tokio::test(start_paused = true)]
async fn with_offline_or_nothing_retained_the_bridge_starts_at_once() {
    let rig = Rig::new(false).await;
    rig.pass(secs(3)).await;
    assert!(declared(&rig));
    rig.shut_down().await;
    let broker = FakeBroker::new();
    broker.publish(
        Publish::text(STATUS, "offline")
            .qos(QoS::AtLeastOnce)
            .retain(true),
    );
    let script = Script::default();
    script.with(|s| s.rooms = two_rooms());
    let rig = Rig::launch(broker, script, false, Timing::new(secs(60))).await;
    rig.pass(secs(3)).await;
    assert!(declared(&rig));
    assert_eq!(rig.log_count(&["STANDING BACK"]), 0);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_restart_after_a_clean_stop_publishes_at_once() {
    let rig = Rig::new(false).await;
    rig.pass(secs(5)).await;
    let broker = rig.broker.clone();
    rig.shut_down().await;
    let script = Script::default();
    script.with(|s| s.rooms = two_rooms());
    let rig = Rig::launch(broker, script, false, Timing::new(secs(60))).await;
    rig.pass(secs(3)).await;
    assert!(declared(&rig));
    assert_eq!(rig.log_count(&["STANDING BACK"]), 0);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn the_bridges_own_messages_and_a_reconnect_are_not_mistaken_for_another_bridge() {
    let rig = Rig::new(false).await;
    for i in 0..30 {
        rig.script.set_ambient(0, 20.0 + f64::from(i) * 0.1);
        rig.pass(secs(61)).await;
    }
    assert_eq!(rig.log_count(&["STANDING BACK"]), 0);
    assert_eq!(
        rig.retained("danfoss/living_room/current").as_deref(),
        Some("22.9")
    );
    rig.broker().drop_connection();
    rig.script.set_ambient(0, 21.4);
    rig.pass(secs(200)).await;
    assert_eq!(rig.log_count(&["STANDING BACK"]), 0);
    assert_eq!(
        rig.retained("danfoss/living_room/current").as_deref(),
        Some("21.4")
    );
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn the_entities_announced_on_their_own_move_onto_their_devices() {
    // What an earlier version left at the broker: every entity with a config of its own.
    let broker = FakeBroker::new();
    let old = [
        (
            "homeassistant/climate/danfoss_living_room/config",
            "danfoss_link_living_room",
        ),
        (
            "homeassistant/climate/danfoss_kitchen/config",
            "danfoss_link_kitchen",
        ),
        (
            "homeassistant/sensor/danfoss_last_command/config",
            "danfoss_link_last_command",
        ),
        (
            "homeassistant/sensor/danfoss_last_read/config",
            "danfoss_link_last_read",
        ),
    ];
    for (topic, unique_id) in old {
        broker.publish(
            Publish::text(topic, json!({"unique_id": unique_id}).to_string())
                .qos(QoS::AtLeastOnce)
                .retain(true),
        );
    }
    let script = Script::default();
    script.with(|s| s.rooms = two_rooms());
    let rig = Rig::launch(broker, script, false, Timing::new(secs(60))).await;
    rig.pass(secs(5)).await;
    for (topic, _) in old {
        let published = rig.published_on(topic);
        assert!(
            published.contains(&r#"{"migrate_discovery":true}"#.to_owned()),
            "{topic}: {published:?}"
        );
        assert!(rig.broker().retained(topic).is_none(), "{topic}");
    }
    assert_eq!(
        components(rig.broker(), "danfoss_link_living_room"),
        ["danfoss_living_room"]
    );
    assert_eq!(
        components(rig.broker(), "danfoss_link_kitchen"),
        ["danfoss_kitchen"]
    );
    assert_eq!(
        components(rig.broker(), "danfoss_link_controller"),
        ["danfoss_last_command", "danfoss_last_read"]
    );
    let living = discovered(rig.broker(), "climate", "danfoss_living_room").unwrap();
    assert_eq!(
        living["device"],
        json!({"identifiers": ["danfoss_link_living_room"], "name": "Danfoss Link Living room",
            "manufacturer": "Danfoss", "model": "Danfoss Link CC"})
    );
    rig.shut_down().await;
}

mod controls;
mod extra;
mod grid;
mod review;
mod timing;
mod tools;
mod zones;
