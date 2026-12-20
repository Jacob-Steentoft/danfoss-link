# Security

What the client and the bridge send where, what they keep, and how to report a problem.

## What is sent where

The bridge makes connections to two places only:

1. **Danfoss' relay** (the vendor's service, run by Trifork): TCP port 443 at the four addresses
   the phone app uses (`77.66.11.90`, `77.66.11.92`, `5.179.92.180`, `5.179.92.182`, server name
   `mdg-danfoss.hosted.trifork.com`), and the router address the relay names for each call (in
   every run seen so far, the relay's own address). The relay connects the bridge to the
   controller. It learns which app calls which controller and when, as it does for the phone app.
   What the bridge and the controller say to each other goes through a second TLS session inside
   that connection, end to end between them: the relay cannot read or change it.
2. **Your MQTT broker**, with the address, user and password you give it (the add-on gets them
   from the Supervisor). The broker gets the controller's state (rooms, temperatures, schedules,
   modes, alarms) and passes on the commands from Home Assistant. The connection to the broker is
   plain MQTT over TCP; TLS to the broker is not supported yet, so keep the broker on a network
   you trust.

The add-on also asks the Home Assistant Supervisor (`http://supervisor`, inside Home Assistant)
for the broker's details.

There is no telemetry, no update check and no other connection. The bridge listens on no port.

## The controller's key is pinned at pairing

The first part of the pairing code tells the relay which controller is waiting; the last five
characters are a password that the bridge and the controller prove to each other without sending
it (PACE). During pairing the bridge learns the controller's public key and stores it
in the credentials file. Every later connection checks that the controller presents exactly that
key, and stops at once if it does not. The relay's own certificate is not trusted for anything: a
false relay could refuse to connect the bridge, but it could not read the traffic or pretend to be
the controller.

## The credentials file

`danfoss-link-bridge pair` (or the add-on) writes a credentials file with the bridge's private key
and the controller's public key. **It is the key to the heating**: with it, anyone on the internet
can read and change the controller's settings through the relay, as the bridge does.

- It is written with mode 600 (only its owner can read it), in one step, so a crash never leaves
  half a file. The bridge warns when it can be read by others.
- The add-on keeps it in its private data folder. Home Assistant includes that folder in the
  add-on's backups: keep your backups protected (encrypted, and not in a public place).
- Back it up somewhere safe. If it is lost, pair again with a new code.
- If it may have leaked, remove the bridge from the controller's list of apps (if the controller
  lists it) and pair again.
- Never commit it, post it or attach it to an issue. The same goes for a pairing code.

Pairing codes, keys, tokens and passwords are never written to the log. A log at `debug` level
still shows your rooms and temperatures.

## Read-only mode

With `DANFOSS_READ_ONLY=true` (the add-on's `read_only` option) the bridge reads the controller,
shows every entity, refuses every command from Home Assistant, and sends nothing that changes the
controller. Use it for the first run and whenever you only want to watch.

When writes are on, every command from Home Assistant is checked against a fresh read of the
controller and sent once; retained or replayed commands at the broker do nothing. Anyone who can
publish to the bridge's `.../set` topics at your broker can change the heating, so protect the
broker with users and access rules (see the setup guide's
[Broker access rules](setup.md#broker-access-rules)).

## The container image

The image holds only the static `danfoss-link-bridge` binary. The standalone image runs as user
65532; the add-on image runs as root inside its container, because the Supervisor mounts the
add-on's data folder owned by root. Neither needs any capability, a writable root file system or
an open port.

## Reporting a vulnerability

Report it privately, as [SECURITY.md](../SECURITY.md) says: through GitHub's private
vulnerability reporting, not in a public issue. Never include a credentials file, a pairing code or
a wire record of a real run.
