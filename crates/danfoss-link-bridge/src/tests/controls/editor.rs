//! The schedule editor (dropdowns and a Save button, see `schedule_editor`) against the stand-in
//! controller: what the dropdowns show, that choosing changes only the draft, and that Save is
//! one request through the same path as a typed day. What the controller has is read from the
//! fixture.

use super::schedule::{ZONE, day_json, hhmm, periods_of, room_week, shown, zone_week};
use super::*;
use crate::schedule_entities::{Group, format_periods};
use danfoss_link::model::Weekday;

/// `danfoss/<room>` of a room's editor (its entities are `.../editor_<what>`).
fn room_base(id: i64) -> String {
    format!("danfoss/{}", slug_of(id))
}

/// The topic of an editor entity: `danfoss/_system/living_zone_editor_<what>` or
/// `danfoss/<room>/editor_<what>`.
fn zone_editor(what: &str) -> String {
    format!("{ZONE}_editor_{what}")
}

fn room_editor(id: i64, what: &str) -> String {
    format!("{}/editor_{what}", room_base(id))
}

/// The fixture's at-home periods of the living zone's Monday (what the weekdays load from).
fn weekday_periods() -> Vec<(u32, u32)> {
    let periods = periods_of(&zone_week(), Weekday::Monday);
    assert_eq!(
        periods.len(),
        2,
        "two at-home periods on a weekday: {periods:?}"
    );
    periods
}

impl World {
    async fn editors_shown(&self) {
        self.settled().await;
        self.eventually("the editors are shown", |w| {
            w.state(&zone_editor("draft")).is_some()
                && w.state(&room_editor(BATH_A, "draft")).is_some()
                && w.state(&room_editor(BATH_B, "draft")).is_some()
        })
        .await;
    }

    fn draft_attributes(&self, topic: &str) -> Value {
        self.broker
            .retained_json(&format!("{topic}_attributes"))
            .expect("the draft's attributes")
    }
}

#[tokio::test]
async fn the_editor_starts_on_the_weekdays_with_the_controllers_periods() {
    within(secs(120), async {
        let world = World::ready().await;
        world.editors_shown().await;
        let periods = weekday_periods();
        let draft = format_periods(&periods);
        for (topic, value) in [
            ("days", "Weekdays".to_owned()),
            ("from_1", hhmm(periods[0].0)),
            ("to_1", hhmm(periods[0].1)),
            ("from_2", hhmm(periods[1].0)),
            ("to_2", hhmm(periods[1].1)),
            ("from_3", "-".to_owned()),
            ("to_3", "-".to_owned()),
            ("draft", draft.clone()),
        ] {
            assert_eq!(world.state(&zone_editor(topic)), Some(value), "{topic}");
        }
        assert_eq!(draft, shown(&zone_week(), Group::Weekdays));
        assert_eq!(
            world.draft_attributes(&zone_editor("draft")),
            json!({"days": "Weekdays", "valid": true, "changed": false})
        );
        assert_eq!(
            world.state(&room_editor(BATH_A, "from_1")),
            Some(hhmm(periods_of(&room_week(BATH_A), Weekday::Monday)[0].0))
        );
        assert_eq!(
            world.state(&room_editor(BATH_B, "to_2")),
            Some(hhmm(periods_of(&room_week(BATH_B), Weekday::Monday)[1].1))
        );
        assert!(world.writes().is_empty());
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn choosing_changes_only_the_draft_and_save_sends_one_day() {
    within(secs(120), async {
        let world = World::ready().await;
        world.editors_shown().await;
        let tuesday = periods_of(&zone_week(), Weekday::Tuesday);
        assert_eq!(tuesday.len(), 2, "{tuesday:?}");
        assert!(
            tuesday[1].0 >= 9 * 60 && tuesday[0] != (6 * 60, 9 * 60),
            "{tuesday:?}"
        );
        let wanted = [(6 * 60, 9 * 60), tuesday[1]];
        let text = format_periods(&wanted);
        world.say(&format!("{}/set", zone_editor("days")), "Tuesday");
        world.shows(&zone_editor("days"), "Tuesday").await;
        world.say(&format!("{}/set", zone_editor("from_1")), "06:00");
        world.say(&format!("{}/set", zone_editor("to_1")), "09:00");
        world.shows(&zone_editor("draft"), &text).await;
        assert_eq!(
            world.draft_attributes(&zone_editor("draft")),
            json!({"days": "Tuesday", "valid": true, "changed": true})
        );
        // Nothing is sent, nothing else shows it.
        world.quiet().await;
        assert!(world.writes().is_empty());
        assert_eq!(
            world.zone("tuesday"),
            Some(shown(&zone_week(), Group::Day(Weekday::Tuesday)))
        );
        world.say(&format!("{}/set", zone_editor("save")), "PRESS");
        world.shows(&format!("{ZONE}_tuesday"), &text).await;
        assert_eq!(
            world.writes(),
            vec![patch(
                "/api/zones/living",
                json!({"name": "Living", "schedule": {"tuesday": day_json(&wanted)}})
            )]
        );
        let attributes = world.last_command_is("done").await;
        assert_eq!(
            attributes["command"],
            json!(format!("set the living zone's Tuesday to at home {text}"))
        );
        // The draft is unchanged against the controller now, and clean: an edit made elsewhere
        // (the text of Tuesday) is loaded into it.
        world
            .eventually("the draft is unchanged", |w| {
                w.broker
                    .retained_json(&format!("{}_attributes", zone_editor("draft")))
                    .is_some_and(|a| a["changed"] == false)
            })
            .await;
        world.say(&format!("{ZONE}_tuesday/set"), "8-10");
        world.shows(&zone_editor("from_1"), "08:00").await;
        world.shows(&zone_editor("to_1"), "10:00").await;
        world.shows(&zone_editor("from_2"), "-").await;
        world.shows(&zone_editor("draft"), "08:00-10:00").await;
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn saving_the_weekdays_is_one_request_with_five_days() {
    within(secs(120), async {
        let world = World::ready().await;
        world.editors_shown().await;
        weekday_periods();
        // The second period is dropped: both of its ends are cleared.
        world.say(&format!("{}/set", zone_editor("from_1")), "07:00");
        world.say(&format!("{}/set", zone_editor("to_1")), "09:00");
        world.say(&format!("{}/set", zone_editor("from_2")), "-");
        world.say(&format!("{}/set", zone_editor("to_2")), "-");
        world.shows(&zone_editor("draft"), "07:00-09:00").await;
        world.say(&format!("{}/set", zone_editor("save")), "PRESS");
        world
            .shows(&format!("{ZONE}_weekdays"), "07:00-09:00")
            .await;
        let one_day = day_json(&[(7 * 60, 9 * 60)]);
        assert_eq!(
            world.writes(),
            vec![patch(
                "/api/zones/living",
                json!({"name": "Living", "schedule": {
                    "monday": one_day, "tuesday": one_day, "wednesday": one_day,
                    "thursday": one_day, "friday": one_day}})
            )]
        );
        assert_eq!(
            world.zone("weekend"),
            Some(shown(&zone_week(), Group::Weekend))
        );
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_draft_that_is_not_valid_sends_nothing_and_says_why() {
    within(secs(120), async {
        let world = World::ready().await;
        world.editors_shown().await;
        let periods = weekday_periods();
        assert!(periods[0].0 > 15, "{periods:?}");
        world.say(&format!("{}/set", zone_editor("to_2")), "-");
        world.shows(&zone_editor("draft"), "not valid").await;
        assert_eq!(
            world.draft_attributes(&zone_editor("draft")),
            json!({"days": "Weekdays", "valid": false, "changed": true,
                "problem": "Period 2 needs both a start and an end."})
        );
        world.say(&format!("{}/set", zone_editor("save")), "PRESS");
        let attributes = world.last_command_is("refused").await;
        assert_eq!(
            attributes["detail"],
            "Period 2 needs both a start and an end."
        );
        assert_eq!(
            attributes["command"],
            "set the living zone's weekdays to the editor's draft"
        );
        // Overlap (period 2 now starts where period 1 does), and an end before a start.
        world.say(&format!("{}/set", zone_editor("to_2")), &hhmm(periods[1].1));
        world.say(
            &format!("{}/set", zone_editor("from_2")),
            &hhmm(periods[0].0),
        );
        world
            .eventually("the overlap is said", |w| {
                w.broker
                    .retained_json(&format!("{}_attributes", zone_editor("draft")))
                    .is_some_and(|a| a["problem"] == "Periods 1 and 2 overlap.")
            })
            .await;
        world.say(&format!("{}/set", zone_editor("to_1")), "00:15");
        world
            .eventually("the order is said", |w| {
                w.broker
                    .retained_json(&format!("{}_attributes", zone_editor("draft")))
                    .is_some_and(|a| a["problem"] == "Period 1 ends before it starts.")
            })
            .await;
        world.quiet().await;
        assert!(world.writes().is_empty());
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn an_unchanged_draft_is_already_so_and_a_value_that_is_no_option_is_ignored() {
    within(secs(120), async {
        let world = World::ready().await;
        world.editors_shown().await;
        let periods = weekday_periods();
        world.say(&format!("{}/set", zone_editor("save")), "PRESS");
        world
            .eventually("said that nothing is to be done", |w| {
                w.log.count(&["so already"]) == 1
            })
            .await;
        world.last_command_is("done").await;
        // Not an option: the state stays, a line says so.
        world.say(&format!("{}/set", zone_editor("to_1")), "25:00");
        world.say(&format!("{}/set", zone_editor("days")), "Someday");
        world.say(&format!("{}/set", zone_editor("from_1")), "24:00");
        world
            .eventually("the lines", |w| {
                w.log.count(&["not one of the options"]) == 3
            })
            .await;
        assert_eq!(world.state(&zone_editor("to_1")), Some(hhmm(periods[0].1)));
        assert_eq!(
            world.state(&zone_editor("days")).as_deref(),
            Some("Weekdays")
        );
        assert_eq!(
            world.state(&zone_editor("from_1")),
            Some(hhmm(periods[0].0))
        );
        assert!(world.writes().is_empty());
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_new_reading_does_not_overwrite_a_draft_that_is_being_edited_and_other_days_drop_it() {
    within(secs(120), async {
        let world = World::ready().await;
        world.editors_shown().await;
        let periods = weekday_periods();
        assert!(
            periods[0].0 != 6 * 60 + 30 && 6 * 60 + 30 < periods[0].1,
            "{periods:?}"
        );
        world.say(&format!("{}/set", zone_editor("from_1")), "06:30");
        world.shows(&zone_editor("from_1"), "06:30").await;
        // An edit of Monday elsewhere (the text) is a new reading of the controller.
        world.say(&format!("{ZONE}_monday/set"), "10-11");
        world.shows(&format!("{ZONE}_monday"), "10:00-11:00").await;
        world.quiet().await;
        assert_eq!(
            world.state(&zone_editor("from_1")).as_deref(),
            Some("06:30")
        );
        assert_eq!(world.state(&zone_editor("to_1")), Some(hhmm(periods[0].1)));
        assert_eq!(
            world.state(&zone_editor("from_2")),
            Some(hhmm(periods[1].0))
        );
        // Choosing other days loads them (the draft of the weekdays is gone); the weekdays now
        // differ, and loading the weekdays again shows Monday's periods and "changed".
        let saturday = periods_of(&zone_week(), Weekday::Saturday);
        world.say(&format!("{}/set", zone_editor("days")), "Saturday");
        world
            .shows(&zone_editor("from_1"), &hhmm(saturday[0].0))
            .await;
        world
            .shows(&zone_editor("to_1"), &hhmm(saturday[0].1))
            .await;
        world.say(&format!("{}/set", zone_editor("days")), "Weekdays");
        world.shows(&zone_editor("from_1"), "10:00").await;
        world.shows(&zone_editor("to_1"), "11:00").await;
        world
            .eventually("changed, as the days differ", |w| {
                w.broker
                    .retained_json(&format!("{}_attributes", zone_editor("draft")))
                    .is_some_and(|a| a["changed"] == true && a["valid"] == true)
            })
            .await;
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn each_bathroom_editor_writes_to_its_own_room() {
    within(secs(120), async {
        let world = World::ready().await;
        world.editors_shown().await;
        // The first room in no zone: the weekend ends at 21:00.
        let weekend = periods_of(&room_week(BATH_A), Weekday::Saturday);
        assert!(
            weekend.len() == 1 && weekend[0].0 < 21 * 60 && weekend[0].1 != 21 * 60,
            "{weekend:?}"
        );
        let wanted = [(weekend[0].0, 21 * 60)];
        world.say(&format!("{}/set", room_editor(BATH_A, "days")), "Weekend");
        world
            .shows(&room_editor(BATH_A, "to_1"), &hhmm(weekend[0].1))
            .await;
        world.say(&format!("{}/set", room_editor(BATH_A, "to_1")), "21:00");
        world
            .shows(&room_editor(BATH_A, "draft"), &format_periods(&wanted))
            .await;
        world.say(&format!("{}/set", room_editor(BATH_A, "save")), "PRESS");
        world
            .shows(
                &format!("{}/schedule_weekend", room_base(BATH_A)),
                &format_periods(&wanted),
            )
            .await;
        assert_eq!(
            world.writes(),
            vec![patch(
                &format!("/api/rooms/{BATH_A}"),
                json!({"id": BATH_A, "schedule": {
                    "saturday": day_json(&wanted), "sunday": day_json(&wanted)}})
            )]
        );
        // The other: Friday keeps only its second period.
        let friday = periods_of(&room_week(BATH_B), Weekday::Friday);
        assert_eq!(friday.len(), 2, "{friday:?}");
        world.say(&format!("{}/set", room_editor(BATH_B, "days")), "Friday");
        world.shows(&room_editor(BATH_B, "days"), "Friday").await;
        world.say(&format!("{}/set", room_editor(BATH_B, "from_1")), "-");
        world.say(&format!("{}/set", room_editor(BATH_B, "to_1")), "-");
        world
            .shows(&room_editor(BATH_B, "draft"), &format_periods(&friday[1..]))
            .await;
        world.say(&format!("{}/set", room_editor(BATH_B, "save")), "PRESS");
        world
            .shows(
                &format!("{}/schedule_friday", room_base(BATH_B)),
                &format_periods(&friday[1..]),
            )
            .await;
        assert_eq!(
            world.writes()[1],
            patch(
                &format!("/api/rooms/{BATH_B}"),
                json!({"id": BATH_B, "schedule": {"friday": day_json(&friday[1..])}})
            )
        );
        assert_eq!(world.writes().len(), 2);
        // The zone and the other room are as they were.
        assert_eq!(
            world.zone("weekdays"),
            Some(shown(&zone_week(), Group::Weekdays))
        );
        assert_eq!(
            world.state(&format!("{}/schedule_weekdays", room_base(BATH_A))),
            Some(shown(&room_week(BATH_A), Group::Weekdays))
        );
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn in_read_only_the_editors_are_declared_and_save_is_refused_and_sends_nothing() {
    within(secs(120), async {
        let world = World::with(Opts {
            read_only: true,
            ..Opts::default()
        })
        .await;
        world.editors_shown().await;
        world.config("button", "living_zone_editor_save");
        // A dropdown changes the draft only; Save is refused.
        world.say(&format!("{}/set", zone_editor("from_1")), "06:30");
        world.shows(&zone_editor("from_1"), "06:30").await;
        world.say(&format!("{}/set", zone_editor("save")), "PRESS");
        let attributes = world.last_command_is("refused").await;
        assert!(read_only_detail(&attributes["detail"]), "{attributes}");
        world.quiet().await;
        assert!(world.writes().is_empty());
        assert_eq!(
            world.zone("weekdays"),
            Some(shown(&zone_week(), Group::Weekdays))
        );
        world.shut_down().await;
    })
    .await;
}
