use std::path::{Path, PathBuf};

use elastic_core::ClientMode;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClientConfig {
    pub server: String,
    pub client_id: String,
    pub repo_path: PathBuf,
    #[serde(default)]
    pub mode: ClientMode,
    #[serde(default)]
    pub callback_url: Option<String>,
    /// Host-side repository path when this client runs in local Docker.
    #[serde(default)]
    pub host_repo_path: Option<PathBuf>,
    #[serde(default)]
    pub cache_dir: Option<PathBuf>,
    #[serde(default = "default_heartbeat")]
    pub heartbeat_secs: u64,
}

fn default_heartbeat() -> u64 {
    30
}

impl ClientConfig {
    pub fn load(path: &Path) -> anyhow::Result<Option<Self>> {
        if !path.exists() {
            return Ok(None);
        }
        let text = std::fs::read_to_string(path)?;
        let mut config: ClientConfig = toml::from_str(&text)
            .map_err(|err| anyhow::anyhow!("parse config {}: {err}", path.display()))?;
        if config.repo_path.is_relative() {
            if let Some(parent) = path.parent() {
                config.repo_path = parent.join(&config.repo_path);
            }
        }
        if let Some(cache) = &config.cache_dir {
            if cache.is_relative() {
                if let Some(parent) = path.parent() {
                    config.cache_dir = Some(parent.join(cache));
                }
            }
        }
        if let Some(host) = &config.host_repo_path {
            if host.is_relative() {
                if let Some(parent) = path.parent() {
                    config.host_repo_path = Some(parent.join(host));
                }
            }
        }
        Ok(Some(config))
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = toml::to_string_pretty(self)?;
        std::fs::write(path, text)?;
        Ok(())
    }

    pub fn cache_root(&self) -> PathBuf {
        self.cache_dir
            .clone()
            .unwrap_or_else(|| self.repo_path.join(".elastic").join("cache"))
    }

    pub fn marker_root(&self) -> PathBuf {
        self.repo_path.join(".elastic").join("deps")
    }
}
