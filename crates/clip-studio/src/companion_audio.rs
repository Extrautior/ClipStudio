//! Separate recording-audio files that belong to one video (for example the
//! microphone file AMD Adrenalin writes when "Separate Microphone Track" is
//! enabled).
//!
//! CONTRACT (owned by the lead; workers extend the implementation, not the
//! shape of these types without coordination):
//! - Detection is pure filesystem/metadata logic in this module.
//! - The library stores the association per recording (`Recording::companion_audio`).
//! - The project stores it per segment track (`AudioTrackSettings::companion`),
//!   so trim/split/move/speed operate on it exactly like embedded streams.
//! - Companion tracks use track ids at or above [`COMPANION_TRACK_ID_BASE`] so
//!   they can never collide with ffprobe audio-stream ordinals.
//!
//! # Verified AMD behaviour
//!
//! Adrenalin's DVR recorder (`AMDRSServ.exe`, shipped with Adrenalin) contains
//! the strings `MicFileOutputMuxer`, `ReplayFileOutput - Muxer deleted mic
//! file: %s`, `ReplayFileOutput - Muxer failed to delete mic file`, a bare
//! `.m4a` extension literal and `FileOutput - Muxer deleted mic file: %s`.
//! `RadeonSoftware.exe` contains `.m4a` directly beside
//! `GalleryDatabase::RenameAndMoveThread - Error moving audio %1 to %2`, and
//! the UI carries the `Separate Microphone Track` label. Together these show
//! that one clip is written as a video file plus a sibling `.m4a` microphone
//! file and that renaming a gallery item also renames its audio file.
//!
//! The exact stem-to-stem rule is not printed by AMD as a format string, and no
//! AMD Community/Reddit/editor source we found documents a `_mic` suffix. Every
//! third-party pairing script we found (two ReLive ffmpeg merge gists) assumes
//! the microphone file shares the video's base name and only changes the
//! extension. Exact stem equality is therefore the primary rule here; the
//! marker rule is a documented, plausible fallback rather than a verified AMD
//! convention. When the microphone landed in the same directory as the video,
//! mtime and an ffprobe duration/stream check corroborate the match.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// First track id used for companion (external, recording-owned) audio files.
pub const COMPANION_TRACK_ID_BASE: u32 = 1000;

/// What the companion file carries. Only identities that the recorder
/// actually documents are modelled; never invent sources.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum CompanionKind {
    #[default]
    Microphone,
}

impl CompanionKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Microphone => "Microphone",
        }
    }
}

/// How the association was established.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompanionOrigin {
    /// Matched automatically by verified naming/metadata rules.
    #[default]
    Automatic,
    /// Chosen or replaced explicitly by the user.
    Manual,
}

/// A positively identified companion audio file for one video.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CompanionAudio {
    pub path: PathBuf,
    pub kind: CompanionKind,
    pub origin: CompanionOrigin,
    /// Identity used for cache keys / invalidation.
    pub file_size: u64,
    pub modified_ns: i64,
    /// Position of the companion's first sample relative to the video's first
    /// frame, in milliseconds. Positive: audio starts later than the video.
    /// Negative: audio starts earlier (its first `-offset_ms` are skipped).
    pub offset_ms: i64,
    /// Probed duration of the companion audio, 0 when unknown.
    pub duration_ms: u64,
    /// Sample rate when known, 0 otherwise.
    pub sample_rate: u32,
    pub channels: u32,
}

/// Result of looking for a companion for one video.
#[derive(Debug, Clone, PartialEq)]
pub enum CompanionMatch {
    None,
    Found(CompanionAudio),
    /// Several plausible files: never guess; offer manual association.
    Ambiguous(Vec<PathBuf>),
}

/// Audio-only extensions that can be recorder companion files.
pub const COMPANION_EXTENSIONS: &[&str] = &["m4a"];

/// Video extensions considered when looking for a video that owns an audio
/// file that arrived late or was renamed.
pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "mov", "avi", "webm", "wmv", "m4v", "flv", "ts",
];

/// Filename markers that recorders append to a video stem for a separate
/// microphone track. Case-insensitive.
///
/// Only the empty suffix (exact stem) is confirmed by third-party ReLive
/// scripts; these markers are a defensive fallback for recorder variants.
pub const MIC_STEM_MARKERS: &[&str] = &[
    "_mic",
    " mic",
    "-mic",
    "_microphone",
    " microphone",
    "-microphone",
];

/// Files written by the recorder for the same clip are finalized within a few
/// seconds of each other. This window is used to corroborate a marker match.
pub const MTIME_CORROBORATION_MS: u64 = 5_000;

/// Creation-time tags are only trusted for corroboration when they agree this
/// closely.
pub const CREATION_TIME_CORROBORATION_MS: i64 = 5_000;

/// True when `path` has an extension a recorder companion file may use.
pub fn is_companion_audio_candidate(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| {
            COMPANION_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

fn is_video_candidate(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| {
            VIDEO_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

/// How a candidate stem relates to a video stem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameMatch {
    /// Same stem, only the extension differs (the rule every ReLive pairing
    /// script relies on).
    Exact,
    /// Video stem plus a marker from [`MIC_STEM_MARKERS`].
    Marker,
}

#[derive(Debug, Clone)]
struct ScoredCandidate {
    path: PathBuf,
    strong: bool,
    duration_ms: u64,
    sample_rate: u32,
    channels: u32,
}

/// Returns the suffix of `value` after `prefix`, comparing ASCII case
/// insensitively and never splitting a UTF-8 character.
fn strip_prefix_ignore_ascii_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let mut offset = 0usize;
    for expected in prefix.chars() {
        let actual = value.get(offset..)?.chars().next()?;
        if !actual.eq_ignore_ascii_case(&expected) {
            return None;
        }
        offset += actual.len_utf8();
    }
    Some(&value[offset..])
}

/// Name rule used in both directions (video -> companion and companion ->
/// video).
fn name_match(video_stem: &str, candidate_stem: &str) -> Option<NameMatch> {
    if video_stem.is_empty() || candidate_stem.is_empty() {
        return None;
    }
    if video_stem.eq_ignore_ascii_case(candidate_stem) {
        return Some(NameMatch::Exact);
    }
    let suffix = strip_prefix_ignore_ascii_case(candidate_stem, video_stem)?;
    if suffix.is_empty() {
        return Some(NameMatch::Exact);
    }
    if MIC_STEM_MARKERS
        .iter()
        .any(|marker| marker.eq_ignore_ascii_case(suffix))
    {
        return Some(NameMatch::Marker);
    }
    None
}

fn modified_ns(metadata: &fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn file_mtime_ns(path: &Path) -> Option<u64> {
    let metadata = fs::metadata(path).ok()?;
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX))
}

/// Duration tolerance for deciding that two files belong to the same clip:
/// `max(2 s, 5 %)`, matching the contract. Never used to stretch audio.
pub fn companion_duration_tolerance_ms(video_duration_ms: u64) -> u64 {
    (video_duration_ms / 20).max(2_000)
}

/// Raw ffprobe facts needed for association and offset estimation.
#[derive(Debug, Clone, Default)]
struct MediaTiming {
    duration_ms: u64,
    audio_streams: usize,
    has_video: bool,
    sample_rate: u32,
    channels: u32,
    audio_codec: String,
    format_start_time_ms: Option<i64>,
    first_video_start_time_ms: Option<i64>,
    first_audio_start_time_ms: Option<i64>,
    creation_time_raw: Option<String>,
}

fn run_ffprobe(ffprobe: &Path, path: &Path) -> Result<MediaTiming> {
    ensure!(!ffprobe.as_os_str().is_empty(), "FFprobe path is empty");
    ensure!(!path.as_os_str().is_empty(), "Media path is empty");
    let mut command = crate::media_process::media_command(ffprobe);
    command
        .arg("-v")
        .arg("error")
        .arg("-show_streams")
        .arg("-show_format")
        .arg("-of")
        .arg("json")
        .arg("-i")
        .arg(path);
    let output = command
        .output()
        .with_context(|| format!("Run FFprobe for {}", path.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "FFprobe failed for {} with {}: {}",
            path.display(),
            output.status,
            stderr.trim()
        );
    }
    parse_ffprobe_json(&output.stdout)
        .with_context(|| format!("Read FFprobe metadata for {}", path.display()))
}

fn parse_ffprobe_json(bytes: &[u8]) -> Result<MediaTiming> {
    let root: Value = serde_json::from_slice(bytes).context("Parse FFprobe JSON")?;
    let format = root.get("format").cloned().unwrap_or(Value::Null);
    let duration_ms = format
        .get("duration")
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(seconds_to_millis_u64)
        .unwrap_or(0);
    let format_start_time_ms = format
        .get("start_time")
        .and_then(Value::as_str)
        .and_then(json_seconds_to_millis);
    let creation_time_raw = format
        .get("tags")
        .and_then(|tags| tags.get("creation_time"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let mut timing = MediaTiming {
        duration_ms,
        format_start_time_ms,
        creation_time_raw,
        ..MediaTiming::default()
    };

    let Some(streams) = root.get("streams").and_then(Value::as_array) else {
        return Ok(timing);
    };
    for stream in streams {
        let codec_type = stream
            .get("codec_type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let start_time_ms = stream
            .get("start_time")
            .and_then(Value::as_str)
            .and_then(json_seconds_to_millis);
        match codec_type {
            "video" => {
                timing.has_video = true;
                if timing.first_video_start_time_ms.is_none() {
                    timing.first_video_start_time_ms = start_time_ms;
                }
            }
            "audio" => {
                timing.audio_streams += 1;
                if timing.first_audio_start_time_ms.is_none() {
                    timing.first_audio_start_time_ms = start_time_ms;
                    timing.sample_rate = stream
                        .get("sample_rate")
                        .and_then(Value::as_str)
                        .and_then(|value| value.parse::<u32>().ok())
                        .unwrap_or(0);
                    timing.channels = stream
                        .get("channels")
                        .and_then(Value::as_u64)
                        .and_then(|value| u32::try_from(value).ok())
                        .unwrap_or(0);
                    timing.audio_codec = stream
                        .get("codec_name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                }
            }
            _ => {}
        }
    }
    Ok(timing)
}

fn seconds_to_millis_u64(seconds: f64) -> u64 {
    (seconds * 1000.0).round().max(0.0) as u64
}

fn json_seconds_to_millis(value: &str) -> Option<i64> {
    let seconds = value.parse::<f64>().ok()?;
    if !seconds.is_finite() {
        return None;
    }
    Some((seconds * 1000.0).round() as i64)
}

/// Probes a companion file and fills size, mtime, duration, sample rate and
/// channel count. With `ffprobe == None` only filesystem facts are filled and
/// the media fields stay 0.
pub fn probe_companion(path: &Path, ffprobe: Option<&Path>) -> Result<CompanionAudio> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("Read companion metadata {}", path.display()))?;
    ensure!(
        metadata.is_file(),
        "Companion path is not a file: {}",
        path.display()
    );
    let mut companion = CompanionAudio {
        path: path.to_path_buf(),
        kind: CompanionKind::Microphone,
        origin: CompanionOrigin::Automatic,
        file_size: metadata.len(),
        modified_ns: modified_ns(&metadata),
        ..CompanionAudio::default()
    };
    if let Some(ffprobe) = ffprobe {
        let timing = run_ffprobe(ffprobe, path)?;
        ensure!(
            timing.audio_streams == 1,
            "Companion {} has {} audio streams, expected exactly one",
            path.display(),
            timing.audio_streams
        );
        ensure!(
            !timing.has_video,
            "Companion {} contains a video stream",
            path.display()
        );
        companion.duration_ms = timing.duration_ms;
        companion.sample_rate = timing.sample_rate;
        companion.channels = timing.channels;
    }
    Ok(companion)
}

/// Looks for the microphone file AMD wrote for `video`, only in the video's
/// own directory.
///
/// Rules, in order of strength:
/// 1. The candidate stem equals the video stem (case-insensitive).
/// 2. The candidate stem is the video stem plus a [`MIC_STEM_MARKERS`] marker.
///
/// A marker candidate only counts as strong when mtime, an ffprobe duration
/// check, or a sub-second creation timestamp corroborates it. When `ffprobe`
/// is supplied, a candidate must contain exactly one audio stream, no video
/// stream, and its duration must be within [`companion_duration_tolerance_ms`]
/// of `video_duration_ms`; otherwise it is rejected rather than guessed.
/// Exactly one remaining strong candidate is `Found`; more than one is
/// `Ambiguous` and is never guessed.
pub fn find_companion_audio(
    video: &Path,
    video_duration_ms: u64,
    ffprobe: Option<&Path>,
) -> CompanionMatch {
    let Some(directory) = video.parent() else {
        return CompanionMatch::None;
    };
    let Some(video_stem) = video.file_stem().and_then(|stem| stem.to_str()) else {
        return CompanionMatch::None;
    };
    let video_mtime = file_mtime_ns(video);
    let Ok(entries) = fs::read_dir(directory) else {
        return CompanionMatch::None;
    };

    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_companion_audio_candidate(&path) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(name_match) = name_match(video_stem, stem) else {
            continue;
        };

        let mtime_close = match (video_mtime, file_mtime_ns(&path)) {
            (Some(video), Some(candidate)) => {
                video.abs_diff(candidate) <= MTIME_CORROBORATION_MS * 1_000_000
            }
            _ => false,
        };

        let mut strong = name_match == NameMatch::Exact || mtime_close;
        let mut duration_ms = 0;
        let mut sample_rate = 0;
        let mut channels = 0;
        if let Some(ffprobe) = ffprobe {
            let Ok(timing) = run_ffprobe(ffprobe, &path) else {
                // Unreadable as media: do not associate a broken file.
                continue;
            };
            if timing.has_video || timing.audio_streams != 1 {
                continue;
            }
            if video_duration_ms > 0 && timing.duration_ms > 0 {
                let tolerance = companion_duration_tolerance_ms(video_duration_ms);
                if timing.duration_ms.abs_diff(video_duration_ms) > tolerance {
                    continue;
                }
                strong = true;
            }
            if creation_times_corroborate(ffprobe, video, &timing) {
                strong = true;
            }
            duration_ms = timing.duration_ms;
            sample_rate = timing.sample_rate;
            channels = timing.channels;
        }

        candidates.push(ScoredCandidate {
            path,
            strong,
            duration_ms,
            sample_rate,
            channels,
        });
    }

    match candidates.len() {
        0 => CompanionMatch::None,
        1 => CompanionMatch::Found(companion_from_candidate(video, &candidates[0], ffprobe)),
        _ => {
            let strong: Vec<&ScoredCandidate> = candidates.iter().filter(|c| c.strong).collect();
            match strong.len() {
                1 => CompanionMatch::Found(companion_from_candidate(video, strong[0], ffprobe)),
                0 => CompanionMatch::Ambiguous(candidates.iter().map(|c| c.path.clone()).collect()),
                _ => CompanionMatch::Ambiguous(strong.iter().map(|c| c.path.clone()).collect()),
            }
        }
    }
}

fn creation_times_corroborate(ffprobe: &Path, video: &Path, audio: &MediaTiming) -> bool {
    let Ok(video_timing) = run_ffprobe(ffprobe, video) else {
        return false;
    };
    let Some(video_created) = precise_creation_time_ms(&video_timing) else {
        return false;
    };
    let Some(audio_created) = precise_creation_time_ms(audio) else {
        return false;
    };
    (audio_created - video_created).abs() <= CREATION_TIME_CORROBORATION_MS
}

fn companion_from_candidate(
    video: &Path,
    candidate: &ScoredCandidate,
    ffprobe: Option<&Path>,
) -> CompanionAudio {
    let mut companion = probe_companion(&candidate.path, None).unwrap_or_else(|_| CompanionAudio {
        path: candidate.path.clone(),
        ..CompanionAudio::default()
    });
    companion.duration_ms = candidate.duration_ms;
    companion.sample_rate = candidate.sample_rate;
    companion.channels = candidate.channels;
    if companion.duration_ms == 0
        && let Some(ffprobe) = ffprobe
        && let Ok(timing) = run_ffprobe(ffprobe, &candidate.path)
    {
        companion.duration_ms = timing.duration_ms;
        companion.sample_rate = timing.sample_rate;
        companion.channels = timing.channels;
    }
    // Every discovery path (library scan, picker, drag-and-drop) gets the same
    // measured start offset; unknown timing stays 0.
    if let Some(ffprobe) = ffprobe
        && let Ok(offset) = estimate_offset_ms(video, &candidate.path, ffprobe)
    {
        companion.offset_ms = offset;
    }
    companion
}

/// Video files in `audio`'s directory whose stem could own this microphone
/// file (used for late-arriving or renamed mic files). An exact stem match or
/// the video stem plus a [`MIC_STEM_MARKERS`] marker both qualify.
pub fn videos_for_companion(audio: &Path) -> Vec<PathBuf> {
    let Some(directory) = audio.parent() else {
        return Vec::new();
    };
    let Some(audio_stem) = audio.file_stem().and_then(|stem| stem.to_str()) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut videos = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_video_candidate(&path) {
            continue;
        }
        let is_file = entry.metadata().map(|meta| meta.is_file()).unwrap_or(false);
        if !is_file {
            continue;
        }
        let Some(video_stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if name_match(video_stem, audio_stem).is_some()
            || name_match(audio_stem, video_stem).is_some()
        {
            videos.push(path);
        }
    }
    videos.sort();
    videos
}

/// Parses a sub-second RFC 3339 creation time. Whole-second timestamps return
/// `None`: they are too coarse to estimate an offset from.
fn precise_creation_time_ms(timing: &MediaTiming) -> Option<i64> {
    let raw = timing.creation_time_raw.as_deref()?;
    let time_part = raw.split_once('T').map(|(_, time)| time)?;
    if !time_part.contains('.') {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// The video's presentation origin: the earliest of its first video and first
/// audio stream start times, falling back to the container start time.
fn video_reference_ms(timing: &MediaTiming) -> Option<i64> {
    let starts: Vec<i64> = [
        timing.first_video_start_time_ms,
        timing.first_audio_start_time_ms,
    ]
    .into_iter()
    .flatten()
    .collect();
    if starts.is_empty() {
        timing.format_start_time_ms
    } else {
        Some(starts.into_iter().min().unwrap_or(0))
    }
}

/// Effective start of the microphone audio on the shared timeline.
///
/// AAC encoders prepend 1024 priming samples, which FFmpeg reports as a
/// negative stream/format `start_time` of `-1024 / sample_rate`. Those samples
/// are decoder delay, not a real offset: the first audible sample is presented
/// at container time 0. We therefore add the priming duration back when the
/// reported start matches it. Any other start time is used as reported.
fn effective_audio_start_ms(timing: &MediaTiming) -> Option<i64> {
    let start = timing
        .first_audio_start_time_ms
        .or(timing.format_start_time_ms)
        .unwrap_or(0);
    if start < 0 && timing.audio_codec.eq_ignore_ascii_case("aac") && timing.sample_rate > 0 {
        let priming_ms = (1024.0 * 1000.0 / f64::from(timing.sample_rate)).round() as i64;
        let corrected = start + priming_ms;
        if (start + priming_ms).abs() <= 5 {
            return Some(0);
        }
        return Some(corrected);
    }
    Some(start)
}

/// Estimates where the microphone file's first sample sits relative to the
/// video's first frame, in milliseconds (positive: audio starts later).
///
/// The estimate uses, in order:
/// 1. precise (sub-second) creation-time tags on both files, when they are
///    present — AMD sets the output file's creation time when recording starts;
/// 2. container/stream `start_time` of the video's first audio or video stream
///    versus the microphone file's first audio stream, with AAC priming
///    (1024 samples of encoder delay) removed.
///
/// Container start times win when they are non-zero because they describe
/// actual presentation timing. A zero container offset is refined by the
/// creation-time difference when that difference is at least 50 ms. Unknown
/// timing yields `0`; durations are never used to guess an offset.
pub fn estimate_offset_ms(video: &Path, audio: &Path, ffprobe: &Path) -> Result<i64> {
    let video_timing = run_ffprobe(ffprobe, video)?;
    let audio_timing = run_ffprobe(ffprobe, audio)?;

    let container = match (
        video_reference_ms(&video_timing),
        effective_audio_start_ms(&audio_timing),
    ) {
        (Some(video_start), Some(audio_start)) => Some(audio_start - video_start),
        _ => None,
    };
    let creation = match (
        precise_creation_time_ms(&video_timing),
        precise_creation_time_ms(&audio_timing),
    ) {
        (Some(video_created), Some(audio_created)) => Some(audio_created - video_created),
        _ => None,
    };

    Ok(match (container, creation) {
        (Some(container), Some(creation)) => {
            if container == 0 && creation.unsigned_abs() >= 50 {
                creation
            } else {
                container
            }
        }
        (Some(container), None) => container,
        (None, Some(creation)) => creation,
        (None, None) => 0,
    })
}

/// When the companion filename was derived from the video stem, returns the
/// companion path that follows a video rename. `None` when the two names are
/// unrelated.
pub fn derived_rename(companion: &Path, old_video: &Path, new_video: &Path) -> Option<PathBuf> {
    let old_stem = old_video.file_stem()?.to_str()?;
    let companion_stem = companion.file_stem()?.to_str()?;
    let new_stem = new_video.file_stem()?.to_str()?;
    let extension = companion.extension()?;
    match name_match(old_stem, companion_stem)? {
        NameMatch::Exact => Some(new_video.with_extension(extension)),
        NameMatch::Marker => {
            let marker = strip_prefix_ignore_ascii_case(companion_stem, old_stem)?;
            let mut file_name = OsString::from(new_stem);
            file_name.push(marker);
            file_name.push(".");
            file_name.push(extension);
            Some(new_video.with_file_name(file_name))
        }
    }
}

/// True when the file behind `companion` no longer matches the size/mtime
/// identity stored in it (including when it is missing).
pub fn identity_changed(companion: &CompanionAudio) -> bool {
    match fs::metadata(&companion.path) {
        Ok(metadata) => {
            metadata.len() != companion.file_size || modified_ns(&metadata) != companion.modified_ns
        }
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    fn video_path(directory: &Path, stem: &str) -> PathBuf {
        let path = directory.join(format!("{stem}.mp4"));
        write(&path, b"video");
        path
    }

    fn companion_path(directory: &Path, stem: &str) -> PathBuf {
        let path = directory.join(format!("{stem}.m4a"));
        write(&path, b"audio");
        path
    }

    fn found(matched: CompanionMatch) -> CompanionAudio {
        match matched {
            CompanionMatch::Found(companion) => companion,
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn exact_stem_is_found() {
        let temp = tempfile::tempdir().unwrap();
        let video = video_path(temp.path(), "ReLive 2026.12.02 - 15.06.00.00");
        let audio = companion_path(temp.path(), "ReLive 2026.12.02 - 15.06.00.00");
        let companion = found(find_companion_audio(&video, 10_000, None));
        assert_eq!(companion.path, audio);
        assert_eq!(companion.kind, CompanionKind::Microphone);
        assert_eq!(companion.origin, CompanionOrigin::Automatic);
        assert!(companion.file_size > 0);
    }

    #[test]
    fn marker_stem_variants_are_found() {
        for marker in ["_mic", " Mic", "-mic", "_Mic", "_microphone"] {
            let temp = tempfile::tempdir().unwrap();
            let video_stem = "Instant Replay 2026.12.02 15.06.00";
            let video = video_path(temp.path(), video_stem);
            let audio = companion_path(temp.path(), &format!("{video_stem}{marker}"));
            let companion = found(find_companion_audio(&video, 10_000, None));
            assert_eq!(
                companion.path, audio,
                "marker {marker:?} should match its video"
            );
        }
    }

    #[test]
    fn unrelated_music_is_ignored() {
        let temp = tempfile::tempdir().unwrap();
        let video = video_path(temp.path(), "game clip");
        companion_path(temp.path(), "background music");
        companion_path(temp.path(), "game clip extra");
        assert_eq!(
            find_companion_audio(&video, 10_000, None),
            CompanionMatch::None
        );
    }

    #[test]
    fn two_marker_candidates_are_ambiguous() {
        let temp = tempfile::tempdir().unwrap();
        let video = video_path(temp.path(), "clip");
        let first = companion_path(temp.path(), "clip_mic");
        let second = companion_path(temp.path(), "clip_microphone");
        match find_companion_audio(&video, 10_000, None) {
            CompanionMatch::Ambiguous(paths) => {
                assert_eq!(paths.len(), 2);
                assert!(paths.contains(&first));
                assert!(paths.contains(&second));
            }
            other => panic!("expected Ambiguous, got {other:?}"),
        }
    }

    #[test]
    fn exact_and_marker_candidates_are_ambiguous() {
        let temp = tempfile::tempdir().unwrap();
        let video = video_path(temp.path(), "clip");
        let exact = companion_path(temp.path(), "clip");
        let marker = companion_path(temp.path(), "clip_mic");
        match find_companion_audio(&video, 10_000, None) {
            CompanionMatch::Ambiguous(paths) => {
                assert_eq!(paths.len(), 2);
                assert!(paths.contains(&exact));
                assert!(paths.contains(&marker));
            }
            other => panic!("expected Ambiguous, got {other:?}"),
        }
    }

    #[test]
    fn missing_companion_is_none() {
        let temp = tempfile::tempdir().unwrap();
        let video = video_path(temp.path(), "clip");
        assert_eq!(
            find_companion_audio(&video, 10_000, None),
            CompanionMatch::None
        );
    }

    #[test]
    fn late_arrival_finds_its_video() {
        let temp = tempfile::tempdir().unwrap();
        let video = video_path(temp.path(), "clip");
        let audio = companion_path(temp.path(), "clip_mic");
        write(&temp.path().join("notes.txt"), b"not a video");
        assert_eq!(videos_for_companion(&audio), vec![video.clone()]);
        // Exact-stem companion also points back at its video.
        let exact = companion_path(temp.path(), "clip");
        assert_eq!(videos_for_companion(&exact), vec![video]);
    }

    #[test]
    fn derived_rename_follows_video_stem() {
        let temp = tempfile::tempdir().unwrap();
        let old_video = temp.path().join("clip.mp4");
        let new_video = temp.path().join("Renamed Clip.mp4");
        assert_eq!(
            derived_rename(&temp.path().join("clip.m4a"), &old_video, &new_video),
            Some(temp.path().join("Renamed Clip.m4a"))
        );
        assert_eq!(
            derived_rename(&temp.path().join("clip_Mic.m4a"), &old_video, &new_video),
            Some(temp.path().join("Renamed Clip_Mic.m4a"))
        );
        assert_eq!(
            derived_rename(&temp.path().join("music.m4a"), &old_video, &new_video),
            None
        );
    }

    #[test]
    fn identity_changed_tracks_size_and_mtime() {
        let temp = tempfile::tempdir().unwrap();
        let path = companion_path(temp.path(), "clip");
        let companion = probe_companion(&path, None).unwrap();
        assert!(!identity_changed(&companion));
        fs::write(&path, b"audio grew").unwrap();
        assert!(identity_changed(&companion));
        fs::remove_file(&path).unwrap();
        assert!(identity_changed(&companion));
    }

    #[test]
    fn probe_companion_without_ffprobe_reports_identity_only() {
        let temp = tempfile::tempdir().unwrap();
        let path = companion_path(temp.path(), "clip");
        let companion = probe_companion(&path, None).unwrap();
        assert_eq!(companion.file_size, 5);
        assert_eq!(companion.duration_ms, 0);
        assert_eq!(companion.sample_rate, 0);
        assert_eq!(companion.channels, 0);
        assert!(probe_companion(&temp.path().join("missing.m4a"), None).is_err());
    }

    fn ffprobe_path() -> Option<PathBuf> {
        let candidates = [
            std::env::var_os("NOISETOGGLE_FFPROBE").map(PathBuf::from),
            installed_media_tool("ffprobe.exe"),
        ];
        candidates.into_iter().flatten().find(|path| path.is_file())
    }

    fn ffmpeg_path() -> Option<PathBuf> {
        let candidates = [
            std::env::var_os("NOISETOGGLE_FFMPEG").map(PathBuf::from),
            installed_media_tool("ffmpeg.exe"),
        ];
        candidates.into_iter().flatten().find(|path| path.is_file())
    }

    fn installed_media_tool(name: &str) -> Option<PathBuf> {
        std::env::var_os("LOCALAPPDATA").map(|local| {
            PathBuf::from(local)
                .join(r"Programs\NoiseToggle Clip Studio\media")
                .join(name)
        })
    }

    #[test]
    fn probe_and_offset_skip_without_media_tools() {
        let (Some(ffprobe), Some(ffmpeg)) = (ffprobe_path(), ffmpeg_path()) else {
            eprintln!("skipping: ffprobe/ffmpeg not available");
            return;
        };
        let temp = tempfile::tempdir().unwrap();
        let video = temp.path().join("clip.mp4");
        let audio = temp.path().join("clip.m4a");
        let status = crate::media_process::media_command(&ffmpeg)
            .args(["-v", "error", "-y"])
            .args(["-f", "lavfi", "-i", "color=c=black:s=160x120:r=30:d=2"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=2"])
            .args(["-c:v", "mpeg4", "-c:a", "aac", "-shortest"])
            .arg(&video)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg failed to build test video");
        let status = crate::media_process::media_command(&ffmpeg)
            .args(["-v", "error", "-y"])
            .args(["-f", "lavfi", "-i", "sine=frequency=880:duration=2"])
            .args(["-c:a", "aac", "-b:a", "128k"])
            .arg(&audio)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg failed to build test audio");

        let companion = probe_companion(&audio, Some(&ffprobe)).unwrap();
        assert!(companion.duration_ms >= 1_900);
        assert_eq!(companion.channels, 1);
        assert!(companion.sample_rate > 0);

        let offset = estimate_offset_ms(&video, &audio, &ffprobe).unwrap();
        assert!(
            offset.abs() <= 50,
            "aligned fixtures should not report a large offset, got {offset}"
        );

        std::thread::sleep(Duration::from_millis(5));
        match find_companion_audio(&video, 2_000, Some(&ffprobe)) {
            CompanionMatch::Found(found) => assert_eq!(found.path, audio),
            other => panic!("expected Found with ffprobe, got {other:?}"),
        }
    }
}
