mod error;
mod grammar;
mod output;

use clap::{Args, CommandFactory, Parser, Subcommand};
use relaykit::{backend::BackendClient, config::Config, telegram::TelegramClient};
use serde::Serialize;
use serde_json::Value;
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};
use tracing_subscriber::{
    EnvFilter, Layer, filter::filter_fn, layer::SubscriberExt, util::SubscriberInitExt,
};

use error::{Result, other, target};
use output::{OutputFormat, Response};

#[derive(Parser)]
#[command(
    name = "relaykit",
    version,
    about = "Language-neutral communication gateway for AI agents"
)]
pub(crate) struct Cli {
    /// Output format
    #[arg(long, global = true, help_heading = "Global Options", value_enum, default_value_t = OutputFormat::Json)]
    output: OutputFormat,
    /// Print debug logs to stderr
    #[arg(long, global = true, help_heading = "Global Options")]
    debug: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Run the gateway between the messaging platform and the backend
    #[command(subcommand)]
    Gateway(GatewayCommand),
    /// Call the Telegram Bot API directly
    #[command(subcommand)]
    Telegram(TelegramCommand),
}

#[derive(Subcommand)]
pub(crate) enum GatewayCommand {
    /// Poll Telegram updates, post each normalized event to the backend, and send its replies until interrupted
    #[command(name = "start-gateway")]
    Start(ConfigFileArgs),
    /// Validate configuration and report the backend transport without contacting either service
    ValidateConfig(ConfigFileArgs),
}

#[derive(Subcommand)]
pub(crate) enum TelegramCommand {
    /// Send one Telegram message
    #[command(name = "send-message")]
    Send(SendMessageArgs),
}

#[derive(Args)]
pub(crate) struct ConfigFileArgs {
    /// Path of the RelayKit TOML config
    #[arg(long, default_value = "relaykit.toml")]
    config_file: PathBuf,
}

#[derive(Args)]
pub(crate) struct SendMessageArgs {
    /// Path of the RelayKit TOML config
    #[arg(long, default_value = "relaykit.toml")]
    config_file: PathBuf,
    /// Telegram chat ID
    #[arg(long, allow_negative_numbers = true)]
    pub(crate) chat_id: String,
    /// Message text
    #[arg(long)]
    pub(crate) text: String,
    /// Telegram forum topic ID (message_thread_id)
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
    pub(crate) thread_id: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct SendMessageReport {
    chat_id: String,
    thread_id: Option<String>,
    message_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct ValidateConfigReport {
    valid: bool,
    backend: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct StartGatewayReport {
    stopped_by: String,
}

fn main() {
    let code = match run() {
        Ok(()) => 0,
        Err(error) => {
            let _ = writeln!(io::stderr(), "error: {error}");
            error.exit_code()
        }
    };
    std::process::exit(code);
}

fn to_value<T: Serialize>(value: &T) -> Result<Value> {
    serde_json::to_value(value).map_err(|error| other(error.to_string()))
}

fn target_error(error: anyhow::Error) -> error::Error {
    target(format!("{error:#}"))
}

fn load(config_file: &Path) -> Result<Config> {
    Config::load(config_file).map_err(target_error)
}

fn load_gateway(config_file: &Path) -> Result<(TelegramClient, BackendClient)> {
    let config = load(config_file)?;
    let telegram = TelegramClient::from_config(&config.telegram).map_err(target_error)?;
    let backend = BackendClient::new(config.backend).map_err(target_error)?;
    Ok((telegram, backend))
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| other(error.to_string()))
}

fn build_env_filter(debug: bool, rust_log: Option<&str>) -> Result<EnvFilter> {
    let explicit = rust_log.map(str::trim).filter(|value| !value.is_empty());
    if debug {
        let base = match explicit {
            Some(spec) => EnvFilter::builder().parse_lossy(spec),
            None => EnvFilter::default(),
        };
        Ok(base.add_directive(
            "relaykit=debug"
                .parse()
                .map_err(|error| other(format!("{error}")))?,
        ))
    } else if let Some(spec) = explicit {
        Ok(EnvFilter::builder().parse_lossy(spec))
    } else {
        Ok(EnvFilter::new("relaykit=info"))
    }
}

fn write_output(mut writer: impl Write, rendered: &str) -> Result<()> {
    match writer
        .write_all(rendered.as_bytes())
        .and_then(|()| writer.flush())
    {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(other(format!("failed to write output: {error}"))),
    }
}

fn run() -> Result<()> {
    let mut root = Cli::command();
    root.build();
    let argv = grammar::prepare(&root, std::env::args_os().collect())?;

    let cli = match Cli::try_parse_from(&argv) {
        Ok(cli) => cli,
        Err(error) => {
            let code = if error.use_stderr() { 252 } else { 0 };
            let _ = error.print();
            std::process::exit(code);
        }
    };

    let rust_log = std::env::var(EnvFilter::DEFAULT_ENV).ok();
    let filter = build_env_filter(cli.debug, rust_log.as_deref())?;
    tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(io::stderr)
                .with_filter(filter_fn(|metadata| {
                    metadata.target() == "relaykit" || metadata.target().starts_with("relaykit::")
                })),
        )
        .init();
    tracing::debug!("parsed arguments");

    let (name, value) = match cli.command {
        Command::Gateway(GatewayCommand::Start(args)) => {
            let (telegram, backend) = load_gateway(&args.config_file)?;
            runtime()?
                .block_on(relaykit::serve::run(telegram, backend))
                .map_err(|error| {
                    if error
                        .downcast_ref::<relaykit::telegram::TelegramError>()
                        .is_some()
                    {
                        target_error(error)
                    } else {
                        other(format!("{error:#}"))
                    }
                })?;
            let report = StartGatewayReport {
                stopped_by: "SIGINT".to_owned(),
            };
            ("start-gateway", to_value(&report)?)
        }
        Command::Gateway(GatewayCommand::ValidateConfig(args)) => {
            let (_, backend) = load_gateway(&args.config_file)?;
            let report = ValidateConfigReport {
                valid: true,
                backend: backend.transport(),
            };
            ("validate-config", to_value(&report)?)
        }
        Command::Telegram(TelegramCommand::Send(args)) => {
            let thread_id = args.thread_id.map(|id| id.to_string());
            let config = load(&args.config_file)?;
            let telegram = TelegramClient::from_config(&config.telegram).map_err(target_error)?;
            let message = runtime()?
                .block_on(telegram.send_message(
                    &args.chat_id,
                    thread_id.as_deref(),
                    &args.text,
                    None,
                ))
                .map_err(|error| target(format!("{error:#}")))?;
            let report = SendMessageReport {
                chat_id: args.chat_id,
                thread_id,
                message_id: message.get("message_id").map(|id| match id {
                    Value::String(id) => id.clone(),
                    id => id.to_string(),
                }),
            };
            ("send-message", to_value(&report)?)
        }
    };

    let rendered = output::render(&grammar::pascal_case(name), Response { value }, cli.output)?;
    write_output(io::stdout().lock(), &rendered)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FailingWriter(io::ErrorKind);

    impl Write for FailingWriter {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(self.0, "synthetic io error"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn write_output_ignores_broken_pipe_and_reports_other_io_errors() {
        assert!(write_output(FailingWriter(io::ErrorKind::BrokenPipe), "ok\n").is_ok());
        let err = write_output(FailingWriter(io::ErrorKind::Other), "ok\n").unwrap_err();
        assert_eq!(err.exit_code(), 255);
    }

    #[test]
    fn build_env_filter_preserves_explicit_rust_log_unless_debug_is_set() {
        let trace_filter = build_env_filter(false, Some("relaykit=trace")).unwrap();
        assert!(format!("{trace_filter}").contains("trace"));

        let default_filter = build_env_filter(false, None).unwrap();
        assert!(format!("{default_filter}").contains("info"));

        let debug_filter = build_env_filter(true, Some("relaykit=warn")).unwrap();
        assert!(format!("{debug_filter}").contains("debug"));
    }
}
