//! "The controller is not on the relay right now" is normal (it drops off for a minute or two
//! every few hours) and is logged at info level, not as a warning. Its own program because it
//! installs a log subscriber (see `log_secrets.rs`).

use danfoss_link::pairing::{PairingOptions, pair};
use danfoss_link::testing::{FakeGrid, GridConfig};
use danfoss_link::{Client, ClientOptions, Error, RelayOptions, Timeouts};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing_subscriber::fmt::MakeWriter;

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
async fn a_controller_that_is_not_on_the_relay_is_info_not_a_warning() {
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(capture.clone())
        .without_time()
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
    let relay = RelayOptions {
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
    };
    let creds = pair(
        "0012-3456-7890",
        "Test App",
        &PairingOptions {
            relay: relay.clone(),
        },
    )
    .await
    .unwrap();
    capture.0.lock().unwrap().clear();
    grid.set(|s| s.peer_not_available = true);
    let options = ClientOptions {
        relay,
        ..ClientOptions::default()
    };
    let err = Client::connect(creds, options).await.err().unwrap();
    assert!(matches!(err, Error::PeerNotAvailable(_)), "{err}");
    let log = String::from_utf8_lossy(&capture.0.lock().unwrap()).into_owned();
    assert!(
        log.lines()
            .any(|l| l.contains("INFO") && l.contains("not on the relay")),
        "{log}"
    );
    assert!(
        !log.lines()
            .any(|l| l.contains("WARN") || l.contains("ERROR")),
        "{log}"
    );
}
