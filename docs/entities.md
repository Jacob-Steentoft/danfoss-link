# The bridge in Home Assistant: entities, topics and settings

`danfoss-link-bridge` reads a Danfoss Link CC controller and shows it in Home Assistant through
MQTT discovery. Home Assistant needs nothing but its MQTT integration, connected to the same
broker as the bridge. This page lists everything the bridge creates and every setting it takes.

The examples use a house with the rooms "Living room", "Kitchen" and "Bathroom", where the
living room and the kitchen are in the controller's zone `Living` and the bathroom is in no
zone.

## Devices

| Device | Identifier | What is on it |
|---|---|---|
| `Danfoss Link` (the `DEVICE_NAME` setting) | `danfoss_link_controller` | everything about the whole house |
| `Danfoss Link Kitchen` (`DEVICE_NAME` and the room's name) | `danfoss_link_kitchen` | one room's entities |

A room's id part (`kitchen`, `living_room`) is the **slug** of the room's name at the controller:
lower case, accents removed, everything that is not a letter or a digit turned into `_`
(`Living room` gives `living_room`, `Kælder 2` gives `kaelder_2`). Renaming a room at the
controller gives it new entities; the old ones stay, unavailable, until you delete them.

Home Assistant puts the device's name in front of an entity's name, so the room's `battery` shows as
"Danfoss Link Kitchen battery".

## The rooms

Every room the controller lists gets these, on its own device:

| Entity | Kind | Unique id | What it shows / does |
|---|---|---|---|
| (the device's name) | climate | `danfoss_link_<room>` | Current temperature, target temperature and whether the floor is heating. Setting the target writes the room's setpoint (in steps of 0.5 °C, within the room's limits). |
| at-home temperature | number | `danfoss_link_<room>_at_home_temperature` | The temperature of the room's at-home periods. Control. |
| away temperature | number | `danfoss_link_<room>_away_temperature` | The temperature of the room's away periods. Control. |
| battery | binary sensor | `danfoss_link_<room>_battery` | On when the controller has a low-battery alarm for the room's thermostat. Read-only. |
| mode | sensor (diagnostic) | `danfoss_link_<room>_mode` | Rooms in a zone only: the room's regulation (it follows the zone). Read-only. |
| mode | select | `danfoss_link_<room>_regulation_mode` | Rooms in no zone only: `Schedule` or `Manual`. Control. |

A room in no zone also has its own weekly schedule: see [Schedules](#schedules).

## The house

On the `Danfoss Link` device:

| Entity | Kind | Unique id | What it shows / does |
|---|---|---|---|
| House state | sensor | `danfoss_link_house_state` | What the controller says the house is doing: `at home`, `away`, `asleep`, `vacation`, `pause`, `boost` or `manual`. Read-only. |
| Outdoor temperature | sensor | `danfoss_link_outdoor_temperature` | The outdoor sensor's temperature, when the controller has one. Read-only. |
| Clock offset | sensor (diagnostic) | `danfoss_link_clock_offset` | How many seconds the controller's clock is ahead of the real time (negative: behind). Read-only. |
| Firmware version | sensor (diagnostic) | `danfoss_link_firmware_version` | The controller's firmware. Read-only. |
| Alarms | sensor | `danfoss_link_alarm_count` | How many alarms the controller has; the attribute `alarms` lists them. Read-only. |
| Heating problem | binary sensor | `danfoss_link_heating_problem` | On while the controller has an alarm at level warning or worse (or of no known level). Read-only. |
| Ventilation filter | binary sensor | `danfoss_link_ventilation_filter` | On while the ventilation unit asks for a new filter. Read-only. |
| House mode | sensor | `danfoss_link_house_mode` | The active house mode (`home now`, `vacation`, `pause`, `boost`), if any. Read-only. |
| House mode ends | sensor (timestamp) | `danfoss_link_house_mode_end` | When the active mode ends; unavailable when it has no end. Read-only. |
| Pause heating | switch | `danfoss_link_pause_heating` | On pauses the heating for "Pause length"; off resumes it. Control. |
| Pause length | number (1 to 72 hours) | `danfoss_link_pause_length` | How long the next pause lasts. Kept by the bridge (retained at the broker), 2 hours to start with. Control. |
| Vacation | switch | `danfoss_link_vacation` | On starts a vacation now, for "Vacation length" days (0: until you turn it off); off cancels it. Control. |
| Vacation length | number (0 to 60 days) | `danfoss_link_vacation_length` | The length of the next vacation. Kept by the bridge, 7 days to start with. Control. |
| Vacation status | sensor | `danfoss_link_vacation_status` | `off`, `planned` or `active`. Read-only. |
| Vacation starts, Vacation ends | sensors (timestamp) | `danfoss_link_vacation_starts`, `danfoss_link_vacation_ends` | When the planned or active vacation starts and ends. Read-only. |
| Vacation temperature | number | `danfoss_link_vacation_temperature` | The temperature the rooms keep during a vacation. Control. |
| Home now | switch | `danfoss_link_home_now` | On heats the rooms of the zones as if it were an at-home period now; off ends that. Control. |
| Ventilation boost | switch | `danfoss_link_ventilation_boost` | Starts and stops the ventilation unit's boost. Control. |
| Ventilation boost ends | sensor (timestamp) | `danfoss_link_ventilation_boost_end` | When the boost ends. Read-only. |
| Mark alarms read | button | `danfoss_link_mark_alarms_read` | Marks every unread alarm read. Control. |
| Last command | sensor | `danfoss_link_last_command` | What came of the last command from Home Assistant: `none`, `done`, `refused`, `not sent` or `not confirmed`. The attributes `command`, `detail` and `at` say which command, why, and when. Read-only. |
| Last read | sensor (timestamp) | `danfoss_link_last_read` | When the controller was last read. Read-only. |

## The zones

Every zone the controller lists gets, on the `Danfoss Link` device, with `<zone>` the slug of the
zone's name (`living` for `Living`):

| Entity | Kind | Unique id | What it shows / does |
|---|---|---|---|
| Living zone mode | select | `danfoss_link_<zone>_zone_mode` | The zone's regulation: `Schedule` or `Manual`. Control. |

and a weekly schedule (below). The controller takes changes for the zone `Living` only: a change
to another zone's mode or schedule is refused, and "Last command" says so.

## Schedules

Each zone, and each room in no zone, has a weekly schedule. A zone's entities are on the house's
device, named `<Zone> zone ...` ("Living zone Monday"); a room's are on the room's device.

| Entity | Kind | Unique id | What it shows / does |
|---|---|---|---|
| weekdays, weekend | text | zone: `danfoss_link_<zone>_zone_weekdays`; room: `danfoss_link_<room>_weekdays` | The at-home periods of Monday to Friday (or Saturday and Sunday) when those days are all the same, else `varies by day`. Setting it writes all those days. Control. |
| Monday ... Sunday | text | `danfoss_link_<zone>_zone_monday`, `danfoss_link_<room>_monday` ... | The at-home periods of one day. Control. |
| schedule | sensor | `danfoss_link_<zone>_zone_schedule`, `danfoss_link_<room>_schedule` | What the schedule says now and until when. Read-only. |
| editor days, editor from 1..3, editor to 1..3, editor save, editor draft | selects, button, sensor | `danfoss_link_<zone>_zone_editor_...`, `danfoss_link_<room>_editor_...` | A form for the schedule that needs no typing: pick the days, pick up to three at-home periods, press save. The draft sensor shows what would be saved. Control. |

A day is written as its at-home periods, `06:00-08:00, 16:00-22:00`; the rest of the day is away.
`away` is a day with no at-home period, `00:00-24:00` a whole day at home. When typing, `6-8, 16-22`
and `06.00 to 08.00` work too.

## Read-only and control

Entities marked "Control" send a request to the controller. With `DANFOSS_READ_ONLY=true` the bridge
still creates every entity and shows every state, refuses every command (nothing is sent), and
"Last command" says `refused` because the bridge is read-only.

A control always shows what the controller reports, never what was asked: a refused change snaps
back.

## When entities are unavailable

Every entity is unavailable while the bridge is offline (`<prefix>/bridge/status` is `offline`).
Most also depend on the read they show: a room's entities go unavailable when the controller stops
listing the room or has not been read for a while (the longer of ten minutes and three polls);
the house's entities when their own read is too old. "Last command" and "Last read" stay available
while the bridge is online, so that they can say what went wrong.

**Right after a start** some entities are unavailable for a few minutes. The rooms and the house's
state, modes and alarms are read at every poll; the zones, the temperature settings and each
room's weekly schedule are read about once an hour, one of them per poll so that a poll never asks
the controller more than six things. After a start that round begins with the zones, then the
temperature settings, then the rooms in the order the controller lists them. So, with the default
poll of 60 seconds, the zones' entities become available after the first poll, **Vacation
temperature** after the second, and the schedule entities of a room in no zone only when its
schedule has been read: with ten rooms, up to about twelve minutes after the start. This is
normal; they stay available from then on.

## MQTT topics

`<prefix>` is the `TOPIC_PREFIX` setting (`danfoss`), `<discovery>` the `DISCOVERY_PREFIX`
setting (`homeassistant`). Every state is retained; the heartbeat is not.

| Topic | Direction | What |
|---|---|---|
| `<prefix>/bridge/status` | bridge → | `online` while the bridge runs; `offline` at a clean stop and, as the connection's last will, when the bridge disappears. |
| `<prefix>/bridge/owner` | bridge → | The mark of the running bridge (its client id and a random part), written before it goes online. |
| `<prefix>/bridge/heartbeat` | bridge → | The running bridge's mark, every 30 seconds; not retained. |
| `<prefix>/<room>/current`, `/target`, `/action`, `/available` | bridge → | A room's temperature, target, `heating` or `idle`, and `online`/`offline`. |
| `<prefix>/<room>/set` | → bridge | A new target for the room (a number in °C). |
| `<prefix>/<room>/<what>` and `<prefix>/<room>/<what>/set` | both | A room's other entities (`at_home`, `away`, `battery`, `mode`, `regulation_mode`, `schedule`, `schedule_<day>`, `schedule_weekdays`, `schedule_weekend`, `editor_...`). |
| `<prefix>/_system/<name>` and `<prefix>/_system/<name>/set` | both | The house's and the zones' entities (`pause_heating`, `pause_length`, `living_zone_mode`, `living_zone_monday`, `last_command`, ...); `..._attributes` topics hold attributes. |
| `<prefix>/_system/online/<read>` | bridge → | `online`/`offline`: whether a read (`status`, `modes`, `alarms`, `zone`, ...) is fresh; the entities that depend on it use it for their availability. |
| `<discovery>/device/<device id>/config` | bridge → | One discovery config per device, with all its entities. |

### One bridge per prefix

Only one bridge may publish on a topic prefix. A bridge that starts while `<prefix>/bridge/status`
is `online` publishes nothing at first and listens, on a connection without a last will:

- it hears the heartbeat of another bridge (or a room's state from it): it stops at once with the
  error `another bridge is running on the topics of <prefix>/bridge/status (its mark: ...): this
  one does not start` and exits with status 1. A running bridge sends a heartbeat every 30
  seconds, so this happens within 30 seconds;
- the status turns `offline`: the other bridge stopped, and this one starts;
- it hears nothing for 90 seconds (three heartbeats): the `online` is taken for a leftover of a
  bridge that ended without its last will, and this one starts.

The bridge also uses `<client id>/fence` (the `MQTT_CLIENT_ID` setting) to know when the broker has
sent it every retained message. A broker with access rules must allow the bridge to publish and
subscribe to `<prefix>/#`, `<discovery>/#` and `<client id>/#`.

## Settings

Each setting is an environment variable, and also a flag of `danfoss-link-bridge run`
(`--mqtt-host`, `--poll-seconds`, ...; `danfoss-link-bridge run --help` lists them).

| Variable | Default | What |
|---|---|---|
| `MQTT_HOST` | (required) | The broker's host name or address. |
| `MQTT_PORT` | `1883` | The broker's port. |
| `MQTT_USER` | none | The user name at the broker. |
| `MQTT_PASSWORD` | none | The password at the broker. |
| `MQTT_PASSWORD_FILE` | none | A file that holds the password (instead of `MQTT_PASSWORD`; one line end is ignored). |
| `MQTT_CLIENT_ID` | `danfoss-link-bridge` | The client id at the broker. Two bridges on one broker need different ones. |
| `DANFOSS_CREDENTIALS_FILE` | (required) | The file `danfoss-link-bridge pair` wrote. It is the key to the controller: keep it private. |
| `DANFOSS_POLL_SECONDS` | `60` | How often the rooms are read, in seconds; at least 20. |
| `DANFOSS_READ_ONLY` | `false` | `true`: every command is refused and nothing is ever sent to the controller. |
| `DEVICE_NAME` | `Danfoss Link` | The name of the house's device; a room's device is this name and the room's. |
| `TOPIC_PREFIX` | `danfoss` | The first part of every topic of the bridge. |
| `DISCOVERY_PREFIX` | `homeassistant` | Home Assistant's MQTT discovery prefix. |
| `RUST_LOG` | `info,danfoss_link=warn,danfoss_link_bridge=info` | What the log shows (`debug` for much more). |
| `DANFOSS_RELAY` | the vendor's relay | **For testing only**: a relay address (`host:port`), such as the fake relay of the client's `fake_grid` example. |

Passwords and keys are never written to the log.

Changing `TOPIC_PREFIX` or `DEVICE_NAME` changes topics and names, not unique ids: Home Assistant
keeps the same entities. Two bridges for two controllers on one Home Assistant are not supported:
their unique ids would be the same.
