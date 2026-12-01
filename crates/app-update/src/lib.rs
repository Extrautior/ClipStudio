//! `app-update` — a small signed-update client for Windows-first desktop apps.
//!
//! The client talks to the GitHub Releases API, verifies an Ed25519-signed
//! `update-manifest.json`, downloads the package named by that manifest and
//! exposes a background controller that never installs anything by itself.
//!
//! See `README.md` for the API overview and the threat model.

// The only `unsafe` block in this crate is the Win32 process-liveness probe in
// `install.rs`; everything else is safe Rust.

mod check;
mod config;
mod controller;
mod download;
mod error;
mod install;
mod net;
mod state;
mod status;
mod timeutil;
mod verify;

#[cfg(all(test, feature = "test-endpoints"))]
mod tests;

pub use check::check_latest;
pub use config::{InstallMode, Preferences, UpdaterConfig};
pub use controller::{ChangeCallback, Schedule, UpdateController};
pub use download::{clean_partials, download_verified};
pub use error::{ErrorKind, Result, UpdateError};
pub use install::launch_installer;
pub use net::redirect_target_allowed;
pub use state::State;
pub use status::{CheckOutcome, ReleaseInfo, UpdateStatus};
pub use verify::verify_package;

#[cfg(feature = "test-endpoints")]
pub use config::{TestEndpointGuard, set_test_endpoints};

/// The name of the manifest asset inside every release.
pub const MANIFEST_ASSET: &str = "update-manifest.json";
/// The name of the detached signature asset inside every release.
pub const MANIFEST_SIGNATURE_ASSET: &str = "update-manifest.json.sig";
/// Maximum accepted size of the release JSON document.
pub const MAX_RELEASE_JSON: u64 = 1024 * 1024;
/// Maximum accepted size of the manifest or its signature.
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
/// Maximum accepted size of a downloaded update package.
pub const MAX_PACKAGE_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum accepted length of release notes (displayed as plain text).
pub const MAX_NOTES_BYTES: usize = 8 * 1024;
