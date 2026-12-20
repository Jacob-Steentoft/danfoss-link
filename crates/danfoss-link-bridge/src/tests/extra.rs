//! The reads besides the rooms, the picture of the house, the log of its changes and the
//! read-only entities, against the synthetic surveyed house (the same files through a scripted
//! source on the paused clock, or `seed_from_survey` of the stand-in controller in real time).

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use danfoss_link::Error;
use danfoss_link::model::{
    Alarm, ClockOffset, HouseMode, Listing, RoomDetail, SystemInfo, SystemStatus,
    TemperatureSettings, Timestamp, Zone, ZoneMark,
};
use danfoss_link::testing::House;

use super::*;
use crate::bridge::{BoxFuture, Extra, ExtraAnswer, ExtraConfig};
use crate::house::{LowBattery, utc_text};
use crate::ids::{slug, temperature_text};

// ---- The synthetic house ----

/// How many seconds the controller's clock is ahead of the real time in these tests.
const FAST: i64 = 600;

fn survey() -> (House, Vec<Value>) {
    House::from_survey(&House::survey_dir()).expect("the survey")
}

/// The body of a file of `trials-b`, the synthetic fixture next to the survey.
fn fixture_b(name: &str) -> Value {
    let path = House::survey_dir().join("../trials-b").join(name);
    let file: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    file["body"].clone()
}

/// The controller's `systemTime` in the survey.
fn system_time() -> Timestamp {
    let (house, _) = survey();
    Timestamp::parse(house.info["systemTime"].as_str().expect("a systemTime")).expect("a time")
}

/// The controller's time zone, seconds east of UTC.
fn zone_seconds() -> i32 {
    match system_time().zone {
        ZoneMark::Offset(seconds) => seconds,
        _ => 0,
    }
}

/// The real time at which the controller's clock shows the survey's `systemTime`.
fn real_now() -> SystemTime {
    let real = system_time().unix_seconds() - FAST;
    UNIX_EPOCH + Duration::from_secs(u64::try_from(real).unwrap())
}

/// The survey's `systemTime` moved on by `seconds`, as the controller writes it.
fn clock_plus(seconds: i64) -> String {
    Timestamp::from_unix_seconds(system_time().unix_seconds() + seconds, zone_seconds()).text
}

/// How the log says a clock that is `seconds` ahead.
fn fast_text(seconds: i64) -> String {
    ClockOffset::from_seconds(seconds).to_string()
}

/// A time on the controller's clock, `days` after the survey's date, at `time` (`HH:MM:SS`), as
/// the controller writes the times of a mode (no zone).
fn local(days: i64, time: &str) -> String {
    let at = system_time().unix_seconds() + i64::from(zone_seconds()) + days * 86_400;
    let date = Timestamp::from_unix_seconds(at, 0).text;
    format!("{}T{time}", &date[..10])
}

/// A time of the controller's clock (as [`local`] writes it) in real time, as the bridge shows it.
fn real(local: &str) -> String {
    let as_utc = Timestamp::parse(local).unwrap().unix_seconds();
    utc_text(as_utc - i64::from(zone_seconds()) - FAST)
}

/// The house mode of this `type`.
fn mode<'a>(house: &'a mut House, kind: &str) -> &'a mut Value {
    house
        .modes
        .iter_mut()
        .find(|m| m["type"] == kind)
        .expect("the mode")
}

/// The alarm of a room (the survey has one: a thermostat's battery).
fn battery_alarm(house: &House) -> Value {
    house
        .alarms
        .iter()
        .find(|a| a.get("room").is_some())
        .expect("an alarm in a room")
        .clone()
}

/// The alarm of no room (the survey has one: the ventilation unit's filter).
fn filter_alarm(house: &House) -> Value {
    house
        .alarms
        .iter()
        .find(|a| a.get("room").is_none())
        .expect("an alarm of no room")
        .clone()
}

/// The text of an alarm, as the client names its title.
fn alarm_text(alarm: &Value) -> String {
    let title = Alarm::from_json(alarm).unwrap().title().unwrap();
    title.trim().trim_end_matches('.').to_owned()
}

/// The words of an alarm in the log: `<text> (<level>, <room>, since <created>)`.
fn alarm_line(alarm: &Value) -> String {
    let place = alarm["room"].as_str().unwrap_or("ventilation unit");
    format!(
        "{} ({}, {place}, since {})",
        alarm_text(alarm),
        alarm["level"].as_str().unwrap(),
        alarm["createdDate"].as_str().unwrap()
    )
}

fn room_of(rooms: &[Value], id: i64) -> &Value {
    rooms.iter().find(|r| r["id"] == id).expect("the room")
}

fn id_of(rooms: &[Value], name: &str) -> i64 {
    rooms.iter().find(|r| r["name"] == name).expect("the room")["id"]
        .as_i64()
        .unwrap()
}

/// The name of a room of the survey.
fn room_name(id: i64) -> String {
    let (_, rooms) = survey();
    room_of(&rooms, id)["name"].as_str().unwrap().to_owned()
}

/// The ids of the rooms of the survey's (first) zone, and of those in no zone.
fn zone_and_other_rooms() -> (Vec<i64>, Vec<i64>) {
    let (house, rooms) = survey();
    let zone: Vec<i64> = house.zones[0]["rooms"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_i64().unwrap())
        .collect();
    let other = rooms
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .filter(|id| !zone.contains(id))
        .collect();
    (zone, other)
}

/// `HH:MM:SS` (or `1.00:00:00`, the end of the day) in seconds since midnight.
fn seconds_of(time: &str) -> i64 {
    if time == "1.00:00:00" {
        return 86_400;
    }
    let parts: Vec<i64> = time.split(':').map(|p| p.parse().unwrap()).collect();
    parts[0] * 3600 + parts[1] * 60 + parts[2]
}

fn hhmm(seconds: i64) -> String {
    format!("{:02}:{:02}", seconds / 3600, seconds % 3600 / 60)
}

/// The same time, a quarter of an hour later.
fn later(time: &str) -> String {
    format!("{}:00", hhmm(seconds_of(time) + 15 * 60))
}

/// The at-home periods of a day of a schedule, in seconds since midnight.
fn at_home(day: &Value) -> Vec<(i64, i64)> {
    let mut periods: Vec<(i64, i64)> = Vec::new();
    for period in day.as_array().unwrap() {
        if period["state"] != "AtHome" {
            continue;
        }
        let start = seconds_of(period["startTimeFromMidnight"].as_str().unwrap());
        let end = seconds_of(period["endTimeFromMidnight"].as_str().unwrap());
        match periods.last_mut() {
            Some(last) if last.1 == start => last.1 = end,
            _ => periods.push((start, end)),
        }
    }
    periods
}

/// A day as the schedule entities write it: `06:00-08:00, 16:00-22:00` or `away`.
fn day_text(day: &Value) -> String {
    let periods = at_home(day);
    if periods.is_empty() {
        return "away".to_owned();
    }
    periods
        .iter()
        .map(|(a, b)| format!("{}-{}", hhmm(*a), hhmm(*b)))
        .collect::<Vec<_>>()
        .join(", ")
}

const WEEKDAYS: [&str; 5] = ["monday", "tuesday", "wednesday", "thursday", "friday"];
const DAYS: [&str; 7] = [
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];

/// A group of days as the schedule entities write it.
fn group_text(week: &Value, days: &[&str]) -> String {
    let first = day_text(&week[days[0]]);
    if days.iter().all(|d| day_text(&week[*d]) == first) {
        first
    } else {
        "varies by day".to_owned()
    }
}

/// What the schedule sensor of `week` says at the survey's clock: its state and attributes.
/// The clock must be in a period that ends before midnight and is followed by one of the other
/// kind.
fn schedule_now(week: &Value) -> (String, Value) {
    let local_unix = system_time().unix_seconds() + i64::from(zone_seconds());
    // 1970-01-01 was a Thursday.
    let weekday = DAYS[usize::try_from((local_unix.div_euclid(86_400) + 3).rem_euclid(7)).unwrap()];
    let now = local_unix.rem_euclid(86_400);
    let day = &week[weekday];
    let periods = day.as_array().unwrap();
    let at = periods
        .iter()
        .position(|p| {
            seconds_of(p["startTimeFromMidnight"].as_str().unwrap()) <= now
                && now < seconds_of(p["endTimeFromMidnight"].as_str().unwrap())
        })
        .expect("a period now");
    let period = &periods[at];
    let next = periods
        .get(at + 1)
        .expect("the survey's clock is in a period that ends before midnight");
    assert_ne!(next["state"], period["state"], "{day}");
    let home = period["state"] == "AtHome";
    let end = period["endTimeFromMidnight"].as_str().unwrap();
    let state = format!(
        "{} until {}",
        if home { "At home" } else { "Away" },
        hhmm(seconds_of(end))
    );
    let attributes = json!({
        "now": if home { "at home" } else { "away" },
        "today": day_text(day),
        "until": real(&local(0, end)),
    });
    (state, attributes)
}

// ---- A scripted controller that has the synthetic house ----

#[derive(Debug, Clone, Copy)]
enum Failure {
    Http500,
    Dropped,
    /// No answer and no error, ever.
    Hang,
}

struct Data {
    house: House,
    calls: Vec<(Instant, Extra)>,
    fail: BTreeMap<Extra, Failure>,
    wall: SystemTime,
}

/// The rooms come from the scripted controller of `tests.rs` (so a test changes them the same
/// way); the rest of the house from the survey's files, which a test can change.
struct HouseSource {
    rooms: Scripted,
    data: Arc<Mutex<Data>>,
}

fn listing<T>(values: &[Value], read: impl Fn(&Value) -> Result<T, String>) -> Listing<T> {
    let mut out = Listing {
        items: Vec::new(),
        skipped: Vec::new(),
    };
    for (index, value) in values.iter().enumerate() {
        match read(value) {
            Ok(item) => out.items.push(item),
            Err(reason) => out.skipped.push(danfoss_link::model::Skipped {
                index,
                reason,
                raw: value.clone(),
            }),
        }
    }
    out
}

impl Source for HouseSource {
    fn rooms(&mut self) -> BoxFuture<'_, Result<Vec<Room>, Error>> {
        self.rooms.rooms()
    }

    fn set_setpoint(&mut self, room_id: i64, celsius: f64) -> BoxFuture<'_, Result<(), Error>> {
        self.rooms.set_setpoint(room_id, celsius)
    }

    fn reopen(&mut self) -> BoxFuture<'_, ()> {
        self.rooms.reopen()
    }

    fn close(&mut self) -> BoxFuture<'_, ()> {
        self.rooms.close()
    }

    fn reads_extras(&self) -> bool {
        true
    }

    fn wall_clock(&self) -> SystemTime {
        self.data.lock().unwrap().wall
    }

    fn extra(&mut self, what: Extra) -> BoxFuture<'_, Result<ExtraAnswer, Error>> {
        Box::pin(async move {
            let room = match &what {
                Extra::Room(id) => self
                    .rooms
                    .0
                    .with(|s| s.rooms.iter().find(|r| r["id"] == *id).cloned()),
                _ => None,
            };
            let hang = matches!(
                self.data.lock().unwrap().fail.get(&what),
                Some(Failure::Hang)
            );
            if hang {
                self.data
                    .lock()
                    .unwrap()
                    .calls
                    .push((Instant::now(), what.clone()));
                std::future::pending::<()>().await;
            }
            let mut data = self.data.lock().unwrap();
            data.calls.push((Instant::now(), what.clone()));
            match data.fail.get(&what) {
                Some(Failure::Http500) => {
                    return Err(Error::Request {
                        method: "GET".into(),
                        uri: "/api/scripted".into(),
                        status: 500,
                        content: None,
                    });
                }
                Some(Failure::Dropped) => {
                    return Err(Error::ConnectionLost("scripted".into()));
                }
                Some(Failure::Hang) => unreachable!("handled before the lock is held"),
                None => {}
            }
            let h = &data.house;
            let bad = Error::Protocol;
            Ok(match what {
                Extra::Info => ExtraAnswer::Info(SystemInfo::from_json(&h.info).map_err(bad)?),
                Extra::Status => {
                    ExtraAnswer::Status(SystemStatus::from_json(&h.status).map_err(bad)?)
                }
                Extra::Modes => ExtraAnswer::Modes(listing(&h.modes, HouseMode::from_json)),
                Extra::Alarms => ExtraAnswer::Alarms(listing(&h.alarms, Alarm::from_json)),
                Extra::Zones => ExtraAnswer::Zones(listing(&h.zones, Zone::from_json)),
                Extra::Settings => ExtraAnswer::Settings(
                    TemperatureSettings::from_json(&h.temperature_settings).map_err(bad)?,
                ),
                Extra::Room(_) => ExtraAnswer::Room(Box::new(
                    RoomDetail::from_json(&room.ok_or_else(|| Error::Request {
                        method: "GET".into(),
                        uri: "/api/rooms/x".into(),
                        status: 404,
                        content: None,
                    })?)
                    .map_err(bad)?,
                )),
            })
        })
    }
}

/// Production timing but the whole round of slow reads in one poll, every ten minutes.
fn quick_rounds() -> ExtraConfig {
    ExtraConfig {
        slow_every: secs(600),
        slow_per_poll: 12,
    }
}

/// The slow reads once an hour, all in one poll.
fn live_extra() -> ExtraConfig {
    ExtraConfig {
        slow_every: secs(3600),
        slow_per_poll: 12,
    }
}

/// The bridge with the scripted house and its MQTT side on a fake broker, on the paused clock.
struct HouseRig {
    broker: FakeBroker,
    script: Script,
    data: Arc<Mutex<Data>>,
    bridge: Bridge,
    log: Log,
    serving: Option<Serving>,
    _guard: tracing::subscriber::DefaultGuard,
}

impl HouseRig {
    async fn new(read_only: bool, extra: ExtraConfig) -> Self {
        Self::with_house(read_only, extra, |_| {}).await
    }

    /// The survey's house, changed by `change` before the bridge starts.
    async fn with_house(
        read_only: bool,
        extra: ExtraConfig,
        change: impl FnOnce(&mut House),
    ) -> Self {
        let (log, guard) = capture();
        let (mut house, rooms) = survey();
        change(&mut house);
        let script = Script::default();
        script.with(|s| s.rooms = rooms);
        let data = Arc::new(Mutex::new(Data {
            house,
            calls: Vec::new(),
            fail: BTreeMap::new(),
            wall: real_now(),
        }));
        let timing = Timing {
            jitter: 0.0,
            ..Timing::new(secs(60))
        };
        let poll = timing.poll;
        let bridge = Bridge::start_with(
            Box::new(HouseSource {
                rooms: Scripted(script.clone()),
                data: data.clone(),
            }),
            Config { read_only, timing },
            extra,
        );
        let broker = FakeBroker::new();
        let serving = Serving::start(&bridge, test_settings(read_only, poll), &broker);
        let rig = Self {
            broker,
            script,
            data,
            bridge,
            log,
            serving: Some(serving),
            _guard: guard,
        };
        rig.pass(secs(1)).await;
        rig
    }

    async fn pass(&self, time: Duration) {
        tokio::time::sleep(time).await;
        self.broker.settle().await;
    }

    /// The survey's house, changed.
    fn house(&self, change: impl FnOnce(&mut House)) {
        change(&mut self.data.lock().unwrap().house);
    }

    fn fail(&self, what: Extra, how: Option<Failure>) {
        let mut data = self.data.lock().unwrap();
        match how {
            Some(how) => data.fail.insert(what, how),
            None => data.fail.remove(&what),
        };
    }

    fn calls(&self) -> Vec<(Instant, Extra)> {
        self.data.lock().unwrap().calls.clone()
    }

    fn retained(&self, topic: &str) -> Option<String> {
        retained_text(&self.broker, topic)
    }

    fn lines(&self) -> Vec<String> {
        self.log.lines(&["floor heating"])
    }

    fn log_lines(&self, words: &[&str]) -> Vec<String> {
        self.log.lines(words)
    }

    fn log_count(&self, words: &[&str]) -> usize {
        self.log.count(words)
    }

    fn log_count_at(&self, level: Level, words: &[&str]) -> usize {
        self.log.count_at(level, words)
    }

    async fn shut_down(mut self) {
        let serving = self.serving.take().expect("running");
        serving.stop().await.expect("a clean stop");
    }
}

/// Runs `change`, lets eleven minutes pass (more than a round of the slow reads) and returns
/// the lines of the log that came in that time.
async fn after(rig: &HouseRig, change: impl FnOnce(&HouseRig)) -> Vec<String> {
    let before = rig.lines().len();
    change(rig);
    rig.pass(secs(11 * 60)).await;
    rig.lines().split_off(before)
}

fn has<S: AsRef<str>>(line: &str, words: &[S]) -> bool {
    words.iter().all(|w| line.contains(w.as_ref()))
}

/// `new` is one line, with every one of `words` in it.
fn one_line<S: AsRef<str>>(new: &[String], words: &[S]) {
    assert!(new.len() == 1 && has(&new[0], words), "{new:#?}");
}

// ---- The first block ----

#[tokio::test(start_paused = true)]
async fn the_first_block_names_the_facts_of_the_house() {
    let (house, rooms) = survey();
    let rig = HouseRig::new(true, ExtraConfig::default()).await;
    // One slow read a poll: the zones, the settings and the ten rooms take twelve polls.
    rig.pass(secs(8 * 60)).await;
    assert_eq!(
        rig.log_count(&["house summary"]),
        0,
        "not before it is whole"
    );
    assert!(!rig.bridge.house().complete);
    rig.pass(secs(6 * 60)).await;
    assert!(rig.bridge.house().complete);
    let block = rig.log_lines(&["house summary"]);
    let said = |words: &[String]| block.iter().filter(|l| has(l, words)).count();
    let one = |text: &str| vec![text.to_owned()];
    assert_eq!(said(&one("the first complete reading")), 1, "{block:#?}");
    assert_eq!(house.status["currentState"], "AtHome");
    assert_eq!(
        said(&[
            "the house is at home".to_owned(),
            format!(
                "the outdoor temperature is {} C",
                house.status["outdoorTemperature"].as_f64().unwrap()
            ),
            format!(
                "the firmware is {}",
                house.info["version"].as_str().unwrap()
            ),
        ]),
        1,
        "{block:#?}"
    );
    assert!(house.modes.iter().all(|m| m["state"] == "Inactive"));
    assert_eq!(said(&one("no house mode is active or planned")), 1);
    assert_eq!(
        said(&[format!("{} alarm(s) at the controller", house.alarms.len())]),
        1
    );
    for alarm in &house.alarms {
        assert_eq!(alarm["isRead"], false);
        assert_eq!(
            said(&[format!("alarm: {}, unread", alarm_line(alarm))]),
            1,
            "{block:#?}"
        );
    }
    assert_eq!(
        said(&[format!("the controller's clock is {}", fast_text(FAST))]),
        1,
        "{block:#?}"
    );
    let manual: Vec<&str> = rooms
        .iter()
        .filter(|r| r["regulation"]["type"] == "Manual")
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    let zone = &house.zones[0];
    let zone_name = zone["name"].as_str().unwrap().to_lowercase();
    assert_eq!(zone["regulationType"], "Schedule");
    assert_eq!(
        said(&[format!(
            "{} of the {} rooms are on manual: {}",
            manual.len(),
            rooms.len(),
            manual.join(", ")
        )]),
        1,
        "{block:#?}"
    );
    assert_eq!(
        said(&[format!(
            "the {zone_name} zone is on schedule and has {} rooms",
            zone["rooms"].as_array().unwrap().len()
        )]),
        1,
        "{block:#?}"
    );
    assert_eq!(
        said(&[format!(
            "every room of the {zone_name} zone has the zone's schedule"
        )]),
        1,
        "{block:#?}"
    );
    let setting = |key: &str| {
        house.temperature_settings[key]["setpoint"]
            .as_f64()
            .unwrap()
    };
    assert_eq!(
        said(&[format!(
            "temperature settings: pause {} C, vacation {} C",
            setting("pauseTemperature"),
            setting("vacationTemperature")
        )]),
        1
    );
    assert_eq!(block.len(), 10, "{block:#?}");
    // No warning or error anywhere: a house like this one is normal.
    assert_eq!(
        rig.log_count_at(Level::ERROR, &[""]) + rig.log_count_at(Level::WARN, &[""]),
        0
    );
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn nothing_is_said_again_while_nothing_changes() {
    let rig = HouseRig::new(true, ExtraConfig::default()).await;
    rig.pass(secs(14 * 60)).await;
    let before = rig.lines();
    assert!(rig.log_count(&["house summary"]) >= 10);
    // Three hours: hundreds of polls and three more rounds of the slow reads.
    rig.pass(secs(3 * 3600)).await;
    assert_eq!(rig.lines(), before, "not one line more");
    assert!(rig.script.reads() >= 190);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn two_zones_are_both_in_the_view_both_summarised_and_both_followed() {
    let (zone_rooms, other) = zone_and_other_rooms();
    let (_, rooms) = survey();
    // A second zone with the rooms of no zone, on Manual, with the schedule of its first room.
    let second = json!({
        "name": "Upstairs",
        "regulationType": "Manual",
        "rooms": other,
        "schedule": room_of(&rooms, other[0])["schedule"].clone(),
    });
    let rig = HouseRig::with_house(false, quick_rounds(), |h| h.zones.push(second)).await;
    rig.pass(secs(5)).await;
    let view = rig.bridge.house();
    let names: Vec<&str> = view.zone_list().iter().map(|z| z.name.as_str()).collect();
    assert_eq!(names, ["Living", "Upstairs"]);
    assert_eq!(view.zone("upstairs").unwrap().rooms, other);
    for id in &other {
        let room: Room = serde_json::from_value(room_of(&rooms, *id).clone()).unwrap();
        assert_eq!(view.zone_of(&room).unwrap().name, "Upstairs");
    }
    // Both are in the first block.
    for (name, mode, count) in [
        ("living", "schedule", zone_rooms.len()),
        ("upstairs", "manual", other.len()),
    ] {
        assert_eq!(
            rig.log_count(&[&format!(
                "house summary: the {name} zone is on {mode} and has {count} rooms"
            )]),
            1,
            "{name}"
        );
    }
    assert_eq!(
        rig.log_count(&["house summary: every room of the living zone has"]),
        1
    );
    // Both have a mode select and the texts of a schedule, on the house's device.
    for (zone, mode) in [("living", "Schedule"), ("upstairs", "Manual")] {
        let select = discovered(&rig.broker, "select", &format!("danfoss_{zone}_zone_mode"))
            .unwrap_or_else(|| panic!("{zone}"));
        assert_eq!(
            select["device"]["identifiers"],
            json!(["danfoss_link_controller"])
        );
        assert_eq!(
            rig.retained(&format!("danfoss/_system/{zone}_zone_mode"))
                .as_deref(),
            Some(mode)
        );
        assert!(
            discovered(
                &rig.broker,
                "text",
                &format!("danfoss_{zone}_zone_weekdays")
            )
            .is_some()
        );
    }
    assert_eq!(
        discovered(&rig.broker, "select", "danfoss_upstairs_zone_mode").unwrap()["name"],
        "Upstairs zone mode"
    );
    assert_eq!(
        rig.retained("danfoss/_system/online/zone_schedule_upstairs")
            .as_deref(),
        Some("online")
    );
    // A change of either is said, with its name.
    let new = after(&rig, |r| {
        r.house(|h| h.zones[1]["regulationType"] = json!("Schedule"));
    })
    .await;
    one_line(
        &new,
        &["the upstairs zone changed mode at the controller from manual to schedule"],
    );
    let new = after(&rig, |r| {
        r.house(|h| h.zones[0]["regulationType"] = json!("Manual"));
    })
    .await;
    one_line(
        &new,
        &["the living zone changed mode at the controller from schedule to manual"],
    );
    rig.shut_down().await;
}

// ---- Changes: one line each ----

#[tokio::test(start_paused = true)]
#[allow(clippy::too_many_lines)]
async fn each_kind_of_change_gives_exactly_one_line_and_says_what_changed() {
    let (house, rooms) = survey();
    let rig = HouseRig::new(true, quick_rounds()).await;
    assert_eq!(rig.log_count(&["house summary (the first complete"]), 1);
    let baseline = rig.lines();

    // The house state follows the schedule: not news.
    let new = after(&rig, |r| {
        r.house(|h| h.status["currentState"] = json!("Away"));
    })
    .await;
    assert!(new.is_empty(), "{new:?}");

    // A mode: planned, then active (with its end, in real time), then inactive.
    let (start, end) = (local(11, "08:00:00"), local(18, "18:00:00"));
    let new = after(&rig, |r| {
        r.house(|h| {
            *mode(h, "Vacation") = json!({"type": "Vacation", "state": "Planned",
                "startTime": start, "endTime": end});
        });
    })
    .await;
    one_line(
        &new,
        &[
            "the house mode vacation changed from inactive to planned".to_owned(),
            format!("(from {} until {})", real(&start), real(&end)),
        ],
    );
    let new = after(&rig, |r| {
        r.house(|h| mode(h, "Vacation")["state"] = json!("Active"));
    })
    .await;
    one_line(
        &new,
        &[format!("from planned to active (until {})", real(&end))],
    );
    let new = after(&rig, |r| {
        r.house(|h| *mode(h, "Vacation") = json!({"type": "Vacation", "state": "Inactive"}));
    })
    .await;
    one_line(&new, &["from active to inactive; it ended"]);

    // Alarms: one appears, one is marked read, one goes.
    let appeared = json!({"id": 9001, "createdDate": local(0, "18:00:00"),
        "descriptionTextId": "IDS_UA2_ALERTDETAILS_BATTERY_LOW_DESCRIPTION",
        "isRead": false, "level": "Notice", "node": "RS-013", "room": room_name(0),
        "titleTextId": "IDS_UA1_ALERTVIEWER_BATTERY_LOW_ALERT"});
    let new = after(&rig, |r| r.house(|h| h.alarms.push(appeared.clone()))).await;
    one_line(
        &new,
        &[format!(
            "a new alarm at the controller: {}",
            alarm_line(&appeared)
        )],
    );
    let battery = battery_alarm(&house);
    let new = after(&rig, |r| {
        r.house(|h| {
            let alarm = h.alarms.iter_mut().find(|a| a["id"] == battery["id"]);
            alarm.unwrap()["isRead"] = json!(true);
        });
    })
    .await;
    one_line(
        &new,
        &[format!(
            "the alarm {} was marked read",
            alarm_line(&battery)
        )],
    );
    let filter = filter_alarm(&house);
    let new = after(&rig, |r| {
        r.house(|h| h.alarms.retain(|a| a["id"] != filter["id"]));
    })
    .await;
    one_line(
        &new,
        &[format!(
            "the alarm {} is gone from the controller",
            alarm_line(&filter)
        )],
    );

    // The clock: 30 s is not news; 70 s since it was last said is.
    let new = after(&rig, |r| {
        r.house(|h| h.info["systemTime"] = json!(clock_plus(30)));
    })
    .await;
    assert!(new.is_empty(), "{new:?}");
    let new = after(&rig, |r| {
        r.house(|h| h.info["systemTime"] = json!(clock_plus(70)));
    })
    .await;
    one_line(
        &new,
        &[format!(
            "moved from {} to {}",
            fast_text(FAST),
            fast_text(FAST + 70)
        )],
    );

    // The zone's mode.
    let new = after(&rig, |r| {
        r.house(|h| h.zones[0]["regulationType"] = json!("Manual"));
    })
    .await;
    one_line(
        &new,
        &["the living zone changed mode at the controller from schedule to manual"],
    );
    let new = after(&rig, |r| {
        r.house(|h| h.zones[0]["regulationType"] = json!("Schedule"));
    })
    .await;
    one_line(&new, &["from manual to schedule"]);

    // A plan temperature, said from the room poll.
    let (zone_rooms, other) = zone_and_other_rooms();
    let (a, b) = (zone_rooms[0], other[0]);
    let at_home = room_of(&rooms, a)["regulation"]["atHomeSetpoint"]
        .as_f64()
        .unwrap();
    let new = after(&rig, |r| {
        r.script.room(a, |room| {
            room["regulation"]["atHomeSetpoint"] = json!(at_home + 2.0);
        });
    })
    .await;
    one_line(
        &new,
        &[format!(
            "the at-home temperature of {} changed at the controller from {} to {}",
            room_name(a),
            at_home,
            at_home + 2.0
        )],
    );
    let manual = room_of(&rooms, b)["regulation"]["manualSetpoint"]
        .as_f64()
        .unwrap();
    let new = after(&rig, |r| {
        r.script.room(b, |room| {
            room["regulation"]["manualSetpoint"] = json!(manual + 2.5);
        });
    })
    .await;
    one_line(
        &new,
        &[
            format!("the manual temperature of {}", room_name(b)),
            format!("from {} to {}", manual, manual + 2.5),
        ],
    );
    // Nothing else was said by all this: the baseline lines are still the start of the log.
    assert_eq!(&rig.lines()[..baseline.len()], &baseline[..]);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_schedule_changed_at_the_controller_is_said_once_with_its_days() {
    let (house, rooms) = survey();
    let rig = HouseRig::new(true, quick_rounds()).await;
    // The zone: Monday's first two periods change.
    let monday = house.zones[0]["schedule"]["monday"].clone();
    let moved = later(monday[0]["endTimeFromMidnight"].as_str().unwrap());
    let new = after(&rig, |r| {
        r.house(|h| {
            h.zones[0]["schedule"]["monday"][0]["endTimeFromMidnight"] = json!(moved);
            h.zones[0]["schedule"]["monday"][1]["startTimeFromMidnight"] = json!(moved);
        });
    })
    .await;
    one_line(
        &new,
        &["the schedule of the living zone changed at the controller on monday"],
    );
    // Nothing more while it stays so.
    assert!(after(&rig, |_| {}).await.is_empty());
    // A room outside the zone: Tuesday and Wednesday.
    let (_, other) = zone_and_other_rooms();
    let id = other[0];
    let week = room_of(&rooms, id)["schedule"].clone();
    let new = after(&rig, |r| {
        for day in ["tuesday", "wednesday"] {
            let moved = later(week[day][0]["endTimeFromMidnight"].as_str().unwrap());
            r.script.room(id, |room| {
                room["schedule"][day][0]["endTimeFromMidnight"] = json!(moved);
                room["schedule"][day][1]["startTimeFromMidnight"] = json!(moved);
            });
        }
    })
    .await;
    one_line(
        &new,
        &[format!(
            "the schedule of {} changed at the controller on tuesday, wednesday",
            room_name(id)
        )],
    );
    // One of the two days goes back: said again, with that day.
    let new = after(&rig, |r| {
        r.script.room(id, |room| {
            room["schedule"]["tuesday"] = week["tuesday"].clone()
        });
    })
    .await;
    one_line(&new, &["changed at the controller on tuesday"]);
    rig.shut_down().await;
}

// ---- The picture and its helpers ----

#[tokio::test(start_paused = true)]
async fn the_view_answers_the_three_questions_and_wakes_its_watchers() {
    let (house, rooms) = survey();
    let rig = HouseRig::new(true, quick_rounds()).await;
    let mut watch = rig.bridge.watch_house();
    watch.borrow_and_update();
    let view = rig.bridge.house();
    assert_eq!(view.on_vacation(), Some(false));
    assert_eq!(
        view.outdoor_temperature(),
        house.status["outdoorTemperature"].as_f64()
    );
    let battery = battery_alarm(&house);
    let battery_room = battery["room"].as_str().unwrap();
    assert_eq!(
        view.low_battery_rooms(),
        Some(vec![LowBattery {
            room_id: Some(id_of(&rooms, battery_room)),
            room_name: Some(battery_room.to_owned()),
        }])
    );
    let system = view.system.as_ref().unwrap();
    assert_eq!(
        system.value.firmware.as_deref(),
        house.info["version"].as_str()
    );
    assert_eq!(system.value.clock_offset.unwrap().seconds(), FAST);
    assert_eq!(
        view.zone_list()[0].rooms.len(),
        house.zones[0]["rooms"].as_array().unwrap().len()
    );
    assert_eq!(view.rooms.len(), rooms.len());
    assert_eq!(view.mode_text().as_deref(), Some("none"));
    assert!(view.complete);
    let rev = view.rev;
    rig.house(|h| {
        *mode(h, "Vacation") = json!({"type": "Vacation", "state": "Active",
            "endTime": local(18, "18:00:00")});
    });
    rig.pass(secs(61)).await;
    assert!(watch.has_changed().unwrap());
    let view = watch.borrow_and_update().clone();
    assert!(view.rev > rev);
    assert_eq!(view.on_vacation(), Some(true));
    assert_eq!(view.mode_text().as_deref(), Some("vacation"));
    // Every part knows when it was read.
    assert!(view.alarms.as_ref().unwrap().age(Instant::now()) <= secs(61));
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn texts_without_a_name_are_passed_on_and_said_once() {
    let rig = HouseRig::new(true, quick_rounds()).await;
    rig.house(|h| {
        h.status["currentState"] = json!("Party");
        h.alarms[0]["level"] = json!("Fatal");
        mode(h, "Boost")["state"] = json!("Sleeping");
    });
    rig.pass(secs(10 * 60)).await;
    let view = rig.bridge.house();
    assert_eq!(
        view.status.as_ref().unwrap().value.house_state,
        Some(danfoss_link::model::HouseState::Other("Party".into()))
    );
    assert_eq!(
        rig.log_count(&["the controller sent the house state `Party`"]),
        1
    );
    assert_eq!(
        rig.log_count(&["the controller sent the alarm level `Fatal`"]),
        1
    );
    assert_eq!(
        rig.log_count(&["the controller sent the state of a house mode `Sleeping`"]),
        1
    );
    // An alarm of a level with no name counts as a problem, and the mode is shown.
    assert_eq!(view.mode_text().as_deref(), Some("boost Sleeping"));
    assert!(view.alarms.as_ref().unwrap().value[0].is_problem());
    rig.shut_down().await;
}

// ---- What is read, and how often ----

#[tokio::test(start_paused = true)]
async fn the_slow_reads_are_spread_over_polls_and_come_again_after_an_hour() {
    let (_, rooms) = survey();
    let rig = HouseRig::new(true, ExtraConfig::default()).await;
    rig.pass(secs(75 * 60)).await;
    // The poll is a minute; its extras all happen at one instant of the paused clock.
    let mut polls: Vec<(Instant, Vec<Extra>)> = Vec::new();
    for (at, what) in rig.calls() {
        match polls.last_mut() {
            Some((last, list)) if *last == at => list.push(what),
            _ => polls.push((at, vec![what])),
        }
    }
    let fast = [Extra::Info, Extra::Status, Extra::Modes, Extra::Alarms];
    assert!(polls.len() >= 75, "{}", polls.len());
    assert_eq!(
        rig.script.reads(),
        polls.len(),
        "the rooms are read at every poll"
    );
    for (_, list) in &polls {
        assert_eq!(list[..4], fast, "the quick ones come first, every poll");
        assert!(list.len() <= 5, "at most one slow read in a poll: {list:?}");
    }
    // The first round: the zones, the settings and the rooms, one in each poll.
    let round = 2 + rooms.len();
    let first_round: Vec<Extra> = polls[..round].iter().map(|(_, l)| l[4].clone()).collect();
    let mut expected = vec![Extra::Zones, Extra::Settings];
    expected.extend(rooms.iter().map(|r| Extra::Room(r["id"].as_i64().unwrap())));
    assert_eq!(first_round, expected);
    // Nothing slow until the hour is full; then the same round again, spread the same way.
    let slow_at = |i: usize| polls[i].1.get(4).cloned();
    assert!((round..60).all(|i| slow_at(i).is_none()));
    assert_eq!(slow_at(60), Some(Extra::Zones));
    assert_eq!(slow_at(61), Some(Extra::Settings));
    assert_eq!(slow_at(62), Some(expected[2].clone()));
    assert!(polls[60].0 - polls[0].0 >= secs(3600));
    // Requests an hour: 60 polls of the rooms, 4 quick reads each and the slow ones.
    let in_first_hour = polls[..60].iter().map(|(_, l)| l.len()).sum::<usize>();
    assert_eq!(in_first_hour, 60 * 4 + round);
    assert!(rig.bridge.house().complete);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_read_that_fails_is_said_once_and_the_rooms_are_not_touched() {
    let rig = HouseRig::new(true, ExtraConfig::default()).await;
    rig.fail(Extra::Alarms, Some(Failure::Http500));
    let reads = rig.script.reads();
    rig.pass(secs(10 * 60)).await;
    // Said once, however many polls it keeps failing in.
    assert_eq!(rig.log_count(&["reading the alarms failed"]), 1);
    assert_eq!(
        rig.log_count_at(
            Level::WARN,
            &[
                "reading the alarms failed",
                "controller answered with an error"
            ]
        ),
        1
    );
    // The rooms were read at every poll, without a gap, and nothing counts as a failure.
    assert!(rig.script.reads() - reads >= 10);
    let stats = rig.bridge.stats();
    assert_eq!(stats.polls_failed_total(), 0);
    assert!(rig.bridge.snapshot().failing.is_none());
    assert_eq!(stats.extras_failed.get("alarms"), Some(&10));
    // The picture keeps what it had.
    assert!(rig.bridge.house().alarms.is_some(), "the first read worked");
    // It is read again: said once.
    rig.fail(Extra::Alarms, None);
    rig.pass(secs(61)).await;
    assert_eq!(rig.log_count(&["the alarms can be read again"]), 1);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_read_that_never_works_is_unknown_and_the_rest_goes_on() {
    let (_, rooms) = survey();
    let rig = HouseRig::new(true, ExtraConfig::default()).await;
    rig.fail(Extra::Settings, Some(Failure::Http500));
    rig.pass(secs(14 * 60)).await;
    let view = rig.bridge.house();
    assert!(view.settings.is_none(), "unknown");
    assert!(view.zones.is_some() && view.rooms.len() == rooms.len());
    // The block still comes (a failed read is tried once and left unknown), and says
    // nothing about the settings.
    assert!(view.complete);
    assert_eq!(rig.log_count(&["house summary (the first complete"]), 1);
    assert_eq!(rig.log_count(&["temperature settings: pause"]), 0);
    assert_eq!(
        rig.log_count(&["reading the temperature settings failed"]),
        1
    );
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_dropped_connection_ends_the_extras_of_that_poll_and_the_failing_read_goes_last_next_time()
 {
    let rig = HouseRig::new(true, ExtraConfig::default()).await;
    rig.fail(Extra::Modes, Some(Failure::Dropped));
    let seen = rig.calls().len();
    rig.pass(secs(5 * 60)).await;
    assert_eq!(
        rig.log_count(&["reading the modes failed", "connection lost"]),
        1
    );
    // Group the calls since then by poll.
    let mut polls: Vec<Vec<Extra>> = Vec::new();
    let mut last = None;
    for (at, what) in rig.calls().into_iter().skip(seen) {
        if last == Some(at) {
            polls.last_mut().unwrap().push(what);
        } else {
            polls.push(vec![what]);
            last = Some(at);
        }
    }
    // First poll: stopped at the failure; the alarms and the slow read were not asked.
    assert_eq!(
        polls[0],
        [Extra::Info, Extra::Status, Extra::Modes],
        "{polls:?}"
    );
    // After that the failing read is the last of the poll, so the others are not starved.
    for poll in &polls[1..] {
        assert!(poll.contains(&Extra::Alarms), "{poll:?}");
        assert_eq!(poll.last(), Some(&Extra::Modes), "{poll:?}");
    }
    // The slow round goes on (one a poll) although a quick read keeps failing.
    let slow = polls.iter().flatten().filter(|e| e.is_slow()).count();
    assert!(slow >= 3, "{polls:?}");
    // The rooms are not slowed down by any of it, and the gate was not shut.
    assert!(rig.bridge.snapshot().failing.is_none());
    assert_eq!(rig.bridge.stats().polls_failed_total(), 0);
    assert!(rig.script.reads() >= 5);
    rig.fail(Extra::Modes, None);
    rig.pass(secs(61)).await;
    assert_eq!(rig.log_count(&["the modes can be read again"]), 1);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn when_the_rooms_cannot_be_read_nothing_else_is_asked() {
    let rig = HouseRig::new(true, ExtraConfig::default()).await;
    let seen = rig.calls().len();
    rig.script.fail(Some(Fail::Peer));
    rig.pass(secs(20 * 60)).await;
    // The back-off gate holds the next try of the rooms back, and the extras only follow a
    // successful read of the rooms: so the controller is asked about the rooms alone.
    let after = rig.calls().len() - seen;
    assert_eq!(after, 0, "{after} reads while the controller is away");
    rig.script.fail(None);
    rig.pass(secs(5 * 60)).await;
    assert!(rig.calls().len() > seen, "and again when it is back");
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn the_stats_keep_the_outdoor_range_and_the_failed_reads() {
    let rig = HouseRig::new(true, ExtraConfig::default()).await;
    rig.fail(Extra::Settings, Some(Failure::Http500));
    rig.house(|h| h.status["outdoorTemperature"] = json!(-2.5));
    rig.pass(secs(5 * 60)).await;
    rig.house(|h| h.status["outdoorTemperature"] = json!(31.0));
    rig.pass(secs(16 * 60)).await;
    let stats = rig.bridge.stats();
    assert_eq!(stats.outdoor_range, Some((-2.5, 31.0)));
    assert_eq!(stats.extras_failed.get("temperature settings"), Some(&1));
    assert_eq!(stats.extras_failed_total(), 1);
    rig.shut_down().await;
}

// ---- Live: the read-only entities ----

/// The device of the house's entities.
fn device() -> Value {
    json!({"identifiers": ["danfoss_link_controller"], "name": "Danfoss Link",
        "manufacturer": "Danfoss", "model": "Danfoss Link CC"})
}

/// A config of [`expected_config`] on the device of a room instead of the house's.
fn in_room(name: &str, mut config: Value) -> Value {
    config["device"] = json!({"identifiers": [format!("danfoss_link_{}", slug(name))],
        "name": format!("Danfoss Link {name}"), "manufacturer": "Danfoss",
        "model": "Danfoss Link CC"});
    config
}

fn expected_config(
    name: &str,
    suffix: &str,
    state_topic: &str,
    online: &str,
    extra: &[(&str, Value)],
) -> Value {
    let mut config = json!({
        "name": name,
        "unique_id": format!("danfoss_link_{suffix}"),
        "device": device(),
        "availability": [
            {"topic": "danfoss/bridge/status"},
            {"topic": online},
        ],
        "availability_mode": "all",
        "state_topic": state_topic,
    });
    for (key, value) in extra {
        config[key] = value.clone();
    }
    config
}

#[tokio::test(start_paused = true)]
#[allow(clippy::too_many_lines)]
async fn live_every_new_entity_has_its_payload_and_state_for_the_synthetic_house() {
    let (house, rooms) = survey();
    let (zone_rooms, other) = zone_and_other_rooms();
    let battery = battery_alarm(&house);
    let battery_room = battery["room"].as_str().unwrap().to_owned();
    let bath = slug(&battery_room);
    let second = other
        .iter()
        .map(|id| room_name(*id))
        .find(|name| *name != battery_room)
        .expect("a second room outside the zone");
    let second_slug = slug(&second);
    let in_zone = room_name(zone_rooms[0]);
    let in_zone_slug = slug(&in_zone);

    let rig = HouseRig::new(false, live_extra()).await;
    rig.pass(secs(5)).await;
    let config = |component: &str, object: &str| {
        discovered(&rig.broker, component, &format!("danfoss_{object}"))
            .unwrap_or_else(|| panic!("no config for {component} {object}"))
    };
    let sys = |name: &str| format!("danfoss/_system/{name}");
    let online = |read: &str| format!("danfoss/_system/online/{read}");

    // The house, one by one: ids, classes, units, device.
    assert_eq!(
        config("sensor", "house_state"),
        expected_config(
            "House state",
            "house_state",
            &sys("house_state"),
            &online("status"),
            &[]
        )
    );
    assert_eq!(
        config("sensor", "outdoor_temperature"),
        expected_config(
            "Outdoor temperature",
            "outdoor_temperature",
            &sys("outdoor_temperature"),
            &online("outdoor"),
            &[
                ("device_class", json!("temperature")),
                ("unit_of_measurement", json!("°C")),
                ("state_class", json!("measurement")),
            ]
        )
    );
    assert_eq!(
        config("sensor", "clock_offset"),
        expected_config(
            "Clock offset",
            "clock_offset",
            &sys("clock_offset"),
            &online("clock"),
            &[
                ("device_class", json!("duration")),
                ("unit_of_measurement", json!("s")),
                ("state_class", json!("measurement")),
                ("entity_category", json!("diagnostic")),
            ]
        )
    );
    assert_eq!(
        config("sensor", "firmware_version"),
        expected_config(
            "Firmware version",
            "firmware_version",
            &sys("firmware_version"),
            &online("firmware"),
            &[("entity_category", json!("diagnostic"))]
        )
    );
    assert_eq!(
        config("sensor", "alarm_count"),
        expected_config(
            "Alarms",
            "alarm_count",
            &sys("alarm_count"),
            &online("alarms"),
            &[
                ("state_class", json!("measurement")),
                ("json_attributes_topic", json!(sys("alarm_attributes"))),
            ]
        )
    );
    for (object, name) in [
        ("heating_problem", "Heating problem"),
        ("ventilation_filter", "Ventilation filter"),
    ] {
        assert_eq!(
            config("binary_sensor", object),
            expected_config(
                name,
                object,
                &sys(object),
                &online("alarms"),
                &[("device_class", json!("problem"))]
            )
        );
    }
    assert_eq!(
        config("sensor", "house_mode"),
        expected_config(
            "House mode",
            "house_mode",
            &sys("house_mode"),
            &online("modes"),
            &[]
        )
    );
    assert_eq!(
        config("sensor", "house_mode_end"),
        expected_config(
            "House mode ends",
            "house_mode_end",
            &sys("house_mode_end"),
            &online("mode_end"),
            &[("device_class", json!("timestamp"))]
        )
    );
    // A room.
    assert_eq!(
        config("binary_sensor", &format!("{bath}_battery")),
        in_room(
            &battery_room,
            expected_config(
                "battery",
                &format!("{bath}_battery"),
                &format!("danfoss/{bath}/battery"),
                &online("alarms"),
                &[("device_class", json!("battery"))]
            )
        )
    );
    // A room in the zone has a read-only mode sensor.
    assert_eq!(
        config("sensor", &format!("{in_zone_slug}_mode")),
        in_room(
            &in_zone,
            expected_config(
                "mode",
                &format!("{in_zone_slug}_mode"),
                &format!("danfoss/{in_zone_slug}/mode"),
                &format!("danfoss/{in_zone_slug}/available"),
                &[("entity_category", json!("diagnostic"))]
            )
        )
    );
    // The weekly schedules: the zone's and those of the rooms outside it, each with nine texts
    // (weekdays, weekend, the seven days) and one sensor.
    let text_config = |name: &str, suffix: &str, topic: &str, online: &str| {
        expected_config(
            name,
            suffix,
            topic,
            online,
            &[
                ("command_topic", json!(format!("{topic}/set"))),
                ("entity_category", json!("config")),
                ("mode", json!("text")),
                ("max", json!(100)),
            ],
        )
    };
    assert_eq!(
        config("text", "living_zone_weekdays"),
        text_config(
            "Living zone weekdays",
            "living_zone_weekdays",
            &sys("living_zone_weekdays"),
            &online("zone_schedule"),
        )
    );
    assert_eq!(
        config("text", "living_zone_monday"),
        text_config(
            "Living zone Monday",
            "living_zone_monday",
            &sys("living_zone_monday"),
            &online("zone_schedule"),
        )
    );
    assert_eq!(
        config("sensor", "living_zone_schedule"),
        expected_config(
            "Living zone schedule",
            "living_zone_schedule",
            &sys("living_zone_schedule"),
            &online("zone_schedule_now"),
            &[(
                "json_attributes_topic",
                json!(sys("living_zone_schedule_attributes"))
            )]
        )
    );
    assert_eq!(
        config("text", &format!("{bath}_weekend")),
        in_room(
            &battery_room,
            text_config(
                "weekend",
                &format!("{bath}_weekend"),
                &format!("danfoss/{bath}/schedule_weekend"),
                &online(&format!("schedule_{bath}")),
            )
        )
    );
    assert_eq!(
        config("sensor", &format!("{second_slug}_schedule")),
        in_room(
            &second,
            expected_config(
                "schedule",
                &format!("{second_slug}_schedule"),
                &format!("danfoss/{second_slug}/schedule"),
                &online(&format!("schedule_now_{second_slug}")),
                &[(
                    "json_attributes_topic",
                    json!(format!("danfoss/{second_slug}/schedule_attributes"))
                )]
            )
        )
    );
    let owners = 1 + other.len();
    let texts = all_discovered(&rig.broker)
        .into_iter()
        .filter(|(_, id, config)| config["platform"] == "text" && id.starts_with("danfoss_"))
        .count();
    assert_eq!(texts, owners * 9);
    for (suffix, name, read) in [
        ("vacation_starts", "Vacation starts", "vacation_start"),
        ("vacation_ends", "Vacation ends", "vacation_end"),
    ] {
        assert_eq!(
            config("sensor", suffix),
            expected_config(
                name,
                suffix,
                &sys(suffix),
                &online(read),
                &[("device_class", json!("timestamp"))]
            )
        );
        // No vacation in the survey: nothing to show, and not available.
        assert_eq!(rig.retained(&sys(suffix)), None);
        assert_eq!(rig.retained(&online(read)).as_deref(), Some("offline"));
    }
    // The editors: seven selects and a button for each owner.
    let count = |component: &str| {
        all_discovered(&rig.broker)
            .into_iter()
            .filter(|(_, id, config)| config["platform"] == component && id.contains("_editor_"))
            .count()
    };
    assert_eq!(count("select"), owners * 7);
    assert_eq!(count("button"), owners);
    let days = [
        "Weekdays",
        "Weekend",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
    ];
    let quarters = |from: u32, to: u32| -> Vec<String> {
        let mut options = vec!["-".to_owned()];
        options.extend((from..=to).map(|q| format!("{:02}:{:02}", q * 15 / 60, q * 15 % 60)));
        options
    };
    let select = |name: &str, suffix: &str, topic: &str, online: &str, options: Value| {
        expected_config(
            name,
            suffix,
            topic,
            online,
            &[
                ("command_topic", json!(format!("{topic}/set"))),
                ("entity_category", json!("config")),
                ("options", options),
            ],
        )
    };
    assert_eq!(
        config("select", "living_zone_editor_days"),
        select(
            "Living zone editor days",
            "living_zone_editor_days",
            &sys("living_zone_editor_days"),
            &online("zone_schedule"),
            json!(days)
        )
    );
    assert_eq!(
        config("select", "living_zone_editor_from_1"),
        select(
            "Living zone editor from 1",
            "living_zone_editor_from_1",
            &sys("living_zone_editor_from_1"),
            &online("zone_schedule"),
            json!(quarters(0, 95))
        )
    );
    assert_eq!(
        config("select", &format!("{second_slug}_editor_to_3")),
        in_room(
            &second,
            select(
                "editor to 3",
                &format!("{second_slug}_editor_to_3"),
                &format!("danfoss/{second_slug}/editor_to_3"),
                &online(&format!("schedule_{second_slug}")),
                json!(quarters(1, 96))
            )
        )
    );
    let mut save = expected_config(
        "editor save",
        &format!("{bath}_editor_save"),
        "",
        &online(&format!("schedule_{bath}")),
        &[
            (
                "command_topic",
                json!(format!("danfoss/{bath}/editor_save/set")),
            ),
            ("entity_category", json!("config")),
        ],
    );
    save.as_object_mut().unwrap().remove("state_topic");
    assert_eq!(
        config("button", &format!("{bath}_editor_save")),
        in_room(&battery_room, save)
    );
    assert_eq!(
        config("sensor", "living_zone_editor_draft"),
        expected_config(
            "Living zone editor draft",
            "living_zone_editor_draft",
            &sys("living_zone_editor_draft"),
            &online("zone_schedule"),
            &[(
                "json_attributes_topic",
                json!(sys("living_zone_editor_draft_attributes"))
            )]
        )
    );
    // The editors start on the weekdays, loaded from Monday.
    let zone_week = &house.zones[0]["schedule"];
    let weekdays = group_text(zone_week, &WEEKDAYS);
    assert_ne!(
        weekdays, "varies by day",
        "the survey's weekdays are all the same"
    );
    let periods = at_home(&zone_week["monday"]);
    let slot = |n: usize, end: bool| {
        periods
            .get(n)
            .map_or_else(|| "-".to_owned(), |p| hhmm(if end { p.1 } else { p.0 }))
    };
    let mut editor = vec![
        (sys("living_zone_editor_days"), "Weekdays".to_owned()),
        (sys("living_zone_editor_draft"), weekdays.clone()),
    ];
    for n in 0..3 {
        editor.push((
            sys(&format!("living_zone_editor_from_{}", n + 1)),
            slot(n, false),
        ));
        editor.push((
            sys(&format!("living_zone_editor_to_{}", n + 1)),
            slot(n, true),
        ));
    }
    let bath_week = room_of(&rooms, id_of(&rooms, &battery_room))["schedule"].clone();
    editor.push((
        format!("danfoss/{bath}/editor_from_1"),
        hhmm(at_home(&bath_week["monday"])[0].0),
    ));
    for (topic, value) in editor {
        assert_eq!(rig.retained(&topic), Some(value), "{topic}");
    }
    assert_eq!(
        serde_json::from_str::<Value>(
            &rig.retained(&sys("living_zone_editor_draft_attributes"))
                .unwrap()
        )
        .unwrap(),
        json!({"days": "Weekdays", "valid": true, "changed": false})
    );
    let second_week = room_of(&rooms, id_of(&rooms, &second))["schedule"].clone();
    let (zone_now, zone_attributes) = schedule_now(zone_week);
    let (bath_now, _) = schedule_now(&bath_week);
    for (topic, value) in [
        (sys("living_zone_weekdays"), weekdays.clone()),
        (
            sys("living_zone_weekend"),
            group_text(zone_week, &["saturday", "sunday"]),
        ),
        (sys("living_zone_sunday"), day_text(&zone_week["sunday"])),
        (
            format!("danfoss/{bath}/schedule_weekdays"),
            group_text(&bath_week, &WEEKDAYS),
        ),
        (
            format!("danfoss/{second_slug}/schedule_saturday"),
            day_text(&second_week["saturday"]),
        ),
        (sys("living_zone_schedule"), zone_now),
        (format!("danfoss/{bath}/schedule"), bath_now),
    ] {
        assert_eq!(rig.retained(&topic), Some(value), "{topic}");
    }
    let attributes: Value = serde_json::from_str(
        &rig.retained(&sys("living_zone_schedule_attributes"))
            .unwrap(),
    )
    .unwrap();
    // The end of the period on the controller's clock, which is fast and in its own zone, in
    // real time.
    assert_eq!(attributes, zone_attributes);
    for read in [
        "zone_schedule".to_owned(),
        "zone_schedule_now".to_owned(),
        format!("schedule_{bath}"),
        format!("schedule_now_{bath}"),
        format!("schedule_{second_slug}"),
        format!("schedule_now_{second_slug}"),
    ] {
        assert_eq!(
            rig.retained(&online(&read)).as_deref(),
            Some("online"),
            "{read}"
        );
    }
    // The sensors: nine for the house, four of the controls (the end of a boost, the status,
    // start and end of a vacation), the two of the last command and the last read, a schedule
    // sensor and an editor draft for each owner, the battery of each room and the mode of each
    // room in the zone; with an id of the old kind and never a command topic. A room's (its
    // battery and mode, a schedule and a draft of a room outside the zone) are on the room's
    // device, the others on the house's.
    let configs: Vec<(String, String, Value)> = all_discovered(&rig.broker)
        .into_iter()
        .filter(|(_, id, config)| {
            id.starts_with("danfoss_")
                && (config["platform"] == "sensor" || config["platform"] == "binary_sensor")
        })
        .collect();
    assert!(rooms.iter().all(|r| r["hasTemperatureSensor"] == true));
    assert_eq!(
        configs.len(),
        9 + 4 + 2 + 2 * owners + rooms.len() + zone_rooms.len()
    );
    let mut in_rooms = 0;
    for (device_id, id, config) in &configs {
        if device_id == "danfoss_link_controller" {
            assert_eq!(config["device"], device(), "{id}");
        } else {
            let slug = device_id.strip_prefix("danfoss_link_").unwrap();
            assert!(
                id.starts_with(&format!("danfoss_{slug}_")),
                "{id} on {device_id}"
            );
            assert_eq!(config["device"]["identifiers"], json!([device_id]), "{id}");
            in_rooms += 1;
        }
        assert!(
            config["unique_id"]
                .as_str()
                .unwrap()
                .starts_with("danfoss_link_"),
            "{id}"
        );
        assert!(config.get("command_topic").is_none());
        assert_eq!(config["availability_mode"], "all");
    }
    assert_eq!(in_rooms, rooms.len() + zone_rooms.len() + 2 * other.len());

    // The values for this house.
    assert_eq!(house.status["currentState"], "AtHome");
    assert_eq!(
        rig.retained(&sys("house_state")).as_deref(),
        Some("at home")
    );
    assert_eq!(
        rig.retained(&sys("outdoor_temperature")),
        Some(temperature_text(
            house.status["outdoorTemperature"].as_f64().unwrap()
        ))
    );
    assert_eq!(rig.retained(&sys("clock_offset")), Some(FAST.to_string()));
    assert_eq!(
        rig.retained(&sys("firmware_version")).as_deref(),
        house.info["version"].as_str()
    );
    assert_eq!(
        rig.retained(&sys("alarm_count")),
        Some(house.alarms.len().to_string())
    );
    let attributes: Value =
        serde_json::from_str(&rig.retained(&sys("alarm_attributes")).unwrap()).unwrap();
    let list = attributes["alarms"].as_array().unwrap();
    assert_eq!(list.len(), house.alarms.len());
    let shown = list.iter().find(|a| a["id"] == battery["id"]).unwrap();
    assert_eq!(
        *shown,
        json!({"id": battery["id"], "level": battery["level"], "text": alarm_text(&battery),
            "room": battery_room, "created": battery["createdDate"], "read": false})
    );
    let filter = filter_alarm(&house);
    let shown = list.iter().find(|a| a["id"] == filter["id"]).unwrap();
    assert_eq!(shown["text"], json!(alarm_text(&filter)));
    assert_eq!(shown["room"], Value::Null);
    assert_eq!(rig.retained(&sys("heating_problem")).as_deref(), Some("ON"));
    assert_eq!(
        rig.retained(&sys("ventilation_filter")).as_deref(),
        Some("ON")
    );
    assert_eq!(rig.retained(&sys("house_mode")).as_deref(), Some("none"));
    assert_eq!(rig.retained(&sys("house_mode_end")), None, "no end to show");
    assert_eq!(
        rig.retained(&online("mode_end")).as_deref(),
        Some("offline")
    );
    assert_eq!(
        rig.retained(&sys("living_zone_mode")).as_deref(),
        house.zones[0]["regulationType"].as_str(),
        "the select's state, in the controller's own words"
    );
    for read in [
        "info", "firmware", "clock", "status", "outdoor", "modes", "alarms", "zone",
    ] {
        assert_eq!(
            rig.retained(&online(read)).as_deref(),
            Some("online"),
            "{read}"
        );
    }
    // Low battery in the room of the alarm only.
    for room in &rooms {
        let name = room["name"].as_str().unwrap();
        assert_eq!(
            rig.retained(&format!("danfoss/{}/battery", slug(name)))
                .as_deref(),
            Some(if name == battery_room { "ON" } else { "OFF" }),
            "{name}"
        );
    }
    // The mode of a room in the zone (the others have a select).
    assert_eq!(
        rig.retained(&format!("danfoss/{in_zone_slug}/mode"))
            .as_deref(),
        Some("schedule")
    );
    assert_eq!(rig.retained(&format!("danfoss/{second_slug}/mode")), None);

    // The climate entities are what they were.
    let room = room_of(&rooms, zone_rooms[0]);
    let mut expected = Naming::default().room(&in_zone).discovery_config(
        room["minSetpoint"].as_f64().unwrap(),
        room["maxSetpoint"].as_f64().unwrap(),
        STATUS,
    );
    expected["platform"] = json!("climate");
    assert_eq!(
        rig.broker
            .retained_json(&format!(
                "homeassistant/device/danfoss_link_{in_zone_slug}/config"
            ))
            .unwrap()["components"][format!("danfoss_{in_zone_slug}")],
        expected
    );
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn live_an_active_mode_shows_its_name_and_its_end_as_a_timestamp() {
    let rig = HouseRig::new(false, live_extra()).await;
    let end = local(18, "18:00:00");
    rig.house(|h| {
        *mode(h, "Vacation") = json!({"type": "Vacation", "state": "Active",
            "startTime": local(0, "16:00:00"), "endTime": end});
        *mode(h, "Pause") = json!({"type": "Pause", "state": "Planned",
            "endTime": local(21, "08:00:00")});
        h.status["currentState"] = json!("Vacation");
    });
    rig.pass(secs(61)).await;
    assert_eq!(
        rig.retained("danfoss/_system/house_mode").as_deref(),
        Some("vacation, pause planned")
    );
    assert_eq!(
        rig.retained("danfoss/_system/house_mode_end"),
        Some(real(&end))
    );
    assert_eq!(
        rig.retained("danfoss/_system/online/mode_end").as_deref(),
        Some("online")
    );
    assert_eq!(
        rig.retained("danfoss/_system/house_state").as_deref(),
        Some("vacation")
    );
    // Back to nothing: the end is unavailable again.
    rig.house(|h| {
        *mode(h, "Vacation") = json!({"type": "Vacation", "state": "Inactive"});
        *mode(h, "Pause") = json!({"type": "Pause", "state": "Inactive"});
    });
    rig.pass(secs(61)).await;
    assert_eq!(
        rig.retained("danfoss/_system/house_mode").as_deref(),
        Some("none")
    );
    assert_eq!(
        rig.retained("danfoss/_system/online/mode_end").as_deref(),
        Some("offline")
    );
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn live_the_battery_the_problem_and_the_filter_follow_the_alarms() {
    let (house, _) = survey();
    let bath = slug(battery_alarm(&house)["room"].as_str().unwrap());
    let (a, b) = (room_name(0), room_name(6));
    let rig = HouseRig::new(false, live_extra()).await;
    rig.pass(secs(5)).await;
    // The filter is replaced and the battery changed: no alarms left.
    rig.house(|h| h.alarms.clear());
    rig.pass(secs(61)).await;
    assert_eq!(
        rig.retained("danfoss/_system/alarm_count").as_deref(),
        Some("0")
    );
    assert_eq!(
        rig.retained("danfoss/_system/heating_problem").as_deref(),
        Some("OFF")
    );
    assert_eq!(
        rig.retained("danfoss/_system/ventilation_filter")
            .as_deref(),
        Some("OFF")
    );
    assert_eq!(
        rig.retained(&format!("danfoss/{bath}/battery")).as_deref(),
        Some("OFF")
    );
    // A notice alone is not a heating problem; a warning in a room is, and it is not the
    // filter. A battery alarm in one room shows in that room only.
    rig.house(|h| {
        h.alarms.push(
            json!({"id": 301, "createdDate": local(0, "18:00:00"), "isRead": false,
            "level": "Notice", "node": "RS-013", "room": a,
            "titleTextId": "IDS_UA1_ALERTVIEWER_BATTERY_LOW_ALERT"}),
        );
    });
    rig.pass(secs(61)).await;
    assert_eq!(
        rig.retained("danfoss/_system/heating_problem").as_deref(),
        Some("OFF")
    );
    assert_eq!(
        rig.retained(&format!("danfoss/{}/battery", slug(&a)))
            .as_deref(),
        Some("ON")
    );
    assert_eq!(
        rig.retained(&format!("danfoss/{bath}/battery")).as_deref(),
        Some("OFF")
    );
    rig.house(|h| {
        h.alarms.push(
            json!({"id": 302, "createdDate": local(0, "18:05:00"), "isRead": false,
            "level": "Warning", "node": "RS-001", "room": b,
            "titleTextId": "IDS_UA1_ALERTVIEWER_NODE_DEAD_ALERT"}),
        );
    });
    rig.pass(secs(61)).await;
    assert_eq!(
        rig.retained("danfoss/_system/heating_problem").as_deref(),
        Some("ON")
    );
    assert_eq!(
        rig.retained("danfoss/_system/ventilation_filter")
            .as_deref(),
        Some("OFF")
    );
    assert_eq!(
        rig.retained("danfoss/_system/alarm_count").as_deref(),
        Some("2")
    );
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn live_everything_goes_unavailable_after_the_limit_and_comes_back() {
    let room = slug(&room_name(0));
    let rig = HouseRig::new(false, live_extra()).await;
    rig.pass(secs(5)).await;
    let reads = [
        "info", "firmware", "clock", "status", "outdoor", "modes", "alarms", "zone",
    ];
    let online = |read: &str| rig.retained(&format!("danfoss/_system/online/{read}"));
    for read in reads {
        assert_eq!(online(read).as_deref(), Some("online"), "{read}");
    }
    // The controller goes away. Within the limit nothing changes; after ten minutes what
    // is read every poll is unavailable; what is read once an hour stays for three hours.
    rig.script.fail(Some(Fail::Peer));
    rig.pass(secs(8 * 60)).await;
    assert_eq!(online("alarms").as_deref(), Some("online"));
    rig.pass(secs(4 * 60)).await;
    for read in reads {
        let expected = if read == "zone" { "online" } else { "offline" };
        assert_eq!(
            online(read).as_deref(),
            Some(expected),
            "{read} after 12 minutes"
        );
    }
    // The per-room diagnostics follow the room's own availability.
    assert_eq!(
        rig.retained(&format!("danfoss/{room}/available"))
            .as_deref(),
        Some("offline")
    );
    rig.pass(secs(3 * 3600)).await;
    assert_eq!(
        online("zone").as_deref(),
        Some("offline"),
        "after three hours"
    );
    // The values are still the last ones (retained); only the availability tells.
    assert_eq!(
        rig.retained("danfoss/_system/house_state").as_deref(),
        Some("at home")
    );
    // It comes back: everything is online again after the next polls.
    rig.script.fail(None);
    rig.pass(secs(5 * 60)).await;
    for read in reads {
        assert_eq!(
            online(read).as_deref(),
            Some("online"),
            "{read} after it came back"
        );
    }
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn live_a_stopped_bridge_makes_every_new_entity_unavailable() {
    let rig = HouseRig::new(false, live_extra()).await;
    rig.pass(secs(5)).await;
    // The wrong controller halts the bridge for good.
    rig.script.fail(Some(Fail::Wrong));
    rig.pass(secs(2 * 60)).await;
    assert!(rig.bridge.snapshot().halted.is_some());
    for read in ["info", "status", "modes", "alarms", "zone"] {
        assert_eq!(
            rig.retained(&format!("danfoss/_system/online/{read}"))
                .as_deref(),
            Some("offline"),
            "{read}"
        );
    }
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn live_everything_is_published_again_after_the_broker_forgot_it() {
    let (house, _) = survey();
    let bath = slug(battery_alarm(&house)["room"].as_str().unwrap());
    let room = slug(&room_name(0));
    let rig = HouseRig::new(false, live_extra()).await;
    rig.pass(secs(5)).await;
    let topics = [
        "homeassistant/device/danfoss_link_controller/config".to_owned(),
        format!("homeassistant/device/danfoss_link_{bath}/config"),
        format!("homeassistant/device/danfoss_link_{room}/config"),
        "danfoss/_system/house_state".to_owned(),
        "danfoss/_system/alarm_count".to_owned(),
        "danfoss/_system/alarm_attributes".to_owned(),
        "danfoss/_system/online/alarms".to_owned(),
        format!("danfoss/{bath}/battery"),
        format!("danfoss/{room}/away"),
    ];
    let before: Vec<Option<Vec<u8>>> = topics
        .iter()
        .map(|t| rig.broker.retained(t).map(|m| m.payload))
        .collect();
    assert!(before.iter().all(Option::is_some), "{before:?}");
    // The broker restarts and has forgotten everything it kept.
    rig.broker.forget_retained();
    rig.broker.drop_connection();
    rig.pass(secs(60)).await;
    let after: Vec<Option<Vec<u8>>> = topics
        .iter()
        .map(|t| rig.broker.retained(t).map(|m| m.payload))
        .collect();
    assert_eq!(before, after);
    // And the bridge did not mistake its own messages for another publisher.
    assert_eq!(rig.log_count(&["STANDING BACK"]), 0);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn read_only_with_mqtt_publishes_the_house_all_the_same() {
    let rig = HouseRig::new(true, live_extra()).await;
    rig.pass(secs(15 * 60)).await;
    assert!(rig.bridge.house().complete, "it reads all the same");
    assert!(discovered(&rig.broker, "sensor", "danfoss_house_state").is_some());
    assert!(discovered(&rig.broker, "switch", "danfoss_ventilation_boost").is_some());
    assert_eq!(
        rig.retained("danfoss/_system/house_state").as_deref(),
        Some("at home")
    );
    assert_eq!(
        rig.retained("danfoss/_system/online/alarms").as_deref(),
        Some("online")
    );
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_source_that_reads_only_the_rooms_has_no_picture_and_no_new_entity() {
    let rig = Rig::new(false).await;
    rig.pass(secs(5 * 60)).await;
    let bridge = &rig.bridge;
    assert!(bridge.house().is_empty());
    assert_eq!(bridge.stats().extras_ok, 0);
    let new: Vec<String> = rig
        .broker()
        .all_retained()
        .into_iter()
        .map(|m| m.topic)
        .filter(|t| t.contains("_system"))
        .collect();
    // Only the two sensors of the bridge's own (Last command, Last read) are there: they
    // need no read of the house.
    assert_eq!(
        new,
        [
            "danfoss/_system/last_command",
            "danfoss/_system/last_command_attributes",
            "danfoss/_system/last_read",
        ]
    );
    let entities: Vec<(String, String)> = all_discovered(rig.broker())
        .into_iter()
        .filter(|(_, _, config)| config["platform"] != "climate")
        .map(|(device, id, _)| (device, id))
        .collect();
    assert_eq!(
        entities,
        [
            (
                "danfoss_link_controller".into(),
                "danfoss_last_command".into()
            ),
            ("danfoss_link_controller".into(), "danfoss_last_read".into()),
        ]
    );
    rig.shut_down().await;
}

// ---- The room path, the log of a normal day, the modes ----

/// A pause that ran for ten minutes today on the controller's clock.
fn pause_json() -> Value {
    json!({"type": "Pause", "state": "Active",
        "startTime": local(0, "18:43:21"), "endTime": local(0, "18:53:00")})
}

/// The rooms as the controller shows them during a pause: target 6, `Fixed`, `Pause`.
fn paused_rooms(rig: &HouseRig) {
    let ids: Vec<i64> = rig
        .script
        .with(|s| s.rooms.iter().map(|r| r["id"].as_i64().unwrap()).collect());
    for id in ids {
        rig.script.room(id, |room| {
            room["setpoint"]["temperature"] = json!(6.0);
            room["setpoint"]["type"] = json!("Fixed");
            room["mode"] = json!("Pause");
            room["state"] = json!("Pause");
        });
    }
}

#[tokio::test(start_paused = true)]
async fn a_pause_is_one_line_when_it_starts_and_one_when_it_ends_in_real_time() {
    let rig = HouseRig::new(true, quick_rounds()).await;
    let saved = rig.script.with(|s| s.rooms.clone());
    let new = after(&rig, |r| {
        r.house(|h| *mode(h, "Pause") = pause_json());
        paused_rooms(r);
    })
    .await;
    // Every room went to 6 degrees and the mode changed: one line.
    let pause = pause_json();
    one_line(
        &new,
        &[
            "the house mode pause changed from inactive to active".to_owned(),
            format!("(until {})", real(pause["endTime"].as_str().unwrap())),
            format!(
                "it became active at {}",
                real(pause["startTime"].as_str().unwrap())
            ),
            format!(
                "real time, corrected from the controller's clock (it is {})",
                fast_text(FAST)
            ),
        ],
    );
    let new = after(&rig, |r| {
        r.house(|h| *mode(h, "Pause") = json!({"type": "Pause", "state": "Inactive"}));
        r.script.with(|s| s.rooms.clone_from(&saved));
    })
    .await;
    one_line(
        &new,
        &["the house mode pause changed from active to inactive; it ended"],
    );
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_vacation_that_is_only_planned_is_one_line_though_every_room_says_vacation() {
    let rig = HouseRig::new(true, quick_rounds()).await;
    let ids: Vec<i64> = survey()
        .1
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    let (start, end) = (local(37, "08:10:00"), local(38, "08:10:00"));
    let new = after(&rig, |r| {
        r.house(|h| {
            *mode(h, "Vacation") = json!({"type": "Vacation", "state": "Planned",
                "startTime": start, "endTime": end});
        });
        for id in &ids {
            r.script.room(*id, |room| room["state"] = json!("Vacation"));
        }
    })
    .await;
    one_line(
        &new,
        &[
            "inactive to planned".to_owned(),
            format!("(from {} until {})", real(&start), real(&end)),
            "corrected".to_owned(),
        ],
    );
    let new = after(&rig, |r| {
        r.house(|h| *mode(h, "Vacation") = json!({"type": "Vacation", "state": "Inactive"}));
        for id in &ids {
            r.script.room(*id, |room| room["state"] = json!("Normal"));
        }
    })
    .await;
    one_line(&new, &["from planned to inactive", "cancelled"]);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_mode_that_is_gone_at_the_next_poll_still_gives_a_start_and_an_end_once_each() {
    let rig = HouseRig::new(true, quick_rounds()).await;
    let before = rig.lines().len();
    rig.house(|h| *mode(h, "Pause") = pause_json());
    rig.pass(secs(61)).await;
    rig.house(|h| *mode(h, "Pause") = json!({"type": "Pause", "state": "Inactive"}));
    rig.pass(secs(11 * 60)).await;
    let new = rig.lines().split_off(before);
    assert_eq!(
        new.iter().filter(|l| has(l, &["it became active"])).count(),
        1,
        "{new:#?}"
    );
    assert_eq!(
        new.iter().filter(|l| has(l, &["it ended"])).count(),
        1,
        "{new:#?}"
    );
    assert_eq!(new.len(), 2, "{new:#?}");
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_schedule_period_starting_says_nothing_and_a_zone_on_manual_is_one_line() {
    let (zone_rooms, _) = zone_and_other_rooms();
    let rig = HouseRig::new(true, quick_rounds()).await;
    // The rooms of the zone go to their next target together: the climate entities show it,
    // the log does not.
    let new = after(&rig, |r| {
        for id in &zone_rooms {
            r.script
                .room(*id, |room| room["setpoint"]["temperature"] = json!(21.5));
        }
    })
    .await;
    assert!(new.is_empty(), "{new:#?}");
    let first = slug(&room_name(zone_rooms[0]));
    assert_eq!(
        rig.retained(&format!("danfoss/{first}/target")).as_deref(),
        Some("21.5")
    );
    // The zone switched to manual, with its rooms: one line, the zone's.
    let new = after(&rig, |r| {
        r.house(|h| h.zones[0]["regulationType"] = json!("Manual"));
        for id in &zone_rooms {
            r.script
                .room(*id, |room| room["regulation"]["type"] = json!("Manual"));
        }
    })
    .await;
    one_line(
        &new,
        &["the living zone changed mode at the controller from schedule to manual"],
    );
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn the_quiet_things_stay_quiet_alarm_order_outdoor_uptime_and_a_jittering_clock() {
    let (house, _) = survey();
    let outdoor = house.status["outdoorTemperature"].as_f64().unwrap();
    let rig = HouseRig::new(true, quick_rounds()).await;
    let before = rig.lines().len();
    rig.house(|h| h.alarms.reverse());
    rig.pass(secs(11 * 60)).await;
    for (i, seconds) in [3, -2, 2, -3, 1].into_iter().enumerate() {
        rig.house(|h| {
            h.status["outdoorTemperature"] = json!(outdoor - i as f64);
            h.info["uptime"] = json!(format!("1.19:{:02}:21", 50 + i));
            h.info["systemTime"] = json!(clock_plus(seconds + 3));
        });
        rig.pass(secs(61)).await;
    }
    let new = rig.lines().split_off(before);
    assert!(new.is_empty(), "{new:#?}");
    // A clock that drifts around the minute it is compared by: said once, not at every poll.
    let new = after(&rig, |r| {
        r.house(|h| h.info["systemTime"] = json!(clock_plus(59)));
    })
    .await;
    assert!(
        new.is_empty(),
        "59 s from the last said is not news: {new:#?}"
    );
    let new = after(&rig, |r| {
        r.house(|h| h.info["systemTime"] = json!(clock_plus(65)));
    })
    .await;
    assert_eq!(new.len(), 1, "{new:#?}");
    for second in [63, 65, 64, 66] {
        let new = after(&rig, |r| {
            r.house(|h| h.info["systemTime"] = json!(clock_plus(second)));
        })
        .await;
        assert!(new.is_empty(), "{new:#?}");
    }
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn the_time_of_a_mode_does_not_wobble_with_the_measure_of_the_clock() {
    let rig = HouseRig::new(true, ExtraConfig::default()).await;
    rig.house(|h| *mode(h, "Pause") = pause_json());
    rig.pass(secs(61)).await;
    let end = |rig: &HouseRig| {
        rig.bridge
            .house()
            .modes
            .as_ref()
            .and_then(|m| m.value.iter().find(|m| m.is_active()).and_then(|m| m.end))
    };
    let first = end(&rig);
    assert!(first.is_some());
    for seconds in [3, 1, 2, 0, 3] {
        rig.house(|h| h.info["systemTime"] = json!(clock_plus(seconds)));
        rig.pass(secs(61)).await;
        assert_eq!(
            end(&rig),
            first,
            "an end that moves by a second at every poll"
        );
    }
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn an_alarm_list_with_an_item_that_cannot_be_read_does_not_call_the_others_gone() {
    let (house, _) = survey();
    let rig = HouseRig::new(true, quick_rounds()).await;
    let keep = battery_alarm(&house);
    let new = after(&rig, |r| {
        r.house(|h| h.alarms = vec![keep.clone(), json!({"id": "x", "somethingNew": true})]);
    })
    .await;
    // Said once that one cannot be read; nothing about alarms that went.
    one_line(&new, &["could not be read"]);
    let new = after(&rig, |r| r.house(|h| h.alarms.truncate(1))).await;
    one_line(
        &new,
        &[alarm_line(&filter_alarm(&house)), "is gone".to_owned()],
    );
    rig.shut_down().await;
}

// ---- The room path under failure of the extras ----

#[tokio::test(start_paused = true)]
async fn a_read_that_never_answers_is_given_up_and_the_next_rooms_read_is_on_time() {
    let rig = HouseRig::new(true, ExtraConfig::default()).await;
    rig.fail(Extra::Modes, Some(Failure::Hang));
    let reads = rig.script.reads();
    rig.pass(secs(10 * 60)).await;
    // The rooms were read at every poll: a minute apart, whatever the hung read did.
    assert!(
        rig.script.reads() - reads >= 9,
        "{}",
        rig.script.reads() - reads
    );
    let reads_at: Vec<Instant> = rig.script.with(|s| s.reads.clone());
    for pair in reads_at.windows(2) {
        assert!(pair[1] - pair[0] <= secs(61), "{:?}", pair[1] - pair[0]);
    }
    // Said once as a time-out; no failure, no gate and no staleness for the room path.
    assert_eq!(rig.log_count(&["reading the modes failed", "timeout"]), 1);
    assert_eq!(rig.bridge.stats().polls_failed_total(), 0);
    let snapshot = rig.bridge.snapshot();
    assert!(snapshot.failing.is_none());
    assert!(Instant::now() - snapshot.read_at.unwrap() < secs(61));
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_read_that_ends_the_connection_every_poll_is_left_alone_for_an_hour_after_ten_tries() {
    let rig = HouseRig::new(true, ExtraConfig::default()).await;
    rig.fail(Extra::Alarms, Some(Failure::Dropped));
    rig.pass(secs(20 * 60)).await;
    let asked = |rig: &HouseRig| {
        rig.calls()
            .iter()
            .filter(|(_, e)| *e == Extra::Alarms)
            .count()
    };
    // The first read of the alarms worked (before it was made to fail), then ten that
    // each ended the connection, then none.
    assert_eq!(asked(&rig), 1 + 10);
    assert_eq!(rig.log_count(&["reading the alarms failed"]), 1);
    assert_eq!(rig.log_count(&["not asked again for an hour"]), 1);
    // An hour on it is asked once more; ending the connection again it is left alone again.
    rig.pass(secs(55 * 60)).await;
    assert_eq!(asked(&rig), 1 + 11);
    assert_eq!(rig.log_count(&["not asked again for an hour"]), 2);
    // The rooms were never touched by any of it.
    assert_eq!(rig.bridge.stats().polls_failed_total(), 0);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn several_reads_ending_the_same_connection_are_one_line_not_one_each() {
    let rig = HouseRig::new(true, ExtraConfig::default()).await;
    // One broken connection ends whichever read is asked first; the next poll asks another
    // (the failed one goes last), which ends it again: one outage, one line.
    for what in [Extra::Info, Extra::Status, Extra::Modes] {
        rig.fail(what, Some(Failure::Dropped));
    }
    rig.pass(secs(5 * 60)).await;
    let said = rig.log_lines(&["failed (connection lost)"]);
    assert_eq!(said.len(), 1, "{said:#?}");
    rig.shut_down().await;
}

// ---- Live ----

#[tokio::test(start_paused = true)]
async fn live_the_changes_that_matter_are_in_the_log_and_the_house_state_is_not() {
    let (house, _) = survey();
    let rig = HouseRig::new(false, live_extra()).await;
    assert_eq!(rig.log_count(&["house summary (the first complete"]), 1);
    let new = after(&rig, |r| {
        r.house(|h| h.status["currentState"] = json!("Away"));
    })
    .await;
    assert!(
        new.is_empty(),
        "the house state follows the schedule: {new:?}"
    );
    let new = after(&rig, |r| r.house(|h| *mode(h, "Pause") = pause_json())).await;
    one_line(
        &new,
        &["the house mode pause changed from inactive to active"],
    );
    // (The zones are read once an hour.)
    let before = rig.lines().len();
    let moved = later(
        house.zones[0]["schedule"]["monday"][0]["endTimeFromMidnight"]
            .as_str()
            .unwrap(),
    );
    rig.house(|h| {
        h.zones[0]["schedule"]["monday"][0]["endTimeFromMidnight"] = json!(moved);
        h.zones[0]["schedule"]["monday"][1]["startTimeFromMidnight"] = json!(moved);
    });
    rig.pass(secs(65 * 60)).await;
    let new = rig.lines().split_off(before);
    assert!(
        new.iter().any(|l| has(
            l,
            &["the schedule of the living zone changed at the controller on monday"]
        )),
        "{new:?}"
    );
    rig.shut_down().await;
}

#[test]
fn a_target_is_refused_in_a_room_held_at_the_pause_temperature() {
    use crate::live::{Verdict, judge};
    let mut json = room_json(0, "Living room", Some(20.0), 6.0, 6.0, 35.0);
    let room: Room = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(judge("21.5", &room), Verdict::Write(21.5));
    json["setpoint"]["type"] = json!("Fixed");
    let room: Room = serde_json::from_value(json).unwrap();
    match judge("21.5", &room) {
        Verdict::Refuse(why) => assert!(why.contains("the house is paused"), "{why}"),
        other => panic!("{other:?}"),
    }
}

// ---- What the other synthetic fixtures show ----

#[tokio::test(start_paused = true)]
async fn a_zone_switched_to_manual_is_one_line_and_so_is_the_way_back() {
    let rig = HouseRig::new(true, quick_rounds()).await;
    let saved_rooms = rig.script.with(|s| s.rooms.clone());
    let saved_house = rig.data.lock().unwrap().house.clone();
    // What the controller shows: the zone on Manual, every zone room on its manual
    // temperature, the house state Manual and a status with no schedule keys at all.
    let new = after(&rig, |r| {
        r.house(|h| {
            h.status = fixture_b("zone-manual-api-system-status.json");
            h.zones[0] = fixture_b("zone-manual-api-zones-living.json");
        });
        r.script.with(|s| {
            s.rooms = fixture_b("zone-manual-api-rooms.json")
                .as_array()
                .unwrap()
                .iter()
                .map(|room| {
                    // The list has no schedules; the rooms of the script keep theirs.
                    let mut room = room.clone();
                    let old = saved_rooms.iter().find(|o| o["id"] == room["id"]).unwrap();
                    room["schedule"] = old["schedule"].clone();
                    room
                })
                .collect();
        });
    })
    .await;
    one_line(
        &new,
        &["changed mode at the controller from schedule to manual"],
    );
    // No read failed because the status has no schedule.
    assert_eq!(rig.log_count(&["failed"]), 0);
    assert_eq!(rig.bridge.stats().extras_failed_total(), 0);
    let new = after(&rig, |r| {
        r.house(|h| *h = saved_house.clone());
        r.script.with(|s| s.rooms.clone_from(&saved_rooms));
    })
    .await;
    assert!(new.len() <= 2, "{new:#?}");
    assert!(
        new.iter().filter(|l| has(l, &["changed mode"])).count() <= 1,
        "{new:#?}"
    );
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn boost_is_one_line_each_way_and_says_it_is_the_ventilation() {
    let rig = HouseRig::new(true, quick_rounds()).await;
    let new = after(&rig, |r| {
        r.house(|h| {
            h.modes = fixture_b("boost-active-api-modes.json")
                .as_array()
                .unwrap()
                .clone();
            h.status["currentState"] = json!("AtHome, Boost");
        });
    })
    .await;
    one_line(
        &new,
        &[
            "boost (the ventilation unit's)",
            "inactive to active",
            "no room's heating changes",
        ],
    );
    assert_eq!(rig.bridge.house().boost_on(), Some(true));
    // The house state is still at home (boost is a second part of it); nothing more is said.
    let new = after(&rig, |r| {
        r.house(|h| {
            *mode(h, "Boost") = json!({"type": "Boost", "state": "Inactive"});
            h.status["currentState"] = json!("AtHome");
        });
    })
    .await;
    one_line(&new, &["boost", "it ended"]);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn the_lowest_allowed_target_rising_in_every_room_is_no_line_and_moves_the_limits() {
    let (_, rooms) = survey();
    let rig = HouseRig::new(true, quick_rounds()).await;
    let new = after(&rig, |r| {
        for room in &rooms {
            let id = room["id"].as_i64().unwrap();
            r.script.room(id, |room| room["minSetpoint"] = json!(6.5));
        }
    })
    .await;
    assert!(new.is_empty(), "{new:#?}");
    for room in &rooms {
        let object = format!("danfoss_{}", slug(room["name"].as_str().unwrap()));
        let climate = discovered(&rig.broker, "climate", &object).unwrap();
        assert_eq!(climate["min_temp"], json!(6.5), "{object}");
    }
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn live_the_house_state_sensor_says_manual_vacation_and_at_home_boost() {
    let rig = HouseRig::new(false, live_extra()).await;
    rig.house(|h| h.status["currentState"] = json!("Manual"));
    rig.pass(secs(61)).await;
    assert_eq!(
        rig.retained("danfoss/_system/house_state").as_deref(),
        Some("manual")
    );
    rig.house(|h| {
        h.status = fixture_b("vacation-open-api-system-status.json");
        h.modes = fixture_b("vacation-open-api-modes.json")
            .as_array()
            .unwrap()
            .clone();
    });
    rig.pass(secs(61)).await;
    assert_eq!(
        rig.retained("danfoss/_system/house_state").as_deref(),
        Some("vacation")
    );
    assert_eq!(rig.bridge.house().on_vacation(), Some(true));
    rig.house(|h| {
        h.modes = fixture_b("boost-active-api-modes.json")
            .as_array()
            .unwrap()
            .clone();
        h.status["currentState"] = json!("AtHome, Boost");
    });
    rig.pass(secs(61)).await;
    assert_eq!(
        rig.retained("danfoss/_system/house_state").as_deref(),
        Some("at home, boost")
    );
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn live_a_vacation_shows_its_start_and_its_end_in_real_time() {
    let rig = HouseRig::new(false, live_extra()).await;
    let sys = |name: &str| format!("danfoss/_system/{name}");
    let online = |read: &str| format!("danfoss/_system/online/{read}");
    // Planned: both times, the controller's clock (fast, in its own zone) taken off.
    let (start, end) = (local(11, "08:00:00"), local(18, "18:00:00"));
    rig.house(|h| {
        *mode(h, "Vacation") = json!({"type": "Vacation", "state": "Planned",
            "startTime": start, "endTime": end});
    });
    rig.pass(secs(61)).await;
    assert_eq!(rig.retained(&sys("vacation_starts")), Some(real(&start)));
    assert_eq!(rig.retained(&sys("vacation_ends")), Some(real(&end)));
    assert_eq!(
        rig.retained(&online("vacation_start")).as_deref(),
        Some("online")
    );
    assert_eq!(
        rig.retained(&online("vacation_end")).as_deref(),
        Some("online")
    );
    // Active with an end.
    rig.house(|h| mode(h, "Vacation")["state"] = json!("Active"));
    rig.pass(secs(61)).await;
    assert_eq!(rig.retained(&sys("vacation_ends")), Some(real(&end)));
    // Active with no end (the controller gave only a start, or its "no end"): the start
    // stays, the end is not available.
    let started = local(0, "19:15:51");
    for open in [
        json!({"type": "Vacation", "state": "Active", "startTime": started}),
        json!({"type": "Vacation", "state": "Active", "startTime": started,
            "endTime": "2099-12-31T23:59:59"}),
    ] {
        rig.house(|h| *mode(h, "Vacation") = open.clone());
        rig.pass(secs(61)).await;
        assert_eq!(rig.retained(&sys("vacation_starts")), Some(real(&started)));
        assert_eq!(
            rig.retained(&online("vacation_start")).as_deref(),
            Some("online")
        );
        assert_eq!(
            rig.retained(&online("vacation_end")).as_deref(),
            Some("offline")
        );
    }
    // None: both unavailable.
    rig.house(|h| *mode(h, "Vacation") = json!({"type": "Vacation", "state": "Inactive"}));
    rig.pass(secs(61)).await;
    assert_eq!(
        rig.retained(&online("vacation_start")).as_deref(),
        Some("offline")
    );
    assert_eq!(
        rig.retained(&online("vacation_end")).as_deref(),
        Some("offline")
    );
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn live_the_end_of_a_boost_is_shown_whoever_started_it_and_never_guessed() {
    let sys = |name: &str| format!("danfoss/_system/{name}");
    let online = |read: &str| format!("danfoss/_system/online/{read}");
    // Already active at the first reading, with an end (as a boost started through the
    // controller has): shown, in real time.
    let rig = HouseRig::new(false, live_extra()).await;
    let end = local(0, "18:00:00");
    rig.house(|h| {
        *mode(h, "Boost") = json!({"type": "Boost", "state": "Active",
            "startTime": local(0, "16:00:00"), "endTime": end});
    });
    rig.pass(secs(61)).await;
    assert_eq!(
        rig.retained(&sys("ventilation_boost")).as_deref(),
        Some("ON")
    );
    assert_eq!(
        rig.retained(&sys("ventilation_boost_end")),
        Some(real(&end))
    );
    // It ends; one starts between two polls, at the unit, and the controller gives no end:
    // the switch is on, the end is unavailable, and one line says so.
    rig.house(|h| *mode(h, "Boost") = json!({"type": "Boost", "state": "Inactive"}));
    rig.pass(secs(61)).await;
    assert_eq!(
        rig.retained(&online("boost_end")).as_deref(),
        Some("offline")
    );
    rig.house(|h| {
        *mode(h, "Boost") = json!({"type": "Boost", "state": "Active",
            "startTime": local(0, "16:20:00")});
    });
    rig.pass(secs(61)).await;
    assert_eq!(
        rig.retained(&sys("ventilation_boost")).as_deref(),
        Some("ON")
    );
    assert_eq!(
        rig.retained(&online("boost_end")).as_deref(),
        Some("offline")
    );
    assert_eq!(
        rig.log_count(&["ventilation boost is on and the controller gives it no end"]),
        1
    );
    // The "no end" value of the controller is no end either.
    rig.house(|h| mode(h, "Boost")["endTime"] = json!("2099-12-31T23:59:59"));
    rig.pass(secs(61)).await;
    assert_eq!(
        rig.retained(&online("boost_end")).as_deref(),
        Some("offline")
    );
    rig.shut_down().await;
}

// ---- The real client against the stand-in controller (real time) ----

mod grid {
    use std::future::Future;

    use danfoss_link::pairing::{PairingOptions, pair};
    use danfoss_link::testing::{FakeGrid, GridConfig};
    use danfoss_link::{ClientOptions, Credentials, RelayOptions, Timeouts};

    use super::*;

    async fn limited<T>(body: impl Future<Output = T>) -> T {
        tokio::time::timeout(secs(120), body)
            .await
            .expect("the test took more than 120 seconds: something hangs")
    }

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

    struct World {
        grid: FakeGrid,
        bridge: Bridge,
        log: Log,
        serving: Option<Serving>,
        broker: FakeBroker,
        _guard: tracing::subscriber::DefaultGuard,
    }

    impl World {
        /// The surveyed house, a read-only real client and the MQTT side on a fake broker.
        async fn new() -> Self {
            let (log, guard) = capture();
            let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
            grid.seed_from_survey(&House::survey_dir()).unwrap();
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
                read_only: true,
                ..ClientOptions::default()
            };
            let source = ClientSource::new(credentials, options)
                .with_extras()
                .with_wall_clock(real_now);
            let poll = timing.poll;
            let bridge = Bridge::start_with(
                Box::new(source),
                Config {
                    read_only: true,
                    timing,
                },
                ExtraConfig::default(),
            );
            let broker = FakeBroker::new();
            let serving = Serving::start(&bridge, test_settings(true, poll), &broker);
            Self {
                grid,
                bridge,
                log,
                serving: Some(serving),
                broker,
                _guard: guard,
            }
        }

        async fn eventually(&self, what: &str, condition: impl Fn(&Self) -> bool) {
            for _ in 0..1200 {
                if condition(self) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("never: {what}");
        }

        async fn shut_down(mut self) {
            let serving = self.serving.take().unwrap();
            serving.stop().await.expect("a clean stop");
        }
    }

    #[tokio::test]
    async fn the_real_client_reads_everything_with_gets_only_and_five_or_six_requests_a_poll() {
        limited(async {
            let (house, rooms) = survey();
            let world = World::new().await;
            world
                .eventually("the first complete picture", |w| w.bridge.house().complete)
                .await;
            world
                .eventually("the block", |w| {
                    w.log.count(&["house summary (the first complete"]) == 1
                })
                .await;
            let requests = world.grid.requests();
            // A read-only client: the stand-in saw nothing but bodiless GETs.
            assert!(
                requests
                    .iter()
                    .all(|r| r.method == "GET" && r.content.is_none()),
                "{requests:?}"
            );
            assert!(world.grid.writes().is_empty());
            // Every poll starts with the rooms; count what follows each.
            let mut polls: Vec<Vec<String>> = Vec::new();
            for r in &requests {
                if r.uri == "/api/rooms" {
                    polls.push(Vec::new());
                }
                polls
                    .last_mut()
                    .expect("the rooms come first")
                    .push(r.uri.clone());
            }
            let round = 2 + rooms.len();
            assert!(polls.len() >= round, "{}", polls.len());
            // (The last one may be a poll that is still going on.)
            for poll in &polls[..polls.len() - 1] {
                assert!((5..=6).contains(&poll.len()), "{poll:?}");
                assert_eq!(
                    poll[..5],
                    [
                        "/api/rooms",
                        "/api/system/info",
                        "/api/system/status",
                        "/api/modes",
                        "/api/alarms"
                    ],
                    "{poll:?}"
                );
            }
            assert!(polls.last().unwrap().len() <= 6);
            // The slow ones, one a poll, in this order.
            let slow: Vec<&String> = polls.iter().filter_map(|p| p.get(5)).collect();
            assert_eq!(slow[0], "/api/zones");
            assert_eq!(slow[1], "/api/settings/temperature");
            let id = |i: usize| rooms[i]["id"].as_i64().unwrap();
            assert_eq!(*slow[2], format!("/api/rooms/{}", id(0)));
            assert_eq!(
                *slow[round - 1],
                format!("/api/rooms/{}", id(rooms.len() - 1))
            );
            // The stand-in's house, read through the real client.
            let view = world.bridge.house();
            assert_eq!(
                view.outdoor_temperature(),
                house.status["outdoorTemperature"].as_f64()
            );
            assert_eq!(view.on_vacation(), Some(false));
            assert_eq!(view.low_battery_rooms().unwrap().len(), 1);
            assert_eq!(
                view.system
                    .as_ref()
                    .unwrap()
                    .value
                    .clock_offset
                    .unwrap()
                    .seconds(),
                FAST
            );
            let block = world.log.lines(&["house summary"]);
            assert!(
                block
                    .iter()
                    .any(|l| has(l, &[format!("{} alarm(s)", house.alarms.len())])),
                "{block:#?}"
            );
            assert!(
                block.iter().any(|l| has(l, &[fast_text(FAST)])),
                "{block:#?}"
            );
            assert!(
                block.iter().any(|l| has(
                    l,
                    &["every room of the living zone has the zone's schedule"]
                )),
                "{block:#?}"
            );
            world.shut_down().await;
        })
        .await;
    }

    #[tokio::test]
    async fn the_schedules_of_rooms_outside_the_zone_and_the_vacation_temperature_are_available() {
        limited(async {
            let world = World::new().await;
            world
                .eventually("the first complete picture", |w| w.bridge.house().complete)
                .await;
            let retained = |topic: &str| retained_text(&world.broker, topic);
            world
                .eventually("the schedules and the settings are online", |w| {
                    let online = |read: &str| {
                        retained_text(&w.broker, &format!("danfoss/_system/online/{read}"))
                            .as_deref()
                            == Some("online")
                    };
                    online("schedule_bathroom_1")
                        && online("schedule_bathroom_2")
                        && online("settings")
                })
                .await;
            // Both bathrooms are on Manual and in no zone: their schedules are shown all the
            // same.
            for room in ["bathroom_1", "bathroom_2"] {
                let text = discovered(&world.broker, "text", &format!("danfoss_{room}_monday"))
                    .expect("the Monday entity");
                assert_eq!(
                    text["availability"][1]["topic"],
                    format!("danfoss/_system/online/schedule_{room}")
                );
                let monday = retained(&format!("danfoss/{room}/schedule_monday"));
                assert!(monday.is_some_and(|m| !m.is_empty()), "{room}");
            }
            let number = discovered(&world.broker, "number", "danfoss_vacation_temperature")
                .expect("the vacation temperature");
            assert_eq!(
                number["availability"][1]["topic"],
                "danfoss/_system/online/settings"
            );
            assert_eq!(
                retained("danfoss/_system/vacation_temperature").as_deref(),
                Some("16")
            );
            world.shut_down().await;
        })
        .await;
    }

    #[tokio::test]
    async fn an_answer_with_500_and_a_dropped_connection_leave_the_rooms_alone_and_are_said_once() {
        limited(async {
            let (_, rooms) = survey();
            let world = World::new().await;
            world
                .eventually("polling", |w| {
                    w.bridge.snapshot().rooms.len() == rooms.len()
                        && w.bridge.house().system.is_some()
                })
                .await;
            world
                .grid
                .set_answer("/api/alarms", 500, json!({"errorMessages": ["broken"]}));
            world.grid.set_drop_answer("/api/modes");
            let polls = world.bridge.stats().polls_ok;
            world
                .eventually("six more polls", |w| w.bridge.stats().polls_ok >= polls + 6)
                .await;
            assert_eq!(world.log.count(&["reading the alarms failed"]), 1);
            assert_eq!(world.log.count(&["reading the modes failed"]), 1);
            // Still reading the rooms, no failure of the room path, no gate.
            let snapshot = world.bridge.snapshot();
            assert!(snapshot.failing.is_none());
            assert_eq!(world.bridge.stats().polls_failed_total(), 0);
            assert_eq!(snapshot.rooms.len(), rooms.len());
            // It heals.
            world.grid.set_answer("/api/alarms", 200, json!([]));
            world
                .eventually("the alarms can be read again", |w| {
                    w.log.count(&["the alarms can be read again"]) == 1
                })
                .await;
            world.shut_down().await;
        })
        .await;
    }

    #[tokio::test]
    async fn a_dropped_tunnel_in_the_middle_of_the_extras_costs_one_tunnel_and_one_line() {
        limited(async {
            let world = World::new().await;
            world
                .eventually("the first complete picture", |w| w.bridge.house().complete)
                .await;
            let before = world.grid.stats();
            let polls = world.bridge.stats().polls_ok;
            // The controller closes the tunnel without answering, on the next request (whichever
            // it is: the rooms or one of the extras); the client replaces it once.
            world.grid.set(|s| s.drop_tunnel_on_requests = 1);
            world
                .eventually("four more polls", |w| {
                    w.bridge.stats().polls_ok >= polls + 4
                })
                .await;
            let after = world.grid.stats();
            // One new tunnel for it, and no new connection to the relay: the control connection
            // was never lost, so the extras did not start any reconnecting of their own.
            assert_eq!(after.tunnels - before.tunnels, 1, "{before:?} {after:?}");
            assert_eq!(after.control_connections, before.control_connections);
            // The room path saw nothing, and the log says nothing about the extras.
            assert_eq!(world.bridge.stats().polls_failed_total(), 0);
            assert!(world.bridge.snapshot().failing.is_none());
            assert_eq!(world.log.count(&["reading the", "failed"]), 0);
            world.shut_down().await;
        })
        .await;
    }
}
