mod common;

use std::time::Duration;

use common::TestServer;
use elastic_client::{ClientConfig, MarkerStore};
use elastic_core::{BuildProfile, ClientMode, DependencyMarker, SubmitActionRequest, Target};

#[tokio::test]
async fn remote_daemon_serves_scan_endpoint_to_server() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let repo = tempfile::tempdir()?;
    let (client, daemon) = start_remote_daemon(&server, repo.path()).await?;

    let root = tempfile::tempdir()?;
    let source = common::make_package(
        root.path(),
        "remote-scan",
        "1.0.0",
        Some(common::BuildSpec::new(
            "mkdir -p target; echo remote-scan > target/out.txt\n",
            &["target/out.txt"],
        )),
        &[],
    );
    server.publish("remote-scan", "1.0.0", &source).await?;
    let response = server
        .add_and_wait(
            "remote-daemon",
            "remote-scan",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            false,
        )
        .await?;
    let source_artifact = response.dependency.source.as_ref().unwrap().id.clone();
    let binary_artifact = response.dependency.binary.as_ref().unwrap().id.clone();
    let marker = DependencyMarker {
        name: "remote-scan".into(),
        version: "1.0.0".into(),
        module_checksum: response.dependency.module_checksum.clone(),
        profile: BuildProfile::Release,
        optimization: 2,
        target: Target::local(),
        source_artifact_id: Some(source_artifact.clone()),
        binary_artifact_id: Some(binary_artifact.clone()),
        updated_at: elastic_core::now_ms(),
    };
    MarkerStore::new(repo.path()).write(&marker)?;

    server
        .api
        .remove_dependency("remote-daemon", "remote-scan", "1.0.0")
        .await?;
    assert_eq!(server.artifact(&binary_artifact).await?["state"], "trash");

    let scan = client.scan().await?;
    assert_eq!(scan.present, 1);
    assert!(scan.added >= 2);
    assert_eq!(server.artifact(&binary_artifact).await?["state"], "live");
    assert_eq!(server.artifact(&source_artifact).await?["state"], "live");

    MarkerStore::new(repo.path()).remove("remote-scan", "1.0.0")?;
    let scan = client.scan().await?;
    assert_eq!(scan.present, 0);
    assert!(scan.removed >= 2);
    assert_eq!(server.artifact(&binary_artifact).await?["state"], "trash");

    // Action completion callbacks are posted to the daemon base URL.
    let work = tempfile::tempdir()?;
    let submitted = client
        .api
        .submit_action(&SubmitActionRequest {
            client_id: Some("remote-daemon".into()),
            command: "mkdir -p out; echo callback > out/cb.txt".into(),
            cwd: Some(work.path().display().to_string()),
            env: Default::default(),
            inputs: vec![],
            outputs: vec!["out/cb.txt".into()],
            profile: Some(BuildProfile::Release),
            optimization: Some(2),
            target: Some(Target::local()),
            priority: Some(0),
            threads: Some(2),
            timeout_secs: Some(30),
            callback_url: None,
            module_checksum: None,
            artifact_variant: Some("remote-daemon-callback".into()),
            rebuild_cost_ms: Some(10),
        })
        .await?;
    elastic_client::client::wait_for_action(&client.api, &submitted.action.id, 30).await?;
    let callback_log = repo.path().join(".elastic/callbacks.jsonl");
    for _ in 0..100 {
        if callback_log.exists()
            && std::fs::read_to_string(&callback_log)?.contains(&submitted.action.id)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let log = std::fs::read_to_string(&callback_log)?;
    assert!(log.contains(&submitted.action.id));
    assert!(log.contains("action.completed"));

    daemon.abort();
    Ok(())
}

async fn start_remote_daemon(
    server: &TestServer,
    repo: &std::path::Path,
) -> anyhow::Result<(elastic_client::ElasticClient, tokio::task::JoinHandle<()>)> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let callback_url = format!("http://127.0.0.1:{port}");
    let config = ClientConfig {
        server: server.base.clone(),
        client_id: "remote-daemon".into(),
        repo_path: repo.to_path_buf(),
        mode: ClientMode::Remote,
        callback_url: Some(callback_url.clone()),
        host_repo_path: None,
        cache_dir: Some(repo.join(".elastic/cache")),
        heartbeat_secs: 1,
    };
    let client = elastic_client::ElasticClient::new(config.clone())?;
    client.register().await?;
    let daemon = tokio::spawn(async move {
        let _ = elastic_client::daemon::run_daemon(config, port).await;
    });
    let http = reqwest::Client::new();
    for _ in 0..100 {
        if http
            .get(format!("{callback_url}/health"))
            .timeout(Duration::from_millis(200))
            .send()
            .await
            .map(|response| response.status().is_success())
            .unwrap_or(false)
        {
            return Ok((client, daemon));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    daemon.abort();
    anyhow::bail!("remote daemon did not start");
}
