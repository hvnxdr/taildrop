//! `taildrop update`: check for or install Taildrop updates from GitHub Releases.

use indicatif::{ProgressBar, ProgressDrawTarget};
use serde_json::json;
use taildrop_core::updater::{self, InstallMode};

use super::{AppContext, service, tray_autostart};
use crate::cli::UpdateArgs;
use crate::exit::{CliError, CliResult};

pub async fn run(ctx: &AppContext, args: UpdateArgs) -> CliResult<()> {
    let current = crate::cli::VERSION;

    let update = match args.version.as_deref() {
        Some(tag) => Some(
            updater::check_release_by_tag(current, tag)
                .await
                .map_err(|err| CliError::general(err.context("failed to look up release")))?,
        ),
        None => updater::check_latest_release(current)
            .await
            .map_err(|err| CliError::general(err.context("failed to check for updates")))?,
    };

    let Some(update) = update else {
        let payload = json!({
            "current_version": current,
            "up_to_date": true,
            "update_available": false,
            "installed": false,
            "dry_run": ctx.dry_run,
        });
        if ctx.output.is_json() {
            ctx.output.print_json(&payload)?;
        } else if ctx.output.is_ndjson() {
            ctx.output.print_ndjson(&payload)?;
        } else {
            println!("Taildrop v{current} is up to date");
        }
        return Ok(());
    };

    if args.check || ctx.dry_run {
        let payload = json!({
            "current_version": current,
            "target_version": &update.version,
            "download_url": &update.download_url,
            "size_bytes": update.size_bytes,
            "notes": &update.notes,
            "dry_run": ctx.dry_run,
            "check_only": args.check,
            "update_available": true,
            "up_to_date": false,
            "installed": false,
        });
        if ctx.output.is_json() {
            ctx.output.print_json(&payload)?;
        } else if ctx.output.is_ndjson() {
            ctx.output.print_ndjson(&payload)?;
        } else {
            let mut pairs: Vec<(&str, String)> = vec![
                ("current_version", current.to_string()),
                ("target_version", update.version.clone()),
                ("download_url", update.download_url.clone()),
            ];
            pairs.push((
                "size_bytes",
                update
                    .size_bytes
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "-".to_string()),
            ));
            pairs.push((
                "notes",
                update.notes.clone().unwrap_or_else(|| "-".to_string()),
            ));
            pairs.push(("dry_run", ctx.dry_run.to_string()));
            pairs.push(("installed", "false".to_string()));
            ctx.output.print_kv(&pairs);
        }
        return Ok(());
    }

    let bar = if ctx.output.is_tty_stderr() && !ctx.output.quiet() {
        let bar = ProgressBar::new(update.size_bytes.unwrap_or(0));
        bar.set_draw_target(ProgressDrawTarget::stderr());
        bar.set_message("downloading update");
        Some(bar)
    } else {
        None
    };

    let install_result = updater::download_and_install(
        current,
        &update,
        InstallMode::CliInPlace,
        |downloaded: u64, total: u64| {
            if let Some(bar) = &bar {
                if total > 0 {
                    bar.set_length(total);
                }
                bar.set_position(downloaded);
            }
        },
    )
    .await;

    if let Some(bar) = &bar {
        match &install_result {
            Ok(_) => bar.finish_and_clear(),
            Err(_) => bar.abandon(),
        }
    }

    let message =
        install_result.map_err(|err| CliError::general(err.context("failed to install update")))?;

    let service_restarted = match service::restart_if_installed(false) {
        Ok(restarted) => restarted,
        Err(err) => {
            ctx.output
                .status_line(&format!("warning: failed to restart service: {err:#}"));
            false
        }
    };

    let tray_started = match tray_autostart::start_if_enabled() {
        Ok(started) => started,
        Err(err) => {
            ctx.output
                .status_line(&format!("warning: failed to start the tray: {err:#}"));
            false
        }
    };

    let payload = json!({
        "current_version": current,
        "target_version": &update.version,
        "download_url": &update.download_url,
        "size_bytes": update.size_bytes,
        "notes": &update.notes,
        "dry_run": false,
        "update_available": true,
        "up_to_date": false,
        "installed": true,
        "message": &message,
        "service_restarted": service_restarted,
        "tray_started": tray_started,
    });
    if ctx.output.is_json() {
        ctx.output.print_json(&payload)?;
    } else if ctx.output.is_ndjson() {
        ctx.output.print_ndjson(&payload)?;
    } else {
        let pairs = [
            ("current_version", current.to_string()),
            ("target_version", update.version.clone()),
            ("installed", "true".to_string()),
            ("message", message),
            ("service_restarted", service_restarted.to_string()),
            ("tray_started", tray_started.to_string()),
        ];
        ctx.output.print_kv(&pairs);
    }
    Ok(())
}
