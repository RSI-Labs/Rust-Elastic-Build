use std::fs;
use std::path::{Path, PathBuf};

use elastic_core::{safe_package_file_name, DependencyMarker};

/// Dependency markers written into `<repo>/.elastic/deps`.  The server scans
/// this directory (for native/local-Docker clients) or asks the remote client
/// daemon for it, which keeps the reference graph in sync with the real repo.
#[derive(Clone, Debug)]
pub struct MarkerStore {
    root: PathBuf,
}

impl MarkerStore {
    pub fn new(repo: impl Into<PathBuf>) -> Self {
        Self {
            root: repo.into().join(".elastic").join("deps"),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn write(&self, marker: &DependencyMarker) -> std::io::Result<PathBuf> {
        fs::create_dir_all(&self.root)?;
        let path = self
            .root
            .join(safe_package_file_name(&marker.name, &marker.version));
        fs::write(&path, serde_json::to_vec_pretty(marker)?)?;
        Ok(path)
    }

    pub fn remove(&self, name: &str, version: &str) -> std::io::Result<bool> {
        let path = self.root.join(safe_package_file_name(name, version));
        match fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub fn list(&self) -> std::io::Result<Vec<DependencyMarker>> {
        if !self.root.exists() {
            return Ok(Vec::new());
        }
        let mut markers = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let text = fs::read_to_string(entry.path())?;
            let marker: DependencyMarker = serde_json::from_str(&text)?;
            markers.push(marker);
        }
        markers
            .sort_by(|left, right| (&left.name, &left.version).cmp(&(&right.name, &right.version)));
        Ok(markers)
    }

    pub fn clear(&self) -> std::io::Result<()> {
        if self.root.exists() {
            fs::remove_dir_all(&self.root)?;
        }
        Ok(())
    }
}
