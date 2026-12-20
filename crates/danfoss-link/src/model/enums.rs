//! Every enumerated text the controller sends, as an enum that **cannot fail to parse**: a value
//! the crate has no name for becomes `Other(text)` and is kept and shown.
//!
//! Each enum has `KNOWN` (the texts that have a name), `from_text`, `as_str`, `is_known`, and
//! `Display`. Each variant says whether it was seen on a controller (firmware 4.2.1797) or
//! comes only from the reference integration.

use std::fmt;

/// Defines an open enum: the listed variants plus `Other(String)`.
macro_rules! open_enum {
    (
        $(#[$meta:meta])*
        $name:ident {
            $( $(#[$vmeta:meta])* $variant:ident = $text:literal ),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub enum $name {
            $( $(#[$vmeta])* $variant, )+
            /// A value this crate has no name for; the text exactly as the controller sent it.
            Other(String),
        }

        impl $name {
            /// The texts that have a variant.
            pub const KNOWN: &'static [&'static str] = &[$($text),+];

            /// The variant for this text; anything unknown is `Other`.
            pub fn from_text(text: &str) -> Self {
                match text {
                    $( $text => Self::$variant, )+
                    other => Self::Other(other.to_owned()),
                }
            }

            /// The text as the controller writes it.
            pub fn as_str(&self) -> &str {
                match self {
                    $( Self::$variant => $text, )+
                    Self::Other(text) => text,
                }
            }

            /// Is this a value that has its own variant (not `Other`)?
            pub fn is_known(&self) -> bool {
                !matches!(self, Self::Other(_))
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl From<&str> for $name {
            fn from(text: &str) -> Self {
                Self::from_text(text)
            }
        }
    };
}

open_enum! {
    /// What the house as a whole is doing (`currentState` in `/api/system/status`, and the
    /// state of a period in the system schedule).
    HouseState {
        /// Seen on firmware 4.2.1797.
        AtHome = "AtHome",
        /// Seen on firmware 4.2.1797, in schedule periods.
        Away = "Away",
        /// Seen on firmware 4.2.1797, in schedule periods.
        Asleep = "Asleep",
        /// Seen on firmware 4.2.1797 during an open-ended vacation: `currentState` `Vacation`
        /// (**not** while a vacation is only planned).
        Vacation = "Vacation",
        /// Seen on firmware 4.2.1797 while a pause runs: `currentState` is `Pause`.
        Pause = "Pause",
        /// Seen on firmware 4.2.1797, but only as a **second part**: `"AtHome, Boost"`.
        Boost = "Boost",
        /// Seen on firmware 4.2.1797: `currentState` while the living zone is on Manual.
        Manual = "Manual",
    }
}

open_enum! {
    /// How a room or a zone is regulated (`mode` and `regulation.type` of a room,
    /// `regulationType` of a zone).
    RoomMode {
        /// Seen on firmware 4.2.1797.
        Schedule = "Schedule",
        /// Seen on firmware 4.2.1797.
        Manual = "Manual",
        /// Reference only (a note about the `mode` field).
        AtHome = "AtHome",
        /// Seen on firmware 4.2.1797: a room's `mode` while a pause runs, **also for a
        /// room on `Manual`** (its `regulation.type` stays as it was). Never a `regulation.type`.
        Pause = "Pause",
        /// Seen on firmware 4.2.1797: a room's `mode` during an open-ended vacation.
        Vacation = "Vacation",
    }
}

open_enum! {
    /// What a room's regulation is doing right now (`regulationState`).
    RegulationState {
        /// Seen on firmware 4.2.1797.
        Heating = "Heating",
        /// Seen on firmware 4.2.1797.
        Deadband = "Deadband",
        /// Reference only (its own stand-in).
        Idle = "Idle",
    }
}

open_enum! {
    /// The type of a room's current setpoint (`setpoint.type`).
    SetpointType {
        /// Seen on firmware 4.2.1797.
        Adjustable = "Adjustable",
        /// During a pause every room's setpoint is `Fixed` (at the pause temperature; seen on
        /// firmware 4.2.1797). Such a target cannot be changed while the pause runs: see
        /// [`Write::RoomTarget`](crate::control::Write::RoomTarget).
        Fixed = "Fixed",
    }
}

open_enum! {
    /// A room's `state`.
    ///
    /// **`Vacation` means "a vacation is planned or running", not "this room is on the vacation
    /// temperature".** Every room's `state` is `Vacation` as soon as a vacation is *planned*
    /// (even a month ahead), while the targets and the house's `currentState` are
    /// unchanged. `Pause`, on the other hand, comes together with the pause temperature.
    RoomState {
        /// Seen on firmware 4.2.1797.
        Normal = "Normal",
        /// Reference only.
        AtHome = "AtHome",
        /// Seen on firmware 4.2.1797: every room, for as long as a pause runs.
        Pause = "Pause",
        /// Seen on firmware 4.2.1797: every room, from the moment a vacation is planned
        /// (even a month ahead) until it ends or is cancelled; targets are unchanged by it.
        Vacation = "Vacation",
    }
}

open_enum! {
    /// A room's `zone`.
    ZoneName {
        /// Seen on firmware 4.2.1797: the living zone.
        Living = "Living",
        /// Seen on firmware 4.2.1797: the room is in no zone (written `"None"`).
        NoZone = "None",
    }
}

open_enum! {
    /// Which house mode an entry in `/api/modes` is (`type`).
    ModeKind {
        /// Seen on firmware 4.2.1797 ("home now" for chosen rooms).
        AtHome = "AtHome",
        /// Seen on firmware 4.2.1797.
        Vacation = "Vacation",
        /// Seen on firmware 4.2.1797.
        Pause = "Pause",
        /// Seen on firmware 4.2.1797 (it is listed, so the controller supports it).
        Boost = "Boost",
    }
}

open_enum! {
    /// Whether a house mode is on (`state` of a mode).
    ModeState {
        /// Seen on firmware 4.2.1797.
        Inactive = "Inactive",
        /// Seen on firmware 4.2.1797: home now and a pause, with `startTime` and
        /// `endTime` (local time on the controller's clock, no zone).
        Active = "Active",
        /// Seen on firmware 4.2.1797: a vacation that has not started yet.
        Planned = "Planned",
    }
}

open_enum! {
    /// How serious an alarm is (`level`).
    AlarmLevel {
        /// Seen on firmware 4.2.1797.
        Warning = "Warning",
        /// Seen on firmware 4.2.1797.
        Notice = "Notice",
        /// Reference only.
        Error = "Error",
        /// Reference only.
        Debug = "Debug",
    }
}

open_enum! {
    /// What a schedule period asks for (`state` of a period).
    PeriodState {
        /// Seen on firmware 4.2.1797 (room schedules, zone schedule, system schedule).
        AtHome = "AtHome",
        /// Seen on firmware 4.2.1797 (room schedules, zone schedule, system schedule).
        Away = "Away",
        /// Seen on firmware 4.2.1797, in the system schedule only (rooms use `AtHome`/`Away`).
        Asleep = "Asleep",
    }
}

open_enum! {
    /// The temperature scale (`temperatureScale` in `/api/settings/temperature`).
    TemperatureScale {
        /// Seen on firmware 4.2.1797, **spelled this way** (with a "c").
        Celcius = "Celcius",
    }
}

open_enum! {
    /// An on/off device's state.
    OnOffState {
        /// Reference only: not seen on a controller.
        On = "On",
        /// Reference only.
        Off = "Off",
    }
}

/// A day of the week. The controller writes them as the keys of a schedule, in lower case.
///
/// This one is a plain enum without `Other`: the seven days are fixed, and a key that is not a
/// day is kept by [`WeekSchedule`](super::WeekSchedule) as an ignored key instead of failing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Weekday {
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

impl Weekday {
    /// All seven, Monday first.
    pub const ALL: [Weekday; 7] = [
        Weekday::Monday,
        Weekday::Tuesday,
        Weekday::Wednesday,
        Weekday::Thursday,
        Weekday::Friday,
        Weekday::Saturday,
        Weekday::Sunday,
    ];

    /// The key the controller uses (`"monday"`).
    pub fn key(self) -> &'static str {
        match self {
            Weekday::Monday => "monday",
            Weekday::Tuesday => "tuesday",
            Weekday::Wednesday => "wednesday",
            Weekday::Thursday => "thursday",
            Weekday::Friday => "friday",
            Weekday::Saturday => "saturday",
            Weekday::Sunday => "sunday",
        }
    }

    /// The day for a schedule key (case does not matter).
    pub fn from_key(key: &str) -> Option<Weekday> {
        Self::ALL
            .into_iter()
            .find(|d| d.key().eq_ignore_ascii_case(key))
    }

    /// 0 for Monday to 6 for Sunday.
    pub fn index(self) -> usize {
        self as usize
    }
}

impl fmt::Display for Weekday {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_values_are_kept() {
        let x = HouseState::from_text("Party");
        assert_eq!(x, HouseState::Other("Party".into()));
        assert_eq!(x.as_str(), "Party");
        assert!(!x.is_known());
        assert_eq!(HouseState::from_text("Away"), HouseState::Away);
        assert_eq!(ZoneName::from_text("None"), ZoneName::NoZone);
        assert_eq!(ZoneName::NoZone.to_string(), "None");
    }

    #[test]
    fn every_known_text_round_trips() {
        for t in ModeState::KNOWN {
            assert_eq!(ModeState::from_text(t).as_str(), *t);
            assert!(ModeState::from_text(t).is_known());
        }
        for d in Weekday::ALL {
            assert_eq!(Weekday::from_key(d.key()), Some(d));
            assert_eq!(Weekday::ALL[d.index()], d);
        }
        assert_eq!(Weekday::from_key("someday"), None);
    }
}
