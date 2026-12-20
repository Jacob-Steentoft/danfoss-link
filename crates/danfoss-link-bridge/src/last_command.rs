//! Two read-only sensors on the house's device that tell the person who tapped what came of it:
//! **Last command** (object id `danfoss_last_command`) and **Last read** (`danfoss_last_read`).
//!
//! # Last command
//!
//! The outcome of the last command that came from Home Assistant (a switch, a number, a select,
//! the button, a thermostat's target). State, one of:
//!
//! | State | Meaning |
//! |---|---|
//! | `none` | No command since the bridge started (a restart says `none` again). |
//! | `done` | The command was carried out and the controller's read-back shows it (or the controller was so already). |
//! | `refused` | Not allowed: by the bridge's rules (a read-only bridge refuses everything), the controller's limits, or the controller itself said no. Nothing changed. |
//! | `not sent` | The controller could not be reached, or the command waited too long for its turn (it is never sent late), or the bridge has stopped. Nothing changed. |
//! | `not confirmed` | It was sent, and the controller does not show it (it may take a minute, or it ignored it), or the answer did not come back so it may or may not have happened. It is never sent again. |
//!
//! A command that was replaced by a newer one for the same control while it waited is **not**
//! shown: the newer one's outcome is what the person is waiting for. A command that waits is not
//! shown either until it has an outcome (the previous outcome stays).
//!
//! Attributes (`danfoss/_system/last_command_attributes`): `command` (the words the log uses,
//! "pause the heating for 2 hours"), `detail` (why, written to be acted on; empty when done), `at`
//! (UTC, ISO 8601, of the outcome). All three are empty strings for `none`.
//!
//! Only the last outcome is kept: in a burst of commands for different controls only the last to
//! come to an end is visible, and a thermostat target is "done" only when a poll after the write
//! shows it (about a minute at most), so a quicker command for a switch can come to an end before
//! it.
//!
//! # Last read
//!
//! A `timestamp` sensor: when the controller was last read successfully (the regular poll of the
//! rooms).
//!
//! # Availability
//!
//! Both follow the bridge's status only, not a topic of their own that goes `offline` when the
//! controller cannot be read: an unreachable controller is exactly when "not sent" and the age of
//! the last read have to be readable. They are declared as soon as the bridge has gone ahead,
//! before the first read.

use std::time::{SystemTime, UNIX_EPOCH};

use crabode_mqtt::entities::{Entities, RawEntity};
use serde_json::{Value, json};

use super::bridge::Snapshot;
use super::controls::{Done, Failed, Outcome};
use super::house::utc_text;
use super::ids::Naming;
use super::live_house::{Look, PLAIN, Place, config};

/// Who a request from Home Assistant is logged as (the handle's is "a program": its callers are
/// told of the outcome by the return value).
pub const HOME_ASSISTANT: &str = "Home Assistant";

/// The object ids.
pub const COMMAND_OBJECT: &str = "danfoss_last_command";
pub const READ_OBJECT: &str = "danfoss_last_read";

/// The outcome of a command, as the sensor says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandState {
    Done,
    Refused,
    NotSent,
    NotConfirmed,
}

impl CommandState {
    /// The state of the sensor.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Refused => "refused",
            Self::NotSent => "not sent",
            Self::NotConfirmed => "not confirmed",
        }
    }
}

/// What came of the last command (kept in the [`Snapshot`]).
#[derive(Debug, Clone, PartialEq)]
pub struct CommandReport {
    /// Counts up with every report, so one is shown once.
    pub seq: u64,
    pub state: CommandState,
    /// The words of the log: "pause the heating for 2 hours".
    pub command: String,
    /// Why, for a person; empty when done.
    pub detail: String,
    /// Seconds since 1970, UTC.
    pub at_unix: i64,
}

/// Seconds since 1970 of now (0 if the clock is before it).
#[must_use]
pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

fn capitalised(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// What a refusal says, for a person. The texts come from three places (this bridge, the client
/// of the controller, the controller); those written for the log or for the tool's user ("the
/// reference ends it with a request of its own") are put plainly here, the rest only start with a
/// capital. What the log says is not changed.
#[must_use]
pub fn refusal_detail(why: &str) -> String {
    if let Some(rest) = why.strip_prefix("the ")
        && let Some((kind, _)) = rest.split_once(" mode is running;")
    {
        let name = match kind {
            "Boost" => "ventilation boost",
            "Pause" => "pause",
            "Vacation" => "vacation",
            other => {
                return format!("The {other} mode is running. Turn it off first, then try again.");
            }
        };
        return format!("The {name} is running. Turn it off first, then try again.");
    }
    if why.starts_with("\"home now\" is already on") {
        return "Home now is already on. Turn it off first, then on again.".to_owned();
    }
    if why.starts_with("\"home now\" is on:") {
        return "Home now is on, and changing a room's mode would drop rooms out of it. Turn \
                home now off first."
            .to_owned();
    }
    if why.starts_with("the house is paused") {
        return "The heating is paused: the rooms are held at the pause temperature until the \
                pause ends."
            .to_owned();
    }
    if why.contains("is in the living zone") || why.contains("zone's schedule") {
        return "This room follows its zone: change the zone's mode or schedule instead."
            .to_owned();
    }
    if let Some(text) = why.strip_prefix("the controller refused it: ") {
        return format!("The controller said no: {text}");
    }
    if why.starts_with("the controller's clock offset will probably change") {
        return "The controller's clock is about to change for summer time, so a time set now \
                could be an hour off. Try again after the change."
            .to_owned();
    }
    if why.starts_with("cannot check this without reading") {
        return "The controller has not been read yet. Try again in a minute.".to_owned();
    }
    capitalised(why)
}

/// What a request that came to an end says to the sensor: `None` for one that does not count (it
/// was replaced by a newer one).
#[must_use]
pub fn of_outcome(outcome: &Outcome) -> Option<(CommandState, String)> {
    match outcome {
        Ok(Done::TookEffect | Done::AlreadySo) => Some((CommandState::Done, String::new())),
        Err(Failed::Replaced) => None,
        Err(Failed::Refused(why)) => Some((CommandState::Refused, bounded(refusal_detail(why)))),
        Err(Failed::NotTaken(_)) => Some((
            CommandState::NotConfirmed,
            "The controller accepted the command but still does not show it. It can take a \
             minute: check the state before trying again."
                .to_owned(),
        )),
        Err(Failed::Unknown(_)) => Some((
            CommandState::NotConfirmed,
            "The command was sent but the controller's answer did not come back, so it may or \
             may not have happened. It is not sent again: check the state before trying again."
                .to_owned(),
        )),
        Err(Failed::Dropped(why)) => Some((CommandState::NotSent, dropped_detail(why))),
        Err(Failed::Stopped(_)) => Some((
            CommandState::NotSent,
            "The bridge to the heating has stopped and sends nothing. It needs a look at the \
             server."
                .to_owned(),
        )),
    }
}

/// The longest `detail` the sensor carries: the text of a refusal can be the controller's own
/// answer, whose length nobody here controls.
const DETAIL_CHARS: usize = 250;

fn bounded(text: String) -> String {
    if text.chars().count() <= DETAIL_CHARS {
        return text;
    }
    let mut cut: String = text.chars().take(DETAIL_CHARS).collect();
    cut.push_str("...");
    cut
}

fn dropped_detail(why: &str) -> String {
    if why.contains("too many controls") {
        "Too many commands are waiting. Try again in a moment.".to_owned()
    } else if why.contains("waited more than") && !why.contains("cannot be reached") {
        "The command waited too long for its turn and was not sent. Try again.".to_owned()
    } else {
        "The controller cannot be reached, so the command was not sent. Try again when it \
         answers (see Last read)."
            .to_owned()
    }
}

/// The state and the attributes of "Last command".
#[must_use]
pub fn command_payloads(report: Option<&CommandReport>) -> (String, String) {
    match report {
        None => (
            "none".to_owned(),
            json!({"command": "", "detail": "", "at": ""}).to_string(),
        ),
        Some(report) => (
            report.state.word().to_owned(),
            json!({
                "command": report.command,
                "detail": report.detail,
                "at": utc_text(report.at_unix),
            })
            .to_string(),
        ),
    }
}

fn config_of(name: &str, suffix: &str, topic: &str, naming: &Naming, look: &Look) -> Value {
    config(name, suffix, topic, "", naming, look, false)
}

/// The discovery configs of the two sensors.
#[must_use]
pub fn configs(naming: &Naming) -> [(&'static str, Value); 2] {
    [
        (
            COMMAND_OBJECT,
            config_of(
                "Last command",
                "last_command",
                &naming.system_topic("last_command"),
                naming,
                &Look {
                    attributes: Some(naming.system_topic("last_command_attributes")),
                    ..PLAIN
                },
            ),
        ),
        (
            READ_OBJECT,
            config_of(
                "Last read",
                "last_read",
                &naming.system_topic("last_read"),
                naming,
                &Look {
                    class: Some("timestamp"),
                    ..PLAIN
                },
            ),
        ),
    ]
}

struct Declared {
    entity: RawEntity,
    config: Value,
}

/// The two entities.
#[derive(Default)]
pub struct LiveStatus {
    command: Option<Declared>,
    read: Option<Declared>,
}

impl LiveStatus {
    /// Declares what is not declared (or whose config changed) and publishes what is known.
    pub async fn apply(&mut self, entities: &Entities, naming: &Naming, snapshot: &Snapshot) {
        let [(command_id, command_config), (read_id, read_config)] = configs(naming);
        for (slot, id, config) in [
            (&mut self.command, command_id, command_config),
            (&mut self.read, read_id, read_config),
        ] {
            if slot.as_ref().is_some_and(|d| d.config == config) {
                continue;
            }
            // A handle that is alive blocks declaring the same entity again.
            *slot = None;
            let declared = match Place::House.entities(entities, naming) {
                Ok(device) => device.declare_raw("sensor", id, config.clone()).await,
                Err(error) => Err(error),
            };
            match declared {
                Ok(entity) => *slot = Some(Declared { entity, config }),
                Err(error) => {
                    tracing::warn!(
                        "floor heating: could not declare {id}: {error}; trying again later"
                    );
                }
            }
        }
        if let Some(declared) = &self.command {
            let (state, attributes) = command_payloads(snapshot.command.as_ref());
            // The attributes first, then the state.
            for (topic, payload) in [
                (naming.system_topic("last_command_attributes"), attributes),
                (naming.system_topic("last_command"), state),
            ] {
                if let Err(error) = declared.entity.publish_state(&topic, payload).await {
                    tracing::warn!("floor heating: could not publish to {topic}: {error}");
                }
            }
        }
        if let (Some(declared), Some(at)) = (&self.read, snapshot.read_unix) {
            let topic = naming.system_topic("last_read");
            if let Err(error) = declared.entity.publish_state(&topic, utc_text(at)).await {
                tracing::warn!("floor heating: could not publish to {topic}: {error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_running_mode_is_said_plainly() {
        assert_eq!(
            refusal_detail(
                "the Boost mode is running; the reference ends it with a request of its own \
                 first: do that (cancel or resume it) and then try again"
            ),
            "The ventilation boost is running. Turn it off first, then try again."
        );
        assert_eq!(
            refusal_detail("the Pause mode is running; the reference ends it"),
            "The pause is running. Turn it off first, then try again."
        );
        assert_eq!(
            refusal_detail("the Odd mode is running; the reference ends it"),
            "The Odd mode is running. Turn it off first, then try again."
        );
    }

    #[test]
    fn what_is_left_alone_only_gets_a_capital() {
        assert_eq!(
            refusal_detail("5 is outside the range of the room, 6 to 35"),
            "5 is outside the range of the room, 6 to 35"
        );
        assert_eq!(
            refusal_detail("the controller refused it: nope"),
            "The controller said no: nope"
        );
        assert_eq!(refusal_detail(""), "");
    }

    #[test]
    fn what_the_controller_says_is_cut_to_a_length_that_fits() {
        let long = format!("the controller refused it: {}", "x".repeat(5000));
        let (state, detail) = of_outcome(&Err(Failed::Refused(long))).unwrap();
        assert_eq!(state, CommandState::Refused);
        assert!(detail.starts_with("The controller said no: xxx"));
        assert_eq!(detail.chars().count(), DETAIL_CHARS + 3);
        assert!(detail.ends_with("..."));
        let (_, short) = of_outcome(&Err(Failed::Refused("5 is too low".into()))).unwrap();
        assert_eq!(short, "5 is too low");
    }

    #[test]
    fn only_a_replaced_command_is_not_shown() {
        assert_eq!(of_outcome(&Err(Failed::Replaced)), None);
        assert_eq!(
            of_outcome(&Ok(Done::AlreadySo)),
            Some((CommandState::Done, String::new()))
        );
        for failed in [
            Failed::Refused("x".into()),
            Failed::NotTaken("x".into()),
            Failed::Unknown("x".into()),
            Failed::Dropped("x".into()),
            Failed::Stopped("x".into()),
        ] {
            let (state, detail) = of_outcome(&Err(failed)).unwrap();
            assert_ne!(state, CommandState::Done);
            assert!(!detail.is_empty());
        }
    }
}
