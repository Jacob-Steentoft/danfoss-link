//! The `control` program, run as a program against the stand-in (seeded from the synthetic survey fixture)
//! on 127.0.0.1 and nothing else: a dry run sends nothing, `--send` needs a backup directory (and
//! `--i-know` for the risky ones), a full send and undo round trip.

use danfoss_link::pairing::{PairingOptions, pair};
use danfoss_link::testing::{FakeGrid, GridConfig, House};
use danfoss_link::{RelayOptions, Timeouts};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Output;
use std::time::Duration;
use tokio::process::Command;

/// 15:39:02 UTC on 2026-11-04: the time when the controller's clock said 16:49:02+01:00.
const REAL_NOW: &str = "1793806742";

fn example() -> PathBuf {
    let file = format!("control{}", std::env::consts::EXE_SUFFIX);
    std::env::current_exe()
        .unwrap()
        .ancestors()
        .map(|dir| dir.join("examples").join(&file))
        .find(|path| path.exists())
        .unwrap_or_else(|| panic!("{file} is not built: run the whole `cargo test --all-features`"))
}

async fn run(args: &[String]) -> Output {
    tokio::time::timeout(
        Duration::from_secs(120),
        Command::new(example()).args(args).output(),
    )
    .await
    .expect("the program hung")
    .expect("the program started")
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn temp_dir(tag: &str) -> PathBuf {
    let mut random = [0u8; 4];
    getrandom::fill(&mut random).unwrap();
    let dir = std::env::temp_dir().join(format!("danfoss-control-{tag}-{}", hex::encode(random)));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Setup {
    grid: FakeGrid,
    creds: PathBuf,
    dir: PathBuf,
    relay: String,
}

const SECRET_NAME: &str = "Zz-Secret-Home-Name";
const SECRET_SERIAL: &str = "SN-8675309-secret";

async fn setup(tag: &str) -> Setup {
    let grid = FakeGrid::start(GridConfig {
        reusable_code: true,
        ..GridConfig::default()
    })
    .await
    .unwrap();
    grid.seed_from_survey(&House::survey_dir()).unwrap();
    grid.update_house(|h| {
        h.info["name"] = json!(SECRET_NAME);
        h.info["serialNo"] = json!(SECRET_SERIAL);
    });
    let relay = RelayOptions {
        addrs: vec![grid.relay_addr()],
        timeouts: Timeouts::default(),
        ..RelayOptions::default()
    };
    let creds = pair("0012-3456-7890", "Test App", &PairingOptions { relay })
        .await
        .unwrap();
    let dir = temp_dir(tag);
    let file = dir.join("credentials.json");
    creds.save(&file).unwrap();
    let relay = grid.relay_addr().to_string();
    Setup {
        grid,
        creds: file,
        dir,
        relay,
    }
}

impl Setup {
    /// The command line: credentials, relay, pretend-now, fast read-backs, then `rest`.
    fn args(&self, rest: &[&str]) -> Vec<String> {
        let mut v: Vec<String> = [
            "--credentials",
            self.creds.to_str().unwrap(),
            "--relay",
            &self.relay,
            "--pretend-now",
            REAL_NOW,
            "--readback-pause-ms",
            "20",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        v.extend(rest.iter().map(|s| (*s).to_owned()));
        v
    }

    fn backups(&self) -> PathBuf {
        self.dir.join("backups")
    }
}

fn no_secrets(s: &Setup, shown: &str) {
    for secret in [SECRET_NAME, SECRET_SERIAL] {
        assert!(!shown.contains(secret), "{secret} shown: {shown}");
    }
    // Nothing of the credentials either: not the file's contents, not a key.
    let creds = std::fs::read_to_string(&s.creds).unwrap();
    let v: Value = serde_json::from_str(&creds).unwrap();
    fn strings(v: &Value, out: &mut Vec<String>) {
        match v {
            // Keys and certificates are long; the controller's peer ID (public, and logged by the
            // library) is not one of them.
            Value::String(s) if s.len() >= 80 => out.push(s.clone()),
            Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
            Value::Object(o) => o.values().for_each(|x| strings(x, out)),
            _ => {}
        }
    }
    let mut secrets = Vec::new();
    strings(&v, &mut secrets);
    assert!(!secrets.is_empty());
    for secret in secrets {
        assert!(
            !shown.contains(&secret),
            "something from the credentials was shown"
        );
    }
    assert!(!shown.contains("BEGIN"), "a key or certificate was shown");
}

/// The words of the "to undo:" line (its first word is the program's name).
fn undo_words(shown: &str) -> Vec<String> {
    let line = shown
        .lines()
        .find_map(|l| l.strip_prefix("to undo: "))
        .unwrap_or_else(|| panic!("no undo line in {shown}"));
    let mut words = Vec::new();
    let (mut cur, mut quoted, mut any) = (String::new(), false, false);
    for ch in line.chars() {
        match ch {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            ' ' if !quoted => {
                if any || !cur.is_empty() {
                    words.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        words.push(cur);
    }
    assert_eq!(words[0], "control");
    words.remove(0);
    words
}

#[tokio::test]
async fn a_dry_run_reads_plans_prints_and_sends_nothing() {
    let s = setup("dry").await;
    let before = (s.grid.rooms(), s.grid.house());
    for (rest, expect) in [
        (
            vec!["target", "3", "21.5"],
            r#"{"id":3,"setpoint":{"temperature":21.5}}"#,
        ),
        (vec!["pause", "--until", "+30m"], r#""type":"Pause""#),
        (vec!["boost-start"], r#""type":"Boost""#),
        (vec!["vacation-plan", "+2d", "+5d"], r#""state":"Active""#),
        (vec!["alarm", "118", "read"], r#""isRead":true"#),
    ] {
        let out = run(&s.args(&rest)).await;
        let shown = text(&out);
        assert!(out.status.success(), "{rest:?}: {shown}");
        assert!(shown.contains("dry run: nothing was sent"), "{shown}");
        assert!(shown.contains("danger:"), "{shown}");
        assert!(shown.contains("request: P"), "{shown}");
        assert!(shown.contains(expect), "{rest:?}: {shown}");
        no_secrets(&s, &shown);
    }
    // Risky ones say so.
    let out = run(&s.args(&["pause", "--until", "+30m"])).await;
    assert!(
        text(&out).contains("can leave the house cold"),
        "{}",
        text(&out)
    );
    assert!(text(&out).contains("--i-know"), "{}", text(&out));
    // Every request the stand-in saw was a GET, and nothing changed.
    assert!(s.grid.writes().is_empty(), "{:?}", s.grid.writes());
    assert!(s.grid.requests().iter().all(|r| r.method == "GET"));
    assert_eq!((s.grid.rooms(), s.grid.house()), before);
}

#[tokio::test]
async fn a_dry_run_says_what_is_wrong_with_a_write_that_is_not_valid() {
    let s = setup("invalid").await;
    for (rest, why) in [
        (vec!["target", "3", "40"], "outside the allowed range"),
        (vec!["target", "3", "21.3"], "multiple of 0.5"),
        (vec!["target", "99", "21"], "there is no room 99"),
        (vec!["room-mode", "3", "manual"], "living zone"),
        (vec!["pause"], "limits how long a pause"),
        (vec!["device", "1", "on"], "no on/off device"),
    ] {
        let out = run(&s.args(&rest)).await;
        let shown = text(&out);
        assert_eq!(out.status.code(), Some(1), "{rest:?}: {shown}");
        assert!(shown.contains("NOT VALID"), "{rest:?}: {shown}");
        assert!(shown.contains(why), "{rest:?}: {shown}");
    }
    // Not a time at all: a usage error, before anything is read.
    let out = run(&s.args(&["pause", "--until", "-5m"])).await;
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out).contains("is not a time"), "{}", text(&out));
    // A time with no zone is refused, not guessed.
    let out = run(&s.args(&[
        "vacation-plan",
        "2027-01-01T10:00:00",
        "2027-01-05T10:00:00Z",
    ]))
    .await;
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out).contains("no zone"), "{}", text(&out));
    assert!(s.grid.writes().is_empty());
}

#[tokio::test]
async fn send_needs_a_backup_dir_and_risky_writes_need_i_know() {
    let s = setup("refuse").await;
    // No backup dir: refused before anything is read or sent.
    let out = run(&s.args(&["--send", "target", "3", "21.5"])).await;
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("--backup-dir"), "{}", text(&out));
    // Risky without --i-know: refused, even with a backup dir.
    let b = s.backups();
    let backups = b.to_str().unwrap();
    for rest in [
        vec!["pause", "--until", "+30m"],
        vec!["vacation-now"],
        vec!["pause-temp", "7"],
    ] {
        let mut args = vec!["--send", "--backup-dir", backups];
        args.extend(rest.iter().copied());
        let out = run(&s.args(&args)).await;
        assert_eq!(out.status.code(), Some(2), "{rest:?}: {}", text(&out));
        assert!(text(&out).contains("--i-know"), "{}", text(&out));
    }
    // Nothing was contacted for any of those, and no backup was made.
    assert!(s.grid.requests().is_empty(), "{:?}", s.grid.requests());
    assert!(!b.exists());
}

#[tokio::test]
async fn a_full_send_reads_back_and_the_printed_undo_command_restores_everything() {
    let s = setup("roundtrip").await;
    let (rooms0, house0) = (s.grid.rooms(), s.grid.house());
    let b = s.backups();
    let backups = b.to_str().unwrap();

    let out = run(&s.args(&["--send", "--backup-dir", backups, "target", "3", "23.5"])).await;
    let shown = text(&out);
    assert!(out.status.success(), "{shown}");
    no_secrets(&s, &shown);
    assert!(shown.contains("saved the state before"), "{shown}");
    assert!(
        shown.contains("sent. The controller answered status 200"),
        "{shown}"
    );
    assert!(shown.contains("it took effect"), "{shown}");
    assert!(
        shown.contains("undo:    room 3: heat to 21 degrees now"),
        "{shown}"
    );
    // Exactly one write arrived, and it is the planned one.
    let writes = s.grid.writes();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(
        writes[0].content,
        Some(json!({"id": 3, "setpoint": {"temperature": 23.5}}))
    );
    assert_eq!(s.grid.rooms()[3]["setpoint"]["temperature"], 23.5);
    // The backup holds the state before (21 degrees in room 3) and no name or serial.
    let files: Vec<_> = std::fs::read_dir(&b)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let saved_text = std::fs::read_to_string(&files[0]).unwrap();
    assert!(!saved_text.contains(SECRET_NAME) && !saved_text.contains(SECRET_SERIAL));
    let saved: Value = serde_json::from_str(&saved_text).unwrap();
    let room3 = saved["snapshot"]["rooms"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == 3)
        .unwrap();
    assert_eq!(room3["setpoint"]["temperature"], 21.0);
    assert_eq!(saved["request"]["path"], "/api/rooms/3");

    // Run the undo command exactly as printed.
    let mut undo = undo_words(&shown);
    assert!(undo.contains(&"--send".to_owned()), "{undo:?}");
    undo.extend(["--readback-pause-ms".to_owned(), "20".to_owned()]);
    let out = run(&undo).await;
    let shown2 = text(&out);
    assert!(out.status.success(), "{undo:?}: {shown2}");
    assert!(shown2.contains("it took effect"), "{shown2}");
    assert_eq!((s.grid.rooms(), s.grid.house()), (rooms0, house0));
    assert_eq!(s.grid.writes().len(), 2);
}

#[tokio::test]
async fn a_schedule_goes_in_from_a_file_and_comes_back_from_the_saved_one() {
    let s = setup("schedule").await;
    let (rooms0, house0) = (s.grid.rooms(), s.grid.house());
    let day = json!([
        {"startTimeFromMidnight": "00:00:00", "endTimeFromMidnight": "07:00:00", "state": "Away"},
        {"startTimeFromMidnight": "07:00:00", "endTimeFromMidnight": "1.00:00:00", "state": "AtHome"},
    ]);
    let file = s.dir.join("week.json");
    std::fs::write(&file, json!({"monday": day, "friday": day}).to_string()).unwrap();
    let b = s.backups();
    let out = run(&s.args(&[
        "--send",
        "--backup-dir",
        b.to_str().unwrap(),
        "room-schedule",
        "4",
        "--file",
        file.to_str().unwrap(),
    ]))
    .await;
    let shown = text(&out);
    assert!(out.status.success(), "{shown}");
    assert!(shown.contains("it took effect"), "{shown}");
    let w = s.grid.writes();
    assert_eq!(w.len(), 1);
    assert_eq!(w[0].content.as_ref().unwrap()["schedule"]["monday"], day);
    assert_eq!(s.grid.rooms()[4]["schedule"]["friday"], day);
    // The undo writes the old two days back from a file next to the backup.
    let mut undo = undo_words(&shown);
    undo.extend(["--readback-pause-ms".to_owned(), "20".to_owned()]);
    assert!(undo.iter().any(|w| w.contains("undo-")), "{undo:?}");
    let out = run(&undo).await;
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!((s.grid.rooms(), s.grid.house()), (rooms0, house0));

    // A schedule with a fault is a plain refusal, and nothing is sent.
    std::fs::write(&file, json!({"monday": [day[1].clone()]}).to_string()).unwrap();
    let out = run(&s.args(&["room-schedule", "4", "--file", file.to_str().unwrap()])).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out).contains("the first period starts at"),
        "{}",
        text(&out)
    );
    assert_eq!(s.grid.writes().len(), 2);
}

#[tokio::test]
async fn a_risky_write_goes_with_i_know_and_a_backup_is_never_replaced() {
    let s = setup("risky").await;
    let b = s.backups();
    let backups = b.to_str().unwrap();
    let args = s.args(&[
        "--send",
        "--i-know",
        "--backup-dir",
        backups,
        "pause",
        "--until",
        "+30m",
    ]);
    let out = run(&args).await;
    let shown = text(&out);
    assert!(out.status.success(), "{shown}");
    assert!(shown.contains("it took effect"), "{shown}");
    assert_eq!(s.grid.house().unwrap().modes[2]["state"], "Active");
    assert_eq!(s.grid.rooms()[3]["setpoint"]["temperature"], 6.0);
    // The same action at the same pretended moment would write the same backup file: refused,
    // and nothing more is sent.
    let out = run(&args).await;
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("never replaced"), "{}", text(&out));
    assert_eq!(s.grid.writes().len(), 1);
    // Resume with the printed command.
    let mut undo = undo_words(&shown);
    undo.extend(["--readback-pause-ms".to_owned(), "20".to_owned()]);
    assert!(undo.contains(&"pause-resume".to_owned()), "{undo:?}");
    let out = run(&undo).await;
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(s.grid.house().unwrap().modes[2]["state"], "Inactive");
    assert_eq!(s.grid.rooms()[3]["setpoint"]["temperature"], 21.0);
}

#[tokio::test]
async fn a_refusal_by_the_controller_is_shown_in_full_and_a_missing_effect_is_not_confirmed() {
    let s = setup("rejected").await;
    let b = s.backups();
    let backups = b.to_str().unwrap();
    // The controller refuses: its whole answer is printed, exit 1, state unchanged.
    s.grid.set(|sw| sw.reject_next_writes = 1);
    let out = run(&s.args(&["--send", "--backup-dir", backups, "target", "3", "21.5"])).await;
    let shown = text(&out);
    assert_eq!(out.status.code(), Some(1), "{shown}");
    assert!(
        shown.contains("the controller's answer, in full"),
        "{shown}"
    );
    assert!(shown.contains("does not conform to JSON Schema"), "{shown}");
    assert_eq!(s.grid.rooms()[3]["setpoint"]["temperature"], 21.0);
    // The controller accepts and ignores: the read-backs never show it. (Another backup
    // directory: the pretended time is the same, so the backup file would have the same name.)
    s.grid.set(|sw| sw.ignore_next_writes = 1);
    let second = s.dir.join("backups-2");
    let out = run(&s.args(&[
        "--send",
        "--backup-dir",
        second.to_str().unwrap(),
        "--readbacks",
        "2",
        "target",
        "3",
        "20.0",
    ]))
    .await;
    let shown = text(&out);
    assert_eq!(out.status.code(), Some(1), "{shown}");
    assert!(shown.contains("NOT CONFIRMED"), "{shown}");
    assert!(shown.contains("read-back 2/2"), "{shown}");
    assert!(shown.contains("to undo:"), "{shown}");
}

#[tokio::test]
async fn save_schedule_reads_a_week_to_a_file_and_the_same_week_can_be_written_back() {
    let s = setup("save").await;
    let (rooms0, house0) = (s.grid.rooms(), s.grid.house());
    let file = s.dir.join("week8.json");
    let out = run(&s.args(&["save-schedule", "room", "8", file.to_str().unwrap()])).await;
    assert!(out.status.success(), "{}", text(&out));
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(saved, s.grid.rooms()[8]["schedule"]);
    // An existing file is never replaced.
    let out = run(&s.args(&["save-schedule", "room", "8", file.to_str().unwrap()])).await;
    assert_eq!(out.status.code(), Some(1));
    // The zone's week too.
    let zone = s.dir.join("zone.json");
    let out = run(&s.args(&["save-schedule", "zone", zone.to_str().unwrap()])).await;
    assert!(out.status.success(), "{}", text(&out));
    let z: Value = serde_json::from_str(&std::fs::read_to_string(&zone).unwrap()).unwrap();
    assert_eq!(z, s.grid.house().unwrap().zones[0]["schedule"]);
    assert!(s.grid.writes().is_empty());
    // Writing the same week back changes nothing. Two days in one request is what the reference
    // has seen work.
    let b = s.backups();
    let seven = [
        "--send",
        "--backup-dir",
        b.to_str().unwrap(),
        "room-schedule",
        "8",
        "--file",
        file.to_str().unwrap(),
    ];
    let mut two = seven.to_vec();
    two.extend(["--days", "mon,tue"]);
    let out = run(&s.args(&two)).await;
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("already"), "{}", text(&out));
    assert_eq!(s.grid.writes().len(), 1);
    let mut all = vec!["--allow-guess"];
    all.extend(seven);
    // The same pretended second would name the backup like the one before: another directory.
    let b2 = s.dir.join("backups-2");
    all[3] = b2.to_str().unwrap();
    let out = run(&s.args(&all)).await;
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(s.grid.writes().len(), 2);
    assert_eq!(
        s.grid.writes()[1].content.as_ref().unwrap()["schedule"]
            .as_object()
            .unwrap()
            .len(),
        7
    );
    assert_eq!((s.grid.rooms(), s.grid.house()), (rooms0, house0));
}

// ------------------------------------------------ input checks and more cases

#[tokio::test]
async fn what_is_typed_is_what_is_meant_or_it_is_refused_before_anything_is_read() {
    let s = setup("typos").await;
    for (rest, why) in [
        (vec!["target", "3", "22,5"], "not a plain number"),
        (vec!["target", "3", "1e1"], "not a plain number"),
        (vec!["target", "3", "NaN"], "not a plain number"),
        (vec!["target", "3", "inf"], "not a plain number"),
        (vec!["target", "3", "-5"], "not a plain number"),
        (vec!["target", "3", "+22"], "not a plain number"),
        (vec!["target", "3", ".5"], "not a plain number"),
        (vec!["target", "3", "22."], "not a plain number"),
        (vec!["target", "3", "0x16"], "not a plain number"),
        (vec!["target", "3", " 22"], "not a plain number"),
        (vec!["target", "03", "22"], "not a whole number"),
        (vec!["target", "+3", "22"], "not a whole number"),
        (vec!["target", "-3", "22"], "not a whole number"),
        (vec!["target", "3.0", "22"], "not a whole number"),
        (vec!["target", "Study", "22"], "not a whole number"),
        (vec!["home-now", "3,"], "not a whole number"),
        (vec!["home-now", "3 4"], "not a whole number"),
        (vec!["alarm", "118", "READ"], "not read or unread"),
        // A flag the action does not take is a mistake, not something to drop.
        (vec!["target", "3", "22", "--away", "17"], "does not take"),
        (
            vec!["pause", "--until", "+10m", "--file", "x"],
            "does not take",
        ),
        (vec!["vacation-cancel", "--days", "mon"], "does not take"),
        (
            vec!["temps", "3", "--at-home", "22", "--at-home", "23"],
            "twice",
        ),
        (vec!["temps", "3"], "give one of"),
        (vec!["pause", "--until", "+5x"], "not like +30m"),
        (vec!["pause", "--until", "+-5m"], "not like +30m"),
        (vec!["pause", "--until", "+m"], "not like +30m"),
    ] {
        let out = run(&s.args(&rest)).await;
        assert_eq!(out.status.code(), Some(2), "{rest:?}: {}", text(&out));
        assert!(text(&out).contains(why), "{rest:?}: {}", text(&out));
    }
    // Not one of those read anything.
    assert!(s.grid.requests().is_empty(), "{:?}", s.grid.requests());
    // Plain ones are what they say: 22.50 is 22.5, and a leading zero after the point is fine.
    let out = run(&s.args(&["target", "3", "22.50"])).await;
    assert!(
        text(&out).contains(r#"{"id":3,"setpoint":{"temperature":22.5}}"#),
        "{}",
        text(&out)
    );
}

#[tokio::test]
async fn several_temperatures_manual_and_a_whole_week_are_guesses_that_must_be_asked_for() {
    let s = setup("guesses").await;
    // Several temperatures in one request and the manual one are planned without any flag.
    for rest in [
        vec!["temps", "3", "--at-home", "22", "--away", "17"],
        vec!["temps", "8", "--manual", "22.5"],
    ] {
        let out = run(&s.args(&rest)).await;
        assert!(out.status.success(), "{rest:?}: {}", text(&out));
        assert!(text(&out).contains("dry run"), "{}", text(&out));
    }
    // One at-home or away temperature is what the reference has seen work.
    let out = run(&s.args(&["temps", "3", "--away", "17.5"])).await;
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains(r#"{"id":3,"regulation":{"awaySetpoint":17.5}}"#),
        "{}",
        text(&out)
    );
    // Asked for, they are planned (and still sent only with --send).
    let out = run(&s.args(&[
        "--allow-guess",
        "temps",
        "3",
        "--at-home",
        "22",
        "--away",
        "17",
    ]))
    .await;
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("dry run"), "{}", text(&out));
    // A schedule file with a key that is not a day (a typo) is refused, not half-used.
    let day = json!([{"startTimeFromMidnight": "00:00:00", "endTimeFromMidnight": "1.00:00:00",
        "state": "Away"}]);
    let file = s.dir.join("typo.json");
    std::fs::write(&file, json!({"Monday": day, "tuesday": day}).to_string()).unwrap();
    let out = run(&s.args(&["room-schedule", "4", "--file", file.to_str().unwrap()])).await;
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(
        text(&out).contains("not days of the week"),
        "{}",
        text(&out)
    );
    assert!(s.grid.writes().is_empty());
}

#[tokio::test]
async fn an_open_ended_vacation_needs_its_own_permission_and_a_pretended_clock_stays_on_loopback() {
    let s = setup("vacation").await;
    let out = run(&s.args(&["vacation-now"])).await;
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("NOT VALID"), "{}", text(&out));
    assert!(
        text(&out).contains("--allow-open-vacation"),
        "{}",
        text(&out)
    );
    let out = run(&s.args(&["--allow-open-vacation", "vacation-now"])).await;
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("dry run"), "{}", text(&out));
    // --pretend-now together with --send on any address that is not 127.0.0.1: refused at once.
    let b = s.backups();
    for relay in ["10.255.255.1:443", "192.0.2.10:443"] {
        let out = run(&[
            "--credentials".into(),
            s.creds.to_str().unwrap().into(),
            "--relay".into(),
            relay.into(),
            "--pretend-now".into(),
            REAL_NOW.into(),
            "--send".into(),
            "--backup-dir".into(),
            b.to_str().unwrap().into(),
            "alarm".into(),
            "118".into(),
            "read".into(),
        ])
        .await;
        assert_eq!(out.status.code(), Some(2), "{relay}: {}", text(&out));
        assert!(text(&out).contains("--pretend-now"), "{}", text(&out));
    }
    // With the vendor's own addresses (no --relay at all) it is refused too.
    let out = run(&[
        "--credentials".into(),
        s.creds.to_str().unwrap().into(),
        "--pretend-now".into(),
        REAL_NOW.into(),
        "--send".into(),
        "--backup-dir".into(),
        b.to_str().unwrap().into(),
        "alarm".into(),
        "118".into(),
        "read".into(),
    ])
    .await;
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(!b.exists());
    assert!(s.grid.writes().is_empty());
}

#[tokio::test]
async fn the_backup_holds_the_whole_house_the_undo_is_shown_before_the_send_and_a_no_op_is_said_so()
{
    let s = setup("whole").await;
    let b = s.backups();
    let backups = b.to_str().unwrap();
    // A write of what is already there (room 3 already heats to 21).
    let out = run(&s.args(&["--send", "--backup-dir", backups, "target", "3", "21"])).await;
    let shown = text(&out);
    assert!(out.status.success(), "{shown}");
    assert!(shown.contains("already shows exactly this"), "{shown}");
    assert!(shown.contains("it already was before"), "{shown}");
    assert!(!shown.contains("it took effect."), "{shown}");
    // The undo line comes before "sending now" and again at the end.
    let undo_at = shown.find("to undo:").unwrap();
    let sending_at = shown.find("sending now").unwrap();
    assert!(undo_at < sending_at, "{shown}");
    assert!(shown.rfind("to undo:").unwrap() > sending_at, "{shown}");
    // The backup is the whole house: every room with its own schedule, the zone with its
    // schedule, the four modes, the settings, the alarms; readable, with no name or serial.
    let files: Vec<_> = std::fs::read_dir(&b)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let text_saved = std::fs::read_to_string(&files[0]).unwrap();
    assert!(text_saved.contains('\n'), "readable, not one line");
    assert!(!text_saved.contains(SECRET_NAME) && !text_saved.contains(SECRET_SERIAL));
    let saved: Value = serde_json::from_str(&text_saved).unwrap();
    let snap = &saved["snapshot"];
    assert_eq!(snap["rooms"].as_array().unwrap().len(), 10);
    assert!(
        snap["rooms"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["schedule"]["monday"].is_array())
    );
    assert!(snap["zones"][0]["schedule"]["friday"].is_array());
    assert_eq!(snap["modes"].as_array().unwrap().len(), 4);
    assert!(snap["settings"]["vacationTemperature"]["setpoint"].is_number());
    assert_eq!(snap["alarms"].as_array().unwrap().len(), 2);
    assert_eq!(snap["info"]["serialNo"], "");

    // A refused write: the backup was made, the undo was on screen before, nothing changed.
    s.grid.set(|sw| sw.reject_next_writes = 1);
    let second = s.dir.join("backups-2");
    let out = run(&s.args(&[
        "--send",
        "--backup-dir",
        second.to_str().unwrap(),
        "target",
        "3",
        "21.5",
    ]))
    .await;
    let shown = text(&out);
    assert_eq!(out.status.code(), Some(1), "{shown}");
    assert!(
        shown.contains("to undo:") && shown.contains("sending now"),
        "{shown}"
    );
    assert!(std::fs::read_dir(&second).unwrap().count() == 1);
    assert_eq!(s.grid.rooms()[3]["setpoint"]["temperature"], 21.0);
}

#[tokio::test]
async fn an_undo_that_does_not_restore_everything_says_so_and_a_pause_does_not_start_over_a_vacation()
 {
    let s = setup("notes").await;
    let b = s.backups();
    let backups = b.to_str().unwrap();
    // "Home now" on, then a pause: the pause ends it, and the tool says its undo cannot bring it back.
    let out = run(&s.args(&[
        "--send",
        "--backup-dir",
        backups,
        "home-now",
        "0,1,2,3,5,6,7,9",
    ]))
    .await;
    assert!(out.status.success(), "{}", text(&out));
    let b2 = s.dir.join("b2");
    let out = run(&s.args(&[
        "--send",
        "--i-know",
        "--backup-dir",
        b2.to_str().unwrap(),
        "pause",
        "--until",
        "+30m",
    ]))
    .await;
    let shown = text(&out);
    assert!(out.status.success(), "{shown}");
    assert!(
        shown.contains("NOTE:") && shown.contains("does not bring it back"),
        "{shown}"
    );
    // A pause over a running vacation is refused with the reference's reason.
    let b3 = s.dir.join("b3");
    let out = run(&s.args(&[
        "--send",
        "--backup-dir",
        b3.to_str().unwrap(),
        "pause-resume",
    ]))
    .await;
    assert!(out.status.success(), "{}", text(&out));
    s.grid.update_house(|h| {
        h.modes[1] =
            json!({"type": "Vacation", "state": "Active", "startTime": "2026-11-04T16:00:00"})
    });
    let out = run(&s.args(&["pause", "--until", "+30m"])).await;
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(
        text(&out).contains("Vacation mode is running"),
        "{}",
        text(&out)
    );
}

#[tokio::test]
async fn a_dry_run_of_every_action_sends_nothing_whatever_its_verdict() {
    let s = setup("everyaction").await;
    let before = (s.grid.rooms(), s.grid.house());
    let day = json!([{"startTimeFromMidnight": "00:00:00", "endTimeFromMidnight": "1.00:00:00",
        "state": "Away"}]);
    let file = s.dir.join("day.json");
    std::fs::write(&file, json!({"monday": day}).to_string()).unwrap();
    let f = file.to_str().unwrap();
    let actions: Vec<Vec<&str>> = vec![
        vec!["target", "3", "21.5"],
        vec!["temps", "3", "--at-home", "22.5"],
        vec!["room-mode", "8", "schedule"],
        vec!["room-schedule", "8", "--file", f],
        vec!["zone-mode", "manual"],
        vec!["zone-schedule", "--file", f],
        vec!["home-now", "3"],
        vec!["home-now-stop"],
        vec!["vacation-now"],
        vec!["--allow-open-vacation", "vacation-now"],
        vec!["vacation-plan", "+2d", "+3d"],
        vec!["vacation-cancel"],
        vec!["pause", "--until", "+10m"],
        vec!["--allow-open-pause", "pause"],
        vec!["pause-resume"],
        vec!["boost-start"],
        vec!["boost-stop"],
        vec!["vacation-temp", "16"],
        vec!["pause-temp", "7"],
        vec!["alarm", "119", "read"],
        vec!["device", "1", "on"],
    ];
    for rest in actions {
        let out = run(&s.args(&rest)).await;
        let shown = text(&out);
        assert_ne!(out.status.code(), Some(2), "{rest:?}: {shown}");
        assert!(!shown.contains("sending now"), "{rest:?}: {shown}");
        assert!(
            !shown.contains("saved the state before"),
            "{rest:?}: {shown}"
        );
    }
    assert!(s.grid.writes().is_empty(), "{:?}", s.grid.writes());
    assert!(s.grid.requests().iter().all(|r| r.method == "GET"));
    assert_eq!((s.grid.rooms(), s.grid.house()), before);
    // A planned time is shown in real time as well as on the controller's clock.
    let out = run(&s.args(&["pause", "--until", "+10m"])).await;
    assert!(
        text(&out).contains("times:   ends at real "),
        "{}",
        text(&out)
    );
}

/// A Rust `Option` printed raw ("Some(22.0)", "None") is a bug in a message; none may reach a person.
fn assert_no_raw_options(rest: &[&str], shown: &str) {
    // (`"None"` in quotes is the controller's own text for a room in no zone.)
    let shown = shown.replace("\"None\"", "");
    let shown = shown.as_str();
    for raw in ["Some(", "None", "Ok(", "Err("] {
        assert!(!shown.contains(raw), "{rest:?} printed `{raw}`: {shown}");
    }
}

#[tokio::test]
async fn no_message_of_the_tool_shows_a_raw_option() {
    let s = setup("rawoption").await;
    let b = s.backups();
    let backups = b.to_str().unwrap();
    // Dry runs, with the notes about what an undo does not put back (they print temperatures).
    for rest in [
        vec!["room-mode", "8", "schedule"],
        vec!["room-mode", "8", "manual"],
        vec!["zone-mode", "manual"],
        vec!["target", "3", "21.5"],
        vec!["target", "8", "21.5"],
        vec!["home-now", "3"],
        vec!["vacation-plan", "+2d", "+3d"],
        vec!["pause", "--until", "+10m"],
        vec!["vacation-cancel"],
        vec!["alarm", "118", "read"],
    ] {
        let shown = text(&run(&s.args(&rest)).await);
        assert_no_raw_options(&rest, &shown);
    }
    // Sends the controller takes and ignores: the read-backs say what they saw instead.
    for (i, rest) in [
        vec!["target", "3", "20.0"],
        vec!["vacation-temp", "17"],
        vec!["alarm", "118", "read"],
        vec!["room-mode", "8", "schedule"],
    ]
    .into_iter()
    .enumerate()
    {
        s.grid.set(|sw| sw.ignore_next_writes = 1);
        let dir = s.dir.join(format!("ignored-{i}"));
        let mut args = vec![
            "--send",
            "--backup-dir",
            dir.to_str().unwrap(),
            "--readbacks",
            "2",
        ];
        args.extend(rest.iter().copied());
        let shown = text(&run(&s.args(&args)).await);
        assert!(shown.contains("NOT CONFIRMED"), "{rest:?}: {shown}");
        assert!(shown.contains("not yet: "), "{rest:?}: {shown}");
        assert_no_raw_options(&rest, &shown);
    }
    // A send that works: the answer already shows it, and the tool still reads back.
    let out = run(&s.args(&["--send", "--backup-dir", backups, "target", "3", "23.5"])).await;
    let shown = text(&out);
    assert!(out.status.success(), "{shown}");
    assert!(
        shown.contains("the controller's answer already shows it"),
        "{shown}"
    );
    assert!(shown.contains("read-back 1/"), "{shown}");
    assert!(shown.contains("it took effect."), "{shown}");
    assert_no_raw_options(&["target"], &shown);
}
