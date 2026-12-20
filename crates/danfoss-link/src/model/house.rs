//! The house as a whole: system information and status, the house modes, zones, temperature
//! settings, on/off devices and the API versions.

use super::enums::{HouseState, ModeKind, ModeState, OnOffState, RoomMode, TemperatureScale};
use super::schedule::{DaySchedule, WeekSchedule};
use super::time::{ClockOffset, TimeSpan, Timestamp, ZoneMark};
use super::util;
use serde_json::Value;
use std::time::SystemTime;

// ------------------------------------------------------------------------------------- info

/// `GET /api/system/info`. `name` and `serialNo` identify the installation: do not log them.
#[derive(Debug, Clone, PartialEq)]
pub struct SystemInfo {
    pub auto_update_software: Option<bool>,
    pub branding_type: Option<String>,
    /// If true the controller limits how long a pause may last (inferred from the name).
    pub limit_pause_duration: Option<bool>,
    pub name: Option<String>,
    pub serial_no: Option<String>,
    /// The controller's clock, with its zone mark (for example `+01:00`).
    pub system_time: Option<Timestamp>,
    /// Time since the controller started (`"1.08:20:45"`; a plain number is read as seconds, which
    /// is what the stand-in's default answer sends).
    pub uptime: Option<TimeSpan>,
    pub version: Option<String>,
    pub raw: Value,
}

impl SystemInfo {
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let o = util::object(v, "the system info")?;
        Ok(Self {
            auto_update_software: util::boolean(o, "autoUpdateSoftware"),
            branding_type: util::text(o, "brandingType"),
            limit_pause_duration: util::boolean(o, "limitPauseDuration"),
            name: util::text(o, "name"),
            serial_no: util::text(o, "serialNo"),
            system_time: util::text(o, "systemTime").and_then(|t| Timestamp::parse(&t).ok()),
            uptime: match o.get("uptime") {
                Some(Value::String(s)) => TimeSpan::parse(s).ok(),
                Some(Value::Number(n)) => n
                    .as_u64()
                    .and_then(|s| u32::try_from(s).ok())
                    .map(TimeSpan::from_seconds),
                _ => None,
            },
            version: util::text(o, "version"),
            raw: v.clone(),
        })
    }

    /// How far the controller's clock is from `now` (the caller's real time when the answer was
    /// read). `None` if the answer had no usable `systemTime`.
    pub fn clock_offset(&self, now: SystemTime) -> Option<ClockOffset> {
        ClockOffset::measure(self.system_time.as_ref()?, now)
    }
}

// ----------------------------------------------------------------------------------- status

/// `GET /api/system/status`.
#[derive(Debug, Clone, PartialEq)]
pub struct SystemStatus {
    /// What the house is doing now, from the schedule's current period. The part after a comma
    /// (`"AtHome,..."` while overridden, from the reference) is cut off; see
    /// [`current_state_text`](Self::current_state_text).
    pub current_state: Option<HouseState>,
    /// **Every** part of `currentState`, which can be a list in one string: during boost it read
    /// `"AtHome, Boost"` (seen on firmware 4.2.1797). The first is the base state. Nothing is lost: a part
    /// with no name is `Other(text)`.
    pub states: Vec<HouseState>,
    /// `currentState` exactly as sent.
    pub current_state_text: Option<String>,
    /// °C; only with an outdoor sensor.
    pub outdoor_temperature: Option<f64>,
    /// Today's periods (a flat list), with the overrides.
    pub schedule: DaySchedule,
    /// Today's periods without overrides.
    pub normal_schedule: DaySchedule,
    pub raw: Value,
}

impl SystemStatus {
    /// Is boost on (any part of `currentState` is `Boost`)?
    pub fn is_boost(&self) -> bool {
        self.states.contains(&HouseState::Boost)
    }

    /// The state without boost: `AtHome` for `"AtHome, Boost"`, `Manual` for `"Manual"`.
    pub fn base_state(&self) -> Option<&HouseState> {
        self.states.iter().find(|s| **s != HouseState::Boost)
    }

    pub fn from_json(v: &Value) -> Result<Self, String> {
        let o = util::object(v, "the system status")?;
        let text = util::text(o, "currentState");
        Ok(Self {
            current_state: text
                .as_deref()
                .map(|t| HouseState::from_text(t.split(',').next().unwrap_or(t).trim())),
            states: text
                .as_deref()
                .map(|t| {
                    t.split(',')
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(HouseState::from_text)
                        .collect()
                })
                .unwrap_or_default(),
            current_state_text: text,
            outdoor_temperature: util::number(o, "outdoorTemperature"),
            schedule: o
                .get("schedule")
                .map(DaySchedule::from_json)
                .unwrap_or_default(),
            normal_schedule: o
                .get("normalSchedule")
                .map(DaySchedule::from_json)
                .unwrap_or_default(),
            raw: v.clone(),
        })
    }
}

// -------------------------------------------------------------------------------- versions

/// `GET /api/system/apiversions`: `{"versions": [1, 2, 3, 4]}` (seen on firmware 4.2.1797).
#[derive(Debug, Clone, PartialEq)]
pub struct ApiVersions {
    pub versions: Vec<i64>,
    pub raw: Value,
}

impl ApiVersions {
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let list = match v {
            Value::Object(o) => o.get("versions"),
            Value::Array(_) => Some(v),
            other => return Err(format!("the API versions are {}", util::kind(other))),
        };
        Ok(Self {
            versions: list
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default(),
            raw: v.clone(),
        })
    }
}

// ------------------------------------------------------------------------------------ modes

/// One house mode (`/api/modes`, `/api/modes/{kind}`). A mode is an override: while the house
/// follows its weekly schedules every mode is `Inactive`.
///
/// **Seen on firmware 4.2.1797:** `AtHome` `Active` with `rooms`, `startTime`
/// and `endTime`; `Vacation` `Planned` and `Pause` `Active`, each with `startTime` and `endTime`.
/// These two are **local times without a zone, on the controller's own clock**
/// (which can differ from real time): use [`start`](Self::start) / [`end`](Self::end) and then
/// [`Clock::real_from_mode_time`](crate::control::Clock::real_from_mode_time) for real time. Not
/// seen: `startTimeUtc` / `endTimeUtc` (reference only), a vacation or boost that is `Active`, and
/// any mode with no end. All fields are optional, and the whole JSON is in `raw`.
#[derive(Debug, Clone, PartialEq)]
pub struct HouseMode {
    /// `AtHome` ("home now" for chosen rooms), `Vacation`, `Pause`, `Boost`.
    pub kind: ModeKind,
    pub state: Option<ModeState>,
    /// Seen: `startTime` (local keys; used when `systemTime` has an offset), `2026-11-04T18:43:21`.
    pub start_time: Option<Timestamp>,
    /// Seen: `endTime`, `2026-11-04T18:53:00`; the controller chooses one for "home now" (the start
    /// of the next at-home period).
    pub end_time: Option<Timestamp>,
    /// Reference only: `startTimeUtc` (used when `systemTime` ends in `Z`).
    pub start_time_utc: Option<Timestamp>,
    /// Reference only: `endTimeUtc`.
    pub end_time_utc: Option<Timestamp>,
    /// Seen: the room ids an `AtHome` mode covers (`None` if the key is absent).
    pub rooms: Option<Vec<i64>>,
    pub raw: Value,
}

impl HouseMode {
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let o = util::object(v, "a mode")?;
        let ts = |key: &str| util::text(o, key).and_then(|t| Timestamp::parse(&t).ok());
        Ok(Self {
            kind: util::enum_of(o, "type").ok_or("the mode has no type")?,
            state: util::enum_of(o, "state"),
            start_time: ts("startTime"),
            end_time: ts("endTime"),
            start_time_utc: ts("startTimeUtc"),
            end_time_utc: ts("endTimeUtc"),
            rooms: o
                .get("rooms")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_i64).collect()),
            raw: v.clone(),
        })
    }

    pub fn is_active(&self) -> bool {
        self.state == Some(ModeState::Active)
    }

    /// A vacation that has not started yet (seen: `Planned`).
    pub fn is_planned(&self) -> bool {
        self.state == Some(ModeState::Planned)
    }

    /// When it starts, as the app reads it: with a `systemTime` that has an offset the local
    /// key is used (then the UTC one), otherwise the UTC key first. A time outside 1970 to 2099
    /// is "no date" (`None`). A time written without a zone gets the zone of `system_time`
    /// (its offset, else UTC). The time is on the controller's clock, see [`ClockOffset`].
    pub fn start(&self, system_time: &Timestamp) -> Option<Timestamp> {
        pick(&self.start_time, &self.start_time_utc, system_time)
    }

    /// When it ends; see [`start`](Self::start). `2099-12-31T23:59:59` is "no end".
    pub fn end(&self, system_time: &Timestamp) -> Option<Timestamp> {
        pick(&self.end_time, &self.end_time_utc, system_time)
    }
}

fn pick(
    local: &Option<Timestamp>,
    utc: &Option<Timestamp>,
    system_time: &Timestamp,
) -> Option<Timestamp> {
    let offset = match system_time.zone {
        ZoneMark::Offset(s) => Some(s),
        _ => None,
    };
    // Which key it came from decides what a time without a zone means: the `...Utc` keys are
    // UTC, the plain keys are on the controller's offset (UTC if it has none).
    let (first, from_utc_key) = if offset.is_some() {
        match (local, utc) {
            (Some(l), _) => (l, false),
            (None, Some(u)) => (u, true),
            (None, None) => return None,
        }
    } else {
        match (utc, local) {
            (Some(u), _) => (u, true),
            (None, Some(l)) => (l, false),
            (None, None) => return None,
        }
    };
    if first.is_no_date() {
        return None;
    }
    let mut t = first.clone();
    if t.zone == ZoneMark::None {
        t.zone = if from_utc_key {
            ZoneMark::Utc
        } else {
            offset.map_or(ZoneMark::Utc, ZoneMark::Offset)
        };
    }
    Some(t)
}

// ------------------------------------------------------------------------------------ zones

/// A zone (`/api/zones`, `/api/zones/living`): rooms that share one regulation type and one
/// schedule. The controller seen had one, `Living`.
#[derive(Debug, Clone, PartialEq)]
pub struct Zone {
    pub name: String,
    pub regulation_type: Option<RoomMode>,
    pub rooms: Vec<i64>,
    pub schedule: Option<WeekSchedule>,
    pub raw: Value,
}

impl Zone {
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let o = util::object(v, "a zone")?;
        Ok(Self {
            name: util::text(o, "name").ok_or("the zone has no name")?,
            regulation_type: util::enum_of(o, "regulationType"),
            rooms: o
                .get("rooms")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_i64).collect())
                .unwrap_or_default(),
            schedule: o
                .get("schedule")
                .and_then(|s| WeekSchedule::from_json(s).ok()),
            raw: v.clone(),
        })
    }

    pub fn contains_room(&self, id: i64) -> bool {
        self.rooms.contains(&id)
    }
}

// ---------------------------------------------------------------------------------- settings

/// A temperature and its allowed range.
#[derive(Debug, Clone, PartialEq)]
pub struct SetpointRange {
    pub min_setpoint: Option<f64>,
    pub max_setpoint: Option<f64>,
    pub setpoint: Option<f64>,
}

/// `GET /api/settings/temperature`. Seen on firmware 4.2.1797: pause 6 (range 4 to 10), vacation 15 (range 5 to 35).
#[derive(Debug, Clone, PartialEq)]
pub struct TemperatureSettings {
    pub pause_temperature: Option<SetpointRange>,
    pub vacation_temperature: Option<SetpointRange>,
    /// Seen on firmware 4.2.1797 as `"Celcius"`.
    pub temperature_scale: Option<TemperatureScale>,
    pub raw: Value,
}

impl TemperatureSettings {
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let o = util::object(v, "the temperature settings")?;
        let range = |key: &str| {
            util::sub(o, key).map(|r| SetpointRange {
                min_setpoint: util::number(r, "minSetpoint"),
                max_setpoint: util::number(r, "maxSetpoint"),
                setpoint: util::number(r, "setpoint"),
            })
        };
        Ok(Self {
            pause_temperature: range("pauseTemperature"),
            vacation_temperature: range("vacationTemperature"),
            temperature_scale: util::enum_of(o, "temperatureScale"),
            raw: v.clone(),
        })
    }
}

// ------------------------------------------------------------------------------- on/off devices

/// An on/off output (a plug or relay). **Reference only: not seen on a controller**, so the fields
/// are from the reference's notes.
#[derive(Debug, Clone, PartialEq)]
pub struct OnOffDevice {
    pub id: i64,
    pub name: Option<String>,
    pub state: Option<OnOffState>,
    pub raw: Value,
}

impl OnOffDevice {
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let o = util::object(v, "an on/off device")?;
        Ok(Self {
            id: util::integer(o, "id").ok_or("the device has no integer id")?,
            name: util::text(o, "name"),
            state: util::enum_of(o, "state"),
            raw: v.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn info_with_every_kind_of_uptime() {
        let i = SystemInfo::from_json(
            &json!({"uptime": "1.08:20:45", "systemTime": "2026-11-04T16:49:02+01:00",
            "name": null, "extra": 1}),
        )
        .unwrap();
        assert_eq!(
            i.uptime,
            Some(TimeSpan::from_seconds(86_400 + 8 * 3600 + 20 * 60 + 45))
        );
        assert_eq!(i.name, None);
        assert_eq!(
            SystemInfo::from_json(&json!({"uptime": 1234}))
                .unwrap()
                .uptime,
            Some(TimeSpan::from_seconds(1234))
        );
        let i = SystemInfo::from_json(&json!({"uptime": "soon", "systemTime": "now"})).unwrap();
        assert!(i.uptime.is_none() && i.system_time.is_none());
        assert_eq!(i.clock_offset(SystemTime::now()), None);
        assert!(SystemInfo::from_json(&json!(null)).is_err());
    }

    #[test]
    fn status_cuts_the_comma_part_and_keeps_unknown_states() {
        let s = SystemStatus::from_json(&json!({"currentState": "AtHome,Boost", "schedule": null}))
            .unwrap();
        assert_eq!(s.current_state, Some(HouseState::AtHome));
        assert_eq!(s.current_state_text.as_deref(), Some("AtHome,Boost"));
        assert!(s.schedule.periods.is_empty());
        let s = SystemStatus::from_json(&json!({"currentState": "Party"})).unwrap();
        assert_eq!(s.current_state, Some(HouseState::Other("Party".into())));
        assert_eq!(s.outdoor_temperature, None);
    }

    #[test]
    fn api_versions_in_both_shapes() {
        assert_eq!(
            ApiVersions::from_json(&json!({"versions": [1, 2, "x", 3]}))
                .unwrap()
                .versions,
            vec![1, 2, 3]
        );
        assert_eq!(
            ApiVersions::from_json(&json!([4, 5])).unwrap().versions,
            vec![4, 5]
        );
        assert!(
            ApiVersions::from_json(&json!({}))
                .unwrap()
                .versions
                .is_empty()
        );
        assert!(ApiVersions::from_json(&json!("x")).is_err());
    }

    #[test]
    fn a_time_with_no_zone_means_what_its_key_means() {
        let local_sys = Timestamp::parse("2026-11-04T16:49:02+01:00").unwrap();
        let utc_sys = Timestamp::parse("2026-11-04T15:49:02Z").unwrap();
        // Only a `...Utc` key, written without a `Z`: still UTC, whatever the controller's offset.
        let m = HouseMode::from_json(&json!({"type": "Pause", "state": "Active",
            "startTimeUtc": "2026-11-08T07:00:00"}))
        .unwrap();
        let want = Timestamp::parse("2026-11-08T07:00:00Z")
            .unwrap()
            .unix_seconds();
        assert_eq!(m.start(&local_sys).unwrap().unix_seconds(), want);
        assert_eq!(m.start(&utc_sys).unwrap().unix_seconds(), want);
        // Only a plain key, no zone: local with an offset, UTC on a `Z` controller.
        let m = HouseMode::from_json(&json!({"type": "Pause", "state": "Active",
            "endTime": "2026-11-08T08:00:00"}))
        .unwrap();
        assert_eq!(m.end(&local_sys).unwrap().unix_seconds(), want);
        assert_eq!(m.end(&utc_sys).unwrap().unix_seconds(), want + 3600);
        // No end at all.
        let m = HouseMode::from_json(&json!({"type": "Pause", "state": "Active",
            "endTime": "2099-12-31T23:59:59"}))
        .unwrap();
        assert_eq!(m.end(&local_sys), None);
    }

    #[test]
    fn modes_from_the_reference_parse_and_pick_the_right_time_key() {
        // The shapes below are from the reference's notes; not seen on a controller.
        let m = HouseMode::from_json(&json!({"type": "Vacation", "state": "Planned",
            "startTime": "2026-11-08T08:00:00", "endTime": "2026-11-15T18:00:00",
            "startTimeUtc": "2026-11-08T07:00:00Z", "endTimeUtc": "2026-11-15T17:00:00Z", "unknown": true}))
        .unwrap();
        assert!(m.is_planned() && !m.is_active());
        let local_sys = Timestamp::parse("2026-11-04T16:49:02+01:00").unwrap();
        let utc_sys = Timestamp::parse("2026-11-04T15:49:02Z").unwrap();
        let s = m.start(&local_sys).unwrap();
        assert_eq!(s.text, "2026-11-08T08:00:00");
        assert_eq!(
            s.zone,
            ZoneMark::Offset(3600),
            "a time with no zone gets the controller's offset"
        );
        let s = m.start(&utc_sys).unwrap();
        assert_eq!(s.text, "2026-11-08T07:00:00Z");
        assert_eq!(
            s.unix_seconds(),
            m.start(&local_sys).unwrap().unix_seconds()
        );
        // Only the other key set present: still found.
        let p = HouseMode::from_json(
            &json!({"type": "Pause", "state": "Active", "endTimeUtc": "2026-11-04T16:00:00Z"}),
        )
        .unwrap();
        assert!(p.is_active());
        assert_eq!(p.end(&local_sys).unwrap().text, "2026-11-04T16:00:00Z");
        assert_eq!(p.start(&local_sys), None);
        // "No end".
        let at = HouseMode::from_json(
            &json!({"type": "AtHome", "state": "Active", "rooms": [0, 2, "x", 3],
            "endTime": "2099-12-31T23:59:59"}),
        )
        .unwrap();
        assert_eq!(at.rooms, Some(vec![0, 2, 3]));
        assert_eq!(at.end(&local_sys), None);
    }

    #[test]
    fn modes_tolerate_absent_and_odd_fields() {
        let m = HouseMode::from_json(&json!({"type": "Boost"})).unwrap();
        assert_eq!((m.state, m.rooms, m.start_time), (None, None, None));
        let m = HouseMode::from_json(
            &json!({"type": "Teleport", "state": "Maybe", "startTime": "soon", "rooms": "all"}),
        )
        .unwrap();
        assert_eq!(m.kind, ModeKind::Other("Teleport".into()));
        assert_eq!(m.state, Some(ModeState::Other("Maybe".into())));
        assert_eq!((m.start_time, m.rooms), (None, None));
        assert!(HouseMode::from_json(&json!({"state": "Active"})).is_err());
    }

    #[test]
    fn zones_settings_and_devices() {
        let z = Zone::from_json(&json!({"name": "Living", "regulationType": "Schedule", "rooms": [1, 2, "x"], "schedule": 5})).unwrap();
        assert!(z.contains_room(2) && !z.contains_room(3));
        assert_eq!(z.schedule, None);
        assert!(Zone::from_json(&json!({"rooms": []})).is_err());
        let t = TemperatureSettings::from_json(
            &json!({"temperatureScale": "Kelvin", "pauseTemperature": {"setpoint": 6}}),
        )
        .unwrap();
        assert_eq!(
            t.temperature_scale,
            Some(TemperatureScale::Other("Kelvin".into()))
        );
        assert_eq!(t.pause_temperature.unwrap().setpoint, Some(6.0));
        assert_eq!(t.vacation_temperature, None);
        assert!(OnOffDevice::from_json(&json!({"name": "x"})).is_err());
        assert_eq!(
            OnOffDevice::from_json(&json!({"id": 1, "state": "Dim"}))
                .unwrap()
                .state,
            Some(OnOffState::Other("Dim".into()))
        );
    }
}
