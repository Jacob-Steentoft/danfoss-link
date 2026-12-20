# The Danfoss Link protocol and REST interface

This page describes how the Danfoss Link CC (the central controller of a Danfoss Link heating
system) is reached through the vendor's relay, what its REST interface answers, and which writes it
accepts. It is the background to the `danfoss-link` crate; the crate's API documentation says how
each part is used.

## Sources and how sure each fact is

- **The reference.** The open-source Python integration
  [`Ole-JH/ha-danfoss-link`](https://github.com/Ole-JH/ha-danfoss-link) v0.5.0 (MIT) and the
  reverse-engineering notes in its `docs/`, which come from decompiling the Danfoss Link Android
  app 1.3.10 and from its author's controller (firmware 4.2.1724 and 4.2.1797). File names below
  are relative to its `custom_components/danfoss_link/` (`*.py`) or its repository root (`docs/`).
  `reference protocol.md` is its `docs/protocol.md`, `spec` its `docs/connection-spec.md`.
- **Observation.** Runs of this crate against the vendor's relay and a controller with firmware
  **4.2.1797**: a read-only walk of every known `GET` path, and writes of every kind listed below.

| Mark | Meaning |
|---|---|
| **seen** | A controller with firmware 4.2.1797 answered exactly this to this crate. |
| **live** | The reference's notes say it was tried on a real controller. |
| **code** | The reference sends or reads it (with or without a test against its own fake). |
| **docs** | Only named in the reference's notes (from the app's code or strings). |

Everything else is marked as a guess. The crate's model types read every answer tolerantly and keep
the raw JSON, so a value that differs from this page is shown, not lost.

## The connections

The phone app and this client never connect to the controller directly. Three TLS 1.2 connections
are involved:

1. **The control connection** to the vendor's relay (`mdg-danfoss.hosted.trifork.com`, port 443).
   It carries short protobuf-like messages: a handshake, the peer whitelist, and requests to place a
   call to a controller.
2. **The router hop**: a new TCP connection to the address and port the relay names for the call (in
   every observed run the relay's own address and port 443). A short routing handshake carries the
   token from the relay; then the bytes are passed through to the controller.
3. **The controller tunnel**: TLS 1.2 with the controller itself, inside the router hop, in the
   "app" profile. Pairing messages, and afterwards JSON requests to the controller's REST interface,
   go through it.

### The relay (control connection)

- The client's hello is accepted as it is (a fresh identity, no app properties). Cipher
  `ECDHE-ECDSA-AES256-GCM-SHA384` (0xC02C); key exchange on secp256r1 (group 23, 65-byte point),
  signed with `sha256+ecdsa`; **no extended master secret**, even when offered. The ServerHello has a
  32-byte session id and two extensions, `ec_point_formats [0]` then `renegotiation_info` (83 bytes
  in all).
- It sends two certificates: `CN=MDG Control v2,O=Trifork A/S,C=DK` (752 bytes, serial 2, valid
  2015-09-07 to 2125-03-14, issued by `CN=MDG CA,O=Trifork A/S,L=Aarhus,C=DK`) and the CA's own
  (777 bytes, self-signed, valid 2014-09-26 to 2124-04-02). Both carry brainpoolP320r1 keys **with
  the curve spelled out** (explicit parameters), key identifier = SHA-1 of the key bits, signatures
  ECDSA with SHA-256. The SHA-256 of the relay's SubjectPublicKeyInfo is
  `ce6f6a7140e6a4f6ef23ca5fda3f1f0eb4c607535fb2ea4540dae69c1e8d3096`. Both are in
  `crates/danfoss-link/tests/fixtures/captured/`.
- A CertificateRequest of 623 bytes: certificate types `[64, 1, 2]`, twelve signature algorithms
  and the names of the CAs it accepts (`Danfoss CC CA 1M`, `MDG CA` and others). A self-signed
  client certificate on brainpoolP320r1, signed with ECDSA and SHA-256 (0x0403), is accepted.
- The server's first flight arrives in two or three reads; from TCP connect to the end of the
  flight takes 0.04 to 0.06 s.
- Application frames: the client's `handshake` (tag 1) and `set_peer_whitelist` (tag 20) can be
  sent at once, as soon as the TLS handshake is done; the relay's own `handshake` frame (9 bytes)
  and the whitelist reply (tag 21, 2 bytes) arrive about 60 ms later. A whitelist of 0 peers (for
  pairing) and of 1 peer are both confirmed.
- `place_pairing_call` (tag 32) is answered within about 30 ms with result 0, **one router (the
  relay's own address and port 443)** and an **8-byte routing token** (reply payload 36 bytes).
  `place_call` (tag 10) is answered the same way (payload 95 bytes, the peer ID included).
- **A pairing code is used up by an attempt that got past `place_pairing_call`, even when the
  pairing then fails.** A second attempt with the same code gets result 1, `PEER_NOT_AVAILABLE`.
- **The relay cuts a control connection that sends nothing for five minutes**, without a goodbye,
  and sends no pings of its own. A ping from the client every 108 s (the app's interval) keeps it
  open; the relay answers in about 12 ms. Short-lived tools finish long before the cut; a program
  that keeps the connection open must ping ([`RelayOptions::client_ping`]).
- **Two programs with the same credentials push each other off the relay's control connection**:
  each loses its control connection when the other connects. Tunnels that are already open keep
  working. Programs that run at the same time should each have credentials of their own (a pairing
  each).
- The relay can drop connections for a minute or two now and then; a client reconnects.

### The router hop

- The routing handshake (31 bytes: `Handshake` tag 0, magic `0xf09d8c95`, version 1.0, the 8-byte
  token, protocol `tlsv1_2`) is answered within about 15 ms with one `PleaseHold` (3 bytes), and then
  `GoAhead` (12 bytes, protocol `tlsv1_2`) 0.4 to 0.9 s later. Nothing arrives between `GoAhead` and
  the client's TLS hello.

### The controller tunnel (app profile)

- The controller answers the client's app greeting (509 bytes, sent with record version 0x0301)
  0.5 to 0.8 s later with one flight of about 1030 bytes: a ServerHello (58 bytes: cipher 0xC02C,
  **no session id**, three extensions in this order: `renegotiation_info` (1 byte),
  `ec_point_formats [0, 1, 2]`, `heartbeat` (1 byte)); one certificate (about 730 bytes, subject
  `CN=Danfoss_CC_` followed by the controller's number, issued by
  `CN=Danfoss CC CA 1M,O=Trifork A/S,L=Aarhus,C=DK`, valid for about 110 years, key identifier =
  SHA-1 of the key bits, curve spelled out); a ServerKeyExchange with **group secp256r1 (23) and a
  65-byte point, signed with `sha512+ecdsa` (0x0603)** (the brainpoolP320r1 key signs SHA-512 cut to
  320 bits); a CertificateRequest of 38 bytes (types `[1, 2, 64]`, fifteen signature algorithms, no
  CA names); ServerHelloDone. No extended master secret.
- The reference describes a key exchange on brainpoolP320r1 under group 29. Firmware 4.2.1797 uses
  secp256r1; the client accepts both in the app profile.
- The controller's ChangeCipherSpec and Finished follow about 0.45 s after the client's flight (the
  device does its key work), then the first application record.
- The client pins the controller's SubjectPublicKeyInfo learnt in pairing, and checks that the
  certificate's key identifier is the stored peer ID.
- Every connection observed was closed by the client (`close_notify`, then `shutdown`, router hop
  first, then the control connection); the relay and the controller never closed first in a
  successful run.

## Pairing

The app's "pair new app" screen on the controller shows a code. The client sends it to the relay
(`place_pairing_call`), and then runs PACE with the controller through the tunnel.

- The password is the last five characters of the code and the rest (zeros included) is the pair
  ID; `-`, space, `.` and `,` are dropped from what is typed. Codes starting with `0000` are for a
  local path (see "The local network path") and are refused.
- **One attempt per code.** An attempt that reached the controller uses the code up, whether it
  succeeded or not (see the relay above). Codes also expire after a short time.
- Message order: the controller's `server_hello` (version 1.0, a **4-byte salt**, a **16-byte `iv`
  field** and a **64-byte encrypted nonce block**), then `xy` (83-byte payload, 81-byte point), `pk`,
  `proof` (64-byte hex text) and `contact_info` (12 bytes), each after the client's own. The
  controller calls itself `"Danfoss CC"`. From the hello to the last message takes about 2.3 s; the
  relay then confirms the whitelist with the controller's peer ID.
- After a successful pairing the stored peer ID is the controller's Subject Key Identifier (or the
  SHA-1 of its key bits if it has none).
- A controller that closes the connection instead of sending its proof is read as "wrong code".

The client reproduces these details of the reference exactly; the controller accepts them:

- The PACE secret π hashes the PEM *text* of both public keys (64 columns, `\n`, final newline).
  The key for the nonce is the 16-byte kπ padded with zeros to 32 bytes, AES-256-CBC, zero IV, no
  padding check; the controller's own `iv` field is ignored; only the first 40 bytes of the
  decrypted block are the nonce, the rest is dropped.
- Proofs are lowercase hex *text* (64 ASCII bytes), not raw bytes.
- The control handshake is sent without waiting for the relay; the relay's own handshake is
  ignored; a reply without an id answers the oldest waiting request; only the first router is used
  in pairing; the other routers are tried in order for a normal call.
- Request ids count 1, 2, ... and wrap at 0x7FFFFFFF; a response with another id is skipped (at
  most 50 times); a missing or non-error `status` is read as the reference reads it.
- The JSON of a request is compact and in the reference's key order. It is not escaped to ASCII;
  the requests are plain ASCII, so the bytes are the same.

The app's certificate must satisfy the controller: a self-signed certificate on brainpoolP320r1 with
the curve spelled out, whose Subject Key Identifier is the SHA-1 of the key bits.

## Requests through the tunnel

- The controller runs a small web server on `127.0.0.1:8000` inside itself. Through the tunnel the
  client sends it JSON requests: `{"method", "uri", "headers", "port": 8000, "content"}`. It answers
  with `{"id", "cc_time", "data": {"type": "JsonWebResponse", "data": {"status", "headers",
  "content"}}}`. `content` is the HTTP body spliced in as it is. `cc_time` is how many milliseconds
  the controller spent. (spec 4.3 and 4.4; `api/client.py:393-422`.)
- One message is one frame: a 16-bit length, then JSON. **Largest message: 65 535 bytes.** What the
  controller does with a bigger answer is unknown. `GET /api/rooms` is about 360 bytes per room; one
  room with its weekly schedule is 3 to 4 kB.
- An empty body makes the controller's JSON invalid (`"content":}}`). The app repairs it, the
  reference does not; this client does.
- Success is status 200 to 399; 400 and up is an error. A busy controller answers
  `503 "Service Unavailable (from cc_json)"` (at most 17 requests in flight; spec section 5). The
  client sends one request at a time.
- A write with a wrong shape answers `400 "JSON content does not conform to JSON Schema."` followed
  by every schema that path accepts. Other refusals have the body `{"errorMessages": [...]}`.
- The `uri` starts with `/`. A uri starting with `:` means another local port on the controller
  (spec 4.3); the client refuses it.
- **Nothing is pushed.** The controller never sends unsolicited messages on the tunnel; a change is
  noticed only by polling. The reference polls every 60 s (about seven requests), and reads each
  room's schedule (`GET /api/rooms/{id}`) hourly. The app's "push registration" is for the phone's
  notifications from the cloud.
- Idle tunnels: the app closes after 60 s, the controller after 150 to 200 s (spec section 5). The
  client opens a fresh tunnel after 50 s idle and retries a dead `GET` once.
- **The controller's clock can be minutes off**: it can be several minutes fast (the reference
  reports up to 18 minutes). Times in modes are on *its* clock; the client measures the offset from
  `systemTime` against the real time and corrects (`model::ClockOffset`, as the reference's
  `cc_time.py`).

## Readable endpoints (`GET`)

### `/api/system/info`

**seen**: `name` (text, the name given to the home in the app), `serialNo` (text),
`version` (`"4.2.1797"`), `brandingType` (`"Danfoss"`), `systemTime` (for example
`"2026-11-04T16:49:02+01:00"`: an offset means the controller's local time, `Z` means UTC),
`uptime` (**text** `"d.hh:mm:ss"`, a .NET time span, not a number), `autoUpdateSoftware` (bool),
`limitPauseDuration` (bool; the reference never reads it). The app's code also knows
`wifiSignalStrengthDb`, `cpuLoadPercentage`, `memoryLoadPercentage` and `pingCallTime`; firmware
4.2.1797 does not send them. `name` and `serialNo` identify a home: the crate's tools keep them out
of the terminal and out of backups.

### `/api/system/status`

**seen**: `currentState`, `outdoorTemperature` (°C, with an outdoor sensor), `schedule` and
`normalSchedule`: flat lists of today's periods `{startTimeFromMidnight, endTimeFromMidnight,
state}` with the states `Asleep`, `AtHome`, `Away`.

- `currentState` is the state of the house schedule's current period: `AtHome` normally, `Pause`
  while a pause runs, `Vacation` while a vacation runs (it stays `AtHome` while one is only
  planned), `Manual` while the zone is on Manual.
- It can be **a list in one string**: `"AtHome, Boost"` while boost runs. The app cuts everything
  after the comma.
- With the zone on Manual the status has **no `schedule` and no `normalSchedule`** at all.

### `/api/system/apiversions`

**seen**: `{"versions": [1, 2, 3, 4]}`.

### `/api/rooms` and `/api/rooms/{id}`

`/api/rooms` returns an array; `/api/rooms/{id}` one room **with its weekly `schedule`**, which the
list leaves out (**seen**). Each room:

| Field | Type | Meaning |
|---|---|---|
| `id` | int | room id (0-based; ids need not be consecutive) |
| `name` | text | the name set in the app |
| `ambientTemperature` | number or null | measured, °C |
| `setpoint` | `{temperature, type}` | what the room heats to *now*. `type` is `Adjustable`, or `Fixed` while a pause or a vacation runs (the target is then the pause or vacation temperature and cannot be written) |
| `regulation` | `{type, atHomeSetpoint, awaySetpoint, manualSetpoint}` | `type` is `Schedule` or `Manual`; the three numbers are °C |
| `minSetpoint`, `maxSetpoint` | number | the allowed range (6 and 35 by default; see the pause temperature below) |
| `regulationState` | text | `Heating`, `Deadband` (**seen**); `Idle` (reference) |
| `state` | text | `Normal`; `Pause` while a pause runs; `Vacation` **as soon as a vacation is planned** (targets do not change until it starts), so it means "a vacation is planned or running" |
| `mode` | text | `Schedule` or `Manual`, equal to `regulation.type`, except `Pause` while a pause runs (Manual rooms too; their `regulation.type` stays) and `Vacation` while a vacation runs |
| `zone` | text | `Living` or `None` |
| `hasTemperatureSensor` | bool | **seen** |
| `sortOrder` | int | reference only: firmware 4.2.1797 does not send it |
| `floorSetpoint` | `{state, temperature}` | floor limit; reference only (the app's code) |
| `schedule` | object | only in `/api/rooms/{id}` |

The schedule is `{monday..sunday: [{startTimeFromMidnight, endTimeFromMidnight, state}]}`. Times
are text like `"06:00:00"`; the end of the day is `"1.00:00:00"` (a .NET time span). `state` is
`AtHome` or `Away` (`Asleep` appears only in the system schedule). A day covers 00:00 to 24:00 with
no gap, on a 15-minute grid. Periods hold no temperature: `AtHome` means the room's
`atHomeSetpoint`, `Away` its `awaySetpoint`. Rooms in the living zone show the zone's schedule; a
room with `zone: "None"` has its own.

### `/api/modes` and `/api/modes/{athome|vacation|pause|boost}`

An array, one entry per house mode the controller supports (`AtHome`, `Vacation`, `Pause`, and
`Boost` when a ventilation unit is connected); the single path answers one entry. Shape:
`{type, state, startTime?, endTime?, startTimeUtc?, endTimeUtc?, rooms?}`.

- `state`: `Inactive`, `Active`, and `Planned` (a vacation in the future).
- `rooms`: the room ids of an active "home now" (`AtHome`).
- Times: `yyyy-MM-ddTHH:mm:ss`, with no zone, **on the controller's clock**. With an offset in
  `systemTime` the local keys (`startTime`, `endTime`) are used; with `Z` the `...Utc` keys
  (reference). Anything outside 1970 to 2099 means "no date"; `2099-12-31T23:59:59` is "no end".
- With nothing overriding, every mode is `Inactive` and the house follows the weekly schedules.

### `/api/alarms` and `/api/alarms/{id}`

An array of `{id, isRead, createdDate, level, room, node, titleTextId, descriptionTextId,
helpTextId}`; everything except `id` and `isRead` is optional. `createdDate` has no zone.

- `level`: `Warning` and `Notice` are **seen**; `Error` and `Debug` are reference only.
- `room`: **seen as the room's name** on firmware 4.2.1797; the reference says it may be the id, as
  a number or text. An alarm about a ventilation unit has no `room`.
- `node`: the device, as `"<kind>-<number>"` (for example `RS-007`, a room thermostat) or
  `"<kind>-<number>|<name>"` (for example `HRV-005|Ventilation unit`: `HRV` is a Danfoss Air
  ventilation unit).
- Text ids are names of the app's string resources, for example
  `IDS_UA1_ALERTVIEWER_BATTERY_LOW_ALERT`, `IDS_UA1_ALERTVIEWER_HRV_FILTERWARNING_ALERT`,
  `IDS_UA2_ALERTDETAILS_BATTERY_LOW_DESCRIPTION` (not in the reference's table). The crate carries
  the English texts of 62 of them (`model::alarm_texts`, from the reference).
- **Alarms are the only way to learn about batteries and radio.** The controller reports no
  battery level or signal strength per thermostat; a `BATTERY_LOW`, `BATTERY_CRITICAL` or
  `NODE_DEAD` alarm with a `node` is all there is.

### `/api/onoffdevices` and `/api/onoffdevices/{id}`

An array of `{id, name, state: "On"|"Off", regulation, activitySimulationEnabled}` (reference; a
controller with none answers `[]`). These are on/off outputs (Link plugs, relays).

### `/api/settings/temperature`

**seen**: `{pauseTemperature: {minSetpoint, maxSetpoint, setpoint}, vacationTemperature:
{minSetpoint, maxSetpoint, setpoint}, temperatureScale}`. The ranges are 4 to 10 (pause) and 5 to
35 (vacation); `temperatureScale` is `"Celcius"`, **spelled that way**.

`GET /api/settings` answers **status 400 with no body at all** (the broken `"content":}}`).

### `/api/zones` and `/api/zones/living`

**seen**: the list has one zone; the single path answers the same object:
`{name: "Living", regulationType: "Schedule", rooms: [...], schedule: {monday..sunday}}`. Names are
capitalised in the data (`Living`) and lower case in the path (`living`).

### Not readable

- No endpoint lists thermostats, sensors or repeaters; the controller reports one temperature per
  room, and devices show up only as the `node` of an alarm.
- `/api/system/updatesoftware` is the firmware-update path; the crate's survey does not visit it.

## Writable endpoints

Every write below is a `control::Write` in the crate: planned, checked against a fresh read, and
dry-runnable. Each was accepted by a controller with firmware 4.2.1797 (status 200) unless said
otherwise.

**A successful write answers with the whole object as it is afterwards** (the room with its weekly
schedule, the zone, the alarm, the temperature settings; a `PUT` of a mode answers with the mode),
not an empty body.

| Method and path | Body (short) | Changes | Reversible | Danger |
|---|---|---|---|---|
| `PATCH /api/rooms/{id}` | `setpoint.temperature` | one room's target now | yes | harmless |
| `PATCH /api/rooms/{id}` | `regulation.atHomeSetpoint` / `awaySetpoint` / `manualSetpoint` | the plan's temperatures for a room | yes | low to medium |
| `PATCH /api/rooms/{id}` | `regulation.type` | Schedule or Manual (not in the living zone) | yes | medium |
| `PATCH /api/rooms/{id}` | `schedule` | whole days of one room's week | only with a saved copy | medium |
| `PATCH /api/zones/living` | `regulationType` | mode of every living-zone room | yes | medium |
| `PATCH /api/zones/living` | `schedule` | the living zone's week | only with a saved copy | medium |
| `PUT /api/modes/athome` | `state`, `rooms` | "home now" for chosen rooms | yes | low to medium |
| `PUT /api/modes/vacation` | `state`, `startTime`, `endTime` | whole house to the vacation temperature | yes ("home now" not restored) | medium to high |
| `PUT /api/modes/pause` | `state`, `endTime?` | **whole house to the pause temperature** | yes | **high in winter** |
| `PUT /api/modes/boost` | `state` | the ventilation unit's boost, two hours | yes | ventilation only |
| `PATCH /api/settings/temperature` | `pauseTemperature.setpoint` | the pause temperature **and every room's `minSetpoint`, for good** | **no** | whole house, lasting |
| `PATCH /api/settings/temperature` | `vacationTemperature.setpoint` | the vacation temperature | yes | medium |
| `PATCH /api/onoffdevices/{id}` | `state` | an output on or off | yes | depends on the output |
| `PATCH /api/alarms/{id}` | `isRead` | an alarm's read flag | yes | harmless |

### A room's target now: `PATCH /api/rooms/{id}`

Body `{"id": ID, "setpoint": {"temperature": 21.5}}` (`coordinator.py:307`).

- In **Schedule** mode it is a temporary override until the next period; the at-home and away
  temperatures do not change. In **Manual** mode it also sets `manualSetpoint`.
- Steps of 0.5; range `minSetpoint` to `maxSetpoint` of the room (5 to 35 if absent).
- While a pause or a vacation runs (setpoint `Fixed`) the client refuses it.

### A room's at-home, away or manual temperature: `PATCH /api/rooms/{id}`

Body `{"id": ID, "regulation": {"atHomeSetpoint": 21.0}}`, or `awaySetpoint`, or `manualSetpoint`
(`number.py:96-99`). Several keys in one request are accepted. While the room is in an at-home
period its target follows a new `atHomeSetpoint` at once. A `manualSetpoint` on a room on Schedule
changes nothing visible until the room goes to Manual.

`setpoint` and `regulation` cannot go in the same request: the controller has two schemas, one with
`setpoint` and `schedule`, one with `regulation` and `schedule`, each with
`additionalProperties: false`.

### A room's mode: `PATCH /api/rooms/{id}`

Body `{"id": ID, "regulation": {"type": "Schedule"}}` or `"Manual"` (`entity.py:88-92`).

- A room in the **living zone** is refused with 400 "Can't change regulation type of rooms that
  are part of the Living Zone": use the zone's mode.
- On Schedule the room's target is its schedule's; back on Manual it is `manualSetpoint` again.
- Switching to Manual removes the room from an active "home now", and Schedule does not put it back
  (reference protocol.md 445-469).

### A room's weekly schedule: `PATCH /api/rooms/{id}`

Body `{"id": ID, "schedule": {"monday": [period, ...], ...}}`; a period is
`{"startTimeFromMidnight": "06:00:00", "endTimeFromMidnight": "08:00:00", "state": "AtHome"}`.

- A day key **replaces that whole day**; days not sent keep their schedule. All seven days in one
  request are accepted.
- The controller's schema: states only `AtHome`/`Away`, `HH:MM:SS` starts, at least one period per
  day. The client also requires 00:00 to 24:00 covered with no gap and the 15-minute grid.
- Not for living-zone rooms (use the zone's schedule).

### The living zone's mode and schedule: `PATCH /api/zones/living`

Bodies `{"name": "Living", "regulationType": "Schedule"}` (or `"Manual"`; a flat key) and
`{"name": "Living", "schedule": {...}}`. The schema allows only `name`, `regulationType` and
`schedule`; the rooms in the zone cannot be changed over the network.

With the zone on Manual every zone room has `mode` and `regulation.type` `Manual` and heats to its
own `manualSetpoint`; the house state reads `Manual` and the status has no schedules. Back on
Schedule every target returns.

### "Home now": `PUT /api/modes/athome`

Body `{"type": "AtHome", "state": "Active", "rooms": [0, 2, 3]}`; end it with
`{"type": "AtHome", "state": "Inactive"}` (`coordinator.py:365-382`).

- The listed rooms heat to their at-home temperature now, whatever the schedule says. `rooms` is
  required.
- The controller gives it a start and an end by itself: the end is the start of the next at-home
  period of the schedule.
- The reference ends it and sends it again to change the list; whether `Active` alone also works
  is not known. The controller sometimes ends it on its own (reference).

### Vacation: `PUT /api/modes/vacation`

Plan: `{"type": "Vacation", "state": "Active", "startTime": "...", "endTime": "..."}`; the mode
reads `Planned` until the start, then `Active`, then `Inactive` after the end, by itself. Cancel or
end: `{"type": "Vacation", "state": "Inactive"}`. `{"type": "Vacation", "state": "Active"}` with no
times starts an open-ended vacation now (its answer has `startTime` only).

- During a vacation every room's `mode` and `state` are `Vacation` and its target is the vacation
  temperature with setpoint `Fixed`; the house state is `Vacation`.
- Planning a vacation ends an active "home now"; cancelling does not bring it back.

### Pause: `PUT /api/modes/pause`

`{"type": "Pause", "state": "Active", "endTime": "..."}`, or `{"type": "Pause", "state":
"Inactive"}` to resume (`coordinator.py:425-446`).

- **Every room, Manual ones too, goes to the pause temperature** (setpoint `Fixed`, `mode` and
  `state` `Pause`); the house state is `Pause`. Resume gives every room back its target. A timed
  pause ends by itself at its end time (on the controller's clock).
- `startTime` is refused (the schema allows only `type`, `state`, `endTime`).
- **With a ventilation unit or heat pump connected, a pause with no end is refused**: status 400,
  `{"errorMessages": ["Pause mode can't run with no end time when a HRV or heat pump is connected to
  the system."]}`.

### Boost: `PUT /api/modes/boost`

`{"type": "Boost", "state": "Active"}`; stop with `"Inactive"`. It is **the connected ventilation
unit's boost**: the controller gives it two hours by itself (`startTime`, `endTime`), the house
state reads `"AtHome, Boost"`, and no room changes.

### Pause and vacation temperatures: `PATCH /api/settings/temperature`

`{"vacationTemperature": {"setpoint": 15.0}}` (`number.py:123-126`) changes the temperature the
whole house uses during a vacation.

`{"pauseTemperature": {"setpoint": 6.5}}` is accepted too (neither the app nor the reference writes
it), but **it is not reversible**: every room's `minSetpoint` rises to the new pause temperature and
stays there when the old value is written back.

### An on/off device: `PATCH /api/onoffdevices/{id}`

`{"id": ID, "state": "On"}` or `"Off"` (`switch.py:77-82`; reference, live on another controller).
The controller accepts and stores it even for a dead node and reads `On` back about 30 s later,
though nothing switches.

### An alarm's read flag: `PATCH /api/alarms/{id}`

`{"id": ID, "isRead": true}` or `false` (`coordinator.py:448-452`). There is no delete.

### Times in writes

A planned time (a vacation's start and end, a pause's end) is a real moment. The client cuts it to
a whole minute, moves it to the controller's clock by adding the controller's offset **rounded to
whole minutes** (the reference's `round(drift / 60 s)`, `cc_time.py:36`; the reference rounds a tie
to the even minute, this client away from zero) and writes it in the controller's own format: local
time with no suffix when `systemTime` has an offset, UTC with a `Z` when it ends in `Z`. A clock
more than an hour off is refused, and so is a time after the next European summer-time change when
the controller writes local time (it is converted with today's offset, as the reference does, and
the controller may change its own offset at the change).

### Trying a write

The `control` example plans, checks and (with `--send`) sends one write. Without `--send` it only
reads and prints what it would send. With `--send --backup-dir DIR` it reads the whole house first,
saves it, prints the line that undoes the write, sends the request once, reads back and says whether
it took effect. A risky write also needs `--i-know`. A write whose connection breaks after its bytes
left is reported as unknown and never repeated. Try it against the fake controller first:

```sh
cargo run -p danfoss-link --features testing --example fake_grid -- --relay-port 14443 --seed-survey
```

then pair with the `pair` example and give `control` `--relay 127.0.0.1:14443` (the fake's clock
stands still: add `--pretend-now 1793806742` for anything with a time).

## What the phone app can do that the reference does not

- Weekly schedules for on/off devices (docs).
- Read the pause temperature and the floor heating limit (`floorSetpoint`).
- Firmware update (`/api/system/updatesoftware`).
- Push registration (phone notifications), sharing the house with another phone, revoking a
  pairing, several homes.
- Nothing is known about adding or removing devices, renaming or regrouping rooms, changing which
  rooms are in the living zone, factory reset or the controller's Wi-Fi setup over this interface.

## The local network path

From spec section 6 and reference protocol.md 126-133; never tried.

- The controller's configuration names a direct path without the cloud: mDNS service
  `_danfoss-mdg._tcp.local.` (instance name = the controller's peer id), TCP **port 14641**, TLS at
  once (the same profile and pairing check), then the frame `E4 B7 A4 01 | len | "cc_json"`; the
  controller answers `E4 B7 A4 81`, then the same JSON frames as through the relay.
- Pairing codes that start with `0000` are for this path. The reference and this client support
  cloud codes only.
- The reference's notes disagree about whether the controller listens on it at all.

## Not known

The fake controller in the crate guesses each of these.

1. What the relay says when it refuses a caller (`bye` reasons, a TLS alert), and whether it
   refuses unknown or unwhitelisted callers at `place_call` or later.
2. Whether a code is also used up by a failure *before* `place_pairing_call`, and by a wrong
   password in particular.
3. What a wrong password looks like on the wire: the controller closing the connection (assumed),
   a wrong proof, an error message, or silence (then the client reports a timeout).
4. Whether the controller sends its own proof without waiting for the client's.
5. The controller's idle limit for a tunnel (the client's 50 s is below the app's 60 s and the
   controller's 150 to 200 s).
6. What `limitPauseDuration` limits.
7. "Home now" during an away period, and for only some of the living zone's rooms.
8. What the controller answers to `/api/onoffdevices/{id}` and to values outside a room's limits
   or off the 0.5 step (the client refuses to send those).
9. Any other firmware than 4.2.1797, and a controller that does its key exchange on
   brainpoolP320r1 under group 29 (accepted, tested only against the fake).
10. Whether the controller changes its time-zone offset at the summer-time change.
11. What the controller does with an answer over 65 535 bytes.

[`RelayOptions::client_ping`]: https://docs.rs/danfoss-link/latest/danfoss_link/relay/struct.RelayOptions.html#structfield.client_ping
