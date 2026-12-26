mod backend;
mod config;
#[cfg(test)]
mod conformance;
mod discord;
mod error;
mod grammar;
mod output;
mod protocol;
mod serve;
mod slack;
mod state;
mod telegram;
#[cfg(test)]
mod test_support;
mod webhook;

use clap::{Args, CommandFactory, Parser, Subcommand};
use serde::Serialize;
use serde_json::Value;
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};
use tracing_subscriber::{
    EnvFilter, Layer, filter::filter_fn, layer::SubscriberExt, util::SubscriberInitExt,
};

use backend::BackendClient;
use config::Config;
use error::{Result, other, target};
use output::{OutputFormat, Response};
use serve::{Gateway, GatewayPolicy};
use telegram::{OutgoingMessage, ParseMode, TelegramClient, TelegramError};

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
    /// Pass file:// option values literally instead of reading the file (also RELAYKIT_NO_PARAMFILE=1)
    #[arg(long, global = true, help_heading = "Global Options")]
    pub(crate) no_paramfile: bool,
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
    /// Receive platform events, post each normalized event to the backend, and send its replies until interrupted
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
    /// Show the bot account that owns the configured token
    GetMe(ConfigFileArgs),
}

#[derive(Args)]
pub(crate) struct ConfigFileArgs {
    /// Path of the relaykit TOML config
    #[arg(long, default_value = "relaykit.toml")]
    config_file: PathBuf,
}

#[derive(Args)]
pub(crate) struct SendMessageArgs {
    /// Path of the relaykit TOML config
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
    /// Message ID to reply to in the same chat
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
    reply_to_message_id: Option<i64>,
    /// Telegram markup used to format the text
    #[arg(long, value_enum)]
    parse_mode: Option<ParseMode>,
    /// Deliver the message without a notification sound
    #[arg(long)]
    disable_notification: bool,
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
struct GetMeReport {
    id: String,
    username: Option<String>,
    first_name: String,
    can_join_groups: bool,
    can_read_all_group_messages: bool,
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
    stopped_by: &'static str,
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

fn load_telegram(config_file: &Path) -> Result<TelegramClient> {
    TelegramClient::from_config(
        &load(config_file)?
            .telegram
            .ok_or_else(|| target("missing [telegram]"))?,
    )
    .map_err(target_error)
}

enum Service {
    Telegram(Box<Gateway>),
    Discord(webhook::Server<discord::Discord>),
    Slack(webhook::Server<slack::Slack>),
}

impl Service {
    fn backend(&self) -> &BackendClient {
        match self {
            Self::Telegram(g) => &g.backend,
            Self::Discord(g) => &g.backend,
            Self::Slack(g) => &g.backend,
        }
    }

    async fn run(self) -> Result<&'static str> {
        match self {
            Self::Telegram(g) => {
                let offset = g.policy.load_offset().map_err(target_error)?;
                serve::run(*g, offset).await
            }
            Self::Discord(g) => g.run().await,
            Self::Slack(g) => g.run().await,
        }
        .map_err(|error| {
            if error.downcast_ref::<TelegramError>().is_some() {
                target_error(error)
            } else {
                other(format!("{error:#}"))
            }
        })
    }
}

fn load_gateway(config_file: &Path) -> Result<Service> {
    let (config, backend) = load(config_file)?
        .into_gateway_parts()
        .map_err(target_error)?;
    if let Some(d) = config.discord {
        return Ok(Service::Discord(
            webhook::Server::new(
                d.listen,
                discord::Discord::new(&d.public_key).map_err(target_error)?,
                BackendClient::new(backend, None).map_err(target_error)?,
            )
            .map_err(target_error)?,
        ));
    }
    if let Some(s) = config.slack {
        return Ok(Service::Slack(
            webhook::Server::new(
                s.listen,
                slack::Slack::new(&s).map_err(target_error)?,
                BackendClient::with_secrets(backend, &[&s.token_env, &s.signing_secret_env])
                    .map_err(target_error)?,
            )
            .map_err(target_error)?,
        ));
    }
    let telegram = config
        .telegram
        .ok_or_else(|| target("missing [telegram]"))?;
    Ok(Service::Telegram(Box::new(Gateway {
        policy: GatewayPolicy::from_config(&telegram).map_err(target_error)?,
        telegram: TelegramClient::from_config(&telegram).map_err(target_error)?,
        backend: BackendClient::new(backend, telegram.token_env.as_deref())
            .map_err(target_error)?,
    })))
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
            let gateway = load_gateway(&args.config_file)?;

            let signal = runtime()?.block_on(gateway.run())?;
            let report = StartGatewayReport { stopped_by: signal };
            ("start-gateway", to_value(&report)?)
        }
        Command::Gateway(GatewayCommand::ValidateConfig(args)) => {
            let gateway = load_gateway(&args.config_file)?;
            let report = ValidateConfigReport {
                valid: true,
                backend: gateway.backend().transport(),
            };
            ("validate-config", to_value(&report)?)
        }
        Command::Telegram(TelegramCommand::Send(args)) => {
            let thread_id = args.thread_id.map(|id| id.to_string());
            let reply_to_message_id = args.reply_to_message_id.map(|id| id.to_string());
            let telegram = load_telegram(&args.config_file)?;
            let message = runtime()?
                .block_on(telegram.send_message(&OutgoingMessage {
                    chat_id: &args.chat_id,
                    thread_id: thread_id.as_deref(),
                    text: &args.text,
                    reply_to_message_id: reply_to_message_id.as_deref(),
                    parse_mode: args.parse_mode,
                    disable_notification: args.disable_notification,
                }))
                .map_err(|error| target(error.to_string()))?;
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
        Command::Telegram(TelegramCommand::GetMe(args)) => {
            let telegram = load_telegram(&args.config_file)?;
            let bot = runtime()?
                .block_on(telegram.get_me())
                .map_err(|error| target(error.to_string()))?;
            let report = GetMeReport {
                id: bot.id.to_string(),
                username: bot.username,
                first_name: bot.first_name,
                can_join_groups: bot.can_join_groups,
                can_read_all_group_messages: bot.can_read_all_group_messages,
            };
            ("get-me", to_value(&report)?)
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
