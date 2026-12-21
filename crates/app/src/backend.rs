//! Where the app's Taildrop node lives.
//!
//! On Linux, a `taildrop daemon` (usually the installed user service) may already own
//! the listener port. The app then drives that daemon over its control socket instead of
//! starting a second node that would fail to bind. With no daemon, the app runs its own node
//! in-process, as before. Android always runs its own node.

#[cfg(daemon_backend)]
use std::ffi::OsStr;
use std::net::{Ipv4Addr, SocketAddr};
#[cfg(daemon_backend)]
use std::os::unix::ffi::OsStrExt;
#[cfg(daemon_backend)]
use std::os::unix::fs::MetadataExt;
#[cfg(daemon_backend)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(daemon_backend)]
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
#[cfg(daemon_backend)]
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use taildrop_core::{
    AppConfig, DropEvent, DropRecord, NodeConfig, OfferResponse, PeerStatus, TaildropNode,
};
#[cfg(daemon_backend)]
use taildrop_core::{DropDirection, DropStatus, OfferPayload};
use tokio::sync::broadcast::{self, error::RecvError};

#[cfg(daemon_backend)]
use taildrop_core::control::{ControlClient, ControlEvent, ControlEventStream};

/// How long to keep retrying a daemon that went away before taking the port ourselves.
/// Covers `systemctl --user restart` and the service's `RestartSec=5`.
#[cfg(daemon_backend)]
pub(crate) const DAEMON_RECONNECT_GRACE: Duration = Duration::from_secs(15);
/// Quiet period after a service restart while the `Type=simple` daemon opens its control socket,
/// so we don't flash a misleading "Start it with `taildrop service start`" banner.
#[cfg(daemon_backend)]
pub(crate) const SERVICE_START_GRACE: Duration = Duration::from_secs(3);
#[cfg(daemon_backend)]
const DAEMON_RETRY_INTERVAL: Duration = Duration::from_millis(500);
#[cfg(daemon_backend)]
const DAEMON_FAST_RETRY_INTERVAL: Duration = Duration::from_millis(100);
#[cfg(daemon_backend)]
const DAEMON_INSPECT_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(daemon_backend)]
const WORK_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(daemon_backend)]
const OLD_DAEMON_EVENT_WINDOW: Duration = Duration::from_secs(3);
#[cfg(daemon_backend)]
const OLD_DAEMON_HISTORY_LIMIT: usize = 64;
#[cfg(daemon_backend)]
const SERVICE_RESTART_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(daemon_backend)]
const OUTGOING_RECENT_WINDOW_SECS: u64 = 15;
#[cfg(daemon_backend)]
const OUTGOING_PENDING_FILE_WINDOW_SECS: u64 = 300;

#[derive(Clone)]
pub(crate) enum Backend {
    Local(Arc<TaildropNode>),
    #[cfg(daemon_backend)]
    Daemon(Arc<Daemon>),
}

#[cfg(daemon_backend)]
pub(crate) struct Daemon {
    socket: PathBuf,
}

pub(crate) struct Summary {
    pub device_name: String,
    pub listen_addr: SocketAddr,
    pub tailscale_ip: Option<Ipv4Addr>,
}

pub(crate) fn control_socket_path() -> PathBuf {
    taildrop_core::control::default_control_socket_path(
        &taildrop_core::identity::default_config_dir(),
    )
}

/// Use a running daemon if one answers, otherwise start an in-process node.
///
/// When the background service is installed, the daemon owns the Taildrop port: the app
/// only ever waits for it, so a tray app started at login (or left running across
/// `taildrop service stop`) never holds the port and blocks the service. Without the
/// service, a daemon that stays away for `grace` is replaced by an in-process node.
/// `on_wait` runs once, with a message for the UI, after `quiet_wait` has elapsed.
pub(crate) async fn connect(
    socket: &std::path::Path,
    grace: Duration,
    quiet_wait: Duration,
    on_wait: impl FnOnce(String),
) -> Result<Backend> {
    #[cfg(daemon_backend)]
    {
        let started = tokio::time::Instant::now();
        let mut on_wait = Some(on_wait);
        loop {
            if let Some(daemon) = try_daemon(socket).await {
                return Ok(daemon);
            }
            let service = service_unit_installed();
            let elapsed = started.elapsed();
            if !service && elapsed >= grace {
                break;
            }
            if elapsed >= quiet_wait
                && let Some(on_wait) = on_wait.take()
            {
                on_wait(if service {
                    "Waiting for the Taildrop service. Start it with `taildrop service start`."
                        .to_string()
                } else {
                    "Lost the Taildrop daemon. Reconnecting…".to_string()
                });
            }
            let delay = if elapsed < quiet_wait {
                DAEMON_FAST_RETRY_INTERVAL
            } else {
                DAEMON_RETRY_INTERVAL
            };
            tokio::time::sleep(delay).await;
        }
    }
    #[cfg(not(daemon_backend))]
    let _ = (grace, quiet_wait, on_wait);

    let config = local_node_config(taildrop_core::identity::default_config_dir())?;
    match TaildropNode::start(config).await {
        Ok(node) => Ok(Backend::Local(Arc::new(node))),
        Err(err) if is_addr_in_use(&err) => {
            // A daemon may have bound the port but not opened its socket yet.
            #[cfg(daemon_backend)]
            for _ in 0..6 {
                tokio::time::sleep(DAEMON_RETRY_INTERVAL).await;
                if let Some(daemon) = try_daemon(socket).await {
                    return Ok(daemon);
                }
            }
            Err(err.context(format!(
                "the Taildrop port is in use, and no Taildrop daemon answers at {}",
                socket.display()
            )))
        }
        Err(err) => Err(err),
    }
}

/// Settings for the in-process node, taken from the same `config.toml` the daemon uses. An
/// unreadable config is an error, so a node never starts with looser settings than chosen.
fn local_node_config(config_dir: PathBuf) -> Result<NodeConfig> {
    let config = AppConfig::load(&config_dir)?;
    Ok(NodeConfig {
        port: config.effective_port(),
        download_dir: config.effective_download_dir(),
        auto_accept_from_config: true,
        config_dir,
        ..NodeConfig::default()
    })
}

/// Live work on the node/daemon that would be interrupted by an immediate restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActiveWork {
    None,
    Transferring,
    PendingIncoming,
}

#[cfg(daemon_backend)]
fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Immediate active work classification for older daemons that do not populate
/// `DaemonStatus::active_transfers`:
/// - Incoming `Transferring` and `PendingApproval` are authoritative.
/// - Outgoing `PendingApproval` text/link offers are ignored because receiver approval/rejection
///   never updates the sender and requires no surviving sender process.
/// - Recent outgoing `PendingApproval` file offers (within 5 minutes) count as active because
///   restarting destroys the sender's in-memory file mappings.
/// - Recent outgoing `Transferring` records (within 15 seconds) count as active immediately;
///   older outgoing `Transferring` records are checked via the live control event stream so slow,
///   multi-file, and small-file transfers are not missed.
#[cfg(daemon_backend)]
fn classify_legacy_active_work(records: &[DropRecord], now_unix: u64) -> Option<ActiveWork> {
    if records.iter().any(|r| {
        r.direction == DropDirection::Incoming
            && matches!(r.status, DropStatus::Transferring { .. })
    }) {
        return Some(ActiveWork::Transferring);
    }
    if records.iter().any(|r| {
        r.direction == DropDirection::Incoming && matches!(r.status, DropStatus::PendingApproval)
    }) {
        return Some(ActiveWork::PendingIncoming);
    }
    if records.iter().any(|r| {
        r.direction == DropDirection::Outgoing
            && matches!(r.status, DropStatus::PendingApproval)
            && matches!(r.payload, OfferPayload::Files { .. })
            && now_unix.saturating_sub(r.timestamp_unix) <= OUTGOING_PENDING_FILE_WINDOW_SECS
    }) {
        return Some(ActiveWork::Transferring);
    }
    if records.iter().any(|r| {
        r.direction == DropDirection::Outgoing
            && matches!(r.status, DropStatus::Transferring { .. })
            && now_unix.saturating_sub(r.timestamp_unix) <= OUTGOING_RECENT_WINDOW_SECS
    }) {
        return Some(ActiveWork::Transferring);
    }
    None
}

#[cfg(daemon_backend)]
fn has_older_outgoing_transfer(records: &[DropRecord]) -> bool {
    records.iter().any(|r| {
        r.direction == DropDirection::Outgoing
            && matches!(r.status, DropStatus::Transferring { .. })
    })
}

#[cfg(daemon_backend)]
async fn observe_legacy_transfer_events(
    events: &mut ControlEventStream,
    window: Duration,
) -> Result<ActiveWork> {
    let deadline = tokio::time::Instant::now() + window;
    loop {
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            return Ok(ActiveWork::None);
        };
        match tokio::time::timeout(remaining, events.next_event()).await {
            Err(_) => return Ok(ActiveWork::None),
            Ok(Ok(Some(
                ControlEvent::OutgoingTransferProgress(_)
                | ControlEvent::OutgoingTransferCompleted { .. }
                | ControlEvent::TransferProgress(_)
                | ControlEvent::OfferAutoAccepted { .. }
                | ControlEvent::Lagged { .. },
            ))) => return Ok(ActiveWork::Transferring),
            Ok(Ok(Some(ControlEvent::OfferReceived { .. }))) => {
                return Ok(ActiveWork::PendingIncoming);
            }
            Ok(Ok(Some(_))) => continue,
            Ok(Ok(None)) => anyhow::bail!("daemon event stream closed during activity check"),
            Ok(Err(err)) => return Err(err),
        }
    }
}

#[cfg(daemon_backend)]
async fn detect_daemon_active_work(
    socket: &Path,
    client: &mut ControlClient,
    legacy_event_window: Duration,
) -> Result<ActiveWork> {
    let status = client.status().await?;
    if status.pending_inbox > 0 {
        return Ok(ActiveWork::PendingIncoming);
    }
    if let Some(active) = status.active_transfers {
        return Ok(if active > 0 {
            ActiveWork::Transferring
        } else {
            ActiveWork::None
        });
    }

    // Legacy daemon fallback (pre-`active_transfers`): subscribe before reading a bounded
    // history slice so we neither exceed the 1 MiB frame cap nor miss events between reads.
    let mut events = ControlClient::connect(socket)
        .await?
        .subscribe_events()
        .await?;
    let records = client.list_history(Some(OLD_DAEMON_HISTORY_LIMIT)).await?;
    if let Some(work) = classify_legacy_active_work(&records, unix_now_secs()) {
        return Ok(work);
    }
    let history_truncated = status.history_count > records.len();
    if !history_truncated && !has_older_outgoing_transfer(&records) {
        return Ok(ActiveWork::None);
    }
    observe_legacy_transfer_events(&mut events, legacy_event_window).await
}

/// Outcome of checking whether the background systemd service needs a restart on startup.
#[cfg(daemon_backend)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RestartOutcome {
    /// No restart was needed (normal launch, no matching unit, or daemon already up to date).
    Skipped,
    /// `systemctl --user try-restart taildrop.service` succeeded.
    Restarted,
    /// The daemon is running a replaced binary, but has active transfers or pending offers.
    DeferredBusy { relaunched: bool },
    /// The daemon could not be verified as idle (inspection timed out or failed).
    DeferredUnverified { relaunched: bool },
    /// `systemctl` did not finish within `SERVICE_RESTART_TIMEOUT`.
    TimedOut { relaunched: bool },
    /// `systemctl` failed to run or exited non-zero.
    Failed { relaunched: bool, detail: String },
}

/// Candidate user-unit paths in systemd search order: `$XDG_CONFIG_HOME/systemd/user`
/// (when absolute) followed by `$HOME/.config/systemd/user`.
#[cfg(daemon_backend)]
fn candidate_service_unit_paths(
    xdg_config_home: Option<&Path>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(xdg) = xdg_config_home.filter(|p| !p.as_os_str().is_empty() && p.is_absolute()) {
        paths.push(xdg.join("systemd/user/taildrop.service"));
    }
    if let Some(home) = home.filter(|p| !p.as_os_str().is_empty()) {
        let fallback = home.join(".config/systemd/user/taildrop.service");
        if !paths.contains(&fallback) {
            paths.push(fallback);
        }
    }
    paths
}

/// Path of the installed `taildrop.service` user unit, if one exists on disk.
#[cfg(daemon_backend)]
fn service_unit_path() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    candidate_service_unit_paths(xdg.as_deref(), home.as_deref())
        .into_iter()
        .find(|p| p.exists())
}

/// Whether a user-level `taildrop.service` unit is present on disk.
#[cfg(daemon_backend)]
fn service_unit_installed() -> bool {
    service_unit_path().is_some()
}

#[cfg(daemon_backend)]
fn uses_custom_profile() -> bool {
    std::env::var_os("TAILDROP_CONFIG_DIR").is_some_and(|v| !v.is_empty())
        || std::env::var_os("TAILDROP_SOCKET").is_some_and(|v| !v.is_empty())
}

#[cfg(daemon_backend)]
fn sibling_cli_path() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.join("taildrop"))
}

#[cfg(daemon_backend)]
fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Extract the first systemd word from an `ExecStart=` value, respecting quotes and escapes.
#[cfg(daemon_backend)]
fn parse_first_systemd_word(input: &str) -> Option<String> {
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut has_word = false;
    let mut chars = input.trim_start().chars().peekable();

    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                } else {
                    current.push(c);
                }
                has_word = true;
            }
            None => {
                if c == '"' || c == '\'' {
                    quote = Some(c);
                    has_word = true;
                } else if c == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                    has_word = true;
                } else if c.is_whitespace() {
                    if has_word || !current.is_empty() {
                        return Some(current);
                    }
                } else {
                    current.push(c);
                    has_word = true;
                }
            }
        }
    }
    if has_word || !current.is_empty() {
        Some(current)
    } else {
        None
    }
}

#[cfg(daemon_backend)]
fn expand_systemd_specifiers(word: &str, home: Option<&Path>) -> String {
    let mut out = String::with_capacity(word.len());
    let mut chars = word.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next() {
                Some('%') => out.push('%'),
                Some('h') => {
                    if let Some(home) = home {
                        out.push_str(&home.to_string_lossy());
                    } else {
                        out.push_str("%h");
                    }
                }
                Some(other) => {
                    out.push('%');
                    out.push(other);
                }
                None => out.push('%'),
            }
        } else if c == '$' {
            match chars.next() {
                Some('$') => out.push('$'),
                Some(other) => {
                    out.push('$');
                    out.push(other);
                }
                None => out.push('$'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Apply `ExecStart` directives from a unit or drop-in file onto `executable`.
/// An empty `ExecStart=` resets earlier values; whitespace around `=` is allowed per systemd syntax.
#[cfg(daemon_backend)]
fn apply_exec_start_directives(
    content: &str,
    home: Option<&Path>,
    executable: &mut Option<PathBuf>,
) {
    let mut in_service_section = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_service_section = trimmed == "[Service]";
            continue;
        }
        if !in_service_section {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        if key.trim() != "ExecStart" {
            continue;
        }
        let rest = value.trim();
        if rest.is_empty() {
            *executable = None;
            continue;
        }
        let rest = rest.trim_start_matches(['-', '@', ':', '+', '!']);
        if let Some(word) = parse_first_systemd_word(rest)
            && !word.is_empty()
        {
            *executable = Some(PathBuf::from(expand_systemd_specifiers(&word, home)));
        }
    }
}

/// Resolve the effective `ExecStart` executable for `unit_path`, including any drop-in overrides
/// under `<unit_path>.d/*.conf` in lexical order. Returns `None` if the unit or any drop-in
/// cannot be read, or if no effective `ExecStart` executable is defined.
#[cfg(daemon_backend)]
fn parse_effective_exec_start(unit_path: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let content = std::fs::read_to_string(unit_path).ok()?;
    let mut executable = None;
    apply_exec_start_directives(&content, home, &mut executable);

    let mut dropin_name = unit_path.file_name()?.to_os_string();
    dropin_name.push(".d");
    let dropin_dir = unit_path.parent()?.join(dropin_name);
    if dropin_dir.is_dir() {
        let mut confs: Vec<PathBuf> = std::fs::read_dir(&dropin_dir)
            .ok()?
            .collect::<std::io::Result<Vec<_>>>()
            .ok()?
            .into_iter()
            .map(|entry| entry.path())
            .filter(|path| path.extension() == Some(OsStr::new("conf")))
            .collect();
        confs.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        for conf in confs {
            let conf_content = std::fs::read_to_string(&conf).ok()?;
            apply_exec_start_directives(&conf_content, home, &mut executable);
        }
    }
    executable
}

#[cfg(daemon_backend)]
fn cgroup_is_taildrop_service(cgroup_contents: &str) -> bool {
    cgroup_contents.lines().any(|line| {
        line.rsplit(':')
            .next()
            .is_some_and(|path| path.rsplit('/').next() == Some("taildrop.service"))
    })
}

#[cfg(daemon_backend)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DaemonBinaryState {
    /// The running daemon is executing a deleted/replaced copy of `expected_exe`.
    Outdated,
    /// The running daemon is already executing the current binary inode on disk.
    Current,
    /// Could not confirm whether the binary was replaced (e.g. wrapper script or unreadable `/proc`).
    Unknown,
}

#[cfg(daemon_backend)]
fn classify_binary_state(proc_exe: &Path, expected_exe: &Path) -> DaemonBinaryState {
    let (Ok(proc_meta), Ok(expected_meta)) =
        (std::fs::metadata(proc_exe), std::fs::metadata(expected_exe))
    else {
        return DaemonBinaryState::Unknown;
    };
    if proc_meta.dev() == expected_meta.dev() && proc_meta.ino() == expected_meta.ino() {
        return DaemonBinaryState::Current;
    }
    let Ok(link) = std::fs::read_link(proc_exe) else {
        return DaemonBinaryState::Unknown;
    };
    let Some(stripped) = link.as_os_str().as_bytes().strip_suffix(b" (deleted)") else {
        return DaemonBinaryState::Unknown;
    };
    let orig = PathBuf::from(OsStr::from_bytes(stripped));
    if paths_match(&orig, expected_exe) {
        DaemonBinaryState::Outdated
    } else {
        DaemonBinaryState::Unknown
    }
}

#[cfg(daemon_backend)]
fn process_binary_state(pid: i32, expected_exe: &Path) -> DaemonBinaryState {
    classify_binary_state(&PathBuf::from(format!("/proc/{pid}/exe")), expected_exe)
}

#[cfg(daemon_backend)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DaemonWorkState {
    /// Work check was not needed because this daemon won't be restarted.
    NotChecked,
    Idle,
    Busy,
    Unknown,
}

#[cfg(daemon_backend)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RunningDaemon {
    in_taildrop_service: bool,
    binary_state: DaemonBinaryState,
    work_state: DaemonWorkState,
}

#[cfg(daemon_backend)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DaemonProbe {
    /// Confirmed no daemon is listening (`NotFound` or `ConnectionRefused`).
    NotListening,
    /// Socket connection failed for another reason (e.g. permission denied or resource limit).
    ConnectFailed,
    /// Connecting to the control socket timed out while the socket existed.
    TimedOut,
    /// Connected to a live daemon and gathered its identity and work status.
    Running(RunningDaemon),
}

#[cfg(daemon_backend)]
fn is_socket_not_listening(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            )
        })
    })
}

#[cfg(daemon_backend)]
async fn inspect_running_daemon(
    socket: &Path,
    expected_exe: &Path,
    relaunched: bool,
) -> DaemonProbe {
    let mut client =
        match tokio::time::timeout(DAEMON_INSPECT_TIMEOUT, ControlClient::connect(socket)).await {
            Ok(Ok(client)) => client,
            Ok(Err(err)) if is_socket_not_listening(&err) => return DaemonProbe::NotListening,
            Ok(Err(_)) => return DaemonProbe::ConnectFailed,
            Err(_) => return DaemonProbe::TimedOut,
        };

    let pid = client.peer_pid();
    let in_taildrop_service = pid
        .and_then(|pid| std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok())
        .is_some_and(|cgroup| cgroup_is_taildrop_service(&cgroup));
    let binary_state = pid
        .map(|pid| process_binary_state(pid, expected_exe))
        .unwrap_or(DaemonBinaryState::Unknown);

    // Only query active work when this daemon is actually a candidate for restart, so ordinary
    // startups with an up-to-date service (or a manual daemon) pay zero RPC or sampling cost.
    let may_restart = in_taildrop_service
        && (binary_state == DaemonBinaryState::Outdated
            || (binary_state == DaemonBinaryState::Unknown && relaunched));
    let work_state = if !may_restart {
        DaemonWorkState::NotChecked
    } else {
        match tokio::time::timeout(
            WORK_CHECK_TIMEOUT,
            detect_daemon_active_work(socket, &mut client, OLD_DAEMON_EVENT_WINDOW),
        )
        .await
        {
            Ok(Ok(ActiveWork::None)) => DaemonWorkState::Idle,
            Ok(Ok(ActiveWork::Transferring | ActiveWork::PendingIncoming)) => DaemonWorkState::Busy,
            Ok(Err(_)) | Err(_) => DaemonWorkState::Unknown,
        }
    };

    DaemonProbe::Running(RunningDaemon {
        in_taildrop_service,
        binary_state,
        work_state,
    })
}

#[cfg(daemon_backend)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RestartPlan {
    Skip,
    Restart,
    DeferBusy,
    DeferUnverified,
}

#[cfg(daemon_backend)]
fn decide_service_restart(
    unit_installed: bool,
    unit_matches_sibling: bool,
    custom_profile: bool,
    relaunched: bool,
    probe: DaemonProbe,
) -> RestartPlan {
    if !unit_installed || !unit_matches_sibling {
        return RestartPlan::Skip;
    }

    match probe {
        DaemonProbe::Running(d) if d.in_taildrop_service => match d.binary_state {
            DaemonBinaryState::Current => RestartPlan::Skip,
            DaemonBinaryState::Outdated => match d.work_state {
                DaemonWorkState::Idle => RestartPlan::Restart,
                DaemonWorkState::Busy => RestartPlan::DeferBusy,
                DaemonWorkState::Unknown | DaemonWorkState::NotChecked => {
                    RestartPlan::DeferUnverified
                }
            },
            DaemonBinaryState::Unknown => {
                if !relaunched {
                    RestartPlan::Skip
                } else {
                    match d.work_state {
                        DaemonWorkState::Idle => RestartPlan::Restart,
                        DaemonWorkState::Busy => RestartPlan::DeferBusy,
                        DaemonWorkState::Unknown | DaemonWorkState::NotChecked => {
                            RestartPlan::DeferUnverified
                        }
                    }
                }
            }
        },
        DaemonProbe::Running(_) => RestartPlan::Skip,
        DaemonProbe::TimedOut | DaemonProbe::ConnectFailed => {
            if relaunched && !custom_profile {
                RestartPlan::DeferUnverified
            } else {
                RestartPlan::Skip
            }
        }
        DaemonProbe::NotListening => {
            if relaunched && !custom_profile {
                RestartPlan::Restart
            } else {
                RestartPlan::Skip
            }
        }
    }
}

#[cfg(daemon_backend)]
#[derive(Debug, PartialEq, Eq)]
enum RestartCommandError {
    TimedOut,
    Failed(String),
}

#[cfg(daemon_backend)]
async fn run_try_restart_command(
    program: &str,
    timeout: Duration,
) -> std::result::Result<(), RestartCommandError> {
    let child = tokio::process::Command::new(program)
        .args(["--user", "try-restart", "taildrop.service"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| RestartCommandError::Failed(format!("failed to run `{program}`: {err}")))?;

    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| RestartCommandError::TimedOut)?
        .map_err(|err| {
            RestartCommandError::Failed(format!("failed waiting for `{program}`: {err}"))
        })?;

    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let detail = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        output.status.to_string()
    };
    Err(RestartCommandError::Failed(format!(
        "`{program} --user try-restart taildrop.service` failed ({}): {detail}",
        output.status
    )))
}

/// Move the background systemd service onto the newly installed binary after an in-app update
/// (or on startup if the running `taildrop.service` daemon is still executing a replaced binary,
/// which also covers updates from pre-v0.1.11 versions that did not set `TAILDROP_RELAUNCHED`).
///
/// A service the user stopped stays stopped (`try-restart`), unrelated service installations are
/// left alone, and a daemon with active transfers or pending offers is not interrupted.
#[cfg(daemon_backend)]
pub(crate) async fn restart_service_after_update(socket: &Path) -> RestartOutcome {
    let Some(unit_path) = service_unit_path() else {
        return RestartOutcome::Skipped;
    };
    let relaunched = taildrop_core::updater::is_relaunched();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let unit_exe = parse_effective_exec_start(&unit_path, home.as_deref());
    let sibling_cli = sibling_cli_path();
    let unit_matches_sibling = match (unit_exe.as_deref(), sibling_cli.as_deref()) {
        (Some(unit), Some(sibling)) => paths_match(unit, sibling),
        _ => false,
    };
    if !unit_matches_sibling {
        if relaunched {
            tracing::warn!(
                unit = %unit_path.display(),
                unit_exe = ?unit_exe,
                sibling_cli = ?sibling_cli,
                "skipping service restart: taildrop.service does not match the updated binary"
            );
        }
        return RestartOutcome::Skipped;
    }

    let expected_exe = unit_exe
        .as_deref()
        .expect("unit_matches_sibling requires a resolved unit executable");
    let probe = inspect_running_daemon(socket, expected_exe, relaunched).await;
    let plan = decide_service_restart(
        true,
        unit_matches_sibling,
        uses_custom_profile(),
        relaunched,
        probe,
    );

    match plan {
        RestartPlan::Skip => RestartOutcome::Skipped,
        RestartPlan::DeferBusy => RestartOutcome::DeferredBusy { relaunched },
        RestartPlan::DeferUnverified => RestartOutcome::DeferredUnverified { relaunched },
        RestartPlan::Restart => {
            match run_try_restart_command("systemctl", SERVICE_RESTART_TIMEOUT).await {
                Ok(()) => {
                    tracing::info!(
                        "restarted the Taildrop service after the update, if it was running"
                    );
                    RestartOutcome::Restarted
                }
                Err(RestartCommandError::TimedOut) => RestartOutcome::TimedOut { relaunched },
                Err(RestartCommandError::Failed(detail)) => {
                    RestartOutcome::Failed { relaunched, detail }
                }
            }
        }
    }
}

#[cfg(daemon_backend)]
async fn try_daemon(socket: &std::path::Path) -> Option<Backend> {
    let mut client = ControlClient::connect(socket).await.ok()?;
    match client.status().await {
        Ok(status) => {
            tracing::info!(
                socket = %socket.display(),
                listen_addr = %status.listen_addr,
                "using the running Taildrop daemon"
            );
            Some(Backend::Daemon(Arc::new(Daemon {
                socket: socket.to_path_buf(),
            })))
        }
        Err(err) => {
            tracing::warn!(socket = %socket.display(), "Taildrop daemon socket didn't answer: {err:#}");
            None
        }
    }
}

fn is_addr_in_use(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::AddrInUse)
    })
}

#[cfg(daemon_backend)]
impl Daemon {
    /// One connection per request: requests run concurrently and a slow send never blocks
    /// another, and a restarted daemon is picked up without extra state.
    async fn client(&self) -> Result<ControlClient> {
        ControlClient::connect(&self.socket).await
    }
}

impl Backend {
    pub(crate) fn is_daemon(&self) -> bool {
        match self {
            Backend::Local(_) => false,
            #[cfg(daemon_backend)]
            Backend::Daemon(_) => true,
        }
    }

    pub(crate) async fn summary(&self) -> Result<Summary> {
        match self {
            Backend::Local(node) => Ok(Summary {
                device_name: node.identity.name.clone(),
                listen_addr: node.listen_addr,
                tailscale_ip: node.tailscale_ip().await,
            }),
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => {
                let status = d.client().await?.status().await?;
                Ok(Summary {
                    device_name: status.device_name,
                    listen_addr: status.listen_addr,
                    tailscale_ip: status.tailscale_ip,
                })
            }
        }
    }

    pub(crate) async fn peers(&self) -> Result<Vec<PeerStatus>> {
        match self {
            Backend::Local(node) => Ok(node.peers().await),
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => d.client().await?.list_peers(0, false).await,
        }
    }

    pub(crate) async fn refresh_peers(&self, port: u16) -> Result<Vec<PeerStatus>> {
        match self {
            Backend::Local(node) => node.refresh_peers(port).await,
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => d.client().await?.list_peers(port, true).await,
        }
    }

    pub(crate) async fn tailscale_ip(&self) -> Option<Ipv4Addr> {
        match self {
            Backend::Local(node) => node.tailscale_ip().await,
            #[cfg(daemon_backend)]
            Backend::Daemon(_) => self.summary().await.ok()?.tailscale_ip,
        }
    }

    /// The node's records; empty when the daemon can't be reached (merging empty is a no-op).
    pub(crate) async fn records(&self) -> Vec<DropRecord> {
        match self {
            Backend::Local(node) => node.records().await,
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => {
                let result = async { d.client().await?.list_history(None).await }.await;
                result.unwrap_or_else(|err| {
                    tracing::warn!("couldn't read records from the daemon: {err:#}");
                    Vec::new()
                })
            }
        }
    }

    /// Check the live node or daemon for active transfers or incoming pending drops.
    /// Bounded by `WORK_CHECK_TIMEOUT` when querying a daemon so an unresponsive daemon
    /// fails closed instead of hanging the update flow.
    pub(crate) async fn active_work(&self) -> Result<ActiveWork> {
        match self {
            Backend::Local(node) => {
                if !node.pending_incoming().await.is_empty() {
                    return Ok(ActiveWork::PendingIncoming);
                }
                if node.active_transfers_count().await > 0 {
                    return Ok(ActiveWork::Transferring);
                }
                Ok(ActiveWork::None)
            }
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => tokio::time::timeout(WORK_CHECK_TIMEOUT, async {
                let mut client = d.client().await?;
                detect_daemon_active_work(&d.socket, &mut client, OLD_DAEMON_EVENT_WINDOW).await
            })
            .await
            .map_err(|_| anyhow::anyhow!("timed out checking daemon for active transfers"))?,
        }
    }

    pub(crate) async fn add_peer(&self, target: &str) -> Result<PeerStatus> {
        match self {
            Backend::Local(node) => node.add_manual_peer(target).await,
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => d.client().await?.add_peer(target).await,
        }
    }

    pub(crate) async fn send_files(
        &self,
        peer_addr: SocketAddr,
        peer_name: String,
        paths: Vec<PathBuf>,
    ) -> Result<OfferResponse> {
        match self {
            Backend::Local(node) => node.send_files(peer_addr, peer_name, paths).await,
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => {
                // The daemon runs as this user on this machine, but may have another working
                // directory, so hand it absolute paths.
                let paths = paths.into_iter().map(absolute).collect();
                d.client()
                    .await?
                    .send_files(peer_addr, peer_name, paths)
                    .await
            }
        }
    }

    pub(crate) async fn send_link(
        &self,
        peer_addr: SocketAddr,
        peer_name: String,
        url: String,
        title: Option<String>,
    ) -> Result<OfferResponse> {
        match self {
            Backend::Local(node) => node.send_link(peer_addr, peer_name, url, title).await,
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => {
                d.client()
                    .await?
                    .send_link(peer_addr, peer_name, url, title)
                    .await
            }
        }
    }

    pub(crate) async fn send_text(
        &self,
        peer_addr: SocketAddr,
        peer_name: String,
        text: String,
    ) -> Result<OfferResponse> {
        match self {
            Backend::Local(node) => node.send_text(peer_addr, peer_name, text).await,
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => {
                d.client()
                    .await?
                    .send_text(peer_addr, peer_name, text)
                    .await
            }
        }
    }

    pub(crate) async fn accept_offer(&self, offer_id: uuid::Uuid) -> Result<()> {
        match self {
            Backend::Local(node) => node.accept_offer(offer_id).await,
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => d.client().await?.accept_offer(offer_id).await,
        }
    }

    pub(crate) async fn reject_offer(&self, offer_id: uuid::Uuid) -> Result<()> {
        match self {
            Backend::Local(node) => node.reject_offer(offer_id).await,
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => d.client().await?.reject_offer(offer_id).await,
        }
    }

    pub(crate) async fn events(&self) -> Result<Events> {
        match self {
            Backend::Local(node) => Ok(Events::Local(node.subscribe())),
            #[cfg(daemon_backend)]
            Backend::Daemon(d) => Ok(Events::Daemon(d.client().await?.subscribe_events().await?)),
        }
    }
}

#[cfg(daemon_backend)]
fn absolute(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

pub(crate) enum Events {
    Local(broadcast::Receiver<DropEvent>),
    #[cfg(daemon_backend)]
    Daemon(ControlEventStream),
}

#[allow(clippy::large_enum_variant)] // short-lived, moved straight to its handler
pub(crate) enum EventItem {
    Event(DropEvent),
    /// Some events were dropped; the caller should resync records.
    Lagged(u64),
    /// The stream ended: the node shut down or the daemon went away.
    Closed,
}

impl Events {
    pub(crate) async fn next(&mut self) -> EventItem {
        match self {
            Events::Local(rx) => match rx.recv().await {
                Ok(event) => EventItem::Event(event),
                Err(RecvError::Lagged(skipped)) => EventItem::Lagged(skipped),
                Err(RecvError::Closed) => EventItem::Closed,
            },
            #[cfg(daemon_backend)]
            Events::Daemon(stream) => loop {
                match stream.next_event().await {
                    Ok(Some(ControlEvent::Lagged { skipped })) => {
                        return EventItem::Lagged(skipped);
                    }
                    Ok(Some(event)) => {
                        if let Some(event) = event.into_drop_event() {
                            return EventItem::Event(event);
                        }
                    }
                    Ok(None) => return EventItem::Closed,
                    Err(err) => {
                        tracing::warn!("daemon event stream failed: {err:#}");
                        return EventItem::Closed;
                    }
                }
            },
        }
    }
}

#[cfg(all(test, daemon_backend))]
mod tests {
    use super::*;
    use std::net::IpAddr;

    async fn test_node(name: &str, dir: &std::path::Path) -> TaildropNode {
        TaildropNode::start(NodeConfig {
            bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            port: 0,
            config_dir: dir.join("config"),
            download_dir: dir.join("downloads"),
            device_name: Some(name.into()),
            auto_accept_default: true,
            auto_accept_from_config: false,
            ephemeral_identity: true,
            tailscale_discovery: false,
        })
        .await
        .unwrap()
    }

    #[test]
    fn local_node_uses_the_saved_config() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = AppConfig::default();
        config.set("port", "8443").unwrap();
        config.set("download_dir", "/srv/drops").unwrap();
        config.save(tmp.path()).unwrap();

        let node = local_node_config(tmp.path().to_path_buf()).unwrap();
        assert_eq!(node.port, 8443);
        assert_eq!(node.download_dir, PathBuf::from("/srv/drops"));
        assert_eq!(node.config_dir, tmp.path());
        assert!(node.auto_accept_from_config);

        std::fs::write(tmp.path().join("config.toml"), "port = [").unwrap();
        assert!(local_node_config(tmp.path().to_path_buf()).is_err());
    }

    #[tokio::test]
    async fn drives_a_running_daemon_and_reports_when_it_goes_away() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = test_node("daemon", &tmp.path().join("d")).await;
        let peer = test_node("peer", &tmp.path().join("p")).await;
        let socket = tmp.path().join("control.sock");
        let server = taildrop_core::control::start_control_server(daemon.clone(), socket.clone())
            .await
            .unwrap();

        let backend = connect(&socket, Duration::ZERO, Duration::ZERO, |m| {
            panic!("waited: {m}")
        })
        .await
        .unwrap();
        assert!(backend.is_daemon());
        let summary = backend.summary().await.unwrap();
        assert_eq!(summary.device_name, "daemon");
        assert_eq!(summary.listen_addr, daemon.listen_addr);

        let mut events = backend.events().await.unwrap();
        backend
            .add_peer(&peer.listen_addr.to_string())
            .await
            .unwrap();
        assert!(
            backend
                .peers()
                .await
                .unwrap()
                .iter()
                .any(|p| p.addr == peer.listen_addr)
        );

        // A drop arriving at the daemon reaches the app as a node event.
        let sent = peer
            .send_text(daemon.listen_addr, "daemon".into(), "hello".into())
            .await
            .unwrap();
        let received = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let EventItem::Event(DropEvent::OfferAutoAccepted(offer)) = events.next().await {
                    return offer.offer_id;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(received, sent.offer_id);

        // Sends go out through the daemon, with relative paths made absolute.
        let file = tmp.path().join("note.txt");
        std::fs::write(&file, b"x").unwrap();
        let out = backend
            .send_files(peer.listen_addr, "peer".into(), vec![file])
            .await
            .unwrap();
        assert!(
            backend
                .records()
                .await
                .iter()
                .any(|r| r.offer_id == out.offer_id)
        );

        drop(server);
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let EventItem::Closed = events.next().await {
                    return;
                }
            }
        })
        .await;
        assert!(
            closed.is_ok(),
            "event stream should end when the daemon stops"
        );
    }

    #[tokio::test]
    async fn connect_quiet_wait_suppresses_banner_for_delayed_socket() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = test_node("daemon", &tmp.path().join("d")).await;
        let socket = tmp.path().join("control.sock");

        let socket_bg = socket.clone();
        let server_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            taildrop_core::control::start_control_server(daemon, socket_bg)
                .await
                .unwrap()
        });

        let waited = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waited_flag = waited.clone();
        let backend = connect(
            &socket,
            Duration::from_secs(2),
            Duration::from_secs(2),
            move |_msg| {
                waited_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            },
        )
        .await
        .unwrap();
        assert!(backend.is_daemon());
        assert!(
            !waited.load(std::sync::atomic::Ordering::SeqCst),
            "on_wait should not fire while the restarted daemon starts within quiet_wait"
        );

        let _server = server_task.await.unwrap();
    }

    #[tokio::test]
    async fn connect_fires_wait_notice_after_quiet_wait_and_still_connects() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = test_node("daemon", &tmp.path().join("d")).await;
        let socket = tmp.path().join("control.sock");

        let socket_bg = socket.clone();
        let server_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            taildrop_core::control::start_control_server(daemon, socket_bg)
                .await
                .unwrap()
        });

        let mut wait_message = None;
        let backend = connect(
            &socket,
            Duration::from_secs(2),
            Duration::from_millis(50),
            |msg| {
                wait_message = Some(msg);
            },
        )
        .await
        .unwrap();
        assert!(backend.is_daemon());
        assert!(
            wait_message.is_some(),
            "on_wait should fire once quiet_wait elapses"
        );

        let _server = server_task.await.unwrap();
    }

    #[test]
    fn candidate_service_unit_paths_prefers_absolute_xdg_and_falls_back_to_home() {
        let xdg = PathBuf::from("/custom/xdg");
        let home = PathBuf::from("/home/alice");
        assert_eq!(
            candidate_service_unit_paths(Some(&xdg), Some(&home)),
            vec![
                PathBuf::from("/custom/xdg/systemd/user/taildrop.service"),
                PathBuf::from("/home/alice/.config/systemd/user/taildrop.service"),
            ]
        );

        // Relative XDG_CONFIG_HOME is ignored per XDG Base Directory spec.
        let rel = PathBuf::from("relative/xdg");
        assert_eq!(
            candidate_service_unit_paths(Some(&rel), Some(&home)),
            vec![PathBuf::from(
                "/home/alice/.config/systemd/user/taildrop.service"
            )]
        );

        // Deduplicates when XDG_CONFIG_HOME == $HOME/.config.
        let same = PathBuf::from("/home/alice/.config");
        assert_eq!(
            candidate_service_unit_paths(Some(&same), Some(&home)),
            vec![PathBuf::from(
                "/home/alice/.config/systemd/user/taildrop.service"
            )]
        );
    }

    #[test]
    fn parse_effective_exec_start_handles_quotes_spaces_prefixes_specifiers_and_dropins() {
        let tmp = tempfile::tempdir().unwrap();
        let home = Path::new("/home/alice");
        let unit = tmp.path().join("taildrop.service");

        std::fs::write(
            &unit,
            "[Unit]\nExecStart=/ignored/wrong/section daemon\n\n\
             [Service]\nExecStart = %h/.local/bin/taildrop daemon\n",
        )
        .unwrap();
        assert_eq!(
            parse_effective_exec_start(&unit, Some(home)),
            Some(PathBuf::from("/home/alice/.local/bin/taildrop"))
        );

        std::fs::write(
            &unit,
            "[Service]\nExecStart=\"/home/alice/my dir/%%h/taildrop\" daemon\n",
        )
        .unwrap();
        assert_eq!(
            parse_effective_exec_start(&unit, Some(home)),
            Some(PathBuf::from("/home/alice/my dir/%h/taildrop"))
        );

        std::fs::write(
            &unit,
            "[Service]\n\
             # ExecStart=/ignored/comment daemon\n\
             ExecStart=/old/path/taildrop daemon\n\
             ExecStart=\n\
             ExecStart=-!/opt/new/taildrop daemon\n",
        )
        .unwrap();
        assert_eq!(
            parse_effective_exec_start(&unit, Some(home)),
            Some(PathBuf::from("/opt/new/taildrop"))
        );

        // Drop-ins under taildrop.service.d/*.conf override ExecStart in lexical order.
        let dropin_dir = tmp.path().join("taildrop.service.d");
        std::fs::create_dir(&dropin_dir).unwrap();
        std::fs::write(
            dropin_dir.join("10-first.conf"),
            "[Service]\nExecStart=\nExecStart=/opt/first/taildrop daemon\n",
        )
        .unwrap();
        std::fs::write(
            dropin_dir.join("20-override.conf"),
            "[Service]\nExecStart =\nExecStart = %h/.cargo/bin/taildrop daemon\n",
        )
        .unwrap();
        assert_eq!(
            parse_effective_exec_start(&unit, Some(home)),
            Some(PathBuf::from("/home/alice/.cargo/bin/taildrop"))
        );

        // Empty unit file returns None (conservative: never treated as matching).
        let empty_unit = tmp.path().join("empty.service");
        std::fs::write(&empty_unit, "").unwrap();
        assert_eq!(parse_effective_exec_start(&empty_unit, Some(home)), None);
    }

    #[test]
    fn classify_binary_state_distinguishes_current_deleted_and_wrapper() {
        let current_exe = std::env::current_exe().unwrap();
        assert_eq!(
            process_binary_state(std::process::id() as i32, &current_exe),
            DaemonBinaryState::Current
        );

        let tmp = tempfile::tempdir().unwrap();
        let other_bin = tmp.path().join("other-taildrop");
        std::fs::write(&other_bin, b"wrapper").unwrap();
        // Mismatched inode that is NOT deleted (e.g. wrapper script) must be Unknown, not Outdated.
        assert_eq!(
            process_binary_state(std::process::id() as i32, &other_bin),
            DaemonBinaryState::Unknown
        );

        // Missing expected binary is Unknown.
        assert_eq!(
            process_binary_state(std::process::id() as i32, &tmp.path().join("missing")),
            DaemonBinaryState::Unknown
        );

        // Simulated `/proc/<pid>/exe` pointing to `<expected> (deleted)` with a distinct inode
        // on disk at `<expected>` classifies as Outdated.
        let expected = tmp.path().join("taildrop");
        let old_deleted = tmp.path().join("taildrop (deleted)");
        std::fs::write(&expected, b"new-binary").unwrap();
        std::fs::write(&old_deleted, b"old-binary").unwrap();
        let fake_proc_exe = tmp.path().join("proc-exe");
        std::os::unix::fs::symlink(&old_deleted, &fake_proc_exe).unwrap();
        assert_eq!(
            classify_binary_state(&fake_proc_exe, &expected),
            DaemonBinaryState::Outdated
        );

        // A deleted symlink for an unrelated binary is Unknown, not Outdated.
        let unrelated = tmp.path().join("unrelated-taildrop");
        std::fs::write(&unrelated, b"unrelated").unwrap();
        assert_eq!(
            classify_binary_state(&fake_proc_exe, &unrelated),
            DaemonBinaryState::Unknown
        );
    }

    #[test]
    fn classify_legacy_active_work_handles_outgoing_files_text_and_incoming() {
        use taildrop_core::FileMeta;
        use uuid::Uuid;

        let make_text = |id: u128, direction, status, timestamp_unix| DropRecord {
            offer_id: Uuid::from_u128(id),
            direction,
            peer_name: "peer".into(),
            payload: OfferPayload::Text { text: "hi".into() },
            status,
            saved_paths: Vec::new(),
            timestamp_unix,
        };
        let make_files = |id: u128, direction, status, timestamp_unix| DropRecord {
            offer_id: Uuid::from_u128(id),
            direction,
            peer_name: "peer".into(),
            payload: OfferPayload::Files {
                files: vec![FileMeta {
                    id: "0".into(),
                    name: "a.bin".into(),
                    size: 100,
                    sha256: None,
                }],
            },
            status,
            saved_paths: Vec::new(),
            timestamp_unix,
        };

        let now = 1_000_000;

        // Outgoing PendingApproval text/link does not require a surviving sender process.
        assert_eq!(
            classify_legacy_active_work(
                &[make_text(
                    1,
                    DropDirection::Outgoing,
                    DropStatus::PendingApproval,
                    now
                )],
                now
            ),
            None
        );

        // Recent outgoing PendingApproval file offer DOES block so file mappings survive.
        assert_eq!(
            classify_legacy_active_work(
                &[make_files(
                    2,
                    DropDirection::Outgoing,
                    DropStatus::PendingApproval,
                    now - 60
                )],
                now
            ),
            Some(ActiveWork::Transferring)
        );

        // Expired outgoing PendingApproval file offer (>5 min) does not block forever.
        assert_eq!(
            classify_legacy_active_work(
                &[make_files(
                    3,
                    DropDirection::Outgoing,
                    DropStatus::PendingApproval,
                    now - 600
                )],
                now
            ),
            None
        );

        // Incoming PendingApproval and Transferring always block.
        assert_eq!(
            classify_legacy_active_work(
                &[make_text(
                    4,
                    DropDirection::Incoming,
                    DropStatus::PendingApproval,
                    0
                )],
                now
            ),
            Some(ActiveWork::PendingIncoming)
        );
        assert_eq!(
            classify_legacy_active_work(
                &[make_files(
                    5,
                    DropDirection::Incoming,
                    DropStatus::Transferring {
                        transferred: 10,
                        total: 100,
                    },
                    0
                )],
                now
            ),
            Some(ActiveWork::Transferring)
        );

        // Fresh outgoing Transferring blocks immediately; old ones defer to event observation.
        assert_eq!(
            classify_legacy_active_work(
                &[make_files(
                    6,
                    DropDirection::Outgoing,
                    DropStatus::Transferring {
                        transferred: 0,
                        total: 100,
                    },
                    now - 5
                )],
                now
            ),
            Some(ActiveWork::Transferring)
        );
        assert_eq!(
            classify_legacy_active_work(
                &[make_files(
                    7,
                    DropDirection::Outgoing,
                    DropStatus::Transferring {
                        transferred: 50,
                        total: 100,
                    },
                    now - 60
                )],
                now
            ),
            None
        );
    }

    #[tokio::test]
    async fn observe_legacy_transfer_events_detects_small_and_multi_file_progress() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = test_node("daemon", &tmp.path().join("d")).await;
        let socket = tmp.path().join("control.sock");
        let _server = taildrop_core::control::start_control_server(daemon.clone(), socket.clone())
            .await
            .unwrap();

        // Idle stream returns ActiveWork::None once the window elapses.
        let mut idle_events = ControlClient::connect(&socket)
            .await
            .unwrap()
            .subscribe_events()
            .await
            .unwrap();
        assert_eq!(
            observe_legacy_transfer_events(&mut idle_events, Duration::from_millis(40))
                .await
                .unwrap(),
            ActiveWork::None
        );

        // Equal-sized small files still emit OutgoingTransferProgress and mark work active.
        let mut live_events = ControlClient::connect(&socket)
            .await
            .unwrap()
            .subscribe_events()
            .await
            .unwrap();
        let peer = test_node("peer", &tmp.path().join("p")).await;
        let file_a = tmp.path().join("small-a.bin");
        let file_b = tmp.path().join("small-b.bin");
        std::fs::write(&file_a, vec![0xABu8; 40 * 1024]).unwrap();
        std::fs::write(&file_b, vec![0xCDu8; 40 * 1024]).unwrap();

        let daemon_bg = daemon.clone();
        let peer_addr = peer.listen_addr;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = daemon_bg
                .send_files(peer_addr, "peer".into(), vec![file_a, file_b])
                .await;
        });

        assert_eq!(
            observe_legacy_transfer_events(&mut live_events, Duration::from_secs(2))
                .await
                .unwrap(),
            ActiveWork::Transferring
        );
    }

    #[test]
    fn is_socket_not_listening_only_matches_missing_or_refused() {
        let not_found =
            anyhow::Error::new(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"));
        let refused = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "refused",
        ));
        let perm = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "eacces",
        ));
        let again = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "eagain",
        ));
        assert!(is_socket_not_listening(&not_found));
        assert!(is_socket_not_listening(&refused));
        assert!(!is_socket_not_listening(&perm));
        assert!(!is_socket_not_listening(&again));
    }

    #[test]
    fn cgroup_is_taildrop_service_matches_exact_unit_only() {
        assert!(cgroup_is_taildrop_service(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/taildrop.service\n"
        ));
        assert!(cgroup_is_taildrop_service(
            "1:name=systemd:/user.slice/taildrop.service\n"
        ));
        assert!(!cgroup_is_taildrop_service(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-taildrop-123.scope\n"
        ));
        assert!(!cgroup_is_taildrop_service(
            "0::/user.slice/my-taildrop.service\n"
        ));
        assert!(!cgroup_is_taildrop_service(
            "0::/user.slice/taildrop.service.d\n"
        ));
    }

    #[test]
    fn decide_service_restart_matrix() {
        let svc = |binary_state, work_state| {
            DaemonProbe::Running(RunningDaemon {
                in_taildrop_service: true,
                binary_state,
                work_state,
            })
        };
        let manual = DaemonProbe::Running(RunningDaemon {
            in_taildrop_service: false,
            binary_state: DaemonBinaryState::Outdated,
            work_state: DaemonWorkState::Idle,
        });

        // No unit or mismatched executable: always skip.
        assert_eq!(
            decide_service_restart(false, true, false, true, DaemonProbe::NotListening),
            RestartPlan::Skip
        );
        assert_eq!(
            decide_service_restart(
                true,
                false,
                false,
                true,
                svc(DaemonBinaryState::Outdated, DaemonWorkState::Idle)
            ),
            RestartPlan::Skip
        );

        // Already running current binary: skip even if TAILDROP_RELAUNCHED leaked.
        assert_eq!(
            decide_service_restart(
                true,
                true,
                false,
                true,
                svc(DaemonBinaryState::Current, DaemonWorkState::Idle)
            ),
            RestartPlan::Skip
        );
        assert_eq!(
            decide_service_restart(
                true,
                true,
                false,
                false,
                svc(DaemonBinaryState::Current, DaemonWorkState::Idle)
            ),
            RestartPlan::Skip
        );

        // Outdated service binary: restart when idle (both relaunched and unmarked pre-v0.1.11).
        assert_eq!(
            decide_service_restart(
                true,
                true,
                false,
                true,
                svc(DaemonBinaryState::Outdated, DaemonWorkState::Idle)
            ),
            RestartPlan::Restart
        );
        assert_eq!(
            decide_service_restart(
                true,
                true,
                false,
                false,
                svc(DaemonBinaryState::Outdated, DaemonWorkState::Idle)
            ),
            RestartPlan::Restart
        );

        // Outdated service binary with active transfer/pending offer: defer.
        assert_eq!(
            decide_service_restart(
                true,
                true,
                false,
                true,
                svc(DaemonBinaryState::Outdated, DaemonWorkState::Busy)
            ),
            RestartPlan::DeferBusy
        );
        assert_eq!(
            decide_service_restart(
                true,
                true,
                false,
                false,
                svc(DaemonBinaryState::Outdated, DaemonWorkState::Busy)
            ),
            RestartPlan::DeferBusy
        );

        // Outdated service binary whose work status could not be verified: fail closed.
        assert_eq!(
            decide_service_restart(
                true,
                true,
                false,
                true,
                svc(DaemonBinaryState::Outdated, DaemonWorkState::Unknown)
            ),
            RestartPlan::DeferUnverified
        );
        assert_eq!(
            decide_service_restart(
                true,
                true,
                false,
                false,
                svc(DaemonBinaryState::Outdated, DaemonWorkState::Unknown)
            ),
            RestartPlan::DeferUnverified
        );

        // Unknown binary state: only act if relaunched; still respect work state.
        assert_eq!(
            decide_service_restart(
                true,
                true,
                false,
                true,
                svc(DaemonBinaryState::Unknown, DaemonWorkState::Idle)
            ),
            RestartPlan::Restart
        );
        assert_eq!(
            decide_service_restart(
                true,
                true,
                false,
                true,
                svc(DaemonBinaryState::Unknown, DaemonWorkState::Busy)
            ),
            RestartPlan::DeferBusy
        );
        assert_eq!(
            decide_service_restart(
                true,
                true,
                false,
                true,
                svc(DaemonBinaryState::Unknown, DaemonWorkState::Unknown)
            ),
            RestartPlan::DeferUnverified
        );
        assert_eq!(
            decide_service_restart(
                true,
                true,
                false,
                false,
                svc(DaemonBinaryState::Unknown, DaemonWorkState::Idle)
            ),
            RestartPlan::Skip
        );

        // Manual non-systemd daemon on socket: skip.
        assert_eq!(
            decide_service_restart(true, true, false, true, manual),
            RestartPlan::Skip
        );
        assert_eq!(
            decide_service_restart(true, true, true, true, manual),
            RestartPlan::Skip
        );

        // Socket connect timed out or failed unexpectedly: fail closed on relaunch.
        assert_eq!(
            decide_service_restart(true, true, false, true, DaemonProbe::TimedOut),
            RestartPlan::DeferUnverified
        );
        assert_eq!(
            decide_service_restart(true, true, false, false, DaemonProbe::TimedOut),
            RestartPlan::Skip
        );
        assert_eq!(
            decide_service_restart(true, true, false, true, DaemonProbe::ConnectFailed),
            RestartPlan::DeferUnverified
        );
        assert_eq!(
            decide_service_restart(true, true, false, false, DaemonProbe::ConnectFailed),
            RestartPlan::Skip
        );

        // No daemon answering: restart only on default profile + relaunched.
        assert_eq!(
            decide_service_restart(true, true, false, true, DaemonProbe::NotListening),
            RestartPlan::Restart
        );
        assert_eq!(
            decide_service_restart(true, true, false, false, DaemonProbe::NotListening),
            RestartPlan::Skip
        );
        assert_eq!(
            decide_service_restart(true, true, true, true, DaemonProbe::NotListening),
            RestartPlan::Skip
        );

        // Custom profile backed by a customized taildrop.service: still restarts when outdated.
        assert_eq!(
            decide_service_restart(
                true,
                true,
                true,
                true,
                svc(DaemonBinaryState::Outdated, DaemonWorkState::Idle)
            ),
            RestartPlan::Restart
        );
    }

    #[tokio::test]
    async fn run_try_restart_command_handles_success_failure_missing_and_timeout() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let make_script = |name: &str, body: &str| -> String {
            let path = tmp.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.to_string_lossy().into_owned()
        };

        // Success: verify exact args.
        let calls_file = tmp.path().join("calls");
        let ok_script = make_script(
            "systemctl-ok",
            &format!("printf '%s\\n' \"$*\" > {}", calls_file.display()),
        );
        assert_eq!(
            run_try_restart_command(&ok_script, Duration::from_secs(2)).await,
            Ok(())
        );
        assert_eq!(
            std::fs::read_to_string(&calls_file).unwrap().trim(),
            "--user try-restart taildrop.service"
        );

        // Non-zero exit with stderr.
        let err_script = make_script("systemctl-err", "echo 'bus unavailable' >&2; exit 1");
        match run_try_restart_command(&err_script, Duration::from_secs(2)).await {
            Err(RestartCommandError::Failed(msg)) => {
                assert!(msg.contains("bus unavailable"), "unexpected msg: {msg}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        // Non-zero exit with stdout only.
        let out_script = make_script("systemctl-out", "echo 'stdout detail'; exit 5");
        match run_try_restart_command(&out_script, Duration::from_secs(2)).await {
            Err(RestartCommandError::Failed(msg)) => {
                assert!(msg.contains("stdout detail"), "unexpected msg: {msg}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        // Missing binary.
        let missing = tmp.path().join("does-not-exist");
        assert!(matches!(
            run_try_restart_command(&missing.to_string_lossy(), Duration::from_secs(2)).await,
            Err(RestartCommandError::Failed(_))
        ));

        // Timeout: child must be terminated on drop.
        let pid_file = tmp.path().join("hang.pid");
        let hang_script = make_script(
            "systemctl-hang",
            &format!("echo $$ > {}; exec sleep 60", pid_file.display()),
        );
        assert_eq!(
            run_try_restart_command(&hang_script, Duration::from_millis(150)).await,
            Err(RestartCommandError::TimedOut)
        );
        if let Ok(pid_str) = std::fs::read_to_string(&pid_file) {
            let pid = pid_str.trim();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(
                !Path::new(&format!("/proc/{pid}")).exists(),
                "timed-out systemctl child {pid} should have been killed"
            );
        }
    }

    #[tokio::test]
    async fn inspect_running_daemon_and_active_work_cover_pending_files_text_and_skip_when_current()
    {
        let tmp = tempfile::tempdir().unwrap();
        let missing_socket = tmp.path().join("missing.sock");
        let current_exe = std::env::current_exe().unwrap();
        assert_eq!(
            inspect_running_daemon(&missing_socket, &current_exe, true).await,
            DaemonProbe::NotListening
        );

        let daemon = TaildropNode::start(NodeConfig {
            bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            port: 0,
            config_dir: tmp.path().join("d/config"),
            download_dir: tmp.path().join("d/downloads"),
            device_name: Some("daemon".into()),
            auto_accept_default: false,
            auto_accept_from_config: false,
            ephemeral_identity: true,
            tailscale_discovery: false,
        })
        .await
        .unwrap();
        let peer = TaildropNode::start(NodeConfig {
            bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            port: 0,
            config_dir: tmp.path().join("p/config"),
            download_dir: tmp.path().join("p/downloads"),
            device_name: Some("peer".into()),
            auto_accept_default: false,
            auto_accept_from_config: false,
            ephemeral_identity: true,
            tailscale_discovery: false,
        })
        .await
        .unwrap();
        let socket = tmp.path().join("control.sock");
        let _server = taildrop_core::control::start_control_server(daemon.clone(), socket.clone())
            .await
            .unwrap();

        // Since the test process isn't in taildrop.service and its binary is Current,
        // inspect_running_daemon skips the active-work RPC completely.
        assert_eq!(
            inspect_running_daemon(&socket, &current_exe, true).await,
            DaemonProbe::Running(RunningDaemon {
                in_taildrop_service: false,
                binary_state: DaemonBinaryState::Current,
                work_state: DaemonWorkState::NotChecked,
            })
        );

        let backend = Backend::Daemon(Arc::new(Daemon {
            socket: socket.clone(),
        }));
        assert_eq!(backend.active_work().await.unwrap(), ActiveWork::None);

        // An outgoing pending text to a prompt-mode peer does NOT mark the sender busy.
        let _outgoing_text = daemon
            .send_text(peer.listen_addr, "peer".into(), "note".into())
            .await
            .unwrap();
        assert_eq!(backend.active_work().await.unwrap(), ActiveWork::None);

        // An incoming pending offer marks the receiver daemon busy until handled.
        let incoming = peer
            .send_text(daemon.listen_addr, "daemon".into(), "wait".into())
            .await
            .unwrap();
        assert_eq!(
            backend.active_work().await.unwrap(),
            ActiveWork::PendingIncoming
        );
        daemon.reject_offer(incoming.offer_id).await.unwrap();
        assert_eq!(backend.active_work().await.unwrap(), ActiveWork::None);

        // A recent outgoing pending FILE offer marks the sender busy so file mappings survive.
        let sample_file = tmp.path().join("payload.bin");
        std::fs::write(&sample_file, b"hello world").unwrap();
        let outgoing_file = daemon
            .send_files(peer.listen_addr, "peer".into(), vec![sample_file])
            .await
            .unwrap();
        assert_eq!(
            backend.active_work().await.unwrap(),
            ActiveWork::Transferring
        );
        // Once the receiver accepts and pulls the file to completion, the sender returns to idle.
        peer.accept_offer(outgoing_file.offer_id).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if backend.active_work().await.unwrap() == ActiveWork::None {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("sender should return to idle after outgoing file transfer completes");

        // Live outgoing HTTP stream reports Transferring while open, and returns to idle once
        // the stream is read to completion.
        let big_file = tmp.path().join("streamed.bin");
        std::fs::write(&big_file, vec![0x5Au8; 512 * 1024]).unwrap();
        let streamed_offer = daemon
            .send_files(peer.listen_addr, "peer".into(), vec![big_file])
            .await
            .unwrap();
        let file_id = peer
            .pending_incoming()
            .await
            .into_iter()
            .find(|o| o.offer_id == streamed_offer.offer_id)
            .and_then(|o| match o.payload {
                OfferPayload::Files { files } => files.into_iter().next().map(|f| f.id),
                _ => None,
            })
            .expect("peer should have pending file offer");
        let url = format!(
            "http://{}/v1/transfers/{}/{}",
            daemon.listen_addr, streamed_offer.offer_id, file_id
        );
        let resp = reqwest::Client::new().get(&url).send().await.unwrap();
        assert!(resp.status().is_success());
        assert_eq!(
            backend.active_work().await.unwrap(),
            ActiveWork::Transferring
        );
        let bytes = resp.bytes().await.unwrap();
        assert_eq!(bytes.len(), 512 * 1024);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if backend.active_work().await.unwrap() == ActiveWork::None {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("sender should return to idle after live HTTP stream finishes");
    }
}
