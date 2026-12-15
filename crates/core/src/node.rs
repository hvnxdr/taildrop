use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use futures_util::future::join_all;
use tokio::fs;
use tokio::sync::{RwLock, broadcast};
use tracing::warn;
use uuid::Uuid;

use crate::DEFAULT_PORT;
use crate::client::{build_http_client, hash_file, probe_peer, send_offer};
use crate::identity::{
    DeviceIdentity, TrustStore, default_config_dir, default_download_dir,
};
use crate::protocol::{
    DropEvent, FileMeta, OfferPayload, OfferRequest, OfferResponse, OfferStatus, PeerStatus,
};
use crate::server::{OutgoingFile, ServerState, start_server};
use crate::tailscale::{TailscaleStatus, discover_status};

#[derive(Clone, Debug)]
pub struct NodeConfig {
    pub bind_addr: Option<SocketAddr>,
    pub port: u16,
    pub config_dir: PathBuf,
    pub download_dir: PathBuf,
    pub device_name: Option<String>,
    pub auto_accept_default: bool,
    pub ephemeral_identity: bool,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            bind_addr: None,
            port: DEFAULT_PORT,
            config_dir: default_config_dir(),
            download_dir: default_download_dir(),
            device_name: None,
            auto_accept_default: true,
            ephemeral_identity: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropDirection {
    Incoming,
    Outgoing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DropStatus {
    PendingApproval,
    Transferring { transferred: u64, total: u64 },
    Completed,
    Rejected,
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct DropRecord {
    pub offer_id: Uuid,
    pub direction: DropDirection,
    pub peer_name: String,
    pub payload: OfferPayload,
    pub status: DropStatus,
    pub saved_paths: Vec<PathBuf>,
    pub timestamp_unix: u64,
}

#[derive(Clone)]
pub struct TaildropNode {
    pub identity: DeviceIdentity,
    pub listen_addr: SocketAddr,
    pub download_dir: PathBuf,
    server_state: ServerState,
    peers: Arc<RwLock<Vec<PeerStatus>>>,
    records: Arc<RwLock<Vec<DropRecord>>>,
    tailscale_status: Arc<RwLock<Option<TailscaleStatus>>>,
}

impl TaildropNode {
    pub async fn start(config: NodeConfig) -> Result<Self> {
        let identity = if config.ephemeral_identity {
            DeviceIdentity::ephemeral(
                config
                    .device_name
                    .unwrap_or_else(crate::identity::default_device_name),
            )
        } else {
            DeviceIdentity::load_or_create(&config.config_dir, config.device_name)?
        };

        let trust_store = if config.ephemeral_identity {
            TrustStore::in_memory()
        } else {
            TrustStore::load_or_create(&config.config_dir)?
        };

        let ts_status = discover_status().await.ok();
        let ts_user_id = ts_status.as_ref().and_then(|s| s.self_user_id());

        let bind_addr = config.bind_addr.unwrap_or_else(|| {
            if let Some(ip) = ts_status.as_ref().and_then(|s| s.self_ipv4()) {
                SocketAddr::new(IpAddr::V4(ip), config.port)
            } else {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), config.port)
            }
        });

        let (events, _) = broadcast::channel(256);
        let http_client = build_http_client();

        let server_state = ServerState {
            identity: identity.clone(),
            listen_port: bind_addr.port(),
            tailscale_user_id: Arc::new(RwLock::new(ts_user_id)),
            download_dir: config.download_dir.clone(),
            auto_accept_default: config.auto_accept_default,
            trust_store: Arc::new(RwLock::new(trust_store)),
            outgoing_files: Arc::new(RwLock::new(HashMap::new())),
            pending_incoming: Arc::new(RwLock::new(HashMap::new())),
            pending_outgoing: Arc::new(RwLock::new(Vec::new())),
            http_client,
            events: events.clone(),
        };

        let (listen_addr, _handle) = start_server(bind_addr, server_state.clone()).await?;
        let mut server_state = server_state;
        server_state.listen_port = listen_addr.port();

        let records = Arc::new(RwLock::new(Vec::new()));
        let records_bg = records.clone();
        let mut rx = events.subscribe();
        tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                let mut list = records_bg.write().await;
                match ev {
                    DropEvent::OfferReceived(offer) => {
                        list.insert(
                            0,
                            DropRecord {
                                offer_id: offer.offer_id,
                                direction: DropDirection::Incoming,
                                peer_name: offer.sender_name,
                                payload: offer.payload,
                                status: DropStatus::PendingApproval,
                                saved_paths: Vec::new(),
                                timestamp_unix: offer.timestamp_unix,
                            },
                        );
                    }
                    DropEvent::OfferAutoAccepted(offer) => {
                        let status = match &offer.payload {
                            OfferPayload::Files { files } => {
                                let total = files.iter().map(|f| f.size).sum();
                                DropStatus::Transferring {
                                    transferred: 0,
                                    total,
                                }
                            }
                            _ => DropStatus::Completed,
                        };
                        list.insert(
                            0,
                            DropRecord {
                                offer_id: offer.offer_id,
                                direction: DropDirection::Incoming,
                                peer_name: offer.sender_name,
                                payload: offer.payload,
                                status,
                                saved_paths: Vec::new(),
                                timestamp_unix: offer.timestamp_unix,
                            },
                        );
                    }
                    DropEvent::OfferStatusChanged { offer_id, status } => {
                        if let Some(rec) = list.iter_mut().find(|r| r.offer_id == offer_id) {
                            rec.status = match status {
                                OfferStatus::Accepted => match &rec.payload {
                                    OfferPayload::Files { files } => DropStatus::Transferring {
                                        transferred: 0,
                                        total: files.iter().map(|f| f.size).sum(),
                                    },
                                    _ => DropStatus::Completed,
                                },
                                OfferStatus::Pending => DropStatus::PendingApproval,
                                OfferStatus::Rejected => DropStatus::Rejected,
                            };
                        }
                    }
                    DropEvent::TransferProgress(p) => {
                        if let Some(rec) = list.iter_mut().find(|r| r.offer_id == p.offer_id) {
                            rec.status = DropStatus::Transferring {
                                transferred: p.transferred_bytes,
                                total: p.total_bytes,
                            };
                        }
                    }
                    DropEvent::TransferCompleted {
                        offer_id,
                        saved_paths,
                    } => {
                        if let Some(rec) = list.iter_mut().find(|r| r.offer_id == offer_id) {
                            rec.status = DropStatus::Completed;
                            rec.saved_paths = saved_paths;
                        }
                    }
                    DropEvent::TransferFailed { offer_id, error } => {
                        if let Some(rec) = list.iter_mut().find(|r| r.offer_id == offer_id) {
                            rec.status = DropStatus::Failed(error);
                        }
                    }
                    DropEvent::PeersUpdated(_) => {}
                }
            }
        });

        Ok(Self {
            identity,
            listen_addr,
            download_dir: config.download_dir,
            server_state,
            peers: Arc::new(RwLock::new(Vec::new())),
            records,
            tailscale_status: Arc::new(RwLock::new(ts_status)),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DropEvent> {
        self.server_state.events.subscribe()
    }

    pub async fn peers(&self) -> Vec<PeerStatus> {
        self.peers.read().await.clone()
    }

    pub async fn records(&self) -> Vec<DropRecord> {
        self.records.read().await.clone()
    }

    pub async fn tailscale_ip(&self) -> Option<Ipv4Addr> {
        self.tailscale_status
            .read()
            .await
            .as_ref()
            .and_then(|s| s.self_ipv4())
    }

    pub fn sender_base_url(&self) -> String {
        format!("http://{}", self.listen_addr)
    }

    /// Refresh Tailscale peers and concurrently probe online peers for the Taildrop service.
    pub async fn refresh_peers(&self, port: u16) -> Result<Vec<PeerStatus>> {
        let status = discover_status().await?;
        let self_uid = status.self_user_id();
        *self.server_state.tailscale_user_id.write().await = self_uid;
        *self.tailscale_status.write().await = Some(status.clone());

        let client = self.server_state.http_client.clone();
        let probes = status.peers.into_iter().filter_map(|p| {
            let ip = p.ipv4?;
            let addr = SocketAddr::new(IpAddr::V4(ip), port);
            let same_user = self_uid.is_some() && p.user_id == self_uid;
            let client = client.clone();
            Some(async move {
                let device_info = if p.online {
                    probe_peer(&client, addr).await
                } else {
                    None
                };
                PeerStatus {
                    name: device_info
                        .as_ref()
                        .map(|d| d.name.clone())
                        .unwrap_or_else(|| p.host_name.clone()),
                    dns_name: p.dns_name,
                    os: p.os,
                    addr,
                    online: p.online,
                    app_ready: device_info.is_some(),
                    same_user,
                    device_info,
                }
            })
        });

        let mut results = join_all(probes).await;
        results.sort_by(|a, b| {
            b.app_ready
                .cmp(&a.app_ready)
                .then_with(|| b.online.cmp(&a.online))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });

        *self.peers.write().await = results.clone();
        let _ = self
            .server_state
            .events
            .send(DropEvent::PeersUpdated(results.clone()));
        Ok(results)
    }

    pub async fn send_link(
        &self,
        peer_addr: SocketAddr,
        peer_name: String,
        url: String,
        title: Option<String>,
    ) -> Result<OfferResponse> {
        let payload = OfferPayload::Link { url, title };
        self.send_payload(peer_addr, peer_name, payload).await
    }

    pub async fn send_text(
        &self,
        peer_addr: SocketAddr,
        peer_name: String,
        text: String,
    ) -> Result<OfferResponse> {
        let payload = OfferPayload::Text { text };
        self.send_payload(peer_addr, peer_name, payload).await
    }

    pub async fn send_files(
        &self,
        peer_addr: SocketAddr,
        peer_name: String,
        paths: Vec<PathBuf>,
    ) -> Result<OfferResponse> {
        if paths.is_empty() {
            return Err(anyhow!("no files provided"));
        }
        let mut metas = Vec::with_capacity(paths.len());
        let mut prepared = Vec::with_capacity(paths.len());

        for path in paths {
            let meta = fs::metadata(&path)
                .await
                .with_context(|| format!("cannot read file {}", path.display()))?;
            if !meta.is_file() {
                return Err(anyhow!("{} is not a regular file", path.display()));
            }
            let file_id = Uuid::new_v4().to_string();
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file")
                .to_string();
            let sha256 = hash_file(&path).await.ok();
            metas.push(FileMeta {
                id: file_id.clone(),
                name,
                size: meta.len(),
                sha256,
            });
            prepared.push((
                file_id,
                OutgoingFile {
                    path,
                    size: meta.len(),
                },
            ));
        }

        let payload = OfferPayload::Files { files: metas };
        let offer = OfferRequest::new_signed(&self.identity, self.sender_base_url(), payload)?;
        {
            let mut map = self.server_state.outgoing_files.write().await;
            for (fid, entry) in prepared {
                map.insert((offer.offer_id, fid), entry);
            }
        }

        self.dispatch_offer(peer_addr, peer_name, offer).await
    }

    async fn send_payload(
        &self,
        peer_addr: SocketAddr,
        peer_name: String,
        payload: OfferPayload,
    ) -> Result<OfferResponse> {
        let offer = OfferRequest::new_signed(&self.identity, self.sender_base_url(), payload)?;
        self.dispatch_offer(peer_addr, peer_name, offer).await
    }

    async fn dispatch_offer(
        &self,
        peer_addr: SocketAddr,
        peer_name: String,
        offer: OfferRequest,
    ) -> Result<OfferResponse> {
        let resp = send_offer(&self.server_state.http_client, peer_addr, &offer).await;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        match resp {
            Ok(ok) => {
                let status = match ok.status {
                    OfferStatus::Accepted => DropStatus::Completed,
                    OfferStatus::Pending => DropStatus::PendingApproval,
                    OfferStatus::Rejected => DropStatus::Rejected,
                };
                self.records.write().await.insert(
                    0,
                    DropRecord {
                        offer_id: offer.offer_id,
                        direction: DropDirection::Outgoing,
                        peer_name,
                        payload: offer.payload,
                        status,
                        saved_paths: Vec::new(),
                        timestamp_unix: now,
                    },
                );
                Ok(ok)
            }
            Err(err) => {
                warn!(%peer_addr, "offer send failed, queueing locally: {err}");
                self.server_state
                    .pending_outgoing
                    .write()
                    .await
                    .push(offer.clone());
                self.records.write().await.insert(
                    0,
                    DropRecord {
                        offer_id: offer.offer_id,
                        direction: DropDirection::Outgoing,
                        peer_name,
                        payload: offer.payload,
                        status: DropStatus::Failed(err.to_string()),
                        saved_paths: Vec::new(),
                        timestamp_unix: now,
                    },
                );
                Err(err)
            }
        }
    }

    pub async fn accept_offer(&self, offer_id: Uuid) -> Result<()> {
        let offer = self
            .server_state
            .pending_incoming
            .write()
            .await
            .remove(&offer_id)
            .ok_or_else(|| anyhow!("offer {offer_id} not found or already handled"))?;

        let _ = self
            .server_state
            .events
            .send(DropEvent::OfferStatusChanged {
                offer_id,
                status: OfferStatus::Accepted,
            });

        if matches!(offer.payload, OfferPayload::Files { .. }) {
            self.server_state.spawn_pull(offer);
        }
        Ok(())
    }

    pub async fn reject_offer(&self, offer_id: Uuid) -> Result<()> {
        self.server_state
            .pending_incoming
            .write()
            .await
            .remove(&offer_id)
            .ok_or_else(|| anyhow!("offer {offer_id} not found or already handled"))?;

        let _ = self
            .server_state
            .events
            .send(DropEvent::OfferStatusChanged {
                offer_id,
                status: OfferStatus::Rejected,
            });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn spawn_test_node(name: &str, auto_accept: bool, dir: PathBuf) -> TaildropNode {
        TaildropNode::start(NodeConfig {
            bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            port: 0,
            config_dir: dir.join("config"),
            download_dir: dir.join("downloads"),
            device_name: Some(name.into()),
            auto_accept_default: auto_accept,
            ephemeral_identity: true,
        })
        .await
        .expect("start test node")
    }

    #[tokio::test]
    async fn p2p_link_and_file_transfer_end_to_end() {
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();

        let node_a = spawn_test_node("alpha", true, tmp_a.path().to_path_buf()).await;
        let node_b = spawn_test_node("beta", true, tmp_b.path().to_path_buf()).await;

        let mut rx_b = node_b.subscribe();

        // 1. Send a link
        let resp = node_a
            .send_link(
                node_b.listen_addr,
                "beta".into(),
                "https://tailscale.com".into(),
                Some("Tailscale".into()),
            )
            .await
            .unwrap();
        assert_eq!(resp.status, OfferStatus::Accepted);

        let ev = tokio::time::timeout(Duration::from_secs(2), rx_b.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            ev,
            DropEvent::OfferAutoAccepted(OfferRequest {
                payload: OfferPayload::Link { ref url, .. },
                ..
            }) if url == "https://tailscale.com"
        ));

        // 2. Send a file (256 KiB payload)
        let src_file = tmp_a.path().join("hello-taildrop.bin");
        let payload_bytes: Vec<u8> = (0..262_144u32).map(|i| (i % 251) as u8).collect();
        fs::write(&src_file, &payload_bytes).await.unwrap();

        let resp = node_a
            .send_files(node_b.listen_addr, "beta".into(), vec![src_file])
            .await
            .unwrap();
        assert_eq!(resp.status, OfferStatus::Accepted);

        // Wait for TransferCompleted on node_b
        let saved_paths = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(DropEvent::TransferCompleted { saved_paths, .. }) = rx_b.recv().await {
                    return saved_paths;
                }
            }
        })
        .await
        .expect("transfer should complete");

        assert_eq!(saved_paths.len(), 1);
        let downloaded = fs::read(&saved_paths[0]).await.unwrap();
        assert_eq!(downloaded, payload_bytes);
    }

    #[tokio::test]
    async fn prompt_mode_waits_for_explicit_accept() {
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();

        let node_a = spawn_test_node("alpha", true, tmp_a.path().to_path_buf()).await;
        let node_b = spawn_test_node("beta", false, tmp_b.path().to_path_buf()).await;
        let mut rx_b = node_b.subscribe();

        let src_file = tmp_a.path().join("secret.txt");
        fs::write(&src_file, b"top secret p2p payload").await.unwrap();

        let resp = node_a
            .send_files(node_b.listen_addr, "beta".into(), vec![src_file])
            .await
            .unwrap();
        assert_eq!(resp.status, OfferStatus::Pending);

        // Accept on B and wait for download
        node_b.accept_offer(resp.offer_id).await.unwrap();
        let saved = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(DropEvent::TransferCompleted { saved_paths, .. }) = rx_b.recv().await {
                    return saved_paths;
                }
            }
        })
        .await
        .expect("accepted transfer should complete");

        assert_eq!(fs::read(&saved[0]).await.unwrap(), b"top secret p2p payload");
    }
}
