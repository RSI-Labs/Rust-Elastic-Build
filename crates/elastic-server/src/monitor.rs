use std::collections::HashSet;

use elastic_core::{now_ms, Alert, MonitorSnapshot, ServerStatus};
use serde_json::json;

use crate::state::AppState;

pub fn status(state: &AppState) -> Result<ServerStatus, crate::error::ApiError> {
    let stats = state
        .db
        .stats()
        .map_err(|err| crate::error::ApiError::db("load server stats", err))?;
    let settings = state.settings_snapshot();
    Ok(ServerStatus {
        started_at: state.started_at,
        uptime_secs: now_ms().saturating_sub(state.started_at) / 1_000,
        clients_total: stats.clients_total,
        clients_online: stats.clients_online,
        clients_offline: stats.clients_offline,
        packages: stats.packages,
        artifacts_live: stats.artifacts_live,
        artifacts_pending: stats.artifacts_pending,
        artifacts_trashed: stats.artifacts_trashed,
        live_bytes: stats.live_bytes,
        trash_bytes: stats.trash_bytes,
        cache_limit_bytes: settings.cache_limit_bytes,
        trash_limit_bytes: settings.trash_limit_bytes,
        queue_queued: stats.queue_queued,
        queue_blocked: stats.queue_blocked,
        queue_running: stats.queue_running,
        actions_succeeded: stats.actions_succeeded,
        actions_failed: stats.actions_failed,
        gc_runs: stats.gc_runs,
        logs: stats.events,
        pin_enabled: settings.pin_enabled,
        trash_enabled: settings.trash_enabled,
        download_policy: settings.download_policy,
        default_build_profile: settings.default_build_profile,
        default_optimization: settings.default_optimization,
    })
}

pub fn snapshot(state: &AppState) -> Result<MonitorSnapshot, crate::error::ApiError> {
    let status = status(state)?;
    let settings = state.settings_snapshot();
    let mut alerts = Vec::new();
    if settings.cache_limit_bytes > 0 {
        let percent = status
            .live_bytes
            .saturating_mul(100)
            .checked_div(settings.cache_limit_bytes)
            .unwrap_or(0);
        if percent >= settings.alert_cache_percent as u64 {
            alerts.push(Alert {
                level: "warning".into(),
                code: "cache_near_limit".into(),
                message: format!(
                    "live cache uses {} of {} bytes ({}%)",
                    status.live_bytes, settings.cache_limit_bytes, percent
                ),
            });
        }
    }
    if settings.trash_enabled && settings.trash_limit_bytes > 0 {
        let percent = status
            .trash_bytes
            .saturating_mul(100)
            .checked_div(settings.trash_limit_bytes)
            .unwrap_or(0);
        if percent >= 90 {
            alerts.push(Alert {
                level: "warning".into(),
                code: "trash_near_limit".into(),
                message: format!(
                    "trash bin uses {} of {} bytes ({}%)",
                    status.trash_bytes, settings.trash_limit_bytes, percent
                ),
            });
        }
    }
    if status.queue_queued > 1_000 {
        alerts.push(Alert {
            level: "warning".into(),
            code: "queue_backlog".into(),
            message: format!("{} build actions are queued", status.queue_queued),
        });
    }
    if status.actions_failed > 0 {
        alerts.push(Alert {
            level: "info".into(),
            code: "actions_failed".into(),
            message: format!("{} build action(s) have failed", status.actions_failed),
        });
    }
    if status.clients_offline > 0 {
        alerts.push(Alert {
            level: "info".into(),
            code: "clients_offline".into(),
            message: format!("{} client(s) are offline", status.clients_offline),
        });
    }
    if !settings.pin_enabled {
        alerts.push(Alert {
            level: "info".into(),
            code: "pin_disabled".into(),
            message: "pin protection is disabled; unreferenced artifacts can be collected".into(),
        });
    }
    Ok(MonitorSnapshot {
        generated_at: now_ms(),
        status,
        alerts,
    })
}

/// Deliver newly raised alerts to the configured webhook (if any).  Alerts
/// that disappear are forgotten so they can be delivered again if they recur.
pub async fn notify_new_alerts(
    state: &AppState,
    snapshot: &MonitorSnapshot,
) -> Result<usize, crate::error::ApiError> {
    let settings = state.settings_snapshot();
    let current: HashSet<String> = snapshot
        .alerts
        .iter()
        .map(|alert| alert.code.clone())
        .collect();
    let mut notified = state.notified_alerts.lock().await;
    notified.retain(|code| current.contains(code));
    let Some(url) = settings.webhook_url else {
        return Ok(0);
    };
    let mut sent = 0;
    for alert in &snapshot.alerts {
        if notified.contains(&alert.code) {
            continue;
        }
        let payload = json!({
            "event": "monitor.alert",
            "alert": alert,
            "status": snapshot.status,
        });
        match state
            .http
            .post(&url)
            .timeout(std::time::Duration::from_secs(5))
            .json(&payload)
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => {
                crate::metrics::Metrics::inc(&state.metrics.webhooks_sent);
                notified.insert(alert.code.clone());
                sent += 1;
            }
            Ok(response) => {
                crate::metrics::Metrics::inc(&state.metrics.notify_failures);
                state.log(
                    "monitor",
                    format!(
                        "webhook returned {} for alert {}",
                        response.status(),
                        alert.code
                    ),
                    json!({ "alert": alert.code, "url": url }),
                );
            }
            Err(err) => {
                crate::metrics::Metrics::inc(&state.metrics.notify_failures);
                state.log(
                    "monitor",
                    format!("webhook failed for alert {}: {err}", alert.code),
                    json!({ "alert": alert.code, "url": url }),
                );
            }
        }
    }
    Ok(sent)
}
