//! Walk the controller's readable REST paths and save what it answers. **Strictly GET only.**
//!
//! ```text
//! cargo run --example survey -- --credentials credentials.json --out survey-1
//! ```
//!
//! The walk is in `danfoss_link::survey` (see its module documentation). The client
//! is created read-only, and the walk can only call `Client::get_raw`, so nothing but body-less
//! `GET`s can leave this program.
//!
//! The terminal shows only the *shape* of each answer (keys and types), never a value: answers can
//! hold the Wi-Fi name or location. The files in `--out` hold everything; keep them out of
//! the repository and out of logs.
//!
//! Without `--relay` the vendor's relay addresses are used; with `--relay 127.0.0.1:PORT` it can be
//! pointed at `fake_grid`.

#[path = "common/mod.rs"]
mod common;

use danfoss_link::survey::{self, Options, Outcome, Walk};
use danfoss_link::{Client, ClientOptions, Credentials, RelayOptions, relay};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

const USAGE: &str = "\
survey: ask a paired Danfoss Link controller every readable question and save the answers
        (GET only; prints the shape of each answer, never its values)

USAGE:
    survey --credentials <FILE> --out <DIR> [OPTIONS]

OPTIONS:
    --credentials <FILE>  the file written by `pair`
    --out <DIR>           where to save the answers (created if missing). Refused if it already
                          holds survey files (NNN-*.json, NNN-*.raw, index.json), unless --overwrite.
                          Keep it outside the repository: it holds the controller's values.
    --overwrite           replace the survey files in --out (and only those)
    --path <PATH>         one more path to GET, like /api/rooms/3; repeatable. Must start with /api/.
    --only-extra          visit only the --path paths, not the built-in plan
    --pause-ms <N>        wait this long between requests [default: 400]
    --max-requests <N>    stop after this many requests [default: 150]
    --relay <ADDR>        a relay address HOST:PORT (IP address), repeatable; replaces the vendor's
    --verbose             log in more detail (DEBUG); RUST_LOG overrides
    --record <FILE>       write every byte sent and received (below TLS) to FILE, as JSON lines
                          (this holds the answers too). Refuses to replace an existing file.
    --read-only           accepted; this tool never writes
    -h, --help            show this text";

fn die(message: &str) -> ! {
    eprintln!("survey: {message}\n\n{USAGE}");
    std::process::exit(2);
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let (mut file, mut out, mut relays) = (None, None, Vec::<SocketAddr>::new());
    let (mut verbose, mut record) = (false, None::<PathBuf>);
    let mut options = Options::default();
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
            "--out" => out = Some(PathBuf::from(value("--out"))),
            "--overwrite" => options.overwrite = true,
            "--path" => {
                let p = value("--path");
                if let Err(e) = survey::check_path(&p) {
                    die(&format!("--path: {e}"));
                }
                options.extra_paths.push(p);
            }
            "--only-extra" => options.only_extra = true,
            "--pause-ms" => {
                let ms: u64 = value("--pause-ms")
                    .parse()
                    .unwrap_or_else(|_| die("--pause-ms must be a number"));
                options.pause = Duration::from_millis(ms);
            }
            "--max-requests" => {
                options.max_requests = value("--max-requests")
                    .parse()
                    .unwrap_or_else(|_| die("--max-requests must be a number"));
            }
            "--relay" => relays.push(
                value("--relay")
                    .parse()
                    .unwrap_or_else(|_| die("--relay must look like 127.0.0.1:443")),
            ),
            "--verbose" | "-v" => verbose = true,
            "--record" => record = Some(PathBuf::from(value("--record"))),
            "--read-only" => {}
            other => die(&format!("unknown option {other}")),
        }
    }
    let file = file.unwrap_or_else(|| die("--credentials is required"));
    let out = out.unwrap_or_else(|| die("--out is required"));
    if options.only_extra && options.extra_paths.is_empty() {
        die("--only-extra needs at least one --path");
    }
    common::init_logging(verbose);
    if let Err(e) = survey::prepare_dir(&out, options.overwrite) {
        eprintln!("survey: {e}");
        std::process::exit(2);
    }
    let credentials = match Credentials::load(&file) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    let mut client_options = ClientOptions {
        read_only: true,
        ..ClientOptions::default()
    };
    client_options.relay = RelayOptions::default();
    client_options.relay.wire_record = match common::open_recorder(&record) {
        Ok(r) => r,
        Err(e) => die(&e),
    };
    if !relays.is_empty() {
        client_options.relay.addrs = relays;
    } else {
        eprintln!(
            "using the vendor's relay addresses: {:?}",
            relay::default_relay_addrs()
        );
    }
    // The first request opens the tunnel; a failure there is reported like any lost connection.
    let client = Client::new(credentials, client_options);
    let walk = match Walk::new(client, out.clone(), options) {
        Ok(w) => w,
        Err(e) => die(&e),
    };
    println!("saving into {}", out.display());
    println!(
        "{:>4}  {:<34} {:>6} {:>8} {:>7}  shape (keys and types only)",
        "#", "path", "status", "bytes", "ms"
    );
    let (report, client) = walk
        .run(|v| {
            let status = v.status.map_or_else(|| "-".to_owned(), |s| s.to_string());
            let what = match (&v.error, v.body_is_json) {
                (Some(e), _) => format!("ERROR: {e}"),
                (None, true) => v.shape.clone(),
                (None, false) => "(no body)".to_owned(),
            };
            println!(
                "{:>4}  {:<34} {:>6} {:>8} {:>7}  {}{}",
                v.seq,
                v.path,
                status,
                v.size,
                v.elapsed_ms,
                what,
                if v.reconnected { "  [new tunnel]" } else { "" },
            );
        })
        .await;
    client.close().await;
    let answered = report.visits.iter().filter(|v| v.status.is_some()).count();
    println!(
        "\n{} request(s), {} answered; files in {}",
        report.visits.len(),
        answered,
        out.display()
    );
    match report.outcome {
        Outcome::Finished => println!("the walk is complete"),
        Outcome::CapReached { unvisited } => println!(
            "stopped at the request limit; about {unvisited} planned path(s) were not visited (raise --max-requests)"
        ),
        Outcome::Stopped { why, unvisited } => {
            eprintln!(
                "STOPPED after {} request(s): {why}\nabout {unvisited} planned path(s) were not visited",
                report.visits.len()
            );
            if let Some(f) = &record {
                eprintln!("the wire record is in {}", f.display());
            }
            std::process::exit(1);
        }
    }
}
