//! `taildrop peers`: list, add, remove, and probe peers.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use serde_json::json;
use taildrop_core::client::{build_http_client, probe_peer};
use taildrop_core::{NodeConfig, SavedPeersStore, TaildropNode};

use super::{AppContext, resolve_target};
use crate::cli::{PeersArgs, PeersCommand};
use crate::exit::{CliError, CliResult};

pub async fn run(ctx: &AppContext, args: PeersArgs) -> CliResult<()> {
    match args.command.unwrap_or(PeersCommand::List {
        port: None,
        ready: false,
        online: false,
    }) {
        PeersCommand::List {
            port,
            ready,
            online,
        } => list(ctx, port, ready, online).await,
        PeersCommand::Add { target } => add(ctx, &target).await,
        PeersCommand::Remove { target, port } => remove(ctx, &target, port).await,
        PeersCommand::Probe { target, port } => probe(ctx, &target, port).await,
    }
}

async fn list(ctx: &AppContext, port: Option<u16>, ready: bool, online: bool) -> CliResult<()> {
    let port = port.unwrap_or_else(|| ctx.config.effective_port());
    let node = TaildropNode::start(NodeConfig {
        bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        port: 0,
        config_dir: ctx.config_dir.clone(),
        download_dir: ctx.config.effective_download_dir(),
        ephemeral_identity: false,
        ..NodeConfig::default()
    })
    .await
    .map_err(|err| CliError::general(err.context("failed to start peer discovery")))?;

    let mut peers = match node.refresh_peers(port).await {
        Ok(peers) => peers,
        Err(err) => {
            ctx.output
                .status_line(&format!("warning: peer discovery unavailable: {err:#}"));
            Vec::new()
        }
    };
    if ready {
        peers.retain(|peer| peer.app_ready);
    }
    if online {
        peers.retain(|peer| peer.online);
    }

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
                peer.name.clone(),
                peer.os.clone(),
                peer.addr.to_string(),
                if peer.online {
                    "online".to_string()
                } else {
                    "offline".to_string()
                },
                if peer.app_ready {
                    "READY".to_string()
                } else {
                    "-".to_string()
                },
            ]
        })
        .collect();
    ctx.output
        .print_table(&["NAME", "OS", "ADDRESS", "TAILSCALE", "TAILDROP"], &rows);
    Ok(())
}

async fn add(ctx: &AppContext, target: &str) -> CliResult<()> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err(CliError::usage("peer target cannot be empty"));
    }
    let default_port = ctx.config.effective_port();
    let (addr, _) = resolve_target(trimmed, default_port).await?;
    let label = trimmed.to_string();

    let mut store = SavedPeersStore::load_or_create(&ctx.config_dir)
        .map_err(|err| CliError::general(err.context("failed to load saved peers")))?;

    if ctx.dry_run {
        let payload = json!({
            "action": "add",
            "addr": addr.to_string(),
            "label": label,
            "dry_run": true,
            "saved": false,
            "saved_peers": store.list().len(),
        });
        if ctx.output.is_json() {
            ctx.output.print_json(&payload)?;
        } else if ctx.output.is_ndjson() {
            ctx.output.print_ndjson(&payload)?;
        } else {
            ctx.output.print_kv(&[
                ("Action", "add".to_string()),
                ("Peer", addr.to_string()),
                ("Label", label),
                ("Dry Run", "true".to_string()),
                ("Saved Peers", store.list().len().to_string()),
            ]);
        }
        return Ok(());
    }

    store
        .add(addr, Some(label.clone()))
        .map_err(|err| CliError::general(err.context("failed to save peer")))?;
    let saved_count = store.list().len();

    let client = build_http_client();
    let info = probe_peer(&client, addr).await;

    let payload = json!({
        "action": "add",
        "addr": addr.to_string(),
        "label": label,
        "dry_run": false,
        "saved": true,
        "saved_peers": saved_count,
        "device_id": info.as_ref().map(|device| device.device_id.clone()),
        "name": info.as_ref().map(|device| device.name.clone()),
        "os": info.as_ref().map(|device| device.os.clone()),
        "app_ready": info.is_some(),
    });
    if ctx.output.is_json() {
        ctx.output.print_json(&payload)?;
    } else if ctx.output.is_ndjson() {
        ctx.output.print_ndjson(&payload)?;
    } else {
        let mut pairs: Vec<(&str, String)> = vec![
            ("Action", "add".to_string()),
            ("Peer", addr.to_string()),
            ("Label", label),
            (
                "Taildrop",
                if info.is_some() {
                    "READY".to_string()
                } else {
                    "unreachable (saved for later)".to_string()
                },
            ),
        ];
        if let Some(info) = &info {
            pairs.push(("Device ID", info.device_id.clone()));
            pairs.push(("Name", info.name.clone()));
            pairs.push(("OS", info.os.clone()));
        }
        pairs.push(("Saved Peers", saved_count.to_string()));
        ctx.output.print_kv(&pairs);
    }
    Ok(())
}

async fn remove(ctx: &AppContext, target: &str, port: Option<u16>) -> CliResult<()> {
    let default_port = port.unwrap_or_else(|| ctx.config.effective_port());
    let (addr, _) = resolve_target(target, default_port).await?;

    let mut store = SavedPeersStore::load_or_create(&ctx.config_dir)
        .map_err(|err| CliError::general(err.context("failed to load saved peers")))?;
    let exists = store.list().iter().any(|peer| peer.addr == addr);

    if ctx.dry_run {
        if !exists {
            return Err(CliError::general(format!(
                "peer {addr} is not in the saved peers list"
            )));
        }
        let payload = json!({
            "action": "remove",
            "addr": addr.to_string(),
            "removed": false,
            "dry_run": true,
            "saved_peers": store.list().len(),
        });
        if ctx.output.is_json() {
            ctx.output.print_json(&payload)?;
        } else if ctx.output.is_ndjson() {
            ctx.output.print_ndjson(&payload)?;
        } else {
            ctx.output.print_kv(&[
                ("Action", "remove".to_string()),
                ("Peer", addr.to_string()),
                ("Dry Run", "true".to_string()),
                ("Saved Peers", store.list().len().to_string()),
            ]);
        }
        return Ok(());
    }

    let removed = store
        .remove(addr)
        .map_err(|err| CliError::general(err.context("failed to update saved peers")))?;
    if !removed {
        return Err(CliError::general(format!(
            "peer {addr} is not in the saved peers list"
        )));
    }
    let saved_count = store.list().len();

    let payload = json!({
        "action": "remove",
        "addr": addr.to_string(),
        "removed": true,
        "dry_run": false,
        "saved_peers": saved_count,
    });
    if ctx.output.is_json() {
        ctx.output.print_json(&payload)?;
    } else if ctx.output.is_ndjson() {
        ctx.output.print_ndjson(&payload)?;
    } else {
        ctx.output.print_kv(&[
            ("Action", "remove".to_string()),
            ("Peer", addr.to_string()),
            ("Saved Peers", saved_count.to_string()),
        ]);
    }
    Ok(())
}

async fn probe(ctx: &AppContext, target: &str, port: Option<u16>) -> CliResult<()> {
    let default_port = port.unwrap_or_else(|| ctx.config.effective_port());
    let (addr, resolved_name) = resolve_target(target, default_port).await?;
    let client = build_http_client();
    let info = probe_peer(&client, addr).await.ok_or_else(|| {
        CliError::unreachable(format!(
            "peer {addr} is unreachable or does not speak Taildrop"
        ))
        .with_hint("check the address and port, and ensure the peer daemon is running")
    })?;

    let payload = json!({
        "addr": addr.to_string(),
        "resolved_name": resolved_name,
        "reachable": true,
        "app_ready": true,
        "device_id": info.device_id,
        "name": info.name,
        "os": info.os,
        "protocol_version": info.protocol_version,
        "port": info.port,
        "tailscale_user_id": info.tailscale_user_id,
    });
    if ctx.output.is_json() {
        ctx.output.print_json(&payload)?;
    } else if ctx.output.is_ndjson() {
        ctx.output.print_ndjson(&payload)?;
    } else {
        ctx.output.print_kv(&[
            ("Peer", addr.to_string()),
            ("Resolved Name", resolved_name),
            ("Status", "READY".to_string()),
            ("Device ID", info.device_id),
            ("Name", info.name),
            ("OS", info.os),
            ("Protocol", info.protocol_version),
            ("Port", info.port.to_string()),
        ]);
    }
    Ok(())
}
