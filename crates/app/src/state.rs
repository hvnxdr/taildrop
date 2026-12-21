//! UI state, background commands, drop-event reduction and the headless demo scene.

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
    SendFileHandles {
        peer_addr: SocketAddr,
        peer_name: String,
        files: Vec<FileHandle>,
    },
    SendQuick {
        peer_addr: SocketAddr,
        peer_name: String,
        payload: QuickPayload,
    },
    AcceptOffer(Uuid),
    DeclineOffer(Uuid),
    CheckUpdates {
        manual: bool,
    },
    InstallUpdate(AvailableUpdate),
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
        #[allow(dead_code)]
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Notice {
    pub(crate) kind: NoticeKind,
    pub(crate) text: String,
}

impl Notice {
    pub(crate) fn info(text: impl Into<String>) -> Self {
        Self {
            kind: NoticeKind::Info,
            text: text.into(),
        }
    }

    pub(crate) fn success(text: impl Into<String>) -> Self {
        Self {
            kind: NoticeKind::Success,
            text: text.into(),
        }
    }

    pub(crate) fn error(text: impl Into<String>) -> Self {
        Self {
            kind: NoticeKind::Error,
            text: text.into(),
        }
    }
}

pub(crate) use taildrop_core::updater::AvailableUpdate;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UpdateDownload {
    pub(crate) version: String,
    pub(crate) downloaded: u64,
    pub(crate) total: u64,
}

pub(crate) struct State {
    pub(crate) device_name: String,
    pub(crate) app_version: String,
    pub(crate) available_update: Option<AvailableUpdate>,
    pub(crate) checking_updates: bool,
    pub(crate) update_download: Option<UpdateDownload>,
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
    /// Status events for offers not in `records` yet: their arrival was lost when the event
    /// stream lagged. Applied when a resync brings the offer in (see `merge_records`).
    pub(crate) unmatched_events: Vec<DropEvent>,
}

pub(crate) fn current_app_version() -> String {
    std::env::var("TAILDROP_APP_VERSION")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            option_env!("TAILDROP_VERSION")
                .unwrap_or(env!("CARGO_PKG_VERSION"))
                .to_string()
        })
}

pub(crate) fn init() -> State {
    let app_version = current_app_version();
    State {
        device_name: default_device_name(),
        app_version,
        available_update: None,
        checking_updates: false,
        update_download: None,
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
        unmatched_events: Vec::new(),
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
    COMMANDS
        .get()
        .is_some_and(|sender| sender.send(command).is_ok())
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

/// Add any canonical records the UI missed (for example while an outgoing send was in flight,
/// or events dropped when the event stream lagged), and move a known record forward to the
/// node's status when the UI's copy is behind. A record never moves backward, so a snapshot
/// taken before fresher events arrived can't undo them.
pub(crate) fn merge_records(s: &mut State, snapshot: Vec<DropRecord>) {
    if snapshot.is_empty() {
        return;
    }
    let mut added = false;
    for record in snapshot {
        match s
            .records
            .iter_mut()
            .find(|known| known.offer_id == record.offer_id)
        {
            Some(known) => {
                if is_ahead(&record.status, &known.status) {
                    known.status = record.status;
                    known.saved_paths = record.saved_paths;
                }
            }
            None => {
                let mut record = record;
                let id = record.offer_id;
                // Events the UI already received for this offer may be newer than the snapshot.
                for event in s
                    .unmatched_events
                    .iter()
                    .filter(|e| event_offer_id(e) == Some(id))
                {
                    let mut next = record.clone();
                    update_record(&mut next, event);
                    if is_ahead(&next.status, &record.status) {
                        record = next;
                    }
                }
                s.unmatched_events.retain(|e| event_offer_id(e) != Some(id));
                s.records.push(record);
                added = true;
            }
        }
    }
    if added {
        s.records
            .sort_by_key(|r| std::cmp::Reverse(r.timestamp_unix));
    }
}

/// Whether status `a` comes later in an offer's lifecycle than `b`: pending, then transferring
/// (by bytes), then a final status. Final statuses never change.
fn is_ahead(a: &DropStatus, b: &DropStatus) -> bool {
    fn stage(status: &DropStatus) -> (u8, u64) {
        match status {
            DropStatus::PendingApproval => (0, 0),
            DropStatus::Transferring { transferred, .. } => (1, *transferred),
            DropStatus::Completed | DropStatus::Rejected | DropStatus::Failed(_) => (2, 0),
        }
    }
    stage(a) > stage(b)
}

fn insert_incoming(s: &mut State, offer: &OfferRequest, status: DropStatus) {
    if s.records
        .iter()
        .any(|record| record.offer_id == offer.offer_id)
    {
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

/// Most status events kept for offers the UI hasn't seen yet.
const MAX_UNMATCHED_EVENTS: usize = 64;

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
        DropEvent::PeersUpdated(_) => {}
        _ => {
            if let DropEvent::TransferFailed { error, .. } = event {
                s.notice = Some(Notice::error(format!("Transfer failed: {error}")));
            }
            let id = event_offer_id(event);
            match s
                .records
                .iter_mut()
                .find(|record| Some(record.offer_id) == id)
            {
                Some(record) => update_record(record, event),
                None => {
                    if s.unmatched_events.len() >= MAX_UNMATCHED_EVENTS {
                        s.unmatched_events.remove(0);
                    }
                    s.unmatched_events.push(event.clone());
                }
            }
        }
    }
}

/// The offer a status event is about; `None` for events that create records or aren't about one.
fn event_offer_id(event: &DropEvent) -> Option<Uuid> {
    match event {
        DropEvent::OfferStatusChanged { offer_id, .. }
        | DropEvent::TransferCompleted { offer_id, .. }
        | DropEvent::TransferFailed { offer_id, .. }
        | DropEvent::OutgoingTransferCompleted { offer_id } => Some(*offer_id),
        DropEvent::TransferProgress(progress) | DropEvent::OutgoingTransferProgress(progress) => {
            Some(progress.offer_id)
        }
        DropEvent::OfferReceived(_)
        | DropEvent::OfferAutoAccepted(_)
        | DropEvent::PeersUpdated(_) => None,
    }
}

/// Apply one status event to the record it is about.
fn update_record(record: &mut DropRecord, event: &DropEvent) {
    match event {
        DropEvent::OfferStatusChanged { status, .. } => {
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
        DropEvent::TransferProgress(progress) | DropEvent::OutgoingTransferProgress(progress) => {
            record.status = DropStatus::Transferring {
                transferred: progress.transferred_bytes,
                total: progress.total_bytes,
            };
        }
        DropEvent::TransferCompleted { saved_paths, .. } => {
            record.status = DropStatus::Completed;
            record.saved_paths = saved_paths.clone();
        }
        DropEvent::OutgoingTransferCompleted { .. } => {
            record.status = DropStatus::Completed;
        }
        DropEvent::TransferFailed { error, .. } => {
            record.status = DropStatus::Failed(error.clone());
        }
        DropEvent::OfferReceived(_)
        | DropEvent::OfferAutoAccepted(_)
        | DropEvent::PeersUpdated(_) => {}
    }
}

pub(crate) fn request_refresh(s: &mut State) {
    if send_command(Command::RefreshPeers) {
        s.refreshing = true;
        s.notice = None;
    } else {
        s.notice = Some(Notice::error(
            "The live Taildrop service is not running in this view.",
        ));
    }
}

pub(crate) fn open_settings(s: &mut State) {
    s.settings_open = true;
    s.add_peer_open = false;
}

pub(crate) fn toggle_settings(s: &mut State) {
    if s.settings_open {
        s.settings_open = false;
    } else {
        open_settings(s);
    }
}

pub(crate) fn set_connection_wait_notice(
    s: &mut State,
    message: String,
    protected_notice: Option<&str>,
) {
    s.listening = false;
    let is_protected = protected_notice.is_some_and(|protected| {
        s.notice
            .as_ref()
            .is_some_and(|current| current.text == protected)
    });
    if !is_protected {
        s.notice = Some(Notice::info(message));
    }
}

pub(crate) fn clear_connection_wait_notice(s: &mut State, expected: &str) {
    if s.notice
        .as_ref()
        .is_some_and(|n| n.kind == NoticeKind::Info && n.text == expected)
    {
        s.notice = None;
    }
}

pub(crate) fn trigger_update_now(s: &mut State) {
    if s.update_download.is_some() || s.checking_updates {
        return;
    }
    if let Some(update) = s.available_update.clone() {
        if send_command(Command::InstallUpdate(update.clone())) {
            s.update_download = Some(UpdateDownload {
                version: update.version,
                downloaded: 0,
                total: update.size_bytes.unwrap_or(0),
            });
            s.notice = None;
        }
    } else if send_command(Command::CheckUpdates { manual: true }) {
        s.checking_updates = true;
        s.notice = None;
    }
}

pub(crate) fn send_file_handles(s: &mut State, files: Vec<FileHandle>) {
    if files.is_empty() {
        return;
    }
    let Some(peer) = s.selected_peer().cloned() else {
        s.notice = Some(Notice::error("Select a nearby peer first."));
        return;
    };
    if !peer.app_ready {
        s.notice = Some(Notice::error(format!(
            "Taildrop isn't running on {} yet.",
            peer.name
        )));
        return;
    }
    let count = files.len();
    let label = if count == 1 {
        "1 file".to_string()
    } else {
        format!("{count} files")
    };
    if send_command(Command::SendFileHandles {
        peer_addr: peer.addr,
        peer_name: peer.name.clone(),
        files,
    }) {
        s.notice = Some(Notice::info(format!("Sending {label} to {}…", peer.name)));
    } else {
        s.notice = Some(Notice::error(
            "The live Taildrop service is not running in this view.",
        ));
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
        s.notice = Some(Notice::error(
            "The live Taildrop service is not running in this view.",
        ));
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
        s.notice = Some(Notice::error(
            "The live Taildrop service is not running in this view.",
        ));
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
            s.notice = Some(Notice::error(
                "The live Taildrop service is not running in this view.",
            ));
        }
        return;
    }

    let text = content
        .text
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .or_else(|| {
            content
                .subject
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
        });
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
        s.notice = Some(Notice::error(
            "The live Taildrop service is not running in this view.",
        ));
    }
}

pub(crate) fn accept_offer(s: &mut State, offer_id: Uuid) {
    if send_command(Command::AcceptOffer(offer_id)) {
        s.notice = None;
    } else {
        s.notice = Some(Notice::error(
            "The live Taildrop service is not running in this view.",
        ));
    }
}

pub(crate) fn decline_offer(s: &mut State, offer_id: Uuid) {
    if send_command(Command::DeclineOffer(offer_id)) {
        s.notice = None;
    } else {
        s.notice = Some(Notice::error(
            "The live Taildrop service is not running in this view.",
        ));
    }
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn demo_peer(
    name: &str,
    os: &str,
    dns_name: &str,
    ip: [u8; 4],
    online: bool,
    app_ready: bool,
) -> PeerStatus {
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

pub(crate) fn empty_scene(s: &mut State) {
    demo_scene(s);
    s.peers.clear();
    s.selected = None;
    s.records.clear();
    s.refreshing = false;
}

pub(crate) fn scanning_scene(s: &mut State) {
    empty_scene(s);
    s.refreshing = true;
}

pub(crate) fn ready_empty_scene(s: &mut State) {
    demo_scene(s);
    s.records.clear();
}

pub(crate) fn add_device_scene(s: &mut State) {
    demo_scene(s);
    s.add_peer_open = true;
    s.add_peer_input = TextEdit::new("100.64.0.42");
}

pub(crate) fn add_device_error_scene(s: &mut State) {
    add_device_scene(s);
    s.add_peer_input = TextEdit::new("my-laptop");
    s.notice = Some(Notice::error(
        "Couldn't add my-laptop: host 'my-laptop' did not resolve to any address",
    ));
}

pub(crate) fn statuses_scene(s: &mut State) {
    demo_scene(s);
    let now = unix_now();
    s.notice = Some(Notice::error("Couldn't reach Studio PC on port 7331"));
    s.records = vec![
        demo_record(
            0x11,
            DropDirection::Outgoing,
            "ThinkPad X1",
            OfferPayload::Files {
                files: vec![FileMeta {
                    id: "st-1".into(),
                    name: "Release-v0.2.tar.gz".into(),
                    size: 42_100_000,
                    sha256: None,
                }],
            },
            DropStatus::PendingApproval,
            Vec::new(),
            now.saturating_sub(15),
        ),
        demo_record(
            0x12,
            DropDirection::Outgoing,
            "Pixel 9",
            OfferPayload::Files {
                files: vec![FileMeta {
                    id: "st-2".into(),
                    name: "Raw-Footage.mov".into(),
                    size: 310_000_000,
                    sha256: None,
                }],
            },
            DropStatus::Rejected,
            Vec::new(),
            now.saturating_sub(180),
        ),
        demo_record(
            0x13,
            DropDirection::Outgoing,
            "Studio PC",
            OfferPayload::Files {
                files: vec![FileMeta {
                    id: "st-3".into(),
                    name: "Build-Logs.zip".into(),
                    size: 4_800_000,
                    sha256: None,
                }],
            },
            DropStatus::Failed("connection refused".into()),
            Vec::new(),
            now.saturating_sub(420),
        ),
    ];
}

pub(crate) fn drop_overlay_scene(s: &mut State) {
    demo_scene(s);
    s.drop_hover = true;
}

pub(crate) fn pending_share_scene(s: &mut State) {
    demo_scene(s);
    s.pending_share = Some(PendingShare::Files {
        id: Uuid::from_u128(0x99),
        paths: vec![
            PathBuf::from("/tmp/IMG_2026.jpg"),
            PathBuf::from("/tmp/IMG_2027.jpg"),
        ],
        summary: "2 photos (6.4 MB)".into(),
    });
}

pub(crate) fn settings_update_scene(s: &mut State) {
    demo_scene(s);
    s.settings_open = true;
    s.available_update = Some(AvailableUpdate {
        version: "0.1.6".into(),
        download_url: "https://example.invalid/taildrop.tar.gz".into(),
        size_bytes: Some(14_200_000),
        notes: Some(
            "Hex design system, Wayland rounded corners, and Tailscale machine names.".into(),
        ),
    });
}

pub(crate) fn settings_downloading_scene(s: &mut State) {
    settings_update_scene(s);
    s.update_download = Some(UpdateDownload {
        version: "0.1.6".into(),
        downloaded: 8_800_000,
        total: 14_200_000,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_wait_notice_protects_restart_notice_only_and_clears_matching_wait() {
        let mut s = init();
        s.listening = true;

        set_connection_wait_notice(&mut s, "Waiting for service".into(), None);
        assert!(!s.listening);
        assert_eq!(s.notice, Some(Notice::info("Waiting for service")));

        // Clearing with a non-matching message leaves the notice alone.
        clear_connection_wait_notice(&mut s, "Other message");
        assert_eq!(s.notice, Some(Notice::info("Waiting for service")));

        // Clearing with the matching message removes it.
        clear_connection_wait_notice(&mut s, "Waiting for service");
        assert_eq!(s.notice, None);

        // The protected restart notice is preserved across wait updates and connects.
        let restart_msg = "Updated, but couldn't restart the background service.";
        s.notice = Some(Notice::error(restart_msg));
        set_connection_wait_notice(&mut s, "Waiting for service".into(), Some(restart_msg));
        assert_eq!(s.notice, Some(Notice::error(restart_msg)));
        clear_connection_wait_notice(&mut s, "Waiting for service");
        assert_eq!(s.notice, Some(Notice::error(restart_msg)));

        // An unrelated older error (such as a past transfer failure) does not hide a wait notice.
        s.notice = Some(Notice::error("Transfer failed: timeout"));
        set_connection_wait_notice(&mut s, "Waiting for service".into(), Some(restart_msg));
        assert_eq!(s.notice, Some(Notice::info("Waiting for service")));
    }
}
