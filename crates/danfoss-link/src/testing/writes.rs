//! What the fake controller does with a write (`PATCH` and `PUT`), once it has a [`House`].
//!
//! Each behaviour is marked in a comment:
//!
//! * **[ref]**: as the reference integration describes it (reference protocol.md and the code of
//!   `Ole-JH/ha-danfoss-link`).
//! * **[seen]**: seen on a controller with firmware 4.2.1797 (see `tests/fixtures/synthetic/trials`).
//! * **[guess]**: not known; the fake does *something*. Tests that lean on a guess prove the
//!   client against the fake, not against a controller.
//!
//! The fake's clock is the house's `systemTime`, which never moves: "now" for the modes' times is
//! always that (a vacation that starts later is `Planned`, one that started is `Active`, and a
//! `Planned` one never becomes `Active` by itself).

use super::house::House;
use crate::model::{
    LocalDateTime, PeriodState, TimeSpan, Timestamp, WeekSchedule, Weekday, ZoneMark,
};
use serde_json::{Map, Value, json};

type Answer = (u64, Option<Value>);

const SCHEMA_TEXT: &str = "JSON content does not conform to JSON Schema.";

fn refused(text: &str) -> Answer {
    (400, Some(json!({"errorMessages": [text]})))
}

/// **[ref]** a refused write answers "JSON content does not conform to JSON Schema." followed by
/// every schema the path accepts (reference protocol.md:283). The schemas are written out by hand
/// from reference protocol.md:285-300 and `405-415`; those of the paths the reference never wrote
/// are **[guess]**.
fn bad_schema(schemas: &[Value]) -> Answer {
    let mut messages = vec![json!(SCHEMA_TEXT)];
    messages.extend(schemas.iter().map(|s| json!(s.to_string())));
    (400, Some(json!({"errorMessages": messages})))
}

fn not_found() -> Answer {
    (404, Some(json!({"errorMessages": ["Not found"]})))
}

/// **[guess]** an answer with no body (only the on/off device write still answers so).
fn ok() -> Answer {
    (200, Some(Value::Null))
}

fn period_schema() -> Value {
    json!({"type": "object", "additionalProperties": false,
        "properties": {"startTimeFromMidnight": {"type": "string"}, "endTimeFromMidnight": {"type": "string"},
            "state": {"enum": ["AtHome", "Away"]}}})
}

fn days_schema() -> Value {
    json!({"additionalProperties": {"type": "array", "minItems": 1, "items": period_schema()}})
}

fn room_schemas() -> Vec<Value> {
    vec![
        json!({"title": "with support for changed setpoint", "additionalProperties": false,
            "required": ["id"], "properties": {"id": {"type": "integer"},
            "setpoint": {"properties": {"temperature": {"type": "number"}}},
            "schedule": days_schema()}}),
        json!({"title": "with support for changed regulationtype and -setpoint", "additionalProperties": false,
            "required": ["id"], "properties": {"id": {"type": "integer"},
            "regulation": {"properties": {"type": {"enum": ["Schedule", "Manual"]},
                "atHomeSetpoint": {"type": "number"}, "awaySetpoint": {"type": "number"}, "manualSetpoint": {"type": "number"}}},
            "schedule": days_schema()}}),
    ]
}

fn zone_schemas() -> Vec<Value> {
    vec![
        json!({"title": "Zone", "additionalProperties": false, "required": ["name"],
        "properties": {"name": {"type": "string"}, "regulationType": {"enum": ["Schedule", "Manual"]},
        "schedule": days_schema()}}),
    ]
}

fn mode_schemas(kind: &str) -> Vec<Value> {
    let state = json!({"enum": ["Active", "Inactive"]});
    match kind {
        // [ref] reference protocol.md:405-415: only type, state and endTime; startTime is refused.
        "pause" => vec![
            json!({"additionalProperties": false, "required": ["type", "state"],
            "properties": {"type": {"enum": ["Pause"]}, "state": state, "endTime": {"type": "string"}}}),
        ],
        "vacation" => vec![
            json!({"additionalProperties": false, "required": ["type", "state"],
            "properties": {"type": {"enum": ["Vacation"]}, "state": state,
            "startTime": {"type": "string"}, "endTime": {"type": "string"}}}),
        ],
        "athome" => vec![
            json!({"additionalProperties": false, "required": ["type", "state"],
            "properties": {"type": {"enum": ["AtHome"]}, "state": state,
            "rooms": {"type": "array", "items": {"type": "integer"}}}}),
        ],
        _ => vec![
            json!({"additionalProperties": false, "required": ["type", "state"],
            "properties": {"type": {"enum": ["Boost"]}, "state": state}}),
        ],
    }
}

fn keys_within(o: &Map<String, Value>, allowed: &[&str]) -> bool {
    o.keys().all(|k| allowed.contains(&k.as_str()))
}

// ----------------------------------------------------------------------------- the clock

/// The fake's "now": the house's `systemTime`.
struct Now {
    /// Seconds of the clock reading (zone left out): comparable with a mode time as written.
    reading: i64,
    /// `systemTime` ends in `Z`: times are UTC with a `Z`, read from `...Utc` keys.
    utc: bool,
    stamp: Timestamp,
}

fn now(house: &House) -> Option<Now> {
    let t = Timestamp::parse(house.info["systemTime"].as_str()?).ok()?;
    Some(Now {
        reading: t.local.seconds_since_epoch_as_utc(),
        utc: !matches!(t.zone, ZoneMark::Offset(_)),
        stamp: t,
    })
}

impl Now {
    /// A mode time as the controller reports it: `...Utc` keys with a `Z`, or local without.
    fn text(&self, seconds: i64) -> String {
        let t = LocalDateTime::from_seconds_since_epoch(seconds).to_string();
        if self.utc { format!("{t}Z") } else { t }
    }

    fn keys(&self) -> (&'static str, &'static str) {
        if self.utc {
            ("startTimeUtc", "endTimeUtc")
        } else {
            ("startTime", "endTime")
        }
    }

    /// **[ref]** `cc_time.py`, and **[seen]** (pause, vacation and home-now answers): a
    /// time the app sends carries a `Z` if `systemTime` has one, else no
    /// suffix at all.
    fn parse_sent(&self, text: &str) -> Option<i64> {
        let t = Timestamp::parse(text).ok()?;
        let right_zone = if self.utc {
            t.zone == ZoneMark::Utc
        } else {
            t.zone == ZoneMark::None
        };
        right_zone.then(|| t.local.seconds_since_epoch_as_utc())
    }
}

// ------------------------------------------------------------------------------- helpers

fn room_index(rooms: &[Value], id: i64) -> Option<usize> {
    rooms.iter().position(|r| r["id"].as_i64() == Some(id))
}

fn setpoint_of(room: &Value, key: &str) -> Option<f64> {
    room["regulation"][key].as_f64()
}

/// The state (`AtHome`, `Away`) the room's schedule asks for at the fake's "now".
fn schedule_state(room: &Value, now: &Now) -> Option<PeriodState> {
    let week = WeekSchedule::from_json(room.get("schedule")?).ok()?;
    week.state_at_local(&now.stamp.local).cloned()
}

/// What the room heats to when nothing overrides it: the manual temperature in `Manual`, else the
/// at-home or away temperature of the schedule's current period.
fn base_setpoint(room: &Value, now: &Now) -> Option<f64> {
    if room["regulation"]["type"] == "Manual" {
        return setpoint_of(room, "manualSetpoint");
    }
    match schedule_state(room, now)? {
        PeriodState::AtHome => setpoint_of(room, "atHomeSetpoint"),
        PeriodState::Away => setpoint_of(room, "awaySetpoint"),
        _ => None,
    }
}

fn is_overridden(house: &House, id: i64) -> bool {
    house.saved_rooms.contains_key(&id)
}

fn set_setpoint(room: &mut Value, t: f64) {
    room["setpoint"]["temperature"] = json!(t);
}

fn id_list(v: &Value) -> Vec<i64> {
    v.as_array()
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

/// An override (pause, home now, vacation, boost) takes a room over: the fake remembers the room's
/// own setpoint (with its type), state and mode, and gives them back when the override ends.
/// **[seen]** for a pause (resume gave back every room exactly), and for home now's
/// stop and a planned vacation's cancel. **[guess]** for a vacation that has started, boost, and
/// what the rooms of home now show (`state`/`mode` `AtHome`).
fn begin_override(
    rooms: &mut [Value],
    house: &mut House,
    ids: &[i64],
    temperature: impl Fn(&Value) -> Option<f64>,
    state: &str,
    mode: Option<&str>,
) {
    for id in ids {
        let Some(i) = room_index(rooms, *id) else {
            continue;
        };
        let room = &mut rooms[i];
        house.saved_rooms.entry(*id).or_insert_with(|| {
            json!({"setpoint": room["setpoint"].clone(), "state": room["state"].clone(),
                "mode": room["mode"].clone()})
        });
        if let Some(t) = temperature(room) {
            set_setpoint(room, t);
        }
        room["state"] = json!(state);
        if let Some(m) = mode {
            room["mode"] = json!(m);
        }
    }
}

fn end_override(rooms: &mut [Value], house: &mut House, ids: &[i64]) {
    for id in ids {
        let (Some(saved), Some(i)) = (house.saved_rooms.remove(id), room_index(rooms, *id)) else {
            continue;
        };
        let room = &mut rooms[i];
        for key in ["setpoint", "state", "mode"] {
            if !saved[key].is_null() {
                room[key] = saved[key].clone();
            }
        }
    }
}

fn mode_index(house: &House, kind: &str) -> Option<usize> {
    house
        .modes
        .iter()
        .position(|m| m["type"].as_str() == Some(kind))
}

fn mode_is_active(house: &House, kind: &str) -> bool {
    mode_index(house, kind).is_some_and(|i| house.modes[i]["state"] == "Active")
}

fn all_ids(rooms: &[Value]) -> Vec<i64> {
    rooms.iter().filter_map(|r| r["id"].as_i64()).collect()
}

/// **[ref]** reference protocol.md:445-470: a room switched to Manual leaves an active "home now"
/// and does not come back on Schedule. **[guess]** an AtHome left with no rooms ends.
fn drop_from_at_home(rooms: &mut [Value], house: &mut House, ids: &[i64]) {
    let Some(i) = mode_index(house, "AtHome") else {
        return;
    };
    if house.modes[i]["state"] != "Active" {
        return;
    }
    let listed = id_list(&house.modes[i]["rooms"]);
    let left: Vec<i64> = listed
        .iter()
        .copied()
        .filter(|r| !ids.contains(r))
        .collect();
    let dropped: Vec<i64> = listed.iter().copied().filter(|r| ids.contains(r)).collect();
    end_override(rooms, house, &dropped);
    if left.is_empty() {
        house.modes[i] = json!({"type": "AtHome", "state": "Inactive"});
    } else {
        house.modes[i]["rooms"] = json!(left);
    }
}

/// End a mode: give the rooms back what the mode took, and set the mode to `Inactive`.
/// A mode that is only `Planned` took nothing over, so only the states it changed are given back.
fn deactivate(rooms: &mut [Value], house: &mut House, kind: &str) {
    let Some(i) = mode_index(house, kind) else {
        return;
    };
    if kind == "Boost" {
        // [seen] boost is the ventilation unit's: it took nothing over, so nothing is given back;
        // only the house state loses its ", Boost".
        let text = house.status["currentState"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        house.status["currentState"] = json!(text.replace(", Boost", ""));
    } else if house.modes[i]["state"] == "Planned" {
        restore_planned_states(rooms, house);
    } else {
        let ids = if kind == "AtHome" {
            id_list(&house.modes[i]["rooms"])
        } else {
            all_ids(rooms)
        };
        end_override(rooms, house, &ids);
        if matches!(kind, "Pause" | "Vacation")
            && let Some(old) = house.saved_house_state.take()
        {
            house.status["currentState"] = old;
        }
    }
    house.modes[i] = json!({"type": kind, "state": "Inactive"});
}

/// **[seen]** a vacation that is only *planned* (even a month ahead) makes every
/// room's `state` `Vacation` at once, while targets and the house state stay as they were.
fn mark_planned(rooms: &mut [Value], house: &mut House) {
    for room in rooms.iter_mut() {
        let Some(id) = room["id"].as_i64() else {
            continue;
        };
        house
            .saved_states
            .entry(id)
            .or_insert_with(|| room["state"].clone());
        match house.saved_rooms.get_mut(&id) {
            // Taken over by another mode meanwhile: it is the saved state that comes back later.
            Some(saved) => saved["state"] = json!("Vacation"),
            None => room["state"] = json!("Vacation"),
        }
    }
}

/// Give back the `state` that a planned vacation changed.
fn restore_planned_states(rooms: &mut [Value], house: &mut House) {
    for (id, old) in std::mem::take(&mut house.saved_states) {
        match house.saved_rooms.get_mut(&id) {
            Some(saved) => saved["state"] = old,
            None => {
                if let Some(i) = room_index(rooms, id)
                    && rooms[i]["state"] == "Vacation"
                {
                    rooms[i]["state"] = old;
                }
            }
        }
    }
}

/// When "home now" for some rooms ends, as the controller chooses it: the start of the next
/// at-home period after the current one is over. **[seen]** for "home now" started in an evening
/// at-home period: it ended at the start of the next morning's at-home period; **[guess]** that
/// this is the rule, and that the next day's schedule is today's. The seconds are those of the controller's clock reading.
fn next_at_home_start(house: &House, now: &Now) -> Option<i64> {
    let day = crate::model::DaySchedule::from_json(&house.status["schedule"]);
    if day.periods.is_empty() {
        return None;
    }
    let midnight = now.reading.div_euclid(86_400) * 86_400;
    let mut left_home = false;
    for offset in 0..2_i64 {
        for p in &day.periods {
            let start = midnight + offset * 86_400 + i64::from(p.start.as_seconds());
            let end = midnight + offset * 86_400 + i64::from(p.end.as_seconds());
            if end <= now.reading {
                continue;
            }
            let at_home = p.state == PeriodState::AtHome;
            if start <= now.reading {
                left_home = !at_home;
            } else if at_home && left_home {
                return Some(start);
            } else if !at_home {
                left_home = true;
            }
        }
    }
    None
}

// --------------------------------------------------------------------------------- rooms

fn valid_day(v: &Value) -> bool {
    let Some(periods) = v.as_array().filter(|a| !a.is_empty()) else {
        return false;
    };
    periods.iter().all(|p| {
        let Some(o) = p.as_object() else {
            return false;
        };
        keys_within(
            o,
            &["startTimeFromMidnight", "endTimeFromMidnight", "state"],
        ) && o.len() == 3
            && matches!(o["state"].as_str(), Some("AtHome" | "Away"))
            && o["startTimeFromMidnight"]
                .as_str()
                .is_some_and(|t| TimeSpan::parse(t).is_ok_and(|t| t < TimeSpan::DAY))
            && o["endTimeFromMidnight"]
                .as_str()
                .is_some_and(|t| TimeSpan::parse(t).is_ok())
    })
}

fn valid_schedule(v: &Value) -> bool {
    v.as_object().is_some_and(|o| {
        !o.is_empty()
            && o.iter().all(|(k, d)| {
                Weekday::from_key(k).is_some() && k == &k.to_lowercase() && valid_day(d)
            })
    })
}

fn merge_days(target: &mut Value, days: &Value) {
    if !target["schedule"].is_object() {
        target["schedule"] = json!({});
    }
    if let (Some(t), Some(d)) = (target["schedule"].as_object_mut(), days.as_object()) {
        for (k, v) in d {
            t.insert(k.clone(), v.clone());
        }
    }
}

/// After a schedule changed: **[guess]** a room on `Schedule` that is not overridden takes the
/// temperature of its current period if the period's *state* is now another one.
fn after_schedule_change(
    room: &mut Value,
    house: &House,
    id: i64,
    old_state: Option<PeriodState>,
    now: &Now,
) {
    if is_overridden(house, id) || room["regulation"]["type"] != "Schedule" {
        return;
    }
    if schedule_state(room, now) != old_state
        && let Some(t) = base_setpoint(room, now)
    {
        set_setpoint(room, t);
    }
}

/// Switch a room to `Manual` or `Schedule` (**[ref]**: Manual drops it from "home now"; **[guess]**:
/// it then heats to `manualSetpoint`, and back on Schedule to its period's temperature).
fn switch_room(rooms: &mut [Value], house: &mut House, id: i64, manual: bool, now: &Now) {
    let Some(i) = room_index(rooms, id) else {
        return;
    };
    let name = if manual { "Manual" } else { "Schedule" };
    rooms[i]["regulation"]["type"] = json!(name);
    if manual {
        drop_from_at_home(rooms, house, &[id]);
    }
    let room = &mut rooms[i];
    if let Some(saved) = house.saved_rooms.get_mut(&id) {
        saved["mode"] = json!(name);
    } else {
        room["mode"] = json!(name);
        if let Some(t) = base_setpoint(room, now) {
            set_setpoint(room, t);
        }
    }
}

fn patch_room(rooms: &mut [Value], house: &mut House, id: i64, body: Option<Value>) -> Answer {
    let Some(i) = room_index(rooms, id) else {
        return not_found();
    };
    let schemas = room_schemas();
    let Some(Value::Object(patch)) = body else {
        return bad_schema(&schemas);
    };
    let Some(now) = now(house) else {
        return refused("the fake has no usable systemTime");
    };
    if patch.get("id").and_then(Value::as_i64) != Some(id)
        || !keys_within(&patch, &["id", "setpoint", "regulation", "schedule"])
        // The two schemas of the controller: `setpoint` with `schedule`, or `regulation` with
        // `schedule`; never `setpoint` and `regulation` together.
        || (patch.contains_key("setpoint") && patch.contains_key("regulation"))
    {
        return bad_schema(&schemas);
    }
    let (min, max) = (
        rooms[i]["minSetpoint"].as_f64().unwrap_or(5.0),
        rooms[i]["maxSetpoint"].as_f64().unwrap_or(35.0),
    );
    // [guess] any number inside the room's own limits is taken (no 0.5 step check).
    let in_range = |v: &Value| v.as_f64().is_some_and(|t| (min..=max).contains(&t));
    let mut temperature = None;
    if let Some(s) = patch.get("setpoint") {
        match s.as_object() {
            Some(o)
                if keys_within(o, &["temperature"])
                    && o.get("temperature").is_some_and(in_range) =>
            {
                temperature = o["temperature"].as_f64();
            }
            _ => return bad_schema(&schemas),
        }
    }
    let mut regulation = Map::new();
    if let Some(r) = patch.get("regulation") {
        let Some(o) = r.as_object().filter(|o| {
            keys_within(
                o,
                &["type", "atHomeSetpoint", "awaySetpoint", "manualSetpoint"],
            )
        }) else {
            return bad_schema(&schemas);
        };
        for (k, v) in o {
            let good = if k == "type" {
                matches!(v.as_str(), Some("Schedule" | "Manual"))
            } else {
                in_range(v)
            };
            if !good {
                return bad_schema(&schemas);
            }
        }
        // [ref] reference protocol.md:272-277: refused for a room in the living zone.
        if o.contains_key("type") && rooms[i]["zone"] == "Living" {
            return refused(
                "Can't change regulation type of rooms that are part of the Living Zone",
            );
        }
        regulation = o.clone();
    }
    if let Some(s) = patch.get("schedule")
        && !valid_schedule(s)
    {
        return bad_schema(&schemas);
    }

    // ---- all checks passed: change things
    let old_state = schedule_state(&rooms[i], &now);
    if let Some(t) = temperature {
        let room = &mut rooms[i];
        if !is_overridden(house, id) {
            set_setpoint(room, t);
        }
        // [ref] reference protocol.md:503: on a Manual room the target also becomes the manual
        // temperature.
        if room["regulation"]["type"] == "Manual" {
            room["regulation"]["manualSetpoint"] = json!(t);
        }
    }
    for key in ["atHomeSetpoint", "awaySetpoint", "manualSetpoint"] {
        let Some(t) = regulation.get(key).and_then(Value::as_f64) else {
            continue;
        };
        let overridden = is_overridden(house, id);
        let room = &mut rooms[i];
        room["regulation"][key] = json!(t);
        let schedule_mode = room["regulation"]["type"] == "Schedule";
        let at_home_now = room["state"] == "AtHome";
        // [ref] reference protocol.md:339-340, [seen] (an at-home change moved the target at once;
        // an away change in an at-home period did not): changing the at-home temperature while the
        // room is at home moves its current target along. [guess] the same for away and manual.
        let follows = match key {
            "atHomeSetpoint" => {
                (at_home_now && overridden)
                    || (!overridden
                        && schedule_mode
                        && schedule_state(room, &now) == Some(PeriodState::AtHome))
            }
            "awaySetpoint" => {
                !overridden
                    && schedule_mode
                    && schedule_state(room, &now) == Some(PeriodState::Away)
            }
            _ => !overridden && !schedule_mode,
        };
        if follows {
            set_setpoint(room, t);
        }
    }
    if let Some(kind) = regulation.get("type").and_then(Value::as_str) {
        switch_room(rooms, house, id, kind == "Manual", &now);
    }
    if let Some(days) = patch.get("schedule") {
        merge_days(&mut rooms[i], days);
        after_schedule_change(&mut rooms[i], house, id, old_state, &now);
    }
    // [seen] a successful PATCH of a room answers with the whole room as it is afterwards (with its
    // weekly schedule).
    (200, Some(rooms[i].clone()))
}

// ---------------------------------------------------------------------------------- zones

fn patch_zone(rooms: &mut [Value], house: &mut House, name: &str, body: Option<Value>) -> Answer {
    let Some(zi) = house.zones.iter().position(|z| {
        z["name"]
            .as_str()
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
    }) else {
        return not_found();
    };
    let schemas = zone_schemas();
    let Some(Value::Object(patch)) = body else {
        return bad_schema(&schemas);
    };
    let Some(now) = now(house) else {
        return refused("the fake has no usable systemTime");
    };
    if patch.get("name") != house.zones[zi].get("name")
        || !keys_within(&patch, &["name", "regulationType", "schedule"])
        || patch
            .get("regulationType")
            .is_some_and(|t| !matches!(t.as_str(), Some("Schedule" | "Manual")))
        || patch.get("schedule").is_some_and(|s| !valid_schedule(s))
    {
        return bad_schema(&schemas);
    }
    let ids = id_list(&house.zones[zi]["rooms"]);
    let old: Vec<(i64, Option<PeriodState>)> = ids
        .iter()
        .filter_map(|id| Some((*id, schedule_state(&rooms[room_index(rooms, *id)?], &now))))
        .collect();
    if let Some(kind) = patch.get("regulationType").and_then(Value::as_str) {
        house.zones[zi]["regulationType"] = json!(kind);
        // [seen] with the zone on Manual the house state reads `Manual` and the status
        // has no `schedule` and no `normalSchedule` keys; back on Schedule they all return.
        if kind == "Manual" {
            if house.saved_zone_status.is_none() {
                house.saved_zone_status = Some(json!({
                    "currentState": house.status["currentState"].clone(),
                    "schedule": house.status["schedule"].clone(),
                    "normalSchedule": house.status["normalSchedule"].clone(),
                }));
            }
            house.status["currentState"] = json!("Manual");
            if let Some(o) = house.status.as_object_mut() {
                o.remove("schedule");
                o.remove("normalSchedule");
            }
        } else if let Some(saved) = house.saved_zone_status.take() {
            for key in ["currentState", "schedule", "normalSchedule"] {
                house.status[key] = saved[key].clone();
            }
        }
        // [ref] reference protocol.md:445-447: Manual drops all of them from "home now" at once.
        for id in &ids {
            switch_room(rooms, house, *id, kind == "Manual", &now);
        }
    }
    if let Some(days) = patch.get("schedule") {
        merge_days(&mut house.zones[zi], days);
        // [ref] reference protocol.md: every room of the zone shows the zone's schedule.
        for (id, old_state) in old {
            if let Some(i) = room_index(rooms, id) {
                merge_days(&mut rooms[i], days);
                after_schedule_change(&mut rooms[i], house, id, old_state, &now);
            }
        }
    }
    // [seen] the zone as it is afterwards.
    (200, Some(house.zones[zi].clone()))
}

// ----------------------------------------------------------------------------------- modes

fn put_mode(
    rooms: &mut [Value],
    house: &mut House,
    kind_path: &str,
    body: Option<Value>,
) -> Answer {
    let canonical = match kind_path {
        "athome" => "AtHome",
        "vacation" => "Vacation",
        "pause" => "Pause",
        "boost" => "Boost",
        _ => return not_found(),
    };
    let Some(mi) = mode_index(house, canonical) else {
        return not_found();
    };
    let schemas = mode_schemas(kind_path);
    let Some(Value::Object(put)) = body else {
        return bad_schema(&schemas);
    };
    let Some(now) = now(house) else {
        return refused("the fake has no usable systemTime");
    };
    let allowed: &[&str] = match canonical {
        "AtHome" => &["type", "state", "rooms"],
        "Vacation" => &["type", "state", "startTime", "endTime"],
        // [ref] reference protocol.md:405-415: no startTime for a pause.
        "Pause" => &["type", "state", "endTime"],
        _ => &["type", "state"],
    };
    let active = match put.get("state").and_then(Value::as_str) {
        Some("Active") => true,
        Some("Inactive") => false,
        _ => return bad_schema(&schemas),
    };
    if put.get("type").and_then(Value::as_str) != Some(canonical) || !keys_within(&put, allowed) {
        return bad_schema(&schemas);
    }
    let all = all_ids(rooms);

    if !active {
        // [guess] ending a mode takes nothing else; ending one that is not on is accepted.
        if put.len() > 2 {
            return bad_schema(&schemas);
        }
        deactivate(rooms, house, canonical);
        // [seen] home now, vacation and pause: the answer is the mode, `Inactive`, nothing else.
        return (200, Some(house.modes[mi].clone()));
    }

    // ---- Active
    let (start_key, end_key) = now.keys();
    let mut entry = json!({"type": canonical, "state": "Active"});
    if canonical == "AtHome" {
        // [ref] coordinator.py:380: the controller requires the list of rooms.
        let Some(list) = put
            .get("rooms")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        else {
            return bad_schema(&schemas);
        };
        let mut ids = Vec::new();
        for r in list {
            match r.as_i64() {
                Some(id) if room_index(rooms, id).is_some() => ids.push(id),
                _ => return refused("unknown room in the list"),
            }
        }
        // [guess] "home now" is refused while a temporary mode runs (the app ends that first).
        if ["Vacation", "Pause"]
            .iter()
            .any(|k| mode_is_active(house, k))
        {
            return refused("a temporary mode is active");
        }
        ids.sort_unstable();
        ids.dedup();
        // [guess] sending the list again replaces the old one (the reference ends it first).
        let old = id_list(&house.modes[mi]["rooms"]);
        end_override(rooms, house, &old);
        begin_override(
            rooms,
            house,
            &ids,
            |r| r["regulation"]["atHomeSetpoint"].as_f64(),
            "AtHome",
            Some("AtHome"),
        );
        entry["rooms"] = json!(ids);
        entry[start_key] = json!(now.text(now.reading));
        // [ref] reference protocol.md:454-458: "no end" for a list of every room. [seen] for eight
        // of ten rooms, started in an evening at-home period, the controller chose the end itself:
        // the start of the next morning's at-home period. Beyond that one case the rule is [guess]:
        // see `next_at_home_start`.
        let end = if ids.len() == all.len() {
            None
        } else {
            next_at_home_start(house, &now)
        }
        .unwrap_or_else(|| {
            Timestamp::parse("2099-12-31T23:59:59")
                .map_or(0, |t| t.local.seconds_since_epoch_as_utc())
        });
        entry[end_key] = json!(now.text(end));
        house.modes[mi] = entry.clone();
        return (200, Some(entry));
    }

    if canonical == "Boost" {
        // [seen] the controller gives boost two hours by itself
        // (`startTime` and `endTime` in the answer), the house state reads "AtHome, Boost", and no
        // room's mode, state or target changes. It is the ventilation unit's boost.
        let text = house.status["currentState"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if !text.contains("Boost") {
            house.status["currentState"] = json!(format!("{text}, Boost"));
        }
        entry[start_key] = json!(now.text(now.reading));
        entry[end_key] = json!(now.text(now.reading + 7200));
        house.modes[mi] = entry.clone();
        return (200, Some(entry));
    }
    // [seen] a pause with no end is refused (400) on a house with a ventilation unit,
    // in the controller's own words (`errorMessages`, not a schema).
    if canonical == "Pause"
        && !put.contains_key("endTime")
        && house.info["limitPauseDuration"] == true
    {
        return (
            400,
            Some(json!({"errorMessages": [
                "Pause mode can't run with no end time when a HRV or heat pump is connected to the system."
            ]})),
        );
    }

    let mut planned = false;
    let mut end_text = None;
    if canonical == "Vacation" {
        // [guess] both times or none.
        match (put.get("startTime"), put.get("endTime")) {
            (None, None) => {}
            (Some(Value::String(s)), Some(Value::String(e))) => {
                let (Some(s), Some(e)) = (now.parse_sent(s), now.parse_sent(e)) else {
                    return refused("a time is not in the format the controller's clock uses");
                };
                if s >= e {
                    return refused("the vacation ends before it starts");
                }
                planned = s > now.reading;
                entry[start_key] = json!(now.text(s));
                end_text = Some(now.text(e));
            }
            _ => return bad_schema(&schemas),
        }
    } else if let Some(e) = put.get("endTime") {
        let Some(e) = e.as_str().and_then(|e| now.parse_sent(e)) else {
            return bad_schema(&schemas);
        };
        end_text = Some(now.text(e));
    }
    // A vacation planned before is planned again from scratch: its rooms show `Vacation` again below.
    if canonical == "Vacation" {
        restore_planned_states(rooms, house);
    }
    // Starting a mode ends "home now": [ref] reference protocol.md:505 (planning a vacation) and
    // 510 (pause). **[guess]** that it also ends a running vacation, pause or boost: the reference
    // does not trust the controller to (`coordinator.py:431-442` ends them itself first), so the
    // `Write`s refuse that case rather than rely on this. **[guess]** a *planned* vacation is left
    // alone by a pause, boost or home now (a pause today does not cancel a vacation next month).
    // (Boost is not in the list: it is the ventilation unit's and does not touch the rooms.)
    for other in ["AtHome", "Vacation", "Pause"] {
        if other == canonical {
            continue;
        }
        if let Some(oi) = mode_index(house, other)
            && house.modes[oi]["state"] != "Inactive"
            && !(other == "Vacation" && house.modes[oi]["state"] == "Planned")
        {
            deactivate(rooms, house, other);
        }
    }
    end_override(rooms, house, &all);
    if planned {
        // [seen] a planned vacation: every room's `state` is `Vacation` at once, targets and the
        // house state unchanged (nothing is saved in `saved_rooms`: the rooms are not taken over).
        entry["state"] = json!("Planned");
        mark_planned(rooms, house);
    } else {
        if entry.get(start_key).is_none() {
            // [ref] reference protocol.md:409, [seen] (a pause): a started mode reports the
            // controller's "now" as its start.
            entry[start_key] = json!(now.text(now.reading));
        }
        let settings = &house.temperature_settings;
        let pause = settings["pauseTemperature"]["setpoint"].as_f64();
        let vacation = settings["vacationTemperature"]["setpoint"].as_f64();
        match canonical {
            // [ref] reference protocol.md:510-512 and [seen]: every room (Manual ones too) goes to
            // the pause temperature (6), with `mode` and `state` `Pause` and `setpoint.type`
            // `Fixed`, and the house's `currentState` is `Pause`.
            "Pause" => {
                begin_override(rooms, house, &all, |_| pause, "Pause", Some("Pause"));
                for room in rooms.iter_mut() {
                    room["setpoint"]["type"] = json!("Fixed");
                }
                if house.saved_house_state.is_none() {
                    house.saved_house_state = Some(house.status["currentState"].clone());
                }
                house.status["currentState"] = json!("Pause");
            }
            // [seen] (an open-ended vacation; a timed one that had started looked the same):
            // every room has `mode` and `state` `Vacation`, target 15 (the vacation temperature),
            // `setpoint.type` `Fixed`, and the house state is `Vacation`; cancel restores it all.
            _ => {
                begin_override(
                    rooms,
                    house,
                    &all,
                    |_| vacation,
                    "Vacation",
                    Some("Vacation"),
                );
                for room in rooms.iter_mut() {
                    room["setpoint"]["type"] = json!("Fixed");
                }
                if house.saved_house_state.is_none() {
                    house.saved_house_state = Some(house.status["currentState"].clone());
                }
                house.status["currentState"] = json!("Vacation");
            }
        }
    }
    if let Some(e) = end_text {
        entry[end_key] = json!(e);
    }
    house.modes[mi] = entry.clone();
    // [seen] a PUT of a mode answers with the mode as it is afterwards: `Active` with the times the
    // controller chose (pause: start now, end as asked), `Planned` for a vacation in the future.
    (200, Some(entry))
}

// --------------------------------------------------------------------------- other paths

fn patch_settings(rooms: &mut [Value], house: &mut House, body: Option<Value>) -> Answer {
    let schemas = vec![json!({"additionalProperties": false, "properties": {
        "vacationTemperature": {"properties": {"setpoint": {"type": "number"}}},
        "pauseTemperature": {"properties": {"setpoint": {"type": "number"}}}}})];
    let Some(Value::Object(patch)) = body else {
        return bad_schema(&schemas);
    };
    if patch.is_empty() || !keys_within(&patch, &["vacationTemperature", "pauseTemperature"]) {
        return bad_schema(&schemas);
    }
    // [ref] number.py:123, [seen] (15 to 15.5 and back): the vacation temperature.
    // [guess] the pause temperature the same way
    // (the reference and the app only read it).
    let mut new = Vec::new();
    for (key, mode) in [
        ("vacationTemperature", "Vacation"),
        ("pauseTemperature", "Pause"),
    ] {
        let Some(v) = patch.get(key) else { continue };
        let range = &house.temperature_settings[key];
        let (min, max) = (
            range["minSetpoint"].as_f64().unwrap_or(f64::MIN),
            range["maxSetpoint"].as_f64().unwrap_or(f64::MAX),
        );
        match v.as_object() {
            Some(o)
                if o.len() == 1
                    && o.get("setpoint")
                        .and_then(Value::as_f64)
                        .is_some_and(|t| (min..=max).contains(&t)) =>
            {
                new.push((key, mode, o["setpoint"].as_f64().unwrap_or_default()));
            }
            _ => return bad_schema(&schemas),
        }
    }
    for (key, mode, t) in new {
        house.temperature_settings[key]["setpoint"] = json!(t);
        // [seen] writing the pause temperature raises every room's `minSetpoint` to it
        // (6.0 to 6.5), and writing the old value back does NOT lower them again.
        if key == "pauseTemperature" {
            for room in rooms.iter_mut() {
                if room["minSetpoint"].as_f64().is_some_and(|m| m < t) {
                    room["minSetpoint"] = json!(t);
                }
            }
        }
        if mode_is_active(house, mode) {
            for room in rooms.iter_mut().filter(|r| r["state"] == mode) {
                set_setpoint(room, t);
            }
        }
    }
    // [seen] the whole settings object as it is afterwards.
    (200, Some(house.temperature_settings.clone()))
}

fn patch_alarm(house: &mut House, id: i64, body: Option<Value>) -> Answer {
    let schemas = vec![
        json!({"additionalProperties": false, "required": ["id", "isRead"],
        "properties": {"id": {"type": "integer"}, "isRead": {"type": "boolean"}}}),
    ];
    let Some(i) = house
        .alarms
        .iter()
        .position(|a| a["id"].as_i64() == Some(id))
    else {
        return not_found();
    };
    let Some(Value::Object(patch)) = body else {
        return bad_schema(&schemas);
    };
    if !keys_within(&patch, &["id", "isRead"])
        || patch.get("id").and_then(Value::as_i64) != Some(id)
        || !patch.get("isRead").is_some_and(Value::is_boolean)
    {
        return bad_schema(&schemas);
    }
    house.alarms[i]["isRead"] = patch["isRead"].clone();
    // [seen] the response is the single updated alarm object (also reference protocol.md:189-190).
    (200, Some(house.alarms[i].clone()))
}

fn patch_device(house: &mut House, id: i64, body: Option<Value>) -> Answer {
    let schemas = vec![json!({"additionalProperties": false, "required": ["id"],
        "properties": {"id": {"type": "integer"}, "state": {"enum": ["On", "Off"]}}})];
    let Some(i) = house
        .on_off_devices
        .iter()
        .position(|d| d["id"].as_i64() == Some(id))
    else {
        return not_found();
    };
    let Some(Value::Object(patch)) = body else {
        return bad_schema(&schemas);
    };
    if !keys_within(&patch, &["id", "state"])
        || patch.get("id").and_then(Value::as_i64) != Some(id)
        || !matches!(
            patch.get("state").and_then(Value::as_str),
            Some("On" | "Off")
        )
    {
        return bad_schema(&schemas);
    }
    // [ref] reference protocol.md:514-516: stored for even a dead node. [guess] read back at once
    // here (the reference saw it after about 30 s).
    house.on_off_devices[i]["state"] = patch["state"].clone();
    ok()
}

/// Apply a `PATCH` or `PUT` to the rooms and the house. Returns the answer; the caller decides
/// whether to keep the changed copies.
pub(super) fn apply(
    rooms: &mut [Value],
    house: &mut House,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u64, Option<Value>) {
    let path = path.strip_prefix('/').unwrap_or(path);
    let int = |s: &str| s.parse::<i64>().ok();
    match (method, path) {
        ("PATCH", p) if p.starts_with("api/rooms/") => match int(&p["api/rooms/".len()..]) {
            Some(id) => patch_room(rooms, house, id, body),
            None => not_found(),
        },
        ("PATCH", p) if p.starts_with("api/zones/") => {
            patch_zone(rooms, house, &p["api/zones/".len()..], body)
        }
        ("PUT", p) if p.starts_with("api/modes/") => {
            put_mode(rooms, house, &p["api/modes/".len()..], body)
        }
        ("PATCH", "api/settings/temperature") => patch_settings(rooms, house, body),
        ("PATCH", p) if p.starts_with("api/alarms/") => match int(&p["api/alarms/".len()..]) {
            Some(id) => patch_alarm(house, id, body),
            None => not_found(),
        },
        ("PATCH", p) if p.starts_with("api/onoffdevices/") => {
            match int(&p["api/onoffdevices/".len()..]) {
                Some(id) => patch_device(house, id, body),
                None => not_found(),
            }
        }
        (m, _) => refused(&format!("Unsupported {m} /{path}")),
    }
}
