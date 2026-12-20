//! The three small programs (`relay_probe`, `pair`, `rooms`) run as programs, against the fake
//! grid on 127.0.0.1 and nothing else.

use danfoss_link::testing::{FakeGrid, GridConfig};
use std::path::PathBuf;
use std::process::Output;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::process::Command;

/// The grid's pairing code, with letters that are not hex digits: the output of the programs is
/// full of hex (fingerprints, peer IDs) and digits (times), in which digits like "67890" turn up
/// by chance now and then, so a secret made of them gives false alarms.
const CODE: &str = "0012-gqzx-wvkpy";
const PASSWORD: &str = "wvkpy";

fn example(name: &str) -> PathBuf {
    // The examples are built next to the tests, in `<target>/<profile>/examples`; where exactly
    // the test program itself sits depends on the cargo version, so look upwards for it.
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    std::env::current_exe()
        .unwrap()
        .ancestors()
        .map(|dir| dir.join("examples").join(&file))
        .find(|path| path.exists())
        .unwrap_or_else(|| panic!("{file} is not built: run the whole `cargo test --all-features`"))
}

async fn run(name: &str, args: &[&str]) -> Output {
    tokio::time::timeout(
        Duration::from_secs(120),
        Command::new(example(name)).args(args).output(),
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
    let dir = std::env::temp_dir().join(format!("danfoss-tools-{tag}-{}", hex::encode(random)));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn grid_with_log() -> (FakeGrid, Arc<Mutex<Vec<String>>>) {
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = lines.clone();
    let grid = FakeGrid::start(GridConfig {
        pairing_code: CODE.into(),
        log: Some(Arc::new(move |l: &str| {
            sink.lock().unwrap().push(l.to_owned())
        })),
        ..GridConfig::default()
    })
    .await
    .unwrap();
    (grid, lines)
}

#[tokio::test]
async fn relay_probe_needs_an_address_and_sends_only_the_tls_handshake() {
    let none = run("relay_probe", &[]).await;
    assert_eq!(none.status.code(), Some(2), "{}", text(&none));
    let two = run("relay_probe", &["127.0.0.1:1", "127.0.0.1:2"]).await;
    assert_eq!(two.status.code(), Some(2));

    let (grid, lines) = grid_with_log().await;
    let out = run("relay_probe", &[&grid.relay_addr().to_string()]).await;
    let shown = text(&out);
    assert!(out.status.success(), "{shown}");
    assert!(shown.contains("handshake complete"), "{shown}");
    assert!(shown.contains("cipher suite"), "{shown}");
    assert!(
        shown.contains("SHA-256 of its SubjectPublicKeyInfo"),
        "{shown}"
    );
    assert!(shown.contains("nothing else was sent"), "{shown}");
    // The fake relay saw a TLS session and then a goodbye: no handshake, no whitelist, no call.
    for _ in 0..100 {
        if lines
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("connection ended"))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let log = lines.lock().unwrap().join("\n");
    assert!(log.contains("relay: TLS up"), "{log}");
    assert!(log.contains("said goodbye"), "{log}");
    for forbidden in ["whitelist", "place_call", "pairing", "ignoring message"] {
        assert!(!log.contains(forbidden), "{forbidden} in {log}");
    }
    let stats = grid.stats();
    assert_eq!((stats.place_calls, stats.pairing_calls), (0, 0));
    assert!(stats.last_whitelist.is_empty());
}

#[tokio::test]
async fn relay_probe_says_what_went_wrong_when_the_handshake_fails() {
    // A server that sends garbage instead of a TLS handshake.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        let (mut tcp, _) = listener.accept().await.unwrap();
        let _ = tcp.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    });
    let out = run("relay_probe", &[&addr.to_string()]).await;
    let shown = text(&out);
    assert_eq!(out.status.code(), Some(1), "{shown}");
    assert!(shown.contains("the TLS handshake failed"), "{shown}");
    // What we sent (the first bytes of a ClientHello: 16 03 01) and what came back (HTTP).
    assert!(shown.contains("bytes we sent: 1603"), "{shown}");
    assert!(shown.contains(&hex::encode(b"HTTP/1.1")), "{shown}");
}

#[tokio::test]
async fn pair_and_rooms_write_and_read_as_they_promise() {
    let (grid, _) = grid_with_log().await;
    let relay = grid.relay_addr().to_string();
    let dir = temp_dir("pair");
    let file = dir.join("credentials.json");
    let file_s = file.to_str().unwrap();

    // A wrong code: failure, and no file.
    let out = run(
        "pair",
        &[
            "--code",
            "0012-gqzx-wvkpz",
            "--out",
            file_s,
            "--relay",
            &relay,
        ],
    )
    .await;
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("code does not match"), "{}", text(&out));
    assert!(!file.exists(), "nothing is written when pairing failed");
    // (The failed attempt used the code up: it is shown again.)
    grid.reopen_code();
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        0,
        "not even a temporary file"
    );

    // The right code: a file, and neither the code nor the key on the screen.
    let out = run(
        "pair",
        &[
            "--code",
            "0012-gqzx-wvkpy",
            "--out",
            file_s,
            "--relay",
            &relay,
        ],
    )
    .await;
    let shown = text(&out);
    assert!(out.status.success(), "{shown}");
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(saved.contains("PRIVATE KEY"));
    for secret in [PASSWORD, "0012-gqzx", "PRIVATE KEY", "0012gqzx"] {
        assert!(!shown.contains(secret), "{secret:?} printed: {shown}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // A second run (with the code made valid again) must not replace the file without --force.
    grid.reopen_code();
    let before = std::fs::read(&file).unwrap();
    let out = run(
        "pair",
        &[
            "--code",
            "0012-gqzx-wvkpy",
            "--out",
            file_s,
            "--relay",
            &relay,
        ],
    )
    .await;
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("exists already"), "{}", text(&out));
    assert_eq!(
        std::fs::read(&file).unwrap(),
        before,
        "the file is untouched"
    );
    assert_eq!(grid.stats().pairings_ok, 1, "it did not even try to pair");
    let out = run(
        "pair",
        &[
            "--code",
            "0012-gqzx-wvkpy",
            "--out",
            file_s,
            "--relay",
            &relay,
            "--force",
        ],
    )
    .await;
    assert!(out.status.success(), "{}", text(&out));
    assert_ne!(std::fs::read(&file).unwrap(), before, "--force replaced it");

    // `rooms` reads, and offers nothing that writes.
    let out = run("rooms", &["--credentials", file_s, "--relay", &relay]).await;
    let shown = text(&out);
    assert!(out.status.success(), "{shown}");
    assert!(shown.contains("3 rooms"), "{shown}");
    assert!(
        grid.requests().iter().all(|r| r.method == "GET"),
        "{:?}",
        grid.requests()
    );
    for write_option in [["--set", "21"], ["--room", "0"], ["--temperature", "21"]] {
        let mut args = vec!["--credentials", file_s, "--relay", &relay];
        args.extend(write_option);
        let out = run("rooms", &args).await;
        assert_eq!(
            out.status.code(),
            Some(2),
            "{write_option:?}: {}",
            text(&out)
        );
    }
    assert!(grid.requests().iter().all(|r| r.method == "GET"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn survey_only_reads_prints_no_values_and_guards_its_directory() {
    let (grid, _) = grid_with_log().await;
    let relay = grid.relay_addr().to_string();
    let dir = temp_dir("survey");
    let file = dir.join("credentials.json");
    let file_s = file.to_str().unwrap();
    let out = run(
        "pair",
        &[
            "--code",
            "0012-gqzx-wvkpy",
            "--out",
            file_s,
            "--relay",
            &relay,
        ],
    )
    .await;
    assert!(out.status.success(), "{}", text(&out));
    let mut rooms = danfoss_link::testing::rooms_fixture();
    rooms[0]["name"] = serde_json::json!("Zzsecretname");
    rooms[0]["ambientTemperature"] = serde_json::json!(23.456789);
    grid.set_rooms(rooms);
    let result = dir.join("result");
    let result_s = result.to_str().unwrap();

    // Options that would write, or paths outside /api/, are refused before anything is sent.
    for bad in [
        vec!["--set", "21"],
        vec!["--method", "PATCH"],
        vec!["--path", "/etc/passwd"],
        vec!["--path", "/api/rooms?x=1"],
        vec!["--only-extra"],
    ] {
        let mut args = vec![
            "--credentials",
            file_s,
            "--out",
            result_s,
            "--relay",
            &relay,
        ];
        args.extend(bad.clone());
        let out = run("survey", &args).await;
        assert_eq!(out.status.code(), Some(2), "{bad:?}: {}", text(&out));
    }
    assert!(grid.requests().is_empty());
    assert!(!result.exists(), "refused runs create nothing");

    let args = [
        "--credentials",
        file_s,
        "--out",
        result_s,
        "--relay",
        &relay,
        "--pause-ms",
        "0",
        "--path",
        "/api/extra",
    ];
    let out = run("survey", &args).await;
    let shown = text(&out);
    assert!(out.status.success(), "{shown}");
    assert!(shown.contains("/api/rooms/2"), "{shown}");
    assert!(shown.contains("/api/extra"), "{shown}");
    assert!(shown.contains("the walk is complete"), "{shown}");
    for secret in ["Zzsecretname", "23.4567", "456789"] {
        assert!(!shown.contains(secret), "{secret:?} printed: {shown}");
    }
    assert!(shown.contains("name: string"), "{shown}");
    let seen = grid.requests();
    assert!(seen.len() > 10);
    assert!(
        seen.iter()
            .all(|r| r.method == "GET" && r.content.is_none()),
        "{seen:?}"
    );
    let saved = std::fs::read_to_string(result.join("004-api-rooms.json")).unwrap();
    assert!(saved.contains("Zzsecretname"), "the files hold the values");

    // A directory with survey files is refused untouched; --overwrite replaces them.
    let before = std::fs::read(result.join("index.json")).unwrap();
    let out = run("survey", &args).await;
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("--overwrite"), "{}", text(&out));
    assert_eq!(std::fs::read(result.join("index.json")).unwrap(), before);
    let count = grid.requests().len();
    assert_eq!(count, seen.len(), "the refused run sent nothing");
    let mut again = args.to_vec();
    again.push("--overwrite");
    let out = run("survey", &again).await;
    assert!(out.status.success(), "{}", text(&out));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn pair_logs_records_and_show_record_reads_it() {
    let (grid, _) = grid_with_log().await;
    let relay = grid.relay_addr().to_string();
    let dir = temp_dir("record");
    let creds = dir.join("credentials.json");
    let record = dir.join("pairing.jsonl");
    let (creds_s, record_s) = (creds.to_str().unwrap(), record.to_str().unwrap());

    // A wrong code, recorded: it fails, says what to send back, and the record is there.
    let out = run(
        "pair",
        &[
            "--code",
            "0012-gqzx-wvkpz",
            "--out",
            creds_s,
            "--relay",
            &relay,
            "--record",
            record_s,
        ],
    )
    .await;
    let shown = text(&out);
    assert_eq!(out.status.code(), Some(1), "{shown}");
    assert!(shown.contains("The code is used ONCE"), "{shown}");
    assert!(shown.contains("What to send back"), "{shown}");
    assert!(shown.contains("the step that failed: "), "{shown}");
    assert!(shown.contains("FAILED while"), "{shown}");
    assert!(shown.contains(record_s), "{shown}");
    for secret in ["0012-gqzx", "0012gqzx", PASSWORD] {
        assert!(!shown.contains(secret), "{secret:?} printed: {shown}");
    }
    assert!(!creds.exists());
    assert!(record.exists());
    // A record is never replaced.
    let out = run(
        "pair",
        &[
            "--code",
            "0012-gqzx-wvkpy",
            "--out",
            creds_s,
            "--relay",
            &relay,
            "--record",
            record_s,
        ],
    )
    .await;
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(text(&out).contains("exists already"), "{}", text(&out));
    assert_eq!(grid.stats().pairings_ok, 0, "it did not even try to pair");

    // The right code, verbose, recorded in a new file.
    grid.reopen_code();
    let record2 = dir.join("pairing2.jsonl");
    let record2_s = record2.to_str().unwrap();
    let out = run(
        "pair",
        &[
            "--code",
            "0012-gqzx-wvkpy",
            "--out",
            creds_s,
            "--relay",
            &relay,
            "--verbose",
            "--record",
            record2_s,
        ],
    )
    .await;
    let shown = text(&out);
    assert!(out.status.success(), "{shown}");
    assert!(
        shown.contains("PACE: the controller's proof matches ours"),
        "{shown}"
    );
    assert!(
        shown.contains("DEBUG danfoss_link::relay"),
        "--verbose shows DEBUG: {shown}"
    );
    for secret in [PASSWORD, "0012-gqzx", "PRIVATE KEY", "0012gqzx"] {
        assert!(!shown.contains(secret), "{secret:?} printed: {shown}");
    }
    // Without --verbose there is no DEBUG, with --record nothing else is written next to it.
    grid.reopen_code();
    let out = run(
        "pair",
        &[
            "--code",
            "0012-gqzx-wvkpy",
            "--out",
            creds_s,
            "--relay",
            &relay,
            "--force",
        ],
    )
    .await;
    assert!(out.status.success(), "{}", text(&out));
    assert!(!text(&out).contains("DEBUG"), "{}", text(&out));
    assert!(
        text(&out).contains("INFO danfoss_link::pairing"),
        "{}",
        text(&out)
    );
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    files.sort();
    assert_eq!(
        files,
        ["credentials.json", "pairing.jsonl", "pairing2.jsonl"],
        "no record without --record"
    );

    // show_record reads both records.
    for file in [record_s, record2_s] {
        let out = run("show_record", &[file]).await;
        assert!(out.status.success(), "{}", text(&out));
        let shown = text(&out);
        assert!(shown.contains("ClientHello"), "{shown}");
        assert!(shown.contains("=== summary ==="), "{shown}");
    }
    let shown = text(&run("show_record", &[record2_s]).await);
    assert!(shown.contains("GoAhead"), "{shown}");
    assert!(shown.contains("nothing unusual"), "{shown}");
    let shown = text(&run("show_record", &["no-such-file.jsonl"]).await);
    assert!(shown.contains("cannot read"), "{shown}");

    // rooms and relay_probe take the same two options.
    let record3 = dir.join("rooms.jsonl");
    let out = run(
        "rooms",
        &[
            "--credentials",
            creds_s,
            "--relay",
            &relay,
            "--verbose",
            "--record",
            record3.to_str().unwrap(),
        ],
    )
    .await;
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains("the controller answered GET /api/rooms"),
        "{}",
        text(&out)
    );
    let shown = text(&run("show_record", &[record3.to_str().unwrap()]).await);
    assert!(shown.contains("router-1"), "{shown}");
    let record4 = dir.join("probe.jsonl");
    let out = run(
        "relay_probe",
        &[&relay, "--record", record4.to_str().unwrap()],
    )
    .await;
    assert!(out.status.success(), "{}", text(&out));
    let shown = text(&run("show_record", &[record4.to_str().unwrap()]).await);
    assert!(shown.contains("ServerHelloDone"), "{shown}");
    std::fs::remove_dir_all(&dir).unwrap();
}
