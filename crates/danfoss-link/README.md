# danfoss-link

A client for the Danfoss Link CC, the central controller of a Danfoss Link heating system, written
in pure Rust. It reaches the controller the way the phone app does, through the vendor's relay on
the internet: it pairs with a code from the controller's screen, reads rooms, schedules, modes,
alarms and settings, and sends the writes the controller is known to take, each checked against a
fresh read and dry-runnable.

- Pairing: `danfoss_link::pairing::pair` turns a code into `Credentials` (keep the file secret: it
  is the key to the heating).
- Reading: `Client::rooms`, `Client::overview` and the typed reads in `danfoss_link::model`.
- Writing: `danfoss_link::control::Write`, planned and checked against a `Snapshot`, sent once by
  `Client::apply`; `read_only` clients refuse everything but `GET`.
- Testing: the `testing` feature provides `FakeGrid`, a fake relay and controller on 127.0.0.1.

The examples (`pair`, `rooms`, `survey`, `control`, `fake_grid`) are small tools; each starts with
a comment that says how to run it.

Tested against one controller with firmware 4.2.1797. The protocol and the controller's REST
interface are described in
[`docs/protocol.md`](https://github.com/Jacob-Steentoft/danfoss-link/blob/main/docs/protocol.md).

Danfoss and Danfoss Link are trademarks of Danfoss A/S. This project is not affiliated with Danfoss
or Trifork. The protocol knowledge comes from
[`Ole-JH/ha-danfoss-link`](https://github.com/Ole-JH/ha-danfoss-link); see `NOTICE.md`.

Licensed under the MIT licence.
