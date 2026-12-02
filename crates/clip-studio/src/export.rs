//! Frame-accurate FFmpeg export for NoiseToggle Clip Studio.
//!
//! The module deliberately owns process construction and output safety. The
//! editor owns edit decisions in [Project], and hardware discovery owns the
//! verified encoder selection. Export accepts a concrete [SelectedEncoder],
//! so no encoder is advertised merely because FFmpeg lists its name.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::companion_audio::{COMPANION_TRACK_ID_BASE, CompanionAudio};
use crate::hardware::{Backend, Codec, Quality, SelectedEncoder, encoder_arguments};
use crate::library::{self, MediaInfo};
use crate::project::{
    AudioClip, AudioTrackSettings, BlurRegion, EffectiveAudioSource, FitMode, Project, Segment,
    SegmentSolo, TextOverlay, effective_clip_gain, effective_segment_sources,
};
use crate::text_render;

const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(50);
const PROCESS_DETAIL_LIMIT: usize = 16 * 1024;
const PROBE_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const MAX_BLUR_RADIUS: u32 = 200;

#[cfg(windows)]
use std::os::windows::io::AsRawHandle;

use crate::media_process::media_command;

/// Built-in output shapes. Custom uses the explicit width, height and rate in
/// [ExportSettings], falling back to the first source when a value is absent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportPreset {
    #[default]
    Original,
    P1440p60,
    P1440p30,
    P1080p60,
    P1080p30,
    P720p60,
    P720p30,
    Custom,
}

impl ExportPreset {
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Original => "Original quality",
            Self::P1440p60 => "1440p 60 FPS",
            Self::P1440p30 => "1440p 30 FPS",
            Self::P1080p60 => "1080p 60 FPS",
            Self::P1080p30 => "1080p 30 FPS",
            Self::P720p60 => "720p 60 FPS",
            Self::P720p30 => "720p 30 FPS",
            Self::Custom => "Custom",
        }
    }

    pub fn standard_dimensions(self) -> Option<(u32, u32, f64)> {
        match self {
            Self::P1440p60 => Some((2_560, 1_440, 60.0)),
            Self::P1440p30 => Some((2_560, 1_440, 30.0)),
            Self::P1080p60 => Some((1_920, 1_080, 60.0)),
            Self::P1080p30 => Some((1_920, 1_080, 30.0)),
            Self::P720p60 => Some((1_280, 720, 60.0)),
            Self::P720p30 => Some((1_280, 720, 30.0)),
            Self::Original | Self::Custom => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputContainer {
    #[default]
    Mp4,
    Matroska,
}

impl OutputContainer {
    fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Matroska => "mkv",
        }
    }

    fn format_name(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Matroska => "matroska",
        }
    }
}

/// HDR is an explicit decision. Tone mapping is applied only to HDR sources,
/// while ordinary SDR sources keep a tagged BT.709 path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HdrMode {
    #[default]
    ToneMapSdr,
    Preserve,
}

/// Auto skips an unchanged original, then attempts a verified keyframe-only
/// stream copy before frame-accurate reencoding. The explicit modes make that
/// distinction visible to callers and never silently downgrade exact cuts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CutMode {
    #[default]
    Auto,
    KeyframeCopy,
    Reencode,
}

/// Serializable output choices. encoder comes from the hardware capability
/// catalog. fallback_encoder is retried only when the primary encode fails or
/// its finalized candidate fails validation; cancellation never triggers it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportSettings {
    pub destination: PathBuf,
    pub preset: ExportPreset,
    pub codec: Codec,
    pub quality: Quality,
    pub encoder: Option<SelectedEncoder>,
    pub fallback_encoder: Option<SelectedEncoder>,
    pub container: OutputContainer,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub audio_bitrate_kbps: u32,
    pub hdr: HdrMode,
    pub allow_upscale: bool,
    pub allow_frame_duplication: bool,
    pub cut_mode: CutMode,
    /// Local exports must materialize the chosen destination even when the input is unchanged.
    #[serde(default)]
    pub require_output_file: bool,
}

impl Default for ExportSettings {
    fn default() -> Self {
        Self {
            destination: PathBuf::new(),
            preset: ExportPreset::Original,
            codec: Codec::H264,
            quality: Quality::Balanced,
            encoder: None,
            fallback_encoder: None,
            container: OutputContainer::Mp4,
            width: None,
            height: None,
            fps: None,
            audio_bitrate_kbps: 192,
            hdr: HdrMode::ToneMapSdr,
            allow_upscale: false,
            allow_frame_duplication: false,
            cut_mode: CutMode::Auto,
            require_output_file: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportMediaMode {
    /// No output copy was made. The caller may upload the source directly.
    Original,
    /// Video and audio packets were copied at verified keyframe boundaries.
    KeyframeStreamCopy,
    Reencoded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CutAccuracy {
    SourceFile,
    Keyframe,
    FrameAccurate,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ValidationReport {
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub video_codec: String,
    pub audio_streams: usize,
    pub decoded_cleanly: bool,
    pub variable_frame_rate: bool,
    pub color_transfer: Option<String>,
    pub color_primaries: Option<String>,
    pub color_space: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportOutcome {
    /// The original source for Original mode, otherwise the newly finalized
    /// destination. It is never an intermediate temporary path.
    pub output_path: PathBuf,
    pub media_mode: ExportMediaMode,
    pub accuracy: CutAccuracy,
    pub encoder: Option<String>,
    pub hardware_encoder: bool,
    pub used_software_fallback: bool,
    pub validation: ValidationReport,
    pub warnings: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportStage {
    Preparing,
    Copying,
    Rendering,
    Validating,
    Finalizing,
    Complete,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExportProgress {
    pub stage: ExportStage,
    pub completed_ms: u64,
    pub total_ms: u64,
    pub percent: f32,
    pub eta_ms: Option<u64>,
    pub message: String,
}

/// Executables used by [render_frame_at]. Keeping this explicit lets callers
/// use the same pinned media bundle as playback and export.
#[derive(Clone, Copy, Debug)]
pub struct FrameRenderTools<'a> {
    pub ffmpeg: &'a Path,
    pub ffprobe: &'a Path,
}

/// Cloneable cancellation signal suitable for a UI thread and a worker.
#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            bail!("Export cancelled")
        }
        Ok(())
    }
}

/// Source metadata is probed once per canonical source path. Keeping the
/// project and metadata together prevents a later UI edit from changing the
/// meaning of an already-started job.
#[derive(Debug)]
pub struct PreparedExport {
    project: Project,
    sources: BTreeMap<PathBuf, MediaInfo>,
    source_timing: BTreeMap<PathBuf, SourceTiming>,
    segment_timing: Vec<SegmentTiming>,
}

impl PreparedExport {
    pub fn project(&self) -> &Project {
        &self.project
    }

    pub fn source(&self, path: &Path) -> Option<&MediaInfo> {
        self.sources.get(path)
    }
}

/// Probes every distinct source with the library's FFprobe parser. Relative,
/// short-name and symlink paths are folded to one canonical entry.
pub fn prepare(project: &Project, ffprobe: &Path) -> Result<PreparedExport> {
    ensure!(
        !project.segments.is_empty(),
        "the project has no source segments"
    );
    project.validate().context("Validate the export project")?;
    ensure!(
        ffprobe.is_file(),
        "FFprobe does not exist at {}",
        ffprobe.display()
    );

    let mut project = project.clone();
    let mut sources = BTreeMap::new();
    let mut source_timing = BTreeMap::new();
    let mut segment_timing = Vec::with_capacity(project.segments.len());
    for (index, segment) in project.segments.iter_mut().enumerate() {
        let canonical = segment
            .path
            .canonicalize()
            .with_context(|| format!("Resolve source segment {index}"))?;
        ensure!(
            canonical.is_file(),
            "source segment {index} is not a regular file: {}",
            canonical.display()
        );
        if !sources.contains_key(&canonical) {
            let info = library::probe(ffprobe, &canonical)
                .with_context(|| format!("Probe source {}", canonical.display()))?;
            validate_probed_source(index, &info)?;
            sources.insert(canonical.clone(), info);
            source_timing.insert(
                canonical.clone(),
                probe_source_timing(ffprobe, &canonical)
                    .with_context(|| format!("Probe stream timing for {}", canonical.display()))?,
            );
        }
        let timing = source_timing
            .get(&canonical)
            .with_context(|| format!("Source timing is missing for segment {index}"))?;
        let edge = first_video_frame_after(
            ffprobe,
            &canonical,
            timing.video_start_seconds,
            segment.start_ms,
            segment.end_ms,
        )
        .with_context(|| format!("Find the first encoded frame in segment {index}"))?;
        let native_timing = if segment.end_ms > segment.start_ms {
            native_segment_duration(
                ffprobe,
                &canonical,
                timing.video_start_seconds,
                segment.start_ms,
                segment.end_ms,
                edge,
                segment.speed,
                sources.get(&canonical).map(|info| info.fps).unwrap_or(30.0),
            )?
        } else {
            None
        };
        let (native_duration, native_frames) = match native_timing {
            Some((duration, frames)) => (Some(duration), Some(frames)),
            None => (None, None),
        };
        segment_timing.push(SegmentTiming {
            first_frame_seconds: edge,
            native_duration_seconds: native_duration,
            native_frames,
        });
        segment.path = canonical;
    }
    Ok(PreparedExport {
        project,
        sources,
        source_timing,
        segment_timing,
    })
}

#[derive(Clone, Debug)]
struct SourceTiming {
    video_start_seconds: f64,
    audio_start_seconds: BTreeMap<u32, f64>,
}

#[derive(Clone, Copy, Debug)]
struct SegmentTiming {
    /// Source-relative presentation time of the first video frame selected by
    /// the segment cut. FFmpeg's input seek starts here so MPEG audio priming
    /// samples before that frame cannot become one frame ahead of the picture.
    first_frame_seconds: f64,
    /// Duration of the selected VFR frames after playback-speed adjustment.
    /// This is absent for CFR output, whose duration follows its output grid.
    native_duration_seconds: Option<f64>,
    /// Exact number of selected native frames (1:1, speed 1 only). `end_frame`
    /// cuts use it so a frame timestamped a few microseconds before the cut
    /// cannot add a boundary frame.
    native_frames: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct TimingProbe {
    streams: Vec<TimingStream>,
}

#[derive(Debug, Deserialize)]
struct TimingStream {
    index: u32,
    codec_type: Option<String>,
    start_time: Option<String>,
}

fn probe_source_timing(ffprobe: &Path, source: &Path) -> Result<SourceTiming> {
    let mut command = media_command(ffprobe);
    command
        .args(["-v", "error", "-show_entries"])
        .arg("stream=index,codec_type,start_time")
        .args(["-of", "json", "-i"])
        .arg(source);
    let output = command
        .output()
        .with_context(|| format!("Run FFprobe timing query for {}", source.display()))?;
    ensure!(
        output.status.success(),
        "FFprobe timing query failed for {}: {}",
        source.display(),
        output_tail(&output.stderr)
    );
    ensure!(
        output.stdout.len() <= PROBE_OUTPUT_LIMIT,
        "FFprobe timing output is unexpectedly large"
    );
    let probe: TimingProbe =
        serde_json::from_slice(&output.stdout).context("Decode FFprobe stream timing")?;
    let video = probe
        .streams
        .iter()
        .find(|stream| stream.codec_type.as_deref() == Some("video"))
        .context("Source has no video timing stream")?;
    let stream_video_start = video
        .start_time
        .as_deref()
        .and_then(parse_time)
        .unwrap_or(0.0);
    // Some containers (notably stream-copied trims with an edit list) report a
    // stream `start_time` that precedes the first decodable video frame. Anchor
    // the source timeline on the real first frame so a requested segment keeps
    // its full length instead of losing that lead-in from every segment.
    let first_frame = probe_frame_times(ffprobe, source, stream_video_start.max(0.0), 4.0)
        .ok()
        .and_then(|times| times.first().copied())
        .filter(|time| time.is_finite());
    let video_start_seconds =
        first_frame.map_or(stream_video_start, |first| first.max(stream_video_start));
    let audio_start_seconds = probe
        .streams
        .iter()
        .filter(|stream| stream.codec_type.as_deref() == Some("audio"))
        .enumerate()
        .map(|(index, stream)| {
            let start = stream
                .start_time
                .as_deref()
                .and_then(parse_time)
                .unwrap_or(video_start_seconds);
            (index as u32, start)
        })
        .collect();
    let _ = video.index;
    Ok(SourceTiming {
        video_start_seconds,
        audio_start_seconds,
    })
}

fn parse_time(value: &str) -> Option<f64> {
    value
        .parse::<f64>()
        .ok()
        .filter(|seconds| seconds.is_finite())
}

fn probe_frame_times(
    ffprobe: &Path,
    source: &Path,
    begin_seconds: f64,
    window_seconds: f64,
) -> Result<Vec<f64>> {
    let mut command = media_command(ffprobe);
    command
        .args(["-v", "error", "-select_streams", "v:0"])
        .arg("-read_intervals")
        .arg(format!("{begin_seconds:.6}%+{window_seconds:.6}"))
        .args([
            "-show_entries",
            "frame=best_effort_timestamp_time",
            "-of",
            "csv=p=0",
        ])
        .arg(source);
    let output = command
        .output()
        .with_context(|| format!("Read frame times from {}", source.display()))?;
    ensure!(
        output.status.success(),
        "FFprobe frame timing failed for {}: {}",
        source.display(),
        output_tail(&output.stderr)
    );
    ensure!(
        output.stdout.len() <= PROBE_OUTPUT_LIMIT,
        "FFprobe frame timing output is unexpectedly large"
    );
    let mut times = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().trim_end_matches(',').parse::<f64>().ok())
        .filter(|time| time.is_finite())
        .collect::<Vec<_>>();
    times.sort_by(|left, right| left.total_cmp(right));
    times.dedup_by(|left, right| (*left - *right).abs() < 0.000_000_5);
    Ok(times)
}

/// Timestamp tolerance for assigning a frame to a native-timing cut.
///
/// Container timestamps are quantized (MP4 uses a 1/90000 s clock, ~11 µs, and
/// several ticks can be lost), so the frame whose ideal position is exactly the
/// cut may be stored a few microseconds before it. 1 ms absorbs that rounding
/// without swallowing a genuine preceding frame: it is well under half a frame
/// at every supported rate (<=240 fps) and ~90x one MP4 tick.
const CUT_EDGE_TOLERANCE_SECONDS: f64 = 0.001;

fn first_video_frame_after(
    ffprobe: &Path,
    source: &Path,
    video_start_seconds: f64,
    start_ms: u64,
    end_ms: u64,
) -> Result<f64> {
    let requested = video_start_seconds + start_ms as f64 / 1_000.0;
    let times = probe_frame_times(ffprobe, source, requested, 4.0)?;
    let selected = times
        .into_iter()
        .find(|time| *time + CUT_EDGE_TOLERANCE_SECONDS >= requested)
        .with_context(|| {
            format!(
                "no decoded video frame was found at or after {:.3} ms",
                start_ms
            )
        })?;
    let edge = (selected - video_start_seconds).max(0.0);
    ensure!(
        edge * 1_000.0 < end_ms as f64,
        "the selected segment ends before its first video frame"
    );
    Ok(edge)
}

#[allow(clippy::too_many_arguments)]
fn native_segment_duration(
    ffprobe: &Path,
    source: &Path,
    video_start_seconds: f64,
    start_ms: u64,
    end_ms: u64,
    first_frame_seconds: f64,
    speed: f64,
    source_fps: f64,
) -> Result<Option<(f64, u32)>> {
    // This value is consumed only when Original preset disables the fps
    // filter. Probing it for every input keeps PreparedExport independent of
    // the live project after a job has started.
    let requested_start = video_start_seconds + start_ms as f64 / 1_000.0;
    let requested_end = video_start_seconds + end_ms as f64 / 1_000.0;
    // Probe the whole requested range: the exact native frame count is needed
    // to cut by `end_frame`, and a tail-only window cannot count the frames
    // before it. The window still ends at the requested cut, so the Round 2
    // duration guarantee (measure from the first frame to the end of the last
    // selected frame) holds for any segment length.
    let begin = requested_start;
    let window = (requested_end - begin).max(0.0) + 0.5;
    let times = probe_frame_times(ffprobe, source, begin, window)?;
    let duration = native_duration_from_frame_times(
        &times,
        requested_start,
        requested_end,
        video_start_seconds + first_frame_seconds,
        speed,
        source_fps,
    );
    Ok(duration.map(|duration| {
        let frames = native_selected_frames(&times, requested_start, requested_end)
            .len()
            .try_into()
            .unwrap_or(u32::MAX);
        (duration, frames)
    }))
}

/// Frames that belong to a native-timing cut. A frame is selected when its
/// presentation time shifted by [`CUT_EDGE_TOLERANCE_SECONDS`] lies in
/// `[start, end)`. The shift lets the frame whose ideal position is the cut
/// (but whose container timestamp rounded slightly early) join the segment it
/// starts instead of extending the previous one.
fn native_selected_frames(times: &[f64], requested_start: f64, requested_end: f64) -> Vec<f64> {
    // A frame within the tolerance before the cut is the next segment's first
    // frame when a following frame exists at/after the cut (its container
    // timestamp rounded early). If nothing exists at/after the cut this is the
    // end of the source, so the frame is the genuinely last frame and must be
    // kept to preserve a full recording's native length.
    let has_frame_after_end = times.iter().any(|time| *time >= requested_end);
    times
        .iter()
        .copied()
        .filter(|time| {
            let after_start = *time + CUT_EDGE_TOLERANCE_SECONDS >= requested_start;
            let near_end = *time + CUT_EDGE_TOLERANCE_SECONDS >= requested_end;
            let before_end = if near_end {
                *time < requested_end && !has_frame_after_end
            } else {
                true
            };
            after_start && before_end
        })
        .collect()
}

/// Tail-window duration of a native-timing segment. `times` holds the decoded
/// frame presentation times around the requested cut (sorted, deduplicated);
/// `first_frame` is the absolute presentation time of the segment's first
/// encoded frame. The last frame starts before `requested_end` and extends for
/// one frame interval, so the rendered span runs from the known first frame to
/// the end of that trailing frame.
fn native_duration_from_frame_times(
    times: &[f64],
    requested_start: f64,
    requested_end: f64,
    first_frame: f64,
    speed: f64,
    source_fps: f64,
) -> Option<f64> {
    let selected = native_selected_frames(times, requested_start, requested_end);
    let &last = selected.last()?;
    let last_interval = selected
        .len()
        .checked_sub(2)
        .map(|index| last - selected[index])
        .filter(|duration| *duration > 0.0)
        .unwrap_or(1.0 / source_fps.max(1.0));
    Some(((last + last_interval - first_frame) / speed).max(0.001))
}

fn validate_probed_source(index: usize, info: &MediaInfo) -> Result<()> {
    ensure!(
        info.duration_ms > 0,
        "source segment {index} has no usable duration"
    );
    ensure!(
        info.width > 0 && info.height > 0,
        "source segment {index} has no usable video dimensions"
    );
    ensure!(
        info.fps.is_finite() && info.fps > 0.0,
        "source segment {index} has no usable frame rate"
    );
    ensure!(
        !info.video_codec.trim().is_empty(),
        "source segment {index} has no video codec"
    );
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ColorContract {
    transfer: String,
    primaries: String,
    space: String,
}

#[derive(Clone, Debug)]
struct OutputShape {
    width: u32,
    height: u32,
    fps: f64,
    hdr: bool,
    native_frame_timing: bool,
    color: Option<ColorContract>,
}

#[derive(Clone, Copy)]
struct ExportExecutables<'a> {
    ffmpeg: &'a Path,
    ffprobe: &'a Path,
}

/// Synchronous worker entry point. Put this call on the export queue thread;
/// neither source probing nor FFmpeg runs on the UI thread.
pub fn export(
    project: &Project,
    settings: &ExportSettings,
    ffmpeg: &Path,
    ffprobe: &Path,
    cancel: &CancellationToken,
    mut progress: impl FnMut(ExportProgress),
) -> Result<ExportOutcome> {
    cancel.check()?;
    report(
        &mut progress,
        ExportStage::Preparing,
        0,
        project.duration_ms(),
        "Probing source media",
    );
    let prepared = prepare(project, ffprobe)?;
    cancel.check()?;
    export_prepared(&prepared, settings, ffmpeg, ffprobe, cancel, &mut progress)
}

/// Export using a previously prepared source snapshot.
pub fn export_prepared(
    prepared: &PreparedExport,
    settings: &ExportSettings,
    ffmpeg: &Path,
    ffprobe: &Path,
    cancel: &CancellationToken,
    progress: &mut impl FnMut(ExportProgress),
) -> Result<ExportOutcome> {
    cancel.check()?;
    ensure!(
        !settings.destination.as_os_str().is_empty(),
        "Choose an output filename"
    );
    ensure!(
        ffmpeg.is_file(),
        "FFmpeg does not exist at {}",
        ffmpeg.display()
    );
    ensure!(
        ffprobe.is_file(),
        "FFprobe does not exist at {}",
        ffprobe.display()
    );
    validate_settings(settings)?;

    let project = &prepared.project;
    let shape = resolve_output_shape(project, &prepared.sources, settings)?;
    validate_source_intervals(project, &prepared.sources)?;
    validate_companion_files(project)?;
    validate_destination(&settings.destination, project)?;
    validate_output_extension(&settings.destination, settings.container)?;

    let mut warnings = compatibility_warnings(settings, &shape);
    let executables = ExportExecutables { ffmpeg, ffprobe };

    if can_use_original(project, &prepared.sources, settings, &shape) {
        let source = project.segments[0].path.clone();
        let validation = probe_validation(
            ffprobe,
            &source,
            &shape,
            prepared.sources.get(&source).map(|info| info.duration_ms),
            None,
            cancel,
        )?;
        warnings.push(
            "No export copy was created; the unchanged source recording will be used directly."
                .to_owned(),
        );
        report(
            progress,
            ExportStage::Complete,
            project.duration_ms(),
            project.duration_ms(),
            "Original recording selected",
        );
        return Ok(ExportOutcome {
            output_path: source,
            media_mode: ExportMediaMode::Original,
            accuracy: CutAccuracy::SourceFile,
            encoder: None,
            hardware_encoder: false,
            used_software_fallback: false,
            validation,
            warnings,
        });
    }

    if should_copy_keyframes(settings) {
        match keyframe_copy_eligibility(
            project,
            &prepared.sources,
            settings,
            &shape,
            ffprobe,
            cancel,
        )? {
            Some(reason) if settings.cut_mode == CutMode::KeyframeCopy => {
                bail!("A verified keyframe copy is not possible for this edit: {reason}")
            }
            Some(_) => {}
            None => {
                // A companion microphone cannot ride a pure stream copy, but
                // the video can still be copied: only audio is re-encoded.
                let copied = if project_has_companion_tracks(project) {
                    stream_copy_keyframed_audio_mix(
                        prepared,
                        settings,
                        executables,
                        &shape,
                        cancel,
                        progress,
                        warnings.clone(),
                    )
                } else {
                    stream_copy_keyframed(
                        project,
                        settings,
                        executables,
                        &shape,
                        cancel,
                        progress,
                        warnings.clone(),
                    )
                };
                match copied {
                    Ok(mut copied) => {
                        copied.warnings.push(
                            "Video and audio were stream-copied at verified keyframes; the cuts are keyframe-accurate rather than frame-accurate."
                                .to_owned(),
                        );
                        return Ok(copied);
                    }
                    Err(error) if settings.cut_mode == CutMode::Auto && !cancel.is_cancelled() => {
                        warnings.push(format!(
                            "The verified keyframe copy could not be finalized; falling back to a frame-accurate reencode: {error:#}"
                        ));
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }

    reencode(
        prepared,
        settings,
        executables,
        &shape,
        cancel,
        progress,
        warnings,
    )
}

/// A ready-to-run FFmpeg job that republishes an original recording with its
/// separate microphone file.
#[derive(Clone, Debug)]
pub struct CombinedOriginalJob {
    /// Final output file.
    pub destination: PathBuf,
    /// Stream-copied video input.
    pub video: PathBuf,
    /// Companion microphone input.
    pub companion: PathBuf,
    /// Complete FFmpeg argument list (the executable is supplied separately).
    pub arguments: Vec<String>,
}

impl CombinedOriginalJob {
    /// Appends this job's arguments to `command`.
    pub fn apply(&self, command: &mut Command) {
        command.args(&self.arguments);
    }

    /// Runs FFmpeg synchronously and returns the output path.
    pub fn run(&self, ffmpeg: &Path) -> Result<PathBuf> {
        let mut command = media_command(ffmpeg);
        self.apply(&mut command);
        let output = command
            .output()
            .context("Run FFmpeg original + microphone job")?;
        ensure!(
            output.status.success(),
            "FFmpeg could not create {}: {}",
            self.destination.display(),
            output_tail(&output.stderr)
        );
        Ok(self.destination.clone())
    }
}

/// Builds the "upload original with microphone" job for an unedited recording.
///
/// Video is stream-copied. Audio layout, in output order:
/// 1. `All audio` (default): embedded desktop audio mixed with the companion
///    microphone into one AAC track.
/// 2. `Microphone`: the companion as its own AAC track.
/// 3. Every original embedded audio track, copied untouched after it.
///
/// A single AAC track cannot also keep the embedded tracks separate, so the
/// mix exists beside them and is marked as the default. Only the first embedded
/// audio stream joins the mix; use [`combined_original_job_with_streams`] when
/// the recording carries several desktop streams that must all be included.
pub fn combined_original_job(
    video: &Path,
    companion: &CompanionAudio,
    out: &Path,
) -> Result<CombinedOriginalJob> {
    combined_original_job_with_streams(video, companion, out, &[0])
}

/// [`combined_original_job`] with an explicit list of embedded audio stream
/// ordinals (0-based, `ffprobe` order) that are summed into `All audio`.
pub fn combined_original_job_with_streams(
    video: &Path,
    companion: &CompanionAudio,
    out: &Path,
    embedded_streams: &[u32],
) -> Result<CombinedOriginalJob> {
    ensure!(video.is_file(), "video does not exist: {}", video.display());
    ensure!(
        companion.path.is_file(),
        "companion audio does not exist: {}",
        companion.path.display()
    );
    ensure!(
        out.extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("mp4")),
        "the combined original job writes MP4"
    );
    let parent = out
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure!(
        parent.is_dir(),
        "the output directory does not exist: {}",
        parent.display()
    );

    // Sum every requested desktop stream, then the microphone, without amix's
    // default -6 dB normalisation. The mix length follows the longer input;
    // the video stream still defines playback length.
    //
    // The companion's first sample sits `offset_ms` from the video's first
    // frame: a positive offset delays it, a negative one skips its head.
    let mut mic_filters = vec![
        "aresample=48000".to_owned(),
        "aformat=channel_layouts=stereo".to_owned(),
    ];
    if companion.offset_ms > 0 {
        mic_filters.push(format!("adelay={}:all=1", companion.offset_ms));
    } else if companion.offset_ms < 0 {
        mic_filters.push(format!(
            "atrim=start={:.9}",
            (-companion.offset_ms) as f64 / 1_000.0
        ));
        mic_filters.push("asetpts=PTS-STARTPTS".to_owned());
    }
    let mic_chain = format!("[1:a:0]{}[mic]", mic_filters.join(","));

    let mut graph = Vec::new();
    if embedded_streams.is_empty() {
        // No embedded audio at all: the microphone is the whole program.
        graph.push(format!(
            "[1:a:0]{},alimiter=limit=0.95:level=false:latency=1[mix]",
            mic_filters.join(",")
        ));
    } else {
        let mut labels = String::new();
        for ordinal in embedded_streams {
            labels.push_str(&format!("[0:a:{ordinal}]"));
        }
        if embedded_streams.len() == 1 {
            graph.push(format!(
                "{labels}aresample=48000,aformat=channel_layouts=stereo[desk]"
            ));
        } else {
            graph.push(format!(
                "{labels}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0,aresample=48000,aformat=channel_layouts=stereo[desk]",
                embedded_streams.len()
            ));
        }
        graph.push(mic_chain);
        graph.push(
            "[desk][mic]amix=inputs=2:duration=longest:dropout_transition=0:normalize=0,alimiter=limit=0.95:level=false:latency=1[mix]"
                .to_owned(),
        );
    }

    let video_path = std::path::absolute(video).unwrap_or_else(|_| video.to_path_buf());
    let companion_path =
        std::path::absolute(&companion.path).unwrap_or_else(|_| companion.path.clone());
    let arguments = vec![
        "-hide_banner".to_owned(),
        "-nostdin".to_owned(),
        "-y".to_owned(),
        "-i".to_owned(),
        video_path.to_string_lossy().into_owned(),
        "-i".to_owned(),
        companion_path.to_string_lossy().into_owned(),
        "-filter_complex".to_owned(),
        graph.join(";"),
        "-map".to_owned(),
        "0:v:0".to_owned(),
        "-map".to_owned(),
        "[mix]".to_owned(),
        "-map".to_owned(),
        "1:a:0".to_owned(),
        "-map".to_owned(),
        "0:a".to_owned(),
        "-c:v".to_owned(),
        "copy".to_owned(),
        // Output audio stream 0 is the mix, stream 1 the separate microphone;
        // every mapped original stream after them stays copied.
        "-c:a".to_owned(),
        "copy".to_owned(),
        "-c:a:0".to_owned(),
        "aac".to_owned(),
        "-c:a:1".to_owned(),
        "aac".to_owned(),
        "-b:a:0".to_owned(),
        "192k".to_owned(),
        "-b:a:1".to_owned(),
        "192k".to_owned(),
        "-ar".to_owned(),
        "48000".to_owned(),
        "-ac".to_owned(),
        "2".to_owned(),
        "-metadata:s:a:0".to_owned(),
        "title=All audio".to_owned(),
        "-metadata:s:a:1".to_owned(),
        "title=Microphone".to_owned(),
        "-disposition:a".to_owned(),
        "0".to_owned(),
        "-disposition:a:0".to_owned(),
        "default".to_owned(),
        "-movflags".to_owned(),
        "+faststart".to_owned(),
        "-nostats".to_owned(),
        "-loglevel".to_owned(),
        "error".to_owned(),
        out.to_string_lossy().into_owned(),
    ];

    Ok(CombinedOriginalJob {
        destination: out.to_path_buf(),
        video: video.to_path_buf(),
        companion: companion.path.clone(),
        arguments,
    })
}

/// Returns one lossless PNG frame rendered through the export filter graph.
///
/// Only the source segment containing `timeline_ms` is decoded. The shared
/// visual filters, tone mapping, crop/scale, fades, blur regions and text
/// overlays are applied with their global timeline timestamps, so editor
/// review sees the same composition as the final export without rendering the
/// complete timeline.
pub fn render_frame_at(
    project: &Project,
    settings: &ExportSettings,
    timeline_ms: u64,
    tools: FrameRenderTools<'_>,
    cancel: &CancellationToken,
) -> Result<Vec<u8>> {
    cancel.check()?;
    ensure!(tools.ffmpeg.is_file(), "FFmpeg does not exist");
    ensure!(tools.ffprobe.is_file(), "FFprobe does not exist");
    validate_settings(settings)?;
    let duration = project.duration_ms();
    ensure!(duration > 0, "the project has no renderable duration");
    let review_ms = timeline_ms.min(duration.saturating_sub(1));
    let prepared = prepare(project, tools.ffprobe)?;
    cancel.check()?;
    let shape = resolve_output_shape(&prepared.project, &prepared.sources, settings)?;
    validate_source_intervals(&prepared.project, &prepared.sources)?;
    let temporary = tempfile::tempdir().context("Create temporary frame render directory")?;
    let position = prepared.project.timeline_position(review_ms);
    if position.is_none() {
        ensure!(
            prepared.project.timeline_map().gap_at(review_ms).is_some(),
            "timeline position is outside the project"
        );
        return render_gap_frame(
            &prepared,
            &shape,
            review_ms,
            tools,
            cancel,
            temporary.path(),
        );
    }
    let position = position.expect("checked above");
    let info = prepared
        .sources
        .get(&prepared.project.segments[position.segment_index].path)
        .context("source metadata is missing")?;
    let segment = &prepared.project.segments[position.segment_index];
    let segment_start_ms = review_ms.saturating_sub(position.local_timeline_ms);

    let mut chain = vec!["setpts=PTS-STARTPTS".to_owned()];
    chain.extend(visual_filters(segment, info, settings, &shape));
    chain.push(format!(
        "setpts=PTS-STARTPTS+{:.9}/TB",
        review_ms as f64 / 1_000.0
    ));
    let segment_duration_ms = segment.timeline_duration_ms();
    if segment.video_fade_in_ms > 0 && segment.video_fade_in_ms < segment_duration_ms {
        chain.push(format!(
            "fade=t=in:st={}:d={}",
            seconds(segment_start_ms),
            seconds(segment.video_fade_in_ms)
        ));
    }
    if segment.video_fade_out_ms > 0 && segment.video_fade_out_ms < segment_duration_ms {
        chain.push(format!(
            "fade=t=out:st={}:d={}",
            seconds(
                segment_start_ms
                    .saturating_add(segment_duration_ms)
                    .saturating_sub(segment.video_fade_out_ms)
            ),
            seconds(segment.video_fade_out_ms)
        ));
    }

    let mut graph = vec![format!("[0:v:0]{}[frame_source]", chain.join(","))];
    let mut current = "frame_source".to_owned();
    for (index, region) in prepared.project.blur_regions.iter().enumerate() {
        if region.is_active_at(review_ms) {
            current = add_blur_filter(&mut graph, &current, region, &shape, duration, index)?;
        }
    }
    current = add_ass_text_filter(
        &mut graph,
        &current,
        &prepared.project.overlays,
        &shape,
        duration,
        temporary.path(),
    )?;
    graph.push(format!(
        "[{current}]format={}[frame_out]",
        if shape.hdr { "yuv420p10le" } else { "yuv420p" }
    ));
    let script = temporary.path().join("frame-filters.txt");
    fs::write(&script, graph.join(";\n")).context("Write frame filter graph")?;

    let mut command = media_command(tools.ffmpeg);
    command.current_dir(temporary.path());
    command
        .args(["-hide_banner", "-nostdin", "-v", "error"])
        .arg("-ss")
        .arg(format!("{:.9}", position.source_ms as f64 / 1_000.0))
        .arg("-i")
        .arg(&segment.path)
        .arg("-filter_complex_script")
        .arg(&script)
        .args([
            "-map",
            "[frame_out]",
            "-frames:v",
            "1",
            "-an",
            "-c:v",
            "png",
            "-f",
            "image2pipe",
            "pipe:1",
        ]);
    let output = command.output().context("Render export frame")?;
    cancel.check()?;
    ensure!(
        output.status.success(),
        "FFmpeg could not render the export frame: {}",
        output_tail(&output.stderr)
    );
    ensure!(
        output.stdout.starts_with(b"\x89PNG\r\n\x1a\n"),
        "FFmpeg returned an invalid PNG frame"
    );
    Ok(output.stdout)
}

/// Renders the black filler frame inside an explicit timeline gap, including
/// any blur or text that is active at that output timestamp.
fn render_gap_frame(
    prepared: &PreparedExport,
    shape: &OutputShape,
    review_ms: u64,
    tools: FrameRenderTools<'_>,
    cancel: &CancellationToken,
    temporary_directory: &Path,
) -> Result<Vec<u8>> {
    let duration = prepared.project.duration_ms();
    let mut graph = vec![format!(
        "color=c=black:s={}x{}:r={}:d=1[frame_source]",
        shape.width,
        shape.height,
        format_rate(shape.fps)
    )];
    let mut current = "frame_source".to_owned();
    for (index, region) in prepared.project.blur_regions.iter().enumerate() {
        if region.is_active_at(review_ms) {
            current = add_blur_filter(&mut graph, &current, region, shape, duration, index)?;
        }
    }
    current = add_ass_text_filter(
        &mut graph,
        &current,
        &prepared.project.overlays,
        shape,
        duration,
        temporary_directory,
    )?;
    graph.push(format!(
        "[{current}]format={}[frame_out]",
        if shape.hdr { "yuv420p10le" } else { "yuv420p" }
    ));
    let script = temporary_directory.join("gap-frame-filters.txt");
    fs::write(&script, graph.join(";\n")).context("Write gap frame filter graph")?;

    let mut command = media_command(tools.ffmpeg);
    command.current_dir(temporary_directory);
    command
        .args(["-hide_banner", "-nostdin", "-v", "error"])
        .arg("-filter_complex_script")
        .arg(&script)
        .args([
            "-map",
            "[frame_out]",
            "-frames:v",
            "1",
            "-an",
            "-c:v",
            "png",
            "-f",
            "image2pipe",
            "pipe:1",
        ]);
    let output = command.output().context("Render gap frame")?;
    cancel.check()?;
    ensure!(
        output.status.success(),
        "FFmpeg could not render the gap frame: {}",
        output_tail(&output.stderr)
    );
    ensure!(
        output.stdout.starts_with(b"\x89PNG\r\n\x1a\n"),
        "FFmpeg returned an invalid PNG frame"
    );
    Ok(output.stdout)
}

fn validate_settings(settings: &ExportSettings) -> Result<()> {
    ensure!(
        settings
            .width
            .is_none_or(|value| value > 0 && value <= 16_384),
        "custom width must be between 1 and 16384 pixels"
    );
    ensure!(
        settings
            .height
            .is_none_or(|value| value > 0 && value <= 16_384),
        "custom height must be between 1 and 16384 pixels"
    );
    ensure!(
        settings
            .fps
            .is_none_or(|value| value.is_finite() && value > 0.0 && value <= 1_000.0),
        "custom frame rate must be finite and between 0 and 1000"
    );
    ensure!(
        (16..=512).contains(&settings.audio_bitrate_kbps),
        "audio bitrate must be between 16 and 512 kbps"
    );
    if settings.preset == ExportPreset::Custom {
        ensure!(
            settings.width.is_some() || settings.height.is_some() || settings.fps.is_some(),
            "custom export needs at least one of width, height or frame rate"
        );
    }
    if let Some(encoder) = &settings.encoder {
        validate_selected_encoder(encoder, settings.codec)?;
    }
    if let Some(encoder) = &settings.fallback_encoder {
        validate_selected_encoder(encoder, settings.codec)?;
        ensure!(
            encoder.backend == Backend::Software,
            "the fallback encoder must be a verified software encoder"
        );
        if let Some(primary) = &settings.encoder {
            ensure!(
                !primary.encoder.eq_ignore_ascii_case(&encoder.encoder),
                "primary and fallback encoders must differ"
            );
        }
    }
    Ok(())
}

fn validate_selected_encoder(encoder: &SelectedEncoder, codec: Codec) -> Result<()> {
    ensure!(
        encoder.codec == codec,
        "selected encoder codec does not match settings"
    );
    ensure!(
        !encoder.encoder.is_empty()
            && encoder
                .encoder
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'),
        "encoder name contains unsupported characters"
    );
    validate_encoder_arguments(&encoder.arguments)
}

fn validate_encoder_arguments(arguments: &[String]) -> Result<()> {
    const RESERVED: &[&str] = &[
        "-i",
        "-f",
        "-map",
        "-map_metadata",
        "-map_chapters",
        "-filter",
        "-filter_complex",
        "-filter_script",
        "-filter_complex_script",
        "-vf",
        "-af",
        "-ss",
        "-to",
        "-t",
        "-y",
        "-n",
        "-progress",
        "-report",
        "-passlogfile",
        "-attach",
        "-shortest",
        "-vn",
        "-an",
        "-sn",
        "-dn",
        "-movflags",
        "-metadata",
        "-c",
        "-codec",
        "-c:a",
        "-codec:a",
    ];
    for argument in arguments {
        ensure!(
            !argument.as_bytes().contains(&0),
            "encoder arguments cannot contain NUL"
        );
        if argument.starts_with('-') {
            ensure!(
                !RESERVED.contains(&argument.as_str()),
                "encoder argument {argument} would change input, output or graph ownership"
            );
        }
    }
    Ok(())
}

fn resolve_output_shape(
    project: &Project,
    sources: &BTreeMap<PathBuf, MediaInfo>,
    settings: &ExportSettings,
) -> Result<OutputShape> {
    let first_info = sources
        .get(&project.segments[0].path)
        .context("first source metadata is missing")?;
    let (width, height, fps) =
        if let Some((width, height, fps)) = settings.preset.standard_dimensions() {
            (width, height, fps)
        } else {
            (
                settings.width.unwrap_or(first_info.display_width),
                settings.height.unwrap_or(first_info.display_height),
                settings.fps.unwrap_or_else(|| {
                    if project.segments[0].source_fps > 0.0 {
                        project.segments[0].source_fps
                    } else {
                        first_info.fps
                    }
                }),
            )
        };
    ensure!(
        width > 0 && height > 0 && fps.is_finite() && fps > 0.0,
        "resolved output dimensions and frame rate must be positive"
    );
    // Native frame timing follows the source frames one-for-one, so it is only
    // valid when every clip plays at 1x. Any slow-motion or fast-motion clip
    // falls back to the CFR grid at the output rate, which duplicates frames at
    // 0.25x and drops them at 4x instead of emitting a 4x/0.25x frame rate.
    // Mixed source frame rates need the same fallback: concatenating 30 fps and
    // 60 fps native-timed segments would otherwise claim one output rate while
    // carrying two different frame cadences, which drifts the combined length.
    let uniform_source_rate = sources
        .values()
        .all(|info| (info.fps - first_info.fps).abs() <= 0.01);
    let native_frame_timing = settings.preset == ExportPreset::Original
        && uniform_source_rate
        && project
            .segments
            .iter()
            .all(|segment| (segment.speed - 1.0).abs() <= f64::EPSILON);
    if !settings.allow_frame_duplication && !native_frame_timing {
        for segment in &project.segments {
            let info = sources
                .get(&segment.path)
                .context("source metadata is missing")?;
            ensure!(
                fps <= info.fps + 0.01,
                "{} FPS would duplicate frames from the {} FPS source; enable frame duplication explicitly",
                format_rate(fps),
                format_rate(info.fps)
            );
        }
    }
    let hdr = sources.values().any(|info| info.hdr);
    let color = if hdr && settings.hdr == HdrMode::Preserve {
        ensure!(
            sources.values().all(|info| info.hdr),
            "HDR preserve cannot combine HDR and SDR sources into one color timeline"
        );
        let mut contract: Option<ColorContract> = None;
        for info in sources.values().filter(|info| info.hdr) {
            let transfer = normalize_hdr_transfer(info.color.transfer.as_deref()).with_context(
                || "HDR preserve needs a recognized color transfer for every source",
            )?;
            let primaries = normalize_hdr_primaries(info.color.primaries.as_deref())?;
            let space = normalize_hdr_space(info.color.space.as_deref())?;
            let current = ColorContract {
                transfer,
                primaries,
                space,
            };
            if let Some(previous) = &contract {
                ensure!(
                    previous == &current,
                    "HDR preserve cannot combine different color transfer or primaries configurations ({} / {} / {} versus {} / {} / {})",
                    previous.transfer,
                    previous.primaries,
                    previous.space,
                    current.transfer,
                    current.primaries,
                    current.space
                );
            } else {
                contract = Some(current);
            }
        }
        contract
    } else if hdr {
        Some(ColorContract {
            transfer: "bt709".to_owned(),
            primaries: "bt709".to_owned(),
            space: "bt709".to_owned(),
        })
    } else {
        None
    };
    Ok(OutputShape {
        width: make_even(width),
        height: make_even(height),
        fps,
        hdr: hdr && settings.hdr == HdrMode::Preserve,
        native_frame_timing,
        color,
    })
}

fn normalize_hdr_transfer(value: Option<&str>) -> Result<String> {
    let value = value
        .context("HDR preserve requires color_transfer metadata")?
        .trim()
        .to_ascii_lowercase();
    match value.as_str() {
        "smpte2084" | "pq" => Ok("smpte2084".to_owned()),
        "arib-std-b67" | "hlg" => Ok("arib-std-b67".to_owned()),
        other => bail!("HDR preserve does not support color transfer {other}"),
    }
}

fn normalize_hdr_primaries(value: Option<&str>) -> Result<String> {
    let value = value
        .context("HDR preserve requires color_primaries metadata")?
        .trim()
        .to_ascii_lowercase();
    ensure!(
        value == "bt2020",
        "HDR preserve requires BT.2020 primaries, not {value}"
    );
    Ok(value)
}

fn normalize_hdr_space(value: Option<&str>) -> Result<String> {
    let value = value
        .context("HDR preserve requires color_space metadata")?
        .trim()
        .to_ascii_lowercase();
    ensure!(
        value == "bt2020nc",
        "HDR preserve requires BT.2020 non-constant-luminance color space, not {value}"
    );
    Ok(value)
}

fn make_even(value: u32) -> u32 {
    value.max(2) & !1
}

fn validate_source_intervals(
    project: &Project,
    sources: &BTreeMap<PathBuf, MediaInfo>,
) -> Result<()> {
    for (index, segment) in project.segments.iter().enumerate() {
        let info = sources
            .get(&segment.path)
            .with_context(|| format!("source metadata is missing for segment {index}"))?;
        ensure!(
            segment.start_ms < segment.end_ms,
            "segment {index} has an empty interval"
        );
        ensure!(
            segment.end_ms <= info.duration_ms.saturating_add(2),
            "segment {index} ends at {} ms beyond the probed source duration of {} ms",
            segment.end_ms,
            info.duration_ms
        );
    }
    Ok(())
}

fn validate_output_extension(path: &Path, container: OutputContainer) -> Result<()> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    let accepted = match container {
        OutputContainer::Mp4 => matches!(extension.to_ascii_lowercase().as_str(), "mp4" | "m4v"),
        OutputContainer::Matroska => extension.eq_ignore_ascii_case("mkv"),
    };
    ensure!(
        accepted,
        "output extension must be {} for the selected container",
        container.extension()
    );
    Ok(())
}

fn compatibility_warnings(settings: &ExportSettings, shape: &OutputShape) -> Vec<String> {
    let mut warnings = Vec::new();
    if settings.codec != Codec::H264 {
        warnings.push(format!(
            "{} may have limited playback support in browsers and player applications.",
            settings.codec.display_name()
        ));
    }
    if settings.allow_frame_duplication {
        warnings.push("Frame-rate conversion may duplicate source frames.".to_owned());
    }
    if settings.allow_upscale {
        warnings.push("Output scaling is allowed to enlarge lower-resolution sources.".to_owned());
    }
    if shape.hdr {
        warnings.push("The export preserves an HDR transfer and 10-bit video path.".to_owned());
    } else if settings.hdr == HdrMode::ToneMapSdr {
        warnings.push(
            "HDR sources are tone-mapped to BT.709 SDR for broad playback support.".to_owned(),
        );
    }
    warnings
}

fn can_use_original(
    project: &Project,
    sources: &BTreeMap<PathBuf, MediaInfo>,
    settings: &ExportSettings,
    shape: &OutputShape,
) -> bool {
    if settings.require_output_file
        || settings.cut_mode != CutMode::Auto
        || settings.container != OutputContainer::Mp4
        || project.segments.len() != 1
        // The source file has no companion audio: reusing it would drop the
        // separate microphone.
        || project_has_companion_tracks(project)
    {
        return false;
    }
    let segment = &project.segments[0];
    let Some(info) = sources.get(&segment.path) else {
        return false;
    };
    copy_edit_is_pristine(project, info)
        && segment.gap_before_ms == 0
        && segment.start_ms == 0
        && segment.end_ms.saturating_add(2) >= info.duration_ms
        && make_even(info.display_width) == shape.width
        && make_even(info.display_height) == shape.height
        && (info.fps - shape.fps).abs() <= 0.01
        && source_codec_matches(&info.video_codec, settings.codec)
        && (!info.hdr || settings.hdr == HdrMode::Preserve)
        && container_accepts_source(&segment.path, info)
}

fn source_codec_matches(probed: &str, codec: Codec) -> bool {
    probed.eq_ignore_ascii_case(codec.ffprobe_name())
}

fn container_accepts_source(path: &Path, info: &MediaInfo) -> bool {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    extension == "mp4"
        && matches!(
            info.video_codec.to_ascii_lowercase().as_str(),
            "h264" | "hevc" | "av1"
        )
        && uses_compatible_audio(info)
}

fn uses_compatible_audio(info: &MediaInfo) -> bool {
    info.audio_tracks
        .iter()
        .all(|track| track.codec.eq_ignore_ascii_case("aac"))
}

fn should_copy_keyframes(settings: &ExportSettings) -> bool {
    matches!(settings.cut_mode, CutMode::Auto | CutMode::KeyframeCopy)
}

fn keyframe_copy_eligibility(
    project: &Project,
    sources: &BTreeMap<PathBuf, MediaInfo>,
    settings: &ExportSettings,
    shape: &OutputShape,
    ffprobe: &Path,
    cancel: &CancellationToken,
) -> Result<Option<String>> {
    if project.segments.len() != 1 {
        return Ok(Some("stream-copy requires one source interval".to_owned()));
    }

    if settings.container != OutputContainer::Mp4 {
        return Ok(Some(
            "verified keyframe copy currently targets MP4".to_owned(),
        ));
    }
    let segment = &project.segments[0];
    let Some(info) = sources.get(&segment.path) else {
        return Ok(Some("source metadata is missing".to_owned()));
    };
    if !copy_edit_is_pristine(project, info) {
        return Ok(Some(
            "transforms, filters, fades, overlays, blur or audio mixing need reencoding".to_owned(),
        ));
    }
    if !uses_compatible_audio(info) {
        return Ok(Some(
            "the source audio needs AAC encoding for MP4".to_owned(),
        ));
    }
    if !source_codec_matches(&info.video_codec, settings.codec) {
        return Ok(Some(
            "the requested video codec differs from the source".to_owned(),
        ));
    }
    if make_even(info.display_width) != shape.width
        || make_even(info.display_height) != shape.height
    {
        return Ok(Some(
            "the requested resolution differs from the source".to_owned(),
        ));
    }
    if (info.fps - shape.fps).abs() > 0.01 {
        return Ok(Some(
            "the requested frame rate differs from the source".to_owned(),
        ));
    }
    if info.hdr && settings.hdr != HdrMode::Preserve {
        return Ok(Some("HDR tone mapping requires reencoding".to_owned()));
    }
    if segment.start_ms == 0 && segment.end_ms.saturating_add(2) >= info.duration_ms {
        return Ok(None);
    }
    let times = keyframe_times(ffprobe, &segment.path, cancel)?;
    if !keyframe_boundary(&times, segment.start_ms, info.duration_ms) {
        return Ok(Some(format!(
            "the start at {} ms is not a verified video keyframe",
            segment.start_ms
        )));
    }
    if !keyframe_boundary(&times, segment.end_ms, info.duration_ms) {
        return Ok(Some(format!(
            "the end at {} ms is not a verified video keyframe",
            segment.end_ms
        )));
    }
    Ok(None)
}

fn copy_edit_is_pristine(project: &Project, source: &MediaInfo) -> bool {
    !project.has_gaps()
        && project.overlays.is_empty()
        && project.blur_regions.is_empty()
        && !project.master_muted
        && (project.master_gain - 1.0).abs() <= f64::EPSILON
        && {
            let segment = &project.segments[0];
            // Companion tracks are not embedded streams and are mixed from
            // their own inputs; only embedded settings participate in the
            // pristine check.
            let embedded = segment
                .audio_tracks
                .iter()
                .filter(|track| track.companion.is_none())
                .collect::<Vec<_>>();
            (segment.speed - 1.0).abs() <= f64::EPSILON
                && segment.transform == crate::project::Transform::default()
                && segment.filters == crate::project::VideoFilters::default()
                && (embedded.is_empty()
                    || (embedded.len() == source.audio_tracks.len()
                        && source.audio_tracks.iter().all(|source_track| {
                            embedded.iter().any(|track| {
                                track.track_id == source_track.index
                                    && track.enabled
                                    && !track.muted
                                    && (track.gain - 1.0).abs() <= f64::EPSILON
                                    && track.pan.abs() <= f64::EPSILON
                            })
                        })))
                && segment.audio_fade_in_ms == 0
                && segment.audio_fade_out_ms == 0
                && segment.video_fade_in_ms == 0
                && segment.video_fade_out_ms == 0
        }
}

fn keyframe_boundary(times: &[f64], requested_ms: u64, duration_ms: u64) -> bool {
    if requested_ms == 0 || requested_ms.saturating_add(2) >= duration_ms {
        return true;
    }
    times
        .iter()
        .any(|time| ((time * 1_000.0).round() as i64 - requested_ms as i64).abs() <= 2)
}

fn keyframe_times(ffprobe: &Path, source: &Path, cancel: &CancellationToken) -> Result<Vec<f64>> {
    cancel.check()?;
    let mut command = media_command(ffprobe);
    command
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-skip_frame",
            "nokey",
            "-show_entries",
            "frame=best_effort_timestamp_time",
            "-of",
            "json",
        ])
        .arg(source);
    let output = command
        .output()
        .with_context(|| format!("List keyframes in {}", source.display()))?;
    ensure!(
        output.status.success(),
        "FFprobe keyframe scan failed: {}",
        output_tail(&output.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).context("Parse FFprobe keyframe output")?;
    Ok(json
        .get("frames")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|frame| frame.get("best_effort_timestamp_time"))
        .filter_map(|value| value.as_str().and_then(|text| text.parse::<f64>().ok()))
        .collect())
}

fn format_rate(fps: f64) -> String {
    if (fps.fract()).abs() < 0.001 {
        format!("{fps:.0}")
    } else {
        format!("{fps:.3}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    }
}

fn validate_destination(destination: &Path, project: &Project) -> Result<()> {
    let file_name = destination
        .file_name()
        .context("The output path needs a filename")?;
    ensure!(
        !file_name.is_empty(),
        "The output path needs a non-empty filename"
    );
    let parent = destination
        .parent()
        .filter(|value| !value.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure!(
        parent.is_dir(),
        "The output directory does not exist: {}",
        parent.display()
    );
    ensure!(
        !destination.exists() || !destination.is_dir(),
        "The output path is a directory"
    );
    validate_destination_against_sources(destination, project, true)
}

fn validate_destination_against_sources(
    destination: &Path,
    project: &Project,
    reject_existing: bool,
) -> Result<()> {
    let mut canonical_inputs = project
        .segments
        .iter()
        .map(|segment| {
            segment
                .path
                .canonicalize()
                .with_context(|| format!("Resolve source {}", segment.path.display()))
        })
        .collect::<Result<Vec<_>>>()?;
    // Companion files are inputs too. A companion that no longer exists cannot
    // alias the output, so only resolved paths are compared.
    canonical_inputs.extend(project.segments.iter().flat_map(|segment| {
        segment.audio_tracks.iter().filter_map(|track| {
            track
                .companion
                .as_ref()
                .and_then(|companion| companion.path.canonicalize().ok())
        })
    }));

    if destination.exists() {
        let canonical_destination = destination
            .canonicalize()
            .context("Resolve the existing output path")?;
        for input in &canonical_inputs {
            ensure!(
                !path_text_eq(&canonical_destination, input)
                    && !file_identity_eq(&canonical_destination, input),
                "The output path aliases an input recording: {}",
                destination.display()
            );
        }
        ensure!(
            !reject_existing,
            "The output file already exists: {}",
            destination.display()
        );
        return Ok(());
    }

    let parent = destination
        .parent()
        .filter(|value| !value.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let canonical_parent = parent
        .canonicalize()
        .context("Resolve the output directory")?;
    let intended = canonical_parent.join(
        destination
            .file_name()
            .context("The output path has no filename")?,
    );
    for input in &canonical_inputs {
        ensure!(
            !path_text_eq(&intended, input),
            "The output path aliases an input recording: {}",
            destination.display()
        );
    }
    Ok(())
}

fn path_text_eq(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

#[cfg(windows)]
fn file_identity_eq(left: &Path, right: &Path) -> bool {
    file_identity(left)
        .zip(file_identity(right))
        .is_some_and(|(left, right)| left == right)
}

#[cfg(not(windows))]
fn file_identity_eq(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let left = fs::metadata(left);
    let right = fs::metadata(right);
    left.zip(right)
        .is_ok_and(|(left, right)| left.dev() == right.dev() && left.ino() == right.ino())
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    volume: u32,
    index_high: u32,
    index_low: u32,
}

#[cfg(windows)]
fn file_identity(path: &Path) -> Option<FileIdentity> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let file = File::open(path).ok()?;
    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    let result =
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle() as _), &mut information) };
    result.ok()?;
    Some(FileIdentity {
        volume: information.dwVolumeSerialNumber,
        index_high: information.nFileIndexHigh,
        index_low: information.nFileIndexLow,
    })
}

fn output_tail(bytes: &[u8]) -> String {
    let start = bytes.len().saturating_sub(PROCESS_DETAIL_LIMIT);
    String::from_utf8_lossy(&bytes[start..]).trim().to_owned()
}

fn report(
    progress: &mut impl FnMut(ExportProgress),
    stage: ExportStage,
    completed_ms: u64,
    total_ms: u64,
    message: impl Into<String>,
) {
    let completed_ms = completed_ms.min(total_ms);
    let percent = if total_ms == 0 {
        0.0
    } else {
        (completed_ms as f64 / total_ms as f64).min(1.0) as f32
    };
    progress(ExportProgress {
        stage,
        completed_ms,
        total_ms,
        percent,
        eta_ms: None,
        message: message.into(),
    });
}

fn report_timed(
    progress: &mut impl FnMut(ExportProgress),
    stage: ExportStage,
    completed_ms: u64,
    total_ms: u64,
    started: Instant,
    message: impl Into<String>,
) {
    let percent = if total_ms == 0 {
        0.0
    } else {
        (completed_ms as f64 / total_ms as f64).clamp(0.0, 1.0)
    };
    let eta_ms = if percent > 0.02 && percent < 1.0 {
        Some((started.elapsed().as_secs_f64() * (1.0 - percent) / percent * 1_000.0) as u64)
    } else {
        None
    };
    progress(ExportProgress {
        stage,
        completed_ms,
        total_ms,
        percent: percent as f32,
        eta_ms,
        message: message.into(),
    });
}

fn run_ffmpeg_observed(
    command: &mut Command,
    stage: ExportStage,
    total_ms: u64,
    cancel: &CancellationToken,
    progress: &mut impl FnMut(ExportProgress),
    message: &str,
) -> Result<()> {
    cancel.check()?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let started = Instant::now();
    report_timed(progress, stage, 0, total_ms, started, message);
    let mut child = command.spawn().context("Start FFmpeg")?;

    let stdout = child.stdout.take().context("Capture FFmpeg progress")?;
    let stderr = child.stderr.take().context("Capture FFmpeg errors")?;
    let (sender, receiver) = mpsc::channel::<String>();
    let stdout_reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let stderr_reader = thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut tail = Vec::new();
        let mut buffer = [0_u8; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    tail.extend_from_slice(&buffer[..count]);
                    if tail.len() > PROCESS_DETAIL_LIMIT * 2 {
                        let keep_from = tail.len() - PROCESS_DETAIL_LIMIT * 2;
                        tail.drain(..keep_from);
                    }
                }
            }
        }
        tail
    });

    let status = loop {
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            bail!("Export cancelled")
        }
        if let Some(status) = child.try_wait().context("Poll FFmpeg")? {
            break status;
        }
        match receiver.recv_timeout(PROCESS_POLL_INTERVAL) {
            Ok(line) => {
                if let Some(value) = line.strip_prefix("out_time_us=")
                    && let Ok(microseconds) = value.parse::<u64>()
                {
                    let completed_ms = microseconds / 1_000;
                    report_timed(progress, stage, completed_ms, total_ms, started, message);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                thread::sleep(PROCESS_POLL_INTERVAL);
            }
        }
    };
    let _ = stdout_reader.join();
    let stderr = stderr_reader.join().unwrap_or_default();
    cancel.check()?;
    ensure!(
        status.success(),
        "FFmpeg failed with {status}: {}",
        output_tail(&stderr)
    );
    report_timed(progress, stage, total_ms, total_ms, started, message);
    Ok(())
}

fn stream_copy_keyframed(
    project: &Project,
    settings: &ExportSettings,
    executables: ExportExecutables<'_>,
    shape: &OutputShape,
    cancel: &CancellationToken,
    progress: &mut impl FnMut(ExportProgress),
    warnings: Vec<String>,
) -> Result<ExportOutcome> {
    validate_destination_against_sources(&settings.destination, project, true)?;
    let segment = &project.segments[0];
    let temporary = prepare_temporary_output(&settings.destination, settings.container)?;
    let candidate = temporary
        .path()
        .join(format!("candidate.{}", settings.container.extension()));
    let mut command = media_command(executables.ffmpeg);
    command
        .arg("-hide_banner")
        .arg("-nostdin")
        .arg("-y")
        .arg("-ss")
        .arg(seconds(segment.start_ms))
        .arg("-t")
        .arg(seconds(segment.source_duration_ms()))
        .arg("-i")
        .arg(&segment.path)
        .args(["-map", "0", "-c", "copy", "-avoid_negative_ts", "make_zero"])
        .arg("-movflags")
        .arg("+faststart")
        .args(["-progress", "pipe:1", "-nostats", "-loglevel", "error"])
        .arg(&candidate);
    let duration = segment.timeline_duration_ms();
    run_ffmpeg_observed(
        &mut command,
        ExportStage::Copying,
        duration,
        cancel,
        progress,
        "Copying keyframe-aligned streams",
    )?;
    cancel.check()?;
    report(
        progress,
        ExportStage::Validating,
        duration,
        duration,
        "Validating copied output",
    );
    let validation = validate_candidate(
        executables.ffmpeg,
        executables.ffprobe,
        &candidate,
        shape,
        duration,
        settings.container,
        cancel,
    )?;
    cancel.check()?;
    report(
        progress,
        ExportStage::Finalizing,
        duration,
        duration,
        "Publishing output",
    );
    cancel.check()?;
    publish_candidate(&candidate, &settings.destination, project)?;
    report(
        progress,
        ExportStage::Complete,
        duration,
        duration,
        "Export complete",
    );
    Ok(ExportOutcome {
        output_path: settings.destination.clone(),
        media_mode: ExportMediaMode::KeyframeStreamCopy,
        accuracy: CutAccuracy::Keyframe,
        encoder: None,
        hardware_encoder: false,
        used_software_fallback: false,
        validation,
        warnings,
    })
}

/// Keyframe stream copy that also mixes a separate companion microphone.
///
/// The video is still copied (`-c:v copy`), so this keeps the speed and quality
/// of the plain keyframe path. Only the audio is re-encoded: the embedded
/// sources and every audible companion are mixed into one AAC track exactly as
/// the frame-accurate reencode would mix them. This path is only reachable for
/// a single pristine, keyframe-aligned segment, so the input seek is the same
/// one the copy uses and companion time is measured from it.
fn stream_copy_keyframed_audio_mix(
    prepared: &PreparedExport,
    settings: &ExportSettings,
    executables: ExportExecutables<'_>,
    shape: &OutputShape,
    cancel: &CancellationToken,
    progress: &mut impl FnMut(ExportProgress),
    warnings: Vec<String>,
) -> Result<ExportOutcome> {
    let project = &prepared.project;
    validate_destination_against_sources(&settings.destination, project, true)?;
    let segment = &project.segments[0];
    let info = prepared
        .sources
        .get(&segment.path)
        .context("Source metadata is missing for the keyframe audio mix")?;
    let duration_ms = segment.timeline_duration_ms();
    let duration_seconds = duration_ms as f64 / 1_000.0;

    let timing = SegmentTiming {
        first_frame_seconds: segment.start_ms as f64 / 1_000.0,
        native_duration_seconds: None,
        native_frames: None,
    };
    // The video input is seeked to `start_ms`, so graph time zero is that
    // source position for every stream (embedded audio and companions alike).
    let graph_start = segment.start_ms as f64 / 1_000.0;
    let source_timing = SourceTiming {
        video_start_seconds: graph_start,
        audio_start_seconds: info
            .audio_tracks
            .iter()
            .map(|track| (track.index, graph_start))
            .collect(),
    };
    let solo = SegmentSolo {
        segment_track: None,
        any_lane_soloed: project.audio_lanes.iter().any(|lane| lane.solo),
    };
    let mut graph = audio_filters(
        0,
        segment,
        info,
        &source_timing,
        timing,
        duration_seconds,
        solo,
    )?;
    let plan = companion_plan(prepared, 1);
    graph.extend(plan.split_lines());
    let companion_filters =
        companion_segment_filters(&plan, 0, segment, timing, duration_seconds, solo);
    let audio_label = if companion_filters.is_empty() {
        "a0".to_owned()
    } else {
        graph.extend(companion_filters);
        "ami0".to_owned()
    };

    let temporary = prepare_temporary_output(&settings.destination, settings.container)?;
    let candidate = temporary
        .path()
        .join(format!("candidate.{}", settings.container.extension()));
    let script = temporary.path().join("keyframe-audio-filters.txt");
    fs::write(&script, graph.join(";\n")).context("Write keyframe audio filter graph")?;

    let mut command = media_command(executables.ffmpeg);
    command.current_dir(temporary.path());
    command
        .arg("-hide_banner")
        .arg("-nostdin")
        .arg("-y")
        .arg("-ss")
        .arg(seconds(segment.start_ms))
        .arg("-t")
        .arg(seconds(segment.source_duration_ms()))
        .arg("-i")
        .arg(&segment.path);
    for path in &plan.inputs {
        command.arg("-i").arg(path);
    }
    command
        .arg("-filter_complex_script")
        .arg(&script)
        .args(["-map", "0:v:0", "-map"])
        .arg(format!("[{audio_label}]"))
        .args(["-c:v", "copy", "-c:a", "aac", "-b:a"])
        .arg(format!("{}k", settings.audio_bitrate_kbps))
        .args(["-ar", "48000", "-ac", "2"]);
    if settings.container == OutputContainer::Mp4 {
        command.args(["-movflags", "+faststart"]);
    }
    command
        .args(["-progress", "pipe:1", "-nostats", "-loglevel", "error"])
        .arg(&candidate);
    run_ffmpeg_observed(
        &mut command,
        ExportStage::Copying,
        duration_ms,
        cancel,
        progress,
        "Copying video and mixing companion audio",
    )?;
    cancel.check()?;
    report(
        progress,
        ExportStage::Validating,
        duration_ms,
        duration_ms,
        "Validating copied output",
    );
    let validation = validate_candidate(
        executables.ffmpeg,
        executables.ffprobe,
        &candidate,
        shape,
        duration_ms,
        settings.container,
        cancel,
    )?;
    cancel.check()?;
    report(
        progress,
        ExportStage::Finalizing,
        duration_ms,
        duration_ms,
        "Publishing output",
    );
    cancel.check()?;
    publish_candidate(&candidate, &settings.destination, project)?;
    report(
        progress,
        ExportStage::Complete,
        duration_ms,
        duration_ms,
        "Export complete",
    );
    Ok(ExportOutcome {
        output_path: settings.destination.clone(),
        media_mode: ExportMediaMode::KeyframeStreamCopy,
        accuracy: CutAccuracy::Keyframe,
        encoder: None,
        hardware_encoder: false,
        used_software_fallback: false,
        validation,
        warnings,
    })
}

fn reencode(
    prepared: &PreparedExport,
    settings: &ExportSettings,
    executables: ExportExecutables<'_>,
    shape: &OutputShape,
    cancel: &CancellationToken,
    progress: &mut impl FnMut(ExportProgress),
    mut warnings: Vec<String>,
) -> Result<ExportOutcome> {
    let mut encoders = Vec::new();
    if let Some(encoder) = &settings.encoder {
        encoders.push(encoder.clone());
    } else {
        encoders.push(software_encoder(
            executables.ffmpeg,
            settings.codec,
            settings.quality,
        ));
    }
    if let Some(fallback) = &settings.fallback_encoder {
        encoders.push(fallback.clone());
    }

    validate_destination_against_sources(&settings.destination, prepared.project(), true)?;
    let temporary = prepare_temporary_output(&settings.destination, settings.container)?;
    let duration_seconds = rendered_duration_seconds(prepared, shape)?;
    let duration = (duration_seconds * 1_000.0).round() as u64;

    let mut last_error = None;
    for (attempt, encoder) in encoders.iter().enumerate() {
        cancel.check()?;
        let candidate = temporary.path().join(format!(
            "candidate-{attempt}.{}",
            settings.container.extension()
        ));
        let script = temporary.path().join(format!("filters-{attempt}.txt"));
        fs::write(
            &script,
            build_filter_graph(prepared, settings, shape, temporary.path())?,
        )
        .context("Write FFmpeg filter graph")?;
        let mut command = match build_reencode_command(
            prepared,
            settings,
            shape,
            encoder,
            &script,
            &candidate,
            duration_seconds,
        ) {
            Ok(command) => command,
            // An encoder that cannot be configured for this shape (AMF H.264
            // with 10-bit HDR, AMD AV1 with an unaligned width) is an attempt
            // failure: the verified fallback encoder must still run.
            Err(error) => {
                cancel.check()?;
                last_error = Some(error);
                continue;
            }
        };
        let label = if encoder.backend.is_hardware() {
            format!("Encoding with {}", encoder.encoder)
        } else {
            format!("Encoding with software encoder {}", encoder.encoder)
        };
        let run = run_ffmpeg_observed(
            &mut command,
            ExportStage::Rendering,
            duration,
            cancel,
            progress,
            &label,
        );
        if let Err(error) = run {
            if cancel.is_cancelled() {
                return Err(error);
            }
            last_error = Some(error);
            let _ = fs::remove_file(&candidate);
            continue;
        }

        report(
            progress,
            ExportStage::Validating,
            duration,
            duration,
            "Validating rendered output",
        );
        match validate_candidate(
            executables.ffmpeg,
            executables.ffprobe,
            &candidate,
            shape,
            duration,
            settings.container,
            cancel,
        ) {
            Ok(validation) => {
                if let Some(notice) = &encoder.notice {
                    warnings.push(notice.clone());
                }
                if encoder.used_software_fallback {
                    warnings.push(
                        "The selected hardware encoder was unavailable; a verified software encoder produced this file."
                            .to_owned(),
                    );
                }
                cancel.check()?;
                report(
                    progress,
                    ExportStage::Finalizing,
                    duration,
                    duration,
                    "Publishing output",
                );
                cancel.check()?;
                publish_candidate(&candidate, &settings.destination, prepared.project())?;
                report(
                    progress,
                    ExportStage::Complete,
                    duration,
                    duration,
                    "Export complete",
                );
                return Ok(ExportOutcome {
                    output_path: settings.destination.clone(),
                    media_mode: ExportMediaMode::Reencoded,
                    accuracy: CutAccuracy::FrameAccurate,
                    encoder: Some(encoder.encoder.clone()),
                    hardware_encoder: encoder.backend.is_hardware(),
                    used_software_fallback: attempt > 0 || encoder.used_software_fallback,
                    validation,
                    warnings,
                });
            }
            Err(error) => {
                if cancel.is_cancelled() {
                    return Err(error);
                }
                last_error = Some(error);
                let _ = fs::remove_file(&candidate);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("No encoder attempt was available")))
}

fn software_encoder(ffmpeg: &Path, codec: Codec, quality: Quality) -> SelectedEncoder {
    SelectedEncoder {
        ffmpeg: ffmpeg.to_path_buf(),
        encoder: Backend::Software.encoder_name(codec).to_owned(),
        backend: Backend::Software,
        codec,
        quality,
        gpu: None,
        arguments: encoder_arguments(Backend::Software, codec, quality, None),
        hardware_verified: false,
        used_software_fallback: false,
        notice: None,
    }
}

fn build_reencode_command(
    prepared: &PreparedExport,
    settings: &ExportSettings,
    shape: &OutputShape,
    encoder: &SelectedEncoder,
    filter_script: &Path,
    candidate: &Path,
    rendered_duration_seconds: f64,
) -> Result<Command> {
    let project = &prepared.project;
    let mut command = media_command(&encoder.ffmpeg);
    if let Some(directory) = filter_script.parent() {
        command.current_dir(directory);
    }
    command.arg("-hide_banner").arg("-nostdin").arg("-y");
    let pieces = render_pieces(prepared, shape)?;
    for (index, segment) in project.segments.iter().enumerate() {
        let timing = prepared
            .segment_timing
            .get(index)
            .context("Prepared segment timing is missing")?;
        let input_end = segment.end_ms as f64 / 1_000.0;
        let source_duration = (input_end - timing.first_frame_seconds).max(0.001);
        // CFR output rounds cumulative timeline boundaries to whole frames.
        // Read enough source audio to fill that quantized duration so a
        // contiguous cut does not insert silence before the next segment.
        let audio_duration = (piece_duration_seconds(&pieces, index)? * segment.speed).max(0.001);
        let input_duration = source_duration.max(audio_duration);
        // Seek to the absolute presentation time of the first selected frame
        // (`video_start_seconds` is the source's real first frame, so the
        // relative `first_frame_seconds` alone would seek too early for files
        // whose container start_time precedes that frame).
        let input_seek = prepared
            .source_timing
            .get(&segment.path)
            .map_or(timing.first_frame_seconds, |source_timing| {
                source_timing.video_start_seconds + timing.first_frame_seconds
            });
        command
            .arg("-ss")
            .arg(format!("{input_seek:.9}"))
            .arg("-t")
            .arg(format!("{input_duration:.9}"))
            .arg("-i")
            .arg(&segment.path);
    }
    // Independent audio clips continue the input numbering used by
    // `audio_clip_filters` (`[segments.len()+k:a:stream]`).
    let clip_inputs = audible_export_clips(project);
    for (clip, _) in &clip_inputs {
        let path = std::path::absolute(&clip.path).unwrap_or_else(|_| clip.path.clone());
        command.arg("-i").arg(path);
    }
    // Companion files follow the clip inputs. The same plan builds the filter
    // graph, so `[N:a:0]` references line up.
    let companions = companion_plan(prepared, project.segments.len() + clip_inputs.len());
    for path in &companions.inputs {
        command.arg("-i").arg(path);
    }
    // AMD AV1 codes widths that are not a multiple of 8 wider than requested,
    // which the exact-dimension validator would reject after a full render.
    // Failing here lets the verified fallback encoder run instead.
    ensure!(
        !(encoder.backend == Backend::Amf
            && encoder.codec == Codec::Av1
            && !shape.width.is_multiple_of(8)),
        "AMD AV1 needs an output width that is a multiple of 8 (got {})",
        shape.width
    );
    // HDR renders are 10-bit. AMD AMF has no 10-bit QVBR path and its H.264
    // encoder is 8-bit only, so rebuild the video argv for the real depth;
    // other backends keep their verified catalog arguments unchanged.
    let video_arguments = if shape.hdr {
        crate::hardware::ten_bit_encoder_arguments(encoder)?
    } else {
        encoder.arguments.clone()
    };
    command
        .arg("-filter_complex_script")
        .arg(filter_script)
        .args(["-map", "[export_v]", "-map", "[export_a]"])
        .args(&video_arguments);
    if encoder.backend == Backend::Software {
        // Deterministic software output makes unchanged frames reproducible
        // across editing preview renders. Hardware encoders retain their own
        // device scheduling policy.
        command.args(["-threads", "1"]);
    }
    command
        .arg("-pix_fmt")
        .arg(if shape.hdr { "yuv420p10le" } else { "yuv420p" })
        .args(["-c:a", "aac", "-b:a"])
        .arg(format!("{}k", settings.audio_bitrate_kbps))
        .args([
            "-ar",
            "48000",
            "-ac",
            "2",
            "-f",
            settings.container.format_name(),
        ]);
    if shape.native_frame_timing {
        command.args(["-fps_mode", "passthrough", "-enc_time_base:v", "-1"]);
    }
    if settings.container == OutputContainer::Mp4 {
        command.args(["-movflags", "+faststart"]);
    }
    if let Some(color) = &shape.color {
        command.args([
            "-color_trc",
            color.transfer.as_str(),
            "-color_primaries",
            color.primaries.as_str(),
            "-colorspace",
            color.space.as_str(),
        ]);
    } else {
        command.args([
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-colorspace",
            "bt709",
        ]);
    }
    command
        .args(["-progress", "pipe:1", "-nostats", "-loglevel", "error"])
        .arg("-t")
        .arg(format!("{rendered_duration_seconds:.9}"))
        .arg(candidate);
    Ok(command)
}

fn prepare_temporary_output(
    destination: &Path,
    _container: OutputContainer,
) -> Result<tempfile::TempDir> {
    let parent = destination
        .parent()
        .filter(|value| !value.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    tempfile::Builder::new()
        .prefix(".noisetoggle-export-")
        .tempdir_in(parent)
        .context("Create private export temporary directory")
}

fn publish_candidate(candidate: &Path, destination: &Path, project: &Project) -> Result<()> {
    validate_destination_against_sources(destination, project, true)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(candidate)
        .context("Open completed export candidate")?;
    file.sync_all()
        .context("Flush completed export candidate")?;
    publish_no_clobber(candidate, destination)
}

fn publish_no_clobber(candidate: &Path, destination: &Path) -> Result<()> {
    match fs::hard_link(candidate, destination) {
        Ok(()) => {
            let _ = fs::remove_file(candidate);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => bail!(
            "The output file appeared while exporting and was left untouched: {}",
            destination.display()
        ),
        Err(error) => Err(error).with_context(|| {
            format!(
                "Atomically publish {} without overwriting an existing file",
                destination.display()
            )
        }),
    }
}

fn seconds(milliseconds: u64) -> String {
    format!("{:.6}", milliseconds as f64 / 1_000.0)
}

fn seconds_f64(seconds: f64) -> String {
    format!("{seconds:.9}")
}

/// One item on the rendered output timeline: a source section or the black and
/// silent filler that spans an explicit gap.
#[derive(Clone, Copy, Debug)]
struct RenderPiece {
    segment_index: Option<usize>,
    duration_seconds: f64,
    /// Exact frame count this piece emits (CFR grid frames or selected native
    /// frames). `None` only for gap filler in native timing, which is a
    /// generated duration rather than source frames.
    frames: Option<u32>,
}

/// Builds the exact concat order and per-piece rendered durations.
///
/// Gaps are real output time. In CFR output every boundary is quantized on the
/// cumulative timeline, so export duration equals the project timeline duration
/// to within one frame even when a gap is shorter than a frame.
fn render_pieces(prepared: &PreparedExport, shape: &OutputShape) -> Result<Vec<RenderPiece>> {
    let mut pieces = Vec::with_capacity(prepared.project.segments.len() * 2);
    if shape.native_frame_timing {
        for (index, (segment, timing)) in prepared
            .project
            .segments
            .iter()
            .zip(&prepared.segment_timing)
            .enumerate()
        {
            if segment.gap_before_ms > 0 {
                pieces.push(RenderPiece {
                    segment_index: None,
                    duration_seconds: segment.gap_before_ms as f64 / 1_000.0,
                    frames: None,
                });
            }
            pieces.push(RenderPiece {
                segment_index: Some(index),
                duration_seconds: timing.native_duration_seconds.context(
                    "No decoded video frames were available for a native-timing segment",
                )?,
                frames: timing.native_frames,
            });
        }
        return Ok(pieces);
    }

    // Quantize cumulative timeline positions. Quantizing each piece by itself
    // makes every short trim round upward and leaks that error into all later
    // concat boundaries. The difference of consecutive cumulative frames is the
    // exact number of frames the piece must emit, so the graph trims by frame
    // index instead of a rounded timestamp.
    let mut timeline_ms = 0_u64;
    let mut previous_frame = 0_i64;
    for (index, segment) in prepared.project.segments.iter().enumerate() {
        if segment.gap_before_ms > 0 {
            timeline_ms = timeline_ms.saturating_add(segment.gap_before_ms);
            let frame =
                ((timeline_ms as f64 * shape.fps / 1_000.0).round() as i64).max(previous_frame);
            if frame > previous_frame {
                let frames = (frame - previous_frame) as u32;
                pieces.push(RenderPiece {
                    segment_index: None,
                    duration_seconds: frames as f64 / shape.fps,
                    frames: Some(frames),
                });
                previous_frame = frame;
            }
        }
        timeline_ms = timeline_ms.saturating_add(segment.timeline_duration_ms());
        let requested_frame = (timeline_ms as f64 * shape.fps / 1_000.0).round() as i64;
        let frame = requested_frame.max(previous_frame + 1);
        let frames = (frame - previous_frame) as u32;
        pieces.push(RenderPiece {
            segment_index: Some(index),
            duration_seconds: frames as f64 / shape.fps,
            frames: Some(frames),
        });
        previous_frame = frame;
    }
    Ok(pieces)
}

fn piece_duration_seconds(pieces: &[RenderPiece], segment_index: usize) -> Result<f64> {
    pieces
        .iter()
        .find(|piece| piece.segment_index == Some(segment_index))
        .map(|piece| piece.duration_seconds)
        .with_context(|| format!("No rendered piece exists for segment {segment_index}"))
}

fn piece_frames_for_segment(pieces: &[RenderPiece], segment_index: usize) -> Option<u32> {
    pieces
        .iter()
        .find(|piece| piece.segment_index == Some(segment_index))
        .and_then(|piece| piece.frames)
}

/// The frame rate FFmpeg actually applies. `format_rate` is what the filter
/// graph writes, a 3-decimal approximation of `shape.fps`; using it for the
/// exact CFR duration keeps `-t` and the emitted frame count consistent.
fn cfr_filter_rate(fps: f64) -> f64 {
    format_rate(fps).parse::<f64>().unwrap_or(fps)
}

fn rendered_duration_seconds(prepared: &PreparedExport, shape: &OutputShape) -> Result<f64> {
    let pieces = render_pieces(prepared, shape)?;
    if !shape.native_frame_timing && pieces.iter().all(|piece| piece.frames.is_some()) {
        let frames = pieces
            .iter()
            .map(|piece| piece.frames.unwrap_or(0) as u64)
            .sum::<u64>();
        return Ok(frames as f64 / cfr_filter_rate(shape.fps));
    }
    Ok(pieces.into_iter().map(|piece| piece.duration_seconds).sum())
}

fn build_filter_graph(
    prepared: &PreparedExport,
    settings: &ExportSettings,
    shape: &OutputShape,
    temporary_directory: &Path,
) -> Result<String> {
    let mut graph = Vec::new();
    // Lane solo silences every embedded source that is not explicitly soloed.
    let segment_solo = SegmentSolo {
        segment_track: None,
        any_lane_soloed: prepared.project.audio_lanes.iter().any(|lane| lane.solo),
    };
    let pieces = render_pieces(prepared, shape)?;
    // Companion files follow the last independent-clip input, matching
    // `build_reencode_command`.
    let companion_base =
        prepared.project.segments.len() + audible_export_clips(&prepared.project).len();
    let companion_plan = companion_plan(prepared, companion_base);
    graph.extend(companion_plan.split_lines());
    // Audio label each rendered piece supplies to the concat: `[aN]` for the
    // embedded mix, `[amiN]` when companions are folded into it.
    let mut segment_audio = (0..prepared.project.segments.len())
        .map(|index| format!("[a{index}]"))
        .collect::<Vec<_>>();
    for (index, segment) in prepared.project.segments.iter().enumerate() {
        let info = prepared
            .sources
            .get(&segment.path)
            .with_context(|| format!("Source metadata is missing for segment {index}"))?;
        let duration = piece_duration_seconds(&pieces, index)?;
        let frames = piece_frames_for_segment(&pieces, index);
        graph.push(format!(
            "[{index}:v:0]{}[v{index}]",
            video_chain(
                segment,
                info,
                settings,
                shape,
                prepared.segment_timing[index],
                duration,
                frames,
            )
        ));
        let source_timing = prepared
            .source_timing
            .get(&segment.path)
            .with_context(|| format!("Source timing is missing for segment {index}"))?;
        graph.extend(audio_filters(
            index,
            segment,
            info,
            source_timing,
            prepared.segment_timing[index],
            duration,
            segment_solo,
        )?);
        let companion_filters = companion_segment_filters(
            &companion_plan,
            index,
            segment,
            prepared.segment_timing[index],
            duration,
            segment_solo,
        );
        if !companion_filters.is_empty() {
            graph.extend(companion_filters);
            segment_audio[index] = format!("[ami{index}]");
        }
    }

    // Black and silent filler for every explicit gap, in timeline order.
    for (piece_index, piece) in pieces.iter().enumerate() {
        if piece.segment_index.is_some() {
            continue;
        }
        let video_format = if shape.hdr { "yuv420p10le" } else { "yuv420p" };
        // CFR filler is cut by exact frame index, so a rounded timestamp can
        // never add an extra boundary frame that lengthens the output.
        let (color_duration, gap_trim) = match piece.frames {
            Some(frames) => (
                (frames as f64 + 1.0) / cfr_filter_rate(shape.fps),
                format!(",trim=end_frame={frames}"),
            ),
            None => (piece.duration_seconds, String::new()),
        };
        graph.push(format!(
            "color=c=black:s={}x{}:r={}:d={},format={video_format}{gap_trim},setsar=1,settb=AVTB,setpts=PTS-STARTPTS[gv{piece_index}]",
            shape.width,
            shape.height,
            format_rate(shape.fps),
            seconds_f64(color_duration)
        ));
        graph.push(format!(
            "anullsrc=r=48000:cl=stereo,atrim=duration={},aformat=channel_layouts=stereo,asetpts=PTS-STARTPTS[ga{piece_index}]",
            seconds_f64(piece.duration_seconds)
        ));
    }

    let inputs = pieces
        .iter()
        .enumerate()
        .map(|(piece_index, piece)| match piece.segment_index {
            Some(index) => format!("[v{index}]{}", segment_audio[index]),
            None => format!("[gv{piece_index}][ga{piece_index}]"),
        })
        .collect::<String>();
    if pieces.len() > 1 {
        graph.push(format!(
            "{inputs}concat=n={}:v=1:a=1[joined_v][joined_a]",
            pieces.len()
        ));
    } else {
        graph.push("[v0]null[joined_v]".to_owned());
        graph.push(format!("{}anull[joined_a]", segment_audio[0]));
    }

    let mut current_video = "joined_v".to_owned();
    for (index, region) in prepared.project.blur_regions.iter().enumerate() {
        current_video = add_blur_filter(
            &mut graph,
            &current_video,
            region,
            shape,
            (rendered_duration_seconds(prepared, shape)? * 1_000.0).round() as u64,
            index,
        )?;
    }
    current_video = add_ass_text_filter(
        &mut graph,
        &current_video,
        &prepared.project.overlays,
        shape,
        (rendered_duration_seconds(prepared, shape)? * 1_000.0).round() as u64,
        temporary_directory,
    )?;
    graph.push(format!(
        "[{current_video}]format={}[export_v]",
        if shape.hdr { "yuv420p10le" } else { "yuv420p" }
    ));

    // Independent audio clips are mixed on top of the concatenated timeline at
    // their absolute positions, and hard-cut at the video end.
    let (clip_filters, mixed_audio) = audio_clip_filters(&prepared.project, "joined_a")?;
    graph.extend(clip_filters);

    let master_gain = if prepared.project.master_muted {
        0.0
    } else {
        prepared.project.master_gain
    };
    graph.push(format!(
        "[{mixed_audio}]volume={master_gain:.8},aresample=48000,alimiter=limit=0.95:level=false:latency=1[export_a]"
    ));
    Ok(graph.join(";\n"))
}

/// Source clips that contribute to the export mix, in input order.
///
/// Both the filter graph and the FFmpeg command call this, so extra `-i`
/// inputs line up with `[N:a:stream]` references. Clips starting past the video
/// end are never exported, matching the timeline's explicit rule.
fn audible_export_clips(project: &Project) -> Vec<(&AudioClip, f64)> {
    let video_end_ms = project.video_end_ms();
    project
        .audio_clips
        .iter()
        .filter(|clip| clip.timeline_start_ms < video_end_ms)
        .filter_map(|clip| effective_clip_gain(clip, &project.audio_lanes).map(|gain| (clip, gain)))
        .collect()
}

/// Builds the trim/tempo/fade/delay chains for independent audio clips and
/// mixes them with `base`. Returns the new graph fragments and the label that
/// carries the mixed audio. Input indices continue after the last segment.
fn audio_clip_filters(project: &Project, base: &str) -> Result<(Vec<String>, String)> {
    let clips = audible_export_clips(project);
    if clips.is_empty() {
        return Ok((Vec::new(), base.to_owned()));
    }
    let video_end_ms = project.video_end_ms();
    let input_offset = project.segments.len();
    let mut filters = Vec::new();
    let mut labels = vec![format!("[{base}]")];
    for (index, (clip, gain)) in clips.iter().enumerate() {
        let start_ms = clip.timeline_start_ms;
        let effective_ms = clip
            .timeline_duration_ms()
            .min(video_end_ms.saturating_sub(start_ms));
        if effective_ms == 0 {
            continue;
        }
        let speed = clip.effective_speed();
        let effective_s = effective_ms as f64 / 1_000.0;
        let mut chain = vec![
            format!(
                "atrim=start={:.9}:end={:.9}",
                clip.source_start_ms as f64 / 1_000.0,
                clip.source_end_ms as f64 / 1_000.0
            ),
            "asetpts=PTS-STARTPTS".to_owned(),
            "aresample=48000:async=1".to_owned(),
        ];
        if let Some(tempo) = export_speed_chain(speed) {
            chain.push(tempo);
        }
        chain.push("aformat=channel_layouts=stereo".to_owned());
        // Hard-cut at the video end (and at the clip's own timeline end).
        chain.push(format!("atrim=duration={effective_s:.9}"));
        chain.push("asetpts=PTS-STARTPTS".to_owned());
        chain.push(format!("volume={gain:.8}"));
        if clip.fade_in_ms > 0 && clip.fade_in_ms < effective_ms {
            chain.push(format!("afade=t=in:st=0:d={}", seconds(clip.fade_in_ms)));
        }
        if clip.fade_out_ms > 0 && clip.fade_out_ms < effective_ms {
            chain.push(format!(
                "afade=t=out:st={}:d={}",
                seconds(effective_ms.saturating_sub(clip.fade_out_ms)),
                seconds(clip.fade_out_ms)
            ));
        }
        if start_ms > 0 {
            chain.push(format!("adelay={start_ms}:all=1"));
        }
        let label = format!("xc{index}");
        filters.push(format!(
            "[{}:a:{}]{}[{label}]",
            input_offset + index,
            clip.stream_index.unwrap_or(0),
            chain.join(",")
        ));
        labels.push(format!("[{label}]"));
    }
    if labels.len() == 1 {
        return Ok((Vec::new(), base.to_owned()));
    }
    // `duration=first` makes the base (the video timeline) define the length,
    // so clips are cut at the video end. `normalize=0` avoids the -6 dB that
    // the default amix normalisation would apply.
    filters.push(format!(
        "{}amix=inputs={}:duration=first:dropout_transition=0:normalize=0[xm]",
        labels.join(""),
        labels.len()
    ));
    Ok((filters, "xm".to_owned()))
}

/// atempo chain, or `None` when the speed is already 1.
fn export_speed_chain(speed: f64) -> Option<String> {
    if !speed.is_finite() || (speed - 1.0).abs() < 1e-9 {
        return None;
    }
    Some(atempo_chain(speed))
}

fn video_chain(
    segment: &Segment,
    info: &MediaInfo,
    settings: &ExportSettings,
    shape: &OutputShape,
    timing: SegmentTiming,
    rendered_duration: f64,
    rendered_frames: Option<u32>,
) -> String {
    let decoded_duration =
        ((segment.end_ms as f64 / 1_000.0) - timing.first_frame_seconds).max(0.001);
    let mut filters = vec![format!(
        "trim=duration={},setpts=PTS-STARTPTS",
        seconds_f64(decoded_duration)
    )];
    filters.extend(visual_filters(segment, info, settings, shape));

    if shape.native_frame_timing {
        filters.push(format!("setpts=(PTS-STARTPTS)/{:.9}", segment.speed));
    } else {
        filters.push(format!(
            "setpts=(PTS-STARTPTS)/{:.9},fps={}:start_time=0,setpts=PTS-STARTPTS",
            segment.speed,
            format_rate(shape.fps)
        ));
    }
    let output_duration = (rendered_duration * 1_000.0).round() as u64;
    if segment.video_fade_in_ms > 0 && segment.video_fade_in_ms < output_duration {
        filters.push(format!(
            "fade=t=in:st=0:d={}",
            seconds(segment.video_fade_in_ms)
        ));
    }
    if segment.video_fade_out_ms > 0 && segment.video_fade_out_ms < output_duration {
        let start = output_duration.saturating_sub(segment.video_fade_out_ms);
        filters.push(format!(
            "fade=t=out:st={}:d={}",
            seconds(start),
            seconds(segment.video_fade_out_ms)
        ));
    }
    // Cut by exact frame index. A timestamp-based `trim` can keep a frame
    // timestamped a few microseconds before the requested end (native timing)
    // or exactly on the CFR grid boundary, adding one frame per piece so a
    // multi-segment export grows by one frame at every cut. `end_frame=N`
    // keeps exactly N frames regardless of timebase and rounding. The duration
    // trim remains only as a fallback when no frame count was prepared.
    let trim = match rendered_frames {
        Some(frames) => format!("trim=end_frame={frames}"),
        None => format!("trim=duration={}", seconds_f64(rendered_duration)),
    };
    filters.push(format!(
        "tpad=stop_mode=clone:stop_duration={},{trim},settb=AVTB,setpts=PTS-STARTPTS",
        seconds_f64(rendered_duration)
    ));
    filters.push(format!(
        "setsar=1,format={}",
        if shape.hdr { "yuv420p10le" } else { "yuv420p" }
    ));
    filters.join(",")
}

fn visual_filters(
    segment: &Segment,
    info: &MediaInfo,
    settings: &ExportSettings,
    shape: &OutputShape,
) -> Vec<String> {
    let mut filters = Vec::new();
    if info.sample_aspect_ratio.0 != info.sample_aspect_ratio.1 {
        filters.push(format!(
            "scale=w={}:h={}:flags=lanczos,setsar=1",
            info.display_width, info.display_height
        ));
    }
    let crop = &segment.transform.crop;
    if crop.left > 0.0 || crop.top > 0.0 || crop.right > 0.0 || crop.bottom > 0.0 {
        filters.push(format!(
            "crop=w='iw*{:.8}':h='ih*{:.8}':x='iw*{:.8}':y='ih*{:.8}'",
            1.0 - crop.left - crop.right,
            1.0 - crop.top - crop.bottom,
            crop.left,
            crop.top
        ));
    }
    if segment.transform.rotation_degrees.rem_euclid(360.0).abs() > 0.0001 {
        filters.push(format!(
            "rotate={:.8}*PI/180:ow=rotw({:.8}*PI/180):oh=roth({:.8}*PI/180):c=black@0",
            segment.transform.rotation_degrees,
            segment.transform.rotation_degrees,
            segment.transform.rotation_degrees
        ));
    }
    if info.hdr && settings.hdr == HdrMode::ToneMapSdr {
        filters.push(
            "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=hable:desat=0,zscale=t=bt709:m=bt709:p=bt709:r=tv,format=yuv420p"
                .to_owned(),
        );
        // Tone mapping changes the signal to SDR; retaining HDR mastering or
        // Dolby Vision side data would make players reinterpret that SDR video.
        for side_data_type in [11_u8, 14, 17, 23, 24] {
            filters.push(format!("sidedata=mode=delete:type={side_data_type}"));
        }
    }

    let scale = segment.transform.scale;
    let box_width = ((shape.width as f64 * scale).round() as u32).max(2);
    let box_height = ((shape.height as f64 * scale).round() as u32).max(2);
    let (scale_width, scale_height, force_mode) = match segment.transform.fit {
        FitMode::Fill if settings.allow_upscale => (box_width, box_height, "increase"),
        FitMode::Fill => (
            (info.display_width.min(box_width)).max(2),
            (info.display_height.min(box_height)).max(2),
            "decrease",
        ),
        FitMode::Fit if !settings.allow_upscale => (
            (info.display_width.min(box_width)).max(2),
            (info.display_height.min(box_height)).max(2),
            "decrease",
        ),
        FitMode::Fit => (box_width, box_height, "decrease"),
        FitMode::Stretch if !settings.allow_upscale => (
            (info.display_width.min(box_width)).max(2),
            (info.display_height.min(box_height)).max(2),
            "disabled",
        ),
        FitMode::Stretch => (box_width, box_height, "disabled"),
    };
    if force_mode == "disabled" {
        filters.push(format!(
            "scale=w={scale_width}:h={scale_height}:flags=lanczos"
        ));
    } else {
        filters.push(format!(
            "scale=w={scale_width}:h={scale_height}:force_original_aspect_ratio={force_mode}:flags=lanczos"
        ));
    }

    let x_offset = segment.transform.offset_x * shape.width as f64;
    let y_offset = segment.transform.offset_y * shape.height as f64;
    filters.push(format!(
        "crop=w='min(iw,{})':h='min(ih,{})':x='clip((iw-ow)/2+{x_offset:.4},0,iw-ow)':y='clip((ih-oh)/2+{y_offset:.4},0,ih-oh)'",
        shape.width, shape.height
    ));
    filters.push(format!(
        "pad={}:{}:x='clip((ow-iw)/2+{x_offset:.4},0,ow-iw)':y='clip((oh-ih)/2+{y_offset:.4},0,oh-ih)':color=black",
        shape.width, shape.height
    ));

    if segment.filters.enabled {
        if segment.filters.brightness != 0.0
            || segment.filters.contrast != 1.0
            || segment.filters.saturation != 1.0
            || segment.filters.gamma != 1.0
        {
            filters.push(format!(
                "eq=brightness={:.8}:contrast={:.8}:saturation={:.8}:gamma={:.8}",
                segment.filters.brightness,
                segment.filters.contrast,
                segment.filters.saturation,
                segment.filters.gamma
            ));
        }
        if segment.filters.sharpen > 0.0 {
            filters.push(format!("unsharp=5:5:{:.8}:5:5:0", segment.filters.sharpen));
        }
    }
    filters
}

fn audio_filters(
    input_index: usize,
    segment: &Segment,
    info: &MediaInfo,
    source_timing: &SourceTiming,
    timing: SegmentTiming,
    duration: f64,
    solo: SegmentSolo,
) -> Result<Vec<String>> {
    // Companion tracks are separate files, not embedded streams, and are built
    // by `companion_segment_filters`; they must never be validated against (or
    // read from) the video's stream list.
    for configured in segment
        .audio_tracks
        .iter()
        .filter(|track| track.companion.is_none() && !is_companion_track(track.track_id))
    {
        ensure!(
            info.audio_tracks
                .iter()
                .any(|source| source.index == configured.track_id),
            "segment audio track {} does not exist in its source",
            configured.track_id
        );
    }
    // Single shared definition used by preview and export: resolved routing
    // mode, removed, muted/enabled, solo and gain. A segment without any saved
    // audio settings (legacy projects) keeps its pre-existing behaviour of
    // playing every source stream, unless a solo excludes it.
    let mut active = if segment.audio_tracks.is_empty() {
        if solo.segment_track.is_some() || solo.any_lane_soloed {
            Vec::new()
        } else {
            info.audio_tracks
                .iter()
                .map(|track| EffectiveAudioSource {
                    track_id: track.index,
                    gain: 1.0,
                    pan: 0.0,
                })
                .collect::<Vec<_>>()
        }
    } else {
        effective_segment_sources(segment, solo)
    };
    // A separate microphone replaces an embedded microphone stream: playing
    // both would double every word. Desktop/stem tracks stay in the mix.
    let companion_active = !export_companion_sources(segment, solo).is_empty();
    active.retain(|source| {
        info.audio_tracks
            .iter()
            .any(|track| track.index == source.track_id)
            && !(companion_active
                && segment.audio_tracks.iter().any(|track| {
                    track.track_id == source.track_id && is_microphone_label(&track.name)
                }))
    });
    if active.is_empty() {
        return Ok(vec![format!(
            "anullsrc=r=48000:cl=stereo,atrim=duration={},asetpts=PTS-STARTPTS[a{input_index}]",
            seconds_f64(duration)
        )]);
    }

    let mut filters = Vec::new();
    let mut labels = Vec::new();
    let audio_duration = (duration * segment.speed).max(0.001);
    for (track_index, source) in active.iter().enumerate() {
        let label = format!("a{input_index}_{track_index}");
        labels.push(format!("[{label}]"));
        let pan_left = if source.pan > 0.0 {
            1.0 - source.pan
        } else {
            1.0
        };
        let pan_right = if source.pan < 0.0 {
            1.0 + source.pan
        } else {
            1.0
        };
        let audio_start = source_timing
            .audio_start_seconds
            .get(&source.track_id)
            .copied()
            .unwrap_or(source_timing.video_start_seconds);
        let delay_seconds =
            (audio_start - source_timing.video_start_seconds - timing.first_frame_seconds).max(0.0);
        let mut chain = vec![
            format!("atrim=duration={}", seconds_f64(audio_duration)),
            "asetpts=PTS-STARTPTS".to_owned(),
            "aresample=48000:async=1".to_owned(),
            atempo_chain(segment.speed),
            "aformat=channel_layouts=stereo".to_owned(),
        ];
        if delay_seconds > 0.000_000_5 {
            chain.push(format!(
                "adelay={}:all=1",
                (delay_seconds * 1_000.0).round() as u64
            ));
        }
        chain.push(format!("volume={:.8}", source.gain));
        chain.push(format!(
            "pan=stereo|c0={pan_left:.8}*c0|c1={pan_right:.8}*c1"
        ));
        let output_duration = (duration * 1_000.0).round() as u64;
        if segment.audio_fade_in_ms > 0 && segment.audio_fade_in_ms < output_duration {
            chain.push(format!(
                "afade=t=in:st=0:d={}",
                seconds(segment.audio_fade_in_ms)
            ));
        }
        if segment.audio_fade_out_ms > 0 && segment.audio_fade_out_ms < output_duration {
            chain.push(format!(
                "afade=t=out:st={}:d={}",
                seconds(output_duration.saturating_sub(segment.audio_fade_out_ms)),
                seconds(segment.audio_fade_out_ms)
            ));
        }
        chain.push(format!(
            "apad=whole_dur={},atrim=duration={},asetpts=PTS-STARTPTS",
            seconds_f64(duration),
            seconds_f64(duration)
        ));
        filters.push(format!(
            "[{input_index}:a:{}]{}[{label}]",
            source.track_id,
            chain.join(",")
        ));
    }
    if labels.len() == 1 {
        filters.push(format!("{}anull[a{input_index}]", labels[0]));
    } else {
        filters.push(format!(
            "{}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0[a{input_index}]",
            labels.join(""),
            labels.len()
        ));
    }
    Ok(filters)
}

fn atempo_chain(speed: f64) -> String {
    let mut remaining = speed;
    let mut tempos = Vec::new();
    while remaining > 2.0 {
        tempos.push(2.0);
        remaining /= 2.0;
    }
    while remaining < 0.5 {
        tempos.push(0.5);
        remaining /= 0.5;
    }
    tempos.push(remaining);
    tempos
        .into_iter()
        .map(|value| format!("atempo={value:.8}"))
        .collect::<Vec<_>>()
        .join(",")
}

// ------------------------------------------------------- companion audio
//
// A companion file (for example the microphone file a recorder writes beside
// the video) is a separate FFmpeg input, not an embedded stream. Its source
// interval for a segment covering `[start_ms, end_ms)` is
// `[start_ms - offset_ms, end_ms - offset_ms)`; positions before zero and past
// the file's end are silence. Playback speed is applied exactly like an
// embedded stream (`atempo`), never by stretching to the video duration.

/// One segment track fed by a shared companion file.
#[derive(Clone, Debug)]
struct CompanionConsumer {
    segment_index: usize,
    track_id: u32,
    /// Position of the file in the export's companion input list.
    input_position: usize,
    /// FFmpeg input index (after segment and independent-clip inputs).
    input_index: usize,
    split_slot: usize,
    split_count: usize,
}

/// Deduplicated companion inputs, in FFmpeg `-i` order.
#[derive(Clone, Debug, Default)]
struct CompanionPlan {
    inputs: Vec<PathBuf>,
    consumers: Vec<CompanionConsumer>,
}

impl CompanionPlan {
    fn consumer(&self, segment_index: usize, track_id: u32) -> Option<&CompanionConsumer> {
        self.consumers.iter().find(|consumer| {
            consumer.segment_index == segment_index && consumer.track_id == track_id
        })
    }

    /// The filtergraph input label for one branch. A file used by several
    /// segments is split once so every branch keeps its own trim.
    fn stream_label(&self, consumer: &CompanionConsumer) -> String {
        if consumer.split_count <= 1 {
            format!("{}:a:0", consumer.input_index)
        } else {
            format!("cp{}_{}", consumer.input_position, consumer.split_slot)
        }
    }

    /// `asplit` lines for companion files that feed more than one branch.
    fn split_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for (position, _) in self.inputs.iter().enumerate() {
            let consumers = self
                .consumers
                .iter()
                .filter(|consumer| consumer.input_position == position)
                .collect::<Vec<_>>();
            if consumers.len() <= 1 {
                continue;
            }
            let labels = consumers
                .iter()
                .map(|consumer| format!("[cp{}_{}]", position, consumer.split_slot))
                .collect::<String>();
            lines.push(format!(
                "[{}:a:0]asplit={}{labels}",
                consumers[0].input_index,
                consumers.len()
            ));
        }
        lines
    }
}

/// Path used as the deduplication key and FFmpeg input. Resolution makes the
/// graph independent of the export's working directory.
fn companion_input_path(path: &Path) -> PathBuf {
    path.canonicalize()
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Companion tracks of one segment that may sound in an exported mix.
///
/// Companions are never part of an embedded combined mix, so they join both
/// Combined and Individual routing. Lane solo silences every segment source
/// exactly like embedded tracks, and the export never applies a transient
/// segment solo.
fn export_companion_sources(
    segment: &Segment,
    solo: SegmentSolo,
) -> Vec<(&AudioTrackSettings, &CompanionAudio)> {
    if solo.segment_track.is_some() || solo.any_lane_soloed {
        return Vec::new();
    }
    segment
        .audio_tracks
        .iter()
        .filter(|track| track.enabled && !track.removed && !track.muted)
        .filter_map(|track| {
            if track.companion_unavailable {
                return None;
            }
            track.companion.as_ref().map(|companion| (track, companion))
        })
        .collect()
}

/// True when at least one segment carries an audible companion track.
///
/// Such a project cannot reuse its source file directly: that file has no
/// companion audio, so the microphone would silently disappear.
fn project_has_companion_tracks(project: &Project) -> bool {
    project.segments.iter().any(|segment| {
        segment.audio_tracks.iter().any(|track| {
            track.companion.is_some()
                && !track.companion_unavailable
                && track.enabled
                && !track.removed
                && !track.muted
        })
    })
}

/// Fails early with a clear message when an audible companion file is gone.
/// A removed, muted or disabled companion may legitimately be missing.
fn validate_companion_files(project: &Project) -> Result<()> {
    for (index, segment) in project.segments.iter().enumerate() {
        for track in &segment.audio_tracks {
            let Some(companion) = &track.companion else {
                continue;
            };
            if !track.enabled || track.removed || track.muted || track.companion_unavailable {
                continue;
            }
            ensure!(
                companion.path.is_file(),
                "segment {index} companion audio is missing: {}",
                companion.path.display()
            );
        }
    }
    Ok(())
}

/// Builds the deduplicated companion input list.
///
/// `base_index` is the FFmpeg input index the first companion follows (segment
/// inputs, then independent audio clips). Order is first appearance across
/// segments, which both the filter graph and the FFmpeg command share.
fn companion_plan(prepared: &PreparedExport, base_index: usize) -> CompanionPlan {
    let solo = SegmentSolo {
        segment_track: None,
        any_lane_soloed: prepared.project.audio_lanes.iter().any(|lane| lane.solo),
    };
    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut counts: Vec<usize> = Vec::new();
    let mut consumers = Vec::new();
    for (segment_index, segment) in prepared.project.segments.iter().enumerate() {
        for (settings, companion) in export_companion_sources(segment, solo) {
            let key = companion_input_path(&companion.path);
            let input_position = match inputs.iter().position(|path| path == &key) {
                Some(position) => position,
                None => {
                    inputs.push(key);
                    counts.push(0);
                    inputs.len() - 1
                }
            };
            counts[input_position] += 1;
            consumers.push(CompanionConsumer {
                segment_index,
                track_id: settings.track_id,
                input_position,
                input_index: base_index + input_position,
                split_slot: 0,
                split_count: 0,
            });
        }
    }
    let mut used = vec![0_usize; inputs.len()];
    for consumer in &mut consumers {
        consumer.split_slot = used[consumer.input_position];
        used[consumer.input_position] += 1;
        consumer.split_count = counts[consumer.input_position];
    }
    CompanionPlan { inputs, consumers }
}

/// Trim/offset/pad/speed/gain/pan/fade chain for one companion branch.
///
/// `graph_source_ms` is the source timestamp where the filter graph's zero
/// time starts (the segment's first selected video frame), so the companion's
/// position at graph zero is `graph_source_ms - offset_ms`.
fn companion_audio_chain(
    segment: &Segment,
    settings: &AudioTrackSettings,
    companion: &CompanionAudio,
    graph_source_ms: f64,
    duration: f64,
) -> String {
    let duration = duration.max(0.000_001);
    let speed = segment.effective_speed();
    let source_span_ms = duration * speed * 1_000.0;
    let companion_start_ms = graph_source_ms - companion.offset_ms as f64;
    let companion_end_ms = companion_start_ms + source_span_ms;
    let starts_past_file =
        companion.duration_ms > 0 && companion_start_ms >= companion.duration_ms as f64;
    if starts_past_file || companion_end_ms <= 0.0 {
        // The whole segment falls outside the companion file: keep the branch
        // connected to its input but emit exact silence for the segment.
        return format!(
            "volume=0,aformat=channel_layouts=stereo,atrim=duration={duration:.9},apad=whole_dur={duration:.9},atrim=duration={duration:.9},asetpts=PTS-STARTPTS"
        );
    }

    let mut chain = vec!["asetpts=PTS-STARTPTS".to_owned()];
    if companion_start_ms < 0.0 {
        // The file starts after graph zero: keep `-start` ms of leading
        // silence and read the file from its first sample.
        let lead_ms = (-companion_start_ms).round().max(0.0) as u64;
        chain.push(format!(
            "atrim=start=0.000000000:end={:.9}",
            companion_end_ms.max(0.0) / 1_000.0
        ));
        chain.push("asetpts=PTS-STARTPTS".to_owned());
        if lead_ms > 0 {
            chain.push(format!("adelay={lead_ms}:all=1"));
        }
    } else {
        chain.push(format!(
            "atrim=start={:.9}:end={:.9}",
            companion_start_ms / 1_000.0,
            companion_end_ms / 1_000.0
        ));
        chain.push("asetpts=PTS-STARTPTS".to_owned());
    }
    chain.push("aresample=48000:async=1".to_owned());
    if let Some(tempo) = export_speed_chain(speed) {
        chain.push(tempo);
    }
    chain.push("aformat=channel_layouts=stereo".to_owned());
    let pan_left = if settings.pan > 0.0 {
        1.0 - settings.pan
    } else {
        1.0
    };
    let pan_right = if settings.pan < 0.0 {
        1.0 + settings.pan
    } else {
        1.0
    };
    chain.push(format!("volume={:.8}", clamp_gain(settings.gain)));
    chain.push(format!(
        "pan=stereo|c0={pan_left:.8}*c0|c1={pan_right:.8}*c1"
    ));
    let output_duration = (duration * 1_000.0).round() as u64;
    if segment.audio_fade_in_ms > 0 && segment.audio_fade_in_ms < output_duration {
        chain.push(format!(
            "afade=t=in:st=0:d={}",
            seconds(segment.audio_fade_in_ms)
        ));
    }
    if segment.audio_fade_out_ms > 0 && segment.audio_fade_out_ms < output_duration {
        chain.push(format!(
            "afade=t=out:st={}:d={}",
            seconds(output_duration.saturating_sub(segment.audio_fade_out_ms)),
            seconds(segment.audio_fade_out_ms)
        ));
    }
    chain.push(format!(
        "apad=whole_dur={},atrim=duration={},asetpts=PTS-STARTPTS",
        seconds_f64(duration),
        seconds_f64(duration)
    ));
    chain.join(",")
}

fn clamp_gain(gain: f64) -> f64 {
    if gain.is_finite() && gain >= 0.0 {
        gain
    } else {
        0.0
    }
}

/// Companion branches for one segment, mixed with the embedded result `[aN]`
/// into `[amiN]`. Returns an empty vector when the segment has no audible
/// companion (the embedded label then stays in use).
fn companion_segment_filters(
    plan: &CompanionPlan,
    segment_index: usize,
    segment: &Segment,
    timing: SegmentTiming,
    duration: f64,
    solo: SegmentSolo,
) -> Vec<String> {
    let sources = export_companion_sources(segment, solo);
    if sources.is_empty() {
        return Vec::new();
    }
    let graph_source_ms = timing.first_frame_seconds * 1_000.0;
    let mut filters = Vec::new();
    let mut labels = vec![format!("[a{segment_index}]")];
    for (slot, (settings, companion)) in sources.iter().enumerate() {
        let Some(consumer) = plan.consumer(segment_index, settings.track_id) else {
            continue;
        };
        let source_label = plan.stream_label(consumer);
        let chain = companion_audio_chain(segment, settings, companion, graph_source_ms, duration);
        let label = format!("c{segment_index}_{slot}");
        filters.push(format!("[{source_label}]{chain}[{label}]"));
        labels.push(format!("[{label}]"));
    }
    if labels.len() == 1 {
        return Vec::new();
    }
    // `duration=first` keeps the embedded (already duration-padded) branch as
    // the reference length so a short or long companion cannot stretch the cut.
    filters.push(format!(
        "{}amix=inputs={}:duration=first:dropout_transition=0:normalize=0[ami{segment_index}]",
        labels.concat(),
        labels.len()
    ));
    filters
}

/// True when `track_id` addresses a companion file rather than an embedded
/// stream of the segment's video.
fn is_companion_track(track_id: u32) -> bool {
    track_id >= COMPANION_TRACK_ID_BASE
}

/// Recorder label that identifies an embedded microphone stream.
///
/// Recordings write names such as `Microphone`, `Mic` or `Microphone (USB)`.
/// The prefix test avoids matching unrelated words that merely contain "mic"
/// (for example "Dynamic").
fn is_microphone_label(name: &str) -> bool {
    let normalized = name.trim().to_ascii_lowercase();
    normalized.starts_with("mic") || normalized.contains("microphone")
}

fn add_blur_filter(
    graph: &mut Vec<String>,
    input: &str,
    region: &BlurRegion,
    shape: &OutputShape,
    timeline_duration: u64,
    index: usize,
) -> Result<String> {
    ensure!(
        region.start_ms < region.end_ms,
        "blur region {} has an empty or reversed time range",
        region.id
    );
    // Drafts created before ripple edits can retain effects past the current
    // duration. Treat the shortened timeline as the effective clip boundary.
    if region.start_ms >= timeline_duration {
        return Ok(input.to_owned());
    }
    let effective_end = region.end_ms.min(timeline_duration);
    let x = (region.x * shape.width as f64).round() as u32;
    let y = (region.y * shape.height as f64).round() as u32;
    let width = ((region.width * shape.width as f64).round() as u32)
        .min(shape.width.saturating_sub(x))
        .max(2);
    let height = ((region.height * shape.height as f64).round() as u32)
        .min(shape.height.saturating_sub(y))
        .max(2);
    let radius = (region.strength.round() as u32)
        .clamp(1, MAX_BLUR_RADIUS)
        .min(width.min(height) / 2)
        .max(1);
    let base = format!("blur_base_{index}");
    let patch = format!("blur_patch_{index}");
    let output = format!("blur_out_{index}");
    graph.push(format!("[{input}]split=2[{base}][blur_source_{index}]"));
    let chroma_radius = (radius / 2).min(10);
    graph.push(format!(
        "[blur_source_{index}]crop={width}:{height}:{x}:{y},boxblur=luma_radius={radius}:luma_power=2:chroma_radius={chroma_radius}:chroma_power=2[{patch}]"
    ));
    graph.push(format!(
        "[{base}][{patch}]overlay=x={x}:y={y}:eof_action=pass:shortest=0:repeatlast=1:enable='gte(t,{:.6})*lt(t,{:.6})'[{output}]",
        region.start_ms as f64 / 1_000.0,
        effective_end as f64 / 1_000.0
    ));
    Ok(output)
}

fn add_ass_text_filter(
    graph: &mut Vec<String>,
    input: &str,
    overlays: &[TextOverlay],
    shape: &OutputShape,
    timeline_duration: u64,
    temporary_directory: &Path,
) -> Result<String> {
    let cfr_fps = (!shape.native_frame_timing).then_some(shape.fps);
    let Some(script) = text_render::script(
        overlays,
        timeline_duration,
        shape.width,
        shape.height,
        cfr_fps,
    )?
    else {
        return Ok(input.to_owned());
    };
    let filename = "overlays.ass";
    fs::write(temporary_directory.join(filename), script)
        .context("Write ASS text overlay document")?;

    let fonts_name = "overlay-fonts";
    let fonts_directory = temporary_directory.join(fonts_name);
    fs::create_dir_all(&fonts_directory).context("Create ASS font directory")?;
    for (index, overlay) in overlays.iter().enumerate() {
        if overlay.text.is_empty()
            || overlay.start_ms >= timeline_duration
            || overlay.end_ms.min(timeline_duration) <= overlay.start_ms
        {
            continue;
        }
        let font_source = text_render::resolved_font_file(overlay)?;
        let extension = font_source
            .extension()
            .and_then(|value| value.to_str())
            .filter(|value| matches!(*value, "ttf" | "otf" | "ttc" | "otc"))
            .unwrap_or("ttf");
        let font_filename = format!("font-{index}.{extension}");
        fs::copy(&font_source, fonts_directory.join(font_filename))
            .with_context(|| format!("Copy font {}", font_source.display()))?;
    }

    let output = "text_out";
    graph.push(format!(
        "[{input}]subtitles=filename={filename}:fontsdir={fonts_name}[{output}]"
    ));
    Ok(output.to_owned())
}

#[derive(Debug, Deserialize)]
struct ProbeDocument {
    #[serde(default)]
    format: Option<ProbeFormat>,
    #[serde(default)]
    streams: Vec<ProbeStream>,
}

#[derive(Debug, Deserialize)]
struct ProbeFormat {
    #[serde(default)]
    duration: Option<String>,
    #[serde(default)]
    format_name: Option<String>,
    #[serde(default)]
    size: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ProbeStream {
    #[serde(default)]
    codec_type: Option<String>,
    #[serde(default)]
    codec_name: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    avg_frame_rate: Option<String>,
    #[serde(default)]
    r_frame_rate: Option<String>,
    #[serde(default)]
    pix_fmt: Option<String>,
    #[serde(default)]
    color_transfer: Option<String>,
    #[serde(default)]
    color_primaries: Option<String>,
    #[serde(default)]
    color_space: Option<String>,
}

fn probe_document(ffprobe: &Path, path: &Path) -> Result<ProbeDocument> {
    let mut command = media_command(ffprobe);
    command
        .args([
            "-v",
            "error",
            "-show_format",
            "-show_streams",
            "-of",
            "json",
        ])
        .arg(path);
    let output = command
        .output()
        .with_context(|| format!("Probe completed export {}", path.display()))?;
    ensure!(
        output.status.success(),
        "FFprobe could not read the completed export: {}",
        output_tail(&output.stderr)
    );
    ensure!(
        output.stdout.len() <= PROBE_OUTPUT_LIMIT,
        "FFprobe validation output is unexpectedly large"
    );
    serde_json::from_slice(&output.stdout).context("Parse FFprobe validation output")
}

fn probe_validation(
    ffprobe: &Path,
    path: &Path,
    shape: &OutputShape,
    expected_duration_ms: Option<u64>,
    expected_container: Option<OutputContainer>,
    cancel: &CancellationToken,
) -> Result<ValidationReport> {
    cancel.check()?;
    let document = probe_document(ffprobe, path)?;
    validate_probe_document(
        &document,
        shape,
        expected_duration_ms,
        expected_container,
        None,
    )?;
    validation_from_document(&document, shape)
}

fn validate_candidate(
    ffmpeg: &Path,
    ffprobe: &Path,
    path: &Path,
    shape: &OutputShape,
    expected_duration_ms: u64,
    expected_container: OutputContainer,
    cancel: &CancellationToken,
) -> Result<ValidationReport> {
    cancel.check()?;
    let metadata = fs::metadata(path).context("Read completed export metadata")?;
    ensure!(
        metadata.is_file() && metadata.len() > 0,
        "FFmpeg produced no output"
    );
    let document = probe_document(ffprobe, path)?;
    validate_probe_document(
        &document,
        shape,
        Some(expected_duration_ms),
        Some(expected_container),
        Some(metadata.len()),
    )?;
    let mut report = validation_from_document(&document, shape)?;

    let mut command = media_command(ffmpeg);
    command
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(path)
        .args(["-map", "0", "-xerror"])
        .args(["-progress", "pipe:1", "-nostats", "-f", "null"])
        .arg(if cfg!(windows) { "NUL" } else { "/dev/null" });
    let total = report.duration_ms;
    run_ffmpeg_observed(
        &mut command,
        ExportStage::Validating,
        total,
        cancel,
        &mut |_| {},
        "Decoding completed export",
    )?;
    report.decoded_cleanly = true;
    Ok(report)
}

fn validate_probe_document(
    document: &ProbeDocument,
    shape: &OutputShape,
    expected_duration_ms: Option<u64>,
    expected_container: Option<OutputContainer>,
    expected_size: Option<u64>,
) -> Result<()> {
    let format = document
        .format
        .as_ref()
        .context("The completed export has no container metadata")?;
    let duration = format
        .duration
        .as_deref()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .context("The completed export has no positive duration")?;
    let duration_ms = (duration * 1_000.0).round() as u64;
    if let Some(expected) = expected_duration_ms {
        let frame_ms = 1_000.0 / shape.fps.max(1.0);
        let tolerance_ms = (frame_ms + 5.0).ceil() as u64;
        ensure!(
            duration_ms.abs_diff(expected) <= tolerance_ms,
            "The completed export is {} ms, expected {} ms within {} ms",
            duration_ms,
            expected,
            tolerance_ms
        );
    }
    if let Some(container) = expected_container {
        let names = format.format_name.as_deref().unwrap_or_default();
        ensure!(
            names.split(',').any(|name| name == container.format_name()),
            "The completed export has unexpected container {}",
            names
        );
    }
    if let Some(size) = expected_size {
        let probed_size = format
            .size
            .as_deref()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or_default();
        ensure!(
            probed_size > 0 && probed_size <= size,
            "The completed export is truncated"
        );
    }
    let video = document
        .streams
        .iter()
        .find(|stream| stream.codec_type.as_deref() == Some("video"))
        .context("The completed export has no video stream")?;
    ensure!(
        video.width == Some(shape.width) && video.height == Some(shape.height),
        "The completed export is {}x{}, expected {}x{}",
        video.width.unwrap_or_default(),
        video.height.unwrap_or_default(),
        shape.width,
        shape.height
    );
    let codec = video.codec_name.as_deref().unwrap_or_default();
    ensure!(!codec.is_empty(), "The completed export has no video codec");
    let fps = parse_rate(video.avg_frame_rate.as_deref())
        .or_else(|| parse_rate(video.r_frame_rate.as_deref()))
        .context("The completed export has no frame rate")?;
    if !shape.native_frame_timing {
        ensure!(
            (fps - shape.fps).abs() <= shape.fps.max(1.0) * 0.01 + 0.01,
            "The completed export is {} FPS, expected about {} FPS",
            format_rate(fps),
            format_rate(shape.fps)
        );
    }
    if let Some(color) = &shape.color {
        ensure!(
            video
                .color_transfer
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case(&color.transfer)),
            "The completed export color transfer is {:?}, expected {}",
            video.color_transfer,
            color.transfer
        );
        ensure!(
            video
                .color_primaries
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case(&color.primaries)),
            "The completed export color primaries are {:?}, expected {}",
            video.color_primaries,
            color.primaries
        );
        ensure!(
            video
                .color_space
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case(&color.space)),
            "The completed export color matrix is {:?}, expected {}",
            video.color_space,
            color.space
        );
    }
    if shape.hdr {
        let pixel_format = video.pix_fmt.as_deref().unwrap_or_default();
        ensure!(
            pixel_format.contains("10") || pixel_format.eq_ignore_ascii_case("p010le"),
            "The completed HDR export is not a 10-bit pixel format: {pixel_format}"
        );
    }
    ensure!(
        document
            .streams
            .iter()
            .any(|stream| stream.codec_type.as_deref() == Some("audio")),
        "The completed export has no audio stream"
    );
    let _ = duration;
    Ok(())
}

fn validation_from_document(
    document: &ProbeDocument,
    shape: &OutputShape,
) -> Result<ValidationReport> {
    let duration_ms = document
        .format
        .as_ref()
        .and_then(|format| format.duration.as_deref())
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .map(|seconds| (seconds * 1_000.0).round() as u64)
        .context("The completed export has no duration")?;
    let video = document
        .streams
        .iter()
        .find(|stream| stream.codec_type.as_deref() == Some("video"))
        .context("The completed export has no video stream")?;
    Ok(ValidationReport {
        duration_ms,
        width: video.width.unwrap_or(shape.width),
        height: video.height.unwrap_or(shape.height),
        fps: parse_rate(video.avg_frame_rate.as_deref())
            .or_else(|| parse_rate(video.r_frame_rate.as_deref()))
            .unwrap_or(shape.fps),
        video_codec: video.codec_name.clone().unwrap_or_default(),
        audio_streams: document
            .streams
            .iter()
            .filter(|stream| stream.codec_type.as_deref() == Some("audio"))
            .count(),
        decoded_cleanly: false,
        variable_frame_rate: shape.native_frame_timing,
        color_transfer: video.color_transfer.clone(),
        color_primaries: video.color_primaries.clone(),
        color_space: video.color_space.clone(),
    })
}

fn parse_rate(value: Option<&str>) -> Option<f64> {
    let value = value?;
    if let Some((numerator, denominator)) = value.split_once('/') {
        let numerator = numerator.parse::<f64>().ok()?;
        let denominator = denominator.parse::<f64>().ok()?;
        if denominator.abs() > f64::EPSILON {
            return Some(numerator / denominator).filter(|rate| rate.is_finite() && *rate > 0.0);
        }
        None
    } else {
        value
            .parse::<f64>()
            .ok()
            .filter(|rate| rate.is_finite() && *rate > 0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::ColorMetadata;
    use crate::project::{AudioMode, AudioTrackSettings};
    use std::env;

    #[test]
    fn new_import_default_routes_only_the_default_stream_through_export() -> Result<()> {
        use crate::library::{AudioTrack, initial_audio_track_settings_from_sources};
        use std::collections::BTreeMap;

        let sources = vec![
            AudioTrack {
                index: 0,
                name: "Audio 1".to_owned(),
                codec: "aac".to_owned(),
                ..AudioTrack::default()
            },
            AudioTrack {
                index: 1,
                name: "Audio 2".to_owned(),
                codec: "aac".to_owned(),
                disposition: BTreeMap::from([("default".to_owned(), true)]),
                ..AudioTrack::default()
            },
            AudioTrack {
                index: 2,
                name: "Audio 3".to_owned(),
                codec: "aac".to_owned(),
                ..AudioTrack::default()
            },
        ];
        let mut segment = Segment::full(PathBuf::from("synthetic.mkv"), 2_000);
        segment.audio_tracks = initial_audio_track_settings_from_sources(&sources);
        let info = MediaInfo {
            duration_ms: 2_000,
            width: 1280,
            height: 720,
            display_width: 1280,
            display_height: 720,
            rotation_degrees: 0,
            sample_aspect_ratio: (1, 1),
            fps: 30.0,
            video_codec: "h264".to_owned(),
            audio_tracks: sources,
            hdr: false,
            color: ColorMetadata::default(),
        };
        let timing = SourceTiming {
            video_start_seconds: 0.0,
            audio_start_seconds: BTreeMap::from([(0, 0.0), (1, 0.0), (2, 0.0)]),
        };

        let filters = audio_filters(
            0,
            &segment,
            &info,
            &timing,
            SegmentTiming {
                first_frame_seconds: 0.0,
                native_duration_seconds: None,
                native_frames: None,
            },
            2.0,
            SegmentSolo::default(),
        )?;
        let graph = filters.join(";");

        assert!(graph.contains("[0:a:1]"));
        assert!(!graph.contains("[0:a:0]"));
        assert!(!graph.contains("[0:a:2]"));
        assert!(graph.contains("amix=") || graph.contains("[a0]"));
        Ok(())
    }

    /// Export must route only the combined source by default and must follow the same
    /// enabled/mute/gain selection as the preview mixer. This uses the real Medal WARDOGS
    /// five-stream layout: All Audio plus four production stems.
    #[test]
    fn default_export_routes_only_the_combined_source() -> Result<()> {
        use crate::library::{AudioTrack, initial_audio_track_settings_from_sources};
        use std::collections::BTreeMap;

        let names = [
            "All Audio",
            "WardogsClient-Win64-Shipping",
            "Discord",
            "Elgato.WaveLink",
            "Microphone",
        ];
        let sources = names
            .iter()
            .enumerate()
            .map(|(index, name)| AudioTrack {
                index: index as u32,
                name: (*name).to_owned(),
                codec: "aac".to_owned(),
                channels: 2,
                sample_rate: Some(48_000),
                disposition: if index == 0 {
                    BTreeMap::from([("default".to_owned(), true)])
                } else {
                    BTreeMap::new()
                },
                ..AudioTrack::default()
            })
            .collect::<Vec<_>>();
        let settings = initial_audio_track_settings_from_sources(&sources);
        let info = MediaInfo {
            duration_ms: 10_000,
            width: 2560,
            height: 1440,
            display_width: 2560,
            display_height: 1440,
            rotation_degrees: 0,
            sample_aspect_ratio: (1, 1),
            fps: 30.0,
            video_codec: "hevc".to_owned(),
            audio_tracks: sources,
            hdr: false,
            color: ColorMetadata::default(),
        };
        let timing = SourceTiming {
            video_start_seconds: 0.0,
            audio_start_seconds: (0..5).map(|index| (index as u32, 0.0)).collect(),
        };
        let segment_timing = SegmentTiming {
            first_frame_seconds: 0.0,
            native_duration_seconds: None,
            native_frames: None,
        };

        let export_graph =
            |tracks: &[AudioTrackSettings], mode: Option<AudioMode>| -> Result<String> {
                let mut segment = Segment::full(PathBuf::from("wardogs.mp4"), 10_000);
                segment.audio_tracks = tracks.to_vec();
                segment.audio_mode = mode;
                Ok(audio_filters(
                    0,
                    &segment,
                    &info,
                    &timing,
                    segment_timing,
                    10.0,
                    SegmentSolo::default(),
                )?
                .join(";"))
            };

        let default_graph = export_graph(&settings, None)?;
        assert!(default_graph.contains("[0:a:0]"));
        for ordinal in 1..5 {
            assert!(!default_graph.contains(&format!("[0:a:{ordinal}]")));
        }
        assert!(default_graph.contains("anull[a0]"));

        // Individual mode mixes only the enabled, unmuted stems at their gains and
        // never the combined stream that already contains them.
        let mut stems = settings.clone();
        for track in &mut stems {
            track.enabled = matches!(track.name.as_str(), "All Audio" | "Discord" | "Microphone");
            if track.name == "All Audio" {
                continue;
            }
            if track.enabled {
                track.gain = 0.5;
            }
        }
        let stem_graph = export_graph(&stems, Some(AudioMode::Individual))?;
        assert!(!stem_graph.contains("[0:a:0]"));
        assert!(!stem_graph.contains("[0:a:1]"));
        assert!(stem_graph.contains("[0:a:2]"));
        assert!(!stem_graph.contains("[0:a:3]"));
        assert!(stem_graph.contains("[0:a:4]"));
        assert!(stem_graph.contains("amix=inputs=2:duration=longest"));
        assert_eq!(stem_graph.matches("volume=0.50000000").count(), 2);

        // Explicit Combined keeps only the mix stream even when stems stay enabled.
        let combined_graph = export_graph(&stems, Some(AudioMode::Combined))?;
        assert!(combined_graph.contains("[0:a:0]"));
        for ordinal in 1..5 {
            assert!(!combined_graph.contains(&format!("[0:a:{ordinal}]")));
        }
        Ok(())
    }

    #[test]
    fn export_removed_sources_are_silent() -> Result<()> {
        use crate::library::AudioTrack;

        let info = MediaInfo {
            duration_ms: 2_000,
            width: 320,
            height: 180,
            display_width: 320,
            display_height: 180,
            rotation_degrees: 0,
            sample_aspect_ratio: (1, 1),
            fps: 30.0,
            video_codec: "h264".to_owned(),
            audio_tracks: vec![AudioTrack {
                index: 0,
                name: "Microphone".to_owned(),
                ..AudioTrack::default()
            }],
            hdr: false,
            color: ColorMetadata::default(),
        };
        let timing = SourceTiming {
            video_start_seconds: 0.0,
            audio_start_seconds: BTreeMap::from([(0, 0.0)]),
        };
        let segment_timing = SegmentTiming {
            first_frame_seconds: 0.0,
            native_duration_seconds: None,
            native_frames: None,
        };

        let mut removed = Segment::full(PathBuf::from("mic.mp4"), 2_000);
        removed.audio_tracks = vec![AudioTrackSettings {
            track_id: 0,
            name: "Microphone".to_owned(),
            enabled: true,
            removed: true,
            ..AudioTrackSettings::default()
        }];
        let graph = audio_filters(
            0,
            &removed,
            &info,
            &timing,
            segment_timing,
            2.0,
            SegmentSolo::default(),
        )?
        .join(";");
        assert!(
            !graph.contains("[0:a:0]"),
            "removed mic must be silent: {graph}"
        );
        assert!(graph.contains("anullsrc=r=48000"));

        // Lane solo silences every non-soloed embedded source.
        let mut present = Segment::full(PathBuf::from("mic.mp4"), 2_000);
        present.audio_tracks = vec![AudioTrackSettings {
            track_id: 0,
            name: "Microphone".to_owned(),
            enabled: true,
            ..AudioTrackSettings::default()
        }];
        let soloed = SegmentSolo {
            segment_track: None,
            any_lane_soloed: true,
        };
        let graph =
            audio_filters(0, &present, &info, &timing, segment_timing, 2.0, soloed)?.join(";");
        assert!(graph.contains("anullsrc=r=48000"));
        Ok(())
    }

    fn prepared_for_graph(project: Project, info: MediaInfo) -> PreparedExport {
        let path = project.segments[0].path.clone();
        let segment_count = project.segments.len();
        PreparedExport {
            project,
            sources: BTreeMap::from([(path.clone(), info)]),
            source_timing: BTreeMap::from([(
                path,
                SourceTiming {
                    video_start_seconds: 0.0,
                    audio_start_seconds: BTreeMap::new(),
                },
            )]),
            segment_timing: vec![
                SegmentTiming {
                    first_frame_seconds: 0.0,
                    native_duration_seconds: None,
                    native_frames: None,
                };
                segment_count
            ],
        }
    }

    fn graph_info() -> MediaInfo {
        MediaInfo {
            duration_ms: 10_000,
            width: 320,
            height: 180,
            display_width: 320,
            display_height: 180,
            rotation_degrees: 0,
            sample_aspect_ratio: (1, 1),
            fps: 30.0,
            video_codec: "h264".to_owned(),
            audio_tracks: Vec::new(),
            hdr: false,
            color: ColorMetadata::default(),
        }
    }

    #[test]
    fn external_clip_filters_apply_offset_trim_tempo_fades_and_cut() -> Result<()> {
        let path = PathBuf::from("source.mp4");
        let mut project = Project::new(path, 10_000);
        project.add_audio_clip(PathBuf::from("a.wav"), None, 3_000, 2_500, None)?;
        {
            let clip = &mut project.audio_clips[0];
            clip.source_start_ms = 1_000;
            clip.source_end_ms = 3_000;
            clip.speed = 2.0;
            clip.gain = 0.5;
            clip.fade_in_ms = 100;
            clip.fade_out_ms = 200;
        }
        // Starts at 9 s; its 5 s span is hard-cut to the 10 s video end.
        project.add_audio_clip(PathBuf::from("b.wav"), None, 5_000, 9_000, None)?;

        let prepared = prepared_for_graph(project, graph_info());
        let settings = ExportSettings {
            destination: PathBuf::from("out.mp4"),
            preset: ExportPreset::Custom,
            codec: Codec::H264,
            width: Some(320),
            height: Some(180),
            fps: Some(30.0),
            cut_mode: CutMode::Reencode,
            ..ExportSettings::default()
        };
        let shape = OutputShape {
            width: 320,
            height: 180,
            fps: 30.0,
            hdr: false,
            native_frame_timing: false,
            color: None,
        };
        let directory = tempfile::tempdir()?;
        let graph = build_filter_graph(&prepared, &settings, &shape, directory.path())?;

        assert!(
            graph.contains("[1:a:0]atrim=start=1.000000000:end=3.000000000"),
            "{graph}"
        );
        assert!(graph.contains("atempo=2.00000000"), "{graph}");
        assert!(graph.contains("volume=0.50000000"), "{graph}");
        assert!(graph.contains("afade=t=in:st=0:d=0.100000"), "{graph}");
        assert!(
            graph.contains("afade=t=out:st=0.800000:d=0.200000"),
            "{graph}"
        );
        assert!(graph.contains("adelay=2500:all=1"), "{graph}");
        // Both clips are capped at the video end (clip B: 9 s..10 s).
        assert_eq!(
            graph.matches("atrim=duration=1.000000000").count(),
            2,
            "{graph}"
        );
        assert!(graph.contains("adelay=9000:all=1"), "{graph}");
        // Normalisation-free mix whose length follows the video timeline.
        assert!(
            graph.contains("[joined_a][xc0][xc1]amix=inputs=3:duration=first:dropout_transition=0:normalize=0[xm]"),
            "{graph}"
        );
        assert!(graph.contains("[xm]volume=1.00000000"));
        Ok(())
    }

    fn companion_audio_track(
        track_id: u32,
        path: &str,
        offset_ms: i64,
        duration_ms: u64,
    ) -> AudioTrackSettings {
        AudioTrackSettings {
            track_id,
            name: "Microphone".to_owned(),
            companion: Some(crate::companion_audio::CompanionAudio {
                path: PathBuf::from(path),
                offset_ms,
                duration_ms,
                ..crate::companion_audio::CompanionAudio::default()
            }),
            ..AudioTrackSettings::default()
        }
    }

    fn desktop_track(track_id: u32, name: &str) -> AudioTrackSettings {
        AudioTrackSettings {
            track_id,
            name: name.to_owned(),
            ..AudioTrackSettings::default()
        }
    }

    fn companion_info() -> MediaInfo {
        MediaInfo {
            duration_ms: 10_000,
            width: 320,
            height: 180,
            display_width: 320,
            display_height: 180,
            rotation_degrees: 0,
            sample_aspect_ratio: (1, 1),
            fps: 30.0,
            video_codec: "h264".to_owned(),
            audio_tracks: vec![crate::library::AudioTrack {
                index: 0,
                name: "Desktop".to_owned(),
                codec: "aac".to_owned(),
                ..crate::library::AudioTrack::default()
            }],
            hdr: false,
            color: ColorMetadata::default(),
        }
    }

    fn graph_shape() -> OutputShape {
        OutputShape {
            width: 320,
            height: 180,
            fps: 30.0,
            hdr: false,
            native_frame_timing: false,
            color: None,
        }
    }

    fn graph_settings() -> ExportSettings {
        ExportSettings {
            destination: PathBuf::from("out.mp4"),
            preset: ExportPreset::Custom,
            width: Some(320),
            height: Some(180),
            fps: Some(30.0),
            cut_mode: CutMode::Reencode,
            ..ExportSettings::default()
        }
    }

    #[test]
    fn companion_positive_offset_pads_and_mixes_once_with_embedded_audio() -> Result<()> {
        let path = PathBuf::from("source.mp4");
        let mut project = Project::new(path, 10_000);
        project.segments[0].audio_tracks = vec![
            desktop_track(0, "Desktop"),
            companion_audio_track(1000, "C:/clips/mic.m4a", 250, 10_000),
        ];
        let prepared = prepared_for_graph(project, companion_info());
        let directory = tempfile::tempdir()?;
        let graph = build_filter_graph(
            &prepared,
            &graph_settings(),
            &graph_shape(),
            directory.path(),
        )?;

        // The file starts 250 ms after the video: the branch holds silence and
        // trims 9.75 s of source audio.
        assert!(
            graph.contains("[1:a:0]asetpts=PTS-STARTPTS,atrim=start=0.000000000:end=9.750000000"),
            "{graph}"
        );
        assert!(graph.contains("adelay=250:all=1"), "{graph}");
        assert!(graph.contains("[0:a:0]"), "{graph}");
        assert!(!graph.contains(":a:1000"), "{graph}");
        assert!(
            graph.contains(
                "[a0][c0_0]amix=inputs=2:duration=first:dropout_transition=0:normalize=0[ami0]"
            ),
            "{graph}"
        );
        assert!(graph.contains("[ami0]anull[joined_a]"), "{graph}");
        Ok(())
    }

    #[test]
    fn companion_negative_offset_skips_the_files_leading_audio() -> Result<()> {
        let path = PathBuf::from("source.mp4");
        let mut project = Project::new(path, 10_000);
        project.segments[0].audio_tracks = vec![
            desktop_track(0, "Desktop"),
            companion_audio_track(1000, "C:/clips/mic.m4a", -500, 20_000),
        ];
        let prepared = prepared_for_graph(project, companion_info());
        let directory = tempfile::tempdir()?;
        let graph = build_filter_graph(
            &prepared,
            &graph_settings(),
            &graph_shape(),
            directory.path(),
        )?;
        assert!(
            graph.contains("[1:a:0]asetpts=PTS-STARTPTS,atrim=start=0.500000000:end=10.500000000"),
            "{graph}"
        );
        assert!(!graph.contains("adelay=500"), "{graph}");
        Ok(())
    }

    #[test]
    fn shorter_companion_is_padded_to_the_segment_duration() -> Result<()> {
        let path = PathBuf::from("source.mp4");
        let mut project = Project::new(path, 10_000);
        project.segments[0].audio_tracks = vec![
            desktop_track(0, "Desktop"),
            companion_audio_track(1000, "C:/clips/mic.m4a", 0, 3_000),
        ];
        let prepared = prepared_for_graph(project, companion_info());
        let directory = tempfile::tempdir()?;
        let graph = build_filter_graph(
            &prepared,
            &graph_settings(),
            &graph_shape(),
            directory.path(),
        )?;
        assert!(
            graph.contains("apad=whole_dur=10.000000000,atrim=duration=10.000000000"),
            "{graph}"
        );
        Ok(())
    }

    #[test]
    fn companion_that_starts_past_its_file_is_silent_for_that_segment() -> Result<()> {
        let path = PathBuf::from("source.mp4");
        let mut project = Project::new(path, 10_000);
        project.segments[0].start_ms = 5_000;
        project.segments[0].end_ms = 7_000;
        project.segments[0].audio_tracks = vec![
            desktop_track(0, "Desktop"),
            companion_audio_track(1000, "C:/clips/mic.m4a", 0, 4_000),
        ];
        let mut prepared = prepared_for_graph(project, companion_info());
        prepared.segment_timing[0].first_frame_seconds = 5.0;
        let directory = tempfile::tempdir()?;
        let graph = build_filter_graph(
            &prepared,
            &graph_settings(),
            &graph_shape(),
            directory.path(),
        )?;
        assert!(
            graph.contains(
                "volume=0,aformat=channel_layouts=stereo,atrim=duration=2.000000000,apad=whole_dur=2.000000000,atrim=duration=2.000000000"
            ),
            "{graph}"
        );
        Ok(())
    }

    #[test]
    fn split_companion_uses_one_input_split_across_speed_adjusted_segments() -> Result<()> {
        let path = PathBuf::from("source.mp4");
        let tracks = vec![
            desktop_track(0, "Desktop"),
            companion_audio_track(1000, "C:/clips/mic.m4a", 0, 10_000),
        ];
        let mut first = Segment::full(path.clone(), 10_000);
        first.start_ms = 0;
        first.end_ms = 5_000;
        first.speed = 2.0;
        first.audio_tracks = tracks.clone();
        let mut second = Segment::full(path.clone(), 10_000);
        second.start_ms = 5_000;
        second.end_ms = 10_000;
        second.speed = 2.0;
        second.audio_tracks = tracks;
        let mut project = Project::new(path, 10_000);
        project.segments = vec![first, second];
        let mut prepared = prepared_for_graph(project, companion_info());
        prepared.segment_timing[1].first_frame_seconds = 5.0;
        let directory = tempfile::tempdir()?;
        let graph = build_filter_graph(
            &prepared,
            &graph_settings(),
            &graph_shape(),
            directory.path(),
        )?;

        assert!(graph.contains("[2:a:0]asplit=2[cp0_0][cp0_1]"), "{graph}");
        assert!(
            graph.contains("[cp0_0]asetpts=PTS-STARTPTS,atrim=start=0.000000000:end=5.000000000"),
            "{graph}"
        );
        assert!(
            graph.contains("[cp0_1]asetpts=PTS-STARTPTS,atrim=start=5.000000000:end=10.000000000"),
            "{graph}"
        );
        assert_eq!(graph.matches("atempo=2.00000000").count(), 4, "{graph}");
        assert!(graph.contains("[a0][c0_0]amix"), "{graph}");
        assert!(graph.contains("[a1][c1_0]amix"), "{graph}");
        assert_eq!(graph.matches("[2:a:0]").count(), 1, "{graph}");
        Ok(())
    }

    #[test]
    fn companion_is_played_in_combined_mode_without_doubling_the_mix() -> Result<()> {
        let path = PathBuf::from("source.mp4");
        let mut project = Project::new(path, 10_000);
        project.segments[0].audio_tracks = vec![
            desktop_track(0, "All Audio"),
            desktop_track(1, "Discord"),
            companion_audio_track(1000, "C:/clips/mic.m4a", 0, 10_000),
        ];
        project.segments[0].audio_mode = Some(AudioMode::Combined);
        let prepared = prepared_for_graph(project, companion_info_with_mic());
        let directory = tempfile::tempdir()?;
        let graph = build_filter_graph(
            &prepared,
            &graph_settings(),
            &graph_shape(),
            directory.path(),
        )?;
        assert!(graph.contains("[0:a:0]"), "{graph}");
        assert!(!graph.contains("[0:a:1]"), "{graph}");
        assert!(graph.contains("[1:a:0]"), "{graph}");
        assert!(graph.contains("[a0][c0_0]amix=inputs=2"), "{graph}");
        Ok(())
    }

    fn companion_info_with_mic() -> MediaInfo {
        let mut info = companion_info();
        info.audio_tracks.push(crate::library::AudioTrack {
            index: 1,
            name: "Microphone".to_owned(),
            codec: "aac".to_owned(),
            ..crate::library::AudioTrack::default()
        });
        info
    }

    #[test]
    fn companion_replaces_an_embedded_microphone_stream() -> Result<()> {
        let path = PathBuf::from("source.mp4");
        let mut project = Project::new(path, 10_000);
        project.segments[0].audio_tracks = vec![
            desktop_track(0, "Game"),
            desktop_track(1, "Microphone"),
            companion_audio_track(1000, "C:/clips/mic.m4a", 0, 10_000),
        ];
        let prepared = prepared_for_graph(project, companion_info_with_mic());
        let directory = tempfile::tempdir()?;
        let graph = build_filter_graph(
            &prepared,
            &graph_settings(),
            &graph_shape(),
            directory.path(),
        )?;
        // Desktop audio stays; the embedded microphone is replaced, not doubled.
        assert!(graph.contains("[0:a:0]"), "{graph}");
        assert!(!graph.contains("[0:a:1]"), "{graph}");
        assert!(graph.contains("[1:a:0]"), "{graph}");
        assert!(graph.contains("[a0][c0_0]amix=inputs=2"), "{graph}");
        Ok(())
    }

    #[test]
    fn muted_companion_keeps_the_embedded_microphone() -> Result<()> {
        let path = PathBuf::from("source.mp4");
        let mut project = Project::new(path, 10_000);
        let mut companion = companion_audio_track(1000, "C:/clips/mic.m4a", 0, 10_000);
        companion.muted = true;
        project.segments[0].audio_tracks = vec![
            desktop_track(0, "Game"),
            desktop_track(1, "Microphone"),
            companion,
        ];
        let prepared = prepared_for_graph(project, companion_info_with_mic());
        let directory = tempfile::tempdir()?;
        let graph = build_filter_graph(
            &prepared,
            &graph_settings(),
            &graph_shape(),
            directory.path(),
        )?;
        assert!(graph.contains("[0:a:1]"), "{graph}");
        assert!(!graph.contains("[1:a:0]"), "{graph}");
        Ok(())
    }

    #[test]
    fn combined_original_job_honors_the_companion_offset() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let video = directory.path().join("video.mp4");
        let mic = directory.path().join("mic.m4a");
        fs::write(&video, b"")?;
        fs::write(&mic, b"")?;
        let output = directory.path().join("out.mp4");

        let late = crate::companion_audio::CompanionAudio {
            path: mic.clone(),
            offset_ms: 250,
            ..crate::companion_audio::CompanionAudio::default()
        };
        let job = combined_original_job(&video, &late, &output)?;
        assert!(
            job.arguments
                .iter()
                .any(|arg| arg.contains("adelay=250:all=1")),
            "{:?}",
            job.arguments
        );

        let early = crate::companion_audio::CompanionAudio {
            path: mic,
            offset_ms: -500,
            ..crate::companion_audio::CompanionAudio::default()
        };
        let job = combined_original_job(&video, &early, &output)?;
        assert!(
            job.arguments
                .iter()
                .any(|arg| arg.contains("atrim=start=0.500000000")),
            "{:?}",
            job.arguments
        );
        Ok(())
    }

    #[test]
    fn export_lane_solo_excludes_clips_on_other_lanes() -> Result<()> {
        use crate::project::AudioLane;

        let path = PathBuf::from("source.mp4");
        let mut project = Project::new(path, 10_000);
        project.add_audio_clip(PathBuf::from("a.wav"), None, 1_000, 0, None)?;
        project.audio_lanes[0].id = 1;
        project.audio_clips[0].lane_id = 1;
        project.audio_lanes.push(AudioLane {
            id: 2,
            name: "Other".to_owned(),
            ..AudioLane::default()
        });
        project.audio_lanes[1].solo = true;

        // Lane 1 is not soloed while lane 2 is: the clip must be excluded.
        let (filters, base) = audio_clip_filters(&project, "joined_a")?;
        assert!(filters.is_empty());
        assert_eq!(base, "joined_a");

        // Soloing lane 1 brings it back.
        project.audio_lanes[0].solo = true;
        let (filters, base) = audio_clip_filters(&project, "joined_a")?;
        assert!(!filters.is_empty());
        assert_eq!(base, "xm");
        Ok(())
    }

    /// Real-media acceptance for per-clip speed. Exports the same 10 s source
    /// range at 1x, 0.5x and 2x through [export] with the Original preset so a
    /// non-1x clip takes the Stage B CFR fallback. Outputs are kept when
    /// `NOISETOGGLE_SPEED_EXPORT_DIR` is set for ffprobe inspection.
    #[test]
    #[ignore = "set NOISETOGGLE_MEDIA_DIR and optionally NOISETOGGLE_SPEED_EXPORT_SOURCE / NOISETOGGLE_SPEED_EXPORT_DIR"]
    fn real_recording_speed_export_acceptance() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped speed export: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let source = if let Some(source) =
            std::env::var_os("NOISETOGGLE_SPEED_EXPORT_SOURCE").map(PathBuf::from)
        {
            source
        } else {
            let folder = std::env::var_os("NOISETOGGLE_SPEED_EXPORT_FOLDER")
                .map(PathBuf::from)
                .context(
                    "Set NOISETOGGLE_SPEED_EXPORT_SOURCE or NOISETOGGLE_SPEED_EXPORT_FOLDER",
                )?;
            let mut clips = fs::read_dir(&folder)
                .with_context(|| format!("List {}", folder.display()))?
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|path| path.extension().is_some_and(|ext| ext == "mp4"))
                .collect::<Vec<_>>();
            clips.sort();
            clips
                .into_iter()
                .next()
                .context("No WARDOGS recording found; set NOISETOGGLE_SPEED_EXPORT_SOURCE")?
        };
        let info = library::probe(&ffprobe, &source)?;
        let start_ms = (info.duration_ms / 5).min(60_000);
        let end_ms = (start_ms + 10_000).min(info.duration_ms);
        ensure!(
            end_ms.saturating_sub(start_ms) >= 5_000,
            "source recording is too short for a 10 s speed range"
        );

        let keep_directory = std::env::var_os("NOISETOGGLE_SPEED_EXPORT_DIR").map(PathBuf::from);
        let temporary;
        let directory = if let Some(directory) = &keep_directory {
            fs::create_dir_all(directory)?;
            directory.as_path()
        } else {
            temporary = tempfile::tempdir()?;
            temporary.path()
        };

        for (speed, name, expected_seconds, preset) in [
            // 0.5x and 2x go through Original so they exercise the Stage B
            // CFR fallback. The 1x baseline uses Custom at the source rate:
            // Original's native VFR path is not part of the speed feature.
            (0.5, "speed-0.5x.mp4", 20.0, ExportPreset::Original),
            (2.0, "speed-2x.mp4", 5.0, ExportPreset::Original),
            (1.0, "speed-1x.mp4", 10.0, ExportPreset::Custom),
        ] {
            let mut project = Project::new(source.clone(), info.duration_ms);
            project.edit_segment(0, |segment| {
                segment.start_ms = start_ms;
                segment.end_ms = end_ms;
                segment.source_fps = info.fps;
                Ok(())
            })?;
            project.set_segment_speed(0, speed)?;

            let destination = directory.join(name);
            let _ = fs::remove_file(&destination);
            let settings = ExportSettings {
                destination: destination.clone(),
                preset,
                codec: Codec::H264,
                quality: Quality::High,
                encoder: Some(software_encoder_for(&ffmpeg)),
                container: OutputContainer::Mp4,
                width: Some(1_280),
                height: Some(720),
                fps: (preset == ExportPreset::Custom).then_some(info.fps),
                audio_bitrate_kbps: 192,
                hdr: HdrMode::ToneMapSdr,
                allow_upscale: false,
                allow_frame_duplication: false,
                cut_mode: CutMode::Reencode,
                require_output_file: true,
                ..ExportSettings::default()
            };
            let outcome = export(
                &project,
                &settings,
                &ffmpeg,
                &ffprobe,
                &CancellationToken::default(),
                |_| {},
            )?;
            let measured_seconds = outcome.validation.duration_ms as f64 / 1_000.0;
            ensure!(
                (measured_seconds - expected_seconds).abs() <= 0.35,
                "speed {speed}: expected about {expected_seconds} s, measured {measured_seconds:.3} s"
            );
            ensure!(
                outcome.validation.fps.is_finite() && outcome.validation.fps > 0.0,
                "speed {speed}: invalid output frame rate"
            );
            ensure!(
                outcome.validation.audio_streams == 1,
                "speed {speed}: missing audio"
            );
            eprintln!(
                "speed {speed}: {} Â· {:.3} s Â· {:.3} fps Â· peak output {}",
                destination.display(),
                measured_seconds,
                outcome.validation.fps,
                outcome.validation.width
            );
        }
        Ok(())
    }

    /// Regression for native-timing segments longer than the old four-second
    /// end-probe window. Exports the reported 60-70 s range and a 30 s range
    /// with the Original preset, then the same 10 s through the app's default
    /// Auto cut mode (a non-keyframe start forces the frame-accurate reencode)
    /// and a split two-segment project. Every output must match the requested
    /// range within one source frame.
    #[test]
    #[ignore = "set NOISETOGGLE_MEDIA_DIR and NOISETOGGLE_NATIVE_TIMING_SOURCE to a real recording"]
    fn real_recording_native_timing_export_matches_the_requested_range() -> Result<()> {
        use crate::library::initial_audio_track_settings_from_sources;

        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped native timing export: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let Some(source) = std::env::var_os("NOISETOGGLE_NATIVE_TIMING_SOURCE").map(PathBuf::from)
        else {
            eprintln!("Skipped native timing export: set NOISETOGGLE_NATIVE_TIMING_SOURCE");
            return Ok(());
        };
        let info = library::probe(&ffprobe, &source)?;
        ensure!(
            info.duration_ms >= 90_000,
            "source is too short for a 30 s range"
        );
        // The app seeds every project with the probed audio-track mix, which
        // keeps only the combined stream enabled. That mix is not pristine, so
        // the default Auto cut mode must take the frame-accurate reencode.
        let audio_tracks = initial_audio_track_settings_from_sources(&info.audio_tracks);
        let keep_directory = std::env::var_os("NOISETOGGLE_NATIVE_TIMING_DIR").map(PathBuf::from);
        let temporary;
        let directory = if let Some(directory) = &keep_directory {
            fs::create_dir_all(directory)?;
            directory.as_path()
        } else {
            temporary = tempfile::tempdir()?;
            temporary.path()
        };

        let build_project = |ranges: &[(u64, u64)]| -> Result<Project> {
            let mut project = Project::new(source.clone(), info.duration_ms);
            project.edit_segment(0, |segment| {
                segment.start_ms = ranges[0].0;
                segment.end_ms = ranges[0].1;
                segment.source_fps = info.fps;
                segment.audio_tracks = audio_tracks.clone();
                Ok(())
            })?;
            for (start, end) in ranges.iter().skip(1) {
                let index = project.append_segment(source.clone(), info.duration_ms)?;
                project.edit_segment(index, |segment| {
                    segment.start_ms = *start;
                    segment.end_ms = *end;
                    segment.source_fps = info.fps;
                    segment.audio_tracks = audio_tracks.clone();
                    Ok(())
                })?;
            }
            Ok(project)
        };

        let cases = [
            (
                "10s-reencode",
                &[(60_000, 70_000)][..],
                CutMode::Reencode,
                10.0,
            ),
            (
                "30s-reencode",
                &[(60_000, 90_000)][..],
                CutMode::Reencode,
                30.0,
            ),
            // Default app path on this five-stream recording: the seeded audio
            // mix is not pristine, so Auto falls back to the native-timing
            // reencode even though both cuts land on verified keyframes.
            ("10s-auto", &[(60_000, 70_000)][..], CutMode::Auto, 10.0),
            (
                "split-10s-auto",
                &[(60_000, 65_000), (65_000, 70_000)][..],
                CutMode::Auto,
                10.0,
            ),
        ];
        let mut failures = Vec::new();
        for (name, ranges, cut_mode, expected_seconds) in cases {
            let project = build_project(ranges)?;
            let destination = directory.join(format!("{name}.mp4"));
            let _ = fs::remove_file(&destination);
            let settings = ExportSettings {
                destination: destination.clone(),
                preset: ExportPreset::Original,
                codec: Codec::H264,
                quality: Quality::Balanced,
                encoder: Some(software_encoder_for(&ffmpeg)),
                fallback_encoder: None,
                container: OutputContainer::Mp4,
                width: None,
                height: None,
                fps: None,
                audio_bitrate_kbps: 192,
                hdr: HdrMode::ToneMapSdr,
                allow_upscale: false,
                allow_frame_duplication: false,
                cut_mode,
                require_output_file: true,
            };
            let outcome = export(
                &project,
                &settings,
                &ffmpeg,
                &ffprobe,
                &CancellationToken::default(),
                |_| {},
            )?;
            let measured_seconds = outcome.validation.duration_ms as f64 / 1_000.0;
            eprintln!(
                "native timing {name}: {} Â· {:.3} s (expected {expected_seconds:.3} s) Â· {:?}",
                destination.display(),
                measured_seconds,
                outcome.media_mode
            );
            if cut_mode == CutMode::Auto {
                ensure!(
                    outcome.media_mode == ExportMediaMode::Reencoded,
                    "{name}: Auto did not fall back to the native-timing reencode"
                );
            }
            let tolerance = 1.0 / info.fps + 0.001;
            if (measured_seconds - expected_seconds).abs() > tolerance {
                failures.push(format!(
                    "{name}: measured {measured_seconds:.3} s, expected {expected_seconds:.3} s"
                ));
            }
        }
        ensure!(failures.is_empty(), "{}", failures.join("; "));
        Ok(())
    }

    /// End-to-end proof against a real five-stream recording. The exported audio must match
    /// the combined "All Audio" stream alone, not a mix of that stream with its components.
    #[test]
    #[ignore = "set NOISETOGGLE_REAL_AUDIO_FILE to a five-stream recording and NOISETOGGLE_MEDIA_DIR to the pinned tools"]
    fn real_recording_default_export_contains_only_the_combined_mix() -> Result<()> {
        use crate::library::initial_audio_track_settings_from_sources;
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped real recording export: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let Some(source) = std::env::var_os("NOISETOGGLE_REAL_AUDIO_FILE").map(PathBuf::from)
        else {
            eprintln!("Skipped real recording export: set NOISETOGGLE_REAL_AUDIO_FILE");
            return Ok(());
        };
        let info = library::probe(&ffprobe, &source)?;
        assert_eq!(
            info.audio_tracks.len(),
            5,
            "expected the five-stream layout"
        );
        let settings = initial_audio_track_settings_from_sources(&info.audio_tracks);
        assert_eq!(
            settings
                .iter()
                .filter(|track| track.enabled)
                .map(|track| track.name.as_str())
                .collect::<Vec<_>>(),
            ["All Audio"]
        );

        let mut project = Project::new(source.clone(), info.duration_ms);
        project.edit_segment(0, |segment| {
            segment.end_ms = 8_000;
            segment.audio_tracks = settings.clone();
            segment.source_fps = info.fps;
            Ok(())
        })?;
        let keep_directory = std::env::var_os("NOISETOGGLE_REAL_EXPORT_DIR").map(PathBuf::from);
        let temporary;
        let directory = if let Some(directory) = &keep_directory {
            fs::create_dir_all(directory)?;
            directory.as_path()
        } else {
            temporary = tempfile::tempdir()?;
            temporary.path()
        };
        let destination = directory.join("mix-only.mp4");
        let _ = fs::remove_file(&destination);
        let export_settings = ExportSettings {
            destination: destination.clone(),
            preset: ExportPreset::Custom,
            codec: Codec::H264,
            quality: Quality::Balanced,
            encoder: Some(software_encoder_for(&ffmpeg)),
            fallback_encoder: None,
            container: OutputContainer::Mp4,
            width: Some(320),
            height: Some(180),
            fps: Some(30.0),
            audio_bitrate_kbps: 192,
            hdr: HdrMode::ToneMapSdr,
            allow_upscale: false,
            allow_frame_duplication: false,
            cut_mode: CutMode::Reencode,
            require_output_file: true,
        };
        let outcome = export(
            &project,
            &export_settings,
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;
        assert_eq!(outcome.validation.audio_streams, 1);

        // RMS over the same 2 s window. Decoding the source's first audio stream is the
        // combined mix; the duplicated graph adds the four components on top of it.
        let rms = |bytes: Vec<u8>| -> f64 {
            let samples = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|bytes| f64::from(i16::from_le_bytes(*bytes)) / 32768.0)
                .collect::<Vec<_>>();
            (samples.iter().map(|sample| sample * sample).sum::<f64>() / samples.len() as f64)
                .sqrt()
        };
        let decode_single = |input: &Path, audio_index: u32| -> Result<f64> {
            let output = media_command(&ffmpeg)
                .args(["-v", "error", "-nostdin", "-ss", "1.0", "-t", "2.0", "-i"])
                .arg(input)
                .args([
                    "-map",
                    &format!("0:a:{audio_index}"),
                    "-vn",
                    "-ac",
                    "1",
                    "-ar",
                    "48000",
                    "-f",
                    "s16le",
                    "-",
                ])
                .output()?;
            ensure!(
                output.status.success(),
                "Decode audio {}: {}",
                input.display(),
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(rms(output.stdout))
        };
        let decode_duplicated = || -> Result<f64> {
            let output = media_command(&ffmpeg)
                .args(["-v", "error", "-nostdin", "-ss", "1.0", "-t", "2.0", "-i"])
                .arg(&source)
                .args([
                    "-filter_complex",
                    "[0:a:0][0:a:1][0:a:2][0:a:3][0:a:4]amix=inputs=5:normalize=0[a]",
                    "-map",
                    "[a]",
                    "-ac",
                    "1",
                    "-ar",
                    "48000",
                    "-f",
                    "s16le",
                    "-",
                ])
                .output()?;
            ensure!(
                output.status.success(),
                "Decode duplicated mix: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(rms(output.stdout))
        };

        let exported = decode_single(&destination, 0)?;
        let combined_alone = decode_single(&source, 0)?;
        let duplicated = decode_duplicated()?;
        ensure!(exported > 0.005, "exported audio is silent: {exported}");
        let exported_vs_alone = exported / combined_alone;
        let duplicated_vs_alone = duplicated / combined_alone;
        ensure!(
            (0.7..=1.4).contains(&exported_vs_alone),
            "exported RMS {exported:.5} does not match All Audio alone {combined_alone:.5}"
        );
        ensure!(
            duplicated_vs_alone > 1.5,
            "control mix of All Audio plus components is not meaningfully louder ({duplicated_vs_alone:.3}x)"
        );
        eprintln!(
            "real export {} RMS: exported={exported:.5} all-audio={combined_alone:.5} duplicated={duplicated:.5}; ratios {exported_vs_alone:.3}x/{duplicated_vs_alone:.3}x",
            destination.display()
        );
        Ok(())
    }

    #[test]
    fn empty_legacy_audio_selection_keeps_its_all_streams_meaning() -> Result<()> {
        let info = MediaInfo {
            duration_ms: 1_000,
            width: 1280,
            height: 720,
            display_width: 1280,
            display_height: 720,
            rotation_degrees: 0,
            sample_aspect_ratio: (1, 1),
            fps: 30.0,
            video_codec: "h264".to_owned(),
            audio_tracks: vec![
                crate::library::AudioTrack {
                    index: 0,
                    name: "Audio 1".to_owned(),
                    codec: "aac".to_owned(),
                    ..crate::library::AudioTrack::default()
                },
                crate::library::AudioTrack {
                    index: 1,
                    name: "Audio 2".to_owned(),
                    codec: "aac".to_owned(),
                    ..crate::library::AudioTrack::default()
                },
            ],
            hdr: false,
            color: ColorMetadata::default(),
        };
        let segment = Segment::full(PathBuf::from("legacy.mkv"), 1_000);
        let timing = SourceTiming {
            video_start_seconds: 0.0,
            audio_start_seconds: BTreeMap::from([(0, 0.0), (1, 0.0)]),
        };

        let filters = audio_filters(
            0,
            &segment,
            &info,
            &timing,
            SegmentTiming {
                first_frame_seconds: 0.0,
                native_duration_seconds: None,
                native_frames: None,
            },
            1.0,
            SegmentSolo::default(),
        )?;
        let graph = filters.join(";");

        assert!(graph.contains("[0:a:0]"));
        assert!(graph.contains("[0:a:1]"));
        assert!(graph.contains("amix=inputs=2"));
        assert!(graph.contains("normalize=0"));
        Ok(())
    }

    #[test]
    fn selecting_one_default_stream_disables_a_multitrack_stream_copy() {
        use crate::library::{AudioTrack, initial_audio_track_settings_from_sources};
        use std::collections::BTreeMap;

        let info = MediaInfo {
            duration_ms: 1_000,
            width: 1280,
            height: 720,
            display_width: 1280,
            display_height: 720,
            rotation_degrees: 0,
            sample_aspect_ratio: (1, 1),
            fps: 30.0,
            video_codec: "h264".to_owned(),
            audio_tracks: vec![
                AudioTrack {
                    index: 0,
                    name: "Audio 1".to_owned(),
                    codec: "aac".to_owned(),
                    ..AudioTrack::default()
                },
                AudioTrack {
                    index: 1,
                    name: "Audio 2".to_owned(),
                    codec: "aac".to_owned(),
                    disposition: BTreeMap::from([("default".to_owned(), true)]),
                    ..AudioTrack::default()
                },
            ],
            hdr: false,
            color: ColorMetadata::default(),
        };
        let mut project = Project::new(PathBuf::from("source.mp4"), info.duration_ms);

        assert!(copy_edit_is_pristine(&project, &info));
        project
            .set_audio_tracks(
                0,
                initial_audio_track_settings_from_sources(&info.audio_tracks),
            )
            .unwrap();
        assert!(!copy_edit_is_pristine(&project, &info));
    }

    fn media_tools() -> Option<(PathBuf, PathBuf)> {
        let directory = env::var_os("NOISETOGGLE_MEDIA_DIR").map(PathBuf::from)?;
        let ffmpeg = directory.join("ffmpeg.exe");
        let ffprobe = directory.join("ffprobe.exe");
        (ffmpeg.is_file() && ffprobe.is_file()).then_some((ffmpeg, ffprobe))
    }

    fn make_fixture(ffmpeg: &Path, directory: &Path) -> Result<PathBuf> {
        let source = directory.join("source.mp4");
        let status = media_command(ffmpeg)
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=30",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "2",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "30",
                "-c:a",
                "aac",
                "-b:a",
                "96k",
                "-shortest",
            ])
            .arg(&source)
            .status()?;
        ensure!(
            status.success(),
            "Could not create synthetic FFmpeg fixture"
        );
        Ok(source)
    }

    /// Media tools for tests that should run without manual setup. Falls back
    /// to the installed application's bundled binaries.
    fn pinned_media_tools() -> Option<(PathBuf, PathBuf)> {
        if let Some(tools) = media_tools() {
            return Some(tools);
        }
        let directory = PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join(r"Programs\NoiseToggle Clip Studio\media");
        let ffmpeg = directory.join("ffmpeg.exe");
        let ffprobe = directory.join("ffprobe.exe");
        (ffmpeg.is_file() && ffprobe.is_file()).then_some((ffmpeg, ffprobe))
    }

    /// A video with embedded 1 kHz beeps at 1 s and 4 s plus a separate
    /// microphone file whose 2 kHz click is at 2 s.
    fn make_companion_fixtures(ffmpeg: &Path, directory: &Path) -> Result<(PathBuf, PathBuf)> {
        let video = directory.join("companion-video.mp4");
        let mic = directory.join("companion-mic.m4a");
        let status = media_command(ffmpeg)
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=30:duration=6",
                "-f",
                "lavfi",
                "-i",
                "aevalsrc=0.8*sin(2*PI*1000*t):sample_rate=48000:duration=0.15",
                "-f",
                "lavfi",
                "-i",
                "aevalsrc=0.8*sin(2*PI*1000*t):sample_rate=48000:duration=0.15",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=stereo:d=6",
                "-filter_complex",
                "[1:a]aformat=channel_layouts=stereo,adelay=1000|1000[b1];[2:a]aformat=channel_layouts=stereo,adelay=4000|4000[b2];[3:a][b1][b2]amix=inputs=3:duration=first:dropout_transition=0:normalize=0[aout]",
                "-map",
                "0:v:0",
                "-map",
                "[aout]",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "30",
                "-c:a",
                "aac",
                "-b:a",
                "192k",
                "-t",
                "6",
            ])
            .arg(&video)
            .status()?;
        ensure!(status.success(), "Could not create companion video fixture");

        let status = media_command(ffmpeg)
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=stereo:d=6",
                "-f",
                "lavfi",
                "-i",
                "aevalsrc=0.9*sin(2*PI*2000*t):sample_rate=48000:duration=0.05",
                "-filter_complex",
                "[1:a]aformat=channel_layouts=stereo,adelay=2000|2000[b];[0:a][b]amix=inputs=2:duration=first:dropout_transition=0:normalize=0[a]",
                "-map",
                "[a]",
                "-c:a",
                "aac",
                "-b:a",
                "192k",
            ])
            .arg(&mic)
            .status()?;
        ensure!(
            status.success(),
            "Could not create companion microphone fixture"
        );
        Ok((video, mic))
    }

    /// First sample above `threshold` after a 100 ms settling window, measured
    /// through a narrow band around `frequency`.
    fn tone_onset_seconds(
        ffmpeg: &Path,
        path: &Path,
        frequency: f64,
        threshold: f64,
    ) -> Result<f64> {
        let filter = format!("bandpass=f={frequency}:width_type=h:w=100,aresample=48000");
        let output = media_command(ffmpeg)
            .args(["-v", "error", "-nostdin", "-i"])
            .arg(path)
            .args([
                "-vn", "-af", &filter, "-ac", "1", "-ar", "48000", "-f", "s16le", "-",
            ])
            .output()?;
        ensure!(
            output.status.success(),
            "Decode {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        let (samples, remainder) = output.stdout.as_chunks::<2>();
        ensure!(remainder.is_empty(), "PCM output has a partial sample");
        let skip = 4_800; // 100 ms
        for (index, bytes) in samples.iter().enumerate().skip(skip) {
            let sample = f64::from(i16::from_le_bytes(*bytes)) / 32_768.0;
            if sample.abs() > threshold {
                return Ok(index as f64 / 48_000.0);
            }
        }
        bail!(
            "no {frequency} Hz onset above {threshold} in {}",
            path.display()
        )
    }

    /// Real export of a generated pair: an embedded beep at 1 s and a
    /// microphone click at 2 s, both shifted by the 500 ms segment start. The
    /// measured onset separation must stay within 30 ms of the source.
    #[test]
    fn real_companion_export_keeps_microphone_onset_aligned() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = pinned_media_tools() else {
            eprintln!("Skipped companion onset export: FFmpeg is unavailable");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        let (video, mic) = make_companion_fixtures(&ffmpeg, directory.path())?;
        let destination = directory.path().join("companion-out.mp4");
        let mut project = Project::new(video, 6_000);
        project.segments[0].start_ms = 500;
        project.segments[0].end_ms = 5_500;
        project.segments[0].audio_tracks = vec![
            desktop_track(0, "Desktop"),
            companion_audio_track(1000, mic.to_string_lossy().as_ref(), 0, 6_000),
        ];
        let settings = ExportSettings {
            destination: destination.clone(),
            preset: ExportPreset::Custom,
            width: Some(320),
            height: Some(180),
            fps: Some(30.0),
            cut_mode: CutMode::Reencode,
            encoder: Some(software_encoder_for(&ffmpeg)),
            ..ExportSettings::default()
        };
        export(
            &project,
            &settings,
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;
        ensure!(destination.is_file(), "export produced no file");

        let beep = tone_onset_seconds(&ffmpeg, &destination, 1_000.0, 0.2)?;
        let click = tone_onset_seconds(&ffmpeg, &destination, 2_000.0, 0.25)?;
        let expected_beep = 0.5;
        let expected_click = 1.5;
        let sync_error_ms = ((click - beep) - (expected_click - expected_beep)) * 1_000.0;
        eprintln!(
            "companion onset alignment: beep={beep:.4}s click={click:.4}s sync error={sync_error_ms:.2} ms"
        );
        ensure!((0.2..0.9).contains(&beep), "embedded beep onset {beep:.4}s");
        ensure!(
            (1.2..1.9).contains(&click),
            "microphone click onset {click:.4}s"
        );
        ensure!(
            sync_error_ms.abs() <= 30.0,
            "companion sync error {sync_error_ms:.2} ms"
        );
        Ok(())
    }

    /// The upload helper must copy the video and expose the mixed program, the
    /// microphone, and the untouched embedded tracks.
    #[test]
    fn combined_original_job_copies_video_and_publishes_mix_plus_sources() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = pinned_media_tools() else {
            eprintln!("Skipped combined original job: FFmpeg is unavailable");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        let (video, mic) = make_companion_fixtures(&ffmpeg, directory.path())?;
        let companion = crate::companion_audio::CompanionAudio {
            path: mic,
            duration_ms: 6_000,
            ..crate::companion_audio::CompanionAudio::default()
        };
        let output_path = directory.path().join("upload.mp4");
        let job = combined_original_job(&video, &companion, &output_path)?;
        job.run(&ffmpeg)?;
        ensure!(output_path.is_file(), "combined original job wrote no file");

        let probe = media_command(&ffprobe)
            .args(["-v", "error", "-show_streams", "-of", "json"])
            .arg(&output_path)
            .output()?;
        ensure!(
            probe.status.success(),
            "Probe combined output: {}",
            String::from_utf8_lossy(&probe.stderr)
        );
        let document: serde_json::Value = serde_json::from_slice(&probe.stdout)?;
        let streams = document["streams"]
            .as_array()
            .context("combined output has no stream list")?;
        let video_stream = streams
            .iter()
            .find(|stream| stream["codec_type"] == "video")
            .context("combined output has no video")?;
        assert_eq!(video_stream["codec_name"], "h264");
        let audio = streams
            .iter()
            .filter(|stream| stream["codec_type"] == "audio")
            .collect::<Vec<_>>();
        assert_eq!(audio.len(), 3, "mix + microphone + original embedded track");
        assert_eq!(audio[0]["tags"]["name"], "All audio");
        assert_eq!(audio[1]["tags"]["name"], "Microphone");
        assert_eq!(audio[0]["disposition"]["default"], 1);
        assert_eq!(audio[1]["disposition"]["default"], 0);
        assert_eq!(audio[2]["disposition"]["default"], 0);
        Ok(())
    }

    /// Original-quality export of an unchanged recording must keep the video
    /// stream-copied and still mix the separate microphone into the audio.
    #[test]
    fn real_original_quality_export_copies_video_and_mixes_the_microphone() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = pinned_media_tools() else {
            eprintln!("Skipped original companion export: FFmpeg is unavailable");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        let (video, mic) = make_companion_fixtures(&ffmpeg, directory.path())?;
        let destination = directory.path().join("original-companion.mp4");
        let mut project = Project::new(video, 6_000);
        project.segments[0].audio_tracks = vec![
            desktop_track(0, "Desktop"),
            companion_audio_track(1000, mic.to_string_lossy().as_ref(), 0, 6_000),
        ];
        let settings = ExportSettings {
            destination: destination.clone(),
            preset: ExportPreset::Original,
            cut_mode: CutMode::Auto,
            require_output_file: true,
            ..ExportSettings::default()
        };
        let outcome = export(
            &project,
            &settings,
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;
        assert_eq!(outcome.media_mode, ExportMediaMode::KeyframeStreamCopy);
        assert_eq!(outcome.accuracy, CutAccuracy::Keyframe);
        ensure!(
            destination.is_file(),
            "original companion export wrote no file"
        );

        let probe = media_command(&ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name",
                "-show_entries",
                "format=duration",
                "-of",
                "json",
            ])
            .arg(&destination)
            .output()?;
        ensure!(
            probe.status.success(),
            "probe output: {}",
            String::from_utf8_lossy(&probe.stderr)
        );
        let document: serde_json::Value = serde_json::from_slice(&probe.stdout)?;
        let streams = document["streams"]
            .as_array()
            .context("original export has no stream list")?;
        assert_eq!(streams.len(), 2, "video + one mixed audio track");
        assert_eq!(streams[0]["codec_type"], "video");
        assert_eq!(streams[0]["codec_name"], "h264");
        assert_eq!(streams[1]["codec_type"], "audio");
        assert_eq!(streams[1]["codec_name"], "aac");
        let duration = document["format"]["duration"]
            .as_str()
            .and_then(|value| value.parse::<f64>().ok())
            .context("original export has no duration")?;
        assert!((duration - 6.0).abs() < 0.1, "duration {duration}");
        Ok(())
    }

    fn software_encoder_for(ffmpeg: &Path) -> SelectedEncoder {
        software_encoder(ffmpeg, Codec::H264, Quality::High)
    }

    #[cfg(windows)]
    fn visible_png_bounds(bytes: &[u8]) -> Result<(u32, u32)> {
        let image = image::load_from_memory(bytes)?.to_rgba8();
        let mut left = image.width();
        let mut top = image.height();
        let mut right = 0;
        let mut bottom = 0;
        for (x, y, pixel) in image.enumerate_pixels() {
            if pixel[0] > 8 || pixel[1] > 8 || pixel[2] > 8 {
                left = left.min(x);
                top = top.min(y);
                right = right.max(x);
                bottom = bottom.max(y);
            }
        }
        ensure!(right >= left && bottom >= top, "ASS frame is empty");
        Ok((right - left + 1, bottom - top + 1))
    }

    fn frame_times(ffprobe: &Path, path: &Path) -> Result<Vec<f64>> {
        let output = media_command(ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "frame=best_effort_timestamp_time",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()?;
        ensure!(
            output.status.success(),
            "Probe frame timestamps: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| line.trim().trim_end_matches(','))
            .filter_map(|line| line.parse::<f64>().ok())
            .collect())
    }

    fn pcm_rms(ffmpeg: &Path, path: &Path, start_seconds: f64, duration: f64) -> Result<f64> {
        let output = media_command(ffmpeg)
            .args(["-v", "error", "-nostdin", "-i"])
            .arg(path)
            .args([
                "-ss",
                &format!("{start_seconds:.6}"),
                "-t",
                &format!("{duration:.6}"),
                "-vn",
                "-ac",
                "1",
                "-ar",
                "48000",
                "-f",
                "s16le",
                "-",
            ])
            .output()?;
        ensure!(
            output.status.success(),
            "Decode PCM: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let (samples_bytes, remainder) = output.stdout.as_chunks::<2>();
        ensure!(remainder.is_empty(), "PCM window has a partial sample");
        let samples = samples_bytes
            .iter()
            .map(|bytes| f64::from(i16::from_le_bytes(*bytes)) / 32768.0)
            .collect::<Vec<_>>();
        ensure!(!samples.is_empty(), "PCM window is empty");
        Ok(
            (samples.iter().map(|sample| sample * sample).sum::<f64>() / samples.len() as f64)
                .sqrt(),
        )
    }

    fn media_info(hdr: bool, transfer: &str) -> MediaInfo {
        MediaInfo {
            duration_ms: 1_000,
            width: 320,
            height: 180,
            display_width: 320,
            display_height: 180,
            rotation_degrees: 0,
            sample_aspect_ratio: (1, 1),
            fps: 30.0,
            video_codec: "h264".to_owned(),
            audio_tracks: Vec::new(),
            hdr,
            color: crate::library::ColorMetadata {
                range: Some("tv".to_owned()),
                space: Some("bt2020nc".to_owned()),
                transfer: Some(transfer.to_owned()),
                primaries: Some("bt2020".to_owned()),
                side_data: Vec::new(),
            },
        }
    }

    #[test]
    fn original_preset_uses_native_timing_only_when_every_clip_is_1x() -> Result<()> {
        let source = PathBuf::from("speed-source.mp4");
        let sources = BTreeMap::from([(source.clone(), media_info(false, "bt709"))]);
        let settings = ExportSettings {
            preset: ExportPreset::Original,
            ..ExportSettings::default()
        };

        let mut project = Project::new(source, 4_000);
        let shape = resolve_output_shape(&project, &sources, &settings)?;
        assert!(shape.native_frame_timing);
        assert_eq!(shape.fps, 30.0);

        project.set_segment_speed(0, 0.5)?;
        let shape = resolve_output_shape(&project, &sources, &settings)?;
        assert!(
            !shape.native_frame_timing,
            "non-1x Original must fall back to the CFR grid"
        );
        assert_eq!(
            shape.fps, 30.0,
            "the CFR fallback keeps the source frame rate"
        );
        Ok(())
    }

    #[test]
    fn original_preset_falls_back_to_cfr_for_mixed_source_frame_rates() -> Result<()> {
        let first = PathBuf::from("mixed-rate-a.mp4");
        let second = PathBuf::from("mixed-rate-b.mp4");
        let mut first_info = media_info(false, "bt709");
        first_info.fps = 30.0;
        let mut second_info = media_info(false, "bt709");
        second_info.fps = 60.0;
        let sources = BTreeMap::from([(first.clone(), first_info), (second.clone(), second_info)]);
        let mut project = Project::new(first, 1_000);
        project.append(second, 1_000)?;
        let settings = ExportSettings {
            preset: ExportPreset::Original,
            ..ExportSettings::default()
        };
        let shape = resolve_output_shape(&project, &sources, &settings)?;
        assert!(
            !shape.native_frame_timing,
            "mixed 30/60 fps sources must use the CFR grid"
        );
        assert_eq!(shape.fps, 30.0);
        assert_eq!(project.duration_ms(), 2_000);
        Ok(())
    }

    fn uniform_frame_times(first: f64, end: f64, fps: f64) -> Vec<f64> {
        let step = 1.0 / fps;
        let mut times = Vec::new();
        let mut time = first;
        while time < end {
            times.push(time);
            time += step;
        }
        times
    }

    #[test]
    fn native_duration_measures_from_the_first_frame_not_the_probe_window() {
        // The tail probe only sees frames from its window start, like the
        // ffprobe interval used for the real recording. The duration must
        // still span the whole requested range.
        let fps = 30.0;
        let first = 60.033_273_f64;
        let tail = uniform_frame_times(first, 70.0, fps)
            .into_iter()
            .filter(|time| *time >= 66.0)
            .collect::<Vec<_>>();
        let duration = native_duration_from_frame_times(&tail, 60.0, 70.0, first, 1.0, fps)
            .expect("the tail window ends with a frame");
        assert!(
            (duration - 10.0).abs() <= 0.5 / fps,
            "10 s segment measured {duration}"
        );

        let tail = uniform_frame_times(first, 90.0, fps)
            .into_iter()
            .filter(|time| *time >= 86.0)
            .collect::<Vec<_>>();
        let duration = native_duration_from_frame_times(&tail, 60.0, 90.0, first, 1.0, fps)
            .expect("the tail window ends with a frame");
        assert!(
            (duration - 30.0).abs() <= 0.5 / fps,
            "30 s segment measured {duration}"
        );
    }

    /// A frame whose container timestamp rounds a few microseconds before the
    /// cut is the next segment's first frame, not the previous segment's
    /// boundary frame. `end_frame` counts depend on this split.
    #[test]
    fn native_boundary_frame_belongs_to_the_next_cut() {
        // 30.00003 fps grid; 2.999997 is the ideal frame at 3.000 s, stored
        // 3 µs early.
        let times = [
            2.899_997, 2.933_330, 2.966_664, 2.999_997, 3.033_330, 3.066_664, 3.099_997,
        ];
        assert_eq!(
            native_selected_frames(&times, 0.0, 3.0),
            vec![2.899_997, 2.933_330, 2.966_664],
            "the near-boundary frame must not extend the previous segment"
        );
        assert_eq!(
            native_selected_frames(&times, 3.0, 6.0),
            times[3..].to_vec(),
            "the near-boundary frame starts the next segment"
        );
        // At the end of the source there is no following frame, so a frame just
        // before the requested end must be kept.
        assert_eq!(
            native_selected_frames(&[7.899_992, 7.933_325, 7.966_659], 0.0, 8.0).len(),
            3
        );
        let duration = native_duration_from_frame_times(&times, 0.0, 3.0, 0.0, 1.0, 30.000_03)
            .expect("the cut has a trailing frame");
        assert!(
            (duration - 3.0).abs() < 0.001,
            "boundary cut measured {duration}"
        );
    }

    #[test]
    fn native_duration_keeps_vfr_tail_intervals_and_speed_adjustment() {
        // A variable-rate tail: the final frame extends by the preceding gap.
        let times = [66.0, 66.5, 67.0, 69.0];
        let duration = native_duration_from_frame_times(&times, 60.0, 70.0, 60.25, 1.0, 30.0)
            .expect("the tail window ends with a frame");
        assert!((duration - (69.0 + 2.0 - 60.25)).abs() < 1e-9, "{duration}");

        let doubled = native_duration_from_frame_times(&times, 60.0, 70.0, 60.25, 2.0, 30.0)
            .expect("the tail window ends with a frame");
        assert!((doubled - duration / 2.0).abs() < 1e-9, "{doubled}");

        // One trailing frame falls back to the source frame interval.
        let single = native_duration_from_frame_times(&[69.5], 60.0, 70.0, 60.0, 1.0, 30.0)
            .expect("a single trailing frame still measures");
        assert!(
            (single - (69.5 + 1.0 / 30.0 - 60.0)).abs() < 1e-9,
            "{single}"
        );

        // An empty tail window cannot be measured.
        assert!(
            native_duration_from_frame_times(&[], 60.0, 70.0, 60.0, 1.0, 30.0).is_none(),
            "no trailing frame must not invent a duration"
        );
    }

    #[test]
    fn speed_video_chain_uses_setpts_and_the_cfr_grid() -> Result<()> {
        let info = media_info(false, "bt709");
        let settings = ExportSettings::default();

        for (speed, marker) in [(4.0, "/4.000000000"), (0.25, "/0.250000000")] {
            let mut segment = Segment::full(PathBuf::from("speed.mp4"), 4_000);
            segment.speed = speed;
            let shape = OutputShape {
                width: 320,
                height: 180,
                fps: 30.0,
                hdr: false,
                native_frame_timing: false,
                color: None,
            };
            let chain = video_chain(
                &segment,
                &info,
                &settings,
                &shape,
                SegmentTiming {
                    first_frame_seconds: 0.0,
                    native_duration_seconds: None,
                    native_frames: None,
                },
                1.0,
                Some(30),
            );
            assert!(
                chain.contains(&format!("setpts=(PTS-STARTPTS){marker}")),
                "speed {speed}: {chain}"
            );
            assert!(
                chain.contains("trim=end_frame=30"),
                "CFR cuts must use exact frame counts: {speed}: {chain}"
            );
            assert!(
                chain.contains("fps=30:start_time=0"),
                "speed {speed}: {chain}"
            );
            assert!(
                chain.contains("tpad=stop_mode=clone"),
                "speed {speed}: {chain}"
            );
        }
        Ok(())
    }

    #[test]
    fn atempo_chain_preserves_pitch_across_the_speed_range() {
        assert_eq!(atempo_chain(4.0), "atempo=2.00000000,atempo=2.00000000");
        assert_eq!(atempo_chain(2.0), "atempo=2.00000000");
        assert_eq!(atempo_chain(1.25), "atempo=1.25000000");
        assert_eq!(atempo_chain(1.0), "atempo=1.00000000");
        assert_eq!(atempo_chain(0.5), "atempo=0.50000000");
        assert_eq!(atempo_chain(0.25), "atempo=0.50000000,atempo=0.50000000");
    }

    #[test]
    fn audio_chain_trims_full_source_and_uses_pitch_preserving_tempo() -> Result<()> {
        use crate::library::AudioTrack;

        let mut segment = Segment::full(PathBuf::from("speed.mp4"), 4_000);
        segment.speed = 2.0;
        segment.audio_tracks = vec![AudioTrackSettings {
            track_id: 0,
            enabled: true,
            ..AudioTrackSettings::default()
        }];
        let mut info = media_info(false, "bt709");
        info.audio_tracks = vec![AudioTrack {
            index: 0,
            name: "Audio".to_owned(),
            ..AudioTrack::default()
        }];
        let timing = SourceTiming {
            video_start_seconds: 0.0,
            audio_start_seconds: BTreeMap::from([(0, 0.0)]),
        };
        let filters = audio_filters(
            0,
            &segment,
            &info,
            &timing,
            SegmentTiming {
                first_frame_seconds: 0.0,
                native_duration_seconds: None,
                native_frames: None,
            },
            // 2.0 s of timeline at 2x consumes 4.0 s of source audio.
            2.0,
            SegmentSolo::default(),
        )?;
        let graph = filters.join(",");
        assert!(graph.contains("atrim=duration=4.000000"), "{graph}");
        assert!(graph.contains("atempo=2.00000000"), "{graph}");
        Ok(())
    }

    #[test]
    fn reencode_honors_exact_timeline_text_blur_audio_and_source_safety() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped synthetic export: set NOISETOGGLE_MEDIA_DIR to the verified tools");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        let source = make_fixture(&ffmpeg, directory.path())?;
        let original_bytes = fs::read(&source)?;
        let info = library::probe(&ffprobe, &source)?;
        let mut project = Project::new(source.clone(), info.duration_ms);
        project.edit_segment(0, |segment| {
            segment.start_ms = 250;
            segment.end_ms = 1_750;
            segment.source_fps = info.fps;
            Ok(())
        })?;
        project.add_text_overlay(TextOverlay::new(
            "100%: 'quoted' [,] \\\\ Unicode ✓ 漢字\nsecond line",
            100,
            1_200,
        ))?;
        project.add_blur_region(BlurRegion {
            id: 0,
            start_ms: 200,
            end_ms: 800,
            x: 0.1,
            y: 0.1,
            width: 0.3,
            height: 0.25,
            strength: 12.0,
        })?;
        project.set_audio_tracks(
            0,
            vec![AudioTrackSettings {
                track_id: 0,
                name: "Synthetic tone".to_owned(),
                gain: 0.8,
                pan: -0.1,
                muted: false,
                enabled: true,
                removed: false,
                ..AudioTrackSettings::default()
            }],
        )?;
        project.set_master_gain(0.9)?;

        let destination = directory.path().join("completed.mp4");
        let settings = ExportSettings {
            destination: destination.clone(),
            preset: ExportPreset::Custom,
            codec: Codec::H264,
            quality: Quality::High,
            encoder: Some(software_encoder_for(&ffmpeg)),
            fallback_encoder: None,
            container: OutputContainer::Mp4,
            width: Some(320),
            height: Some(180),
            fps: Some(30.0),
            audio_bitrate_kbps: 128,
            hdr: HdrMode::ToneMapSdr,
            allow_upscale: false,
            allow_frame_duplication: false,
            cut_mode: CutMode::Reencode,
            require_output_file: true,
        };
        let mut progress_stages = Vec::new();
        let outcome = export(
            &project,
            &settings,
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |progress| progress_stages.push(progress.stage),
        )?;
        assert_eq!(outcome.media_mode, ExportMediaMode::Reencoded);
        assert_eq!(outcome.accuracy, CutAccuracy::FrameAccurate);
        assert_eq!(outcome.validation.width, 320);
        assert_eq!(outcome.validation.height, 180);
        assert!(outcome.validation.audio_streams >= 1);
        assert!(outcome.validation.decoded_cleanly);
        assert!(outcome.validation.duration_ms.abs_diff(1_500) <= 120);
        assert!(progress_stages.contains(&ExportStage::Rendering));
        assert!(progress_stages.contains(&ExportStage::Validating));
        assert!(progress_stages.contains(&ExportStage::Complete));
        assert!(destination.is_file());
        assert_eq!(fs::read(&source)?, original_bytes);
        assert_ne!(source.canonicalize()?, destination.canonicalize()?);
        Ok(())
    }

    #[test]
    fn unchanged_source_is_reused_without_creating_a_copy() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped original-source export: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        let source = make_fixture(&ffmpeg, directory.path())?;
        let info = library::probe(&ffprobe, &source)?;
        let project = Project::new(source.clone(), info.duration_ms);
        let destination = directory.path().join("unused.mp4");
        let settings = ExportSettings {
            destination: destination.clone(),
            hdr: HdrMode::Preserve,
            cut_mode: CutMode::Auto,
            require_output_file: false,
            ..ExportSettings::default()
        };
        let outcome = export(
            &project,
            &settings,
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;
        assert_eq!(outcome.media_mode, ExportMediaMode::Original);
        assert_eq!(outcome.accuracy, CutAccuracy::SourceFile);
        assert_eq!(outcome.output_path.canonicalize()?, source.canonicalize()?);
        assert!(!destination.exists());
        Ok(())
    }

    #[test]
    fn destination_aliases_and_final_race_are_never_overwritten() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("source.mp4");
        fs::write(&source, b"source-recording")?;
        let project = Project::new(source.clone(), 1_000);

        let alias = directory.path().join("alias.mp4");
        fs::hard_link(&source, &alias)?;
        let error = validate_destination(&alias, &project).unwrap_err();
        assert!(format!("{error:#}").contains("aliases an input recording"));
        assert_eq!(fs::read(&source)?, b"source-recording");
        assert_eq!(fs::read(&alias)?, b"source-recording");

        let candidate = directory.path().join("candidate.mp4");
        fs::write(&candidate, b"complete-new-export")?;
        let raced_destination = directory.path().join("raced.mp4");
        fs::write(&raced_destination, b"existing-destination")?;
        let error = publish_no_clobber(&candidate, &raced_destination).unwrap_err();
        assert!(format!("{error:#}").contains("appeared while exporting"));
        assert_eq!(fs::read(&raced_destination)?, b"existing-destination");
        assert_eq!(fs::read(&candidate)?, b"complete-new-export");
        Ok(())
    }

    #[test]
    fn cancellation_before_render_leaves_no_output() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("source.mp4");
        fs::write(&source, b"source-recording")?;
        let project = Project::new(source, 1_000);
        let destination = directory.path().join("canceled.mp4");
        let settings = ExportSettings {
            destination: destination.clone(),
            ..ExportSettings::default()
        };
        let cancel = CancellationToken::default();
        cancel.cancel();
        let error = export_prepared(
            &PreparedExport {
                project,
                sources: BTreeMap::new(),
                source_timing: BTreeMap::new(),
                segment_timing: Vec::new(),
            },
            &settings,
            Path::new("ffmpeg"),
            Path::new("ffprobe"),
            &cancel,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("cancelled"));
        assert!(!destination.exists());
        Ok(())
    }

    #[test]
    fn auto_keyframe_copy_execution_failure_falls_back_to_reencode() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped Auto fallback test: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        let subtitles = directory.path().join("subtitle.srt");
        fs::write(
            &subtitles,
            "1\n00:00:00,000 --> 00:00:01,500\nforced subtitle\n",
        )?;
        let source = directory.path().join("copy-fails.mkv");
        let status = media_command(&ffmpeg)
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=30",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-i",
            ])
            .arg(&subtitles)
            .args([
                "-t",
                "1.5",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:s",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "30",
                "-c:a",
                "aac",
                "-c:s",
                "srt",
                "-shortest",
            ])
            .arg(&source)
            .status()?;
        ensure!(status.success(), "Could not create copy-failure fixture");
        let project = Project::new(source, 1_500);
        let destination = directory.path().join("fallback.mp4");
        let settings = ExportSettings {
            destination,
            preset: ExportPreset::Original,
            codec: Codec::H264,
            encoder: Some(software_encoder_for(&ffmpeg)),
            cut_mode: CutMode::Auto,
            require_output_file: false,
            ..ExportSettings::default()
        };
        let mut project = project;
        project.edit_segment(0, |segment| {
            segment.end_ms = 1_000;
            Ok(())
        })?;
        let outcome = export(
            &project,
            &settings,
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;
        assert_eq!(outcome.media_mode, ExportMediaMode::Reencoded);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| { warning.contains("falling back to a frame-accurate reencode") })
        );
        Ok(())
    }

    #[test]
    fn hdr_preserve_rejects_mixed_transfer_contracts() {
        let first = PathBuf::from("pq-source.mp4");
        let second = PathBuf::from("hlg-source.mp4");
        let mut project = Project::new(first.clone(), 1_000);
        project.segments.push(Segment::full(second.clone(), 1_000));
        let sources = BTreeMap::from([
            (first, media_info(true, "smpte2084")),
            (second, media_info(true, "arib-std-b67")),
        ]);
        let settings = ExportSettings {
            preset: ExportPreset::Original,
            hdr: HdrMode::Preserve,
            ..ExportSettings::default()
        };
        let error = resolve_output_shape(&project, &sources, &settings).unwrap_err();
        assert!(format!("{error:#}").contains("different color transfer"));
    }

    #[test]
    fn hdr_preserve_writes_and_validates_the_source_color_contract() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped HDR preserve test: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let Some(fixtures) = env::var_os("NOISETOGGLE_CLIP_STUDIO_FIXTURES").map(PathBuf::from)
        else {
            eprintln!("Skipped HDR preserve test: set NOISETOGGLE_CLIP_STUDIO_FIXTURES");
            return Ok(());
        };
        let source = fixtures.join("hdr10_hevc_10bit.mp4");
        if !source.is_file() {
            eprintln!("Skipped HDR preserve test: staged fixture is absent");
            return Ok(());
        }
        let info = library::probe(&ffprobe, &source)?;
        let project = Project::new(source, info.duration_ms.min(1_000));
        let directory = tempfile::tempdir()?;
        let settings = ExportSettings {
            destination: directory.path().join("hdr-preserved.mp4"),
            preset: ExportPreset::Original,
            codec: Codec::Hevc,
            encoder: Some(software_encoder(&ffmpeg, Codec::Hevc, Quality::Balanced)),
            cut_mode: CutMode::Reencode,
            hdr: HdrMode::Preserve,
            ..ExportSettings::default()
        };
        let outcome = export(
            &project,
            &settings,
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;
        assert_eq!(
            outcome.validation.color_transfer.as_deref(),
            info.color.transfer.as_deref()
        );
        assert_eq!(
            outcome.validation.color_primaries.as_deref(),
            info.color.primaries.as_deref()
        );
        assert_eq!(
            outcome.validation.color_space.as_deref(),
            info.color.space.as_deref()
        );
        Ok(())
    }

    #[test]
    fn original_preset_reencode_keeps_vfr_timestamp_intervals() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped VFR test: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let Some(fixtures) = env::var_os("NOISETOGGLE_CLIP_STUDIO_FIXTURES").map(PathBuf::from)
        else {
            eprintln!("Skipped VFR test: set NOISETOGGLE_CLIP_STUDIO_FIXTURES");
            return Ok(());
        };
        let source = fixtures.join("vfr_h264.mp4");
        if !source.is_file() {
            eprintln!("Skipped VFR test: staged fixture is absent");
            return Ok(());
        }
        let info = library::probe(&ffprobe, &source)?;
        let project = Project::new(source.clone(), info.duration_ms);
        let directory = tempfile::tempdir()?;
        let settings = ExportSettings {
            destination: directory.path().join("vfr.mp4"),
            preset: ExportPreset::Original,
            codec: Codec::H264,
            encoder: Some(software_encoder_for(&ffmpeg)),
            cut_mode: CutMode::Reencode,
            ..ExportSettings::default()
        };
        let outcome = export(
            &project,
            &settings,
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;
        assert!(outcome.validation.variable_frame_rate);
        let source_times = frame_times(&ffprobe, &source)?;
        let times = frame_times(&ffprobe, &outcome.output_path)?;
        let mut intervals = times
            .windows(2)
            .map(|pair| ((pair[1] - pair[0]) * 1_000.0).round() as i64)
            .filter(|interval| *interval > 0)
            .collect::<Vec<_>>();
        intervals.sort_unstable();
        intervals.dedup();
        assert!(
            intervals.len() >= 2,
            "VFR output collapsed to one frame interval: {intervals:?}"
        );
        assert!(
            times.len().abs_diff(source_times.len()) <= 3,
            "VFR export changed frame count from {} to {}",
            source_times.len(),
            times.len()
        );
        Ok(())
    }

    #[test]
    fn delayed_audio_side_offset_is_kept_as_leading_silence() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped delayed-audio test: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("delayed-audio.mkv");
        let status = media_command(&ffmpeg)
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=30",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-filter_complex",
                "[1:a]asetpts=PTS+0.25/TB[a]",
                "-map",
                "0:v",
                "-map",
                "[a]",
                "-t",
                "1.5",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
            ])
            .arg(&source)
            .status()?;
        ensure!(status.success(), "Could not create delayed-audio fixture");
        let info = library::probe(&ffprobe, &source)?;
        let project = Project::new(source, info.duration_ms);
        let settings = ExportSettings {
            destination: directory.path().join("delayed-audio-out.mp4"),
            preset: ExportPreset::Custom,
            codec: Codec::H264,
            encoder: Some(software_encoder_for(&ffmpeg)),
            width: Some(320),
            height: Some(180),
            fps: Some(30.0),
            cut_mode: CutMode::Reencode,
            ..ExportSettings::default()
        };
        let outcome = export(
            &project,
            &settings,
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;
        let leading = pcm_rms(&ffmpeg, &outcome.output_path, 0.0, 0.12)?;
        let active = pcm_rms(&ffmpeg, &outcome.output_path, 0.40, 0.15)?;
        assert!(leading < 0.002, "Leading delay was stripped: RMS {leading}");
        assert!(active > 0.02, "Delayed audio did not resume: RMS {active}");
        Ok(())
    }

    fn make_gated_audio_fixture(
        ffmpeg: &Path,
        directory: &Path,
        name: &str,
        duration_seconds: f64,
        gate: &str,
    ) -> Result<PathBuf> {
        let source = directory.join(name);
        let filter = format!("[1:a]volume='{gate}':eval=frame[a]");
        let status = media_command(ffmpeg)
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=30",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=523.25:sample_rate=48000",
                "-filter_complex",
                &filter,
                "-map",
                "0:v",
                "-map",
                "[a]",
                "-t",
                &format!("{duration_seconds:.6}"),
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "15",
                "-c:a",
                "aac",
                "-b:a",
                "96k",
            ])
            .arg(&source)
            .status()?;
        ensure!(status.success(), "Could not create gated-audio fixture");
        Ok(source)
    }

    #[test]
    fn non_frame_cut_anchors_audio_to_the_first_video_frame() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped non-frame cut test: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        let source = make_gated_audio_fixture(
            &ffmpeg,
            directory.path(),
            "frame-gated.mp4",
            1.2,
            "between(t,0.266667,0.400000)",
        )?;
        let info = library::probe(&ffprobe, &source)?;
        let mut project = Project::new(source, info.duration_ms);
        project.edit_segment(0, |segment| {
            segment.start_ms = 250;
            segment.end_ms = 1_100;
            segment.source_fps = 30.0;
            Ok(())
        })?;
        let outcome = export(
            &project,
            &ExportSettings {
                destination: directory.path().join("frame-anchored.mp4"),
                preset: ExportPreset::Custom,
                codec: Codec::H264,
                encoder: Some(software_encoder_for(&ffmpeg)),
                width: Some(320),
                height: Some(180),
                fps: Some(30.0),
                cut_mode: CutMode::Reencode,
                ..ExportSettings::default()
            },
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;

        // Frame 9 begins at 266.667 ms. Seeking audio to the requested 250 ms
        // instant made this gated tone audible 16.7 ms before picture.
        let onset_windows = (0..8)
            .map(|index| pcm_rms(&ffmpeg, &outcome.output_path, index as f64 * 0.008, 0.008))
            .collect::<Result<Vec<_>>>()?;
        let onset = onset_windows
            .iter()
            .position(|rms| *rms > 0.02)
            .map(|index| index as f64 * 8.0);
        eprintln!("frame-anchored audio RMS windows: {onset_windows:?}");
        assert!(
            onset.is_some_and(|milliseconds| milliseconds <= 24.0),
            "audio was not anchored to the first picture frame: onset {onset:?} ms"
        );
        let frames = frame_times(&ffprobe, &outcome.output_path)?;
        assert!(
            frames.first().is_some_and(|time| time.abs() < 0.001),
            "output video did not begin at time zero"
        );
        Ok(())
    }

    #[test]
    fn cumulative_segment_boundaries_do_not_accumulate_frame_rounding() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped cumulative boundary test: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        let source = make_gated_audio_fixture(
            &ffmpeg,
            directory.path(),
            "segment-markers.mp4",
            3.0,
            "lt(t,0.060000)+between(t,0.250000,0.310000)+between(t,0.500000,0.560000)",
        )?;
        let mut project = Project::new(source.clone(), 3_000);
        project.edit_segment(0, |segment| {
            segment.end_ms = 1_007;
            segment.source_fps = 30.0;
            Ok(())
        })?;
        for (start_ms, end_ms) in [(250, 1_257), (500, 1_503)] {
            let mut segment = Segment::full(source.clone(), 3_000);
            segment.start_ms = start_ms;
            segment.end_ms = end_ms;
            segment.source_fps = 30.0;
            project.segments.push(segment);
        }
        let outcome = export(
            &project,
            &ExportSettings {
                destination: directory.path().join("segment-markers-out.mp4"),
                preset: ExportPreset::Custom,
                codec: Codec::H264,
                encoder: Some(software_encoder_for(&ffmpeg)),
                width: Some(320),
                height: Some(180),
                fps: Some(30.0),
                cut_mode: CutMode::Reencode,
                ..ExportSettings::default()
            },
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;

        let second_boundary = pcm_rms(&ffmpeg, &outcome.output_path, 1.020, 0.040)?;
        let third_boundary = pcm_rms(&ffmpeg, &outcome.output_path, 2.020, 0.040)?;
        assert!(
            second_boundary > 0.02,
            "second segment marker is missing at its cumulative frame boundary: RMS {second_boundary}"
        );
        assert!(
            third_boundary > 0.02,
            "third segment marker is missing at its cumulative frame boundary: RMS {third_boundary}"
        );

        // Three 1-second trims on a 30 FPS grid must occupy 91 frames total,
        // not one rounded-up frame per segment (93 frames).
        assert!(
            outcome.validation.duration_ms.abs_diff(3_033) <= 5,
            "segment rounding accumulated into output duration: {}",
            outcome.validation.duration_ms
        );
        Ok(())
    }

    #[test]
    fn contiguous_segments_fill_the_quantized_audio_boundary() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped quantized-boundary audio test: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        let source = make_gated_audio_fixture(
            &ffmpeg,
            directory.path(),
            "quantized-boundary.mp4",
            1.5,
            "1",
        )?;
        let info = library::probe(&ffprobe, &source)?;
        let mut project = Project::new(source.clone(), info.duration_ms);
        project.edit_segment(0, |segment| {
            segment.start_ms = 50;
            segment.end_ms = 713;
            segment.source_fps = 30.0;
            Ok(())
        })?;
        let second = project.append_segment(source, info.duration_ms)?;
        project.edit_segment(second, |segment| {
            segment.start_ms = 713;
            segment.end_ms = 1_376;
            segment.source_fps = 30.0;
            Ok(())
        })?;

        let outcome = export(
            &project,
            &ExportSettings {
                destination: directory.path().join("quantized-boundary-out.mp4"),
                preset: ExportPreset::Custom,
                codec: Codec::H264,
                encoder: Some(software_encoder_for(&ffmpeg)),
                width: Some(320),
                height: Some(180),
                fps: Some(30.0),
                cut_mode: CutMode::Reencode,
                ..ExportSettings::default()
            },
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;

        assert!(outcome.validation.duration_ms.abs_diff(1_333) <= 1);
        for index in 0..=5 {
            let start = 0.645 + index as f64 * 0.005;
            let rms = pcm_rms(&ffmpeg, &outcome.output_path, start, 0.008)?;
            assert!(
                rms > 0.02,
                "audio dropped out at the quantized boundary near {:.3}s: RMS {rms}",
                start
            );
        }
        Ok(())
    }

    #[test]
    fn gap_filler_is_exact_black_video_and_silent_audio_in_timeline_order() -> Result<()> {
        let path = PathBuf::from("gap-source.mp4");
        let mut project = Project::new(path.clone(), 1_000);
        project.append(path.clone(), 1_000)?;
        project.segments[1].gap_before_ms = 500;
        assert_eq!(project.duration_ms(), 2_500);

        let info = library::MediaInfo {
            duration_ms: 1_000,
            width: 320,
            height: 180,
            display_width: 320,
            display_height: 180,
            rotation_degrees: 0,
            sample_aspect_ratio: (1, 1),
            fps: 30.0,
            video_codec: "h264".to_owned(),
            audio_tracks: Vec::new(),
            hdr: false,
            color: Default::default(),
        };
        let prepared = PreparedExport {
            project: project.clone(),
            sources: [(path.clone(), info)].into_iter().collect(),
            source_timing: [(
                path,
                SourceTiming {
                    video_start_seconds: 0.0,
                    audio_start_seconds: BTreeMap::new(),
                },
            )]
            .into_iter()
            .collect(),
            segment_timing: vec![
                SegmentTiming {
                    first_frame_seconds: 0.0,
                    native_duration_seconds: None,
                    native_frames: None,
                },
                SegmentTiming {
                    first_frame_seconds: 0.0,
                    native_duration_seconds: None,
                    native_frames: None,
                },
            ],
        };
        let settings = ExportSettings {
            destination: PathBuf::from("gap-out.mp4"),
            preset: ExportPreset::Custom,
            codec: Codec::H264,
            width: Some(320),
            height: Some(180),
            fps: Some(30.0),
            cut_mode: CutMode::Reencode,
            ..ExportSettings::default()
        };
        let shape = OutputShape {
            width: 320,
            height: 180,
            fps: 30.0,
            hdr: false,
            native_frame_timing: false,
            color: None,
        };
        let directory = tempfile::tempdir()?;
        let graph = build_filter_graph(&prepared, &settings, &shape, directory.path())?;

        // 500 ms of gap is exactly 15 frames at 30 FPS. The color source is
        // generated slightly long and cut by frame index so no boundary frame
        // can lengthen the export.
        assert!(
            graph.contains("color=c=black:s=320x180:r=30:d=0.533333333"),
            "gap video filler missing from:\n{graph}"
        );
        assert!(
            graph.contains("format=yuv420p,trim=end_frame=15,setsar=1"),
            "gap video filler must be cut to its exact 15 frames:\n{graph}"
        );
        assert!(
            graph.contains("anullsrc=r=48000:cl=stereo,atrim=duration=0.500000"),
            "gap audio silence missing from:\n{graph}"
        );
        assert!(
            graph.contains("[v0][a0][gv1][ga1][v1][a1]concat=n=3:v=1:a=1"),
            "gap filler must sit between the two sections in timeline order:\n{graph}"
        );
        let rendered = rendered_duration_seconds(&prepared, &shape)?;
        assert!((rendered - 2.5).abs() < 1.0e-9);
        assert!((rendered * 1_000.0 - project.duration_ms() as f64).abs() <= 1_000.0 / shape.fps);
        Ok(())
    }

    /// Regression for the one-frame-per-cut overrun. Two 2.000 s sections at
    /// 30 FPS must emit exactly 60 frames each; a timestamp trim that keeps the
    /// frame landing on the requested end would emit 61 per section.
    #[test]
    fn cfr_pieces_are_cut_to_exact_frame_counts() -> Result<()> {
        let path = PathBuf::from("frame-exact.mp4");
        let mut project = Project::new(path.clone(), 2_000);
        project.append(path.clone(), 2_000)?;
        let mut info = media_info(false, "bt709");
        info.duration_ms = 2_000;
        info.fps = 30.0;
        let prepared = PreparedExport {
            project: project.clone(),
            sources: [(path.clone(), info)].into_iter().collect(),
            source_timing: [(
                path,
                SourceTiming {
                    video_start_seconds: 0.0,
                    audio_start_seconds: BTreeMap::new(),
                },
            )]
            .into_iter()
            .collect(),
            segment_timing: vec![
                SegmentTiming {
                    first_frame_seconds: 0.0,
                    native_duration_seconds: None,
                    native_frames: None,
                };
                2
            ],
        };
        let settings = ExportSettings {
            destination: PathBuf::from("frame-exact-out.mp4"),
            preset: ExportPreset::Custom,
            codec: Codec::H264,
            width: Some(320),
            height: Some(180),
            fps: Some(30.0),
            cut_mode: CutMode::Reencode,
            ..ExportSettings::default()
        };
        let shape = OutputShape {
            width: 320,
            height: 180,
            fps: 30.0,
            hdr: false,
            native_frame_timing: false,
            color: None,
        };
        let pieces = render_pieces(&prepared, &shape)?;
        assert_eq!(
            pieces.iter().map(|piece| piece.frames).collect::<Vec<_>>(),
            vec![Some(60), Some(60)],
            "each 2 s section must be 60 frames"
        );
        let directory = tempfile::tempdir()?;
        let graph = build_filter_graph(&prepared, &settings, &shape, directory.path())?;
        assert_eq!(
            graph.matches("trim=end_frame=60").count(),
            2,
            "both CFR sections must be cut by exact frame index:\n{graph}"
        );
        assert!(
            !graph.contains("stop_duration=2.000000000,trim=duration="),
            "the final cut must not be a timestamp trim:\n{graph}"
        );
        let rendered = rendered_duration_seconds(&prepared, &shape)?;
        assert!((rendered - 4.0).abs() < 1.0e-9, "rendered {rendered}");
        Ok(())
    }

    /// A source whose exact rate rounds up in `format_rate` (29.9999 prints as
    /// "30") must still emit one frame per quantized output frame, not one
    /// extra per piece.
    #[test]
    fn cfr_frame_counts_ignore_the_decimal_filter_rate() -> Result<()> {
        let path = PathBuf::from("round-up.mp4");
        let mut project = Project::new(path.clone(), 2_000);
        project.append(path.clone(), 2_000)?;
        let info = media_info(false, "bt709");
        let prepared = PreparedExport {
            project,
            sources: [(path.clone(), info)].into_iter().collect(),
            source_timing: [(
                path,
                SourceTiming {
                    video_start_seconds: 0.0,
                    audio_start_seconds: BTreeMap::new(),
                },
            )]
            .into_iter()
            .collect(),
            segment_timing: vec![
                SegmentTiming {
                    first_frame_seconds: 0.0,
                    native_duration_seconds: None,
                    native_frames: None,
                };
                2
            ],
        };
        let shape = OutputShape {
            width: 320,
            height: 180,
            fps: 29.9999,
            hdr: false,
            native_frame_timing: false,
            color: None,
        };
        let settings = ExportSettings {
            destination: PathBuf::from("round-up-out.mp4"),
            preset: ExportPreset::Custom,
            codec: Codec::H264,
            width: Some(320),
            height: Some(180),
            fps: Some(29.9999),
            cut_mode: CutMode::Reencode,
            ..ExportSettings::default()
        };
        let pieces = render_pieces(&prepared, &shape)?;
        assert_eq!(
            pieces.iter().map(|piece| piece.frames).collect::<Vec<_>>(),
            vec![Some(60), Some(60)]
        );
        let directory = tempfile::tempdir()?;
        let graph = build_filter_graph(&prepared, &settings, &shape, directory.path())?;
        assert_eq!(graph.matches("trim=end_frame=60").count(), 2, "{graph}");
        // FFmpeg parses "30"; the exact duration follows that applied rate.
        let rendered = rendered_duration_seconds(&prepared, &shape)?;
        assert!((rendered - 4.0).abs() < 1.0e-9, "rendered {rendered}");
        Ok(())
    }

    #[ignore = "set NOISETOGGLE_MEDIA_DIR to the pinned tools; runs a real short export"]
    #[test]
    fn real_gap_export_is_black_silent_and_in_sync_after_the_gap() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped real gap export: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        let source = make_fixture(&ffmpeg, directory.path())?;
        let info = library::probe(&ffprobe, &source)?;
        let mut project = Project::new(source, info.duration_ms);
        project.split_at_timeline_ms(1_000)?;
        // Trim the first tail by 300 ms: the second section stays at 1 s and a
        // 300 ms black interval appears on the output timeline.
        project.trim_segment(0, 0, 700, false)?;
        assert_eq!(project.duration_ms(), info.duration_ms);
        assert_eq!(project.segments[1].gap_before_ms, 300);

        let outcome = export(
            &project,
            &ExportSettings {
                destination: directory.path().join("gap-export.mp4"),
                preset: ExportPreset::Custom,
                codec: Codec::H264,
                encoder: Some(software_encoder_for(&ffmpeg)),
                width: Some(320),
                height: Some(180),
                fps: Some(30.0),
                cut_mode: CutMode::Reencode,
                ..ExportSettings::default()
            },
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;

        let frame = 1_000.0 / 30.0;
        assert!(
            outcome
                .validation
                .duration_ms
                .abs_diff(project.duration_ms()) as f64
                <= frame,
            "export {} ms != timeline {} ms",
            outcome.validation.duration_ms,
            project.duration_ms()
        );

        // Black and silent inside the gap.
        let gap_luma = mean_gray_frame(&ffmpeg, &outcome.output_path, 0.85)?;
        assert!(gap_luma < 2.0, "gap frame was not black: {gap_luma}");
        let gap_rms = pcm_rms(&ffmpeg, &outcome.output_path, 0.75, 0.15)?;
        assert!(gap_rms < 0.005, "gap audio was not silent: {gap_rms}");

        // Picture and sound return after the gap, on time.
        let after_luma = mean_gray_frame(&ffmpeg, &outcome.output_path, 1.20)?;
        assert!(after_luma > 8.0, "picture did not return: {after_luma}");
        let after_rms = pcm_rms(&ffmpeg, &outcome.output_path, 1.10, 0.15)?;
        assert!(after_rms > 0.02, "audio did not return: {after_rms}");
        Ok(())
    }

    /// Exports a project saved from the GUI so its audio can be compared with
    /// the matching preview capture. QA-only; needs the pinned media tools.
    #[ignore = "set NOISETOGGLE_GUI_PROJECT, NOISETOGGLE_EXPORT_OUT and NOISETOGGLE_MEDIA_DIR"]
    #[test]
    fn real_gui_project_export_for_preview_comparison() -> Result<()> {
        let Ok(project_path) = std::env::var("NOISETOGGLE_GUI_PROJECT") else {
            eprintln!("Skipped GUI project export: NOISETOGGLE_GUI_PROJECT is unset");
            return Ok(());
        };
        let Ok(out) = std::env::var("NOISETOGGLE_EXPORT_OUT") else {
            eprintln!("Skipped GUI project export: NOISETOGGLE_EXPORT_OUT is unset");
            return Ok(());
        };
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped GUI project export: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let project: Project = serde_json::from_str(&std::fs::read_to_string(&project_path)?)?;
        project.validate()?;
        let settings = ExportSettings {
            destination: PathBuf::from(out),
            preset: ExportPreset::Custom,
            codec: Codec::H264,
            encoder: Some(software_encoder_for(&ffmpeg)),
            width: Some(320),
            height: Some(180),
            fps: Some(30.0),
            cut_mode: CutMode::Reencode,
            require_output_file: true,
            ..ExportSettings::default()
        };
        let outcome = export(
            &project,
            &settings,
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;
        eprintln!(
            "exported {} duration {} ms",
            outcome.output_path.display(),
            outcome.validation.duration_ms
        );
        Ok(())
    }

    fn mean_gray_frame(ffmpeg: &Path, path: &Path, seconds: f64) -> Result<f64> {
        let output = media_command(ffmpeg)
            .args(["-v", "error", "-nostdin", "-ss"])
            .arg(format!("{seconds:.6}"))
            .arg("-i")
            .arg(path)
            .args([
                "-frames:v",
                "1",
                "-vf",
                "format=gray",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()?;
        ensure!(
            output.status.success() && !output.stdout.is_empty(),
            "Could not read a frame at {seconds:.3}s"
        );
        let sum: u64 = output.stdout.iter().map(|pixel| u64::from(*pixel)).sum();
        Ok(sum as f64 / output.stdout.len() as f64)
    }

    #[test]
    fn legacy_out_of_bounds_effects_clip_to_the_shortened_timeline() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped legacy-effect test: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        let source = make_fixture(&ffmpeg, directory.path())?;
        let info = library::probe(&ffprobe, &source)?;
        let mut project = Project::new(source, info.duration_ms);
        project.add_text_overlay(TextOverlay::new("Clipped title", 100, 1_500))?;
        project.add_blur_region(BlurRegion {
            start_ms: 200,
            end_ms: 1_500,
            ..BlurRegion::default()
        })?;
        project.add_text_overlay(TextOverlay::new("Outside title", 1_100, 1_800))?;
        project.add_blur_region(BlurRegion {
            start_ms: 1_100,
            end_ms: 1_800,
            ..BlurRegion::default()
        })?;
        project.edit_segment(0, |segment| {
            segment.end_ms = 1_000;
            Ok(())
        })?;

        let settings = ExportSettings {
            destination: directory.path().join("legacy-effects.mp4"),
            preset: ExportPreset::Custom,
            codec: Codec::H264,
            encoder: Some(software_encoder_for(&ffmpeg)),
            width: Some(320),
            height: Some(180),
            fps: Some(30.0),
            cut_mode: CutMode::Reencode,
            ..ExportSettings::default()
        };
        let prepared = prepare(&project, &ffprobe)?;
        let shape = resolve_output_shape(&prepared.project, &prepared.sources, &settings)?;
        let filter_directory = tempfile::tempdir()?;
        let graph = build_filter_graph(&prepared, &settings, &shape, filter_directory.path())?;
        assert_eq!(graph.matches("gte(t,0.200000)*lt(t,1.000000)").count(), 1);
        assert!(!graph.contains("1.100000"));
        assert!(!graph.contains("1.800000"));
        let ass = fs::read_to_string(filter_directory.path().join("overlays.ass"))?;
        assert!(ass.contains("Dialogue: 0,0:00:00.08,0:00:00.98"));
        assert!(!ass.contains("1.10"));
        assert!(!ass.contains("1.80"));

        let outcome = export(
            &project,
            &settings,
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;
        assert_eq!(outcome.validation.duration_ms, 1_000);
        assert!(outcome.output_path.is_file());
        Ok(())
    }

    #[test]
    fn malformed_effect_ranges_are_not_silently_ignored() {
        let shape = OutputShape {
            width: 320,
            height: 180,
            fps: 30.0,
            hdr: false,
            native_frame_timing: false,
            color: None,
        };
        let mut graph = Vec::new();
        let blur = BlurRegion {
            id: 1,
            start_ms: 500,
            end_ms: 500,
            ..BlurRegion::default()
        };
        let error = add_blur_filter(&mut graph, "in", &blur, &shape, 1_000, 0).unwrap_err();
        assert!(error.to_string().contains("empty or reversed time range"));

        let directory = tempfile::tempdir().unwrap();
        let mut graph = Vec::new();
        let mut overlay = TextOverlay::new("Invalid", 500, 500);
        overlay.id = 1;
        let error = add_ass_text_filter(
            &mut graph,
            "in",
            std::slice::from_ref(&overlay),
            &shape,
            1_000,
            directory.path(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("empty or reversed time range"));
    }

    #[cfg(windows)]
    #[test]
    fn text_filter_copies_the_styled_font_and_uses_half_open_timing() -> Result<()> {
        let shape = OutputShape {
            width: 320,
            height: 180,
            fps: 30.0,
            hdr: false,
            native_frame_timing: false,
            color: None,
        };
        let resolved = crate::fonts::resolve_font_file("Segoe UI", true, true)?;
        let resolved_data = fs::read(&resolved)?;
        let resolved_face = ttf_parser::Face::parse(&resolved_data, 0)?;
        if !(resolved_face.is_bold() && resolved_face.is_italic()) {
            eprintln!("Skipped styled-font export test: Segoe UI bold italic is unavailable");
            return Ok(());
        }

        let directory = tempfile::tempdir()?;
        let mut overlay = TextOverlay::new("Styled", 0, 1_000);
        overlay.id = 1;
        overlay.bold = true;
        overlay.italic = true;
        let mut graph = Vec::new();
        add_ass_text_filter(
            &mut graph,
            "in",
            std::slice::from_ref(&overlay),
            &shape,
            1_000,
            directory.path(),
        )?;
        assert!(graph[0].contains("subtitles=filename=overlays.ass:fontsdir=overlay-fonts"));
        let ass = fs::read_to_string(directory.path().join("overlays.ass"))?;
        assert!(ass.contains("Dialogue: 0,0:00:00.00,0:00:00.98"));

        let copied_font = fs::read_dir(directory.path().join("overlay-fonts"))?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("font-0."))
            })
            .context("Find the copied overlay font")?;
        let copied_data = fs::read(copied_font)?;
        let copied_face = ttf_parser::Face::parse(&copied_data, 0)?;
        assert!(copied_face.is_bold());
        assert!(copied_face.is_italic());
        Ok(())
    }

    #[test]
    fn source_end_cut_pads_short_audio_and_keeps_video_frames() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped source-edge test: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("short-audio.mkv");
        let status = media_command(&ffmpeg)
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=30",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-filter_complex",
                "[1:a]atrim=duration=0.600000[a]",
                "-map",
                "0:v",
                "-map",
                "[a]",
                "-t",
                "2.000000",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "30",
                "-c:a",
                "aac",
            ])
            .arg(&source)
            .status()?;
        ensure!(status.success(), "Could not create short-audio fixture");
        let info = library::probe(&ffprobe, &source)?;
        let mut project = Project::new(source, info.duration_ms);
        project.edit_segment(0, |segment| {
            segment.start_ms = 1_500;
            segment.end_ms = info.duration_ms;
            segment.source_fps = 30.0;
            Ok(())
        })?;
        let outcome = export(
            &project,
            &ExportSettings {
                destination: directory.path().join("source-end.mp4"),
                preset: ExportPreset::Custom,
                codec: Codec::H264,
                encoder: Some(software_encoder_for(&ffmpeg)),
                width: Some(320),
                height: Some(180),
                fps: Some(30.0),
                cut_mode: CutMode::Reencode,
                ..ExportSettings::default()
            },
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;
        assert!(outcome.validation.decoded_cleanly);
        assert!(outcome.validation.audio_streams >= 1);
        assert!(outcome.validation.duration_ms.abs_diff(500) <= 34);
        let times = frame_times(&ffprobe, &outcome.output_path)?;
        assert!(times.len() >= 15, "source-end cut dropped video frames");
        Ok(())
    }

    #[test]
    fn render_frame_at_uses_export_overlays_and_one_source_frame() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped frame-render test: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        let source = make_fixture(&ffmpeg, directory.path())?;
        let info = library::probe(&ffprobe, &source)?;
        let mut project = Project::new(source, info.duration_ms);
        project.edit_segment(0, |segment| {
            segment.start_ms = 250;
            segment.end_ms = 1_750;
            segment.source_fps = 30.0;
            segment.video_fade_in_ms = 200;
            Ok(())
        })?;
        project.add_text_overlay(TextOverlay::new("EXPORT FRAME", 100, 1_200))?;
        project.add_blur_region(BlurRegion {
            id: 0,
            start_ms: 100,
            end_ms: 1_200,
            x: 0.1,
            y: 0.1,
            width: 0.3,
            height: 0.25,
            strength: 12.0,
        })?;
        let settings = ExportSettings {
            destination: directory.path().join("unused.mp4"),
            preset: ExportPreset::Custom,
            codec: Codec::H264,
            encoder: Some(software_encoder_for(&ffmpeg)),
            width: Some(320),
            height: Some(180),
            fps: Some(30.0),
            cut_mode: CutMode::Reencode,
            ..ExportSettings::default()
        };
        let tools = FrameRenderTools {
            ffmpeg: &ffmpeg,
            ffprobe: &ffprobe,
        };
        let rendered = render_frame_at(
            &project,
            &settings,
            500,
            tools,
            &CancellationToken::default(),
        )?;
        assert!(rendered.starts_with(b"\x89PNG\r\n\x1a\n"));
        let width = u32::from_be_bytes(rendered[16..20].try_into()?);
        let height = u32::from_be_bytes(rendered[20..24].try_into()?);
        assert_eq!((width, height), (320, 180));

        let mut plain = project.clone();
        plain.overlays.clear();
        plain.blur_regions.clear();
        let plain_frame =
            render_frame_at(&plain, &settings, 500, tools, &CancellationToken::default())?;
        assert_ne!(
            rendered, plain_frame,
            "export text and blur were absent from the rendered frame"
        );

        let cancelled = CancellationToken::default();
        cancelled.cancel();
        assert!(render_frame_at(&project, &settings, 500, tools, &cancelled).is_err());
        Ok(())
    }

    #[test]
    fn ass_text_boundaries_keep_the_same_surrounding_60fps_frames() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped ASS boundary test: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("black-60fps.mp4");
        let status = media_command(&ffmpeg)
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=320x180:r=60:d=1",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=stereo",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "60",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&source)
            .status()?;
        ensure!(status.success(), "Could not create ASS boundary fixture");
        let info = library::probe(&ffprobe, &source)?;
        let mut project = Project::new(source, info.duration_ms);
        let mut overlay = TextOverlay::new("BOUNDARY", 17, 50);
        overlay.font_size = 48;
        overlay.x = 0.5;
        overlay.y = 0.5;
        project.add_text_overlay(overlay)?;
        let destination = directory.path().join("boundary.mp4");
        let settings = ExportSettings {
            destination,
            preset: ExportPreset::Custom,
            codec: Codec::H264,
            encoder: Some(software_encoder_for(&ffmpeg)),
            width: Some(320),
            height: Some(180),
            fps: Some(60.0),
            cut_mode: CutMode::Reencode,
            ..ExportSettings::default()
        };
        let outcome = export(
            &project,
            &settings,
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;
        let decoded = media_command(&ffmpeg)
            .args(["-v", "error", "-nostdin", "-i"])
            .arg(&outcome.output_path)
            .args(["-vf", "format=gray", "-f", "rawvideo", "pipe:1"])
            .output()?;
        ensure!(
            decoded.status.success(),
            "Decode ASS boundary frames: {}",
            String::from_utf8_lossy(&decoded.stderr)
        );
        let frame_len = 320 * 180;
        ensure!(
            decoded.stdout.len() >= frame_len * 4,
            "ASS boundary export has too few frames"
        );
        let visible = decoded
            .stdout
            .chunks_exact(frame_len)
            .take(4)
            .map(|frame| frame.iter().filter(|pixel| **pixel >= 128).count())
            .collect::<Vec<_>>();
        assert_eq!(visible[0], 0, "text appeared before its first frame");
        assert_eq!(visible[1], 0, "text appeared one frame early at 16.667 ms");
        assert!(
            visible[2] > 0,
            "text was absent from the first active frame"
        );
        assert_eq!(visible[3], 0, "text remained on the end boundary frame");
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn shared_ass_hello_48_keeps_preview_metrics_in_pinned_ffmpeg() -> Result<()> {
        let Some((ffmpeg, _)) = media_tools() else {
            eprintln!("Skipped ASS parity test: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        let overlay = TextOverlay {
            id: 1,
            text: "Hello".to_owned(),
            start_ms: 0,
            end_ms: 1_000,
            font_family: "Segoe UI".to_owned(),
            font_size: 48,
            x: 0.5,
            y: 0.5,
            ..TextOverlay::default()
        };
        let document = text_render::script(&[overlay], 1_000, 1_280, 720, Some(30.0))?
            .context("ASS parity script was empty")?;
        fs::write(directory.path().join("hello.ass"), document)?;
        let frame = directory.path().join("hello.png");
        let output = media_command(&ffmpeg)
            .current_dir(directory.path())
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=1280x720:d=1",
                "-vf",
                "ass=hello.ass",
                "-frames:v",
                "1",
                "-y",
            ])
            .arg(&frame)
            .output()?;
        ensure!(
            output.status.success(),
            "Render shared ASS parity frame: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(visible_png_bounds(&fs::read(frame)?)?, (79, 28));
        Ok(())
    }

    // ---------------------------------------------------------------------
    // Headless export-audio measurement against a real recording.
    //
    // Runs the exact audio filter graph `audio_filters` supplies to ffmpeg
    // for the export path and compares the decoded result with each source
    // stream decoded alone. Ignored by default.
    // ---------------------------------------------------------------------

    const AUDIO2_BLOCK: usize = 960;

    #[derive(Clone, Copy)]
    enum ExportExpected<'a> {
        AllAudio,
        Components(&'a [u32]),
        Silence,
    }

    struct ExportScenario<'a> {
        id: &'a str,
        mode: Option<AudioMode>,
        enabled: &'a [u32],
        muted: &'a [u32],
        gains: &'a [(u32, f64)],
        expected: ExportExpected<'a>,
    }

    fn audio2_env(name: &str) -> Option<PathBuf> {
        env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
    }

    fn f32le_mono(bytes: &[u8], channels: usize) -> Vec<f32> {
        bytes
            .chunks_exact(4 * channels)
            .map(|frame| {
                (0..channels)
                    .map(|c| f32::from_le_bytes(frame[c * 4..c * 4 + 4].try_into().unwrap()))
                    .sum::<f32>()
                    / channels as f32
            })
            .collect()
    }

    fn audio2_decode(ffmpeg: &Path, file: &Path, ordinal: u32, start: &str) -> Result<Vec<f32>> {
        let output = media_command(ffmpeg)
            .args(["-v", "error", "-nostdin", "-ss", start, "-t", "10", "-i"])
            .arg(file)
            .args([
                "-map",
                &format!("0:a:{ordinal}"),
                "-ac",
                "2",
                "-ar",
                "48000",
                "-f",
                "f32le",
                "-",
            ])
            .output()?;
        ensure!(
            output.status.success(),
            "ffmpeg stream {ordinal} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(f32le_mono(&output.stdout, 2))
    }

    fn audio2_rms(samples: &[f32]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        (samples
            .iter()
            .map(|sample| f64::from(*sample) * f64::from(*sample))
            .sum::<f64>()
            / samples.len() as f64)
            .sqrt()
    }

    fn audio2_rms_db(samples: &[f32]) -> f64 {
        20.0 * (audio2_rms(samples) + 1e-12).log10()
    }

    fn audio2_envelope(samples: &[f32]) -> Vec<f32> {
        samples
            .chunks(AUDIO2_BLOCK)
            .filter(|chunk| !chunk.is_empty())
            .map(|chunk| {
                (chunk
                    .iter()
                    .map(|sample| f64::from(*sample) * f64::from(*sample))
                    .sum::<f64>()
                    / chunk.len() as f64)
                    .sqrt() as f32
            })
            .collect()
    }

    fn audio2_standardized(values: &[f32]) -> Vec<f64> {
        let n = values.len().max(1) as f64;
        let mean = values.iter().map(|v| f64::from(*v)).sum::<f64>() / n;
        let variance = values
            .iter()
            .map(|v| (f64::from(*v) - mean).powi(2))
            .sum::<f64>()
            / n;
        let std = variance.sqrt().max(1e-12);
        values
            .iter()
            .map(|v| (f64::from(*v) - mean) / std)
            .collect()
    }

    fn audio2_pearson(a: &[f64], b: &[f64]) -> f64 {
        let n = a.len().min(b.len());
        if n < 2 {
            return 0.0;
        }
        let mean_a = a[..n].iter().sum::<f64>() / n as f64;
        let mean_b = b[..n].iter().sum::<f64>() / n as f64;
        let mut cov = 0.0;
        let mut var_a = 0.0;
        let mut var_b = 0.0;
        for i in 0..n {
            let da = a[i] - mean_a;
            let db = b[i] - mean_b;
            cov += da * db;
            var_a += da * da;
            var_b += db * db;
        }
        if var_a <= 1e-15 || var_b <= 1e-15 {
            return 0.0;
        }
        cov / (var_a.sqrt() * var_b.sqrt())
    }

    fn audio2_best_corr(a: &[f32], b: &[f32], max_lag: isize) -> (f64, isize) {
        let ea = audio2_standardized(&audio2_envelope(a));
        let eb = audio2_standardized(&audio2_envelope(b));
        let mut best: (f64, isize) = (0.0, 0);
        for lag in -max_lag..=max_lag {
            let (start_a, start_b) = if lag >= 0 {
                (lag as usize, 0usize)
            } else {
                (0usize, (-lag) as usize)
            };
            let len = ea
                .len()
                .saturating_sub(start_a)
                .min(eb.len().saturating_sub(start_b));
            if len < 10 {
                continue;
            }
            let corr = audio2_pearson(&ea[start_a..start_a + len], &eb[start_b..start_b + len]);
            if corr.abs() > best.0.abs() {
                best = (corr, lag);
            }
        }
        best
    }

    fn audio2_sample_corr(a: &[f32], b: &[f32], lag_blocks: isize) -> f64 {
        let shift = lag_blocks * AUDIO2_BLOCK as isize;
        let (start_a, start_b) = if shift >= 0 {
            (shift as usize, 0usize)
        } else {
            (0usize, (-shift) as usize)
        };
        let len = a
            .len()
            .saturating_sub(start_a)
            .min(b.len().saturating_sub(start_b));
        if len < AUDIO2_BLOCK * 5 {
            return 0.0;
        }
        let sa: Vec<f64> = a[start_a..start_a + len]
            .iter()
            .map(|v| f64::from(*v))
            .collect();
        let sb: Vec<f64> = b[start_b..start_b + len]
            .iter()
            .map(|v| f64::from(*v))
            .collect();
        audio2_pearson(&sa, &sb)
    }

    fn audio2_sum(
        references: &std::collections::BTreeMap<u32, Vec<f32>>,
        ids: &[u32],
        gains: &[(u32, f64)],
    ) -> Vec<f32> {
        let length = ids
            .iter()
            .filter_map(|id| references.get(id).map(Vec::len))
            .min()
            .unwrap_or(0);
        let mut sum = vec![0.0f32; length];
        for id in ids {
            let Some(reference) = references.get(id) else {
                continue;
            };
            let gain = gains
                .iter()
                .find(|(track, _)| track == id)
                .map_or(1.0, |(_, gain)| *gain) as f32;
            for (slot, sample) in sum.iter_mut().zip(&reference[..length]) {
                *slot += sample * gain;
            }
        }
        sum
    }

    fn audio2_residual(
        outputs: &std::collections::BTreeMap<String, Vec<f32>>,
        base: &str,
        current: &[f32],
        references: &std::collections::BTreeMap<u32, Vec<f32>>,
        removed: &[u32],
        gains: &[(u32, f64)],
    ) -> (f64, f64) {
        let Some(reference) = outputs.get(base) else {
            return (0.0, 0.0);
        };
        let length = reference.len().min(current.len());
        let residual: Vec<f32> = (0..length)
            .map(|index| reference[index] - current[index])
            .collect();
        let expected = audio2_sum(references, removed, gains);
        let (corr, lag) = audio2_best_corr(&residual, &expected, 50);
        (corr, audio2_sample_corr(&residual, &expected, lag))
    }

    #[test]
    #[ignore = "set NOISETOGGLE_REAL_AUDIO_FILE, NOISETOGGLE_FFMPEG, NOISETOGGLE_FFPROBE and NOISETOGGLE_AUDIO2_EVIDENCE"]
    fn real_recording_export_audio2_measurement() {
        let (Some(file), Some(ffmpeg), Some(ffprobe), Some(evidence)) = (
            audio2_env("NOISETOGGLE_REAL_AUDIO_FILE"),
            audio2_env("NOISETOGGLE_FFMPEG"),
            audio2_env("NOISETOGGLE_FFPROBE"),
            audio2_env("NOISETOGGLE_AUDIO2_EVIDENCE"),
        ) else {
            eprintln!("Skipped audio2 export measurement: one or more env paths are unset");
            return;
        };
        run_export_audio2_measurement(&file, &ffmpeg, &ffprobe, &evidence)
            .expect("export audio2 measurement");
    }

    fn run_export_audio2_measurement(
        file: &Path,
        ffmpeg: &Path,
        ffprobe: &Path,
        evidence: &Path,
    ) -> Result<()> {
        use crate::library::{initial_audio_track_settings_from_sources, probe};
        use std::collections::BTreeMap;

        fs::create_dir_all(evidence)?;
        let info = probe(ffprobe, file)?;
        ensure!(
            info.audio_tracks.len() >= 5,
            "expected at least five audio streams, found {}",
            info.audio_tracks.len()
        );
        let base_settings = initial_audio_track_settings_from_sources(&info.audio_tracks);
        let start_secs = std::env::var("NOISETOGGLE_AUDIO2_START")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(60);
        let start = start_secs.to_string();
        let mut references: BTreeMap<u32, Vec<f32>> = BTreeMap::new();
        for ordinal in 0..info.audio_tracks.len() as u32 {
            references.insert(ordinal, audio2_decode(ffmpeg, file, ordinal, &start)?);
        }
        let all_audio = references.get(&0).cloned().unwrap_or_default();
        let timing = SourceTiming {
            video_start_seconds: 0.0,
            audio_start_seconds: (0..info.audio_tracks.len() as u32)
                .map(|ordinal| (ordinal, 0.0))
                .collect(),
        };
        let segment_timing = SegmentTiming {
            first_frame_seconds: 0.0,
            native_duration_seconds: None,
            native_frames: None,
        };

        let scenarios = [
            ExportScenario {
                id: "combined_default",
                mode: None,
                enabled: &[0],
                muted: &[],
                gains: &[],
                expected: ExportExpected::AllAudio,
            },
            ExportScenario {
                id: "combined_stem_controls_ignored",
                mode: Some(AudioMode::Combined),
                enabled: &[0, 1, 2, 3],
                muted: &[2],
                gains: &[(1, 0.25)],
                expected: ExportExpected::AllAudio,
            },
            ExportScenario {
                id: "individual_default",
                mode: Some(AudioMode::Individual),
                enabled: &[0, 1, 2, 3, 4],
                muted: &[],
                gains: &[],
                expected: ExportExpected::Components(&[1, 2, 3, 4]),
            },
            ExportScenario {
                id: "individual_discord_muted",
                mode: Some(AudioMode::Individual),
                enabled: &[0, 1, 2, 3, 4],
                muted: &[2],
                gains: &[],
                expected: ExportExpected::Components(&[1, 3, 4]),
            },
            ExportScenario {
                id: "individual_mic_removed",
                mode: Some(AudioMode::Individual),
                enabled: &[0, 1, 2, 3],
                muted: &[],
                gains: &[],
                expected: ExportExpected::Components(&[1, 2, 3]),
            },
            ExportScenario {
                id: "individual_game_mic_only",
                mode: Some(AudioMode::Individual),
                enabled: &[0, 1, 4],
                muted: &[],
                gains: &[],
                expected: ExportExpected::Components(&[1, 4]),
            },
            ExportScenario {
                id: "individual_discord_minus6db",
                mode: Some(AudioMode::Individual),
                enabled: &[0, 1, 2, 3, 4],
                muted: &[],
                gains: &[(2, 0.501_187)],
                expected: ExportExpected::Components(&[1, 2, 3, 4]),
            },
            ExportScenario {
                id: "combined_all_audio_muted",
                mode: Some(AudioMode::Combined),
                enabled: &[0, 1, 2, 3, 4],
                muted: &[0],
                gains: &[],
                expected: ExportExpected::Silence,
            },
        ];

        let mut rows = Vec::new();
        let mut graph_lines = Vec::new();
        let mut outputs: BTreeMap<String, Vec<f32>> = BTreeMap::new();
        let mut baseline_rms = 0.0f64;
        for scenario in &scenarios {
            let mut segment = Segment::full(file.to_path_buf(), info.duration_ms);
            segment.start_ms = start_secs * 1_000;
            segment.end_ms = start_secs * 1_000 + 10_000;
            segment.source_duration_ms = info.duration_ms;
            segment.audio_tracks = base_settings.clone();
            segment.audio_mode = scenario.mode;
            for track in &mut segment.audio_tracks {
                track.enabled = scenario.enabled.contains(&track.track_id);
                track.muted = scenario.muted.contains(&track.track_id);
                if let Some((_, gain)) = scenario.gains.iter().find(|(id, _)| *id == track.track_id)
                {
                    track.gain = *gain;
                }
            }
            let filters = audio_filters(
                0,
                &segment,
                &info,
                &timing,
                segment_timing,
                10.0,
                SegmentSolo::default(),
            )?;
            let graph = format!("{};[a0]anull[out]", filters.join(";"));
            let output = media_command(ffmpeg)
                .args(["-v", "error", "-nostdin", "-ss", &start, "-t", "10", "-i"])
                .arg(file)
                .arg("-filter_complex")
                .arg(&graph)
                .args([
                    "-map", "[out]", "-vn", "-ac", "2", "-ar", "48000", "-f", "f32le", "-",
                ])
                .output()?;
            ensure!(
                output.status.success(),
                "export ffmpeg failed for {}: {}",
                scenario.id,
                String::from_utf8_lossy(&output.stderr)
            );
            fs::write(
                evidence.join(format!("export-{}.f32", scenario.id)),
                &output.stdout,
            )?;
            let samples = f32le_mono(&output.stdout, 2);
            outputs.insert(scenario.id.to_owned(), samples.clone());
            let expected = match scenario.expected {
                ExportExpected::AllAudio => all_audio.clone(),
                ExportExpected::Components(ids) => audio2_sum(&references, ids, scenario.gains),
                ExportExpected::Silence => vec![0.0; samples.len()],
            };
            let (corr_expected, lag) = audio2_best_corr(&samples, &expected, 50);
            let expected_sample_corr = if matches!(scenario.expected, ExportExpected::Silence) {
                0.0
            } else {
                audio2_sample_corr(&samples, &expected, lag)
            };
            let (corr_all, _) = audio2_best_corr(&samples, &all_audio, 50);
            let source_corr = |ordinal: u32| {
                references
                    .get(&ordinal)
                    .map_or(0.0, |reference| audio2_best_corr(&samples, reference, 50).0)
            };
            let output_rms = audio2_rms(&samples);
            if scenario.id == "combined_default" {
                baseline_rms = output_rms;
            }
            let ratio = if baseline_rms > 0.0 {
                output_rms / baseline_rms
            } else {
                0.0
            };
            let (residual_corr, residual_sample_corr) = match scenario.id {
                "individual_discord_muted" => audio2_residual(
                    &outputs,
                    "individual_default",
                    &samples,
                    &references,
                    &[2],
                    &[],
                ),
                "individual_mic_removed" => audio2_residual(
                    &outputs,
                    "individual_default",
                    &samples,
                    &references,
                    &[4],
                    &[],
                ),
                "individual_game_mic_only" => audio2_residual(
                    &outputs,
                    "individual_default",
                    &samples,
                    &references,
                    &[2, 3],
                    &[],
                ),
                "individual_discord_minus6db" => audio2_residual(
                    &outputs,
                    "individual_default",
                    &samples,
                    &references,
                    &[2],
                    &[(2, 0.501_187)],
                ),
                _ => (0.0, 0.0),
            };
            graph_lines.push(format!("{}\t{graph}", scenario.id));
            rows.push(format!(
                "{},{:.3},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4}",
                scenario.id,
                audio2_rms_db(&samples),
                ratio,
                corr_all,
                corr_expected,
                expected_sample_corr,
                source_corr(1),
                source_corr(2),
                source_corr(3),
                source_corr(4),
                residual_corr,
                residual_sample_corr,
            ));
            eprintln!(
                "{:<34} rms {:>8.2} dB  expected corr {:+.3} (sample {:+.3})  all {:+.3}  game {:+.3} discord {:+.3} wave {:+.3} mic {:+.3}  residual {:+.3} (sample {:+.3})",
                scenario.id,
                audio2_rms_db(&samples),
                corr_expected,
                expected_sample_corr,
                corr_all,
                source_corr(1),
                source_corr(2),
                source_corr(3),
                source_corr(4),
                residual_corr,
                residual_sample_corr,
            );
        }
        let header = "scenario,rms_db,rms_ratio_vs_combined,corr_all_audio,corr_expected,expected_sample_corr,corr_game,corr_discord,corr_wave,corr_mic,residual_corr,residual_sample_corr";
        fs::write(
            evidence.join("export-metrics.csv"),
            format!("{header}\n{}\n", rows.join("\n")),
        )?;
        fs::write(evidence.join("export-graphs.txt"), graph_lines.join("\n"))?;
        fs::write(
            evidence.join("export-scenarios.txt"),
            format!(
                "file={}\nstart={}s\nlength=10s\naudio_streams={}\n",
                file.display(),
                start_secs,
                info.audio_tracks.len()
            ),
        )?;
        Ok(())
    }

    fn mixed_settings() -> ExportSettings {
        ExportSettings {
            destination: PathBuf::from("mixed-out.mp4"),
            preset: ExportPreset::Custom,
            codec: Codec::H264,
            width: Some(640),
            height: Some(360),
            fps: Some(30.0),
            cut_mode: CutMode::Reencode,
            ..ExportSettings::default()
        }
    }

    fn mixed_shape() -> OutputShape {
        OutputShape {
            width: 640,
            height: 360,
            fps: 30.0,
            hdr: false,
            native_frame_timing: false,
            color: None,
        }
    }

    #[test]
    fn mixed_resolution_and_duration_sources_scale_concat_and_fill_silence() -> Result<()> {
        use crate::library::{AudioTrack, initial_audio_track_settings_from_sources};

        let first = PathBuf::from("mixed-first.mp4");
        let second = PathBuf::from("mixed-second.mkv");
        let mut first_info = media_info(false, "bt709");
        first_info.duration_ms = 2_000;
        first_info.width = 1_280;
        first_info.height = 720;
        first_info.display_width = 1_280;
        first_info.display_height = 720;
        first_info.fps = 30.0;
        first_info.audio_tracks = vec![AudioTrack {
            index: 0,
            name: "Audio".to_owned(),
            codec: "aac".to_owned(),
            channels: 2,
            sample_rate: Some(48_000),
            ..AudioTrack::default()
        }];
        let mut second_info = media_info(false, "bt709");
        second_info.duration_ms = 3_000;
        second_info.width = 1_920;
        second_info.height = 1_080;
        second_info.display_width = 1_920;
        second_info.display_height = 1_080;
        second_info.fps = 60.0;
        second_info.audio_tracks = Vec::new();

        let mut first_segment = Segment::full(first.clone(), 2_000);
        first_segment.source_fps = 30.0;
        first_segment.transform.crop.left = 0.1;
        first_segment.audio_tracks =
            initial_audio_track_settings_from_sources(&first_info.audio_tracks);
        let mut second_segment = Segment::full(second.clone(), 3_000);
        second_segment.source_fps = 60.0;
        // Half speed makes this clip six seconds long on the timeline.
        second_segment.speed = 0.5;
        let mut project = Project::new(first.clone(), 2_000);
        project.segments[0] = first_segment;
        project.append_existing_segment(second_segment)?;
        assert_eq!(project.duration_ms(), 8_000);

        let prepared = PreparedExport {
            project: project.clone(),
            sources: [(first.clone(), first_info), (second.clone(), second_info)]
                .into_iter()
                .collect(),
            source_timing: [
                (
                    first,
                    SourceTiming {
                        video_start_seconds: 0.0,
                        audio_start_seconds: BTreeMap::from([(0, 0.0)]),
                    },
                ),
                (
                    second,
                    SourceTiming {
                        video_start_seconds: 0.0,
                        audio_start_seconds: BTreeMap::new(),
                    },
                ),
            ]
            .into_iter()
            .collect(),
            segment_timing: vec![
                SegmentTiming {
                    first_frame_seconds: 0.0,
                    native_duration_seconds: None,
                    native_frames: None,
                };
                2
            ],
        };
        let directory = tempfile::tempdir()?;
        let graph = build_filter_graph(
            &prepared,
            &mixed_settings(),
            &mixed_shape(),
            directory.path(),
        )?;

        assert_eq!(
            graph
                .matches("scale=w=640:h=360:force_original_aspect_ratio=decrease")
                .count(),
            2,
            "both different source sizes must be scaled to the output: {graph}"
        );
        assert!(
            graph.contains("crop=w='iw*0.90000000':h='ih*1.00000000'"),
            "the first clip keeps its own crop: {graph}"
        );
        assert_eq!(
            graph.matches("fps=30:start_time=0").count(),
            2,
            "both a 30 fps and a 60 fps source must land on the output grid: {graph}"
        );
        assert!(
            graph.contains("setpts=(PTS-STARTPTS)/0.500000000"),
            "the second clip keeps its own speed: {graph}"
        );
        assert!(
            graph.contains("anullsrc=r=48000:cl=stereo,atrim=duration=6.000000"),
            "a source without audio must export silent filler of its rendered length: {graph}"
        );
        assert!(
            graph.contains("[v0][a0][v1][a1]concat=n=2:v=1:a=1"),
            "mixed sources must join in timeline order: {graph}"
        );
        let rendered = rendered_duration_seconds(&prepared, &mixed_shape())?;
        assert!((rendered - 8.0).abs() < 1.0e-9, "rendered {rendered}");
        assert!((rendered * 1_000.0 - project.duration_ms() as f64).abs() <= 1_000.0 / 30.0);
        Ok(())
    }

    #[test]
    fn mixed_audio_stream_layouts_keep_per_clip_routing() -> Result<()> {
        use crate::library::{AudioTrack, initial_audio_track_settings_from_sources};
        use std::collections::BTreeMap;

        let first = PathBuf::from("mixed-audio-a.mp4");
        let second = PathBuf::from("mixed-audio-b.mp4");
        let first_tracks = [
            "All Audio",
            "WardogsClient-Win64-Shipping",
            "Discord",
            "Elgato.WaveLink",
            "Microphone",
        ]
        .iter()
        .enumerate()
        .map(|(index, name)| AudioTrack {
            index: index as u32,
            name: (*name).to_owned(),
            codec: "aac".to_owned(),
            channels: 2,
            ..AudioTrack::default()
        })
        .collect::<Vec<_>>();
        let second_tracks = ["Game", "Voice"]
            .iter()
            .enumerate()
            .map(|(index, name)| AudioTrack {
                index: index as u32,
                name: (*name).to_owned(),
                codec: "aac".to_owned(),
                channels: 2,
                ..AudioTrack::default()
            })
            .collect::<Vec<_>>();
        let mut first_info = media_info(false, "bt709");
        first_info.audio_tracks = first_tracks;
        let mut second_info = media_info(false, "bt709");
        second_info.audio_tracks = second_tracks;

        let mut first_segment = Segment::full(first.clone(), 1_000);
        first_segment.audio_tracks =
            initial_audio_track_settings_from_sources(&first_info.audio_tracks);
        first_segment.audio_mode = Some(AudioMode::Combined);
        let mut second_segment = Segment::full(second.clone(), 1_000);
        second_segment.audio_tracks =
            initial_audio_track_settings_from_sources(&second_info.audio_tracks);
        for track in &mut second_segment.audio_tracks {
            track.enabled = true;
        }
        second_segment.audio_mode = Some(AudioMode::Individual);

        let mut project = Project::new(first.clone(), 1_000);
        project.segments[0] = first_segment;
        project.append_existing_segment(second_segment)?;
        let mut audio_starts = BTreeMap::new();
        audio_starts.insert(0, 0.0);
        let prepared = PreparedExport {
            project,
            sources: [(first.clone(), first_info), (second.clone(), second_info)]
                .into_iter()
                .collect(),
            source_timing: [
                (
                    first,
                    SourceTiming {
                        video_start_seconds: 0.0,
                        audio_start_seconds: audio_starts.clone(),
                    },
                ),
                (
                    second,
                    SourceTiming {
                        video_start_seconds: 0.0,
                        audio_start_seconds: BTreeMap::from([(0, 0.0), (1, 0.0)]),
                    },
                ),
            ]
            .into_iter()
            .collect(),
            segment_timing: vec![
                SegmentTiming {
                    first_frame_seconds: 0.0,
                    native_duration_seconds: None,
                    native_frames: None,
                };
                2
            ],
        };
        let directory = tempfile::tempdir()?;
        let graph = build_filter_graph(
            &prepared,
            &mixed_settings(),
            &mixed_shape(),
            directory.path(),
        )?;

        assert!(graph.contains("[0:a:0]"), "combined track: {graph}");
        assert!(
            !graph.contains("[0:a:1]") && !graph.contains("[0:a:4]"),
            "combined routing must not mix the stems it contains: {graph}"
        );
        assert!(
            graph.contains("[1:a:0]") && graph.contains("[1:a:1]"),
            "individual stems from a different layout must all be mapped: {graph}"
        );
        assert!(
            graph.contains("amix=inputs=2"),
            "the second clip mixes its two stems: {graph}"
        );
        assert!(
            graph.contains("concat=n=2:v=1:a=1"),
            "mixed audio layouts must still concat: {graph}"
        );
        Ok(())
    }

    fn make_mixed_source(
        ffmpeg: &Path,
        directory: &Path,
        name: &str,
        size: &str,
        rate: u32,
        frequency: u32,
        channels: u32,
    ) -> Result<PathBuf> {
        let path = directory.join(name);
        let output = media_command(ffmpeg)
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc2=size={size}:rate={rate}"),
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency={frequency}:sample_rate=48000"),
                "-t",
                "2",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-ac",
                &channels.to_string(),
            ])
            .arg(&path)
            .output()
            .context("Create mixed export fixture")?;
        ensure!(
            output.status.success(),
            "Mixed fixture FFmpeg failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(path)
    }

    #[test]
    fn real_mixed_source_export_has_correct_duration_and_audio() -> Result<()> {
        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped real mixed export: set NOISETOGGLE_MEDIA_DIR to the verified tools");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        // Different resolution, frame rate, audio channel layout and length.
        let first = make_mixed_source(
            &ffmpeg,
            directory.path(),
            "mixed-a.mp4",
            "320x180",
            30,
            440,
            1,
        )?;
        let second = make_mixed_source(
            &ffmpeg,
            directory.path(),
            "mixed-b.mp4",
            "480x270",
            60,
            660,
            2,
        )?;
        let first_info = library::probe(&ffprobe, &first)?;
        let second_info = library::probe(&ffprobe, &second)?;
        ensure!(
            (first_info.fps - second_info.fps).abs() > 1.0,
            "fixtures must differ in frame rate"
        );

        let mut project = Project::new(first, first_info.duration_ms);
        project.segments[0].source_fps = first_info.fps;
        let mut second_segment = Segment::full(second, second_info.duration_ms);
        second_segment.source_fps = second_info.fps;
        project.append_existing_segment(second_segment)?;
        let destination = directory.path().join("mixed-out.mp4");
        let settings = ExportSettings {
            destination: destination.clone(),
            preset: ExportPreset::Custom,
            codec: Codec::H264,
            quality: Quality::High,
            encoder: Some(software_encoder_for(&ffmpeg)),
            container: OutputContainer::Mp4,
            width: Some(640),
            height: Some(360),
            fps: Some(30.0),
            audio_bitrate_kbps: 192,
            hdr: HdrMode::ToneMapSdr,
            allow_upscale: false,
            allow_frame_duplication: false,
            cut_mode: CutMode::Reencode,
            require_output_file: true,
            ..ExportSettings::default()
        };
        let outcome = export(
            &project,
            &settings,
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;
        let exported = library::probe(&ffprobe, &outcome.output_path)?;
        assert_eq!(exported.width, 640);
        assert_eq!(exported.height, 360);
        assert!(
            (exported.duration_ms as i64 - 4_000).abs() <= 120,
            "mixed export duration {} ms",
            exported.duration_ms
        );
        assert!(
            !exported.audio_tracks.is_empty(),
            "mixed export lost its audio"
        );
        Ok(())
    }

    /// End-to-end check through the real FFmpeg export path: an external beep
    /// clip lands at 1.5 s, the export duration equals the video duration, and
    /// a removed embedded microphone is absent from the PCM output.
    #[test]
    #[ignore = "set NOISETOGGLE_MEDIA_DIR to the pinned tools; runs a real export"]
    fn real_export_external_audio_beep_and_removed_mic() -> Result<()> {
        use crate::library::{initial_audio_track_settings_from_sources, probe};

        let Some((ffmpeg, ffprobe)) = media_tools() else {
            eprintln!("Skipped external audio export: set NOISETOGGLE_MEDIA_DIR");
            return Ok(());
        };
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("source.mp4");
        let status = media_command(&ffmpeg)
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=30",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=3000:sample_rate=48000",
                "-t",
                "2",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "30",
                "-c:a",
                "aac",
                "-b:a",
                "192k",
            ])
            .arg(&source)
            .status()?;
        ensure!(status.success(), "create source fixture");

        let beep = directory.path().join("beep.wav");
        let status = media_command(&ffmpeg)
            .args([
                "-hide_banner",
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000:duration=0.3",
                "-t",
                "0.3",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(&beep)
            .status()?;
        ensure!(status.success(), "create beep fixture");

        let info = probe(&ffprobe, &source)?;
        let mut project = Project::new(source.clone(), info.duration_ms);
        project.segments[0].audio_tracks =
            initial_audio_track_settings_from_sources(&info.audio_tracks);
        for track in &mut project.segments[0].audio_tracks {
            track.removed = true;
        }
        project.add_audio_clip(beep, None, 300, 1_500, None)?;

        let settings = ExportSettings {
            destination: directory.path().join("out.mp4"),
            preset: ExportPreset::Custom,
            codec: Codec::H264,
            quality: Quality::High,
            encoder: Some(software_encoder_for(&ffmpeg)),
            width: Some(320),
            height: Some(180),
            fps: Some(30.0),
            cut_mode: CutMode::Reencode,
            ..ExportSettings::default()
        };
        let outcome = export(
            &project,
            &settings,
            &ffmpeg,
            &ffprobe,
            &CancellationToken::default(),
            |_| {},
        )?;
        let exported = probe(&ffprobe, &outcome.output_path)?;
        assert!(
            (exported.duration_ms as i64 - info.duration_ms as i64).abs() <= 120,
            "export duration {} ms vs video {} ms",
            exported.duration_ms,
            info.duration_ms
        );

        let audio = media_command(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&outcome.output_path)
            .args(["-vn", "-ac", "2", "-ar", "48000", "-f", "f32le", "-"])
            .output()?;
        ensure!(
            audio.status.success(),
            "decode exported audio: {}",
            String::from_utf8_lossy(&audio.stderr)
        );
        let samples = f32le_mono(&audio.stdout, 2);
        let onset = samples
            .iter()
            .position(|sample| sample.abs() > 0.05)
            .map(|index| index as f64 / 48_000.0)
            .unwrap_or(f64::INFINITY);
        assert!(
            (onset - 1.5).abs() < 0.1,
            "beep onset {onset:.3}s, expected 1.5s"
        );
        // Removed mic: the span before the beep is silent.
        let start = (0.2 * 48_000.0) as usize;
        let end = ((1.4 * 48_000.0) as usize).min(samples.len());
        let silence_db = audio2_rms_db(&samples[start..end]);
        assert!(silence_db < -40.0, "removed mic leaked: {silence_db:.1} dB");
        Ok(())
    }
}
