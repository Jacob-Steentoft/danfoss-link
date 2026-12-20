//! Everything the controller can be told, as typed, checked, dry-runnable [`Write`]s.
//!
//! ```text
//!   Write ──request(&Context)──► PlannedRequest   (pure: method, path, JSON body; nothing is sent)
//!   Client::apply(&Write, &Context) ──► sends exactly that request once ──► Applied
//!   Write::verify(&Snapshot) ──► Verdict          (read back: took effect / not yet / contradicted)
//!   Write::undo(&Snapshot)   ──► Option<Write>    (what restores the state `before`)
//! ```
//!
//! **Where each body comes from.** Every body is the reference integration's
//! (`Ole-JH/ha-danfoss-link` v0.5.0, MIT; `custom_components/danfoss_link/...`), cited in the
//! variant's documentation as `file:line`. The mark in each
//! variant says how sure its shape is: **live** (the reference's notes say it was tried on a real
//! controller), **code** (the reference sends it; no live note), **guess** (nothing in the
//! reference writes it; the shape is by analogy).
//!
//! **Validation** happens in [`Write::request`], before anything is sent, against what earlier
//! reads said ([`Context`]): temperatures within the room's (or setting's) own limits and on the
//! 0.5 degree step (the reference's step for every temperature control, `climate.py:48`,
//! `number.py:65`; the controller's own step is unknown), schedules valid and on the 15 minute
//! grid with only the states the controller's schema allows (`AtHome`, `Away`), ids that exist,
//! times in the future and in order, and the refusals the controller is known to make (a
//! living-zone room's mode cannot be changed on the room; a pause cannot have a start time).
//!
//! **Boost** ([`Write::BoostStart`], [`Write::BoostStop`]) is the ventilation unit's boost: it works
//! (confirmed at the unit) and touches no room. **The pause temperature**
//! ([`Write::PauseTemperature`]) can be written but not cleanly undone: it raises every room's
//! lowest allowed target and writing the old value back does not lower it again (seen on firmware 4.2.1797).

mod apply;
mod check;
mod context;
mod plan;

pub use apply::{Answer, Applied};
pub use check::Verdict;
pub use context::{Clock, Context, Needs, Snapshot, TimeKeys};
pub use plan::{Invalid, PlannedRequest, SCHEDULE_STEP_SECONDS, TEMPERATURE_STEP};

use crate::model::{RoomMode, WeekSchedule, Weekday};

/// Schedule or Manual: the two ways a room (or the living zone) is regulated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RegulationType {
    /// Follow the weekly schedule.
    Schedule,
    /// Hold the manual temperature until told otherwise.
    Manual,
}

impl RegulationType {
    /// The text the controller uses.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Schedule => "Schedule",
            Self::Manual => "Manual",
        }
    }

    /// The other one.
    pub fn opposite(self) -> Self {
        match self {
            Self::Schedule => Self::Manual,
            Self::Manual => Self::Schedule,
        }
    }

    /// From what a read said (`None` for anything but `Schedule` or `Manual`).
    pub fn from_mode(mode: &RoomMode) -> Option<Self> {
        match mode {
            RoomMode::Schedule => Some(Self::Schedule),
            RoomMode::Manual => Some(Self::Manual),
            _ => None,
        }
    }
}

/// How much harm a write can do, for logs and for deciding what needs a second confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Danger {
    /// Changes one number now, or a flag, and is easy to see and to put back.
    Harmless,
    /// Changes the plan or the mode of one room (or a chosen few).
    OneRoom,
    /// Changes the plan or the mode of many rooms or of the whole house, but does not by itself
    /// lower the heating below what the house is set to.
    WholeHouse,
    /// Changes the ventilation unit only (boost); no room's heating is touched.
    VentilationOnly,
    /// Whole house, and leaves a change that cannot be put back from here (the pause temperature:
    /// it raises every room's lowest allowed target for good).
    LastingChange,
    /// Can leave the house (or an output) cold until somebody notices.
    CanLeaveHouseCold,
    /// Never seen working anywhere; the answer and the effect are unknown.
    Experimental,
}

impl Danger {
    /// A short plain label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Harmless => "harmless",
            Self::OneRoom => "one room",
            Self::WholeHouse => "whole house",
            Self::VentilationOnly => {
                "ventilation only (the unit's boost; no room's heating changes)"
            }
            Self::LastingChange => "whole house, leaves a lasting change",
            Self::CanLeaveHouseCold => "can leave the house cold",
            Self::Experimental => "experimental",
        }
    }

    /// Does sending need a second, deliberate confirmation (the tool's `--i-know`)?
    pub fn needs_confirmation(self) -> bool {
        matches!(
            self,
            Self::CanLeaveHouseCold | Self::Experimental | Self::LastingChange
        )
    }
}

/// One thing the controller can be told. See the [module documentation](self).
#[derive(Debug, Clone, PartialEq)]
pub enum Write {
    /// A room's target temperature now. In `Schedule` mode a temporary override until the next
    /// period; in `Manual` mode it also becomes the manual temperature.
    /// `PATCH /api/rooms/{room}` `{"id", "setpoint": {"temperature"}}` (`coordinator.py:307`;
    /// **live**; what [`Client::set_room_setpoint`](crate::Client::set_room_setpoint) sends).
    RoomTarget { room: i64, celsius: f64 },

    /// The temperatures a room's plan uses: `at_home` for every `AtHome` period, `away` for every
    /// `Away` period, `manual` in manual mode. Any subset (at least one).
    /// `PATCH /api/rooms/{room}` `{"id", "regulation": {"atHomeSetpoint", "awaySetpoint",
    /// "manualSetpoint"}}` (`number.py:96-99`, `coordinator.py:283-315`; the reference sends one
    /// key per request and never writes `manualSetpoint`; all three, and several keys in one
    /// request, are accepted on firmware 4.2.1797).
    RoomTemperatures {
        room: i64,
        at_home: Option<f64>,
        away: Option<f64>,
        manual: Option<f64>,
    },

    /// Switch one room between `Schedule` and `Manual`. **The controller refuses this for a room
    /// in the living zone** (reference protocol.md:270-274; refused here as well, before sending).
    /// `PATCH /api/rooms/{room}` `{"id", "regulation": {"type"}}` (`entity.py:88-92`; **live**).
    RoomMode { room: i64, mode: RegulationType },

    /// Replace the weekly schedule of one room **outside the living zone** (those rooms share the
    /// zone's schedule: use [`Write::ZoneSchedule`]), for these days. Each day replaces the
    /// whole day.
    /// `PATCH /api/rooms/{room}` `{"id", "schedule": {"monday": [period, ...]}}`
    /// (`coordinator.py:253`, `climate.py:129-131`, `schedule.py:121-126`; all seven days in one
    /// request are accepted on firmware 4.2.1797).
    RoomSchedule {
        room: i64,
        schedule: WeekSchedule,
        days: Vec<Weekday>,
    },

    /// Switch every room of the living zone between `Schedule` and `Manual`.
    /// `PATCH /api/zones/living` `{"name": "Living", "regulationType"}` (`entity.py:81-85`; **live**).
    ZoneMode { mode: RegulationType },

    /// Replace the living zone's weekly schedule, for these days (all its rooms follow it).
    /// `PATCH /api/zones/living` `{"name": "Living", "schedule": {...}}` (`climate.py:125-127`;
    /// **live**).
    ZoneSchedule {
        schedule: WeekSchedule,
        days: Vec<Weekday>,
    },

    /// "Home now": the chosen rooms heat to their at-home temperature until ended.
    /// `PUT /api/modes/athome` `{"type": "AtHome", "state": "Active", "rooms": [..]}`
    /// (`coordinator.py:377-382`; **live**). `rooms` is required by the controller.
    HomeNow { rooms: Vec<i64> },

    /// End "home now" for every room.
    /// `PUT /api/modes/athome` `{"type": "AtHome", "state": "Inactive"}` (`coordinator.py:376`;
    /// **live**).
    HomeNowStop,

    /// Start a vacation now with no end (the whole house uses the vacation temperature until
    /// [`Write::VacationCancel`]).
    /// `PUT /api/modes/vacation` `{"type": "Vacation", "state": "Active"}` (`select.py:177-179`;
    /// **code**, the house-mode select).
    VacationNow,

    /// Plan a vacation from `start_unix` to `end_unix` (real moments; see [`Clock`] for how they
    /// reach the controller's clock). The controller shows it as `Planned` until the start, and
    /// planning ends an active "home now" (which is not restored).
    /// `PUT /api/modes/vacation` `{"type": "Vacation", "state": "Active", "startTime", "endTime"}`
    /// (`services.py:87-97`; **live**).
    VacationPlan { start_unix: i64, end_unix: i64 },

    /// Cancel or end a vacation, planned or running.
    /// `PUT /api/modes/vacation` `{"type": "Vacation", "state": "Inactive"}` (`services.py:100-106`;
    /// **live**).
    VacationCancel,

    /// Pause the heating of the **whole house** (every room, manual ones too, goes to the pause
    /// temperature) until `end_unix` (a real moment) or until resumed. The controller cannot plan a
    /// pause for later (`startTime` is refused, reference protocol.md:410-414). A controller with
    /// `limitPauseDuration: true` limits how long a pause may last, so an open-ended pause is
    /// refused here unless the [`Context`] allows it. A controller with a ventilation unit or heat
    /// pump connected refuses a pause with no end. `PUT /api/modes/pause` `{"type": "Pause",
    /// "state": "Active"[, "endTime"]}` (`coordinator.py:443-446`; **live**).
    PauseStart { end_unix: Option<i64> },

    /// End a pause. `PUT /api/modes/pause` `{"type": "Pause", "state": "Inactive"}`
    /// (`select.py:143-147`; **live**).
    PauseResume,

    /// Start the **ventilation unit's boost** (confirmed at the unit): the
    /// controller gives it two hours by itself (the answer has `startTime` and `endTime`), the house
    /// state then reads `"AtHome, Boost"`, and no room's mode, state or target changes.
    /// `PUT /api/modes/boost` `{"type": "Boost", "state": "Active"}`.
    BoostStart,

    /// Stop the ventilation unit's boost.
    /// `PUT /api/modes/boost` `{"type": "Boost", "state": "Inactive"}`.
    BoostStop,

    /// The temperature every room uses during a vacation.
    /// `PATCH /api/settings/temperature` `{"vacationTemperature": {"setpoint"}}`
    /// (`number.py:123-126`; **code**, no live note).
    VacationTemperature { celsius: f64 },

    /// The temperature every room uses during a pause (6 on firmware 4.2.1797, range 4 to 10).
    /// `PATCH /api/settings/temperature` `{"pauseTemperature": {"setpoint"}}` works (seen), **but
    /// every room's `minSetpoint` rises to it and stays up when the old value is written back**: no
    /// undo.
    PauseTemperature { celsius: f64 },

    /// Mark an alarm read or unread. `PATCH /api/alarms/{id}` `{"isRead", "id"}`
    /// (`coordinator.py:451`; **code**, the app does the same). There is no delete.
    AlarmRead { id: i64, read: bool },

    /// Switch an on/off device (a plug or relay). Not seen on firmware 4.2.1797 (it has none);
    /// the shape is the reference's (**live** on another controller).
    /// `PATCH /api/onoffdevices/{id}` `{"id", "state": "On"|"Off"}` (`switch.py:77-82`). A device
    /// that is a floor-heating relay switched off is a cold floor.
    DeviceSwitch { id: i64, on: bool },
}

impl Write {
    /// A schedule write for all seven days of a room.
    pub fn room_schedule(room: i64, schedule: WeekSchedule) -> Self {
        Self::RoomSchedule {
            room,
            schedule,
            days: Weekday::ALL.to_vec(),
        }
    }

    /// A schedule write for all seven days of the living zone.
    pub fn zone_schedule(schedule: WeekSchedule) -> Self {
        Self::ZoneSchedule {
            schedule,
            days: Weekday::ALL.to_vec(),
        }
    }

    /// How much harm it can do.
    pub fn danger(&self) -> Danger {
        match self {
            Self::RoomTarget { .. } | Self::AlarmRead { .. } => Danger::Harmless,
            Self::RoomTemperatures { .. } | Self::RoomMode { .. } | Self::RoomSchedule { .. } => {
                Danger::OneRoom
            }
            Self::HomeNow { rooms } if rooms.len() == 1 => Danger::OneRoom,
            Self::HomeNow { .. }
            | Self::HomeNowStop
            | Self::ZoneMode { .. }
            | Self::ZoneSchedule { .. }
            | Self::VacationPlan { .. }
            | Self::VacationCancel
            | Self::PauseResume
            | Self::VacationTemperature { .. } => Danger::WholeHouse,
            Self::VacationNow | Self::PauseStart { .. } | Self::DeviceSwitch { .. } => {
                Danger::CanLeaveHouseCold
            }
            Self::BoostStart | Self::BoostStop => Danger::VentilationOnly,
            Self::PauseTemperature { .. } => Danger::LastingChange,
        }
    }

    /// One plain line saying what it does (ids, not names: for logs).
    pub fn describe(&self) -> String {
        fn days(d: &[Weekday]) -> String {
            if d.len() == 7 {
                "all days".into()
            } else {
                d.iter().map(|d| d.key()).collect::<Vec<_>>().join(", ")
            }
        }
        match self {
            Self::RoomTarget { room, celsius } => {
                format!("room {room}: heat to {celsius} degrees now")
            }
            Self::RoomTemperatures {
                room,
                at_home,
                away,
                manual,
            } => {
                let mut parts = Vec::new();
                if let Some(t) = at_home {
                    parts.push(format!("at-home {t}"));
                }
                if let Some(t) = away {
                    parts.push(format!("away {t}"));
                }
                if let Some(t) = manual {
                    parts.push(format!("manual {t}"));
                }
                format!("room {room}: plan temperatures {}", parts.join(", "))
            }
            Self::RoomMode { room, mode } => {
                format!("room {room}: switch to {}", mode.as_str())
            }
            Self::RoomSchedule { room, days: d, .. } => {
                format!("room {room}: replace the weekly schedule ({})", days(d))
            }
            Self::ZoneMode { mode } => {
                format!("living zone: switch every room in it to {}", mode.as_str())
            }
            Self::ZoneSchedule { days: d, .. } => {
                format!("living zone: replace the weekly schedule ({})", days(d))
            }
            Self::HomeNow { rooms } => format!("home now for rooms {rooms:?}"),
            Self::HomeNowStop => "end home now".into(),
            Self::VacationNow => "start a vacation now, no end".into(),
            Self::VacationPlan {
                start_unix,
                end_unix,
            } => {
                format!("plan a vacation from {start_unix} to {end_unix} (unix seconds, real time)")
            }
            Self::VacationCancel => "cancel the vacation".into(),
            Self::PauseStart { end_unix: Some(e) } => {
                format!("pause the heating of the whole house until {e} (unix seconds, real time)")
            }
            Self::PauseStart { end_unix: None } => {
                "pause the heating of the whole house until resumed".into()
            }
            Self::PauseResume => "resume the heating after a pause".into(),
            Self::BoostStart => "start the ventilation unit's boost (the controller gives it two hours; no room's heating changes)".into(),
            Self::BoostStop => "stop the ventilation unit's boost".into(),
            Self::VacationTemperature { celsius } => {
                format!("set the vacation temperature to {celsius} degrees")
            }
            Self::PauseTemperature { celsius } => {
                format!(
                    "set the pause temperature to {celsius} degrees (whole house; it raises every room's lowest allowed target to it and writing the old value back does not lower them again)"
                )
            }
            Self::AlarmRead { id, read } => format!(
                "alarm {id}: mark as {}",
                if *read { "read" } else { "unread" }
            ),
            Self::DeviceSwitch { id, on } => {
                format!(
                    "on/off device {id}: switch {}",
                    if *on { "on" } else { "off" }
                )
            }
        }
    }

    /// The reads this write is planned, verified and undone from.
    pub fn needs(&self) -> Needs {
        let mut n = Needs::default();
        match self {
            Self::RoomTarget { .. } | Self::RoomTemperatures { .. } => {
                n.rooms = true;
            }
            Self::RoomMode { .. } => {
                n.rooms = true;
                n.zones = true;
                n.modes = true;
            }
            Self::RoomSchedule { room, .. } => {
                n.rooms = true;
                n.room_details = vec![*room];
            }
            Self::ZoneMode { .. } => {
                n.rooms = true;
                n.zones = true;
                n.modes = true;
            }
            Self::ZoneSchedule { .. } => {
                n.rooms = true;
                n.zones = true;
            }
            Self::HomeNow { .. } => {
                n.rooms = true;
                n.modes = true;
            }
            Self::HomeNowStop
            | Self::VacationNow
            | Self::VacationPlan { .. }
            | Self::VacationCancel
            | Self::PauseStart { .. }
            | Self::PauseResume
            | Self::BoostStart
            | Self::BoostStop => n.modes = true,
            Self::VacationTemperature { .. } | Self::PauseTemperature { .. } => n.settings = true,
            Self::AlarmRead { .. } => n.alarms = true,
            Self::DeviceSwitch { .. } => n.devices = true,
        }
        n
    }
}
