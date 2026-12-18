//! CLI command implementations and shared application context.

pub mod app;
pub mod completions;
pub mod config;
pub mod daemon;
pub mod doctor;
pub mod history;
pub mod inbox;
pub mod introspect;
pub mod pair;
pub mod peers;
pub mod receive;
pub mod send;
pub mod service;
pub mod status;
pub mod tray_autostart;
pub mod trust;
pub mod uninstall;
pub mod update;

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use taildrop_core::AppConfig;
use taildrop_core::tailscale::discover_status;

use crate::exit::{CliError, CliResult};
use crate::output::OutputContext;

pub struct AppContext {
    pub config_dir: PathBuf,
    pub config: AppConfig,
    pub output: OutputContext,
    pub dry_run: bool,
    #[allow(dead_code)]
    pub non_interactive: bool,
    pub standalone: bool,
    pub socket: Option<PathBuf>,
}

impl AppContext {
    pub fn control_socket_path(&self) -> PathBuf {
        self.socket
            .clone()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| {
                taildrop_core::control::default_control_socket_path(&self.config_dir)
            })
    }
}

/// Resolve a user-supplied peer target into a socket address and a display name.
///
/// Accepts `SocketAddr`, bare `IpAddr`, Tailscale peer names/DNS names, and falls back to
/// DNS resolution via [`taildrop_core::node::resolve_peer_target`].
pub async fn resolve_target(target: &str, default_port: u16) -> CliResult<(SocketAddr, String)> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err(CliError::usage("peer target cannot be empty"));
    }

    if let Ok(addr) = trimmed.parse::<SocketAddr>() {
        return Ok((addr, trimmed.to_string()));
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Ok((SocketAddr::new(ip, default_port), trimmed.to_string()));
    }
    if let Some(inner) = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        && let Ok(ip) = inner.parse::<IpAddr>()
    {
        return Ok((SocketAddr::new(ip, default_port), trimmed.to_string()));
    }

    let (host_part, peer_port) = if let Some((host, port_str)) = trimmed.rsplit_once(':') {
        if !host.is_empty() && !host.contains(':') {
            match port_str.parse::<u16>() {
                Ok(port) => (host, port),
                Err(_) => (trimmed, default_port),
            }
        } else {
            (trimmed, default_port)
        }
    } else {
        (trimmed, default_port)
    };

    if let Ok(status) = discover_status().await {
        let needle = host_part.to_lowercase();
        for peer in status.peers {
            let host_match = peer.host_name.to_lowercase() == needle;
            let dns_match = peer.dns_name.to_lowercase() == needle
                || peer
                    .dns_name
                    .split('.')
                    .next()
                    .is_some_and(|short| short.to_lowercase() == needle);
            if host_match || dns_match {
                let ip = peer.ipv4.ok_or_else(|| {
                    CliError::unreachable(format!(
                        "peer '{}' has no Tailscale IPv4 address",
                        peer.host_name
                    ))
                })?;
                return Ok((SocketAddr::new(IpAddr::V4(ip), peer_port), peer.host_name));
            }
        }
    }

    match taildrop_core::node::resolve_peer_target(trimmed, default_port).await {
        Ok(addr) => Ok((addr, trimmed.to_string())),
        Err(err) => Err(CliError::unreachable(format!(
            "could not resolve peer '{target}': {err:#}"
        ))
        .with_hint("pass a Tailscale peer name, hostname, or ip[:port] address")),
    }
}
