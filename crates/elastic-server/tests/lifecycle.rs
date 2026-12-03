mod common;

use std::time::Duration;

use common::{make_package, BuildSpec, TestServer};
use elastic_client::MarkerStore;
use elastic_core::{
    BuildProfile, ClientMode, DependencyMarker, FetchMode, RuntimeSettings, Target,
};
use serde_json::{json, Value};

fn simple_package(root: &std::path::Path, name: &str) -> std::path::PathBuf {
    make_package(
        root,
        name,
        "1.0.0",
        Some(BuildSpec::new(
            "mkdir -p target\necho built > target/out.txt\n",
            &["target/out.txt"],
        )),
        &[],
    )
}

#[tokio::test]
async fn reference_counting_trash_restore_and_purge() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let source = simple_package(root.path(), "refcount");
    server.publish("refcount", "1.0.0", &source).await?;
    let repo_a = tempfile::tempdir()?;
    let repo_b = tempfile::tempdir()?;
    server
        .register("ref-a", ClientMode::Native, repo_a.path(), None)
        .await?;
    server
        .register("ref-b", ClientMode::Native, repo_b.path(), None)
        .await?;
    let a = server
        .add_and_wait(
            "ref-a",
            "refcount",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            false,
        )
        .await?;
    let b = server
        .add_and_wait(
            "ref-b",
            "refcount",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            false,
        )
        .await?;
    let binary_id = a.dependency.binary.as_ref().unwrap().id.clone();
    assert_eq!(
        binary_id,
        b.dependency.binary.as_ref().unwrap().id,
        "both clients share one binary"
    );

    server
        .api
        .remove_dependency("ref-a", "refcount", "1.0.0")
        .await?;
    let artifact = server.artifact(&binary_id).await?;
    assert_eq!(artifact["state"], "live");
    let b_deps = server.api.list_dependencies("ref-b").await?;
    assert_eq!(b_deps.len(), 1);

    server
        .api
        .remove_dependency("ref-b", "refcount", "1.0.0")
        .await?;
    let artifact = server.artifact(&binary_id).await?;
    assert_eq!(artifact["state"], "trash");
    let trash: serde_json::Value = server.get_json("/api/v1/trash").await?;
    assert!(trash["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|artifact| artifact["id"] == binary_id));

    let response = server
        .http
        .post(format!("{}/api/v1/trash/{binary_id}/restore", server.base))
        .send()
        .await?;
    assert!(response.status().is_success());
    let restored = server.artifact(&binary_id).await?;
    assert_eq!(restored["state"], "live");
    assert!(server.api.download_artifact(&binary_id).await.is_ok());

    // It is unreferenced again, so the next collection puts it back in the trash.
    server.run_gc("trash-again").await?;
    assert_eq!(server.artifact(&binary_id).await?["state"], "trash");
    let response = server
        .http
        .delete(format!("{}/api/v1/trash/{binary_id}", server.base))
        .send()
        .await?;
    assert!(response.status().is_success());
    let missing = server
        .http
        .get(format!("{}/api/v1/artifacts/{binary_id}", server.base))
        .send()
        .await?;
    assert_eq!(missing.status(), 404);
    Ok(())
}

#[tokio::test]
async fn disabled_trash_deletes_unreferenced_artifacts_immediately() -> anyhow::Result<()> {
    let mut settings = RuntimeSettings::default();
    settings.trash_enabled = false;
    let server = TestServer::start_with(settings).await;
    let root = tempfile::tempdir()?;
    let source = simple_package(root.path(), "notrash");
    server.publish("notrash", "1.0.0", &source).await?;
    let repo = tempfile::tempdir()?;
    server
        .register("notrash-client", ClientMode::Native, repo.path(), None)
        .await?;
    let response = server
        .add_and_wait(
            "notrash-client",
            "notrash",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            false,
        )
        .await?;
    let binary_id = response.dependency.binary.as_ref().unwrap().id.clone();
    server
        .api
        .remove_dependency("notrash-client", "notrash", "1.0.0")
        .await?;
    let response = server
        .http
        .get(format!("{}/api/v1/artifacts/{binary_id}", server.base))
        .send()
        .await?;
    assert_eq!(response.status(), 404);
    let trash: serde_json::Value = server.get_json("/api/v1/trash").await?;
    assert!(trash["artifacts"].as_array().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn pins_protect_from_gc_and_are_released_with_the_last_client() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let source = simple_package(root.path(), "pinned");
    server.publish("pinned", "1.0.0", &source).await?;
    let repo_a = tempfile::tempdir()?;
    let repo_b = tempfile::tempdir()?;
    server
        .register("pin-a", ClientMode::Native, repo_a.path(), None)
        .await?;
    server
        .register("pin-b", ClientMode::Native, repo_b.path(), None)
        .await?;
    let a = server
        .add_and_wait(
            "pin-a",
            "pinned",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            true,
        )
        .await?;
    let b = server
        .add_and_wait(
            "pin-b",
            "pinned",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            true,
        )
        .await?;
    let binary_id = a.dependency.binary.as_ref().unwrap().id.clone();
    assert_eq!(binary_id, b.dependency.binary.as_ref().unwrap().id);

    server
        .api
        .remove_dependency("pin-a", "pinned", "1.0.0")
        .await?;
    server
        .api
        .remove_dependency("pin-b", "pinned", "1.0.0")
        .await?;
    server.run_gc("pin-protection").await?;
    assert_eq!(server.artifact(&binary_id).await?["state"], "live");

    let detail: serde_json::Value = server
        .get_json(&format!("/api/v1/artifacts/{binary_id}/detail"))
        .await?;
    assert_eq!(detail["pins"].as_array().unwrap().len(), 2);

    server.api.destroy_client("pin-a").await?;
    server.run_gc("pin-a-destroyed").await?;
    assert_eq!(server.artifact(&binary_id).await?["state"], "live");
    let detail: serde_json::Value = server
        .get_json(&format!("/api/v1/artifacts/{binary_id}/detail"))
        .await?;
    assert_eq!(detail["pins"].as_array().unwrap().len(), 1);
    assert_eq!(detail["pins"][0]["client_id"], "pin-b");

    server.api.destroy_client("pin-b").await?;
    server.run_gc("pin-b-destroyed").await?;
    assert_eq!(server.artifact(&binary_id).await?["state"], "trash");
    Ok(())
}

#[tokio::test]
async fn disabling_pins_lets_gc_collect_pinned_artifacts() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let source = simple_package(root.path(), "pin-toggle");
    server.publish("pin-toggle", "1.0.0", &source).await?;
    let repo = tempfile::tempdir()?;
    server
        .register("toggle-client", ClientMode::Native, repo.path(), None)
        .await?;
    let response = server
        .add_and_wait(
            "toggle-client",
            "pin-toggle",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            true,
        )
        .await?;
    let binary_id = response.dependency.binary.as_ref().unwrap().id.clone();
    server
        .api
        .remove_dependency("toggle-client", "pin-toggle", "1.0.0")
        .await?;
    server.run_gc("still-pinned").await?;
    assert_eq!(server.artifact(&binary_id).await?["state"], "live");

    server
        .patch_settings(json!({ "pin_enabled": false }))
        .await?;
    server.run_gc("pins-disabled").await?;
    assert_eq!(server.artifact(&binary_id).await?["state"], "trash");
    Ok(())
}

#[tokio::test]
async fn remote_client_timeout_detaches_references_and_trashes_artifacts() -> anyhow::Result<()> {
    let mut settings = RuntimeSettings::default();
    settings.client_timeout_secs = 1;
    let server = TestServer::start_with(settings).await;
    let root = tempfile::tempdir()?;
    let counter = root.path().join("remote-builds.txt");
    let script = format!(
        "echo build >> '{}'\nmkdir -p target\necho remote > target/out.txt\n",
        counter.display()
    );
    let source = make_package(
        root.path(),
        "remote-timeout",
        "1.0.0",
        Some(BuildSpec::new(script, &["target/out.txt"])),
        &[],
    );
    server.publish("remote-timeout", "1.0.0", &source).await?;
    let repo = tempfile::tempdir()?;
    server
        .register(
            "remote-timeout-client",
            ClientMode::Remote,
            repo.path(),
            Some("http://127.0.0.1:9"),
        )
        .await?;
    let response = server
        .add_and_wait(
            "remote-timeout-client",
            "remote-timeout",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            false,
        )
        .await?;
    let binary_id = response.dependency.binary.as_ref().unwrap().id.clone();
    assert_eq!(server.artifact(&binary_id).await?["state"], "live");

    tokio::time::sleep(Duration::from_millis(2_300)).await;
    let client: serde_json::Value = server
        .get_json("/api/v1/clients/remote-timeout-client")
        .await?;
    assert_eq!(client["client"]["status"], "offline");
    assert!(client["refs"].as_array().unwrap().is_empty());
    let dependencies = server
        .api
        .list_dependencies("remote-timeout-client")
        .await?;
    assert!(dependencies.is_empty());
    let artifact = server.artifact(&binary_id).await?;
    assert_eq!(artifact["state"], "trash");
    let trash: serde_json::Value = server.get_json("/api/v1/trash").await?;
    assert!(!trash["artifacts"].as_array().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn local_repository_scan_reconciles_markers_and_restores_artifacts() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let source = simple_package(root.path(), "scan-pkg");
    server.publish("scan-pkg", "1.0.0", &source).await?;
    let repo = tempfile::tempdir()?;
    server
        .register("scan-client", ClientMode::Native, repo.path(), None)
        .await?;
    let response = server
        .add_and_wait(
            "scan-client",
            "scan-pkg",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            false,
        )
        .await?;
    let source_artifact = response.dependency.source.as_ref().unwrap().clone();
    let binary_artifact = response.dependency.binary.as_ref().unwrap().clone();
    let marker = DependencyMarker {
        name: "scan-pkg".into(),
        version: "1.0.0".into(),
        module_checksum: response.dependency.module_checksum.clone(),
        profile: BuildProfile::Release,
        optimization: 2,
        target: Target::local(),
        source_artifact_id: Some(source_artifact.id.clone()),
        binary_artifact_id: Some(binary_artifact.id.clone()),
        updated_at: elastic_core::now_ms(),
    };
    MarkerStore::new(repo.path()).write(&marker)?;

    server
        .api
        .remove_dependency("scan-client", "scan-pkg", "1.0.0")
        .await?;
    assert_eq!(
        server.artifact(&binary_artifact.id).await?["state"],
        "trash"
    );

    let scan = server.api.scan("scan-client").await?;
    assert_eq!(scan.present, 1);
    assert!(scan.added >= 2);
    assert_eq!(server.artifact(&binary_artifact.id).await?["state"], "live");
    assert_eq!(server.artifact(&source_artifact.id).await?["state"], "live");
    assert_eq!(server.api.list_dependencies("scan-client").await?.len(), 1);

    MarkerStore::new(repo.path()).remove("scan-pkg", "1.0.0")?;
    let scan = server.api.scan("scan-client").await?;
    assert_eq!(scan.present, 0);
    assert!(scan.removed >= 2);
    assert!(server
        .api
        .list_dependencies("scan-client")
        .await?
        .is_empty());
    assert_eq!(
        server.artifact(&binary_artifact.id).await?["state"],
        "trash"
    );
    Ok(())
}

#[tokio::test]
async fn deleting_a_client_removes_refs_pins_and_leases() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let source = simple_package(root.path(), "destroy");
    server.publish("destroy", "1.0.0", &source).await?;
    let repo = tempfile::tempdir()?;
    server
        .register("destroy-client", ClientMode::Native, repo.path(), None)
        .await?;
    let response = server
        .add_and_wait(
            "destroy-client",
            "destroy",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            true,
        )
        .await?;
    let binary_id = response.dependency.binary.as_ref().unwrap().id.clone();
    let lease = server
        .http
        .post(format!("{}/api/v1/leases", server.base))
        .json(&json!({
            "artifact_id": binary_id,
            "owner": "destroy-client",
            "ttl_secs": 600
        }))
        .send()
        .await?
        .json::<serde_json::Value>()
        .await?;
    assert!(lease["id"].is_string());

    let deleted = server.api.destroy_client("destroy-client").await?;
    assert!(deleted["removed_pins"].as_u64().unwrap() >= 1);
    assert!(deleted["detached_refs"].as_u64().unwrap() >= 2);
    let detail: serde_json::Value = server
        .get_json(&format!("/api/v1/artifacts/{binary_id}/detail"))
        .await?;
    assert!(detail["refs"].as_array().unwrap().is_empty());
    assert!(detail["pins"].as_array().unwrap().is_empty());
    assert!(detail["leases"].as_array().unwrap().is_empty());
    let error = server
        .add(
            "destroy-client",
            "destroy",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            false,
            FetchMode::Both,
        )
        .await
        .expect_err("destroyed client cannot add dependencies");
    assert_eq!(error.code.as_deref(), Some("client_destroyed"));
    Ok(())
}

#[tokio::test]
async fn prebuilt_binaries_and_download_policies() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let source = make_package(
        root.path(),
        "prebuilt",
        "1.0.0",
        Some(BuildSpec::new("exit 9\n", &["target/out.txt"])),
        &[],
    );
    server.publish("prebuilt", "1.0.0", &source).await?;
    let local = Target::local();
    let output = tempfile::tempdir()?;
    std::fs::create_dir_all(output.path().join("target"))?;
    std::fs::write(output.path().join("target/out.txt"), "PREBUILT\n")?;
    let bundle =
        elastic_core::create_bundle_from_paths(output.path(), &["target/out.txt".to_string()])?;
    let response = server
        .http
        .put(format!(
            "{}/api/v1/packages/prebuilt/1.0.0/binaries?optimization=2&os={}&arch={}&compiler_version={}",
            server.base, local.os, local.arch, local.compiler_version
        ))
        .body(bundle)
        .send()
        .await?;
    assert!(
        response.status().is_success(),
        "upload failed: {}",
        response.text().await.unwrap_or_default()
    );

    let repo = tempfile::tempdir()?;
    server
        .register("prebuilt-client", ClientMode::Native, repo.path(), None)
        .await?;
    let response = server
        .add(
            "prebuilt-client",
            "prebuilt",
            "1.0.0",
            Some(2),
            None,
            false,
            FetchMode::Both,
        )
        .await?;
    assert_eq!(response.dependency.state, "ready");
    assert!(response.actions.is_empty());
    let binary = response.dependency.binary.as_ref().unwrap();
    let bytes = server.api.download_artifact(&binary.id).await?;
    let (_temp, extracted) = common::extract_artifact(&bytes);
    assert_eq!(
        std::fs::read_to_string(extracted.join("target/out.txt"))?.trim(),
        "PREBUILT"
    );

    server
        .patch_settings(json!({ "download_policy": "source_only" }))
        .await?;
    let source2 = simple_package(root.path(), "policy-source");
    server.publish("policy-source", "1.0.0", &source2).await?;
    let error = server
        .add(
            "prebuilt-client",
            "policy-source",
            "1.0.0",
            Some(2),
            None,
            false,
            FetchMode::Both,
        )
        .await
        .expect_err("source-only policy");
    assert_eq!(error.code.as_deref(), Some("binary_disabled"));

    server
        .patch_settings(json!({ "download_policy": "local_platform" }))
        .await?;
    let source3 = simple_package(root.path(), "policy-local");
    server.publish("policy-local", "1.0.0", &source3).await?;
    let error = server
        .add(
            "prebuilt-client",
            "policy-local",
            "1.0.0",
            Some(2),
            Some(Target::new("linux", "x86_64", "latest")),
            false,
            FetchMode::Both,
        )
        .await
        .expect_err("foreign platform");
    assert_eq!(error.code.as_deref(), Some("binary_unavailable"));

    let response = server
        .add_and_wait(
            "prebuilt-client",
            "policy-local",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            false,
        )
        .await?;
    assert_eq!(response.dependency.state, "ready");
    Ok(())
}

#[tokio::test]
async fn trashed_binary_is_reused_without_recompiling() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let counter = root.path().join("reuse-count.txt");
    let source = make_package(
        root.path(),
        "reuse",
        "1.0.0",
        Some(BuildSpec::new(
            format!(
                "echo build >> '{}'\nmkdir -p target\necho reuse > target/out.txt\n",
                counter.display()
            ),
            &["target/out.txt"],
        )),
        &[],
    );
    server.publish("reuse", "1.0.0", &source).await?;
    let repo = tempfile::tempdir()?;
    server
        .register("reuse-client", ClientMode::Native, repo.path(), None)
        .await?;
    let first = server
        .add_and_wait(
            "reuse-client",
            "reuse",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            false,
        )
        .await?;
    let binary_id = first.dependency.binary.as_ref().unwrap().id.clone();
    server
        .api
        .remove_dependency("reuse-client", "reuse", "1.0.0")
        .await?;
    assert_eq!(server.artifact(&binary_id).await?["state"], "trash");

    let second = server
        .add_and_wait(
            "reuse-client",
            "reuse",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            false,
        )
        .await?;
    assert_eq!(second.dependency.state, "ready");
    assert_eq!(second.dependency.binary.as_ref().unwrap().id, binary_id);
    assert_eq!(server.artifact(&binary_id).await?["state"], "live");
    assert_eq!(std::fs::read_to_string(&counter)?.lines().count(), 1);
    Ok(())
}

#[tokio::test]
async fn artifact_locations_form_a_reverse_map_and_control_gc() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let source = simple_package(root.path(), "locations");
    server.publish("locations", "1.0.0", &source).await?;
    let repo = tempfile::tempdir()?;
    server
        .register("location-client", ClientMode::Native, repo.path(), None)
        .await?;
    let response = server
        .add_and_wait(
            "location-client",
            "locations",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            false,
        )
        .await?;
    let binary_id = response.dependency.binary.as_ref().unwrap().id.clone();
    let first = repo.path().join("cache-one.bin");
    let second = repo.path().join("cache-two.bin");
    std::fs::write(&first, b"one")?;
    std::fs::write(&second, b"two")?;
    let checksum_one = elastic_core::compute_file_checksum(&first)?;
    let checksum_two = elastic_core::compute_file_checksum(&second)?;
    let response = server
        .http
        .put(format!(
            "{}/api/v1/artifacts/{binary_id}/locations",
            server.base
        ))
        .json(&json!({
            "client_id": "location-client",
            "locations": [
                { "path": first.display().to_string(), "checksum": checksum_one },
                { "path": second.display().to_string(), "checksum": checksum_two }
            ]
        }))
        .send()
        .await?;
    assert!(response.status().is_success());
    let locations: Value = server
        .get_json(&format!("/api/v1/artifacts/{binary_id}/locations"))
        .await?;
    assert_eq!(locations["locations"].as_array().unwrap().len(), 2);

    server
        .api
        .remove_dependency("location-client", "locations", "1.0.0")
        .await?;
    server.run_gc("location-retains").await?;
    assert_eq!(server.artifact(&binary_id).await?["state"], "live");
    let detail: Value = server
        .get_json(&format!("/api/v1/artifacts/{binary_id}/detail"))
        .await?;
    assert_eq!(detail["locations"].as_array().unwrap().len(), 2);
    assert_eq!(detail["deletable"], false);

    std::fs::remove_file(&first)?;
    let validation: Value = server
        .http
        .post(format!(
            "{}/api/v1/artifacts/{binary_id}/locations/validate",
            server.base
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(validation["valid"], 1);
    assert_eq!(validation["invalid"], 1);
    server.run_gc("one-location-left").await?;
    assert_eq!(server.artifact(&binary_id).await?["state"], "live");

    // Updating the last file invalidates its checksum, so the old binary cache
    // becomes collectable.
    std::fs::write(&second, b"changed")?;
    let validation: Value = server
        .http
        .post(format!(
            "{}/api/v1/artifacts/{binary_id}/locations/validate",
            server.base
        ))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(validation["valid"], 0);
    assert_eq!(validation["invalid"], 2);
    server.run_gc("all-locations-changed").await?;
    assert_eq!(server.artifact(&binary_id).await?["state"], "trash");
    Ok(())
}

#[tokio::test]
async fn destroying_a_client_removes_its_locations() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let source = simple_package(root.path(), "location-owner");
    server.publish("location-owner", "1.0.0", &source).await?;
    let repo = tempfile::tempdir()?;
    server
        .register("owner-client", ClientMode::Native, repo.path(), None)
        .await?;
    let response = server
        .add_and_wait(
            "owner-client",
            "location-owner",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            false,
        )
        .await?;
    let binary_id = response.dependency.binary.as_ref().unwrap().id.clone();
    let file = repo.path().join("owner-copy.bin");
    std::fs::write(&file, b"copy")?;
    server
        .http
        .put(format!(
            "{}/api/v1/artifacts/{binary_id}/locations",
            server.base
        ))
        .json(&json!({
            "client_id": "owner-client",
            "locations": [{ "path": file.display().to_string() }]
        }))
        .send()
        .await?;
    server.api.destroy_client("owner-client").await?;
    let locations: Value = server
        .get_json(&format!("/api/v1/artifacts/{binary_id}/locations"))
        .await?;
    assert!(locations["locations"].as_array().unwrap().is_empty());
    server.run_gc("owner-destroyed").await?;
    assert_eq!(server.artifact(&binary_id).await?["state"], "trash");
    Ok(())
}

#[tokio::test]
async fn docker_client_scans_the_host_repository_path() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let source = simple_package(root.path(), "docker-scan");
    server.publish("docker-scan", "1.0.0", &source).await?;
    let repo = tempfile::tempdir()?;
    let response = server
        .http
        .post(format!("{}/api/v1/clients", server.base))
        .json(&json!({
            "client_id": "docker-agent",
            "repo_path": "/inside/container/repo",
            "host_repo_path": repo.path(),
            "mode": "docker"
        }))
        .send()
        .await?;
    assert!(response.status().is_success());
    let dependency = server
        .add_and_wait(
            "docker-agent",
            "docker-scan",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            false,
        )
        .await?;
    let source_id = dependency.dependency.source.as_ref().unwrap().id.clone();
    let binary_id = dependency.dependency.binary.as_ref().unwrap().id.clone();
    let marker = DependencyMarker {
        name: "docker-scan".into(),
        version: "1.0.0".into(),
        module_checksum: dependency.dependency.module_checksum.clone(),
        profile: BuildProfile::Release,
        optimization: 2,
        target: Target::local(),
        source_artifact_id: Some(source_id.clone()),
        binary_artifact_id: Some(binary_id.clone()),
        updated_at: elastic_core::now_ms(),
    };
    MarkerStore::new(repo.path()).write(&marker)?;
    server
        .api
        .remove_dependency("docker-agent", "docker-scan", "1.0.0")
        .await?;
    assert_eq!(server.artifact(&binary_id).await?["state"], "trash");

    let scan = server.api.scan("docker-agent").await?;
    assert_eq!(scan.present, 1, "the host repository path must be scanned");
    assert!(scan.added >= 2);
    assert_eq!(server.artifact(&binary_id).await?["state"], "live");
    assert_eq!(server.artifact(&source_id).await?["state"], "live");
    Ok(())
}

#[tokio::test]
async fn trash_entries_expire_by_age() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    server
        .patch_settings(json!({
            "trash_retention_secs": 1,
            "trash_limit_bytes": 1000000
        }))
        .await?;
    let root = tempfile::tempdir()?;
    let source = simple_package(root.path(), "expiring-trash");
    server.publish("expiring-trash", "1.0.0", &source).await?;
    let repo = tempfile::tempdir()?;
    server
        .register("expiring-client", ClientMode::Native, repo.path(), None)
        .await?;
    let response = server
        .add_and_wait(
            "expiring-client",
            "expiring-trash",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            false,
        )
        .await?;
    let binary_id = response.dependency.binary.as_ref().unwrap().id.clone();
    server
        .api
        .remove_dependency("expiring-client", "expiring-trash", "1.0.0")
        .await?;
    assert_eq!(server.artifact(&binary_id).await?["state"], "trash");

    tokio::time::sleep(Duration::from_millis(1_200)).await;
    server.run_gc("expire-trash").await?;
    let response = server
        .http
        .get(format!("{}/api/v1/artifacts/{binary_id}", server.base))
        .send()
        .await?;
    assert_eq!(response.status(), 404);
    Ok(())
}

#[tokio::test]
async fn remote_timeout_keeps_pins_but_destroy_releases_them() -> anyhow::Result<()> {
    let mut settings = RuntimeSettings::default();
    settings.client_timeout_secs = 1;
    let server = TestServer::start_with(settings).await;
    let root = tempfile::tempdir()?;
    let source = simple_package(root.path(), "offline-pin");
    server.publish("offline-pin", "1.0.0", &source).await?;
    let repo = tempfile::tempdir()?;
    server
        .register(
            "offline-pin-client",
            ClientMode::Remote,
            repo.path(),
            Some("http://127.0.0.1:9"),
        )
        .await?;
    let response = server
        .add_and_wait(
            "offline-pin-client",
            "offline-pin",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            true,
        )
        .await?;
    let binary_id = response.dependency.binary.as_ref().unwrap().id.clone();
    assert!(response.dependency.pinned);

    tokio::time::sleep(Duration::from_millis(2_300)).await;
    let client: Value = server
        .get_json("/api/v1/clients/offline-pin-client")
        .await?;
    assert_eq!(client["client"]["status"], "offline");
    assert!(client["refs"].as_array().unwrap().is_empty());
    assert_eq!(
        client["pins"].as_array().unwrap().len(),
        2,
        "pinned source and binary must survive an unreachable client"
    );
    assert_eq!(server.artifact(&binary_id).await?["state"], "live");

    server.api.destroy_client("offline-pin-client").await?;
    assert_eq!(server.artifact(&binary_id).await?["state"], "trash");
    Ok(())
}
