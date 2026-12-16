//! UI state, background commands, drop-event reduction and the headless demo scene.

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use rune::{FileHandle, SharedContent, TextEdit};
use taildrop_core::identity::default_device_name;
use taildrop_core::{
    DropDirection, DropEvent, DropRecord, DropStatus, FileMeta, OfferPayload, OfferRequest,
    OfferStatus, PeerStatus,
};
use tokio::sync::mpsc::UnboundedSender;
use uuid::Uuid;

pub(crate) const APP_ID: &str = "dev.taildrop.Taildrop";
pub(crate) const DEFAULT_PORT: u16 = taildrop_core::DEFAULT_PORT;

/// Messages between the Rune UI thread and the Tokio node thread.
#[derive(Clone)]
pub(crate) enum Command {
    SyncUi,
    RefreshPeers,
    AddPeer(String),
    StageSharedFiles {
        id: Uuid,
        files: Vec<FileHandle>,
    },
    SendFiles {
        peer_addr: SocketAddr,
        peer_name: String,
        paths: Vec<PathBuf>,
    },
    SendQuick {
        peer_addr: SocketAddr,
        peer_name: String,
        payload: QuickPayload,
    },
    AcceptOffer(Uuid),
    DeclineOffer(Uuid),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum QuickPayload {
    Link { url: String, title: Option<String> },
    Text(String),
}

/// Content shared into Taildrop from another app (e.g. Android Share Sheet),
/// waiting for the user to confirm or pick a target device.
#[derive(Clone, Debug)]
pub(crate) enum PendingShare {
    PreparingFiles {
        id: Uuid,
        count: usize,
    },
    Files {
        id: Uuid,
        paths: Vec<PathBuf>,
        summary: String,
    },
    Link {
        url: String,
        title: Option<String>,
    },
    Text {
        text: String,
    },
}

/// Auto-detect a URL versus plain text for the Quick Send bar.
pub(crate) fn classify_quick(input: &str) -> QuickPayload {
    let trimmed = input.trim();
    let is_url = (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
        && !trimmed.chars().any(char::is_whitespace);
    if is_url {
        QuickPayload::Link {
            url: trimmed.to_string(),
            title: None,
        }
    } else {
        QuickPayload::Text(trimmed.to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoticeKind {
    Info,
    Success,
    Error,
}

#[derive(Clone, Debug)]
pub(crate) struct Notice {
    pub(crate) kind: NoticeKind,
    pub(crate) text: String,
}

impl Notice {
    pub(crate) fn info(text: impl Into<String>) -> Self {
        Self { kind: NoticeKind::Info, text: text.into() }
    }

    pub(crate) fn success(text: impl Into<String>) -> Self {
        Self { kind: NoticeKind::Success, text: text.into() }
    }

    pub(crate) fn error(text: impl Into<String>) -> Self {
        Self { kind: NoticeKind::Error, text: text.into() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AvailableUpdate {
    pub(crate) version: String,
    pub(crate) size_bytes: Option<u64>,
    pub(crate) notes: Option<String>,
}

pub(crate) struct State {
    pub(crate) device_name: String,
    pub(crate) app_version: String,
    pub(crate) available_update: Option<AvailableUpdate>,
    pub(crate) listen_addr: Option<String>,
    pub(crate) tailscale_ip: Option<String>,
    pub(crate) listening: bool,
    pub(crate) startup_error: Option<String>,
    pub(crate) refreshing: bool,
    pub(crate) peers: Vec<PeerStatus>,
    pub(crate) selected: Option<SocketAddr>,
    pub(crate) records: Vec<DropRecord>,
    pub(crate) quick_send: TextEdit,
    pub(crate) add_peer_open: bool,
    pub(crate) add_peer_input: TextEdit,
    pub(crate) settings_open: bool,
    pub(crate) pending_share: Option<PendingShare>,
    pub(crate) drop_hover: bool,
    pub(crate) notice: Option<Notice>,
}

pub(crate) fn current_app_version() -> String {
    std::env::var("TAILDROP_APP_VERSION")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
}

pub(crate) fn read_available_update(installed: &str) -> Option<AvailableUpdate> {
    let dir = PathBuf::from(std::env::var_os("TAILDROP_CONFIG_DIR")?);
    let installed_clean = installed.trim().trim_start_matches(['v', 'V']);

    let info_path = dir.join(".update-info.json");
    if let Ok(raw) = std::fs::read_to_string(&info_path)
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
        && let Some(ver_raw) = val.get("version").and_then(|v| v.as_str())
    {
        let ver = ver_raw.trim().trim_start_matches(['v', 'V']);
        if !ver.is_empty() && ver != installed_clean {
            let size_bytes = val.get("size_bytes").and_then(|v| v.as_u64()).filter(|&n| n > 0);
            let notes = val
                .get("notes")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            return Some(AvailableUpdate {
                version: ver.to_string(),
                size_bytes,
                notes,
            });
        }
        return None;
    }

    let legacy_path = dir.join(".update-available");
    let raw = std::fs::read_to_string(legacy_path).ok()?;
    let ver = raw.trim().trim_start_matches(['v', 'V']);
    if ver.is_empty() || ver == installed_clean {
        return None;
    }
    Some(AvailableUpdate {
        version: ver.to_string(),
        size_bytes: None,
        notes: None,
    })
}

pub(crate) fn init() -> State {
    let app_version = current_app_version();
    let available_update = read_available_update(&app_version);
    State {
        device_name: default_device_name(),
        app_version,
        available_update,
        listen_addr: None,
        tailscale_ip: None,
        listening: false,
        startup_error: None,
        refreshing: false,
        peers: Vec::new(),
        selected: None,
        records: Vec::new(),
        quick_send: TextEdit::new(""),
        add_peer_open: false,
        add_peer_input: TextEdit::new(""),
        settings_open: false,
        pending_share: None,
        drop_hover: false,
        notice: None,
    }
}

impl State {
    pub(crate) fn selected_peer(&self) -> Option<&PeerStatus> {
        let addr = self.selected?;
        self.peers.iter().find(|peer| peer.addr == addr)
    }
}

static COMMANDS: OnceLock<UnboundedSender<Command>> = OnceLock::new();

pub(crate) fn attach_commands(sender: UnboundedSender<Command>) {
    let _ = COMMANDS.set(sender);
}

pub(crate) fn send_command(command: Command) -> bool {
    COMMANDS.get().is_some_and(|sender| sender.send(command).is_ok())
}

/// Keep an explicit peer choice while it still exists; otherwise pick the first ready peer.
pub(crate) fn reconcile_selection(s: &mut State) {
    if let Some(selected) = s.selected
        && !s.peers.iter().any(|peer| peer.addr == selected)
    {
        s.selected = None;
    }
    if s.selected.is_none() {
        s.selected = s
            .peers
            .iter()
            .find(|peer| peer.app_ready)
            .or_else(|| s.peers.iter().find(|peer| peer.online))
            .map(|peer| peer.addr);
    }
}

pub(crate) fn set_peers(
    s: &mut State,
    peers: Vec<PeerStatus>,
    tailscale_ip: Option<String>,
    refreshing: bool,
) {
    s.peers = peers;
    s.tailscale_ip = tailscale_ip;
    s.refreshing = refreshing;
    reconcile_selection(s);
}

/// Add any canonical records the UI missed (for example while an outgoing send was in flight),
/// without overwriting fresher event-driven state already in `s.records`.
pub(crate) fn merge_records(s: &mut State, snapshot: Vec<DropRecord>) {
    if snapshot.is_empty() {
        return;
    }
    let known: HashSet<Uuid> = s.records.iter().map(|record| record.offer_id).collect();
    let mut changed = false;
    for record in snapshot {
        if !known.contains(&record.offer_id) {
            s.records.push(record);
            changed = true;
        }
    }
    if changed {
        s.records.sort_by(|a, b| b.timestamp_unix.cmp(&a.timestamp_unix));
    }
}

fn insert_incoming(s: &mut State, offer: &OfferRequest, status: DropStatus) {
    if s.records.iter().any(|record| record.offer_id == offer.offer_id) {
        return;
    }
    s.records.insert(
        0,
        DropRecord {
            offer_id: offer.offer_id,
            direction: DropDirection::Incoming,
            peer_name: offer.sender_name.clone(),
            payload: offer.payload.clone(),
            status,
            saved_paths: Vec::new(),
            timestamp_unix: offer.timestamp_unix,
        },
    );
}

/// Mirror the node's record updates in the UI from the broadcast event stream.
pub(crate) fn apply_drop_event(s: &mut State, event: &DropEvent) {
    match event {
        DropEvent::OfferReceived(offer) => insert_incoming(s, offer, DropStatus::PendingApproval),
        DropEvent::OfferAutoAccepted(offer) => {
            let status = match &offer.payload {
                OfferPayload::Files { files } => DropStatus::Transferring {
                    transferred: 0,
                    total: files.iter().map(|file| file.size).sum(),
                },
                _ => DropStatus::Completed,
            };
            insert_incoming(s, offer, status);
        }
        DropEvent::OfferStatusChanged { offer_id, status } => {
            if let Some(record) = s.records.iter_mut().find(|record| record.offer_id == *offer_id) {
                record.status = match status {
                    OfferStatus::Accepted => match &record.payload {
                        OfferPayload::Files { files } => DropStatus::Transferring {
                            transferred: 0,
                            total: files.iter().map(|file| file.size).sum(),
                        },
                        _ => DropStatus::Completed,
                    },
                    OfferStatus::Pending => DropStatus::PendingApproval,
                    OfferStatus::Rejected => DropStatus::Rejected,
                };
            }
        }
        DropEvent::TransferProgress(progress) => {
            if let Some(record) = s
                .records
                .iter_mut()
                .find(|record| record.offer_id == progress.offer_id)
            {
                record.status = DropStatus::Transferring {
                    transferred: progress.transferred_bytes,
                    total: progress.total_bytes,
                };
            }
        }
        DropEvent::TransferCompleted {
            offer_id,
            saved_paths,
        } => {
            if let Some(record) = s.records.iter_mut().find(|record| record.offer_id == *offer_id) {
                record.status = DropStatus::Completed;
                record.saved_paths = saved_paths.clone();
            }
        }
        DropEvent::TransferFailed { offer_id, error } => {
            if let Some(record) = s.records.iter_mut().find(|record| record.offer_id == *offer_id) {
                record.status = DropStatus::Failed(error.clone());
            }
            s.notice = Some(Notice::error(format!("Transfer failed: {error}")));
        }
        DropEvent::PeersUpdated(_) => {}
    }
}

pub(crate) fn request_refresh(s: &mut State) {
    s.available_update = read_available_update(&s.app_version);
    if send_command(Command::RefreshPeers) {
        s.refreshing = true;
        s.notice = None;
    } else {
        s.notice = Some(Notice::error("The live Taildrop service is not running in this view."));
    }
}

pub(crate) fn open_settings(s: &mut State) {
    s.settings_open = true;
    s.add_peer_open = false;
    s.available_update = read_available_update(&s.app_version);
}

pub(crate) fn toggle_settings(s: &mut State) {
    if s.settings_open {
        s.settings_open = false;
    } else {
        open_settings(s);
    }
}

pub(crate) fn trigger_update_now(s: &mut State, tx: &mut rune::Tx) {
    if let Some(dir) = std::env::var_os("TAILDROP_CONFIG_DIR") {
        let signal = PathBuf::from(dir).join(".check-update");
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let action = if s.available_update.is_some() {
            "install"
        } else {
            "check"
        };
        match std::fs::write(&signal, format!("{action}:{stamp}")) {
            Ok(()) => {
                let msg = if s.available_update.is_some() {
                    "Starting update download…"
                } else {
                    "Checking for updates…"
                };
                s.notice = Some(Notice::info(msg));
            }
            Err(err) => {
                s.notice = Some(Notice::error(format!("Couldn't trigger update check: {err}")));
            }
        }
    } else {
        let _ = tx.open_url("https://github.com/hvnxdr/taildrop/releases/latest");
        s.notice = Some(Notice::info("Opened GitHub Releases."));
    }
}

pub(crate) fn send_files(s: &mut State, paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    let Some(peer) = s.selected_peer().cloned() else {
        s.notice = Some(Notice::error("Select a nearby peer first."));
        return;
    };
    if !peer.app_ready {
        s.notice = Some(Notice::error(format!(
            "{} isn't ready to receive drops right now.",
            peer.name
        )));
        return;
    }
    let count = paths.len();
    let queued = send_command(Command::SendFiles {
        peer_addr: peer.addr,
        peer_name: peer.name.clone(),
        paths,
    });
    if queued {
        let what = if count == 1 {
            "1 file".to_string()
        } else {
            format!("{count} files")
        };
        s.notice = Some(Notice::info(format!("Sending {what} to {}…", peer.name)));
    } else {
        s.notice = Some(Notice::error("The live Taildrop service is not running in this view."));
    }
}

pub(crate) fn send_quick(s: &mut State) {
    let input = s.quick_send.text.trim().to_string();
    if input.is_empty() {
        s.notice = Some(Notice::error("Type a link or message to send."));
        return;
    }
    let Some(peer) = s.selected_peer().cloned() else {
        s.notice = Some(Notice::error("Select a nearby peer first."));
        return;
    };
    if !peer.app_ready {
        s.notice = Some(Notice::error(format!(
            "{} isn't ready to receive drops right now.",
            peer.name
        )));
        return;
    }
    let payload = classify_quick(&input);
    let what = match &payload {
        QuickPayload::Link { .. } => "link",
        QuickPayload::Text(_) => "message",
    };
    let queued = send_command(Command::SendQuick {
        peer_addr: peer.addr,
        peer_name: peer.name.clone(),
        payload,
    });
    if queued {
        s.quick_send.clear();
        s.notice = Some(Notice::info(format!("Sending {what} to {}…", peer.name)));
    } else {
        s.notice = Some(Notice::error("The live Taildrop service is not running in this view."));
    }
}

pub(crate) fn receive_share(s: &mut State, content: SharedContent) {
    if content.is_empty() {
        return;
    }
    if !content.files.is_empty() {
        let id = Uuid::new_v4();
        let count = content.files.len();
        s.pending_share = Some(PendingShare::PreparingFiles { id, count });
        s.notice = None;
        if !send_command(Command::StageSharedFiles {
            id,
            files: content.files,
        }) {
            s.pending_share = None;
            s.notice = Some(Notice::error("The live Taildrop service is not running in this view."));
        }
        return;
    }

    let text = content
        .text
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .or_else(|| content.subject.as_deref().map(str::trim).filter(|t| !t.is_empty()));
    let Some(text) = text else {
        return;
    };

    let subject = content
        .subject
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty() && *t != text)
        .map(ToOwned::to_owned);

    s.pending_share = Some(match classify_quick(text) {
        QuickPayload::Link { url, .. } => PendingShare::Link {
            url,
            title: subject,
        },
        QuickPayload::Text(text) => PendingShare::Text { text },
    });
    s.notice = None;
}

pub(crate) fn dismiss_pending_share(s: &mut State) {
    s.pending_share = None;
}

pub(crate) fn send_pending_share(s: &mut State) {
    let Some(share) = s.pending_share.clone() else {
        return;
    };
    if matches!(share, PendingShare::PreparingFiles { .. }) {
        return;
    }
    let Some(peer) = s.selected_peer().cloned() else {
        s.notice = Some(Notice::error("Select a nearby peer first."));
        return;
    };
    if !peer.app_ready {
        s.notice = Some(Notice::error(format!(
            "{} isn't ready to receive drops right now.",
            peer.name
        )));
        return;
    }

    match share {
        PendingShare::PreparingFiles { .. } => {}
        PendingShare::Files { paths, .. } => {
            s.pending_share = None;
            send_files(s, paths);
        }
        PendingShare::Link { url, title } => {
            let queued = send_command(Command::SendQuick {
                peer_addr: peer.addr,
                peer_name: peer.name.clone(),
                payload: QuickPayload::Link { url, title },
            });
            if queued {
                s.pending_share = None;
                s.notice = Some(Notice::info(format!("Sending link to {}…", peer.name)));
            } else {
                s.notice = Some(Notice::error(
                    "The live Taildrop service is not running in this view.",
                ));
            }
        }
        PendingShare::Text { text } => {
            let queued = send_command(Command::SendQuick {
                peer_addr: peer.addr,
                peer_name: peer.name.clone(),
                payload: QuickPayload::Text(text),
            });
            if queued {
                s.pending_share = None;
                s.notice = Some(Notice::info(format!("Sending message to {}…", peer.name)));
            } else {
                s.notice = Some(Notice::error(
                    "The live Taildrop service is not running in this view.",
                ));
            }
        }
    }
}

pub(crate) fn toggle_add_peer(s: &mut State) {
    s.add_peer_open = !s.add_peer_open;
}

pub(crate) fn submit_add_peer(s: &mut State) {
    let target = s.add_peer_input.text.trim().to_string();
    if target.is_empty() {
        s.notice = Some(Notice::error("Enter a Tailscale IP or hostname."));
        return;
    }
    if send_command(Command::AddPeer(target.clone())) {
        s.notice = Some(Notice::info(format!("Adding {target}…")));
    } else {
        s.notice = Some(Notice::error("The live Taildrop service is not running in this view."));
    }
}

pub(crate) fn accept_offer(s: &mut State, offer_id: Uuid) {
    if send_command(Command::AcceptOffer(offer_id)) {
        s.notice = None;
    } else {
        s.notice = Some(Notice::error("The live Taildrop service is not running in this view."));
    }
}

pub(crate) fn decline_offer(s: &mut State, offer_id: Uuid) {
    if send_command(Command::DeclineOffer(offer_id)) {
        s.notice = None;
    } else {
        s.notice = Some(Notice::error("The live Taildrop service is not running in this view."));
    }
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn demo_peer(name: &str, os: &str, dns_name: &str, ip: [u8; 4], online: bool, app_ready: bool) -> PeerStatus {
    PeerStatus {
        name: name.to_string(),
        dns_name: dns_name.to_string(),
        os: os.to_string(),
        addr: SocketAddr::new(Ipv4Addr::from(ip).into(), DEFAULT_PORT),
        online,
        app_ready,
        same_user: true,
        device_info: None,
    }
}

fn demo_record(
    id: u128,
    direction: DropDirection,
    peer_name: &str,
    payload: OfferPayload,
    status: DropStatus,
    saved_paths: Vec<PathBuf>,
    timestamp_unix: u64,
) -> DropRecord {
    DropRecord {
        offer_id: Uuid::from_u128(id),
        direction,
        peer_name: peer_name.to_string(),
        payload,
        status,
        saved_paths,
        timestamp_unix,
    }
}

/// Headless `--scene demo`: a populated, realistic window with no live tailnet required.
pub(crate) fn demo_scene(s: &mut State) {
    let now = unix_now();
    let demo_download = std::env::temp_dir()
        .join("taildrop-demo")
        .join("Design-Review.pdf");

    s.device_name = "atlas-laptop".to_string();
    s.tailscale_ip = Some("100.101.102.103".to_string());
    s.listen_addr = Some(format!("100.101.102.103:{DEFAULT_PORT}"));
    s.listening = true;
    s.startup_error = None;
    s.refreshing = false;
    s.drop_hover = false;
    s.notice = None;
    s.add_peer_open = false;
    s.pending_share = None;

    s.peers = vec![
        demo_peer(
            "ThinkPad X1",
            "Linux",
            "thinkpad-x1.tailnet.ts.net",
            [100, 64, 0, 21],
            true,
            true,
        ),
        demo_peer(
            "MacBook Air",
            "macOS",
            "macbook-air.tailnet.ts.net",
            [100, 64, 0, 12],
            true,
            true,
        ),
        demo_peer(
            "Pixel 9",
            "Android",
            "pixel-9.tailnet.ts.net",
            [100, 64, 0, 34],
            true,
            true,
        ),
        demo_peer(
            "Studio PC",
            "Windows",
            "studio-pc.tailnet.ts.net",
            [100, 64, 0, 47],
            true,
            false,
        ),
        demo_peer(
            "Home Server",
            "Linux",
            "home-server.tailnet.ts.net",
            [100, 64, 0, 9],
            false,
            false,
        ),
    ];
    s.selected = s.peers.first().map(|peer| peer.addr);

    s.records = vec![
        demo_record(
            0x1,
            DropDirection::Incoming,
            "Pixel 9",
            OfferPayload::Files {
                files: vec![FileMeta {
                    id: "demo-files-1".into(),
                    name: "Screenshots-2026-12.zip".into(),
                    size: 18_400_000,
                    sha256: None,
                }],
            },
            DropStatus::PendingApproval,
            Vec::new(),
            now.saturating_sub(25),
        ),
        demo_record(
            0x2,
            DropDirection::Outgoing,
            "Pixel 9",
            OfferPayload::Files {
                files: vec![FileMeta {
                    id: "demo-files-2".into(),
                    name: "Q4-Roadmap.key".into(),
                    size: 12_500_000,
                    sha256: None,
                }],
            },
            DropStatus::Transferring {
                transferred: 6_800_000,
                total: 12_500_000,
            },
            Vec::new(),
            now.saturating_sub(70),
        ),
        demo_record(
            0x3,
            DropDirection::Incoming,
            "ThinkPad X1",
            OfferPayload::Files {
                files: vec![FileMeta {
                    id: "demo-files-3".into(),
                    name: "Design-Review.pdf".into(),
                    size: 2_400_000,
                    sha256: None,
                }],
            },
            DropStatus::Completed,
            vec![demo_download],
            now.saturating_sub(150),
        ),
        demo_record(
            0x4,
            DropDirection::Outgoing,
            "MacBook Air",
            OfferPayload::Link {
                url: "https://tailscale.com/download".into(),
                title: Some("Tailscale for macOS".into()),
            },
            DropStatus::Completed,
            Vec::new(),
            now.saturating_sub(420),
        ),
        demo_record(
            0x5,
            DropDirection::Incoming,
            "ThinkPad X1",
            OfferPayload::Text {
                text: "Meet at the coffee shop at 3? I'll bring the prototype.".into(),
            },
            DropStatus::Completed,
            Vec::new(),
            now.saturating_sub(900),
        ),
    ];
    s.quick_send = TextEdit::new("");
    s.add_peer_input = TextEdit::new("");
}
