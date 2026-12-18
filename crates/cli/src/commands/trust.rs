//! `taildrop trust`: list, set, and remove per-device trust policies.

use serde_json::json;
use taildrop_core::client::{build_http_client, probe_peer};
use taildrop_core::{TrustPolicy, TrustStore, TrustedPeer};

use super::{AppContext, resolve_target};
use crate::cli::{TrustArgs, TrustCommand};
use crate::exit::{CliError, CliResult};

pub async fn run(ctx: &AppContext, args: TrustArgs) -> CliResult<()> {
    match args.command.unwrap_or(TrustCommand::List) {
        TrustCommand::List => list(ctx),
        TrustCommand::Set { peer, policy } => set(ctx, &peer, policy.to_policy()).await,
        TrustCommand::Remove { device_id } => remove(ctx, &device_id),
    }
}

fn list(ctx: &AppContext) -> CliResult<()> {
    let store = TrustStore::load_or_create(&ctx.config_dir)
        .map_err(|err| CliError::general(err.context("failed to load trust store")))?;
    let peers = store.list();

    if ctx.output.is_json() {
        return ctx.output.print_json(&peers);
    }
    if ctx.output.is_ndjson() {
        for peer in &peers {
            ctx.output.print_ndjson(peer)?;
        }
        return Ok(());
    }

    let rows: Vec<Vec<String>> = peers
        .iter()
        .map(|peer| {
            vec![
                peer.device_id.clone(),
                peer.name.clone(),
                policy_label(peer.policy).to_string(),
            ]
        })
        .collect();
    ctx.output
        .print_table(&["DEVICE_ID", "NAME", "POLICY"], &rows);
    Ok(())
}

async fn set(ctx: &AppContext, peer: &str, policy: TrustPolicy) -> CliResult<()> {
    let mut store = TrustStore::load_or_create(&ctx.config_dir)
        .map_err(|err| CliError::general(err.context("failed to load trust store")))?;
    let existing = store.list();
    let trusted = resolve_trusted(ctx, peer, policy, &existing).await?;

    if !ctx.dry_run {
        store
            .set_peer(trusted.clone())
            .map_err(|err| CliError::general(err.context("failed to save trust store")))?;
    }
    let count = store.list().len();

    let payload = json!({
        "action": "trust_set",
        "device_id": trusted.device_id,
        "name": trusted.name,
        "policy": policy_label(trusted.policy),
        "dry_run": ctx.dry_run,
        "saved": !ctx.dry_run,
        "trusted_peers": count,
    });
    if ctx.output.is_json() {
        ctx.output.print_json(&payload)?;
    } else if ctx.output.is_ndjson() {
        ctx.output.print_ndjson(&payload)?;
    } else {
        let mut pairs: Vec<(&str, String)> = vec![
            ("Action", "trust set".to_string()),
            ("Device ID", trusted.device_id),
            ("Name", trusted.name),
            ("Policy", policy_label(trusted.policy).to_string()),
        ];
        if ctx.dry_run {
            pairs.push(("Dry Run", "true".to_string()));
        }
        pairs.push(("Trusted Peers", count.to_string()));
        ctx.output.print_kv(&pairs);
    }
    Ok(())
}

fn remove(ctx: &AppContext, device_id: &str) -> CliResult<()> {
    let mut store = TrustStore::load_or_create(&ctx.config_dir)
        .map_err(|err| CliError::general(err.context("failed to load trust store")))?;
    let existing = store.list();
    let matched = existing
        .iter()
        .find(|peer| peer.device_id == device_id)
        .cloned();
    if matched.is_none() {
        return Err(CliError::general(format!(
            "trusted peer '{device_id}' not found"
        )));
    }

    if !ctx.dry_run {
        let removed = store
            .remove_peer(device_id)
            .map_err(|err| CliError::general(err.context("failed to save trust store")))?;
        if !removed {
            return Err(CliError::general(format!(
                "trusted peer '{device_id}' not found"
            )));
        }
    }
    let count = store.list().len();
    let name = matched.map(|peer| peer.name);

    let payload = json!({
        "action": "trust_remove",
        "device_id": device_id,
        "name": name,
        "removed": !ctx.dry_run,
        "dry_run": ctx.dry_run,
        "trusted_peers": count,
    });
    if ctx.output.is_json() {
        ctx.output.print_json(&payload)?;
    } else if ctx.output.is_ndjson() {
        ctx.output.print_ndjson(&payload)?;
    } else {
        let mut pairs: Vec<(&str, String)> = vec![
            ("Action", "trust remove".to_string()),
            ("Device ID", device_id.to_string()),
        ];
        if let Some(name) = name {
            pairs.push(("Name", name));
        }
        if ctx.dry_run {
            pairs.push(("Dry Run", "true".to_string()));
        }
        pairs.push(("Trusted Peers", count.to_string()));
        ctx.output.print_kv(&pairs);
    }
    Ok(())
}

async fn resolve_trusted(
    ctx: &AppContext,
    peer: &str,
    policy: TrustPolicy,
    existing: &[TrustedPeer],
) -> CliResult<TrustedPeer> {
    if let Some(found) = existing
        .iter()
        .find(|entry| entry.device_id == peer || entry.name.eq_ignore_ascii_case(peer))
    {
        let mut updated = found.clone();
        updated.policy = policy;
        return Ok(updated);
    }

    if looks_like_device_id(peer) {
        return Err(
            CliError::general(format!("unknown device id '{peer}'")).with_hint(
                "use `taildrop trust list` to see known devices, or pass a reachable peer address",
            ),
        );
    }

    let default_port = ctx.config.effective_port();
    let (addr, _) = resolve_target(peer, default_port).await?;
    let client = build_http_client();
    let info = probe_peer(&client, addr).await.ok_or_else(|| {
        CliError::unreachable(format!("could not probe peer at {addr}"))
            .with_hint("ensure the peer is online and its Taildrop daemon is running")
    })?;

    Ok(TrustedPeer {
        device_id: info.device_id,
        name: info.name,
        public_key_b64: info.public_key_b64,
        policy,
    })
}

fn looks_like_device_id(value: &str) -> bool {
    value.len() == 16 && value.chars().all(|c| c.is_ascii_hexdigit())
}

fn policy_label(policy: TrustPolicy) -> &'static str {
    match policy {
        TrustPolicy::AutoAccept => "auto_accept",
        TrustPolicy::Prompt => "prompt",
        TrustPolicy::Block => "block",
    }
}
