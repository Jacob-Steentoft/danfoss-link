# Changelog

All notable changes to the crates `danfoss-link` and `danfoss-link-bridge`, the container image and
the Home Assistant add-on. The format follows [Keep a Changelog](https://keepachangelog.com/), and
the versions [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.1.0]

First release. Tested against one controller with firmware 4.2.1797.

### danfoss-link

- Pairing with a code from the controller's screen through the vendor's relay (PACE), pure Rust
  (brainpoolP320r1, the app's certificates, TLS 1.2), with the controller's key pinned.
- Typed reads of the rooms, schedules, modes, alarms, zones and settings, and the writes the
  controller is known to take, each checked against a fresh read and dry-runnable.
- A fake relay and controller for tests (feature `testing`).

### danfoss-link-bridge

- `run`: the controller in Home Assistant over MQTT discovery: a thermostat per room, the house
  modes, the weekly schedules, the alarms, and a read-only mode.
- `pair`, `rooms`, `survey` and `control` to set it up and look at the controller.
- `addon`: runs as a Home Assistant add-on, with the broker from the Supervisor (over the
  add-on's Unix socket on Supervisor 2026.11 and later) and pairing once from the add-on's options.
- A container image (`ghcr.io/jacob-steentoft/danfoss-link-bridge`) and a Home Assistant add-on.
