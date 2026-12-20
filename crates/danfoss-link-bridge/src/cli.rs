//! The command line of `danfoss-link-bridge`: the subcommands and the settings of `run`. Every
//! setting of `run` is a flag and an environment variable.

use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::time::Duration;

use clap::builder::FalseyValueParser;
use clap::{ArgAction, Args, Parser, Subcommand};

use crate::ids::{DEFAULT_DEVICE_NAME, DEFAULT_DISCOVERY_PREFIX, DEFAULT_TOPIC_PREFIX, Naming};

/// The poll interval when `DANFOSS_POLL_SECONDS` is not set.
pub const DEFAULT_POLL_SECONDS: u64 = 60;
/// The shortest poll interval.
pub const MIN_POLL_SECONDS: u64 = 20;
/// The log filter when `RUST_LOG` is not set: the client's step-by-step lines are left out.
pub const DEFAULT_LOG: &str = "info,danfoss_link=warn,danfoss_link_bridge=info";
/// The log filter of `--verbose` (when `RUST_LOG` is not set): the client's step-by-step lines
/// too.
pub const VERBOSE_LOG: &str = "info";
/// The MQTT client id when `MQTT_CLIENT_ID` is not set.
pub const DEFAULT_CLIENT_ID: &str = "danfoss-link-bridge";

/// Bridge between a Danfoss Link CC heating controller and Home Assistant, over MQTT.
#[derive(Debug, Parser)]
#[command(name = "danfoss-link-bridge", version, about, long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

/// What to do.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run the bridge: read the controller, publish its entities over MQTT, carry out commands.
    Run(RunArgs),
    /// Pair with the controller using the code on its screen, and write the credentials file.
    Pair(PairArgs),
    /// List the rooms of the controller (reads only).
    Rooms(RoomsArgs),
    /// Save every answer the controller gives to a read into a directory (reads only).
    Survey(SurveyArgs),
    /// Send one write to the controller: a dry run unless `--send` (see `control --help`).
    Control(ControlArgs),
    /// Run as a Home Assistant add-on: options from the Supervisor, pairing once, then `run`.
    Addon(crate::addon::AddonArgs),
}

/// Where the controller is reached.
#[derive(Debug, Clone, Args)]
pub struct ControllerArgs {
    /// The credentials file that `pair` wrote: the key to the controller.
    #[arg(
        long = "credentials",
        env = "DANFOSS_CREDENTIALS_FILE",
        value_name = "FILE"
    )]
    pub credentials: PathBuf,
    /// For testing only: the address of a relay (`host:port`) to use instead of the vendor's,
    /// such as the fake relay of the client's `fake_grid` example.
    #[arg(long = "relay", env = "DANFOSS_RELAY", value_name = "HOST:PORT")]
    pub relay: Option<String>,
}

/// The settings of `run`.
#[derive(Clone, Args)]
pub struct RunArgs {
    /// The MQTT broker's host name or address.
    #[arg(long, env = "MQTT_HOST")]
    pub mqtt_host: String,
    /// The MQTT broker's port.
    #[arg(long, env = "MQTT_PORT", default_value_t = 1883)]
    pub mqtt_port: u16,
    /// The user name at the broker.
    #[arg(long, env = "MQTT_USER")]
    pub mqtt_user: Option<String>,
    /// The password at the broker (`MQTT_PASSWORD_FILE` is the better place for it).
    #[arg(long, env = "MQTT_PASSWORD", hide_env_values = true)]
    pub mqtt_password: Option<String>,
    /// A file that holds the password at the broker.
    #[arg(long, env = "MQTT_PASSWORD_FILE", value_name = "FILE")]
    pub mqtt_password_file: Option<PathBuf>,
    /// The client id at the broker; two bridges on one broker need different ones.
    #[arg(long, env = "MQTT_CLIENT_ID", default_value = DEFAULT_CLIENT_ID)]
    pub mqtt_client_id: String,
    #[command(flatten)]
    pub controller: ControllerArgs,
    /// How often the controller is read, in seconds (at least 20).
    #[arg(
        long,
        env = "DANFOSS_POLL_SECONDS",
        default_value_t = DEFAULT_POLL_SECONDS,
        value_parser = clap::value_parser!(u64).range(MIN_POLL_SECONDS..)
    )]
    pub poll_seconds: u64,
    /// Read only: every command is refused and nothing is ever sent to the controller.
    #[arg(
        long,
        env = "DANFOSS_READ_ONLY",
        action = ArgAction::SetTrue,
        value_parser = FalseyValueParser::new()
    )]
    pub read_only: bool,
    /// The name of the devices in Home Assistant (a room's device is this and the room's name).
    #[arg(long, env = "DEVICE_NAME", default_value = DEFAULT_DEVICE_NAME)]
    pub device_name: String,
    /// The first part of every topic of the bridge.
    #[arg(long, env = "TOPIC_PREFIX", default_value = DEFAULT_TOPIC_PREFIX)]
    pub topic_prefix: String,
    /// Home Assistant's MQTT discovery prefix.
    #[arg(long, env = "DISCOVERY_PREFIX", default_value = DEFAULT_DISCOVERY_PREFIX)]
    pub discovery_prefix: String,
}

impl std::fmt::Debug for RunArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunArgs")
            .field("mqtt_host", &self.mqtt_host)
            .field("mqtt_port", &self.mqtt_port)
            .field("mqtt_user", &self.mqtt_user)
            .field("mqtt_password", &self.mqtt_password.as_ref().map(|_| "***"))
            .field("mqtt_password_file", &self.mqtt_password_file)
            .field("mqtt_client_id", &self.mqtt_client_id)
            .field("controller", &self.controller)
            .field("poll_seconds", &self.poll_seconds)
            .field("read_only", &self.read_only)
            .field("device_name", &self.device_name)
            .field("topic_prefix", &self.topic_prefix)
            .field("discovery_prefix", &self.discovery_prefix)
            .finish()
    }
}

/// The settings of `pair`.
#[derive(Debug, Clone, Args)]
pub struct PairArgs {
    /// The pairing code shown on the controller's screen.
    #[arg(long)]
    pub code: String,
    /// Where to write the credentials file (written with mode 600 on Unix).
    #[arg(long, value_name = "FILE")]
    pub out: PathBuf,
    /// The name this app gets on the controller.
    #[arg(long, default_value = "Home Assistant")]
    pub name: String,
    /// Replace an existing credentials file.
    #[arg(long)]
    pub force: bool,
    /// For testing only: a relay address (`host:port`) instead of the vendor's.
    #[arg(long = "relay", env = "DANFOSS_RELAY", value_name = "HOST:PORT")]
    pub relay: Option<String>,
    /// Log each step of the connection to the relay and the controller.
    #[arg(long)]
    pub verbose: bool,
}

/// The settings of `rooms`.
#[derive(Debug, Clone, Args)]
pub struct RoomsArgs {
    #[command(flatten)]
    pub controller: ControllerArgs,
    /// Print each room's JSON as the controller sent it.
    #[arg(long)]
    pub json: bool,
    /// Log each step of the connection to the relay and the controller.
    #[arg(long)]
    pub verbose: bool,
}

/// The settings of `survey`.
#[derive(Debug, Clone, Args)]
pub struct SurveyArgs {
    #[command(flatten)]
    pub controller: ControllerArgs,
    /// Where to save the answers (created if missing). It holds the controller's values: keep
    /// it private.
    #[arg(long, value_name = "DIR")]
    pub out: PathBuf,
    /// Replace the survey files already in `--out`.
    #[arg(long)]
    pub overwrite: bool,
    /// Wait this long between requests, in milliseconds.
    #[arg(long, default_value_t = 400)]
    pub pause_ms: u64,
    /// Stop after this many requests.
    #[arg(long, default_value_t = 150)]
    pub max_requests: usize,
    /// Log each step of the connection to the relay and the controller.
    #[arg(long)]
    pub verbose: bool,
}

/// The settings of `control`: passed on as they are (see `control --help`).
#[derive(Debug, Clone, Args)]
pub struct ControlArgs {
    /// The action and its options, as `control --help` describes them.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
    pub args: Vec<String>,
}

impl ControlArgs {
    /// `--verbose` (or `-v`) is among the arguments.
    #[must_use]
    pub fn verbose(&self) -> bool {
        self.args
            .iter()
            .any(|arg| arg == "--verbose" || arg == "-v")
    }
}

/// The log filter of a subcommand when `RUST_LOG` is not set: [`DEFAULT_LOG`], or
/// [`VERBOSE_LOG`] with `--verbose`.
#[must_use]
pub fn log_filter(verbose: bool) -> &'static str {
    if verbose { VERBOSE_LOG } else { DEFAULT_LOG }
}

/// A setting that cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SettingsError {
    #[error("MQTT_PASSWORD and MQTT_PASSWORD_FILE are both set: set one")]
    TwoPasswords,
    #[error("a password for the broker is set but MQTT_USER is not")]
    PasswordWithoutUser,
    #[error("the password file {path} cannot be read: {reason}")]
    PasswordFile { path: String, reason: String },
    #[error("{name} `{value}` cannot be used: {reason}")]
    Invalid {
        name: &'static str,
        value: String,
        reason: &'static str,
    },
    #[error("DANFOSS_RELAY `{0}` is not an address like 127.0.0.1:443 that resolves")]
    Relay(String),
}

/// The settings of `run`, checked.
#[derive(Clone)]
pub struct RunSettings {
    /// `host:port` of the broker.
    pub broker: String,
    pub user: Option<String>,
    pub password: Option<String>,
    pub client_id: String,
    pub credentials: PathBuf,
    pub relay: Option<Vec<SocketAddr>>,
    pub poll: Duration,
    pub read_only: bool,
    pub naming: Naming,
    pub discovery_prefix: String,
}

impl std::fmt::Debug for RunSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunSettings")
            .field("broker", &self.broker)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .field("client_id", &self.client_id)
            .field("credentials", &self.credentials)
            .field("relay", &self.relay)
            .field("poll", &self.poll)
            .field("read_only", &self.read_only)
            .field("naming", &self.naming)
            .field("discovery_prefix", &self.discovery_prefix)
            .finish()
    }
}

/// Is this a prefix of topics: not empty, no wildcard, no empty level?
fn check_prefix(name: &'static str, value: &str) -> Result<(), SettingsError> {
    let invalid = |reason| SettingsError::Invalid {
        name,
        value: value.to_owned(),
        reason,
    };
    let trimmed = value.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(invalid("it is empty"));
    }
    if trimmed.contains(['+', '#', '\0']) {
        return Err(invalid("a topic prefix cannot hold `+`, `#` or NUL"));
    }
    if trimmed.split('/').any(str::is_empty) {
        return Err(invalid("a topic prefix cannot have an empty level"));
    }
    Ok(())
}

/// `host:port`, with brackets around an IPv6 address.
fn broker_address(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// The relay address of `DANFOSS_RELAY`, resolved.
///
/// # Errors
///
/// It is not `host:port`, or it does not resolve.
pub fn relay_addrs(relay: Option<&str>) -> Result<Option<Vec<SocketAddr>>, SettingsError> {
    let Some(relay) = relay.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    let addrs: Vec<SocketAddr> = relay
        .to_socket_addrs()
        .map_err(|_| SettingsError::Relay(relay.to_owned()))?
        .collect();
    if addrs.is_empty() {
        return Err(SettingsError::Relay(relay.to_owned()));
    }
    Ok(Some(addrs))
}

impl RunArgs {
    /// Checks the settings and reads the password file.
    ///
    /// # Errors
    ///
    /// See [`SettingsError`].
    pub fn settings(&self) -> Result<RunSettings, SettingsError> {
        if self.mqtt_host.trim().is_empty() {
            return Err(SettingsError::Invalid {
                name: "MQTT_HOST",
                value: String::new(),
                reason: "it is empty",
            });
        }
        check_prefix("TOPIC_PREFIX", &self.topic_prefix)?;
        check_prefix("DISCOVERY_PREFIX", &self.discovery_prefix)?;
        if self.device_name.trim().is_empty() {
            return Err(SettingsError::Invalid {
                name: "DEVICE_NAME",
                value: self.device_name.clone(),
                reason: "it is empty",
            });
        }
        if self.mqtt_client_id.trim().is_empty() {
            return Err(SettingsError::Invalid {
                name: "MQTT_CLIENT_ID",
                value: self.mqtt_client_id.clone(),
                reason: "it is empty",
            });
        }
        let password = match (&self.mqtt_password, &self.mqtt_password_file) {
            (Some(_), Some(_)) => return Err(SettingsError::TwoPasswords),
            (Some(password), None) => Some(password.clone()),
            (None, Some(path)) => Some(
                std::fs::read_to_string(path)
                    .map_err(|error| SettingsError::PasswordFile {
                        path: path.display().to_string(),
                        reason: error.to_string(),
                    })?
                    .trim_end_matches(['\r', '\n'])
                    .to_owned(),
            ),
            (None, None) => None,
        };
        let user = self
            .mqtt_user
            .clone()
            .filter(|user| !user.trim().is_empty());
        if password.is_some() && user.is_none() {
            return Err(SettingsError::PasswordWithoutUser);
        }
        Ok(RunSettings {
            broker: broker_address(self.mqtt_host.trim(), self.mqtt_port),
            user,
            password,
            client_id: self.mqtt_client_id.trim().to_owned(),
            credentials: self.controller.credentials.clone(),
            relay: relay_addrs(self.controller.relay.as_deref())?,
            poll: Duration::from_secs(self.poll_seconds),
            read_only: self.read_only,
            naming: Naming::new(self.topic_prefix.trim(), self.device_name.trim()),
            discovery_prefix: self
                .discovery_prefix
                .trim()
                .trim_end_matches('/')
                .to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("danfoss-link-bridge").chain(args.iter().copied()))
    }

    fn run_args(args: &[&str]) -> RunArgs {
        let mut all = vec![
            "run",
            "--mqtt-host",
            "192.0.2.10",
            "--credentials",
            "/data/credentials.json",
        ];
        all.extend_from_slice(args);
        match parse(&all).expect("the arguments parse").command {
            Command::Run(args) => args,
            other => panic!("not run: {other:?}"),
        }
    }

    #[test]
    fn the_defaults_are_the_documented_ones() {
        let settings = run_args(&[]).settings().unwrap();
        assert_eq!(settings.broker, "192.0.2.10:1883");
        assert_eq!(settings.poll, Duration::from_secs(60));
        assert!(!settings.read_only);
        assert_eq!(settings.naming.prefix(), "danfoss");
        assert_eq!(settings.naming.device_name(), "Danfoss Link");
        assert_eq!(settings.discovery_prefix, "homeassistant");
        assert_eq!(settings.client_id, "danfoss-link-bridge");
        assert_eq!(settings.user, None);
        assert_eq!(settings.password, None);
        assert_eq!(settings.relay, None);
    }

    #[test]
    fn every_setting_is_a_flag() {
        let settings = run_args(&[
            "--mqtt-port",
            "1884",
            "--mqtt-user",
            "bridge",
            "--mqtt-password",
            "secret",
            "--poll-seconds",
            "20",
            "--read-only",
            "--device-name",
            "Heating",
            "--topic-prefix",
            "heating/",
            "--discovery-prefix",
            "ha",
            "--relay",
            "127.0.0.1:4430",
            "--mqtt-client-id",
            "second-bridge",
        ])
        .settings()
        .unwrap();
        assert_eq!(settings.broker, "192.0.2.10:1884");
        assert_eq!(settings.user.as_deref(), Some("bridge"));
        assert_eq!(settings.password.as_deref(), Some("secret"));
        assert_eq!(settings.poll, Duration::from_secs(20));
        assert!(settings.read_only);
        assert_eq!(settings.naming.device_name(), "Heating");
        assert_eq!(settings.naming.prefix(), "heating");
        assert_eq!(settings.discovery_prefix, "ha");
        assert_eq!(
            settings.relay,
            Some(vec!["127.0.0.1:4430".parse().unwrap()])
        );
        assert_eq!(settings.client_id, "second-bridge");
        assert!(!format!("{settings:?}").contains("secret"));
    }

    #[test]
    fn a_poll_under_20_seconds_and_a_missing_host_are_refused() {
        for poll in ["19", "0", "x", "-5"] {
            assert!(
                parse(&[
                    "run",
                    "--mqtt-host",
                    "h",
                    "--credentials",
                    "c",
                    "--poll-seconds",
                    poll
                ])
                .is_err(),
                "{poll}"
            );
        }
    }

    #[test]
    fn passwords_need_a_user_and_only_one_source() {
        let both = run_args(&[
            "--mqtt-user",
            "u",
            "--mqtt-password",
            "p",
            "--mqtt-password-file",
            "/nope",
        ]);
        assert_eq!(both.settings().unwrap_err(), SettingsError::TwoPasswords);
        let no_user = run_args(&["--mqtt-password", "p"]);
        assert_eq!(
            no_user.settings().unwrap_err(),
            SettingsError::PasswordWithoutUser
        );
        let missing = run_args(&["--mqtt-user", "u", "--mqtt-password-file", "/nope/password"]);
        assert!(matches!(
            missing.settings(),
            Err(SettingsError::PasswordFile { .. })
        ));
    }

    #[test]
    fn a_password_file_is_read_without_its_line_end() {
        let dir =
            std::env::temp_dir().join(format!("danfoss-link-bridge-cli-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("password");
        std::fs::write(&file, "s3cret\n").unwrap();
        let args = run_args(&[
            "--mqtt-user",
            "u",
            "--mqtt-password-file",
            file.to_str().unwrap(),
        ]);
        assert_eq!(args.settings().unwrap().password.as_deref(), Some("s3cret"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn prefixes_without_wildcards_or_empty_levels() {
        for bad in ["", "/", "a/+/b", "a/#", "a//b", "/a"] {
            let args = run_args(&["--topic-prefix", bad]);
            assert!(args.settings().is_err(), "{bad:?}");
            let args = run_args(&["--discovery-prefix", bad]);
            assert!(args.settings().is_err(), "{bad:?}");
        }
        let args = run_args(&["--topic-prefix", "home/heating"]);
        assert_eq!(args.settings().unwrap().naming.prefix(), "home/heating");
    }

    #[test]
    fn an_ipv6_broker_gets_brackets() {
        assert_eq!(broker_address("::1", 1883), "[::1]:1883");
        assert_eq!(broker_address("[::1]", 1883), "[::1]:1883");
        assert_eq!(broker_address("broker.local", 8883), "broker.local:8883");
    }

    #[test]
    fn the_other_subcommands_parse() {
        let pair = parse(&["pair", "--code", "0012-3456-7890", "--out", "c.json"]).unwrap();
        let Command::Pair(pair) = pair.command else {
            panic!("not pair")
        };
        assert_eq!(pair.name, "Home Assistant");
        assert!(!pair.force);
        assert!(parse(&["pair", "--out", "c.json"]).is_err());
        let control =
            parse(&["control", "--credentials", "c.json", "target", "3", "21.5"]).unwrap();
        let Command::Control(control) = control.command else {
            panic!("not control")
        };
        assert_eq!(
            control.args,
            ["--credentials", "c.json", "target", "3", "21.5"]
        );
        assert!(parse(&["rooms", "--credentials", "c.json", "--json"]).is_ok());
        assert!(parse(&["survey", "--credentials", "c.json", "--out", "dir"]).is_ok());
    }

    #[test]
    fn a_relay_that_is_not_an_address_is_refused() {
        assert!(relay_addrs(Some("no port")).is_err());
        assert_eq!(relay_addrs(Some(" ")).unwrap(), None);
        assert_eq!(relay_addrs(None).unwrap(), None);
    }

    #[test]
    fn the_tools_log_quietly_unless_verbose() {
        let quiet = parse(&["pair", "--code", "1234-5678-9012", "--out", "c.json"]).unwrap();
        let loud = parse(&["rooms", "--credentials", "c.json", "--verbose"]).unwrap();
        let control = parse(&[
            "control",
            "--credentials",
            "c.json",
            "-v",
            "target",
            "1",
            "21",
        ])
        .unwrap();
        match (quiet.command, loud.command, control.command) {
            (Command::Pair(pair), Command::Rooms(rooms), Command::Control(control)) => {
                assert_eq!(log_filter(pair.verbose), DEFAULT_LOG);
                assert_eq!(log_filter(rooms.verbose), VERBOSE_LOG);
                assert!(control.verbose());
            }
            other => panic!("{other:?}"),
        }
    }
}
