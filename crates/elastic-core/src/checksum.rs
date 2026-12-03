use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::cache::{ArtifactKey, BuildProfile, CacheUnit, Target};
use crate::model::ArtifactKind;

/// Directories that never contribute to the checksum of a module.  Build
/// output directories are excluded so that an incremental rebuild does not
/// change the identity of the source module.
pub const IGNORED_DIRS: &[&str] = &[".git", ".elastic", "target", "node_modules"];

pub fn sha256_hex(data: impl AsRef<[u8]>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data.as_ref());
    hex::encode(hasher.finalize())
}

fn hash_str(hasher: &mut Sha256, value: &str) {
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
}

fn hash_bytes(hasher: &mut Sha256, value: &[u8]) {
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value);
}

fn normalize_relative(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn should_ignore_dir(name: &str) -> bool {
    IGNORED_DIRS.iter().any(|ignored| *ignored == name)
}

/// Collect all regular source files below `root`, with slash-normalized
/// paths relative to the root, sorted deterministically.
pub fn collect_module_files(root: &Path) -> crate::Result<Vec<(String, PathBuf)>> {
    let mut result = Vec::new();
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
    {
        let entry = entry.map_err(|err| crate::Error::Io(err.to_string()))?;
        let path = entry.path();
        if path == root {
            continue;
        }
        if entry.file_type().is_dir() {
            if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                if should_ignore_dir(name) {
                    // walkdir cannot prune from an iterator without filter_entry;
                    // skipping each entry below is sufficient and deterministic.
                    continue;
                }
            }
            continue;
        }
        let relative = normalize_relative(path.strip_prefix(root).unwrap_or(path));
        if relative.is_empty() {
            continue;
        }
        if relative
            .split('/')
            .any(|part| should_ignore_dir(part) || part == ".DS_Store")
        {
            continue;
        }
        if entry.file_type().is_symlink() {
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        result.push((relative, path.to_path_buf()));
    }
    result.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(result)
}

/// Hash a module from `(relative file name, contents)` pairs.
pub fn compute_module_checksum_from_files<I, P, B>(files: I) -> crate::Result<String>
where
    I: IntoIterator<Item = (P, B)>,
    P: AsRef<str>,
    B: AsRef<[u8]>,
{
    let mut files: Vec<(String, Vec<u8>)> = files
        .into_iter()
        .map(|(path, contents)| (path.as_ref().to_string(), contents.as_ref().to_vec()))
        .collect();
    files.sort_by(|left, right| left.0.cmp(&right.0));
    let mut hasher = Sha256::new();
    hash_str(&mut hasher, "elastic-module-v1");
    for (path, contents) in files {
        let normalized = path.replace('\\', "/");
        hash_str(&mut hasher, &normalized);
        hash_bytes(&mut hasher, &contents);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Compute the unique checksum of a module: a deterministic hash over every
/// source file name and source file content.
pub fn compute_module_checksum(root: &Path) -> crate::Result<String> {
    let mut files = Vec::new();
    for (relative, path) in collect_module_files(root)? {
        let contents = fs::read(&path).map_err(|err| crate::Error::Io(err.to_string()))?;
        files.push((relative, contents));
    }
    compute_module_checksum_from_files(files)
}

pub fn compute_file_checksum(path: &Path) -> crate::Result<String> {
    let contents = fs::read(path).map_err(|err| crate::Error::Io(err.to_string()))?;
    let mut hasher = Sha256::new();
    hash_str(&mut hasher, "elastic-file-v1");
    hash_bytes(&mut hasher, &contents);
    Ok(hex::encode(hasher.finalize()))
}

/// Checksum of one function body.  Function-level cache entries are
/// independent from the module checksum, which is why the module checksum is
/// only one input and not the key itself.
pub fn compute_function_checksum(module_checksum: &str, signature: &str, body: &str) -> String {
    let mut hasher = Sha256::new();
    hash_str(&mut hasher, "elastic-function-v1");
    hash_str(&mut hasher, module_checksum);
    hash_str(&mut hasher, signature);
    hash_str(&mut hasher, body);
    hex::encode(hasher.finalize())
}

/// Checksum of the public interface of a module.
pub fn compute_interface_checksum(module_checksum: &str, interface: &str) -> String {
    let mut hasher = Sha256::new();
    hash_str(&mut hasher, "elastic-interface-v1");
    hash_str(&mut hasher, module_checksum);
    hash_str(&mut hasher, interface);
    hex::encode(hasher.finalize())
}

/// Checksum of one monomorphized generic instance.
pub fn compute_generic_instance_checksum(base_checksum: &str, type_arguments: &[&str]) -> String {
    let mut hasher = Sha256::new();
    hash_str(&mut hasher, "elastic-generic-instance-v1");
    hash_str(&mut hasher, base_checksum);
    for argument in type_arguments {
        hash_str(&mut hasher, argument);
    }
    hex::encode(hasher.finalize())
}

/// Stable key for a build action.  Two agents asking for the same command,
/// environment, inputs, outputs and target must receive the same key so the
/// global coordinator can deduplicate them.
pub fn compute_action_key(
    command: &str,
    env: &BTreeMap<String, String>,
    inputs: &[String],
    outputs: &[String],
    profile: BuildProfile,
    optimization: u8,
    target: &Target,
) -> String {
    let mut hasher = Sha256::new();
    hash_str(&mut hasher, "elastic-action-v1");
    hash_str(&mut hasher, command);
    for (key, value) in env {
        hash_str(&mut hasher, key);
        hash_str(&mut hasher, value);
    }
    for input in inputs {
        hash_str(&mut hasher, input);
    }
    for output in outputs {
        hash_str(&mut hasher, output);
    }
    hash_str(&mut hasher, profile.as_str());
    hasher.update([optimization]);
    hash_str(&mut hasher, &target.os);
    hash_str(&mut hasher, &target.arch);
    hash_str(&mut hasher, &target.compiler_version);
    hex::encode(hasher.finalize())
}

/// Convenience constructor used by clients that cache fine-grained units.
pub fn cache_key_for(
    unit: CacheUnit,
    namespace: &str,
    hash: &str,
    profile: BuildProfile,
    optimization: u8,
    target: Target,
) -> ArtifactKey {
    ArtifactKey {
        kind: match unit {
            CacheUnit::File => ArtifactKind::File,
            CacheUnit::Function => ArtifactKind::Function,
            CacheUnit::ModuleInterface => ArtifactKind::ModuleInterface,
            CacheUnit::GenericInstance => ArtifactKind::GenericInstance,
            CacheUnit::BuildAction => ArtifactKind::BuildAction,
        },
        module_checksum: hash.to_string(),
        profile,
        optimization,
        target,
        variant: Some(namespace.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_checksum_is_order_independent_and_content_sensitive() {
        let a = compute_module_checksum_from_files(vec![
            ("src/a.rs", b"fn a() {}".to_vec()),
            ("src/b.rs", b"fn b() {}".to_vec()),
        ])
        .unwrap();
        let b = compute_module_checksum_from_files(vec![
            ("src/b.rs", b"fn b() {}".to_vec()),
            ("src/a.rs", b"fn a() {}".to_vec()),
        ])
        .unwrap();
        assert_eq!(a, b);

        let c = compute_module_checksum_from_files(vec![
            ("src/a.rs", b"fn a() { 1 }".to_vec()),
            ("src/b.rs", b"fn b() {}".to_vec()),
        ])
        .unwrap();
        assert_ne!(a, c);
    }

    #[test]
    fn file_name_is_part_of_module_checksum() {
        let a = compute_module_checksum_from_files(vec![("a.rs", b"same".to_vec())]).unwrap();
        let b = compute_module_checksum_from_files(vec![("b.rs", b"same".to_vec())]).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn fine_grained_checksums_are_independent() {
        let temp = tempfile::tempdir().unwrap();
        let file_path = temp.path().join("file.rs");
        std::fs::write(&file_path, "fn main() {}").unwrap();
        let file = compute_file_checksum(&file_path).unwrap();
        let function_a = compute_function_checksum("module", "fn a()", "1");
        let function_b = compute_function_checksum("module", "fn a()", "2");
        let interface = compute_interface_checksum("module", "pub fn a()");
        let generic = compute_generic_instance_checksum("module", &["u32"]);
        assert_ne!(file, function_a);
        assert_ne!(function_a, function_b);
        assert_ne!(function_a, interface);
        assert_ne!(interface, generic);
    }

    #[test]
    fn action_key_changes_with_target_and_command() {
        let env = BTreeMap::from([("A".to_string(), "1".to_string())]);
        let target = Target::new("macos", "aarch64", "latest");
        let key = compute_action_key(
            "cc a.c",
            &env,
            &["a.c".into()],
            &["a.o".into()],
            BuildProfile::Release,
            2,
            &target,
        );
        let other_opt = compute_action_key(
            "cc a.c",
            &env,
            &["a.c".into()],
            &["a.o".into()],
            BuildProfile::Release,
            3,
            &target,
        );
        let other_target = Target::new("linux", "x86_64", "latest");
        let key2 = compute_action_key(
            "cc a.c",
            &env,
            &["a.c".into()],
            &["a.o".into()],
            BuildProfile::Release,
            2,
            &other_target,
        );
        let debug_key = compute_action_key(
            "cc a.c",
            &env,
            &["a.c".into()],
            &["a.o".into()],
            BuildProfile::Debug,
            2,
            &target,
        );
        assert_ne!(key, other_opt);
        assert_ne!(key, key2);
        assert_ne!(key, debug_key);
        assert_eq!(key.len(), 64);
    }

    #[test]
    fn directory_checksum_ignores_build_directories() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("main.c"), "int main() {}").unwrap();
        let first = compute_module_checksum(temp.path()).unwrap();
        std::fs::create_dir_all(temp.path().join("target/debug")).unwrap();
        std::fs::write(temp.path().join("target/debug/out.o"), "binary").unwrap();
        let second = compute_module_checksum(temp.path()).unwrap();
        assert_eq!(first, second);
    }
}
