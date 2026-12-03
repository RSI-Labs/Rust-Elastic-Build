use std::fmt;

use serde::{Deserialize, Serialize};

use crate::checksum::sha256_hex;
use crate::model::ArtifactKind;

pub const DEFAULT_COMPILER_VERSION: &str = "latest";

/// Whether compiled artifacts were produced with a debug or release profile.
///
/// This is intentionally separate from `optimization`: the profile also
/// controls debug assertions, debug info, abort/trap behaviour and other
/// compiler settings.  It is part of every artifact/action cache key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildProfile {
    Debug,
    #[default]
    Release,
}

impl BuildProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Release => "release",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "debug" => Some(Self::Debug),
            "release" => Some(Self::Release),
            _ => None,
        }
    }
}

impl fmt::Display for BuildProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}
/// Source artifacts do not belong to a concrete machine.
pub const PORTABLE_OS: &str = "any";
pub const PORTABLE_ARCH: &str = "any";

/// Operating system, CPU architecture and compiler version a binary was
/// produced for.  All three are part of the cache key.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Target {
    pub os: String,
    pub arch: String,
    pub compiler_version: String,
}

impl Target {
    pub fn new(
        os: impl Into<String>,
        arch: impl Into<String>,
        compiler_version: impl Into<String>,
    ) -> Self {
        Self {
            os: os.into(),
            arch: arch.into(),
            compiler_version: compiler_version.into(),
        }
    }

    /// The machine the server/client is currently running on.
    pub fn local() -> Self {
        Self::new(
            std::env::consts::OS,
            std::env::consts::ARCH,
            DEFAULT_COMPILER_VERSION,
        )
    }

    /// Platform-independent target used for source artifacts.
    pub fn portable() -> Self {
        Self::new(PORTABLE_OS, PORTABLE_ARCH, DEFAULT_COMPILER_VERSION)
    }

    pub fn is_portable(&self) -> bool {
        self.os == PORTABLE_OS && self.arch == PORTABLE_ARCH
    }

    pub fn matches_platform(&self, other: &Self) -> bool {
        self.os == other.os
            && self.arch == other.arch
            && self.compiler_version == other.compiler_version
    }
}

impl Default for Target {
    fn default() -> Self {
        Self::local()
    }
}

impl fmt::Display for Target {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}-{}-{}",
            self.os, self.arch, self.compiler_version
        )
    }
}

/// Granularity of an independently cached compiler unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheUnit {
    File,
    Function,
    ModuleInterface,
    GenericInstance,
    BuildAction,
}

impl CacheUnit {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Function => "function",
            Self::ModuleInterface => "module_interface",
            Self::GenericInstance => "generic_instance",
            Self::BuildAction => "build_action",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "file" => Self::File,
            "function" => Self::Function,
            "module_interface" | "interface" => Self::ModuleInterface,
            "generic_instance" | "generic" => Self::GenericInstance,
            "build_action" | "action" => Self::BuildAction,
            _ => return None,
        })
    }

    pub fn artifact_kind(self) -> ArtifactKind {
        match self {
            Self::File => ArtifactKind::File,
            Self::Function => ArtifactKind::Function,
            Self::ModuleInterface => ArtifactKind::ModuleInterface,
            Self::GenericInstance => ArtifactKind::GenericInstance,
            Self::BuildAction => ArtifactKind::BuildAction,
        }
    }
}

/// Deterministic identity of one cache entry.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ArtifactKey {
    pub kind: ArtifactKind,
    /// Module checksum for package units, content/compiler key for
    /// fine-grained units.
    pub module_checksum: String,
    pub profile: BuildProfile,
    pub optimization: u8,
    pub target: Target,
    pub variant: Option<String>,
}

impl ArtifactKey {
    pub fn new(
        kind: ArtifactKind,
        module_checksum: impl Into<String>,
        profile: BuildProfile,
        optimization: u8,
        target: Target,
        variant: Option<String>,
    ) -> Self {
        Self {
            kind,
            module_checksum: module_checksum.into(),
            profile,
            optimization,
            target,
            variant,
        }
    }

    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut value = String::new();
        value.push_str("elastic-artifact-v1\u{1f}");
        value.push_str(self.kind.as_str());
        value.push('\u{1f}');
        value.push_str(&self.module_checksum);
        value.push('\u{1f}');
        // Source is profile-independent and predates the profile field; keep
        // its canonical identity stable for existing databases.
        if self.kind != ArtifactKind::Source {
            value.push_str(self.profile.as_str());
            value.push('\u{1f}');
        }
        value.push_str(&self.optimization.to_string());
        value.push('\u{1f}');
        value.push_str(&self.target.os);
        value.push('\u{1f}');
        value.push_str(&self.target.arch);
        value.push('\u{1f}');
        value.push_str(&self.target.compiler_version);
        value.push('\u{1f}');
        value.push_str(self.variant.as_deref().unwrap_or(""));
        value.into_bytes()
    }

    pub fn id(&self) -> String {
        sha256_hex(self.canonical_bytes())
    }
}

pub fn artifact_id_for(key: &ArtifactKey) -> String {
    key.id()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifact_id_is_stable_and_platform_sensitive() {
        let key = ArtifactKey::new(
            ArtifactKind::Binary,
            "abc",
            BuildProfile::Release,
            2,
            Target::new("macos", "aarch64", "latest"),
            Some("demo".into()),
        );
        let same = key.clone();
        assert_eq!(key.id(), same.id());

        let mut other = key.clone();
        other.optimization = 3;
        assert_ne!(key.id(), other.id());

        other = key.clone();
        other.profile = BuildProfile::Debug;
        assert_ne!(key.id(), other.id());

        other = key.clone();
        other.target.arch = "x86_64".into();
        assert_ne!(key.id(), other.id());
    }

    #[test]
    fn source_artifacts_are_shared_but_binaries_are_profile_specific() {
        let target = Target::portable();
        let source_release = ArtifactKey::new(
            ArtifactKind::Source,
            "abc",
            BuildProfile::Release,
            0,
            target.clone(),
            Some("package-source".into()),
        );
        let source_debug = ArtifactKey::new(
            ArtifactKind::Source,
            "abc",
            BuildProfile::Debug,
            0,
            target.clone(),
            Some("package-source".into()),
        );
        assert_eq!(source_release.id(), source_debug.id());

        let binary_release = ArtifactKey::new(
            ArtifactKind::Binary,
            "abc",
            BuildProfile::Release,
            3,
            target.clone(),
            Some("package-build".into()),
        );
        let binary_debug = ArtifactKey::new(
            ArtifactKind::Binary,
            "abc",
            BuildProfile::Debug,
            3,
            target,
            Some("package-build".into()),
        );
        assert_ne!(binary_release.id(), binary_debug.id());
    }

    #[test]
    fn portable_target_is_stable() {
        assert!(Target::portable().is_portable());
        assert_eq!(Target::portable().to_string(), "any-any-latest");
    }
}
