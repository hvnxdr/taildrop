use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// A manually paired peer endpoint persisted in `saved_peers.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPeer {
    pub addr: SocketAddr,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Persistent store of manually added peer endpoints.
///
/// When `ephemeral_identity` is enabled (or no config dir is available) the store
/// is purely in-memory and never touches disk.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SavedPeersStore {
    #[serde(skip)]
    path: Option<PathBuf>,
    pub peers: Vec<SavedPeer>,
}

impl SavedPeersStore {
    pub fn load_or_create(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)
            .with_context(|| format!("failed to create config dir {}", dir.display()))?;
        let path = dir.join("saved_peers.json");
        if path.exists() {
            let raw = fs::read_to_string(&path)
                .with_context(|| format!("failed to read {}", path.display()))?;
            if let Ok(mut store) = serde_json::from_str::<Self>(&raw) {
                store.path = Some(path);
                return Ok(store);
            }
        }
        Ok(Self {
            path: Some(path),
            peers: Vec::new(),
        })
    }

    pub fn in_memory() -> Self {
        Self::default()
    }

    pub fn list(&self) -> Vec<SavedPeer> {
        self.peers.clone()
    }

    pub fn add(&mut self, addr: SocketAddr, label: Option<String>) -> Result<()> {
        if let Some(existing) = self.peers.iter_mut().find(|peer| peer.addr == addr) {
            if label.is_some() {
                existing.label = label;
            }
        } else {
            self.peers.push(SavedPeer { addr, label });
        }
        self.save()
    }

    pub fn remove(&mut self, addr: SocketAddr) -> Result<bool> {
        let before = self.peers.len();
        self.peers.retain(|peer| peer.addr != addr);
        let removed = self.peers.len() != before;
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    fn save(&self) -> Result<()> {
        if let Some(path) = &self.path {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create {}", parent.display()))?;
            }
            let json = serde_json::to_string_pretty(self)?;
            fs::write(path, json)
                .with_context(|| format!("failed to write {}", path.display()))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_and_removes_manual_peers() {
        let tmp = tempfile::tempdir().unwrap();
        let addr: SocketAddr = "100.64.0.2:7331".parse().unwrap();

        let mut store = SavedPeersStore::load_or_create(tmp.path()).unwrap();
        store.add(addr, Some("pixel-9".into())).unwrap();
        assert!(tmp.path().join("saved_peers.json").exists());

        let reloaded = SavedPeersStore::load_or_create(tmp.path()).unwrap();
        assert_eq!(reloaded.list().len(), 1);
        assert_eq!(reloaded.list()[0].addr, addr);
        assert_eq!(reloaded.list()[0].label.as_deref(), Some("pixel-9"));

        let mut store = reloaded;
        assert!(store.remove(addr).unwrap());
        let reloaded = SavedPeersStore::load_or_create(tmp.path()).unwrap();
        assert!(reloaded.list().is_empty());
    }

    #[test]
    fn in_memory_store_never_writes_disk() {
        let mut store = SavedPeersStore::in_memory();
        let addr: SocketAddr = "100.64.0.3:7331".parse().unwrap();
        store.add(addr, None).unwrap();
        assert_eq!(store.list().len(), 1);
        assert!(store.path.is_none());
    }
}
