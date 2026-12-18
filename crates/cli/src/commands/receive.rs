//! `taildrop receive`: wait for one incoming drop in a standalone receiver.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::anyhow;
use serde::Serialize;
use taildrop_core::{DropEvent, NodeConfig, OfferPayload, TaildropNode};
use tokio::io::AsyncWriteExt;
use tokio::sync::broadcast;
use uuid::Uuid;

use super::AppContext;
use crate::cli::ReceiveArgs;
use crate::exit::{CliError, CliResult};

#[derive(Debug, Serialize)]
struct ReceiveReceipt {
    offer_id: String,
    from: String,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    saved_paths: Option<Vec<String>>,
}

impl ReceiveReceipt {
    fn text(offer_id: Uuid, from: String, text: String) -> Self {
        Self {
            offer_id: offer_id.to_string(),
            from,
            kind: "text",
            text: Some(text),
            url: None,
            title: None,
            saved_paths: None,
        }
    }

    fn link(offer_id: Uuid, from: String, url: String, title: Option<String>) -> Self {
        Self {
            offer_id: offer_id.to_string(),
            from,
            kind: "link",
            text: None,
            url: Some(url),
            title,
            saved_paths: None,
        }
    }

    fn files(offer_id: Uuid, from: String, saved_paths: Vec<String>) -> Self {
        Self {
            offer_id: offer_id.to_string(),
            from,
            kind: "files",
            text: None,
            url: None,
            title: None,
            saved_paths: Some(saved_paths),
        }
    }
}

pub async fn run(ctx: &AppContext, args: ReceiveArgs) -> CliResult<()> {
    if args.stdout && args.output.is_some() {
        return Err(CliError::usage("--stdout cannot be combined with --output"));
    }
    if args.stdout && (ctx.output.is_json() || ctx.output.is_ndjson()) {
        return Err(CliError::usage("--stdout cannot be combined with --json"));
    }

    let using_temp_dir = args.stdout;
    let temp_dir = if using_temp_dir {
        Some(
            tempfile::tempdir()
                .map_err(|err| CliError::general(anyhow!("failed to create temp dir: {err}")))?,
        )
    } else {
        None
    };

    let output_is_dir = args.output.as_ref().is_some_and(|p| p.is_dir());
    let download_dir = if let Some(dir) = &temp_dir {
        dir.path().to_path_buf()
    } else if let Some(output) = &args.output {
        if output_is_dir {
            output.clone()
        } else {
            output
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."))
        }
    } else {
        ctx.config.effective_download_dir()
    };

    let port = args.port.unwrap_or_else(|| ctx.config.effective_port());
    let node = TaildropNode::start(NodeConfig {
        bind_addr: args.bind,
        port,
        config_dir: ctx.config_dir.clone(),
        download_dir,
        auto_accept_default: true,
        ..NodeConfig::default()
    })
    .await
    .map_err(|err| CliError::general(err))?;

    // Subscribe before advertising the listener so no early event is missed.
    let mut rx = node.subscribe();

    ctx.output.status_line(&format!(
        "Listening for incoming drops on http://{} (device: {})",
        node.listen_addr, node.identity.name
    ));

    let timeout = tokio::time::sleep(Duration::from_secs(args.timeout));
    tokio::pin!(timeout);
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    let mut pending_files: Option<(Uuid, String)> = None;

    loop {
        tokio::select! {
            _ = &mut ctrl_c => {
                return Err(CliError::general(anyhow!("interrupted")));
            }
            _ = &mut timeout => {
                return Err(CliError::timeout(format!(
                    "timed out after {}s waiting for an incoming drop",
                    args.timeout
                )));
            }
            event = rx.recv() => {
                match event {
                    Ok(DropEvent::OfferAutoAccepted(offer)) => {
                        if pending_files.is_some() {
                            continue;
                        }
                        match offer.payload {
                            OfferPayload::Text { text } => {
                                let result = deliver_text(
                                    ctx,
                                    &args,
                                    offer.offer_id,
                                    offer.sender_name,
                                    text,
                                );
                                // Give the HTTP handler a moment to flush its acceptance response.
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                return result;
                            }
                            OfferPayload::Link { url, title } => {
                                let result = deliver_link(
                                    ctx,
                                    &args,
                                    offer.offer_id,
                                    offer.sender_name,
                                    url,
                                    title,
                                );
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                return result;
                            }
                            OfferPayload::Files { .. } => {
                                pending_files = Some((offer.offer_id, offer.sender_name));
                            }
                        }
                    }
                    Ok(DropEvent::TransferCompleted { offer_id, saved_paths }) => {
                        let Some((pending_id, sender)) = pending_files.clone() else {
                            continue;
                        };
                        if pending_id != offer_id {
                            continue;
                        }
                        return deliver_files(
                            ctx,
                            &args,
                            offer_id,
                            sender,
                            saved_paths,
                            temp_dir.is_some(),
                        )
                        .await;
                    }
                    Ok(DropEvent::TransferFailed { offer_id, error }) => {
                        let Some((pending_id, _)) = pending_files.clone() else {
                            continue;
                        };
                        if pending_id != offer_id {
                            continue;
                        }
                        return Err(CliError::general(anyhow!(
                            "transfer of offer {offer_id} failed: {error}"
                        )));
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => {
                        return Err(CliError::general(anyhow!(
                            "event stream closed before a drop was received"
                        )));
                    }
                }
            }
        }
    }
}

fn deliver_text(
    ctx: &AppContext,
    args: &ReceiveArgs,
    offer_id: Uuid,
    from: String,
    text: String,
) -> CliResult<()> {
    if args.stdout {
        return write_stdout_bytes(text.as_bytes());
    }
    if let Some(output) = &args.output {
        return write_output_file(output, text.as_bytes());
    }
    print_receipt(ctx, &ReceiveReceipt::text(offer_id, from, text))
}

fn deliver_link(
    ctx: &AppContext,
    args: &ReceiveArgs,
    offer_id: Uuid,
    from: String,
    url: String,
    title: Option<String>,
) -> CliResult<()> {
    if args.stdout {
        return write_stdout_bytes(url.as_bytes());
    }
    if let Some(output) = &args.output {
        return write_output_file(output, url.as_bytes());
    }
    print_receipt(ctx, &ReceiveReceipt::link(offer_id, from, url, title))
}

async fn deliver_files(
    ctx: &AppContext,
    args: &ReceiveArgs,
    offer_id: Uuid,
    from: String,
    saved_paths: Vec<PathBuf>,
    using_temp_dir: bool,
) -> CliResult<()> {
    if args.stdout {
        if saved_paths.len() != 1 {
            return Err(CliError::usage(
                "--stdout only supports receiving a single file",
            ));
        }
        let path = &saved_paths[0];
        let mut file = tokio::fs::File::open(path).await.map_err(|err| {
            CliError::general(anyhow!("failed to open {}: {err}", path.display()))
        })?;
        let mut stdout = tokio::io::stdout();
        tokio::io::copy(&mut file, &mut stdout)
            .await
            .map_err(|err| CliError::general(anyhow!("failed to write to stdout: {err}")))?;
        stdout
            .flush()
            .await
            .map_err(|err| CliError::general(anyhow!("failed to flush stdout: {err}")))?;
        if using_temp_dir {
            let _ = tokio::fs::remove_file(path).await;
        }
        return Ok(());
    }

    let mut final_paths = saved_paths.clone();
    if let Some(output) = &args.output
        && !output.is_dir()
    {
        if saved_paths.len() > 1 {
            return Err(CliError::usage(
                "--output must be an existing directory when receiving multiple files",
            ));
        }
        if saved_paths.len() == 1 {
            let src = &saved_paths[0];
            if src != output {
                if let Some(parent) = output.parent()
                    && !parent.as_os_str().is_empty()
                {
                    tokio::fs::create_dir_all(parent).await.map_err(|err| {
                        CliError::general(anyhow!(
                            "failed to create directory {}: {err}",
                            parent.display()
                        ))
                    })?;
                }
                if tokio::fs::rename(src, output).await.is_err() {
                    tokio::fs::copy(src, output).await.map_err(|err| {
                        CliError::general(anyhow!("failed to write {}: {err}", output.display()))
                    })?;
                    let _ = tokio::fs::remove_file(src).await;
                }
            }
            final_paths = vec![output.clone()];
        }
    }

    let receipt = ReceiveReceipt::files(
        offer_id,
        from,
        final_paths
            .iter()
            .map(|path| path.display().to_string())
            .collect(),
    );
    print_receipt(ctx, &receipt)
}

fn write_stdout_bytes(bytes: &[u8]) -> CliResult<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(bytes)?;
    out.flush()?;
    Ok(())
}

fn write_output_file(path: &Path, bytes: &[u8]) -> CliResult<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|err| {
            CliError::general(anyhow!(
                "failed to create directory {}: {err}",
                parent.display()
            ))
        })?;
    }
    std::fs::write(path, bytes)
        .map_err(|err| CliError::general(anyhow!("failed to write {}: {err}", path.display())))?;
    Ok(())
}

fn print_receipt(ctx: &AppContext, receipt: &ReceiveReceipt) -> CliResult<()> {
    if ctx.output.is_json() {
        return ctx.output.print_json(receipt);
    }
    if ctx.output.is_ndjson() {
        return ctx.output.print_ndjson(receipt);
    }

    if receipt.kind == "files" {
        if ctx.output.is_plain() {
            if let Some(paths) = &receipt.saved_paths {
                let mut out = String::new();
                for path in paths {
                    out.push_str(path);
                    out.push('\n');
                }
                let mut stdout = std::io::stdout().lock();
                stdout.write_all(out.as_bytes())?;
                stdout.flush()?;
            }
            return Ok(());
        }
        let mut pairs: Vec<(&str, String)> = vec![
            ("Offer ID", receipt.offer_id.clone()),
            ("From", receipt.from.clone()),
            ("Kind", receipt.kind.to_string()),
        ];
        if let Some(paths) = &receipt.saved_paths {
            for path in paths {
                pairs.push(("Saved", path.clone()));
            }
        }
        ctx.output.print_kv(&pairs);
        return Ok(());
    }

    let mut pairs: Vec<(&str, String)> = vec![
        ("Offer ID", receipt.offer_id.clone()),
        ("From", receipt.from.clone()),
        ("Kind", receipt.kind.to_string()),
    ];
    if let Some(text) = &receipt.text {
        pairs.push(("Text", text.clone()));
    }
    if let Some(url) = &receipt.url {
        pairs.push(("URL", url.clone()));
    }
    if let Some(title) = &receipt.title {
        pairs.push(("Title", title.clone()));
    }
    ctx.output.print_kv(&pairs);
    Ok(())
}
