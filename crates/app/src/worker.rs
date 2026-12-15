//! Background Tokio runtime that owns the Taildrop node, drains its events and feeds the UI.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rune::AppHandle;
use rune_notify::Notification;
use taildrop_core::{
    DropEvent, NodeConfig, OfferPayload, OfferResponse, OfferStatus, TaildropNode,
};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc::UnboundedReceiver;
use uuid::Uuid;

use crate::state::{self, Command, Notice, QuickPayload, State};

const REFRESH_INTERVAL: Duration = Duration::from_secs(15);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(50);

/// Start the dedicated Tokio thread. It talks to the Rune UI thread only through `AppHandle::update`.
pub(crate) fn spawn(app: AppHandle<State>, cmd_rx: UnboundedReceiver<Command>) {
    let spawn_fail_app = app.clone();
    let spawned = std::thread::Builder::new()
        .name("taildrop-runtime".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("taildrop-worker")
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    let message = format!("Couldn't start the Taildrop runtime: {err}");
                    tracing::error!("{message}");
                    fail_startup(&app, message);
                    return;
                }
            };
            runtime.block_on(run(app, cmd_rx));
        });

    if let Err(err) = spawned {
        let message = format!("Couldn't spawn the Taildrop background thread: {err}");
        tracing::error!("{message}");
        fail_startup(&spawn_fail_app, message);
    }
}

fn fail_startup(app: &AppHandle<State>, message: String) {
    app.update(move |s, tx| {
        tx.instant();
        s.listening = false;
        s.startup_error = Some(message.clone());
        s.notice = Some(Notice::error(message));
    });
}

async fn run(app: AppHandle<State>, mut cmd_rx: UnboundedReceiver<Command>) {
    let node = match TaildropNode::start(NodeConfig::default()).await {
        Ok(node) => node,
        Err(err) => {
            let message = format!("Couldn't start the Taildrop service: {err}");
            tracing::error!("{message}");
            fail_startup(&app, message);
            return;
        }
    };

    let device_name = node.identity.name.clone();
    let listen_addr = node.listen_addr.to_string();
    let tailscale_ip = node.tailscale_ip().await.map(|ip| ip.to_string());
    let records = node.records().await;
    tracing::info!(%listen_addr, %device_name, "taildrop-app node started");

    let initial_app = app.clone();
    initial_app.update(move |s, tx| {
        tx.instant();
        s.device_name = device_name;
        s.listen_addr = Some(listen_addr);
        s.tailscale_ip = tailscale_ip;
        s.listening = true;
        s.startup_error = None;
        state::merge_records(s, records);
    });

    let mut events = node.subscribe();
    let port = node.listen_addr.port();
    let refresh_in_flight = Arc::new(AtomicBool::new(false));
    start_refresh(&node, &app, port, &refresh_in_flight);

    let mut ticker = tokio::time::interval(REFRESH_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;

    let mut last_progress: Option<Instant> = None;
    let mut sender_names: HashMap<Uuid, String> = HashMap::new();

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                start_refresh(&node, &app, port, &refresh_in_flight);
            }
            command = cmd_rx.recv() => {
                let Some(command) = command else { break };
                handle_command(&node, &app, command, port, &refresh_in_flight);
            }
            event = events.recv() => {
                match event {
                    Ok(event) => {
                        if let DropEvent::TransferProgress(progress) = &event {
                            let now = Instant::now();
                            let due = progress.transferred_bytes >= progress.total_bytes
                                || last_progress.is_none_or(|last| now.duration_since(last) >= PROGRESS_INTERVAL);
                            if !due {
                                continue;
                            }
                            last_progress = Some(now);
                        }
                        handle_event(&app, event, &mut sender_names);
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "drop event stream lagged; syncing records");
                        spawn_records_sync(&node, &app);
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        }
    }
}

fn spawn_records_sync(node: &TaildropNode, app: &AppHandle<State>) {
    let node = node.clone();
    let app = app.clone();
    tokio::spawn(async move {
        let records = node.records().await;
        app.update(move |s, tx| {
            tx.instant();
            state::merge_records(s, records);
        });
    });
}

fn start_refresh(
    node: &TaildropNode,
    app: &AppHandle<State>,
    port: u16,
    in_flight: &Arc<AtomicBool>,
) {
    if in_flight.swap(true, Ordering::AcqRel) {
        return;
    }
    let node = node.clone();
    let app = app.clone();
    let flag = Arc::clone(in_flight);
    tokio::spawn(async move {
        refresh_now(&node, &app, port).await;
        flag.store(false, Ordering::Release);
    });
}

async fn refresh_now(node: &TaildropNode, app: &AppHandle<State>, port: u16) {
    let result = node.refresh_peers(port).await;
    let tailscale_ip = node.tailscale_ip().await.map(|ip| ip.to_string());
    let records = node.records().await;

    match result {
        Ok(peers) => {
            let app = app.clone();
            app.update(move |s, tx| {
                tx.instant();
                state::set_peers(s, peers, tailscale_ip, false);
                state::merge_records(s, records);
            });
        }
        Err(err) => {
            let message = format!("Tailscale unavailable: {err}");
            tracing::warn!("{message}");
            let app = app.clone();
            app.update(move |s, tx| {
                tx.instant();
                s.refreshing = false;
                if let Some(ip) = tailscale_ip {
                    s.tailscale_ip = Some(ip);
                }
                s.notice = Some(Notice::error(message));
            });
        }
    }
}

fn handle_command(
    node: &TaildropNode,
    app: &AppHandle<State>,
    command: Command,
    port: u16,
    refresh_in_flight: &Arc<AtomicBool>,
) {
    match command {
        Command::RefreshPeers => start_refresh(node, app, port, refresh_in_flight),
        Command::AddPeer(target) => {
            let node = node.clone();
            let app = app.clone();
            tokio::spawn(async move {
                let target_label = target.trim().to_string();
                match node.add_manual_peer(&target).await {
                    Ok(status) => {
                        let peers = node.peers().await;
                        let tailscale_ip = node.tailscale_ip().await.map(|ip| ip.to_string());
                        let addr = status.addr;
                        let notice = if status.app_ready {
                            Notice::success(format!("Paired with {}", status.name))
                        } else {
                            Notice::info(format!("Saved {} — not reachable yet", status.name))
                        };
                        app.update(move |s, tx| {
                            tx.instant();
                            let refreshing = s.refreshing;
                            state::set_peers(s, peers, tailscale_ip, refreshing);
                            s.selected = Some(addr);
                            s.add_peer_open = false;
                            s.add_peer_input.clear();
                            s.notice = Some(notice);
                        });
                    }
                    Err(err) => {
                        let message = format!("Couldn't add {target_label}: {err}");
                        app.update(move |s, tx| {
                            tx.instant();
                            s.notice = Some(Notice::error(message));
                        });
                    }
                }
            });
        }
        Command::SendFiles {
            peer_addr,
            peer_name,
            paths,
        } => {
            let node = node.clone();
            let app = app.clone();
            tokio::spawn(async move {
                let count = paths.len();
                let what = if count == 1 {
                    "1 file".to_string()
                } else {
                    format!("{count} files")
                };
                let result = node.send_files(peer_addr, peer_name.clone(), paths).await;
                let records = node.records().await;
                let notice = send_outcome(&peer_name, &what, result);
                app.update(move |s, tx| {
                    tx.instant();
                    state::merge_records(s, records);
                    s.notice = Some(notice);
                });
            });
        }
        Command::SendQuick {
            peer_addr,
            peer_name,
            payload,
        } => {
            let node = node.clone();
            let app = app.clone();
            tokio::spawn(async move {
                let (what, result) = match payload {
                    QuickPayload::Link(url) => (
                        "link",
                        node.send_link(peer_addr, peer_name.clone(), url, None).await,
                    ),
                    QuickPayload::Text(text) => (
                        "message",
                        node.send_text(peer_addr, peer_name.clone(), text).await,
                    ),
                };
                let records = node.records().await;
                let notice = send_outcome(&peer_name, what, result);
                app.update(move |s, tx| {
                    tx.instant();
                    state::merge_records(s, records);
                    s.notice = Some(notice);
                });
            });
        }
        Command::AcceptOffer(offer_id) => {
            let node = node.clone();
            let app = app.clone();
            tokio::spawn(async move {
                if let Err(err) = node.accept_offer(offer_id).await {
                    let message = format!("Couldn't accept the drop: {err}");
                    app.update(move |s, tx| {
                        tx.instant();
                        s.notice = Some(Notice::error(message));
                    });
                }
            });
        }
        Command::DeclineOffer(offer_id) => {
            let node = node.clone();
            let app = app.clone();
            tokio::spawn(async move {
                if let Err(err) = node.reject_offer(offer_id).await {
                    let message = format!("Couldn't decline the drop: {err}");
                    app.update(move |s, tx| {
                        tx.instant();
                        s.notice = Some(Notice::error(message));
                    });
                }
            });
        }
    }
}

fn send_outcome(peer_name: &str, what: &str, result: anyhow::Result<OfferResponse>) -> Notice {
    match result {
        Ok(response) => match response.status {
            OfferStatus::Accepted => Notice::success(format!("Sent {what} to {peer_name}")),
            OfferStatus::Pending => {
                Notice::info(format!("Sent {what} to {peer_name} — waiting for approval"))
            }
            OfferStatus::Rejected => Notice::error(format!("{peer_name} declined the drop")),
        },
        Err(err) => Notice::error(format!("Couldn't send to {peer_name}: {err}")),
    }
}

fn handle_event(app: &AppHandle<State>, event: DropEvent, sender_names: &mut HashMap<Uuid, String>) {
    match &event {
        DropEvent::OfferReceived(offer) => {
            sender_names.insert(offer.offer_id, offer.sender_name.clone());
            let note = Notification::new(
                format!("taildrop-offer-{}", offer.offer_id),
                format!("Incoming drop from {}", offer.sender_name),
            )
            .body(format!(
                "{} — open Taildrop to accept or decline.",
                offer.payload.summary()
            ))
            .group("taildrop")
            .info("offer_id", offer.offer_id.to_string())
            .sound(true);
            post(note);
        }
        DropEvent::OfferAutoAccepted(offer) => {
            sender_names.insert(offer.offer_id, offer.sender_name.clone());
            let noun = match &offer.payload {
                OfferPayload::Link { .. } => "a link",
                OfferPayload::Text { .. } => "a message",
                OfferPayload::Files { .. } => "files",
            };
            let note = Notification::new(
                format!("taildrop-offer-{}", offer.offer_id),
                format!("{} sent you {noun}", offer.sender_name),
            )
            .body(offer.payload.summary())
            .group("taildrop")
            .info("offer_id", offer.offer_id.to_string())
            .sound(true);
            post(note);
        }
        DropEvent::TransferCompleted {
            offer_id,
            saved_paths,
        } => {
            let title = match sender_names.get(offer_id) {
                Some(name) => format!("Files saved from {name}"),
                None => "Files saved".to_string(),
            };
            let names = summarize_paths(saved_paths);
            let body = if names.is_empty() {
                "Saved to your Taildrop downloads folder.".to_string()
            } else {
                format!("Saved {names} to your Taildrop downloads folder.")
            };
            let note = Notification::new(format!("taildrop-saved-{offer_id}"), title)
                .body(body)
                .group("taildrop")
                .info("offer_id", offer_id.to_string());
            post(note);
        }
        _ => {}
    }

    if matches!(&event, DropEvent::PeersUpdated(_)) {
        return;
    }

    let app = app.clone();
    let ui_event = event;
    app.update(move |s, tx| {
        tx.instant();
        state::apply_drop_event(s, &ui_event);
    });
}

fn post(note: Notification) {
    if !rune_notify::post(&note) {
        tracing::debug!("desktop notification not posted (notifications unavailable or disabled)");
    }
}

fn summarize_paths(paths: &[std::path::PathBuf]) -> String {
    let names: Vec<String> = paths
        .iter()
        .filter_map(|path| Path::new(path).file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    match names.len() {
        0 => String::new(),
        1..=3 => names.join(", "),
        _ => format!("{}, {}, {} and {} more", names[0], names[1], names[2], names.len() - 3),
    }
}
