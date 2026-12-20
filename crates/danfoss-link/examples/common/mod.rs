//! Shared by the `pair`, `rooms` and `relay_probe` examples: where the log goes, and the wire
//! recorder. (Included with `#[path = "common/mod.rs"] mod common;`.)
#![allow(dead_code)]

use danfoss_link::WireRecorder;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tracing::field::{Field, Visit};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;

/// The steps that failed so far, as the library reported them ("FAILED while ...").
#[derive(Clone, Default)]
pub struct Failures(Arc<Mutex<Vec<String>>>);

impl Failures {
    /// What went wrong, in order.
    pub fn all(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: tracing::Subscriber> Layer<S> for Failures {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        let mut m = Message(String::new());
        event.record(&mut m);
        if m.0.starts_with("FAILED while") {
            self.0.lock().unwrap().push(m.0);
        }
    }
}

/// Log to stderr with timestamps: INFO, or DEBUG with `verbose`; `RUST_LOG` overrides both.
/// Returns what the library reports as failed steps, for the end-of-run summary.
pub fn init_logging(verbose: bool) -> Failures {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new(if verbose {
            "warn,danfoss_link=debug"
        } else {
            "warn,danfoss_link=info"
        })
    });
    let failures = Failures::default();
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .with_filter(filter),
        )
        .with(failures.clone())
        .init();
    failures
}

/// Switch the wire recorder on if `--record` was given. A file that exists is never replaced.
pub fn open_recorder(path: &Option<PathBuf>) -> Result<Option<WireRecorder>, String> {
    match path {
        None => Ok(None),
        Some(p) => WireRecorder::create(p)
            .map(Some)
            .map_err(|e| format!("cannot create the record file {}: {e}", p.display())),
    }
}
