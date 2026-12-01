//! Verified package download.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use reqwest::StatusCode;
use sha2::{Digest, Sha256};

use crate::config::UpdaterConfig;
use crate::error::{Result, UpdateError};
use crate::net;
use crate::status::ReleaseInfo;
use crate::verify;

/// Remove every `*.partial` file in `downloads_dir`. Called at controller
/// startup and before each download.
pub fn clean_partials(downloads_dir: &Path) -> Result<()> {
    let entries = match fs::read_dir(downloads_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "partial") {
            let _ = fs::remove_file(path);
        }
    }
    Ok(())
}

fn remove_quiet(path: &Path) {
    let _ = fs::remove_file(path);
}

/// Download, stream-verify and atomically stage `info`'s package.
///
/// The bytes are written to `downloads/<name>.partial` (exclusive create),
/// the size and SHA-256 are checked while streaming, the file is flushed and
/// synced, and only then renamed to its final name. Any mismatch or
/// cancellation deletes the partial file.
pub fn download_verified<F>(
    cfg: &UpdaterConfig,
    info: &ReleaseInfo,
    mut progress: F,
    cancel: &AtomicBool,
) -> Result<PathBuf>
where
    F: FnMut(u64, u64),
{
    let dir = cfg.downloads_dir();
    fs::create_dir_all(&dir)?;
    clean_partials(&dir)?;

    let url = cfg.download_url(&info.tag, &info.asset_name);
    let client = net::download_client()?;
    let partial = dir.join(format!("{}.partial", info.asset_name));
    remove_quiet(&partial);

    if let Err(error) = stream_to_partial(&client, &url, &partial, info, &mut progress, cancel) {
        remove_quiet(&partial);
        return Err(error);
    }

    let final_path = dir.join(&info.asset_name);
    if final_path.exists() {
        fs::remove_file(&final_path)?;
    }
    fs::rename(&partial, &final_path)?;
    clean_other_packages(&dir, &info.asset_name);
    Ok(final_path)
}

fn open_stream(
    client: &reqwest::blocking::Client,
    url: &str,
) -> Result<reqwest::blocking::Response> {
    let mut attempt = 0_u32;
    loop {
        match client.get(url).send() {
            Ok(response) => return Ok(response),
            Err(error) => {
                if attempt < 2 {
                    std::thread::sleep(net::retry_backoff(attempt));
                    attempt += 1;
                } else {
                    return Err(error.into());
                }
            }
        }
    }
}

fn stream_to_partial<F>(
    client: &reqwest::blocking::Client,
    url: &str,
    partial: &Path,
    info: &ReleaseInfo,
    progress: &mut F,
    cancel: &AtomicBool,
) -> Result<()>
where
    F: FnMut(u64, u64),
{
    if cancel.load(Ordering::Relaxed) {
        return Err(UpdateError::cancelled());
    }
    let response = open_stream(client, url)?;
    if response.status() != StatusCode::OK {
        return Err(UpdateError::http(format!(
            "package download returned HTTP {}",
            response.status()
        )));
    }
    if let Some(length) = response.content_length()
        && length != info.size
    {
        return Err(UpdateError::hash(format!(
            "server advertises {length} bytes, manifest says {}",
            info.size
        )));
    }

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(partial)?;
    let mut reader = response;
    let mut hasher = Sha256::new();
    let mut received = 0_u64;
    let mut buffer = vec![0_u8; 64 * 1024];
    progress(0, info.size);

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(UpdateError::cancelled());
        }
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        received += read as u64;
        if received > info.size {
            return Err(UpdateError::hash(
                "download exceeded the manifest's declared size",
            ));
        }
        hasher.update(&buffer[..read]);
        file.write_all(&buffer[..read])?;
        progress(received, info.size);
    }

    if received != info.size {
        return Err(UpdateError::hash(format!(
            "received {received} of {} bytes",
            info.size
        )));
    }
    file.flush()?;
    file.sync_all()?;

    let digest = verify::hex(&hasher.finalize());
    if digest != info.sha256 {
        return Err(UpdateError::hash(format!(
            "download SHA-256 {digest} does not match manifest {}",
            info.sha256
        )));
    }
    Ok(())
}

fn clean_other_packages(dir: &Path, keep: &str) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_keep = path.file_name().and_then(|name| name.to_str()) == Some(keep);
        if !is_keep && path.is_file() {
            let _ = fs::remove_file(path);
        }
    }
}
