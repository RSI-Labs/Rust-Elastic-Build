#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use elastic_client::{ApiClient, ClientError};
use elastic_core::{
    ActionStatus, AddDependencyRequest, AddDependencyResponse, BuildProfile, ClientInfo,
    ClientMode, FetchMode, PackageInfo, RegisterClientRequest, RuntimeSettings, Target,
};
use elastic_server::Config;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tempfile::TempDir;

pub struct TestServer {
    pub server: elastic_server::RunningServer,
    pub api: ApiClient,
    pub http: reqwest::Client,
    pub dir: TempDir,
    pub base: String,
}

impl TestServer {
    pub async fn start() -> Self {
        Self::start_with(RuntimeSettings::default()).await
    }

    pub async fn start_with(mut settings: RuntimeSettings) -> Self {
        settings.gc_interval_secs = 0;
        settings.monitor_interval_secs = 0;
        settings.max_concurrent_actions = settings.max_concurrent_actions.max(1);
        settings.action_timeout_secs = settings.action_timeout_secs.max(30);
        if settings.log_limit_bytes == RuntimeSettings::default().log_limit_bytes {
            settings.log_limit_bytes = 4 * 1024 * 1024;
        }
        settings.log_keep_files = settings.log_keep_files.max(2);
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = Config::default();
        config.bind = "127.0.0.1".into();
        config.port = 0;
        config.data_dir = dir.path().join("data");
        config.settings = settings;
        config.worker_poll_ms = 20;
        let server = elastic_server::start(config).await.expect("start server");
        let base = server.url();
        let api = ApiClient::new(&base);
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap();
        Self {
            server,
            api,
            http,
            dir,
            base,
        }
    }

    pub async fn start_without_worker(mut settings: RuntimeSettings) -> Self {
        settings.gc_interval_secs = 0;
        settings.monitor_interval_secs = 0;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut config = Config::default();
        config.bind = "127.0.0.1".into();
        config.port = 0;
        config.data_dir = dir.path().join("data");
        config.settings = settings;
        config.start_local_worker = false;
        let server = elastic_server::start(config).await.expect("start server");
        let base = server.url();
        let api = ApiClient::new(&base);
        let http = reqwest::Client::new();
        Self {
            server,
            api,
            http,
            dir,
            base,
        }
    }

    pub async fn register(
        &self,
        client_id: &str,
        mode: ClientMode,
        repo: &Path,
        callback_url: Option<&str>,
    ) -> Result<ClientInfo, ClientError> {
        let request = RegisterClientRequest {
            client_id: client_id.to_string(),
            repo_path: repo.display().to_string(),
            mode,
            callback_url: callback_url.map(|value| value.to_string()),
            host_repo_path: None,
            os: None,
            arch: None,
            compiler_version: None,
            max_threads: Some(4),
        };
        self.api.register(&request).await
    }

    pub async fn publish(
        &self,
        name: &str,
        version: &str,
        source: &Path,
    ) -> Result<PackageInfo, ClientError> {
        let archive = elastic_core::create_tar_gz_from_dir(source).expect("pack source");
        self.api.publish_package(name, version, archive).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn add(
        &self,
        client_id: &str,
        name: &str,
        version: &str,
        optimization: Option<u8>,
        target: Option<Target>,
        pin: bool,
        fetch: FetchMode,
    ) -> Result<AddDependencyResponse, ClientError> {
        self.api
            .add_dependency(
                client_id,
                &AddDependencyRequest {
                    name: name.to_string(),
                    version: version.to_string(),
                    profile: Some(BuildProfile::Release),
                    optimization,
                    target,
                    pin,
                    fetch,
                },
            )
            .await
    }

    pub async fn add_and_wait(
        &self,
        client_id: &str,
        name: &str,
        version: &str,
        optimization: Option<u8>,
        target: Option<Target>,
        pin: bool,
    ) -> anyhow::Result<AddDependencyResponse> {
        let target_value = target.clone();
        let first = self
            .add(
                client_id,
                name,
                version,
                optimization,
                target,
                pin,
                FetchMode::Both,
            )
            .await?;
        for action in &first.actions {
            let finished =
                elastic_client::client::wait_for_action(&self.api, &action.id, 30).await?;
            if finished.status != ActionStatus::Succeeded {
                anyhow::bail!(
                    "action {} failed: {}",
                    finished.id,
                    finished.error.unwrap_or_default()
                );
            }
        }
        let second = self
            .add(
                client_id,
                name,
                version,
                optimization,
                target_value,
                pin,
                FetchMode::Both,
            )
            .await?;
        Ok(second)
    }

    pub async fn get_json<T: DeserializeOwned>(&self, path: &str) -> anyhow::Result<T> {
        let response = self
            .http
            .get(format!("{}{}", self.base, path))
            .send()
            .await?;
        anyhow::ensure!(
            response.status().is_success(),
            "GET {path} returned {}: {}",
            response.status(),
            response.text().await.unwrap_or_default()
        );
        Ok(response.json().await?)
    }

    pub async fn raw_get(&self, path: &str) -> anyhow::Result<reqwest::Response> {
        Ok(self
            .http
            .get(format!("{}{}", self.base, path))
            .send()
            .await?)
    }

    pub async fn patch_settings(&self, patch: Value) -> anyhow::Result<RuntimeSettings> {
        let response = self
            .http
            .patch(format!("{}/api/v1/settings", self.base))
            .json(&patch)
            .send()
            .await?;
        anyhow::ensure!(
            response.status().is_success(),
            "settings patch failed: {}",
            response.text().await.unwrap_or_default()
        );
        Ok(response.json().await?)
    }

    pub async fn run_gc(&self, reason: &str) -> anyhow::Result<Value> {
        let response = self
            .http
            .post(format!("{}/api/v1/gc", self.base))
            .json(&json!({ "reason": reason }))
            .send()
            .await?;
        anyhow::ensure!(
            response.status().is_success(),
            "gc failed: {}",
            response.text().await.unwrap_or_default()
        );
        Ok(response.json().await?)
    }

    pub async fn artifact(&self, id: &str) -> anyhow::Result<Value> {
        self.get_json(&format!("/api/v1/artifacts/{id}")).await
    }

    pub async fn dependency_artifacts(&self, client_id: &str) -> anyhow::Result<Vec<Value>> {
        let refs = self
            .api
            .list_dependencies(client_id)
            .await
            .map_err(anyhow::Error::from)?;
        let mut artifacts = Vec::new();
        for reference in refs {
            for artifact in reference.artifacts {
                artifacts.push(serde_json::to_value(artifact)?);
            }
        }
        Ok(artifacts)
    }
}

pub struct BuildSpec {
    pub script: String,
    pub outputs: Vec<String>,
    pub rebuild_cost_ms: Option<u64>,
}

impl BuildSpec {
    pub fn new(script: impl Into<String>, outputs: &[&str]) -> Self {
        Self {
            script: script.into(),
            outputs: outputs.iter().map(|value| value.to_string()).collect(),
            rebuild_cost_ms: None,
        }
    }
}

pub fn make_package(
    root: &Path,
    name: &str,
    version: &str,
    build: Option<BuildSpec>,
    dependencies: &[(&str, &str)],
) -> PathBuf {
    let directory = root.join(format!("pkg-{name}-{version}"));
    std::fs::create_dir_all(directory.join("src")).unwrap();
    std::fs::write(
        directory.join("src/main.c"),
        format!("int {name}_version = 1; /* {version} */\n"),
    )
    .unwrap();
    let mut manifest = format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\n\n");
    if let Some(build) = &build {
        manifest.push_str("[build]\ncommand = \"sh build.sh\"\noutputs = [");
        manifest.push_str(
            &build
                .outputs
                .iter()
                .map(|output| format!("\"{output}\""))
                .collect::<Vec<_>>()
                .join(", "),
        );
        manifest.push_str("]\n");
        if let Some(cost) = build.rebuild_cost_ms {
            manifest.push_str(&format!("rebuild_cost_ms = {cost}\n"));
        }
        manifest.push('\n');
        std::fs::write(directory.join("build.sh"), &build.script).unwrap();
    }
    if !dependencies.is_empty() {
        manifest.push_str("[dependencies]\n");
        for (dep_name, dep_version) in dependencies {
            manifest.push_str(&format!("\"{dep_name}\" = \"{dep_version}\"\n"));
        }
        manifest.push('\n');
    }
    std::fs::write(directory.join("elastic.toml"), manifest).unwrap();
    directory
}

pub fn extract_artifact(bytes: &[u8]) -> (TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    elastic_core::extract_tar_gz(bytes, temp.path()).unwrap();
    let path = temp.path().to_path_buf();
    (temp, path)
}
