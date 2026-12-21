//! Command-line interface definitions.

use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use taildrop_core::TrustPolicy;

use crate::output::OutputFormat;

/// Release version: `TAILDROP_VERSION` from the release build, else the crate version.
pub const VERSION: &str = match option_env!("TAILDROP_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

#[derive(Parser, Debug)]
#[command(
    name = "taildrop",
    version = VERSION,
    about = "Pure P2P cross-device sharing (links, text, files) over Tailscale"
)]
pub struct Cli {
    /// Emit JSON on stdout (shorthand for --format json).
    #[arg(long, global = true)]
    pub json: bool,

    /// Output format.
    #[arg(long, global = true, value_enum, default_value = "auto")]
    pub format: OutputFormat,

    /// Suppress non-essential output and logging.
    #[arg(short, long, global = true)]
    pub quiet: bool,

    /// Increase log verbosity (-v for debug, -vv for trace).
    #[arg(short, long, global = true, action = ArgAction::Count)]
    pub verbose: u8,

    /// Log level (overrides RUST_LOG and verbosity flags).
    #[arg(long, global = true, value_enum, env = "TAILDROP_LOG")]
    pub log_level: Option<LogLevel>,

    /// Override the configuration directory.
    #[arg(long, global = true, env = "TAILDROP_CONFIG_DIR")]
    pub config_dir: Option<PathBuf>,

    /// Disable ANSI color output.
    #[arg(long, global = true)]
    pub no_color: bool,

    /// Never prompt; accept defaults and skip confirmations.
    #[arg(long, global = true, visible_alias = "yes")]
    pub non_interactive: bool,

    /// Show what a mutating command would do without changing state.
    #[arg(long, global = true)]
    pub dry_run: bool,

    /// Bypass any running local daemon and run standalone.
    #[arg(long, global = true)]
    pub standalone: bool,

    /// Override the local daemon control socket path.
    #[arg(long, global = true, env = "TAILDROP_SOCKET")]
    pub socket: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
    Off,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Trace => "trace",
            LogLevel::Debug => "debug",
            LogLevel::Info => "info",
            LogLevel::Warn => "warn",
            LogLevel::Error => "error",
            LogLevel::Off => "off",
        }
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Show local device identity, Tailscale status, directories, and peer counts.
    Status,

    /// Discover, add, remove, or probe peers.
    Peers(PeersArgs),

    /// Manage per-device trust policies.
    Trust(TrustArgs),

    /// Inspect and edit configuration.
    Config(ConfigArgs),

    /// Send files, a link, or text to a peer.
    Send(SendArgs),

    /// Run the background P2P receiver daemon.
    #[command(alias = "serve")]
    Daemon(DaemonArgs),

    /// Manage the user-level background daemon service.
    Service(ServiceArgs),

    /// Run diagnostics and optionally repair local setup.
    Doctor(DoctorArgs),

    /// Check for or install Taildrop updates from GitHub Releases.
    Update(UpdateArgs),

    /// Remove installed Taildrop binaries, desktop entry, and service.
    Uninstall(UninstallArgs),

    /// Print pairing details and a scannable QR code for this device.
    Pair(PairArgs),

    /// Generate a shell completion script.
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },

    /// Inspect and act on pending incoming drops from the running daemon.
    Inbox(InboxArgs),

    /// Receive a single drop headlessly and exit (supports `--stdout` and `--output`).
    Receive(ReceiveArgs),

    /// Show recent sent and received drops from the running daemon.
    History(HistoryArgs),

    /// Launch the Taildrop desktop GUI (`taildrop-app`).
    App(AppArgs),

    /// Discover Taildrop CLI commands by intent.
    Cli(CliMetaArgs),

    /// Print machine-readable JSON schema for CLI commands.
    Schema(SchemaArgs),
}

#[derive(Args, Debug, Clone)]
pub struct PeersArgs {
    #[command(subcommand)]
    pub command: Option<PeersCommand>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum PeersCommand {
    /// List discovered, saved, and gossiped peers.
    List {
        /// Port used when probing peers (defaults to configured port).
        #[arg(short, long)]
        port: Option<u16>,
        /// Only show peers ready to receive Taildrop offers.
        #[arg(long)]
        ready: bool,
        /// Only show online peers.
        #[arg(long)]
        online: bool,
    },
    /// Save a peer endpoint for discovery.
    Add { target: String },
    /// Remove a saved peer endpoint.
    Remove {
        target: String,
        /// Port used when resolving the target (defaults to configured port).
        #[arg(short, long)]
        port: Option<u16>,
    },
    /// Probe a single peer for Taildrop readiness.
    Probe {
        target: String,
        /// Port used when resolving the target (defaults to configured port).
        #[arg(short, long)]
        port: Option<u16>,
    },
}

#[derive(Args, Debug, Clone)]
pub struct TrustArgs {
    #[command(subcommand)]
    pub command: Option<TrustCommand>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum TrustCommand {
    /// List trusted peers and their policies.
    List,
    /// Set the trust policy for a device id or reachable peer.
    Set {
        peer: String,
        #[arg(value_enum)]
        policy: TrustPolicyArg,
    },
    /// Remove a trusted peer by device id.
    Remove { device_id: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum TrustPolicyArg {
    #[value(alias = "auto_accept")]
    AutoAccept,
    Prompt,
    Block,
}

impl TrustPolicyArg {
    pub fn to_policy(self) -> TrustPolicy {
        match self {
            TrustPolicyArg::AutoAccept => TrustPolicy::AutoAccept,
            TrustPolicyArg::Prompt => TrustPolicy::Prompt,
            TrustPolicyArg::Block => TrustPolicy::Block,
        }
    }
}

#[derive(Args, Debug, Clone)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: Option<ConfigCommand>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ConfigCommand {
    /// List all configuration keys with configured and effective values.
    List,
    /// Show one configuration key.
    Get { key: String },
    /// Set a configuration key.
    Set { key: String, value: String },
    /// Unset a configuration key.
    Unset { key: String },
    /// Print the configuration file path.
    Path,
}

#[derive(Args, Debug, Clone)]
pub struct SendArgs {
    /// Target peer hostname, Tailscale DNS name, or ip[:port].
    pub target: Option<String>,
    /// Files or a URL to send (omit when using --text).
    pub items: Vec<String>,
    /// Send a plain text snippet instead of files/links.
    #[arg(short, long)]
    pub text: Option<String>,
    /// Send a link URL.
    #[arg(long)]
    pub url: Option<String>,
    /// Optional title for a link.
    #[arg(long)]
    pub title: Option<String>,
    /// Filename to use when sending piped stdin as a file.
    #[arg(long)]
    pub filename: Option<String>,
    /// Target peer port (when not specified in target).
    #[arg(short, long)]
    pub port: Option<u16>,
    /// Do not wait for the receiver to finish downloading. Files need a running daemon.
    #[arg(long)]
    pub no_wait: bool,
    /// Seconds to wait for a receiver response.
    #[arg(long, default_value_t = 300)]
    pub timeout: u64,
}

#[derive(Args, Debug, Clone)]
pub struct DaemonArgs {
    /// Explicit bind address (defaults to your Tailscale IPv4 on --port).
    #[arg(short, long)]
    pub bind: Option<SocketAddr>,
    /// Listening port (defaults to configured port).
    #[arg(short, long)]
    pub port: Option<u16>,
    /// Directory where received files are saved.
    #[arg(short, long)]
    pub download_dir: Option<PathBuf>,
    /// Require explicit approval instead of auto-accepting incoming drops.
    #[arg(long)]
    pub prompt: bool,
    /// Auto-accept incoming drops (default unless --prompt).
    #[arg(long, conflicts_with = "prompt")]
    pub auto_accept: bool,
}

#[derive(Args, Debug, Clone)]
pub struct ServiceArgs {
    #[command(subcommand)]
    pub command: Option<ServiceCommand>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ServiceCommand {
    /// Install the user-level background daemon service.
    Install {
        /// Listening port (defaults to configured port).
        #[arg(short, long)]
        port: Option<u16>,
        /// Directory where received files are saved.
        #[arg(short, long)]
        download_dir: Option<PathBuf>,
        /// Require explicit approval instead of auto-accepting incoming drops.
        #[arg(long)]
        prompt: bool,
        /// Don't start the Taildrop tray icon (`taildrop-app --background`) at login.
        #[arg(long)]
        no_tray: bool,
    },
    /// Remove the user-level background daemon service and its tray autostart.
    Uninstall,
    /// Start the background daemon service.
    Start,
    /// Stop the background daemon service.
    Stop,
    /// Restart the background daemon service.
    Restart,
    /// Show the background daemon service status.
    Status,
    /// Show background daemon service logs.
    Logs {
        /// Follow log output.
        #[arg(short, long)]
        follow: bool,
        /// Number of lines to show.
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: usize,
    },
}

#[derive(Args, Debug, Clone)]
pub struct DoctorArgs {
    /// Attempt to repair issues that are found.
    #[arg(long)]
    pub fix: bool,
}

#[derive(Args, Debug, Clone)]
pub struct UpdateArgs {
    /// Check for an available update without installing it.
    #[arg(long)]
    pub check: bool,
    /// Install a specific release tag instead of the latest release.
    #[arg(long)]
    pub version: Option<String>,
}

#[derive(Args, Debug, Clone)]
pub struct UninstallArgs {
    /// Also remove configuration, identity, and trusted peer data.
    #[arg(long)]
    pub purge: bool,
}

#[derive(Args, Debug, Clone)]
pub struct PairArgs {
    /// Port to advertise in the pairing address (defaults to configured port).
    #[arg(short, long)]
    pub port: Option<u16>,
    /// Do not print the QR code.
    #[arg(long)]
    pub no_qr: bool,
}

#[derive(Args, Debug, Clone)]
pub struct InboxArgs {
    #[command(subcommand)]
    pub command: Option<InboxCommand>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum InboxCommand {
    /// List pending incoming drops.
    List,
    /// Accept one or all pending incoming drops.
    Accept {
        /// Offer ID to accept (omit with --all).
        offer_id: Option<String>,
        /// Accept all pending incoming drops.
        #[arg(long)]
        all: bool,
    },
    /// Reject one or all pending incoming drops.
    Reject {
        /// Offer ID to reject (omit with --all).
        offer_id: Option<String>,
        /// Reject all pending incoming drops.
        #[arg(long)]
        all: bool,
    },
    /// Watch incoming drops in real time.
    Watch,
}

#[derive(Args, Debug, Clone)]
pub struct ReceiveArgs {
    /// Explicit bind address (defaults to your Tailscale IPv4 on --port).
    #[arg(short, long)]
    pub bind: Option<SocketAddr>,
    /// Listening port (defaults to configured port).
    #[arg(short, long)]
    pub port: Option<u16>,
    /// Destination path for the received file, text, or link.
    #[arg(short, long, conflicts_with = "stdout")]
    pub output: Option<PathBuf>,
    /// Write received payload bytes directly to stdout.
    #[arg(long, conflicts_with = "output")]
    pub stdout: bool,
    /// Seconds to wait for a drop to arrive.
    #[arg(long, default_value_t = 300)]
    pub timeout: u64,
}

#[derive(Args, Debug, Clone)]
pub struct HistoryArgs {
    /// Maximum number of history entries to show.
    #[arg(short = 'n', long, default_value_t = 20)]
    pub limit: usize,
}

#[derive(Args, Debug, Clone)]
pub struct AppArgs {
    /// Start the desktop app minimized in the system tray.
    #[arg(long)]
    pub background: bool,
}

#[derive(Args, Debug, Clone)]
pub struct CliMetaArgs {
    #[command(subcommand)]
    pub command: CliMetaCommand,
}

#[derive(Subcommand, Debug, Clone)]
pub enum CliMetaCommand {
    /// Search Taildrop CLI commands by intent.
    Search {
        /// Search terms describing what you want to do.
        query: Vec<String>,
        /// Maximum number of results to return.
        #[arg(short = 'n', long, default_value_t = 5)]
        limit: usize,
    },
}

#[derive(Args, Debug, Clone)]
pub struct SchemaArgs {
    /// Command path to describe (omit for the full CLI tree).
    pub command: Vec<String>,
}
