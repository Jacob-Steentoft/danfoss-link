# Danfoss Link bridge

This add-on shows a Danfoss Link CC floor heating controller in Home Assistant: a thermostat for
every room, the house modes (pause, vacation, home now), the weekly schedules and the alarms. It
reaches the controller the way the Danfoss Link phone app does, through Danfoss' relay on the
internet (no local connection is known), and it talks to Home Assistant over MQTT.

It is not affiliated with, endorsed by or supported by Danfoss. It is experimental: it has been
tested on one controller, with firmware 4.2.1797.

## What you need

- A Danfoss Link CC controller that is connected to the internet and works with the Danfoss Link
  phone app.
- An MQTT broker, usually the **Mosquitto broker** add-on, and Home Assistant's **MQTT**
  integration connected to it. The add-on will not start without a broker.
- The controller's touch screen at hand, to get a pairing code.

## Installation

1. Add this repository: in Home Assistant go to **Settings → Apps** and select **Install app**
   (in older versions: **Settings → Add-ons → Add-on store**), open the **⋮** menu at the top
   right, select **Repositories**, and add `https://github.com/Jacob-Steentoft/danfoss-link`.
2. Find **Danfoss Link bridge** in the store and install it. Do not start it yet.
3. **Read only** is on by default: the first start shows everything and changes nothing. Leave it
   on until you have checked the entities.

## Pairing

The bridge pairs with the controller once, with a code from the controller's touch screen. The
code expires quickly and works for **one attempt only**, also an attempt that fails, so get it
last, when everything else is ready.

1. On the controller's touch screen, start **pair new app**. The controller shows a pairing
   code. If the code starts with `0000`, it is a code for the local network, which is not
   supported: choose the remote (internet) option.
2. Type the code into **Pairing code** on the add-on's **Configuration** tab (dashes and spaces do
   not matter) and save.
3. Start the add-on and open its **Log** tab. After a few seconds it says
   `Paired. Remove the pairing code from the add-on's configuration.`
4. Remove the code from the configuration and save. The bridge does not need it again.

If pairing fails, the log says why, and the add-on keeps running without doing anything. Get a
new code from the controller, put it in **Pairing code**, save, and restart the add-on (there is
no need to stop it first). The add-on never tries a code twice.

- **"the code does not match the one shown on the controller"**: the code was mistyped. It is
  used up all the same: get a new one.
- **"no controller is waiting for this code"**: the code expired, or its first part was mistyped.
  Get a new one.
- **"pairing failed before the relay was reached"**: the code was not used. Check the internet
  connection of Home Assistant and restart the add-on (get a new code if it has expired by then).

The phone app keeps working: the bridge is one more app on the controller.

## The first start

With **Read only** on, the bridge shows everything and changes nothing: every command from Home
Assistant is refused and nothing is sent to the controller.

1. Go to **Settings → Devices & services → MQTT → Devices**. There is a device called
   **Danfoss Link** for the whole house and one device per room, such as **Danfoss Link Kitchen**.
2. Check that the rooms, temperatures and the house state look right.
3. Switch **Read only** off on the **Configuration** tab, save, and restart the add-on.

Check that **Start on boot** is on, on the add-on's **Info** tab.

## Options

| Option | Default | What it does |
|---|---|---|
| `pairing_code` | empty | The code from the controller's screen, used once when the add-on is not paired yet. Remove it after pairing. |
| `app_name` | `Home Assistant` | The name the bridge gets in the controller's list of apps when it pairs. |
| `poll_seconds` | `60` | How often the controller is read, in seconds (20 to 3600). |
| `read_only` | `true` | `true`: every command is refused and nothing is ever sent to the controller. Switch it off once the entities look right. |
| `log_level` | `info` | `debug`, `info`, `warning` or `error`. Codes, keys and passwords are never logged. |
| `device_name` | `Danfoss Link` | The name of the house's device; a room's device is this name and the room's name. |
| `topic_prefix` | `danfoss` | The first part of every MQTT topic of the bridge. |
| `discovery_prefix` | `homeassistant` | Home Assistant's MQTT discovery prefix. Change it only if you changed it in the MQTT integration. |

Example:

```yaml
app_name: Home Assistant
poll_seconds: 60
read_only: true
log_level: info
device_name: Danfoss Link
topic_prefix: danfoss
discovery_prefix: homeassistant
```

The add-on gets the broker's address, user and password from the Supervisor (the Mosquitto broker
add-on gives every add-on a login of its own). A broker that needs TLS is not supported yet.

## What appears in Home Assistant

- A thermostat (`climate`) per room: the current temperature, the target, and whether the floor
  is heating. Setting the target writes the room's setpoint, in steps of 0.5 °C.
- Per room: the at-home and away temperatures, a low-battery sensor, and the room's mode.
- On the **Danfoss Link** device: the house state, the outdoor temperature, alarms, switches for
  **Pause heating**, **Vacation**, **Home now** and **Ventilation boost**, the lengths of the next
  pause and vacation, the vacation temperature, and **Last command**, which says what came of the
  last change asked from Home Assistant (`done`, `refused`, `not sent` or `not confirmed`).
- The weekly schedules of the zone and of the rooms that are in no zone, as text entities
  (`06:00-08:00, 16:00-22:30`) and as a schedule editor that needs no typing.

The full list is in
[docs/entities.md](https://github.com/Jacob-Steentoft/danfoss-link/blob/main/docs/entities.md).

## Things to know

- The controller drops off the relay for a minute or two every few hours. The entities are
  unavailable for that time; this is normal.
- A pause needs an end time when a ventilation unit or a heat pump is connected; the bridge always
  gives one (**Pause length**).
- **Ventilation boost** is the boost of a connected ventilation unit; it changes no room.
- Only the zone the controller calls **Living** takes changes for now; a change to another zone is
  refused and **Last command** says so.
- One controller per Home Assistant: a second bridge for a second controller would get the same
  ids.
- The credentials (the key to the controller) are in the add-on's private data and in Home
  Assistant's backups of it. Keep your backups protected.

## Removing it

1. Stop and uninstall the add-on. This deletes its credentials.
2. If the controller lists the bridge among its apps, remove it there.
3. In **Settings → Devices & services → MQTT → Devices**, delete the **Danfoss Link** devices.

The topics the bridge left at the broker (`danfoss/...`) are retained; the setup guide says how to
clear them.

## Help and bugs

Read the troubleshooting part of the
[setup guide](https://github.com/Jacob-Steentoft/danfoss-link/blob/main/docs/setup.md#troubleshooting)
first. Report bugs at
[github.com/Jacob-Steentoft/danfoss-link/issues](https://github.com/Jacob-Steentoft/danfoss-link/issues),
with the add-on's log. Never post a pairing code or the credentials. Report security problems
privately, as [SECURITY.md](https://github.com/Jacob-Steentoft/danfoss-link/blob/main/SECURITY.md)
describes.

## Licence

MIT. Danfoss and Danfoss Link are trademarks of Danfoss A/S.
