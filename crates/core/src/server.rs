use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{ConnectInfo, Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use reqwest::Client;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio::net::TcpListener;
use tokio::sync::{RwLock, broadcast};
use tokio_util::io::ReaderStream;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::PROTOCOL_VERSION;
use crate::client::{PORT_HEADER, pull_offer_files};
use crate::config::AppConfig;
use crate::identity::{DeviceIdentity, TrustPolicy, TrustStore};
use crate::protocol::{
    DeviceInfo, DropEvent, GossipPeer, OfferPayload, OfferRequest, OfferResponse, OfferStatus,
    TransferProgress,
};

#[derive(Clone)]
pub struct OutgoingFile {
    pub path: PathBuf,
    pub size: u64,
    pub file_name: String,
}

#[derive(Clone)]
pub struct ServerState {
    pub identity: DeviceIdentity,
    pub listen_port: u16,
    pub tailscale_user_id: Arc<RwLock<Option<u64>>>,
    pub download_dir: PathBuf,
    pub auto_accept_default: bool,
    /// When set, `auto_accept` is read from this directory's `config.toml` for every offer
    /// and `auto_accept_default` is ignored.
    pub auto_accept_config_dir: Option<PathBuf>,
    pub trust_store: Arc<RwLock<TrustStore>>,
    pub outgoing_files: Arc<RwLock<HashMap<(Uuid, String), OutgoingFile>>>,
    /// Remaining file_ids per outgoing offer that have not been fully served yet.
    pub outgoing_remaining: Arc<RwLock<HashMap<Uuid, HashSet<String>>>>,
    /// Outgoing offers already marked completed, so the completed event fires at most once.
    pub completed_outgoing: Arc<RwLock<HashSet<Uuid>>>,
    /// Live incoming file pull tasks currently running.
    pub active_incoming_pulls: Arc<AtomicUsize>,
    /// Live outgoing HTTP file transfer streams currently open.
    pub active_outgoing_streams: Arc<AtomicUsize>,
    /// Unix epoch timestamp (ms) of the most recent outgoing transfer activity.
    pub last_outgoing_activity_ms: Arc<AtomicU64>,
    pub pending_incoming: Arc<RwLock<HashMap<Uuid, OfferRequest>>>,
    /// Peers this node knows about, served over `GET /v1/peers` for peer gossip.
    pub gossip_peers: Arc<RwLock<Vec<GossipPeer>>>,
    /// Taildrop endpoints that probed us (`GET /v1/info`), probed back on the next refresh.
    pub learned_peers: Arc<RwLock<HashSet<SocketAddr>>>,
    pub http_client: Client,
    pub events: broadcast::Sender<DropEvent>,
}

pub(crate) struct ActiveCounterGuard(Arc<AtomicUsize>);

impl ActiveCounterGuard {
    pub(crate) fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(counter))
    }
}

impl Drop for ActiveCounterGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl ServerState {
    /// Policy for an offer from `device_id`, re-read from disk so `taildrop trust` and
    /// `taildrop config` changes apply to a running node.
    async fn policy_for_sender(&self, device_id: &str) -> TrustPolicy {
        let known = {
            let mut store = self.trust_store.write().await;
            if let Err(err) = store.reload() {
                warn!("failed to reload trust store, keeping the current policies: {err:#}");
            }
            store.policy_for(device_id)
        };
        known.unwrap_or_else(|| {
            if self.auto_accept_unknown() {
                TrustPolicy::AutoAccept
            } else {
                TrustPolicy::Prompt
            }
        })
    }

    fn auto_accept_unknown(&self) -> bool {
        let Some(dir) = &self.auto_accept_config_dir else {
            return self.auto_accept_default;
        };
        // On first run a missing directory means defaults; here it means the settings went away.
        let config = std::fs::metadata(dir)
            .map_err(Into::into)
            .and_then(|_| AppConfig::load(dir));
        match config {
            Ok(config) => config.effective_auto_accept(),
            Err(err) => {
                warn!("failed to read config, asking before accepting: {err:#}");
                false
            }
        }
    }

    /// Stop serving an offer's files, once it failed, was rejected or fully arrived.
    pub(crate) async fn discard_outgoing(&self, offer_id: Uuid) {
        self.outgoing_files
            .write()
            .await
            .retain(|(id, _), _| *id != offer_id);
        self.outgoing_remaining.write().await.remove(&offer_id);
    }

    pub(crate) fn enter_outgoing_transfer(&self) -> ActiveCounterGuard {
        ActiveCounterGuard::enter(&self.active_outgoing_streams)
    }

    pub fn touch_outgoing_activity(&self) {
        self.last_outgoing_activity_ms
            .store(unix_now_ms(), Ordering::Release);
    }

    pub async fn mark_outgoing_completed(&self, offer_id: Uuid) {
        self.discard_outgoing(offer_id).await;
        let newly_inserted = self.completed_outgoing.write().await.insert(offer_id);
        if newly_inserted {
            let _ = self
                .events
                .send(DropEvent::OutgoingTransferCompleted { offer_id });
        }
    }

    async fn mark_outgoing_file_served(&self, offer_id: Uuid, file_id: &str) {
        self.touch_outgoing_activity();
        let became_empty = {
            let mut remaining = self.outgoing_remaining.write().await;
            match remaining.get_mut(&offer_id) {
                Some(files) => {
                    files.remove(file_id);
                    files.is_empty()
                }
                None => false,
            }
        };
        if became_empty {
            let state = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                state.mark_outgoing_completed(offer_id).await;
            });
        }
    }

    pub fn spawn_pull(&self, offer: OfferRequest) {
        let pull_guard = ActiveCounterGuard::enter(&self.active_incoming_pulls);
        let client = self.http_client.clone();
        let download_dir = self.download_dir.clone();
        let events = self.events.clone();
        tokio::spawn(async move {
            let _guard = pull_guard;
            match pull_offer_files(&client, &offer, &download_dir, &events).await {
                Ok(saved_paths) => {
                    let _ = events.send(DropEvent::TransferCompleted {
                        offer_id: offer.offer_id,
                        saved_paths,
                    });
                }
                Err(err) => {
                    error!(offer_id = %offer.offer_id, "file pull failed: {err:#}");
                    let _ = events.send(DropEvent::TransferFailed {
                        offer_id: offer.offer_id,
                        error: err.to_string(),
                    });
                }
            }
        });
    }
}

pub fn build_router(state: ServerState) -> Router {
    Router::new()
        .route("/v1/info", get(handle_info))
        .route("/v1/peers", get(handle_peers))
        .route("/v1/offer", post(handle_offer))
        .route(
            "/v1/transfers/{offer_id}/complete",
            post(handle_transfer_complete),
        )
        .route("/v1/transfers/{offer_id}/{file_id}", get(handle_transfer))
        .with_state(state)
}

pub async fn start_server(
    bind_addr: SocketAddr,
    mut state: ServerState,
) -> anyhow::Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;
    state.listen_port = local_addr.port();
    let app = build_router(state);

    let handle = tokio::spawn(async move {
        info!(%local_addr, "taildrop P2P server listening");
        let service = app.into_make_service_with_connect_info::<SocketAddr>();
        if let Err(err) = axum::serve(listener, service).await {
            error!("taildrop HTTP server exited with error: {err}");
        }
    });
    Ok((local_addr, handle))
}

/// Most callers remembered between refreshes.
const MAX_LEARNED_PEERS: usize = 256;

async fn handle_info(
    State(state): State<ServerState>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Json<DeviceInfo> {
    // Older peers don't announce a port; Taildrop listens on the same one everywhere.
    let caller_port = headers
        .get(PORT_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(state.listen_port);
    if caller_port != 0 {
        let mut learned = state.learned_peers.write().await;
        if learned.len() < MAX_LEARNED_PEERS {
            learned.insert(SocketAddr::new(remote.ip(), caller_port));
        }
    }
    let ts_user = *state.tailscale_user_id.read().await;
    Json(DeviceInfo {
        device_id: state.identity.device_id.clone(),
        name: state.identity.name.clone(),
        os: state.identity.os.clone(),
        public_key_b64: state.identity.public_key_b64(),
        protocol_version: PROTOCOL_VERSION.to_string(),
        port: state.listen_port,
        tailscale_user_id: ts_user,
    })
}

async fn handle_offer(
    State(state): State<ServerState>,
    Json(offer): Json<OfferRequest>,
) -> Response {
    if let Err(err) = offer.check_size() {
        warn!("rejected oversized offer: {err}");
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(OfferResponse {
                offer_id: offer.offer_id,
                status: OfferStatus::Rejected,
                message: Some(err.to_string()),
            }),
        )
            .into_response();
    }

    if let Err(err) = offer.verify() {
        warn!("rejected invalid offer signature: {err}");
        return (
            StatusCode::UNAUTHORIZED,
            Json(OfferResponse {
                offer_id: offer.offer_id,
                status: OfferStatus::Rejected,
                message: Some(format!("invalid signature: {err}")),
            }),
        )
            .into_response();
    }

    match state.policy_for_sender(&offer.sender_device_id).await {
        TrustPolicy::Block => (
            StatusCode::FORBIDDEN,
            Json(OfferResponse {
                offer_id: offer.offer_id,
                status: OfferStatus::Rejected,
                message: Some("sender is blocked".into()),
            }),
        )
            .into_response(),
        TrustPolicy::AutoAccept => {
            let _ = state
                .events
                .send(DropEvent::OfferAutoAccepted(offer.clone()));
            if matches!(offer.payload, OfferPayload::Files { .. }) {
                state.spawn_pull(offer.clone());
            }
            (
                StatusCode::OK,
                Json(OfferResponse {
                    offer_id: offer.offer_id,
                    status: OfferStatus::Accepted,
                    message: None,
                }),
            )
                .into_response()
        }
        TrustPolicy::Prompt => {
            state
                .pending_incoming
                .write()
                .await
                .insert(offer.offer_id, offer.clone());
            let _ = state.events.send(DropEvent::OfferReceived(offer.clone()));
            (
                StatusCode::ACCEPTED,
                Json(OfferResponse {
                    offer_id: offer.offer_id,
                    status: OfferStatus::Pending,
                    message: Some("waiting for user approval".into()),
                }),
            )
                .into_response()
        }
    }
}

async fn handle_transfer_complete(
    State(state): State<ServerState>,
    AxumPath(offer_id): AxumPath<Uuid>,
) -> StatusCode {
    state.mark_outgoing_completed(offer_id).await;
    StatusCode::NO_CONTENT
}

async fn handle_transfer(
    State(state): State<ServerState>,
    AxumPath((offer_id, file_id)): AxumPath<(Uuid, String)>,
    headers: HeaderMap,
) -> Response {
    let entry = {
        let map = state.outgoing_files.read().await;
        map.get(&(offer_id, file_id.clone())).cloned()
    };
    let Some(entry) = entry else {
        return (StatusCode::NOT_FOUND, "transfer not found").into_response();
    };
    state.touch_outgoing_activity();

    let mut file = match File::open(&entry.path).await {
        Ok(f) => f,
        Err(err) => {
            error!(
                "failed to open outgoing file {}: {err}",
                entry.path.display()
            );
            return (StatusCode::INTERNAL_SERVER_ERROR, "failed to open file").into_response();
        }
    };

    let total = entry.size;
    if file.metadata().await.is_ok_and(|meta| meta.len() != total) {
        return (StatusCode::CONFLICT, "file changed since it was offered").into_response();
    }
    let range_header = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| parse_byte_range(s, total));

    let (start, len, status, content_range) = match range_header {
        Some((start, end)) => {
            if start >= total || start > end {
                return (
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [(header::CONTENT_RANGE, format!("bytes */{total}"))],
                )
                    .into_response();
            }
            if file.seek(SeekFrom::Start(start)).await.is_err() {
                return (StatusCode::INTERNAL_SERVER_ERROR, "seek failed").into_response();
            }
            let len = end - start + 1;
            (
                start,
                len,
                StatusCode::PARTIAL_CONTENT,
                Some(format!("bytes {start}-{end}/{total}")),
            )
        }
        None => (0, total, StatusCode::OK, None),
    };

    if total == 0 {
        let _ = state
            .events
            .send(DropEvent::OutgoingTransferProgress(TransferProgress {
                offer_id,
                file_name: entry.file_name.clone(),
                transferred_bytes: 0,
                total_bytes: 0,
            }));
        state.mark_outgoing_file_served(offer_id, &file_id).await;
    }

    let stream_guard = ActiveCounterGuard::enter(&state.active_outgoing_streams);
    let stream_state = state.clone();
    let stream_file_id = file_id;
    let stream_file_name = entry.file_name;
    let tracked = futures_util::stream::unfold(
        (
            ReaderStream::new(file.take(len)),
            start,
            0u64,
            total == 0,
            stream_guard,
        ),
        move |(mut reader, mut served, mut last_emitted, finished, stream_guard)| {
            let state = stream_state.clone();
            let file_id = stream_file_id.clone();
            let file_name = stream_file_name.clone();
            async move {
                if finished {
                    drop(stream_guard);
                    return None;
                }
                match reader.next().await {
                    Some(Ok(chunk)) => {
                        state.touch_outgoing_activity();
                        served += chunk.len() as u64;
                        if served >= total || served.saturating_sub(last_emitted) >= 64 * 1024 {
                            last_emitted = served;
                            let _ = state.events.send(DropEvent::OutgoingTransferProgress(
                                TransferProgress {
                                    offer_id,
                                    file_name: file_name.clone(),
                                    transferred_bytes: served,
                                    total_bytes: total,
                                },
                            ));
                        }
                        let done = served >= total;
                        if done {
                            state.mark_outgoing_file_served(offer_id, &file_id).await;
                        }
                        Some((
                            Ok(chunk),
                            (reader, served, last_emitted, done, stream_guard),
                        ))
                    }
                    Some(Err(err)) => {
                        Some((Err(err), (reader, served, last_emitted, true, stream_guard)))
                    }
                    None => {
                        drop(stream_guard);
                        None
                    }
                }
            }
        },
    );

    let mut builder = Response::builder()
        .status(status)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, len.to_string())
        .header(header::CONTENT_TYPE, "application/octet-stream");
    if let Some(content_range) = content_range {
        builder = builder.header(header::CONTENT_RANGE, content_range);
    }
    builder.body(Body::from_stream(tracked)).unwrap()
}

async fn handle_peers(State(state): State<ServerState>) -> Json<Vec<GossipPeer>> {
    let list = state.gossip_peers.read().await.clone();
    Json(list)
}

pub(crate) fn parse_byte_range(header_val: &str, total: u64) -> Option<(u64, u64)> {
    let rest = header_val.strip_prefix("bytes=")?;
    let first = rest.split(',').next()?.trim();
    let (start_s, end_s) = first.split_once('-')?;
    let start: u64 = start_s.parse().ok()?;
    let end: u64 = if end_s.is_empty() {
        total.saturating_sub(1)
    } else {
        end_s.parse::<u64>().ok()?.min(total.saturating_sub(1))
    };
    Some((start, end))
}
