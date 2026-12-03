mod common;

use std::collections::BTreeMap;
use std::time::Duration;

use common::TestServer;
use elastic_core::{
    ActionStatus, BuildProfile, ClientMode, RuntimeSettings, SubmitActionRequest, Target,
};
use serde_json::{json, Value};

async fn store_cache_entry(
    server: &TestServer,
    unit: &str,
    namespace: &str,
    hash: &str,
    body: &[u8],
    rebuild_cost_ms: u64,
    client_id: Option<&str>,
) -> anyhow::Result<Value> {
    let mut url = format!(
        "{}/api/v1/cache/entries?unit={unit}&namespace={namespace}&hash={hash}&optimization=0&rebuild_cost_ms={rebuild_cost_ms}",
        server.base
    );
    if let Some(client_id) = client_id {
        url.push_str(&format!("&client_id={client_id}"));
    }
    let response = server.http.put(url).body(body.to_vec()).send().await?;
    anyhow::ensure!(
        response.status().is_success(),
        "store cache entry failed: {}",
        response.text().await.unwrap_or_default()
    );
    Ok(response.json().await?)
}

fn action_request(
    command: String,
    cwd: &std::path::Path,
    outputs: &[&str],
    variant: &str,
) -> SubmitActionRequest {
    SubmitActionRequest {
        client_id: None,
        command,
        cwd: Some(cwd.display().to_string()),
        env: BTreeMap::new(),
        inputs: vec![],
        outputs: outputs.iter().map(|value| value.to_string()).collect(),
        profile: Some(BuildProfile::Release),
        optimization: Some(2),
        target: Some(Target::local()),
        priority: Some(0),
        threads: Some(4),
        timeout_secs: Some(30),
        callback_url: None,
        module_checksum: None,
        artifact_variant: Some(variant.to_string()),
        rebuild_cost_ms: Some(100),
    }
}

#[tokio::test]
async fn cost_aware_gc_evicts_cheapest_trash_and_leases_protect() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let cheap = store_cache_entry(
        &server,
        "file",
        "cheap",
        &"1".repeat(64),
        &vec![b'c'; 800],
        10,
        None,
    )
    .await?;
    let medium = store_cache_entry(
        &server,
        "file",
        "medium",
        &"2".repeat(64),
        &vec![b'm'; 800],
        100_000,
        None,
    )
    .await?;
    let expensive = store_cache_entry(
        &server,
        "file",
        "expensive",
        &"3".repeat(64),
        &vec![b'e'; 800],
        1_000_000,
        None,
    )
    .await?;
    let cheap_id = cheap["id"].as_str().unwrap().to_string();
    let medium_id = medium["id"].as_str().unwrap().to_string();
    let expensive_id = expensive["id"].as_str().unwrap().to_string();

    server
        .patch_settings(json!({ "trash_limit_bytes": 1600 }))
        .await?;
    server.run_gc("cost-aware-eviction").await?;
    let cheap_get = server
        .http
        .get(format!("{}/api/v1/artifacts/{cheap_id}", server.base))
        .send()
        .await?;
    assert_eq!(
        cheap_get.status(),
        404,
        "cheapest artifact should be purged"
    );
    assert_eq!(server.artifact(&medium_id).await?["state"], "trash");
    assert_eq!(server.artifact(&expensive_id).await?["state"], "trash");
    let trash: Value = server.get_json("/api/v1/trash").await?;
    assert_eq!(trash["artifacts"].as_array().unwrap().len(), 2);

    // Leases are honored even for unreferenced artifacts.
    server
        .patch_settings(json!({ "trash_limit_bytes": 1_000_000 }))
        .await?;
    let leased = store_cache_entry(
        &server,
        "function",
        "leased-fn",
        &"4".repeat(64),
        b"leased",
        5_000,
        None,
    )
    .await?;
    let leased_id = leased["id"].as_str().unwrap().to_string();
    let lease: Value = server
        .http
        .post(format!("{}/api/v1/leases", server.base))
        .json(&json!({
            "artifact_id": leased_id,
            "owner": "test",
            "ttl_secs": 600
        }))
        .send()
        .await?
        .json()
        .await?;
    server.run_gc("leased").await?;
    assert_eq!(server.artifact(&leased_id).await?["state"], "live");

    let response = server
        .http
        .delete(format!(
            "{}/api/v1/leases/{}",
            server.base,
            lease["id"].as_str().unwrap()
        ))
        .send()
        .await?;
    assert!(response.status().is_success());
    server.run_gc("lease-released").await?;
    assert_eq!(server.artifact(&leased_id).await?["state"], "trash");
    Ok(())
}

#[tokio::test]
async fn fine_grained_cache_units_are_independent_shared_and_reference_aware() -> anyhow::Result<()>
{
    let server = TestServer::start().await;
    let repo_a = tempfile::tempdir()?;
    let repo_b = tempfile::tempdir()?;
    server
        .register("cache-a", ClientMode::Native, repo_a.path(), None)
        .await?;
    server
        .register("cache-b", ClientMode::Native, repo_b.path(), None)
        .await?;
    let units = [
        ("file", "src/main.rs", "a"),
        ("function", "fn:main", "b"),
        ("module_interface", "iface:main", "c"),
        ("generic_instance", "Vec<u32>", "d"),
        ("build_action", "cc main.o", "e"),
    ];
    let mut stored = Vec::new();
    for (index, (unit, namespace, body)) in units.iter().enumerate() {
        let hash = format!("{}{}", index, "f".repeat(63));
        let artifact = store_cache_entry(
            &server,
            unit,
            namespace,
            &hash,
            body.as_bytes(),
            (index as u64 + 1) * 100,
            Some("cache-a"),
        )
        .await?;
        stored.push((unit.to_string(), namespace.to_string(), hash, artifact));
    }
    for (unit, namespace, hash, artifact) in &stored {
        let response = server
            .http
            .post(format!("{}/api/v1/cache/lookup", server.base))
            .json(&json!({
                "unit": unit,
                "namespace": namespace,
                "hash": hash,
                "optimization": 0,
                "client_id": "cache-b"
            }))
            .send()
            .await?;
        assert!(response.status().is_success());
        let value: Value = response.json().await?;
        assert_eq!(value["artifact"]["id"], artifact["id"]);
    }

    // Same namespace/hash at a different granularity is a different entry.
    let response = server
        .http
        .post(format!("{}/api/v1/cache/lookup", server.base))
        .json(&json!({
            "unit": "function",
            "namespace": "src/main.rs",
            "hash": "0".repeat(64),
            "optimization": 0
        }))
        .send()
        .await?;
    assert_eq!(response.status(), 404);

    let first_id = stored[0].3["id"].as_str().unwrap().to_string();
    for (_, _, _, artifact) in &stored {
        let id = artifact["id"].as_str().unwrap().to_string();
        let response = server
            .http
            .delete(format!(
                "{}/api/v1/artifacts/{id}/refs/cache-a",
                server.base
            ))
            .send()
            .await?;
        assert!(response.status().is_success());
    }
    server.run_gc("cache-a-gone").await?;
    // cache-b still references every entry.
    assert_eq!(server.artifact(&first_id).await?["state"], "live");

    for (_, _, _, artifact) in &stored {
        let id = artifact["id"].as_str().unwrap().to_string();
        server
            .http
            .delete(format!(
                "{}/api/v1/artifacts/{id}/refs/cache-b",
                server.base
            ))
            .send()
            .await?;
    }
    server.run_gc("cache-b-gone").await?;
    assert_eq!(server.artifact(&first_id).await?["state"], "trash");

    let metrics = server.raw_get("/metrics").await?.text().await?;
    assert!(metrics.contains("elastic_cache_hits_total"));
    assert!(!metrics.contains("elastic_cache_hits_total 0"));
    Ok(())
}

#[tokio::test]
async fn identical_actions_are_deduplicated_into_one_build() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let work = tempfile::tempdir()?;
    let counter = work.path().join("action-count.txt");
    let request = action_request(
        format!(
            "printf x >> '{}'; mkdir -p out; echo result > out/result.txt; echo \"threads=$ELASTIC_THREADS\" > out/threads.txt",
            counter.display()
        ),
        work.path(),
        &["out/result.txt", "out/threads.txt"],
        "dedup-action",
    );
    let mut tasks = Vec::new();
    for _ in 0..12 {
        let api = server.api.clone();
        let request = request.clone();
        tasks.push(tokio::spawn(
            async move { api.submit_action(&request).await },
        ));
    }
    let mut ids = Vec::new();
    let mut deduplicated = 0;
    for task in tasks {
        let response = task.await??;
        ids.push(response.action.id);
        if response.deduplicated {
            deduplicated += 1;
        }
    }
    assert!(ids.windows(2).all(|pair| pair[0] == pair[1]));
    assert!(
        deduplicated >= 1,
        "at least one request must be deduplicated"
    );

    let action = elastic_client::client::wait_for_action(&server.api, &ids[0], 30).await?;
    assert_eq!(action.status, ActionStatus::Succeeded);
    assert_eq!(std::fs::read_to_string(&counter)?.lines().count(), 1);
    let artifact_id = action.result_artifact_id.clone().unwrap();
    let bytes = server.api.download_artifact(&artifact_id).await?;
    let (_temp, extracted) = common::extract_artifact(&bytes);
    assert_eq!(
        std::fs::read_to_string(extracted.join("out/result.txt"))?.trim(),
        "result"
    );
    assert_eq!(
        std::fs::read_to_string(extracted.join("out/threads.txt"))?.trim(),
        "threads=4"
    );
    let metrics = server.raw_get("/metrics").await?.text().await?;
    assert!(
        metrics.contains("elastic_actions_deduplicated_total 11")
            || metrics.contains("elastic_actions_deduplicated_total 12")
    );
    Ok(())
}

#[tokio::test]
async fn queue_honors_max_parallel_builds() -> anyhow::Result<()> {
    let mut settings = RuntimeSettings::default();
    settings.max_concurrent_actions = 1;
    let server = TestServer::start_with(settings).await;
    let work = tempfile::tempdir()?;
    let log = work.path().join("order.txt");
    let first = action_request(
        format!(
            "printf 'start-a\\n' >> '{}'; sleep 0.4; printf 'end-a\\n' >> '{}'; mkdir -p out; echo a > out/a.txt",
            log.display(),
            log.display()
        ),
        work.path(),
        &["out/a.txt"],
        "serial-a",
    );
    let second = action_request(
        format!(
            "printf 'start-b\\n' >> '{}'; sleep 0.4; printf 'end-b\\n' >> '{}'; mkdir -p out; echo b > out/b.txt",
            log.display(),
            log.display()
        ),
        work.path(),
        &["out/b.txt"],
        "serial-b",
    );
    let a = server.api.submit_action(&first).await?;
    let b = server.api.submit_action(&second).await?;
    elastic_client::client::wait_for_action(&server.api, &a.action.id, 30).await?;
    elastic_client::client::wait_for_action(&server.api, &b.action.id, 30).await?;
    let lines: Vec<String> = std::fs::read_to_string(&log)?
        .lines()
        .map(|line| line.to_string())
        .collect();
    assert_eq!(
        lines.len(),
        4,
        "each action writes a start/end pair: {lines:?}"
    );
    assert!(lines[0].starts_with("start-"));
    assert!(lines[1].starts_with("end-"));
    assert!(lines[2].starts_with("start-"));
    assert!(lines[3].starts_with("end-"));
    assert_eq!(lines[0][6..], lines[1][4..]);
    assert_eq!(lines[2][6..], lines[3][4..]);
    Ok(())
}

#[tokio::test]
async fn remote_worker_lease_upload_and_complete() -> anyhow::Result<()> {
    let server = TestServer::start_without_worker(RuntimeSettings::default()).await;
    let worker: Value = server
        .http
        .post(format!("{}/api/v1/workers", server.base))
        .json(&json!({ "worker_id": "worker-1", "max_concurrency": 2 }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(worker["worker_id"], "worker-1");

    let work = tempfile::tempdir()?;
    let request = action_request(
        "mkdir -p out; echo remote > out/remote.txt".to_string(),
        work.path(),
        &["out/remote.txt"],
        "remote-action",
    );
    let submitted = server.api.submit_action(&request).await?;
    assert_eq!(submitted.action.status, ActionStatus::Queued);

    let lease: Value = server
        .http
        .post(format!("{}/api/v1/workers/worker-1/lease", server.base))
        .json(&json!({}))
        .send()
        .await?
        .json()
        .await?;
    let leased_id = lease["action"]["id"].as_str().unwrap().to_string();
    assert_eq!(leased_id, submitted.action.id);
    assert_eq!(lease["action"]["status"], "running");

    server
        .http
        .post(format!("{}/api/v1/workers", server.base))
        .json(&json!({ "worker_id": "worker-2" }))
        .send()
        .await?;
    let mismatch = server
        .api
        .complete_worker_action(
            "worker-2",
            &leased_id,
            &elastic_core::ActionCompleteRequest {
                success: true,
                error: None,
            },
        )
        .await
        .expect_err("wrong worker must be rejected");
    assert_eq!(mismatch.code.as_deref(), Some("worker_mismatch"));

    let output = tempfile::tempdir()?;
    std::fs::create_dir_all(output.path().join("out"))?;
    std::fs::write(output.path().join("out/remote.txt"), "uploaded\n")?;
    let bundle =
        elastic_core::create_bundle_from_paths(output.path(), &["out/remote.txt".to_string()])?;
    server
        .api
        .upload_worker_artifact("worker-1", &leased_id, bundle)
        .await?;
    let completed = server
        .api
        .complete_worker_action(
            "worker-1",
            &leased_id,
            &elastic_core::ActionCompleteRequest {
                success: true,
                error: None,
            },
        )
        .await?;
    assert_eq!(completed.status, ActionStatus::Succeeded);
    let artifact_id = completed.result_artifact_id.unwrap();
    let bytes = server.api.download_artifact(&artifact_id).await?;
    let (_temp, extracted) = common::extract_artifact(&bytes);
    assert_eq!(
        std::fs::read_to_string(extracted.join("out/remote.txt"))?.trim(),
        "uploaded"
    );
    Ok(())
}

#[tokio::test]
async fn failed_actions_are_reported_and_not_reused() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let work = tempfile::tempdir()?;
    let request = action_request(
        "echo failure >&2; exit 7".to_string(),
        work.path(),
        &["out/missing.txt"],
        "failing-action",
    );
    let submitted = server.api.submit_action(&request).await?;
    let finished =
        elastic_client::client::wait_for_action(&server.api, &submitted.action.id, 30).await?;
    assert_eq!(finished.status, ActionStatus::Failed);
    assert!(finished.error.unwrap().contains("7"));
    let status: Value = server.get_json("/api/v1/status").await?;
    assert_eq!(status["actions_failed"], 1);

    // The same command can be retried; a failed action is not a cache hit.
    let retried = server.api.submit_action(&request).await?;
    assert!(!retried.deduplicated);
    assert_ne!(retried.action.id, submitted.action.id);
    Ok(())
}

#[tokio::test]
async fn logs_rotate_and_are_queryable() -> anyhow::Result<()> {
    let mut settings = RuntimeSettings::default();
    settings.log_limit_bytes = 512;
    settings.log_keep_files = 2;
    let server = TestServer::start_with(settings).await;
    let repo = tempfile::tempdir()?;
    for index in 0..40 {
        server
            .register(
                &format!("log-client-{index}"),
                ClientMode::Native,
                repo.path(),
                None,
            )
            .await?;
    }
    let log_directory = server.dir.path().join("data").join("logs");
    let rotated = log_directory.join("server.log.jsonl.1");
    assert!(
        rotated.exists(),
        "log file should rotate at the configured size"
    );
    let events: Value = server
        .get_json("/api/v1/events?kind=client&limit=100")
        .await?;
    assert!(events["events"].as_array().unwrap().len() >= 40);
    Ok(())
}

async fn start_listener() -> (String, tokio::sync::mpsc::Receiver<Value>) {
    let (tx, rx) = tokio::sync::mpsc::channel::<Value>(8);
    let app = axum::Router::new().route(
        "/hook",
        axum::routing::post(move |axum::Json(value): axum::Json<Value>| {
            let tx = tx.clone();
            async move {
                let _ = tx.send(value).await;
                axum::Json(json!({ "ok": true }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}/hook"), rx)
}

#[tokio::test]
async fn monitor_alerts_are_delivered_to_webhook_once() -> anyhow::Result<()> {
    let (url, mut receiver) = start_listener().await;
    let server = TestServer::start().await;
    server
        .patch_settings(json!({
            "webhook_url": url,
            "alert_cache_percent": 0
        }))
        .await?;
    let response = server
        .http
        .post(format!("{}/api/v1/monitor/check", server.base))
        .send()
        .await?;
    assert!(response.status().is_success());
    let payload = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await?
        .expect("webhook payload");
    assert_eq!(payload["event"], "monitor.alert");
    assert_eq!(payload["alert"]["code"], "cache_near_limit");

    // A repeated check must not spam the same alert.
    server
        .http
        .post(format!("{}/api/v1/monitor/check", server.base))
        .send()
        .await?;
    assert!(
        tokio::time::timeout(Duration::from_millis(700), receiver.recv())
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn action_completion_invokes_client_callback() -> anyhow::Result<()> {
    let (url, mut receiver) = start_listener().await;
    let server = TestServer::start().await;
    let repo = tempfile::tempdir()?;
    server
        .register(
            "callback-client",
            ClientMode::Native,
            repo.path(),
            Some(&url),
        )
        .await?;
    let work = tempfile::tempdir()?;
    let mut request = action_request(
        "mkdir -p out; echo callback > out/c.txt".to_string(),
        work.path(),
        &["out/c.txt"],
        "callback-action",
    );
    request.client_id = Some("callback-client".into());
    let submitted = server.api.submit_action(&request).await?;
    let finished =
        elastic_client::client::wait_for_action(&server.api, &submitted.action.id, 30).await?;
    assert_eq!(finished.status, ActionStatus::Succeeded);
    let payload = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await?
        .expect("callback payload");
    assert_eq!(payload["event"], "action.completed");
    assert_eq!(payload["action"]["id"], submitted.action.id);
    Ok(())
}

#[tokio::test]
async fn cancelled_actions_stay_cancelled_when_a_worker_reports_late() -> anyhow::Result<()> {
    let server = TestServer::start_without_worker(RuntimeSettings::default()).await;
    server
        .http
        .post(format!("{}/api/v1/workers", server.base))
        .json(&json!({ "worker_id": "cancel-worker" }))
        .send()
        .await?;
    let work = tempfile::tempdir()?;
    let request = action_request(
        "mkdir -p out; echo late > out/late.txt".to_string(),
        work.path(),
        &["out/late.txt"],
        "cancel-action",
    );
    let submitted = server.api.submit_action(&request).await?;
    let lease: Value = server
        .http
        .post(format!(
            "{}/api/v1/workers/cancel-worker/lease",
            server.base
        ))
        .json(&json!({}))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(lease["action"]["id"], submitted.action.id);
    let cancelled: Value = server
        .http
        .post(format!(
            "{}/api/v1/actions/{}/cancel",
            server.base, submitted.action.id
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(cancelled["status"], "cancelled");

    let late = server
        .api
        .complete_worker_action(
            "cancel-worker",
            &submitted.action.id,
            &elastic_core::ActionCompleteRequest {
                success: true,
                error: None,
            },
        )
        .await?;
    assert_eq!(late.status, ActionStatus::Cancelled);
    let current: Value = server
        .get_json(&format!("/api/v1/actions/{}", submitted.action.id))
        .await?;
    assert_eq!(current["status"], "cancelled");
    Ok(())
}

#[tokio::test]
async fn build_action_outputs_are_shared_and_reference_retained() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let repo_a = tempfile::tempdir()?;
    let repo_b = tempfile::tempdir()?;
    server
        .register("action-a", ClientMode::Native, repo_a.path(), None)
        .await?;
    server
        .register("action-b", ClientMode::Native, repo_b.path(), None)
        .await?;
    let work = tempfile::tempdir()?;
    let counter = work.path().join("cached-count.txt");
    let mut request = action_request(
        format!(
            "printf x >> '{}'; mkdir -p out; echo cached > out/out.txt",
            counter.display()
        ),
        work.path(),
        &["out/out.txt"],
        "shared-action-cache",
    );
    request.client_id = Some("action-a".into());
    let first = server.api.submit_action(&request).await?;
    let finished =
        elastic_client::client::wait_for_action(&server.api, &first.action.id, 30).await?;
    assert_eq!(finished.status, ActionStatus::Succeeded);
    let artifact_id = finished.result_artifact_id.clone().unwrap();
    server.run_gc("action-a-ref").await?;
    assert_eq!(server.artifact(&artifact_id).await?["state"], "live");

    request.client_id = Some("action-b".into());
    let second = server.api.submit_action(&request).await?;
    assert!(second.deduplicated);
    assert_eq!(second.action.id, first.action.id);
    assert_eq!(std::fs::read_to_string(&counter)?.lines().count(), 1);

    for client_id in ["action-a", "action-b"] {
        server
            .http
            .delete(format!(
                "{}/api/v1/artifacts/{artifact_id}/refs/{client_id}",
                server.base
            ))
            .send()
            .await?;
    }
    server.run_gc("action-refs-gone").await?;
    assert_eq!(server.artifact(&artifact_id).await?["state"], "trash");
    Ok(())
}
