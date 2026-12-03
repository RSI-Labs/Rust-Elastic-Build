use std::path::{Path, PathBuf};

use elastic_core::RuntimeSettings;
use serde::{Deserialize, Serialize};

fn default_bind() -> String {
    "127.0.0.1".to_string()
}

fn default_port() -> u16 {
    7878
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("elastic-data")
}

fn default_true() -> bool {
    true
}

fn default_worker_poll_ms() -> u64 {
    100
}

/// Server configuration.  Every runtime setting can be overridden from the
/// dashboard after startup; the values here are the initial defaults used for
/// a fresh database.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_bind")]
    pub bind: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    #[serde(default)]
    pub db_path: Option<PathBuf>,
    #[serde(default)]
    pub store_path: Option<PathBuf>,
    #[serde(default)]
    pub log_path: Option<PathBuf>,
    #[serde(default = "default_true")]
    pub start_local_worker: bool,
    #[serde(default = "default_worker_poll_ms")]
    pub worker_poll_ms: u64,
    #[serde(default)]
    pub settings: RuntimeSettings,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: default_bind(),
            port: default_port(),
            data_dir: default_data_dir(),
            db_path: None,
            store_path: None,
            log_path: None,
            start_local_worker: true,
            worker_poll_ms: default_worker_poll_ms(),
            settings: RuntimeSettings::default(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|err| anyhow::anyhow!("read config {}: {err}", path.display()))?;
        let mut config: Config = toml::from_str(&text)
            .map_err(|err| anyhow::anyhow!("parse config {}: {err}", path.display()))?;
        let base = path.parent().unwrap_or_else(|| Path::new("."));
        if config.data_dir.is_relative() {
            config.data_dir = base.join(&config.data_dir);
        }
        for field in [
            &mut config.db_path,
            &mut config.store_path,
            &mut config.log_path,
        ] {
            if let Some(value) = field {
                if value.is_relative() {
                    *value = base.join(&*value);
                }
            }
        }
        config.apply_env();
        Ok(config)
    }

    fn apply_env(&mut self) {
        if let Ok(value) = std::env::var("ELASTIC_BIND") {
            self.bind = value;
        }
        if let Ok(value) = std::env::var("ELASTIC_PORT") {
            if let Ok(port) = value.parse() {
                self.port = port;
            }
        }
        if let Ok(value) = std::env::var("ELASTIC_DATA_DIR") {
            self.data_dir = PathBuf::from(value);
        }
        if let Ok(value) = std::env::var("ELASTIC_DB_PATH") {
            self.db_path = Some(PathBuf::from(value));
        }
        if let Ok(value) = std::env::var("ELASTIC_STORE_PATH") {
            self.store_path = Some(PathBuf::from(value));
        }
        if let Ok(value) = std::env::var("ELASTIC_LOG_PATH") {
            self.log_path = Some(PathBuf::from(value));
        }
    }

    pub fn database_path(&self) -> PathBuf {
        self.db_path
            .clone()
            .unwrap_or_else(|| self.data_dir.join("server.db"))
    }

    pub fn blob_path(&self) -> PathBuf {
        self.store_path
            .clone()
            .unwrap_or_else(|| self.data_dir.join("store"))
    }

    pub fn log_directory(&self) -> PathBuf {
        self.log_path
            .clone()
            .unwrap_or_else(|| self.data_dir.join("logs"))
    }

    pub fn listen_address(&self) -> String {
        if self.bind.contains(':') && !self.bind.starts_with('[') {
            format!("[{}]:{}", self.bind, self.port)
        } else {
            format!("{}:{}", self.bind, self.port)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_parallelism_uses_all_cpu_threads() {
        let config: Config = toml::from_str("[settings]\ncache_limit_bytes = 1\n").unwrap();
        assert_eq!(
            config.settings.max_concurrent_actions,
            elastic_core::default_max_concurrent_actions()
        );
        assert_eq!(
            config.settings.default_build_profile,
            elastic_core::BuildProfile::Release
        );
        assert_eq!(config.settings.default_optimization, 3);
    }

    #[test]
    fn parses_nested_settings() {
        let config: Config = toml::from_str(
            r#"
bind = "0.0.0.0"
port = 9000
data_dir = "/tmp/elastic"

[settings]
cache_limit_bytes = 1234
trash_enabled = false
pin_enabled = true
default_optimization = 3
max_concurrent_actions = 2
log_limit_bytes = 4096
download_policy = "local_platform"
webhook_url = "http://localhost:9999/hook"
"#,
        )
        .unwrap();
        assert_eq!(config.port, 9000);
        assert_eq!(config.settings.cache_limit_bytes, 1234);
        assert!(!config.settings.trash_enabled);
        assert_eq!(config.settings.default_optimization, 3);
        assert_eq!(
            config.settings.download_policy,
            elastic_core::DownloadPolicy::LocalPlatform
        );
        assert_eq!(
            config.database_path(),
            PathBuf::from("/tmp/elastic/server.db")
        );
    }
}
