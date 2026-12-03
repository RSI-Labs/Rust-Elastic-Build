use std::path::Path;
use std::time::Duration;

use elastic_core::{now_ms, ClientMode};
use serde_json::json;

use crate::state::AppState;

pub fn spawn_offline_monitor(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let settings = state.settings_snapshot();
            let timeout_ms = settings.client_timeout_secs.saturating_mul(1_000);
            let interval = (timeout_ms / 3).clamp(100, 5_000);
            tokio::time::sleep(Duration::from_millis(interval)).await;
            let cutoff = now_ms().saturating_sub(timeout_ms);
            let stale = match state.db.stale_clients(cutoff) {
                Ok(clients) => clients,
                Err(err) => {
                    tracing::warn!("offline scan failed: {err}");
                    continue;
                }
            };
            let mut detached = false;
            for client in stale {
                if client.mode == ClientMode::Remote {
                    let _ = crate::service::detach_client_for_offline(
                        &state,
                        &client,
                        "heartbeat timed out",
                        false,
                    );
                    detached = true;
                } else {
                    let path = if client.mode == ClientMode::Docker {
                        client
                            .host_repo_path
                            .as_deref()
                            .unwrap_or(&client.repo_path)
                    } else {
                        &client.repo_path
                    };
                    if !Path::new(path).exists() {
                        let _ = crate::service::detach_client_for_offline(
                            &state,
                            &client,
                            "local repository path no longer exists",
                            true,
                        );
                        detached = true;
                    } else {
                        let _ = state.db.set_client_status(
                            &client.client_id,
                            elastic_core::ClientStatus::Offline,
                        );
                    }
                }
            }
            if detached {
                let _ = crate::gc::run_gc(
                    &state,
                    elastic_core::GcRequest {
                        reason: Some("client-offline".into()),
                        dry_run: false,
                    },
                );
            }
        }
    })
}

pub fn spawn_gc_loop(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let interval = state.settings_snapshot().gc_interval_secs;
            if interval == 0 {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            tokio::time::sleep(Duration::from_secs(interval)).await;
            let result = crate::gc::run_gc(
                &state,
                elastic_core::GcRequest {
                    reason: Some("scheduled".into()),
                    dry_run: false,
                },
            );
            if let Err(err) = result {
                state.log(
                    "gc",
                    format!("scheduled GC failed: {err}"),
                    json!({ "error": err.to_string() }),
                );
            }
        }
    })
}

pub fn spawn_monitor_loop(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let settings = state.settings_snapshot();
            if settings.monitor_interval_secs == 0 {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            tokio::time::sleep(Duration::from_secs(settings.monitor_interval_secs)).await;
            match crate::monitor::snapshot(&state) {
                Ok(snapshot) => {
                    if !snapshot.alerts.is_empty() {
                        state.log(
                            "monitor",
                            format!("{} active alert(s)", snapshot.alerts.len()),
                            json!({ "alerts": snapshot.alerts }),
                        );
                    }
                    let _ = crate::monitor::notify_new_alerts(&state, &snapshot).await;
                }
                Err(err) => tracing::warn!("monitor snapshot failed: {err}"),
            }
        }
    })
}
