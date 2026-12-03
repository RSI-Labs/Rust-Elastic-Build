mod common;

use common::TestServer;
use elastic_client::{AddOptions, ClientConfig, ElasticClient, MarkerStore};
use elastic_core::{BuildProfile, ClientMode, FetchMode};

#[tokio::test]
async fn high_level_client_uploads_builds_fetches_and_removes() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let source = common::make_package(
        root.path(),
        "client-e2e",
        "1.0.0",
        Some(common::BuildSpec::new(
            "mkdir -p target; printf 'client-opt=%s\\n' \"$ELASTIC_OPT_LEVEL\" > target/out.txt\n",
            &["target/out.txt"],
        )),
        &[],
    );
    let repo = tempfile::tempdir()?;
    let config = ClientConfig {
        server: server.base.clone(),
        client_id: "e2e-client".into(),
        repo_path: repo.path().to_path_buf(),
        mode: ClientMode::Native,
        callback_url: None,
        host_repo_path: None,
        cache_dir: Some(root.path().join("client-cache")),
        heartbeat_secs: 30,
    };
    let client = ElasticClient::new(config)?;
    client.register().await?;
    let options = AddOptions {
        profile: BuildProfile::Release,
        optimization: Some(2),
        target: Some(elastic_core::Target::local()),
        pin: false,
        fetch: FetchMode::Both,
        timeout_secs: 30,
    };
    let added = client
        .add("client-e2e", "1.0.0", Some(&source), &options)
        .await?;
    assert_eq!(added.dependency.state, "ready");
    assert_eq!(added.downloaded.len(), 2);

    let markers = MarkerStore::new(repo.path()).list()?;
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].name, "client-e2e");
    let source_id = added.dependency.source.as_ref().unwrap().id.clone();
    let binary_id = added.dependency.binary.as_ref().unwrap().id.clone();
    assert!(client.cache.has(&source_id));
    assert!(client.cache.has(&binary_id));
    let binary = client.cache.read(&binary_id)?;
    let destination = tempfile::tempdir()?;
    elastic_core::extract_tar_gz(&binary, destination.path())?;
    assert_eq!(
        std::fs::read_to_string(destination.path().join("target/out.txt"))?.trim(),
        "client-opt=2"
    );

    // Fetching again is served from the local cache.
    let fetched = client.fetch("client-e2e", "1.0.0", &options).await?;
    assert_eq!(fetched.dependency.binary.as_ref().unwrap().id, binary_id);

    let removed = client.remove("client-e2e", "1.0.0").await?;
    assert!(removed >= 2);
    assert!(MarkerStore::new(repo.path()).list()?.is_empty());
    assert!(client.list().await?.is_empty());
    assert_eq!(server.artifact(&binary_id).await?["state"], "trash");

    let destroyed = client.destroy().await?;
    assert_eq!(destroyed["client_id"], "e2e-client");
    Ok(())
}
