//! The ClientHello must be byte for byte what the reference's `tls.py` builds (apart from the 32
//! random bytes). These tests read the first record off the wire and compare it with a byte
//! string written out by hand from the constants of `tls.py`; any accidental change fails.

use super::util::{Setup, TestRng, timed, unhex};
use crate::curve::rand_core::Rng;
use crate::tls::{Profile, TlsStream};
use tokio::io::AsyncReadExt;

/// The first record the client sends, read off the wire, and the random it must contain.
async fn first_record(setup: &Setup) -> (Vec<u8>, [u8; 32]) {
    let mut random = [0u8; 32];
    TestRng::new(setup.client_seed).fill_bytes(&mut random);
    let (client_end, mut server_end) = tokio::io::duplex(1 << 16);
    let config = setup.client_config();
    let connect = tokio::spawn(async move {
        // The handshake cannot finish (nobody answers); it only has to send its hello.
        let _ = TlsStream::connect(client_end, config).await;
    });
    let record = timed(async {
        let mut header = [0u8; 5];
        server_end.read_exact(&mut header).await.unwrap();
        let len = usize::from(u16::from_be_bytes([header[3], header[4]]));
        let mut body = vec![0u8; len];
        server_end.read_exact(&mut body).await.unwrap();
        [header.to_vec(), body].concat()
    })
    .await;
    drop(server_end);
    connect.await.unwrap();
    (record, random)
}

/// tls.py `_APP_CIPHERS` (lines 90-99) as 65 big-endian u16, in order, ending with 0x00FF.
const APP_CIPHERS_HEX: &str = "c030 c02c c028 c024 c014 c00a 00a5 00a3 00a1 009f 006b 006a 0069 0068 0039 0038 \
     0037 0036 c032 c02e c02a c026 c00f c005 009d 003d 0035 c02f c02b c027 c023 c013 c009 00a4 \
     00a2 00a0 009e 0067 0040 003f 003e 0033 0032 0031 0030 c031 c02d c029 c025 c00e c004 009c \
     003c 002f 0007 c012 c008 0016 0013 0010 000d c00d c003 000a 00ff";

/// tls.py `_APP_GROUPS` (lines 100-103), 14 entries.
const APP_GROUPS_HEX: &str =
    "0017 001d 0019 001c 001b 0018 001a 0016 000e 000d 000b 000c 0009 000a";

/// tls.py `_APP_SIGALGS` (lines 104-107), 15 entries.
const APP_SIGALGS_HEX: &str =
    "0601 0602 0603 0501 0502 0503 0401 0402 0403 0301 0302 0303 0201 0202 0203";

/// tls.py `_SIGALGS` (line 108), 6 entries.
const CONTROL_SIGALGS_HEX: &str = "0403 0503 0603 0401 0501 0601";

fn app_hello_expected(random: &[u8; 32]) -> Vec<u8> {
    let random_hex: String = random.iter().map(|b| format!("{b:02x}")).collect();
    let text = [
        // record header (tls.py line 273: version 0x0301 for the app profile): handshake, 0301,
        // length 513
        "16 0301 0201",
        // handshake header: ClientHello (1), length 509 (`_handshake_msg`, line 267)
        "01 0001fd",
        // client version 0x0303 (line 260)
        "0303",
        &random_hex,
        // empty session id (line 262)
        "00",
        // cipher suites: 130 bytes (line 263)
        "0082",
        APP_CIPHERS_HEX,
        // compression: one method, null (line 264)
        "01 00",
        // extensions: 338 bytes (line 265)
        "0152",
        // ec_point_formats, `_vec8(b"\x03\x00\x01\x02")` = 04 03 00 01 02 (line 239)
        "000b 0005 04 03 00 01 02",
        // supported_groups: 14 entries (line 240)
        "000a 001e 001c",
        APP_GROUPS_HEX,
        // signature_algorithms: 15 entries (line 241)
        "000d 0020 001e",
        APP_SIGALGS_HEX,
        // heartbeat, body 01 (line 242)
        "000f 0001 01",
        // padding, 250 zero bytes (line 243)
        "0015 00fa",
        &"00".repeat(250),
    ]
    .join(" ");
    unhex(&text)
}

#[tokio::test]
async fn app_client_hello_is_byte_exact() {
    let (record, random) = first_record(&Setup::new(Profile::App)).await;
    let expected = app_hello_expected(&random);
    assert_eq!(expected.len(), 5 + 513);
    assert_eq!(hex(&record), hex(&expected));
}

fn control_hello_expected(random: &[u8; 32], server_name: Option<&str>) -> Vec<u8> {
    let random_hex: String = random.iter().map(|b| format!("{b:02x}")).collect();
    // SNI (tls.py lines 255-257): extension 0, body = vec16(0x00 || vec16(name))
    let sni = server_name.map(|n| {
        let name_hex: String = n.bytes().map(|b| format!("{b:02x}")).collect();
        format!(
            "0000 {:04x} {:04x} 00 {:04x} {name_hex}",
            n.len() + 5,
            n.len() + 3,
            n.len()
        )
    });
    let extensions = [
        // signature_algorithms (line 249)
        "000d 000e 000c",
        CONTROL_SIGALGS_HEX,
        // supported_groups: P-256 only (line 250)
        "000a 0004 0002 0017",
        // ec_point_formats: uncompressed only (line 251)
        "000b 0002 01 00",
        // renegotiation_info, empty (line 252)
        "ff01 0001 00",
        // extended_master_secret (line 253)
        "0017 0000",
        sni.as_deref().unwrap_or(""),
        // signature_algorithms_cert (line 258)
        "0032 000e 000c",
        CONTROL_SIGALGS_HEX,
    ]
    .join(" ");
    let ext_len = unhex(&extensions).len();
    // body: version, random, empty session id, ciphers [0xC02C, 0xC02B] (line 247 reversed),
    // compression null, extensions
    let body_len = 2 + 32 + 1 + 2 + 4 + 2 + 2 + ext_len;
    let text = format!(
        // record version 0x0303 for the control profile (line 273)
        "16 0303 {:04x} 01 {:06x} 0303 {random_hex} 00 0004 c02c c02b 01 00 {:04x} {extensions}",
        body_len + 4,
        body_len,
        ext_len
    );
    unhex(&text)
}

#[tokio::test]
async fn control_client_hello_is_byte_exact_with_server_name() {
    let (record, random) = first_record(&Setup::new(Profile::Control)).await;
    let expected = control_hello_expected(&random, Some("relay.example.test"));
    assert_eq!(hex(&record), hex(&expected));
}

#[tokio::test]
async fn control_client_hello_is_byte_exact_without_server_name() {
    // The Python leaves SNI out when it has no name; so do we.
    let mut setup = Setup::new(Profile::Control);
    setup.client_has_identity = false;
    let mut random = [0u8; 32];
    TestRng::new(setup.client_seed).fill_bytes(&mut random);
    let (client_end, mut server_end) = tokio::io::duplex(1 << 16);
    let config =
        crate::tls::TlsConfig::new(Profile::Control, crate::tls::PeerPolicy::AcceptAndReport)
            .with_rng(TestRng::new(setup.client_seed));
    let task = tokio::spawn(async move {
        let _ = TlsStream::connect(client_end, config).await;
    });
    let mut header = [0u8; 5];
    timed(server_end.read_exact(&mut header)).await.unwrap();
    let mut body = vec![0u8; usize::from(u16::from_be_bytes([header[3], header[4]]))];
    timed(server_end.read_exact(&mut body)).await.unwrap();
    drop(server_end);
    task.await.unwrap();
    assert_eq!(
        hex(&[header.to_vec(), body].concat()),
        hex(&control_hello_expected(&random, None))
    );
}

#[tokio::test]
async fn app_hello_ignores_a_server_name() {
    // The app's hello has no SNI extension, so a name given for it changes nothing.
    let mut setup = Setup::new(Profile::App);
    setup.client_has_identity = false;
    let (plain, _) = first_record(&setup).await;
    let (client_end, mut server_end) = tokio::io::duplex(1 << 16);
    let config = setup
        .client_config()
        .with_server_name("ignored.example.test");
    let task = tokio::spawn(async move {
        let _ = TlsStream::connect(client_end, config).await;
    });
    let mut got = vec![0u8; plain.len()];
    timed(server_end.read_exact(&mut got)).await.unwrap();
    drop(server_end);
    task.await.unwrap();
    assert_eq!(got, plain);
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
