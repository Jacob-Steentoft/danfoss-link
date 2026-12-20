//! `danfoss-link-bridge`: see `danfoss-link-bridge --help` and the crate's documentation.

use std::process::ExitCode;

use clap::Parser;
use danfoss_link_bridge::cli::{Cli, Command, DEFAULT_LOG, log_filter};
use danfoss_link_bridge::{addon, app, tools};

fn init_logging(default: &str) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

fn exit(code: i32) -> ExitCode {
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Run(args) => {
            init_logging(DEFAULT_LOG);
            let settings = match args.settings() {
                Ok(settings) => settings,
                Err(error) => {
                    eprintln!("danfoss-link-bridge: {error}");
                    return exit(tools::USAGE_ERROR);
                }
            };
            match app::run(settings).await {
                Ok(()) => {
                    tracing::info!("stopped");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    tracing::error!("{error}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Pair(args) => {
            init_logging(log_filter(args.verbose));
            exit(tools::pair(&args).await)
        }
        Command::Rooms(args) => {
            init_logging(log_filter(args.verbose));
            exit(tools::rooms(&args).await)
        }
        Command::Survey(args) => {
            init_logging(log_filter(args.verbose));
            exit(tools::survey(&args).await)
        }
        Command::Control(args) => {
            init_logging(log_filter(args.verbose()));
            tools::control::run(args.args).await;
            ExitCode::SUCCESS
        }
        Command::Addon(args) => exit(addon::main(&args).await),
    }
}
