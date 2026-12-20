//! A room as the typed reads give it: everything the controller sends about it, tolerant of
//! missing and `null` fields, with the weekly schedule when it was asked for with
//! [`Client::room`](crate::Client::room).
//!
//! This is separate from [`crate::Room`], the type of the floor-heating client. `Room` is
//! what `Client::rooms` gives; `RoomDetail` is what
//! `Client::rooms_detail` and `Client::room` give.

use super::enums::{RegulationState, RoomMode, RoomState, SetpointType, ZoneName};
use super::schedule::WeekSchedule;
use super::util;
use serde_json::{Map, Value};

/// A room's current setpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct RoomSetpoint {
    pub temperature: Option<f64>,
    /// Seen on firmware 4.2.1797: `Adjustable`, and `Fixed` while a pause runs.
    pub kind: Option<SetpointType>,
}

/// How a room is regulated, and its two schedule temperatures.
#[derive(Debug, Clone, PartialEq)]
pub struct RoomRegulation {
    /// `Schedule` or `Manual`.
    pub kind: Option<RoomMode>,
    /// The temperature of the schedule's `AtHome` periods.
    pub at_home_setpoint: Option<f64>,
    /// The temperature of the schedule's `Away` periods.
    pub away_setpoint: Option<f64>,
    /// The temperature in manual mode.
    pub manual_setpoint: Option<f64>,
}

/// A room's floor limit. **From the reference (the app's code); not seen on a controller.**
#[derive(Debug, Clone, PartialEq)]
pub struct FloorSetpoint {
    pub state: Option<String>,
    pub temperature: Option<f64>,
}

/// One room.
#[derive(Debug, Clone, PartialEq)]
pub struct RoomDetail {
    pub id: i64,
    pub name: Option<String>,
    /// The measured temperature; `null` when there is no reading.
    pub ambient_temperature: Option<f64>,
    pub has_temperature_sensor: Option<bool>,
    pub min_setpoint: Option<f64>,
    pub max_setpoint: Option<f64>,
    /// `Schedule` or `Manual`; `Pause` while a pause runs (for every room, `Manual` ones too).
    pub mode: Option<RoomMode>,
    pub regulation: Option<RoomRegulation>,
    pub regulation_state: Option<RegulationState>,
    pub setpoint: Option<RoomSetpoint>,
    /// `Normal`; `Pause` while a pause runs; `Vacation` **as soon as a vacation is planned** (a
    /// month ahead, with the target and the house state unchanged): it means "a vacation is planned
    /// or running", **not** "this room is on the vacation temperature". Use [`is_paused`](Self::is_paused)
    /// to ask whether the room is held at the pause temperature.
    pub state: Option<RoomState>,
    pub zone: Option<ZoneName>,
    /// Reference only.
    pub sort_order: Option<i64>,
    /// Reference only.
    pub floor_setpoint: Option<FloorSetpoint>,
    /// The weekly schedule: only in the answer for one room, not in the list. A schedule that is
    /// present but not an object is `None` here and still in `raw`.
    pub schedule: Option<WeekSchedule>,
    /// The room's JSON exactly as the controller sent it.
    pub raw: Value,
}

impl RoomDetail {
    /// Read one room; only a missing or non-integer `id` is an error.
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let o = util::object(v, "a room")?;
        let id = util::integer(o, "id").ok_or("the room has no integer id")?;
        Ok(Self {
            id,
            name: util::text(o, "name"),
            ambient_temperature: util::number(o, "ambientTemperature"),
            has_temperature_sensor: util::boolean(o, "hasTemperatureSensor"),
            min_setpoint: util::number(o, "minSetpoint"),
            max_setpoint: util::number(o, "maxSetpoint"),
            mode: util::enum_of(o, "mode"),
            regulation: util::sub(o, "regulation").map(regulation),
            regulation_state: util::enum_of(o, "regulationState"),
            setpoint: util::sub(o, "setpoint").map(|s| RoomSetpoint {
                temperature: util::number(s, "temperature"),
                kind: util::enum_of(s, "type"),
            }),
            state: util::enum_of(o, "state"),
            zone: util::enum_of(o, "zone"),
            sort_order: util::integer(o, "sortOrder"),
            floor_setpoint: util::sub(o, "floorSetpoint").map(|f| FloorSetpoint {
                state: util::text(f, "state"),
                temperature: util::number(f, "temperature"),
            }),
            schedule: o
                .get("schedule")
                .and_then(|s| WeekSchedule::from_json(s).ok()),
            raw: v.clone(),
        })
    }

    /// Is the house paused, as this room shows it: its `mode` or `state` is `Pause`, or its
    /// setpoint is `Fixed` (all three come together). A room whose `state` is
    /// `Vacation` is **not** paused (that appears when a vacation is only planned).
    pub fn is_paused(&self) -> bool {
        self.mode == Some(RoomMode::Pause)
            || self.state == Some(RoomState::Pause)
            || self.setpoint.as_ref().and_then(|s| s.kind.as_ref()) == Some(&SetpointType::Fixed)
    }

    /// The temperature the room is heating to now.
    pub fn setpoint_temperature(&self) -> Option<f64> {
        self.setpoint.as_ref().and_then(|s| s.temperature)
    }
}

fn regulation(o: &Map<String, Value>) -> RoomRegulation {
    RoomRegulation {
        kind: util::enum_of(o, "type"),
        at_home_setpoint: util::number(o, "atHomeSetpoint"),
        away_setpoint: util::number(o, "awaySetpoint"),
        manual_setpoint: util::number(o, "manualSetpoint"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nulls_and_missing_fields_do_not_fail() {
        // The old `Room` fails on `"name": null`; this one does not.
        let r = RoomDetail::from_json(&json!({"id": 4, "name": null, "ambientTemperature": null,
            "setpoint": null, "regulation": {"type": null}, "zone": null, "schedule": null,
            "somethingNew": {"a": 1}}))
        .unwrap();
        assert_eq!(
            (
                r.id,
                r.name,
                r.ambient_temperature,
                r.setpoint,
                r.zone,
                r.schedule
            ),
            (4, None, None, None, None, None)
        );
        assert_eq!(r.regulation.unwrap().kind, None);
        assert_eq!(r.raw["somethingNew"]["a"], 1);
        assert!(RoomDetail::from_json(&json!({"name": "x"})).is_err());
        assert!(RoomDetail::from_json(&json!({"id": "4"})).is_err());
        assert!(RoomDetail::from_json(&json!([])).is_err());
        // Wrong types in optional fields are ignored, not fatal.
        let r = RoomDetail::from_json(
            &json!({"id": 1, "ambientTemperature": "warm", "setpoint": [1],
            "name": 5, "schedule": 3, "mode": 7}),
        )
        .unwrap();
        assert_eq!(
            (r.ambient_temperature, r.setpoint, r.schedule),
            (None, None, None)
        );
        assert_eq!(r.name.as_deref(), Some("5"));
        assert_eq!(r.mode, Some(RoomMode::Other("7".into())));
    }

    #[test]
    fn unknown_enum_values_are_kept() {
        let r = RoomDetail::from_json(&json!({"id": 1, "mode": "Eco", "regulationState": "Cooling",
            "state": "Frozen", "zone": "Upstairs", "setpoint": {"type": "Smart", "temperature": 20}})).unwrap();
        assert_eq!(r.mode, Some(RoomMode::Other("Eco".into())));
        assert_eq!(r.zone, Some(ZoneName::Other("Upstairs".into())));
        assert_eq!(r.setpoint_temperature(), Some(20.0));
        assert_eq!(
            r.setpoint.unwrap().kind,
            Some(SetpointType::Other("Smart".into()))
        );
    }
}
