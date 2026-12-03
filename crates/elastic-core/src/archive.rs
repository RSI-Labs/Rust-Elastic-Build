use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use tar::{Archive, Builder, Header};

use crate::checksum::collect_module_files;

fn io_error(context: &str, err: impl std::fmt::Display) -> crate::Error {
    crate::Error::Io(format!("{context}: {err}"))
}

fn validate_relative(path: &Path) -> crate::Result<()> {
    if path.is_absolute() {
        return Err(crate::Error::InvalidInput(format!(
            "absolute path is not allowed in archive: {}",
            path.display()
        )));
    }
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            _ => {
                return Err(crate::Error::InvalidInput(format!(
                    "unsafe path in archive: {}",
                    path.display()
                )))
            }
        }
    }
    Ok(())
}

fn append_file<W: Write>(builder: &mut Builder<W>, path: &Path, name: &str) -> crate::Result<()> {
    let metadata = fs::metadata(path).map_err(|err| io_error("read metadata", err))?;
    if !metadata.is_file() {
        return Ok(());
    }
    let mut file = fs::File::open(path).map_err(|err| io_error("open file", err))?;
    let mut contents = Vec::new();
    file.read_to_end(&mut contents)
        .map_err(|err| io_error("read file", err))?;
    let mut header = Header::new_gnu();
    header.set_size(contents.len() as u64);
    let mode = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            metadata.mode() & 0o777
        }
        #[cfg(not(unix))]
        {
            0o644
        }
    };
    header.set_mode(mode);
    header.set_mtime(0);
    header.set_cksum();
    builder
        .append_data(&mut header, name, Cursor::new(contents))
        .map_err(|err| io_error("append tar entry", err))?;
    Ok(())
}

/// Pack a source directory into a deterministic `.tar.gz`.
pub fn create_tar_gz_from_dir(root: &Path) -> crate::Result<Vec<u8>> {
    if !root.is_dir() {
        return Err(crate::Error::InvalidInput(format!(
            "source directory does not exist: {}",
            root.display()
        )));
    }
    let files = collect_module_files(root)?;
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = Builder::new(encoder);
    for (relative, path) in files {
        append_file(&mut builder, &path, &relative)?;
    }
    let encoder = builder
        .into_inner()
        .map_err(|err| io_error("finish tar", err))?;
    encoder.finish().map_err(|err| io_error("finish gzip", err))
}

/// Safely extract a `.tar.gz` into `destination`.  Only regular files and
/// directories are accepted; links and path traversal are rejected.
pub fn extract_tar_gz(bytes: &[u8], destination: &Path) -> crate::Result<Vec<String>> {
    fs::create_dir_all(destination).map_err(|err| io_error("create destination", err))?;
    let decoder = GzDecoder::new(Cursor::new(bytes));
    let mut archive = Archive::new(decoder);
    let mut extracted = Vec::new();
    for entry in archive
        .entries()
        .map_err(|err| io_error("read archive", err))?
    {
        let mut entry = entry.map_err(|err| io_error("read archive entry", err))?;
        let entry_type = entry.header().entry_type();
        let path = entry
            .path()
            .map_err(|err| io_error("read archive path", err))?
            .into_owned();
        validate_relative(&path)?;
        if entry_type.is_dir() {
            fs::create_dir_all(destination.join(&path))
                .map_err(|err| io_error("create directory", err))?;
            continue;
        }
        if !entry_type.is_file() {
            return Err(crate::Error::InvalidInput(format!(
                "unsupported archive entry type for {}",
                path.display()
            )));
        }
        let target = destination.join(&path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| io_error("create parent", err))?;
        }
        let mut output = fs::File::create(&target).map_err(|err| io_error("create file", err))?;
        std::io::copy(&mut entry, &mut output).map_err(|err| io_error("extract file", err))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(mode) = entry.header().mode() {
                let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode & 0o777));
            }
        }
        extracted.push(path.to_string_lossy().replace('\\', "/"));
    }
    extracted.sort();
    Ok(extracted)
}

fn collect_output_files(
    base: &Path,
    relative: &Path,
    result: &mut Vec<(String, PathBuf)>,
) -> crate::Result<()> {
    validate_relative(relative)?;
    let absolute = base.join(relative);
    if !absolute.exists() {
        return Err(crate::Error::InvalidInput(format!(
            "declared build output does not exist: {}",
            relative.display()
        )));
    }
    if absolute.is_file() {
        let name = relative.to_string_lossy().replace('\\', "/");
        result.push((name, absolute));
        return Ok(());
    }
    if absolute.is_dir() {
        for entry in walkdir::WalkDir::new(&absolute)
            .follow_links(false)
            .sort_by_file_name()
        {
            let entry = entry.map_err(|err| crate::Error::Io(err.to_string()))?;
            if !entry.file_type().is_file() {
                continue;
            }
            let rel = entry
                .path()
                .strip_prefix(base)
                .map_err(|err| crate::Error::Io(err.to_string()))?;
            let name = rel.to_string_lossy().replace('\\', "/");
            result.push((name, entry.path().to_path_buf()));
        }
        return Ok(());
    }
    Err(crate::Error::InvalidInput(format!(
        "unsupported build output: {}",
        relative.display()
    )))
}

/// Bundle a list of build outputs (files or directories relative to `base`)
/// into a `.tar.gz`.  The archive keeps the paths relative to `base`.
pub fn create_bundle_from_paths(base: &Path, paths: &[String]) -> crate::Result<Vec<u8>> {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for path in paths {
        let relative = Path::new(path);
        collect_output_files(base, relative, &mut files)?;
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    files.dedup_by(|left, right| left.0 == right.0);
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let mut builder = Builder::new(encoder);
    for (name, path) in files {
        append_file(&mut builder, &path, &name)?;
    }
    let encoder = builder
        .into_inner()
        .map_err(|err| io_error("finish tar", err))?;
    encoder.finish().map_err(|err| io_error("finish gzip", err))
}

/// List the regular file names inside a bundle without writing it to disk.
pub fn list_bundle_files(bytes: &[u8]) -> crate::Result<Vec<String>> {
    let decoder = GzDecoder::new(Cursor::new(bytes));
    let mut archive = Archive::new(decoder);
    let mut result = Vec::new();
    for entry in archive
        .entries()
        .map_err(|err| io_error("read archive", err))?
    {
        let entry = entry.map_err(|err| io_error("read archive entry", err))?;
        if entry.header().entry_type().is_file() {
            let path = entry
                .path()
                .map_err(|err| io_error("read archive path", err))?;
            validate_relative(&path)?;
            result.push(path.to_string_lossy().replace('\\', "/"));
        }
    }
    result.sort();
    Ok(result)
}

/// Make an empty but valid tar.gz archive.
pub fn empty_bundle() -> crate::Result<Vec<u8>> {
    let encoder = GzEncoder::new(Vec::new(), Compression::default());
    let builder = Builder::new(encoder);
    let encoder = builder
        .into_inner()
        .map_err(|err| io_error("finish tar", err))?;
    encoder.finish().map_err(|err| io_error("finish gzip", err))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checksum::IGNORED_DIRS;

    #[test]
    fn archive_round_trip_and_safe_extract() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("src")).unwrap();
        fs::write(source.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(source.join("README.md"), "hello").unwrap();
        let archive = create_tar_gz_from_dir(&source).unwrap();
        let destination = temp.path().join("out");
        let files = extract_tar_gz(&archive, &destination).unwrap();
        assert_eq!(files, vec!["README.md", "src/main.rs"]);
        assert_eq!(
            fs::read_to_string(destination.join("src/main.rs")).unwrap(),
            "fn main() {}"
        );
    }

    #[test]
    fn bundle_preserves_output_paths() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("target/lib")).unwrap();
        fs::write(temp.path().join("target/lib/a.a"), "binary").unwrap();
        fs::write(temp.path().join("target/b.bin"), "bin").unwrap();
        let bundle = create_bundle_from_paths(
            temp.path(),
            &["target/lib".to_string(), "target/b.bin".to_string()],
        )
        .unwrap();
        let names = list_bundle_files(&bundle).unwrap();
        assert_eq!(names, vec!["target/b.bin", "target/lib/a.a"]);
    }

    #[test]
    fn rejects_traversal_entries() {
        assert!(validate_relative(Path::new("../escape")).is_err());
        assert!(validate_relative(Path::new("/absolute")).is_err());
        assert!(validate_relative(Path::new("safe/path.txt")).is_ok());
    }

    #[test]
    fn ignored_dirs_are_not_in_source_archive() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("a.c"), "int a;").unwrap();
        fs::create_dir_all(temp.path().join(IGNORED_DIRS[0])).unwrap();
        fs::write(temp.path().join(IGNORED_DIRS[0]).join("secret"), "x").unwrap();
        let archive = create_tar_gz_from_dir(temp.path()).unwrap();
        let names = list_bundle_files(&archive).unwrap();
        assert_eq!(names, vec!["a.c"]);
    }
}
