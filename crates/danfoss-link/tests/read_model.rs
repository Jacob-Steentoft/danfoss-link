//! The typed reads (`danfoss_link::model`): the synthetic survey fixture parsed into the
//! types, and every read method run against the in-process fake
//! (relay, router and controller, real TLS) seeded from that fixture.
//! Nothing here leaves 127.0.0.1.

use danfoss_link::model::{
    Alarm, AlarmLevel, AlarmRoom, ApiVersions, ClockOffset, DayProblem, HouseMode, HouseState,
    Listing, ModeKind, ModeState, OnOffDevice, Overview, PeriodState, RegulationState, RoomDetail,
    RoomMode, RoomState, SetpointType, SystemInfo, SystemStatus, TemperatureScale,
    TemperatureSettings, TimeSpan, Timestamp, Weekday, Zone, ZoneMark, ZoneName,
};
use danfoss_link::pairing::{PairingOptions, pair};
use danfoss_link::shape::shape;
use danfoss_link::survey::{Options, Outcome, Walk};
use danfoss_link::testing::{FakeGrid, GridConfig, House};
use danfoss_link::{Client, ClientOptions, Credentials, Error, RelayOptions, Timeouts};
use serde_json::{Value, json};
use std::future::Future;
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

const CODE: &str = "0012-3456-7890";

async fn limited<T>(body: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(120), body)
        .await
        .expect("the test took more than 120 seconds: something hangs")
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

async fn client(grid: &FakeGrid, read_only: bool) -> Client {
    Client::new(
        credentials(grid).await,
        ClientOptions {
            relay: relay_for(grid),
            read_only,
            ..ClientOptions::default()
        },
    )
}

async fn start() -> FakeGrid {
    FakeGrid::start(GridConfig {
        reusable_code: true,
        ..GridConfig::default()
    })
    .await
    .unwrap()
}

/// The stand-in seeded from the synthetic survey fixture, and a read-only client for it.
async fn surveyed() -> (FakeGrid, Client) {
    let grid = start().await;
    grid.seed_from_survey(&House::survey_dir()).unwrap();
    let c = client(&grid, true).await;
    (grid, c)
}

/// The whole file of one survey answer (`path`, `status`, `body`, `frame`, ...).
fn fixture_file(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/synthetic/survey")
        .join(format!("{name}.json"));
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

fn fixture(name: &str) -> Value {
    fixture_file(name)["body"].clone()
}

fn no_other(what: &str, value: &impl std::fmt::Debug) {
    let text = format!("{value:?}");
    assert!(
        !text.contains("Other("),
        "{what}: a value of the real controller landed in `Other`: {text}"
    );
}

fn t(s: &str) -> TimeSpan {
    TimeSpan::parse(s).unwrap()
}

fn rooms_from_fixture() -> Vec<RoomDetail> {
    fixture("api-rooms")
        .as_array()
        .unwrap()
        .iter()
        .map(|r| RoomDetail::from_json(r).unwrap())
        .collect()
}

// ------------------------------------------------------------------------ the fixtures alone

#[test]
fn every_real_answer_parses_with_nothing_skipped_and_nothing_in_other() {
    let info = SystemInfo::from_json(&fixture("api-system-info")).unwrap();
    no_other("info", &info);
    let status = SystemStatus::from_json(&fixture("api-system-status")).unwrap();
    no_other("status", &status);
    assert!(status.schedule.unreadable.is_empty() && status.normal_schedule.unreadable.is_empty());
    no_other(
        "versions",
        &ApiVersions::from_json(&fixture("api-system-apiversions")).unwrap(),
    );

    let mut ids = Vec::new();
    for room in fixture("api-rooms").as_array().unwrap() {
        let r = RoomDetail::from_json(room).unwrap();
        no_other("room in the list", &r);
        assert!(r.schedule.is_none(), "the list has no schedules");
        ids.push(r.id);
    }
    assert_eq!(ids, (0..10).collect::<Vec<_>>());
    for id in ids {
        let r = RoomDetail::from_json(&fixture(&format!("api-rooms-{id}"))).unwrap();
        no_other("room", &r);
        let schedule = r.schedule.expect("one room comes with its schedule");
        assert!(schedule.ignored_keys.is_empty());
        for day in Weekday::ALL {
            assert!(schedule.day(day).unreadable.is_empty());
        }
    }

    for m in fixture("api-modes").as_array().unwrap() {
        no_other("mode", &HouseMode::from_json(m).unwrap());
    }
    for kind in ["athome", "vacation", "pause", "boost"] {
        no_other(
            kind,
            &HouseMode::from_json(&fixture(&format!("api-modes-{kind}"))).unwrap(),
        );
    }
    for a in fixture("api-alarms").as_array().unwrap() {
        no_other("alarm", &Alarm::from_json(a).unwrap());
    }
    for id in [118, 119] {
        no_other(
            "alarm",
            &Alarm::from_json(&fixture(&format!("api-alarms-{id}"))).unwrap(),
        );
    }
    assert!(fixture("api-onoffdevices").as_array().unwrap().is_empty());
    no_other(
        "temperature settings",
        &TemperatureSettings::from_json(&fixture("api-settings-temperature")).unwrap(),
    );
    for z in fixture("api-zones").as_array().unwrap() {
        no_other("zone", &Zone::from_json(z).unwrap());
    }
    no_other(
        "zone",
        &Zone::from_json(&fixture("api-zones-living")).unwrap(),
    );
}

#[test]
fn the_real_values_are_read_as_they_are() {
    let info = SystemInfo::from_json(&fixture("api-system-info")).unwrap();
    assert_eq!(info.version.as_deref(), Some("4.2.1797"));
    assert_eq!(info.auto_update_software, Some(true));
    assert_eq!(info.limit_pause_duration, Some(true));
    assert_eq!(info.branding_type.as_deref(), Some("Danfoss"));
    assert_eq!(
        info.uptime,
        Some(TimeSpan::from_seconds(4 * 86_400 + 2 * 3600 + 37 * 60 + 15))
    );
    let st = info.system_time.as_ref().unwrap();
    assert_eq!(st.zone, ZoneMark::Offset(3600));
    assert_eq!(st.text, "2026-11-04T16:49:02+01:00");
    assert_eq!(st.weekday(), Weekday::Wednesday);

    let status = SystemStatus::from_json(&fixture("api-system-status")).unwrap();
    assert_eq!(status.current_state, Some(HouseState::AtHome));
    assert_eq!(status.outdoor_temperature, Some(3.4));
    assert_eq!(status.schedule, status.normal_schedule);
    assert_eq!(status.schedule.periods.len(), 5);
    assert!(
        status
            .schedule
            .validate(&PeriodState::system_states())
            .is_empty()
    );
    // Asleep is a system state; a room's schedule may not use it.
    assert!(
        !status
            .schedule
            .validate(&PeriodState::room_states())
            .is_empty()
    );
    assert_eq!(
        status.schedule.state_at(t("05:59:59")),
        Some(&PeriodState::Asleep)
    );
    assert_eq!(
        status.schedule.state_at(t("16:49:02")),
        Some(&PeriodState::AtHome)
    );
    assert_eq!(
        status.schedule.state_at(t("23:59:59")),
        Some(&PeriodState::Asleep)
    );

    assert_eq!(
        ApiVersions::from_json(&fixture("api-system-apiversions"))
            .unwrap()
            .versions,
        vec![1, 2, 3, 4]
    );

    let rooms = rooms_from_fixture();
    assert_eq!(
        rooms
            .iter()
            .filter(|r| r.zone == Some(ZoneName::Living))
            .count(),
        8
    );
    assert_eq!(
        rooms
            .iter()
            .filter(|r| r.zone == Some(ZoneName::NoZone))
            .count(),
        2
    );
    let manual: Vec<_> = rooms
        .iter()
        .filter(|r| r.mode == Some(RoomMode::Manual))
        .map(|r| r.id)
        .collect();
    assert_eq!(manual, vec![4, 8]);
    for r in &rooms {
        assert_eq!((r.min_setpoint, r.max_setpoint), (Some(6.0), Some(35.0)));
        assert_eq!(r.has_temperature_sensor, Some(true));
        assert_eq!(r.state, Some(RoomState::Normal));
        assert_eq!(
            r.setpoint.as_ref().unwrap().kind,
            Some(SetpointType::Adjustable)
        );
        assert_eq!(r.regulation.as_ref().unwrap().kind, r.mode);
        assert!(matches!(
            r.regulation_state,
            Some(RegulationState::Heating | RegulationState::Deadband)
        ));
    }
    assert_eq!(rooms[1].name.as_deref(), Some("Study"));
    assert_eq!(rooms[1].setpoint_temperature(), Some(21.0));
    assert_eq!(
        rooms[1].regulation.as_ref().unwrap().at_home_setpoint,
        Some(21.0)
    );

    let modes: Vec<HouseMode> = fixture("api-modes")
        .as_array()
        .unwrap()
        .iter()
        .map(|m| HouseMode::from_json(m).unwrap())
        .collect();
    let kinds: Vec<_> = modes.iter().map(|m| m.kind.clone()).collect();
    assert_eq!(
        kinds,
        [
            ModeKind::AtHome,
            ModeKind::Vacation,
            ModeKind::Pause,
            ModeKind::Boost
        ]
    );
    assert!(
        modes
            .iter()
            .all(|m| m.state == Some(ModeState::Inactive) && !m.is_active() && !m.is_planned())
    );
    assert!(
        modes
            .iter()
            .all(|m| m.start_time.is_none() && m.rooms.is_none())
    );

    let settings = TemperatureSettings::from_json(&fixture("api-settings-temperature")).unwrap();
    assert_eq!(settings.temperature_scale, Some(TemperatureScale::Celcius));
    let pause = settings.pause_temperature.unwrap();
    assert_eq!(
        (pause.min_setpoint, pause.setpoint, pause.max_setpoint),
        (Some(4.0), Some(6.0), Some(10.0))
    );
    assert_eq!(settings.vacation_temperature.unwrap().setpoint, Some(16.0));
}

#[test]
fn the_real_schedules_validate_and_the_living_zone_matches_its_rooms() {
    let living = Zone::from_json(&fixture("api-zones-living")).unwrap();
    assert_eq!(living.name, "Living");
    assert_eq!(living.regulation_type, Some(RoomMode::Schedule));
    assert_eq!(living.rooms, vec![0, 1, 2, 3, 5, 6, 7, 9]);
    let zone_week = living.schedule.as_ref().unwrap();
    let rooms_only = PeriodState::room_states();
    assert!(
        zone_week.validate(&rooms_only).is_empty(),
        "{:?}",
        zone_week.validate(&rooms_only)
    );
    // /api/zones lists the same zone as /api/zones/living.
    let listed = Zone::from_json(&fixture("api-zones")[0]).unwrap();
    assert_eq!(listed, living);

    for id in 0..10 {
        let room = RoomDetail::from_json(&fixture(&format!("api-rooms-{id}"))).unwrap();
        let week = room.schedule.as_ref().unwrap();
        assert!(
            week.is_valid(&rooms_only),
            "room {id}: {:?}",
            week.validate(&rooms_only)
        );
        if living.contains_room(id) {
            assert!(
                week.same_periods(zone_week),
                "room {id} is in the zone, so it shows the zone's schedule"
            );
        } else {
            assert_eq!(room.zone, Some(ZoneName::NoZone));
            assert_eq!(room.mode, Some(RoomMode::Manual));
        }
    }
    // Weekdays have five periods, Saturday and Sunday three.
    assert_eq!(zone_week.day(Weekday::Monday).periods.len(), 5);
    assert_eq!(zone_week.day(Weekday::Saturday).periods.len(), 3);

    // State at a time, including the 1.00:00:00 end and the day boundaries.
    let mon = |s: &str| zone_week.state_at(Weekday::Monday, t(s));
    assert_eq!(mon("00:00:00"), Some(&PeriodState::Away));
    assert_eq!(mon("05:59:59"), Some(&PeriodState::Away));
    assert_eq!(mon("06:00:00"), Some(&PeriodState::AtHome));
    assert_eq!(mon("08:00:00"), Some(&PeriodState::Away));
    assert_eq!(mon("16:00:00"), Some(&PeriodState::AtHome));
    assert_eq!(mon("21:59:59"), Some(&PeriodState::AtHome));
    assert_eq!(mon("22:00:00"), Some(&PeriodState::Away));
    assert_eq!(mon("23:59:59"), Some(&PeriodState::Away));
    assert_eq!(mon("1.00:00:00"), None, "24:00 is the next day");
    // Saturday is AtHome all day from 07:00 to 22:00.
    assert_eq!(
        zone_week.state_at(Weekday::Saturday, t("06:59:59")),
        Some(&PeriodState::Away)
    );
    assert_eq!(
        zone_week.state_at(Weekday::Saturday, t("12:00:00")),
        Some(&PeriodState::AtHome)
    );
    // A Wednesday, 16:49:02, written as `systemTime` is.
    let now = Timestamp::parse("2026-11-04T16:49:02+01:00").unwrap();
    assert_eq!(
        zone_week.state_at_local(&now.local),
        Some(&PeriodState::AtHome)
    );
    // A broken copy is caught.
    let mut broken = fixture("api-zones-living");
    broken["schedule"]["monday"][1]["startTimeFromMidnight"] = json!("06:15:00");
    let broken = Zone::from_json(&broken).unwrap();
    let problems = broken.schedule.unwrap().validate(&rooms_only);
    assert_eq!(
        problems,
        vec![(
            Weekday::Monday,
            DayProblem::Gap {
                from: t("06:00:00"),
                to: t("06:15:00")
            }
        )]
    );
}

#[test]
fn the_real_alarms() {
    let list = fixture("api-alarms");
    let alarms: Vec<Alarm> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|a| Alarm::from_json(a).unwrap())
        .collect();
    let (hrv, battery) = (&alarms[0], &alarms[1]);

    assert_eq!((hrv.id, battery.id), (118, 119));
    assert_eq!(hrv.level, Some(AlarmLevel::Warning));
    assert_eq!(battery.level, Some(AlarmLevel::Notice));
    assert!(hrv.is_unread() && battery.is_unread());
    assert_eq!(hrv.created.as_ref().unwrap().zone, ZoneMark::None);
    assert_eq!(
        hrv.created.as_ref().unwrap().local.to_string(),
        "2026-10-28T03:58:07"
    );

    let node = hrv.node.as_ref().unwrap();
    assert_eq!(
        (node.kind.as_deref(), node.number, node.name.as_deref()),
        (Some("HRV"), Some(5), Some("Ventilation unit"))
    );
    assert_eq!(node.text, "HRV-005|Ventilation unit");
    let node = battery.node.as_ref().unwrap();
    assert_eq!(
        (node.kind.as_deref(), node.number, node.name.as_deref()),
        (Some("RS"), Some(7), None)
    );

    assert!(hrv.is_ventilation() && !hrv.is_battery() && !hrv.is_node_dead());
    assert!(
        battery.is_battery_low()
            && battery.is_battery()
            && !battery.is_battery_critical()
            && !battery.is_ventilation()
    );
    assert_eq!(hrv.title().as_deref(), Some("Replace airfilter."));
    assert!(
        hrv.description()
            .unwrap()
            .starts_with("The filter lifetime has expired")
    );
    // The help text is not in the table: the id.
    assert_eq!(
        hrv.help().as_deref(),
        Some("IDS_UA2_ALERTVIEWER_HRV_FILTERWARNING_HELP")
    );
    assert_eq!(battery.title().as_deref(), Some("Low battery level."));
    // Not in the table either: falls back to the id.
    assert_eq!(
        battery.description().as_deref(),
        Some("IDS_UA2_ALERTDETAILS_BATTERY_LOW_DESCRIPTION")
    );

    // The battery alarm names the room by its *name*; it is room 8.
    assert_eq!(battery.room, Some(AlarmRoom::Name("Bathroom 1".into())));
    assert_eq!(hrv.room, None);
    let rooms = rooms_from_fixture();
    assert_eq!(battery.room_id(&rooms), Some(8));
    assert_eq!(
        battery.room(&rooms).unwrap().name.as_deref(),
        Some("Bathroom 1")
    );
    assert_eq!(hrv.room_id(&rooms), None);
    assert_eq!(battery.room_id(&[]), None, "a name that is not in the list");
}

// ---------------------------------------------------------------- the stand-in, over real TLS

#[tokio::test]
async fn every_read_method_gives_what_the_fixture_says() {
    limited(async {
        let (grid, mut c) = surveyed().await;
        assert!(
            c.is_read_only(),
            "every method below works in a read-only client"
        );

        let info = c.system_info().await.unwrap();
        assert_eq!(
            info,
            SystemInfo::from_json(&fixture("api-system-info")).unwrap()
        );
        assert_eq!(info.raw, fixture("api-system-info"));
        let status = c.system_status().await.unwrap();
        assert_eq!(
            status,
            SystemStatus::from_json(&fixture("api-system-status")).unwrap()
        );
        assert_eq!(c.api_versions().await.unwrap().versions, vec![1, 2, 3, 4]);

        let rooms = c.rooms_detail().await.unwrap();
        assert!(rooms.is_complete());
        assert_eq!(rooms.items.len(), 10);
        for (room, fixture_room) in rooms
            .items
            .iter()
            .zip(fixture("api-rooms").as_array().unwrap())
        {
            assert_eq!(&room.raw, fixture_room, "the list is exactly the fixture's");
        }
        let one = c.room(8).await.unwrap();
        assert_eq!(one.raw, fixture("api-rooms-8"));
        assert_eq!(one.name.as_deref(), Some("Bathroom 1"));
        assert!(one.schedule.unwrap().is_valid(&PeriodState::room_states()));
        // The older call works on the same stand-in.
        assert_eq!(c.rooms().await.unwrap().len(), 10);

        let modes = c.modes().await.unwrap();
        assert!(modes.is_complete());
        assert_eq!(modes.items.len(), 4);
        for kind in [
            ModeKind::AtHome,
            ModeKind::Vacation,
            ModeKind::Pause,
            ModeKind::Boost,
        ] {
            let m = c.mode(&kind).await.unwrap();
            assert_eq!(m.kind, kind);
            assert_eq!(m.state, Some(ModeState::Inactive));
        }

        let alarms = c.alarms().await.unwrap();
        assert!(alarms.is_complete());
        assert_eq!(
            alarms.items.iter().map(|a| a.id).collect::<Vec<_>>(),
            vec![118, 119]
        );
        assert_eq!(c.alarm(119).await.unwrap().raw, fixture("api-alarms-119"));
        assert!(matches!(
            c.alarm(1).await,
            Err(Error::Request { status: 404, .. })
        ));

        let devices: Listing<OnOffDevice> = c.on_off_devices().await.unwrap();
        assert!(devices.items.is_empty() && devices.is_complete());
        let settings = c.temperature_settings().await.unwrap();
        assert_eq!(settings.temperature_scale, Some(TemperatureScale::Celcius));
        let zones = c.zones().await.unwrap();
        assert_eq!(zones.items.len(), 1);
        let living = c.living_zone().await.unwrap();
        assert_eq!(living.rooms.len(), 8);
        assert_eq!(living, zones.items[0]);
        assert_eq!(
            c.zone("Living").await.unwrap(),
            living,
            "the name's case does not matter"
        );
        assert!(matches!(
            c.zone("upstairs").await,
            Err(Error::Request { status: 404, .. })
        ));

        // The controller saw only body-less GETs.
        for r in grid.requests() {
            assert_eq!((r.method.as_str(), r.content), ("GET", None), "{}", r.uri);
        }
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn names_that_could_change_the_path_are_refused_before_anything_is_sent() {
    limited(async {
        let (grid, mut c) = surveyed().await;
        for bad in ["", "../system/info", "a/b", "x?y", "boost ", "bo\u{f6}st"] {
            assert!(
                matches!(c.zone(bad).await, Err(Error::InvalidValue(_))),
                "zone {bad:?}"
            );
            assert!(
                matches!(
                    c.mode(&ModeKind::Other(bad.into())).await,
                    Err(Error::InvalidValue(_))
                ),
                "mode {bad:?}"
            );
        }
        assert!(grid.requests().is_empty());
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn a_read_only_client_cannot_write_and_other_writes_are_still_unsupported_in_the_stand_in() {
    limited(async {
        let (grid, mut ro) = surveyed().await;
        let body = json!({"type": "Pause", "state": "Active"});
        assert!(matches!(
            ro.request("PUT", "/api/modes/pause", Some(&body)).await,
            Err(Error::ReadOnly)
        ));
        assert!(grid.requests().is_empty());
        ro.close().await;

        // A client that may write: the stand-in takes
        // right-shaped writes to these parts (see tests/control.rs); a wrong shape is refused with
        // the schema text and an unknown path as "Unsupported", and the state is unchanged.
        let mut rw = client(&grid, false).await;
        let wrong = json!({"nonsense": true});
        for (method, uri) in [
            ("PUT", "/api/modes/pause"),
            ("PATCH", "/api/zones/living"),
            ("PATCH", "/api/alarms/118"),
        ] {
            match rw.request(method, uri, Some(&wrong)).await {
                Err(Error::Request {
                    status: 400,
                    content,
                    ..
                }) => {
                    assert!(
                        content.unwrap()["errorMessages"][0]
                            .as_str()
                            .unwrap()
                            .starts_with("JSON content does not conform")
                    );
                }
                other => panic!("{method} {uri}: {other:?}"),
            }
        }
        match rw.request("PUT", "/api/rooms/1", Some(&body)).await {
            Err(Error::Request {
                status: 400,
                content,
                ..
            }) => assert!(
                content.unwrap()["errorMessages"][0]
                    .as_str()
                    .unwrap()
                    .starts_with("Unsupported")
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            rw.modes().await.unwrap().items[2].state,
            Some(ModeState::Inactive)
        );
        // A room can be written, and the typed read shows it.
        rw.set_room_setpoint(1, 20.5).await.unwrap();
        assert_eq!(rw.room(1).await.unwrap().setpoint_temperature(), Some(20.5));
        rw.close().await;
    })
    .await;
}

#[tokio::test]
async fn the_default_stand_in_has_no_house_and_a_small_one_can_be_given() {
    limited(async {
        let grid = start().await;
        let mut c = client(&grid, true).await;
        // Info is a tiny object (and readable), the rest is unsupported.
        let info = c.system_info().await.unwrap();
        assert_eq!(info.version.as_deref(), Some("4.2.1797"));
        assert_eq!(info.uptime, Some(TimeSpan::from_seconds(1234)));
        assert!(matches!(
            c.alarms().await,
            Err(Error::Request { status: 400, .. })
        ));
        assert!(matches!(
            c.zones().await,
            Err(Error::Request { status: 400, .. })
        ));

        grid.set_house(House::small());
        assert!(c.alarms().await.unwrap().items.is_empty());
        assert_eq!(c.modes().await.unwrap().items.len(), 4);
        assert_eq!(c.living_zone().await.unwrap().rooms, vec![0]);
        grid.update_house(|h| {
            h.alarms.push(json!({"id": 3, "level": "Error", "node": "FT-016|Towel rail", "room": "2",
                "titleTextId": "IDS_UA1_ALERTVIEWER_NODE_DEAD_ALERT", "isRead": false}));
            h.modes[1] = json!({"type": "Vacation", "state": "Planned", "startTime": "2026-11-08T08:00:00",
                "endTime": "2026-11-15T18:00:00", "startTimeUtc": "2026-11-08T07:00:00Z", "endTimeUtc": "2026-11-15T17:00:00Z"});
        });
        let alarm = c.alarm(3).await.unwrap();
        assert!(alarm.is_node_dead());
        assert_eq!(alarm.room, Some(AlarmRoom::Id(2)));
        assert_eq!(alarm.level, Some(AlarmLevel::Error));
        let vacation = c.mode(&ModeKind::Vacation).await.unwrap();
        assert!(vacation.is_planned());
        let sys = c.system_info().await.unwrap().system_time.unwrap();
        assert_eq!(vacation.start(&sys).unwrap().text, "2026-11-08T08:00:00");
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn a_list_with_a_bad_item_keeps_the_good_ones_and_says_what_it_skipped() {
    limited(async {
        let grid = start().await;
        let mut c = client(&grid, true).await;
        grid.set_answer(
            "/api/rooms",
            200,
            json!([
                {"id": 1, "name": "Hall", "ambientTemperature": 20.5},
                {"name": "no id"},
                {"id": "two"},
                7,
                {"id": 3, "name": null, "setpoint": null, "zone": "Attic", "extra": [1]},
                null,
            ]),
        );
        let rooms = c.rooms_detail().await.unwrap();
        assert_eq!(
            rooms.items.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![1, 3]
        );
        assert_eq!(rooms.items[1].name, None);
        assert_eq!(rooms.items[1].zone, Some(ZoneName::Other("Attic".into())));
        assert_eq!(
            rooms.skipped.iter().map(|s| s.index).collect::<Vec<_>>(),
            vec![1, 2, 3, 5]
        );
        assert!(rooms.skipped[0].reason.contains("id"));
        assert_eq!(rooms.skipped[0].raw, json!({"name": "no id"}));
        assert!(!rooms.is_complete());
        // The older call is not tolerant: a null name fails the whole list there.
        grid.set_answer("/api/rooms", 200, json!([{"id": 1, "name": null}]));
        assert!(matches!(c.rooms().await, Err(Error::Protocol(_))));
        assert_eq!(c.rooms_detail().await.unwrap().items.len(), 1);

        grid.set_answer(
            "/api/alarms",
            200,
            json!([{"id": 1, "level": "Doom", "room": 4}, {"level": "Warning"}, "x"]),
        );
        let alarms = c.alarms().await.unwrap();
        assert_eq!(alarms.items.len(), 1);
        assert_eq!(
            alarms.items[0].level,
            Some(AlarmLevel::Other("Doom".into()))
        );
        assert_eq!(alarms.skipped.len(), 2);

        grid.set_answer(
            "/api/modes",
            200,
            json!([{"type": "Teleport", "state": "Sideways"}, {"state": "Active"}]),
        );
        let modes = c.modes().await.unwrap();
        assert_eq!(modes.items[0].kind, ModeKind::Other("Teleport".into()));
        assert_eq!(modes.skipped.len(), 1);

        grid.set_answer(
            "/api/zones",
            200,
            json!([{"rooms": [1]}, {"name": "Up", "regulationType": "Magic"}]),
        );
        let zones = c.zones().await.unwrap();
        assert_eq!((zones.items.len(), zones.skipped.len()), (1, 1));
        assert_eq!(
            zones.items[0].regulation_type,
            Some(RoomMode::Other("Magic".into()))
        );

        // `null` is an empty list; anything else that is not a list is an error with a sentence.
        grid.set_answer("/api/alarms", 200, Value::Null);
        assert!(c.alarms().await.unwrap().items.is_empty());
        grid.set_answer("/api/alarms", 200, json!({"alarms": []}));
        assert!(matches!(c.alarms().await, Err(Error::Protocol(m)) if m.contains("alarm list")));
        grid.set_answer("/api/system/status", 200, json!([1]));
        assert!(matches!(c.system_status().await, Err(Error::Protocol(_))));
        grid.set_answer("/api/system/info", 503, json!({"errorMessages": ["busy"]}));
        assert!(matches!(
            c.system_info().await,
            Err(Error::Request { status: 503, .. })
        ));
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn unknown_values_come_through_the_whole_path_and_are_kept() {
    limited(async {
        let grid = start().await;
        let mut c = client(&grid, true).await;
        grid.set_answer(
            "/api/system/status",
            200,
            json!({"currentState": "Holiday,Boost", "outdoorTemperature": null,
            "schedule": [{"startTimeFromMidnight": "00:00:00", "endTimeFromMidnight": "1.00:00:00", "state": "Siesta"}]}),
        );
        let s = c.system_status().await.unwrap();
        assert_eq!(s.current_state, Some(HouseState::Other("Holiday".into())));
        assert_eq!(s.current_state_text.as_deref(), Some("Holiday,Boost"));
        assert_eq!(
            s.schedule.periods[0].state,
            PeriodState::Other("Siesta".into())
        );
        assert_eq!(s.outdoor_temperature, None);
        grid.set_answer(
            "/api/rooms/5",
            200,
            json!({"id": 5, "mode": "Eco", "regulationState": "Cooling", "state": "Frozen",
            "setpoint": {"type": "Smart", "temperature": 19.5}, "schedule": {"monday": [], "holiday": []}}),
        );
        let r = c.room(5).await.unwrap();
        assert_eq!(r.mode, Some(RoomMode::Other("Eco".into())));
        assert_eq!(
            r.regulation_state,
            Some(RegulationState::Other("Cooling".into()))
        );
        assert_eq!(r.state, Some(RoomState::Other("Frozen".into())));
        assert_eq!(
            r.setpoint.unwrap().kind,
            Some(SetpointType::Other("Smart".into()))
        );
        let week = r.schedule.unwrap();
        assert_eq!(week.ignored_keys, vec!["holiday".to_owned()]);
        assert!(!week.is_valid(&PeriodState::room_states()));
        grid.set_answer(
            "/api/settings/temperature",
            200,
            json!({"temperatureScale": "Fahrenheit"}),
        );
        assert_eq!(
            c.temperature_settings().await.unwrap().temperature_scale,
            Some(TemperatureScale::Other("Fahrenheit".into()))
        );
        c.close().await;
    })
    .await;
}

// ------------------------------------------------------------------------------------ overview

#[tokio::test]
async fn the_overview_is_five_requests_and_reports_each_part() {
    limited(async {
        let (grid, mut c) = surveyed().await;
        let o = c.overview().await;
        assert!(o.is_complete());
        assert_eq!(
            grid.requests()
                .iter()
                .map(|r| r.uri.as_str())
                .collect::<Vec<_>>(),
            [
                "/api/system/info",
                "/api/system/status",
                "/api/rooms",
                "/api/modes",
                "/api/alarms"
            ]
        );
        assert_eq!(grid.requests().len(), Overview::REQUESTS);
        assert_eq!(o.rooms.as_ref().unwrap().items.len(), 10);
        assert_eq!(o.alarms.as_ref().unwrap().items.len(), 2);
        assert_eq!(
            o.status.as_ref().unwrap().current_state,
            Some(HouseState::AtHome)
        );
        // The clock offset from the overview's info, with a "now" the caller supplies.
        let now = UNIX_EPOCH
            + Duration::from_secs(
                Timestamp::parse("2026-11-04T15:39:02Z")
                    .unwrap()
                    .unix_seconds() as u64,
            );
        let offset = o.info.as_ref().unwrap().clock_offset(now).unwrap();
        assert_eq!(offset, ClockOffset::from_seconds(600));
        assert_eq!(offset.to_string(), "10 min 0 s fast");

        // One part failing does not lose the others; a bad alarm is skipped, not fatal.
        grid.set_answer("/api/modes", 500, json!({"errorMessages": ["boom"]}));
        grid.set_answer("/api/alarms", 200, json!([{"id": 1}, {"oops": true}]));
        let o = c.overview().await;
        assert!(!o.is_complete());
        assert!(matches!(o.modes, Err(Error::Request { status: 500, .. })));
        assert!(o.info.is_ok() && o.status.is_ok() && o.rooms.is_ok());
        let alarms = o.alarms.unwrap();
        assert_eq!((alarms.items.len(), alarms.skipped.len()), (1, 1));
        assert_eq!(grid.requests().len(), 2 * Overview::REQUESTS);
        c.close().await;
    })
    .await;
}

#[tokio::test]
async fn an_unreachable_controller_costs_one_request_not_five() {
    limited(async {
        let grid = start().await;
        grid.seed_from_survey(&House::survey_dir()).unwrap();
        let mut c = client(&grid, true).await;
        grid.set(|s| s.peer_not_available = true);
        let o = c.overview().await;
        assert!(
            matches!(o.info, Err(Error::PeerNotAvailable(_))),
            "{:?}",
            o.info
        );
        for later in [
            o.status.map(drop),
            o.rooms.map(drop),
            o.modes.map(drop),
            o.alarms.map(drop),
        ] {
            assert!(
                matches!(&later, Err(Error::Tunnel(m)) if m.contains("not asked")),
                "{later:?}"
            );
        }
        assert_eq!(
            grid.stats().place_calls,
            1,
            "only one call to the relay was placed"
        );
        // And when it is back, the next poll works.
        grid.set(|s| s.peer_not_available = false);
        assert!(c.overview().await.is_complete());
        c.close().await;
    })
    .await;
}

// ------------------------------------------------------------------- the survey against it

#[tokio::test]
async fn the_survey_walk_against_the_seeded_stand_in_gives_the_fixtures_shapes() {
    limited(async {
        let (grid, c) = surveyed().await;
        let dir = std::env::temp_dir().join(format!("danfoss-read-model-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let walk = Walk::new(
            c,
            dir.clone(),
            Options {
                pause: Duration::ZERO,
                ..Options::default()
            },
        )
        .unwrap();
        let (report, c) = walk.run(|_| {}).await;
        c.close().await;
        assert_eq!(report.outcome, Outcome::Finished);
        assert_eq!(
            report.visits.len(),
            27,
            "the same 27 paths as the survey fixture"
        );
        for v in &report.visits {
            let name = v.path.trim_start_matches('/').replace('/', "-");
            let file = fixture_file(&name);
            assert_eq!(file["path"], v.path.as_str());
            assert_eq!(v.status, file["status"].as_i64(), "{}", v.path);
            assert_eq!(v.error, None, "{}", v.path);
            assert_eq!(
                v.shape,
                shape(&file["body"]),
                "{}: shape differs from the fixture's answer",
                v.path
            );
        }
        // /api/settings: a 400 with no body, repaired by the client, as a controller does.
        let settings = report
            .visits
            .iter()
            .find(|v| v.path == "/api/settings")
            .unwrap();
        assert_eq!(settings.status, Some(400));
        let raw =
            std::fs::read_to_string(dir.join(format!("{:03}-api-settings.raw", settings.seq)))
                .unwrap();
        assert!(
            raw.contains(r#""status":400"#) && raw.contains(r#""content":}}"#),
            "{raw}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
        for r in grid.requests() {
            assert_eq!(r.method, "GET");
        }
    })
    .await;
}

#[tokio::test]
async fn a_dead_tunnel_costs_one_attempt_and_its_retry_per_poll_not_five() {
    limited(async {
        let grid = start().await;
        grid.seed_from_survey(&House::survey_dir()).unwrap();
        let mut c = client(&grid, true).await;
        // The controller closes every tunnel without answering: the first read fails after its
        // one retry on a fresh tunnel, and the other four parts are not asked.
        grid.set(|s| s.drop_tunnel_on_requests = 1000);
        let o = c.overview().await;
        assert!(
            matches!(
                o.info,
                Err(Error::ConnectionLost(_) | Error::Timeout(_) | Error::Protocol(_))
            ),
            "{:?}",
            o.info
        );
        for later in [
            o.status.map(drop),
            o.rooms.map(drop),
            o.modes.map(drop),
            o.alarms.map(drop),
        ] {
            assert!(
                matches!(&later, Err(Error::Tunnel(m)) if m.contains("not asked")),
                "{later:?}"
            );
        }
        assert!(
            c.tunnels_opened() <= 2,
            "{} tunnels were opened",
            c.tunnels_opened()
        );
        // When the controller is back the next poll works.
        grid.set(|s| s.drop_tunnel_on_requests = 0);
        assert!(c.overview().await.is_complete());
        c.close().await;
    })
    .await;
}
