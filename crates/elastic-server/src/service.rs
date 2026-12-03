use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use elastic_core::{
    compute_action_key, compute_module_checksum, now_ms, AddDependencyRequest,
    AddDependencyResponse, AddRefRequest, ArtifactDetail, ArtifactInfo, ArtifactKey, ArtifactKind,
    ArtifactLocation, ArtifactState, BuildPackageResponse, BuildProfile, CacheEntryQuery,
    CacheLookupRequest, ClientDeleteResponse, ClientInfo, DependencyInfo, DependencyMarker,
    DependencyRefInfo, DownloadPolicy, GcRequest, LeaseInfo, LeaseRequest, LocationValidation,
    Manifest, PackageBuildQuery, PackageDependency, PackageInfo, PinInfo, PinRequest,
    PrebuiltBinaryQuery, RegisterClientRequest, RemoveDependencyResponse, ReportLocationsRequest,
    ScanPayload, ScanResult, SubmitActionRequest, SubmitActionResponse, Target,
    WorkerArtifactUploadResponse,
};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::db::ArtifactRecord;
use crate::error::ApiError;
use crate::gc;
use crate::state::AppState;

pub type ServiceResult<T> = Result<T, ApiError>;

const SOURCE_VARIANT: &str = "package-source";
const BINARY_VARIANT: &str = "package-build";
const LEASE_DEFAULT_SECS: u64 = 300;

pub fn source_key(module_checksum: &str) -> ArtifactKey {
    ArtifactKey::new(
        ArtifactKind::Source,
        module_checksum,
        BuildProfile::Release, // source is shared between debug and release
        0,
        Target::portable(),
        Some(SOURCE_VARIANT.to_string()),
    )
}

pub fn binary_key(
    module_checksum: &str,
    profile: BuildProfile,
    optimization: u8,
    target: &Target,
) -> ArtifactKey {
    ArtifactKey::new(
        ArtifactKind::Binary,
        module_checksum,
        profile,
        optimization,
        target.clone(),
        Some(BINARY_VARIANT.to_string()),
    )
}

fn make_artifact(
    key: &ArtifactKey,
    state: ArtifactState,
    blob: Option<String>,
    size_bytes: u64,
    rebuild_cost_ms: u64,
    metadata: Value,
    now: u64,
) -> ArtifactRecord {
    ArtifactRecord {
        info: ArtifactInfo {
            id: key.id(),
            kind: key.kind,
            module_checksum: Some(key.module_checksum.clone()),
            profile: key.profile,
            optimization: key.optimization,
            target: key.target.clone(),
            variant: key.variant.clone(),
            size_bytes,
            content_checksum: blob.as_ref().map(|blob| blob.clone()),
            rebuild_cost_ms,
            state,
            created_at: now,
            last_used_at: now,
            trashed_at: None,
            peak_refs: 0,
            metadata,
            download_url: None,
        },
        blob,
    }
}

fn info(state: &AppState, record: &ArtifactRecord) -> ArtifactInfo {
    state.artifact_info(record)
}

fn target_from_parts(
    os: Option<String>,
    arch: Option<String>,
    compiler_version: Option<String>,
) -> Target {
    let local = Target::local();
    Target::new(
        os.unwrap_or(local.os),
        arch.unwrap_or(local.arch),
        compiler_version.unwrap_or(local.compiler_version),
    )
}

fn client_target(client: &ClientInfo) -> Target {
    Target::new(
        client.os.clone(),
        client.arch.clone(),
        client.compiler_version.clone(),
    )
}

fn directory_size(root: &Path) -> u64 {
    elastic_core::checksum::collect_module_files(root)
        .map(|files| {
            files
                .iter()
                .filter_map(|(_, path)| fs::metadata(path).ok())
                .map(|metadata| metadata.len())
                .sum()
        })
        .unwrap_or(0)
}

fn source_artifact(state: &AppState, module_checksum: &str) -> ServiceResult<ArtifactRecord> {
    let key = source_key(module_checksum);
    let record = state
        .db
        .get_artifact(&key.id())
        .map_err(|err| ApiError::db("load source artifact", err))?
        .ok_or_else(|| {
            ApiError::conflict(
                "package_source_missing",
                "package source artifact is missing from the cache; publish the package again",
            )
        })?;
    if record.blob.is_none() {
        return Err(ApiError::conflict(
            "package_source_missing",
            "package source blob is missing; publish the package again",
        ));
    }
    let mut record = record;
    if record.info.state == ArtifactState::Trash {
        state
            .db
            .set_artifact_state(&record.info.id, ArtifactState::Live, None)
            .map_err(|err| ApiError::db("restore source artifact", err))?;
        record.info.state = ArtifactState::Live;
    }
    Ok(record)
}

fn ensure_source_artifact(
    state: &AppState,
    package: &PackageInfo,
    blob: Option<String>,
    size: u64,
    now: u64,
) -> ServiceResult<ArtifactRecord> {
    let key = source_key(&package.module_checksum);
    let id = key.id();
    if let Some(mut record) = state
        .db
        .get_artifact(&id)
        .map_err(|err| ApiError::db("load source artifact", err))?
    {
        if record.info.state == ArtifactState::Trash {
            state
                .db
                .set_artifact_state(&id, ArtifactState::Live, None)
                .map_err(|err| ApiError::db("restore source artifact", err))?;
            record.info.state = ArtifactState::Live;
        }
        if record.blob.is_some() {
            return Ok(record);
        }
        if let Some(blob) = &blob {
            state
                .db
                .set_artifact_live(&id, blob, size, &record.info.metadata, 0, now)
                .map_err(|err| ApiError::db("restore source blob", err))?;
            record.blob = Some(blob.clone());
            record.info.state = ArtifactState::Live;
            return Ok(record);
        }
        return Err(ApiError::conflict(
            "package_source_missing",
            "package source blob is missing; publish the package again",
        ));
    }

    let Some(blob) = blob else {
        return Err(ApiError::conflict(
            "package_source_missing",
            "package source is unknown; publish the package source first",
        ));
    };
    let record = make_artifact(
        &key,
        ArtifactState::Live,
        Some(blob),
        size,
        100,
        json!({
            "package_name": package.name,
            "package_version": package.version,
            "module_checksum": package.module_checksum,
        }),
        now,
    );
    state
        .db
        .upsert_artifact(&record)
        .map_err(|err| ApiError::db("store source artifact", err))?;
    Ok(record)
}

pub fn publish_package(
    state: &AppState,
    name: &str,
    version: &str,
    bytes: &[u8],
) -> ServiceResult<PackageInfo> {
    if name.trim().is_empty() || version.trim().is_empty() {
        return Err(ApiError::bad_request(
            "package name and version are required",
        ));
    }
    if bytes.is_empty() {
        return Err(ApiError::bad_request("package source archive is empty"));
    }
    let now = now_ms();
    let temp = tempfile::tempdir().map_err(|err| ApiError::internal(err.to_string()))?;
    let extracted = elastic_core::extract_tar_gz(bytes, temp.path())
        .map_err(|err| ApiError::bad_request(format!("invalid package archive: {err}")))?;
    if extracted.is_empty() {
        return Err(ApiError::bad_request("package archive contains no files"));
    }
    let manifest = Manifest::load(temp.path())
        .map_err(|err| ApiError::bad_request(format!("invalid manifest: {err}")))?;
    if let Some(manifest) = &manifest {
        manifest
            .validate()
            .map_err(|err| ApiError::bad_request(format!("invalid manifest: {err}")))?;
        if let Some(package) = &manifest.package {
            if package.name != name || package.version != version {
                return Err(ApiError::conflict(
                    "manifest_mismatch",
                    format!(
                        "manifest declares {}@{} but request declares {}@{}",
                        package.name, package.version, name, version
                    ),
                ));
            }
        }
    }
    let module_checksum = compute_module_checksum(temp.path())
        .map_err(|err| ApiError::bad_request(format!("cannot checksum package: {err}")))?;
    let source_size = directory_size(temp.path());

    let existing = state
        .db
        .get_package(name, version)
        .map_err(|err| ApiError::db("load package", err))?;
    if let Some(existing) = existing {
        if existing.module_checksum != module_checksum {
            return Err(ApiError::conflict(
                "package_version_conflict",
                format!("{name}@{version} is already published with a different module checksum"),
            )
            .with_details(json!({
                "existing_checksum": existing.module_checksum,
                "incoming_checksum": module_checksum,
            })));
        }
        ensure_source_artifact(
            state,
            &existing,
            Some(elastic_core::sha256_hex(bytes)),
            bytes.len() as u64,
            now,
        )?;
        return Ok(existing);
    }
    if let Some(existing) = state
        .db
        .package_by_checksum(&module_checksum)
        .map_err(|err| ApiError::db("load package by checksum", err))?
    {
        return Err(ApiError::conflict(
            "module_checksum_conflict",
            format!(
                "this exact module is already published as {}@{}",
                existing.name, existing.version
            ),
        )
        .with_details(json!({
            "name": existing.name,
            "version": existing.version,
        })));
    }

    let blob = state
        .store
        .put(bytes)
        .map_err(|err| ApiError::internal(format!("store package source: {err}")))?;
    let build_command = manifest
        .as_ref()
        .and_then(|manifest| manifest.build.as_ref())
        .map(|build| build.command.clone());
    let outputs = manifest
        .as_ref()
        .and_then(|manifest| manifest.build.as_ref())
        .map(|build| build.outputs.clone())
        .unwrap_or_default();
    let dependencies = manifest
        .as_ref()
        .map(|manifest| {
            manifest
                .dependencies
                .iter()
                .map(|(dep_name, dep_version)| PackageDependency {
                    name: dep_name.clone(),
                    version: dep_version.clone(),
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let source_artifact_id = source_key(&module_checksum).id();
    let package = PackageInfo {
        name: name.to_string(),
        version: version.to_string(),
        module_checksum,
        source_artifact_id,
        source_size,
        build_command,
        outputs,
        dependencies,
        created_at: now,
    };
    ensure_source_artifact(state, &package, Some(blob), bytes.len() as u64, now)?;
    if let Err(err) = state.db.insert_package(&package) {
        if let Some(existing) = state
            .db
            .get_package(name, version)
            .map_err(|err| ApiError::db("load concurrently published package", err))?
        {
            if existing.module_checksum == package.module_checksum {
                return Ok(existing);
            }
        }
        return Err(if err.to_string().contains("UNIQUE") {
            ApiError::conflict(
                "package_version_conflict",
                format!("{name}@{version} was published concurrently"),
            )
        } else {
            ApiError::db("insert package", err)
        });
    }
    state.log(
        "package",
        format!("published package {name}@{version}"),
        json!({
            "name": name,
            "version": version,
            "module_checksum": package.module_checksum,
            "source_size": package.source_size,
        }),
    );
    Ok(package)
}

pub fn get_package(state: &AppState, name: &str, version: &str) -> ServiceResult<PackageInfo> {
    state
        .db
        .get_package(name, version)
        .map_err(|err| ApiError::db("load package", err))?
        .ok_or_else(|| {
            ApiError::not_found(format!("package {name}@{version} does not exist"))
                .with_details(json!({ "need_source": true }))
        })
}

pub fn package_source_bytes(state: &AppState, package: &PackageInfo) -> ServiceResult<Vec<u8>> {
    let record = source_artifact(state, &package.module_checksum)?;
    let blob = record
        .blob
        .ok_or_else(|| ApiError::internal("source artifact has no blob"))?;
    state
        .store
        .get(&blob)
        .map_err(|err| ApiError::internal(format!("read source blob: {err}")))
}

pub fn publish_prebuilt_binary(
    state: &AppState,
    name: &str,
    version: &str,
    query: &PrebuiltBinaryQuery,
    bytes: &[u8],
) -> ServiceResult<ArtifactInfo> {
    let package = get_package(state, name, version)?;
    if bytes.is_empty() {
        return Err(ApiError::bad_request("binary archive is empty"));
    }
    let settings = state.settings_snapshot();
    let profile = query.profile.unwrap_or(settings.default_build_profile);
    let optimization = query.optimization.unwrap_or(settings.default_optimization);
    if optimization > 3 {
        return Err(ApiError::bad_request(
            "optimization must be between 0 and 3",
        ));
    }
    let target = target_from_parts(
        query.os.clone(),
        query.arch.clone(),
        query.compiler_version.clone(),
    );
    let now = now_ms();
    let blob = state
        .store
        .put(bytes)
        .map_err(|err| ApiError::internal(format!("store binary: {err}")))?;
    let key = binary_key(&package.module_checksum, profile, optimization, &target);
    let record = make_artifact(
        &key,
        ArtifactState::Live,
        Some(blob),
        bytes.len() as u64,
        1_000,
        json!({
            "package_name": package.name,
            "package_version": package.version,
            "profile": profile,
            "prebuilt": true,
            "outputs": [],
        }),
        now,
    );
    state
        .db
        .upsert_artifact(&record)
        .map_err(|err| ApiError::db("store prebuilt binary", err))?;
    let source = source_key(&package.module_checksum).id();
    state
        .db
        .add_artifact_dep(&record.info.id, &source)
        .map_err(|err| ApiError::db("link prebuilt binary", err))?;
    state.log(
        "artifact",
        format!("registered prebuilt binary for {name}@{version}"),
        json!({ "artifact_id": record.info.id, "profile": profile, "optimization": optimization, "target": target }),
    );
    Ok(info(state, &record))
}

pub fn build_package(
    state: &AppState,
    name: &str,
    version: &str,
    query: &PackageBuildQuery,
) -> ServiceResult<BuildPackageResponse> {
    let package = get_package(state, name, version)?;
    let settings = state.settings_snapshot();
    let profile = query.profile.unwrap_or(settings.default_build_profile);
    let optimization = query.optimization.unwrap_or(settings.default_optimization);
    if optimization > 3 {
        return Err(ApiError::bad_request(
            "optimization must be between 0 and 3",
        ));
    }
    let target = target_from_parts(
        query.os.clone(),
        query.arch.clone(),
        query.compiler_version.clone(),
    );
    if package.build_command.is_none() {
        return Ok(BuildPackageResponse {
            package,
            artifact: None,
            action: None,
            deduplicated: true,
            state: "source_only".into(),
        });
    }
    enforce_download_policy(state, &settings, &target)?;
    let now = now_ms();
    let mut actions = Vec::new();
    let mut visiting = Vec::new();
    let ensured = ensure_package_binary(
        state,
        &package,
        profile,
        optimization,
        &target,
        None,
        &mut actions,
        &mut visiting,
        now,
    )?;
    let ready = ensured.record.info.state == ArtifactState::Live;
    Ok(BuildPackageResponse {
        package,
        artifact: Some(info(state, &ensured.record)),
        action: ensured.action.clone(),
        deduplicated: ready,
        state: if ready {
            "ready".into()
        } else {
            "queued".into()
        },
    })
}

fn enforce_download_policy(
    state: &AppState,
    settings: &elastic_core::RuntimeSettings,
    target: &Target,
) -> ServiceResult<()> {
    match settings.download_policy {
        DownloadPolicy::SourceOnly => Err(ApiError::conflict(
            "binary_disabled",
            "this server is configured for source-only packages",
        )),
        DownloadPolicy::LocalPlatform => {
            let local = Target::new(
                std::env::consts::OS,
                std::env::consts::ARCH,
                elastic_core::DEFAULT_COMPILER_VERSION,
            );
            if target.os != local.os || target.arch != local.arch {
                Err(ApiError::conflict(
                    "binary_unavailable",
                    format!(
                        "server only compiles for its local platform {local}, target {target} is unavailable"
                    ),
                )
                .with_details(json!({ "local_target": local, "requested_target": target })))
            } else {
                Ok(())
            }
        }
        DownloadPolicy::All => {
            let _ = state;
            Ok(())
        }
    }
}

struct EnsuredBinary {
    record: ArtifactRecord,
    action: Option<elastic_core::ActionInfo>,
}

fn ensure_placeholder(
    state: &AppState,
    key: &ArtifactKey,
    rebuild_cost_ms: u64,
    metadata: Value,
    now: u64,
) -> ServiceResult<ArtifactRecord> {
    let id = key.id();
    if let Some(mut record) = state
        .db
        .get_artifact(&id)
        .map_err(|err| ApiError::db("load artifact", err))?
    {
        if record.info.state == ArtifactState::Failed {
            state
                .db
                .reset_artifact_pending(&id)
                .map_err(|err| ApiError::db("reset artifact", err))?;
            record.info.state = ArtifactState::Pending;
        }
        if record.info.state == ArtifactState::Trash {
            state
                .db
                .set_artifact_state(&id, ArtifactState::Live, None)
                .map_err(|err| ApiError::db("restore artifact", err))?;
            record.info.state = ArtifactState::Live;
        }
        return Ok(record);
    }
    let record = make_artifact(
        key,
        ArtifactState::Pending,
        None,
        0,
        rebuild_cost_ms,
        metadata,
        now,
    );
    state
        .db
        .insert_artifact(&record)
        .map_err(|err| ApiError::db("create artifact placeholder", err))?;
    state
        .db
        .get_artifact(&id)
        .map_err(|err| ApiError::db("reload artifact", err))?
        .ok_or_else(|| ApiError::internal("artifact disappeared after insert"))
}

#[allow(clippy::too_many_arguments)]
fn ensure_package_binary(
    state: &AppState,
    package: &PackageInfo,
    profile: BuildProfile,
    optimization: u8,
    target: &Target,
    callback_url: Option<String>,
    actions: &mut Vec<elastic_core::ActionInfo>,
    visiting: &mut Vec<String>,
    now: u64,
) -> ServiceResult<EnsuredBinary> {
    if visiting
        .iter()
        .any(|checksum| checksum == &package.module_checksum)
    {
        return Err(ApiError::bad_request(format!(
            "dependency cycle detected at {}@{}",
            package.name, package.version
        )));
    }
    visiting.push(package.module_checksum.clone());
    let result = ensure_package_binary_inner(
        state,
        package,
        profile,
        optimization,
        target,
        callback_url,
        actions,
        visiting,
        now,
    );
    visiting.pop();
    result
}

#[allow(clippy::too_many_arguments)]
fn ensure_package_binary_inner(
    state: &AppState,
    package: &PackageInfo,
    profile: BuildProfile,
    optimization: u8,
    target: &Target,
    callback_url: Option<String>,
    actions: &mut Vec<elastic_core::ActionInfo>,
    visiting: &mut Vec<String>,
    now: u64,
) -> ServiceResult<EnsuredBinary> {
    let key = binary_key(&package.module_checksum, profile, optimization, target);
    let id = key.id();
    if let Some(mut record) = state
        .db
        .get_artifact(&id)
        .map_err(|err| ApiError::db("load binary artifact", err))?
    {
        if record.info.state == ArtifactState::Live && record.blob.is_some() {
            return Ok(EnsuredBinary {
                record,
                action: None,
            });
        }
        if record.info.state == ArtifactState::Trash && record.blob.is_some() {
            state
                .db
                .set_artifact_state(&id, ArtifactState::Live, None)
                .map_err(|err| ApiError::db("restore cached binary", err))?;
            state
                .db
                .touch_artifact(&id, now)
                .map_err(|err| ApiError::db("touch restored binary", err))?;
            record.info.state = ArtifactState::Live;
            return Ok(EnsuredBinary {
                record,
                action: None,
            });
        }
    }
    let source = source_artifact(state, &package.module_checksum)?;
    let mut dependency_actions = Vec::new();
    for dependency in &package.dependencies {
        let dep_package = state
            .db
            .get_package(&dependency.name, &dependency.version)
            .map_err(|err| ApiError::db("load dependency package", err))?
            .ok_or_else(|| {
                ApiError::conflict(
                    "missing_dependency",
                    format!(
                        "{}@{} depends on {}@{} which is not published",
                        package.name, package.version, dependency.name, dependency.version
                    ),
                )
                .with_details(json!({
                    "package": format!("{}@{}", package.name, package.version),
                    "dependency": format!("{}@{}", dependency.name, dependency.version),
                }))
            })?;
        let dep_source = source_artifact(state, &dep_package.module_checksum)?;
        state
            .db
            .add_artifact_dep(&id, &dep_source.info.id)
            .map_err(|err| ApiError::db("link dependency source", err))?;
        if dep_package.build_command.is_some() {
            let ensured = ensure_package_binary(
                state,
                &dep_package,
                profile,
                optimization,
                target,
                callback_url.clone(),
                actions,
                visiting,
                now,
            )?;
            state
                .db
                .add_artifact_dep(&id, &ensured.record.info.id)
                .map_err(|err| ApiError::db("link dependency binary", err))?;
            if let Some(action) = ensured.action {
                if !actions.iter().any(|existing| existing.id == action.id) {
                    actions.push(action.clone());
                }
                if action.status != elastic_core::ActionStatus::Succeeded {
                    dependency_actions.push(action);
                }
            }
        }
    }
    state
        .db
        .add_artifact_dep(&id, &source.info.id)
        .map_err(|err| ApiError::db("link package source", err))?;

    if let Some(mut record) = state
        .db
        .get_artifact(&id)
        .map_err(|err| ApiError::db("reload binary artifact", err))?
    {
        if record.info.state == ArtifactState::Live && record.blob.is_some() {
            return Ok(EnsuredBinary {
                record,
                action: None,
            });
        }
        if record.info.state == ArtifactState::Trash && record.blob.is_some() {
            state
                .db
                .set_artifact_state(&id, ArtifactState::Live, None)
                .map_err(|err| ApiError::db("restore cached binary", err))?;
            record.info.state = ArtifactState::Live;
            return Ok(EnsuredBinary {
                record,
                action: None,
            });
        }
    }

    let command = package.build_command.clone().unwrap_or_default();
    let rebuild_cost = if command.is_empty() {
        100
    } else {
        package.source_size.saturating_div(50).max(500).min(600_000)
    };
    let outputs = package.outputs.clone();
    let metadata = json!({
        "package_name": package.name,
        "package_version": package.version,
        "profile": profile,
        "optimization": optimization,
        "outputs": outputs,
        "dependencies": package.dependencies,
    });
    let placeholder = ensure_placeholder(state, &key, rebuild_cost, metadata, now)?;
    if placeholder.info.state == ArtifactState::Live && placeholder.blob.is_some() {
        return Ok(EnsuredBinary {
            record: placeholder,
            action: None,
        });
    }

    let mut env = BTreeMap::new();
    env.insert("ELASTIC_PACKAGE_NAME".into(), package.name.clone());
    env.insert("ELASTIC_PACKAGE_VERSION".into(), package.version.clone());
    env.insert("ELASTIC_BUILD_PROFILE".into(), profile.to_string());
    env.insert("ELASTIC_OPT_LEVEL".into(), optimization.to_string());
    env.insert("ELASTIC_TARGET_OS".into(), target.os.clone());
    env.insert("ELASTIC_TARGET_ARCH".into(), target.arch.clone());
    env.insert(
        "ELASTIC_COMPILER_VERSION".into(),
        target.compiler_version.clone(),
    );
    let mut inputs = vec![package.module_checksum.clone()];
    for dependency in &package.dependencies {
        inputs.push(format!("{}@{}", dependency.name, dependency.version));
    }
    let action_key = compute_action_key(
        &command,
        &env,
        &inputs,
        &outputs,
        profile,
        optimization,
        target,
    );

    if let Some(action) = state
        .db
        .find_succeeded_action(&action_key)
        .map_err(|err| ApiError::db("find successful action", err))?
    {
        if let Some(artifact_id) = &action.result_artifact_id {
            if let Some(record) = state
                .db
                .get_artifact(artifact_id)
                .map_err(|err| ApiError::db("load action artifact", err))?
            {
                if record.info.state == ArtifactState::Live && record.blob.is_some() {
                    return Ok(EnsuredBinary {
                        record,
                        action: None,
                    });
                }
            }
        }
    }

    if let Some(existing) = state
        .db
        .find_active_action(&action_key)
        .map_err(|err| ApiError::db("find active action", err))?
    {
        for dependency_action in &dependency_actions {
            state
                .db
                .add_action_dependency(&existing.id, &dependency_action.id)
                .map_err(|err| ApiError::db("link action dependency", err))?;
        }
        if !actions.iter().any(|action| action.id == existing.id) {
            actions.push(existing.clone());
        }
        refresh_action_readiness(state, &existing.id, now, &mut HashSet::new())?;
        let refreshed = state
            .db
            .get_action(&existing.id)
            .map_err(|err| ApiError::db("reload action", err))?
            .unwrap_or(existing);
        let record = state
            .db
            .get_artifact(&id)
            .map_err(|err| ApiError::db("reload binary artifact", err))?
            .unwrap_or(placeholder);
        return Ok(EnsuredBinary {
            record,
            action: Some(refreshed),
        });
    }

    let settings = state.settings_snapshot();
    let blocked = !dependency_actions.is_empty();
    let action = elastic_core::ActionInfo {
        id: Uuid::new_v4().to_string(),
        action_key,
        status: if blocked {
            elastic_core::ActionStatus::Blocked
        } else {
            elastic_core::ActionStatus::Queued
        },
        client_id: None,
        command,
        cwd: None,
        env,
        outputs,
        profile,
        optimization,
        target: target.clone(),
        module_checksum: Some(package.module_checksum.clone()),
        artifact_id: Some(id.clone()),
        priority: 0,
        threads: 0,
        worker_id: None,
        created_at: now,
        started_at: None,
        finished_at: None,
        error: None,
        result_artifact_id: None,
        attempts: 0,
        timeout_secs: settings.action_timeout_secs,
        callback_url,
        rebuild_cost_ms: rebuild_cost,
    };
    let inserted = state
        .db
        .insert_action(&action)
        .map_err(|err| ApiError::db("insert package action", err))?;
    metrics_enqueued(state, inserted);
    let selected = if inserted {
        action
    } else {
        state
            .db
            .find_active_action(&action.action_key)
            .map_err(|err| ApiError::db("load concurrent action", err))?
            .ok_or_else(|| ApiError::internal("action insert conflicted but no action exists"))?
    };
    for dependency_action in &dependency_actions {
        state
            .db
            .add_action_dependency(&selected.id, &dependency_action.id)
            .map_err(|err| ApiError::db("link action dependency", err))?;
    }
    if !actions.iter().any(|existing| existing.id == selected.id) {
        actions.push(selected.clone());
    }
    refresh_action_readiness(state, &selected.id, now, &mut HashSet::new())?;
    let selected = state
        .db
        .get_action(&selected.id)
        .map_err(|err| ApiError::db("reload action", err))?
        .unwrap_or(selected);
    let record = state
        .db
        .get_artifact(&id)
        .map_err(|err| ApiError::db("reload binary artifact", err))?
        .unwrap_or(placeholder);
    Ok(EnsuredBinary {
        record,
        action: Some(selected),
    })
}

fn metrics_enqueued(state: &AppState, inserted: bool) {
    if inserted {
        crate::metrics::Metrics::inc(&state.metrics.actions_enqueued);
    } else {
        crate::metrics::Metrics::inc(&state.metrics.actions_deduplicated);
    }
}

pub fn add_dependency(
    state: &AppState,
    client_id: &str,
    request: &AddDependencyRequest,
) -> ServiceResult<AddDependencyResponse> {
    let client = state
        .db
        .get_client(client_id)
        .map_err(|err| ApiError::db("load client", err))?
        .ok_or_else(|| ApiError::not_found(format!("client {client_id} is not registered")))?;
    if client.status == elastic_core::ClientStatus::Destroyed {
        return Err(ApiError::conflict(
            "client_destroyed",
            format!("client {client_id} was destroyed; register it again first"),
        ));
    }
    let package = get_package(state, &request.name, &request.version)?;
    let _ = state.db.heartbeat(client_id, now_ms());
    let settings = state.settings_snapshot();
    let profile = request.profile.unwrap_or(settings.default_build_profile);
    let optimization = request
        .optimization
        .unwrap_or(settings.default_optimization);
    if optimization > 3 {
        return Err(ApiError::bad_request(
            "optimization must be between 0 and 3",
        ));
    }
    let target = request
        .target
        .clone()
        .unwrap_or_else(|| client_target(&client));
    let wants_binary = request.fetch.wants_binary() && package.build_command.is_some();
    if wants_binary {
        enforce_download_policy(state, &settings, &target)?;
    }
    let now = now_ms();
    let source = source_artifact(state, &package.module_checksum)?;
    let mut actions = Vec::new();
    let mut binary = None;
    let mut direct_action = None;
    let mut state_label = if wants_binary {
        "queued"
    } else {
        "source_only"
    };

    if wants_binary {
        let mut visiting = Vec::new();
        let ensured = ensure_package_binary(
            state,
            &package,
            profile,
            optimization,
            &target,
            client.callback_url.clone(),
            &mut actions,
            &mut visiting,
            now,
        )?;
        if ensured.record.info.state == ArtifactState::Live {
            state_label = "ready";
        } else if ensured.record.info.state == ArtifactState::Failed {
            state_label = "failed";
        }
        direct_action = ensured.action.clone();
        if direct_action.is_some() {
            if let Some(action) = &direct_action {
                if let Some(selected) = actions.iter_mut().find(|item| item.id == action.id) {
                    selected.client_id = Some(client_id.to_string());
                }
            }
        }
        binary = Some(ensured.record);
    }

    if request.fetch.wants_source() {
        state
            .db
            .add_ref(
                client_id,
                &source.info.id,
                Some(&package.name),
                Some(&package.version),
                "dep-source",
                now,
            )
            .map_err(|err| ApiError::db("reference package source", err))?;
    }
    if let Some(binary) = &binary {
        state
            .db
            .add_ref(
                client_id,
                &binary.info.id,
                Some(&package.name),
                Some(&package.version),
                "dep-binary",
                now,
            )
            .map_err(|err| ApiError::db("reference package binary", err))?;
    }
    let mut pinned = false;
    if request.pin {
        for artifact in std::iter::once(&source).chain(binary.iter()) {
            state
                .db
                .pin_artifact(&artifact.info.id, client_id, now)
                .map_err(|err| ApiError::db("pin artifact", err))?;
            pinned = true;
        }
    }
    state.log(
        "dependency",
        format!(
            "client {client_id} added {}@{} (opt {}, {})",
            package.name, package.version, optimization, target
        ),
        json!({
            "client_id": client_id,
            "name": package.name,
            "version": package.version,
            "profile": profile,
            "optimization": optimization,
            "target": target,
            "state": state_label,
            "action_id": direct_action.as_ref().map(|action| action.id.clone()),
        }),
    );
    Ok(AddDependencyResponse {
        dependency: DependencyInfo {
            name: package.name,
            version: package.version,
            module_checksum: package.module_checksum,
            profile,
            optimization,
            target,
            source: Some(info(state, &source)),
            binary: binary.as_ref().map(|record| info(state, record)),
            state: state_label.to_string(),
            action_id: direct_action.map(|action| action.id),
            pinned,
        },
        actions,
    })
}

pub fn remove_dependency(
    state: &AppState,
    client_id: &str,
    name: &str,
    version: &str,
) -> ServiceResult<RemoveDependencyResponse> {
    let removed_refs = state
        .db
        .remove_dependency_refs(client_id, name, version)
        .map_err(|err| ApiError::db("remove dependency refs", err))?;
    state.log(
        "dependency",
        format!("client {client_id} removed {name}@{version}"),
        json!({ "client_id": client_id, "name": name, "version": version, "refs": removed_refs }),
    );
    let _ = gc::run_gc(
        state,
        GcRequest {
            reason: Some(format!("dependency-removed:{name}@{version}")),
            dry_run: false,
        },
    );
    Ok(RemoveDependencyResponse {
        removed_refs,
        name: name.to_string(),
        version: version.to_string(),
    })
}

pub fn list_client_dependencies(
    state: &AppState,
    client_id: &str,
) -> ServiceResult<Vec<DependencyRefInfo>> {
    let refs = state
        .db
        .refs_for_client(client_id)
        .map_err(|err| ApiError::db("list client refs", err))?;
    let mut grouped: BTreeMap<(String, String), Vec<ArtifactInfo>> = BTreeMap::new();
    for reference in refs {
        let (Some(name), Some(version)) = (reference.dependency_name, reference.dependency_version)
        else {
            continue;
        };
        if let Some(record) = state
            .db
            .get_artifact(&reference.artifact_id)
            .map_err(|err| ApiError::db("load referenced artifact", err))?
        {
            grouped
                .entry((name, version))
                .or_default()
                .push(info(state, &record));
        }
    }
    Ok(grouped
        .into_iter()
        .map(|((name, version), artifacts)| DependencyRefInfo {
            module_checksum: artifacts
                .iter()
                .find(|artifact| artifact.kind == ArtifactKind::Source)
                .and_then(|artifact| artifact.module_checksum.clone()),
            name,
            version,
            artifacts,
        })
        .collect())
}

// ----------------------------------------------------------------------
// Dependency graph readiness
// ----------------------------------------------------------------------

pub fn refresh_action_readiness(
    state: &AppState,
    action_id: &str,
    now: u64,
    visited: &mut HashSet<String>,
) -> ServiceResult<()> {
    if !visited.insert(action_id.to_string()) {
        return Ok(());
    }
    let Some(action) = state
        .db
        .get_action(action_id)
        .map_err(|err| ApiError::db("load action", err))?
    else {
        return Ok(());
    };
    if action.status != elastic_core::ActionStatus::Blocked {
        return Ok(());
    }
    let dependencies = state
        .db
        .action_dependencies(action_id)
        .map_err(|err| ApiError::db("load action dependencies", err))?;
    if dependencies.is_empty() {
        state
            .db
            .set_action_status(action_id, elastic_core::ActionStatus::Queued)
            .map_err(|err| ApiError::db("unblock action", err))?;
        return Ok(());
    }
    let failed = dependencies
        .iter()
        .find(|(_, status)| matches!(status.as_str(), "failed" | "cancelled"));
    if let Some((dep_id, _)) = failed {
        let message = format!("dependency action {dep_id} failed");
        state
            .db
            .fail_action(action_id, &message, now)
            .map_err(|err| ApiError::db("fail dependent action", err))?;
        if let Some(artifact_id) = &action.artifact_id {
            state
                .db
                .mark_artifact_failed(artifact_id)
                .map_err(|err| ApiError::db("fail dependent artifact", err))?;
        }
        state.log(
            "action",
            format!("action {action_id} failed because a dependency failed"),
            json!({ "action_id": action_id, "dependency_action_id": dep_id }),
        );
        if let Some(finished) = state
            .db
            .get_action(action_id)
            .map_err(|err| ApiError::db("load failed action", err))?
        {
            schedule_action_callback(state, &finished);
        }
        let dependents = state
            .db
            .blocked_dependents(action_id)
            .map_err(|err| ApiError::db("load blocked dependents", err))?;
        for dependent in dependents {
            refresh_action_readiness(state, &dependent, now, visited)?;
        }
        return Ok(());
    }
    if dependencies.iter().all(|(_, status)| status == "succeeded") {
        state
            .db
            .set_action_status(action_id, elastic_core::ActionStatus::Queued)
            .map_err(|err| ApiError::db("unblock action", err))?;
        state.log(
            "action",
            format!("action {action_id} unblocked"),
            json!({ "action_id": action_id }),
        );
    }
    Ok(())
}

// ----------------------------------------------------------------------
// Actions
// ----------------------------------------------------------------------

pub fn submit_action(
    state: &AppState,
    request: &SubmitActionRequest,
) -> ServiceResult<SubmitActionResponse> {
    if request.command.trim().is_empty() {
        return Err(ApiError::bad_request("action command must not be empty"));
    }
    let settings = state.settings_snapshot();
    let profile = request.profile.unwrap_or(settings.default_build_profile);
    let optimization = request
        .optimization
        .unwrap_or(settings.default_optimization);
    if optimization > 3 {
        return Err(ApiError::bad_request(
            "optimization must be between 0 and 3",
        ));
    }
    if let Some(client_id) = &request.client_id {
        let client = state
            .db
            .get_client(client_id)
            .map_err(|err| ApiError::db("load action client", err))?
            .ok_or_else(|| ApiError::not_found(format!("client {client_id} is not registered")))?;
        if client.status == elastic_core::ClientStatus::Destroyed {
            return Err(ApiError::conflict(
                "client_destroyed",
                format!("client {client_id} was destroyed; register it again first"),
            ));
        }
    }
    let target = request.target.clone().unwrap_or_else(Target::local);
    let mut inputs = request.inputs.clone();
    if let Some(checksum) = &request.module_checksum {
        inputs.push(format!("module:{checksum}"));
    }
    if let Some(variant) = &request.artifact_variant {
        inputs.push(format!("variant:{variant}"));
    }
    inputs.push(format!("threads:{}", request.threads.unwrap_or(0)));
    let action_key = compute_action_key(
        &request.command,
        &request.env,
        &inputs,
        &request.outputs,
        profile,
        optimization,
        &target,
    );
    if let Some(existing) = state
        .db
        .find_succeeded_action(&action_key)
        .map_err(|err| ApiError::db("find successful action", err))?
    {
        if let Some(client_id) = &request.client_id {
            if let Some(artifact_id) = existing
                .result_artifact_id
                .as_ref()
                .or(existing.artifact_id.as_ref())
            {
                let _ = state
                    .db
                    .add_ref(client_id, artifact_id, None, None, "action", now_ms());
            }
        }
        crate::metrics::Metrics::inc(&state.metrics.actions_deduplicated);
        return Ok(SubmitActionResponse {
            action: existing,
            deduplicated: true,
        });
    }
    if let Some(existing) = state
        .db
        .find_active_action(&action_key)
        .map_err(|err| ApiError::db("find active action", err))?
    {
        if let Some(client_id) = &request.client_id {
            if let Some(artifact_id) = existing.artifact_id.as_ref() {
                let _ = state
                    .db
                    .add_ref(client_id, artifact_id, None, None, "action", now_ms());
            }
        }
        crate::metrics::Metrics::inc(&state.metrics.actions_deduplicated);
        return Ok(SubmitActionResponse {
            action: existing,
            deduplicated: true,
        });
    }
    let callback_url = request.callback_url.clone().or_else(|| {
        request.client_id.as_ref().and_then(|client_id| {
            state
                .db
                .get_client(client_id)
                .ok()
                .flatten()
                .and_then(|client| client.callback_url)
        })
    });
    let artifact_key = ArtifactKey::new(
        ArtifactKind::ActionOutput,
        action_key.clone(),
        profile,
        optimization,
        target.clone(),
        request.artifact_variant.clone(),
    );
    let now = now_ms();
    let metadata = json!({
        "outputs": request.outputs,
        "module_checksum": request.module_checksum,
        "variant": request.artifact_variant,
        "action_key": action_key,
    });
    let placeholder = make_artifact(
        &artifact_key,
        ArtifactState::Pending,
        None,
        0,
        request.rebuild_cost_ms.unwrap_or(1_000),
        metadata.clone(),
        now,
    );
    state
        .db
        .insert_artifact(&placeholder)
        .map_err(|err| ApiError::db("create action artifact", err))?;
    let action = elastic_core::ActionInfo {
        id: Uuid::new_v4().to_string(),
        action_key: action_key.clone(),
        status: elastic_core::ActionStatus::Queued,
        client_id: request.client_id.clone(),
        command: request.command.clone(),
        cwd: request.cwd.clone(),
        env: request.env.clone(),
        outputs: request.outputs.clone(),
        profile,
        optimization,
        target,
        module_checksum: request.module_checksum.clone(),
        artifact_id: Some(artifact_key.id()),
        priority: request.priority.unwrap_or(0),
        threads: request.threads.unwrap_or(0),
        worker_id: None,
        created_at: now,
        started_at: None,
        finished_at: None,
        error: None,
        result_artifact_id: None,
        attempts: 0,
        timeout_secs: request.timeout_secs.unwrap_or(settings.action_timeout_secs),
        callback_url,
        rebuild_cost_ms: request.rebuild_cost_ms.unwrap_or(1_000),
    };
    let inserted = state
        .db
        .insert_action(&action)
        .map_err(|err| ApiError::db("insert action", err))?;
    metrics_enqueued(state, inserted);
    let selected = if inserted {
        state.log(
            "action",
            format!("queued action {}", action.id),
            json!({
                "action_id": action.id,
                "command": action.command,
                "optimization": action.optimization,
                "target": action.target,
            }),
        );
        action
    } else {
        state
            .db
            .find_active_action(&action_key)
            .map_err(|err| ApiError::db("load concurrent action", err))?
            .ok_or_else(|| ApiError::internal("action insert conflicted but no action exists"))?
    };
    if let Some(client_id) = &request.client_id {
        if let Some(artifact_id) = selected.artifact_id.as_ref() {
            state
                .db
                .add_ref(client_id, artifact_id, None, None, "action", now_ms())
                .map_err(|err| ApiError::db("reference action output", err))?;
        }
    }
    Ok(SubmitActionResponse {
        action: selected,
        deduplicated: !inserted,
    })
}

pub fn get_action(state: &AppState, action_id: &str) -> ServiceResult<elastic_core::ActionInfo> {
    state
        .db
        .get_action(action_id)
        .map_err(|err| ApiError::db("load action", err))?
        .ok_or_else(|| ApiError::not_found(format!("action {action_id} does not exist")))
}

pub fn cancel_action(state: &AppState, action_id: &str) -> ServiceResult<elastic_core::ActionInfo> {
    let action = get_action(state, action_id)?;
    if action.status.is_terminal() {
        return Ok(action);
    }
    let now = now_ms();
    state
        .db
        .finish_action(
            action_id,
            elastic_core::ActionStatus::Cancelled,
            Some("cancelled by user"),
            None,
            now,
        )
        .map_err(|err| ApiError::db("cancel action", err))?;
    if let Some(artifact_id) = &action.artifact_id {
        state
            .db
            .mark_artifact_failed(artifact_id)
            .map_err(|err| ApiError::db("fail cancelled artifact", err))?;
    }
    let dependents = state
        .db
        .blocked_dependents(action_id)
        .map_err(|err| ApiError::db("load blocked dependents", err))?;
    let mut visited = HashSet::new();
    for dependent in dependents {
        refresh_action_readiness(state, &dependent, now, &mut visited)?;
    }
    state.log(
        "action",
        format!("cancelled action {action_id}"),
        json!({ "action_id": action_id }),
    );
    get_action(state, action_id)
}

pub fn finish_action_success(
    state: &AppState,
    action_id: &str,
    blob: Option<String>,
    size_bytes: u64,
    metadata: Value,
) -> ServiceResult<elastic_core::ActionInfo> {
    let action = get_action(state, action_id)?;
    if action.status.is_terminal() {
        return Ok(action);
    }
    let now = now_ms();
    let artifact_id = action
        .artifact_id
        .clone()
        .or_else(|| action.result_artifact_id.clone())
        .ok_or_else(|| ApiError::internal("action has no result artifact id"))?;
    if let Some(blob) = &blob {
        state
            .db
            .set_artifact_live(
                &artifact_id,
                blob,
                size_bytes,
                &metadata,
                action.rebuild_cost_ms,
                now,
            )
            .map_err(|err| ApiError::db("store action artifact", err))?;
    }
    state
        .db
        .finish_action(
            action_id,
            elastic_core::ActionStatus::Succeeded,
            None,
            Some(&artifact_id),
            now,
        )
        .map_err(|err| ApiError::db("finish action", err))?;
    crate::metrics::Metrics::inc(&state.metrics.actions_completed);
    let finished = get_action(state, action_id)?;
    state.log(
        "action",
        format!("action {action_id} succeeded"),
        json!({
            "action_id": action_id,
            "artifact_id": artifact_id,
            "blob": blob,
            "size_bytes": size_bytes,
        }),
    );
    let dependents = state
        .db
        .blocked_dependents(action_id)
        .map_err(|err| ApiError::db("load blocked dependents", err))?;
    let mut visited = HashSet::new();
    for dependent in dependents {
        refresh_action_readiness(state, &dependent, now, &mut visited)?;
    }
    schedule_action_callback(state, &finished);
    Ok(finished)
}

pub fn finish_action_failure(
    state: &AppState,
    action_id: &str,
    error: &str,
) -> ServiceResult<elastic_core::ActionInfo> {
    let action = get_action(state, action_id)?;
    if action.status.is_terminal() {
        return Ok(action);
    }
    let now = now_ms();
    if let Some(artifact_id) = &action.artifact_id {
        if let Some(record) = state
            .db
            .get_artifact(artifact_id)
            .map_err(|err| ApiError::db("load action artifact", err))?
        {
            if record.info.state == ArtifactState::Pending {
                state
                    .db
                    .mark_artifact_failed(artifact_id)
                    .map_err(|err| ApiError::db("fail action artifact", err))?;
            }
        }
    }
    state
        .db
        .fail_action(action_id, error, now)
        .map_err(|err| ApiError::db("fail action", err))?;
    crate::metrics::Metrics::inc(&state.metrics.actions_failed);
    let finished = get_action(state, action_id)?;
    state.log(
        "action",
        format!("action {action_id} failed"),
        json!({ "action_id": action_id, "error": error }),
    );
    let dependents = state
        .db
        .blocked_dependents(action_id)
        .map_err(|err| ApiError::db("load blocked dependents", err))?;
    let mut visited = HashSet::new();
    for dependent in dependents {
        refresh_action_readiness(state, &dependent, now, &mut visited)?;
    }
    schedule_action_callback(state, &finished);
    Ok(finished)
}

pub fn complete_worker_action(
    state: &AppState,
    worker_id: &str,
    action_id: &str,
    success: bool,
    error: Option<String>,
) -> ServiceResult<elastic_core::ActionInfo> {
    let action = get_action(state, action_id)?;
    if let Some(assigned) = &action.worker_id {
        if assigned != worker_id {
            return Err(ApiError::conflict(
                "worker_mismatch",
                "action is leased to a different worker",
            ));
        }
    }
    if success {
        let artifact = action
            .artifact_id
            .as_ref()
            .and_then(|id| state.db.get_artifact(id).ok().flatten())
            .ok_or_else(|| ApiError::internal("action artifact is missing"))?;
        let mut blob = artifact.blob.clone();
        let mut size = artifact.info.size_bytes;
        if blob.is_none() {
            let bundle = elastic_core::archive::empty_bundle()
                .map_err(|err| ApiError::internal(err.to_string()))?;
            blob = Some(
                state
                    .store
                    .put(&bundle)
                    .map_err(|err| ApiError::internal(err.to_string()))?,
            );
            size = bundle.len() as u64;
        }
        finish_action_success(state, action_id, blob, size, artifact.info.metadata.clone())
    } else {
        finish_action_failure(
            state,
            action_id,
            error.as_deref().unwrap_or("remote worker reported failure"),
        )
    }
}

pub fn upload_worker_artifact(
    state: &AppState,
    worker_id: &str,
    action_id: &str,
    bytes: &[u8],
) -> ServiceResult<WorkerArtifactUploadResponse> {
    let action = get_action(state, action_id)?;
    if action.worker_id.as_deref() != Some(worker_id) {
        return Err(ApiError::conflict(
            "worker_mismatch",
            "action is not leased to this worker",
        ));
    }
    if action.status != elastic_core::ActionStatus::Running {
        return Err(ApiError::conflict(
            "action_not_running",
            "only a running action can upload an artifact",
        ));
    }
    let artifact_id = action
        .artifact_id
        .clone()
        .ok_or_else(|| ApiError::internal("action has no artifact id"))?;
    let blob = state
        .store
        .put(bytes)
        .map_err(|err| ApiError::internal(format!("store worker artifact: {err}")))?;
    state
        .db
        .set_artifact_blob(&artifact_id, &blob, bytes.len() as u64)
        .map_err(|err| ApiError::db("store worker blob", err))?;
    state.log(
        "worker",
        format!("worker {worker_id} uploaded artifact for action {action_id}"),
        json!({ "action_id": action_id, "blob": blob, "size_bytes": bytes.len() }),
    );
    Ok(WorkerArtifactUploadResponse {
        action_id: action_id.to_string(),
        blob,
        size_bytes: bytes.len() as u64,
    })
}

fn schedule_action_callback(state: &AppState, action: &elastic_core::ActionInfo) {
    let callback_url = action.callback_url.clone().or_else(|| {
        action.client_id.as_ref().and_then(|client_id| {
            state
                .db
                .get_client(client_id)
                .ok()
                .flatten()
                .and_then(|client| client.callback_url)
        })
    });
    let Some(url) = callback_url else {
        return;
    };
    let state = state.clone();
    let action = action.clone();
    tokio::spawn(async move {
        let payload = json!({
            "event": "action.completed",
            "action": action,
        });
        let retries = state.settings_snapshot().max_action_retries.max(1);
        for attempt in 0..retries {
            match state
                .http
                .post(&url)
                .timeout(Duration::from_secs(5))
                .json(&payload)
                .send()
                .await
            {
                Ok(response) if response.status().is_success() => {
                    crate::metrics::Metrics::inc(&state.metrics.webhooks_sent);
                    return;
                }
                Ok(response) => {
                    tracing::warn!(
                        "callback for action {} returned {}",
                        action.id,
                        response.status()
                    );
                }
                Err(err) => {
                    tracing::warn!("callback for action {} failed: {err}", action.id);
                }
            }
            tokio::time::sleep(Duration::from_millis(100 * (attempt as u64 + 1))).await;
        }
        crate::metrics::Metrics::inc(&state.metrics.notify_failures);
        state.log(
            "callback",
            format!("callback for action {} failed", action.id),
            json!({ "action_id": action.id, "url": url }),
        );
    });
}

// ----------------------------------------------------------------------
// Fine-grained cache
// ----------------------------------------------------------------------

fn cache_artifact_key_from_query(
    query: &CacheEntryQuery,
    settings: &elastic_core::RuntimeSettings,
) -> ArtifactKey {
    ArtifactKey::new(
        query.unit.artifact_kind(),
        query.hash.clone(),
        query.profile.unwrap_or(settings.default_build_profile),
        query.optimization.unwrap_or(settings.default_optimization),
        target_from_parts(
            query.os.clone(),
            query.arch.clone(),
            query.compiler_version.clone(),
        ),
        Some(query.namespace.clone()),
    )
}

pub fn store_cache_entry(
    state: &AppState,
    query: &CacheEntryQuery,
    bytes: &[u8],
) -> ServiceResult<ArtifactInfo> {
    if query.namespace.trim().is_empty() || query.hash.trim().is_empty() {
        return Err(ApiError::bad_request("namespace and hash are required"));
    }
    let settings = state.settings_snapshot();
    let key = cache_artifact_key_from_query(query, &settings);
    let id = key.id();
    let now = now_ms();
    let blob = state
        .store
        .put(bytes)
        .map_err(|err| ApiError::internal(format!("store cache entry: {err}")))?;
    let metadata = json!({
        "unit": query.unit.as_str(),
        "namespace": query.namespace,
        "hash": query.hash,
        "blob_bytes": bytes.len(),
    });
    let record = make_artifact(
        &key,
        ArtifactState::Live,
        Some(blob),
        bytes.len() as u64,
        query.rebuild_cost_ms.unwrap_or(0),
        metadata,
        now,
    );
    state
        .db
        .upsert_artifact(&record)
        .map_err(|err| ApiError::db("store cache entry", err))?;
    if let Some(client_id) = &query.client_id {
        state
            .db
            .add_ref(client_id, &id, None, None, "cache", now)
            .map_err(|err| ApiError::db("reference cache entry", err))?;
    }
    state.log(
        "cache",
        format!(
            "stored {} cache entry {}",
            query.unit.as_str(),
            query.namespace
        ),
        json!({
            "artifact_id": id,
            "unit": query.unit.as_str(),
            "namespace": query.namespace,
            "hash": query.hash,
            "size_bytes": bytes.len(),
        }),
    );
    let record = state
        .db
        .get_artifact(&id)
        .map_err(|err| ApiError::db("reload cache entry", err))?
        .unwrap_or(record);
    Ok(info(state, &record))
}

pub fn lookup_cache_entry(
    state: &AppState,
    request: &CacheLookupRequest,
) -> ServiceResult<ArtifactInfo> {
    let settings = state.settings_snapshot();
    let optimization = request
        .optimization
        .unwrap_or(settings.default_optimization);
    let target = request.target.clone().unwrap_or_else(Target::local);
    let key = ArtifactKey::new(
        request.unit.artifact_kind(),
        request.hash.clone(),
        request.profile.unwrap_or(settings.default_build_profile),
        optimization,
        target,
        Some(request.namespace.clone()),
    );
    let now = now_ms();
    let record = state
        .db
        .get_artifact(&key.id())
        .map_err(|err| ApiError::db("lookup cache entry", err))?
        .filter(|record| record.info.state == ArtifactState::Live && record.blob.is_some());
    let Some(record) = record else {
        crate::metrics::Metrics::inc(&state.metrics.cache_misses);
        return Err(ApiError::not_found(format!(
            "cache miss for {} {}",
            request.unit.as_str(),
            request.namespace
        ))
        .with_details(json!({ "code": "cache_miss", "artifact_id": key.id() })));
    };
    crate::metrics::Metrics::inc(&state.metrics.cache_hits);
    state
        .db
        .touch_artifact(&record.info.id, now)
        .map_err(|err| ApiError::db("touch cache entry", err))?;
    if let Some(client_id) = &request.client_id {
        state
            .db
            .add_ref(client_id, &record.info.id, None, None, "cache", now)
            .map_err(|err| ApiError::db("reference cache hit", err))?;
    }
    if let Some(lease_secs) = request.lease_secs {
        let lease_id = Uuid::new_v4().to_string();
        state
            .db
            .add_lease(
                &lease_id,
                &record.info.id,
                request.client_id.as_deref().unwrap_or("cache-lookup"),
                now + lease_secs.saturating_mul(1_000),
                now,
            )
            .map_err(|err| ApiError::db("lease cache entry", err))?;
    }
    let record = state
        .db
        .get_artifact(&record.info.id)
        .map_err(|err| ApiError::db("reload cache entry", err))?
        .unwrap_or(record);
    Ok(info(state, &record))
}

// ----------------------------------------------------------------------
// References, pins, leases, artifact details
// ----------------------------------------------------------------------

pub fn add_artifact_ref(
    state: &AppState,
    artifact_id: &str,
    request: &AddRefRequest,
) -> ServiceResult<ArtifactDetail> {
    let now = now_ms();
    state
        .db
        .add_ref(
            &request.client_id,
            artifact_id,
            request.dependency_name.as_deref(),
            request.dependency_version.as_deref(),
            request.purpose.as_deref().unwrap_or("manual"),
            now,
        )
        .map_err(|err| ApiError::db("add artifact ref", err))?;
    state
        .db
        .touch_artifact(artifact_id, now)
        .map_err(|err| ApiError::db("touch artifact", err))?;
    artifact_detail(state, artifact_id)
}

pub fn remove_artifact_ref(
    state: &AppState,
    artifact_id: &str,
    client_id: &str,
) -> ServiceResult<ArtifactDetail> {
    state
        .db
        .remove_all_refs(client_id, artifact_id)
        .map_err(|err| ApiError::db("remove artifact ref", err))?;
    artifact_detail(state, artifact_id)
}

pub fn pin_artifact(
    state: &AppState,
    artifact_id: &str,
    request: &PinRequest,
) -> ServiceResult<PinInfo> {
    let artifact = state
        .db
        .get_artifact(artifact_id)
        .map_err(|err| ApiError::db("load artifact", err))?
        .ok_or_else(|| ApiError::not_found(format!("artifact {artifact_id} does not exist")))?;
    let client = state
        .db
        .get_client(&request.client_id)
        .map_err(|err| ApiError::db("load client", err))?
        .ok_or_else(|| {
            ApiError::not_found(format!("client {} is not registered", request.client_id))
        })?;
    let now = now_ms();
    state
        .db
        .pin_artifact(artifact_id, &request.client_id, now)
        .map_err(|err| ApiError::db("pin artifact", err))?;
    state.log(
        "pin",
        format!(
            "client {} pinned artifact {}",
            request.client_id, artifact_id
        ),
        json!({
            "client_id": request.client_id,
            "artifact_id": artifact_id,
            "artifact_kind": artifact.info.kind,
        }),
    );
    Ok(PinInfo {
        artifact_id: artifact_id.to_string(),
        client_id: client.client_id,
        created_at: now,
    })
}

pub fn unpin_artifact(
    state: &AppState,
    artifact_id: &str,
    client_id: &str,
) -> ServiceResult<PinInfo> {
    let removed = state
        .db
        .unpin_artifact(artifact_id, client_id)
        .map_err(|err| ApiError::db("unpin artifact", err))?;
    state.log(
        "pin",
        format!("client {client_id} unpinned artifact {artifact_id}"),
        json!({ "client_id": client_id, "artifact_id": artifact_id, "removed": removed }),
    );
    Ok(PinInfo {
        artifact_id: artifact_id.to_string(),
        client_id: client_id.to_string(),
        created_at: now_ms(),
    })
}

pub fn artifact_pins(state: &AppState, artifact_id: &str) -> ServiceResult<Vec<PinInfo>> {
    state
        .db
        .pins_for_artifact(artifact_id)
        .map_err(|err| ApiError::db("list pins", err))
}

pub fn artifact_detail(state: &AppState, artifact_id: &str) -> ServiceResult<ArtifactDetail> {
    let record = state
        .db
        .get_artifact(artifact_id)
        .map_err(|err| ApiError::db("load artifact", err))?
        .ok_or_else(|| ApiError::not_found(format!("artifact {artifact_id} does not exist")))?;
    let settings = state.settings_snapshot();
    let refs = state
        .db
        .refs_for_artifact(artifact_id)
        .map_err(|err| ApiError::db("load artifact refs", err))?;
    let dependencies = state
        .db
        .artifact_dependencies(artifact_id)
        .map_err(|err| ApiError::db("load artifact dependencies", err))?;
    let dependents = state
        .db
        .artifact_dependents(artifact_id)
        .map_err(|err| ApiError::db("load artifact dependents", err))?;
    let pins = state
        .db
        .pins_for_artifact(artifact_id)
        .map_err(|err| ApiError::db("load artifact pins", err))?;
    let leases = state
        .db
        .leases_for_artifact(artifact_id, now_ms())
        .map_err(|err| ApiError::db("load artifact leases", err))?;
    let locations = state
        .db
        .list_locations_for_artifact(artifact_id)
        .map_err(|err| ApiError::db("load artifact locations", err))?;
    let valid_locations = locations.iter().filter(|location| location.valid).count();
    let active_actions = state
        .db
        .active_action_count_for_artifact(artifact_id)
        .map_err(|err| ApiError::db("load active actions", err))?;
    let mut reasons = Vec::new();
    if !refs.is_empty() {
        reasons.push(format!("{} client reference(s)", refs.len()));
    }
    if !pins.is_empty() {
        reasons.push(format!(
            "{} pin(s){}",
            pins.len(),
            if settings.pin_enabled {
                ""
            } else {
                " (pin feature disabled)"
            }
        ));
    }
    if !leases.is_empty() {
        reasons.push(format!("{} active lease(s)", leases.len()));
    }
    if active_actions > 0 {
        reasons.push("active build action".to_string());
    }
    if !dependents.is_empty() {
        reasons.push(format!(
            "{} cached artifact(s) depend on it",
            dependents.len()
        ));
    }
    if valid_locations > 0 {
        reasons.push(format!(
            "{valid_locations} live file location(s) still exist on clients"
        ));
    }
    let deletable = refs.is_empty()
        && leases.is_empty()
        && active_actions == 0
        && valid_locations == 0
        && dependents
            .iter()
            .all(|dependent| dependent.info.state != ArtifactState::Live)
        && (pins.is_empty() || !settings.pin_enabled);
    Ok(ArtifactDetail {
        artifact: info(state, &record),
        refs,
        dependencies: state.artifact_records_to_infos(&dependencies),
        dependents: state.artifact_records_to_infos(&dependents),
        pins,
        leases,
        locations,
        deletable,
        retention_reasons: reasons,
    })
}

// ----------------------------------------------------------------------
// Reverse-map artifact locations
// ----------------------------------------------------------------------

pub fn report_locations(
    state: &AppState,
    artifact_id: &str,
    request: &ReportLocationsRequest,
) -> ServiceResult<Vec<ArtifactLocation>> {
    state
        .db
        .get_artifact(artifact_id)
        .map_err(|err| ApiError::db("load artifact", err))?
        .ok_or_else(|| ApiError::not_found(format!("artifact {artifact_id} does not exist")))?;
    state
        .db
        .get_client(&request.client_id)
        .map_err(|err| ApiError::db("load client", err))?
        .ok_or_else(|| {
            ApiError::not_found(format!("client {} is not registered", request.client_id))
        })?;
    if request.locations.is_empty() {
        state
            .db
            .delete_locations(artifact_id, &request.client_id)
            .map_err(|err| ApiError::db("clear artifact locations", err))?;
        return Ok(Vec::new());
    }
    let locations = state
        .db
        .replace_locations(
            artifact_id,
            &request.client_id,
            &request.locations,
            now_ms(),
        )
        .map_err(|err| ApiError::db("store artifact locations", err))?;
    state.log(
        "location",
        format!(
            "client {} reported {} location(s) for artifact {artifact_id}",
            request.client_id,
            request.locations.len()
        ),
        json!({
            "artifact_id": artifact_id,
            "client_id": request.client_id,
            "locations": request.locations,
        }),
    );
    Ok(locations)
}

pub fn locations_for_artifact(
    state: &AppState,
    artifact_id: &str,
) -> ServiceResult<Vec<ArtifactLocation>> {
    state
        .db
        .list_locations_for_artifact(artifact_id)
        .map_err(|err| ApiError::db("list artifact locations", err))
}

pub fn locations_for_client(
    state: &AppState,
    client_id: &str,
) -> ServiceResult<Vec<ArtifactLocation>> {
    state
        .db
        .list_locations_for_client(client_id)
        .map_err(|err| ApiError::db("list client locations", err))
}

pub fn remove_locations(
    state: &AppState,
    artifact_id: &str,
    client_id: &str,
) -> ServiceResult<usize> {
    let removed = state
        .db
        .delete_locations(artifact_id, client_id)
        .map_err(|err| ApiError::db("delete artifact locations", err))?;
    state.log(
        "location",
        format!("client {client_id} removed its locations for artifact {artifact_id}"),
        json!({ "artifact_id": artifact_id, "client_id": client_id, "removed": removed }),
    );
    Ok(removed)
}

fn verify_location(
    client: &ClientInfo,
    location: &ArtifactLocation,
    now: u64,
) -> (bool, Option<u64>) {
    if !client.mode.is_local() {
        // The server cannot read a remote filesystem.  Remote locations stay
        // valid until the client reports their removal or fails its heartbeat.
        return (client.status == elastic_core::ClientStatus::Online, None);
    }
    let path = Path::new(&location.path);
    if !path.exists() {
        return (false, Some(now));
    }
    if let Some(expected) = &location.checksum {
        let actual = if path.is_dir() {
            compute_module_checksum(path).ok()
        } else {
            elastic_core::compute_file_checksum(path).ok()
        };
        if actual.as_deref() != Some(expected.as_str()) {
            return (false, Some(now));
        }
    }
    (true, Some(now))
}

pub fn validate_locations(
    state: &AppState,
    artifact_id: &str,
) -> ServiceResult<LocationValidation> {
    let locations = state
        .db
        .list_locations_for_artifact(artifact_id)
        .map_err(|err| ApiError::db("load artifact locations", err))?;
    let now = now_ms();
    let mut result = LocationValidation {
        artifact_id: artifact_id.to_string(),
        ..LocationValidation::default()
    };
    let mut clients: HashMap<String, ClientInfo> = HashMap::new();
    for location in locations {
        result.checked += 1;
        let client = if let Some(client) = clients.get(&location.client_id) {
            Some(client.clone())
        } else {
            let client = state
                .db
                .get_client(&location.client_id)
                .map_err(|err| ApiError::db("load location client", err))?;
            if let Some(client) = &client {
                clients.insert(location.client_id.clone(), client.clone());
            }
            client
        };
        let Some(client) = client else {
            state
                .db
                .set_location_valid(
                    artifact_id,
                    &location.client_id,
                    &location.path,
                    false,
                    Some(now),
                )
                .map_err(|err| ApiError::db("invalidate location", err))?;
            result.invalid += 1;
            continue;
        };
        if !client.mode.is_local() {
            result.skipped_remote += 1;
            continue;
        }
        let (valid, verified_at) = verify_location(&client, &location, now);
        state
            .db
            .set_location_valid(
                artifact_id,
                &location.client_id,
                &location.path,
                valid,
                verified_at,
            )
            .map_err(|err| ApiError::db("update location validity", err))?;
        if valid {
            result.valid += 1;
        } else {
            result.invalid += 1;
        }
    }
    Ok(result)
}

/// Validate the paths of every local client location.  Called by GC so a
/// deleted or changed file automatically makes its old binary collectable.
pub fn validate_all_local_locations(state: &AppState) -> ServiceResult<(usize, usize)> {
    let locations = state
        .db
        .list_valid_locations()
        .map_err(|err| ApiError::db("list valid locations", err))?;
    let now = now_ms();
    let mut checked = 0;
    let mut invalid = 0;
    let mut clients: HashMap<String, ClientInfo> = HashMap::new();
    for location in locations {
        let client = if let Some(client) = clients.get(&location.client_id) {
            Some(client.clone())
        } else {
            let client = state
                .db
                .get_client(&location.client_id)
                .map_err(|err| ApiError::db("load location client", err))?;
            if let Some(client) = &client {
                clients.insert(location.client_id.clone(), client.clone());
            }
            client
        };
        let Some(client) = client else {
            state
                .db
                .set_location_valid(
                    &location.artifact_id,
                    &location.client_id,
                    &location.path,
                    false,
                    Some(now),
                )
                .map_err(|err| ApiError::db("invalidate orphan location", err))?;
            invalid += 1;
            continue;
        };
        if !client.mode.is_local() {
            continue;
        }
        checked += 1;
        let (valid, verified_at) = verify_location(&client, &location, now);
        if !valid {
            state
                .db
                .set_location_valid(
                    &location.artifact_id,
                    &location.client_id,
                    &location.path,
                    false,
                    verified_at,
                )
                .map_err(|err| ApiError::db("invalidate changed location", err))?;
            invalid += 1;
        }
    }
    Ok((checked, invalid))
}

pub fn lease_artifact(state: &AppState, request: &LeaseRequest) -> ServiceResult<LeaseInfo> {
    let record = state
        .db
        .get_artifact(&request.artifact_id)
        .map_err(|err| ApiError::db("load artifact", err))?
        .ok_or_else(|| {
            ApiError::not_found(format!("artifact {} does not exist", request.artifact_id))
        })?;
    let now = now_ms();
    let ttl = request.ttl_secs.unwrap_or(LEASE_DEFAULT_SECS).max(1);
    let id = Uuid::new_v4().to_string();
    let expires_at = now + ttl.saturating_mul(1_000);
    state
        .db
        .add_lease(&id, &request.artifact_id, &request.owner, expires_at, now)
        .map_err(|err| ApiError::db("create lease", err))?;
    state.log(
        "lease",
        format!(
            "leased artifact {} to {}",
            request.artifact_id, request.owner
        ),
        json!({
            "lease_id": id,
            "artifact_id": request.artifact_id,
            "owner": request.owner,
            "expires_at": expires_at,
        }),
    );
    Ok(LeaseInfo {
        id,
        artifact_id: record.info.id,
        owner: request.owner.clone(),
        expires_at,
        created_at: now,
    })
}

pub fn release_lease(state: &AppState, lease_id: &str) -> ServiceResult<bool> {
    let removed = state
        .db
        .delete_lease(lease_id)
        .map_err(|err| ApiError::db("release lease", err))?;
    state.log(
        "lease",
        format!("released lease {lease_id}"),
        json!({ "lease_id": lease_id, "removed": removed }),
    );
    Ok(removed)
}

// ----------------------------------------------------------------------
// Client repository scanning and deletion
// ----------------------------------------------------------------------

fn local_markers(client: &ClientInfo) -> ServiceResult<Vec<DependencyMarker>> {
    let repo = Path::new(if client.mode == elastic_core::ClientMode::Docker {
        client
            .host_repo_path
            .as_deref()
            .unwrap_or(&client.repo_path)
    } else {
        &client.repo_path
    });
    let directory = repo.join(".elastic").join("deps");
    if !directory.exists() {
        return Ok(Vec::new());
    }
    let mut markers = Vec::new();
    let entries = fs::read_dir(&directory)
        .map_err(|err| ApiError::internal(format!("read client marker directory: {err}")))?;
    for entry in entries {
        let entry = entry.map_err(|err| ApiError::internal(err.to_string()))?;
        if !entry.path().is_file() {
            continue;
        }
        if entry.path().extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let text =
            fs::read_to_string(entry.path()).map_err(|err| ApiError::internal(err.to_string()))?;
        let marker: DependencyMarker = serde_json::from_str(&text).map_err(|err| {
            ApiError::bad_request(format!(
                "invalid dependency marker {}: {err}",
                entry.path().display()
            ))
        })?;
        markers.push(marker);
    }
    markers.sort_by(|left, right| (&left.name, &left.version).cmp(&(&right.name, &right.version)));
    Ok(markers)
}

async fn remote_markers(
    state: &AppState,
    client: &ClientInfo,
) -> ServiceResult<Vec<DependencyMarker>> {
    let callback = client.callback_url.as_ref().ok_or_else(|| {
        ApiError::bad_request(format!(
            "remote client {} has no callback URL",
            client.client_id
        ))
    })?;
    let url = format!("{}/scan", callback.trim_end_matches('/'));
    let response = state
        .http
        .post(&url)
        .timeout(Duration::from_secs(5))
        .json(&json!({}))
        .send()
        .await
        .map_err(|err| {
            ApiError::conflict(
                "client_unreachable",
                format!("cannot inspect remote client at {url}: {err}"),
            )
        })?;
    if !response.status().is_success() {
        return Err(ApiError::conflict(
            "client_unreachable",
            format!("remote client scan returned {}", response.status()),
        ));
    }
    let payload: ScanPayload = response
        .json()
        .await
        .map_err(|err| ApiError::bad_request(format!("invalid remote scan payload: {err}")))?;
    Ok(payload.markers)
}

pub async fn scan_client(state: &AppState, client_id: &str) -> ServiceResult<ScanResult> {
    let client = state
        .db
        .get_client(client_id)
        .map_err(|err| ApiError::db("load client", err))?
        .ok_or_else(|| ApiError::not_found(format!("client {client_id} is not registered")))?;
    if client.status == elastic_core::ClientStatus::Destroyed {
        return Err(ApiError::conflict(
            "client_destroyed",
            format!("client {client_id} was destroyed; register it again first"),
        ));
    }
    let markers = if client.mode.is_local() {
        local_markers(&client)?
    } else {
        match remote_markers(state, &client).await {
            Ok(markers) => markers,
            Err(err) => {
                let _ = detach_client_for_offline(state, &client, "remote scan failed", false);
                let _ = gc::run_gc(
                    state,
                    GcRequest {
                        reason: Some(format!("client-unreachable:{}", client.client_id)),
                        dry_run: false,
                    },
                );
                return Err(err);
            }
        }
    };
    let now = now_ms();
    let current: HashSet<(String, String)> = state
        .db
        .client_dependency_keys(client_id)
        .map_err(|err| ApiError::db("load client dependency keys", err))?
        .into_iter()
        .collect();
    let desired: HashSet<(String, String)> = markers
        .iter()
        .map(|marker| (marker.name.clone(), marker.version.clone()))
        .collect();
    let mut added = 0;
    for marker in &markers {
        let source_id = marker
            .source_artifact_id
            .clone()
            .unwrap_or_else(|| source_key(&marker.module_checksum).id());
        if let Some(record) = state
            .db
            .get_artifact(&source_id)
            .map_err(|err| ApiError::db("load scanned source", err))?
        {
            if record.info.state == ArtifactState::Trash {
                state
                    .db
                    .set_artifact_state(&source_id, ArtifactState::Live, None)
                    .map_err(|err| ApiError::db("restore scanned source", err))?;
            }
        }
        if state
            .db
            .add_ref(
                client_id,
                &source_id,
                Some(&marker.name),
                Some(&marker.version),
                "dep-source",
                now,
            )
            .map_err(|err| ApiError::db("reference scanned source", err))?
        {
            added += 1;
        }
        let binary_id = marker.binary_artifact_id.clone().unwrap_or_else(|| {
            binary_key(
                &marker.module_checksum,
                marker.profile,
                marker.optimization,
                &marker.target,
            )
            .id()
        });
        if let Some(record) = state
            .db
            .get_artifact(&binary_id)
            .map_err(|err| ApiError::db("load scanned artifact", err))?
        {
            if record.info.state == ArtifactState::Trash {
                state
                    .db
                    .set_artifact_state(&binary_id, ArtifactState::Live, None)
                    .map_err(|err| ApiError::db("restore scanned binary", err))?;
            }
            if state
                .db
                .add_ref(
                    client_id,
                    &binary_id,
                    Some(&marker.name),
                    Some(&marker.version),
                    "dep-binary",
                    now,
                )
                .map_err(|err| ApiError::db("reference scanned binary", err))?
            {
                added += 1;
            }
        }
    }
    let mut removed = 0;
    for (name, version) in current.difference(&desired) {
        removed += state
            .db
            .remove_dependency_refs(client_id, name, version)
            .map_err(|err| ApiError::db("remove stale refs", err))?;
    }
    let _ = state.db.heartbeat(client_id, now);
    state.log(
        "scan",
        format!("scanned client {client_id}"),
        json!({
            "client_id": client_id,
            "present": markers.len(),
            "added": added,
            "removed": removed,
        }),
    );
    let _ = gc::run_gc(
        state,
        GcRequest {
            reason: Some(format!("client-scan:{client_id}")),
            dry_run: false,
        },
    );
    Ok(ScanResult {
        client_id: client_id.to_string(),
        present: markers.len(),
        added,
        removed,
        markers,
    })
}

pub fn delete_client(state: &AppState, client_id: &str) -> ServiceResult<ClientDeleteResponse> {
    let client = state
        .db
        .get_client(client_id)
        .map_err(|err| ApiError::db("load client", err))?
        .ok_or_else(|| ApiError::not_found(format!("client {client_id} is not registered")))?;
    let (detached_refs, removed_pins, _leases) = state
        .db
        .detach_client(client_id)
        .map_err(|err| ApiError::db("detach client", err))?;
    let now = now_ms();
    state
        .db
        .mark_client_destroyed(client_id, now)
        .map_err(|err| ApiError::db("mark client destroyed", err))?;
    state.log(
        "client",
        format!(
            "destroyed client {client_id} ({}); detached {} refs and {} pins",
            client.repo_path, detached_refs, removed_pins
        ),
        json!({
            "client_id": client_id,
            "repo_path": client.repo_path,
            "mode": client.mode,
            "detached_refs": detached_refs,
            "removed_pins": removed_pins,
        }),
    );
    let report = gc::run_gc(
        state,
        GcRequest {
            reason: Some(format!("client-destroyed:{client_id}")),
            dry_run: false,
        },
    )
    .unwrap_or_default();
    Ok(ClientDeleteResponse {
        client_id: client_id.to_string(),
        detached_refs,
        removed_pins,
        trashed_artifacts: report.trashed,
        deleted_artifacts: report.deleted,
    })
}

pub fn detach_client_for_offline(
    state: &AppState,
    client: &ClientInfo,
    reason: &str,
    remove_pins: bool,
) -> ServiceResult<(usize, usize)> {
    let (refs, pins, _leases) = if remove_pins {
        state
            .db
            .detach_client(&client.client_id)
            .map_err(|err| ApiError::db("detach offline client", err))?
    } else {
        state
            .db
            .detach_client_keep_pins(&client.client_id)
            .map_err(|err| ApiError::db("detach offline client", err))?
    };
    state
        .db
        .set_client_status(&client.client_id, elastic_core::ClientStatus::Offline)
        .map_err(|err| ApiError::db("mark client offline", err))?;
    state.log(
        "client",
        format!("detached client {} because {reason}", client.client_id),
        json!({
            "client_id": client.client_id,
            "mode": client.mode,
            "reason": reason,
            "detached_refs": refs,
            "removed_pins": pins,
            "pins_kept": !remove_pins,
        }),
    );
    Ok((refs, pins))
}

pub fn register_client(
    state: &AppState,
    request: &RegisterClientRequest,
) -> ServiceResult<ClientInfo> {
    if request.client_id.trim().is_empty() {
        return Err(ApiError::bad_request("client_id is required"));
    }
    let repo_path = PathBuf::from(&request.repo_path);
    if !repo_path.is_absolute() {
        return Err(ApiError::bad_request(
            "repo_path must be an absolute path so the server can inspect it",
        ));
    }
    if request.mode == elastic_core::ClientMode::Remote && request.callback_url.is_none() {
        return Err(ApiError::bad_request(
            "remote clients must provide callback_url",
        ));
    }
    if let Some(host_path) = &request.host_repo_path {
        if !Path::new(host_path).is_absolute() {
            return Err(ApiError::bad_request(
                "host_repo_path must be an absolute path",
            ));
        }
    }
    if let Some(callback) = &request.callback_url {
        if !(callback.starts_with("http://") || callback.starts_with("https://")) {
            return Err(ApiError::bad_request("callback_url must be an http(s) URL"));
        }
    }
    let now = now_ms();
    let client = state
        .db
        .upsert_client(request, now)
        .map_err(|err| ApiError::db("register client", err))?;
    state.log(
        "client",
        format!(
            "registered client {} ({} mode) at {}",
            client.client_id, client.mode, client.repo_path
        ),
        json!({
            "client_id": client.client_id,
            "mode": client.mode,
            "repo_path": client.repo_path,
            "callback_url": client.callback_url,
        }),
    );
    Ok(client)
}
