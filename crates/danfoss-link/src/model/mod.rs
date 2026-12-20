//! Typed, tolerant views of everything the controller lets a client read. (The writes are in
//! [`crate::control`], which builds on these types.)
//!
//! * [`enums`]: every enumerated text, each with `Other(text)` so that an unknown value is
//!   kept and shown, never an error.
//! * [`time`]: `hh:mm:ss` and `d.hh:mm:ss` spans, timestamps with or without a zone, and the
//!   controller's clock offset (the caller passes "now"; nothing here reads a clock).
//! * [`schedule`]: weekly schedules, with validation and "what state is it at 07:30 on Tuesday".
//! * [`RoomDetail`], [`SystemInfo`], [`SystemStatus`], [`HouseMode`], [`Zone`],
//!   [`TemperatureSettings`], [`OnOffDevice`], [`ApiVersions`], [`Alarm`].
//! * [`Overview`]: the poll in one call.
//!
//! **How tolerant it is.** Each type keeps the JSON it was made from in `raw`. A field that is
//! missing, `null` or of the wrong type is `None` (never an error); a number or boolean where
//! text is expected is turned into text. The only errors are about the thing itself: an object
//! that is not an object, a room or alarm without an integer `id`, a mode without a `type`, a
//! zone without a `name`. In a list such an item is **skipped and reported** ([`Skipped`]) and
//! the good ones are returned ([`Listing`]).
//!
//! These types are separate from [`crate::Room`], the type of the floor-heating client.

pub mod alarm;
pub mod alarm_texts;
pub mod enums;
pub mod house;
pub mod room;
pub mod schedule;
pub mod time;
pub(crate) mod util;

mod overview;
mod reads;

pub use alarm::{Alarm, AlarmNode, AlarmRoom};
pub use enums::{
    AlarmLevel, HouseState, ModeKind, ModeState, OnOffState, PeriodState, RegulationState,
    RoomMode, RoomState, SetpointType, TemperatureScale, Weekday, ZoneName,
};
pub use house::{
    ApiVersions, HouseMode, OnOffDevice, SetpointRange, SystemInfo, SystemStatus,
    TemperatureSettings, Zone,
};
pub use overview::Overview;
pub use room::{FloorSetpoint, RoomDetail, RoomRegulation, RoomSetpoint};
pub use schedule::{DayProblem, DaySchedule, Period, WeekSchedule};
pub use time::{
    ClockOffset, LocalDateTime, TimeSpan, Timestamp, ZoneMark, eu_summer_time_change_between,
};

use crate::error::Error;
use serde_json::Value;

/// An item of a list that could not be read, so it is not in the result.
#[derive(Debug, Clone, PartialEq)]
pub struct Skipped {
    /// Its place in the controller's list (from 0).
    pub index: usize,
    /// What was wrong, in a sentence.
    pub reason: String,
    /// The item as the controller sent it.
    pub raw: Value,
}

/// The readable items of a list, and the ones that were skipped.
#[derive(Debug, Clone, PartialEq)]
pub struct Listing<T> {
    pub items: Vec<T>,
    pub skipped: Vec<Skipped>,
}

impl<T> Default for Listing<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            skipped: Vec::new(),
        }
    }
}

impl<T> Listing<T> {
    /// Did every item parse?
    pub fn is_complete(&self) -> bool {
        self.skipped.is_empty()
    }
}

/// A list answer (`null` is an empty list; anything but a list is an error).
pub(crate) fn parse_list<T>(
    content: &Value,
    what: &str,
    read: impl Fn(&Value) -> Result<T, String>,
) -> Result<Listing<T>, Error> {
    let items = match content {
        Value::Null => return Ok(Listing::default()),
        Value::Array(items) => items,
        other => {
            return Err(Error::Protocol(format!(
                "the {what} is not a list but {}",
                util::kind(other)
            )));
        }
    };
    let mut out = Listing::default();
    for (index, item) in items.iter().enumerate() {
        match read(item) {
            Ok(t) => out.items.push(t),
            Err(reason) => out.skipped.push(Skipped {
                index,
                reason,
                raw: item.clone(),
            }),
        }
    }
    Ok(out)
}

/// A single-object answer.
pub(crate) fn parse_one<T>(
    content: &Value,
    what: &str,
    read: impl Fn(&Value) -> Result<T, String>,
) -> Result<T, Error> {
    read(content).map_err(|why| Error::Protocol(format!("the {what} is not as expected: {why}")))
}
