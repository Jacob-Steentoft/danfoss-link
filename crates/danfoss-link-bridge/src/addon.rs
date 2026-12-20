//! `addon`: the bridge as a Home Assistant app (add-on). The Supervisor starts the container with
//! the user's options in `/data/options.json`, and the path of the app's Unix socket to its API in
//! `SUPERVISOR_SOCKET` (Supervisor 2026.11 and later) or a token in `SUPERVISOR_TOKEN`; this
//! reads the options, pairs once with the code from the options when there is no credentials file
//! yet, asks the Supervisor for the MQTT broker (`GET /services/mqtt`: over the socket without a
//! token when there is one, on Unix, otherwise over TCP at `http://supervisor` with the token) and
//! runs the bridge with those settings.
//!
//! A pairing code is tried at most once: a hash of it is written to `/data/used-pairing-codes`
//! before the attempt, and a code found there is refused without contacting the relay.
//!
//! When the add-on is not paired and cannot pair (no code, a code that cannot be used, a failed
//! pairing), it logs what to do once and then waits for the stop signal, and ends with exit code
//! 0: a restart with the same options would only say the same.

use std::collections::HashSet;
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Args;
use danfoss_link::pairing::{PairingError, PairingOptions, pair, parse_pairing_code};
use danfoss_link::{Credentials, RelayOptions};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::app;
use crate::cli::{
    ControllerArgs, DEFAULT_CLIENT_ID, DEFAULT_LOG, DEFAULT_POLL_SECONDS, MIN_POLL_SECONDS,
    RunArgs, RunSettings, SettingsError, relay_addrs,
};
use crate::ids::{DEFAULT_DEVICE_NAME, DEFAULT_DISCOVERY_PREFIX, DEFAULT_TOPIC_PREFIX};

/// The name the bridge gets on the controller when `app_name` is not set.
pub const DEFAULT_APP_NAME: &str = "Home Assistant";
/// The file in the data folder that holds the credentials.
pub const CREDENTIALS_FILE: &str = "credentials.json";
/// The file in the data folder that holds a hash of every pairing code tried.
pub const USED_CODES_FILE: &str = "used-pairing-codes";
/// How long the Supervisor has to answer.
const SUPERVISOR_TIMEOUT: Duration = Duration::from_secs(15);
/// The largest answer read from the Supervisor.
const MAX_ANSWER: u64 = 256 * 1024;

/// The settings of `addon`. The Supervisor sets none of them: the defaults are its paths.
#[derive(Clone, Args)]
pub struct AddonArgs {
    /// The app's data folder: `options.json` from the Supervisor, the credentials file and the
    /// hashes of the pairing codes tried.
    #[arg(
        long,
        env = "DANFOSS_ADDON_DATA",
        default_value = "/data",
        value_name = "DIR"
    )]
    pub data_dir: PathBuf,
    /// The address of the Supervisor's API over TCP (plain HTTP), used with `SUPERVISOR_TOKEN`.
    #[arg(
        long,
        env = "DANFOSS_SUPERVISOR_URL",
        default_value = "http://supervisor",
        value_name = "URL"
    )]
    pub supervisor_url: String,
    /// The token the Supervisor gives the app (only from the environment).
    #[arg(long, env = "SUPERVISOR_TOKEN", hide = true, hide_env_values = true)]
    pub supervisor_token: Option<String>,
    /// The app's Unix socket to the Supervisor's API (only from the environment; used on Unix,
    /// in preference to the token).
    #[arg(long, env = "SUPERVISOR_SOCKET", hide = true)]
    pub supervisor_socket: Option<PathBuf>,
    /// For testing only: a relay address (`host:port`) instead of the vendor's.
    #[arg(
        long = "relay",
        env = "DANFOSS_RELAY",
        value_name = "HOST:PORT",
        hide = true
    )]
    pub relay: Option<String>,
}

impl std::fmt::Debug for AddonArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddonArgs")
            .field("data_dir", &self.data_dir)
            .field("supervisor_url", &self.supervisor_url)
            .field(
                "supervisor_token",
                &self.supervisor_token.as_ref().map(|_| "***"),
            )
            .field("supervisor_socket", &self.supervisor_socket)
            .field("relay", &self.relay)
            .finish()
    }
}

/// How the app reaches the Supervisor's API.
#[derive(Clone, PartialEq, Eq)]
pub enum Supervisor {
    /// Over the app's Unix socket, without a token: the Supervisor knows the app by its socket.
    #[cfg(unix)]
    Socket(PathBuf),
    /// Over TCP at `url` (`http://supervisor`), with the app's token.
    Tcp { url: String, token: String },
}

impl Supervisor {
    /// The environment variable this way comes from: `SUPERVISOR_SOCKET` or `SUPERVISOR_TOKEN`.
    #[must_use]
    pub fn source(&self) -> &'static str {
        match self {
            #[cfg(unix)]
            Self::Socket(_) => "SUPERVISOR_SOCKET",
            Self::Tcp { .. } => "SUPERVISOR_TOKEN",
        }
    }
}

impl std::fmt::Debug for Supervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(unix)]
            Self::Socket(path) => f.debug_tuple("Socket").field(path).finish(),
            Self::Tcp { url, .. } => f
                .debug_struct("Tcp")
                .field("url", url)
                .field("token", &"***")
                .finish(),
        }
    }
}

/// The options of the app, as the Supervisor writes them to `options.json`.
#[derive(Clone, PartialEq, Eq)]
pub struct AddonOptions {
    /// The code from the controller's screen, until the bridge is paired.
    pub pairing_code: Option<String>,
    /// The name the bridge gets on the controller.
    pub app_name: String,
    /// How often the controller is read, in seconds.
    pub poll_seconds: u64,
    /// Read only: nothing is ever sent to the controller.
    pub read_only: bool,
    /// `debug`, `info`, `warning` or `error`.
    pub log_level: String,
    /// The name of the devices in Home Assistant.
    pub device_name: String,
    /// The first part of every topic of the bridge.
    pub topic_prefix: String,
    /// Home Assistant's MQTT discovery prefix.
    pub discovery_prefix: String,
}

impl std::fmt::Debug for AddonOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AddonOptions")
            .field("pairing_code", &self.pairing_code.as_ref().map(|_| "***"))
            .field("app_name", &self.app_name)
            .field("poll_seconds", &self.poll_seconds)
            .field("read_only", &self.read_only)
            .field("log_level", &self.log_level)
            .field("device_name", &self.device_name)
            .field("topic_prefix", &self.topic_prefix)
            .field("discovery_prefix", &self.discovery_prefix)
            .finish()
    }
}

impl Default for AddonOptions {
    fn default() -> Self {
        Self {
            pairing_code: None,
            app_name: DEFAULT_APP_NAME.to_owned(),
            poll_seconds: DEFAULT_POLL_SECONDS,
            read_only: true,
            log_level: "info".to_owned(),
            device_name: DEFAULT_DEVICE_NAME.to_owned(),
            topic_prefix: DEFAULT_TOPIC_PREFIX.to_owned(),
            discovery_prefix: DEFAULT_DISCOVERY_PREFIX.to_owned(),
        }
    }
}

impl AddonOptions {
    /// Reads the options from the JSON the Supervisor wrote. A missing or empty text option has
    /// its default; unknown keys are ignored.
    ///
    /// # Errors
    ///
    /// The text is not a JSON object, or an option has the wrong type or is out of range.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let value: Value =
            serde_json::from_str(text).map_err(|_| "it is not valid JSON".to_owned())?;
        let Value::Object(map) = value else {
            return Err("it is not a JSON object".to_owned());
        };
        let defaults = Self::default();
        let text = |key: &str, default: &str| -> Result<String, String> {
            match map.get(key) {
                None | Some(Value::Null) => Ok(default.to_owned()),
                Some(Value::String(s)) if s.trim().is_empty() => Ok(default.to_owned()),
                Some(Value::String(s)) => Ok(s.trim().to_owned()),
                Some(_) => Err(format!("`{key}` is not text")),
            }
        };
        let pairing_code = match map.get("pairing_code") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s.trim().is_empty() => None,
            Some(Value::String(s)) => Some(s.trim().to_owned()),
            Some(_) => return Err("`pairing_code` is not text".to_owned()),
        };
        let poll_seconds = match map.get("poll_seconds") {
            None | Some(Value::Null) => defaults.poll_seconds,
            Some(v) => v
                .as_u64()
                .ok_or_else(|| "`poll_seconds` is not a whole number".to_owned())?,
        };
        if poll_seconds < MIN_POLL_SECONDS {
            return Err(format!(
                "`poll_seconds` is {poll_seconds}: it must be at least {MIN_POLL_SECONDS}"
            ));
        }
        let read_only = match map.get("read_only") {
            None | Some(Value::Null) => defaults.read_only,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err("`read_only` is not true or false".to_owned()),
        };
        let log_level = text("log_level", &defaults.log_level)?.to_ascii_lowercase();
        if !["debug", "info", "warning", "error"].contains(&log_level.as_str()) {
            return Err(format!(
                "`log_level` is {log_level:?}: use debug, info, warning or error"
            ));
        }
        Ok(Self {
            pairing_code,
            app_name: text("app_name", &defaults.app_name)?,
            poll_seconds,
            read_only,
            log_level,
            device_name: text("device_name", &defaults.device_name)?,
            topic_prefix: text("topic_prefix", &defaults.topic_prefix)?,
            discovery_prefix: text("discovery_prefix", &defaults.discovery_prefix)?,
        })
    }

    /// The log filter for `log_level`.
    #[must_use]
    pub fn log_filter(&self) -> &'static str {
        match self.log_level.as_str() {
            "debug" => "debug",
            "warning" => "warn",
            "error" => "error",
            _ => DEFAULT_LOG,
        }
    }
}

/// The broker the Supervisor names for the MQTT service.
#[derive(Clone, PartialEq, Eq)]
pub struct MqttService {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub ssl: bool,
}

impl std::fmt::Debug for MqttService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MqttService")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .field("ssl", &self.ssl)
            .finish()
    }
}

/// Why the app cannot run the bridge. No message holds a pairing code, a password or a token.
#[derive(Debug, thiserror::Error)]
pub enum AddonError {
    #[error("the options in {path} cannot be used: {reason}")]
    Options { path: String, reason: String },
    #[error(
        "neither SUPERVISOR_SOCKET nor SUPERVISOR_TOKEN is set: the `addon` command runs only as \
         a Home Assistant app (add-on). Outside Home Assistant use `pair` and `run`"
    )]
    NoSupervisor,
    #[error(
        "not paired with a controller yet. On the controller's touch screen, start \
         \"pair new app\" to get a pairing code. Put \
         the code in this add-on's configuration as `pairing_code`, save, and restart the add-on \
         within a few minutes: codes expire quickly"
    )]
    NotPaired,
    #[error(
        "the pairing code cannot be used: {0}. Check the code in the configuration and restart \
         the add-on"
    )]
    NotACode(String),
    #[error(
        "this pairing code was tried before and is used up (a code works for one attempt only). \
         Get a new code from the controller's touch screen, put it in the configuration, save \
         and restart the add-on"
    )]
    CodeUsedUp,
    #[error("the record of pairing codes tried ({path}) cannot be used: {reason}")]
    UsedCodes { path: String, reason: String },
    #[error(
        "pairing failed: {0}. The code is now used up: get a new code from the controller's \
         touch screen, put it in the configuration, save and restart the add-on"
    )]
    PairingFailed(String),
    #[error(
        "pairing failed before the relay was reached: {0}. The code was not used: check the \
         internet connection and restart the add-on (get a new code if this one has expired)"
    )]
    NotTried(String),
    #[error(
        "paired, but the credentials could not be saved to {path}: {reason}. The code is used \
         up; get a new one, put it in the configuration and restart the add-on"
    )]
    Save { path: String, reason: String },
    #[error("the MQTT broker cannot be found through the Supervisor: {0}")]
    Supervisor(String),
    #[error(
        "the MQTT broker the Supervisor names wants TLS (ssl), which the bridge does not \
         support yet"
    )]
    SslNotSupported,
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error("stopped")]
    Stopped,
}

impl AddonError {
    /// The add-on cannot go on until somebody puts a (new) pairing code in the configuration
    /// and restarts it.
    #[must_use]
    pub fn needs_a_new_code(&self) -> bool {
        matches!(
            self,
            Self::NotPaired
                | Self::NotACode(_)
                | Self::CodeUsedUp
                | Self::PairingFailed(_)
                | Self::NotTried(_)
                | Self::Save { .. }
        )
    }
}

/// What the add-on does when [`prepare`] failed with `error`: logs it, then, when it waits for
/// a new code ([`AddonError::needs_a_new_code`]), waits for `stop` and returns 0; otherwise
/// returns 1 at once. Returns the exit code of the program.
pub async fn after_failure(error: &AddonError, stop: impl Future<Output = ()>) -> i32 {
    if matches!(error, AddonError::Stopped) {
        tracing::info!("stopped");
        return 0;
    }
    tracing::error!("{error}");
    if !error.needs_a_new_code() {
        return 1;
    }
    tracing::info!(
        "the add-on keeps running and does nothing until it is restarted with a pairing code \
         that can be used"
    );
    stop.await;
    tracing::info!("stopped");
    0
}

/// Where the app finds its files and the Supervisor.
#[derive(Clone)]
pub struct AddonEnv {
    pub options_file: PathBuf,
    pub credentials_file: PathBuf,
    pub used_codes_file: PathBuf,
    pub supervisor_url: String,
    pub supervisor_token: Option<String>,
    pub supervisor_socket: Option<PathBuf>,
    /// For testing only: a relay address instead of the vendor's.
    pub relay: Option<String>,
}

impl AddonEnv {
    /// The files in `args.data_dir` and the Supervisor of `args`.
    #[must_use]
    pub fn new(args: &AddonArgs) -> Self {
        Self {
            options_file: args.data_dir.join("options.json"),
            credentials_file: args.data_dir.join(CREDENTIALS_FILE),
            used_codes_file: args.data_dir.join(USED_CODES_FILE),
            supervisor_url: args.supervisor_url.clone(),
            supervisor_token: args
                .supervisor_token
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned),
            supervisor_socket: args
                .supervisor_socket
                .as_deref()
                .and_then(Path::to_str)
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(PathBuf::from),
            relay: args.relay.clone(),
        }
    }

    /// The way to the Supervisor: on Unix its socket when there is one, otherwise TCP with the
    /// token.
    ///
    /// # Errors
    ///
    /// [`AddonError::NoSupervisor`] when there is neither.
    pub fn supervisor(&self) -> Result<Supervisor, AddonError> {
        #[cfg(unix)]
        if let Some(socket) = &self.supervisor_socket {
            return Ok(Supervisor::Socket(socket.clone()));
        }
        let token = self
            .supervisor_token
            .clone()
            .ok_or(AddonError::NoSupervisor)?;
        Ok(Supervisor::Tcp {
            url: self.supervisor_url.clone(),
            token,
        })
    }

    /// Reads the options file.
    ///
    /// # Errors
    ///
    /// [`AddonError::Options`].
    pub fn options(&self) -> Result<AddonOptions, AddonError> {
        let path = self.options_file.display().to_string();
        let text =
            std::fs::read_to_string(&self.options_file).map_err(|error| AddonError::Options {
                path: path.clone(),
                reason: error.to_string(),
            })?;
        AddonOptions::from_json(&text).map_err(|reason| AddonError::Options { path, reason })
    }
}

/// Runs `addon`: returns the exit code of the program.
pub async fn main(args: &AddonArgs) -> i32 {
    let env = AddonEnv::new(args);
    let options = match env.options() {
        Ok(options) => options,
        Err(error) => {
            eprintln!("danfoss-link-bridge: {error}");
            return 1;
        }
    };
    init_logging(options.log_filter());
    tracing::info!(
        "danfoss-link-bridge {} starting as a Home Assistant add-on",
        env!("CARGO_PKG_VERSION")
    );
    let settings = match prepare(&env, &options, app::stop_signal()).await {
        Ok(settings) => settings,
        Err(error) => return after_failure(&error, app::stop_signal()).await,
    };
    match app::run(settings).await {
        Ok(()) => {
            tracing::info!("stopped");
            0
        }
        Err(error) => {
            tracing::error!("{error}");
            1
        }
    }
}

fn init_logging(filter: &str) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(filter));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();
}

/// Everything before the bridge runs: the credentials (pairing once if there are none and a
/// code is set) and the broker from the Supervisor. `stop` ends a pairing that is under way.
///
/// # Errors
///
/// See [`AddonError`].
pub async fn prepare(
    env: &AddonEnv,
    options: &AddonOptions,
    stop: impl Future<Output = ()>,
) -> Result<RunSettings, AddonError> {
    let supervisor = env.supervisor()?;
    ensure_credentials(env, options, stop).await?;
    let service = mqtt_service(&supervisor).await?;
    if service.ssl {
        return Err(AddonError::SslNotSupported);
    }
    tracing::info!(
        broker = format!("{}:{}", service.host, service.port),
        with_user = service.username.is_some(),
        source = supervisor.source(),
        "the MQTT broker from the Supervisor"
    );
    let args = RunArgs {
        mqtt_host: service.host,
        mqtt_port: service.port,
        mqtt_user: service.username,
        mqtt_password: service.password,
        mqtt_password_file: None,
        mqtt_client_id: DEFAULT_CLIENT_ID.to_owned(),
        controller: ControllerArgs {
            credentials: env.credentials_file.clone(),
            relay: env.relay.clone(),
        },
        poll_seconds: options.poll_seconds,
        read_only: options.read_only,
        device_name: options.device_name.clone(),
        topic_prefix: options.topic_prefix.clone(),
        discovery_prefix: options.discovery_prefix.clone(),
    };
    Ok(args.settings()?)
}

/// Makes sure there is a credentials file: pairs with the code of the options if there is none.
async fn ensure_credentials(
    env: &AddonEnv,
    options: &AddonOptions,
    stop: impl Future<Output = ()>,
) -> Result<(), AddonError> {
    if env.credentials_file.exists() {
        if options.pairing_code.is_some() {
            tracing::warn!(
                "paired already: the pairing code in the configuration is not used. Remove it \
                 from the add-on's configuration"
            );
        }
        return Ok(());
    }
    let Some(code) = options.pairing_code.as_deref() else {
        return Err(AddonError::NotPaired);
    };
    let (pair_id, password) =
        parse_pairing_code(code).map_err(|error| AddonError::NotACode(error.to_string()))?;
    let mark = code_mark(&pair_id, &password);
    let used = UsedCodes::new(&env.used_codes_file);
    if used.contains(&mark)? {
        return Err(AddonError::CodeUsedUp);
    }
    used.add(&mark)?;
    let mut relay = RelayOptions::default();
    if let Some(addrs) = relay_addrs(env.relay.as_deref())? {
        relay.addrs = addrs;
    }
    let name = if options.app_name.trim().is_empty() {
        DEFAULT_APP_NAME
    } else {
        options.app_name.trim()
    };
    tracing::info!(
        "pairing with the controller as {name:?}. A code works for one attempt only, also one \
         that fails"
    );
    let paired = {
        let pairing_options = PairingOptions { relay };
        let pairing = pair(code, name, &pairing_options);
        tokio::pin!(pairing);
        tokio::select! {
            result = &mut pairing => result,
            () = stop => {
                tracing::warn!(
                    "stopped during the pairing: the code is used up; if the add-on is not \
                     paired at the next start, get a new code"
                );
                return Err(AddonError::Stopped);
            }
        }
    };
    let credentials: Credentials = match paired {
        Ok(credentials) => credentials,
        Err(error) if code_not_tried(&error) => {
            used.remove(&mark)?;
            return Err(AddonError::NotTried(error.to_string()));
        }
        Err(error) => return Err(AddonError::PairingFailed(error.to_string())),
    };
    credentials
        .save_new(&env.credentials_file)
        .map_err(|error| AddonError::Save {
            path: env.credentials_file.display().to_string(),
            reason: error.to_string(),
        })?;
    tracing::info!(
        "Paired. Remove the pairing code from the add-on's configuration. The credentials are \
         in the add-on's private data ({}) and are part of its backups",
        env.credentials_file.display()
    );
    Ok(())
}

/// Did the pairing fail before anything was sent to the relay, so that the code was not used?
/// True for a text that is not a usable code and for a relay that could not be reached.
#[must_use]
pub fn code_not_tried(error: &PairingError) -> bool {
    matches!(
        error,
        PairingError::InvalidCode
            | PairingError::LanPairingNotSupported
            | PairingError::Connection(danfoss_link::Error::RelayUnreachable(_))
            | PairingError::Identity(_)
    )
}

/// A hash of a code, as written to the record of codes tried.
fn code_mark(pair_id: &str, password: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"danfoss-link-bridge pairing code\0");
    hash.update(pair_id.as_bytes());
    hash.update(b"\0");
    hash.update(password.as_bytes());
    hex::encode(hash.finalize())
}

/// The record of pairing codes tried: one hash a line.
struct UsedCodes<'a> {
    path: &'a Path,
}

impl<'a> UsedCodes<'a> {
    fn new(path: &'a Path) -> Self {
        Self { path }
    }

    fn error(&self, error: &std::io::Error) -> AddonError {
        AddonError::UsedCodes {
            path: self.path.display().to_string(),
            reason: error.to_string(),
        }
    }

    fn contains(&self, mark: &str) -> Result<bool, AddonError> {
        match std::fs::read_to_string(self.path) {
            Ok(text) => Ok(text
                .lines()
                .map(str::trim)
                .collect::<HashSet<_>>()
                .contains(mark)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(self.error(&error)),
        }
    }

    fn add(&self, mark: &str) -> Result<(), AddonError> {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path)
            .map_err(|e| self.error(&e))?;
        file.write_all(format!("{mark}\n").as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|e| self.error(&e))
    }

    fn remove(&self, mark: &str) -> Result<(), AddonError> {
        let text = std::fs::read_to_string(self.path).map_err(|e| self.error(&e))?;
        let kept: String = text
            .lines()
            .filter(|line| line.trim() != mark)
            .map(|line| format!("{line}\n"))
            .collect();
        std::fs::write(self.path, kept).map_err(|e| self.error(&e))
    }
}

/// Asks the Supervisor for the MQTT service.
///
/// # Errors
///
/// [`AddonError::Supervisor`]: no answer, an error status, or an answer without a host and port.
pub async fn mqtt_service(supervisor: &Supervisor) -> Result<MqttService, AddonError> {
    let (status, body) =
        tokio::time::timeout(SUPERVISOR_TIMEOUT, http_get(supervisor, "/services/mqtt"))
            .await
            .map_err(|_| {
                AddonError::Supervisor("the Supervisor did not answer in time".to_owned())
            })?
            .map_err(AddonError::Supervisor)?;
    let json: Option<Value> = serde_json::from_slice(&body).ok();
    if status != 200 {
        let message = json
            .as_ref()
            .and_then(|j| j.get("message"))
            .and_then(Value::as_str)
            .map(|m| format!(": {m}"))
            .unwrap_or_default();
        return Err(AddonError::Supervisor(format!(
            "it answered with status {status}{message}. Is an MQTT broker installed (the \
             Mosquitto broker add-on)?"
        )));
    }
    let json = json.ok_or_else(|| AddonError::Supervisor("the answer is not JSON".to_owned()))?;
    let data = match json.get("data") {
        Some(data @ Value::Object(_)) => data,
        _ => &json,
    };
    let text = |key: &str| {
        data.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let host = text("host")
        .ok_or_else(|| AddonError::Supervisor("the answer names no host".to_owned()))?;
    let port = data
        .get("port")
        .and_then(|p| {
            p.as_u64()
                .or_else(|| p.as_str().and_then(|s| s.parse().ok()))
        })
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p != 0)
        .ok_or_else(|| AddonError::Supervisor("the answer names no port".to_owned()))?;
    Ok(MqttService {
        host,
        port,
        username: text("username"),
        password: data
            .get("password")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        ssl: data.get("ssl").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// One `GET` of `path` from the Supervisor over plain HTTP/1.1: the status and the body.
async fn http_get(supervisor: &Supervisor, path: &str) -> Result<(u16, Vec<u8>), String> {
    match supervisor {
        #[cfg(unix)]
        Supervisor::Socket(socket) => {
            let stream = tokio::net::UnixStream::connect(socket)
                .await
                .map_err(|error| format!("cannot connect to {}: {error}", socket.display()))?;
            exchange(stream, "supervisor", path, None).await
        }
        Supervisor::Tcp { url, token } => tcp_get(url, path, token).await,
    }
}

/// One `GET` of `path` below `base` (`http://host[:port][/prefix]`) with `token`.
async fn tcp_get(base: &str, path: &str, token: &str) -> Result<(u16, Vec<u8>), String> {
    let rest = base
        .strip_prefix("http://")
        .ok_or_else(|| format!("{base} is not an http:// address"))?;
    let (authority, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty() {
        return Err(format!("{base} has no host"));
    }
    let connect_to = if authority
        .rsplit_once(':')
        .is_some_and(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
    {
        authority.to_owned()
    } else {
        format!("{authority}:80")
    };
    let prefix = prefix.trim_end_matches('/');
    let target = if prefix.is_empty() {
        path.to_owned()
    } else {
        format!("/{prefix}{path}")
    };
    let stream = TcpStream::connect(&connect_to)
        .await
        .map_err(|error| format!("cannot connect to {authority}: {error}"))?;
    exchange(stream, authority, &target, Some(token)).await
}

/// Sends `GET target` with `Host: host` (and the token, if any) on `stream` and reads the
/// answer up to the end of the connection.
async fn exchange<S>(
    mut stream: S,
    host: &str,
    target: &str,
    token: Option<&str>,
) -> Result<(u16, Vec<u8>), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let authorization = token
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "GET {target} HTTP/1.1\r\nHost: {host}\r\n{authorization}\
         Accept: application/json\r\nUser-Agent: danfoss-link-bridge\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|error| format!("cannot send the request: {error}"))?;
    let mut answer = Vec::new();
    (&mut stream)
        .take(MAX_ANSWER + 1)
        .read_to_end(&mut answer)
        .await
        .map_err(|error| format!("cannot read the answer: {error}"))?;
    if answer.len() as u64 > MAX_ANSWER {
        return Err("the answer is too long".to_owned());
    }
    parse_response(&answer)
}

/// Splits an HTTP/1.x response into its status and its body (by `Content-Length`, chunked, or
/// up to the end of the connection).
fn parse_response(answer: &[u8]) -> Result<(u16, Vec<u8>), String> {
    let bad = |what: &str| format!("the answer is not HTTP ({what})");
    let end = answer
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| bad("no end of the header"))?;
    let head = std::str::from_utf8(&answer[..end]).map_err(|_| bad("header not text"))?;
    let body = &answer[end + 4..];
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.split_whitespace();
    if !parts.next().is_some_and(|v| v.starts_with("HTTP/1.")) {
        return Err(bad("no status line"));
    }
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| bad("no status"))?;
    let mut chunked = false;
    let mut length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.trim().eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.to_ascii_lowercase().contains("chunked");
        } else if name.trim().eq_ignore_ascii_case("content-length") {
            length = Some(
                value
                    .parse::<usize>()
                    .map_err(|_| bad("bad Content-Length"))?,
            );
        }
    }
    let body = if chunked {
        dechunk(body).ok_or_else(|| bad("bad chunked body"))?
    } else if let Some(length) = length {
        body.get(..length)
            .ok_or_else(|| bad("body shorter than its Content-Length"))?
            .to_vec()
    } else {
        body.to_vec()
    };
    Ok((status, body))
}

/// The body of a chunked transfer.
fn dechunk(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = body.windows(2).position(|w| w == b"\r\n")?;
        let line = std::str::from_utf8(&body[..line_end]).ok()?;
        let size = usize::from_str_radix(line.split(';').next()?.trim(), 16).ok()?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(body.get(..size)?);
        body = body.get(size..)?.strip_prefix(b"\r\n")?;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use danfoss_link::testing::{FakeGrid, GridConfig};
    use tokio::net::TcpListener;

    use super::*;

    const CODE: &str = "0012-3456-7890";
    const TOKEN: &str = "test-supervisor-token";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let mut random = [0u8; 8];
            getrandom::fill(&mut random).unwrap();
            let path =
                std::env::temp_dir().join(format!("danfoss-link-addon-{}", hex::encode(random)));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A Supervisor on 127.0.0.1 that gives `answer` to every request and keeps the requests.
    struct FakeSupervisor {
        url: String,
        requests: Arc<Mutex<Vec<String>>>,
    }

    fn answer(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    /// Reads one request from `stream`, keeps it in `seen` and gives `answer`.
    async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
        mut stream: S,
        answer: &str,
        seen: &Mutex<Vec<String>>,
    ) {
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            request.extend_from_slice(&buf[..n]);
        }
        seen.lock()
            .unwrap()
            .push(String::from_utf8_lossy(&request).into_owned());
        let _ = stream.write_all(answer.as_bytes()).await;
        let _ = stream.shutdown().await;
    }

    async fn supervisor(answer: String) -> FakeSupervisor {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                serve(stream, &answer, &seen).await;
            }
        });
        FakeSupervisor { url, requests }
    }

    /// A Supervisor on a Unix socket in `dir` that gives `answer` to every request: the
    /// socket's path and the requests.
    #[cfg(unix)]
    fn socket_supervisor(dir: &TempDir, answer: String) -> (PathBuf, Arc<Mutex<Vec<String>>>) {
        let path = dir.0.join("supervisor.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                serve(stream, &answer, &seen).await;
            }
        });
        (path, requests)
    }

    fn tcp(url: &str) -> Supervisor {
        Supervisor::Tcp {
            url: url.to_owned(),
            token: TOKEN.to_owned(),
        }
    }

    fn mosquitto() -> String {
        answer("200 OK", MOSQUITTO)
    }

    const MOSQUITTO: &str = "{\"result\":\"ok\",\"data\":{\"addon\":\"core_mosquitto\",\"host\":\"core-mosquitto\",\
        \"port\":1883,\"ssl\":false,\"protocol\":\"3.1.1\",\"username\":\"addons\",\
        \"password\":\"pw\"}}";

    fn env(dir: &TempDir, supervisor: &str, relay: Option<&FakeGrid>) -> AddonEnv {
        AddonEnv::new(&AddonArgs {
            data_dir: dir.0.clone(),
            supervisor_url: supervisor.to_owned(),
            supervisor_token: Some(TOKEN.to_owned()),
            supervisor_socket: None,
            relay: relay.map(|grid| grid.relay_addr().to_string()),
        })
    }

    fn with_code(code: &str) -> AddonOptions {
        AddonOptions {
            pairing_code: Some(code.to_owned()),
            ..AddonOptions::default()
        }
    }

    fn never() -> impl Future<Output = ()> {
        std::future::pending()
    }

    async fn limited<T>(body: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(120), body)
            .await
            .expect("the test took more than 120 seconds")
    }

    #[test]
    fn the_options_have_the_documented_defaults() {
        let options = AddonOptions::from_json("{}").unwrap();
        assert_eq!(options, AddonOptions::default());
        assert_eq!(options.app_name, "Home Assistant");
        assert_eq!(options.poll_seconds, 60);
        assert!(options.read_only);
        assert_eq!(options.log_filter(), DEFAULT_LOG);
        let options = AddonOptions::from_json(
            r#"{"pairing_code":" 0012-3456-7890 ","app_name":"","poll_seconds":120,
                "read_only":true,"log_level":"debug","device_name":"Heating",
                "topic_prefix":"heating","discovery_prefix":"ha","unknown":1}"#,
        )
        .unwrap();
        assert_eq!(options.pairing_code.as_deref(), Some(CODE));
        assert_eq!(options.app_name, "Home Assistant");
        assert_eq!(options.poll_seconds, 120);
        assert!(options.read_only);
        assert_eq!(options.log_filter(), "debug");
        assert_eq!(options.device_name, "Heating");
        assert!(!format!("{options:?}").contains("7890"));
    }

    #[test]
    fn options_out_of_range_are_refused() {
        for bad in [
            r#"{"poll_seconds":19}"#,
            r#"{"poll_seconds":"60"}"#,
            r#"{"read_only":"yes"}"#,
            r#"{"log_level":"loud"}"#,
            r#"{"pairing_code":12345}"#,
            "[]",
            "not json",
        ] {
            assert!(AddonOptions::from_json(bad).is_err(), "{bad}");
        }
        assert_eq!(
            AddonOptions::from_json(r#"{"pairing_code":"  "}"#)
                .unwrap()
                .pairing_code,
            None
        );
    }

    #[tokio::test]
    async fn the_broker_comes_from_the_supervisor_with_the_token() {
        let fake = supervisor(mosquitto()).await;
        let service = mqtt_service(&tcp(&fake.url)).await.unwrap();
        assert_eq!(
            service,
            MqttService {
                host: "core-mosquitto".into(),
                port: 1883,
                username: Some("addons".into()),
                password: Some("pw".into()),
                ssl: false,
            }
        );
        assert!(!format!("{service:?}").contains("pw\""));
        let request = fake.requests.lock().unwrap()[0].clone();
        assert!(
            request.starts_with("GET /services/mqtt HTTP/1.1\r\n"),
            "{request}"
        );
        assert!(request.contains(&format!("Authorization: Bearer {TOKEN}\r\n")));
        assert!(format!("{:?}", tcp(&fake.url)).contains("***"));
        assert!(!format!("{:?}", tcp(&fake.url)).contains(TOKEN));
    }

    #[test]
    fn the_socket_is_preferred_to_the_token_and_one_of_them_is_needed() {
        let dir = TempDir::new();
        let mut env = env(&dir, "http://supervisor", None);
        assert_eq!(env.supervisor().unwrap(), tcp("http://supervisor"));
        assert_eq!(env.supervisor().unwrap().source(), "SUPERVISOR_TOKEN");
        env.supervisor_token = None;
        assert!(matches!(env.supervisor(), Err(AddonError::NoSupervisor)));
        let args = |socket: &str, token: Option<&str>| AddonArgs {
            data_dir: dir.0.clone(),
            supervisor_url: "http://supervisor".to_owned(),
            supervisor_token: token.map(str::to_owned),
            supervisor_socket: Some(PathBuf::from(socket)),
            relay: None,
        };
        let blank = AddonEnv::new(&args("  ", Some(" t ")));
        assert_eq!(blank.supervisor_socket, None);
        assert_eq!(blank.supervisor_token.as_deref(), Some("t"));
        let both = AddonEnv::new(&args(" /run/s.sock\n", Some(TOKEN)));
        assert_eq!(both.supervisor_socket, Some(PathBuf::from("/run/s.sock")));
        #[cfg(unix)]
        {
            let socket = Supervisor::Socket(PathBuf::from("/run/s.sock"));
            assert_eq!(both.supervisor().unwrap(), socket);
            assert_eq!(socket.source(), "SUPERVISOR_SOCKET");
            let only = AddonEnv::new(&args("/run/s.sock", None));
            assert_eq!(only.supervisor().unwrap(), socket);
        }
        #[cfg(not(unix))]
        {
            assert_eq!(both.supervisor().unwrap().source(), "SUPERVISOR_TOKEN");
            let only = AddonEnv::new(&args("/run/s.sock", None));
            assert!(matches!(only.supervisor(), Err(AddonError::NoSupervisor)));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn over_the_socket_the_broker_is_asked_for_without_a_token() {
        let dir = TempDir::new();
        let (path, requests) = socket_supervisor(&dir, mosquitto());
        let service = mqtt_service(&Supervisor::Socket(path)).await.unwrap();
        assert_eq!(service.host, "core-mosquitto");
        assert_eq!(service.port, 1883);
        assert_eq!(service.username.as_deref(), Some("addons"));
        let request = requests.lock().unwrap()[0].clone();
        assert!(
            request.starts_with("GET /services/mqtt HTTP/1.1\r\n"),
            "{request}"
        );
        assert!(request.contains("\r\nHost: supervisor\r\n"), "{request}");
        assert!(
            !request.to_ascii_lowercase().contains("authorization"),
            "{request}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_error_or_no_listener_on_the_socket_is_reported() {
        let dir = TempDir::new();
        let (path, _) = socket_supervisor(
            &dir,
            answer(
                "403 Forbidden",
                r#"{"result":"error","message":"No access to mqtt service!"}"#,
            ),
        );
        let error = mqtt_service(&Supervisor::Socket(path))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("403"), "{error}");
        assert!(error.contains("No access to mqtt service!"), "{error}");
        let missing = Supervisor::Socket(dir.0.join("missing.sock"));
        let error = mqtt_service(&missing).await.unwrap_err().to_string();
        assert!(error.contains("missing.sock"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn with_only_the_socket_it_pairs_and_runs_with_the_supervisors_broker() {
        limited(async {
            let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
            let dir = TempDir::new();
            let (path, requests) = socket_supervisor(&dir, mosquitto());
            let mut env = env(&dir, "http://127.0.0.1:9", Some(&grid));
            env.supervisor_token = None;
            env.supervisor_socket = Some(path);
            let settings = prepare(&env, &with_code(CODE), never()).await.unwrap();
            assert_eq!(settings.broker, "core-mosquitto:1883");
            assert_eq!(settings.user.as_deref(), Some("addons"));
            assert!(env.credentials_file.exists());
            assert_eq!(requests.lock().unwrap().len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn a_chunked_answer_without_the_envelope_is_read() {
        let fake = supervisor(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
             10\r\n{\"host\":\"broker\"\r\n\
             d\r\n,\"port\":1884}\r\n0\r\n\r\n"
                .to_owned(),
        )
        .await;
        let service = mqtt_service(&tcp(&fake.url)).await.unwrap();
        assert_eq!(service.host, "broker");
        assert_eq!(service.port, 1884);
        assert_eq!(service.username, None);
        assert!(!service.ssl);
    }

    #[tokio::test]
    async fn an_error_from_the_supervisor_is_reported() {
        let fake = supervisor(answer(
            "400 Bad Request",
            r#"{"result":"error","message":"No MQTT service"}"#,
        ))
        .await;
        let error = mqtt_service(&tcp(&fake.url)).await.unwrap_err().to_string();
        assert!(error.contains("400"), "{error}");
        assert!(error.contains("No MQTT service"), "{error}");
        let fake = supervisor(answer("200 OK", "{}")).await;
        assert!(mqtt_service(&tcp(&fake.url)).await.is_err());
        assert!(mqtt_service(&tcp("https://supervisor")).await.is_err());
    }

    #[test]
    fn responses_are_split_by_their_framing() {
        assert_eq!(
            parse_response(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nabcdef").unwrap(),
            (200, b"ab".to_vec())
        );
        assert_eq!(
            parse_response(b"HTTP/1.0 404 Not Found\r\n\r\nrest").unwrap(),
            (404, b"rest".to_vec())
        );
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nab").is_err());
        assert!(parse_response(b"SSH-2.0\r\n\r\n").is_err());
        assert!(
            parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nz\r\n").is_err()
        );
    }

    #[tokio::test]
    async fn without_a_token_or_credentials_or_code_it_says_what_to_do() {
        let dir = TempDir::new();
        let mut no_token = env(&dir, "http://127.0.0.1:9", None);
        no_token.supervisor_token = None;
        assert!(matches!(
            prepare(&no_token, &AddonOptions::default(), never()).await,
            Err(AddonError::NoSupervisor)
        ));
        let fake = supervisor(mosquitto()).await;
        let error = prepare(
            &env(&dir, &fake.url, None),
            &AddonOptions::default(),
            never(),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, AddonError::NotPaired), "{error}");
        assert!(error.to_string().contains("pairing_code"));
        assert!(fake.requests.lock().unwrap().is_empty());
        let error = prepare(&env(&dir, &fake.url, None), &with_code("12"), never())
            .await
            .unwrap_err();
        assert!(matches!(error, AddonError::NotACode(_)), "{error}");
        assert!(!dir.0.join(USED_CODES_FILE).exists());
    }

    #[tokio::test]
    async fn it_pairs_once_saves_the_credentials_and_runs_with_the_supervisors_broker() {
        limited(async {
            let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
            let fake = supervisor(mosquitto()).await;
            let dir = TempDir::new();
            let env = env(&dir, &fake.url, Some(&grid));
            let options = AddonOptions {
                read_only: true,
                ..with_code(CODE)
            };
            let settings = prepare(&env, &options, never()).await.unwrap();
            assert_eq!(settings.broker, "core-mosquitto:1883");
            assert_eq!(settings.user.as_deref(), Some("addons"));
            assert_eq!(settings.password.as_deref(), Some("pw"));
            assert!(settings.read_only);
            assert_eq!(settings.credentials, env.credentials_file);
            assert_eq!(settings.relay, Some(vec![grid.relay_addr()]));
            app::load_credentials(&env.credentials_file).expect("the credentials load");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&env.credentials_file)
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o600, "{mode:o}");
            }
            assert_eq!(grid.paired_clients().len(), 1);
            let record = std::fs::read_to_string(&env.used_codes_file).unwrap();
            assert_eq!(record.lines().count(), 1, "{record}");
            assert_eq!(record.trim().len(), 64, "{record}");
            assert!(!record.contains("1234567890"), "{record}");

            // Started again with the code still set: no second pairing.
            let connections = grid.stats().control_connections;
            prepare(&env, &options, never()).await.unwrap();
            assert_eq!(grid.stats().control_connections, connections);
            assert_eq!(grid.paired_clients().len(), 1);
        })
        .await;
    }

    #[tokio::test]
    async fn a_failed_code_is_never_tried_again() {
        limited(async {
            let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
            let fake = supervisor(mosquitto()).await;
            let dir = TempDir::new();
            let env = env(&dir, &fake.url, Some(&grid));
            let wrong = with_code("0012-3456-1111");
            let error = prepare(&env, &wrong, never()).await.unwrap_err();
            assert!(matches!(error, AddonError::PairingFailed(_)), "{error}");
            assert!(error.to_string().contains("used up"), "{error}");
            assert!(!env.credentials_file.exists());
            assert!(fake.requests.lock().unwrap().is_empty());

            let connections = grid.stats().control_connections;
            let error = prepare(&env, &with_code("0012 3456 1111"), never())
                .await
                .unwrap_err();
            assert!(matches!(error, AddonError::CodeUsedUp), "{error}");
            assert_eq!(grid.stats().control_connections, connections);

            // A new code is tried.
            grid.reopen_code();
            prepare(&env, &with_code(CODE), never()).await.unwrap();
            assert!(env.credentials_file.exists());
        })
        .await;
    }

    #[tokio::test]
    async fn a_relay_that_cannot_be_reached_does_not_use_the_code_up() {
        limited(async {
            let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = closed.local_addr().unwrap();
            drop(closed);
            let fake = supervisor(mosquitto()).await;
            let dir = TempDir::new();
            let mut env = env(&dir, &fake.url, None);
            env.relay = Some(addr.to_string());
            let error = prepare(&env, &with_code(CODE), never()).await.unwrap_err();
            assert!(matches!(error, AddonError::NotTried(_)), "{error}");
            assert!(error.to_string().contains("was not used"), "{error}");
            assert_eq!(std::fs::read_to_string(&env.used_codes_file).unwrap(), "");

            let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
            env.relay = Some(grid.relay_addr().to_string());
            prepare(&env, &with_code(CODE), never()).await.unwrap();
            assert!(env.credentials_file.exists());
        })
        .await;
    }

    #[tokio::test]
    async fn a_broker_with_tls_is_refused_after_pairing() {
        limited(async {
            let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
            let fake = supervisor(answer(
                "200 OK",
                r#"{"data":{"host":"b","port":8883,"ssl":true}}"#,
            ))
            .await;
            let dir = TempDir::new();
            let env = env(&dir, &fake.url, Some(&grid));
            let error = prepare(&env, &with_code(CODE), never()).await.unwrap_err();
            assert!(matches!(error, AddonError::SslNotSupported), "{error}");
            assert!(env.credentials_file.exists());
        })
        .await;
    }

    #[tokio::test]
    async fn a_stop_during_the_pairing_ends_it_and_the_code_counts_as_tried() {
        limited(async {
            let grid = FakeGrid::start(GridConfig::default()).await.unwrap();
            let fake = supervisor(mosquitto()).await;
            let dir = TempDir::new();
            let env = env(&dir, &fake.url, Some(&grid));
            let error = prepare(&env, &with_code(CODE), std::future::ready(()))
                .await
                .unwrap_err();
            assert!(matches!(error, AddonError::Stopped), "{error}");
            assert!(!env.credentials_file.exists());
            let error = prepare(&env, &with_code(CODE), never()).await.unwrap_err();
            assert!(matches!(error, AddonError::CodeUsedUp), "{error}");
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_usable_code_it_waits_for_the_stop_and_ends_with_zero() {
        for error in [
            AddonError::NotPaired,
            AddonError::CodeUsedUp,
            AddonError::PairingFailed("the code does not match".into()),
            AddonError::NotTried("the relay cannot be reached".into()),
            AddonError::NotACode("that does not look like a pairing code".into()),
        ] {
            let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
            let waiting = tokio::spawn(async move {
                after_failure(&error, async {
                    let _ = stopped.await;
                })
                .await
            });
            tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
            assert!(!waiting.is_finished(), "it waits for the stop");
            stop.send(()).unwrap();
            assert_eq!(waiting.await.unwrap(), 0);
        }
    }

    #[tokio::test]
    async fn other_failures_end_at_once_with_one_and_a_stop_with_zero() {
        let error = AddonError::Supervisor("no answer".into());
        assert_eq!(after_failure(&error, never()).await, 1);
        assert_eq!(
            after_failure(&AddonError::SslNotSupported, never()).await,
            1
        );
        assert_eq!(after_failure(&AddonError::Stopped, never()).await, 0);
    }
}
