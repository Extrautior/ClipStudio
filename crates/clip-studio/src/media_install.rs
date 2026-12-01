//! Consent-based download of the external media runtime (FFmpeg/FFprobe and
//! mpv).
//!
//! Clip Studio no longer redistributes these GPL binaries. The app locates
//! them in `media\` next to its executable (falling back to
//! `%LOCALAPPDATA%\NoiseToggle\ClipStudio\media` when that directory is not
//! writable) and offers to download the exact, hash-pinned archives from the
//! publishers' official GitHub releases after an explicit user click.
//!
//! Everything here is deliberately independent of the UI so the download and
//! extraction paths can be unit- and integration-tested. Network work always
//! runs off the UI thread; the caller owns threads and progress rendering.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

use crate::storage::MediaTools;

/// One file extracted from a pinned archive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MediaMemberPin {
    /// Path inside the archive (forward slashes).
    pub path: &'static str,
    /// Destination relative to the media directory.
    pub target: &'static str,
    /// Lowercase hex SHA-256 of the extracted file.
    pub sha256: &'static str,
}

/// One pinned archive and the members Clip Studio uses from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MediaArchivePin {
    pub id: &'static str,
    pub label: &'static str,
    pub version: &'static str,
    pub revision: &'static str,
    pub url: &'static str,
    pub size: u64,
    pub sha256: &'static str,
    pub publisher: &'static str,
    pub license: &'static str,
    pub license_url: &'static str,
    pub source_url: &'static str,
    pub members: &'static [MediaMemberPin],
}

const FFMPEG_MEMBERS: &[MediaMemberPin] = &[
    MediaMemberPin {
        path: "ffmpeg-8.1.2-full_build/bin/ffmpeg.exe",
        target: "ffmpeg.exe",
        sha256: "ad8f211bc894755e0061c55ab280ae00e8d3d4f15a8cc4372b24cfa247b5942e",
    },
    MediaMemberPin {
        path: "ffmpeg-8.1.2-full_build/bin/ffprobe.exe",
        target: "ffprobe.exe",
        sha256: "9df3b0b5275e830961df6d94e1f7a71121a7abd5ff708e9fec8a0b6084a55015",
    },
    MediaMemberPin {
        path: "ffmpeg-8.1.2-full_build/LICENSE",
        target: "licenses/FFmpeg-LICENSE.txt",
        sha256: "8ceb4b9ee5adedde47b31e975c1d90c73ad27b6b165a1dcd80c7c545eb65b903",
    },
    MediaMemberPin {
        path: "ffmpeg-8.1.2-full_build/README.txt",
        target: "licenses/FFmpeg-README.txt",
        sha256: "09124e0f7c3d43d9054c62726a176371e8b99960732f51ddd68c6ae68982f434",
    },
];

const MPV_MEMBERS: &[MediaMemberPin] = &[MediaMemberPin {
    path: "mpv.exe",
    target: "mpv.exe",
    sha256: "3ea89fe7a4284b25dff3c72e1bde83e27324c90cfc4a074fe679293d19ee7c85",
}];

/// The verified download pins (see `media-pins/media-download-pins.json`).
///
/// gyan.dev's 7z package returns 404; the official GyanD GitHub mirror is the
/// pinned source. Runtime hashes equal the previously shipped media runtime.
pub const MEDIA_ARCHIVES: &[MediaArchivePin] = &[
    MediaArchivePin {
        id: "ffmpeg",
        label: "FFmpeg",
        version: "8.1.2",
        revision: "full_build",
        url: "https://github.com/GyanD/codexffmpeg/releases/download/8.1.2/ffmpeg-8.1.2-full_build.zip",
        size: 266_085_149,
        sha256: "b8cdefab5f50590a076c27c2b56b0294a0e6154faded28ba1ba05ebc4f801f57",
        publisher: "GyanD (gyan.dev)",
        license: "GPL-3.0-or-later (built with --enable-gpl --enable-version3)",
        license_url: "https://github.com/FFmpeg/FFmpeg/blob/master/LICENSE.md",
        source_url: "https://github.com/FFmpeg/FFmpeg/tree/38b88335f9",
        members: FFMPEG_MEMBERS,
    },
    MediaArchivePin {
        id: "mpv",
        label: "mpv",
        version: "20261111",
        revision: "git-bcde6b93cc",
        url: "https://github.com/shinchiro/mpv-winbuild-cmake/releases/download/20261111/mpv-x86_64-20261111-git-bcde6b93cc.7z",
        size: 34_181_485,
        sha256: "f259b5fd4b5c395617c948a4fadcdf55bba1c5282fb7c13e88626b3f71072baf",
        publisher: "shinchiro (mpv-winbuild-cmake)",
        license: "GPL-2.0-or-later",
        license_url: "https://github.com/mpv-player/mpv/blob/master/Copyright",
        source_url: "https://github.com/mpv-player/mpv/tree/bcde6b93cca4d128d84e1a60d1a6db2cd81c889e",
        members: MPV_MEMBERS,
    },
];

const MEDIA_DIR: &str = "media";

/// State of the installed runtime as the UI should present it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaHealth {
    /// All three executables exist; their hashes are being checked.
    Checking,
    /// All pinned executables exist and match their SHA-256.
    Verified,
    /// One or more required executables are absent.
    Missing { tools: Vec<String> },
    /// Everything exists but at least one hash differs from the pin.
    Invalid { problems: Vec<String> },
}

impl MediaHealth {
    /// True while features that need the tools may reasonably try to use them.
    pub fn usable(&self) -> bool {
        matches!(self, Self::Verified | Self::Checking)
    }

    pub fn is_verified(&self) -> bool {
        matches!(self, Self::Verified)
    }

    pub fn summary(&self) -> String {
        match self {
            Self::Checking => "Checking media components…".to_owned(),
            Self::Verified => "Media components verified".to_owned(),
            Self::Missing { tools } => {
                format!("Media components missing: {}", tools.join(", "))
            }
            Self::Invalid { problems } => {
                format!(
                    "Media components failed verification: {}",
                    problems.join("; ")
                )
            }
        }
    }
}

/// Directory resolution result kept by the app for the whole session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaLocation {
    /// Where the executables are looked up and installed.
    pub directory: PathBuf,
    /// Where a download writes when the user accepts the consent panel.
    pub install_target: PathBuf,
    pub exe_dir: PathBuf,
    pub fallback_dir: PathBuf,
    /// Set when `--media-dir` named the directory explicitly.
    pub explicit: bool,
}

/// Media tools plus the directory policy that produced them.
#[derive(Clone, Debug)]
pub struct MediaConfiguration {
    pub tools: MediaTools,
    pub location: MediaLocation,
}

impl MediaConfiguration {
    pub fn from_location(location: MediaLocation) -> Self {
        let tools = MediaTools::from_directory(&location.directory);
        Self { tools, location }
    }

    /// A directory the user selected (or passed with `--media-dir`).
    pub fn explicit(directory: PathBuf) -> Self {
        let exe_dir = directory
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| directory.clone());
        let location = MediaLocation {
            install_target: directory.clone(),
            directory,
            exe_dir,
            fallback_dir: PathBuf::new(),
            explicit: true,
        };
        Self::from_location(location)
    }

    /// `<exe dir>\media\` first, then the per-user fallback.
    pub fn discover() -> Result<Self> {
        let executable = std::env::current_exe().context("Find the Clip Studio executable")?;
        let exe_dir = executable
            .parent()
            .context("Find the Clip Studio installation directory")?;
        let local_app_data = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| exe_dir.join("data"));
        Ok(Self::from_location(resolve_location(
            exe_dir,
            &local_app_data,
        )))
    }
}

/// Lookup order: the executable's own `media\` directory first, then the
/// per-user application data directory.
pub fn lookup_order(exe_dir: &Path, local_app_data: &Path) -> [PathBuf; 2] {
    [
        exe_dir.join(MEDIA_DIR),
        local_app_data
            .join("NoiseToggle")
            .join("ClipStudio")
            .join(MEDIA_DIR),
    ]
}

/// Pick the directory to read and, if needed, install into.
pub fn resolve_location(exe_dir: &Path, local_app_data: &Path) -> MediaLocation {
    let [exe_media, fallback] = lookup_order(exe_dir, local_app_data);
    let directory = if has_all_tools(&exe_media) {
        exe_media.clone()
    } else if has_all_tools(&fallback) {
        fallback.clone()
    } else if directory_is_writable(&exe_media) {
        exe_media.clone()
    } else {
        fallback.clone()
    };
    MediaLocation {
        install_target: directory.clone(),
        directory,
        exe_dir: exe_dir.to_path_buf(),
        fallback_dir: fallback,
        explicit: false,
    }
}

fn has_all_tools(directory: &Path) -> bool {
    tool_pins()
        .iter()
        .all(|(name, _)| directory.join(name).is_file())
}

/// True when a probe file can be created in `directory` (creating it first).
fn directory_is_writable(directory: &Path) -> bool {
    if fs::create_dir_all(directory).is_err() {
        return false;
    }
    let probe = directory.join(format!(".clip-studio-write-{}", std::process::id()));
    match OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(file) => {
            drop(file);
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// `(file name, pinned SHA-256)` for every required executable.
pub fn tool_pins() -> Vec<(&'static str, &'static str)> {
    let mut tools = Vec::new();
    for archive in MEDIA_ARCHIVES {
        for member in archive.members {
            if !member.target.contains('/') && member.target.ends_with(".exe") {
                tools.push((member.target, member.sha256));
            }
        }
    }
    tools
}

pub fn total_download_size() -> u64 {
    MEDIA_ARCHIVES.iter().map(|archive| archive.size).sum()
}

/// Existence-only check used at startup (hash verification follows on a
/// worker thread).
pub fn quick_health(directory: &Path) -> MediaHealth {
    let missing = tool_pins()
        .into_iter()
        .filter(|(name, _)| !directory.join(name).is_file())
        .map(|(name, _)| name.to_owned())
        .collect::<Vec<_>>();
    if missing.is_empty() {
        MediaHealth::Checking
    } else {
        MediaHealth::Missing { tools: missing }
    }
}

/// Full verification: existence plus SHA-256 against the pins.
pub fn check_health(directory: &Path) -> MediaHealth {
    let mut missing = Vec::new();
    let mut problems = Vec::new();
    for (name, expected) in tool_pins() {
        let path = directory.join(name);
        if !path.is_file() {
            missing.push(name.to_owned());
            continue;
        }
        match sha256_file(&path) {
            Ok(actual) if actual == expected => {}
            Ok(actual) => problems.push(format!("{name} hash {actual} != pinned {expected}")),
            Err(error) => problems.push(format!("{name}: {error}")),
        }
    }
    if !missing.is_empty() {
        MediaHealth::Missing { tools: missing }
    } else if !problems.is_empty() {
        MediaHealth::Invalid { problems }
    } else {
        MediaHealth::Verified
    }
}

/// Lowercase hex SHA-256 of a byte slice.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex(&digest)
}

/// Streamed lowercase hex SHA-256 of a file.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file =
        fs::File::open(path).with_context(|| format!("Open {} for hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

/// True when `path` hashes to `expected` (lowercase hex).
pub fn verify_sha256(path: &Path, expected: &str) -> Result<bool> {
    Ok(sha256_file(path)? == expected)
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push(DIGITS[(byte >> 4) as usize] as char);
        text.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    text
}

/// One member to move from the extraction directory into the media directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtractionStep<'a> {
    pub member: &'a MediaMemberPin,
    /// `destination/<member.target>` (relative to the temp extraction root).
    pub staged: &'a str,
}

/// The exact members extracted from one archive, in pin order.
pub fn extraction_plan(archive: &'static MediaArchivePin) -> Vec<ExtractionStep<'static>> {
    archive
        .members
        .iter()
        .map(|member| ExtractionStep {
            member,
            staged: member.path,
        })
        .collect()
}

/// Arguments for Windows `tar.exe`: extract only the pinned members.
pub fn extraction_arguments(
    archive: &Path,
    destination: &Path,
    pin: &MediaArchivePin,
) -> Vec<OsString> {
    let mut arguments = vec![
        OsString::from("-xf"),
        archive.as_os_str().to_owned(),
        OsString::from("-C"),
        destination.as_os_str().to_owned(),
    ];
    arguments.extend(pin.members.iter().map(|member| OsString::from(member.path)));
    arguments
}

/// Absolute path of the bsdtar shipped with Windows 10 1803 and later.
pub fn tar_executable() -> PathBuf {
    std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:\\Windows"))
        .join("System32")
        .join("tar.exe")
}

/// Progress reported by [`install_media`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallProgress {
    pub archive_index: usize,
    pub archive_count: usize,
    pub archive: String,
    pub stage: InstallStage,
    pub received: u64,
    pub total: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallStage {
    Downloading,
    Extracting,
    Installing,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InstallOutcome {
    /// Archive ids that were downloaded and installed.
    pub installed: Vec<String>,
    /// Archive ids whose files were already present and correct.
    pub skipped: Vec<String>,
}

/// Download, verify, extract and install every missing media archive.
///
/// The caller supplies a writable temporary parent (normally the media
/// directory's parent). Partials live only inside that temp directory and are
/// deleted with it on success, failure or cancellation.
pub fn install_media(
    target_dir: &Path,
    temp_parent: &Path,
    mut progress: impl FnMut(InstallProgress),
    cancel: &AtomicBool,
) -> Result<InstallOutcome> {
    fs::create_dir_all(target_dir)
        .with_context(|| format!("Create media directory {}", target_dir.display()))?;
    fs::create_dir_all(temp_parent)
        .with_context(|| format!("Create media temp directory {}", temp_parent.display()))?;
    let work = tempfile::Builder::new()
        .prefix("clip-studio-media-")
        .tempdir_in(temp_parent)
        .context("Create a temporary media download directory")?;

    let needed = MEDIA_ARCHIVES
        .iter()
        .filter(|archive| archive_needed(archive, target_dir))
        .collect::<Vec<_>>();
    let archive_count = needed.len();
    let mut outcome = InstallOutcome::default();
    for archive in MEDIA_ARCHIVES {
        if !needed.iter().any(|chosen| chosen.id == archive.id) {
            outcome.skipped.push(archive.id.to_owned());
        }
    }

    for (index, archive) in needed.into_iter().enumerate() {
        check_cancel(cancel)?;
        let archive_name = archive_file_name(archive);
        let partial_path = work.path().join(format!("{archive_name}.partial"));
        let archive_path = work.path().join(archive_name);
        let report = |stage: InstallStage, received: u64, total: u64| InstallProgress {
            archive_index: index + 1,
            archive_count,
            archive: archive.label.to_owned(),
            stage,
            received,
            total,
        };
        progress(report(InstallStage::Downloading, 0, archive.size));
        download_archive(archive, &partial_path, cancel, |received, total| {
            progress(report(InstallStage::Downloading, received, total));
        })?;
        fs::rename(&partial_path, &archive_path)
            .with_context(|| format!("Finish the {} download", archive.label))?;

        progress(report(InstallStage::Extracting, archive.size, archive.size));
        let extract_dir = work.path().join(format!("extract-{}", archive.id));
        fs::create_dir_all(&extract_dir)?;
        extract_members(archive, &archive_path, &extract_dir, cancel)?;

        progress(report(InstallStage::Installing, archive.size, archive.size));
        verify_extracted(archive, &extract_dir)?;
        for member in archive.members {
            check_cancel(cancel)?;
            install_member(
                &extract_dir.join(member.path),
                &target_dir.join(member.target),
            )?;
        }
        let _ = fs::remove_file(&archive_path);
        outcome.installed.push(archive.id.to_owned());
    }

    write_notices(target_dir)?;
    let health = check_health(target_dir);
    ensure!(
        matches!(health, MediaHealth::Verified),
        "Media installation did not verify: {}",
        health.summary()
    );
    Ok(outcome)
}

fn archive_needed(archive: &MediaArchivePin, target_dir: &Path) -> bool {
    archive
        .members
        .iter()
        .filter(|member| member.target.ends_with(".exe"))
        .any(|member| {
            let path = target_dir.join(member.target);
            !path.is_file() || sha256_file(&path).map_or(true, |hash| hash != member.sha256)
        })
}

fn archive_file_name(archive: &MediaArchivePin) -> &'static str {
    archive
        .url
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(archive.id)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("Media download cancelled");
    }
    Ok(())
}

fn download_archive(
    archive: &MediaArchivePin,
    destination: &Path,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64, u64),
) -> Result<()> {
    ensure!(
        archive.url.starts_with("https://"),
        "Refusing a non-HTTPS media URL"
    );
    let result = (|| -> Result<()> {
        let client = reqwest::blocking::Client::builder()
            .https_only(true)
            .connect_timeout(std::time::Duration::from_secs(15))
            .timeout(std::time::Duration::from_secs(60 * 60))
            .build()
            .context("Create the media download client")?;
        let mut response = client
            .get(archive.url)
            .send()
            .with_context(|| format!("Download {}", archive.label))?;
        ensure!(
            response.status().is_success(),
            "Downloading {} failed: HTTP {}",
            archive.label,
            response.status()
        );
        if let Some(length) = response.content_length() {
            ensure!(
                length == archive.size,
                "{} is {length} bytes, expected the pinned {} bytes",
                archive.label,
                archive.size
            );
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(destination)
            .with_context(|| format!("Create {}", destination.display()))?;
        let mut hasher = Sha256::new();
        let mut received = 0u64;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            check_cancel(cancel)?;
            let read = response
                .read(&mut buffer)
                .context("Read the media download")?;
            if read == 0 {
                break;
            }
            received += read as u64;
            ensure!(
                received <= archive.size,
                "{} exceeded its pinned size ({} bytes)",
                archive.label,
                archive.size
            );
            hasher.update(&buffer[..read]);
            file.write_all(&buffer[..read])?;
            progress(received, archive.size);
        }
        ensure!(
            received == archive.size,
            "{} downloaded {received} bytes, expected {}",
            archive.label,
            archive.size
        );
        file.flush()?;
        file.sync_all()?;
        drop(file);
        let actual = hex(&hasher.finalize());
        ensure!(
            actual == archive.sha256,
            "{} SHA-256 {actual} does not match the pinned {}",
            archive.label,
            archive.sha256
        );
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(destination);
    }
    result
}

fn extract_members(
    archive: &MediaArchivePin,
    archive_path: &Path,
    destination: &Path,
    cancel: &AtomicBool,
) -> Result<()> {
    check_cancel(cancel)?;
    let tar = tar_executable();
    ensure!(
        tar.is_file(),
        "Windows tar.exe was not found at {}",
        tar.display()
    );
    let mut command = Command::new(&tar);
    command
        .args(extraction_arguments(archive_path, destination, archive))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command
        .output()
        .with_context(|| format!("Run {} for {}", tar.display(), archive.label))?;
    check_cancel(cancel)?;
    ensure!(
        output.status.success(),
        "Extracting {} failed: {}",
        archive.label,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

fn verify_extracted(archive: &MediaArchivePin, extract_dir: &Path) -> Result<()> {
    for member in archive.members {
        let path = extract_dir.join(member.path);
        ensure!(
            path.is_file(),
            "{} was not extracted from {}",
            member.path,
            archive.label
        );
        let actual = sha256_file(&path)?;
        ensure!(
            actual == member.sha256,
            "{} from {} hashes to {actual}, expected {}",
            member.path,
            archive.label,
            member.sha256
        );
    }
    Ok(())
}

/// Move one verified file into place without ever leaving a partial executable
/// under its final name: copy to a sibling temp name, sync it, then rename.
fn install_member(staged: &Path, target: &Path) -> Result<()> {
    let parent = target
        .parent()
        .with_context(|| format!("Find the parent of {}", target.display()))?;
    fs::create_dir_all(parent)?;
    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("media");
    let temporary = parent.join(format!(".{file_name}.tmp-{}", std::process::id()));
    fs::copy(staged, &temporary).with_context(|| format!("Stage {}", target.display()))?;
    if let Ok(file) = OpenOptions::new().write(true).open(&temporary) {
        let _ = file.sync_all();
    }
    // Keep the previous file until the new one is in place, so a rename failure
    // cannot leave the tool missing.
    let backup = parent.join(format!(".{file_name}.old-{}", std::process::id()));
    let had_previous = target.exists();
    if had_previous {
        fs::rename(target, &backup)
            .with_context(|| format!("Stash the previous {}", target.display()))?;
    }
    let result =
        fs::rename(&temporary, target).with_context(|| format!("Install {}", target.display()));
    match result {
        Ok(()) => {
            if had_previous {
                let _ = fs::remove_file(&backup);
            }
            Ok(())
        }
        Err(error) => {
            if had_previous {
                let _ = fs::rename(&backup, target);
            }
            let _ = fs::remove_file(&temporary);
            Err(error)
        }
    }
}

/// `media\THIRD_PARTY_NOTICES.md`, generated from the pins.
pub fn third_party_notices() -> String {
    let mut text = String::new();
    text.push_str("# Third-party media components\n\n");
    text.push_str(
        "Clip Studio downloads these GPL programs from their publishers when you approve the \
         media download. They are not bundled with or redistributed by Clip Studio.\n\n",
    );
    for archive in MEDIA_ARCHIVES {
        text.push_str(&format!(
            "## {} {} ({})\n\n\
             - Publisher: {}\n\
             - License: {} ({})\n\
             - Source code: {}\n\
             - Download: {}\n\
             - Archive SHA-256: `{}`\n\n",
            archive.label,
            archive.version,
            archive.revision,
            archive.publisher,
            archive.license,
            archive.license_url,
            archive.source_url,
            archive.url,
            archive.sha256
        ));
        text.push_str("Installed files:\n\n");
        for member in archive.members {
            text.push_str(&format!(
                "- `{}` (SHA-256 `{}`)\n",
                member.target, member.sha256
            ));
        }
        text.push('\n');
    }
    text
}

fn write_notices(target_dir: &Path) -> Result<()> {
    let final_path = target_dir.join("THIRD_PARTY_NOTICES.md");
    let temporary = target_dir.join(".THIRD_PARTY_NOTICES.md.tmp");
    fs::write(&temporary, third_party_notices())
        .with_context(|| format!("Write {}", final_path.display()))?;
    if final_path.exists() {
        let _ = fs::remove_file(&final_path);
    }
    fs::rename(&temporary, &final_path)
        .with_context(|| format!("Install {}", final_path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_are_complete_and_https_only() {
        assert_eq!(MEDIA_ARCHIVES.len(), 2);
        for archive in MEDIA_ARCHIVES {
            assert!(archive.url.starts_with("https://"));
            assert_eq!(archive.sha256.len(), 64);
            assert!(archive.sha256.chars().all(|c| c.is_ascii_hexdigit()));
            assert!(archive.size > 0);
            assert!(!archive.members.is_empty());
            for member in archive.members {
                assert_eq!(member.sha256.len(), 64);
            }
        }
        let tools = tool_pins();
        assert_eq!(tools.len(), 3);
        assert!(tools.contains(&(
            "ffmpeg.exe",
            "ad8f211bc894755e0061c55ab280ae00e8d3d4f15a8cc4372b24cfa247b5942e"
        )));
        assert!(tools.contains(&(
            "ffprobe.exe",
            "9df3b0b5275e830961df6d94e1f7a71121a7abd5ff708e9fec8a0b6084a55015"
        )));
        assert!(tools.contains(&(
            "mpv.exe",
            "3ea89fe7a4284b25dff3c72e1bde83e27324c90cfc4a074fe679293d19ee7c85"
        )));
        assert_eq!(total_download_size(), 266_085_149 + 34_181_485);
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("sample.bin");
        fs::write(&file, b"abc").unwrap();
        assert_eq!(
            sha256_file(&file).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(verify_sha256(&file, &sha256_hex(b"abc")).unwrap());
        assert!(!verify_sha256(&file, &sha256_hex(b"abcd")).unwrap());
    }

    #[test]
    fn extraction_plan_matches_the_pinned_members() {
        let ffmpeg = &MEDIA_ARCHIVES[0];
        let plan = extraction_plan(ffmpeg);
        assert_eq!(plan.len(), 4);
        assert_eq!(plan[0].staged, "ffmpeg-8.1.2-full_build/bin/ffmpeg.exe");
        assert_eq!(plan[0].member.target, "ffmpeg.exe");
        assert_eq!(plan[2].member.target, "licenses/FFmpeg-LICENSE.txt");

        let mpv = &MEDIA_ARCHIVES[1];
        let plan = extraction_plan(mpv);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].member.target, "mpv.exe");
    }

    #[test]
    fn tar_arguments_name_only_the_pinned_members() {
        let pin = &MEDIA_ARCHIVES[0];
        let arguments = extraction_arguments(
            Path::new("C:\\temp\\ffmpeg.zip"),
            Path::new("C:\\temp\\extract"),
            pin,
        );
        assert_eq!(arguments[0], "-xf");
        assert_eq!(arguments[1], "C:\\temp\\ffmpeg.zip");
        assert_eq!(arguments[2], "-C");
        assert_eq!(arguments[3], "C:\\temp\\extract");
        assert_eq!(arguments.len(), 4 + pin.members.len());
        assert_eq!(arguments[4], "ffmpeg-8.1.2-full_build/bin/ffmpeg.exe");
    }

    #[test]
    fn notices_credit_publishers_and_licenses() {
        let notices = third_party_notices();
        assert!(notices.contains("FFmpeg"));
        assert!(notices.contains("GPL-3.0-or-later"));
        assert!(notices.contains("mpv"));
        assert!(notices.contains("GPL-2.0-or-later"));
        assert!(notices.contains("GyanD"));
        assert!(notices.contains("shinchiro"));
        assert!(notices.contains("https://github.com/FFmpeg/FFmpeg"));
        assert!(notices.contains("https://github.com/mpv-player/mpv"));
    }

    #[test]
    fn media_lookup_prefers_the_executable_directory() -> Result<()> {
        let exe = tempfile::tempdir()?;
        let local = tempfile::tempdir()?;
        let [first, second] = lookup_order(exe.path(), local.path());
        assert_eq!(first, exe.path().join("media"));
        assert_eq!(
            second,
            local
                .path()
                .join("NoiseToggle")
                .join("ClipStudio")
                .join("media")
        );

        let location = resolve_location(exe.path(), local.path());
        assert_eq!(location.directory, first);
        assert_eq!(location.install_target, first);
        assert!(!location.explicit);

        // A complete fallback is used when the executable directory has none.
        fs::create_dir_all(&second)?;
        for (name, _) in tool_pins() {
            fs::write(second.join(name), b"stub")?;
        }
        let location = resolve_location(exe.path(), local.path());
        assert_eq!(location.directory, second);

        // Once the executable directory is complete it wins again.
        fs::create_dir_all(&first)?;
        for (name, _) in tool_pins() {
            fs::write(first.join(name), b"stub")?;
        }
        let location = resolve_location(exe.path(), local.path());
        assert_eq!(location.directory, first);
        Ok(())
    }

    #[test]
    fn media_lookup_falls_back_when_the_executable_directory_is_not_writable() -> Result<()> {
        let root = tempfile::tempdir()?;
        // Use a *file* as the executable "directory": creating `<file>/media`
        // must fail, so the per-user fallback becomes the install target.
        let not_a_directory = root.path().join("ClipStudio.exe");
        fs::write(&not_a_directory, b"exe")?;
        let local = tempfile::tempdir()?;
        let location = resolve_location(&not_a_directory, local.path());
        assert_eq!(
            location.directory,
            local
                .path()
                .join("NoiseToggle")
                .join("ClipStudio")
                .join("media")
        );
        assert_eq!(location.install_target, location.directory);
        Ok(())
    }

    #[test]
    fn installing_a_member_replaces_an_existing_file_and_cleans_up() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let staged = folder.path().join("staged.exe");
        fs::write(&staged, b"new bytes")?;
        let target_dir = folder.path().join("media");
        fs::create_dir_all(&target_dir)?;
        let target = target_dir.join("ffmpeg.exe");
        fs::write(&target, b"old bytes")?;

        install_member(&staged, &target)?;
        assert_eq!(fs::read(&target)?, b"new bytes");
        let leftovers = fs::read_dir(&target_dir)?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(leftovers, vec!["ffmpeg.exe".to_owned()]);
        Ok(())
    }

    #[test]
    fn quick_health_reports_missing_tools_and_checking_when_present() -> Result<()> {
        let folder = tempfile::tempdir()?;
        match quick_health(folder.path()) {
            MediaHealth::Missing { tools } => assert_eq!(tools.len(), 3),
            other => panic!("expected missing, got {other:?}"),
        }
        for (name, _) in tool_pins() {
            fs::write(folder.path().join(name), b"stub")?;
        }
        assert_eq!(quick_health(folder.path()), MediaHealth::Checking);
        // Arbitrary bytes never match the pins.
        assert!(matches!(
            check_health(folder.path()),
            MediaHealth::Invalid { .. }
        ));
        Ok(())
    }
}
