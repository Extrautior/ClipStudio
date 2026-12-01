//! End-to-end test sandbox for `ClipStudioSetup`.
//!
//! Compiled only with the `e2e-sandbox` cargo feature (never in release
//! builds). When the feature is on, [`crate::setup::Paths::production`]
//! returns paths derived from the required `NT_E2E_ROOT` environment variable
//! instead of the real per-user folders and HKCU keys:
//!
//! * install root   -> `%NT_E2E_ROOT%\LocalAppData\Programs\NoiseToggle Clip Studio`
//! * Start menu     -> `%NT_E2E_ROOT%\StartMenu`
//! * every HKCU key -> `HKCU\Software\NoiseToggleE2E\<basename of NT_E2E_ROOT>\<original subpath>`
//!
//! The generated PowerShell uninstall command embeds the redirected key and
//! App Paths paths because it is built from [`Paths`].

use std::env;
use std::path::{Path, PathBuf};

use crate::setup::{APP_NAME, Paths, SETUP_MUTEX};
use crate::uninstall_registration;

pub const ROOT_VARIABLE: &str = "NT_E2E_ROOT";
pub const REGISTRY_NAMESPACE: &str = "Software\\NoiseToggleE2E";

/// Reads `NT_E2E_ROOT`, aborting if it is missing or empty: an e2e build must
/// never fall back to the live machine paths.
pub fn required_root() -> PathBuf {
    match env::var_os(ROOT_VARIABLE) {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => {
            eprintln!("{ROOT_VARIABLE} must be set for an e2e-sandbox build of ClipStudioSetup.");
            std::process::abort();
        }
    }
}

pub fn run_name(root: &Path) -> String {
    root.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("root")
        .to_owned()
}

/// Rewrites a real `HKCU\Software\...` subkey below the e2e namespace.
pub fn redirect_key(root: &Path, original: &str) -> String {
    let subpath = original.strip_prefix("Software\\").unwrap_or(original);
    format!("{REGISTRY_NAMESPACE}\\{}\\{subpath}", run_name(root))
}

pub fn paths() -> Paths {
    let root = required_root();
    let local_app_data = root.join("LocalAppData");
    let paths = Paths {
        install_dir: local_app_data.join("Programs").join(APP_NAME),
        programs_dir: root.join("StartMenu"),
        uninstall_key: redirect_key(&root, uninstall_registration::UNINSTALL_SUBKEY),
        app_paths_key: redirect_key(&root, uninstall_registration::APP_PATHS_SUBKEY),
        mutex_name: SETUP_MUTEX.to_owned(),
    };
    // The real Programs folder always exists; the sandbox one may not.
    let _ = std::fs::create_dir_all(&paths.programs_dir);
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_paths_keep_the_original_subpath_below_the_e2e_namespace() {
        let root = Path::new(r"C:\e2e\runs\scenario-2");
        assert_eq!(run_name(root), "scenario-2");
        assert_eq!(
            redirect_key(
                root,
                r"Software\Microsoft\Windows\CurrentVersion\Uninstall\NoiseToggleClipStudio"
            ),
            r"Software\NoiseToggleE2E\scenario-2\Microsoft\Windows\CurrentVersion\Uninstall\NoiseToggleClipStudio"
        );
        assert_eq!(
            redirect_key(
                root,
                r"Software\Microsoft\Windows\CurrentVersion\App Paths\NoiseToggleClipStudio.exe"
            ),
            r"Software\NoiseToggleE2E\scenario-2\Microsoft\Windows\CurrentVersion\App Paths\NoiseToggleClipStudio.exe"
        );
    }

    #[test]
    fn run_name_falls_back_for_a_root_without_a_component() {
        assert_eq!(run_name(Path::new("")), "root");
        assert_eq!(run_name(Path::new(r"C:\e2e\runs\x")), "x");
    }
}
