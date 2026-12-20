//! The default log filter shows the bridge's own lines at `info` and the client's from `warn`.
//! A test binary of its own, so that its subscriber is the only one.

use std::sync::{Arc, Mutex};

use danfoss_link_bridge::cli::DEFAULT_LOG;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn the_default_filter_shows_the_bridges_info_and_the_clients_warnings() {
    let captured = Captured::default();
    let writer = captured.clone();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(DEFAULT_LOG))
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .init();

    tracing::info!(target: "danfoss_link_bridge::app", "bridge info");
    tracing::debug!(target: "danfoss_link_bridge::app", "bridge debug");
    tracing::info!(target: "danfoss_link::relay", "client info");
    tracing::warn!(target: "danfoss_link::relay", "client warning");
    tracing::info!(target: "crabode_mqtt::session", "mqtt info");

    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("bridge info"), "{log}");
    assert!(!log.contains("bridge debug"), "{log}");
    assert!(!log.contains("client info"), "{log}");
    assert!(log.contains("client warning"), "{log}");
    assert!(log.contains("mqtt info"), "{log}");
}
