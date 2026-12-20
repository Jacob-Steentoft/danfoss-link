//! What the bridge knows about the house besides the rooms: the picture a program can read
//! ([`HouseView`]), without touching the client of the controller.
//!
//! The bridge's task fills it ([`super::extras`]) and publishes it on a `watch` channel
//! ([`super::Bridge::house`], [`super::Bridge::watch_house`]). Nothing in it is a promise that
//! the controller is reachable now: every part says **when it was read** ([`Stamped`]) and a
//! part that has not been read (yet, or because the read failed) is `None`: unknown. A value
//! inside a part that the controller did not send is `None` too. Texts the client has no name
//! for are kept as they came (`Other(..)`).
//!
//! Three questions are answered here for other programs: [`HouseView::on_vacation`],
//! [`HouseView::outdoor_temperature`] and [`HouseView::low_battery_rooms`].

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use danfoss_link::Room;
use danfoss_link::model::{
    Alarm, AlarmLevel, AlarmRoom, ClockOffset, HouseMode, HouseState, ModeKind, ModeState,
    RoomDetail, RoomMode, SystemInfo, SystemStatus, TemperatureSettings, Timestamp, WeekSchedule,
    Zone, ZoneName,
};
use tokio::time::Instant;

/// How long a value read every poll may be old before it is shown as unavailable: the rule of
/// the climate entities (the longer of 10 minutes and three polls).
#[must_use]
pub fn fast_stale_after(poll: Duration) -> Duration {
    (poll * 3).max(Duration::from_secs(600))
}

/// The same for what is read about once an hour (the zones, the settings, the room schedules).
pub const SLOW_STALE_AFTER: Duration = Duration::from_secs(3 * 60 * 60);

/// A value and when it was read.
#[derive(Debug, Clone, PartialEq)]
pub struct Stamped<T> {
    pub value: T,
    pub read_at: Instant,
}

impl<T> Stamped<T> {
    #[must_use]
    pub fn age(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.read_at)
    }

    /// Older than `limit`?
    #[must_use]
    pub fn is_stale(&self, now: Instant, limit: Duration) -> bool {
        self.age(now) > limit
    }
}

/// `GET /api/system/info`, the parts that matter.
#[derive(Debug, Clone, PartialEq)]
pub struct SystemFacts {
    pub firmware: Option<String>,
    /// The controller's clock as it wrote it.
    pub controller_time: Option<String>,
    /// How far the controller's clock is from the real time (positive: fast), measured when
    /// the answer arrived.
    pub clock_offset: Option<ClockOffset>,
}

/// `GET /api/system/status`.
#[derive(Debug, Clone, PartialEq)]
pub struct StatusFacts {
    /// At home, away, asleep, ... (`Other` for any other text).
    pub house_state: Option<HouseState>,
    pub outdoor_temperature: Option<f64>,
}

/// One house mode. `start` and `end` are real time (seconds since 1970), already corrected for
/// the controller's clock, and `None` when the controller gave none or says "no end".
#[derive(Debug, Clone, PartialEq)]
pub struct ModeFacts {
    pub kind: ModeKind,
    pub state: Option<ModeState>,
    pub start: Option<i64>,
    pub end: Option<i64>,
}

impl ModeFacts {
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.state == Some(ModeState::Active)
    }

    #[must_use]
    pub fn is_planned(&self) -> bool {
        self.state == Some(ModeState::Planned)
    }
}

/// One alarm, with its text made readable and its room found.
#[derive(Debug, Clone, PartialEq)]
pub struct AlarmFacts {
    pub id: i64,
    pub level: Option<AlarmLevel>,
    /// The title in English (the id of the text if it is not in the table).
    pub text: String,
    /// The room it names, if it is one of the rooms the controller lists.
    pub room_id: Option<i64>,
    /// The room as the alarm names it (a name, or the id as text).
    pub room_name: Option<String>,
    /// When it was raised, as the controller wrote it (its local time).
    pub created: Option<String>,
    pub read: bool,
    pub battery: bool,
    pub ventilation: bool,
}

impl AlarmFacts {
    /// Warning or worse; an alarm with no level, or a level without a name, counts too.
    #[must_use]
    pub fn is_problem(&self) -> bool {
        !matches!(self.level, Some(AlarmLevel::Notice | AlarmLevel::Debug))
    }

    /// The level as text.
    #[must_use]
    pub fn level_text(&self) -> String {
        self.level
            .as_ref()
            .map_or_else(|| "no level".to_owned(), ToString::to_string)
    }
}

/// One zone (an entry of `GET /api/zones`).
#[derive(Debug, Clone, PartialEq)]
pub struct ZoneFacts {
    pub name: String,
    pub mode: Option<RoomMode>,
    pub rooms: Vec<i64>,
    pub schedule: Option<WeekSchedule>,
}

impl ZoneFacts {
    /// The zone called `Living`: the only one the controller is known to take writes for.
    #[must_use]
    pub fn is_living(&self) -> bool {
        is_living(&self.name)
    }
}

/// Is this the name of the living zone (`Living`, in any case)?
#[must_use]
pub fn is_living(name: &str) -> bool {
    name.eq_ignore_ascii_case("living")
}

/// The zone a room is in (see [`HouseView::zone_of`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ZoneOf<'a> {
    /// The zone's name.
    pub name: &'a str,
    /// What was read of it, when it is in the list of zones.
    pub facts: Option<&'a ZoneFacts>,
}

/// `GET /api/settings/temperature`.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsFacts {
    pub pause_temperature: Option<f64>,
    pub vacation_temperature: Option<f64>,
    /// The lowest and the highest vacation temperature the controller allows.
    pub vacation_limits: Option<(f64, f64)>,
}

/// One room with its weekly schedule (`GET /api/rooms/{id}`).
#[derive(Debug, Clone, PartialEq)]
pub struct RoomFacts {
    pub id: i64,
    pub name: Option<String>,
    pub mode: Option<RoomMode>,
    pub zone: Option<ZoneName>,
    pub at_home: Option<f64>,
    pub away: Option<f64>,
    pub manual: Option<f64>,
    pub schedule: Option<WeekSchedule>,
}

/// A room that has a low battery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LowBattery {
    pub room_id: Option<i64>,
    pub room_name: Option<String>,
}

/// The latest picture of the house. Every part is `None` until it has been read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HouseView {
    /// Counts up with every change.
    pub rev: u64,
    /// Every read of the first round (the quick ones and the slow ones) has been tried once;
    /// one that failed is still unknown.
    pub complete: bool,
    pub system: Option<Stamped<SystemFacts>>,
    pub status: Option<Stamped<StatusFacts>>,
    pub modes: Option<Stamped<Vec<ModeFacts>>>,
    pub alarms: Option<Stamped<Vec<AlarmFacts>>>,
    /// Every zone of `GET /api/zones` (a controller seen so far has one, `Living`).
    pub zones: Option<Stamped<Vec<ZoneFacts>>>,
    pub settings: Option<Stamped<SettingsFacts>>,
    /// Per room id, from the hourly read of each room.
    pub rooms: BTreeMap<i64, Stamped<RoomFacts>>,
}

impl HouseView {
    /// Nothing has been read.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.system.is_none()
            && self.status.is_none()
            && self.modes.is_none()
            && self.alarms.is_none()
            && self.zones.is_none()
            && self.settings.is_none()
            && self.rooms.is_empty()
    }

    /// Is the house on vacation? `Some(true)` when a vacation mode is active or the controller
    /// says the house state is vacation; `None` when neither the modes nor the state have been
    /// read. (A vacation that is only planned is not "on vacation".)
    #[must_use]
    pub fn on_vacation(&self) -> Option<bool> {
        let by_state = self
            .status
            .as_ref()
            .and_then(|s| s.value.house_state.as_ref())
            .map(|s| *s == HouseState::Vacation);
        let by_mode = self.modes.as_ref().map(|m| {
            m.value
                .iter()
                .any(|mode| mode.kind == ModeKind::Vacation && mode.is_active())
        });
        match (by_state, by_mode) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(false) || b.unwrap_or(false)),
        }
    }

    /// The outdoor temperature in degrees, if the controller has told it.
    #[must_use]
    pub fn outdoor_temperature(&self) -> Option<f64> {
        self.status.as_ref()?.value.outdoor_temperature
    }

    /// Is the ventilation unit's boost on (the mode `Boost` is active)? `None` when the modes are
    /// not known. (It runs two hours and changes no room's heating.)
    #[must_use]
    pub fn boost_on(&self) -> Option<bool> {
        self.modes.as_ref().map(|m| {
            m.value
                .iter()
                .any(|mode| mode.kind == ModeKind::Boost && mode.is_active())
        })
    }

    /// The rooms that have a low (or critical) battery in their thermostat, by the alarms.
    /// `None` when the alarms have not been read. An empty list: read, and none.
    #[must_use]
    pub fn low_battery_rooms(&self) -> Option<Vec<LowBattery>> {
        let alarms = self.alarms.as_ref()?;
        Some(
            alarms
                .value
                .iter()
                .filter(|a| a.battery)
                .map(|a| LowBattery {
                    room_id: a.room_id,
                    room_name: a.room_name.clone(),
                })
                .collect(),
        )
    }

    /// The house modes that are on, with the planned ones, as one text: `none`, `vacation`,
    /// `pause, vacation planned`. `None` when the modes are not known.
    #[must_use]
    pub fn mode_text(&self) -> Option<String> {
        let modes = &self.modes.as_ref()?.value;
        let mut parts: Vec<String> = Vec::new();
        for want in [ModeState::Active, ModeState::Planned] {
            for mode in modes.iter().filter(|m| m.state.as_ref() == Some(&want)) {
                let name = mode_kind_text(&mode.kind);
                parts.push(if want == ModeState::Planned {
                    format!("{name} planned")
                } else {
                    name
                });
            }
        }
        // A state without a name of its own is shown too.
        for mode in modes.iter().filter(|m| {
            m.state.as_ref().is_some_and(|s| {
                !matches!(
                    s,
                    ModeState::Active | ModeState::Planned | ModeState::Inactive
                )
            })
        }) {
            parts.push(format!(
                "{} {}",
                mode_kind_text(&mode.kind),
                mode.state
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default()
            ));
        }
        Some(if parts.is_empty() {
            "none".to_owned()
        } else {
            parts.join(", ")
        })
    }

    /// When the active mode ends (real time, seconds since 1970): the earliest end of the
    /// active modes that have one.
    #[must_use]
    pub fn active_mode_end(&self) -> Option<i64> {
        self.modes
            .as_ref()?
            .value
            .iter()
            .filter(|m| m.is_active())
            .filter_map(|m| m.end)
            .min()
    }

    /// The zones as last read; empty when they have not been read.
    #[must_use]
    pub fn zone_list(&self) -> &[ZoneFacts] {
        self.zones
            .as_ref()
            .map_or(&[], |zones| zones.value.as_slice())
    }

    /// The zone whose slug is `slug`.
    #[must_use]
    pub fn zone(&self, slug: &str) -> Option<&ZoneFacts> {
        self.zone_list()
            .iter()
            .find(|zone| crate::ids::slug(&zone.name) == slug)
    }

    /// The zone the room is in: the zone that lists it, or the zone the room names as its own
    /// (`None` and no name are no zone). A room in a zone follows the zone's mode and schedule.
    #[must_use]
    pub fn zone_of<'a>(&'a self, room: &'a Room) -> Option<ZoneOf<'a>> {
        if let Some(zone) = self.zone_list().iter().find(|z| z.rooms.contains(&room.id)) {
            return Some(ZoneOf {
                name: &zone.name,
                facts: Some(zone),
            });
        }
        let own = room
            .zone
            .as_deref()
            .filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case("none"))?;
        Some(ZoneOf {
            name: own,
            facts: self
                .zone_list()
                .iter()
                .find(|z| z.name.eq_ignore_ascii_case(own)),
        })
    }

    /// The room's detail (with its weekly schedule) by name.
    #[must_use]
    pub fn room_named(&self, name: &str) -> Option<&Stamped<RoomFacts>> {
        self.rooms
            .values()
            .find(|r| r.value.name.as_deref() == Some(name))
    }
}

// ---- Words ----

/// "at home", "away", "asleep", "vacation", "pause", "boost", "manual"; anything else as sent.
#[must_use]
pub fn house_state_text(state: &HouseState) -> String {
    match state {
        HouseState::AtHome => "at home".to_owned(),
        HouseState::Away => "away".to_owned(),
        HouseState::Asleep => "asleep".to_owned(),
        HouseState::Vacation => "vacation".to_owned(),
        HouseState::Pause => "pause".to_owned(),
        HouseState::Boost => "boost".to_owned(),
        HouseState::Manual => "manual".to_owned(),
        HouseState::Other(text) => text.clone(),
    }
}

/// "home now", "vacation", "pause", "boost"; anything else as sent.
#[must_use]
pub fn mode_kind_text(kind: &ModeKind) -> String {
    match kind {
        ModeKind::AtHome => "home now".to_owned(),
        ModeKind::Vacation => "vacation".to_owned(),
        ModeKind::Pause => "pause".to_owned(),
        ModeKind::Boost => "boost".to_owned(),
        ModeKind::Other(text) => text.clone(),
    }
}

/// "inactive", "active", "planned"; anything else as sent.
#[must_use]
pub fn mode_state_text(state: Option<&ModeState>) -> String {
    match state {
        Some(ModeState::Inactive) => "inactive".to_owned(),
        Some(ModeState::Active) => "active".to_owned(),
        Some(ModeState::Planned) => "planned".to_owned(),
        Some(ModeState::Other(text)) => text.clone(),
        None => "unknown".to_owned(),
    }
}

/// "schedule", "manual", "pause"; anything else as sent; `unknown` for none.
#[must_use]
pub fn room_mode_text(mode: Option<&RoomMode>) -> String {
    match mode {
        Some(RoomMode::Schedule) => "schedule".to_owned(),
        Some(RoomMode::Manual) => "manual".to_owned(),
        Some(RoomMode::AtHome) => "home now".to_owned(),
        Some(RoomMode::Pause) => "pause".to_owned(),
        Some(RoomMode::Vacation) => "vacation".to_owned(),
        Some(RoomMode::Other(text)) => text.clone(),
        None => "unknown".to_owned(),
    }
}

/// A moment in real time as `2030-01-02T17:00:00Z`.
#[must_use]
pub fn utc_text(unix: i64) -> String {
    Timestamp::from_unix_seconds(unix, 0).text
}

/// `7 min 30 s fast`.
#[must_use]
pub fn offset_text(offset: ClockOffset) -> String {
    offset.to_string()
}

// ---- From the client's types ----

#[must_use]
pub fn system_facts(info: &SystemInfo, wall_clock: SystemTime) -> SystemFacts {
    SystemFacts {
        firmware: info.version.clone(),
        controller_time: info.system_time.as_ref().map(|t| t.text.clone()),
        clock_offset: info.clock_offset(wall_clock),
    }
}

#[must_use]
pub fn status_facts(status: &SystemStatus) -> StatusFacts {
    StatusFacts {
        // The base state: `"AtHome, Boost"` is at home (boost is the ventilation unit's, and is
        // told by the modes, see `HouseView::boost_on`).
        house_state: status
            .base_state()
            .cloned()
            .or_else(|| status.current_state.clone()),
        outdoor_temperature: status.outdoor_temperature,
    }
}

/// `controller_time`: the controller's clock when it was read, for a mode time that has no zone;
/// `offset`: how far that clock is from the real one.
#[must_use]
pub fn mode_facts(
    mode: &HouseMode,
    controller_time: Option<&Timestamp>,
    offset: Option<ClockOffset>,
) -> ModeFacts {
    let real = |at: Option<Timestamp>| {
        let unix = at?.unix_seconds();
        Some(offset.map_or(unix, |o| o.to_real_unix(unix)))
    };
    ModeFacts {
        kind: mode.kind.clone(),
        state: mode.state.clone(),
        start: controller_time.and_then(|t| real(mode.start(t))),
        end: controller_time.and_then(|t| real(mode.end(t))),
    }
}

#[must_use]
pub fn alarm_facts(alarm: &Alarm, rooms: &[Room]) -> AlarmFacts {
    let (room_id, room_name) = match &alarm.room {
        Some(AlarmRoom::Id(id)) => (
            Some(*id),
            Some(
                rooms
                    .iter()
                    .find(|r| r.id == *id)
                    .map_or_else(|| id.to_string(), |r| r.name.clone()),
            ),
        ),
        Some(AlarmRoom::Name(name)) => (
            rooms.iter().find(|r| &r.name == name).map(|r| r.id),
            Some(name.clone()),
        ),
        None => (None, None),
    };
    AlarmFacts {
        id: alarm.id,
        level: alarm.level.clone(),
        text: alarm.title().or_else(|| alarm.description()).map_or_else(
            || "an alarm without a text".to_owned(),
            |text| text.trim().trim_end_matches('.').to_owned(),
        ),
        room_id,
        room_name,
        created: alarm.created.as_ref().map(|t| t.text.clone()),
        read: !alarm.is_unread(),
        battery: alarm.is_battery(),
        ventilation: alarm.is_ventilation(),
    }
}

#[must_use]
pub fn zone_facts(zone: &Zone) -> ZoneFacts {
    ZoneFacts {
        name: zone.name.clone(),
        mode: zone.regulation_type.clone(),
        rooms: zone.rooms.clone(),
        schedule: zone.schedule.clone(),
    }
}

#[must_use]
pub fn settings_facts(settings: &TemperatureSettings) -> SettingsFacts {
    SettingsFacts {
        pause_temperature: settings.pause_temperature.as_ref().and_then(|r| r.setpoint),
        vacation_temperature: settings
            .vacation_temperature
            .as_ref()
            .and_then(|r| r.setpoint),
        vacation_limits: settings
            .vacation_temperature
            .as_ref()
            .and_then(|r| Some((r.min_setpoint?, r.max_setpoint?))),
    }
}

#[must_use]
pub fn room_facts(room: &RoomDetail) -> RoomFacts {
    let regulation = room.regulation.as_ref();
    RoomFacts {
        id: room.id,
        name: room.name.clone(),
        mode: room.mode.clone(),
        zone: room.zone.clone(),
        at_home: regulation.and_then(|r| r.at_home_setpoint),
        away: regulation.and_then(|r| r.away_setpoint),
        manual: regulation.and_then(|r| r.manual_setpoint),
        schedule: room.schedule.clone(),
    }
}

/// Which days of two weeks ask for something different.
#[must_use]
pub fn days_differing(a: &WeekSchedule, b: &WeekSchedule) -> Vec<danfoss_link::model::Weekday> {
    danfoss_link::model::Weekday::ALL
        .into_iter()
        .filter(|day| !a.same_on(b, &[*day]))
        .collect()
}

/// `monday, tuesday`.
#[must_use]
pub fn days_text(days: &[danfoss_link::model::Weekday]) -> String {
    days.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamped<T>(value: T) -> Stamped<T> {
        Stamped {
            value,
            read_at: Instant::now(),
        }
    }

    fn alarm(
        id: i64,
        level: Option<AlarmLevel>,
        battery: bool,
        room: Option<(i64, &str)>,
    ) -> AlarmFacts {
        AlarmFacts {
            id,
            level,
            text: "x".into(),
            room_id: room.map(|r| r.0),
            room_name: room.map(|r| r.1.to_owned()),
            created: None,
            read: false,
            battery,
            ventilation: false,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_three_questions_say_unknown_before_anything_is_read() {
        let view = HouseView::default();
        assert!(view.is_empty());
        assert_eq!(view.on_vacation(), None);
        assert_eq!(view.outdoor_temperature(), None);
        assert_eq!(view.low_battery_rooms(), None);
        assert_eq!(view.mode_text(), None);
        assert_eq!(view.active_mode_end(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn vacation_comes_from_the_mode_or_the_state_and_a_planned_one_is_not_on() {
        let mode = |state| ModeFacts {
            kind: ModeKind::Vacation,
            state: Some(state),
            start: None,
            end: Some(2_000),
        };
        let mut view = HouseView {
            modes: Some(stamped(vec![mode(ModeState::Planned)])),
            ..HouseView::default()
        };
        assert_eq!(view.on_vacation(), Some(false));
        assert_eq!(view.mode_text().as_deref(), Some("vacation planned"));
        view.modes = Some(stamped(vec![mode(ModeState::Active)]));
        assert_eq!(view.on_vacation(), Some(true));
        assert_eq!(view.active_mode_end(), Some(2_000));
        view.modes = None;
        view.status = Some(stamped(StatusFacts {
            house_state: Some(HouseState::Vacation),
            outdoor_temperature: Some(-3.5),
        }));
        assert_eq!(view.on_vacation(), Some(true));
        assert_eq!(view.outdoor_temperature(), Some(-3.5));
    }

    #[tokio::test(start_paused = true)]
    async fn low_battery_rooms_and_problem_levels() {
        let view = HouseView {
            alarms: Some(stamped(vec![
                alarm(1, Some(AlarmLevel::Notice), true, Some((8, "Bathroom"))),
                alarm(2, Some(AlarmLevel::Warning), false, None),
            ])),
            ..HouseView::default()
        };
        assert_eq!(
            view.low_battery_rooms(),
            Some(vec![LowBattery {
                room_id: Some(8),
                room_name: Some("Bathroom".into())
            }])
        );
        let a = &view.alarms.as_ref().unwrap().value;
        assert!(!a[0].is_problem(), "a notice is not a problem");
        assert!(a[1].is_problem());
        assert!(alarm(3, None, false, None).is_problem());
        assert!(alarm(4, Some(AlarmLevel::Other("Fatal".into())), false, None).is_problem());
        let empty = HouseView {
            alarms: Some(stamped(Vec::new())),
            ..HouseView::default()
        };
        assert_eq!(empty.low_battery_rooms(), Some(Vec::new()));
    }

    #[tokio::test(start_paused = true)]
    async fn stamped_values_know_their_age() {
        let value = stamped(1);
        tokio::time::advance(Duration::from_secs(61)).await;
        assert_eq!(value.age(Instant::now()), Duration::from_secs(61));
        assert!(value.is_stale(Instant::now(), Duration::from_secs(60)));
        assert!(!value.is_stale(Instant::now(), Duration::from_secs(62)));
        assert_eq!(
            fast_stale_after(Duration::from_secs(60)),
            Duration::from_secs(600)
        );
        assert_eq!(
            fast_stale_after(Duration::from_secs(300)),
            Duration::from_secs(900)
        );
    }
}
