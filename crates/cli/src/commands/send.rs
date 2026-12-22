use std::io::{IsTerminal, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::anyhow;
use indicatif::{ProgressBar, ProgressDrawTarget};
use serde::Serialize;
use taildrop_core::control::ControlClient;
use taildrop_core::protocol::{OfferTooLarge, format_bytes};
use taildrop_core::{DropEvent, NodeConfig, OfferResponse, OfferStatus, TaildropNode};
use tokio::io::AsyncReadExt;
use tokio::sync::broadcast;

use crate::cli::SendArgs;
use crate::commands::{AppContext, resolve_target};
use crate::exit::{CliError, CliResult};

#[derive(Debug, Serialize)]
struct SendOutput {
    offer_id: Option<String>,
    target: String,
    addr: String,
    kind: String,
    status: String,
    completed: bool,
    bytes: u64,
    dry_run: bool,
}

enum PayloadMode {
    Text {
        text: String,
    },
    Link {
        url: String,
        title: Option<String>,
    },
    Files {
        items: Vec<(PathBuf, String)>,
        total_bytes: u64,
    },
}

impl PayloadMode {
    fn kind(&self) -> &'static str {
        match self {
            PayloadMode::Text { .. } => "text",
            PayloadMode::Link { .. } => "link",
            PayloadMode::Files { .. } => "files",
        }
    }

    fn bytes(&self) -> u64 {
        match self {
            PayloadMode::Files { total_bytes, .. } => *total_bytes,
            PayloadMode::Text { .. } | PayloadMode::Link { .. } => 0,
        }
    }

    fn summary(&self) -> String {
        match self {
            PayloadMode::Text { text } => {
                let mut preview: String = text.chars().take(80).collect();
                if text.chars().count() > 80 {
                    preview.push('…');
                }
                preview
            }
            PayloadMode::Link { url, title } => match title {
                Some(title) => format!("{title} ({url})"),
                None => url.clone(),
            },
            PayloadMode::Files { items, total_bytes } => {
                if items.len() == 1 {
                    format!("{} ({})", items[0].1, format_bytes(*total_bytes))
                } else {
                    format!("{} files ({})", items.len(), format_bytes(*total_bytes))
                }
            }
        }
    }
}

pub async fn run(ctx: &AppContext, mut args: SendArgs) -> CliResult<()> {
    let default_peer = ctx.config.effective_default_peer();
    let target = match args.target.take() {
        Some(first) => {
            if let Some(default) = default_peer
                && args.text.is_none()
                && args.url.is_none()
                && (PathBuf::from(&first).exists() || is_url(&first))
            {
                args.items.insert(0, first);
                default
            } else {
                first
            }
        }
        None => default_peer.ok_or_else(|| {
            CliError::usage(
                "missing target peer (pass <target> or set `taildrop config set default_peer <peer>`)",
            )
        })?,
    };
    let port = args.port.unwrap_or_else(|| ctx.config.effective_port());
    let (peer_addr, peer_name) = resolve_target(&target, port).await?;

    let mut stdin_temp: Option<tempfile::NamedTempFile> = None;

    let mode = if let Some(text) = args.text {
        if args.url.is_some() {
            return Err(CliError::usage("--text and --url cannot be combined"));
        }
        if !args.items.is_empty() {
            return Err(CliError::usage(
                "--text cannot be combined with positional items",
            ));
        }
        PayloadMode::Text { text }
    } else if let Some(url) = args.url {
        if !args.items.is_empty() {
            return Err(CliError::usage(
                "--url cannot be combined with positional items",
            ));
        }
        PayloadMode::Link {
            url,
            title: args.title.clone(),
        }
    } else if args.items.is_empty() && !std::io::stdin().is_terminal() {
        let mut buf = Vec::new();
        tokio::io::stdin()
            .read_to_end(&mut buf)
            .await
            .map_err(|err| CliError::general(anyhow!("failed to read stdin: {err}")))?;

        if args.filename.is_some() || std::str::from_utf8(&buf).is_err() {
            let mut tmp = tempfile::NamedTempFile::new().map_err(|err| {
                CliError::general(anyhow!("failed to create temporary file for stdin: {err}"))
            })?;
            tmp.write_all(&buf)
                .and_then(|_| tmp.flush())
                .map_err(|err| {
                    CliError::general(anyhow!("failed to write stdin to temporary file: {err}"))
                })?;
            let path = tmp.path().to_path_buf();
            let name = args
                .filename
                .clone()
                .unwrap_or_else(|| "stdin.bin".to_string());
            let total_bytes = buf.len() as u64;
            stdin_temp = Some(tmp);
            PayloadMode::Files {
                items: vec![(path, name)],
                total_bytes,
            }
        } else {
            let raw = String::from_utf8(buf)
                .map_err(|err| CliError::general(anyhow!("stdin is not valid UTF-8: {err}")))?;
            let text = raw.strip_suffix('\n').unwrap_or(&raw).to_string();
            if text.is_empty() {
                return Err(CliError::usage("stdin was empty"));
            }
            PayloadMode::Text { text }
        }
    } else if args.items.len() == 1
        && is_url(&args.items[0])
        && !PathBuf::from(&args.items[0]).exists()
    {
        let url = args.items.into_iter().next().unwrap_or_default();
        PayloadMode::Link {
            url,
            title: args.title.clone(),
        }
    } else {
        if args.items.is_empty() {
            return Err(CliError::usage(
                "provide files, a URL, --text <message>, or pipe data on stdin",
            ));
        }
        let mut items = Vec::with_capacity(args.items.len());
        let mut total_bytes = 0u64;
        for item in args.items {
            let path = PathBuf::from(&item);
            let unreadable = |err| {
                CliError::usage(format!(
                    "file not found or unreadable: {} ({err})",
                    path.display()
                ))
            };
            let meta = std::fs::metadata(&path).map_err(unreadable)?;
            if !meta.is_file() {
                return Err(CliError::usage(format!(
                    "not a regular file: {}",
                    path.display()
                )));
            }
            std::fs::File::open(&path).map_err(unreadable)?;
            total_bytes = total_bytes.saturating_add(meta.len());
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("file")
                .to_string();
            items.push((path, name));
        }
        PayloadMode::Files { items, total_bytes }
    };

    // Keep the temporary stdin file alive until the transfer has finished.
    let _stdin_temp_guard = stdin_temp;

    if ctx.dry_run {
        let output = SendOutput {
            offer_id: None,
            target: peer_name.clone(),
            addr: peer_addr.to_string(),
            kind: mode.kind().to_string(),
            status: "dry_run".to_string(),
            completed: false,
            bytes: mode.bytes(),
            dry_run: true,
        };
        print_dry_run(ctx, &output, &mode)?;
        return Ok(());
    }

    if args.no_wait
        && let PayloadMode::Files { items, .. } = &mode
    {
        // The receiver pulls files after this command exits, so the daemon has to serve them.
        if _stdin_temp_guard.is_some() {
            return Err(CliError::usage(
                "--no-wait cannot send a file from stdin: it is deleted when this command exits",
            )
            .with_hint("send the file by path, or drop --no-wait"));
        }
        let resp = send_files_via_daemon(ctx, peer_addr, &peer_name, items).await?;
        ensure_not_rejected(&resp, &peer_name, peer_addr)?;
        let output = SendOutput {
            offer_id: Some(resp.offer_id.to_string()),
            target: peer_name.clone(),
            addr: peer_addr.to_string(),
            kind: mode.kind().to_string(),
            status: offer_status_str(resp.status).to_string(),
            completed: false,
            bytes: mode.bytes(),
            dry_run: false,
        };
        return print_send_output(ctx, &output, &mode);
    }

    let bind_ip = if peer_addr.ip().is_loopback() {
        if peer_addr.is_ipv4() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        }
    } else if let Ok(status) = taildrop_core::tailscale::discover_status().await {
        IpAddr::V4(status.self_ipv4().unwrap_or(Ipv4Addr::UNSPECIFIED))
    } else {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    };

    let node = TaildropNode::start(NodeConfig {
        bind_addr: Some(SocketAddr::new(bind_ip, 0)),
        port: 0,
        config_dir: ctx.config_dir.clone(),
        download_dir: ctx.config.effective_download_dir(),
        auto_accept_from_config: true,
        ..NodeConfig::default()
    })
    .await
    .map_err(CliError::general)?;

    // Subscribe before sending so an early completion event cannot be missed.
    let mut rx = node.subscribe();

    let send_result = match &mode {
        PayloadMode::Text { text } => {
            node.send_text(peer_addr, peer_name.clone(), text.clone())
                .await
        }
        PayloadMode::Link { url, title } => {
            node.send_link(peer_addr, peer_name.clone(), url.clone(), title.clone())
                .await
        }
        PayloadMode::Files { items, .. } => {
            node.send_files_named(peer_addr, peer_name.clone(), items.clone())
                .await
        }
    };
    let resp = send_result.map_err(|err| {
        if err.is::<OfferTooLarge>() {
            return CliError::usage(err.to_string());
        }
        CliError::unreachable(format!(
            "failed to reach {} ({peer_addr}): {err:#}",
            peer_name
        ))
        .with_hint("ensure `taildrop daemon` or the Taildrop app is running on the peer")
    })?;

    ensure_not_rejected(&resp, &peer_name, peer_addr)?;

    let files_mode = matches!(mode, PayloadMode::Files { .. });
    let mut completed = !files_mode && resp.status == OfferStatus::Accepted;

    if files_mode {
        let total_bytes = mode.bytes();
        let bar = if ctx.output.is_tty_stderr() && !ctx.output.quiet() {
            let bar = ProgressBar::new(total_bytes);
            bar.set_draw_target(ProgressDrawTarget::stderr());
            bar.set_message("sending");
            Some(bar)
        } else {
            None
        };

        let offer_id = resp.offer_id;
        let timeout = tokio::time::sleep(Duration::from_secs(args.timeout));
        tokio::pin!(timeout);
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);

        let mut completed_file_bytes = 0u64;
        let mut current_file = String::new();
        let mut current_file_bytes = 0u64;

        loop {
            tokio::select! {
                event = rx.recv() => {
                    match event {
                        Ok(DropEvent::OutgoingTransferProgress(progress))
                            if progress.offer_id == offer_id =>
                        {
                            if let Some(bar) = &bar {
                                if progress.file_name != current_file
                                    || progress.transferred_bytes < current_file_bytes
                                {
                                    if !current_file.is_empty() {
                                        completed_file_bytes =
                                            completed_file_bytes.saturating_add(current_file_bytes);
                                    }
                                    current_file = progress.file_name.clone();
                                }
                                current_file_bytes =
                                    progress.transferred_bytes.min(progress.total_bytes);
                                let position = completed_file_bytes
                                    .saturating_add(current_file_bytes)
                                    .min(total_bytes);
                                bar.set_position(position);
                                bar.set_message(progress.file_name.clone());
                            }
                        }
                        Ok(DropEvent::OutgoingTransferCompleted { offer_id: done })
                            if done == offer_id =>
                        {
                            if let Some(bar) = &bar {
                                bar.set_position(total_bytes);
                                bar.finish_and_clear();
                            }
                            completed = true;
                            break;
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => {
                            if let Some(bar) = &bar {
                                bar.abandon();
                            }
                            return Err(CliError::general(anyhow!(
                                "event stream closed before transfer completed"
                            )));
                        }
                    }
                }
                _ = &mut ctrl_c => {
                    if let Some(bar) = &bar {
                        bar.abandon();
                    }
                    return Err(CliError::general(anyhow!("interrupted")));
                }
                _ = &mut timeout => {
                    if let Some(bar) = &bar {
                        bar.abandon();
                    }
                    return Err(CliError::timeout(format!(
                        "timed out after {}s waiting for {} to receive files",
                        args.timeout, peer_name
                    )));
                }
            }
        }
    }

    let final_status = if completed && resp.status == OfferStatus::Pending {
        OfferStatus::Accepted
    } else {
        resp.status
    };

    let output = SendOutput {
        offer_id: Some(resp.offer_id.to_string()),
        target: peer_name.clone(),
        addr: peer_addr.to_string(),
        kind: mode.kind().to_string(),
        status: offer_status_str(final_status).to_string(),
        completed,
        bytes: mode.bytes(),
        dry_run: false,
    };
    print_send_output(ctx, &output, &mode)?;
    Ok(())
}

async fn send_files_via_daemon(
    ctx: &AppContext,
    peer_addr: SocketAddr,
    peer_name: &str,
    items: &[(PathBuf, String)],
) -> CliResult<OfferResponse> {
    let hint = "start one with `taildrop daemon` or `taildrop service install`, or drop --no-wait";
    if ctx.standalone {
        return Err(CliError::usage(
            "--no-wait needs the daemon to serve files after this command exits",
        )
        .with_hint("drop --standalone or --no-wait"));
    }
    let mut client = ControlClient::connect(&ctx.control_socket_path())
        .await
        .map_err(|_| {
            CliError::unavailable("--no-wait needs a running Taildrop daemon to serve the files")
                .with_hint(hint)
        })?;
    // The daemon has its own working directory.
    let paths = items
        .iter()
        .map(|(path, _)| std::path::absolute(path))
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|err| CliError::general(anyhow!("failed to resolve file path: {err}")))?;
    client
        .send_files(peer_addr, peer_name.to_string(), paths)
        .await
        .map_err(|err| {
            CliError::unreachable(format!(
                "the daemon could not send to {peer_name} ({peer_addr}): {err:#}"
            ))
        })
}

fn ensure_not_rejected(
    resp: &OfferResponse,
    peer_name: &str,
    peer_addr: SocketAddr,
) -> CliResult<()> {
    if resp.status != OfferStatus::Rejected {
        return Ok(());
    }
    let reason = resp
        .message
        .as_deref()
        .filter(|m| !m.trim().is_empty())
        .map(|m| format!(": {m}"))
        .unwrap_or_default();
    Err(CliError::rejected(format!(
        "{peer_name} ({peer_addr}) rejected offer {}{reason}",
        resp.offer_id
    )))
}

fn is_url(item: &str) -> bool {
    item.starts_with("http://") || item.starts_with("https://")
}

fn offer_status_str(status: OfferStatus) -> &'static str {
    match status {
        OfferStatus::Accepted => "accepted",
        OfferStatus::Pending => "pending",
        OfferStatus::Rejected => "rejected",
    }
}

fn print_dry_run(ctx: &AppContext, output: &SendOutput, mode: &PayloadMode) -> CliResult<()> {
    if ctx.output.is_json() {
        ctx.output.print_json(output)?;
    } else if ctx.output.is_ndjson() {
        ctx.output.print_ndjson(output)?;
    } else {
        let pairs = [
            ("dry_run", "true".to_string()),
            ("target", output.target.clone()),
            ("addr", output.addr.clone()),
            ("kind", output.kind.clone()),
            ("summary", mode.summary()),
            ("bytes", output.bytes.to_string()),
        ];
        ctx.output.print_kv(&pairs);
    }
    Ok(())
}

fn print_send_output(ctx: &AppContext, output: &SendOutput, mode: &PayloadMode) -> CliResult<()> {
    if ctx.output.is_json() {
        ctx.output.print_json(output)?;
    } else if ctx.output.is_ndjson() {
        ctx.output.print_ndjson(output)?;
    } else if ctx.output.is_plain() {
        if let Some(offer_id) = &output.offer_id {
            println!("{offer_id}");
        }
    } else {
        println!(
            "Sent {} to {} ({}): {} (offer {})",
            mode.summary(),
            output.target,
            output.addr,
            output.status,
            output.offer_id.as_deref().unwrap_or("-")
        );
    }
    Ok(())
}
