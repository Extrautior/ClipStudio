use std::path::PathBuf;

use semver::Version;
use serde::{Deserialize, Serialize};

/// A validated available release, ready for display or download.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReleaseInfo {
    /// Parsed version (no prerelease or build metadata).
    pub version: Version,
    /// Release tag, e.g. `v1.2.0`.
    pub tag: String,
    /// Release body as plain text, truncated to 8 KiB.
    pub notes: String,
    /// Release page URL; always verified to point at this repository.
    pub html_url: String,
    /// Publication timestamp as supplied by the manifest (RFC 3339).
    pub published: String,
    /// File name of the `update-installer` asset.
    pub asset_name: String,
    /// Exact size of that asset in bytes.
    pub size: u64,
    /// Lowercase hex SHA-256 of that asset.
    pub sha256: String,
}

/// Snapshot of the updater state, safe to hand to a UI thread.
#[derive(Clone, Debug, PartialEq)]
pub enum UpdateStatus {
    /// Nothing has happened yet.
    Idle,
    /// A check is in flight.
    Checking,
    /// The installed version is current.
    UpToDate {
        /// RFC 3339 timestamp of the check.
        checked_at: String,
    },
    /// A newer version is available.
    Available(ReleaseInfo),
    /// Download in progress.
    Downloading {
        /// Bytes written so far.
        received: u64,
        /// Expected total size.
        total: u64,
    },
    /// A verified package is staged and may be installed by the host.
    Ready(ReleaseInfo, PathBuf),
    /// The host reported that installation started.
    Installing,
    /// Something failed. `retry_at` is set when a retry is scheduled.
    Error {
        /// Human-readable failure description.
        message: String,
        /// RFC 3339 timestamp of the scheduled retry, if any.
        retry_at: Option<String>,
    },
    /// Background checks are disabled by preferences.
    Disabled,
}

/// Result of a single low-level check.
#[derive(Clone, Debug, PartialEq)]
pub enum CheckOutcome {
    /// Installed version is current (or newer).
    UpToDate {
        /// RFC 3339 timestamp of the check.
        checked_at: String,
    },
    /// A newer, fully validated release is available.
    Available(ReleaseInfo),
    /// The server answered `304 Not Modified`.
    NotModified {
        /// RFC 3339 timestamp of the check.
        checked_at: String,
    },
    /// A persisted backoff prevents the check; do not hit the network.
    Deferred {
        /// RFC 3339 timestamp of the scheduled retry.
        until: String,
    },
}
