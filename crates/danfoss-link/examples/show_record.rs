//! Read a wire record (written by `pair`, `rooms` or `relay_probe` with `--record FILE`) and
//! print a timeline of what happened on the wire.
//!
//! ```text
//! cargo run --example show_record -- record.jsonl
//! ```
//!
//! The unencrypted part is decoded: the plain routing frames, the TLS handshake (what we offered,
//! what the other side chose, its certificates, the key exchange) and alerts, named. Alerts,
//! errors and anything unreadable are marked `!!` and listed again at the end. After a
//! `ChangeCipherSpec` a direction is only "encrypted record, N bytes". The decoding itself is in
//! the library (`danfoss_link::diag`).

use danfoss_link::diag;

const USAGE: &str = "\
show_record: print a readable timeline of a wire record file

USAGE:
    show_record <FILE>

FILE is what `pair`, `rooms` or `relay_probe` wrote with --record.";

fn main() {
    let mut file = None;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            other if other.starts_with('-') => {
                eprintln!("unknown option {other}\n\n{USAGE}");
                std::process::exit(2);
            }
            other if file.is_none() => file = Some(other.to_owned()),
            _ => {
                eprintln!("only one file is accepted\n\n{USAGE}");
                std::process::exit(2);
            }
        }
    }
    let Some(file) = file else {
        eprintln!("a file is required\n\n{USAGE}");
        std::process::exit(2);
    };
    // Lossy: a damaged file still shows what it can.
    let text = match std::fs::read(&file) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => {
            eprintln!("cannot read {file}: {e}");
            std::process::exit(1);
        }
    };
    print!("{}", diag::render(&diag::decode(&text)));
}
