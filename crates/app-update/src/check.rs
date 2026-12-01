//! Release discovery and validation.

use semver::Version;
use serde::Deserialize;

use crate::config::UpdaterConfig;
use crate::error::{Result, UpdateError};
use crate::net::{self, FetchOutcome};
use crate::state::State;
use crate::status::{CheckOutcome, ReleaseInfo};
use crate::timeutil;
use crate::verify;
use crate::{
    MANIFEST_ASSET, MANIFEST_SIGNATURE_ASSET, MAX_MANIFEST_BYTES, MAX_NOTES_BYTES,
    MAX_PACKAGE_BYTES, MAX_RELEASE_JSON,
};

#[derive(Deserialize)]
struct ReleaseJson {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<ReleaseAssetJson>,
}

#[derive(Deserialize)]
struct ReleaseAssetJson {
    name: String,
    #[serde(default)]
    size: u64,
}

#[derive(Deserialize)]
struct Manifest {
    schema: u32,
    app: String,
    version: String,
    tag: String,
    repository: String,
    #[serde(default)]
    published: Option<String>,
    assets: Vec<ManifestAsset>,
}

#[derive(Deserialize)]
struct ManifestAsset {
    kind: String,
    arch: String,
    name: String,
    size: u64,
    sha256: String,
}

/// Check GitHub for a newer release and validate it end to end.
///
/// `force` bypasses the failure backoff (manual "Check for updates"), but a
/// rate-limit backoff always wins. On failure `state` records a persistent
/// exponential backoff (1h, 2h, ... capped at 24h) and is saved to disk.
pub fn check_latest(cfg: &UpdaterConfig, state: &mut State, force: bool) -> Result<CheckOutcome> {
    let now = timeutil::now_epoch();

    if let Some(retry_at) = state.retry_at_epoch()
        && retry_at > now
        && (!force || state.retry_is_ratelimit)
    {
        return Ok(CheckOutcome::Deferred {
            until: timeutil::format_rfc3339(retry_at),
        });
    }

    match run_check(cfg, state, now) {
        Ok(outcome) => {
            let _ = state.save(&cfg.state_dir);
            Ok(outcome)
        }
        Err(error) => {
            // Never let a cached ETag hide a release that failed validation.
            state.etag = None;
            state.mark_failure(now);
            let _ = state.save(&cfg.state_dir);
            Err(error)
        }
    }
}

fn run_check(cfg: &UpdaterConfig, state: &mut State, now: i64) -> Result<CheckOutcome> {
    let client = net::metadata_client()?;
    let fetched = net::get_with_retries(
        &client,
        &cfg.api_url(),
        &cfg.user_agent(),
        state.etag.as_deref(),
        MAX_RELEASE_JSON,
        2,
    )?;

    let (body, etag) = match fetched {
        FetchOutcome::NotModified { etag } => {
            state.mark_success(now);
            if etag.is_some() {
                state.etag = etag;
            }
            return Ok(CheckOutcome::NotModified {
                checked_at: checked_at(state),
            });
        }
        FetchOutcome::RateLimited { until } => {
            state.mark_rate_limited(until);
            return Ok(CheckOutcome::Deferred {
                until: timeutil::format_rfc3339(until),
            });
        }
        FetchOutcome::Status(code) => {
            return Err(UpdateError::http(format!(
                "GitHub API returned HTTP {code}"
            )));
        }
        FetchOutcome::Ok { body, etag } => (body, etag),
    };

    let release: ReleaseJson = serde_json::from_slice(&body)?;
    if release.draft || release.prerelease {
        return Err(UpdateError::protocol(
            "release is flagged as draft or prerelease",
        ));
    }

    let version = parse_release_version(&release.tag_name)?;
    if version <= cfg.current_version {
        state.mark_success(now);
        state.etag = etag;
        state.cached_latest = None;
        return Ok(CheckOutcome::UpToDate {
            checked_at: checked_at(state),
        });
    }

    let releases_prefix = format!("https://github.com/{}/{}/releases/", cfg.owner, cfg.repo);
    if !release.html_url.starts_with(&releases_prefix) {
        return Err(UpdateError::protocol(format!(
            "release html_url {:?} does not belong to this repository",
            release.html_url
        )));
    }

    require_single_asset(&release, MANIFEST_ASSET)?;
    require_single_asset(&release, MANIFEST_SIGNATURE_ASSET)?;
    for asset in &release.assets {
        if (asset.name == MANIFEST_ASSET || asset.name == MANIFEST_SIGNATURE_ASSET)
            && asset.size > MAX_MANIFEST_BYTES
        {
            return Err(UpdateError::oversize(format!(
                "{} is larger than {MAX_MANIFEST_BYTES} bytes",
                asset.name
            )));
        }
    }

    let manifest_bytes = match fetch_asset(
        &client,
        &cfg.download_url(&release.tag_name, MANIFEST_ASSET),
        &cfg.user_agent(),
    )? {
        AssetFetch::Bytes(bytes) => bytes,
        AssetFetch::RateLimited(until) => {
            state.mark_rate_limited(until);
            return Ok(CheckOutcome::Deferred {
                until: timeutil::format_rfc3339(until),
            });
        }
    };
    let signature_bytes = match fetch_asset(
        &client,
        &cfg.download_url(&release.tag_name, MANIFEST_SIGNATURE_ASSET),
        &cfg.user_agent(),
    )? {
        AssetFetch::Bytes(bytes) => bytes,
        AssetFetch::RateLimited(until) => {
            state.mark_rate_limited(until);
            return Ok(CheckOutcome::Deferred {
                until: timeutil::format_rfc3339(until),
            });
        }
    };
    let signature_text = std::str::from_utf8(&signature_bytes)
        .map_err(|_| UpdateError::protocol("manifest signature is not valid UTF-8"))?;

    // Signature first, parse second.
    verify::verify_manifest_signature(cfg.public_key_b64, &manifest_bytes, signature_text)?;

    let manifest: Manifest = serde_json::from_slice(&manifest_bytes)?;
    let info = validate_manifest(cfg, &release, &version, &manifest)?;

    state.mark_success(now);
    state.etag = etag;
    state.cached_latest = Some(info.clone());
    Ok(CheckOutcome::Available(info))
}

enum AssetFetch {
    Bytes(Vec<u8>),
    RateLimited(i64),
}

fn fetch_asset(
    client: &reqwest::blocking::Client,
    url: &str,
    user_agent: &str,
) -> Result<AssetFetch> {
    match net::get_with_retries(client, url, user_agent, None, MAX_MANIFEST_BYTES, 2)? {
        FetchOutcome::Ok { body, .. } => Ok(AssetFetch::Bytes(body)),
        FetchOutcome::NotModified { .. } => Err(UpdateError::protocol(
            "release asset unexpectedly answered 304",
        )),
        FetchOutcome::RateLimited { until } => Ok(AssetFetch::RateLimited(until)),
        FetchOutcome::Status(code) => Err(UpdateError::http(format!(
            "downloading {url} returned HTTP {code}"
        ))),
    }
}

fn require_single_asset(release: &ReleaseJson, name: &str) -> Result<()> {
    let count = release
        .assets
        .iter()
        .filter(|asset| asset.name == name)
        .count();
    if count != 1 {
        return Err(UpdateError::protocol(format!(
            "release must contain exactly one {name} asset (found {count})"
        )));
    }
    Ok(())
}

fn checked_at(state: &State) -> String {
    state.last_check_utc.clone().unwrap_or_default()
}

fn parse_release_version(tag: &str) -> Result<Version> {
    let trimmed = tag.strip_prefix('v').unwrap_or(tag);
    let version = Version::parse(trimmed)
        .map_err(|error| UpdateError::protocol(format!("invalid version {tag:?}: {error}")))?;
    if !version.pre.is_empty() || !version.build.is_empty() {
        return Err(UpdateError::protocol(
            "prerelease and build-metadata versions are not accepted",
        ));
    }
    Ok(version)
}

fn validate_manifest(
    cfg: &UpdaterConfig,
    release: &ReleaseJson,
    version: &Version,
    manifest: &Manifest,
) -> Result<ReleaseInfo> {
    if manifest.schema != 1 {
        return Err(UpdateError::protocol(format!(
            "unsupported manifest schema {}",
            manifest.schema
        )));
    }
    if manifest.app != cfg.app_id {
        return Err(UpdateError::protocol(format!(
            "manifest app {:?} does not match {:?}",
            manifest.app, cfg.app_id
        )));
    }
    if manifest.repository != cfg.expected_repository() {
        return Err(UpdateError::protocol(format!(
            "manifest repository {:?} does not match {:?}",
            manifest.repository,
            cfg.expected_repository()
        )));
    }
    if manifest.tag != release.tag_name {
        return Err(UpdateError::protocol(format!(
            "manifest tag {:?} does not match release tag {:?}",
            manifest.tag, release.tag_name
        )));
    }
    let declared = parse_release_version(&manifest.version)?;
    if declared != *version {
        return Err(UpdateError::protocol(format!(
            "manifest version {declared} does not match release version {version}"
        )));
    }

    let installers: Vec<&ManifestAsset> = manifest
        .assets
        .iter()
        .filter(|asset| asset.kind == "update-installer")
        .collect();
    if installers.len() != 1 {
        return Err(UpdateError::protocol(format!(
            "manifest must list exactly one update-installer asset (found {})",
            installers.len()
        )));
    }
    let asset = installers[0];

    let expected_name = (cfg.update_asset)(version);
    if asset.name != expected_name {
        return Err(UpdateError::protocol(format!(
            "manifest update-installer name {:?} does not match expected {expected_name:?}",
            asset.name
        )));
    }
    if asset.name.is_empty() || asset.name.contains('/') || asset.name.contains('\\') {
        return Err(UpdateError::protocol(
            "manifest asset name must be a plain file name",
        ));
    }
    if asset.arch != "x64" {
        return Err(UpdateError::protocol(format!(
            "unsupported architecture {:?}",
            asset.arch
        )));
    }
    if asset.size > MAX_PACKAGE_BYTES {
        return Err(UpdateError::oversize(format!(
            "asset size {} exceeds the {MAX_PACKAGE_BYTES} byte cap",
            asset.size
        )));
    }
    if !verify::is_lower_hex_64(&asset.sha256) {
        return Err(UpdateError::protocol(
            "asset sha256 must be 64 lowercase hex characters",
        ));
    }

    let published = manifest
        .published
        .clone()
        .or_else(|| release.published_at.clone())
        .unwrap_or_default();

    Ok(ReleaseInfo {
        version: version.clone(),
        tag: release.tag_name.clone(),
        notes: truncate_notes(release.body.as_deref().unwrap_or("")),
        html_url: release.html_url.clone(),
        published,
        asset_name: asset.name.clone(),
        size: asset.size,
        sha256: asset.sha256.clone(),
    })
}

fn truncate_notes(text: &str) -> String {
    if text.len() <= MAX_NOTES_BYTES {
        return text.to_owned();
    }
    const SUFFIX: &str = "\n… (truncated)";
    let mut end = MAX_NOTES_BYTES.saturating_sub(SUFFIX.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut output = text[..end].to_owned();
    output.push_str(SUFFIX);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_are_truncated_on_char_boundary() {
        let long = "ä".repeat(MAX_NOTES_BYTES);
        let notes = truncate_notes(&long);
        assert!(notes.len() <= MAX_NOTES_BYTES);
        assert!(notes.ends_with("(truncated)"));
        assert!(std::str::from_utf8(notes.as_bytes()).is_ok());
    }

    #[test]
    fn prerelease_versions_are_rejected() {
        assert!(parse_release_version("v1.2.0-beta.1").is_err());
        assert!(parse_release_version("v1.2.0+build").is_err());
        assert_eq!(
            parse_release_version("v1.2.0").expect("valid"),
            Version::new(1, 2, 0)
        );
    }
}
