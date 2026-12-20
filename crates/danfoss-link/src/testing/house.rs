//! The parts of the fake controller beyond the rooms: system information and status, the house
//! modes, alarms, on/off devices, settings and zones, with **the shapes a controller with
//! firmware 4.2.1797 sends**.
//!
//! By default a [`FakeGrid`](super::FakeGrid) has no house: those paths answer as they always
//! did (`/api/system/info` with a tiny object, everything else 400 "Unsupported"). Give it one
//! with [`FakeGrid::set_house`](super::FakeGrid::set_house), or load the synthetic survey
//! fixture (a made-up house with ten rooms) with
//! [`FakeGrid::seed_from_survey`](super::FakeGrid::seed_from_survey).
//!
//! The rooms are set with `FakeGrid::set_rooms`; the survey loader fills them too.
//! Everything here is held as the JSON the controller sends, so a test can change any of it
//! ([`FakeGrid::update_house`](super::FakeGrid::update_house)), and writes change the same state
//! and the reads show it.
//!
//! `GET` is served from this model. Writes (`PATCH` and `PUT`) change it, and the rooms, in
//! `writes.rs`: with a house set, every write the controller is known to take is accepted and
//! changes the state the way the reference describes (or, marked there, the way the fake guesses).
//! Without a house only the room `PATCH` of the original fake is served.

use super::rooms::rooms_fixture;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What the fake controller says about the house.
#[derive(Debug, Clone, PartialEq)]
pub struct House {
    /// `GET /api/system/info`.
    pub info: Value,
    /// `GET /api/system/status`.
    pub status: Value,
    /// `GET /api/system/apiversions`.
    pub api_versions: Value,
    /// `GET /api/modes`; `GET /api/modes/{kind}` finds the entry by its lower-cased `type`.
    pub modes: Vec<Value>,
    /// `GET /api/alarms` and `/api/alarms/{id}`.
    pub alarms: Vec<Value>,
    /// `GET /api/onoffdevices` and `/api/onoffdevices/{id}`.
    pub on_off_devices: Vec<Value>,
    /// `GET /api/settings/temperature`.
    pub temperature_settings: Value,
    /// `GET /api/zones`; `GET /api/zones/{name}` finds the entry by its lower-cased `name`.
    pub zones: Vec<Value>,
    /// Paths (like `/api/settings`) whose `GET` answers 400 with **no body at all**, so that the
    /// message has `"content":}}` in it, as a real controller's does.
    pub empty_400: Vec<String>,
    /// What each room was doing before a mode (pause, home now, vacation, boost) took it over, to
    /// give back when the mode ends (a guess; see `writes.rs`).
    /// Empty while no mode is active.
    pub saved_rooms: BTreeMap<i64, Value>,
    /// What each room's `state` was before a **planned** vacation made it `Vacation` (the
    /// controller does that at once, with targets unchanged), to give back when the vacation is
    /// cancelled. Kept apart from `saved_rooms`: a planned vacation does not take a room over, so
    /// its target can still be written.
    pub saved_states: BTreeMap<i64, Value>,
    /// The house's `currentState` before a pause made it `Pause`.
    pub saved_house_state: Option<Value>,
    /// The house's `currentState`, `schedule` and `normalSchedule` before the living zone went to
    /// Manual (the status then has no schedule keys at all).
    pub saved_zone_status: Option<Value>,
}

fn day(periods: &[(&str, &str, &str)]) -> Value {
    Value::Array(
        periods
            .iter()
            .map(|(a, b, s)| json!({"startTimeFromMidnight": a, "endTimeFromMidnight": b, "state": s}))
            .collect(),
    )
}

impl House {
    /// A small, consistent house to go with the three default rooms: one living zone with the
    /// living room, four inactive modes, no alarms, no on/off devices. Its clock is fixed:
    /// `systemTime` never changes.
    pub fn small() -> Self {
        let weekday = day(&[
            ("00:00:00", "06:00:00", "Away"),
            ("06:00:00", "08:00:00", "AtHome"),
            ("08:00:00", "16:00:00", "Away"),
            ("16:00:00", "21:30:00", "AtHome"),
            ("21:30:00", "1.00:00:00", "Away"),
        ]);
        let periods = weekday;
        let living_room_schedule = rooms_fixture()[0]["schedule"].clone();
        Self {
            info: json!({
                "autoUpdateSoftware": true,
                "brandingType": "Danfoss",
                "limitPauseDuration": false,
                "name": "Fake home",
                "serialNo": "0000000000",
                "systemTime": "2026-11-04T12:00:00+01:00",
                "uptime": "0.01:00:00",
                "version": "4.2.1797",
            }),
            status: json!({
                "currentState": "AtHome",
                "outdoorTemperature": 5.0,
                "schedule": periods.clone(),
                "normalSchedule": periods,
            }),
            api_versions: json!({"versions": [1, 2, 3, 4]}),
            modes: ["AtHome", "Vacation", "Pause", "Boost"]
                .iter()
                .map(|t| json!({"type": t, "state": "Inactive"}))
                .collect(),
            alarms: Vec::new(),
            on_off_devices: Vec::new(),
            temperature_settings: json!({
                "pauseTemperature": {"maxSetpoint": 10.0, "minSetpoint": 4.0, "setpoint": 6.0},
                "temperatureScale": "Celcius",
                "vacationTemperature": {"maxSetpoint": 35.0, "minSetpoint": 5.0, "setpoint": 15.0},
            }),
            zones: vec![json!({
                "name": "Living",
                "regulationType": "Schedule",
                "rooms": [0],
                "schedule": living_room_schedule,
            })],
            empty_400: vec!["/api/settings".into()],
            saved_rooms: BTreeMap::new(),
            saved_states: BTreeMap::new(),
            saved_house_state: None,
            saved_zone_status: None,
        }
    }

    /// The directory of the synthetic survey fixture: `tests/fixtures/synthetic/survey`, a path
    /// inside the crate's source directory (`CARGO_MANIFEST_DIR`).
    pub fn survey_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/synthetic/survey")
    }

    /// Load the house, and its rooms (each with its weekly schedule), from the files of a
    /// survey: `api-system-info.json`, `api-rooms.json`, `api-rooms-{id}.json`, and so on.
    /// Returns the house and the rooms as `GET /api/rooms/{id}` shows them.
    pub fn from_survey(dir: &Path) -> Result<(Self, Vec<Value>), String> {
        let load = |name: &str| -> Result<(u16, Value, Value), String> {
            let path = dir.join(name);
            let text =
                std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let file: Value =
                serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
            let status = file["status"].as_u64().unwrap_or(0) as u16;
            Ok((status, file["body"].clone(), file["path"].clone()))
        };
        let body = |name: &str| -> Result<Value, String> {
            let (status, body, _) = load(name)?;
            if status != 200 {
                return Err(format!("{name} has status {status}, not 200"));
            }
            Ok(body)
        };
        let list = |name: &str| -> Result<Vec<Value>, String> {
            match body(name)? {
                Value::Array(items) => Ok(items),
                other => Err(format!("{name} is not a list: {other}")),
            }
        };
        let mut rooms = Vec::new();
        for room in list("api-rooms.json")? {
            let id = room["id"]
                .as_i64()
                .ok_or("a room without an id in api-rooms.json")?;
            rooms.push(body(&format!("api-rooms-{id}.json"))?);
        }
        let mut empty_400 = Vec::new();
        let (status, content, path) = load("api-settings.json")?;
        if status >= 400 && content.as_object().is_some_and(|o| o.is_empty()) {
            empty_400.push(path.as_str().unwrap_or("/api/settings").to_owned());
        }
        let house = Self {
            info: body("api-system-info.json")?,
            status: body("api-system-status.json")?,
            api_versions: body("api-system-apiversions.json")?,
            modes: list("api-modes.json")?,
            alarms: list("api-alarms.json")?,
            on_off_devices: list("api-onoffdevices.json")?,
            temperature_settings: body("api-settings-temperature.json")?,
            zones: list("api-zones.json")?,
            empty_400,
            saved_rooms: BTreeMap::new(),
            saved_states: BTreeMap::new(),
            saved_house_state: None,
            saved_zone_status: None,
        };
        Ok((house, rooms))
    }

    /// The answer to a `GET` (the path without its leading slash), or `None` if this model does
    /// not serve that path (rooms are served by the caller).
    pub(super) fn get(&self, path: &str) -> Option<(u64, Option<Value>)> {
        let not_found = || (404, Some(json!({"errorMessages": ["Not found"]})));
        let find = |items: &[Value], matches: &dyn Fn(&Value) -> bool| -> (u64, Option<Value>) {
            items
                .iter()
                .find(|v| matches(v))
                .map_or_else(not_found, |v| (200, Some(v.clone())))
        };
        let lower = |v: &Value, key: &str| v[key].as_str().map(str::to_ascii_lowercase);
        let list = |items: &[Value]| (200, Some(Value::Array(items.to_vec())));
        Some(match path {
            "api/system/info" => (200, Some(self.info.clone())),
            "api/system/status" => (200, Some(self.status.clone())),
            "api/system/apiversions" => (200, Some(self.api_versions.clone())),
            "api/modes" => list(&self.modes),
            "api/alarms" => list(&self.alarms),
            "api/onoffdevices" => list(&self.on_off_devices),
            "api/settings/temperature" => (200, Some(self.temperature_settings.clone())),
            "api/zones" => list(&self.zones),
            p if self
                .empty_400
                .iter()
                .any(|e| e.trim_start_matches('/') == p) =>
            {
                (400, None)
            }
            p => {
                if let Some(kind) = p.strip_prefix("api/modes/") {
                    find(&self.modes, &|m| lower(m, "type").as_deref() == Some(kind))
                } else if let Some(id) = p.strip_prefix("api/alarms/") {
                    find(&self.alarms, &|a| {
                        a["id"].as_i64().is_some_and(|n| n.to_string() == id)
                    })
                } else if let Some(id) = p.strip_prefix("api/onoffdevices/") {
                    find(&self.on_off_devices, &|d| {
                        d["id"].as_i64().is_some_and(|n| n.to_string() == id)
                    })
                } else {
                    let name = p.strip_prefix("api/zones/")?;
                    find(&self.zones, &|z| lower(z, "name").as_deref() == Some(name))
                }
            }
        })
    }

    /// Does a `GET` of this path (with its leading slash) answer with no body at all?
    pub(super) fn is_empty_400(&self, uri: &str) -> bool {
        self.empty_400.iter().any(|e| e == uri)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_survey_loads() {
        let (house, rooms) = House::from_survey(&House::survey_dir()).unwrap();
        assert_eq!(rooms.len(), 10);
        assert!(rooms.iter().all(|r| r["schedule"].is_object()));
        assert_eq!(house.modes.len(), 4);
        assert_eq!(house.alarms.len(), 2);
        assert_eq!(house.empty_400, vec!["/api/settings".to_owned()]);
        assert!(House::from_survey(Path::new("no/such/dir")).is_err());
    }

    #[test]
    fn small_house_serves_its_paths_and_is_json() {
        let h = House::small();
        assert_eq!(h.get("api/modes/boost").unwrap().0, 200);
        assert_eq!(h.get("api/modes/teleport").unwrap().0, 404);
        assert_eq!(h.get("api/zones/living").unwrap().0, 200);
        assert_eq!(h.get("api/alarms/1").unwrap().0, 404);
        assert_eq!(h.get("api/settings").unwrap(), (400, None));
        assert!(h.get("api/rooms").is_none());
        assert!(h.get("api/unknown").is_none());
    }
}
