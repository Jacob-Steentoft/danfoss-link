# danfoss-link

A client for the Danfoss Link CC, the central controller of a Danfoss Link heating system, written
in pure Rust. It reaches the controller the way the phone app does, through the vendor's relay on
the internet: it pairs with a code from the controller's screen, reads rooms, schedules, modes,
alarms and settings, and sends the writes the controller is known to take (a room's target, its
temperatures, mode and weekly schedule, the living zone, "home now", vacation, pause, boost, the
vacation temperature, on/off devices, alarms), each checked against a fresh read and dry-runnable.

| Crate | What it is |
|---|---|
| [`danfoss-link`](crates/danfoss-link) | the client library, with example tools (`pair`, `rooms`, `survey`, `control`) and a fake relay and controller for tests (feature `testing`) |
| [`danfoss-link-bridge`](crates/danfoss-link-bridge) | a program that shows the controller in Home Assistant over MQTT discovery and carries out its commands; its entities, topics and settings are in [`docs/entities.md`](docs/entities.md) |

Everything is pure Rust on the RustCrypto crates: the brainpoolP320r1 curve, the app's certificates,
TLS 1.2, the relay protocol and PACE pairing. There is no C code and no OpenSSL.

## Status

Early (0.1). Tested against one controller with firmware 4.2.1797. The controller is only
reachable through the vendor's relay, so the client needs an internet connection; no local path is
known to work. [`docs/protocol.md`](docs/protocol.md) describes what the relay and the controller
do, and what is still unknown.

## Getting started

You need a Danfoss Link CC that works with the Danfoss Link phone app, Home Assistant with its MQTT
integration and a broker, and the controller's touch screen for a pairing code.
[`docs/setup.md`](docs/setup.md) is the full guide, for three ways to run the bridge:

- **A. The Home Assistant add-on**: add `https://github.com/Jacob-Steentoft/danfoss-link` as a
  repository in Home Assistant's add-on (app) store and install **Danfoss Link bridge**
  ([guide](docs/setup.md#path-a-the-home-assistant-add-on)).
- **B. A container**: `ghcr.io/jacob-steentoft/danfoss-link-bridge`, for Docker, Compose or Podman
  ([guide](docs/setup.md#path-b-a-container-docker-or-podman)).
- **C. From source**: `cargo install danfoss-link-bridge`, with a systemd unit
  ([guide](docs/setup.md#path-c-cargo-install-and-systemd)).

[`docs/security.md`](docs/security.md) says what is sent where and how the credentials are kept.

## Not affiliated

Danfoss and Danfoss Link are trademarks of Danfoss A/S. This project is not affiliated with,
endorsed by or supported by Danfoss or Trifork. The protocol knowledge comes from the open-source
[`Ole-JH/ha-danfoss-link`](https://github.com/Ole-JH/ha-danfoss-link); see [NOTICE.md](NOTICE.md).

## Licence

MIT, see [LICENSE](LICENSE). Third-party material and its licences are listed in
[NOTICE.md](NOTICE.md).
