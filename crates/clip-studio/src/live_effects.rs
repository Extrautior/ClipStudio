//! Live mpv effects for the editor preview.
//!
//! The builder is deliberately pure. It translates the current project frame
//! into an mpv video-filter graph and/or ASS overlay, and leaves process and IPC
//! ownership to the playback controller. No media is encoded and no external
//! FFmpeg process is started.
//!
//! mpv runs user video filters before its automatic display-matrix rotation. If
//! the source needs rotation, [LiveEffectPlan::mpv_properties] therefore asks
//! the caller to set `video-rotate=no`; the graph then applies the same
//! orientation explicitly before crop and transform filters. Text-only effects
//! do not take this path: ASS is composited after mpv's normal orientation.
//!
//! Blur uses the libavfilter bridge in the persistent mpv process. The pinned
//! mpv fallback reports `d3d11va-copy` while that graph is active, so decoding
//! remains hardware accelerated even though the frames cross into CPU filters.
//! A clean segment installs neither a video filter nor an overlay.
//!
//! mpv rebases lavfi timestamps to zero when it restarts after a seek. Blur
//! regions are therefore installed only while active, and `next_change_ms`
//! tells the caller when to replace the graph. This avoids exporting a stale
//! timeline expression against a resettable PTS clock.

use anyhow::{Result, ensure};
use noisetoggle_clip_studio::playback::{AssOverlay, Command, MediaInfo, VideoFilter};
use noisetoggle_clip_studio::project::{BlurRegion, FitMode, Project};
use noisetoggle_clip_studio::text_render;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

/// Stable mpv label. Replacing it updates the graph without touching other
/// user filters.
pub const VIDEO_FILTER_LABEL: &str = "noisetoggle_live_effects";
/// Stable OSD overlay identifier. Updates replace the previous effect overlay.
pub const ASS_OVERLAY_ID: i64 = 0x4e54_4546;
/// Stable OSD identifier for the editor selection rectangle.
pub const SELECTION_OVERLAY_ID: i64 = 0x4e54_5345;
/// Keeps selection chrome above every caption event.
pub const SELECTION_OVERLAY_Z: i32 = 1_000;
/// mpv's "allow the container display matrix" setting.
pub const VIDEO_ROTATE_AUTO: &str = "0";

const MAX_BLUR_RADIUS: u32 = 100;
const MAX_IPC_PAYLOAD: usize = 64 * 1024;

/// Canvas coordinates used by both the export graph and the preview overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TargetGeometry {
    pub width: u32,
    pub height: u32,
}

impl TargetGeometry {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    fn validate(self) -> Result<()> {
        ensure!(
            self.width > 0 && self.height > 0,
            "live-preview target dimensions must be positive"
        );
        Ok(())
    }
}

/// A pixel rectangle inside a rendered frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl PixelRect {
    pub fn right(self) -> u32 {
        self.x + self.width
    }

    pub fn bottom(self) -> u32 {
        self.y + self.height
    }
}

/// Maps a normalized blur region to the even-aligned pixel rectangle used by
/// both the committed libavfilter graph and the interactive blur patch.
///
/// The rectangle is clamped inside `target` and each edge is rounded down to an
/// even pixel so 4:2:0 chroma stays aligned. Width and height are at least two
/// pixels.
pub fn blur_pixel_rect(region: &BlurRegion, target: TargetGeometry) -> PixelRect {
    let x =
        ((region.x * target.width as f64).round() as u32).min(target.width.saturating_sub(2)) & !1;
    let y = ((region.y * target.height as f64).round() as u32).min(target.height.saturating_sub(2))
        & !1;
    let width = (((region.width * target.width as f64).round() as u32)
        .min(target.width.saturating_sub(x))
        .max(2))
        & !1;
    let height = (((region.height * target.height as f64).round() as u32)
        .min(target.height.saturating_sub(y))
        .max(2))
        & !1;
    PixelRect {
        x,
        y,
        width: width.max(2),
        height: height.max(2),
    }
}

/// Blur radius in target pixels for a region, clamped the same way as the
/// committed graph.
pub fn blur_radius_px(region: &BlurRegion, rect: PixelRect) -> u32 {
    (region.strength.round() as u32)
        .clamp(1, MAX_BLUR_RADIUS)
        .min(rect.width.min(rect.height) / 2)
        .max(1)
}

/// Maximum edge length of the reduced-resolution texture used for the
/// interactive blur. Full-resolution 1440p patches cost several times more and
/// look identical once the texture is scaled back up during a pointer drag.
pub const INTERACTIVE_BLUR_MAX_DIM: u32 = 384;

/// Geometry for one interactive blur patch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlurPatchLayout {
    /// Source rectangle in the cached frame.
    pub rect: PixelRect,
    /// Committed blur radius in source pixels.
    pub radius: u32,
    /// Reduced texture dimensions.
    pub texture_width: u32,
    pub texture_height: u32,
    /// Radius scaled into the reduced texture.
    pub texture_radius: u32,
}

/// Aspect-preserving reduced size bounded by `max_dim`, at least 2x2.
pub fn interactive_dimensions(width: u32, height: u32, max_dim: u32) -> (u32, u32) {
    let width = width.max(2);
    let height = height.max(2);
    let max_dim = max_dim.max(2);
    if width <= max_dim && height <= max_dim {
        return (width, height);
    }
    let scale = max_dim as f64 / width.max(height) as f64;
    (
        ((width as f64 * scale).round() as u32).max(2),
        ((height as f64 * scale).round() as u32).max(2),
    )
}

/// Plans the reduced-resolution patch for a region on a frame of `frame` size.
pub fn blur_patch_layout(region: &BlurRegion, frame: TargetGeometry) -> Result<BlurPatchLayout> {
    ensure!(
        frame.width > 0 && frame.height > 0,
        "interactive blur needs a positive frame size"
    );
    ensure!(
        region.width > 0.0 && region.height > 0.0 && region.strength > 0.0,
        "interactive blur needs a positive region and strength"
    );
    let rect = blur_pixel_rect(region, frame);
    ensure!(
        rect.right() <= frame.width && rect.bottom() <= frame.height,
        "interactive blur region exceeds the frame"
    );
    let radius = blur_radius_px(region, rect);
    let (texture_width, texture_height) =
        interactive_dimensions(rect.width, rect.height, INTERACTIVE_BLUR_MAX_DIM);
    let scale = texture_width as f64 / rect.width as f64;
    let texture_radius = ((radius as f64 * scale).round() as u32)
        .max(1)
        .min(texture_width.min(texture_height) / 2)
        .max(1);
    Ok(BlurPatchLayout {
        rect,
        radius,
        texture_width,
        texture_height,
        texture_radius,
    })
}

/// Extracts and blurs a region of a cached RGBA frame at reduced resolution.
///
/// The result is `texture_width * texture_height * 4` bytes and can be uploaded
/// directly into a reusable egui texture. Two box passes approximate the
/// committed `boxblur=luma_power=2` filter.
pub fn render_blur_patch(
    frame: &[u8],
    frame_width: u32,
    frame_height: u32,
    layout: &BlurPatchLayout,
) -> Result<Vec<u8>> {
    let expected = frame_width as usize * frame_height as usize * 4;
    ensure!(
        frame.len() == expected,
        "cached frame must contain {expected} RGBA bytes, got {}",
        frame.len()
    );
    ensure!(
        layout.rect.right() <= frame_width && layout.rect.bottom() <= frame_height,
        "interactive blur patch is outside the cached frame"
    );
    let mut patch = downscale_region_rgba(
        frame,
        frame_width as usize,
        frame_height as usize,
        layout.rect,
        layout.texture_width as usize,
        layout.texture_height as usize,
    );
    box_blur_rgba(
        &mut patch,
        layout.texture_width as usize,
        layout.texture_height as usize,
        layout.texture_radius,
        2,
    );
    Ok(patch)
}

/// Fraction of sampled pixels that differ between two same-sized frames,
/// measured inside and outside a normalized region.
///
/// The interactive blur preview captures the dragged frame twice while a
/// gesture starts: once before the dragged region is removed from the filter
/// graph and once after. A paused re-decode is asynchronous, so the "clean"
/// capture can be served from the frame still on screen. Comparing the two
/// coarse grids tells the caller whether the exclusion actually rendered:
/// removing a blur changes pixels inside the region, while an unchanged frame
/// changes none. A frame advance instead changes both areas, which is why the
/// outside ratio is reported too.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RegionChange {
    pub inside: f32,
    pub outside: f32,
    pub outside_samples: u32,
}

/// Channel difference (0..=255) treated as a changed pixel.
const REGION_CHANGE_THRESHOLD: u8 = 8;
/// Coarse grid resolution used by [`region_change`].
const REGION_CHANGE_GRID: u32 = 48;

/// Samples both frames on a coarse grid and reports how much of `region`
/// changed against the rest of the frame. Returns `None` for mismatched or
/// undersized buffers and for a collapsed region.
pub fn region_change(
    before: &[u8],
    after: &[u8],
    width: u32,
    height: u32,
    region: [f64; 4],
) -> Option<RegionChange> {
    if width == 0 || height == 0 {
        return None;
    }
    let expected = width as usize * height as usize * 4;
    if before.len() < expected || after.len() < expected {
        return None;
    }
    if !region.into_iter().all(f64::is_finite) {
        return None;
    }
    let left = (region[0].clamp(0.0, 1.0) * width as f64).floor();
    let top = (region[1].clamp(0.0, 1.0) * height as f64).floor();
    let right = ((region[0] + region[2]).clamp(0.0, 1.0) * width as f64).ceil();
    let bottom = ((region[1] + region[3]).clamp(0.0, 1.0) * height as f64).ceil();
    if right <= left || bottom <= top {
        return None;
    }
    let step = (width.min(height) / REGION_CHANGE_GRID).max(1);
    let mut inside_changed = 0u32;
    let mut inside_samples = 0u32;
    let mut outside_changed = 0u32;
    let mut outside_samples = 0u32;
    let mut y = step / 2;
    while y < height {
        let mut x = step / 2;
        while x < width {
            let offset = (y as usize * width as usize + x as usize) * 4;
            let changed = before[offset..offset + 3]
                .iter()
                .zip(&after[offset..offset + 3])
                .any(|(a, b)| a.abs_diff(*b) > REGION_CHANGE_THRESHOLD);
            if f64::from(x) >= left
                && f64::from(x) < right
                && f64::from(y) >= top
                && f64::from(y) < bottom
            {
                inside_samples += 1;
                inside_changed += u32::from(changed);
            } else {
                outside_samples += 1;
                outside_changed += u32::from(changed);
            }
            x += step;
        }
        y += step;
    }
    if inside_samples == 0 {
        return None;
    }
    Some(RegionChange {
        inside: inside_changed as f32 / inside_samples as f32,
        outside: if outside_samples == 0 {
            0.0
        } else {
            outside_changed as f32 / outside_samples as f32
        },
        outside_samples,
    })
}

/// Whether a clean capture demonstrably differs from the pre-exclusion frame.
///
/// `true` when the region changed and the rest of the frame did not: the
/// exclusion re-rendered. A whole-frame change (the video advanced) is not
/// evidence, so it stays `false` and the caller captures again.
pub fn clean_capture_rendered(change: &RegionChange) -> bool {
    change.inside >= 0.15 && (change.outside < 0.05 || change.inside >= change.outside * 4.0)
}

/// Area-averaged RGBA downscale of `rect` into a `dw * dh` buffer.
pub fn downscale_region_rgba(
    source: &[u8],
    source_width: usize,
    source_height: usize,
    rect: PixelRect,
    dw: usize,
    dh: usize,
) -> Vec<u8> {
    let dw = dw.max(1);
    let dh = dh.max(1);
    let mut out = vec![0u8; dw * dh * 4];
    if rect.width == 0
        || rect.height == 0
        || source_width == 0
        || source_height == 0
        || rect.right() as usize > source_width
        || rect.bottom() as usize > source_height
    {
        return out;
    }
    for dy in 0..dh {
        let y0 = rect.y as usize + dy * rect.height as usize / dh;
        let y1 = (rect.y as usize + (dy + 1) * rect.height as usize / dh).max(y0 + 1);
        for dx in 0..dw {
            let x0 = rect.x as usize + dx * rect.width as usize / dw;
            let x1 = (rect.x as usize + (dx + 1) * rect.width as usize / dw).max(x0 + 1);
            let mut sums = [0u32; 4];
            let mut count = 0u32;
            for y in y0..y1.min(source_height) {
                let row = y * source_width * 4;
                for x in x0..x1.min(source_width) {
                    let index = row + x * 4;
                    for channel in 0..4 {
                        sums[channel] += u32::from(source[index + channel]);
                    }
                    count += 1;
                }
            }
            let target = (dy * dw + dx) * 4;
            if count == 0 {
                continue;
            }
            for (channel, sum) in sums.into_iter().enumerate() {
                out[target + channel] = ((sum + count / 2) / count) as u8;
            }
        }
    }
    out
}

/// Separable box blur with edge renormalisation. `passes` applications of a
/// horizontal and vertical box pass approximate FFmpeg's `luma_power` count.
pub fn box_blur_rgba(image: &mut [u8], width: usize, height: usize, radius: u32, passes: u32) {
    if width == 0 || height == 0 || radius == 0 || passes == 0 {
        return;
    }
    let expected = width * height * 4;
    if image.len() != expected {
        return;
    }
    let mut scratch = vec![0u8; expected];
    for _ in 0..passes {
        blur_rows(image, &mut scratch, width, height, radius as usize);
        blur_columns(&scratch, image, width, height, radius as usize);
    }
}

fn blur_rows(source: &[u8], target: &mut [u8], width: usize, height: usize, radius: usize) {
    let radius = radius.min(width.saturating_sub(1));
    if radius == 0 {
        target.copy_from_slice(source);
        return;
    }
    for y in 0..height {
        let row = y * width * 4;
        let mut sums = [0u32; 4];
        let initial_end = radius.min(width - 1);
        for x in 0..=initial_end {
            let index = row + x * 4;
            for channel in 0..4 {
                sums[channel] += u32::from(source[index + channel]);
            }
        }
        let mut count = (initial_end + 1) as u32;
        for x in 0..width {
            let index = row + x * 4;
            for channel in 0..4 {
                target[index + channel] = ((sums[channel] + count / 2) / count) as u8;
            }
            if let Some(remove) = x.checked_sub(radius) {
                let index = row + remove * 4;
                for channel in 0..4 {
                    sums[channel] -= u32::from(source[index + channel]);
                }
                count -= 1;
            }
            let add = x + radius + 1;
            if add < width {
                let index = row + add * 4;
                for channel in 0..4 {
                    sums[channel] += u32::from(source[index + channel]);
                }
                count += 1;
            }
        }
    }
}

fn blur_columns(source: &[u8], target: &mut [u8], width: usize, height: usize, radius: usize) {
    let radius = radius.min(height.saturating_sub(1));
    if radius == 0 {
        target.copy_from_slice(source);
        return;
    }
    for x in 0..width {
        let column = x * 4;
        let mut sums = [0u32; 4];
        let initial_end = radius.min(height - 1);
        for y in 0..=initial_end {
            let index = y * width * 4 + column;
            for channel in 0..4 {
                sums[channel] += u32::from(source[index + channel]);
            }
        }
        let mut count = (initial_end + 1) as u32;
        for y in 0..height {
            let index = y * width * 4 + column;
            for channel in 0..4 {
                target[index + channel] = ((sums[channel] + count / 2) / count) as u8;
            }
            if let Some(remove) = y.checked_sub(radius) {
                let index = remove * width * 4 + column;
                for channel in 0..4 {
                    sums[channel] -= u32::from(source[index + channel]);
                }
                count -= 1;
            }
            let add = y + radius + 1;
            if add < height {
                let index = add * width * 4 + column;
                for channel in 0..4 {
                    sums[channel] += u32::from(source[index + channel]);
                }
                count += 1;
            }
        }
    }
}

/// Latest-wins queue for interactive updates. Pointer events can arrive faster
/// than the renderer; only the newest geometry is ever applied.
#[derive(Clone, Debug)]
pub struct LatestWins<T> {
    sequence: u64,
    pending: Option<(u64, T)>,
}

impl<T> Default for LatestWins<T> {
    fn default() -> Self {
        Self {
            sequence: 0,
            pending: None,
        }
    }
}

impl<T> LatestWins<T> {
    /// Queues `value`, replacing any older pending value. Returns its sequence.
    pub fn push(&mut self, value: T) -> u64 {
        self.sequence += 1;
        self.pending = Some((self.sequence, value));
        self.sequence
    }

    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Borrows the newest pending value without consuming it.
    pub fn latest(&self) -> Option<&T> {
        self.pending.as_ref().map(|(_, value)| value)
    }

    /// Removes and returns the newest pending value.
    pub fn take(&mut self) -> Option<(u64, T)> {
        self.pending.take()
    }
}

/// Minimum-interval gate used to throttle interactive updates to the display
/// refresh instead of the raw pointer event rate.
#[derive(Clone, Copy, Debug)]
pub struct RateGate {
    interval: Duration,
    next: Option<Instant>,
}

impl RateGate {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            next: None,
        }
    }

    pub fn ready(&self, now: Instant) -> bool {
        self.next.is_none_or(|next| now >= next)
    }

    pub fn mark(&mut self, now: Instant) {
        self.next = Some(now + self.interval);
    }

    pub fn reset(&mut self) {
        self.next = None;
    }
}

impl Default for RateGate {
    fn default() -> Self {
        Self::new(Duration::ZERO)
    }
}

/// Identity of a cached frozen frame. Any field changing invalidates it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BlurFrameKey {
    pub segment_index: usize,
    pub source_ms: u64,
    pub width: u32,
    pub height: u32,
}

impl BlurFrameKey {
    pub fn new(segment_index: usize, source_ms: u64, width: u32, height: u32) -> Self {
        Self {
            segment_index,
            source_ms,
            width,
            height,
        }
    }
}

/// Geometry and colour facts that are not present in the library's compact
/// `MediaInfo` type.
///
/// The minimum reliable integration path uses only `MediaInfo.width` and
/// `MediaInfo.height`. Rotation, pixel aspect ratio and HDR require a richer
/// FFprobe source record; their defaults here describe an upright SDR source.
/// `rotation_degrees` uses FFprobe's signed display rotation. The sample aspect
/// ratio is not baked into the coded dimensions.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceGeometry {
    pub coded_width: u32,
    pub coded_height: u32,
    pub rotation_degrees: i32,
    pub sample_aspect_ratio: (u32, u32),
    pub hdr: bool,
}

impl SourceGeometry {
    /// Builds display dimensions from a coded size, sample aspect ratio and
    /// quarter-turn display metadata.
    pub fn from_coded(
        coded_width: u32,
        coded_height: u32,
        rotation_degrees: i32,
        sample_aspect_ratio: (u32, u32),
        hdr: bool,
    ) -> Result<Self> {
        ensure!(
            coded_width > 0 && coded_height > 0,
            "source dimensions must be positive"
        );
        let normalised = normalise_rotation(rotation_degrees)?;
        Ok(Self {
            coded_width,
            coded_height,
            rotation_degrees: normalised,
            sample_aspect_ratio,
            hdr,
        })
    }

    /// Uses mpv's coded video geometry, including display rotation and pixel
    /// aspect ratio. HDR remains outside `playback::MediaInfo`; callers that
    /// know it should use [`Self::from_coded`] so tone mapping is represented.
    pub fn from_playback(media: &MediaInfo) -> Result<Self> {
        let geometry = &media.coded_geometry;
        let width = geometry
            .width
            .or(media.width)
            .filter(|value| *value > 0)
            .ok_or_else(|| anyhow::anyhow!("mpv has not reported a positive video width"))?;
        let height = geometry
            .height
            .or(media.height)
            .filter(|value| *value > 0)
            .ok_or_else(|| anyhow::anyhow!("mpv has not reported a positive video height"))?;
        let rotation = geometry.rotation.unwrap_or(0);
        let sample_aspect_ratio = geometry
            .pixel_aspect_ratio
            .or(media.display_geometry.pixel_aspect_ratio)
            .filter(|value| value.is_finite() && *value > 0.0)
            .map_or((1, 1), |value| {
                ((value * 10_000.0).round().max(1.0) as u32, 10_000)
            });
        Self::from_coded(width, height, rotation, sample_aspect_ratio, false)
    }

    /// Convenience constructor for square-pixel, upright recordings.
    #[cfg(test)]
    pub fn upright(width: u32, height: u32) -> Self {
        Self {
            coded_width: width,
            coded_height: height,
            rotation_degrees: 0,
            sample_aspect_ratio: (1, 1),
            hdr: false,
        }
    }

    pub fn display_dimensions(&self) -> (u32, u32) {
        let denominator = u64::from(self.sample_aspect_ratio.1.max(1));
        let display_width = u64::from(self.coded_width)
            .saturating_mul(u64::from(self.sample_aspect_ratio.0))
            .saturating_add(denominator / 2)
            / denominator;
        let display_width = display_width.clamp(1, u64::from(u32::MAX)) as u32;
        if matches!(self.rotation_degrees.rem_euclid(360), 90 | 270) {
            (self.coded_height, display_width)
        } else {
            (display_width, self.coded_height)
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.coded_width > 0
                && self.coded_height > 0
                && self.display_dimensions().0 > 0
                && self.display_dimensions().1 > 0,
            "live-preview source dimensions must be positive"
        );
        normalise_rotation(self.rotation_degrees)?;
        ensure!(
            self.sample_aspect_ratio.0 > 0 && self.sample_aspect_ratio.1 > 0,
            "live-preview sample aspect ratio must be positive"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveEffectOptions {
    pub allow_upscale: bool,
    /// Apply the export path's BT.2020/PQ or HLG to BT.709 tone map.
    pub tone_map_hdr_to_sdr: bool,
    /// Allow the software libavfilter bridge. The transport remains usable
    /// with this disabled for text-only and clean compositions.
    pub allow_cpu_filters: bool,
}

impl Default for LiveEffectOptions {
    fn default() -> Self {
        Self {
            allow_upscale: false,
            tone_map_hdr_to_sdr: false,
            allow_cpu_filters: true,
        }
    }
}

/// Selects how the current frame is produced. This is useful for diagnostics
/// and for telling the caller whether it must apply mpv property overrides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveEffectPath {
    Source,
    GpuAss,
    LavfiCpu,
    LavfiCpuAndGpuAss,
}

/// A property that must be set before the matching video-filter graph is used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MpvPropertyOverride {
    pub name: &'static str,
    pub value: String,
}

/// Everything needed to render the current preview position.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveEffectPlan {
    pub timeline_ms: u64,
    pub segment_index: usize,
    pub target: TargetGeometry,
    pub path: LiveEffectPath,
    pub video_filter: Option<VideoFilter>,
    pub ass_overlay: Option<AssOverlay>,
    pub mpv_properties: Vec<MpvPropertyOverride>,
    /// Content identity. Equal fingerprints need no IPC update.
    pub fingerprint: u64,
    /// Next timeline boundary at which the video filter or ASS content can
    /// change while playback continues.
    pub next_change_ms: Option<u64>,
}

/// Ordered transport actions for moving to a new live plan.
#[derive(Clone, Debug, PartialEq)]
pub enum LiveEffectCommand {
    Property(MpvPropertyOverride),
    Playback(Command),
}

impl LiveEffectPlan {
    #[cfg(test)]
    pub fn is_clean(&self) -> bool {
        self.video_filter.is_none() && self.ass_overlay.is_none()
    }
}

/// Builds the empty source composition used while direct crop editing is
/// active. No video filter or text overlay is installed, and mpv keeps its
/// automatic display-matrix rotation so the complete upright source remains
/// visible beneath the crop selection overlay.
pub fn source_only_plan(
    segment_index: usize,
    timeline_ms: u64,
    target: TargetGeometry,
) -> LiveEffectPlan {
    let video_filter = None;
    let ass_overlay = None;
    let mpv_properties = vec![MpvPropertyOverride {
        name: "video-rotate",
        value: VIDEO_ROTATE_AUTO.to_owned(),
    }];
    let fingerprint = fingerprint(&video_filter, &ass_overlay, &mpv_properties, target);
    LiveEffectPlan {
        timeline_ms,
        segment_index,
        target,
        path: LiveEffectPath::Source,
        video_filter,
        ass_overlay,
        mpv_properties,
        fingerprint,
        next_change_ms: None,
    }
}

/// Builds only the ASS text overlay for an active pointer drag. The matching
/// text event receives the provisional position and size from `override`
/// without cloning or mutating the project. The result uses the normal live
/// text overlay ID, so applying it leaves video filters and selection chrome
/// untouched.
pub fn text_overlay_for_drag(
    project: &Project,
    timeline_ms: u64,
    target: TargetGeometry,
    override_text: (u64, f64, f64, u32),
) -> Result<Option<AssOverlay>> {
    target.validate()?;
    let (id, x, y, font_size) = override_text;
    ensure!(
        x.is_finite() && y.is_finite() && font_size > 0,
        "dragged text position and size must be finite and positive"
    );

    let mut events = Vec::new();
    for overlay in project
        .overlays
        .iter()
        .filter(|overlay| overlay.is_active_at(timeline_ms) && !overlay.text.is_empty())
    {
        if overlay.id == id {
            let mut dragged = overlay.clone();
            dragged.x = x;
            dragged.y = y;
            dragged.font_size = font_size;
            events.extend(text_render::events(&dragged, target.width, target.height)?);
        } else {
            events.extend(text_render::events(overlay, target.width, target.height)?);
        }
    }
    if events.is_empty() {
        return Ok(None);
    }
    let script = events.join("\n");
    ensure!(
        script.len() <= MAX_IPC_PAYLOAD,
        "dragged live-preview ASS overlay exceeds the mpv IPC payload limit"
    );
    Ok(Some(AssOverlay::new(
        ASS_OVERLAY_ID,
        script,
        target.width,
        target.height,
    )))
}

/// Builds the live composition for one segment and timeline position.
///
/// Callers should cache the last plan and use [`commands_from`] so an unchanged
/// fingerprint does not replace an active mpv filter. The overlay and blur are
/// materialised for the current timeline instant; `next_change_ms` identifies
/// when the caller must rebuild while playing.
pub fn build(
    project: &Project,
    segment_index: usize,
    timeline_ms: u64,
    source: &SourceGeometry,
    target: TargetGeometry,
    options: LiveEffectOptions,
) -> Result<LiveEffectPlan> {
    build_inner(
        project,
        segment_index,
        timeline_ms,
        source,
        target,
        options,
        None,
    )
}

/// Builds the live composition with one blur region omitted.
///
/// The editor uses this while a blur is being drawn, moved or resized: the
/// committed graph keeps every other effect, the drag is rendered as a cached
/// interactive patch, and the authoritative graph is rebuilt on release.
pub fn build_excluding_blur(
    project: &Project,
    segment_index: usize,
    timeline_ms: u64,
    source: &SourceGeometry,
    target: TargetGeometry,
    options: LiveEffectOptions,
    excluded: Option<u64>,
) -> Result<LiveEffectPlan> {
    build_inner(
        project,
        segment_index,
        timeline_ms,
        source,
        target,
        options,
        excluded,
    )
}

fn build_inner(
    project: &Project,
    segment_index: usize,
    timeline_ms: u64,
    source: &SourceGeometry,
    target: TargetGeometry,
    options: LiveEffectOptions,
    excluded: Option<u64>,
) -> Result<LiveEffectPlan> {
    project.validate()?;
    source.validate()?;
    target.validate()?;
    let segment = project
        .segments
        .get(segment_index)
        .ok_or_else(|| anyhow::anyhow!("live-preview segment {segment_index} does not exist"))?;
    let map = project.timeline_map();
    let span = map
        .spans
        .iter()
        .find(|span| span.segment_index == segment_index)
        .ok_or_else(|| anyhow::anyhow!("segment {segment_index} has no timeline span"))?;
    let review_ms = timeline_ms
        .max(span.timeline_start_ms)
        .min(span.timeline_end_ms.saturating_sub(1));

    let active_blurs = project
        .blur_regions
        .iter()
        .filter(|region| region.is_active_at(review_ms))
        .filter(|region| excluded != Some(region.id))
        .collect::<Vec<_>>();
    let source_ms = span.timeline_to_source(review_ms);
    let linear = visual_graph(segment, source, target, options, source_ms)?;
    let mut graph = linear.join(",");
    if !active_blurs.is_empty() {
        ensure!(
            target.width.is_multiple_of(2) && target.height.is_multiple_of(2),
            "blur preview requires even target dimensions for 4:2:0 chroma"
        );
        let pixel_format = if source.hdr && !options.tone_map_hdr_to_sdr {
            "yuv420p10le"
        } else {
            "yuv420p"
        };
        let format_filter = format!("format={pixel_format}");
        if !graph.ends_with(&format_filter) {
            if !graph.is_empty() {
                graph.push(',');
            }
            graph.push_str(&format_filter);
        }
    }
    let mut previous_blur = None;
    for (index, region) in active_blurs.iter().enumerate() {
        let output_label = (index + 1 < active_blurs.len()).then(|| format!("nt_blur_out_{index}"));
        previous_blur = append_blur(
            &mut graph,
            previous_blur.as_deref(),
            region,
            target,
            index,
            output_label.as_deref(),
        )?;
    }
    let graph = if graph.is_empty() {
        None
    } else {
        ensure!(
            options.allow_cpu_filters,
            "this live transform needs mpv's CPU libavfilter bridge"
        );
        Some(graph)
    };

    let ass_overlay = build_ass(project, review_ms, target)?;
    if let Some(graph) = &graph {
        ensure!(
            graph.len() <= MAX_IPC_PAYLOAD,
            "live-preview video graph exceeds the mpv IPC payload limit"
        );
    }
    let video_filter = graph.map(|graph| VideoFilter::new(VIDEO_FILTER_LABEL, graph));
    let rotation_in_graph = video_filter.is_some() && source.rotation_degrees.rem_euclid(360) != 0;
    let mpv_properties = vec![MpvPropertyOverride {
        name: "video-rotate",
        value: if rotation_in_graph {
            "no".to_owned()
        } else {
            VIDEO_ROTATE_AUTO.to_owned()
        },
    }];
    let path = match (video_filter.is_some(), ass_overlay.is_some()) {
        (false, false) => LiveEffectPath::Source,
        (false, true) => LiveEffectPath::GpuAss,
        (true, false) => LiveEffectPath::LavfiCpu,
        (true, true) => LiveEffectPath::LavfiCpuAndGpuAss,
    };
    let next_change_ms = next_change_ms(
        project,
        span.timeline_start_ms,
        span.timeline_end_ms,
        review_ms,
    );
    let fingerprint = fingerprint(&video_filter, &ass_overlay, &mpv_properties, target);

    Ok(LiveEffectPlan {
        timeline_ms: review_ms,
        segment_index,
        target,
        path,
        video_filter,
        ass_overlay,
        mpv_properties,
        fingerprint,
        next_change_ms,
    })
}

/// Produces the minimal mpv commands needed to move from `previous` to
/// `current`. A clean plan does not clear filters that were never installed.
pub fn commands_from(previous: Option<&LiveEffectPlan>, current: &LiveEffectPlan) -> Vec<Command> {
    let mut commands = Vec::new();
    match (
        previous.and_then(|plan| plan.video_filter.as_ref()),
        current.video_filter.as_ref(),
    ) {
        (Some(previous), Some(current)) if previous != current => {
            commands.push(Command::SetVideoFilter(current.clone()));
        }
        (None, Some(current)) => commands.push(Command::SetVideoFilter(current.clone())),
        (Some(_), None) => commands.push(Command::ClearVideoFilter(VIDEO_FILTER_LABEL.to_owned())),
        _ => {}
    }
    match (
        previous.and_then(|plan| plan.ass_overlay.as_ref()),
        current.ass_overlay.as_ref(),
    ) {
        (Some(previous), Some(current)) if previous != current => {
            commands.push(Command::SetAssOverlay(current.clone()));
        }
        (None, Some(current)) => commands.push(Command::SetAssOverlay(current.clone())),
        (Some(_), None) => commands.push(Command::ClearAssOverlay(ASS_OVERLAY_ID)),
        _ => {}
    }
    commands
}

/// Properties that changed between plans. The caller must apply these through
/// the playback transport before replacing the video filter. In particular,
/// transitioning to `video-rotate=0` restores automatic display-matrix
/// orientation after a rotated lavfi graph has been removed.
pub fn property_updates_from(
    previous: Option<&LiveEffectPlan>,
    current: &LiveEffectPlan,
) -> Vec<MpvPropertyOverride> {
    let previous = previous
        .map(|plan| plan.mpv_properties.as_slice())
        .unwrap_or_default();
    current
        .mpv_properties
        .iter()
        .filter(|property| !previous.contains(property))
        .cloned()
        .collect()
}

/// Ordered actions for the playback controller. A manual-orientation graph is
/// entered after disabling mpv's display rotation, while a graph is cleared
/// before automatic orientation is restored.
pub fn update_from(
    previous: Option<&LiveEffectPlan>,
    current: &LiveEffectPlan,
) -> Vec<LiveEffectCommand> {
    let properties = property_updates_from(previous, current);
    let commands = commands_from(previous, current);
    let was_manual = previous.is_some_and(|plan| {
        plan.mpv_properties
            .iter()
            .any(|property| property.name == "video-rotate" && property.value == "no")
    });
    let is_manual = current
        .mpv_properties
        .iter()
        .any(|property| property.name == "video-rotate" && property.value == "no");

    let mut update = Vec::new();
    if is_manual {
        update.extend(properties.into_iter().map(LiveEffectCommand::Property));
        update.extend(commands.into_iter().map(LiveEffectCommand::Playback));
    } else if was_manual {
        update.extend(commands.into_iter().map(LiveEffectCommand::Playback));
        update.extend(properties.into_iter().map(LiveEffectCommand::Property));
    } else {
        update.extend(properties.into_iter().map(LiveEffectCommand::Property));
        update.extend(commands.into_iter().map(LiveEffectCommand::Playback));
    }
    update
}

/// Whether a paused preview needs a transport re-decode after this plan update.
///
/// mpv redraws the paused frame when a video filter graph changes, so edits
/// within the same filter path (moving or resizing a blur, changing its
/// strength, or adjusting colour) do not need a seek. Entering or leaving the
/// CPU filter path changes the decoder configuration, and a copyback switch
/// needs one frame from the new decoder before the graph is shown.
pub fn paused_redecode_required(
    previous: Option<&LiveEffectPlan>,
    current: &LiveEffectPlan,
    decoder_switched: bool,
) -> bool {
    decoder_switched
        || previous.is_some_and(|plan| plan.video_filter.is_some())
            != current.video_filter.is_some()
}

/// Builds the transparent interaction overlay for the selected text or blur
/// bounds. `bounds` is normalized `[x, y, width, height]` in target-canvas
/// coordinates. Corner handles are drawn when the box is large enough to show
/// them.
pub fn selection_overlay(bounds: Option<[f64; 4]>, target: TargetGeometry) -> Option<AssOverlay> {
    selection_overlay_with_handles(bounds, target, true)
}

/// Same as [`selection_overlay`], with explicit control over corner handles.
pub fn selection_overlay_with_handles(
    bounds: Option<[f64; 4]>,
    target: TargetGeometry,
    show_handles: bool,
) -> Option<AssOverlay> {
    if target.validate().is_err() {
        return None;
    }
    let [x, y, width, height] = bounds?;
    if ![x, y, width, height].into_iter().all(f64::is_finite) || width <= 0.0 || height <= 0.0 {
        return None;
    }
    let left = (x.max(0.0) * target.width as f64)
        .round()
        .clamp(0.0, target.width as f64);
    let top = (y.max(0.0) * target.height as f64)
        .round()
        .clamp(0.0, target.height as f64);
    let right = ((x + width).min(1.0) * target.width as f64)
        .round()
        .clamp(0.0, target.width as f64);
    let bottom = ((y + height).min(1.0) * target.height as f64)
        .round()
        .clamp(0.0, target.height as f64);
    if right <= left || bottom <= top {
        return None;
    }

    let mut events = vec![format!(
        "{{\\an7\\pos(0,0)\\p1\\bord2\\shad0\\1a&HFF&\\3c&HE2DDDA&\\3a&H00&}}m {left} {top} l {right} {top} {right} {bottom} {left} {bottom}"
    )];
    let box_width = right - left;
    let box_height = bottom - top;
    let handle = 8.0_f64.min(box_width / 3.0).min(box_height / 3.0);
    if show_handles && handle >= 4.0 {
        let half = handle / 2.0;
        let corners = [(left, top), (right, top), (left, bottom), (right, bottom)];
        let mut drawing = String::new();
        for (x, y) in corners {
            let x0 = (x - half).clamp(0.0, target.width as f64);
            let y0 = (y - half).clamp(0.0, target.height as f64);
            let x1 = (x + half).clamp(0.0, target.width as f64);
            let y1 = (y + half).clamp(0.0, target.height as f64);
            drawing.push_str(&format!("m {x0} {y0} l {x1} {y0} {x1} {y1} {x0} {y1} "));
        }
        events.push(format!(
            "{{\\an7\\pos(0,0)\\p1\\bord1\\shad0\\1c&HE2DDDA&\\1a&H00&\\3c&H000000&\\3a&H00&}}{drawing}"
        ));
    }
    Some(AssOverlay {
        id: SELECTION_OVERLAY_ID,
        data: events.join("\n"),
        res_x: target.width,
        res_y: target.height,
        z: SELECTION_OVERLAY_Z,
    })
}

/// Builds the direct crop editor's OSD overlay. `bounds` is the retained
/// normalized `[x, y, width, height]` rectangle in source-canvas coordinates.
/// The excluded area is dimmed and the retained rectangle has a border plus
/// corner and edge-midpoint handles. The stable selection ID makes successive
/// pointer updates replace the previous crop chrome.
pub fn crop_selection_overlay(bounds: [f64; 4], target: TargetGeometry) -> Option<AssOverlay> {
    if target.validate().is_err() {
        return None;
    }
    let [x, y, width, height] = bounds;
    if ![x, y, width, height].into_iter().all(f64::is_finite) || width <= 0.0 || height <= 0.0 {
        return None;
    }

    let target_width = target.width as f64;
    let target_height = target.height as f64;
    let left = (x.max(0.0) * target_width).round().clamp(0.0, target_width);
    let top = (y.max(0.0) * target_height)
        .round()
        .clamp(0.0, target_height);
    let right = ((x + width).min(1.0) * target_width)
        .round()
        .clamp(0.0, target_width);
    let bottom = ((y + height).min(1.0) * target_height)
        .round()
        .clamp(0.0, target_height);
    if right <= left || bottom <= top {
        return None;
    }

    let dimmed = format!(
        "{{\\an7\\pos(0,0)\\p1\\bord0\\shad0\\1c&H000000&\\1a&H60&}}m 0 0 l {target_width} 0 {target_width} {top} 0 {top} m 0 {bottom} l {target_width} {bottom} {target_width} {target_height} 0 {target_height} m 0 {top} l {left} {top} {left} {bottom} 0 {bottom} m {right} {top} l {target_width} {top} {target_width} {bottom} {right} {bottom}"
    );
    let outline = format!(
        "{{\\an7\\pos(0,0)\\p1\\bord2\\shad0\\1a&HFF&\\3c&HE2DDDA&\\3a&H00&}}m {left} {top} l {right} {top} {right} {bottom} {left} {bottom}"
    );

    let box_width = right - left;
    let box_height = bottom - top;
    let handle = 10.0_f64.min(box_width / 3.0).min(box_height / 3.0);
    let half = handle / 2.0;
    let center_x = left + box_width / 2.0;
    let center_y = top + box_height / 2.0;
    let handle_positions = [
        (left, top),
        (center_x, top),
        (right, top),
        (right, center_y),
        (right, bottom),
        (center_x, bottom),
        (left, bottom),
        (left, center_y),
    ];
    let mut handles = String::new();
    for (x, y) in handle_positions {
        let x0 = (x - half).clamp(0.0, target_width);
        let y0 = (y - half).clamp(0.0, target_height);
        let x1 = (x + half).clamp(0.0, target_width);
        let y1 = (y + half).clamp(0.0, target_height);
        handles.push_str(&format!("m {x0} {y0} l {x1} {y0} {x1} {y1} {x0} {y1} "));
    }
    let handles = format!(
        "{{\\an7\\pos(0,0)\\p1\\bord1\\shad0\\1c&HE2DDDA&\\1a&H00&\\3c&H000000&\\3a&H00&}}{handles}"
    );

    Some(AssOverlay {
        id: SELECTION_OVERLAY_ID,
        data: [dimmed, outline, handles].join("\n"),
        res_x: target.width,
        res_y: target.height,
        z: SELECTION_OVERLAY_Z,
    })
}

fn visual_graph(
    segment: &noisetoggle_clip_studio::project::Segment,
    source: &SourceGeometry,
    target: TargetGeometry,
    options: LiveEffectOptions,
    source_ms: u64,
) -> Result<Vec<String>> {
    let transform = &segment.transform;
    let filters = &segment.filters;
    let crop_active = transform.crop.left > 0.0
        || transform.crop.top > 0.0
        || transform.crop.right > 0.0
        || transform.crop.bottom > 0.0;
    let rotation_active = transform.rotation_degrees.rem_euclid(360.0).abs() > 0.000_1;
    let offset_active =
        transform.offset_x.abs() > 0.000_000_5 || transform.offset_y.abs() > 0.000_000_5;
    let scale_active = (transform.scale - 1.0).abs() > 0.000_000_5;
    let (display_width, display_height) = source.display_dimensions();
    let size_active = target.width != display_width || target.height != display_height;
    let colour_active = filters.enabled
        && (filters.brightness != 0.0
            || (filters.contrast - 1.0).abs() > 0.000_000_5
            || (filters.saturation - 1.0).abs() > 0.000_000_5
            || (filters.gamma - 1.0).abs() > 0.000_000_5
            || filters.sharpen != 0.0);
    let tone_map_active = source.hdr && options.tone_map_hdr_to_sdr;
    let orientation_active = source.rotation_degrees.rem_euclid(360) != 0;
    let timeline_duration = segment.timeline_duration_ms();
    let fade_active = (segment.video_fade_in_ms > 0
        && segment.video_fade_in_ms < timeline_duration)
        || (segment.video_fade_out_ms > 0 && segment.video_fade_out_ms < timeline_duration);
    if !crop_active
        && !rotation_active
        && !offset_active
        && !scale_active
        && !size_active
        && !colour_active
        && !tone_map_active
        && !orientation_active
        && !fade_active
    {
        return Ok(Vec::new());
    }

    let mut graph = Vec::new();
    append_orientation(&mut graph, source.rotation_degrees)?;
    if source.sample_aspect_ratio.0 != source.sample_aspect_ratio.1 {
        graph.push(format!(
            "scale=w={display_width}:h={display_height}:flags=lanczos,setsar=1"
        ));
    }
    if crop_active {
        graph.push(format!(
            "crop=w='iw*{:.8}':h='ih*{:.8}':x='iw*{:.8}':y='ih*{:.8}'",
            1.0 - transform.crop.left - transform.crop.right,
            1.0 - transform.crop.top - transform.crop.bottom,
            transform.crop.left,
            transform.crop.top
        ));
    }
    if rotation_active {
        graph.push(format!(
            "rotate={:.8}*PI/180:ow=rotw({:.8}*PI/180):oh=roth({:.8}*PI/180):c=black@0",
            transform.rotation_degrees, transform.rotation_degrees, transform.rotation_degrees
        ));
    }
    if tone_map_active {
        graph.push(
            "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=hable:desat=0,zscale=t=bt709:m=bt709:p=bt709:r=tv,format=yuv420p"
                .to_owned(),
        );
    }

    let box_width = ((target.width as f64 * transform.scale).round() as u32).max(2);
    let box_height = ((target.height as f64 * transform.scale).round() as u32).max(2);
    let (scale_width, scale_height, force_mode) = match transform.fit {
        FitMode::Fill if options.allow_upscale => (box_width, box_height, "increase"),
        FitMode::Fill => (
            display_width.min(box_width).max(2),
            display_height.min(box_height).max(2),
            "decrease",
        ),
        FitMode::Fit if !options.allow_upscale => (
            display_width.min(box_width).max(2),
            display_height.min(box_height).max(2),
            "decrease",
        ),
        FitMode::Fit => (box_width, box_height, "decrease"),
        FitMode::Stretch if !options.allow_upscale => (
            display_width.min(box_width).max(2),
            display_height.min(box_height).max(2),
            "disabled",
        ),
        FitMode::Stretch => (box_width, box_height, "disabled"),
    };
    if force_mode == "disabled" {
        graph.push(format!(
            "scale=w={scale_width}:h={scale_height}:flags=lanczos"
        ));
    } else {
        graph.push(format!(
            "scale=w={scale_width}:h={scale_height}:force_original_aspect_ratio={force_mode}:flags=lanczos"
        ));
    }

    let x_offset = transform.offset_x * target.width as f64;
    let y_offset = transform.offset_y * target.height as f64;
    graph.push(format!(
        "crop=w='min(iw,{})':h='min(ih,{})':x='clip((iw-ow)/2+{x_offset:.4},0,iw-ow)':y='clip((ih-oh)/2+{y_offset:.4},0,ih-oh)'",
        target.width, target.height
    ));
    graph.push(format!(
        "pad={}:{}:x='clip((ow-iw)/2+{x_offset:.4},0,ow-iw)':y='clip((oh-ih)/2+{y_offset:.4},0,oh-ih)':color=black",
        target.width, target.height
    ));
    if colour_active {
        if filters.brightness != 0.0
            || (filters.contrast - 1.0).abs() > 0.000_000_5
            || (filters.saturation - 1.0).abs() > 0.000_000_5
            || (filters.gamma - 1.0).abs() > 0.000_000_5
        {
            graph.push(format!(
                "eq=brightness={:.8}:contrast={:.8}:saturation={:.8}:gamma={:.8}",
                filters.brightness, filters.contrast, filters.saturation, filters.gamma
            ));
        }
        if filters.sharpen > 0.0 {
            graph.push(format!("unsharp=5:5:{:.8}:5:5:0", filters.sharpen));
        }
    }
    append_fades(&mut graph, segment, source_ms);
    graph.push("setsar=1".to_owned());
    graph.push(format!(
        "format={}",
        if source.hdr && !options.tone_map_hdr_to_sdr {
            "yuv420p10le"
        } else {
            "yuv420p"
        }
    ));
    Ok(graph)
}

fn append_fades(
    graph: &mut Vec<String>,
    segment: &noisetoggle_clip_studio::project::Segment,
    source_ms: u64,
) {
    if segment.video_fade_in_ms == 0 && segment.video_fade_out_ms == 0 {
        return;
    }
    let timeline_duration = segment.timeline_duration_ms();
    let fade_in_ms = segment.video_fade_in_ms;
    let fade_out_ms = segment.video_fade_out_ms;

    // mpv rebases lavfi timestamps to zero after seek. Shift into source time
    // only while the FFmpeg fade filters evaluate, then restore renderer time.
    let origin_seconds = source_ms as f64 / 1_000.0;
    if origin_seconds > 0.000_000_5 {
        graph.push(format!("setpts=PTS+{origin_seconds:.9}/TB"));
    }
    let source_scale = segment.speed.max(0.000_001);
    if fade_in_ms > 0 && fade_in_ms < timeline_duration {
        let start = segment.start_ms as f64 / 1_000.0;
        let duration = fade_in_ms as f64 * source_scale / 1_000.0;
        graph.push(format!("fade=t=in:st={start:.9}:d={duration:.9}"));
    }
    if fade_out_ms > 0 && fade_out_ms < timeline_duration {
        let end = segment.end_ms as f64 / 1_000.0;
        let duration = fade_out_ms as f64 * source_scale / 1_000.0;
        let start = (end - duration).max(segment.start_ms as f64 / 1_000.0);
        graph.push(format!("fade=t=out:st={start:.9}:d={duration:.9}"));
    }
    if origin_seconds > 0.000_000_5 {
        graph.push(format!("setpts=PTS-{origin_seconds:.9}/TB"));
    }
}

fn append_orientation(graph: &mut Vec<String>, rotation_degrees: i32) -> Result<()> {
    match normalise_rotation(rotation_degrees)? {
        0 => {}
        90 => graph.push("transpose=cclock".to_owned()),
        -90 => graph.push("transpose=clock".to_owned()),
        180 | -180 => {
            graph.push("hflip".to_owned());
            graph.push("vflip".to_owned());
        }
        _ => unreachable!("normalise_rotation accepts quarter turns only"),
    }
    Ok(())
}

fn normalise_rotation(value: i32) -> Result<i32> {
    let mut rotation = value.rem_euclid(360);
    if rotation > 180 {
        rotation -= 360;
    }
    ensure!(
        matches!(rotation, -180 | -90 | 0 | 90 | 180),
        "live preview supports only quarter-turn display matrices, got {value} degrees"
    );
    Ok(rotation)
}

fn append_blur(
    graph: &mut String,
    input: Option<&str>,
    region: &BlurRegion,
    target: TargetGeometry,
    index: usize,
    output_label: Option<&str>,
) -> Result<Option<String>> {
    region.validate_for_preview()?;
    let rect = blur_pixel_rect(region, target);
    let PixelRect {
        x,
        y,
        width,
        height,
    } = rect;
    let radius = blur_radius_px(region, rect);
    let base = format!("nt_blur_base_{index}");
    let patch = format!("nt_blur_patch_{index}");
    let output = output_label
        .map(|label| format!("[{label}]"))
        .unwrap_or_default();
    let chroma_radius = (radius / 2).min(10);
    let has_input = input.is_some();
    let input = input.map_or(String::new(), |label| format!("[{label}]"));
    if has_input {
        graph.push(';');
    } else if !graph.is_empty() {
        graph.push(',');
    }
    graph.push_str(&format!("{input}split=2[{base}][nt_blur_source_{index}]"));
    graph.push(';');
    graph.push_str(&format!(
        "[nt_blur_source_{index}]crop={width}:{height}:{x}:{y},boxblur=luma_radius={radius}:luma_power=2:chroma_radius={chroma_radius}:chroma_power=2[{patch}]"
    ));
    graph.push(';');
    graph.push_str(&format!(
        "[{base}][{patch}]overlay=x={x}:y={y}:eof_action=pass:shortest=0:repeatlast=1{output}"
    ));
    Ok(output_label.map(str::to_owned))
}

fn build_ass(
    project: &Project,
    timeline_ms: u64,
    target: TargetGeometry,
) -> Result<Option<AssOverlay>> {
    let overlays = project
        .overlays
        .iter()
        .filter(|overlay| overlay.is_active_at(timeline_ms) && !overlay.text.is_empty())
        .collect::<Vec<_>>();
    if overlays.is_empty() {
        return Ok(None);
    }

    let script = overlays
        .into_iter()
        .map(|overlay| text_render::events(overlay, target.width, target.height))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n");
    ensure!(
        script.len() <= MAX_IPC_PAYLOAD,
        "live-preview ASS overlay exceeds the mpv IPC payload limit"
    );
    Ok(Some(AssOverlay::new(
        ASS_OVERLAY_ID,
        script,
        target.width,
        target.height,
    )))
}

fn next_change_ms(
    project: &Project,
    segment_start_ms: u64,
    segment_end_ms: u64,
    timeline_ms: u64,
) -> Option<u64> {
    let mut next = segment_end_ms;
    for overlay in &project.overlays {
        for boundary in [overlay.start_ms, overlay.end_ms] {
            if boundary > timeline_ms && boundary < next {
                next = boundary;
            }
        }
    }
    for region in &project.blur_regions {
        for boundary in [region.start_ms, region.end_ms] {
            if boundary > timeline_ms && boundary < next {
                next = boundary;
            }
        }
    }
    (next > timeline_ms && next >= segment_start_ms).then_some(next)
}

fn fingerprint(
    video_filter: &Option<VideoFilter>,
    ass_overlay: &Option<AssOverlay>,
    properties: &[MpvPropertyOverride],
    target: TargetGeometry,
) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    "noisetoggle-live-effects-v1".hash(&mut hasher);
    target.hash(&mut hasher);
    if let Some(filter) = video_filter {
        filter.label.hash(&mut hasher);
        filter.graph.hash(&mut hasher);
    }
    if let Some(overlay) = ass_overlay {
        overlay.id.hash(&mut hasher);
        overlay.data.hash(&mut hasher);
        overlay.res_x.hash(&mut hasher);
        overlay.res_y.hash(&mut hasher);
        overlay.z.hash(&mut hasher);
    }
    for property in properties {
        property.name.hash(&mut hasher);
        property.value.hash(&mut hasher);
    }
    hasher.finish()
}

trait PreviewValidation {
    fn validate_for_preview(&self) -> Result<()>;
}

impl PreviewValidation for BlurRegion {
    fn validate_for_preview(&self) -> Result<()> {
        ensure!(
            self.width > 0.0 && self.height > 0.0,
            "blur size must be positive"
        );
        ensure!(self.strength > 0.0, "blur strength must be positive");
        ensure!(
            self.x >= 0.0
                && self.y >= 0.0
                && self.x + self.width <= 1.0
                && self.y + self.height <= 1.0,
            "blur region must remain inside the target"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use noisetoggle_clip_studio::project::{BlurRegion, Project, TextAlignment, TextOverlay};
    use std::path::PathBuf;

    fn project() -> Project {
        Project::new(PathBuf::from("synthetic recording.mp4"), 4_000)
    }

    fn target() -> TargetGeometry {
        TargetGeometry::new(1280, 720)
    }

    /// A 20 second project with a blur and a text overlay active from 1 s to
    /// 19 s. Both effects are time-invariant inside that range.
    fn project_with_effects() -> Project {
        let mut project = Project::new(PathBuf::from("synthetic recording.mp4"), 20_000);
        project
            .add_blur_region(BlurRegion {
                id: 1,
                start_ms: 1_000,
                end_ms: 19_000,
                x: 0.25,
                y: 0.30,
                width: 0.30,
                height: 0.20,
                strength: 16.0,
            })
            .expect("blur region");
        project
            .add_text_overlay(TextOverlay::new("preview text", 1_000, 19_000))
            .expect("text overlay");
        project
    }

    #[test]
    fn identical_effect_state_does_not_replace_the_filter() -> Result<()> {
        let project = project_with_effects();
        let source = SourceGeometry::upright(1280, 720);
        let earlier = build(
            &project,
            0,
            2_000,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        let later = build(
            &project,
            0,
            8_000,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        assert!(earlier.video_filter.is_some());
        assert!(earlier.ass_overlay.is_some());
        assert_eq!(earlier.video_filter, later.video_filter);
        assert_eq!(earlier.ass_overlay, later.ass_overlay);
        assert_eq!(earlier.fingerprint, later.fingerprint);
        assert!(commands_from(Some(&earlier), &later).is_empty());
        assert!(update_from(Some(&earlier), &later).is_empty());
        Ok(())
    }

    #[test]
    fn crossing_a_text_boundary_replaces_only_the_overlay() -> Result<()> {
        let mut project = Project::new(PathBuf::from("synthetic recording.mp4"), 20_000);
        project.add_blur_region(BlurRegion {
            id: 1,
            start_ms: 1_000,
            end_ms: 19_000,
            x: 0.25,
            y: 0.30,
            width: 0.30,
            height: 0.20,
            strength: 16.0,
        })?;
        project.add_text_overlay(TextOverlay::new("preview text", 1_000, 15_000))?;
        let source = SourceGeometry::upright(1280, 720);
        let inside = build(
            &project,
            0,
            10_000,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        let after = build(
            &project,
            0,
            16_000,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        assert!(inside.ass_overlay.is_some());
        assert!(after.ass_overlay.is_none());
        assert_eq!(inside.video_filter, after.video_filter);
        assert_eq!(
            commands_from(Some(&inside), &after),
            vec![Command::ClearAssOverlay(ASS_OVERLAY_ID)]
        );
        assert_ne!(inside.fingerprint, after.fingerprint);
        Ok(())
    }

    #[test]
    fn excluding_a_blur_region_changes_the_graph() -> Result<()> {
        let project = project_with_effects();
        let source = SourceGeometry::upright(1280, 720);
        let full = build(
            &project,
            0,
            5_000,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        let without_blur = build_excluding_blur(
            &project,
            0,
            5_000,
            &source,
            target(),
            LiveEffectOptions::default(),
            Some(1),
        )?;
        assert!(full.video_filter.is_some());
        assert_ne!(full.video_filter, without_blur.video_filter);
        assert_ne!(full.fingerprint, without_blur.fingerprint);
        Ok(())
    }

    #[test]
    fn next_change_points_at_the_next_effect_boundary() -> Result<()> {
        let project = project_with_effects();
        let source = SourceGeometry::upright(1280, 720);
        let plan = build(
            &project,
            0,
            5_000,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        assert_eq!(plan.next_change_ms, Some(19_000));
        let after = build(
            &project,
            0,
            19_500,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        assert!(after.is_clean());
        Ok(())
    }

    #[test]
    fn clean_original_installs_nothing() -> Result<()> {
        let project = project();
        let source = SourceGeometry::upright(1280, 720);
        let plan = build(
            &project,
            0,
            1_000,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        assert!(plan.is_clean());
        assert_eq!(plan.path, LiveEffectPath::Source);
        assert_eq!(plan.mpv_properties[0].value, VIDEO_ROTATE_AUTO);
        assert!(commands_from(None, &plan).is_empty());
        assert_eq!(plan.next_change_ms, Some(4_000));
        Ok(())
    }

    #[test]
    fn playback_snapshot_supplies_minimum_source_geometry() -> Result<()> {
        let media = MediaInfo {
            width: Some(1080),
            height: Some(1920),
            coded_geometry: noisetoggle_clip_studio::playback::VideoGeometry {
                width: Some(1920),
                height: Some(1080),
                rotation: Some(90),
                pixel_aspect_ratio: Some(1.5),
                ..Default::default()
            },
            ..MediaInfo::default()
        };
        let source = SourceGeometry::from_playback(&media)?;
        assert_eq!((source.coded_width, source.coded_height), (1920, 1080));
        assert_eq!(source.display_dimensions(), (1080, 2880));
        assert_eq!(source.rotation_degrees, 90);
        assert_eq!(source.sample_aspect_ratio, (15_000, 10_000));
        assert!(!source.hdr);
        assert!(SourceGeometry::from_playback(&MediaInfo::default()).is_err());
        Ok(())
    }

    #[test]
    fn display_dimensions_apply_sar_before_quarter_turn_rotation() -> Result<()> {
        let upright = SourceGeometry::from_coded(1920, 1080, 0, (4, 3), false)?;
        assert_eq!(upright.display_dimensions(), (2560, 1080));
        let portrait = SourceGeometry::from_coded(1920, 1080, 90, (4, 3), false)?;
        assert_eq!(portrait.display_dimensions(), (1080, 2560));
        let upside_down = SourceGeometry::from_coded(1920, 1080, 180, (4, 3), false)?;
        assert_eq!(upside_down.display_dimensions(), (2560, 1080));
        let reversed = SourceGeometry::from_coded(1920, 1080, -90, (4, 3), false)?;
        assert_eq!(reversed.display_dimensions(), (1080, 2560));
        Ok(())
    }

    #[test]
    fn no_upscale_bounds_use_oriented_anamorphic_display_dimensions() -> Result<()> {
        let project = project();
        let source = SourceGeometry::from_coded(1920, 1080, 90, (2, 1), false)?;
        let plan = build(
            &project,
            0,
            0,
            &source,
            TargetGeometry::new(1080, 3000),
            LiveEffectOptions::default(),
        )?;
        let graph = plan.video_filter.as_ref().unwrap().graph.as_str();
        assert!(graph.starts_with(
            "transpose=cclock,scale=w=1080:h=3840:flags=lanczos,setsar=1,scale=w=1080:h=3000:"
        ));
        assert!(graph.contains("force_original_aspect_ratio=decrease"));
        Ok(())
    }

    #[test]
    fn clean_anamorphic_source_keeps_the_native_mpv_sar_path() -> Result<()> {
        let project = project();
        let source = SourceGeometry::from_coded(1920, 1080, 0, (2, 1), false)?;
        let plan = build(
            &project,
            0,
            0,
            &source,
            TargetGeometry::new(3840, 1080),
            LiveEffectOptions::default(),
        )?;
        assert!(plan.is_clean());
        assert_eq!(plan.mpv_properties[0].value, VIDEO_ROTATE_AUTO);
        Ok(())
    }

    #[test]
    fn transform_is_the_export_order_with_explicit_orientation() -> Result<()> {
        let mut project = project();
        project.edit_segment(0, |segment| {
            segment.transform.crop.left = 0.1;
            segment.transform.rotation_degrees = 12.5;
            segment.transform.scale = 1.2;
            segment.filters.brightness = 0.1;
            Ok(())
        })?;
        let source = SourceGeometry::from_coded(1920, 1080, 90, (2, 1), false)?;
        let plan = build(
            &project,
            0,
            0,
            &source,
            TargetGeometry::new(720, 1280),
            LiveEffectOptions {
                allow_upscale: true,
                ..LiveEffectOptions::default()
            },
        )?;
        let graph = plan.video_filter.as_ref().unwrap().graph.as_str();
        assert!(
            graph.starts_with("transpose=cclock,scale=w=1080:h=3840:flags=lanczos,setsar=1,crop=")
        );
        assert!(graph.contains("rotate=12.5"));
        assert!(graph.contains("eq=brightness=0.1"));
        assert!(graph.ends_with("setsar=1,format=yuv420p"));
        assert_eq!(plan.mpv_properties[0].name, "video-rotate");
        assert_eq!(plan.mpv_properties[0].value, "no");
        let clean_source = SourceGeometry::upright(720, 1280);
        let clean = build(
            &Project::new(PathBuf::from("clean.mp4"), 4_000),
            0,
            0,
            &clean_source,
            TargetGeometry::new(720, 1280),
            LiveEffectOptions::default(),
        )?;
        let properties = property_updates_from(Some(&plan), &clean);
        assert_eq!(properties.len(), 1);
        assert_eq!(properties[0].value, VIDEO_ROTATE_AUTO);
        assert!(matches!(
            update_from(Some(&clean), &plan).as_slice(),
            [
                LiveEffectCommand::Property(_),
                LiveEffectCommand::Playback(Command::SetVideoFilter(_))
            ]
        ));
        assert!(matches!(
            update_from(Some(&plan), &clean).as_slice(),
            [
                LiveEffectCommand::Playback(Command::ClearVideoFilter(_)),
                LiveEffectCommand::Property(_)
            ]
        ));
        Ok(())
    }

    #[test]
    fn multiple_overlapping_blurs_become_one_labeled_graph() -> Result<()> {
        let mut project = project();
        project.blur_regions = vec![
            BlurRegion {
                id: 1,
                start_ms: 0,
                end_ms: 2_000,
                x: 0.1,
                y: 0.1,
                width: 0.2,
                height: 0.2,
                strength: 20.0,
            },
            BlurRegion {
                id: 2,
                start_ms: 500,
                end_ms: 3_000,
                x: 0.5,
                y: 0.4,
                width: 0.3,
                height: 0.3,
                strength: 40.0,
            },
            BlurRegion {
                id: 3,
                start_ms: 3_000,
                end_ms: 4_000,
                ..BlurRegion::default()
            },
        ];
        let source = SourceGeometry::upright(1280, 720);
        let plan = build(
            &project,
            0,
            1_000,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        let graph = plan.video_filter.as_ref().unwrap().graph.as_str();
        assert!(graph.starts_with("format=yuv420p,split=2"));
        assert!(graph.contains("nt_blur_out_0"));
        assert_eq!(graph.matches("overlay=x=").count(), 2);
        assert!(!graph.contains("nt_blur_out_2"));
        assert_eq!(plan.next_change_ms, Some(2_000));
        assert_eq!(plan.path, LiveEffectPath::LavfiCpu);
        Ok(())
    }

    #[test]
    fn blur_normalises_hdr_planar_format_and_rejects_odd_targets() -> Result<()> {
        let mut project = project();
        project.blur_regions = vec![BlurRegion {
            id: 1,
            start_ms: 0,
            end_ms: 4_000,
            ..BlurRegion::default()
        }];
        let source = SourceGeometry::from_coded(1280, 720, 0, (1, 1), true)?;
        let hdr = build(
            &project,
            0,
            0,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        assert!(
            hdr.video_filter
                .as_ref()
                .unwrap()
                .graph
                .starts_with("format=yuv420p10le,split=2")
        );
        assert!(
            build(
                &project,
                0,
                0,
                &source,
                TargetGeometry::new(1279, 719),
                LiveEffectOptions::default(),
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn fades_use_source_time_and_rebase_around_current_seek() -> Result<()> {
        let mut project = Project::new(PathBuf::from("fade.mp4"), 4_000);
        project.edit_segment(0, |segment| {
            segment.start_ms = 500;
            segment.end_ms = 2_500;
            segment.video_fade_in_ms = 400;
            segment.video_fade_out_ms = 600;
            Ok(())
        })?;
        let source = SourceGeometry::upright(1280, 720);
        let first = build(
            &project,
            0,
            1_000,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        let graph = first.video_filter.as_ref().unwrap().graph.as_str();
        assert!(graph.contains("setpts=PTS+1.500000000/TB"));
        assert!(graph.contains("fade=t=in:st=0.500000000:d=0.400000000"));
        assert!(graph.contains("fade=t=out:st=1.900000000:d=0.600000000"));
        assert!(graph.contains("setpts=PTS-1.500000000/TB"));

        let other_seek = build(
            &project,
            0,
            1_100,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        assert_ne!(first.fingerprint, other_seek.fingerprint);
        Ok(())
    }

    #[test]
    fn adjacent_segment_fades_form_a_dip_to_black() -> Result<()> {
        let mut project = Project::new(PathBuf::from("first.mp4"), 1_000);
        project.append_segment(PathBuf::from("second.mp4"), 1_000)?;
        project.edit_segment(0, |segment| {
            segment.video_fade_out_ms = 200;
            Ok(())
        })?;
        project.edit_segment(1, |segment| {
            segment.video_fade_in_ms = 200;
            Ok(())
        })?;
        let source = SourceGeometry::upright(1280, 720);
        let outgoing = build(
            &project,
            0,
            800,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        let incoming = build(
            &project,
            1,
            1_000,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        assert!(
            outgoing
                .video_filter
                .as_ref()
                .unwrap()
                .graph
                .contains("fade=t=out:st=0.800000000:d=0.200000000")
        );
        assert!(
            incoming
                .video_filter
                .as_ref()
                .unwrap()
                .graph
                .contains("fade=t=in:st=0.000000000:d=0.200000000")
        );
        Ok(())
    }

    #[test]
    fn active_text_uses_target_geometry_and_is_escaped() -> Result<()> {
        let mut project = project();
        project.overlays = vec![TextOverlay {
            id: 7,
            text: "First line\r\n{do not execute}\nA, B".to_owned(),
            start_ms: 500,
            end_ms: 2_000,
            font_family: "Segoe UI".to_owned(),
            font_size: 48,
            x: 0.25,
            y: 0.75,
            alignment: TextAlignment::Right,
            outline_width: 2.0,
            color: [10, 20, 30, 200],
            opacity: 0.5,
            ..TextOverlay::default()
        }];
        let source = SourceGeometry::upright(1280, 720);
        let plan = build(
            &project,
            0,
            700,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        let ass = plan.ass_overlay.as_ref().unwrap();
        assert_eq!((ass.res_x, ass.res_y), (1280, 720));
        assert!(ass.data.contains("\\an6\\pos(320,540)"));
        assert!(ass.data.contains("\\fnSegoe UI\\fs48\\b0\\i0\\bord2"));
        assert!(!ass.data.contains("Script Info"));
        assert!(!ass.data.contains("Dialogue:"));
        assert_eq!(ass.data.lines().count(), 1);
        assert!(
            ass.data
                .contains("First line\\N\\{do not execute\\}\\NA, B")
        );
        assert_eq!(plan.path, LiveEffectPath::GpuAss);
        assert_eq!(plan.next_change_ms, Some(2_000));
        Ok(())
    }

    #[test]
    fn text_style_changes_rebuild_overlay_and_fingerprint() -> Result<()> {
        let mut project = project();
        project.overlays = vec![TextOverlay {
            id: 9,
            text: "Styled".to_owned(),
            start_ms: 0,
            end_ms: 2_000,
            ..TextOverlay::default()
        }];
        let source = SourceGeometry::upright(1280, 720);
        let plain = build(
            &project,
            0,
            500,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        assert!(
            plain
                .ass_overlay
                .as_ref()
                .unwrap()
                .data
                .contains("\\b0\\i0")
        );

        project.overlays[0].bold = true;
        let bold = build(
            &project,
            0,
            500,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        assert!(bold.ass_overlay.as_ref().unwrap().data.contains("\\b1\\i0"));
        assert_ne!(plain.fingerprint, bold.fingerprint);
        assert!(matches!(
            commands_from(Some(&plain), &bold).as_slice(),
            [Command::SetAssOverlay(_)]
        ));

        project.overlays[0].bold = false;
        project.overlays[0].italic = true;
        let italic = build(
            &project,
            0,
            500,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        assert!(
            italic
                .ass_overlay
                .as_ref()
                .unwrap()
                .data
                .contains("\\b0\\i1")
        );
        assert_ne!(plain.fingerprint, italic.fingerprint);
        assert_ne!(bold.fingerprint, italic.fingerprint);
        Ok(())
    }

    #[test]
    fn selection_overlay_uses_vector_geometry_and_a_separate_top_id() {
        let overlay =
            selection_overlay(Some([0.1, 0.2, 0.5, 0.3]), TargetGeometry::new(100, 100)).unwrap();
        assert_eq!(overlay.id, SELECTION_OVERLAY_ID);
        assert_eq!(overlay.z, SELECTION_OVERLAY_Z);
        assert!(overlay.data.contains("m 10 20 l 60 20 60 50 10 50"));
        assert_eq!(overlay.data.lines().count(), 2);
        assert!(overlay.data.contains("\\p1"));

        let without_handles = selection_overlay_with_handles(
            Some([0.1, 0.2, 0.5, 0.3]),
            TargetGeometry::new(100, 100),
            false,
        )
        .unwrap();
        assert_eq!(without_handles.data.lines().count(), 1);
        assert!(selection_overlay(None, TargetGeometry::new(100, 100)).is_none());
        assert!(
            selection_overlay(Some([0.1, 0.1, 0.0, 0.2]), TargetGeometry::new(100, 100)).is_none()
        );
    }

    #[test]
    fn source_only_plan_restores_automatic_rotation_without_effects() {
        let target = TargetGeometry::new(1280, 720);
        let plan = source_only_plan(3, 1_250, target);
        assert_eq!(plan.segment_index, 3);
        assert_eq!(plan.timeline_ms, 1_250);
        assert_eq!(plan.target, target);
        assert_eq!(plan.path, LiveEffectPath::Source);
        assert!(plan.is_clean());
        assert_eq!(plan.next_change_ms, None);
        assert_eq!(
            plan.mpv_properties,
            vec![MpvPropertyOverride {
                name: "video-rotate",
                value: VIDEO_ROTATE_AUTO.to_owned(),
            }]
        );
        assert_eq!(
            plan.fingerprint,
            source_only_plan(3, 1_250, target).fingerprint
        );
        assert_ne!(
            plan.fingerprint,
            source_only_plan(3, 1_250, TargetGeometry::new(640, 360)).fingerprint
        );
    }

    #[test]
    fn dragged_text_builds_only_the_overridden_ass_event() {
        let mut project = project();
        project.overlays.push(TextOverlay {
            id: 7,
            text: "Drag me".into(),
            start_ms: 0,
            end_ms: 4_000,
            x: 0.9,
            y: 0.9,
            font_size: 12,
            ..TextOverlay::default()
        });

        let overlay = text_overlay_for_drag(
            &project,
            100,
            TargetGeometry::new(200, 100),
            (7, 0.25, 0.5, 77),
        )
        .unwrap()
        .unwrap();
        assert_eq!(overlay.id, ASS_OVERLAY_ID);
        assert_eq!((overlay.res_x, overlay.res_y), (200, 100));
        assert!(overlay.data.contains("\\pos(50,50)"));
        assert!(overlay.data.contains("\\fs77"));
        assert!(overlay.data.contains("Drag me"));
        assert_eq!(project.overlays[0].x, 0.9);
        assert_eq!(project.overlays[0].font_size, 12);

        assert!(
            text_overlay_for_drag(
                &project,
                4_000,
                TargetGeometry::new(200, 100),
                (7, 0.25, 0.5, 77),
            )
            .unwrap()
            .is_none()
        );
        assert!(
            text_overlay_for_drag(
                &project,
                100,
                TargetGeometry::new(200, 100),
                (7, 0.25, 0.5, 0),
            )
            .is_err()
        );
    }

    #[test]
    fn crop_selection_overlay_dims_excluded_area_and_draws_eight_handles() {
        let overlay =
            crop_selection_overlay([0.1, 0.2, 0.5, 0.3], TargetGeometry::new(100, 100)).unwrap();
        assert_eq!(overlay.id, SELECTION_OVERLAY_ID);
        assert_eq!((overlay.res_x, overlay.res_y), (100, 100));
        assert_eq!(overlay.z, SELECTION_OVERLAY_Z);

        let lines = overlay.data.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("\\1a&H60&"));
        assert!(lines[0].matches("m ").count() >= 4);
        assert!(lines[1].contains("m 10 20 l 60 20 60 50 10 50"));
        assert_eq!(lines[2].matches("m ").count(), 8);

        assert!(
            crop_selection_overlay([0.1, 0.1, 0.0, 0.2], TargetGeometry::new(100, 100)).is_none()
        );
        assert!(
            crop_selection_overlay([f64::NAN, 0.1, 0.2, 0.2], TargetGeometry::new(100, 100))
                .is_none()
        );
        assert!(
            crop_selection_overlay([0.0, 0.0, 1.0, 1.0], TargetGeometry::new(0, 100)).is_none()
        );
    }

    #[test]
    fn command_diff_never_resets_an_unchanged_graph() -> Result<()> {
        let mut project = project();
        project.blur_regions = vec![BlurRegion {
            id: 1,
            start_ms: 0,
            end_ms: 4_000,
            ..BlurRegion::default()
        }];
        let source = SourceGeometry::upright(1280, 720);
        let first = build(
            &project,
            0,
            100,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        let same = build(
            &project,
            0,
            200,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        assert_eq!(first.fingerprint, same.fingerprint);
        assert!(commands_from(Some(&first), &same).is_empty());

        project.blur_regions[0].strength = 32.0;
        let edited = build(
            &project,
            0,
            200,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        assert!(matches!(
            commands_from(Some(&same), &edited).as_slice(),
            [Command::SetVideoFilter(_)]
        ));

        project.blur_regions.clear();
        let clean = build(
            &project,
            0,
            200,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        assert!(matches!(
            commands_from(Some(&edited), &clean).as_slice(),
            [Command::ClearVideoFilter(label)] if label == VIDEO_FILTER_LABEL
        ));
        Ok(())
    }

    #[test]
    fn paused_redecode_is_limited_to_decoder_path_changes() -> Result<()> {
        let mut project = project();
        project.blur_regions = vec![BlurRegion {
            id: 1,
            start_ms: 0,
            end_ms: 4_000,
            ..BlurRegion::default()
        }];
        let source = SourceGeometry::upright(1280, 720);
        let blurred = build(
            &project,
            0,
            100,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        project.blur_regions[0].x = 0.4;
        let moved = build(
            &project,
            0,
            100,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        assert!(!paused_redecode_required(Some(&blurred), &moved, false));
        assert!(paused_redecode_required(None, &blurred, false));
        assert!(paused_redecode_required(Some(&blurred), &moved, true));

        project.blur_regions.clear();
        let clean = build(
            &project,
            0,
            100,
            &source,
            target(),
            LiveEffectOptions::default(),
        )?;
        assert!(paused_redecode_required(Some(&blurred), &clean, false));
        Ok(())
    }

    #[test]
    fn unsupported_display_rotation_is_rejected() {
        assert!(SourceGeometry::from_coded(1920, 1080, 45, (1, 1), false).is_err());
    }

    fn region_at(x: f64, y: f64, width: f64, height: f64, strength: f64) -> BlurRegion {
        BlurRegion {
            id: 7,
            start_ms: 0,
            end_ms: 4_000,
            x,
            y,
            width,
            height,
            strength,
        }
    }

    #[test]
    fn blur_pixel_rect_matches_even_aligned_crop_geometry() {
        let frame = TargetGeometry::new(2560, 1440);
        let region = region_at(0.25, 0.1, 0.5, 0.4, 12.0);
        let rect = blur_pixel_rect(&region, frame);
        assert_eq!(
            rect,
            PixelRect {
                x: 640,
                y: 144,
                width: 1280,
                height: 576
            }
        );
        assert_eq!(blur_radius_px(&region, rect), 12);
    }

    #[test]
    fn blur_pixel_rect_clamps_edges_and_stays_even() {
        let frame = TargetGeometry::new(1921, 1081);
        let region = region_at(0.999, 0.999, 0.5, 0.5, 200.0);
        let rect = blur_pixel_rect(&region, frame);
        assert!(rect.right() <= frame.width);
        assert!(rect.bottom() <= frame.height);
        assert_eq!(rect.x % 2, 0);
        assert_eq!(rect.width % 2, 0);
        assert_eq!(rect.height % 2, 0);
        assert!(rect.width >= 2 && rect.height >= 2);
        // Radius is bounded by half of the shorter patch edge.
        assert!(blur_radius_px(&region, rect) <= rect.width.min(rect.height) / 2);
    }

    #[test]
    fn append_blur_and_patch_layout_share_bounds() -> Result<()> {
        let region = region_at(0.1, 0.2, 0.3, 0.25, 9.0);
        let frame = TargetGeometry::new(2560, 1440);
        let layout = blur_patch_layout(&region, frame)?;
        let mut graph = String::new();
        append_blur(&mut graph, None, &region, frame, 0, None)?;
        assert!(graph.contains(&format!(
            "crop={}:{}:{}:{}",
            layout.rect.width, layout.rect.height, layout.rect.x, layout.rect.y
        )));
        assert!(graph.contains(&format!("overlay=x={}:y={}", layout.rect.x, layout.rect.y)));
        Ok(())
    }

    #[test]
    fn patch_layout_reduces_resolution_and_keeps_radius_ratio() -> Result<()> {
        let frame = TargetGeometry::new(2560, 1440);
        let region = region_at(0.1, 0.1, 0.8, 0.8, 40.0);
        let layout = blur_patch_layout(&region, frame)?;
        assert_eq!(layout.rect.width, 2048);
        assert_eq!(layout.texture_width, INTERACTIVE_BLUR_MAX_DIM);
        assert!(layout.texture_height > 2);
        let expected =
            (40.0 * layout.texture_width as f64 / layout.rect.width as f64).round() as u32;
        assert_eq!(layout.texture_radius, expected);
        Ok(())
    }

    #[test]
    fn interactive_dimensions_preserve_aspect_and_bounds() {
        assert_eq!(interactive_dimensions(100, 50, 384), (100, 50));
        assert_eq!(interactive_dimensions(2560, 1440, 384), (384, 216));
        assert_eq!(interactive_dimensions(1, 5000, 384), (2, 384));
    }

    /// Naive two-pass box blur used as the reference kernel. Edges renormalise
    /// by the number of samples actually inside the image.
    fn reference_box_blur(
        source: &[u8],
        width: usize,
        height: usize,
        radius: usize,
        passes: usize,
    ) -> Vec<u8> {
        let mut current = source.to_vec();
        let r = radius as isize;
        for _ in 0..passes {
            let mut horizontal = vec![0u8; current.len()];
            for y in 0..height {
                for x in 0..width {
                    let mut sums = [0u32; 4];
                    let mut count = 0u32;
                    for sx in (x as isize - r).max(0)..=(x as isize + r).min(width as isize - 1) {
                        let index = (y * width + sx as usize) * 4;
                        for channel in 0..4 {
                            sums[channel] += u32::from(current[index + channel]);
                        }
                        count += 1;
                    }
                    let index = (y * width + x) * 4;
                    for channel in 0..4 {
                        horizontal[index + channel] = ((sums[channel] + count / 2) / count) as u8;
                    }
                }
            }
            let mut vertical = vec![0u8; current.len()];
            for y in 0..height {
                for x in 0..width {
                    let mut sums = [0u32; 4];
                    let mut count = 0u32;
                    for sy in (y as isize - r).max(0)..=(y as isize + r).min(height as isize - 1) {
                        let index = (sy as usize * width + x) * 4;
                        for channel in 0..4 {
                            sums[channel] += u32::from(horizontal[index + channel]);
                        }
                        count += 1;
                    }
                    let index = (y * width + x) * 4;
                    for channel in 0..4 {
                        vertical[index + channel] = ((sums[channel] + count / 2) / count) as u8;
                    }
                }
            }
            current = vertical;
        }
        current
    }

    fn gradient_rgba(width: usize, height: usize) -> Vec<u8> {
        let mut pixels = Vec::with_capacity(width * height * 4);
        for y in 0..height {
            for x in 0..width {
                pixels.push(((x * 7 + y * 13) % 256) as u8);
                pixels.push(((x * 11 + y * 3) % 256) as u8);
                pixels.push(((x + y * 5) % 256) as u8);
                pixels.push(255);
            }
        }
        pixels
    }

    #[test]
    fn box_blur_matches_reference_kernel_within_one_level() {
        let (width, height) = (23usize, 17usize);
        let source = gradient_rgba(width, height);
        let mut actual = source.clone();
        box_blur_rgba(&mut actual, width, height, 5, 2);
        let reference = reference_box_blur(&source, width, height, 5, 2);
        let max_delta = actual
            .iter()
            .zip(reference.iter())
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        assert!(max_delta <= 1, "max delta {max_delta}");
    }

    #[test]
    fn box_blur_preserves_flat_colour() {
        let (width, height) = (16usize, 12usize);
        let mut source = vec![0u8; width * height * 4];
        for index in (0..source.len()).step_by(4) {
            source[index..index + 4].copy_from_slice(&[40, 90, 160, 255]);
        }
        let mut blurred = source.clone();
        box_blur_rgba(&mut blurred, width, height, 6, 2);
        assert_eq!(blurred, source);
    }

    #[test]
    fn box_blur_spreads_a_single_impulse() {
        let (width, height) = (21usize, 21usize);
        let mut source = vec![0u8; width * height * 4];
        let centre = ((10 * width) + 10) * 4;
        source[centre] = 255;
        source[centre + 3] = 255;
        let mut blurred = source.clone();
        box_blur_rgba(&mut blurred, width, height, 3, 1);
        // Directly adjacent pixels receive a share; far pixels stay untouched.
        let adjacent = ((10 * width) + 11) * 4;
        let far = ((10 * width) + 20) * 4;
        assert!(blurred[adjacent] > 0);
        assert_eq!(blurred[far], 0);
        // Symmetric around the impulse.
        let left = ((10 * width) + 9) * 4;
        assert_eq!(blurred[left], blurred[adjacent]);
    }

    #[test]
    fn downscale_region_averages_source_pixels() {
        let source_width = 4usize;
        let source = [
            0u8, 0, 0, 255, 10, 10, 10, 255, 20, 20, 20, 255, 30, 30, 30, 255, //
            40, 40, 40, 255, 50, 50, 50, 255, 60, 60, 60, 255, 70, 70, 70, 255,
        ];
        let rect = PixelRect {
            x: 0,
            y: 0,
            width: 4,
            height: 2,
        };
        // Each destination pixel averages a 2x2 source block.
        let scaled = downscale_region_rgba(&source, source_width, 2, rect, 2, 1);
        assert_eq!(scaled, vec![25, 25, 25, 255, 45, 45, 45, 255]);
    }

    #[test]
    fn render_blur_patch_uses_layout_dimensions_and_rejects_short_frames() -> Result<()> {
        let frame = TargetGeometry::new(2560, 1440);
        let region = region_at(0.05, 0.05, 0.2, 0.2, 8.0);
        let layout = blur_patch_layout(&region, frame)?;
        let pixels = gradient_rgba(frame.width as usize, frame.height as usize);
        let patch = render_blur_patch(&pixels, frame.width, frame.height, &layout)?;
        assert_eq!(
            patch.len(),
            layout.texture_width as usize * layout.texture_height as usize * 4
        );
        assert!(render_blur_patch(&pixels[..128], frame.width, frame.height, &layout).is_err());
        Ok(())
    }

    #[test]
    fn latest_wins_keeps_only_the_newest_value() {
        let mut queue = LatestWins::default();
        assert!(!queue.has_pending());
        assert!(queue.push(1) < queue.push(2));
        let third = queue.push(3);
        assert!(queue.has_pending());
        assert_eq!(queue.latest(), Some(&3));
        assert_eq!(queue.take(), Some((third, 3)));
        assert!(!queue.has_pending());
        assert_eq!(queue.take(), None);
    }

    #[test]
    fn rate_gate_limits_updates_to_the_interval() {
        let start = Instant::now();
        let mut gate = RateGate::new(Duration::from_millis(16));
        assert!(gate.ready(start));
        gate.mark(start);
        assert!(!gate.ready(start + Duration::from_millis(15)));
        assert!(gate.ready(start + Duration::from_millis(16)));
        gate.reset();
        assert!(gate.ready(start + Duration::from_millis(1)));
    }

    #[test]
    fn blur_frame_key_invalidates_on_any_change() {
        let key = BlurFrameKey::new(1, 4_000, 2_560, 1_440);
        assert_eq!(key, BlurFrameKey::new(1, 4_000, 2_560, 1_440));
        assert_ne!(key, BlurFrameKey::new(1, 4_001, 2_560, 1_440));
        assert_ne!(key, BlurFrameKey::new(2, 4_000, 2_560, 1_440));
        assert_ne!(key, BlurFrameKey::new(1, 4_000, 1_280, 720));
    }

    #[test]
    fn excluding_a_blur_keeps_other_regions_and_the_transform() -> Result<()> {
        let mut project = project();
        project.add_blur_region(region_at(0.1, 0.1, 0.2, 0.2, 4.0))?;
        let mut second = region_at(0.6, 0.6, 0.2, 0.2, 6.0);
        second.id = 8;
        project.add_blur_region(second)?;
        let source = SourceGeometry::upright(1280, 720);
        let options = LiveEffectOptions::default();
        let both = build(&project, 0, 1_000, &source, target(), options)?;
        let without_seven =
            build_excluding_blur(&project, 0, 1_000, &source, target(), options, Some(7))?;
        assert_ne!(both.video_filter, without_seven.video_filter);
        let graph = without_seven.video_filter.as_ref().unwrap().graph.clone();
        assert!(!graph.contains("nt_blur_base_1"));
        assert!(graph.contains("nt_blur_base_0"));
        let without_eight =
            build_excluding_blur(&project, 0, 1_000, &source, target(), options, Some(8))?;
        assert!(
            without_eight
                .video_filter
                .as_ref()
                .unwrap()
                .graph
                .contains("nt_blur_base_0")
        );
        assert!(
            !without_eight
                .video_filter
                .as_ref()
                .unwrap()
                .graph
                .contains("nt_blur_base_1")
        );
        assert_eq!(
            build_excluding_blur(&project, 0, 1_000, &source, target(), options, None)?,
            both
        );
        Ok(())
    }

    /// Measurement harness for the interactive blur patch. Run with:
    /// `cargo test -p noisetoggle-clip-studio --bin NoiseToggleClipStudio -- --ignored --nocapture interactive_blur_patch_benchmark`
    #[test]
    #[ignore = "manual performance measurement"]
    fn interactive_blur_patch_benchmark_2560x1440() {
        let frame = TargetGeometry::new(2560, 1440);
        let pixels = gradient_rgba(frame.width as usize, frame.height as usize);
        let samples = 240usize;
        let mut snapshots = Vec::with_capacity(samples);
        let mut times = Vec::with_capacity(samples);
        for i in 0..samples {
            let phase = i as f64 / samples as f64;
            let width = 0.15 + 0.25 * (phase * std::f64::consts::TAU).sin().abs();
            let height = 0.12 + 0.2 * (phase * std::f64::consts::TAU * 2.0).cos().abs();
            let x = 0.5 - width / 2.0 + 0.25 * (phase * std::f64::consts::TAU).cos();
            let y = 0.5 - height / 2.0 + 0.2 * (phase * std::f64::consts::TAU).sin();
            let region = region_at(
                x.clamp(0.0, 1.0 - width),
                y.clamp(0.0, 1.0 - height),
                width,
                height,
                24.0,
            );
            let start = Instant::now();
            let layout = blur_patch_layout(&region, frame).expect("layout");
            let patch =
                render_blur_patch(&pixels, frame.width, frame.height, &layout).expect("patch");
            // The app also converts the patch into an egui image for the
            // reusable texture; include that CPU copy in the measurement.
            let image = eframe::egui::ColorImage::from_rgba_unmultiplied(
                [
                    layout.texture_width as usize,
                    layout.texture_height as usize,
                ],
                &patch,
            );
            std::hint::black_box(image);
            times.push(start.elapsed().as_secs_f64() * 1_000.0);
            if i == 0 {
                println!(
                    "patch {}x{} rect {}x{} radius {} -> texture radius {}",
                    layout.texture_width,
                    layout.texture_height,
                    layout.rect.width,
                    layout.rect.height,
                    layout.radius,
                    layout.texture_radius
                );
            }
            snapshots.push(patch.len());
        }
        let mut sorted = times.clone();
        sorted.sort_by(f64::total_cmp);
        let pick = |p: f64| sorted[((sorted.len() - 1) as f64 * p).round() as usize];
        let mean = times.iter().sum::<f64>() / times.len() as f64;
        println!(
            "interactive blur patch 2560x1440: n={} p50={:.2}ms p95={:.2}ms max={:.2}ms mean={:.2}ms last_patch_bytes={}",
            times.len(),
            pick(0.50),
            pick(0.95),
            pick(0.99),
            mean,
            snapshots.last().copied().unwrap_or(0)
        );
    }

    #[test]
    fn region_change_separates_a_rerender_from_a_frame_advance() {
        let (width, height) = (96u32, 64u32);
        let frame = gradient_rgba(width as usize, height as usize);
        let region = [0.25, 0.25, 0.5, 0.5];

        // Identical frames: nothing changed.
        let same = region_change(&frame, &frame, width, height, region).expect("change");
        assert_eq!(same.inside, 0.0);
        assert_eq!(same.outside, 0.0);
        assert!(!clean_capture_rendered(&same));

        // Only the region differs: the exclusion rendered.
        let mut region_only = frame.clone();
        for y in (height as usize / 4)..(height as usize * 3 / 4) {
            for x in (width as usize / 4)..(width as usize * 3 / 4) {
                let offset = (y * width as usize + x) * 4;
                region_only[offset] = region_only[offset].wrapping_add(120);
            }
        }
        let change = region_change(&frame, &region_only, width, height, region).expect("change");
        assert!(change.inside > 0.9, "inside {}", change.inside);
        assert_eq!(change.outside, 0.0);
        assert!(clean_capture_rendered(&change));

        // The whole frame differs (playback advanced): not evidence.
        let advanced = frame
            .iter()
            .map(|value| value.wrapping_add(40))
            .collect::<Vec<_>>();
        let change = region_change(&frame, &advanced, width, height, region).expect("change");
        assert!(change.inside > 0.9, "inside {}", change.inside);
        assert!(change.outside > 0.9, "outside {}", change.outside);
        assert!(!clean_capture_rendered(&change));

        // Mismatched buffers and collapsed regions are rejected.
        assert!(region_change(&frame, &frame[..8], width, height, region).is_none());
        assert!(region_change(&frame, &frame, width, height, [0.5, 0.5, 0.0, 0.0]).is_none());
    }
}
