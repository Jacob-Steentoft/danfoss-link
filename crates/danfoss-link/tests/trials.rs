//! Checks the synthetic trial fixtures (`tests/fixtures/synthetic/trials`, `trials-b`: made-up
//! answers in the shapes a controller sends while modes are active): they parse with every value
//! named, and the fake controller shows the same things. Nothing here leaves 127.0.0.1.

use danfoss_link::control::{Answer, Applied, Context, Invalid, Needs, Snapshot, Verdict, Write};
use danfoss_link::model::{
    Alarm, HouseMode, ModeKind, ModeState, RoomDetail, RoomMode, RoomState, SetpointType,
    SystemInfo, SystemStatus, TemperatureSettings, Timestamp, ZoneMark,
};
use danfoss_link::pairing::{PairingOptions, pair};
use danfoss_link::testing::{FakeGrid, GridConfig, House};
use danfoss_link::{Client, ClientOptions, Error, RelayOptions, Timeouts};
use serde_json::Value;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 15:39:02 UTC on 2026-11-04: the time when the controller's clock said 16:49:02+01:00.
const REAL_NOW: i64 = 1_793_806_742;

fn trial_file(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/synthetic/trials")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

fn survey(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/synthetic/survey")
        .join(format!("{name}.json"));
    let file: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    file["body"].clone()
}

fn no_other(what: &str, value: &impl std::fmt::Debug) {
    let text = format!("{value:?}");
    assert!(
        !text.contains("Other("),
        "{what}: a value of the real controller landed in `Other`: {text}"
    );
}

fn rooms_of(file: &str) -> Vec<RoomDetail> {
    trial_file(file)["body"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| RoomDetail::from_json(r).unwrap())
        .collect()
}

// ------------------------------------------------------------------------ the fixtures alone

#[test]
fn every_trial_file_parses_with_nothing_skipped_and_nothing_in_other() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/synthetic/trials");
    let mut seen = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let file = trial_file(&name);
        if name == "write-answers.json" {
            let mut answers = 0;
            for (key, body) in file.as_object().unwrap() {
                if key == "note" {
                    continue;
                }
                answers += 1;
                if key.starts_with("PUT /api/modes/") {
                    no_other(key, &HouseMode::from_json(body).unwrap());
                } else if key.starts_with("PATCH /api/settings/temperature") {
                    no_other(key, &TemperatureSettings::from_json(body).unwrap());
                } else if key.starts_with("PATCH /api/alarms/") {
                    no_other(key, &Alarm::from_json(body).unwrap());
                } else {
                    panic!("an answer this test does not know: {key}");
                }
            }
            assert_eq!(answers, 8);
            seen += 1;
            continue;
        }
        assert_eq!(file["status"], 200, "{name}");
        let body = &file["body"];
        let path_text = file["path"].as_str().unwrap();
        match path_text {
            "/api/rooms" => {
                let items = body.as_array().unwrap();
                assert_eq!(items.len(), 10);
                for room in items {
                    // `from_json` fails only for a room with no id: nothing is skipped.
                    no_other(&name, &RoomDetail::from_json(room).unwrap());
                }
            }
            "/api/modes" => {
                let items = body.as_array().unwrap();
                assert_eq!(items.len(), 4);
                for m in items {
                    no_other(&name, &HouseMode::from_json(m).unwrap());
                }
            }
            "/api/modes/vacation" => no_other(&name, &HouseMode::from_json(body).unwrap()),
            "/api/system/status" => {
                let s = SystemStatus::from_json(body).unwrap();
                assert!(s.schedule.unreadable.is_empty());
                no_other(&name, &s);
            }
            other => panic!("{name}: a path this test does not know: {other}"),
        }
        seen += 1;
    }
    assert_eq!(seen, 8, "a file was added or lost");
}

#[test]
fn the_new_values_have_names() {
    let paused = rooms_of("paused-api-rooms.json");
    assert!(paused.iter().all(|r| {
        r.mode == Some(RoomMode::Pause)
            && r.state == Some(RoomState::Pause)
            && r.setpoint.as_ref().and_then(|s| s.kind.clone()) == Some(SetpointType::Fixed)
            && r.setpoint_temperature() == Some(6.0)
            && r.is_paused()
    }));
    // The Manual bathrooms are `Pause` too, and keep their regulation type.
    let bathroom = paused.iter().find(|r| r.id == 8).unwrap();
    assert_eq!(
        bathroom.regulation.as_ref().unwrap().kind,
        Some(RoomMode::Manual)
    );

    let planned = rooms_of("vacation-planned-api-rooms.json");
    assert!(
        planned
            .iter()
            .all(|r| r.state == Some(RoomState::Vacation) && !r.is_paused())
    );
    // A planned vacation changed no target: the same as the survey.
    for r in &planned {
        let surveyed = RoomDetail::from_json(&survey(&format!("api-rooms-{}", r.id))).unwrap();
        assert_eq!(r.setpoint_temperature(), surveyed.setpoint_temperature());
        assert_eq!(r.mode, surveyed.mode);
    }

    let status =
        SystemStatus::from_json(&trial_file("paused-api-system-status.json")["body"]).unwrap();
    assert_eq!(
        status.current_state,
        Some(danfoss_link::model::HouseState::Pause)
    );
    let status =
        SystemStatus::from_json(&trial_file("vacation-planned-api-system-status.json")["body"])
            .unwrap();
    assert_eq!(
        status.current_state,
        Some(danfoss_link::model::HouseState::AtHome)
    );

    let modes: Vec<HouseMode> = trial_file("paused-api-modes.json")["body"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| HouseMode::from_json(m).unwrap())
        .collect();
    let pause = modes.iter().find(|m| m.kind == ModeKind::Pause).unwrap();
    assert_eq!(pause.state, Some(ModeState::Active));
    assert!(pause.is_active() && pause.start_time.is_some() && pause.end_time.is_some());
    let vacation =
        HouseMode::from_json(&trial_file("vacation-planned-api-modes-vacation.json")["body"])
            .unwrap();
    assert_eq!(vacation.state, Some(ModeState::Planned));
    assert!(vacation.is_planned());
}

#[test]
fn mode_times_are_the_controllers_clock_and_come_out_as_real_time() {
    let info = SystemInfo::from_json(&survey("api-system-info")).unwrap();
    let sys = info.system_time.clone().unwrap();
    let clock = danfoss_link::control::Clock::new(sys.clone(), REAL_NOW);
    let pause = HouseMode::from_json(&trial_file("write-answers.json")["PUT /api/modes/pause {endTime:2026-11-04T18:53:00,state:Active,type:Pause}"]).unwrap();
    // No zone in the text; the zone is the controller's (+01:00).
    assert_eq!(pause.end_time.as_ref().unwrap().zone, ZoneMark::None);
    let end = pause.end(&sys).unwrap();
    assert_eq!(end.zone, ZoneMark::Offset(3600));
    // 18:53:00 on a clock that is 10 min fast is 18:43:00 here, 17:43:00 UTC.
    let real = Timestamp::parse("2026-11-04T17:43:00Z")
        .unwrap()
        .unix_seconds();
    assert_eq!(clock.real_from_mode_time(&end), real);
    // The vacation fixture: 08:00 local on 2026-12-11 was written as 08:10.
    let vacation =
        HouseMode::from_json(&trial_file("vacation-planned-api-modes-vacation.json")["body"])
            .unwrap();
    let start = clock.real_from_mode_time(&vacation.start(&sys).unwrap());
    assert_eq!(
        start,
        Timestamp::parse("2026-12-11T08:00:00+01:00")
            .unwrap()
            .unix_seconds()
    );
}

// ----------------------------------------------------------------------- what to refuse

fn snapshot_of(file: &str) -> Snapshot {
    let mut s = Snapshot::empty(REAL_NOW);
    s.info = Some(SystemInfo::from_json(&survey("api-system-info")).unwrap());
    s.rooms = rooms_of(file);
    s
}

#[test]
fn a_target_is_refused_while_the_house_is_paused_but_not_while_a_vacation_is_only_planned() {
    let ctx = Context::new(snapshot_of("paused-api-rooms.json"), REAL_NOW);
    let w = Write::RoomTarget {
        room: 9,
        celsius: 21.5,
    };
    let why = w.request(&ctx).unwrap_err();
    assert_eq!(why, Invalid::HousePaused(9));
    assert!(why.to_string().contains("the house is paused"), "{why}");
    // Not a pause: the room's `state` is `Vacation` a month ahead, and the target is written as usual.
    let ctx = Context::new(snapshot_of("vacation-planned-api-rooms.json"), REAL_NOW);
    let p = w.request(&ctx).unwrap();
    assert_eq!(
        p.body,
        serde_json::json!({"id": 9, "setpoint": {"temperature": 21.5}})
    );
    // Nothing else changed: other writes were never looking at the pause.
    let ctx = Context::new(snapshot_of("paused-api-rooms.json"), REAL_NOW);
    assert!(
        Write::RoomTemperatures {
            room: 9,
            at_home: Some(21.5),
            away: None,
            manual: None
        }
        .request(&ctx)
        .is_ok()
    );
}

// ------------------------------------------------------------------------- the stand-in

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

async fn surveyed() -> (FakeGrid, Client) {
    let grid = FakeGrid::start(GridConfig {
        reusable_code: true,
        ..GridConfig::default()
    })
    .await
    .unwrap();
    grid.seed_from_survey(&House::survey_dir()).unwrap();
    let creds = pair(
        "0012-3456-7890",
        "Test App",
        &PairingOptions {
            relay: relay_for(&grid),
        },
    )
    .await
    .unwrap();
    let client = Client::new(
        creds,
        ClientOptions {
            relay: relay_for(&grid),
            ..ClientOptions::default()
        },
    );
    (grid, client)
}

fn real_now() -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(REAL_NOW as u64)
}

async fn send(c: &mut Client, w: &Write) -> (Snapshot, Applied) {
    let before = c
        .read_snapshot(&Needs::everything(), real_now())
        .await
        .unwrap();
    let mut ctx = Context::new(before.clone(), REAL_NOW);
    ctx.allow_open_ended_pause = true;
    ctx.allow_open_ended_vacation = true;
    let applied = c
        .apply(w, &ctx)
        .await
        .unwrap_or_else(|e| panic!("{w:?}: {e} {:?}", e.rejection_text()));
    (before, applied)
}

fn mode_of(a: &Applied) -> HouseMode {
    match a.answer() {
        Answer::Mode(m) => m,
        other => panic!("not a mode: {other:?}"),
    }
}

#[tokio::test]
async fn a_planned_vacation_shows_vacation_in_every_room_with_targets_unchanged_and_cancel_restores()
 {
    let (grid, mut c) = surveyed().await;
    let (rooms0, house0) = (grid.rooms(), grid.house().unwrap());
    let start = Timestamp::parse("2026-12-11T08:00:00+01:00")
        .unwrap()
        .unix_seconds();
    let (_, applied) = send(
        &mut c,
        &Write::VacationPlan {
            start_unix: start,
            end_unix: start + 86_400,
        },
    )
    .await;
    // [seen] the answer: the mode, `Planned`, times on the controller's clock (08:10, no zone).
    let m = mode_of(&applied);
    assert_eq!(m.state, Some(ModeState::Planned));
    assert_eq!(applied.content["startTime"], "2026-12-11T08:10:00");
    assert_eq!(applied.content["endTime"], "2026-12-12T08:10:00");
    // [seen] every room says `Vacation`; targets, modes and the house state are as they were.
    let now = grid.rooms();
    for (before, after) in rooms0.iter().zip(&now) {
        assert_eq!(after["state"], "Vacation");
        let mut a = after.clone();
        a["state"] = before["state"].clone();
        assert_eq!(&a, before);
    }
    assert_eq!(grid.house().unwrap().status, house0.status);
    // A target can still be written while it is planned.
    c.rooms().await.unwrap();
    c.set_room_setpoint(9, 21.5).await.unwrap();
    assert_eq!(grid.rooms()[9]["setpoint"]["temperature"], 21.5);
    c.set_room_setpoint(9, 20.0).await.unwrap();
    // [seen] cancelling gives exactly the state from before.
    let (_, applied) = send(&mut c, &Write::VacationCancel).await;
    assert_eq!(mode_of(&applied).state, Some(ModeState::Inactive));
    assert_eq!(grid.rooms(), rooms0);
    assert_eq!(grid.house().unwrap(), house0);
}

#[tokio::test]
async fn a_pause_holds_every_room_at_the_pause_temperature_and_resume_restores_exactly() {
    let (grid, mut c) = surveyed().await;
    let (rooms0, house0) = (grid.rooms(), grid.house().unwrap());
    let (_, applied) = send(
        &mut c,
        &Write::PauseStart {
            end_unix: Some(REAL_NOW + 600),
        },
    )
    .await;
    // [seen] `Active`, a start (the controller's now) and the end asked for, both without a zone.
    let m = mode_of(&applied);
    assert_eq!(m.state, Some(ModeState::Active));
    assert_eq!(applied.content["startTime"], "2026-11-04T16:49:02");
    assert_eq!(applied.content["endTime"], "2026-11-04T16:59:00");
    for room in grid.rooms() {
        // Manual rooms too.
        assert_eq!(room["mode"], "Pause");
        assert_eq!(room["state"], "Pause");
        assert_eq!(room["setpoint"]["temperature"], 6.0);
        assert_eq!(room["setpoint"]["type"], "Fixed");
    }
    assert_eq!(grid.house().unwrap().status["currentState"], "Pause");
    // `Client::set_room_setpoint` refuses locally, and sends nothing.
    let writes = grid.writes().len();
    c.rooms().await.unwrap();
    let err = c.set_room_setpoint(9, 21.5).await.unwrap_err();
    assert!(matches!(err, Error::InvalidValue(_)), "{err:?}");
    assert!(err.to_string().contains("the house is paused"), "{err}");
    assert_eq!(grid.writes().len(), writes);
    // So does a `Write` checked against a snapshot.
    let snap = c
        .read_snapshot(&Needs::everything(), real_now())
        .await
        .unwrap();
    let ctx = Context::new(snap, REAL_NOW);
    assert_eq!(
        Write::RoomTarget {
            room: 9,
            celsius: 21.5
        }
        .request(&ctx),
        Err(Invalid::HousePaused(9))
    );
    // [seen] resume: every room as it was, and the house state too.
    let (_, applied) = send(&mut c, &Write::PauseResume).await;
    assert_eq!(mode_of(&applied).state, Some(ModeState::Inactive));
    assert_eq!(grid.rooms(), rooms0);
    assert_eq!(grid.house().unwrap(), house0);
    // The next room list shows it, and a target is sent again.
    c.rooms().await.unwrap();
    c.set_room_setpoint(9, 21.5).await.unwrap();
}

#[tokio::test]
async fn home_now_answers_active_with_a_start_and_the_end_the_controller_chose() {
    let (grid, mut c) = surveyed().await;
    let (rooms0, house0) = (grid.rooms(), grid.house().unwrap());
    let living = vec![0, 1, 2, 3, 5, 6, 7, 9];
    let (_, applied) = send(
        &mut c,
        &Write::HomeNow {
            rooms: living.clone(),
        },
    )
    .await;
    let m = mode_of(&applied);
    assert!(m.is_active());
    assert_eq!(m.rooms, Some(living));
    // The stand-in's clock reads 16:49:02, an at-home period (16:00 to 22:00): the end is 06:00 the
    // next morning.
    assert_eq!(applied.content["startTime"], "2026-11-04T16:49:02");
    assert_eq!(applied.content["endTime"], "2026-11-05T06:00:00");
    let (_, applied) = send(&mut c, &Write::HomeNowStop).await;
    assert_eq!(mode_of(&applied).state, Some(ModeState::Inactive));
    assert_eq!(grid.rooms(), rooms0);
    assert_eq!(grid.house().unwrap(), house0);
}

/// What an answer must look like.
type Shape = fn(&Answer) -> bool;

#[tokio::test]
async fn a_write_answers_with_the_object_afterwards_and_that_answer_can_be_checked_like_a_read() {
    let (grid, mut c) = surveyed().await;
    let cases: Vec<(Write, Shape)> = vec![
        (
            Write::RoomTarget {
                room: 9,
                celsius: 21.5,
            },
            |a| matches!(a, Answer::Room(r) if r.id == 9 && r.setpoint_temperature() == Some(21.5) && r.schedule.is_some()),
        ),
        (
            Write::RoomTemperatures {
                room: 9,
                at_home: Some(22.0),
                away: None,
                manual: None,
            },
            |a| matches!(a, Answer::Room(r) if r.regulation.as_ref().unwrap().at_home_setpoint == Some(22.0)),
        ),
        (
            Write::ZoneMode {
                mode: danfoss_link::control::RegulationType::Schedule,
            },
            |a| matches!(a, Answer::Zone(z) if z.name == "Living" && z.rooms.len() == 8),
        ),
        (
            Write::AlarmRead {
                id: 119,
                read: true,
            },
            |a| matches!(a, Answer::Alarm(al) if al.id == 119 && al.is_read == Some(true)),
        ),
        (
            Write::VacationTemperature { celsius: 15.5 },
            |a| matches!(a, Answer::Settings(s) if s.vacation_temperature.as_ref().unwrap().setpoint == Some(15.5)),
        ),
        (
            Write::HomeNowStop,
            |a| matches!(a, Answer::Mode(m) if m.state == Some(ModeState::Inactive)),
        ),
    ];
    for (w, shape) in cases {
        let (before, applied) = send(&mut c, &w).await;
        assert!(shape(&applied.answer()), "{w:?}: {:?}", applied.answer());
        // The answer alone, put where a read would be, shows the write (unless nothing changed).
        let shown = w.verify(&applied.read_back_from_answer(&before));
        assert_eq!(shown, Verdict::TookEffect, "{w:?}");
    }
    // An answer with no body is `Empty`, and changes nothing about the read.
    let applied = Applied {
        request: danfoss_link::control::PlannedRequest {
            method: "PATCH",
            path: "/api/onoffdevices/1".into(),
            body: Value::Null,
        },
        status: 200,
        content: Value::Null,
    };
    assert_eq!(applied.answer(), Answer::Empty);
    let snap = Snapshot::empty(1);
    assert_eq!(applied.read_back_from_answer(&snap), snap);
    drop(grid);
}

// ------------------------------------------------------- modes and settings (trials-b)

fn trial_b(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/synthetic/trials-b")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

#[test]
fn every_file_of_the_fourth_round_parses_with_nothing_skipped_and_nothing_in_other() {
    use danfoss_link::model::Zone;
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/synthetic/trials-b");
    let mut seen = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        let file = trial_b(&name);
        if name == "write-answers.json" {
            for (key, body) in file.as_object().unwrap() {
                if key.starts_with("PUT /api/modes/") && body.get("type").is_some() {
                    no_other(key, &HouseMode::from_json(body).unwrap());
                } else if key.starts_with("PATCH /api/settings/temperature") {
                    no_other(key, &TemperatureSettings::from_json(body).unwrap());
                }
            }
            seen += 1;
            continue;
        }
        assert_eq!(file["status"], 200, "{name}");
        let body = &file["body"];
        match file["path"].as_str().unwrap() {
            "/api/rooms" => {
                assert_eq!(body.as_array().unwrap().len(), 10);
                for r in body.as_array().unwrap() {
                    no_other(&name, &RoomDetail::from_json(r).unwrap());
                }
            }
            "/api/modes" => {
                for m in body.as_array().unwrap() {
                    no_other(&name, &HouseMode::from_json(m).unwrap());
                }
            }
            "/api/system/status" => no_other(&name, &SystemStatus::from_json(body).unwrap()),
            "/api/settings/temperature" => {
                no_other(&name, &TemperatureSettings::from_json(body).unwrap());
            }
            "/api/zones/living" => no_other(&name, &Zone::from_json(body).unwrap()),
            other => panic!("{name}: {other}"),
        }
        seen += 1;
    }
    assert_eq!(seen, 31);
}

#[test]
fn the_house_state_can_be_a_list_and_a_zone_on_manual_has_no_schedule_in_the_status() {
    use danfoss_link::model::HouseState;
    let s = SystemStatus::from_json(&serde_json::json!({"currentState": "AtHome, Boost"})).unwrap();
    assert!(s.is_boost());
    assert_eq!(s.base_state(), Some(&HouseState::AtHome));
    assert_eq!(s.states, vec![HouseState::AtHome, HouseState::Boost]);
    assert_eq!(s.current_state_text.as_deref(), Some("AtHome, Boost"));
    let s = SystemStatus::from_json(&serde_json::json!({"currentState": "AtHome, Party"})).unwrap();
    assert_eq!(s.states[1], HouseState::Other("Party".into()));
    let manual =
        SystemStatus::from_json(&trial_b("zone-manual-api-system-status.json")["body"]).unwrap();
    assert_eq!(manual.base_state(), Some(&HouseState::Manual));
    assert!(!manual.is_boost());
    assert!(manual.schedule.periods.is_empty() && manual.normal_schedule.periods.is_empty());
    let open = trial_b("vacation-open-api-rooms.json");
    for r in open["body"].as_array().unwrap() {
        let r = RoomDetail::from_json(r).unwrap();
        assert_eq!(r.mode, Some(RoomMode::Vacation));
        assert_eq!(r.state, Some(RoomState::Vacation));
        assert!(r.is_paused(), "Fixed setpoint: not writable");
        assert_eq!(r.setpoint_temperature(), Some(16.0));
    }
}

#[tokio::test]
async fn the_stand_in_shows_what_the_fourth_round_showed() {
    let (grid, mut c) = surveyed().await;
    let (rooms0, house0) = (grid.rooms(), grid.house().unwrap());
    // Boost: two hours, the rooms untouched, the house state a list; stop restores.
    let (_, applied) = send(&mut c, &Write::BoostStart).await;
    let m = mode_of(&applied);
    assert!(m.is_active());
    assert_eq!(applied.content["startTime"], "2026-11-04T16:49:02");
    assert_eq!(applied.content["endTime"], "2026-11-04T18:49:02");
    assert_eq!(grid.rooms(), rooms0);
    assert_eq!(
        grid.house().unwrap().status["currentState"],
        "AtHome, Boost"
    );
    send(&mut c, &Write::BoostStop).await;
    assert_eq!(
        (grid.rooms(), grid.house().unwrap()),
        (rooms0.clone(), house0.clone())
    );
    // An open-ended vacation: every room Vacation/Vacation, 16, Fixed; house state Vacation.
    let (_, applied) = send(&mut c, &Write::VacationNow).await;
    assert!(applied.content.get("endTime").is_none());
    for r in grid.rooms() {
        assert_eq!(
            (r["mode"].as_str(), r["state"].as_str()),
            (Some("Vacation"), Some("Vacation"))
        );
        assert_eq!(r["setpoint"]["temperature"], 16.0);
        assert_eq!(r["setpoint"]["type"], "Fixed");
    }
    assert_eq!(grid.house().unwrap().status["currentState"], "Vacation");
    send(&mut c, &Write::VacationCancel).await;
    assert_eq!(
        (grid.rooms(), grid.house().unwrap()),
        (rooms0.clone(), house0.clone())
    );
    // The zone on Manual: rooms on their manual temperatures, the status without schedules.
    send(
        &mut c,
        &Write::ZoneMode {
            mode: danfoss_link::control::RegulationType::Manual,
        },
    )
    .await;
    let h = grid.house().unwrap();
    assert_eq!(h.status["currentState"], "Manual");
    assert!(h.status.get("schedule").is_none() && h.status.get("normalSchedule").is_none());
    let room9 = &grid.rooms()[9];
    assert_eq!(room9["mode"], "Manual");
    assert_eq!(
        room9["setpoint"]["temperature"],
        room9["regulation"]["manualSetpoint"]
    );
    // (The overview of the status still reads: no schedule is not an error.)
    send(
        &mut c,
        &Write::ZoneMode {
            mode: danfoss_link::control::RegulationType::Schedule,
        },
    )
    .await;
    assert_eq!((grid.rooms(), grid.house().unwrap()), (rooms0, house0));
}
