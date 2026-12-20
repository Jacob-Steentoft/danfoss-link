//! What a write needs to know from earlier reads: [`Snapshot`] (the reads), [`Clock`] (the
//! controller's clock and which key set it uses) and [`Context`] (a snapshot plus "now").

use crate::model::{
    Alarm, ClockOffset, HouseMode, LocalDateTime, ModeKind, OnOffDevice, RoomDetail, SystemInfo,
    TemperatureSettings, Timestamp, Zone, ZoneMark,
};
use serde_json::{Value, json};

/// Which reads a write needs (the system info is always read: it holds the clock).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Needs {
    /// `GET /api/rooms` (limits, zone membership, current temperatures).
    pub rooms: bool,
    /// `GET /api/rooms/{id}` for these rooms (their weekly schedules).
    pub room_details: Vec<i64>,
    /// `GET /api/rooms/{id}` for **every** room in the list (needs `rooms`): a full backup holds
    /// each room's own weekly schedule.
    pub all_room_details: bool,
    /// `GET /api/zones` (the living zone and its schedule).
    pub zones: bool,
    /// `GET /api/modes`.
    pub modes: bool,
    /// `GET /api/settings/temperature`.
    pub settings: bool,
    /// `GET /api/alarms`.
    pub alarms: bool,
    /// `GET /api/onoffdevices`.
    pub devices: bool,
}

impl Needs {
    /// Everything there is to read: a backup from which the house can be put back by hand.
    pub fn everything() -> Self {
        Self {
            rooms: true,
            room_details: Vec::new(),
            all_room_details: true,
            zones: true,
            modes: true,
            settings: true,
            alarms: true,
            devices: true,
        }
    }

    /// What either of the two asks for.
    pub fn union(&self, other: &Needs) -> Needs {
        let mut room_details = self.room_details.clone();
        for id in &other.room_details {
            if !room_details.contains(id) {
                room_details.push(*id);
            }
        }
        Needs {
            rooms: self.rooms || other.rooms || self.all_room_details || other.all_room_details,
            room_details,
            all_room_details: self.all_room_details || other.all_room_details,
            zones: self.zones || other.zones,
            modes: self.modes || other.modes,
            settings: self.settings || other.settings,
            alarms: self.alarms || other.alarms,
            devices: self.devices || other.devices,
        }
    }
}

/// The reads a write is planned, verified and undone from. Everything is typed and tolerant (see
/// [`crate::model`]); each item keeps its raw JSON, so a snapshot can be saved and loaded again.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    /// The real time (seconds since 1970 UTC) at which the reads were made; with `info.systemTime`
    /// it gives the controller's clock offset.
    pub taken_at_unix: i64,
    pub info: Option<SystemInfo>,
    /// Rooms; one read with [`Client::room`](crate::Client::room) carries the weekly schedule,
    /// one from the list does not.
    pub rooms: Vec<RoomDetail>,
    pub zones: Vec<Zone>,
    pub modes: Vec<HouseMode>,
    pub settings: Option<TemperatureSettings>,
    pub alarms: Vec<Alarm>,
    pub devices: Vec<OnOffDevice>,
}

impl Snapshot {
    /// A snapshot with nothing read.
    pub fn empty(taken_at_unix: i64) -> Self {
        Self {
            taken_at_unix,
            info: None,
            rooms: Vec::new(),
            zones: Vec::new(),
            modes: Vec::new(),
            settings: None,
            alarms: Vec::new(),
            devices: Vec::new(),
        }
    }

    pub fn room(&self, id: i64) -> Option<&RoomDetail> {
        self.rooms.iter().find(|r| r.id == id)
    }

    /// The zone called `Living` (the only one that can be written).
    pub fn living_zone(&self) -> Option<&Zone> {
        self.zones
            .iter()
            .find(|z| z.name.eq_ignore_ascii_case("living"))
    }

    pub fn mode(&self, kind: &ModeKind) -> Option<&HouseMode> {
        self.modes.iter().find(|m| &m.kind == kind)
    }

    pub fn alarm(&self, id: i64) -> Option<&Alarm> {
        self.alarms.iter().find(|a| a.id == id)
    }

    pub fn device(&self, id: i64) -> Option<&OnOffDevice> {
        self.devices.iter().find(|d| d.id == id)
    }

    /// The controller's clock as of this snapshot (`None` without a usable `systemTime`).
    pub fn clock(&self) -> Option<Clock> {
        let system_time = self.info.as_ref()?.system_time.clone()?;
        Some(Clock::new(system_time, self.taken_at_unix))
    }

    /// The snapshot as JSON (what is saved before a write). The controller's `name` and `serialNo`
    /// are blanked: a backup is for undoing, not for knowing whose house it is.
    pub fn to_json(&self) -> Value {
        let mut info = self.info.as_ref().map(|i| i.raw.clone());
        if let Some(Value::Object(o)) = &mut info {
            for key in ["name", "serialNo"] {
                if o.contains_key(key) {
                    o.insert(key.to_owned(), Value::String(String::new()));
                }
            }
        }
        json!({
            "taken_at_unix": self.taken_at_unix,
            "info": info,
            "rooms": self.rooms.iter().map(|r| r.raw.clone()).collect::<Vec<_>>(),
            "zones": self.zones.iter().map(|z| z.raw.clone()).collect::<Vec<_>>(),
            "modes": self.modes.iter().map(|m| m.raw.clone()).collect::<Vec<_>>(),
            "settings": self.settings.as_ref().map(|s| s.raw.clone()),
            "alarms": self.alarms.iter().map(|a| a.raw.clone()).collect::<Vec<_>>(),
            "devices": self.devices.iter().map(|d| d.raw.clone()).collect::<Vec<_>>(),
        })
    }

    /// Read back what [`to_json`](Self::to_json) wrote.
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let list = |key: &str| -> Vec<Value> {
            v.get(key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        fn all<T>(items: Vec<Value>, f: fn(&Value) -> Result<T, String>) -> Result<Vec<T>, String> {
            items.iter().map(f).collect()
        }
        let nonnull = |key: &str| v.get(key).filter(|x| !x.is_null());
        Ok(Self {
            taken_at_unix: v
                .get("taken_at_unix")
                .and_then(Value::as_i64)
                .ok_or("the snapshot has no taken_at_unix")?,
            info: nonnull("info").map(SystemInfo::from_json).transpose()?,
            rooms: all(list("rooms"), RoomDetail::from_json)?,
            zones: all(list("zones"), Zone::from_json)?,
            modes: all(list("modes"), HouseMode::from_json)?,
            settings: nonnull("settings")
                .map(TemperatureSettings::from_json)
                .transpose()?,
            alarms: all(list("alarms"), Alarm::from_json)?,
            devices: all(list("devices"), OnOffDevice::from_json)?,
        })
    }
}

/// Which form the controller's times take (`cc_time.py`, reference protocol.md): from `systemTime`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeKeys {
    /// `systemTime` ends in `Z` (or has no zone): times are UTC, written with a `Z`, read from the
    /// `...Utc` keys.
    Utc,
    /// `systemTime` has an offset (for example `+01:00`): times are the controller's local time, written
    /// with no suffix, read from `startTime`/`endTime`. The offset is in seconds east of UTC.
    Local(i32),
}

/// The controller's clock: how far it is off, and how it writes times.
///
/// **What a planned time means.** A time given to a write is a *real* moment (seconds since the
/// epoch, UTC). It is cut to a whole minute, moved onto the controller's clock by adding the
/// controller's offset rounded to whole minutes (exactly what the reference does,
/// `cc_time.py:36,49-55`), and written in the controller's own format. So "end the pause at
/// 22:00" ends it within half a minute of 22:00 real time though the controller's clock is
/// fast. An offset above one hour is not drift but a wrong clock: a write that carries a time is
/// then refused ([`Invalid::ClockImplausible`](super::Invalid)), where the reference would send it
/// uncorrected.
#[derive(Debug, Clone, PartialEq)]
pub struct Clock {
    /// `systemTime` as read.
    pub system_time: Timestamp,
    /// Controller time minus real time, to the second.
    pub offset: ClockOffset,
    pub keys: TimeKeys,
}

impl Clock {
    pub fn new(system_time: Timestamp, real_now_unix: i64) -> Self {
        let keys = match system_time.zone {
            ZoneMark::Offset(s) => TimeKeys::Local(s),
            ZoneMark::Utc | ZoneMark::None => TimeKeys::Utc,
        };
        Self {
            offset: ClockOffset::from_unix(system_time.unix_seconds(), real_now_unix),
            system_time,
            keys,
        }
    }

    /// The offset used to translate times: whole minutes, as the reference does.
    pub fn used_offset(&self) -> ClockOffset {
        self.offset.rounded_to_minutes()
    }

    /// Is the clock within an hour of the real time?
    pub fn is_plausible(&self) -> bool {
        self.offset.is_plausible()
    }

    /// A real moment (cut to a whole minute) as the text the controller wants in a mode's time.
    pub fn controller_text(&self, real_unix: i64) -> String {
        let minute = real_unix.div_euclid(60) * 60;
        let on_clock = self.used_offset().to_controller_unix(minute);
        match self.keys {
            TimeKeys::Utc => Timestamp::from_unix_seconds(on_clock, 0).text,
            TimeKeys::Local(s) => {
                LocalDateTime::from_seconds_since_epoch(on_clock.saturating_add(i64::from(s)))
                    .to_string()
            }
        }
    }

    /// A time read from a mode (already given its zone by [`HouseMode::start`]) as the real
    /// moment it stands for.
    pub fn real_from_mode_time(&self, t: &Timestamp) -> i64 {
        self.used_offset().to_real_unix(t.unix_seconds())
    }
}

/// A snapshot, the real time now, and the choices that change what is allowed.
#[derive(Debug, Clone, PartialEq)]
pub struct Context {
    pub snapshot: Snapshot,
    /// The real time now (seconds since 1970 UTC): "in the future" is measured from here.
    pub now_unix: i64,
    /// Allow a pause with no end although the controller says it limits pauses
    /// (`limitPauseDuration: true`). Off by default: nobody has seen what it does then.
    pub allow_open_ended_pause: bool,
    /// Allow a vacation with no end ([`Write::VacationNow`](super::Write::VacationNow)): the whole
    /// house stays on the vacation temperature until somebody cancels it.
    /// Off by default.
    pub allow_open_ended_vacation: bool,
}

impl Context {
    pub fn new(snapshot: Snapshot, now_unix: i64) -> Self {
        Self {
            snapshot,
            now_unix,
            allow_open_ended_pause: false,
            allow_open_ended_vacation: false,
        }
    }

    /// "Now" is the moment the snapshot was taken.
    pub fn from_snapshot(snapshot: Snapshot) -> Self {
        let now = snapshot.taken_at_unix;
        Self::new(snapshot, now)
    }
}
