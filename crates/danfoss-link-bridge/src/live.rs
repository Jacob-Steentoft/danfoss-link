//! The MQTT side: the entities in Home Assistant and the commands that come from it.
//!
//! [`check`], on a connection without a last will, reads the bridge status and owner for
//! [`Rival`] and waits while another bridge may publish; it ends with an error when another
//! bridge is heard. [`run`], on the connection with the last will, subscribes to `<prefix>/#`,
//! reads what is retained there (the owner mark, and the lengths of a pause and a vacation that
//! the bridge keeps), writes its mark on the owner topic and attaches the entities to the
//! connection, which says `online` on the bridge status topic (the connection's last will says
//! `offline`). It sends its mark on the heartbeat topic every [`HEARTBEAT`] while it runs. The
//! climate entities are declared once the controller
//! has been read. After that every change of the snapshot is published (what the controller
//! reports, never what was asked for), and a command from Home Assistant is judged and handed to
//! the bridge, which writes it.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use crabode_mqtt::entities::{Entities, EntitiesBuilder, EntitiesOwner, RawEntity};
use crabode_mqtt::{Client, ConnectionState, Message, Publish, QoS, Subscription};
use danfoss_link::Room;
use danfoss_link::client::{DEFAULT_MAX_SETPOINT, DEFAULT_MIN_SETPOINT};
use serde_json::Value;
use tokio::time::Instant;

use super::bridge::{Bridge, Snapshot, WriteOutcome};
use super::controls::{PAUSE_HOURS, VACATION_DAYS_MAX};
use super::ids::{Naming, RoomIds, round_to_half, slug, temperature_text};
use super::last_command::{CommandState, HOME_ASSISTANT, LiveStatus, refusal_detail};
use super::live_controls::{self, Action, ControlSettings, Target};
use super::live_house::{self, LiveHouse, Place};
use super::rival::{HEARTBEAT, Rival};
use super::schedule_editor::{self, EditorControl, EditorTarget, Editors};
use super::schedule_entities::{self, OwnerKey, ScheduleTarget};

/// How often the MQTT side looks again when nothing has changed (staleness, a rival that is
/// gone).
const TICK: Duration = Duration::from_secs(30);

/// Why the MQTT side ended.
#[derive(Debug, thiserror::Error)]
pub enum MqttError {
    /// The connection to the broker was closed for good (a refused login, a shutdown).
    #[error("the connection to the MQTT broker was closed: {0}")]
    Closed(String),
    /// The subscription to the bridge's topics could not be made.
    #[error("could not subscribe to the bridge's topics: {0}")]
    Subscribe(String),
    /// The subscription ended.
    #[error("the MQTT subscription ended")]
    Ended,
    /// Another bridge publishes on the same topics.
    #[error("{0}")]
    AnotherBridge(String),
}

/// What a command of Home Assistant comes to.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Write this to the controller.
    Write(f64),
    /// The controller has it already: write nothing.
    Already(f64),
    /// Refused, and why.
    Refuse(String),
}

/// Judges a payload of `danfoss/<room>/set`: a finite number, rounded to a multiple of 0.5,
/// inside the room's own limits.
#[must_use]
pub fn judge(payload: &str, room: &Room) -> Verdict {
    let text = payload.trim();
    let Ok(wanted) = text.parse::<f64>() else {
        return Verdict::Refuse(format!("`{text}` is not a number"));
    };
    if !wanted.is_finite() {
        return Verdict::Refuse(format!("`{text}` is not a finite number"));
    }
    // During a pause every room's setpoint is `Fixed`: the controller holds the pause
    // temperature, and no target is sent.
    if room.is_held_fixed() {
        return Verdict::Refuse(
            "the house is paused: the room is held at the pause temperature until the pause ends"
                .to_owned(),
        );
    }
    let rounded = round_to_half(wanted);
    let (min, max) = (
        room.min_setpoint.unwrap_or(DEFAULT_MIN_SETPOINT),
        room.max_setpoint.unwrap_or(DEFAULT_MAX_SETPOINT),
    );
    if rounded < min || rounded > max {
        return Verdict::Refuse(format!(
            "{rounded} is outside the range of the room, {min} to {max}"
        ));
    }
    if room.setpoint_temperature() == Some(rounded) {
        return Verdict::Already(rounded);
    }
    Verdict::Write(rounded)
}

/// `heating` when the controller says the room is heating, else `idle`.
#[must_use]
pub fn action_of(room: &Room) -> &'static str {
    if room
        .regulation_state
        .as_deref()
        .is_some_and(|state| state.eq_ignore_ascii_case("heating"))
    {
        "heating"
    } else {
        "idle"
    }
}

struct LiveRoom {
    entity: RawEntity,
    room_id: i64,
    ids: RoomIds,
    config: Value,
    gone: bool,
}

/// Commands are put in the log at most this many per minute; a flood of commands is one line,
/// not thousands.
const COMMAND_LINES_PER_MINUTE: u32 = 10;

/// At most this much of a payload that somebody sent is put in the log.
fn short(payload: &str) -> String {
    let mut text: String = payload.chars().take(40).collect();
    if payload.chars().count() > 40 {
        text.push_str("...");
    }
    text
}

/// The lengths of a pause and a vacation from what the broker kept of their numbers.
#[must_use]
pub fn settings_from(naming: &Naming, retained: &[Message]) -> ControlSettings {
    let mut settings = ControlSettings::default();
    let value = |name: &str| {
        let topic = naming.system_topic(name);
        retained
            .iter()
            .rev()
            .find(|m| m.topic == topic)
            .and_then(|m| m.payload_str()?.trim().parse::<u32>().ok())
    };
    if let Some(hours) = value("pause_length").filter(|h| PAUSE_HOURS.contains(h)) {
        settings.pause_hours = hours;
    }
    if let Some(days) = value("vacation_length").filter(|d| *d <= VACATION_DAYS_MAX) {
        settings.vacation_days = days;
    }
    settings
}

fn retained_payload<'a>(retained: &'a [Message], topic: &str) -> Option<&'a [u8]> {
    retained
        .iter()
        .rev()
        .find(|m| m.topic == topic)
        .map(|m| m.payload.as_slice())
}

/// Checks that no other bridge publishes on the topics of `naming`, on `client`, a connection
/// without a last will; see [`Rival`]. `mark` is what this instance will write on the owner and
/// heartbeat topics. Returns the mark that was on the owner topic, for [`run`].
///
/// # Errors
///
/// [`MqttError::AnotherBridge`] when another bridge was heard; otherwise the broker refused the
/// login, or the subscription could not be made or ended.
pub async fn check(
    client: &Client,
    naming: &Naming,
    mark: &str,
) -> Result<Option<Vec<u8>>, MqttError> {
    client
        .wait_connected()
        .await
        .map_err(|reason| MqttError::Closed(reason.to_string()))?;
    let mut messages = client
        .subscribe(naming.all_topics())
        .await
        .map_err(|error| MqttError::Subscribe(error.to_string()))?;
    let retained = messages.retained().await;
    let owner_mark = retained_payload(&retained, &naming.owner_topic()).map(<[u8]>::to_vec);
    let mut rival = Rival::new(
        Instant::now(),
        naming,
        mark,
        retained_payload(&retained, &naming.status_topic()),
        owner_mark.as_deref(),
    );
    drop(retained);
    stand_back(&mut rival, &mut messages, naming).await?;
    Ok(owner_mark)
}

/// The MQTT side of one bridge: what [`run`] needs.
pub struct MqttSide {
    /// The connection, started with the last will of `entities` (`EntitiesBuilder::options`).
    pub client: Client,
    /// The settings of the entities: base topic, availability topic (the bridge status topic)
    /// and discovery prefix.
    pub entities: EntitiesBuilder,
    pub naming: Naming,
    /// What this instance writes on the owner and heartbeat topics.
    pub mark: String,
    /// The mark that [`check`] saw on the owner topic.
    pub checked_owner: Option<Vec<u8>>,
}

/// Runs the MQTT side until the connection to the broker is closed for good. `owner` receives
/// the owner of the entities once they are attached (so that the caller can say `offline` at
/// the end).
///
/// # Errors
///
/// [`MqttError::AnotherBridge`] when the owner topic holds another mark than [`check`] saw
/// (another bridge went ahead in between); otherwise the broker refused the login, or the
/// subscription could not be made or ended.
pub async fn run(
    bridge: &Bridge,
    side: MqttSide,
    owner: &tokio::sync::Mutex<Option<EntitiesOwner>>,
) -> Result<(), MqttError> {
    let MqttSide {
        client,
        entities: builder,
        naming,
        mark,
        checked_owner,
    } = side;
    client
        .wait_connected()
        .await
        .map_err(|reason| MqttError::Closed(reason.to_string()))?;
    let mut messages = client
        .subscribe(naming.all_topics())
        .await
        .map_err(|error| MqttError::Subscribe(error.to_string()))?;
    let retained = messages.retained().await;
    let owner_now = retained_payload(&retained, &naming.owner_topic());
    if owner_now != checked_owner.as_deref() {
        let other = owner_now.map_or_else(String::new, |mark| {
            format!(" (its mark: `{}`)", String::from_utf8_lossy(mark))
        });
        return Err(MqttError::AnotherBridge(format!(
            "another bridge started on the topics of {}{other} while this one checked: this one \
             does not start. Stop the other one, or give this one another TOPIC_PREFIX",
            naming.status_topic()
        )));
    }
    let settings = settings_from(&naming, &retained);
    drop(retained);
    let marked = client
        .publish(
            Publish::text(naming.owner_topic(), &mark)
                .qos(QoS::AtLeastOnce)
                .retain(true),
        )
        .await;
    if let Err(error) = marked {
        tracing::warn!(
            "floor heating: could not publish to {}: {error}",
            naming.owner_topic()
        );
    }
    let attached = builder.attach(client.clone());
    let entities: Entities = (*attached).clone();
    *owner.lock().await = Some(attached);
    tracing::info!(
        status = naming.status_topic(),
        "floor heating: publishing on {}/; the bridge status is online",
        naming.prefix()
    );
    let mut live = Live {
        settings,
        force_controls: BTreeSet::new(),
        seen_control: bridge.snapshot().control.as_ref().map_or(0, |c| c.seq),
        command_minute: None,
        command_lines: 0,
        commands_left_out: 0,
        bridge,
        entities: &entities,
        naming: &naming,
        rooms: HashMap::new(),
        declared_said: false,
        declare_failed: BTreeSet::new(),
        seen_write: bridge.snapshot().write.as_ref().map_or(0, |w| w.seq),
        force: BTreeSet::new(),
        house: LiveHouse::default(),
        status: LiveStatus::default(),
        editors: Editors::default(),
    };
    let mut snapshots = bridge.watch();
    let mut house = bridge.watch_house();
    let mut connection = entities.watch_state();
    let mut heartbeat = tokio::time::interval(HEARTBEAT);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let heartbeat_topic = naming.heartbeat_topic();
    loop {
        live.tick().await;
        super::changes::evaluate(bridge);
        tokio::select! {
            message = messages.next() => {
                match message {
                    Some(Ok(message)) => live.message(&message).await,
                    Some(Err(lagged)) => tracing::warn!(%lagged, "floor heating: messages of the bridge were dropped"),
                    None => return Err(closed_or_ended(&client)),
                }
            }
            _ = snapshots.changed() => {}
            _ = house.changed() => {}
            _ = connection.changed() => {
                if let ConnectionState::Closed(reason) = &*connection.borrow() {
                    return Err(MqttError::Closed(reason.to_string()));
                }
            }
            _ = heartbeat.tick() => {
                if let Err(error) = client.publish(Publish::text(&heartbeat_topic, &mark)).await {
                    tracing::debug!("floor heating: no heartbeat sent: {error}");
                }
            }
            () = tokio::time::sleep(TICK) => {}
        }
    }
}

fn closed_or_ended(client: &Client) -> MqttError {
    match client.state() {
        ConnectionState::Closed(reason) => MqttError::Closed(reason.to_string()),
        _ => MqttError::Ended,
    }
}

/// Waits, publishing nothing, while another bridge may publish (see [`Rival`]); ends with
/// [`MqttError::AnotherBridge`] when one is heard.
async fn stand_back(
    rival: &mut Rival,
    messages: &mut Subscription,
    naming: &Naming,
) -> Result<(), MqttError> {
    let mut said = false;
    loop {
        if let Some(why) = rival.alive() {
            return Err(MqttError::AnotherBridge(why));
        }
        let Some(reason) = rival.present(Instant::now()) else {
            if said {
                tracing::info!("floor heating: no other bridge is heard: going ahead");
            }
            return Ok(());
        };
        if !said {
            said = true;
            tracing::warn!(
                "floor heating: STANDING BACK, not publishing yet: {reason}. If another bridge \
                 is heard, this one ends"
            );
        }
        tokio::select! {
            message = messages.next() => match message {
                Some(Ok(message)) if !message.retain => {
                    if let Some(parts) = naming.parts(&message.topic) {
                        rival.heard(&message.topic, &parts, &message.payload, Instant::now());
                    }
                }
                Some(_) => {}
                None => return Err(MqttError::Ended),
            },
            () = tokio::time::sleep(TICK) => {}
        }
    }
}

struct Live<'a> {
    /// The lengths of the next pause and the next vacation (see [`live_controls`]).
    settings: ControlSettings,
    /// Object ids of controls whose state is published again even if it did not change.
    force_controls: BTreeSet<String>,
    seen_control: u64,
    /// The minute that the command log lines are counted in, and how many are left out in it.
    command_minute: Option<Instant>,
    command_lines: u32,
    commands_left_out: u32,
    bridge: &'a Bridge,
    entities: &'a Entities,
    naming: &'a Naming,
    rooms: HashMap<String, LiveRoom>,
    declared_said: bool,
    declare_failed: BTreeSet<String>,
    seen_write: u64,
    /// Rooms whose state is published again even if it did not change.
    force: BTreeSet<String>,
    /// The read-only entities of the house (declared once something is known about it).
    house: LiveHouse,
    /// "Last command" and "Last read".
    status: LiveStatus,
    /// The drafts of the schedule editors (see [`schedule_editor`]).
    editors: Editors,
}

impl Live<'_> {
    /// A message of the subscription to `danfoss/#`.
    async fn message(&mut self, message: &Message) {
        // What the broker held when the bridge subscribed (again) is state, not news: a command
        // that is retained at the broker, or replayed at a reconnect, does nothing.
        if message.retain {
            return;
        }
        if let Some(target) = live_controls::parse_topic(self.naming, &message.topic) {
            let payload = String::from_utf8_lossy(&message.payload).into_owned();
            self.control(&target, &payload);
            return;
        }
        if let Some([room, "set"]) = self.naming.parts(&message.topic).as_deref() {
            let payload = String::from_utf8_lossy(&message.payload).into_owned();
            self.command(room, &payload);
        }
    }

    /// Whether this command may be put in the log (see [`COMMAND_LINES_PER_MINUTE`]).
    fn may_log_command(&mut self) -> bool {
        let now = Instant::now();
        if self
            .command_minute
            .is_none_or(|start| now - start >= Duration::from_secs(60))
        {
            if self.commands_left_out > 0 {
                tracing::warn!(
                    "floor heating: {} commands were left out of the log in the last minute",
                    self.commands_left_out
                );
            }
            self.command_minute = Some(now);
            self.command_lines = 0;
            self.commands_left_out = 0;
        }
        if self.command_lines < COMMAND_LINES_PER_MINUTE {
            self.command_lines += 1;
            true
        } else {
            self.commands_left_out += 1;
            false
        }
    }

    /// A command for one of the controls (see [`live_controls`]): judged, then asked of the
    /// bridge, which writes it. The control is shown as the controller has it when it comes to an
    /// end, and at once when the command is not even understood.
    fn control(&mut self, target: &Target, payload: &str) {
        let log = self.may_log_command();
        let shown = short(payload);
        let snapshot = self.bridge.snapshot();
        if let Target::Editor(editor) = target {
            self.editor(editor, payload, &snapshot, log);
            return;
        }
        let action = live_controls::command(
            target,
            payload,
            &snapshot,
            &self.bridge.house(),
            &self.settings,
        )
        .and_then(|action| match action {
            Action::PauseHours(_) | Action::VacationDays(_) if self.bridge.read_only() => {
                Err(super::bridge::READ_ONLY.to_owned())
            }
            action => Ok(action),
        });
        match action {
            Ok(Action::Ask(wanted)) => {
                self.bridge.submit(HOME_ASSISTANT, wanted, None);
            }
            Ok(Action::PauseHours(hours)) => {
                self.settings.pause_hours = hours;
                self.remember("the length of a pause", hours, log);
                self.bridge.note_command(
                    format!("set the length of a pause to {hours} hours"),
                    CommandState::Done,
                    String::new(),
                );
            }
            Ok(Action::VacationDays(days)) => {
                self.settings.vacation_days = days;
                self.remember("the length of a vacation", days, log);
                self.bridge.note_command(
                    format!("set the length of a vacation to {days} days"),
                    CommandState::Done,
                    String::new(),
                );
            }
            Err(why) => {
                self.bridge.note_command(
                    format!("{} to {shown}", describe_target(target, &snapshot)),
                    CommandState::Refused,
                    refusal_detail(&why),
                );
                if log {
                    tracing::warn!(
                        "floor heating: the command `{shown}` for a control is refused: {why}; \
                         the real value is published again"
                    );
                }
                match target {
                    Target::House(control) => {
                        self.force_controls
                            .insert(live_controls::setting_object_id(*control));
                    }
                    Target::Zone(zone) => {
                        self.force_controls
                            .insert(format!("danfoss_{}", live_controls::zone_mode_name(zone)));
                    }
                    Target::Room(slug, control) => {
                        self.force_controls
                            .insert(format!("danfoss_{slug}_{}", control.object_name()));
                    }
                    Target::Schedule(ScheduleTarget { owner, group }) => {
                        self.force_controls.insert(owner.group_object_id(*group));
                    }
                    Target::Editor(_) => {}
                }
            }
        }
    }

    /// A command for the schedule editor: a dropdown changes the draft (nothing is sent), Save
    /// hands the draft to the same code as a text typed for those days.
    fn editor(&mut self, target: &EditorTarget, payload: &str, snapshot: &Snapshot, log: bool) {
        let view = self.bridge.house();
        let infos = schedule_entities::owner_infos(&view, snapshot, Instant::now());
        let Some(info) = infos.iter().find(|i| i.key == target.owner) else {
            if log {
                tracing::warn!("floor heating: a command for an editor that has no owner: ignored");
            }
            return;
        };
        let Some(week) = info.week else {
            if log {
                tracing::warn!(
                    "floor heating: a command for the editor of {} before its schedule was read: \
                     ignored",
                    info.name
                );
            }
            return;
        };
        let ignored = |why: &str| {
            if log {
                tracing::warn!(
                    "floor heating: the editor of {}: `{}` is {why}: ignored",
                    info.name,
                    short(payload)
                );
            }
        };
        self.editors.sync(&infos);
        match target.what {
            EditorControl::Days => match schedule_editor::parse_days(payload) {
                Some(days) => self.editors.select_days(&target.owner, days, week),
                None => ignored("not one of the options"),
            },
            EditorControl::From(n) | EditorControl::To(n) => {
                let is_end = matches!(target.what, EditorControl::To(_));
                match schedule_editor::parse_slot(payload, is_end) {
                    Some(value) => {
                        self.editors.set_slot(
                            &target.owner,
                            2 * (n - 1) + usize::from(is_end),
                            value,
                        );
                    }
                    None => ignored("not one of the options"),
                }
            }
            EditorControl::Save => self.save_draft(&target.owner, snapshot),
        }
    }

    /// Save: the draft as text, through [`live_controls::command`] like a typed day.
    fn save_draft(&mut self, owner: &OwnerKey, snapshot: &Snapshot) {
        let Some(editor) = self.editors.get_mut(owner) else {
            return;
        };
        let group = editor.group();
        let target = Target::Schedule(ScheduleTarget {
            owner: owner.clone(),
            group,
        });
        let command = format!(
            "{} to the editor's draft",
            describe_target(&target, snapshot)
        );
        let draft = editor.draft();
        let Some(text) = draft.text else {
            self.bridge.note_command(
                command,
                CommandState::Refused,
                refusal_detail(&draft.problem.unwrap_or_default()),
            );
            return;
        };
        editor.remember_save(draft.periods);
        match live_controls::command(
            &target,
            &text,
            snapshot,
            &self.bridge.house(),
            &self.settings,
        ) {
            Ok(Action::Ask(wanted)) => self.bridge.submit(HOME_ASSISTANT, wanted, None),
            Ok(_) => {}
            Err(why) => {
                self.bridge
                    .note_command(command, CommandState::Refused, refusal_detail(&why));
            }
        }
    }

    /// Says that a length the bridge keeps was changed (its number keeps it at the broker).
    fn remember(&mut self, what: &str, value: u32, log: bool) {
        if log {
            tracing::info!("floor heating: Home Assistant sets {what} to {value}");
        }
    }

    /// A new setpoint from Home Assistant.
    fn command(&mut self, slug: &str, payload: &str) {
        let log = self.may_log_command();
        let raw_payload = payload;
        let payload = short(payload);
        let snapshot = self.bridge.snapshot();
        let Some(live) = self.rooms.get(slug) else {
            if log {
                tracing::warn!(
                    "floor heating: a command for `{}`, which is not a room of the controller: \
                     ignored ({payload})",
                    short(slug)
                );
            }
            return;
        };
        let Some(room) = snapshot.rooms.iter().find(|r| r.id == live.room_id) else {
            if log {
                tracing::warn!(
                    "floor heating: a command for {} but the room is not listed now",
                    live.ids.name
                );
            }
            self.bridge.note_command(
                format!("set {} to {payload}", live.ids.name),
                CommandState::Refused,
                "The controller does not list this room right now.".to_owned(),
            );
            return;
        };
        let verdict = if self.bridge.read_only() {
            Verdict::Refuse(super::bridge::READ_ONLY.to_owned())
        } else {
            judge(raw_payload, room)
        };
        match verdict {
            Verdict::Write(celsius) => {
                if log {
                    tracing::info!(
                        "floor heating: Home Assistant sets {} to {celsius} C (asked for \
                         {payload})",
                        room.name
                    );
                }
                self.bridge.write(room.id, celsius);
            }
            Verdict::Already(celsius) => {
                if log {
                    tracing::info!(
                        "floor heating: {} is at {celsius} C already; nothing written",
                        room.name
                    );
                }
                self.bridge.note_command(
                    format!("set {} to {celsius} C", room.name),
                    CommandState::Done,
                    String::new(),
                );
            }
            Verdict::Refuse(why) => {
                if log {
                    tracing::warn!(
                        "floor heating: the command `{payload}` for {} is refused: {why}; the \
                         real value is published again",
                        room.name
                    );
                }
                self.bridge.note_command(
                    format!("set {} to {payload}", room.name),
                    CommandState::Refused,
                    refusal_detail(&why),
                );
                self.force.insert(slug.to_owned());
            }
        }
    }

    /// Looks at how things are now and publishes what is different.
    async fn tick(&mut self) {
        let now = Instant::now();
        if !matches!(self.entities.state(), ConnectionState::Connected { .. }) {
            // A publish would wait for the broker; the connection's change wakes this up.
            return;
        }
        let snapshot = self.bridge.snapshot();
        // Before the first read as well: when the controller cannot be reached from the start,
        // "not sent" has to be readable.
        self.status
            .apply(self.entities, self.naming, &snapshot)
            .await;
        if snapshot.rooms.is_empty() {
            return;
        }
        super::changes::note_room_list(self.bridge, &snapshot.rooms);
        let stale_after = (self.bridge.timing().poll * 3).max(Duration::from_secs(600));
        let fresh =
            snapshot.halted.is_none() && snapshot.read_at.is_some_and(|at| now - at <= stale_after);
        let status_topic = self.naming.status_topic();

        let mut listed = BTreeSet::new();
        for room in &snapshot.rooms {
            let ids = self.naming.room(&room.name);
            listed.insert(ids.slug.clone());
            let config = ids.discovery_config(
                room.min_setpoint.unwrap_or(DEFAULT_MIN_SETPOINT),
                room.max_setpoint.unwrap_or(DEFAULT_MAX_SETPOINT),
                &status_topic,
            );
            let stale = self
                .rooms
                .get(&ids.slug)
                .is_none_or(|live| live.config != config || live.room_id != room.id);
            if stale {
                // A handle that is alive blocks declaring the same entity again.
                self.rooms.remove(&ids.slug);
                let declared = match Place::Room(ids.clone()).entities(self.entities, self.naming) {
                    Ok(device) => {
                        device
                            .declare_raw("climate", &ids.object_id(), config.clone())
                            .await
                    }
                    Err(error) => Err(error),
                };
                match declared {
                    Ok(entity) => {
                        self.declare_failed.remove(&ids.slug);
                        self.force.insert(ids.slug.clone());
                        self.rooms.insert(
                            ids.slug.clone(),
                            LiveRoom {
                                entity,
                                room_id: room.id,
                                ids: ids.clone(),
                                config,
                                gone: false,
                            },
                        );
                    }
                    Err(error) => {
                        if self.declare_failed.insert(ids.slug.clone()) {
                            tracing::warn!(
                                "floor heating: could not declare {}: {error}; trying again \
                                 later",
                                room.name
                            );
                        }
                        continue;
                    }
                }
            }
            let forced = self.force.remove(&ids.slug);
            let live = self.rooms.get_mut(&ids.slug).expect("declared above");
            live.gone = false;
            let mut puts: Vec<(String, String)> = vec![(
                ids.available_topic(),
                if fresh { "online" } else { "offline" }.to_owned(),
            )];
            if let Some(current) = room.ambient_temperature {
                puts.push((ids.current_topic(), temperature_text(current)));
            }
            if let Some(target) = room.setpoint_temperature() {
                puts.push((ids.target_topic(), temperature_text(target)));
            }
            puts.push((ids.action_topic(), action_of(room).to_owned()));
            for (topic, payload) in puts {
                let result = if forced {
                    live.entity.publish_state_forced(&topic, payload).await
                } else {
                    live.entity.publish_state(&topic, payload).await
                };
                if let Err(error) = result {
                    tracing::warn!("floor heating: could not publish to {topic}: {error}");
                }
            }
        }
        // A room the controller no longer lists is shown as unavailable, once.
        for live in self.rooms.values_mut() {
            if !listed.contains(&live.ids.slug) && !live.gone {
                live.gone = true;
                let topic = live.ids.available_topic();
                if let Err(error) = live.entity.publish_state(&topic, "offline").await {
                    tracing::warn!("floor heating: could not publish to {topic}: {error}");
                }
            }
        }
        if !self.declared_said && !self.rooms.is_empty() {
            self.declared_said = true;
            tracing::info!(
                "floor heating: {} climate entities declared",
                self.rooms.len()
            );
        }
        self.after_control(&snapshot);
        self.publish_house(&snapshot, now).await;
        self.after_write(&snapshot);
    }

    /// The entities for what is known about the house besides the rooms. Nothing is declared
    /// until something has been read (a bridge whose source reads only the rooms has none).
    async fn publish_house(&mut self, snapshot: &Snapshot, now: Instant) {
        let view = self.bridge.house();
        if view.is_empty() {
            return;
        }
        // What the controller has now decides which drafts are loaded again.
        self.editors
            .sync(&schedule_entities::owner_infos(&view, snapshot, now));
        let plan = live_house::plan(
            &view,
            snapshot,
            now,
            self.bridge.timing().poll,
            self.naming,
            &self.settings,
            &self.editors,
        );
        let forced = std::mem::take(&mut self.force_controls);
        self.house
            .apply_forced(self.entities, self.naming, plan, &forced)
            .await;
    }

    /// A control that came to an end (the bridge logged how): unless it took effect, what it shows
    /// is published again from the controller's state.
    fn after_control(&mut self, snapshot: &Snapshot) {
        let Some(report) = &snapshot.control else {
            return;
        };
        if report.seq <= self.seen_control {
            return;
        }
        self.seen_control = report.seq;
        if !report.ok {
            self.force_controls
                .extend(live_controls::object_ids(report.key, snapshot));
        }
    }

    /// A write that failed or whose outcome is unknown: the real value goes out again so
    /// that what Home Assistant shows snaps back to what the controller says.
    fn after_write(&mut self, snapshot: &Snapshot) {
        let Some(report) = &snapshot.write else {
            return;
        };
        if report.seq <= self.seen_write {
            return;
        }
        self.seen_write = report.seq;
        let room = snapshot.rooms.iter().find(|r| r.id == report.room_id);
        let name = room.map_or("?", |r| r.name.as_str());
        match &report.outcome {
            WriteOutcome::Done => {
                tracing::info!(
                    "floor heating: {name}: {} accepted by the controller; reading it back",
                    report.celsius
                );
            }
            WriteOutcome::Unknown(why) => {
                tracing::warn!(
                    "floor heating: {name}: whether {} was set is not known ({why}); the \
                     controller's own value is read and published",
                    report.celsius
                );
            }
            WriteOutcome::Failed(why) => {
                tracing::warn!(
                    "floor heating: {name}: {} was not set: {why}; the controller's own value \
                     is published again",
                    report.celsius
                );
            }
        }
        if !matches!(report.outcome, WriteOutcome::Done)
            && let Some(room) = room
        {
            self.force.insert(slug(&room.name));
        }
    }
}

/// The words for a zone in a sentence: `the living zone`.
fn zone_words(zone: &str) -> String {
    format!("the {} zone", zone.replace('_', " "))
}

/// What a command for a control is called: "set the pause", "set Kitchen at-home temperature".
fn describe_target(target: &Target, snapshot: &Snapshot) -> String {
    match target {
        Target::House(control) => format!(
            "set {}",
            match control {
                live_controls::HouseControl::Boost => "the ventilation boost",
                live_controls::HouseControl::Pause => "the pause",
                live_controls::HouseControl::PauseLength => "the length of a pause",
                live_controls::HouseControl::Vacation => "the vacation",
                live_controls::HouseControl::VacationLength => "the length of a vacation",
                live_controls::HouseControl::HomeNow => "home now",
                live_controls::HouseControl::VacationTemperature => "the vacation temperature",
                live_controls::HouseControl::MarkAlarmsRead => "the mark-alarms-read button",
            }
        ),
        Target::Zone(zone) => format!("set {}'s mode", zone_words(zone)),
        Target::Editor(EditorTarget { owner, .. }) => format!(
            "set the editor of {}",
            match owner {
                OwnerKey::Zone(zone) => zone_words(zone),
                OwnerKey::Room(slug) => slug.clone(),
            }
        ),
        Target::Schedule(ScheduleTarget { owner, group }) => {
            let owner = match owner {
                OwnerKey::Zone(zone) => zone_words(zone),
                OwnerKey::Room(room_slug) => snapshot
                    .rooms
                    .iter()
                    .find(|room| &slug(&room.name) == room_slug)
                    .map_or(room_slug.clone(), |room| room.name.clone()),
            };
            format!("set {owner}'s {}", group.label())
        }
        Target::Room(room_slug, control) => {
            let name = snapshot
                .rooms
                .iter()
                .find(|room| &slug(&room.name) == room_slug)
                .map_or(room_slug.as_str(), |room| room.name.as_str());
            format!(
                "set {name} {}",
                match control {
                    live_controls::RoomControl::AtHome => "at-home temperature",
                    live_controls::RoomControl::Away => "away temperature",
                    live_controls::RoomControl::Mode => "mode",
                }
            )
        }
    }
}
