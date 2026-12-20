//! The read-only entities for what the bridge knows about the house besides the rooms (see
//! [`super::house`]).
//!
//! The house's are on the device named `DEVICE_NAME` (`Danfoss Link`; identifier
//! `danfoss_link_controller`), a room's on the room's device `<DEVICE_NAME> <room>`
//! (`danfoss_link_<slug>`, the device of the room's climate entity), named without the room's
//! name: Home Assistant puts the device's name first, so `battery` on `Danfoss Link Kitchen`
//! reads `Danfoss Link Kitchen battery`. Each device is announced in one config with all its
//! entities ([`Place`]). Everything here is read-only: no command topic exists. The configs
//! are written out in full (`declare_raw`): they take several availability topics.
//!
//! # Entities
//!
//! | Object id | Kind | Class | Unit |
//! |---|---|---|---|
//! | `danfoss_house_state` | sensor | | |
//! | `danfoss_outdoor_temperature` | sensor, measurement | temperature | °C |
//! | `danfoss_clock_offset` | sensor, measurement, diagnostic | duration | s |
//! | `danfoss_firmware_version` | sensor, diagnostic | | |
//! | `danfoss_alarm_count` | sensor, measurement; attributes `alarms` | | |
//! | `danfoss_heating_problem` | binary sensor | problem | |
//! | `danfoss_ventilation_filter` | binary sensor | problem | |
//! | `danfoss_house_mode` | sensor | | |
//! | `danfoss_house_mode_end` | sensor | timestamp | |
//! | `danfoss_<room>_battery` | binary sensor (on = low) | battery | |
//! | `danfoss_<room>_mode` (rooms in a zone only) | sensor, diagnostic | | |
//!
//! The zones' modes, the plan temperatures and the mode of the rooms outside a zone are
//! **controls** (numbers and selects, [`super::live_controls`]), on the same devices.
//!
//! Unique ids are `danfoss_link_<object id without danfoss_>`, state topics `danfoss/_system/<x>`
//! for the house (`_system` cannot be the slug of a room, which never starts with `_`) and
//! `danfoss/<room>/<x>` for a room.
//!
//! # When they are unavailable
//!
//! Every entity has an availability list in mode `all`: the bridge status topic and one topic of
//! its own that says whether what it shows is known and fresh: `danfoss/_system/online/<read>`
//! for the house (`info`, `firmware`, `clock`, `status`, `outdoor`, `modes`, `mode_end`,
//! `alarms`, `zone`), `online` while that read worked and is not older than the limit,
//! `offline` otherwise (or when the bridge has stopped). The limit is the climate entities' (the
//! longer of ten minutes and three polls) for what is read every poll and three hours for what is
//! read once an hour (the zones). The per-room diagnostic sensors follow the room's own
//! `danfoss/<room>/available`, the battery sensors the alarms. The values are retained and
//! published again after a reconnect to the broker.
//!
//! # Rooms, names, times
//!
//! A room's sensors are named and identified by the slug of the room's name at the controller
//! ([`crate::ids::slug`]): a room renamed at the controller gets new entities (and keeps the old
//! ones, unavailable), exactly as its climate entity does. A room the controller stops listing
//! is not removed from the broker: its plan and mode sensors go unavailable with its
//! `danfoss/<room>/available`; its battery sensor follows the alarms only and keeps its last
//! value. No name holds anything but the room's own name; the controller's name for the home and
//! its serial number are never used. `danfoss_house_mode_end` is a timestamp with a zone
//! (`...Z`), real time (the controller's clock is corrected for); it is unavailable when no
//! active mode has an end. A negative clock offset (the controller behind) is a negative
//! `duration` in seconds.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crabode_mqtt::entities::{DeclareError, Device, DeviceEntities, Entities, RawEntity};
use danfoss_link::model::RoomMode;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::bridge::Snapshot;
use super::house::{
    HouseView, SLOW_STALE_AFTER, Stamped, fast_stale_after, house_state_text, room_mode_text,
    utc_text,
};
use super::ids::{MODEL, Naming, RoomIds, temperature_text};
use super::live_controls::{self, ControlSettings};
use super::schedule_editor;
use super::schedule_entities;

/// The device of the house-wide entities.
pub const DEVICE_ID: &str = "danfoss_link_controller";
/// One entity and what to publish for it now.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// `sensor`, `binary_sensor`, `text`, ...
    pub component: &'static str,
    pub object_id: String,
    pub place: Place,
    pub config: Value,
    /// State topic and payload; nothing for a value that is not known.
    pub states: Vec<(String, String)>,
}

/// What a tick has to put on the broker.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Plan {
    pub items: Vec<Item>,
    /// `danfoss/_system/online/<read>` and `online` or `offline`.
    pub online: Vec<(String, String)>,
}

/// The device of Home Assistant that an entity belongs to. Each one is announced in a single
/// config with all its entities, `homeassistant/device/<object id>/config`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// `DEVICE_NAME` (`danfoss_link_controller`): the house's entities and the zones'.
    House,
    /// `<DEVICE_NAME> <room>` (`danfoss_link_<slug>`): the room's climate entity and the room's
    /// other entities, named without the room's name (the device has it).
    Room(RoomIds),
}

impl Place {
    /// The device's object id, which is also its identifier.
    #[must_use]
    pub fn object_id(&self) -> String {
        match self {
            Self::House => DEVICE_ID.to_owned(),
            Self::Room(ids) => ids.unique_id(),
        }
    }

    #[must_use]
    pub fn device(&self, naming: &Naming) -> Device {
        let name = match self {
            Self::House => naming.device_name().to_owned(),
            Self::Room(ids) => format!("{} {}", naming.device_name(), ids.name),
        };
        Device::new(self.object_id())
            .name(name)
            .manufacturer("Danfoss")
            .model(MODEL)
    }

    /// Where the entities of this device are declared.
    ///
    /// # Errors
    ///
    /// The object id is not valid (a slug always is).
    pub fn entities(
        &self,
        entities: &Entities,
        naming: &Naming,
    ) -> Result<DeviceEntities, DeclareError> {
        entities.device(self.object_id(), self.device(naming))
    }
}

/// How an entity looks (the part of the config that is not the same for all).
pub(super) struct Look {
    pub(super) class: Option<&'static str>,
    pub(super) unit: Option<&'static str>,
    pub(super) measurement: bool,
    pub(super) diagnostic: bool,
    pub(super) attributes: Option<String>,
}

pub(super) const PLAIN: Look = Look {
    class: None,
    unit: None,
    measurement: false,
    diagnostic: false,
    attributes: None,
};

#[allow(clippy::too_many_arguments)]
pub(super) fn config(
    name: &str,
    suffix: &str,
    state_topic: &str,
    own_availability: &str,
    naming: &Naming,
    look: &Look,
    binary: bool,
) -> Value {
    let mut map = Map::new();
    map.insert("name".into(), json!(name));
    map.insert("unique_id".into(), json!(format!("danfoss_link_{suffix}")));
    let mut availability = vec![json!({"topic": naming.status_topic()})];
    if !own_availability.is_empty() {
        availability.push(json!({"topic": own_availability}));
    }
    map.insert("availability".into(), Value::Array(availability));
    map.insert("availability_mode".into(), json!("all"));
    map.insert("state_topic".into(), json!(state_topic));
    if let Some(class) = look.class {
        map.insert("device_class".into(), json!(class));
    }
    if let Some(unit) = look.unit {
        map.insert("unit_of_measurement".into(), json!(unit));
    }
    if look.measurement && !binary {
        map.insert("state_class".into(), json!("measurement"));
    }
    if look.diagnostic {
        map.insert("entity_category".into(), json!("diagnostic"));
    }
    if let Some(topic) = &look.attributes {
        map.insert("json_attributes_topic".into(), json!(topic));
    }
    Value::Object(map)
}

/// "ON" or "OFF" for a binary sensor or a switch.
pub(super) fn on_off(on: bool) -> String {
    if on { "ON" } else { "OFF" }.to_owned()
}

pub(super) fn is_fresh<T>(part: Option<&Stamped<T>>, now: Instant, limit: Duration) -> bool {
    part.is_some_and(|p| !p.is_stale(now, limit))
}

/// What to publish for the house as it is now. Pure: no broker, no clock but `now`.
///
/// `poll` is the bridge's poll interval (for the staleness limit).
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn plan(
    view: &HouseView,
    snapshot: &Snapshot,
    now: Instant,
    poll: Duration,
    naming: &Naming,
    settings: &ControlSettings,
    editors: &schedule_editor::Editors,
) -> Plan {
    let fast = fast_stale_after(poll);
    let running = snapshot.halted.is_none();
    let mut plan = Plan::default();
    let mut online = |read: &str, yes: bool| {
        plan.online.push((
            naming.online_topic(read),
            if yes && running { "online" } else { "offline" }.to_owned(),
        ));
    };
    let info_fresh = is_fresh(view.system.as_ref(), now, fast);
    let status_fresh = is_fresh(view.status.as_ref(), now, fast);
    let modes_fresh = is_fresh(view.modes.as_ref(), now, fast);
    let alarms_fresh = is_fresh(view.alarms.as_ref(), now, fast);
    let zone_fresh = is_fresh(view.zones.as_ref(), now, SLOW_STALE_AFTER);
    let system = view.system.as_ref().map(|s| &s.value);
    let status = view.status.as_ref().map(|s| &s.value);
    let offset = system.and_then(|s| s.clock_offset);
    let firmware = system.and_then(|s| s.firmware.clone());
    let outdoor = status.and_then(|s| s.outdoor_temperature);
    let mode_end = view.active_mode_end();
    online("info", info_fresh);
    online("firmware", info_fresh && firmware.is_some());
    online("clock", info_fresh && offset.is_some());
    online("status", status_fresh);
    online("outdoor", status_fresh && outdoor.is_some());
    online("modes", modes_fresh);
    online("mode_end", modes_fresh && mode_end.is_some());
    online("alarms", alarms_fresh);
    online("zone", zone_fresh);

    let mut items: Vec<Item> = Vec::new();
    let make = |component: &'static str,
                suffix: &str,
                name: &str,
                topic: String,
                read: &str,
                look: &Look,
                state: Option<String>|
     -> Item {
        Item {
            component,
            object_id: format!("danfoss_{suffix}"),
            place: Place::House,
            config: config(
                name,
                suffix,
                &topic,
                &naming.online_topic(read),
                naming,
                look,
                component == "binary_sensor",
            ),
            states: state.into_iter().map(|s| (topic.clone(), s)).collect(),
        }
    };

    items.push(make(
        "sensor",
        "house_state",
        "House state",
        naming.system_topic("house_state"),
        "status",
        &PLAIN,
        status.and_then(|s| s.house_state.as_ref()).map(|state| {
            // "at home, boost": the ventilation unit's boost is part of what the controller
            // calls the house state.
            let mut text = house_state_text(state);
            if view.boost_on() == Some(true) {
                text.push_str(", boost");
            }
            text
        }),
    ));
    items.push(make(
        "sensor",
        "outdoor_temperature",
        "Outdoor temperature",
        naming.system_topic("outdoor_temperature"),
        "outdoor",
        &Look {
            class: Some("temperature"),
            unit: Some("°C"),
            measurement: true,
            ..PLAIN
        },
        outdoor.map(temperature_text),
    ));
    items.push(make(
        "sensor",
        "clock_offset",
        "Clock offset",
        naming.system_topic("clock_offset"),
        "clock",
        &Look {
            class: Some("duration"),
            unit: Some("s"),
            measurement: true,
            diagnostic: true,
            ..PLAIN
        },
        offset.map(|o| o.seconds().to_string()),
    ));
    items.push(make(
        "sensor",
        "firmware_version",
        "Firmware version",
        naming.system_topic("firmware_version"),
        "firmware",
        &Look {
            diagnostic: true,
            ..PLAIN
        },
        firmware,
    ));
    let alarms = view.alarms.as_ref().map(|a| &a.value);
    let attributes_topic = naming.system_topic("alarm_attributes");
    let alarm_item_state = alarms.map(|a| a.len().to_string());
    items.push(make(
        "sensor",
        "alarm_count",
        "Alarms",
        naming.system_topic("alarm_count"),
        "alarms",
        &Look {
            measurement: true,
            attributes: Some(attributes_topic.clone()),
            ..PLAIN
        },
        alarm_item_state,
    ));
    if let Some(alarms) = alarms {
        let list: Vec<Value> = alarms
            .iter()
            .map(|a| {
                json!({
                    "id": a.id,
                    "level": a.level_text(),
                    "text": a.text,
                    "room": a.room_name,
                    "created": a.created,
                    "read": a.read,
                })
            })
            .collect();
        if let Some(item) = items.last_mut() {
            item.states
                .push((attributes_topic, json!({ "alarms": list }).to_string()));
        }
    }
    items.push(make(
        "binary_sensor",
        "heating_problem",
        "Heating problem",
        naming.system_topic("heating_problem"),
        "alarms",
        &Look {
            class: Some("problem"),
            ..PLAIN
        },
        alarms.map(|a| on_off(a.iter().any(|a| a.is_problem()))),
    ));
    items.push(make(
        "binary_sensor",
        "ventilation_filter",
        "Ventilation filter",
        naming.system_topic("ventilation_filter"),
        "alarms",
        &Look {
            class: Some("problem"),
            ..PLAIN
        },
        alarms.map(|a| on_off(a.iter().any(|a| a.ventilation))),
    ));
    items.push(make(
        "sensor",
        "house_mode",
        "House mode",
        naming.system_topic("house_mode"),
        "modes",
        &PLAIN,
        view.mode_text(),
    ));
    items.push(make(
        "sensor",
        "house_mode_end",
        "House mode ends",
        naming.system_topic("house_mode_end"),
        "mode_end",
        &Look {
            class: Some("timestamp"),
            ..PLAIN
        },
        mode_end.map(utc_text),
    ));
    // The zones' modes are selects ([`super::live_controls`]).

    // The rooms.
    let low_battery: BTreeSet<i64> = alarms
        .into_iter()
        .flatten()
        .filter(|a| a.battery)
        .filter_map(|a| a.room_id)
        .collect();
    for room in &snapshot.rooms {
        let ids = naming.room(&room.name);
        let available = ids.available_topic();
        let slug = &ids.slug;
        let sensor_of = |what: &str| naming.room_topic(slug, what);
        let has_sensor = room
            .raw
            .get("hasTemperatureSensor")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| room.ambient_temperature.is_some());
        if has_sensor {
            let topic = sensor_of("battery");
            items.push(Item {
                component: "binary_sensor",
                object_id: format!("danfoss_{slug}_battery"),
                place: Place::Room(ids.clone()),
                config: config(
                    "battery",
                    &format!("{slug}_battery"),
                    &topic,
                    &naming.online_topic("alarms"),
                    naming,
                    &Look {
                        class: Some("battery"),
                        ..PLAIN
                    },
                    true,
                ),
                states: alarms
                    .map(|_| (topic, on_off(low_battery.contains(&room.id))))
                    .into_iter()
                    .collect(),
            });
        }
        // The plan temperatures are numbers now, and the mode of a room outside the living zone a
        // select ([`super::live_controls`]). What stays is the mode of a room in the zone (it is
        // the zone's: the select for it is the zone's), read-only.
        if view.zone_of(room).is_some() {
            let regulation = room.regulation.as_ref();
            let topic = sensor_of("mode");
            items.push(Item {
                component: "sensor",
                object_id: format!("danfoss_{slug}_mode"),
                place: Place::Room(ids.clone()),
                config: config(
                    "mode",
                    &format!("{slug}_mode"),
                    &topic,
                    &available,
                    naming,
                    &Look {
                        diagnostic: true,
                        ..PLAIN
                    },
                    false,
                ),
                states: regulation
                    .and_then(|r| r.kind.as_deref())
                    .map(|k| room_mode_text(Some(&RoomMode::from_text(k))))
                    .into_iter()
                    .map(|state| (topic.clone(), state))
                    .collect(),
            });
        }
    }
    let inputs = live_controls::Inputs {
        view,
        snapshot,
        settings,
        naming,
        now,
        fast,
        control_fast: live_controls::control_stale_after(poll),
        editors,
    };
    live_controls::add(&mut items, &inputs, &mut online);
    // The weekly schedules (the zones' and those of the rooms outside a zone).
    schedule_entities::add(&mut items, &inputs, &mut online);
    plan.items = items;
    plan
}

struct Declared {
    entity: RawEntity,
    config: Value,
}

/// The handles of the declared entities of the house.
#[derive(Default)]
pub struct LiveHouse {
    declared: BTreeMap<String, Declared>,
    failed: BTreeSet<String>,
}

impl LiveHouse {
    /// How many entities are declared.
    #[must_use]
    pub fn len(&self) -> usize {
        self.declared.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.declared.is_empty()
    }

    /// Declares what is new or changed and publishes what is known. A value that did not
    /// change is not sent again (the framework sees to that).
    pub async fn apply(&mut self, entities: &Entities, naming: &Naming, plan: Plan) {
        self.apply_forced(entities, naming, plan, &BTreeSet::new())
            .await;
    }

    /// [`apply`](Self::apply), and the states of the entities named in `forced` (object ids) are
    /// published again even if they did not change: what a control that was refused, dropped or
    /// not taken shows snaps back to what the controller says.
    pub async fn apply_forced(
        &mut self,
        entities: &Entities,
        naming: &Naming,
        plan: Plan,
        forced: &BTreeSet<String>,
    ) {
        for item in &plan.items {
            let stale = self
                .declared
                .get(&item.object_id)
                .is_none_or(|d| d.config != item.config);
            if !stale {
                continue;
            }
            // A handle that is alive blocks declaring the same entity again.
            self.declared.remove(&item.object_id);
            let declared = match item.place.entities(entities, naming) {
                Ok(device) => {
                    device
                        .declare_raw(item.component, &item.object_id, item.config.clone())
                        .await
                }
                Err(error) => Err(error),
            };
            match declared {
                Ok(entity) => {
                    self.failed.remove(&item.object_id);
                    self.declared.insert(
                        item.object_id.clone(),
                        Declared {
                            entity,
                            config: item.config.clone(),
                        },
                    );
                }
                Err(error) => {
                    if self.failed.insert(item.object_id.clone()) {
                        tracing::warn!(
                            "floor heating: could not declare {}: {error}; trying again later",
                            item.object_id
                        );
                    }
                }
            }
        }
        // The availability topics ride on one of the entities (the first one).
        if let Some(carrier) = plan
            .items
            .iter()
            .find_map(|i| self.declared.get(&i.object_id))
        {
            for (topic, payload) in &plan.online {
                if let Err(error) = carrier.entity.publish_state(topic, payload.clone()).await {
                    tracing::warn!("floor heating: could not publish to {topic}: {error}");
                }
            }
        }
        for item in &plan.items {
            let Some(declared) = self.declared.get(&item.object_id) else {
                continue;
            };
            for (topic, payload) in &item.states {
                let result = if forced.contains(&item.object_id) {
                    declared
                        .entity
                        .publish_state_forced(topic, payload.clone())
                        .await
                } else {
                    declared.entity.publish_state(topic, payload.clone()).await
                };
                if let Err(error) = result {
                    tracing::warn!("floor heating: could not publish to {topic}: {error}");
                }
            }
        }
    }
}
