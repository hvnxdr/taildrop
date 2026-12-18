//! `taildrop status`: local identity, Tailscale status, paths, peer counts, and daemon state.

use serde_json::json;
use taildrop_core::control::ControlClient;
use taildrop_core::tailscale::discover_status;
use taildrop_core::{AppConfig, DeviceIdentity, SavedPeersStore, TrustStore};

use super::AppContext;
use crate::exit::{CliError, CliResult};

pub async fn run(ctx: &AppContext) -> CliResult<()> {
    let identity = DeviceIdentity::load_or_create(&ctx.config_dir, None)
        .map_err(|err| CliError::general(err.context("failed to load device identity")))?;

    let (ts_available, ts_state, ts_ip, ts_dns, ts_error) = match discover_status().await {
        Ok(status) => {
            let ip = status.self_ipv4().map(|ip| ip.to_string());
            let dns = status
                .self_peer
                .as_ref()
                .map(|peer| peer.dns_name.clone())
                .filter(|name| !name.is_empty());
            (true, status.backend_state, ip, dns, None)
        }
        Err(err) => (
            false,
            "unavailable".to_string(),
            None,
            None,
            Some(format!("{err:#}")),
        ),
    };

    let saved_store = SavedPeersStore::load_or_create(&ctx.config_dir)
        .map_err(|err| CliError::general(err.context("failed to load saved peers")))?;
    let saved_count = saved_store.list().len();

    let trust_store = TrustStore::load_or_create(&ctx.config_dir)
        .map_err(|err| CliError::general(err.context("failed to load trust store")))?;
    let trusted_count = trust_store.list().len();

    let download_dir = ctx.config.effective_download_dir();
    let port = ctx.config.effective_port();
    let config_path = AppConfig::path(&ctx.config_dir);

    let control_socket = ctx.control_socket_path();
    let mut daemon_running = false;
    let mut daemon_addr: Option<String> = None;
    let mut pending_inbox: Option<usize> = None;

    if !ctx.standalone
        && let Ok(mut client) = ControlClient::connect(&control_socket).await
        && let Ok(status) = client.status().await
    {
        daemon_running = true;
        daemon_addr = Some(status.listen_addr.to_string());
        pending_inbox = Some(status.pending_inbox);
    }

    if ctx.output.is_json() || ctx.output.is_ndjson() {
        let payload = json!({
            "device_name": identity.name,
            "device_id": identity.device_id,
            "os": identity.os,
            "tailscale": {
                "available": ts_available,
                "backend_state": ts_state,
                "ip": ts_ip,
                "dns_name": ts_dns,
                "error": ts_error,
            },
            "config_dir": ctx.config_dir.display().to_string(),
            "config_path": config_path.display().to_string(),
            "download_dir": download_dir.display().to_string(),
            "port": port,
            "saved_peers": saved_count,
            "trusted_peers": trusted_count,
            "daemon_running": daemon_running,
            "daemon_addr": daemon_addr.as_deref(),
            "pending_inbox": pending_inbox,
            "control_socket": control_socket.display().to_string(),
        });
        if ctx.output.is_json() {
            ctx.output.print_json(&payload)?;
        } else {
            ctx.output.print_ndjson(&payload)?;
        }
        return Ok(());
    }

    let mut pairs: Vec<(&str, String)> = vec![
        ("Device Name", identity.name.clone()),
        ("Device ID", identity.device_id.clone()),
        ("OS", identity.os.clone()),
    ];

    if ts_available {
        pairs.push(("Tailscale", ts_state));
        if let Some(ip) = ts_ip {
            pairs.push(("Tailscale IP", ip));
        }
        if let Some(dns_name) = ts_dns {
            pairs.push(("DNS Name", dns_name));
        }
    } else {
        let reason = ts_error.unwrap_or_else(|| "unknown error".to_string());
        pairs.push(("Tailscale", format!("unavailable ({reason})")));
    }

    pairs.push(("Config Dir", ctx.config_dir.display().to_string()));
    pairs.push(("Config Path", config_path.display().to_string()));
    pairs.push(("Downloads", download_dir.display().to_string()));
    pairs.push(("Port", port.to_string()));
    pairs.push(("Saved Peers", saved_count.to_string()));
    pairs.push(("Trusted Peers", trusted_count.to_string()));
    pairs.push(("Daemon Running", daemon_running.to_string()));
    pairs.push((
        "Daemon Address",
        daemon_addr.unwrap_or_else(|| "-".to_string()),
    ));
    pairs.push((
        "Pending Inbox",
        pending_inbox
            .map(|count| count.to_string())
            .unwrap_or_else(|| "-".to_string()),
    ));
    pairs.push(("Control Socket", control_socket.display().to_string()));

    ctx.output.print_kv(&pairs);
    Ok(())
}
