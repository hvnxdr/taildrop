use serde::Serialize;
use taildrop_core::protocol::format_bytes;
use taildrop_core::{DropEvent, NodeConfig, OfferPayload, TaildropNode};
use tokio::sync::broadcast;

use crate::cli::DaemonArgs;
use crate::commands::AppContext;
use crate::exit::{CliError, CliResult};

#[derive(Debug, Serialize)]
struct DaemonEvent {
    event: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    offer_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload: Option<OfferPayload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transferred_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    saved_paths: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl DaemonEvent {
    fn new(event: &'static str) -> Self {
        Self {
            event,
            offer_id: None,
            from: None,
            kind: None,
            summary: None,
            payload: None,
            file_name: None,
            transferred_bytes: None,
            total_bytes: None,
            saved_paths: None,
            error: None,
        }
    }
}

pub async fn run(ctx: &AppContext, args: DaemonArgs) -> CliResult<()> {
    let port = args.port.unwrap_or_else(|| ctx.config.effective_port());
    let download_dir = args
        .download_dir
        .clone()
        .unwrap_or_else(|| ctx.config.effective_download_dir());
    let auto_accept = if args.prompt {
        false
    } else if args.auto_accept {
        true
    } else {
        ctx.config.effective_auto_accept()
    };

    let node = TaildropNode::start(NodeConfig {
        bind_addr: args.bind,
        port,
        config_dir: ctx.config_dir.clone(),
        download_dir,
        auto_accept_default: auto_accept,
        ..NodeConfig::default()
    })
    .await
    .map_err(|err| CliError::general(err))?;

    let control = if ctx.standalone {
        None
    } else if !cfg!(unix) && ctx.socket.is_none() {
        None
    } else {
        let socket_path = ctx.control_socket_path();
        let handle =
            taildrop_core::control::start_control_server(node.clone(), socket_path.clone())
                .await
                .map_err(|err| CliError::general(err.context("failed to start control server")))?;
        Some((handle, socket_path))
    };

    let machine = ctx.output.is_ndjson() || ctx.output.is_json();
    let control_suffix = control
        .as_ref()
        .map(|(_, path)| format!(", control: {}", path.display()))
        .unwrap_or_default();
    let banner = format!(
        "Taildrop daemon listening on http://{} (device: {}, downloads: {}, {}{})",
        node.listen_addr,
        node.identity.name,
        node.download_dir.display(),
        if auto_accept { "auto-accept" } else { "prompt" },
        control_suffix
    );
    if !ctx.output.quiet() {
        if machine {
            ctx.output.status_line(banner.as_str());
        } else {
            println!("{banner}");
        }
    }

    let mut rx = node.subscribe();
    let shutdown_signal = async {
        #[cfg(unix)]
        {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async {
                    if let Some(ref mut s) = sigterm {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    };
    tokio::pin!(shutdown_signal);

    let result = loop {
        tokio::select! {
            _ = &mut shutdown_signal => {
                let message = "Shutting down Taildrop daemon.";
                if machine {
                    ctx.output.status_line(message);
                } else if !ctx.output.quiet() {
                    println!("\n{message}");
                }
                break Ok(());
            }
            event = rx.recv() => {
                match event {
                    Ok(event) => {
                        if let Err(err) = emit_event(ctx, machine, event) {
                            break Err(err);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break Ok(()),
                }
            }
        }
    };

    if let Some((handle, _)) = control {
        handle.shutdown();
    }
    result
}

fn emit_event(ctx: &AppContext, machine: bool, event: DropEvent) -> CliResult<()> {
    match event {
        DropEvent::OfferAutoAccepted(offer) => {
            if machine {
                let mut out = DaemonEvent::new("offer_auto_accepted");
                out.offer_id = Some(offer.offer_id.to_string());
                out.from = Some(offer.sender_name.clone());
                out.kind = Some(payload_kind(&offer.payload));
                out.summary = Some(offer.payload.summary());
                out.payload = Some(offer.payload);
                ctx.output.print_ndjson(&out)?;
            } else {
                match &offer.payload {
                    OfferPayload::Link { url, .. } => {
                        println!("[LINK] from {}: {url}", offer.sender_name);
                    }
                    OfferPayload::Text { text } => {
                        println!("[TEXT] from {}: {text}", offer.sender_name);
                    }
                    OfferPayload::Files { .. } => {
                        println!(
                            "[FILES] from {}: {} (downloading...)",
                            offer.sender_name,
                            offer.payload.summary()
                        );
                    }
                }
            }
        }
        DropEvent::OfferReceived(offer) => {
            if machine {
                let mut out = DaemonEvent::new("offer_received");
                out.offer_id = Some(offer.offer_id.to_string());
                out.from = Some(offer.sender_name.clone());
                out.kind = Some(payload_kind(&offer.payload));
                out.summary = Some(offer.payload.summary());
                out.payload = Some(offer.payload);
                ctx.output.print_ndjson(&out)?;
            } else {
                println!(
                    "[PENDING] offer {} from {}: {}",
                    offer.offer_id,
                    offer.sender_name,
                    offer.payload.summary()
                );
            }
        }
        DropEvent::TransferProgress(progress) => {
            if machine {
                let mut out = DaemonEvent::new("transfer_progress");
                out.offer_id = Some(progress.offer_id.to_string());
                out.file_name = Some(progress.file_name);
                out.transferred_bytes = Some(progress.transferred_bytes);
                out.total_bytes = Some(progress.total_bytes);
                ctx.output.print_ndjson(&out)?;
            } else {
                let pct = if progress.total_bytes > 0 {
                    (progress.transferred_bytes as f64 / progress.total_bytes as f64) * 100.0
                } else {
                    100.0
                };
                println!(
                    "  -> {}: {}/{} ({pct:.0}%)",
                    progress.file_name,
                    format_bytes(progress.transferred_bytes),
                    format_bytes(progress.total_bytes)
                );
            }
        }
        DropEvent::TransferCompleted {
            offer_id,
            saved_paths,
        } => {
            if machine {
                let mut out = DaemonEvent::new("transfer_completed");
                out.offer_id = Some(offer_id.to_string());
                out.saved_paths = Some(
                    saved_paths
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect(),
                );
                ctx.output.print_ndjson(&out)?;
            } else {
                for path in saved_paths {
                    println!("[SAVED] {}", path.display());
                }
            }
        }
        DropEvent::TransferFailed { offer_id, error } => {
            if machine {
                let mut out = DaemonEvent::new("transfer_failed");
                out.offer_id = Some(offer_id.to_string());
                out.error = Some(error);
                ctx.output.print_ndjson(&out)?;
            } else {
                eprintln!("[ERROR] transfer {offer_id} failed: {error}");
            }
        }
        DropEvent::OutgoingTransferProgress(_)
        | DropEvent::OutgoingTransferCompleted { .. }
        | DropEvent::OfferStatusChanged { .. }
        | DropEvent::PeersUpdated(_) => {}
    }
    Ok(())
}

fn payload_kind(payload: &OfferPayload) -> &'static str {
    match payload {
        OfferPayload::Link { .. } => "link",
        OfferPayload::Text { .. } => "text",
        OfferPayload::Files { .. } => "files",
    }
}
