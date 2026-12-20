//! `run`: the bridge as a program. It loads the credentials, starts the [`Bridge`] (the
//! controller's side) and the MQTT side: [`live::check`] on a connection without a last will,
//! then [`live::run`] on a connection with it. On a stop signal it ends both: the task closes the
//! tunnel to the controller with a `close_notify`, and the bridge says `offline` on its status
//! topic before it disconnects.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use crabode_mqtt::entities::{Entities, EntitiesOwner};
use crabode_mqtt::{Client, Connect, Options, Tcp};
use danfoss_link::credentials::CredentialsError;
use danfoss_link::{Credentials, RelayOptions};

use crate::bridge::{Bridge, Config, Timing};
use crate::cli::RunSettings;
use crate::live::{self, MqttError, MqttSide};

/// Why `run` could not start or ended with an error.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The credentials file could not be used. The message never holds the key.
    #[error("{0}")]
    Credentials(String),
    /// The MQTT connection could not be set up.
    #[error("the MQTT connection could not be set up: {0}")]
    Mqtt(String),
    /// The MQTT side ended.
    #[error(transparent)]
    Live(#[from] MqttError),
}

/// Loads the credentials file. A problem with the content is described without the content:
/// the messages of the parser may quote what it could not read, and that is the key.
///
/// # Errors
///
/// The file cannot be read, has another version, or is not valid.
pub fn load_credentials(path: &Path) -> Result<Credentials, RunError> {
    let shown = path.display();
    Credentials::load(path).map_err(|error| {
        RunError::Credentials(match error {
            CredentialsError::Io { source, .. } => {
                format!("cannot read the credentials file {shown}: {source}")
            }
            CredentialsError::Version { found } => format!(
                "the credentials file {shown} has version {found}, which this program does not \
                 understand"
            ),
            _ => format!(
                "the credentials file {shown} is not valid (the details are left out, in case \
                 they quote the key; pair again if it was damaged)"
            ),
        })
    })
}

/// Four random bytes in hex, or `None` when the system has no randomness to give.
fn random_part() -> Option<String> {
    let mut random = [0u8; 4];
    getrandom::fill(&mut random).ok()?;
    Some(hex::encode(random))
}

/// A mark for the owner topic: the client id and a random part for this run.
fn owner_mark(client_id: &str) -> String {
    random_part().map_or_else(
        || client_id.to_owned(),
        |part| format!("{client_id} {part}"),
    )
}

/// The client id of the connection that checks for another bridge: never the id of a running
/// bridge, so that the broker does not end that bridge's connection for it.
fn check_client_id(client_id: &str) -> String {
    let part = random_part().unwrap_or_else(|| "0".to_owned());
    format!("{client_id}-check-{part}")
}

/// Runs the bridge until a stop signal (SIGTERM, SIGINT), then shuts down cleanly.
///
/// # Errors
///
/// See [`RunError`].
pub async fn run(settings: RunSettings) -> Result<(), RunError> {
    let credentials = load_credentials(&settings.credentials)?;
    let connector = Tcp::new(settings.broker.clone());
    let relay = settings.relay.clone().map(|addrs| {
        let mut relay = crate::bridge::client_options(false, None).relay;
        relay.addrs = addrs;
        relay
    });
    tracing::info!(
        broker = settings.broker,
        prefix = settings.naming.prefix(),
        read_only = settings.read_only,
        poll_seconds = settings.poll.as_secs(),
        "danfoss-link-bridge {} starting",
        env!("CARGO_PKG_VERSION")
    );
    if settings.read_only {
        tracing::warn!(
            "read-only (DANFOSS_READ_ONLY): the controller is only read, every command is refused"
        );
    }
    run_until(settings, credentials, relay, connector, stop_signal()).await
}

/// [`run`] with the parts given: the credentials, the relay (`None`: the vendor's), the way to
/// the broker, and what stops it.
///
/// # Errors
///
/// See [`RunError`].
pub async fn run_until(
    settings: RunSettings,
    credentials: Credentials,
    relay: Option<RelayOptions>,
    connector: impl Connect,
    stop: impl Future<Output = ()>,
) -> Result<(), RunError> {
    let bridge = Bridge::with_credentials(
        credentials,
        relay,
        Config {
            read_only: settings.read_only,
            timing: Timing::new(settings.poll),
        },
    );
    serve(&bridge, &settings, connector, stop).await
}

/// The MQTT side next to a running bridge, until `stop`; then the bridge is shut down.
///
/// # Errors
///
/// See [`RunError`].
pub async fn serve(
    bridge: &Bridge,
    settings: &RunSettings,
    connector: impl Connect,
    stop: impl Future<Output = ()>,
) -> Result<(), RunError> {
    let naming = settings.naming.clone();
    let builder = Entities::builder(format!("{}/bridge", naming.prefix()))
        .availability_topic(naming.status_topic())
        .discovery_prefix(settings.discovery_prefix.clone());
    let options = |client_id: String| {
        let options = Options::new(client_id);
        match &settings.user {
            Some(user) => {
                options.credentials(user.clone(), settings.password.clone().unwrap_or_default())
            }
            None => options,
        }
    };
    let connector = Arc::new(connector);
    let mark = owner_mark(&settings.client_id);
    tokio::pin!(stop);
    let checker = Client::start(
        Arc::clone(&connector),
        options(check_client_id(&settings.client_id)),
    )
    .map_err(|error| RunError::Mqtt(error.to_string()))?;
    let checked = tokio::select! {
        checked = live::check(&checker, &naming, &mark) => Some(checked),
        () = &mut stop => None,
    };
    if let Err(error) = checker.shutdown(None).await {
        tracing::debug!("the check's connection did not close cleanly: {error}");
    }
    drop(checker);
    let checked_owner = match checked {
        Some(Ok(mark)) => mark,
        Some(Err(error)) => {
            bridge.shutdown().await;
            return Err(error.into());
        }
        None => {
            tracing::info!("stopping");
            bridge.shutdown().await;
            return Ok(());
        }
    };
    let client = Client::start(
        connector,
        builder.options(options(settings.client_id.clone())),
    )
    .map_err(|error| RunError::Mqtt(error.to_string()))?;
    let owner: tokio::sync::Mutex<Option<EntitiesOwner>> = tokio::sync::Mutex::new(None);
    let side = MqttSide {
        client: client.clone(),
        entities: builder,
        naming: naming.clone(),
        mark,
        checked_owner,
    };
    let result = {
        let live = live::run(bridge, side, &owner);
        tokio::pin!(live);
        tokio::select! {
            result = &mut live => result.map_err(RunError::from),
            () = &mut stop => {
                tracing::info!("stopping");
                Ok(())
            }
        }
    };
    bridge.shutdown().await;
    let attached = owner.lock().await.take();
    let farewell = match attached {
        Some(owner) => owner.shutdown().await,
        None => client.shutdown(None).await,
    };
    if let Err(error) = farewell {
        tracing::warn!("could not say offline to the broker: {error}");
    }
    drop(client);
    result
}

/// Waits for SIGINT (Ctrl-C) or, on Unix, SIGTERM.
pub async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
