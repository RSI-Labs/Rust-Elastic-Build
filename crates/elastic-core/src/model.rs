use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::cache::{BuildProfile, CacheUnit, Target};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientMode {
    /// Client and server are on the same machine.
    Native,
    /// Client runs in a local Docker container.
    Docker,
    /// Client is on another machine and must expose a callback port.
    Remote,
}

impl ClientMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Docker => "docker",
            Self::Remote => "remote",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "native" => Self::Native,
            "docker" | "local_docker" => Self::Docker,
            "remote" => Self::Remote,
            _ => return None,
        })
    }

    pub fn is_local(self) -> bool {
        matches!(self, Self::Native | Self::Docker)
    }
}

impl fmt::Display for ClientMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Default for ClientMode {
    fn default() -> Self {
        Self::Native
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientStatus {
    Online,
    Offline,
    Destroyed,
}

impl ClientStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Offline => "offline",
            Self::Destroyed => "destroyed",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "offline" => Self::Offline,
            "destroyed" => Self::Destroyed,
            _ => Self::Online,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Source,
    Object,
    Binary,
    Library,
    File,
    Function,
    ModuleInterface,
    GenericInstance,
    BuildAction,
    ActionOutput,
}

impl ArtifactKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Object => "object",
            Self::Binary => "binary",
            Self::Library => "library",
            Self::File => "file",
            Self::Function => "function",
            Self::ModuleInterface => "module_interface",
            Self::GenericInstance => "generic_instance",
            Self::BuildAction => "build_action",
            Self::ActionOutput => "action_output",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "source" => Self::Source,
            "object" => Self::Object,
            "binary" => Self::Binary,
            "library" => Self::Library,
            "file" => Self::File,
            "function" => Self::Function,
            "module_interface" | "interface" => Self::ModuleInterface,
            "generic_instance" => Self::GenericInstance,
            "build_action" => Self::BuildAction,
            "action_output" => Self::ActionOutput,
            _ => return None,
        })
    }

    pub fn from_cache_unit(unit: CacheUnit) -> Self {
        unit.artifact_kind()
    }
}

impl fmt::Display for ArtifactKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactState {
    Pending,
    Live,
    Trash,
    Failed,
}

impl ArtifactState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Live => "live",
            Self::Trash => "trash",
            Self::Failed => "failed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "pending" => Self::Pending,
            "live" => Self::Live,
            "trash" => Self::Trash,
            "failed" => Self::Failed,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArtifactInfo {
    pub id: String,
    pub kind: ArtifactKind,
    pub module_checksum: Option<String>,
    #[serde(default)]
    pub profile: BuildProfile,
    pub optimization: u8,
    pub target: Target,
    pub variant: Option<String>,
    pub size_bytes: u64,
    /// Content hash of the blob (as opposed to the deterministic cache key).
    #[serde(default)]
    pub content_checksum: Option<String>,
    pub rebuild_cost_ms: u64,
    pub state: ArtifactState,
    pub created_at: u64,
    pub last_used_at: u64,
    pub trashed_at: Option<u64>,
    pub peak_refs: u64,
    pub metadata: serde_json::Value,
    #[serde(default)]
    pub download_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientRefInfo {
    pub client_id: String,
    pub artifact_id: String,
    pub dependency_name: Option<String>,
    pub dependency_version: Option<String>,
    pub purpose: String,
    pub created_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinInfo {
    pub artifact_id: String,
    pub client_id: String,
    pub created_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseInfo {
    pub id: String,
    pub artifact_id: String,
    pub owner: String,
    pub expires_at: u64,
    pub created_at: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArtifactDetail {
    pub artifact: ArtifactInfo,
    pub refs: Vec<ClientRefInfo>,
    pub dependencies: Vec<ArtifactInfo>,
    pub dependents: Vec<ArtifactInfo>,
    pub pins: Vec<PinInfo>,
    pub leases: Vec<LeaseInfo>,
    #[serde(default)]
    pub locations: Vec<ArtifactLocation>,
    pub deletable: bool,
    pub retention_reasons: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegisterClientRequest {
    pub client_id: String,
    pub repo_path: String,
    pub mode: ClientMode,
    #[serde(default)]
    pub callback_url: Option<String>,
    /// Host path of the repository when the client runs in local Docker.
    #[serde(default)]
    pub host_repo_path: Option<String>,
    #[serde(default)]
    pub os: Option<String>,
    #[serde(default)]
    pub arch: Option<String>,
    #[serde(default)]
    pub compiler_version: Option<String>,
    #[serde(default)]
    pub max_threads: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClientInfo {
    pub client_id: String,
    pub repo_path: String,
    pub host_repo_path: Option<String>,
    pub mode: ClientMode,
    pub callback_url: Option<String>,
    pub os: String,
    pub arch: String,
    pub compiler_version: String,
    pub max_threads: u32,
    pub status: ClientStatus,
    pub registered_at: u64,
    pub last_seen: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageDependency {
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackageInfo {
    pub name: String,
    pub version: String,
    pub module_checksum: String,
    pub source_artifact_id: String,
    pub source_size: u64,
    pub build_command: Option<String>,
    pub outputs: Vec<String>,
    pub dependencies: Vec<PackageDependency>,
    pub created_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchMode {
    Source,
    Binary,
    Both,
}

impl Default for FetchMode {
    fn default() -> Self {
        Self::Both
    }
}

impl FetchMode {
    pub fn wants_source(self) -> bool {
        matches!(self, Self::Source | Self::Both)
    }

    pub fn wants_binary(self) -> bool {
        matches!(self, Self::Binary | Self::Both)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AddDependencyRequest {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub profile: Option<BuildProfile>,
    #[serde(default)]
    pub optimization: Option<u8>,
    #[serde(default)]
    pub target: Option<Target>,
    #[serde(default)]
    pub pin: bool,
    #[serde(default)]
    pub fetch: FetchMode,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DependencyInfo {
    pub name: String,
    pub version: String,
    pub module_checksum: String,
    #[serde(default)]
    pub profile: BuildProfile,
    pub optimization: u8,
    pub target: Target,
    pub source: Option<ArtifactInfo>,
    pub binary: Option<ArtifactInfo>,
    /// `ready`, `queued`, `source_only`, `unavailable` or `failed`.
    pub state: String,
    pub action_id: Option<String>,
    pub pinned: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AddDependencyResponse {
    pub dependency: DependencyInfo,
    pub actions: Vec<ActionInfo>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DependencyRefInfo {
    pub name: String,
    pub version: String,
    pub module_checksum: Option<String>,
    pub artifacts: Vec<ArtifactInfo>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    Blocked,
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl ActionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "blocked" => Self::Blocked,
            "running" => Self::Running,
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => Self::Queued,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubmitActionRequest {
    #[serde(default)]
    pub client_id: Option<String>,
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Opaque input identities (usually checksums) mixed into the action key.
    #[serde(default)]
    pub inputs: Vec<String>,
    #[serde(default)]
    pub outputs: Vec<String>,
    #[serde(default)]
    pub profile: Option<BuildProfile>,
    #[serde(default)]
    pub optimization: Option<u8>,
    #[serde(default)]
    pub target: Option<Target>,
    #[serde(default)]
    pub priority: Option<i32>,
    /// Maximum compiler threads for this action (0 means compiler default).
    #[serde(default)]
    pub threads: Option<u32>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub callback_url: Option<String>,
    #[serde(default)]
    pub module_checksum: Option<String>,
    #[serde(default)]
    pub artifact_variant: Option<String>,
    #[serde(default)]
    pub rebuild_cost_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActionInfo {
    pub id: String,
    pub action_key: String,
    pub status: ActionStatus,
    pub client_id: Option<String>,
    pub command: String,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub outputs: Vec<String>,
    #[serde(default)]
    pub profile: BuildProfile,
    pub optimization: u8,
    pub target: Target,
    pub module_checksum: Option<String>,
    pub artifact_id: Option<String>,
    pub priority: i32,
    #[serde(default)]
    pub threads: u32,
    pub worker_id: Option<String>,
    pub created_at: u64,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    pub error: Option<String>,
    pub result_artifact_id: Option<String>,
    pub attempts: u32,
    pub timeout_secs: u64,
    pub callback_url: Option<String>,
    pub rebuild_cost_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubmitActionResponse {
    pub action: ActionInfo,
    pub deduplicated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActionCompleteRequest {
    pub success: bool,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RegisterWorkerRequest {
    pub worker_id: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub os: Option<String>,
    #[serde(default)]
    pub arch: Option<String>,
    #[serde(default)]
    pub max_concurrency: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerInfo {
    pub worker_id: String,
    pub url: Option<String>,
    pub kind: String,
    pub os: String,
    pub arch: String,
    pub max_concurrency: u32,
    pub status: String,
    pub registered_at: u64,
    pub last_seen: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LeaseResponse {
    #[serde(default)]
    pub action: Option<ActionInfo>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CacheLookupRequest {
    pub unit: CacheUnit,
    /// Logical namespace, for example `my-crate` or a function name.
    pub namespace: String,
    /// The compiler key.  It may be a content hash or a semantic key.
    pub hash: String,
    #[serde(default)]
    pub profile: Option<BuildProfile>,
    #[serde(default)]
    pub optimization: Option<u8>,
    #[serde(default)]
    pub target: Option<Target>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub lease_secs: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CacheEntryQuery {
    pub unit: CacheUnit,
    pub namespace: String,
    pub hash: String,
    #[serde(default)]
    pub profile: Option<BuildProfile>,
    #[serde(default)]
    pub optimization: Option<u8>,
    #[serde(default)]
    pub os: Option<String>,
    #[serde(default)]
    pub arch: Option<String>,
    #[serde(default)]
    pub compiler_version: Option<String>,
    #[serde(default)]
    pub rebuild_cost_ms: Option<u64>,
    #[serde(default)]
    pub client_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PinRequest {
    pub artifact_id: String,
    pub client_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PinResponse {
    pub artifact_id: String,
    pub pins: Vec<PinInfo>,
    pub protected: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LeaseRequest {
    pub artifact_id: String,
    pub owner: String,
    #[serde(default)]
    pub ttl_secs: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadPolicy {
    /// Only source is ever cached automatically.
    SourceOnly,
    /// Binaries are built only for the server's own platform.
    LocalPlatform,
    /// Any requested target may be built.
    All,
}

impl Default for DownloadPolicy {
    fn default() -> Self {
        Self::All
    }
}

impl DownloadPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SourceOnly => "source_only",
            Self::LocalPlatform => "local_platform",
            Self::All => "all",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "source_only" | "source-only" => Self::SourceOnly,
            "local_platform" | "local-platform" => Self::LocalPlatform,
            "all" => Self::All,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeSettings {
    pub cache_limit_bytes: u64,
    pub trash_enabled: bool,
    pub trash_limit_bytes: u64,
    pub trash_retention_secs: u64,
    pub pin_enabled: bool,
    pub default_build_profile: BuildProfile,
    pub default_optimization: u8,
    pub max_concurrent_actions: usize,
    pub log_limit_bytes: u64,
    pub log_keep_files: usize,
    pub download_policy: DownloadPolicy,
    pub client_timeout_secs: u64,
    pub action_timeout_secs: u64,
    pub max_action_retries: u32,
    pub gc_interval_secs: u64,
    pub monitor_interval_secs: u64,
    pub alert_cache_percent: u8,
    pub webhook_url: Option<String>,
}

/// Default build parallelism: use every logical CPU thread reported by the
/// operating system (including SMT/hyper-threads and cgroup limits where the
/// platform exposes them), with a conservative fallback.
pub fn default_max_concurrent_actions() -> usize {
    std::thread::available_parallelism()
        .map(|parallelism| parallelism.get())
        .unwrap_or(4)
}

impl Default for RuntimeSettings {
    fn default() -> Self {
        Self {
            cache_limit_bytes: 10 * 1024 * 1024 * 1024,
            trash_enabled: true,
            trash_limit_bytes: 2 * 1024 * 1024 * 1024,
            trash_retention_secs: 7 * 24 * 60 * 60,
            pin_enabled: true,
            default_build_profile: BuildProfile::Release,
            default_optimization: 3,
            max_concurrent_actions: default_max_concurrent_actions(),
            log_limit_bytes: 16 * 1024 * 1024,
            log_keep_files: 3,
            download_policy: DownloadPolicy::All,
            client_timeout_secs: 120,
            action_timeout_secs: 600,
            max_action_retries: 3,
            gc_interval_secs: 60,
            monitor_interval_secs: 30,
            alert_cache_percent: 90,
            webhook_url: None,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SettingsPatch {
    #[serde(default)]
    pub cache_limit_bytes: Option<u64>,
    #[serde(default)]
    pub trash_enabled: Option<bool>,
    #[serde(default)]
    pub trash_limit_bytes: Option<u64>,
    #[serde(default)]
    pub trash_retention_secs: Option<u64>,
    #[serde(default)]
    pub pin_enabled: Option<bool>,
    #[serde(default)]
    pub default_build_profile: Option<BuildProfile>,
    #[serde(default)]
    pub default_optimization: Option<u8>,
    #[serde(default)]
    pub max_concurrent_actions: Option<usize>,
    #[serde(default)]
    pub log_limit_bytes: Option<u64>,
    #[serde(default)]
    pub log_keep_files: Option<usize>,
    #[serde(default)]
    pub download_policy: Option<DownloadPolicy>,
    #[serde(default)]
    pub client_timeout_secs: Option<u64>,
    #[serde(default)]
    pub action_timeout_secs: Option<u64>,
    #[serde(default)]
    pub max_action_retries: Option<u32>,
    #[serde(default)]
    pub gc_interval_secs: Option<u64>,
    #[serde(default)]
    pub monitor_interval_secs: Option<u64>,
    #[serde(default)]
    pub alert_cache_percent: Option<u8>,
    #[serde(default)]
    pub webhook_url: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GcRequest {
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GcReport {
    pub run_id: String,
    pub reason: String,
    pub dry_run: bool,
    pub started_at: u64,
    pub finished_at: u64,
    pub trashed: usize,
    pub deleted: usize,
    pub restored: usize,
    pub bytes_freed: u64,
    pub skipped_pinned: usize,
    pub skipped_leased: usize,
    pub cache_limit_bytes: u64,
    pub live_bytes_before: u64,
    pub live_bytes_after: u64,
    pub trash_bytes_after: u64,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GcRunRecord {
    pub run_id: String,
    pub reason: String,
    pub started_at: u64,
    pub finished_at: u64,
    pub trashed: usize,
    pub deleted: usize,
    pub bytes_freed: u64,
    pub live_bytes_after: u64,
    pub trash_bytes_after: u64,
    pub details: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alert {
    pub level: String,
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerStatus {
    pub started_at: u64,
    pub uptime_secs: u64,
    pub clients_total: u64,
    pub clients_online: u64,
    pub clients_offline: u64,
    pub packages: u64,
    pub artifacts_live: u64,
    pub artifacts_pending: u64,
    pub artifacts_trashed: u64,
    pub live_bytes: u64,
    pub trash_bytes: u64,
    pub cache_limit_bytes: u64,
    pub trash_limit_bytes: u64,
    pub queue_queued: u64,
    pub queue_blocked: u64,
    pub queue_running: u64,
    pub actions_succeeded: u64,
    pub actions_failed: u64,
    pub gc_runs: u64,
    pub logs: u64,
    pub pin_enabled: bool,
    pub trash_enabled: bool,
    pub download_policy: DownloadPolicy,
    pub default_build_profile: BuildProfile,
    pub default_optimization: u8,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MonitorSnapshot {
    pub generated_at: u64,
    pub status: ServerStatus,
    pub alerts: Vec<Alert>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EventRecord {
    pub id: i64,
    pub ts: u64,
    pub kind: String,
    pub message: String,
    pub details: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyMarker {
    pub name: String,
    pub version: String,
    pub module_checksum: String,
    #[serde(default)]
    pub profile: BuildProfile,
    pub optimization: u8,
    pub target: Target,
    pub source_artifact_id: Option<String>,
    pub binary_artifact_id: Option<String>,
    pub updated_at: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ScanPayload {
    #[serde(default)]
    pub markers: Vec<DependencyMarker>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScanResult {
    pub client_id: String,
    pub present: usize,
    pub added: usize,
    pub removed: usize,
    pub markers: Vec<DependencyMarker>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ClientDeleteResponse {
    pub client_id: String,
    pub detached_refs: usize,
    pub removed_pins: usize,
    pub trashed_artifacts: usize,
    pub deleted_artifacts: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApiErrorBody {
    pub error: String,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub details: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AddRefRequest {
    pub client_id: String,
    #[serde(default)]
    pub purpose: Option<String>,
    #[serde(default)]
    pub dependency_name: Option<String>,
    #[serde(default)]
    pub dependency_version: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PinBody {
    pub client_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PrebuiltBinaryQuery {
    #[serde(default)]
    pub profile: Option<BuildProfile>,
    #[serde(default)]
    pub optimization: Option<u8>,
    #[serde(default)]
    pub os: Option<String>,
    #[serde(default)]
    pub arch: Option<String>,
    #[serde(default)]
    pub compiler_version: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackagePublishQuery {
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PackageBuildQuery {
    #[serde(default)]
    pub profile: Option<BuildProfile>,
    #[serde(default)]
    pub optimization: Option<u8>,
    #[serde(default)]
    pub os: Option<String>,
    #[serde(default)]
    pub arch: Option<String>,
    #[serde(default)]
    pub compiler_version: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArtifactListQuery {
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EventListQuery {
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub since_id: Option<i64>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActionListQuery {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoveDependencyResponse {
    pub removed_refs: usize,
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuildPackageResponse {
    pub package: PackageInfo,
    pub artifact: Option<ArtifactInfo>,
    pub action: Option<ActionInfo>,
    pub deduplicated: bool,
    pub state: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerArtifactUploadResponse {
    pub action_id: String,
    pub blob: String,
    pub size_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactLocation {
    pub artifact_id: String,
    pub client_id: String,
    /// Path on the client machine (host path for local Docker clients).
    pub path: String,
    /// Optional checksum of the file or module at report time.
    #[serde(default)]
    pub checksum: Option<String>,
    pub reported_at: u64,
    #[serde(default)]
    pub verified_at: Option<u64>,
    pub valid: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LocationReport {
    pub path: String,
    #[serde(default)]
    pub checksum: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReportLocationsRequest {
    pub client_id: String,
    #[serde(default)]
    pub locations: Vec<LocationReport>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LocationValidation {
    pub artifact_id: String,
    pub checked: usize,
    pub valid: usize,
    pub invalid: usize,
    pub skipped_remote: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_defaults_to_all_available_cpu_threads() {
        let expected = std::thread::available_parallelism()
            .map(|parallelism| parallelism.get())
            .unwrap_or(4);
        assert_eq!(RuntimeSettings::default().max_concurrent_actions, expected);
        assert!(default_max_concurrent_actions() >= 1);
    }
}
