use std::fs;
use std::path::{Path, PathBuf};

use elastic_core::{
    compute_module_checksum, now_ms, ArtifactKey, ArtifactKind, BuildProfile, Manifest, Target,
};

/// Client-side content-addressed cache.  Artifacts are stored by their
/// deterministic artifact id and can be re-used completely offline.
#[derive(Clone, Debug)]
pub struct LocalCache {
    root: PathBuf,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct LocalBuild {
    pub module_checksum: String,
    pub source_artifact_id: String,
    pub binary_artifact_id: Option<String>,
    pub profile: BuildProfile,
    pub optimization: u8,
    pub target: Target,
    pub cache_hit: bool,
    pub build_command: Option<String>,
}

impl LocalCache {
    pub fn open(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join("artifacts"))?;
        fs::create_dir_all(root.join("tmp"))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn artifact_path(&self, artifact_id: &str) -> PathBuf {
        self.root.join("artifacts").join(artifact_id)
    }

    pub fn has(&self, artifact_id: &str) -> bool {
        self.artifact_path(artifact_id).exists()
    }

    pub fn store(&self, artifact_id: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
        let path = self.artifact_path(artifact_id);
        if path.exists() {
            return Ok(path);
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temp = self.root.join("tmp").join(format!(
            "{artifact_id}.{}.{}.tmp",
            std::process::id(),
            nanos
        ));
        fs::write(&temp, bytes)?;
        fs::rename(temp, &path)?;
        Ok(path)
    }

    pub fn read(&self, artifact_id: &str) -> std::io::Result<Vec<u8>> {
        fs::read(self.artifact_path(artifact_id))
    }

    pub fn len(&self, artifact_id: &str) -> std::io::Result<u64> {
        Ok(fs::metadata(self.artifact_path(artifact_id))?.len())
    }

    pub fn list(&self) -> std::io::Result<Vec<String>> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(self.root.join("artifacts"))? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                entries.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        entries.sort();
        Ok(entries)
    }

    /// Compile a source directory locally, caching the source archive and —
    /// when the manifest declares a build — the output bundle.  Repeating the
    /// same build is a pure cache hit and does not execute the build script.
    pub fn build_local(
        &self,
        source: &Path,
        profile: BuildProfile,
        optimization: u8,
        target: Target,
    ) -> anyhow::Result<LocalBuild> {
        if !source.is_dir() {
            anyhow::bail!("source directory does not exist: {}", source.display());
        }
        let module_checksum = compute_module_checksum(source)?;
        let manifest = Manifest::load(source)?;
        if let Some(manifest) = &manifest {
            manifest.validate()?;
        }
        let source_key = ArtifactKey::new(
            ArtifactKind::Source,
            module_checksum.clone(),
            BuildProfile::Release,
            0,
            Target::portable(),
            Some("package-source".into()),
        );
        let source_artifact_id = source_key.id();
        let source_archive = elastic_core::create_tar_gz_from_dir(source)?;
        self.store(&source_artifact_id, &source_archive)?;

        let build = manifest
            .as_ref()
            .and_then(|manifest| manifest.build.clone());
        let Some(build) = build else {
            return Ok(LocalBuild {
                module_checksum,
                source_artifact_id,
                binary_artifact_id: None,
                profile,
                optimization,
                target,
                cache_hit: true,
                build_command: None,
            });
        };
        let binary_key = ArtifactKey::new(
            ArtifactKind::Binary,
            module_checksum.clone(),
            profile,
            optimization,
            target.clone(),
            Some("package-build".into()),
        );
        let binary_artifact_id = binary_key.id();
        if self.has(&binary_artifact_id) {
            return Ok(LocalBuild {
                module_checksum,
                source_artifact_id,
                binary_artifact_id: Some(binary_artifact_id),
                profile,
                optimization,
                target,
                cache_hit: true,
                build_command: Some(build.command),
            });
        }

        let mut command = std::process::Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(&build.command)
            .current_dir(source)
            .env("ELASTIC_BUILD_PROFILE", profile.to_string())
            .env("ELASTIC_OPT_LEVEL", optimization.to_string())
            .env("ELASTIC_TARGET_OS", &target.os)
            .env("ELASTIC_TARGET_ARCH", &target.arch)
            .env("ELASTIC_COMPILER_VERSION", &target.compiler_version)
            .env("ELASTIC_PACKAGE_DIR", source)
            .env("ELASTIC_LOCAL_BUILD", "1");
        let output = command
            .output()
            .map_err(|err| anyhow::anyhow!("spawn local build: {err}"))?;
        if !output.status.success() {
            anyhow::bail!(
                "local build failed with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let bundle = elastic_core::create_bundle_from_paths(source, &build.outputs)?;
        self.store(&binary_artifact_id, &bundle)?;
        Ok(LocalBuild {
            module_checksum,
            source_artifact_id,
            binary_artifact_id: Some(binary_artifact_id),
            profile,
            optimization,
            target,
            cache_hit: false,
            build_command: Some(build.command),
        })
    }

    /// Convenience used by the CLI and tests to record metadata next to a
    /// cached artifact.
    pub fn write_metadata(
        &self,
        artifact_id: &str,
        value: &serde_json::Value,
    ) -> std::io::Result<()> {
        let path = self
            .root
            .join("artifacts")
            .join(format!("{artifact_id}.json"));
        fs::write(path, serde_json::to_vec_pretty(value)?)
    }

    pub fn now() -> u64 {
        now_ms()
    }
}
