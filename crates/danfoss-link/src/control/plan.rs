//! [`Write::request`]: turn a write into the exact request, checking it first. Pure: no network,
//! no clock (the caller passes "now" in the [`Context`]).

use super::{Context, Write};
use crate::client::{DEFAULT_MAX_SETPOINT, DEFAULT_MIN_SETPOINT};
use crate::model::{
    ClockOffset, DayProblem, ModeKind, PeriodState, RoomDetail, Timestamp, WeekSchedule, Weekday,
    ZoneName, eu_summer_time_change_between,
};
use serde_json::{Value, json};
use std::fmt;

/// The step of every temperature the reference lets a person set (`climate.py:48`,
/// `number.py:65`). The controller's own step is not known; a finer value is refused here.
pub const TEMPERATURE_STEP: f64 = 0.5;

/// The grid of a schedule: the reference snaps to 15 minutes (`schedule.py:77`); the real
/// schedules seen on firmware 4.2.1797 are all on it.
pub const SCHEDULE_STEP_SECONDS: u32 = 15 * 60;

/// The request a write turns into: nothing here has been sent.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedRequest {
    /// `PATCH` or `PUT`.
    pub method: &'static str,
    /// The path, starting with `/api/`.
    pub path: String,
    /// The JSON body.
    pub body: Value,
}

/// Why a write is not allowed. Nothing has been sent when one of these is returned.
#[derive(Debug, Clone, PartialEq)]
pub enum Invalid {
    /// A temperature that is not a number (`NaN` or infinite).
    NotANumber {
        what: String,
    },
    /// A temperature not on the 0.5 degree step.
    NotOnStep {
        what: String,
        value: f64,
    },
    /// A temperature outside the limits the controller reported.
    OutOfRange {
        what: String,
        value: f64,
        min: f64,
        max: f64,
    },
    /// The house is paused (the room shows `Pause`, setpoint type `Fixed`): the controller holds
    /// every room at the pause temperature, and a target written now is not something this client
    /// has ever seen accepted. End the pause first. **A planned vacation does not count**: with one
    /// planned a room's `state` is `Vacation` and its target can be written as usual.
    HousePaused(i64),
    UnknownRoom(i64),
    UnknownAlarm(i64),
    UnknownDevice(i64),
    /// "Home now" with no rooms.
    NoRooms,
    /// `RoomTemperatures` with all three left out.
    NothingToChange,
    /// The controller refuses to change the mode of a single living-zone room.
    LivingZoneRoomMode(i64),
    /// A single living-zone room's schedule is the zone's: write the zone.
    LivingZoneRoomSchedule(i64),
    /// There is no living zone (so it cannot be written).
    NoLivingZone,
    /// No days chosen for a schedule write, or a day twice.
    BadDays,
    /// The schedule has faults on the days that would be written.
    Schedule(Vec<(Weekday, DayProblem)>),
    /// A period boundary that is not on the 15 minute grid.
    ScheduleOffGrid {
        day: Weekday,
        seconds: u32,
    },
    /// The controller does not list this mode.
    ModeNotListed(ModeKind),
    /// A read this write needs was not made (or came back empty).
    MissingRead(&'static str),
    /// The controller's clock (`systemTime`) is missing or unreadable, so times cannot be sent.
    ClockUnknown,
    /// The controller's clock is more than an hour off: that is a wrong clock, not drift.
    ClockImplausible(ClockOffset),
    /// A start that is not in the future (use "start now" instead).
    StartNotInFuture,
    /// An end that is not in the future.
    EndNotInFuture,
    /// An end that is not after the start (after both are cut to whole minutes).
    EndNotAfterStart,
    /// A pause with no end, on a controller that limits how long a pause may last.
    PauseNeedsEnd,
    /// A vacation with no end: the whole house stays on the vacation temperature until somebody
    /// cancels it.
    VacationNeedsEnd,
    /// "Home now" is on already. The reference ends it first and sends it again (two requests);
    /// whether the controller takes a new list without that is untested.
    HomeNowAlreadyOn(Vec<i64>),
    /// "Home now" is on and this write changes a room's (or the zone's) mode: the controller then
    /// drops the rooms from "home now" and does not take them back.
    HomeNowActive,
    /// Another temporary mode is running; the reference ends it first, with a request of its own.
    OtherModeActive(ModeKind),
    /// The controller's offset (`systemTime`) will probably change before that time (summer time),
    /// so the time converted with today's offset would be an hour off. Unix seconds of the change.
    SummerTimeChange(i64),
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotANumber { what } => write!(f, "{what} is not a number"),
            Self::NotOnStep { what, value } => {
                write!(
                    f,
                    "{what} {value} is not a multiple of {TEMPERATURE_STEP} degrees"
                )
            }
            Self::OutOfRange {
                what,
                value,
                min,
                max,
            } => write!(
                f,
                "{what} {value} is outside the allowed range {min} to {max} degrees"
            ),
            Self::HousePaused(id) => write!(
                f,
                "the house is paused: room {id} is held at the pause temperature (its setpoint is Fixed) and its target cannot be set until the pause ends (pause-resume)"
            ),
            Self::UnknownRoom(id) => write!(f, "there is no room {id}"),
            Self::UnknownAlarm(id) => write!(f, "there is no alarm {id}"),
            Self::UnknownDevice(id) => write!(f, "there is no on/off device {id}"),
            Self::NoRooms => write!(f, "no rooms chosen"),
            Self::NothingToChange => write!(f, "no temperature given"),
            Self::LivingZoneRoomMode(id) => write!(
                f,
                "room {id} is in the living zone: the controller refuses to change one such room's mode; change the zone's"
            ),
            Self::LivingZoneRoomSchedule(id) => write!(
                f,
                "room {id} is in the living zone and follows the zone's schedule: write the zone's"
            ),
            Self::NoLivingZone => write!(f, "this controller has no living zone"),
            Self::BadDays => write!(f, "choose at least one day, each once"),
            Self::Schedule(problems) => {
                write!(f, "the schedule is not valid: ")?;
                for (i, (day, problem)) in problems.iter().enumerate() {
                    if i > 0 {
                        write!(f, "; ")?;
                    }
                    write!(f, "{day}: {problem}")?;
                }
                Ok(())
            }
            Self::ScheduleOffGrid { day, seconds } => write!(
                f,
                "{day}: a period boundary at {}:{:02} is not on the 15 minute grid",
                seconds / 3600,
                seconds % 3600 / 60
            ),
            Self::ModeNotListed(k) => write!(f, "the controller does not list the mode {k}"),
            Self::MissingRead(what) => write!(f, "cannot check this without reading {what} first"),
            Self::ClockUnknown => write!(f, "the controller's clock (systemTime) is unknown"),
            Self::ClockImplausible(o) => write!(
                f,
                "the controller's clock is {o}: more than an hour off, so a wrong clock, not drift; fix it first"
            ),
            Self::StartNotInFuture => {
                write!(f, "the start is not in the future (start now instead)")
            }
            Self::EndNotInFuture => write!(f, "the end is not in the future"),
            Self::EndNotAfterStart => write!(f, "the end is not after the start (whole minutes)"),
            Self::PauseNeedsEnd => write!(
                f,
                "this controller limits how long a pause may last (limitPauseDuration), and a controller with a ventilation unit or heat pump connected refuses a pause with no end (seen: \"Pause mode can't run with no end time when a HRV or heat pump is connected to the system.\"): give an end time"
            ),
            Self::VacationNeedsEnd => write!(
                f,
                "a vacation with no end keeps the whole house on the vacation temperature until somebody cancels it: plan one with an end time, or allow an open end explicitly"
            ),
            Self::HomeNowAlreadyOn(rooms) => write!(
                f,
                "\"home now\" is already on (rooms {rooms:?}); the reference ends it first and sends it again, which this tool does as two steps: run home-now-stop, then home-now"
            ),
            Self::HomeNowActive => write!(
                f,
                "\"home now\" is on: switching a room or the zone between Schedule and Manual drops rooms out of it and the controller does not take them back (they then run their away temperature); end it first (home-now-stop) and start it again afterwards"
            ),
            Self::OtherModeActive(k) => write!(
                f,
                "the {k} mode is running; the reference ends it with a request of its own first: do that (cancel or resume it) and then try again"
            ),
            Self::SummerTimeChange(at) => write!(
                f,
                "the controller's clock offset will probably change at {} (summer time), before that time; a time converted with today's offset would be an hour off. Plan it after the change, or on the controller's screen",
                Timestamp::from_unix_seconds(*at, 0).text
            ),
        }
    }
}

impl std::error::Error for Invalid {}

/// A temperature checked against limits; returns the value to send (`-0.0` becomes `0.0`).
pub(super) fn check_temperature(
    what: &str,
    value: f64,
    min: f64,
    max: f64,
) -> Result<f64, Invalid> {
    if !value.is_finite() {
        return Err(Invalid::NotANumber { what: what.into() });
    }
    if (value / TEMPERATURE_STEP).fract() != 0.0 {
        return Err(Invalid::NotOnStep {
            what: what.into(),
            value,
        });
    }
    if value < min || value > max {
        return Err(Invalid::OutOfRange {
            what: what.into(),
            value,
            min,
            max,
        });
    }
    Ok(if value == 0.0 { 0.0 } else { value })
}

fn room(ctx: &Context, id: i64) -> Result<&RoomDetail, Invalid> {
    ctx.snapshot.room(id).ok_or(Invalid::UnknownRoom(id))
}

fn limits(r: &RoomDetail) -> (f64, f64) {
    (
        r.min_setpoint.unwrap_or(DEFAULT_MIN_SETPOINT),
        r.max_setpoint.unwrap_or(DEFAULT_MAX_SETPOINT),
    )
}

/// Is the room in the living zone (by its own `zone`, or by the zone's room list)?
pub(super) fn in_living_zone(ctx: &Context, r: &RoomDetail) -> bool {
    r.zone == Some(ZoneName::Living)
        || ctx
            .snapshot
            .living_zone()
            .is_some_and(|z| z.contains_room(r.id))
}

fn check_days(days: &[Weekday]) -> Result<(), Invalid> {
    let mut seen = [false; 7];
    for d in days {
        if std::mem::replace(&mut seen[d.index()], true) {
            return Err(Invalid::BadDays);
        }
    }
    if days.is_empty() {
        return Err(Invalid::BadDays);
    }
    Ok(())
}

fn check_schedule(schedule: &WeekSchedule, days: &[Weekday]) -> Result<Value, Invalid> {
    check_days(days)?;
    let mut problems: Vec<(Weekday, DayProblem)> = schedule
        .validate(&PeriodState::room_states())
        .into_iter()
        .filter(|(d, _)| days.contains(d))
        .collect();
    if !problems.is_empty() {
        problems.sort_by_key(|(d, _)| d.index());
        return Err(Invalid::Schedule(problems));
    }
    for d in Weekday::ALL.into_iter().filter(|d| days.contains(d)) {
        for p in &schedule.day(d).periods {
            for t in [p.start, p.end] {
                if t.as_seconds() % SCHEDULE_STEP_SECONDS != 0 {
                    return Err(Invalid::ScheduleOffGrid {
                        day: d,
                        seconds: t.as_seconds(),
                    });
                }
            }
        }
    }
    Ok(schedule.days_json(days))
}

fn mode_listed(ctx: &Context, kind: ModeKind) -> Result<(), Invalid> {
    if ctx.snapshot.modes.is_empty() {
        return Err(Invalid::MissingRead("the house modes"));
    }
    if ctx.snapshot.mode(&kind).is_none() {
        return Err(Invalid::ModeNotListed(kind));
    }
    Ok(())
}

/// The modes must have been read for these checks (an empty list means they were not).
fn mode_active(ctx: &Context, kind: ModeKind) -> Result<bool, Invalid> {
    if ctx.snapshot.modes.is_empty() {
        return Err(Invalid::MissingRead("the house modes"));
    }
    Ok(ctx.snapshot.mode(&kind).is_some_and(|m| m.is_active()))
}

/// Refuse while one of these (other) temporary modes is running.
fn none_active(ctx: &Context, kinds: &[ModeKind]) -> Result<(), Invalid> {
    for kind in kinds {
        if mode_active(ctx, kind.clone())? {
            return Err(Invalid::OtherModeActive(kind.clone()));
        }
    }
    Ok(())
}

/// A planned moment after a probable change of the controller's offset is refused.
fn check_offset_holds(ctx: &Context, clock: &super::Clock, real_unix: i64) -> Result<(), Invalid> {
    if let super::TimeKeys::Local(s) = clock.keys
        && (0..=10_800).contains(&s)
        && s % 3600 == 0
        && let Some(at) = eu_summer_time_change_between(ctx.now_unix, real_unix)
    {
        return Err(Invalid::SummerTimeChange(at));
    }
    Ok(())
}

fn mode_put(kind: &str, state: &str) -> Value {
    json!({"type": kind, "state": state})
}

impl Write {
    /// The exact request this write turns into, or why it is not allowed. **Sends nothing.**
    pub fn request(&self, ctx: &Context) -> Result<PlannedRequest, Invalid> {
        match self {
            Self::RoomTarget { room: id, celsius } => {
                let r = room(ctx, *id)?;
                if r.is_paused() {
                    return Err(Invalid::HousePaused(*id));
                }
                let (min, max) = limits(r);
                let t = check_temperature("the target", *celsius, min, max)?;
                Ok(patch(
                    format!("/api/rooms/{id}"),
                    json!({"id": id, "setpoint": {"temperature": t}}),
                ))
            }
            Self::RoomTemperatures {
                room: id,
                at_home,
                away,
                manual,
            } => {
                let r = room(ctx, *id)?;
                let (min, max) = limits(r);
                let mut regulation = serde_json::Map::new();
                for (key, what, value) in [
                    ("atHomeSetpoint", "the at-home temperature", at_home),
                    ("awaySetpoint", "the away temperature", away),
                    ("manualSetpoint", "the manual temperature", manual),
                ] {
                    if let Some(v) = value {
                        regulation
                            .insert(key.into(), json!(check_temperature(what, *v, min, max)?));
                    }
                }
                if regulation.is_empty() {
                    return Err(Invalid::NothingToChange);
                }
                Ok(patch(
                    format!("/api/rooms/{id}"),
                    json!({"id": id, "regulation": regulation}),
                ))
            }
            Self::RoomMode { room: id, mode } => {
                let r = room(ctx, *id)?;
                if in_living_zone(ctx, r) {
                    return Err(Invalid::LivingZoneRoomMode(*id));
                }
                if mode_active(ctx, ModeKind::AtHome)? {
                    return Err(Invalid::HomeNowActive);
                }
                Ok(patch(
                    format!("/api/rooms/{id}"),
                    json!({"id": id, "regulation": {"type": mode.as_str()}}),
                ))
            }
            Self::RoomSchedule {
                room: id,
                schedule,
                days,
            } => {
                let r = room(ctx, *id)?;
                if in_living_zone(ctx, r) {
                    return Err(Invalid::LivingZoneRoomSchedule(*id));
                }
                let days = check_schedule(schedule, days)?;
                Ok(patch(
                    format!("/api/rooms/{id}"),
                    json!({"id": id, "schedule": days}),
                ))
            }
            Self::ZoneMode { mode } => {
                require_living_zone(ctx)?;
                if mode_active(ctx, ModeKind::AtHome)? {
                    return Err(Invalid::HomeNowActive);
                }
                Ok(patch(
                    "/api/zones/living".into(),
                    json!({"name": "Living", "regulationType": mode.as_str()}),
                ))
            }
            Self::ZoneSchedule { schedule, days } => {
                require_living_zone(ctx)?;
                let days = check_schedule(schedule, days)?;
                Ok(patch(
                    "/api/zones/living".into(),
                    json!({"name": "Living", "schedule": days}),
                ))
            }
            Self::HomeNow { rooms } => {
                mode_listed(ctx, ModeKind::AtHome)?;
                if rooms.is_empty() {
                    return Err(Invalid::NoRooms);
                }
                if let Some(m) = ctx.snapshot.mode(&ModeKind::AtHome)
                    && m.is_active()
                {
                    return Err(Invalid::HomeNowAlreadyOn(
                        m.rooms.clone().unwrap_or_default(),
                    ));
                }
                let mut ids = rooms.clone();
                ids.sort_unstable();
                ids.dedup();
                for id in &ids {
                    room(ctx, *id)?;
                }
                Ok(put(
                    "athome",
                    json!({"type": "AtHome", "state": "Active", "rooms": ids}),
                ))
            }
            Self::HomeNowStop => {
                mode_listed(ctx, ModeKind::AtHome)?;
                Ok(put("athome", mode_put("AtHome", "Inactive")))
            }
            Self::VacationNow => {
                mode_listed(ctx, ModeKind::Vacation)?;
                none_active(ctx, &[ModeKind::Pause, ModeKind::Boost])?;
                if !ctx.allow_open_ended_vacation {
                    return Err(Invalid::VacationNeedsEnd);
                }
                Ok(put("vacation", mode_put("Vacation", "Active")))
            }
            Self::VacationPlan {
                start_unix,
                end_unix,
            } => {
                mode_listed(ctx, ModeKind::Vacation)?;
                none_active(ctx, &[ModeKind::Pause, ModeKind::Boost])?;
                let clock = usable_clock(ctx)?;
                let start = start_unix.div_euclid(60) * 60;
                let end = end_unix.div_euclid(60) * 60;
                if start <= ctx.now_unix {
                    return Err(Invalid::StartNotInFuture);
                }
                if end <= ctx.now_unix {
                    return Err(Invalid::EndNotInFuture);
                }
                if end <= start {
                    return Err(Invalid::EndNotAfterStart);
                }
                check_offset_holds(ctx, &clock, start)?;
                check_offset_holds(ctx, &clock, end)?;
                Ok(put(
                    "vacation",
                    json!({
                        "type": "Vacation",
                        "state": "Active",
                        "startTime": clock.controller_text(start),
                        "endTime": clock.controller_text(end),
                    }),
                ))
            }
            Self::VacationCancel => {
                mode_listed(ctx, ModeKind::Vacation)?;
                Ok(put("vacation", mode_put("Vacation", "Inactive")))
            }
            Self::PauseStart { end_unix } => {
                mode_listed(ctx, ModeKind::Pause)?;
                none_active(ctx, &[ModeKind::Vacation, ModeKind::Boost])?;
                let info = ctx
                    .snapshot
                    .info
                    .as_ref()
                    .ok_or(Invalid::MissingRead("the system info"))?;
                let mut body = mode_put("Pause", "Active");
                match end_unix {
                    Some(end) => {
                        let clock = usable_clock(ctx)?;
                        let end = end.div_euclid(60) * 60;
                        if end <= ctx.now_unix {
                            return Err(Invalid::EndNotInFuture);
                        }
                        check_offset_holds(ctx, &clock, end)?;
                        body["endTime"] = json!(clock.controller_text(end));
                    }
                    None => {
                        if info.limit_pause_duration == Some(true) && !ctx.allow_open_ended_pause {
                            return Err(Invalid::PauseNeedsEnd);
                        }
                    }
                }
                Ok(put("pause", body))
            }
            Self::PauseResume => {
                mode_listed(ctx, ModeKind::Pause)?;
                Ok(put("pause", mode_put("Pause", "Inactive")))
            }
            Self::BoostStart => {
                mode_listed(ctx, ModeKind::Boost)?;
                none_active(ctx, &[ModeKind::Vacation, ModeKind::Pause])?;
                Ok(put("boost", mode_put("Boost", "Active")))
            }
            Self::BoostStop => {
                mode_listed(ctx, ModeKind::Boost)?;
                Ok(put("boost", mode_put("Boost", "Inactive")))
            }
            Self::VacationTemperature { celsius } => {
                let s = ctx
                    .snapshot
                    .settings
                    .as_ref()
                    .ok_or(Invalid::MissingRead("the temperature settings"))?;
                let range = s.vacation_temperature.as_ref();
                // The reference's own limits (5 to 35) if the controller did not say.
                let min = range.and_then(|r| r.min_setpoint).unwrap_or(5.0);
                let max = range.and_then(|r| r.max_setpoint).unwrap_or(35.0);
                let t = check_temperature("the vacation temperature", *celsius, min, max)?;
                Ok(patch(
                    "/api/settings/temperature".into(),
                    json!({"vacationTemperature": {"setpoint": t}}),
                ))
            }
            Self::PauseTemperature { celsius } => {
                let s = ctx
                    .snapshot
                    .settings
                    .as_ref()
                    .ok_or(Invalid::MissingRead("the temperature settings"))?;
                let range = s
                    .pause_temperature
                    .as_ref()
                    .ok_or(Invalid::MissingRead("the pause temperature range"))?;
                let min = range.min_setpoint.unwrap_or(4.0);
                let max = range.max_setpoint.unwrap_or(10.0);
                let t = check_temperature("the pause temperature", *celsius, min, max)?;
                Ok(patch(
                    "/api/settings/temperature".into(),
                    json!({"pauseTemperature": {"setpoint": t}}),
                ))
            }
            Self::AlarmRead { id, read } => {
                if ctx.snapshot.alarm(*id).is_none() {
                    return Err(Invalid::UnknownAlarm(*id));
                }
                Ok(patch(
                    format!("/api/alarms/{id}"),
                    json!({"isRead": read, "id": id}),
                ))
            }
            Self::DeviceSwitch { id, on } => {
                if ctx.snapshot.device(*id).is_none() {
                    return Err(Invalid::UnknownDevice(*id));
                }
                Ok(patch(
                    format!("/api/onoffdevices/{id}"),
                    json!({"id": id, "state": if *on { "On" } else { "Off" }}),
                ))
            }
        }
    }
}

fn require_living_zone(ctx: &Context) -> Result<(), Invalid> {
    if ctx.snapshot.zones.is_empty() {
        return Err(Invalid::MissingRead("the zones"));
    }
    ctx.snapshot
        .living_zone()
        .map(|_| ())
        .ok_or(Invalid::NoLivingZone)
}

fn usable_clock(ctx: &Context) -> Result<super::Clock, Invalid> {
    let clock = ctx.snapshot.clock().ok_or(Invalid::ClockUnknown)?;
    if !clock.is_plausible() {
        return Err(Invalid::ClockImplausible(clock.offset));
    }
    Ok(clock)
}

fn patch(path: String, body: Value) -> PlannedRequest {
    PlannedRequest {
        method: "PATCH",
        path,
        body,
    }
}

fn put(mode: &str, body: Value) -> PlannedRequest {
    PlannedRequest {
        method: "PUT",
        path: format!("/api/modes/{mode}"),
        body,
    }
}
