//! The handle that a program uses to run the heating: [`Heating`], from [`Bridge::heating`]. It
//! is cheap to clone.
//!
//! Every method goes through **the same single write path** as the entities in Home Assistant
//! ([`super::controls`]): one write at a time on the bridge's task, a gap between writes, the
//! write checked by the client against what the controller said a moment ago, sent once, read
//! back. A method returns when the request has come to an end: [`Done`](super::controls::Done)
//! (it took effect, or it was so already) or [`Failed`] (refused and why, accepted but not shown,
//! outcome unknown, not sent, replaced by a later request for the same control, the bridge has
//! stopped). A request that cannot be sent within
//! [`ControlTiming::deadline`](super::bridge::ControlTiming) of being made is dropped, never sent
//! late. A read-only bridge refuses every request.
//!
//! **Not here:** the pause temperature (writing it raises every room's lowest allowed target for
//! good), schedules and devices.
//!
//! Rooms are named by their id at the controller; [`Heating::room_id`] finds the id of a room by
//! its name.

use std::time::{Duration, SystemTime};

use danfoss_link::control::{RegulationType, Write};
use tokio::sync::oneshot;

use super::bridge::Bridge;
use super::controls::{Failed, Outcome, PAUSE_SECONDS, Wanted};
use super::ids::slug;

/// Who a request is logged as.
const WHO: &str = "a program";

/// See the module docs.
#[derive(Clone, Debug)]
pub struct Heating {
    bridge: Bridge,
}

fn unix(at: SystemTime) -> i64 {
    match at.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
        Err(before) => -i64::try_from(before.duration().as_secs()).unwrap_or(i64::MAX),
    }
}

impl Bridge {
    /// The handle for a program that runs the heating.
    #[must_use]
    pub fn heating(&self) -> Heating {
        Heating {
            bridge: self.clone(),
        }
    }
}

impl Heating {
    async fn ask(&self, wanted: Wanted) -> Outcome {
        let (reply, answer) = oneshot::channel();
        self.bridge.submit(WHO, wanted, Some(reply));
        answer
            .await
            .unwrap_or_else(|_| Err(Failed::Stopped("the bridge has stopped".to_owned())))
    }

    async fn write(&self, write: Write) -> Outcome {
        self.ask(Wanted::Write(write)).await
    }

    /// The id of the room whose name at the controller is `name` (found by its slug, so
    /// `Living room`, `living room` and `Kaelder` for `Kælder` do); `None` while the rooms are
    /// not read or there is no such room.
    #[must_use]
    pub fn room_id(&self, name: &str) -> Option<i64> {
        let wanted = slug(name);
        self.bridge
            .snapshot()
            .rooms
            .iter()
            .find(|room| slug(&room.name) == wanted)
            .map(|room| room.id)
    }

    /// The ventilation unit's boost on or off (two hours on, set by the controller; no room's
    /// heating changes).
    pub async fn ventilation_boost(&self, on: bool) -> Outcome {
        self.write(if on {
            Write::BoostStart
        } else {
            Write::BoostStop
        })
        .await
    }

    /// Pause the heating of the whole house until `end` (a real moment: the controller's clock is
    /// corrected for). A pause must have an end.
    pub async fn pause_until(&self, end: SystemTime) -> Outcome {
        self.write(Write::PauseStart {
            end_unix: Some(unix(end)),
        })
        .await
    }

    /// Pause the heating for `length` (2 minutes to 72 hours, exactly: nothing is rounded; the end
    /// is worked out when the request is sent). A whole number of hours is the same request as the
    /// Home Assistant switch makes.
    pub async fn pause_for(&self, length: Duration) -> Outcome {
        let seconds = length.as_secs();
        let wanted =
            if seconds == 0 || seconds > *PAUSE_SECONDS.end() || seconds.is_multiple_of(3600) {
                // A whole number of hours, or out of range (the hours form says "1 to 72 hours").
                let hours = u32::try_from(seconds.div_ceil(3600)).unwrap_or(u32::MAX);
                Wanted::PauseFor { hours }
            } else {
                Wanted::PauseForSeconds { seconds }
            };
        self.ask(wanted).await
    }

    /// End a pause.
    pub async fn resume(&self) -> Outcome {
        self.write(Write::PauseResume).await
    }

    /// A vacation with no end, until [`cancel_vacation`](Self::cancel_vacation).
    pub async fn vacation_now(&self) -> Outcome {
        self.ask(Wanted::VacationFor { days: 0 }).await
    }

    /// A vacation from `start` to `end` (real moments; the start must be in the future).
    pub async fn plan_vacation(&self, start: SystemTime, end: SystemTime) -> Outcome {
        self.write(Write::VacationPlan {
            start_unix: unix(start),
            end_unix: unix(end),
        })
        .await
    }

    /// Cancel a vacation, planned or running.
    pub async fn cancel_vacation(&self) -> Outcome {
        self.write(Write::VacationCancel).await
    }

    /// "Home now" for every room of the zones, or its end.
    pub async fn home_now(&self, on: bool) -> Outcome {
        if on {
            self.ask(Wanted::HomeNowZone).await
        } else {
            self.write(Write::HomeNowStop).await
        }
    }

    /// A room's target now (what the climate entity's target does).
    pub async fn set_room_target(&self, room: i64, celsius: f64) -> Outcome {
        self.write(Write::RoomTarget { room, celsius }).await
    }

    /// The temperatures of a room's plan: at home and/or away (at least one).
    pub async fn set_room_plan(
        &self,
        room: i64,
        at_home: Option<f64>,
        away: Option<f64>,
    ) -> Outcome {
        self.write(Write::RoomTemperatures {
            room,
            at_home,
            away,
            manual: None,
        })
        .await
    }

    /// Schedule or Manual for a room outside a zone.
    pub async fn set_room_mode(&self, room: i64, mode: RegulationType) -> Outcome {
        self.write(Write::RoomMode { room, mode }).await
    }

    /// Schedule or Manual for the living zone.
    pub async fn set_zone_mode(&self, mode: RegulationType) -> Outcome {
        self.write(Write::ZoneMode { mode }).await
    }

    /// Mark every unread alarm read.
    pub async fn mark_alarms_read(&self) -> Outcome {
        self.ask(Wanted::MarkAlarmsRead).await
    }
}
