//! Pinned media runtime import for `--import-legacy`.
//!
//! FFmpeg, FFprobe and mpv are never redistributed. The combined installer of
//! an older release did bundle them, so a reinstall can copy the exact pinned
//! executables that are already on disk instead of downloading them again.
//! Only files whose SHA-256 equals the pin are imported, and the copy is
//! verified again after it lands. An existing valid `media\` directory is
//! preserved untouched.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::E_FAIL;
use windows::core::{Error, Result};

pub const FFMPEG_SHA256: &str = "ad8f211bc894755e0061c55ab280ae00e8d3d4f15a8cc4372b24cfa247b5942e";
pub const FFPROBE_SHA256: &str = "9df3b0b5275e830961df6d94e1f7a71121a7abd5ff708e9fec8a0b6084a55015";
pub const MPV_SHA256: &str = "3ea89fe7a4284b25dff3c72e1bde83e27324c90cfc4a074fe679293d19ee7c85";

pub const MEDIA_PINS: [(&str, &str); 3] = [
    ("ffmpeg.exe", FFMPEG_SHA256),
    ("ffprobe.exe", FFPROBE_SHA256),
    ("mpv.exe", MPV_SHA256),
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Import {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub sha256: [u8; 32],
}

pub fn parse_hex(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut value = [0_u8; 32];
    for (index, byte) in value.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(value)
}

pub fn sha256_hex(data: &[u8]) -> String {
    crate::bundle::sha256(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn file_sha256(path: &Path) -> io::Result<Option<[u8; 32]>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(crate::bundle::sha256(&data))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// True when every pinned runtime already sits in `media_dir` with the
/// expected hash. Such a directory is never modified on reinstall or update.
pub fn media_is_valid(media_dir: &Path) -> bool {
    MEDIA_PINS.iter().all(|(name, hex)| {
        let Some(expected) = parse_hex(hex) else {
            return false;
        };
        matches!(file_sha256(&media_dir.join(name)), Ok(Some(actual)) if actual == expected)
    })
}

/// Plan an import from an older combined install's `media\` directory.
/// Returns an empty plan when the destination is already valid.
pub fn plan_import(source_install_dir: &Path, media_dir: &Path) -> Vec<Import> {
    plan_import_with(source_install_dir, media_dir, &MEDIA_PINS, |path| {
        file_sha256(path).ok().flatten()
    })
}

fn plan_import_with(
    source_install_dir: &Path,
    media_dir: &Path,
    pins: &[(&str, &str)],
    hash: impl Fn(&Path) -> Option<[u8; 32]>,
) -> Vec<Import> {
    if pins.iter().all(|(name, hex)| {
        matches!(
            (parse_hex(hex), hash(&media_dir.join(name))),
            (Some(expected), Some(actual)) if expected == actual
        )
    }) {
        return Vec::new();
    }

    let source_media = source_install_dir.join("media");
    let mut imports = Vec::new();
    for (name, hex) in pins {
        let Some(expected) = parse_hex(hex) else {
            continue;
        };
        // Never overwrite a destination that already holds the pinned bytes.
        if hash(&media_dir.join(name)) == Some(expected) {
            continue;
        }
        let source = source_media.join(name);
        if hash(&source) != Some(expected) {
            continue;
        }
        imports.push(Import {
            source,
            destination: media_dir.join(name),
            sha256: expected,
        });
    }
    imports
}

/// Copy each import through a temporary file in the destination directory,
/// verify the copied bytes against the pin, then rename into place.
pub fn apply_imports(imports: &[Import], media_dir: &Path) -> Result<()> {
    fs::create_dir_all(media_dir).map_err(io_error)?;
    for (index, import) in imports.iter().enumerate() {
        let temporary = media_dir.join(format!(
            ".noisetoggle-import-{}-{index}.tmp",
            std::process::id()
        ));
        fs::copy(&import.source, &temporary).map_err(io_error)?;
        let actual = file_sha256(&temporary).map_err(io_error)?;
        if actual != Some(import.sha256) {
            let _ = fs::remove_file(&temporary);
            return Err(Error::new(
                E_FAIL,
                format!(
                    "Imported media file failed verification: {}",
                    import.source.display()
                ),
            ));
        }
        fs::rename(&temporary, &import.destination).map_err(io_error)?;
    }
    Ok(())
}

fn io_error(error: io::Error) -> Error {
    Error::new(E_FAIL, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "clip-studio-media-test-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn imports_only_files_that_match_a_pin_and_preserves_a_valid_directory() {
        let temp = TempDir::new();
        let source = temp.path().join("legacy");
        let source_media = source.join("media");
        fs::create_dir_all(&source_media).unwrap();
        fs::write(source_media.join("ffmpeg.exe"), b"pinned ffmpeg").unwrap();
        fs::write(source_media.join("ffprobe.exe"), b"wrong bytes").unwrap();
        fs::write(source_media.join("mpv.exe"), b"pinned mpv").unwrap();

        let ffmpeg = sha256_hex(b"pinned ffmpeg");
        let ffprobe = sha256_hex(b"expected ffprobe");
        let mpv = sha256_hex(b"pinned mpv");

        let media = temp.path().join("new").join("media");
        let plan = plan_import_with(
            &source,
            &media,
            &[
                ("ffmpeg.exe", ffmpeg.as_str()),
                ("ffprobe.exe", ffprobe.as_str()),
                ("mpv.exe", mpv.as_str()),
            ],
            |path| fs::read(path).ok().map(|data| crate::bundle::sha256(&data)),
        );
        assert_eq!(plan.len(), 2);
        assert_eq!(
            plan.iter()
                .map(|import| import.destination.file_name().unwrap().to_owned())
                .collect::<Vec<_>>(),
            vec![
                std::ffi::OsString::from("ffmpeg.exe"),
                std::ffi::OsString::from("mpv.exe")
            ]
        );

        apply_imports(&plan, &media).unwrap();
        assert_eq!(
            fs::read(media.join("ffmpeg.exe")).unwrap(),
            b"pinned ffmpeg"
        );
        assert_eq!(fs::read(media.join("mpv.exe")).unwrap(), b"pinned mpv");
        assert!(!media.join("ffprobe.exe").exists());

        // A second plan against the now-valid (partial) directory still wants
        // ffprobe, but no source matches, so nothing is imported or removed.
        let again = plan_import_with(
            &source,
            &media,
            &[
                ("ffmpeg.exe", ffmpeg.as_str()),
                ("ffprobe.exe", ffprobe.as_str()),
                ("mpv.exe", mpv.as_str()),
            ],
            |path| fs::read(path).ok().map(|data| crate::bundle::sha256(&data)),
        );
        assert!(again.is_empty());
        assert_eq!(
            fs::read(media.join("ffmpeg.exe")).unwrap(),
            b"pinned ffmpeg"
        );
    }

    #[test]
    fn pinned_hashes_are_well_formed() {
        assert!(parse_hex(FFMPEG_SHA256).is_some());
        assert!(parse_hex(FFPROBE_SHA256).is_some());
        assert!(parse_hex(MPV_SHA256).is_some());
        assert!(parse_hex("nope").is_none());
    }
}
