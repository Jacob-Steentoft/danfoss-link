//! What the log says about the house: one block when the first complete picture is there, then
//! **a line only when something changes**, never the state again.
//!
//! The first block (after the quick reads and one round of the slow ones, see [`super::extras`])
//! has the house state, the outdoor temperature, the house modes, the alarms with their texts and
//! rooms, the controller's clock, the zones and the rooms on manual, and whether every room of a
//! zone has the zone's schedule. After that a line is written when
//!
//! * a house mode becomes active, planned or inactive;
//! * an alarm appears, disappears, or is marked read (or unread again);
//! * the controller's clock has moved by more than a minute since the last time it was said;
//! * a zone's mode, the weekly schedule of a zone or of a room (which days), or a room's plan
//!   temperature (at home, away, manual) changes at the controller.
//!
//! The rooms the controller lists are said once, and then a room that appears, disappears or is
//! renamed ([`note_room_list`]).

use std::collections::BTreeMap;
use std::time::Duration;

use danfoss_link::Room;
use danfoss_link::model::{ClockOffset, ModeKind, ModeState, RoomMode, WeekSchedule};

use super::bridge::{Bridge, Snapshot};
use super::house::{
    AlarmFacts, HouseView, days_differing, days_text, house_state_text, mode_kind_text,
    mode_state_text, offset_text, room_mode_text, utc_text,
};
use super::ids::slug;

/// A clock that has moved by no more than this since it was last said is not news.
const CLOCK_MOVE: i64 = 60;

/// `5 min`, `2 h 5 min`, `1 d 3 h`.
#[must_use]
pub fn minutes(duration: Duration) -> String {
    let minutes = duration.as_secs() / 60;
    match (minutes / 1440, (minutes / 60) % 24, minutes % 60) {
        (0, 0, m) => format!("{m} min"),
        (0, h, m) => format!("{h} h {m} min"),
        (d, h, _) => format!("{d} d {h} h"),
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Plans {
    name: String,
    at_home: Option<f64>,
    away: Option<f64>,
    manual: Option<f64>,
}

/// One zone as it was last said.
#[derive(Debug, Clone, Default)]
struct ZoneSaid {
    mode: Option<RoomMode>,
    schedule: Option<WeekSchedule>,
}

/// What has been said.
#[derive(Debug, Default)]
pub struct State {
    baseline: bool,
    modes: BTreeMap<String, Option<ModeState>>,
    alarms: BTreeMap<i64, AlarmFacts>,
    offset_said: Option<ClockOffset>,
    /// Per zone name.
    zones: BTreeMap<String, ZoneSaid>,
    schedules: BTreeMap<i64, WeekSchedule>,
    plans: BTreeMap<i64, Plans>,
    /// The rooms as last listed, by id.
    listed: Option<BTreeMap<i64, String>>,
}

fn show(value: Option<f64>) -> String {
    value.map_or_else(|| "none".to_owned(), |v| v.to_string())
}

/// `Low battery level (Notice, Bathroom, since 2030-01-02T02:16:46)`.
fn alarm_text(alarm: &AlarmFacts) -> String {
    let place = match (&alarm.room_name, alarm.ventilation) {
        (Some(room), _) => room.clone(),
        (None, true) => "ventilation unit".to_owned(),
        (None, false) => "no room".to_owned(),
    };
    let since = alarm
        .created
        .as_ref()
        .map_or_else(String::new, |c| format!(", since {c}"));
    format!("{} ({}, {place}{since})", alarm.text, alarm.level_text())
}

fn mode_end_text(view: &HouseView, kind: &ModeKind) -> String {
    view.modes
        .as_ref()
        .and_then(|m| m.value.iter().find(|m| &m.kind == kind))
        .and_then(|m| m.end)
        .map_or_else(String::new, |end| format!(" (until {})", utc_text(end)))
}

fn plans_of(snapshot: &Snapshot) -> BTreeMap<i64, Plans> {
    snapshot
        .rooms
        .iter()
        .map(|room| {
            let regulation = room.regulation.as_ref();
            (
                room.id,
                Plans {
                    name: room.name.clone(),
                    at_home: regulation.and_then(|r| r.at_home_setpoint),
                    away: regulation.and_then(|r| r.away_setpoint),
                    manual: regulation.and_then(|r| r.manual_setpoint),
                },
            )
        })
        .collect()
}

/// The rooms of the snapshot that are on manual, by name.
fn manual_rooms(snapshot: &Snapshot) -> Vec<String> {
    snapshot
        .rooms
        .iter()
        .filter(|r| {
            r.regulation
                .as_ref()
                .and_then(|g| g.kind.as_deref())
                .is_some_and(|k| k.eq_ignore_ascii_case("manual"))
        })
        .map(|r| r.name.clone())
        .collect()
}

fn zones_said(view: &HouseView) -> BTreeMap<String, ZoneSaid> {
    view.zone_list()
        .iter()
        .map(|zone| {
            (
                zone.name.clone(),
                ZoneSaid {
                    mode: zone.mode.clone(),
                    schedule: zone.schedule.clone(),
                },
            )
        })
        .collect()
}

/// Looks at the house once, as it is now. Safe to call as often as you like.
pub fn evaluate(bridge: &Bridge) {
    let view = bridge.house();
    if view.is_empty() {
        return;
    }
    let snapshot = bridge.snapshot();
    let mut guard = bridge
        .shared()
        .changes
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let state = &mut *guard;
    if !state.baseline {
        if !view.complete || snapshot.rooms.is_empty() {
            return;
        }
        summary(&view, &snapshot);
        take_baseline(state, &view, &snapshot);
        return;
    }
    modes(state, &view);
    alarms(state, &view);
    clock(state, &view);
    zones(state, &view);
    room_schedules(state, &view);
    plan_temperatures(state, &snapshot);
}

fn take_baseline(state: &mut State, view: &HouseView, snapshot: &Snapshot) {
    state.baseline = true;
    state.modes = view
        .modes
        .as_ref()
        .map(|m| {
            m.value
                .iter()
                .map(|m| (m.kind.to_string(), m.state.clone()))
                .collect()
        })
        .unwrap_or_default();
    state.alarms = view
        .alarms
        .as_ref()
        .map(|a| a.value.iter().map(|a| (a.id, a.clone())).collect())
        .unwrap_or_default();
    state.offset_said = view.system.as_ref().and_then(|s| s.value.clock_offset);
    state.zones = zones_said(view);
    state.schedules = view
        .rooms
        .iter()
        .filter_map(|(id, r)| Some((*id, r.value.schedule.clone()?)))
        .collect();
    state.plans = plans_of(snapshot);
}

fn modes(state: &mut State, view: &HouseView) {
    let Some(modes) = &view.modes else { return };
    let clock = view
        .system
        .as_ref()
        .and_then(|s| s.value.clock_offset)
        .map(offset_text);
    for mode in &modes.value {
        let key = mode.kind.to_string();
        if let Some(before) = state.modes.get(&key)
            && *before != mode.state
        {
            let was_active = *before == Some(ModeState::Active);
            let was_planned = *before == Some(ModeState::Planned);
            let boost = mode.kind == ModeKind::Boost;
            let mut line = format!(
                "the house mode {} changed from {} to {}",
                if boost {
                    "boost (the ventilation unit's)".to_owned()
                } else {
                    mode_kind_text(&mode.kind)
                },
                mode_state_text(before.as_ref()),
                mode_state_text(mode.state.as_ref()),
            );
            let mut with_times = false;
            if mode.is_active() {
                line.push_str(&mode_end_text(view, &mode.kind));
                line.push_str("; it became active");
                if let Some(start) = mode.start {
                    line.push_str(&format!(" at {}", utc_text(start)));
                }
                with_times = true;
            } else if mode.is_planned() {
                if let (Some(start), Some(end)) = (mode.start, mode.end) {
                    line.push_str(&format!(
                        " (from {} until {})",
                        utc_text(start),
                        utc_text(end)
                    ));
                    with_times = true;
                }
            } else if was_active {
                line.push_str("; it ended");
            } else if was_planned {
                line.push_str("; the plan was cancelled or has run out");
            }
            if with_times {
                if boost {
                    line.push_str(
                        "; the ventilation unit runs faster and no room's heating changes",
                    );
                }
                line.push_str("; times are real time, corrected from the controller's clock");
                if let Some(clock) = &clock {
                    line.push_str(&format!(" (it is {clock})"));
                }
            }
            tracing::info!("floor heating: {line}");
        }
        state.modes.insert(key, mode.state.clone());
    }
}

fn alarms(state: &mut State, view: &HouseView) {
    let Some(alarms) = &view.alarms else { return };
    let now: BTreeMap<i64, &AlarmFacts> = alarms.value.iter().map(|a| (a.id, a)).collect();
    for (id, alarm) in &now {
        match state.alarms.get(id) {
            None => tracing::warn!(
                "floor heating: a new alarm at the controller: {}",
                alarm_text(alarm)
            ),
            Some(before) if before.read != alarm.read => tracing::info!(
                "floor heating: the alarm {} was marked {} at the controller",
                alarm_text(alarm),
                if alarm.read { "read" } else { "unread again" }
            ),
            Some(_) => {}
        }
    }
    for (id, before) in &state.alarms {
        if !now.contains_key(id) {
            tracing::info!(
                "floor heating: the alarm {} is gone from the controller",
                alarm_text(before)
            );
        }
    }
    state.alarms = now.into_iter().map(|(id, a)| (id, a.clone())).collect();
}

fn clock(state: &mut State, view: &HouseView) {
    let Some(now) = view.system.as_ref().and_then(|s| s.value.clock_offset) else {
        return;
    };
    match state.offset_said {
        Some(said) if (now.seconds() - said.seconds()).abs() > CLOCK_MOVE => {
            tracing::info!(
                "floor heating: the controller's clock moved from {} to {}",
                offset_text(said),
                offset_text(now)
            );
            state.offset_said = Some(now);
        }
        Some(_) => {}
        None => state.offset_said = Some(now),
    }
}

fn zones(state: &mut State, view: &HouseView) {
    if view.zones.is_none() {
        return;
    }
    for zone in view.zone_list() {
        let said = state.zones.entry(zone.name.clone()).or_default();
        let name = zone.name.to_lowercase();
        if let (Some(before), Some(now)) = (&said.mode, &zone.mode)
            && before != now
        {
            tracing::info!(
                "floor heating: the {name} zone changed mode at the controller from {} to {}",
                room_mode_text(Some(before)),
                room_mode_text(Some(now))
            );
        }
        if zone.mode.is_some() {
            said.mode.clone_from(&zone.mode);
        }
        if let (Some(before), Some(now)) = (&said.schedule, &zone.schedule) {
            let days = days_differing(before, now);
            if !days.is_empty() {
                tracing::info!(
                    "floor heating: the schedule of the {name} zone changed at the controller \
                     on {}",
                    days_text(&days)
                );
            }
        }
        if zone.schedule.is_some() {
            said.schedule.clone_from(&zone.schedule);
        }
    }
}

fn room_schedules(state: &mut State, view: &HouseView) {
    for (id, room) in &view.rooms {
        let Some(now) = &room.value.schedule else {
            continue;
        };
        // A room of a zone follows the zone's schedule: the zone's own line has said it.
        let follows_zone = view
            .zone_list()
            .iter()
            .filter(|z| z.rooms.contains(id))
            .filter_map(|z| z.schedule.as_ref())
            .any(|zone| days_differing(zone, now).is_empty());
        if let Some(before) = state.schedules.get(id)
            && !follows_zone
        {
            let days = days_differing(before, now);
            if !days.is_empty() {
                tracing::info!(
                    "floor heating: the schedule of {} changed at the controller on {}",
                    room.value.name.as_deref().unwrap_or("a room"),
                    days_text(&days)
                );
            }
        }
        state.schedules.insert(*id, now.clone());
    }
}

fn plan_temperatures(state: &mut State, snapshot: &Snapshot) {
    for (id, now) in plans_of(snapshot) {
        if let Some(before) = state.plans.get(&id) {
            for (what, a, b) in [
                ("at-home", before.at_home, now.at_home),
                ("away", before.away, now.away),
                ("manual", before.manual, now.manual),
            ] {
                if a != b {
                    tracing::info!(
                        "floor heating: the {what} temperature of {} changed at the controller \
                         from {} to {}",
                        now.name,
                        show(a),
                        show(b)
                    );
                }
            }
        }
        state.plans.insert(id, now);
    }
}

/// The first block.
fn summary(view: &HouseView, snapshot: &Snapshot) {
    let state = view
        .status
        .as_ref()
        .and_then(|s| s.value.house_state.as_ref())
        .map_or_else(|| "unknown".to_owned(), house_state_text);
    let outdoor = view
        .outdoor_temperature()
        .map_or_else(|| "unknown".to_owned(), |t| format!("{t} C"));
    let firmware = view
        .system
        .as_ref()
        .and_then(|s| s.value.firmware.clone())
        .unwrap_or_else(|| "unknown".to_owned());
    tracing::info!(
        "floor heating: house summary (the first complete reading of the controller): the house \
         is {state}, the outdoor temperature is {outdoor}, the firmware is {firmware}"
    );
    match view.mode_text() {
        Some(text) if text == "none" => {
            tracing::info!("floor heating: house summary: no house mode is active or planned");
        }
        Some(text) => {
            let ends = view
                .modes
                .as_ref()
                .map(|m| {
                    m.value
                        .iter()
                        .filter(|m| m.is_active())
                        .filter_map(|m| m.end.map(|e| (&m.kind, e)))
                        .map(|(k, e)| format!("{} until {}", mode_kind_text(k), utc_text(e)))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            tracing::info!(
                "floor heating: house summary: house modes: {text}{}",
                if ends.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", ends.join(", "))
                }
            );
        }
        None => tracing::info!("floor heating: house summary: the house modes are not known"),
    }
    match &view.alarms {
        None => tracing::info!("floor heating: house summary: the alarms are not known"),
        Some(alarms) => {
            tracing::info!(
                "floor heating: house summary: {} alarm(s) at the controller",
                alarms.value.len()
            );
            for alarm in &alarms.value {
                tracing::info!(
                    "floor heating: house summary: alarm: {}, {}",
                    alarm_text(alarm),
                    if alarm.read { "read" } else { "unread" }
                );
            }
        }
    }
    match view.system.as_ref().and_then(|s| s.value.clock_offset) {
        Some(offset) => tracing::info!(
            "floor heating: house summary: the controller's clock is {}",
            offset_text(offset)
        ),
        None => tracing::info!("floor heating: house summary: the controller's clock is not known"),
    }
    if let Some(settings) = &view.settings {
        tracing::info!(
            "floor heating: house summary: temperature settings: pause {} C, vacation {} C",
            show(settings.value.pause_temperature),
            show(settings.value.vacation_temperature)
        );
    }
    let manual = manual_rooms(snapshot);
    tracing::info!(
        "floor heating: house summary: {} of the {} rooms are on manual{}",
        manual.len(),
        snapshot.rooms.len(),
        if manual.is_empty() {
            String::new()
        } else {
            format!(": {}", manual.join(", "))
        }
    );
    if view.zones.is_none() {
        tracing::info!("floor heating: house summary: the zones are not known");
    }
    for zone in view.zone_list() {
        tracing::info!(
            "floor heating: house summary: the {} zone is on {} and has {} rooms",
            zone.name.to_lowercase(),
            room_mode_text(zone.mode.as_ref()),
            zone.rooms.len(),
        );
        zone_rooms_equal_the_zone(view, snapshot, zone);
    }
}

/// "Does every room of the zone have the zone's schedule?"
fn zone_rooms_equal_the_zone(
    view: &HouseView,
    snapshot: &Snapshot,
    zone: &super::house::ZoneFacts,
) {
    let Some(zone_schedule) = &zone.schedule else {
        tracing::info!(
            "floor heating: house summary: the schedule of the {} zone could not be read, so the \
             rooms' schedules are not compared with it",
            zone.name.to_lowercase()
        );
        return;
    };
    let mut differing = Vec::new();
    let mut unknown = Vec::new();
    for id in &zone.rooms {
        let name = snapshot
            .rooms
            .iter()
            .find(|r| r.id == *id)
            .map_or_else(|| format!("room {id}"), |r| r.name.clone());
        match view.rooms.get(id).and_then(|r| r.value.schedule.as_ref()) {
            Some(schedule) => {
                let days = days_differing(zone_schedule, schedule);
                if !days.is_empty() {
                    differing.push(format!("{name} (on {})", days_text(&days)));
                }
            }
            None => unknown.push(name),
        }
    }
    let zone_name = zone.name.to_lowercase();
    if differing.is_empty() && unknown.is_empty() {
        tracing::info!(
            "floor heating: house summary: every room of the {zone_name} zone has the zone's \
             schedule"
        );
        return;
    }
    if !differing.is_empty() {
        tracing::warn!(
            "floor heating: house summary: the schedule differs from the {zone_name} zone's in {}",
            differing.join(", ")
        );
    }
    if !unknown.is_empty() {
        tracing::info!(
            "floor heating: house summary: the schedule of {} could not be read, so it is not \
             compared with the {zone_name} zone's",
            unknown.join(", ")
        );
    }
}

/// The rooms of the controller by id, compared with the last list: says once what appeared,
/// disappeared or was renamed.
pub fn note_room_list(bridge: &Bridge, rooms: &[Room]) {
    let now: BTreeMap<i64, String> = rooms.iter().map(|r| (r.id, r.name.clone())).collect();
    let mut state = bridge
        .shared()
        .changes
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match &state.listed {
        None => {
            let list: Vec<String> = rooms
                .iter()
                .map(|r| format!("{} ({})", r.name, slug(&r.name)))
                .collect();
            tracing::info!(
                "floor heating: the controller has {} rooms: {}",
                rooms.len(),
                list.join(", ")
            );
        }
        Some(before) => {
            for (id, name) in &now {
                match before.get(id) {
                    None => tracing::warn!(
                        "floor heating: a room appeared at the controller: {name} (id {id}, \
                         slug {})",
                        slug(name)
                    ),
                    Some(old) if old != name => tracing::warn!(
                        "floor heating: the room {old} (id {id}) is now called {name}; it is \
                         followed by its new name (slug {}) from now on",
                        slug(name)
                    ),
                    Some(_) => {}
                }
            }
            for (id, name) in before {
                if !now.contains_key(id) {
                    tracing::warn!(
                        "floor heating: the room {name} (id {id}) is no longer listed by the \
                         controller"
                    );
                }
            }
        }
    }
    state.listed = Some(now);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minutes_are_said_in_words() {
        assert_eq!(minutes(Duration::from_secs(59)), "0 min");
        assert_eq!(minutes(Duration::from_secs(5 * 60)), "5 min");
        assert_eq!(minutes(Duration::from_secs(125 * 60)), "2 h 5 min");
        assert_eq!(minutes(Duration::from_secs(27 * 3600)), "1 d 3 h");
    }
}
