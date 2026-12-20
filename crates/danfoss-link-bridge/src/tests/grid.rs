//! The real client against the stand-in relay and controller of `danfoss-link` (`FakeGrid`) on
//! 127.0.0.1, in real time.

use std::sync::atomic::{AtomicU32, Ordering};

use danfoss_link::pairing::{PairingOptions, pair};
use danfoss_link::testing::{FakeGrid, GridConfig, House};
use danfoss_link::{ClientOptions, Credentials, RelayOptions, Timeouts};

use super::bridge::{ClientSource, WriteOutcome};
use super::ids::RoomIds;
use super::*;

pub(crate) const PAIRING_CODE: &str = "0012-3456-7890";

pub(crate) async fn limited<T>(body: impl Future<Output = T>) -> T {
    tokio::time::timeout(secs(120), body)
        .await
        .expect("the test took more than 120 seconds: something hangs")
}

pub(crate) fn relay_for(grid: &FakeGrid) -> RelayOptions {
    RelayOptions {
        addrs: vec![grid.relay_addr()],
        timeouts: Timeouts {
            connect: secs(5),
            tls_handshake: secs(10),
            control_reply: secs(5),
            routing_step: secs(5),
            request: secs(10),
            ping_reply: secs(2),
        },
        ..RelayOptions::default()
    }
}

pub(crate) async fn paired(grid: &FakeGrid) -> Credentials {
    pair(
        PAIRING_CODE,
        "Test App",
        &PairingOptions {
            relay: relay_for(grid),
        },
    )
    .await
    .expect("pairing against the fake")
}

/// Short waits, so that a test sees several polls and retries in a few seconds.
fn quick() -> Timing {
    Timing {
        poll: Duration::from_millis(400),
        retry_first: Duration::from_millis(100),
        retry_max: Duration::from_millis(400),
        peer_retry_max: Duration::from_millis(400),
        jitter: 0.0,
        write_gap: secs(60),
        max_command_age: secs(300),
        readback: Duration::from_millis(100),
        peer_warn_after: secs(600),
    }
}

/// The waits of the tests that count connection attempts.
fn counted() -> Timing {
    Timing {
        poll: Duration::from_millis(100),
        retry_first: Duration::from_millis(400),
        retry_max: Duration::from_millis(1600),
        peer_retry_max: Duration::from_millis(1600),
        jitter: 0.0,
        ..Timing::new(secs(60))
    }
}

/// The stand-in controller (its three default rooms, or another house), a paired bridge and,
/// when asked for, its MQTT side on a fake broker.
struct World {
    grid: FakeGrid,
    broker: FakeBroker,
    bridge: Bridge,
    /// Control connections that pairing made (before the bridge's own).
    paired_connections: u32,
    log: Log,
    /// What the stand-in relay and controller say about themselves.
    grid_lines: Arc<Mutex<Vec<String>>>,
    serving: Option<Serving>,
    _guard: tracing::subscriber::DefaultGuard,
}

struct Build {
    read_only: bool,
    mqtt: bool,
    /// How long the client trusts an idle tunnel (the default if `None`); a short one makes
    /// every poll open a tunnel, which is where the controller's key and its place on the relay
    /// are looked at.
    idle: Option<Duration>,
    /// The synthetic surveyed house instead of the three default rooms.
    surveyed: bool,
}

impl World {
    async fn new(read_only: bool, mqtt: bool, idle: Option<Duration>) -> Self {
        Self::build(Build {
            read_only,
            mqtt,
            idle,
            surveyed: false,
        })
        .await
    }

    async fn build(how: Build) -> Self {
        let (log, guard) = capture();
        let grid_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = grid_lines.clone();
        let grid = FakeGrid::start(GridConfig {
            log: Some(Arc::new(move |l: &str| {
                sink.lock().unwrap().push(l.to_owned());
            })),
            ..GridConfig::default()
        })
        .await
        .unwrap();
        if how.surveyed {
            grid.seed_from_survey(&House::survey_dir()).unwrap();
        }
        let credentials = paired(&grid).await;
        let mut options = ClientOptions {
            relay: relay_for(&grid),
            read_only: how.read_only,
            ..ClientOptions::default()
        };
        if let Some(idle) = how.idle {
            options.tunnel_idle_limit = idle;
        }
        let paired_connections = grid.stats().control_connections;
        let timing = quick();
        let poll = timing.poll;
        let bridge = Bridge::start(
            Box::new(ClientSource::new(credentials, options)),
            Config {
                read_only: how.read_only,
                timing,
            },
        );
        let broker = FakeBroker::new();
        let serving = how
            .mqtt
            .then(|| Serving::start(&bridge, test_settings(how.read_only, poll), &broker));
        Self {
            grid,
            broker,
            bridge,
            paired_connections,
            log,
            grid_lines,
            serving,
            _guard: guard,
        }
    }

    async fn eventually(&self, what: &str, condition: impl Fn(&Self) -> bool) {
        for _ in 0..600 {
            if condition(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("never: {what}");
    }

    fn retained(&self, topic: &str) -> Option<String> {
        retained_text(&self.broker, topic)
    }

    fn patches(&self) -> Vec<danfoss_link::testing::SeenRequest> {
        self.grid
            .requests()
            .into_iter()
            .filter(|r| r.method == "PATCH")
            .collect()
    }

    async fn shut_down(mut self) {
        match self.serving.take() {
            Some(serving) => serving.stop().await.expect("a clean stop"),
            None => self.bridge.shutdown().await,
        }
    }
}

#[tokio::test]
async fn the_controller_off_the_relay_and_back_with_the_real_client() {
    limited(async {
        let world = World::new(true, false, Some(Duration::from_millis(100))).await;
        world
            .eventually("a first poll", |w| w.bridge.snapshot().rooms.len() == 3)
            .await;
        world.grid.set(|s| s.peer_not_available = true);
        world
            .eventually("the outage is seen", |w| {
                w.bridge.snapshot().failing.is_some()
            })
            .await;
        assert_eq!(world.bridge.snapshot().rooms.len(), 3, "values are kept");
        // The client logs a warning for every failed place_call; the bridge does not.
        assert_eq!(
            world.log.lines(&["WARN", "floor heating"]),
            Vec::<String>::new()
        );
        world.grid.set(|s| s.peer_not_available = false);
        world
            .eventually("it is back", |w| w.bridge.snapshot().failing.is_none())
            .await;
        assert_eq!(world.log.count(&["the controller answers again"]), 1);
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn another_key_stops_the_bridge_with_the_real_client() {
    limited(async {
        let world = World::new(true, false, Some(Duration::from_millis(100))).await;
        world
            .eventually("a first poll", |w| w.bridge.snapshot().rooms.len() == 3)
            .await;
        world.grid.set(|s| s.controller_other_key = true);
        world
            .eventually("it stops", |w| w.bridge.snapshot().halted.is_some())
            .await;
        assert_eq!(world.log.count(&["ERROR", "STOPPED"]), 1);
        let tunnels = world.grid.stats().tunnels;
        world.grid.set(|s| s.controller_other_key = false);
        tokio::time::sleep(secs(2)).await;
        assert_eq!(world.grid.stats().tunnels, tunnels, "not tried again");
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_reconnect_to_the_broker_does_not_open_another_connection_to_the_controller() {
    limited(async {
        let world = World::new(false, true, None).await;
        world
            .eventually("polling and online", |w| {
                w.grid.requests().len() >= 3 && w.retained(STATUS).as_deref() == Some("online")
            })
            .await;
        let before = world.grid.stats();
        assert_eq!(before.control_connections, world.paired_connections + 1);
        let connects = world.broker.connects().len();
        world.broker.drop_connection();
        world
            .eventually("the broker connection is back", |w| {
                w.broker.connects().len() > connects
                    && w.retained(STATUS).as_deref() == Some("online")
            })
            .await;
        let polls = world.grid.requests().len();
        world
            .eventually("polling after it", |w| w.grid.requests().len() >= polls + 3)
            .await;
        let after = world.grid.stats();
        assert_eq!(after.control_connections, before.control_connections);
        assert!(after.tunnels <= before.tunnels + 1, "{before:?} {after:?}");
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn a_command_reaches_the_stand_in_controller_once_and_the_read_back_is_published() {
    limited(async {
        let world = World::new(false, true, None).await;
        world
            .eventually("published", |w| {
                w.retained("danfoss/living_room/target").is_some()
            })
            .await;
        assert_eq!(
            world.retained("danfoss/living_room/target").as_deref(),
            Some("21")
        );
        world
            .broker
            .publish(Publish::text("danfoss/living_room/set", "22.5"));
        world
            .eventually("the read-back", |w| {
                w.retained("danfoss/living_room/target").as_deref() == Some("22.5")
            })
            .await;
        let patches = world.patches();
        assert_eq!(patches.len(), 1, "{patches:?}");
        assert_eq!(patches[0].uri, "/api/rooms/0");
        assert_eq!(
            patches[0].content,
            Some(json!({"id": 0, "setpoint": {"temperature": 22.5}}))
        );
        assert!(discovered(&world.broker, "climate", "danfoss_living_room").is_some());
        assert!(
            world.retained("danfoss/hall/current").is_none(),
            "no reading, none published"
        );
        world.shut_down().await;
    })
    .await;
}

#[tokio::test]
async fn every_room_of_the_surveyed_house_gets_its_topics_and_a_command_reaches_the_right_room() {
    limited(async {
        let world = World::build(Build {
            read_only: false,
            mqtt: true,
            idle: None,
            surveyed: true,
        })
        .await;
        let (_, rooms) = House::from_survey(&House::survey_dir()).unwrap();
        let rooms: Vec<(i64, RoomIds)> = rooms
            .iter()
            .map(|r| {
                let id = r["id"].as_i64().unwrap();
                (id, Naming::default().room(r["name"].as_str().unwrap()))
            })
            .collect();
        assert_eq!(rooms.len(), 10);
        world
            .eventually("every room declared", |w| {
                rooms.iter().all(|(_, ids)| {
                    w.retained(&ids.available_topic()).is_some()
                        && discovered(&w.broker, "climate", &ids.object_id()).is_some()
                })
            })
            .await;
        for (_, ids) in &rooms {
            let slug = &ids.slug;
            let config = discovered(&world.broker, "climate", &format!("danfoss_{slug}")).unwrap();
            assert_eq!(config["unique_id"], format!("danfoss_link_{slug}"));
            assert_eq!(
                config["temperature_command_topic"],
                format!("danfoss/{slug}/set")
            );
            assert!(
                world.retained(&format!("danfoss/{slug}/target")).is_some(),
                "{slug}"
            );
        }
        let (id, last) = rooms.iter().max_by_key(|(id, _)| *id).unwrap();
        world.broker.publish(Publish::text(last.set_topic(), "21"));
        world
            .eventually("the read-back", |w| {
                w.retained(&last.target_topic()).as_deref() == Some("21")
            })
            .await;
        let patches = world.patches();
        assert_eq!(patches.len(), 1, "{patches:?}");
        assert_eq!(patches[0].uri, format!("/api/rooms/{id}"));
        world.shut_down().await;
    })
    .await;
}

/// A read-only bridge cannot make the real client write, whatever it is asked: the client
/// refuses, and the stand-in sees only reads.
#[tokio::test]
async fn a_read_only_bridge_cannot_write_through_the_real_client() {
    limited(async {
        let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
        let credentials = paired(&grid).await;
        let options = bridge::client_options(true, Some(relay_for(&grid)));
        assert!(options.read_only);
        let mut source = ClientSource::new(credentials.clone(), options);
        let refused = Source::set_setpoint(&mut source, 0, 22.0).await;
        assert!(
            matches!(refused, Err(danfoss_link::Error::ReadOnly)),
            "{refused:?}"
        );
        assert_eq!(Source::rooms(&mut source).await.unwrap().len(), 3);
        Source::close(&mut source).await;
        // And through the whole bridge.
        let bridge = Bridge::with_credentials(
            credentials,
            Some(relay_for(&grid)),
            Config {
                read_only: true,
                timing: Timing {
                    poll: Duration::from_millis(200),
                    ..Timing::new(secs(60))
                },
            },
        );
        assert!(bridge.read_only());
        bridge.write(0, 25.0);
        bridge.write(1, 5.0);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(grid.requests().iter().all(|r| r.method == "GET"));
        let report = bridge
            .snapshot()
            .write
            .clone()
            .expect("a refusal is reported");
        assert!(
            matches!(report.outcome, WriteOutcome::Failed(_)),
            "{report:?}"
        );
        bridge.shutdown().await;
    })
    .await;
}

/// A relay that accepts the connection and then fails every time (here: sends `bye` at the
/// whitelist): the bridge does not come back at once.
#[tokio::test]
async fn a_relay_that_accepts_and_fails_is_not_hammered() {
    limited(async {
        let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
        let credentials = paired(&grid).await;
        let before = grid.stats().control_connections;
        grid.set(|s| s.relay_refuses = true);
        let bridge = Bridge::with_credentials(
            credentials,
            Some(relay_for(&grid)),
            Config {
                read_only: true,
                timing: counted(),
            },
        );
        tokio::time::sleep(Duration::from_millis(3000)).await;
        let attempts = grid.stats().control_connections - before;
        // At 0, 0.4, 1.2, 2.8 seconds (each failure also takes some milliseconds).
        assert!(
            (3..=5).contains(&attempts),
            "{attempts} attempts in 3 seconds"
        );
        bridge.shutdown().await;
    })
    .await;
}

/// The same with a relay address that accepts a TCP connection and closes it at once.
#[tokio::test]
async fn an_address_that_accepts_and_hangs_up_is_not_hammered() {
    limited(async {
        let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
        let credentials = paired(&grid).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicU32::new(0));
        let counter = accepted.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    return;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                drop(socket);
            }
        });
        let mut relay = relay_for(&grid);
        relay.addrs = vec![addr];
        let bridge = Bridge::with_credentials(
            credentials,
            Some(relay),
            Config {
                read_only: true,
                timing: counted(),
            },
        );
        tokio::time::sleep(Duration::from_millis(3000)).await;
        let attempts = accepted.load(Ordering::SeqCst);
        assert!(
            (3..=5).contains(&attempts),
            "{attempts} attempts in 3 seconds"
        );
        bridge.shutdown().await;
        task.abort();
    })
    .await;
}

#[tokio::test]
async fn shutting_down_says_goodbye_to_the_relay() {
    limited(async {
        let world = World::new(true, false, None).await;
        world
            .eventually("a first poll", |w| w.bridge.snapshot().rooms.len() == 3)
            .await;
        let goodbyes = |w: &World| {
            w.grid_lines
                .lock()
                .unwrap()
                .iter()
                .filter(|l| l.contains("connection ended: the other side said goodbye"))
                .count()
        };
        let before = goodbyes(&world);
        world.bridge.shutdown().await;
        world
            .eventually("the goodbye", |w| goodbyes(w) > before)
            .await;
        world.shut_down().await;
    })
    .await;
}

/// The program as `run` starts it, from its settings and a credentials file, until it is
/// stopped: online with its entities, then a goodbye to the relay and `offline`.
#[tokio::test]
async fn the_program_runs_from_its_settings_and_stops_cleanly() {
    limited(async {
        let (_log, _guard) = capture();
        let grid_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = grid_lines.clone();
        let grid = FakeGrid::start(GridConfig {
            log: Some(Arc::new(move |l: &str| {
                sink.lock().unwrap().push(l.to_owned());
            })),
            ..GridConfig::default()
        })
        .await
        .unwrap();
        let credentials = paired(&grid).await;
        let broker = FakeBroker::new();
        let settings = RunSettings {
            relay: Some(vec![grid.relay_addr()]),
            ..test_settings(false, secs(20))
        };
        let (stop, stopped) = oneshot::channel::<()>();
        let connector = broker.connector();
        let relay = relay_for(&grid);
        let run = tokio::spawn(async move {
            app::run_until(settings, credentials, Some(relay), connector, async {
                let _ = stopped.await;
            })
            .await
        });
        for _ in 0..600 {
            if retained_text(&broker, "danfoss/living_room/target").is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            retained_text(&broker, "danfoss/living_room/target").is_some(),
            "the rooms are published"
        );
        assert_eq!(retained_text(&broker, STATUS).as_deref(), Some("online"));
        drop(stop);
        run.await.unwrap().expect("a clean stop");
        assert_eq!(retained_text(&broker, STATUS).as_deref(), Some("offline"));
        assert_eq!(
            broker.clean_disconnects(),
            2,
            "the check's connection and the bridge's"
        );
        assert!(
            grid_lines
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("connection ended: the other side said goodbye")),
            "the tunnel is closed with a goodbye"
        );
        assert!(grid.requests().iter().all(|r| r.method == "GET"));
    })
    .await;
}
