//! Real-network check of the consent-based media downloader.
//!
//! Ignored by default because it downloads roughly 300 MB. Run explicitly:
//!
//! ```text
//! cargo test -p noisetoggle-clip-studio --test media_download -- --ignored --nocapture
//! ```
#![cfg(windows)]

use std::sync::atomic::AtomicBool;
use std::time::Instant;

use noisetoggle_clip_studio::media_install::{self, InstallStage, MediaHealth};

#[test]
#[ignore = "downloads about 300 MB from the pinned GitHub URLs"]
fn downloads_and_installs_the_pinned_media_runtime() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let target = root.path().join("media");
    let started = Instant::now();
    let mut last_archive = String::new();
    let outcome = media_install::install_media(
        &target,
        root.path(),
        |progress| {
            if progress.archive != last_archive || progress.stage == InstallStage::Installing {
                eprintln!(
                    "{} {:?} {}/{} · {} / {} bytes",
                    progress.archive,
                    progress.stage,
                    progress.archive_index,
                    progress.archive_count,
                    progress.received,
                    progress.total
                );
                last_archive = progress.archive.clone();
            }
        },
        &AtomicBool::new(false),
    )?;
    let elapsed = started.elapsed();
    eprintln!(
        "installed {:?}; total download size {} bytes; elapsed {:?}",
        outcome.installed,
        media_install::total_download_size(),
        elapsed
    );

    assert_eq!(outcome.installed.len(), 2);
    assert_eq!(media_install::check_health(&target), MediaHealth::Verified);
    for name in [
        "ffmpeg.exe",
        "ffprobe.exe",
        "mpv.exe",
        "THIRD_PARTY_NOTICES.md",
    ] {
        assert!(target.join(name).is_file(), "{name} was not installed");
    }
    assert!(
        target.join("licenses").join("FFmpeg-LICENSE.txt").is_file(),
        "the FFmpeg license file was not installed"
    );
    assert!(
        std::fs::read_to_string(target.join("THIRD_PARTY_NOTICES.md"))?
            .contains("GPL-3.0-or-later")
    );
    Ok(())
}
