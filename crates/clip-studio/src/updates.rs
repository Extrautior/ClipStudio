//! Clip Studio's signed-update integration.
//!
//! The heavy lifting lives in `app-update`; this module only supplies the
//! product identity, the per-user state directory, the persisted preferences
//! file (`Updates/preferences.json`) and the host-side install safety gate.
//!
//! Background checks follow [`Schedule::for_clip_studio`]: a check about 15
//! seconds after the app opens when the last successful check is older than
//! six hours, then every twelve hours while the app stays open. Nothing runs
//! when the app is closed; there is no background service and no scheduled
//! task.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use app_update::{
    ChangeCallback, InstallMode, Preferences, ReleaseInfo, Schedule, UpdateController,
    UpdaterConfig,
};
use semver::Version;

use crate::update_key::UPDATE_PUBLIC_KEY_B64;

/// Manifest application identifier for this product.
pub const APP_ID: &str = "clip-studio";
/// User-Agent display name.
pub const APP_NAME: &str = "NoiseToggle Clip Studio";
/// GitHub repository owner.
pub const OWNER: &str = "Extrautior";
/// GitHub repository name.
pub const REPO: &str = "ClipStudio";
/// Canonical repository URL shown in the UI.
pub const REPOSITORY_URL: &str = "https://github.com/Extrautior/ClipStudio";

/// The installed version, parsed from Cargo metadata at build time.
pub fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("package version is valid semver")
}

/// Exact update-installer asset name for a release.
pub fn update_asset(version: &Version) -> String {
    format!("NoiseToggleClipStudio-{version}-x64-Setup.exe")
}

/// Updater state directory inside the app data root.
///
/// With the default profile root this is
/// `%LOCALAPPDATA%\NoiseToggle\ClipStudio\Updates`, exactly as the contract
/// requires. `--data-dir` keeps the state next to that profile instead, so a
/// disposable profile never writes into the real location.
pub fn state_dir(root: &Path) -> PathBuf {
    root.join("Updates")
}

/// Preferences file path inside the update state directory.
pub fn preferences_file(updates_dir: &Path) -> PathBuf {
    updates_dir.join("preferences.json")
}

/// Build the updater configuration for one state directory.
pub fn config(updates_dir: PathBuf) -> UpdaterConfig {
    UpdaterConfig {
        app_id: APP_ID,
        app_name: APP_NAME,
        owner: OWNER,
        repo: REPO,
        current_version: current_version(),
        public_key_b64: UPDATE_PUBLIC_KEY_B64,
        update_asset,
        state_dir: updates_dir,
    }
}

/// Load persisted updater preferences, falling back to the documented default
/// (automatic check, automatic download, install on exit).
pub fn load_preferences(updates_dir: &Path) -> Preferences {
    let path = preferences_file(updates_dir);
    let Ok(text) = fs::read_to_string(&path) else {
        return Preferences::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

/// Persist updater preferences atomically (temp file in the same directory,
/// then rename). Creates the state directory when needed.
pub fn save_preferences(updates_dir: &Path, preferences: &Preferences) -> Result<()> {
    fs::create_dir_all(updates_dir).context("Create the update state directory")?;
    let path = preferences_file(updates_dir);
    let temporary = path.with_extension("json.tmp");
    let json = serde_json::to_vec_pretty(preferences)?;
    fs::write(&temporary, json).context("Write update preferences")?;
    // Windows `rename` replaces an existing file.
    if let Err(error) = fs::rename(&temporary, &path) {
        let _ = fs::remove_file(&path);
        fs::rename(&temporary, &path)
            .with_context(|| format!("Replace update preferences ({error})"))?;
    }
    Ok(())
}

/// Everything the host keeps after starting the background controller.
pub struct StartedUpdater {
    pub controller: UpdateController,
    pub config: UpdaterConfig,
    pub preferences: Preferences,
}

/// Start the background updater with Clip Studio's schedule. `repaint` is the
/// only thing the worker does on the UI side; it must stay cheap.
pub fn start(root: &Path, repaint: impl Fn() + Send + Sync + 'static) -> Result<StartedUpdater> {
    let updates_dir = state_dir(root);
    fs::create_dir_all(&updates_dir).context("Create the update state directory")?;
    let preferences = load_preferences(&updates_dir);
    let config = config(updates_dir);
    let callback: ChangeCallback = Arc::new(repaint);
    let controller = UpdateController::start(
        config.clone(),
        preferences,
        Schedule::for_clip_studio(),
        Some(callback),
    )
    .context("Start the update controller")?;
    Ok(StartedUpdater {
        controller,
        config,
        preferences,
    })
}

/// True when an update may be installed without interrupting the user.
///
/// Pure so the exact rule is unit-testable: an export or upload must not be
/// running and the open edit must have no unsaved changes. The caller adds the
/// host state (Ready status, install mode) around this.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InstallSafety {
    pub export_running: bool,
    pub upload_running: bool,
    pub unsaved_changes: bool,
}

impl InstallSafety {
    pub fn is_safe(self) -> bool {
        !self.export_running && !self.upload_running && !self.unsaved_changes
    }

    /// Short explanations for a disabled "Restart and update" button.
    pub fn reasons(self) -> Vec<&'static str> {
        let mut reasons = Vec::new();
        if self.export_running {
            reasons.push("An export is running or queued.");
        }
        if self.upload_running {
            reasons.push("An upload is running.");
        }
        if self.unsaved_changes {
            reasons.push("The open edit has unsaved changes.");
        }
        reasons
    }
}

/// Launch the staged installer.
///
/// `relaunch` is used only by the explicit "Restart and update" action. The
/// automatic exit handoff passes `false`: the app has already closed normally
/// and must not start itself again.
pub fn launch_installer(
    config: &UpdaterConfig,
    package: &Path,
    release: &ReleaseInfo,
    relaunch: bool,
    wait_pid: u32,
) -> app_update::Result<()> {
    let extra: [&str; 1] = ["--relaunch"];
    let arguments: &[&str] = if relaunch { &extra } else { &[] };
    app_update::launch_installer(config, package, release, arguments, wait_pid)
}

/// Human-readable install mode label used by the settings UI.
pub fn install_mode_label(mode: InstallMode) -> &'static str {
    match mode {
        InstallMode::Automatic => "Automatic on exit",
        InstallMode::Ask => "Ask first",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preferences(auto_check: bool, auto_download: bool, mode: InstallMode) -> Preferences {
        Preferences {
            auto_check,
            auto_download,
            install_mode: mode,
        }
    }

    #[test]
    fn update_asset_matches_the_contract() {
        let version = Version::parse("1.2.3").unwrap();
        assert_eq!(
            update_asset(&version),
            "NoiseToggleClipStudio-1.2.3-x64-Setup.exe"
        );
    }

    #[test]
    fn configuration_identity_matches_the_contract() {
        let config = config(PathBuf::from("C:/updates"));
        assert_eq!(config.app_id, "clip-studio");
        assert_eq!(config.owner, "Extrautior");
        assert_eq!(config.repo, "ClipStudio");
        assert_eq!(config.public_key_b64, UPDATE_PUBLIC_KEY_B64);
        assert_eq!(config.expected_repository(), "Extrautior/ClipStudio");
        assert_eq!(
            config.api_url(),
            "https://api.github.com/repos/Extrautior/ClipStudio/releases/latest"
        );
        assert_eq!(
            config.download_url("v1.2.3", "NoiseToggleClipStudio-1.2.3-x64-Setup.exe"),
            "https://github.com/Extrautior/ClipStudio/releases/download/v1.2.3/NoiseToggleClipStudio-1.2.3-x64-Setup.exe"
        );
    }

    #[test]
    fn state_dir_is_under_the_profile_and_preferences_survive_a_round_trip() -> Result<()> {
        let root = tempfile::tempdir()?;
        let updates_dir = state_dir(root.path());
        assert_eq!(updates_dir, root.path().join("Updates"));
        assert_eq!(load_preferences(&updates_dir), Preferences::default());

        let custom = preferences(false, false, InstallMode::Ask);
        save_preferences(&updates_dir, &custom)?;
        assert!(preferences_file(&updates_dir).is_file());
        assert_eq!(load_preferences(&updates_dir), custom);

        // Overwrite again; the atomic replace path must keep working.
        let second = preferences(true, false, InstallMode::Automatic);
        save_preferences(&updates_dir, &second)?;
        assert_eq!(load_preferences(&updates_dir), second);
        Ok(())
    }

    #[test]
    fn corrupt_preferences_fall_back_to_defaults() -> Result<()> {
        let root = tempfile::tempdir()?;
        let updates_dir = state_dir(root.path());
        fs::create_dir_all(&updates_dir)?;
        fs::write(preferences_file(&updates_dir), b"{not json")?;
        assert_eq!(load_preferences(&updates_dir), Preferences::default());
        Ok(())
    }

    #[test]
    fn install_safety_gate_covers_every_busy_state() {
        assert!(InstallSafety::default().is_safe());

        let export = InstallSafety {
            export_running: true,
            ..InstallSafety::default()
        };
        assert!(!export.is_safe());
        assert_eq!(export.reasons(), vec!["An export is running or queued."]);

        let upload = InstallSafety {
            upload_running: true,
            ..InstallSafety::default()
        };
        assert!(!upload.is_safe());
        assert_eq!(upload.reasons(), vec!["An upload is running."]);

        let dirty = InstallSafety {
            unsaved_changes: true,
            ..InstallSafety::default()
        };
        assert!(!dirty.is_safe());
        assert_eq!(dirty.reasons(), vec!["The open edit has unsaved changes."]);

        let all = InstallSafety {
            export_running: true,
            upload_running: true,
            unsaved_changes: true,
        };
        assert!(!all.is_safe());
        assert_eq!(all.reasons().len(), 3);
    }

    #[test]
    fn install_mode_labels_are_user_facing() {
        assert_eq!(
            install_mode_label(InstallMode::Automatic),
            "Automatic on exit"
        );
        assert_eq!(install_mode_label(InstallMode::Ask), "Ask first");
    }
}
