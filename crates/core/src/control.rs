use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(unix)]
use serde_json::json;
use uuid::Uuid;

use crate::node::{DropDirection, DropRecord, DropStatus, TaildropNode};
#[cfg(unix)]
use crate::protocol::OfferTooLarge;
use crate::protocol::{
    DropEvent, OfferRequest, OfferResponse, OfferStatus, PeerStatus, TransferProgress,
};

#[cfg(unix)]
use anyhow::Context;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixStream;
#[cfg(unix)]
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
#[cfg(unix)]
use tokio::sync::broadcast;
#[cfg(unix)]
use tokio::task::JoinSet;

/// Maximum bytes accepted for a single newline-delimited control frame. Fits a record of the
/// largest offer ([`crate::protocol::MAX_OFFER_BYTES`]) and the paths its files were saved to.
#[cfg(unix)]
const MAX_CONTROL_LINE_BYTES: usize = 8 * 1024 * 1024;

#[cfg(unix)]
async fn read_capped_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut String,
) -> Result<usize> {
    buf.clear();
    let limit = (MAX_CONTROL_LINE_BYTES + 1) as u64;
    let n = reader.take(limit).read_line(buf).await?;
    if n > MAX_CONTROL_LINE_BYTES {
        return Err(anyhow!(
            "control frame exceeds maximum length of {MAX_CONTROL_LINE_BYTES} bytes"
        ));
    }
    Ok(n)
}
#[cfg(unix)]
use tracing::warn;

pub fn default_control_socket_path(config_dir: &Path) -> PathBuf {
    if let Some(socket) = std::env::var_os("TAILDROP_SOCKET")
        && !socket.is_empty()
    {
        return PathBuf::from(socket);
    }
    config_dir.join("control.sock")
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub device_name: String,
    pub device_id: String,
    pub os: String,
    pub listen_addr: SocketAddr,
    pub download_dir: PathBuf,
    pub pending_inbox: usize,
    pub history_count: usize,
    pub peer_count: usize,
    /// This device's Tailscale IPv4 address, when the daemon can see one.
    #[serde(default)]
    pub tailscale_ip: Option<Ipv4Addr>,
    /// Live transfers currently in flight (incoming pulls, outgoing streams, inter-file gaps,
    /// or recent outgoing file offers awaiting receiver approval). `None` for older daemons.
    #[serde(default)]
    pub active_transfers: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlEvent {
    PeersUpdated {
        count: usize,
    },
    OfferReceived {
        offer: OfferRequest,
    },
    OfferAutoAccepted {
        offer: OfferRequest,
    },
    OfferStatusChanged {
        offer_id: Uuid,
        status: OfferStatus,
    },
    TransferProgress(TransferProgress),
    TransferCompleted {
        offer_id: Uuid,
        saved_paths: Vec<PathBuf>,
    },
    TransferFailed {
        offer_id: Uuid,
        error: String,
    },
    OutgoingTransferProgress(TransferProgress),
    OutgoingTransferCompleted {
        offer_id: Uuid,
    },
    /// The daemon dropped `skipped` events for this subscriber; re-read records to resync.
    Lagged {
        skipped: u64,
    },
}

impl ControlEvent {
    /// The node event this control event mirrors. `None` for `PeersUpdated` (the control
    /// stream only carries a count) and `Lagged` (a stream condition, not a node event).
    pub fn into_drop_event(self) -> Option<DropEvent> {
        Some(match self {
            ControlEvent::PeersUpdated { .. } | ControlEvent::Lagged { .. } => return None,
            ControlEvent::OfferReceived { offer } => DropEvent::OfferReceived(offer),
            ControlEvent::OfferAutoAccepted { offer } => DropEvent::OfferAutoAccepted(offer),
            ControlEvent::OfferStatusChanged { offer_id, status } => {
                DropEvent::OfferStatusChanged { offer_id, status }
            }
            ControlEvent::TransferProgress(progress) => DropEvent::TransferProgress(progress),
            ControlEvent::TransferCompleted {
                offer_id,
                saved_paths,
            } => DropEvent::TransferCompleted {
                offer_id,
                saved_paths,
            },
            ControlEvent::TransferFailed { offer_id, error } => {
                DropEvent::TransferFailed { offer_id, error }
            }
            ControlEvent::OutgoingTransferProgress(progress) => {
                DropEvent::OutgoingTransferProgress(progress)
            }
            ControlEvent::OutgoingTransferCompleted { offer_id } => {
                DropEvent::OutgoingTransferCompleted { offer_id }
            }
        })
    }
}

impl From<DropEvent> for ControlEvent {
    fn from(event: DropEvent) -> Self {
        match event {
            DropEvent::PeersUpdated(peers) => ControlEvent::PeersUpdated { count: peers.len() },
            DropEvent::OfferReceived(offer) => ControlEvent::OfferReceived { offer },
            DropEvent::OfferAutoAccepted(offer) => ControlEvent::OfferAutoAccepted { offer },
            DropEvent::OfferStatusChanged { offer_id, status } => {
                ControlEvent::OfferStatusChanged { offer_id, status }
            }
            DropEvent::TransferProgress(progress) => ControlEvent::TransferProgress(progress),
            DropEvent::TransferCompleted {
                offer_id,
                saved_paths,
            } => ControlEvent::TransferCompleted {
                offer_id,
                saved_paths,
            },
            DropEvent::TransferFailed { offer_id, error } => {
                ControlEvent::TransferFailed { offer_id, error }
            }
            DropEvent::OutgoingTransferProgress(progress) => {
                ControlEvent::OutgoingTransferProgress(progress)
            }
            DropEvent::OutgoingTransferCompleted { offer_id } => {
                ControlEvent::OutgoingTransferCompleted { offer_id }
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlRequest {
    Status,
    ListPeers {
        #[serde(default)]
        port: u16,
        #[serde(default)]
        refresh: bool,
    },
    ListInbox,
    AcceptOffer {
        offer_id: Uuid,
    },
    RejectOffer {
        offer_id: Uuid,
    },
    ListHistory {
        #[serde(default)]
        limit: Option<usize>,
    },
    SubscribeEvents,
    AddPeer {
        target: String,
    },
    SendFiles {
        peer_addr: SocketAddr,
        peer_name: String,
        paths: Vec<PathBuf>,
    },
    SendLink {
        peer_addr: SocketAddr,
        peer_name: String,
        url: String,
        #[serde(default)]
        title: Option<String>,
    },
    SendText {
        peer_addr: SocketAddr,
        peer_name: String,
        text: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlResponse {
    Ok { data: Value },
    Err { error: String },
}

pub struct ControlServerHandle {
    socket_path: PathBuf,
    #[cfg(unix)]
    socket_id: Option<(u64, u64)>,
    abort_handle: tokio::task::AbortHandle,
}

impl ControlServerHandle {
    pub fn shutdown(self) {
        drop(self);
    }
}

impl Drop for ControlServerHandle {
    fn drop(&mut self) {
        self.abort_handle.abort();
        #[cfg(unix)]
        {
            let should_remove = match (self.socket_id, std::fs::symlink_metadata(&self.socket_path))
            {
                (Some((dev, ino)), Ok(meta)) => meta.dev() == dev && meta.ino() == ino,
                (None, _) => true,
                (_, Err(_)) => false,
            };
            if should_remove {
                let _ = std::fs::remove_file(&self.socket_path);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }
}

#[cfg(unix)]
pub async fn start_control_server(
    node: TaildropNode,
    socket_path: PathBuf,
) -> Result<ControlServerHandle> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await.with_context(|| {
            format!(
                "failed to create control socket directory {}",
                parent.display()
            )
        })?;
    }

    if std::fs::symlink_metadata(&socket_path).is_ok() {
        if UnixStream::connect(&socket_path).await.is_ok() {
            return Err(anyhow!(
                "another Taildrop daemon is already listening on {}",
                socket_path.display()
            ));
        }
        match std::fs::remove_file(&socket_path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "failed to remove stale control socket {}",
                        socket_path.display()
                    )
                });
            }
        }
    }

    let listener = tokio::net::UnixListener::bind(&socket_path)
        .with_context(|| format!("failed to bind control socket {}", socket_path.display()))?;
    if let Err(err) = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
    {
        let _ = std::fs::remove_file(&socket_path);
        return Err(err).with_context(|| {
            format!(
                "failed to set permissions on control socket {}",
                socket_path.display()
            )
        });
    }

    let socket_id = std::fs::symlink_metadata(&socket_path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()));

    let task = tokio::spawn(async move {
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _addr)) => {
                            tasks.spawn(handle_control_connection(node.clone(), stream));
                        }
                        Err(err) => {
                            warn!("control socket accept failed: {err}");
                        }
                    }
                }
                Some(result) = tasks.join_next(), if !tasks.is_empty() => {
                    if let Err(err) = result {
                        warn!("control connection task failed: {err}");
                    }
                }
            }
        }
    });

    Ok(ControlServerHandle {
        socket_path,
        socket_id,
        abort_handle: task.abort_handle(),
    })
}

#[cfg(not(unix))]
pub async fn start_control_server(
    _node: TaildropNode,
    _socket_path: PathBuf,
) -> Result<ControlServerHandle> {
    Err(unsupported_control_error())
}

#[cfg(unix)]
async fn handle_control_connection(node: TaildropNode, stream: UnixStream) {
    let (read_half, mut writer) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    loop {
        match read_capped_line(&mut reader, &mut line).await {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let request = match serde_json::from_str::<ControlRequest>(trimmed) {
            Ok(request) => request,
            Err(err) => {
                let response = ControlResponse::Err {
                    error: format!("invalid control request: {err}"),
                };
                if write_control_response(&mut writer, &response)
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };

        if matches!(request, ControlRequest::SubscribeEvents) {
            let mut rx = node.subscribe();
            let subscribed = ControlResponse::Ok {
                data: json!({ "subscribed": true }),
            };
            if write_control_response(&mut writer, &subscribed)
                .await
                .is_err()
            {
                break;
            }
            loop {
                match rx.recv().await {
                    Ok(event) => {
                        let event: ControlEvent = event.into();
                        if write_control_event(&mut writer, &event).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        let event = ControlEvent::Lagged { skipped };
                        if write_control_event(&mut writer, &event).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            break;
        }

        let response = match handle_control_request(&node, request).await {
            Ok(data) => ControlResponse::Ok { data },
            Err(err) => ControlResponse::Err {
                error: format!("{err:#}"),
            },
        };
        if write_control_response(&mut writer, &response)
            .await
            .is_err()
        {
            break;
        }
    }
}

#[cfg(unix)]
async fn handle_control_request(node: &TaildropNode, request: ControlRequest) -> Result<Value> {
    match request {
        ControlRequest::Status => {
            let status = DaemonStatus {
                device_name: node.identity.name.clone(),
                device_id: node.identity.device_id.clone(),
                os: node.identity.os.clone(),
                listen_addr: node.listen_addr,
                download_dir: node.download_dir.clone(),
                pending_inbox: node.pending_incoming().await.len(),
                history_count: node.records().await.len(),
                peer_count: node.peers().await.len(),
                tailscale_ip: node.tailscale_ip().await,
                active_transfers: Some(node.active_transfers_count().await),
            };
            Ok(serde_json::to_value(status)?)
        }
        ControlRequest::ListPeers { port, refresh } => {
            let peers = if refresh {
                node.refresh_peers(port).await?
            } else {
                node.peers().await
            };
            Ok(serde_json::to_value(peers)?)
        }
        ControlRequest::ListInbox => fit_frame(node.pending_incoming().await, |_| true),
        ControlRequest::AcceptOffer { offer_id } => {
            node.accept_offer(offer_id).await?;
            Ok(json!({ "offer_id": offer_id, "status": "accepted" }))
        }
        ControlRequest::RejectOffer { offer_id } => {
            node.reject_offer(offer_id).await?;
            Ok(json!({ "offer_id": offer_id, "status": "rejected" }))
        }
        ControlRequest::ListHistory { limit } => {
            let mut history = node.records().await;
            if let Some(limit) = limit {
                history.truncate(limit);
            }
            // The app takes its approval prompts from here, so those must not be left out.
            fit_frame(history, |record| {
                record.direction == DropDirection::Incoming
                    && matches!(record.status, DropStatus::PendingApproval)
            })
        }
        ControlRequest::AddPeer { target } => {
            Ok(serde_json::to_value(node.add_manual_peer(&target).await?)?)
        }
        ControlRequest::SendFiles {
            peer_addr,
            peer_name,
            paths,
        } => Ok(serde_json::to_value(
            node.send_files(peer_addr, peer_name, paths).await?,
        )?),
        ControlRequest::SendLink {
            peer_addr,
            peer_name,
            url,
            title,
        } => Ok(serde_json::to_value(
            node.send_link(peer_addr, peer_name, url, title).await?,
        )?),
        ControlRequest::SendText {
            peer_addr,
            peer_name,
            text,
        } => Ok(serde_json::to_value(
            node.send_text(peer_addr, peer_name, text).await?,
        )?),
        ControlRequest::SubscribeEvents => Err(anyhow!(
            "subscribe_events must be handled as an event stream"
        )),
    }
}

/// A list reply limited to one control frame: the entries that fit, giving `important` ones
/// and then earlier ones precedence. Splitting it over several frames would break older clients.
#[cfg(unix)]
fn fit_frame<T: Serialize>(items: Vec<T>, important: impl Fn(&T) -> bool) -> Result<Value> {
    // Headroom for the response envelope around the list.
    let mut room = MAX_CONTROL_LINE_BYTES - 1024;
    let mut fitted = vec![None; items.len()];
    for pass in [true, false] {
        for (slot, item) in fitted.iter_mut().zip(&items) {
            if important(item) != pass {
                continue;
            }
            let value = serde_json::to_value(item)?;
            let len = serde_json::to_string(&value)?.len() + 1;
            if len <= room {
                room -= len;
                *slot = Some(value);
            }
        }
    }
    Ok(Value::Array(fitted.into_iter().flatten().collect()))
}

#[cfg(unix)]
async fn write_control_response(
    writer: &mut OwnedWriteHalf,
    response: &ControlResponse,
) -> Result<()> {
    let mut line = serde_json::to_string(response)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(unix)]
async fn write_control_event(writer: &mut OwnedWriteHalf, event: &ControlEvent) -> Result<()> {
    let mut line = serde_json::to_string(event)?;
    if line.len() >= MAX_CONTROL_LINE_BYTES {
        // Clients drop the connection on a longer frame; this makes them reload their state.
        line = serde_json::to_string(&ControlEvent::Lagged { skipped: 1 })?;
    }
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(unix)]
pub struct ControlClient {
    reader: BufReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
    peer_pid: Option<i32>,
}

#[cfg(unix)]
impl ControlClient {
    pub async fn connect(socket_path: &Path) -> Result<Self> {
        let stream = UnixStream::connect(socket_path).await.with_context(|| {
            format!(
                "failed to connect to control socket {}",
                socket_path.display()
            )
        })?;
        let peer_pid = stream.peer_cred().ok().and_then(|cred| cred.pid());
        let (read_half, write_half) = stream.into_split();
        Ok(Self {
            reader: BufReader::new(read_half),
            writer: write_half,
            peer_pid,
        })
    }

    /// Process ID of the peer daemon on this Unix control socket, when reported by the OS.
    pub fn peer_pid(&self) -> Option<i32> {
        self.peer_pid
    }

    async fn request<T: serde::de::DeserializeOwned>(
        &mut self,
        request: ControlRequest,
    ) -> Result<T> {
        let mut line = serde_json::to_string(&request)?;
        line.push('\n');
        // The daemon hangs up on a longer frame, which would hide the reason.
        if line.len() > MAX_CONTROL_LINE_BYTES {
            return Err(OfferTooLarge {
                bytes: line.len(),
                files: matches!(request, ControlRequest::SendFiles { .. }),
            }
            .into());
        }
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.flush().await?;
        match self.read_response().await? {
            ControlResponse::Ok { data } => Ok(serde_json::from_value(data)?),
            ControlResponse::Err { error } => Err(anyhow!(error)),
        }
    }

    async fn read_response(&mut self) -> Result<ControlResponse> {
        let mut line = String::new();
        let read = read_capped_line(&mut self.reader, &mut line).await?;
        if read == 0 {
            return Err(anyhow!("control connection closed"));
        }
        Ok(serde_json::from_str(line.trim())?)
    }

    pub async fn status(&mut self) -> Result<DaemonStatus> {
        self.request(ControlRequest::Status).await
    }

    pub async fn list_peers(&mut self, port: u16, refresh: bool) -> Result<Vec<PeerStatus>> {
        self.request(ControlRequest::ListPeers { port, refresh })
            .await
    }

    pub async fn list_inbox(&mut self) -> Result<Vec<OfferRequest>> {
        self.request(ControlRequest::ListInbox).await
    }

    pub async fn accept_offer(&mut self, offer_id: Uuid) -> Result<()> {
        let _: Value = self
            .request(ControlRequest::AcceptOffer { offer_id })
            .await?;
        Ok(())
    }

    pub async fn reject_offer(&mut self, offer_id: Uuid) -> Result<()> {
        let _: Value = self
            .request(ControlRequest::RejectOffer { offer_id })
            .await?;
        Ok(())
    }

    pub async fn list_history(&mut self, limit: Option<usize>) -> Result<Vec<DropRecord>> {
        self.request(ControlRequest::ListHistory { limit }).await
    }

    pub async fn add_peer(&mut self, target: &str) -> Result<PeerStatus> {
        self.request(ControlRequest::AddPeer {
            target: target.to_string(),
        })
        .await
    }

    pub async fn send_files(
        &mut self,
        peer_addr: SocketAddr,
        peer_name: String,
        paths: Vec<PathBuf>,
    ) -> Result<OfferResponse> {
        self.request(ControlRequest::SendFiles {
            peer_addr,
            peer_name,
            paths,
        })
        .await
    }

    pub async fn send_link(
        &mut self,
        peer_addr: SocketAddr,
        peer_name: String,
        url: String,
        title: Option<String>,
    ) -> Result<OfferResponse> {
        self.request(ControlRequest::SendLink {
            peer_addr,
            peer_name,
            url,
            title,
        })
        .await
    }

    pub async fn send_text(
        &mut self,
        peer_addr: SocketAddr,
        peer_name: String,
        text: String,
    ) -> Result<OfferResponse> {
        self.request(ControlRequest::SendText {
            peer_addr,
            peer_name,
            text,
        })
        .await
    }

    pub async fn subscribe_events(mut self) -> Result<ControlEventStream> {
        let mut line = serde_json::to_string(&ControlRequest::SubscribeEvents)?;
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.flush().await?;
        match self.read_response().await? {
            ControlResponse::Ok { .. } => Ok(ControlEventStream {
                reader: self.reader,
            }),
            ControlResponse::Err { error } => Err(anyhow!(error)),
        }
    }
}

#[cfg(unix)]
pub struct ControlEventStream {
    reader: BufReader<OwnedReadHalf>,
}

#[cfg(unix)]
impl ControlEventStream {
    pub async fn next_event(&mut self) -> Result<Option<ControlEvent>> {
        loop {
            let mut line = String::new();
            let read = read_capped_line(&mut self.reader, &mut line).await?;
            if read == 0 {
                return Ok(None);
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            return Ok(Some(serde_json::from_str(trimmed)?));
        }
    }
}

#[cfg(not(unix))]
pub struct ControlClient;

#[cfg(not(unix))]
impl ControlClient {
    pub async fn connect(_socket_path: &Path) -> Result<Self> {
        Err(unsupported_control_error())
    }

    pub fn peer_pid(&self) -> Option<i32> {
        None
    }

    pub async fn status(&mut self) -> Result<DaemonStatus> {
        Err(unsupported_control_error())
    }

    pub async fn list_peers(&mut self, _port: u16, _refresh: bool) -> Result<Vec<PeerStatus>> {
        Err(unsupported_control_error())
    }

    pub async fn list_inbox(&mut self) -> Result<Vec<OfferRequest>> {
        Err(unsupported_control_error())
    }

    pub async fn accept_offer(&mut self, _offer_id: Uuid) -> Result<()> {
        Err(unsupported_control_error())
    }

    pub async fn reject_offer(&mut self, _offer_id: Uuid) -> Result<()> {
        Err(unsupported_control_error())
    }

    pub async fn list_history(&mut self, _limit: Option<usize>) -> Result<Vec<DropRecord>> {
        Err(unsupported_control_error())
    }

    pub async fn add_peer(&mut self, _target: &str) -> Result<PeerStatus> {
        Err(unsupported_control_error())
    }

    pub async fn send_files(
        &mut self,
        _peer_addr: SocketAddr,
        _peer_name: String,
        _paths: Vec<PathBuf>,
    ) -> Result<OfferResponse> {
        Err(unsupported_control_error())
    }

    pub async fn send_link(
        &mut self,
        _peer_addr: SocketAddr,
        _peer_name: String,
        _url: String,
        _title: Option<String>,
    ) -> Result<OfferResponse> {
        Err(unsupported_control_error())
    }

    pub async fn send_text(
        &mut self,
        _peer_addr: SocketAddr,
        _peer_name: String,
        _text: String,
    ) -> Result<OfferResponse> {
        Err(unsupported_control_error())
    }

    pub async fn subscribe_events(self) -> Result<ControlEventStream> {
        Err(unsupported_control_error())
    }
}

#[cfg(not(unix))]
pub struct ControlEventStream;

#[cfg(not(unix))]
impl ControlEventStream {
    pub async fn next_event(&mut self) -> Result<Option<ControlEvent>> {
        Err(unsupported_control_error())
    }
}

#[cfg(not(unix))]
fn unsupported_control_error() -> anyhow::Error {
    anyhow!("local control socket is only supported on Unix platforms")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::time::Duration;

    use crate::node::NodeConfig;
    use crate::protocol::MAX_OFFER_BYTES;

    async fn spawn_test_node(name: &str, auto_accept: bool, dir: PathBuf) -> TaildropNode {
        TaildropNode::start(NodeConfig {
            bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            port: 0,
            config_dir: dir.join("config"),
            download_dir: dir.join("downloads"),
            device_name: Some(name.into()),
            auto_accept_default: auto_accept,
            auto_accept_from_config: false,
            ephemeral_identity: true,
            tailscale_discovery: false,
        })
        .await
        .expect("start test node")
    }

    #[tokio::test]
    async fn control_server_and_client_handle_requests_and_events() {
        let tmp_sender = tempfile::tempdir().unwrap();
        let tmp_receiver = tempfile::tempdir().unwrap();
        let sender = spawn_test_node("sender", true, tmp_sender.path().to_path_buf()).await;
        let receiver = spawn_test_node("receiver", false, tmp_receiver.path().to_path_buf()).await;

        let socket_path = tmp_receiver.path().join("control.sock");
        let handle = start_control_server(receiver.clone(), socket_path.clone())
            .await
            .expect("start control server");

        let mut client = ControlClient::connect(&socket_path)
            .await
            .expect("connect control client");
        #[cfg(target_os = "linux")]
        assert_eq!(client.peer_pid(), Some(std::process::id() as i32));

        let status = client.status().await.unwrap();
        assert_eq!(status.device_name, "receiver");
        assert_eq!(status.device_id, receiver.identity.device_id);
        assert_eq!(status.os, receiver.identity.os);
        assert_eq!(status.listen_addr, receiver.listen_addr);
        assert_eq!(status.download_dir, receiver.download_dir);
        assert_eq!(status.pending_inbox, 0);
        assert_eq!(status.history_count, 0);
        assert_eq!(status.peer_count, 0);

        receiver
            .add_manual_peer(&sender.listen_addr.to_string())
            .await
            .unwrap();
        let peers = client.list_peers(0, false).await.unwrap();
        assert!(peers.iter().any(|p| p.addr == sender.listen_addr));
        assert_eq!(client.status().await.unwrap().peer_count, 1);

        let mut events = ControlClient::connect(&socket_path)
            .await
            .unwrap()
            .subscribe_events()
            .await
            .unwrap();

        let offer_one = sender
            .send_link(
                receiver.listen_addr,
                "receiver".into(),
                "https://example.com".into(),
                Some("Example".into()),
            )
            .await
            .unwrap();
        let offer_two = sender
            .send_text(receiver.listen_addr, "receiver".into(), "hello".into())
            .await
            .unwrap();
        assert_eq!(offer_one.status, OfferStatus::Pending);
        assert_eq!(offer_two.status, OfferStatus::Pending);

        let mut event_offers = Vec::new();
        for _ in 0..2 {
            let event = tokio::time::timeout(Duration::from_secs(2), events.next_event())
                .await
                .expect("timed out waiting for control event")
                .expect("read control event")
                .expect("event stream ended");
            match event {
                ControlEvent::OfferReceived { offer } => event_offers.push(offer.offer_id),
                other => panic!("unexpected control event: {other:?}"),
            }
        }
        event_offers.sort();
        let mut expected_offers = vec![offer_one.offer_id, offer_two.offer_id];
        expected_offers.sort();
        assert_eq!(event_offers, expected_offers);

        let status = client.status().await.unwrap();
        assert_eq!(status.pending_inbox, 2);

        let inbox = client.list_inbox().await.unwrap();
        assert_eq!(inbox.len(), 2);
        assert!(inbox.iter().any(|o| o.offer_id == offer_one.offer_id));
        assert!(inbox.iter().any(|o| o.offer_id == offer_two.offer_id));
        for pair in inbox.windows(2) {
            assert!(
                pair[0].timestamp_unix > pair[1].timestamp_unix
                    || (pair[0].timestamp_unix == pair[1].timestamp_unix
                        && pair[0].offer_id <= pair[1].offer_id),
                "inbox must be sorted by timestamp descending then offer_id"
            );
        }

        let accepted_id = inbox[0].offer_id;
        let rejected_id = inbox[1].offer_id;
        client.accept_offer(accepted_id).await.unwrap();
        client.reject_offer(rejected_id).await.unwrap();
        assert!(client.accept_offer(accepted_id).await.is_err());

        assert!(client.list_inbox().await.unwrap().is_empty());

        let history = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let history = client.list_history(None).await.unwrap();
                let accepted_completed = history.iter().any(|record| {
                    record.offer_id == accepted_id && record.status == DropStatus::Completed
                });
                let rejected_completed = history.iter().any(|record| {
                    record.offer_id == rejected_id && record.status == DropStatus::Rejected
                });
                if history.len() == 2 && accepted_completed && rejected_completed {
                    return history;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("history should reflect accepted and rejected offers");
        assert_eq!(history.len(), 2);
        assert_eq!(client.list_history(Some(1)).await.unwrap().len(), 1);
        assert!(client.list_history(Some(0)).await.unwrap().is_empty());

        let status = client.status().await.unwrap();
        assert_eq!(status.pending_inbox, 0);
        assert_eq!(status.history_count, 2);

        handle.shutdown();
        assert!(!socket_path.exists());
    }

    #[tokio::test]
    async fn stale_socket_is_cleaned_up_on_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let node = spawn_test_node("restart", true, tmp.path().join("node")).await;
        let socket_path = tmp.path().join("control.sock");

        {
            let stale = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
            drop(stale);
        }
        assert!(socket_path.exists());

        let handle = start_control_server(node.clone(), socket_path.clone())
            .await
            .expect("stale socket should be removed");
        let mut client = ControlClient::connect(&socket_path).await.unwrap();
        assert_eq!(client.status().await.unwrap().device_name, "restart");
        drop(client);

        match start_control_server(node.clone(), socket_path.clone()).await {
            Ok(_) => panic!("second server must not bind a live socket"),
            Err(err) => assert!(
                err.to_string().contains("already listening"),
                "unexpected error: {err:#}"
            ),
        }

        handle.shutdown();
        assert!(!socket_path.exists());

        let handle = start_control_server(node.clone(), socket_path.clone())
            .await
            .expect("socket should be reusable after shutdown");
        let mut client = ControlClient::connect(&socket_path).await.unwrap();
        assert_eq!(client.status().await.unwrap().device_name, "restart");
        handle.shutdown();
        assert!(!socket_path.exists());
    }

    #[tokio::test]
    async fn control_client_adds_peers_and_sends_through_the_daemon() {
        let tmp_daemon = tempfile::tempdir().unwrap();
        let tmp_receiver = tempfile::tempdir().unwrap();
        let daemon = spawn_test_node("daemon", true, tmp_daemon.path().to_path_buf()).await;
        let receiver = spawn_test_node("receiver", true, tmp_receiver.path().to_path_buf()).await;

        let socket_path = tmp_daemon.path().join("control.sock");
        let handle = start_control_server(daemon.clone(), socket_path.clone())
            .await
            .unwrap();
        let mut client = ControlClient::connect(&socket_path).await.unwrap();

        let added = client
            .add_peer(&receiver.listen_addr.to_string())
            .await
            .unwrap();
        assert_eq!(added.addr, receiver.listen_addr);
        assert!(
            daemon
                .peers()
                .await
                .iter()
                .any(|p| p.addr == receiver.listen_addr)
        );

        let text = client
            .send_text(receiver.listen_addr, "receiver".into(), "hi".into())
            .await
            .unwrap();
        assert_eq!(text.status, OfferStatus::Accepted);
        let link = client
            .send_link(
                receiver.listen_addr,
                "receiver".into(),
                "https://example.com".into(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(link.status, OfferStatus::Accepted);

        let file = tmp_daemon.path().join("note.txt");
        std::fs::write(&file, b"payload").unwrap();
        let files = client
            .send_files(receiver.listen_addr, "receiver".into(), vec![file])
            .await
            .unwrap();
        assert_eq!(files.status, OfferStatus::Accepted);
        assert!(
            client
                .send_files(
                    receiver.listen_addr,
                    "receiver".into(),
                    vec![tmp_daemon.path().join("missing.txt")],
                )
                .await
                .is_err()
        );

        let history = client.list_history(None).await.unwrap();
        for id in [text.offer_id, link.offer_id, files.offer_id] {
            assert!(history.iter().any(|r| r.offer_id == id));
        }

        handle.shutdown();
    }

    #[test]
    fn control_events_map_back_to_drop_events() {
        let offer_id = Uuid::new_v4();
        assert!(matches!(
            ControlEvent::OfferStatusChanged {
                offer_id,
                status: OfferStatus::Accepted
            }
            .into_drop_event(),
            Some(DropEvent::OfferStatusChanged { offer_id: id, status: OfferStatus::Accepted }) if id == offer_id
        ));
        assert!(
            ControlEvent::Lagged { skipped: 3 }
                .into_drop_event()
                .is_none()
        );
        assert!(
            ControlEvent::PeersUpdated { count: 1 }
                .into_drop_event()
                .is_none()
        );
    }

    #[test]
    fn control_event_json_uses_snake_case_tagged_representation() {
        let progress = TransferProgress {
            offer_id: Uuid::new_v4(),
            file_name: "a.txt".into(),
            transferred_bytes: 1,
            total_bytes: 2,
        };
        let event = ControlEvent::TransferProgress(progress);
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "transfer_progress");
        assert_eq!(json["file_name"], "a.txt");
        let decoded: ControlEvent = serde_json::from_value(json).unwrap();
        assert!(matches!(decoded, ControlEvent::TransferProgress(p) if p.file_name == "a.txt"));

        let status_json = serde_json::to_value(ControlEvent::PeersUpdated { count: 3 }).unwrap();
        assert_eq!(status_json["type"], "peers_updated");
        assert_eq!(status_json["count"], 3);
    }

    #[tokio::test]
    async fn large_texts_stay_within_control_frames() {
        let tmp = tempfile::tempdir().unwrap();
        let sender = spawn_test_node("sender", true, tmp.path().join("sender")).await;
        let receiver = spawn_test_node("receiver", false, tmp.path().join("receiver")).await;
        let socket_path = tmp.path().join("control.sock");
        let _handle = start_control_server(receiver.clone(), socket_path.clone())
            .await
            .unwrap();
        let connect = async || ControlClient::connect(&socket_path).await.unwrap();
        let mut events = connect().await.subscribe_events().await.unwrap();
        let mut client = connect().await;

        // Control characters take six bytes each in JSON, so this is close to the limit.
        let text = "\u{1}".repeat(MAX_OFFER_BYTES / 6 - 1000);
        sender
            .send_text(receiver.listen_addr, "receiver".into(), text)
            .await
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(20), events.next_event())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(event, Some(ControlEvent::OfferReceived { .. })));
        assert_eq!(client.list_inbox().await.unwrap().len(), 1);
        client.list_history(None).await.unwrap();

        let err = client
            .send_text(sender.listen_addr, "sender".into(), "\u{1}".repeat(400_000))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("send it as a file"), "{err:#}");
        // Too large even for the request frame: the connection stays usable.
        let err = client
            .send_text(sender.listen_addr, "sender".into(), "a".repeat(9_000_000))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("send it as a file"), "{err:#}");
        assert_eq!(client.status().await.unwrap().pending_inbox, 1);
    }

    #[test]
    fn important_entries_get_a_place_in_a_full_frame() {
        let big = "a".repeat(MAX_CONTROL_LINE_BYTES / 2 - 2000);
        let items = vec![big.clone(), big.clone(), "wanted".to_string(), big.clone()];
        let kept = fit_frame(items.clone(), |item| item == "wanted").unwrap();
        assert_eq!(kept, json!([big, big, "wanted"]));

        let wanted_last = vec![big.clone(), big.clone(), format!("wanted {big}")];
        let kept = fit_frame(wanted_last.clone(), |item| item.starts_with("wanted")).unwrap();
        assert_eq!(kept, json!([wanted_last[0], wanted_last[2]]));
    }

    #[tokio::test]
    async fn an_event_too_large_for_a_frame_becomes_lagged() {
        let (client, server) = UnixStream::pair().unwrap();
        let (_, mut writer) = server.into_split();
        let event = ControlEvent::TransferCompleted {
            offer_id: Uuid::new_v4(),
            saved_paths: vec![PathBuf::from("a".repeat(MAX_CONTROL_LINE_BYTES))],
        };
        // Nothing reads the socket yet, so writing the whole event would block.
        tokio::time::timeout(
            Duration::from_secs(5),
            write_control_event(&mut writer, &event),
        )
        .await
        .unwrap()
        .unwrap();
        let mut line = String::new();
        read_capped_line(&mut BufReader::new(client), &mut line)
            .await
            .unwrap();
        let event = serde_json::from_str(&line).unwrap();
        assert!(matches!(event, ControlEvent::Lagged { skipped: 1 }));
    }
}
