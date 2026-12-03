mod common;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use common::{make_package, BuildSpec, TestServer};
use elastic_client::{AddOptions, ClientConfig, ElasticClient, MarkerStore};
use elastic_core::{
    ActionStatus, ArtifactKind, ArtifactState, BuildProfile, ClientMode, FetchMode,
    RuntimeSettings, Target,
};

const VERSION: &str = "1.0.0";

const CRATES: [&str; 6] = [
    "crate-core",
    "crate-log",
    "crate-math",
    "crate-utils",
    "crate-codec",
    "crate-parser",
];

/// Five independent repos.  Every repo carries identical copies of all six
/// shared crates, and each repo's app consumes a different subset of them.
const APPS: [(&str, &[&str]); 5] = [
    ("app-alpha", &["crate-core", "crate-log", "crate-math"]),
    ("app-beta", &["crate-core", "crate-log", "crate-utils"]),
    ("app-gamma", &["crate-core", "crate-math", "crate-codec"]),
    ("app-delta", &["crate-log", "crate-utils", "crate-parser"]),
    (
        "app-epsilon",
        &["crate-core", "crate-codec", "crate-parser"],
    ),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_repo_overlapping_crates_and_packages_build_exactly_once() -> anyhow::Result<()> {
    let mut settings = RuntimeSettings::default();
    settings.max_concurrent_actions = 8;
    settings.client_timeout_secs = 120;
    let server = TestServer::start_with(settings).await;
    let work = tempfile::tempdir()?;
    let ledger = work.path().join("global-build-ledger.txt");

    let mut repos = Vec::new();
    let mut clients = Vec::new();
    for index in 0..APPS.len() {
        let repo = tempfile::tempdir()?;
        let client = ElasticClient::new(ClientConfig {
            server: server.base.clone(),
            client_id: format!("repo-agent-{index}"),
            repo_path: repo.path().to_path_buf(),
            mode: ClientMode::Native,
            callback_url: None,
            host_repo_path: None,
            cache_dir: Some(repo.path().join(".elastic").join("cache")),
            heartbeat_secs: 30,
        })?;
        client.register().await?;
        clients.push(client);
        repos.push(repo);
    }

    // Every repo has its own source copy of every shared crate.  The copies
    // have different absolute paths but identical relative names + contents,
    // so they must collapse to one module checksum / source artifact / build.
    let mut crate_sources: Vec<Vec<PathBuf>> = Vec::new();
    for repo in &repos {
        let mut sources = Vec::new();
        for crate_name in CRATES {
            let script = format!(
                "printf '%s\\n' '{crate_name}' >> '{}'\nmkdir -p target\nprintf '{crate_name}\\n' > target/{crate_name}.txt\n",
                ledger.display()
            );
            sources.push(make_package(
                repo.path(),
                crate_name,
                VERSION,
                Some(BuildSpec {
                    script,
                    outputs: vec![format!("target/{crate_name}.txt")],
                    rebuild_cost_ms: Some(1_000),
                }),
                &[],
            ));
        }
        crate_sources.push(sources);
    }

    // Concurrently publish every repo's copy of every crate.  The server must
    // return the same package/module/checksum/source artifact for all copies.
    let source_ids: Arc<Mutex<HashMap<String, HashSet<String>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let module_checksums: Arc<Mutex<HashMap<String, HashSet<String>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let mut publish_tasks = Vec::new();
    for (repo_index, sources) in crate_sources.iter().enumerate() {
        for (crate_index, source) in sources.iter().enumerate() {
            let api = clients[repo_index].api.clone();
            let name = CRATES[crate_index].to_string();
            let source = source.clone();
            let source_ids = source_ids.clone();
            let module_checksums = module_checksums.clone();
            publish_tasks.push(tokio::spawn(async move {
                let archive = elastic_core::create_tar_gz_from_dir(&source)?;
                let package = api.publish_package(&name, VERSION, archive).await?;
                source_ids
                    .lock()
                    .unwrap()
                    .entry(name.clone())
                    .or_default()
                    .insert(package.source_artifact_id.clone());
                module_checksums
                    .lock()
                    .unwrap()
                    .entry(name)
                    .or_default()
                    .insert(package.module_checksum.clone());
                Ok::<(), anyhow::Error>(())
            }));
        }
    }
    for task in publish_tasks {
        task.await??;
    }

    for crate_name in CRATES {
        assert_eq!(
            source_ids.lock().unwrap().get(crate_name).unwrap().len(),
            1,
            "all copies of {crate_name} must share one source artifact"
        );
        assert_eq!(
            module_checksums
                .lock()
                .unwrap()
                .get(crate_name)
                .unwrap()
                .len(),
            1,
            "all copies of {crate_name} must share one module checksum"
        );
    }

    // Each repo gets its own app.  The app build script consumes the first
    // dependency's output, which verifies dependency bundles are wired through
    // ELASTIC_DEPS_DIR and that the dependency was actually built first.
    let mut app_sources = Vec::new();
    for (index, repo) in repos.iter().enumerate() {
        let (app_name, deps) = APPS[index];
        let first_dep = deps[0];
        let script = format!(
            "printf '%s\\n' '{app_name}' >> '{}'\nmkdir -p target\ncat \"$ELASTIC_DEPS_DIR/{first_dep}-{VERSION}/target/{first_dep}.txt\" > target/{app_name}.txt\n",
            ledger.display()
        );
        let dependency_pairs: Vec<(&str, &str)> =
            deps.iter().map(|name| (*name, VERSION)).collect();
        app_sources.push(make_package(
            repo.path(),
            app_name,
            VERSION,
            Some(BuildSpec {
                script,
                outputs: vec![format!("target/{app_name}.txt")],
                rebuild_cost_ms: Some(2_000),
            }),
            &dependency_pairs,
        ));
    }

    // Add all five apps concurrently.  The six shared crates are requested by
    // overlapping subsets of the five repos at the same opt/target.
    let mut add_tasks = Vec::new();
    for (index, client) in clients.iter().enumerate() {
        let (app_name, _) = APPS[index];
        let client = client.clone();
        let source = app_sources[index].clone();
        let options = AddOptions {
            profile: BuildProfile::Release,
            optimization: Some(2),
            target: Some(Target::local()),
            pin: false,
            fetch: FetchMode::Both,
            timeout_secs: 120,
        };
        add_tasks.push(tokio::spawn(async move {
            client.add(app_name, VERSION, Some(&source), &options).await
        }));
    }
    for task in add_tasks {
        let added = task.await??;
        assert_eq!(added.dependency.state, "ready");
    }

    // ------------------------------------------------------------------
    // The actual no-duplicate-compilation assertions.
    // ------------------------------------------------------------------
    let actions = server.server.state.db.list_actions(None, 10_000)?;
    let action_keys: HashSet<String> = actions
        .iter()
        .map(|action| action.action_key.clone())
        .collect();
    let action_artifacts: HashSet<String> = actions
        .iter()
        .filter_map(|action| action.artifact_id.clone())
        .collect();
    assert_eq!(
        actions.len(),
        11,
        "expected 6 crate builds + 5 app builds, got: {:?}",
        actions
            .iter()
            .map(|action| (&action.action_key, action.status))
            .collect::<Vec<_>>()
    );
    assert!(
        actions
            .iter()
            .all(|action| action.status == ActionStatus::Succeeded),
        "all builds should succeed"
    );
    assert_eq!(action_keys.len(), 11, "no duplicate action keys");
    assert_eq!(action_artifacts.len(), 11, "no duplicate build artifacts");

    let ledger_text = std::fs::read_to_string(&ledger)?;
    let mut build_counts: HashMap<&str, usize> = HashMap::new();
    for line in ledger_text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        *build_counts.entry(line).or_default() += 1;
    }
    assert_eq!(build_counts.len(), 11, "every package was built once");
    for package_name in CRATES
        .iter()
        .copied()
        .chain(APPS.iter().map(|(name, _)| *name))
    {
        assert_eq!(
            build_counts.get(package_name),
            Some(&1),
            "{package_name} was built {} time(s), expected exactly once",
            build_counts.get(package_name).copied().unwrap_or(0)
        );
    }

    let packages = server.server.state.db.list_packages()?;
    assert_eq!(packages.len(), 11, "no duplicate package rows");

    let records = server
        .server
        .state
        .db
        .list_artifacts(Some(ArtifactState::Live), 10_000)?;
    let mut source_by_package: HashMap<String, usize> = HashMap::new();
    let mut binary_by_package: HashMap<String, usize> = HashMap::new();
    for record in &records {
        let Some(package_name) = record
            .info
            .metadata
            .get("package_name")
            .and_then(|value| value.as_str())
        else {
            continue;
        };
        match record.info.kind {
            ArtifactKind::Source => {
                *source_by_package
                    .entry(package_name.to_string())
                    .or_default() += 1;
            }
            ArtifactKind::Binary => {
                *binary_by_package
                    .entry(package_name.to_string())
                    .or_default() += 1;
            }
            _ => {}
        }
    }
    assert_eq!(source_by_package.len(), 11);
    assert_eq!(binary_by_package.len(), 11);
    for (package_name, count) in &source_by_package {
        assert_eq!(*count, 1, "{package_name} has {count} source artifacts");
    }
    for (package_name, count) in &binary_by_package {
        assert_eq!(*count, 1, "{package_name} has {count} binary artifacts");
    }

    // Each repo must have a marker and a local cached copy of its own app,
    // while shared crate binaries are referenced by the server graph.
    for (index, client) in clients.iter().enumerate() {
        let (app_name, deps) = APPS[index];
        let markers = MarkerStore::new(repos[index].path()).list()?;
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0].name, app_name);
        let binary_id = markers[0].binary_artifact_id.clone().unwrap();
        assert!(client.cache.has(&binary_id));
        assert!(client
            .cache
            .has(markers[0].source_artifact_id.as_ref().unwrap()));

        let bytes = client.cache.read(&binary_id)?;
        let extracted = tempfile::tempdir()?;
        elastic_core::extract_tar_gz(&bytes, extracted.path())?;
        assert_eq!(
            std::fs::read_to_string(extracted.path().join(format!("target/{app_name}.txt")))?
                .trim(),
            deps[0],
            "{app_name} must consume the built output of {first}",
            first = deps[0]
        );
    }

    // Fetch the same five apps again.  This must be a pure cache/reference
    // operation: no new actions, no new ledger entries, no duplicate packages.
    let mut fetch_tasks = Vec::new();
    for (index, client) in clients.iter().enumerate() {
        let (app_name, _) = APPS[index];
        let client = client.clone();
        let options = AddOptions {
            profile: BuildProfile::Release,
            optimization: Some(2),
            target: Some(Target::local()),
            pin: false,
            fetch: FetchMode::Both,
            timeout_secs: 120,
        };
        fetch_tasks.push(tokio::spawn(async move {
            client.fetch(app_name, VERSION, &options).await
        }));
    }
    for task in fetch_tasks {
        task.await??;
    }
    let actions_after = server.server.state.db.list_actions(None, 10_000)?;
    let ledger_after = std::fs::read_to_string(&ledger)?;
    assert_eq!(
        actions_after.len(),
        11,
        "fetch must not enqueue new actions"
    );
    assert_eq!(
        ledger_after
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count(),
        11,
        "fetch must not execute any build script"
    );
    assert_eq!(server.server.state.db.list_packages()?.len(), 11);
    Ok(())
}
