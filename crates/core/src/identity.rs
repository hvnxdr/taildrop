use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Persistent Ed25519 identity for this device.
#[derive(Clone)]
pub struct DeviceIdentity {
    pub device_id: String,
    pub name: String,
    pub os: String,
    signing_key: SigningKey,
}

#[derive(Serialize, Deserialize)]
struct StoredIdentity {
    name: String,
    secret_key_b64: String,
}

impl DeviceIdentity {
    /// Load an existing identity from `dir/identity.json`, or generate and persist a new one.
    pub fn load_or_create(dir: &Path, preferred_name: Option<String>) -> Result<Self> {
        fs::create_dir_all(dir)
            .with_context(|| format!("failed to create config dir {}", dir.display()))?;
        let path = dir.join("identity.json");
        if path.exists() {
            let raw = fs::read_to_string(&path)
                .with_context(|| format!("failed to read {}", path.display()))?;
            let stored: StoredIdentity = serde_json::from_str(&raw)
                .with_context(|| format!("failed to parse {}", path.display()))?;
            let bytes = B64
                .decode(&stored.secret_key_b64)
                .context("invalid base64 in identity secret key")?;
            let key_bytes: [u8; 32] = bytes
                .try_into()
                .map_err(|_| anyhow!("identity secret key must be 32 bytes"))?;
            let signing_key = SigningKey::from_bytes(&key_bytes);
            let name = preferred_name.unwrap_or(stored.name);
            return Ok(Self::from_key(name, signing_key));
        }

        let name = preferred_name.unwrap_or_else(default_device_name);
        let signing_key = SigningKey::generate(&mut OsRng);
        let stored = StoredIdentity {
            name: name.clone(),
            secret_key_b64: B64.encode(signing_key.to_bytes()),
        };
        let json = serde_json::to_string_pretty(&stored)?;
        fs::write(&path, json).with_context(|| format!("failed to write {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
        Ok(Self::from_key(name, signing_key))
    }

    /// Generate an ephemeral in-memory identity (useful for tests).
    pub fn ephemeral(name: impl Into<String>) -> Self {
        let signing_key = SigningKey::generate(&mut OsRng);
        Self::from_key(name.into(), signing_key)
    }

    fn from_key(name: String, signing_key: SigningKey) -> Self {
        let vk = signing_key.verifying_key();
        let device_id = fingerprint_public_key(vk.as_bytes());
        Self {
            device_id,
            name,
            os: current_os().to_string(),
            signing_key,
        }
    }

    pub fn public_key_b64(&self) -> String {
        B64.encode(self.signing_key.verifying_key().as_bytes())
    }

    pub fn sign(&self, message: &[u8]) -> String {
        let sig: Signature = self.signing_key.sign(message);
        B64.encode(sig.to_bytes())
    }
}

pub fn fingerprint_public_key(pub_bytes: &[u8; 32]) -> String {
    let digest = Sha256::digest(pub_bytes);
    hex::encode(&digest[..8])
}

pub fn verify_signature(public_key_b64: &str, message: &[u8], signature_b64: &str) -> Result<()> {
    let pk_bytes = B64
        .decode(public_key_b64)
        .context("invalid base64 public key")?;
    let pk_arr: [u8; 32] = pk_bytes
        .try_into()
        .map_err(|_| anyhow!("public key must be 32 bytes"))?;
    let vk = VerifyingKey::from_bytes(&pk_arr).context("invalid ed25519 public key")?;

    let sig_bytes = B64
        .decode(signature_b64)
        .context("invalid base64 signature")?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| anyhow!("signature must be 64 bytes"))?;
    let sig = Signature::from_bytes(&sig_arr);
    vk.verify(message, &sig)
        .map_err(|_| anyhow!("signature verification failed"))
}

pub fn verify_device_id_matches_key(device_id: &str, public_key_b64: &str) -> Result<()> {
    let pk_bytes = B64
        .decode(public_key_b64)
        .context("invalid base64 public key")?;
    let pk_arr: [u8; 32] = pk_bytes
        .try_into()
        .map_err(|_| anyhow!("public key must be 32 bytes"))?;
    let expected = fingerprint_public_key(&pk_arr);
    if expected != device_id {
        return Err(anyhow!(
            "device_id mismatch: expected {expected}, got {device_id}"
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustPolicy {
    AutoAccept,
    Prompt,
    Block,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrustedPeer {
    pub device_id: String,
    pub name: String,
    pub public_key_b64: String,
    pub policy: TrustPolicy,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TrustStore {
    #[serde(skip)]
    path: Option<PathBuf>,
    pub peers: HashMap<String, TrustedPeer>,
}

impl TrustStore {
    pub fn load_or_create(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let mut store = Self {
            path: Some(dir.join("trusted_peers.json")),
            peers: HashMap::new(),
        };
        store.reload()?;
        Ok(store)
    }

    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Pick up policies another process saved. On error the current policies stay in effect.
    pub fn reload(&mut self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            // `load_or_create` made the directory, so a missing one doesn't mean "no policies".
            fs::metadata(dir).with_context(|| format!("failed to read {}", dir.display()))?;
        }
        let raw = crate::config::read_if_exists(path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        self.peers = match raw {
            Some(raw) => {
                serde_json::from_str::<Self>(&raw)
                    .with_context(|| format!("failed to parse {}", path.display()))?
                    .peers
            }
            None => HashMap::new(),
        };
        Ok(())
    }

    pub fn policy_for(&self, device_id: &str) -> Option<TrustPolicy> {
        self.peers.get(device_id).map(|p| p.policy)
    }

    pub fn set_peer(&mut self, peer: TrustedPeer) -> Result<()> {
        self.peers.insert(peer.device_id.clone(), peer);
        self.save()
    }

    pub fn list(&self) -> Vec<TrustedPeer> {
        let mut peers: Vec<TrustedPeer> = self.peers.values().cloned().collect();
        peers.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.device_id.cmp(&b.device_id))
        });
        peers
    }

    pub fn remove_peer(&mut self, device_id: &str) -> Result<bool> {
        let removed = self.peers.remove(device_id).is_some();
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    fn save(&self) -> Result<()> {
        if let Some(path) = &self.path {
            let json = serde_json::to_string_pretty(self)?;
            crate::config::write_atomic(path, &json)?;
        }
        Ok(())
    }
}

pub fn default_config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("TAILDROP_CONFIG_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("taildrop")
}

pub fn default_download_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("TAILDROP_DOWNLOAD_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    dirs::download_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Taildrop")
}

pub fn default_device_name() -> String {
    std::env::var("TAILDROP_DEVICE_NAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| format!("taildrop-{}", current_os()))
}

pub fn current_os() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "linux"
    }
    #[cfg(target_os = "macos")]
    {
        "macos"
    }
    #[cfg(target_os = "windows")]
    {
        "windows"
    }
    #[cfg(target_os = "android")]
    {
        "android"
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows",
        target_os = "android"
    )))]
    {
        "unknown"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_sign_and_verify_roundtrip() {
        let id = DeviceIdentity::ephemeral("test-box");
        let msg = b"hello taildrop";
        let sig = id.sign(msg);
        verify_signature(&id.public_key_b64(), msg, &sig).expect("valid signature");
        verify_device_id_matches_key(&id.device_id, &id.public_key_b64())
            .expect("matching device id");
        assert!(verify_signature(&id.public_key_b64(), b"tampered", &sig).is_err());
    }

    #[test]
    fn identity_persists_across_loads() {
        let tmp = tempfile::tempdir().unwrap();
        let a = DeviceIdentity::load_or_create(tmp.path(), Some("alpha".into())).unwrap();
        let b = DeviceIdentity::load_or_create(tmp.path(), None).unwrap();
        assert_eq!(a.device_id, b.device_id);
        assert_eq!(a.public_key_b64(), b.public_key_b64());
        assert_eq!(b.name, "alpha");
    }

    fn trusted_peer(device_id: &str, name: &str) -> TrustedPeer {
        TrustedPeer {
            device_id: device_id.into(),
            name: name.into(),
            public_key_b64: String::new(),
            policy: TrustPolicy::AutoAccept,
        }
    }

    #[test]
    fn trust_store_list_is_sorted_by_name_then_device_id() {
        let mut store = TrustStore::in_memory();
        store.set_peer(trusted_peer("d3", "zeta")).unwrap();
        store.set_peer(trusted_peer("d2", "alpha")).unwrap();
        store.set_peer(trusted_peer("d1", "Alpha")).unwrap();
        store.set_peer(trusted_peer("d0", "beta")).unwrap();

        let ids: Vec<String> = store.list().into_iter().map(|p| p.device_id).collect();
        assert_eq!(ids, vec!["d1", "d2", "d0", "d3"]);
    }

    #[test]
    fn trust_store_remove_peer_removes_and_persists() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = TrustStore::load_or_create(tmp.path()).unwrap();
        store.set_peer(trusted_peer("peer-a", "alpha")).unwrap();
        store.set_peer(trusted_peer("peer-b", "beta")).unwrap();

        assert!(store.remove_peer("peer-a").unwrap());
        assert!(!store.remove_peer("peer-a").unwrap());
        assert!(!store.remove_peer("missing").unwrap());
        assert_eq!(store.list().len(), 1);

        let reloaded = TrustStore::load_or_create(tmp.path()).unwrap();
        let ids: Vec<String> = reloaded.list().into_iter().map(|p| p.device_id).collect();
        assert_eq!(ids, vec!["peer-b"]);
    }
}
