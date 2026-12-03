use std::path::Path;

use elastic_client::{AddOptions, ClientConfig, ElasticClient, LocalCache, MarkerStore};
use elastic_core::{BuildProfile, ClientMode, Target};

fn write_package(root: &Path, counter: &Path) -> std::path::PathBuf {
    let source = root.join("source");
    std::fs::create_dir_all(source.join("src")).unwrap();
    std::fs::write(source.join("src/main.c"), "int main(void) { return 0; }\n").unwrap();
    std::fs::write(
        source.join("elastic.toml"),
        format!(
            r#"
[package]
name = "local"
version = "1.0.0"

[build]
command = "echo x >> '{}'; mkdir -p target; printf 'opt=%s\\n' \"$ELASTIC_OPT_LEVEL\" > target/out.txt"
outputs = ["target/out.txt"]
rebuild_cost_ms = 1234
"#,
            counter.display()
        ),
    )
    .unwrap();
    source
}

fn local_target() -> Target {
    Target::local()
}

#[test]
fn local_build_caches_outputs_and_executes_script_once() {
    let temp = tempfile::tempdir().unwrap();
    let counter = temp.path().join("count.txt");
    let source = write_package(temp.path(), &counter);
    let cache = LocalCache::open(temp.path().join("cache")).unwrap();

    let first = cache
        .build_local(&source, BuildProfile::Release, 2, local_target())
        .unwrap();
    assert!(!first.cache_hit);
    assert_eq!(first.optimization, 2);
    let second = cache
        .build_local(&source, BuildProfile::Release, 2, local_target())
        .unwrap();
    assert!(second.cache_hit);
    assert_eq!(first.source_artifact_id, second.source_artifact_id);
    assert_eq!(first.binary_artifact_id, second.binary_artifact_id);
    assert_eq!(
        std::fs::read_to_string(&counter).unwrap().lines().count(),
        1
    );

    let binary = first.binary_artifact_id.as_ref().unwrap();
    let bytes = cache.read(binary).unwrap();
    let destination = tempfile::tempdir().unwrap();
    elastic_core::extract_tar_gz(&bytes, destination.path()).unwrap();
    assert_eq!(
        std::fs::read_to_string(destination.path().join("target/out.txt"))
            .unwrap()
            .trim(),
        "opt=2"
    );
}

#[test]
fn different_optimization_levels_have_different_local_cache_entries() {
    let temp = tempfile::tempdir().unwrap();
    let counter = temp.path().join("count.txt");
    let source = write_package(temp.path(), &counter);
    let cache = LocalCache::open(temp.path().join("cache")).unwrap();
    let low = cache
        .build_local(&source, BuildProfile::Release, 0, local_target())
        .unwrap();
    let high = cache
        .build_local(&source, BuildProfile::Release, 3, local_target())
        .unwrap();
    assert_ne!(low.binary_artifact_id, high.binary_artifact_id);
    assert!(!high.cache_hit);
    assert_eq!(
        std::fs::read_to_string(&counter).unwrap().lines().count(),
        2
    );
}

#[test]
fn offline_add_writes_markers_without_a_server() {
    let temp = tempfile::tempdir().unwrap();
    let counter = temp.path().join("count.txt");
    let source = write_package(temp.path(), &counter);
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let config = ClientConfig {
        server: "http://127.0.0.1:9".into(),
        client_id: "offline-client".into(),
        repo_path: repo.clone(),
        mode: ClientMode::Native,
        callback_url: None,
        host_repo_path: None,
        cache_dir: Some(temp.path().join("client-cache")),
        heartbeat_secs: 30,
    };
    let client = ElasticClient::new(config).unwrap();
    let build = client
        .add_local("local", "1.0.0", &source, &AddOptions::default())
        .unwrap();
    assert!(build.binary_artifact_id.is_some());
    let markers = MarkerStore::new(&repo).list().unwrap();
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].name, "local");
    assert_eq!(markers[0].module_checksum, build.module_checksum);
    assert_eq!(markers[0].profile, BuildProfile::Release);
    assert_eq!(markers[0].optimization, 3);
    assert!(client.cache.has(build.source_artifact_id.as_str()));
    assert!(client
        .cache
        .has(build.binary_artifact_id.as_deref().unwrap()));

    // A second offline build is a cache hit and does not run the script.
    let second = client
        .add_local("local", "1.0.0", &source, &AddOptions::default())
        .unwrap();
    assert!(second.cache_hit);
    assert_eq!(
        std::fs::read_to_string(&counter).unwrap().lines().count(),
        1
    );
}

#[test]
fn marker_store_round_trip_and_clear() {
    let temp = tempfile::tempdir().unwrap();
    let store = MarkerStore::new(temp.path());
    let marker = elastic_core::DependencyMarker {
        name: "pkg".into(),
        version: "2.0.0".into(),
        module_checksum: "abc".into(),
        profile: BuildProfile::Release,
        optimization: 2,
        target: local_target(),
        source_artifact_id: Some("source".into()),
        binary_artifact_id: Some("binary".into()),
        updated_at: 1,
    };
    store.write(&marker).unwrap();
    let markers = store.list().unwrap();
    assert_eq!(markers, vec![marker.clone()]);
    assert!(store.remove("pkg", "2.0.0").unwrap());
    assert!(!store.remove("pkg", "2.0.0").unwrap());
    assert!(store.list().unwrap().is_empty());
    store.write(&marker).unwrap();
    store.clear().unwrap();
    assert!(store.list().unwrap().is_empty());
}

#[test]
fn client_config_round_trips_and_resolves_cache_path() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("client.toml");
    let config = ClientConfig {
        server: "http://localhost:7878".into(),
        client_id: "client".into(),
        repo_path: temp.path().join("repo"),
        mode: ClientMode::Docker,
        callback_url: None,
        host_repo_path: None,
        cache_dir: None,
        heartbeat_secs: 15,
    };
    config.save(&path).unwrap();
    let loaded = ClientConfig::load(&path).unwrap().unwrap();
    assert_eq!(loaded.client_id, "client");
    assert_eq!(loaded.mode, ClientMode::Docker);
    assert_eq!(loaded.heartbeat_secs, 15);
    assert_eq!(
        loaded.cache_root(),
        temp.path().join("repo").join(".elastic").join("cache")
    );
}

#[test]
fn debug_and_release_have_separate_local_cache_entries() {
    let temp = tempfile::tempdir().unwrap();
    let counter = temp.path().join("count.txt");
    let source = write_package(temp.path(), &counter);
    let cache = LocalCache::open(temp.path().join("cache")).unwrap();
    let release = cache
        .build_local(&source, BuildProfile::Release, 3, local_target())
        .unwrap();
    let debug = cache
        .build_local(&source, BuildProfile::Debug, 3, local_target())
        .unwrap();
    assert_eq!(release.profile, BuildProfile::Release);
    assert_eq!(debug.profile, BuildProfile::Debug);
    assert_ne!(release.binary_artifact_id, debug.binary_artifact_id);
    assert!(!debug.cache_hit);
    assert_eq!(
        std::fs::read_to_string(&counter).unwrap().lines().count(),
        2
    );
}
