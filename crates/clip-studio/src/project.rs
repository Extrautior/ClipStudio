//! Non-destructive editing project for NoiseToggle Clip Studio.
//!
//! This module owns edit decisions only. It performs no file probing, decoding,
//! rendering, or FFmpeg process management, so it remains safe to use from the
//! editor, playback layer, and export planner.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::companion_audio::{COMPANION_TRACK_ID_BASE, CompanionAudio, CompanionOrigin};

pub const MILLISECONDS_PER_SECOND: u64 = 1_000;
pub const DEFAULT_SPEED: f64 = 1.0;
/// Clip playback multipliers offered as one-click presets. These are exact
/// literals so a preset round-trips through the UI and stays `==`-comparable
/// for join validation.
pub const SPEED_PRESETS: [f64; 8] = [0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 4.0];
pub const MIN_CLIP_SPEED: f64 = SPEED_PRESETS[0];
pub const MAX_CLIP_SPEED: f64 = SPEED_PRESETS[SPEED_PRESETS.len() - 1];
pub const DEFAULT_MASTER_GAIN: f64 = 1.0;
pub const DEFAULT_FONT_SIZE: u32 = 32;
pub const DEFAULT_HISTORY_LIMIT: usize = 200;

fn default_font_family() -> String {
    "Segoe UI".to_owned()
}

fn default_font_size() -> u32 {
    DEFAULT_FONT_SIZE
}

fn default_alpha() -> [u8; 4] {
    [255, 255, 255, 255]
}

fn checked_round(value: f64) -> u64 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    if value >= u64::MAX as f64 {
        return u64::MAX;
    }
    value.round() as u64
}

/// Display name for a new audio clip, derived from its file name.
fn audio_clip_name(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "Audio".to_owned())
}

fn effective_speed(speed: f64) -> f64 {
    if speed.is_finite() && speed > 0.0 {
        speed
    } else {
        DEFAULT_SPEED
    }
}

/// Whether `speed` matches a [`SPEED_PRESETS`] literal closely enough to be
/// treated as that preset.
pub fn speed_is_preset(speed: f64) -> bool {
    speed.is_finite()
        && SPEED_PRESETS
            .iter()
            .any(|preset| (speed - preset).abs() <= 1e-6)
}

/// Canonicalizes a clip speed before it is stored.
///
/// A value within rounding noise of a preset becomes that exact literal so
/// join validation can compare speeds with `==`. Otherwise the value snaps to
/// the nearest 0.05 step and is clamped to the `0.25..=4.0` UI range.
/// Non-finite and non-positive input is returned unchanged so `Segment::validate`
/// can reject it instead of silently turning it into 1x.
pub fn normalize_speed(speed: f64) -> f64 {
    if !speed.is_finite() || speed <= 0.0 {
        return speed;
    }
    if let Some(preset) = SPEED_PRESETS
        .iter()
        .copied()
        .find(|preset| (speed - preset).abs() <= 1e-6)
    {
        return preset;
    }
    ((speed * 20.0).round() / 20.0).clamp(MIN_CLIP_SPEED, MAX_CLIP_SPEED)
}

/// Short display form for a clip speed, e.g. `1x`, `0.25x`, `1.25x`.
pub fn format_speed(speed: f64) -> String {
    let speed = if speed.is_finite() && speed > 0.0 {
        speed
    } else {
        DEFAULT_SPEED
    };
    let mut text = format!("{speed:.2}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    format!("{text}x")
}

/// Maximum source-position difference between two abutting clips that is
/// treated as a rounding artefact (one millisecond of frame snapping). Larger
/// differences mean footage was trimmed away or the clips overlap.
pub const JOIN_CONTIGUITY_TOLERANCE_MS: u64 = 2;

/// Relative tolerance used when comparing an edited floating-point value such
/// as a transform offset or filter amount between two clips.
const JOIN_VALUE_TOLERANCE: f64 = 1e-6;

fn join_values_equivalent(left: f64, right: f64) -> bool {
    left == right
        || (left.is_nan() && right.is_nan())
        || (left - right).abs() <= JOIN_VALUE_TOLERANCE
}

/// Two clip speeds are equivalent when they round to the same stored value.
/// Older drafts could carry `1.0` on one section and `0.9999` on the next.
fn join_speeds_equivalent(left: f64, right: f64) -> bool {
    if left == right {
        return true;
    }
    if !left.is_finite() || !right.is_finite() || left <= 0.0 || right <= 0.0 {
        return false;
    }
    if (normalize_speed(left) - normalize_speed(right)).abs() <= JOIN_VALUE_TOLERANCE {
        return true;
    }
    let scale = left.abs().max(right.abs());
    (left - right).abs() <= 1e-3 * scale
}

fn join_paths_equivalent(left: &std::path::Path, right: &std::path::Path) -> bool {
    if left == right {
        return true;
    }
    let normalize = |path: &std::path::Path| {
        let text = path.to_string_lossy();
        let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
        text.replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    };
    if normalize(left) == normalize(right) {
        return true;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => normalize(&left) == normalize(&right),
        _ => false,
    }
}

fn join_transforms_equivalent(left: &Transform, right: &Transform) -> bool {
    join_values_equivalent(left.scale, right.scale)
        && join_values_equivalent(left.offset_x, right.offset_x)
        && join_values_equivalent(left.offset_y, right.offset_y)
        && join_values_equivalent(left.rotation_degrees, right.rotation_degrees)
        && join_values_equivalent(left.crop.left, right.crop.left)
        && join_values_equivalent(left.crop.top, right.crop.top)
        && join_values_equivalent(left.crop.right, right.crop.right)
        && join_values_equivalent(left.crop.bottom, right.crop.bottom)
        && left.fit == right.fit
}

fn join_filters_equivalent(left: &VideoFilters, right: &VideoFilters) -> bool {
    left.enabled == right.enabled
        && join_values_equivalent(left.brightness, right.brightness)
        && join_values_equivalent(left.contrast, right.contrast)
        && join_values_equivalent(left.saturation, right.saturation)
        && join_values_equivalent(left.gamma, right.gamma)
        && join_values_equivalent(left.sharpen, right.sharpen)
}

/// Compares two clips' audio tracks semantically: the same track IDs must carry
/// the same gain, pan, mute and enable state. Track order and the cosmetic
/// stream name are ignored, and missing settings already fall back to defaults.
fn join_audio_tracks_equivalent(left: &[AudioTrackSettings], right: &[AudioTrackSettings]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut left_tracks = left.iter().collect::<Vec<_>>();
    let mut right_tracks = right.iter().collect::<Vec<_>>();
    left_tracks.sort_by_key(|track| track.track_id);
    right_tracks.sort_by_key(|track| track.track_id);
    left_tracks
        .into_iter()
        .zip(right_tracks)
        .all(|(left, right)| {
            left.track_id == right.track_id
                && left.muted == right.muted
                && left.enabled == right.enabled
                && join_values_equivalent(left.gain, right.gain)
                && join_values_equivalent(left.pan, right.pan)
        })
}

fn join_audio_modes_equivalent(left: &Segment, right: &Segment) -> bool {
    left.audio_mode == right.audio_mode || left.resolved_audio_mode() == right.resolved_audio_mode()
}

/// Human-readable span used inside join refusal messages, which live in this
/// crate and cannot use the binary's `format_duration`.
fn describe_join_span(milliseconds: u64) -> String {
    if milliseconds < MILLISECONDS_PER_SECOND {
        format!("{milliseconds} ms")
    } else {
        format!(
            "{:.1} s",
            milliseconds as f64 / MILLISECONDS_PER_SECOND as f64
        )
    }
}

/// Moves every text overlay that begins at or after `cut_ms` later by `delta`,
/// and stretches one that straddles the cut so it stays over the same content.
/// Used when restored footage inserts timeline time before the following clips.
fn shift_text_after(overlays: &[TextOverlay], cut_ms: u64, delta: u64) -> Vec<TextOverlay> {
    overlays
        .iter()
        .map(|overlay| {
            let mut shifted = overlay.clone();
            if shifted.start_ms >= cut_ms {
                shifted.start_ms = shifted.start_ms.saturating_add(delta);
                shifted.end_ms = shifted.end_ms.saturating_add(delta);
            } else if shifted.end_ms > cut_ms {
                shifted.end_ms = shifted.end_ms.saturating_add(delta);
            }
            shifted
        })
        .collect()
}

fn shift_blur_after(regions: &[BlurRegion], cut_ms: u64, delta: u64) -> Vec<BlurRegion> {
    regions
        .iter()
        .map(|region| {
            let mut shifted = region.clone();
            if shifted.start_ms >= cut_ms {
                shifted.start_ms = shifted.start_ms.saturating_add(delta);
                shifted.end_ms = shifted.end_ms.saturating_add(delta);
            } else if shifted.end_ms > cut_ms {
                shifted.end_ms = shifted.end_ms.saturating_add(delta);
            }
            shifted
        })
        .collect()
}

/// Converts milliseconds to the nearest frame number at the supplied rate.
pub fn milliseconds_to_frames(milliseconds: u64, fps: f64) -> Result<u64> {
    ensure!(
        fps.is_finite() && fps > 0.0,
        "frame rate must be finite and positive"
    );
    Ok(checked_round(
        milliseconds as f64 * fps / MILLISECONDS_PER_SECOND as f64,
    ))
}

/// Converts a frame number to the nearest containing or boundary millisecond.
pub fn frames_to_milliseconds(frames: u64, fps: f64) -> Result<u64> {
    ensure!(
        fps.is_finite() && fps > 0.0,
        "frame rate must be finite and positive"
    );
    Ok(checked_round(
        frames as f64 * MILLISECONDS_PER_SECOND as f64 / fps,
    ))
}

/// Snaps a timestamp to the nearest output frame boundary.
pub fn snap_milliseconds_to_frame(milliseconds: u64, fps: f64) -> Result<u64> {
    let frame = milliseconds_to_frames(milliseconds, fps)?;
    frames_to_milliseconds(frame, fps)
}

/// One source file interval on the non-destructive timeline.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Segment {
    pub path: PathBuf,
    /// Empty timeline time before this section, in output milliseconds.
    ///
    /// Zero means the section abuts the previous one, so projects saved before
    /// gaps existed stay fully packed. Trimming a section's edge ordinarily
    /// leaves a gap here (or on the next section) so neighbouring sections keep
    /// their absolute timeline position instead of rippling.
    pub gap_before_ms: u64,
    /// Inclusive source timestamp in milliseconds.
    pub start_ms: u64,
    /// Exclusive source timestamp in milliseconds.
    pub end_ms: u64,
    /// Playback multiplier. A value of 2.0 makes the source take half as long.
    pub speed: f64,
    /// Full probed duration when available. Zero means the source length is unknown.
    pub source_duration_ms: u64,
    /// Source frame rate when known. Zero means unknown.
    pub source_fps: f64,
    pub transform: Transform,
    pub filters: VideoFilters,
    pub audio_tracks: Vec<AudioTrackSettings>,
    /// Explicit audio routing choice for this clip. `None` follows the import
    /// default: Combined when a combined stream was identified, otherwise
    /// Individual.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_mode: Option<AudioMode>,
    pub audio_fade_in_ms: u64,
    pub audio_fade_out_ms: u64,
    pub video_fade_in_ms: u64,
    pub video_fade_out_ms: u64,
}

impl Default for Segment {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            gap_before_ms: 0,
            start_ms: 0,
            end_ms: 0,
            speed: DEFAULT_SPEED,
            source_duration_ms: 0,
            source_fps: 0.0,
            transform: Transform::default(),
            filters: VideoFilters::default(),
            audio_tracks: Vec::new(),
            audio_mode: None,
            audio_fade_in_ms: 0,
            audio_fade_out_ms: 0,
            video_fade_in_ms: 0,
            video_fade_out_ms: 0,
        }
    }
}

impl Segment {
    /// Builds a segment covering the complete duration of one source recording.
    pub fn full(path: PathBuf, duration_ms: u64) -> Self {
        Self {
            path,
            start_ms: 0,
            end_ms: duration_ms,
            source_duration_ms: duration_ms,
            ..Self::default()
        }
    }

    /// Source interval length before playback-speed adjustment.
    pub fn source_duration_ms(&self) -> u64 {
        self.end_ms.saturating_sub(self.start_ms)
    }

    /// Playback multiplier after clamping to the supported range.
    pub fn effective_speed(&self) -> f64 {
        effective_speed(self.speed)
    }

    /// Combined mix stream among this clip's audio settings, when one exists.
    pub fn combined_audio_track_id(&self) -> Option<u32> {
        combined_audio_track_id(&self.audio_tracks)
    }

    /// Effective routing mode after applying the import default and fallback.
    pub fn resolved_audio_mode(&self) -> AudioMode {
        resolve_audio_mode(self.audio_mode, self.combined_audio_track_id())
    }

    /// The companion (separate-file) audio settings of this segment, when it
    /// has one. There is at most one per segment; `upsert_companion` enforces
    /// that.
    pub fn companion_track(&self) -> Option<&AudioTrackSettings> {
        self.audio_tracks.iter().find(|track| track.is_companion())
    }

    /// Mutable companion settings, for mix edits that must not disturb the
    /// embedded streams.
    pub fn companion_track_mut(&mut self) -> Option<&mut AudioTrackSettings> {
        self.audio_tracks
            .iter_mut()
            .find(|track| track.is_companion())
    }

    /// True when `track_id` addresses this segment's companion file.
    pub fn is_companion_track(&self, track_id: u32) -> bool {
        self.audio_tracks
            .iter()
            .any(|track| track.track_id == track_id && track.is_companion())
    }

    /// Companion metadata for `track_id`, when it is this segment's companion.
    pub fn companion_audio_for_track(&self, track_id: u32) -> Option<&CompanionAudio> {
        self.audio_tracks
            .iter()
            .find(|track| track.track_id == track_id)
            .and_then(|track| track.companion.as_ref())
    }

    /// Maps a segment source timestamp to the companion file's own timestamp.
    ///
    /// The recorder may start the companion file at a different instant than
    /// the video, so `companion_source = segment_source - offset_ms`. Returns
    /// `None` when the companion is missing, when the moment precedes its
    /// first sample (positive offset: the video leads), or when it lies past
    /// the companion's end. `None` means "no audio for this moment", which is
    /// exactly how preview and export must treat it.
    ///
    /// This is the contract consumed by the preview and export mixers: a
    /// companion source is decoded from `track.companion.path` (first audio
    /// stream) at this timestamp.
    pub fn companion_source_time_ms(&self, track_id: u32, segment_source_ms: u64) -> Option<u64> {
        let companion = self.companion_audio_for_track(track_id)?;
        let shifted = i64::try_from(segment_source_ms).ok()? - companion.offset_ms;
        if shifted < 0 {
            return None;
        }
        let shifted = shifted as u64;
        if companion.duration_ms > 0 && shifted >= companion.duration_ms {
            return None;
        }
        Some(shifted)
    }

    /// Makes a component-track edit effective; see
    /// [`switch_to_individual_for_stem_control`].
    pub fn switch_to_individual_for_stem_control(
        &mut self,
        track_id: u32,
        include_touched: bool,
    ) -> bool {
        switch_to_individual_for_stem_control(
            &mut self.audio_mode,
            &mut self.audio_tracks,
            track_id,
            include_touched,
        )
    }

    /// Interval length on the output timeline after playback-speed adjustment.
    pub fn timeline_duration_ms(&self) -> u64 {
        if self.end_ms <= self.start_ms {
            return 0;
        }
        checked_round(self.source_duration_ms() as f64 / effective_speed(self.speed))
    }

    fn local_timeline_to_source_ms(&self, local_ms: u64) -> u64 {
        let source_offset = checked_round(local_ms as f64 * effective_speed(self.speed));
        self.start_ms.saturating_add(source_offset).min(self.end_ms)
    }

    fn validate(&self, index: usize) -> Result<()> {
        ensure!(
            !self.path.as_os_str().is_empty(),
            "segment {index} has an empty source path"
        );
        ensure!(
            self.end_ms > self.start_ms,
            "segment {index} has an empty or reversed source interval"
        );
        ensure!(
            self.speed.is_finite() && self.speed > 0.0,
            "segment {index} speed must be finite and positive"
        );
        ensure!(
            self.source_fps == 0.0 || (self.source_fps.is_finite() && self.source_fps > 0.0),
            "segment {index} source frame rate must be zero or positive"
        );
        if self.source_duration_ms > 0 {
            ensure!(
                self.end_ms <= self.source_duration_ms,
                "segment {index} ends beyond its source duration"
            );
        }

        let output_duration = self.timeline_duration_ms();
        ensure!(
            self.audio_fade_in_ms.saturating_add(self.audio_fade_out_ms) <= output_duration,
            "segment {index} audio fades exceed its timeline duration"
        );
        ensure!(
            self.video_fade_in_ms.saturating_add(self.video_fade_out_ms) <= output_duration,
            "segment {index} video fades exceed its timeline duration"
        );

        self.transform
            .validate(&format!("segment {index} transform"))?;
        self.filters.validate(&format!("segment {index} filters"))?;

        let mut track_ids = HashSet::new();
        for track in &self.audio_tracks {
            track.validate(&format!("segment {index} audio track {}", track.track_id))?;
            ensure!(
                track_ids.insert(track.track_id),
                "segment {index} contains duplicate audio track {}",
                track.track_id
            );
        }
        Ok(())
    }
}

/// Audio controls for one source audio stream.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AudioTrackSettings {
    pub track_id: u32,
    pub name: String,
    /// Linear gain where 1.0 is unity. Exporters may limit the final mix.
    pub gain: f64,
    /// Stereo pan in the inclusive range -1.0 (left) through 1.0 (right).
    pub pan: f64,
    pub muted: bool,
    pub enabled: bool,
    /// Set when the user removed this source from the clip. A removed source is
    /// silent in preview and export and is drawn as removed on its lane. It is
    /// independent of `enabled` (selection/availability) and `muted`.
    #[serde(default)]
    pub removed: bool,
    /// Set when this track is not an embedded stream of the segment's video
    /// but a separate recording-owned file (for example an AMD Adrenalin
    /// microphone file). `track_id` is then >= `COMPANION_TRACK_ID_BASE`.
    /// Source time for this track = segment source time - `offset_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion: Option<crate::companion_audio::CompanionAudio>,
    /// Runtime observation, never serialized: the companion file named above
    /// was missing when the project was loaded. The track keeps its place and
    /// its mix so a restored file simply works again, but it is silent while
    /// missing and the UI marks it.
    #[serde(skip)]
    pub companion_unavailable: bool,
}

impl Default for AudioTrackSettings {
    fn default() -> Self {
        Self {
            track_id: 0,
            name: String::new(),
            gain: 1.0,
            pan: 0.0,
            muted: false,
            enabled: true,
            removed: false,
            companion: None,
            companion_unavailable: false,
        }
    }
}

impl AudioTrackSettings {
    /// True when this track plays a separate recording-owned file rather than
    /// an embedded stream of the segment's video.
    pub fn is_companion(&self) -> bool {
        self.companion.is_some()
    }

    fn validate(&self, context: &str) -> Result<()> {
        ensure!(
            self.gain.is_finite() && self.gain >= 0.0,
            "{context} gain must be finite and non-negative"
        );
        ensure!(
            self.pan.is_finite() && (-1.0..=1.0).contains(&self.pan),
            "{context} pan must be between -1.0 and 1.0"
        );
        if self.is_companion() {
            ensure!(
                self.track_id >= COMPANION_TRACK_ID_BASE,
                "{context} companion track id must be >= {COMPANION_TRACK_ID_BASE}"
            );
            ensure!(
                self.companion
                    .as_ref()
                    .is_some_and(|companion| !companion.path.as_os_str().is_empty()),
                "{context} companion has an empty path"
            );
        }
        Ok(())
    }
}

/// Where a removal/restore request applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioRemovalScope {
    /// Only the addressed segment.
    ThisClip,
    /// Every segment that shares the addressed segment's source path.
    WholeProject,
}

/// Ensures `segment` carries exactly one companion track matching `companion`.
///
/// The track is kept last among the segment's sources (so it reads like any
/// other embedded-audio row), its user mix settings are preserved, and any
/// duplicate companion tracks are dropped. Returns true when a track was
/// added, replaced or had its stored identity refreshed, so callers know to
/// autosave. Re-running it with unchanged metadata is a no-op, which is what
/// makes reopening a draft idempotent.
pub fn upsert_companion(segment: &mut Segment, mut companion: CompanionAudio) -> bool {
    let mut changed = false;
    // A user's manual choice for the same file stays manual even when automatic
    // detection refreshes its identity.
    if companion.origin != CompanionOrigin::Manual
        && segment.companion_track().is_some_and(|track| {
            track.companion.as_ref().is_some_and(|existing| {
                existing.path == companion.path && existing.origin == CompanionOrigin::Manual
            })
        })
    {
        companion.origin = CompanionOrigin::Manual;
    }
    // Keep the track that already points at this file; otherwise reuse whatever
    // companion the segment had (a replaced file / manual choice).
    let keep = segment
        .audio_tracks
        .iter()
        .position(|track| {
            track
                .companion
                .as_ref()
                .is_some_and(|existing| existing.path == companion.path)
        })
        .or_else(|| {
            segment
                .audio_tracks
                .iter()
                .position(AudioTrackSettings::is_companion)
        });
    let mut existing = keep.map(|index| segment.audio_tracks.remove(index));
    // Deduplicate: a draft (or a buggy import) may already hold two companion
    // tracks. Exactly one may survive.
    let before_len = segment.audio_tracks.len();
    segment.audio_tracks.retain(|track| !track.is_companion());
    changed |= segment.audio_tracks.len() != before_len;

    let mut track = existing.take().unwrap_or_else(|| AudioTrackSettings {
        track_id: COMPANION_TRACK_ID_BASE,
        name: companion.kind.label().to_owned(),
        ..AudioTrackSettings::default()
    });
    if track.track_id < COMPANION_TRACK_ID_BASE {
        track.track_id = COMPANION_TRACK_ID_BASE;
        changed = true;
    }
    if track.name.trim().is_empty() {
        track.name = companion.kind.label().to_owned();
        changed = true;
    }
    if track.companion.as_ref() != Some(&companion) {
        track.companion = Some(companion);
        changed = true;
    }
    track.companion_unavailable = false;
    segment.audio_tracks.push(track);
    changed
}

/// Applies a recording's known companion to a segment unless the user chose a
/// different file manually. This never removes an association: a draft keeps
/// its companion when the recording reports none.
pub fn reconcile_companion(segment: &mut Segment, companion: CompanionAudio) -> bool {
    if let Some(existing) = segment.companion_track()
        && let Some(current) = &existing.companion
        && current.path != companion.path
        && current.origin == CompanionOrigin::Manual
    {
        return false;
    }
    upsert_companion(segment, companion)
}

/// Applies a recording's known companion to every segment that uses
/// `source_path` (the primary recording plus every trimmed/split copy of it).
///
/// Keeps a user's manual choice. Returns true when a segment changed, so the
/// caller can persist the healed draft.
pub fn reconcile_recording_companion(
    project: &mut Project,
    source_path: &Path,
    companion: Option<CompanionAudio>,
) -> bool {
    let Some(companion) = companion else {
        return false;
    };
    let mut changed = false;
    for segment in project
        .segments
        .iter_mut()
        .filter(|segment| segment.path == source_path)
    {
        changed |= reconcile_companion(segment, companion.clone());
    }
    changed
}

/// Removes every companion track from `segment` (manual "Remove microphone
/// file"). Returns true when one was present.
pub fn remove_companion(segment: &mut Segment) -> bool {
    let before = segment.audio_tracks.len();
    segment.audio_tracks.retain(|track| !track.is_companion());
    before != segment.audio_tracks.len()
}

/// Re-reads the on-disk identity of every companion file in `project`.
///
/// The association is kept when a file is missing: the track is marked
/// unavailable (and silenced by the mixer + marked in the UI) so restoring the
/// file needs no re-association. A replaced file only updates its cache
/// identity. Returns true when a stored size/mtime changed, which is what
/// invalidates waveform/derived keys; availability itself is runtime-only and
/// never dirty.
pub fn refresh_companions(project: &mut Project) -> bool {
    let mut changed = false;
    for segment in &mut project.segments {
        for track in &mut segment.audio_tracks {
            let Some(companion) = track.companion.as_mut() else {
                continue;
            };
            match std::fs::metadata(&companion.path) {
                Ok(meta) if meta.is_file() => {
                    let size = meta.len();
                    let modified_ns = meta
                        .modified()
                        .ok()
                        .and_then(|stamp| stamp.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|delta| i64::try_from(delta.as_nanos()).unwrap_or(i64::MAX))
                        .unwrap_or(0);
                    if companion.file_size != size {
                        companion.file_size = size;
                        changed = true;
                    }
                    if companion.modified_ns != modified_ns {
                        companion.modified_ns = modified_ns;
                        changed = true;
                    }
                    track.companion_unavailable = false;
                }
                _ => track.companion_unavailable = true,
            }
        }
    }
    changed
}

/// Which end of an [`AudioClip`] a trim moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioClipEdge {
    Start,
    End,
}

/// Origin of an [`AudioClip`] created by unlinking a segment's embedded audio.
///
/// Relink is only offered while the origin segment still exists, still carries
/// the track, and the clip is still exactly aligned with it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AudioClipOrigin {
    pub segment_path: PathBuf,
    pub track_id: u32,
}

/// One independent audio clip on the output timeline.
///
/// Clips are not part of the video timeline: they never change
/// [`Project::duration_ms`]. Audio past the video end is simply not exported.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AudioClip {
    /// Unique, monotonically allocated clip identifier.
    pub id: u64,
    pub lane_id: u32,
    pub path: PathBuf,
    /// `None` selects the first audio stream of `path`.
    pub stream_index: Option<u32>,
    /// Absolute output-timeline position of the first audible millisecond.
    pub timeline_start_ms: u64,
    pub source_start_ms: u64,
    pub source_end_ms: u64,
    /// Full probed source duration when known. Zero means unknown.
    pub source_duration_ms: u64,
    pub speed: f64,
    pub gain: f64,
    pub muted: bool,
    pub fade_in_ms: u64,
    pub fade_out_ms: u64,
    pub name: String,
    /// Set only for clips created by `Project::unlink_audio`.
    pub origin: Option<AudioClipOrigin>,
}

impl Default for AudioClip {
    fn default() -> Self {
        Self {
            id: 0,
            lane_id: 0,
            path: PathBuf::new(),
            stream_index: None,
            timeline_start_ms: 0,
            source_start_ms: 0,
            source_end_ms: 0,
            source_duration_ms: 0,
            speed: DEFAULT_SPEED,
            gain: 1.0,
            muted: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            name: String::new(),
            origin: None,
        }
    }
}

impl AudioClip {
    pub fn effective_speed(&self) -> f64 {
        effective_speed(self.speed)
    }

    /// Source interval length before speed adjustment.
    pub fn source_span_ms(&self) -> u64 {
        self.source_end_ms.saturating_sub(self.source_start_ms)
    }

    /// Length on the output timeline after speed adjustment.
    pub fn timeline_duration_ms(&self) -> u64 {
        checked_round(self.source_span_ms() as f64 / self.effective_speed())
    }

    /// Exclusive output-timeline end position.
    pub fn timeline_end_ms(&self) -> u64 {
        self.timeline_start_ms
            .saturating_add(self.timeline_duration_ms())
    }

    /// Largest source timestamp the end edge may be restored to.
    pub fn full_source_end_ms(&self) -> u64 {
        if self.source_duration_ms > 0 {
            self.source_duration_ms
        } else {
            self.source_end_ms
        }
    }

    pub fn validate(&self, context: &str) -> Result<()> {
        ensure!(
            !self.path.as_os_str().is_empty(),
            "{context} has an empty source path"
        );
        ensure!(
            self.source_end_ms > self.source_start_ms,
            "{context} has an empty or reversed source interval"
        );
        ensure!(
            self.speed.is_finite() && self.speed > 0.0,
            "{context} speed must be finite and positive"
        );
        ensure!(
            self.gain.is_finite() && self.gain >= 0.0,
            "{context} gain must be finite and non-negative"
        );
        if self.source_duration_ms > 0 {
            ensure!(
                self.source_end_ms <= self.source_duration_ms,
                "{context} ends beyond its source duration"
            );
        }
        ensure!(
            self.fade_in_ms.saturating_add(self.fade_out_ms) <= self.timeline_duration_ms(),
            "{context} fades exceed its timeline duration"
        );
        Ok(())
    }
}

/// A mixer lane that independent [`AudioClip`]s are placed on.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AudioLane {
    pub id: u32,
    pub name: String,
    pub gain: f64,
    pub muted: bool,
    pub solo: bool,
}

impl Default for AudioLane {
    fn default() -> Self {
        Self {
            id: 0,
            name: String::new(),
            gain: 1.0,
            muted: false,
            solo: false,
        }
    }
}

impl AudioLane {
    fn validate(&self, context: &str) -> Result<()> {
        ensure!(
            self.gain.is_finite() && self.gain >= 0.0,
            "{context} gain must be finite and non-negative"
        );
        Ok(())
    }
}

/// Solo context for [`effective_segment_sources`].
///
/// Preview can transiently solo one segment track; exported mixes use the
/// default (no segment solo). Lane solo is persisted in [`AudioLane::solo`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SegmentSolo {
    /// True when the preview's transient solo applies to this segment.
    pub segment_track: Option<u32>,
    /// True when at least one audio lane is soloed.
    pub any_lane_soloed: bool,
}

impl SegmentSolo {
    fn any(&self) -> bool {
        self.segment_track.is_some() || self.any_lane_soloed
    }
}

/// One audible source of a segment, after applying routing, removal, mute,
/// solo and gain.
///
/// Companion sources (separate recording-owned files, `track_id >=
/// COMPANION_TRACK_ID_BASE`) are reported with their own `track_id` in BOTH
/// routing modes, because they are not part of the embedded combined stream.
/// A caller decodes such a source from
/// `segment.companion_audio_for_track(source.track_id).path` (first audio
/// stream) and converts segment source time with
/// [`Segment::companion_source_time_ms`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EffectiveAudioSource {
    pub track_id: u32,
    pub gain: f64,
    pub pan: f64,
}

/// Computes the sources of `segment` that must actually sound.
///
/// This is the single shared definition used by preview and export so they
/// cannot disagree. It applies the segment's resolved routing mode, `removed`
/// and `muted`/`enabled`, then solo:
///
/// - Individual mode mixes the separate stems and ignores the combined stream.
/// - Combined mode uses only the combined stream, plus every companion file
///   (which is not inside that stream and must therefore sound in both modes).
/// - When anything is soloed, only soloed sources sound. A segment track solo
///   wins for this segment; a lane solo silences segments that have no soloed
///   track.
///
/// Gains are returned as stored; the caller applies master gain and returns an
/// empty vector when the result must be silent.
pub fn effective_segment_sources(
    segment: &Segment,
    solo: SegmentSolo,
) -> Vec<EffectiveAudioSource> {
    let combined = segment.combined_audio_track_id();
    let mode = segment.resolved_audio_mode();
    let any_solo = solo.any();

    let included = |track: &AudioTrackSettings| -> bool {
        if track.removed || track.muted || !track.enabled {
            return false;
        }
        // A missing companion file keeps its place but cannot be decoded.
        if track.is_companion() && track.companion_unavailable {
            return false;
        }
        if let Some(soloed) = solo.segment_track {
            return track.track_id == soloed;
        }
        if any_solo {
            // A lane is soloed (or a different segment track is): this segment
            // has no soloed source and stays silent.
            return false;
        }
        true
    };

    let mut sources = Vec::new();
    match mode {
        AudioMode::Combined => {
            if let Some(track) = combined
                .and_then(|combined_id| {
                    segment
                        .audio_tracks
                        .iter()
                        .find(|track| track.track_id == combined_id)
                })
                .filter(|track| included(track))
            {
                sources.push(EffectiveAudioSource {
                    track_id: track.track_id,
                    gain: track.gain,
                    pan: track.pan,
                });
            }
            // Companion files are separate sources, not part of the embedded
            // combined stream, so they join Combined routing as well.
            for track in segment
                .audio_tracks
                .iter()
                .filter(|track| track.is_companion())
            {
                if included(track) {
                    sources.push(EffectiveAudioSource {
                        track_id: track.track_id,
                        gain: track.gain,
                        pan: track.pan,
                    });
                }
            }
        }
        AudioMode::Individual => {
            for track in &segment.audio_tracks {
                if Some(track.track_id) == combined {
                    continue;
                }
                if included(track) {
                    sources.push(EffectiveAudioSource {
                        track_id: track.track_id,
                        gain: track.gain,
                        pan: track.pan,
                    });
                }
            }
        }
    }
    sources
}

/// Effective linear gain of an independent clip after lane mute/solo and gain.
///
/// Returns `None` when the clip must be silent. `segment_solo_active` is true
/// when any segment track is transiently soloed in preview; a soloed lane still
/// sounds beside it, exactly like a DAW with two soloed tracks.
pub fn effective_clip_gain_with_solo(
    clip: &AudioClip,
    lanes: &[AudioLane],
    segment_solo_active: bool,
) -> Option<f64> {
    if clip.muted {
        return None;
    }
    let lane = lanes.iter().find(|lane| lane.id == clip.lane_id);
    let any_lane_soloed = lanes.iter().any(|lane| lane.solo);
    match lane {
        Some(lane) => {
            if lane.muted {
                return None;
            }
            let any_solo = any_lane_soloed || segment_solo_active;
            if any_solo && !lane.solo {
                return None;
            }
            Some(clip.gain * lane.gain)
        }
        None => {
            // A clip without its lane is not part of any mix.
            None
        }
    }
}

/// Convenience wrapper for callers that never transiently solo a segment
/// track (export, or preview while a lane is being auditioned).
pub fn effective_clip_gain(clip: &AudioClip, lanes: &[AudioLane]) -> Option<f64> {
    effective_clip_gain_with_solo(clip, lanes, false)
}

/// How a clip routes its source audio streams for preview and export.
///
/// A capture can carry one stream that already contains every source (for
/// example Medal's "All Audio") beside the separate stems. Those two layouts
/// must never be mixed together, because the combined stream already contains
/// the stems and summing both doubles every contribution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioMode {
    /// Play the recording's own combined mix stream and ignore the separate stems.
    Combined,
    /// Mix only the separate source streams; the combined stream is never used.
    Individual,
}

/// Labels used by capture tools for a stream that already contains every source.
pub fn is_combined_audio_label(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "master" | "master mix" | "full mix" | "combined audio" | "all audio"
    )
}

/// Identifies the combined mix among audio settings.
///
/// A unique combined label counts only when the recording also names at least
/// one separate source; a lone labelled stream is just that stream, not a mix
/// with stems to compare against.
pub fn combined_audio_track_id(tracks: &[AudioTrackSettings]) -> Option<u32> {
    // A companion file is a separate source, not an embedded stream: it never
    // participates in combined-mix detection and never turns a lone labelled
    // stream into a "combined mix with stems".
    let embedded = || tracks.iter().filter(|track| !track.is_companion());
    let mut complete = embedded().filter(|track| is_combined_audio_label(&track.name));
    let master = complete.next()?;
    if complete.next().is_some() {
        return None;
    }
    let has_other_source =
        embedded().any(|track| track.track_id != master.track_id && !track.name.trim().is_empty());
    has_other_source.then_some(master.track_id)
}

/// Switches a clip to Individual routing so a component-track edit is heard.
///
/// Import defaults play a multi-stream recording's combined mix stream alone and
/// leave the separate stems disabled. Muting, soloing, or adjusting a stem in
/// that state would be inaudible, so every UI that edits a component track calls
/// this first. `include_touched` says whether the stem being edited is
/// re-included: gain, mute, pan and solo pass `true`, while an "In mix" checkbox
/// passes its new value so an explicit removal is kept.
///
/// Edits on the combined stream itself never switch modes. Returns `true` when
/// the saved mode or an enabled flag changed.
pub fn switch_to_individual_for_stem_control(
    audio_mode: &mut Option<AudioMode>,
    tracks: &mut [AudioTrackSettings],
    track_id: u32,
    include_touched: bool,
) -> bool {
    let combined = combined_audio_track_id(tracks);
    if combined == Some(track_id) {
        return false;
    }
    // Companion files sound in both routing modes, so editing one never has to
    // switch the clip to Individual. Only its own enabled flag changes here.
    if tracks
        .iter()
        .any(|track| track.track_id == track_id && track.is_companion())
    {
        let mut changed = false;
        if let Some(track) = tracks.iter_mut().find(|track| track.track_id == track_id)
            && include_touched
            && !track.enabled
        {
            track.enabled = true;
            changed = true;
        }
        return changed;
    }
    let mode = resolve_audio_mode(*audio_mode, combined);
    let switched = mode == AudioMode::Combined && combined.is_some();
    let mut changed = switched;
    if switched {
        *audio_mode = Some(AudioMode::Individual);
    }
    if resolve_audio_mode(*audio_mode, combined) != AudioMode::Individual {
        return changed;
    }
    for track in tracks {
        if Some(track.track_id) == combined || track.muted {
            continue;
        }
        let targeted = track.track_id == track_id;
        // On the switch every unmuted stem joins the new mix; afterwards only
        // the stem the user is touching can re-enter it (for example unmuting).
        let enable = if switched {
            include_touched || !targeted
        } else {
            include_touched && targeted
        };
        if enable && !track.enabled {
            track.enabled = true;
            changed = true;
        }
    }
    changed
}

/// Resolves the effective routing mode for a clip.
///
/// Combined is only possible when a combined stream was identified, so an
/// ordinary single-mix recording always behaves as Individual. An explicit
/// Individual choice always wins even when a combined stream exists.
pub fn resolve_audio_mode(explicit: Option<AudioMode>, combined: Option<u32>) -> AudioMode {
    match combined {
        Some(_) => explicit.unwrap_or(AudioMode::Combined),
        None => AudioMode::Individual,
    }
}

/// Normalized source crop. Values are fractions of the source frame.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CropRect {
    pub left: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
}

impl Default for CropRect {
    fn default() -> Self {
        Self {
            left: 0.0,
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
        }
    }
}

impl CropRect {
    pub fn validate(&self, context: &str) -> Result<()> {
        ensure!(
            [self.left, self.top, self.right, self.bottom]
                .iter()
                .all(|value| value.is_finite() && *value >= 0.0),
            "{context} crop fractions must be finite and non-negative"
        );
        ensure!(
            self.left + self.right < 1.0 && self.top + self.bottom < 1.0,
            "{context} crop leaves no visible source area"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FitMode {
    /// Preserve aspect ratio and letterbox as necessary.
    #[default]
    Fit,
    /// Preserve aspect ratio and crop as necessary.
    Fill,
    /// Stretch to the output dimensions.
    Stretch,
}

/// Geometry decisions for one source segment.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Transform {
    pub scale: f64,
    /// Offset as a fraction of the output dimensions, centered at zero.
    pub offset_x: f64,
    pub offset_y: f64,
    pub rotation_degrees: f64,
    pub crop: CropRect,
    pub fit: FitMode,
}

impl Default for Transform {
    fn default() -> Self {
        Self {
            scale: 1.0,
            offset_x: 0.0,
            offset_y: 0.0,
            rotation_degrees: 0.0,
            crop: CropRect::default(),
            fit: FitMode::Fit,
        }
    }
}

impl Transform {
    pub fn validate(&self, context: &str) -> Result<()> {
        ensure!(
            self.scale.is_finite() && self.scale > 0.0,
            "{context} scale must be finite and positive"
        );
        ensure!(
            self.offset_x.is_finite()
                && self.offset_y.is_finite()
                && self.rotation_degrees.is_finite(),
            "{context} offset and rotation must be finite"
        );
        self.crop.validate(context)
    }
}

/// Simple color and image filters shared by the editor and export planner.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct VideoFilters {
    pub enabled: bool,
    /// Additive brightness, with 0.0 as neutral.
    pub brightness: f64,
    /// Multiplicative contrast, with 1.0 as neutral.
    pub contrast: f64,
    /// Multiplicative saturation, with 1.0 as neutral.
    pub saturation: f64,
    /// Multiplicative gamma, with 1.0 as neutral.
    pub gamma: f64,
    /// Unsharp amount, with 0.0 as neutral.
    pub sharpen: f64,
}

impl Default for VideoFilters {
    fn default() -> Self {
        Self {
            enabled: true,
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            gamma: 1.0,
            sharpen: 0.0,
        }
    }
}

impl VideoFilters {
    pub fn validate(&self, context: &str) -> Result<()> {
        ensure!(
            [
                self.brightness,
                self.contrast,
                self.saturation,
                self.gamma,
                self.sharpen,
            ]
            .iter()
            .all(|value| value.is_finite()),
            "{context} values must be finite"
        );
        ensure!(
            self.contrast >= 0.0,
            "{context} contrast cannot be negative"
        );
        ensure!(
            self.saturation >= 0.0,
            "{context} saturation cannot be negative"
        );
        ensure!(self.gamma > 0.0, "{context} gamma must be positive");
        ensure!(self.sharpen >= 0.0, "{context} sharpen cannot be negative");
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TextAlignment {
    #[default]
    Left,
    Center,
    Right,
}

/// A timed text layer positioned in normalized output coordinates.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TextOverlay {
    pub id: u64,
    pub text: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub font_family: String,
    pub font_size: u32,
    pub bold: bool,
    pub italic: bool,
    /// Straight-alpha RGBA.
    pub color: [u8; 4],
    /// Normalized horizontal anchor.
    pub x: f64,
    /// Normalized vertical anchor.
    pub y: f64,
    pub alignment: TextAlignment,
    pub outline_width: f64,
    pub outline_color: [u8; 4],
    /// Normalized shadow offset in output-width and output-height fractions.
    pub shadow_offset: [f64; 2],
    pub shadow_color: [u8; 4],
    pub background_color: [u8; 4],
    pub opacity: f64,
}

impl Default for TextOverlay {
    fn default() -> Self {
        Self {
            id: 0,
            text: String::new(),
            start_ms: 0,
            end_ms: 0,
            font_family: default_font_family(),
            font_size: default_font_size(),
            bold: false,
            italic: false,
            color: default_alpha(),
            x: 0.5,
            y: 0.85,
            alignment: TextAlignment::Center,
            outline_width: 0.0,
            outline_color: [0, 0, 0, 255],
            shadow_offset: [0.0, 0.0],
            shadow_color: [0, 0, 0, 0],
            background_color: [0, 0, 0, 0],
            opacity: 1.0,
        }
    }
}

impl TextOverlay {
    pub fn new(text: impl Into<String>, start_ms: u64, end_ms: u64) -> Self {
        Self {
            text: text.into(),
            start_ms,
            end_ms,
            ..Self::default()
        }
    }

    pub fn is_active_at(&self, timeline_ms: u64) -> bool {
        timeline_ms >= self.start_ms && timeline_ms < self.end_ms
    }

    fn validate(&self) -> Result<()> {
        ensure!(self.id > 0, "text overlay IDs must be positive");
        ensure!(
            self.end_ms > self.start_ms,
            "text overlay {} has an empty or reversed time range",
            self.id
        );
        ensure!(
            !self.font_family.trim().is_empty() && self.font_size > 0,
            "text overlay {} needs a font family and positive font size",
            self.id
        );
        ensure!(
            self.x.is_finite()
                && self.y.is_finite()
                && self.x >= 0.0
                && self.x <= 1.0
                && self.y >= 0.0
                && self.y <= 1.0,
            "text overlay {} position must be normalized",
            self.id
        );
        ensure!(
            self.outline_width.is_finite() && self.outline_width >= 0.0,
            "text overlay {} outline width must be finite and non-negative",
            self.id
        );
        ensure!(
            self.shadow_offset.iter().all(|value| value.is_finite()),
            "text overlay {} shadow offset must be finite",
            self.id
        );
        ensure!(
            self.opacity.is_finite() && (0.0..=1.0).contains(&self.opacity),
            "text overlay {} opacity must be between 0.0 and 1.0",
            self.id
        );
        Ok(())
    }
}

/// A normalized blur area active on a subset of the output timeline.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BlurRegion {
    pub id: u64,
    pub start_ms: u64,
    pub end_ms: u64,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    /// Blur strength in output pixels.
    pub strength: f64,
}

impl Default for BlurRegion {
    fn default() -> Self {
        Self {
            id: 0,
            start_ms: 0,
            end_ms: 0,
            x: 0.0,
            y: 0.0,
            width: 0.25,
            height: 0.25,
            strength: 16.0,
        }
    }
}

impl BlurRegion {
    pub fn is_active_at(&self, timeline_ms: u64) -> bool {
        timeline_ms >= self.start_ms && timeline_ms < self.end_ms
    }

    fn validate(&self) -> Result<()> {
        ensure!(self.id > 0, "blur region IDs must be positive");
        ensure!(
            self.end_ms > self.start_ms,
            "blur region {} has an empty or reversed time range",
            self.id
        );
        ensure!(
            [self.x, self.y, self.width, self.height]
                .iter()
                .all(|value| value.is_finite()),
            "blur region {} geometry must be finite",
            self.id
        );
        ensure!(
            self.x >= 0.0
                && self.y >= 0.0
                && self.width > 0.0
                && self.height > 0.0
                && self.x + self.width <= 1.0
                && self.y + self.height <= 1.0,
            "blur region {} must remain inside normalized output bounds",
            self.id
        );
        ensure!(
            self.strength.is_finite() && self.strength > 0.0,
            "blur region {} strength must be finite and positive",
            self.id
        );
        Ok(())
    }
}

/// Footage trimmed away between two clips that a restore-and-join would bring
/// back, measured both in source and in output (timeline) milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemovedJoinFootage {
    pub source_ms: u64,
    pub timeline_ms: u64,
}

/// Complete serializable editing draft.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Project {
    pub segments: Vec<Segment>,
    pub overlays: Vec<TextOverlay>,
    /// Linear master gain where 1.0 is unity.
    pub master_gain: f64,
    pub master_muted: bool,
    pub blur_regions: Vec<BlurRegion>,
    /// Independent audio clips mixed on top of the video audio.
    #[serde(default)]
    pub audio_clips: Vec<AudioClip>,
    /// Mixer lanes for [`Self::audio_clips`]. Lanes exist only while they hold
    /// clips.
    #[serde(default)]
    pub audio_lanes: Vec<AudioLane>,
    #[serde(skip)]
    history: ProjectHistory,
}

impl Default for Project {
    fn default() -> Self {
        Self {
            segments: Vec::new(),
            overlays: Vec::new(),
            master_gain: DEFAULT_MASTER_GAIN,
            master_muted: false,
            blur_regions: Vec::new(),
            audio_clips: Vec::new(),
            audio_lanes: Vec::new(),
            history: ProjectHistory::default(),
        }
    }
}

impl PartialEq for Project {
    fn eq(&self, other: &Self) -> bool {
        self.segments == other.segments
            && self.overlays == other.overlays
            && self.master_gain == other.master_gain
            && self.master_muted == other.master_muted
            && self.blur_regions == other.blur_regions
            && self.audio_clips == other.audio_clips
            && self.audio_lanes == other.audio_lanes
    }
}

impl Project {
    /// Creates a one-segment project covering the complete source recording.
    pub fn new(path: PathBuf, duration_ms: u64) -> Self {
        Self {
            segments: vec![Segment::full(path, duration_ms)],
            ..Self::default()
        }
    }

    /// Output timeline duration after playback-speed adjustment, including
    /// every explicit gap between sections.
    pub fn duration_ms(&self) -> u64 {
        self.segments.iter().fold(0_u64, |duration, segment| {
            duration
                .saturating_add(segment.gap_before_ms)
                .saturating_add(segment.timeline_duration_ms())
        })
    }

    /// End of the exported video timeline. Independent audio clips never extend
    /// the export; anything past this point is not exported.
    pub fn video_end_ms(&self) -> u64 {
        self.duration_ms()
    }

    /// Builds reusable mappings from output timeline time to source time.
    ///
    /// Each span starts after its own `gap_before_ms`, so gaps are real holes
    /// on the output timeline rather than packed-distance. Sections still keep
    /// their order; only the absolute positions move when a gap changes.
    pub fn timeline_map(&self) -> TimelineMap {
        let mut spans = Vec::with_capacity(self.segments.len());
        let mut output_cursor = 0_u64;

        for (segment_index, segment) in self.segments.iter().enumerate() {
            if segment.end_ms <= segment.start_ms {
                continue;
            }
            output_cursor = output_cursor.saturating_add(segment.gap_before_ms);
            let timeline_duration = segment.timeline_duration_ms();
            spans.push(TimelineSpan {
                segment_index,
                timeline_start_ms: output_cursor,
                timeline_end_ms: output_cursor.saturating_add(timeline_duration),
                source_start_ms: segment.start_ms,
                source_end_ms: segment.end_ms,
                source_duration_ms: segment.source_duration_ms,
                speed: effective_speed(segment.speed),
            });
            output_cursor = output_cursor.saturating_add(timeline_duration);
        }

        TimelineMap {
            duration_ms: output_cursor,
            spans,
        }
    }

    /// Empty timeline time in `(index)` before the next section, when the
    /// section is followed by an explicit gap. Zero-length gaps are `None`.
    pub fn gap_after(&self, index: usize) -> Option<u64> {
        let gap = self.segments.get(index.saturating_add(1))?.gap_before_ms;
        (gap > 0).then_some(gap)
    }

    /// True when any section carries an explicit gap.
    pub fn has_gaps(&self) -> bool {
        self.segments
            .iter()
            .any(|segment| segment.gap_before_ms > 0)
    }

    /// Removes one explicit gap, packing that section against its predecessor.
    ///
    /// This is the deliberate ripple action: the section and every section after
    /// it move left by the gap length. Returns whether anything changed.
    pub fn close_gap(&mut self, index: usize) -> Result<bool> {
        self.validate_segment_index(index)?;
        if self.segments[index].gap_before_ms == 0 {
            return Ok(false);
        }
        let old_slices = Self::timeline_slices(self.segments.iter().enumerate());
        let mut candidate_segments = self.segments.clone();
        candidate_segments[index].gap_before_ms = 0;
        let identities = (0..candidate_segments.len()).collect::<Vec<_>>();
        let (overlays, blur_regions) = Self::remap_effects_after_timeline_change(
            &self.overlays,
            &self.blur_regions,
            &old_slices,
            &candidate_segments,
            &identities,
            None,
        );
        self.record_history();
        self.segments = candidate_segments;
        self.overlays = overlays;
        self.blur_regions = blur_regions;
        Ok(true)
    }

    /// Removes every explicit gap as one undoable packed edit.
    pub fn remove_gaps(&mut self) -> bool {
        if !self.has_gaps() {
            return false;
        }
        let old_slices = Self::timeline_slices(self.segments.iter().enumerate());
        let mut candidate_segments = self.segments.clone();
        for segment in &mut candidate_segments {
            segment.gap_before_ms = 0;
        }
        let identities = (0..candidate_segments.len()).collect::<Vec<_>>();
        let (overlays, blur_regions) = Self::remap_effects_after_timeline_change(
            &self.overlays,
            &self.blur_regions,
            &old_slices,
            &candidate_segments,
            &identities,
            None,
        );
        self.record_history();
        self.segments = candidate_segments;
        self.overlays = overlays;
        self.blur_regions = blur_regions;
        true
    }

    pub fn timeline_position(&self, timeline_ms: u64) -> Option<TimelinePosition> {
        self.timeline_map().timeline_to_source(timeline_ms)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.master_gain.is_finite() && self.master_gain >= 0.0,
            "master gain must be finite and non-negative"
        );

        for (index, segment) in self.segments.iter().enumerate() {
            segment.validate(index)?;
        }

        let mut overlay_ids = HashSet::new();
        for overlay in &self.overlays {
            overlay.validate()?;
            ensure!(
                overlay_ids.insert(overlay.id),
                "project contains duplicate overlay ID {}",
                overlay.id
            );
        }

        let mut blur_ids = HashSet::new();
        for region in &self.blur_regions {
            region.validate()?;
            ensure!(
                blur_ids.insert(region.id),
                "project contains duplicate blur region ID {}",
                region.id
            );
        }

        let mut lane_ids = HashSet::new();
        for lane in &self.audio_lanes {
            lane.validate(&format!("audio lane {}", lane.id))?;
            ensure!(
                lane_ids.insert(lane.id),
                "project contains duplicate audio lane ID {}",
                lane.id
            );
        }

        let mut clip_ids = HashSet::new();
        for clip in &self.audio_clips {
            clip.validate(&format!("audio clip {}", clip.id))?;
            ensure!(
                clip_ids.insert(clip.id),
                "project contains duplicate audio clip ID {}",
                clip.id
            );
            ensure!(
                lane_ids.contains(&clip.lane_id),
                "audio clip {} references missing lane {}",
                clip.id,
                clip.lane_id
            );
        }

        // Clips on one lane must never overlap.
        for lane_id in &lane_ids {
            let mut intervals = self
                .audio_clips
                .iter()
                .filter(|clip| clip.lane_id == *lane_id)
                .map(|clip| (clip.timeline_start_ms, clip.timeline_end_ms()))
                .collect::<Vec<_>>();
            intervals.sort_unstable();
            for pair in intervals.windows(2) {
                ensure!(
                    pair[0].1 <= pair[1].0,
                    "audio clips on lane {lane_id} overlap on the timeline"
                );
            }
        }
        Ok(())
    }

    /// Appends a complete new source recording and returns its segment index.
    pub fn append_segment(&mut self, path: PathBuf, duration_ms: u64) -> Result<usize> {
        self.append_existing_segment(Segment::full(path, duration_ms))
    }

    /// Appends a pre-configured segment after validating it.
    pub fn append_existing_segment(&mut self, segment: Segment) -> Result<usize> {
        segment.validate(self.segments.len())?;
        self.record_history();
        let index = self.segments.len();
        self.segments.push(segment);
        Ok(index)
    }

    /// Short alias used by timeline toolbars.
    pub fn append(&mut self, path: PathBuf, duration_ms: u64) -> Result<usize> {
        self.append_segment(path, duration_ms)
    }

    /// Inserts a complete new source recording at `index` without a gap.
    ///
    /// Later sections and the effects attached to them move right so the new
    /// section occupies real timeline time. This is the drop-on-a-clip path.
    pub fn insert_segment(&mut self, index: usize, segment: Segment) -> Result<usize> {
        self.insert_segment_with_layout(index, segment, 0, None)
    }

    /// Inserts a source recording so it starts at `timeline_ms` on the current
    /// edit and returns its segment index.
    ///
    /// Dropping inside an empty interval fills that interval: the new section
    /// gets the leading part of the gap, and whatever remains stays before the
    /// next section. Dropping on or before a section places the new section at
    /// that section's start and pushes it (and everything after) right.
    pub fn insert_segment_at_timeline(
        &mut self,
        timeline_ms: u64,
        segment: Segment,
    ) -> Result<usize> {
        let map = self.timeline_map();
        let timeline_ms = timeline_ms.min(map.duration_ms);
        let Some(span) = map
            .spans
            .iter()
            .find(|span| timeline_ms < span.timeline_end_ms)
        else {
            return self.insert_segment_with_layout(
                self.segments.len(),
                segment,
                timeline_ms.saturating_sub(map.duration_ms),
                None,
            );
        };
        let existing_gap = self.segments[span.segment_index].gap_before_ms;
        let previous_end_ms = span.timeline_start_ms.saturating_sub(existing_gap);
        if timeline_ms < span.timeline_start_ms {
            // The pointer is inside this section's explicit gap.
            let gap_before_ms = timeline_ms.saturating_sub(previous_end_ms);
            let consumed = gap_before_ms.saturating_add(segment.timeline_duration_ms());
            let next_gap_before_ms = Some(existing_gap.saturating_sub(consumed));
            self.insert_segment_with_layout(
                span.segment_index,
                segment,
                gap_before_ms,
                next_gap_before_ms,
            )
        } else {
            // The pointer is on a section: insert at its start and push it right.
            self.insert_segment_with_layout(span.segment_index, segment, 0, None)
        }
    }

    /// Inserts a segment, optionally reshaping the host section's leading gap.
    ///
    /// `next_gap_before_ms` is `Some` when the new section is dropped inside an
    /// existing gap: the host section keeps only the gap the new section did
    /// not consume. Timed effects follow their source sections through the
    /// same remapping used by reorder and duplicate.
    fn insert_segment_with_layout(
        &mut self,
        index: usize,
        mut segment: Segment,
        gap_before_ms: u64,
        next_gap_before_ms: Option<u64>,
    ) -> Result<usize> {
        ensure!(
            index <= self.segments.len(),
            "insertion index {index} is outside the segment list"
        );
        segment.gap_before_ms = gap_before_ms;
        segment.validate(index)?;
        let old_slices = Self::timeline_slices(self.segments.iter().enumerate());
        let new_identity = self.segments.len();
        let mut keyed_segments = self
            .segments
            .iter()
            .cloned()
            .enumerate()
            .collect::<Vec<_>>();
        keyed_segments.insert(index, (new_identity, segment));
        let mut candidate_segments = keyed_segments
            .iter()
            .map(|(_, segment)| segment.clone())
            .collect::<Vec<_>>();
        if let (Some(next_gap), Some(next)) =
            (next_gap_before_ms, candidate_segments.get_mut(index + 1))
        {
            next.gap_before_ms = next_gap;
        }
        let identities = keyed_segments
            .iter()
            .map(|(identity, _)| *identity)
            .collect::<Vec<_>>();
        let (overlays, blur_regions) = Self::remap_effects_after_timeline_change(
            &self.overlays,
            &self.blur_regions,
            &old_slices,
            &candidate_segments,
            &identities,
            None,
        );
        self.record_history();
        self.segments = candidate_segments;
        self.overlays = overlays;
        self.blur_regions = blur_regions;
        Ok(index)
    }

    /// Splits at an offset measured from the beginning of the segment on the
    /// output timeline. The cut is rounded to source milliseconds.
    pub fn split_segment(&mut self, index: usize, local_timeline_ms: u64) -> Result<usize> {
        self.validate_segment_index(index)?;
        let segment = self.segments[index].clone();
        let source_cut = segment.local_timeline_to_source_ms(local_timeline_ms);
        self.split_segment_at_source_ms(index, source_cut)
    }

    /// Splits exactly at a source timestamp while retaining all edit choices.
    pub fn split_segment_at_source_ms(&mut self, index: usize, source_ms: u64) -> Result<usize> {
        self.validate_segment_index(index)?;
        let original = self.segments[index].clone();
        ensure!(
            source_ms > original.start_ms && source_ms < original.end_ms,
            "split point must lie strictly inside segment {index}"
        );

        let mut left = original.clone();
        let mut right = original;
        left.end_ms = source_ms;
        right.start_ms = source_ms;
        // The leading gap belongs to the left half only; the new right half
        // abuts the cut exactly.
        right.gap_before_ms = 0;

        // Preserve the outer fades while avoiding a new pair of fades at the cut.
        left.video_fade_out_ms = 0;
        left.audio_fade_out_ms = 0;
        right.video_fade_in_ms = 0;
        right.audio_fade_in_ms = 0;

        left.validate(index)?;
        right.validate(index + 1)?;

        self.record_history();
        self.segments[index] = left;
        self.segments.insert(index + 1, right);
        Ok(index + 1)
    }

    /// Splits at an offset measured from the beginning of the segment in frames.
    pub fn split_segment_at_frame(&mut self, index: usize, frame: u64, fps: f64) -> Result<usize> {
        ensure!(frame > 0, "the split frame must be after the first frame");
        let local_ms = frames_to_milliseconds(frame, fps)?;
        self.split_segment(index, local_ms)
    }

    /// Finds and splits the segment under a global output timeline timestamp.
    pub fn split_at_timeline_ms(&mut self, timeline_ms: u64) -> Result<usize> {
        let position = self.timeline_position(timeline_ms).ok_or_else(|| {
            anyhow::anyhow!("timeline position {timeline_ms} is outside the project")
        })?;
        ensure!(
            position.source_ms > self.segments[position.segment_index].start_ms
                && position.source_ms < self.segments[position.segment_index].end_ms,
            "global split must not land on a segment boundary"
        );
        self.split_segment_at_source_ms(position.segment_index, position.source_ms)
    }

    /// Short alias for playhead splitting.
    pub fn split_at(&mut self, timeline_ms: u64) -> Result<usize> {
        self.split_at_timeline_ms(timeline_ms)
    }

    /// Removes every cut in one contiguous run of selected segments.
    ///
    /// The selected segments must come from the same recording, meet at
    /// continuous source timestamps, and carry identical clip decisions. Outer
    /// fades survive on the joined segment, while cuts with inner fades are
    /// rejected so no editing choice is silently discarded. Global text and
    /// blur timing is left unchanged because the joined source span must retain
    /// the exact output duration of the selected run.
    ///
    /// Returns the index of the joined segment. A successful join records one
    /// undo step. Rejected joins leave segments, effects, and history unchanged.
    pub fn join_segments(&mut self, indices: &[usize]) -> Result<usize> {
        let (first_index, joined) = self.join_plan(indices)?;
        let mut sorted = indices.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let last_index = *sorted.last().expect("join plan requires two indices");
        let mut candidate_segments = self.segments.clone();
        candidate_segments.splice(first_index..=last_index, [joined]);
        self.record_history();
        self.segments = candidate_segments;
        Ok(first_index)
    }

    /// Checks whether [`Self::join_segments`] would succeed without mutating
    /// anything. The first error carries the reason the join is refused.
    pub fn validate_join(&self, indices: &[usize]) -> Result<()> {
        self.join_plan(indices).map(|_| ())
    }

    /// Footage trimmed away between an otherwise joinable run of clips.
    ///
    /// Returns `Ok` only when the clips are compatible in every respect except
    /// that an earlier trim removed source between them, so the caller can offer
    /// an explicit restore-and-join. Every other incompatibility is returned as
    /// the same refusal reason [`Self::validate_join`] would give.
    pub fn join_removed_footage(&self, indices: &[usize]) -> Result<RemovedJoinFootage> {
        let mut indices = indices.to_vec();
        indices.sort_unstable();
        indices.dedup();
        ensure!(
            indices.len() >= 2,
            "select at least two adjacent clips to join"
        );
        ensure!(
            indices
                .windows(2)
                .all(|pair| pair[1] == pair[0].saturating_add(1)),
            "selected clips must form one contiguous run"
        );
        let mut removed_source = 0_u64;
        for pair in indices.windows(2) {
            let left_index = pair[0];
            let right_index = pair[1];
            let left = &self.segments[left_index];
            let right = &self.segments[right_index];
            match right.start_ms.cmp(&left.end_ms) {
                std::cmp::Ordering::Equal => anyhow::bail!(
                    "clip {} and clip {} already meet at a source boundary; use Join clips",
                    left_index.saturating_add(1),
                    right_index.saturating_add(1)
                ),
                std::cmp::Ordering::Less => {
                    let overlap = left.end_ms - right.start_ms;
                    let reason = if left.start_ms >= right.end_ms {
                        "the clips are in the reverse order of the recording"
                    } else {
                        "their source ranges overlap"
                    };
                    anyhow::bail!(
                        "clip {} and clip {} overlap by {} in the source ({reason}); a lossless join cannot merge them without dropping footage, and no footage was removed to restore. Undo the move or trim them apart first",
                        left_index.saturating_add(1),
                        right_index.saturating_add(1),
                        describe_join_span(overlap)
                    );
                }
                std::cmp::Ordering::Greater => {}
            }
            ensure!(
                right.start_ms - left.end_ms > JOIN_CONTIGUITY_TOLERANCE_MS,
                "clip {} and clip {} differ only by frame rounding; use Join clips",
                left_index.saturating_add(1),
                right_index.saturating_add(1)
            );
            Self::validate_join_pair(left, right, left_index, right_index, true)?;
            removed_source = removed_source.saturating_add(right.start_ms - left.end_ms);
        }
        ensure!(removed_source > 0, "there is no removed footage to restore");
        let speed = effective_speed(self.segments[indices[0]].speed);
        Ok(RemovedJoinFootage {
            source_ms: removed_source,
            timeline_ms: checked_round(removed_source as f64 / speed),
        })
    }

    /// Restores the source range an earlier trim removed between two clips, then
    /// joins them as one undoable edit.
    ///
    /// This is the explicit counterpart to [`Self::join_segments`]: it is only
    /// called from the "Join and restore removed footage" menu item, never
    /// silently. The restored range fills any empty timeline gap left by the
    /// trim first; only footage that cannot be covered by that gap is inserted,
    /// and in that case later text and blur move with their content. No edit is
    /// discarded.
    pub fn join_restoring_removed_footage(&mut self, indices: &[usize]) -> Result<usize> {
        let mut indices = indices.to_vec();
        indices.sort_unstable();
        indices.dedup();
        ensure!(
            indices.len() == 2,
            "restoring removed footage joins one pair of clips at a time"
        );
        let removed = self.join_removed_footage(&indices)?;
        let (left_index, right_index) = (indices[0], indices[1]);
        let left = self.segments[left_index].clone();
        let right = self.segments[right_index].clone();
        let old_right_start = self
            .timeline_map()
            .spans
            .into_iter()
            .find(|span| span.segment_index == right_index)
            .map(|span| span.timeline_start_ms)
            .unwrap_or(0);

        // The trim left empty timeline before the right clip; restored footage
        // consumes that gap before it has to insert anything.
        let consumed_gap = right.gap_before_ms.min(removed.timeline_ms);
        let inserted = removed.timeline_ms.saturating_sub(consumed_gap);

        let mut joined = left.clone();
        joined.end_ms = right.end_ms;
        if left.speed != right.speed {
            joined.speed = normalize_speed(left.speed);
        }
        joined.audio_fade_out_ms = right.audio_fade_out_ms;
        joined.video_fade_out_ms = right.video_fade_out_ms;
        joined.validate(left_index)?;

        let (overlays, blur_regions) = if inserted > 0 {
            (
                shift_text_after(&self.overlays, old_right_start, inserted),
                shift_blur_after(&self.blur_regions, old_right_start, inserted),
            )
        } else {
            (self.overlays.clone(), self.blur_regions.clone())
        };

        let mut candidate_segments = self.segments.clone();
        candidate_segments.splice(left_index..=right_index, [joined]);
        self.record_history();
        self.segments = candidate_segments;
        self.overlays = overlays;
        self.blur_regions = blur_regions;
        Ok(left_index)
    }

    fn join_plan(&self, indices: &[usize]) -> Result<(usize, Segment)> {
        self.join_plan_allowing(indices, false)
    }

    /// Shared planner for both the ordinary join and the explicit
    /// restore-and-join action. `allow_removed_footage` selects whether a
    /// source gap left by an earlier trim is refused (ordinary join) or
    /// accepted because the caller will restore that footage first.
    fn join_plan_allowing(
        &self,
        indices: &[usize],
        allow_removed_footage: bool,
    ) -> Result<(usize, Segment)> {
        let mut indices = indices.to_vec();
        indices.sort_unstable();
        indices.dedup();
        ensure!(
            indices.len() >= 2,
            "select at least two adjacent clips to join"
        );
        ensure!(
            indices
                .windows(2)
                .all(|pair| pair[1] == pair[0].saturating_add(1)),
            "selected clips must form one contiguous run"
        );
        for &index in &indices {
            self.validate_segment_index(index)?;
        }

        let mut boundary_slack = 0_u64;
        for pair in indices.windows(2) {
            let left_index = pair[0];
            let right_index = pair[1];
            let left = &self.segments[left_index];
            let right = &self.segments[right_index];
            Self::validate_join_pair(left, right, left_index, right_index, allow_removed_footage)?;
            boundary_slack = boundary_slack.saturating_add(right.start_ms.abs_diff(left.end_ms));
        }

        let first_index = indices[0];
        let last_index = indices[indices.len() - 1];
        let first = &self.segments[first_index];
        let last = &self.segments[last_index];
        let selected_timeline_duration = self.segments[first_index..=last_index]
            .iter()
            .fold(0_u64, |duration, segment| {
                duration.saturating_add(segment.timeline_duration_ms())
            });
        let mut joined = first.clone();
        joined.end_ms = last.end_ms;
        // When the halves only differ by float noise, store one canonical preset
        // so joining from either side produces the same value. Identical speeds
        // are left untouched.
        let speed_noise = indices
            .windows(2)
            .any(|pair| self.segments[pair[0]].speed != self.segments[pair[1]].speed);
        if speed_noise {
            joined.speed = normalize_speed(first.speed);
        }
        joined.audio_fade_out_ms = last.audio_fade_out_ms;
        joined.video_fade_out_ms = last.video_fade_out_ms;
        joined.validate(first_index)?;
        // Exact splits keep the exact duration. A one-frame source-boundary
        // rounding artefact may shift the joined span by at most that slack
        // converted to output time. Float-noise speeds that only differ below
        // the join tolerance force one clip speed, so allow their tiny share.
        let mut allowed_difference = if boundary_slack == 0 {
            0
        } else {
            checked_round(boundary_slack as f64 / effective_speed(first.speed)) + 1
        };
        if speed_noise {
            allowed_difference =
                allowed_difference.saturating_add(selected_timeline_duration / 1_000 + 2);
        }
        ensure!(
            joined
                .timeline_duration_ms()
                .abs_diff(selected_timeline_duration)
                <= allowed_difference,
            "joining clips {first_index} through {last_index} would change the output timeline duration"
        );
        Ok((first_index, joined))
    }

    fn validate_join_pair(
        left: &Segment,
        right: &Segment,
        left_index: usize,
        right_index: usize,
        allow_removed_footage: bool,
    ) -> Result<()> {
        let boundary = format!(
            "clip {} and clip {}",
            left_index.saturating_add(1),
            right_index.saturating_add(1)
        );
        ensure!(
            join_paths_equivalent(&left.path, &right.path),
            "{boundary} come from different recordings"
        );
        // A timeline gap between the clips is only an obstacle for an ordinary
        // join. Restore-and-join deliberately consumes that gap.
        if !allow_removed_footage {
            ensure!(
                right.gap_before_ms == 0,
                "{boundary} are separated by a {} gap on the timeline; close the gap before joining",
                describe_join_span(right.gap_before_ms)
            );
        }
        if left.end_ms < right.start_ms {
            let removed = right.start_ms - left.end_ms;
            // A sub-frame difference is frame-rounding noise, not removed footage.
            if !allow_removed_footage && removed > JOIN_CONTIGUITY_TOLERANCE_MS {
                anyhow::bail!(
                    "{} of footage was removed between {boundary}; use \"Join and restore removed footage\" to bring it back",
                    describe_join_span(removed)
                );
            }
        } else if left.end_ms > right.start_ms {
            let overlap = left.end_ms - right.start_ms;
            if overlap > JOIN_CONTIGUITY_TOLERANCE_MS {
                let reason = if left.start_ms >= right.end_ms {
                    "the timeline order is reversed relative to the recording"
                } else {
                    "their source ranges overlap"
                };
                anyhow::bail!(
                    "{boundary} overlap by {} in the source: {reason}, so a lossless join cannot merge them without dropping footage. Undo the move or trim them apart first",
                    describe_join_span(overlap)
                );
            }
        }
        ensure!(
            join_speeds_equivalent(left.speed, right.speed),
            "{boundary} play at different speeds ({} and {})",
            format_speed(left.speed),
            format_speed(right.speed)
        );
        if left.source_duration_ms != 0 && right.source_duration_ms != 0 {
            ensure!(
                left.source_duration_ms == right.source_duration_ms,
                "{boundary} have different source durations"
            );
        }
        if left.source_fps != 0.0 && right.source_fps != 0.0 {
            ensure!(
                join_values_equivalent(left.source_fps, right.source_fps),
                "{boundary} have different source frame rates"
            );
        }
        ensure!(
            join_transforms_equivalent(&left.transform, &right.transform),
            "{boundary} have different transform or crop settings"
        );
        ensure!(
            join_filters_equivalent(&left.filters, &right.filters),
            "{boundary} have different video filters"
        );
        ensure!(
            join_audio_tracks_equivalent(&left.audio_tracks, &right.audio_tracks),
            "{boundary} have different audio track settings"
        );
        ensure!(
            join_audio_modes_equivalent(left, right),
            "{boundary} have different audio routing"
        );
        ensure!(
            left.audio_fade_out_ms == 0
                && left.video_fade_out_ms == 0
                && right.audio_fade_in_ms == 0
                && right.video_fade_in_ms == 0,
            "{boundary} have inner fades at the cut that cannot be preserved"
        );
        Ok(())
    }

    /// Removes one segment and returns it for optional undo recovery.
    ///
    /// The vacated space stays empty (an explicit gap) so the surviving
    /// sections keep their absolute timeline positions. Use
    /// [`Self::delete_segments`] when the edit should ripple instead.
    pub fn delete_segment(&mut self, index: usize) -> Result<Segment> {
        self.validate_segment_index(index)?;
        let old_slices = Self::timeline_slices(self.segments.iter().enumerate());
        let mut candidate_segments = self.segments.clone();
        let removed = candidate_segments.remove(index);
        let vacated = removed
            .gap_before_ms
            .saturating_add(removed.timeline_duration_ms());
        if let Some(next) = candidate_segments.get_mut(index) {
            next.gap_before_ms = next.gap_before_ms.saturating_add(vacated);
        }
        let identities = (0..self.segments.len())
            .filter(|candidate| *candidate != index)
            .collect::<Vec<_>>();
        let (overlays, blur_regions) = Self::remap_effects_after_timeline_change(
            &self.overlays,
            &self.blur_regions,
            &old_slices,
            &candidate_segments,
            &identities,
            None,
        );

        self.record_history();
        self.segments = candidate_segments;
        self.overlays = overlays;
        self.blur_regions = blur_regions;
        Ok(removed)
    }

    /// Non-ripple delete: removes the section and folds its span into the next
    /// section's `gap_before_ms`, so every later section keeps its absolute
    /// position (the video keeps a gap). Independent audio clips are not moved.
    ///
    /// This is the selected-video Delete action; [`Self::ripple_delete_segment`]
    /// is the Ripple Delete action.
    pub fn delete_segment_leave_gap(&mut self, index: usize) -> Result<Segment> {
        self.delete_segment(index)
    }

    /// Removes one section and lets every later section close up after it.
    /// This is the explicit "ripple delete" action.
    pub fn ripple_delete_segment(&mut self, index: usize) -> Result<Segment> {
        self.validate_segment_index(index)?;
        let removed = self.segments[index].clone();
        self.delete_segments(&[index])?;
        Ok(removed)
    }

    /// Removes a set of sections as one undoable ripple edit.
    pub fn delete_segments(&mut self, indices: &[usize]) -> Result<()> {
        let mut indices = indices.to_vec();
        indices.sort_unstable();
        indices.dedup();
        for &index in &indices {
            self.validate_segment_index(index)?;
        }
        if !indices.is_empty() {
            let old_slices = Self::timeline_slices(self.segments.iter().enumerate());
            let mut candidate_segments = self.segments.clone();
            for index in indices.iter().rev() {
                candidate_segments.remove(*index);
            }
            let identities = (0..self.segments.len())
                .filter(|candidate| !indices.contains(candidate))
                .collect::<Vec<_>>();
            let (overlays, blur_regions) = Self::remap_effects_after_timeline_change(
                &self.overlays,
                &self.blur_regions,
                &old_slices,
                &candidate_segments,
                &identities,
                None,
            );
            // Ripple also closes up independent audio clips that start after a
            // removed span, exactly like timed overlays and blur regions.
            let removed_spans = indices
                .iter()
                .map(|&index| {
                    let gap = self.segments[index].gap_before_ms;
                    (
                        old_slices[index].timeline_start_ms.saturating_sub(gap),
                        old_slices[index].timeline_end_ms,
                    )
                })
                .collect::<Vec<_>>();
            let mut candidate_clips = self.audio_clips.clone();
            for clip in &mut candidate_clips {
                let shift = removed_spans
                    .iter()
                    .filter(|(_, end)| *end <= clip.timeline_start_ms)
                    .map(|(start, end)| end.saturating_sub(*start))
                    .fold(0_u64, u64::saturating_add);
                clip.timeline_start_ms = clip.timeline_start_ms.saturating_sub(shift);
            }
            // Shifting can only create an overlap when a clip started inside a
            // removed span. Push such clips right so the result stays valid.
            let mut lane_ids = self
                .audio_lanes
                .iter()
                .map(|lane| lane.id)
                .collect::<Vec<_>>();
            lane_ids.sort_unstable();
            lane_ids.dedup();
            for lane_id in lane_ids {
                let mut order = candidate_clips
                    .iter()
                    .enumerate()
                    .filter(|(_, clip)| clip.lane_id == lane_id)
                    .map(|(index, _)| index)
                    .collect::<Vec<_>>();
                order.sort_by_key(|&index| candidate_clips[index].timeline_start_ms);
                let mut last_end = 0_u64;
                for index in order {
                    let clip = &mut candidate_clips[index];
                    let duration = clip.timeline_duration_ms();
                    if clip.timeline_start_ms < last_end {
                        clip.timeline_start_ms = last_end;
                    }
                    last_end = clip.timeline_start_ms.saturating_add(duration);
                }
            }
            self.record_history();
            self.segments = candidate_segments;
            self.overlays = overlays;
            self.blur_regions = blur_regions;
            self.audio_clips = candidate_clips;
        }
        Ok(())
    }

    pub fn delete(&mut self, index: usize) -> Result<Segment> {
        self.delete_segment(index)
    }

    /// Inserts a validated copy immediately after the selected segment.
    ///
    /// The duplicate keeps all source, timing, audio, transform and filter
    /// decisions. Effect intervals intersecting the source segment are copied
    /// onto the duplicate with fresh IDs, so timed overlays and blur remain
    /// attached to the footage they describe. Inserting in place keeps the
    /// action deterministic for pointer-driven timelines and as one undo step.
    pub fn duplicate_segment(&mut self, index: usize) -> Result<usize> {
        self.validate_segment_index(index)?;
        let old_slices = Self::timeline_slices(self.segments.iter().enumerate());
        let duplicate = self.segments[index].clone();
        duplicate.validate(index + 1)?;
        let duplicate_identity = self.segments.len();
        let mut keyed_segments = self
            .segments
            .iter()
            .cloned()
            .enumerate()
            .collect::<Vec<_>>();
        keyed_segments.insert(index + 1, (duplicate_identity, duplicate));
        let candidate_segments = keyed_segments
            .iter()
            .map(|(_, segment)| segment.clone())
            .collect::<Vec<_>>();
        let identities = keyed_segments
            .iter()
            .map(|(identity, _)| *identity)
            .collect::<Vec<_>>();
        let (overlays, blur_regions) = Self::remap_effects_after_timeline_change(
            &self.overlays,
            &self.blur_regions,
            &old_slices,
            &candidate_segments,
            &identities,
            Some(DuplicateEffectMapping {
                source_identity: index,
                duplicate_identity,
            }),
        );

        self.record_history();
        let duplicate_index = index + 1;
        self.segments = candidate_segments;
        self.overlays = overlays;
        self.blur_regions = blur_regions;
        Ok(duplicate_index)
    }

    /// Moves a segment to its final destination index. Example: moving index 0
    /// to index 2 in a three-segment timeline moves it after both other items.
    pub fn reorder_segment(&mut self, from_index: usize, to_index: usize) -> Result<()> {
        self.validate_segment_index(from_index)?;
        ensure!(
            to_index < self.segments.len(),
            "destination index {to_index} is outside the segment list"
        );
        if from_index == to_index {
            return Ok(());
        }

        let old_slices = Self::timeline_slices(self.segments.iter().enumerate());
        let mut keyed_segments = self
            .segments
            .iter()
            .cloned()
            .enumerate()
            .collect::<Vec<_>>();
        let moved = keyed_segments.remove(from_index);
        keyed_segments.insert(to_index, moved);
        let candidate_segments = keyed_segments
            .iter()
            .map(|(_, segment)| segment.clone())
            .collect::<Vec<_>>();
        let identities = keyed_segments
            .iter()
            .map(|(identity, _)| *identity)
            .collect::<Vec<_>>();
        let (overlays, blur_regions) = Self::remap_effects_after_timeline_change(
            &self.overlays,
            &self.blur_regions,
            &old_slices,
            &candidate_segments,
            &identities,
            None,
        );

        self.record_history();
        self.segments = candidate_segments;
        self.overlays = overlays;
        self.blur_regions = blur_regions;
        Ok(())
    }

    pub fn reorder(&mut self, from_index: usize, to_index: usize) -> Result<()> {
        self.reorder_segment(from_index, to_index)
    }

    /// Shifts one section through the empty timeline space beside it without
    /// changing the order of the list.
    ///
    /// A positive `delta_ms` moves the section later: its own `gap_before_ms`
    /// grows and the following section's leading gap shrinks by the same
    /// amount, so the following section keeps its absolute timeline position.
    /// A negative delta consumes the section's own leading gap and grows the
    /// following gap instead. The shift is clamped to the available free space;
    /// the last section may move later into new trailing space, which extends
    /// the project.
    ///
    /// Source in/out points and durations never change, so a move cannot trim,
    /// duplicate or overlap footage. One successful move is one undo step.
    /// Returns whether anything moved.
    pub fn move_segment_in_time(&mut self, index: usize, delta_ms: i64) -> Result<bool> {
        let candidate_segments = Self::preview_move_segments(&self.segments, index, delta_ms)?;
        if candidate_segments == self.segments {
            return Ok(false);
        }
        self.record_history();
        self.segments = candidate_segments;
        Ok(true)
    }

    /// Builds the section list a free-space move would commit, for previews
    /// and for [`Self::move_segment_in_time`]. The shift is clamped exactly as
    /// the commit clamps it, so the drag preview never jumps on release.
    pub fn preview_move_segments(
        segments: &[Segment],
        index: usize,
        delta_ms: i64,
    ) -> Result<Vec<Segment>> {
        ensure!(index < segments.len(), "segment {index} does not exist");
        let mut preview = segments.to_vec();
        let available_before = segments[index].gap_before_ms as i64;
        let available_after = segments
            .get(index + 1)
            .map_or(i64::MAX, |next| next.gap_before_ms as i64);
        let shift = delta_ms.clamp(-available_before, available_after);
        preview[index].gap_before_ms = (segments[index].gap_before_ms as i64 + shift) as u64;
        if let Some(next) = preview.get_mut(index + 1) {
            next.gap_before_ms = (next.gap_before_ms as i64 - shift) as u64;
        }
        Ok(preview)
    }

    /// Edits one segment as a transaction. Failed edits leave content and history
    /// unchanged, and every successful change becomes one undo step.
    pub fn edit_segment<T>(
        &mut self,
        index: usize,
        edit: impl FnOnce(&mut Segment) -> Result<T>,
    ) -> Result<T> {
        self.validate_segment_index(index)?;
        let before = self.segments[index].clone();
        let mut candidate = before.clone();
        let result = edit(&mut candidate)?;
        candidate.validate(index)?;
        if candidate != before {
            let timeline_changed = before.path != candidate.path
                || before.start_ms != candidate.start_ms
                || before.end_ms != candidate.end_ms
                || before.speed != candidate.speed;
            let effects = if timeline_changed {
                let old_slices = Self::timeline_slices(self.segments.iter().enumerate());
                let mut candidate_segments = self.segments.clone();
                candidate_segments[index] = candidate.clone();
                let identities = (0..candidate_segments.len()).collect::<Vec<_>>();
                Some(Self::remap_effects_after_timeline_change(
                    &self.overlays,
                    &self.blur_regions,
                    &old_slices,
                    &candidate_segments,
                    &identities,
                    None,
                ))
            } else {
                None
            };
            self.record_history();
            self.segments[index] = candidate;
            if let Some((overlays, blur_regions)) = effects {
                self.overlays = overlays;
                self.blur_regions = blur_regions;
            }
        }
        Ok(result)
    }

    /// Timeline room, in output milliseconds, that a trim edge may grow into
    /// without moving the neighbouring section.
    ///
    /// A head trim can grow into this section's own leading gap; the first
    /// section has no predecessor, so its head restore is unlimited here and
    /// handled specially by [`Self::trim_segment`]. A tail trim can grow into
    /// the following section's leading gap. `None` means unlimited (the edge
    /// may still be limited by the source bounds).
    pub fn trim_room_ms(&self, index: usize, trim_start: bool) -> Option<u64> {
        let segment = self.segments.get(index)?;
        if trim_start {
            if index == 0 {
                None
            } else {
                Some(segment.gap_before_ms)
            }
        } else {
            Some(
                self.segments
                    .get(index + 1)
                    .map_or(u64::MAX, |next| next.gap_before_ms),
            )
        }
    }

    /// Applies the trim and gap rules to a detached segment list. The timeline
    /// preview uses this so the committed release matches the drag exactly.
    pub fn preview_trim_segments(
        segments: &[Segment],
        index: usize,
        new_start_ms: u64,
        new_end_ms: u64,
        ripple: bool,
    ) -> Result<Vec<Segment>> {
        ensure!(index < segments.len(), "segment {index} does not exist");
        let mut preview = segments.to_vec();
        Self::apply_trim(&mut preview, index, new_start_ms, new_end_ms, ripple)?;
        Ok(preview)
    }

    /// Builds the segment list a trim would commit without mutating the
    /// project. Used by the timeline preview so the release cannot move
    /// anything the drag did not already show.
    pub fn trimmed_segments(
        &self,
        index: usize,
        new_start_ms: u64,
        new_end_ms: u64,
        ripple: bool,
    ) -> Result<Vec<Segment>> {
        self.validate_segment_index(index)?;
        let mut segments = self.segments.clone();
        Self::apply_trim(&mut segments, index, new_start_ms, new_end_ms, ripple)?;
        Ok(segments)
    }

    /// Trims one section's source range as a single undoable edit.
    ///
    /// Ordinary trims (`ripple == false`) change only the selected section's
    /// footage: shortening an edge leaves an explicit gap so neighbours keep
    /// their absolute timeline position, and extending an edge consumes that
    /// gap and stops at the neighbour's timeline edge. `ripple == true` keeps
    /// the old packed behaviour where everything after the edge moves by the
    /// same delta.
    pub fn trim_segment(
        &mut self,
        index: usize,
        new_start_ms: u64,
        new_end_ms: u64,
        ripple: bool,
    ) -> Result<()> {
        let candidate_segments = self.trimmed_segments(index, new_start_ms, new_end_ms, ripple)?;
        if candidate_segments == self.segments {
            return Ok(());
        }
        let old_slices = Self::timeline_slices(self.segments.iter().enumerate());
        let identities = (0..candidate_segments.len()).collect::<Vec<_>>();
        let (overlays, blur_regions) = Self::remap_effects_after_timeline_change(
            &self.overlays,
            &self.blur_regions,
            &old_slices,
            &candidate_segments,
            &identities,
            None,
        );
        self.record_history();
        self.segments = candidate_segments;
        self.overlays = overlays;
        self.blur_regions = blur_regions;
        Ok(())
    }

    fn apply_trim(
        segments: &mut [Segment],
        index: usize,
        new_start_ms: u64,
        new_end_ms: u64,
        ripple: bool,
    ) -> Result<()> {
        let before = segments[index].clone();
        let full_source = before.source_duration_ms.max(before.end_ms);
        ensure!(
            new_end_ms > new_start_ms,
            "a trim must keep a non-empty source interval"
        );
        ensure!(
            full_source == 0 || new_end_ms <= full_source,
            "segment {index} would end beyond its source duration"
        );
        ensure!(
            new_start_ms < new_end_ms,
            "a trim must keep a non-empty source interval"
        );

        let speed = effective_speed(before.speed);
        let mut new_start_ms = new_start_ms;
        let mut new_end_ms = new_end_ms;

        // A growing edge may only use existing empty timeline space. Clamp it
        // to the neighbour's timeline edge; the first section may restore into
        // its own leading gap and then absorb the next section's gap.
        if !ripple && new_start_ms < before.start_ms && index > 0 {
            // Later sections are bounded by the previous neighbour's timeline
            // edge, and may not duplicate footage that neighbour still owns.
            // Floor the available source room so slow-motion rounding can never
            // make the rendered extension longer than the empty timeline space.
            let room = (before.gap_before_ms as f64 * speed).floor() as u64;
            let mut floor = before.start_ms.saturating_sub(room);
            if let Some(previous) = segments
                .get(index - 1)
                .filter(|prev| prev.path == before.path)
            {
                floor = floor.max(previous.end_ms);
            }
            new_start_ms = new_start_ms.max(floor);
        }
        if !ripple && new_end_ms > before.end_ms {
            let mut ceiling = segments.get(index + 1).map_or(u64::MAX, |next| {
                before
                    .end_ms
                    .saturating_add((next.gap_before_ms as f64 * speed).floor() as u64)
            });
            if let Some(next) = segments
                .get(index + 1)
                .filter(|next| next.path == before.path)
            {
                ceiling = ceiling.min(next.start_ms);
            }
            new_end_ms = new_end_ms.min(ceiling);
        }
        ensure!(
            new_end_ms > new_start_ms,
            "a trim must keep a non-empty source interval"
        );

        let mut candidate = before.clone();
        candidate.start_ms = new_start_ms;
        candidate.end_ms = new_end_ms;
        candidate.validate(index)?;

        let old_duration = before.timeline_duration_ms();
        let new_duration = candidate.timeline_duration_ms();
        let total_delta = new_duration as i64 - old_duration as i64;

        if ripple || total_delta == 0 {
            segments[index] = candidate;
            return Ok(());
        }

        let head_source_delta = before.start_ms as i64 - new_start_ms as i64;
        let tail_source_delta = new_end_ms as i64 - before.end_ms as i64;
        let (head_delta, tail_delta) = if head_source_delta == 0 {
            (0, total_delta)
        } else if tail_source_delta == 0 {
            (total_delta, 0)
        } else {
            let head = checked_round(head_source_delta as f64 / speed) as i64;
            let tail = total_delta - head;
            (head, tail)
        };

        if head_delta < 0 {
            // Shortening the head leaves empty space before this section, so
            // the section and everything after it keep their positions.
            candidate.gap_before_ms = candidate
                .gap_before_ms
                .saturating_add(head_delta.unsigned_abs());
        } else if head_delta > 0 {
            let extension = head_delta as u64;
            let consumed = extension.min(candidate.gap_before_ms);
            candidate.gap_before_ms -= consumed;
            let mut remaining = extension - consumed;
            if remaining > 0 {
                if index == 0 {
                    // Restoring the first section's head must keep working.
                    // Absorb the next section's gap first, then let the rest
                    // shift later sections right by the remainder.
                    if let Some(next) = segments.get_mut(index + 1) {
                        let absorbed = remaining.min(next.gap_before_ms);
                        next.gap_before_ms -= absorbed;
                        remaining -= absorbed;
                    }
                    let _ = remaining;
                } else {
                    // The clamp above should already prevent this.
                    ensure!(
                        remaining == 0,
                        "trimming this clip's start further would overlap the previous clip"
                    );
                }
            }
        }

        if tail_delta < 0 {
            if let Some(next) = segments.get_mut(index + 1) {
                next.gap_before_ms = next.gap_before_ms.saturating_add(tail_delta.unsigned_abs());
            }
        } else if tail_delta > 0 {
            let extension = tail_delta as u64;
            if let Some(next) = segments.get_mut(index + 1) {
                ensure!(
                    extension <= next.gap_before_ms,
                    "extending this clip's end would overlap the next clip"
                );
                next.gap_before_ms -= extension;
            }
        }

        segments[index] = candidate;
        Ok(())
    }

    /// Applies a dip to black at the boundary after the selected segment.
    /// Each clip fades for the supplied duration without changing timeline length.
    pub fn set_dip_to_black(&mut self, index: usize, half_duration_ms: u64) -> Result<()> {
        ensure!(
            index < self.segments.len().saturating_sub(1),
            "Select a segment with a following clip"
        );
        let next = index + 1;
        let mut before = self.segments[index].clone();
        let mut after = self.segments[next].clone();
        ensure!(
            half_duration_ms < before.timeline_duration_ms()
                && half_duration_ms < after.timeline_duration_ms(),
            "The dip must be shorter than both segments"
        );
        before.video_fade_out_ms = half_duration_ms;
        after.video_fade_in_ms = half_duration_ms;
        before.validate(index)?;
        after.validate(next)?;
        if before != self.segments[index] || after != self.segments[next] {
            self.record_history();
            self.segments[index] = before;
            self.segments[next] = after;
        }
        Ok(())
    }

    pub fn set_segment_speed(&mut self, index: usize, speed: f64) -> Result<()> {
        let speed = normalize_speed(speed);
        self.edit_segment(index, |segment| {
            segment.speed = speed;
            Ok(())
        })
    }

    pub fn set_segment_transform(&mut self, index: usize, transform: Transform) -> Result<()> {
        self.edit_segment(index, |segment| {
            segment.transform = transform;
            Ok(())
        })
    }

    pub fn set_segment_filters(&mut self, index: usize, filters: VideoFilters) -> Result<()> {
        self.edit_segment(index, |segment| {
            segment.filters = filters;
            Ok(())
        })
    }

    pub fn set_audio_tracks(
        &mut self,
        index: usize,
        tracks: Vec<AudioTrackSettings>,
    ) -> Result<()> {
        self.edit_segment(index, |segment| {
            segment.audio_tracks = tracks;
            Ok(())
        })
    }

    // ---- Embedded audio removal (Round 5 section A) --------------------

    /// Switches a segment out of Combined routing before a source is removed.
    ///
    /// A removed stem must not stay audible through the combined mix, and
    /// removing the combined stream itself must fall back to its stems. Returns
    /// whether the routing or an enabled flag changed.
    fn switch_segment_to_individual_for_removal(
        segment: &mut Segment,
        removed_track_id: u32,
    ) -> bool {
        // A companion file is not part of the combined stream, so removing it
        // never requires leaving Combined routing; the embedded mix stays
        // exactly as it was.
        if segment.is_companion_track(removed_track_id) {
            return false;
        }
        if segment.resolved_audio_mode() != AudioMode::Combined {
            return false;
        }
        let combined = segment.combined_audio_track_id();
        segment.audio_mode = Some(AudioMode::Individual);
        let mut changed = true;
        for track in &mut segment.audio_tracks {
            if Some(track.track_id) == combined {
                continue;
            }
            if track.muted || track.track_id == removed_track_id {
                continue;
            }
            if !track.enabled {
                track.enabled = true;
                changed = true;
            }
        }
        changed
    }

    /// Removes one audio source from a segment, or from every segment that
    /// shares its source path. One history step.
    pub fn remove_audio_source(
        &mut self,
        segment: usize,
        track_id: u32,
        scope: AudioRemovalScope,
    ) -> Result<()> {
        self.validate_segment_index(segment)?;
        ensure!(
            self.segments[segment]
                .audio_tracks
                .iter()
                .any(|track| track.track_id == track_id),
            "segment {segment} has no audio track {track_id}"
        );
        let path = self.segments[segment].path.clone();
        let indices = match scope {
            AudioRemovalScope::ThisClip => vec![segment],
            AudioRemovalScope::WholeProject => (0..self.segments.len())
                .filter(|&index| self.segments[index].path == path)
                .collect(),
        };

        let mut candidate = self.segments.clone();
        let mut changed = false;
        for index in indices {
            let became_removed = {
                let Some(track) = candidate[index]
                    .audio_tracks
                    .iter_mut()
                    .find(|track| track.track_id == track_id)
                else {
                    continue;
                };
                let was_removed = track.removed;
                track.removed = true;
                !was_removed
            };
            changed |= became_removed;
            if Self::switch_segment_to_individual_for_removal(&mut candidate[index], track_id) {
                changed = true;
            }
        }
        if changed {
            self.record_history();
            self.segments = candidate;
        }
        Ok(())
    }

    /// Restores a previously removed audio source. Re-enables it when it is not
    /// muted so the restore is audible. One history step.
    pub fn restore_audio_source(
        &mut self,
        segment: usize,
        track_id: u32,
        scope: AudioRemovalScope,
    ) -> Result<()> {
        self.validate_segment_index(segment)?;
        ensure!(
            self.segments[segment]
                .audio_tracks
                .iter()
                .any(|track| track.track_id == track_id),
            "segment {segment} has no audio track {track_id}"
        );
        let path = self.segments[segment].path.clone();
        let indices = match scope {
            AudioRemovalScope::ThisClip => vec![segment],
            AudioRemovalScope::WholeProject => (0..self.segments.len())
                .filter(|&index| self.segments[index].path == path)
                .collect(),
        };

        let mut candidate = self.segments.clone();
        let mut changed = false;
        for index in indices {
            let Some(track) = candidate[index]
                .audio_tracks
                .iter_mut()
                .find(|track| track.track_id == track_id)
            else {
                continue;
            };
            if track.removed {
                track.removed = false;
                changed = true;
            }
            if !track.muted && !track.enabled {
                track.enabled = true;
                changed = true;
            }
        }
        if changed {
            self.record_history();
            self.segments = candidate;
        }
        Ok(())
    }

    /// Restores every removed source of one segment. One history step.
    pub fn restore_all_audio_sources(&mut self, segment: usize) -> Result<()> {
        self.validate_segment_index(segment)?;
        let mut candidate = self.segments.clone();
        let mut changed = false;
        for track in &mut candidate[segment].audio_tracks {
            if track.removed {
                track.removed = false;
                changed = true;
            }
            if !track.muted && !track.enabled {
                track.enabled = true;
                changed = true;
            }
        }
        if changed {
            self.record_history();
            self.segments = candidate;
        }
        Ok(())
    }

    // ---- Independent audio clips and lanes (Round 5 section B) ---------

    fn audio_clip_index(&self, id: u64) -> Result<usize> {
        self.audio_clips
            .iter()
            .position(|clip| clip.id == id)
            .ok_or_else(|| anyhow::anyhow!("audio clip {id} does not exist"))
    }

    fn allocate_audio_clip_id(&self) -> u64 {
        self.next_id(self.audio_clips.iter().map(|clip| clip.id))
    }

    fn allocate_audio_lane_id(&self) -> u32 {
        self.audio_lanes
            .iter()
            .map(|lane| lane.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
            .max(1)
    }

    /// True when placing `[start, end)` on `lane_id` would overlap another clip.
    fn lane_overlaps(&self, lane_id: u32, start: u64, end: u64, ignore: Option<u64>) -> bool {
        self.audio_clips.iter().any(|clip| {
            clip.lane_id == lane_id
                && Some(clip.id) != ignore
                && clip.timeline_start_ms < end
                && start < clip.timeline_end_ms()
        })
    }

    fn first_free_lane(&self, start: u64, end: u64) -> Option<u32> {
        self.audio_lanes
            .iter()
            .find(|lane| !self.lane_overlaps(lane.id, start, end, None))
            .map(|lane| lane.id)
    }

    fn free_lane_named(&self, name: &str, start: u64, end: u64) -> Option<u32> {
        self.audio_lanes
            .iter()
            .find(|lane| lane.name == name && !self.lane_overlaps(lane.id, start, end, None))
            .map(|lane| lane.id)
    }

    /// Adds an independent audio clip covering the whole source at `at_ms`.
    ///
    /// With `lane = None` the first lane with no overlap at that position is
    /// used, or a new lane is created. Returns the new clip ID.
    pub fn add_audio_clip(
        &mut self,
        path: PathBuf,
        stream: Option<u32>,
        source_duration_ms: u64,
        at_ms: u64,
        lane: Option<u32>,
    ) -> Result<u64> {
        ensure!(
            !path.as_os_str().is_empty(),
            "an audio clip needs a source path"
        );
        ensure!(
            source_duration_ms > 0,
            "an audio clip needs a positive source duration"
        );
        let end = at_ms.saturating_add(source_duration_ms);
        let name = audio_clip_name(&path);
        let (lane_id, create_lane) = match lane {
            Some(id) => {
                ensure!(
                    self.audio_lanes.iter().any(|candidate| candidate.id == id),
                    "audio lane {id} does not exist"
                );
                ensure!(
                    !self.lane_overlaps(id, at_ms, end, None),
                    "audio clip would overlap an existing clip on lane {id}"
                );
                (id, false)
            }
            None => match self.first_free_lane(at_ms, end) {
                Some(id) => (id, false),
                None => (self.allocate_audio_lane_id(), true),
            },
        };
        let id = self.allocate_audio_clip_id();
        let clip = AudioClip {
            id,
            lane_id,
            path,
            stream_index: stream,
            timeline_start_ms: at_ms,
            source_start_ms: 0,
            source_end_ms: source_duration_ms,
            source_duration_ms,
            speed: DEFAULT_SPEED,
            gain: 1.0,
            muted: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            name: name.clone(),
            origin: None,
        };
        clip.validate(&format!("audio clip {id}"))?;
        self.record_history();
        if create_lane {
            self.audio_lanes.push(AudioLane {
                id: lane_id,
                name,
                ..AudioLane::default()
            });
        }
        self.audio_clips.push(clip);
        Ok(id)
    }

    /// Moves a clip to a timeline position and lane. Refuses to create an
    /// overlap with another clip on the target lane.
    pub fn move_audio_clip(&mut self, id: u64, timeline_start_ms: u64, lane_id: u32) -> Result<()> {
        let index = self.audio_clip_index(id)?;
        ensure!(
            self.audio_lanes
                .iter()
                .any(|candidate| candidate.id == lane_id),
            "audio lane {lane_id} does not exist"
        );
        let duration = self.audio_clips[index].timeline_duration_ms();
        let end = timeline_start_ms.saturating_add(duration);
        ensure!(
            !self.lane_overlaps(lane_id, timeline_start_ms, end, Some(id)),
            "audio clip {id} would overlap another clip on lane {lane_id}"
        );
        let before = &self.audio_clips[index];
        if before.timeline_start_ms == timeline_start_ms && before.lane_id == lane_id {
            return Ok(());
        }
        self.record_history();
        let clip = &mut self.audio_clips[index];
        clip.timeline_start_ms = timeline_start_ms;
        clip.lane_id = lane_id;
        Ok(())
    }

    /// Trims one source edge of a clip. `ms` is a source timestamp.
    ///
    /// Trimming is non-destructive: the start may be restored to 0 and the end
    /// up to the full probed source duration. The clip's timeline position does
    /// not move, and a trim that would overlap another clip on the lane is
    /// refused.
    pub fn trim_audio_clip(&mut self, id: u64, edge: AudioClipEdge, ms: u64) -> Result<()> {
        let index = self.audio_clip_index(id)?;
        let before = self.audio_clips[index].clone();
        let mut candidate = before.clone();
        match edge {
            AudioClipEdge::Start => {
                ensure!(
                    ms < candidate.source_end_ms,
                    "trim start must be before the clip's source end"
                );
                candidate.source_start_ms = ms;
            }
            AudioClipEdge::End => {
                let full = candidate.full_source_end_ms();
                ensure!(
                    ms > candidate.source_start_ms,
                    "trim end must be after the clip's source start"
                );
                ensure!(
                    ms <= full,
                    "trim end {ms} exceeds the source duration {full}"
                );
                candidate.source_end_ms = ms;
            }
        }
        candidate.validate(&format!("audio clip {id}"))?;
        ensure!(
            !self.lane_overlaps(
                candidate.lane_id,
                candidate.timeline_start_ms,
                candidate.timeline_end_ms(),
                Some(id)
            ),
            "trimming clip {id} would overlap another clip on its lane"
        );
        if candidate == before {
            return Ok(());
        }
        self.record_history();
        self.audio_clips[index] = candidate;
        Ok(())
    }

    /// Splits a clip at an absolute output-timeline position and returns the new
    /// right-hand clip ID. One history step.
    pub fn split_audio_clip(&mut self, id: u64, at_timeline_ms: u64) -> Result<u64> {
        let index = self.audio_clip_index(id)?;
        let before = self.audio_clips[index].clone();
        ensure!(
            at_timeline_ms > before.timeline_start_ms && at_timeline_ms < before.timeline_end_ms(),
            "split position must lie strictly inside audio clip {id}"
        );
        let local = at_timeline_ms.saturating_sub(before.timeline_start_ms);
        let source_cut = before
            .source_start_ms
            .saturating_add(checked_round(local as f64 * before.effective_speed()))
            .min(before.source_end_ms);
        ensure!(
            source_cut > before.source_start_ms && source_cut < before.source_end_ms,
            "split position rounds outside the source range"
        );

        let mut left = before.clone();
        left.source_end_ms = source_cut;
        left.fade_out_ms = 0;
        left.validate(&format!("audio clip {id}"))?;

        let right_id = self.allocate_audio_clip_id();
        let mut right = before.clone();
        right.id = right_id;
        right.source_start_ms = source_cut;
        right.timeline_start_ms = left
            .timeline_start_ms
            .saturating_add(left.timeline_duration_ms());
        right.fade_in_ms = 0;
        right.validate(&format!("audio clip {right_id}"))?;
        ensure!(
            !self.lane_overlaps(
                right.lane_id,
                right.timeline_start_ms,
                right.timeline_end_ms(),
                Some(id)
            ),
            "splitting clip {id} would overlap another clip on its lane"
        );

        self.record_history();
        self.audio_clips[index] = left;
        self.audio_clips.push(right);
        Ok(right_id)
    }

    /// Deletes a clip and prunes lanes that no longer hold any clip.
    pub fn delete_audio_clip(&mut self, id: u64) -> Result<AudioClip> {
        let index = self.audio_clip_index(id)?;
        self.record_history();
        let removed = self.audio_clips.remove(index);
        let kept = self
            .audio_clips
            .iter()
            .map(|clip| clip.lane_id)
            .collect::<HashSet<_>>();
        self.audio_lanes.retain(|lane| kept.contains(&lane.id));
        Ok(removed)
    }

    fn edit_audio_clip<T>(
        &mut self,
        id: u64,
        edit: impl FnOnce(&mut AudioClip) -> Result<T>,
    ) -> Result<T> {
        let index = self.audio_clip_index(id)?;
        let before = self.audio_clips[index].clone();
        let mut candidate = before.clone();
        let result = edit(&mut candidate)?;
        ensure!(
            candidate.id == id,
            "an audio clip edit cannot change its ID"
        );
        ensure!(
            self.audio_lanes
                .iter()
                .any(|lane| lane.id == candidate.lane_id),
            "audio lane {} does not exist",
            candidate.lane_id
        );
        candidate.validate(&format!("audio clip {id}"))?;
        ensure!(
            !self.lane_overlaps(
                candidate.lane_id,
                candidate.timeline_start_ms,
                candidate.timeline_end_ms(),
                Some(id)
            ),
            "audio clip {id} would overlap another clip on its lane"
        );
        if candidate != before {
            self.record_history();
            self.audio_clips[index] = candidate;
        }
        Ok(result)
    }

    fn edit_audio_lane<T>(
        &mut self,
        id: u32,
        edit: impl FnOnce(&mut AudioLane) -> Result<T>,
    ) -> Result<T> {
        let index = self
            .audio_lanes
            .iter()
            .position(|lane| lane.id == id)
            .ok_or_else(|| anyhow::anyhow!("audio lane {id} does not exist"))?;
        let before = self.audio_lanes[index].clone();
        let mut candidate = before.clone();
        let result = edit(&mut candidate)?;
        ensure!(
            candidate.id == id,
            "an audio lane edit cannot change its ID"
        );
        candidate.validate(&format!("audio lane {id}"))?;
        if candidate != before {
            self.record_history();
            self.audio_lanes[index] = candidate;
        }
        Ok(result)
    }

    pub fn set_audio_clip_gain(&mut self, id: u64, gain: f64) -> Result<()> {
        ensure!(
            gain.is_finite() && gain >= 0.0,
            "audio clip gain must be finite and non-negative"
        );
        self.edit_audio_clip(id, |clip| {
            clip.gain = gain;
            Ok(())
        })
    }

    pub fn set_audio_clip_muted(&mut self, id: u64, muted: bool) -> Result<()> {
        self.edit_audio_clip(id, |clip| {
            clip.muted = muted;
            Ok(())
        })
    }

    pub fn set_audio_clip_fades(
        &mut self,
        id: u64,
        fade_in_ms: u64,
        fade_out_ms: u64,
    ) -> Result<()> {
        self.edit_audio_clip(id, |clip| {
            clip.fade_in_ms = fade_in_ms;
            clip.fade_out_ms = fade_out_ms;
            Ok(())
        })
    }

    pub fn set_audio_lane_gain(&mut self, id: u32, gain: f64) -> Result<()> {
        ensure!(
            gain.is_finite() && gain >= 0.0,
            "audio lane gain must be finite and non-negative"
        );
        self.edit_audio_lane(id, |lane| {
            lane.gain = gain;
            Ok(())
        })
    }

    pub fn set_audio_lane_muted(&mut self, id: u32, muted: bool) -> Result<()> {
        self.edit_audio_lane(id, |lane| {
            lane.muted = muted;
            Ok(())
        })
    }

    pub fn set_audio_lane_solo(&mut self, id: u32, solo: bool) -> Result<()> {
        self.edit_audio_lane(id, |lane| {
            lane.solo = solo;
            Ok(())
        })
    }

    /// Associates, replaces or (with `None`) removes the companion microphone
    /// file on every segment that uses `source_path`. One history step.
    ///
    /// This is the manual counterpart to automatic detection: the user picked
    /// the file, so it wins over any existing choice and is stored on each
    /// segment (and therefore in the draft). `companion.origin` should be set
    /// to [`CompanionOrigin::Manual`] by the caller.
    pub fn set_companion_for_source(
        &mut self,
        source_path: &Path,
        companion: Option<CompanionAudio>,
    ) -> Result<()> {
        ensure!(
            self.segments
                .iter()
                .any(|segment| segment.path == source_path),
            "no timeline segment uses {}",
            source_path.display()
        );
        let mut candidate = self.segments.clone();
        let mut changed = false;
        for segment in candidate
            .iter_mut()
            .filter(|segment| segment.path == source_path)
        {
            match &companion {
                Some(companion) => changed |= upsert_companion(segment, companion.clone()),
                None => changed |= remove_companion(segment),
            }
        }
        if changed {
            self.record_history();
            self.segments = candidate;
        }
        Ok(())
    }

    /// Converts a segment's embedded audio track into an independent clip.
    ///
    /// The clip copies the segment's path, source range, speed and timeline
    /// position, and records its origin for a later relink. The embedded track
    /// is then marked removed. One history step.
    pub fn unlink_audio(&mut self, segment: usize, track_id: u32) -> Result<u64> {
        self.validate_segment_index(segment)?;
        let segment_data = self.segments[segment].clone();
        let track = segment_data
            .audio_tracks
            .iter()
            .find(|track| track.track_id == track_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("segment {segment} has no audio track {track_id}"))?;
        let base_timeline_start = self
            .timeline_map()
            .spans
            .iter()
            .find(|span| span.segment_index == segment)
            .map(|span| span.timeline_start_ms)
            .ok_or_else(|| anyhow::anyhow!("segment {segment} has no timeline span"))?;
        let lane_name = if track.name.trim().is_empty() {
            audio_clip_name(&segment_data.path)
        } else {
            track.name.clone()
        };

        // A companion file is its own source: the clip reads that file's first
        // audio stream at a range shifted by the recorder's offset, and any
        // leading silence becomes a later timeline position.
        let (
            path,
            stream_index,
            timeline_start,
            source_start_ms,
            source_end_ms,
            source_duration_ms,
        ) = if let Some(companion) = track.companion.as_ref() {
            ensure!(
                !track.companion_unavailable,
                "the microphone file for this clip is missing"
            );
            let seg_start = i64::try_from(segment_data.start_ms).unwrap_or(i64::MAX);
            let seg_end = i64::try_from(segment_data.end_ms).unwrap_or(i64::MAX);
            let source_start = (seg_start - companion.offset_ms).max(0) as u64;
            let source_end = (seg_end - companion.offset_ms).max(0) as u64;
            let source_end = if companion.duration_ms > 0 {
                source_end.min(companion.duration_ms)
            } else {
                source_end
            };
            ensure!(
                source_end > source_start,
                "the microphone file has no audio inside this clip"
            );
            let leading_ms = (companion.offset_ms - seg_start).max(0) as u64;
            let shifted_start = base_timeline_start.saturating_add(checked_round(
                leading_ms as f64 / segment_data.effective_speed(),
            ));
            (
                companion.path.clone(),
                None,
                shifted_start,
                source_start,
                source_end,
                companion.duration_ms.max(source_end),
            )
        } else {
            (
                segment_data.path.clone(),
                Some(track_id),
                base_timeline_start,
                segment_data.start_ms,
                segment_data.end_ms,
                segment_data.source_duration_ms.max(segment_data.end_ms),
            )
        };
        let source_span = source_end_ms.saturating_sub(source_start_ms);
        let clip_duration = checked_round(source_span as f64 / segment_data.effective_speed());
        let end = timeline_start.saturating_add(clip_duration);

        let (lane_id, create_lane) =
            if let Some(id) = self.free_lane_named(&lane_name, timeline_start, end) {
                (id, false)
            } else if let Some(id) = self.first_free_lane(timeline_start, end) {
                (id, false)
            } else {
                (self.allocate_audio_lane_id(), true)
            };

        let id = self.allocate_audio_clip_id();
        let clip = AudioClip {
            id,
            lane_id,
            path,
            stream_index,
            timeline_start_ms: timeline_start,
            source_start_ms,
            source_end_ms,
            source_duration_ms,
            speed: segment_data.effective_speed(),
            gain: track.gain,
            muted: track.muted,
            fade_in_ms: segment_data.audio_fade_in_ms,
            fade_out_ms: segment_data.audio_fade_out_ms,
            name: lane_name.clone(),
            origin: Some(AudioClipOrigin {
                segment_path: segment_data.path.clone(),
                track_id,
            }),
        };
        clip.validate(&format!("audio clip {id}"))?;

        let mut candidate = self.segments.clone();
        if let Some(track) = candidate[segment]
            .audio_tracks
            .iter_mut()
            .find(|track| track.track_id == track_id)
        {
            track.removed = true;
        }
        Self::switch_segment_to_individual_for_removal(&mut candidate[segment], track_id);

        self.record_history();
        self.segments = candidate;
        if create_lane {
            self.audio_lanes.push(AudioLane {
                id: lane_id,
                name: lane_name,
                ..AudioLane::default()
            });
        }
        self.audio_clips.push(clip);
        Ok(id)
    }

    /// Finds the origin segment when a clip can still be relinked.
    fn relink_target(&self, clip_id: u64) -> Option<usize> {
        let clip = self.audio_clips.iter().find(|clip| clip.id == clip_id)?;
        let origin = clip.origin.as_ref()?;
        let map = self.timeline_map();
        for (index, segment) in self.segments.iter().enumerate() {
            if segment.path != origin.segment_path {
                continue;
            }
            if !segment
                .audio_tracks
                .iter()
                .any(|track| track.track_id == origin.track_id)
            {
                continue;
            }
            let Some(span) = map.spans.iter().find(|span| span.segment_index == index) else {
                continue;
            };
            let aligned =
                if let Some(companion) = segment.companion_audio_for_track(origin.track_id) {
                    // Companion clips name the microphone file, not the video, and
                    // their range is shifted by the recorder's offset.
                    let seg_start = i64::try_from(segment.start_ms).unwrap_or(i64::MAX);
                    let seg_end = i64::try_from(segment.end_ms).unwrap_or(i64::MAX);
                    let source_start = (seg_start - companion.offset_ms).max(0) as u64;
                    let source_end = (seg_end - companion.offset_ms).max(0) as u64;
                    let source_end = if companion.duration_ms > 0 {
                        source_end.min(companion.duration_ms)
                    } else {
                        source_end
                    };
                    let leading_ms = (companion.offset_ms - seg_start).max(0) as u64;
                    let expected_start = span.timeline_start_ms.saturating_add(checked_round(
                        leading_ms as f64 / segment.effective_speed(),
                    ));
                    clip.path == companion.path
                        && clip.stream_index.is_none()
                        && clip.timeline_start_ms == expected_start
                        && clip.source_start_ms == source_start
                        && clip.source_end_ms == source_end
                        && (clip.effective_speed() - segment.effective_speed()).abs() <= 1e-6
                } else {
                    clip.path == segment.path
                        && clip.stream_index == Some(origin.track_id)
                        && clip.timeline_start_ms == span.timeline_start_ms
                        && clip.source_start_ms == segment.start_ms
                        && clip.source_end_ms == segment.end_ms
                        && (clip.effective_speed() - segment.effective_speed()).abs() <= 1e-6
                };
            if aligned {
                return Some(index);
            }
        }
        None
    }

    /// Whether [`Self::relink_audio_clip`] would succeed right now.
    pub fn can_relink_audio(&self, clip_id: u64) -> bool {
        self.relink_target(clip_id).is_some()
    }

    /// Deletes an unlinked clip and restores its embedded source. One history
    /// step. Refused when the origin segment no longer exists or the clip has
    /// moved, trimmed or split away from exact alignment.
    pub fn relink_audio_clip(&mut self, clip_id: u64) -> Result<()> {
        let target = self.relink_target(clip_id).ok_or_else(|| {
            anyhow::anyhow!(
                "audio clip {clip_id} is no longer exactly aligned with its origin segment"
            )
        })?;
        let origin = self
            .audio_clips
            .iter()
            .find(|clip| clip.id == clip_id)
            .and_then(|clip| clip.origin.clone())
            .ok_or_else(|| anyhow::anyhow!("audio clip {clip_id} was not created by unlink"))?;
        let index = self.audio_clip_index(clip_id)?;

        let mut candidate = self.segments.clone();
        if let Some(track) = candidate[target]
            .audio_tracks
            .iter_mut()
            .find(|track| track.track_id == origin.track_id)
        {
            track.removed = false;
            if !track.muted {
                track.enabled = true;
            }
        }

        self.record_history();
        self.segments = candidate;
        self.audio_clips.remove(index);
        let kept = self
            .audio_clips
            .iter()
            .map(|clip| clip.lane_id)
            .collect::<HashSet<_>>();
        self.audio_lanes.retain(|lane| kept.contains(&lane.id));
        Ok(())
    }

    pub fn set_master_gain(&mut self, gain: f64) -> Result<()> {
        ensure!(
            gain.is_finite() && gain >= 0.0,
            "master gain must be finite and non-negative"
        );
        if self.master_gain != gain {
            self.record_history();
            self.master_gain = gain;
        }
        Ok(())
    }

    pub fn set_master_muted(&mut self, muted: bool) {
        if self.master_muted != muted {
            self.record_history();
            self.master_muted = muted;
        }
    }

    /// Adds a text overlay. A zero ID is replaced by the next stable project ID.
    pub fn add_text_overlay(&mut self, mut overlay: TextOverlay) -> Result<u64> {
        if overlay.id == 0 {
            overlay.id = self.next_id(self.overlays.iter().map(|item| item.id));
        }
        ensure!(
            !self.overlays.iter().any(|item| item.id == overlay.id),
            "text overlay ID {} already exists",
            overlay.id
        );
        overlay.validate()?;
        let id = overlay.id;
        self.record_history();
        self.overlays.push(overlay);
        Ok(id)
    }

    pub fn add_overlay(&mut self, overlay: TextOverlay) -> Result<u64> {
        self.add_text_overlay(overlay)
    }

    pub fn edit_text_overlay<T>(
        &mut self,
        id: u64,
        edit: impl FnOnce(&mut TextOverlay) -> Result<T>,
    ) -> Result<T> {
        let index = self
            .overlays
            .iter()
            .position(|overlay| overlay.id == id)
            .ok_or_else(|| anyhow::anyhow!("text overlay {id} does not exist"))?;
        let before = self.overlays[index].clone();
        let mut candidate = before.clone();
        let result = edit(&mut candidate)?;
        ensure!(candidate.id == id, "an overlay edit cannot change its ID");
        candidate.validate()?;
        if candidate != before {
            self.record_history();
            self.overlays[index] = candidate;
        }
        Ok(result)
    }

    pub fn remove_text_overlay(&mut self, id: u64) -> Result<TextOverlay> {
        let index = self
            .overlays
            .iter()
            .position(|overlay| overlay.id == id)
            .ok_or_else(|| anyhow::anyhow!("text overlay {id} does not exist"))?;
        self.record_history();
        Ok(self.overlays.remove(index))
    }

    pub fn remove_overlay(&mut self, id: u64) -> Result<TextOverlay> {
        self.remove_text_overlay(id)
    }

    pub fn active_overlays(&self, timeline_ms: u64) -> Vec<&TextOverlay> {
        self.overlays
            .iter()
            .filter(|overlay| overlay.is_active_at(timeline_ms))
            .collect()
    }

    pub fn add_blur_region(&mut self, mut region: BlurRegion) -> Result<u64> {
        if region.id == 0 {
            region.id = self.next_id(self.blur_regions.iter().map(|item| item.id));
        }
        ensure!(
            !self.blur_regions.iter().any(|item| item.id == region.id),
            "blur region ID {} already exists",
            region.id
        );
        region.validate()?;
        let id = region.id;
        self.record_history();
        self.blur_regions.push(region);
        Ok(id)
    }

    pub fn edit_blur_region<T>(
        &mut self,
        id: u64,
        edit: impl FnOnce(&mut BlurRegion) -> Result<T>,
    ) -> Result<T> {
        let index = self
            .blur_regions
            .iter()
            .position(|region| region.id == id)
            .ok_or_else(|| anyhow::anyhow!("blur region {id} does not exist"))?;
        let before = &self.blur_regions[index];
        let mut candidate = before.clone();
        let result = edit(&mut candidate)?;
        ensure!(candidate.id == id, "a blur edit cannot change its ID");
        candidate.validate()?;
        if candidate != *before {
            self.record_history();
            self.blur_regions[index] = candidate;
        }
        Ok(result)
    }

    pub fn remove_blur_region(&mut self, id: u64) -> Result<BlurRegion> {
        let index = self
            .blur_regions
            .iter()
            .position(|region| region.id == id)
            .ok_or_else(|| anyhow::anyhow!("blur region {id} does not exist"))?;
        self.record_history();
        Ok(self.blur_regions.remove(index))
    }

    pub fn can_undo(&self) -> bool {
        !self.history.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.history.redo.is_empty()
    }

    /// Starts or ends an opt-in pointer gesture for grouped edit history.
    ///
    /// While a gesture is active, the first valid edit records one snapshot and
    /// later valid edits in the same gesture coalesce into that undo step.
    /// Repeated `true` calls preserve the active gesture. Call with `false` after
    /// the pointer is released so the next gesture starts a new undo step.
    pub fn set_history_gesture(&mut self, active: bool) {
        if active {
            if !self.history.gesture_active {
                self.history.gesture_active = true;
                self.history.gesture_started = false;
            }
        } else {
            self.history.gesture_active = false;
            self.history.gesture_started = false;
        }
    }

    /// Restores the previous editing snapshot.
    pub fn undo(&mut self) -> Result<()> {
        let previous = self
            .history
            .undo
            .pop()
            .ok_or_else(|| anyhow::anyhow!("there is no edit to undo"))?;
        let current = self.snapshot();
        self.history.redo.push(current);
        self.restore(previous);
        self.history.gesture_started = false;
        Ok(())
    }

    /// Reapplies the most recently undone editing snapshot.
    pub fn redo(&mut self) -> Result<()> {
        let next = self
            .history
            .redo
            .pop()
            .ok_or_else(|| anyhow::anyhow!("there is no edit to redo"))?;
        let current = self.snapshot();
        self.history.undo.push(current);
        self.restore(next);
        self.history.gesture_started = false;
        Ok(())
    }

    /// Replaces this edit with `fresh` as a single undoable step.
    ///
    /// "Start new edit" uses this to restore the complete, unedited original
    /// recording. One Undo restores the previous edit exactly and Redo applies
    /// the reset again, because the whole replacement shares one snapshot.
    pub fn reset_to(&mut self, fresh: Project) -> Result<()> {
        fresh.validate()?;
        self.record_history();
        self.segments = fresh.segments;
        self.overlays = fresh.overlays;
        self.master_gain = fresh.master_gain;
        self.master_muted = fresh.master_muted;
        self.blur_regions = fresh.blur_regions;
        self.audio_clips = fresh.audio_clips;
        self.audio_lanes = fresh.audio_lanes;
        Ok(())
    }

    /// Restores the whole original recording through [`Project::new`] as one
    /// undoable step.
    pub fn reset_to_full_source(&mut self, path: PathBuf, duration_ms: u64) -> Result<()> {
        self.reset_to(Project::new(path, duration_ms))
    }

    /// Discards transient history, for example after a draft is explicitly saved
    /// as a new baseline.
    pub fn clear_history(&mut self) {
        self.history = ProjectHistory::default();
    }

    fn validate_segment_index(&self, index: usize) -> Result<()> {
        let segment = self
            .segments
            .get(index)
            .ok_or_else(|| anyhow::anyhow!("segment {index} does not exist"))?;
        segment.validate(index)
    }

    fn next_id(&self, ids: impl Iterator<Item = u64>) -> u64 {
        ids.max().unwrap_or(0).saturating_add(1).max(1)
    }

    fn timeline_slices<'a>(
        segments: impl IntoIterator<Item = (usize, &'a Segment)>,
    ) -> Vec<TimelineSlice> {
        let mut timeline_start_ms = 0_u64;
        segments
            .into_iter()
            .map(|(identity, segment)| {
                timeline_start_ms = timeline_start_ms.saturating_add(segment.gap_before_ms);
                let timeline_end_ms =
                    timeline_start_ms.saturating_add(segment.timeline_duration_ms());
                let slice = TimelineSlice {
                    identity,
                    timeline_start_ms,
                    timeline_end_ms,
                    source_start_ms: segment.start_ms,
                    source_end_ms: segment.end_ms,
                    speed: effective_speed(segment.speed),
                    path: segment.path.clone(),
                };
                timeline_start_ms = timeline_end_ms;
                slice
            })
            .collect()
    }

    fn remap_effects_after_timeline_change(
        overlays: &[TextOverlay],
        blur_regions: &[BlurRegion],
        old_slices: &[TimelineSlice],
        segments: &[Segment],
        identities: &[usize],
        duplicate: Option<DuplicateEffectMapping>,
    ) -> (Vec<TextOverlay>, Vec<BlurRegion>) {
        debug_assert_eq!(segments.len(), identities.len());
        let new_slices = Self::timeline_slices(identities.iter().copied().zip(segments));
        let old_duration_ms = old_slices
            .last()
            .map(|slice| slice.timeline_end_ms)
            .unwrap_or(0);
        let new_duration_ms = new_slices
            .last()
            .map(|slice| slice.timeline_end_ms)
            .unwrap_or(0);

        let mut used_overlay_ids = overlays
            .iter()
            .map(|overlay| overlay.id)
            .collect::<HashSet<_>>();
        let mut mapped_overlays = Vec::new();
        for overlay in overlays {
            let ranges = Self::map_effect_interval(
                overlay.start_ms,
                overlay.end_ms,
                old_slices,
                &new_slices,
                old_duration_ms,
                new_duration_ms,
            );
            let original_id_piece = ranges
                .iter()
                .enumerate()
                .min_by_key(|(_, range)| range.content_order_ms)
                .map(|(index, _)| index);
            for (piece_index, range) in ranges.into_iter().enumerate() {
                let mut piece = overlay.clone();
                piece.start_ms = range.start_ms;
                piece.end_ms = range.end_ms;
                if Some(piece_index) != original_id_piece {
                    piece.id = Self::allocate_effect_id(&mut used_overlay_ids);
                }
                mapped_overlays.push(piece);
            }
            if let Some(copy) = Self::copy_effect_interval(
                overlay.start_ms,
                overlay.end_ms,
                old_slices,
                &new_slices,
                duplicate,
            ) {
                let mut piece = overlay.clone();
                piece.id = Self::allocate_effect_id(&mut used_overlay_ids);
                piece.start_ms = copy.0;
                piece.end_ms = copy.1;
                mapped_overlays.push(piece);
            }
        }

        let mut used_blur_ids = blur_regions
            .iter()
            .map(|region| region.id)
            .collect::<HashSet<_>>();
        let mut mapped_blur_regions = Vec::new();
        for region in blur_regions {
            let ranges = Self::map_effect_interval(
                region.start_ms,
                region.end_ms,
                old_slices,
                &new_slices,
                old_duration_ms,
                new_duration_ms,
            );
            let original_id_piece = ranges
                .iter()
                .enumerate()
                .min_by_key(|(_, range)| range.content_order_ms)
                .map(|(index, _)| index);
            for (piece_index, range) in ranges.into_iter().enumerate() {
                let mut piece = region.clone();
                piece.start_ms = range.start_ms;
                piece.end_ms = range.end_ms;
                if Some(piece_index) != original_id_piece {
                    piece.id = Self::allocate_effect_id(&mut used_blur_ids);
                }
                mapped_blur_regions.push(piece);
            }
            if let Some(copy) = Self::copy_effect_interval(
                region.start_ms,
                region.end_ms,
                old_slices,
                &new_slices,
                duplicate,
            ) {
                let mut piece = region.clone();
                piece.id = Self::allocate_effect_id(&mut used_blur_ids);
                piece.start_ms = copy.0;
                piece.end_ms = copy.1;
                mapped_blur_regions.push(piece);
            }
        }

        (mapped_overlays, mapped_blur_regions)
    }

    fn map_effect_interval(
        start_ms: u64,
        end_ms: u64,
        old_slices: &[TimelineSlice],
        new_slices: &[TimelineSlice],
        old_duration_ms: u64,
        new_duration_ms: u64,
    ) -> Vec<MappedEffectRange> {
        if end_ms <= start_ms {
            return Vec::new();
        }

        let mut ranges = Vec::new();
        for old_slice in old_slices {
            let Some(new_slice) = new_slices
                .iter()
                .find(|slice| slice.identity == old_slice.identity)
            else {
                continue;
            };
            if let Some(range) =
                Self::map_interval_through_slice(old_slice, new_slice, start_ms, end_ms)
            {
                ranges.push(MappedEffectRange {
                    start_ms: range.0,
                    end_ms: range.1,
                    content_order_ms: start_ms.max(old_slice.timeline_start_ms),
                });
            }
        }

        if end_ms > old_duration_ms {
            let tail_start_ms = start_ms.max(old_duration_ms);
            let mapped_start_ms =
                Self::shift_timeline_position(tail_start_ms, old_duration_ms, new_duration_ms);
            let mapped_end_ms =
                Self::shift_timeline_position(end_ms, old_duration_ms, new_duration_ms);
            if mapped_end_ms > mapped_start_ms {
                ranges.push(MappedEffectRange {
                    start_ms: mapped_start_ms,
                    end_ms: mapped_end_ms,
                    content_order_ms: tail_start_ms,
                });
            }
        }

        ranges.sort_unstable_by_key(|range| (range.start_ms, range.end_ms));
        let mut merged: Vec<MappedEffectRange> = Vec::with_capacity(ranges.len());
        for range in ranges {
            if let Some(last) = merged.last_mut()
                && range.start_ms <= last.end_ms
            {
                last.end_ms = last.end_ms.max(range.end_ms);
                last.content_order_ms = last.content_order_ms.min(range.content_order_ms);
                continue;
            }
            merged.push(range);
        }
        merged
    }

    fn copy_effect_interval(
        start_ms: u64,
        end_ms: u64,
        old_slices: &[TimelineSlice],
        new_slices: &[TimelineSlice],
        duplicate: Option<DuplicateEffectMapping>,
    ) -> Option<(u64, u64)> {
        let duplicate = duplicate?;
        let old_slice = old_slices
            .iter()
            .find(|slice| slice.identity == duplicate.source_identity)?;
        let new_slice = new_slices
            .iter()
            .find(|slice| slice.identity == duplicate.duplicate_identity)?;
        Self::map_interval_through_slice(old_slice, new_slice, start_ms, end_ms)
    }

    fn map_interval_through_slice(
        old_slice: &TimelineSlice,
        new_slice: &TimelineSlice,
        start_ms: u64,
        end_ms: u64,
    ) -> Option<(u64, u64)> {
        if old_slice.path != new_slice.path {
            return None;
        }
        let start_ms = start_ms.max(old_slice.timeline_start_ms);
        let end_ms = end_ms.min(old_slice.timeline_end_ms);
        if end_ms <= start_ms {
            return None;
        }

        let source_start_ms = Self::timeline_endpoint_to_source(old_slice, start_ms);
        let source_end_ms = Self::timeline_endpoint_to_source(old_slice, end_ms);
        let retained_start_ms = source_start_ms.max(new_slice.source_start_ms);
        let retained_end_ms = source_end_ms.min(new_slice.source_end_ms);
        if retained_end_ms <= retained_start_ms {
            return None;
        }

        let mapped_start_ms = Self::source_endpoint_to_timeline(new_slice, retained_start_ms);
        let mapped_end_ms = Self::source_endpoint_to_timeline(new_slice, retained_end_ms);
        (mapped_end_ms > mapped_start_ms).then_some((mapped_start_ms, mapped_end_ms))
    }

    fn timeline_endpoint_to_source(slice: &TimelineSlice, timeline_ms: u64) -> u64 {
        if timeline_ms <= slice.timeline_start_ms {
            return slice.source_start_ms;
        }
        if timeline_ms >= slice.timeline_end_ms {
            return slice.source_end_ms;
        }
        slice
            .source_start_ms
            .saturating_add(checked_round(
                timeline_ms.saturating_sub(slice.timeline_start_ms) as f64 * slice.speed,
            ))
            .min(slice.source_end_ms)
    }

    fn source_endpoint_to_timeline(slice: &TimelineSlice, source_ms: u64) -> u64 {
        if source_ms <= slice.source_start_ms {
            return slice.timeline_start_ms;
        }
        if source_ms >= slice.source_end_ms {
            return slice.timeline_end_ms;
        }
        slice
            .timeline_start_ms
            .saturating_add(checked_round(
                source_ms.saturating_sub(slice.source_start_ms) as f64 / slice.speed,
            ))
            .min(slice.timeline_end_ms)
    }

    fn shift_timeline_position(value_ms: u64, old_duration_ms: u64, new_duration_ms: u64) -> u64 {
        if new_duration_ms >= old_duration_ms {
            value_ms.saturating_add(new_duration_ms - old_duration_ms)
        } else {
            value_ms.saturating_sub(old_duration_ms - new_duration_ms)
        }
    }

    fn allocate_effect_id(ids: &mut HashSet<u64>) -> u64 {
        let mut candidate = ids
            .iter()
            .copied()
            .max()
            .and_then(|id| id.checked_add(1))
            .unwrap_or(1);
        while !ids.insert(candidate) {
            candidate = candidate.checked_add(1).unwrap_or(1);
        }
        candidate
    }

    fn snapshot(&self) -> ProjectSnapshot {
        ProjectSnapshot {
            segments: self.segments.clone(),
            overlays: self.overlays.clone(),
            master_gain: self.master_gain,
            master_muted: self.master_muted,
            blur_regions: self.blur_regions.clone(),
            audio_clips: self.audio_clips.clone(),
            audio_lanes: self.audio_lanes.clone(),
        }
    }

    fn restore(&mut self, snapshot: ProjectSnapshot) {
        self.segments = snapshot.segments;
        self.overlays = snapshot.overlays;
        self.master_gain = snapshot.master_gain;
        self.master_muted = snapshot.master_muted;
        self.blur_regions = snapshot.blur_regions;
        self.audio_clips = snapshot.audio_clips;
        self.audio_lanes = snapshot.audio_lanes;
    }

    fn record_history(&mut self) {
        if self.history.gesture_active {
            if self.history.gesture_started {
                return;
            }
            self.history.gesture_started = true;
        }

        self.history.undo.push(self.snapshot());
        if self.history.undo.len() > DEFAULT_HISTORY_LIMIT {
            self.history.undo.remove(0);
        }
        self.history.redo.clear();
    }
}

#[derive(Debug, Clone, PartialEq)]
struct ProjectSnapshot {
    segments: Vec<Segment>,
    overlays: Vec<TextOverlay>,
    master_gain: f64,
    master_muted: bool,
    blur_regions: Vec<BlurRegion>,
    audio_clips: Vec<AudioClip>,
    audio_lanes: Vec<AudioLane>,
}

#[derive(Debug, Clone, Default)]
struct ProjectHistory {
    undo: Vec<ProjectSnapshot>,
    redo: Vec<ProjectSnapshot>,
    gesture_active: bool,
    gesture_started: bool,
}

#[derive(Debug, Clone)]
struct TimelineSlice {
    identity: usize,
    timeline_start_ms: u64,
    timeline_end_ms: u64,
    source_start_ms: u64,
    source_end_ms: u64,
    speed: f64,
    path: PathBuf,
}

#[derive(Debug, Clone)]
struct MappedEffectRange {
    start_ms: u64,
    end_ms: u64,
    /// Earliest old-timeline position covered by this mapped range.
    content_order_ms: u64,
}

#[derive(Debug, Clone, Copy)]
struct DuplicateEffectMapping {
    source_identity: usize,
    duplicate_identity: usize,
}

/// A source interval placed on the concatenated output timeline.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TimelineSpan {
    pub segment_index: usize,
    pub timeline_start_ms: u64,
    pub timeline_end_ms: u64,
    pub source_start_ms: u64,
    pub source_end_ms: u64,
    pub source_duration_ms: u64,
    pub speed: f64,
}

impl TimelineSpan {
    pub fn timeline_duration_ms(&self) -> u64 {
        self.timeline_end_ms.saturating_sub(self.timeline_start_ms)
    }

    pub fn source_to_timeline(&self, source_ms: u64) -> u64 {
        let source_ms = source_ms.clamp(self.source_start_ms, self.source_end_ms);
        self.timeline_start_ms.saturating_add(checked_round(
            source_ms.saturating_sub(self.source_start_ms) as f64 / effective_speed(self.speed),
        ))
    }

    pub fn timeline_to_source(&self, timeline_ms: u64) -> u64 {
        let local_ms = timeline_ms
            .clamp(self.timeline_start_ms, self.timeline_end_ms)
            .saturating_sub(self.timeline_start_ms);
        self.source_start_ms
            .saturating_add(checked_round(local_ms as f64 * effective_speed(self.speed)))
            .min(self.source_end_ms)
    }
}

/// A resolved source position for a global output timestamp.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TimelinePosition {
    pub segment_index: usize,
    pub source_ms: u64,
    /// Offset from the beginning of the selected segment on the output timeline.
    pub local_timeline_ms: u64,
}

/// Reusable output-to-source mapping for playback, scrubbing, and export.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TimelineMap {
    pub duration_ms: u64,
    pub spans: Vec<TimelineSpan>,
}

impl TimelineMap {
    pub fn timeline_to_source(&self, timeline_ms: u64) -> Option<TimelinePosition> {
        if self.spans.is_empty() || timeline_ms > self.duration_ms {
            return None;
        }

        for (position, span) in self.spans.iter().enumerate() {
            // Time before a span is either a leading gap or a gap left by a
            // trimmed predecessor; it has no source frame.
            if timeline_ms < span.timeline_start_ms {
                return None;
            }
            let is_last = position + 1 == self.spans.len();
            if timeline_ms < span.timeline_end_ms
                || (is_last && timeline_ms <= span.timeline_end_ms)
            {
                return Some(TimelinePosition {
                    segment_index: span.segment_index,
                    source_ms: span.timeline_to_source(timeline_ms),
                    local_timeline_ms: timeline_ms.saturating_sub(span.timeline_start_ms),
                });
            }
        }
        None
    }

    /// Empty timeline interval containing `timeline_ms`, as `(start, end)`.
    ///
    /// Playback shows black and silence across this interval. A timestamp that
    /// lands exactly on a section edge is not a gap; only strictly inside one.
    pub fn gap_at(&self, timeline_ms: u64) -> Option<(u64, u64)> {
        if self.spans.is_empty() || timeline_ms >= self.duration_ms {
            return None;
        }
        let mut cursor = 0_u64;
        for span in &self.spans {
            if timeline_ms < span.timeline_start_ms {
                return (timeline_ms >= cursor && span.timeline_start_ms > cursor)
                    .then_some((cursor, span.timeline_start_ms));
            }
            if timeline_ms < span.timeline_end_ms {
                return None;
            }
            cursor = span.timeline_end_ms;
        }
        None
    }

    pub fn is_gap_at(&self, timeline_ms: u64) -> bool {
        self.gap_at(timeline_ms).is_some()
    }

    pub fn source_to_timeline(&self, segment_index: usize, source_ms: u64) -> Option<u64> {
        self.spans
            .iter()
            .find(|span| {
                span.segment_index == segment_index
                    && (span.source_start_ms..=span.source_end_ms).contains(&source_ms)
            })
            .map(|span| span.source_to_timeline(source_ms))
    }

    pub fn frame_at(&self, timeline_ms: u64, fps: f64) -> Result<u64> {
        ensure!(
            timeline_ms <= self.duration_ms,
            "timeline position lies outside the mapped project"
        );
        milliseconds_to_frames(timeline_ms, fps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouped_ripple_delete_uses_one_undo_step() {
        let mut project = Project::new(path("first"), 1_000);
        project.append_segment(path("middle"), 2_000).unwrap();
        project.append_segment(path("last"), 1_000).unwrap();
        let original = project.segments.clone();
        assert!(project.delete_segments(&[0, 3]).is_err());
        assert_eq!(project.segments, original);
        project.delete_segments(&[2, 0, 2]).unwrap();
        assert_eq!(project.segments, vec![original[1].clone()]);
        project.undo().unwrap();
        assert_eq!(project.segments, original);
    }

    fn path(name: &str) -> PathBuf {
        PathBuf::from(format!("fixtures/{name}.mp4"))
    }

    fn companion_file(name: &str, offset_ms: i64, duration_ms: u64) -> CompanionAudio {
        CompanionAudio {
            path: PathBuf::from(format!("fixtures/{name}.m4a")),
            offset_ms,
            duration_ms,
            file_size: 1,
            modified_ns: 1,
            ..CompanionAudio::default()
        }
    }

    #[test]
    fn blur_region_edits_are_validated_and_undoable() {
        let mut project = Project::new(path("clip"), 4_000);
        let id = project
            .add_blur_region(BlurRegion {
                start_ms: 0,
                end_ms: 1_000,
                ..BlurRegion::default()
            })
            .unwrap();
        let before = project.blur_regions[0].clone();
        project
            .edit_blur_region(id, |region| {
                region.x = 0.1;
                region.end_ms = 2_000;
                Ok(())
            })
            .unwrap();
        assert_eq!(project.blur_regions[0].x, 0.1);
        assert!(
            project
                .edit_blur_region(id, |region| {
                    region.width = 2.0;
                    Ok(())
                })
                .is_err()
        );
        assert!(project.blur_regions[0].width < 1.0);
        project.undo().unwrap();
        assert_eq!(project.blur_regions[0], before);
    }

    #[test]
    fn new_project_is_full_source_and_serde_round_trips() {
        let project = Project::new(path("first"), 12_500);
        assert_eq!(project.duration_ms(), 12_500);
        assert_eq!(project.segments[0].start_ms, 0);
        assert_eq!(project.segments[0].end_ms, 12_500);
        assert_eq!(project.master_gain, 1.0);

        let json = serde_json::to_string(&project).unwrap();
        assert!(!json.contains("history"));
        let restored: Project = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, project);
        assert!(!restored.can_undo());
        assert!(!restored.can_redo());
    }

    #[test]
    fn reset_to_full_source_clears_every_edit_and_undoes_once() {
        let source = path("primary");
        let mut project = Project::new(source.clone(), 10_000);
        project.split_segment(0, 4_000).unwrap();
        project
            .edit_segment(0, |segment| {
                segment.gap_before_ms = 500;
                segment.start_ms = 100;
                segment.end_ms = 3_900;
                segment.speed = 2.0;
                segment.transform.fit = FitMode::Fill;
                segment.transform.crop.left = 0.1;
                segment.filters.brightness = 0.2;
                segment.audio_tracks = vec![AudioTrackSettings {
                    track_id: 1,
                    gain: 0.4,
                    muted: true,
                    ..AudioTrackSettings::default()
                }];
                segment.audio_mode = Some(AudioMode::Individual);
                segment.audio_fade_in_ms = 100;
                Ok(())
            })
            .unwrap();
        project
            .add_text_overlay(TextOverlay::new("Title", 0, 1_000))
            .unwrap();
        project
            .add_blur_region(BlurRegion {
                start_ms: 0,
                end_ms: 500,
                ..BlurRegion::default()
            })
            .unwrap();
        project.master_gain = 0.5;
        project.master_muted = true;

        let edited = project.clone();
        project
            .reset_to_full_source(source.clone(), 10_000)
            .unwrap();

        assert_eq!(project.duration_ms(), 10_000);
        assert_eq!(project.segments.len(), 1);
        let segment = &project.segments[0];
        assert_eq!(segment.path, source);
        assert_eq!((segment.start_ms, segment.end_ms), (0, 10_000));
        assert_eq!(segment.gap_before_ms, 0);
        assert_eq!(segment.speed, DEFAULT_SPEED);
        assert_eq!(segment.transform, Transform::default());
        assert_eq!(segment.filters, VideoFilters::default());
        assert!(segment.audio_tracks.is_empty());
        assert_eq!(segment.audio_mode, None);
        assert_eq!(segment.audio_fade_in_ms, 0);
        assert!(project.overlays.is_empty());
        assert!(project.blur_regions.is_empty());
        assert_eq!(project.master_gain, DEFAULT_MASTER_GAIN);
        assert!(!project.master_muted);

        project.undo().unwrap();
        assert_eq!(project, edited);
        assert!(project.can_redo());
        project.redo().unwrap();
        assert_eq!(project.duration_ms(), 10_000);
        assert_eq!(project.segments.len(), 1);
        assert!(project.overlays.is_empty());
    }

    #[test]
    fn reset_to_full_source_keeps_only_the_primary_recording() {
        let primary = path("primary");
        let mut project = Project::new(primary.clone(), 6_000);
        project.append_segment(path("guest"), 4_000).unwrap();
        project.split_segment(0, 2_000).unwrap();
        let edited = project.clone();
        assert_eq!(project.segments.len(), 3);

        project
            .reset_to_full_source(primary.clone(), 6_000)
            .unwrap();
        assert_eq!(project.segments.len(), 1);
        assert_eq!(project.segments[0].path, primary);
        assert_eq!(project.duration_ms(), 6_000);

        project.undo().unwrap();
        assert_eq!(project, edited);
        assert_eq!(project.segments.len(), 3);
        project.redo().unwrap();
        assert_eq!(project.segments.len(), 1);
        assert_eq!(project.segments[0].path, primary);
    }

    #[test]
    fn serde_defaults_accept_missing_panel_fields() {
        let json = r#"{
            "segments": [{"path":"fixtures/old.mp4","start_ms":0,"end_ms":1000}],
            "overlays": [],
            "master_gain": 0.75
        }"#;
        let project: Project = serde_json::from_str(json).unwrap();
        assert_eq!(project.segments[0].speed, 1.0);
        assert_eq!(project.segments[0].transform.fit, FitMode::Fit);
        assert_eq!(project.segments[0].filters.contrast, 1.0);
        assert!(!project.master_muted);

        let overlay: TextOverlay =
            serde_json::from_str(r#"{"id":1,"text":"legacy","start_ms":0,"end_ms":500}"#).unwrap();
        assert!(!overlay.bold);
        assert!(!overlay.italic);
        overlay.validate().unwrap();
    }

    #[test]
    fn frame_and_millisecond_helpers_handle_fractional_rates() {
        assert_eq!(milliseconds_to_frames(1_000, 60.0).unwrap(), 60);
        assert_eq!(frames_to_milliseconds(60, 60.0).unwrap(), 1_000);
        assert_eq!(frames_to_milliseconds(30, 29.97).unwrap(), 1_001);
        assert_eq!(snap_milliseconds_to_frame(1_016, 30.0).unwrap(), 1_000);
        assert_eq!(snap_milliseconds_to_frame(1_017, 30.0).unwrap(), 1_033);
        assert!(frames_to_milliseconds(1, 0.0).is_err());
    }
    #[test]
    fn dip_to_black_is_one_undoable_edit_without_overlapping_segments() {
        let mut project = Project::new(path("first"), 2_000);
        project.append(path("second"), 2_000).unwrap();
        project.set_dip_to_black(0, 250).unwrap();
        assert_eq!(project.duration_ms(), 4_000);
        assert_eq!(project.segments[0].video_fade_out_ms, 250);
        assert_eq!(project.segments[1].video_fade_in_ms, 250);
        assert!(project.set_dip_to_black(1, 250).is_err());
        project.undo().unwrap();
        assert_eq!(project.segments[0].video_fade_out_ms, 0);
        assert_eq!(project.segments[1].video_fade_in_ms, 0);
    }

    #[test]
    fn playback_speed_changes_output_duration_and_mapping() {
        let mut project = Project::new(path("speed"), 4_000);
        project.set_segment_speed(0, 2.0).unwrap();
        assert_eq!(project.duration_ms(), 2_000);

        let map = project.timeline_map();
        let middle = map.timeline_to_source(500).unwrap();
        assert_eq!(middle.segment_index, 0);
        assert_eq!(middle.source_ms, 1_000);
        assert_eq!(middle.local_timeline_ms, 500);
        assert_eq!(map.source_to_timeline(0, 3_000), Some(1_500));
        assert_eq!(map.timeline_to_source(2_000).unwrap().source_ms, 4_000);
        assert!(map.timeline_to_source(2_001).is_none());
    }

    #[test]
    fn clip_speed_presets_normalize_and_format() {
        for preset in SPEED_PRESETS {
            assert!(speed_is_preset(preset));
            assert_eq!(normalize_speed(preset), preset);
            assert_eq!(normalize_speed(normalize_speed(preset)), preset);
        }
        assert_eq!(normalize_speed(2.0 + 1e-9), 2.0);
        assert!(speed_is_preset(normalize_speed(1.25)));
        // 0.24 is below the UI range and snaps up to the 0.25 floor.
        assert_eq!(normalize_speed(0.24), 0.25);
        // Custom values snap to 0.05 steps.
        assert_eq!(normalize_speed(0.32), 0.30);
        assert_eq!(normalize_speed(1.37), 1.35);
        // Above the range clamps to the 4x ceiling.
        assert_eq!(normalize_speed(4.3), 4.0);
        assert!(!speed_is_preset(1.1));
        assert_eq!(format_speed(1.0), "1x");
        assert_eq!(format_speed(0.25), "0.25x");
        assert_eq!(format_speed(1.25), "1.25x");
        assert_eq!(format_speed(2.0), "2x");
        assert_eq!(format_speed(4.0), "4x");
    }

    #[test]
    fn timeline_mapping_round_trips_at_speed_presets() {
        for speed in [0.25, 0.75, 1.25, 4.0] {
            let mut project = Project::new(path("map-speed"), 4_000);
            project.set_segment_speed(0, speed).unwrap();
            let expected_duration = (4_000.0 / speed).round() as u64;
            assert_eq!(project.duration_ms(), expected_duration, "speed {speed}");

            let map = project.timeline_map();
            let mid_timeline = expected_duration / 2;
            let position = map.timeline_to_source(mid_timeline).unwrap();
            let expected_source = (mid_timeline as f64 * speed).round() as u64;
            assert!(
                (position.source_ms as i64 - expected_source as i64).abs() <= 1,
                "speed {speed}: {} versus {expected_source}",
                position.source_ms
            );
            let back = map.source_to_timeline(0, position.source_ms).unwrap();
            assert!(
                (back as i64 - mid_timeline as i64).abs() <= 1,
                "speed {speed}: {back} versus {mid_timeline}"
            );
            assert_eq!(map.timeline_to_source(0).unwrap().source_ms, 0);
            assert_eq!(
                map.timeline_to_source(project.duration_ms())
                    .unwrap()
                    .source_ms,
                4_000
            );
        }
    }

    #[test]
    fn trimming_at_non_unit_speed_updates_duration_and_mapping() {
        let mut project = Project::new(path("trim-speed"), 4_000);
        project.set_segment_speed(0, 2.0).unwrap();
        assert_eq!(project.duration_ms(), 2_000);

        project
            .edit_segment(0, |segment| {
                segment.start_ms = 1_000;
                Ok(())
            })
            .unwrap();
        assert_eq!(project.duration_ms(), 1_500);
        let map = project.timeline_map();
        assert_eq!(map.timeline_to_source(0).unwrap().source_ms, 1_000);
        assert_eq!(map.timeline_to_source(750).unwrap().source_ms, 2_500);
        assert_eq!(map.source_to_timeline(0, 1_000), Some(0));
        assert_eq!(map.source_to_timeline(0, 2_500), Some(750));

        project
            .edit_segment(0, |segment| {
                segment.end_ms = 3_500;
                Ok(())
            })
            .unwrap();
        assert_eq!(project.duration_ms(), 1_250);
        assert_eq!(
            project
                .timeline_map()
                .timeline_to_source(1_250)
                .unwrap()
                .source_ms,
            3_500
        );
    }

    #[test]
    fn split_at_non_unit_speed_keeps_speed_and_duration_and_rejoins() {
        for speed in [0.5, 2.0] {
            let mut project = Project::new(path("split-speed"), 4_000);
            project.set_segment_speed(0, speed).unwrap();
            let total = project.duration_ms();
            project.split_at_timeline_ms(total / 2).unwrap();
            assert_eq!(project.segments.len(), 2);
            assert_eq!(project.segments[0].speed, speed);
            assert_eq!(project.segments[1].speed, speed);
            assert_eq!(project.duration_ms(), total);

            assert_eq!(project.join_segments(&[0, 1]).unwrap(), 0);
            assert_eq!(project.segments.len(), 1);
            assert_eq!(project.segments[0].speed, speed);
            assert_eq!(project.duration_ms(), total);
        }
    }

    #[test]
    fn join_refuses_different_clip_speeds_with_reason() {
        let mut project = Project::new(path("join-speed"), 4_000);
        project.split_at_timeline_ms(2_000).unwrap();
        project.set_segment_speed(1, 1.25).unwrap();
        let error = project.validate_join(&[0, 1]).unwrap_err().to_string();
        assert!(
            error.contains("play at different speeds"),
            "unexpected join error: {error}"
        );

        project.set_segment_speed(0, 1.25).unwrap();
        project.validate_join(&[0, 1]).unwrap();
        assert_eq!(project.join_segments(&[0, 1]).unwrap(), 0);
        assert_eq!(project.duration_ms(), 3_200);
    }

    #[test]
    fn speed_edit_is_one_undo_step_and_remaps_effects() {
        let mut project = Project::new(path("undo-speed"), 4_000);
        project
            .add_text_overlay(TextOverlay::new("caption", 0, 2_000))
            .unwrap();
        project.capture_test_baseline();
        let before_overlays = project.overlays.clone();

        project.set_segment_speed(0, 2.0).unwrap();
        assert_eq!(project.duration_ms(), 2_000);
        assert_eq!(project.overlays[0].start_ms, 0);
        assert_eq!(project.overlays[0].end_ms, 1_000);

        project.undo().unwrap();
        assert_eq!(project.duration_ms(), 4_000);
        assert_eq!(project.overlays, before_overlays);

        project.redo().unwrap();
        assert_eq!(project.duration_ms(), 2_000);
        assert_eq!(project.overlays[0].end_ms, 1_000);
    }

    #[test]
    fn serde_round_trips_non_unit_speed() {
        let mut project = Project::new(path("serde-speed"), 3_000);
        project.set_segment_speed(0, 2.0).unwrap();
        let json = serde_json::to_string(&project).unwrap();
        let restored: Project = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.segments[0].speed, 2.0);
        assert_eq!(restored.duration_ms(), 1_500);
    }

    #[test]
    fn split_preserves_source_and_avoids_duplicate_outer_fades() {
        let mut project = Project::new(path("split"), 10_000);
        project
            .add_text_overlay(TextOverlay::new("crosses cut", 3_000, 5_000))
            .unwrap();
        project
            .edit_segment(0, |segment| {
                segment.video_fade_in_ms = 500;
                segment.video_fade_out_ms = 500;
                segment.audio_fade_in_ms = 250;
                segment.audio_fade_out_ms = 250;
                Ok(())
            })
            .unwrap();
        project.capture_test_baseline();

        let right_index = project.split_at_timeline_ms(4_000).unwrap();
        assert_eq!(right_index, 1);
        assert_eq!(project.segments.len(), 2);
        assert_eq!(project.segments[0].end_ms, 4_000);
        assert_eq!(project.segments[1].start_ms, 4_000);
        assert_eq!(project.segments[0].video_fade_in_ms, 500);
        assert_eq!(project.segments[0].video_fade_out_ms, 0);
        assert_eq!(project.segments[1].video_fade_in_ms, 0);
        assert_eq!(project.segments[1].video_fade_out_ms, 500);
        assert_eq!(project.duration_ms(), 10_000);
        assert_eq!(
            project.overlays,
            vec![TextOverlay {
                id: 1,
                text: "crosses cut".to_owned(),
                start_ms: 3_000,
                end_ms: 5_000,
                ..TextOverlay::default()
            }]
        );

        project.undo().unwrap();
        assert_eq!(project.segments.len(), 1);
        assert!(project.can_redo());
        project.redo().unwrap();
        assert_eq!(project.segments.len(), 2);
        assert_eq!(project.overlays[0].start_ms, 3_000);
        assert_eq!(project.overlays[0].end_ms, 5_000);
    }

    #[test]
    fn joining_multiple_splits_preserves_effects_and_uses_one_undo_step() {
        let mut project = Project::new(path("join-all"), 10_000);
        project
            .edit_segment(0, |segment| {
                segment.audio_fade_in_ms = 250;
                segment.audio_fade_out_ms = 500;
                segment.video_fade_in_ms = 300;
                segment.video_fade_out_ms = 700;
                segment.filters.brightness = 0.1;
                Ok(())
            })
            .unwrap();
        let original_segment = project.segments[0].clone();
        project
            .add_text_overlay(TextOverlay::new("crosses every cut", 1_500, 8_500))
            .unwrap();
        project
            .add_blur_region(BlurRegion {
                start_ms: 2_000,
                end_ms: 9_000,
                ..BlurRegion::default()
            })
            .unwrap();

        project.split_at_timeline_ms(2_500).unwrap();
        project.split_at_timeline_ms(6_500).unwrap();
        assert_eq!(project.segments.len(), 3);
        let split_segments = project.segments.clone();
        let split_overlays = project.overlays.clone();
        let split_blur_regions = project.blur_regions.clone();

        let joined_index = project.join_segments(&[2, 0, 1]).unwrap();

        assert_eq!(joined_index, 0);
        assert_eq!(project.segments, vec![original_segment]);
        assert_eq!(project.overlays, split_overlays);
        assert_eq!(project.blur_regions, split_blur_regions);
        assert_eq!(project.duration_ms(), 10_000);
        assert_eq!(project.timeline_position(2_500).unwrap().source_ms, 2_500);
        assert_eq!(project.timeline_position(6_500).unwrap().source_ms, 6_500);
        project.validate().unwrap();

        project.undo().unwrap();
        assert_eq!(project.segments, split_segments);
        assert_eq!(project.overlays, split_overlays);
        assert_eq!(project.blur_regions, split_blur_regions);
        assert!(project.can_redo());

        project.redo().unwrap();
        assert_eq!(project.segments.len(), 1);
        assert_eq!(project.overlays, split_overlays);
        assert_eq!(project.blur_regions, split_blur_regions);
    }

    #[test]
    fn joining_a_compatible_subset_leaves_other_cuts_intact() {
        let mut project = Project::new(path("join-subset"), 9_000);
        project.split_at_timeline_ms(3_000).unwrap();
        project.split_at_timeline_ms(6_000).unwrap();
        project
            .add_text_overlay(TextOverlay::new("unchanged", 2_000, 8_000))
            .unwrap();
        let overlays = project.overlays.clone();

        assert_eq!(project.join_segments(&[1, 2]).unwrap(), 1);
        assert_eq!(project.segments.len(), 2);
        assert_eq!(project.segments[0].start_ms, 0);
        assert_eq!(project.segments[0].end_ms, 3_000);
        assert_eq!(project.segments[1].start_ms, 3_000);
        assert_eq!(project.segments[1].end_ms, 9_000);
        assert_eq!(project.overlays, overlays);
        assert_eq!(project.duration_ms(), 9_000);

        project.undo().unwrap();
        assert_eq!(project.segments.len(), 3);
        assert_eq!(project.join_segments(&[0, 1]).unwrap(), 0);
        assert_eq!(project.segments.len(), 2);
        assert_eq!(project.segments[0].start_ms, 0);
        assert_eq!(project.segments[0].end_ms, 6_000);
        assert_eq!(project.segments[1].start_ms, 6_000);
        assert_eq!(project.segments[1].end_ms, 9_000);
        assert_eq!(project.overlays, overlays);
        project.validate().unwrap();
    }

    #[test]
    fn join_rejects_gaps_non_contiguous_selection_and_inner_fades_without_history() {
        let mut project = Project::new(path("join-reject"), 9_000);
        project.split_at_timeline_ms(3_000).unwrap();
        project.split_at_timeline_ms(6_000).unwrap();
        let split_segments = project.segments.clone();

        assert!(project.join_segments(&[0, 2]).is_err());
        assert_eq!(project.segments, split_segments);
        assert!(project.join_segments(&[1]).is_err());
        assert_eq!(project.segments, split_segments);

        project
            .edit_segment(0, |segment| {
                segment.end_ms = 2_500;
                Ok(())
            })
            .unwrap();
        let gapped_segments = project.segments.clone();
        let error = project.join_segments(&[0, 1]).unwrap_err();
        assert!(error.to_string().contains("footage was removed"));
        assert_eq!(project.segments, gapped_segments);

        project.undo().unwrap();
        assert_eq!(project.segments, split_segments);
        project.set_dip_to_black(0, 100).unwrap();
        let faded_segments = project.segments.clone();
        let error = project.join_segments(&[0, 1]).unwrap_err();
        assert!(error.to_string().contains("inner fades"));
        assert_eq!(project.segments, faded_segments);

        project.undo().unwrap();
        assert_eq!(project.segments, split_segments);
        project.undo().unwrap();
        assert_eq!(project.segments.len(), 2);
    }

    #[test]
    fn join_rejects_differing_clip_decisions_and_leaves_history_untouched() {
        let mut project = Project::new(path("join-properties"), 4_000);
        project.split_at_timeline_ms(2_000).unwrap();
        project
            .edit_segment(1, |segment| {
                segment.transform.crop.left = 0.1;
                segment.filters.contrast = 1.2;
                segment.audio_tracks.push(AudioTrackSettings {
                    track_id: 2,
                    name: "Audio 2".to_owned(),
                    ..AudioTrackSettings::default()
                });
                Ok(())
            })
            .unwrap();
        let edited_segments = project.segments.clone();

        assert!(project.join_segments(&[0, 1]).is_err());
        assert_eq!(project.segments, edited_segments);

        project.undo().unwrap();
        assert_eq!(project.segments.len(), 2);
        assert_eq!(project.segments[1].transform.crop.left, 0.0);
        assert_eq!(project.segments[1].filters.contrast, 1.0);
        assert!(project.segments[1].audio_tracks.is_empty());

        project.undo().unwrap();
        assert_eq!(project.segments.len(), 1);
        assert!(!project.can_undo());
    }

    #[test]
    fn leading_trim_remaps_effects_from_retained_source_frames() {
        let mut project = Project::new(path("lead-one"), 1_000);
        project.append(path("lead-two"), 1_000).unwrap();
        project.append(path("lead-three"), 1_000).unwrap();
        project
            .add_text_overlay(TextOverlay::new("removed", 100, 200))
            .unwrap();
        project
            .add_text_overlay(TextOverlay::new("retained", 300, 750))
            .unwrap();
        project
            .add_text_overlay(TextOverlay::new("crossing", 900, 1_200))
            .unwrap();
        project
            .add_blur_region(BlurRegion {
                start_ms: 200,
                end_ms: 350,
                ..BlurRegion::default()
            })
            .unwrap();
        project
            .add_blur_region(BlurRegion {
                start_ms: 1_500,
                end_ms: 1_800,
                ..BlurRegion::default()
            })
            .unwrap();
        project.capture_test_baseline();

        project
            .edit_segment(0, |segment| {
                segment.start_ms = 250;
                Ok(())
            })
            .unwrap();

        assert_eq!(project.duration_ms(), 2_750);
        assert_eq!(
            project
                .overlays
                .iter()
                .map(|overlay| (overlay.id, overlay.start_ms, overlay.end_ms))
                .collect::<Vec<_>>(),
            vec![(2, 50, 500), (3, 650, 950)]
        );
        assert_eq!(
            project
                .blur_regions
                .iter()
                .map(|region| (region.id, region.start_ms, region.end_ms))
                .collect::<Vec<_>>(),
            vec![(1, 0, 100), (2, 1_250, 1_550)]
        );
        project.validate().unwrap();

        project.undo().unwrap();
        assert_eq!(project.segments[0].start_ms, 0);
        assert_eq!(project.overlays.len(), 3);
        assert_eq!(project.overlays[2].start_ms, 900);
        assert_eq!(project.overlays[2].end_ms, 1_200);
        assert!(!project.can_undo());
    }

    #[test]
    fn reorder_moves_straddling_effect_pieces_with_their_footage() {
        let mut project = Project::new(path("reorder-a"), 1_000);
        project.append(path("reorder-b"), 1_000).unwrap();
        project.append(path("reorder-c"), 1_000).unwrap();
        project
            .add_text_overlay(TextOverlay::new("straddles A and B", 500, 1_500))
            .unwrap();
        project
            .add_text_overlay(TextOverlay::new("starts with B", 1_000, 1_100))
            .unwrap();
        project
            .add_blur_region(BlurRegion {
                start_ms: 900,
                end_ms: 2_100,
                ..BlurRegion::default()
            })
            .unwrap();
        project.capture_test_baseline();

        project.reorder_segment(1, 2).unwrap();

        assert_eq!(
            project
                .segments
                .iter()
                .map(|segment| segment.path.clone())
                .collect::<Vec<_>>(),
            vec![path("reorder-a"), path("reorder-c"), path("reorder-b")]
        );
        assert_eq!(
            project
                .overlays
                .iter()
                .map(|overlay| (overlay.id, overlay.start_ms, overlay.end_ms))
                .collect::<Vec<_>>(),
            vec![(1, 500, 1_000), (3, 2_000, 2_500), (2, 2_000, 2_100)]
        );
        assert_eq!(
            project
                .blur_regions
                .iter()
                .map(|region| (region.id, region.start_ms, region.end_ms))
                .collect::<Vec<_>>(),
            vec![(1, 900, 1_100), (2, 2_000, 3_000)]
        );
        let overlay_ids = project
            .overlays
            .iter()
            .map(|overlay| overlay.id)
            .collect::<HashSet<_>>();
        assert_eq!(overlay_ids.len(), project.overlays.len());
        let blur_ids = project
            .blur_regions
            .iter()
            .map(|region| region.id)
            .collect::<HashSet<_>>();
        assert_eq!(blur_ids.len(), project.blur_regions.len());
        project.validate().unwrap();

        project.undo().unwrap();
        assert_eq!(project.overlays.len(), 2);
        assert_eq!(project.overlays[0].start_ms, 500);
        assert_eq!(project.overlays[0].end_ms, 1_500);
        assert_eq!(project.blur_regions.len(), 1);
        assert!(!project.can_undo());
    }

    #[test]
    fn reordered_split_effect_keeps_its_original_id_on_the_start_fragment() {
        let mut project = Project::new(path("stable-id-a"), 1_000);
        project.append(path("stable-id-b"), 1_000).unwrap();
        project
            .add_text_overlay(TextOverlay {
                id: 7,
                text: "spans both".to_owned(),
                start_ms: 500,
                end_ms: 1_500,
                ..TextOverlay::default()
            })
            .unwrap();
        project.capture_test_baseline();

        project.reorder_segment(0, 1).unwrap();

        assert_eq!(
            project
                .overlays
                .iter()
                .map(|overlay| (overlay.id, overlay.start_ms, overlay.end_ms))
                .collect::<Vec<_>>(),
            vec![(8, 0, 500), (7, 1_500, 2_000)]
        );
        project.validate().unwrap();
        project.undo().unwrap();
        assert_eq!(project.overlays.len(), 1);
        assert_eq!(project.overlays[0].id, 7);
        assert_eq!(project.overlays[0].start_ms, 500);
        assert_eq!(project.overlays[0].end_ms, 1_500);
    }

    #[test]
    fn duplicate_copies_intersecting_effects_with_fresh_ids() {
        let mut project = Project::new(path("duplicate-effects-a"), 1_000);
        project.append(path("duplicate-effects-b"), 1_000).unwrap();
        project
            .add_text_overlay(TextOverlay::new("spans both", 500, 1_500))
            .unwrap();
        project.capture_test_baseline();

        project.duplicate_segment(0).unwrap();

        assert_eq!(
            project
                .overlays
                .iter()
                .map(|overlay| (overlay.id, overlay.start_ms, overlay.end_ms))
                .collect::<Vec<_>>(),
            vec![(1, 500, 1_000), (2, 2_000, 2_500), (3, 1_500, 2_000)]
        );
        project.validate().unwrap();

        project.undo().unwrap();
        assert_eq!(project.segments.len(), 2);
        assert_eq!(project.overlays.len(), 1);
        assert_eq!(
            project.overlays[0],
            TextOverlay {
                id: 1,
                text: "spans both".to_owned(),
                start_ms: 500,
                end_ms: 1_500,
                ..TextOverlay::default()
            }
        );
        assert!(!project.can_undo());
    }

    #[test]
    fn frame_split_is_converted_from_segment_local_output_time() {
        let mut project = Project::new(path("frames"), 10_000);
        project.set_segment_speed(0, 2.0).unwrap();
        let split_index = project.split_segment_at_frame(0, 30, 30.0).unwrap();
        assert_eq!(split_index, 1);
        assert_eq!(project.segments[0].end_ms, 2_000);
        assert_eq!(project.segments[1].start_ms, 2_000);
    }

    #[test]
    fn append_delete_and_reorder_are_single_undo_steps() {
        let mut project = Project::new(path("one"), 1_000);
        project.append(path("two"), 2_000).unwrap();
        project.append(path("three"), 3_000).unwrap();
        assert_eq!(
            project
                .segments
                .iter()
                .map(|s| s.path.clone())
                .collect::<Vec<_>>(),
            vec![path("one"), path("two"), path("three")]
        );

        project.reorder(0, 2).unwrap();
        assert_eq!(
            project
                .segments
                .iter()
                .map(|s| s.path.clone())
                .collect::<Vec<_>>(),
            vec![path("two"), path("three"), path("one")]
        );
        project.undo().unwrap();
        assert_eq!(project.segments[0].path, path("one"));

        let removed = project.delete(1).unwrap();
        assert_eq!(removed.path, path("two"));
        // The ordinary delete leaves the vacated space, so the timeline keeps
        // its full extent.
        assert_eq!(project.duration_ms(), 6_000);
        assert_eq!(project.timeline_map().spans[1].timeline_start_ms, 3_000);
        project.undo().unwrap();
        assert_eq!(project.duration_ms(), 6_000);
    }

    #[test]
    fn insert_at_timeline_fills_an_existing_gap_and_retimes_effects() {
        let mut project = Project::new(path("first"), 1_000);
        project.append(path("host"), 1_000).unwrap();
        project.segments[1].gap_before_ms = 500;
        project
            .add_text_overlay(TextOverlay::new("on host", 1_500, 2_000))
            .unwrap();
        assert_eq!(project.duration_ms(), 2_500);

        let index = project
            .insert_segment_at_timeline(1_200, Segment::full(path("dropped"), 1_000))
            .unwrap();
        assert_eq!(index, 1);
        assert_eq!(
            project
                .segments
                .iter()
                .map(|segment| segment.path.clone())
                .collect::<Vec<_>>(),
            vec![path("first"), path("dropped"), path("host")]
        );
        assert_eq!(project.segments[1].gap_before_ms, 200);
        // New section fills the gap and overflows by 700 ms, so the host moves
        // right by that overflow and starts at 2_200 instead of 1_500.
        assert_eq!(project.segments[2].gap_before_ms, 0);
        let map = project.timeline_map();
        assert_eq!(map.spans[2].timeline_start_ms, 2_200);
        assert_eq!(project.duration_ms(), 3_200);
        // The timed effect stays attached to the host footage.
        assert_eq!(project.overlays[0].start_ms, 2_200);
        assert_eq!(project.overlays[0].end_ms, 2_700);

        project.undo().unwrap();
        assert_eq!(project.segments.len(), 2);
        assert_eq!(project.duration_ms(), 2_500);
    }

    #[test]
    fn insert_into_an_empty_project_starts_the_edit_at_zero() {
        let mut project = Project::default();
        let index = project
            .insert_segment_at_timeline(5_000, Segment::full(path("first"), 1_000))
            .unwrap();
        assert_eq!(index, 0);
        assert_eq!(project.duration_ms(), 1_000);
        assert_eq!(project.segments[0].gap_before_ms, 0);
    }

    #[test]
    fn insert_on_a_clip_pushes_that_clip_and_later_sections_right() {
        let mut project = Project::new(path("a"), 1_000);
        project.append(path("b"), 1_000).unwrap();
        project.append(path("c"), 1_000).unwrap();

        let index = project
            .insert_segment_at_timeline(1_500, Segment::full(path("dropped"), 2_000))
            .unwrap();
        assert_eq!(index, 1);
        assert_eq!(project.segments[1].gap_before_ms, 0);
        let map = project.timeline_map();
        assert_eq!(map.spans[2].timeline_start_ms, 3_000);
        assert_eq!(map.spans[3].timeline_start_ms, 4_000);
        assert_eq!(project.duration_ms(), 5_000);
    }

    #[test]
    fn ripple_delete_retimes_text_and_blur_and_removes_collapsed_ranges() {
        let mut project = Project::new(path("delete-one"), 1_000);
        project.append(path("delete-two"), 1_000).unwrap();
        project.append(path("delete-three"), 1_000).unwrap();
        project
            .add_text_overlay(TextOverlay::new("before", 100, 400))
            .unwrap();
        project
            .add_text_overlay(TextOverlay::new("removed", 1_200, 1_800))
            .unwrap();
        project
            .add_text_overlay(TextOverlay::new("crossing", 900, 2_200))
            .unwrap();
        project
            .add_text_overlay(TextOverlay::new("later", 2_200, 2_800))
            .unwrap();
        project
            .add_blur_region(BlurRegion {
                start_ms: 950,
                end_ms: 2_100,
                ..BlurRegion::default()
            })
            .unwrap();
        project
            .add_blur_region(BlurRegion {
                start_ms: 1_000,
                end_ms: 1_100,
                ..BlurRegion::default()
            })
            .unwrap();
        project
            .add_blur_region(BlurRegion {
                start_ms: 2_000,
                end_ms: 2_500,
                ..BlurRegion::default()
            })
            .unwrap();
        project.capture_test_baseline();

        assert_eq!(project.delete_segment(1).unwrap().path, path("delete-two"));
        // The ordinary delete leaves a gap; the ripple delete used below packs.
        assert_eq!(project.duration_ms(), 3_000);
        project.undo().unwrap();
        project.delete_segments(&[1]).unwrap();
        assert_eq!(project.duration_ms(), 2_000);
        assert_eq!(
            project
                .overlays
                .iter()
                .map(|overlay| (overlay.id, overlay.start_ms, overlay.end_ms))
                .collect::<Vec<_>>(),
            vec![(1, 100, 400), (3, 900, 1_200), (4, 1_200, 1_800)]
        );
        assert_eq!(
            project
                .blur_regions
                .iter()
                .map(|region| (region.id, region.start_ms, region.end_ms))
                .collect::<Vec<_>>(),
            vec![(1, 950, 1_100), (3, 1_000, 1_500)]
        );
        project.validate().unwrap();

        project.undo().unwrap();
        assert_eq!(project.duration_ms(), 3_000);
        assert_eq!(project.overlays.len(), 4);
        assert_eq!(project.overlays[2].start_ms, 900);
        assert_eq!(project.overlays[2].end_ms, 2_200);
        assert_eq!(project.blur_regions.len(), 3);
        assert_eq!(project.blur_regions[0].end_ms, 2_100);

        project.redo().unwrap();
        assert_eq!(project.duration_ms(), 2_000);
        assert_eq!(project.overlays.len(), 3);
        assert_eq!(project.blur_regions.len(), 2);
    }

    #[test]
    fn edit_segment_trim_ripples_timed_ranges_after_the_shortened_section() {
        let mut project = Project::new(path("trim-one"), 1_000);
        project.append(path("trim-two"), 1_000).unwrap();
        project.append(path("trim-three"), 1_000).unwrap();
        project
            .add_text_overlay(TextOverlay::new("crossing", 1_400, 2_200))
            .unwrap();
        project
            .add_text_overlay(TextOverlay::new("removed tail", 1_650, 1_900))
            .unwrap();
        project
            .add_blur_region(BlurRegion {
                start_ms: 2_200,
                end_ms: 2_800,
                ..BlurRegion::default()
            })
            .unwrap();
        project
            .add_blur_region(BlurRegion {
                start_ms: 1_500,
                end_ms: 2_100,
                ..BlurRegion::default()
            })
            .unwrap();
        project.capture_test_baseline();

        project
            .edit_segment(1, |segment| {
                segment.end_ms = 600;
                Ok(())
            })
            .unwrap();
        assert_eq!(project.duration_ms(), 2_600);
        assert_eq!(
            project
                .overlays
                .iter()
                .map(|overlay| (overlay.start_ms, overlay.end_ms))
                .collect::<Vec<_>>(),
            vec![(1_400, 1_800)]
        );
        assert_eq!(
            project
                .blur_regions
                .iter()
                .map(|region| (region.start_ms, region.end_ms))
                .collect::<Vec<_>>(),
            vec![(1_800, 2_400), (1_500, 1_700)]
        );
        project.validate().unwrap();

        project.undo().unwrap();
        assert_eq!(project.duration_ms(), 3_000);
        assert_eq!(project.overlays.len(), 2);
        assert_eq!(project.overlays[0].end_ms, 2_200);
        assert_eq!(project.blur_regions[0].end_ms, 2_800);
    }

    #[test]
    fn edit_segment_trim_moves_timed_ends_to_the_derived_project_duration() {
        let mut project = Project::new(path("trim-end"), 2_008);
        project
            .add_text_overlay(TextOverlay::new("kept", 500, 2_008))
            .unwrap();
        project
            .add_text_overlay(TextOverlay::new("removed", 1_500, 2_008))
            .unwrap();
        project
            .add_blur_region(BlurRegion {
                start_ms: 500,
                end_ms: 2_008,
                ..BlurRegion::default()
            })
            .unwrap();
        project.capture_test_baseline();

        project
            .edit_segment(0, |segment| {
                segment.end_ms = 1_408;
                Ok(())
            })
            .unwrap();
        assert_eq!(project.duration_ms(), 1_408);
        assert_eq!(project.overlays.len(), 1);
        assert_eq!(project.overlays[0].start_ms, 500);
        assert_eq!(project.overlays[0].end_ms, 1_408);
        assert_eq!(project.blur_regions[0].start_ms, 500);
        assert_eq!(project.blur_regions[0].end_ms, 1_408);
        project.validate().unwrap();
    }

    #[test]
    fn restoring_a_trimmed_tail_keeps_following_clips_in_order() {
        let mut project = Project::new(path("a"), 10_000);
        project.append(path("b"), 10_000).unwrap();
        project.append(path("c"), 10_000).unwrap();

        project
            .edit_segment(0, |segment| {
                segment.end_ms = 4_000;
                Ok(())
            })
            .unwrap();
        assert_eq!(project.duration_ms(), 24_000);
        assert_eq!(project.timeline_map().spans[1].timeline_start_ms, 4_000);
        assert_eq!(project.timeline_map().spans[2].timeline_start_ms, 14_000);

        // Non-destructive restore uses the retained source length, not the
        // shortened clip duration, so the following clips ripple back.
        project
            .edit_segment(0, |segment| {
                segment.end_ms = segment.source_duration_ms;
                Ok(())
            })
            .unwrap();
        assert_eq!(project.segments[0].start_ms, 0);
        assert_eq!(project.segments[0].end_ms, 10_000);
        assert_eq!(project.duration_ms(), 30_000);
        let map = project.timeline_map();
        assert_eq!(map.spans[1].timeline_start_ms, 10_000);
        assert_eq!(map.spans[2].timeline_start_ms, 20_000);
        project.validate().unwrap();
    }

    #[test]
    fn restoring_a_trimmed_head_does_not_touch_neighbouring_source_ranges() {
        let mut project = Project::new(path("a"), 10_000);
        project.append(path("b"), 10_000).unwrap();

        project
            .edit_segment(0, |segment| {
                segment.start_ms = 3_000;
                Ok(())
            })
            .unwrap();
        assert_eq!(project.duration_ms(), 17_000);
        assert_eq!(project.timeline_map().spans[1].timeline_start_ms, 7_000);
        let neighbour = project.segments[1].clone();

        project
            .edit_segment(0, |segment| {
                segment.start_ms = 0;
                Ok(())
            })
            .unwrap();
        assert_eq!(project.segments[0].start_ms, 0);
        assert_eq!(project.segments[0].end_ms, 10_000);
        assert_eq!(project.duration_ms(), 20_000);
        assert_eq!(project.timeline_map().spans[1].timeline_start_ms, 10_000);
        assert_eq!(project.segments[1], neighbour);
        project.validate().unwrap();
    }

    #[test]
    fn rejecting_an_edit_beyond_the_retained_source_keeps_the_clip_unchanged() {
        let mut project = Project::new(path("a"), 5_000);
        let original = project.segments[0].clone();

        let error = project
            .edit_segment(0, |segment| {
                segment.end_ms = 6_000;
                Ok(())
            })
            .unwrap_err();
        assert!(error.to_string().contains("source duration"));
        assert_eq!(project.segments[0], original);
        assert!(!project.can_undo());
    }

    #[test]
    fn duplicate_segment_is_adjacent_and_one_undo_step() {
        let mut project = Project::new(path("one"), 1_000);
        project.append(path("two"), 2_000).unwrap();
        project.capture_test_baseline();

        let duplicate_index = project.duplicate_segment(0).unwrap();
        assert_eq!(duplicate_index, 1);
        assert_eq!(project.segments.len(), 3);
        assert_eq!(project.segments[0], project.segments[1]);
        assert_eq!(project.segments[2].path, path("two"));
        assert_eq!(project.duration_ms(), 4_000);

        project.undo().unwrap();
        assert_eq!(project.segments.len(), 2);
        assert_eq!(project.duration_ms(), 3_000);
    }

    #[test]
    fn invalid_or_noop_edits_do_not_create_history() {
        let mut project = Project::new(path("safe"), 1_000);
        assert!(project.split_at_timeline_ms(0).is_err());
        assert!(project.set_master_gain(f64::NAN).is_err());
        project.set_segment_speed(0, 1.0).unwrap();
        project.reorder(0, 0).unwrap();
        assert!(!project.can_undo());
        assert!(project.undo().is_err());
    }

    #[test]
    fn history_gesture_coalesces_valid_edits_into_one_undo_step() {
        let mut project = Project::new(path("gesture"), 4_000);
        project.set_history_gesture(true);
        project.set_master_gain(0.8).unwrap();
        project.set_master_muted(true);
        project.set_segment_speed(0, 2.0).unwrap();
        project.set_history_gesture(false);

        assert!(project.can_undo());
        project.undo().unwrap();
        assert_eq!(project.master_gain, 1.0);
        assert!(!project.master_muted);
        assert_eq!(project.segments[0].speed, 1.0);
        assert!(!project.can_undo());
        assert!(project.can_redo());

        project.redo().unwrap();
        assert_eq!(project.master_gain, 0.8);
        assert!(project.master_muted);
        assert_eq!(project.segments[0].speed, 2.0);
        assert!(!project.can_redo());
    }

    #[test]
    fn history_gesture_ignores_invalid_and_noop_edits_between_edits() {
        let mut project = Project::new(path("gesture-safe"), 4_000);
        project.set_history_gesture(true);
        assert!(project.set_master_gain(f64::NAN).is_err());
        project.set_segment_speed(0, 1.0).unwrap();
        project.set_history_gesture(true);

        project.set_segment_speed(0, 2.0).unwrap();
        project.set_history_gesture(true);
        project.set_segment_speed(0, 4.0).unwrap();
        assert!(project.set_master_gain(f64::NAN).is_err());
        project.set_history_gesture(false);

        project.set_history_gesture(true);
        project.set_master_gain(0.5).unwrap();
        project.set_history_gesture(false);

        project.undo().unwrap();
        assert_eq!(project.master_gain, 1.0);
        assert_eq!(project.segments[0].speed, 4.0);
        project.undo().unwrap();
        assert_eq!(project.segments[0].speed, 1.0);
        assert!(!project.can_undo());
    }

    #[test]
    fn history_gesture_state_is_transient_and_serde_skipped() {
        let mut project = Project::new(path("transient-history"), 1_000);
        project.set_history_gesture(true);
        project.set_master_gain(0.75).unwrap();

        let json = serde_json::to_string(&project).unwrap();
        assert!(!json.contains("gesture"));
        let restored: Project = serde_json::from_str(&json).unwrap();
        assert!(!restored.history.gesture_active);
        assert!(!restored.history.gesture_started);
        assert!(!restored.can_undo());
        assert!(!restored.can_redo());
    }

    #[test]
    fn transform_and_filters_are_public_serializable_decisions() {
        let mut project = Project::new(path("transform"), 3_000);
        let transform = Transform {
            scale: 1.25,
            offset_x: 0.1,
            offset_y: -0.15,
            rotation_degrees: 90.0,
            crop: CropRect {
                left: 0.1,
                top: 0.05,
                right: 0.2,
                bottom: 0.0,
            },
            fit: FitMode::Fill,
        };
        project.set_segment_transform(0, transform).unwrap();
        project
            .set_segment_filters(
                0,
                VideoFilters {
                    brightness: 0.1,
                    contrast: 1.2,
                    saturation: 0.9,
                    sharpen: 0.4,
                    ..VideoFilters::default()
                },
            )
            .unwrap();

        let json = serde_json::to_string(&project.segments[0]).unwrap();
        assert!(json.contains("\"fit\":\"fill\""));
        assert_eq!(project.segments[0].transform.crop.right, 0.2);
        project.undo().unwrap();
        assert_eq!(project.segments[0].filters, VideoFilters::default());
    }

    #[test]
    fn audio_tracks_and_master_settings_round_trip_and_undo() {
        let mut project = Project::new(path("audio"), 5_000);
        project
            .set_audio_tracks(
                0,
                vec![
                    AudioTrackSettings {
                        track_id: 0,
                        name: "Game".into(),
                        gain: 0.8,
                        pan: 0.0,
                        muted: false,
                        enabled: true,
                        removed: false,
                        ..AudioTrackSettings::default()
                    },
                    AudioTrackSettings {
                        track_id: 1,
                        name: "Microphone".into(),
                        gain: 1.4,
                        pan: -0.2,
                        muted: true,
                        enabled: true,
                        removed: false,
                        ..AudioTrackSettings::default()
                    },
                ],
            )
            .unwrap();
        project.set_master_gain(0.7).unwrap();
        project.set_master_muted(true);
        assert_eq!(project.segments[0].audio_tracks[1].name, "Microphone");
        assert_eq!(project.master_gain, 0.7);

        project.undo().unwrap();
        assert!(!project.master_muted);
        project.undo().unwrap();
        assert_eq!(project.master_gain, 1.0);
        project.undo().unwrap();
        assert!(project.segments[0].audio_tracks.is_empty());
    }

    #[test]
    fn overlays_use_stable_ids_and_output_timing() {
        let mut project = Project::new(path("overlay"), 5_000);
        let id = project
            .add_text_overlay(TextOverlay::new("First\nÜnicode", 500, 1_500))
            .unwrap();
        assert_eq!(id, 1);
        project
            .edit_text_overlay(id, |overlay| {
                overlay.font_size = 48;
                overlay.opacity = 0.75;
                Ok(())
            })
            .unwrap();

        assert_eq!(project.active_overlays(499).len(), 0);
        assert_eq!(project.active_overlays(500)[0].text, "First\nÜnicode");
        assert_eq!(project.active_overlays(1_500).len(), 0);

        let json = serde_json::to_string(&project.overlays).unwrap();
        assert!(json.contains("Ünicode"));
        project.remove_overlay(id).unwrap();
        assert!(project.overlays.is_empty());
        project.undo().unwrap();
        assert_eq!(project.overlays[0].font_size, 48);
        project.undo().unwrap();
        assert_eq!(project.overlays[0].font_size, DEFAULT_FONT_SIZE);

        let second = project
            .add_overlay(TextOverlay::new("Second", 2_000, 3_000))
            .unwrap();
        assert_eq!(second, 2);
    }

    #[test]
    fn blur_regions_and_validation_cover_timed_sensitive_areas() {
        let mut project = Project::new(path("blur"), 5_000);
        let id = project
            .add_blur_region(BlurRegion {
                start_ms: 1_000,
                end_ms: 2_000,
                x: 0.1,
                y: 0.2,
                width: 0.3,
                height: 0.4,
                strength: 24.0,
                ..BlurRegion::default()
            })
            .unwrap();
        assert!(project.blur_regions[0].is_active_at(1_500));
        assert_eq!(project.remove_blur_region(id).unwrap().id, 1);
        project.undo().unwrap();
        assert_eq!(project.blur_regions.len(), 1);
        project.validate().unwrap();
    }

    #[test]
    fn validation_rejects_bad_public_field_values() {
        let mut project = Project::new(path("invalid"), 1_000);
        project.segments[0].speed = 0.0;
        assert!(project.validate().is_err());

        project.segments[0].speed = 1.0;
        project.segments[0].transform.crop.left = 0.8;
        project.segments[0].transform.crop.right = 0.3;
        assert!(project.validate().is_err());
    }

    fn audio_settings(track_id: u32, name: &str) -> AudioTrackSettings {
        AudioTrackSettings {
            track_id,
            name: name.to_owned(),
            ..AudioTrackSettings::default()
        }
    }

    #[test]
    fn combined_stream_detection_needs_a_named_stem_beside_it() {
        let wardogs = [
            audio_settings(0, "All Audio"),
            audio_settings(1, "WardogsClient-Win64-Shipping"),
            audio_settings(2, "Discord"),
            audio_settings(3, "Elgato.WaveLink"),
            audio_settings(4, "Microphone"),
        ];
        assert_eq!(combined_audio_track_id(&wardogs), Some(0));

        let lone = [audio_settings(0, "All Audio")];
        assert_eq!(combined_audio_track_id(&lone), None);

        let stems = [audio_settings(0, "Game"), audio_settings(1, "Microphone")];
        assert_eq!(combined_audio_track_id(&stems), None);

        let two_mixes = [
            audio_settings(0, "All Audio"),
            audio_settings(1, "Master Mix"),
            audio_settings(2, "Game"),
        ];
        assert_eq!(combined_audio_track_id(&two_mixes), None);

        assert!(is_combined_audio_label("  FULL MIX "));
        assert!(!is_combined_audio_label("Game"));
    }

    #[test]
    fn wardogs_audio_layouts_route_the_combined_stream_separately() {
        // The two generations of WARDOGS recordings differ only in the Elgato
        // stream's name; both must treat "All Audio" as the combined mix.
        for elgato in ["Elgato.WaveLink", "Elgato.WaveLink.exe"] {
            let mut tracks = vec![
                audio_settings(0, "All Audio"),
                audio_settings(1, "WardogsClient-Win64-Shipping"),
                audio_settings(2, "Discord"),
                audio_settings(3, elgato),
                audio_settings(4, "Microphone"),
            ];
            for track in &mut tracks {
                track.enabled = true;
            }
            assert_eq!(combined_audio_track_id(&tracks), Some(0));

            let mut segment = Segment::full(path("wardogs"), 1_000);
            segment.audio_tracks = tracks.clone();
            let combined = effective_segment_sources(&segment, SegmentSolo::default());
            assert_eq!(
                combined
                    .iter()
                    .map(|source| source.track_id)
                    .collect::<Vec<_>>(),
                [0]
            );

            segment.audio_mode = Some(AudioMode::Individual);
            let individual = effective_segment_sources(&segment, SegmentSolo::default());
            assert_eq!(
                individual
                    .iter()
                    .map(|source| source.track_id)
                    .collect::<Vec<_>>(),
                [1, 2, 3, 4]
            );
        }
    }

    #[test]
    fn mode_resolution_prefers_combined_only_when_it_exists() {
        assert_eq!(resolve_audio_mode(None, Some(0)), AudioMode::Combined);
        assert_eq!(
            resolve_audio_mode(Some(AudioMode::Individual), Some(0)),
            AudioMode::Individual
        );
        assert_eq!(
            resolve_audio_mode(Some(AudioMode::Combined), Some(0)),
            AudioMode::Combined
        );
        // No combined stream: ordinary recordings always behave as Individual.
        assert_eq!(resolve_audio_mode(None, None), AudioMode::Individual);
        assert_eq!(
            resolve_audio_mode(Some(AudioMode::Combined), None),
            AudioMode::Individual
        );
    }

    #[test]
    fn segment_mode_defaults_to_combined_and_round_trips_explicit_choice() {
        let mut project = Project::new(path("mode"), 5_000);
        project
            .set_audio_tracks(
                0,
                vec![
                    audio_settings(0, "All Audio"),
                    audio_settings(1, "Game"),
                    audio_settings(2, "Microphone"),
                ],
            )
            .unwrap();
        assert_eq!(project.segments[0].audio_mode, None);
        assert_eq!(
            project.segments[0].resolved_audio_mode(),
            AudioMode::Combined
        );
        assert_eq!(project.segments[0].combined_audio_track_id(), Some(0));

        project.segments[0].audio_mode = Some(AudioMode::Individual);
        let json = serde_json::to_string(&project.segments[0]).unwrap();
        assert!(json.contains("\"audio_mode\":\"individual\""));
        let restored: Segment = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.audio_mode, Some(AudioMode::Individual));
        assert_eq!(restored.resolved_audio_mode(), AudioMode::Individual);

        let plain = Project::new(path("plain"), 5_000);
        assert_eq!(
            plain.segments[0].resolved_audio_mode(),
            AudioMode::Individual
        );
    }

    #[test]
    fn stem_control_switches_combined_to_individual_and_includes_the_stems() {
        let mut project = Project::new(path("stem-switch"), 5_000);
        project
            .set_audio_tracks(
                0,
                vec![
                    audio_settings(0, "All Audio"),
                    audio_settings(1, "WardogsClient-Win64-Shipping"),
                    audio_settings(2, "Discord"),
                    audio_settings(3, "Microphone"),
                ],
            )
            .unwrap();
        let mut segment = project.segments[0].clone();
        for track in &mut segment.audio_tracks {
            track.enabled = track.track_id == 0;
        }

        // Muting Discord switches the clip to Individual and includes the other
        // unmuted stems; the muted stem stays out.
        segment.audio_tracks[2].muted = true;
        assert!(segment.switch_to_individual_for_stem_control(2, true));
        assert_eq!(segment.audio_mode, Some(AudioMode::Individual));
        assert!(segment.audio_tracks[1].enabled);
        assert!(segment.audio_tracks[3].enabled);
        assert!(!segment.audio_tracks[2].enabled);
        assert!(
            segment.audio_tracks[0].enabled,
            "combined flag is untouched"
        );

        // Unmuting later re-includes just that stem.
        segment.audio_tracks[2].muted = false;
        assert!(segment.switch_to_individual_for_stem_control(2, true));
        assert!(segment.audio_tracks[2].enabled);

        // A control on the combined stream itself never changes routing.
        let mut combined = Project::new(path("combined"), 5_000);
        combined
            .set_audio_tracks(
                0,
                vec![audio_settings(0, "All Audio"), audio_settings(1, "Discord")],
            )
            .unwrap();
        assert!(!combined.segments[0].switch_to_individual_for_stem_control(0, true));
        assert_eq!(combined.segments[0].audio_mode, None);
    }

    #[test]
    fn in_mix_disable_keeps_that_stem_out_when_switching() {
        let mut project = Project::new(path("in-mix"), 5_000);
        project
            .set_audio_tracks(
                0,
                vec![
                    audio_settings(0, "All Audio"),
                    audio_settings(1, "Game"),
                    audio_settings(2, "Microphone"),
                ],
            )
            .unwrap();
        let mut segment = project.segments[0].clone();
        for track in &mut segment.audio_tracks {
            track.enabled = track.track_id == 0;
        }

        // The user unchecks In mix for Game while Combined: the switch must not
        // force that explicitly removed stem back in.
        assert!(segment.switch_to_individual_for_stem_control(1, false));
        assert_eq!(segment.audio_mode, Some(AudioMode::Individual));
        assert!(!segment.audio_tracks[1].enabled);
        assert!(segment.audio_tracks[2].enabled);
    }

    // Test-only helper keeps setup edits out of the behavior under test.
    impl Project {
        fn capture_test_baseline(&mut self) {
            self.clear_history();
        }
    }

    /// Real FFprobe output from a Medal WARDOGS recording. ~600 s, five AAC
    /// streams, HEVC 2560x1440 at 30 fps.
    const WARDOGS_PROBE: &str = include_str!("../tests/fixtures/wardogs-five-audio.ffprobe.json");

    fn wardogs_media() -> (u64, f64, Vec<AudioTrackSettings>) {
        let probe: serde_json::Value = serde_json::from_str(WARDOGS_PROBE).unwrap();
        let duration_ms = (probe["format"]["duration"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap()
            * 1_000.0)
            .round() as u64;
        let rate = probe["streams"][0]["avg_frame_rate"].as_str().unwrap();
        let (numerator, denominator) = rate.split_once('/').unwrap();
        let fps = numerator.parse::<f64>().unwrap() / denominator.parse::<f64>().unwrap();
        let tracks = probe["streams"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|stream| stream["codec_type"].as_str() == Some("audio"))
            .enumerate()
            .map(|(id, stream)| {
                let name = stream["tags"]["name"]
                    .as_str()
                    .unwrap_or("Audio")
                    .to_owned();
                AudioTrackSettings {
                    track_id: id as u32,
                    enabled: name == "All Audio",
                    name,
                    ..Default::default()
                }
            })
            .collect();
        (duration_ms, fps, tracks)
    }

    fn wardogs_project() -> Project {
        let (duration_ms, fps, tracks) = wardogs_media();
        let mut project = Project::new(
            PathBuf::from(r"C:\Media\WARDOGS_2026-11-29.mp4"),
            duration_ms,
        );
        let segment = &mut project.segments[0];
        segment.source_fps = fps;
        segment.audio_tracks = tracks;
        project
    }

    fn source_ranges(project: &Project) -> Vec<(u64, u64)> {
        project
            .segments
            .iter()
            .map(|segment| (segment.start_ms, segment.end_ms))
            .collect()
    }

    fn timeline_ranges(project: &Project) -> Vec<(u64, u64)> {
        project
            .timeline_map()
            .spans
            .iter()
            .map(|span| (span.timeline_start_ms, span.timeline_end_ms))
            .collect()
    }

    fn assert_no_timeline_overlap(project: &Project) {
        let spans = project.timeline_map().spans;
        for pair in spans.windows(2) {
            assert!(
                pair[0].timeline_end_ms <= pair[1].timeline_start_ms,
                "timeline sections must never overlap; gap = {} ms",
                pair[1]
                    .timeline_start_ms
                    .saturating_sub(pair[0].timeline_end_ms)
            );
        }
    }

    #[test]
    fn wardogs_three_sections_trim_independently_and_ripple_without_overlap() {
        let mut project = wardogs_project();
        let full = project.segments[0].end_ms;
        project.split_at_timeline_ms(200_000).unwrap();
        project.split_at_timeline_ms(400_000).unwrap();
        assert_eq!(project.segments.len(), 3);
        assert_eq!(
            source_ranges(&project),
            vec![(0, 200_000), (200_000, 400_000), (400_000, full)]
        );
        assert_eq!(
            timeline_ranges(&project),
            vec![(0, 200_000), (200_000, 400_000), (400_000, full)]
        );

        // Trim the first section's tail in. Only its own source range changes.
        project
            .edit_segment(0, |segment| {
                segment.end_ms = 180_000;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            source_ranges(&project),
            vec![(0, 180_000), (200_000, 400_000), (400_000, full)]
        );
        assert_eq!(
            timeline_ranges(&project),
            vec![(0, 180_000), (180_000, 380_000), (380_000, full - 20_000)]
        );
        assert_no_timeline_overlap(&project);

        // Trim the middle section's head in. The first and third source ranges
        // stay put and only the following timeline positions ripple.
        project
            .edit_segment(1, |segment| {
                segment.start_ms = 220_000;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            source_ranges(&project),
            vec![(0, 180_000), (220_000, 400_000), (400_000, full)]
        );
        assert_eq!(
            timeline_ranges(&project),
            vec![(0, 180_000), (180_000, 360_000), (360_000, full - 40_000)]
        );
        assert_no_timeline_overlap(&project);

        // Trim the last section's tail in.
        project
            .edit_segment(2, |segment| {
                segment.end_ms = full - 5_000;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            source_ranges(&project),
            vec![(0, 180_000), (220_000, 400_000), (400_000, full - 5_000)]
        );
        assert_eq!(
            timeline_ranges(&project),
            vec![(0, 180_000), (180_000, 360_000), (360_000, full - 45_000)]
        );
        assert_no_timeline_overlap(&project);
        project.validate().unwrap();
    }

    fn wardogs_three_sections() -> (Project, u64) {
        let mut project = wardogs_project();
        let full = project.segments[0].end_ms;
        project.split_at_timeline_ms(200_000).unwrap();
        project.split_at_timeline_ms(400_000).unwrap();
        assert_eq!(project.segments.len(), 3);
        (project, full)
    }

    #[test]
    fn ordinary_tail_trim_leaves_a_gap_and_keeps_neighbours_absolute_positions() {
        let (mut project, full) = wardogs_three_sections();

        project.trim_segment(0, 0, 180_000, false).unwrap();
        assert_eq!(
            source_ranges(&project),
            vec![(0, 180_000), (200_000, 400_000), (400_000, full)]
        );
        assert_eq!(project.segments[1].gap_before_ms, 20_000);
        assert_eq!(
            timeline_ranges(&project),
            vec![(0, 180_000), (200_000, 400_000), (400_000, full)],
            "the neighbour and every later section keep their absolute position"
        );
        assert_eq!(project.duration_ms(), full);
        assert_no_timeline_overlap(&project);
        assert_eq!(
            project.timeline_map().gap_at(190_000),
            Some((180_000, 200_000))
        );
        assert!(project.timeline_position(190_000).is_none());
        project.validate().unwrap();

        // Restoring the tail consumes exactly the gap it created.
        project.trim_segment(0, 0, 200_000, false).unwrap();
        assert_eq!(project.segments[1].gap_before_ms, 0);
        assert_eq!(
            timeline_ranges(&project),
            vec![(0, 200_000), (200_000, 400_000), (400_000, full)]
        );
        project.validate().unwrap();
    }

    #[test]
    fn ordinary_head_trim_leaves_gap_on_its_own_section() {
        let (mut project, full) = wardogs_three_sections();

        project.trim_segment(1, 220_000, 400_000, false).unwrap();
        assert_eq!(project.segments[1].gap_before_ms, 20_000);
        assert_eq!(
            timeline_ranges(&project),
            vec![(0, 200_000), (220_000, 400_000), (400_000, full)],
            "the third section stays at 400 s while the middle keeps its end"
        );
        assert_eq!(
            project.timeline_map().gap_at(210_000),
            Some((200_000, 220_000))
        );
        assert_no_timeline_overlap(&project);
        project.validate().unwrap();

        project.trim_segment(1, 200_000, 400_000, false).unwrap();
        assert_eq!(project.segments[1].gap_before_ms, 0);
        assert_eq!(project.timeline_map().spans[2].timeline_start_ms, 400_000);
        project.validate().unwrap();
    }

    #[test]
    fn ordinary_middle_tail_trim_gaps_the_next_section_not_its_own() {
        let (mut project, full) = wardogs_three_sections();

        project.trim_segment(1, 200_000, 360_000, false).unwrap();
        assert_eq!(project.segments[1].gap_before_ms, 0);
        assert_eq!(project.segments[2].gap_before_ms, 40_000);
        assert_eq!(
            timeline_ranges(&project),
            vec![(0, 200_000), (200_000, 360_000), (400_000, full)]
        );
        assert_no_timeline_overlap(&project);
        project.validate().unwrap();
    }

    #[test]
    fn last_section_tail_trim_shortens_only_the_project() {
        let (mut project, full) = wardogs_three_sections();

        project
            .trim_segment(2, 400_000, full - 5_000, false)
            .unwrap();
        assert_eq!(
            timeline_ranges(&project),
            vec![(0, 200_000), (200_000, 400_000), (400_000, full - 5_000)]
        );
        assert_eq!(project.duration_ms(), full - 5_000);
        assert!(!project.has_gaps());
        project.validate().unwrap();
    }

    #[test]
    fn first_section_head_restore_consumes_its_leading_gap_then_absorbs_the_next() {
        let (mut project, full) = wardogs_three_sections();

        project.trim_segment(0, 3_000, 200_000, false).unwrap();
        assert_eq!(project.segments[0].gap_before_ms, 3_000);
        assert_eq!(
            timeline_ranges(&project),
            vec![(3_000, 200_000), (200_000, 400_000), (400_000, full)]
        );
        project.trim_segment(0, 0, 200_000, false).unwrap();
        assert_eq!(project.segments[0].gap_before_ms, 0);
        assert_eq!(project.timeline_map().spans[1].timeline_start_ms, 200_000);

        // Closing the leading gap makes a later head restore absorb the next
        // section's gap first, then shift the rest, as documented.
        project.trim_segment(0, 3_000, 200_000, false).unwrap();
        assert!(project.close_gap(0).unwrap());
        assert_eq!(project.timeline_map().spans[1].timeline_start_ms, 197_000);
        project.trim_segment(0, 0, 200_000, false).unwrap();
        assert_eq!(project.segments[0].gap_before_ms, 0);
        assert_eq!(project.timeline_map().spans[1].timeline_start_ms, 200_000);
        assert_no_timeline_overlap(&project);
        project.validate().unwrap();
    }

    #[test]
    fn growing_an_edge_stops_at_the_neighbours_timeline_edge() {
        let (mut project, full) = wardogs_three_sections();
        let before = project.segments.clone();

        // Packed neighbours leave no room: both extensions clamp in place.
        project.trim_segment(1, 180_000, 420_000, false).unwrap();
        assert_eq!(project.segments, before);

        // A gap created by trimming the previous tail is exactly the room the
        // head may consume: the clip grows left into the black and touches the
        // previous clip's edge, and no further.
        project.trim_segment(0, 0, 180_000, false).unwrap();
        project.trim_segment(1, 150_000, 400_000, false).unwrap();
        assert_eq!(project.segments[1].start_ms, 180_000);
        assert_eq!(project.segments[1].gap_before_ms, 0);
        assert_eq!(project.timeline_map().spans[1].timeline_start_ms, 180_000);
        assert_eq!(project.timeline_map().spans[2].timeline_start_ms, 400_000);
        assert_eq!(project.duration_ms(), full);
        assert_no_timeline_overlap(&project);
        project.validate().unwrap();
    }

    #[test]
    fn ripple_trim_keeps_the_old_packed_behaviour() {
        let (mut project, full) = wardogs_three_sections();

        project.trim_segment(0, 0, 180_000, true).unwrap();
        assert!(!project.has_gaps());
        assert_eq!(
            timeline_ranges(&project),
            vec![(0, 180_000), (180_000, 380_000), (380_000, full - 20_000)]
        );
        project.validate().unwrap();
    }

    #[test]
    fn ripple_trim_may_extend_into_a_packed_neighbour() {
        let mut project = Project::new(path("ripple-extend"), 10_000);
        project.split_at_timeline_ms(4_000).unwrap();
        project.trim_segment(0, 0, 4_500, true).unwrap();
        assert!(!project.has_gaps());
        assert_eq!(timeline_ranges(&project), vec![(0, 4_500), (4_500, 10_500)]);
        assert_eq!(project.duration_ms(), 10_500);
        assert_no_timeline_overlap(&project);
        project.validate().unwrap();
    }

    #[test]
    fn close_gap_and_remove_gaps_are_undoable_and_do_not_overlap() {
        let (mut project, full) = wardogs_three_sections();
        let packed = project.segments.clone();

        project.trim_segment(0, 0, 180_000, false).unwrap();
        project
            .trim_segment(2, 400_000, full - 5_000, false)
            .unwrap();
        assert!(project.has_gaps());

        assert!(project.close_gap(1).unwrap());
        assert_eq!(
            timeline_ranges(&project),
            vec![(0, 180_000), (180_000, 380_000), (380_000, full - 25_000)]
        );
        project.undo().unwrap();
        assert_eq!(project.segments[1].gap_before_ms, 20_000);

        assert!(project.remove_gaps());
        assert!(!project.has_gaps());
        assert_no_timeline_overlap(&project);
        project.undo().unwrap();
        assert!(project.has_gaps());

        project.undo().unwrap();
        project.undo().unwrap();
        assert_eq!(project.segments, packed);
        assert_eq!(project.duration_ms(), full);
        project.validate().unwrap();
    }

    #[test]
    fn free_space_move_trades_gaps_with_the_next_section_only() {
        let (mut project, _) = wardogs_three_sections();
        // Tail-trim the first section to leave 20 s of free space after it.
        project.trim_segment(0, 0, 180_000, false).unwrap();
        assert_eq!(project.segments[0].gap_before_ms, 0);
        assert_eq!(project.segments[1].gap_before_ms, 20_000);
        let sources = source_ranges(&project);
        let duration = project.duration_ms();
        let second_start = timeline_ranges(&project)[1].0;
        assert_eq!(second_start, 200_000);

        // Moving the section later opens its own gap and consumes the next
        // section's gap, so the next section keeps its absolute position.
        assert!(project.move_segment_in_time(0, 10_000).unwrap());
        assert_eq!(project.segments[0].gap_before_ms, 10_000);
        assert_eq!(project.segments[1].gap_before_ms, 10_000);
        assert_eq!(timeline_ranges(&project)[1].0, second_start);
        assert_eq!(source_ranges(&project), sources);
        assert_eq!(project.duration_ms(), duration);

        // Moving back trades the gap the other way and is lossless.
        assert!(project.move_segment_in_time(0, -10_000).unwrap());
        assert_eq!(project.segments[0].gap_before_ms, 0);
        assert_eq!(project.segments[1].gap_before_ms, 20_000);

        // A shift beyond the free space clamps instead of overlapping.
        assert!(!project.move_segment_in_time(0, -1).unwrap());
        assert!(project.move_segment_in_time(0, 50_000).unwrap());
        assert_eq!(project.segments[0].gap_before_ms, 20_000);
        assert_eq!(project.segments[1].gap_before_ms, 0);
        assert_eq!(timeline_ranges(&project)[1].0, second_start);
        assert_eq!(source_ranges(&project), sources);
        assert_eq!(project.duration_ms(), duration);
        assert_no_timeline_overlap(&project);
        project.validate().unwrap();
    }

    #[test]
    fn free_space_move_keeps_the_last_section_trailing_space_and_undoes_once() {
        let (mut project, _) = wardogs_three_sections();
        let sources = source_ranges(&project);
        let duration = project.duration_ms();

        assert!(project.move_segment_in_time(2, 5_000).unwrap());
        assert_eq!(project.segments[2].gap_before_ms, 5_000);
        assert_eq!(project.duration_ms(), duration + 5_000);
        assert_eq!(source_ranges(&project), sources);

        project.undo().unwrap();
        assert_eq!(project.segments[2].gap_before_ms, 0);
        assert_eq!(project.duration_ms(), duration);
        project.redo().unwrap();
        assert_eq!(project.segments[2].gap_before_ms, 5_000);

        assert!(project.move_segment_in_time(2, -5_000).unwrap());
        assert_eq!(project.duration_ms(), duration);
        assert_no_timeline_overlap(&project);
        project.validate().unwrap();
    }

    #[test]
    fn preview_move_matches_the_committed_move() {
        let (mut project, _) = wardogs_three_sections();
        project.trim_segment(0, 0, 180_000, false).unwrap();
        let preview = Project::preview_move_segments(&project.segments, 0, 7_500).unwrap();
        assert!(project.move_segment_in_time(0, 7_500).unwrap());
        assert_eq!(preview, project.segments);
        // Out-of-range requests clamp identically in preview and commit.
        let preview =
            Project::preview_move_segments(project.segments.as_slice(), 0, 1_000_000).unwrap();
        assert!(project.move_segment_in_time(0, 1_000_000).unwrap());
        assert_eq!(preview, project.segments);
    }

    #[test]
    fn split_join_undo_redo_split_trim_join_sequence_stays_lossless() {
        let mut project = Project::new(path("sequence"), 10_000);

        // A plain split followed by a join always works.
        assert_eq!(project.split_at_timeline_ms(4_000).unwrap(), 1);
        assert_eq!(project.join_segments(&[0, 1]).unwrap(), 0);
        assert_eq!(project.segments.len(), 1);

        // Undo restores the split; redo restores the join.
        project.undo().unwrap();
        assert_eq!(source_ranges(&project), vec![(0, 4_000), (4_000, 10_000)]);
        project.redo().unwrap();
        assert_eq!(source_ranges(&project), vec![(0, 10_000)]);

        // Split again, trim only the outer edges (keeping the cut contiguous),
        // then join. Trimming the head leaves a leading gap that must survive
        // the join without moving the joined start.
        assert_eq!(project.split_at_timeline_ms(6_000).unwrap(), 1);
        project.trim_segment(0, 1_000, 6_000, false).unwrap();
        project.trim_segment(1, 6_000, 9_000, false).unwrap();
        assert_eq!(
            timeline_ranges(&project),
            vec![(1_000, 6_000), (6_000, 9_000)]
        );
        assert_eq!(project.join_segments(&[0, 1]).unwrap(), 0);
        assert_eq!(source_ranges(&project), vec![(1_000, 9_000)]);
        assert_eq!(project.segments[0].gap_before_ms, 1_000);
        assert_eq!(project.duration_ms(), 9_000);
        assert_no_timeline_overlap(&project);
        project.validate().unwrap();

        // The whole sequence remains one coherent history: undo the join and
        // redo it without stale source boundaries.
        project.undo().unwrap();
        assert_eq!(
            source_ranges(&project),
            vec![(1_000, 6_000), (6_000, 9_000)]
        );
        project.redo().unwrap();
        assert_eq!(source_ranges(&project), vec![(1_000, 9_000)]);
        project.validate().unwrap();
    }

    #[test]
    fn join_explains_reversed_source_order_and_never_offers_a_destructive_restore() {
        let mut project = Project::new(path("reversed"), 10_000);
        project.split_at_timeline_ms(4_000).unwrap();
        project.reorder_segment(0, 1).unwrap();
        assert_eq!(source_ranges(&project), vec![(4_000, 10_000), (0, 4_000)]);

        let error = project.validate_join(&[0, 1]).unwrap_err().to_string();
        assert!(error.contains("overlap by"), "unexpected reason: {error}");
        assert!(
            error.contains("timeline order is reversed"),
            "the reversed order must be explained: {error}"
        );
        assert!(error.contains("cannot"), "unexpected reason: {error}");
        let before = project.segments.clone();
        assert!(project.join_segments(&[0, 1]).is_err());
        assert_eq!(project.segments, before);

        // Restoring removed footage does not apply to overlapping ranges: it
        // must refuse with an explanation instead of silently restoring.
        let restore_error = project
            .join_removed_footage(&[0, 1])
            .unwrap_err()
            .to_string();
        assert!(
            restore_error.contains("overlap by")
                && restore_error.contains("no footage was removed"),
            "unexpected reason: {restore_error}"
        );
    }

    #[test]
    fn gap_projects_round_trip_and_legacy_projects_default_to_packed() {
        let (mut project, _) = wardogs_three_sections();
        project.trim_segment(0, 0, 180_000, false).unwrap();
        let json = serde_json::to_string(&project).unwrap();
        let restored: Project = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.segments, project.segments);
        assert_eq!(restored.duration_ms(), project.duration_ms());
        assert_eq!(restored.segments[1].gap_before_ms, 20_000);

        let mut legacy: serde_json::Value = serde_json::from_str(&json).unwrap();
        for segment in legacy["segments"].as_array_mut().unwrap() {
            segment.as_object_mut().unwrap().remove("gap_before_ms");
        }
        let legacy = serde_json::to_string(&legacy).unwrap();
        assert!(!legacy.contains("gap_before_ms"));
        let restored: Project = serde_json::from_str(&legacy).unwrap();
        assert!(!restored.has_gaps());
        assert_eq!(restored.duration_ms(), project.duration_ms() - 20_000);
        restored.validate().unwrap();
    }

    #[test]
    fn split_inside_a_section_preserves_gap_semantics() {
        let (mut project, full) = wardogs_three_sections();
        project.trim_segment(0, 0, 180_000, false).unwrap();
        // Split the middle section at its own 100 s mark.
        project
            .split_at_timeline_ms(180_000 + 20_000 + 100_000)
            .unwrap();
        assert_eq!(project.segments.len(), 4);
        assert_eq!(project.segments[2].gap_before_ms, 0);
        assert_eq!(project.segments[1].gap_before_ms, 20_000);
        assert_eq!(project.segments[1].start_ms, 200_000);
        assert_eq!(project.segments[1].end_ms, 300_000);
        assert_eq!(project.segments[2].start_ms, 300_000);
        assert_eq!(project.segments[3].start_ms, 400_000);
        assert_eq!(project.timeline_map().spans[3].timeline_start_ms, 400_000);
        assert_eq!(project.duration_ms(), full);
        assert_no_timeline_overlap(&project);
        project.validate().unwrap();
    }

    #[test]
    fn deleting_a_section_leaves_a_gap_unless_the_edit_ripples() {
        let (mut project, full) = wardogs_three_sections();
        project.delete_segment(1).unwrap();
        assert_eq!(project.segments.len(), 2);
        assert_eq!(
            timeline_ranges(&project),
            vec![(0, 200_000), (400_000, full)],
            "deleting a section keeps the surviving sections in place"
        );
        assert_eq!(project.duration_ms(), full);
        assert_no_timeline_overlap(&project);

        let (mut project, full) = wardogs_three_sections();
        project.delete_segments(&[1]).unwrap();
        assert_eq!(
            timeline_ranges(&project),
            vec![(0, 200_000), (200_000, full - 200_000)],
            "grouped delete keeps its ripple meaning"
        );
        assert_no_timeline_overlap(&project);
    }

    #[test]
    fn wardogs_join_works_from_either_selection_and_preserves_edits() {
        let mut project = wardogs_project();
        let full = project.segments[0].end_ms;
        project
            .edit_segment(0, |segment| {
                segment.audio_fade_in_ms = 250;
                segment.video_fade_in_ms = 300;
                Ok(())
            })
            .unwrap();
        project.split_at_timeline_ms(200_000).unwrap();
        project.split_at_timeline_ms(400_000).unwrap();
        assert_eq!(project.segments.len(), 3);

        // Selecting the left section joins it with the following one.
        project.validate_join(&[0, 1]).unwrap();
        assert_eq!(project.join_segments(&[0, 1]).unwrap(), 0);
        assert_eq!(project.segments.len(), 2);
        assert_eq!(source_ranges(&project), vec![(0, 400_000), (400_000, full)]);
        assert_eq!(project.segments[0].audio_fade_in_ms, 250);
        assert_eq!(project.segments[0].video_fade_in_ms, 300);
        assert_eq!(project.segments[0].end_ms, project.segments[1].start_ms);
        project.validate().unwrap();
        project.undo().unwrap();
        assert_eq!(project.segments.len(), 3);

        // Selecting the right section joins it with the preceding one.
        assert_eq!(project.join_segments(&[1, 2]).unwrap(), 1);
        assert_eq!(project.segments.len(), 2);
        assert_eq!(source_ranges(&project), vec![(0, 200_000), (200_000, full)]);
        project.validate().unwrap();
        project.undo().unwrap();

        // Any order restores the complete recording, keeping the outer fade.
        assert_eq!(project.join_segments(&[2, 0, 1]).unwrap(), 0);
        assert_eq!(project.segments.len(), 1);
        assert_eq!(source_ranges(&project), vec![(0, full)]);
        assert_eq!(project.segments[0].audio_fade_in_ms, 250);
        project.validate().unwrap();
    }

    #[test]
    fn wardogs_join_refuses_trimmed_gaps_and_incompatible_edits_with_reasons() {
        let mut project = wardogs_project();
        project.split_at_timeline_ms(200_000).unwrap();

        // Footage trimmed off the tail leaves a source gap: refuse, keep edits.
        project
            .edit_segment(0, |segment| {
                segment.end_ms = 180_000;
                Ok(())
            })
            .unwrap();
        let error = project.validate_join(&[0, 1]).unwrap_err().to_string();
        assert!(
            error.contains("footage was removed"),
            "unexpected reason: {error}"
        );
        let before = project.segments.clone();
        assert!(project.join_segments(&[0, 1]).is_err());
        assert_eq!(project.segments, before);

        // Restore continuity, then make the video filters differ.
        project
            .edit_segment(0, |segment| {
                segment.end_ms = 200_000;
                Ok(())
            })
            .unwrap();
        project
            .edit_segment(1, |segment| {
                segment.filters = VideoFilters {
                    brightness: 0.2,
                    ..Default::default()
                };
                Ok(())
            })
            .unwrap();
        let error = project.validate_join(&[0, 1]).unwrap_err().to_string();
        assert!(
            error.contains("different video filters"),
            "unexpected reason: {error}"
        );
        let before = project.segments.clone();
        assert!(project.join_segments(&[0, 1]).is_err());
        assert_eq!(project.segments, before);

        // Different audio routing is also refused rather than silently merged.
        project
            .edit_segment(1, |segment| {
                segment.filters = VideoFilters::default();
                segment.audio_mode = Some(AudioMode::Individual);
                Ok(())
            })
            .unwrap();
        let error = project.validate_join(&[0, 1]).unwrap_err().to_string();
        assert!(
            error.contains("different audio routing"),
            "unexpected reason: {error}"
        );
        assert!(project.join_segments(&[0, 1]).is_err());
    }

    #[test]
    fn join_accepts_legacy_rounding_noise_in_speed_and_audio_names() {
        let mut project = Project::new(path("legacy"), 10_000);
        project.split_at_timeline_ms(5_000).unwrap();
        // Simulate an older draft: the cut speed carries float noise and the two
        // sections name the same stream label differently.
        project.segments[0].speed = 1.0;
        project.segments[1].speed = 0.9999;
        project.segments[0].audio_tracks = vec![AudioTrackSettings {
            track_id: 0,
            name: "All Audio".to_owned(),
            ..Default::default()
        }];
        project.segments[1].audio_tracks = vec![AudioTrackSettings {
            track_id: 0,
            name: "Master".to_owned(),
            ..Default::default()
        }];
        project.validate_join(&[0, 1]).unwrap();
        assert_eq!(project.join_segments(&[0, 1]).unwrap(), 0);
        assert_eq!(project.segments.len(), 1);
        assert_eq!(project.segments[0].speed, 1.0);
    }

    #[test]
    fn join_refuses_a_timeline_gap_between_clips_with_a_clear_reason() {
        let mut project = Project::new(path("gap"), 10_000);
        project.split_at_timeline_ms(5_000).unwrap();
        project.segments[1].gap_before_ms = 250;
        let error = project.validate_join(&[0, 1]).unwrap_err().to_string();
        assert!(error.contains("gap"), "unexpected reason: {error}");
        let before = project.segments.clone();
        assert!(project.join_segments(&[0, 1]).is_err());
        assert_eq!(project.segments, before);
    }

    #[test]
    fn join_tolerates_one_millisecond_frame_rounding_at_the_cut() {
        let mut project = Project::new(path("rounding"), 10_000);
        project.split_at_timeline_ms(5_000).unwrap();
        project.segments[0].end_ms = 4_999;
        project.segments[1].start_ms = 5_000;
        project.validate_join(&[0, 1]).unwrap();
        assert_eq!(project.join_segments(&[0, 1]).unwrap(), 0);
        assert_eq!(
            (project.segments[0].start_ms, project.segments[0].end_ms),
            (0, 10_000)
        );
    }

    #[test]
    fn restore_and_join_consumes_a_gap_and_keeps_following_clips_in_place() {
        let mut project = Project::new(path("restore"), 10_000);
        project.split_at_timeline_ms(3_000).unwrap();
        project.split_at_timeline_ms(5_000).unwrap();
        project.split_at_timeline_ms(8_000).unwrap();
        // Ordinary trim shortens clip 2 (3s..5s) to 3s..4s, leaving a 1 s gap
        // before clip 3 so later clips keep their positions.
        project.trim_segment(1, 3_000, 4_000, false).unwrap();
        let removed = project.join_removed_footage(&[1, 2]).unwrap();
        assert_eq!(removed.source_ms, 1_000);
        assert_eq!(removed.timeline_ms, 1_000);
        let following_before = project
            .timeline_map()
            .spans
            .iter()
            .find(|span| span.segment_index == 3)
            .unwrap()
            .timeline_start_ms;

        let joined = project.join_restoring_removed_footage(&[1, 2]).unwrap();
        assert_eq!(joined, 1);
        assert_eq!(project.segments.len(), 3);
        assert_eq!(
            (project.segments[1].start_ms, project.segments[1].end_ms),
            (3_000, 8_000)
        );
        // The gap absorbed the restored footage, so clip 4 never moved.
        let following_after = project
            .timeline_map()
            .spans
            .iter()
            .find(|span| span.segment_index == 2)
            .unwrap()
            .timeline_start_ms;
        assert_eq!(following_after, following_before);
        project.validate().unwrap();
    }

    #[test]
    fn restore_and_join_inserts_packed_footage_and_shifts_effects_with_content() {
        let mut project = Project::new(path("restore-packed"), 10_000);
        project.split_at_timeline_ms(5_000).unwrap();
        // A packed, pre-gap style trim: no timeline gap, footage simply removed.
        project
            .edit_segment(0, |segment| {
                segment.end_ms = 4_000;
                Ok(())
            })
            .unwrap();
        project
            .add_text_overlay(TextOverlay {
                id: 1,
                text: "after".to_owned(),
                start_ms: 6_000,
                end_ms: 7_000,
                ..TextOverlay::default()
            })
            .unwrap();
        let removed = project.join_removed_footage(&[0, 1]).unwrap();
        assert_eq!(removed.source_ms, 1_000);
        project.join_restoring_removed_footage(&[0, 1]).unwrap();
        assert_eq!(project.segments.len(), 1);
        assert_eq!(
            (project.segments[0].start_ms, project.segments[0].end_ms),
            (0, 10_000)
        );
        // The 1 s of restored footage pushed the later overlay to keep it over
        // the same source content instead of discarding it.
        assert_eq!(project.overlays[0].start_ms, 7_000);
        assert_eq!(project.overlays[0].end_ms, 8_000);
        project.validate().unwrap();
    }

    #[test]
    fn legacy_draft_missing_newer_fields_deserializes_and_joins() {
        // Shape written by an older build: no gap_before_ms, audio_mode,
        // filters, transform, audio_tracks or audio_mode on either section.
        let json = r#"{
            "segments": [
                {"path": "C:/Media/WARDOGS_legacy.mp4", "start_ms": 0, "end_ms": 200000,
                 "speed": 1.0, "source_duration_ms": 0, "source_fps": 0.0,
                 "audio_fade_in_ms": 0, "audio_fade_out_ms": 0, "video_fade_in_ms": 0, "video_fade_out_ms": 0},
                {"path": "C:/Media/WARDOGS_legacy.mp4", "start_ms": 200000, "end_ms": 450000,
                 "speed": 0.9999, "source_duration_ms": 0, "source_fps": 0.0,
                 "audio_fade_in_ms": 0, "audio_fade_out_ms": 0, "video_fade_in_ms": 0, "video_fade_out_ms": 0}
            ],
            "overlays": [], "master_gain": 1.0, "master_muted": false, "blur_regions": []
        }"#;
        let mut project: Project = serde_json::from_str(json).unwrap();
        project.validate().unwrap();
        assert_eq!(project.segments[0].gap_before_ms, 0);
        assert_eq!(project.segments[0].audio_mode, None);
        // Float-noise speed and defaulted fields do not make the clips look
        // incompatible, and the canonical speed is stored on the result.
        assert_eq!(project.join_segments(&[0, 1]).unwrap(), 0);
        assert_eq!(project.segments.len(), 1);
        assert_eq!(project.segments[0].speed, 1.0);
        assert_eq!(
            (project.segments[0].start_ms, project.segments[0].end_ms),
            (0, 450_000)
        );
    }

    // ---- Round 5: shared audio foundation ------------------------------

    fn segment_with_mix(name: &str, duration_ms: u64) -> Segment {
        let mut segment = Segment::full(path(name), duration_ms);
        segment.audio_tracks = vec![
            AudioTrackSettings {
                track_id: 10,
                name: "Master Mix".to_owned(),
                ..AudioTrackSettings::default()
            },
            AudioTrackSettings {
                track_id: 11,
                name: "Game".to_owned(),
                enabled: false,
                ..AudioTrackSettings::default()
            },
            AudioTrackSettings {
                track_id: 12,
                name: "Mic".to_owned(),
                enabled: false,
                ..AudioTrackSettings::default()
            },
        ];
        segment
    }

    #[test]
    fn audio_clips_and_lanes_round_trip_and_participate_in_equality() {
        let mut project = Project::new(path("clip"), 2_000);
        let id = project
            .add_audio_clip(path("music"), None, 1_500, 500, None)
            .unwrap();
        project.set_audio_clip_gain(id, 0.5).unwrap();
        let lane_id = project.audio_lanes[0].id;
        project.set_audio_lane_solo(lane_id, true).unwrap();
        project.validate().unwrap();

        let json = serde_json::to_string(&project).unwrap();
        assert!(json.contains("audio_clips"));
        assert!(json.contains("audio_lanes"));
        let restored: Project = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, project);
        assert_eq!(restored.audio_clips.len(), 1);
        assert!(restored.audio_lanes[0].solo);
    }

    #[test]
    fn legacy_json_without_round_five_audio_fields_still_loads() {
        let json = r#"{
            "segments": [{
                "path": "C:/Media/old.mp4", "start_ms": 0, "end_ms": 1000,
                "speed": 1.0, "source_duration_ms": 1000, "source_fps": 0.0,
                "audio_tracks": [{"track_id": 1, "name": "Game", "gain": 1.0,
                    "pan": 0.0, "muted": false, "enabled": true}],
                "audio_fade_in_ms": 0, "audio_fade_out_ms": 0,
                "video_fade_in_ms": 0, "video_fade_out_ms": 0
            }],
            "overlays": [], "master_gain": 1.0, "master_muted": false,
            "blur_regions": []
        }"#;
        let project: Project = serde_json::from_str(json).unwrap();
        project.validate().unwrap();
        assert!(project.audio_clips.is_empty());
        assert!(project.audio_lanes.is_empty());
        assert!(!project.segments[0].audio_tracks[0].removed);
    }

    #[test]
    fn removing_a_stem_switches_combined_to_individual_and_undoes_once() {
        let mut project = Project::new(path("clip"), 1_000);
        project.segments[0] = segment_with_mix("clip", 1_000);
        let before = project.segments.clone();
        assert_eq!(
            project.segments[0].resolved_audio_mode(),
            AudioMode::Combined
        );

        project
            .remove_audio_source(0, 11, AudioRemovalScope::ThisClip)
            .unwrap();
        assert!(project.segments[0].audio_tracks[1].removed);
        assert_eq!(project.segments[0].audio_mode, Some(AudioMode::Individual));
        assert!(project.segments[0].audio_tracks[2].enabled);

        project.undo().unwrap();
        assert_eq!(project.segments, before);
    }

    #[test]
    fn removing_the_combined_track_switches_to_individual_with_stems() {
        let mut project = Project::new(path("clip"), 1_000);
        project.segments[0] = segment_with_mix("clip", 1_000);
        project
            .remove_audio_source(0, 10, AudioRemovalScope::ThisClip)
            .unwrap();
        assert!(project.segments[0].audio_tracks[0].removed);
        assert_eq!(project.segments[0].audio_mode, Some(AudioMode::Individual));
        assert!(project.segments[0].audio_tracks[1].enabled);
        assert!(project.segments[0].audio_tracks[2].enabled);
    }

    #[test]
    fn whole_project_removal_scopes_by_source_path() {
        let mut project = Project::new(path("clip"), 1_000);
        project.segments[0] = segment_with_mix("clip", 1_000);
        project.segments.push(segment_with_mix("clip", 1_000));
        project.segments.push(segment_with_mix("other", 1_000));

        project
            .remove_audio_source(0, 11, AudioRemovalScope::WholeProject)
            .unwrap();
        assert!(project.segments[0].audio_tracks[1].removed);
        assert!(project.segments[1].audio_tracks[1].removed);
        assert!(!project.segments[2].audio_tracks[1].removed);

        project.undo().unwrap();
        assert!(!project.segments[0].audio_tracks[1].removed);
        assert!(!project.segments[1].audio_tracks[1].removed);
    }

    #[test]
    fn restore_one_and_restore_all_reenable_sources() {
        let mut project = Project::new(path("clip"), 1_000);
        project.segments[0] = segment_with_mix("clip", 1_000);
        project
            .remove_audio_source(0, 11, AudioRemovalScope::ThisClip)
            .unwrap();
        project
            .restore_audio_source(0, 11, AudioRemovalScope::ThisClip)
            .unwrap();
        assert!(!project.segments[0].audio_tracks[1].removed);
        assert!(project.segments[0].audio_tracks[1].enabled);

        project
            .remove_audio_source(0, 11, AudioRemovalScope::ThisClip)
            .unwrap();
        project
            .remove_audio_source(0, 12, AudioRemovalScope::ThisClip)
            .unwrap();
        project.restore_all_audio_sources(0).unwrap();
        assert!(
            project.segments[0]
                .audio_tracks
                .iter()
                .all(|track| !track.removed)
        );
    }

    #[test]
    fn add_audio_clip_creates_lanes_and_refuses_overlap() {
        let mut project = Project::new(path("clip"), 2_000);
        let first = project
            .add_audio_clip(path("music"), None, 1_000, 0, None)
            .unwrap();
        assert_eq!(first, 1);
        assert_eq!(project.audio_lanes.len(), 1);
        let second = project
            .add_audio_clip(path("voice"), None, 1_000, 500, None)
            .unwrap();
        assert_eq!(second, 2);
        assert_eq!(project.audio_lanes.len(), 2);
        assert!(
            project
                .add_audio_clip(path("other"), None, 1_000, 500, Some(1))
                .is_err()
        );
        project.validate().unwrap();
    }

    #[test]
    fn move_audio_clip_refuses_to_overlap_on_a_lane() {
        let mut project = Project::new(path("clip"), 4_000);
        let first = project
            .add_audio_clip(path("music"), None, 1_000, 0, None)
            .unwrap();
        let second = project
            .add_audio_clip(path("voice"), None, 1_000, 2_000, None)
            .unwrap();
        assert!(project.move_audio_clip(second, 500, 1).is_err());
        project.move_audio_clip(second, 1_500, 1).unwrap();
        assert_eq!(project.audio_clips[1].timeline_start_ms, 1_500);
        assert!(project.move_audio_clip(first, 1_200, 1).is_err());
        project.undo().unwrap();
        assert_eq!(project.audio_clips[1].timeline_start_ms, 2_000);
    }

    #[test]
    fn trim_audio_clip_is_nondestructive_and_restores_the_source() {
        let mut project = Project::new(path("clip"), 2_000);
        let id = project
            .add_audio_clip(path("music"), None, 2_000, 0, None)
            .unwrap();
        project
            .trim_audio_clip(id, AudioClipEdge::End, 500)
            .unwrap();
        assert_eq!(project.audio_clips[0].source_end_ms, 500);
        assert_eq!(project.audio_clips[0].timeline_duration_ms(), 500);

        project
            .trim_audio_clip(id, AudioClipEdge::End, 2_000)
            .unwrap();
        assert_eq!(project.audio_clips[0].source_end_ms, 2_000);
        assert!(
            project
                .trim_audio_clip(id, AudioClipEdge::End, 2_500)
                .is_err()
        );

        project.undo().unwrap();
        assert_eq!(project.audio_clips[0].source_end_ms, 500);
    }

    #[test]
    fn split_audio_clip_is_one_undo_step() {
        let mut project = Project::new(path("clip"), 1_000);
        let id = project
            .add_audio_clip(path("music"), None, 1_000, 0, None)
            .unwrap();
        let right = project.split_audio_clip(id, 400).unwrap();
        assert_eq!(project.audio_clips.len(), 2);
        assert_eq!(project.audio_clips[0].source_end_ms, 400);
        assert_eq!(project.audio_clips[1].id, right);
        assert_eq!(project.audio_clips[1].source_start_ms, 400);
        assert_eq!(project.audio_clips[1].timeline_start_ms, 400);

        project.undo().unwrap();
        assert_eq!(project.audio_clips.len(), 1);
        assert_eq!(project.audio_clips[0].source_end_ms, 1_000);
    }

    #[test]
    fn delete_audio_clip_prunes_empty_lanes_and_undoes_once() {
        let mut project = Project::new(path("clip"), 1_000);
        let id = project
            .add_audio_clip(path("music"), None, 1_000, 0, None)
            .unwrap();
        project.delete_audio_clip(id).unwrap();
        assert!(project.audio_clips.is_empty());
        assert!(project.audio_lanes.is_empty());
        project.undo().unwrap();
        assert_eq!(project.audio_clips.len(), 1);
        assert_eq!(project.audio_lanes.len(), 1);
    }

    #[test]
    fn gain_mute_and_fade_setters_are_individual_history_steps() {
        let mut project = Project::new(path("clip"), 2_000);
        let id = project
            .add_audio_clip(path("music"), None, 2_000, 0, None)
            .unwrap();
        let lane_id = project.audio_lanes[0].id;

        project.set_audio_clip_gain(id, 0.25).unwrap();
        project.set_audio_clip_muted(id, true).unwrap();
        project.set_audio_clip_fades(id, 100, 200).unwrap();
        project.set_audio_lane_gain(lane_id, 0.5).unwrap();
        project.set_audio_lane_muted(lane_id, true).unwrap();
        project.set_audio_lane_solo(lane_id, true).unwrap();

        assert_eq!(project.audio_clips[0].gain, 0.25);
        assert!(project.audio_clips[0].muted);
        assert_eq!(project.audio_clips[0].fade_in_ms, 100);
        assert_eq!(project.audio_lanes[0].gain, 0.5);
        assert!(project.audio_lanes[0].muted);
        assert!(project.audio_lanes[0].solo);

        project.undo().unwrap();
        assert!(!project.audio_lanes[0].solo);
        project.undo().unwrap();
        assert!(!project.audio_lanes[0].muted);
        project.undo().unwrap();
        assert_eq!(project.audio_lanes[0].gain, 1.0);
    }

    #[test]
    fn unlink_creates_a_clip_and_relink_restores_the_embedded_track() {
        let mut project = Project::new(path("clip"), 1_000);
        project.segments[0].audio_tracks = vec![AudioTrackSettings {
            track_id: 7,
            name: "Game".to_owned(),
            ..AudioTrackSettings::default()
        }];
        let id = project.unlink_audio(0, 7).unwrap();
        assert_eq!(project.audio_clips.len(), 1);
        assert_eq!(project.audio_lanes[0].name, "Game");
        assert!(project.segments[0].audio_tracks[0].removed);
        assert_eq!(
            project.audio_clips[0].origin,
            Some(AudioClipOrigin {
                segment_path: path("clip"),
                track_id: 7
            })
        );
        assert!(project.can_relink_audio(id));

        project.undo().unwrap();
        assert!(project.audio_clips.is_empty());
        assert!(!project.segments[0].audio_tracks[0].removed);
        project.redo().unwrap();
        assert_eq!(project.audio_clips.len(), 1);

        project.relink_audio_clip(id).unwrap();
        assert!(project.audio_clips.is_empty());
        assert!(project.audio_lanes.is_empty());
        assert!(!project.segments[0].audio_tracks[0].removed);
        assert!(!project.can_relink_audio(id));
    }

    #[test]
    fn relink_is_unavailable_once_the_clip_moves() {
        let mut project = Project::new(path("clip"), 2_000);
        project.segments[0].audio_tracks = vec![AudioTrackSettings {
            track_id: 7,
            ..AudioTrackSettings::default()
        }];
        let id = project.unlink_audio(0, 7).unwrap();
        project.move_audio_clip(id, 500, 1).unwrap();
        assert!(!project.can_relink_audio(id));
        assert!(project.relink_audio_clip(id).is_err());
    }

    #[test]
    fn ripple_delete_shifts_later_audio_clips_and_undoes_once() {
        let mut project = Project::new(path("first"), 1_000);
        project.append_segment(path("second"), 1_000).unwrap();
        let id = project
            .add_audio_clip(path("music"), None, 1_000, 1_200, None)
            .unwrap();
        assert_eq!(project.audio_clips[0].timeline_start_ms, 1_200);

        project.ripple_delete_segment(0).unwrap();
        assert_eq!(project.segments.len(), 1);
        assert_eq!(project.audio_clips[0].timeline_start_ms, 200);
        assert_eq!(project.audio_clips[0].id, id);
        project.validate().unwrap();

        project.undo().unwrap();
        assert_eq!(project.segments.len(), 2);
        assert_eq!(project.audio_clips[0].timeline_start_ms, 1_200);
    }

    #[test]
    fn non_ripple_delete_leaves_a_gap_and_does_not_move_audio() {
        let mut project = Project::new(path("first"), 1_000);
        project.append_segment(path("second"), 1_000).unwrap();
        project
            .add_audio_clip(path("music"), None, 1_000, 1_200, None)
            .unwrap();

        project.delete_segment_leave_gap(0).unwrap();
        assert_eq!(project.segments.len(), 1);
        assert_eq!(project.segments[0].gap_before_ms, 1_000);
        assert_eq!(project.audio_clips[0].timeline_start_ms, 1_200);
        assert_eq!(project.video_end_ms(), 2_000);
    }

    #[test]
    fn video_end_ignores_audio_past_the_video_timeline() {
        let mut project = Project::new(path("clip"), 1_000);
        let id = project
            .add_audio_clip(path("music"), None, 5_000, 0, None)
            .unwrap();
        assert_eq!(project.audio_clips[0].id, id);
        assert_eq!(project.video_end_ms(), 1_000);
        assert_eq!(project.duration_ms(), 1_000);
    }

    #[test]
    fn effective_segment_sources_apply_mode_removal_mute_and_solo() {
        let mut segment = segment_with_mix("clip", 1_000);
        let combined = effective_segment_sources(&segment, SegmentSolo::default());
        assert_eq!(combined.len(), 1);
        assert_eq!(combined[0].track_id, 10);

        segment.audio_mode = Some(AudioMode::Individual);
        segment.audio_tracks[1].enabled = true;
        segment.audio_tracks[2].enabled = true;
        segment.audio_tracks[1].gain = 0.5;
        let individual = effective_segment_sources(&segment, SegmentSolo::default());
        assert_eq!(individual.len(), 2);
        assert_eq!(individual[0].track_id, 11);
        assert!((individual[0].gain - 0.5).abs() < 1e-9);

        segment.audio_tracks[1].removed = true;
        assert_eq!(
            effective_segment_sources(&segment, SegmentSolo::default()).len(),
            1
        );

        segment.audio_tracks[1].removed = false;
        let soloed = effective_segment_sources(
            &segment,
            SegmentSolo {
                segment_track: Some(11),
                any_lane_soloed: false,
            },
        );
        assert_eq!(soloed.len(), 1);
        assert_eq!(soloed[0].track_id, 11);

        let lane_solo = effective_segment_sources(
            &segment,
            SegmentSolo {
                segment_track: None,
                any_lane_soloed: true,
            },
        );
        assert!(lane_solo.is_empty());
    }

    #[test]
    fn effective_clip_gain_applies_lane_gain_mute_and_solo() {
        let clip = AudioClip {
            id: 1,
            lane_id: 1,
            path: path("music"),
            source_end_ms: 1_000,
            source_duration_ms: 1_000,
            gain: 0.8,
            ..AudioClip::default()
        };
        let lanes = vec![
            AudioLane {
                id: 1,
                gain: 0.5,
                ..AudioLane::default()
            },
            AudioLane {
                id: 2,
                ..AudioLane::default()
            },
        ];
        let gain = effective_clip_gain(&clip, &lanes).unwrap();
        assert!((gain - 0.4).abs() < 1e-9);

        let mut muted_lanes = lanes.clone();
        muted_lanes[0].muted = true;
        assert!(effective_clip_gain(&clip, &muted_lanes).is_none());

        let mut solo_lanes = lanes.clone();
        solo_lanes[0].solo = true;
        assert!(effective_clip_gain(&clip, &solo_lanes).is_some());
        let other = AudioClip {
            lane_id: 2,
            ..clip.clone()
        };
        assert!(effective_clip_gain(&other, &solo_lanes).is_none());
        assert!(effective_clip_gain_with_solo(&other, &lanes, true).is_none());
    }

    // ---- Companion (recording-owned microphone) audio ------------------

    #[test]
    fn companion_track_follows_split_trim_and_speed_with_offsets() {
        let mut project = Project::new(path("clip"), 4_000);
        project.segments[0].audio_tracks =
            vec![audio_settings(0, "All Audio"), audio_settings(1, "Game")];
        let companion = companion_file("clip", 250, 4_000);
        assert!(upsert_companion(
            &mut project.segments[0],
            companion.clone()
        ));
        // Re-running with the same metadata is a no-op, so reopening a draft
        // never dirties it.
        assert!(!upsert_companion(&mut project.segments[0], companion));
        let track = project.segments[0].companion_track().unwrap();
        assert_eq!(track.track_id, COMPANION_TRACK_ID_BASE);
        assert_eq!(track.name, "Microphone");

        project.split_at_timeline_ms(2_000).unwrap();
        assert_eq!(project.segments.len(), 2);
        for segment in &project.segments {
            let stored = segment
                .companion_audio_for_track(COMPANION_TRACK_ID_BASE)
                .unwrap();
            assert_eq!(stored.path, companion_file("clip", 0, 0).path);
            assert_eq!(stored.offset_ms, 250, "split keeps the recorder offset");
        }
        // Source time = segment source time - offset; before the microphone's
        // first sample there is no audio.
        assert_eq!(
            project.segments[0].companion_source_time_ms(COMPANION_TRACK_ID_BASE, 1_000),
            Some(750)
        );
        assert_eq!(
            project.segments[0].companion_source_time_ms(COMPANION_TRACK_ID_BASE, 100),
            None
        );

        project.trim_segment(0, 500, 2_000, false).unwrap();
        assert_eq!(
            project.segments[0]
                .companion_track()
                .unwrap()
                .companion
                .as_ref()
                .unwrap()
                .offset_ms,
            250,
            "trimming keeps the recorder offset"
        );

        project.set_segment_speed(0, 2.0).unwrap();
        assert_eq!(
            project.segments[0]
                .companion_track()
                .unwrap()
                .companion
                .as_ref()
                .unwrap()
                .offset_ms,
            250,
            "changing speed never moves the recorder offset"
        );
    }

    #[test]
    fn companion_dedupes_and_old_drafts_still_load() {
        // A project written before companion support has no `companion` keys.
        let mut old = Project::new(path("clip"), 1_000);
        old.segments[0].audio_tracks = vec![audio_settings(0, "All Audio")];
        let json = serde_json::to_string(&old).unwrap();
        assert!(!json.contains("companion"));
        let restored: Project = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, old);
        assert!(restored.segments[0].companion_track().is_none());

        // A draft that already holds two companion tracks is reduced to one.
        let mut segment = Segment::full(path("clip"), 1_000);
        segment.audio_tracks = vec![
            AudioTrackSettings {
                track_id: COMPANION_TRACK_ID_BASE,
                name: "Microphone".to_owned(),
                companion: Some(companion_file("clip", 0, 1_000)),
                ..AudioTrackSettings::default()
            },
            AudioTrackSettings {
                track_id: COMPANION_TRACK_ID_BASE + 1,
                name: "Microphone".to_owned(),
                companion: Some(companion_file("clip", 0, 1_000)),
                ..AudioTrackSettings::default()
            },
        ];
        assert!(upsert_companion(
            &mut segment,
            companion_file("clip", 0, 1_000)
        ));
        assert_eq!(
            segment
                .audio_tracks
                .iter()
                .filter(|track| track.is_companion())
                .count(),
            1
        );
    }

    #[test]
    fn companion_sounds_in_combined_and_individual_modes() {
        let companion_track = AudioTrackSettings {
            track_id: COMPANION_TRACK_ID_BASE,
            name: "Microphone".to_owned(),
            companion: Some(companion_file("clip", 0, 1_000)),
            ..AudioTrackSettings::default()
        };
        let mut segment = Segment::full(path("clip"), 1_000);
        segment.audio_tracks = vec![
            AudioTrackSettings {
                track_id: 10,
                name: "All Audio".to_owned(),
                ..AudioTrackSettings::default()
            },
            AudioTrackSettings {
                track_id: 11,
                name: "Game".to_owned(),
                ..AudioTrackSettings::default()
            },
            companion_track,
        ];

        let combined = effective_segment_sources(&segment, SegmentSolo::default());
        assert_eq!(
            combined
                .iter()
                .map(|source| source.track_id)
                .collect::<Vec<_>>(),
            vec![10, COMPANION_TRACK_ID_BASE],
            "combined routing must still carry the microphone"
        );

        segment.audio_mode = Some(AudioMode::Individual);
        let individual = effective_segment_sources(&segment, SegmentSolo::default());
        assert_eq!(
            individual
                .iter()
                .map(|source| source.track_id)
                .collect::<Vec<_>>(),
            vec![11, COMPANION_TRACK_ID_BASE]
        );

        // A missing file keeps the row but never sounds, even when soloed.
        segment.companion_track_mut().unwrap().companion_unavailable = true;
        assert!(
            effective_segment_sources(
                &segment,
                SegmentSolo {
                    segment_track: Some(COMPANION_TRACK_ID_BASE),
                    any_lane_soloed: false,
                },
            )
            .is_empty()
        );
        segment.companion_track_mut().unwrap().companion_unavailable = false;

        // Solo the microphone: it is the only audible source in Combined mode.
        segment.audio_mode = Some(AudioMode::Combined);
        let solo = effective_segment_sources(
            &segment,
            SegmentSolo {
                segment_track: Some(COMPANION_TRACK_ID_BASE),
                any_lane_soloed: false,
            },
        );
        assert_eq!(solo.len(), 1);
        assert_eq!(solo[0].track_id, COMPANION_TRACK_ID_BASE);

        // Soloing the combined stream keeps only the embedded mix.
        let combined_solo = effective_segment_sources(
            &segment,
            SegmentSolo {
                segment_track: Some(10),
                any_lane_soloed: false,
            },
        );
        assert_eq!(
            combined_solo
                .iter()
                .map(|source| source.track_id)
                .collect::<Vec<_>>(),
            vec![10]
        );
    }

    #[test]
    fn unlinking_the_companion_creates_a_shifted_independent_clip() {
        let mut project = Project::new(path("clip"), 4_000);
        project.segments[0].audio_tracks = vec![
            AudioTrackSettings {
                track_id: 0,
                name: "All Audio".to_owned(),
                ..AudioTrackSettings::default()
            },
            AudioTrackSettings {
                track_id: 1,
                name: "Game".to_owned(),
                ..AudioTrackSettings::default()
            },
        ];
        let companion = companion_file("clip", 250, 4_000);
        upsert_companion(&mut project.segments[0], companion.clone());

        let id = project.unlink_audio(0, COMPANION_TRACK_ID_BASE).unwrap();
        let clip = project
            .audio_clips
            .iter()
            .find(|clip| clip.id == id)
            .unwrap();
        assert_eq!(clip.path, companion.path);
        assert!(clip.stream_index.is_none());
        assert_eq!(
            clip.timeline_start_ms, 250,
            "leading silence shifts the clip"
        );
        assert_eq!(clip.source_start_ms, 0);
        assert_eq!(clip.source_end_ms, 3_750);
        assert!(project.segments[0].companion_track().unwrap().removed);
        assert!(
            project.can_relink_audio(id),
            "an unmoved companion clip stays relinkable"
        );

        project.relink_audio_clip(id).unwrap();
        assert!(project.audio_clips.is_empty());
        assert!(!project.segments[0].companion_track().unwrap().removed);
    }

    #[test]
    fn two_recordings_keep_their_own_microphone() {
        let mut project = Project::new(path("a"), 1_000);
        project.append(path("b"), 1_000).unwrap();
        upsert_companion(&mut project.segments[0], companion_file("a", 0, 1_000));
        upsert_companion(&mut project.segments[1], companion_file("b", 0, 1_000));
        assert_eq!(
            project.segments[0]
                .companion_track()
                .unwrap()
                .companion
                .as_ref()
                .unwrap()
                .path,
            PathBuf::from("fixtures/a.m4a")
        );
        assert_eq!(
            project.segments[1]
                .companion_track()
                .unwrap()
                .companion
                .as_ref()
                .unwrap()
                .path,
            PathBuf::from("fixtures/b.m4a")
        );
    }

    #[test]
    fn combined_detection_ignores_the_companion_and_removal_keeps_combined() {
        let mut tracks = vec![
            audio_settings(0, "All Audio"),
            AudioTrackSettings {
                track_id: COMPANION_TRACK_ID_BASE,
                name: "Microphone".to_owned(),
                companion: Some(companion_file("clip", 0, 0)),
                ..AudioTrackSettings::default()
            },
        ];
        // A lone labelled embedded stream plus a microphone file is still not a
        // combined mix with separate stems.
        assert_eq!(combined_audio_track_id(&tracks), None);
        tracks.push(audio_settings(1, "Game"));
        assert_eq!(combined_audio_track_id(&tracks), Some(0));

        let mut project = Project::new(path("clip"), 1_000);
        project.segments[0].audio_tracks = tracks;
        project
            .remove_audio_source(0, COMPANION_TRACK_ID_BASE, AudioRemovalScope::ThisClip)
            .unwrap();
        assert_eq!(
            project.segments[0].resolved_audio_mode(),
            AudioMode::Combined,
            "removing the microphone must not reroute the embedded mix"
        );
        assert!(project.segments[0].companion_track().unwrap().removed);
    }

    #[test]
    fn refresh_marks_a_missing_companion_unavailable_without_losing_it() {
        let temp = tempfile::tempdir().unwrap();
        let audio = temp.path().join("clip.m4a");
        std::fs::write(&audio, b"audio").unwrap();
        let mut project = Project::new(path("clip"), 1_000);
        let companion = crate::companion_audio::probe_companion(&audio, None).unwrap();
        upsert_companion(&mut project.segments[0], companion);
        assert!(!refresh_companions(&mut project));
        assert!(
            !project.segments[0]
                .companion_track()
                .unwrap()
                .companion_unavailable
        );

        std::fs::remove_file(&audio).unwrap();
        assert!(!refresh_companions(&mut project));
        let track = project.segments[0].companion_track().unwrap();
        assert!(track.companion_unavailable);
        assert!(track.companion.is_some(), "the association is retained");
        assert!(
            effective_segment_sources(
                &project.segments[0],
                SegmentSolo {
                    segment_track: Some(COMPANION_TRACK_ID_BASE),
                    any_lane_soloed: false,
                },
            )
            .is_empty(),
            "a missing microphone is silently silent"
        );
    }
}
