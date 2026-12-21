use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::identity::{DeviceIdentity, verify_device_id_matches_key, verify_signature};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub device_id: String,
    pub name: String,
    pub os: String,
    pub public_key_b64: String,
    pub protocol_version: String,
    pub port: u16,
    pub tailscale_user_id: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileMeta {
    pub id: String,
    pub name: String,
    pub size: u64,
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OfferPayload {
    Link { url: String, title: Option<String> },
    Text { text: String },
    Files { files: Vec<FileMeta> },
}

impl OfferPayload {
    pub fn summary(&self) -> String {
        match self {
            OfferPayload::Link { url, title } => {
                if let Some(t) = title {
                    format!("{t} ({url})")
                } else {
                    url.clone()
                }
            }
            OfferPayload::Text { text } => {
                let single: String = text.chars().take(80).collect();
                if text.chars().count() > 80 {
                    format!("{single}…")
                } else {
                    single
                }
            }
            OfferPayload::Files { files } => {
                if files.len() == 1 {
                    format!("{} ({})", files[0].name, format_bytes(files[0].size))
                } else {
                    let total: u64 = files.iter().map(|f| f.size).sum();
                    format!("{} files ({})", files.len(), format_bytes(total))
                }
            }
        }
    }
}

/// Largest offer (text, link or file list), measured as JSON, that a node sends. Receivers
/// refuse a bigger request: this is axum's default body limit.
pub const MAX_OFFER_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug)]
pub struct OfferTooLarge {
    pub bytes: usize,
    pub files: bool,
}

impl std::fmt::Display for OfferTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (what, advice) = if self.files {
            ("file list", "send fewer files at a time, or an archive")
        } else {
            ("text or link", "send it as a file instead")
        };
        write!(
            f,
            "too large to send: the {what} takes {}, the limit is {}; {advice}",
            format_bytes(self.bytes as u64),
            format_bytes(MAX_OFFER_BYTES as u64)
        )
    }
}

impl std::error::Error for OfferTooLarge {}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OfferRequest {
    pub offer_id: Uuid,
    pub sender_device_id: String,
    pub sender_name: String,
    pub sender_os: String,
    pub sender_public_key_b64: String,
    /// Base URL where the receiver can pull files (e.g. `http://100.64.0.1:7331`).
    pub sender_base_url: String,
    pub timestamp_unix: u64,
    pub payload: OfferPayload,
    pub signature_b64: String,
}

impl OfferRequest {
    pub fn new_signed(
        identity: &DeviceIdentity,
        sender_base_url: String,
        payload: OfferPayload,
    ) -> Result<Self> {
        let offer_id = Uuid::new_v4();
        let timestamp_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut req = Self {
            offer_id,
            sender_device_id: identity.device_id.clone(),
            sender_name: identity.name.clone(),
            sender_os: identity.os.clone(),
            sender_public_key_b64: identity.public_key_b64(),
            sender_base_url,
            timestamp_unix,
            payload,
            signature_b64: String::new(),
        };
        let bytes = req.canonical_bytes()?;
        req.signature_b64 = identity.sign(&bytes);
        Ok(req)
    }

    pub fn check_size(&self) -> Result<()> {
        let bytes = serde_json::to_vec(self)?.len();
        if bytes > MAX_OFFER_BYTES {
            let files = matches!(self.payload, OfferPayload::Files { .. });
            return Err(OfferTooLarge { bytes, files }.into());
        }
        Ok(())
    }

    pub fn verify(&self) -> Result<()> {
        verify_device_id_matches_key(&self.sender_device_id, &self.sender_public_key_b64)?;
        let bytes = self.canonical_bytes()?;
        verify_signature(&self.sender_public_key_b64, &bytes, &self.signature_b64)
    }

    fn canonical_bytes(&self) -> Result<Vec<u8>> {
        #[derive(Serialize)]
        struct Canonical<'a> {
            offer_id: Uuid,
            sender_device_id: &'a str,
            sender_name: &'a str,
            sender_os: &'a str,
            sender_public_key_b64: &'a str,
            sender_base_url: &'a str,
            timestamp_unix: u64,
            payload: &'a OfferPayload,
        }
        let c = Canonical {
            offer_id: self.offer_id,
            sender_device_id: &self.sender_device_id,
            sender_name: &self.sender_name,
            sender_os: &self.sender_os,
            sender_public_key_b64: &self.sender_public_key_b64,
            sender_base_url: &self.sender_base_url,
            timestamp_unix: self.timestamp_unix,
            payload: &self.payload,
        };
        Ok(serde_json::to_vec(&c)?)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OfferStatus {
    Accepted,
    Pending,
    Rejected,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OfferResponse {
    pub offer_id: Uuid,
    pub status: OfferStatus,
    pub message: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PeerStatus {
    pub name: String,
    pub dns_name: String,
    pub os: String,
    pub addr: SocketAddr,
    pub online: bool,
    pub app_ready: bool,
    pub same_user: bool,
    pub device_info: Option<DeviceInfo>,
}

/// A peer as advertised over the `GET /v1/peers` gossip endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GossipPeer {
    pub name: String,
    pub dns_name: String,
    pub os: String,
    pub addr: SocketAddr,
    pub online: bool,
}

impl GossipPeer {
    pub fn from_peer_status(peer: &PeerStatus) -> Self {
        Self {
            name: peer.name.clone(),
            dns_name: peer.dns_name.clone(),
            os: peer.os.clone(),
            addr: peer.addr,
            online: peer.online,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TransferProgress {
    pub offer_id: Uuid,
    pub file_name: String,
    pub transferred_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Clone, Debug)]
pub enum DropEvent {
    PeersUpdated(Vec<PeerStatus>),
    OfferReceived(OfferRequest),
    OfferAutoAccepted(OfferRequest),
    OfferStatusChanged {
        offer_id: Uuid,
        status: OfferStatus,
    },
    TransferProgress(TransferProgress),
    OutgoingTransferProgress(TransferProgress),
    TransferCompleted {
        offer_id: Uuid,
        saved_paths: Vec<PathBuf>,
    },
    OutgoingTransferCompleted {
        offer_id: Uuid,
    },
    TransferFailed {
        offer_id: Uuid,
        error: String,
    },
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    // 1023.95 rounds to "1024.0" at one decimal, so it already belongs to the next unit.
    while size >= 1023.95 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}
