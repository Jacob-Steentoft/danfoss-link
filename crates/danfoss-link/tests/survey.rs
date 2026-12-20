//! The survey walk (`danfoss_link::survey`) against the in-process fake relay, router and
//! controller. Nothing here leaves 127.0.0.1.

use danfoss_link::pairing::{PairingOptions, pair};
use danfoss_link::survey::{self, DOCUMENTED, Kind, Options, Outcome, SPECULATIVE, Walk};
use danfoss_link::testing::{FakeGrid, GridConfig};
use danfoss_link::{Client, ClientOptions, Credentials, RelayOptions, Timeouts};
use serde_json::{Value, json};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

const CODE: &str = "0012-3456-7890";

async fn limited<T>(body: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(120), body)
        .await
        .expect("the test took more than 120 seconds: something hangs")
}

fn relay_for(grid: &FakeGrid) -> RelayOptions {
    RelayOptions {
        addrs: vec![grid.relay_addr()],
        timeouts: Timeouts {
            connect: Duration::from_secs(5),
            tls_handshake: Duration::from_secs(10),
            control_reply: Duration::from_secs(5),
            routing_step: Duration::from_secs(5),
            request: Duration::from_secs(10),
            ping_reply: Duration::from_secs(2),
        },
        ..RelayOptions::default()
    }
}

async fn credentials(grid: &FakeGrid) -> Credentials {
    pair(
        CODE,
        "Test App",
        &PairingOptions {
            relay: relay_for(grid),
        },
    )
    .await
    .expect("pairing works")
}

async fn client(grid: &FakeGrid, read_only: bool) -> Client {
    Client::new(
        credentials(grid).await,
        ClientOptions {
            relay: relay_for(grid),
            read_only,
            ..ClientOptions::default()
        },
    )
}

fn temp_dir(tag: &str) -> PathBuf {
    let mut random = [0u8; 4];
    getrandom::fill(&mut random).unwrap();
    let dir = std::env::temp_dir().join(format!("danfoss-survey-{tag}-{}", hex::encode(random)));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn quick() -> Options {
    Options {
        pause: Duration::ZERO,
        ..Options::default()
    }
}

async fn walk(grid: &FakeGrid, dir: &Path, options: Options) -> survey::Report {
    let walk = Walk::new(client(grid, true).await, dir.to_path_buf(), options).unwrap();
    let (report, client) = walk.run(|_| {}).await;
    client.close().await;
    report
}

fn paths(report: &survey::Report) -> Vec<&str> {
    report.visits.iter().map(|v| v.path.as_str()).collect()
}

async fn start() -> FakeGrid {
    FakeGrid::start(GridConfig {
        reusable_code: true,
        ..GridConfig::default()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn visits_fixed_paths_then_per_id_paths_and_saves_everything() {
    limited(async {
        let grid = start().await;
        grid.set_answer(
            "/api/alarms",
            200,
            json!([{"id": 7, "isRead": false}, {"id": 9}]),
        );
        grid.set_answer(
            "/api/onoffdevices",
            200,
            json!([{"id": 0, "name": "Towel rail"}]),
        );
        grid.set_answer(
            "/api/modes",
            200,
            json!([{"type": "AtHome", "state": "Inactive"}]),
        );
        let dir = temp_dir("walk");
        let report = walk(&grid, &dir, quick()).await;
        assert_eq!(report.outcome, Outcome::Finished);

        let visited = paths(&report);
        let pos = |p: &str| {
            visited
                .iter()
                .position(|v| *v == p)
                .unwrap_or_else(|| panic!("{p} not visited: {visited:?}"))
        };
        for p in DOCUMENTED.iter().chain(SPECULATIVE) {
            pos(p);
        }
        // The default fake has three rooms, 0 to 2.
        for p in [
            "/api/rooms/0",
            "/api/rooms/1",
            "/api/rooms/2",
            "/api/onoffdevices/0",
            "/api/alarms/7",
            "/api/alarms/9",
        ] {
            pos(p);
        }
        // Order: documented fixed, documented per id, speculative fixed, speculative per id.
        assert!(pos("/api/settings/temperature") < pos("/api/rooms/0"));
        assert!(pos("/api/rooms/2") < pos(SPECULATIVE[0]));
        assert!(pos(SPECULATIVE[SPECULATIVE.len() - 1]) < pos("/api/onoffdevices/0"));
        assert_eq!(
            report
                .visits
                .iter()
                .find(|v| v.path == "/api/rooms/1")
                .unwrap()
                .kind,
            Kind::Documented
        );
        assert_eq!(
            report
                .visits
                .iter()
                .find(|v| v.path == "/api/alarms/7")
                .unwrap()
                .kind,
            Kind::Speculative
        );
        // No path twice.
        let mut sorted = visited.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), visited.len());

        // The index lists every request in order, and each has its files.
        let index: Value =
            serde_json::from_slice(&std::fs::read(dir.join("index.json")).unwrap()).unwrap();
        let entries = index["requests"].as_array().unwrap();
        assert_eq!(entries.len(), report.visits.len());
        for (i, e) in entries.iter().enumerate() {
            assert_eq!(e["seq"], i + 1);
            assert_eq!(e["method"], "GET");
            assert_eq!(e["path"], visited[i]);
            for f in e["files"].as_array().unwrap() {
                assert!(dir.join(f.as_str().unwrap()).exists());
            }
        }
        // The rooms file: status, the parsed body, and the raw message exactly as received.
        let rooms = report
            .visits
            .iter()
            .find(|v| v.path == "/api/rooms")
            .unwrap();
        assert_eq!(rooms.status, Some(200));
        let meta: Value = serde_json::from_slice(
            &std::fs::read(dir.join(format!("{:03}-api-rooms.json", rooms.seq))).unwrap(),
        )
        .unwrap();
        assert_eq!(meta["status"], 200);
        assert_eq!(meta["method"], "GET");
        assert_eq!(meta["body"].as_array().unwrap().len(), 3);
        assert!(meta["elapsed_ms"].is_u64());
        let raw = std::fs::read(dir.join(format!("{:03}-api-rooms.raw", rooms.seq))).unwrap();
        assert_eq!(raw.len(), rooms.size);
        let envelope: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(envelope["data"]["data"]["content"], meta["body"]);
        assert_eq!(envelope["data"]["type"], "JsonWebResponse");

        // What the controller received: only GETs, never a body, exactly the visited paths.
        let seen = grid.requests();
        assert_eq!(
            seen.len(),
            report.visits.len(),
            "no hidden retries expected"
        );
        for (r, v) in seen.iter().zip(&report.visits) {
            assert_eq!(r.method, "GET");
            assert_eq!(r.content, None, "a body was sent to {}", r.uri);
            assert_eq!(r.uri, v.path);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    })
    .await;
}

#[tokio::test]
async fn an_error_or_a_malformed_answer_is_recorded_and_the_walk_goes_on() {
    limited(async {
        let grid = start().await;
        grid.set_answer(
            "/api/system/status",
            500,
            json!({"errorMessages": ["boom"]}),
        );
        grid.set_garbage_answer("/api/modes");
        let dir = temp_dir("errors");
        let report = walk(&grid, &dir, quick()).await;
        assert_eq!(report.outcome, Outcome::Finished);
        let by = |p: &str| report.visits.iter().find(|v| v.path == p).unwrap();
        assert_eq!(by("/api/system/status").status, Some(500));
        assert!(by("/api/system/status").body_is_json);
        assert_eq!(by("/api/system/status").error, None);
        // Not found / unsupported in the fake: a 4xx, recorded.
        assert_eq!(by("/api/alarms").status, Some(400));
        let modes = by("/api/modes");
        assert_eq!(modes.status, None);
        assert!(
            modes
                .error
                .as_deref()
                .unwrap()
                .starts_with("malformed answer")
        );
        // Things after the broken ones were still visited, also after the malformed answer.
        assert_eq!(by("/api/rooms").status, Some(200));
        assert!(
            report
                .visits
                .iter()
                .any(|v| v.path == "/api/settings/temperature")
        );
        assert!(report.visits.iter().any(|v| v.path == "/api/rooms/2"));
        // The malformed one is in the index and in its own file.
        let meta: Value = serde_json::from_slice(
            &std::fs::read(dir.join(format!("{:03}-api-modes.json", modes.seq))).unwrap(),
        )
        .unwrap();
        assert!(meta["error"].as_str().unwrap().contains("malformed"));
        std::fs::remove_dir_all(&dir).unwrap();
    })
    .await;
}

#[tokio::test]
async fn the_request_limit_is_respected() {
    limited(async {
        let grid = start().await;
        let dir = temp_dir("cap");
        let report = walk(
            &grid,
            &dir,
            Options {
                max_requests: 3,
                ..quick()
            },
        )
        .await;
        assert_eq!(report.visits.len(), 3);
        match report.outcome {
            Outcome::CapReached { unvisited } => {
                assert!(unvisited >= DOCUMENTED.len() - 3 + SPECULATIVE.len())
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(grid.requests().len(), 3);
        assert_eq!(paths(&report), &DOCUMENTED[..3]);
        std::fs::remove_dir_all(&dir).unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_lost_connection_stops_the_walk_and_says_how_far_it_got() {
    limited(async {
        let grid = start().await;
        grid.set_drop_answer("/api/alarms");
        let dir = temp_dir("lost");
        let report = walk(&grid, &dir, quick()).await;
        let Outcome::Stopped { why, unvisited } = &report.outcome else {
            panic!("{:?}", report.outcome);
        };
        assert!(!why.is_empty());
        assert!(*unvisited > 0);
        // The last visit is the one that failed; nothing after it was asked.
        let last = report.visits.last().unwrap();
        assert_eq!(last.path, "/api/alarms");
        assert_eq!(last.status, None);
        assert!(last.error.is_some());
        assert!(!paths(&report).contains(&"/api/onoffdevices"));
        let asked: Vec<String> = grid.requests().into_iter().map(|r| r.uri).collect();
        assert!(
            !asked.contains(&"/api/onoffdevices".to_owned()),
            "{asked:?}"
        );
        // One fresh tunnel was tried (the client's own retry) before giving up: two requests for it.
        assert_eq!(asked.iter().filter(|u| *u == "/api/alarms").count(), 2);
        // The index is complete up to there.
        let index: Value =
            serde_json::from_slice(&std::fs::read(dir.join("index.json")).unwrap()).unwrap();
        assert_eq!(
            index["requests"].as_array().unwrap().len(),
            report.visits.len()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    })
    .await;
}

#[tokio::test]
async fn extra_paths_and_only_extra() {
    limited(async {
        let grid = start().await;
        grid.set_answer("/api/extra/thing", 200, json!({"a": 1}));
        let dir = temp_dir("extra");
        let report = walk(
            &grid,
            &dir,
            Options {
                only_extra: true,
                extra_paths: vec!["/api/extra/thing".into(), "/api/rooms/1".into()],
                ..quick()
            },
        )
        .await;
        assert_eq!(paths(&report), ["/api/extra/thing", "/api/rooms/1"]);
        assert!(report.visits.iter().all(|v| v.kind == Kind::Extra));
        assert_eq!(report.outcome, Outcome::Finished);
        std::fs::remove_dir_all(&dir).unwrap();

        // Extras after the built-in plan; a path the plan has already visited is not asked twice.
        let dir = temp_dir("extra2");
        let report = walk(
            &grid,
            &dir,
            Options {
                extra_paths: vec!["/api/extra/thing".into(), "/api/rooms".into()],
                ..quick()
            },
        )
        .await;
        assert_eq!(report.visits.last().unwrap().path, "/api/extra/thing");
        assert_eq!(
            report
                .visits
                .iter()
                .filter(|v| v.path == "/api/rooms")
                .count(),
            1
        );
        std::fs::remove_dir_all(&dir).unwrap();

        // A bad extra path never gets as far as the network.
        let bad = Options {
            extra_paths: vec!["/api/rooms?x=1".into()],
            ..quick()
        };
        assert!(Walk::new(client(&grid, true).await, temp_dir("bad"), bad).is_err());
    })
    .await;
}

#[tokio::test]
async fn a_client_that_can_write_is_refused() {
    limited(async {
        let grid = start().await;
        let writable = client(&grid, false).await;
        let err = Walk::new(writable, temp_dir("rw"), quick()).err().unwrap();
        assert!(err.contains("read-only"), "{err}");
        assert!(grid.requests().is_empty());
    })
    .await;
}

#[tokio::test]
async fn the_terminal_shows_no_values() {
    limited(async {
        let grid = start().await;
        let mut rooms = danfoss_link::testing::rooms_fixture();
        rooms[0]["name"] = json!("Wifi-Of-The-Smiths");
        rooms[0]["ambientTemperature"] = json!(23.456789);
        grid.set_rooms(rooms);
        grid.set_answer(
            "/api/system/info",
            200,
            json!({"name": "Smith House", "serialNo": "SN-8675309", "wifi": {"ssid": "SecretNet", "lat": 59.912345}}),
        );
        grid.set_answer("/api/alarms", 200, json!([{"id": 4, "node": "FT-016|Towel rail"}]));
        let dir = temp_dir("values");
        let mut shown = Vec::new();
        let walk = Walk::new(client(&grid, true).await, dir.clone(), quick()).unwrap();
        let (report, client) = walk
            .run(|v| shown.push(format!("{} {:?} {} {}", v.path, v.status, v.size, v.shape)))
            .await;
        client.close().await;
        let shown = shown.join("\n");
        for secret in [
            "Smith", "Wifi-Of", "23.45", "456789", "8675309", "SN-", "SecretNet", "59.91", "FT-016",
            "Towel", "Living room",
        ] {
            assert!(!shown.contains(secret), "{secret} appears in what is printed:\n{shown}");
            for v in &report.visits {
                assert!(!v.shape.contains(secret));
            }
        }
        assert!(shown.contains("serialNo: string"), "{shown}");
        // ... while the files do hold them.
        let info = std::fs::read_to_string(dir.join("001-api-system-info.json")).unwrap();
        assert!(info.contains("SecretNet"));
        std::fs::remove_dir_all(&dir).unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_large_answer_in_one_frame_comes_through_whole() {
    limited(async {
        let grid = start().await;
        // About 60 kB of JSON: in one frame (the limit is 65535), but many TLS records and reads.
        let big: Vec<Value> = (0..540)
            .map(|i| json!({"id": i, "text": "x".repeat(90)}))
            .collect();
        grid.set_answer("/api/modes", 200, Value::Array(big));
        let dir = temp_dir("big");
        let report = walk(
            &grid,
            &dir,
            Options {
                only_extra: true,
                extra_paths: vec!["/api/modes".into()],
                ..quick()
            },
        )
        .await;
        let v = &report.visits[0];
        assert_eq!(v.status, Some(200), "{:?}", v.error);
        assert!(v.size > 55_000 && v.size < 65_535, "{}", v.size);
        let raw = std::fs::read(dir.join("001-api-modes.raw")).unwrap();
        assert_eq!(raw.len(), v.size);
        let envelope: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(
            envelope["data"]["data"]["content"]
                .as_array()
                .unwrap()
                .len(),
            540
        );
        assert!(v.shape.starts_with("[540 x"), "{}", v.shape);
        std::fs::remove_dir_all(&dir).unwrap();
    })
    .await;
}

#[test]
fn the_directory_is_protected() {
    let dir = temp_dir("dir");
    // Empty directory: fine. A foreign file: fine, and never deleted.
    survey::prepare_dir(&dir, false).unwrap();
    std::fs::write(dir.join("notes.txt"), "keep me").unwrap();
    survey::prepare_dir(&dir, false).unwrap();
    // With survey files: refused, and nothing is touched.
    std::fs::write(dir.join("001-api-rooms.json"), "{}").unwrap();
    std::fs::write(dir.join("001-api-rooms.raw"), "{}").unwrap();
    std::fs::write(dir.join("index.json"), "{}").unwrap();
    let err = survey::prepare_dir(&dir, false).unwrap_err();
    assert!(err.contains("--overwrite"), "{err}");
    assert!(dir.join("001-api-rooms.raw").exists());
    // --overwrite removes exactly the survey files.
    survey::prepare_dir(&dir, true).unwrap();
    assert!(!dir.join("001-api-rooms.json").exists());
    assert!(!dir.join("index.json").exists());
    assert_eq!(
        std::fs::read_to_string(dir.join("notes.txt")).unwrap(),
        "keep me"
    );
    // A directory that does not exist yet is created.
    let new = dir.join("a").join("b");
    survey::prepare_dir(&new, false).unwrap();
    assert!(new.is_dir());
    std::fs::remove_dir_all(&dir).unwrap();
}
