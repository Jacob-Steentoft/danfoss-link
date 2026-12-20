//! Hold the control connection to the relay open and watch what happens to it.
//!
//! Opens ONLY the control connection (the session with the vendor's relay), with the identity
//! from the credentials file, tells the relay which controller may call us (as every connect
//! does), and then waits. **It never places a call: nothing is sent to the controller.** It
//! reports when the connection ends and after how long, or closes it properly after
//! `--minutes`. With `--verbose` every control frame is logged with its time, the relay's pings
//! and this tool's included.
//!
//! ```text
//! cargo run --example relay_watch -- --credentials credentials.json --minutes 8 --verbose
//! cargo run --example relay_watch -- --credentials credentials.json --minutes 8 --ping 108 --verbose
//! ```
//!
//! The relay closes a control connection that sends nothing after five minutes; a ping every
//! 108 s (the app sends one at that interval) keeps it open.
//!
//! Note: two programs using the same credentials at the same time push each other off the
//! relay's control connection when either connects.

#[path = "common/mod.rs"]
mod common;

use danfoss_link::relay::Control;
use danfoss_link::{Credentials, RelayOptions};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const USAGE: &str = "\
relay_watch: hold the control connection to the relay open and report when it ends
             (never places a call: nothing is sent to the controller)

USAGE:
    relay_watch --credentials <FILE> [--minutes <N>] [--ping <SECONDS>] [--relay <ADDR>]... [--verbose]

    --credentials <FILE>  the file written by `pair`
    --minutes <N>         give up and close after this long [default: 8]
    --ping <SECONDS>      send our own ping this often (the app's interval is 108) [default: none]
    --relay <ADDR>        a relay address HOST:PORT (IP address), repeatable; replaces the vendor's
    --verbose             log every control frame (DEBUG); RUST_LOG overrides";

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut file: Option<PathBuf> = None;
    let mut minutes: u64 = 8;
    let mut ping: Option<u64> = None;
    let mut relays: Vec<SocketAddr> = Vec::new();
    let mut verbose = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = |name: &str| {
            args.next().unwrap_or_else(|| {
                eprintln!("relay_watch: {name} needs a value\n\n{USAGE}");
                std::process::exit(2);
            })
        };
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            "--verbose" => verbose = true,
            "--credentials" => file = Some(PathBuf::from(value("--credentials"))),
            "--minutes" => minutes = number(&value("--minutes"), "--minutes"),
            "--ping" => ping = Some(number(&value("--ping"), "--ping")),
            "--relay" => {
                let text = value("--relay");
                relays.push(text.parse().unwrap_or_else(|_| {
                    eprintln!("relay_watch: --relay: `{text}` is not HOST:PORT with an IP address");
                    std::process::exit(2);
                }));
            }
            other => {
                eprintln!("relay_watch: unknown argument `{other}`\n\n{USAGE}");
                std::process::exit(2);
            }
        }
    }
    let Some(file) = file else {
        eprintln!("relay_watch: --credentials is needed\n\n{USAGE}");
        std::process::exit(2);
    };
    if minutes == 0 || minutes > 120 || ping.is_some_and(|s| !(10..=600).contains(&s)) {
        eprintln!("relay_watch: --minutes is 1 to 120, --ping is 10 to 600 seconds");
        std::process::exit(2);
    }
    common::init_logging(verbose);
    let credentials = match Credentials::load(&file) {
        Ok(credentials) => credentials,
        Err(e) => {
            eprintln!("relay_watch: cannot use the credentials file: {e}");
            std::process::exit(1);
        }
    };
    let mut options = RelayOptions {
        client_ping: ping.map(Duration::from_secs),
        ..RelayOptions::default()
    };
    if !relays.is_empty() {
        options.addrs = relays;
    }
    let whitelist = [credentials.controller_peer_id().to_colon_hex()];
    let control = match Control::connect(credentials.identity(), &whitelist, &options).await {
        Ok(control) => control,
        Err(e) => {
            eprintln!("relay_watch: could not open the control connection: {e}");
            std::process::exit(1);
        }
    };
    let started = Instant::now();
    match ping {
        Some(seconds) => println!(
            "control connection open to {}; sending our own ping every {seconds} s; watching for {minutes} min",
            control.addr
        ),
        None => println!(
            "control connection open to {}; sending nothing of our own; watching for {minutes} min",
            control.addr
        ),
    }
    let limit = Duration::from_secs(minutes * 60);
    let mut next_note = Duration::from_secs(60);
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let age = started.elapsed();
        if !control.is_alive() {
            println!(
                "the control connection ENDED after {} min {:.1} s",
                age.as_secs() / 60,
                age.as_secs_f64() % 60.0
            );
            return;
        }
        if age >= next_note {
            println!("still open after {} min", age.as_secs() / 60);
            next_note += Duration::from_secs(60);
        }
        if age >= limit {
            println!("still open after {minutes} min: closing it properly now");
            control.close().await;
            return;
        }
    }
}

fn number(text: &str, name: &str) -> u64 {
    text.parse().unwrap_or_else(|_| {
        eprintln!("relay_watch: {name}: `{text}` is not a whole number");
        std::process::exit(2);
    })
}
