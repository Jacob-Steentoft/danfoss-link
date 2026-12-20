# danfoss-link-bridge

A bridge between a Danfoss Link CC heating controller and Home Assistant, over MQTT. It uses the
[`danfoss-link`](https://crates.io/crates/danfoss-link) client to read the controller through the
vendor's relay, and announces every room, zone, schedule and house setting to Home Assistant with
MQTT discovery. Home Assistant needs only its MQTT integration; no token is needed.

```text
danfoss-link-bridge pair --code 1234-5678-9012 --out /data/danfoss-credentials.json
MQTT_HOST=broker.local DANFOSS_CREDENTIALS_FILE=/data/danfoss-credentials.json danfoss-link-bridge run
```

- `run`: reads the controller once a minute (one request at a time, with backoff when it cannot
  be reached), publishes the states and carries out the commands from Home Assistant, each checked
  against a fresh read and sent once. `DANFOSS_READ_ONLY=true` shows everything and sends nothing.
- `pair`: turns the code from the controller's screen into a credentials file (mode 600 on Unix).
  A code is used up by any attempt that reaches the controller.
- `rooms`, `survey`: read-only looks at the controller.
- `control`: one write to the controller, a dry run unless `--send`.
- `addon`: runs as the Home Assistant add-on: reads its options, pairs once, gets the broker from
  the Supervisor, and runs the bridge.

Setting it up (the Home Assistant add-on, a container, or `cargo install` with systemd) is
described in
[`docs/setup.md`](https://github.com/Jacob-Steentoft/danfoss-link/blob/main/docs/setup.md).

On a clean stop (SIGTERM or Ctrl-C) the bridge closes the connection to the controller and sets
its status topic to `offline`; the broker does the same if the bridge disappears.

The entities, topics and settings are listed in
[`docs/entities.md`](https://github.com/Jacob-Steentoft/danfoss-link/blob/main/docs/entities.md).

Danfoss and Danfoss Link are trademarks of Danfoss A/S. This project is not affiliated with Danfoss
or Trifork.

Licensed under the MIT licence.
