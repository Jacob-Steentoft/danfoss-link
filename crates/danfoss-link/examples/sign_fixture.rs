//! Prints a deterministic ECDSA signature (DER, hex) for a private key, a hash and a message.
//! Only used when the OpenSSL test fixtures are made (see `tests/fixtures/README.md`):
//!
//! `cargo run -q --example sign_fixture -- <private key hex> <sha256|sha384> <message hex>`

use danfoss_link::curve::{HashAlg, PrivateKey};

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("hex digits"))
        .collect()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [key, alg, message] = args.as_slice() else {
        eprintln!("usage: sign_fixture <private key hex> <sha256|sha384> <message hex>");
        std::process::exit(2);
    };
    let alg = match alg.as_str() {
        "sha256" => HashAlg::Sha256,
        "sha384" => HashAlg::Sha384,
        other => {
            eprintln!("unknown hash {other}");
            std::process::exit(2);
        }
    };
    let key = PrivateKey::from_be_bytes(&unhex(key)).expect("a valid private key");
    let signature = key.sign(alg, &unhex(message));
    let hex: String = signature.iter().map(|b| format!("{b:02x}")).collect();
    println!("{hex}");
}
