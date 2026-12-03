mod common;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use common::{make_package, BuildSpec, TestServer};
use elastic_client::{AddOptions, ClientConfig, ElasticClient, MarkerStore};
use elastic_core::{
    ArtifactKind, ArtifactState, BuildProfile, ClientMode, FetchMode, RuntimeSettings, Target,
};

const VERSION: &str = "1.0.0";
const REPO_COUNT: usize = 5;
const RANDOM_STEPS: usize = 24;

const CRATES: [&str; 6] = [
    "crate-core",
    "crate-log",
    "crate-math",
    "crate-utils",
    "crate-codec",
    "crate-parser",
];

/// A small internal crate dependency graph so removing one app can make a
/// whole transitive chain collectable.
fn crate_dependencies(name: &str) -> &'static [&'static str] {
    match name {
        "crate-core" => &[],
        "crate-log" => &["crate-core"],
        "crate-math" => &["crate-core"],
        "crate-utils" => &["crate-core"],
        "crate-codec" => &["crate-log", "crate-math"],
        "crate-parser" => &["crate-core", "crate-utils"],
        _ => &[],
    }
}

const APPS: [(&str, &[&str]); 6] = [
    ("app-a", &["crate-core", "crate-log", "crate-math"]),
    ("app-b", &["crate-utils", "crate-codec"]),
    ("app-c", &["crate-log", "crate-parser"]),
    ("app-d", &["crate-core", "crate-codec", "crate-parser"]),
    ("app-e", &["crate-log", "crate-utils"]),
    ("app-f", &["crate-math", "crate-codec"]),
];

fn dependency_closure(direct: &[&str]) -> HashSet<String> {
    let mut seen = HashSet::new();
    let mut stack: Vec<String> = direct.iter().map(|name| name.to_string()).collect();
    while let Some(name) = stack.pop() {
        if seen.insert(name.clone()) {
            stack.extend(
                crate_dependencies(&name)
                    .iter()
                    .map(|dependency| dependency.to_string()),
            );
        }
    }
    seen
}

fn expected_packages(active: &[HashSet<usize>]) -> HashSet<String> {
    let mut expected = HashSet::new();
    for apps in active {
        for &app_index in apps {
            let (app_name, dependencies) = APPS[app_index];
            expected.insert(app_name.to_string());
            expected.extend(dependency_closure(dependencies));
        }
    }
    expected
}

struct Workspace {
    server: TestServer,
    clients: Vec<ElasticClient>,
    repos: Vec<tempfile::TempDir>,
    crate_sources: Vec<HashMap<String, PathBuf>>,
    app_sources: Vec<HashMap<String, PathBuf>>,
    active: Vec<HashSet<usize>>,
    ledger: PathBuf,
    _work: tempfile::TempDir,
}

async fn setup(trash_enabled: bool) -> anyhow::Result<Workspace> {
    let mut settings = RuntimeSettings::default();
    settings.trash_enabled = trash_enabled;
    settings.max_concurrent_actions = 8;
    settings.client_timeout_secs = 120;
    let server = TestServer::start_with(settings).await;
    let work = tempfile::tempdir()?;
    let ledger = work.path().join("random-repo-build-ledger.txt");

    let mut repos = Vec::new();
    let mut clients = Vec::new();
    let mut crate_sources = Vec::new();
    let mut app_sources = Vec::new();

    for repo_index in 0..REPO_COUNT {
        let repo = tempfile::tempdir()?;
        let client = ElasticClient::new(ClientConfig {
            server: server.base.clone(),
            client_id: format!("random-repo-{repo_index}"),
            repo_path: repo.path().to_path_buf(),
            mode: ClientMode::Native,
            callback_url: None,
            host_repo_path: None,
            cache_dir: Some(repo.path().join(".elastic").join("cache")),
            heartbeat_secs: 30,
        })?;
        client.register().await?;
        clients.push(client);

        let mut crate_sources_for_repo = HashMap::new();
        for crate_name in CRATES {
            let script = format!(
                "printf '%s\\n' '{crate_name}' >> '{}'\nmkdir -p target\nprintf '{crate_name}\\n' > target/{crate_name}.txt\n",
                ledger.display()
            );
            let dependencies: Vec<(&str, &str)> = crate_dependencies(crate_name)
                .iter()
                .map(|dependency| (*dependency, VERSION))
                .collect();
            let source = make_package(
                repo.path(),
                crate_name,
                VERSION,
                Some(BuildSpec {
                    script,
                    outputs: vec![format!("target/{crate_name}.txt")],
                    rebuild_cost_ms: Some(1_000),
                }),
                &dependencies,
            );
            crate_sources_for_repo.insert(crate_name.to_string(), source);
        }

        let mut app_sources_for_repo = HashMap::new();
        for (app_name, dependencies) in APPS {
            let first_dependency = dependencies[0];
            let script = format!(
                "printf '%s\\n' '{app_name}' >> '{}'\nmkdir -p target\ncat \"$ELASTIC_DEPS_DIR/{first_dependency}-{VERSION}/target/{first_dependency}.txt\" > target/{app_name}.txt\n",
                ledger.display()
            );
            let dependency_pairs: Vec<(&str, &str)> = dependencies
                .iter()
                .map(|dependency| (*dependency, VERSION))
                .collect();
            let source = make_package(
                repo.path(),
                app_name,
                VERSION,
                Some(BuildSpec {
                    script,
                    outputs: vec![format!("target/{app_name}.txt")],
                    rebuild_cost_ms: Some(2_000),
                }),
                &dependency_pairs,
            );
            app_sources_for_repo.insert(app_name.to_string(), source);
        }

        crate_sources.push(crate_sources_for_repo);
        app_sources.push(app_sources_for_repo);
        repos.push(repo);
    }

    Ok(Workspace {
        server,
        clients,
        repos,
        crate_sources,
        app_sources,
        active: vec![HashSet::new(); REPO_COUNT],
        ledger,
        _work: work,
    })
}

async fn add_app(
    workspace: &mut Workspace,
    repo_index: usize,
    app_index: usize,
) -> anyhow::Result<()> {
    let app_name = APPS[app_index].0;
    let required = dependency_closure(APPS[app_index].1);
    // Each repo carries its own copy of the shared crates.  Publish the
    // closure before adding the app so a previously collected source can be
    // recreated from this repo's local copy.
    for crate_name in &required {
        let source = workspace.crate_sources[repo_index]
            .get(crate_name)
            .expect("crate source");
        let archive = elastic_core::create_tar_gz_from_dir(source)?;
        workspace.clients[repo_index]
            .api
            .publish_package(crate_name, VERSION, archive)
            .await?;
    }
    let source = workspace.app_sources[repo_index]
        .get(app_name)
        .expect("app source")
        .clone();
    let options = AddOptions {
        profile: BuildProfile::Release,
        optimization: Some(2),
        target: Some(Target::local()),
        pin: false,
        fetch: FetchMode::Both,
        timeout_secs: 120,
    };
    workspace.clients[repo_index]
        .add(app_name, VERSION, Some(&source), &options)
        .await?;
    workspace.active[repo_index].insert(app_index);
    Ok(())
}

async fn remove_app(
    workspace: &mut Workspace,
    repo_index: usize,
    app_index: usize,
) -> anyhow::Result<()> {
    let app_name = APPS[app_index].0;
    workspace.clients[repo_index]
        .remove(app_name, VERSION)
        .await?;
    workspace.active[repo_index].remove(&app_index);
    Ok(())
}

fn live_package_counts(
    workspace: &Workspace,
) -> anyhow::Result<(
    HashMap<String, (usize, usize)>,
    Vec<elastic_server::db::ArtifactRecord>,
)> {
    let records = workspace
        .server
        .server
        .state
        .db
        .list_artifacts(Some(ArtifactState::Live), 10_000)?;
    let mut counts: HashMap<String, (usize, usize)> = HashMap::new();
    for record in &records {
        let Some(package_name) = record
            .info
            .metadata
            .get("package_name")
            .and_then(|value| value.as_str())
        else {
            continue;
        };
        let entry = counts.entry(package_name.to_string()).or_insert((0, 0));
        match record.info.kind {
            ArtifactKind::Source => entry.0 += 1,
            ArtifactKind::Binary => entry.1 += 1,
            _ => {}
        }
    }
    Ok((counts, records))
}

fn assert_live_state(
    workspace: &Workspace,
    expected: &HashSet<String>,
    context: &str,
) -> anyhow::Result<()> {
    let (live, live_records) = live_package_counts(workspace)?;
    let live_names: HashSet<String> = live.keys().cloned().collect();
    assert_eq!(
        live_names, *expected,
        "live package set mismatch after {context}\nlive={live_names:?}\nexpected={expected:?}\nrecords={live_records:?}"
    );
    for package_name in expected {
        assert_eq!(
            live.get(package_name),
            Some(&(1, 1)),
            "{package_name} should have exactly one live source and one live binary after {context}: {:?}",
            live.get(package_name)
        );
    }

    if !workspace
        .server
        .server
        .state
        .settings_snapshot()
        .trash_enabled
    {
        let all = workspace
            .server
            .server
            .state
            .db
            .list_artifacts(None, 10_000)?;
        assert_eq!(
            all.len(),
            expected.len() * 2,
            "trash disabled: only live source+binary artifacts should exist after {context}"
        );
        assert!(
            all.iter()
                .all(|record| record.info.state == ArtifactState::Live),
            "trash disabled: no artifact may remain in trash after {context}"
        );
        let packages: HashSet<String> = workspace
            .server
            .server
            .state
            .db
            .list_packages()?
            .into_iter()
            .map(|package| package.name)
            .collect();
        assert_eq!(
            packages, *expected,
            "trash disabled: package metadata must disappear with the last artifact after {context}"
        );
    } else {
        let all = workspace
            .server
            .server
            .state
            .db
            .list_artifacts(None, 10_000)?;
        assert!(
            all.iter().all(|record| matches!(
                record.info.state,
                ArtifactState::Live | ArtifactState::Trash
            )),
            "trash enabled: artifacts must be live or trash after {context}"
        );
        let packages: HashSet<String> = workspace
            .server
            .server
            .state
            .db
            .list_packages()?
            .into_iter()
            .map(|package| package.name)
            .collect();
        assert!(
            expected.is_subset(&packages),
            "live packages must still have metadata after {context}"
        );
    }
    Ok(())
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() >> 32) as usize % limit
    }
}

async fn run_random_churn(trash_enabled: bool, seed: u64) -> anyhow::Result<()> {
    let mut workspace = setup(trash_enabled).await?;

    // Warm up: ensure every app and every crate has been built at least once.
    for app_index in 0..APPS.len() {
        let repo_index = app_index % REPO_COUNT;
        add_app(&mut workspace, repo_index, app_index).await?;
        workspace.server.run_gc("random-churn-warmup").await?;
        let expected = expected_packages(&workspace.active);
        assert_live_state(
            &workspace,
            &expected,
            &format!("warmup add repo={repo_index} app={}", APPS[app_index].0),
        )?;
    }

    let mut rng = Rng(seed);
    for step in 0..RANDOM_STEPS {
        let repo_index = rng.below(REPO_COUNT);
        let app_index = rng.below(APPS.len());
        let app_name = APPS[app_index].0;
        let was_active = workspace.active[repo_index].contains(&app_index);
        let operation = if was_active { "remove" } else { "add" };
        if was_active {
            remove_app(&mut workspace, repo_index, app_index).await?;
        } else {
            add_app(&mut workspace, repo_index, app_index).await?;
        }
        workspace
            .server
            .run_gc(&format!("random-churn-step-{step}"))
            .await?;
        let expected = expected_packages(&workspace.active);
        assert_live_state(
            &workspace,
            &expected,
            &format!("seed={seed:#x} step={step} {operation} repo={repo_index} app={app_name}"),
        )?;
    }

    // Remove every remaining app.  The active set becomes empty, so every
    // package should disappear from the live cache.
    let remaining: Vec<(usize, usize)> = workspace
        .active
        .iter()
        .enumerate()
        .flat_map(|(repo_index, apps)| apps.iter().map(move |app_index| (repo_index, *app_index)))
        .collect();
    for (repo_index, app_index) in remaining {
        remove_app(&mut workspace, repo_index, app_index).await?;
        workspace.server.run_gc("random-churn-cleanup").await?;
        let expected = expected_packages(&workspace.active);
        assert_live_state(
            &workspace,
            &expected,
            &format!("cleanup remove repo={repo_index} app={}", APPS[app_index].0),
        )?;
    }

    let expected_empty = HashSet::new();
    assert_live_state(&workspace, &expected_empty, "all apps removed")?;

    let ledger_text = std::fs::read_to_string(&workspace.ledger)?;
    let ledger_packages: Vec<&str> = ledger_text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let known_packages: HashSet<&str> = CRATES
        .iter()
        .copied()
        .chain(APPS.iter().map(|(name, _)| *name))
        .collect();
    assert!(
        !ledger_packages.is_empty(),
        "the churn must build something"
    );
    for package_name in &ledger_packages {
        assert!(
            known_packages.contains(package_name),
            "unexpected package {package_name} in build ledger"
        );
    }
    if trash_enabled {
        // Trash restoration must not execute a build script again.  All 12
        // unique packages were built exactly once during warm-up.
        assert_eq!(
            ledger_packages.len(),
            12,
            "trash-enabled churn must restore artifacts instead of rebuilding: {:?}",
            ledger_packages
        );
    }
    for repo in &workspace.repos {
        assert!(
            MarkerStore::new(repo.path()).list()?.is_empty(),
            "all dependency markers must be gone after cleanup"
        );
    }
    assert!(
        workspace
            .server
            .server
            .state
            .db
            .list_artifacts(Some(ArtifactState::Live), 10_000)?
            .is_empty(),
        "no live artifact may remain after all repos remove their apps"
    );

    if trash_enabled {
        // Unreferenced artifacts are recoverable in trash until explicitly
        // purged; purging must also remove the last package metadata rows.
        let purge = workspace
            .server
            .http
            .post(format!("{}/api/v1/trash/purge", workspace.server.base))
            .send()
            .await?;
        anyhow::ensure!(
            purge.status().is_success(),
            "trash purge failed: {}",
            purge.text().await.unwrap_or_default()
        );
    }

    let remaining_artifacts = workspace
        .server
        .server
        .state
        .db
        .list_artifacts(None, 10_000)?;
    let remaining_packages = workspace.server.server.state.db.list_packages()?;
    assert!(
        remaining_artifacts.is_empty(),
        "all artifacts must be deleted after cleanup/purge"
    );
    assert!(
        remaining_packages.is_empty(),
        "all package/crate metadata must be deleted after cleanup/purge: {:?}",
        remaining_packages
            .iter()
            .map(|package| (&package.name, &package.version))
            .collect::<Vec<_>>()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn random_client_churn_with_trash_deletes_everything_after_purge() -> anyhow::Result<()> {
    run_random_churn(true, 0x5EED_2026_A11CE).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn random_client_churn_without_trash_deletes_immediately() -> anyhow::Result<()> {
    run_random_churn(false, 0xC0DE_2026_BEEF).await
}
