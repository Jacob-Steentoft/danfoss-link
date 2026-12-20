//! The **controls**: the switches, numbers, selects and the button on the bridge's devices
//! ([`super::live_house`]) with which the heating is run from Home Assistant. A read-only
//! bridge declares them too and refuses every command.
//!
//! Every control has a state that is **what the controller reports**, never the command: the
//! command is turned into a request ([`super::controls`], one write path for everything), and when
//! the request has come to an end (took effect, refused, dropped, not taken, unknown) the control is
//! published again from the controller's state ([`object_ids`]), so a refused control snaps back.
//!
//! # The controls
//!
//! Unique ids are `danfoss_link_<name>`, object ids `danfoss_<name>`, state topics
//! `danfoss/_system/<name>` (a room's: `danfoss/<room>/<what>`), command topics the same with
//! `/set`. Those without a room are on the house's device, a room's on the room's device (named
//! without the room's name: `at-home temperature`).
//!
//! | Name | Kind | On / a value sends | Off | State |
//! |---|---|---|---|---|
//! | `ventilation_boost` | switch | `BoostStart` | `BoostStop` | the boost mode is active |
//! | `ventilation_boost_end` | sensor, timestamp | | | when the boost ends (real time) |
//! | `pause_heating` | switch | `PauseStart` until now + `pause_length` | `PauseResume` | the pause mode is active |
//! | `pause_length` | number, config, 1 to 72 h | the length for the next pause | | what the bridge keeps |
//! | `vacation` | switch | `VacationNow` if `vacation_length` is 0, else `VacationPlan` | `VacationCancel` | a vacation is planned or active |
//! | `vacation_length` | number, config, 0 to 60 days | the length for the next vacation (0: no end) | | what the bridge keeps |
//! | `vacation_status` | sensor, enum | | | `off`, `planned`, `active` |
//! | `vacation_starts`, `vacation_ends` | sensor, timestamp | | | when the planned or active vacation starts and ends (real time; no end: `vacation_ends` is unavailable) |
//! | `home_now` | switch | `HomeNow` for the rooms of the zones | `HomeNowStop` | the at-home mode is active |
//! | `vacation_temperature` | number, config | `VacationTemperature` | | the setting (limits as the controller says) |
//! | `<room>_at_home_temperature`, `<room>_away_temperature` | number, config, step 0.5 | `RoomTemperatures` of the room | | the room's plan |
//! | `<room>_regulation_mode` | select, config | `RoomMode` (a room outside a zone) | | the room's regulation |
//! | `<zone>_zone_mode` (`living_zone_mode`) | select, config | `ZoneMode` | | the zone's regulation |
//! | `mark_alarms_read` | button | one `AlarmRead` for each unread alarm | | |
//! | `<zone>_zone_<day>`, `<room>`'s `schedule_<day>` (and `weekdays`, `weekend`) | text, config | `ZoneSchedule` / `RoomSchedule` for those days | | the day(s) as text; see [`super::schedule_entities`], which owns these and the schedule sensors |
//!
//! `<zone>` is the slug of the zone's name (`living` for the zone `Living`). The controller takes
//! writes for the living zone only: a command for another zone's mode or schedule is refused.
//!
//! **Not here:** a *manual temperature* per room (for a room on Manual the climate entity's target
//! is the manual temperature), and the pause temperature (writing it raises every room's lowest
//! allowed target for good).
//!
//! **The end of the boost** is whatever the controller reports for the mode, whoever started it.
//! A boost started at the ventilation unit itself may have no end to show; then the sensor is
//! unavailable, and the bridge logs it once.
//!
//! The end of a pause is the `house_mode_end` sensor.
//!
//! The two lengths are the bridge's own (the controller has none). They are retained at the
//! broker like every state, and read back from there when the bridge starts; without them they
//! are 2 hours and 7 days.
//!
//! # Availability
//!
//! As for the other entities: the bridge status and the topic of the read the control depends on
//! (`danfoss/_system/online/<read>`, `modes`, `zone`, `alarms`, `settings`, `boost_end`); the
//! room's controls follow the room's own `available`.

use std::time::Duration;

use danfoss_link::control::Write;
use danfoss_link::model::{ModeKind, ModeState, RoomMode};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::bridge::Snapshot;
use super::controls::{self, ControlKey, PAUSE_HOURS, VACATION_DAYS_MAX, Wanted};
use super::house::{HouseView, SLOW_STALE_AFTER, utc_text};
use super::ids::{Naming, slug as slug_of, temperature_text};
use super::live_house::{Item, Look, PLAIN, Place, config, is_fresh, on_off};
use super::schedule_editor::{self, EditorTarget};
use super::schedule_entities::{self, OwnerKey, ScheduleTarget};

/// The lengths that a pause and a vacation get when the switch is turned on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlSettings {
    pub pause_hours: u32,
    pub vacation_days: u32,
}

impl Default for ControlSettings {
    fn default() -> Self {
        Self {
            pause_hours: 2,
            // 0 would be a vacation without an end.
            vacation_days: 7,
        }
    }
}

/// A control of the house (not of a room).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HouseControl {
    Boost,
    Pause,
    PauseLength,
    Vacation,
    VacationLength,
    HomeNow,
    VacationTemperature,
    MarkAlarmsRead,
}

impl HouseControl {
    /// The name in the topics and ids.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Boost => "ventilation_boost",
            Self::Pause => "pause_heating",
            Self::PauseLength => "pause_length",
            Self::Vacation => "vacation",
            Self::VacationLength => "vacation_length",
            Self::HomeNow => "home_now",
            Self::VacationTemperature => "vacation_temperature",
            Self::MarkAlarmsRead => "mark_alarms_read",
        }
    }

    const ALL: [Self; 8] = [
        Self::Boost,
        Self::Pause,
        Self::PauseLength,
        Self::Vacation,
        Self::VacationLength,
        Self::HomeNow,
        Self::VacationTemperature,
        Self::MarkAlarmsRead,
    ];
}

/// A control of one room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomControl {
    AtHome,
    Away,
    Mode,
}

impl RoomControl {
    /// The name in the topic: `danfoss/<room>/<this>`.
    #[must_use]
    pub fn topic_name(self) -> &'static str {
        match self {
            Self::AtHome => "at_home",
            Self::Away => "away",
            Self::Mode => "regulation_mode",
        }
    }

    /// The name in the object id: `danfoss_<room>_<this>`.
    #[must_use]
    pub fn object_name(self) -> &'static str {
        match self {
            Self::AtHome => "at_home_temperature",
            Self::Away => "away_temperature",
            Self::Mode => "regulation_mode",
        }
    }

    const ALL: [Self; 3] = [Self::AtHome, Self::Away, Self::Mode];
}

/// What a command topic names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    House(HouseControl),
    /// The mode of the zone with this slug (`living`).
    Zone(String),
    Room(String, RoomControl),
    /// A day, or the weekdays or the weekend, of a zone's or a room's weekly schedule
    /// ([`super::schedule_entities`]).
    Schedule(ScheduleTarget),
    /// The schedule editor's dropdowns and button ([`super::schedule_editor`]): handled by the
    /// MQTT side, which keeps the draft.
    Editor(EditorTarget),
}

/// The object id part of a zone's mode select: `living_zone_mode`.
#[must_use]
pub fn zone_mode_name(zone_slug: &str) -> String {
    format!("{zone_slug}_zone_mode")
}

/// `danfoss/_system/<name>/set` or `danfoss/<room>/<what>/set`.
#[must_use]
pub fn parse_topic(naming: &Naming, topic: &str) -> Option<Target> {
    let [first, second, "set"] = naming.parts(topic)?[..] else {
        return None;
    };
    if first == "_system" {
        return HouseControl::ALL
            .into_iter()
            .find(|c| c.name() == second)
            .map(Target::House)
            .or_else(|| {
                second
                    .strip_suffix("_zone_mode")
                    .filter(|zone| !zone.is_empty())
                    .map(|zone| Target::Zone(zone.to_owned()))
            })
            .or_else(|| schedule_entities::parse_topic(first, second).map(Target::Schedule))
            .or_else(|| schedule_editor::parse_topic(first, second).map(Target::Editor));
    }
    RoomControl::ALL
        .into_iter()
        .find(|c| c.topic_name() == second)
        .map(|c| Target::Room(first.to_owned(), c))
        .or_else(|| schedule_entities::parse_topic(first, second).map(Target::Schedule))
        .or_else(|| schedule_editor::parse_topic(first, second).map(Target::Editor))
}

/// What a command comes to.
#[allow(clippy::large_enum_variant)] // see `Wanted`
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Ask the bridge for this.
    Ask(Wanted),
    /// Change the length for the next pause (kept in the store).
    PauseHours(u32),
    /// Change the length for the next vacation (kept in the store).
    VacationDays(u32),
}

fn on_off_of(payload: &str) -> Result<bool, String> {
    match payload.trim() {
        "ON" => Ok(true),
        "OFF" => Ok(false),
        other => Err(format!("`{other}` is not ON or OFF")),
    }
}

fn number_of(payload: &str) -> Result<f64, String> {
    let text = payload.trim();
    match text.parse::<f64>() {
        Ok(value) if value.is_finite() => Ok(value),
        _ => Err(format!("`{text}` is not a number")),
    }
}

/// A whole number in `range`.
fn whole_of(payload: &str, low: u32, high: u32) -> Result<u32, String> {
    let value = number_of(payload)?;
    if value.fract() != 0.0 || value < f64::from(low) || value > f64::from(high) {
        return Err(format!(
            "{value} is not a whole number from {low} to {high}"
        ));
    }
    // Checked just above: a whole number in a small range.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(value as u32)
}

/// Judges a command's payload for `target`. The limits of a room's temperatures, the modes that
/// exclude each other and the like are the client's to judge when the request is made.
///
/// # Errors
///
/// A payload that is not what the control takes, a room that is not listed.
pub fn command(
    target: &Target,
    payload: &str,
    snapshot: &Snapshot,
    view: &HouseView,
    settings: &ControlSettings,
) -> Result<Action, String> {
    let write = |write| Ok(Action::Ask(Wanted::Write(write)));
    match target {
        Target::Editor(_) => Err("the schedule editor is handled by the MQTT side".to_owned()),
        Target::Zone(zone) => {
            writable_zone(zone, view)?;
            write(Write::ZoneMode {
                mode: controls::regulation_of(payload)
                    .ok_or_else(|| format!("`{}` is not Schedule or Manual", payload.trim()))?,
            })
        }
        Target::Schedule(ScheduleTarget { owner, group }) => {
            let room = match owner {
                OwnerKey::Zone(zone) => {
                    writable_zone(zone, view)?;
                    None
                }
                OwnerKey::Room(slug) => {
                    let room = snapshot
                        .rooms
                        .iter()
                        .find(|room| &slug_of(&room.name) == slug)
                        .ok_or_else(|| format!("`{slug}` is not a room of the controller"))?;
                    // A room in a zone follows the zone's schedule; the controller has no
                    // schedule of its own for it.
                    if let Some(zone) = view.zone_of(room) {
                        return Err(format!(
                            "{} follows the {} zone's schedule: change the zone's schedule \
                             instead.",
                            room.name,
                            zone.name.to_lowercase()
                        ));
                    }
                    Some((room.id, room.name.as_str()))
                }
            };
            schedule_entities::wanted(owner, room, *group, payload).map(Action::Ask)
        }
        Target::House(control) => match control {
            HouseControl::Boost => write(if on_off_of(payload)? {
                Write::BoostStart
            } else {
                Write::BoostStop
            }),
            HouseControl::Pause => {
                if on_off_of(payload)? {
                    Ok(Action::Ask(Wanted::PauseFor {
                        hours: settings.pause_hours,
                    }))
                } else {
                    write(Write::PauseResume)
                }
            }
            HouseControl::PauseLength => Ok(Action::PauseHours(whole_of(
                payload,
                *PAUSE_HOURS.start(),
                *PAUSE_HOURS.end(),
            )?)),
            HouseControl::Vacation => {
                if on_off_of(payload)? {
                    Ok(Action::Ask(Wanted::VacationFor {
                        days: settings.vacation_days,
                    }))
                } else {
                    write(Write::VacationCancel)
                }
            }
            HouseControl::VacationLength => Ok(Action::VacationDays(whole_of(
                payload,
                0,
                VACATION_DAYS_MAX,
            )?)),
            HouseControl::HomeNow => {
                if on_off_of(payload)? {
                    Ok(Action::Ask(Wanted::HomeNowZone))
                } else {
                    write(Write::HomeNowStop)
                }
            }
            HouseControl::VacationTemperature => write(Write::VacationTemperature {
                celsius: number_of(payload)?,
            }),
            HouseControl::MarkAlarmsRead => {
                if payload.trim() == "PRESS" {
                    Ok(Action::Ask(Wanted::MarkAlarmsRead))
                } else {
                    Err(format!("`{}` is not PRESS", payload.trim()))
                }
            }
        },
        Target::Room(slug, control) => {
            let room = snapshot
                .rooms
                .iter()
                .find(|room| &slug_of(&room.name) == slug)
                .ok_or_else(|| format!("`{slug}` is not a room of the controller"))?;
            match control {
                RoomControl::AtHome | RoomControl::Away => {
                    let celsius = Some(number_of(payload)?);
                    let (at_home, away) = if *control == RoomControl::AtHome {
                        (celsius, None)
                    } else {
                        (None, celsius)
                    };
                    write(Write::RoomTemperatures {
                        room: room.id,
                        at_home,
                        away,
                        manual: None,
                    })
                }
                RoomControl::Mode => write(Write::RoomMode {
                    room: room.id,
                    mode: controls::regulation_of(payload)
                        .ok_or_else(|| format!("`{}` is not Schedule or Manual", payload.trim()))?,
                }),
            }
        }
    }
}

/// The entities (object ids, `danfoss_` left off) whose state is published again after the
/// control with this key came to an end.
#[must_use]
pub fn object_ids(key: ControlKey, snapshot: &Snapshot) -> Vec<String> {
    let room_slug = |room: i64| {
        snapshot
            .rooms
            .iter()
            .find(|r| r.id == room)
            .map(|r| slug_of(&r.name))
    };
    let names: Vec<String> = match key {
        ControlKey::Boost => vec!["ventilation_boost".into(), "ventilation_boost_end".into()],
        ControlKey::Pause => vec!["pause_heating".into()],
        ControlKey::Vacation => vec!["vacation".into(), "vacation_status".into()],
        ControlKey::HomeNow => vec!["home_now".into()],
        ControlKey::VacationTemperature => vec!["vacation_temperature".into()],
        ControlKey::ZoneMode => vec![zone_mode_name(LIVING)],
        ControlKey::Alarms | ControlKey::Alarm(_) | ControlKey::Target(_) => Vec::new(),
        ControlKey::Plan {
            room,
            at_home,
            away,
            ..
        } => room_slug(room)
            .into_iter()
            .flat_map(|slug| {
                let mut names = Vec::new();
                if at_home {
                    names.push(format!("{slug}_at_home_temperature"));
                }
                if away {
                    names.push(format!("{slug}_away_temperature"));
                }
                names
            })
            .collect(),
        ControlKey::RoomMode(room) => room_slug(room)
            .map(|slug| vec![format!("{slug}_regulation_mode")])
            .unwrap_or_default(),
        // The schedule entities (the days that were asked for, the groups that hold them, the
        // sensor) have their object ids with `danfoss_` already.
        ControlKey::ZoneSchedule { days } => {
            return OwnerKey::Zone(LIVING.to_owned()).object_ids_for(&controls::mask_days(days));
        }
        ControlKey::RoomSchedule { room, days } => {
            return room_slug(room)
                .map(|slug| OwnerKey::Room(slug).object_ids_for(&controls::mask_days(days)))
                .unwrap_or_default();
        }
    };
    names.into_iter().map(|n| format!("danfoss_{n}")).collect()
}

/// The object id of the entity of a house control.
#[must_use]
pub fn setting_object_id(control: HouseControl) -> String {
    format!("danfoss_{}", control.name())
}

/// The slug of the living zone: the only zone the controller is known to take writes for.
pub const LIVING: &str = "living";

/// Whether the zone with this slug can be written: only the living zone can.
///
/// # Errors
///
/// Another zone, with a sentence for a person.
pub fn writable_zone(zone: &str, view: &HouseView) -> Result<(), String> {
    if zone == LIVING {
        return Ok(());
    }
    let name = view.zone(zone).map_or(zone, |z| z.name.as_str());
    Err(format!(
        "the controller takes changes for the living zone only, not for the zone {name}"
    ))
}

fn select_text(mode: &RoomMode) -> Option<&'static str> {
    match mode {
        RoomMode::Schedule => Some("Schedule"),
        RoomMode::Manual => Some("Manual"),
        _ => None,
    }
}

/// What the entities are made from.
pub struct Inputs<'a> {
    pub view: &'a HouseView,
    pub snapshot: &'a Snapshot,
    pub settings: &'a ControlSettings,
    pub naming: &'a Naming,
    pub now: Instant,
    /// How old a value read every poll may be.
    pub fast: Duration,
    /// How old the modes may be for the switches that show them (see [`control_stale_after`]).
    pub control_fast: Duration,
    /// The schedule editors' drafts.
    pub editors: &'a super::schedule_editor::Editors,
}

/// How long the switches of the modes keep showing what they last read when the controller
/// cannot be read: three polls, at least three minutes. Then they are unavailable (the other
/// entities of the house wait ten minutes, like the climate entities).
#[must_use]
pub fn control_stale_after(poll: Duration) -> Duration {
    (poll * 3).max(Duration::from_secs(180))
}

/// A control's configuration: the common part of the house's entities, a command topic, a
/// state topic unless it has none, and what is specific to its kind.
#[allow(clippy::too_many_arguments)]
pub(super) fn control_config(
    suffix: &str,
    name: &str,
    state_topic: Option<&str>,
    command_topic: &str,
    own_availability: &str,
    naming: &Naming,
    look: &Look,
    extra: &[(&str, Value)],
    config_category: bool,
) -> Value {
    let mut value = config(
        name,
        suffix,
        state_topic.unwrap_or(""),
        own_availability,
        naming,
        look,
        false,
    );
    let map = value.as_object_mut().expect("a config is an object");
    if state_topic.is_none() {
        map.remove("state_topic");
    }
    map.insert("command_topic".into(), json!(command_topic));
    if config_category {
        map.insert("entity_category".into(), json!("config"));
    }
    for (key, extra) in extra {
        map.insert((*key).to_owned(), extra.clone());
    }
    value
}

fn mode_of<'a>(view: &'a HouseView, kind: &ModeKind) -> Option<&'a super::house::ModeFacts> {
    view.modes.as_ref()?.value.iter().find(|m| &m.kind == kind)
}

/// The entities of the controls, added to `items`. `online` records the freshness topics that
/// they depend on and the house's other entities do not.
#[allow(clippy::too_many_lines)]
pub fn add(items: &mut Vec<Item>, i: &Inputs<'_>, online: &mut dyn FnMut(&str, bool)) {
    let Inputs {
        view,
        snapshot,
        settings,
        naming,
        now,
        fast,
        control_fast,
        ..
    } = i;
    let modes_fresh = is_fresh(view.modes.as_ref(), *now, *fast);
    let boost = mode_of(view, &ModeKind::Boost);
    let boost_end = boost.filter(|m| m.is_active()).and_then(|m| m.end);
    let vacation_setting = view.settings.as_ref().map(|s| &s.value);
    let vacation_now = vacation_setting.and_then(|s| s.vacation_temperature);
    online("boost_end", modes_fresh && boost_end.is_some());
    // A planned or running vacation: when it starts and when it ends (real time). A vacation
    // with no end (the controller's "no end") has no end here: that sensor is unavailable, as
    // the house mode's "ends" is.
    let vacation_mode =
        mode_of(view, &ModeKind::Vacation).filter(|m| m.is_active() || m.is_planned());
    let vacation_start = vacation_mode.and_then(|m| m.start);
    let vacation_end = vacation_mode.and_then(|m| m.end);
    online("vacation_start", modes_fresh && vacation_start.is_some());
    online("vacation_end", modes_fresh && vacation_end.is_some());
    online(
        "control_modes",
        is_fresh(view.modes.as_ref(), *now, *control_fast),
    );
    online(
        "settings",
        is_fresh(view.settings.as_ref(), *now, SLOW_STALE_AFTER) && vacation_now.is_some(),
    );

    let system = |name: &str| naming.system_topic(name);
    let command_of = |name: &str| format!("{}/set", naming.system_topic(name));
    let mut push = |place: Place,
                    component: &'static str,
                    suffix: &str,
                    config: Value,
                    states: Vec<(String, String)>| {
        items.push(Item {
            component,
            object_id: format!("danfoss_{suffix}"),
            place,
            config,
            states,
        });
    };

    // The boost.
    let topic = system("ventilation_boost");
    push(
        Place::House,
        "switch",
        "ventilation_boost",
        control_config(
            "ventilation_boost",
            "Ventilation boost",
            Some(&topic),
            &command_of("ventilation_boost"),
            &naming.online_topic("control_modes"),
            naming,
            &PLAIN,
            &[("icon", json!("mdi:fan"))],
            false,
        ),
        view.boost_on()
            .map(|on| (topic.clone(), on_off(on)))
            .into_iter()
            .collect(),
    );
    let topic = system("ventilation_boost_end");
    push(
        Place::House,
        "sensor",
        "ventilation_boost_end",
        config(
            "Ventilation boost ends",
            "ventilation_boost_end",
            &topic,
            &naming.online_topic("boost_end"),
            naming,
            &Look {
                class: Some("timestamp"),
                ..PLAIN
            },
            false,
        ),
        boost_end
            .map(|end| (topic.clone(), utc_text(end)))
            .into_iter()
            .collect(),
    );

    // The pause (its end is the house mode's end sensor).
    let topic = system("pause_heating");
    let pause = mode_of(view, &ModeKind::Pause).map(|m| m.is_active());
    push(
        Place::House,
        "switch",
        "pause_heating",
        control_config(
            "pause_heating",
            "Pause heating",
            Some(&topic),
            &command_of("pause_heating"),
            &naming.online_topic("control_modes"),
            naming,
            &PLAIN,
            &[("icon", json!("mdi:pause-circle-outline"))],
            false,
        ),
        pause
            .map(|on| (topic.clone(), on_off(on)))
            .into_iter()
            .collect(),
    );
    let topic = system("pause_length");
    push(
        Place::House,
        "number",
        "pause_length",
        control_config(
            "pause_length",
            "Pause length",
            Some(&topic),
            &command_of("pause_length"),
            &naming.online_topic("modes"),
            naming,
            &PLAIN,
            &[
                ("min", json!(PAUSE_HOURS.start())),
                ("max", json!(PAUSE_HOURS.end())),
                ("step", json!(1)),
                ("unit_of_measurement", json!("h")),
                ("device_class", json!("duration")),
                ("mode", json!("box")),
                ("icon", json!("mdi:timer-outline")),
            ],
            true,
        ),
        vec![(topic, settings.pause_hours.to_string())],
    );

    // The vacation.
    let vacation = mode_of(view, &ModeKind::Vacation).map(|m| match m.state {
        Some(ModeState::Active) => "active",
        Some(ModeState::Planned) => "planned",
        _ => "off",
    });
    let topic = system("vacation");
    push(
        Place::House,
        "switch",
        "vacation",
        control_config(
            "vacation",
            "Vacation",
            Some(&topic),
            &command_of("vacation"),
            &naming.online_topic("control_modes"),
            naming,
            &PLAIN,
            &[("icon", json!("mdi:beach"))],
            false,
        ),
        vacation
            .map(|v| (topic.clone(), on_off(v != "off")))
            .into_iter()
            .collect(),
    );
    let topic = system("vacation_length");
    push(
        Place::House,
        "number",
        "vacation_length",
        control_config(
            "vacation_length",
            "Vacation length",
            Some(&topic),
            &command_of("vacation_length"),
            &naming.online_topic("modes"),
            naming,
            &PLAIN,
            &[
                ("min", json!(0)),
                ("max", json!(VACATION_DAYS_MAX)),
                ("step", json!(1)),
                ("unit_of_measurement", json!("d")),
                ("device_class", json!("duration")),
                ("mode", json!("box")),
                ("icon", json!("mdi:calendar-range")),
            ],
            true,
        ),
        vec![(topic, settings.vacation_days.to_string())],
    );
    let topic = system("vacation_status");
    push(
        Place::House,
        "sensor",
        "vacation_status",
        config(
            "Vacation status",
            "vacation_status",
            &topic,
            &naming.online_topic("modes"),
            naming,
            &Look {
                class: Some("enum"),
                ..PLAIN
            },
            false,
        )
        .as_object()
        .map(|map| {
            let mut map = map.clone();
            map.insert("options".into(), json!(["off", "planned", "active"]));
            Value::Object(map)
        })
        .expect("a config is an object"),
        vacation
            .map(|v| (topic.clone(), v.to_owned()))
            .into_iter()
            .collect(),
    );

    for (suffix, name, read, at) in [
        (
            "vacation_starts",
            "Vacation starts",
            "vacation_start",
            vacation_start,
        ),
        (
            "vacation_ends",
            "Vacation ends",
            "vacation_end",
            vacation_end,
        ),
    ] {
        let topic = system(suffix);
        push(
            Place::House,
            "sensor",
            suffix,
            config(
                name,
                suffix,
                &topic,
                &naming.online_topic(read),
                naming,
                &Look {
                    class: Some("timestamp"),
                    ..PLAIN
                },
                false,
            ),
            at.map(|at| (topic.clone(), utc_text(at)))
                .into_iter()
                .collect(),
        );
    }

    // Home now.
    let topic = system("home_now");
    push(
        Place::House,
        "switch",
        "home_now",
        control_config(
            "home_now",
            "Home now",
            Some(&topic),
            &command_of("home_now"),
            &naming.online_topic("control_modes"),
            naming,
            &PLAIN,
            &[("icon", json!("mdi:home-thermometer"))],
            false,
        ),
        mode_of(view, &ModeKind::AtHome)
            .map(|m| (topic.clone(), on_off(m.is_active())))
            .into_iter()
            .collect(),
    );

    // The vacation temperature, with the controller's own limits.
    let topic = system("vacation_temperature");
    let (low, high) = vacation_setting
        .and_then(|s| s.vacation_limits)
        .unwrap_or((5.0, 35.0));
    push(
        Place::House,
        "number",
        "vacation_temperature",
        control_config(
            "vacation_temperature",
            "Vacation temperature",
            Some(&topic),
            &command_of("vacation_temperature"),
            &naming.online_topic("settings"),
            naming,
            &PLAIN,
            &[
                ("min", json!(low)),
                ("max", json!(high)),
                ("step", json!(0.5)),
                ("unit_of_measurement", json!("°C")),
                ("device_class", json!("temperature")),
                ("mode", json!("box")),
                ("icon", json!("mdi:thermometer-low")),
            ],
            true,
        ),
        vacation_now
            .map(|t| (topic.clone(), temperature_text(t)))
            .into_iter()
            .collect(),
    );

    // The alarms.
    push(
        Place::House,
        "button",
        "mark_alarms_read",
        control_config(
            "mark_alarms_read",
            "Mark alarms read",
            None,
            &command_of("mark_alarms_read"),
            &naming.online_topic("alarms"),
            naming,
            &PLAIN,
            &[("icon", json!("mdi:bell-check-outline"))],
            false,
        ),
        Vec::new(),
    );

    // The zones' modes.
    for zone in view.zone_list() {
        let name = zone_mode_name(&slug_of(&zone.name));
        let topic = system(&name);
        push(
            Place::House,
            "select",
            &name,
            control_config(
                &name,
                &format!("{} zone mode", zone.name),
                Some(&topic),
                &command_of(&name),
                &naming.online_topic("zone"),
                naming,
                &PLAIN,
                &[
                    ("options", json!(["Schedule", "Manual"])),
                    ("icon", json!("mdi:calendar-clock")),
                ],
                true,
            ),
            zone.mode
                .as_ref()
                .and_then(select_text)
                .map(|text| (topic.clone(), text.to_owned()))
                .into_iter()
                .collect(),
        );
    }

    // The rooms.
    for room in &snapshot.rooms {
        let ids = naming.room(&room.name);
        let slug = &ids.slug;
        let available = ids.available_topic();
        let min = room
            .min_setpoint
            .unwrap_or(danfoss_link::client::DEFAULT_MIN_SETPOINT);
        let max = room
            .max_setpoint
            .unwrap_or(danfoss_link::client::DEFAULT_MAX_SETPOINT);
        let regulation = room.regulation.as_ref();
        for (control, label, value) in [
            (
                RoomControl::AtHome,
                "at-home temperature",
                regulation.and_then(|r| r.at_home_setpoint),
            ),
            (
                RoomControl::Away,
                "away temperature",
                regulation.and_then(|r| r.away_setpoint),
            ),
        ] {
            let topic = naming.room_topic(slug, control.topic_name());
            let suffix = format!("{slug}_{}", control.object_name());
            let config = control_config(
                &suffix,
                label,
                Some(&topic),
                &format!("{topic}/set"),
                &available,
                naming,
                &PLAIN,
                &[
                    ("min", json!(min)),
                    ("max", json!(max)),
                    ("step", json!(0.5)),
                    ("unit_of_measurement", json!("°C")),
                    ("device_class", json!("temperature")),
                    ("mode", json!("box")),
                ],
                true,
            );
            push(
                Place::Room(ids.clone()),
                "number",
                &suffix,
                config,
                value
                    .map(|t| (topic.clone(), temperature_text(t)))
                    .into_iter()
                    .collect(),
            );
        }
        // A room outside the living zone has a mode of its own. (For a room in Manual the
        // climate entity's target is its manual temperature: no number for it.)
        if view.zone_of(room).is_none() {
            let control = RoomControl::Mode;
            let topic = naming.room_topic(slug, control.topic_name());
            let suffix = format!("{slug}_{}", control.object_name());
            let state = regulation
                .and_then(|r| r.kind.as_deref())
                .and_then(controls::regulation_of)
                .map(|mode| mode.as_str().to_owned());
            push(
                Place::Room(ids.clone()),
                "select",
                &suffix,
                control_config(
                    &suffix,
                    "mode",
                    Some(&topic),
                    &format!("{topic}/set"),
                    &available,
                    naming,
                    &PLAIN,
                    &[
                        ("options", json!(["Schedule", "Manual"])),
                        ("icon", json!("mdi:calendar-clock")),
                    ],
                    true,
                ),
                state.map(|s| (topic.clone(), s)).into_iter().collect(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_topics_are_told_apart_from_the_climate_commands_and_from_state() {
        assert_eq!(
            parse_topic(&Naming::default(), "danfoss/_system/pause_heating/set"),
            Some(Target::House(HouseControl::Pause))
        );
        assert_eq!(
            parse_topic(&Naming::default(), "danfoss/living_room/at_home/set"),
            Some(Target::Room("living_room".into(), RoomControl::AtHome))
        );
        assert_eq!(
            parse_topic(&Naming::default(), "danfoss/bathroom_1/regulation_mode/set"),
            Some(Target::Room("bathroom_1".into(), RoomControl::Mode))
        );
        // The climate command has three parts and is not a control; state topics are not commands.
        assert_eq!(
            parse_topic(&Naming::default(), "danfoss/living_room/set"),
            None
        );
        assert_eq!(
            parse_topic(&Naming::default(), "danfoss/_system/pause_heating"),
            None
        );
        assert_eq!(
            parse_topic(&Naming::default(), "danfoss/_system/nothing/set"),
            None
        );
        assert_eq!(
            parse_topic(&Naming::default(), "danfoss/living_room/at_home"),
            None
        );
        assert_eq!(
            parse_topic(&Naming::default(), "danfoss/living_room/at_home/set/more"),
            None
        );
    }

    #[test]
    fn payloads_are_judged_before_anything_is_asked() {
        let snapshot = Snapshot::default();
        let view = HouseView::default();
        let settings = ControlSettings {
            pause_hours: 4,
            vacation_days: 7,
        };
        let ask = |control, payload: &str| {
            command(
                &Target::House(control),
                payload,
                &snapshot,
                &view,
                &settings,
            )
        };
        assert_eq!(
            ask(HouseControl::Pause, "ON"),
            Ok(Action::Ask(Wanted::PauseFor { hours: 4 }))
        );
        assert_eq!(
            ask(HouseControl::Vacation, "ON"),
            Ok(Action::Ask(Wanted::VacationFor { days: 7 }))
        );
        assert_eq!(
            ask(HouseControl::Boost, "OFF"),
            Ok(Action::Ask(Wanted::Write(Write::BoostStop)))
        );
        assert!(ask(HouseControl::Boost, "toggle").is_err());
        assert_eq!(
            ask(HouseControl::PauseLength, "72"),
            Ok(Action::PauseHours(72))
        );
        for bad in ["0", "73", "1.5", "-1", "x", "inf", ""] {
            assert!(ask(HouseControl::PauseLength, bad).is_err(), "{bad}");
        }
        assert_eq!(
            ask(HouseControl::VacationLength, "0"),
            Ok(Action::VacationDays(0))
        );
        assert_eq!(
            ask(HouseControl::VacationLength, "60"),
            Ok(Action::VacationDays(60))
        );
        assert!(ask(HouseControl::VacationLength, "61").is_err());
        assert!(ask(HouseControl::VacationTemperature, "NaN").is_err());
        assert!(
            command(
                &Target::Zone(LIVING.into()),
                "Pause",
                &snapshot,
                &view,
                &settings
            )
            .is_err()
        );
        assert!(ask(HouseControl::MarkAlarmsRead, "ON").is_err());
        assert!(
            command(
                &Target::Room("nowhere".into(), RoomControl::Away),
                "17",
                &snapshot,
                &view,
                &settings
            )
            .is_err()
        );
    }

    #[test]
    fn a_room_that_follows_the_zone_by_the_zones_list_has_no_schedule_to_set() {
        use super::super::house::{Stamped, ZoneFacts};
        let room = |id: i64, name: &str, zone: Option<&str>| danfoss_link::Room {
            id,
            name: name.to_owned(),
            ambient_temperature: None,
            setpoint: None,
            min_setpoint: None,
            max_setpoint: None,
            regulation: None,
            regulation_state: None,
            state: None,
            zone: zone.map(str::to_owned),
            raw: Value::Null,
        };
        let snapshot = Snapshot {
            rooms: vec![
                // No `zone` of its own, but in the zone's list.
                room(1, "Living room", None),
                room(2, "Bathroom 1", None),
                room(3, "Study", Some("Living")),
            ],
            ..Snapshot::default()
        };
        let view = HouseView {
            zones: Some(Stamped {
                value: vec![ZoneFacts {
                    name: "Living".to_owned(),
                    mode: None,
                    rooms: vec![1, 3],
                    schedule: None,
                }],
                read_at: Instant::now(),
            }),
            ..HouseView::default()
        };
        let settings = ControlSettings::default();
        let ask = |slug: &str| {
            let target = parse_topic(
                &Naming::default(),
                &format!("danfoss/{slug}/schedule_monday/set"),
            )
            .unwrap();
            command(&target, "5-8", &snapshot, &view, &settings)
        };
        for slug in ["living_room", "study"] {
            let why = ask(slug).unwrap_err();
            assert!(why.contains("follows the living zone"), "{why}");
        }
        assert!(matches!(ask("bathroom_1"), Ok(Action::Ask(_))));
        assert!(ask("nowhere").is_err());
    }
}
