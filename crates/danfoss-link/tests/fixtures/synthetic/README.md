# Synthetic controller answers

**Everything here is made up.** The files have the shapes a Danfoss Link controller with firmware
4.2.1797 sends (the same keys, value types and envelopes), but the house, its room names,
temperatures, schedules, alarms and serial number are invented.

- `survey/`: one file per `GET` path, as the `survey` example writes them: `path`, `status`,
  `status_description`, `headers`, `envelope_repaired`, the parsed `body` and the raw `frame` of the
  answer. A house with ten rooms (ids 0 to 9): eight in the living zone on Schedule, two bathrooms
  (4 and 8) in no zone on Manual; four inactive modes; two unread alarms (a ventilation unit's filter
  and a thermostat's battery); no on/off devices; `/api/settings` answering 400 with an empty body.
  `FakeGrid::seed_from_survey` loads this directory.
- `trials/`: what the reads show while a pause runs (`paused-*`) and while a vacation is planned
  (`vacation-planned-*`), and `write-answers.json`, the answers to writes.
- `trials-b/`: the same for boost, an open-ended and a timed vacation, the zone on Manual, room 8 on
  Schedule and a raised pause temperature, and their write answers.

The files use only `"when"`, `"path"`, `"status"` and `"body"` (and `"frame"`) as envelope keys;
`write-answers.json` maps a short form of each request to its answer.
