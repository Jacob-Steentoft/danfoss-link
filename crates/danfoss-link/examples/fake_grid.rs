//! A fake Danfoss network on this machine: the vendor's relay, its router and a Link controller.
//!
//! It is for trying a client (this crate's own `pair` and `rooms` examples, or someone else's)
//! without touching the real system. It listens on 127.0.0.1 (or the address of `--listen`),
//! prints the pairing code to type and the addresses to connect to, logs every step it takes, and
//! runs until you stop it (Ctrl+C).
//!
//! ```text
//! cargo run --features testing --example fake_grid -- --relay-port 14443
//! ```
//!
//! It behaves as the documents say the real thing does: the relay speaks TLS with the "control"
//! profile (NIST P-256 key exchange) and wants a client certificate; the router (on the relay's own
//! port, like the real one, unless `--router-port` is given) speaks the plain hop (`PleaseHold`,
//! then `GoAhead`); the controller speaks TLS with the
//! "app" profile (P-256 key exchange signed with SHA-512, as a real controller does), wants a client certificate from a paired
//! client only, and serves `GET /api/rooms`, `GET /api/rooms/{id}` and `PATCH /api/rooms/{id}`.

use danfoss_link::testing::{FakeGrid, GridConfig};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::sync::Arc;

const USAGE: &str = "\
fake_grid: a fake Danfoss relay, router and Link controller, on 127.0.0.1 by default

USAGE:
    fake_grid --relay-port <PORT> [OPTIONS]

OPTIONS:
    --relay-port <PORT>     port of the fake relay (control connection). Required. The routed
                            hop is served on the same port, as the real relay names itself as
                            the router.
    --router-port <PORT>    give the router a port of its own instead
    --listen <IP>           the address to listen on [default: 127.0.0.1]. The relay names this
                            address as the router, so clients must reach it as it is. The fake
                            is not a secure server: use a loopback or private test network only
    --code <CODE>           the pairing code the controller shows [default: 0012-3456-7890]
                            (the last 5 characters are the password; must not start with 0000)
    --reusable-code         keep the code valid after a pairing (a real code is single use)
    --seed-survey           seed it from the synthetic survey fixture
                            (`tests/fixtures/synthetic/survey`: rooms with their schedules, modes,
                            alarms, settings, the living zone); with it every
                            write the controller is known to take is accepted and changes the
                            state (see `control`)
    --empty-content         answer PATCH with an empty body, which makes the JSON invalid the way
                            a real controller's answer does (spec 4.4)
    -h, --help              show this text

Everything is logged to the terminal. Stop it with Ctrl+C.";

fn die(message: &str) -> ! {
    eprintln!("fake_grid: {message}\n\n{USAGE}");
    std::process::exit(2);
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let (mut relay_port, mut router_port) = (None, None);
    let mut listen = std::net::IpAddr::from([127, 0, 0, 1]);
    let mut config = GridConfig::default();
    let mut empty_content = false;
    let mut seed_survey = false;
    while let Some(arg) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .unwrap_or_else(|| die(&format!("{name} needs a value")))
        };
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            "--relay-port" => relay_port = Some(value("--relay-port")),
            "--router-port" => router_port = Some(value("--router-port")),
            "--listen" => {
                listen = value("--listen")
                    .parse()
                    .unwrap_or_else(|_| die("--listen must be an IP address"));
            }
            "--code" => config.pairing_code = value("--code"),
            "--reusable-code" => config.reusable_code = true,
            "--empty-content" => empty_content = true,
            "--seed-survey" => seed_survey = true,
            other => die(&format!("unknown option {other}")),
        }
    }
    let port = |name: &str, v: Option<String>| -> u16 {
        v.unwrap_or_else(|| die(&format!("{name} is required")))
            .parse()
            .unwrap_or_else(|_| die(&format!("{name} must be a port number")))
    };
    config.relay_addr = SocketAddr::from((listen, port("--relay-port", relay_port)));
    if router_port.is_some() {
        config.router_on_relay_address = false;
        config.router_addr = SocketAddr::from((listen, port("--router-port", router_port)));
    }
    config.log = Some(Arc::new(|line| println!("{line}")));

    let grid = match FakeGrid::start(config).await {
        Ok(g) => g,
        Err(e) => die(&format!("cannot start: {e}")),
    };
    if seed_survey
        && let Err(e) = grid.seed_from_survey(&danfoss_link::testing::House::survey_dir())
    {
        die(&format!("cannot load the survey files: {e}"));
    }
    if empty_content {
        grid.set(|s| s.empty_content_quirk = true);
    }
    let spki_hash = hex::encode(Sha256::digest(grid.controller_spki()));
    println!("fake grid is up (on {listen} only)");
    println!("  relay:            {}", grid.relay_addr());
    println!("  router:           {}", grid.router_addr());
    println!("  pairing code:     {}", pretty(&grid.pairing_code()));
    println!("  controller id:    {}", grid.controller_peer_id());
    println!("  controller key:   SHA-256 of its public key info {spki_hash}");
    println!("Point the client at the relay address above. Press Ctrl+C to stop.");
    let _ = tokio::signal::ctrl_c().await;
    println!("stopping");
}

/// Four characters at a time, like a code on a display.
fn pretty(code: &str) -> String {
    code.as_bytes()
        .chunks(4)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join("-")
}
