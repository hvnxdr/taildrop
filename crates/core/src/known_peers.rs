use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::protocol::GossipPeer;

/// Most devices kept in `known_peers.json`; the oldest entries drop off first.
const MAX_KNOWN_PEERS: usize = 256;

/// Devices learned from peer gossip or from peers that probed this node, kept in
/// `known_peers.json` so they stay listed (as offline) when no peer can vouch for them.
///
/// Only used where Tailscale discovery is unavailable (Android). `online` is never stored:
/// a cached device counts as offline until it answers a probe.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct KnownPeersStore {
    #[serde(skip)]
    path: Option<PathBuf>,
    pub peers: Vec<GossipPeer>,
}

impl KnownPeersStore {
    pub fn load_or_create(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)
            .with_context(|| format!("failed to create config dir {}", dir.display()))?;
        let path = dir.join("known_peers.json");
        let mut store = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .unwrap_or_default();
        store.path = Some(path);
        Ok(store)
    }

    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Cached devices, all marked offline.
    pub fn list(&self) -> Vec<GossipPeer> {
        self.peers
            .iter()
            .cloned()
            .map(|peer| GossipPeer {
                online: false,
                ..peer
            })
            .collect()
    }

    /// Add or refresh `peers` (matched by address), keeping every other cached device.
    /// A device just heard from moves to the newest end, so the cap evicts the devices heard
    /// from longest ago. Writes to disk only when something changed.
    pub fn remember(&mut self, peers: impl IntoIterator<Item = GossipPeer>) -> Result<()> {
        let mut changed = false;
        for peer in peers {
            let peer = GossipPeer {
                online: false,
                ..peer
            };
            match self.peers.iter().position(|known| known.addr == peer.addr) {
                Some(i) if i + 1 == self.peers.len() && self.peers[i] == peer => {}
                Some(i) => {
                    self.peers.remove(i);
                    self.peers.push(peer);
                    changed = true;
                }
                None => {
                    self.peers.push(peer);
                    changed = true;
                }
            }
        }
        if self.peers.len() > MAX_KNOWN_PEERS {
            let excess = self.peers.len() - MAX_KNOWN_PEERS;
            self.peers.drain(..excess);
        }
        if changed { self.save() } else { Ok(()) }
    }

    fn save(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let json = serde_json::to_string_pretty(self)?;
        fs::write(path, json).with_context(|| format!("failed to write {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(name: &str, addr: &str, online: bool) -> GossipPeer {
        GossipPeer {
            name: name.into(),
            dns_name: format!("{name}.tailnet.ts.net"),
            os: "linux".into(),
            addr: addr.parse().unwrap(),
            online,
        }
    }

    #[test]
    fn remembers_devices_across_reloads_as_offline() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = KnownPeersStore::load_or_create(tmp.path()).unwrap();
        store
            .remember([peer("laptop", "100.64.0.2:7331", true)])
            .unwrap();

        let reloaded = KnownPeersStore::load_or_create(tmp.path()).unwrap();
        let list = reloaded.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "laptop");
        assert!(!list[0].online);
    }

    #[test]
    fn refreshes_an_entry_by_address_and_moves_it_to_the_newest_end() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = KnownPeersStore::load_or_create(tmp.path()).unwrap();
        store
            .remember([
                peer("laptop", "100.64.0.2:7331", false),
                peer("server", "100.64.0.3:7331", false),
            ])
            .unwrap();
        store
            .remember([peer("work-laptop", "100.64.0.2:7331", true)])
            .unwrap();

        let list = KnownPeersStore::load_or_create(tmp.path()).unwrap().list();
        let names: Vec<_> = list.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["server", "work-laptop"]);
    }

    #[test]
    fn keeps_at_most_the_newest_entries() {
        let mut store = KnownPeersStore::in_memory();
        store
            .remember((0..MAX_KNOWN_PEERS + 5).map(|i| {
                peer(
                    &format!("d{i}"),
                    &format!("100.64.{}.{}:7331", i / 250, i % 250 + 1),
                    false,
                )
            }))
            .unwrap();
        assert_eq!(store.list().len(), MAX_KNOWN_PEERS);
        assert_eq!(store.list()[0].name, "d5");
    }
}
