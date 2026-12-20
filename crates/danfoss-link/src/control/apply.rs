//! Sending a write ([`Client::apply`]) and the reads around it ([`Client::read_snapshot`]).

use super::{Context, Needs, PlannedRequest, Snapshot, Write};
use crate::client::Client;
use crate::error::Error;
use crate::model::{Alarm, HouseMode, OnOffDevice, RoomDetail, TemperatureSettings, Zone};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

/// What the controller answered to a write that it accepted.
#[derive(Debug, Clone, PartialEq)]
pub struct Applied {
    /// The request that was sent.
    pub request: PlannedRequest,
    /// The HTTP status (200 to 399).
    pub status: u16,
    /// The answer's body (`null` if it had none). **Seen on firmware 4.2.1797:** a
    /// `PATCH` of a room, a zone, an alarm or the temperature settings answers with the whole
    /// object as it is afterwards; a `PUT` of a mode answers with the mode afterwards. See
    /// [`answer`](Self::answer) for it typed.
    pub content: Value,
}

/// What the controller's answer to a write holds, typed (see [`Applied::answer`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// A room, with its weekly schedule.
    Room(Box<RoomDetail>),
    Zone(Zone),
    Alarm(Alarm),
    /// A mode as it is afterwards: `Active` with the `startTime` and `endTime` the controller
    /// chose, `Planned` for a vacation in the future, or `Inactive`.
    Mode(HouseMode),
    Settings(TemperatureSettings),
    /// **Not seen on a controller.**
    Device(OnOffDevice),
    /// No body, or `null`.
    Empty,
    /// A body that is not what this write was expected to answer with, and why.
    Unreadable(String),
}

impl Applied {
    /// The answer typed by what was written: the path says what kind of object to expect.
    pub fn answer(&self) -> Answer {
        let c = &self.content;
        if c.is_null() || c.as_object().is_some_and(|o| o.is_empty()) {
            return Answer::Empty;
        }
        let path = self.request.path.as_str();
        let bad = |why: String| Answer::Unreadable(why);
        if path.starts_with("/api/rooms/") {
            RoomDetail::from_json(c).map_or_else(bad, |r| Answer::Room(Box::new(r)))
        } else if path.starts_with("/api/zones/") {
            Zone::from_json(c).map_or_else(bad, Answer::Zone)
        } else if path.starts_with("/api/alarms/") {
            Alarm::from_json(c).map_or_else(bad, Answer::Alarm)
        } else if path.starts_with("/api/modes/") {
            HouseMode::from_json(c).map_or_else(bad, Answer::Mode)
        } else if path == "/api/settings/temperature" {
            TemperatureSettings::from_json(c).map_or_else(bad, Answer::Settings)
        } else if path.starts_with("/api/onoffdevices/") {
            OnOffDevice::from_json(c).map_or_else(bad, Answer::Device)
        } else {
            bad(format!("no answer is expected from {}", self.request.path))
        }
    }

    /// `before` with the object the controller answered with put in its place: the answer as a
    /// read-back. [`Write::verify`] on it says whether **the answer itself** already shows the
    /// write. It is not a read: a caller that must be sure still reads back (the controller's
    /// answer is the object as the request left it, not necessarily what the next read shows).
    /// An answer that is empty or unreadable leaves `before` as it was.
    pub fn read_back_from_answer(&self, before: &Snapshot) -> Snapshot {
        let mut s = before.clone();
        match self.answer() {
            Answer::Room(r) => put(&mut s.rooms, *r, |a, b| a.id == b.id),
            Answer::Zone(z) => put(&mut s.zones, z, |a, b| a.name.eq_ignore_ascii_case(&b.name)),
            Answer::Alarm(a) => put(&mut s.alarms, a, |a, b| a.id == b.id),
            Answer::Mode(m) => put(&mut s.modes, m, |a, b| a.kind == b.kind),
            Answer::Device(d) => put(&mut s.devices, d, |a, b| a.id == b.id),
            Answer::Settings(t) => s.settings = Some(t),
            Answer::Empty | Answer::Unreadable(_) => {}
        }
        s
    }
}

/// Replace the item that is the same one, or add it.
fn put<T>(items: &mut Vec<T>, new: T, same: impl Fn(&T, &T) -> bool) {
    match items.iter().position(|old| same(old, &new)) {
        Some(i) => items[i] = new,
        None => items.push(new),
    }
}

/// The items of a list, or an error if the controller sent one that could not be read.
fn complete<T>(listing: crate::model::Listing<T>, what: &str) -> Result<Vec<T>, Error> {
    if let Some(first) = listing.skipped.first() {
        return Err(Error::Protocol(format!(
            "{what} has {} item(s) that cannot be read (the first, number {}: {}); not going on from a partial picture of the house",
            listing.skipped.len(),
            first.index,
            first.reason
        )));
    }
    Ok(listing.items)
}

fn unix(now: SystemTime) -> i64 {
    now.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

impl Client {
    /// Send a write: **exactly the request [`Write::request`] plans, once.**
    ///
    /// * A read-only client refuses first ([`Error::ReadOnly`]), whatever the write.
    /// * A write that is not valid for `ctx` is [`Error::InvalidValue`] with the reason, and nothing
    ///   is sent.
    /// * A rejection (status 400 and up) is [`Error::Request`]; its `content` is the controller's
    ///   whole answer. For a refused write that text holds the JSON schemas the controller expected
    ///   (reference protocol.md:283): [`Error::rejection_text`] gives it as text, in full.
    /// * If the connection fails after the request was handed to the tunnel the error is
    ///   [`Error::OutcomeUnknown`] and the write is **not** repeated; read the state back
    ///   ([`read_for`](Self::read_for) and [`Write::verify`]) before deciding anything.
    pub async fn apply(&mut self, write: &Write, ctx: &Context) -> Result<Applied, Error> {
        if self.is_read_only() {
            return Err(Error::ReadOnly);
        }
        let request = write
            .request(ctx)
            .map_err(|why| Error::InvalidValue(why.to_string()))?;
        let (status, content) = self
            .request(request.method, &request.path, Some(&request.body))
            .await?;
        Ok(Applied {
            request,
            status,
            content,
        })
    }

    /// Read what [`Needs`] names (and always the system info), one request after the other. A
    /// failure of any read is the error, and so is a list with an item that cannot be read (see
    /// [`Listing`](crate::model::Listing)): a snapshot with a room missing would plan, verify and
    /// back up from a house that is not the whole house. `now` is the real time, kept in the
    /// snapshot so the controller's clock offset can be worked out from it later.
    pub async fn read_snapshot(
        &mut self,
        needs: &Needs,
        now: SystemTime,
    ) -> Result<Snapshot, Error> {
        let mut snap = Snapshot::empty(unix(now));
        snap.info = Some(self.system_info().await?);
        if needs.rooms {
            snap.rooms = complete(self.rooms_detail().await?, "the room list")?;
        }
        let mut detail_ids = needs.room_details.clone();
        if needs.all_room_details {
            for r in &snap.rooms {
                if !detail_ids.contains(&r.id) {
                    detail_ids.push(r.id);
                }
            }
        }
        for id in &detail_ids {
            let detail = self.room(*id).await?;
            match snap.rooms.iter_mut().find(|r| r.id == *id) {
                Some(slot) => *slot = detail,
                None => snap.rooms.push(detail),
            }
        }
        if needs.zones {
            snap.zones = complete(self.zones().await?, "the zone list")?;
        }
        if needs.modes {
            snap.modes = complete(self.modes().await?, "the mode list")?;
        }
        if needs.settings {
            snap.settings = Some(self.temperature_settings().await?);
        }
        if needs.alarms {
            snap.alarms = complete(self.alarms().await?, "the alarm list")?;
        }
        if needs.devices {
            snap.devices = complete(self.on_off_devices().await?, "the on/off device list")?;
        }
        Ok(snap)
    }

    /// [`read_snapshot`](Self::read_snapshot) with what this write needs.
    pub async fn read_for(&mut self, write: &Write, now: SystemTime) -> Result<Snapshot, Error> {
        self.read_snapshot(&write.needs(), now).await
    }
}

impl Error {
    /// The controller's answer to a refused request as text, in full: the text of a string body,
    /// else the JSON, compact. `None` for any other error or an answer with no body. For a refused
    /// write this is where the controller says what shape it wanted.
    pub fn rejection_text(&self) -> Option<String> {
        match self {
            Error::Request {
                content: Some(c), ..
            } => Some(match c {
                Value::String(s) => s.clone(),
                // The controller's error body: `{"errorMessages": ["..."]}` (seen: a pause with
                // no end). Said plainly, one message after the other.
                Value::Object(o)
                    if o.get("errorMessages")
                        .and_then(Value::as_array)
                        .is_some_and(|m| !m.is_empty() && m.iter().all(Value::is_string)) =>
                {
                    o["errorMessages"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("; ")
                }
                other => other.to_string(),
            }),
            _ => None,
        }
    }
}
