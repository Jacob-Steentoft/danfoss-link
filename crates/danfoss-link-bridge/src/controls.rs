//! What can be asked of the floor heating, the one way it is asked, and what comes of it.
//!
//! Everything here is **pure** (no clock, no network): the bridge's task ([`super::bridge`])
//! owns the connection and calls these. A request (from Home Assistant or from the handle,
//! [`crate::Heating`]) is a [`Wanted`]. When its turn comes the task reads what the write needs
//! ([`Wanted::needs`]), turns the wish into one client [`Write`] ([`Wanted::resolve`]: "pause for
//! two hours" needs the time now, "home now" the rooms of the zones), asks whether the
//! controller is already so ([`already_so`]) and lets the client's own `Write::request` judge the
//! rest. The outcome is an [`Outcome`].
//!
//! # What this adds to what the client checks
//!
//! The client's `request()` knows the controller's limits (temperatures, modes that exclude each
//! other, the pause that needs an end, ...). The bridge adds, in [`Wanted::check_local`] and
//! [`already_so`]: a pause of 1 to 72 hours, a vacation of 0 (no end) to 60 days, no "home now" for a
//! zone with no rooms, and a quiet "nothing to do" where the controller already is what was
//! asked (a second "on", an "off" while off, the same temperature, the same days of a schedule).
//! **The pause temperature is never written from here**: it raises every room's lowest allowed
//! target for good.
//!
//! A weekly schedule is written for the days that are asked for and no others
//! ([`super::schedule_entities`]); each set of days of an owner is a control of its own
//! ([`ControlKey::ZoneSchedule`], [`ControlKey::RoomSchedule`]), so an edit of Monday and one of
//! Tuesday, or a schedule edit and a mode change, never replace each other. A schedule edit may wait
//! two minutes for its turn ([`SCHEDULE_DEADLINE`]; every other control 30 s), so seven edits of
//! seven days typed at once all go out, and it is judged against a fresh read of that owner's
//! schedule, never one a few seconds old.
//!
//! # Times
//!
//! "Now" is the source's wall clock at the moment the write is **sent** (not when it was asked
//! for), so a command that waited a few seconds still pauses for the length it said. A vacation
//! of `n` days is planned from the first whole minute at least 60 s ahead (the client wants a
//! start in the future; a start only seconds ahead might be passed when the controller sees it)
//! to `n` whole days after that start.

use std::fmt;

use danfoss_link::control::{Context, Needs, RegulationType, Snapshot as Reads, Verdict, Write};
use danfoss_link::model::ModeKind;

/// The longest and the shortest pause the bridge starts, in hours.
pub const PAUSE_HOURS: std::ops::RangeInclusive<u32> = 1..=72;
/// The shortest and the longest pause asked for in seconds through the handle (which, unlike the
/// Home Assistant number, takes exact lengths).
pub const PAUSE_SECONDS: std::ops::RangeInclusive<u64> = 120..=72 * 3600;
/// The longest vacation the bridge plans, in days (0: no end).
pub const VACATION_DAYS_MAX: u32 = 60;

/// One thing that is asked for.
// A `Write` carries room for a whole schedule; a request is made a few times a day, so boxing it
// would only make every use of it longer.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Wanted {
    /// A write as it is (a time in it is a real moment).
    Write(Write),
    /// Pause the heating of the house for this many hours from the moment it is sent.
    PauseFor { hours: u32 },
    /// The same for an exact length (the handle): 2 minutes to 72 hours.
    PauseForSeconds { seconds: u64 },
    /// A vacation for this many days (0: open ended) starting about now.
    VacationFor { days: u32 },
    /// A write with words of its own for the log and for "Last command" ("set the living zone's
    /// Monday to at home 06:00-08:00"): the client's own description only has ids. It is judged,
    /// queued and sent exactly as the plain write is.
    Named { what: String, write: Write },
    /// "Home now" for every room of the zones.
    HomeNowZone,
    /// Mark every unread alarm read (one request each).
    MarkAlarmsRead,
}

/// Which control a request belongs to: a later request for the same one replaces one that is
/// still waiting (the last one wins).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ControlKey {
    Boost,
    Pause,
    Vacation,
    HomeNow,
    VacationTemperature,
    ZoneMode,
    Alarms,
    Alarm(i64),
    Target(i64),
    Plan {
        room: i64,
        at_home: bool,
        away: bool,
        manual: bool,
    },
    RoomMode(i64),
    /// An edit of the living zone's weekly schedule. One control for each set of days (a bit for
    /// each weekday, Monday first): an edit of Monday and an edit of Tuesday are two things that
    /// both go out, in the order they were asked; only a second edit of the *same* days replaces
    /// the first. It is not the zone's mode either: a mode change and a schedule edit never
    /// replace each other.
    ZoneSchedule {
        days: u8,
    },
    /// The same for a room outside the living zone (which has a schedule of its own).
    RoomSchedule {
        room: i64,
        days: u8,
    },
}

impl ControlKey {
    /// The room a key is about.
    #[must_use]
    pub fn room(self) -> Option<i64> {
        match self {
            Self::Target(room)
            | Self::RoomMode(room)
            | Self::Plan { room, .. }
            | Self::RoomSchedule { room, .. } => Some(room),
            _ => None,
        }
    }
}

/// How long a schedule edit may wait for its turn: two minutes (every other control: the
/// bridge's [`ControlTiming::deadline`](super::bridge::ControlTiming), 30 s). Seven edits typed at
/// once go out five seconds apart and take 35 s.
pub const SCHEDULE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

impl ControlKey {
    /// Is it an edit of a weekly schedule?
    #[must_use]
    pub fn is_schedule(self) -> bool {
        matches!(self, Self::ZoneSchedule { .. } | Self::RoomSchedule { .. })
    }

    /// How long this control may wait for its turn, given the usual `deadline`.
    #[must_use]
    pub fn deadline(self, usual: std::time::Duration) -> std::time::Duration {
        if self.is_schedule() {
            usual.max(SCHEDULE_DEADLINE)
        } else {
            usual
        }
    }
}

/// The weekdays as bits, Monday first: the part of a schedule edit's key that says which days.
#[must_use]
pub fn days_mask(days: &[danfoss_link::model::Weekday]) -> u8 {
    days.iter().fold(0, |mask, day| mask | (1 << day.index()))
}

/// The weekdays of [`days_mask`], Monday first.
#[must_use]
pub fn mask_days(mask: u8) -> Vec<danfoss_link::model::Weekday> {
    danfoss_link::model::Weekday::ALL
        .into_iter()
        .filter(|day| mask & (1 << day.index()) != 0)
        .collect()
}

/// What it came to, when it went well.
#[derive(Debug, Clone, PartialEq)]
pub enum Done {
    /// Sent, and the controller shows it afterwards.
    TookEffect,
    /// The controller was so already: nothing was sent.
    AlreadySo,
}

/// What it came to, when it did not go well.
#[derive(Debug, Clone, PartialEq)]
pub enum Failed {
    /// Not allowed: by the bridge's own limits, by the client's checks, or by the controller
    /// (400 with its `errorMessages`). Nothing changed.
    Refused(String),
    /// The controller accepted it and does not show it (it may take a minute, or it ignored it).
    NotTaken(String),
    /// The request was sent and the answer did not come back: it may or may not have happened.
    /// It is never sent again.
    Unknown(String),
    /// Not sent: the controller could not be reached, or the command waited too long for its
    /// turn (it is never sent late).
    Dropped(String),
    /// A later request for the same control took its place while it was waiting.
    Replaced,
    /// The bridge has stopped.
    Stopped(String),
}

/// What a request comes to.
pub type Outcome = Result<Done, Failed>;

impl fmt::Display for Done {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TookEffect => f.write_str("done: the controller shows it"),
            Self::AlreadySo => f.write_str("nothing to do: the controller is so already"),
        }
    }
}

impl fmt::Display for Failed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(why) => write!(f, "refused: {why}"),
            Self::NotTaken(why) => write!(f, "accepted but not taken: {why}"),
            Self::Unknown(why) => write!(f, "outcome unknown, not sent again: {why}"),
            Self::Dropped(why) => write!(f, "not sent: {why}"),
            Self::Replaced => f.write_str("replaced by a later request for the same control"),
            Self::Stopped(why) => write!(f, "not sent: {why}"),
        }
    }
}

/// An outcome as one plain line (for the log).
#[must_use]
pub fn outcome_text(outcome: &Outcome) -> String {
    match outcome {
        Ok(done) => done.to_string(),
        Err(failed) => failed.to_string(),
    }
}

/// A write turned into what the bridge sends: and how many alarms are still to be marked.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    pub write: Write,
    /// Allow a vacation with no end (it was asked for as "0 days").
    pub open_vacation: bool,
    /// Unread alarms that remain after this one (for [`Wanted::MarkAlarmsRead`]).
    pub more: usize,
}

fn mode_is(reads: &Reads, kind: &ModeKind, active: bool) -> bool {
    reads.mode(kind).is_some_and(|m| m.is_active() == active)
}

impl Wanted {
    /// Which control it belongs to.
    #[must_use]
    pub fn key(&self) -> ControlKey {
        match self {
            Self::Write(write) => match write {
                Write::BoostStart | Write::BoostStop => ControlKey::Boost,
                Write::PauseStart { .. } | Write::PauseResume | Write::PauseTemperature { .. } => {
                    ControlKey::Pause
                }
                Write::VacationNow | Write::VacationPlan { .. } | Write::VacationCancel => {
                    ControlKey::Vacation
                }
                Write::HomeNow { .. } | Write::HomeNowStop => ControlKey::HomeNow,
                Write::VacationTemperature { .. } => ControlKey::VacationTemperature,
                Write::ZoneMode { .. } => ControlKey::ZoneMode,
                Write::ZoneSchedule { days, .. } => ControlKey::ZoneSchedule {
                    days: days_mask(days),
                },
                Write::RoomSchedule { room, days, .. } => ControlKey::RoomSchedule {
                    room: *room,
                    days: days_mask(days),
                },
                Write::AlarmRead { id, .. } => ControlKey::Alarm(*id),
                Write::RoomTarget { room, .. } => ControlKey::Target(*room),
                Write::RoomTemperatures {
                    room,
                    at_home,
                    away,
                    manual,
                } => ControlKey::Plan {
                    room: *room,
                    at_home: at_home.is_some(),
                    away: away.is_some(),
                    manual: manual.is_some(),
                },
                Write::RoomMode { room, .. } => ControlKey::RoomMode(*room),
                Write::DeviceSwitch { id, .. } => ControlKey::Alarm(-1 - *id),
            },
            Self::Named { write, .. } => Self::Write(write.clone()).key(),
            Self::PauseFor { .. } | Self::PauseForSeconds { .. } => ControlKey::Pause,
            Self::VacationFor { .. } => ControlKey::Vacation,
            Self::HomeNowZone => ControlKey::HomeNow,
            Self::MarkAlarmsRead => ControlKey::Alarms,
        }
    }

    /// What it says in the log: "pause for 2 hours".
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Write(write) => write.describe(),
            Self::Named { what, .. } => what.clone(),
            Self::PauseFor { hours } => format!("pause the heating for {hours} hours"),
            Self::PauseForSeconds { seconds } => {
                format!("pause the heating for {seconds} seconds")
            }
            Self::VacationFor { days: 0 } => "start a vacation with no end".to_owned(),
            Self::VacationFor { days } => format!("plan a vacation of {days} days from now"),
            Self::HomeNowZone => "home now for the rooms of the zones".to_owned(),
            Self::MarkAlarmsRead => "mark every unread alarm read".to_owned(),
        }
    }

    /// The bridge's own limits, before anything is read. `Err` says why not.
    ///
    /// # Errors
    ///
    /// A length outside its bounds, or a write that this bridge never sends.
    pub fn check_local(&self) -> Result<(), String> {
        match self {
            Self::PauseFor { hours } if !PAUSE_HOURS.contains(hours) => Err(format!(
                "a pause of {hours} hours is not allowed: it must be {} to {} hours",
                PAUSE_HOURS.start(),
                PAUSE_HOURS.end()
            )),
            Self::PauseForSeconds { seconds } if !PAUSE_SECONDS.contains(seconds) => Err(format!(
                "a pause of {seconds} seconds is not allowed: it must be 2 minutes to {} hours",
                PAUSE_HOURS.end()
            )),
            Self::VacationFor { days } if *days > VACATION_DAYS_MAX => Err(format!(
                "a vacation of {days} days is not allowed: it must be 0 (no end) to \
                 {VACATION_DAYS_MAX} days"
            )),
            Self::Write(Write::PauseTemperature { .. }) => Err(
                "the pause temperature is never written from here: it raises every room's lowest \
                 allowed target for good"
                    .to_owned(),
            ),
            Self::Write(Write::DeviceSwitch { .. }) => {
                Err("this bridge does not write devices".to_owned())
            }
            Self::Named { write, .. } => Self::Write(write.clone()).check_local(),
            _ => Ok(()),
        }
    }

    /// The reads it is planned, checked and verified from.
    #[must_use]
    pub fn needs(&self) -> Needs {
        match self {
            Self::Write(write) | Self::Named { write, .. } => write.needs(),
            Self::PauseFor { .. } | Self::PauseForSeconds { .. } => {
                Write::PauseStart { end_unix: None }.needs()
            }
            Self::VacationFor { .. } => Write::VacationNow.needs(),
            Self::HomeNowZone => Write::HomeNow { rooms: Vec::new() }.needs().union(&Needs {
                zones: true,
                ..Needs::default()
            }),
            Self::MarkAlarmsRead => Needs {
                alarms: true,
                ..Needs::default()
            },
        }
    }

    /// The write that this comes to at `now_unix` (the real time), from what was read.
    ///
    /// # Errors
    ///
    /// Why there is nothing to send (no zone rooms, ...). `Ok(None)` is "nothing to do" (no
    /// unread alarm).
    pub fn resolve(&self, reads: &Reads, now_unix: i64) -> Result<Option<Resolved>, String> {
        let plain = |write: Write| {
            Ok(Some(Resolved {
                write,
                open_vacation: false,
                more: 0,
            }))
        };
        match self {
            Self::Write(Write::PauseStart { end_unix }) => {
                // The same bounds as the pause switch has: an end, at most 72 hours away.
                let Some(end) = end_unix else {
                    return Err("a pause must have an end".to_owned());
                };
                if *end > now_unix + i64::from(*PAUSE_HOURS.end()) * 3600 + 60 {
                    return Err(format!(
                        "a pause of more than {} hours is not allowed",
                        PAUSE_HOURS.end()
                    ));
                }
                plain(Write::PauseStart {
                    end_unix: Some(*end),
                })
            }
            Self::Write(Write::VacationPlan {
                start_unix,
                end_unix,
            }) => {
                if *end_unix > *start_unix + i64::from(VACATION_DAYS_MAX) * 86_400 + 60 {
                    return Err(format!(
                        "a vacation of more than {VACATION_DAYS_MAX} days is not allowed"
                    ));
                }
                plain(Write::VacationPlan {
                    start_unix: *start_unix,
                    end_unix: *end_unix,
                })
            }
            Self::Write(write) | Self::Named { write, .. } => plain(write.clone()),
            Self::PauseFor { hours } => plain(Write::PauseStart {
                end_unix: Some(now_unix + i64::from(*hours) * 3600),
            }),
            Self::PauseForSeconds { seconds } => plain(Write::PauseStart {
                end_unix: Some(now_unix + i64::try_from(*seconds).unwrap_or(i64::MAX / 2)),
            }),
            Self::VacationFor { days: 0 } => Ok(Some(Resolved {
                write: Write::VacationNow,
                open_vacation: true,
                more: 0,
            })),
            Self::VacationFor { days } => {
                let start = (now_unix + 60 + 59).div_euclid(60) * 60;
                plain(Write::VacationPlan {
                    start_unix: start,
                    end_unix: start + i64::from(*days) * 86_400,
                })
            }
            Self::HomeNowZone => {
                if reads.zones.is_empty() {
                    return Err("the controller has no zone to heat".to_owned());
                }
                let mut rooms: Vec<i64> = Vec::new();
                for zone in &reads.zones {
                    for room in &zone.rooms {
                        if !rooms.contains(room) {
                            rooms.push(*room);
                        }
                    }
                }
                if rooms.is_empty() {
                    return Err("the zones have no rooms: home now has nothing to heat".into());
                }
                plain(Write::HomeNow { rooms })
            }
            Self::MarkAlarmsRead => {
                let unread: Vec<i64> = reads
                    .alarms
                    .iter()
                    .filter(|a| a.is_unread())
                    .map(|a| a.id)
                    .collect();
                Ok(unread.first().map(|id| Resolved {
                    write: Write::AlarmRead {
                        id: *id,
                        read: true,
                    },
                    open_vacation: false,
                    more: unread.len() - 1,
                }))
            }
        }
    }
}

/// Is the controller what `write` asks for already? Then nothing is sent. (The client would
/// refuse some of these, a second "home now" or a second boost; here it is a quiet no-op.)
#[must_use]
pub fn already_so(write: &Write, reads: &Reads) -> bool {
    match write {
        // A pause that runs is on, whatever its end.
        Write::PauseStart { .. } => mode_is(reads, &ModeKind::Pause, true),
        // A vacation that is planned or running is on.
        Write::VacationNow | Write::VacationPlan { .. } => reads
            .mode(&ModeKind::Vacation)
            .is_some_and(|m| m.is_active() || m.is_planned()),
        // Everything else: what a read taken after the write would show, the read before shows.
        other => other.verify(reads) == Verdict::TookEffect,
    }
}

/// The context a write is planned in: the reads, the real time now.
#[must_use]
pub fn context(reads: &Reads, now_unix: i64, open_vacation: bool) -> Context {
    let mut ctx = Context::new(reads.clone(), now_unix);
    ctx.allow_open_ended_vacation = open_vacation;
    ctx
}

/// `Schedule` or `Manual` from a select's payload.
#[must_use]
pub fn regulation_of(text: &str) -> Option<RegulationType> {
    match text.trim() {
        "Schedule" => Some(RegulationType::Schedule),
        "Manual" => Some(RegulationType::Manual),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use danfoss_link::testing::House;

    fn reads() -> Reads {
        use danfoss_link::model::{HouseMode, Zone};
        let (house, _) = House::from_survey(&House::survey_dir()).expect("the survey");
        let mut reads = Reads::empty(1_000);
        reads.modes = house
            .modes
            .iter()
            .map(|m| HouseMode::from_json(m).unwrap())
            .collect();
        reads.zones = house
            .zones
            .iter()
            .map(|z| Zone::from_json(z).unwrap())
            .collect();
        reads
    }

    #[test]
    fn the_bridges_own_limits() {
        for hours in [0, 73, 1000] {
            assert!(Wanted::PauseFor { hours }.check_local().is_err(), "{hours}");
        }
        for hours in [1, 2, 72] {
            assert!(Wanted::PauseFor { hours }.check_local().is_ok(), "{hours}");
        }
        assert!(Wanted::VacationFor { days: 61 }.check_local().is_err());
        for days in [0, 1, 60] {
            assert!(Wanted::VacationFor { days }.check_local().is_ok(), "{days}");
        }
        assert!(
            Wanted::Write(Write::PauseTemperature { celsius: 7.0 })
                .check_local()
                .is_err()
        );
    }

    #[test]
    fn a_pause_is_now_plus_its_length_and_a_vacation_starts_a_whole_minute_ahead() {
        let reads = reads();
        let now = 1_700_000_017;
        let pause = Wanted::PauseFor { hours: 3 }
            .resolve(&reads, now)
            .unwrap()
            .unwrap();
        assert_eq!(
            pause.write,
            Write::PauseStart {
                end_unix: Some(now + 3 * 3600)
            }
        );
        let plan = Wanted::VacationFor { days: 3 }
            .resolve(&reads, now)
            .unwrap()
            .unwrap();
        let Write::VacationPlan {
            start_unix,
            end_unix,
        } = plan.write
        else {
            panic!("{plan:?}")
        };
        assert_eq!(start_unix % 60, 0);
        assert!((now + 60..now + 120).contains(&start_unix), "{start_unix}");
        assert_eq!(end_unix, start_unix + 3 * 86_400);
        let open = Wanted::VacationFor { days: 0 }
            .resolve(&reads, now)
            .unwrap()
            .unwrap();
        assert_eq!(open.write, Write::VacationNow);
        assert!(open.open_vacation);
    }

    #[test]
    fn home_now_takes_the_rooms_of_the_zone_and_refuses_an_empty_one() {
        let mut reads = reads();
        let resolved = Wanted::HomeNowZone.resolve(&reads, 0).unwrap().unwrap();
        let Write::HomeNow { rooms } = resolved.write else {
            panic!()
        };
        assert_eq!(rooms.len(), 8);
        reads.zones[0].rooms.clear();
        assert!(
            Wanted::HomeNowZone
                .resolve(&reads, 0)
                .unwrap_err()
                .contains("no rooms")
        );
        reads.zones.clear();
        assert!(Wanted::HomeNowZone.resolve(&reads, 0).is_err());
    }

    #[test]
    fn already_so_is_the_controller_showing_it_before_the_write() {
        let mut reads = reads();
        assert!(already_so(&Write::BoostStop, &reads));
        assert!(!already_so(&Write::BoostStart, &reads));
        assert!(already_so(&Write::PauseResume, &reads));
        assert!(!already_so(
            &Write::PauseStart { end_unix: Some(5) },
            &reads
        ));
        assert!(already_so(&Write::VacationCancel, &reads));
        assert!(already_so(&Write::HomeNowStop, &reads));
        reads.modes[2].state = Some(danfoss_link::model::ModeState::Active);
        assert!(already_so(&Write::PauseStart { end_unix: Some(5) }, &reads));
        assert!(!already_so(&Write::PauseResume, &reads));
        reads.modes[1].state = Some(danfoss_link::model::ModeState::Planned);
        assert!(already_so(&Write::VacationNow, &reads));
        assert!(!already_so(&Write::VacationCancel, &reads));
    }

    #[test]
    fn schedule_edits_have_a_key_for_each_set_of_days_and_never_share_one_with_a_mode() {
        use danfoss_link::model::{WeekSchedule, Weekday};
        let zone = |days: Vec<Weekday>| {
            Wanted::Write(Write::ZoneSchedule {
                schedule: WeekSchedule::default(),
                days,
            })
        };
        let room = |room: i64, days: Vec<Weekday>| {
            Wanted::Write(Write::RoomSchedule {
                room,
                schedule: WeekSchedule::default(),
                days,
            })
        };
        let monday = zone(vec![Weekday::Monday]);
        let tuesday = zone(vec![Weekday::Tuesday]);
        assert_ne!(monday.key(), tuesday.key());
        assert_eq!(monday.key(), zone(vec![Weekday::Monday]).key());
        // The order of the days does not matter, the set does.
        assert_eq!(
            zone(vec![Weekday::Saturday, Weekday::Sunday]).key(),
            zone(vec![Weekday::Sunday, Weekday::Saturday]).key()
        );
        assert_ne!(monday.key(), zone(Weekday::ALL[..5].to_vec()).key());
        assert_ne!(monday.key(), ControlKey::ZoneMode);
        assert_ne!(
            room(3, vec![Weekday::Monday]).key(),
            ControlKey::RoomMode(3)
        );
        assert_ne!(
            room(3, vec![Weekday::Monday]).key(),
            room(4, vec![Weekday::Monday]).key()
        );
        assert_ne!(room(3, vec![Weekday::Monday]).key(), monday.key());
        // A named write is the same control as the plain one.
        let named = Wanted::Named {
            what: "set the living zone's Monday to away all day".to_owned(),
            write: Write::ZoneSchedule {
                schedule: WeekSchedule::default(),
                days: vec![Weekday::Monday],
            },
        };
        assert_eq!(named.key(), monday.key());
        assert_eq!(
            named.describe(),
            "set the living zone's Monday to away all day"
        );
        assert!(named.check_local().is_ok());
        assert!(monday.check_local().is_ok());
        assert_eq!(mask_days(days_mask(&Weekday::ALL)), Weekday::ALL.to_vec());
        assert_eq!(room(3, vec![]).key().room(), Some(3));
    }

    #[test]
    fn every_control_has_one_key_and_a_flood_for_one_room_shares_it() {
        let a = Wanted::Write(Write::RoomTarget {
            room: 3,
            celsius: 20.0,
        });
        let b = Wanted::Write(Write::RoomTarget {
            room: 3,
            celsius: 21.0,
        });
        assert_eq!(a.key(), b.key());
        let home = Wanted::Write(Write::RoomTemperatures {
            room: 3,
            at_home: Some(21.0),
            away: None,
            manual: None,
        });
        let away = Wanted::Write(Write::RoomTemperatures {
            room: 3,
            at_home: None,
            away: Some(17.0),
            manual: None,
        });
        assert_ne!(
            home.key(),
            away.key(),
            "two temperatures are not one control"
        );
        assert_eq!(Wanted::PauseFor { hours: 2 }.key(), ControlKey::Pause);
        assert_eq!(Wanted::Write(Write::PauseResume).key(), ControlKey::Pause);
    }
}
