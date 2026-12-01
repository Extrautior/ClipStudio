use std::path::PathBuf;

use semver::Version;
use serde::{Deserialize, Serialize};

/// Static configuration for one application's updater.
///
/// `update_asset` receives the parsed release version and must return the
/// exact file name of that release's `update-installer` asset.
#[derive(Clone, Debug)]
pub struct UpdaterConfig {
    /// Manifest `app` identifier, e.g. `"noisetoggle"`.
    pub app_id: &'static str,
    /// Display name used in the `User-Agent`, e.g. `"NoiseToggle"`.
    pub app_name: &'static str,
    /// GitHub repository owner.
    pub owner: &'static str,
    /// GitHub repository name.
    pub repo: &'static str,
    /// Currently installed version.
    pub current_version: Version,
    /// Base64-encoded 32-byte Ed25519 public key embedded in the app.
    pub public_key_b64: &'static str,
    /// Maps a release version to the expected `update-installer` asset name.
    pub update_asset: fn(&Version) -> String,
    /// Directory where updater state, downloads and the install lock live.
    pub state_dir: PathBuf,
}

impl UpdaterConfig {
    /// URL of the GitHub "latest release" API endpoint.
    pub fn api_url(&self) -> String {
        if let Some((api, _)) = endpoint_override() {
            return format!(
                "{}/repos/{}/{}/releases/latest",
                api.trim_end_matches('/'),
                self.owner,
                self.repo
            );
        }
        format!(
            "https://api.github.com/repos/{}/{}/releases/latest",
            self.owner, self.repo
        )
    }

    /// Download URL for an asset of a release, constructed from configuration.
    ///
    /// The URL is never taken from release JSON.
    pub fn download_url(&self, tag: &str, name: &str) -> String {
        if let Some((_, download)) = endpoint_override() {
            return format!("{}/{}/{}", download.trim_end_matches('/'), tag, name);
        }
        format!(
            "https://github.com/{}/{}/releases/download/{}/{}",
            self.owner, self.repo, tag, name
        )
    }

    /// `User-Agent` sent on every request.
    pub fn user_agent(&self) -> String {
        format!("{}-Updater/{}", self.app_name, self.current_version)
    }

    /// Expected `owner/repo` string inside the manifest.
    pub fn expected_repository(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }

    /// Root of the state directory.
    pub fn state_dir(&self) -> &std::path::Path {
        &self.state_dir
    }

    /// Directory that holds verified packages and partial downloads.
    pub fn downloads_dir(&self) -> PathBuf {
        self.state_dir.join("downloads")
    }

    /// Persisted state file path.
    pub fn state_file(&self) -> PathBuf {
        self.state_dir.join("update-state.json")
    }

    /// Install-lock file path.
    pub fn install_lock_file(&self) -> PathBuf {
        self.state_dir.join("install.lock")
    }
}

/// When a staged update may be installed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallMode {
    /// Install as soon as the host considers it safe.
    #[default]
    Automatic,
    /// Ask the user before installing.
    Ask,
}

/// Per-application updater preferences. Background traffic stops entirely
/// when `auto_check` is false.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    /// Run scheduled checks in the background.
    pub auto_check: bool,
    /// Download an available update without asking.
    pub auto_download: bool,
    /// Install policy hint for the host application.
    pub install_mode: InstallMode,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            auto_check: true,
            auto_download: true,
            install_mode: InstallMode::Automatic,
        }
    }
}

#[cfg(feature = "test-endpoints")]
mod test_endpoints {
    use std::sync::{Mutex, MutexGuard};

    #[derive(Clone, Debug)]
    pub(crate) struct Overrides {
        pub api_base: String,
        pub download_base: String,
    }

    static LOCK: Mutex<()> = Mutex::new(());
    static OVERRIDES: Mutex<Option<Overrides>> = Mutex::new(None);

    fn overrides() -> &'static Mutex<Option<Overrides>> {
        &OVERRIDES
    }

    fn recover<T>(result: std::sync::LockResult<T>) -> T {
        result.unwrap_or_else(|poison| poison.into_inner())
    }

    /// Guard returned by [`super::set_test_endpoints`]. Clears the override on drop.
    #[must_use = "the override is cleared when the guard is dropped"]
    pub struct TestEndpointGuard {
        _guard: MutexGuard<'static, ()>,
    }

    /// Point the updater at local test servers. Only compiled with the
    /// `test-endpoints` feature; never enable that feature in release builds.
    pub fn set_test_endpoints(api_base: String, download_base: String) -> TestEndpointGuard {
        let guard = recover(LOCK.lock());
        *recover(overrides().lock()) = Some(Overrides {
            api_base,
            download_base,
        });
        TestEndpointGuard { _guard: guard }
    }

    impl Drop for TestEndpointGuard {
        fn drop(&mut self) {
            *recover(overrides().lock()) = None;
        }
    }

    pub(crate) fn current() -> Option<(String, String)> {
        recover(overrides().lock())
            .clone()
            .map(|value| (value.api_base, value.download_base))
    }
}

#[cfg(feature = "test-endpoints")]
pub(crate) use test_endpoints::current as endpoint_override;
#[cfg(feature = "test-endpoints")]
pub use test_endpoints::{TestEndpointGuard, set_test_endpoints};

#[cfg(not(feature = "test-endpoints"))]
pub(crate) fn endpoint_override() -> Option<(String, String)> {
    None
}
