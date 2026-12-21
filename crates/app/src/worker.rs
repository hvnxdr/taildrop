//! Background Tokio runtime that owns the Taildrop node, drains its events and feeds the UI.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use rune::{AppHandle, FileHandle};
use rune_notify::Notification;
use taildrop_core::{DropEvent, OfferPayload, OfferResponse, OfferStatus};
use tokio::sync::mpsc::UnboundedReceiver;
use uuid::Uuid;

use crate::backend::{self, Backend, EventItem};
use crate::state::{self, Command, Notice, PendingShare, QuickPayload, State};

const REFRESH_INTERVAL: Duration = Duration::from_secs(15);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(50);

/// Thread-safe handle to whichever Rune UI window/activity is currently attached.
///
/// On Android, `TaildropForegroundService` keeps the process alive when `TaildropActivity`
/// is destroyed and later recreated. Swapping the `AppHandle` lets the single process-wide
/// `TaildropNode` keep port 7331 bound and immediately re-sync state to the new Activity.
#[derive(Clone)]
struct UiSlot(Arc<RwLock<AppHandle<State>>>);

impl UiSlot {
    fn new(app: AppHandle<State>) -> Self {
        Self(Arc::new(RwLock::new(app)))
    }

    fn replace(&self, app: AppHandle<State>) {
        if let Ok(mut guard) = self.0.write() {
            *guard = app;
        }
    }

    fn update(&self, f: impl FnOnce(&mut State, &mut rune::Tx) + Send + 'static) {
        if let Ok(guard) = self.0.read() {
            guard.update(f);
        }
    }

    fn open(&self) {
        if let Ok(guard) = self.0.read() {
            guard.open();
        }
    }
}

static WORKER_UI: OnceLock<UiSlot> = OnceLock::new();

/// Start the process-wide Tokio worker on first call, or re-attach the UI handle on
/// subsequent calls (for example when Android recreates `TaildropActivity`).
pub(crate) fn start_or_attach(app: AppHandle<State>) {
    if let Some(existing) = WORKER_UI.get() {
        existing.replace(app);
        let _ = state::send_command(Command::SyncUi);
        return;
    }

    let ui = UiSlot::new(app);
    if WORKER_UI.set(ui.clone()).is_err() {
        if let Some(existing) = WORKER_UI.get() {
            existing.replace(ui.0.read().unwrap().clone());
            let _ = state::send_command(Command::SyncUi);
        }
        return;
    }

    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    state::attach_commands(cmd_tx);
    spawn(ui, cmd_rx);
}

pub(crate) fn open_window() {
    if let Some(ui) = WORKER_UI.get() {
        ui.open();
    }
}

/// Start the dedicated Tokio thread. It talks to the Rune UI thread only through `UiSlot::update`.
fn spawn(app: UiSlot, cmd_rx: UnboundedReceiver<Command>) {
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

fn fail_startup(app: &UiSlot, message: String) {
    app.update(move |s, tx| {
        tx.instant();
        s.listening = false;
        s.startup_error = Some(message.clone());
        s.notice = Some(Notice::error(message));
    });
}

async fn sync_ui_state(backend: &Backend, app: &UiSlot) {
    let summary = match backend.summary().await {
        Ok(summary) => summary,
        Err(err) => {
            tracing::warn!("couldn't read the Taildrop node's status: {err:#}");
            return;
        }
    };
    let peers = backend.peers().await;
    let records = backend.records().await;
    let tailscale_ip = summary.tailscale_ip.map(|ip| ip.to_string());
    let device_name = summary.device_name;
    let listen_addr = summary.listen_addr.to_string();

    app.update(move |s, tx| {
        tx.instant();
        s.device_name = device_name;
        s.listen_addr = Some(listen_addr);
        s.listening = true;
        s.startup_error = None;
        match peers {
            Ok(peers) => {
                let refreshing = s.refreshing;
                state::set_peers(s, peers, tailscale_ip, refreshing);
            }
            Err(_) => {
                if tailscale_ip.is_some() {
                    s.tailscale_ip = tailscale_ip;
                }
            }
        }
        state::merge_records(s, records);
    });
}

async fn run(app: UiSlot, mut cmd_rx: UnboundedReceiver<Command>) {
    spawn_update_check(&app, false);
    let socket = backend::control_socket_path();
    // Before connecting, so we don't attach to an outgoing daemon.
    #[cfg(daemon_backend)]
    let (mut quiet_wait, mut protected_notice) =
        match backend::restart_service_after_update(&socket).await {
            backend::RestartOutcome::Skipped => (Duration::ZERO, None),
            backend::RestartOutcome::Restarted => (backend::SERVICE_START_GRACE, None),
            backend::RestartOutcome::DeferredBusy { relaunched } => {
                let message = if relaunched {
                    "Updated, but the background service wasn't restarted while transfers or \
                     pending drops are active. Run `taildrop service restart` once they finish."
                } else {
                    "The background service is running an older version, but wasn't restarted \
                     while transfers or pending drops are active. Run `taildrop service restart` \
                     once they finish."
                };
                tracing::info!("{message}");
                app.update(move |s, tx| {
                    tx.instant();
                    s.notice = Some(Notice::info(message));
                });
                (Duration::ZERO, Some(message.to_string()))
            }
            backend::RestartOutcome::DeferredUnverified { relaunched } => {
                let message = if relaunched {
                    "Updated, but couldn't check whether the background service is idle. \
                     Run `taildrop service restart` when no transfers are active."
                } else {
                    "The background service is running an older version, but couldn't be checked \
                     for active transfers. Run `taildrop service restart` when idle."
                };
                tracing::warn!("{message}");
                app.update(move |s, tx| {
                    tx.instant();
                    s.notice = Some(Notice::error(message));
                });
                (Duration::ZERO, Some(message.to_string()))
            }
            backend::RestartOutcome::TimedOut { relaunched } => {
                let message = if relaunched {
                    "Updated, but restarting the background service timed out. \
                     Check `taildrop service status`."
                } else {
                    "Restarting the outdated background service timed out. \
                     Check `taildrop service status`."
                };
                tracing::warn!("{message}");
                app.update(move |s, tx| {
                    tx.instant();
                    s.notice = Some(Notice::error(message));
                });
                (Duration::ZERO, Some(message.to_string()))
            }
            backend::RestartOutcome::Failed { relaunched, detail } => {
                tracing::warn!("couldn't restart the Taildrop service: {detail}");
                let message = if relaunched {
                    "Updated, but couldn't restart the background service. \
                     Check `taildrop service status` or run `taildrop service restart`."
                } else {
                    "The background service is running an older version and couldn't be restarted. \
                     Run `taildrop service restart`."
                };
                app.update(move |s, tx| {
                    tx.instant();
                    s.notice = Some(Notice::error(message));
                });
                (Duration::ZERO, Some(message.to_string()))
            }
        };
    #[cfg(not(daemon_backend))]
    let (mut quiet_wait, mut protected_notice): (Duration, Option<String>) = (Duration::ZERO, None);

    #[cfg(daemon_backend)]
    let mut grace = Duration::ZERO;
    #[cfg(not(daemon_backend))]
    let grace = Duration::ZERO;
    loop {
        let mut wait_notice: Option<String> = None;
        let protected = protected_notice.clone();
        let backend = match backend::connect(&socket, grace, quiet_wait, |message| {
            tracing::info!("{message}");
            wait_notice = Some(message.clone());
            let protected = protected.clone();
            app.update(move |s, tx| {
                tx.instant();
                state::set_connection_wait_notice(s, message, protected.as_deref());
            });
        })
        .await
        {
            Ok(backend) => {
                if let Some(expected) = wait_notice {
                    app.update(move |s, tx| {
                        tx.instant();
                        state::clear_connection_wait_notice(s, &expected);
                    });
                }
                backend
            }
            Err(err) => {
                let message = format!("Couldn't start the Taildrop service: {err:#}");
                tracing::error!("{message}");
                fail_startup(&app, message);
                return;
            }
        };
        quiet_wait = Duration::ZERO;
        protected_notice = None;

        match serve(&backend, &app, &mut cmd_rx).await {
            Served::Shutdown => return,
            Served::Disconnected => {
                tracing::warn!("lost the Taildrop daemon; reconnecting");
                app.update(|s, tx| {
                    tx.instant();
                    s.listening = false;
                });
                #[cfg(daemon_backend)]
                {
                    grace = backend::DAEMON_RECONNECT_GRACE;
                }
            }
        }
    }
}

enum Served {
    /// The UI's command channel closed.
    Shutdown,
    /// The node's event stream ended (the daemon went away); pick a backend again.
    Disconnected,
}

async fn serve(backend: &Backend, app: &UiSlot, cmd_rx: &mut UnboundedReceiver<Command>) -> Served {
    let mut events = match backend.events().await {
        Ok(events) => events,
        Err(err) => {
            tracing::warn!("couldn't subscribe to Taildrop events: {err:#}");
            return Served::Disconnected;
        }
    };
    let port = match backend.summary().await {
        Ok(summary) => {
            tracing::info!(
                listen_addr = %summary.listen_addr,
                device_name = %summary.device_name,
                daemon = backend.is_daemon(),
                "taildrop-app connected to its node"
            );
            summary.listen_addr.port()
        }
        Err(err) => {
            tracing::warn!("couldn't read the Taildrop node's status: {err:#}");
            return Served::Disconnected;
        }
    };
    sync_ui_state(backend, app).await;

    let refresh_in_flight = Arc::new(AtomicBool::new(false));
    start_refresh(backend, app, port, &refresh_in_flight);

    let mut ticker = tokio::time::interval(REFRESH_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;

    let mut last_progress: Option<Instant> = None;
    let mut sender_names: HashMap<Uuid, String> = HashMap::new();

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                start_refresh(backend, app, port, &refresh_in_flight);
            }
            command = cmd_rx.recv() => {
                let Some(command) = command else { return Served::Shutdown };
                handle_command(backend, app, command, port, &refresh_in_flight);
            }
            event = events.next() => {
                match event {
                    EventItem::Event(event) => {
                        if let DropEvent::TransferProgress(progress) = &event {
                            let now = Instant::now();
                            let due = progress.transferred_bytes >= progress.total_bytes
                                || last_progress.is_none_or(|last| now.duration_since(last) >= PROGRESS_INTERVAL);
                            if !due {
                                continue;
                            }
                            last_progress = Some(now);
                        }
                        handle_event(app, event, &mut sender_names);
                    }
                    EventItem::Lagged(skipped) => {
                        tracing::warn!(skipped, "drop event stream lagged; syncing records");
                        spawn_records_sync(backend, app);
                    }
                    EventItem::Closed => {
                        if backend.is_daemon() {
                            return Served::Disconnected;
                        }
                        return Served::Shutdown;
                    }
                }
            }
        }
    }
}

fn spawn_records_sync(backend: &Backend, app: &UiSlot) {
    let backend = backend.clone();
    let app = app.clone();
    tokio::spawn(async move {
        let records = backend.records().await;
        app.update(move |s, tx| {
            tx.instant();
            state::merge_records(s, records);
        });
    });
}

fn start_refresh(backend: &Backend, app: &UiSlot, port: u16, in_flight: &Arc<AtomicBool>) {
    if in_flight.swap(true, Ordering::AcqRel) {
        return;
    }
    let backend = backend.clone();
    let app = app.clone();
    let flag = Arc::clone(in_flight);
    tokio::spawn(async move {
        refresh_now(&backend, &app, port).await;
        flag.store(false, Ordering::Release);
    });
}

async fn refresh_now(backend: &Backend, app: &UiSlot, port: u16) {
    let result = backend.refresh_peers(port).await;
    let tailscale_ip = backend.tailscale_ip().await.map(|ip| ip.to_string());
    let records = backend.records().await;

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
    backend: &Backend,
    app: &UiSlot,
    command: Command,
    port: u16,
    refresh_in_flight: &Arc<AtomicBool>,
) {
    match command {
        Command::SyncUi => {
            let backend = backend.clone();
            let app = app.clone();
            let refresh_in_flight = Arc::clone(refresh_in_flight);
            tokio::spawn(async move {
                sync_ui_state(&backend, &app).await;
                start_refresh(&backend, &app, port, &refresh_in_flight);
            });
        }
        Command::RefreshPeers => start_refresh(backend, app, port, refresh_in_flight),
        Command::AddPeer(target) => {
            let backend = backend.clone();
            let app = app.clone();
            tokio::spawn(async move {
                let target_label = target.trim().to_string();
                match backend.add_peer(&target).await {
                    Ok(status) => {
                        let peers = backend.peers().await;
                        let tailscale_ip = backend.tailscale_ip().await.map(|ip| ip.to_string());
                        let addr = status.addr;
                        let added = status.clone();
                        let notice = if status.app_ready {
                            Notice::success(format!("Paired with {}", status.name))
                        } else {
                            Notice::info(format!("Saved {} — not reachable yet", status.name))
                        };
                        app.update(move |s, tx| {
                            tx.instant();
                            let peers = peers.unwrap_or_else(|_| {
                                let mut known = s.peers.clone();
                                if !known.iter().any(|p| p.addr == added.addr) {
                                    known.push(added);
                                }
                                known
                            });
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
        Command::StageSharedFiles { id, files } => {
            let app = app.clone();
            tokio::spawn(async move {
                let staged =
                    tokio::task::spawn_blocking(move || stage_shared_files(id, &files)).await;
                match staged {
                    Ok(Ok((paths, summary))) => {
                        app.update(move |s, tx| {
                            tx.instant();
                            let matches_id = matches!(
                                &s.pending_share,
                                Some(PendingShare::PreparingFiles { id: cur, .. }) if *cur == id
                            );
                            if matches_id {
                                s.pending_share = Some(PendingShare::Files { id, paths, summary });
                            }
                        });
                    }
                    Ok(Err(err)) => {
                        let message = format!("Couldn't read shared files: {err}");
                        app.update(move |s, tx| {
                            tx.instant();
                            if matches!(
                                &s.pending_share,
                                Some(PendingShare::PreparingFiles { id: cur, .. }) if *cur == id
                            ) {
                                s.pending_share = None;
                            }
                            s.notice = Some(Notice::error(message));
                        });
                    }
                    Err(err) => {
                        let message = format!("Couldn't stage shared files: {err}");
                        app.update(move |s, tx| {
                            tx.instant();
                            if matches!(
                                &s.pending_share,
                                Some(PendingShare::PreparingFiles { id: cur, .. }) if *cur == id
                            ) {
                                s.pending_share = None;
                            }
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
            let backend = backend.clone();
            let app = app.clone();
            tokio::spawn(async move {
                let count = paths.len();
                let what = if count == 1 {
                    "1 file".to_string()
                } else {
                    format!("{count} files")
                };
                let result = backend
                    .send_files(peer_addr, peer_name.clone(), paths)
                    .await;
                let records = backend.records().await;
                let notice = send_outcome(&peer_name, &what, result);
                app.update(move |s, tx| {
                    tx.instant();
                    state::merge_records(s, records);
                    s.notice = Some(notice);
                });
            });
        }
        Command::SendFileHandles {
            peer_addr,
            peer_name,
            files,
        } => {
            let backend = backend.clone();
            let app = app.clone();
            tokio::spawn(async move {
                let staged =
                    tokio::task::spawn_blocking(move || stage_shared_files(Uuid::new_v4(), &files))
                        .await;
                let paths = match staged {
                    Ok(Ok((paths, _summary))) if !paths.is_empty() => paths,
                    Ok(Ok(_)) => return,
                    Ok(Err(err)) => {
                        let message = format!("Couldn't read selected files: {err}");
                        app.update(move |s, tx| {
                            tx.instant();
                            s.notice = Some(Notice::error(message));
                        });
                        return;
                    }
                    Err(err) => {
                        let message = format!("Couldn't stage selected files: {err}");
                        app.update(move |s, tx| {
                            tx.instant();
                            s.notice = Some(Notice::error(message));
                        });
                        return;
                    }
                };
                let count = paths.len();
                let what = if count == 1 {
                    "1 file".to_string()
                } else {
                    format!("{count} files")
                };
                let result = backend
                    .send_files(peer_addr, peer_name.clone(), paths)
                    .await;
                let records = backend.records().await;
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
            let backend = backend.clone();
            let app = app.clone();
            tokio::spawn(async move {
                let (what, result) = match payload {
                    QuickPayload::Link { url, title } => (
                        "link",
                        backend
                            .send_link(peer_addr, peer_name.clone(), url, title)
                            .await,
                    ),
                    QuickPayload::Text(text) => (
                        "message",
                        backend.send_text(peer_addr, peer_name.clone(), text).await,
                    ),
                };
                let records = backend.records().await;
                let notice = send_outcome(&peer_name, what, result);
                app.update(move |s, tx| {
                    tx.instant();
                    state::merge_records(s, records);
                    s.notice = Some(notice);
                });
            });
        }
        Command::AcceptOffer(offer_id) => {
            let backend = backend.clone();
            let app = app.clone();
            tokio::spawn(async move {
                if let Err(err) = backend.accept_offer(offer_id).await {
                    let message = format!("Couldn't accept the drop: {err}");
                    app.update(move |s, tx| {
                        tx.instant();
                        s.notice = Some(Notice::error(message));
                    });
                }
            });
        }
        Command::DeclineOffer(offer_id) => {
            let backend = backend.clone();
            let app = app.clone();
            tokio::spawn(async move {
                if let Err(err) = backend.reject_offer(offer_id).await {
                    let message = format!("Couldn't decline the drop: {err}");
                    app.update(move |s, tx| {
                        tx.instant();
                        s.notice = Some(Notice::error(message));
                    });
                }
            });
        }
        Command::CheckUpdates { manual } => {
            spawn_update_check(app, manual);
        }
        Command::InstallUpdate(update) => {
            let backend = backend.clone();
            let app = app.clone();
            let current_version = state::current_app_version();
            tokio::spawn(async move {
                if let Some(block) = check_update_active_work(&backend).await {
                    app.update(move |s, tx| {
                        tx.instant();
                        s.update_download = None;
                        s.notice = Some(Notice::error(block));
                    });
                    return;
                }

                let progress_app = app.clone();
                let version = update.version.clone();
                let downloaded_update = match crate::updater::download_update(
                    &current_version,
                    &update,
                    move |downloaded, total| {
                        let version = version.clone();
                        progress_app.update(move |s, tx| {
                            tx.instant();
                            s.update_download = Some(state::UpdateDownload {
                                version,
                                downloaded,
                                total,
                            });
                        });
                    },
                )
                .await
                {
                    Ok(downloaded) => downloaded,
                    Err(err) => {
                        let message = format!("Update failed: {err}");
                        tracing::warn!("{message}");
                        app.update(move |s, tx| {
                            tx.instant();
                            s.update_download = None;
                            s.notice = Some(Notice::error(message));
                        });
                        return;
                    }
                };

                // Re-check right before installing/relaunching so transfers or pending drops
                // that arrived during the download are not aborted.
                if let Some(block) = check_update_active_work(&backend).await {
                    downloaded_update.discard();
                    app.update(move |s, tx| {
                        tx.instant();
                        s.update_download = None;
                        s.notice = Some(Notice::error(block));
                    });
                    return;
                }

                match crate::updater::install_downloaded_update(downloaded_update, &update.version)
                    .await
                {
                    Ok(msg) => {
                        app.update(move |s, tx| {
                            tx.instant();
                            s.update_download = None;
                            s.notice = Some(Notice::info(msg));
                        });
                    }
                    Err(err) => {
                        let message = format!("Update failed: {err}");
                        tracing::warn!("{message}");
                        app.update(move |s, tx| {
                            tx.instant();
                            s.update_download = None;
                            s.notice = Some(Notice::error(message));
                        });
                    }
                }
            });
        }
    }
}

async fn check_update_active_work(backend: &Backend) -> Option<String> {
    match backend.active_work().await {
        Ok(backend::ActiveWork::None) => None,
        Ok(backend::ActiveWork::Transferring) => {
            Some("Wait for active transfers to finish before installing the update.".to_string())
        }
        Ok(backend::ActiveWork::PendingIncoming) => {
            Some("Accept or decline pending drops before installing the update.".to_string())
        }
        Err(err) => {
            tracing::warn!("couldn't check active transfers before updating: {err:#}");
            Some(
                "Couldn't check whether transfers are active. Try installing the update again."
                    .to_string(),
            )
        }
    }
}

fn spawn_update_check(app: &UiSlot, manual: bool) {
    let app = app.clone();
    let current_version = state::current_app_version();
    tokio::spawn(async move {
        match crate::updater::check_latest_release(&current_version).await {
            Ok(available) => {
                app.update(move |s, tx| {
                    tx.instant();
                    s.checking_updates = false;
                    let found = available.is_some();
                    s.available_update = available;
                    if manual && !found {
                        s.notice = Some(Notice::info(format!(
                            "Taildrop v{} is up to date.",
                            s.app_version
                        )));
                    }
                });
            }
            Err(err) => {
                tracing::debug!("update check failed: {err}");
                app.update(move |s, tx| {
                    tx.instant();
                    s.checking_updates = false;
                    if manual {
                        s.notice =
                            Some(Notice::error(format!("Couldn't check for updates: {err}")));
                    }
                });
            }
        }
    });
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

fn handle_event(app: &UiSlot, event: DropEvent, sender_names: &mut HashMap<Uuid, String>) {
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

fn stage_shared_files(id: Uuid, handles: &[FileHandle]) -> anyhow::Result<(Vec<PathBuf>, String)> {
    let staging_dir = taildrop_core::identity::default_config_dir()
        .join("staging")
        .join(id.to_string());
    let mut paths = Vec::with_capacity(handles.len());
    let mut names = Vec::with_capacity(handles.len());
    let mut created_dir = false;

    for (idx, handle) in handles.iter().enumerate() {
        if let Some(existing) = handle.path() {
            paths.push(existing.to_path_buf());
            names.push(handle.name().to_string());
            continue;
        }

        if !created_dir {
            std::fs::create_dir_all(&staging_dir)?;
            created_dir = true;
        }

        let raw_name = sanitize_file_name(handle.name(), idx);
        let dest = unique_staging_path(&staging_dir, &raw_name);
        let mut reader = handle.reader()?;
        let mut writer = std::fs::File::create(&dest)?;
        std::io::copy(&mut reader, &mut writer)?;
        names.push(raw_name);
        paths.push(dest);
    }

    let summary = match names.as_slice() {
        [] => "Files".to_string(),
        [only] => only.clone(),
        [first, rest @ ..] => format!("{first} + {} more", rest.len()),
    };
    Ok((paths, summary))
}

fn sanitize_file_name(raw: &str, idx: usize) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .trim();
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '/' | '\\' | '\0' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        format!("shared-file-{}", idx + 1)
    } else {
        cleaned
    }
}

fn unique_staging_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = Path::new(name).extension().and_then(|e| e.to_str());
    for n in 1..1000 {
        let alt = match ext {
            Some(ext) => format!("{stem}-{n}.{ext}"),
            None => format!("{stem}-{n}"),
        };
        let path = dir.join(alt);
        if !path.exists() {
            return path;
        }
    }
    dir.join(format!("{}-{name}", Uuid::new_v4()))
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
        _ => format!(
            "{}, {}, {} and {} more",
            names[0],
            names[1],
            names[2],
            names.len() - 3
        ),
    }
}
