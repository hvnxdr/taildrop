use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::DEFAULT_PORT;
use crate::identity::default_download_dir;

/// Persistent CLI/node configuration stored in `<config_dir>/config.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_accept: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_peer: Option<String>,
    #[serde(default)]
    pub cli: CliConfig,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

/// Supported configuration keys and their descriptions.
pub const CONFIG_KEYS: &[(&str, &str)] = &[
    ("port", "Default listening and target port (u16)"),
    ("download_dir", "Default directory for received files"),
    (
        "auto_accept",
        "Auto-accept incoming offers by default (true|false)",
    ),
    ("default_peer", "Default target peer when omitted"),
    (
        "cli.format",
        "Default output format (auto|table|json|ndjson|plain)",
    ),
    ("cli.color", "ANSI color mode (auto|always|never)"),
];

impl AppConfig {
    pub fn path(config_dir: &Path) -> PathBuf {
        config_dir.join("config.toml")
    }

    pub fn load(config_dir: &Path) -> Result<Self> {
        let path = Self::path(config_dir);
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        toml::from_str(&raw).with_context(|| format!("failed to parse {}", path.display()))
    }

    pub fn save(&self, config_dir: &Path) -> Result<()> {
        fs::create_dir_all(config_dir)
            .with_context(|| format!("failed to create {}", config_dir.display()))?;
        let path = Self::path(config_dir);
        let content = toml::to_string_pretty(self).context("failed to serialize config")?;
        fs::write(&path, content).with_context(|| format!("failed to write {}", path.display()))
    }

    pub fn effective_port(&self) -> u16 {
        std::env::var("TAILDROP_PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|&p| p > 0)
            .or(self.port.filter(|&p| p > 0))
            .unwrap_or(DEFAULT_PORT)
    }

    pub fn effective_download_dir(&self) -> PathBuf {
        if let Some(dir) = std::env::var_os("TAILDROP_DOWNLOAD_DIR")
            && !dir.is_empty()
        {
            return PathBuf::from(dir);
        }
        self.download_dir
            .clone()
            .unwrap_or_else(default_download_dir)
    }

    pub fn effective_auto_accept(&self) -> bool {
        std::env::var("TAILDROP_AUTO_ACCEPT")
            .ok()
            .and_then(|v| parse_bool(&v))
            .or(self.auto_accept)
            .unwrap_or(true)
    }

    pub fn effective_default_peer(&self) -> Option<String> {
        std::env::var("TAILDROP_DEFAULT_PEER")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.default_peer.clone())
    }

    pub fn get(&self, key: &str) -> Result<Option<String>> {
        match key {
            "port" => Ok(self.port.map(|p| p.to_string())),
            "download_dir" => Ok(self.download_dir.as_ref().map(|p| p.display().to_string())),
            "auto_accept" => Ok(self.auto_accept.map(|b| b.to_string())),
            "default_peer" => Ok(self.default_peer.clone()),
            "cli.format" => Ok(self.cli.format.clone()),
            "cli.color" => Ok(self.cli.color.clone()),
            _ => bail!(
                "unknown config key '{key}' (valid keys: {})",
                valid_keys_csv()
            ),
        }
    }

    pub fn set(&mut self, key: &str, value: &str) -> Result<()> {
        match key {
            "port" => {
                let port: u16 = value
                    .parse()
                    .map_err(|_| anyhow!("invalid port '{value}' (expected 1..=65535)"))?;
                if port == 0 {
                    bail!("port must be between 1 and 65535");
                }
                self.port = Some(port);
            }
            "download_dir" => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    bail!("download_dir cannot be empty");
                }
                self.download_dir = Some(PathBuf::from(trimmed));
            }
            "auto_accept" => {
                let parsed = parse_bool(value)
                    .ok_or_else(|| anyhow!("invalid boolean '{value}' (expected true or false)"))?;
                self.auto_accept = Some(parsed);
            }
            "default_peer" => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    bail!("default_peer cannot be empty");
                }
                self.default_peer = Some(trimmed.to_string());
            }
            "cli.format" => {
                let v = value.trim().to_lowercase();
                if !matches!(v.as_str(), "auto" | "table" | "json" | "ndjson" | "plain") {
                    bail!("invalid cli.format '{value}' (expected auto|table|json|ndjson|plain)");
                }
                self.cli.format = Some(v);
            }
            "cli.color" => {
                let v = value.trim().to_lowercase();
                if !matches!(v.as_str(), "auto" | "always" | "never") {
                    bail!("invalid cli.color '{value}' (expected auto|always|never)");
                }
                self.cli.color = Some(v);
            }
            _ => bail!(
                "unknown config key '{key}' (valid keys: {})",
                valid_keys_csv()
            ),
        }
        Ok(())
    }

    pub fn unset(&mut self, key: &str) -> Result<()> {
        match key {
            "port" => self.port = None,
            "download_dir" => self.download_dir = None,
            "auto_accept" => self.auto_accept = None,
            "default_peer" => self.default_peer = None,
            "cli.format" => self.cli.format = None,
            "cli.color" => self.cli.color = None,
            _ => bail!(
                "unknown config key '{key}' (valid keys: {})",
                valid_keys_csv()
            ),
        }
        Ok(())
    }

    pub fn entries(&self) -> Vec<ConfigEntry> {
        vec![
            ConfigEntry {
                key: "port".into(),
                value: self.port.map(|p| p.to_string()),
                effective: self.effective_port().to_string(),
            },
            ConfigEntry {
                key: "download_dir".into(),
                value: self.download_dir.as_ref().map(|p| p.display().to_string()),
                effective: self.effective_download_dir().display().to_string(),
            },
            ConfigEntry {
                key: "auto_accept".into(),
                value: self.auto_accept.map(|b| b.to_string()),
                effective: self.effective_auto_accept().to_string(),
            },
            ConfigEntry {
                key: "default_peer".into(),
                value: self.default_peer.clone(),
                effective: self.effective_default_peer().unwrap_or_default(),
            },
            ConfigEntry {
                key: "cli.format".into(),
                value: self.cli.format.clone(),
                effective: self
                    .cli
                    .format
                    .clone()
                    .unwrap_or_else(|| "auto".to_string()),
            },
            ConfigEntry {
                key: "cli.color".into(),
                value: self.cli.color.clone(),
                effective: self.cli.color.clone().unwrap_or_else(|| "auto".to_string()),
            },
        ]
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigEntry {
    pub key: String,
    pub value: Option<String>,
    pub effective: String,
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn valid_keys_csv() -> String {
    CONFIG_KEYS
        .iter()
        .map(|(k, _)| *k)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip_and_mutations() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load(tmp.path()).unwrap();
        assert_eq!(cfg, AppConfig::default());

        cfg.set("port", "8443").unwrap();
        cfg.set("auto_accept", "false").unwrap();
        cfg.set("default_peer", "pixel-9").unwrap();
        cfg.set("cli.format", "json").unwrap();
        cfg.set("cli.color", "never").unwrap();
        cfg.save(tmp.path()).unwrap();

        let reloaded = AppConfig::load(tmp.path()).unwrap();
        assert_eq!(reloaded, cfg);
        assert_eq!(reloaded.get("port").unwrap().as_deref(), Some("8443"));
        assert_eq!(reloaded.get("cli.format").unwrap().as_deref(), Some("json"));

        let mut cfg = reloaded;
        cfg.unset("default_peer").unwrap();
        assert_eq!(cfg.get("default_peer").unwrap(), None);
        assert!(cfg.set("port", "0").is_err());
        assert!(cfg.set("cli.format", "xml").is_err());
        assert!(cfg.get("nonexistent").is_err());
    }
}
