//! Taildrop CLI entry point.

#[cfg(not(target_os = "linux"))]
compile_error!("the Taildrop CLI supports Linux only");

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
mod cli;
#[cfg(target_os = "linux")]
mod commands;
#[cfg(target_os = "linux")]
mod exit;
#[cfg(target_os = "linux")]
mod output;

#[cfg(target_os = "linux")]
use clap::Parser;
#[cfg(target_os = "linux")]
use taildrop_core::AppConfig;
#[cfg(target_os = "linux")]
use tracing_subscriber::EnvFilter;

#[cfg(target_os = "linux")]
use crate::cli::{Cli, Command};
#[cfg(target_os = "linux")]
use crate::commands::AppContext;
#[cfg(target_os = "linux")]
use crate::exit::{CliError, CliResult};
#[cfg(target_os = "linux")]
use crate::output::OutputContext;

#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let config_dir = cli
        .config_dir
        .clone()
        .unwrap_or_else(taildrop_core::identity::default_config_dir);

    let provisional_output =
        OutputContext::new(cli.format, cli.json, cli.quiet, cli.no_color, None, None);

    let config = match AppConfig::load(&config_dir) {
        Ok(config) => config,
        Err(_err) if matches!(cli.command, Command::Doctor(_)) => AppConfig::default(),
        Err(err) => {
            let cli_err = CliError::general(err);
            provisional_output.print_error(&cli_err);
            std::process::exit(cli_err.exit_code());
        }
    };

    let output = OutputContext::new(
        cli.format,
        cli.json,
        cli.quiet,
        cli.no_color,
        config.cli.format.as_deref(),
        config.cli.color.as_deref(),
    );

    init_tracing(&cli, &output);

    let ctx = AppContext {
        config_dir,
        config,
        output,
        dry_run: cli.dry_run,
        non_interactive: cli.non_interactive,
        standalone: cli.standalone,
        socket: cli.socket.clone(),
    };

    let result: CliResult<()> = match cli.command {
        Command::Status => commands::status::run(&ctx).await,
        Command::Peers(args) => commands::peers::run(&ctx, args).await,
        Command::Trust(args) => commands::trust::run(&ctx, args).await,
        Command::Config(args) => commands::config::run(&ctx, args),
        Command::Send(args) => commands::send::run(&ctx, args).await,
        Command::Daemon(args) => commands::daemon::run(&ctx, args).await,
        Command::Service(args) => commands::service::run(&ctx, args).await,
        Command::Doctor(args) => commands::doctor::run(&ctx, args).await,
        Command::Update(args) => commands::update::run(&ctx, args).await,
        Command::Uninstall(args) => commands::uninstall::run(&ctx, args).await,
        Command::Pair(args) => commands::pair::run(&ctx, args).await,
        Command::Completions { shell } => commands::completions::run(shell),
        Command::Inbox(args) => commands::inbox::run(&ctx, args).await,
        Command::Receive(args) => commands::receive::run(&ctx, args).await,
        Command::History(args) => commands::history::run(&ctx, args).await,
        Command::App(args) => commands::app::run(&ctx, args),
        Command::Cli(args) => commands::introspect::run_cli_meta(&ctx, args),
        Command::Schema(args) => commands::introspect::run_schema(&ctx, args),
    };

    if let Err(err) = result {
        ctx.output.print_error(&err);
        std::process::exit(err.exit_code());
    }
}

#[cfg(target_os = "linux")]
fn init_tracing(cli: &Cli, output: &OutputContext) {
    let is_daemon = matches!(&cli.command, Command::Daemon(_));
    let default_level = if is_daemon { "info" } else { "warn" };

    let spec = if cli.quiet {
        "off".to_string()
    } else if let Some(level) = cli.log_level {
        level.as_str().to_string()
    } else if cli.verbose > 0 {
        if cli.verbose >= 2 {
            "trace".to_string()
        } else {
            "debug".to_string()
        }
    } else {
        match std::env::var("RUST_LOG") {
            Ok(value) if !value.trim().is_empty() => value,
            _ => default_level.to_string(),
        }
    };

    let filter = EnvFilter::try_new(&spec).unwrap_or_else(|_| EnvFilter::new(default_level));
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(output.use_stderr_color())
        .try_init();
}
