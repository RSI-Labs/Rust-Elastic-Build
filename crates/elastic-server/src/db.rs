use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use elastic_core::{
    ActionInfo, ActionStatus, ArtifactInfo, ArtifactKind, ArtifactLocation, ArtifactState,
    BuildProfile, ClientInfo, ClientMode, ClientRefInfo, ClientStatus, EventRecord, GcCandidate,
    GcReport, GcRunRecord, LeaseInfo, PackageDependency, PackageInfo, PinInfo,
    RegisterClientRequest, Target, WorkerInfo,
};
use r2d2::{Pool, PooledConnection};
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{params, Connection, OptionalExtension, Row};

pub type DbResult<T> = rusqlite::Result<T>;

const CLIENT_COLUMNS: &str = "id, repo_path, host_repo_path, mode, callback_url, os, arch, compiler_version, max_threads, status, registered_at, last_seen";
const PACKAGE_COLUMNS: &str = "name, version, module_checksum, source_artifact_id, source_size, build_command, outputs, dependencies, created_at";
const ARTIFACT_COLUMNS: &str = "id, kind, profile, module_checksum, optimization, os, arch, compiler_version, variant, blob, size_bytes, rebuild_cost_ms, state, created_at, last_used_at, trashed_at, peak_refs, metadata";
const ACTION_COLUMNS: &str = "id, action_key, status, profile, client_id, command, cwd, env, outputs, optimization, os, arch, compiler_version, module_checksum, artifact_id, priority, threads, worker_id, created_at, started_at, finished_at, error, result_artifact_id, attempts, timeout_secs, callback_url, rebuild_cost_ms";

#[derive(Clone, Debug)]
pub struct ArtifactRecord {
    pub info: ArtifactInfo,
    pub blob: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct DbStats {
    pub clients_total: u64,
    pub clients_online: u64,
    pub clients_offline: u64,
    pub packages: u64,
    pub artifacts_live: u64,
    pub artifacts_pending: u64,
    pub artifacts_trashed: u64,
    pub live_bytes: u64,
    pub trash_bytes: u64,
    pub queue_queued: u64,
    pub queue_blocked: u64,
    pub queue_running: u64,
    pub actions_succeeded: u64,
    pub actions_failed: u64,
    pub gc_runs: u64,
    pub events: u64,
}

#[derive(Clone)]
pub struct Db {
    pool: Pool<SqliteConnectionManager>,
}

impl Db {
    pub fn open(path: &Path, max_connections: u32) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let manager = SqliteConnectionManager::file(path).with_init(|connection| {
            connection.busy_timeout(Duration::from_secs(10))?;
            connection.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA foreign_keys = OFF;
                 PRAGMA temp_store = MEMORY;
                 PRAGMA cache_size = -32000;",
            )?;
            Ok(())
        });
        let pool = Pool::builder()
            .max_size(max_connections.max(2))
            .build(manager)?;
        let db = Self { pool };
        db.init_schema()?;
        Ok(db)
    }

    pub fn open_in_memory() -> anyhow::Result<Self> {
        // A single shared connection is sufficient for unit tests that want a
        // throw-away database without touching the filesystem.
        let manager = SqliteConnectionManager::file(":memory:").with_init(|connection| {
            connection.busy_timeout(Duration::from_secs(10))?;
            connection.execute_batch("PRAGMA foreign_keys = OFF;")?;
            Ok(())
        });
        let pool = Pool::builder().max_size(1).build(manager)?;
        let db = Self { pool };
        db.init_schema()?;
        Ok(db)
    }

    fn conn(&self) -> DbResult<PooledConnection<SqliteConnectionManager>> {
        self.pool.get().map_err(|err| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                Some(err.to_string()),
            )
        })
    }

    fn init_schema(&self) -> DbResult<()> {
        let connection = self.conn()?;
        connection.execute_batch(
            r#"
CREATE TABLE IF NOT EXISTS clients (
    id TEXT PRIMARY KEY,
    repo_path TEXT NOT NULL,
    host_repo_path TEXT,
    mode TEXT NOT NULL,
    callback_url TEXT,
    os TEXT NOT NULL,
    arch TEXT NOT NULL,
    compiler_version TEXT NOT NULL,
    max_threads INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL,
    registered_at INTEGER NOT NULL,
    last_seen INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS packages (
    name TEXT NOT NULL,
    version TEXT NOT NULL,
    module_checksum TEXT NOT NULL,
    source_artifact_id TEXT NOT NULL,
    source_size INTEGER NOT NULL,
    build_command TEXT,
    outputs TEXT NOT NULL DEFAULT '[]',
    dependencies TEXT NOT NULL DEFAULT '[]',
    created_at INTEGER NOT NULL,
    PRIMARY KEY(name, version)
);
CREATE UNIQUE INDEX IF NOT EXISTS packages_checksum ON packages(module_checksum);

CREATE TABLE IF NOT EXISTS artifacts (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    profile TEXT NOT NULL,
    module_checksum TEXT,
    optimization INTEGER NOT NULL,
    os TEXT NOT NULL,
    arch TEXT NOT NULL,
    compiler_version TEXT NOT NULL,
    variant TEXT,
    blob TEXT,
    size_bytes INTEGER NOT NULL DEFAULT 0,
    rebuild_cost_ms INTEGER NOT NULL DEFAULT 0,
    state TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER NOT NULL,
    trashed_at INTEGER,
    peak_refs INTEGER NOT NULL DEFAULT 0,
    metadata TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS artifacts_state ON artifacts(state);
CREATE INDEX IF NOT EXISTS artifacts_module ON artifacts(module_checksum);
CREATE INDEX IF NOT EXISTS artifacts_blob ON artifacts(blob);

CREATE TABLE IF NOT EXISTS client_refs (
    client_id TEXT NOT NULL,
    artifact_id TEXT NOT NULL,
    dependency_name TEXT,
    dependency_version TEXT,
    purpose TEXT NOT NULL DEFAULT 'use',
    created_at INTEGER NOT NULL,
    PRIMARY KEY(client_id, artifact_id, purpose)
);
CREATE INDEX IF NOT EXISTS client_refs_artifact ON client_refs(artifact_id);
CREATE INDEX IF NOT EXISTS client_refs_client ON client_refs(client_id);
CREATE INDEX IF NOT EXISTS client_refs_dependency ON client_refs(client_id, dependency_name, dependency_version);

CREATE TABLE IF NOT EXISTS artifact_deps (
    artifact_id TEXT NOT NULL,
    depends_on TEXT NOT NULL,
    PRIMARY KEY(artifact_id, depends_on)
);
CREATE INDEX IF NOT EXISTS artifact_deps_reverse ON artifact_deps(depends_on);

CREATE TABLE IF NOT EXISTS pins (
    artifact_id TEXT NOT NULL,
    client_id TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY(artifact_id, client_id)
);
CREATE INDEX IF NOT EXISTS pins_client ON pins(client_id);

CREATE TABLE IF NOT EXISTS artifact_locations (
    artifact_id TEXT NOT NULL,
    client_id TEXT NOT NULL,
    path TEXT NOT NULL,
    checksum TEXT,
    reported_at INTEGER NOT NULL,
    verified_at INTEGER,
    valid INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY(artifact_id, client_id, path)
);
CREATE INDEX IF NOT EXISTS artifact_locations_artifact ON artifact_locations(artifact_id);
CREATE INDEX IF NOT EXISTS artifact_locations_client ON artifact_locations(client_id);

CREATE TABLE IF NOT EXISTS leases (
    id TEXT PRIMARY KEY,
    artifact_id TEXT NOT NULL,
    owner TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS leases_artifact ON leases(artifact_id);
CREATE INDEX IF NOT EXISTS leases_expiry ON leases(expires_at);

CREATE TABLE IF NOT EXISTS actions (
    id TEXT PRIMARY KEY,
    action_key TEXT NOT NULL,
    status TEXT NOT NULL,
    profile TEXT NOT NULL,
    client_id TEXT,
    command TEXT NOT NULL,
    cwd TEXT,
    env TEXT NOT NULL DEFAULT '{}',
    outputs TEXT NOT NULL DEFAULT '[]',
    optimization INTEGER NOT NULL,
    os TEXT NOT NULL,
    arch TEXT NOT NULL,
    compiler_version TEXT NOT NULL,
    module_checksum TEXT,
    artifact_id TEXT,
    priority INTEGER NOT NULL DEFAULT 0,
    threads INTEGER NOT NULL DEFAULT 0,
    worker_id TEXT,
    created_at INTEGER NOT NULL,
    started_at INTEGER,
    finished_at INTEGER,
    error TEXT,
    result_artifact_id TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    timeout_secs INTEGER NOT NULL,
    callback_url TEXT,
    rebuild_cost_ms INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS actions_status ON actions(status);
CREATE INDEX IF NOT EXISTS actions_key ON actions(action_key);
CREATE INDEX IF NOT EXISTS actions_artifact ON actions(artifact_id);
CREATE UNIQUE INDEX IF NOT EXISTS actions_active_key
    ON actions(action_key) WHERE status IN ('queued', 'blocked', 'running');

CREATE TABLE IF NOT EXISTS action_deps (
    action_id TEXT NOT NULL,
    depends_on_action_id TEXT NOT NULL,
    PRIMARY KEY(action_id, depends_on_action_id)
);
CREATE INDEX IF NOT EXISTS action_deps_reverse ON action_deps(depends_on_action_id);

CREATE TABLE IF NOT EXISTS workers (
    id TEXT PRIMARY KEY,
    url TEXT,
    kind TEXT NOT NULL,
    os TEXT NOT NULL,
    arch TEXT NOT NULL,
    max_concurrency INTEGER NOT NULL DEFAULT 1,
    status TEXT NOT NULL,
    registered_at INTEGER NOT NULL,
    last_seen INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts INTEGER NOT NULL,
    kind TEXT NOT NULL,
    message TEXT NOT NULL,
    details TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS events_kind ON events(kind);
CREATE INDEX IF NOT EXISTS events_ts ON events(ts);

CREATE TABLE IF NOT EXISTS gc_runs (
    id TEXT PRIMARY KEY,
    reason TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    finished_at INTEGER NOT NULL,
    trashed INTEGER NOT NULL DEFAULT 0,
    deleted INTEGER NOT NULL DEFAULT 0,
    bytes_freed INTEGER NOT NULL DEFAULT 0,
    live_bytes_after INTEGER NOT NULL DEFAULT 0,
    trash_bytes_after INTEGER NOT NULL DEFAULT 0,
    details TEXT NOT NULL DEFAULT '{}'
);

CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
"#,
        )?;
        // Additive migration for databases created before build profiles were
        // introduced.  New databases already have these columns.
        if !table_has_column(&connection, "artifacts", "profile")? {
            connection.execute_batch(
                "ALTER TABLE artifacts ADD COLUMN profile TEXT NOT NULL DEFAULT 'release'",
            )?;
        }
        if !table_has_column(&connection, "actions", "profile")? {
            connection.execute_batch(
                "ALTER TABLE actions ADD COLUMN profile TEXT NOT NULL DEFAULT 'release'",
            )?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Settings
    // ------------------------------------------------------------------

    pub fn load_setting_json(&self, key: &str) -> DbResult<Option<serde_json::Value>> {
        let connection = self.conn()?;
        let value: Option<String> = connection
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value.and_then(|text| serde_json::from_str(&text).ok()))
    }

    pub fn save_setting_json(&self, key: &str, value: &serde_json::Value) -> DbResult<()> {
        let text = value.to_string();
        let connection = self.conn()?;
        connection.execute(
            "INSERT INTO settings(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, text],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Clients
    // ------------------------------------------------------------------

    pub fn upsert_client(&self, request: &RegisterClientRequest, now: u64) -> DbResult<ClientInfo> {
        let os = request
            .os
            .clone()
            .unwrap_or_else(|| std::env::consts::OS.to_string());
        let arch = request
            .arch
            .clone()
            .unwrap_or_else(|| std::env::consts::ARCH.to_string());
        let compiler_version = request
            .compiler_version
            .clone()
            .unwrap_or_else(|| elastic_core::DEFAULT_COMPILER_VERSION.to_string());
        let connection = self.conn()?;
        connection.execute(
            "INSERT INTO clients
             (id, repo_path, host_repo_path, mode, callback_url, os, arch, compiler_version, max_threads, status, registered_at, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'online', ?10, ?10)
             ON CONFLICT(id) DO UPDATE SET
                repo_path = excluded.repo_path,
                host_repo_path = excluded.host_repo_path,
                mode = excluded.mode,
                callback_url = excluded.callback_url,
                os = excluded.os,
                arch = excluded.arch,
                compiler_version = excluded.compiler_version,
                max_threads = excluded.max_threads,
                status = 'online',
                last_seen = excluded.last_seen",
            params![
                request.client_id,
                request.repo_path,
                request.host_repo_path,
                request.mode.as_str(),
                request.callback_url,
                os,
                arch,
                compiler_version,
                request.max_threads.unwrap_or(0),
                now as i64
            ],
        )?;
        self.get_client(&request.client_id)?
            .ok_or(rusqlite::Error::QueryReturnedNoRows)
    }

    pub fn get_client(&self, id: &str) -> DbResult<Option<ClientInfo>> {
        let connection = self.conn()?;
        connection
            .query_row(
                &format!("SELECT {CLIENT_COLUMNS} FROM clients WHERE id = ?1"),
                params![id],
                client_from_row,
            )
            .optional()
    }

    pub fn list_clients(&self) -> DbResult<Vec<ClientInfo>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(&format!(
            "SELECT {CLIENT_COLUMNS} FROM clients ORDER BY registered_at ASC"
        ))?;
        let rows = statement.query_map([], client_from_row)?;
        rows.collect()
    }

    pub fn heartbeat(&self, id: &str, now: u64) -> DbResult<Option<ClientInfo>> {
        let connection = self.conn()?;
        connection.execute(
            "UPDATE clients SET last_seen = ?2, status = 'online' WHERE id = ?1 AND status != 'destroyed'",
            params![id, now as i64],
        )?;
        self.get_client(id)
    }

    pub fn set_client_status(&self, id: &str, status: ClientStatus) -> DbResult<()> {
        let connection = self.conn()?;
        connection.execute(
            "UPDATE clients SET status = ?2 WHERE id = ?1",
            params![id, status.as_str()],
        )?;
        Ok(())
    }

    pub fn stale_clients(&self, cutoff: u64) -> DbResult<Vec<ClientInfo>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(&format!(
            "SELECT {CLIENT_COLUMNS} FROM clients WHERE status = 'online' AND last_seen < ?1"
        ))?;
        let rows = statement.query_map(params![cutoff as i64], client_from_row)?;
        rows.collect()
    }

    pub fn offline_clients(&self) -> DbResult<Vec<ClientInfo>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(&format!(
            "SELECT {CLIENT_COLUMNS} FROM clients WHERE status = 'offline' ORDER BY last_seen ASC"
        ))?;
        let rows = statement.query_map([], client_from_row)?;
        rows.collect()
    }

    /// Remove every reference, pin and lease owned by a client.  Returns
    /// `(refs_removed, pins_removed, leases_removed)`.
    pub fn detach_client(&self, client_id: &str) -> DbResult<(usize, usize, usize)> {
        self.detach_client_inner(client_id, true)
    }

    /// Detach an unreachable client but keep its pins so explicitly protected
    /// artifacts survive the timeout.  A later destroy removes the pins.
    pub fn detach_client_keep_pins(&self, client_id: &str) -> DbResult<(usize, usize, usize)> {
        self.detach_client_inner(client_id, false)
    }

    fn detach_client_inner(
        &self,
        client_id: &str,
        remove_pins: bool,
    ) -> DbResult<(usize, usize, usize)> {
        let mut connection = self.conn()?;
        let transaction = connection.transaction()?;
        let refs = transaction.execute(
            "DELETE FROM client_refs WHERE client_id = ?1",
            params![client_id],
        )?;
        let pins = if remove_pins {
            transaction.execute("DELETE FROM pins WHERE client_id = ?1", params![client_id])?
        } else {
            0
        };
        let leases =
            transaction.execute("DELETE FROM leases WHERE owner = ?1", params![client_id])?;
        transaction.execute(
            "DELETE FROM artifact_locations WHERE client_id = ?1",
            params![client_id],
        )?;
        transaction.commit()?;
        Ok((refs, pins, leases))
    }

    pub fn mark_client_destroyed(&self, id: &str, now: u64) -> DbResult<()> {
        let connection = self.conn()?;
        connection.execute(
            "UPDATE clients SET status = 'destroyed', last_seen = ?2 WHERE id = ?1",
            params![id, now as i64],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Packages
    // ------------------------------------------------------------------

    pub fn get_package(&self, name: &str, version: &str) -> DbResult<Option<PackageInfo>> {
        let connection = self.conn()?;
        connection
            .query_row(
                &format!("SELECT {PACKAGE_COLUMNS} FROM packages WHERE name = ?1 AND version = ?2"),
                params![name, version],
                package_from_row,
            )
            .optional()
    }

    pub fn package_by_checksum(&self, checksum: &str) -> DbResult<Option<PackageInfo>> {
        let connection = self.conn()?;
        connection
            .query_row(
                &format!("SELECT {PACKAGE_COLUMNS} FROM packages WHERE module_checksum = ?1"),
                params![checksum],
                package_from_row,
            )
            .optional()
    }

    pub fn list_packages(&self) -> DbResult<Vec<PackageInfo>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(&format!(
            "SELECT {PACKAGE_COLUMNS} FROM packages ORDER BY name, version"
        ))?;
        let rows = statement.query_map([], package_from_row)?;
        rows.collect()
    }

    pub fn insert_package(&self, package: &PackageInfo) -> DbResult<()> {
        let outputs = serde_json::to_string(&package.outputs).unwrap_or_else(|_| "[]".into());
        let dependencies =
            serde_json::to_string(&package.dependencies).unwrap_or_else(|_| "[]".into());
        let connection = self.conn()?;
        connection.execute(
            "INSERT INTO packages
             (name, version, module_checksum, source_artifact_id, source_size, build_command, outputs, dependencies, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                package.name,
                package.version,
                package.module_checksum,
                package.source_artifact_id,
                package.source_size as i64,
                package.build_command,
                outputs,
                dependencies,
                package.created_at as i64
            ],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Artifacts
    // ------------------------------------------------------------------

    pub fn get_artifact(&self, id: &str) -> DbResult<Option<ArtifactRecord>> {
        let connection = self.conn()?;
        connection
            .query_row(
                &format!("SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE id = ?1"),
                params![id],
                artifact_from_row,
            )
            .optional()
    }

    pub fn list_artifacts(
        &self,
        state: Option<ArtifactState>,
        limit: usize,
    ) -> DbResult<Vec<ArtifactRecord>> {
        let connection = self.conn()?;
        let mut statement;
        let rows = match state {
            Some(state) => {
                statement = connection.prepare(&format!(
                    "SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE state = ?1 ORDER BY created_at DESC LIMIT ?2"
                ))?;
                statement.query_map(params![state.as_str(), limit as i64], artifact_from_row)?
            }
            None => {
                statement = connection.prepare(&format!(
                    "SELECT {ARTIFACT_COLUMNS} FROM artifacts ORDER BY created_at DESC LIMIT ?1"
                ))?;
                statement.query_map(params![limit as i64], artifact_from_row)?
            }
        };
        rows.collect()
    }

    pub fn insert_artifact(&self, artifact: &ArtifactRecord) -> DbResult<bool> {
        let info = &artifact.info;
        let metadata = info.metadata.to_string();
        let connection = self.conn()?;
        let changed = connection.execute(
            "INSERT OR IGNORE INTO artifacts
             (id, kind, profile, module_checksum, optimization, os, arch, compiler_version, variant, blob, size_bytes, rebuild_cost_ms, state, created_at, last_used_at, trashed_at, peak_refs, metadata)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
            params![
                info.id,
                info.kind.as_str(),
                info.profile.as_str(),
                info.module_checksum,
                info.optimization as i64,
                info.target.os,
                info.target.arch,
                info.target.compiler_version,
                info.variant,
                artifact.blob,
                info.size_bytes as i64,
                info.rebuild_cost_ms as i64,
                info.state.as_str(),
                info.created_at as i64,
                info.last_used_at as i64,
                info.trashed_at.map(|value| value as i64),
                info.peak_refs as i64,
                metadata
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn upsert_artifact(&self, artifact: &ArtifactRecord) -> DbResult<()> {
        let info = &artifact.info;
        let metadata = info.metadata.to_string();
        let connection = self.conn()?;
        connection.execute(
            "INSERT INTO artifacts
             (id, kind, profile, module_checksum, optimization, os, arch, compiler_version, variant, blob, size_bytes, rebuild_cost_ms, state, created_at, last_used_at, trashed_at, peak_refs, metadata)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
             ON CONFLICT(id) DO UPDATE SET
                blob = excluded.blob,
                size_bytes = excluded.size_bytes,
                rebuild_cost_ms = excluded.rebuild_cost_ms,
                state = excluded.state,
                last_used_at = excluded.last_used_at,
                trashed_at = excluded.trashed_at,
                metadata = excluded.metadata",
            params![
                info.id,
                info.kind.as_str(),
                info.profile.as_str(),
                info.module_checksum,
                info.optimization as i64,
                info.target.os,
                info.target.arch,
                info.target.compiler_version,
                info.variant,
                artifact.blob,
                info.size_bytes as i64,
                info.rebuild_cost_ms as i64,
                info.state.as_str(),
                info.created_at as i64,
                info.last_used_at as i64,
                info.trashed_at.map(|value| value as i64),
                info.peak_refs as i64,
                metadata
            ],
        )?;
        Ok(())
    }

    pub fn set_artifact_blob(&self, id: &str, blob: &str, size_bytes: u64) -> DbResult<()> {
        let connection = self.conn()?;
        connection.execute(
            "UPDATE artifacts SET blob = ?2, size_bytes = ?3 WHERE id = ?1",
            params![id, blob, size_bytes as i64],
        )?;
        Ok(())
    }

    pub fn set_artifact_live(
        &self,
        id: &str,
        blob: &str,
        size_bytes: u64,
        metadata: &serde_json::Value,
        rebuild_cost_ms: u64,
        now: u64,
    ) -> DbResult<()> {
        let connection = self.conn()?;
        connection.execute(
            "UPDATE artifacts SET blob = ?2, size_bytes = ?3, metadata = ?4,
             rebuild_cost_ms = ?5, state = 'live', trashed_at = NULL, last_used_at = ?6
             WHERE id = ?1",
            params![
                id,
                blob,
                size_bytes as i64,
                metadata.to_string(),
                rebuild_cost_ms as i64,
                now as i64
            ],
        )?;
        Ok(())
    }

    pub fn set_artifact_state(
        &self,
        id: &str,
        state: ArtifactState,
        trashed_at: Option<u64>,
    ) -> DbResult<()> {
        let connection = self.conn()?;
        connection.execute(
            "UPDATE artifacts SET state = ?2, trashed_at = ?3 WHERE id = ?1",
            params![id, state.as_str(), trashed_at.map(|value| value as i64)],
        )?;
        Ok(())
    }

    pub fn mark_artifact_failed(&self, id: &str) -> DbResult<()> {
        self.set_artifact_state(id, ArtifactState::Failed, None)
    }

    pub fn reset_artifact_pending(&self, id: &str) -> DbResult<()> {
        self.set_artifact_state(id, ArtifactState::Pending, None)
    }

    pub fn touch_artifact(&self, id: &str, now: u64) -> DbResult<()> {
        let connection = self.conn()?;
        connection.execute(
            "UPDATE artifacts SET last_used_at = ?2 WHERE id = ?1",
            params![id, now as i64],
        )?;
        Ok(())
    }

    pub fn refresh_peak_refs(&self, artifact_id: &str) -> DbResult<()> {
        let connection = self.conn()?;
        connection.execute(
            "UPDATE artifacts SET peak_refs = MAX(peak_refs,
                (SELECT COUNT(*) FROM client_refs WHERE artifact_id = ?1))
             WHERE id = ?1",
            params![artifact_id],
        )?;
        Ok(())
    }

    /// Delete artifact metadata and relationships.  Returns the blob checksum
    /// so the caller can remove the file when no other row uses it.
    pub fn purge_artifact(&self, id: &str) -> DbResult<Option<String>> {
        let mut connection = self.conn()?;
        let transaction = connection.transaction()?;
        let row: Option<(Option<String>, Option<String>)> = transaction
            .query_row(
                "SELECT blob, module_checksum FROM artifacts WHERE id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((blob, module_checksum)) = row else {
            return Ok(None);
        };
        transaction.execute(
            "DELETE FROM artifact_deps WHERE artifact_id = ?1 OR depends_on = ?1",
            params![id],
        )?;
        transaction.execute(
            "DELETE FROM client_refs WHERE artifact_id = ?1",
            params![id],
        )?;
        transaction.execute("DELETE FROM pins WHERE artifact_id = ?1", params![id])?;
        transaction.execute("DELETE FROM leases WHERE artifact_id = ?1", params![id])?;
        transaction.execute(
            "DELETE FROM artifact_locations WHERE artifact_id = ?1",
            params![id],
        )?;
        transaction.execute("DELETE FROM artifacts WHERE id = ?1", params![id])?;
        // Package metadata is useful while at least one live/trash artifact for
        // the module still exists.  Once the last artifact is permanently
        // purged, remove the package row as well so the dependency is really
        // gone (and can be republished later).
        if let Some(module_checksum) = &module_checksum {
            let remaining: i64 = transaction.query_row(
                "SELECT COUNT(*) FROM artifacts WHERE module_checksum = ?1",
                params![module_checksum],
                |row| row.get(0),
            )?;
            if remaining == 0 {
                transaction.execute(
                    "DELETE FROM packages WHERE module_checksum = ?1",
                    params![module_checksum],
                )?;
            }
        }
        transaction.commit()?;
        Ok(blob)
    }

    pub fn blob_reference_count(&self, blob: &str) -> DbResult<u64> {
        let connection = self.conn()?;
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM artifacts WHERE blob = ?1",
            params![blob],
            |row| row.get(0),
        )?;
        Ok(count as u64)
    }

    pub fn live_bytes(&self) -> DbResult<u64> {
        let connection = self.conn()?;
        let total: i64 = connection.query_row(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM artifacts WHERE state = 'live'",
            [],
            |row| row.get(0),
        )?;
        Ok(total as u64)
    }

    pub fn trash_bytes(&self) -> DbResult<u64> {
        let connection = self.conn()?;
        let total: i64 = connection.query_row(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM artifacts WHERE state = 'trash'",
            [],
            |row| row.get(0),
        )?;
        Ok(total as u64)
    }

    pub fn gc_candidates(&self, state: ArtifactState, now: u64) -> DbResult<Vec<GcCandidate>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(
            "SELECT a.id, a.size_bytes, a.last_used_at, a.peak_refs, a.rebuild_cost_ms,
                (SELECT COUNT(*) FROM client_refs r WHERE r.artifact_id = a.id) AS refs,
                (SELECT COUNT(*) FROM pins p WHERE p.artifact_id = a.id) AS pins,
                (SELECT COUNT(*) FROM leases l WHERE l.artifact_id = a.id AND l.expires_at > ?2) AS leases,
                (SELECT COUNT(*) FROM actions x WHERE x.artifact_id = a.id AND x.status IN ('queued','running','blocked')) AS actions,
                (SELECT COUNT(*) FROM artifact_deps d
                    JOIN artifacts parent ON parent.id = d.artifact_id
                    WHERE d.depends_on = a.id AND (?3 = 'trash' OR parent.state = 'live')) AS dependents,
                (SELECT COUNT(*) FROM artifact_locations l
                    WHERE l.artifact_id = a.id AND l.valid = 1) AS locations
             FROM artifacts a WHERE a.state = ?1",
        )?;
        let rows =
            statement.query_map(params![state.as_str(), now as i64, state.as_str()], |row| {
                let refs: i64 = row.get(5)?;
                let pins: i64 = row.get(6)?;
                let leases: i64 = row.get(7)?;
                let actions: i64 = row.get(8)?;
                let dependents: i64 = row.get(9)?;
                let locations: i64 = row.get(10)?;
                Ok(GcCandidate {
                    id: row.get(0)?,
                    size_bytes: row.get::<_, i64>(1)? as u64,
                    last_used_at: row.get::<_, i64>(2)? as u64,
                    peak_refs: row.get::<_, i64>(3)? as u64,
                    rebuild_cost_ms: row.get::<_, i64>(4)? as u64,
                    refs: refs as u64,
                    pinned: pins > 0,
                    leased: leases > 0 || actions > 0,
                    locations: locations as u64,
                    has_live_dependents: dependents > 0,
                })
            })?;
        rows.collect()
    }

    pub fn now_live_artifact_count(&self) -> DbResult<u64> {
        self.artifact_count("live")
    }

    fn artifact_count(&self, state: &str) -> DbResult<u64> {
        let connection = self.conn()?;
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM artifacts WHERE state = ?1",
            params![state],
            |row| row.get(0),
        )?;
        Ok(count as u64)
    }

    // ------------------------------------------------------------------
    // References, dependencies, pins and leases
    // ------------------------------------------------------------------

    pub fn add_ref(
        &self,
        client_id: &str,
        artifact_id: &str,
        dependency_name: Option<&str>,
        dependency_version: Option<&str>,
        purpose: &str,
        now: u64,
    ) -> DbResult<bool> {
        let connection = self.conn()?;
        let changed = connection.execute(
            "INSERT OR IGNORE INTO client_refs
             (client_id, artifact_id, dependency_name, dependency_version, purpose, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                client_id,
                artifact_id,
                dependency_name,
                dependency_version,
                purpose,
                now as i64
            ],
        )?;
        if changed > 0 {
            connection.execute(
                "UPDATE artifacts SET peak_refs = MAX(peak_refs,
                    (SELECT COUNT(*) FROM client_refs WHERE artifact_id = ?1))
                 WHERE id = ?1",
                params![artifact_id],
            )?;
        }
        Ok(changed > 0)
    }

    pub fn remove_ref(&self, client_id: &str, artifact_id: &str, purpose: &str) -> DbResult<bool> {
        let connection = self.conn()?;
        let changed = connection.execute(
            "DELETE FROM client_refs WHERE client_id = ?1 AND artifact_id = ?2 AND purpose = ?3",
            params![client_id, artifact_id, purpose],
        )?;
        Ok(changed > 0)
    }

    pub fn remove_all_refs(&self, client_id: &str, artifact_id: &str) -> DbResult<usize> {
        let connection = self.conn()?;
        let changed = connection.execute(
            "DELETE FROM client_refs WHERE client_id = ?1 AND artifact_id = ?2",
            params![client_id, artifact_id],
        )?;
        Ok(changed)
    }

    pub fn remove_dependency_refs(
        &self,
        client_id: &str,
        name: &str,
        version: &str,
    ) -> DbResult<usize> {
        let connection = self.conn()?;
        let changed = connection.execute(
            "DELETE FROM client_refs
             WHERE client_id = ?1 AND dependency_name = ?2 AND dependency_version = ?3",
            params![client_id, name, version],
        )?;
        Ok(changed)
    }

    pub fn refs_for_artifact(&self, artifact_id: &str) -> DbResult<Vec<ClientRefInfo>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(
            "SELECT client_id, artifact_id, dependency_name, dependency_version, purpose, created_at
             FROM client_refs WHERE artifact_id = ?1 ORDER BY created_at",
        )?;
        let rows = statement.query_map(params![artifact_id], |row| {
            Ok(ClientRefInfo {
                client_id: row.get(0)?,
                artifact_id: row.get(1)?,
                dependency_name: row.get(2)?,
                dependency_version: row.get(3)?,
                purpose: row.get(4)?,
                created_at: row.get::<_, i64>(5)? as u64,
            })
        })?;
        rows.collect()
    }

    pub fn refs_for_client(&self, client_id: &str) -> DbResult<Vec<ClientRefInfo>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(
            "SELECT client_id, artifact_id, dependency_name, dependency_version, purpose, created_at
             FROM client_refs WHERE client_id = ?1 ORDER BY created_at",
        )?;
        let rows = statement.query_map(params![client_id], |row| {
            Ok(ClientRefInfo {
                client_id: row.get(0)?,
                artifact_id: row.get(1)?,
                dependency_name: row.get(2)?,
                dependency_version: row.get(3)?,
                purpose: row.get(4)?,
                created_at: row.get::<_, i64>(5)? as u64,
            })
        })?;
        rows.collect()
    }

    pub fn client_dependency_keys(&self, client_id: &str) -> DbResult<Vec<(String, String)>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(
            "SELECT DISTINCT dependency_name, dependency_version FROM client_refs
             WHERE client_id = ?1 AND dependency_name IS NOT NULL AND dependency_version IS NOT NULL",
        )?;
        let rows = statement.query_map(params![client_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect()
    }

    pub fn add_artifact_dep(&self, artifact_id: &str, depends_on: &str) -> DbResult<()> {
        if artifact_id == depends_on {
            return Ok(());
        }
        let connection = self.conn()?;
        connection.execute(
            "INSERT OR IGNORE INTO artifact_deps(artifact_id, depends_on) VALUES(?1, ?2)",
            params![artifact_id, depends_on],
        )?;
        Ok(())
    }

    pub fn artifact_dependencies(&self, artifact_id: &str) -> DbResult<Vec<ArtifactRecord>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(&format!(
            "SELECT {} FROM artifacts a
             JOIN artifact_deps d ON d.depends_on = a.id
             WHERE d.artifact_id = ?1 ORDER BY a.id",
            ARTIFACT_COLUMNS
                .split(", ")
                .map(|column| format!("a.{column}"))
                .collect::<Vec<_>>()
                .join(", ")
        ))?;
        let rows = statement.query_map(params![artifact_id], artifact_from_row)?;
        rows.collect()
    }

    pub fn artifact_dependents(&self, artifact_id: &str) -> DbResult<Vec<ArtifactRecord>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(&format!(
            "SELECT {} FROM artifacts a
             JOIN artifact_deps d ON d.artifact_id = a.id
             WHERE d.depends_on = ?1 ORDER BY a.id",
            ARTIFACT_COLUMNS
                .split(", ")
                .map(|column| format!("a.{column}"))
                .collect::<Vec<_>>()
                .join(", ")
        ))?;
        let rows = statement.query_map(params![artifact_id], artifact_from_row)?;
        rows.collect()
    }

    pub fn pin_artifact(&self, artifact_id: &str, client_id: &str, now: u64) -> DbResult<bool> {
        let connection = self.conn()?;
        let changed = connection.execute(
            "INSERT OR IGNORE INTO pins(artifact_id, client_id, created_at) VALUES(?1, ?2, ?3)",
            params![artifact_id, client_id, now as i64],
        )?;
        Ok(changed > 0)
    }

    pub fn unpin_artifact(&self, artifact_id: &str, client_id: &str) -> DbResult<bool> {
        let connection = self.conn()?;
        let changed = connection.execute(
            "DELETE FROM pins WHERE artifact_id = ?1 AND client_id = ?2",
            params![artifact_id, client_id],
        )?;
        Ok(changed > 0)
    }

    pub fn pins_for_artifact(&self, artifact_id: &str) -> DbResult<Vec<PinInfo>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(
            "SELECT artifact_id, client_id, created_at FROM pins WHERE artifact_id = ?1 ORDER BY created_at",
        )?;
        let rows = statement.query_map(params![artifact_id], |row| {
            Ok(PinInfo {
                artifact_id: row.get(0)?,
                client_id: row.get(1)?,
                created_at: row.get::<_, i64>(2)? as u64,
            })
        })?;
        rows.collect()
    }

    pub fn pins_for_client(&self, client_id: &str) -> DbResult<Vec<PinInfo>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(
            "SELECT artifact_id, client_id, created_at FROM pins WHERE client_id = ?1 ORDER BY created_at",
        )?;
        let rows = statement.query_map(params![client_id], |row| {
            Ok(PinInfo {
                artifact_id: row.get(0)?,
                client_id: row.get(1)?,
                created_at: row.get::<_, i64>(2)? as u64,
            })
        })?;
        rows.collect()
    }

    pub fn add_lease(
        &self,
        id: &str,
        artifact_id: &str,
        owner: &str,
        expires_at: u64,
        now: u64,
    ) -> DbResult<()> {
        let connection = self.conn()?;
        connection.execute(
            "INSERT OR REPLACE INTO leases(id, artifact_id, owner, expires_at, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![id, artifact_id, owner, expires_at as i64, now as i64],
        )?;
        Ok(())
    }

    pub fn delete_lease(&self, id: &str) -> DbResult<bool> {
        let connection = self.conn()?;
        let changed = connection.execute("DELETE FROM leases WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }

    pub fn leases_for_artifact(&self, artifact_id: &str, now: u64) -> DbResult<Vec<LeaseInfo>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(
            "SELECT id, artifact_id, owner, expires_at, created_at FROM leases
             WHERE artifact_id = ?1 AND expires_at > ?2 ORDER BY expires_at",
        )?;
        let rows = statement.query_map(params![artifact_id, now as i64], |row| {
            Ok(LeaseInfo {
                id: row.get(0)?,
                artifact_id: row.get(1)?,
                owner: row.get(2)?,
                expires_at: row.get::<_, i64>(3)? as u64,
                created_at: row.get::<_, i64>(4)? as u64,
            })
        })?;
        rows.collect()
    }

    pub fn purge_expired_leases(&self, now: u64) -> DbResult<usize> {
        let connection = self.conn()?;
        let changed = connection.execute(
            "DELETE FROM leases WHERE expires_at <= ?1",
            params![now as i64],
        )?;
        Ok(changed)
    }

    // ------------------------------------------------------------------
    // Actions
    // ------------------------------------------------------------------

    pub fn get_action(&self, id: &str) -> DbResult<Option<ActionInfo>> {
        let connection = self.conn()?;
        connection
            .query_row(
                &format!("SELECT {ACTION_COLUMNS} FROM actions WHERE id = ?1"),
                params![id],
                action_from_row,
            )
            .optional()
    }

    pub fn list_actions(&self, status: Option<&str>, limit: usize) -> DbResult<Vec<ActionInfo>> {
        let connection = self.conn()?;
        let mut statement;
        let rows = match status {
            Some(status) => {
                statement = connection.prepare(&format!(
                    "SELECT {ACTION_COLUMNS} FROM actions WHERE status = ?1 ORDER BY created_at DESC LIMIT ?2"
                ))?;
                statement.query_map(params![status, limit as i64], action_from_row)?
            }
            None => {
                statement = connection.prepare(&format!(
                    "SELECT {ACTION_COLUMNS} FROM actions ORDER BY created_at DESC LIMIT ?1"
                ))?;
                statement.query_map(params![limit as i64], action_from_row)?
            }
        };
        rows.collect()
    }

    pub fn find_active_action(&self, action_key: &str) -> DbResult<Option<ActionInfo>> {
        let connection = self.conn()?;
        connection
            .query_row(
                &format!(
                    "SELECT {ACTION_COLUMNS} FROM actions
                     WHERE action_key = ?1 AND status IN ('queued', 'blocked', 'running')
                     ORDER BY created_at ASC LIMIT 1"
                ),
                params![action_key],
                action_from_row,
            )
            .optional()
    }

    pub fn find_succeeded_action(&self, action_key: &str) -> DbResult<Option<ActionInfo>> {
        let connection = self.conn()?;
        connection
            .query_row(
                &format!(
                    "SELECT {} FROM actions a
                     LEFT JOIN artifacts r ON r.id = a.result_artifact_id
                     WHERE a.action_key = ?1 AND a.status = 'succeeded'
                       AND (a.result_artifact_id IS NULL OR r.state = 'live')
                     ORDER BY a.finished_at DESC LIMIT 1",
                    ACTION_COLUMNS
                        .split(", ")
                        .map(|column| format!("a.{column}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                params![action_key],
                action_from_row,
            )
            .optional()
    }

    pub fn insert_action(&self, action: &ActionInfo) -> DbResult<bool> {
        let env = serde_json::to_string(&action.env).unwrap_or_else(|_| "{}".into());
        let outputs = serde_json::to_string(&action.outputs).unwrap_or_else(|_| "[]".into());
        let connection = self.conn()?;
        let changed = connection.execute(
            "INSERT OR IGNORE INTO actions
             (id, action_key, status, profile, client_id, command, cwd, env, outputs, optimization, os, arch, compiler_version, module_checksum, artifact_id, priority, threads, worker_id, created_at, started_at, finished_at, error, result_artifact_id, attempts, timeout_secs, callback_url, rebuild_cost_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27)",
            params![
                action.id,
                action.action_key,
                action.status.as_str(),
                action.profile.as_str(),
                action.client_id,
                action.command,
                action.cwd,
                env,
                outputs,
                action.optimization as i64,
                action.target.os,
                action.target.arch,
                action.target.compiler_version,
                action.module_checksum,
                action.artifact_id,
                action.priority as i64,
                action.threads as i64,
                action.worker_id,
                action.created_at as i64,
                action.started_at.map(|value| value as i64),
                action.finished_at.map(|value| value as i64),
                action.error,
                action.result_artifact_id,
                action.attempts as i64,
                action.timeout_secs as i64,
                action.callback_url,
                action.rebuild_cost_ms as i64
            ],
        )?;
        Ok(changed > 0)
    }

    pub fn claim_action(&self, worker_id: &str, now: u64) -> DbResult<Option<ActionInfo>> {
        let mut connection = self.conn()?;
        let transaction = connection.transaction()?;
        let id: Option<String> = transaction
            .query_row(
                "SELECT id FROM actions WHERE status = 'queued'
                 ORDER BY priority DESC, created_at ASC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let Some(id) = id else {
            transaction.commit()?;
            return Ok(None);
        };
        transaction.execute(
            "UPDATE actions SET status = 'running', worker_id = ?2, started_at = ?3,
                attempts = attempts + 1
             WHERE id = ?1 AND status = 'queued'",
            params![id, worker_id, now as i64],
        )?;
        transaction.commit()?;
        self.get_action(&id)
    }

    pub fn finish_action(
        &self,
        id: &str,
        status: ActionStatus,
        error: Option<&str>,
        result_artifact_id: Option<&str>,
        now: u64,
    ) -> DbResult<()> {
        let connection = self.conn()?;
        connection.execute(
            "UPDATE actions SET status = ?2, error = ?3, result_artifact_id = COALESCE(?4, result_artifact_id), finished_at = ?5
             WHERE id = ?1",
            params![id, status.as_str(), error, result_artifact_id, now as i64],
        )?;
        Ok(())
    }

    pub fn requeue_action(&self, id: &str, error: &str) -> DbResult<()> {
        let connection = self.conn()?;
        connection.execute(
            "UPDATE actions SET status = 'queued', worker_id = NULL, started_at = NULL, error = ?2
             WHERE id = ?1 AND status = 'running'",
            params![id, error],
        )?;
        Ok(())
    }

    pub fn fail_action(&self, id: &str, error: &str, now: u64) -> DbResult<()> {
        self.finish_action(id, ActionStatus::Failed, Some(error), None, now)
    }

    pub fn stale_running_actions(&self, cutoff: u64) -> DbResult<Vec<ActionInfo>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(&format!(
            "SELECT {ACTION_COLUMNS} FROM actions WHERE status = 'running' AND started_at < ?1"
        ))?;
        let rows = statement.query_map(params![cutoff as i64], action_from_row)?;
        rows.collect()
    }

    pub fn add_action_dependency(
        &self,
        action_id: &str,
        depends_on_action_id: &str,
    ) -> DbResult<()> {
        if action_id == depends_on_action_id {
            return Ok(());
        }
        let connection = self.conn()?;
        connection.execute(
            "INSERT OR IGNORE INTO action_deps(action_id, depends_on_action_id) VALUES(?1, ?2)",
            params![action_id, depends_on_action_id],
        )?;
        Ok(())
    }

    /// Returns `(dependency action id, dependency status)` pairs.
    pub fn action_dependencies(&self, action_id: &str) -> DbResult<Vec<(String, String)>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(
            "SELECT d.depends_on_action_id, a.status FROM action_deps d
             JOIN actions a ON a.id = d.depends_on_action_id
             WHERE d.action_id = ?1",
        )?;
        let rows = statement.query_map(params![action_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }

    pub fn blocked_dependents(&self, action_id: &str) -> DbResult<Vec<String>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(
            "SELECT d.action_id FROM action_deps d
             JOIN actions a ON a.id = d.action_id
             WHERE d.depends_on_action_id = ?1 AND a.status = 'blocked'",
        )?;
        let rows = statement.query_map(params![action_id], |row| row.get(0))?;
        rows.collect()
    }

    pub fn set_action_status(&self, id: &str, status: ActionStatus) -> DbResult<()> {
        let connection = self.conn()?;
        connection.execute(
            "UPDATE actions SET status = ?2 WHERE id = ?1",
            params![id, status.as_str()],
        )?;
        Ok(())
    }

    pub fn active_action_count_for_artifact(&self, artifact_id: &str) -> DbResult<u64> {
        let connection = self.conn()?;
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM actions WHERE artifact_id = ?1
             AND status IN ('queued', 'blocked', 'running')",
            params![artifact_id],
            |row| row.get(0),
        )?;
        Ok(count as u64)
    }

    pub fn count_actions(&self, status: &str) -> DbResult<u64> {
        let connection = self.conn()?;
        let count: i64 = connection.query_row(
            "SELECT COUNT(*) FROM actions WHERE status = ?1",
            params![status],
            |row| row.get(0),
        )?;
        Ok(count as u64)
    }

    // ------------------------------------------------------------------
    // Reverse-map artifact locations
    // ------------------------------------------------------------------

    pub fn replace_locations(
        &self,
        artifact_id: &str,
        client_id: &str,
        locations: &[elastic_core::LocationReport],
        now: u64,
    ) -> DbResult<Vec<ArtifactLocation>> {
        let mut connection = self.conn()?;
        let transaction = connection.transaction()?;
        transaction.execute(
            "DELETE FROM artifact_locations WHERE artifact_id = ?1 AND client_id = ?2",
            params![artifact_id, client_id],
        )?;
        for location in locations {
            if location.path.trim().is_empty() {
                continue;
            }
            transaction.execute(
                "INSERT OR REPLACE INTO artifact_locations
                 (artifact_id, client_id, path, checksum, reported_at, verified_at, valid)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL, 1)",
                params![
                    artifact_id,
                    client_id,
                    location.path,
                    location.checksum,
                    now as i64
                ],
            )?;
        }
        transaction.commit()?;
        self.list_locations_for_artifact(artifact_id)
    }

    pub fn list_locations_for_artifact(
        &self,
        artifact_id: &str,
    ) -> DbResult<Vec<ArtifactLocation>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(
            "SELECT artifact_id, client_id, path, checksum, reported_at, verified_at, valid
             FROM artifact_locations WHERE artifact_id = ?1 ORDER BY client_id, path",
        )?;
        let rows = statement.query_map(params![artifact_id], location_from_row)?;
        rows.collect()
    }

    pub fn list_locations_for_client(&self, client_id: &str) -> DbResult<Vec<ArtifactLocation>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(
            "SELECT artifact_id, client_id, path, checksum, reported_at, verified_at, valid
             FROM artifact_locations WHERE client_id = ?1 ORDER BY artifact_id, path",
        )?;
        let rows = statement.query_map(params![client_id], location_from_row)?;
        rows.collect()
    }

    pub fn list_valid_locations(&self) -> DbResult<Vec<ArtifactLocation>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(
            "SELECT artifact_id, client_id, path, checksum, reported_at, verified_at, valid
             FROM artifact_locations WHERE valid = 1 ORDER BY artifact_id, client_id, path",
        )?;
        let rows = statement.query_map([], location_from_row)?;
        rows.collect()
    }

    pub fn delete_locations(&self, artifact_id: &str, client_id: &str) -> DbResult<usize> {
        let connection = self.conn()?;
        let changed = connection.execute(
            "DELETE FROM artifact_locations WHERE artifact_id = ?1 AND client_id = ?2",
            params![artifact_id, client_id],
        )?;
        Ok(changed)
    }

    pub fn set_location_valid(
        &self,
        artifact_id: &str,
        client_id: &str,
        path: &str,
        valid: bool,
        verified_at: Option<u64>,
    ) -> DbResult<()> {
        let connection = self.conn()?;
        connection.execute(
            "UPDATE artifact_locations SET valid = ?4, verified_at = ?5
             WHERE artifact_id = ?1 AND client_id = ?2 AND path = ?3",
            params![
                artifact_id,
                client_id,
                path,
                if valid { 1 } else { 0 },
                verified_at.map(|value| value as i64)
            ],
        )?;
        Ok(())
    }

    pub fn artifact_ids_with_valid_locations(&self) -> DbResult<Vec<String>> {
        let connection = self.conn()?;
        let mut statement = connection
            .prepare("SELECT DISTINCT artifact_id FROM artifact_locations WHERE valid = 1")?;
        let rows = statement.query_map([], |row| row.get(0))?;
        rows.collect()
    }

    // ------------------------------------------------------------------
    // Workers
    // ------------------------------------------------------------------

    pub fn upsert_worker(&self, worker: &WorkerInfo) -> DbResult<()> {
        let connection = self.conn()?;
        connection.execute(
            "INSERT INTO workers
             (id, url, kind, os, arch, max_concurrency, status, registered_at, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
             ON CONFLICT(id) DO UPDATE SET
                url = excluded.url,
                kind = excluded.kind,
                os = excluded.os,
                arch = excluded.arch,
                max_concurrency = excluded.max_concurrency,
                status = excluded.status,
                last_seen = excluded.last_seen",
            params![
                worker.worker_id,
                worker.url,
                worker.kind,
                worker.os,
                worker.arch,
                worker.max_concurrency as i64,
                worker.status,
                worker.registered_at as i64
            ],
        )?;
        Ok(())
    }

    pub fn touch_worker(&self, id: &str, now: u64) -> DbResult<()> {
        let connection = self.conn()?;
        connection.execute(
            "UPDATE workers SET last_seen = ?2, status = 'online' WHERE id = ?1",
            params![id, now as i64],
        )?;
        Ok(())
    }

    pub fn list_workers(&self) -> DbResult<Vec<WorkerInfo>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(
            "SELECT id, url, kind, os, arch, max_concurrency, status, registered_at, last_seen
             FROM workers ORDER BY registered_at",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(WorkerInfo {
                worker_id: row.get(0)?,
                url: row.get(1)?,
                kind: row.get(2)?,
                os: row.get(3)?,
                arch: row.get(4)?,
                max_concurrency: row.get::<_, i64>(5)? as u32,
                status: row.get(6)?,
                registered_at: row.get::<_, i64>(7)? as u64,
                last_seen: row.get::<_, i64>(8)? as u64,
            })
        })?;
        rows.collect()
    }

    // ------------------------------------------------------------------
    // Events and GC runs
    // ------------------------------------------------------------------

    pub fn insert_event(
        &self,
        ts: u64,
        kind: &str,
        message: &str,
        details: &serde_json::Value,
    ) -> DbResult<i64> {
        let connection = self.conn()?;
        connection.execute(
            "INSERT INTO events(ts, kind, message, details) VALUES(?1, ?2, ?3, ?4)",
            params![ts as i64, kind, message, details.to_string()],
        )?;
        Ok(connection.last_insert_rowid())
    }

    pub fn list_events(
        &self,
        kind: Option<&str>,
        since_id: Option<i64>,
        limit: usize,
    ) -> DbResult<Vec<EventRecord>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(
            "SELECT id, ts, kind, message, details FROM events
             WHERE (?1 IS NULL OR kind = ?1) AND (?2 IS NULL OR id > ?2)
             ORDER BY id DESC LIMIT ?3",
        )?;
        let rows = statement.query_map(params![kind, since_id, limit as i64], |row| {
            let details: String = row.get(4)?;
            Ok(EventRecord {
                id: row.get(0)?,
                ts: row.get::<_, i64>(1)? as u64,
                kind: row.get(2)?,
                message: row.get(3)?,
                details: serde_json::from_str(&details).unwrap_or(serde_json::Value::Null),
            })
        })?;
        rows.collect()
    }

    pub fn insert_gc_run(&self, report: &GcReport) -> DbResult<()> {
        let details = serde_json::json!({
            "dry_run": report.dry_run,
            "restored": report.restored,
            "skipped_pinned": report.skipped_pinned,
            "skipped_leased": report.skipped_leased,
            "live_bytes_before": report.live_bytes_before,
            "cache_limit_bytes": report.cache_limit_bytes,
            "notes": report.notes,
        });
        let connection = self.conn()?;
        connection.execute(
            "INSERT INTO gc_runs
             (id, reason, started_at, finished_at, trashed, deleted, bytes_freed, live_bytes_after, trash_bytes_after, details)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                report.run_id,
                report.reason,
                report.started_at as i64,
                report.finished_at as i64,
                report.trashed as i64,
                report.deleted as i64,
                report.bytes_freed as i64,
                report.live_bytes_after as i64,
                report.trash_bytes_after as i64,
                details.to_string()
            ],
        )?;
        Ok(())
    }

    pub fn list_gc_runs(&self, limit: usize) -> DbResult<Vec<GcRunRecord>> {
        let connection = self.conn()?;
        let mut statement = connection.prepare(
            "SELECT id, reason, started_at, finished_at, trashed, deleted, bytes_freed,
                    live_bytes_after, trash_bytes_after, details
             FROM gc_runs ORDER BY started_at DESC LIMIT ?1",
        )?;
        let rows = statement.query_map(params![limit as i64], |row| {
            let details: String = row.get(9)?;
            Ok(GcRunRecord {
                run_id: row.get(0)?,
                reason: row.get(1)?,
                started_at: row.get::<_, i64>(2)? as u64,
                finished_at: row.get::<_, i64>(3)? as u64,
                trashed: row.get::<_, i64>(4)? as usize,
                deleted: row.get::<_, i64>(5)? as usize,
                bytes_freed: row.get::<_, i64>(6)? as u64,
                live_bytes_after: row.get::<_, i64>(7)? as u64,
                trash_bytes_after: row.get::<_, i64>(8)? as u64,
                details: serde_json::from_str(&details).unwrap_or(serde_json::Value::Null),
            })
        })?;
        rows.collect()
    }

    pub fn stats(&self) -> DbResult<DbStats> {
        let connection = self.conn()?;
        let count = |sql: &str| -> DbResult<u64> {
            Ok(connection.query_row(sql, [], |row| row.get::<_, i64>(0))? as u64)
        };
        Ok(DbStats {
            clients_total: count("SELECT COUNT(*) FROM clients")?,
            clients_online: count("SELECT COUNT(*) FROM clients WHERE status = 'online'")?,
            clients_offline: count("SELECT COUNT(*) FROM clients WHERE status = 'offline'")?,
            packages: count("SELECT COUNT(*) FROM packages")?,
            artifacts_live: count("SELECT COUNT(*) FROM artifacts WHERE state = 'live'")?,
            artifacts_pending: count("SELECT COUNT(*) FROM artifacts WHERE state = 'pending'")?,
            artifacts_trashed: count("SELECT COUNT(*) FROM artifacts WHERE state = 'trash'")?,
            live_bytes: count(
                "SELECT COALESCE(SUM(size_bytes),0) FROM artifacts WHERE state = 'live'",
            )?,
            trash_bytes: count(
                "SELECT COALESCE(SUM(size_bytes),0) FROM artifacts WHERE state = 'trash'",
            )?,
            queue_queued: count("SELECT COUNT(*) FROM actions WHERE status = 'queued'")?,
            queue_blocked: count("SELECT COUNT(*) FROM actions WHERE status = 'blocked'")?,
            queue_running: count("SELECT COUNT(*) FROM actions WHERE status = 'running'")?,
            actions_succeeded: count("SELECT COUNT(*) FROM actions WHERE status = 'succeeded'")?,
            actions_failed: count("SELECT COUNT(*) FROM actions WHERE status = 'failed'")?,
            gc_runs: count("SELECT COUNT(*) FROM gc_runs")?,
            events: count("SELECT COUNT(*) FROM events")?,
        })
    }
}

fn table_has_column(connection: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn client_from_row(row: &Row<'_>) -> rusqlite::Result<ClientInfo> {
    let mode: String = row.get(3)?;
    let status: String = row.get(9)?;
    Ok(ClientInfo {
        client_id: row.get(0)?,
        repo_path: row.get(1)?,
        host_repo_path: row.get(2)?,
        mode: ClientMode::parse(&mode).ok_or_else(|| invalid_column("mode", &mode))?,
        callback_url: row.get(4)?,
        os: row.get(5)?,
        arch: row.get(6)?,
        compiler_version: row.get(7)?,
        max_threads: row.get::<_, i64>(8)? as u32,
        status: ClientStatus::parse(&status),
        registered_at: row.get::<_, i64>(10)? as u64,
        last_seen: row.get::<_, i64>(11)? as u64,
    })
}

fn package_from_row(row: &Row<'_>) -> rusqlite::Result<PackageInfo> {
    let outputs: String = row.get(6)?;
    let dependencies: String = row.get(7)?;
    Ok(PackageInfo {
        name: row.get(0)?,
        version: row.get(1)?,
        module_checksum: row.get(2)?,
        source_artifact_id: row.get(3)?,
        source_size: row.get::<_, i64>(4)? as u64,
        build_command: row.get(5)?,
        outputs: serde_json::from_str(&outputs).unwrap_or_default(),
        dependencies: serde_json::from_str::<Vec<PackageDependency>>(&dependencies)
            .unwrap_or_default(),
        created_at: row.get::<_, i64>(8)? as u64,
    })
}

fn artifact_from_row(row: &Row<'_>) -> rusqlite::Result<ArtifactRecord> {
    let kind: String = row.get(1)?;
    let profile: String = row.get(2)?;
    let state: String = row.get(12)?;
    let metadata: String = row.get(17)?;
    let blob: Option<String> = row.get(9)?;
    let info = ArtifactInfo {
        id: row.get(0)?,
        kind: ArtifactKind::parse(&kind).ok_or_else(|| invalid_column("kind", &kind))?,
        module_checksum: row.get(3)?,
        profile: BuildProfile::parse(&profile)
            .ok_or_else(|| invalid_column("profile", &profile))?,
        optimization: row.get::<_, i64>(4)? as u8,
        target: Target::new(
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, String>(7)?,
        ),
        variant: row.get(8)?,
        size_bytes: row.get::<_, i64>(10)? as u64,
        content_checksum: blob.clone(),
        rebuild_cost_ms: row.get::<_, i64>(11)? as u64,
        state: ArtifactState::parse(&state).ok_or_else(|| invalid_column("state", &state))?,
        created_at: row.get::<_, i64>(13)? as u64,
        last_used_at: row.get::<_, i64>(14)? as u64,
        trashed_at: row.get::<_, Option<i64>>(15)?.map(|value| value as u64),
        peak_refs: row.get::<_, i64>(16)? as u64,
        metadata: serde_json::from_str(&metadata).unwrap_or(serde_json::Value::Null),
        download_url: None,
    };
    Ok(ArtifactRecord { info, blob })
}

fn action_from_row(row: &Row<'_>) -> rusqlite::Result<ActionInfo> {
    let status: String = row.get(2)?;
    let profile: String = row.get(3)?;
    let env: String = row.get(7)?;
    let outputs: String = row.get(8)?;
    Ok(ActionInfo {
        id: row.get(0)?,
        action_key: row.get(1)?,
        status: ActionStatus::parse(&status),
        profile: BuildProfile::parse(&profile)
            .ok_or_else(|| invalid_column("profile", &profile))?,
        client_id: row.get(4)?,
        command: row.get(5)?,
        cwd: row.get(6)?,
        env: serde_json::from_str::<BTreeMap<String, String>>(&env).unwrap_or_default(),
        outputs: serde_json::from_str(&outputs).unwrap_or_default(),
        optimization: row.get::<_, i64>(9)? as u8,
        target: Target::new(
            row.get::<_, String>(10)?,
            row.get::<_, String>(11)?,
            row.get::<_, String>(12)?,
        ),
        module_checksum: row.get(13)?,
        artifact_id: row.get(14)?,
        priority: row.get::<_, i64>(15)? as i32,
        threads: row.get::<_, i64>(16)? as u32,
        worker_id: row.get(17)?,
        created_at: row.get::<_, i64>(18)? as u64,
        started_at: row.get::<_, Option<i64>>(19)?.map(|value| value as u64),
        finished_at: row.get::<_, Option<i64>>(20)?.map(|value| value as u64),
        error: row.get(21)?,
        result_artifact_id: row.get(22)?,
        attempts: row.get::<_, i64>(23)? as u32,
        timeout_secs: row.get::<_, i64>(24)? as u64,
        callback_url: row.get(25)?,
        rebuild_cost_ms: row.get::<_, i64>(26)? as u64,
    })
}

fn location_from_row(row: &Row<'_>) -> rusqlite::Result<ArtifactLocation> {
    Ok(ArtifactLocation {
        artifact_id: row.get(0)?,
        client_id: row.get(1)?,
        path: row.get(2)?,
        checksum: row.get(3)?,
        reported_at: row.get::<_, i64>(4)? as u64,
        verified_at: row.get::<_, Option<i64>>(5)?.map(|value| value as u64),
        valid: row.get::<_, i64>(6)? != 0,
    })
}

fn invalid_column(column: &str, value: &str) -> rusqlite::Error {
    rusqlite::Error::InvalidColumnType(
        0,
        format!("invalid {column}: {value}"),
        rusqlite::types::Type::Text,
    )
}
