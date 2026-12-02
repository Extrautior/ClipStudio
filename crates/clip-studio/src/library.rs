//! Persistent local recording library and metadata probing for NoiseToggle Clip Studio.
//!
//! The public API is deliberately small:
//! - `Catalog::open(database, CatalogOptions)` opens SQLite and starts one bounded I/O worker.
//! - `add_folder` / `add_common_folders` / `remove_folder` / `rescan` manage recording roots.
//! - `page(LibraryQuery)` returns a `Page<Recording>` for search, filters, favorites and sorting.
//! - `import_recording` safely copies an external video into a configured folder.
//! - `set_favorite`, `set_correction`, `rename_recording` and `delete_recording` update the library.
//! - `poll_events` drains coalescible notifications for an already-open GUI.
//! - `status` reports worker and index counts without blocking on filesystem work.
//! - `probe(ffprobe, path)` reads video, audio and colour metadata through FFprobe.
//!
//! The worker owns filesystem notifications, waits for files to settle, invokes FFprobe, and
//! writes metadata. Public queries use short-lived SQLite connections, so a large scan cannot
//! hold a database lock that makes the GUI stall. Original files are only renamed or deleted by
//! the explicit methods below.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;
use walkdir::WalkDir;

use crate::companion_audio::{CompanionAudio, CompanionMatch, CompanionOrigin};
use crate::media_process::media_command;
use crate::project::AudioTrackSettings;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;

const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "mov", "webm", "avi", "m4v", "mts", "m2ts", "wmv", "flv",
];
const MAX_PAGE_SIZE: usize = 5_000;
const EVENT_CAPACITY: usize = 512;
const WORK_CAPACITY: usize = 2048;
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PROBE_OUTPUT: usize = 8 * 1024 * 1024;
const RENAME_PAIR_TIMEOUT: Duration = Duration::from_millis(200);
/// Version of the extended per-stream audio metadata written by this build.
pub const AUDIO_METADATA_VERSION: u8 = 2;

/// True when a stored multi-stream recording predates the extended audio
/// metadata (per-stream tag names and disposition), so its labels may be the
/// generic `Audio N` fallback rather than the file's own stream names.
pub fn audio_tracks_need_reprobe(tracks: &[AudioTrack]) -> bool {
    tracks.len() > 1
        && tracks.iter().any(|track| {
            track.metadata_version < AUDIO_METADATA_VERSION
                // Older builds stored the container handler ("SoundHandler")
                // as every stream's name; current probes never do.
                || is_generic_audio_handler_name(&track.name)
        })
}

/// True when the recording file no longer has the size and modification time
/// at which its row's stream metadata was probed, so that stored metadata may
/// describe an older version of the file and must be re-read before use.
///
/// This is the cheap per-open identity check (`CreateFileW` +
/// `GetFileInformationByHandle`, well under a millisecond on local storage); it
/// never reads media data. An unreadable or missing file returns `false`: the
/// stored names stay in place instead of paying for a probe that would fail,
/// and the indexer reports the missing file through its own path.
pub fn audio_metadata_file_changed(path: &Path, file_size: u64, modified_ns: i64) -> bool {
    file_stamp(path)
        .map(|stamp| stamp.len != file_size || stamp.modified_ns != modified_ns)
        .unwrap_or(false)
}

/// One audio stream in source order. `index` is relative to the audio streams, not FFprobe's
/// global stream index, so it is safe to use as an editor audio track identifier.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioTrack {
    pub index: u32,
    /// Version of the extended audio metadata stored in the library cache.
    pub metadata_version: u8,
    /// FFprobe's index in the complete stream list.
    pub stream_index: u32,
    pub name: String,
    pub codec: String,
    pub channels: u32,
    pub channel_layout: Option<String>,
    pub sample_rate: Option<u32>,
    pub language: Option<String>,
    pub duration_ms: Option<u64>,
    pub start_time_ms: Option<i64>,
    /// FFprobe disposition flags, retained without guessing what an unlabeled stream contains.
    pub disposition: BTreeMap<String, bool>,
}

impl AudioTrack {
    pub fn is_default(&self) -> bool {
        self.disposition.get("default").copied().unwrap_or(false)
    }
}

/// Builds the initial mix for a newly added recording. A clearly labeled
/// complete mix wins when the recording also labels separate source stems.
/// Existing project choices are applied by the caller without reclassifying.
pub fn initial_audio_track_settings(
    names: impl IntoIterator<Item = (u32, String)>,
) -> Vec<AudioTrackSettings> {
    initial_audio_track_settings_with_defaults(
        names
            .into_iter()
            .map(|(track_id, title)| (track_id, title, false)),
    )
}

/// Builds settings while retaining an explicit FFprobe default disposition. Exactly one stream is
/// enabled for a newly imported recording. The other streams remain available for audition and
/// explicit inclusion without being mixed into the initial edit.
pub fn initial_audio_track_settings_with_defaults(
    names: impl IntoIterator<Item = (u32, String, bool)>,
) -> Vec<AudioTrackSettings> {
    let mut used_labels = HashSet::new();
    let rows: Vec<_> = names
        .into_iter()
        .enumerate()
        .map(|(ordinal, (track_id, title, is_default))| {
            let settings = AudioTrackSettings {
                track_id,
                name: unique_audio_track_label(Some(&title), ordinal, &mut used_labels),
                ..Default::default()
            };
            (settings, is_default)
        })
        .collect();
    let mut tracks: Vec<_> = rows.iter().map(|(track, _)| track.clone()).collect();
    let default_ids: Vec<_> = rows
        .iter()
        .filter_map(|(track, is_default)| is_default.then_some(track.track_id))
        .collect();
    let selected = complete_mix_track(&tracks)
        .or_else(|| (default_ids.len() == 1).then(|| default_ids[0]))
        .or_else(|| tracks.first().map(|track| track.track_id));
    for track in &mut tracks {
        track.enabled = Some(track.track_id) == selected;
    }
    tracks
}

/// Builds initial settings directly from probed source tracks. This is the preferred import path
/// because it uses the default disposition and preserves unique, metadata-derived names.
pub fn initial_audio_track_settings_from_sources(
    sources: &[AudioTrack],
) -> Vec<AudioTrackSettings> {
    initial_audio_track_settings_with_defaults(
        sources
            .iter()
            .map(|track| (track.index, track.name.clone(), track.is_default())),
    )
}

/// Generic container handler names that do not describe one specific source. Some MP4
/// muxers put one of these in the `name` tag as well as `handler_name`, so it must not
/// shadow a real role name that arrives through `title` or `handler_name`.
const GENERIC_AUDIO_HANDLER_NAMES: &[&str] = &[
    "SoundHandler",
    "AudioHandler",
    "Sound Media Handler",
    "Audio Media Handler",
];

pub fn is_generic_audio_handler_name(value: &str) -> bool {
    GENERIC_AUDIO_HANDLER_NAMES
        .iter()
        .any(|generic| value.trim().eq_ignore_ascii_case(generic))
}

/// Chooses the best real role name from an audio stream's tags. FFprobe exposes the
/// MP4 `name` field as `tags.name`; Matroska and other containers usually use
/// `tags.title`, while `tags.handler_name` is the last fallback. A generic handler
/// value is skipped when a later field carries an actual name.
fn audio_track_tag_name(tags: Option<&Value>) -> Option<String> {
    let mut generic_fallback = None;
    for key in ["name", "title", "handler_name"] {
        let Some(value) = tags
            .and_then(|tags| tags.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        if !is_generic_audio_handler_name(value) {
            return Some(value.to_owned());
        }
        generic_fallback.get_or_insert(value);
    }
    generic_fallback.map(str::to_owned)
}

fn audio_track_label(title: Option<&str>, index: usize) -> String {
    title
        .map(str::trim)
        .filter(|title| !title.is_empty() && !is_generic_audio_handler_name(title))
        .map_or_else(|| format!("Audio {}", index + 1), str::to_owned)
}

fn unique_audio_track_label(
    title: Option<&str>,
    index: usize,
    used: &mut HashSet<String>,
) -> String {
    let base = audio_track_label(title, index);
    if used.insert(base.to_ascii_lowercase()) {
        return base;
    }
    for suffix in 2.. {
        let candidate = format!("{base} (Audio {suffix})");
        if used.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
    }
    unreachable!("an unbounded suffix search always finds a unique label")
}

fn complete_mix_track(tracks: &[AudioTrackSettings]) -> Option<u32> {
    // Shared with the preview/export routing so import-time selection and the
    // Combined mode always agree on which stream is the complete mix.
    crate::project::combined_audio_track_id(tracks)
}

/// Colour metadata copied from the video stream. `side_data` keeps HDR static metadata intact.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ColorMetadata {
    pub range: Option<String>,
    pub space: Option<String>,
    pub transfer: Option<String>,
    pub primaries: Option<String>,
    pub side_data: Vec<Value>,
}

/// Metadata required by the library and playback layers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MediaInfo {
    pub duration_ms: u64,
    /// Coded frame width. This remains the physical decoded width for existing callers.
    pub width: u32,
    /// Coded frame height. This remains the physical decoded height for existing callers.
    pub height: u32,
    /// Width after applying rotation and sample-aspect-ratio metadata.
    pub display_width: u32,
    /// Height after applying rotation metadata.
    pub display_height: u32,
    /// Display rotation reported by FFprobe's display matrix or rotate tag.
    pub rotation_degrees: i32,
    pub sample_aspect_ratio: (u32, u32),
    pub fps: f64,
    pub video_codec: String,
    pub audio_tracks: Vec<AudioTrack>,
    pub hdr: bool,
    pub color: ColorMetadata,
}

#[derive(Clone, Debug)]
struct ProbedMedia {
    info: MediaInfo,
    recorded_at_ms: Option<i64>,
    game: Option<String>,
}

/// Runs FFprobe directly with an argument vector and parses the first video stream.
pub fn probe(ffprobe: &Path, path: &Path) -> Result<MediaInfo> {
    probe_details(ffprobe, path, &AtomicBool::new(false)).map(|media| media.info)
}

/// Runs the same bounded FFprobe metadata probe with cooperative cancellation.
pub fn probe_cancellable(ffprobe: &Path, path: &Path, cancel: &AtomicBool) -> Result<MediaInfo> {
    probe_details(ffprobe, path, cancel).map(|media| media.info)
}

fn probe_details(ffprobe: &Path, path: &Path, cancel: &AtomicBool) -> Result<ProbedMedia> {
    ensure!(!ffprobe.as_os_str().is_empty(), "FFprobe path is empty");
    ensure!(!path.as_os_str().is_empty(), "recording path is empty");

    let mut command = media_command(ffprobe);
    command
        .arg("-v")
        .arg("error")
        .arg("-show_streams")
        .arg("-show_format")
        .arg("-of")
        .arg("json")
        .arg("-i")
        .arg(path);
    let output = run_probe_process(&mut command, PROBE_TIMEOUT, MAX_PROBE_OUTPUT, cancel)
        .with_context(|| format!("Run FFprobe for {}", path.display()))?;
    ensure!(
        !output.stdout_truncated,
        "FFprobe metadata output exceeded {} bytes",
        MAX_PROBE_OUTPUT
    );
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "FFprobe failed for {} with {}: {}",
            path.display(),
            output.status,
            stderr.trim()
        );
    }
    parse_probe_details(&output.stdout)
        .with_context(|| format!("Read FFprobe metadata for {}", path.display()))
}

#[derive(Debug)]
struct ProbeProcessOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_truncated: bool,
}

fn run_probe_process(
    command: &mut Command,
    timeout: Duration,
    output_limit: usize,
    cancel: &AtomicBool,
) -> Result<ProbeProcessOutput> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Start media probe")?;
    let stdout = child.stdout.take().context("Capture media probe output")?;
    let stderr = child.stderr.take().context("Capture media probe errors")?;
    let stdout_reader = thread::spawn(move || read_bounded(stdout, output_limit));
    let stderr_reader = thread::spawn(move || read_bounded(stderr, output_limit));
    let started = Instant::now();
    let mut failure = None;
    let status = loop {
        if let Some(status) = child.try_wait().context("Wait for media probe")? {
            break status;
        }
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let status = child.wait().context("Close cancelled media probe")?;
            failure = Some("Media probe was cancelled".to_owned());
            break status;
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let status = child.wait().context("Close timed-out media probe")?;
            failure = Some(format!(
                "Media probe timed out after {} seconds",
                timeout.as_secs()
            ));
            break status;
        }
        thread::sleep(Duration::from_millis(20));
    };
    let (stdout, stdout_truncated) = stdout_reader
        .join()
        .map_err(|_| anyhow::anyhow!("Media probe output reader failed"))??;
    let (stderr, _) = stderr_reader
        .join()
        .map_err(|_| anyhow::anyhow!("Media probe error reader failed"))??;
    if let Some(message) = failure {
        bail!(message);
    }
    Ok(ProbeProcessOutput {
        status,
        stdout,
        stderr,
        stdout_truncated,
    })
}

fn read_bounded(mut reader: impl Read, limit: usize) -> std::io::Result<(Vec<u8>, bool)> {
    let mut captured = Vec::new();
    let mut truncated = false;
    let mut buffer = [0_u8; 8192];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let remaining = limit.saturating_sub(captured.len());
        let keep = remaining.min(read);
        captured.extend_from_slice(&buffer[..keep]);
        truncated |= keep < read;
    }
    Ok((captured, truncated))
}

fn parse_probe_details(bytes: &[u8]) -> Result<ProbedMedia> {
    let root: Value = serde_json::from_slice(bytes).context("Decode FFprobe JSON")?;
    let streams = root
        .get("streams")
        .and_then(Value::as_array)
        .context("FFprobe output has no streams")?;
    let video = streams
        .iter()
        .find(|stream| stream.get("codec_type").and_then(Value::as_str) == Some("video"))
        .context("Recording has no video stream")?;

    let width = number_u32(video.get("width")).unwrap_or(0);
    let height = number_u32(video.get("height")).unwrap_or(0);
    ensure!(
        width > 0 && height > 0,
        "Recording video dimensions are unavailable"
    );
    let sample_aspect_ratio = video
        .get("sample_aspect_ratio")
        .and_then(Value::as_str)
        .and_then(parse_ratio)
        .unwrap_or((1, 1));
    let rotation_degrees = video
        .get("side_data_list")
        .and_then(Value::as_array)
        .and_then(|entries| {
            entries
                .iter()
                .find_map(|entry| entry.get("rotation").and_then(json_rotation_degrees))
        })
        .or_else(|| {
            video
                .get("tags")
                .and_then(|tags| tags.get("rotate"))
                .and_then(json_rotation_degrees)
        })
        .unwrap_or(0);
    let sample_denominator = u64::from(sample_aspect_ratio.1.max(1));
    let scaled_width = (u64::from(width)
        .saturating_mul(u64::from(sample_aspect_ratio.0))
        .saturating_add(sample_denominator / 2)
        / sample_denominator)
        .clamp(1, u64::from(u32::MAX)) as u32;
    let (display_width, display_height) = if matches!(rotation_degrees.rem_euclid(360), 90 | 270) {
        (height, scaled_width)
    } else {
        (scaled_width, height)
    };

    let fps = video
        .get("avg_frame_rate")
        .and_then(Value::as_str)
        .and_then(parse_rate)
        .filter(|value| *value > 0.0)
        .or_else(|| {
            video
                .get("r_frame_rate")
                .and_then(Value::as_str)
                .and_then(parse_rate)
        })
        .unwrap_or(0.0);

    let format = root.get("format");
    let duration_seconds = format
        .and_then(|format| format.get("duration"))
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<f64>().ok())
        .or_else(|| {
            video
                .get("duration")
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<f64>().ok())
        })
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or(0.0);

    let mut used_audio_labels = HashSet::new();
    let audio_tracks = streams
        .iter()
        .filter(|stream| stream.get("codec_type").and_then(Value::as_str) == Some("audio"))
        .enumerate()
        .map(|(index, stream)| {
            let tags = stream.get("tags");
            let name = audio_track_tag_name(tags);
            let codec = stream
                .get("codec_name")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or("unknown")
                .to_owned();
            let disposition = stream
                .get("disposition")
                .and_then(Value::as_object)
                .map(|values| {
                    values
                        .iter()
                        .filter_map(|(name, value)| {
                            value
                                .as_bool()
                                .or_else(|| value.as_u64().map(|flag| flag != 0))
                                .map(|flag| (name.clone(), flag))
                        })
                        .collect()
                })
                .unwrap_or_default();
            AudioTrack {
                index: index as u32,
                metadata_version: AUDIO_METADATA_VERSION,
                stream_index: number_u32(stream.get("index")).unwrap_or(index as u32),
                name: unique_audio_track_label(name.as_deref(), index, &mut used_audio_labels),
                codec,
                channels: number_u32(stream.get("channels")).unwrap_or(0),
                channel_layout: string_field(stream, "channel_layout"),
                sample_rate: stream
                    .get("sample_rate")
                    .and_then(Value::as_str)
                    .and_then(|value| value.parse::<u32>().ok()),
                language: tags
                    .and_then(|tags| tags.get("language"))
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .map(str::to_owned),
                duration_ms: stream
                    .get("duration")
                    .and_then(Value::as_str)
                    .and_then(|value| value.parse::<f64>().ok())
                    .filter(|value| value.is_finite() && *value >= 0.0)
                    .map(seconds_to_millis),
                start_time_ms: stream
                    .get("start_time")
                    .and_then(Value::as_str)
                    .and_then(json_seconds_to_millis),
                disposition,
            }
        })
        .collect();

    let color = ColorMetadata {
        range: string_field(video, "color_range"),
        space: string_field(video, "color_space"),
        transfer: string_field(video, "color_transfer"),
        primaries: string_field(video, "color_primaries"),
        side_data: video
            .get("side_data_list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    };
    let hdr = color_indicates_hdr(&color);
    let video_codec = video
        .get("codec_name")
        .and_then(Value::as_str)
        .or_else(|| video.get("codec_long_name").and_then(Value::as_str))
        .filter(|value| !value.is_empty())
        .unwrap_or("unknown")
        .to_owned();

    let game = format_tag(&root, "game")
        .or_else(|| format_tag(&root, "game_name"))
        .and_then(|value| clean_optional(Some(value)));
    Ok(ProbedMedia {
        info: MediaInfo {
            duration_ms: seconds_to_millis(duration_seconds),
            width,
            height,
            display_width,
            display_height,
            rotation_degrees,
            sample_aspect_ratio,
            fps,
            video_codec,
            audio_tracks,
            hdr,
            color,
        },
        recorded_at_ms: format_tag(&root, "creation_time").and_then(parse_creation_time),
        game,
    })
}

fn string_field(value: &Value, name: &str) -> Option<String> {
    value
        .get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && *value != "unknown")
        .map(str::to_owned)
}

fn number_u32(value: Option<&Value>) -> Option<u32> {
    value
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
}

fn parse_rate(value: &str) -> Option<f64> {
    let (numerator, denominator) = value.split_once('/')?;
    let numerator = numerator.parse::<f64>().ok()?;
    let denominator = denominator.parse::<f64>().ok()?;
    if numerator.is_finite() && denominator.is_finite() && denominator > 0.0 {
        Some(numerator / denominator)
    } else {
        None
    }
}

fn seconds_to_millis(seconds: f64) -> u64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        0
    } else if seconds >= u64::MAX as f64 / 1_000.0 {
        u64::MAX
    } else {
        (seconds * 1_000.0).round() as u64
    }
}

fn json_seconds_to_millis(value: &str) -> Option<i64> {
    let seconds = value
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())?;
    if seconds >= i64::MAX as f64 / 1_000.0 {
        Some(i64::MAX)
    } else if seconds <= i64::MIN as f64 / 1_000.0 {
        Some(i64::MIN)
    } else {
        Some((seconds * 1_000.0).round() as i64)
    }
}

fn parse_ratio(value: &str) -> Option<(u32, u32)> {
    let (numerator, denominator) = value.split_once(':')?;
    let numerator = numerator.parse::<u32>().ok()?;
    let denominator = denominator.parse::<u32>().ok()?;
    (numerator > 0 && denominator > 0).then_some((numerator, denominator))
}

fn json_rotation_degrees(value: &Value) -> Option<i32> {
    let rotation = value
        .as_i64()
        .or_else(|| value.as_f64().map(|value| value.round() as i64))
        .or_else(|| {
            value
                .as_str()
                .and_then(|value| value.parse::<f64>().ok())
                .map(|value| value.round() as i64)
        })?;
    i32::try_from(rotation).ok()
}

fn color_indicates_hdr(color: &ColorMetadata) -> bool {
    let transfer = color
        .transfer
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if transfer == "smpte2084" || transfer == "arib-std-b67" || transfer == "hlg" {
        return true;
    }
    color
        .primaries
        .as_deref()
        .unwrap_or_default()
        .eq_ignore_ascii_case("bt2020")
        && color.side_data.iter().any(side_data_is_hdr)
        || color.side_data.iter().any(side_data_is_hdr)
}

fn side_data_is_hdr(value: &Value) -> bool {
    let kind = value
        .get("side_data_type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    kind.contains("mastering display")
        || kind.contains("content light")
        || kind.contains("dovi")
        || kind.contains("dolby vision")
}

/// Controls how long the worker waits for a writer to finish before probing a file.
#[derive(Clone, Debug)]
pub struct StabilityPolicy {
    pub settle: Duration,
    pub timeout: Duration,
    pub poll_interval: Duration,
    pub probe_attempts: u32,
}

impl Default for StabilityPolicy {
    fn default() -> Self {
        Self {
            settle: Duration::from_millis(1_500),
            timeout: Duration::from_secs(90),
            poll_interval: Duration::from_millis(250),
            probe_attempts: 3,
        }
    }
}

/// Options for opening a catalog. The defaults monitor common Windows video folders.
#[derive(Clone, Debug)]
pub struct CatalogOptions {
    pub ffprobe: PathBuf,
    pub include_common_folders: bool,
    pub watch: bool,
    pub initial_scan: bool,
    pub stability: StabilityPolicy,
}

impl CatalogOptions {
    pub fn new(ffprobe: impl Into<PathBuf>) -> Self {
        Self {
            ffprobe: ffprobe.into(),
            include_common_folders: true,
            watch: true,
            initial_scan: true,
            stability: StabilityPolicy::default(),
        }
    }
}

impl Default for CatalogOptions {
    fn default() -> Self {
        Self::new("ffprobe.exe")
    }
}

/// Returns existing conventional Windows recording locations. This is intentionally a discovery
/// aid; users can add or remove any folder through `Catalog`.
pub fn common_recording_folders() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        let profile = PathBuf::from(profile);
        candidates.push(profile.join("Videos"));
        candidates.push(profile.join("Videos").join("NVIDIA"));
        candidates.push(profile.join("Videos").join("AMD"));
        candidates.push(profile.join("Videos").join("Radeon ReLive"));
        candidates.push(profile.join("Videos").join("Captures"));
        candidates.push(profile.join("OneDrive").join("Videos"));
    }
    if let Some(public) = std::env::var_os("PUBLIC") {
        candidates.push(PathBuf::from(public).join("Videos"));
    }

    let mut seen = HashSet::new();
    let mut existing: Vec<PathBuf> = candidates
        .into_iter()
        .filter(|path| path.is_dir())
        .filter_map(|path| library_canonical_path(&path).ok())
        .filter(|path| seen.insert(path_key(path)))
        .collect();
    existing.sort_by_key(|path| path.components().count());
    let mut roots = Vec::new();
    for path in existing {
        if !roots.iter().any(|root: &PathBuf| path.starts_with(root)) {
            roots.push(path);
        }
    }
    roots
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingSource {
    Nvidia,
    Amd,
    Obs,
    #[default]
    Other,
}

impl RecordingSource {
    fn as_db(self) -> &'static str {
        match self {
            Self::Nvidia => "nvidia",
            Self::Amd => "amd",
            Self::Obs => "obs",
            Self::Other => "other",
        }
    }

    fn from_db(value: &str) -> Self {
        match value {
            "nvidia" => Self::Nvidia,
            "amd" => Self::Amd,
            "obs" => Self::Obs,
            _ => Self::Other,
        }
    }

    fn detect(path: &Path) -> Self {
        let text = path.to_string_lossy().to_ascii_lowercase();
        if text.contains("nvidia")
            || text.contains("instant replay")
            || text.contains("shadowplay")
            || text.contains("geforce")
        {
            Self::Nvidia
        } else if text.contains("radeon")
            || text.contains("relive")
            || text.contains("adrenalin")
            || text.contains("\\amd\\")
        {
            Self::Amd
        } else if text.contains("obs") {
            Self::Obs
        } else {
            Self::Other
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexStatus {
    #[default]
    Indexing,
    Indexed,
    Missing,
    Error,
}

impl IndexStatus {
    fn as_db(self) -> &'static str {
        match self {
            Self::Indexing => "indexing",
            Self::Indexed => "indexed",
            Self::Missing => "missing",
            Self::Error => "error",
        }
    }

    fn from_db(value: &str) -> Self {
        match value {
            "indexed" => Self::Indexed,
            "missing" => Self::Missing,
            "error" => Self::Error,
            _ => Self::Indexing,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadStatus {
    #[default]
    NotUploaded,
    Pending,
    Uploading,
    Processing,
    Completed,
    Failed,
    Paused,
    Canceled,
}

impl UploadStatus {
    fn as_db(self) -> &'static str {
        match self {
            Self::NotUploaded => "not_uploaded",
            Self::Pending => "pending",
            Self::Uploading => "uploading",
            Self::Processing => "processing",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Paused => "paused",
            Self::Canceled => "canceled",
        }
    }

    fn from_db(value: &str) -> Self {
        match value {
            "pending" => Self::Pending,
            "uploading" => Self::Uploading,
            "processing" => Self::Processing,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "paused" => Self::Paused,
            "canceled" => Self::Canceled,
            _ => Self::NotUploaded,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryFolder {
    pub id: i64,
    pub path: PathBuf,
    pub source: RecordingSource,
    pub enabled: bool,
    pub added_at_ms: i64,
}

/// Optional user overrides. An empty string or `None` means that field is not corrected.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingCorrection {
    pub game: Option<String>,
    pub title: Option<String>,
    pub recorded_at_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Recording {
    pub id: String,
    pub path: PathBuf,
    pub folder_id: Option<i64>,
    pub filename: String,
    pub title: String,
    pub detected_game: Option<String>,
    pub game: Option<String>,
    pub game_override: Option<String>,
    pub title_override: Option<String>,
    pub detected_recorded_at_ms: i64,
    pub recorded_at_ms: i64,
    pub recorded_at_override_ms: Option<i64>,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub video_codec: String,
    pub audio_codec: String,
    pub audio_tracks: Vec<AudioTrack>,
    pub bitrate: u64,
    pub file_size: u64,
    pub modified_ns: i64,
    pub hdr: bool,
    pub color: ColorMetadata,
    pub source: RecordingSource,
    pub status: IndexStatus,
    pub error: Option<String>,
    pub favorite: bool,
    pub upload_status: UploadStatus,
    pub share_url: Option<String>,
    pub indexed_at_ms: i64,
    /// Explicitly removed from the library by the user. The row (and its
    /// favorites, corrections and upload state) is kept so a restore is cheap,
    /// and rescans never re-add it on their own.
    #[serde(default)]
    pub excluded: bool,
    /// Imported directly by the user rather than discovered only through a
    /// monitored folder. Such a recording stays visible when the folder that
    /// happened to contain it is removed.
    #[serde(default)]
    pub manual: bool,
    /// Positively identified external audio belonging to this video.
    #[serde(default)]
    pub companion_audio: Option<CompanionAudio>,
}

/// A recording source re-checked against the filesystem. Stored `status` is
/// refreshed by [`Catalog::resolve_source`] instead of being trusted.
#[derive(Clone, Debug)]
pub struct ResolvedSource {
    pub id: String,
    /// Canonical path when the file exists; the stored path otherwise.
    pub path: PathBuf,
    /// Path exactly as stored in the catalog.
    pub stored_path: PathBuf,
    pub exists: bool,
    pub status: IndexStatus,
    /// False when a different file now occupies the stored path.
    pub identity_matches: bool,
    pub companion_audio: Option<CompanionAudio>,
    identity: Option<FileIdentity>,
}

/// Result of a physical rename, including every file whose path changed so the
/// caller can rewrite saved drafts.
#[derive(Clone, Debug)]
pub struct RenameOutcome {
    pub recording: Recording,
    /// `(old, new)` pairs in the order they were applied.
    pub renamed: Vec<(PathBuf, PathBuf)>,
}

impl Recording {
    /// True when this recording is a visible member of the library.
    pub fn is_visible(&self) -> bool {
        !self.excluded && (self.folder_id.is_some() || self.manual)
    }
}

impl Recording {
    /// Stable identity suitable for `storage::Storage::save_draft`.
    pub fn recording_id(&self) -> &str {
        &self.id
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingSort {
    #[default]
    Recent,
    Filename,
    Game,
    Duration,
    Size,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryQuery {
    pub search: Option<String>,
    pub game: Option<String>,
    pub source: Option<RecordingSource>,
    pub favorites_only: bool,
    pub shared_only: bool,
    pub status: Option<IndexStatus>,
    pub upload_status: Option<UploadStatus>,
    pub recorded_from_ms: Option<i64>,
    pub recorded_to_ms: Option<i64>,
    pub sort: RecordingSort,
    pub descending: bool,
    pub page: PageRequest,
}

impl Default for LibraryQuery {
    fn default() -> Self {
        Self {
            search: None,
            game: None,
            source: None,
            favorites_only: false,
            shared_only: false,
            status: None,
            upload_status: None,
            recorded_from_ms: None,
            recorded_to_ms: None,
            sort: RecordingSort::Recent,
            descending: true,
            page: PageRequest::default(),
        }
    }
}

impl LibraryQuery {
    pub fn search(mut self, text: impl Into<String>) -> Self {
        let text = text.into();
        self.search = (!text.trim().is_empty()).then_some(text);
        self
    }

    pub fn game(mut self, game: impl Into<String>) -> Self {
        let game = game.into();
        self.game = (!game.trim().is_empty()).then_some(game);
        self
    }

    pub fn favorites_only(mut self) -> Self {
        self.favorites_only = true;
        self
    }

    pub fn shared_only(mut self) -> Self {
        self.shared_only = true;
        self
    }

    pub fn page(mut self, offset: usize, limit: usize) -> Self {
        self.page = PageRequest { offset, limit };
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageRequest {
    pub offset: usize,
    pub limit: usize,
}

impl Default for PageRequest {
    fn default() -> Self {
        Self {
            offset: 0,
            limit: 100,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
}

impl<T> Page<T> {
    pub fn has_more(&self) -> bool {
        self.offset.saturating_add(self.items.len()) < self.total
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CatalogEvent {
    RecordingAdded {
        id: String,
        path: PathBuf,
    },
    RecordingUpdated {
        id: String,
        path: PathBuf,
    },
    RecordingMissing {
        id: String,
        path: PathBuf,
    },
    RecordingRemoved {
        id: String,
        path: PathBuf,
    },
    IndexingStarted,
    IndexingFinished {
        indexed: usize,
        missing: usize,
        errors: usize,
    },
    FolderAdded {
        path: PathBuf,
    },
    FolderRemoved {
        path: PathBuf,
    },
    Error {
        path: Option<PathBuf>,
        message: String,
    },
}

/// Snapshot used by the status line and empty/loading states.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogStatus {
    pub total: usize,
    pub indexed: usize,
    pub indexing: usize,
    pub missing: usize,
    pub errors: usize,
    pub favorites: usize,
    pub shared: usize,
    pub busy: bool,
    pub pending_requests: usize,
    pub monitor_active: bool,
    pub last_scan_started_ms: Option<i64>,
    pub last_scan_finished_ms: Option<i64>,
    pub last_error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteMode {
    RecycleBin,
    Permanent,
}

/// Deletion is opt-in even for callers that accidentally use the API. The GUI must obtain a
/// user confirmation before setting `confirmed`; the library will then honour `mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeleteOptions {
    pub confirmed: bool,
    pub mode: DeleteMode,
    /// Positively identified companion audio (for example a separate
    /// microphone file) is deleted too only when the caller opts in.
    pub delete_companion_audio: bool,
}

impl DeleteOptions {
    pub fn recycle_bin_confirmed() -> Self {
        Self::recycle_bin_confirmed_with_companion(false)
    }

    pub fn recycle_bin_confirmed_with_companion(delete_companion_audio: bool) -> Self {
        Self {
            confirmed: true,
            mode: DeleteMode::RecycleBin,
            delete_companion_audio,
        }
    }
}

trait MediaProbe: Send + Sync {
    fn probe_details(&self, path: &Path, cancel: &AtomicBool) -> Result<ProbedMedia>;
}

struct Ffprobe(PathBuf);

impl MediaProbe for Ffprobe {
    fn probe_details(&self, path: &Path, cancel: &AtomicBool) -> Result<ProbedMedia> {
        probe_details(&self.0, path, cancel)
    }
}

#[derive(Clone, Debug)]
struct Database {
    path: PathBuf,
}

impl Database {
    fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).context("Create the Clip Studio library directory")?;
        }
        let database = Self {
            path: path.to_path_buf(),
        };
        database.initialize()?;
        Ok(database)
    }

    fn connection(&self) -> Result<Connection> {
        let connection = Connection::open(&self.path)
            .with_context(|| format!("Open library database {}", self.path.display()))?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch("PRAGMA foreign_keys = ON;")?;
        Ok(connection)
    }

    fn initialize(&self) -> Result<()> {
        let connection = self.connection()?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS library_folders (
                 id INTEGER PRIMARY KEY,
                 path TEXT NOT NULL UNIQUE COLLATE NOCASE,
                 source TEXT NOT NULL,
                 enabled INTEGER NOT NULL DEFAULT 1,
                 added_at_ms INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS recordings (
                 id TEXT PRIMARY KEY,
                 path TEXT NOT NULL UNIQUE COLLATE NOCASE,
                 folder_id INTEGER REFERENCES library_folders(id) ON DELETE SET NULL,
                 filename TEXT NOT NULL,
                 detected_game TEXT,
                 detected_recorded_at_ms INTEGER NOT NULL,
                 duration_ms INTEGER NOT NULL DEFAULT 0,
                 width INTEGER NOT NULL DEFAULT 0,
                 height INTEGER NOT NULL DEFAULT 0,
                 fps REAL NOT NULL DEFAULT 0,
                 video_codec TEXT NOT NULL DEFAULT '',
                 audio_codec TEXT NOT NULL DEFAULT '',
                 audio_tracks_json TEXT NOT NULL DEFAULT '[]',
                 bitrate INTEGER NOT NULL DEFAULT 0,
                 file_size INTEGER NOT NULL DEFAULT 0,
                 modified_ns INTEGER NOT NULL DEFAULT 0,
                 file_identity TEXT,
                 hdr INTEGER NOT NULL DEFAULT 0,
                 color_json TEXT NOT NULL DEFAULT '{}',
                 source TEXT NOT NULL DEFAULT 'other',
                 status TEXT NOT NULL DEFAULT 'indexing',
                 error TEXT,
                 favorite INTEGER NOT NULL DEFAULT 0,
                 upload_status TEXT NOT NULL DEFAULT 'not_uploaded',
                 share_url TEXT,
                 indexed_at_ms INTEGER NOT NULL,
                 excluded INTEGER NOT NULL DEFAULT 0,
                 manual INTEGER NOT NULL DEFAULT 0,
                 companion_audio_json TEXT
             );
             CREATE TABLE IF NOT EXISTS recording_corrections (
                 recording_id TEXT PRIMARY KEY REFERENCES recordings(id) ON DELETE CASCADE,
                 game TEXT,
                 title TEXT,
                 recorded_at_ms INTEGER
             );
             CREATE TABLE IF NOT EXISTS library_metadata (
                 name TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS recordings_recent_idx
                 ON recordings(detected_recorded_at_ms DESC);
             CREATE INDEX IF NOT EXISTS recordings_status_idx ON recordings(status);
             CREATE INDEX IF NOT EXISTS recordings_folder_idx ON recordings(folder_id);
             PRAGMA user_version = 3;",
        )?;
        ensure_recording_column(&connection, "file_identity", "TEXT")?;
        // Backward-compatible additions. Existing databases keep every row and
        // its user state; recordings whose folder no longer exists simply stop
        // being visible through the membership/visibility predicates below.
        ensure_recording_column(&connection, "excluded", "INTEGER NOT NULL DEFAULT 0")?;
        ensure_recording_column(&connection, "manual", "INTEGER NOT NULL DEFAULT 0")?;
        ensure_recording_column(&connection, "companion_audio_json", "TEXT")?;
        connection.execute_batch(
            "CREATE INDEX IF NOT EXISTS recordings_identity_idx ON recordings(file_identity);
             CREATE INDEX IF NOT EXISTS recordings_excluded_idx ON recordings(excluded);",
        )?;
        Ok(())
    }

    fn ensure_common_folders(&self) -> Result<()> {
        let connection = self.connection()?;
        let initialized = connection
            .query_row(
                "SELECT value FROM library_metadata WHERE name = 'common_folders_initialized'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .is_some();
        if initialized {
            return Ok(());
        }
        for path in common_recording_folders() {
            insert_folder(&connection, &path, RecordingSource::detect(&path))?;
        }
        connection.execute(
            "INSERT OR REPLACE INTO library_metadata(name, value)
             VALUES ('common_folders_initialized', '1')",
            [],
        )?;
        Ok(())
    }

    fn folders(&self) -> Result<Vec<LibraryFolder>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT id, path, source, enabled, added_at_ms
             FROM library_folders WHERE enabled = 1 ORDER BY path",
        )?;
        let rows = statement.query_map([], folder_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("Read recording folders")
    }

    fn folder(&self, id: i64) -> Result<Option<LibraryFolder>> {
        let connection = self.connection()?;
        connection
            .query_row(
                "SELECT id, path, source, enabled, added_at_ms FROM library_folders WHERE id = ?1",
                [id],
                folder_from_row,
            )
            .optional()
            .context("Read recording folder")
    }

    fn add_folder(&self, path: &Path, source: RecordingSource) -> Result<LibraryFolder> {
        let connection = self.connection()?;
        let id = insert_folder(&connection, path, source)?;
        connection
            .query_row(
                "SELECT id, path, source, enabled, added_at_ms FROM library_folders WHERE id = ?1",
                [id],
                folder_from_row,
            )
            .context("Read the newly configured folder")
    }

    fn remove_folder(&self, id: i64) -> Result<Option<LibraryFolder>> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let folder = transaction
            .query_row(
                "SELECT id, path, source, enabled, added_at_ms FROM library_folders WHERE id = ?1",
                [id],
                folder_from_row,
            )
            .optional()?;
        if folder.is_some() {
            // A recording that still belongs to another monitored folder keeps
            // its membership (and stays visible). One belonging only to the
            // removed folder is detached without touching its file; the
            // visibility predicates hide it until the folder is added again.
            let others = {
                let mut statement = transaction.prepare(
                    "SELECT id, path FROM library_folders WHERE enabled = 1 AND id != ?1",
                )?;

                statement
                    .query_map([id], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            PathBuf::from(row.get::<_, String>(1)?),
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let affected = {
                let mut statement =
                    transaction.prepare("SELECT id, path FROM recordings WHERE folder_id = ?1")?;

                statement
                    .query_map([id], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            PathBuf::from(row.get::<_, String>(1)?),
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            for (recording_id, path) in affected {
                let replacement = others
                    .iter()
                    .filter(|(_, root)| path_starts_with_ci(&path, root))
                    .max_by_key(|(_, root)| root.components().count())
                    .map(|(folder_id, _)| *folder_id);
                match replacement {
                    Some(folder_id) => transaction.execute(
                        "UPDATE recordings SET folder_id = ?2 WHERE id = ?1",
                        params![recording_id, folder_id],
                    )?,
                    None => transaction.execute(
                        "UPDATE recordings SET folder_id = NULL, status = 'missing', error = NULL
                         WHERE id = ?1",
                        params![recording_id],
                    )?,
                };
            }
            transaction.execute("DELETE FROM library_folders WHERE id = ?1", [id])?;
        }
        transaction.commit()?;
        Ok(folder)
    }

    fn recording_stamp(&self, path: &Path) -> Result<Option<IndexedStamp>> {
        let connection = self.connection()?;
        connection
            .query_row(
                "SELECT file_size, modified_ns, status, file_identity
                 FROM recordings WHERE path = ?1",
                [path_key(path)],
                |row| {
                    Ok(IndexedStamp {
                        file_size: row.get(0)?,
                        modified_ns: row.get(1)?,
                        status: IndexStatus::from_db(&row.get::<_, String>(2)?),
                        identity: row
                            .get::<_, Option<String>>(3)?
                            .as_deref()
                            .and_then(FileIdentity::from_db),
                    })
                },
            )
            .optional()
            .context("Read the indexed file stamp")
    }

    fn legacy_multiaudio_paths(&self) -> Result<Vec<PathBuf>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT path, audio_tracks_json FROM recordings
             WHERE status = 'indexed' AND audio_tracks_json != '[]'
               AND instr(audio_tracks_json, '\"metadata_version\":2') = 0",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut paths = Vec::new();
        for row in rows {
            let (path, json) = row?;
            let Ok(tracks) = serde_json::from_str::<Vec<AudioTrack>>(&json) else {
                continue;
            };
            if audio_tracks_need_reprobe(&tracks) {
                paths.push(PathBuf::from(path));
            }
        }
        Ok(paths)
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_recording(
        &self,
        path: &Path,
        folder_id: Option<i64>,
        filename: &str,
        game: Option<&str>,
        recorded_at_ms: i64,
        duration_ms: u64,
        info: &MediaInfo,
        bitrate: u64,
        stamp: &FileStamp,
        source: RecordingSource,
        manual: bool,
        companion: Option<&CompanionAudio>,
    ) -> Result<(String, bool)> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let key = path_key(path);
        let file_size = i64::try_from(stamp.len).unwrap_or(i64::MAX);
        let identity_db = stamp.identity.map(FileIdentity::to_db);
        let row = transaction
            .query_row(
                "SELECT id, file_identity, file_size, modified_ns, companion_audio_json
                 FROM recordings WHERE path = ?1",
                [&key],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()?;
        let (existing, stored_companion) = if let Some((
            id,
            stored_identity,
            stored_size,
            stored_modified,
            companion_json,
        )) = row
        {
            let stored_identity = stored_identity.as_deref().and_then(FileIdentity::from_db);
            let compatible = match (stored_identity, stamp.identity) {
                (Some(stored), Some(current)) => stored == current,
                (None, Some(_)) => stored_size == file_size && stored_modified == stamp.modified_ns,
                (None, None) => stored_size == file_size && stored_modified == stamp.modified_ns,
                (Some(_), None) => false,
            };
            if compatible {
                (Some(id), companion_json)
            } else {
                // A different file now occupies the same pathname. Drop the stale row so its
                // favorites, corrections and upload status cannot be adopted by the replacement.
                transaction.execute("DELETE FROM recordings WHERE id = ?1", [&id])?;
                (None, None)
            }
        } else {
            (None, None)
        };
        let adopted = if existing.is_none() {
            if let Some(identity) = identity_db.as_deref() {
                let mut statement = transaction.prepare(
                    "SELECT id, path, companion_audio_json FROM recordings
                     WHERE file_identity = ?1 AND path != ?2
                     ORDER BY indexed_at_ms DESC",
                )?;
                let rows = statement.query_map(params![identity, &key], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                })?;
                let mut found = None;
                for row in rows {
                    let (id, prior_path, companion_json) = row?;
                    if !Path::new(&prior_path).exists() {
                        found = Some((id, companion_json));
                        break;
                    }
                }
                found
            } else {
                None
            }
        } else {
            None
        };
        let inserted = existing.is_none() && adopted.is_none();
        let (id, adopted_companion) = match (existing, adopted) {
            (Some(id), _) => (id, None),
            (None, Some((id, companion_json))) => (id, companion_json),
            (None, None) => (Uuid::new_v4().to_string(), None),
        };
        // A user-chosen companion association survives automatic rescans while
        // its file still exists; a vanished manual file falls back to detection.
        let stored_companion = stored_companion.or(adopted_companion);
        let companion_json = match stored_companion
            .as_deref()
            .and_then(|json| serde_json::from_str::<CompanionAudio>(json).ok())
            .filter(|stored| stored.origin == CompanionOrigin::Manual)
            .filter(|stored| stored.path.exists())
        {
            Some(stored) => serde_json::to_string(&stored)?,
            None => companion
                .map(serde_json::to_string)
                .transpose()?
                .unwrap_or_default(),
        };
        let audio_tracks = serde_json::to_string(&info.audio_tracks)?;
        let color = serde_json::to_string(&info.color)?;
        let audio_codec = audio_codec_summary(&info.audio_tracks);
        let now = now_ms();
        transaction.execute(
            "INSERT INTO recordings (
                 id, path, folder_id, filename, detected_game, detected_recorded_at_ms,
                 duration_ms, width, height, fps, video_codec, audio_codec,
                 audio_tracks_json, bitrate, file_size, modified_ns, file_identity, hdr,
                 color_json, source, status, error, indexed_at_ms, manual, companion_audio_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                       ?15, ?16, ?17, ?18, ?19, ?20, 'indexed', NULL, ?21, ?22, ?23)
             ON CONFLICT(id) DO UPDATE SET
                 path = excluded.path,
                 folder_id = excluded.folder_id,
                 filename = excluded.filename,
                 detected_game = excluded.detected_game,
                 detected_recorded_at_ms = excluded.detected_recorded_at_ms,
                 duration_ms = excluded.duration_ms,
                 width = excluded.width,
                 height = excluded.height,
                 fps = excluded.fps,
                 video_codec = excluded.video_codec,
                 audio_codec = excluded.audio_codec,
                 audio_tracks_json = excluded.audio_tracks_json,
                 bitrate = excluded.bitrate,
                 file_size = excluded.file_size,
                 modified_ns = excluded.modified_ns,
                 file_identity = excluded.file_identity,
                 hdr = excluded.hdr,
                 color_json = excluded.color_json,
                 source = excluded.source,
                 status = 'indexed',
                 error = NULL,
                 indexed_at_ms = excluded.indexed_at_ms,
                 manual = CASE WHEN excluded.manual = 1 THEN 1 ELSE manual END,
                 companion_audio_json = excluded.companion_audio_json",
            params![
                id,
                key,
                folder_id,
                filename,
                game,
                recorded_at_ms,
                i64::try_from(duration_ms).unwrap_or(i64::MAX),
                i64::from(info.width),
                i64::from(info.height),
                info.fps,
                info.video_codec,
                audio_codec,
                audio_tracks,
                i64::try_from(bitrate).unwrap_or(i64::MAX),
                file_size,
                stamp.modified_ns,
                identity_db,
                i64::from(info.hdr),
                color,
                source.as_db(),
                now,
                i64::from(manual),
                companion_json,
            ],
        )?;
        transaction.commit()?;
        Ok((id, inserted))
    }

    fn set_error(
        &self,
        path: &Path,
        folder_id: Option<i64>,
        error: &str,
    ) -> Result<Option<String>> {
        let connection = self.connection()?;
        let key = path_key(path);
        let id = connection
            .query_row("SELECT id FROM recordings WHERE path = ?1", [&key], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        let id = id.unwrap_or_else(|| Uuid::new_v4().to_string());
        let filename = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Recording".to_owned());
        connection.execute(
            "INSERT INTO recordings (
                 id, path, folder_id, filename, detected_recorded_at_ms, status, error, indexed_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'error', ?6, ?5)
             ON CONFLICT(id) DO UPDATE SET
                 folder_id = excluded.folder_id,
                 status = 'error',
                 error = excluded.error,
                 indexed_at_ms = excluded.indexed_at_ms",
            params![id, key, folder_id, filename, now_ms(), error],
        )?;
        Ok(Some(id))
    }

    fn mark_missing(&self, path: &Path) -> Result<Option<(String, PathBuf)>> {
        let connection = self.connection()?;
        let key = path_key(path);
        let found = connection
            .query_row(
                "SELECT id, path FROM recordings WHERE path = ?1 AND status != 'missing'",
                [&key],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        PathBuf::from(row.get::<_, String>(1)?),
                    ))
                },
            )
            .optional()?;
        if found.is_some() {
            connection.execute(
                "UPDATE recordings SET status = 'missing', error = NULL WHERE path = ?1",
                [&key],
            )?;
        }
        Ok(found)
    }

    fn rename_path(&self, old: &Path, new: &Path) -> Result<Option<(String, PathBuf)>> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old_key = path_key(old);
        let found = transaction
            .query_row(
                "SELECT id, path FROM recordings WHERE path = ?1",
                [&old_key],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        PathBuf::from(row.get::<_, String>(1)?),
                    ))
                },
            )
            .optional()?;
        if found.is_some() {
            let new_key = path_key(new);
            let duplicate = transaction
                .query_row(
                    "SELECT id FROM recordings WHERE path = ?1 AND id != ?2",
                    params![&new_key, &found.as_ref().map_or("", |item| item.0.as_str())],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            if let Some(duplicate) = duplicate {
                // The watcher can observe the filesystem rename before this update. Preserve the
                // original record's identity, overrides and upload link, then remove the duplicate
                // metadata row created during that short race.
                transaction.execute("DELETE FROM recordings WHERE id = ?1", [duplicate])?;
            }
            let filename = new
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            transaction.execute(
                "UPDATE recordings SET path = ?1, filename = ?2 WHERE path = ?3",
                params![new_key, filename, old_key],
            )?;
        }
        transaction.commit()?;
        Ok(found)
    }

    fn mark_missing_under_folder(
        &self,
        folder_id: i64,
        seen: &HashSet<String>,
    ) -> Result<Vec<(String, PathBuf)>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT id, path FROM recordings WHERE folder_id = ?1 AND status != 'missing'",
        )?;
        let rows = statement.query_map([folder_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                PathBuf::from(row.get::<_, String>(1)?),
            ))
        })?;
        let mut missing = Vec::new();
        for row in rows {
            let (id, path) = row?;
            if !seen.contains(&path_key(&path)) {
                missing.push((id, path));
            }
        }
        for (_, path) in &missing {
            connection.execute(
                "UPDATE recordings SET status = 'missing', error = NULL WHERE path = ?1",
                [path_key(path)],
            )?;
        }
        Ok(missing)
    }

    fn recording(&self, id: &str) -> Result<Option<Recording>> {
        let connection = self.connection()?;
        connection
            .query_row(
                &format!("{} WHERE r.id = ?1", RECORDING_SELECT),
                [id],
                recording_from_row,
            )
            .optional()
            .context("Read recording")
    }

    fn recording_by_path(&self, path: &Path) -> Result<Option<Recording>> {
        let connection = self.connection()?;
        connection
            .query_row(
                &format!("{} WHERE r.path = ?1", RECORDING_SELECT),
                [path_key(path)],
                recording_from_row,
            )
            .optional()
            .context("Read recording by path")
    }

    fn recording_guard(&self, id: &str) -> Result<Option<RecordingGuard>> {
        let connection = self.connection()?;
        connection
            .query_row(
                "SELECT id, path, file_identity, status, companion_audio_json
                 FROM recordings WHERE id = ?1",
                [id],
                |row| {
                    Ok(RecordingGuard {
                        _id: row.get(0)?,
                        path: PathBuf::from(row.get::<_, String>(1)?),
                        identity: row
                            .get::<_, Option<String>>(2)?
                            .as_deref()
                            .and_then(FileIdentity::from_db),
                        status: IndexStatus::from_db(&row.get::<_, String>(3)?),
                        companion_audio: row
                            .get::<_, Option<String>>(4)?
                            .and_then(|json| serde_json::from_str::<CompanionAudio>(&json).ok())
                            .filter(|companion| !companion.path.as_os_str().is_empty()),
                    })
                },
            )
            .optional()
            .context("Read recording file identity")
    }

    /// Refreshes a stale status after the filesystem has been re-checked.
    fn set_status_by_id(&self, id: &str, status: IndexStatus) -> Result<()> {
        let connection = self.connection()?;
        connection.execute(
            "UPDATE recordings SET status = ?2, error = NULL WHERE id = ?1",
            params![id, status.as_db()],
        )?;
        Ok(())
    }

    fn set_excluded(&self, id: &str, excluded: bool) -> Result<()> {
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE recordings SET excluded = ?2 WHERE id = ?1",
            params![id, i64::from(excluded)],
        )?;
        ensure!(changed == 1, "Recording was not found");
        Ok(())
    }

    /// Clears the exclusion and, when the row has no enabled folder
    /// membership, marks it manual so it becomes visible again.
    fn restore_excluded(&self, id: &str) -> Result<()> {
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE recordings SET excluded = 0,
                 manual = CASE WHEN NOT EXISTS (
                     SELECT 1 FROM library_folders f
                     WHERE f.id = recordings.folder_id AND f.enabled = 1)
                 THEN 1 ELSE manual END
             WHERE id = ?1",
            [id],
        )?;
        ensure!(changed == 1, "Recording was not found");
        Ok(())
    }

    fn set_companion_audio_json(&self, id: &str, companion: Option<&CompanionAudio>) -> Result<()> {
        let json = companion
            .map(serde_json::to_string)
            .transpose()?
            .unwrap_or_default();
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE recordings SET companion_audio_json = ?2 WHERE id = ?1",
            params![id, json],
        )?;
        ensure!(changed == 1, "Recording was not found");
        Ok(())
    }

    fn set_title_correction(&self, id: &str, title: Option<&str>) -> Result<()> {
        let connection = self.connection()?;
        ensure!(
            connection
                .query_row("SELECT 1 FROM recordings WHERE id = ?1", [id], |_| Ok(()))
                .optional()?
                .is_some(),
            "Recording was not found"
        );
        match clean_optional(title) {
            Some(title) => connection.execute(
                "INSERT INTO recording_corrections(recording_id, game, title, recorded_at_ms)
                 VALUES (?1, NULL, ?2, NULL)
                 ON CONFLICT(recording_id) DO UPDATE SET title = excluded.title",
                params![id, title],
            )?,
            None => connection.execute(
                "UPDATE recording_corrections SET title = NULL WHERE recording_id = ?1",
                [id],
            )?,
        };
        Ok(())
    }

    /// Updates path/filename and the companion association by row id, so a
    /// path whose stored spelling differs from the canonical one still moves.
    fn rename_record_by_id(
        &self,
        id: &str,
        new_path: &Path,
        companion: Option<&CompanionAudio>,
    ) -> Result<()> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let new_key = path_key(new_path);
        transaction.execute(
            "DELETE FROM recordings WHERE path = ?1 AND id != ?2",
            params![new_key, id],
        )?;
        let filename = new_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let companion_json = companion
            .map(serde_json::to_string)
            .transpose()?
            .unwrap_or_default();
        let changed = transaction.execute(
            "UPDATE recordings SET path = ?2, filename = ?3, companion_audio_json = ?4,
                 status = 'indexed', error = NULL WHERE id = ?1",
            params![id, new_key, filename, companion_json],
        )?;
        ensure!(changed == 1, "Recording was not found");
        transaction.commit()?;
        Ok(())
    }

    fn excluded_recordings(&self) -> Result<Vec<Recording>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(&format!(
            "{RECORDING_SELECT} WHERE r.excluded = 1
             ORDER BY r.detected_recorded_at_ms DESC, r.filename COLLATE NOCASE"
        ))?;
        let rows = statement.query_map([], recording_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("Read removed recordings")
    }

    fn rename_directory(&self, old: &Path, new: &Path) -> Result<Vec<(String, PathBuf)>> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut statement = transaction.prepare("SELECT id, path FROM recordings")?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    PathBuf::from(row.get::<_, String>(1)?),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        let mut changed = Vec::new();
        for (id, path) in rows {
            let Ok(relative) = path.strip_prefix(old) else {
                continue;
            };
            let new_path = if relative.as_os_str().is_empty() {
                new.to_path_buf()
            } else {
                new.join(relative)
            };
            let new_key = path_key(&new_path);
            transaction.execute(
                "DELETE FROM recordings WHERE path = ?1 AND id != ?2",
                params![&new_key, &id],
            )?;
            let filename = new_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            transaction.execute(
                "UPDATE recordings SET path = ?1, filename = ?2, status = 'indexed', error = NULL
                 WHERE id = ?3",
                params![new_key, filename, id],
            )?;
            changed.push((id, new_path));
        }
        transaction.commit()?;
        Ok(changed)
    }

    fn mark_missing_under_prefix(&self, prefix: &Path) -> Result<Vec<(String, PathBuf)>> {
        let connection = self.connection()?;
        let mut statement = connection
            .prepare("SELECT id, path FROM recordings WHERE status != 'missing' ORDER BY path")?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    PathBuf::from(row.get::<_, String>(1)?),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        let mut missing = Vec::new();
        for (id, path) in rows {
            if path.starts_with(prefix) {
                connection.execute(
                    "UPDATE recordings SET status = 'missing', error = NULL WHERE id = ?1",
                    [&id],
                )?;
                missing.push((id, path));
            }
        }
        Ok(missing)
    }

    fn page(&self, query: &LibraryQuery) -> Result<Page<Recording>> {
        let mut clauses = vec![VISIBLE_RECORDING_SQL.to_owned()];
        let mut values = Vec::<SqlValue>::new();
        if let Some(search) = &query.search {
            let escaped = escape_like(search.trim());
            let pattern = format!("%{escaped}%");
            clauses.push(
                "(LOWER(r.filename) LIKE ? ESCAPE '\\' OR LOWER(r.path) LIKE ? ESCAPE '\\' \
                 OR LOWER(COALESCE(c.game, r.detected_game, '')) LIKE ? ESCAPE '\\' \
                 OR LOWER(COALESCE(c.title, '')) LIKE ? ESCAPE '\\')"
                    .to_owned(),
            );
            for _ in 0..4 {
                values.push(SqlValue::Text(pattern.clone()));
            }
        }
        if let Some(game) = &query.game {
            clauses.push("LOWER(COALESCE(c.game, r.detected_game, '')) = LOWER(?)".to_owned());
            values.push(SqlValue::Text(game.trim().to_owned()));
        }
        if let Some(source) = query.source {
            clauses.push("r.source = ?".to_owned());
            values.push(SqlValue::Text(source.as_db().to_owned()));
        }
        if query.favorites_only {
            clauses.push("r.favorite = 1".to_owned());
        }
        if query.shared_only {
            clauses.push("r.share_url IS NOT NULL AND r.share_url != ''".to_owned());
        }
        if let Some(status) = query.status {
            clauses.push("r.status = ?".to_owned());
            values.push(SqlValue::Text(status.as_db().to_owned()));
        }
        if let Some(status) = query.upload_status {
            clauses.push("r.upload_status = ?".to_owned());
            values.push(SqlValue::Text(status.as_db().to_owned()));
        }
        if let Some(from) = query.recorded_from_ms {
            clauses.push("COALESCE(c.recorded_at_ms, r.detected_recorded_at_ms) >= ?".to_owned());
            values.push(SqlValue::Integer(from));
        }
        if let Some(to) = query.recorded_to_ms {
            clauses.push("COALESCE(c.recorded_at_ms, r.detected_recorded_at_ms) <= ?".to_owned());
            values.push(SqlValue::Integer(to));
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };
        let connection = self.connection()?;
        let count: i64 = connection.query_row(
            &format!(
                "SELECT COUNT(*) FROM recordings r
                 LEFT JOIN recording_corrections c ON c.recording_id = r.id{where_sql}"
            ),
            params_from_iter(values.iter()),
            |row| row.get(0),
        )?;
        let limit = query.page.limit.clamp(1, MAX_PAGE_SIZE);
        let order = match query.sort {
            RecordingSort::Recent => "COALESCE(c.recorded_at_ms, r.detected_recorded_at_ms)",
            RecordingSort::Filename => "LOWER(r.filename)",
            RecordingSort::Game => "LOWER(COALESCE(c.game, r.detected_game, ''))",
            RecordingSort::Duration => "r.duration_ms",
            RecordingSort::Size => "r.file_size",
        };
        let direction = if query.descending { "DESC" } else { "ASC" };
        let mut page_values = values;
        page_values.push(SqlValue::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
        page_values.push(SqlValue::Integer(
            i64::try_from(query.page.offset).unwrap_or(i64::MAX),
        ));
        let mut statement = connection.prepare(&format!(
            "{RECORDING_SELECT}{where_sql} ORDER BY {order} {direction}, r.filename COLLATE NOCASE
             LIMIT ? OFFSET ?"
        ))?;
        let rows = statement.query_map(params_from_iter(page_values.iter()), recording_from_row)?;
        let items = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Page {
            items,
            total: usize::try_from(count).unwrap_or(usize::MAX),
            offset: query.page.offset,
            limit,
        })
    }

    fn status_counts(&self) -> Result<(usize, usize, usize, usize, usize, usize)> {
        let connection = self.connection()?;
        connection
            .query_row(
                &format!(
                    "SELECT COUNT(*),
                            COUNT(*) FILTER (WHERE r.status = 'indexed'),
                            COUNT(*) FILTER (WHERE r.status = 'indexing'),
                            COUNT(*) FILTER (WHERE r.status = 'missing'),
                            COUNT(*) FILTER (WHERE r.status = 'error'),
                            COUNT(*) FILTER (WHERE r.favorite = 1)
                     FROM recordings r WHERE {VISIBLE_RECORDING_SQL}"
                ),
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)? as usize,
                        row.get::<_, i64>(1)? as usize,
                        row.get::<_, i64>(2)? as usize,
                        row.get::<_, i64>(3)? as usize,
                        row.get::<_, i64>(4)? as usize,
                        row.get::<_, i64>(5)? as usize,
                    ))
                },
            )
            .context("Read library counts")
    }

    fn shared_count(&self) -> Result<usize> {
        let connection = self.connection()?;
        let count: i64 = connection.query_row(
            &format!(
                "SELECT COUNT(*) FROM recordings r
                 WHERE r.share_url IS NOT NULL AND r.share_url != '' AND {VISIBLE_RECORDING_SQL}"
            ),
            [],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(count).unwrap_or(usize::MAX))
    }

    fn set_favorite(&self, id: &str, favorite: bool) -> Result<()> {
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE recordings SET favorite = ?2 WHERE id = ?1",
            params![id, i64::from(favorite)],
        )?;
        ensure!(changed == 1, "Recording was not found");
        Ok(())
    }

    fn set_correction(&self, id: &str, correction: Option<&RecordingCorrection>) -> Result<()> {
        let mut connection = self.connection()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure!(
            transaction
                .query_row("SELECT 1 FROM recordings WHERE id = ?1", [id], |_| Ok(()))
                .optional()?
                .is_some(),
            "Recording was not found"
        );
        match correction {
            Some(correction) => {
                ensure!(
                    correction.recorded_at_ms.is_none_or(|value| value >= 0),
                    "Corrected recording date cannot be negative"
                );
                let game = clean_optional(correction.game.as_deref());
                let title = clean_optional(correction.title.as_deref());
                transaction.execute(
                    "INSERT INTO recording_corrections(recording_id, game, title, recorded_at_ms)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(recording_id) DO UPDATE SET
                         game = excluded.game, title = excluded.title,
                         recorded_at_ms = excluded.recorded_at_ms",
                    params![id, game, title, correction.recorded_at_ms],
                )?;
            }
            None => {
                transaction.execute(
                    "DELETE FROM recording_corrections WHERE recording_id = ?1",
                    [id],
                )?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Stores freshly probed per-stream metadata for an already indexed
    /// recording. User fields (favorites, corrections, upload state) are left
    /// untouched.
    fn update_audio_tracks(&self, path: &Path, tracks: &[AudioTrack]) -> Result<()> {
        let json = serde_json::to_string(tracks)?;
        let codec = audio_codec_summary(tracks);
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE recordings SET audio_tracks_json = ?2, audio_codec = ?3 WHERE path = ?1",
            params![path_key(path), json, codec],
        )?;
        ensure!(changed == 1, "Recording was not found");
        Ok(())
    }

    fn set_upload_state(
        &self,
        id: &str,
        status: UploadStatus,
        share_url: Option<&str>,
    ) -> Result<()> {
        let connection = self.connection()?;
        let share_url = clean_optional(share_url);
        let changed = connection.execute(
            "UPDATE recordings SET upload_status = ?2, share_url = ?3 WHERE id = ?1",
            params![id, status.as_db(), share_url],
        )?;
        ensure!(changed == 1, "Recording was not found");
        Ok(())
    }

    fn delete_record(&self, id: &str) -> Result<()> {
        let connection = self.connection()?;
        connection.execute("DELETE FROM recordings WHERE id = ?1", [id])?;
        Ok(())
    }
}

const RECORDING_SELECT: &str = "SELECT
    r.id, r.path, r.folder_id, r.filename, r.detected_game,
    c.game, c.title, r.detected_recorded_at_ms, c.recorded_at_ms,
    r.duration_ms, r.width, r.height, r.fps, r.video_codec, r.audio_codec,
    r.audio_tracks_json, r.bitrate, r.file_size, r.modified_ns, r.hdr, r.color_json,
    r.source, r.status, r.error, r.favorite, r.upload_status, r.share_url, r.indexed_at_ms,
    r.excluded, r.manual, r.companion_audio_json
    FROM recordings r
    LEFT JOIN recording_corrections c ON c.recording_id = r.id";

/// SQL predicate for rows the Library surfaces. A row is visible when it is not
/// explicitly excluded and either belongs to a currently enabled folder or was
/// imported directly by the user. Legacy rows orphaned by an earlier
/// `remove_folder` (folder_id NULL, status 'missing') therefore stay hidden.
const VISIBLE_RECORDING_SQL: &str = "r.excluded = 0 AND (\
    (r.folder_id IS NOT NULL AND EXISTS (\
        SELECT 1 FROM library_folders f WHERE f.id = r.folder_id AND f.enabled = 1))\
    OR r.manual = 1)";

fn ensure_recording_column(connection: &Connection, name: &str, definition: &str) -> Result<()> {
    let mut statement = connection.prepare("PRAGMA table_info(recordings)")?;
    let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
    for column in columns {
        if column?.eq_ignore_ascii_case(name) {
            return Ok(());
        }
    }
    connection.execute_batch(&format!(
        "ALTER TABLE recordings ADD COLUMN {name} {definition}"
    ))?;
    Ok(())
}

fn folder_from_row(row: &Row<'_>) -> rusqlite::Result<LibraryFolder> {
    Ok(LibraryFolder {
        id: row.get(0)?,
        path: PathBuf::from(row.get::<_, String>(1)?),
        source: RecordingSource::from_db(&row.get::<_, String>(2)?),
        enabled: row.get::<_, i64>(3)? != 0,
        added_at_ms: row.get(4)?,
    })
}

fn recording_from_row(row: &Row<'_>) -> rusqlite::Result<Recording> {
    let filename: String = row.get(3)?;
    let detected_game: Option<String> = row.get(4)?;
    let game_override: Option<String> = row.get(5)?;
    let title_override: Option<String> = row.get(6)?;
    let detected_recorded_at_ms: i64 = row.get(7)?;
    let recorded_at_override_ms: Option<i64> = row.get(8)?;
    let audio_tracks_json: String = row.get(15)?;
    let color_json: String = row.get(20)?;
    let source = RecordingSource::from_db(&row.get::<_, String>(21)?);
    let status = IndexStatus::from_db(&row.get::<_, String>(22)?);
    let upload_status = UploadStatus::from_db(&row.get::<_, String>(25)?);
    let companion_audio = row
        .get::<_, Option<String>>(30)?
        .and_then(|json| serde_json::from_str::<CompanionAudio>(&json).ok())
        .filter(|companion| !companion.path.as_os_str().is_empty());
    let default_title = Path::new(&filename)
        .file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| filename.clone());
    Ok(Recording {
        id: row.get(0)?,
        path: PathBuf::from(row.get::<_, String>(1)?),
        folder_id: row.get(2)?,
        filename,
        title: clean_optional(title_override.as_deref()).unwrap_or(default_title),
        game: clean_optional(game_override.as_deref()).or_else(|| detected_game.clone()),
        detected_game,
        game_override,
        title_override,
        detected_recorded_at_ms,
        recorded_at_ms: recorded_at_override_ms.unwrap_or(detected_recorded_at_ms),
        recorded_at_override_ms,
        duration_ms: row.get::<_, i64>(9)?.max(0) as u64,
        width: row.get::<_, i64>(10)?.max(0) as u32,
        height: row.get::<_, i64>(11)?.max(0) as u32,
        fps: row.get(12)?,
        video_codec: row.get(13)?,
        audio_codec: row.get(14)?,
        audio_tracks: serde_json::from_str(&audio_tracks_json).unwrap_or_default(),
        bitrate: row.get::<_, i64>(16)?.max(0) as u64,
        file_size: row.get::<_, i64>(17)?.max(0) as u64,
        modified_ns: row.get(18)?,
        hdr: row.get::<_, i64>(19)? != 0,
        color: serde_json::from_str(&color_json).unwrap_or_default(),
        source,
        status,
        error: row.get(23)?,
        favorite: row.get::<_, i64>(24)? != 0,
        upload_status,
        share_url: row.get(26)?,
        indexed_at_ms: row.get(27)?,
        excluded: row.get::<_, i64>(28)? != 0,
        manual: row.get::<_, i64>(29)? != 0,
        companion_audio,
    })
}

fn insert_folder(connection: &Connection, path: &Path, source: RecordingSource) -> Result<i64> {
    let key = path_key(path);
    connection.execute(
        "INSERT INTO library_folders(path, source, enabled, added_at_ms)
         VALUES (?1, ?2, 1, ?3)
         ON CONFLICT(path) DO UPDATE SET enabled = 1",
        params![key, source.as_db(), now_ms()],
    )?;
    Ok(connection.query_row(
        "SELECT id FROM library_folders WHERE path = ?1",
        [key],
        |row| row.get(0),
    )?)
}

fn clean_optional(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn audio_codec_summary(tracks: &[AudioTrack]) -> String {
    let mut codecs = Vec::new();
    for track in tracks {
        if !codecs.contains(&track.codec) {
            codecs.push(track.codec.clone());
        }
    }
    codecs.join(", ")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|value| i64::try_from(value.as_millis()).ok())
        .unwrap_or(0)
}

fn path_key(path: &Path) -> String {
    simple_windows_path(path).to_string_lossy().into_owned()
}

/// Case-insensitive, separator-insensitive descendant check used for Windows
/// folder membership.
fn path_starts_with_ci(path: &Path, root: &Path) -> bool {
    fn clean(path: &Path) -> String {
        simple_windows_path(path)
            .to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    }
    let path = clean(path);
    let root = clean(root);
    path == root || path.starts_with(&format!("{root}\\"))
}

/// True when a stored path tries to escape its own directory lexically.
fn has_parent_component(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
}

fn is_video_file(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| {
            VIDEO_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

/// Positive companion-audio detection for one video. The detector lives in
/// `companion_audio.rs`; the library only stores and re-evaluates its result.
fn companion_audio_for(video: &Path, duration_ms: u64, ffprobe: &Path) -> Option<CompanionAudio> {
    match crate::companion_audio::find_companion_audio(video, duration_ms, Some(ffprobe)) {
        CompanionMatch::Found(companion) => Some(companion),
        CompanionMatch::None | CompanionMatch::Ambiguous(_) => None,
    }
}

/// Candidate videos that may own a companion audio file.
fn companion_videos_for(audio: &Path) -> Vec<PathBuf> {
    crate::companion_audio::videos_for_companion(audio)
}

/// True when the file at the companion path still has the stamp stored with the
/// association, so a replacement is never deleted by mistake. A zero stamp
/// (association created without metadata) is treated as unknown and accepted.
fn companion_content_matches(companion: &CompanionAudio) -> bool {
    if companion.file_size == 0 && companion.modified_ns == 0 {
        return true;
    }
    file_stamp(&companion.path).is_ok_and(|stamp| {
        stamp.len == companion.file_size && stamp.modified_ns == companion.modified_ns
    })
}

/// Cheap check used by an explicit refresh: is there an audio file beside this
/// video whose name could derive from it?
fn directory_has_companion_candidate(video: &Path) -> bool {
    let Some(directory) = video.parent() else {
        return false;
    };
    let Ok(entries) = fs::read_dir(directory) else {
        return false;
    };
    let stem = video
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    entries.flatten().any(|entry| {
        let path = entry.path();
        crate::companion_audio::is_companion_audio_candidate(&path)
            && path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|audio| audio.to_ascii_lowercase().starts_with(&stem))
    })
}

/// Destination for a companion audio file when its basename derives from the
/// video's basename. A companion with an unrelated name is never renamed.
fn companion_rename_target(
    old_video: &Path,
    new_video: &Path,
    companion: &CompanionAudio,
) -> Option<(PathBuf, PathBuf)> {
    let target = crate::companion_audio::derived_rename(&companion.path, old_video, new_video)?;
    Some((companion.path.clone(), target))
}

fn normalize_folder(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_absolute(),
        "Recording folder must be an absolute path"
    );
    let canonical = library_canonical_path(path)
        .with_context(|| format!("Open recording folder {}", path.display()))?;
    ensure!(canonical.is_dir(), "Recording folder is not a directory");
    Ok(canonical)
}

fn canonical_path_within_folders(
    path: &Path,
    folders: &[LibraryFolder],
    require_file: bool,
) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "Recording path must be absolute");
    let canonical = library_canonical_path(path)
        .with_context(|| format!("Open recording path {}", path.display()))?;
    if require_file {
        ensure!(canonical.is_file(), "Recording path is not a file");
    }
    let mut roots = Vec::with_capacity(folders.len());
    for folder in folders {
        roots.push(library_canonical_path(&folder.path).with_context(|| {
            format!("Open configured recording folder {}", folder.path.display())
        })?);
    }
    ensure!(
        roots.iter().any(|root| canonical.starts_with(root)),
        "Recording path is outside configured recording folders"
    );
    Ok(canonical)
}

fn canonical_path_folder(path: &Path, folders: &[LibraryFolder]) -> Option<i64> {
    folders
        .iter()
        .filter(|folder| path.starts_with(&folder.path))
        .max_by_key(|folder| folder.path.components().count())
        .map(|folder| folder.id)
}

fn lexical_path_within_folders(path: &Path, folders: &[LibraryFolder]) -> bool {
    let has_parent = path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir));
    !has_parent && folders.iter().any(|folder| path.starts_with(&folder.path))
}

fn unique_import_destination(folder: &Path, filename: &std::ffi::OsStr) -> PathBuf {
    let direct = folder.join(filename);
    if !direct.exists() {
        return direct;
    }
    let source = Path::new(filename);
    let stem = source.file_stem().unwrap_or(filename);
    let extension = source.extension();
    for number in 2.. {
        let mut name = stem.to_os_string();
        name.push(format!(" ({number})"));
        if let Some(extension) = extension {
            name.push(".");
            name.push(extension);
        }
        let candidate = folder.join(&name);
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("the import destination search always returns or continues")
}

fn library_canonical_path(path: &Path) -> std::io::Result<PathBuf> {
    fs::canonicalize(path).map(|path| simple_windows_path(&path))
}

fn simple_windows_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(unc) = text.strip_prefix("\\\\?\\UNC\\") {
        return PathBuf::from(format!("\\\\\\\\{unc}"));
    }
    if let Some(plain) = text.strip_prefix("\\\\?\\")
        && plain.as_bytes().get(1) == Some(&b':')
    {
        return PathBuf::from(plain);
    }
    path.to_path_buf()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    volume: u32,
    index: u64,
}

impl FileIdentity {
    fn from_parts(volume: u32, index: u64) -> Self {
        Self { volume, index }
    }

    fn to_db(self) -> String {
        format!("{:08x}:{:016x}", self.volume, self.index)
    }

    fn from_db(value: &str) -> Option<Self> {
        let (volume, index) = value.split_once(':')?;
        Some(Self {
            volume: u32::from_str_radix(volume, 16).ok()?,
            index: u64::from_str_radix(index, 16).ok()?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified_ns: i64,
    modified_age: Duration,
    identity: Option<FileIdentity>,
}

#[cfg(not(windows))]
fn file_stamp(path: &Path) -> Result<FileStamp> {
    let metadata =
        fs::metadata(path).with_context(|| format!("Read metadata for {}", path.display()))?;
    ensure!(metadata.is_file(), "Indexed path is not a file");
    let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
    let modified_ns = modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|value| i64::try_from(value.as_nanos()).ok())
        .unwrap_or(0);
    Ok(FileStamp {
        len: metadata.len(),
        modified_ns,
        modified_age: SystemTime::now()
            .duration_since(modified)
            .unwrap_or_default(),
        identity: None,
    })
}

#[cfg(windows)]
fn file_stamp(path: &Path) -> Result<FileStamp> {
    use windows::Win32::Storage::FileSystem::{FILE_READ_ATTRIBUTES, FILE_SHARE_READ};

    let handle = open_file_handle(path, FILE_READ_ATTRIBUTES.0, FILE_SHARE_READ)?;
    let information = handle_information(&handle)?;
    let len = (u64::from(information.nFileSizeHigh) << 32) | u64::from(information.nFileSizeLow);
    let modified = filetime_to_system_time(information.ftLastWriteTime);
    let modified_ns = modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|value| i64::try_from(value.as_nanos()).ok())
        .unwrap_or(0);
    Ok(FileStamp {
        len,
        modified_ns,
        modified_age: SystemTime::now()
            .duration_since(modified)
            .unwrap_or_default(),
        identity: Some(FileIdentity::from_parts(
            information.dwVolumeSerialNumber,
            (u64::from(information.nFileIndexHigh) << 32) | u64::from(information.nFileIndexLow),
        )),
    })
}

#[cfg(windows)]
struct FileHandle(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for FileHandle {
    fn drop(&mut self) {
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.0) };
    }
}

#[cfg(windows)]
fn open_file_handle(
    path: &Path,
    access: u32,
    share: windows::Win32::Storage::FileSystem::FILE_SHARE_MODE,
) -> Result<FileHandle> {
    use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING};
    use windows::core::PCWSTR;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: `wide` is NUL-terminated and remains alive for the duration of the call. The
    // returned handle is transferred into `FileHandle`, whose Drop implementation closes it.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            access,
            share,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    }
    .with_context(|| format!("Open recording file {}", path.display()))?;
    Ok(FileHandle(handle))
}

#[cfg(windows)]
fn handle_information(
    handle: &FileHandle,
) -> Result<windows::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is live and the output pointer refers to writable initialized storage.
    unsafe { GetFileInformationByHandle(handle.0, &mut information) }
        .context("Read Windows file identity")?;
    Ok(information)
}

#[cfg(windows)]
fn filetime_to_system_time(filetime: windows::Win32::Foundation::FILETIME) -> SystemTime {
    const WINDOWS_TO_UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
    let ticks = (u64::from(filetime.dwHighDateTime) << 32) | u64::from(filetime.dwLowDateTime);
    let unix_ticks = ticks.saturating_sub(WINDOWS_TO_UNIX_EPOCH_TICKS);
    UNIX_EPOCH + Duration::from_nanos(unix_ticks.saturating_mul(100))
}

fn same_file_version(left: &FileStamp, right: &FileStamp) -> bool {
    left.len == right.len
        && left.modified_ns == right.modified_ns
        && left.identity == right.identity
}

fn settled_file_stamp(path: &Path, policy: &StabilityPolicy) -> Result<Option<FileStamp>> {
    match file_stamp(path) {
        Ok(stamp) if stamp.modified_age >= policy.settle => Ok(Some(stamp)),
        Ok(_) | Err(_) => Ok(None),
    }
}

#[derive(Clone, Debug)]
struct IndexedStamp {
    file_size: i64,
    modified_ns: i64,
    status: IndexStatus,
    identity: Option<FileIdentity>,
}

#[derive(Clone, Debug)]
struct RecordingGuard {
    _id: String,
    path: PathBuf,
    identity: Option<FileIdentity>,
    status: IndexStatus,
    companion_audio: Option<CompanionAudio>,
}

fn wait_for_stable_file(
    path: &Path,
    policy: &StabilityPolicy,
    cancel: &AtomicBool,
) -> Result<FileStamp> {
    let deadline = SystemTime::now() + policy.timeout;
    let mut previous: Option<FileStamp> = None;
    loop {
        ensure!(!cancel.load(Ordering::SeqCst), "Indexing was cancelled");
        let stamp = match file_stamp(path) {
            Ok(stamp) => stamp,
            Err(error) if SystemTime::now() < deadline => {
                previous = None;
                thread::sleep(policy.poll_interval);
                if SystemTime::now() >= deadline {
                    return Err(error);
                }
                continue;
            }
            Err(error) => return Err(error),
        };
        let unchanged = previous
            .as_ref()
            .is_some_and(|prior| same_file_version(prior, &stamp));
        if unchanged && stamp.modified_age >= policy.settle {
            return Ok(stamp);
        }
        // A settled file only needs a second metadata read, not an extra polling delay. This keeps
        // the initial discovery of a large existing library fast.
        if !unchanged && stamp.modified_age >= policy.settle {
            let second = file_stamp(path)?;
            if same_file_version(&second, &stamp) {
                return Ok(second);
            }
            previous = Some(second);
            continue;
        }
        previous = Some(stamp.clone());
        if SystemTime::now() >= deadline {
            bail!("Recording is still being written");
        }
        let wait = if unchanged {
            policy
                .settle
                .saturating_sub(stamp.modified_age)
                .min(policy.poll_interval)
        } else {
            policy.poll_interval
        };
        thread::sleep(wait.max(Duration::from_millis(1)));
    }
}

fn file_modified_ms(path: &Path) -> i64 {
    fs::metadata(path)
        .and_then(|metadata| metadata.created().or_else(|_| metadata.modified()))
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or_else(now_ms)
}

fn format_tag<'a>(root: &'a Value, key: &str) -> Option<&'a str> {
    root.get("format")
        .and_then(|format| format.get("tags"))
        .and_then(|tags| tags.get(key))
        .and_then(Value::as_str)
        .or_else(|| {
            root.get("streams")
                .and_then(Value::as_array)
                .and_then(|streams| {
                    streams
                        .iter()
                        .find_map(|stream| stream.get("tags")?.get(key)?.as_str())
                })
        })
}

fn parse_creation_time(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.timestamp_millis())
        .or_else(|| {
            NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S")
                .ok()
                .and_then(|date| Local.from_local_datetime(&date).single())
                .map(|date| date.timestamp_millis())
        })
}

fn date_from_filename(filename: &str) -> Option<i64> {
    const FORMATS: &[&str] = &[
        "%Y.%m.%d - %H.%M.%S",
        "%Y-%m-%d_%H-%M-%S",
        "%Y-%m-%d %H-%M-%S",
        "%Y-%m-%d_%H.%M.%S",
        "%Y.%m.%d_%H.%M.%S",
        "%Y%m%d_%H%M%S",
    ];
    for (index, character) in filename.char_indices() {
        if !character.is_ascii_digit() {
            continue;
        }
        for format in FORMATS {
            let size = format_width(format);
            let end = index.saturating_add(size).min(filename.len());
            let candidate = &filename[index..end];
            if let Ok(date) = NaiveDateTime::parse_from_str(candidate, format) {
                return Local
                    .from_local_datetime(&date)
                    .single()
                    .map(|date| date.timestamp_millis());
            }
        }
    }
    None
}

fn format_width(format: &str) -> usize {
    let mut width = 0;
    let mut characters = format.chars();
    while let Some(character) = characters.next() {
        if character != '%' {
            width += 1;
            continue;
        }
        width += match characters.next() {
            Some('Y') => 4,
            Some('m' | 'd' | 'H' | 'M' | 'S') => 2,
            Some(_) | None => 2,
        };
    }
    width
}

fn infer_game(root: &Path, path: &Path, metadata_game: Option<&str>) -> Option<String> {
    if let Some(game) = metadata_game.and_then(clean_optional_owned) {
        return Some(game);
    }

    const GENERIC: &[&str] = &[
        "videos",
        "captures",
        "clips",
        "recordings",
        "nvidia",
        "geforce",
        "instant replay",
        "amd",
        "radeon",
        "relive",
        "adrenalin",
        "obs",
        "desktop",
        "share",
        "replay",
    ];
    if let Ok(relative) = path.strip_prefix(root) {
        for component in relative.components().rev().skip(1) {
            let name = component.as_os_str().to_string_lossy();
            if !name.trim().is_empty()
                && !GENERIC
                    .iter()
                    .any(|generic| name.eq_ignore_ascii_case(generic))
            {
                return clean_optional(Some(&name));
            }
        }
    }

    let stem = path.file_stem()?.to_string_lossy();
    let date_position = find_filename_date_start(&stem).unwrap_or(stem.len());
    let mut candidate = trim_name_start(&stem[..date_position]).to_owned();
    for suffix in [" Instant Replay", " Replay", " DVR", " OBS"] {
        if candidate
            .to_ascii_lowercase()
            .ends_with(&suffix.to_ascii_lowercase())
        {
            candidate.truncate(candidate.len() - suffix.len());
        }
    }
    let candidate = trim_name_start(&candidate);
    if candidate.len() >= 2
        && !GENERIC
            .iter()
            .any(|generic| candidate.eq_ignore_ascii_case(generic))
    {
        Some(candidate.to_owned())
    } else {
        None
    }
}

fn clean_optional_owned(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn find_filename_date_start(value: &str) -> Option<usize> {
    for (index, _) in value.char_indices() {
        let rest = &value[index..];
        if rest.len() >= 8 && rest.as_bytes()[..4].iter().all(u8::is_ascii_digit) {
            let year = rest[..4].parse::<i32>().ok()?;
            if (1990..=2100).contains(&year) {
                return Some(index);
            }
        }
    }
    None
}

fn trim_name_start(value: &str) -> &str {
    value.trim_matches(|character: char| character.is_whitespace() || "-_ .".contains(character))
}

#[derive(Clone, Debug, Default)]
struct RuntimeStatus {
    active: bool,
    pending_requests: usize,
    monitor_active: bool,
    last_scan_started_ms: Option<i64>,
    last_scan_finished_ms: Option<i64>,
    last_error: Option<String>,
    counts: Option<StatusCounts>,
    counts_generation: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct StatusCounts {
    total: usize,
    indexed: usize,
    indexing: usize,
    missing: usize,
    errors: usize,
    favorites: usize,
    shared: usize,
}

enum WorkerCommand {
    RescanAll,
    RescanFolder(i64),
    RescanPath {
        path: PathBuf,
        manual: bool,
        force_probe: bool,
    },
    ReprobeAudioMetadata(Vec<PathBuf>),
    WatchFolder(PathBuf),
    UnwatchFolder(PathBuf),
    Watch(notify::Result<Event>),
    Shutdown,
}

#[derive(Default)]
struct ScanState {
    cancel: Mutex<Option<Arc<AtomicBool>>>,
}

impl ScanState {
    fn begin(self: &Arc<Self>) -> ScanRun {
        let cancellation = Arc::new(AtomicBool::new(false));
        if let Ok(mut current) = self.cancel.lock() {
            *current = Some(Arc::clone(&cancellation));
        }
        ScanRun {
            state: Arc::clone(self),
            cancellation,
        }
    }

    fn cancel(&self) -> bool {
        let Ok(current) = self.cancel.lock() else {
            return false;
        };
        let Some(cancellation) = current.as_ref() else {
            return false;
        };
        cancellation.store(true, Ordering::SeqCst);
        true
    }

    fn cancellation(&self) -> Option<Arc<AtomicBool>> {
        self.cancel
            .lock()
            .ok()
            .and_then(|current| current.as_ref().map(Arc::clone))
    }

    fn is_cancelled(&self) -> bool {
        self.cancellation()
            .is_some_and(|cancellation| cancellation.load(Ordering::SeqCst))
    }
}

struct ScanRun {
    state: Arc<ScanState>,
    cancellation: Arc<AtomicBool>,
}

impl Drop for ScanRun {
    fn drop(&mut self) {
        if let Ok(mut current) = self.state.cancel.lock()
            && current
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(active, &self.cancellation))
        {
            *current = None;
        }
    }
}

struct Worker {
    database: Database,
    probe: Arc<dyn MediaProbe>,
    options: CatalogOptions,
    runtime: Arc<Mutex<RuntimeStatus>>,
    events: SyncSender<CatalogEvent>,
    cancel: Arc<AtomicBool>,
    scan: Arc<ScanState>,
    rescan_requested: Arc<AtomicBool>,
    watcher: Option<RecommendedWatcher>,
    pending_rename: Option<PendingRename>,
}

struct PendingRename {
    from: PathBuf,
    observed: Instant,
}

impl Worker {
    fn run(mut self, receiver: Receiver<WorkerCommand>, sender: SyncSender<WorkerCommand>) {
        if self.options.watch {
            self.start_watcher(sender);
        }
        if self.options.initial_scan {
            self.request_received();
            self.scan_all();
        }
        self.set_active(false);

        while !self.cancel.load(Ordering::SeqCst) {
            if self.rescan_requested.swap(false, Ordering::SeqCst) {
                self.scan_all();
            }
            self.flush_stale_rename();
            match receiver.recv_timeout(Duration::from_millis(200)) {
                Ok(WorkerCommand::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Ok(WorkerCommand::RescanAll) => {
                    self.request_received();
                    self.scan_all();
                }
                Ok(WorkerCommand::RescanFolder(id)) => {
                    self.request_received();
                    if let Ok(Some(folder)) = self.database.folder(id) {
                        self.watch_folder(&folder.path);
                        self.scan_folder(&folder);
                    } else {
                        self.set_active(false);
                    }
                }
                Ok(WorkerCommand::RescanPath {
                    path,
                    manual,
                    force_probe,
                }) => {
                    self.request_received();
                    self.index_or_miss(&path, manual, force_probe);
                }
                Ok(WorkerCommand::ReprobeAudioMetadata(paths)) => {
                    self.request_received();
                    self.reprobe_audio_metadata(paths);
                    self.set_active(false);
                }
                Ok(WorkerCommand::WatchFolder(path)) => self.watch_folder(&path),
                Ok(WorkerCommand::UnwatchFolder(path)) => {
                    if let Some(watcher) = &mut self.watcher {
                        let _ = watcher.unwatch(&path);
                    }
                }
                Ok(WorkerCommand::Watch(Ok(event))) => self.handle_event(event),
                Ok(WorkerCommand::Watch(Err(error))) => self.report_error(None, error.to_string()),
                Err(mpsc::RecvTimeoutError::Timeout) => self.flush_stale_rename(),
            }
            if !self
                .runtime
                .lock()
                .map(|guard| guard.active)
                .unwrap_or(false)
            {
                self.set_active(false);
            }
        }
    }

    fn start_watcher(&mut self, sender: SyncSender<WorkerCommand>) {
        let event_sender = sender.clone();
        let overflow = Arc::clone(&self.rescan_requested);
        match RecommendedWatcher::new(
            move |event| {
                if event_sender.try_send(WorkerCommand::Watch(event)).is_err() {
                    overflow.store(true, Ordering::SeqCst);
                }
            },
            notify::Config::default(),
        ) {
            Ok(watcher) => {
                self.watcher = Some(watcher);
                if let Ok(mut runtime) = self.runtime.lock() {
                    runtime.monitor_active = true;
                }
                if let Ok(folders) = self.database.folders() {
                    for folder in folders {
                        self.watch_folder(&folder.path);
                    }
                }
            }
            Err(error) => {
                self.report_error(None, format!("Start recording folder monitoring: {error}"));
            }
        }
    }

    fn watch_folder(&mut self, path: &Path) {
        if let Some(watcher) = &mut self.watcher
            && let Err(error) = watcher.watch(path, RecursiveMode::Recursive)
        {
            self.report_error(Some(path.to_path_buf()), error.to_string());
        }
    }

    fn request_received(&self) {
        self.set_active(true);
        self.set_pending_delta(-1);
    }

    fn set_pending_delta(&self, delta: i64) {
        if let Ok(mut runtime) = self.runtime.lock() {
            runtime.pending_requests = if delta < 0 {
                runtime
                    .pending_requests
                    .saturating_sub(delta.unsigned_abs() as usize)
            } else {
                runtime.pending_requests.saturating_add(delta as usize)
            };
        }
    }

    fn set_active(&self, active: bool) {
        if let Ok(mut runtime) = self.runtime.lock() {
            runtime.active = active;
        }
    }

    fn mark_scanning(&self) {
        self.set_active(true);
        if let Ok(mut runtime) = self.runtime.lock() {
            runtime.last_scan_started_ms = Some(now_ms());
            runtime.last_error = None;
        }
        let _ = self.events.try_send(CatalogEvent::IndexingStarted);
    }

    fn finish_scan(&self, indexed: usize, missing: usize, errors: usize) {
        if let Ok(mut runtime) = self.runtime.lock() {
            runtime.active = false;
            runtime.last_scan_finished_ms = Some(now_ms());
            runtime.counts = None;
            runtime.counts_generation = runtime.counts_generation.wrapping_add(1);
        }
        let _ = self.events.try_send(CatalogEvent::IndexingFinished {
            indexed,
            missing,
            errors,
        });
    }

    fn report_error(&self, path: Option<PathBuf>, message: String) {
        if let Ok(mut runtime) = self.runtime.lock() {
            runtime.last_error = Some(message.clone());
        }
        let _ = self.events.try_send(CatalogEvent::Error { path, message });
    }

    fn scan_all(&mut self) {
        let _scan = self.scan.begin();
        self.mark_scanning();
        let folders = match self.database.folders() {
            Ok(folders) => folders,
            Err(error) => {
                self.report_error(None, error.to_string());
                self.finish_scan(0, 0, 1);
                return;
            }
        };
        let mut indexed = 0;
        let mut missing = 0;
        let mut errors = 0;
        for folder in folders {
            if self.cancel.load(Ordering::SeqCst) || self.scan.is_cancelled() {
                break;
            }
            self.watch_folder(&folder.path);
            let (folder_indexed, folder_missing, folder_errors) = self.scan_folder_counts(&folder);
            indexed += folder_indexed;
            missing += folder_missing;
            errors += folder_errors;
        }
        self.finish_scan(indexed, missing, errors);
    }

    fn scan_folder(&mut self, folder: &LibraryFolder) -> (usize, usize, usize) {
        let _scan = self.scan.begin();
        self.mark_scanning();
        let counts = self.scan_folder_counts(folder);
        self.finish_scan(counts.0, counts.1, counts.2);
        counts
    }

    fn scan_folder_counts(&mut self, folder: &LibraryFolder) -> (usize, usize, usize) {
        if !folder.path.is_dir() {
            // The root is temporarily unavailable (unplugged or disconnected
            // drive). Never remove rows: only mark the entries unavailable so a
            // later scan can restore them.
            let empty = HashSet::new();
            let missing = self
                .database
                .mark_missing_under_folder(folder.id, &empty)
                .unwrap_or_default();
            for (id, path) in &missing {
                let _ = self.events.try_send(CatalogEvent::RecordingMissing {
                    id: id.clone(),
                    path: path.clone(),
                });
            }
            return (0, missing.len(), 0);
        }
        let mut seen = HashSet::new();
        let mut companion_files = Vec::new();
        let mut indexed = 0;
        let mut errors = 0;
        let mut complete = true;
        for entry in WalkDir::new(&folder.path)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| entry.depth() == 0 || !ignored_directory(entry.path()))
        {
            if self.cancel.load(Ordering::SeqCst) || self.scan.is_cancelled() {
                complete = false;
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    complete = false;
                    errors += 1;
                    self.report_error(None, error.to_string());
                    continue;
                }
            };
            if !entry.file_type().is_file() {
                continue;
            }
            if crate::companion_audio::is_companion_audio_candidate(entry.path()) {
                companion_files.push(entry.path().to_path_buf());
                continue;
            }
            if !is_video_file(entry.path()) {
                continue;
            }
            let canonical = match library_canonical_path(entry.path()) {
                Ok(path) => path,
                Err(error) => {
                    errors += 1;
                    self.report_error(Some(entry.path().to_path_buf()), error.to_string());
                    continue;
                }
            };
            seen.insert(path_key(&canonical));
            match self.index_path(&canonical, Some(folder.id)) {
                Ok(Some(true)) => indexed += 1,
                Ok(Some(false)) => {}
                Ok(None) => {}
                Err(error) => {
                    if self.cancel.load(Ordering::SeqCst) || self.scan.is_cancelled() {
                        complete = false;
                        break;
                    }
                    errors += 1;
                    let _ =
                        self.database
                            .set_error(&canonical, Some(folder.id), &format!("{error:#}"));
                    self.report_error(Some(canonical), format!("{error:#}"));
                }
            }
        }
        if complete && !self.cancel.load(Ordering::SeqCst) && !self.scan.is_cancelled() {
            self.refresh_unchanged_companions(&companion_files);
        }
        let mut missing = 0;
        if complete
            && !self.cancel.load(Ordering::SeqCst)
            && !self.scan.is_cancelled()
            && let Ok(items) = self.database.mark_missing_under_folder(folder.id, &seen)
        {
            missing = items.len();
            for (id, path) in items {
                let _ = self
                    .events
                    .try_send(CatalogEvent::RecordingMissing { id, path });
            }
        }
        (indexed, missing, errors)
    }

    fn index_or_miss(&mut self, path: &Path, manual: bool, force_probe: bool) {
        let _scan = self.scan.begin();
        self.set_active(true);
        let folders = match self.database.folders() {
            Ok(folders) => folders,
            Err(error) => {
                self.report_error(Some(path.to_path_buf()), error.to_string());
                self.set_active(false);
                return;
            }
        };
        let within_folders = lexical_path_within_folders(path, &folders);
        if !within_folders && !(manual && path.is_absolute() && !has_parent_component(path)) {
            self.report_error(
                Some(path.to_path_buf()),
                "Watcher path is outside configured recording folders".to_owned(),
            );
            self.set_active(false);
            return;
        }
        if !path.exists() {
            if let Ok(Some((id, path))) = self.database.mark_missing(path) {
                let _ = self
                    .events
                    .try_send(CatalogEvent::RecordingMissing { id, path });
            }
            self.set_active(false);
            return;
        }
        if !is_video_file(path) {
            self.set_active(false);
            return;
        }
        let canonical = if within_folders {
            match canonical_path_within_folders(path, &folders, true) {
                Ok(path) => path,
                Err(error) => {
                    self.report_error(Some(path.to_path_buf()), format!("{error:#}"));
                    self.set_active(false);
                    return;
                }
            }
        } else {
            match library_canonical_path(path) {
                Ok(path) if path.is_file() => path,
                Ok(_) => {
                    self.set_active(false);
                    return;
                }
                Err(error) => {
                    self.report_error(Some(path.to_path_buf()), format!("{error:#}"));
                    self.set_active(false);
                    return;
                }
            }
        };
        let folder_id = canonical_path_folder(&canonical, &folders);
        if folder_id.is_none() && !manual {
            self.set_active(false);
            return;
        }
        match self.index_path_manual_mode(&canonical, folder_id, manual, force_probe) {
            Ok(_) => {}
            Err(error) => {
                let _ = self
                    .database
                    .set_error(&canonical, folder_id, &format!("{error:#}"));
                self.report_error(Some(canonical), format!("{error:#}"));
            }
        }
        self.set_active(false);
    }

    fn reprobe_audio_metadata(&mut self, paths: Vec<PathBuf>) {
        let Ok(folders) = self.database.folders() else {
            return;
        };
        for path in paths {
            if self.cancel.load(Ordering::SeqCst) || self.scan.is_cancelled() {
                break;
            }
            if !path.exists() || !is_video_file(&path) {
                continue;
            }
            let canonical = match canonical_path_within_folders(&path, &folders, true) {
                Ok(path) => path,
                Err(error) => {
                    self.report_error(Some(path), format!("{error:#}"));
                    continue;
                }
            };
            let folder_id = canonical_path_folder(&canonical, &folders);
            if let Err(error) = self.index_path_mode(&canonical, folder_id, true, false) {
                self.report_error(Some(canonical), format!("{error:#}"));
            }
        }
    }

    fn folder_for_path(&self, path: &Path) -> Option<i64> {
        let canonical = library_canonical_path(path).ok()?;
        let folders = self.database.folders().ok()?;
        canonical_path_folder(&canonical, &folders)
    }

    fn index_path(&mut self, path: &Path, folder_id: Option<i64>) -> Result<Option<bool>> {
        self.index_path_manual(path, folder_id, false)
    }

    fn index_path_manual(
        &mut self,
        path: &Path,
        folder_id: Option<i64>,
        manual: bool,
    ) -> Result<Option<bool>> {
        self.index_path_mode(path, folder_id, false, manual)
    }

    fn index_path_manual_mode(
        &mut self,
        path: &Path,
        folder_id: Option<i64>,
        manual: bool,
        force_probe: bool,
    ) -> Result<Option<bool>> {
        self.index_path_mode(path, folder_id, force_probe, manual)
    }

    fn index_path_mode(
        &mut self,
        path: &Path,
        folder_id: Option<i64>,
        force_probe: bool,
        manual: bool,
    ) -> Result<Option<bool>> {
        let _individual_scan = self
            .scan
            .cancellation()
            .is_none()
            .then(|| self.scan.begin());
        let cancellation = self
            .scan
            .cancellation()
            .unwrap_or_else(|| Arc::clone(&self.cancel));
        ensure!(
            !cancellation.load(Ordering::SeqCst),
            "Indexing was cancelled"
        );
        let mut stamp = match settled_file_stamp(path, &self.options.stability)? {
            Some(stamp) => stamp,
            None => wait_for_stable_file(path, &self.options.stability, &cancellation)?,
        };
        if !force_probe
            && let Some(indexed) = self.database.recording_stamp(path)?
            && indexed.file_size == i64::try_from(stamp.len).unwrap_or(i64::MAX)
            && indexed.modified_ns == stamp.modified_ns
            && indexed.identity == stamp.identity
            && indexed.status == IndexStatus::Indexed
        {
            return Ok(None);
        }

        let mut prepared = None;
        let mut last_error = None;
        for _ in 0..self.options.stability.probe_attempts.max(1) {
            ensure!(
                !cancellation.load(Ordering::SeqCst),
                "Indexing was cancelled"
            );
            match self.probe.probe_details(path, &cancellation) {
                Ok(media) => {
                    let after = file_stamp(path)?;
                    if same_file_version(&stamp, &after) {
                        prepared = Some((media, after));
                        break;
                    }
                    last_error = Some(anyhow::anyhow!(
                        "Recording changed while metadata was being read"
                    ));
                    stamp = wait_for_stable_file(path, &self.options.stability, &cancellation)?;
                }
                Err(error) => {
                    last_error = Some(error);
                    if self.cancel.load(Ordering::SeqCst) || cancellation.load(Ordering::SeqCst) {
                        break;
                    }
                    thread::sleep(self.options.stability.poll_interval);
                }
            }
        }
        let ProbedMedia {
            info,
            recorded_at_ms,
            game: probed_game,
        } = prepared.map(|(media, _)| media).ok_or_else(|| {
            last_error.unwrap_or_else(|| anyhow::anyhow!("FFprobe returned no metadata"))
        })?;
        let stamped_after_probe = file_stamp(path)?;
        ensure!(
            same_file_version(&stamp, &stamped_after_probe),
            "Recording changed after metadata was read"
        );
        let stamp = stamped_after_probe;

        let filename = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Recording".to_owned());
        let date = date_from_filename(&filename)
            .or(recorded_at_ms)
            .unwrap_or_else(|| file_modified_ms(path));
        let root = folder_id
            .and_then(|id| self.database.folder(id).ok().flatten())
            .map(|folder| folder.path)
            .unwrap_or_else(|| path.parent().unwrap_or(path).to_path_buf());
        let game = infer_game(&root, path, probed_game.as_deref());
        let bitrate = stamp
            .len
            .saturating_mul(8_000)
            .checked_div(info.duration_ms)
            .unwrap_or(0);
        let companion = companion_audio_for(path, info.duration_ms, &self.options.ffprobe);
        let id = self.database.upsert_recording(
            path,
            folder_id,
            &filename,
            game.as_deref(),
            date,
            info.duration_ms,
            &info,
            bitrate,
            &stamp,
            RecordingSource::detect(path),
            manual,
            companion.as_ref(),
        )?;
        let path_owned = path.to_path_buf();
        let event = if id.1 {
            CatalogEvent::RecordingAdded {
                id: id.0,
                path: path_owned,
            }
        } else {
            CatalogEvent::RecordingUpdated {
                id: id.0,
                path: path_owned,
            }
        };
        let _ = self.events.try_send(event);
        Ok(Some(id.1))
    }

    fn handle_event(&mut self, event: Event) {
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        self.set_active(true);
        if let EventKind::Modify(notify::event::ModifyKind::Name(mode)) = &event.kind {
            match mode {
                notify::event::RenameMode::From => {
                    if let Some(path) = event.paths.first() {
                        self.pending_rename = Some(PendingRename {
                            from: path.clone(),
                            observed: Instant::now(),
                        });
                    }
                    self.set_active(false);
                    return;
                }
                notify::event::RenameMode::Both if event.paths.len() >= 2 => {
                    self.pending_rename = None;
                    if let Err(error) = self.apply_rename(&event.paths[0], &event.paths[1]) {
                        self.report_error(Some(event.paths[1].clone()), format!("{error:#}"));
                    }
                    self.set_active(false);
                    return;
                }
                notify::event::RenameMode::To => {
                    if let (Some(pending), Some(destination)) =
                        (self.pending_rename.take(), event.paths.first())
                        && let Err(error) = self.apply_rename(&pending.from, destination)
                    {
                        self.report_error(Some(destination.clone()), format!("{error:#}"));
                    }
                    self.set_active(false);
                    return;
                }
                _ => {}
            }
        }
        if matches!(
            event.kind,
            EventKind::Remove(notify::event::RemoveKind::Folder)
        ) {
            for path in &event.paths {
                let _ = self.mark_missing_prefix(path);
            }
            self.set_active(false);
            return;
        }
        for path in event.paths {
            if path.is_dir() {
                continue;
            }
            if crate::companion_audio::is_companion_audio_candidate(&path) {
                self.reevaluate_companions(&path);
                continue;
            }
            if path.exists() {
                if is_video_file(&path) {
                    let folder_id = self.folder_for_path(&path);
                    if let Err(error) = self.index_path(&path, folder_id) {
                        let _ = self
                            .database
                            .set_error(&path, folder_id, &format!("{error:#}"));
                        self.report_error(Some(path), format!("{error:#}"));
                    }
                }
            } else if let Ok(Some((id, path))) = self.database.mark_missing(&path) {
                let _ = self
                    .events
                    .try_send(CatalogEvent::RecordingMissing { id, path });
            }
        }
        self.set_active(false);
    }

    fn flush_stale_rename(&mut self) {
        let stale = self
            .pending_rename
            .as_ref()
            .is_some_and(|pending| pending.observed.elapsed() >= RENAME_PAIR_TIMEOUT);
        if !stale {
            return;
        }
        if let Some(pending) = self.pending_rename.take() {
            let _ = self.mark_missing_prefix(&pending.from);
        }
    }

    fn apply_rename(&mut self, old: &Path, new: &Path) -> Result<()> {
        if crate::companion_audio::is_companion_audio_candidate(old)
            || crate::companion_audio::is_companion_audio_candidate(new)
        {
            self.reevaluate_companions(old);
            self.reevaluate_companions(new);
            return Ok(());
        }
        let folders = self.database.folders()?;
        ensure!(
            lexical_path_within_folders(old, &folders),
            "Rename source is outside configured recording folders"
        );
        if new.is_dir() {
            let new = canonical_path_within_folders(new, &folders, false)?;
            ensure!(new.is_dir(), "Rename destination is not a recording folder");
            for (id, path) in self.database.rename_directory(old, &new)? {
                let _ = self
                    .events
                    .try_send(CatalogEvent::RecordingUpdated { id, path });
            }
            return Ok(());
        }
        if new.exists() && is_video_file(new) {
            if let Some((id, path)) = self.database.rename_path(old, new)? {
                let _ = self
                    .events
                    .try_send(CatalogEvent::RecordingUpdated { id, path });
            }
            self.index_or_miss(new, false, false);
        } else {
            self.mark_missing_prefix(old)?;
        }
        Ok(())
    }

    fn mark_missing_prefix(&mut self, prefix: &Path) -> Result<()> {
        ensure!(
            lexical_path_within_folders(prefix, &self.database.folders()?),
            "Missing-forwarding path is outside configured recording folders"
        );
        for (id, path) in self.database.mark_missing_under_prefix(prefix)? {
            let _ = self
                .events
                .try_send(CatalogEvent::RecordingMissing { id, path });
        }
        Ok(())
    }

    /// Associations for already indexed videos are re-checked on each complete
    /// folder scan when a candidate audio file is present but the stored
    /// association is missing or its file changed. Unchanged associations cost
    /// nothing extra.
    fn refresh_unchanged_companions(&mut self, audio_files: &[PathBuf]) {
        for audio in audio_files {
            for video in companion_videos_for(audio) {
                if !video.exists() || !is_video_file(&video) {
                    continue;
                }
                let Ok(Some(row)) = self.database.recording_by_path(&video) else {
                    continue;
                };
                let needs_refresh = match &row.companion_audio {
                    None => true,
                    Some(companion) => {
                        !companion.path.exists()
                            || crate::companion_audio::identity_changed(companion)
                    }
                };
                if !needs_refresh {
                    continue;
                }
                let folder_id = self.folder_for_path(&video);
                if let Err(error) = self.index_path_mode(&video, folder_id, true, false) {
                    self.report_error(Some(video), format!("{error:#}"));
                }
            }
        }
    }

    /// A companion audio file appeared, vanished or was renamed: re-probe the
    /// videos that may own it so their stored association reflects the disk.
    fn reevaluate_companions(&mut self, audio: &Path) {
        for video in companion_videos_for(audio) {
            if !video.exists() || !is_video_file(&video) {
                continue;
            }
            let folder_id = self.folder_for_path(&video);
            if let Err(error) = self.index_path_mode(&video, folder_id, true, false) {
                self.report_error(Some(video), format!("{error:#}"));
            }
        }
    }
}

fn ignored_directory(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    name.starts_with('.')
        || name.eq_ignore_ascii_case("System Volume Information")
        || name.eq_ignore_ascii_case("$RECYCLE.BIN")
        || name.eq_ignore_ascii_case("$Recycle.Bin")
}

struct CatalogHandle {
    database: Database,
    stability: StabilityPolicy,
    sender: SyncSender<WorkerCommand>,
    event_sender: SyncSender<CatalogEvent>,
    events: Mutex<Receiver<CatalogEvent>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    runtime: Arc<Mutex<RuntimeStatus>>,
    cancel: Arc<AtomicBool>,
    scan: Arc<ScanState>,
    /// Shared with the I/O worker so an on-demand re-probe can run without
    /// queueing behind a long scan.
    probe: Arc<dyn MediaProbe>,
}

/// Cloneable library handle. All clones share one SQLite catalog, event queue and I/O worker.
#[derive(Clone)]
pub struct Catalog {
    handle: Arc<CatalogHandle>,
}

impl std::fmt::Debug for Catalog {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Catalog")
            .field("database", &self.handle.database.path)
            .finish_non_exhaustive()
    }
}

impl Catalog {
    pub fn open(database: impl AsRef<Path>, options: CatalogOptions) -> Result<Self> {
        Self::open_with_probe(
            Arc::new(Ffprobe(options.ffprobe.clone())),
            database.as_ref(),
            options,
        )
    }

    fn open_with_probe(
        probe: Arc<dyn MediaProbe>,
        database_path: &Path,
        options: CatalogOptions,
    ) -> Result<Self> {
        ensure!(
            !database_path.as_os_str().is_empty(),
            "Library database path is empty"
        );
        let database = Database::open(database_path)?;
        if options.include_common_folders {
            database.ensure_common_folders()?;
        }
        let (sender, receiver) = mpsc::sync_channel(WORK_CAPACITY);
        let (event_sender, event_receiver) = mpsc::sync_channel(EVENT_CAPACITY);
        let worker_event_sender = event_sender.clone();
        let runtime = Arc::new(Mutex::new(RuntimeStatus {
            pending_requests: usize::from(options.initial_scan),
            active: options.initial_scan,
            ..RuntimeStatus::default()
        }));
        let cancel = Arc::new(AtomicBool::new(false));
        let scan = Arc::new(ScanState::default());
        let rescan_requested = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            database: database.clone(),
            probe: Arc::clone(&probe),
            options,
            runtime: Arc::clone(&runtime),
            events: worker_event_sender,
            cancel: Arc::clone(&cancel),
            scan: Arc::clone(&scan),
            rescan_requested,
            watcher: None,
            pending_rename: None,
        };
        let stability = worker.options.stability.clone();
        let worker_sender = sender.clone();
        let worker_handle = thread::Builder::new()
            .name("clip-library-indexer".to_owned())
            .spawn(move || worker.run(receiver, worker_sender))
            .context("Start the recording library worker")?;
        let catalog = Self {
            handle: Arc::new(CatalogHandle {
                database,
                stability,
                sender,
                event_sender,
                events: Mutex::new(event_receiver),
                worker: Mutex::new(Some(worker_handle)),
                runtime,
                cancel,
                scan,
                probe,
            }),
        };
        let legacy_audio = catalog.handle.database.legacy_multiaudio_paths()?;
        if !legacy_audio.is_empty() {
            catalog.enqueue(WorkerCommand::ReprobeAudioMetadata(legacy_audio), true)?;
        }
        Ok(catalog)
    }

    pub fn folders(&self) -> Result<Vec<LibraryFolder>> {
        self.handle.database.folders()
    }

    pub fn add_folder(&self, path: impl AsRef<Path>) -> Result<LibraryFolder> {
        let path = normalize_folder(path.as_ref())?;
        let folder = self
            .handle
            .database
            .add_folder(&path, RecordingSource::detect(&path))?;
        let _ = self
            .handle
            .event_sender
            .try_send(CatalogEvent::FolderAdded { path: path.clone() });
        self.enqueue(WorkerCommand::WatchFolder(path.clone()), false)?;
        self.enqueue(WorkerCommand::RescanFolder(folder.id), true)?;
        Ok(folder)
    }

    /// Adds every currently existing conventional Windows recording folder.
    pub fn add_common_folders(&self) -> Result<Vec<LibraryFolder>> {
        let mut folders = Vec::new();
        for path in common_recording_folders() {
            let folder = self.add_folder(path)?;
            if !folders
                .iter()
                .any(|existing: &LibraryFolder| existing.id == folder.id)
            {
                folders.push(folder);
            }
        }
        Ok(folders)
    }

    /// Copies a manual or drag-and-drop video into a configured folder under a unique name.
    /// The source is never moved or overwritten.
    pub fn import_recording(&self, source: impl AsRef<Path>, folder_id: i64) -> Result<PathBuf> {
        let source = library_canonical_path(source.as_ref())
            .with_context(|| format!("Open imported video {}", source.as_ref().display()))?;
        ensure!(source.is_file(), "Imported video is not a file");
        ensure!(
            is_video_file(&source),
            "Imported file is not a supported video"
        );
        let folder = self
            .handle
            .database
            .folder(folder_id)?
            .context("Recording folder was not found")?;
        wait_for_stable_file(&source, &self.handle.stability, &self.handle.cancel)?;

        let filename = source
            .file_name()
            .context("Imported video has no filename")?;
        let destination = unique_import_destination(&folder.path, filename);
        let temporary = folder
            .path
            .join(format!(".noisetoggle-import-{}.part", Uuid::new_v4()));
        if let Err(error) = fs::copy(&source, &temporary) {
            let _ = fs::remove_file(&temporary);
            return Err(error).with_context(|| format!("Copy {}", source.display()));
        }
        if let Err(error) = fs::rename(&temporary, &destination) {
            let _ = fs::remove_file(&temporary);
            return Err(error)
                .with_context(|| format!("Finalize imported video {}", destination.display()));
        }
        let canonical = library_canonical_path(&destination).unwrap_or(destination);
        self.enqueue(
            WorkerCommand::RescanPath {
                path: canonical.clone(),
                manual: true,
                force_probe: false,
            },
            true,
        )?;
        Ok(canonical)
    }

    pub fn remove_folder(&self, id: i64) -> Result<()> {
        if let Some(folder) = self.handle.database.remove_folder(id)? {
            self.invalidate_status_counts();
            let _ = self
                .handle
                .event_sender
                .try_send(CatalogEvent::FolderRemoved {
                    path: folder.path.clone(),
                });
            self.enqueue(WorkerCommand::UnwatchFolder(folder.path), false)?;
        }
        Ok(())
    }

    pub fn rescan(&self) -> Result<()> {
        self.enqueue(WorkerCommand::RescanAll, true)
    }

    /// Cooperatively cancels the active scan or FFprobe. Queued work, watchers,
    /// ready recordings, and future rescans remain intact.
    pub fn cancel_scan(&self) -> bool {
        self.handle.scan.cancel()
    }

    pub fn refresh(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        ensure!(path.is_absolute(), "Recording path must be absolute");
        ensure!(
            !has_parent_component(path),
            "Recording path is not a valid library path"
        );
        let folders = self.handle.database.folders()?;
        // Library actions also work for manual/orphan rows, but an arbitrary
        // path outside every monitored folder must already be known.
        let canonical = if lexical_path_within_folders(path, &folders) {
            canonical_path_within_folders(path, &folders, true)?
        } else {
            ensure!(
                self.handle.database.recording_by_path(path)?.is_some(),
                "Recording path is outside configured recording folders"
            );
            library_canonical_path(path)
                .with_context(|| format!("Open recording path {}", path.display()))?
        };
        ensure!(canonical.is_file(), "Recording path is not a file");
        ensure!(is_video_file(&canonical), "Recording path is not a video");
        // Keep a companion association in sync on an explicit refresh even when
        // the video itself is unchanged.
        let force_probe = self
            .handle
            .database
            .recording_by_path(&canonical)?
            .is_some_and(|recording| match &recording.companion_audio {
                Some(companion) => {
                    !companion.path.exists() || crate::companion_audio::identity_changed(companion)
                }
                None => directory_has_companion_candidate(&canonical),
            });
        self.enqueue(
            WorkerCommand::RescanPath {
                path: canonical,
                manual: false,
                force_probe,
            },
            true,
        )
    }

    pub fn page(&self, query: LibraryQuery) -> Result<Page<Recording>> {
        self.handle.database.page(&query)
    }

    pub fn recording(&self, id: &str) -> Result<Option<Recording>> {
        self.handle.database.recording(id)
    }

    pub fn recording_by_path(&self, path: impl AsRef<Path>) -> Result<Option<Recording>> {
        self.handle.database.recording_by_path(path.as_ref())
    }

    /// Re-probes one already indexed recording and replaces its stored stream
    /// metadata, returning the fresh tracks.
    ///
    /// Opening a project built from a pre-version-2 row would otherwise keep
    /// its generic `Audio N` labels (and a saved draft would keep them for
    /// good). The probe only runs when the caller asks for it, so a normal open
    /// never pays for it. Returns `Ok(None)` when the path is not in the
    /// catalog.
    pub fn refresh_audio_tracks(&self, path: &Path) -> Result<Option<Vec<AudioTrack>>> {
        let Some(recording) = self.handle.database.recording_by_path(path)? else {
            return Ok(None);
        };
        let cancel = AtomicBool::new(false);
        let media = self.handle.probe.probe_details(path, &cancel)?;
        let tracks = media.info.audio_tracks;
        self.handle.database.update_audio_tracks(path, &tracks)?;
        let _ = self
            .handle
            .event_sender
            .try_send(CatalogEvent::RecordingUpdated {
                id: recording.id,
                path: path.to_path_buf(),
            });
        Ok(Some(tracks))
    }

    pub fn set_favorite(&self, id: &str, favorite: bool) -> Result<()> {
        let result = self.handle.database.set_favorite(id, favorite);
        if result.is_ok() {
            self.invalidate_status_counts();
        }
        result
    }

    pub fn set_correction(&self, id: &str, correction: Option<&RecordingCorrection>) -> Result<()> {
        let result = self.handle.database.set_correction(id, correction);
        if result.is_ok() {
            self.invalidate_status_counts();
        }
        result
    }

    pub fn set_upload_state(
        &self,
        id: &str,
        status: UploadStatus,
        share_url: Option<&str>,
    ) -> Result<()> {
        let result = self.handle.database.set_upload_state(id, status, share_url);
        if result.is_ok() {
            self.invalidate_status_counts();
        }
        result
    }

    /// Re-checks one stored recording against the filesystem and refreshes a
    /// stale `status` instead of trusting the stored value.
    ///
    /// This is the single resolver used by rename, delete, reveal and upload so
    /// a recording that was marked missing by an earlier folder removal works
    /// again as soon as its file is reachable. It refuses non-video paths and
    /// paths that lexically escape their directory.
    pub fn resolve_source(&self, id: &str) -> Result<ResolvedSource> {
        let guard = self
            .handle
            .database
            .recording_guard(id)?
            .context("Recording was not found")?;
        let stored_path = guard.path.clone();
        ensure!(stored_path.is_absolute(), "Recording path is not absolute");
        ensure!(
            !has_parent_component(&stored_path),
            "Recording path is not a valid library path"
        );
        ensure!(
            is_video_file(&stored_path),
            "Refusing to operate on a non-video path"
        );
        let canonical = match library_canonical_path(&stored_path) {
            Ok(path) if path.is_file() => Some(path),
            _ => None,
        };
        let Some(path) = canonical else {
            // Missing or a disconnected root: keep the row, only record that the
            // source is currently unavailable.
            if guard.status != IndexStatus::Missing {
                let _ = self
                    .handle
                    .database
                    .set_status_by_id(id, IndexStatus::Missing);
            }
            return Ok(ResolvedSource {
                id: id.to_owned(),
                path: stored_path.clone(),
                stored_path,
                exists: false,
                status: IndexStatus::Missing,
                identity_matches: false,
                companion_audio: guard.companion_audio,
                identity: None,
            });
        };
        let stamp = file_stamp(&path)?;
        let identity_matches = match (guard.identity, stamp.identity) {
            (Some(stored), Some(current)) => stored == current,
            // Legacy rows predate identity and are accepted by path.
            (None, _) => true,
            (Some(_), None) => false,
        };
        if identity_matches && guard.status != IndexStatus::Indexed {
            let _ = self
                .handle
                .database
                .set_status_by_id(id, IndexStatus::Indexed);
        }
        Ok(ResolvedSource {
            id: id.to_owned(),
            path,
            stored_path,
            exists: true,
            status: if identity_matches {
                IndexStatus::Indexed
            } else {
                guard.status
            },
            identity_matches,
            companion_audio: guard.companion_audio,
            identity: stamp.identity,
        })
    }

    /// Renames only the name shown in the library (display-name rename).
    pub fn rename_recording_display(&self, id: &str, new_name: &str) -> Result<Recording> {
        let title = new_name.trim();
        ensure!(!title.is_empty(), "A recording name cannot be empty");
        ensure!(
            !title.chars().any(char::is_control),
            "The recording name contains unsupported characters"
        );
        ensure!(
            title.chars().count() <= 512,
            "The recording name is too long"
        );
        self.handle.database.set_title_correction(id, Some(title))?;
        self.invalidate_status_counts();
        let recording = self
            .handle
            .database
            .recording(id)?
            .context("Recording was not found")?;
        let _ = self
            .handle
            .event_sender
            .try_send(CatalogEvent::RecordingUpdated {
                id: recording.id.clone(),
                path: recording.path.clone(),
            });
        Ok(recording)
    }

    /// Renames a video beside its current location. Existing destinations are never overwritten.
    pub fn rename_recording(&self, id: &str, new_filename: &str) -> Result<Recording> {
        Ok(self.rename_recording_paths(id, new_filename)?.recording)
    }

    /// Physical rename that also reports every changed path so saved drafts can
    /// be rewritten. A companion microphone file is renamed only when its name
    /// derives from the video basename.
    pub fn rename_recording_paths(&self, id: &str, new_filename: &str) -> Result<RenameOutcome> {
        let resolved = self.resolve_source(id)?;
        ensure!(resolved.exists, "Recording file is missing");
        ensure!(
            resolved.identity_matches,
            "The selected recording was replaced; rename was refused"
        );
        validate_filename(new_filename)?;
        let old_path = resolved.path.clone();
        let new_path = old_path
            .parent()
            .context("Recording has no parent directory")?
            .join(new_filename);
        if new_path == old_path {
            let recording = self
                .handle
                .database
                .recording(id)?
                .context("Read the recording")?;
            return Ok(RenameOutcome {
                recording,
                renamed: Vec::new(),
            });
        }
        ensure!(
            is_video_file(&new_path),
            "The new filename must keep a supported video extension"
        );
        ensure!(
            !new_path.exists(),
            "A file with the new name already exists"
        );
        wait_for_stable_file(&old_path, &self.handle.stability, &self.handle.cancel)?;
        let companion_plan = resolved
            .companion_audio
            .as_ref()
            .and_then(|companion| companion_rename_target(&old_path, &new_path, companion));
        if let Some((_, target)) = &companion_plan {
            ensure!(
                crate::companion_audio::is_companion_audio_candidate(target),
                "Refusing to rename a non-audio companion file"
            );
            ensure!(
                !target.exists(),
                "A companion audio file with the new name already exists"
            );
        }
        if let Some((from, to)) = &companion_plan {
            fs::rename(from, to).with_context(|| {
                format!(
                    "Rename companion audio {} to {}",
                    from.display(),
                    to.display()
                )
            })?;
        }
        if let Err(error) = fs::rename(&old_path, &new_path) {
            if let Some((from, to)) = &companion_plan {
                let _ = fs::rename(to, from);
            }
            return Err(error).with_context(|| {
                format!("Rename {} to {}", old_path.display(), new_path.display())
            });
        }
        let updated_companion = resolved.companion_audio.as_ref().map(|companion| {
            let mut updated = companion.clone();
            if let Some((_, to)) = &companion_plan {
                updated.path = to.clone();
            }
            updated
        });
        if let Err(error) =
            self.handle
                .database
                .rename_record_by_id(id, &new_path, updated_companion.as_ref())
        {
            let _ = fs::rename(&new_path, &old_path);
            if let Some((from, to)) = &companion_plan {
                let _ = fs::rename(to, from);
            }
            return Err(error).context("Store the renamed recording");
        }
        let recording = self
            .handle
            .database
            .recording(id)?
            .context("Read the renamed recording")?;
        let _ = self
            .handle
            .event_sender
            .try_send(CatalogEvent::RecordingUpdated {
                id: recording.id.clone(),
                path: recording.path.clone(),
            });
        let mut renamed = vec![(old_path, new_path)];
        if let Some(pair) = companion_plan {
            renamed.push(pair);
        }
        Ok(RenameOutcome { recording, renamed })
    }

    /// Explicitly hides a recording while keeping its row and user state. The
    /// file is never touched, and rescans do not re-add the row until it is
    /// restored with [`Self::restore_excluded`].
    pub fn remove_from_library(&self, id: &str) -> Result<()> {
        let guard = self
            .handle
            .database
            .recording_guard(id)?
            .context("Recording was not found")?;
        self.handle.database.set_excluded(id, true)?;
        self.invalidate_status_counts();
        let _ = self
            .handle
            .event_sender
            .try_send(CatalogEvent::RecordingRemoved {
                id: id.to_owned(),
                path: guard.path,
            });
        Ok(())
    }

    /// Restores a recording removed with [`Self::remove_from_library`].
    pub fn restore_excluded(&self, id: &str) -> Result<()> {
        self.handle.database.restore_excluded(id)?;
        // A folder removal or a pass while the file was gone may have left a
        // stale status; restore to the state the disk reports now.
        if let Some(recording) = self.handle.database.recording(id)? {
            let reachable = library_canonical_path(&recording.path)
                .map(|path| path.is_file())
                .unwrap_or(false);
            let _ = self.handle.database.set_status_by_id(
                id,
                if reachable {
                    IndexStatus::Indexed
                } else {
                    IndexStatus::Missing
                },
            );
        }
        self.invalidate_status_counts();
        if let Some(recording) = self.handle.database.recording(id)? {
            let _ = self
                .handle
                .event_sender
                .try_send(CatalogEvent::RecordingUpdated {
                    id: recording.id.clone(),
                    path: recording.path.clone(),
                });
        }
        Ok(())
    }

    /// Recordings the user explicitly removed from the library.
    pub fn excluded_recordings(&self) -> Result<Vec<Recording>> {
        self.handle.database.excluded_recordings()
    }

    /// Explicitly associates (or clears) companion audio for one recording. A
    /// manual association is preserved by later automatic scans while the file
    /// still exists.
    pub fn set_companion_audio(&self, id: &str, companion: Option<CompanionAudio>) -> Result<()> {
        let companion = companion.map(|mut companion| {
            companion.origin = CompanionOrigin::Manual;
            companion
        });
        self.handle
            .database
            .set_companion_audio_json(id, companion.as_ref())?;
        if let Some(recording) = self.handle.database.recording(id)? {
            let _ = self
                .handle
                .event_sender
                .try_send(CatalogEvent::RecordingUpdated {
                    id: recording.id.clone(),
                    path: recording.path.clone(),
                });
        }
        Ok(())
    }

    /// Deletes an indexed recording only after the caller explicitly confirms the operation.
    ///
    /// The video and (when opted in) its positively identified companion audio
    /// are moved to the Recycle Bin by default. A stale entry whose file is
    /// already gone is removed without touching anything on disk.
    pub fn delete_recording(&self, id: &str, options: DeleteOptions) -> Result<()> {
        ensure!(
            options.confirmed,
            "Recording deletion requires explicit confirmation"
        );
        let resolved = self.resolve_source(id)?;
        if !resolved.exists {
            self.handle.database.delete_record(id)?;
            self.invalidate_status_counts();
            let _ = self
                .handle
                .event_sender
                .try_send(CatalogEvent::RecordingRemoved {
                    id: id.to_owned(),
                    path: resolved.stored_path,
                });
            return Ok(());
        }
        ensure!(
            is_video_file(&resolved.path),
            "Refusing to delete a non-video path"
        );
        ensure!(
            resolved.identity_matches,
            "The selected recording was replaced; deletion was refused"
        );
        let expected_identity = resolved
            .identity
            .context("Recording file identity is unavailable; rescan it before deleting")?;
        wait_for_stable_file(&resolved.path, &self.handle.stability, &self.handle.cancel)?;
        let companion = if options.delete_companion_audio {
            resolved.companion_audio.clone().filter(|companion| {
                companion.path != resolved.path
                    && crate::companion_audio::is_companion_audio_candidate(&companion.path)
                    && companion.path.is_file()
                    && companion_content_matches(companion)
            })
        } else {
            None
        };
        let companion_identity = companion.as_ref().and_then(|companion| {
            file_stamp(&companion.path)
                .ok()
                .and_then(|stamp| stamp.identity)
        });
        delete_verified_file(&resolved.path, expected_identity, options.mode)?;
        let mut companion_error = None;
        if let (Some(companion), Some(identity)) = (&companion, companion_identity)
            && let Err(error) = delete_verified_file(&companion.path, identity, options.mode)
        {
            companion_error = Some(error);
        }
        self.handle.database.delete_record(id)?;
        self.invalidate_status_counts();
        let _ = self
            .handle
            .event_sender
            .try_send(CatalogEvent::RecordingRemoved {
                id: id.to_owned(),
                path: resolved.path,
            });
        if let Some(error) = companion_error {
            return Err(error).context(
                "The video was deleted, but its companion audio file could not be removed",
            );
        }
        Ok(())
    }

    /// Drains events that occurred since the previous poll. One GUI consumer should own this call.
    pub fn poll_events(&self) -> Vec<CatalogEvent> {
        let Ok(receiver) = self.handle.events.lock() else {
            return Vec::new();
        };
        let mut events = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            events.push(event);
        }
        events
    }

    pub fn status(&self) -> Result<CatalogStatus> {
        let (runtime, cached_counts) = self
            .handle
            .runtime
            .lock()
            .map(|guard| (guard.clone(), guard.counts))
            .unwrap_or_default();
        let counts = match cached_counts {
            Some(counts) => counts,
            None => {
                let (total, indexed, indexing, missing, errors, favorites) =
                    self.handle.database.status_counts()?;
                let shared = self.handle.database.shared_count()?;
                let counts = StatusCounts {
                    total,
                    indexed,
                    indexing,
                    missing,
                    errors,
                    favorites,
                    shared,
                };
                if let Ok(mut current) = self.handle.runtime.lock()
                    && current.counts_generation == runtime.counts_generation
                {
                    current.counts = Some(counts);
                }
                counts
            }
        };
        Ok(CatalogStatus {
            total: counts.total,
            indexed: counts.indexed,
            indexing: counts.indexing,
            missing: counts.missing,
            errors: counts.errors,
            favorites: counts.favorites,
            shared: counts.shared,
            busy: runtime.active || runtime.pending_requests > 0,
            pending_requests: runtime.pending_requests,
            monitor_active: runtime.monitor_active,
            last_scan_started_ms: runtime.last_scan_started_ms,
            last_scan_finished_ms: runtime.last_scan_finished_ms,
            last_error: runtime.last_error,
        })
    }

    /// Useful for tests and a startup loading screen. Polls status without holding SQLite locks.
    pub fn wait_until_idle(&self, timeout: Duration) -> Result<bool> {
        let deadline = SystemTime::now() + timeout;
        loop {
            if !self.status()?.busy {
                return Ok(true);
            }
            if SystemTime::now() >= deadline {
                return Ok(false);
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn enqueue(&self, command: WorkerCommand, request: bool) -> Result<()> {
        if request && let Ok(mut runtime) = self.handle.runtime.lock() {
            runtime.pending_requests = runtime.pending_requests.saturating_add(1);
        }
        if let Err(error) = self.handle.sender.send(command) {
            if request && let Ok(mut runtime) = self.handle.runtime.lock() {
                runtime.pending_requests = runtime.pending_requests.saturating_sub(1);
            }
            bail!("The recording library worker is not available: {error}");
        }
        Ok(())
    }

    fn invalidate_status_counts(&self) {
        if let Ok(mut runtime) = self.handle.runtime.lock() {
            runtime.counts = None;
            runtime.counts_generation = runtime.counts_generation.wrapping_add(1);
        }
    }
}

impl Drop for CatalogHandle {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.scan.cancel();
        let _ = self.sender.send(WorkerCommand::Shutdown);
        if let Ok(mut worker) = self.worker.lock()
            && let Some(worker) = worker.take()
        {
            let _ = worker.join();
        }
    }
}

fn validate_filename(filename: &str) -> Result<()> {
    ensure!(!filename.trim().is_empty(), "Filename is empty");
    ensure!(
        filename == filename.trim(),
        "Filename cannot start or end with spaces"
    );
    ensure!(
        filename
            == Path::new(filename)
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or_default(),
        "Filename cannot contain a directory"
    );
    ensure!(
        !filename
            .chars()
            .any(|character| character.is_control() || "<>:\"/\\|?*".contains(character)),
        "Filename contains invalid characters"
    );
    ensure!(!filename.ends_with('.'), "Filename has an invalid ending");
    ensure!(
        filename.encode_utf16().count() <= 255,
        "Filename is too long for Windows"
    );
    let stem = filename
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    ensure!(
        !RESERVED.contains(&stem.as_str()),
        "Filename is reserved by Windows"
    );
    ensure!(
        is_video_file(Path::new(filename)),
        "Filename must have a supported video extension"
    );
    Ok(())
}

#[cfg(windows)]
fn delete_verified_file(path: &Path, expected: FileIdentity, mode: DeleteMode) -> Result<()> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        DELETE, FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
        FILE_DISPOSITION_INFO_EX, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_RENAME_INFO_0,
        FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfoEx, FileRenameInfo,
        SetFileInformationByHandle,
    };

    let share = FILE_SHARE_MODE(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0);
    let handle = open_file_handle(path, DELETE.0 | FILE_READ_ATTRIBUTES.0, share)?;
    let information = handle_information(&handle)?;
    let opened = FileIdentity::from_parts(
        information.dwVolumeSerialNumber,
        (u64::from(information.nFileIndexHigh) << 32) | u64::from(information.nFileIndexLow),
    );
    ensure!(
        opened == expected,
        "The selected recording was replaced; deletion was refused"
    );

    match mode {
        DeleteMode::Permanent => {
            let disposition = FILE_DISPOSITION_INFO_EX {
                Flags: windows::Win32::Storage::FileSystem::FILE_DISPOSITION_INFO_EX_FLAGS(
                    FILE_DISPOSITION_FLAG_DELETE.0 | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS.0,
                ),
            };
            // SAFETY: the API receives a live file handle and a correctly sized disposition
            // structure. The handle remains alive until the deletion has been requested.
            unsafe {
                SetFileInformationByHandle(
                    handle.0,
                    FileDispositionInfoEx,
                    (&disposition as *const FILE_DISPOSITION_INFO_EX).cast(),
                    std::mem::size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
                )
            }
            .context("Delete the verified recording by handle")?;
        }
        DeleteMode::RecycleBin => {
            let quarantine = path
                .parent()
                .context("Recording has no parent directory")?
                .join(format!(".noisetoggle-delete-{}.quarantine", Uuid::new_v4()));
            let destination: Vec<u16> = quarantine
                .as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect();
            let name_offset = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
            let name_bytes = (destination.len() - 1) * std::mem::size_of::<u16>();
            let buffer_len = name_offset + name_bytes;
            let element_size = std::mem::size_of::<FILE_RENAME_INFO>();
            let mut buffer = vec![FILE_RENAME_INFO::default(); buffer_len.div_ceil(element_size)];
            let buffer_ptr = buffer.as_mut_ptr().cast::<u8>();
            let header = FILE_RENAME_INFO {
                Anonymous: FILE_RENAME_INFO_0 { Flags: 0 },
                RootDirectory: HANDLE::default(),
                FileNameLength: u32::try_from(name_bytes).context("Quarantine name is too long")?,
                FileName: [0],
            };
            // SAFETY: the aligned allocation is large enough for the fixed header and UTF-16
            // destination name. Both copy ranges stay within that allocation.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    (&header as *const FILE_RENAME_INFO).cast::<u8>(),
                    buffer_ptr,
                    name_offset,
                );
                std::ptr::copy_nonoverlapping(
                    destination.as_ptr(),
                    buffer_ptr.add(name_offset).cast::<u16>(),
                    destination.len() - 1,
                );
            }
            // SAFETY: the buffer starts with FILE_RENAME_INFO and has the exact byte length passed
            // to the API. The handle is live and refers to the identity-checked file.
            unsafe {
                SetFileInformationByHandle(
                    handle.0,
                    FileRenameInfo,
                    buffer.as_ptr().cast(),
                    u32::try_from(buffer_len).context("Quarantine rename is too large")?,
                )
            }
            .context("Move the verified recording to private quarantine")?;
            drop(handle);

            let quarantined = file_stamp(&quarantine)?;
            ensure!(
                quarantined.identity == Some(expected),
                "Quarantined recording identity changed; it was left in place"
            );
            if let Err(error) = recycle_file(&quarantine) {
                if !path.exists() {
                    let _ = fs::rename(&quarantine, path);
                }
                return Err(error).with_context(|| {
                    format!(
                        "Recycle quarantined recording {}{}",
                        quarantine.display(),
                        if quarantine.exists() {
                            "; the verified file remains at this private quarantine path"
                        } else {
                            ""
                        }
                    )
                });
            }
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn delete_verified_file(_path: &Path, _expected: FileIdentity, _mode: DeleteMode) -> Result<()> {
    bail!("Verified recording deletion is only available on Windows")
}

#[cfg(windows)]
fn recycle_file(path: &Path) -> Result<()> {
    use windows::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, SHFILEOPSTRUCTW,
        SHFileOperationW,
    };
    use windows::core::PCWSTR;

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.extend([0, 0]);
    let flags = FOF_ALLOWUNDO.0 | FOF_NOCONFIRMATION.0 | FOF_NOERRORUI.0 | FOF_SILENT.0;
    let mut operation = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(wide.as_ptr()),
        fFlags: flags as u16,
        ..SHFILEOPSTRUCTW::default()
    };
    let result = unsafe { SHFileOperationW(&mut operation) };
    if result != 0 {
        bail!("Windows could not move the recording to the Recycle Bin (code {result})");
    }
    if operation.fAnyOperationsAborted.as_bool() {
        bail!("The Recycle Bin operation was cancelled");
    }
    Ok(())
}

#[cfg(not(windows))]
fn recycle_file(_path: &Path) -> Result<()> {
    bail!("Recycle Bin is only available on Windows")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[derive(Debug)]
    struct FakeProbe;

    impl MediaProbe for FakeProbe {
        fn probe_details(&self, _path: &Path, _cancel: &AtomicBool) -> Result<ProbedMedia> {
            Ok(ProbedMedia {
                info: MediaInfo {
                    duration_ms: 12_000,
                    width: 1920,
                    height: 1080,
                    display_width: 1920,
                    display_height: 1080,
                    rotation_degrees: 0,
                    sample_aspect_ratio: (1, 1),
                    fps: 60.0,
                    video_codec: "hevc".to_owned(),
                    audio_tracks: vec![
                        AudioTrack {
                            index: 0,
                            metadata_version: AUDIO_METADATA_VERSION,
                            stream_index: 1,
                            name: "Game".to_owned(),
                            codec: "aac".to_owned(),
                            channels: 2,
                            disposition: BTreeMap::from([("default".to_owned(), true)]),
                            ..AudioTrack::default()
                        },
                        AudioTrack {
                            index: 1,
                            metadata_version: AUDIO_METADATA_VERSION,
                            stream_index: 2,
                            name: "Microphone".to_owned(),
                            codec: "aac".to_owned(),
                            channels: 2,
                            ..AudioTrack::default()
                        },
                    ],
                    hdr: true,
                    color: ColorMetadata {
                        range: Some("tv".to_owned()),
                        space: Some("bt2020nc".to_owned()),
                        transfer: Some("smpte2084".to_owned()),
                        primaries: Some("bt2020".to_owned()),
                        side_data: Vec::new(),
                    },
                },
                recorded_at_ms: None,
                game: None,
            })
        }
    }

    struct MutatingProbe {
        path: Mutex<Option<PathBuf>>,
    }

    impl MediaProbe for MutatingProbe {
        fn probe_details(&self, path: &Path, cancel: &AtomicBool) -> Result<ProbedMedia> {
            if let Some(target) = self.path.lock().unwrap().take() {
                let mut file = fs::OpenOptions::new().append(true).open(target)?;
                file.write_all(b"changed during probe")?;
                file.sync_all()?;
            }
            FakeProbe.probe_details(path, cancel)
        }
    }

    struct CountingProbe {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl MediaProbe for CountingProbe {
        fn probe_details(&self, path: &Path, cancel: &AtomicBool) -> Result<ProbedMedia> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            FakeProbe.probe_details(path, cancel)
        }
    }

    struct BlockingProbe {
        started: Mutex<Option<mpsc::Sender<()>>>,
        cancelled: Mutex<Option<mpsc::Sender<()>>>,
        blocked_calls: std::sync::atomic::AtomicUsize,
    }

    impl MediaProbe for BlockingProbe {
        fn probe_details(&self, path: &Path, cancel: &AtomicBool) -> Result<ProbedMedia> {
            let should_block = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains("blocked"))
                && self.blocked_calls.fetch_add(1, Ordering::SeqCst) == 0;
            if !should_block {
                return FakeProbe.probe_details(path, cancel);
            }

            if let Some(sender) = self.started.lock().unwrap().take() {
                sender.send(()).unwrap();
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while !cancel.load(Ordering::SeqCst) {
                ensure!(Instant::now() < deadline, "blocked probe timed out");
                thread::sleep(Duration::from_millis(5));
            }
            if let Some(sender) = self.cancelled.lock().unwrap().take() {
                sender.send(()).unwrap();
            }
            bail!("Indexing was cancelled")
        }
    }

    fn options() -> CatalogOptions {
        CatalogOptions {
            ffprobe: PathBuf::from("does-not-exist.exe"),
            include_common_folders: false,
            watch: true,
            initial_scan: true,
            stability: StabilityPolicy {
                settle: Duration::from_millis(10),
                timeout: Duration::from_secs(3),
                poll_interval: Duration::from_millis(10),
                probe_attempts: 1,
            },
        }
    }

    fn open_catalog(root: &Path) -> Catalog {
        open_catalog_watching(root, true)
    }

    fn open_catalog_watching(root: &Path, watch: bool) -> Catalog {
        let mut options = options();
        options.watch = watch;
        Catalog::open_with_probe(Arc::new(FakeProbe), &root.join("library.sqlite3"), options)
            .unwrap()
    }

    fn fixture(root: &Path, name: &str) -> PathBuf {
        let path = root.join(name);
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(b"disposable fixture").unwrap();
        file.sync_all().unwrap();
        path
    }

    #[test]
    fn cancel_scan_stops_probe_and_preserves_queued_work_and_future_rescans() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let first = fixture(&media, "Ready clip.mp4");
        let (started_tx, started_rx) = mpsc::channel();
        let (cancelled_tx, cancelled_rx) = mpsc::channel();
        let probe = Arc::new(BlockingProbe {
            started: Mutex::new(Some(started_tx)),
            cancelled: Mutex::new(Some(cancelled_tx)),
            blocked_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut catalog_options = options();
        catalog_options.initial_scan = false;
        let catalog =
            Catalog::open_with_probe(probe, &root.path().join("library.sqlite3"), catalog_options)
                .unwrap();
        assert!(!catalog.cancel_scan());
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert!(catalog.recording_by_path(&first).unwrap().is_some());

        let blocked = fixture(&media, "blocked probe.mp4");
        catalog.rescan().unwrap();
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("blocked probe did not start");
        catalog.refresh(&blocked).unwrap();
        assert!(catalog.cancel_scan());
        cancelled_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert!(catalog.recording_by_path(&first).unwrap().is_some());
        assert!(catalog.recording_by_path(&blocked).unwrap().is_some());
        assert_eq!(catalog.page(LibraryQuery::default()).unwrap().total, 2);
        assert!(!catalog.cancel_scan());

        let watched = fixture(&media, "watcher after cancel.mp4");
        let deadline = SystemTime::now() + Duration::from_secs(5);
        loop {
            if catalog.recording_by_path(&watched).unwrap().is_some() {
                break;
            }
            assert!(
                SystemTime::now() < deadline,
                "watcher did not resume after scan cancellation"
            );
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(catalog.page(LibraryQuery::default()).unwrap().total, 3);

        let rescanned = fixture(&media, "after cancel.mp4");
        catalog.rescan().unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert!(catalog.recording_by_path(&rescanned).unwrap().is_some());
        assert_eq!(catalog.page(LibraryQuery::default()).unwrap().total, 4);
    }

    #[test]
    fn cancel_folder_scan_keeps_ready_rows_and_allows_a_complete_rescan() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let ready = fixture(&media, "A ready clip.mp4");
        let blocked = fixture(&media, "Z blocked clip.mp4");
        let (started_tx, started_rx) = mpsc::channel();
        let (cancelled_tx, cancelled_rx) = mpsc::channel();
        let probe = Arc::new(BlockingProbe {
            started: Mutex::new(Some(started_tx)),
            cancelled: Mutex::new(Some(cancelled_tx)),
            blocked_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut catalog_options = options();
        catalog_options.initial_scan = false;
        catalog_options.watch = false;
        let catalog =
            Catalog::open_with_probe(probe, &root.path().join("library.sqlite3"), catalog_options)
                .unwrap();
        catalog.add_folder(&media).unwrap();
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("folder scan probe did not start");
        assert!(catalog.recording_by_path(&ready).unwrap().is_some());
        assert!(catalog.cancel_scan());
        cancelled_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert!(catalog.recording_by_path(&ready).unwrap().is_some());
        assert!(catalog.recording_by_path(&blocked).unwrap().is_none());
        assert_eq!(catalog.page(LibraryQuery::default()).unwrap().total, 1);

        catalog.rescan().unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert!(catalog.recording_by_path(&blocked).unwrap().is_some());
        assert_eq!(catalog.page(LibraryQuery::default()).unwrap().total, 2);
    }

    #[test]
    fn initial_audio_mix_uses_one_stream_and_avoids_a_labeled_duplicate_mix() {
        let make_settings = |titles: &[&str]| {
            initial_audio_track_settings(
                titles
                    .iter()
                    .enumerate()
                    .map(|(index, title)| (index as u32, (*title).to_owned())),
            )
        };
        let tracks = make_settings(&["SoundHandler", " soundhandler ", "Commentary"]);
        assert_eq!(tracks[0].name, "Audio 1");
        assert_eq!(tracks[1].name, "Audio 2");
        assert_eq!(tracks[2].name, "Commentary");
        assert_eq!(
            tracks.iter().map(|track| track.enabled).collect::<Vec<_>>(),
            [true, false, false]
        );

        let tracks = make_settings(&["Game", "Master Mix", "Microphone"]);
        assert_eq!(
            tracks.iter().map(|track| track.enabled).collect::<Vec<_>>(),
            [false, true, false]
        );
        let not_a_verified_complete_mix = make_settings(&["Master", "Game", "Game Audio"]);
        assert_eq!(
            not_a_verified_complete_mix
                .iter()
                .map(|track| track.enabled)
                .collect::<Vec<_>>(),
            [true, false, false]
        );
    }

    #[test]
    fn initial_audio_mix_prefers_a_unique_default_and_keeps_labels_unique() {
        let tracks = vec![
            AudioTrack {
                index: 0,
                name: "Game".to_owned(),
                ..AudioTrack::default()
            },
            AudioTrack {
                index: 1,
                name: "Game".to_owned(),
                disposition: BTreeMap::from([("default".to_owned(), true)]),
                ..AudioTrack::default()
            },
            AudioTrack {
                index: 2,
                name: "Game".to_owned(),
                ..AudioTrack::default()
            },
        ];

        let settings = initial_audio_track_settings_from_sources(&tracks);

        assert_eq!(
            settings
                .iter()
                .map(|track| track.enabled)
                .collect::<Vec<_>>(),
            [false, true, false]
        );
        assert_eq!(
            settings
                .iter()
                .map(|track| track.name.as_str())
                .collect::<Vec<_>>(),
            ["Game", "Game (Audio 2)", "Game (Audio 3)"]
        );

        let ambiguous = vec![
            AudioTrack {
                index: 0,
                disposition: BTreeMap::from([("default".to_owned(), true)]),
                ..AudioTrack::default()
            },
            AudioTrack {
                index: 1,
                disposition: BTreeMap::from([("default".to_owned(), true)]),
                ..AudioTrack::default()
            },
        ];
        assert_eq!(
            initial_audio_track_settings_from_sources(&ambiguous)
                .iter()
                .map(|track| track.enabled)
                .collect::<Vec<_>>(),
            [true, false]
        );
    }

    #[test]
    fn ffprobe_json_keeps_relative_audio_indexes_and_colour_metadata() {
        let json = br#"{
          "streams": [
            {"index": 0, "codec_type": "video", "codec_name": "hevc",
             "width": 3840, "height": 2160, "avg_frame_rate": "30000/1001",
             "color_range": "tv", "color_space": "bt2020nc",
             "color_transfer": "smpte2084", "color_primaries": "bt2020",
             "side_data_list": [{"side_data_type": "Mastering display metadata"}]},
            {"index": 3, "codec_type": "audio", "codec_name": "aac",
             "channels": 2, "channel_layout": "stereo", "sample_rate": "48000",
             "start_time": "-0.021000", "duration": "12.345000",
             "disposition": {"default": 1, "comment": 0},
             "tags": {"name": "All Audio", "title": "Ignored Title",
                      "handler_name": "SoundHandler", "language": "eng"}},
            {"index": 5, "codec_type": "audio", "codec_name": "opus",
             "channels": 1, "channel_layout": "mono", "sample_rate": "48000",
             "disposition": {"default": 0, "comment": 0},
             "tags": {"name": "Discord", "handler_name": "SoundHandler",
                      "language": "eng"}},
            {"index": 7, "codec_type": "audio", "codec_name": "aac",
             "tags": {"name": "Microphone", "handler_name": "SoundHandler"}}
          ],
          "format": {"duration": "12.345", "bit_rate": "10000000",
                     "tags": {"creation_time": "2026-11-28T10:00:00Z", "game": "Halo"}}
        }"#;
        let media = parse_probe_details(json).unwrap();
        let info = media.info;
        assert_eq!(info.duration_ms, 12_345);
        assert_eq!((info.width, info.height), (3840, 2160));
        assert!((info.fps - 29.970_029_97).abs() < 0.000_1);
        assert_eq!(info.audio_tracks[0].index, 0);
        assert_eq!(info.audio_tracks[1].index, 1);
        assert_eq!(info.audio_tracks[0].stream_index, 3);
        assert_eq!(info.audio_tracks[0].name, "All Audio");
        assert_eq!(info.audio_tracks[1].name, "Discord");
        assert_eq!(info.audio_tracks[2].name, "Microphone");
        assert_eq!(
            info.audio_tracks[0].metadata_version,
            AUDIO_METADATA_VERSION
        );
        assert_eq!(info.audio_tracks[0].channels, 2);
        assert_eq!(
            info.audio_tracks[0].channel_layout.as_deref(),
            Some("stereo")
        );
        assert_eq!(info.audio_tracks[0].sample_rate, Some(48_000));
        assert_eq!(info.audio_tracks[0].language.as_deref(), Some("eng"));
        assert_eq!(info.audio_tracks[0].duration_ms, Some(12_345));
        assert_eq!(info.audio_tracks[0].start_time_ms, Some(-21));
        assert!(info.audio_tracks[0].is_default());
        assert!(!info.audio_tracks[1].is_default());
        assert_eq!(
            initial_audio_track_settings_from_sources(&info.audio_tracks)
                .iter()
                .map(|track| track.enabled)
                .collect::<Vec<_>>(),
            [true, false, false]
        );
        assert!(info.hdr);
        assert_eq!(info.color.transfer.as_deref(), Some("smpte2084"));
        assert_eq!(info.color.side_data.len(), 1);
        assert_eq!(media.recorded_at_ms, Some(1_795_860_000_000));
        assert_eq!(media.game.as_deref(), Some("Halo"));
    }

    /// Real FFprobe output from a Medal WARDOGS recording: HEVC 2560x1440 with five AAC
    /// 48 kHz stereo streams whose role names live in the MP4 `name` tag.
    const REAL_WARDOGS_PROBE: &str =
        include_str!("../tests/fixtures/wardogs-five-audio.ffprobe.json");

    #[test]
    fn real_wardogs_probe_names_tracks_and_selects_only_the_combined_mix() {
        let media = parse_probe_details(REAL_WARDOGS_PROBE.as_bytes()).unwrap();
        let tracks = &media.info.audio_tracks;
        assert_eq!(
            tracks
                .iter()
                .map(|track| track.name.as_str())
                .collect::<Vec<_>>(),
            [
                "All Audio",
                "WardogsClient-Win64-Shipping",
                "Discord",
                "Elgato.WaveLink",
                "Microphone",
            ]
        );
        assert_eq!(tracks.iter().filter(|track| track.is_default()).count(), 1);
        assert!(tracks[0].is_default());
        assert!(
            tracks
                .iter()
                .all(|track| track.channels == 2 && track.sample_rate == Some(48_000))
        );
        assert_eq!(
            tracks.iter().map(|track| track.index).collect::<Vec<_>>(),
            [0, 1, 2, 3, 4]
        );

        let settings = initial_audio_track_settings_from_sources(tracks);
        assert_eq!(
            settings
                .iter()
                .map(|track| (track.name.as_str(), track.enabled))
                .collect::<Vec<_>>(),
            [
                ("All Audio", true),
                ("WardogsClient-Win64-Shipping", false),
                ("Discord", false),
                ("Elgato.WaveLink", false),
                ("Microphone", false),
            ]
        );
    }

    #[test]
    fn combined_mix_wins_on_its_label_alone_even_without_a_default_disposition() {
        let mut media = parse_probe_details(REAL_WARDOGS_PROBE.as_bytes()).unwrap();
        for track in &mut media.info.audio_tracks {
            track.disposition.clear();
        }
        assert!(
            media
                .info
                .audio_tracks
                .iter()
                .all(|track| !track.is_default())
        );

        let settings = initial_audio_track_settings_from_sources(&media.info.audio_tracks);
        let enabled: Vec<_> = settings.iter().filter(|track| track.enabled).collect();
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].name, "All Audio");
    }

    #[test]
    fn generic_handler_names_do_not_shadow_a_real_title() {
        let json = br#"{
          "streams": [
            {"index": 0, "codec_type": "video", "codec_name": "h264",
             "width": 1280, "height": 720, "avg_frame_rate": "30/1"},
            {"index": 1, "codec_type": "audio", "codec_name": "aac",
             "tags": {"name": "SoundHandler", "title": "Discord",
                      "handler_name": "SoundHandler"}},
            {"index": 2, "codec_type": "audio", "codec_name": "aac",
             "tags": {"handler_name": "SoundHandler"}},
            {"index": 3, "codec_type": "audio", "codec_name": "aac",
             "tags": {"title": "Elgato.WaveLink"}}
          ],
          "format": {"duration": "10.0"}
        }"#;
        let info = parse_probe_details(json).unwrap().info;
        assert_eq!(
            info.audio_tracks
                .iter()
                .map(|track| track.name.as_str())
                .collect::<Vec<_>>(),
            ["Discord", "Audio 2", "Elgato.WaveLink"]
        );
    }

    #[test]
    fn ordinary_layouts_keep_exactly_one_default_without_a_combined_label() {
        let one = vec![AudioTrack {
            index: 0,
            name: "Audio 1".to_owned(),
            ..AudioTrack::default()
        }];
        assert_eq!(
            initial_audio_track_settings_from_sources(&one)
                .iter()
                .map(|track| track.enabled)
                .collect::<Vec<_>>(),
            [true]
        );

        let two_unnamed = vec![
            AudioTrack {
                index: 0,
                name: "Audio 1".to_owned(),
                ..AudioTrack::default()
            },
            AudioTrack {
                index: 1,
                name: "Audio 2".to_owned(),
                ..AudioTrack::default()
            },
        ];
        assert_eq!(
            initial_audio_track_settings_from_sources(&two_unnamed)
                .iter()
                .map(|track| track.enabled)
                .collect::<Vec<_>>(),
            [true, false]
        );

        let differently_named = vec![
            AudioTrack {
                index: 0,
                name: "Commentary".to_owned(),
                ..AudioTrack::default()
            },
            AudioTrack {
                index: 1,
                name: "Everything".to_owned(),
                ..AudioTrack::default()
            },
        ];
        assert_eq!(
            initial_audio_track_settings_from_sources(&differently_named)
                .iter()
                .map(|track| track.enabled)
                .collect::<Vec<_>>(),
            [true, false]
        );

        assert!(initial_audio_track_settings_from_sources(&[]).is_empty());
    }

    #[test]
    fn production_stem_names_count_beside_a_labelled_mix() {
        // Two uniquely named production stems beside a labelled mix identify the mix even
        // though neither stem uses a generic label such as "Game" or "Microphone".
        let tracks = vec![
            AudioTrackSettings {
                track_id: 0,
                name: "All Audio".to_owned(),
                ..Default::default()
            },
            AudioTrackSettings {
                track_id: 1,
                name: "WardogsClient-Win64-Shipping".to_owned(),
                ..Default::default()
            },
            AudioTrackSettings {
                track_id: 2,
                name: "Elgato.WaveLink".to_owned(),
                ..Default::default()
            },
        ];
        assert_eq!(complete_mix_track(&tracks), Some(0));

        // A lone combined label is left to the normal default/first-source fallback.
        let lone = vec![AudioTrackSettings {
            track_id: 0,
            name: "All Audio".to_owned(),
            ..Default::default()
        }];
        assert_eq!(complete_mix_track(&lone), None);

        // Production stems are not in any vocabulary. The combined stream must still be
        // the sole default even when it is not the first stream and no disposition is set.
        let selected = initial_audio_track_settings_with_defaults([
            (0, "WardogsClient-Win64-Shipping".to_owned(), false),
            (1, "All Audio".to_owned(), false),
            (2, "Elgato.WaveLink".to_owned(), false),
        ]);
        assert_eq!(
            selected
                .iter()
                .map(|track| (track.name.as_str(), track.enabled))
                .collect::<Vec<_>>(),
            [
                ("WardogsClient-Win64-Shipping", false),
                ("All Audio", true),
                ("Elgato.WaveLink", false),
            ]
        );
    }

    #[test]
    fn old_audio_track_json_without_extended_metadata_remains_readable() {
        let track: AudioTrack =
            serde_json::from_str(r#"{"index":2,"name":"Audio 3","codec":"aac"}"#).unwrap();

        assert_eq!(track.index, 2);
        assert_eq!(track.name, "Audio 3");
        assert_eq!(track.channels, 0);
        assert_eq!(track.metadata_version, 0);
        assert!(track.disposition.is_empty());
        assert!(!track.is_default());
    }

    #[test]
    fn ffprobe_display_geometry_keeps_coded_dimensions_and_applies_rotation_and_sar() {
        let json = br#"{
          "streams": [{
            "index": 0,
            "codec_type": "video",
            "codec_name": "h264",
            "width": 720,
            "height": 480,
            "sample_aspect_ratio": "8:9",
            "display_aspect_ratio": "4:3",
            "avg_frame_rate": "30/1",
            "side_data_list": [{
              "side_data_type": "Display Matrix",
              "rotation": 90
            }]
          }],
          "format": {"duration": "1.000"}
        }"#;

        let info = parse_probe_details(json).unwrap().info;

        assert_eq!((info.width, info.height), (720, 480));
        assert_eq!((info.display_width, info.display_height), (480, 640));
        assert_eq!(info.rotation_degrees, 90);
        assert_eq!(info.sample_aspect_ratio, (8, 9));
    }

    #[test]
    fn stored_sound_handler_names_force_a_reprobe() {
        let track = |index: u32, name: &str| AudioTrack {
            index,
            metadata_version: AUDIO_METADATA_VERSION,
            name: name.to_owned(),
            ..Default::default()
        };
        let current = [track(0, "All Audio"), track(1, "Discord")];
        assert!(!audio_tracks_need_reprobe(&current));
        let stale = [track(0, "SoundHandler"), track(1, "SoundHandler")];
        assert!(audio_tracks_need_reprobe(&stale));
        let unnamed = [track(0, "Audio 1"), track(1, "Audio 2")];
        assert!(!audio_tracks_need_reprobe(&unnamed));
    }

    #[test]
    fn refresh_audio_tracks_replaces_legacy_names_and_keeps_user_fields() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let path = fixture(&media, "stale labels.mp4");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut catalog_options = options();
        catalog_options.initial_scan = false;
        catalog_options.watch = false;
        let database = root.path().join("library.sqlite3");
        let catalog = Catalog::open_with_probe(
            Arc::new(CountingProbe {
                calls: Arc::clone(&calls),
            }),
            &database,
            catalog_options,
        )
        .unwrap();
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let recording = catalog.recording_by_path(&path).unwrap().unwrap();
        catalog.set_favorite(&recording.id, true).unwrap();
        drop(catalog);

        // What an older build stored: two streams, generic labels, no extended
        // metadata. Re-open while it is still stale, then refresh on demand.
        let connection = Connection::open(&database).unwrap();
        connection
            .execute(
                "UPDATE recordings SET audio_tracks_json = ?1 WHERE path = ?2",
                params![
                    r#"[{"index":0,"name":"Audio 1","codec":"aac"},{"index":1,"name":"Audio 2","codec":"aac"}]"#,
                    path_key(&path)
                ],
            )
            .unwrap();
        drop(connection);
        let catalog = Catalog::open_with_probe(
            Arc::new(FakeProbe),
            &database,
            CatalogOptions {
                initial_scan: false,
                watch: false,
                ..options()
            },
        )
        .unwrap();
        // Reopening also starts the background legacy-row migration, which may
        // already have repaired the row on a fast machine, so the stale state
        // is not asserted here. The on-demand refresh must produce the same
        // healed names either way.
        let tracks = catalog.refresh_audio_tracks(&path).unwrap().unwrap();
        assert_eq!(
            tracks
                .iter()
                .map(|track| track.name.as_str())
                .collect::<Vec<_>>(),
            ["Game", "Microphone"]
        );
        assert!(
            tracks
                .iter()
                .all(|track| track.metadata_version == AUDIO_METADATA_VERSION)
        );
        assert!(
            catalog
                .refresh_audio_tracks(&root.path().join("unknown.mp4"))
                .unwrap()
                .is_none()
        );

        let refreshed = catalog.recording_by_path(&path).unwrap().unwrap();
        assert_eq!(refreshed.audio_tracks, tracks);
        assert!(refreshed.favorite);
        assert!(!audio_tracks_need_reprobe(&refreshed.audio_tracks));
    }

    #[test]
    fn a_repaired_row_is_not_probed_again_but_a_changed_file_is() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let path = fixture(&media, "wardogs.mp4");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut catalog_options = options();
        catalog_options.initial_scan = false;
        catalog_options.watch = false;
        let database = root.path().join("library.sqlite3");
        let catalog = Catalog::open_with_probe(
            Arc::new(CountingProbe {
                calls: Arc::clone(&calls),
            }),
            &database,
            catalog_options.clone(),
        )
        .unwrap();
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Pretend this row came from an older build (generic labels, no
        // extended metadata), then repair it exactly as the editor does.
        let connection = Connection::open(&database).unwrap();
        connection
            .execute(
                "UPDATE recordings SET audio_tracks_json = ?1 WHERE path = ?2",
                params![
                    r#"[{"index":0,"name":"Audio 1","codec":"aac"},{"index":1,"name":"Audio 2","codec":"aac"}]"#,
                    path_key(&path)
                ],
            )
            .unwrap();
        drop(connection);

        let catalog = Catalog::open_with_probe(
            Arc::new(CountingProbe {
                calls: Arc::clone(&calls),
            }),
            &database,
            catalog_options.clone(),
        )
        .unwrap();
        // Reopening triggers the startup migration for that legacy row.
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let migrated_calls = calls.load(Ordering::SeqCst);
        let repaired = catalog.recording_by_path(&path).unwrap().unwrap();
        assert!(!audio_tracks_need_reprobe(&repaired.audio_tracks));
        assert!(!audio_metadata_file_changed(
            &repaired.path,
            repaired.file_size,
            repaired.modified_ns
        ));
        drop(catalog);

        // The next open must not probe the unchanged, already repaired row.
        let catalog = Catalog::open_with_probe(
            Arc::new(CountingProbe {
                calls: Arc::clone(&calls),
            }),
            &database,
            catalog_options.clone(),
        )
        .unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), migrated_calls);

        // Replacing the file's contents changes its size, so the identity
        // check asks for a re-probe even though the row already carries the
        // extended metadata.
        let before = catalog.recording_by_path(&path).unwrap().unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"a different recording").unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert!(audio_metadata_file_changed(
            &before.path,
            before.file_size,
            before.modified_ns
        ));

        // The indexer re-reads the changed file and stores its new identity,
        // after which the recording is current again.
        catalog.refresh(&path).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), migrated_calls + 1);
        let after = catalog.recording_by_path(&path).unwrap().unwrap();
        assert!(!audio_metadata_file_changed(
            &after.path,
            after.file_size,
            after.modified_ns
        ));
        // A missing file is not treated as changed; the open path keeps the
        // stored names instead of starting a probe that cannot succeed.
        assert!(!audio_metadata_file_changed(
            &media.join("missing.mp4"),
            after.file_size,
            after.modified_ns
        ));
    }

    #[test]
    fn startup_reprobes_only_legacy_multiaudio_rows_and_preserves_user_fields() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let first = fixture(&media, "legacy five tracks.mp4");
        fixture(&media, "single track.mp4");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let probe = Arc::new(CountingProbe {
            calls: Arc::clone(&calls),
        });
        let mut catalog_options = options();
        catalog_options.initial_scan = false;
        catalog_options.watch = false;
        let database = root.path().join("library.sqlite3");
        let catalog =
            Catalog::open_with_probe(probe.clone(), &database, catalog_options.clone()).unwrap();
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let recording = catalog.recording_by_path(&first).unwrap().unwrap();
        catalog.set_favorite(&recording.id, true).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        drop(catalog);

        let connection = Connection::open(&database).unwrap();
        connection
            .execute(
                "UPDATE recordings SET audio_tracks_json = ?1 WHERE path = ?2",
                params![
                    r#"[{"index":0,"name":"Audio 1","codec":"aac"},{"index":1,"name":"Audio 2","codec":"aac"},{"index":2,"name":"Audio 3","codec":"aac"},{"index":3,"name":"Audio 4","codec":"aac"},{"index":4,"name":"Audio 5","codec":"aac"}]"#,
                    path_key(&first)
                ],
            )
            .unwrap();
        drop(connection);

        let catalog = Catalog::open_with_probe(probe, &database, catalog_options).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let migrated = catalog.recording_by_path(&first).unwrap().unwrap();
        assert!(migrated.favorite);
        assert_eq!(migrated.audio_tracks.len(), 2);
        assert!(
            migrated
                .audio_tracks
                .iter()
                .all(|track| track.metadata_version == AUDIO_METADATA_VERSION)
        );
        assert!(migrated.audio_tracks[0].is_default());

        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let unchanged_calls = calls.load(Ordering::SeqCst);
        drop(catalog);
        let catalog = Catalog::open(
            &database,
            CatalogOptions {
                ffprobe: PathBuf::from("does-not-exist.exe"),
                include_common_folders: false,
                watch: false,
                initial_scan: false,
                ..options()
            },
        );
        assert!(catalog.is_ok());
        assert!(
            catalog
                .unwrap()
                .wait_until_idle(Duration::from_secs(1))
                .unwrap()
        );
        assert_eq!(calls.load(Ordering::SeqCst), unchanged_calls);
    }

    #[test]
    fn catalog_indexes_pages_corrects_favorites_and_persists() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        fixture(&media, "Halo 2026.11.28 - 12.00.00.00.DVR.mp4");
        fixture(&media, "Portal 2 2026.11.27 - 11.00.00.00.mp4");
        fixture(&media, "notes.txt");

        let catalog = open_catalog(root.path());
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let page = catalog.page(LibraryQuery::default()).unwrap();
        assert_eq!(page.total, 2);
        assert!(page.items.iter().all(|item| item.width == 1920 && item.hdr));
        assert_eq!(
            catalog
                .page(LibraryQuery::default().page(0, 2_000))
                .unwrap()
                .limit,
            2_000
        );
        assert!(
            page.items
                .iter()
                .any(|item| item.game.as_deref() == Some("Portal 2"))
        );
        let halo = catalog
            .page(LibraryQuery::default().search("Halo"))
            .unwrap()
            .items
            .into_iter()
            .next()
            .unwrap();
        catalog.set_favorite(&halo.id, true).unwrap();
        catalog
            .set_correction(
                &halo.id,
                Some(&RecordingCorrection {
                    game: Some("Halo Infinite".to_owned()),
                    title: Some("Ranked Arena".to_owned()),
                    recorded_at_ms: Some(1_700_000_000_000),
                }),
            )
            .unwrap();
        catalog
            .set_upload_state(
                &halo.id,
                UploadStatus::Completed,
                Some("https://example.test/v/1"),
            )
            .unwrap();

        let filtered = catalog
            .page(
                LibraryQuery::default()
                    .search("Halo Infinite")
                    .favorites_only()
                    .shared_only(),
            )
            .unwrap();
        assert_eq!(filtered.total, 1);
        assert_eq!(filtered.items[0].title, "Ranked Arena");
        assert_eq!(catalog.status().unwrap().shared, 1);
        drop(catalog);

        let reopened = open_catalog(root.path());
        let persisted = reopened
            .page(LibraryQuery::default().favorites_only())
            .unwrap();
        assert_eq!(persisted.total, 1);
        assert_eq!(persisted.items[0].game.as_deref(), Some("Halo Infinite"));
        assert_eq!(
            persisted.items[0].share_url.as_deref(),
            Some("https://example.test/v/1")
        );
    }

    #[test]
    fn watcher_indexes_new_files_and_external_rename_preserves_record() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let catalog = open_catalog(root.path());
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());

        let original = fixture(&media, "A 2026.11.28 - 10.00.00.mp4");
        let deadline = SystemTime::now() + Duration::from_secs(5);
        loop {
            if catalog.page(LibraryQuery::default()).unwrap().total == 1 {
                break;
            }
            assert!(
                SystemTime::now() < deadline,
                "watcher did not index the new fixture"
            );
            thread::sleep(Duration::from_millis(30));
        }
        let recorded = catalog.recording_by_path(&original).unwrap().unwrap();
        catalog.set_favorite(&recorded.id, true).unwrap();
        let renamed = media.join("B 2026.11.28 - 10.00.00.mp4");
        fs::rename(&original, &renamed).unwrap();
        let deadline = SystemTime::now() + Duration::from_secs(5);
        loop {
            if catalog.recording_by_path(&renamed).unwrap().is_some() {
                break;
            }
            assert!(
                SystemTime::now() < deadline,
                "watcher did not record the rename"
            );
            thread::sleep(Duration::from_millis(30));
        }
        let moved = catalog.recording_by_path(&renamed).unwrap().unwrap();
        assert_eq!(moved.id, recorded.id);
        assert!(moved.favorite);
    }

    #[test]
    fn rename_and_deletion_require_valid_targets_and_confirmation() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let original = fixture(&media, "Game 2026.11.28 - 10.00.00.mp4");
        let catalog = open_catalog(root.path());
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let recording = catalog.recording_by_path(&original).unwrap().unwrap();
        let renamed = catalog
            .rename_recording(&recording.id, "Renamed clip.mp4")
            .unwrap();
        assert!(renamed.path.exists());
        assert!(!original.exists());

        assert!(
            catalog
                .delete_recording(
                    &recording.id,
                    DeleteOptions {
                        confirmed: false,
                        mode: DeleteMode::Permanent,
                        delete_companion_audio: false,
                    },
                )
                .is_err()
        );
        assert!(renamed.path.exists());
        catalog
            .delete_recording(
                &recording.id,
                DeleteOptions {
                    confirmed: true,
                    mode: DeleteMode::Permanent,
                    delete_companion_audio: false,
                },
            )
            .unwrap();
        assert!(!renamed.path.exists());
        assert!(catalog.recording(&recording.id).unwrap().is_none());
    }

    #[test]
    fn stability_wait_rejects_a_file_that_keeps_changing() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("growing.mp4");
        fs::write(&path, b"a").unwrap();
        let writer_path = path.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let writer = thread::spawn(move || {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(writer_path)
                .unwrap();
            file.write_all(b"first").unwrap();
            file.flush().unwrap();
            started_tx.send(()).unwrap();
            for _ in 0..12 {
                file.write_all(b"more").unwrap();
                file.flush().unwrap();
                thread::sleep(Duration::from_millis(15));
            }
        });
        started_rx.recv().unwrap();
        let policy = StabilityPolicy {
            settle: Duration::from_millis(50),
            timeout: Duration::from_millis(80),
            poll_interval: Duration::from_millis(5),
            probe_attempts: 1,
        };
        assert!(wait_for_stable_file(&path, &policy, &AtomicBool::new(false)).is_err());
        writer.join().unwrap();
    }

    #[test]
    fn manual_import_copies_into_the_library_without_overwriting() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        let imports = root.path().join("imports");
        fs::create_dir(&media).unwrap();
        fs::create_dir(&imports).unwrap();
        let source = fixture(&imports, "Manual clip.mp4");
        let catalog = open_catalog(root.path());
        let folder = catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());

        let first = catalog.import_recording(&source, folder.id).unwrap();
        let second = catalog.import_recording(&source, folder.id).unwrap();
        assert!(source.exists());
        assert!(first.exists());
        assert!(second.exists());
        assert_ne!(first, second);
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert_eq!(catalog.page(LibraryQuery::default()).unwrap().total, 2);
    }

    #[test]
    fn filenames_are_validated_before_touching_the_source() {
        assert!(validate_filename("Game clip.mp4").is_ok());
        assert!(validate_filename("../Game clip.mp4").is_err());
        assert!(validate_filename("CON.mp4").is_err());
        assert!(validate_filename("Game clip.exe").is_err());
        assert!(validate_filename("bad\nclip.mp4").is_err());
        assert!(date_from_filename("Halo 2026.11.28 - 12.00.00.00.DVR.mp4").is_some());
    }

    #[test]
    fn confirmed_delete_refuses_a_replacement_at_the_stale_path() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let original = fixture(&media, "Selected 2026.11.28 - 10.00.00.mp4");
        let catalog = open_catalog_watching(root.path(), false);
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let recording = catalog.recording_by_path(&original).unwrap().unwrap();

        let selected = media.join("selected-original.mp4");
        fs::rename(&original, &selected).unwrap();
        fs::write(&original, b"unrelated replacement").unwrap();
        let error = catalog
            .delete_recording(&recording.id, DeleteOptions::recycle_bin_confirmed())
            .unwrap_err();
        assert!(format!("{error:#}").contains("replaced"));
        assert!(selected.exists());
        assert_eq!(fs::read(&original).unwrap(), b"unrelated replacement");
        assert!(catalog.recording(&recording.id).unwrap().is_some());
    }

    #[test]
    fn refresh_and_delete_reject_lexical_escapes_from_a_watched_root() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        let outside = root.path().join("outside");
        fs::create_dir(&media).unwrap();
        fs::create_dir(&outside).unwrap();
        let outside_file = fixture(&outside, "outside.mp4");
        let escaped = media.join("..").join("outside").join("outside.mp4");
        let catalog = open_catalog_watching(root.path(), false);
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());

        assert!(catalog.refresh(&escaped).is_err());
        let id = catalog
            .handle
            .database
            .set_error(&escaped, None, "deletion regression fixture")
            .unwrap()
            .unwrap();
        let identity = file_stamp(&outside_file).unwrap().identity.unwrap();
        let connection = catalog.handle.database.connection().unwrap();
        connection
            .execute(
                "UPDATE recordings SET status = 'indexed', file_identity = ?2 WHERE id = ?1",
                params![id, identity.to_db()],
            )
            .unwrap();
        assert!(
            catalog
                .delete_recording(
                    &id,
                    DeleteOptions {
                        confirmed: true,
                        mode: DeleteMode::Permanent,
                        delete_companion_audio: false,
                    },
                )
                .is_err()
        );
        assert!(outside_file.exists());
    }

    #[test]
    fn replacement_at_the_same_path_does_not_inherit_the_old_recording_identity() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let path = fixture(&media, "Replaceable 2026.11.28 - 10.00.00.mp4");
        let catalog = open_catalog_watching(root.path(), false);
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let original = catalog.recording_by_path(&path).unwrap().unwrap();
        catalog.set_favorite(&original.id, true).unwrap();
        catalog
            .set_correction(
                &original.id,
                Some(&RecordingCorrection {
                    title: Some("Selected title".to_owned()),
                    ..RecordingCorrection::default()
                }),
            )
            .unwrap();

        fs::rename(&path, media.join("archive.mp4")).unwrap();
        fs::write(&path, b"different recording contents").unwrap();
        catalog.refresh(&path).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let replacement = catalog.recording_by_path(&path).unwrap().unwrap();
        assert_ne!(replacement.id, original.id);
        assert!(!replacement.favorite);
        assert_ne!(replacement.title, "Selected title");
    }

    #[test]
    fn directory_rename_preserves_descendant_recording_identity() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        let old = media.join("old");
        fs::create_dir_all(&old).unwrap();
        let original = fixture(&old, "Clip 2026.11.28 - 10.00.00.mp4");
        let catalog = open_catalog(root.path());
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let recording = catalog.recording_by_path(&original).unwrap().unwrap();
        catalog.set_favorite(&recording.id, true).unwrap();

        let new = media.join("new");
        fs::rename(&old, &new).unwrap();
        let moved_path = new.join(original.file_name().unwrap());
        let deadline = SystemTime::now() + Duration::from_secs(5);
        loop {
            if let Some(moved) = catalog.recording_by_path(&moved_path).unwrap() {
                assert_eq!(moved.id, recording.id);
                assert!(moved.favorite);
                break;
            }
            assert!(
                SystemTime::now() < deadline,
                "watcher did not update descendants after a directory rename"
            );
            thread::sleep(Duration::from_millis(30));
        }
    }

    #[test]
    fn a_change_during_probe_is_reobserved_before_the_catalog_stamp_is_saved() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let path = fixture(&media, "Changing 2026.11.28 - 10.00.00.mp4");
        let mut options = options();
        options.watch = false;
        options.stability.probe_attempts = 2;
        let catalog = Catalog::open_with_probe(
            Arc::new(MutatingProbe {
                path: Mutex::new(Some(path.clone())),
            }),
            &root.path().join("library.sqlite3"),
            options,
        )
        .unwrap();
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let recording = catalog.recording_by_path(&path).unwrap().unwrap();
        assert_eq!(recording.status, IndexStatus::Indexed);
        assert_eq!(recording.file_size, fs::metadata(&path).unwrap().len());
    }

    #[test]
    fn unchanged_rescan_skips_ffprobe() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        fixture(&media, "Unchanged 2026.11.28 - 10.00.00.mp4");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut options = options();
        options.watch = false;
        let catalog = Catalog::open_with_probe(
            Arc::new(CountingProbe {
                calls: Arc::clone(&calls),
            }),
            &root.path().join("library.sqlite3"),
            options,
        )
        .unwrap();
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        catalog.rescan().unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn removing_a_folder_hides_only_its_exclusive_recordings() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        let sub = media.join("sub");
        let imports = root.path().join("imports");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir(&imports).unwrap();
        let exclusive = fixture(&media, "Exclusive 2026.11.28 - 10.00.00.mp4");
        let shared = fixture(&sub, "Shared 2026.11.28 - 10.00.00.mp4");
        let source = fixture(&imports, "Imported 2026.11.28 - 10.00.00.mp4");

        let catalog = open_catalog_watching(root.path(), false);
        let media_folder = catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let sub_folder = catalog.add_folder(&sub).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let imported = catalog.import_recording(&source, media_folder.id).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert_eq!(catalog.page(LibraryQuery::default()).unwrap().total, 3);
        assert!(
            catalog
                .recording_by_path(&imported)
                .unwrap()
                .unwrap()
                .manual
        );

        catalog.remove_folder(media_folder.id).unwrap();
        let page = catalog.page(LibraryQuery::default()).unwrap();
        assert_eq!(page.total, 2, "only the exclusive recording is hidden");
        assert!(
            catalog.recording_by_path(&exclusive).unwrap().is_some(),
            "the row is kept for a later re-add"
        );
        let hidden = catalog.recording_by_path(&exclusive).unwrap().unwrap();
        assert!(hidden.folder_id.is_none());
        assert!(!hidden.is_visible());
        assert_eq!(
            catalog
                .recording_by_path(&shared)
                .unwrap()
                .unwrap()
                .folder_id,
            Some(sub_folder.id)
        );
        let imported_row = catalog.recording_by_path(&imported).unwrap().unwrap();
        assert!(imported_row.manual);
        assert!(imported_row.is_visible());
        assert!(exclusive.exists() && shared.exists() && imported.exists());
    }

    #[test]
    fn readding_a_folder_rediscovers_rows_and_preserves_user_state() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let path = fixture(&media, "Kept 2026.11.28 - 10.00.00.mp4");
        let catalog = open_catalog_watching(root.path(), false);
        let folder = catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let recording = catalog.recording_by_path(&path).unwrap().unwrap();
        catalog.set_favorite(&recording.id, true).unwrap();
        catalog
            .set_correction(
                &recording.id,
                Some(&RecordingCorrection {
                    title: Some("Kept title".to_owned()),
                    ..RecordingCorrection::default()
                }),
            )
            .unwrap();
        catalog
            .set_upload_state(
                &recording.id,
                UploadStatus::Completed,
                Some("https://example.test/v/kept"),
            )
            .unwrap();

        catalog.remove_folder(folder.id).unwrap();
        assert_eq!(catalog.page(LibraryQuery::default()).unwrap().total, 0);
        assert!(catalog.recording(&recording.id).unwrap().is_some());

        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let page = catalog.page(LibraryQuery::default()).unwrap();
        assert_eq!(page.total, 1);
        let restored = &page.items[0];
        assert_eq!(restored.id, recording.id);
        assert!(restored.favorite);
        assert_eq!(restored.title, "Kept title");
        assert_eq!(
            restored.share_url.as_deref(),
            Some("https://example.test/v/kept")
        );
        assert_eq!(catalog.status().unwrap().favorites, 1);
    }

    #[test]
    fn a_disconnected_root_never_deletes_rows() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        let offline = root.path().join("media-offline");
        fs::create_dir(&media).unwrap();
        let path = fixture(&media, "Drive 2026.11.28 - 10.00.00.mp4");
        let catalog = open_catalog_watching(root.path(), false);
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let recording = catalog.recording_by_path(&path).unwrap().unwrap();

        fs::rename(&media, &offline).unwrap();
        catalog.rescan().unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert!(
            catalog.recording(&recording.id).unwrap().is_some(),
            "a temporarily unavailable root must not remove rows"
        );
        assert!(catalog.recording_by_path(&path).unwrap().is_some());

        fs::rename(&offline, &media).unwrap();
        let resolved = catalog.resolve_source(&recording.id).unwrap();
        assert!(resolved.exists);
        catalog.rescan().unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert_eq!(catalog.page(LibraryQuery::default()).unwrap().total, 1);
    }

    #[test]
    fn remove_from_library_survives_rescans_and_can_be_restored() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let path = fixture(&media, "Hidden 2026.11.28 - 10.00.00.mp4");
        let catalog = open_catalog_watching(root.path(), false);
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let recording = catalog.recording_by_path(&path).unwrap().unwrap();
        catalog.set_favorite(&recording.id, true).unwrap();

        catalog.remove_from_library(&recording.id).unwrap();
        assert_eq!(catalog.page(LibraryQuery::default()).unwrap().total, 0);
        assert!(catalog.recording(&recording.id).unwrap().unwrap().excluded);
        assert_eq!(catalog.excluded_recordings().unwrap().len(), 1);
        assert!(
            path.exists(),
            "removing from the library never touches files"
        );

        catalog.rescan().unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert_eq!(catalog.page(LibraryQuery::default()).unwrap().total, 0);
        assert!(catalog.recording(&recording.id).unwrap().unwrap().excluded);

        catalog.restore_excluded(&recording.id).unwrap();
        assert_eq!(catalog.page(LibraryQuery::default()).unwrap().total, 1);
        assert!(catalog.excluded_recordings().unwrap().is_empty());
        assert!(catalog.recording(&recording.id).unwrap().unwrap().favorite);
    }

    #[test]
    fn a_stale_missing_entry_can_be_removed_without_a_file() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let path = fixture(&media, "Gone 2026.11.28 - 10.00.00.mp4");
        let catalog = open_catalog_watching(root.path(), false);
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let recording = catalog.recording_by_path(&path).unwrap().unwrap();
        fs::remove_file(&path).unwrap();

        catalog
            .delete_recording(&recording.id, DeleteOptions::recycle_bin_confirmed())
            .unwrap();
        assert!(catalog.recording(&recording.id).unwrap().is_none());
        assert_eq!(catalog.page(LibraryQuery::default()).unwrap().total, 0);
    }

    #[test]
    fn display_rename_changes_only_the_library_name() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let path = fixture(&media, "Original 2026.11.28 - 10.00.00.mp4");
        let catalog = open_catalog_watching(root.path(), false);
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let recording = catalog.recording_by_path(&path).unwrap().unwrap();
        catalog.set_favorite(&recording.id, true).unwrap();

        let renamed = catalog
            .rename_recording_display(&recording.id, "  My display name  ")
            .unwrap();
        assert_eq!(renamed.title, "My display name");
        assert_eq!(renamed.path, recording.path);
        assert!(path.exists());
        assert!(renamed.favorite);

        fs::remove_file(&path).unwrap();
        let missing_rename = catalog
            .rename_recording_display(&recording.id, "Renamed while missing")
            .unwrap();
        assert_eq!(missing_rename.title, "Renamed while missing");
    }

    #[test]
    fn physical_rename_moves_a_derived_companion_and_rolls_back_on_conflict() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let video = fixture(&media, "Clip 2026.11.28 - 10.00.00.mp4");
        let mic = fixture(&media, "Clip 2026.11.28 - 10.00.00.m4a");
        let catalog = open_catalog_watching(root.path(), false);
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let recording = catalog.recording_by_path(&video).unwrap().unwrap();
        catalog.set_favorite(&recording.id, true).unwrap();
        catalog
            .set_companion_audio(
                &recording.id,
                Some(CompanionAudio {
                    path: mic.clone(),
                    kind: crate::companion_audio::CompanionKind::Microphone,
                    origin: CompanionOrigin::Manual,
                    ..CompanionAudio::default()
                }),
            )
            .unwrap();

        let outcome = catalog
            .rename_recording_paths(&recording.id, "Renamed.mp4")
            .unwrap();
        let new_video = media.join("Renamed.mp4");
        let new_mic = media.join("Renamed.m4a");
        assert!(!video.exists() && new_video.exists());
        assert!(!mic.exists() && new_mic.exists());
        assert_eq!(outcome.renamed.len(), 2);
        assert_eq!(outcome.recording.path, new_video);
        assert!(outcome.recording.favorite);
        let companion = outcome.recording.companion_audio.unwrap();
        assert_eq!(companion.path, new_mic);
        assert_eq!(companion.origin, CompanionOrigin::Manual);

        // A companion target that already exists aborts before touching either file.
        let second = fixture(&media, "Second 2026.11.28 - 10.00.00.mp4");
        let second_mic = fixture(&media, "Second 2026.11.28 - 10.00.00.m4a");
        catalog.rescan().unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let second_recording = catalog.recording_by_path(&second).unwrap().unwrap();
        catalog
            .set_companion_audio(
                &second_recording.id,
                Some(CompanionAudio {
                    path: second_mic.clone(),
                    origin: CompanionOrigin::Manual,
                    ..CompanionAudio::default()
                }),
            )
            .unwrap();
        fixture(&media, "Blocked.m4a");
        let error = catalog
            .rename_recording_paths(&second_recording.id, "Blocked.mp4")
            .unwrap_err();
        assert!(format!("{error:#}").contains("companion audio"));
        assert!(second.exists() && second_mic.exists());
        assert!(!media.join("Blocked.mp4").exists());
    }

    #[test]
    fn a_companion_with_an_unrelated_name_is_not_renamed() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let video = fixture(&media, "Video.mp4");
        let mic = fixture(&media, "unrelated microphone.m4a");
        let catalog = open_catalog_watching(root.path(), false);
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let recording = catalog.recording_by_path(&video).unwrap().unwrap();
        catalog
            .set_companion_audio(
                &recording.id,
                Some(CompanionAudio {
                    path: mic.clone(),
                    origin: CompanionOrigin::Manual,
                    ..CompanionAudio::default()
                }),
            )
            .unwrap();
        let outcome = catalog
            .rename_recording_paths(&recording.id, "Video renamed.mp4")
            .unwrap();
        assert_eq!(outcome.renamed.len(), 1);
        assert!(mic.exists());
        assert_eq!(outcome.recording.companion_audio.unwrap().path, mic);
    }

    #[test]
    fn companion_audio_files_are_never_indexed_as_recordings() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let video = fixture(&media, "With mic.mp4");
        let mic = fixture(&media, "With mic.m4a");
        let catalog = open_catalog_watching(root.path(), false);
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert_eq!(catalog.page(LibraryQuery::default()).unwrap().total, 1);
        assert!(catalog.recording_by_path(&video).unwrap().is_some());
        assert!(catalog.recording_by_path(&mic).unwrap().is_none());
    }

    #[test]
    fn resolve_source_refreshes_a_stale_missing_status() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let path = fixture(&media, "Stale 2026.11.28 - 10.00.00.mp4");
        let catalog = open_catalog_watching(root.path(), false);
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let recording = catalog.recording_by_path(&path).unwrap().unwrap();
        catalog
            .handle
            .database
            .connection()
            .unwrap()
            .execute(
                "UPDATE recordings SET status = 'missing' WHERE id = ?1",
                [&recording.id],
            )
            .unwrap();

        let resolved = catalog.resolve_source(&recording.id).unwrap();
        assert!(resolved.exists);
        assert!(resolved.identity_matches);
        assert_eq!(resolved.status, IndexStatus::Indexed);
        let refreshed = catalog.recording(&recording.id).unwrap().unwrap();
        assert_eq!(refreshed.status, IndexStatus::Indexed);

        let outcome = catalog
            .rename_recording_paths(&recording.id, "Stale renamed.mp4")
            .unwrap();
        assert_eq!(outcome.recording.path, media.join("Stale renamed.mp4"));
    }

    #[test]
    fn legacy_orphaned_missing_rows_start_hidden() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("library.sqlite3");
        let connection = Connection::open(&database).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE recordings (
                     id TEXT PRIMARY KEY,
                     path TEXT NOT NULL UNIQUE COLLATE NOCASE,
                     folder_id INTEGER,
                     filename TEXT NOT NULL,
                     detected_game TEXT,
                     detected_recorded_at_ms INTEGER NOT NULL,
                     duration_ms INTEGER NOT NULL DEFAULT 0,
                     width INTEGER NOT NULL DEFAULT 0,
                     height INTEGER NOT NULL DEFAULT 0,
                     fps REAL NOT NULL DEFAULT 0,
                     video_codec TEXT NOT NULL DEFAULT '',
                     audio_codec TEXT NOT NULL DEFAULT '',
                     audio_tracks_json TEXT NOT NULL DEFAULT '[]',
                     bitrate INTEGER NOT NULL DEFAULT 0,
                     file_size INTEGER NOT NULL DEFAULT 0,
                     modified_ns INTEGER NOT NULL DEFAULT 0,
                     hdr INTEGER NOT NULL DEFAULT 0,
                     color_json TEXT NOT NULL DEFAULT '{}',
                     source TEXT NOT NULL DEFAULT 'other',
                     status TEXT NOT NULL DEFAULT 'indexing',
                     error TEXT,
                     favorite INTEGER NOT NULL DEFAULT 0,
                     upload_status TEXT NOT NULL DEFAULT 'not_uploaded',
                     share_url TEXT,
                     indexed_at_ms INTEGER NOT NULL
                 );",
            )
            .unwrap();
        for index in 0..10 {
            connection
                .execute(
                    "INSERT INTO recordings (
                         id, path, folder_id, filename, detected_recorded_at_ms,
                         status, indexed_at_ms
                     ) VALUES (?1, ?2, NULL, ?3, 1700000000000, 'missing', 1700000000000)",
                    params![
                        format!("legacy-{index}"),
                        format!("C:\\missing\\clip-{index}.mp4"),
                        format!("clip-{index}.mp4")
                    ],
                )
                .unwrap();
        }
        drop(connection);

        let catalog = open_catalog_watching(root.path(), false);
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        assert_eq!(catalog.page(LibraryQuery::default()).unwrap().total, 0);
        let status = catalog.status().unwrap();
        assert_eq!(status.total, 0);
        assert_eq!(status.missing, 0);
        assert!(catalog.excluded_recordings().unwrap().is_empty());
        assert!(
            catalog.recording("legacy-0").unwrap().is_some(),
            "migration hides the rows instead of deleting them"
        );
    }

    #[test]
    fn saved_drafts_follow_a_renamed_source_path() {
        let root = tempfile::tempdir().unwrap();
        let storage = crate::storage::Storage::open(root.path()).unwrap();
        let old = PathBuf::from(r"C:\Clips\Old clip.mp4");
        let new = PathBuf::from(r"C:\Clips\New clip.mp4");
        storage
            .save_draft(
                "renamed",
                &serde_json::json!({ "segments": [{ "path": old.to_string_lossy() }] }),
            )
            .unwrap();
        storage
            .save_draft(
                "other",
                &serde_json::json!({ "segments": [{ "path": r"C:\Clips\Other.mp4" }] }),
            )
            .unwrap();
        assert_eq!(storage.rewrite_source_path(&old, &new).unwrap(), 1);
        let draft: serde_json::Value = storage.load_draft("renamed").unwrap().unwrap();
        assert_eq!(
            draft["segments"][0]["path"].as_str(),
            Some(new.to_string_lossy().as_ref())
        );
        let other: serde_json::Value = storage.load_draft("other").unwrap().unwrap();
        assert_eq!(
            other["segments"][0]["path"].as_str(),
            Some(r"C:\Clips\Other.mp4")
        );
    }

    #[cfg(windows)]
    #[test]
    fn delete_moves_the_video_and_only_opted_in_companion_audio() {
        let root = tempfile::tempdir().unwrap();
        let media = root.path().join("media");
        fs::create_dir(&media).unwrap();
        let video = fixture(&media, "Delete me.mp4");
        let mic = fixture(&media, "Delete me.m4a");
        let catalog = open_catalog_watching(root.path(), false);
        catalog.add_folder(&media).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let recording = catalog.recording_by_path(&video).unwrap().unwrap();
        catalog
            .set_companion_audio(
                &recording.id,
                Some(CompanionAudio {
                    path: mic.clone(),
                    origin: CompanionOrigin::Manual,
                    ..CompanionAudio::default()
                }),
            )
            .unwrap();
        catalog
            .delete_recording(
                &recording.id,
                DeleteOptions {
                    confirmed: true,
                    mode: DeleteMode::RecycleBin,
                    delete_companion_audio: false,
                },
            )
            .unwrap();
        assert!(!video.exists());
        assert!(mic.exists(), "companion audio is opt-in only");
        assert!(catalog.recording(&recording.id).unwrap().is_none());

        let video2 = fixture(&media, "Delete both.mp4");
        let mic2 = fixture(&media, "Delete both.m4a");
        catalog.rescan().unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(5)).unwrap());
        let second = catalog.recording_by_path(&video2).unwrap().unwrap();
        catalog
            .set_companion_audio(
                &second.id,
                Some(CompanionAudio {
                    path: mic2.clone(),
                    origin: CompanionOrigin::Manual,
                    ..CompanionAudio::default()
                }),
            )
            .unwrap();
        catalog
            .delete_recording(
                &second.id,
                DeleteOptions {
                    confirmed: true,
                    mode: DeleteMode::RecycleBin,
                    delete_companion_audio: true,
                },
            )
            .unwrap();
        assert!(!video2.exists());
        assert!(!mic2.exists());
    }

    #[cfg(windows)]
    #[test]
    fn probe_process_timeout_kills_and_closes_the_child() {
        let mut command = media_command("powershell.exe");
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Milliseconds 5000",
        ]);
        let error = run_probe_process(
            &mut command,
            Duration::from_millis(100),
            MAX_PROBE_OUTPUT,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("timed out"));
    }

    #[cfg(windows)]
    #[test]
    fn probe_process_cancellation_kills_and_closes_the_child() {
        let mut command = media_command("powershell.exe");
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Milliseconds 5000",
        ]);
        let cancel = Arc::new(AtomicBool::new(false));
        let signal = Arc::clone(&cancel);
        let signaller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            signal.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let error = run_probe_process(
            &mut command,
            Duration::from_secs(5),
            MAX_PROBE_OUTPUT,
            &cancel,
        )
        .unwrap_err();
        signaller.join().unwrap();
        assert!(format!("{error:#}").contains("cancelled"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn bounded_probe_output_discards_bytes_past_the_limit() {
        let (captured, truncated) =
            read_bounded(std::io::Cursor::new(b"0123456789abcdef"), 8).unwrap();
        assert_eq!(captured, b"01234567");
        assert!(truncated);
    }
}
