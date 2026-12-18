//! `taildrop app`: launch the Taildrop desktop GUI (`taildrop-app`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::json;

use super::AppContext;
use crate::cli::AppArgs;
use crate::exit::{CliError, CliResult};

const APP_BINARY: &str = "taildrop-app";

pub fn run(ctx: &AppContext, args: AppArgs) -> CliResult<()> {
    let resolved = locate_app_binary();
    let binary_display = match &resolved {
        Some(path) => path.display().to_string(),
        None => APP_BINARY.to_string(),
    };

    let mut command_parts = vec![binary_display.clone()];
    if args.background {
        command_parts.push("--background".to_string());
    }
    let command_line = command_parts.join(" ");

    if ctx.dry_run {
        return emit_result(
            ctx,
            &binary_display,
            &command_line,
            args.background,
            true,
            false,
            None,
        );
    }

    let binary = resolved.ok_or_else(|| {
        CliError::unavailable("`taildrop-app` binary not found")
            .with_hint("install Taildrop desktop app or run `cargo run -p taildrop-app`")
    })?;

    let mut command = Command::new(&binary);
    if args.background {
        command.arg("--background");
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let child = command.spawn().map_err(|err| {
        CliError::unavailable(format!("failed to launch `{}`: {err}", binary.display()))
            .with_hint("install Taildrop desktop app or run `cargo run -p taildrop-app`")
    })?;
    let pid = Some(child.id());
    drop(child);

    emit_result(
        ctx,
        &binary_display,
        &command_line,
        args.background,
        false,
        true,
        pid,
    )
}

fn emit_result(
    ctx: &AppContext,
    binary: &str,
    command_line: &str,
    background: bool,
    dry_run: bool,
    spawned: bool,
    pid: Option<u32>,
) -> CliResult<()> {
    let payload = json!({
        "action": "app",
        "binary": binary,
        "command": command_line,
        "background": background,
        "dry_run": dry_run,
        "spawned": spawned,
        "pid": pid,
    });

    if ctx.output.is_json() {
        ctx.output.print_json(&payload)?;
    } else if ctx.output.is_ndjson() {
        ctx.output.print_ndjson(&payload)?;
    } else {
        let mut pairs: Vec<(&str, String)> = vec![
            ("Action", "app".to_string()),
            ("Binary", binary.to_string()),
            ("Command", command_line.to_string()),
            ("Background", background.to_string()),
            ("Spawned", spawned.to_string()),
        ];
        if dry_run {
            pairs.push(("Dry Run", "true".to_string()));
        }
        if let Some(pid) = pid {
            pairs.push(("PID", pid.to_string()));
        }
        ctx.output.print_kv(&pairs);
    }
    Ok(())
}

pub(crate) fn locate_app_binary() -> Option<PathBuf> {
    let file_name = format!("{APP_BINARY}{}", std::env::consts::EXE_SUFFIX);

    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let candidate = dir.join(&file_name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }

    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(&file_name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}
