use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use elastic_core::ScanPayload;
use serde_json::{json, Value};

use crate::api::ApiClient;
use crate::config::ClientConfig;
use crate::marker::MarkerStore;

#[derive(Clone)]
struct DaemonState {
    markers: MarkerStore,
    callback_log: PathBuf,
}

pub async fn run_daemon(config: ClientConfig, port: u16) -> anyhow::Result<()> {
    let state = Arc::new(DaemonState {
        markers: MarkerStore::new(&config.repo_path),
        callback_log: config.repo_path.join(".elastic").join("callbacks.jsonl"),
    });
    let app = Router::new()
        .route("/health", get(|| async { Json(json!({ "status": "ok" })) }))
        .route("/scan", get(scan).post(scan))
        .route("/callback", post(callback))
        // A registration callback URL is usually just the daemon base URL.
        .route("/", post(callback))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    let addr = listener.local_addr()?;
    println!("client daemon listening on http://{addr}");
    println!("scan endpoint: http://{addr}/scan");
    let api = ApiClient::new(&config.server);
    let client_id = config.client_id.clone();
    let heartbeat = tokio::spawn(async move {
        let interval = Duration::from_secs(config.heartbeat_secs.max(1));
        loop {
            match api.heartbeat(&client_id).await {
                Ok(_) => tracing::debug!("heartbeat sent for {client_id}"),
                Err(err) => tracing::warn!("heartbeat failed for {client_id}: {err}"),
            }
            tokio::time::sleep(interval).await;
        }
    });
    let serve = axum::serve(listener, app);
    tokio::select! {
        result = serve => {
            result?;
        }
        _ = tokio::signal::ctrl_c() => {
            println!("shutting down daemon");
        }
    }
    heartbeat.abort();
    Ok(())
}

async fn scan(State(state): State<Arc<DaemonState>>) -> Json<ScanPayload> {
    let markers = state.markers.list().unwrap_or_default();
    Json(ScanPayload { markers })
}

async fn callback(
    State(state): State<Arc<DaemonState>>,
    Json(payload): Json<Value>,
) -> Json<Value> {
    if let Some(parent) = state.callback_log.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&state.callback_log)
    {
        let _ = writeln!(
            file,
            "{}",
            serde_json::to_string(&payload).unwrap_or_default()
        );
    }
    Json(json!({ "received": true }))
}
