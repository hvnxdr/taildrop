//! `taildrop uninstall`: remove installed binaries, desktop entry, icon, and service.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::json;

use super::{AppContext, service};
use crate::cli::UninstallArgs;
use crate::exit::{CliError, CliResult};

pub async fn run(ctx: &AppContext, args: UninstallArgs) -> CliResult<()> {
    let service_installed = match service::uninstall_if_installed(ctx.dry_run) {
        Ok(installed) => installed,
        Err(err) => {
            ctx.output.status_line(&format!(
                "warning: failed to remove background service: {err:#}"
            ));
            false
        }
    };
    let service_removed = service_installed && !ctx.dry_run;

    let targets = existing_file_targets();
    let config_dir_path = ctx.config_dir.display().to_string();
    let config_exists = ctx.config_dir.exists();
    let purge_config = args.purge && config_exists;

    let mut removed: Vec<String> = Vec::new();
    let mut would_remove: Vec<String> = Vec::new();
    let mut config_removed = false;

    if ctx.dry_run {
        if service_installed
            && let Some(unit_path) = service::unit_file_path()
        {
            would_remove.push(unit_path.display().to_string());
        }
        for path in &targets {
            would_remove.push(path.display().to_string());
        }
        if purge_config {
            would_remove.push(config_dir_path.clone());
        }
    } else {
        for path in &targets {
            std::fs::remove_file(path).map_err(|err| {
                CliError::general(format!("failed to remove {}: {err}", path.display()))
            })?;
            removed.push(path.display().to_string());
        }
        if purge_config {
            std::fs::remove_dir_all(&ctx.config_dir).map_err(|err| {
                CliError::general(format!(
                    "failed to remove {}: {err}",
                    ctx.config_dir.display()
                ))
            })?;
            removed.push(config_dir_path.clone());
            config_removed = true;
        }
    }

    let config_preserved = !args.purge;
    let payload = json!({
        "action": "uninstall",
        "dry_run": ctx.dry_run,
        "purge": args.purge,
        "service_removed": service_removed,
        "service_would_remove": ctx.dry_run && service_installed,
        "removed": &removed,
        "would_remove": &would_remove,
        "config_dir": &config_dir_path,
        "config_preserved": config_preserved,
        "config_removed": config_removed,
    });

    if ctx.output.is_json() {
        ctx.output.print_json(&payload)?;
    } else if ctx.output.is_ndjson() {
        ctx.output.print_ndjson(&payload)?;
    } else {
        let mut pairs: Vec<(&str, String)> = vec![
            ("action", "uninstall".to_string()),
            ("dry_run", ctx.dry_run.to_string()),
            ("service_removed", service_removed.to_string()),
        ];
        if ctx.dry_run {
            for path in &would_remove {
                pairs.push(("would_remove", path.clone()));
            }
        } else {
            for path in &removed {
                pairs.push(("removed", path.clone()));
            }
        }
        pairs.push(("config_dir", config_dir_path));
        pairs.push(("config_preserved", config_preserved.to_string()));
        ctx.output.print_kv(&pairs);
    }
    Ok(())
}

fn existing_file_targets() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(prefix) = install_prefix() {
        candidates.push(prefix.join("bin").join("taildrop"));
        candidates.push(prefix.join("bin").join("taildrop-app"));
        candidates.push(prefix.join("share/applications/taildrop.desktop"));
        candidates.push(
            prefix
                .join("share/icons/hicolor/scalable/apps")
                .join("taildrop.svg"),
        );
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
        && !is_inside_cargo_target(parent)
    {
        candidates.push(parent.join("taildrop"));
        candidates.push(parent.join("taildrop-app"));
    }

    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter(|path| std::fs::symlink_metadata(path).is_ok())
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

fn install_prefix() -> Option<PathBuf> {
    if let Some(prefix) = std::env::var_os("TAILDROP_PREFIX")
        && !prefix.is_empty()
    {
        return Some(PathBuf::from(prefix));
    }
    home_dir().map(|home| home.join(".local"))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
}

fn is_inside_cargo_target(dir: &Path) -> bool {
    dir.components()
        .any(|component| component.as_os_str() == "target")
}
