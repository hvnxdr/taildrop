use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use futures_util::future::join_all;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::sync::{RwLock, broadcast};
use tracing::warn;
use uuid::Uuid;

use crate::DEFAULT_PORT;
use crate::client::{
    build_http_client, build_http_client_for_port, fetch_peer_gossip, hash_file, probe_peer,
    send_offer,
};
use crate::identity::{DeviceIdentity, TrustStore, default_config_dir, default_download_dir};
use crate::known_peers::KnownPeersStore;
use crate::protocol::{
    DeviceInfo, DropEvent, FileMeta, GossipPeer, OfferPayload, OfferRequest, OfferResponse,
    OfferStatus, PeerStatus,
};
use crate::saved_peers::{SavedPeer, SavedPeersStore};
use crate::server::{OutgoingFile, ServerState, start_server, unix_now_ms};
use crate::tailscale::{TailscaleStatus, detect_tailscale_ipv4, discover_status};

#[derive(Clone, Debug)]
pub struct NodeConfig {
    pub bind_addr: Option<SocketAddr>,
    pub port: u16,
    pub config_dir: PathBuf,
    pub download_dir: PathBuf,
    pub device_name: Option<String>,
    pub auto_accept_default: bool,
    /// Take `auto_accept` from `config.toml` in `config_dir` for every offer instead of
    /// `auto_accept_default`, so changes apply without a restart.
    pub auto_accept_from_config: bool,
    pub ephemeral_identity: bool,
    /// Ask Tailscale (LocalAPI or CLI) for the tailnet's devices. Never available on Android;
    /// when off or unavailable, peers come from saved, learned, gossiped and cached devices.
    pub tailscale_discovery: bool,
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
            auto_accept_from_config: false,
            ephemeral_identity: false,
            tailscale_discovery: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropDirection {
    Incoming,
    Outgoing,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropStatus {
    PendingApproval,
    Transferring { transferred: u64, total: u64 },
    Completed,
    Rejected,
    Failed(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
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
    saved_peers: Arc<RwLock<SavedPeersStore>>,
    known_peers: Arc<RwLock<KnownPeersStore>>,
    tailscale_discovery: bool,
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

        let saved_peers = if config.ephemeral_identity {
            SavedPeersStore::in_memory()
        } else {
            match SavedPeersStore::load_or_create(&config.config_dir) {
                Ok(store) => store,
                Err(err) => {
                    warn!("failed to load saved peers, using in-memory store: {err:#}");
                    SavedPeersStore::in_memory()
                }
            }
        };

        let known_peers = if config.ephemeral_identity {
            KnownPeersStore::in_memory()
        } else {
            match KnownPeersStore::load_or_create(&config.config_dir) {
                Ok(store) => store,
                Err(err) => {
                    warn!("failed to load known peers, using in-memory store: {err:#}");
                    KnownPeersStore::in_memory()
                }
            }
        };

        let tailscale_discovery = config.tailscale_discovery && !cfg!(target_os = "android");
        let ts_status = if tailscale_discovery {
            discover_status().await.ok()
        } else {
            None
        };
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
            auto_accept_config_dir: config
                .auto_accept_from_config
                .then(|| config.config_dir.clone()),
            trust_store: Arc::new(RwLock::new(trust_store)),
            outgoing_files: Arc::new(RwLock::new(HashMap::new())),
            outgoing_remaining: Arc::new(RwLock::new(HashMap::new())),
            completed_outgoing: Arc::new(RwLock::new(HashSet::new())),
            active_incoming_pulls: Arc::new(AtomicUsize::new(0)),
            active_outgoing_streams: Arc::new(AtomicUsize::new(0)),
            last_outgoing_activity_ms: Arc::new(AtomicU64::new(0)),
            pending_incoming: Arc::new(RwLock::new(HashMap::new())),
            gossip_peers: Arc::new(RwLock::new(Vec::new())),
            learned_peers: Arc::new(RwLock::new(HashSet::new())),
            http_client,
            events: events.clone(),
        };

        let (listen_addr, _handle) = start_server(bind_addr, server_state.clone()).await?;
        let mut server_state = server_state;
        server_state.listen_port = listen_addr.port();
        // Peers we probe learn our port from this client's header and can probe back.
        server_state.http_client = build_http_client_for_port(listen_addr.port());

        // Seed the gossip list with our own Tailscale identity when available.
        if let Some(self_peer) = ts_status
            .as_ref()
            .and_then(|status| status.self_peer.as_ref())
            && let Some(ip) = self_peer.ipv4
        {
            let self_gossip = GossipPeer {
                name: identity.name.clone(),
                dns_name: self_peer.dns_name.clone(),
                os: if self_peer.os.is_empty() {
                    identity.os.clone()
                } else {
                    self_peer.os.clone()
                },
                addr: SocketAddr::new(IpAddr::V4(ip), listen_addr.port()),
                online: true,
            };
            *server_state.gossip_peers.write().await = vec![self_gossip];
        }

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
                    DropEvent::OutgoingTransferProgress(p) => {
                        if let Some(rec) = list.iter_mut().find(|r| {
                            r.offer_id == p.offer_id && r.direction == DropDirection::Outgoing
                        }) {
                            rec.status = DropStatus::Transferring {
                                transferred: p.transferred_bytes,
                                total: p.total_bytes,
                            };
                        }
                    }
                    DropEvent::OutgoingTransferCompleted { offer_id } => {
                        if let Some(rec) = list.iter_mut().find(|r| {
                            r.offer_id == offer_id && r.direction == DropDirection::Outgoing
                        }) {
                            rec.status = DropStatus::Completed;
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
            saved_peers: Arc::new(RwLock::new(saved_peers)),
            known_peers: Arc::new(RwLock::new(known_peers)),
            tailscale_discovery,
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

    pub async fn pending_incoming(&self) -> Vec<OfferRequest> {
        let mut offers: Vec<OfferRequest> = self
            .server_state
            .pending_incoming
            .read()
            .await
            .values()
            .cloned()
            .collect();
        offers.sort_by(|a, b| {
            b.timestamp_unix
                .cmp(&a.timestamp_unix)
                .then_with(|| a.offer_id.cmp(&b.offer_id))
        });
        offers
    }

    /// Count of live transfers currently in flight on this node:
    /// - active incoming file pulls
    /// - active outgoing file preparations/dispatches and HTTP file streams
    /// - inter-file gap (within 60 s of the last outgoing file activity while files remain in
    ///   `outgoing_remaining`, covering receiver SHA-256 hashing of multi-GB files between files
    ///   and initial pull startup right after an offer is accepted)
    /// - recent outgoing file offers awaiting receiver approval (within 5 minutes), since
    ///   restarting clears the sender's in-memory file mappings.
    pub async fn active_transfers_count(&self) -> usize {
        const INTER_FILE_GAP_MS: u64 = 60_000;
        const OUTGOING_PENDING_FILE_WINDOW_SECS: u64 = 300;

        let incoming = self
            .server_state
            .active_incoming_pulls
            .load(Ordering::Acquire);
        let outgoing_streams = self
            .server_state
            .active_outgoing_streams
            .load(Ordering::Acquire);
        let in_inter_file_gap = if outgoing_streams == 0
            && !self.server_state.outgoing_remaining.read().await.is_empty()
        {
            let last_ms = self
                .server_state
                .last_outgoing_activity_ms
                .load(Ordering::Acquire);
            last_ms > 0 && unix_now_ms().saturating_sub(last_ms) <= INTER_FILE_GAP_MS
        } else {
            false
        };
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let pending_outgoing_files = {
            let remaining = self.server_state.outgoing_remaining.read().await;
            let records = self.records.read().await;
            records
                .iter()
                .filter(|r| {
                    r.direction == DropDirection::Outgoing
                        && matches!(r.status, DropStatus::PendingApproval)
                        && matches!(r.payload, OfferPayload::Files { .. })
                        && remaining.contains_key(&r.offer_id)
                        && now_secs.saturating_sub(r.timestamp_unix)
                            <= OUTGOING_PENDING_FILE_WINDOW_SECS
                })
                .count()
        };
        incoming + outgoing_streams + usize::from(in_inter_file_gap) + pending_outgoing_files
    }

    pub async fn tailscale_ip(&self) -> Option<Ipv4Addr> {
        self.tailscale_status
            .read()
            .await
            .as_ref()
            .and_then(|s| s.self_ipv4())
            .or_else(detect_tailscale_ipv4)
    }

    pub fn sender_base_url(&self) -> String {
        format!("http://{}", self.listen_addr)
    }

    /// Base URL advertised to `peer_addr` in outgoing offers.
    ///
    /// When listening on an unspecified address (`0.0.0.0` / `::`, e.g. on Android),
    /// this resolves the concrete local source IP used to reach `peer_addr` so the
    /// receiver can call back to us.
    pub async fn sender_base_url_for(&self, peer_addr: SocketAddr) -> String {
        let ip = self.resolve_sender_ip(peer_addr).await;
        format!("http://{}", SocketAddr::new(ip, self.listen_addr.port()))
    }

    async fn resolve_sender_ip(&self, peer_addr: SocketAddr) -> IpAddr {
        let listen_ip = self.listen_addr.ip();
        if !listen_ip.is_unspecified() {
            return listen_ip;
        }
        if let Some(ip) = local_ip_for_peer(peer_addr)
            && !ip.is_unspecified()
        {
            return ip;
        }
        if let Some(ip) = self
            .tailscale_status
            .read()
            .await
            .as_ref()
            .and_then(|status| status.self_ipv4())
        {
            return IpAddr::V4(ip);
        }
        if peer_addr.is_ipv4() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        }
    }

    pub async fn manual_peers(&self) -> Vec<SavedPeer> {
        self.saved_peers.read().await.list()
    }

    /// Persist a manually paired peer (`ip[:port]`, `hostname[:port]`), probe it, and
    /// pull its peer gossip list.
    pub async fn add_manual_peer(&self, target: &str) -> Result<PeerStatus> {
        let addr = resolve_peer_target(target, DEFAULT_PORT).await?;
        let label = Some(target.trim().to_string()).filter(|s| !s.is_empty());
        {
            let mut store = self.saved_peers.write().await;
            store.add(addr, label.clone())?;
        }

        let client = self.server_state.http_client.clone();
        let device_info = probe_peer(&client, addr).await;
        let gossip = if device_info.is_some() {
            fetch_peer_gossip(&client, addr).await
        } else {
            None
        };

        let saved = SavedPeer { addr, label };
        let target_status = manual_peer_status(&saved, device_info);
        let mut peers = self.peers.read().await.clone();
        merge_manual_result(&mut peers, target_status.clone());

        if let Some(list) = gossip {
            let mut seen: HashSet<SocketAddr> = peers.iter().map(|p| p.addr).collect();
            seen.insert(self.listen_addr);
            let gossip_peers: Vec<GossipPeer> = list
                .into_iter()
                .filter(|gp| {
                    gp.addr.port() != 0 && !gp.addr.ip().is_unspecified() && seen.insert(gp.addr)
                })
                .collect();
            let self_device_id = self.identity.device_id.clone();
            let probes = gossip_peers.into_iter().map(|gp| {
                let client = client.clone();
                let self_device_id = self_device_id.clone();
                async move { probe_gossip_peer(&client, gp, &self_device_id).await }
            });
            for peer in join_all(probes).await.into_iter().flatten() {
                merge_peer(&mut peers, peer);
            }
        }

        sort_peers(&mut peers);
        *self.peers.write().await = peers.clone();
        self.refresh_gossip_list(&peers).await;
        let _ = self
            .server_state
            .events
            .send(DropEvent::PeersUpdated(peers));
        Ok(target_status)
    }

    /// Remove a manually paired peer from `saved_peers.json` and the peer list.
    pub async fn remove_manual_peer(&self, addr: SocketAddr) -> Result<()> {
        let removed = {
            let mut store = self.saved_peers.write().await;
            store.remove(addr)?
        };
        if removed {
            let mut peers = self.peers.read().await.clone();
            let before = peers.len();
            peers.retain(|p| p.addr != addr);
            if peers.len() != before {
                *self.peers.write().await = peers.clone();
                self.refresh_gossip_list(&peers).await;
                let _ = self
                    .server_state
                    .events
                    .send(DropEvent::PeersUpdated(peers));
            }
        }
        Ok(())
    }

    /// Refresh known peers: Tailscale discovery when available, plus saved manual
    /// peers and their `/v1/peers` gossip lists.
    ///
    /// On platforms where Tailscale's LocalAPI/CLI is unavailable (e.g. Android),
    /// this falls back to saved manual peers and gossip instead of failing.
    pub async fn refresh_peers(&self, port: u16) -> Result<Vec<PeerStatus>> {
        let client = self.server_state.http_client.clone();
        let saved = self.saved_peers.read().await.list();

        let discovered = if !self.tailscale_discovery {
            *self.tailscale_status.write().await = None;
            None
        } else {
            match discover_status()
                .await
                .and_then(TailscaleStatus::require_connected)
            {
                Ok(status) => {
                    let self_uid = status.self_user_id();
                    *self.server_state.tailscale_user_id.write().await = self_uid;
                    *self.tailscale_status.write().await = Some(status.clone());
                    Some(status)
                }
                Err(err) => {
                    *self.tailscale_status.write().await = None;
                    let nothing_cached = self.known_peers.read().await.peers.is_empty()
                        && self.server_state.learned_peers.read().await.is_empty();
                    if saved.is_empty() && nothing_cached && detect_tailscale_ipv4().is_none() {
                        return Err(err);
                    }
                    warn!(
                        "Tailscale status unavailable ({err}); falling back to saved manual peers"
                    );
                    None
                }
            }
        };

        let self_uid = discovered.as_ref().and_then(|status| status.self_user_id());

        let tailscale_probes = discovered.as_ref().map(|status| {
            status
                .peers
                .iter()
                .filter_map(|p| {
                    let ip = p.ipv4?;
                    let addr = SocketAddr::new(IpAddr::V4(ip), port);
                    let same_user = self_uid.is_some() && p.user_id == self_uid;
                    let client = client.clone();
                    let peer = p.clone();
                    Some(async move {
                        let device_info = if peer.online {
                            probe_peer(&client, addr).await
                        } else {
                            None
                        };
                        PeerStatus {
                            name: tailscale_short_name(&peer.dns_name)
                                .or_else(|| device_info.as_ref().map(|d| d.name.clone()))
                                .unwrap_or_else(|| peer.host_name.clone()),
                            dns_name: peer.dns_name.clone(),
                            os: peer.os.clone(),
                            addr,
                            online: peer.online,
                            app_ready: device_info.is_some(),
                            same_user,
                            device_info,
                        }
                    })
                })
                .collect::<Vec<_>>()
        });

        // Without Tailscale's device list, also probe back every Taildrop peer that probed us
        // and pull its gossip; this is how a phone finds the tailnet without a manual add.
        let fallback = discovered.is_none();
        let saved_addrs: HashSet<SocketAddr> = saved.iter().map(|p| p.addr).collect();
        let learned: Vec<SocketAddr> = if fallback {
            self.server_state
                .learned_peers
                .read()
                .await
                .iter()
                .copied()
                .filter(|addr| *addr != self.listen_addr && !saved_addrs.contains(addr))
                .collect()
        } else {
            Vec::new()
        };
        let self_device_id = self.identity.device_id.clone();
        let learned_probes = learned
            .into_iter()
            .map(|addr| {
                let client = client.clone();
                let self_device_id = self_device_id.clone();
                async move {
                    let info = probe_peer(&client, addr)
                        .await
                        .filter(|info| info.device_id != self_device_id);
                    let Some(info) = info else {
                        return (addr, None);
                    };
                    let gossip = fetch_peer_gossip(&client, addr).await;
                    let saved = SavedPeer { addr, label: None };
                    (addr, Some((manual_peer_status(&saved, Some(info)), gossip)))
                }
            })
            .collect::<Vec<_>>();

        let manual_probes = saved
            .into_iter()
            .map(|saved_peer| {
                let client = client.clone();
                async move {
                    let addr = saved_peer.addr;
                    let device_info = probe_peer(&client, addr).await;
                    let gossip = if device_info.is_some() {
                        fetch_peer_gossip(&client, addr).await
                    } else {
                        None
                    };
                    let status = manual_peer_status(&saved_peer, device_info);
                    (status, gossip)
                }
            })
            .collect::<Vec<_>>();

        let (tailscale_results, manual_results, learned_results) = tokio::join!(
            async move {
                match tailscale_probes {
                    Some(probes) => join_all(probes).await,
                    None => Vec::new(),
                }
            },
            join_all(manual_probes),
            join_all(learned_probes),
        );

        let mut results = tailscale_results;
        let mut gossip_batches: Vec<Vec<GossipPeer>> = Vec::new();
        for (status, gossip) in manual_results {
            merge_manual_result(&mut results, status);
            if let Some(list) = gossip {
                gossip_batches.push(list);
            }
        }
        let mut unreachable_learned = Vec::new();
        for (addr, outcome) in learned_results {
            match outcome {
                Some((status, gossip)) => {
                    if !results.iter().any(|p| p.addr == status.addr) {
                        results.push(status);
                    }
                    if let Some(list) = gossip {
                        gossip_batches.push(list);
                    }
                }
                None => unreachable_learned.push(addr),
            }
        }
        if !unreachable_learned.is_empty() {
            let mut learned = self.server_state.learned_peers.write().await;
            for addr in unreachable_learned {
                learned.remove(&addr);
            }
        }

        let mut seen: HashSet<SocketAddr> = results.iter().map(|p| p.addr).collect();
        seen.insert(self.listen_addr);
        let mut gossip_peers = Vec::new();
        for batch in gossip_batches {
            for gp in batch {
                if gp.addr.port() == 0 || gp.addr.ip().is_unspecified() {
                    continue;
                }
                if seen.insert(gp.addr) {
                    gossip_peers.push(gp);
                } else {
                    adopt_tailscale_name(&mut results, &gp);
                }
            }
        }
        // Devices seen before stay listed, offline until they answer.
        if fallback {
            for known in self.known_peers.read().await.list() {
                if seen.insert(known.addr) {
                    gossip_peers.push(known);
                }
            }
        }

        let gossip_probes = gossip_peers.into_iter().map(|gp| {
            let client = client.clone();
            let self_device_id = self_device_id.clone();
            async move { probe_gossip_peer(&client, gp, &self_device_id).await }
        });
        for peer in join_all(gossip_probes).await.into_iter().flatten() {
            merge_peer(&mut results, peer);
        }

        sort_peers(&mut results);
        if fallback {
            let learned = results
                .iter()
                .filter(|p| !saved_addrs.contains(&p.addr))
                .map(GossipPeer::from_peer_status);
            if let Err(err) = self.known_peers.write().await.remember(learned) {
                warn!("failed to save known peers: {err:#}");
            }
        }
        *self.peers.write().await = results.clone();
        self.refresh_gossip_list(&results).await;
        let _ = self
            .server_state
            .events
            .send(DropEvent::PeersUpdated(results.clone()));
        Ok(results)
    }

    /// Rebuild the gossip list served over `GET /v1/peers` from our own identity
    /// and the current peer list.
    async fn refresh_gossip_list(&self, peers: &[PeerStatus]) {
        let ts_status = self.tailscale_status.read().await.clone();
        let mut self_gossip = ts_status.as_ref().and_then(|status| {
            let self_peer = status.self_peer.as_ref()?;
            let ip = self_peer.ipv4?;
            Some(GossipPeer {
                name: self.identity.name.clone(),
                dns_name: self_peer.dns_name.clone(),
                os: if self_peer.os.is_empty() {
                    self.identity.os.clone()
                } else {
                    self_peer.os.clone()
                },
                addr: SocketAddr::new(IpAddr::V4(ip), self.listen_addr.port()),
                online: true,
            })
        });

        if self_gossip.is_none() {
            let mut fallback_local: Option<IpAddr> = None;
            for peer in peers {
                if let Some(ip) = local_ip_for_peer(peer.addr) {
                    if ip.is_unspecified() {
                        continue;
                    }
                    if !ip.is_loopback() {
                        fallback_local = Some(ip);
                        break;
                    }
                    fallback_local.get_or_insert(ip);
                }
            }
            if let Some(ip) = fallback_local {
                self_gossip = Some(GossipPeer {
                    name: self.identity.name.clone(),
                    dns_name: String::new(),
                    os: self.identity.os.clone(),
                    addr: SocketAddr::new(ip, self.listen_addr.port()),
                    online: true,
                });
            }
        }

        let mut gossip = Vec::with_capacity(peers.len() + 1);
        let mut seen = HashSet::new();
        if let Some(self_entry) = self_gossip
            && self_entry.addr.port() != 0
            && !self_entry.addr.ip().is_unspecified()
        {
            seen.insert(self_entry.addr);
            gossip.push(self_entry);
        }
        for peer in peers {
            if peer.addr.port() == 0 || peer.addr.ip().is_unspecified() {
                continue;
            }
            if seen.insert(peer.addr) {
                gossip.push(GossipPeer::from_peer_status(peer));
            }
        }
        *self.server_state.gossip_peers.write().await = gossip;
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
        let items = paths
            .into_iter()
            .map(|path| {
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("file")
                    .to_string();
                (path, name)
            })
            .collect();
        self.send_files_named(peer_addr, peer_name, items).await
    }

    pub async fn send_files_named(
        &self,
        peer_addr: SocketAddr,
        peer_name: String,
        items: Vec<(PathBuf, String)>,
    ) -> Result<OfferResponse> {
        if items.is_empty() {
            return Err(anyhow!("no files provided"));
        }
        // Keep the node marked active while hashing files and dispatching the offer so an
        // in-app update cannot restart the daemon mid-send.
        let _send_guard = self.server_state.enter_outgoing_transfer();
        let sender_base_url = self.sender_base_url_for(peer_addr).await;

        // Refuse a list that is too long before spending minutes hashing it.
        let mut unhashed = Vec::with_capacity(items.len());
        for (path, name) in &items {
            unhashed.push(FileMeta {
                id: Uuid::nil().to_string(),
                name: name.clone(),
                size: fs::metadata(path).await.map_or(0, |meta| meta.len()),
                sha256: Some("0".repeat(64)),
            });
        }
        OfferRequest::new_signed(
            &self.identity,
            sender_base_url.clone(),
            OfferPayload::Files { files: unhashed },
        )?
        .check_size()?;

        let mut metas = Vec::with_capacity(items.len());
        let mut prepared = Vec::with_capacity(items.len());
        let mut remaining = HashSet::with_capacity(items.len());

        for (path, file_name) in items {
            let meta = fs::metadata(&path)
                .await
                .with_context(|| format!("cannot read file {}", path.display()))?;
            if !meta.is_file() {
                return Err(anyhow!("{} is not a regular file", path.display()));
            }
            let file_id = Uuid::new_v4().to_string();
            let sha256 = Some(hash_file(&path, meta.len()).await?);
            metas.push(FileMeta {
                id: file_id.clone(),
                name: file_name.clone(),
                size: meta.len(),
                sha256,
            });
            remaining.insert(file_id.clone());
            prepared.push((
                file_id,
                OutgoingFile {
                    path,
                    size: meta.len(),
                    file_name,
                },
            ));
        }

        let payload = OfferPayload::Files { files: metas };
        let offer = OfferRequest::new_signed(&self.identity, sender_base_url, payload)?;
        offer.check_size()?;
        {
            let mut map = self.server_state.outgoing_files.write().await;
            for (fid, entry) in prepared {
                map.insert((offer.offer_id, fid), entry);
            }
        }
        self.server_state
            .outgoing_remaining
            .write()
            .await
            .insert(offer.offer_id, remaining);

        self.dispatch_offer(peer_addr, peer_name, offer).await
    }

    async fn send_payload(
        &self,
        peer_addr: SocketAddr,
        peer_name: String,
        payload: OfferPayload,
    ) -> Result<OfferResponse> {
        let sender_base_url = self.sender_base_url_for(peer_addr).await;
        let offer = OfferRequest::new_signed(&self.identity, sender_base_url, payload)?;
        offer.check_size()?;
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
                let is_files = matches!(offer.payload, OfferPayload::Files { .. });
                let status = match ok.status {
                    OfferStatus::Accepted => {
                        if is_files {
                            self.server_state.touch_outgoing_activity();
                        }
                        DropStatus::Completed
                    }
                    OfferStatus::Pending => DropStatus::PendingApproval,
                    OfferStatus::Rejected => {
                        if is_files {
                            self.server_state.discard_outgoing(offer.offer_id).await;
                        }
                        DropStatus::Rejected
                    }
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
                warn!(%peer_addr, "offer send failed: {err}");
                self.server_state.discard_outgoing(offer.offer_id).await;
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

/// Determine the local IP that the OS would use as the source address when
/// sending to `peer_addr`, using a connected UDP socket (no packets are sent).
pub fn local_ip_for_peer(peer_addr: SocketAddr) -> Option<IpAddr> {
    let bind_addr = match peer_addr {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
    };
    let socket = std::net::UdpSocket::bind(bind_addr).ok()?;
    socket.connect(peer_addr).ok()?;
    let local = socket.local_addr().ok()?;
    let ip = local.ip();
    if ip.is_unspecified() { None } else { Some(ip) }
}

/// Resolve a user-supplied peer target (`ip:port`, `ip`, `[ipv6]:port`, or
/// `hostname[:port]`) into a socket address.
pub async fn resolve_peer_target(target: &str, default_port: u16) -> Result<SocketAddr> {
    let target = target.trim();
    if target.is_empty() {
        return Err(anyhow!("empty peer address"));
    }
    if let Ok(addr) = target.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if let Ok(ip) = target.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, default_port));
    }
    if let Some(inner) = target
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        && let Ok(ip) = inner.parse::<IpAddr>()
    {
        return Ok(SocketAddr::new(ip, default_port));
    }

    let (host, port) = if let Some((host, port_str)) = target.rsplit_once(':') {
        if host.contains(':') {
            // Bare IPv6 should already have parsed above.
            (target, default_port)
        } else if host.is_empty() {
            return Err(anyhow!("invalid peer address '{target}'"));
        } else {
            let port = port_str
                .parse::<u16>()
                .with_context(|| format!("invalid port in '{target}'"))?;
            (host, port)
        }
    } else {
        (target, default_port)
    };

    let resolved = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("failed to resolve host '{host}'"))?;
    let addrs: Vec<SocketAddr> = resolved.collect();
    addrs
        .iter()
        .find(|addr| addr.is_ipv4())
        .or_else(|| addrs.first())
        .copied()
        .ok_or_else(|| anyhow!("host '{host}' did not resolve to any address"))
}

fn manual_peer_status(saved: &SavedPeer, device_info: Option<DeviceInfo>) -> PeerStatus {
    let app_ready = device_info.is_some();
    PeerStatus {
        name: device_info
            .as_ref()
            .map(|info| info.name.clone())
            .or_else(|| saved.label.clone())
            .unwrap_or_else(|| saved.addr.to_string()),
        dns_name: saved.label.clone().unwrap_or_default(),
        os: device_info
            .as_ref()
            .map(|info| info.os.clone())
            .unwrap_or_else(|| "unknown".to_string()),
        addr: saved.addr,
        online: app_ready,
        app_ready,
        same_user: true,
        device_info,
    }
}

fn merge_manual_result(list: &mut Vec<PeerStatus>, manual: PeerStatus) {
    if let Some(existing) = list.iter_mut().find(|p| p.addr == manual.addr) {
        if existing.app_ready && !manual.app_ready {
            return;
        }
        let dns_name = if existing.dns_name.is_empty() {
            manual.dns_name.clone()
        } else {
            existing.dns_name.clone()
        };
        let os = if existing.os.is_empty() || existing.os == "unknown" {
            manual.os.clone()
        } else {
            existing.os.clone()
        };
        let same_user = existing.same_user || manual.same_user;
        let name = tailscale_short_name(&dns_name).unwrap_or_else(|| manual.name.clone());
        *existing = PeerStatus {
            name,
            dns_name,
            os,
            same_user,
            ..manual
        };
    } else {
        list.push(manual);
    }
}

/// A peer we reached directly reports only its own device name; when gossip carries its
/// MagicDNS name, show the Tailscale machine name instead.
fn adopt_tailscale_name(list: &mut [PeerStatus], gossip: &GossipPeer) {
    let Some(existing) = list.iter_mut().find(|p| p.addr == gossip.addr) else {
        return;
    };
    if !existing.dns_name.is_empty() {
        return;
    }
    if let Some(name) = tailscale_short_name(&gossip.dns_name) {
        existing.name = name;
        existing.dns_name = gossip.dns_name.clone();
    }
}

fn merge_peer(list: &mut Vec<PeerStatus>, peer: PeerStatus) {
    if let Some(existing) = list.iter_mut().find(|p| p.addr == peer.addr) {
        *existing = peer;
    } else {
        list.push(peer);
    }
}

/// Extract the short Tailscale machine name from a MagicDNS FQDN
/// (e.g. `"my-phone.tailnet.ts.net"` -> `Some("my-phone")`).
/// Returns `None` for empty strings, raw IPs/socket addresses, or non-FQDN labels.
fn tailscale_short_name(dns_name: &str) -> Option<String> {
    let trimmed = dns_name.trim().trim_end_matches('.');
    if trimmed.is_empty()
        || !trimmed.contains('.')
        || trimmed.parse::<IpAddr>().is_ok()
        || trimmed.parse::<SocketAddr>().is_ok()
    {
        return None;
    }
    let first = trimmed.split('.').next()?.trim();
    (!first.is_empty()).then(|| first.to_string())
}

fn sort_peers(results: &mut [PeerStatus]) {
    results.sort_by(|a, b| {
        b.app_ready
            .cmp(&a.app_ready)
            .then_with(|| b.online.cmp(&a.online))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

async fn probe_gossip_peer(
    client: &Client,
    gossip: GossipPeer,
    self_device_id: &str,
) -> Option<PeerStatus> {
    let device_info = probe_peer(client, gossip.addr).await;
    if device_info
        .as_ref()
        .is_some_and(|info| info.device_id == self_device_id)
    {
        return None;
    }
    let app_ready = device_info.is_some();
    Some(PeerStatus {
        name: tailscale_short_name(&gossip.dns_name)
            .or_else(|| device_info.as_ref().map(|info| info.name.clone()))
            .unwrap_or_else(|| gossip.name.clone()),
        dns_name: gossip.dns_name.clone(),
        os: device_info
            .as_ref()
            .map(|info| info.os.clone())
            .unwrap_or_else(|| gossip.os.clone()),
        addr: gossip.addr,
        online: gossip.online || app_ready,
        app_ready,
        same_user: true,
        device_info,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::Duration;

    use crate::config::AppConfig;
    use crate::identity::{TrustPolicy, TrustedPeer};
    use crate::protocol::{MAX_OFFER_BYTES, OfferTooLarge};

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

    async fn spawn_disk_node(
        name: &str,
        config_dir: &Path,
        auto_accept_default: bool,
        auto_accept_from_config: bool,
    ) -> TaildropNode {
        TaildropNode::start(NodeConfig {
            bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            port: 0,
            config_dir: config_dir.to_path_buf(),
            download_dir: config_dir.join("downloads"),
            device_name: Some(name.into()),
            auto_accept_default,
            auto_accept_from_config,
            ephemeral_identity: false,
            tailscale_discovery: false,
        })
        .await
        .expect("start disk node")
    }

    fn free_loopback_addr() -> SocketAddr {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.local_addr().unwrap()
    }

    fn block_peer(store: &mut TrustStore, sender: &DeviceIdentity) {
        store
            .set_peer(TrustedPeer {
                device_id: sender.device_id.clone(),
                name: sender.name.clone(),
                public_key_b64: sender.public_key_b64(),
                policy: TrustPolicy::Block,
            })
            .unwrap();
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
    async fn sender_receives_outgoing_transfer_completed() {
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();
        let node_a = spawn_test_node("alpha", true, tmp_a.path().to_path_buf()).await;
        let node_b = spawn_test_node("beta", true, tmp_b.path().to_path_buf()).await;

        let mut rx_a = node_a.subscribe();
        let src_file = tmp_a.path().join("outgoing-complete.bin");
        fs::write(&src_file, vec![7u8; 128 * 1024]).await.unwrap();

        let resp = node_a
            .send_files(node_b.listen_addr, "beta".into(), vec![src_file])
            .await
            .unwrap();
        assert_eq!(resp.status, OfferStatus::Accepted);

        let completed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(DropEvent::OutgoingTransferCompleted { offer_id }) = rx_a.recv().await {
                    return offer_id;
                }
            }
        })
        .await
        .expect("sender should observe outgoing transfer completion");
        assert_eq!(completed, resp.offer_id);
    }

    #[tokio::test]
    async fn prompt_mode_waits_for_explicit_accept() {
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();

        let node_a = spawn_test_node("alpha", true, tmp_a.path().to_path_buf()).await;
        let node_b = spawn_test_node("beta", false, tmp_b.path().to_path_buf()).await;
        let mut rx_b = node_b.subscribe();

        let src_file = tmp_a.path().join("secret.txt");
        fs::write(&src_file, b"top secret p2p payload")
            .await
            .unwrap();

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

        assert_eq!(
            fs::read(&saved[0]).await.unwrap(),
            b"top secret p2p payload"
        );
    }

    /// A node like the Android app: no Tailscale device list, identity and caches on disk.
    async fn spawn_phone_node(config_dir: &Path) -> TaildropNode {
        TaildropNode::start(NodeConfig {
            bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            port: 0,
            config_dir: config_dir.to_path_buf(),
            download_dir: config_dir.join("downloads"),
            device_name: Some("phone".into()),
            auto_accept_default: true,
            auto_accept_from_config: false,
            ephemeral_identity: false,
            tailscale_discovery: false,
        })
        .await
        .expect("start phone node")
    }

    #[tokio::test]
    async fn phone_learns_a_desktop_that_probed_it_and_its_gossip() {
        let tmp = tempfile::tempdir().unwrap();
        let phone = spawn_phone_node(&tmp.path().join("phone")).await;
        let desktop = spawn_test_node("desktop", true, tmp.path().join("desktop")).await;
        let server = spawn_test_node("server", true, tmp.path().join("server")).await;

        // The desktop knows the server and probes the phone, as its own refresh would.
        desktop
            .add_manual_peer(&server.listen_addr.to_string())
            .await
            .unwrap();
        desktop
            .add_manual_peer(&phone.listen_addr.to_string())
            .await
            .unwrap();

        // The phone was never told about either device.
        assert!(phone.manual_peers().await.is_empty());
        let peers = phone.refresh_peers(0).await.unwrap();
        let ready = |addr| peers.iter().any(|p| p.addr == addr && p.app_ready);
        assert!(
            ready(desktop.listen_addr),
            "desktop learned from its probe: {peers:?}"
        );
        assert!(
            ready(server.listen_addr),
            "server learned from desktop gossip: {peers:?}"
        );
        assert!(peers.iter().all(|p| p.addr != phone.listen_addr));
    }

    #[tokio::test]
    async fn phone_keeps_listing_known_devices_after_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let phone_dir = tmp.path().join("phone");
        let desktop = spawn_test_node("desktop", true, tmp.path().join("desktop")).await;
        {
            let phone = spawn_phone_node(&phone_dir).await;
            desktop
                .add_manual_peer(&phone.listen_addr.to_string())
                .await
                .unwrap();
            phone.refresh_peers(0).await.unwrap();
        }

        // A device seen before that no longer answers.
        let gone: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let mut cache = KnownPeersStore::load_or_create(&phone_dir).unwrap();
        cache
            .remember([GossipPeer {
                name: "old-laptop".into(),
                dns_name: String::new(),
                os: "linux".into(),
                addr: gone,
                online: true,
            }])
            .unwrap();

        // After a restart nobody has probed the phone yet, and there are no saved peers.
        let phone = spawn_phone_node(&phone_dir).await;
        let peers = phone.refresh_peers(0).await.unwrap();
        assert!(
            peers
                .iter()
                .any(|p| p.addr == desktop.listen_addr && p.app_ready),
            "cached desktop answers again: {peers:?}"
        );
        let old = peers
            .iter()
            .find(|p| p.addr == gone)
            .expect("old laptop stays listed");
        assert_eq!(old.name, "old-laptop");
        assert!(!old.online && !old.app_ready);
    }

    #[tokio::test]
    async fn add_manual_peer_discovers_peer_and_fetches_gossip() {
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();
        let node_a = spawn_test_node("alpha", true, tmp_a.path().to_path_buf()).await;
        let node_b = spawn_test_node("beta", true, tmp_b.path().to_path_buf()).await;

        // Give node_b a gossip list by having it add node_a as a manual peer.
        let status_b = node_b
            .add_manual_peer(&node_a.listen_addr.to_string())
            .await
            .unwrap();
        assert_eq!(status_b.addr, node_a.listen_addr);
        assert_eq!(status_b.name, "alpha");
        assert!(status_b.app_ready);

        // node_a adds node_b by address, probes it, and fetches its gossip.
        let mut rx_a = node_a.subscribe();
        let status = node_a
            .add_manual_peer(&node_b.listen_addr.to_string())
            .await
            .unwrap();
        assert_eq!(status.addr, node_b.listen_addr);
        assert_eq!(status.name, "beta");
        assert!(status.online);
        assert!(status.app_ready);
        assert_eq!(status.device_info.as_ref().unwrap().name, "beta");

        let saved = node_a.manual_peers().await;
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].addr, node_b.listen_addr);

        let peers = node_a.peers().await;
        assert!(
            peers
                .iter()
                .any(|p| p.addr == node_b.listen_addr && p.app_ready)
        );

        let got_update = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(DropEvent::PeersUpdated(list)) = rx_a.recv().await
                    && list.iter().any(|p| p.addr == node_b.listen_addr)
                {
                    return true;
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(got_update, "expected PeersUpdated after add_manual_peer");

        // Both nodes expose /v1/peers gossip.
        let client = build_http_client();
        let gossip_a = fetch_peer_gossip(&client, node_a.listen_addr)
            .await
            .expect("node_a gossip");
        assert!(
            gossip_a
                .iter()
                .any(|p| p.addr == node_b.listen_addr && p.name == "beta")
        );

        let gossip_b = fetch_peer_gossip(&client, node_b.listen_addr)
            .await
            .expect("node_b gossip");
        assert!(
            gossip_b
                .iter()
                .any(|p| { p.name == "beta" && p.addr.port() == node_b.listen_addr.port() })
        );

        // Removal updates saved peers and the live peer list.
        node_a.remove_manual_peer(node_b.listen_addr).await.unwrap();
        assert!(node_a.manual_peers().await.is_empty());
        assert!(
            node_a
                .peers()
                .await
                .iter()
                .all(|p| p.addr != node_b.listen_addr)
        );
    }

    #[tokio::test]
    async fn sender_base_url_resolves_routable_ip_when_bound_unspecified() {
        let tmp = tempfile::tempdir().unwrap();
        let node = TaildropNode::start(NodeConfig {
            bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)),
            port: 0,
            config_dir: tmp.path().join("config"),
            download_dir: tmp.path().join("downloads"),
            device_name: Some("wildcard".into()),
            auto_accept_default: true,
            auto_accept_from_config: false,
            ephemeral_identity: true,
            tailscale_discovery: false,
        })
        .await
        .expect("start wildcard-bound node");

        assert!(node.listen_addr.ip().is_unspecified());

        let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7331);
        let url = node.sender_base_url_for(peer).await;
        let host_port = url.strip_prefix("http://").expect("http scheme");
        let advertised: SocketAddr = host_port.parse().expect("advertised socket addr");
        assert_eq!(advertised.port(), node.listen_addr.port());
        assert!(
            !advertised.ip().is_unspecified(),
            "must never advertise 0.0.0.0"
        );
        assert_eq!(advertised.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(
            local_ip_for_peer(peer),
            Some(IpAddr::V4(Ipv4Addr::LOCALHOST))
        );
    }

    #[tokio::test]
    async fn wildcard_bound_node_transfers_file_to_peer() {
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();

        let node_a = TaildropNode::start(NodeConfig {
            bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)),
            port: 0,
            config_dir: tmp_a.path().join("config"),
            download_dir: tmp_a.path().join("downloads"),
            device_name: Some("sender".into()),
            auto_accept_default: true,
            auto_accept_from_config: false,
            ephemeral_identity: true,
            tailscale_discovery: false,
        })
        .await
        .unwrap();
        let node_b = spawn_test_node("receiver", true, tmp_b.path().to_path_buf()).await;
        let mut rx_b = node_b.subscribe();

        let src_file = tmp_a.path().join("wildcard.txt");
        fs::write(&src_file, b"from 0.0.0.0").await.unwrap();

        let resp = node_a
            .send_files(node_b.listen_addr, "receiver".into(), vec![src_file])
            .await
            .unwrap();
        assert_eq!(resp.status, OfferStatus::Accepted);

        let saved = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(DropEvent::TransferCompleted { saved_paths, .. }) = rx_b.recv().await {
                    return saved_paths;
                }
            }
        })
        .await
        .expect("transfer from wildcard-bound sender should complete");
        assert_eq!(fs::read(&saved[0]).await.unwrap(), b"from 0.0.0.0");
    }

    #[tokio::test]
    async fn failed_sends_leave_no_pending_offers_or_served_files() {
        let tmp = tempfile::tempdir().unwrap();
        let node = spawn_test_node("alpha", true, tmp.path().to_path_buf()).await;
        let dead_addr = free_loopback_addr();
        let client = build_http_client();

        assert!(
            node.send_text(dead_addr, "ghost".into(), "hi".into())
                .await
                .is_err()
        );
        let pending_url = format!("http://{}/v1/pending", node.listen_addr);
        assert_eq!(
            client.get(&pending_url).send().await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );

        let src = tmp.path().join("leak.txt");
        fs::write(&src, b"do not leak").await.unwrap();
        assert!(
            node.send_files(dead_addr, "ghost".into(), vec![src])
                .await
                .is_err()
        );
        let record = node
            .records()
            .await
            .into_iter()
            .find(|r| {
                matches!(r.status, DropStatus::Failed(_))
                    && matches!(r.payload, OfferPayload::Files { .. })
            })
            .expect("failed file offer record");
        let OfferPayload::Files { files } = &record.payload else {
            unreachable!()
        };
        let transfer_url = format!(
            "http://{}/v1/transfers/{}/{}",
            node.listen_addr, record.offer_id, files[0].id
        );
        assert_eq!(
            client.get(&transfer_url).send().await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(
            client.get(&pending_url).send().await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn rejected_file_offer_stops_serving_its_files() {
        let tmp = tempfile::tempdir().unwrap();
        let sender = spawn_test_node("alpha", true, tmp.path().join("sender")).await;
        let receiver_dir = tmp.path().join("receiver");
        let mut trust = TrustStore::load_or_create(&receiver_dir).unwrap();
        block_peer(&mut trust, &sender.identity);
        let receiver = spawn_disk_node("receiver", &receiver_dir, false, false).await;

        let src = tmp.path().join("rejected.txt");
        fs::write(&src, b"blocked").await.unwrap();
        let resp = sender
            .send_files(receiver.listen_addr, "receiver".into(), vec![src])
            .await
            .unwrap();
        assert_eq!(resp.status, OfferStatus::Rejected);

        let record = sender
            .records()
            .await
            .into_iter()
            .find(|r| r.offer_id == resp.offer_id)
            .expect("rejected file offer record");
        let OfferPayload::Files { files } = &record.payload else {
            unreachable!()
        };
        let client = build_http_client();
        let transfer_url = format!(
            "http://{}/v1/transfers/{}/{}",
            sender.listen_addr, resp.offer_id, files[0].id
        );
        assert_eq!(
            client.get(transfer_url).send().await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
        let pending_url = format!("http://{}/v1/pending", sender.listen_addr);
        assert_eq!(
            client.get(pending_url).send().await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn completed_file_offer_stops_serving_its_files() {
        let tmp = tempfile::tempdir().unwrap();
        let sender = spawn_test_node("alpha", true, tmp.path().join("sender")).await;
        let receiver = spawn_test_node("beta", true, tmp.path().join("receiver")).await;
        let mut rx = sender.subscribe();

        let src = tmp.path().join("done.txt");
        fs::write(&src, b"done").await.unwrap();
        let resp = sender
            .send_files(receiver.listen_addr, "beta".into(), vec![src])
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(
                rx.recv().await.unwrap(),
                DropEvent::OutgoingTransferCompleted { offer_id } if offer_id == resp.offer_id
            ) {}
        })
        .await
        .unwrap();
        assert!(sender.server_state.outgoing_files.read().await.is_empty());
    }

    #[tokio::test]
    async fn served_files_are_dropped_even_if_the_receiver_never_confirms() {
        let tmp = tempfile::tempdir().unwrap();
        let sender = spawn_test_node("alpha", true, tmp.path().join("sender")).await;
        // Leaves the offer pending, so only the GET below downloads the file.
        let receiver = spawn_test_node("beta", false, tmp.path().join("receiver")).await;
        let mut rx = sender.subscribe();

        let src = tmp.path().join("done.txt");
        fs::write(&src, b"done").await.unwrap();
        let resp = sender
            .send_files(receiver.listen_addr, "beta".into(), vec![src])
            .await
            .unwrap();
        let file_id = sender
            .server_state
            .outgoing_files
            .read()
            .await
            .keys()
            .next()
            .expect("file is served while pending")
            .1
            .clone();
        let url = format!(
            "http://{}/v1/transfers/{}/{file_id}",
            sender.listen_addr, resp.offer_id
        );
        let client = build_http_client();
        let body = client.get(&url).send().await.unwrap().bytes().await;
        assert_eq!(body.unwrap(), "done");

        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(
                rx.recv().await.unwrap(),
                DropEvent::OutgoingTransferCompleted { offer_id } if offer_id == resp.offer_id
            ) {}
        })
        .await
        .unwrap();
        assert_eq!(
            client.get(&url).send().await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn losing_the_config_dir_does_not_loosen_a_running_node() {
        let tmp = tempfile::tempdir().unwrap();
        let blocked = spawn_test_node("blocked", true, tmp.path().join("blocked")).await;
        let unknown = spawn_test_node("unknown", true, tmp.path().join("unknown")).await;
        let receiver_dir = tmp.path().join("receiver");
        let mut trust = TrustStore::load_or_create(&receiver_dir).unwrap();
        block_peer(&mut trust, &blocked.identity);
        let receiver = spawn_disk_node("receiver", &receiver_dir, true, true).await;

        fs::rename(&receiver_dir, tmp.path().join("gone"))
            .await
            .unwrap();
        for (sender, expected) in [
            (&blocked, OfferStatus::Rejected),
            (&unknown, OfferStatus::Pending),
        ] {
            let resp = sender
                .send_text(receiver.listen_addr, "receiver".into(), "hi".into())
                .await
                .unwrap();
            assert_eq!(resp.status, expected);
        }
    }

    #[tokio::test]
    async fn running_node_reloads_trust_policies_from_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let sender = spawn_test_node("sender", true, tmp.path().join("sender")).await;
        let receiver_dir = tmp.path().join("receiver");
        let receiver = spawn_disk_node("receiver", &receiver_dir, true, false).await;
        let mut trust = TrustStore::load_or_create(&receiver_dir).unwrap();

        block_peer(&mut trust, &sender.identity);
        let blocked = sender
            .send_text(receiver.listen_addr, "receiver".into(), "blocked".into())
            .await
            .unwrap();
        assert_eq!(blocked.status, OfferStatus::Rejected);

        trust.remove_peer(&sender.identity.device_id).unwrap();
        let allowed = sender
            .send_text(receiver.listen_addr, "receiver".into(), "allowed".into())
            .await
            .unwrap();
        assert_eq!(allowed.status, OfferStatus::Accepted);
    }

    #[tokio::test]
    async fn corrupt_trust_file_keeps_the_last_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let sender = spawn_test_node("sender", true, tmp.path().join("sender")).await;
        let receiver_dir = tmp.path().join("receiver");
        let mut trust = TrustStore::load_or_create(&receiver_dir).unwrap();
        block_peer(&mut trust, &sender.identity);
        let receiver = spawn_disk_node("receiver", &receiver_dir, true, false).await;

        fs::write(receiver_dir.join("trusted_peers.json"), b"{ broken")
            .await
            .unwrap();
        let resp = sender
            .send_text(
                receiver.listen_addr,
                "receiver".into(),
                "still blocked".into(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status, OfferStatus::Rejected);

        #[cfg(unix)]
        {
            let path = receiver_dir.join("trusted_peers.json");
            fs::remove_file(&path).await.unwrap();
            std::os::unix::fs::symlink(tmp.path().join("gone"), &path).unwrap();
            let resp = sender
                .send_text(receiver.listen_addr, "receiver".into(), "blocked".into())
                .await
                .unwrap();
            assert_eq!(resp.status, OfferStatus::Rejected);
        }
    }

    #[tokio::test]
    async fn auto_accept_config_changes_apply_live_and_corrupt_config_prompts() {
        let tmp = tempfile::tempdir().unwrap();
        let sender = spawn_test_node("sender", true, tmp.path().join("sender")).await;
        let receiver_dir = tmp.path().join("receiver");
        let mut config = AppConfig::load(&receiver_dir).unwrap();
        config.set("auto_accept", "false").unwrap();
        config.save(&receiver_dir).unwrap();
        let receiver = spawn_disk_node("receiver", &receiver_dir, false, true).await;

        let pending = sender
            .send_text(receiver.listen_addr, "receiver".into(), "prompt".into())
            .await
            .unwrap();
        assert_eq!(pending.status, OfferStatus::Pending);

        let mut config = AppConfig::load(&receiver_dir).unwrap();
        config.set("auto_accept", "true").unwrap();
        config.save(&receiver_dir).unwrap();
        let accepted = sender
            .send_text(receiver.listen_addr, "receiver".into(), "accept".into())
            .await
            .unwrap();
        assert_eq!(accepted.status, OfferStatus::Accepted);

        fs::write(AppConfig::path(&receiver_dir), "auto_accept = [")
            .await
            .unwrap();
        let prompt_again = sender
            .send_text(receiver.listen_addr, "receiver".into(), "corrupt".into())
            .await
            .unwrap();
        assert_eq!(prompt_again.status, OfferStatus::Pending);
    }

    #[tokio::test]
    async fn resolve_peer_target_handles_ip_and_hostname_forms() {
        let with_port: SocketAddr = "100.64.0.2:7331".parse().unwrap();
        assert_eq!(
            resolve_peer_target("100.64.0.2:7331", DEFAULT_PORT)
                .await
                .unwrap(),
            with_port
        );
        assert_eq!(
            resolve_peer_target("100.64.0.2", DEFAULT_PORT)
                .await
                .unwrap(),
            with_port
        );

        let host_port = resolve_peer_target("localhost:7332", DEFAULT_PORT)
            .await
            .unwrap();
        assert_eq!(host_port.port(), 7332);
        assert!(host_port.ip().is_loopback());
    }

    #[tokio::test]
    async fn long_file_names_arrive_and_deduplicate_within_one_offer() {
        let tmp = tempfile::tempdir().unwrap();
        let sender = spawn_test_node("alpha", true, tmp.path().join("sender")).await;
        let receiver = spawn_test_node("beta", true, tmp.path().join("receiver")).await;
        let mut rx = receiver.subscribe();

        let name = format!("{}.txt", "n".repeat(251));
        let mut paths = Vec::new();
        for dir in ["one", "two"] {
            let dir = tmp.path().join(dir);
            fs::create_dir(&dir).await.unwrap();
            fs::write(dir.join(&name), dir.to_str().unwrap())
                .await
                .unwrap();
            paths.push(dir.join(&name));
        }
        sender
            .send_files(receiver.listen_addr, "beta".into(), paths.clone())
            .await
            .unwrap();
        let saved = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rx.recv().await.unwrap() {
                    DropEvent::TransferCompleted { saved_paths, .. } => return saved_paths,
                    DropEvent::TransferFailed { error, .. } => panic!("{error}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        for (saved, source) in saved.iter().zip(&paths) {
            assert_eq!(
                fs::read(saved).await.unwrap(),
                fs::read(source).await.unwrap()
            );
        }
        assert_eq!(saved[0].file_name().unwrap().to_str().unwrap(), name);
        let second = format!("{} (1).txt", "n".repeat(247));
        assert_eq!(saved[1].file_name().unwrap().to_str().unwrap(), second);
    }

    #[tokio::test]
    async fn a_grown_file_arrives_as_offered_and_a_shrunk_one_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let sender = spawn_test_node("alpha", true, tmp.path().join("sender")).await;
        let receiver = spawn_test_node("beta", false, tmp.path().join("receiver")).await;
        let mut rx = receiver.subscribe();

        let src = tmp.path().join("log.txt");
        for (now, arrives) in [("as offered, and more", true), ("shrunk", false)] {
            fs::write(&src, b"as offered").await.unwrap();
            let resp = sender
                .send_files(receiver.listen_addr, "beta".into(), vec![src.clone()])
                .await
                .unwrap();
            fs::write(&src, now).await.unwrap();
            receiver.accept_offer(resp.offer_id).await.unwrap();
            let result = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    match rx.recv().await.unwrap() {
                        DropEvent::TransferCompleted { saved_paths, .. } => return Ok(saved_paths),
                        DropEvent::TransferFailed { error, .. } => return Err(error),
                        _ => {}
                    }
                }
            })
            .await
            .unwrap();
            if arrives {
                let saved = fs::read(&result.unwrap()[0]).await.unwrap();
                assert_eq!(saved, b"as offered");
            } else {
                let error = result.unwrap_err();
                assert!(error.contains("shrank since it was offered"), "{error}");
            }
        }
    }

    #[tokio::test]
    async fn oversized_offers_are_refused_before_sending() {
        let tmp = tempfile::tempdir().unwrap();
        let sender = spawn_test_node("alpha", true, tmp.path().to_path_buf()).await;
        let addr = free_loopback_addr();

        let err = sender
            .send_text(addr, "beta".into(), "a".repeat(MAX_OFFER_BYTES))
            .await
            .unwrap_err();
        assert!(err.is::<OfferTooLarge>(), "{err:#}");
        assert!(err.to_string().contains("as a file"), "{err}");

        // The files don't exist, so reaching the hashing step would fail differently.
        let items = vec![(PathBuf::from("/nonexistent"), "n".repeat(200)); 8000];
        let err = sender
            .send_files_named(addr, "beta".into(), items)
            .await
            .unwrap_err();
        assert!(err.is::<OfferTooLarge>(), "{err:#}");
        assert!(err.to_string().contains("fewer files"), "{err}");
        assert!(sender.records().await.is_empty());
    }

    #[tokio::test]
    async fn the_largest_offer_is_accepted() {
        let tmp = tempfile::tempdir().unwrap();
        let sender = spawn_test_node("alpha", true, tmp.path().join("sender")).await;
        let receiver = spawn_test_node("beta", true, tmp.path().join("receiver")).await;
        let base_url = sender.sender_base_url_for(receiver.listen_addr).await;
        let offer = |len| {
            let payload = OfferPayload::Text {
                text: "a".repeat(len),
            };
            OfferRequest::new_signed(&sender.identity, base_url.clone(), payload).unwrap()
        };
        let envelope = serde_json::to_vec(&offer(0)).unwrap().len();
        let largest = offer(MAX_OFFER_BYTES - envelope);
        largest.check_size().unwrap();
        let resp = send_offer(&build_http_client(), receiver.listen_addr, &largest)
            .await
            .unwrap();
        assert_eq!(resp.status, OfferStatus::Accepted);
    }
}
