mod common;

use std::path::Path;
use std::time::Duration;

use common::{extract_artifact, make_package, BuildSpec, TestServer};
use elastic_core::{ActionStatus, BuildProfile, ClientMode, FetchMode, Target};
use serde_json::json;

#[tokio::test]
async fn health_dashboard_settings_and_metrics() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let health: serde_json::Value = server.get_json("/health").await?;
    assert_eq!(health["status"], "ok");

    let dashboard = server.raw_get("/").await?.text().await?;
    assert!(dashboard.contains("Elastic Build"));
    assert!(dashboard.contains("Clients"));
    assert!(dashboard.contains("Garbage Collection"));
    assert!(dashboard.contains("Settings"));

    let status: serde_json::Value = server.get_json("/api/v1/status").await?;
    assert_eq!(status["clients_total"], 0);
    assert_eq!(status["packages"], 0);
    assert_eq!(status["default_optimization"], 3);
    assert_eq!(status["default_build_profile"], "release");

    let settings = server
        .patch_settings(json!({
            "cache_limit_bytes": 4096,
            "pin_enabled": false,
            "default_optimization": 1,
            "default_build_profile": "debug",
            "download_policy": "local_platform"
        }))
        .await?;
    assert_eq!(settings.cache_limit_bytes, 4096);
    assert!(!settings.pin_enabled);
    assert_eq!(settings.default_optimization, 1);
    assert_eq!(settings.default_build_profile, BuildProfile::Debug);

    let metrics = server.raw_get("/metrics").await?.text().await?;
    assert!(metrics.contains("elastic_live_bytes"));
    assert!(metrics.contains("elastic_queue_depth"));
    assert!(metrics.contains("elastic_actions_completed_total"));

    let monitor: serde_json::Value = server.get_json("/api/v1/monitor").await?;
    assert!(monitor["status"].is_object());
    assert!(monitor["alerts"].is_array());
    Ok(())
}

#[tokio::test]
async fn client_registration_modes_validation_and_heartbeat() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let repo = tempfile::tempdir()?;

    let native = server
        .register("native-1", ClientMode::Native, repo.path(), None)
        .await?;
    assert_eq!(native.mode, ClientMode::Native);
    assert_eq!(native.status, elastic_core::ClientStatus::Online);

    let docker = server
        .register("docker-1", ClientMode::Docker, repo.path(), None)
        .await?;
    assert_eq!(docker.mode, ClientMode::Docker);

    let remote = server
        .register(
            "remote-1",
            ClientMode::Remote,
            repo.path(),
            Some("http://127.0.0.1:8787"),
        )
        .await?;
    assert_eq!(remote.mode, ClientMode::Remote);
    assert_eq!(
        remote.callback_url.as_deref(),
        Some("http://127.0.0.1:8787")
    );

    // Remote clients must be callable by the server.
    let response = server
        .http
        .post(format!("{}/api/v1/clients", server.base))
        .json(&json!({
            "client_id": "remote-bad",
            "repo_path": repo.path(),
            "mode": "remote"
        }))
        .send()
        .await?;
    assert_eq!(response.status(), 400);

    // Repository paths must be absolute.
    let response = server
        .http
        .post(format!("{}/api/v1/clients", server.base))
        .json(&json!({
            "client_id": "relative",
            "repo_path": "some/relative/path",
            "mode": "native"
        }))
        .send()
        .await?;
    assert_eq!(response.status(), 400);

    let before = native.last_seen;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let heart = server.api.heartbeat("native-1").await?;
    assert!(heart.last_seen >= before);

    let clients: serde_json::Value = server.get_json("/api/v1/clients").await?;
    assert_eq!(clients["clients"].as_array().unwrap().len(), 3);

    let deleted = server.api.destroy_client("docker-1").await?;
    assert_eq!(deleted["client_id"], "docker-1");
    let get = server
        .http
        .get(format!("{}/api/v1/clients/docker-1", server.base))
        .send()
        .await?;
    assert_eq!(get.status(), 200);
    let value: serde_json::Value = get.json().await?;
    assert_eq!(value["client"]["status"], "destroyed");
    Ok(())
}

#[tokio::test]
async fn package_publish_checksum_conflicts_and_source_download() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let source = make_package(root.path(), "alpha", "1.0.0", None, &[]);
    let package = server.publish("alpha", "1.0.0", &source).await?;
    assert_eq!(package.module_checksum.len(), 64);
    assert_eq!(package.name, "alpha");

    let again = server.publish("alpha", "1.0.0", &source).await?;
    assert_eq!(again.module_checksum, package.module_checksum);

    // Same version, different contents must be rejected.
    std::fs::write(source.join("src/main.c"), "int alpha = 2;\n")?;
    let error = server
        .publish("alpha", "1.0.0", &source)
        .await
        .expect_err("conflict expected");
    assert_eq!(error.code.as_deref(), Some("package_version_conflict"));

    // Identical source with no manifest cannot be published under two names.
    let raw = root.path().join("raw");
    std::fs::create_dir_all(&raw)?;
    std::fs::write(raw.join("main.c"), "int shared = 1;\n")?;
    server.publish("first", "1.0.0", &raw).await?;
    let error = server
        .publish("second", "1.0.0", &raw)
        .await
        .expect_err("module checksum conflict expected");
    assert_eq!(error.code.as_deref(), Some("module_checksum_conflict"));

    let source_bytes = server.api.package_source("alpha", "1.0.0").await?;
    let (_temp, extracted) = extract_artifact(&source_bytes);
    assert!(Path::new(&extracted.join("src/main.c")).exists());

    let count: serde_json::Value = server.get_json("/api/v1/packages").await?;
    assert_eq!(count["packages"].as_array().unwrap().len(), 2);
    Ok(())
}

#[tokio::test]
async fn dependency_build_once_shared_by_many_clients() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let counter = root.path().join("build-count.txt");
    let script = format!(
        "echo build >> '{}'\nmkdir -p target\nprintf 'opt=%s os=%s arch=%s\\n' \"$ELASTIC_OPT_LEVEL\" \"$ELASTIC_TARGET_OS\" \"$ELASTIC_TARGET_ARCH\" > target/app.txt\n",
        counter.display()
    );
    let source = make_package(
        root.path(),
        "shared",
        "1.0.0",
        Some(BuildSpec::new(script, &["target/app.txt"])),
        &[],
    );
    server.publish("shared", "1.0.0", &source).await?;

    let mut repos = Vec::new();
    for index in 0..4 {
        let repo = tempfile::tempdir()?;
        server
            .register(
                &format!("agent-{index}"),
                ClientMode::Native,
                repo.path(),
                None,
            )
            .await?;
        repos.push(repo);
    }

    let target = Target::local();
    let (first, second) = tokio::join!(
        server.add_and_wait(
            "agent-0",
            "shared",
            "1.0.0",
            Some(2),
            Some(target.clone()),
            false
        ),
        server.add_and_wait(
            "agent-1",
            "shared",
            "1.0.0",
            Some(2),
            Some(target.clone()),
            false
        ),
    );
    let first = first?;
    let second = second?;
    assert_eq!(first.dependency.state, "ready");
    assert_eq!(second.dependency.state, "ready");
    let first_binary = first.dependency.binary.as_ref().unwrap();
    let second_binary = second.dependency.binary.as_ref().unwrap();
    assert_eq!(first_binary.id, second_binary.id);
    assert_eq!(
        first_binary.content_checksum.as_ref().map(String::len),
        Some(64)
    );

    // A burst of additional agents must not trigger more compilation.
    let mut tasks = Vec::new();
    for index in 4..20 {
        let repo = tempfile::tempdir()?;
        server
            .register(
                &format!("agent-{index}"),
                ClientMode::Native,
                repo.path(),
                None,
            )
            .await?;
        repos.push(repo);
        let client_id = format!("agent-{index}");
        let target = target.clone();
        let api = server.api.clone();
        tasks.push(tokio::spawn(async move {
            api.add_dependency(
                &client_id,
                &elastic_core::AddDependencyRequest {
                    name: "shared".into(),
                    version: "1.0.0".into(),
                    profile: Some(BuildProfile::Release),
                    optimization: Some(2),
                    target: Some(target),
                    pin: false,
                    fetch: FetchMode::Both,
                },
            )
            .await
        }));
    }
    for task in tasks {
        let response = task.await??;
        assert_eq!(
            response.dependency.binary.as_ref().unwrap().id,
            first_binary.id
        );
    }

    let builds = std::fs::read_to_string(&counter)?;
    assert_eq!(
        builds.lines().count(),
        1,
        "package must be built exactly once"
    );

    let bytes = server.api.download_artifact(&first_binary.id).await?;
    let (_temp, extracted) = extract_artifact(&bytes);
    let output = std::fs::read_to_string(extracted.join("target/app.txt"))?;
    assert!(output.contains("opt=2"));
    assert!(output.contains(&format!("os={}", std::env::consts::OS)));

    let status: serde_json::Value = server.get_json("/api/v1/status").await?;
    assert_eq!(status["actions_succeeded"], 1);
    assert_eq!(status["packages"], 1);
    Ok(())
}

#[tokio::test]
async fn optimization_levels_targets_and_server_default_are_independent() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let counter = root.path().join("opt-count.txt");
    let script = format!(
        "echo build >> '{}'\nmkdir -p target\nprintf 'opt=%s os=%s arch=%s\\n' \"$ELASTIC_OPT_LEVEL\" \"$ELASTIC_TARGET_OS\" \"$ELASTIC_TARGET_ARCH\" > target/out.txt\n",
        counter.display()
    );
    let source = make_package(
        root.path(),
        "levels",
        "1.0.0",
        Some(BuildSpec::new(script, &["target/out.txt"])),
        &[],
    );
    server.publish("levels", "1.0.0", &source).await?;
    let repo = tempfile::tempdir()?;
    server
        .register("levels-client", ClientMode::Native, repo.path(), None)
        .await?;

    let low = server
        .add_and_wait(
            "levels-client",
            "levels",
            "1.0.0",
            Some(0),
            Some(Target::local()),
            false,
        )
        .await?;
    let high = server
        .add_and_wait(
            "levels-client",
            "levels",
            "1.0.0",
            Some(3),
            Some(Target::local()),
            false,
        )
        .await?;
    let cross = server
        .add_and_wait(
            "levels-client",
            "levels",
            "1.0.0",
            Some(2),
            Some(Target::new("linux", "x86_64", "latest")),
            false,
        )
        .await?;

    let low_binary = low.dependency.binary.as_ref().unwrap();
    let high_binary = high.dependency.binary.as_ref().unwrap();
    let cross_binary = cross.dependency.binary.as_ref().unwrap();
    assert_ne!(low_binary.id, high_binary.id);
    assert_ne!(low_binary.id, cross_binary.id);
    assert_eq!(low_binary.optimization, 0);
    assert_eq!(high_binary.optimization, 3);
    assert_eq!(cross_binary.target.os, "linux");
    assert_eq!(cross_binary.target.arch, "x86_64");
    assert_eq!(std::fs::read_to_string(&counter)?.lines().count(), 3);

    let target = Target::new("linux", "x86_64", "latest");
    let bytes = server.api.download_artifact(&cross_binary.id).await?;
    let (_temp, extracted) = extract_artifact(&bytes);
    let output = std::fs::read_to_string(extracted.join("target/out.txt"))?;
    assert!(output.contains("opt=2"));
    assert!(output.contains("os=linux"));
    assert!(output.contains("arch=x86_64"));

    server
        .patch_settings(json!({ "default_optimization": 3 }))
        .await?;
    let defaulted = server
        .add_and_wait(
            "levels-client",
            "levels",
            "1.0.0",
            None,
            Some(target),
            false,
        )
        .await?;
    assert_eq!(defaulted.dependency.optimization, 3);
    assert_eq!(
        defaulted.dependency.binary.as_ref().unwrap().optimization,
        3
    );
    assert_eq!(std::fs::read_to_string(&counter)?.lines().count(), 4);
    Ok(())
}

#[tokio::test]
async fn source_only_package_and_missing_package_errors() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let repo = tempfile::tempdir()?;
    server
        .register("source-client", ClientMode::Native, repo.path(), None)
        .await?;

    let error = server
        .add(
            "source-client",
            "unknown",
            "1.0.0",
            None,
            None,
            false,
            FetchMode::Both,
        )
        .await
        .expect_err("missing package");
    assert_eq!(error.code.as_deref(), Some("not_found"));

    let source = make_package(root.path(), "plain", "1.0.0", None, &[]);
    server.publish("plain", "1.0.0", &source).await?;
    let response = server
        .add(
            "source-client",
            "plain",
            "1.0.0",
            None,
            None,
            false,
            FetchMode::Both,
        )
        .await?;
    assert_eq!(response.dependency.state, "source_only");
    assert!(response.dependency.binary.is_none());
    assert!(response.dependency.source.is_some());

    let source_bytes = server.api.package_source("plain", "1.0.0").await?;
    let (_temp, extracted) = extract_artifact(&source_bytes);
    assert!(Path::new(&extracted.join("src/main.c")).exists());
    Ok(())
}

#[tokio::test]
async fn dependencies_build_in_order_and_use_dependency_outputs() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let order = root.path().join("order.txt");
    let base_script = format!(
        "echo base >> '{}'\nmkdir -p target\necho BASE-OUTPUT > target/b.txt\n",
        order.display()
    );
    let base = make_package(
        root.path(),
        "base",
        "1.0.0",
        Some(BuildSpec::new(base_script, &["target/b.txt"])),
        &[],
    );
    server.publish("base", "1.0.0", &base).await?;
    let app_script = format!(
        "echo app >> '{}'\nmkdir -p target\ncat \"$ELASTIC_DEPS_DIR/base-1.0.0/target/b.txt\" > target/a.txt\n",
        order.display()
    );
    let app = make_package(
        root.path(),
        "app",
        "1.0.0",
        Some(BuildSpec::new(app_script, &["target/a.txt"])),
        &[("base", "1.0.0")],
    );
    server.publish("app", "1.0.0", &app).await?;
    let repo = tempfile::tempdir()?;
    server
        .register("graph-client", ClientMode::Native, repo.path(), None)
        .await?;

    let response = server
        .add_and_wait(
            "graph-client",
            "app",
            "1.0.0",
            Some(2),
            Some(Target::local()),
            false,
        )
        .await?;
    assert_eq!(response.dependency.state, "ready");
    let binary = response.dependency.binary.as_ref().unwrap();
    let bytes = server.api.download_artifact(&binary.id).await?;
    let (_temp, extracted) = extract_artifact(&bytes);
    assert_eq!(
        std::fs::read_to_string(extracted.join("target/a.txt"))?.trim(),
        "BASE-OUTPUT"
    );
    let order = std::fs::read_to_string(&order)?;
    let lines: Vec<_> = order.lines().collect();
    assert_eq!(lines, vec!["base", "app"]);

    // Removing the only client eventually trashes both the app and its
    // transitive base dependency.
    server
        .api
        .remove_dependency("graph-client", "app", "1.0.0")
        .await?;
    let trash: serde_json::Value = server.get_json("/api/v1/trash").await?;
    let kinds: Vec<String> = trash["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|artifact| artifact["kind"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(kinds.contains(&"binary".to_string()));
    let has_base = trash["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|artifact| artifact["metadata"]["package_name"] == "base");
    assert!(
        has_base,
        "transitive dependency should be collected too: {trash}"
    );
    Ok(())
}

#[tokio::test]
async fn missing_dependencies_and_cycles_are_rejected() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let repo = tempfile::tempdir()?;
    server
        .register("graph-errors", ClientMode::Native, repo.path(), None)
        .await?;

    let orphan = make_package(
        root.path(),
        "orphan",
        "1.0.0",
        Some(BuildSpec::new(
            "mkdir -p target; echo x > target/out.txt\n",
            &["target/out.txt"],
        )),
        &[("absent", "1.0.0")],
    );
    server.publish("orphan", "1.0.0", &orphan).await?;
    let error = server
        .add(
            "graph-errors",
            "orphan",
            "1.0.0",
            Some(2),
            None,
            false,
            FetchMode::Both,
        )
        .await
        .expect_err("missing dependency");
    assert_eq!(error.code.as_deref(), Some("missing_dependency"));

    let a = make_package(
        root.path(),
        "cycle-a",
        "1.0.0",
        None,
        &[("cycle-b", "1.0.0")],
    );
    let b = make_package(
        root.path(),
        "cycle-b",
        "1.0.0",
        None,
        &[("cycle-a", "1.0.0")],
    );
    server.publish("cycle-a", "1.0.0", &a).await?;
    server.publish("cycle-b", "1.0.0", &b).await?;
    // Source-only packages do not recurse into the binary graph, so add a
    // build command through a fresh pair to exercise cycle detection.
    let a = make_package(
        root.path(),
        "cycle-c",
        "1.0.0",
        Some(BuildSpec::new(
            "mkdir -p target; echo c > target/out.txt\n",
            &["target/out.txt"],
        )),
        &[("cycle-d", "1.0.0")],
    );
    let d = make_package(
        root.path(),
        "cycle-d",
        "1.0.0",
        Some(BuildSpec::new(
            "mkdir -p target; echo d > target/out.txt\n",
            &["target/out.txt"],
        )),
        &[("cycle-c", "1.0.0")],
    );
    server.publish("cycle-c", "1.0.0", &a).await?;
    server.publish("cycle-d", "1.0.0", &d).await?;
    let error = server
        .add(
            "graph-errors",
            "cycle-c",
            "1.0.0",
            Some(2),
            None,
            false,
            FetchMode::Both,
        )
        .await
        .expect_err("dependency cycle");
    assert_eq!(error.code.as_deref(), Some("bad_request"));
    Ok(())
}

#[tokio::test]
async fn client_os_arch_compiler_become_dependency_defaults() -> anyhow::Result<()> {
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let source = make_package(
        root.path(),
        "platform-default",
        "1.0.0",
        Some(BuildSpec::new(
            "mkdir -p target; printf '%s-%s-%s\n' \"$ELASTIC_TARGET_OS\" \"$ELASTIC_TARGET_ARCH\" \"$ELASTIC_COMPILER_VERSION\" > target/platform.txt\n",
            &["target/platform.txt"],
        )),
        &[],
    );
    server.publish("platform-default", "1.0.0", &source).await?;
    let repo = tempfile::tempdir()?;
    let response = server
        .http
        .post(format!("{}/api/v1/clients", server.base))
        .json(&json!({
            "client_id": "cross-platform",
            "repo_path": repo.path(),
            "mode": "native",
            "os": "linux",
            "arch": "x86_64",
            "compiler_version": "clang-18"
        }))
        .send()
        .await?;
    assert!(response.status().is_success());
    let dependency = server
        .add_and_wait(
            "cross-platform",
            "platform-default",
            "1.0.0",
            None,
            None,
            false,
        )
        .await?;
    assert_eq!(dependency.dependency.target.os, "linux");
    assert_eq!(dependency.dependency.target.arch, "x86_64");
    assert_eq!(dependency.dependency.target.compiler_version, "clang-18");
    let binary = dependency.dependency.binary.as_ref().unwrap();
    assert_eq!(binary.target.os, "linux");
    assert_eq!(binary.target.arch, "x86_64");
    let bytes = server.api.download_artifact(&binary.id).await?;
    let (_temp, extracted) = extract_artifact(&bytes);
    assert_eq!(
        std::fs::read_to_string(extracted.join("target/platform.txt"))?.trim(),
        "linux-x86_64-clang-18"
    );
    Ok(())
}

#[tokio::test]
async fn build_profile_defaults_and_debug_release_are_separate_cache_entries() -> anyhow::Result<()>
{
    let server = TestServer::start().await;
    let root = tempfile::tempdir()?;
    let ledger = root.path().join("profile-ledger.txt");
    let source = make_package(
        root.path(),
        "profiled",
        "1.0.0",
        Some(BuildSpec::new(
            format!(
                "printf '%s %s\\n' \"$ELASTIC_BUILD_PROFILE\" \"$ELASTIC_OPT_LEVEL\" >> '{}'\nmkdir -p target\nprintf 'profile=%s opt=%s\\n' \"$ELASTIC_BUILD_PROFILE\" \"$ELASTIC_OPT_LEVEL\" > target/profile.txt\n",
                ledger.display()
            ),
            &["target/profile.txt"],
        )),
        &[],
    );
    server.publish("profiled", "1.0.0", &source).await?;
    let repo = tempfile::tempdir()?;
    server
        .register("profile-client", ClientMode::Native, repo.path(), None)
        .await?;

    let default_add = server
        .api
        .add_dependency(
            "profile-client",
            &elastic_core::AddDependencyRequest {
                name: "profiled".into(),
                version: "1.0.0".into(),
                profile: None,
                optimization: None,
                target: Some(Target::local()),
                pin: false,
                fetch: FetchMode::Both,
            },
        )
        .await?;
    for action in &default_add.actions {
        let finished = elastic_client::client::wait_for_action(&server.api, &action.id, 30).await?;
        assert_eq!(finished.status, ActionStatus::Succeeded);
    }
    let default_add = server
        .api
        .add_dependency(
            "profile-client",
            &elastic_core::AddDependencyRequest {
                name: "profiled".into(),
                version: "1.0.0".into(),
                profile: None,
                optimization: None,
                target: Some(Target::local()),
                pin: false,
                fetch: FetchMode::Both,
            },
        )
        .await?;
    assert_eq!(default_add.dependency.profile, BuildProfile::Release);
    assert_eq!(default_add.dependency.optimization, 3);
    let release_binary = default_add.dependency.binary.as_ref().unwrap();
    assert_eq!(release_binary.profile, BuildProfile::Release);
    assert_eq!(release_binary.optimization, 3);
    let release_bytes = server.api.download_artifact(&release_binary.id).await?;
    let (_temp, extracted) = extract_artifact(&release_bytes);
    assert_eq!(
        std::fs::read_to_string(extracted.join("target/profile.txt"))?.trim(),
        "profile=release opt=3"
    );

    let debug_add = server
        .api
        .add_dependency(
            "profile-client",
            &elastic_core::AddDependencyRequest {
                name: "profiled".into(),
                version: "1.0.0".into(),
                profile: Some(BuildProfile::Debug),
                optimization: Some(1),
                target: Some(Target::local()),
                pin: false,
                fetch: FetchMode::Both,
            },
        )
        .await?;
    for action in &debug_add.actions {
        let finished = elastic_client::client::wait_for_action(&server.api, &action.id, 30).await?;
        assert_eq!(finished.status, ActionStatus::Succeeded);
    }
    let debug_add = server
        .api
        .add_dependency(
            "profile-client",
            &elastic_core::AddDependencyRequest {
                name: "profiled".into(),
                version: "1.0.0".into(),
                profile: Some(BuildProfile::Debug),
                optimization: Some(1),
                target: Some(Target::local()),
                pin: false,
                fetch: FetchMode::Both,
            },
        )
        .await?;
    assert_eq!(debug_add.dependency.profile, BuildProfile::Debug);
    assert_eq!(debug_add.dependency.optimization, 1);
    let debug_binary = debug_add.dependency.binary.as_ref().unwrap();
    assert_eq!(debug_binary.profile, BuildProfile::Debug);
    assert_ne!(debug_binary.id, release_binary.id);
    let debug_bytes = server.api.download_artifact(&debug_binary.id).await?;
    let (_temp, extracted) = extract_artifact(&debug_bytes);
    assert_eq!(
        std::fs::read_to_string(extracted.join("target/profile.txt"))?.trim(),
        "profile=debug opt=1"
    );

    let runs = std::fs::read_to_string(&ledger)?;
    assert_eq!(
        runs.lines().count(),
        2,
        "release and debug must each build once"
    );
    Ok(())
}
