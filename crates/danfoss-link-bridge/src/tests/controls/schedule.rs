//! The weekly schedules in Home Assistant (texts and a sensor for the living zone and for the two
//! rooms outside it), against the stand-in controller seeded with the synthetic house, through the
//! real client: what is sent, in what order, what is shown afterwards and what "Last command" says.
//! What the controller has is read from the fixture.

use super::*;
use crate::schedule_entities::{
    EXAMPLE, Group, OwnerKey, VARIES, build_day, day_periods, group_state, parse_day, wanted,
};
use danfoss_link::model::{WeekSchedule, Weekday};

pub(super) const ZONE: &str = "danfoss/_system/living_zone";

/// The topic of a room's schedule: `danfoss/<room>/schedule` (its days are `..._<group>`).
pub(super) fn schedule_topic(id: i64) -> String {
    room_topic(id, "schedule")
}

/// The fixture's schedule of the living zone.
pub(super) fn zone_week() -> WeekSchedule {
    WeekSchedule::from_json(&fixture().house.zones[0]["schedule"]).expect("a week")
}

/// The fixture's schedule of a room.
pub(super) fn room_week(id: i64) -> WeekSchedule {
    WeekSchedule::from_json(&room(id)["schedule"]).expect("a week")
}

/// The at-home periods of a day, in minutes.
pub(super) fn periods_of(week: &WeekSchedule, day: Weekday) -> Vec<(u32, u32)> {
    day_periods(week.day(day)).expect("a readable day")
}

/// `HH:MM`.
pub(super) fn hhmm(minutes: u32) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// What a group of a week shows.
pub(super) fn shown(week: &WeekSchedule, group: Group) -> String {
    group_state(week, group)
}

/// A whole day for these at-home periods, as the controller is sent it.
pub(super) fn day_json(periods: &[(u32, u32)]) -> Value {
    build_day(periods).to_json()
}

fn day_json_text(text: &str) -> Value {
    day_json(&parse_day(text).unwrap())
}

fn zone_body(days: &[(&str, &str)]) -> Value {
    let schedule: serde_json::Map<String, Value> = days
        .iter()
        .map(|(day, text)| ((*day).to_owned(), day_json_text(text)))
        .collect();
    json!({"name": "Living", "schedule": schedule})
}

/// A day's text spelled loosely: `6:00 to 8:00 and 16:00 to 22:00`.
fn loosely(text: &str) -> String {
    text.split(", ")
        .map(|period| {
            let (start, end) = period.split_once('-').expect("a period");
            format!(
                "{} to {}",
                start.trim_start_matches('0'),
                end.trim_start_matches('0')
            )
        })
        .collect::<Vec<_>>()
        .join(" and ")
}

/// What the schedule sensor says at the fixture's clock for `week`: the sentence, `now`, and the
/// next change in seconds from the start of today (on the controller's clock). Covers a change
/// later today or tomorrow morning.
fn expected_now(week: &WeekSchedule) -> (String, &'static str, i64) {
    let clock = system_time();
    let today = clock.weekday();
    let tomorrow = Weekday::ALL[(today.index() + 1) % 7];
    let now = i64::from(clock.local.hour) * 3600
        + i64::from(clock.local.minute) * 60
        + i64::from(clock.local.second);
    let at = |minutes: u32| i64::from(minutes) * 60;
    let periods = periods_of(week, today);
    if let Some((_, end)) = periods
        .iter()
        .find(|(start, end)| at(*start) <= now && now < at(*end))
    {
        assert!(*end < 24 * 60, "a period that runs into tomorrow");
        return (format!("At home until {}", hhmm(*end)), "at home", at(*end));
    }
    if let Some((start, _)) = periods.iter().find(|(start, _)| at(*start) > now) {
        return (format!("Away until {}", hhmm(*start)), "away", at(*start));
    }
    let (start, _) = periods_of(week, tomorrow)[0];
    (
        format!("Away until tomorrow {}", hhmm(start)),
        "away",
        86_400 + at(start),
    )
}

/// The real moment of `seconds` after the start of today on the controller's clock.
fn real_of(seconds: i64) -> String {
    let clock = system_time();
    let now = i64::from(clock.local.hour) * 3600
        + i64::from(clock.local.minute) * 60
        + i64::from(clock.local.second);
    utc_text(clock.unix_seconds() - now + seconds - FAST)
}

impl World {
    async fn schedules_shown(&self) {
        self.settled().await;
        self.eventually("the schedules are shown", |w| {
            w.state(&format!("{ZONE}_weekdays")).is_some()
                && w.state(&format!("{ZONE}_schedule")).is_some()
                && w.state(&format!("{}_weekdays", schedule_topic(BATH_A)))
                    .is_some()
                && w.state(&format!("{}_weekend", schedule_topic(BATH_B)))
                    .is_some()
        })
        .await;
    }

    pub(super) async fn shows(&self, topic: &str, value: &str) {
        self.eventually(&format!("{topic} shows `{value}`"), |w| {
            w.state(topic).as_deref() == Some(value)
        })
        .await;
    }

    pub(super) fn zone(&self, group: &str) -> Option<String> {
        self.state(&format!("{ZONE}_{group}"))
    }
}

#[tokio::test]
async fn the_schedules_are_shown_as_text_and_as_a_sentence() {
    within(secs(120), async {
        let world = World::ready().await;
        world.schedules_shown().await;
        for group in Group::ALL {
            assert_eq!(
                world.zone(group.key()),
                Some(shown(&zone_week(), group)),
                "{group:?}"
            );
            for id in [BATH_A, BATH_B] {
                assert_eq!(
                    world.state(&format!("{}_{}", schedule_topic(id), group.key())),
                    Some(shown(&room_week(id), group)),
                    "room {id} {group:?}"
                );
            }
        }
        // The sentence, by the controller's clock.
        let (sentence, now, until) = expected_now(&zone_week());
        assert_eq!(world.zone("schedule"), Some(sentence));
        let attributes = world
            .broker
            .retained_json(&format!("{ZONE}_schedule_attributes"))
            .unwrap();
        assert_eq!(attributes["now"], now);
        assert_eq!(
            attributes["today"],
            json!(shown(&zone_week(), Group::Day(system_time().weekday())))
        );
        assert_eq!(attributes["until"], json!(real_of(until)));
        // Nothing was written to show them.
        assert!(world.writes().is_empty());
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn setting_one_day_sends_that_day_only_and_the_states_follow_at_once() {
    within(secs(120), async {
        let world = World::ready().await;
        world.schedules_shown().await;
        let tidy = "06:00-08:00, 16:00-23:00";
        assert_ne!(world.zone("monday").as_deref(), Some(tidy));
        world.say(&format!("{ZONE}_monday/set"), "6 to 8 and 16:00-23:00");
        world.shows(&format!("{ZONE}_monday"), tidy).await;
        // One request, with Monday and nothing else, a whole day from 00:00 to 24:00.
        assert_eq!(
            world.writes(),
            vec![patch("/api/zones/living", zone_body(&[("monday", tidy)]))]
        );
        assert_eq!(
            world.writes()[0].2["schedule"]["monday"]
                .as_array()
                .unwrap()
                .len(),
            5
        );
        // The group no longer agrees, the other days are as they were.
        world.shows(&format!("{ZONE}_weekdays"), VARIES).await;
        assert_eq!(
            world.zone("tuesday"),
            Some(shown(&zone_week(), Group::Day(Weekday::Tuesday)))
        );
        assert_eq!(
            world.zone("weekend"),
            Some(shown(&zone_week(), Group::Weekend))
        );
        let attributes = world.last_command_is("done").await;
        assert_eq!(
            attributes["command"],
            json!(format!("set the living zone's Monday to at home {tidy}"))
        );
        world.quiet().await;
        assert_eq!(world.writes().len(), 1, "nothing more is sent");
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn setting_the_weekdays_is_one_request_with_five_days() {
    within(secs(120), async {
        let world = World::ready().await;
        world.schedules_shown().await;
        world.say(&format!("{ZONE}_weekdays/set"), "7:00 - 9:00");
        world
            .shows(&format!("{ZONE}_weekdays"), "07:00-09:00")
            .await;
        let days = ["monday", "tuesday", "wednesday", "thursday", "friday"];
        assert_eq!(
            world.writes(),
            vec![patch(
                "/api/zones/living",
                zone_body(&days.map(|d| (d, "07:00-09:00")))
            )]
        );
        for day in days {
            world.shows(&format!("{ZONE}_{day}"), "07:00-09:00").await;
        }
        assert_eq!(
            world.zone("weekend"),
            Some(shown(&zone_week(), Group::Weekend))
        );
        // The sensor follows the new week at once.
        let mut week = zone_week();
        for day in &Weekday::ALL[..5] {
            week.set_day(*day, build_day(&[(7 * 60, 9 * 60)]));
        }
        let (sentence, now, _) = expected_now(&week);
        world.shows(&format!("{ZONE}_schedule"), &sentence).await;
        let attributes = world
            .broker
            .retained_json(&format!("{ZONE}_schedule_attributes"))
            .unwrap();
        assert_eq!(attributes["now"], now);
        let command = world.last_command_is("done").await;
        assert_eq!(
            command["command"],
            "set the living zone's weekdays to at home 07:00-09:00"
        );
        // ...and a day alone is back to its own, the group says so.
        world.say(&format!("{ZONE}_wednesday/set"), "away");
        world.shows(&format!("{ZONE}_weekdays"), VARIES).await;
        assert_eq!(world.zone("wednesday").as_deref(), Some("away"));
        assert_eq!(world.writes().len(), 2);
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_room_outside_the_zone_is_written_to_its_own_room() {
    within(secs(120), async {
        let world = World::ready().await;
        world.schedules_shown().await;
        let bath = schedule_topic(BATH_A);
        world.say(&format!("{bath}_weekend/set"), "7-21");
        world.shows(&format!("{bath}_weekend"), "07:00-21:00").await;
        let body = json!({"id": BATH_A, "schedule": {
            "saturday": day_json_text("07:00-21:00"), "sunday": day_json_text("07:00-21:00")}});
        assert_eq!(
            world.writes(),
            vec![patch(&format!("/api/rooms/{BATH_A}"), body)]
        );
        world
            .shows(&format!("{bath}_saturday"), "07:00-21:00")
            .await;
        // The room's weekdays and the other bathroom are as they were; so is the zone.
        assert_eq!(
            world.state(&format!("{bath}_weekdays")),
            Some(shown(&room_week(BATH_A), Group::Weekdays))
        );
        assert_eq!(
            world.state(&format!("{}_weekend", schedule_topic(BATH_B))),
            Some(shown(&room_week(BATH_B), Group::Weekend))
        );
        assert_eq!(
            world.zone("weekend"),
            Some(shown(&zone_week(), Group::Weekend))
        );
        let command = world.last_command_is("done").await;
        assert_eq!(
            command["command"],
            json!(format!(
                "set {}'s weekend to at home 07:00-21:00",
                name_of(BATH_A)
            ))
        );
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn what_the_controller_already_has_is_not_sent() {
    within(secs(120), async {
        let world = World::ready().await;
        world.schedules_shown().await;
        let tuesday = shown(&zone_week(), Group::Day(Weekday::Tuesday));
        world.say(
            &format!("{ZONE}_weekend/set"),
            &loosely(&shown(&zone_week(), Group::Weekend)),
        );
        world.say(&format!("{ZONE}_tuesday/set"), &tuesday.replace(", ", ";"));
        world.say(
            &format!("{}_weekdays/set", schedule_topic(BATH_A)),
            &loosely(&shown(&room_week(BATH_A), Group::Weekdays)),
        );
        world
            .eventually("said that nothing is to be done", |w| {
                w.log.count(&["so already"]) == 3
            })
            .await;
        world.quiet().await;
        assert!(world.writes().is_empty());
        world.last_command_is("done").await;
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_text_that_is_not_understood_sends_nothing_and_says_why() {
    within(secs(120), async {
        let world = World::ready().await;
        world.schedules_shown().await;
        for (payload, mentions) in [
            ("", "write `away`"),
            ("varies by day", "`varies by day`"),
            ("5:10-8", "`5:10` is not on a quarter hour"),
            ("8-5", "ends at or before it starts"),
            ("5-8, 7-9", "overlap"),
            ("1-2, 3-4, 5-6, 7-8", "at most 3"),
        ] {
            world.say(&format!("{ZONE}_monday/set"), payload);
            world
                .eventually(&format!("{payload:?} is refused"), |w| {
                    let (state, attributes) = w.last_command();
                    state.as_deref() == Some("refused")
                        && attributes.is_some_and(|a| {
                            a["command"]
                                .as_str()
                                .is_some_and(|c| c.starts_with("set the living zone's Monday to"))
                                && a["detail"]
                                    .as_str()
                                    .is_some_and(|d| d.contains(mentions) && d.contains(EXAMPLE))
                        })
                })
                .await;
        }
        world.quiet().await;
        assert!(world.writes().is_empty());
        // What is shown has not moved.
        assert_eq!(
            world.zone("monday"),
            Some(shown(&zone_week(), Group::Day(Weekday::Monday)))
        );
        // A room that follows the zone has no schedule of its own.
        world.say(&room_topic(ROOM, "schedule_monday/set"), "5-8");
        let words = format!("set {}'s Monday", name_of(ROOM));
        world
            .eventually("refused", |w| {
                w.last_command().1.is_some_and(|a| {
                    a["command"].as_str().is_some_and(|c| c.starts_with(&words))
                        && a["detail"]
                            .as_str()
                            .is_some_and(|d| d.contains("follows its zone"))
                })
            })
            .await;
        assert!(world.writes().is_empty());
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn two_different_edits_made_quickly_both_arrive_in_the_order_they_were_made() {
    within(secs(120), async {
        let world = World::with(gapped(2)).await;
        world.schedules_shown().await;
        let bath = schedule_topic(BATH_A);
        world.say(&sys("ventilation_boost/set"), "ON");
        world.after_writes(1).await;
        // During the gap: Monday, then Tuesday, then the weekend, then a room's Monday. None
        // replaces another: they are other days.
        world.say(&format!("{ZONE}_monday/set"), "6-8");
        world.say(&format!("{ZONE}_tuesday/set"), "7-9");
        world.say(&format!("{ZONE}_weekend/set"), "8-10");
        world.say(&format!("{bath}_monday/set"), "9-11");
        world.after_writes(5).await;
        world.quiet().await;
        let writes = world.writes();
        assert_eq!(writes.len(), 5, "{writes:?}");
        assert_eq!(
            writes[1..],
            [
                patch("/api/zones/living", zone_body(&[("monday", "06:00-08:00")])),
                patch(
                    "/api/zones/living",
                    zone_body(&[("tuesday", "07:00-09:00")])
                ),
                patch(
                    "/api/zones/living",
                    zone_body(&[("saturday", "08:00-10:00"), ("sunday", "08:00-10:00")])
                ),
                patch(
                    &format!("/api/rooms/{BATH_A}"),
                    json!({"id": BATH_A, "schedule": {"monday": day_json_text("09:00-11:00")}})
                ),
            ]
        );
        assert_eq!(world.log.count(&["replaced by a later request"]), 0);
        world.shows(&format!("{ZONE}_monday"), "06:00-08:00").await;
        world.shows(&format!("{ZONE}_tuesday"), "07:00-09:00").await;
        world.shows(&format!("{ZONE}_weekend"), "08:00-10:00").await;
        world.shows(&format!("{bath}_monday"), "09:00-11:00").await;
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_second_edit_of_the_same_days_replaces_the_first_and_a_mode_change_does_not() {
    within(secs(120), async {
        let world = World::with(gapped(2)).await;
        world.schedules_shown().await;
        world.say(&sys("ventilation_boost/set"), "ON");
        world.after_writes(1).await;
        world.say(&format!("{ZONE}_monday/set"), "6-8");
        world.say(&sys("living_zone_mode/set"), "Manual");
        world.say(&format!("{ZONE}_monday/set"), "10-12");
        world.say(&format!("{ZONE}_tuesday/set"), "7-9");
        world.say(&sys("living_zone_mode/set"), "Schedule");
        world.after_writes(3).await;
        world.quiet().await;
        let writes = world.writes();
        // Boost; then, in the order they were asked: Monday's second text and Tuesday. The mode
        // Manual was replaced by Schedule, which the zone has already: nothing to send for it.
        assert_eq!(writes.len(), 3, "{writes:?}");
        assert_eq!(
            writes[1],
            patch("/api/zones/living", zone_body(&[("monday", "10:00-12:00")]))
        );
        assert_eq!(
            writes[2],
            patch(
                "/api/zones/living",
                zone_body(&[("tuesday", "07:00-09:00")])
            )
        );
        world
            .eventually("the mode that the zone has is so already", |w| {
                w.log.count(&[
                    "living zone: switch every room in it to Schedule",
                    "so already",
                ]) == 1
            })
            .await;
        assert_eq!(world.writes().len(), 3);
        world.shows(&format!("{ZONE}_monday"), "10:00-12:00").await;
        assert_eq!(world.log.count(&["replaced by a later request"]), 2);
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_schedule_edit_and_a_mode_change_do_not_take_each_others_place() {
    within(secs(120), async {
        let world = World::with(gapped(2)).await;
        world.schedules_shown().await;
        world.say(&sys("ventilation_boost/set"), "ON");
        world.after_writes(1).await;
        world.say(&format!("{ZONE}_saturday/set"), "9-11");
        world.say(&sys("living_zone_mode/set"), "Manual");
        world.say(&format!("{ZONE}_sunday/set"), "9-11");
        world.after_writes(4).await;
        world.quiet().await;
        let writes = world.writes();
        assert_eq!(writes.len(), 4, "{writes:?}");
        assert_eq!(
            writes[1],
            patch(
                "/api/zones/living",
                zone_body(&[("saturday", "09:00-11:00")])
            )
        );
        assert_eq!(writes[2].2["regulationType"], "Manual");
        assert_eq!(
            writes[3],
            patch("/api/zones/living", zone_body(&[("sunday", "09:00-11:00")]))
        );
        assert_eq!(world.log.count(&["replaced by a later request"]), 0);
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn in_read_only_a_schedule_edit_is_refused_and_nothing_is_sent() {
    within(secs(120), async {
        let world = World::with(Opts {
            read_only: true,
            ..Opts::default()
        })
        .await;
        world.schedules_shown().await;
        // The texts are declared and show the controller's schedule.
        world.config("text", "living_zone_monday");
        let monday = shown(&zone_week(), Group::Day(Weekday::Monday));
        assert_eq!(world.zone("monday"), Some(monday.clone()));
        // A text from Home Assistant is refused, and said so.
        world.say(&format!("{ZONE}_monday/set"), "6-8");
        let attributes = world.last_command_is("refused").await;
        assert_eq!(
            attributes["command"],
            "set the living zone's Monday to at home 06:00-08:00"
        );
        assert!(read_only_detail(&attributes["detail"]), "{attributes}");
        // So is the same request from a program.
        let (reply, answer) = tokio::sync::oneshot::channel();
        let ask = wanted(
            &OwnerKey::living_zone(),
            None,
            Group::Day(Weekday::Monday),
            "6-8",
        )
        .unwrap();
        world.bridge.submit("a test", ask, Some(reply));
        let outcome = answer.await.unwrap();
        assert!(
            matches!(&outcome, Err(Failed::Refused(why)) if why.contains("read-only")),
            "{outcome:?}"
        );
        world.quiet().await;
        assert!(world.writes().is_empty());
        assert_eq!(world.zone("monday"), Some(monday));
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_schedule_the_controller_refuses_is_refused_and_the_text_stays() {
    within(secs(120), async {
        let world = World::ready().await;
        world.schedules_shown().await;
        world.grid.set(|s| s.reject_next_writes = 1);
        world.say(&format!("{ZONE}_friday/set"), "6-8");
        let attributes = world.last_command_is("refused").await;
        assert!(
            attributes["detail"]
                .as_str()
                .unwrap()
                .starts_with("The controller said no"),
            "{attributes}"
        );
        assert_eq!(
            world.zone("friday"),
            Some(shown(&zone_week(), Group::Day(Weekday::Friday)))
        );
        assert_eq!(
            world.zone("weekdays"),
            Some(shown(&zone_week(), Group::Weekdays))
        );
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_write_whose_read_back_fails_still_shows_the_new_day_within_a_few_polls() {
    within(secs(120), async {
        let world = World::ready().await;
        world.schedules_shown().await;
        world.fail_read_back.store(true, Ordering::SeqCst);
        world.say(&format!("{ZONE}_friday/set"), "6-8");
        world.after_writes(1).await;
        // The hourly round is an hour away in this setup: it is the read that the write asks for
        // (or the answer itself) that shows it.
        world.shows(&format!("{ZONE}_friday"), "06:00-08:00").await;
        world.shows(&format!("{ZONE}_weekdays"), VARIES).await;
        // The same for a room.
        let bath = schedule_topic(BATH_A);
        world.fail_read_back.store(true, Ordering::SeqCst);
        world.say(&format!("{bath}_sunday/set"), "7-9");
        world.shows(&format!("{bath}_sunday"), "07:00-09:00").await;
        assert_eq!(world.writes().len(), 2);
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_controller_that_silently_keeps_the_old_day_shows_the_old_day_and_says_not_confirmed() {
    within(secs(120), async {
        let world = World::ready().await;
        world.schedules_shown().await;
        world.grid.set(|s| s.ignore_next_writes = 1);
        world.say(&format!("{ZONE}_friday/set"), "6-8");
        let attributes = world.last_command_is("not confirmed").await;
        assert_eq!(
            attributes["command"],
            "set the living zone's Friday to at home 06:00-08:00"
        );
        assert_eq!(world.writes().len(), 1);
        world.quiet().await;
        assert_eq!(
            world.zone("friday"),
            Some(shown(&zone_week(), Group::Day(Weekday::Friday)))
        );
        assert_eq!(
            world.zone("weekdays"),
            Some(shown(&zone_week(), Group::Weekdays))
        );
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn seven_days_typed_at_once_all_arrive_in_order_although_it_takes_over_30_seconds() {
    within(secs(120), async {
        let world = World::with(gapped(5)).await;
        world.schedules_shown().await;
        let days = Weekday::ALL.map(Weekday::key);
        for day in days {
            world.say(&format!("{ZONE}_{day}/set"), "10-11");
        }
        world.after_writes(7).await;
        let writes = world.writes();
        assert_eq!(writes.len(), 7, "{writes:?}");
        for (write, day) in writes.iter().zip(days) {
            assert_eq!(write.1, "/api/zones/living");
            let sent: Vec<&String> = write.2["schedule"].as_object().unwrap().keys().collect();
            assert_eq!(sent, [day], "in the order they were typed");
        }
        assert_eq!(world.log.count(&["it waited more than"]), 0);
        world.last_command_is("done").await;
        world.shut_down().await;
    })
    .await;
}

/// Room [`BATH_B`] gets a schedule of its own, unlike the zone's and [`BATH_A`]'s: away until
/// 07:00, at home 07:00-09:00, away after.
fn another_schedule_for_bath_b(grid: &FakeGrid) {
    let mut rooms = grid.rooms();
    for room in &mut rooms {
        if room["id"] == BATH_B {
            let day = json!([
                {"startTimeFromMidnight": "00:00:00", "endTimeFromMidnight": "07:00:00", "state": "Away"},
                {"startTimeFromMidnight": "07:00:00", "endTimeFromMidnight": "09:00:00", "state": "AtHome"},
                {"startTimeFromMidnight": "09:00:00", "endTimeFromMidnight": "1.00:00:00", "state": "Away"}
            ]);
            room["schedule"] = json!({"monday": day, "tuesday": day, "wednesday": day,
                "thursday": day, "friday": day, "saturday": day, "sunday": day});
        }
    }
    grid.set_rooms(rooms);
}

/// A day of away, one at-home period and away, written out in the controller's own spelling.
fn away_home_away(start: &str, end: &str) -> Value {
    let mut periods = Vec::new();
    if start != "00:00:00" {
        periods.push(
            json!({"startTimeFromMidnight": "00:00:00", "endTimeFromMidnight": start,
            "state": "Away"}),
        );
    }
    periods.push(
        json!({"startTimeFromMidnight": start, "endTimeFromMidnight": end,
        "state": "AtHome"}),
    );
    if end != "1.00:00:00" {
        periods.push(
            json!({"startTimeFromMidnight": end, "endTimeFromMidnight": "1.00:00:00",
            "state": "Away"}),
        );
    }
    Value::Array(periods)
}

#[tokio::test]
async fn every_entity_of_every_owner_writes_the_literal_request() {
    within(secs(120), async {
        let world = World::with(Opts {
            grid: another_schedule_for_bath_b,
            ..Opts::default()
        })
        .await;
        world.schedules_shown().await;
        // What the controller has now differs for the three owners.
        assert_eq!(
            world.zone("monday"),
            Some(shown(&zone_week(), Group::Day(Weekday::Monday)))
        );
        assert_eq!(
            world.state(&format!("{}_monday", schedule_topic(BATH_A))),
            Some(shown(&room_week(BATH_A), Group::Day(Weekday::Monday)))
        );
        world
            .shows(&format!("{}_monday", schedule_topic(BATH_B)), "07:00-09:00")
            .await;
        // (entity, typed text, days sent, tidy text shown after, at-home start and end as written)
        #[allow(clippy::type_complexity)]
        let cases: [(&str, &str, &[&str], &str, (&str, &str)); 9] = [
            (
                "monday",
                "10:00-11:00",
                &["monday"],
                "10:00-11:00",
                ("10:00:00", "11:00:00"),
            ),
            (
                "weekdays",
                "11.15 to 12.30",
                &["monday", "tuesday", "wednesday", "thursday", "friday"],
                "11:15-12:30",
                ("11:15:00", "12:30:00"),
            ),
            (
                "weekend",
                "13-14",
                &["saturday", "sunday"],
                "13:00-14:00",
                ("13:00:00", "14:00:00"),
            ),
            (
                "tuesday",
                "14:15 - 15:00",
                &["tuesday"],
                "14:15-15:00",
                ("14:15:00", "15:00:00"),
            ),
            (
                "wednesday",
                "1515-1600",
                &["wednesday"],
                "15:15-16:00",
                ("15:15:00", "16:00:00"),
            ),
            (
                "thursday",
                "16:15 to 17",
                &["thursday"],
                "16:15-17:00",
                ("16:15:00", "17:00:00"),
            ),
            (
                "friday",
                "17:15-18:00",
                &["friday"],
                "17:15-18:00",
                ("17:15:00", "18:00:00"),
            ),
            (
                "saturday",
                "18.15-19",
                &["saturday"],
                "18:15-19:00",
                ("18:15:00", "19:00:00"),
            ),
            (
                "sunday",
                "19:15-24:00",
                &["sunday"],
                "19:15-24:00",
                ("19:15:00", "1.00:00:00"),
            ),
        ];
        // (the topic of an entity, the path, the body of the request around the days)
        let owners: [(Option<i64>, String); 3] = [
            (None, "/api/zones/living".to_owned()),
            (Some(BATH_A), format!("/api/rooms/{BATH_A}")),
            (Some(BATH_B), format!("/api/rooms/{BATH_B}")),
        ];
        let topic = |owner: Option<i64>, entity: &str| match owner {
            None => format!("{ZONE}_{entity}"),
            Some(id) => format!("{}_{entity}", schedule_topic(id)),
        };
        let mut sent = 0;
        for (owner, path) in &owners {
            for (entity, typed, days, shown, (start, end)) in cases {
                world.say(&format!("{}/set", topic(*owner, entity)), typed);
                sent += 1;
                world.after_writes(sent).await;
                let write = world.writes()[sent - 1].clone();
                let schedule: serde_json::Map<String, Value> = days
                    .iter()
                    .map(|day| ((*day).to_owned(), away_home_away(start, end)))
                    .collect();
                let body = match owner {
                    None => json!({"name": "Living", "schedule": schedule}),
                    Some(id) => json!({"id": id, "schedule": schedule}),
                };
                assert_eq!(write, patch(path, body), "{owner:?} {entity}");
                world.shows(&topic(*owner, entity), shown).await;
            }
        }
        assert_eq!(world.writes().len(), 27);
        world.last_command_is("done").await;
        world.shut_down().await;
    })
    .await;
}
