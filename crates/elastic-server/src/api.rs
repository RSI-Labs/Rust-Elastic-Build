use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use elastic_core::{
    now_ms, ActionListQuery, AddRefRequest, ArtifactInfo, ArtifactListQuery, ArtifactState,
    CacheEntryQuery, CacheLookupRequest, EventListQuery, GcRequest, LeaseRequest, LeaseResponse,
    MonitorSnapshot, PackageBuildQuery, PackagePublishQuery, PinBody, PinRequest, PinResponse,
    PrebuiltBinaryQuery, RegisterClientRequest, RegisterWorkerRequest, RuntimeSettings,
    SettingsPatch, SubmitActionRequest, WorkerArtifactUploadResponse, WorkerInfo,
};
use serde_json::{json, Value};

use crate::config::Config;
use crate::dashboard;
use crate::error::{ApiError, ApiResult};
use crate::service;
use crate::state::AppState;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(dashboard_handler))
        .route("/health", get(health))
        .route("/metrics", get(metrics))
        .route("/api/v1/status", get(status))
        .route("/api/v1/monitor", get(monitor))
        .route("/api/v1/monitor/check", post(check_monitor))
        .route("/api/v1/settings", get(get_settings).patch(patch_settings))
        .route("/api/v1/clients", get(list_clients).post(register_client))
        .route(
            "/api/v1/clients/{client_id}",
            get(get_client).delete(delete_client),
        )
        .route("/api/v1/clients/{client_id}/heartbeat", post(heartbeat))
        .route("/api/v1/clients/{client_id}/scan", post(scan_client))
        .route(
            "/api/v1/clients/{client_id}/dependencies",
            get(list_dependencies).post(add_dependency),
        )
        .route(
            "/api/v1/clients/{client_id}/dependencies/{name}/{version}",
            delete(remove_dependency),
        )
        .route("/api/v1/packages", get(list_packages).put(publish_package))
        .route("/api/v1/packages/{name}/{version}", get(get_package))
        .route(
            "/api/v1/modules/{module_checksum}/package",
            get(get_package_by_checksum),
        )
        .route(
            "/api/v1/packages/{name}/{version}/source",
            get(package_source),
        )
        .route(
            "/api/v1/packages/{name}/{version}/binaries",
            put(publish_prebuilt_binary),
        )
        .route(
            "/api/v1/packages/{name}/{version}/build",
            post(build_package),
        )
        .route("/api/v1/cache/lookup", post(cache_lookup))
        .route("/api/v1/cache/entries", put(cache_store))
        .route("/api/v1/cache/entries/{artifact_id}", get(get_cache_entry))
        .route("/api/v1/artifacts", get(list_artifacts))
        .route("/api/v1/artifacts/{artifact_id}", get(get_artifact))
        .route(
            "/api/v1/artifacts/{artifact_id}/detail",
            get(artifact_detail),
        )
        .route(
            "/api/v1/artifacts/{artifact_id}/download",
            get(download_artifact),
        )
        .route("/api/v1/artifacts/{artifact_id}/refs", post(add_ref))
        .route(
            "/api/v1/artifacts/{artifact_id}/refs/{client_id}",
            delete(remove_ref),
        )
        .route("/api/v1/artifacts/{artifact_id}/pin", post(pin_artifact))
        .route(
            "/api/v1/artifacts/{artifact_id}/pin/{client_id}",
            delete(unpin_artifact),
        )
        .route(
            "/api/v1/artifacts/{artifact_id}/locations",
            get(list_locations).put(report_locations),
        )
        .route(
            "/api/v1/artifacts/{artifact_id}/locations/validate",
            post(validate_locations),
        )
        .route(
            "/api/v1/artifacts/{artifact_id}/locations/{client_id}",
            delete(remove_locations),
        )
        .route(
            "/api/v1/clients/{client_id}/locations",
            get(list_client_locations),
        )
        .route("/api/v1/leases", post(create_lease))
        .route("/api/v1/leases/{lease_id}", delete(release_lease))
        .route("/api/v1/actions", get(list_actions).post(submit_action))
        .route("/api/v1/actions/{action_id}", get(get_action))
        .route("/api/v1/actions/{action_id}/cancel", post(cancel_action))
        .route("/api/v1/workers", get(list_workers).post(register_worker))
        .route(
            "/api/v1/workers/{worker_id}/heartbeat",
            post(worker_heartbeat),
        )
        .route("/api/v1/workers/{worker_id}/lease", post(worker_lease))
        .route(
            "/api/v1/workers/{worker_id}/actions/{action_id}/artifact",
            put(upload_worker_artifact),
        )
        .route(
            "/api/v1/workers/{worker_id}/actions/{action_id}/complete",
            post(complete_worker_action),
        )
        .route("/api/v1/gc", post(run_gc))
        .route("/api/v1/gc/runs", get(list_gc_runs))
        .route("/api/v1/trash", get(list_trash))
        .route("/api/v1/trash/purge", post(purge_trash_all))
        .route("/api/v1/trash/{artifact_id}/restore", post(restore_trash))
        .route("/api/v1/trash/{artifact_id}", delete(purge_trash))
        .route("/api/v1/events", get(list_events))
        .route("/api/v1/logs", get(list_events))
        .layer(DefaultBodyLimit::max(1024 * 1024 * 1024))
        .with_state(state)
}

async fn dashboard_handler(State(state): State<AppState>) -> Html<String> {
    Html(dashboard::render(&state).await)
}

async fn health(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "started_at": state.started_at,
    }))
}

async fn metrics(State(state): State<AppState>) -> Response {
    let mut output = state.metrics.prometheus();
    if let Ok(stats) = state.db.stats() {
        output.push_str(&format!(
            "# TYPE elastic_live_bytes gauge\nelastic_live_bytes {}\n",
            stats.live_bytes
        ));
        output.push_str(&format!(
            "# TYPE elastic_trash_bytes gauge\nelastic_trash_bytes {}\n",
            stats.trash_bytes
        ));
        output.push_str(&format!(
            "# TYPE elastic_queue_depth gauge\nelastic_queue_depth {}\n",
            stats.queue_queued + stats.queue_blocked
        ));
        output.push_str(&format!(
            "# TYPE elastic_clients_online gauge\nelastic_clients_online {}\n",
            stats.clients_online
        ));
        output.push_str(&format!(
            "# TYPE elastic_artifacts_live gauge\nelastic_artifacts_live {}\n",
            stats.artifacts_live
        ));
    }
    (
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        output,
    )
        .into_response()
}

async fn status(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let status = crate::monitor::status(&state)?;
    Ok(Json(json!(status)))
}

async fn monitor(State(state): State<AppState>) -> ApiResult<Json<MonitorSnapshot>> {
    Ok(Json(crate::monitor::snapshot(&state)?))
}

async fn check_monitor(State(state): State<AppState>) -> ApiResult<Json<MonitorSnapshot>> {
    let snapshot = crate::monitor::snapshot(&state)?;
    let _ = crate::monitor::notify_new_alerts(&state, &snapshot).await;
    Ok(Json(snapshot))
}

async fn get_settings(State(state): State<AppState>) -> Json<RuntimeSettings> {
    Json(state.settings_snapshot())
}

async fn patch_settings(
    State(state): State<AppState>,
    Json(patch): Json<SettingsPatch>,
) -> ApiResult<Json<RuntimeSettings>> {
    Ok(Json(state.patch_settings(patch)?))
}

async fn list_clients(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let clients = state
        .db
        .list_clients()
        .map_err(|err| ApiError::db("list clients", err))?;
    Ok(Json(json!({ "clients": clients })))
}

async fn register_client(
    State(state): State<AppState>,
    Json(request): Json<RegisterClientRequest>,
) -> ApiResult<Json<Value>> {
    let client = service::register_client(&state, &request)?;
    Ok(Json(json!(client)))
}

async fn get_client(
    State(state): State<AppState>,
    Path(client_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let client = state
        .db
        .get_client(&client_id)
        .map_err(|err| ApiError::db("load client", err))?
        .ok_or_else(|| ApiError::not_found(format!("client {client_id} is not registered")))?;
    let refs = state
        .db
        .refs_for_client(&client_id)
        .map_err(|err| ApiError::db("load client refs", err))?;
    let pins = state
        .db
        .pins_for_client(&client_id)
        .map_err(|err| ApiError::db("load client pins", err))?;
    Ok(Json(
        json!({ "client": client, "refs": refs, "pins": pins }),
    ))
}

async fn heartbeat(
    State(state): State<AppState>,
    Path(client_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let client = state
        .db
        .heartbeat(&client_id, now_ms())
        .map_err(|err| ApiError::db("heartbeat", err))?
        .ok_or_else(|| ApiError::not_found(format!("client {client_id} is not registered")))?;
    Ok(Json(json!(client)))
}

async fn delete_client(
    State(state): State<AppState>,
    Path(client_id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(service::delete_client(&state, &client_id)?)))
}

async fn scan_client(
    State(state): State<AppState>,
    Path(client_id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(service::scan_client(&state, &client_id).await?)))
}

async fn list_dependencies(
    State(state): State<AppState>,
    Path(client_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let dependencies = service::list_client_dependencies(&state, &client_id)?;
    Ok(Json(json!({ "dependencies": dependencies })))
}

async fn add_dependency(
    State(state): State<AppState>,
    Path(client_id): Path<String>,
    Json(request): Json<elastic_core::AddDependencyRequest>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(service::add_dependency(
        &state, &client_id, &request
    )?)))
}

async fn remove_dependency(
    State(state): State<AppState>,
    Path((client_id, name, version)): Path<(String, String, String)>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(service::remove_dependency(
        &state, &client_id, &name, &version
    )?)))
}

async fn list_packages(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let packages = state
        .db
        .list_packages()
        .map_err(|err| ApiError::db("list packages", err))?;
    Ok(Json(json!({ "packages": packages })))
}

async fn publish_package(
    State(state): State<AppState>,
    Query(query): Query<PackagePublishQuery>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let package = service::publish_package(&state, &query.name, &query.version, &body)?;
    Ok(Json(json!(package)))
}

async fn get_package(
    State(state): State<AppState>,
    Path((name, version)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(service::get_package(&state, &name, &version)?)))
}

async fn get_package_by_checksum(
    State(state): State<AppState>,
    Path(module_checksum): Path<String>,
) -> ApiResult<Json<Value>> {
    let package = state
        .db
        .package_by_checksum(&module_checksum)
        .map_err(|err| ApiError::db("load package by checksum", err))?
        .ok_or_else(|| {
            ApiError::not_found(format!(
                "no package exists for module checksum {module_checksum}"
            ))
        })?;
    Ok(Json(json!(package)))
}

async fn package_source(
    State(state): State<AppState>,
    Path((name, version)): Path<(String, String)>,
) -> ApiResult<Response> {
    let package = service::get_package(&state, &name, &version)?;
    let bytes = service::package_source_bytes(&state, &package)?;
    download_response(bytes, "package-source.tar.gz")
}

async fn publish_prebuilt_binary(
    State(state): State<AppState>,
    Path((name, version)): Path<(String, String)>,
    Query(query): Query<PrebuiltBinaryQuery>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let artifact = service::publish_prebuilt_binary(&state, &name, &version, &query, &body)?;
    Ok(Json(json!(artifact)))
}

async fn build_package(
    State(state): State<AppState>,
    Path((name, version)): Path<(String, String)>,
    Query(query): Query<PackageBuildQuery>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(service::build_package(
        &state, &name, &version, &query
    )?)))
}

async fn cache_lookup(
    State(state): State<AppState>,
    Json(request): Json<CacheLookupRequest>,
) -> ApiResult<Json<Value>> {
    let artifact = service::lookup_cache_entry(&state, &request)?;
    Ok(Json(json!({ "hit": true, "artifact": artifact })))
}

async fn cache_store(
    State(state): State<AppState>,
    Query(query): Query<CacheEntryQuery>,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    let artifact = service::store_cache_entry(&state, &query, &body)?;
    Ok(Json(json!(artifact)))
}

async fn get_cache_entry(
    State(state): State<AppState>,
    Path(artifact_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let record = state
        .db
        .get_artifact(&artifact_id)
        .map_err(|err| ApiError::db("load cache entry", err))?
        .ok_or_else(|| ApiError::not_found("cache entry does not exist"))?;
    if record.info.state != ArtifactState::Live {
        return Err(ApiError::not_found("cache entry is not live"));
    }
    Ok(Json(json!(state.artifact_info(&record))))
}

async fn list_artifacts(
    State(state): State<AppState>,
    Query(query): Query<ArtifactListQuery>,
) -> ApiResult<Json<Value>> {
    let state_filter = match query.state.as_deref() {
        Some("live") => Some(ArtifactState::Live),
        Some("pending") => Some(ArtifactState::Pending),
        Some("trash") => Some(ArtifactState::Trash),
        Some("failed") => Some(ArtifactState::Failed),
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "unknown artifact state {other}"
            )))
        }
        None => None,
    };
    let records = state
        .db
        .list_artifacts(state_filter, query.limit.unwrap_or(200).min(10_000))
        .map_err(|err| ApiError::db("list artifacts", err))?;
    Ok(Json(json!({
        "artifacts": state.artifact_records_to_infos(&records)
    })))
}

async fn get_artifact(
    State(state): State<AppState>,
    Path(artifact_id): Path<String>,
) -> ApiResult<Json<ArtifactInfo>> {
    let record = state
        .db
        .get_artifact(&artifact_id)
        .map_err(|err| ApiError::db("load artifact", err))?
        .ok_or_else(|| ApiError::not_found(format!("artifact {artifact_id} does not exist")))?;
    Ok(Json(state.artifact_info(&record)))
}

async fn artifact_detail(
    State(state): State<AppState>,
    Path(artifact_id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(service::artifact_detail(&state, &artifact_id)?)))
}

async fn download_artifact(
    State(state): State<AppState>,
    Path(artifact_id): Path<String>,
) -> ApiResult<Response> {
    let record = state
        .db
        .get_artifact(&artifact_id)
        .map_err(|err| ApiError::db("load artifact", err))?
        .ok_or_else(|| ApiError::not_found(format!("artifact {artifact_id} does not exist")))?;
    let blob = record
        .blob
        .ok_or_else(|| ApiError::not_found("artifact has no downloadable blob"))?;
    let bytes = state
        .store
        .get(&blob)
        .map_err(|err| ApiError::internal(format!("read artifact blob: {err}")))?;
    state
        .db
        .touch_artifact(&artifact_id, now_ms())
        .map_err(|err| ApiError::db("touch artifact", err))?;
    let filename = format!("{}.tar.gz", record.info.kind.as_str());
    let mut response = download_response(bytes, &filename)?;
    response.headers_mut().insert(
        header::HeaderName::from_static("x-artifact-id"),
        header::HeaderValue::from_str(&artifact_id)
            .map_err(|err| ApiError::internal(err.to_string()))?,
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("x-content-sha256"),
        header::HeaderValue::from_str(&blob).map_err(|err| ApiError::internal(err.to_string()))?,
    );
    Ok(response)
}

fn download_response(bytes: Vec<u8>, filename: &str) -> ApiResult<Response> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/gzip")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}\"", filename.replace('"', "")),
        )
        .body(axum::body::Body::from(bytes))
        .map_err(|err| ApiError::internal(err.to_string()))
}

async fn add_ref(
    State(state): State<AppState>,
    Path(artifact_id): Path<String>,
    Json(request): Json<AddRefRequest>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(service::add_artifact_ref(
        &state,
        &artifact_id,
        &request
    )?)))
}

async fn remove_ref(
    State(state): State<AppState>,
    Path((artifact_id, client_id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(service::remove_artifact_ref(
        &state,
        &artifact_id,
        &client_id
    )?)))
}

async fn pin_artifact(
    State(state): State<AppState>,
    Path(artifact_id): Path<String>,
    Json(body): Json<PinBody>,
) -> ApiResult<Json<PinResponse>> {
    let request = PinRequest {
        artifact_id: artifact_id.clone(),
        client_id: body.client_id,
    };
    service::pin_artifact(&state, &artifact_id, &request)?;
    let pins = service::artifact_pins(&state, &artifact_id)?;
    let protected = state.settings_snapshot().pin_enabled && !pins.is_empty();
    Ok(Json(PinResponse {
        artifact_id,
        pins,
        protected,
    }))
}

async fn unpin_artifact(
    State(state): State<AppState>,
    Path((artifact_id, client_id)): Path<(String, String)>,
) -> ApiResult<Json<PinResponse>> {
    service::unpin_artifact(&state, &artifact_id, &client_id)?;
    let pins = service::artifact_pins(&state, &artifact_id)?;
    let protected = state.settings_snapshot().pin_enabled && !pins.is_empty();
    Ok(Json(PinResponse {
        artifact_id,
        pins,
        protected,
    }))
}

async fn list_locations(
    State(state): State<AppState>,
    Path(artifact_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let locations = service::locations_for_artifact(&state, &artifact_id)?;
    Ok(Json(json!({ "locations": locations })))
}

async fn list_client_locations(
    State(state): State<AppState>,
    Path(client_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let locations = service::locations_for_client(&state, &client_id)?;
    Ok(Json(json!({ "locations": locations })))
}

async fn report_locations(
    State(state): State<AppState>,
    Path(artifact_id): Path<String>,
    Json(request): Json<elastic_core::ReportLocationsRequest>,
) -> ApiResult<Json<Value>> {
    let locations = service::report_locations(&state, &artifact_id, &request)?;
    Ok(Json(json!({ "locations": locations })))
}

async fn remove_locations(
    State(state): State<AppState>,
    Path((artifact_id, client_id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let removed = service::remove_locations(&state, &artifact_id, &client_id)?;
    Ok(Json(json!({
        "artifact_id": artifact_id,
        "client_id": client_id,
        "removed": removed,
    })))
}

async fn validate_locations(
    State(state): State<AppState>,
    Path(artifact_id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(service::validate_locations(
        &state,
        &artifact_id
    )?)))
}

async fn create_lease(
    State(state): State<AppState>,
    Json(request): Json<LeaseRequest>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(service::lease_artifact(&state, &request)?)))
}

async fn release_lease(
    State(state): State<AppState>,
    Path(lease_id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!({
        "lease_id": lease_id,
        "removed": service::release_lease(&state, &lease_id)?,
    })))
}

async fn submit_action(
    State(state): State<AppState>,
    Json(request): Json<SubmitActionRequest>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(service::submit_action(&state, &request)?)))
}

async fn list_actions(
    State(state): State<AppState>,
    Query(query): Query<ActionListQuery>,
) -> ApiResult<Json<Value>> {
    let actions = state
        .db
        .list_actions(
            query.status.as_deref(),
            query.limit.unwrap_or(200).min(10_000),
        )
        .map_err(|err| ApiError::db("list actions", err))?;
    Ok(Json(json!({ "actions": actions })))
}

async fn get_action(
    State(state): State<AppState>,
    Path(action_id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(service::get_action(&state, &action_id)?)))
}

async fn cancel_action(
    State(state): State<AppState>,
    Path(action_id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(service::cancel_action(&state, &action_id)?)))
}

async fn list_workers(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let workers = state
        .db
        .list_workers()
        .map_err(|err| ApiError::db("list workers", err))?;
    Ok(Json(json!({ "workers": workers })))
}

async fn register_worker(
    State(state): State<AppState>,
    Json(request): Json<RegisterWorkerRequest>,
) -> ApiResult<Json<WorkerInfo>> {
    if request.worker_id.trim().is_empty() {
        return Err(ApiError::bad_request("worker_id is required"));
    }
    let now = now_ms();
    let worker = WorkerInfo {
        worker_id: request.worker_id.clone(),
        url: request.url,
        kind: "remote".into(),
        os: request.os.unwrap_or_else(|| std::env::consts::OS.into()),
        arch: request
            .arch
            .unwrap_or_else(|| std::env::consts::ARCH.into()),
        max_concurrency: request.max_concurrency.unwrap_or(1),
        status: "online".into(),
        registered_at: now,
        last_seen: now,
    };
    state
        .db
        .upsert_worker(&worker)
        .map_err(|err| ApiError::db("register worker", err))?;
    state.log(
        "worker",
        format!("registered worker {}", worker.worker_id),
        json!({ "worker_id": worker.worker_id, "max_concurrency": worker.max_concurrency }),
    );
    Ok(Json(worker))
}

async fn worker_heartbeat(
    State(state): State<AppState>,
    Path(worker_id): Path<String>,
) -> ApiResult<Json<Value>> {
    state
        .db
        .touch_worker(&worker_id, now_ms())
        .map_err(|err| ApiError::db("worker heartbeat", err))?;
    Ok(Json(json!({ "worker_id": worker_id, "status": "online" })))
}

async fn worker_lease(
    State(state): State<AppState>,
    Path(worker_id): Path<String>,
) -> ApiResult<Json<LeaseResponse>> {
    state
        .db
        .touch_worker(&worker_id, now_ms())
        .map_err(|err| ApiError::db("worker heartbeat", err))?;
    let action = state
        .db
        .claim_action(&worker_id, now_ms())
        .map_err(|err| ApiError::db("lease action", err))?;
    if let Some(action) = &action {
        state.log(
            "worker",
            format!("worker {worker_id} leased action {}", action.id),
            json!({ "worker_id": worker_id, "action_id": action.id }),
        );
    }
    Ok(Json(LeaseResponse { action }))
}

async fn upload_worker_artifact(
    State(state): State<AppState>,
    Path((worker_id, action_id)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Json<WorkerArtifactUploadResponse>> {
    Ok(Json(service::upload_worker_artifact(
        &state, &worker_id, &action_id, &body,
    )?))
}

async fn complete_worker_action(
    State(state): State<AppState>,
    Path((worker_id, action_id)): Path<(String, String)>,
    Json(request): Json<elastic_core::ActionCompleteRequest>,
) -> ApiResult<Json<Value>> {
    let action = service::complete_worker_action(
        &state,
        &worker_id,
        &action_id,
        request.success,
        request.error,
    )?;
    Ok(Json(json!(action)))
}

async fn run_gc(
    State(state): State<AppState>,
    Json(request): Json<GcRequest>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(crate::gc::run_gc(&state, request)?)))
}

async fn list_gc_runs(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let runs = state
        .db
        .list_gc_runs(200)
        .map_err(|err| ApiError::db("list GC runs", err))?;
    Ok(Json(json!({ "runs": runs })))
}

async fn list_trash(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(json!({
        "artifacts": crate::gc::list_trash(&state)?
    })))
}

async fn restore_trash(
    State(state): State<AppState>,
    Path(artifact_id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(crate::gc::restore_artifact(
        &state,
        &artifact_id
    )?)))
}

async fn purge_trash(
    State(state): State<AppState>,
    Path(artifact_id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!({
        "artifact_id": artifact_id,
        "purged": crate::gc::purge_trash_artifact(&state, &artifact_id)?,
    })))
}

async fn purge_trash_all(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(json!({
        "purged": crate::gc::purge_all_trash(&state)?,
    })))
}

async fn list_events(
    State(state): State<AppState>,
    Query(query): Query<EventListQuery>,
) -> ApiResult<Json<Value>> {
    let events = state
        .db
        .list_events(
            query.kind.as_deref(),
            query.since_id,
            query.limit.unwrap_or(200).min(10_000),
        )
        .map_err(|err| ApiError::db("list events", err))?;
    Ok(Json(json!({ "events": events })))
}

/// Used by main and integration tests to set up a router without duplicating
/// route definitions.
pub fn app(state: AppState) -> Router {
    router(state)
}

pub fn default_config_for(state: &AppState) -> Config {
    (*state.config).clone()
}
