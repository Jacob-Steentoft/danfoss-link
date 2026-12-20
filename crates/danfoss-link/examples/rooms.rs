//! Read the rooms of a paired Danfoss Link controller.
//!
//! ```text
//! cargo run --example rooms -- --credentials credentials.json
//! ```
//!
//! This tool only reads. It has no command that changes anything, and its client is created
//! read-only; `--read-only` is accepted (and is what it always does) so that scripts can say so.
//! Without `--relay` the vendor's relay addresses are used.

#[path = "common/mod.rs"]
mod common;

use danfoss_link::{Client, ClientOptions, Credentials, RelayOptions, relay};
use std::net::SocketAddr;
use std::path::PathBuf;

const USAGE: &str = "\
rooms: list the rooms of a paired Danfoss Link controller (read only)

USAGE:
    rooms --credentials <FILE> [OPTIONS]

OPTIONS:
    --credentials <FILE>  the file written by `pair`
    --relay <ADDR>        a relay address HOST:PORT (IP address), repeatable; replaces the vendor's
    --json                print each room's JSON as the controller sent it
    --verbose             log in more detail (DEBUG); RUST_LOG overrides
    --record <FILE>       write every byte sent and received (below TLS) to FILE, as JSON lines.
                          Refuses to replace an existing file. Read it with `show_record`.
    --read-only           accepted; this tool never writes
    -h, --help            show this text";

fn die(message: &str) -> ! {
    eprintln!("rooms: {message}\n\n{USAGE}");
    std::process::exit(2);
}

fn temperature(t: Option<f64>) -> String {
    t.map_or_else(|| "-".to_owned(), |t| format!("{t:.1}"))
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let (mut file, mut relays, mut json) = (None, Vec::<SocketAddr>::new(), false);
    let (mut verbose, mut record) = (false, None::<PathBuf>);
    while let Some(arg) = args.next() {
        let mut value = |n: &str| {
            args.next()
                .unwrap_or_else(|| die(&format!("{n} needs a value")))
        };
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            "--credentials" => file = Some(PathBuf::from(value("--credentials"))),
            "--relay" => relays.push(
                value("--relay")
                    .parse()
                    .unwrap_or_else(|_| die("--relay must look like 127.0.0.1:443")),
            ),
            "--json" => json = true,
            "--verbose" | "-v" => verbose = true,
            "--record" => record = Some(PathBuf::from(value("--record"))),
            "--read-only" => {}
            other => die(&format!("unknown option {other}")),
        }
    }
    let file = file.unwrap_or_else(|| die("--credentials is required"));
    common::init_logging(verbose);
    let credentials = match Credentials::load(&file) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    let mut options = ClientOptions {
        read_only: true,
        ..ClientOptions::default()
    };
    options.relay = RelayOptions::default();
    options.relay.wire_record = match common::open_recorder(&record) {
        Ok(r) => r,
        Err(e) => die(&e),
    };
    if !relays.is_empty() {
        options.relay.addrs = relays;
    } else {
        eprintln!(
            "using the vendor's relay addresses: {:?}",
            relay::default_relay_addrs()
        );
    }

    let result = async {
        let mut client = Client::connect(credentials, options).await?;
        let rooms = client.rooms().await?;
        client.close().await;
        Ok::<_, danfoss_link::Error>(rooms)
    }
    .await;
    let rooms = match result {
        Ok(r) => r,
        Err(e) => {
            eprintln!("could not read the rooms: {e}");
            if let Some(f) = &record {
                eprintln!(
                    "the wire record is in {} (read it with: cargo run --example show_record -- {})",
                    f.display(),
                    f.display()
                );
            }
            std::process::exit(1);
        }
    };
    if json {
        for room in &rooms {
            println!("{}", room.raw);
        }
        return;
    }
    println!("{} rooms", rooms.len());
    println!(
        "{:>3}  {:<16} {:>7} {:>8} {:>11}  {:<10} {:<10} heating",
        "id", "name", "now", "setpoint", "range", "regulation", "state"
    );
    for r in &rooms {
        println!(
            "{:>3}  {:<16} {:>7} {:>8} {:>11}  {:<10} {:<10} {}",
            r.id,
            r.name,
            temperature(r.ambient_temperature),
            temperature(r.setpoint_temperature()),
            format!(
                "{}..{}",
                temperature(r.min_setpoint),
                temperature(r.max_setpoint)
            ),
            r.regulation
                .as_ref()
                .and_then(|g| g.kind.as_deref())
                .unwrap_or("-"),
            r.state.as_deref().unwrap_or("-"),
            r.regulation_state.as_deref().unwrap_or("-"),
        );
    }
}
