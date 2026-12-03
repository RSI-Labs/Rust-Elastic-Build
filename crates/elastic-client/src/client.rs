use std::path::Path;
use std::time::{Duration, Instant};

use elastic_core::{
    now_ms, ActionStatus, AddDependencyRequest, AddDependencyResponse, ArtifactInfo, BuildProfile,
    CacheEntryQuery, CacheLookupRequest, DependencyInfo, DependencyMarker, FetchMode, Manifest,
    PackageInfo, RegisterClientRequest, ScanResult, Target,
};
use serde_json::json;

use crate::api::{ApiClient, ClientError};
use crate::cache::{LocalBuild, LocalCache};
use crate::config::ClientConfig;
use crate::marker::MarkerStore;

#[derive(Clone, Debug)]
pub struct AddOptions {
    pub profile: BuildProfile,
    pub optimization: Option<u8>,
    pub target: Option<Target>,
    pub pin: bool,
    pub fetch: FetchMode,
    pub timeout_secs: u64,
}

impl Default for AddOptions {
    fn default() -> Self {
        Self {
            profile: BuildProfile::Release,
            optimization: None,
            target: None,
            pin: false,
            fetch: FetchMode::Both,
            timeout_secs: 120,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AddedDependency {
    pub dependency: DependencyInfo,
    pub marker: DependencyMarker,
    pub downloaded: Vec<String>,
}

#[derive(Clone)]
pub struct ElasticClient {
    pub config: ClientConfig,
    pub api: ApiClient,
    pub cache: LocalCache,
    pub markers: MarkerStore,
}

impl ElasticClient {
    pub fn new(config: ClientConfig) -> anyhow::Result<Self> {
        let api = ApiClient::new(&config.server);
        let cache = LocalCache::open(config.cache_root())?;
        let markers = MarkerStore::new(&config.repo_path);
        Ok(Self {
            config,
            api,
            cache,
            markers,
        })
    }

    pub async fn register(&self) -> anyhow::Result<elastic_core::ClientInfo> {
        let request = RegisterClientRequest {
            client_id: self.config.client_id.clone(),
            repo_path: self.config.repo_path.display().to_string(),
            mode: self.config.mode,
            callback_url: self.config.callback_url.clone(),
            host_repo_path: self
                .config
                .host_repo_path
                .as_ref()
                .map(|path| path.display().to_string()),
            os: Some(std::env::consts::OS.to_string()),
            arch: Some(std::env::consts::ARCH.to_string()),
            compiler_version: Some(elastic_core::DEFAULT_COMPILER_VERSION.to_string()),
            max_threads: None,
        };
        Ok(self.api.register(&request).await?)
    }

    pub async fn heartbeat(&self) -> anyhow::Result<elastic_core::ClientInfo> {
        Ok(self.api.heartbeat(&self.config.client_id).await?)
    }

    pub fn target(&self, target: Option<Target>) -> Target {
        target.unwrap_or_else(Target::local)
    }

    pub async fn add(
        &self,
        name: &str,
        version: &str,
        source: Option<&Path>,
        options: &AddOptions,
    ) -> anyhow::Result<AddedDependency> {
        if let Some(source) = source {
            let archive = elastic_core::create_tar_gz_from_dir(source)?;
            let _package: PackageInfo = self.api.publish_package(name, version, archive).await?;
        }
        let target = self.target(options.target.clone());
        let request = AddDependencyRequest {
            name: name.to_string(),
            version: version.to_string(),
            profile: Some(options.profile),
            optimization: options.optimization,
            target: Some(target.clone()),
            pin: options.pin,
            fetch: options.fetch,
        };
        let response = self
            .api
            .add_dependency(&self.config.client_id, &request)
            .await?;
        self.wait_for_actions(&response.actions, options.timeout_secs)
            .await?;
        let final_response = if response.actions.is_empty() {
            response
        } else {
            self.api
                .add_dependency(&self.config.client_id, &request)
                .await?
        };
        if final_response.dependency.state == "failed" {
            anyhow::bail!(
                "build failed for {}@{}",
                final_response.dependency.name,
                final_response.dependency.version
            );
        }
        let mut downloaded = Vec::new();
        let mut binary_artifact_id = None;
        let mut source_artifact_id = None;
        if let Some(source) = &final_response.dependency.source {
            source_artifact_id = Some(source.id.clone());
            if options.fetch.wants_source() {
                self.download_into_cache(source).await?;
                downloaded.push(source.id.clone());
            }
        }
        if let Some(binary) = &final_response.dependency.binary {
            binary_artifact_id = Some(binary.id.clone());
            if options.fetch.wants_binary() {
                self.download_into_cache(binary).await?;
                downloaded.push(binary.id.clone());
            }
        }
        let marker = DependencyMarker {
            name: final_response.dependency.name.clone(),
            version: final_response.dependency.version.clone(),
            module_checksum: final_response.dependency.module_checksum.clone(),
            profile: final_response.dependency.profile,
            optimization: final_response.dependency.optimization,
            target: final_response.dependency.target.clone(),
            source_artifact_id,
            binary_artifact_id,
            updated_at: now_ms(),
        };
        self.markers.write(&marker)?;
        Ok(AddedDependency {
            dependency: final_response.dependency,
            marker,
            downloaded,
        })
    }

    pub async fn remove(&self, name: &str, version: &str) -> anyhow::Result<usize> {
        // Drop this client's reverse-map locations for the dependency before
        // removing the references, so the server can collect immediately.
        if let Ok(references) = self.api.list_dependencies(&self.config.client_id).await {
            for reference in references
                .iter()
                .filter(|reference| reference.name == name && reference.version == version)
            {
                for artifact in &reference.artifacts {
                    let _ = self
                        .api
                        .remove_locations(&artifact.id, &self.config.client_id)
                        .await;
                }
            }
        }
        let response = self
            .api
            .remove_dependency(&self.config.client_id, name, version)
            .await?;
        self.markers.remove(name, version)?;
        Ok(response.removed_refs)
    }

    pub async fn fetch(
        &self,
        name: &str,
        version: &str,
        options: &AddOptions,
    ) -> anyhow::Result<AddedDependency> {
        self.add(name, version, None, options).await
    }

    pub async fn list(&self) -> anyhow::Result<Vec<DependencyInfo>> {
        let refs = self.api.list_dependencies(&self.config.client_id).await?;
        Ok(refs
            .into_iter()
            .map(|reference| {
                let source = reference
                    .artifacts
                    .iter()
                    .find(|artifact| artifact.kind == elastic_core::ArtifactKind::Source)
                    .cloned();
                let binary = reference
                    .artifacts
                    .iter()
                    .find(|artifact| artifact.kind == elastic_core::ArtifactKind::Binary)
                    .cloned();
                let profile = binary
                    .as_ref()
                    .or(source.as_ref())
                    .map(|artifact| artifact.profile)
                    .unwrap_or(BuildProfile::Release);
                let optimization = binary
                    .as_ref()
                    .map(|artifact| artifact.optimization)
                    .unwrap_or(0);
                let target = binary
                    .as_ref()
                    .map(|artifact| artifact.target.clone())
                    .unwrap_or_else(Target::local);
                DependencyInfo {
                    name: reference.name,
                    version: reference.version,
                    module_checksum: reference.module_checksum.unwrap_or_default(),
                    profile,
                    optimization,
                    target,
                    source,
                    binary,
                    state: "registered".into(),
                    action_id: None,
                    pinned: false,
                }
            })
            .collect())
    }

    pub async fn scan(&self) -> anyhow::Result<ScanResult> {
        Ok(self.api.scan(&self.config.client_id).await?)
    }

    pub async fn destroy(&self) -> anyhow::Result<serde_json::Value> {
        let result = self.api.destroy_client(&self.config.client_id).await?;
        let _ = self.markers.clear();
        Ok(result)
    }

    pub async fn report_location(
        &self,
        artifact_id: &str,
        path: &std::path::Path,
        checksum: Option<String>,
    ) -> anyhow::Result<Vec<elastic_core::ArtifactLocation>> {
        Ok(self
            .api
            .report_locations(
                artifact_id,
                &elastic_core::ReportLocationsRequest {
                    client_id: self.config.client_id.clone(),
                    locations: vec![elastic_core::LocationReport {
                        path: path.display().to_string(),
                        checksum,
                    }],
                },
            )
            .await?)
    }

    pub async fn locations(
        &self,
        artifact_id: &str,
    ) -> anyhow::Result<Vec<elastic_core::ArtifactLocation>> {
        Ok(self.api.list_locations(artifact_id).await?)
    }

    pub async fn pin(&self, artifact_id: &str) -> anyhow::Result<elastic_core::PinResponse> {
        Ok(self.api.pin(artifact_id, &self.config.client_id).await?)
    }

    pub async fn unpin(&self, artifact_id: &str) -> anyhow::Result<elastic_core::PinResponse> {
        Ok(self.api.unpin(artifact_id, &self.config.client_id).await?)
    }

    pub async fn cache_lookup(
        &self,
        unit: elastic_core::CacheUnit,
        namespace: &str,
        hash: &str,
        profile: BuildProfile,
        optimization: Option<u8>,
        target: Option<Target>,
    ) -> anyhow::Result<Option<ArtifactInfo>> {
        let request = CacheLookupRequest {
            unit,
            namespace: namespace.to_string(),
            hash: hash.to_string(),
            profile: Some(profile),
            optimization,
            target,
            client_id: Some(self.config.client_id.clone()),
            lease_secs: Some(60),
        };
        match self.api.cache_lookup(&request).await {
            Ok(artifact) => Ok(Some(artifact)),
            Err(err) if err.code.as_deref() == Some("cache_miss") || err.status == Some(404) => {
                Ok(None)
            }
            Err(err) => Err(err.into()),
        }
    }

    pub async fn cache_put(
        &self,
        unit: elastic_core::CacheUnit,
        namespace: &str,
        hash: &str,
        profile: BuildProfile,
        optimization: Option<u8>,
        target: Option<Target>,
        bytes: Vec<u8>,
    ) -> anyhow::Result<ArtifactInfo> {
        let query = CacheEntryQuery {
            unit,
            namespace: namespace.to_string(),
            hash: hash.to_string(),
            profile: Some(profile),
            optimization,
            os: target.as_ref().map(|target| target.os.clone()),
            arch: target.as_ref().map(|target| target.arch.clone()),
            compiler_version: target
                .as_ref()
                .map(|target| target.compiler_version.clone()),
            rebuild_cost_ms: None,
            client_id: Some(self.config.client_id.clone()),
        };
        Ok(self.api.cache_store(&query, bytes).await?)
    }

    /// Fully local compilation.  No server is contacted; source and outputs
    /// are stored in the local cache and a marker is written for the repo.
    pub fn add_local(
        &self,
        name: &str,
        version: &str,
        source: &Path,
        options: &AddOptions,
    ) -> anyhow::Result<LocalBuild> {
        let target = self.target(options.target.clone());
        let optimization = options.optimization.unwrap_or(3);
        let build =
            self.cache
                .build_local(source, options.profile, optimization, target.clone())?;
        if let Some(manifest) = Manifest::load(source)? {
            if let Some(package) = manifest.package {
                if package.name != name || package.version != version {
                    anyhow::bail!(
                        "manifest declares {}@{} but command uses {}@{}",
                        package.name,
                        package.version,
                        name,
                        version
                    );
                }
            }
        }
        let marker = DependencyMarker {
            name: name.to_string(),
            version: version.to_string(),
            module_checksum: build.module_checksum.clone(),
            profile: options.profile,
            optimization,
            target,
            source_artifact_id: Some(build.source_artifact_id.clone()),
            binary_artifact_id: build.binary_artifact_id.clone(),
            updated_at: now_ms(),
        };
        self.markers.write(&marker)?;
        Ok(build)
    }

    async fn download_into_cache(&self, artifact: &ArtifactInfo) -> anyhow::Result<()> {
        if !self.cache.has(&artifact.id) {
            let bytes = self.api.download_artifact(&artifact.id).await?;
            self.cache.store(&artifact.id, &bytes)?;
            self.cache.write_metadata(
                &artifact.id,
                &json!({
                    "artifact_id": artifact.id,
                    "kind": artifact.kind,
                    "profile": artifact.profile,
                    "optimization": artifact.optimization,
                    "target": artifact.target,
                    "module_checksum": artifact.module_checksum,
                    "metadata": artifact.metadata,
                }),
            )?;
        }
        // Tell the server where this artifact materialized on disk.  This is
        // what lets the reverse map decide when an old binary is no longer in
        // use.  Failure is non-fatal for the dependency operation itself.
        let path = self.cache.artifact_path(&artifact.id);
        let checksum = elastic_core::compute_file_checksum(&path).ok();
        let _ = self.report_location(&artifact.id, &path, checksum).await;
        Ok(())
    }

    async fn wait_for_actions(
        &self,
        actions: &[elastic_core::ActionInfo],
        timeout_secs: u64,
    ) -> anyhow::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
        for action in actions {
            loop {
                let current = self.api.get_action(&action.id).await?;
                match current.status {
                    ActionStatus::Succeeded => break,
                    ActionStatus::Failed | ActionStatus::Cancelled => {
                        anyhow::bail!(
                            "action {} {}: {}",
                            current.id,
                            current.status.as_str(),
                            current.error.unwrap_or_else(|| "unknown error".into())
                        );
                    }
                    _ => {}
                }
                if Instant::now() >= deadline {
                    anyhow::bail!(
                        "timed out waiting for action {} ({})",
                        current.id,
                        current.status.as_str()
                    );
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }
        Ok(())
    }
}

pub fn client_error_code(error: &anyhow::Error) -> Option<&str> {
    error
        .downcast_ref::<ClientError>()
        .and_then(|err| err.code.as_deref())
}

pub async fn wait_for_action(
    api: &ApiClient,
    action_id: &str,
    timeout_secs: u64,
) -> anyhow::Result<elastic_core::ActionInfo> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
    loop {
        let action = api.get_action(action_id).await?;
        if action.status.is_terminal() {
            return Ok(action);
        }
        if Instant::now() >= deadline {
            anyhow::bail!("timed out waiting for action {action_id}");
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

pub fn add_response_summary(response: &AddDependencyResponse) -> serde_json::Value {
    json!({
        "dependency": response.dependency,
        "actions": response.actions.len(),
    })
}
