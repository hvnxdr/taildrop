//! `taildrop config`: inspect and edit `config.toml`.

use serde_json::json;
use taildrop_core::AppConfig;

use super::AppContext;
use crate::cli::{ConfigArgs, ConfigCommand};
use crate::exit::{CliError, CliResult};

pub fn run(ctx: &AppContext, args: ConfigArgs) -> CliResult<()> {
    match args.command.unwrap_or(ConfigCommand::List) {
        ConfigCommand::List => list(ctx),
        ConfigCommand::Get { key } => get(ctx, &key),
        ConfigCommand::Set { key, value } => set(ctx, &key, &value),
        ConfigCommand::Unset { key } => unset(ctx, &key),
        ConfigCommand::Path => path(ctx),
    }
}

fn list(ctx: &AppContext) -> CliResult<()> {
    let entries = ctx.config.entries();

    if ctx.output.is_json() {
        return ctx.output.print_json(&entries);
    }
    if ctx.output.is_ndjson() {
        for entry in &entries {
            ctx.output.print_ndjson(entry)?;
        }
        return Ok(());
    }

    let rows: Vec<Vec<String>> = entries
        .iter()
        .map(|entry| {
            vec![
                entry.key.clone(),
                entry.value.clone().unwrap_or_else(|| "-".to_string()),
                entry.effective.clone(),
            ]
        })
        .collect();
    ctx.output
        .print_table(&["KEY", "VALUE", "EFFECTIVE"], &rows);
    Ok(())
}

fn get(ctx: &AppContext, key: &str) -> CliResult<()> {
    let value = ctx
        .config
        .get(key)
        .map_err(|err| CliError::usage(err.to_string()))?;
    let effective = ctx
        .config
        .entries()
        .into_iter()
        .find(|entry| entry.key == key)
        .map(|entry| entry.effective)
        .unwrap_or_default();

    let payload = json!({
        "key": key,
        "value": value,
        "effective": effective,
    });
    if ctx.output.is_json() {
        ctx.output.print_json(&payload)?;
    } else if ctx.output.is_ndjson() {
        ctx.output.print_ndjson(&payload)?;
    } else {
        ctx.output.print_kv(&[
            ("key", key.to_string()),
            ("value", value.unwrap_or_else(|| "unset".to_string())),
            ("effective", effective),
        ]);
    }
    Ok(())
}

fn set(ctx: &AppContext, key: &str, value: &str) -> CliResult<()> {
    let mut config = ctx.config.clone();
    config
        .set(key, value)
        .map_err(|err| CliError::usage(err.to_string()))?;
    let effective = config
        .entries()
        .into_iter()
        .find(|entry| entry.key == key)
        .map(|entry| entry.effective)
        .unwrap_or_else(|| value.to_string());
    let config_path = AppConfig::path(&ctx.config_dir);
    if !ctx.dry_run {
        config
            .save(&ctx.config_dir)
            .map_err(|err| CliError::general(err.context("failed to save config")))?;
    }

    let stored_value = config
        .get(key)
        .ok()
        .flatten()
        .unwrap_or_else(|| value.to_string());
    let payload = json!({
        "action": "config_set",
        "key": key,
        "value": stored_value,
        "effective": effective,
        "dry_run": ctx.dry_run,
        "saved": !ctx.dry_run,
        "path": config_path.display().to_string(),
    });
    if ctx.output.is_json() {
        ctx.output.print_json(&payload)?;
    } else if ctx.output.is_ndjson() {
        ctx.output.print_ndjson(&payload)?;
    } else {
        let mut pairs: Vec<(&str, String)> = vec![
            ("Action", "set".to_string()),
            ("Key", key.to_string()),
            ("Value", stored_value),
            ("Effective", effective),
        ];
        if ctx.dry_run {
            pairs.push(("Dry Run", "true".to_string()));
        }
        pairs.push(("Path", config_path.display().to_string()));
        ctx.output.print_kv(&pairs);
    }
    Ok(())
}

fn unset(ctx: &AppContext, key: &str) -> CliResult<()> {
    let mut config = ctx.config.clone();
    config
        .unset(key)
        .map_err(|err| CliError::usage(err.to_string()))?;
    let effective = config
        .entries()
        .into_iter()
        .find(|entry| entry.key == key)
        .map(|entry| entry.effective)
        .unwrap_or_default();
    let config_path = AppConfig::path(&ctx.config_dir);
    if !ctx.dry_run {
        config
            .save(&ctx.config_dir)
            .map_err(|err| CliError::general(err.context("failed to save config")))?;
    }

    let payload = json!({
        "action": "config_unset",
        "key": key,
        "value": serde_json::Value::Null,
        "effective": effective,
        "dry_run": ctx.dry_run,
        "saved": !ctx.dry_run,
        "path": config_path.display().to_string(),
    });
    if ctx.output.is_json() {
        ctx.output.print_json(&payload)?;
    } else if ctx.output.is_ndjson() {
        ctx.output.print_ndjson(&payload)?;
    } else {
        let mut pairs: Vec<(&str, String)> = vec![
            ("Action", "unset".to_string()),
            ("Key", key.to_string()),
            ("Effective", effective),
        ];
        if ctx.dry_run {
            pairs.push(("Dry Run", "true".to_string()));
        }
        pairs.push(("Path", config_path.display().to_string()));
        ctx.output.print_kv(&pairs);
    }
    Ok(())
}

fn path(ctx: &AppContext) -> CliResult<()> {
    let config_path = AppConfig::path(&ctx.config_dir);
    let path = config_path.display().to_string();
    let payload = json!({ "path": path });
    if ctx.output.is_json() {
        ctx.output.print_json(&payload)?;
    } else if ctx.output.is_ndjson() {
        ctx.output.print_ndjson(&payload)?;
    } else {
        ctx.output.print_kv(&[("path", path)]);
    }
    Ok(())
}
