//! Shared domain types and primitives for the Elastic Build system.
//!
//! The crate deliberately contains no HTTP or database code.  Both the server
//! and the client use these types so that cache keys, module checksums and
//! garbage-collection decisions are computed in exactly one place.

pub mod archive;
pub mod cache;
pub mod checksum;
pub mod error;
pub mod gc;
pub mod manifest;
pub mod model;

pub use error::{Error, Result};

pub use archive::{
    create_bundle_from_paths, create_tar_gz_from_dir, extract_tar_gz, list_bundle_files,
};
pub use cache::{
    artifact_id_for, ArtifactKey, BuildProfile, CacheUnit, Target, DEFAULT_COMPILER_VERSION,
    PORTABLE_ARCH, PORTABLE_OS,
};
pub use checksum::{
    compute_action_key, compute_file_checksum, compute_function_checksum,
    compute_generic_instance_checksum, compute_interface_checksum, compute_module_checksum,
    compute_module_checksum_from_files, sha256_hex,
};
pub use gc::{choose_victims, eligible_for_removal, retention_score, GcCandidate};
pub use manifest::{BuildSection, Manifest, PackageSection};
pub use model::*;

/// Current wall clock in milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Turn a package name/version into a filesystem-safe marker name.
pub fn safe_package_file_name(name: &str, version: &str) -> String {
    let clean = |s: &str| {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+') {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>()
    };
    format!("{}@{}.json", clean(name), clean(version))
}
