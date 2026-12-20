//! Reading back: [`Write::verify`] (did it take effect?) and [`Write::undo`] (what restores the
//! state from before?).

use super::{RegulationType, Snapshot, Write};
use crate::model::{HouseMode, ModeKind, ModeState, OnOffState, RoomMode, Weekday};

/// What a read after a write says about it.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// The read shows what the write asked for.
    TookEffect,
    /// The read does not show it (yet): the controller can take a minute, or it has ignored the
    /// write. The text says what was seen instead.
    NotYet(String),
    /// The read cannot be reconciled with the write at all: the thing written to is gone, or the
    /// answer lacks what has to be there.
    Contradicted(String),
}

impl std::fmt::Display for Verdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Verdict::TookEffect => f.write_str("it shows what was asked"),
            Verdict::NotYet(why) => write!(f, "not yet: {why}"),
            Verdict::Contradicted(why) => write!(f, "cannot be right: {why}"),
        }
    }
}

const EPS: f64 = 1e-6;

fn same(a: Option<f64>, b: f64) -> bool {
    a.is_some_and(|a| (a - b).abs() < EPS)
}

/// "the target is 22" or "the target is not shown" (never a Rust `Some(..)`).
fn seen<T: std::fmt::Display>(what: &str, v: &Option<T>) -> String {
    match v {
        Some(v) => format!("{what} is {v}"),
        None => format!("{what} is not shown"),
    }
}

/// A real moment as text for a message, or "none".
fn moment(unix: Option<i64>) -> String {
    unix.map_or_else(
        || "none".to_owned(),
        |u| crate::model::Timestamp::from_unix_seconds(u, 0).text,
    )
}

/// A temperature for a message, or "unknown".
pub(super) fn degrees(t: Option<f64>) -> String {
    t.map_or_else(|| "unknown".to_owned(), |t| format!("{t}"))
}

fn state_of(m: &HouseMode) -> Option<&ModeState> {
    m.state.as_ref()
}

impl Write {
    /// Does a read taken after the write (see [`Write::needs`] for what to read) show it?
    pub fn verify(&self, after: &Snapshot) -> Verdict {
        use Verdict::{Contradicted as No, NotYet, TookEffect};
        let gone = |what: String| No(format!("{what} is not in the read"));
        let mode_of = |k: &ModeKind| after.mode(k);
        let clock = after.clock();
        match self {
            Self::RoomTarget { room, celsius } => match after.room(*room) {
                None => gone(format!("room {room}")),
                Some(r) if same(r.setpoint_temperature(), *celsius) => TookEffect,
                Some(r) => NotYet(seen("the room's target", &r.setpoint_temperature())),
            },
            Self::RoomTemperatures {
                room,
                at_home,
                away,
                manual,
            } => {
                let Some(r) = after.room(*room) else {
                    return gone(format!("room {room}"));
                };
                let Some(reg) = &r.regulation else {
                    return No(format!("room {room} has no regulation in the read"));
                };
                for (what, want, got) in [
                    ("at-home", at_home, reg.at_home_setpoint),
                    ("away", away, reg.away_setpoint),
                    ("manual", manual, reg.manual_setpoint),
                ] {
                    if let Some(w) = want
                        && !same(got, *w)
                    {
                        return NotYet(seen(&format!("the {what} temperature"), &got));
                    }
                }
                TookEffect
            }
            Self::RoomMode { room, mode } => match after.room(*room) {
                None => gone(format!("room {room}")),
                Some(r) => {
                    let got = r.regulation.as_ref().and_then(|g| g.kind.as_ref());
                    if got.and_then(RegulationType::from_mode) == Some(*mode) {
                        TookEffect
                    } else {
                        NotYet(seen("the room's regulation", &got))
                    }
                }
            },
            Self::RoomSchedule {
                room,
                schedule,
                days,
            } => match after.room(*room) {
                None => gone(format!("room {room}")),
                Some(r) => match &r.schedule {
                    None => No(format!(
                        "room {room} was read without its schedule (read it with its own request)"
                    )),
                    Some(s) if s.same_on(schedule, days) => TookEffect,
                    Some(_) => NotYet("the room's schedule is not the one written".into()),
                },
            },
            Self::ZoneMode { mode } => match after.living_zone() {
                None => gone("the living zone".into()),
                Some(z) => {
                    if z.regulation_type
                        .as_ref()
                        .and_then(RegulationType::from_mode)
                        == Some(*mode)
                    {
                        TookEffect
                    } else {
                        NotYet(seen("the zone's regulation", &z.regulation_type))
                    }
                }
            },
            Self::ZoneSchedule { schedule, days } => match after.living_zone() {
                None => gone("the living zone".into()),
                Some(z) => match &z.schedule {
                    None => No("the zone has no readable schedule".into()),
                    Some(s) if s.same_on(schedule, days) => TookEffect,
                    Some(_) => NotYet("the zone's schedule is not the one written".into()),
                },
            },
            Self::HomeNow { rooms } => match mode_of(&ModeKind::AtHome) {
                None => gone("the AtHome mode".into()),
                Some(m) if m.is_active() => {
                    let got = m.rooms.clone().unwrap_or_default();
                    let missing: Vec<_> = rooms.iter().filter(|r| !got.contains(r)).collect();
                    if missing.is_empty() {
                        TookEffect
                    } else {
                        // The reference saw the controller drop rooms that are on Manual.
                        NotYet(format!("home now is on, but not for rooms {missing:?}"))
                    }
                }
                Some(m) => NotYet(seen("the AtHome state", &state_of(m))),
            },
            Self::HomeNowStop => inactive(mode_of(&ModeKind::AtHome), "AtHome"),
            Self::VacationNow => match mode_of(&ModeKind::Vacation) {
                None => gone("the Vacation mode".into()),
                Some(m) if m.is_active() => TookEffect,
                Some(m) => NotYet(seen("the Vacation state", &state_of(m))),
            },
            Self::VacationPlan {
                start_unix,
                end_unix,
            } => match mode_of(&ModeKind::Vacation) {
                None => gone("the Vacation mode".into()),
                Some(m) => {
                    if !(m.is_active() || m.is_planned()) {
                        return NotYet(seen("the Vacation state", &state_of(m)));
                    }
                    let (Some(clock), Some(sys)) = (
                        &clock,
                        after.info.as_ref().and_then(|i| i.system_time.as_ref()),
                    ) else {
                        return No("the read has no clock to compare the times with".into());
                    };
                    let end = m.end(sys).map(|t| clock.real_from_mode_time(&t));
                    let want_end = end_minute(*end_unix);
                    if end != Some(want_end) {
                        return NotYet(format!(
                            "the vacation's end is {}, not {}",
                            moment(end),
                            moment(Some(want_end))
                        ));
                    }
                    if m.is_planned() {
                        let start = m.start(sys).map(|t| clock.real_from_mode_time(&t));
                        let want_start = end_minute(*start_unix);
                        if start != Some(want_start) {
                            return NotYet(format!(
                                "the vacation's start is {}, not {}",
                                moment(start),
                                moment(Some(want_start))
                            ));
                        }
                    }
                    TookEffect
                }
            },
            Self::VacationCancel => inactive(mode_of(&ModeKind::Vacation), "Vacation"),
            Self::PauseStart { end_unix } => match mode_of(&ModeKind::Pause) {
                None => gone("the Pause mode".into()),
                Some(m) if m.is_active() => match end_unix {
                    None => TookEffect,
                    Some(e) => {
                        let (Some(clock), Some(sys)) = (
                            &clock,
                            after.info.as_ref().and_then(|i| i.system_time.as_ref()),
                        ) else {
                            return No("the read has no clock to compare the end with".into());
                        };
                        let end = m.end(sys).map(|t| clock.real_from_mode_time(&t));
                        if end == Some(end_minute(*e)) {
                            TookEffect
                        } else {
                            NotYet(format!(
                                "the pause ends {}, not {}",
                                moment(end),
                                moment(Some(end_minute(*e)))
                            ))
                        }
                    }
                },
                Some(m) => NotYet(seen("the Pause state", &state_of(m))),
            },
            Self::PauseResume => inactive(mode_of(&ModeKind::Pause), "Pause"),
            Self::BoostStart => match mode_of(&ModeKind::Boost) {
                None => gone("the Boost mode".into()),
                Some(m) if m.is_active() => TookEffect,
                Some(m) => NotYet(seen("the Boost state", &state_of(m))),
            },
            Self::BoostStop => inactive(mode_of(&ModeKind::Boost), "Boost"),
            Self::VacationTemperature { celsius } => {
                let got = after
                    .settings
                    .as_ref()
                    .and_then(|s| s.vacation_temperature.as_ref())
                    .and_then(|r| r.setpoint);
                if same(got, *celsius) {
                    TookEffect
                } else {
                    NotYet(seen("the vacation temperature", &got))
                }
            }
            Self::PauseTemperature { celsius } => {
                let got = after
                    .settings
                    .as_ref()
                    .and_then(|s| s.pause_temperature.as_ref())
                    .and_then(|r| r.setpoint);
                if same(got, *celsius) {
                    TookEffect
                } else {
                    NotYet(seen("the pause temperature", &got))
                }
            }
            Self::AlarmRead { id, read } => match after.alarm(*id) {
                None => gone(format!("alarm {id}")),
                Some(a) if a.is_read == Some(*read) => TookEffect,
                Some(a) => NotYet(seen("isRead", &a.is_read)),
            },
            Self::DeviceSwitch { id, on } => match after.device(*id) {
                None => gone(format!("device {id}")),
                Some(d) => {
                    let want = if *on { OnOffState::On } else { OnOffState::Off };
                    if d.state.as_ref() == Some(&want) {
                        TookEffect
                    } else {
                        // The reference saw the state read back only after about 30 s.
                        NotYet(seen("the device's state", &d.state))
                    }
                }
            },
        }
    }

    /// The write that puts back what `before` (a read taken before this write, with the reads
    /// [`needs`](Self::needs) names) shows. `None` where there is nothing to put back, or where
    /// `before` does not hold what is needed. The undo is an ordinary write: it is checked again
    /// by [`request`](Self::request) when it is planned (a restored vacation whose start has
    /// passed, for instance, is refused there).
    ///
    /// What it cannot restore: ending "home now" by planning a vacation or starting a pause (the
    /// controller does that itself and does not bring it back); a room's temporary target in
    /// `Schedule` mode, which the schedule replaces at the next period anyway.
    pub fn undo(&self, before: &Snapshot) -> Option<Write> {
        let clock = before.clock();
        let mode_time = |m: &HouseMode, end: bool| -> Option<i64> {
            let sys = before.info.as_ref()?.system_time.as_ref()?;
            let t = if end { m.end(sys) } else { m.start(sys) }?;
            Some(clock.as_ref()?.real_from_mode_time(&t))
        };
        // A planned vacation is planned again; one with no end is started again with no end. A
        // vacation that has started and has an end cannot be restored: the controller's
        // shape for "started in the past" is not known, and planning needs a start in the future.
        let restore_vacation = |m: &HouseMode| -> Option<Write> {
            if m.is_planned() {
                match (mode_time(m, false), mode_time(m, true)) {
                    (Some(start_unix), Some(end_unix)) => Some(Write::VacationPlan {
                        start_unix,
                        end_unix,
                    }),
                    _ => None,
                }
            } else if m.is_active() {
                match mode_time(m, true) {
                    None => Some(Write::VacationNow),
                    Some(_) => None,
                }
            } else {
                None
            }
        };
        match self {
            Self::RoomTarget { room, .. } => Some(Self::RoomTarget {
                room: *room,
                celsius: before.room(*room)?.setpoint_temperature()?,
            }),
            Self::RoomTemperatures {
                room,
                at_home,
                away,
                manual,
            } => {
                let reg = before.room(*room)?.regulation.as_ref()?;
                let back = |asked: &Option<f64>, old: Option<f64>| -> Option<Option<f64>> {
                    match asked {
                        None => Some(None),
                        Some(_) => old.map(Some),
                    }
                };
                Some(Self::RoomTemperatures {
                    room: *room,
                    at_home: back(at_home, reg.at_home_setpoint)?,
                    away: back(away, reg.away_setpoint)?,
                    manual: back(manual, reg.manual_setpoint)?,
                })
            }
            Self::RoomMode { room, mode } => {
                let old = before
                    .room(*room)?
                    .regulation
                    .as_ref()
                    .and_then(|r| r.kind.as_ref())
                    .and_then(RegulationType::from_mode)
                    .unwrap_or_else(|| mode.opposite());
                Some(Self::RoomMode {
                    room: *room,
                    mode: old,
                })
            }
            Self::RoomSchedule { room, days, .. } => {
                let old = before.room(*room)?.schedule.clone()?;
                restorable(&old, days).then(|| Self::RoomSchedule {
                    room: *room,
                    schedule: old,
                    days: days.clone(),
                })
            }
            Self::ZoneMode { mode } => {
                let old = before
                    .living_zone()?
                    .regulation_type
                    .as_ref()
                    .and_then(RegulationType::from_mode)
                    .unwrap_or_else(|| mode.opposite());
                Some(Self::ZoneMode { mode: old })
            }
            Self::ZoneSchedule { days, .. } => {
                let old = before.living_zone()?.schedule.clone()?;
                restorable(&old, days).then(|| Self::ZoneSchedule {
                    schedule: old,
                    days: days.clone(),
                })
            }
            Self::HomeNow { .. } | Self::HomeNowStop => {
                let m = before.mode(&ModeKind::AtHome)?;
                if m.is_active() {
                    match m.rooms.clone() {
                        Some(rooms) if !rooms.is_empty() => Some(Self::HomeNow { rooms }),
                        _ => None,
                    }
                } else if matches!(self, Self::HomeNow { .. }) {
                    Some(Self::HomeNowStop)
                } else {
                    None
                }
            }
            Self::VacationNow | Self::VacationPlan { .. } | Self::VacationCancel => {
                let m = before.mode(&ModeKind::Vacation)?;
                match restore_vacation(m) {
                    Some(w) => Some(w),
                    None if m.state == Some(ModeState::Inactive)
                        && !matches!(self, Self::VacationCancel) =>
                    {
                        Some(Self::VacationCancel)
                    }
                    None => None,
                }
            }
            Self::PauseStart { .. } | Self::PauseResume => {
                let m = before.mode(&ModeKind::Pause)?;
                if m.is_active() {
                    Some(Self::PauseStart {
                        end_unix: mode_time(m, true),
                    })
                } else if m.state == Some(ModeState::Inactive)
                    && matches!(self, Self::PauseStart { .. })
                {
                    Some(Self::PauseResume)
                } else {
                    None
                }
            }
            Self::BoostStart | Self::BoostStop => {
                let m = before.mode(&ModeKind::Boost)?;
                if m.is_active() {
                    Some(Self::BoostStart)
                } else if m.state == Some(ModeState::Inactive) && matches!(self, Self::BoostStart) {
                    Some(Self::BoostStop)
                } else {
                    None
                }
            }
            Self::VacationTemperature { .. } => Some(Self::VacationTemperature {
                celsius: before
                    .settings
                    .as_ref()?
                    .vacation_temperature
                    .as_ref()?
                    .setpoint?,
            }),
            // Writing the old value back does not put the rooms' lowest allowed target back
            // (seen on firmware 4.2.1797), so there is no undo to offer.
            Self::PauseTemperature { .. } => None,
            Self::AlarmRead { id, .. } => Some(Self::AlarmRead {
                id: *id,
                read: before.alarm(*id)?.is_read?,
            }),
            Self::DeviceSwitch { id, .. } => Some(Self::DeviceSwitch {
                id: *id,
                on: match before.device(*id)?.state.as_ref()? {
                    OnOffState::On => true,
                    OnOffState::Off => false,
                    _ => return None,
                },
            }),
        }
    }
}

impl Write {
    /// What the undo of this write does **not** put back, from the state `before`.
    /// `None` if the undo is the
    /// whole inverse as far as anything shows.
    pub fn undo_note(&self, before: &Snapshot) -> Option<String> {
        let home_now = before
            .mode(&ModeKind::AtHome)
            .filter(|m| m.is_active())
            .map(|m| m.rooms.clone().unwrap_or_default());
        let ends_home_now = |what: &str| {
            home_now.as_ref().map(|rooms| {
                format!(
                    "\"home now\" is on for rooms {rooms:?}; {what} ends it, and the undo does not \
                     bring it back: run home-now with those rooms afterwards"
                )
            })
        };
        match self {
            Self::VacationNow | Self::VacationPlan { .. } => {
                ends_home_now("starting or planning a vacation (even one far ahead)")
            }
            Self::PauseStart { .. } => ends_home_now("a pause"),
            Self::PauseTemperature { .. } => Some(
                "Seen on firmware 4.2.1797: this raised every room's lowest allowed target to the \
                 new value, and writing the old value back did not lower them again; there is no undo"
                    .to_owned(),
            ),
            Self::RoomMode { room, mode } => {
                let r = before.room(*room)?;
                let manual = r.regulation.as_ref().and_then(|g| g.manual_setpoint);
                Some(match mode {
                    RegulationType::Manual => format!(
                        "while Manual the room heats to its manual temperature ({}, \
                         seen on firmware 4.2.1797) and ignores its schedule; the \
                         undo switches it back, but a temporary target set before ({}) is not restored",
                        degrees(manual),
                        degrees(r.setpoint_temperature())
                    ),
                    RegulationType::Schedule => format!(
                        "back on Schedule the room heats to what its schedule says now, not to its \
                         manual temperature ({}); the undo switches it to Manual again, which \
                         restores the manual temperature (seen)",
                        degrees(manual)
                    ),
                })
            }
            Self::ZoneMode { mode } => {
                let rooms = before.living_zone().map_or(0, |z| z.rooms.len());
                Some(match mode {
                    RegulationType::Manual => format!(
                        "all {rooms} rooms of the living zone go to their manual temperatures and \
                         ignore the schedule until switched back (seen on firmware 4.2.1797; the house state \
                         then reads Manual); the undo switches the zone back to Schedule and every \
                         target returns"
                    ),
                    RegulationType::Schedule => format!(
                        "all {rooms} rooms of the living zone go to what the schedule says now; the \
                         undo switches the zone to Manual again"
                    ),
                })
            }
            Self::VacationCancel => {
                let sys = before.info.as_ref().and_then(|i| i.system_time.as_ref())?;
                before
                    .mode(&ModeKind::Vacation)
                    .filter(|m| m.is_active() && m.end(sys).is_some())
                    .map(|_| {
                        "the vacation has started and has an end: ending it cannot be undone from here \
                         (a started vacation cannot be planned again); plan a new one if it is wanted"
                            .to_owned()
                    })
            }
            Self::HomeNowStop => before
                .mode(&ModeKind::AtHome)
                .filter(|m| m.is_active())
                .map(|_| {
                    "the undo starts \"home now\" again for the same rooms; unless it covers every \
                     room the controller may give it an end (the end of the current period) \
                     instead of none"
                        .to_owned()
                }),
            Self::RoomTarget { room, .. } => {
                let r = before.room(*room)?;
                (r.regulation.as_ref().and_then(|g| g.kind.as_ref()) == Some(&RoomMode::Schedule))
                    .then(|| {
                        "in Schedule mode this is a temporary target that the schedule replaces at \
                         the next period; the undo writes the old number as a temporary target in \
                         the same way"
                            .to_owned()
                    })
            }
            _ => None,
        }
    }
}

/// An old schedule can be written back only if it has all the days asked for.
fn restorable(old: &crate::model::WeekSchedule, days: &[Weekday]) -> bool {
    days.iter().all(|d| !old.day(*d).periods.is_empty())
}

fn inactive(m: Option<&HouseMode>, name: &str) -> Verdict {
    match m {
        None => Verdict::Contradicted(format!("the {name} mode is not in the read")),
        Some(m) if m.state == Some(ModeState::Inactive) => Verdict::TookEffect,
        Some(m) => Verdict::NotYet(seen(&format!("the {name} state"), &m.state)),
    }
}

/// The real moment cut to a whole minute, as the write sent it.
fn end_minute(unix: i64) -> i64 {
    unix.div_euclid(60) * 60
}
