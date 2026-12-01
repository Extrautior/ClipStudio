//! Setup engine: staging, commit, verification, rollback, registry and
//! shortcut wiring. All machine-specific roots come from [`Paths`] so tests can
//! run the exact production code against a temporary install root and an
//! isolated registry prefix.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::E_FAIL;
use windows::Win32::UI::WindowsAndMessaging::{
    IDOK, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MB_OKCANCEL, MESSAGEBOX_RESULT,
    MESSAGEBOX_STYLE, MessageBoxW,
};
use windows::core::{Error, PCWSTR, Result};

use crate::bundle::{APP_EXE, Package, Version};
use crate::cli::Options;
use crate::media;
use crate::plan::{self, Decision};
use crate::platform::{self, ComApartment, SetupMutex};
use crate::registry;
use crate::uninstall_registration::{self, APP_PATHS_VALUE_NAMES, UNINSTALL_VALUE_NAMES};
#[cfg(not(feature = "e2e-sandbox"))]
use crate::uninstall_registration::{APP_PATHS_SUBKEY, UNINSTALL_SUBKEY};

pub const SETUP_MUTEX: &str = "Local\\NoiseToggleClipStudio.Setup";
pub const SHORTCUT_NAME: &str = "NoiseToggle Clip Studio.lnk";
pub const APP_NAME: &str = "NoiseToggle Clip Studio";
pub const VERIFICATION_TIMEOUT: Duration = Duration::from_secs(15);
pub const WAIT_PID_TIMEOUT: Duration = Duration::from_secs(60);

pub const EXIT_SUCCESS: i32 = 0;
pub const EXIT_FAILURE: i32 = 1;
pub const EXIT_INVALID_ARGUMENTS: i32 = 2;
pub const EXIT_ALREADY_RUNNING: i32 = 3;
pub const EXIT_DOWNGRADE: i32 = 4;
pub const EXIT_WAIT_TIMEOUT: i32 = 5;
pub const EXIT_VERIFICATION_FAILED: i32 = 6;

/// Injected machine roots. Production uses the real per-user folders and HKCU
/// keys; tests use a temporary root and `HKCU\Software\NoiseToggleInstallerTests\...`.
#[derive(Clone, Debug)]
pub struct Paths {
    pub install_dir: PathBuf,
    pub programs_dir: PathBuf,
    pub uninstall_key: String,
    pub app_paths_key: String,
    pub mutex_name: String,
}

impl Paths {
    /// With the test-only `e2e-sandbox` feature every path comes from
    /// `NT_E2E_ROOT`; release builds use the real per-user folders.
    #[cfg(feature = "e2e-sandbox")]
    pub fn production() -> io::Result<Self> {
        Ok(crate::e2e::paths())
    }

    /// Must be called on a thread with COM initialized (known-folder lookup).
    #[cfg(not(feature = "e2e-sandbox"))]
    pub fn production() -> io::Result<Self> {
        let local = platform::local_app_data()?;
        Ok(Self {
            install_dir: local.join("Programs").join(APP_NAME),
            programs_dir: platform::programs()?,
            uninstall_key: UNINSTALL_SUBKEY.to_owned(),
            app_paths_key: APP_PATHS_SUBKEY.to_owned(),
            mutex_name: SETUP_MUTEX.to_owned(),
        })
    }

    pub fn shortcut(&self) -> PathBuf {
        self.programs_dir.join(SHORTCUT_NAME)
    }

    pub fn exe(&self) -> PathBuf {
        self.install_dir.join(APP_EXE)
    }
}

pub fn package_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("workspace version is semver")
}

/// Entry point. Returns the process exit code documented in the crate docs.
pub fn run(payload: &[u8], options: &Options, paths: &Paths, version: Version) -> i32 {
    run_with(payload, options, paths, version, verify_installed_version)
}

/// Same as [`run`] with an injected post-install verification step. Tests use
/// this to exercise the full engine without launching a real executable.
pub fn run_with<F>(
    payload: &[u8],
    options: &Options,
    paths: &Paths,
    version: Version,
    verify: F,
) -> i32
where
    F: FnOnce(&Path, &Version) -> Result<()>,
{
    let _com = match ComApartment::initialize(windows::Win32::System::Com::COINIT_APARTMENTTHREADED)
    {
        Ok(com) => com,
        Err(error) => return fail(options, &error.to_string()),
    };

    match SetupMutex::acquire(&paths.mutex_name) {
        Ok(Some(mutex)) => {
            let code = run_guarded(payload, options, paths, version, verify);
            drop(mutex);
            code
        }
        Ok(None) => {
            report(
                options,
                "NoiseToggle Clip Studio setup is already running.",
                MB_ICONINFORMATION,
            );
            EXIT_ALREADY_RUNNING
        }
        Err(error) => fail(options, &error.to_string()),
    }
}

fn run_guarded<F>(
    payload: &[u8],
    options: &Options,
    paths: &Paths,
    version: Version,
    verify: F,
) -> i32
where
    F: FnOnce(&Path, &Version) -> Result<()>,
{
    let package = match Package::parse(payload).and_then(|package| {
        package.verify_hashes()?;
        Ok(package)
    }) {
        Ok(package) => package,
        Err(error) => return fail(options, &error.to_string()),
    };

    if let Some(pid) = options.wait_pid
        && let Err(error) = wait_for_pid(pid)
    {
        fail(options, &error.to_string());
        return if error.kind() == io::ErrorKind::TimedOut {
            EXIT_WAIT_TIMEOUT
        } else {
            EXIT_FAILURE
        };
    }

    let installed = installed_version(&paths.uninstall_key);
    match plan::decide(installed, version, options.update) {
        Decision::Downgrade => {
            let current = installed.map(|value| value.to_string()).unwrap_or_default();
            report(
                options,
                &format!(
                    "A newer NoiseToggle Clip Studio ({current}) is already installed. This package ({version}) will not downgrade it."
                ),
                MB_ICONERROR,
            );
            return EXIT_DOWNGRADE;
        }
        Decision::NoOp => return EXIT_SUCCESS,
        Decision::Proceed => {}
    }

    if !options.silent {
        let prompt = format!("Install {APP_NAME} to:\r\n{}", paths.install_dir.display());
        if msg(
            &prompt,
            &format!("{APP_NAME} Setup"),
            MB_OKCANCEL | MB_ICONINFORMATION,
        ) != IDOK
        {
            return EXIT_SUCCESS;
        }
    }

    match install(&package, options, paths, version, verify) {
        Ok(()) => {
            if options.relaunch {
                let _ = Command::new(paths.exe())
                    .current_dir(&paths.install_dir)
                    .spawn();
            }
            if !options.silent {
                report(
                    options,
                    &format!("{APP_NAME} {version} installed."),
                    MB_ICONINFORMATION,
                );
            }
            EXIT_SUCCESS
        }
        Err(error) => {
            let code = if error.code() == verification_error_code() {
                EXIT_VERIFICATION_FAILED
            } else {
                EXIT_FAILURE
            };
            fail(options, &error.to_string());
            code
        }
    }
}

fn verification_error_code() -> windows::core::HRESULT {
    windows::core::HRESULT(0x8004_0BAD_u32 as i32)
}

fn verification_error(message: impl Into<String>) -> Error {
    Error::new(verification_error_code(), message.into())
}

fn installed_version(uninstall_key: &str) -> Option<Version> {
    match registry::read_string(uninstall_key, "DisplayVersion") {
        Ok(Some(text)) => Some(Version::parse(&text).unwrap_or(Version::new(0, 0, 0))),
        Ok(None) if registry::key_exists(uninstall_key) => Some(Version::new(0, 0, 0)),
        Ok(None) => None,
        Err(_) => None,
    }
}

fn wait_for_pid(pid: u32) -> io::Result<()> {
    let deadline = Instant::now() + WAIT_PID_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("Timed out waiting for process {pid} to exit."),
            ));
        }
        let timeout = remaining.as_millis().min(u32::MAX as u128) as u32;
        if platform::wait_for_exit(pid, timeout)? {
            return Ok(());
        }
    }
}

/// Install the payload and verify the result. On any failure after the files
/// are committed, both the files and the registry values this installer owns
/// are restored to their previous state.
pub fn install(
    package: &Package<'_>,
    options: &Options,
    paths: &Paths,
    version: Version,
    verify: impl FnOnce(&Path, &Version) -> Result<()>,
) -> Result<()> {
    fs::create_dir_all(&paths.install_dir).map_err(io_error)?;
    remove_stale_stage_directories(&paths.install_dir);
    let stage = UniqueDirectory::create(&paths.install_dir, "stage")?;
    for entry in &package.entries {
        stage.write(&entry.name, entry.data)?;
    }

    let uninstall_snapshot =
        registry::Snapshot::capture(&paths.uninstall_key, &UNINSTALL_VALUE_NAMES)?;
    let app_paths_snapshot =
        registry::Snapshot::capture(&paths.app_paths_key, &APP_PATHS_VALUE_NAMES)?;

    platform::stop_exact_process(&paths.exe()).map_err(io_error)?;

    let writes: Vec<String> = package
        .entries
        .iter()
        .map(|entry| entry.name.clone())
        .collect();
    let committed = commit_files(&paths.install_dir, stage.path(), &writes)?;

    let result = (|| -> Result<()> {
        uninstall_registration::write_uninstall_entry(
            &paths.uninstall_key,
            &paths.app_paths_key,
            &paths.install_dir,
            &paths.shortcut(),
            &version.to_string(),
            package.estimated_size_kib(),
        )?;
        platform::write_shortcut(&paths.shortcut(), &paths.exe(), &paths.install_dir)
            .map_err(io_error)?;

        let media_dir = paths.install_dir.join("media");
        if !media::media_is_valid(&media_dir)
            && let Some(legacy) = &options.import_legacy
        {
            let imports = media::plan_import(legacy, &media_dir);
            media::apply_imports(&imports, &media_dir)?;
        }

        verify(&paths.exe(), &version)
    })();

    match result {
        Ok(()) => {
            // Backup is removed only after verification succeeds.
            drop(committed);
            Ok(())
        }
        Err(error) => {
            committed.rollback();
            let _ = uninstall_snapshot.restore();
            let _ = app_paths_snapshot.restore();
            Err(error)
        }
    }
}

/// Run the installed executable's `--version` flag and require the exact
/// expected line within 15 seconds.
pub fn verify_installed_version(exe: &Path, expected: &Version) -> Result<()> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut child = Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|error| {
            verification_error(format!("Could not start {}: {error}", exe.display()))
        })?;

    let deadline = Instant::now() + VERIFICATION_TIMEOUT;
    let status = loop {
        match child
            .try_wait()
            .map_err(|error| verification_error(error.to_string()))?
        {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(verification_error(format!(
                    "{} --version did not finish within {} seconds.",
                    exe.display(),
                    VERIFICATION_TIMEOUT.as_secs()
                )));
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };

    let mut output = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_string(&mut output);
    }
    let expected_line = format!("{APP_NAME} {expected}");
    if status.success() && output.trim() == expected_line {
        Ok(())
    } else {
        Err(verification_error(format!(
            "{} --version reported {output:?} (exit {:?}); expected {expected_line:?}.",
            exe.display(),
            status.code()
        )))
    }
}

struct AppliedFile {
    target: PathBuf,
    backup: Option<PathBuf>,
    installed: bool,
}

struct Committed {
    /// Kept alive so [`UniqueDirectory`]'s `Drop` removes the backup only when
    /// the caller is done (after a successful verification).
    _backup: UniqueDirectory,
    applied: Vec<AppliedFile>,
}

impl Committed {
    fn rollback(&self) {
        for item in self.applied.iter().rev() {
            if item.installed {
                let _ = fs::remove_file(&item.target);
            }
            if let Some(backup) = &item.backup {
                if let Some(parent) = item.target.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::rename(backup, &item.target);
            }
        }
    }
}

fn commit_files(install_dir: &Path, stage_dir: &Path, writes: &[String]) -> Result<Committed> {
    let backup = UniqueDirectory::create(install_dir, "backup")?;
    let install_root = fs::canonicalize(install_dir).map_err(io_error)?;
    let mut applied = Vec::with_capacity(writes.len());

    for relative_name in writes {
        if let Err(error) = commit_replace(
            install_dir,
            &install_root,
            stage_dir,
            backup.path(),
            relative_name,
            &mut applied,
        ) {
            rollback_applied(&applied);
            return Err(io_error(error));
        }
    }
    Ok(Committed {
        _backup: backup,
        applied,
    })
}

fn commit_replace(
    install_dir: &Path,
    install_root: &Path,
    stage_dir: &Path,
    backup_dir: &Path,
    relative_name: &str,
    applied: &mut Vec<AppliedFile>,
) -> io::Result<()> {
    let target = install_dir.join(relative_path(relative_name));
    create_contained_parent(install_root, &target)?;
    let backup = move_target_to_backup(&target, backup_dir, relative_name)?;
    applied.push(AppliedFile {
        target: target.clone(),
        backup,
        installed: false,
    });

    let staged = stage_dir.join(relative_path(relative_name));
    fs::rename(&staged, &target)?;
    if let Some(last) = applied.last_mut() {
        last.installed = true;
    }
    Ok(())
}

fn rollback_applied(applied: &[AppliedFile]) {
    for item in applied.iter().rev() {
        if item.installed {
            let _ = fs::remove_file(&item.target);
        }
        if let Some(backup) = &item.backup {
            if let Some(parent) = item.target.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::rename(backup, &item.target);
        }
    }
}

fn create_contained_parent(install_root: &Path, target: &Path) -> io::Result<()> {
    let parent = target.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "install target has no parent")
    })?;
    fs::create_dir_all(parent)?;
    let canonical_parent = fs::canonicalize(parent)?;
    if !canonical_parent.starts_with(install_root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "Install target resolves outside the installation directory: {}",
                target.display()
            ),
        ));
    }
    Ok(())
}

fn move_target_to_backup(
    target: &Path,
    backup_dir: &Path,
    relative_name: &str,
) -> io::Result<Option<PathBuf>> {
    match fs::symlink_metadata(target) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("Install target is not a regular file: {}", target.display()),
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let backup = backup_dir.join(relative_path(relative_name));
    if let Some(parent) = backup.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(target, &backup)?;
    Ok(Some(backup))
}

fn relative_path(name: &str) -> PathBuf {
    name.split('/').collect()
}

const MAX_UNIQUE_DIRECTORY_ATTEMPTS: u32 = 100;
static NEXT_UNIQUE_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct UniqueDirectory(PathBuf);

/// Remove staging directories left by an interrupted earlier run. Only
/// `.noisetoggle-clip-stage-*.tmp` directories are touched: they hold new
/// files that were never committed. Backup directories are kept because they
/// may be the only copy of the previous version. Callers hold the setup
/// mutex, so no other installer can be using these directories.
fn remove_stale_stage_directories(install_dir: &Path) {
    let Ok(entries) = fs::read_dir(install_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".noisetoggle-clip-stage-")
            && name.ends_with(".tmp")
            && entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

impl UniqueDirectory {
    fn create(parent: &Path, label: &str) -> Result<Self> {
        for _ in 0..MAX_UNIQUE_DIRECTORY_ATTEMPTS {
            let id = NEXT_UNIQUE_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(
                ".noisetoggle-clip-{label}-{}-{id}.tmp",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(io_error(error)),
            }
        }
        Err(io_error(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not create a unique installer staging directory",
        )))
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, relative_name: &str, data: &[u8]) -> Result<()> {
        let path = self.0.join(relative_path(relative_name));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(io_error)?;
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(io_error)?;
        file.write_all(data).map_err(io_error)?;
        file.sync_all().map_err(io_error)?;
        Ok(())
    }
}

impl Drop for UniqueDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn io_error(error: io::Error) -> Error {
    Error::new(E_FAIL, error.to_string())
}

fn fail(options: &Options, message: &str) -> i32 {
    if options.silent {
        eprintln!("{APP_NAME} setup failed: {message}");
    } else {
        msg(message, &format!("{APP_NAME} Setup"), MB_OK | MB_ICONERROR);
    }
    EXIT_FAILURE
}

fn report(options: &Options, text: &str, style: MESSAGEBOX_STYLE) {
    if options.silent {
        if style.0 & MB_ICONERROR.0 != 0 {
            eprintln!("{APP_NAME}: {text}");
        }
    } else {
        msg(text, &format!("{APP_NAME} Setup"), MB_OK | style);
    }
}

fn msg(text: &str, caption: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    let text: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let caption: Vec<u16> = caption.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { MessageBoxW(None, PCWSTR(text.as_ptr()), PCWSTR(caption.as_ptr()), style) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::{NOTICES, PAYLOAD_MAGIC, PAYLOAD_TRAILER, PAYLOAD_VERSION};
    use crate::registry::delete_key_tree;
    use std::sync::atomic::AtomicU64;

    static NEXT_TEST: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        root: PathBuf,
        paths: Paths,
        registry_root: String,
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            let id = NEXT_TEST.fetch_add(1, Ordering::Relaxed);
            let root = std::env::var_os("CLIP_STUDIO_INSTALLER_TEST_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir)
                .join(format!(
                    "clip-studio-installer-{label}-{}-{id}",
                    std::process::id()
                ));
            fs::create_dir_all(&root).unwrap();
            let registry_root = format!(
                "Software\\NoiseToggleInstallerTests\\clip-studio-{label}-{}-{id}",
                std::process::id()
            );
            let paths = Paths {
                install_dir: root.join("appdata").join("Programs").join(APP_NAME),
                programs_dir: root.join("programs"),
                uninstall_key: format!("{registry_root}\\Uninstall\\NoiseToggleClipStudio"),
                app_paths_key: format!("{registry_root}\\App Paths\\NoiseToggleClipStudio.exe"),
                mutex_name: format!(
                    "Local\\NoiseToggleClipStudio.Setup.Test-{}-{id}",
                    std::process::id()
                ),
            };
            fs::create_dir_all(&paths.programs_dir).unwrap();
            Self {
                root,
                paths,
                registry_root,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = delete_key_tree(&self.registry_root);
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn encode(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut output = Vec::new();
        output.extend_from_slice(PAYLOAD_MAGIC);
        output.extend_from_slice(&PAYLOAD_VERSION.to_le_bytes());
        output.extend_from_slice(&0_u16.to_le_bytes());
        output.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for (name, data) in entries {
            output.extend_from_slice(&(name.len() as u16).to_le_bytes());
            output.extend_from_slice(&1_u16.to_le_bytes());
            output.extend_from_slice(&(data.len() as u64).to_le_bytes());
            output.extend_from_slice(&crate::bundle::sha256(data));
            output.extend_from_slice(name.as_bytes());
            output.extend_from_slice(data);
        }
        output.extend_from_slice(PAYLOAD_TRAILER);
        output
    }

    fn payload(exe: &[u8]) -> Vec<u8> {
        encode(&[
            (APP_EXE, exe),
            (NOTICES, b"# notices"),
            ("LICENSE", b"MIT"),
            ("licenses/example.txt", b"license"),
        ])
    }

    fn options(update: bool) -> Options {
        Options {
            silent: true,
            update,
            ..Options::default()
        }
    }

    fn install_once(fixture: &Fixture, payload: &[u8], version: Version) -> i32 {
        run_with(payload, &options(false), &fixture.paths, version, |_, _| {
            Ok(())
        })
    }

    #[test]
    fn fresh_install_writes_files_shortcut_and_registry() {
        let fixture = Fixture::new("fresh");
        assert_eq!(
            install_once(&fixture, &payload(b"clip studio v1"), Version::new(1, 0, 0)),
            EXIT_SUCCESS
        );
        assert_eq!(fs::read(fixture.paths.exe()).unwrap(), b"clip studio v1");
        assert!(fixture.paths.shortcut().is_file());
        assert_eq!(
            registry::read_string(&fixture.paths.uninstall_key, "DisplayVersion").unwrap(),
            Some("1.0.0".to_owned())
        );
        assert_eq!(
            registry::read_string(&fixture.paths.uninstall_key, "DisplayName").unwrap(),
            Some("NoiseToggle Clip Studio".to_owned())
        );
        assert_eq!(
            registry::read_dword(&fixture.paths.uninstall_key, "NoModify").unwrap(),
            Some(1)
        );
        assert_eq!(
            registry::read_string(&fixture.paths.app_paths_key, "").unwrap(),
            Some(fixture.paths.exe().display().to_string())
        );
        let quiet = registry::read_string(&fixture.paths.uninstall_key, "QuietUninstallString")
            .unwrap()
            .unwrap();
        assert!(quiet.contains("-WindowStyle Hidden"));
        assert!(!quiet.contains("NoiseToggle.exe"));
    }

    #[test]
    fn upgrade_replaces_files_and_keeps_install_dir_contents() {
        let fixture = Fixture::new("upgrade");
        assert_eq!(
            install_once(&fixture, &payload(b"v1"), Version::new(1, 0, 0)),
            EXIT_SUCCESS
        );
        fs::create_dir_all(fixture.paths.install_dir.join("media")).unwrap();
        fs::write(
            fixture.paths.install_dir.join("media").join("keep.txt"),
            b"data",
        )
        .unwrap();

        assert_eq!(
            install_once(&fixture, &payload(b"v2"), Version::new(1, 1, 0)),
            EXIT_SUCCESS
        );
        assert_eq!(fs::read(fixture.paths.exe()).unwrap(), b"v2");
        assert_eq!(
            registry::read_string(&fixture.paths.uninstall_key, "DisplayVersion").unwrap(),
            Some("1.1.0".to_owned())
        );
        assert_eq!(
            fs::read(fixture.paths.install_dir.join("media").join("keep.txt")).unwrap(),
            b"data"
        );
    }

    #[test]
    fn equal_version_update_is_a_noop() {
        let fixture = Fixture::new("noop");
        fs::create_dir_all(&fixture.paths.install_dir).unwrap();
        fs::write(fixture.paths.exe(), b"original").unwrap();
        registry::write_string(&fixture.paths.uninstall_key, "DisplayVersion", "1.0.0").unwrap();

        let payload = payload(b"replacement");
        let code = run_with(
            &payload,
            &options(true),
            &fixture.paths,
            Version::new(1, 0, 0),
            |_, _| panic!("verification must not run for an equal-version update"),
        );
        assert_eq!(code, EXIT_SUCCESS);
        assert_eq!(fs::read(fixture.paths.exe()).unwrap(), b"original");
        assert_eq!(
            registry::read_string(&fixture.paths.uninstall_key, "DisplayVersion").unwrap(),
            Some("1.0.0".to_owned())
        );
    }

    #[test]
    fn downgrade_is_refused_without_touching_files() {
        let fixture = Fixture::new("downgrade");
        fs::create_dir_all(&fixture.paths.install_dir).unwrap();
        fs::write(fixture.paths.exe(), b"newer").unwrap();
        registry::write_string(&fixture.paths.uninstall_key, "DisplayVersion", "2.0.0").unwrap();

        assert_eq!(
            run_with(
                &payload(b"older"),
                &options(false),
                &fixture.paths,
                Version::new(1, 0, 0),
                |_, _| panic!("verification must not run for a downgrade"),
            ),
            EXIT_DOWNGRADE
        );
        assert_eq!(fs::read(fixture.paths.exe()).unwrap(), b"newer");
        assert_eq!(
            registry::read_string(&fixture.paths.uninstall_key, "DisplayVersion").unwrap(),
            Some("2.0.0".to_owned())
        );
    }

    #[test]
    fn failed_verification_rolls_back_files_and_registry() {
        let fixture = Fixture::new("rollback");
        fs::create_dir_all(&fixture.paths.install_dir).unwrap();
        fs::write(fixture.paths.exe(), b"previous").unwrap();
        registry::write_string(&fixture.paths.uninstall_key, "DisplayVersion", "0.9.0").unwrap();
        registry::write_string(&fixture.paths.app_paths_key, "", "previous app path").unwrap();

        let payload = payload(b"new build");
        let package = Package::parse(&payload).unwrap();
        let result = install(
            &package,
            &options(false),
            &fixture.paths,
            Version::new(1, 0, 0),
            |_, _| Err(verification_error("simulated --version failure")),
        );
        assert!(result.is_err());
        assert_eq!(fs::read(fixture.paths.exe()).unwrap(), b"previous");
        assert_eq!(
            registry::read_string(&fixture.paths.uninstall_key, "DisplayVersion").unwrap(),
            Some("0.9.0".to_owned())
        );
        assert_eq!(
            registry::read_string(&fixture.paths.app_paths_key, "").unwrap(),
            Some("previous app path".to_owned())
        );
        // No staging or backup directories survive a rollback.
        let leftovers: Vec<_> = fs::read_dir(&fixture.paths.install_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".noisetoggle-clip-")
            })
            .collect();
        assert!(leftovers.is_empty(), "leftovers: {leftovers:?}");
    }

    #[test]
    fn imported_legacy_media_is_verified_and_preserved() {
        // `install` writes the shortcut through COM; tests that bypass
        // `run_with` must initialize the apartment themselves (the test
        // harness may run this on a fresh thread).
        let _com =
            ComApartment::initialize(windows::Win32::System::Com::COINIT_APARTMENTTHREADED).ok();
        let fixture = Fixture::new("media");
        let legacy = fixture.root.join("legacy");
        let legacy_media = legacy.join("media");
        fs::create_dir_all(&legacy_media).unwrap();
        // A non-pinned file must never be imported.
        fs::write(legacy_media.join("ffmpeg.exe"), b"not the pinned build").unwrap();

        let payload = payload(b"v1");
        let package = Package::parse(&payload).unwrap();
        let media_dir = fixture.paths.install_dir.join("media");
        let options = Options {
            silent: true,
            import_legacy: Some(legacy),
            ..Options::default()
        };
        install(
            &package,
            &options,
            &fixture.paths,
            Version::new(1, 0, 0),
            |_, _| Ok(()),
        )
        .unwrap();
        assert!(!media_dir.join("ffmpeg.exe").exists());
    }
}
