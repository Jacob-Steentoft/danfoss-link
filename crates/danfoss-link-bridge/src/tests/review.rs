//! Never hammering the relay, never hurting the program: what the bridge does when the
//! controller fails, is slow, or is flooded with commands.

use super::live::{Verdict, judge};
use super::*;

fn gaps(calls: &[Instant]) -> Vec<Duration> {
    calls.windows(2).map(|w| w[1] - w[0]).collect()
}

/// Commands of every kind for a read-only bridge: refused ones, a retained leftover, one for a
/// room that does not exist.
async fn hammer_with_commands(rig: &Rig) {
    for room in ["living_room", "kitchen"] {
        rig.command(room, "25").await;
        rig.command(room, "5").await;
    }
    rig.broker()
        .publish(Publish::text("danfoss/living_room/set", "30").retain(true));
    rig.command("garage", "20").await;
    rig.pass(secs(600)).await;
}

// -- A read-only bridge changes nothing --

#[tokio::test(start_paused = true)]
async fn a_read_only_bridge_publishes_its_state_and_writes_nothing() {
    let rig = Rig::new(true).await;
    rig.pass(secs(5)).await;
    hammer_with_commands(&rig).await;
    assert!(rig.script.writes().is_empty());
    assert_eq!(
        rig.retained("danfoss/living_room/target").as_deref(),
        Some("21")
    );
    assert!(rig.script.reads() >= 5, "it still reads");
    rig.shut_down().await;
}

// -- The relay and the controller are never asked more than the floor allows --

#[tokio::test(start_paused = true)]
async fn however_the_controller_fails_it_is_not_asked_more_than_the_floor_allows() {
    for (name, fail, per_three_hours) in [
        ("timeout", Fail::Timeout, 40),
        ("relay unreachable", Fail::Relay, 40),
        ("not on the relay", Fail::Peer, 120),
    ] {
        let rig = Rig::new(true).await;
        let before = rig.script.calls().len();
        rig.script.fail(Some(fail));
        rig.pass(secs(3 * 3600)).await;
        let calls = rig.script.calls();
        let calls = &calls[before..];
        let spacing = gaps(calls);
        assert!(
            spacing.iter().all(|g| *g >= secs(15)),
            "{name}: closer than 15 s: {spacing:?}"
        );
        assert!(
            calls.len() <= per_three_hours,
            "{name}: {} calls in three hours",
            calls.len()
        );
        // In the first minute of an outage at most four calls (15, 30 s ...).
        let first = calls[0];
        let in_first_minute = calls.iter().filter(|c| **c - first < secs(60)).count();
        assert!(in_first_minute <= 4, "{name}: {in_first_minute}");
        // After half an hour of it, calls are minutes apart (for "not on the relay", which is
        // a message on a connection that is up, at most 2.5 min).
        let late: Vec<&Duration> = spacing.iter().rev().take(5).collect();
        let floor = if fail == Fail::Peer { 100 } else { 450 };
        assert!(late.iter().all(|g| **g >= secs(floor)), "{name}: {late:?}");
        // The end of the outage is no burst: a poll a minute, never faster.
        rig.script.fail(None);
        rig.pass(secs(20 * 60)).await;
        let calls = rig.script.calls();
        let tail: Vec<Duration> = gaps(&calls).into_iter().rev().take(10).collect();
        assert!(tail.iter().all(|g| *g >= secs(59)), "{name}: {tail:?}");
        rig.shut_down().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_slow_answer_never_stacks_requests_or_causes_a_burst() {
    let rig = Rig::new(true).await;
    rig.script.with(|s| s.delay = secs(5 * 60));
    rig.pass(secs(2 * 3600)).await;
    assert_eq!(rig.script.with(|s| s.max_active), 1, "never two at once");
    let calls = rig.script.calls();
    // One poll, then a minute after the answer: 5 + 1 minutes per call.
    let slow: Vec<Duration> = gaps(&calls).into_iter().skip(1).collect();
    assert!(slow.iter().all(|g| *g >= secs(6 * 60 - 1)), "{slow:?}");
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_write_shuts_the_gate_for_the_read_back_and_every_other_call() {
    let rig = Rig::new(false).await;
    rig.pass(secs(5)).await;
    rig.script
        .with(|s| s.write_results.push_back(WriteResult::Unknown));
    rig.command("living_room", "23").await;
    let failed_at = rig.script.calls().last().copied().unwrap();
    rig.command("kitchen", "24").await;
    rig.pass(secs(600)).await;
    // Nothing at all, read-back and second command included, in the 15 seconds after the
    // write that failed.
    let soon: Vec<Duration> = rig
        .script
        .calls()
        .into_iter()
        .filter(|c| *c > failed_at && *c - failed_at < secs(15))
        .map(|c| c - failed_at)
        .collect();
    assert_eq!(soon, Vec::<Duration>::new());
    assert_eq!(rig.script.writes(), vec![(0, 23.0), (1, 24.0)]);
    rig.shut_down().await;
}

// -- It cannot hurt the rest of the program --

#[tokio::test(start_paused = true)]
async fn a_panic_in_the_bridge_is_contained_logged_and_leaves_it_down() {
    let rig = Rig::new(false).await;
    rig.pass(secs(5)).await;
    let bridge = rig.bridge.clone();
    assert!(bridge.snapshot().halted.is_none());
    rig.script.fail(Some(Fail::Panic));
    rig.pass(secs(120)).await;
    assert!(bridge.snapshot().halted.is_some());
    assert_eq!(rig.log_count_at(Level::ERROR, &["panicked"]), 1);
    let reads = rig.script.reads();
    rig.pass(secs(3600)).await;
    assert_eq!(rig.script.reads(), reads, "it stays down, not a loop");
    // The MQTT side goes on: commands are taken and ignored, nothing panics, the entities show
    // as unavailable, and it shuts down.
    bridge.write(0, 22.0);
    rig.command("living_room", "22").await;
    assert_eq!(
        rig.retained("danfoss/living_room/available").as_deref(),
        Some("offline")
    );
    assert!(!rig.ended());
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_flood_of_commands_is_bounded_in_memory_and_in_the_log() {
    let rig = Rig::new(false).await;
    rig.pass(secs(5)).await;
    let bridge = rig.bridge.clone();
    // The source is slow, so the commands pile up behind a poll.
    rig.script.with(|s| s.delay = secs(100));
    rig.pass(secs(60)).await;
    for i in 0..100_000_i32 {
        bridge.write(i64::from(i % 2), 20.0 + f64::from(i % 10) * 0.5);
    }
    assert!(bridge.pending_commands() <= 2);
    for i in 0..200 {
        rig.broker().publish(Publish::text(
            "danfoss/living_room/set",
            format!("{}", 10 + i % 5),
        ));
    }
    rig.pass(secs(5)).await;
    let lines = rig.log_count(&["floor heating: Home Assistant sets"])
        + rig.log_count(&["floor heating: Living room is at"])
        + rig.log_count(&["floor heating: a command for"]);
    assert!(lines <= 12, "{lines} lines for 200 commands");
    rig.pass(secs(120)).await;
    assert_eq!(rig.script.with(|s| s.max_active), 1);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_command_that_waited_for_an_unreachable_controller_is_dropped_not_sent_late() {
    let rig = Rig::new(false).await;
    rig.pass(secs(5)).await;
    // A long outage: the controller is tried every ten minutes by now.
    rig.script.fail(Some(Fail::Timeout));
    rig.pass(secs(40 * 60)).await;
    let calls = rig.script.calls().len();
    while rig.script.calls().len() == calls {
        rig.pass(secs(1)).await;
    }
    // A command right after a try: the next one is ten minutes away.
    rig.command("living_room", "23").await;
    rig.pass(secs(120)).await;
    assert!(rig.script.writes().is_empty());
    // It is dropped, and said so, after five minutes: not sent ten minutes late.
    rig.pass(secs(300)).await;
    assert_eq!(rig.log_count(&["dropped, not sent"]), 1);
    // The controller is back: the old command is not sent.
    rig.script.fail(None);
    rig.pass(secs(900)).await;
    assert!(rig.script.writes().is_empty(), "{:?}", rig.script.writes());
    assert_eq!(
        rig.log_count_at(Level::WARN, &["Living room: 23 was not set"]),
        1
    );
    assert_eq!(
        rig.retained("danfoss/living_room/target").as_deref(),
        Some("21")
    );
    // A command now is sent at once.
    rig.command("living_room", "22").await;
    rig.pass(secs(10)).await;
    assert_eq!(rig.script.writes(), vec![(0, 22.0)]);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_command_during_a_short_gap_is_sent_when_the_controller_is_back() {
    let rig = Rig::new(false).await;
    rig.pass(secs(5)).await;
    rig.script.fail(Some(Fail::Peer));
    rig.pass(secs(70)).await;
    rig.command("living_room", "23").await;
    rig.script.fail(None);
    rig.pass(secs(200)).await;
    assert_eq!(rig.script.writes(), vec![(0, 23.0)]);
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn shutting_down_closes_the_connection_and_stops_the_task() {
    let rig = Rig::new(true).await;
    rig.pass(secs(5)).await;
    rig.script.with(|s| s.delay = secs(1000)); // in the middle of a slow poll
    rig.pass(secs(90)).await;
    let bridge = rig.bridge.clone();
    bridge.shutdown().await;
    assert_eq!(rig.script.with(|s| s.closes), 1);
    let reads = rig.script.reads();
    rig.pass(secs(600)).await;
    assert_eq!(rig.script.reads(), reads, "nothing after the shutdown");
    rig.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn the_log_stays_small_in_a_normal_hour_and_in_a_day_of_outage() {
    within(DAY * 3, async {
        let rig = Rig::new(true).await;
        rig.pass(secs(3600)).await;
        let normal = rig.log_count(&["floor heating"]);
        // Its start, the room list and the entities.
        assert!(normal <= 8, "{normal} lines in a quiet hour");
        rig.script.fail(Some(Fail::Timeout));
        rig.pass(DAY).await;
        let timeout = rig.log_count(&["floor heating"]) - normal;
        assert!(timeout <= 40, "{timeout} lines in a day of timeouts");
        rig.script.fail(Some(Fail::Peer));
        let mark = rig.log_count(&["floor heating"]);
        rig.pass(DAY).await;
        let peer = rig.log_count(&["floor heating"]) - mark;
        assert!(peer <= 40, "{peer} lines in a day off the relay");
        // A room that starts and stops heating every minute, for two hours.
        rig.script.fail(None);
        rig.pass(secs(1200)).await;
        let mark = rig.log_count(&["heating"]);
        for i in 0..120 {
            rig.script.room(0, |r| {
                r["regulationState"] = json!(if i % 2 == 0 { "Heating" } else { "Idle" });
            });
            rig.pass(secs(60)).await;
        }
        let flapping = rig.log_count(&["heating"]) - mark;
        assert!(flapping <= 16, "{flapping} lines in two hours of flapping");
        rig.shut_down().await;
    })
    .await;
}

// -- The commands --

fn room(setpoint: f64, min: f64, max: f64) -> Room {
    serde_json::from_value(room_json(0, "Living room", Some(20.0), setpoint, min, max)).unwrap()
}

#[test]
fn a_payload_is_judged_before_anything_is_written() {
    let r = room(21.0, 5.0, 28.0);
    let cases: [(&str, Verdict); 15] = [
        ("22", Verdict::Write(22.0)),
        ("22.25", Verdict::Write(22.5)),
        ("22.24", Verdict::Write(22.0)),
        (" 22.5\n", Verdict::Write(22.5)),
        ("21", Verdict::Already(21.0)),
        ("21.2", Verdict::Already(21.0)),
        ("5", Verdict::Write(5.0)),
        ("28", Verdict::Write(28.0)),
        ("28.2", Verdict::Write(28.0)),
        ("4.8", Verdict::Write(5.0)),
        ("29", Verdict::Refuse(String::new())),
        ("4.7", Verdict::Refuse(String::new())),
        ("", Verdict::Refuse(String::new())),
        ("NaN", Verdict::Refuse(String::new())),
        ("inf", Verdict::Refuse(String::new())),
    ];
    for (payload, expected) in cases {
        let verdict = judge(payload, &r);
        match (&verdict, &expected) {
            (Verdict::Refuse(_), Verdict::Refuse(_)) => {}
            _ => assert_eq!(verdict, expected, "{payload:?}"),
        }
    }
    for refused in ["abc", "21,5", "0x10", "--3", "1e400", "-1e400", "heat", "∞"] {
        assert!(
            matches!(judge(refused, &r), Verdict::Refuse(_)),
            "{refused:?}"
        );
    }
    // A room without limits of its own: 5 to 35.
    let free: Room = serde_json::from_value(json!({"id": 3, "name": "X"})).unwrap();
    assert_eq!(judge("35", &free), Verdict::Write(35.0));
    assert!(matches!(judge("35.5", &free), Verdict::Refuse(_)));
}

#[tokio::test(start_paused = true)]
async fn a_command_for_a_room_that_is_not_there_changes_nothing() {
    let rig = Rig::new(false).await;
    rig.pass(secs(5)).await;
    rig.command("garage", "22").await;
    rig.command("living_room/extra", "22").await;
    rig.pass(secs(120)).await;
    assert!(rig.script.writes().is_empty());
    assert_eq!(rig.log_count(&["a command for `garage`"]), 1);
    rig.shut_down().await;
}
