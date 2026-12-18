//! `taildrop service`: manage the user-level background daemon service.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::cli::{ServiceArgs, ServiceCommand};
use crate::commands::{AppContext, tray_autostart};
use crate::exit::{CliError, CliResult};

#[derive(Clone, Debug, Default)]
pub(crate) struct UnitInfo {
    pub executable: Option<PathBuf>,
    pub port: Option<u16>,
    pub download_dir: Option<PathBuf>,
    pub prompt: bool,
}

fn platform_name() -> &'static str {
    "systemd"
}

fn service_name() -> &'static str {
    "taildrop.service"
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Path of the per-user systemd unit, if `HOME` is set.
pub fn unit_file_path() -> Option<PathBuf> {
    home_dir().map(|home| home.join(".config/systemd/user/taildrop.service"))
}

fn unit_path_or_error() -> CliResult<PathBuf> {
    unit_file_path().ok_or_else(|| {
        CliError::unavailable("could not determine your home directory")
            .with_hint("set HOME to your user home directory")
    })
}

/// Whether the user-level systemd unit is currently present on disk.
pub fn is_service_installed() -> bool {
    unit_file_path().is_some_and(|path| path.exists())
}

fn daemon_arg_strings(port: Option<u16>, download_dir: Option<&Path>, prompt: bool) -> Vec<String> {
    let mut args = vec!["daemon".to_string()];
    if let Some(port) = port {
        args.push("--port".to_string());
        args.push(port.to_string());
    }
    if let Some(dir) = download_dir {
        args.push("--download-dir".to_string());
        args.push(dir.display().to_string());
    }
    if prompt {
        args.push("--prompt".to_string());
    }
    args
}

fn systemd_escape(arg: &str) -> String {
    let escaped = arg.replace('%', "%%").replace('$', "$$");
    if escaped.is_empty()
        || escaped
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'))
    {
        let mut out = String::with_capacity(escaped.len() + 2);
        out.push('"');
        for c in escaped.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                _ => out.push(c),
            }
        }
        out.push('"');
        out
    } else {
        escaped
    }
}

/// Render the systemd user unit that runs `exe` as the daemon.
pub fn render_unit_for(
    exe: &Path,
    port: Option<u16>,
    download_dir: Option<&Path>,
    prompt: bool,
) -> String {
    let mut parts = vec![systemd_escape(&exe.to_string_lossy())];
    for arg in daemon_arg_strings(port, download_dir, prompt) {
        parts.push(systemd_escape(&arg));
    }
    let exec_start = parts.join(" ");
    format!(
        "[Unit]\n\
Description=Taildrop P2P receiver daemon\n\
Documentation=https://github.com/hvnxdr/taildrop\n\
After=network-online.target tailscaled.service\n\
Wants=network-online.target\n\
StartLimitIntervalSec=0\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={exec_start}\n\
Environment=RUST_LOG=info\n\
Restart=on-failure\n\
RestartSec=5\n\
\n\
[Install]\n\
WantedBy=default.target\n"
    )
}

fn parse_systemd_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut has_word = false;
    let mut chars = input.chars().peekable();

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
                        words.push(std::mem::take(&mut current));
                        has_word = false;
                    }
                } else {
                    current.push(c);
                    has_word = true;
                }
            }
        }
    }
    if has_word || !current.is_empty() {
        words.push(current);
    }
    words
        .into_iter()
        .map(|w| w.replace("%%", "%").replace("$$", "$"))
        .collect()
}

fn parse_systemd_exec_start(content: &str) -> Vec<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("ExecStart=") {
            let rest = rest.trim_start_matches(['-', '@', ':', '+', '!']);
            return parse_systemd_words(rest);
        }
    }
    Vec::new()
}

pub(crate) fn parse_unit(content: &str) -> UnitInfo {
    let args = parse_systemd_exec_start(content);
    let mut info = UnitInfo::default();
    let mut iter = args.into_iter();
    info.executable = iter.next().map(PathBuf::from);
    while let Some(arg) = iter.next() {
        if arg == "--port" {
            if let Some(value) = iter.next() {
                info.port = value.parse().ok();
            }
        } else if let Some(value) = arg.strip_prefix("--port=") {
            info.port = value.parse().ok();
        } else if arg == "--download-dir" {
            if let Some(value) = iter.next() {
                info.download_dir = Some(PathBuf::from(value));
            }
        } else if let Some(value) = arg.strip_prefix("--download-dir=") {
            info.download_dir = Some(PathBuf::from(value));
        } else if arg == "--prompt" {
            info.prompt = true;
        }
    }
    info
}

fn command_display(args: &[OsString]) -> String {
    args.iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

fn execute_checked(program: &str, args: &[OsString]) -> Result<()> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|err| anyhow!("failed to run `{program}`: {err}"))?;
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
        format!("exit status {}", output.status)
    };
    bail!("`{program} {}` failed: {detail}", command_display(args))
}

pub(crate) fn write_unit_file(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    fs::write(path, content).with_context(|| format!("failed to write {}", path.display()))
}

pub(crate) fn reload_unit_config() -> Result<()> {
    execute_checked(
        "systemctl",
        &[OsString::from("--user"), OsString::from("daemon-reload")],
    )
}

fn install_platform() -> CliResult<()> {
    let reload = vec![OsString::from("--user"), OsString::from("daemon-reload")];
    execute_checked("systemctl", &reload).map_err(|err| {
        CliError::general(err)
            .with_hint("ensure systemd user services are available (systemctl --user)")
    })?;
    let enable = vec![
        OsString::from("--user"),
        OsString::from("enable"),
        OsString::from("--now"),
        OsString::from("taildrop.service"),
    ];
    execute_checked("systemctl", &enable).map_err(|err| {
        CliError::general(err)
            .with_hint("ensure systemd user services are available (systemctl --user)")
    })
}

fn run_action(action: &str) -> CliResult<()> {
    let args = vec![
        OsString::from("--user"),
        OsString::from(action),
        OsString::from("taildrop.service"),
    ];
    execute_checked("systemctl", &args).map_err(|err| {
        CliError::general(err)
            .with_hint("ensure the service is installed and systemd user services are available")
    })
}

fn stop_disable_unit() -> Result<()> {
    let _ = execute_checked(
        "systemctl",
        &[
            OsString::from("--user"),
            OsString::from("stop"),
            OsString::from("taildrop.service"),
        ],
    );
    let _ = execute_checked(
        "systemctl",
        &[
            OsString::from("--user"),
            OsString::from("disable"),
            OsString::from("taildrop.service"),
        ],
    );
    Ok(())
}

fn reload_after_uninstall() {
    let _ = execute_checked(
        "systemctl",
        &[OsString::from("--user"), OsString::from("daemon-reload")],
    );
}

/// Restart the installed user service, if present. Returns `Ok(true)` when a service was
/// installed and would be (or was) restarted.
pub fn restart_if_installed(dry_run: bool) -> Result<bool> {
    if !is_service_installed() {
        return Ok(false);
    }
    if dry_run {
        return Ok(true);
    }
    execute_checked(
        "systemctl",
        &[
            OsString::from("--user"),
            OsString::from("restart"),
            OsString::from("taildrop.service"),
        ],
    )?;
    Ok(true)
}

/// Stop, disable, and remove the installed user service, if present. Returns `Ok(true)` when
/// a service was installed.
pub fn uninstall_if_installed(dry_run: bool) -> Result<bool> {
    tray_autostart::uninstall(dry_run)?;
    if !is_service_installed() {
        return Ok(false);
    }
    if dry_run {
        return Ok(true);
    }
    let path = unit_file_path().ok_or_else(|| anyhow!("could not determine home directory"))?;
    stop_disable_unit()?;
    fs::remove_file(&path).with_context(|| format!("failed to remove {}", path.display()))?;
    reload_after_uninstall();
    Ok(true)
}

pub async fn run(ctx: &AppContext, args: ServiceArgs) -> CliResult<()> {
    match args.command.unwrap_or(ServiceCommand::Status) {
        ServiceCommand::Install {
            port,
            download_dir,
            prompt,
            no_tray,
        } => install(ctx, port, download_dir, prompt, no_tray),
        ServiceCommand::Uninstall => uninstall(ctx),
        ServiceCommand::Start => lifecycle(ctx, "start"),
        ServiceCommand::Stop => lifecycle(ctx, "stop"),
        ServiceCommand::Restart => lifecycle(ctx, "restart"),
        ServiceCommand::Status => status(ctx),
        ServiceCommand::Logs { follow, lines } => logs(ctx, follow, lines),
    }
}

fn print_payload(ctx: &AppContext, payload: &Value, pairs: &[(&str, String)]) -> CliResult<()> {
    if ctx.output.is_json() {
        ctx.output.print_json(payload)
    } else if ctx.output.is_ndjson() {
        ctx.output.print_ndjson(payload)
    } else {
        ctx.output.print_kv(pairs);
        Ok(())
    }
}

fn install(
    ctx: &AppContext,
    port: Option<u16>,
    download_dir: Option<PathBuf>,
    prompt: bool,
    no_tray: bool,
) -> CliResult<()> {
    let exe = std::env::current_exe().map_err(|err| {
        CliError::general(format!("failed to determine current executable: {err}"))
    })?;
    let path = unit_path_or_error()?;
    let content = render_unit_for(&exe, port, download_dir.as_deref(), prompt);

    if !ctx.dry_run {
        write_unit_file(&path, &content)
            .map_err(|err| CliError::general(err.context("failed to install service unit")))?;
        install_platform()?;
    }
    // The service is up either way; a tray that can't be set up is reported, not fatal.
    let tray = tray_autostart::install(ctx.dry_run, no_tray).unwrap_or_else(|err| {
        tray_autostart::TrayOutcome {
            enabled: false,
            path: tray_autostart::autostart_path(),
            app: None,
            launched: false,
            note: Some(format!("{err:#}")),
        }
    });

    let path_display = path.display().to_string();
    let exe_display = exe.display().to_string();
    let payload = json!({
        "action": "service_install",
        "platform": platform_name(),
        "service": service_name(),
        "path": &path_display,
        "unit_path": &path_display,
        "executable": &exe_display,
        "content": &content,
        "dry_run": ctx.dry_run,
        "installed": !ctx.dry_run,
        "enabled": !ctx.dry_run,
        "started": !ctx.dry_run,
        "tray": tray.to_json(),
    });
    let mut pairs: Vec<(&str, String)> = vec![
        ("Action", "install".to_string()),
        ("Service", service_name().to_string()),
        ("Platform", platform_name().to_string()),
        ("Path", path_display),
        ("Executable", exe_display),
    ];
    if ctx.dry_run {
        pairs.push(("Dry Run", "true".to_string()));
        pairs.push(("Content", content.clone()));
    }
    pairs.push(("Installed", (!ctx.dry_run).to_string()));
    pairs.push(("Started", (!ctx.dry_run).to_string()));
    pairs.push(("Tray", tray.summary()));
    print_payload(ctx, &payload, &pairs)
}

fn uninstall(ctx: &AppContext) -> CliResult<()> {
    let path = unit_path_or_error()?;
    let was_installed = is_service_installed();
    let helper_installed = uninstall_if_installed(ctx.dry_run)
        .map_err(|err| CliError::general(err.context("failed to uninstall service")))?;
    let remaining_installed = is_service_installed();
    let removed = helper_installed && !ctx.dry_run && !remaining_installed;
    let path_display = path.display().to_string();
    let payload = json!({
        "action": "service_uninstall",
        "platform": platform_name(),
        "service": service_name(),
        "path": &path_display,
        "unit_path": &path_display,
        "dry_run": ctx.dry_run,
        "was_installed": was_installed,
        "installed": remaining_installed,
        "removed": removed,
    });
    let mut pairs: Vec<(&str, String)> = vec![
        ("Action", "uninstall".to_string()),
        ("Service", service_name().to_string()),
        ("Platform", platform_name().to_string()),
        ("Path", path_display),
        ("Was Installed", was_installed.to_string()),
    ];
    if ctx.dry_run {
        pairs.push(("Dry Run", "true".to_string()));
    }
    pairs.push(("Installed", remaining_installed.to_string()));
    pairs.push(("Removed", removed.to_string()));
    print_payload(ctx, &payload, &pairs)
}

fn lifecycle(ctx: &AppContext, action: &str) -> CliResult<()> {
    let path = unit_path_or_error()?;
    if !ctx.dry_run {
        run_action(action)?;
    }
    let path_display = path.display().to_string();
    let action_label = format!("service_{action}");
    let payload = json!({
        "action": &action_label,
        "platform": platform_name(),
        "service": service_name(),
        "path": &path_display,
        "unit_path": &path_display,
        "dry_run": ctx.dry_run,
        "executed": !ctx.dry_run,
        "ok": !ctx.dry_run,
    });
    let mut pairs: Vec<(&str, String)> = vec![
        ("Action", action.to_string()),
        ("Service", service_name().to_string()),
        ("Platform", platform_name().to_string()),
        ("Path", path_display),
    ];
    if ctx.dry_run {
        pairs.push(("Dry Run", "true".to_string()));
    }
    pairs.push(("Executed", (!ctx.dry_run).to_string()));
    print_payload(ctx, &payload, &pairs)
}

fn query_active_state() -> String {
    match Command::new("systemctl")
        .args(["--user", "is-active", "taildrop.service"])
        .output()
    {
        Ok(output) => {
            let state = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if state.is_empty() {
                if output.status.success() {
                    "active".to_string()
                } else {
                    "inactive".to_string()
                }
            } else {
                state
            }
        }
        Err(_) => "unavailable".to_string(),
    }
}

fn status(ctx: &AppContext) -> CliResult<()> {
    let path = unit_path_or_error()?;
    let installed = path.exists();
    let unit_info = if installed {
        fs::read_to_string(&path)
            .ok()
            .map(|content| parse_unit(&content))
    } else {
        None
    };
    let executable = unit_info
        .as_ref()
        .and_then(|info| info.executable.as_ref())
        .map(|path| path.display().to_string());
    let state = if installed {
        query_active_state()
    } else {
        "not-installed".to_string()
    };
    let active = matches!(state.as_str(), "active" | "running" | "loaded");
    let path_display = path.display().to_string();
    let payload = json!({
        "action": "service_status",
        "platform": platform_name(),
        "service": service_name(),
        "path": &path_display,
        "unit_path": &path_display,
        "installed": installed,
        "active": active,
        "state": &state,
        "executable": &executable,
        "exec_start": &executable,
    });
    let mut pairs: Vec<(&str, String)> = vec![
        ("Service", service_name().to_string()),
        ("Platform", platform_name().to_string()),
        ("Path", path_display),
        ("Installed", installed.to_string()),
        ("State", state.clone()),
        ("Active", active.to_string()),
    ];
    if let Some(executable) = executable {
        pairs.push(("Executable", executable));
    }
    print_payload(ctx, &payload, &pairs)
}

fn build_logs_command(follow: bool, lines: usize) -> (String, Vec<OsString>) {
    let mut args = vec![
        OsString::from("--user"),
        OsString::from("-u"),
        OsString::from("taildrop"),
        OsString::from("-n"),
        OsString::from(lines.to_string()),
    ];
    if follow {
        args.push(OsString::from("-f"));
    }
    ("journalctl".to_string(), args)
}

fn logs(ctx: &AppContext, follow: bool, lines: usize) -> CliResult<()> {
    let (program, args) = build_logs_command(follow, lines);
    if ctx.dry_run {
        let command = format!("{program} {}", command_display(&args));
        let payload = json!({
            "action": "service_logs",
            "platform": platform_name(),
            "service": service_name(),
            "follow": follow,
            "lines": lines,
            "command": &command,
            "dry_run": true,
        });
        let pairs: Vec<(&str, String)> = vec![
            ("Action", "logs".to_string()),
            ("Platform", platform_name().to_string()),
            ("Service", service_name().to_string()),
            ("Follow", follow.to_string()),
            ("Lines", lines.to_string()),
            ("Command", command),
            ("Dry Run", "true".to_string()),
        ];
        return print_payload(ctx, &payload, &pairs);
    }
    let status = Command::new(&program)
        .args(&args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|err| {
            CliError::general(format!("failed to run `{program}`: {err}"))
                .with_hint(format!("ensure `{program}` is available on your PATH"))
        })?;
    if !status.success() {
        return Err(CliError::general(format!(
            "`{program}` exited with {status}"
        )));
    }
    Ok(())
}
