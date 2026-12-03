mod common;

use std::collections::BTreeMap;
use std::time::Duration;

use common::TestServer;
use elastic_core::{
    AddDependencyRequest, BuildProfile, ClientMode, FetchMode, PackageInfo, RuntimeSettings, Target,
};
use serde_json::{json, Value};

#[tokio::test]
async fn remote_worker_can_execute_a_package_build_from_server_context() -> anyhow::Result<()> {
    let server = TestServer::start_without_worker(RuntimeSettings::default()).await;
    let root = tempfile::tempdir()?;
    let source = common::make_package(
        root.path(),
        "remote-build",
        "1.0.0",
        Some(common::BuildSpec::new(
            "mkdir -p target; printf 'remote opt=%s os=%s\\n' \"$ELASTIC_OPT_LEVEL\" \"$ELASTIC_TARGET_OS\" > target/out.txt\n",
            &["target/out.txt"],
        )),
        &[],
    );
    let package = server.publish("remote-build", "1.0.0", &source).await?;
    let repo = tempfile::tempdir()?;
    server
        .register("remote-build-client", ClientMode::Native, repo.path(), None)
        .await?;
    server
        .http
        .post(format!("{}/api/v1/workers", server.base))
        .json(&json!({ "worker_id": "package-worker", "max_concurrency": 1 }))
        .send()
        .await?;

    let response = server
        .add(
            "remote-build-client",
            "remote-build",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            false,
            FetchMode::Both,
        )
        .await?;
    assert_eq!(response.dependency.state, "queued");
    let action_id = response.dependency.action_id.clone().unwrap();

    let lease: Value = server
        .http
        .post(format!(
            "{}/api/v1/workers/package-worker/lease",
            server.base
        ))
        .json(&json!({}))
        .send()
        .await?
        .json()
        .await?;
    let action: elastic_core::ActionInfo = serde_json::from_value(lease["action"].clone()).unwrap();
    assert_eq!(action.id, action_id);
    assert_eq!(action.status, elastic_core::ActionStatus::Running);
    assert_eq!(action.threads, 0);

    // A remote worker gets the package context and source artifact from the
    // server, exactly like a local worker would.
    let package_by_checksum: PackageInfo = server
        .get_json(&format!(
            "/api/v1/modules/{}/package",
            package.module_checksum
        ))
        .await?;
    assert_eq!(package_by_checksum.name, "remote-build");
    let source_archive = server
        .api
        .download_artifact(&package_by_checksum.source_artifact_id)
        .await?;
    let work = tempfile::tempdir()?;
    elastic_core::extract_tar_gz(&source_archive, work.path())?;

    // Extract binary dependencies (none here, but exercise the graph API).
    let detail: Value = server
        .get_json(&format!(
            "/api/v1/artifacts/{}/detail",
            action.artifact_id.as_ref().unwrap()
        ))
        .await?;
    let dependencies = detail["dependencies"].as_array().unwrap().clone();
    assert!(dependencies
        .iter()
        .any(|dependency| dependency["kind"] == "source"));

    let mut env = BTreeMap::new();
    env.insert(
        "ELASTIC_OPT_LEVEL".to_string(),
        action.optimization.to_string(),
    );
    env.insert("ELASTIC_TARGET_OS".to_string(), action.target.os.clone());
    env.insert(
        "ELASTIC_TARGET_ARCH".to_string(),
        action.target.arch.clone(),
    );
    env.insert(
        "ELASTIC_COMPILER_VERSION".to_string(),
        action.target.compiler_version.clone(),
    );
    env.insert(
        "ELASTIC_PACKAGE_DIR".to_string(),
        work.path().display().to_string(),
    );
    let status = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(&action.command)
        .current_dir(work.path())
        .envs(&env)
        .status()?;
    assert!(status.success());
    let bundle = elastic_core::create_bundle_from_paths(work.path(), &action.outputs)?;
    server
        .api
        .upload_worker_artifact("package-worker", &action.id, bundle)
        .await?;
    let completed = server
        .api
        .complete_worker_action(
            "package-worker",
            &action.id,
            &elastic_core::ActionCompleteRequest {
                success: true,
                error: None,
            },
        )
        .await?;
    assert_eq!(completed.status, elastic_core::ActionStatus::Succeeded);

    let ready = server
        .api
        .add_dependency(
            "remote-build-client",
            &AddDependencyRequest {
                name: "remote-build".into(),
                version: "1.0.0".into(),
                profile: Some(BuildProfile::Release),
                optimization: Some(2),
                target: Some(Target::local()),
                pin: false,
                fetch: FetchMode::Both,
            },
        )
        .await?;
    assert_eq!(ready.dependency.state, "ready");
    let binary = ready.dependency.binary.as_ref().unwrap();
    let bytes = server.api.download_artifact(&binary.id).await?;
    let (_temp, extracted) = common::extract_artifact(&bytes);
    let output = std::fs::read_to_string(extracted.join("target/out.txt"))?;
    assert!(output.contains("remote opt=2"));
    assert!(output.contains(&format!("os={}", std::env::consts::OS)));

    tokio::time::sleep(Duration::from_millis(10)).await;
    Ok(())
}
