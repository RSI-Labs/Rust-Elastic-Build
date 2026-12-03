use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use elastic_core::{now_ms, ArtifactInfo, EventRecord, RuntimeSettings, SettingsPatch};
use serde_json::{json, Value};
use std::sync::RwLock;

use tokio::sync::Mutex;

use crate::config::Config;
use crate::db::{ArtifactRecord, Db};
use crate::error::ApiError;
use crate::events::EventLog;
use crate::metrics::Metrics;
use crate::store::Store;

const SETTINGS_KEY: &str = "runtime_settings";

#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub store: Store,
    pub config: Arc<Config>,
    pub settings: Arc<RwLock<RuntimeSettings>>,
    pub events: Arc<EventLog>,
    pub metrics: Arc<Metrics>,
    pub http: reqwest::Client,
    pub started_at: u64,
    /// Alert codes that were already delivered, used to avoid webhook spam.
    pub notified_alerts: Arc<Mutex<HashSet<String>>>,
}

impl AppState {
    pub async fn initialize(config: Config, http: reqwest::Client) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&config.data_dir)?;
        let db = Db::open(&config.database_path(), 16)?;
        let store = Store::open(config.blob_path())?;

        let settings = match db.load_setting_json(SETTINGS_KEY)? {
            Some(value) => serde_json::from_value::<RuntimeSettings>(value)
                .unwrap_or_else(|_| config.settings.clone()),
            None => {
                db.save_setting_json(SETTINGS_KEY, &serde_json::to_value(&config.settings)?)?;
                config.settings.clone()
            }
        };

        let events = EventLog::open(
            config.log_directory(),
            crate::events::LogLimits {
                limit_bytes: settings.log_limit_bytes,
                keep_files: settings.log_keep_files,
            },
            db.clone(),
        )?;

        let state = Self {
            db,
            store,
            config: Arc::new(config),
            settings: Arc::new(RwLock::new(settings)),
            events: Arc::new(events),
            metrics: Arc::new(Metrics::default()),
            http,
            started_at: now_ms(),
            notified_alerts: Arc::new(Mutex::new(HashSet::new())),
        };
        state.log("server", "server initialized", json!({}));
        Ok(state)
    }

    pub fn settings_snapshot(&self) -> RuntimeSettings {
        self.settings
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    pub fn patch_settings(&self, patch: SettingsPatch) -> Result<RuntimeSettings, ApiError> {
        let mut settings = self
            .settings
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(value) = patch.cache_limit_bytes {
            settings.cache_limit_bytes = value;
        }
        if let Some(value) = patch.trash_enabled {
            settings.trash_enabled = value;
        }
        if let Some(value) = patch.trash_limit_bytes {
            settings.trash_limit_bytes = value;
        }
        if let Some(value) = patch.trash_retention_secs {
            settings.trash_retention_secs = value;
        }
        if let Some(value) = patch.pin_enabled {
            settings.pin_enabled = value;
        }
        if let Some(value) = patch.default_build_profile {
            settings.default_build_profile = value;
        }
        if let Some(value) = patch.default_optimization {
            if value > 3 {
                return Err(ApiError::bad_request(
                    "default_optimization must be between 0 and 3",
                ));
            }
            settings.default_optimization = value;
        }
        if let Some(value) = patch.max_concurrent_actions {
            if value == 0 {
                return Err(ApiError::bad_request(
                    "max_concurrent_actions must be greater than zero",
                ));
            }
            settings.max_concurrent_actions = value;
        }
        if let Some(value) = patch.log_limit_bytes {
            settings.log_limit_bytes = value;
        }
        if let Some(value) = patch.log_keep_files {
            if value == 0 {
                return Err(ApiError::bad_request(
                    "log_keep_files must be greater than zero",
                ));
            }
            settings.log_keep_files = value;
        }
        if let Some(value) = patch.download_policy {
            settings.download_policy = value;
        }
        if let Some(value) = patch.client_timeout_secs {
            if value == 0 {
                return Err(ApiError::bad_request(
                    "client_timeout_secs must be greater than zero",
                ));
            }
            settings.client_timeout_secs = value;
        }
        if let Some(value) = patch.action_timeout_secs {
            if value == 0 {
                return Err(ApiError::bad_request(
                    "action_timeout_secs must be greater than zero",
                ));
            }
            settings.action_timeout_secs = value;
        }
        if let Some(value) = patch.max_action_retries {
            settings.max_action_retries = value;
        }
        if let Some(value) = patch.gc_interval_secs {
            settings.gc_interval_secs = value;
        }
        if let Some(value) = patch.monitor_interval_secs {
            settings.monitor_interval_secs = value;
        }
        if let Some(value) = patch.alert_cache_percent {
            if value > 100 {
                return Err(ApiError::bad_request("alert_cache_percent must be <= 100"));
            }
            settings.alert_cache_percent = value;
        }
        if let Some(value) = patch.webhook_url {
            settings.webhook_url = if value.trim().is_empty() {
                None
            } else {
                Some(value)
            };
        }

        self.db
            .save_setting_json(
                SETTINGS_KEY,
                &serde_json::to_value(&*settings)
                    .map_err(|err| ApiError::internal(err.to_string()))?,
            )
            .map_err(|err| ApiError::db("save settings", err))?;
        self.events
            .set_limits(settings.log_limit_bytes, settings.log_keep_files);
        let snapshot = settings.clone();
        drop(settings);
        self.log(
            "settings",
            "runtime settings updated",
            serde_json::to_value(&snapshot).unwrap_or(Value::Null),
        );
        Ok(snapshot)
    }

    pub fn log(
        &self,
        kind: &str,
        message: impl Into<String>,
        details: Value,
    ) -> Option<EventRecord> {
        match self.events.log(kind, message, details) {
            Ok(record) => Some(record),
            Err(err) => {
                tracing::warn!("failed to write event log: {err}");
                None
            }
        }
    }

    pub fn artifact_info(&self, record: &ArtifactRecord) -> ArtifactInfo {
        let mut info = record.info.clone();
        if record.blob.is_some()
            && matches!(
                info.state,
                elastic_core::ArtifactState::Live | elastic_core::ArtifactState::Trash
            )
        {
            info.download_url = Some(format!("/api/v1/artifacts/{}/download", info.id));
        }
        info
    }

    pub fn artifact_records_to_infos(&self, records: &[ArtifactRecord]) -> Vec<ArtifactInfo> {
        records
            .iter()
            .map(|record| self.artifact_info(record))
            .collect()
    }

    pub fn blobs_dir(&self) -> &Path {
        self.store.root()
    }
}
