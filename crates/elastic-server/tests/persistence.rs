use elastic_client::ApiClient;
use elastic_core::{ClientMode, RegisterClientRequest, RuntimeSettings};
use elastic_server::Config;
use serde_json::json;

#[tokio::test]
async fn clients_packages_and_settings_survive_restart() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut settings = RuntimeSettings::default();
    settings.gc_interval_secs = 0;
    settings.monitor_interval_secs = 0;
    let mut config = Config::default();
    config.bind = "127.0.0.1".into();
    config.port = 0;
    config.data_dir = temp.path().join("data");
    config.settings = settings.clone();
    config.worker_poll_ms = 20;

    let server = elastic_server::start(config.clone()).await?;
    let base = server.url();
    let api = ApiClient::new(&base);
    let repo = tempfile::tempdir()?;
    api.register(&RegisterClientRequest {
        client_id: "persistent-client".into(),
        repo_path: repo.path().display().to_string(),
        mode: ClientMode::Native,
        callback_url: None,
        host_repo_path: None,
        os: None,
        arch: None,
        compiler_version: None,
        max_threads: None,
    })
    .await?;
    let source = tempfile::tempdir()?;
    std::fs::write(source.path().join("main.c"), "int persistent = 1;\n")?;
    let archive = elastic_core::create_tar_gz_from_dir(source.path())?;
    let package = api.publish_package("persistent", "1.0.0", archive).await?;

    let response = reqwest::Client::new()
        .patch(format!("{base}/api/v1/settings"))
        .json(&json!({ "cache_limit_bytes": 123456, "default_optimization": 3 }))
        .send()
        .await?;
    assert!(response.status().is_success());
    server.shutdown().await;

    // Restart against the same data directory.
    let server = elastic_server::start(config).await?;
    let client = server
        .state
        .db
        .get_client("persistent-client")?
        .expect("client persisted");
    assert_eq!(client.mode, ClientMode::Native);
    let stored = server
        .state
        .db
        .get_package("persistent", "1.0.0")?
        .expect("package persisted");
    assert_eq!(stored.module_checksum, package.module_checksum);
    assert_eq!(server.state.settings_snapshot().cache_limit_bytes, 123456);
    assert_eq!(server.state.settings_snapshot().default_optimization, 3);
    let api = ApiClient::new(server.url());
    let monitor = api.monitor().await?;
    assert_eq!(monitor.status.packages, 1);
    assert_eq!(monitor.status.clients_total, 1);
    Ok(())
}
