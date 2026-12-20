//! The subcommands besides `run`: `pair`, `rooms`, `survey` and `control`. Each returns the
//! exit code of the program.

pub mod control;

use std::path::{Path, PathBuf};

use danfoss_link::pairing::{PairingError, PairingOptions, pair as pair_with};
use danfoss_link::survey::{self, Options as SurveyOptions, Outcome, Walk};
use danfoss_link::{Client, ClientOptions, Credentials, RelayOptions, relay};
use sha2::{Digest, Sha256};

use crate::addon::code_not_tried;
use crate::app::load_credentials;
use crate::cli::{ControllerArgs, PairArgs, RoomsArgs, SurveyArgs, relay_addrs};

/// The exit code for a mistake in the arguments.
pub const USAGE_ERROR: i32 = 2;

/// Relay options with the addresses of `--relay` / `DANFOSS_RELAY`, or the vendor's.
fn relay_options(relay: Option<&str>) -> Result<RelayOptions, String> {
    let mut options = RelayOptions::default();
    match relay_addrs(relay).map_err(|error| error.to_string())? {
        Some(addrs) => options.addrs = addrs,
        None => eprintln!(
            "using the vendor's relay addresses: {:?}",
            relay::default_relay_addrs()
        ),
    }
    Ok(options)
}

/// A read-only client of the controller.
fn read_only_client(args: &ControllerArgs) -> Result<(Credentials, ClientOptions), (i32, String)> {
    let credentials = load_credentials(&args.credentials).map_err(|e| (1, e.to_string()))?;
    let relay = relay_options(args.relay.as_deref()).map_err(|e| (USAGE_ERROR, e))?;
    Ok((
        credentials,
        ClientOptions {
            read_only: true,
            relay,
            ..ClientOptions::default()
        },
    ))
}

/// `pair`: pairs with the controller and writes the credentials file.
pub async fn pair(args: &PairArgs) -> i32 {
    if args.out.exists() && !args.force {
        eprintln!(
            "pair: {} exists already: it may be the key to a controller. Use --force to replace \
             it",
            args.out.display()
        );
        return USAGE_ERROR;
    }
    let relay = match relay_options(args.relay.as_deref()) {
        Ok(relay) => relay,
        Err(error) => {
            eprintln!("pair: {error}");
            return USAGE_ERROR;
        }
    };
    println!(
        "Pairing as {:?}. A pairing code is used up by any attempt that reaches the controller, \
         also one that fails: after a failure, get a new code from the controller's screen.",
        args.name
    );
    let credentials = match pair_with(&args.code, &args.name, &PairingOptions { relay }).await {
        Ok(credentials) => credentials,
        Err(error) => {
            eprintln!("pairing failed: {error}");
            eprintln!("{}", pairing_advice(&error));
            return 1;
        }
    };
    match save(&credentials, &args.out, args.force) {
        Ok(written) => {
            println!(
                "Paired with the controller. The credentials are in {}",
                written.display()
            );
            println!(
                "  controller key: SHA-256 of its public key info {}",
                hex::encode(Sha256::digest(credentials.controller_spki()))
            );
            println!(
                "Keep this file private: it is the key to the heating. Point \
                 DANFOSS_CREDENTIALS_FILE at it."
            );
            0
        }
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

/// What to do after a failed pairing: whether the code is used up depends on whether anything
/// reached the relay.
#[must_use]
pub fn pairing_advice(error: &PairingError) -> &'static str {
    if code_not_tried(error) {
        "This code was not sent; it can still be used."
    } else {
        "The code may have been used up: get a new one from the controller's screen before \
         trying again."
    }
}

/// Saves the credentials (mode 600 on Unix). Without `force` an existing file is never replaced,
/// not even one that appeared during the pairing: the credentials then go to a file next to it.
fn save(credentials: &Credentials, out: &Path, force: bool) -> Result<PathBuf, String> {
    let saved = if force {
        credentials.save(out)
    } else {
        credentials.save_new(out)
    };
    let Err(error) = saved else {
        return Ok(out.to_owned());
    };
    eprintln!(
        "paired, but the credentials could not be saved to {}: {error}",
        out.display()
    );
    let mut random = [0u8; 4];
    getrandom::fill(&mut random).map_err(|e| format!("no random numbers: {e}"))?;
    let mut other = out.to_owned().into_os_string();
    other.push(format!(".paired-{}", hex::encode(random)));
    let other = PathBuf::from(other);
    credentials
        .save_new(&other)
        .map_err(|e| format!("and the other file {} failed too: {e}", other.display()))?;
    Ok(other)
}

fn temperature(t: Option<f64>) -> String {
    t.map_or_else(|| "-".to_owned(), |t| format!("{t:.1}"))
}

/// `rooms`: lists the rooms of the controller (reads only).
pub async fn rooms(args: &RoomsArgs) -> i32 {
    let (credentials, options) = match read_only_client(&args.controller) {
        Ok(client) => client,
        Err((code, error)) => {
            eprintln!("rooms: {error}");
            return code;
        }
    };
    let result = async {
        let mut client = Client::connect(credentials, options).await?;
        let rooms = client.rooms().await;
        client.close().await;
        rooms
    }
    .await;
    let rooms = match result {
        Ok(rooms) => rooms,
        Err(error) => {
            eprintln!("could not read the rooms: {error}");
            return 1;
        }
    };
    if args.json {
        for room in &rooms {
            println!("{}", room.raw);
        }
        return 0;
    }
    println!("{} rooms", rooms.len());
    println!(
        "{:>3}  {:<20} {:<20} {:>7} {:>8} {:>11}  {:<10} {:<10} heating",
        "id", "name", "slug", "now", "setpoint", "range", "regulation", "state"
    );
    for r in &rooms {
        println!(
            "{:>3}  {:<20} {:<20} {:>7} {:>8} {:>11}  {:<10} {:<10} {}",
            r.id,
            r.name,
            crate::ids::slug(&r.name),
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
    0
}

/// `survey`: saves the answer of every readable path (reads only). The terminal shows only the
/// shape of each answer, never a value.
pub async fn survey(args: &SurveyArgs) -> i32 {
    let options = SurveyOptions {
        overwrite: args.overwrite,
        pause: std::time::Duration::from_millis(args.pause_ms),
        max_requests: args.max_requests,
        ..SurveyOptions::default()
    };
    if let Err(error) = survey::prepare_dir(&args.out, options.overwrite) {
        eprintln!("survey: {error}");
        return USAGE_ERROR;
    }
    let (credentials, client_options) = match read_only_client(&args.controller) {
        Ok(client) => client,
        Err((code, error)) => {
            eprintln!("survey: {error}");
            return code;
        }
    };
    let client = Client::new(credentials, client_options);
    let walk = match Walk::new(client, args.out.clone(), options) {
        Ok(walk) => walk,
        Err(error) => {
            eprintln!("survey: {error}");
            return USAGE_ERROR;
        }
    };
    println!("saving into {}", args.out.display());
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
        args.out.display()
    );
    match report.outcome {
        Outcome::Finished => {
            println!("the walk is complete");
            0
        }
        Outcome::CapReached { unvisited } => {
            println!(
                "stopped at the request limit; about {unvisited} planned path(s) were not \
                 visited (raise --max-requests)"
            );
            0
        }
        Outcome::Stopped { why, unvisited } => {
            eprintln!(
                "STOPPED after {} request(s): {why}\nabout {unvisited} planned path(s) were not \
                 visited",
                report.visits.len()
            );
            1
        }
    }
}
