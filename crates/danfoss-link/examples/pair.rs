//! Pair with a Danfoss Link controller using the code on its display, and save the credentials.
//!
//! ```text
//! cargo run --example pair -- --code 1234-5678-9012 --out credentials.json
//! ```
//!
//! The file holds the private key of this "app": keep it private (it is written with mode 0600 on
//! Unix). Without `--relay` the vendor's four relay addresses are used; with it (repeatable) only
//! those, which is how this is tried against the fake (`fake_grid`).
//!
//! What happens is logged to stderr (`--verbose` for more detail). **`--record <FILE>`** also
//! writes every byte of every TCP connection (below TLS) to FILE, so that a refusal can be
//! understood afterwards (`cargo run --example show_record -- FILE`). The pairing code is never
//! logged or recorded.

#[path = "common/mod.rs"]
mod common;

use danfoss_link::pairing::{PairingOptions, pair};
use danfoss_link::{RelayOptions, relay};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::path::PathBuf;

const USAGE: &str = "\
pair: pair with a Danfoss Link controller and write a credentials file

USAGE:
    pair --code <CODE> --out <FILE> [OPTIONS]

OPTIONS:
    --code <CODE>      the pairing code shown on the controller (remote pairing; not 0000...)
    --out <FILE>       where to write the credentials (refuses to replace a file unless --force)
    --name <NAME>      the name this app gets on the controller [default: Home Assistant]
    --relay <ADDR>     a relay address HOST:PORT (IP address), repeatable; replaces the vendor's
    --force            replace an existing credentials file
    --verbose          log in more detail (DEBUG); RUST_LOG overrides
    --record <FILE>    write every byte sent and received (below TLS) to FILE, as JSON lines.
                       Refuses to replace an existing file. Read it with `show_record`.
    -h, --help         show this text";

fn die(message: &str) -> ! {
    eprintln!("pair: {message}\n\n{USAGE}");
    std::process::exit(2);
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let (mut code, mut out, mut name) = (None, None, "Home Assistant".to_owned());
    let (mut relays, mut force) = (Vec::<SocketAddr>::new(), false);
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
            "--code" => code = Some(value("--code")),
            "--out" => out = Some(PathBuf::from(value("--out"))),
            "--name" => name = value("--name"),
            "--relay" => relays.push(
                value("--relay")
                    .parse()
                    .unwrap_or_else(|_| die("--relay must look like 127.0.0.1:443")),
            ),
            "--force" => force = true,
            "--verbose" | "-v" => verbose = true,
            "--record" => record = Some(PathBuf::from(value("--record"))),
            other => die(&format!("unknown option {other}")),
        }
    }
    let code = code.unwrap_or_else(|| die("--code is required"));
    let out = out.unwrap_or_else(|| die("--out is required"));
    if out.exists() && !force {
        die(&format!(
            "{} exists already (use --force to replace it)",
            out.display()
        ));
    }
    let failures = common::init_logging(verbose);
    let mut options = PairingOptions {
        relay: RelayOptions::default(),
    };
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

    println!(
        "This will pair as {name:?} using the code you gave, through {}, and write the \
         credentials to {} if it works. The code is used ONCE: a failed attempt may use it up.{}",
        if options.relay.addrs == relay::default_relay_addrs() {
            "the vendor's relay"
        } else {
            "the relay addresses you gave"
        },
        out.display(),
        match &record {
            Some(f) => format!(" Every byte on the wire is recorded to {}.", f.display()),
            None => " Nothing is recorded (use --record FILE to record the bytes).".to_owned(),
        }
    );
    println!("pairing as {name:?} ...");
    let credentials = match pair(&code, &name, &options).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("pairing failed: {e}");
            eprintln!();
            eprintln!("What to send back (none of this is secret):");
            let steps = failures.all();
            match steps.last() {
                Some(step) => eprintln!("  the step that failed: {step}"),
                None => eprintln!("  the step that failed: (none was logged; see the error)"),
            }
            if steps.len() > 1 {
                eprintln!("  all failed steps, in order:");
                for s in &steps {
                    eprintln!("    {s}");
                }
            }
            eprintln!("  the error: {e:?}");
            match &record {
                Some(f) => eprintln!(
                    "  the wire record: {} (read it with: cargo run --example show_record -- {})",
                    f.display(),
                    f.display()
                ),
                None => eprintln!("  the wire record: none (run again with --record FILE)"),
            }
            eprintln!("  and the log above (stderr).");
            eprintln!("The pairing code may have been used up; check the controller's display.");
            std::process::exit(1);
        }
    };
    // Nothing was written before this point. Without --force an existing file is never replaced,
    // not even one that appeared while we were pairing.
    let saved = if force {
        credentials.save(&out)
    } else {
        credentials.save_new(&out)
    };
    let mut written_to = out.clone();
    if let Err(e) = saved {
        eprintln!(
            "paired, but the credentials could not be saved to {}: {e}",
            out.display()
        );
        // The controller has accepted this identity: do not lose it. Try a file of another name.
        let mut random = [0u8; 4];
        getrandom::fill(&mut random).expect("random numbers");
        let mut other = out.clone().into_os_string();
        other.push(format!(".paired-{}", hex::encode(random)));
        written_to = PathBuf::from(other);
        if let Err(e) = credentials.save_new(&written_to) {
            eprintln!(
                "and the other file {} failed too: {e}",
                written_to.display()
            );
            std::process::exit(1);
        }
        eprintln!("the credentials are in {} instead", written_to.display());
    }
    tracing::info!(
        "stored: the credentials (our private key and certificate, the controller's peer ID and public key) are in {}",
        written_to.display()
    );
    println!("paired. credentials written to {}", written_to.display());
    println!("  controller peer ID: {}", credentials.controller_peer_id());
    println!(
        "  controller key:     SHA-256 of its public key info {}",
        hex::encode(Sha256::digest(credentials.controller_spki()))
    );
    println!("  our peer ID:        {}", credentials.identity().peer_id());
}
