use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// `elastic.toml` manifest shipped inside a package source tree.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Manifest {
    #[serde(default)]
    pub package: Option<PackageSection>,
    #[serde(default)]
    pub build: Option<BuildSection>,
    #[serde(default)]
    pub dependencies: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PackageSection {
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BuildSection {
    /// Shell command executed inside the package source directory.
    pub command: String,
    /// Paths (files or directories) relative to the package root.
    #[serde(default)]
    pub outputs: Vec<String>,
    /// Advisory cost used by the cost-aware garbage collector.
    #[serde(default)]
    pub rebuild_cost_ms: Option<u64>,
}

impl Manifest {
    pub fn load(root: &Path) -> crate::Result<Option<Self>> {
        let path = root.join("elastic.toml");
        if !path.exists() {
            return Ok(None);
        }
        let text = fs::read_to_string(&path).map_err(|err| crate::Error::Io(err.to_string()))?;
        Self::parse(&text).map(Some)
    }

    pub fn parse(text: &str) -> crate::Result<Self> {
        toml::from_str(text).map_err(|err| crate::Error::Manifest(err.to_string()))
    }

    pub fn validate(&self) -> crate::Result<()> {
        if let Some(package) = &self.package {
            if package.name.trim().is_empty() || package.version.trim().is_empty() {
                return Err(crate::Error::Manifest(
                    "package name and version must not be empty".into(),
                ));
            }
        }
        if let Some(build) = &self.build {
            if build.command.trim().is_empty() {
                return Err(crate::Error::Manifest(
                    "build.command must not be empty".into(),
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_manifest_with_dependencies() {
        let manifest = Manifest::parse(
            r#"
[package]
name = "demo"
version = "1.2.3"

[build]
command = "sh build.sh"
outputs = ["target/libdemo.a"]
rebuild_cost_ms = 2500

[dependencies]
base = "1.0.0"
"#,
        )
        .unwrap();
        manifest.validate().unwrap();
        let package = manifest.package.unwrap();
        assert_eq!(package.name, "demo");
        assert_eq!(manifest.dependencies["base"], "1.0.0");
        assert_eq!(manifest.build.unwrap().outputs.len(), 1);
    }

    #[test]
    fn missing_manifest_is_none() {
        let temp = tempfile::tempdir().unwrap();
        assert!(Manifest::load(temp.path()).unwrap().is_none());
    }
}
