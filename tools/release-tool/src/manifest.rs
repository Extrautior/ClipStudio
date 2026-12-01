//! Signed update manifest construction.
//!
//! Field order here is the serialized key order, which keeps the output
//! deterministic: schema, app, version, tag, repository, published, assets.

use std::fs;
use std::path::PathBuf;

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::util;

/// Architecture recorded for every asset.
pub const ARCH: &str = "x64";

/// `update-manifest.json` document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// Always 1 for this format.
    pub schema: u32,
    /// Application identifier, e.g. `noisetoggle`.
    pub app: String,
    /// Version without the `v` prefix.
    pub version: String,
    /// `v` + version.
    pub tag: String,
    /// `owner/name`.
    pub repository: String,
    /// Publication time, RFC 3339 UTC.
    pub published: String,
    /// Listed assets in command-line order.
    pub assets: Vec<ManifestAsset>,
}

/// One asset entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestAsset {
    /// Free-form kind, e.g. `update-installer`.
    pub kind: String,
    /// Recorded architecture (`x64`).
    pub arch: String,
    /// Plain file name.
    pub name: String,
    /// Exact size in bytes.
    pub size: u64,
    /// Lowercase hex SHA-256.
    pub sha256: String,
}

/// A `--asset <kind>=<path>` argument.
#[derive(Clone, Debug)]
pub struct AssetSpec {
    /// Asset kind.
    pub kind: String,
    /// Local file to hash.
    pub path: PathBuf,
}

impl AssetSpec {
    /// Parse `kind=path`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let (kind, path) = text
            .split_once('=')
            .ok_or_else(|| format!("--asset must be KIND=PATH, got {text:?}"))?;
        if kind.is_empty() {
            return Err(format!("empty asset kind in {text:?}"));
        }
        if path.is_empty() {
            return Err(format!("empty asset path in {text:?}"));
        }
        Ok(Self {
            kind: kind.to_owned(),
            path: PathBuf::from(path),
        })
    }
}

fn is_slug(text: &str, extra: &[char]) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
}

fn validate_app(app: &str) -> Result<(), String> {
    if !is_slug(app, &['-', '_']) {
        return Err(format!(
            "invalid --app {app:?}: use ASCII letters, digits, '-' or '_'"
        ));
    }
    Ok(())
}

fn validate_repository(repository: &str) -> Result<(), String> {
    let mut parts = repository.split('/');
    let owner = parts.next().unwrap_or_default();
    let name = parts.next().unwrap_or_default();
    if owner.is_empty() || name.is_empty() || parts.next().is_some() {
        return Err(format!("--repo must be owner/name, got {repository:?}"));
    }
    if !is_slug(owner, &['-']) || !is_slug(name, &['-', '_', '.']) {
        return Err(format!(
            "--repo contains invalid characters: {repository:?}"
        ));
    }
    Ok(())
}

/// Build a manifest from files on disk.
pub fn build(
    app: &str,
    repository: &str,
    version: &str,
    assets: &[AssetSpec],
    published: &str,
) -> Result<Manifest, String> {
    validate_app(app)?;
    validate_repository(repository)?;
    let parsed = Version::parse(version).map_err(|error| format!("invalid --version: {error}"))?;
    if assets.is_empty() {
        return Err("at least one --asset KIND=PATH is required".to_owned());
    }

    let mut entries = Vec::with_capacity(assets.len());
    for spec in assets {
        let metadata = fs::metadata(&spec.path)
            .map_err(|error| format!("cannot stat {}: {error}", spec.path.display()))?;
        if !metadata.is_file() {
            return Err(format!("{} is not a file", spec.path.display()));
        }
        let name = spec
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("{} has no UTF-8 file name", spec.path.display()))?;
        if name.is_empty() || name.contains('/') || name.contains('\\') {
            return Err(format!("invalid asset file name {name:?}"));
        }
        let sha256 = util::sha256_file_hex(&spec.path)?;
        entries.push(ManifestAsset {
            kind: spec.kind.clone(),
            arch: ARCH.to_owned(),
            name: name.to_owned(),
            size: metadata.len(),
            sha256,
        });
    }

    Ok(Manifest {
        schema: 1,
        app: app.to_owned(),
        version: parsed.to_string(),
        tag: format!("v{parsed}"),
        repository: repository.to_owned(),
        published: published.to_owned(),
        assets: entries,
    })
}

impl Manifest {
    /// Two-space pretty JSON with a trailing newline.
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, String> {
        let mut bytes = serde_json::to_vec_pretty(self).map_err(|error| error.to_string())?;
        bytes.push(b'\n');
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_spec_parsing() {
        let spec = AssetSpec::parse("update-installer=Setup.exe").expect("spec");
        assert_eq!(spec.kind, "update-installer");
        assert_eq!(spec.path, PathBuf::from("Setup.exe"));
        assert!(AssetSpec::parse("no-equals").is_err());
        assert!(AssetSpec::parse("=x").is_err());
    }

    #[test]
    fn app_and_repository_validation() {
        assert!(validate_app("clip-studio").is_ok());
        assert!(validate_app("Bad App").is_err());
        assert!(validate_repository("Extrautior/NoiseToggle").is_ok());
        assert!(validate_repository("Extrautior").is_err());
        assert!(validate_repository("a/b/c").is_err());
        assert!(validate_repository("a b/c").is_err());
    }
}
