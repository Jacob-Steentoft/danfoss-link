//! A bridge between a Danfoss Link CC heating controller and Home Assistant, over MQTT.
//!
//! The controller is reached through the vendor's relay with the [`danfoss_link`] client; what
//! it says is published as MQTT discovery entities that Home Assistant picks up by itself: a
//! thermostat (`climate`) per room, and sensors, switches, numbers, selects, texts and buttons
//! for the house modes, the zones, the weekly schedules, the plan temperatures and the alarms.
//! No Home Assistant token is needed: everything goes through the broker. The entities are
//! described in `docs/entities.md` of the repository.
//!
//! The binary `danfoss-link-bridge` runs it (`run`, or `addon` as a Home Assistant add-on) and
//! has the tools to set it up (`pair`, `rooms`, `survey`, `control`). A program can embed it as well: start a [`Bridge`] and use its
//! [`Heating`] handle, and the MQTT side with [`app::serve`].
//!
//! # Never hammering the relay
//!
//! Every call to the controller goes through the one task of the [`Bridge`], one at a time.
//! A failed call shuts a gate for 15 s, then 30, 60, ... up to 10 minutes (2 minutes for "not
//! on the relay"), with up to a quarter added at random; polls are a minute apart counted from
//! the end of the last call; the read-back after a write and every other call wait for the
//! gate too (see [`Timing`]). In normal use the connection is kept; a tunnel idle for longer than
//! [`bridge::TUNNEL_IDLE_LIMIT`] is not trusted and a new one is opened. The relay's control
//! connection is pinged so that the relay does not cut it.
//!
//! # What a poll reads
//!
//! The rooms every poll; right after them, on the same tunnel, the system info, the status, the
//! modes and the alarms; and about once an hour (and once at the start) the zones, the
//! temperature settings and each room with its weekly schedule, one of those a poll
//! ([`extras`]). What is known is one plain struct, [`HouseView`] ([`Bridge::house`],
//! [`Bridge::watch_house`]), with the time each part was read.
//!
//! # One write path
//!
//! Every write (a thermostat's target from Home Assistant, a control, a call of the [`Heating`]
//! handle) goes through the bridge's task ([`controls`]):
//!
//! - one write at a time, at least 5 s apart ([`bridge::ControlTiming`]); a room's target at most
//!   once per 30 s;
//! - a request that cannot be sent within 30 s of arriving is dropped, with a line, and never sent
//!   late; a later request for the same control replaces one that waits;
//! - the reads the write needs are made first, the client's `Write::request` checks it against
//!   them, the bridge answers "so already" without sending when the controller already is what
//!   was asked, and the write is sent once; it is read back and the outcome reported;
//! - **never sent again**: when the answer does not come back it is read once the gate is open and
//!   the outcome reported as it shows;
//! - commands at the broker that are retained, or replayed at a reconnect, do nothing;
//! - a read-only bridge (`DANFOSS_READ_ONLY`) refuses every command and sends nothing.
//!
//! # The MQTT side
//!
//! [`live::check`], on a connection without a last will: a check that no other bridge publishes
//! on the same topics ([`rival`]); then [`live::run`], on a connection with the last will:
//! the entities ([`live_house`], [`live_controls`], [`schedule_entities`], [`schedule_editor`],
//! [`last_command`]) on topics named by [`ids`]. The bridge's status is `<prefix>/bridge/status`:
//! `online` while it is connected, `offline` from its last will or its clean shutdown; every
//! entity is unavailable while it is `offline`. While it runs it sends its mark on
//! `<prefix>/bridge/heartbeat` every 30 seconds, so that a second bridge on the same topics
//! stops at once.

pub mod addon;
pub mod app;
pub mod bridge;
pub mod changes;
pub mod cli;
pub mod controls;
pub mod extras;
pub mod handle;
pub mod house;
pub mod ids;
pub mod last_command;
pub mod live;
pub mod live_controls;
pub mod live_house;
pub mod rival;
pub mod schedule_editor;
pub mod schedule_entities;
pub mod tools;

#[cfg(test)]
mod tests;

pub use self::bridge::{Bridge, ClientSource, Config, Kind, Snapshot, Source, Timing};
pub use self::controls::{Done, Failed, Outcome};
pub use self::extras::ExtraConfig;
pub use self::handle::Heating;
pub use self::house::HouseView;
pub use self::ids::Naming;
