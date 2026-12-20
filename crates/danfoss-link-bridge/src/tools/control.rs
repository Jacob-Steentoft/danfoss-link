//! `control`: tell the controller to do one thing, one write at a time, planned first, sent
//! only on request. A write changes the heating: try it against the client's `fake_grid` example
//! first (`--relay 127.0.0.1:PORT`).
//!
//! ```text
//! danfoss-link-bridge control --credentials credentials.json target 3 21.5
//! danfoss-link-bridge control --credentials credentials.json --send --backup-dir backups target 3 21.5
//! ```
//!
//! Without `--send` this only **reads** (read-only requests), builds the write, checks it against
//! what it read and prints the plan: what it does, how risky it is, the method, the path and the
//! JSON body. Nothing that changes the controller is sent, and the client is made read-only so it
//! could not be.
//!
//! With `--send` it first reads the whole house (every room with its schedule, the zone, the modes,
//! the settings, alarms and devices) and saves that as the "before" backup in `--backup-dir`
//! (written and flushed to disk; if that fails nothing is sent), works out and prints the undo
//! command (and saves an undo schedule file), sends the write **once**, reads back a few times,
//! says whether it took effect and prints the undo command again. A write that can leave the
//! house cold or leaves a lasting change also needs `--i-know`.
//!
//! If the program is interrupted (Ctrl-C, the window closed): before "sending now" is printed
//! nothing has been sent; after it, the write may or may not have arrived and is never repeated.
//! The undo command was printed before the send, and running the same action without `--send`
//! reads the state.
//!
//! The terminal shows temperatures, schedules, ids and what the controller answered (that is the
//! job); it never shows the controller's name or serial number or anything from the credentials.

use danfoss_link::control::{Context, Invalid, Needs, RegulationType, Verdict, Write};
use danfoss_link::model::{Timestamp, WeekSchedule, Weekday};
use danfoss_link::{Client, ClientOptions, Credentials, Error, RelayOptions, relay};
use serde_json::Value;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const USAGE: &str = "\
danfoss-link-bridge control: tell a paired Danfoss Link controller to do one thing (planned
first, sent only with --send)

USAGE:
    danfoss-link-bridge control [--credentials <FILE>] [OPTIONS] <ACTION> [ARGS]

OPTIONS:
    --credentials <FILE>  the file written by `pair` [env: DANFOSS_CREDENTIALS_FILE]
    --send                really send it (needs --backup-dir). Without it: read, plan, print, stop.
    --backup-dir <DIR>    where the \"before\" snapshot (and the undo schedule) is saved. Created if
                          missing; an existing file is never replaced.
    --i-know              also needed to send a write that 'can leave the house cold' or is
                          'experimental'
    --readbacks <N>       after sending, read back up to N times [default: 6]
    --readback-pause-ms <N>  wait this long before each read-back [default: 5000]
    --allow-open-pause    allow a pause with no end although the controller limits pauses
    --allow-open-vacation allow `vacation-now` (a vacation with no end: the whole house on the
                          vacation temperature until somebody cancels it)
    --allow-guess         accepted and ignored
    --pretend-now <UNIX>  take this as the real time (for trying against `fake_grid`, whose clock
                          stands still; refused with --send unless every --relay is 127.0.0.1)
    --relay <ADDR>        for testing: a relay address HOST:PORT (IP address), repeatable;
                          replaces the vendor's [env: DANFOSS_RELAY]
    --verbose             log in more detail
    -h, --help            show this text

ACTIONS (room = the id from `rooms`; temperatures in steps of 0.5; times are real times:
         2026-11-08T08:00:00Z, 2026-11-08T09:00:00+01:00, or +30m / +2h / +1d from now):
    target <room> <deg>                         the room's target now
    temps <room> [--at-home D] [--away D] [--manual D]   the plan's temperatures (several
                                                in one command work)
    room-mode <room> schedule|manual            (not for rooms in the living zone)
    room-schedule <room> --file <F> [--days mon,tue,..]  replace days of a room's week
                                                (rooms outside the living zone). F is the week as
                                                the controller shows it: {\"monday\": [periods], ..}.
    zone-mode schedule|manual                   the living zone
    zone-schedule --file <F> [--days ..]        the living zone's week
    home-now <room>[,<room>..]                  \"home now\" for these rooms
    home-now-stop
    vacation-now                                start a vacation now, no end
    vacation-plan <start> <end>
    vacation-cancel
    pause [--until <time>]                      pause the heating of the WHOLE HOUSE
    pause-resume
    boost-start | boost-stop                    experimental
    vacation-temp <deg>
    pause-temp <deg>                            experimental
    alarm <id> read|unread
    device <id> on|off

READ-ONLY HELPER:
    save-schedule room <room> <file> | zone <file>   save the current week to a file (to edit, or
                                                     to write back with room-schedule/zone-schedule)";

fn die(message: &str) -> ! {
    eprintln!("control: {message}\n\n{USAGE}");
    std::process::exit(2);
}

struct Opts {
    credentials: PathBuf,
    relays: Vec<SocketAddr>,
    send: bool,
    backup_dir: Option<PathBuf>,
    i_know: bool,
    readbacks: u32,
    readback_pause: Duration,
    allow_open_pause: bool,
    allow_open_vacation: bool,
    pretend_now: Option<i64>,
    verbose: bool,
    action: Vec<String>,
    flags: BTreeMap<String, String>,
}

fn parse_args(args: Vec<String>) -> Opts {
    let mut args = args.into_iter();
    let mut o = Opts {
        credentials: PathBuf::new(),
        relays: Vec::new(),
        send: false,
        backup_dir: None,
        i_know: false,
        readbacks: 6,
        readback_pause: Duration::from_millis(5000),
        allow_open_pause: false,
        allow_open_vacation: false,
        pretend_now: None,
        verbose: false,
        action: Vec::new(),
        flags: BTreeMap::new(),
    };
    let mut have_credentials = false;
    while let Some(arg) = args.next() {
        let mut value = |n: &str| {
            args.next()
                .unwrap_or_else(|| die(&format!("{n} needs a value")))
        };
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            "--credentials" => {
                o.credentials = PathBuf::from(value("--credentials"));
                have_credentials = true;
            }
            "--send" => o.send = true,
            "--backup-dir" => o.backup_dir = Some(PathBuf::from(value("--backup-dir"))),
            "--i-know" => o.i_know = true,
            "--readbacks" => {
                o.readbacks = value("--readbacks")
                    .parse()
                    .unwrap_or_else(|_| die("--readbacks must be a number"));
            }
            "--readback-pause-ms" => {
                o.readback_pause = Duration::from_millis(
                    value("--readback-pause-ms")
                        .parse()
                        .unwrap_or_else(|_| die("--readback-pause-ms must be a number")),
                );
            }
            "--allow-open-pause" => o.allow_open_pause = true,
            "--allow-open-vacation" => o.allow_open_vacation = true,
            "--allow-guess" => {}
            "--pretend-now" => {
                o.pretend_now = Some(
                    value("--pretend-now")
                        .parse()
                        .unwrap_or_else(|_| die("--pretend-now must be unix seconds")),
                );
            }
            "--relay" => o.relays.push(
                value("--relay")
                    .parse()
                    .unwrap_or_else(|_| die("--relay must look like 127.0.0.1:443")),
            ),
            "--verbose" | "-v" => o.verbose = true,
            // Options of an action (after its name).
            f @ ("--at-home" | "--away" | "--manual" | "--until" | "--file" | "--days")
                if !o.action.is_empty() =>
            {
                let v = value(f);
                if o.flags.insert(f.to_owned(), v).is_some() {
                    die(&format!("{f} was given twice"));
                }
            }
            other if other.starts_with("--") => die(&format!("unknown option {other}")),
            _ => o.action.push(arg),
        }
    }
    if !have_credentials {
        match std::env::var_os("DANFOSS_CREDENTIALS_FILE").filter(|v| !v.is_empty()) {
            Some(file) => o.credentials = PathBuf::from(file),
            None => die("--credentials (or DANFOSS_CREDENTIALS_FILE) is required"),
        }
    }
    if o.relays.is_empty()
        && let Ok(relay) = std::env::var("DANFOSS_RELAY")
        && !relay.trim().is_empty()
    {
        o.relays = crate::cli::relay_addrs(Some(&relay))
            .unwrap_or_else(|e| die(&e.to_string()))
            .unwrap_or_default();
    }
    if o.action.is_empty() {
        die("say what to do (an action)");
    }
    o
}

// ------------------------------------------------------------------- building the write

/// A plain decimal number: digits, and if there is a point, digits after it too. No sign, no
/// exponent, no comma, no `NaN`/`inf`, no spaces: what is typed is what is meant (`22,5` and `1e1`
/// are mistakes, not 22.5 and 10).
fn number(s: &str, what: &str) -> Result<f64, String> {
    let bad = || format!("{what}: {s:?} is not a plain number like 21 or 21.5");
    let (whole, fraction) = match s.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (s, None),
    };
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    if !digits(whole) || whole.len() > 4 || fraction.is_some_and(|f| !digits(f) || f.len() > 4) {
        return Err(bad());
    }
    s.parse::<f64>().map_err(|_| bad())
}

/// An id: digits only (`03`, `+3`, `-1`, `3.0` and names are refused).
fn id(s: &str, what: &str) -> Result<i64, String> {
    let ok = !s.is_empty()
        && s.len() <= 9
        && s.bytes().all(|b| b.is_ascii_digit())
        && (s == "0" || !s.starts_with('0'));
    if !ok {
        return Err(format!("{what}: {s:?} is not a whole number like 3"));
    }
    s.parse::<i64>()
        .map_err(|_| format!("{what}: {s:?} is not a whole number like 3"))
}

/// A real time: `+30m`, `+2h`, `+1d` from now, or a full time with `Z` or an offset.
fn real_time(s: &str, now: i64) -> Result<i64, String> {
    if let Some(rest) = s.strip_prefix('+') {
        let (n, unit) = rest.split_at(rest.len().saturating_sub(1));
        let bad = || format!("{s:?} is not like +30m, +2h or +1d");
        if n.is_empty() || n.len() > 6 || !n.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        let n: i64 = n.parse().map_err(|_| bad())?;
        let unit = match unit {
            "m" => 60,
            "h" => 3600,
            "d" => 86_400,
            _ => return Err(format!("{s:?} is not like +30m, +2h or +1d")),
        };
        return n
            .checked_mul(unit)
            .and_then(|d| now.checked_add(d))
            .ok_or_else(|| format!("{s:?} is too large"));
    }
    let t = Timestamp::parse(s)?;
    if t.text.len() == 19 {
        return Err(format!(
            "{s:?} has no zone: write it with Z or an offset, like {s}Z or {s}+01:00"
        ));
    }
    Ok(t.unix_seconds())
}

fn regulation(s: &str) -> Result<RegulationType, String> {
    match s.to_ascii_lowercase().as_str() {
        "schedule" => Ok(RegulationType::Schedule),
        "manual" => Ok(RegulationType::Manual),
        _ => Err(format!("{s:?} is not schedule or manual")),
    }
}

fn week_from_file(
    file: &str,
    days: Option<&String>,
) -> Result<(WeekSchedule, Vec<Weekday>), String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("cannot read {file}: {e}"))?;
    let json: Value =
        serde_json::from_str(&text).map_err(|e| format!("{file} is not JSON: {e}"))?;
    let week = WeekSchedule::from_json(&json)?;
    // Exactly the controller's keys: `Monday` or `mon` would be read as a day by the library but
    // not sent as one here, and a day would be dropped without a word.
    let odd: Vec<&String> = json
        .as_object()
        .map(|o| {
            o.keys()
                .filter(|k| !Weekday::ALL.iter().any(|d| d.key() == k.as_str()))
                .collect()
        })
        .unwrap_or_default();
    if !odd.is_empty() || !week.ignored_keys.is_empty() {
        return Err(format!(
            "{file} has keys that are not days of the week (lower case, full names like \"monday\"): {odd:?}"
        ));
    }
    let present: Vec<Weekday> = Weekday::ALL
        .into_iter()
        .filter(|d| json.get(d.key()).is_some())
        .collect();
    let days = match days {
        None => present,
        Some(list) => list
            .split(',')
            .map(|d| {
                let d = d.trim().to_ascii_lowercase();
                Weekday::ALL
                    .into_iter()
                    .find(|w| w.key() == d || w.key()[..3] == d)
                    .ok_or_else(|| format!("{d:?} is not a day of the week"))
            })
            .collect::<Result<_, _>>()?,
    };
    Ok((week, days))
}

/// Which `--flags` an action takes; any other one is a mistake, not something to ignore.
fn flags_of(action: &str) -> &'static [&'static str] {
    match action {
        "temps" => &["--at-home", "--away", "--manual"],
        "pause" => &["--until"],
        "room-schedule" | "zone-schedule" => &["--file", "--days"],
        _ => &[],
    }
}

fn build_write(o: &Opts, now: i64) -> Result<Write, String> {
    let a: Vec<&str> = o.action.iter().map(String::as_str).collect();
    for name in o.flags.keys() {
        if !flags_of(a[0]).contains(&name.as_str()) {
            return Err(format!("{} does not take {name}", a[0]));
        }
    }
    let flag = |name: &str| o.flags.get(name);
    let want = |n: usize| -> Result<(), String> {
        if a.len() == n + 1 {
            Ok(())
        } else {
            Err(format!("{} takes {n} argument(s)", a[0]))
        }
    };
    let temp_flag = |name: &str| -> Result<Option<f64>, String> {
        flag(name).map(|v| number(v, name)).transpose()
    };
    Ok(match a[0] {
        "target" => {
            want(2)?;
            Write::RoomTarget {
                room: id(a[1], "room")?,
                celsius: number(a[2], "temperature")?,
            }
        }
        "temps" => {
            want(1)?;
            let (at_home, away, manual) = (
                temp_flag("--at-home")?,
                temp_flag("--away")?,
                temp_flag("--manual")?,
            );
            let given = [at_home, away, manual].iter().flatten().count();
            if given == 0 {
                return Err("give one of --at-home, --away, --manual".into());
            }
            // The controller accepts two keys in one request, and `manualSetpoint`.
            Write::RoomTemperatures {
                room: id(a[1], "room")?,
                at_home,
                away,
                manual,
            }
        }
        "room-mode" => {
            want(2)?;
            Write::RoomMode {
                room: id(a[1], "room")?,
                mode: regulation(a[2])?,
            }
        }
        "room-schedule" | "zone-schedule" => {
            let zone = a[0] == "zone-schedule";
            want(if zone { 0 } else { 1 })?;
            let file = flag("--file").ok_or("--file is required")?;
            let (schedule, days) = week_from_file(file, flag("--days"))?;
            // The controller accepts all seven days in one request (room and zone).
            if zone {
                Write::ZoneSchedule { schedule, days }
            } else {
                Write::RoomSchedule {
                    room: id(a[1], "room")?,
                    schedule,
                    days,
                }
            }
        }
        "zone-mode" => {
            want(1)?;
            Write::ZoneMode {
                mode: regulation(a[1])?,
            }
        }
        "home-now" => {
            want(1)?;
            Write::HomeNow {
                rooms: a[1]
                    .split(',')
                    .map(|r| id(r, "room"))
                    .collect::<Result<_, _>>()?,
            }
        }
        "home-now-stop" => {
            want(0)?;
            Write::HomeNowStop
        }
        "vacation-now" => {
            want(0)?;
            Write::VacationNow
        }
        "vacation-plan" => {
            want(2)?;
            Write::VacationPlan {
                start_unix: real_time(a[1], now)?,
                end_unix: real_time(a[2], now)?,
            }
        }
        "vacation-cancel" => {
            want(0)?;
            Write::VacationCancel
        }
        "pause" => {
            want(0)?;
            Write::PauseStart {
                end_unix: flag("--until").map(|t| real_time(t, now)).transpose()?,
            }
        }
        "pause-resume" => {
            want(0)?;
            Write::PauseResume
        }
        "boost-start" => {
            want(0)?;
            Write::BoostStart
        }
        "boost-stop" => {
            want(0)?;
            Write::BoostStop
        }
        "vacation-temp" => {
            want(1)?;
            Write::VacationTemperature {
                celsius: number(a[1], "temperature")?,
            }
        }
        "pause-temp" => {
            want(1)?;
            Write::PauseTemperature {
                celsius: number(a[1], "temperature")?,
            }
        }
        "alarm" => {
            want(2)?;
            Write::AlarmRead {
                id: id(a[1], "alarm")?,
                read: match a[2] {
                    "read" => true,
                    "unread" => false,
                    other => return Err(format!("{other:?} is not read or unread")),
                },
            }
        }
        "device" => {
            want(2)?;
            Write::DeviceSwitch {
                id: id(a[1], "device")?,
                on: match a[2] {
                    "on" => true,
                    "off" => false,
                    other => return Err(format!("{other:?} is not on or off")),
                },
            }
        }
        other => return Err(format!("{other:?} is not an action")),
    })
}

// ---------------------------------------------------------------- the undo command line

fn time_arg(unix: i64) -> String {
    Timestamp::from_unix_seconds(unix, 0).text
}

/// The action words of a write, for the undo command. A schedule goes to a file in `dir`.
fn action_words(w: &Write, dir: &Path, tag: &str) -> Result<Vec<String>, String> {
    let s = |x: &str| x.to_owned();
    let t = |x: f64| x.to_string();
    let write_week = |schedule: &WeekSchedule, days: &[Weekday]| -> Result<String, String> {
        let path = dir.join(format!("undo-{tag}.json"));
        let text =
            serde_json::to_string_pretty(&schedule.days_json(days)).map_err(|e| e.to_string())?;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
        std::io::Write::write_all(&mut f, text.as_bytes()).map_err(|e| e.to_string())?;
        Ok(path.display().to_string())
    };
    Ok(match w {
        Write::RoomTarget { room, celsius } => vec![s("target"), room.to_string(), t(*celsius)],
        Write::RoomTemperatures {
            room,
            at_home,
            away,
            manual,
        } => {
            let mut v = vec![s("temps"), room.to_string()];
            for (flag, val) in [
                ("--at-home", at_home),
                ("--away", away),
                ("--manual", manual),
            ] {
                if let Some(x) = val {
                    v.extend([s(flag), t(*x)]);
                }
            }
            v
        }
        Write::RoomMode { room, mode } => {
            vec![
                s("room-mode"),
                room.to_string(),
                mode.as_str().to_lowercase(),
            ]
        }
        Write::RoomSchedule {
            room,
            schedule,
            days,
        } => vec![
            s("room-schedule"),
            room.to_string(),
            s("--file"),
            write_week(schedule, days)?,
        ],
        Write::ZoneMode { mode } => vec![s("zone-mode"), mode.as_str().to_lowercase()],
        Write::ZoneSchedule { schedule, days } => {
            vec![s("zone-schedule"), s("--file"), write_week(schedule, days)?]
        }
        Write::HomeNow { rooms } => vec![
            s("home-now"),
            rooms
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(","),
        ],
        Write::HomeNowStop => vec![s("home-now-stop")],
        Write::VacationNow => vec![s("vacation-now")],
        Write::VacationPlan {
            start_unix,
            end_unix,
        } => vec![
            s("vacation-plan"),
            time_arg(*start_unix),
            time_arg(*end_unix),
        ],
        Write::VacationCancel => vec![s("vacation-cancel")],
        Write::PauseStart { end_unix: None } => vec![s("pause")],
        Write::PauseStart { end_unix: Some(e) } => vec![s("pause"), s("--until"), time_arg(*e)],
        Write::PauseResume => vec![s("pause-resume")],
        Write::BoostStart => vec![s("boost-start")],
        Write::BoostStop => vec![s("boost-stop")],
        Write::VacationTemperature { celsius } => vec![s("vacation-temp"), t(*celsius)],
        Write::PauseTemperature { celsius } => vec![s("pause-temp"), t(*celsius)],
        Write::AlarmRead { id, read } => vec![
            s("alarm"),
            id.to_string(),
            s(if *read { "read" } else { "unread" }),
        ],
        Write::DeviceSwitch { id, on } => {
            vec![
                s("device"),
                id.to_string(),
                s(if *on { "on" } else { "off" }),
            ]
        }
    })
}

fn quote(word: &str) -> String {
    if word
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.,:+/=".contains(c))
    {
        word.to_owned()
    } else {
        format!("\"{word}\"")
    }
}

fn undo_command(
    o: &Opts,
    undo: &Write,
    dir: &Path,
    tag: &str,
    send_flags: &[&str],
) -> Result<String, String> {
    let mut words = vec![
        "control".to_owned(),
        "--credentials".to_owned(),
        o.credentials.display().to_string(),
    ];
    for r in &o.relays {
        words.extend(["--relay".to_owned(), r.to_string()]);
    }
    if o.send {
        words.extend(send_flags.iter().map(|s| (*s).to_owned()));
        words.extend(["--backup-dir".to_owned(), dir.display().to_string()]);
    }
    if o.allow_open_pause {
        words.push("--allow-open-pause".into());
    }
    if o.allow_open_vacation {
        words.push("--allow-open-vacation".into());
    }
    // A restored open-ended vacation or pause needs the same permission as the original did.
    match undo {
        Write::VacationNow if !o.allow_open_vacation => words.push("--allow-open-vacation".into()),
        Write::PauseStart { end_unix: None } if !o.allow_open_pause => {
            words.push("--allow-open-pause".into());
        }
        _ => {}
    }
    words.extend(action_words(undo, dir, tag)?);
    Ok(words.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" "))
}

// ----------------------------------------------------------------------------- the run

fn unix_now(o: &Opts) -> i64 {
    o.pretend_now.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
    })
}

fn at(unix: i64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(u64::try_from(unix).unwrap_or(0))
}

fn fail(message: &str) -> ! {
    eprintln!("control: {message}");
    std::process::exit(1);
}

fn show_error(e: &Error) {
    eprintln!("control: {e}");
    if let Some(text) = e.rejection_text() {
        eprintln!("the controller's answer, in full:\n{text}");
    }
    if matches!(e, Error::OutcomeUnknown(_)) {
        eprintln!(
            "the write may or may not have happened and it was NOT repeated; look at the \
             controller, or run the same action again without --send to read the state"
        );
    }
}

/// The first reads and the checks that need no network at all.
fn precheck(o: &Opts, write: &Write) {
    let danger = write.danger();
    if o.send && o.backup_dir.is_none() {
        die(
            "--send needs --backup-dir: nothing is sent without a place to save the \"before\" snapshot",
        );
    }
    if o.send && danger.needs_confirmation() && !o.i_know {
        die(&format!(
            "this write is rated \"{}\": sending it also needs --i-know",
            danger.label()
        ));
    }
    // A pretended clock would put wrong times on a real controller.
    if o.send
        && o.pretend_now.is_some()
        && (o.relays.is_empty() || !o.relays.iter().all(|a| a.ip().is_loopback()))
    {
        die(
            "--pretend-now with --send is only for a stand-in on 127.0.0.1 (every --relay must be a loopback address)",
        );
    }
}

fn write_backup(dir: &Path, tag: &str, contents: &Value) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let backup = dir.join(format!("before-{tag}.json"));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&backup)
        .map_err(|e| {
            format!(
                "cannot create the backup {} (an existing file is never replaced): {e}",
                backup.display()
            )
        })?;
    let text = serde_json::to_string_pretty(contents).map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut file, text.as_bytes())
        .map_err(|e| format!("cannot write the backup: {e}"))?;
    // On disk, not only in the operating system's cache, before anything is sent.
    file.sync_all()
        .map_err(|e| format!("cannot flush the backup to disk: {e}"))?;
    Ok(backup)
}

/// Runs `control` with these arguments (what follows `control` on the command line). Exits the
/// process when it is done.
pub async fn run(args: Vec<String>) {
    let o = parse_args(args);
    let now = unix_now(&o);
    if o.action[0] == "save-schedule" {
        save_schedule(&o).await;
        return;
    }
    let write = build_write(&o, now).unwrap_or_else(|e| die(&e));
    let danger = write.danger();

    // Everything that can be checked without touching the controller is checked before connecting.
    precheck(&o, &write);
    let credentials = match Credentials::load(&o.credentials) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    // Dry run: a read-only client, so no write could leave this program. (Reads are `GET`s with
    // no body: `Client::request` itself refuses anything else in a read-only client.)
    let mut options = ClientOptions {
        read_only: !o.send,
        ..ClientOptions::default()
    };
    options.relay = RelayOptions::default();
    if o.relays.is_empty() {
        eprintln!(
            "using the vendor's relay addresses: {:?}",
            relay::default_relay_addrs()
        );
    } else {
        options.relay.addrs = o.relays.clone();
    }
    let mut client = Client::new(credentials, options);

    // With --send the whole house is read, so the backup can put it all back by hand; the
    // write itself is planned from the same read (it only looks at what it needs).
    let needs = if o.send {
        write.needs().union(&Needs::everything())
    } else {
        write.needs()
    };
    let before = match client.read_snapshot(&needs, at(now)).await {
        Ok(s) => s,
        Err(e) => {
            show_error(&e);
            std::process::exit(1);
        }
    };
    // "Now" for "in the future" is the time after the reads, which can take a while.
    let mut ctx = Context::new(before.clone(), unix_now(&o));
    ctx.allow_open_ended_pause = o.allow_open_pause;
    ctx.allow_open_ended_vacation = o.allow_open_vacation;
    println!("what:    {}", write.describe());
    println!("danger:  {}", danger.label());
    match &write {
        Write::VacationPlan {
            start_unix,
            end_unix,
        } => println!(
            "times:   real {} to {} (UTC); the body below has them on the controller's clock",
            time_arg(*start_unix),
            time_arg(*end_unix)
        ),
        Write::PauseStart { end_unix: Some(e) } => println!(
            "times:   ends at real {} (UTC); the body below has it on the controller's clock",
            time_arg(*e)
        ),
        _ => {}
    }
    if let Some(clock) = before.clock() {
        println!("clock:   the controller is {}", clock.offset);
    }
    let plan = match write.request(&ctx) {
        Ok(p) => p,
        Err(why) => {
            println!("NOT VALID: {why}");
            if matches!(why, Invalid::PauseNeedsEnd) {
                println!(
                    "(--allow-open-pause overrides this check, but the controller itself will refuse it on this house: it says a pause can't run with no end time when a ventilation unit is connected)"
                );
            }
            if matches!(why, Invalid::VacationNeedsEnd) {
                println!("(--allow-open-vacation overrides this check)");
            }
            client.close().await;
            std::process::exit(1);
        }
    };
    println!("request: {} {}", plan.method, plan.path);
    println!("body:    {}", plan.body);
    // What the controller already shows: a write that changes nothing cannot be confirmed by
    // reading back, and the tool says so instead of "it took effect".
    let already = write.verify(&before) == Verdict::TookEffect;
    if already {
        println!(
            "NOTE:    the controller already shows exactly this: there is nothing to change. Sending it \
             would only test that the controller accepts the request; a read-back cannot show that it did anything."
        );
    }
    let note = write.undo_note(&before);
    if let Some(note) = &note {
        println!("NOTE:    {note}");
    }

    if !o.send {
        println!("\ndry run: nothing was sent. Add --send --backup-dir <DIR> to send it.");
        if danger.needs_confirmation() {
            println!(
                "(sending this also needs --i-know: it is rated \"{}\")",
                danger.label()
            );
        }
        client.close().await;
        return;
    }

    // ---- send: backup first, then the undo, then the one request
    let dir = o.backup_dir.clone().expect("checked above");
    let tag = format!(
        "{now}-{}",
        plan.path.trim_start_matches("/api/").replace('/', "-")
    );
    let saved = serde_json::json!({
        "what": write.describe(),
        "request": {"method": plan.method, "path": plan.path, "body": plan.body},
        "snapshot": before.to_json(),
    });
    match write_backup(&dir, &tag, &saved) {
        Ok(path) => println!("\nsaved the state before: {}", path.display()),
        Err(e) => {
            client.close().await;
            fail(&e)
        }
    }
    // The undo (and, for a schedule, its file) is made before the send.
    let undo = write.undo(&before);
    let undo_line = match &undo {
        Some(u) => {
            println!("undo:    {}", u.describe());
            let mut flags = vec!["--send"];
            if u.danger().needs_confirmation() {
                flags.push("--i-know");
            }
            match undo_command(&o, u, &dir, &tag, &flags) {
                Ok(line) => {
                    println!("to undo: {line}");
                    Some(line)
                }
                Err(e) => {
                    client.close().await;
                    fail(&format!("not sending: could not prepare the undo ({e})"))
                }
            }
        }
        None => {
            println!("undo:    there is nothing to restore (no inverse from this state)");
            None
        }
    };

    println!(
        "sending now (once; it is never repeated): {} {}",
        plan.method, plan.path
    );
    let _ = std::io::Write::flush(&mut std::io::stdout());
    match client.apply(&write, &ctx).await {
        Ok(applied) => {
            if applied.request != plan {
                println!(
                    "WARNING: the request sent is not the one printed above: {:?}",
                    applied.request
                );
            }
            println!("sent. The controller answered status {}.", applied.status);
            println!("answer:  {}", applied.content);
            // The answer of a successful write is the object as it is afterwards (as seen on firmware 4.2.1797):
            // say whether it already shows the change. The read-back below is
            // still done, whatever this says.
            let from_answer = write.verify(&applied.read_back_from_answer(&before));
            if !already && from_answer == Verdict::TookEffect {
                println!(
                    "note:    the controller's answer already shows it; reading back all the same."
                );
            }
        }
        Err(e) => {
            show_error(&e);
            client.close().await;
            std::process::exit(1);
        }
    }

    // ---- read back (reads only; the write is never sent again)
    let mut verdict = Verdict::NotYet("not read yet".into());
    for attempt in 1..=o.readbacks {
        tokio::time::sleep(o.readback_pause).await;
        match client.read_for(&write, at(unix_now(&o))).await {
            Ok(after) => {
                verdict = write.verify(&after);
                println!("read-back {attempt}/{}: {verdict}", o.readbacks);
                if verdict == Verdict::TookEffect {
                    break;
                }
            }
            Err(e) => println!("read-back {attempt}/{}: could not read ({e})", o.readbacks),
        }
    }
    match (&verdict, already) {
        (Verdict::TookEffect, false) => println!("it took effect."),
        (Verdict::TookEffect, true) => println!(
            "the state is as asked, but it already was before: the controller accepted the request, \
             and that is all that is known."
        ),
        _ => println!(
            "NOT CONFIRMED: the controller did not show the change within the read-backs; it may \
             be slow, or it may have ignored the write. Look at its screen."
        ),
    }
    if let Some(note) = &note {
        println!("NOTE:    {note}");
    }
    if let Some(line) = undo_line {
        println!("to undo: {line}");
    }
    client.close().await;
    if verdict != Verdict::TookEffect {
        std::process::exit(1);
    }
}

/// `save-schedule`: read one week and save it as the controller shows it. Read-only.
async fn save_schedule(o: &Opts) {
    let a: Vec<&str> = o.action.iter().map(String::as_str).collect();
    let (target, file) = match a.as_slice() {
        [_, "room", id, file] => (Some(id_or_die(id)), *file),
        [_, "zone", file] => (None, *file),
        _ => die("save-schedule room <room> <file>  or  save-schedule zone <file>"),
    };
    let credentials = Credentials::load(&o.credentials).unwrap_or_else(|e| fail(&e.to_string()));
    let mut options = ClientOptions {
        read_only: true,
        ..ClientOptions::default()
    };
    if !o.relays.is_empty() {
        options.relay.addrs = o.relays.clone();
    }
    let mut client = Client::new(credentials, options);
    let week = match target {
        Some(id) => client
            .room(id)
            .await
            .map(|r| r.raw.get("schedule").cloned()),
        None => client
            .living_zone()
            .await
            .map(|z| z.raw.get("schedule").cloned()),
    };
    client.close().await;
    let week = match week {
        Ok(Some(w)) => w,
        Ok(None) => fail("the controller's answer has no schedule"),
        Err(e) => fail(&e.to_string()),
    };
    let text = serde_json::to_string_pretty(&week).unwrap_or_default();
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(file)
        .unwrap_or_else(|e| {
            fail(&format!(
                "cannot create {file} (an existing file is never replaced): {e}"
            ))
        });
    if let Err(e) = std::io::Write::write_all(&mut f, text.as_bytes()) {
        fail(&format!("cannot write {file}: {e}"));
    }
    println!("saved the week to {file}");
}

fn id_or_die(s: &str) -> i64 {
    id(s, "room").unwrap_or_else(|e| die(&e))
}
