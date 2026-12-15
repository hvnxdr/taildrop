use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand};
use taildrop_core::identity::{default_config_dir, default_download_dir};
use taildrop_core::protocol::format_bytes;
use taildrop_core::tailscale::discover_status;
use taildrop_core::{
    DEFAULT_PORT, DeviceIdentity, DropEvent, NodeConfig, OfferPayload, OfferStatus, TaildropNode,
};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "taildrop",
    version,
    about = "Pure P2P cross-device sharing (links, text, files) over Tailscale"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print local device identity and Tailscale status.
    Info,
    /// Discover Tailscale peers and probe which ones are ready to receive.
    Peers {
        #[arg(short, long, default_value_t = DEFAULT_PORT)]
        port: u16,
    },
    /// Save a peer (ip[:port] or hostname[:port]) for discovery and pull its peer gossip.
    AddPeer {
        /// Peer hostname, Tailscale DNS name, or ip[:port].
        target: String,
    },
    /// Run the background P2P receiver daemon.
    Daemon {
        /// Explicit bind address (defaults to your Tailscale IPv4 on --port).
        #[arg(short, long)]
        bind: Option<SocketAddr>,
        #[arg(short, long, default_value_t = DEFAULT_PORT)]
        port: u16,
        /// Directory where received files are saved.
        #[arg(short, long)]
        download_dir: Option<PathBuf>,
        /// Require explicit approval instead of auto-accepting incoming drops.
        #[arg(long)]
        prompt: bool,
    },
    /// Send files, a link, or text to a peer (hostname, DNS name, or ip[:port]).
    Send {
        /// Target peer hostname, Tailscale DNS name, or ip[:port].
        target: String,
        /// Files or a URL to send (omit when using --text).
        items: Vec<String>,
        /// Send a plain text snippet instead of files/links.
        #[arg(short, long)]
        text: Option<String>,
        /// Target peer port (when not specified in target).
        #[arg(short, long, default_value_t = DEFAULT_PORT)]
        port: u16,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    match cli.command {
        Command::Info => cmd_info().await,
        Command::Peers { port } => cmd_peers(port).await,
        Command::AddPeer { target } => cmd_add_peer(target).await,
        Command::Daemon {
            bind,
            port,
            download_dir,
            prompt,
        } => cmd_daemon(bind, port, download_dir, prompt).await,
        Command::Send {
            target,
            items,
            text,
            port,
        } => cmd_send(target, items, text, port).await,
    }
}

async fn cmd_info() -> Result<()> {
    let config_dir = default_config_dir();
    let id = DeviceIdentity::load_or_create(&config_dir, None)?;
    println!("Device Name:  {}", id.name);
    println!("Device ID:    {}", id.device_id);
    println!("OS:           {}", id.os);
    println!("Downloads:    {}", default_download_dir().display());
    match discover_status().await {
        Ok(st) => {
            println!("Tailscale:    {}", st.backend_state);
            if let Some(ip) = st.self_ipv4() {
                println!("Tailscale IP: {ip}");
            }
            if let Some(self_peer) = st.self_peer {
                println!("DNS Name:     {}", self_peer.dns_name);
            }
        }
        Err(err) => {
            println!("Tailscale:    unavailable ({err})");
        }
    }
    Ok(())
}

async fn cmd_peers(port: u16) -> Result<()> {
    let node = TaildropNode::start(NodeConfig {
        bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        port: 0,
        ..NodeConfig::default()
    })
    .await?;

    let peers = node.refresh_peers(port).await?;
    if peers.is_empty() {
        println!("No Tailscale peers found.");
        return Ok(());
    }

    println!(
        "{:<22} {:<10} {:<22} {:<10} {}",
        "NAME", "OS", "ADDRESS", "TAILSCALE", "TAILDROP"
    );
    for p in peers {
        println!(
            "{:<22} {:<10} {:<22} {:<10} {}",
            p.name,
            p.os,
            p.addr,
            if p.online { "online" } else { "offline" },
            if p.app_ready { "READY" } else { "-" }
        );
    }
    Ok(())
}

async fn cmd_add_peer(target: String) -> Result<()> {
    let node = TaildropNode::start(NodeConfig {
        bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        port: 0,
        ..NodeConfig::default()
    })
    .await?;

    let status = node.add_manual_peer(&target).await?;
    println!("Saved peer {} ({})", status.name, status.addr);
    if let Some(info) = &status.device_info {
        println!("Device ID:    {}", info.device_id);
    }
    println!(
        "Taildrop:     {}",
        if status.app_ready {
            "READY"
        } else if status.online {
            "online"
        } else {
            "unreachable (saved for later)"
        }
    );
    println!("Saved peers:  {}", node.manual_peers().await.len());
    Ok(())
}

async fn cmd_daemon(
    bind: Option<SocketAddr>,
    port: u16,
    download_dir: Option<PathBuf>,
    prompt: bool,
) -> Result<()> {
    let mut cfg = NodeConfig {
        bind_addr: bind,
        port,
        auto_accept_default: !prompt,
        ..NodeConfig::default()
    };
    if let Some(dir) = download_dir {
        cfg.download_dir = dir;
    }

    let node = TaildropNode::start(cfg).await?;
    println!(
        "Taildrop daemon listening on http://{} (device: {}, downloads: {})",
        node.listen_addr,
        node.identity.name,
        node.download_dir.display()
    );

    let mut rx = node.subscribe();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!("\nShutting down Taildrop daemon.");
                break;
            }
            ev = rx.recv() => {
                match ev {
                    Ok(DropEvent::OfferAutoAccepted(offer)) => {
                        match &offer.payload {
                            OfferPayload::Link { url, .. } => {
                                println!("[LINK] from {}: {}", offer.sender_name, url);
                            }
                            OfferPayload::Text { text } => {
                                println!("[TEXT] from {}: {}", offer.sender_name, text);
                            }
                            OfferPayload::Files { files } => {
                                println!("[FILES] from {}: {} (downloading...)", offer.sender_name, offer.payload.summary());
                                let _ = files;
                            }
                        }
                    }
                    Ok(DropEvent::OfferReceived(offer)) => {
                        println!(
                            "[PENDING] offer {} from {}: {}",
                            offer.offer_id,
                            offer.sender_name,
                            offer.payload.summary()
                        );
                    }
                    Ok(DropEvent::TransferProgress(p)) => {
                        let pct = if p.total_bytes > 0 {
                            (p.transferred_bytes as f64 / p.total_bytes as f64) * 100.0
                        } else {
                            100.0
                        };
                        println!(
                            "  -> {}: {}/{} ({pct:.0}%)",
                            p.file_name,
                            format_bytes(p.transferred_bytes),
                            format_bytes(p.total_bytes)
                        );
                    }
                    Ok(DropEvent::TransferCompleted { saved_paths, .. }) => {
                        for p in saved_paths {
                            println!("[SAVED] {}", p.display());
                        }
                    }
                    Ok(DropEvent::TransferFailed { offer_id, error }) => {
                        eprintln!("[ERROR] transfer {offer_id} failed: {error}");
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

async fn cmd_send(
    target: String,
    items: Vec<String>,
    text: Option<String>,
    default_port: u16,
) -> Result<()> {
    let (peer_addr, peer_name) = resolve_target(&target, default_port).await?;

    // Bind ephemeral local server on the same interface family (localhost for localhost, else Tailscale IP)
    let bind_ip = if peer_addr.ip().is_loopback() {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else if let Ok(st) = discover_status().await {
        IpAddr::V4(st.self_ipv4().unwrap_or(Ipv4Addr::UNSPECIFIED))
    } else {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    };

    let node = TaildropNode::start(NodeConfig {
        bind_addr: Some(SocketAddr::new(bind_ip, 0)),
        port: 0,
        ..NodeConfig::default()
    })
    .await?;

    if let Some(snippet) = text {
        let resp = node.send_text(peer_addr, peer_name.clone(), snippet).await?;
        println!("Sent text to {peer_name} ({peer_addr}): {:?}", resp.status);
        return Ok(());
    }

    if items.is_empty() {
        return Err(anyhow!(
            "provide one or more files/URLs, or use --text <message>"
        ));
    }

    if items.len() == 1
        && (items[0].starts_with("http://") || items[0].starts_with("https://"))
        && !PathBuf::from(&items[0]).exists()
    {
        let resp = node
            .send_link(peer_addr, peer_name.clone(), items[0].clone(), None)
            .await?;
        println!("Sent link to {peer_name} ({peer_addr}): {:?}", resp.status);
        return Ok(());
    }

    let paths: Vec<PathBuf> = items.into_iter().map(PathBuf::from).collect();
    let resp = node.send_files(peer_addr, peer_name.clone(), paths).await?;
    println!(
        "Offer {} sent to {peer_name} ({peer_addr}): {:?}",
        resp.offer_id, resp.status
    );

    if resp.status != OfferStatus::Rejected {
        println!("Serving file transfer on {} (press Ctrl-C once receiver finishes)...", node.listen_addr);
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = tokio::time::sleep(Duration::from_secs(120)) => {}
        }
    }
    Ok(())
}

async fn resolve_target(target: &str, default_port: u16) -> Result<(SocketAddr, String)> {
    if let Ok(addr) = target.parse::<SocketAddr>() {
        return Ok((addr, target.to_string()));
    }
    if let Ok(ip) = target.parse::<IpAddr>() {
        return Ok((SocketAddr::new(ip, default_port), target.to_string()));
    }

    let st = discover_status()
        .await
        .context("could not resolve target as IP and Tailscale status is unavailable")?;
    let needle = target.to_lowercase();
    for p in st.peers {
        let host_match = p.host_name.to_lowercase() == needle;
        let dns_match = p.dns_name.to_lowercase() == needle
            || p.dns_name
                .split('.')
                .next()
                .is_some_and(|s| s.to_lowercase() == needle);
        if host_match || dns_match {
            let ip = p
                .ipv4
                .ok_or_else(|| anyhow!("peer {} has no Tailscale IPv4 address", p.host_name))?;
            return Ok((SocketAddr::new(IpAddr::V4(ip), default_port), p.host_name));
        }
    }
    Err(anyhow!(
        "peer '{target}' not found in Tailscale peers (try `taildrop peers` or pass ip:port)"
    ))
}
