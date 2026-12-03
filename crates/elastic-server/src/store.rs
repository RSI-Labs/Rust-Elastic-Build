use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use elastic_core::sha256_hex;
use uuid::Uuid;

/// Content-addressed blob store.  Data is written to a temporary file and
/// atomically renamed, so concurrent writers of the same checksum are safe.
#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn open(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join("blobs"))?;
        fs::create_dir_all(root.join("tmp"))?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn relative_path(&self, checksum: &str) -> PathBuf {
        let prefix = checksum.get(0..2).unwrap_or("00");
        self.root.join("blobs").join(prefix).join(checksum)
    }

    pub fn put(&self, bytes: &[u8]) -> std::io::Result<String> {
        let checksum = sha256_hex(bytes);
        let path = self.relative_path(&checksum);
        if path.exists() {
            return Ok(checksum);
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let temp = self.root.join("tmp").join(format!(
            "{}.{}.{}.tmp",
            checksum,
            std::process::id(),
            Uuid::new_v4()
        ));
        {
            let mut file = fs::File::create(&temp)?;
            file.write_all(bytes)?;
            file.sync_all()?;
        }
        match fs::rename(&temp, &path) {
            Ok(()) => {}
            Err(_err) if path.exists() => {
                let _ = fs::remove_file(&temp);
            }
            Err(err) => {
                let _ = fs::remove_file(&temp);
                return Err(err);
            }
        }
        Ok(checksum)
    }

    pub fn get(&self, checksum: &str) -> std::io::Result<Vec<u8>> {
        fs::read(self.relative_path(checksum))
    }

    pub fn contains(&self, checksum: &str) -> bool {
        self.relative_path(checksum).exists()
    }

    pub fn delete(&self, checksum: &str) -> std::io::Result<bool> {
        let path = self.relative_path(checksum);
        match fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub fn size(&self, checksum: &str) -> std::io::Result<u64> {
        Ok(fs::metadata(self.relative_path(checksum))?.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_and_deduplicates_content() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path()).unwrap();
        let checksum = store.put(b"hello").unwrap();
        assert_eq!(checksum, sha256_hex(b"hello"));
        assert_eq!(store.get(&checksum).unwrap(), b"hello");
        assert_eq!(store.put(b"hello").unwrap(), checksum);
        assert!(store.contains(&checksum));
        assert!(store.delete(&checksum).unwrap());
        assert!(!store.contains(&checksum));
    }
}
