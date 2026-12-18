//! `taildrop doctor`: run local diagnostics and optionally repair fixable issues.

use std::fs;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use taildrop_core::client::{build_http_client, probe_peer};
use taildrop_core::tailscale::{detect_tailscale_ipv4, discover_status};
use taildrop_core::{AppConfig, SavedPeersStore};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::{AppContext, service};
use crate::cli::DoctorArgs;
use crate::exit::{CliError, CliResult};

#[derive(Debug, Clone, Serialize)]
struct CheckResult {
    id: &'static str,
    name: &'static str,
    status: &'static str,
    detail: String,
    fixable: bool,
    fixed: bool,
    hint: Option<String>,
}

pub async fn run(ctx: &AppContext, args: DoctorArgs) -> CliResult<()> {
    let mut checks = Vec::with_capacity(7);
    checks.push(check_config_dir_identity(ctx, &args));
    checks.push(check_config_file(ctx));
    checks.push(check_download_dir(ctx, &args));
    checks.push(check_tailscale().await);
    checks.push(check_port_binding(ctx).await);
    checks.push(check_background_service(ctx, &args));
    checks.push(check_saved_peers(ctx).await);

    if ctx.output.is_json() {
        ctx.output.print_json(&checks)?;
    } else if ctx.output.is_ndjson() {
        for check in &checks {
            ctx.output.print_ndjson(check)?;
        }
    } else {
        let rows: Vec<Vec<String>> = checks
            .iter()
            .map(|check| {
                vec![
                    check.id.to_string(),
                    check.status.to_string(),
                    check.detail.clone(),
                ]
            })
            .collect();
        ctx.output
            .print_table(&["CHECK", "STATUS", "DETAIL"], &rows);
    }

    let remaining_fixable = checks
        .iter()
        .filter(|check| check.fixable && !check.fixed)
        .count();
    if remaining_fixable > 0 && !args.fix && !ctx.output.is_json() && !ctx.output.is_ndjson() {
        ctx.output.status_line(&format!(
            "hint: {remaining_fixable} issue(s) can be fixed automatically; run `taildrop doctor --fix`"
        ));
    }

    let failed: Vec<&CheckResult> = checks
        .iter()
        .filter(|check| check.status == "fail")
        .collect();
    if !failed.is_empty() {
        let summary = if failed.len() == 1 {
            format!(
                "doctor check failed: {}: {}",
                failed[0].id, failed[0].detail
            )
        } else {
            format!(
                "{} doctor checks failed: {}",
                failed.len(),
                failed
                    .iter()
                    .map(|check| format!("{} ({})", check.id, check.detail))
                    .collect::<Vec<_>>()
                    .join("; ")
            )
        };
        let tailscale_failed = failed.iter().any(|check| check.id == "tailscale");
        let mut err = if tailscale_failed {
            CliError::unavailable(summary)
        } else {
            CliError::general(summary)
        };
        if remaining_fixable > 0 && !args.fix {
            err = err.with_hint("run `taildrop doctor --fix` to repair fixable issues");
        }
        return Err(err);
    }
    Ok(())
}

fn check_config_dir_identity(ctx: &AppContext, args: &DoctorArgs) -> CheckResult {
    let id = "config_dir_identity";
    let name = "Config directory & identity";

    if !ctx.config_dir.exists() {
        if args.fix && !ctx.dry_run {
            match fs::create_dir_all(&ctx.config_dir) {
                Ok(()) => {
                    return CheckResult {
                        id,
                        name,
                        status: "pass",
                        detail: format!("created config directory {}", ctx.config_dir.display()),
                        fixable: true,
                        fixed: true,
                        hint: None,
                    };
                }
                Err(err) => {
                    return CheckResult {
                        id,
                        name,
                        status: "warn",
                        detail: format!(
                            "config directory {} does not exist and could not be created: {err}",
                            ctx.config_dir.display()
                        ),
                        fixable: true,
                        fixed: false,
                        hint: Some(format!(
                            "create {} manually or choose a different --config-dir",
                            ctx.config_dir.display()
                        )),
                    };
                }
            }
        }
        return CheckResult {
            id,
            name,
            status: "warn",
            detail: format!(
                "config directory {} does not exist",
                ctx.config_dir.display()
            ),
            fixable: true,
            fixed: false,
            hint: Some("run `taildrop doctor --fix` to create it".to_string()),
        };
    }

    if !ctx.config_dir.is_dir() {
        return CheckResult {
            id,
            name,
            status: "fail",
            detail: format!(
                "config path {} is not a directory",
                ctx.config_dir.display()
            ),
            fixable: false,
            fixed: false,
            hint: Some("set a different --config-dir or TAILDROP_CONFIG_DIR".to_string()),
        };
    }

    let identity_path = ctx.config_dir.join("identity.json");
    if !identity_path.exists() {
        return CheckResult {
            id,
            name,
            status: "pass",
            detail: format!(
                "config directory ready at {} (identity.json not created yet)",
                ctx.config_dir.display()
            ),
            fixable: false,
            fixed: false,
            hint: None,
        };
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match fs::metadata(&identity_path) {
            Ok(metadata) => {
                let mode = metadata.permissions().mode() & 0o777;
                if mode == 0o600 {
                    CheckResult {
                        id,
                        name,
                        status: "pass",
                        detail: format!(
                            "identity.json permissions are 0600 ({})",
                            identity_path.display()
                        ),
                        fixable: false,
                        fixed: false,
                        hint: None,
                    }
                } else if args.fix && !ctx.dry_run {
                    match fs::set_permissions(&identity_path, fs::Permissions::from_mode(0o600)) {
                        Ok(()) => CheckResult {
                            id,
                            name,
                            status: "pass",
                            detail: format!(
                                "identity.json permissions fixed to 0600 ({})",
                                identity_path.display()
                            ),
                            fixable: true,
                            fixed: true,
                            hint: None,
                        },
                        Err(err) => CheckResult {
                            id,
                            name,
                            status: "warn",
                            detail: format!(
                                "identity.json permissions are {mode:04o} (expected 0600) and could not be fixed: {err}"
                            ),
                            fixable: true,
                            fixed: false,
                            hint: Some(format!("chmod 600 {}", identity_path.display())),
                        },
                    }
                } else {
                    CheckResult {
                        id,
                        name,
                        status: "warn",
                        detail: format!(
                            "identity.json permissions are {mode:04o} (expected 0600) at {}",
                            identity_path.display()
                        ),
                        fixable: true,
                        fixed: false,
                        hint: Some(format!(
                            "run `taildrop doctor --fix` or `chmod 600 {}`",
                            identity_path.display()
                        )),
                    }
                }
            }
            Err(err) => CheckResult {
                id,
                name,
                status: "warn",
                detail: format!("could not inspect {}: {err}", identity_path.display()),
                fixable: false,
                fixed: false,
                hint: None,
            },
        }
    }
    #[cfg(not(unix))]
    {
        CheckResult {
            id,
            name,
            status: "pass",
            detail: format!(
                "identity.json present at {} (permission check unsupported on this OS)",
                identity_path.display()
            ),
            fixable: false,
            fixed: false,
            hint: None,
        }
    }
}

fn check_config_file(ctx: &AppContext) -> CheckResult {
    let id = "config_file";
    let name = "Configuration file";
    let config_path = AppConfig::path(&ctx.config_dir);
    match AppConfig::load(&ctx.config_dir) {
        Ok(_) => CheckResult {
            id,
            name,
            status: "pass",
            detail: if config_path.exists() {
                format!("config.toml is valid ({})", config_path.display())
            } else {
                format!(
                    "config.toml not present at {} (using defaults)",
                    config_path.display()
                )
            },
            fixable: false,
            fixed: false,
            hint: None,
        },
        Err(err) => CheckResult {
            id,
            name,
            status: "fail",
            detail: format!("failed to load {}: {err:#}", config_path.display()),
            fixable: false,
            fixed: false,
            hint: Some(format!(
                "fix the TOML syntax in {} or remove it",
                config_path.display()
            )),
        },
    }
}

fn probe_writable_dir(dir: &Path) -> std::io::Result<()> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let probe = dir.join(format!(
        ".taildrop-doctor-{}-{stamp}.tmp",
        std::process::id()
    ));
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)?;
    drop(file);
    let _ = fs::remove_file(&probe);
    Ok(())
}

fn check_download_dir(ctx: &AppContext, args: &DoctorArgs) -> CheckResult {
    let id = "download_dir";
    let name = "Download directory";
    let dir = ctx.config.effective_download_dir();
    let dir_display = dir.display().to_string();

    if !dir.exists() {
        if args.fix && !ctx.dry_run {
            match fs::create_dir_all(&dir) {
                Ok(()) => {
                    return CheckResult {
                        id,
                        name,
                        status: "pass",
                        detail: format!("created download directory {dir_display}"),
                        fixable: true,
                        fixed: true,
                        hint: None,
                    };
                }
                Err(err) => {
                    return CheckResult {
                        id,
                        name,
                        status: "fail",
                        detail: format!(
                            "download directory {dir_display} does not exist and could not be created: {err}"
                        ),
                        fixable: true,
                        fixed: false,
                        hint: Some(
                            "choose a writable path with `taildrop config set download_dir <dir>`"
                                .to_string(),
                        ),
                    };
                }
            }
        }
        return CheckResult {
            id,
            name,
            status: "warn",
            detail: format!("download directory {dir_display} does not exist"),
            fixable: true,
            fixed: false,
            hint: Some("run `taildrop doctor --fix` to create it".to_string()),
        };
    }

    if !dir.is_dir() {
        return CheckResult {
            id,
            name,
            status: "fail",
            detail: format!("download path {dir_display} is not a directory"),
            fixable: false,
            fixed: false,
            hint: Some(
                "remove the file or set a different download directory with `taildrop config set download_dir <dir>`"
                    .to_string(),
            ),
        };
    }

    match probe_writable_dir(&dir) {
        Ok(()) => CheckResult {
            id,
            name,
            status: "pass",
            detail: format!("download directory is writable: {dir_display}"),
            fixable: false,
            fixed: false,
            hint: None,
        },
        Err(err) => CheckResult {
            id,
            name,
            status: "fail",
            detail: format!("download directory {dir_display} is not writable: {err}"),
            fixable: false,
            fixed: false,
            hint: Some(
                "fix the directory permissions or set a different download_dir with `taildrop config set download_dir <dir>`"
                    .to_string(),
            ),
        },
    }
}

async fn check_tailscale() -> CheckResult {
    let id = "tailscale";
    let name = "Tailscale";
    let detected = detect_tailscale_ipv4();
    match discover_status().await {
        Ok(status) => {
            let ip = status.self_ipv4().or(detected);
            if status.backend_state.eq_ignore_ascii_case("running")
                && let Some(ip) = ip
            {
                CheckResult {
                    id,
                    name,
                    status: "pass",
                    detail: format!("Tailscale is running ({ip})"),
                    fixable: false,
                    fixed: false,
                    hint: None,
                }
            } else {
                let state = if status.backend_state.is_empty() {
                    "unknown"
                } else {
                    status.backend_state.as_str()
                };
                let detail = match ip {
                    Some(ip) => format!("Tailscale state is {state} (IPv4 {ip} detected)"),
                    None => format!("Tailscale state is {state} and no IPv4 address was found"),
                };
                CheckResult {
                    id,
                    name,
                    status: "fail",
                    detail,
                    fixable: false,
                    fixed: false,
                    hint: Some("ensure Tailscale is connected with `tailscale up`".to_string()),
                }
            }
        }
        Err(err) => {
            if let Some(ip) = detected {
                CheckResult {
                    id,
                    name,
                    status: "warn",
                    detail: format!(
                        "Tailscale CLI/LocalAPI unavailable ({err:#}); detected Tailscale IPv4 {ip}"
                    ),
                    fixable: false,
                    fixed: false,
                    hint: Some(
                        "add the `tailscale` CLI to PATH or expose tailscaled LocalAPI for full status"
                            .to_string(),
                    ),
                }
            } else {
                CheckResult {
                    id,
                    name,
                    status: "fail",
                    detail: format!("Tailscale is unavailable: {err:#}"),
                    fixable: false,
                    fixed: false,
                    hint: Some("install Tailscale and run `tailscale up`".to_string()),
                }
            }
        }
    }
}

async fn check_port_binding(ctx: &AppContext) -> CheckResult {
    let id = "port_binding";
    let name = "Port binding";
    let port = ctx.config.effective_port();

    let ts_ip = match discover_status().await {
        Ok(status) => status.self_ipv4().or_else(detect_tailscale_ipv4),
        Err(_) => detect_tailscale_ipv4(),
    };

    let client = build_http_client();
    let mut probe_addrs = vec![SocketAddr::from(([127, 0, 0, 1], port))];
    if let Some(ip) = ts_ip {
        let addr = SocketAddr::from((ip, port));
        if addr != probe_addrs[0] {
            probe_addrs.push(addr);
        }
    }
    for addr in &probe_addrs {
        if probe_peer(&client, *addr).await.is_some() {
            return CheckResult {
                id,
                name,
                status: "pass",
                detail: format!("Taildrop already listening on {addr}"),
                fixable: false,
                fixed: false,
                hint: None,
            };
        }
    }

    let mut bind_ips = vec![Ipv4Addr::LOCALHOST];
    if let Some(ip) = ts_ip
        && ip != Ipv4Addr::LOCALHOST
    {
        bind_ips.push(ip);
    }
    for ip in bind_ips {
        match TcpListener::bind((ip, port)).await {
            Ok(listener) => drop(listener),
            Err(err) if err.kind() == ErrorKind::AddrInUse => {
                return CheckResult {
                    id,
                    name,
                    status: "warn",
                    detail: format!("port {port} is in use by another process"),
                    fixable: false,
                    fixed: false,
                    hint: Some(format!(
                        "stop the other process or choose another port with `taildrop config set port <port>` ({ip}:{port} is busy)"
                    )),
                };
            }
            Err(err) => {
                return CheckResult {
                    id,
                    name,
                    status: "fail",
                    detail: format!("could not bind {ip}:{port}: {err}"),
                    fixable: false,
                    fixed: false,
                    hint: Some(
                        "choose a different port with `taildrop config set port <port>`"
                            .to_string(),
                    ),
                };
            }
        }
    }

    CheckResult {
        id,
        name,
        status: "pass",
        detail: format!("port {port} is available"),
        fixable: false,
        fixed: false,
        hint: None,
    }
}

fn paths_match(unit_exe: &Path, current_exe: &Path) -> bool {
    if !unit_exe.exists() {
        return false;
    }
    if unit_exe == current_exe {
        return true;
    }
    match (fs::canonicalize(unit_exe), fs::canonicalize(current_exe)) {
        (Ok(unit), Ok(current)) => unit == current,
        _ => false,
    }
}

fn check_background_service(ctx: &AppContext, args: &DoctorArgs) -> CheckResult {
    let id = "background_service";
    let name = "Background service";
    if !service::is_service_installed() {
        return CheckResult {
            id,
            name,
            status: "pass",
            detail: "not installed (optional)".to_string(),
            fixable: false,
            fixed: false,
            hint: None,
        };
    }
    let Some(path) = service::unit_file_path() else {
        return CheckResult {
            id,
            name,
            status: "pass",
            detail: "not installed (optional)".to_string(),
            fixable: false,
            fixed: false,
            hint: None,
        };
    };
    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) => {
            return CheckResult {
                id,
                name,
                status: "warn",
                detail: format!("service unit {} could not be read: {err}", path.display()),
                fixable: true,
                fixed: false,
                hint: Some("reinstall the service with `taildrop service install`".to_string()),
            };
        }
    };
    let info = service::parse_unit(&content);
    let current_exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            return CheckResult {
                id,
                name,
                status: "warn",
                detail: format!(
                    "could not determine current executable to compare with service unit: {err}"
                ),
                fixable: false,
                fixed: false,
                hint: None,
            };
        }
    };

    let matches = info
        .executable
        .as_ref()
        .is_some_and(|unit_exe| paths_match(unit_exe, &current_exe));
    if matches {
        return CheckResult {
            id,
            name,
            status: "pass",
            detail: format!("service unit is up to date ({})", current_exe.display()),
            fixable: false,
            fixed: false,
            hint: None,
        };
    }

    let problem = match &info.executable {
        Some(unit_exe) if !unit_exe.exists() => {
            format!("service executable {} does not exist", unit_exe.display())
        }
        Some(unit_exe) => format!(
            "service points to {} instead of {}",
            unit_exe.display(),
            current_exe.display()
        ),
        None => format!("service unit {} has no executable path", path.display()),
    };

    if args.fix && !ctx.dry_run {
        let new_content = service::render_unit_for(
            &current_exe,
            info.port,
            info.download_dir.as_deref(),
            info.prompt,
        );
        match service::write_unit_file(&path, &new_content) {
            Ok(()) => {
                let detail = match service::reload_unit_config() {
                    Ok(()) => format!(
                        "service unit rewritten and reloaded for {}",
                        current_exe.display()
                    ),
                    Err(err) => format!(
                        "service unit rewritten for {} (reload warning: {err:#})",
                        current_exe.display()
                    ),
                };
                return CheckResult {
                    id,
                    name,
                    status: "pass",
                    detail,
                    fixable: true,
                    fixed: true,
                    hint: None,
                };
            }
            Err(err) => {
                return CheckResult {
                    id,
                    name,
                    status: "warn",
                    detail: format!("{problem}; failed to rewrite {}: {err:#}", path.display()),
                    fixable: true,
                    fixed: false,
                    hint: Some("reinstall the service with `taildrop service install`".to_string()),
                };
            }
        }
    }

    CheckResult {
        id,
        name,
        status: "warn",
        detail: problem,
        fixable: true,
        fixed: false,
        hint: Some("run `taildrop doctor --fix` or `taildrop service install`".to_string()),
    }
}

async fn check_saved_peers(ctx: &AppContext) -> CheckResult {
    let id = "saved_peers";
    let name = "Saved peers";
    if !ctx.config_dir.exists() {
        return CheckResult {
            id,
            name,
            status: "pass",
            detail: "0 saved peers".to_string(),
            fixable: false,
            fixed: false,
            hint: None,
        };
    }
    let store = match SavedPeersStore::load_or_create(&ctx.config_dir) {
        Ok(store) => store,
        Err(err) => {
            return CheckResult {
                id,
                name,
                status: "fail",
                detail: format!("failed to load saved peers: {err:#}"),
                fixable: false,
                fixed: false,
                hint: Some(
                    "check permissions on saved_peers.json in the config directory".to_string(),
                ),
            };
        }
    };
    let peers = store.list();
    let count = peers.len();
    if count == 0 {
        return CheckResult {
            id,
            name,
            status: "pass",
            detail: "0 saved peers".to_string(),
            fixable: false,
            fixed: false,
            hint: None,
        };
    }

    let client = build_http_client();
    let mut tasks = JoinSet::new();
    let mut probed = 0usize;
    for peer in peers.iter().take(8) {
        probed += 1;
        let client = client.clone();
        let addr = peer.addr;
        tasks.spawn(async move { probe_peer(&client, addr).await.is_some() });
    }
    let mut ready = 0usize;
    while let Some(result) = tasks.join_next().await {
        if matches!(result, Ok(true)) {
            ready += 1;
        }
    }

    let detail = format!("{count} saved peers ({ready}/{probed} ready)");
    if ready == probed {
        CheckResult {
            id,
            name,
            status: "pass",
            detail,
            fixable: false,
            fixed: false,
            hint: None,
        }
    } else {
        CheckResult {
            id,
            name,
            status: "warn",
            detail,
            fixable: false,
            fixed: false,
            hint: Some(
                "unreachable peers may be offline; inspect them with `taildrop peers list`"
                    .to_string(),
            ),
        }
    }
}
