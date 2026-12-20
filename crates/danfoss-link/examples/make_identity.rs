//! Prints an identity (certificate PEM, then the key as SEC1 PEM, then the key as PKCS#8 PEM) for
//! a given private key, serial number and time. Only used to make the test fixtures
//! (`tests/fixtures/README.md`); the arguments make the output repeatable.
//!
//! `cargo run -q --example make_identity -- <private key hex> <serial> <unix seconds> <common name>`

use danfoss_link::{cert::Identity, curve::PrivateKey};

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).expect("hex digits"))
        .collect()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [key, serial, now, cn] = args.as_slice() else {
        eprintln!("usage: make_identity <private key hex> <serial> <unix seconds> <common name>");
        std::process::exit(2);
    };
    let key = PrivateKey::from_be_bytes(&unhex(key)).expect("a valid private key");
    let identity = Identity::from_key(
        key,
        cn,
        serial.parse().expect("serial is a number"),
        now.parse().expect("time is a number"),
    )
    .expect("certificate can be built");
    print!("{}", identity.cert_pem());
    print!("{}", *identity.key_pem());
    print!("{}", *identity.key_pem_pkcs8());
}
