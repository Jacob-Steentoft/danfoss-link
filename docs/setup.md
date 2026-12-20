# Setting up the Danfoss Link bridge

This guide puts a Danfoss Link CC floor heating controller into Home Assistant with
`danfoss-link-bridge`. It is written for Home Assistant users; the container and `cargo` paths need
a little more comfort with a terminal.

The bridge reaches the controller the way the Danfoss Link phone app does: through Danfoss' relay
on the internet. No local connection to the controller is known to work, so both the controller
and the bridge need the internet. The bridge talks to Home Assistant over MQTT: it announces every
entity with MQTT discovery, and Home Assistant needs no token for it.

This project is not affiliated with, endorsed by or supported by Danfoss. It has been tested on one
controller, with firmware 4.2.1797.

- [What you need](#what-you-need)
- [Path A: the Home Assistant add-on](#path-a-the-home-assistant-add-on)
- [Path B: a container (Docker or Podman)](#path-b-a-container-docker-or-podman)
- [Path C: cargo install and systemd](#path-c-cargo-install-and-systemd)
- [The first run: read only](#the-first-run-read-only)
- [What appears in Home Assistant](#what-appears-in-home-assistant)
- [Troubleshooting](#troubleshooting)
- [Removing the bridge](#removing-the-bridge)

## What you need

- **The controller**: a Danfoss Link CC that is connected to the internet and works with the
  Danfoss Link phone app.
- **Home Assistant with MQTT**: an MQTT broker and Home Assistant's MQTT integration connected to
  it. On Home Assistant OS the usual broker is the **Mosquitto broker** add-on; installing it sets
  up the integration too.
- **The controller's touch screen at hand**: pairing needs a code that the controller shows.

### About the pairing code

The bridge pairs with the controller once, like a new phone. On the controller's touch screen,
start **pair new app**; the controller then shows a code.

- The code **expires quickly**: have everything else ready before you ask for it.
- A code works for **one attempt only**, also an attempt that fails. After a failure, get a new
  code.
- A code that starts with `0000` is for the local network, which is not supported: choose the
  remote (internet) option on the controller.
- Dashes and spaces in the code do not matter.
- The phone app keeps working: the bridge is one more app on the controller.

Pairing produces a **credentials file**. It is the key to the heating: whoever has it can change
the controller's settings through the relay. Keep it private (the bridge writes it with mode 600),
back it up somewhere safe, and never commit it, post it or attach it to an issue.

## Path A: the Home Assistant add-on

For Home Assistant OS and Supervised installations. The add-on's own documentation (its
**Documentation** tab, or [`danfoss_link_bridge/DOCS.md`](../danfoss_link_bridge/DOCS.md)) has the
same steps in more detail.

1. **Add the repository.** Go to **Settings → Apps** and select **Install app** (in older
   versions: **Settings → Add-ons → Add-on store**). Open the **⋮** menu at the top right, select
   **Repositories**, enter `https://github.com/Jacob-Steentoft/danfoss-link` and select **Add**.
2. **Install** the **Danfoss Link bridge** add-on. Do not start it yet.
3. Leave **Read only** on (the default) for the first start.
4. **Get a code** from the controller's touch screen, type it into **Pairing code**, and save.
5. **Start** the add-on and open its **Log** tab. After a few seconds it says
   `Paired. Remove the pairing code from the add-on's configuration.`
6. **Remove the code** from the configuration and save.
7. Check the entities ([the first run](#the-first-run-read-only)), then switch **Read only** off,
   save, and restart the add-on. Check that **Start on boot** is on (the **Info** tab).

The add-on gets the broker's address and a login from the Supervisor; there is nothing to type for
MQTT. If pairing fails, the log says why, the add-on keeps running without doing anything, and the
code counts as used: put a new code in the configuration, save, and restart the add-on. The add-on
never tries the same code twice.

## Path B: a container (Docker or Podman)

The image `ghcr.io/jacob-steentoft/danfoss-link-bridge` is a static binary in an empty image, for
`amd64` and `arm64`. It runs as user 65532 and keeps the credentials in `/data`; the variable
`DANFOSS_CREDENTIALS_FILE` already points at `/data/credentials.json`. Use a named volume for
`/data`: it gets the right owner by itself. (A bind-mounted folder must be writable by user 65532:
`sudo chown 65532:65532 <folder>`, or `podman unshare chown 65532:65532 <folder>` for rootless
Podman.)

The bridge needs a login at the broker that may publish and subscribe to `danfoss/#`,
`homeassistant/#` and `danfoss-link-bridge/#` (see [Broker access rules](#broker-access-rules)).

### 1. Pair once

With the code from the controller's screen (replace `<code>`):

```sh
docker run --rm -it -v danfoss-link:/data ghcr.io/jacob-steentoft/danfoss-link-bridge:0.1.0 \
  pair --code <code> --out /data/credentials.json
```

(`podman run` takes the same arguments.) It prints `Paired with the controller. The credentials
are in /data/credentials.json`. `pair` never replaces an existing credentials file unless you add
`--force`. Its log leaves out the step-by-step lines of the connection; add `--verbose` to see them.
Check that it can read the controller:

```sh
docker run --rm -v danfoss-link:/data ghcr.io/jacob-steentoft/danfoss-link-bridge:0.1.0 rooms
```

### 2. Run it

```sh
docker run -d --name danfoss-link-bridge --restart unless-stopped \
  -v danfoss-link:/data \
  -e MQTT_HOST=192.0.2.10 -e MQTT_USER=danfoss-link -e MQTT_PASSWORD='<password>' \
  -e DANFOSS_READ_ONLY=true \
  ghcr.io/jacob-steentoft/danfoss-link-bridge:0.1.0
```

Every setting is in [`docs/entities.md`](entities.md#settings). Remove `DANFOSS_READ_ONLY=true`
after [the first run](#the-first-run-read-only).

### Docker Compose

`compose.yaml`, with the broker's password in a file next to it (`mqtt_password.txt`, one line):

```yaml
services:
  danfoss-link-bridge:
    image: ghcr.io/jacob-steentoft/danfoss-link-bridge:0.1.0
    restart: unless-stopped
    volumes:
      - danfoss-link:/data
    environment:
      MQTT_HOST: broker.example.org
      MQTT_USER: danfoss-link
      MQTT_PASSWORD_FILE: /run/secrets/mqtt_password
      DANFOSS_READ_ONLY: "true"
    secrets:
      - mqtt_password
    read_only: true
    cap_drop: [ALL]
    security_opt: [no-new-privileges:true]

volumes:
  danfoss-link:

secrets:
  mqtt_password:
    file: ./mqtt_password.txt
```

Pair with `docker compose run --rm danfoss-link-bridge pair --code <code> --out /data/credentials.json`,
then `docker compose up -d`. Note that Compose names the volume after the project
(`<folder>_danfoss-link`), so pair through `docker compose run` as shown, not `docker run`.

### Podman Quadlet

For Podman with systemd, as a rootless user. Store the broker's password as a Podman secret:

```sh
printf '%s' '<password>' | podman secret create danfoss-link-mqtt -
podman run --rm -it -v danfoss-link:/data ghcr.io/jacob-steentoft/danfoss-link-bridge:0.1.0 \
  pair --code <code> --out /data/credentials.json
```

`~/.config/containers/systemd/danfoss-link-bridge.container` (for a rootful service:
`/etc/containers/systemd/`):

```ini
[Unit]
Description=Danfoss Link bridge
Wants=network-online.target
After=network-online.target

[Container]
Image=ghcr.io/jacob-steentoft/danfoss-link-bridge:0.1.0
Volume=danfoss-link:/data
Environment=MQTT_HOST=broker.example.org
Environment=MQTT_USER=danfoss-link
Environment=MQTT_PASSWORD_FILE=/run/secrets/mqtt_password
Environment=DANFOSS_READ_ONLY=true
Secret=danfoss-link-mqtt,type=mount,target=/run/secrets/mqtt_password,uid=65532,mode=0400
ReadOnly=true
DropCapability=ALL
NoNewPrivileges=true

[Service]
Restart=on-failure
RestartSec=30

[Install]
WantedBy=default.target
```

Then `systemctl --user daemon-reload && systemctl --user start danfoss-link-bridge`, and
`loginctl enable-linger` so that it runs without a login. The log:
`journalctl --user -u danfoss-link-bridge -f`.

## Path C: cargo install and systemd

Needs Rust 1.89 or newer ([rustup.rs](https://rustup.rs)). The program is pure Rust; nothing else
needs installing.

```sh
cargo install danfoss-link-bridge
sudo install -m 755 ~/.cargo/bin/danfoss-link-bridge /usr/local/bin/
sudo useradd --system --home-dir /var/lib/danfoss-link-bridge --shell /usr/sbin/nologin danfoss-link
sudo install -d -o danfoss-link -g danfoss-link -m 700 /var/lib/danfoss-link-bridge
sudo -u danfoss-link danfoss-link-bridge pair --code <code> \
  --out /var/lib/danfoss-link-bridge/credentials.json
sudo install -d -m 700 /etc/danfoss-link-bridge
sudo sh -c "printf '%s' '<password>' > /etc/danfoss-link-bridge/mqtt_password"
sudo chmod 600 /etc/danfoss-link-bridge/mqtt_password
```

`/etc/systemd/system/danfoss-link-bridge.service`:

```ini
[Unit]
Description=Danfoss Link bridge
Wants=network-online.target
After=network-online.target

[Service]
Type=exec
User=danfoss-link
Group=danfoss-link
StateDirectory=danfoss-link-bridge
StateDirectoryMode=0700
Environment=DANFOSS_CREDENTIALS_FILE=/var/lib/danfoss-link-bridge/credentials.json
Environment=MQTT_HOST=broker.example.org
Environment=MQTT_USER=danfoss-link
LoadCredential=mqtt_password:/etc/danfoss-link-bridge/mqtt_password
Environment=MQTT_PASSWORD_FILE=%d/mqtt_password
Environment=DANFOSS_READ_ONLY=true
ExecStart=/usr/local/bin/danfoss-link-bridge run
Restart=on-failure
RestartSec=30
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6
CapabilityBoundingSet=

[Install]
WantedBy=multi-user.target
```

Check that the bridge can read the controller with the new file:

```sh
sudo -u danfoss-link danfoss-link-bridge rooms \
  --credentials /var/lib/danfoss-link-bridge/credentials.json
```

Then `sudo systemctl daemon-reload && sudo systemctl enable --now danfoss-link-bridge`. The log:
`journalctl -u danfoss-link-bridge -f`.

## The first run: read only

Start the bridge read-only the first time (`read_only` in the add-on, `DANFOSS_READ_ONLY=true`
elsewhere). It then shows everything and changes nothing: every command from Home Assistant is
refused, nothing is sent to the controller, and **Last command** says `refused`.

1. In Home Assistant go to **Settings → Devices & services → MQTT → Devices**. There is a
   **Danfoss Link** device for the whole house and a device per room, such as
   **Danfoss Link Kitchen**.
2. Check that the rooms, their temperatures and the house state match the controller.
3. Switch read-only off (remove `DANFOSS_READ_ONLY` or set it to `false`) and restart the bridge:
   - the add-on: switch **Read only** off, save, and restart the add-on;
   - `docker run`: remove the container (`docker rm -f danfoss-link-bridge`) and run it again
     without `-e DANFOSS_READ_ONLY=true`;
   - Docker Compose: edit `compose.yaml`, then `docker compose up -d` (it recreates the container);
   - Podman Quadlet: edit the `.container` file, then `systemctl --user daemon-reload &&
     systemctl --user restart danfoss-link-bridge` (for a rootful service the same without
     `--user`, with `sudo`);
   - systemd: edit the unit, then `sudo systemctl daemon-reload && sudo systemctl restart
     danfoss-link-bridge`.
4. Try one small change, such as a room's target, and watch **Last command** say `done`.

## What appears in Home Assistant

- A **thermostat** per room, with the current temperature, the target and whether the floor is
  heating. Setting the target writes the room's setpoint, in steps of 0.5 °C.
- Per room: the at-home and away temperatures, a low-battery sensor, and the room's mode.
- For the house: its state (`at home`, `away`, `asleep`, `vacation`, `pause`, ...), the outdoor
  temperature, the alarms, the switches **Pause heating**, **Vacation**, **Home now** and
  **Ventilation boost**, the lengths of the next pause and vacation, the vacation temperature and
  **Last command**.
- The weekly **schedules** of the living zone and of each room in no zone, as text
  (`06:00-08:00, 16:00-22:30`) and as an editor that needs no typing.

Every entity, topic and setting is in [`docs/entities.md`](entities.md).

### Dashboard cards

Plain Home Assistant cards; no custom cards. The entity ids below are what Home Assistant gives
with the default device name and rooms called "Kitchen", "Living room" and "Bathroom 1"; check
yours under the device.

A room's thermostat:

```yaml
type: thermostat
entity: climate.danfoss_link_bathroom_1
```

The house modes:

```yaml
type: entities
title: Floor heating
entities:
  - entity: sensor.danfoss_link_house_state
  - entity: switch.danfoss_link_home_now
  - entity: switch.danfoss_link_pause_heating
  - entity: number.danfoss_link_pause_length
  - entity: switch.danfoss_link_vacation
  - entity: number.danfoss_link_vacation_length
  - entity: sensor.danfoss_link_house_mode_ends
  - entity: sensor.danfoss_link_last_command
```

All rooms in one card:

```yaml
type: entities
title: Rooms
entities:
  - entity: climate.danfoss_link_kitchen
  - entity: climate.danfoss_link_living_room
  - entity: climate.danfoss_link_bathroom_1
```

## Troubleshooting

**Entities go unavailable for a minute or two every few hours.** The controller drops off the
relay now and then and comes back by itself; the bridge waits and reads again. This is normal.
Everything is unavailable while the bridge itself is stopped.

**Pairing says the code expired, or "no controller is waiting for this code" / "peer not
available".** The code was too old, mistyped, or used before. Get a new code from the controller
and pair again straight away.

**Pairing says "the code does not match the one shown on the controller".** The code was
mistyped (its last part). The attempt used the code up all the same: get a new one.

**Pairing says "This code was not sent; it can still be used."** Nothing reached the relay: the
text is not a code (or starts with `0000`), or the relay could not be reached. Fix that and try
the same code again, if it has not expired.

**Pairing failed for another reason.** The code is used up anyway; get a new one. If the error says
the relay could not be reached, the internet connection of the bridge is the problem (the bridge
needs to reach Danfoss' relay on TCP port 443).

**A pause is refused.** With a ventilation unit or a heat pump connected, the controller refuses a
pause without an end time. The bridge always sends one (**Pause length**, 1 to 72 hours).

**Ventilation boost does nothing to the rooms.** It is the boost of a connected ventilation unit,
which the controller runs for two hours; no room changes.

**There is no pause temperature to set.** On purpose: writing it raises every room's minimum
temperature to it, and that cannot be undone through the relay, so the bridge does not offer it.

**A change to a zone is refused.** Only the zone the controller calls **Living** takes changes
for now; **Last command** says when a change was refused and why.

**A second bridge stops at once with "another bridge is running on the topics of
danfoss/bridge/status".** Only one bridge may run on one broker and topic prefix. A bridge that
starts while another one runs hears the other's heartbeat (every 30 seconds) and exits with this
error before it publishes anything; the running one is not disturbed. Stop one of them. If the
other bridge was stopped without saying `offline`, the new one waits 90 seconds and then starts.

**Two controllers.** A second bridge for a second controller needs another `TOPIC_PREFIX` (and
another `MQTT_CLIENT_ID`), but that is not enough: its entities would get the same unique ids as
the first one's, so two controllers on one Home Assistant are not supported for now.

**Two bridges, or the add-on and a container, with the same credentials.** They push each other
off the relay. Run one, or pair each with its own code.

**Nothing shows up in Home Assistant.** Check that the MQTT integration is connected to the same
broker, that `DISCOVERY_PREFIX` matches the integration's discovery prefix (`homeassistant`), and
the bridge's log. `danfoss/bridge/status` says `online` while the bridge runs. Two log lines point
at the broker:

- `no MQTT connection, will try again ...`: the broker cannot be reached (wrong `MQTT_HOST` or
  `MQTT_PORT`, or the broker is down). The bridge keeps trying, waiting longer each time.
- `the MQTT broker refused the connection: giving up`, with `not authorized` or a bad user name
  or password in the line, then `the connection to the MQTT broker was closed`: the user name or
  password is wrong (`MQTT_USER`, `MQTT_PASSWORD`), or a broker access rule refuses the bridge. The bridge
  stops; under systemd or with a restart policy it is started again and again until the login
  is fixed.

**Some entities stay unavailable for the first minutes.** The vacation temperature and the
schedules of rooms in no zone are read one at a time after a start; see
[When entities are unavailable](entities.md#when-entities-are-unavailable).

### Broker access rules

A broker with access rules (ACLs) must let the bridge's user publish and subscribe to
`<prefix>/#` (`danfoss/#`), `<discovery prefix>/#` (`homeassistant/#`) and `<client id>/#`
(`danfoss-link-bridge/#`): the bridge uses `<client id>/fence` to know when the broker has sent
it every retained message. For Mosquitto:

```text
user danfoss-link
topic readwrite danfoss/#
topic readwrite homeassistant/#
topic readwrite danfoss-link-bridge/#
```

### Logs

The add-on has a `log_level` option. Elsewhere `RUST_LOG` sets what the log shows: the default is
`info,danfoss_link=warn,danfoss_link_bridge=info` (the client's step-by-step lines left out), for
`run` and for `pair`, `rooms`, `survey` and `control`; those four show the step-by-step lines with
`--verbose`. `RUST_LOG=debug` shows much more, including each step of the connection to the relay. Pairing codes, keys and passwords are never written to the log, but a debug log still
shows your room names and temperatures: look through it before you post it.

## Removing the bridge

1. Stop the bridge: uninstall the add-on, or remove the container, its volume (`docker volume rm
   danfoss-link`) or the systemd unit and `/var/lib/danfoss-link-bridge`. Removing the volume or the
   folder deletes the credentials, and with them the bridge's access.
2. If the controller lists the bridge among its apps, remove it there too.
3. Delete the **Danfoss Link** devices in **Settings → Devices & services → MQTT → Devices**.
4. Clear the topics the bridge left retained at the broker. With the Mosquitto clients, for
   the default prefix:

   ```sh
   mosquitto_sub -h <broker> -u <user> -P <password> -t 'danfoss/#' \
     --retained-only --remove-retained -W 5
   ```

   (`Timed out` at the end of the `mosquitto_sub` command is normal.)

   If deleting the devices did not clear their discovery topics, clear
   `homeassistant/device/danfoss_link_controller/config` and each room's
   `homeassistant/device/danfoss_link_<room>/config` the same way. Do not clear
   `homeassistant/#` as a whole: it holds other devices too.
