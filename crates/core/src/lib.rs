pub mod client;
pub mod config;
pub mod control;
pub mod identity;
pub mod known_peers;
pub mod node;
pub mod protocol;
pub mod saved_peers;
pub mod server;
pub mod tailscale;
pub mod updater;

#[cfg(test)]
mod props;

pub const DEFAULT_PORT: u16 = 7331;
pub const PROTOCOL_VERSION: &str = "1";

pub use config::{AppConfig, CliConfig, ConfigEntry, CONFIG_KEYS};
pub use identity::{DeviceIdentity, TrustPolicy, TrustStore, TrustedPeer};
pub use known_peers::KnownPeersStore;
pub use node::{DropDirection, DropRecord, DropStatus, NodeConfig, TaildropNode};
pub use protocol::{
    DeviceInfo, DropEvent, FileMeta, GossipPeer, OfferPayload, OfferRequest, OfferResponse,
    OfferStatus, PeerStatus, TransferProgress,
};
pub use saved_peers::{SavedPeer, SavedPeersStore};
pub use tailscale::{TailscalePeer, TailscaleStatus};
