//! End to end against the in-process fake relay, router and controller (`danfoss_link::testing`).
//!
//! Nothing here leaves 127.0.0.1. Every test has a time limit, so a bug shows up as a failure and
//! not as a hang.

use danfoss_link::pairing::{PairingError, PairingOptions, pair};
use danfoss_link::testing::{FakeGrid, GridConfig};
use danfoss_link::{Client, ClientOptions, Credentials, Error, RelayOptions, Timeouts};
use serde_json::json;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CODE: &str = "0012-3456-7890";

/// Run a test body with a 60 second limit.
async fn limited<T>(body: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), body)
        .await
        .expect("the test took more than 60 seconds: something hangs")
}

fn quick() -> Timeouts {
    Timeouts {
        connect: Duration::from_secs(5),
        tls_handshake: Duration::from_secs(10),
        control_reply: Duration::from_secs(5),
        routing_step: Duration::from_secs(5),
        request: Duration::from_secs(10),
        ping_reply: Duration::from_secs(2),
    }
}

fn relay_for(grid: &FakeGrid) -> RelayOptions {
    RelayOptions {
        addrs: vec![grid.relay_addr()],
        timeouts: quick(),
        ..RelayOptions::default()
    }
}

fn client_options(grid: &FakeGrid) -> ClientOptions {
    ClientOptions {
        relay: relay_for(grid),
        ..ClientOptions::default()
    }
}

async fn start() -> FakeGrid {
    FakeGrid::start(GridConfig::default()).await.unwrap()
}

async fn pair_with(grid: &FakeGrid, code: &str) -> Result<Credentials, PairingError> {
    pair(
        code,
        "Test App",
        &PairingOptions {
            relay: relay_for(grid),
        },
    )
    .await
}

async fn paired(grid: &FakeGrid) -> Credentials {
    pair_with(grid, CODE)
        .await
        .expect("pairing with the right code works")
}

async fn connected(grid: &FakeGrid) -> Client {
    let creds = paired(grid).await;
    Client::connect(creds, client_options(grid))
        .await
        .expect("connect")
}

// ------------------------------------------------------------------------------- the good path

#[tokio::test]
async fn pair_then_list_rooms_set_a_setpoint_and_read_it_back() {
    limited(async {
        let grid = start().await;
        let creds = paired(&grid).await;

        // What pairing kept: the controller's key and peer ID, and the controller kept us.
        assert_eq!(creds.controller_spki(), grid.controller_spki());
        assert_eq!(creds.controller_peer_id(), grid.controller_peer_id());
        let clients = grid.paired_clients();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].peer_id, creds.identity().peer_id());
        assert_eq!(clients[0].name.as_deref(), Some("Test App"));
        assert_eq!(
            grid.stats().last_whitelist,
            vec![creds.controller_peer_id().to_string()]
        );

        // The credentials survive a trip through a file.
        let dir = std::env::temp_dir().join(format!("danfoss-grid-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cc.json");
        creds.save(&path).unwrap();
        let creds = Credentials::load(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        let mut client = Client::connect(creds, client_options(&grid)).await.unwrap();
        let rooms = client.rooms().await.unwrap();
        assert_eq!(rooms.len(), 3);
        assert_eq!(rooms[0].name, "Living room");
        assert_eq!(rooms[0].setpoint_temperature(), Some(21.0));
        assert_eq!(rooms[0].ambient_temperature, Some(20.6));
        assert_eq!(rooms[0].min_setpoint, Some(5.0));
        assert_eq!(rooms[0].max_setpoint, Some(28.0));
        assert_eq!(
            rooms[0].regulation.as_ref().unwrap().kind.as_deref(),
            Some("Schedule")
        );
        assert_eq!(rooms[0].regulation_state.as_deref(), Some("Heating"));
        assert_eq!(rooms[0].zone.as_deref(), Some("Living"));
        assert!(
            rooms[0].raw.get("schedule").is_none(),
            "the list has no schedules"
        );
        // A room without a reading, and a field this crate does not know.
        assert_eq!(rooms[2].ambient_temperature, None);
        assert_eq!(
            rooms[2].raw["newFieldFromAFutureFirmware"]["anything"],
            json!([1, 2, 3])
        );

        client.set_room_setpoint(0, 22.5).await.unwrap();
        let rooms = client.rooms().await.unwrap();
        assert_eq!(rooms[0].setpoint_temperature(), Some(22.5));
        assert_eq!(
            rooms[1].setpoint_temperature(),
            Some(24.0),
            "other rooms are untouched"
        );

        // Exactly what was sent.
        let patch = grid
            .requests()
            .into_iter()
            .find(|r| r.method == "PATCH")
            .unwrap();
        assert_eq!(patch.uri, "/api/rooms/0");
        assert_eq!(
            patch.content,
            Some(json!({"id": 0, "setpoint": {"temperature": 22.5}}))
        );
        // One tunnel served all of it.
        assert_eq!(client.tunnels_opened(), 1);
        assert_eq!(
            grid.stats().tunnels,
            1 + 1,
            "one for pairing, one for the client"
        );
        client.close().await;
    })
    .await;
}

#[tokio::test]
async fn generic_request_gives_status_and_json() {
    limited(async {
        let grid = start().await;
        let mut client = connected(&grid).await;
        let (status, body) = client.request("GET", "/api/rooms/1", None).await.unwrap();
        assert_eq!(status, 200);
        assert_eq!(body["name"], "Bathroom");
        let err = client
            .request("GET", "/api/rooms/99", None)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, Error::Request { status: 404, uri, .. } if uri == "/api/rooms/99"),
            "{err}"
        );
        assert_eq!(err.to_string(), "GET /api/rooms/99 failed with status 404");
    })
    .await;
}

// ------------------------------------------------------------------------------------- pairing

#[tokio::test]
async fn wrong_code_is_reported_whichever_way_the_controller_rejects_it() {
    limited(async {
        for close_first in [false, true] {
            let grid = start().await;
            grid.set(|s| s.pace_close_on_bad_proof = close_first);
            let err = pair_with(&grid, "0012-3456-7899").await.unwrap_err();
            assert!(matches!(err, PairingError::WrongCode(_)), "{err}");
            assert!(grid.paired_clients().is_empty(), "nothing was stored");
            // (The controller notes the failure a moment after the client has given up.)
            for _ in 0..50 {
                if grid.stats().pairings_failed == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(grid.stats().pairings_failed, 1);
            // A real code is used up by the failed attempt ; with the
            // code shown again the right one works.
            let err = pair_with(&grid, CODE).await.unwrap_err();
            assert!(matches!(err, PairingError::CodeExpired(_)), "{err}");
            grid.reopen_code();
            paired(&grid).await;
        }
    })
    .await;
}

#[tokio::test]
async fn any_attempt_that_placed_the_pairing_call_uses_the_code_up() {
    limited(async {
        // The first attempt fails after the call was placed (the router never lets it through);
        // the second then gets PEER_NOT_AVAILABLE.
        let grid = start().await;
        grid.set(|s| s.router_error = Some(4));
        let err = pair_with(&grid, CODE).await.unwrap_err();
        assert!(matches!(err, PairingError::CodeExpired(_)), "{err}");
        grid.set(|s| s.router_error = None);
        assert_eq!(grid.stats().pairing_calls, 1);
        let err = pair_with(&grid, CODE).await.unwrap_err();
        assert!(matches!(err, PairingError::CodeExpired(_)), "{err}");
        assert_eq!(
            grid.stats().pairing_calls,
            2,
            "the relay was asked, and said no"
        );
        // A reusable code survives any number of attempts.
        let grid = FakeGrid::start(GridConfig {
            reusable_code: true,
            ..GridConfig::default()
        })
        .await
        .unwrap();
        grid.set(|s| s.pace_wrong_proof = true);
        pair_with(&grid, CODE).await.unwrap_err();
        grid.set(|s| s.pace_wrong_proof = false);
        paired(&grid).await;
        paired(&grid).await;
    })
    .await;
}

#[tokio::test]
async fn expired_or_unknown_code() {
    limited(async {
        let grid = start().await;
        grid.set(|s| s.pairing_code_expired = true);
        let err = pair_with(&grid, CODE).await.unwrap_err();
        assert!(matches!(err, PairingError::CodeExpired(_)), "{err}");
        // A mistyped first part is the same to the relay.
        grid.set(|s| s.pairing_code_expired = false);
        let err = pair_with(&grid, "0099-3456-7890").await.unwrap_err();
        assert!(matches!(err, PairingError::CodeExpired(_)), "{err}");
        // A code is single use: after a good pairing it is gone.
        paired(&grid).await;
        let err = pair_with(&grid, CODE).await.unwrap_err();
        assert!(matches!(err, PairingError::CodeExpired(_)), "{err}");
        // The router saying "nobody picked up" (routing error 4) is the same.
        grid.reopen_code();
        grid.set(|s| s.router_error = Some(4));
        let err = pair_with(&grid, CODE).await.unwrap_err();
        assert!(matches!(err, PairingError::CodeExpired(_)), "{err}");
    })
    .await;
}

#[tokio::test]
async fn lan_and_nonsense_codes_are_refused_without_touching_the_network() {
    limited(async {
        // An address nothing listens on: any connection attempt would be an error of another kind.
        let options = PairingOptions {
            relay: RelayOptions {
                addrs: vec!["127.0.0.1:1".parse().unwrap()],
                ..RelayOptions::default()
            },
        };
        let err = pair("0000-1234-5678", "x", &options).await.unwrap_err();
        assert!(matches!(err, PairingError::LanPairingNotSupported), "{err}");
        let err = pair("12-34", "x", &options).await.unwrap_err();
        assert!(matches!(err, PairingError::InvalidCode), "{err}");
    })
    .await;
}

#[tokio::test]
async fn a_misbehaving_controller_during_pairing_gives_typed_errors() {
    limited(async {
        let grid = start().await;
        grid.set(|s| s.pace_wrong_proof = true);
        let err = pair_with(&grid, CODE).await.unwrap_err();
        assert!(matches!(err, PairingError::WrongCode(_)), "{err}");
        assert!(grid.paired_clients().is_empty());

        // (Every attempt uses the code up, so it is shown again each time.)
        grid.reopen_code();
        grid.set(|s| {
            s.pace_wrong_proof = false;
            s.pace_off_curve_point = true;
        });
        let err = pair_with(&grid, CODE).await.unwrap_err();
        assert!(
            matches!(&err, PairingError::Protocol(t) if t.contains("not on the curve")),
            "{err}"
        );

        // Slow: the controller waits longer than the step limit.
        grid.reopen_code();
        grid.set(|s| {
            s.pace_off_curve_point = false;
            s.controller_delay = Duration::from_secs(3);
        });
        let mut relay = relay_for(&grid);
        relay.timeouts.request = Duration::from_millis(500);
        let err = pair(CODE, "x", &PairingOptions { relay })
            .await
            .unwrap_err();
        assert!(matches!(err, PairingError::Timeout(_)), "{err}");

        // The router never lets us through.
        grid.reopen_code();
        grid.set(|s| {
            s.controller_delay = Duration::ZERO;
            s.router_never_go_ahead = true;
        });
        let mut relay = relay_for(&grid);
        relay.timeouts.routing_step = Duration::from_millis(400);
        let err = pair(CODE, "x", &PairingOptions { relay })
            .await
            .unwrap_err();
        assert!(
            matches!(err, PairingError::Connection(Error::Timeout(_))),
            "{err}"
        );
    })
    .await;
}

// --------------------------------------------------------------------------- the relay's side

#[tokio::test]
async fn relay_problems_have_their_own_errors() {
    limited(async {
        let grid = start().await;
        let creds = paired(&grid).await;

        // Nobody listens: unreachable.
        let free = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let mut options = client_options(&grid);
        options.relay.addrs = vec![free];
        let err = Client::connect(creds.clone(), options).await.err().unwrap();
        assert!(matches!(err, Error::RelayUnreachable(_)), "{err}");

        // The first address is dead, the second works: the dead one is skipped.
        let mut options = client_options(&grid);
        options.relay.addrs = vec![free, grid.relay_addr()];
        Client::connect(creds.clone(), options)
            .await
            .expect("falls through to the second");

        // The relay ends the session.
        grid.set(|s| s.relay_refuses = true);
        let err = Client::connect(creds.clone(), client_options(&grid))
            .await
            .err()
            .unwrap();
        assert!(
            matches!(&err, Error::RelayRefused(t) if t.contains("denied")),
            "{err}"
        );
        grid.set(|s| s.relay_refuses = false);

        // The relay is slow.
        grid.set(|s| s.relay_delay = Duration::from_secs(2));
        let mut options = client_options(&grid);
        options.relay.timeouts.control_reply = Duration::from_millis(300);
        let err = Client::connect(creds.clone(), options).await.err().unwrap();
        assert!(
            matches!(err, Error::RelayUnreachable(_) | Error::Timeout(_)),
            "{err}"
        );
        grid.set(|s| s.relay_delay = Duration::ZERO);

        // The router refuses, never lets us through, holds forever, or is slow.
        grid.set(|s| s.router_error = Some(3));
        let err = Client::connect(creds.clone(), client_options(&grid))
            .await
            .err()
            .unwrap();
        assert!(matches!(err, Error::Routing { code: Some(3), .. }), "{err}");
        grid.set(|s| {
            s.router_error = None;
            s.router_never_go_ahead = true;
        });
        let mut options = client_options(&grid);
        options.relay.timeouts.routing_step = Duration::from_millis(300);
        let err = Client::connect(creds.clone(), options).await.err().unwrap();
        assert!(matches!(err, Error::Timeout(_)), "{err}");
        grid.set(|s| {
            s.router_never_go_ahead = false;
            s.router_holds_forever = true;
        });
        let err = Client::connect(creds.clone(), client_options(&grid))
            .await
            .err()
            .unwrap();
        assert!(matches!(err, Error::Tunnel(_)), "{err}");
    })
    .await;
}

#[tokio::test]
async fn the_relay_is_answered_when_it_pings_and_our_ping_is_optional() {
    limited(async {
        let grid = start().await;
        let creds = paired(&grid).await;
        grid.set(|s| s.relay_pings = true);
        let mut client = Client::connect(creds.clone(), client_options(&grid))
            .await
            .unwrap();
        // The ping is answered by the control task even though nobody is asking for anything.
        for _ in 0..50 {
            if grid.stats().ping_replies == [77] {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(grid.stats().ping_replies, [77]);
        assert!(
            grid.stats().client_pings.is_empty(),
            "by default we send no ping"
        );
        client.rooms().await.unwrap();

        // With the option, we ping by ourselves, and the relay's answers are consumed.
        let mut options = client_options(&grid);
        options.relay.client_ping = Some(Duration::from_millis(100));
        let mut client2 = Client::connect(creds, options).await.unwrap();
        // Wait for the pings (up to 20 s) instead of for a fixed time: on a loaded machine the
        // 100 ms rhythm can stretch a lot.
        for _ in 0..400 {
            if grid.stats().client_pings.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            grid.stats().client_pings.len() >= 2,
            "{:?}",
            grid.stats().client_pings
        );
        client2.rooms().await.unwrap();
    })
    .await;
}

// ------------------------------------------------------------------ the controller's side

#[tokio::test]
async fn a_controller_with_another_key_is_refused_although_it_knows_us() {
    limited(async {
        let grid = start().await;
        let creds = paired(&grid).await;
        grid.set(|s| s.controller_other_key = true);
        let err = Client::connect(creds.clone(), client_options(&grid))
            .await
            .err()
            .unwrap();
        assert!(matches!(err, Error::WrongController(_)), "{err}");
        assert_eq!(grid.stats().place_calls, 1, "never retried");

        // Also on a reconnect in the middle of use.
        grid.set(|s| s.controller_other_key = false);
        let mut client = Client::connect(creds, client_options(&grid)).await.unwrap();
        client.rooms().await.unwrap();
        grid.set(|s| {
            s.controller_other_key = true;
            s.drop_tunnel_on_requests = 1;
        });
        let err = client.rooms().await.unwrap_err();
        assert!(matches!(err, Error::WrongController(_)), "{err}");
    })
    .await;
}

#[tokio::test]
async fn a_client_the_controller_has_not_paired_is_turned_away() {
    limited(async {
        let grid = start().await;
        let creds = paired(&grid).await;
        // A different identity with the right controller key and peer ID.
        let stranger = {
            let mut rng = danfoss_link::curve::rand_core::UnwrapErr(getrandom::SysRng);
            let id = danfoss_link::cert::Identity::generate(
                &mut rng,
                "Stranger",
                std::time::SystemTime::now(),
            )
            .unwrap();
            Credentials::new(
                Arc::new(id),
                creds.controller_peer_id(),
                creds.controller_spki().to_vec(),
            )
            .unwrap()
        };
        // The relay turns it away first: it knows who is paired.
        let err = Client::connect(stranger.clone(), client_options(&grid))
            .await
            .err()
            .unwrap();
        assert!(matches!(err, Error::PeerNotAvailable(_)), "{err}");
        // If the relay let it through, the controller closes the tunnel.
        grid.set(|s| s.relay_skips_whitelist_check = true);
        let mut client = Client::connect(stranger, client_options(&grid))
            .await
            .unwrap();
        let err = client.rooms().await.unwrap_err();
        assert!(matches!(err, Error::ConnectionLost(_)), "{err}");
        assert!(
            grid.requests().is_empty(),
            "the controller answered nothing"
        );
    })
    .await;
}

#[tokio::test]
async fn peer_not_available_then_success_on_the_same_relay_connection() {
    limited(async {
        let grid = start().await;
        let creds = paired(&grid).await;
        grid.set(|s| s.peer_not_available_times = 1);
        let err = Client::connect(creds.clone(), client_options(&grid))
            .await
            .err()
            .unwrap();
        assert!(matches!(err, Error::PeerNotAvailable(_)), "{err}");

        // In the middle of use: the tunnel dies, the relay says "not available", the next try works.
        let mut client = Client::connect(creds, client_options(&grid)).await.unwrap();
        client.rooms().await.unwrap();
        grid.set(|s| {
            s.drop_tunnel_on_requests = 1;
            s.peer_not_available_times = 1;
        });
        let err = client.rooms().await.unwrap_err();
        assert!(matches!(err, Error::PeerNotAvailable(_)), "{err}");
        assert!(!client.is_connected());
        assert_eq!(client.rooms().await.unwrap().len(), 3);
        // The control connection was kept: one for the failed connect, one for this client.
        assert_eq!(grid.stats().control_connections, 3);
    })
    .await;
}

#[tokio::test]
async fn a_dropped_tunnel_is_replaced_once() {
    limited(async {
        let grid = start().await;
        let mut client = connected(&grid).await;
        client.rooms().await.unwrap();
        assert_eq!(client.tunnels_opened(), 1);

        // Dropped mid-request: the retry on a fresh tunnel succeeds.
        grid.set(|s| s.drop_tunnel_on_requests = 1);
        assert_eq!(client.rooms().await.unwrap().len(), 3);
        assert_eq!(client.tunnels_opened(), 2);
        let controls = grid.stats().control_connections;

        // Dropped twice in a row: one retry, then the error.
        grid.set(|s| s.drop_tunnel_on_requests = 2);
        let before = grid.requests().len();
        let err = client.rooms().await.unwrap_err();
        assert!(matches!(err, Error::ConnectionLost(_)), "{err}");
        assert_eq!(grid.requests().len() - before, 2, "exactly one retry");
        assert_eq!(
            grid.stats().control_connections,
            controls,
            "the relay connection was reused"
        );
        // And it recovers afterwards.
        assert_eq!(client.rooms().await.unwrap().len(), 3);
    })
    .await;
}

#[tokio::test]
async fn an_idle_tunnel_is_replaced_before_use() {
    limited(async {
        let grid = start().await;
        let creds = paired(&grid).await;
        let mut options = client_options(&grid);
        // (Generous, so that a stall of the machine cannot make "reused while busy" untrue.)
        options.tunnel_idle_limit = Duration::from_millis(2500);
        let mut client = Client::connect(creds, options).await.unwrap();
        client.rooms().await.unwrap();
        client.rooms().await.unwrap();
        assert_eq!(client.tunnels_opened(), 1, "reused while busy");
        tokio::time::sleep(Duration::from_millis(2700)).await;
        client.rooms().await.unwrap();
        assert_eq!(client.tunnels_opened(), 2, "replaced after the pause");
    })
    .await;
}

#[tokio::test]
async fn the_controllers_error_answers() {
    limited(async {
        let grid = start().await;
        let mut client = connected(&grid).await;

        // 503: reported with its status and not retried.
        grid.set(|s| s.status_override = Some(503));
        let before = grid.requests().len();
        let err = client.rooms().await.unwrap_err();
        assert!(matches!(err, Error::Request { status: 503, .. }), "{err}");
        assert_eq!(grid.requests().len() - before, 1);
        grid.set(|s| s.status_override = None);

        // Garbage: retried once on a new tunnel, then the error.
        grid.set(|s| s.garbage_json = true);
        let before = grid.requests().len();
        let err = client.rooms().await.unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err}");
        assert_eq!(grid.requests().len() - before, 2);
        grid.set(|s| s.garbage_json = false);

        // A message nobody asked for is ignored.
        grid.set(|s| s.unrelated_message = true);
        assert_eq!(client.rooms().await.unwrap().len(), 3);
        grid.set(|s| s.unrelated_message = false);

        // The empty body whose JSON is broken is repaired.
        grid.set(|s| s.empty_content_quirk = true);
        client.set_room_setpoint(1, 20.0).await.unwrap();
        grid.set(|s| s.empty_content_quirk = false);
        assert_eq!(
            client.rooms().await.unwrap()[1].setpoint_temperature(),
            Some(20.0)
        );

        // The controller rejecting a value it does not like (outside the room's own range as it
        // sees it) comes back as a 400 with its message.
        let err = client
            .request(
                "PATCH",
                "/api/rooms/0",
                Some(&json!({"id": 0, "setpoint": {"temperature": 90.0}})),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Request { status: 400, .. }), "{err}");
    })
    .await;
}

#[tokio::test]
async fn slow_answers_time_out_and_cancelling_leaves_a_usable_client() {
    limited(async {
        let grid = start().await;
        let creds = paired(&grid).await;
        let mut options = client_options(&grid);
        options.relay.timeouts.request = Duration::from_millis(300);
        let mut client = Client::connect(creds, options).await.unwrap();
        grid.set(|s| s.controller_delay = Duration::from_secs(2));
        let started = std::time::Instant::now();
        let err = client.rooms().await.unwrap_err();
        assert!(matches!(err, Error::Timeout(_)), "{err}");
        // (One retry at most; a loose bound, since a fresh tunnel is a whole handshake and the
        // machine may be busy. The number of requests below is the exact check.)
        assert!(
            started.elapsed() < Duration::from_secs(40),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(
            grid.requests()
                .iter()
                .filter(|r| r.uri == "/api/rooms")
                .count(),
            2,
            "one try and one retry"
        );

        // Dropping the future part-way (the caller's own timeout) leaves nothing half-used.
        let cancelled = tokio::time::timeout(Duration::from_millis(100), client.rooms()).await;
        assert!(cancelled.is_err());
        grid.set(|s| s.controller_delay = Duration::ZERO);
        assert_eq!(client.rooms().await.unwrap().len(), 3);
    })
    .await;
}

// ------------------------------------------------------------------------------------ writing

#[tokio::test]
async fn read_only_sends_nothing() {
    limited(async {
        let grid = start().await;
        let creds = paired(&grid).await;
        let mut options = client_options(&grid);
        options.read_only = true;
        let mut client = Client::connect(creds, options).await.unwrap();
        client.rooms().await.unwrap();
        let err = client.set_room_setpoint(0, 22.0).await.unwrap_err();
        assert!(matches!(err, Error::ReadOnly), "{err}");
        assert!(grid.requests().iter().all(|r| r.method == "GET"));
        assert_eq!(grid.rooms()[0]["setpoint"]["temperature"], 21.0);
    })
    .await;
}

#[tokio::test]
async fn values_that_must_not_be_sent_are_refused_locally() {
    limited(async {
        let grid = start().await;
        let mut client = connected(&grid).await;
        // Before the room list is known the limits are 5 to 35.
        for bad in [21.3, 21.25, 4.5, 35.5, f64::NAN, f64::INFINITY, 210.0] {
            let err = client.set_room_setpoint(0, bad).await.unwrap_err();
            assert!(matches!(err, Error::InvalidValue(_)), "{bad}: {err}");
        }
        // After it, each room's own limits count: room 0 stops at 28, room 2 starts at 6.
        client.rooms().await.unwrap();
        let err = client.set_room_setpoint(0, 28.5).await.unwrap_err();
        assert!(matches!(err, Error::InvalidValue(_)), "{err}");
        let err = client.set_room_setpoint(2, 5.5).await.unwrap_err();
        assert!(matches!(err, Error::InvalidValue(_)), "{err}");
        client.set_room_setpoint(0, 28.0).await.unwrap();
        client.set_room_setpoint(2, 6.0).await.unwrap();
        assert_eq!(
            grid.requests()
                .iter()
                .filter(|r| r.method == "PATCH")
                .count(),
            2
        );
    })
    .await;
}

// ------------------------------------------------------------------------------------- tidiness

#[tokio::test]
async fn dropping_the_client_ends_its_relay_connection() {
    limited(async {
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = lines.clone();
        let config = GridConfig {
            log: Some(Arc::new(move |l: &str| {
                sink.lock().unwrap().push(l.to_owned())
            })),
            ..GridConfig::default()
        };
        let grid = FakeGrid::start(config).await.unwrap();
        let creds = paired(&grid).await;
        let client = Client::connect(creds, client_options(&grid)).await.unwrap();
        let ended = |lines: &Mutex<Vec<String>>| {
            lines
                .lock()
                .unwrap()
                .iter()
                .filter(|l| l.starts_with("relay: connection ended"))
                .count()
        };
        // (Pairing's own control connection has already ended by now.)
        for _ in 0..50 {
            if ended(&lines) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let before = ended(&lines);
        drop(client);
        for _ in 0..100 {
            if ended(&lines) > before {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "the relay never saw the client's connection end: {:?}",
            lines.lock().unwrap()
        );
    })
    .await;
}

// ------------------------------------------------------------- writes that are never repeated

/// The writes of the client are never repeated behind the caller's back, and the caller can tell
/// "not sent" from "may have been sent".
#[tokio::test]
async fn a_write_is_never_sent_twice_and_an_unknown_outcome_is_said_so() {
    limited(async {
        let grid = start().await;
        let mut client = connected(&grid).await;
        client.rooms().await.unwrap();
        let patches = |grid: &FakeGrid| {
            grid.requests()
                .iter()
                .filter(|r| r.method == "PATCH")
                .count()
        };

        // The controller drops the tunnel after it has read the PATCH: outcome unknown, one PATCH.
        grid.set(|s| s.drop_tunnel_on_requests = 1);
        let err = client.set_room_setpoint(0, 22.0).await.unwrap_err();
        assert!(matches!(err, Error::OutcomeUnknown(_)), "{err}");
        assert_eq!(patches(&grid), 1, "no second PATCH");

        // The same when the answer simply does not come in time.
        let creds = client.credentials().clone();
        let mut options = client_options(&grid);
        options.relay.timeouts.request = Duration::from_millis(400);
        let mut slow = Client::connect(creds, options).await.unwrap();
        grid.set(|s| s.controller_delay = Duration::from_secs(2));
        let err = slow.set_room_setpoint(0, 22.5).await.unwrap_err();
        assert!(matches!(err, Error::OutcomeUnknown(_)), "{err}");
        assert_eq!(patches(&grid), 2, "no second PATCH");

        // ... and when the answer is not JSON.
        grid.set(|s| {
            s.controller_delay = Duration::ZERO;
            s.garbage_json = true;
        });
        let err = client.set_room_setpoint(0, 23.0).await.unwrap_err();
        assert!(matches!(err, Error::OutcomeUnknown(_)), "{err}");
        assert_eq!(patches(&grid), 3);
        grid.set(|s| s.garbage_json = false);

        // A read in the same situation is retried, as before.
        grid.set(|s| s.drop_tunnel_on_requests = 1);
        assert_eq!(client.rooms().await.unwrap().len(), 3);

        // The controller's own refusal is an answer, not an unknown outcome.
        grid.set(|s| s.status_override = Some(503));
        let err = client.set_room_setpoint(0, 22.0).await.unwrap_err();
        assert!(matches!(err, Error::Request { status: 503, .. }), "{err}");
    })
    .await;
}

/// A tunnel the controller has closed while it was quiet is replaced before the PATCH is written
/// to it.
#[tokio::test]
async fn a_tunnel_closed_by_the_controller_is_noticed_before_a_write() {
    limited(async {
        let grid = start().await;
        grid.set(|s| s.controller_idle_close = Some(Duration::from_millis(500)));
        let mut client = connected(&grid).await;
        client.rooms().await.unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        client.set_room_setpoint(0, 22.0).await.unwrap();
        assert_eq!(client.tunnels_opened(), 2, "a fresh tunnel for the write");
        let patches: Vec<_> = grid
            .requests()
            .into_iter()
            .filter(|r| r.method == "PATCH")
            .collect();
        assert_eq!(patches.len(), 1);
        assert_eq!(
            patches[0].content,
            Some(json!({"id": 0, "setpoint": {"temperature": 22.0}}))
        );
    })
    .await;
}

/// `request` is public, so it must not be a way round `read_only`.
#[tokio::test]
async fn read_only_covers_the_generic_request_too() {
    limited(async {
        let grid = start().await;
        let creds = paired(&grid).await;
        let mut options = client_options(&grid);
        options.read_only = true;
        let mut client = Client::connect(creds, options).await.unwrap();
        let body = json!({"id": 0, "setpoint": {"temperature": 22.0}});
        for (method, uri, content) in [
            ("PATCH", "/api/rooms/0", Some(&body)),
            ("patch", "/api/rooms/0", Some(&body)),
            ("PUT", "/api/rooms/0", Some(&body)),
            ("POST", "/api/rooms/0", None),
            ("DELETE", "/api/rooms/0", None),
            ("GET", "/api/rooms", Some(&body)),
            ("", "/api/rooms", None),
        ] {
            let err = client.request(method, uri, content).await.unwrap_err();
            assert!(matches!(err, Error::ReadOnly), "{method} {uri}: {err}");
        }
        assert!(
            grid.requests().is_empty(),
            "nothing reached the controller: {:?}",
            grid.requests()
        );
        // Reading still works, in any letter case.
        client.request("get", "/api/rooms", None).await.unwrap();
        assert_eq!(grid.requests().len(), 1);
    })
    .await;
}

/// A uri that is not a plain path is refused before anything is sent (the controller reads
/// `:port/...` as "another local port").
#[tokio::test]
async fn only_plain_paths_are_sent() {
    limited(async {
        let grid = start().await;
        let mut client = connected(&grid).await;
        for uri in [
            ":8001/api/rooms",
            "api/rooms",
            "",
            "http://127.0.0.1:8000/api/rooms",
        ] {
            let err = client.request("GET", uri, None).await.unwrap_err();
            assert!(matches!(err, Error::InvalidValue(_)), "{uri}: {err}");
        }
        assert!(grid.requests().is_empty());
        // Too large for one frame: refused locally, and the tunnel stays usable.
        let big = json!({"x": "y".repeat(70_000)});
        let err = client
            .request("PATCH", "/api/rooms/0", Some(&big))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::InvalidValue(_)), "{err}");
        assert_eq!(client.tunnels_opened(), 1);
        assert!(grid.requests().is_empty());
    })
    .await;
}

// ------------------------------------------------------------ pairing against a reflecting party

/// A party that does not know the code and only repeats the client's own messages back must not
/// pass for the controller (the reference has the same hole). It must be refused, and nothing is
/// stored.
#[tokio::test]
async fn a_party_that_reflects_our_messages_is_not_taken_for_the_controller() {
    limited(async {
        let grid = start().await;
        grid.set(|s| s.pace_reflects = true);
        let err = pair_with(&grid, CODE).await.unwrap_err();
        assert!(
            matches!(&err, PairingError::Protocol(t) if t.contains("our own")),
            "{err}"
        );
        assert!(grid.paired_clients().is_empty());
        assert_eq!(grid.stats().pairings_ok, 0);
    })
    .await;
}

/// The whitelist step after pairing must not throw the pairing away: the controller has
/// accepted us, and the client sends the whitelist again on every connection.
#[tokio::test]
async fn pairing_survives_a_relay_that_refuses_the_whitelist_afterwards() {
    limited(async {
        let grid = start().await;
        grid.set(|s| s.relay_refuses_nonempty_whitelist = true);
        let creds = pair_with(&grid, CODE)
            .await
            .expect("the pairing itself worked");
        assert_eq!(grid.paired_clients().len(), 1);
        // The same credentials work once the relay takes the whitelist.
        grid.set(|s| s.relay_refuses_nonempty_whitelist = false);
        Client::connect(creds, client_options(&grid))
            .await
            .unwrap()
            .rooms()
            .await
            .unwrap();
    })
    .await;
}

/// A relay connection that has died without a word (the relay answers nothing) is replaced, not
/// kept for the next call.
#[tokio::test]
async fn a_relay_connection_that_stopped_answering_is_not_kept() {
    limited(async {
        let grid = start().await;
        let creds = paired(&grid).await;
        let mut options = client_options(&grid);
        options.relay.timeouts.control_reply = Duration::from_millis(400);
        options.tunnel_idle_limit = Duration::from_millis(1);
        let mut client = Client::connect(creds, options).await.unwrap();
        let before = grid.stats().control_connections;
        grid.set(|s| s.relay_delay = Duration::from_secs(3));
        // The next call needs a new tunnel, so it needs the relay, which does not answer.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(client.rooms().await.is_err());
        grid.set(|s| s.relay_delay = Duration::ZERO);
        assert_eq!(client.rooms().await.unwrap().len(), 3);
        assert!(
            grid.stats().control_connections > before,
            "a new relay connection was made"
        );
    })
    .await;
}

// ------------------------------------------------ closing connections with a goodbye

fn logged_grid_config() -> (GridConfig, Arc<Mutex<Vec<String>>>) {
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = lines.clone();
    let config = GridConfig {
        log: Some(Arc::new(move |l: &str| {
            sink.lock().unwrap().push(l.to_owned())
        })),
        ..GridConfig::default()
    };
    (config, lines)
}

/// The relay's lines about control connections that ended: said goodbye, or just dropped.
fn endings(lines: &Mutex<Vec<String>>) -> (usize, Vec<String>) {
    let lines = lines.lock().unwrap();
    let ended: Vec<&String> = lines
        .iter()
        .filter(|l| l.starts_with("relay: connection ended"))
        .collect();
    let polite = ended.iter().filter(|l| l.contains("said goodbye")).count();
    let rough = ended
        .iter()
        .filter(|l| !l.contains("said goodbye"))
        .map(|l| (*l).clone())
        .collect();
    (polite, rough)
}

async fn wait_for_endings(lines: &Mutex<Vec<String>>, at_least: usize) {
    for _ in 0..100 {
        let (polite, rough) = endings(lines);
        if polite + rough.len() >= at_least {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A pairing that fails after the control connection is up (here: a wrong password) closes
/// that connection with a goodbye, not by dropping it.
#[tokio::test]
async fn a_failed_pairing_says_goodbye_to_the_relay() {
    limited(async {
        let (config, lines) = logged_grid_config();
        let grid = FakeGrid::start(config).await.unwrap();
        let err = pair_with(&grid, "0012-3456-7899").await.unwrap_err();
        assert!(matches!(err, PairingError::WrongCode(_)), "{err}");
        wait_for_endings(&lines, 1).await;
        let (polite, rough) = endings(&lines);
        assert_eq!((polite, rough.len()), (1, 0), "{rough:?}");
    })
    .await;
}

/// A `connect` that fails after the relay connection is up (the controller has another key, is
/// not on the relay) closes the relay connection with a goodbye too.
#[tokio::test]
async fn a_failed_connect_says_goodbye_to_the_relay() {
    limited(async {
        let (config, lines) = logged_grid_config();
        let grid = FakeGrid::start(config).await.unwrap();
        let creds = paired(&grid).await;
        wait_for_endings(&lines, 1).await; // the pairing's own, polite
        for change in [
            (|s: &mut danfoss_link::testing::Switches| s.peer_not_available = true)
                as fn(&mut danfoss_link::testing::Switches),
            |s| s.controller_other_key = true,
        ] {
            grid.set(|s| *s = Default::default());
            grid.set(change);
            let before = endings(&lines).0;
            let err = Client::connect(creds.clone(), client_options(&grid))
                .await
                .err()
                .expect("it fails");
            assert!(
                matches!(err, Error::PeerNotAvailable(_) | Error::WrongController(_)),
                "{err}"
            );
            wait_for_endings(&lines, before + 2).await;
            let (polite, rough) = endings(&lines);
            assert_eq!(polite, before + 1, "{err}: {rough:?}");
            assert!(rough.is_empty(), "{rough:?}");
        }
    })
    .await;
}

/// The stand-in's rooms can be replaced, and a `PATCH` finds a room by the new ids.
#[tokio::test]
async fn the_stand_ins_rooms_can_be_replaced() {
    limited(async {
        let grid = start().await;
        grid.set_rooms(vec![
            json!({"id": 7, "name": "Living room", "ambientTemperature": 19.5,
                   "setpoint": {"temperature": 18.0, "type": "Adjustable"},
                   "minSetpoint": 5.0, "maxSetpoint": 35.0}),
            json!({"id": 9, "name": "Bathroom 1", "ambientTemperature": null,
                   "setpoint": {"temperature": 24.0, "type": "Adjustable"},
                   "minSetpoint": 5.0, "maxSetpoint": 35.0}),
        ]);
        let mut client = connected(&grid).await;
        let rooms = client.rooms().await.unwrap();
        let names: Vec<&str> = rooms.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["Living room", "Bathroom 1"]);
        client.set_room_setpoint(9, 22.5).await.unwrap();
        assert_eq!(
            grid.rooms()[1]["setpoint"]["temperature"],
            json!(22.5),
            "{:?}",
            grid.rooms()
        );
    })
    .await;
}
