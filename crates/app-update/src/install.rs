//! Installer handoff.
//!
//! The updater never installs anything on its own. The host decides when it is
//! safe and calls [`launch_installer`], which re-verifies the staged package,
//! takes the install lock and spawns the installer. The installer is expected
//! to wait for this process to exit (`--wait-pid`) and perform the file swap.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::UpdaterConfig;
use crate::error::{Result, UpdateError};
use crate::status::ReleaseInfo;
use crate::verify;

/// Take the install lock (containing our PID), re-verify `package`, then spawn
/// the installer with `--update --silent --wait-pid <wait_pid> [extra_args]`.
///
/// Refuses when another live process already holds the lock. The lock file is
/// intentionally left behind: it identifies the waiting process and becomes
/// stale once that process exits.
pub fn launch_installer(
    cfg: &UpdaterConfig,
    package: &Path,
    info: &ReleaseInfo,
    extra_args: &[&str],
    wait_pid: u32,
) -> Result<()> {
    verify::verify_package(package, info)?;
    let lock = acquire_install_lock(&cfg.state_dir, std::process::id())?;

    let mut command = Command::new(package);
    command
        .arg("--update")
        .arg("--silent")
        .arg("--wait-pid")
        .arg(wait_pid.to_string());
    for arg in extra_args {
        command.arg(arg);
    }

    if let Err(error) = command.spawn() {
        let _ = fs::remove_file(&lock);
        return Err(error.into());
    }
    Ok(())
}

fn acquire_install_lock(state_dir: &Path, own_pid: u32) -> Result<PathBuf> {
    fs::create_dir_all(state_dir)?;
    let lock = state_dir.join("install.lock");

    if let Ok(text) = fs::read_to_string(&lock) {
        if let Ok(pid) = text.trim().parse::<u32>()
            && pid_alive(pid)
        {
            return Err(UpdateError::locked(format!(
                "another installer is already running (pid {pid})"
            )));
        }
        let _ = fs::remove_file(&lock);
    }

    match OpenOptions::new().write(true).create_new(true).open(&lock) {
        Ok(mut file) => {
            writeln!(file, "{own_pid}")?;
            file.sync_all()?;
            Ok(lock)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(
            UpdateError::locked("another installer took the install lock concurrently"),
        ),
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    const STILL_ACTIVE: u32 = 259;
    if pid == 0 {
        return false;
    }
    // SAFETY: OpenProcess with PROCESS_QUERY_LIMITED_INFORMATION only queries
    // the target's exit code; the handle is closed before returning.
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(handle) => {
                let mut code = 0_u32;
                let ok = GetExitCodeProcess(handle, &mut code).is_ok();
                let _ = CloseHandle(handle);
                ok && code == STILL_ACTIVE
            }
            Err(_) => false,
        }
    }
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    pid != 0 && Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(not(any(windows, unix)))]
fn pid_alive(_pid: u32) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use semver::Version;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "app-update-install-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn second_lock_is_refused() {
        let dir = temp_dir("lock");
        let first = acquire_install_lock(&dir, std::process::id()).expect("first lock");
        assert!(first.exists());
        let error = acquire_install_lock(&dir, std::process::id()).expect_err("second lock");
        assert_eq!(error.kind(), crate::ErrorKind::Locked);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn stale_lock_is_replaced() {
        let dir = temp_dir("stale");
        fs::write(dir.join("install.lock"), "4294967295\n").expect("write stale lock");
        let lock = acquire_install_lock(&dir, std::process::id()).expect("stale lock replaced");
        let text = fs::read_to_string(lock).expect("read lock");
        assert_eq!(text.trim(), std::process::id().to_string());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn hash_is_checked_before_locking() {
        let dir = temp_dir("hash");
        let package = dir.join("package.exe");
        fs::write(&package, b"payload").expect("write package");
        let info = crate::ReleaseInfo {
            version: Version::new(1, 2, 3),
            tag: "v1.2.3".to_owned(),
            notes: String::new(),
            html_url: "https://github.com/o/r/releases/tag/v1.2.3".to_owned(),
            published: String::new(),
            asset_name: "package.exe".to_owned(),
            size: 7,
            sha256: "0".repeat(64),
        };
        let cfg = UpdaterConfig {
            app_id: "test",
            app_name: "Test",
            owner: "o",
            repo: "r",
            current_version: Version::new(1, 0, 0),
            public_key_b64: "",
            update_asset: |version| format!("package-{version}.exe"),
            state_dir: dir.join("state"),
        };
        let error = launch_installer(&cfg, &package, &info, &[], 1).expect_err("hash mismatch");
        assert_eq!(error.kind(), crate::ErrorKind::Hash);
        assert!(!cfg.install_lock_file().exists());
        fs::remove_dir_all(dir).ok();
    }
}
