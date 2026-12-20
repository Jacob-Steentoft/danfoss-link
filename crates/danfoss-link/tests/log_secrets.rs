//! The log of a full pairing and a read holds no secret. This is a test of its own (its own
//! program) because it installs a log subscriber, and tracing remembers, process-wide, which log
//! calls were seen with no subscriber installed.

use danfoss_link::pairing::{PairingOptions, pair};
use danfoss_link::testing::{FakeGrid, GridConfig};
use danfoss_link::{Client, ClientOptions, RelayOptions, Timeouts};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing_subscriber::fmt::MakeWriter;

/// Letters that are not hex digits, so that the logs' many hex values and digits cannot contain
/// a piece of the code by chance (digits like "67890" do, now and then).
const CODE: &str = "0012-gqzx-wvkpy";

fn relay_for(grid: &FakeGrid) -> RelayOptions {
    RelayOptions {
        addrs: vec![grid.relay_addr()],
        timeouts: Timeouts {
            connect: Duration::from_secs(5),
            tls_handshake: Duration::from_secs(10),
            control_reply: Duration::from_secs(5),
            routing_step: Duration::from_secs(5),
            request: Duration::from_secs(10),
            ping_reply: Duration::from_secs(2),
        },
        ..RelayOptions::default()
    }
}

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Capture {
    type Writer = CaptureWriter;
    fn make_writer(&'a self) -> CaptureWriter {
        CaptureWriter(self.0.clone())
    }
}

#[tokio::test]
async fn the_log_of_a_pairing_holds_no_secret() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(capture.clone())
        .without_time()
        .with_ansi(false)
        .finish();
    // A current-thread runtime runs every task of this test (the fake grid's too) on this thread.
    let _guard = tracing::subscriber::set_default(subscriber);

    let grid = FakeGrid::start(GridConfig {
        pairing_code: CODE.into(),
        ..GridConfig::default()
    })
    .await
    .unwrap();
    let creds = pair(
        CODE,
        "Test App",
        &PairingOptions {
            relay: relay_for(&grid),
        },
    )
    .await
    .unwrap();
    let mut client = Client::connect(
        creds.clone(),
        ClientOptions {
            relay: relay_for(&grid),
            ..ClientOptions::default()
        },
    )
    .await
    .unwrap();
    client.rooms().await.unwrap();
    client.close().await;

    // Only the client's own lines: the fake grid (target `danfoss_link::testing`) is the other
    // side and knows the code, as a controller does.
    let everything = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let log: String = everything
        .lines()
        .filter(|l| !l.contains("danfoss_link::testing"))
        .map(|l| format!("{l}\n"))
        .collect();
    assert!(
        log.contains("pairing message sent: tag 5 (proof)"),
        "the log is there: {log}"
    );
    assert!(log.contains("the controller's proof matches ours"), "{log}");

    // The code, its password part, its pair ID.
    for secret in [
        "0012-gqzx-wvkpy",
        "0012gqzx",
        "gqzxwvkpy",
        "wvkpy",
        "0012gqz",
    ] {
        assert!(!log.contains(secret), "{secret:?} is in the log:\n{log}");
    }
    // The private key, as PEM and as its base64 body.
    let pem = creds.identity().key_pem();
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    assert!(body.len() > 40);
    for line in pem.lines().filter(|l| !l.starts_with("-----")) {
        assert!(
            !log.contains(line),
            "a line of the private key is in the log"
        );
    }
    assert!(!log.contains(&body) && !log.contains("PRIVATE KEY"));
    // The proof and any other long hex string: the only ones allowed are the SHA-256 values
    // that the log names as such (certificate keys), 64 hex digits each.
    let bytes = log.as_bytes();
    let mut i = 0;
    let mut fingerprints = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_hexdigit() && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_hexdigit() {
                j += 1;
            }
            if j - i >= 24 && !bytes[j..].first().is_some_and(u8::is_ascii_alphanumeric) {
                let before = &log[i.saturating_sub(8)..i];
                assert!(
                    j - i == 64 && before.ends_with("SHA-256 "),
                    "an unexplained hex string of {} digits in the log: {}",
                    j - i,
                    &log[i..j]
                );
                fingerprints += 1;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    assert!(fingerprints >= 4, "the certificate fingerprints are logged");
}
