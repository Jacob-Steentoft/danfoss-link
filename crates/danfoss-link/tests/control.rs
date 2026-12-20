//! The writes (`danfoss_link::control`): the exact bodies, every validation rule, and every write
//! through TLS and the tunnel against the stand-in seeded from the synthetic survey fixture,
//! with read-back and undo. Nothing here leaves 127.0.0.1.
//!
//! The expected bodies are written out by hand from the reference integration's code (the
//! file:line in each case), not produced by the code under test.

use danfoss_link::control::{
    Applied, Context, Danger, Invalid, PlannedRequest, RegulationType, Snapshot, Verdict, Write,
};
use danfoss_link::model::{
    DayProblem, DaySchedule, Period, PeriodState, TimeSpan, Timestamp, WeekSchedule, Weekday,
};
use danfoss_link::pairing::{PairingOptions, pair};
use danfoss_link::testing::{FakeGrid, GridConfig, House};
use danfoss_link::{Client, ClientOptions, Credentials, Error, RelayOptions, Timeouts};
use serde_json::{Value, json};
use std::future::Future;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CODE: &str = "0012-3456-7890";

/// The moment of the fixture: 15:39:02 UTC, when the controller said 16:49:02+01:00
/// (10 min fast).
const REAL_NOW: i64 = 1_793_806_742;

async fn limited<T>(body: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(180), body)
        .await
        .expect("the test took more than 180 seconds: something hangs")
}

fn relay_for(grid: &FakeGrid) -> RelayOptions {
    RelayOptions {
        addrs: vec![grid.relay_addr()],
        timeouts: Timeouts {
            connect: Duration::from_secs(5),
            tls_handshake: Duration::from_secs(10),
            control_reply: Duration::from_secs(5),
            routing_step: Duration::from_secs(5),
            request: Duration::from_secs(10),
            ping_reply: Duration::from_secs(2),
        },
        ..RelayOptions::default()
    }
}

async fn credentials(grid: &FakeGrid) -> Credentials {
    pair(
        CODE,
        "Test App",
        &PairingOptions {
            relay: relay_for(grid),
        },
    )
    .await
    .expect("pairing works")
}

fn client_with(grid: &FakeGrid, creds: Credentials, read_only: bool) -> Client {
    Client::new(
        creds,
        ClientOptions {
            relay: relay_for(grid),
            read_only,
            ..ClientOptions::default()
        },
    )
}

async fn surveyed_grid() -> FakeGrid {
    let grid = FakeGrid::start(GridConfig {
        reusable_code: true,
        ..GridConfig::default()
    })
    .await
    .unwrap();
    grid.seed_from_survey(&House::survey_dir()).unwrap();
    grid
}

fn real_now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(REAL_NOW as u64)
}

fn fixture(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/synthetic/survey")
        .join(format!("{name}.json"));
    let file: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    file["body"].clone()
}

/// The fixture's house as a snapshot, taken at that moment.
fn snapshot() -> Snapshot {
    let mut s = Snapshot::empty(REAL_NOW);
    let list = |name: &str| fixture(name).as_array().unwrap().clone();
    s.info = Some(danfoss_link::model::SystemInfo::from_json(&fixture("api-system-info")).unwrap());
    s.rooms = (0..10)
        .map(|i| {
            danfoss_link::model::RoomDetail::from_json(&fixture(&format!("api-rooms-{i}"))).unwrap()
        })
        .collect();
    s.zones = list("api-zones")
        .iter()
        .map(|z| danfoss_link::model::Zone::from_json(z).unwrap())
        .collect();
    s.modes = list("api-modes")
        .iter()
        .map(|m| danfoss_link::model::HouseMode::from_json(m).unwrap())
        .collect();
    s.settings = Some(
        danfoss_link::model::TemperatureSettings::from_json(&fixture("api-settings-temperature"))
            .unwrap(),
    );
    s.alarms = list("api-alarms")
        .iter()
        .map(|a| danfoss_link::model::Alarm::from_json(a).unwrap())
        .collect();
    s
}

fn ctx() -> Context {
    Context::new(snapshot(), REAL_NOW)
}

fn utc(text: &str) -> i64 {
    Timestamp::parse(text).unwrap().unix_seconds()
}

fn t(s: &str) -> TimeSpan {
    TimeSpan::parse(s).unwrap()
}

fn plan(w: &Write) -> (String, String, Value) {
    let mut c = ctx();
    c.allow_open_ended_vacation = true;
    let p = w.request(&c).unwrap_or_else(|e| panic!("{w:?}: {e}"));
    (p.method.to_owned(), p.path, p.body)
}

fn period(a: &str, b: &str, s: PeriodState) -> Period {
    Period::new(t(a), t(b), s)
}

/// A week with the same day every day.
fn week_of(day: Vec<Period>) -> WeekSchedule {
    let d = DaySchedule::from_periods(day);
    WeekSchedule::from_days(std::array::from_fn(|_| d.clone()))
}

// ------------------------------------------------------------------------------ the bodies

#[test]
fn every_body_is_exactly_what_the_reference_sends() {
    // (write, method, path, body). Room 3 is in the living zone, room 4 is a manual bathroom.
    let day = vec![
        period("00:00:00", "07:30:00", PeriodState::Away),
        period("07:30:00", "1.00:00:00", PeriodState::AtHome),
    ];
    let one_day = json!([
        {"startTimeFromMidnight": "00:00:00", "endTimeFromMidnight": "07:30:00", "state": "Away"},
        {"startTimeFromMidnight": "07:30:00", "endTimeFromMidnight": "1.00:00:00", "state": "AtHome"},
    ]);
    let cases: Vec<(Write, &str, &str, Value)> = vec![
        // coordinator.py:307
        (
            Write::RoomTarget {
                room: 3,
                celsius: 21.5,
            },
            "PATCH",
            "/api/rooms/3",
            json!({"id": 3, "setpoint": {"temperature": 21.5}}),
        ),
        // number.py:96-99 -> coordinator.py:307 (section "regulation")
        (
            Write::RoomTemperatures {
                room: 3,
                at_home: Some(22.5),
                away: None,
                manual: None,
            },
            "PATCH",
            "/api/rooms/3",
            json!({"id": 3, "regulation": {"atHomeSetpoint": 22.5}}),
        ),
        (
            Write::RoomTemperatures {
                room: 3,
                at_home: None,
                away: Some(16.0),
                manual: Some(20.0),
            },
            "PATCH",
            "/api/rooms/3",
            json!({"id": 3, "regulation": {"awaySetpoint": 16.0, "manualSetpoint": 20.0}}),
        ),
        // entity.py:88-92
        (
            Write::RoomMode {
                room: 4,
                mode: RegulationType::Schedule,
            },
            "PATCH",
            "/api/rooms/4",
            json!({"id": 4, "regulation": {"type": "Schedule"}}),
        ),
        (
            Write::RoomMode {
                room: 8,
                mode: RegulationType::Manual,
            },
            "PATCH",
            "/api/rooms/8",
            json!({"id": 8, "regulation": {"type": "Manual"}}),
        ),
        // climate.py:129-131, coordinator.py:253, schedule.py:121-126
        (
            Write::RoomSchedule {
                room: 4,
                schedule: week_of(day.clone()),
                days: vec![Weekday::Saturday, Weekday::Monday],
            },
            "PATCH",
            "/api/rooms/4",
            json!({"id": 4, "schedule": {"monday": one_day, "saturday": one_day}}),
        ),
        // entity.py:81-85
        (
            Write::ZoneMode {
                mode: RegulationType::Manual,
            },
            "PATCH",
            "/api/zones/living",
            json!({"name": "Living", "regulationType": "Manual"}),
        ),
        // climate.py:125-127
        (
            Write::ZoneSchedule {
                schedule: week_of(day.clone()),
                days: vec![Weekday::Sunday],
            },
            "PATCH",
            "/api/zones/living",
            json!({"name": "Living", "schedule": {"sunday": one_day}}),
        ),
        // coordinator.py:377-382 (rooms sorted)
        (
            Write::HomeNow {
                rooms: vec![5, 0, 3, 3],
            },
            "PUT",
            "/api/modes/athome",
            json!({"type": "AtHome", "state": "Active", "rooms": [0, 3, 5]}),
        ),
        // coordinator.py:376
        (
            Write::HomeNowStop,
            "PUT",
            "/api/modes/athome",
            json!({"type": "AtHome", "state": "Inactive"}),
        ),
        // select.py:177-179
        (
            Write::VacationNow,
            "PUT",
            "/api/modes/vacation",
            json!({"type": "Vacation", "state": "Active"}),
        ),
        // services.py:87-97 with cc_time.py:49-55: the controller is 600 s fast (10 min);
        // its offset is +01:00, so times are local with no suffix.
        // 2026-11-08T07:00:00Z real -> 07:10:00Z on its clock -> 08:10:00 local.
        (
            Write::VacationPlan {
                start_unix: utc("2026-11-08T07:00:00Z"),
                end_unix: utc("2026-11-15T17:00:30Z"), // seconds are cut off
            },
            "PUT",
            "/api/modes/vacation",
            json!({"type": "Vacation", "state": "Active",
                "startTime": "2026-11-08T08:10:00", "endTime": "2026-11-15T18:10:00"}),
        ),
        // services.py:100-106
        (
            Write::VacationCancel,
            "PUT",
            "/api/modes/vacation",
            json!({"type": "Vacation", "state": "Inactive"}),
        ),
        // coordinator.py:443-446: 16:00:00Z real -> 16:10:00Z -> 17:10:00 local
        (
            Write::PauseStart {
                end_unix: Some(utc("2026-11-04T16:00:00Z")),
            },
            "PUT",
            "/api/modes/pause",
            json!({"type": "Pause", "state": "Active", "endTime": "2026-11-04T17:10:00"}),
        ),
        // select.py:143-147
        (
            Write::PauseResume,
            "PUT",
            "/api/modes/pause",
            json!({"type": "Pause", "state": "Inactive"}),
        ),
        // const.py:34 + select.py:177-179 / 166-170 (a guess for this mode)
        (
            Write::BoostStart,
            "PUT",
            "/api/modes/boost",
            json!({"type": "Boost", "state": "Active"}),
        ),
        (
            Write::BoostStop,
            "PUT",
            "/api/modes/boost",
            json!({"type": "Boost", "state": "Inactive"}),
        ),
        // number.py:123-126
        (
            Write::VacationTemperature { celsius: 16.0 },
            "PATCH",
            "/api/settings/temperature",
            json!({"vacationTemperature": {"setpoint": 16.0}}),
        ),
        // by analogy (a guess)
        (
            Write::PauseTemperature { celsius: 7.5 },
            "PATCH",
            "/api/settings/temperature",
            json!({"pauseTemperature": {"setpoint": 7.5}}),
        ),
        // coordinator.py:451
        (
            Write::AlarmRead {
                id: 118,
                read: true,
            },
            "PATCH",
            "/api/alarms/118",
            json!({"isRead": true, "id": 118}),
        ),
        (
            Write::AlarmRead {
                id: 119,
                read: false,
            },
            "PATCH",
            "/api/alarms/119",
            json!({"isRead": false, "id": 119}),
        ),
    ];
    let mut every_kind = std::collections::BTreeSet::new();
    for (w, method, path, body) in cases {
        let (m, p, b) = plan(&w);
        assert_eq!((m.as_str(), p.as_str()), (method, path), "{w:?}");
        assert_eq!(b, body, "{w:?}");
        every_kind.insert(
            format!("{w:?}")
                .split([' ', '{', '('])
                .next()
                .unwrap()
                .to_owned(),
        );
    }
    // The device write needs a device (the fixture has none); switch.py:77-82.
    let mut c = ctx();
    c.snapshot.devices = vec![
        danfoss_link::model::OnOffDevice::from_json(
            &json!({"id": 2, "name": "Plug", "state": "On"}),
        )
        .unwrap(),
    ];
    let p = Write::DeviceSwitch { id: 2, on: false }
        .request(&c)
        .unwrap();
    assert_eq!(
        (p.method, p.path.as_str()),
        ("PATCH", "/api/onoffdevices/2")
    );
    assert_eq!(p.body, json!({"id": 2, "state": "Off"}));
    let p = Write::DeviceSwitch { id: 2, on: true }.request(&c).unwrap();
    assert_eq!(p.body, json!({"id": 2, "state": "On"}));
    every_kind.insert("DeviceSwitch".into());
    // Every variant was covered.
    assert_eq!(every_kind.len(), 19, "{every_kind:?}");
}

#[test]
fn the_bodies_are_compact_json_as_serialised() {
    // Whole degrees keep their ".0" (Python's float does), as `set_room_setpoint` sends.
    let (_, _, b) = plan(&Write::RoomTarget {
        room: 3,
        celsius: 21.0,
    });
    assert_eq!(b.to_string(), r#"{"id":3,"setpoint":{"temperature":21.0}}"#);
    let (_, _, b) = plan(&Write::HomeNow { rooms: vec![1] });
    assert_eq!(
        b.to_string(),
        r#"{"rooms":[1],"state":"Active","type":"AtHome"}"#
    );
}

// ----------------------------------------------------------------------------- the clock

#[test]
fn times_follow_the_controllers_clock_and_key_set() {
    let w = Write::PauseStart {
        end_unix: Some(utc("2026-11-04T16:00:00Z")),
    };
    // The fixture's controller: +01:00, 600 s fast -> 10 minutes.
    assert_eq!(plan(&w).2["endTime"], "2026-11-04T17:10:00");
    // A controller on Z: UTC, with a Z. systemTime 15:49:02Z at the same real moment.
    let mut c = ctx();
    c.snapshot.info = Some(
        danfoss_link::model::SystemInfo::from_json(&json!({"systemTime": "2026-11-04T15:49:02Z",
            "limitPauseDuration": true}))
        .unwrap(),
    );
    assert_eq!(
        w.request(&c).unwrap().body["endTime"],
        "2026-11-04T16:10:00Z"
    );
    // A controller on time, at an odd offset (-03:30): local, no suffix, no correction.
    c.snapshot.info = Some(
        danfoss_link::model::SystemInfo::from_json(
            &json!({"systemTime": "2026-11-04T12:09:02-03:30"}),
        )
        .unwrap(),
    );
    assert_eq!(
        w.request(&c).unwrap().body["endTime"],
        "2026-11-04T12:30:00"
    );
    // A slow controller (2 min 2 s slow -> -2 min): the time goes earlier on its clock.
    c.snapshot.info = Some(
        danfoss_link::model::SystemInfo::from_json(&json!({"systemTime": "2026-11-04T15:37:00Z"}))
            .unwrap(),
    );
    assert_eq!(
        w.request(&c).unwrap().body["endTime"],
        "2026-11-04T15:58:00Z"
    );
    // More than an hour off: refused, not guessed.
    c.snapshot.info = Some(
        danfoss_link::model::SystemInfo::from_json(&json!({"systemTime": "2026-11-04T17:39:02Z"}))
            .unwrap(),
    );
    assert!(matches!(w.request(&c), Err(Invalid::ClockImplausible(_))));
    // No clock at all.
    c.snapshot.info =
        Some(danfoss_link::model::SystemInfo::from_json(&json!({"version": "x"})).unwrap());
    assert_eq!(w.request(&c), Err(Invalid::ClockUnknown));
    // A write with no time does not care.
    assert!(Write::PauseResume.request(&c).is_ok());
}

// ---------------------------------------------------------------------------- validation

fn invalid(w: &Write) -> Invalid {
    w.request(&ctx())
        .expect_err(&format!("{w:?} should be refused"))
}

#[test]
fn temperatures_must_be_numbers_on_the_step_and_in_range() {
    let target = |c: f64| Write::RoomTarget {
        room: 3,
        celsius: c,
    };
    assert!(matches!(
        invalid(&target(f64::NAN)),
        Invalid::NotANumber { .. }
    ));
    assert!(matches!(
        invalid(&target(f64::INFINITY)),
        Invalid::NotANumber { .. }
    ));
    assert!(matches!(invalid(&target(21.3)), Invalid::NotOnStep { .. }));
    assert!(matches!(invalid(&target(21.25)), Invalid::NotOnStep { .. }));
    // The room's own limits are 6 and 35.
    assert!(
        matches!(invalid(&target(5.5)), Invalid::OutOfRange { min, max, .. } if (min, max) == (6.0, 35.0))
    );
    assert!(matches!(invalid(&target(35.5)), Invalid::OutOfRange { .. }));
    assert!(target(6.0).request(&ctx()).is_ok());
    assert!(target(35.0).request(&ctx()).is_ok());
    assert_eq!(plan(&target(-0.0 + 6.0)).2["setpoint"]["temperature"], 6.0);
    // The same limits for the plan's temperatures; each is checked.
    let temps = |a, b, m| Write::RoomTemperatures {
        room: 3,
        at_home: a,
        away: b,
        manual: m,
    };
    assert!(matches!(
        invalid(&temps(Some(22.0), Some(5.0), None)),
        Invalid::OutOfRange { .. }
    ));
    assert!(matches!(
        invalid(&temps(None, None, Some(20.2))),
        Invalid::NotOnStep { .. }
    ));
    assert_eq!(invalid(&temps(None, None, None)), Invalid::NothingToChange);
    // The room limits come from the room: a room with 6..28 refuses 30.
    let mut c = ctx();
    c.snapshot.rooms[3].max_setpoint = Some(28.0);
    assert!(matches!(
        target(30.0).request(&c),
        Err(Invalid::OutOfRange { max, .. }) if max == 28.0
    ));
    // The settings' limits: vacation 5 to 35, pause 4 to 10.
    assert!(
        Write::VacationTemperature { celsius: 5.0 }
            .request(&ctx())
            .is_ok()
    );
    assert!(matches!(
        invalid(&Write::VacationTemperature { celsius: 4.5 }),
        Invalid::OutOfRange { .. }
    ));
    assert!(matches!(
        invalid(&Write::PauseTemperature { celsius: 10.5 }),
        Invalid::OutOfRange { min, max, .. } if (min, max) == (4.0, 10.0)
    ));
    assert!(
        Write::PauseTemperature { celsius: 4.0 }
            .request(&ctx())
            .is_ok()
    );
}

#[test]
fn ids_must_exist() {
    assert_eq!(
        invalid(&Write::RoomTarget {
            room: 99,
            celsius: 20.0
        }),
        Invalid::UnknownRoom(99)
    );
    assert_eq!(
        invalid(&Write::RoomTemperatures {
            room: -1,
            at_home: Some(20.0),
            away: None,
            manual: None
        }),
        Invalid::UnknownRoom(-1)
    );
    assert_eq!(
        invalid(&Write::HomeNow { rooms: vec![3, 42] }),
        Invalid::UnknownRoom(42)
    );
    assert_eq!(invalid(&Write::HomeNow { rooms: vec![] }), Invalid::NoRooms);
    assert_eq!(
        invalid(&Write::AlarmRead { id: 1, read: true }),
        Invalid::UnknownAlarm(1)
    );
    // The fixture has no on/off devices at all.
    assert_eq!(
        invalid(&Write::DeviceSwitch { id: 0, on: true }),
        Invalid::UnknownDevice(0)
    );
    // Reads that were not made are said, not assumed.
    let empty = Context::new(Snapshot::empty(REAL_NOW), REAL_NOW);
    assert!(matches!(
        Write::HomeNowStop.request(&empty),
        Err(Invalid::MissingRead(_))
    ));
    assert!(matches!(
        Write::VacationTemperature { celsius: 15.0 }.request(&empty),
        Err(Invalid::MissingRead(_))
    ));
    assert!(matches!(
        Write::ZoneMode {
            mode: RegulationType::Manual
        }
        .request(&empty),
        Err(Invalid::MissingRead(_))
    ));
    // A mode the controller does not list.
    let mut c = ctx();
    c.snapshot
        .modes
        .retain(|m| m.kind != danfoss_link::model::ModeKind::Boost);
    assert!(matches!(
        Write::BoostStart.request(&c),
        Err(Invalid::ModeNotListed(_))
    ));
    assert!(Write::PauseResume.request(&c).is_ok());
}

#[test]
fn the_living_zone_cannot_have_one_room_switched_or_scheduled() {
    // Room 3 is in the living zone: the controller refuses its mode (reference: HTTP 400).
    assert_eq!(
        invalid(&Write::RoomMode {
            room: 3,
            mode: RegulationType::Manual
        }),
        Invalid::LivingZoneRoomMode(3)
    );
    assert_eq!(
        invalid(&Write::room_schedule(
            3,
            week_of(vec![period("00:00:00", "1.00:00:00", PeriodState::Away)])
        )),
        Invalid::LivingZoneRoomSchedule(3)
    );
    // ... but its temperatures are its own, and the zone has its own writes.
    assert!(
        Write::RoomTarget {
            room: 3,
            celsius: 20.0
        }
        .request(&ctx())
        .is_ok()
    );
    // A controller with no living zone cannot be written as one.
    let mut c = ctx();
    c.snapshot.zones.clear();
    assert!(matches!(
        Write::ZoneMode {
            mode: RegulationType::Manual
        }
        .request(&c),
        Err(Invalid::MissingRead(_))
    ));
    c.snapshot.zones = vec![
        danfoss_link::model::Zone::from_json(&json!({"name": "Upstairs", "rooms": []})).unwrap(),
    ];
    assert_eq!(
        Write::ZoneMode {
            mode: RegulationType::Manual
        }
        .request(&c),
        Err(Invalid::NoLivingZone)
    );
}

#[test]
fn schedules_must_be_whole_days_on_the_grid_with_the_right_states() {
    let good = vec![
        period("00:00:00", "06:15:00", PeriodState::Away),
        period("06:15:00", "1.00:00:00", PeriodState::AtHome),
    ];
    let room = |s: WeekSchedule, days: Vec<Weekday>| Write::RoomSchedule {
        room: 4,
        schedule: s,
        days,
    };
    assert!(
        room(week_of(good.clone()), Weekday::ALL.to_vec())
            .request(&ctx())
            .is_ok()
    );
    // A gap, an overlap, the wrong end, an empty day.
    for (bad, expect) in [
        (
            vec![
                period("00:00:00", "06:00:00", PeriodState::Away),
                period("07:00:00", "1.00:00:00", PeriodState::AtHome),
            ],
            "Gap",
        ),
        (
            vec![
                period("00:00:00", "08:00:00", PeriodState::Away),
                period("07:00:00", "1.00:00:00", PeriodState::AtHome),
            ],
            "Overlap",
        ),
        (
            vec![period("00:00:00", "23:00:00", PeriodState::Away)],
            "DoesNotEndAtMidnight",
        ),
        (
            vec![period("01:00:00", "1.00:00:00", PeriodState::Away)],
            "DoesNotStartAtMidnight",
        ),
        (vec![], "Empty"),
        // Asleep is for the system schedule only: the controller's schema allows AtHome and Away.
        (
            vec![period("00:00:00", "1.00:00:00", PeriodState::Asleep)],
            "StateNotAllowed",
        ),
    ] {
        match room(week_of(bad.clone()), vec![Weekday::Monday]).request(&ctx()) {
            Err(Invalid::Schedule(p)) => {
                assert!(p.iter().all(|(d, _)| *d == Weekday::Monday));
                assert!(format!("{p:?}").contains(expect), "{expect}: {p:?}");
            }
            other => panic!("{expect}: {other:?}"),
        }
    }
    // Off the 15 minute grid (valid in itself).
    let off = vec![
        period("00:00:00", "06:10:00", PeriodState::Away),
        period("06:10:00", "1.00:00:00", PeriodState::AtHome),
    ];
    assert!(matches!(
        room(week_of(off), vec![Weekday::Friday]).request(&ctx()),
        Err(Invalid::ScheduleOffGrid {
            day: Weekday::Friday,
            seconds: 22_200
        })
    ));
    // Only the days to be written are looked at: a broken Tuesday does not stop a good Monday.
    let mut w = week_of(good);
    w.set_day(Weekday::Tuesday, DaySchedule::default());
    assert!(
        room(w.clone(), vec![Weekday::Monday])
            .request(&ctx())
            .is_ok()
    );
    assert!(
        matches!(room(w, vec![Weekday::Tuesday]).request(&ctx()), Err(Invalid::Schedule(p)) if p == vec![(Weekday::Tuesday, DayProblem::Empty)])
    );
    // No days, or a day twice.
    let s = week_of(vec![period("00:00:00", "1.00:00:00", PeriodState::Away)]);
    assert_eq!(invalid(&room(s.clone(), vec![])), Invalid::BadDays);
    assert_eq!(
        invalid(&room(s.clone(), vec![Weekday::Monday, Weekday::Monday])),
        Invalid::BadDays
    );
    // The zone's schedule has the same rules.
    assert!(matches!(
        invalid(&Write::ZoneSchedule {
            schedule: week_of(vec![]),
            days: vec![Weekday::Monday]
        }),
        Invalid::Schedule(_)
    ));
    // A period that reaches past 24:00 in the middle of the day.
    let past = week_of(vec![
        period("00:00:00", "1.01:00:00", PeriodState::Away),
        period("1.01:00:00", "1.00:00:00", PeriodState::Away),
    ]);
    assert!(matches!(
        room(past, vec![Weekday::Monday]).request(&ctx()),
        Err(Invalid::Schedule(_))
    ));
}

#[test]
fn planned_times_must_be_in_the_future_and_in_order() {
    let now = REAL_NOW;
    let vac = |s: i64, e: i64| Write::VacationPlan {
        start_unix: s,
        end_unix: e,
    };
    assert!(vac(now + 3600, now + 7200).request(&ctx()).is_ok());
    assert_eq!(
        invalid(&vac(now - 3600, now + 7200)),
        Invalid::StartNotInFuture
    );
    assert_eq!(invalid(&vac(now, now + 7200)), Invalid::StartNotInFuture);
    assert_eq!(invalid(&vac(now + 3600, now - 1)), Invalid::EndNotInFuture);
    assert_eq!(
        invalid(&vac(now + 7200, now + 3600)),
        Invalid::EndNotAfterStart
    );
    assert_eq!(
        invalid(&vac(now + 3600, now + 3600)),
        Invalid::EndNotAfterStart
    );
    // Cut to whole minutes first: 30 seconds apart in one minute is the same time.
    let m = (now / 60 + 10) * 60;
    assert_eq!(invalid(&vac(m + 5, m + 35)), Invalid::EndNotAfterStart);
    // A pause's end.
    assert_eq!(
        invalid(&Write::PauseStart {
            end_unix: Some(now - 60)
        }),
        Invalid::EndNotInFuture
    );
    assert_eq!(
        invalid(&Write::PauseStart {
            end_unix: Some(now)
        }),
        Invalid::EndNotInFuture
    );
    assert!(
        Write::PauseStart {
            end_unix: Some(now + 600)
        }
        .request(&ctx())
        .is_ok()
    );
}

#[test]
fn an_open_ended_pause_is_refused_where_the_controller_limits_pauses() {
    // The fixture says limitPauseDuration: true.
    assert_eq!(
        invalid(&Write::PauseStart { end_unix: None }),
        Invalid::PauseNeedsEnd
    );
    let mut c = ctx();
    c.allow_open_ended_pause = true;
    let p = Write::PauseStart { end_unix: None }.request(&c).unwrap();
    assert_eq!(p.body, json!({"type": "Pause", "state": "Active"}));
    // A controller that does not limit it takes one with no end.
    let mut c = ctx();
    c.snapshot.info = Some(
        danfoss_link::model::SystemInfo::from_json(
            &json!({"limitPauseDuration": false, "systemTime": "2026-11-04T16:49:02+01:00"}),
        )
        .unwrap(),
    );
    assert!(Write::PauseStart { end_unix: None }.request(&c).is_ok());
    // One that does not say: not assumed to limit.
    c.snapshot.info = Some(danfoss_link::model::SystemInfo::from_json(&json!({})).unwrap());
    assert!(Write::PauseStart { end_unix: None }.request(&c).is_ok());
}

#[test]
fn danger_and_description_for_every_write() {
    let cases: Vec<(Write, Danger)> = vec![
        (
            Write::RoomTarget {
                room: 1,
                celsius: 20.0,
            },
            Danger::Harmless,
        ),
        (Write::AlarmRead { id: 1, read: true }, Danger::Harmless),
        (
            Write::RoomTemperatures {
                room: 1,
                at_home: Some(20.0),
                away: None,
                manual: None,
            },
            Danger::OneRoom,
        ),
        (
            Write::RoomMode {
                room: 1,
                mode: RegulationType::Manual,
            },
            Danger::OneRoom,
        ),
        (
            Write::room_schedule(1, WeekSchedule::default()),
            Danger::OneRoom,
        ),
        (Write::HomeNow { rooms: vec![1] }, Danger::OneRoom),
        (Write::HomeNow { rooms: vec![1, 2] }, Danger::WholeHouse),
        (Write::HomeNowStop, Danger::WholeHouse),
        (
            Write::ZoneMode {
                mode: RegulationType::Manual,
            },
            Danger::WholeHouse,
        ),
        (
            Write::zone_schedule(WeekSchedule::default()),
            Danger::WholeHouse,
        ),
        (
            Write::VacationPlan {
                start_unix: 1,
                end_unix: 2,
            },
            Danger::WholeHouse,
        ),
        (Write::VacationCancel, Danger::WholeHouse),
        (Write::PauseResume, Danger::WholeHouse),
        (
            Write::VacationTemperature { celsius: 15.0 },
            Danger::WholeHouse,
        ),
        (Write::VacationNow, Danger::CanLeaveHouseCold),
        (
            Write::PauseStart { end_unix: None },
            Danger::CanLeaveHouseCold,
        ),
        (
            Write::DeviceSwitch { id: 1, on: false },
            Danger::CanLeaveHouseCold,
        ),
        (Write::BoostStart, Danger::VentilationOnly),
        (Write::BoostStop, Danger::VentilationOnly),
        (
            Write::PauseTemperature { celsius: 6.0 },
            Danger::LastingChange,
        ),
    ];
    for (w, d) in &cases {
        assert_eq!(w.danger(), *d, "{w:?}");
        let text = w.describe();
        assert!(!text.is_empty() && !text.contains('\n'), "{w:?}: {text}");
    }
    assert!(Danger::Harmless < Danger::Experimental);
    assert!(
        Danger::CanLeaveHouseCold.needs_confirmation() && Danger::Experimental.needs_confirmation()
    );
    assert!(!Danger::WholeHouse.needs_confirmation());
    assert_eq!(
        Danger::CanLeaveHouseCold.label(),
        "can leave the house cold"
    );
    assert!(Write::BoostStart.describe().contains("ventilation"));
}

#[test]
fn a_snapshot_survives_a_trip_through_json_without_the_name_and_serial() {
    let s = snapshot();
    let json = s.to_json();
    let text = json.to_string();
    assert!(
        !text.contains("Test house"),
        "the controller's name is blanked"
    );
    assert_eq!(json["info"]["serialNo"], "");
    let back = Snapshot::from_json(&json).unwrap();
    assert_eq!(back.rooms.len(), 10);
    assert_eq!(back.rooms[4].raw, s.rooms[4].raw);
    assert_eq!(back.zones[0].schedule, s.zones[0].schedule);
    assert_eq!(back.modes.len(), 4);
    assert_eq!(back.taken_at_unix, REAL_NOW);
    assert_eq!(back.clock().unwrap().offset.seconds(), 600);
    assert!(Snapshot::from_json(&json!({})).is_err());
}

// --------------------------------------------------------- through the stand-in (TLS + tunnel)

async fn read_ctx(c: &mut Client, w: &Write) -> (Snapshot, Context) {
    let snap = c.read_for(w, real_now()).await.expect("the reads work");
    let mut ctx = Context::new(snap.clone(), REAL_NOW);
    ctx.allow_open_ended_vacation = true;
    (snap, ctx)
}

async fn apply_now(c: &mut Client, w: &Write) -> Applied {
    let (_, mut ctx) = read_ctx(c, w).await;
    ctx.allow_open_ended_pause = true;
    c.apply(w, &ctx)
        .await
        .unwrap_or_else(|e| panic!("{w:?}: {e} {:?}", e.rejection_text()))
}

/// One write end to end: send it, see exactly the planned request arrive, read it back, undo it,
/// and have the stand-in's state (rooms and house) exactly as before.
async fn round_trip(
    grid: &FakeGrid,
    c: &mut Client,
    setup: &[Write],
    w: Write,
    changes: bool,
) -> Applied {
    grid.seed_from_survey(&House::survey_dir()).unwrap();
    for s in setup {
        apply_now(c, s).await;
    }
    let (rooms0, house0) = (grid.rooms(), grid.house().unwrap());
    let writes_before = grid.writes().len();

    let (before, mut ctx) = read_ctx(c, &w).await;
    ctx.allow_open_ended_pause = true;
    let planned: PlannedRequest = w.request(&ctx).unwrap_or_else(|e| panic!("{w:?}: {e}"));
    let applied = c
        .apply(&w, &ctx)
        .await
        .unwrap_or_else(|e| panic!("{w:?}: {e} {:?}", e.rejection_text()));
    assert_eq!(applied.request, planned);
    assert!((200..400).contains(&applied.status));
    // Exactly the planned request arrived, once.
    let seen = grid.writes();
    assert_eq!(seen.len(), writes_before + 1, "{w:?}: one write");
    let last = seen.last().unwrap();
    assert_eq!(
        (last.method.as_str(), last.uri.as_str()),
        (planned.method, planned.path.as_str())
    );
    assert_eq!(last.content.as_ref(), Some(&planned.body), "{w:?}");
    // The state changed (or, for a write of what is already there, did not), and reads back.
    let changed = grid.rooms() != rooms0 || grid.house().unwrap() != house0;
    assert_eq!(changed, changes, "{w:?}: did the stand-in's state change?");
    let (after, _) = read_ctx(c, &w).await;
    assert_eq!(w.verify(&after), Verdict::TookEffect, "{w:?}");
    // The undo puts it all back.
    let undo = w
        .undo(&before)
        .unwrap_or_else(|| panic!("{w:?} has no undo"));
    let (_, mut uctx) = read_ctx(c, &undo).await;
    uctx.allow_open_ended_pause = true;
    c.apply(&undo, &uctx)
        .await
        .unwrap_or_else(|e| panic!("undo {undo:?} of {w:?}: {e} {:?}", e.rejection_text()));
    assert_eq!(grid.rooms(), rooms0, "{w:?}: rooms after undo {undo:?}");
    assert_eq!(
        grid.house().unwrap(),
        house0,
        "{w:?}: house after undo {undo:?}"
    );
    let (back, _) = read_ctx(c, &undo).await;
    assert_eq!(undo.verify(&back), Verdict::TookEffect, "{undo:?}");
    applied
}

fn a_new_week(from: &Snapshot, room: i64, day: Weekday) -> WeekSchedule {
    let mut w = from.room(room).unwrap().schedule.clone().unwrap();
    w.set_day(
        day,
        DaySchedule::from_periods(vec![
            period("00:00:00", "07:30:00", PeriodState::Away),
            period("07:30:00", "1.00:00:00", PeriodState::AtHome),
        ]),
    );
    w
}

#[tokio::test]
async fn every_write_goes_through_and_comes_back_exactly() {
    limited(async {
        let grid = surveyed_grid().await;
        let creds = credentials(&grid).await;
        let mut c = client_with(&grid, creds, false);
        let snap = snapshot();
        let later = REAL_NOW + 4 * 86_400;
        let plan_vacation = Write::VacationPlan {
            start_unix: later,
            end_unix: later + 7 * 86_400,
        };
        let pause_end = REAL_NOW + 3600;

        // Rooms.
        round_trip(
            &grid,
            &mut c,
            &[],
            Write::RoomTarget {
                room: 3,
                celsius: 23.0,
            },
            true,
        )
        .await;
        round_trip(
            &grid,
            &mut c,
            &[],
            Write::RoomTarget {
                room: 4,
                celsius: 24.5,
            },
            true,
        )
        .await;
        round_trip(
            &grid,
            &mut c,
            &[],
            Write::RoomTemperatures {
                room: 3,
                at_home: Some(22.5),
                away: Some(16.5),
                manual: Some(19.0),
            },
            true,
        )
        .await;
        round_trip(
            &grid,
            &mut c,
            &[],
            Write::RoomTemperatures {
                room: 4,
                at_home: None,
                away: None,
                manual: Some(23.0),
            },
            true,
        )
        .await;
        round_trip(
            &grid,
            &mut c,
            &[],
            Write::RoomMode {
                room: 4,
                mode: RegulationType::Schedule,
            },
            true,
        )
        .await;
        round_trip(
            &grid,
            &mut c,
            &[],
            Write::RoomMode {
                room: 8,
                mode: RegulationType::Manual,
            },
            false,
        )
        .await;
        round_trip(
            &grid,
            &mut c,
            &[],
            Write::RoomSchedule {
                room: 4,
                schedule: a_new_week(&snap, 4, Weekday::Monday),
                days: vec![Weekday::Monday],
            },
            true,
        )
        .await;
        // The same schedule written back: nothing changes.
        let same = snap.room(8).unwrap().schedule.clone().unwrap();
        round_trip(&grid, &mut c, &[], Write::room_schedule(8, same), false).await;
        // The zone.
        round_trip(
            &grid,
            &mut c,
            &[],
            Write::ZoneMode {
                mode: RegulationType::Manual,
            },
            true,
        )
        .await;
        round_trip(
            &grid,
            &mut c,
            &[],
            Write::ZoneSchedule {
                schedule: a_new_week(&snap, 3, Weekday::Wednesday),
                days: vec![Weekday::Wednesday],
            },
            true,
        )
        .await;
        let zone_same = snap.living_zone().unwrap().schedule.clone().unwrap();
        round_trip(&grid, &mut c, &[], Write::zone_schedule(zone_same), false).await;
        // Home now, and ending it.
        round_trip(
            &grid,
            &mut c,
            &[],
            Write::HomeNow { rooms: vec![3, 4] },
            true,
        )
        .await;
        round_trip(
            &grid,
            &mut c,
            &[Write::HomeNow { rooms: vec![0, 3] }],
            Write::HomeNowStop,
            true,
        )
        .await;
        // Vacation.
        round_trip(&grid, &mut c, &[], Write::VacationNow, true).await;
        round_trip(&grid, &mut c, &[], plan_vacation.clone(), true).await;
        round_trip(
            &grid,
            &mut c,
            std::slice::from_ref(&plan_vacation),
            Write::VacationCancel,
            true,
        )
        .await;
        // Pause.
        round_trip(
            &grid,
            &mut c,
            &[],
            Write::PauseStart {
                end_unix: Some(pause_end),
            },
            true,
        )
        .await;
        // A pause with no end is refused by the controller, in its
        // own words (`errorMessages`).
        {
            let open = Write::PauseStart { end_unix: None };
            let (_, mut ctx) = read_ctx(&mut c, &open).await;
            ctx.allow_open_ended_pause = true;
            let err = c.apply(&open, &ctx).await.unwrap_err();
            assert!(matches!(err, Error::Request { status: 400, .. }), "{err:?}");
            assert_eq!(
                err.rejection_text().as_deref(),
                Some("Pause mode can't run with no end time when a HRV or heat pump is connected to the system.")
            );
        }
        round_trip(
            &grid,
            &mut c,
            &[Write::PauseStart {
                end_unix: Some(pause_end),
            }],
            Write::PauseResume,
            true,
        )
        .await;
        // Boost (experimental: the stand-in's behaviour is a guess).
        round_trip(&grid, &mut c, &[], Write::BoostStart, true).await;
        round_trip(&grid, &mut c, &[Write::BoostStart], Write::BoostStop, true).await;
        // Settings, alarms.
        round_trip(
            &grid,
            &mut c,
            &[],
            Write::VacationTemperature { celsius: 16.5 },
            true,
        )
        .await;
        // The pause temperature is not cleanly reversible: every room's lowest
        // allowed target rises to it and stays up when the old value is written back.
        {
            grid.seed_from_survey(&House::survey_dir()).unwrap();
            let w = Write::PauseTemperature { celsius: 7.0 };
            let (before, _) = read_ctx(&mut c, &w).await;
            assert_eq!(w.undo(&before), None);
            assert_eq!(w.danger(), Danger::LastingChange);
            apply_now(&mut c, &w).await;
            assert!(grid.rooms().iter().all(|r| r["minSetpoint"] == 7.0));
            apply_now(&mut c, &Write::PauseTemperature { celsius: 6.0 }).await;
            assert!(grid.rooms().iter().all(|r| r["minSetpoint"] == 7.0));
        }
        round_trip(
            &grid,
            &mut c,
            &[],
            Write::AlarmRead {
                id: 118,
                read: true,
            },
            true,
        )
        .await;
        round_trip(
            &grid,
            &mut c,
            &[],
            Write::AlarmRead {
                id: 119,
                read: false,
            },
            false,
        )
        .await;
        // An on/off device (the fixture house has none: the stand-in is given one).
        grid.update_house(|h| {
            h.on_off_devices = vec![json!({"id": 4, "name": "Plug", "state": "On"})]
        });
        // round_trip reseeds; do this one by hand.
        let w = Write::DeviceSwitch { id: 4, on: false };
        let (before, ctx) = read_ctx(&mut c, &w).await;
        c.apply(&w, &ctx).await.unwrap();
        let (after, _) = read_ctx(&mut c, &w).await;
        assert_eq!(w.verify(&after), Verdict::TookEffect);
        let undo = w.undo(&before).unwrap();
        assert_eq!(undo, Write::DeviceSwitch { id: 4, on: true });
        let (_, uctx) = read_ctx(&mut c, &undo).await;
        c.apply(&undo, &uctx).await.unwrap();
        assert_eq!(grid.house().unwrap().on_off_devices[0]["state"], "On");
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn what_the_stand_in_does_to_the_rooms() {
    limited(async {
        let grid = surveyed_grid().await;
        let creds = credentials(&grid).await;
        let mut c = client_with(&grid, creds, false);
        let temp = |grid: &FakeGrid, id: usize| {
            grid.rooms()[id]["setpoint"]["temperature"]
                .as_f64()
                .unwrap()
        };
        // Pause: every room, manual ones too, goes to the pause temperature (6 in the fixture).
        apply_now(
            &mut c,
            &Write::PauseStart {
                end_unix: Some(REAL_NOW + 600),
            },
        )
        .await;
        assert!((0..10).all(|i| temp(&grid, i) == 6.0));
        assert!(grid.rooms().iter().all(|r| r["state"] == "Pause"));
        let m = grid.house().unwrap().modes[2].clone();
        assert_eq!(m["state"], "Active");
        assert_eq!(
            m["endTime"], "2026-11-04T16:59:00",
            "15:49:02Z cut to 15:49, +10 min, +01:00"
        );
        apply_now(&mut c, &Write::PauseResume).await;
        assert_eq!(temp(&grid, 3), 21.0);
        assert_eq!(temp(&grid, 4), 24.0);
        // Vacation uses the vacation temperature (16); a planned one does nothing yet.
        apply_now(&mut c, &Write::VacationNow).await;
        assert!((0..10).all(|i| temp(&grid, i) == 16.0));
        apply_now(&mut c, &Write::VacationCancel).await;
        apply_now(
            &mut c,
            &Write::VacationPlan {
                start_unix: REAL_NOW + 86_400,
                end_unix: REAL_NOW + 2 * 86_400,
            },
        )
        .await;
        assert_eq!(temp(&grid, 3), 21.0);
        assert_eq!(grid.house().unwrap().modes[1]["state"], "Planned");
        // Planning a vacation ends "home now".
        apply_now(&mut c, &Write::VacationCancel).await;
        apply_now(&mut c, &Write::HomeNow { rooms: vec![0, 3] }).await;
        assert_eq!(grid.rooms()[3]["state"], "AtHome");
        apply_now(
            &mut c,
            &Write::VacationPlan {
                start_unix: REAL_NOW + 86_400,
                end_unix: REAL_NOW + 2 * 86_400,
            },
        )
        .await;
        assert_eq!(grid.house().unwrap().modes[0]["state"], "Inactive");
        // A planned vacation shows as `Vacation` in every room (as a controller does), targets unchanged.
        assert_eq!(grid.rooms()[3]["state"], "Vacation");
        apply_now(&mut c, &Write::VacationCancel).await;
        assert_eq!(grid.rooms()[3]["state"], "Normal");
        // ... and cancelling does not bring it back (what the undo of a plan cannot restore).
        assert_eq!(grid.house().unwrap().modes[0]["state"], "Inactive");
        // Nor does a pause, which also ends it.
        apply_now(&mut c, &Write::HomeNow { rooms: vec![0, 3] }).await;
        apply_now(
            &mut c,
            &Write::PauseStart {
                end_unix: Some(REAL_NOW + 600),
            },
        )
        .await;
        assert_eq!(grid.house().unwrap().modes[0]["state"], "Inactive");
        apply_now(&mut c, &Write::PauseResume).await;
        assert_eq!(grid.house().unwrap().modes[0]["state"], "Inactive");
        assert_eq!(grid.rooms()[3]["state"], "Normal");
        // A room switched to Manual leaves "home now" and heats to its manual temperature.
        apply_now(&mut c, &Write::HomeNow { rooms: vec![4, 8] }).await;
        // The `Write` itself is refused while "home now" is on (the controller drops rooms out of
        // it and does not take them back); the request is sent by hand to see what the stand-in
        // does, as the reference's tests describe it.
        let mode_write = Write::RoomMode {
            room: 4,
            mode: RegulationType::Schedule,
        };
        let (_, ctx_now) = read_ctx(&mut c, &mode_write).await;
        assert_eq!(mode_write.request(&ctx_now), Err(Invalid::HomeNowActive));
        for kind in ["Schedule", "Manual"] {
            c.request(
                "PATCH",
                "/api/rooms/4",
                Some(&json!({"id": 4, "regulation": {"type": kind}})),
            )
            .await
            .unwrap();
        }
        assert_eq!(grid.house().unwrap().modes[0]["rooms"], json!([8]));
        assert_eq!(temp(&grid, 4), 24.0);
        // The zone: Manual means every room in it heats to its manual temperature.
        apply_now(&mut c, &Write::HomeNowStop).await;
        apply_now(
            &mut c,
            &Write::ZoneMode {
                mode: RegulationType::Manual,
            },
        )
        .await;
        assert_eq!(temp(&grid, 0), 18.0);
        assert_eq!(temp(&grid, 3), 20.0);
        assert_eq!(grid.rooms()[3]["mode"], "Manual");
        assert_eq!(grid.house().unwrap().zones[0]["regulationType"], "Manual");
        // A schedule day written to the zone is every zone room's schedule.
        apply_now(
            &mut c,
            &Write::ZoneMode {
                mode: RegulationType::Schedule,
            },
        )
        .await;
        let snap = snapshot();
        let w = Write::ZoneSchedule {
            schedule: a_new_week(&snap, 3, Weekday::Tuesday),
            days: vec![Weekday::Tuesday],
        };
        apply_now(&mut c, &w).await;
        for i in [0, 1, 2, 3, 5, 6, 7, 9] {
            assert_eq!(
                grid.rooms()[i]["schedule"]["tuesday"][0]["endTimeFromMidnight"],
                "07:30:00"
            );
        }
        // The two bathrooms' own schedules are untouched.
        assert_eq!(
            grid.rooms()[4]["schedule"]["tuesday"][0]["endTimeFromMidnight"],
            "07:00:00"
        );
        // At-home temperature while at home moves the target along; the away one does not.
        apply_now(
            &mut c,
            &Write::RoomTemperatures {
                room: 3,
                at_home: Some(23.0),
                away: Some(15.0),
                manual: None,
            },
        )
        .await;
        assert_eq!(temp(&grid, 3), 23.0);
        // Alarms answer with the alarm.
        let a = apply_now(
            &mut c,
            &Write::AlarmRead {
                id: 118,
                read: true,
            },
        )
        .await;
        assert_eq!(a.content["id"], 118);
        assert_eq!(a.content["isRead"], true);
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn set_room_setpoint_sends_what_the_write_plans() {
    limited(async {
        let grid = surveyed_grid().await;
        let creds = credentials(&grid).await;
        let mut c = client_with(&grid, creds, false);
        c.rooms().await.unwrap();
        c.set_room_setpoint(3, 21.5).await.unwrap();
        let old = grid.writes().pop().unwrap();
        grid.seed_from_survey(&House::survey_dir()).unwrap();
        apply_now(
            &mut c,
            &Write::RoomTarget {
                room: 3,
                celsius: 21.5,
            },
        )
        .await;
        let new = grid.writes().pop().unwrap();
        assert_eq!(
            (&old.method, &old.uri, &old.content),
            (&new.method, &new.uri, &new.content)
        );
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn a_read_only_client_refuses_every_write_and_the_stand_in_sees_nothing() {
    limited(async {
        let grid = surveyed_grid().await;
        let creds = credentials(&grid).await;
        let mut c = client_with(&grid, creds, true);
        let all = [
            Write::RoomTarget {
                room: 3,
                celsius: 21.5,
            },
            Write::RoomTemperatures {
                room: 3,
                at_home: Some(22.0),
                away: None,
                manual: None,
            },
            Write::RoomMode {
                room: 4,
                mode: RegulationType::Schedule,
            },
            Write::room_schedule(4, snapshot().room(4).unwrap().schedule.clone().unwrap()),
            Write::ZoneMode {
                mode: RegulationType::Manual,
            },
            Write::zone_schedule(snapshot().living_zone().unwrap().schedule.clone().unwrap()),
            Write::HomeNow { rooms: vec![3] },
            Write::HomeNowStop,
            Write::VacationNow,
            Write::VacationPlan {
                start_unix: REAL_NOW + 3600,
                end_unix: REAL_NOW + 7200,
            },
            Write::VacationCancel,
            Write::PauseStart {
                end_unix: Some(REAL_NOW + 3600),
            },
            Write::PauseResume,
            Write::BoostStart,
            Write::BoostStop,
            Write::VacationTemperature { celsius: 16.0 },
            Write::PauseTemperature { celsius: 7.0 },
            Write::AlarmRead {
                id: 118,
                read: true,
            },
            Write::DeviceSwitch { id: 1, on: true },
            // Not valid either: still ReadOnly first.
            Write::RoomTarget {
                room: 99,
                celsius: 1000.0,
            },
        ];
        // The reads are allowed in a read-only client.
        let (_, ctx) = read_ctx(&mut c, &Write::PauseStart { end_unix: None }).await;
        let mut ctx = ctx;
        ctx.snapshot = snapshot();
        for w in &all {
            let r = c.apply(w, &ctx).await;
            assert!(matches!(r, Err(Error::ReadOnly)), "{w:?}: {r:?}");
        }
        assert!(grid.writes().is_empty(), "{:?}", grid.writes());
        assert_eq!(grid.rooms(), {
            let g = surveyed_grid().await;
            g.rooms()
        });
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn an_invalid_write_is_an_error_before_anything_is_sent() {
    limited(async {
        let grid = surveyed_grid().await;
        let creds = credentials(&grid).await;
        let mut c = client_with(&grid, creds, false);
        let w = Write::RoomTarget {
            room: 3,
            celsius: 40.0,
        };
        let (_, ctx) = read_ctx(&mut c, &w).await;
        let e = c.apply(&w, &ctx).await.unwrap_err();
        assert!(
            matches!(&e, Error::InvalidValue(m) if m.contains("outside the allowed range")),
            "{e}"
        );
        assert!(grid.writes().is_empty());
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn a_write_whose_connection_drops_is_outcome_unknown_and_is_not_sent_again() {
    limited(async {
        for (w, method) in [
            (
                Write::RoomTarget {
                    room: 3,
                    celsius: 21.5,
                },
                "PATCH",
            ),
            (Write::PauseResume, "PUT"),
        ] {
            let grid = surveyed_grid().await;
            let creds = credentials(&grid).await;
            let mut c = client_with(&grid, creds, false);
            let (_, ctx) = read_ctx(&mut c, &w).await;
            let reads = grid.requests().len();
            // The controller takes the request and closes the tunnel without answering.
            grid.set(|s| s.drop_tunnel_on_requests = 1);
            let e = c.apply(&w, &ctx).await.unwrap_err();
            assert!(matches!(e, Error::OutcomeUnknown(_)), "{method}: {e}");
            // It arrived once and was not repeated (no retry on a new tunnel).
            tokio::time::sleep(Duration::from_millis(300)).await;
            let seen = grid.writes();
            assert_eq!(seen.len(), 1, "{method}: {seen:?}");
            assert_eq!(seen[0].method, method);
            assert_eq!(grid.requests().len(), reads + 1);
            // The client is fine afterwards: reads work on a fresh tunnel.
            assert!(c.rooms_detail().await.is_ok());
            assert_eq!(grid.writes().len(), 1);
            c.close().await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_refused_write_shows_the_controllers_whole_answer() {
    limited(async {
        let grid = surveyed_grid().await;
        let creds = credentials(&grid).await;
        let mut c = client_with(&grid, creds, false);

        // A write the stand-in is told to refuse.
        grid.set(|s| s.reject_next_writes = 1);
        let w = Write::RoomTarget {
            room: 3,
            celsius: 21.5,
        };
        let (_, ctx) = read_ctx(&mut c, &w).await;
        let e = c.apply(&w, &ctx).await.unwrap_err();
        assert!(matches!(&e, Error::Request { status: 400, .. }), "{e}");
        assert!(
            e.rejection_text()
                .unwrap()
                .contains("does not conform to JSON Schema")
        );
        assert_eq!(grid.rooms()[3]["setpoint"]["temperature"], 21.0);

        // A wrong shape sent by hand: the answer lists the schemas the path accepts.
        let e = c
            .request(
                "PATCH",
                "/api/rooms/3",
                Some(&json!({"id": 3, "colour": "red"})),
            )
            .await
            .unwrap_err();
        let text = e.rejection_text().unwrap();
        assert!(text.contains("does not conform to JSON Schema."), "{text}");
        assert!(text.contains("with support for changed setpoint"), "{text}");
        assert!(
            text.contains("with support for changed regulationtype and -setpoint"),
            "{text}"
        );
        assert!(text.contains("atHomeSetpoint"), "{text}");
        // Not an error of another kind: no body is no text.
        assert_eq!(Error::ReadOnly.rejection_text(), None);
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn the_stand_in_refuses_what_the_controller_is_known_to_refuse() {
    limited(async {
        let grid = surveyed_grid().await;
        let creds = credentials(&grid).await;
        let mut c = client_with(&grid, creds, false);
        async fn bad(c: &mut Client, method: &str, path: &str, body: Value) -> (i64, String) {
            match c.request(method, path, Some(&body)).await {
                Err(e @ Error::Request { status, .. }) => (status, e.rejection_text().unwrap_or_default()),
                other => panic!("{method} {path} {body}: expected a refusal, got {other:?}"),
            }
        }
        // A living-zone room's mode (reference: HTTP 400 with this text).
        let (s, text) = bad(&mut c, "PATCH", "/api/rooms/3", json!({"id": 3, "regulation": {"type": "Manual"}})).await;
        assert_eq!(s, 400);
        assert!(text.contains("Living Zone"), "{text}");
        // setpoint and regulation together are two schemas' worth.
        let (s, _) = bad(&mut c, "PATCH", "/api/rooms/3", json!({"id": 3, "setpoint": {"temperature": 20.0}, "regulation": {"atHomeSetpoint": 20.0}})).await;
        assert_eq!(s, 400);
        // A pause with a start time (reference: refused; only type, state, endTime).
        let (s, text) = bad(&mut c, "PUT", "/api/modes/pause", json!({"type": "Pause", "state": "Active", "startTime": "2026-11-04T20:00:00"})).await;
        assert_eq!(s, 400);
        assert!(text.contains("endTime"), "{text}");
        // Home now without rooms; a type that does not match the path; a time in the wrong format.
        assert_eq!(bad(&mut c, "PUT", "/api/modes/athome", json!({"type": "AtHome", "state": "Active"})).await.0, 400);
        assert_eq!(bad(&mut c, "PUT", "/api/modes/pause", json!({"type": "Vacation", "state": "Active"})).await.0, 400);
        assert_eq!(bad(&mut c, "PUT", "/api/modes/vacation", json!({"type": "Vacation", "state": "Active", "startTime": "2026-11-08T08:00:00Z", "endTime": "2026-11-09T08:00:00Z"})).await.0, 400);
        assert_eq!(bad(&mut c, "PUT", "/api/modes/vacation", json!({"type": "Vacation", "state": "Active", "startTime": "2026-11-08T08:00:00"})).await.0, 400);
        // Schedules: a state the schema does not know, an empty day, a bad day name, a bad time.
        let day = |s: &str| json!([{"startTimeFromMidnight": "00:00:00", "endTimeFromMidnight": "1.00:00:00", "state": s}]);
        assert_eq!(bad(&mut c, "PATCH", "/api/rooms/4", json!({"id": 4, "schedule": {"monday": day("Asleep")}})).await.0, 400);
        assert_eq!(bad(&mut c, "PATCH", "/api/rooms/4", json!({"id": 4, "schedule": {"monday": []}})).await.0, 400);
        assert_eq!(bad(&mut c, "PATCH", "/api/rooms/4", json!({"id": 4, "schedule": {"someday": day("Away")}})).await.0, 400);
        assert_eq!(bad(&mut c, "PATCH", "/api/zones/living", json!({"name": "Living", "rooms": [1]})).await.0, 400);
        assert_eq!(bad(&mut c, "PATCH", "/api/zones/living", json!({"regulationType": "Manual"})).await.0, 400);
        // Temperatures outside the room's limits, the wrong id, an unknown room, unknown paths.
        assert_eq!(bad(&mut c, "PATCH", "/api/rooms/3", json!({"id": 3, "setpoint": {"temperature": 99.0}})).await.0, 400);
        assert_eq!(bad(&mut c, "PATCH", "/api/rooms/3", json!({"id": 4, "setpoint": {"temperature": 20.0}})).await.0, 400);
        assert_eq!(bad(&mut c, "PATCH", "/api/rooms/77", json!({"id": 77})).await.0, 404);
        assert_eq!(bad(&mut c, "PATCH", "/api/alarms/1", json!({"id": 1, "isRead": true})).await.0, 404);
        assert_eq!(bad(&mut c, "PATCH", "/api/settings/temperature", json!({"vacationTemperature": {"setpoint": 99.0}})).await.0, 400);
        assert_eq!(bad(&mut c, "PUT", "/api/rooms/3", json!({"id": 3})).await.0, 400);
        assert_eq!(bad(&mut c, "PUT", "/api/modes/teleport", json!({"type": "X", "state": "Active"})).await.0, 404);
        // None of that changed anything.
        let fresh = surveyed_grid().await;
        assert_eq!(grid.rooms(), fresh.rooms());
        assert_eq!(grid.house(), fresh.house());
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn the_switches_refuse_ignore_and_delay_writes() {
    limited(async {
        let grid = surveyed_grid().await;
        let creds = credentials(&grid).await;
        let mut c = client_with(&grid, creds, false);
        let w = Write::RoomTarget {
            room: 3,
            celsius: 24.0,
        };

        // Accepted but not applied: the answer is fine, the read-back says "not yet".
        grid.set(|s| s.ignore_next_writes = 1);
        let a = apply_now(&mut c, &w).await;
        assert_eq!(a.status, 200);
        let (after, _) = read_ctx(&mut c, &w).await;
        assert!(
            matches!(w.verify(&after), Verdict::NotYet(_)),
            "{:?}",
            w.verify(&after)
        );
        // The switch was for one write only.
        apply_now(&mut c, &w).await;
        let (after, _) = read_ctx(&mut c, &w).await;
        assert_eq!(w.verify(&after), Verdict::TookEffect);

        // Applied after a delay: not yet, then yes.
        let w2 = Write::RoomTarget {
            room: 3,
            celsius: 20.0,
        };
        grid.set(|s| s.apply_writes_after = Some(Duration::from_millis(1500)));
        apply_now(&mut c, &w2).await;
        let (soon, _) = read_ctx(&mut c, &w2).await;
        assert!(matches!(w2.verify(&soon), Verdict::NotYet(_)));
        let mut seen = false;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let (later, _) = read_ctx(&mut c, &w2).await;
            if w2.verify(&later) == Verdict::TookEffect {
                seen = true;
                break;
            }
        }
        assert!(seen, "the delayed write never showed");
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn verify_says_contradicted_when_the_thing_is_gone() {
    let mut after = snapshot();
    after.rooms.retain(|r| r.id != 3);
    assert!(matches!(
        Write::RoomTarget {
            room: 3,
            celsius: 20.0
        }
        .verify(&after),
        Verdict::Contradicted(_)
    ));
    after.modes.clear();
    assert!(matches!(
        Write::PauseResume.verify(&after),
        Verdict::Contradicted(_)
    ));
    // A room read from the list has no schedule: a schedule cannot be verified from it.
    let list_room = danfoss_link::model::RoomDetail::from_json(&{
        let mut v = fixture("api-rooms-4");
        v.as_object_mut().unwrap().remove("schedule");
        v
    })
    .unwrap();
    let mut s = snapshot();
    s.rooms[4] = list_room;
    let w = Write::room_schedule(4, snapshot().room(4).unwrap().schedule.clone().unwrap());
    assert!(matches!(w.verify(&s), Verdict::Contradicted(_)));
}

#[test]
fn undo_is_none_where_there_is_nothing_to_restore() {
    let before = snapshot();
    // Ending what is not on has no inverse.
    assert_eq!(Write::PauseResume.undo(&before), None);
    assert_eq!(Write::HomeNowStop.undo(&before), None);
    assert_eq!(Write::VacationCancel.undo(&before), None);
    assert_eq!(Write::BoostStop.undo(&before), None);
    // A room that was not in the read.
    assert_eq!(
        Write::RoomTarget {
            room: 99,
            celsius: 20.0
        }
        .undo(&before),
        None
    );
    // Starting what is off is undone by ending it.
    assert_eq!(
        Write::PauseStart { end_unix: None }.undo(&before),
        Some(Write::PauseResume)
    );
    assert_eq!(
        Write::VacationNow.undo(&before),
        Some(Write::VacationCancel)
    );
    assert_eq!(
        Write::HomeNow { rooms: vec![1] }.undo(&before),
        Some(Write::HomeNowStop)
    );
    // A mode is undone to what it was, not just "the opposite".
    assert_eq!(
        Write::RoomMode {
            room: 4,
            mode: RegulationType::Schedule
        }
        .undo(&before),
        Some(Write::RoomMode {
            room: 4,
            mode: RegulationType::Manual
        })
    );
    assert_eq!(
        Write::ZoneMode {
            mode: RegulationType::Manual
        }
        .undo(&before),
        Some(Write::ZoneMode {
            mode: RegulationType::Schedule
        })
    );
    assert_eq!(
        Write::AlarmRead {
            id: 118,
            read: true
        }
        .undo(&before),
        Some(Write::AlarmRead {
            id: 118,
            read: false
        })
    );
    assert_eq!(
        Write::VacationTemperature { celsius: 20.0 }.undo(&before),
        Some(Write::VacationTemperature { celsius: 16.0 })
    );
    // The rooms' lowest allowed target does not come back (seen), so there is no undo.
    assert_eq!(Write::PauseTemperature { celsius: 8.0 }.undo(&before), None);
    // A schedule is undone with the old schedule of exactly the days written.
    let w = Write::RoomSchedule {
        room: 4,
        schedule: week_of(vec![period("00:00:00", "1.00:00:00", PeriodState::Away)]),
        days: vec![Weekday::Monday],
    };
    match w.undo(&before) {
        Some(Write::RoomSchedule {
            room: 4,
            schedule,
            days,
        }) => {
            assert_eq!(days, vec![Weekday::Monday]);
            assert!(schedule.same_on(
                before.room(4).unwrap().schedule.as_ref().unwrap(),
                &Weekday::ALL
            ));
        }
        other => panic!("{other:?}"),
    }
}

// ------------------------------------------------ more rules

fn mode_of(v: Value) -> danfoss_link::model::HouseMode {
    danfoss_link::model::HouseMode::from_json(&v).unwrap()
}

/// The fixture's house with these modes replacing the listed ones (by type).
fn ctx_with_modes(modes: &[Value]) -> Context {
    let mut c = ctx();
    c.allow_open_ended_vacation = true;
    for m in modes {
        let new = mode_of(m.clone());
        let slot = c
            .snapshot
            .modes
            .iter_mut()
            .find(|x| x.kind == new.kind)
            .unwrap();
        *slot = new;
    }
    c
}

#[test]
fn a_vacation_with_no_end_needs_permission() {
    let c = ctx();
    assert_eq!(
        Write::VacationNow.request(&c),
        Err(Invalid::VacationNeedsEnd)
    );
    let mut c = ctx();
    c.allow_open_ended_vacation = true;
    assert!(Write::VacationNow.request(&c).is_ok());
    // Planning one with an end never needs it.
    assert!(
        Write::VacationPlan {
            start_unix: REAL_NOW + 86_400,
            end_unix: REAL_NOW + 2 * 86_400
        }
        .request(&ctx())
        .is_ok()
    );
}

#[test]
fn another_running_mode_must_be_ended_first_as_the_reference_does() {
    let active = |kind: &str| json!({"type": kind, "state": "Active"});
    let pause = Write::PauseStart {
        end_unix: Some(REAL_NOW + 600),
    };
    let plan = Write::VacationPlan {
        start_unix: REAL_NOW + 86_400,
        end_unix: REAL_NOW + 2 * 86_400,
    };
    // Pause (coordinator.py:431-442): a running vacation or boost first.
    for other in ["Vacation", "Boost"] {
        let c = ctx_with_modes(&[active(other)]);
        assert!(matches!(
            pause.request(&c),
            Err(Invalid::OtherModeActive(k)) if k.as_str() == other
        ));
    }
    // Vacation now / boost (select.py:165-170): a running pause (and the other one).
    let c = ctx_with_modes(&[active("Pause")]);
    for w in [&Write::VacationNow, &Write::BoostStart, &plan] {
        assert!(
            matches!(w.request(&c), Err(Invalid::OtherModeActive(k)) if k.as_str() == "Pause"),
            "{w:?}"
        );
    }
    let c = ctx_with_modes(&[active("Vacation")]);
    assert!(matches!(
        Write::BoostStart.request(&c),
        Err(Invalid::OtherModeActive(_))
    ));
    // A vacation that is only planned does not stop a pause (the reference looks at Active), and
    // pausing again while paused is how the end is moved.
    let planned = json!({"type": "Vacation", "state": "Planned"});
    assert!(pause.request(&ctx_with_modes(&[planned])).is_ok());
    assert!(pause.request(&ctx_with_modes(&[active("Pause")])).is_ok());
    // Ending them is never blocked.
    let c = ctx_with_modes(&[active("Pause"), active("Vacation")]);
    assert!(Write::PauseResume.request(&c).is_ok());
    assert!(Write::VacationCancel.request(&c).is_ok());
    // Without the modes read, no answer is guessed.
    let mut c = ctx();
    c.snapshot.modes.clear();
    assert!(matches!(pause.request(&c), Err(Invalid::MissingRead(_))));
    assert_eq!(
        Write::RoomMode {
            room: 4,
            mode: RegulationType::Schedule
        }
        .request(&c),
        Err(Invalid::MissingRead("the house modes"))
    );
}

#[test]
fn home_now_and_the_modes_that_drop_rooms_out_of_it() {
    let on = json!({"type": "AtHome", "state": "Active", "rooms": [0, 3, 8]});
    let c = ctx_with_modes(&[on]);
    // Another list while it is on: the reference ends it first and sends it again (two requests).
    assert_eq!(
        Write::HomeNow { rooms: vec![1] }.request(&c),
        Err(Invalid::HomeNowAlreadyOn(vec![0, 3, 8]))
    );
    // Ending it is fine.
    assert!(Write::HomeNowStop.request(&c).is_ok());
    // A room or the zone switched to Manual or Schedule drops rooms out of it for good.
    for w in [
        Write::RoomMode {
            room: 4,
            mode: RegulationType::Schedule,
        },
        Write::RoomMode {
            room: 8,
            mode: RegulationType::Manual,
        },
        Write::ZoneMode {
            mode: RegulationType::Manual,
        },
    ] {
        assert_eq!(w.request(&c), Err(Invalid::HomeNowActive), "{w:?}");
        // And with it off they go through.
        assert!(w.request(&ctx()).is_ok(), "{w:?}");
    }
    // Only a running one counts: a listed but inactive AtHome is nothing.
    assert!(
        Write::HomeNow { rooms: vec![1] }
            .request(&ctx_with_modes(&[
                json!({"type": "AtHome", "state": "Inactive"})
            ]))
            .is_ok()
    );
}

#[test]
fn a_planned_time_after_a_probable_summer_time_change_is_refused() {
    let plan = |start: &str, end: &str| Write::VacationPlan {
        start_unix: utc(start),
        end_unix: utc(end),
    };
    // Today (November, +01:00): a week in January is fine, across the new year too, and the
    // times follow the controller's clock: 600 s fast is 10 minutes, +01:00 is one hour.
    let body = |w: &Write| w.request(&ctx()).unwrap().body;
    let b = body(&plan("2027-01-10T08:00:00Z", "2027-01-12T08:00:00Z"));
    assert_eq!(b["startTime"], "2027-01-10T09:10:00");
    assert_eq!(b["endTime"], "2027-01-12T09:10:00");
    let b = body(&plan("2026-12-31T23:30:00Z", "2027-01-02T00:00:00Z"));
    assert_eq!(b["startTime"], "2027-01-01T00:40:00");
    assert_eq!(b["endTime"], "2027-01-02T01:10:00");
    // Across midnight within a day.
    let b = body(&plan("2026-11-04T22:50:00Z", "2026-11-04T23:10:00Z"));
    assert_eq!(b["startTime"], "2026-11-05T00:00:00");
    assert_eq!(b["endTime"], "2026-11-05T00:20:00");
    // Summer time starts on 2027-03-28 at 01:00 UTC: a time after it is refused, whether the
    // start or only the end is after it, and a pause end as well.
    let change = utc("2027-03-28T01:00:00Z");
    for w in [
        plan("2027-04-01T08:00:00Z", "2027-04-02T08:00:00Z"),
        plan("2027-03-20T08:00:00Z", "2027-03-30T08:00:00Z"),
        Write::PauseStart {
            end_unix: Some(utc("2027-04-01T08:00:00Z")),
        },
    ] {
        assert_eq!(
            w.request(&ctx()),
            Err(Invalid::SummerTimeChange(change)),
            "{w:?}"
        );
    }
    let why = Invalid::SummerTimeChange(change).to_string();
    assert!(why.contains("2027-03-28T01:00:00Z"), "{why}");
    // Before the change on the same day is fine.
    assert!(
        plan("2027-03-27T08:00:00Z", "2027-03-28T00:00:00Z")
            .request(&ctx())
            .is_ok()
    );
    // A controller that talks UTC (Z) does not convert to local time: no such problem.
    let mut c = ctx();
    c.snapshot.info = Some(
        danfoss_link::model::SystemInfo::from_json(&json!({"systemTime": "2026-11-04T15:49:02Z"}))
            .unwrap(),
    );
    assert!(
        plan("2027-04-01T08:00:00Z", "2027-04-02T08:00:00Z")
            .request(&c)
            .is_ok()
    );
}

#[test]
fn the_offset_is_rounded_to_whole_minutes_as_the_reference_does() {
    // Real moment 15:39:02Z. The same pause end (16:00:00Z) for controllers that are
    // 10:29, 10:00 and 10:31 fast: 10 min, 10 min, 11 min (cc_time.py:36).
    let w = Write::PauseStart {
        end_unix: Some(utc("2026-11-04T16:00:00Z")),
    };
    for (system_time, expect) in [
        ("2026-11-04T16:49:31+01:00", "2026-11-04T17:10:00"), // +629 s
        ("2026-11-04T16:49:02+01:00", "2026-11-04T17:10:00"), // +600 s (the fixture's)
        ("2026-11-04T16:49:33+01:00", "2026-11-04T17:11:00"), // +631 s
    ] {
        let mut c = ctx();
        c.snapshot.info = Some(
            danfoss_link::model::SystemInfo::from_json(
                &json!({"systemTime": system_time, "limitPauseDuration": true}),
            )
            .unwrap(),
        );
        assert_eq!(w.request(&c).unwrap().body["endTime"], expect);
    }
    // A planned time read back (a pause ending on the controller's 17:10:00 clock) is the real
    // 16:00:00 after the same rounding, so `verify` agrees with what was sent.
    let clock = ctx().snapshot.clock().unwrap();
    assert_eq!(
        clock.real_from_mode_time(&Timestamp::parse("2026-11-04T17:10:00+01:00").unwrap()),
        utc("2026-11-04T16:00:00Z")
    );
}

#[test]
fn the_undo_says_what_it_does_not_put_back() {
    let on = json!({"type": "AtHome", "state": "Active", "rooms": [0, 3, 8]});
    let before = ctx_with_modes(&[on]).snapshot;
    for w in [
        Write::PauseStart {
            end_unix: Some(REAL_NOW + 600),
        },
        Write::VacationNow,
        Write::VacationPlan {
            start_unix: REAL_NOW + 86_400,
            end_unix: REAL_NOW + 2 * 86_400,
        },
    ] {
        let note = w.undo_note(&before).unwrap_or_else(|| panic!("{w:?}"));
        assert!(
            note.contains("home now") && note.contains("[0, 3, 8]"),
            "{note}"
        );
        // ... and nothing to say when it is not on.
        assert_eq!(w.undo_note(&snapshot()), None, "{w:?}");
    }
    let snap = snapshot();
    let note = |w: Write| w.undo_note(&snap).unwrap_or_default();
    assert!(
        note(Write::RoomMode {
            room: 8,
            mode: RegulationType::Schedule
        })
        .contains("manual temperature (21)")
    );
    assert!(
        note(Write::RoomMode {
            room: 8,
            mode: RegulationType::Manual
        })
        .contains("manual temperature")
    );
    assert!(
        note(Write::ZoneMode {
            mode: RegulationType::Manual
        })
        .contains("all 8 rooms")
    );
    assert!(
        note(Write::RoomTarget {
            room: 3,
            celsius: 21.0
        })
        .contains("temporary")
    );
    // A temperature or an alarm is fully put back.
    assert_eq!(
        Write::RoomTemperatures {
            room: 3,
            at_home: Some(22.0),
            away: None,
            manual: None
        }
        .undo_note(&snap),
        None
    );
    assert_eq!(
        Write::AlarmRead {
            id: 118,
            read: true
        }
        .undo_note(&snap),
        None
    );
    // Ending "home now" that was on: restored for the same rooms, with the end caveat.
    let n = Write::HomeNowStop.undo_note(&before).unwrap();
    assert!(n.contains("the end of the current period"), "{n}");
    // A started vacation with an end cannot be put back; one with no end can.
    let started = json!({"type": "Vacation", "state": "Active",
        "startTime": "2026-11-04T16:00:00", "endTime": "2026-11-08T16:00:00"});
    let before = ctx_with_modes(&[started]).snapshot;
    assert_eq!(Write::VacationCancel.undo(&before), None);
    assert!(
        Write::VacationCancel
            .undo_note(&before)
            .unwrap()
            .contains("cannot be undone")
    );
    let open = json!({"type": "Vacation", "state": "Active", "startTime": "2026-11-04T16:00:00"});
    let before = ctx_with_modes(&[open]).snapshot;
    assert_eq!(
        Write::VacationCancel.undo(&before),
        Some(Write::VacationNow)
    );
}

#[tokio::test]
async fn a_full_read_holds_every_room_with_its_schedule_and_refuses_a_partial_picture() {
    use danfoss_link::control::Needs;
    limited(async {
        let grid = surveyed_grid().await;
        let creds = credentials(&grid).await;
        let mut c = client_with(&grid, creds, true);
        let needs = Write::PauseResume.needs().union(&Needs::everything());
        let snap = c.read_snapshot(&needs, real_now()).await.unwrap();
        assert_eq!(snap.rooms.len(), 10);
        assert!(snap.rooms.iter().all(|r| r.schedule.is_some()));
        assert!(snap.living_zone().unwrap().schedule.is_some());
        assert_eq!(snap.modes.len(), 4);
        assert!(snap.settings.is_some());
        assert_eq!(snap.alarms.len(), 2);
        // It saves as readable JSON with every room's schedule.
        let json = snap.to_json();
        assert!(
            json["rooms"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["schedule"].is_object())
        );
        assert!(serde_json::to_string_pretty(&json).unwrap().contains('\n'));
        // Only GETs were made (the client is read-only).
        assert!(grid.requests().iter().all(|r| r.method == "GET"));
        // A list with one room that cannot be read is an error, not a snapshot without it.
        grid.set_answer(
            "/api/rooms",
            200,
            json!([{"id": 0, "name": "ok"}, {"id": "x", "name": "bad"}]),
        );
        let err = c
            .read_snapshot(&Needs::everything(), real_now())
            .await
            .unwrap_err();
        assert!(
            matches!(&err, Error::Protocol(m) if m.contains("cannot be read")),
            "{err}"
        );
        c.close().await;
    })
    .await;
}

#[test]
fn every_surveyed_schedule_is_written_back_byte_for_byte_as_the_controller_showed_it() {
    // Eleven weeks (ten rooms and the zone) in the shapes a controller sends them: read and written
    // again with all seven days, the JSON is the same value, and its text has the same period
    // texts ("00:00:00", "1.00:00:00", "AtHome", lower-case day keys).
    let mut weeks: Vec<Value> = (0..10)
        .map(|i| fixture(&format!("api-rooms-{i}"))["schedule"].clone())
        .collect();
    weeks.push(fixture("api-zones-living")["schedule"].clone());
    for (i, raw) in weeks.iter().enumerate() {
        assert!(raw.is_object(), "week {i} has no schedule");
        let week = WeekSchedule::from_json(raw).unwrap();
        assert!(week.validate(&PeriodState::room_states()).is_empty(), "{i}");
        let again = week.days_json(&Weekday::ALL);
        assert_eq!(&again, raw, "week {i}");
        // Whole texts, not only values: the same period strings in the same order.
        assert_eq!(again.to_string(), raw.to_string(), "week {i}");
        // And the write that carries it is a request the controller's schema allows: the
        // day keys, and in each period only the three keys.
        for (day, periods) in again.as_object().unwrap() {
            assert!(Weekday::ALL.iter().any(|d| d.key() == day));
            for p in periods.as_array().unwrap() {
                let keys: Vec<&String> = p.as_object().unwrap().keys().collect();
                assert_eq!(
                    keys,
                    ["endTimeFromMidnight", "startTimeFromMidnight", "state"]
                );
            }
        }
    }
}
