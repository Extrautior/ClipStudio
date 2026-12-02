use super::theme;
use super::*;
use crate::app::{TrackHeights, format_duration};
use noisetoggle_clip_studio::project::{
    AudioMode, AudioTrackSettings, SPEED_PRESETS, format_speed,
};
use noisetoggle_clip_studio::selection::TimelineItem;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

const RULER_HEIGHT: f32 = 34.0;
/// Fixed width of the track header column on the left of the lanes.
const TRACK_HEADER_WIDTH: f32 = 156.0;
/// Below this panel width the header column is dropped so the lanes stay usable.
const TRACK_HEADER_MIN_PANEL: f32 = 560.0;
/// Persisted disclosure state for the individual audio source lanes.
const AUDIO_EXPANDED_ID: &str = "clip-studio-audio-lanes-expanded-v1";
/// Alternate lane tone (one step lighter than `theme::PANEL`).
fn lane_alt() -> Color32 {
    Color32::from_rgb(0x1D, 0x1E, 0x22)
}
const OVERLAY_LANE_TOP: f32 = 8.0;
/// Default Text lane height (user-resizable, presentation only).
const OVERLAY_LANE_HEIGHT: f32 = 22.0;
/// Default Blur lane height (user-resizable, presentation only).
const BLUR_LANE_HEIGHT: f32 = 22.0;
/// Gap below the Text lane before the Blur lane.
const LANE_GAP: f32 = 3.0;
/// Gap below the Blur lane before the video track.
const BLUR_VIDEO_GAP: f32 = 8.0;
const EDGE_WIDTH: f32 = 16.0;
const EDGE_HIT_PADDING: f32 = 7.0;
const MIN_TIMELINE_HEIGHT: f32 = 120.0;
const CLIP_MIN_HEIGHT: f32 = 72.0;
const AUDIO_HEADER_HEIGHT: f32 = 22.0;
const AUDIO_ROW_HEIGHT: f32 = 28.0;
const AUDIO_BOTTOM_PADDING: f32 = 8.0;
const AUDIO_FOOTER_HEIGHT: f32 = 24.0;
/// Bounds for the resizable presentation heights.
const TRACK_LANE_MIN_HEIGHT: f32 = 16.0;
const TRACK_LANE_MAX_HEIGHT: f32 = 48.0;
const VIDEO_MIN_HEIGHT: f32 = CLIP_MIN_HEIGHT;
const VIDEO_MAX_HEIGHT: f32 = 280.0;
const AUDIO_ROW_MIN_HEIGHT: f32 = 24.0;
const AUDIO_ROW_MAX_HEIGHT: f32 = 96.0;
/// Gap between the embedded audio group and the first external audio lane.
const EXTERNAL_TOP_GAP: f32 = 6.0;
const EXTERNAL_AUDIO_ROW_MIN_HEIGHT: f32 = 22.0;
const EXTERNAL_AUDIO_ROW_MAX_HEIGHT: f32 = 120.0;
/// Half-height of the drag strip on a row boundary. The strip spans the whole
/// timeline width, not just the header column, so it stays 6 px tall.
const TRACK_RESIZE_HANDLE_HALF: f32 = 3.0;
/// Blank content kept below the final row so its resize strip is never clipped
/// by the bottom of the scroll canvas when the lane is scrolled all the way
/// down. The strip needs `TRACK_RESIZE_HANDLE_HALF` below the boundary itself.
const ROW_BOUNDARY_BOTTOM_PADDING: f32 = 8.0;
const COMPACT_LANE_HEIGHT: f32 = 18.0;
const COMPACT_AUDIO_ROW_HEIGHT: f32 = 24.0;
const COMPACT_VIDEO_MIN_HEIGHT: f32 = 56.0;
const COMPACT_CLIP_MAX_HEIGHT: f32 = 72.0;
const CLIP_MAX_HEIGHT: f32 = 104.0;
const PLAYHEAD_HIT_WIDTH: f32 = 10.0;
const GAIN_LINE_HIT_HEIGHT: f32 = 8.0;
const GAIN_MIN: f64 = 0.0;
const GAIN_MAX: f64 = 2.0;
const SCRUB_INTERVAL: Duration = Duration::from_millis(16);
const SOURCE_PREVIEW_INTERVAL: Duration = Duration::from_millis(33);
/// Distance from either viewport edge where a trim drag starts auto-panning.
const AUTO_PAN_MARGIN: f32 = 28.0;
/// Upper bound on the scroll offset change produced by one auto-pan frame.
const AUTO_PAN_MAX_POINTS: f32 = 18.0;
/// Consecutive frames the pointer must dwell inside the extending edge's margin
/// before edge-hold extension starts. This keeps a click on a handle that sits
/// on the viewport boundary from trimming anything.
const EDGE_HOLD_ARM_FRAMES: u32 = 12;
/// Pointer depth into or past the margin that reaches the full edge-hold rate.
/// Entries exactly on the viewport edge still move at `AUTO_PAN_MARGIN` of it.
const EDGE_HOLD_RAMP_POINTS: f32 = 90.0;
const VIEW_STATE_ID: &str = "clip-studio-timeline-view-state-v1";
const TIMELINE_SCROLL_ID: &str = "clip-studio-timeline-scroll";
const TIMELINE_PENDING_SCROLL_ID: &str = "clip-studio-timeline-pending-scroll";
/// The live drawing rect of the timeline, published for Explorer drop mapping.
const TIMELINE_DROP_TARGET_ID: &str = "clip-studio-timeline-drop-target-v1";
const TIMELINE_RESET_VIEW_ID: &str = "clip-studio-timeline-reset-view";
/// Fit is zoom 1.0; zooming out is allowed down to 0.25 so the view can show
/// roughly four project lengths with empty space past the end. "Fit" stays an
/// explicit action that returns to exactly 1.0.
pub(super) const TIMELINE_MIN_ZOOM: f32 = 0.25;
pub(super) const TIMELINE_MAX_ZOOM: f32 = 64.0;
const TIMELINE_FIT_ZOOM: f32 = 1.0;

/// The timeline rectangle and duration at the last painted frame. Explorer
/// drops are mapped through it without the picker or app knowing the scroll
/// and zoom state.
#[derive(Clone, Copy, Debug)]
pub(super) struct TimelineDropTarget {
    pub rect: egui::Rect,
    pub duration_ms: u64,
}

pub(super) fn drop_target(context: &egui::Context) -> Option<TimelineDropTarget> {
    context.data(|data| data.get_temp::<TimelineDropTarget>(egui::Id::new(TIMELINE_DROP_TARGET_ID)))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum GestureKind {
    #[default]
    TrimStart,
    TrimEnd,
    Reorder,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TrimSide {
    Start,
    End,
}

impl TrimSide {
    fn gesture_kind(self) -> GestureKind {
        match self {
            Self::Start => GestureKind::TrimStart,
            Self::End => GestureKind::TrimEnd,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct TrimPressHit {
    segment_index: usize,
    side: TrimSide,
    edge_x: f32,
}

#[derive(Clone, Copy, Debug)]
struct ScrubGesture {
    grab_offset_x: f32,
}

#[derive(Clone, Debug)]
struct GainGesture {
    segment_index: usize,
    track_id: u32,
    anchor_y: f32,
    anchor_gain: f64,
    lane: egui::Rect,
    original_gain: f64,
    candidate_gain: f64,
}

#[derive(Clone)]
struct TimelineGesture {
    segment_index: usize,
    kind: GestureKind,
    anchor_x: f32,
    source_ms_per_point: f64,
    geometry: TimelineViewGeometry,
    original: Segment,
    candidate: Segment,
    reorder_target: usize,
    moved: bool,
    /// Signed gap shift for a free-space move: a body drag that stays between
    /// its neighbours slides the clip through the empty space instead of
    /// reordering, trading `gap_before_ms` with the following section. Zero
    /// while the pointer targets another index (a real reorder).
    move_shift_ms: i64,
    original_playhead_ms: u64,
    /// Alt held while trimming: neighbours ripple instead of leaving a gap.
    ripple: bool,
}

#[derive(Clone, Copy, Debug)]
struct TrimDragScroll {
    /// Horizontal scroll offset when the pointer was grabbed.
    grab_scroll: f32,
    /// Scroll offset requested for the current drag frame, after auto-pan.
    scroll: f32,
    /// Extra source-edge travel accumulated by holding at the extending edge
    /// when the view cannot scroll any further that way.
    edge_hold_points: f32,
    /// Consecutive frames the pointer has been held inside the extending edge's
    /// margin; arm the hold only after a short dwell so a click does nothing.
    edge_hold_frames: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HeightTarget {
    Text,
    Blur,
    Video,
    AudioRow(usize),
    /// External audio lanes, indexed by lane order.
    ExternalAudioRow(usize),
}

/// Identity of one draggable horizontal row boundary.
///
/// The timeline glue only needs a stable row id; this stays separate from the
/// persisted [`HeightTarget`] slots so future independent audio lanes (which
/// have no preference slot yet) can reuse the exact same hit-testing and drag
/// path by adding a key, without touching clip interaction code.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum RowBoundaryKey {
    Text,
    Blur,
    Video,
    Audio(usize),
    /// External audio lanes from `Project.audio_lanes`, indexed by lane order.
    ExternalAudio(usize),
}

impl RowBoundaryKey {
    fn height_target(self) -> Option<HeightTarget> {
        match self {
            Self::Text => Some(HeightTarget::Text),
            Self::Blur => Some(HeightTarget::Blur),
            Self::Video => Some(HeightTarget::Video),
            Self::Audio(index) => Some(HeightTarget::AudioRow(index)),
            Self::ExternalAudio(index) => Some(HeightTarget::ExternalAudioRow(index)),
        }
    }

    fn id_code(self) -> u32 {
        match self {
            Self::Text => 0,
            Self::Blur => 1,
            Self::Video => 2,
            Self::Audio(index) => 3 + index as u32,
            Self::ExternalAudio(index) => 1_000_000 + index as u32,
        }
    }

    fn label(self) -> String {
        match self {
            Self::Text => "Text track".to_owned(),
            Self::Blur => "Blur track".to_owned(),
            Self::Video => "Video track".to_owned(),
            Self::Audio(index) => format!("audio track {}", index + 1),
            Self::ExternalAudio(index) => format!("audio lane {}", index + 1),
        }
    }
}

/// One horizontal boundary between timeline rows, in content coordinates.
#[derive(Clone, Copy, Debug)]
struct RowBoundary {
    key: RowBoundaryKey,
    /// Y of the boundary itself.
    y: f32,
    /// Height of the row being resized, used as the drag origin.
    start_height: f32,
}

/// In-flight drag of a row boundary. Heights live in UI preferences, but the
/// grab origin is transient and kept here.
#[derive(Clone, Copy, Debug)]
struct HeightDrag {
    key: RowBoundaryKey,
    press_y: f32,
    start_height: f32,
}

#[derive(Clone, Default)]
struct TimelineViewState {
    project_id: Option<String>,
    gesture: Option<TimelineGesture>,
    trim_drag_scroll: Option<TrimDragScroll>,
    scrub: Option<ScrubGesture>,
    gain: Option<GainGesture>,
    last_scrub: Option<Instant>,
    last_trim_preview: Option<Instant>,
    audio_expanded: Option<bool>,
    audio_row_offset: usize,
    audio_waveform_signature: Option<u64>,
    /// Signature for the stem waveforms the collapsed summary needs in
    /// Individual mode, tracked separately so expanding the group still forces
    /// a fresh request as before.
    collapsed_waveform_signature: Option<u64>,
    last_zoom: Option<f32>,
    /// Last drawn viewport width, so a window resize refits the zoom factor to
    /// the new width instead of keeping a scale computed for the old one.
    last_viewport_width: Option<f32>,
    pixels_per_ms: Option<f64>,
    scroll_extent_ms: Option<u64>,
    lane_scroll: f32,
    compact_tracks: bool,
    /// Active track-boundary drag, if any.
    height_drag: Option<HeightDrag>,
}

impl TimelineViewState {
    fn is_dragging(&self) -> bool {
        self.gesture.is_some() || self.scrub.is_some() || self.gain.is_some()
    }
}

#[derive(Clone, Copy)]
struct ReorderPreview {
    source: usize,
    target: usize,
    pointer: egui::Pos2,
}

#[derive(Clone, Copy)]
struct TrimGestureGeometry {
    total_duration_ms: u64,
    speed: f64,
    width: f32,
    original_playhead_ms: u64,
}

#[derive(Clone, Copy, Debug)]
struct TimelineViewGeometry {
    duration_ms: u64,
    pixels_per_ms: f64,
}

impl TimelineViewGeometry {
    fn content_width(self) -> f32 {
        (self.duration_ms as f64 * self.pixels_per_ms)
            .max(1.0)
            .min(f32::MAX as f64) as f32
    }
}

#[derive(Clone, Copy)]
struct TrimHitRects {
    start: egui::Rect,
    end: egui::Rect,
    body: egui::Rect,
}

#[derive(Clone, Copy, Debug)]
struct AudioLaneView {
    segment_index: usize,
    track_index: usize,
    track_id: u32,
    lane: egui::Rect,
    gain_line: egui::Rect,
    mute: egui::Rect,
    solo: egui::Rect,
}

#[derive(Clone, Debug)]
struct TimelineLayout {
    clip_top: f32,
    clip_bottom: f32,
    audio_expanded: bool,
    audio_rows: Vec<egui::Rect>,
    audio_header: Option<egui::Rect>,
    audio_footer: Option<egui::Rect>,
    audio_total_rows: usize,
    audio_start_row: usize,
    audio_visible_rows: usize,
    /// Independent audio lanes drawn below the embedded audio group.
    external_rows: Vec<(u32, egui::Rect)>,
    content_height: f32,
}

/// Lane geometry captured while the timeline draws, so the fixed header
/// column can label the same rows without duplicating the layout maths.
#[derive(Clone, Default)]
struct TrackHeaderSnapshot {
    text_lane: Option<egui::Rect>,
    blur_lane: Option<egui::Rect>,
    overlay_count: usize,
    blur_count: usize,
    clip_top: f32,
    clip_bottom: f32,
    audio_group: Option<egui::Rect>,
    audio_expanded: bool,
    audio_rows: Vec<egui::Rect>,
    audio_track_names: Vec<String>,
    audio_mode: Option<AudioMode>,
    video_source_name: Option<String>,
    /// Selected clip index, so the collapsed group's mute acts on one clip.
    audio_active: Option<usize>,
    /// External audio lanes, in draw order, with their content rects.
    external_lanes: Vec<(u32, egui::Rect)>,
}

#[derive(Clone, Copy, Default)]
struct PrimaryPointerFrame {
    press: Option<egui::Pos2>,
    latest: Option<egui::Pos2>,
    release: Option<egui::Pos2>,
}

struct TimelineFrameSnapshot {
    duration_ms: u64,
    /// Last audible millisecond of the independent audio clips. The view may
    /// extend past the video so the dimmed overhang stays visible.
    audio_end_ms: u64,
    /// Lane ids in draw order (ascending id).
    audio_lane_ids: Vec<u32>,
    map: noisetoggle_clip_studio::project::TimelineMap,
    segments: Vec<Segment>,
    overlays: Vec<noisetoggle_clip_studio::project::TextOverlay>,
    blur_regions: Vec<BlurRegion>,
}

#[derive(Clone, Copy)]
enum TimelineAction {
    Split,
    Duplicate,
    ResetTrim,
    RippleDelete,
}

/// Fits the complete edit in the timeline viewport for the editor toolbar.
pub(super) fn fit_timeline_view(studio: &mut Studio, ui: &egui::Ui) {
    studio.timeline_zoom = TIMELINE_FIT_ZOOM;
    ui.data_mut(|data| {
        data.insert_temp(egui::Id::new(TIMELINE_PENDING_SCROLL_ID), 0.0_f32);
        data.insert_temp(egui::Id::new(TIMELINE_RESET_VIEW_ID), true);
    });
    ui.ctx().request_repaint();
}

pub(super) fn show_audio_lanes(context: &egui::Context) {
    context.data_mut(|data| {
        let id = egui::Id::new(VIEW_STATE_ID);
        let mut state = data.get_temp::<TimelineViewState>(id).unwrap_or_default();
        state.audio_expanded = Some(true);
        data.insert_temp(id, state);
        data.insert_persisted(egui::Id::new(AUDIO_EXPANDED_ID), true);
    });
}

/// Whether the timeline currently uses compact track heights (toolbar menu).
pub(super) fn timeline_compact_tracks(context: &egui::Context) -> bool {
    context.data_mut(|data| {
        data.get_temp::<TimelineViewState>(egui::Id::new(VIEW_STATE_ID))
            .is_some_and(|state| state.compact_tracks)
    })
}

/// Sets compact track heights from the toolbar menu.
pub(super) fn set_timeline_compact_tracks(context: &egui::Context, compact: bool) {
    context.data_mut(|data| {
        let id = egui::Id::new(VIEW_STATE_ID);
        let mut state = data.get_temp::<TimelineViewState>(id).unwrap_or_default();
        state.compact_tracks = compact;
        state.lane_scroll = 0.0;
        data.insert_temp(id, state);
    });
    context.request_repaint();
}

/// Clears every custom track height back to the timeline defaults.
pub(super) fn reset_track_heights(studio: &mut Studio, context: &egui::Context) {
    studio.preferences.track_heights = TrackHeights::default();
    studio.save_track_heights();
    context.data_mut(|data| {
        let id = egui::Id::new(VIEW_STATE_ID);
        if let Some(mut state) = data.get_temp::<TimelineViewState>(id) {
            state.height_drag = None;
            data.insert_temp(id, state);
        }
    });
    context.request_repaint();
}

fn clamp_track_height(value: Option<f32>, default: f32, min: f32, max: f32) -> f32 {
    value
        .filter(|height| height.is_finite())
        .unwrap_or(default)
        .clamp(min, max)
}

fn text_lane_height(compact: bool, heights: &TrackHeights) -> f32 {
    if compact {
        COMPACT_LANE_HEIGHT
    } else {
        clamp_track_height(
            heights.text,
            OVERLAY_LANE_HEIGHT,
            TRACK_LANE_MIN_HEIGHT,
            TRACK_LANE_MAX_HEIGHT,
        )
    }
}

fn blur_lane_height(compact: bool, heights: &TrackHeights) -> f32 {
    if compact {
        COMPACT_LANE_HEIGHT
    } else {
        clamp_track_height(
            heights.blur,
            BLUR_LANE_HEIGHT,
            TRACK_LANE_MIN_HEIGHT,
            TRACK_LANE_MAX_HEIGHT,
        )
    }
}

/// Offset from the top of the lane area to the top of the video track. Derived
/// from the (resizable) Text and Blur lane heights so those stay aligned.
fn clip_top_offset_for(compact: bool, heights: &TrackHeights) -> f32 {
    let top = if compact { 6.0 } else { OVERLAY_LANE_TOP };
    let gap_after_blur = if compact { 10.0 } else { BLUR_VIDEO_GAP };
    top + text_lane_height(compact, heights)
        + LANE_GAP
        + blur_lane_height(compact, heights)
        + gap_after_blur
}

fn audio_row_height_for(compact: bool, heights: &TrackHeights, index: usize) -> f32 {
    if compact {
        COMPACT_AUDIO_ROW_HEIGHT
    } else {
        clamp_track_height(
            heights.audio_rows.get(index).copied(),
            AUDIO_ROW_HEIGHT,
            AUDIO_ROW_MIN_HEIGHT,
            AUDIO_ROW_MAX_HEIGHT,
        )
    }
}

fn external_row_height_for(compact: bool, heights: &TrackHeights, index: usize) -> f32 {
    if compact {
        super::timeline_audio_clips::EXTERNAL_AUDIO_ROW_COMPACT
    } else {
        clamp_track_height(
            heights.external_audio_rows.get(index).copied(),
            super::timeline_audio_clips::EXTERNAL_AUDIO_ROW_HEIGHT,
            EXTERNAL_AUDIO_ROW_MIN_HEIGHT,
            EXTERNAL_AUDIO_ROW_MAX_HEIGHT,
        )
    }
}

fn video_min_height(compact: bool) -> f32 {
    if compact {
        COMPACT_VIDEO_MIN_HEIGHT
    } else {
        VIDEO_MIN_HEIGHT
    }
}

/// Keeps a lane row (or the audio group header) fully inside the visible lane
/// clip so its controls can never scroll out of reach.
fn clamp_row_visible(row: egui::Rect, clip: egui::Rect) -> egui::Rect {
    if !clip.is_positive() {
        return row;
    }
    let max_top = (clip.bottom() - row.height()).max(clip.top());
    let top = row.top().clamp(clip.top(), max_top);
    egui::Rect::from_min_size(egui::pos2(row.left(), top), row.size())
}

/// Grows a row's right edge out to the scroll canvas so a background never
/// stops short of the visible width.
fn widen_rect(rect: egui::Rect, right: f32) -> egui::Rect {
    egui::Rect::from_min_max(rect.min, egui::pos2(right.max(rect.right()), rect.max.y))
}

fn height_bounds(target: HeightTarget, compact: bool) -> (f32, f32) {
    match target {
        HeightTarget::Text | HeightTarget::Blur => (TRACK_LANE_MIN_HEIGHT, TRACK_LANE_MAX_HEIGHT),
        HeightTarget::Video => (video_min_height(compact), VIDEO_MAX_HEIGHT),
        HeightTarget::AudioRow(_) => (AUDIO_ROW_MIN_HEIGHT, AUDIO_ROW_MAX_HEIGHT),
        HeightTarget::ExternalAudioRow(_) => {
            (EXTERNAL_AUDIO_ROW_MIN_HEIGHT, EXTERNAL_AUDIO_ROW_MAX_HEIGHT)
        }
    }
}

fn apply_track_height(
    heights: &mut TrackHeights,
    target: HeightTarget,
    height: f32,
    compact: bool,
) {
    let (min, max) = height_bounds(target, compact);
    let height = if height.is_finite() {
        height.clamp(min, max)
    } else {
        min
    };
    match target {
        HeightTarget::Text => heights.text = Some(height),
        HeightTarget::Blur => heights.blur = Some(height),
        HeightTarget::Video => heights.video = Some(height),
        HeightTarget::AudioRow(index) => {
            if heights.audio_rows.len() <= index {
                heights.audio_rows.resize(index + 1, AUDIO_ROW_HEIGHT);
            }
            heights.audio_rows[index] = height;
        }
        HeightTarget::ExternalAudioRow(index) => {
            if heights.external_audio_rows.len() <= index {
                heights.external_audio_rows.resize(
                    index + 1,
                    super::timeline_audio_clips::EXTERNAL_AUDIO_ROW_HEIGHT,
                );
            }
            heights.external_audio_rows[index] = height;
        }
    }
}

fn reset_track_height(heights: &mut TrackHeights, target: HeightTarget) {
    match target {
        HeightTarget::Text => heights.text = None,
        HeightTarget::Blur => heights.blur = None,
        HeightTarget::Video => heights.video = None,
        HeightTarget::AudioRow(index) => {
            if index < heights.audio_rows.len() {
                heights.audio_rows[index] = AUDIO_ROW_HEIGHT;
            }
        }
        HeightTarget::ExternalAudioRow(index) => {
            if index < heights.external_audio_rows.len() {
                heights.external_audio_rows[index] =
                    super::timeline_audio_clips::EXTERNAL_AUDIO_ROW_HEIGHT;
            }
        }
    }
}

fn resolve_timeline_scale(
    viewport_width: f32,
    duration_ms: u64,
    zoom: f32,
    previous_zoom: Option<f32>,
    previous_scale: Option<f64>,
    reset: bool,
) -> f64 {
    let fit_scale = viewport_width.max(1.0) as f64 / duration_ms.max(1) as f64;
    if reset || previous_scale.is_none() {
        return (fit_scale * zoom.max(0.001) as f64).max(1.0e-9);
    }
    let previous_scale = previous_scale.unwrap_or(fit_scale);
    let previous_zoom = previous_zoom.unwrap_or(zoom).max(0.001);
    if (zoom - previous_zoom).abs() > 0.0001 {
        (previous_scale * zoom as f64 / previous_zoom as f64).max(1.0e-9)
    } else {
        previous_scale
    }
}

fn retained_scroll_extent(previous_extent: Option<u64>, duration_ms: u64, reset: bool) -> u64 {
    if reset {
        duration_ms
    } else {
        previous_extent.unwrap_or(duration_ms).max(duration_ms)
    }
}

/// Visible span of the timeline canvas, in output milliseconds.
///
/// At or above fit the project is mapped over the scrollable content canvas,
/// so the visible span is simply the project duration. When zoomed further out
/// the canvas stays viewport-wide (the ruler, lanes and empty space past the
/// end keep filling it) and the pointer maps over a longer span; at zoom 0.25
/// that span is about four project lengths.
fn visible_timeline_duration(
    canvas_width: f32,
    content_width: f32,
    scale: f64,
    geometry_duration: u64,
) -> u64 {
    if canvas_width > content_width + 0.5 {
        ((canvas_width as f64 / scale.max(1.0e-9)).round() as u64).max(geometry_duration)
    } else {
        geometry_duration
    }
}

#[derive(Clone, Copy)]
struct ZoomAnchor {
    viewport_width: f32,
    previous_scale: f64,
    scale: f64,
    duration_ms: u64,
    current_scroll: f32,
    pointer_x: Option<f32>,
    playhead_ms: u64,
    new_content_width: f32,
}

fn zoom_anchored_scroll_offset(anchor: ZoomAnchor) -> f32 {
    let ZoomAnchor {
        viewport_width,
        previous_scale,
        scale,
        duration_ms,
        current_scroll,
        pointer_x,
        playhead_ms,
        new_content_width,
    } = anchor;
    let viewport_width = viewport_width.max(1.0);
    let new_content_width = new_content_width.max(1.0);
    let previous_scale = previous_scale.max(1.0e-9);
    let scale = scale.max(1.0e-9);
    let (anchor_time_ms, anchor_x) = if let Some(anchor_x) = pointer_x {
        let anchor_x = anchor_x.clamp(0.0, viewport_width);
        let content_x = (current_scroll + anchor_x).max(0.0);
        (
            (content_x as f64 / previous_scale).min(duration_ms as f64),
            anchor_x,
        )
    } else {
        let anchor_time_ms = playhead_ms.min(duration_ms) as f64;
        let playhead_screen_x = (anchor_time_ms * previous_scale) as f32 - current_scroll;
        let anchor_x = if (0.0..=viewport_width).contains(&playhead_screen_x) {
            playhead_screen_x
        } else {
            viewport_width * 0.5
        };
        (anchor_time_ms, anchor_x)
    };
    ((anchor_time_ms * scale) as f32 - anchor_x)
        .clamp(0.0, (new_content_width - viewport_width).max(0.0))
}

/// Full-width editor timeline with pointer-first trim, scrub, reorder and linked audio lanes.
pub(super) fn timeline(studio: &mut Studio, ui: &mut egui::Ui) {
    let Some(segment_count) = studio
        .project
        .as_ref()
        .map(|project| project.segments.len())
    else {
        return;
    };
    if studio
        .selected_segment
        .is_some_and(|index| index >= segment_count)
    {
        studio.selected_segment = None;
    }

    let snapshot = studio
        .project
        .as_ref()
        .map(|project| TimelineFrameSnapshot {
            duration_ms: project.duration_ms(),
            audio_end_ms: project
                .audio_clips
                .iter()
                .map(|clip| clip.timeline_end_ms())
                .max()
                .unwrap_or(0),
            audio_lane_ids: {
                let mut ids = project
                    .audio_lanes
                    .iter()
                    .map(|lane| lane.id)
                    .collect::<Vec<_>>();
                ids.sort_unstable();
                ids
            },
            map: project.timeline_map(),
            segments: project.segments.clone(),
            overlays: project.overlays.clone(),
            blur_regions: project.blur_regions.clone(),
        });
    let Some(snapshot) = snapshot else {
        return;
    };
    // External audio may overhang the video; the view includes that span so
    // the dimmed, non-exported part is visible and reachable.
    let duration = snapshot.duration_ms.max(snapshot.audio_end_ms);
    if duration == 0 {
        ui.add_space(8.0);
        ui.label(theme::muted_text(
            "The timeline is empty. Append a recording to begin.",
        ));
        return;
    }

    let state_id = egui::Id::new(VIEW_STATE_ID);
    let mut view_state = ui
        .data_mut(|data| data.get_temp::<TimelineViewState>(state_id))
        .unwrap_or_default();
    let project_id = studio.project_clip.clone();
    if view_state.project_id != project_id {
        view_state = TimelineViewState {
            project_id,
            ..TimelineViewState::default()
        };
    }
    // The individual audio lanes are collapsed on first use and remember the
    // user's disclosure choice across projects and sessions.
    view_state.audio_expanded = Some(
        ui.data_mut(|data| *data.get_persisted_mut_or(egui::Id::new(AUDIO_EXPANDED_ID), false)),
    );
    if view_state.gesture.as_ref().is_some_and(|gesture| {
        snapshot
            .segments
            .get(gesture.segment_index)
            .is_none_or(|segment| segment.path != gesture.original.path)
    }) {
        view_state.gesture = None;
        if let Some(drag) = view_state.trim_drag_scroll.take() {
            ui.data_mut(|data| {
                data.insert_temp(
                    egui::Id::new(TIMELINE_PENDING_SCROLL_ID),
                    drag.scroll.max(0.0),
                );
            });
        }
    }
    if view_state.gain.as_ref().is_some_and(|gesture| {
        snapshot
            .segments
            .get(gesture.segment_index)
            .is_none_or(|segment| {
                !segment
                    .audio_tracks
                    .iter()
                    .any(|track| track.track_id == gesture.track_id)
            })
    }) {
        view_state.gain = None;
    }
    if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
        if let Some(gesture) = view_state.gesture.take()
            && matches!(gesture.kind, GestureKind::TrimStart | GestureKind::TrimEnd)
        {
            studio.set_playhead(gesture.original_playhead_ms);
            if let Some(drag) = view_state.trim_drag_scroll.take() {
                // Keep the point of the timeline under the viewport that the
                // drag left it at rather than jumping back to the grab offset.
                ui.data_mut(|data| {
                    data.insert_temp(
                        egui::Id::new(TIMELINE_PENDING_SCROLL_ID),
                        drag.scroll.max(0.0),
                    );
                });
            }
        }
        view_state.trim_drag_scroll = None;
        if let Some(gesture) = view_state.gain.take() {
            set_track_gain_live(
                studio,
                gesture.segment_index,
                gesture.track_id,
                gesture.original_gain,
            );
            studio.refresh_live_audio();
        }
        view_state.scrub = None;
        view_state.last_trim_preview = None;
    }
    // Preview the ripple a trim will commit so neighbouring sections move with
    // the drag instead of jumping when the pointer is released.
    let preview_map = trim_preview_map(
        &snapshot.map,
        &snapshot.segments,
        view_state.gesture.as_ref(),
    );
    let map = &preview_map;
    let height = ui.available_height().max(MIN_TIMELINE_HEIGHT);
    let full_viewport = ui.available_rect_before_wrap();
    let header_width = if full_viewport.width() >= TRACK_HEADER_MIN_PANEL {
        TRACK_HEADER_WIDTH
    } else {
        0.0
    };
    let (region, _) =
        ui.allocate_exact_size(Vec2::new(full_viewport.width(), height), Sense::hover());
    let header_rect =
        egui::Rect::from_min_size(region.min, Vec2::new(header_width, region.height()));
    let viewport = egui::Rect::from_min_max(
        egui::pos2(region.left() + header_width, region.top()),
        region.max,
    );
    let pointer = ui
        .input(|input| input.pointer.hover_pos())
        .filter(|position| viewport.contains(*position));
    let zoom_delta = if pointer.is_some() && ui.input(|input| input.modifiers.ctrl) {
        ui.ctx().input(|input| input.zoom_delta())
    } else {
        1.0
    };
    let previous_zoom = view_state.last_zoom;
    let trimming = view_state.gesture.as_ref().is_some_and(|gesture| {
        matches!(gesture.kind, GestureKind::TrimStart | GestureKind::TrimEnd)
    });
    let zoom = if trimming {
        previous_zoom.unwrap_or(studio.timeline_zoom)
    } else {
        (studio.timeline_zoom * zoom_delta).clamp(TIMELINE_MIN_ZOOM, TIMELINE_MAX_ZOOM)
    };
    let reset_view = ui.data_mut(|data| {
        data.remove_temp::<bool>(egui::Id::new(TIMELINE_RESET_VIEW_ID))
            .unwrap_or(false)
    });
    let viewport_width = viewport.width();
    let viewport_resized = view_state
        .last_viewport_width
        .is_some_and(|previous| (previous - viewport_width).abs() > 0.5);
    view_state.last_viewport_width = Some(viewport_width);
    // A width change only refits the scale while the user is at Fit and not in
    // the middle of a gesture. Otherwise a scrollbar appearing, the audio group
    // expanding, the inspector toggling or a trim/move must leave the zoom the
    // user chose untouched; their pixel scale carries over to the new width.
    let at_fit = (zoom - TIMELINE_FIT_ZOOM).abs() <= 0.001;
    let gesture_active = view_state.gesture.is_some() || view_state.scrub.is_some();
    let refit = reset_view || (viewport_resized && at_fit && !gesture_active);
    let scale = resolve_timeline_scale(
        viewport_width,
        duration,
        zoom,
        previous_zoom,
        view_state.pixels_per_ms,
        refit,
    );
    let zoom_changed = previous_zoom.is_some_and(|previous| (zoom - previous).abs() > 0.0001);
    let previous_scale = view_state.pixels_per_ms.unwrap_or(scale);
    // Keep the scroll range from collapsing when an edit shortens the project.
    // The live drawing rect still follows the edited duration; an active trim
    // gesture supplies its own frozen extent through `gesture.geometry`.
    let scroll_extent_ms = retained_scroll_extent(
        view_state.scroll_extent_ms,
        duration,
        reset_view || zoom_changed || view_state.scroll_extent_ms.is_none(),
    );
    let live_geometry = TimelineViewGeometry {
        duration_ms: duration,
        pixels_per_ms: scale,
    };
    let geometry = view_state
        .gesture
        .as_ref()
        .map_or(live_geometry, |gesture| gesture.geometry);
    let geometry_duration = geometry.duration_ms;
    let content_width = geometry.content_width();
    // When zoomed out below fit the project is narrower than the viewport, but
    // the ruler, lanes and empty space still fill it: the canvas keeps the
    // viewport width and the pointer maps over a longer visible span. Zooming
    // in keeps the historical behaviour (a wider scrollable canvas).
    let canvas_width = content_width.max(viewport.width());
    let view_duration =
        visible_timeline_duration(canvas_width, content_width, scale, geometry_duration);
    // Match ScrollArea::id_salt(TIMELINE_SCROLL_ID), which wraps the salt in Id::new first.
    let scroll_id = ui.make_persistent_id(egui::Id::new(TIMELINE_SCROLL_ID));
    let current_scroll =
        egui::scroll_area::State::load(ui.ctx(), scroll_id).map_or(0.0, |state| state.offset.x);
    // A trim gesture may temporarily expand past the retained extent after a
    // reset; keep the scroll canvas large enough to draw the extended edge.
    let scroll_width = content_width
        .max((scroll_extent_ms as f64 * scale).max(1.0) as f32)
        .max(viewport.width());
    view_state.pixels_per_ms = Some(scale);
    view_state.scroll_extent_ms = Some(scroll_extent_ms);
    let anchored_scroll = if zoom_changed && !reset_view {
        Some(zoom_anchored_scroll_offset(ZoomAnchor {
            viewport_width: viewport.width(),
            previous_scale,
            scale,
            duration_ms: duration,
            current_scroll,
            pointer_x: pointer.map(|position| position.x - viewport.left()),
            playhead_ms: studio.playhead_ms,
            new_content_width: scroll_width,
        }))
    } else {
        None
    };
    let mut requested_scroll = ui
        .data_mut(|data| data.remove_temp::<f32>(egui::Id::new(TIMELINE_PENDING_SCROLL_ID)))
        .or(if reset_view {
            Some(0.0)
        } else {
            anchored_scroll
        });
    if let Some(drag) = view_state.trim_drag_scroll.as_mut() {
        // Auto-pan while the edge is dragged toward an edge of the viewport.
        // Only the scroll offset changes; the scale derived above is untouched.
        let anchor_x = view_state
            .gesture
            .as_ref()
            .map_or(0.0, |gesture| gesture.anchor_x);
        if ui.input(|input| input.pointer.primary_down())
            && let Some(position) = ui.input(|input| input.pointer.latest_pos())
        {
            let maximum = (scroll_width - viewport.width()).max(0.0);
            drag.scroll = (drag.scroll
                + auto_pan_delta(position.x, anchor_x, viewport.left(), viewport.right()))
            .clamp(0.0, maximum);
        }
        requested_scroll = Some(drag.scroll);
    }
    let lane_viewport_top = viewport.top() + RULER_HEIGHT;
    let scroll_delta = ui.input(|input| input.smooth_scroll_delta);
    let mut consumed_scroll = false;
    if !trimming
        && pointer.is_some()
        && !ui.input(|input| input.modifiers.ctrl)
        && scroll_delta != Vec2::ZERO
    {
        let shift = ui.input(|input| input.modifiers.shift);
        if shift || pointer.is_some_and(|position| position.y < lane_viewport_top) {
            let delta = scroll_delta.x + scroll_delta.y;
            let maximum = (scroll_width - viewport.width()).max(0.0);
            requested_scroll =
                Some((requested_scroll.unwrap_or(current_scroll) - delta).clamp(0.0, maximum));
            consumed_scroll = true;
        } else if pointer.is_some_and(|position| position.y >= lane_viewport_top) {
            view_state.lane_scroll = (view_state.lane_scroll - scroll_delta.y).max(0.0);
            consumed_scroll = true;
        }
    }
    if consumed_scroll {
        ui.ctx()
            .input_mut(|input| input.smooth_scroll_delta = Vec2::ZERO);
        ui.ctx().request_repaint();
    }
    studio.timeline_zoom = zoom;
    view_state.last_zoom = Some(zoom);

    let mut scroll_area = egui::ScrollArea::horizontal()
        .auto_shrink([false, false])
        .id_salt(TIMELINE_SCROLL_ID)
        .scroll_source(egui::scroll_area::ScrollSource {
            scroll_bar: !trimming,
            drag: false,
            mouse_wheel: false,
        })
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded);
    if let Some(offset) = requested_scroll {
        scroll_area = scroll_area.horizontal_scroll_offset(offset);
    }
    let total_audio_rows = audio_track_row_count(&snapshot.segments);
    let audio_track_names: Vec<String> = (0..total_audio_rows)
        .map(|index| {
            snapshot
                .segments
                .iter()
                .find_map(|segment| segment.audio_tracks.get(index))
                .map_or_else(|| format!("Track {}", index + 1), track_display_name)
        })
        .collect();
    let header_mode = studio
        .selected_segment
        .and_then(|index| snapshot.segments.get(index))
        .or_else(|| snapshot.segments.first())
        .map(|segment| segment.resolved_audio_mode());
    let video_source_name = studio
        .selected_segment
        .and_then(|index| snapshot.segments.get(index))
        .or_else(|| snapshot.segments.first())
        .and_then(|segment| segment.path.file_name())
        .and_then(|name| name.to_str())
        .map(str::to_owned);
    let track_heights = studio.preferences.track_heights.clone();
    let external_lane_ids = snapshot.audio_lane_ids.clone();
    let mut header_snapshot: Option<TrackHeaderSnapshot> = None;
    let mut lanes_ui = ui.new_child(egui::UiBuilder::new().max_rect(viewport));
    scroll_area.show(&mut lanes_ui, |ui| {
            let duration = view_duration;
            let (scroll_rect, _) =
                ui.allocate_exact_size(Vec2::new(scroll_width, height), Sense::hover());
            let rect = egui::Rect::from_min_size(
                scroll_rect.min,
                Vec2::new(canvas_width.max(1.0), height),
            );
            // Backgrounds paint across the whole scroll canvas (past the project
            // end and any retained scroll extent) so empty time never shows a
            // dark strip.
            let canvas = egui::Rect::from_min_size(
                scroll_rect.min,
                Vec2::new(scroll_rect.width().max(rect.width()), height),
            );
            ui.data_mut(|data| {
                data.insert_temp(
                    egui::Id::new(TIMELINE_DROP_TARGET_ID),
                    TimelineDropTarget {
                        rect,
                        duration_ms: duration,
                    },
                );
            });
            let painter = ui.painter_at(scroll_rect);
            painter.rect_filled(scroll_rect, 0.0, theme::BG);
            let timeline_painter = painter.with_clip_rect(rect.intersect(painter.clip_rect()));
            let lane_viewport = egui::Rect::from_min_max(
                egui::pos2(rect.left(), rect.top() + RULER_HEIGHT),
                rect.right_bottom(),
            );

            if total_audio_rows == 0 {
                view_state.audio_expanded = Some(false);
                view_state.audio_row_offset = 0;
            }
            let requested_audio = view_state.audio_expanded.unwrap_or(false);
            let unscrolled_layout = timeline_layout(
                lane_viewport,
                requested_audio,
                total_audio_rows,
                view_state.audio_row_offset,
                0.0,
                view_state.compact_tracks,
                &track_heights,
                &external_lane_ids,
            );
            let maximum_lane_scroll =
                (unscrolled_layout.content_height - lane_viewport.height()).max(0.0);
            if requested_audio
                && total_audio_rows > 0
                && view_state.audio_waveform_signature.is_none()
            {
                // Start at the top so the combined "All Audio" row is visible
                // together with the routing badge instead of scrolled away.
                view_state.lane_scroll = 0.0;
            }
            view_state.lane_scroll = view_state.lane_scroll.clamp(0.0, maximum_lane_scroll);
            let lane_scroll = view_state.lane_scroll;
            let layout = timeline_layout(
                lane_viewport,
                requested_audio,
                total_audio_rows,
                view_state.audio_row_offset,
                lane_scroll,
                view_state.compact_tracks,
                &track_heights,
                &external_lane_ids,
            );
            let lane_rect = egui::Rect::from_min_size(
                egui::pos2(rect.left(), lane_viewport.top() - lane_scroll),
                Vec2::new(rect.width(), layout.content_height),
            );
            let lane_painter = painter.with_clip_rect(lane_viewport.intersect(painter.clip_rect()));
            // Registered before the clip/lane interactions so every real hit
            // target sits on top of it. A click that reaches this response hit
            // empty space and clears the selection.
            let empty_rect = egui::Rect::from_min_max(
                egui::pos2(rect.left(), rect.top() + RULER_HEIGHT),
                egui::pos2(rect.right(), rect.bottom()),
            );
            let empty_response = ui.interact(
                empty_rect,
                egui::Id::new("clip-studio-timeline-empty"),
                Sense::click(),
            );
            if total_audio_rows > 0 {
                view_state.audio_row_offset = layout.audio_start_row;
            }
            let (header_text_lane, header_blur_lane) =
                timing_lane_rects(lane_rect, view_state.compact_tracks, &track_heights);
            let header_audio_group = if layout.audio_expanded {
                layout.audio_header
            } else {
                layout.audio_footer
            }
            .map(|group| clamp_row_visible(group, lane_viewport));
            header_snapshot = Some(TrackHeaderSnapshot {
                text_lane: header_text_lane.into(),
                blur_lane: header_blur_lane.into(),
                overlay_count: snapshot.overlays.len(),
                blur_count: snapshot.blur_regions.len(),
                clip_top: layout.clip_top,
                clip_bottom: layout.clip_bottom,
                audio_group: header_audio_group,
                audio_expanded: layout.audio_expanded,
                audio_rows: layout.audio_rows.clone(),
                audio_track_names: audio_track_names.clone(),
                audio_mode: header_mode,
                video_source_name: video_source_name.clone(),
                audio_active: None,
                external_lanes: layout.external_rows.clone(),
            });
            // Mixing in the open epoch makes reopening the same, unchanged
            // project request its stem waveforms again.
            let open_epoch = studio.editor_open_epoch();
            if layout.audio_expanded {
                let signature = audio_waveform_signature(&snapshot.segments) ^ open_epoch;
                if view_state.audio_waveform_signature != Some(signature) {
                    studio.request_timeline_track_waveforms();
                    view_state.audio_waveform_signature = Some(signature);
                }
            } else {
                view_state.audio_waveform_signature = None;
                // The collapsed summary draws the sum of the active stems when a
                // clip is in Individual mode, so those waveforms must be decoded
                // even while the individual lanes are hidden.
                let needs_stems = snapshot
                    .segments
                    .iter()
                    .any(|segment| {
                        segment.resolved_audio_mode() == AudioMode::Individual
                            && segment.audio_tracks.len() > 1
                    });
                if needs_stems {
                    let signature = audio_waveform_signature(&snapshot.segments) ^ open_epoch;
                    if view_state.collapsed_waveform_signature != Some(signature) {
                        studio.request_timeline_track_waveforms();
                        view_state.collapsed_waveform_signature = Some(signature);
                    }
                } else {
                    view_state.collapsed_waveform_signature = None;
                }
            }
            let row_boundary_spans = row_boundaries(
                &layout,
                Some(header_text_lane),
                Some(header_blur_lane),
            );

            let clip_top = layout.clip_top;
            let clip_bottom = layout.clip_bottom;
            let track_rect = egui::Rect::from_min_max(
                egui::pos2(rect.left(), clip_top),
                egui::pos2(canvas.right(), clip_bottom),
            );
            painter.rect_filled(track_rect, 0.0, theme::PANEL);

            draw_ruler(&painter, rect, duration, canvas.right());
            draw_timing_lanes(
                &lane_painter,
                lane_rect,
                duration,
                &snapshot.overlays,
                &snapshot.blur_regions,
                view_state.compact_tracks,
                &track_heights,
            );
            timing_lane_controls(
                studio,
                ui,
                lane_rect,
                lane_viewport,
                TimingLaneInput {
                    duration,
                    overlays: &snapshot.overlays,
                    blur_regions: &snapshot.blur_regions,
                    compact_tracks: view_state.compact_tracks,
                    heights: &track_heights,
                },
            );

            let pointer = primary_pointer_frame(ui);
            // A press on a row boundary belongs to the resize gesture: clip
            // selection, trimming, moving and gap closing must ignore it.
            let press_on_boundary = pointer
                .press
                .is_some_and(|press| press_on_row_boundary(&row_boundary_spans, press));
            let primary_down = ui.input(|input| input.pointer.primary_down());
            let playhead_x = timeline_x(rect, studio.playhead_ms, duration);
            let playhead_hit = playhead_hit_rect(rect, playhead_x);
            let mut trim_hits = Vec::new();
            let mut reorder_preview: Option<ReorderPreview> = None;
            let mut commit: Option<TimelineGesture> = None;
            let mut previous_span_end = 0_u64;

            for span in &map.spans {
                let Some(segment) = snapshot.segments.get(span.segment_index) else {
                    continue;
                };
                // Explicit empty timeline time: draw it as a gap and offer a
                // one-click close, which is the deliberate ripple action.
                if span.timeline_start_ms > previous_span_end {
                    draw_timeline_gap(
                        &lane_painter,
                        rect,
                        duration,
                        previous_span_end,
                        span.timeline_start_ms,
                        clip_top,
                        clip_bottom,
                        studio.timeline_segment_selected(span.segment_index),
                    );
                    if let Some(project) = studio.project.as_mut()
                        && project.segments.get(span.segment_index).is_some_and(|segment| {
                            segment.gap_before_ms > 0
                        })
                    {
                        let gap_id =
                            egui::Id::new(("clip-studio-close-gap", span.segment_index));
                        let left = timeline_x(rect, previous_span_end, duration);
                        let right = timeline_x(rect, span.timeline_start_ms, duration)
                            .max(left + 2.0);
                        let gap_rect = egui::Rect::from_min_max(
                            egui::pos2(left + 1.0, clip_top),
                            egui::pos2((right - 1.0).max(left + 2.0), clip_bottom),
                        );
                        let response = ui
                            .interact(gap_rect, gap_id, Sense::click())
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text("Gap · click to close it (Alt-trim instead ripples)");
                        if response.clicked()
                            && !press_on_boundary
                            && !view_state.is_dragging()
                            && project.close_gap(span.segment_index).unwrap_or(false)
                        {
                            studio.select_timeline_segment(span.segment_index, false);
                            studio.save_editor_now();
                            studio.set_playhead(studio.playhead_ms);
                        }
                    }
                }
                previous_span_end = span.timeline_end_ms;
                // While a trim is in flight, draw the candidate so the timecode
                // and thumbnails show the pending range. Ripple positions come
                // from `preview_map`, so nothing snaps on release.
                let segment = view_state
                    .gesture
                    .as_ref()
                    .filter(|gesture| {
                        gesture.segment_index == span.segment_index
                            && matches!(
                                gesture.kind,
                                GestureKind::TrimStart | GestureKind::TrimEnd
                            )
                    })
                    .map_or(segment, |gesture| &gesture.candidate);
                let left = timeline_x(rect, span.timeline_start_ms, duration);
                let right = timeline_x(rect, span.timeline_end_ms, duration).max(left + 2.0);
                let span_rect = egui::Rect::from_min_max(
                    egui::pos2(left + 2.0, clip_top),
                    egui::pos2((right - 2.0).max(left + 3.0), clip_bottom),
                );
                draw_segment(&lane_painter, studio, span.segment_index, segment, span_rect);

                let segment_selected = studio.timeline_segment_selected(span.segment_index);
                let hits = trim_hit_rects(span_rect);
                if let Some(press) = pointer.press {
                    if !press_on_boundary && hits.start.contains(press) {
                        trim_hits.push(TrimPressHit {
                            segment_index: span.segment_index,
                            side: TrimSide::Start,
                            edge_x: span_rect.left(),
                        });
                    }
                    if !press_on_boundary && hits.end.contains(press) {
                        trim_hits.push(TrimPressHit {
                            segment_index: span.segment_index,
                            side: TrimSide::End,
                            edge_x: span_rect.right(),
                        });
                    }
                }

                let start_response = ui
                    .interact(
                        hits.start,
                        egui::Id::new(("clip-studio-trim-start", span.segment_index)),
                        Sense::click_and_drag(),
                    )
                    .on_hover_cursor(egui::CursorIcon::ResizeHorizontal)
                    .on_hover_text(format!(
                        "Trim in · source {} · Drag horizontally · Shortening leaves a gap · Alt ripples neighbours · Shift bypasses snap",
                        timecode(segment.start_ms)
                    ));
                start_response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        true,
                        format!(
                            "Trim in for clip {} at source {}",
                            span.segment_index + 1,
                            timecode(segment.start_ms)
                        ),
                    )
                });
                let end_response = ui
                    .interact(
                        hits.end,
                        egui::Id::new(("clip-studio-trim-end", span.segment_index)),
                        Sense::click_and_drag(),
                    )
                    .on_hover_cursor(egui::CursorIcon::ResizeHorizontal)
                    .on_hover_text(format!(
                        "Trim out · source {} · Drag horizontally · Shortening leaves a gap · Alt ripples neighbours · Shift bypasses snap",
                        timecode(segment.end_ms)
                    ));
                end_response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        true,
                        format!(
                            "Trim out for clip {} at source {}",
                            span.segment_index + 1,
                            timecode(segment.end_ms)
                        ),
                    )
                });
                draw_trim_handles(
                    &lane_painter,
                    segment_selected,
                    span_rect,
                    &start_response,
                    &end_response,
                );
                if start_response.has_focus() {
                    draw_timeline_focus(&lane_painter, start_response.rect.expand(1.5), 3.0);
                }
                if end_response.has_focus() {
                    draw_timeline_focus(&lane_painter, end_response.rect.expand(1.5), 3.0);
                }

                if hits.body.width() > 1.0 {
                    let speed_hint = speed_badge(segment.speed)
                        .map(|label| format!(" · {label} speed"))
                        .unwrap_or_default();
                    let body_response = ui
                        .interact(
                            hits.body,
                            egui::Id::new(("clip-studio-segment-body", span.segment_index)),
                            Sense::click_and_drag(),
                        )
                        .on_hover_cursor(egui::CursorIcon::Grab)
                        .on_hover_text(format!(
                            "Clip {} · {}–{}{} · Click to select · Drag to move · Ctrl-click to extend · Right-click for clip actions",
                            span.segment_index + 1,
                            timecode(span.timeline_start_ms),
                            timecode(span.timeline_end_ms),
                            speed_hint
                        ));
                    body_response.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::Button,
                            true,
                            segment_selected,
                            format!(
                                "Clip {} from {} to {}",
                                span.segment_index + 1,
                                timecode(span.timeline_start_ms),
                                timecode(span.timeline_end_ms)
                            ),
                        )
                    });
                    if body_response.clicked() {
                        super::clear_effect_selection(studio, ui.ctx());
                        let extend = ui.input(|input| input.modifiers.command);
                        studio.select_timeline_item(
                            TimelineItem::Video {
                                segment: span.segment_index,
                            },
                            extend,
                        );
                    }
                    if body_response.drag_started()
                        && !press_on_boundary
                        && !view_state.is_dragging()
                    {
                        super::clear_effect_selection(studio, ui.ctx());
                        studio.select_timeline_item(
                            TimelineItem::Video {
                                segment: span.segment_index,
                            },
                            false,
                        );
                        let anchor_x = ui
                            .input(|input| input.pointer.press_origin())
                            .map_or(body_response.rect.center().x, |position| position.x);
                        view_state.gesture = Some(new_move_gesture(
                            span.segment_index,
                            anchor_x,
                            rect.width(),
                            duration,
                            segment,
                            studio.playhead_ms,
                        ));
                    }
                    if body_response.secondary_clicked() {
                        super::clear_effect_selection(studio, ui.ctx());
                        let item = TimelineItem::Video {
                            segment: span.segment_index,
                        };
                        if !studio.timeline_item_selected(item) {
                            studio.select_timeline_item(item, false);
                        }
                    }
                    body_response.context_menu(|ui| {
                        timeline_context_menu(
                            ui,
                            studio,
                            TimelineItem::Video {
                                segment: span.segment_index,
                            },
                        );
                    });
                    if body_response.has_focus() {
                        draw_timeline_focus(&lane_painter, hits.body.expand(1.5), 3.0);
                    } else if body_response.hovered() {
                        lane_painter.rect_stroke(
                            hits.body,
                            3.0,
                            Stroke::new(1.0_f32, theme::tint(theme::ACCENT, 70)),
                            egui::StrokeKind::Inside,
                        );
                    }
                }
            }

            let active_gain = view_state
                .gain
                .as_ref()
                .map(|gesture| (gesture.segment_index, gesture.track_id, gesture.candidate_gain));
            let audio_views = draw_audio_lanes(
                &lane_painter,
                lane_rect,
                canvas,
                &layout,
                &snapshot,
                map,
                studio,
                active_gain,
                duration,
            );
            // Independent audio lanes sit below the embedded audio group.
            super::timeline_audio_clips::draw(
                ui,
                &lane_painter,
                lane_rect,
                canvas.right(),
                lane_viewport,
                &layout.external_rows,
                duration,
                snapshot.duration_ms,
                studio,
            );
            for view in &audio_views {
                let Some(segment) = snapshot.segments.get(view.segment_index) else {
                    continue;
                };
                let Some(track) = segment.audio_tracks.get(view.track_index) else {
                    continue;
                };
                let Some(span) = map
                    .spans
                    .iter()
                    .find(|span| span.segment_index == view.segment_index)
                else {
                    continue;
                };
                let track_name = track_display_name(track);
                let selected = studio.timeline_item_selected(TimelineItem::EmbeddedAudio {
                    segment: view.segment_index,
                    track_id: view.track_id,
                });
                let lane_response = ui
                    .interact(
                        view.lane,
                        egui::Id::new((
                            "clip-studio-audio-lane",
                            view.segment_index,
                            view.track_id,
                        )),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!(
                        "Clip {} audio · {} · {}–{} · Gain {} · Use the M button to mute and the S button to solo · Right-click for track actions",
                        view.segment_index + 1,
                        track_name,
                        timecode(span.timeline_start_ms),
                        timecode(span.timeline_end_ms),
                        gain_label(track.gain)
                    ));
                lane_response.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::Button,
                        true,
                        selected,
                        format!(
                            "{} audio lane for clip {}, {} to {}",
                            track_name,
                            view.segment_index + 1,
                            timecode(span.timeline_start_ms),
                            timecode(span.timeline_end_ms)
                        ),
                    )
                });
                let item = TimelineItem::EmbeddedAudio {
                    segment: view.segment_index,
                    track_id: view.track_id,
                };
                if lane_response.clicked() && !view_state.is_dragging() {
                    super::clear_effect_selection(studio, ui.ctx());
                    let extend = ui.input(|input| input.modifiers.command);
                    studio.select_timeline_item(item, extend);
                    super::select_editor_tool(ui, EditorTool::Audio);
                }
                if lane_response.secondary_clicked() {
                    super::clear_effect_selection(studio, ui.ctx());
                    if !studio.timeline_item_selected(item) {
                        studio.select_timeline_item(item, false);
                    }
                }
                lane_response.context_menu(|ui| {
                    timeline_context_menu(ui, studio, item);
                });
                if lane_response.has_focus() {
                    draw_timeline_focus(&painter, view.lane.expand(1.5), 3.0);
                }

                let gain_response = ui
                    .interact(
                        view.gain_line,
                        egui::Id::new((
                            "clip-studio-audio-gain",
                            view.segment_index,
                            view.track_id,
                        )),
                        Sense::click_and_drag(),
                    )
                    .on_hover_cursor(egui::CursorIcon::ResizeVertical)
                    .on_hover_text(format!(
                        "Clip {} · {} gain {} · drag vertically to adjust",
                        view.segment_index + 1,
                        track_name,
                        gain_label(track.gain)
                    ));
                gain_response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Slider,
                        true,
                        format!("{} gain {}", track_name, gain_label(track.gain)),
                    )
                });
                if gain_response.has_focus() {
                    draw_timeline_focus(&lane_painter, view.gain_line.expand(2.0), 2.0);
                }
                gain_response.context_menu(|ui| {
                    timeline_context_menu(ui, studio, item);
                });
                if gain_response.secondary_clicked() {
                    super::clear_effect_selection(studio, ui.ctx());
                    if !studio.timeline_item_selected(item) {
                        studio.select_timeline_item(item, false);
                    }
                }

                if view.mute.is_positive() {
                    let mute_response = ui
                        .interact(
                            view.mute,
                            egui::Id::new((
                                "clip-studio-audio-mute",
                                view.segment_index,
                                view.track_id,
                            )),
                            Sense::click(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(if track.muted {
                            format!("Unmute {track_name} in this clip")
                        } else {
                            format!("Mute {track_name} in this clip")
                        });
                    mute_response.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::Checkbox,
                            true,
                            track.muted,
                            format!("Mute {track_name}"),
                        )
                    });
                    if mute_response.clicked() {
                        super::clear_effect_selection(studio, ui.ctx());
                        studio.select_timeline_item(item, false);
                        set_track_muted(studio, view.segment_index, view.track_id, !track.muted);
                    }
                    if mute_response.has_focus() {
                        draw_timeline_focus(&lane_painter, view.mute.expand(1.5), 3.0);
                    }
                }
                if view.solo.is_positive() {
                    let solo = studio.preview_solo == Some((view.segment_index, view.track_id));
                    let solo_response = ui
                        .interact(
                            view.solo,
                            egui::Id::new((
                                "clip-studio-audio-solo",
                                view.segment_index,
                                view.track_id,
                            )),
                            Sense::click(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(if solo {
                            format!("Clear solo for {track_name}")
                        } else {
                            format!("Solo {track_name} for audition")
                        });
                    solo_response.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::Checkbox,
                            true,
                            solo,
                            format!("Solo {track_name}"),
                        )
                    });
                    if solo_response.clicked() {
                        super::clear_effect_selection(studio, ui.ctx());
                        studio.select_timeline_item(item, false);
                        toggle_track_solo(studio, view.segment_index, view.track_id);
                    }
                    if solo_response.has_focus() {
                        draw_timeline_focus(&lane_painter, view.solo.expand(1.5), 3.0);
                    }
                }
            }

            let ruler_rect = egui::Rect::from_min_max(
                egui::pos2(rect.left(), rect.top()),
                egui::pos2(rect.right(), rect.top() + RULER_HEIGHT),
            );
            let ruler_response = ui
                .interact(
                    ruler_rect,
                    egui::Id::new("clip-studio-timeline-ruler"),
                    Sense::click_and_drag(),
                )
                .on_hover_cursor(egui::CursorIcon::ResizeHorizontal)
                .on_hover_text(
                    "Ruler · Click or drag to seek · Drag the playhead to scrub · Ctrl+wheel to zoom · Shift bypasses snap",
                );
            ruler_response.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::Slider,
                    true,
                    "Timeline ruler and playhead",
                )
            });
            if ruler_response.has_focus() {
                timeline_painter.rect_stroke(
                    ruler_rect.shrink(1.0),
                    2.0,
                    Stroke::new(1.5_f32, theme::FOCUS),
                    egui::StrokeKind::Inside,
                );
            }
            let stem_response = ui
                .interact(
                    playhead_hit,
                    egui::Id::new("clip-studio-timeline-playhead"),
                    Sense::click_and_drag(),
                )
                .on_hover_cursor(egui::CursorIcon::ResizeHorizontal)
                .on_hover_text(format!(
                    "Playhead {} · drag to scrub",
                    timecode(studio.playhead_ms)
                ));
            stem_response.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::Slider,
                    true,
                    format!("Playhead {}", timecode(studio.playhead_ms)),
                )
            });
            if stem_response.has_focus() {
                draw_timeline_focus(&painter, playhead_hit.expand(1.0), 4.0);
            }

            if header_width == 0.0
                && let Some(toggle_rect) = audio_toggle_rect(&layout, lane_viewport)
            {
                let toggle_response = ui
                    .interact(
                        toggle_rect,
                        egui::Id::new("clip-studio-audio-disclosure"),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(if layout.audio_expanded {
                        "Hide linked audio lanes"
                    } else {
                        "Show linked audio lanes"
                    });
                toggle_response.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::Button,
                        true,
                        layout.audio_expanded,
                        "Audio lanes",
                    )
                });
                draw_audio_toggle(&lane_painter, toggle_rect, &toggle_response, &layout);
                if toggle_response.clicked() {
                    let expand = !layout.audio_expanded;
                    view_state.audio_expanded = Some(expand);
                    ui.data_mut(|data| {
                        data.insert_persisted(egui::Id::new(AUDIO_EXPANDED_ID), expand);
                    });
                    if expand {
                        view_state.audio_row_offset = 0;
                        view_state.audio_waveform_signature = None;
                    }
                    ui.ctx().request_repaint();
                }
            }
            if layout.audio_expanded && layout.audio_total_rows > layout.audio_visible_rows
                && let Some((previous_rect, next_rect)) = audio_pager_rects(&layout, lane_viewport)
            {
                let can_previous = layout.audio_start_row > 0;
                let can_next = layout.audio_start_row + layout.audio_visible_rows
                    < layout.audio_total_rows;
                let previous = ui
                    .interact(
                        previous_rect,
                        egui::Id::new("clip-studio-audio-page-previous"),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Show previous audio track");
                previous.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        can_previous,
                        "Previous audio track",
                    )
                });
                draw_pager_button(&lane_painter, previous_rect, &previous, true, can_previous);
                if can_previous && previous.clicked() {
                    view_state.audio_row_offset = layout.audio_start_row.saturating_sub(1);
                    ui.ctx().request_repaint();
                }
                let next = ui
                    .interact(
                        next_rect,
                        egui::Id::new("clip-studio-audio-page-next"),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Show next audio track");
                next.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        can_next,
                        "Next audio track",
                    )
                });
                draw_pager_button(&lane_painter, next_rect, &next, false, can_next);
                if can_next && next.clicked() {
                    view_state.audio_row_offset = (layout.audio_start_row + 1)
                        .min(layout.audio_total_rows - layout.audio_visible_rows);
                    ui.ctx().request_repaint();
                }
            }

            if maximum_lane_scroll > 0.5 {
                let track = egui::Rect::from_min_max(
                    egui::pos2(viewport.right() - 7.0, lane_viewport.top() + 4.0),
                    egui::pos2(viewport.right() - 3.0, viewport.bottom() - 16.0),
                );
                let thumb_height = (track.height() * lane_viewport.height()
                    / layout.content_height.max(1.0))
                    .clamp(18.0, track.height());
                let thumb_top = track.top()
                    + (track.height() - thumb_height)
                        * (lane_scroll / maximum_lane_scroll).clamp(0.0, 1.0);
                let thumb = egui::Rect::from_min_size(
                    egui::pos2(track.left() - 1.0, thumb_top),
                    Vec2::new(track.width() + 2.0, thumb_height),
                );
                let response = ui
                    .interact(track, egui::Id::new("clip-studio-lane-scroll"), Sense::click_and_drag())
                    .on_hover_cursor(egui::CursorIcon::ResizeVertical)
                    .on_hover_text("Scroll timeline lanes");
                if (response.clicked() || response.dragged())
                    && let Some(position) = ui.input(|input| input.pointer.latest_pos())
                {
                    let fraction =
                        ((position.y - track.top()) / track.height().max(1.0)).clamp(0.0, 1.0);
                    view_state.lane_scroll = fraction * maximum_lane_scroll;
                    ui.ctx().request_repaint();
                }
                painter.rect_filled(track, 2.0, Color32::from_black_alpha(120));
                painter.rect_filled(
                    thumb,
                    2.0,
                    if response.hovered() || response.dragged() {
                        theme::ACCENT
                    } else {
                        theme::LINE_STRONG
                    },
                );
            }

            if let Some(press) = pointer.press
                && !view_state.is_dragging()
                && !press_on_boundary
            {
                let snap = scrub_snap(studio, ui);
                if ruler_rect.contains(press) {
                    view_state.scrub = Some(ScrubGesture { grab_offset_x: 0.0 });
                    apply_scrub(
                        studio,
                        &rect,
                        duration,
                        map,
                        &snapshot.segments,
                        press.x,
                        0.0,
                        true,
                        snap,
                        &mut view_state.last_scrub,
                    );
                } else if let Some(hit) = nearest_trim_hit(&trim_hits, press.x) {
                    super::clear_effect_selection(studio, ui.ctx());
                    studio.select_timeline_segment(hit.segment_index, false);
                    start_trim_gesture(
                        studio,
                        &snapshot,
                        &rect,
                        duration,
                        hit,
                        press.x,
                        &mut view_state,
                    );
                } else if playhead_hit.contains(press) {
                    view_state.scrub = Some(ScrubGesture {
                        grab_offset_x: press.x - playhead_x,
                    });
                    apply_scrub(
                        studio,
                        &rect,
                        duration,
                        map,
                        &snapshot.segments,
                        press.x,
                        press.x - playhead_x,
                        true,
                        snap,
                        &mut view_state.last_scrub,
                    );
                } else if let Some(view) = nearest_gain_hit(&audio_views, press) {
                    super::clear_effect_selection(studio, ui.ctx());
                    studio.select_timeline_item(
                        TimelineItem::EmbeddedAudio {
                            segment: view.segment_index,
                            track_id: view.track_id,
                        },
                        false,
                    );
                    let gain = snapshot
                        .segments
                        .get(view.segment_index)
                        .and_then(|segment| segment.audio_tracks.get(view.track_index))
                        .map(|track| track.gain);
                    if let Some(gain) = gain {
                        view_state.gain = Some(GainGesture {
                            segment_index: view.segment_index,
                            track_id: view.track_id,
                            anchor_y: press.y,
                            anchor_gain: gain,
                            lane: view.lane,
                            original_gain: gain,
                            candidate_gain: gain,
                        });
                    }
                }
            }

            if view_state.trim_drag_scroll.is_none()
                && let Some(gesture) = view_state.gesture.as_ref()
                && matches!(
                    gesture.kind,
                    GestureKind::TrimStart | GestureKind::TrimEnd
                )
            {
                // Follow the scroll the view is already at; auto-pan adds to it
                // on later frames and the scale never changes.
                view_state.trim_drag_scroll = Some(TrimDragScroll {
                    grab_scroll: current_scroll,
                    scroll: current_scroll,
                    edge_hold_points: 0.0,
                    edge_hold_frames: 0,
                });
            }

            if primary_down {
                let snap = scrub_snap(studio, ui);
                if view_state.scrub.is_some()
                    && let Some(position) = pointer.latest
                {
                    apply_scrub(
                        studio,
                        &rect,
                        duration,
                        map,
                        &snapshot.segments,
                        position.x,
                        view_state
                            .scrub
                            .map_or(0.0, |scrub| scrub.grab_offset_x),
                        false,
                        snap,
                        &mut view_state.last_scrub,
                    );
                }
                if let Some(gesture) = view_state.gesture.as_mut() {
                    match gesture.kind {
                        GestureKind::TrimStart | GestureKind::TrimEnd => {
                            if let Some(position) = pointer.latest {
                                let trim_start = gesture.kind == GestureKind::TrimStart;
                                let (scroll, grab_scroll, edge_points, edge_frames) =
                                    view_state.trim_drag_scroll.map_or(
                                        (current_scroll, current_scroll, 0.0, 0),
                                        |drag| {
                                            (
                                                drag.scroll,
                                                drag.grab_scroll,
                                                drag.edge_hold_points,
                                                drag.edge_hold_frames,
                                            )
                                        },
                                    );
                                let maximum_scroll = (scroll_width - viewport.width()).max(0.0);
                                let can_scroll = if trim_start {
                                    scroll > 0.5
                                } else {
                                    scroll < maximum_scroll - 0.5
                                };
                                let room_ms = trim_room_to_bound(
                                    studio,
                                    gesture.segment_index,
                                    trim_start,
                                    &gesture.original,
                                );
                                let frame = trim_frame_delta(
                                    position.x,
                                    gesture.anchor_x,
                                    scroll,
                                    grab_scroll,
                                    viewport.left(),
                                    viewport.right(),
                                    trim_start,
                                    can_scroll,
                                    primary_down,
                                    edge_points,
                                    edge_frames,
                                    room_ms,
                                    gesture.source_ms_per_point,
                                );
                                if let Some(drag) = view_state.trim_drag_scroll.as_mut() {
                                    drag.edge_hold_points = frame.edge_hold_points;
                                    drag.edge_hold_frames = frame.frames_in_margin;
                                }
                                let source_ms = update_trim_candidate(
                                    ui,
                                    studio,
                                    gesture,
                                    frame.delta_ms,
                                    trim_start,
                                );
                                preview_trim_edge(
                                    studio,
                                    gesture.segment_index,
                                    source_ms,
                                    &mut view_state.last_trim_preview,
                                );
                            }
                        }
                        GestureKind::Reorder => {
                            if let Some(position) = pointer.latest
                                && let Some(source_span) = snapshot
                                    .map
                                    .spans
                                    .iter()
                                    .find(|span| span.segment_index == gesture.segment_index)
                            {
                                gesture.moved |= (position.x - gesture.anchor_x).abs() >= 4.0;
                                // Target the original layout, not the moved
                                // preview, so a gap slide cannot feed back into
                                // its own reorder decision.
                                gesture.reorder_target = reorder_target(
                                    rect,
                                    duration,
                                    &snapshot.map,
                                    source_span,
                                    position.x,
                                );
                                gesture.move_shift_ms = move_shift_for_pointer(
                                    &snapshot.segments,
                                    gesture.segment_index,
                                    source_span,
                                    position.x - gesture.anchor_x,
                                    gesture.geometry.pixels_per_ms,
                                    studio.playhead_ms,
                                    &snapshot.map,
                                    snap,
                                    gesture.reorder_target == gesture.segment_index,
                                );
                                if gesture.reorder_target != gesture.segment_index {
                                    reorder_preview = Some(ReorderPreview {
                                        source: gesture.segment_index,
                                        target: gesture.reorder_target,
                                        pointer: position,
                                    });
                                }
                            }
                        }
                    }
                }
                if let Some(gesture) = view_state.gain.as_mut()
                    && let Some(position) = pointer.latest
                    && update_gain_candidate(gesture, position.y)
                {
                    apply_gain_live(studio, gesture);
                }
            }

            draw_playhead(
                &timeline_painter,
                rect,
                duration,
                studio.playhead_ms,
                view_state.scrub.is_some() || stem_response.hovered(),
            );
            if let Some(gesture) = &view_state.gain {
                draw_gain_readout(&lane_painter, gesture);
            }
            if let Some(preview) = reorder_preview {
                draw_reorder_preview(
                    &lane_painter,
                    rect,
                    (clip_top, clip_bottom),
                    duration,
                    map,
                    preview,
                );
            }

            let final_pointer = pointer
                .release
                .or_else(|| (!primary_down).then_some(pointer.latest).flatten());
            let mut final_scrub_applied = false;
            if final_pointer.is_some() || !primary_down {
                let snap = scrub_snap(studio, ui);
                if let Some(scrub) = view_state.scrub.take()
                    && let Some(position) = final_pointer
                {
                    apply_scrub(
                        studio,
                        &rect,
                        duration,
                        map,
                        &snapshot.segments,
                        position.x,
                        scrub.grab_offset_x,
                        true,
                        snap,
                        &mut view_state.last_scrub,
                    );
                    final_scrub_applied = true;
                }
                if let Some(mut gesture) = view_state.gesture.take() {
                    match gesture.kind {
                        GestureKind::TrimStart | GestureKind::TrimEnd => {
                            if let Some(position) = final_pointer {
                                let trim_start = gesture.kind == GestureKind::TrimStart;
                                let (scroll, grab_scroll, edge_points) =
                                    view_state.trim_drag_scroll.map_or(
                                        (current_scroll, current_scroll, 0.0),
                                        |drag| (drag.scroll, drag.grab_scroll, drag.edge_hold_points),
                                    );
                                let maximum_scroll = (scroll_width - viewport.width()).max(0.0);
                                let can_scroll = if trim_start {
                                    scroll > 0.5
                                } else {
                                    scroll < maximum_scroll - 0.5
                                };
                                let room_ms = trim_room_to_bound(
                                    studio,
                                    gesture.segment_index,
                                    trim_start,
                                    &gesture.original,
                                );
                                // Do not accumulate another frame on release; fold
                                // in the offset the held frames already earned.
                                let frame = trim_frame_delta(
                                    position.x,
                                    gesture.anchor_x,
                                    scroll,
                                    grab_scroll,
                                    viewport.left(),
                                    viewport.right(),
                                    trim_start,
                                    can_scroll,
                                    false,
                                    edge_points,
                                    0,
                                    room_ms,
                                    gesture.source_ms_per_point,
                                );
                                let source_ms = update_trim_candidate(
                                    ui,
                                    studio,
                                    &mut gesture,
                                    frame.delta_ms,
                                    trim_start,
                                );
                                gesture.ripple = ui.input(|input| input.modifiers.alt);
                                studio.preview_source_edge(gesture.segment_index, source_ms);
                            }
                            if let Some(drag) = view_state.trim_drag_scroll.take() {
                                // Keep the auto-panned offset and the scale
                                // unchanged when the drag ends.
                                ui.data_mut(|data| {
                                    data.insert_temp(
                                        egui::Id::new(TIMELINE_PENDING_SCROLL_ID),
                                        drag.scroll.max(0.0),
                                    );
                                });
                            }
                            if gesture.candidate != gesture.original {
                                commit = Some(gesture);
                            } else {
                                studio.set_playhead(gesture.original_playhead_ms);
                                view_state.last_trim_preview = None;
                            }
                        }
                        GestureKind::Reorder => {
                            if let Some(position) = final_pointer
                                && let Some(source_span) = snapshot
                                    .map
                                    .spans
                                    .iter()
                                    .find(|span| span.segment_index == gesture.segment_index)
                            {
                                gesture.moved |= (position.x - gesture.anchor_x).abs() >= 4.0;
                                gesture.reorder_target = reorder_target(
                                    rect,
                                    duration,
                                    &snapshot.map,
                                    source_span,
                                    position.x,
                                );
                                gesture.move_shift_ms = move_shift_for_pointer(
                                    &snapshot.segments,
                                    gesture.segment_index,
                                    source_span,
                                    position.x - gesture.anchor_x,
                                    gesture.geometry.pixels_per_ms,
                                    studio.playhead_ms,
                                    &snapshot.map,
                                    snap,
                                    gesture.reorder_target == gesture.segment_index,
                                );
                            }
                            if gesture.moved
                                && (gesture.reorder_target != gesture.segment_index
                                    || gesture.move_shift_ms != 0)
                            {
                                commit = Some(gesture);
                            }
                        }
                    }
                }
                if let Some(mut gesture) = view_state.gain.take() {
                    if let Some(position) = final_pointer
                        && update_gain_candidate(&mut gesture, position.y)
                    {
                        apply_gain_live(studio, &gesture);
                    }
                    finish_gain_gesture(studio, gesture);
                }
            }

            if let Some(gesture) = commit {
                commit_gesture(studio, gesture);
            }
            if final_scrub_applied {
                ui.ctx().request_repaint();
            }

            // Row resize strips span the whole timeline width and register
            // after the clip interactions, so a boundary press resizes instead
            // of selecting, trimming or moving a clip.
            let boundary_clip = egui::Rect::from_min_max(
                egui::pos2(rect.left(), rect.top() + RULER_HEIGHT),
                rect.right_bottom(),
            )
            .intersect(painter.clip_rect());
            paint_row_boundaries(
                ui,
                rect,
                boundary_clip,
                &row_boundary_spans,
                "clip-studio-track-height-timeline",
                (clip_bottom - clip_top).max(1.0),
                &mut view_state,
                studio,
            );

            if view_state.scrub.is_some()
                || view_state
                    .gesture
                    .as_ref()
                    .is_some_and(|gesture| {
                        matches!(gesture.kind, GestureKind::TrimStart | GestureKind::TrimEnd)
                    })
            {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            } else if view_state
                .gesture
                .as_ref()
                .is_some_and(|gesture| gesture.kind == GestureKind::Reorder)
            {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            } else if view_state.gain.is_some() || view_state.height_drag.is_some() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
            }
            if view_state.is_dragging() {
                ui.ctx().request_repaint_after(SCRUB_INTERVAL);
            }
            if empty_response.clicked() && !view_state.is_dragging() {
                super::clear_effect_selection(studio, ui.ctx());
                studio.clear_timeline_selection();
            }

        });

    if header_width > 0.0
        && let Some(mut snapshot) = header_snapshot.take()
    {
        snapshot.audio_active = studio.selected_segment;
        let mut header_ui = ui.new_child(egui::UiBuilder::new().max_rect(header_rect));
        paint_track_headers(
            &mut header_ui,
            header_rect,
            &snapshot,
            &mut view_state,
            studio,
        );
    }

    // Apply the boundary drag once, after both the lane and header strips have
    // had a chance to start it this frame.
    update_height_drag(ui, &mut view_state, studio);

    ui.data_mut(|data| data.insert_temp(state_id, view_state));
}

fn audio_track_row_count(segments: &[Segment]) -> usize {
    segments
        .iter()
        .map(|segment| segment.audio_tracks.len())
        .max()
        .unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
fn timeline_layout(
    rect: egui::Rect,
    requested_expanded: bool,
    total_audio_rows: usize,
    _row_offset: usize,
    vertical_scroll: f32,
    compact_tracks: bool,
    heights: &TrackHeights,
    external_lane_ids: &[u32],
) -> TimelineLayout {
    let clip_top_offset = clip_top_offset_for(compact_tracks, heights);
    let external_heights: Vec<f32> = (0..external_lane_ids.len())
        .map(|index| external_row_height_for(compact_tracks, heights, index))
        .collect();
    let external_slot = if external_heights.is_empty() {
        0.0
    } else {
        EXTERNAL_TOP_GAP + external_heights.iter().copied().sum::<f32>()
    };
    let footer_height = if compact_tracks {
        20.0
    } else {
        AUDIO_FOOTER_HEIGHT
    };
    let video_min = video_min_height(compact_tracks);
    let explicit_video = heights
        .video
        .filter(|height| height.is_finite())
        .map(|height| height.clamp(video_min, VIDEO_MAX_HEIGHT));
    let content_top = rect.top() - vertical_scroll;
    let clip_top = content_top + clip_top_offset;

    if !requested_expanded || total_audio_rows == 0 {
        let footer_draw = footer_height.max(28.0);
        let footer_slot = if total_audio_rows > 0 {
            4.0 + footer_draw
        } else {
            0.0
        };
        // Default video height is "whatever is left", capped so thumbnails do
        // not stretch on tall panels; a user-set height is honoured directly.
        let clip_max = if compact_tracks {
            COMPACT_CLIP_MAX_HEIGHT
        } else {
            CLIP_MAX_HEIGHT
        };
        let fill_video = (rect.height() - clip_top_offset - footer_slot).max(video_min);
        let video_height = explicit_video.unwrap_or(fill_video.min(clip_max).max(video_min));
        // External lanes are the last rows in this branch, so reserve a little
        // content below them for the final row's resize strip.
        let last_row_padding = if external_heights.is_empty() {
            0.0
        } else {
            ROW_BOUNDARY_BOTTOM_PADDING
        };
        let content_height = rect
            .height()
            .max(clip_top_offset + video_height + footer_slot + external_slot + last_row_padding);
        let clip_bottom = clip_top + video_height;
        let footer = (total_audio_rows > 0).then(|| {
            egui::Rect::from_min_max(
                egui::pos2(rect.left(), clip_bottom + 4.0),
                egui::pos2(rect.right(), clip_bottom + 4.0 + footer_draw),
            )
        });
        let mut external_rows = Vec::with_capacity(external_heights.len());
        let mut top = clip_bottom + footer_slot + EXTERNAL_TOP_GAP;
        for (id, height) in external_lane_ids.iter().zip(&external_heights) {
            external_rows.push((
                *id,
                egui::Rect::from_min_max(
                    egui::pos2(rect.left(), top),
                    egui::pos2(rect.right(), top + height),
                ),
            ));
            top += height;
        }
        return TimelineLayout {
            clip_top,
            clip_bottom,
            audio_expanded: false,
            audio_rows: Vec::new(),
            audio_header: None,
            audio_footer: footer,
            audio_total_rows: total_audio_rows,
            audio_start_row: 0,
            audio_visible_rows: 0,
            external_rows,
            content_height,
        };
    }

    let header_height = if compact_tracks {
        18.0
    } else {
        AUDIO_HEADER_HEIGHT
    };
    let row_heights: Vec<f32> = (0..total_audio_rows)
        .map(|index| audio_row_height_for(compact_tracks, heights, index))
        .collect();
    let audio_height: f32 = header_height + row_heights.iter().copied().sum::<f32>();
    let audio_slot = 6.0 + audio_height + AUDIO_BOTTOM_PADDING;
    // The stack is top-anchored: the audio group sits directly under the video
    // track so resizing any row moves the rows below instead of growing upward.
    // The default (no explicit video height) fills the space above the audio so
    // the group still appears at the bottom of a comfortable panel.
    let fill_video = (rect.height() - clip_top_offset - audio_slot).max(video_min);
    let video_height = explicit_video.unwrap_or(fill_video);
    let content_height = rect
        .height()
        .max(clip_top_offset + video_height + audio_slot + external_slot);
    let clip_bottom = clip_top + video_height;
    let audio_top = clip_bottom + 6.0;
    let header = egui::Rect::from_min_max(
        egui::pos2(rect.left(), audio_top),
        egui::pos2(rect.right(), audio_top + header_height),
    );
    let mut rows = Vec::with_capacity(total_audio_rows);
    let mut top = header.bottom();
    for height in &row_heights {
        rows.push(egui::Rect::from_min_max(
            egui::pos2(rect.left(), top),
            egui::pos2(rect.right(), top + height),
        ));
        top += height;
    }
    let mut external_rows = Vec::with_capacity(external_heights.len());
    let mut external_top = top + EXTERNAL_TOP_GAP;
    for (id, height) in external_lane_ids.iter().zip(&external_heights) {
        external_rows.push((
            *id,
            egui::Rect::from_min_max(
                egui::pos2(rect.left(), external_top),
                egui::pos2(rect.right(), external_top + height),
            ),
        ));
        external_top += height;
    }
    TimelineLayout {
        clip_top,
        clip_bottom,
        audio_expanded: true,
        audio_rows: rows,
        audio_header: Some(header),
        audio_footer: None,
        audio_total_rows: total_audio_rows,
        audio_start_row: 0,
        audio_visible_rows: total_audio_rows,
        external_rows,
        content_height,
    }
}

fn audio_waveform_signature(segments: &[Segment]) -> u64 {
    let mut hasher = DefaultHasher::new();
    for segment in segments {
        segment.path.hash(&mut hasher);
        segment.start_ms.hash(&mut hasher);
        segment.end_ms.hash(&mut hasher);
        segment.source_duration_ms.hash(&mut hasher);
        segment.audio_tracks.len().hash(&mut hasher);
        for track in &segment.audio_tracks {
            track.track_id.hash(&mut hasher);
            track.companion_unavailable.hash(&mut hasher);
            // A replaced or re-associated microphone file keeps the track id;
            // its identity must still invalidate the cached stem waveforms.
            if let Some(companion) = &track.companion {
                companion.path.hash(&mut hasher);
                companion.file_size.hash(&mut hasher);
                companion.modified_ns.hash(&mut hasher);
                companion.offset_ms.hash(&mut hasher);
            }
        }
    }
    hasher.finish()
}

fn audio_toggle_rect(layout: &TimelineLayout, clip: egui::Rect) -> Option<egui::Rect> {
    if layout.audio_total_rows == 0 {
        return None;
    }
    if layout.audio_expanded {
        layout.audio_header.map(|header| {
            let header = clamp_row_visible(header, clip);
            egui::Rect::from_min_size(
                header.left_top() + Vec2::new(4.0, 1.0),
                Vec2::new(86.0, (header.height() - 2.0).max(12.0)),
            )
        })
    } else {
        layout.audio_footer.map(|footer| {
            let footer = clamp_row_visible(footer, clip);
            let height = (footer.height() - 2.0).clamp(16.0, 20.0);
            egui::Rect::from_min_size(
                egui::pos2(footer.left() + 4.0, footer.center().y - height / 2.0),
                Vec2::new(96.0, height),
            )
        })
    }
}

fn audio_pager_rects(
    layout: &TimelineLayout,
    clip: egui::Rect,
) -> Option<(egui::Rect, egui::Rect)> {
    let header = clamp_row_visible(layout.audio_header?, clip);
    let size = 13.0;
    let next = egui::Rect::from_min_size(
        egui::pos2(header.right() - 4.0 - size, header.center().y - size / 2.0),
        Vec2::splat(size),
    );
    let previous = egui::Rect::from_min_size(
        egui::pos2(next.left() - 3.0 - size, next.top()),
        Vec2::splat(size),
    );
    Some((previous, next))
}

fn draw_audio_toggle(
    painter: &egui::Painter,
    rect: egui::Rect,
    response: &egui::Response,
    layout: &TimelineLayout,
) {
    if response.has_focus() {
        draw_timeline_focus(painter, rect, theme::R_SM as f32);
    }
    let color = if response.hovered() || response.has_focus() {
        theme::TEXT
    } else {
        theme::TEXT_MUTED
    };
    theme::paint_icon(
        painter,
        egui::pos2(rect.left() + 7.0, rect.center().y),
        if layout.audio_expanded {
            icons::CARET_DOWN
        } else {
            icons::CARET_RIGHT
        },
        13.0,
        color,
    );
    painter.text(
        egui::pos2(rect.left() + 18.0, rect.center().y),
        Align2::LEFT_CENTER,
        format!("Audio · {}", layout.audio_total_rows),
        theme::small(),
        color,
    );
}

fn draw_pager_button(
    painter: &egui::Painter,
    rect: egui::Rect,
    response: &egui::Response,
    up: bool,
    enabled: bool,
) {
    if enabled && response.has_focus() {
        draw_timeline_focus(painter, rect, theme::R_SM as f32);
    }
    theme::paint_icon(
        painter,
        rect.center(),
        if up {
            icons::CARET_UP
        } else {
            icons::CARET_DOWN
        },
        13.0,
        if enabled && response.hovered() {
            theme::TEXT
        } else if enabled {
            theme::TEXT_MUTED
        } else {
            theme::TEXT_FAINT
        },
    );
}

fn draw_timeline_focus(painter: &egui::Painter, rect: egui::Rect, radius: f32) {
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.5_f32, theme::FOCUS),
        egui::StrokeKind::Outside,
    );
}

fn draw_trim_handles(
    painter: &egui::Painter,
    segment_selected: bool,
    span_rect: egui::Rect,
    start_response: &egui::Response,
    end_response: &egui::Response,
) {
    let handle_width = 6.0_f32.min(span_rect.width() * 0.34).max(2.0);
    let handle_height = (span_rect.height() - 12.0).max(12.0);
    for (handle_x, response) in [
        (span_rect.left() + 3.0, start_response),
        (span_rect.right() - handle_width - 3.0, end_response),
    ] {
        let active =
            segment_selected || response.hovered() || response.dragged() || response.has_focus();
        if !active {
            continue;
        }
        let handle = egui::Rect::from_min_size(
            egui::pos2(handle_x, span_rect.top() + 6.0),
            Vec2::new(handle_width, handle_height),
        );
        painter.rect_filled(handle, handle_width / 2.0, theme::ACCENT);
        if response.has_focus() {
            draw_timeline_focus(painter, handle.expand(3.0), 4.0);
        }
    }
}

/// Horizontal extent of one clip span on the timeline.
///
/// This is the single span mapping shared by clip bodies, the expanded audio
/// lanes and the collapsed audio summary, so the two views always line up.
/// Returns `None` for an empty or degenerate span; empty timeline time between
/// spans is never part of any range, so it has no waveform.
fn span_x_range(
    timeline: egui::Rect,
    duration: u64,
    span: &noisetoggle_clip_studio::project::TimelineSpan,
) -> Option<(f32, f32)> {
    if duration == 0 || span.timeline_end_ms <= span.timeline_start_ms {
        return None;
    }
    let left = timeline_x(timeline, span.timeline_start_ms, duration);
    let right = timeline_x(timeline, span.timeline_end_ms, duration);
    (right > left).then_some((left, right))
}

const MIX_PEAK_COLUMNS: usize = 256;

/// Adds one active stem's peaks to a summed mix, resampling both to
/// [`MIX_PEAK_COLUMNS`] columns. `gain` is the stem's linear gain.
fn add_stem_peaks(
    mix: &mut Option<Vec<noisetoggle_clip_studio::cache::Peak>>,
    peaks: &[noisetoggle_clip_studio::cache::Peak],
    gain: f64,
) {
    use noisetoggle_clip_studio::cache::Peak;
    if peaks.is_empty() {
        return;
    }
    let gain = gain.clamp(0.0, 4.0);
    let column_peak = |column: usize| {
        let start = peaks.len() * column / MIX_PEAK_COLUMNS;
        let end = (peaks.len() * (column + 1) / MIX_PEAK_COLUMNS)
            .max(start + 1)
            .min(peaks.len());
        let mut min = 0_i32;
        let mut max = 0_i32;
        for peak in &peaks[start..end] {
            min = min.min(peak.min as i32);
            max = max.max(peak.max as i32);
        }
        ((min as f64 * gain) as i32, (max as f64 * gain) as i32)
    };
    match mix {
        Some(mix) => {
            for (column, peak) in mix.iter_mut().enumerate() {
                let (min, max) = column_peak(column);
                peak.min = (peak.min as i32 + min).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                peak.max = (peak.max as i32 + max).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            }
        }
        None => {
            *mix = Some(
                (0..MIX_PEAK_COLUMNS)
                    .map(|column| {
                        let (min, max) = column_peak(column);
                        Peak {
                            min: min.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                            max: max.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
                        }
                    })
                    .collect(),
            );
        }
    }
}

/// Peaks for the active audio mix of one clip, as shown by the collapsed
/// summary row: the combined "All Audio" stream in Combined mode, otherwise the
/// sum of the stems that currently play.
fn active_mix_peaks(
    studio: &Studio,
    segment_index: usize,
    segment: &Segment,
) -> Option<Vec<noisetoggle_clip_studio::cache::Peak>> {
    let preview = studio.timeline_previews.get(segment_index)?;
    let combined = segment.combined_audio_track_id();
    match segment.resolved_audio_mode() {
        AudioMode::Combined => {
            if let Some(id) = combined {
                // A removed or muted combined stream is silent; the summary must
                // not keep drawing peaks for audio nobody hears.
                if segment.audio_tracks.iter().any(|track| {
                    track.track_id == id
                        && (track.removed
                            || track.muted
                            || !track.enabled
                            || track.gain <= f64::EPSILON)
                }) {
                    return None;
                }
                if let Some(peaks) = preview.track_waveform(id) {
                    return Some(peaks.to_vec());
                }
            }
            preview.waveform.clone()
        }
        AudioMode::Individual => {
            let solo = studio
                .preview_solo
                .filter(|(index, _)| *index == segment_index)
                .map(|(_, track_id)| track_id);
            let mut mix = None;
            let mut active_stems = 0_usize;
            for track in &segment.audio_tracks {
                if Some(track.track_id) == combined {
                    continue;
                }
                let active = match solo {
                    Some(track_id) => track.track_id == track_id && !track.removed,
                    // Removed sources stay silent, independent of `enabled` and
                    // `muted`, so they never contribute to the summary mix.
                    None => {
                        !track.removed && track.enabled && !track.muted && track.gain > f64::EPSILON
                    }
                };
                if !active {
                    continue;
                }
                active_stems += 1;
                let Some(peaks) = preview.track_waveform(track.track_id) else {
                    continue;
                };
                add_stem_peaks(&mut mix, peaks, track.gain);
            }
            // No audible stems means silence, not the stale summary waveform.
            if active_stems == 0 {
                return None;
            }
            mix.or_else(|| preview.waveform.clone())
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_audio_lanes(
    painter: &egui::Painter,
    rect: egui::Rect,
    canvas: egui::Rect,
    layout: &TimelineLayout,
    snapshot: &TimelineFrameSnapshot,
    map: &noisetoggle_clip_studio::project::TimelineMap,
    studio: &Studio,
    active_gain: Option<(usize, u32, f64)>,
    duration: u64,
) -> Vec<AudioLaneView> {
    // Backgrounds extend across the whole scroll canvas (past the project end
    // and past the visible viewport width) so empty time never shows a dark strip.
    let lane_clip = egui::Rect::from_min_max(
        egui::pos2(canvas.left(), canvas.top() + RULER_HEIGHT),
        canvas.right_bottom(),
    )
    .intersect(painter.clip_rect());
    if let Some(footer) = layout.audio_footer {
        let footer = clamp_row_visible(footer, lane_clip);
        let footer_bg = widen_rect(footer, canvas.right());
        painter.rect_filled(footer_bg, 0.0, theme::PANEL);
        painter.line_segment(
            [footer_bg.left_top(), footer_bg.right_top()],
            Stroke::new(1.0_f32, theme::LINE),
        );
        // The collapsed group row still shows the audible mix, drawn per clip
        // span at the same timeline coordinates as the expanded lanes, so it
        // never stretches through gaps or past the project end.
        let waveform_color = theme::tint(theme::audio_hue("All Audio"), 150);
        for span in &map.spans {
            let Some(segment) = snapshot.segments.get(span.segment_index) else {
                continue;
            };
            let Some((left, right)) = span_x_range(rect, duration, span) else {
                continue;
            };
            let waveform = egui::Rect::from_min_max(
                egui::pos2(left + 2.0, footer.top() + 2.0),
                egui::pos2((right - 2.0).max(left + 3.0), footer.bottom() - 2.0),
            );
            if waveform.width() <= 2.0 || waveform.height() < 2.0 {
                continue;
            }
            if let Some(peaks) = active_mix_peaks(studio, span.segment_index, segment) {
                draw_track_waveform(painter, waveform, &peaks, waveform_color);
            }
        }
    }
    if !layout.audio_expanded || layout.audio_rows.is_empty() {
        return Vec::new();
    }
    if let Some(header) = layout.audio_header {
        let header = clamp_row_visible(header, lane_clip);
        let header_bg = widen_rect(header, canvas.right());
        painter.rect_filled(header_bg, 0.0, theme::PANEL);
        painter.line_segment(
            [header_bg.left_bottom(), header_bg.right_bottom()],
            Stroke::new(1.0_f32, theme::LINE),
        );
    }

    let mut views = Vec::new();
    for (row_index, row_rect) in layout.audio_rows.iter().enumerate() {
        let track_index = layout.audio_start_row + row_index;
        painter.rect_filled(
            widen_rect(*row_rect, canvas.right()),
            0.0,
            if row_index % 2 == 0 {
                theme::PANEL
            } else {
                lane_alt()
            },
        );

        for span in &map.spans {
            let Some(segment) = snapshot.segments.get(span.segment_index) else {
                continue;
            };
            let Some(track) = segment.audio_tracks.get(track_index) else {
                continue;
            };
            let Some((left, right)) = span_x_range(rect, duration, span) else {
                continue;
            };
            let right = right.max(left + 2.0);
            let lane = egui::Rect::from_min_max(
                egui::pos2(left + 2.0, row_rect.top() + 1.0),
                egui::pos2((right - 2.0).max(left + 3.0), row_rect.bottom() - 1.0),
            );
            if lane.width() <= 2.0 {
                continue;
            }

            let item = TimelineItem::EmbeddedAudio {
                segment: span.segment_index,
                track_id: track.track_id,
            };
            let selected = studio.timeline_item_selected(item);
            // The video's embedded audio is a secondary (linked) state when the
            // video clip itself is the selected item.
            let linked = studio.timeline_item_linked(item);
            if track.removed {
                // R5-EMBED: removed sources draw as an empty, dim, dashed span.
                super::audio::paint_removed_audio_span(
                    painter,
                    lane,
                    &track_display_name(track),
                    selected,
                );
                views.push(AudioLaneView {
                    segment_index: span.segment_index,
                    track_index,
                    track_id: track.track_id,
                    lane,
                    gain_line: egui::Rect::NOTHING,
                    mute: egui::Rect::NOTHING,
                    solo: egui::Rect::NOTHING,
                });
                continue;
            }
            let solo = studio.preview_solo == Some((span.segment_index, track.track_id));
            let combined = segment.combined_audio_track_id();
            let audio_mode = segment.resolved_audio_mode();
            // Which stream this clip actually plays in its current routing mode.
            // A companion file is not inside the embedded combined stream, so it
            // is routed in both modes.
            let routed = track.is_companion()
                || match audio_mode {
                    AudioMode::Combined => Some(track.track_id) == combined,
                    AudioMode::Individual => Some(track.track_id) != combined,
                };
            // A preview solo elsewhere on this clip silences every other lane.
            let muted_by_solo = studio
                .preview_solo
                .is_some_and(|(segment, _)| segment == span.segment_index)
                && !solo;
            let audible = !muted_by_solo
                && (solo || (routed && track.enabled && !track.muted && track.gain > f64::EPSILON));
            let silent = !audible;
            let name = track_display_name(track);
            let hue = theme::audio_hue(&name);
            let fill = if selected {
                theme::tint(theme::ACCENT, 40)
            } else if linked {
                theme::tint(theme::ACCENT, 16)
            } else if solo {
                theme::tint(theme::ACCENT, 22)
            } else if silent {
                theme::tint(hue, 10)
            } else {
                theme::tint(hue, 26)
            };
            painter.rect_filled(lane, theme::R_SM as f32, fill);
            painter.rect_stroke(
                lane,
                theme::R_SM as f32,
                Stroke::new(
                    if selected || linked { 1.5_f32 } else { 1.0 },
                    if selected {
                        theme::ACCENT
                    } else if linked {
                        theme::tint(theme::ACCENT, 110)
                    } else {
                        theme::tint(hue, 110)
                    },
                ),
                egui::StrokeKind::Inside,
            );

            let chip_size = (lane.height() - 6.0).clamp(16.0, 22.0);
            let chip_right = lane.right() - 3.0;
            let (solo_rect, mute_rect) = if lane.width() > 72.0 {
                let solo_rect = egui::Rect::from_center_size(
                    egui::pos2(chip_right - chip_size / 2.0, lane.center().y),
                    Vec2::splat(chip_size),
                );
                let mute_rect = egui::Rect::from_center_size(
                    egui::pos2(solo_rect.left() - 3.0 - chip_size / 2.0, lane.center().y),
                    Vec2::splat(chip_size),
                );
                (solo_rect, mute_rect)
            } else {
                (egui::Rect::NOTHING, egui::Rect::NOTHING)
            };
            let controls_left = if mute_rect.is_positive() {
                mute_rect.left()
            } else {
                lane.right() - 3.0
            };

            let waveform_color = theme::tint(hue, if silent { 150 } else { 215 });
            let waveform_rect = lane.shrink2(Vec2::new(3.0, 2.0));
            painter.line_segment(
                [
                    egui::pos2(waveform_rect.left(), waveform_rect.center().y),
                    egui::pos2(waveform_rect.right(), waveform_rect.center().y),
                ],
                Stroke::new(0.7_f32, theme::tint(theme::ACCENT, 22)),
            );
            if let Some(peaks) = studio
                .timeline_previews
                .get(span.segment_index)
                .and_then(|preview| preview.track_waveform(track.track_id))
            {
                draw_stem_waveform(painter, waveform_rect, peaks, waveform_color);
            }

            let active = matches!(
                active_gain,
                Some((segment_index, track_id, _))
                    if segment_index == span.segment_index && track_id == track.track_id
            );
            let gain = match active_gain {
                Some((segment_index, track_id, candidate))
                    if segment_index == span.segment_index && track_id == track.track_id =>
                {
                    candidate
                }
                _ => track.gain,
            };
            let line_left = lane.left() + 4.0;
            let line_right = (controls_left - 4.0).max(line_left + 4.0);
            let line_y = gain_to_y(lane, gain);
            let line_color = if active {
                theme::ACCENT
            } else if silent {
                theme::TEXT_FAINT
            } else {
                theme::tint(hue, 215)
            };
            painter.line_segment(
                [
                    egui::pos2(line_left, line_y),
                    egui::pos2(line_right, line_y),
                ],
                Stroke::new(if active { 2.0_f32 } else { 1.2 }, line_color),
            );
            painter.circle_filled(
                egui::pos2(line_right, line_y),
                if active { 2.8 } else { 2.0 },
                line_color,
            );
            let gain_line = egui::Rect::from_min_max(
                egui::pos2(line_left, line_y - GAIN_LINE_HIT_HEIGHT / 2.0),
                egui::pos2(line_right, line_y + GAIN_LINE_HIT_HEIGHT / 2.0),
            );

            draw_audio_chip(painter, mute_rect, "M", track.muted, false);
            draw_audio_chip(painter, solo_rect, "S", solo, true);
            let label_max = controls_left - 4.0;
            if label_max > lane.left() + 18.0 {
                let max_chars = (((label_max - lane.left()) / 6.6).floor() as usize).clamp(3, 24);
                // The combined row carries the clip's routing mode so the lane
                // state is visible even if the stems are too tall for the view.
                let full_label = if Some(track.track_id) == combined {
                    match audio_mode {
                        AudioMode::Combined => format!("Combined · {name}"),
                        AudioMode::Individual => format!("Individual · {name}"),
                    }
                } else {
                    name
                };
                let label = compact_label(&full_label, max_chars);
                let color = if silent {
                    theme::TEXT_MUTED
                } else {
                    theme::TEXT
                };
                let galley = painter.layout_no_wrap(label, theme::small(), color);
                let label_rect = egui::Rect::from_min_size(
                    egui::pos2(lane.left() + 5.0, lane.center().y - galley.size().y / 2.0),
                    galley.size(),
                );
                let label_painter = painter.with_clip_rect(egui::Rect::from_min_max(
                    egui::pos2(lane.left() + 2.0, lane.top() + 1.0),
                    egui::pos2(label_max, lane.bottom() - 1.0),
                ));
                label_painter.rect_filled(
                    label_rect.expand2(Vec2::new(3.0, 2.0)),
                    theme::R_SM as f32,
                    Color32::from_black_alpha(120),
                );
                label_painter.galley(label_rect.left_top(), galley, color);
            }
            views.push(AudioLaneView {
                segment_index: span.segment_index,
                track_index,
                track_id: track.track_id,
                lane,
                gain_line,
                mute: mute_rect,
                solo: solo_rect,
            });
        }
    }
    views
}

fn draw_track_waveform(
    painter: &egui::Painter,
    rect: egui::Rect,
    peaks: &[noisetoggle_clip_studio::cache::Peak],
    color: Color32,
) {
    draw_scaled_waveform(painter, rect, peaks, color, 1.0);
}

/// Level at or below this reference stays a flat line instead of being
/// amplified into visible noise. About -50 dBFS.
const STEM_SILENCE_FLOOR: u32 = 96;

/// Peak-normalizes one stem lane so a quiet but audible source is still
/// readable in a short row. The reference is a high percentile of the bucket
/// levels rather than the absolute peak, so a single click inside an otherwise
/// silent stream cannot paint a full-height waveform. A reference below the
/// silence floor leaves the scale at 1, i.e. the stream stays flat.
fn stem_waveform_scale(peaks: &[noisetoggle_clip_studio::cache::Peak]) -> f32 {
    if peaks.is_empty() {
        return 1.0;
    }
    let mut amplitudes: Vec<u32> = peaks
        .iter()
        .map(|peak| u32::from(peak.max.unsigned_abs().max(peak.min.unsigned_abs())))
        .collect();
    let peak = amplitudes.iter().copied().max().unwrap_or(0);
    if peak < STEM_SILENCE_FLOOR {
        // Genuinely silent in this window: stay flat.
        return 1.0;
    }
    let index = (amplitudes.len() * 90 / 100).min(amplitudes.len() - 1);
    let (_, reference, _) = amplitudes.select_nth_unstable(index);
    if *reference < STEM_SILENCE_FLOOR {
        // Sparse but audible (e.g. game sounds in bursts): most buckets are
        // quiet, so the percentile says nothing. Bring the loudest burst to
        // about half height instead of drawing -17 dBFS peaks 1-2 px tall,
        // without boosting an already loud isolated click.
        return (f32::from(i16::MAX) / 2.0 / peak as f32).clamp(1.0, 16.0);
    }
    (i16::MAX as f32 / *reference as f32).clamp(1.0, 16.0)
}

fn draw_stem_waveform(
    painter: &egui::Painter,
    rect: egui::Rect,
    peaks: &[noisetoggle_clip_studio::cache::Peak],
    color: Color32,
) {
    draw_scaled_waveform(painter, rect, peaks, color, stem_waveform_scale(peaks));
}

fn draw_scaled_waveform(
    painter: &egui::Painter,
    rect: egui::Rect,
    peaks: &[noisetoggle_clip_studio::cache::Peak],
    color: Color32,
    scale: f32,
) {
    if peaks.is_empty() || rect.height() < 2.0 {
        return;
    }
    let visible = rect.intersect(painter.clip_rect());
    if !visible.is_positive() || rect.width() <= 0.0 {
        return;
    }
    let center = rect.center().y;
    let amplitude = (rect.height() * 0.46).max(0.5);
    let denominator = peaks.len().saturating_sub(1).max(1) as f32;
    let visible_left = ((visible.left() - rect.left()) / rect.width()).clamp(0.0, 1.0);
    let visible_right = ((visible.right() - rect.left()) / rect.width()).clamp(0.0, 1.0);
    let start_index = (visible_left * denominator).floor() as usize;
    let end_index = ((visible_right * denominator).ceil() as usize).min(peaks.len());
    let columns = visible.width().max(1.0) as usize;
    let step = (end_index.saturating_sub(start_index) / columns).max(1);
    for index in (start_index..end_index).step_by(step) {
        let peak = &peaks[index];
        let x = rect.left() + rect.width() * index as f32 / denominator;
        let high_level = (peak.max as f32 / i16::MAX as f32 * scale).clamp(-1.0, 1.0);
        let low_level = (peak.min as f32 / i16::MAX as f32 * scale).clamp(-1.0, 1.0);
        let high = center - amplitude * high_level;
        let low = center - amplitude * low_level;
        painter.line_segment(
            [egui::pos2(x, low), egui::pos2(x, high)],
            Stroke::new(0.7_f32, color),
        );
    }
}

#[cfg(test)]
mod waveform_scale_tests {
    use super::*;
    use noisetoggle_clip_studio::cache::Peak;

    fn peaks(amplitude: i16, count: usize) -> Vec<Peak> {
        (0..count)
            .map(|_| Peak {
                min: -amplitude,
                max: amplitude,
            })
            .collect()
    }

    #[test]
    fn quiet_but_audible_stems_are_amplified() {
        assert!(stem_waveform_scale(&peaks(600, 800)) > 4.0);
    }

    #[test]
    fn silent_stems_stay_flat() {
        assert_eq!(stem_waveform_scale(&peaks(0, 800)), 1.0);
        assert_eq!(stem_waveform_scale(&peaks(20, 800)), 1.0);
    }

    #[test]
    fn a_single_click_inside_silence_does_not_create_a_waveform() {
        let mut values = peaks(0, 800);
        values[400] = Peak {
            min: -30_000,
            max: 30_000,
        };
        assert_eq!(stem_waveform_scale(&values), 1.0);
    }

    #[test]
    fn sparse_audible_stems_are_visible() {
        // The 21 Oct WARDOGS game stem over 0:00-0:40: mostly quiet buckets
        // with bursts peaking at 4548 (about -17 dBFS).
        let mut values = peaks(10, 61);
        for index in [5, 17, 30, 44] {
            values[index] = Peak {
                min: -4548,
                max: 4548,
            };
        }
        let scale = stem_waveform_scale(&values);
        assert!(scale > 3.0, "sparse bursts must be readable, scale {scale}");
        assert!(
            4548.0 * scale <= f32::from(i16::MAX),
            "bursts are not clipped"
        );
    }

    #[test]
    fn loud_stems_are_not_boosted() {
        assert!(stem_waveform_scale(&peaks(30_000, 800)) <= 1.1);
    }
}

fn draw_audio_chip(
    painter: &egui::Painter,
    rect: egui::Rect,
    letter: &str,
    active: bool,
    solo: bool,
) {
    if !rect.is_positive() {
        return;
    }
    painter.rect_filled(
        rect,
        theme::R_SM as f32,
        if active {
            theme::CONTROL_ACTIVE
        } else {
            Color32::from_black_alpha(80)
        },
    );
    painter.rect_stroke(
        rect,
        theme::R_SM as f32,
        Stroke::new(
            1.0_f32,
            if active {
                if solo {
                    theme::tint(theme::ACCENT, 170)
                } else {
                    theme::LINE_STRONG
                }
            } else {
                theme::LINE
            },
        ),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        letter,
        theme::small(),
        if active {
            theme::TEXT
        } else {
            theme::TEXT_MUTED
        },
    );
}

fn track_display_name(track: &AudioTrackSettings) -> String {
    let name = track.name.trim();
    let name = if name.is_empty() {
        format!("Track {}", track.track_id.saturating_add(1))
    } else {
        name.to_owned()
    };
    // A missing companion file keeps its row so the association and mix
    // survive, but it must read as unavailable rather than silent by choice.
    if track.is_companion() && track.companion_unavailable {
        format!("{name} (missing)")
    } else {
        name
    }
}

fn compact_label(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let mut label = text
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect::<String>();
    label.push('…');
    label
}

fn gain_label(gain: f64) -> String {
    format!("{:.0}%", (gain.clamp(GAIN_MIN, GAIN_MAX) * 100.0))
}

fn gain_inner_rect(lane: egui::Rect) -> egui::Rect {
    lane.shrink2(Vec2::new(3.0, 3.0))
}

fn gain_to_y(lane: egui::Rect, gain: f64) -> f32 {
    let inner = gain_inner_rect(lane);
    let fraction = ((gain.clamp(GAIN_MIN, GAIN_MAX) - GAIN_MIN) / (GAIN_MAX - GAIN_MIN)) as f32;
    inner.bottom() - fraction * inner.height().max(1.0)
}

fn round_gain(gain: f64) -> f64 {
    ((gain.clamp(GAIN_MIN, GAIN_MAX) * 100.0).round() / 100.0).clamp(GAIN_MIN, GAIN_MAX)
}

fn gain_from_vertical_drag(
    lane: egui::Rect,
    anchor_y: f32,
    anchor_gain: f64,
    pointer_y: f32,
) -> f64 {
    let inner = gain_inner_rect(lane);
    let delta =
        (anchor_y - pointer_y) as f64 * (GAIN_MAX - GAIN_MIN) / inner.height().max(1.0) as f64;
    round_gain(anchor_gain + delta)
}

fn trim_directional_penalty(hit: TrimPressHit, press_x: f32) -> u8 {
    match hit.side {
        TrimSide::Start => u8::from(press_x < hit.edge_x),
        TrimSide::End => u8::from(press_x > hit.edge_x),
    }
}

fn nearest_trim_hit(hits: &[TrimPressHit], press_x: f32) -> Option<TrimPressHit> {
    hits.iter().copied().min_by(|left, right| {
        (left.edge_x - press_x)
            .abs()
            .total_cmp(&(right.edge_x - press_x).abs())
            .then_with(|| {
                trim_directional_penalty(*left, press_x)
                    .cmp(&trim_directional_penalty(*right, press_x))
            })
            .then_with(|| left.segment_index.cmp(&right.segment_index))
    })
}

fn nearest_gain_hit(views: &[AudioLaneView], press: egui::Pos2) -> Option<&AudioLaneView> {
    views
        .iter()
        .filter(|view| {
            !view.mute.contains(press)
                && !view.solo.contains(press)
                && view.gain_line.contains(press)
        })
        .min_by(|left, right| {
            (left.gain_line.center().y - press.y)
                .abs()
                .total_cmp(&(right.gain_line.center().y - press.y).abs())
                .then_with(|| left.segment_index.cmp(&right.segment_index))
        })
}

fn start_trim_gesture(
    studio: &mut Studio,
    snapshot: &TimelineFrameSnapshot,
    rect: &egui::Rect,
    duration: u64,
    hit: TrimPressHit,
    press_x: f32,
    view_state: &mut TimelineViewState,
) {
    let Some(segment) = snapshot.segments.get(hit.segment_index) else {
        return;
    };
    let Some(span) = snapshot
        .map
        .spans
        .iter()
        .find(|span| span.segment_index == hit.segment_index)
    else {
        return;
    };
    let kind = hit.side.gesture_kind();
    // Capture the live pixels-per-millisecond so the frozen gesture keeps the
    // scale and ruler stable for the whole drag.
    let scale = rect.width().max(1.0) as f64 / duration.max(1) as f64;
    // Give the frozen drag geometry enough room for the edge to reach its source
    // bound. Without this the drag is limited to the current (shortened) end.
    let extent_ms = trim_restore_extent_ms(
        duration,
        snapshot.duration_ms,
        segment,
        span.speed,
        kind == GestureKind::TrimStart,
    );
    let gesture = new_trim_gesture(
        hit.segment_index,
        kind,
        press_x,
        TrimGestureGeometry {
            total_duration_ms: extent_ms,
            speed: span.speed,
            width: (extent_ms as f64 * scale) as f32,
            original_playhead_ms: studio.playhead_ms,
        },
        segment,
    );
    let source_ms = match kind {
        GestureKind::TrimStart => gesture.original.start_ms,
        GestureKind::TrimEnd => gesture.original.end_ms.saturating_sub(1),
        GestureKind::Reorder => return,
    };
    studio.preview_source_edge(gesture.segment_index, source_ms);
    view_state.last_trim_preview = Some(Instant::now());
    view_state.gesture = Some(gesture);
}

fn scrub_pointer_x(rect: &egui::Rect, pointer_x: f32, grab_offset_x: f32) -> f32 {
    (pointer_x - grab_offset_x).clamp(rect.left(), rect.right())
}

fn scrub_snap(studio: &Studio, ui: &egui::Ui) -> bool {
    studio.timeline_snap && !ui.input(|input| input.modifiers.shift)
}

#[allow(clippy::too_many_arguments)]
fn apply_scrub(
    studio: &mut Studio,
    rect: &egui::Rect,
    duration: u64,
    map: &noisetoggle_clip_studio::project::TimelineMap,
    segments: &[Segment],
    pointer_x: f32,
    grab_offset_x: f32,
    final_sample: bool,
    snap: bool,
    last_scrub: &mut Option<Instant>,
) {
    let now = Instant::now();
    if !final_sample && last_scrub.is_some_and(|last| now.duration_since(last) < SCRUB_INTERVAL) {
        return;
    }
    let target_x = scrub_pointer_x(rect, pointer_x, grab_offset_x);
    let target = scrub_target(rect, duration, map, segments, target_x, snap);
    studio.set_playhead(target);
    if let Some(position) = map.timeline_to_source(target) {
        studio.select_timeline_segment(position.segment_index, false);
    }
    *last_scrub = Some(now);
}

fn update_gain_candidate(gesture: &mut GainGesture, pointer_y: f32) -> bool {
    let candidate = gain_from_vertical_drag(
        gesture.lane,
        gesture.anchor_y,
        gesture.anchor_gain,
        pointer_y,
    );
    let changed = (candidate - gesture.candidate_gain).abs() > 0.0001;
    if changed {
        gesture.candidate_gain = candidate;
    }
    changed
}

fn apply_gain_live(studio: &mut Studio, gesture: &GainGesture) {
    // A level change on a stem while the clip plays its combined stream is a
    // request for independent control; switch first so the drag is audible.
    ensure_individual_for_stem(studio, gesture.segment_index, gesture.track_id);
    set_track_gain_live(
        studio,
        gesture.segment_index,
        gesture.track_id,
        gesture.candidate_gain,
    );
    studio.refresh_live_audio();
}

/// Switches the clip to Individual before a stem control edit when it is still
/// routed through the combined stream, so the edit can be heard.
fn ensure_individual_for_stem(studio: &mut Studio, segment_index: usize, track_id: u32) {
    let Some(project) = &mut studio.project else {
        return;
    };
    let needs_switch = project.segments.get(segment_index).is_some_and(|segment| {
        segment.resolved_audio_mode() == AudioMode::Combined
            && segment.combined_audio_track_id() != Some(track_id)
    });
    if !needs_switch {
        return;
    }
    match project.edit_segment(segment_index, |segment| {
        segment.switch_to_individual_for_stem_control(track_id, true);
        Ok(())
    }) {
        Ok(()) => {
            studio.refresh_live_audio();
            studio.save_editor_now();
        }
        Err(error) => studio.set_error(error),
    }
}

fn set_track_gain_live(studio: &mut Studio, segment_index: usize, track_id: u32, gain: f64) {
    let Some(project) = &mut studio.project else {
        return;
    };
    let Some(segment) = project.segments.get_mut(segment_index) else {
        return;
    };
    let Some(track) = segment
        .audio_tracks
        .iter_mut()
        .find(|track| track.track_id == track_id)
    else {
        return;
    };
    track.gain = round_gain(gain);
}

fn finish_gain_gesture(studio: &mut Studio, gesture: GainGesture) {
    let changed = (gesture.candidate_gain - gesture.original_gain).abs() > 0.005;
    set_track_gain_live(
        studio,
        gesture.segment_index,
        gesture.track_id,
        gesture.original_gain,
    );
    studio.refresh_live_audio();
    if !changed {
        return;
    }
    let Some(project) = &mut studio.project else {
        return;
    };
    match project.edit_segment(gesture.segment_index, |segment| {
        let Some(track) = segment
            .audio_tracks
            .iter_mut()
            .find(|track| track.track_id == gesture.track_id)
        else {
            return Err(anyhow::anyhow!(
                "audio track {} does not exist",
                gesture.track_id
            ));
        };
        track.gain = gesture.candidate_gain;
        Ok(())
    }) {
        Ok(()) => {
            studio.refresh_live_audio();
            studio.save_editor_now();
        }
        Err(error) => studio.set_error(error),
    }
}

fn set_track_muted(studio: &mut Studio, segment_index: usize, track_id: u32, muted: bool) {
    let Some(project) = &mut studio.project else {
        return;
    };
    match project.edit_segment(segment_index, |segment| {
        {
            let Some(track) = segment
                .audio_tracks
                .iter_mut()
                .find(|track| track.track_id == track_id)
            else {
                return Err(anyhow::anyhow!("audio track {track_id} does not exist"));
            };
            track.muted = muted;
        }
        // Muting or unmuting a stem while the combined stream plays would be
        // inaudible; switch the clip to Individual and keep the other stems.
        segment.switch_to_individual_for_stem_control(track_id, true);
        Ok(())
    }) {
        Ok(()) => {
            studio.refresh_live_audio();
            studio.save_editor_now();
        }
        Err(error) => studio.set_error(error),
    }
}

fn toggle_track_solo(studio: &mut Studio, segment_index: usize, track_id: u32) {
    // Solo is monitoring-only, but touching a stem still asks for independent
    // control, so the saved routing switches to Individual just like the
    // inspector path.
    ensure_individual_for_stem(studio, segment_index, track_id);
    let target = Some((segment_index, track_id));
    studio.preview_solo = if studio.preview_solo == target {
        None
    } else {
        target
    };
    studio.refresh_live_audio();
}

#[allow(dead_code)] // Kept for R5-EMBED's embedded-audio menu ("Reset gain").
fn reset_track_gain(studio: &mut Studio, segment_index: usize, track_id: u32) {
    let Some(project) = &mut studio.project else {
        return;
    };
    match project.edit_segment(segment_index, |segment| {
        {
            let Some(track) = segment
                .audio_tracks
                .iter_mut()
                .find(|track| track.track_id == track_id)
            else {
                return Err(anyhow::anyhow!("audio track {track_id} does not exist"));
            };
            track.gain = 1.0;
        }
        segment.switch_to_individual_for_stem_control(track_id, true);
        Ok(())
    }) {
        Ok(()) => {
            studio.refresh_live_audio();
            studio.save_editor_now();
        }
        Err(error) => studio.set_error(error),
    }
}

fn draw_gain_readout(painter: &egui::Painter, gesture: &GainGesture) {
    let y = gain_to_y(gesture.lane, gesture.candidate_gain);
    let label_rect = egui::Rect::from_min_size(
        egui::pos2(
            gesture.lane.left() + 6.0,
            (y - 14.0).max(gesture.lane.top() + 1.0),
        ),
        Vec2::new(42.0, 13.0),
    );
    painter.rect_filled(label_rect, theme::R_SM as f32, theme::RAISED);
    painter.text(
        label_rect.center(),
        Align2::CENTER_CENTER,
        gain_label(gesture.candidate_gain),
        theme::small(),
        theme::TEXT,
    );
    painter.circle_filled(egui::pos2(gesture.lane.center().x, y), 2.5, theme::ACCENT);
}

fn playhead_hit_rect(rect: egui::Rect, playhead_x: f32) -> egui::Rect {
    egui::Rect::from_center_size(
        egui::pos2(playhead_x, rect.center().y),
        Vec2::new(PLAYHEAD_HIT_WIDTH, rect.height()),
    )
}

/// Row boundaries for the lanes, in the same content coordinates used by the
/// thumbnails, waveforms and clip edges. Every boundary resizes the row above
/// it (Text, Blur, Video, then each embedded audio row, then each external
/// audio lane), including the bottom edge of the final row of the stack so the
/// last track can be resized like every other one.
fn row_boundaries(
    layout: &TimelineLayout,
    text_lane: Option<egui::Rect>,
    blur_lane: Option<egui::Rect>,
) -> Vec<RowBoundary> {
    let mut boundaries = Vec::new();
    if let Some(text) = text_lane {
        boundaries.push(RowBoundary {
            key: RowBoundaryKey::Text,
            y: text.bottom(),
            start_height: text.height(),
        });
    }
    if let Some(blur) = blur_lane {
        boundaries.push(RowBoundary {
            key: RowBoundaryKey::Blur,
            y: blur.bottom(),
            start_height: blur.height(),
        });
    }
    boundaries.push(RowBoundary {
        key: RowBoundaryKey::Video,
        y: layout.clip_bottom,
        start_height: (layout.clip_bottom - layout.clip_top).max(1.0),
    });
    for (index, row) in layout.audio_rows.iter().enumerate() {
        boundaries.push(RowBoundary {
            key: RowBoundaryKey::Audio(index),
            y: row.bottom(),
            start_height: row.height(),
        });
    }
    for (index, (_, row)) in layout.external_rows.iter().enumerate() {
        boundaries.push(RowBoundary {
            key: RowBoundaryKey::ExternalAudio(index),
            y: row.bottom(),
            start_height: row.height(),
        });
    }
    boundaries
}

/// True when a press landed on a row boundary strip, in which case clip
/// selection, trimming and moving must not claim the gesture.
fn press_on_row_boundary(boundaries: &[RowBoundary], press: egui::Pos2) -> bool {
    boundaries
        .iter()
        .any(|boundary| (press.y - boundary.y).abs() <= TRACK_RESIZE_HANDLE_HALF)
}

/// The interactive strip for one row boundary, clipped to `lane_clip`.
///
/// Returns `None` when the boundary lies outside the visible lanes or leaves
/// less than a pixel to grab, which keeps fully scrolled-away rows inert.
fn row_boundary_strip(
    region: egui::Rect,
    lane_clip: egui::Rect,
    boundary: &RowBoundary,
) -> Option<egui::Rect> {
    let strip = egui::Rect::from_min_max(
        egui::pos2(region.left() + 2.0, boundary.y - TRACK_RESIZE_HANDLE_HALF),
        egui::pos2(region.right() - 2.0, boundary.y + TRACK_RESIZE_HANDLE_HALF),
    )
    .intersect(lane_clip);
    (strip.height() >= 1.0 && strip.width() >= 2.0).then_some(strip)
}

fn row_boundaries_from_header(snapshot: &TrackHeaderSnapshot) -> Vec<RowBoundary> {
    let layout = TimelineLayout {
        clip_top: snapshot.clip_top,
        clip_bottom: snapshot.clip_bottom,
        audio_expanded: snapshot.audio_expanded,
        audio_rows: snapshot.audio_rows.clone(),
        audio_header: None,
        audio_footer: snapshot.audio_group,
        audio_total_rows: snapshot.audio_rows.len(),
        audio_start_row: 0,
        audio_visible_rows: snapshot.audio_rows.len(),
        external_rows: snapshot.external_lanes.clone(),
        content_height: 0.0,
    };
    row_boundaries(&layout, snapshot.text_lane, snapshot.blur_lane)
}

fn apply_row_height(studio: &mut Studio, key: RowBoundaryKey, height: f32) {
    if let Some(target) = key.height_target() {
        apply_track_height(&mut studio.preferences.track_heights, target, height, false);
    }
}

/// Registers the hover/drag strip for every row boundary across `region`.
///
/// `region` is either the fixed header column or the full timeline lane area;
/// the same mechanism serves both, keyed by row id. The strip is added after
/// the clip interactions elsewhere in the frame, so it wins hover and gets the
/// vertical-resize cursor everywhere on the timeline.
#[allow(clippy::too_many_arguments)]
fn paint_row_boundaries(
    ui: &mut egui::Ui,
    region: egui::Rect,
    lane_clip: egui::Rect,
    boundaries: &[RowBoundary],
    id_prefix: &'static str,
    video_height: f32,
    view_state: &mut TimelineViewState,
    studio: &mut Studio,
) {
    if view_state.compact_tracks {
        return;
    }
    for boundary in boundaries {
        let Some(strip) = row_boundary_strip(region, lane_clip, boundary) else {
            continue;
        };
        let id = egui::Id::new((id_prefix, boundary.key.id_code()));
        let response = ui
            .interact(strip, id, Sense::click_and_drag())
            .on_hover_cursor(egui::CursorIcon::ResizeVertical)
            .on_hover_text("Drag to resize this track · Double-click to reset it");
        response.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                true,
                format!("Resize {}", boundary.key.label()),
            )
        });
        if response.hovered() || response.dragged() {
            let alpha = if response.dragged() { 150 } else { 90 };
            ui.painter()
                .rect_filled(strip, 1.0, theme::tint(theme::ACCENT, alpha));
        }
        // Start from the raw press position as well as egui's drag state: a
        // press that egui routed to a clip this frame must still resize the
        // boundary it landed on, and the clip press guards below skip it.
        let press_here = ui.input(|input| {
            input
                .pointer
                .press_origin()
                .is_some_and(|origin| strip.contains(origin))
        });
        if view_state.height_drag.is_none() && (response.drag_started() || press_here) {
            let press_y = ui.input(|input| {
                input
                    .pointer
                    .press_origin()
                    .map_or(boundary.y, |origin| origin.y)
            });
            view_state.height_drag = Some(HeightDrag {
                key: boundary.key,
                press_y,
                start_height: boundary.start_height,
            });
            // Freeze the video height so an audio row grows downward instead of
            // pushing the whole group upward against the bottom of the panel.
            if matches!(
                boundary.key,
                RowBoundaryKey::Audio(_) | RowBoundaryKey::ExternalAudio(_)
            ) && studio.preferences.track_heights.video.is_none()
            {
                studio.preferences.track_heights.video =
                    Some(video_height.max(video_min_height(false)));
            }
        }
        if response.double_clicked()
            && let Some(target) = boundary.key.height_target()
        {
            reset_track_height(&mut studio.preferences.track_heights, target);
            studio.save_track_heights();
            view_state.height_drag = None;
            ui.ctx().request_repaint();
        }
    }
}

/// Applies the live boundary drag once per frame, after the strips have
/// registered so a fresh press starts resizing immediately.
fn update_height_drag(ui: &egui::Ui, view_state: &mut TimelineViewState, studio: &mut Studio) {
    let Some(drag) = view_state.height_drag else {
        return;
    };
    if ui.input(|input| input.pointer.primary_down()) {
        if let Some(pointer) = ui.input(|input| input.pointer.latest_pos()) {
            apply_row_height(
                studio,
                drag.key,
                drag.start_height + (pointer.y - drag.press_y),
            );
            ui.ctx().request_repaint();
        }
    } else {
        view_state.height_drag = None;
        studio.save_track_heights();
    }
}

/// Draggable boundaries between track rows in the fixed header column. Resizing
/// is a presentation setting stored in `Studio::preferences.track_heights`; the
/// project and edit are untouched. Double-clicking a boundary resets that track.
fn track_height_handles(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    lane_clip: egui::Rect,
    snapshot: &TrackHeaderSnapshot,
    view_state: &mut TimelineViewState,
    studio: &mut Studio,
) {
    let boundaries = row_boundaries_from_header(snapshot);
    let video_height = (snapshot.clip_bottom - snapshot.clip_top).max(1.0);
    paint_row_boundaries(
        ui,
        rect,
        lane_clip,
        &boundaries,
        "clip-studio-track-height-header",
        video_height,
        view_state,
        studio,
    );
}

/// Paints the fixed track header column: plain-language lane names and the
/// compact disclosure/mute controls. Lane geometry comes from the draw pass,
/// so every label sits exactly beside the lane it names.
fn paint_track_headers(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    snapshot: &TrackHeaderSnapshot,
    view_state: &mut TimelineViewState,
    studio: &mut Studio,
) {
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, theme::PANEL);
    let ruler = egui::Rect::from_min_max(
        rect.left_top(),
        egui::pos2(rect.right(), rect.top() + RULER_HEIGHT),
    );
    painter.rect_filled(ruler, 0.0, theme::PANEL);
    painter.line_segment(
        [ruler.left_bottom(), ruler.right_bottom()],
        Stroke::new(1.0_f32, theme::LINE),
    );
    painter.line_segment(
        [
            egui::pos2(rect.right() - 0.5, rect.top()),
            egui::pos2(rect.right() - 0.5, rect.bottom()),
        ],
        Stroke::new(1.0_f32, theme::LINE),
    );
    let lane_clip = egui::Rect::from_min_max(
        egui::pos2(rect.left(), rect.top() + RULER_HEIGHT),
        rect.right_bottom(),
    );
    let lane_painter = painter.with_clip_rect(lane_clip.intersect(painter.clip_rect()));
    let label_x = rect.left() + 8.0;
    let max_chars = (((rect.width() - 34.0) / 7.0).floor() as usize).clamp(4, 26);

    if let Some(text_lane) = snapshot.text_lane
        && text_lane.bottom() > lane_clip.top()
        && text_lane.top() < lane_clip.bottom()
    {
        let label = if snapshot.overlay_count > 0 {
            compact_label(&format!("Text · {}", snapshot.overlay_count), max_chars)
        } else {
            "Text".to_owned()
        };
        paint_header_label(
            &lane_painter,
            label_x,
            text_lane.center().y,
            icons::TEXT_T,
            &label,
            theme::TEXT_MUTED,
        );
    }
    if let Some(blur_lane) = snapshot.blur_lane
        && blur_lane.bottom() > lane_clip.top()
        && blur_lane.top() < lane_clip.bottom()
    {
        let label = if snapshot.blur_count > 0 {
            compact_label(&format!("Blur · {}", snapshot.blur_count), max_chars)
        } else {
            "Blur".to_owned()
        };
        paint_header_label(
            &lane_painter,
            label_x,
            blur_lane.center().y,
            icons::DROP,
            &label,
            theme::TEXT_MUTED,
        );
    }

    let video_top = snapshot.clip_top;
    let video_bottom = snapshot.clip_bottom;
    if video_bottom > lane_clip.top() && video_top < lane_clip.bottom() {
        paint_header_label(
            &lane_painter,
            label_x,
            (video_top + 12.0).clamp(lane_clip.top() + 8.0, lane_clip.bottom() - 8.0),
            icons::FILM_STRIP,
            "Video",
            theme::TEXT_MUTED,
        );
        if snapshot.clip_bottom - snapshot.clip_top > 34.0
            && let Some(name) = &snapshot.video_source_name
            && video_top + 30.0 < lane_clip.bottom()
        {
            lane_painter.text(
                egui::pos2(label_x + 20.0, video_top + 30.0),
                Align2::LEFT_CENTER,
                compact_label(name, max_chars),
                theme::small(),
                theme::TEXT_FAINT,
            );
        }
    }

    for (index, row) in snapshot.audio_rows.iter().enumerate() {
        if row.bottom() <= lane_clip.top() || row.top() >= lane_clip.bottom() {
            continue;
        }
        lane_painter.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(rect.left(), row.top()),
                egui::pos2(rect.right(), row.bottom()),
            ),
            0.0,
            if index % 2 == 0 {
                theme::PANEL
            } else {
                lane_alt()
            },
        );
        if let Some(name) = snapshot.audio_track_names.get(index) {
            let label = compact_label(name, max_chars);
            paint_header_label(
                &lane_painter,
                label_x,
                row.center().y,
                theme::audio_icon(name),
                &label,
                theme::TEXT_MUTED,
            );
        }
    }

    for (index, (lane_id, row)) in snapshot.external_lanes.iter().enumerate() {
        super::timeline_audio_clips::paint_lane_header(
            ui,
            &lane_painter,
            rect,
            *row,
            *lane_id,
            index,
            studio,
        );
    }

    track_height_handles(ui, rect, lane_clip, snapshot, view_state, studio);

    let Some(group) = snapshot.audio_group else {
        return;
    };
    if group.bottom() <= lane_clip.top() || group.top() >= lane_clip.bottom() {
        return;
    }
    let row = egui::Rect::from_min_max(
        egui::pos2(rect.left(), group.top()),
        egui::pos2(rect.right(), group.bottom()),
    );
    lane_painter.line_segment(
        [
            egui::pos2(rect.left(), group.bottom()),
            egui::pos2(rect.right(), group.bottom()),
        ],
        Stroke::new(1.0_f32, theme::LINE),
    );
    let active_clip = snapshot.audio_active.filter(|index| {
        studio
            .project
            .as_ref()
            .is_some_and(|project| *index < project.segments.len())
    });
    let mute_state = active_clip
        .and_then(|index| {
            studio
                .project
                .as_ref()
                .and_then(|project| project.segments.get(index))
        })
        .filter(|segment| !segment.audio_tracks.is_empty())
        .map(|segment| segment.audio_tracks.iter().all(|track| track.muted));
    let mute_rect = if !snapshot.audio_expanded && mute_state.is_some() {
        egui::Rect::from_center_size(
            egui::pos2(rect.right() - 18.0, group.center().y),
            Vec2::splat(22.0),
        )
    } else {
        egui::Rect::NOTHING
    };
    let toggle_rect = egui::Rect::from_min_max(
        row.min,
        egui::pos2(
            if mute_rect.is_positive() {
                mute_rect.left() - 2.0
            } else {
                row.right()
            },
            row.bottom(),
        ),
    )
    .intersect(lane_clip);

    theme::paint_icon(
        &lane_painter,
        egui::pos2(label_x + 6.0, group.center().y),
        if snapshot.audio_expanded {
            icons::CARET_DOWN
        } else {
            icons::CARET_RIGHT
        },
        13.0,
        theme::TEXT_MUTED,
    );
    if snapshot.audio_expanded {
        theme::paint_icon(
            &lane_painter,
            egui::pos2(label_x + 24.0, group.center().y),
            icons::WAVEFORM,
            14.0,
            theme::TEXT_MUTED,
        );
    }
    lane_painter.text(
        egui::pos2(
            label_x + if snapshot.audio_expanded { 38.0 } else { 20.0 },
            group.center().y,
        ),
        Align2::LEFT_CENTER,
        "Audio",
        theme::body(),
        if snapshot.audio_expanded {
            theme::TEXT
        } else {
            theme::TEXT_MUTED
        },
    );
    if let Some(mode) = snapshot.audio_mode
        && snapshot.audio_expanded
    {
        let label = match mode {
            AudioMode::Combined => "Combined",
            AudioMode::Individual => "Individual",
        };
        let badge_left = if snapshot.audio_expanded {
            (rect.right() - 78.0).max(label_x + 80.0)
        } else {
            label_x + 64.0
        };
        let right_limit = if mute_rect.is_positive() {
            mute_rect.left() - 4.0
        } else {
            rect.right() - 6.0
        };
        let badge_width = (right_limit - badge_left).clamp(20.0, 72.0);
        let mut badge_ui =
            ui.new_child(egui::UiBuilder::new().max_rect(egui::Rect::from_min_size(
                egui::pos2(badge_left, group.center().y - 10.0),
                Vec2::new(badge_width, 20.0),
            )));
        theme::badge(&mut badge_ui, label, theme::TEXT_MUTED);
    }

    if toggle_rect.is_positive() {
        let toggle = ui
            .interact(
                toggle_rect,
                egui::Id::new("clip-studio-audio-disclosure-header"),
                Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(if snapshot.audio_expanded {
                "Hide individual audio sources"
            } else {
                "Show individual audio sources"
            });
        toggle.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::WidgetType::Button,
                true,
                snapshot.audio_expanded,
                "Audio tracks",
            )
        });
        if toggle.has_focus() {
            draw_timeline_focus(&lane_painter, toggle_rect, 4.0);
        }
        if toggle.clicked() {
            let expand = !view_state.audio_expanded.unwrap_or(false);
            view_state.audio_expanded = Some(expand);
            ui.data_mut(|data| {
                data.insert_persisted(egui::Id::new(AUDIO_EXPANDED_ID), expand);
            });
            if expand {
                view_state.audio_row_offset = 0;
                view_state.audio_waveform_signature = None;
            }
            ui.ctx().request_repaint();
        }
    }

    if mute_rect.is_positive()
        && let (Some(index), Some(muted)) = (active_clip, mute_state)
    {
        let response = ui
            .interact(
                mute_rect,
                egui::Id::new("clip-studio-audio-group-mute"),
                Sense::click(),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(if muted {
                "Unmute the selected clip's audio"
            } else {
                "Mute the selected clip's audio"
            });
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::Checkbox, true, muted, "Mute clip audio")
        });
        lane_painter.rect_filled(
            mute_rect,
            theme::R_SM,
            if muted {
                theme::CONTROL_ACTIVE
            } else {
                Color32::TRANSPARENT
            },
        );
        lane_painter.rect_stroke(
            mute_rect,
            theme::R_SM,
            Stroke::new(
                1.0_f32,
                if response.hovered() {
                    theme::LINE_STRONG
                } else {
                    theme::LINE
                },
            ),
            egui::StrokeKind::Inside,
        );
        lane_painter.text(
            mute_rect.center(),
            Align2::CENTER_CENTER,
            "M",
            theme::body(),
            if muted {
                theme::TEXT
            } else {
                theme::TEXT_MUTED
            },
        );
        if response.has_focus() {
            draw_timeline_focus(&lane_painter, mute_rect, theme::R_SM as f32);
        }
        if response.clicked() {
            toggle_clip_audio_mute(studio, index, !muted);
            ui.ctx().request_repaint();
        }
    }
}

fn paint_header_label(
    painter: &egui::Painter,
    x: f32,
    y: f32,
    glyph: &str,
    label: &str,
    color: Color32,
) {
    theme::paint_icon(painter, egui::pos2(x + 7.0, y), glyph, 14.0, color);
    painter.text(
        egui::pos2(x + 20.0, y),
        Align2::LEFT_CENTER,
        label,
        theme::body(),
        color,
    );
}

fn draw_ruler(painter: &egui::Painter, rect: egui::Rect, duration: u64, background_right: f32) {
    // The band (and the axis line) span the whole visible canvas, not just the
    // project width, so empty time past the end still shows a ruler.
    let ruler = egui::Rect::from_min_max(
        rect.left_top(),
        egui::pos2(
            background_right.max(rect.right()),
            rect.top() + RULER_HEIGHT,
        ),
    );
    painter.rect_filled(ruler, 0.0, theme::PANEL);
    painter.line_segment(
        [ruler.left_bottom(), ruler.right_bottom()],
        Stroke::new(1.0_f32, theme::LINE),
    );
    let ruler = egui::Rect::from_min_max(
        rect.left_top(),
        egui::pos2(rect.right(), rect.top() + RULER_HEIGHT),
    );

    let step = ruler_step(duration, rect.width());
    let visible = ruler.intersect(painter.clip_rect());
    if !visible.is_positive() {
        return;
    }
    let start_ms = x_to_ms(rect, duration, visible.left()).saturating_sub(step);
    let end_ms = x_to_ms(rect, duration, visible.right())
        .saturating_add(step)
        .min(duration);
    let minor_step = (step / 5).max(1);
    let mut minor = (start_ms / minor_step) * minor_step;
    while minor <= end_ms {
        if !minor.is_multiple_of(step) {
            let x = timeline_x(rect, minor, duration);
            painter.line_segment(
                [
                    egui::pos2(x, ruler.bottom() - 4.0),
                    egui::pos2(x, ruler.bottom()),
                ],
                Stroke::new(1.0_f32, theme::TEXT_FAINT),
            );
        }
        minor = minor.saturating_add(minor_step);
    }
    let mut tick = (start_ms / step) * step;
    while tick <= end_ms {
        let x = timeline_x(rect, tick, duration);
        painter.line_segment(
            [
                egui::pos2(x, ruler.bottom() - 9.0),
                egui::pos2(x, ruler.bottom()),
            ],
            Stroke::new(1.0_f32, theme::LINE_STRONG),
        );
        painter.text(
            egui::pos2(x + 5.0, ruler.top() + 4.0),
            Align2::LEFT_TOP,
            ruler_label(tick, step),
            theme::small(),
            theme::TEXT_MUTED,
        );
        tick = tick.saturating_add(step);
    }
}

fn draw_timing_lanes(
    painter: &egui::Painter,
    rect: egui::Rect,
    _duration: u64,
    overlays: &[noisetoggle_clip_studio::project::TextOverlay],
    blur_regions: &[BlurRegion],
    compact_tracks: bool,
    heights: &TrackHeights,
) {
    let (text_lane, blur_lane) = timing_lane_rects(rect, compact_tracks, heights);
    if !overlays.is_empty() {
        painter.rect_filled(
            text_lane,
            theme::R_SM as f32,
            theme::tint(theme::TRACK_TEXT, 18),
        );
        paint_timing_track_label(
            painter,
            text_lane,
            &timing_track_label("Text", overlays.len()),
            TimingEffectKind::Text,
        );
    }
    if !blur_regions.is_empty() {
        painter.rect_filled(
            blur_lane,
            theme::R_SM as f32,
            theme::tint(theme::TRACK_BLUR, 18),
        );
        paint_timing_track_label(
            painter,
            blur_lane,
            &timing_track_label("Blur", blur_regions.len()),
            TimingEffectKind::Blur,
        );
    }
    if !overlays.is_empty() && !blur_regions.is_empty() {
        painter.line_segment(
            [
                egui::pos2(rect.left(), text_lane.bottom() + 1.0),
                egui::pos2(rect.right(), text_lane.bottom() + 1.0),
            ],
            Stroke::new(1.0_f32, theme::LINE),
        );
    }
}

const TIMING_LANE_STATE_ID: &str = "clip-studio-timing-lane-state-v2";
const TIMING_MIN_DURATION_MS: u64 = 50;
const TIMING_HANDLE_HIT_WIDTH: f32 = 10.0;
const TIMING_HANDLE_DRAW_WIDTH: f32 = 5.0;
const TIMING_DRAG_THRESHOLD_POINTS: f32 = 2.0;
const TIMING_SNAP_POINTS: f64 = 8.0;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum TimingEffectKind {
    Text,
    Blur,
}

impl TimingEffectKind {
    fn tool(self) -> EditorTool {
        match self {
            Self::Text => EditorTool::Text,
            Self::Blur => EditorTool::Blur,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Blur => "blur",
        }
    }

    fn hue(self) -> Color32 {
        match self {
            Self::Text => theme::TRACK_TEXT,
            Self::Blur => theme::TRACK_BLUR,
        }
    }

    fn fill(self) -> Color32 {
        theme::tint(self.hue(), 70)
    }

    fn selected_fill(self) -> Color32 {
        theme::tint(self.hue(), 115)
    }

    fn edge(self) -> Color32 {
        self.hue()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TimingDragMode {
    Move,
    TrimStart,
    TrimEnd,
}

impl TimingDragMode {
    fn name(self) -> &'static str {
        match self {
            Self::Move => "move",
            Self::TrimStart => "trim start",
            Self::TrimEnd => "trim end",
        }
    }
}

#[derive(Clone, Debug)]
struct TimingDrag {
    kind: TimingEffectKind,
    id: u64,
    mode: TimingDragMode,
    press_x: f32,
    milliseconds_per_point: f64,
    original_start_ms: u64,
    original_end_ms: u64,
    candidate_start_ms: u64,
    candidate_end_ms: u64,
}

#[derive(Clone, Debug, Default)]
struct TimingLaneState {
    pending: Option<TimingDrag>,
    drag: Option<TimingDrag>,
}

#[derive(Clone, Debug)]
struct TimingBlock {
    kind: TimingEffectKind,
    id: u64,
    start_ms: u64,
    end_ms: u64,
    title: String,
    detail: String,
}

struct TimingControlContext<'a> {
    painter: &'a egui::Painter,
    timeline: egui::Rect,
    lane: egui::Rect,
    duration: u64,
    blocks: &'a [TimingBlock],
}

struct TimingLaneInput<'a> {
    duration: u64,
    overlays: &'a [noisetoggle_clip_studio::project::TextOverlay],
    blur_regions: &'a [BlurRegion],
    compact_tracks: bool,
    heights: &'a TrackHeights,
}

impl TimingBlock {
    fn timing(&self, state: &TimingLaneState) -> (u64, u64) {
        if let Some(drag) = &state.drag
            && drag.kind == self.kind
            && drag.id == self.id
        {
            return (drag.candidate_start_ms, drag.candidate_end_ms);
        }
        (self.start_ms, self.end_ms)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TimingContextAction {
    Duplicate,
    Delete,
    JumpToStart,
}

fn timing_lane_controls(
    studio: &mut Studio,
    ui: &mut egui::Ui,
    rect: egui::Rect,
    clip_rect: egui::Rect,
    input: TimingLaneInput<'_>,
) {
    let TimingLaneInput {
        duration,
        overlays,
        blur_regions,
        compact_tracks,
        heights,
    } = input;
    let state_id = egui::Id::new(TIMING_LANE_STATE_ID);
    let mut state = ui
        .data_mut(|data| data.get_temp::<TimingLaneState>(state_id))
        .unwrap_or_default();
    let (text_lane, blur_lane) = timing_lane_rects(rect, compact_tracks, heights);
    let pointer_frame = primary_pointer_frame(ui);
    let selected_text = studio.selected_overlay;
    let selected_blur = ui.data(|data| data.get_temp::<u64>(egui::Id::new(SELECTED_BLUR_ID)));
    let snap_enabled = studio.timeline_snap && !ui.input(|input| input.modifiers.shift);

    if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
        state.pending = None;
        state.drag = None;
    }

    let mut blocks = Vec::with_capacity(overlays.len() + blur_regions.len());
    for overlay in overlays {
        blocks.push(TimingBlock {
            kind: TimingEffectKind::Text,
            id: overlay.id,
            start_ms: overlay.start_ms,
            end_ms: overlay.end_ms,
            title: overlay_title(&overlay.text),
            detail: overlay.text.trim().to_owned(),
        });
    }
    for region in blur_regions {
        blocks.push(TimingBlock {
            kind: TimingEffectKind::Blur,
            id: region.id,
            start_ms: region.start_ms,
            end_ms: region.end_ms,
            title: format!("Blur · {} px", region.strength.round()),
            detail: format!(
                "{} blur region",
                if region.strength.round() >= 1.0 {
                    format!("{} px", region.strength.round())
                } else {
                    "privacy".to_owned()
                }
            ),
        });
    }

    if let Some(drag) = state.pending.as_mut() {
        let target_exists = blocks
            .iter()
            .any(|block| block.kind == drag.kind && block.id == drag.id);
        if !target_exists {
            state.pending = None;
        }
    }
    if let Some(drag) = state.drag.as_mut() {
        let target_exists = blocks
            .iter()
            .any(|block| block.kind == drag.kind && block.id == drag.id);
        if target_exists {
            if let Some(pointer_x) = pointer_frame.latest.map(|position| position.x) {
                update_timing_drag(
                    drag,
                    pointer_x,
                    duration,
                    studio.playhead_ms,
                    snap_enabled,
                    &blocks,
                );
            }
        } else {
            state.drag = None;
        }
    }

    blocks.sort_by_key(|block| {
        let selected = match block.kind {
            TimingEffectKind::Text => selected_text == Some(block.id),
            TimingEffectKind::Blur => selected_blur == Some(block.id),
        };
        (selected, block.start_ms, block.id)
    });

    if !ui.ctx().is_popup_open()
        && state.drag.is_none()
        && let Some(press) = pointer_frame.press
        && clip_rect.contains(press)
    {
        let target = timing_press_target(&blocks, press, text_lane, blur_lane, rect, duration);
        state.pending = target
            .map(|(block, mode)| timing_drag_from_press(press.x, rect, duration, block, mode));
        if let Some((block, _)) = target {
            select_timing_effect(
                studio,
                ui,
                block.kind,
                block.id,
                block.start_ms,
                block.end_ms,
            );
        }
    }
    if state.drag.is_none()
        && ui.input(|input| input.pointer.primary_down())
        && pointer_frame.latest.is_some_and(|position| {
            state.pending.as_ref().is_some_and(|drag| {
                (position.x - drag.press_x).abs() > TIMING_DRAG_THRESHOLD_POINTS
            })
        })
        && let Some(mut drag) = state.pending.take()
    {
        if let Some(pointer_x) = pointer_frame.latest.map(|position| position.x) {
            update_timing_drag(
                &mut drag,
                pointer_x,
                duration,
                studio.playhead_ms,
                snap_enabled,
                &blocks,
            );
        }
        state.drag = Some(drag);
    }

    let block_painter = ui
        .painter_at(rect)
        .with_clip_rect(clip_rect.intersect(ui.clip_rect()));
    for block in &blocks {
        let selected = match block.kind {
            TimingEffectKind::Text => selected_text == Some(block.id),
            TimingEffectKind::Blur => selected_blur == Some(block.id),
        };
        let lane = match block.kind {
            TimingEffectKind::Text => text_lane,
            TimingEffectKind::Blur => blur_lane,
        };
        timing_effect_control(
            studio,
            ui,
            TimingControlContext {
                painter: &block_painter,
                timeline: rect,
                lane,
                duration,
                blocks: &blocks,
            },
            block,
            selected,
            &mut state,
        );
    }

    if let Some(drag) = &state.drag {
        paint_timing_drag_readout(
            ui.painter_at(rect)
                .with_clip_rect(clip_rect.intersect(ui.clip_rect())),
            rect,
            blur_lane,
            drag,
        );
    }
    if pointer_frame.release.is_some() {
        if state.drag.is_some() {
            commit_timing_drag(studio, &mut state);
        } else if let Some(pending) = state.pending.take() {
            let command = ui.input(|input| input.modifiers.command);
            let target_id = if command {
                blocks
                    .iter()
                    .find(|block| block.kind == pending.kind && block.id == pending.id)
                    .map_or(pending.id, |block| {
                        next_overlapping_block_id(&blocks, block, Some(block.id))
                    })
            } else {
                pending.id
            };
            let (start_ms, end_ms) = blocks
                .iter()
                .find(|block| block.kind == pending.kind && block.id == target_id)
                .map_or(
                    (pending.original_start_ms, pending.original_end_ms),
                    |block| (block.start_ms, block.end_ms),
                );
            select_timing_effect(studio, ui, pending.kind, target_id, start_ms, end_ms);
        }
    }
    ui.data_mut(|data| data.insert_temp(state_id, state));
}

fn timing_lane_rects(
    rect: egui::Rect,
    compact_tracks: bool,
    heights: &TrackHeights,
) -> (egui::Rect, egui::Rect) {
    let top = rect.top()
        + if compact_tracks {
            6.0
        } else {
            OVERLAY_LANE_TOP
        };
    let text_height = text_lane_height(compact_tracks, heights);
    let blur_height = blur_lane_height(compact_tracks, heights);
    let blur_top = top + text_height + LANE_GAP;
    let text_lane = egui::Rect::from_min_size(
        egui::pos2(rect.left(), top),
        Vec2::new(rect.width(), text_height),
    );
    let blur_lane = egui::Rect::from_min_size(
        egui::pos2(rect.left(), blur_top),
        Vec2::new(rect.width(), blur_height),
    );
    (text_lane, blur_lane)
}

fn timing_track_label(name: &str, count: usize) -> String {
    if count == 0 {
        name.to_owned()
    } else {
        format!("{name} {count}")
    }
}

fn paint_timing_track_label(
    painter: &egui::Painter,
    lane: egui::Rect,
    label: &str,
    kind: TimingEffectKind,
) {
    let glyph = match kind {
        TimingEffectKind::Text => icons::TEXT_T,
        TimingEffectKind::Blur => icons::DROP,
    };
    theme::paint_icon(
        painter,
        egui::pos2(lane.left() + 10.0, lane.center().y),
        glyph,
        12.0,
        theme::TEXT_FAINT,
    );
    painter.text(
        egui::pos2(lane.left() + 19.0, lane.center().y),
        Align2::LEFT_CENTER,
        label,
        theme::small(),
        theme::TEXT_FAINT,
    );
}

fn overlay_title(text: &str) -> String {
    text.lines()
        .find(|line| !line.trim().is_empty())
        .map_or_else(|| "Untitled text".to_owned(), |line| line.trim().to_owned())
}

fn timing_ranges_overlap(
    first_start: u64,
    first_end: u64,
    second_start: u64,
    second_end: u64,
) -> bool {
    first_start < second_end && second_start < first_end
}

fn overlapping_block_count(blocks: &[TimingBlock], target: &TimingBlock) -> usize {
    blocks
        .iter()
        .filter(|block| {
            block.kind == target.kind
                && timing_ranges_overlap(
                    block.start_ms,
                    block.end_ms,
                    target.start_ms,
                    target.end_ms,
                )
        })
        .count()
}

fn next_overlapping_block_id(
    blocks: &[TimingBlock],
    target: &TimingBlock,
    selected: Option<u64>,
) -> u64 {
    if selected != Some(target.id) {
        return target.id;
    }
    let mut stack = blocks
        .iter()
        .filter(|block| {
            block.kind == target.kind
                && timing_ranges_overlap(
                    block.start_ms,
                    block.end_ms,
                    target.start_ms,
                    target.end_ms,
                )
        })
        .collect::<Vec<_>>();
    stack.sort_by_key(|block| (block.start_ms, block.id));
    let Some(index) = stack.iter().position(|block| block.id == target.id) else {
        return target.id;
    };
    stack[(index + 1) % stack.len()].id
}

fn timing_block_rect(
    timeline: egui::Rect,
    lane: egui::Rect,
    duration: u64,
    start_ms: u64,
    end_ms: u64,
) -> egui::Rect {
    let left = timeline_x(timeline, start_ms, duration);
    let right = timeline_x(timeline, end_ms, duration).max(left + 2.0);
    egui::Rect::from_min_max(
        egui::pos2(left, lane.top() + 1.0),
        egui::pos2(right.min(timeline.right()), lane.bottom() - 1.0),
    )
}

fn timing_effect_control(
    studio: &mut Studio,
    ui: &mut egui::Ui,
    context: TimingControlContext<'_>,
    block: &TimingBlock,
    selected: bool,
    state: &mut TimingLaneState,
) {
    let TimingControlContext {
        painter,
        timeline,
        lane,
        duration,
        blocks,
    } = context;
    let (start_ms, end_ms) = block.timing(state);
    let block_rect = timing_block_rect(timeline, lane, duration, start_ms, end_ms);
    if !block_rect.is_positive() {
        return;
    }
    let show_handles = block_rect.width() >= 16.0;
    let handle_width = (block_rect.width() * 0.32).clamp(4.0, TIMING_HANDLE_HIT_WIDTH);
    let left_rect = egui::Rect::from_min_max(
        block_rect.left_top(),
        egui::pos2(block_rect.left() + handle_width, block_rect.bottom()),
    );
    let right_rect = egui::Rect::from_min_max(
        egui::pos2(block_rect.right() - handle_width, block_rect.top()),
        block_rect.right_bottom(),
    );
    let body_rect = egui::Rect::from_min_max(
        egui::pos2(
            if show_handles {
                left_rect.right()
            } else {
                block_rect.left()
            },
            block_rect.top(),
        ),
        egui::pos2(
            if show_handles {
                right_rect.left()
            } else {
                block_rect.right()
            },
            block_rect.bottom(),
        ),
    );
    let range_label = format!("{} to {}", timecode(start_ms), timecode(end_ms));
    let stack_count = overlapping_block_count(blocks, block);
    let interaction_hint = if stack_count > 1 {
        "Ctrl-click or Alt+Down while focused cycles overlapping effects"
    } else {
        "Click to select"
    };
    let tooltip = format!(
        "{} · {} · {}. {}. Drag the body to move or either edge to trim. {interaction_hint}. Right-click for actions.",
        block.title,
        block.kind.name(),
        range_label,
        block.detail
    );

    let body = if body_rect.width() > 1.0 {
        Some(
            ui.interact(
                body_rect,
                egui::Id::new(("clip-studio-timing-body", block.kind, block.id)),
                Sense::click(),
            )
            .on_hover_cursor(if state.drag.is_some() {
                egui::CursorIcon::Grabbing
            } else {
                egui::CursorIcon::Grab
            })
            .on_hover_text(&tooltip),
        )
    } else {
        None
    };
    let left = show_handles.then(|| {
        ui.interact(
            left_rect,
            egui::Id::new(("clip-studio-timing-start", block.kind, block.id)),
            Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::ResizeHorizontal)
        .on_hover_text(format!("{tooltip} Start edge."))
    });
    let right = show_handles.then(|| {
        ui.interact(
            right_rect,
            egui::Id::new(("clip-studio-timing-end", block.kind, block.id)),
            Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::ResizeHorizontal)
        .on_hover_text(format!("{tooltip} End edge."))
    });

    let accessibility_label = format!(
        "{} {}, {} to {}, {}",
        block.kind.name(),
        block.title,
        timecode(start_ms),
        timecode(end_ms),
        if selected { "selected" } else { "not selected" }
    );
    if let Some(response) = &body {
        response.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::WidgetType::Button,
                true,
                selected,
                format!("{accessibility_label}, {stack_count} overlap"),
            )
        });
    }
    if let Some(response) = &left {
        response.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                true,
                format!("Trim start of {accessibility_label}"),
            )
        });
    }
    if let Some(response) = &right {
        response.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                true,
                format!("Trim end of {accessibility_label}"),
            )
        });
    }

    let mut context_action = None;
    for response in body.iter().chain(left.iter()).chain(right.iter()) {
        if response.secondary_clicked() {
            select_timing_effect(studio, ui, block.kind, block.id, start_ms, end_ms);
        }
        response.context_menu(|ui| {
            timing_context_menu(ui, block, &mut context_action);
        });
    }

    let selected_blue = match block.kind {
        TimingEffectKind::Text => studio.selected_overlay == Some(block.id),
        TimingEffectKind::Blur => {
            ui.data(|data| data.get_temp::<u64>(egui::Id::new(SELECTED_BLUR_ID)) == Some(block.id))
        }
    };
    if let Some(response) = body.as_ref()
        && response.has_focus()
        && ui.input(|input| input.modifiers.alt && input.key_pressed(egui::Key::ArrowDown))
    {
        let target_id = next_overlapping_block_id(blocks, block, Some(block.id));
        let (target_start, target_end) = blocks
            .iter()
            .find(|candidate| candidate.kind == block.kind && candidate.id == target_id)
            .map_or((start_ms, end_ms), |candidate| candidate.timing(state));
        select_timing_effect(studio, ui, block.kind, target_id, target_start, target_end);
    }
    if let Some(action) = context_action {
        state.pending = None;
        state.drag = None;
        apply_timing_context_action(studio, ui, block, action);
    }

    let hovered = body
        .iter()
        .chain(left.iter())
        .chain(right.iter())
        .any(|response| response.hovered());
    let dragged = state
        .drag
        .as_ref()
        .is_some_and(|drag| drag.kind == block.kind && drag.id == block.id);
    paint_timing_block(
        painter,
        block_rect,
        block,
        selected_blue,
        hovered,
        dragged,
        stack_count,
    );
    if show_handles {
        paint_timing_handles(
            painter,
            block_rect,
            block.kind,
            selected_blue,
            left.as_ref()
                .is_some_and(|response| response.hovered() || response.dragged()),
            right
                .as_ref()
                .is_some_and(|response| response.hovered() || response.dragged()),
        );
    }
    for response in body.iter().chain(left.iter()).chain(right.iter()) {
        if response.has_focus() {
            draw_timeline_focus(painter, response.rect.expand(1.0), 2.0);
        }
    }
}

fn timing_context_menu(
    ui: &mut egui::Ui,
    block: &TimingBlock,
    action: &mut Option<TimingContextAction>,
) {
    if theme::menu_item(
        ui,
        Some(icons::COPY),
        &format!("Duplicate {}", block.kind.name()),
        None,
    )
    .clicked()
    {
        *action = Some(TimingContextAction::Duplicate);
        ui.close();
    }
    if theme::menu_item_danger(
        ui,
        Some(icons::TRASH),
        &format!("Delete {}", block.kind.name()),
    )
    .clicked()
    {
        *action = Some(TimingContextAction::Delete);
        ui.close();
    }
    if theme::menu_item(ui, Some(icons::ARROW_LINE_LEFT), "Jump to start", None).clicked() {
        *action = Some(TimingContextAction::JumpToStart);
        ui.close();
    }
}

fn select_timing_effect(
    studio: &mut Studio,
    ui: &mut egui::Ui,
    kind: TimingEffectKind,
    id: u64,
    start_ms: u64,
    end_ms: u64,
) {
    super::clear_effect_selection(studio, ui.ctx());
    match kind {
        TimingEffectKind::Text => studio.selected_overlay = Some(id),
        TimingEffectKind::Blur => ui.data_mut(|data| {
            data.insert_temp(egui::Id::new(SELECTED_BLUR_ID), id);
        }),
    }
    // Mirror the effect selection into the item selection so Delete and the
    // timeline highlights agree.
    if let Some(project) = studio.project.as_ref() {
        let item = match kind {
            TimingEffectKind::Text => project
                .overlays
                .iter()
                .position(|overlay| overlay.id == id)
                .map(|index| TimelineItem::Text { index }),
            TimingEffectKind::Blur => project
                .blur_regions
                .iter()
                .position(|region| region.id == id)
                .map(|index| TimelineItem::Blur { index }),
        };
        if let Some(item) = item {
            studio.select_timeline_item(item, false);
        }
    }
    super::select_editor_tool(ui, kind.tool());
    if !(studio.playhead_ms >= start_ms && studio.playhead_ms < end_ms) {
        studio.set_playhead(start_ms);
    }
}

fn timing_press_target(
    blocks: &[TimingBlock],
    press: egui::Pos2,
    text_lane: egui::Rect,
    blur_lane: egui::Rect,
    timeline: egui::Rect,
    duration: u64,
) -> Option<(&TimingBlock, TimingDragMode)> {
    for block in blocks.iter().rev() {
        let lane = match block.kind {
            TimingEffectKind::Text => text_lane,
            TimingEffectKind::Blur => blur_lane,
        };
        if !lane.contains(press) {
            continue;
        }
        let rect = timing_block_rect(timeline, lane, duration, block.start_ms, block.end_ms);
        if press.x < rect.left() - 2.0 || press.x > rect.right() + 2.0 {
            continue;
        }
        let hit_width = (rect.width() * 0.32).clamp(5.0, TIMING_HANDLE_HIT_WIDTH);
        let mode = if press.x <= rect.left() + hit_width {
            TimingDragMode::TrimStart
        } else if press.x >= rect.right() - hit_width {
            TimingDragMode::TrimEnd
        } else {
            TimingDragMode::Move
        };
        return Some((block, mode));
    }
    None
}

fn timing_drag_from_press(
    press_x: f32,
    timeline: egui::Rect,
    duration: u64,
    block: &TimingBlock,
    mode: TimingDragMode,
) -> TimingDrag {
    let milliseconds_per_point = duration as f64 / timeline.width().max(1.0) as f64;
    TimingDrag {
        kind: block.kind,
        id: block.id,
        mode,
        press_x,
        milliseconds_per_point,
        original_start_ms: block.start_ms,
        original_end_ms: block.end_ms,
        candidate_start_ms: block.start_ms,
        candidate_end_ms: block.end_ms,
    }
}

fn update_timing_drag(
    drag: &mut TimingDrag,
    pointer_x: f32,
    duration: u64,
    playhead_ms: u64,
    snap_enabled: bool,
    blocks: &[TimingBlock],
) {
    let delta_ms = (f64::from(pointer_x - drag.press_x) * drag.milliseconds_per_point).round();
    let original_duration = drag.original_end_ms.saturating_sub(drag.original_start_ms);
    let snap_threshold = drag.milliseconds_per_point * TIMING_SNAP_POINTS;
    let snap_anchors = timing_snap_anchors(drag, playhead_ms, duration, blocks);
    match drag.mode {
        TimingDragMode::Move => {
            let move_duration = original_duration.min(duration);
            let maximum_start = duration.saturating_sub(move_duration);
            let start = shifted_time(drag.original_start_ms, delta_ms).min(maximum_start);
            drag.candidate_start_ms = start;
            drag.candidate_end_ms = start.saturating_add(move_duration).min(duration);
            if snap_enabled
                && let Some(delta) = nearest_timing_snap(
                    &[drag.candidate_start_ms, drag.candidate_end_ms],
                    &snap_anchors,
                    snap_threshold,
                )
            {
                let snapped = shifted_time(drag.candidate_start_ms, delta).min(maximum_start);
                drag.candidate_start_ms = snapped;
                drag.candidate_end_ms = snapped.saturating_add(move_duration).min(duration);
            }
        }
        TimingDragMode::TrimStart => {
            let minimum_duration = TIMING_MIN_DURATION_MS.min(original_duration).max(1);
            let maximum_start = drag.candidate_end_ms.saturating_sub(minimum_duration);
            drag.candidate_start_ms = shifted_time(drag.original_start_ms, delta_ms)
                .min(maximum_start)
                .min(duration.saturating_sub(1));
            if snap_enabled
                && let Some(delta) =
                    nearest_timing_snap(&[drag.candidate_start_ms], &snap_anchors, snap_threshold)
            {
                drag.candidate_start_ms =
                    shifted_time(drag.candidate_start_ms, delta).min(maximum_start);
            }
        }
        TimingDragMode::TrimEnd => {
            let minimum_duration = TIMING_MIN_DURATION_MS.min(original_duration).max(1);
            let minimum_end = drag
                .candidate_start_ms
                .saturating_add(minimum_duration)
                .min(duration);
            drag.candidate_end_ms = shifted_time(drag.original_end_ms, delta_ms)
                .clamp(minimum_end.max(1), duration.max(1));
            if snap_enabled
                && let Some(delta) =
                    nearest_timing_snap(&[drag.candidate_end_ms], &snap_anchors, snap_threshold)
            {
                drag.candidate_end_ms = shifted_time(drag.candidate_end_ms, delta)
                    .clamp(minimum_end.max(1), duration.max(1));
            }
        }
    }
}

fn timing_snap_anchors(
    drag: &TimingDrag,
    playhead_ms: u64,
    duration: u64,
    blocks: &[TimingBlock],
) -> Vec<u64> {
    let mut anchors = vec![0, playhead_ms.min(duration), duration];
    for block in blocks {
        if block.kind == drag.kind && block.id == drag.id {
            continue;
        }
        anchors.extend([block.start_ms.min(duration), block.end_ms.min(duration)]);
    }
    anchors.sort_unstable();
    anchors.dedup();
    anchors
}

fn nearest_timing_snap(candidates: &[u64], anchors: &[u64], threshold_ms: f64) -> Option<f64> {
    let mut best: Option<f64> = None;
    for candidate in candidates {
        for anchor in anchors {
            let difference = *anchor as f64 - *candidate as f64;
            if difference.abs() > threshold_ms {
                continue;
            }
            if best.is_none_or(|best_delta| difference.abs() < best_delta.abs()) {
                best = Some(difference);
            }
        }
    }
    best
}

fn shifted_time(value: u64, delta_ms: f64) -> u64 {
    (value as f64 + delta_ms)
        .round()
        .clamp(0.0, u64::MAX as f64) as u64
}

fn commit_timing_drag(studio: &mut Studio, state: &mut TimingLaneState) {
    let Some(drag) = state.drag.take() else {
        return;
    };
    if drag.candidate_start_ms == drag.original_start_ms
        && drag.candidate_end_ms == drag.original_end_ms
    {
        return;
    }
    let result = match drag.kind {
        TimingEffectKind::Text => studio.project.as_mut().map_or(Ok(()), |project| {
            project.edit_text_overlay(drag.id, |overlay| {
                overlay.start_ms = drag.candidate_start_ms;
                overlay.end_ms = drag.candidate_end_ms;
                Ok(())
            })
        }),
        TimingEffectKind::Blur => studio.project.as_mut().map_or(Ok(()), |project| {
            project.edit_blur_region(drag.id, |region| {
                region.start_ms = drag.candidate_start_ms;
                region.end_ms = drag.candidate_end_ms;
                Ok(())
            })
        }),
    };
    match result {
        Ok(()) => {
            studio.save_editor_now();
            if !(studio.playhead_ms >= drag.candidate_start_ms
                && studio.playhead_ms < drag.candidate_end_ms)
            {
                studio.set_playhead(drag.candidate_start_ms);
            }
        }
        Err(error) => studio.set_error(error),
    }
}

fn apply_timing_context_action(
    studio: &mut Studio,
    ui: &mut egui::Ui,
    block: &TimingBlock,
    action: TimingContextAction,
) {
    match action {
        TimingContextAction::Duplicate => {
            let new_id = match block.kind {
                TimingEffectKind::Text => studio.project.as_mut().and_then(|project| {
                    let mut duplicate = project
                        .overlays
                        .iter()
                        .find(|overlay| overlay.id == block.id)?
                        .clone();
                    duplicate.id = 0;
                    project.add_text_overlay(duplicate).ok()
                }),
                TimingEffectKind::Blur => studio.project.as_mut().and_then(|project| {
                    let mut duplicate = project
                        .blur_regions
                        .iter()
                        .find(|region| region.id == block.id)?
                        .clone();
                    duplicate.id = 0;
                    project.add_blur_region(duplicate).ok()
                }),
            };
            if let Some(id) = new_id {
                select_timing_effect(studio, ui, block.kind, id, block.start_ms, block.end_ms);
                studio.save_editor_now();
            } else {
                studio.set_error(format!(
                    "Could not duplicate the selected {} item.",
                    block.kind.name()
                ));
            }
        }
        TimingContextAction::Delete => {
            let result = match block.kind {
                TimingEffectKind::Text => studio
                    .project
                    .as_mut()
                    .map(|project| project.remove_text_overlay(block.id).map(|_| ())),
                TimingEffectKind::Blur => studio
                    .project
                    .as_mut()
                    .map(|project| project.remove_blur_region(block.id).map(|_| ())),
            };
            match result {
                Some(Ok(())) => {
                    super::clear_effect_selection(studio, ui.ctx());
                    studio.save_editor_now();
                }
                Some(Err(error)) => studio.set_error(error),
                None => {}
            }
        }
        TimingContextAction::JumpToStart => {
            select_timing_effect(
                studio,
                ui,
                block.kind,
                block.id,
                block.start_ms,
                block.end_ms,
            );
            studio.set_playhead(block.start_ms);
        }
    }
}

fn paint_timing_block(
    painter: &egui::Painter,
    rect: egui::Rect,
    block: &TimingBlock,
    selected: bool,
    hovered: bool,
    dragged: bool,
    stack_count: usize,
) {
    let fill = if selected {
        block.kind.selected_fill()
    } else if hovered || dragged {
        theme::tint(block.kind.hue(), 92)
    } else {
        block.kind.fill()
    };
    painter.rect_filled(rect, theme::R_SM as f32, fill);
    painter.rect_stroke(
        rect,
        theme::R_SM as f32,
        Stroke::new(
            if selected { 1.5_f32 } else { 1.0 },
            if selected {
                theme::ACCENT
            } else {
                theme::tint(block.kind.hue(), 170)
            },
        ),
        egui::StrokeKind::Inside,
    );

    let badge_width = if stack_count > 1 && rect.width() >= 52.0 {
        22.0
    } else {
        0.0
    };
    let text_left = rect.left() + 6.0;
    let text_right = rect.right() - 4.0 - badge_width;
    if text_right > text_left {
        let glyph = match block.kind {
            TimingEffectKind::Text => icons::TEXT_T,
            TimingEffectKind::Blur => icons::DROP,
        };
        let label_painter = painter.with_clip_rect(egui::Rect::from_min_max(
            egui::pos2(text_left, rect.top()),
            egui::pos2(text_right, rect.bottom()),
        ));
        theme::paint_icon(
            &label_painter,
            egui::pos2(text_left + 6.0, rect.center().y),
            glyph,
            12.0,
            theme::TEXT,
        );
        if rect.width() >= 42.0 {
            label_painter.text(
                egui::pos2(text_left + 16.0, rect.center().y),
                Align2::LEFT_CENTER,
                &block.title,
                theme::small(),
                theme::TEXT,
            );
        }
    }
    if stack_count > 1 && badge_width > 0.0 {
        let badge = egui::Rect::from_min_max(
            egui::pos2(rect.right() - badge_width, rect.top() + 2.0),
            egui::pos2(rect.right() - 3.0, rect.bottom() - 2.0),
        );
        painter.rect_filled(badge, theme::R_SM as f32, Color32::from_black_alpha(150));
        painter.text(
            badge.center(),
            Align2::CENTER_CENTER,
            format!("+{}", stack_count.saturating_sub(1)),
            theme::small(),
            theme::TEXT_MUTED,
        );
    }
}

fn paint_timing_handles(
    painter: &egui::Painter,
    rect: egui::Rect,
    kind: TimingEffectKind,
    selected: bool,
    left_hovered: bool,
    right_hovered: bool,
) {
    let width = TIMING_HANDLE_DRAW_WIDTH.min(rect.width() * 0.32);
    for (left, hovered) in [(true, left_hovered), (false, right_hovered)] {
        let handle = if left {
            egui::Rect::from_min_max(
                rect.left_top(),
                egui::pos2(rect.left() + width, rect.bottom()),
            )
        } else {
            egui::Rect::from_min_max(
                egui::pos2(rect.right() - width, rect.top()),
                rect.right_bottom(),
            )
        };
        let active = selected || hovered;
        painter.rect_filled(
            handle,
            theme::R_SM as f32,
            if active {
                kind.edge()
            } else {
                theme::tint(kind.edge(), 120)
            },
        );
    }
}

fn paint_timing_drag_readout(
    painter: egui::Painter,
    timeline: egui::Rect,
    blur_lane: egui::Rect,
    drag: &TimingDrag,
) {
    let duration = drag
        .candidate_end_ms
        .saturating_sub(drag.candidate_start_ms);
    let label = format!(
        "{} · {}   {} – {}   {}",
        match drag.kind {
            TimingEffectKind::Text => "Text",
            TimingEffectKind::Blur => "Blur",
        },
        drag.mode.name(),
        timecode(drag.candidate_start_ms),
        timecode(drag.candidate_end_ms),
        timing_duration_label(duration)
    );
    let width = (label.len() as f32 * 6.6 + 20.0).min(timeline.width() - 8.0);
    let left = (timeline.center().x - width * 0.5)
        .clamp(timeline.left() + 4.0, timeline.right() - width - 4.0);
    let readout = egui::Rect::from_min_size(
        egui::pos2(left, blur_lane.bottom() + 2.0),
        Vec2::new(width, 22.0),
    );
    painter.rect_filled(readout, theme::R, theme::RAISED);
    painter.rect_stroke(
        readout,
        theme::R,
        Stroke::new(1.0_f32, theme::LINE_STRONG),
        egui::StrokeKind::Inside,
    );
    painter.text(
        readout.center(),
        Align2::CENTER_CENTER,
        label,
        theme::small(),
        theme::TEXT,
    );
}

fn timing_duration_label(milliseconds: u64) -> String {
    if milliseconds >= 1_000 {
        format!("{:.2} s", milliseconds as f64 / 1_000.0)
    } else {
        format!("{milliseconds} ms")
    }
}

#[cfg(test)]
mod timing_lane_tests {
    use super::*;

    fn text_block(id: u64, start_ms: u64, end_ms: u64) -> TimingBlock {
        TimingBlock {
            kind: TimingEffectKind::Text,
            id,
            start_ms,
            end_ms,
            title: format!("Text {id}"),
            detail: String::new(),
        }
    }

    fn drag(mode: TimingDragMode, start_ms: u64, end_ms: u64) -> TimingDrag {
        TimingDrag {
            kind: TimingEffectKind::Text,
            id: 1,
            mode,
            press_x: 100.0,
            milliseconds_per_point: 10.0,
            original_start_ms: start_ms,
            original_end_ms: end_ms,
            candidate_start_ms: start_ms,
            candidate_end_ms: end_ms,
        }
    }

    #[test]
    fn body_drag_is_measured_from_the_frozen_press_origin() {
        let mut gesture = drag(TimingDragMode::Move, 1_000, 3_000);
        update_timing_drag(&mut gesture, 150.0, 10_000, 9_000, false, &[]);
        assert_eq!(
            (gesture.candidate_start_ms, gesture.candidate_end_ms),
            (1_500, 3_500)
        );

        update_timing_drag(&mut gesture, 200.0, 10_000, 9_000, false, &[]);
        assert_eq!(
            (gesture.candidate_start_ms, gesture.candidate_end_ms),
            (2_000, 4_000)
        );

        update_timing_drag(&mut gesture, 50.0, 10_000, 9_000, false, &[]);
        assert_eq!(
            (gesture.candidate_start_ms, gesture.candidate_end_ms),
            (500, 2_500)
        );

        update_timing_drag(&mut gesture, -1_000.0, 10_000, 9_000, false, &[]);
        assert_eq!(
            (gesture.candidate_start_ms, gesture.candidate_end_ms),
            (0, 2_000)
        );
    }

    #[test]
    fn trim_gestures_clamp_to_timeline_and_keep_a_visible_duration() {
        let mut start = drag(TimingDragMode::TrimStart, 2_000, 5_000);
        update_timing_drag(&mut start, 190.0, 8_000, 7_000, false, &[]);
        assert_eq!(start.candidate_start_ms, 2_900);
        update_timing_drag(&mut start, 10_000.0, 8_000, 7_000, false, &[]);
        assert_eq!(start.candidate_start_ms, 4_950);

        let mut end = drag(TimingDragMode::TrimEnd, 2_000, 5_000);
        update_timing_drag(&mut end, -1_000.0, 8_000, 7_000, false, &[]);
        assert_eq!(end.candidate_end_ms, 2_050);
        update_timing_drag(&mut end, 10_000.0, 8_000, 7_000, false, &[]);
        assert_eq!(end.candidate_end_ms, 8_000);
    }

    #[test]
    fn snap_threshold_is_measured_in_visible_pixels() {
        let blocks = [text_block(1, 1_000, 2_000), text_block(2, 1_608, 2_608)];
        let mut gesture = drag(TimingDragMode::Move, 1_000, 2_000);
        update_timing_drag(&mut gesture, 160.0, 10_000, 9_000, true, &blocks);
        assert_eq!(
            (gesture.candidate_start_ms, gesture.candidate_end_ms),
            (1_608, 2_608)
        );

        update_timing_drag(&mut gesture, 160.0, 10_000, 9_000, false, &blocks);
        assert_eq!(
            (gesture.candidate_start_ms, gesture.candidate_end_ms),
            (1_600, 2_600)
        );
    }

    #[test]
    fn overlap_cycle_uses_stable_timing_order() {
        let blocks = [
            text_block(1, 0, 1_000),
            text_block(2, 500, 1_500),
            text_block(3, 1_200, 1_800),
        ];
        assert_eq!(next_overlapping_block_id(&blocks, &blocks[0], Some(1)), 2);
        assert_eq!(next_overlapping_block_id(&blocks, &blocks[1], Some(2)), 3);
        assert_eq!(next_overlapping_block_id(&blocks, &blocks[2], Some(3)), 2);
        assert_eq!(next_overlapping_block_id(&blocks, &blocks[0], None), 1);
    }

    #[test]
    fn raw_press_prefers_edges_over_the_body() {
        let timeline = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1_000.0, 240.0));
        let (text_lane, blur_lane) =
            timing_lane_rects(timeline, false, &crate::app::TrackHeights::default());
        let y = text_lane.center().y;
        let blocks = [text_block(1, 2_070, 7_880), text_block(2, 2_780, 8_570)];

        assert_eq!(
            timing_press_target(
                &blocks[0..1],
                egui::pos2(210.0, y),
                text_lane,
                blur_lane,
                timeline,
                10_000,
            )
            .map(|(_, mode)| mode),
            Some(TimingDragMode::TrimStart)
        );
        assert_eq!(
            timing_press_target(
                &blocks[0..1],
                egui::pos2(500.0, y),
                text_lane,
                blur_lane,
                timeline,
                10_000,
            )
            .map(|(_, mode)| mode),
            Some(TimingDragMode::Move)
        );
        assert_eq!(
            timing_press_target(
                &blocks[1..2],
                egui::pos2(852.0, y),
                text_lane,
                blur_lane,
                timeline,
                10_000,
            )
            .map(|(_, mode)| mode),
            Some(TimingDragMode::TrimEnd)
        );
    }

    #[test]
    fn raw_press_resolves_the_highest_visible_overlapping_block() {
        let timeline = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1_000.0, 240.0));
        let (text_lane, blur_lane) =
            timing_lane_rects(timeline, false, &crate::app::TrackHeights::default());
        let blocks = vec![text_block(1, 1_000, 8_000), text_block(2, 1_000, 8_000)];

        let (hit, mode) = timing_press_target(
            &blocks,
            egui::pos2(500.0, text_lane.center().y),
            text_lane,
            blur_lane,
            timeline,
            10_000,
        )
        .unwrap();
        assert_eq!(hit.id, 2);
        assert_eq!(mode, TimingDragMode::Move);
    }

    #[test]
    fn effect_lanes_fit_between_the_ruler_and_video_track() {
        let timeline = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(900.0, 240.0));
        let (text_lane, blur_lane) =
            timing_lane_rects(timeline, false, &crate::app::TrackHeights::default());
        assert!(text_lane.top() >= timeline.top() + OVERLAY_LANE_TOP);
        assert!(blur_lane.bottom() < timeline.top() + 63.0);
        assert!(text_lane.height() >= 14.0);
        assert!(blur_lane.height() >= 14.0);
    }
}

fn speed_badge(speed: f64) -> Option<String> {
    (speed.is_finite() && (speed - 1.0).abs() > 1e-6).then(|| format_speed(speed))
}

/// Draws empty timeline time between two sections: a dark hatched band with a
/// small "gap" label when there is room. The caller adds the click target that
/// closes the gap.
#[allow(clippy::too_many_arguments)]
fn draw_timeline_gap(
    painter: &egui::Painter,
    rect: egui::Rect,
    duration: u64,
    start_ms: u64,
    end_ms: u64,
    clip_top: f32,
    clip_bottom: f32,
    selected: bool,
) {
    let left = timeline_x(rect, start_ms, duration);
    let right = timeline_x(rect, end_ms, duration).max(left + 1.0);
    let gap_rect =
        egui::Rect::from_min_max(egui::pos2(left, clip_top), egui::pos2(right, clip_bottom));
    painter.rect_filled(gap_rect, theme::R_SM as f32, theme::BG);
    let hatch = Stroke::new(1.0_f32, theme::tint(theme::LINE_STRONG, 210));
    let height = gap_rect.height();
    let mut x = gap_rect.left() - height;
    while x < gap_rect.right() {
        painter.line_segment(
            [
                egui::pos2(x, gap_rect.bottom()),
                egui::pos2(x + height, gap_rect.top()),
            ],
            hatch,
        );
        x += 9.0;
    }
    if selected {
        painter.rect_stroke(
            gap_rect,
            theme::R_SM as f32,
            Stroke::new(1.5_f32, theme::ACCENT),
            egui::StrokeKind::Inside,
        );
    }
    if gap_rect.width() >= 44.0 {
        painter.text(
            gap_rect.center(),
            egui::Align2::CENTER_CENTER,
            "Gap",
            theme::small(),
            theme::TEXT_FAINT,
        );
    }
}

fn draw_segment(
    painter: &egui::Painter,
    studio: &Studio,
    index: usize,
    segment: &Segment,
    rect: egui::Rect,
) {
    let item = TimelineItem::Video { segment: index };
    let selected = studio.timeline_item_selected(item);
    // A video whose embedded audio is selected shows a subtle secondary state,
    // not the prominent direct-selection outline.
    let linked = studio.timeline_item_linked(item);
    let fill = if selected {
        theme::tint(theme::ACCENT, 40)
    } else if linked {
        theme::tint(theme::ACCENT, 16)
    } else {
        theme::CONTROL
    };
    painter.rect_filled(rect, theme::R, fill);
    if rect.width() > 18.0
        && let Some(preview) = studio.timeline_previews.get(index)
        && !preview.thumbnails.is_empty()
    {
        let tile_count = if rect.width() < 72.0 {
            1
        } else {
            4.min(preview.thumbnails.len())
        };
        let tile_width = rect.width() / tile_count as f32;
        let image_bottom = rect.top() + rect.height() * 0.66;
        for tile in 0..tile_count {
            let texture = &preview.thumbnails[tile * preview.thumbnails.len() / tile_count].texture;
            let tile_rect = egui::Rect::from_min_max(
                egui::pos2(rect.left() + tile as f32 * tile_width, rect.top() + 1.0),
                egui::pos2(rect.left() + (tile + 1) as f32 * tile_width, image_bottom),
            );
            painter.image(
                texture.id(),
                tile_rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                Color32::from_white_alpha(if selected { 200 } else { 150 }),
            );
        }
    }

    let waveform = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 5.0, rect.top() + rect.height() * 0.68),
        egui::pos2(rect.right() - 5.0, rect.bottom() - 4.0),
    );
    let any_audible = segment
        .audio_tracks
        .iter()
        .any(|track| track.enabled && !track.muted && track.gain > f64::EPSILON);
    let waveform_color = theme::tint(
        theme::audio_hue("All Audio"),
        if any_audible { 215 } else { 150 },
    );
    if rect.width() > 24.0
        && let Some(preview) = studio.timeline_previews.get(index)
        && let Some(peaks) = &preview.waveform
        && waveform.width() > 0.0
    {
        let visible = waveform.intersect(painter.clip_rect());
        if visible.is_positive() {
            let denominator = peaks.len().max(1) as f32;
            let visible_left =
                ((visible.left() - waveform.left()) / waveform.width()).clamp(0.0, 1.0);
            let visible_right =
                ((visible.right() - waveform.left()) / waveform.width()).clamp(0.0, 1.0);
            let start_index = (visible_left * denominator).floor() as usize;
            let end_index = ((visible_right * denominator).ceil() as usize).min(peaks.len());
            let center = waveform.center().y;
            for (peak_index, peak) in peaks.iter().enumerate().take(end_index).skip(start_index) {
                let x = waveform.left()
                    + waveform.width() * peak_index as f32 / peaks.len().max(1) as f32;
                let low = center + waveform.height() * 0.44 * peak.min as f32 / i16::MAX as f32;
                let high = center + waveform.height() * 0.44 * peak.max as f32 / i16::MAX as f32;
                painter.line_segment(
                    [egui::pos2(x, low), egui::pos2(x, high)],
                    Stroke::new(0.65_f32, waveform_color),
                );
            }
        }
    }

    if rect.width() > 58.0 {
        let label = segment
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .map_or_else(|| format!("Clip {}", index + 1), str::to_owned);
        let max_chars = (((rect.width() - 60.0) / 6.6).floor() as usize).clamp(4, 40);
        let label = compact_label(&label, max_chars);
        let galley = painter.layout_no_wrap(label, theme::small(), theme::TEXT);
        let padding = Vec2::new(6.0, 3.0);
        let pill = egui::Rect::from_min_size(
            rect.left_top() + Vec2::new(6.0, 5.0),
            galley.size() + padding * 2.0,
        );
        painter.rect_filled(pill, theme::R_SM as f32, Color32::from_black_alpha(165));
        painter.galley(pill.min + padding, galley, theme::TEXT);
    }

    // A compact speed badge keeps non-1x clips visible at a glance without
    // changing the clip geometry or hit-testing.
    if rect.width() > 46.0
        && let Some(label) = speed_badge(segment.speed)
    {
        let galley = painter.layout_no_wrap(label, theme::small(), theme::TEXT_MUTED);
        let padding = Vec2::new(5.0, 2.0);
        let badge = egui::Rect::from_min_size(
            egui::pos2(
                rect.right() - galley.size().x - padding.x * 2.0 - 6.0,
                rect.top() + 5.0,
            ),
            galley.size() + padding * 2.0,
        );
        painter.rect_filled(badge, theme::R_SM as f32, Color32::from_black_alpha(165));
        painter.galley(badge.min + padding, galley, theme::TEXT_MUTED);
    }

    painter.rect_stroke(
        rect,
        theme::R,
        if selected {
            Stroke::new(2.0_f32, theme::ACCENT)
        } else if linked {
            Stroke::new(1.5_f32, theme::tint(theme::ACCENT, 110))
        } else {
            Stroke::new(1.0_f32, theme::tint(theme::TRACK_VIDEO, 190))
        },
        egui::StrokeKind::Inside,
    );
}

fn draw_playhead(
    painter: &egui::Painter,
    rect: egui::Rect,
    duration: u64,
    playhead_ms: u64,
    emphasized: bool,
) {
    let x = timeline_x(rect, playhead_ms, duration);
    if emphasized {
        painter.line_segment(
            [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
            Stroke::new(4.0_f32, theme::tint(theme::ACCENT, 26)),
        );
    }
    painter.line_segment(
        [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
        Stroke::new(1.5_f32, theme::ACCENT),
    );
    let head = egui::Rect::from_min_max(
        egui::pos2(x - 5.0, rect.top() + 1.0),
        egui::pos2(x + 5.0, rect.top() + 11.0),
    );
    painter.rect_filled(head, theme::R_SM as f32, theme::ACCENT);
}

fn trim_hit_rects(span_rect: egui::Rect) -> TrimHitRects {
    let edge_width = EDGE_WIDTH.min((span_rect.width() * 0.34).max(1.0));
    let start = egui::Rect::from_min_max(
        egui::pos2(span_rect.left() - EDGE_HIT_PADDING, span_rect.top()),
        egui::pos2(span_rect.left() + edge_width, span_rect.bottom()),
    );
    let end = egui::Rect::from_min_max(
        egui::pos2(span_rect.right() - edge_width, span_rect.top()),
        egui::pos2(span_rect.right() + EDGE_HIT_PADDING, span_rect.bottom()),
    );
    let body = egui::Rect::from_min_max(
        egui::pos2(start.right(), span_rect.top()),
        egui::pos2(end.left(), span_rect.bottom()),
    );
    TrimHitRects { start, end, body }
}

fn draw_reorder_preview(
    painter: &egui::Painter,
    rect: egui::Rect,
    track: (f32, f32),
    duration: u64,
    map: &noisetoggle_clip_studio::project::TimelineMap,
    preview: ReorderPreview,
) {
    let others = map
        .spans
        .iter()
        .enumerate()
        .filter(|(_, span)| span.segment_index != preview.source);
    let mut x = rect.left();
    for (seen, (_, span)) in others.enumerate() {
        if seen == preview.target {
            x = timeline_x(rect, span.timeline_start_ms, duration);
            break;
        }
        x = timeline_x(rect, span.timeline_end_ms, duration);
    }
    painter.line_segment(
        [egui::pos2(x, track.0 - 5.0), egui::pos2(x, track.1 + 5.0)],
        Stroke::new(2.0_f32, theme::ACCENT),
    );
    painter.text(
        preview.pointer + Vec2::new(10.0, 10.0),
        Align2::LEFT_TOP,
        format!("Move to {}", preview.target + 1),
        theme::small(),
        theme::TEXT,
    );
}

/// Captures the live timeline scale when a clip body drag starts.
///
/// The ratio is pixels-per-millisecond, the same convention as the live view.
/// (An inverted ms-per-pixel ratio here used to inflate the scroll canvas to
/// `duration^2 / width` during a move: the clip stretched across the viewport,
/// the ruler turned into a wall of ticks, and thumbnails and waveforms vanished
/// behind the invalid layout.)
fn new_move_gesture(
    segment_index: usize,
    anchor_x: f32,
    content_width: f32,
    duration_ms: u64,
    segment: &Segment,
    playhead_ms: u64,
) -> TimelineGesture {
    TimelineGesture {
        segment_index,
        kind: GestureKind::Reorder,
        anchor_x,
        source_ms_per_point: 0.0,
        geometry: TimelineViewGeometry {
            duration_ms,
            pixels_per_ms: content_width.max(1.0) as f64 / duration_ms.max(1) as f64,
        },
        original: segment.clone(),
        candidate: segment.clone(),
        reorder_target: segment_index,
        moved: false,
        move_shift_ms: 0,
        original_playhead_ms: playhead_ms,
        ripple: false,
    }
}

fn new_trim_gesture(
    segment_index: usize,
    kind: GestureKind,
    anchor_x: f32,
    geometry: TrimGestureGeometry,
    segment: &Segment,
) -> TimelineGesture {
    let view_geometry = TimelineViewGeometry {
        duration_ms: geometry.total_duration_ms,
        pixels_per_ms: f64::from(geometry.width.max(1.0))
            / geometry.total_duration_ms.max(1) as f64,
    };
    TimelineGesture {
        segment_index,
        kind,
        anchor_x,
        source_ms_per_point: geometry.total_duration_ms as f64 * geometry.speed.max(0.001)
            / geometry.width.max(1.0) as f64,
        geometry: view_geometry,
        original: segment.clone(),
        candidate: segment.clone(),
        reorder_target: segment_index,
        moved: false,
        move_shift_ms: 0,
        original_playhead_ms: geometry.original_playhead_ms,
        ripple: false,
    }
}

/// Builds the timeline an in-flight gesture would commit by applying the exact
/// model rules to a detached segment list. Ordinary trims leave the neighbour
/// where it is (a gap appears or closes); Alt-trims ripple. A free-space move
/// trades gaps with the next section. Drawing this preview means no section
/// moves when the pointer is released.
fn trim_preview_map(
    map: &noisetoggle_clip_studio::project::TimelineMap,
    segments: &[Segment],
    gesture: Option<&TimelineGesture>,
) -> noisetoggle_clip_studio::project::TimelineMap {
    let Some(gesture) = gesture else {
        return map.clone();
    };
    let preview_segments = match gesture.kind {
        GestureKind::TrimStart | GestureKind::TrimEnd => {
            let Ok(preview) = noisetoggle_clip_studio::project::Project::preview_trim_segments(
                segments,
                gesture.segment_index,
                gesture.candidate.start_ms,
                gesture.candidate.end_ms,
                gesture.ripple,
            ) else {
                return map.clone();
            };
            preview
        }
        GestureKind::Reorder => {
            if gesture.move_shift_ms == 0 {
                return map.clone();
            }
            let Ok(preview) = noisetoggle_clip_studio::project::Project::preview_move_segments(
                segments,
                gesture.segment_index,
                gesture.move_shift_ms,
            ) else {
                return map.clone();
            };
            preview
        }
    };
    let mut project = noisetoggle_clip_studio::project::Project::default();
    project.segments = preview_segments;
    project.timeline_map()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TrimCandidate {
    start_ms: u64,
    end_ms: u64,
    preview_source_ms: u64,
}

/// Resolves the source range for a trim drag, using the complete source as the
/// only bound. See [`trim_candidate_bounded`].
#[cfg(test)]
fn trim_candidate(
    original: &Segment,
    trim_start: bool,
    delta_ms: i64,
    playhead_source: Option<u64>,
    snap: bool,
    snap_threshold_ms: u64,
) -> TrimCandidate {
    let full_source = original.source_duration_ms.max(original.end_ms);
    trim_candidate_bounded(
        original,
        trim_start,
        delta_ms,
        playhead_source,
        snap,
        snap_threshold_ms,
        0,
        full_source,
    )
}

/// Resolves the source range for a trim drag. The delta is measured in source
/// milliseconds, so the result does not depend on the timeline scale or the
/// current edited duration. `source_floor_ms` and `source_ceiling_ms` are the
/// neighbouring sections' source bounds on the shared recording; honouring them
/// stops one handle from duplicating footage another section already owns.
#[allow(clippy::too_many_arguments)]
fn trim_candidate_bounded(
    original: &Segment,
    trim_start: bool,
    delta_ms: i64,
    playhead_source: Option<u64>,
    snap: bool,
    snap_threshold_ms: u64,
    source_floor_ms: u64,
    source_ceiling_ms: u64,
) -> TrimCandidate {
    let full_source = original.source_duration_ms.max(original.end_ms);
    if trim_start {
        let maximum = original.end_ms.saturating_sub(1);
        // Never force the start past its current value; only extend the floor
        // when there is room between it and the current in-point.
        let minimum = source_floor_ms.min(original.start_ms).min(maximum);
        let candidate =
            (original.start_ms as i64 + delta_ms).clamp(minimum as i64, maximum as i64) as u64;
        let start_ms = snap_source_time(
            candidate,
            minimum,
            maximum,
            original,
            playhead_source,
            snap,
            snap_threshold_ms,
        );
        TrimCandidate {
            start_ms,
            end_ms: original.end_ms,
            preview_source_ms: start_ms,
        }
    } else {
        // The next section's source start (when it shares this recording) caps
        // an outward trim so the two sections never show the same footage.
        let maximum = source_ceiling_ms
            .max(original.end_ms)
            .min(full_source.max(original.end_ms));
        let minimum = original.start_ms.saturating_add(1);
        let candidate =
            (original.end_ms as i64 + delta_ms).clamp(minimum as i64, maximum as i64) as u64;
        let end_ms = snap_source_time(
            candidate,
            minimum,
            maximum.max(minimum),
            original,
            playhead_source,
            snap,
            snap_threshold_ms,
        );
        TrimCandidate {
            start_ms: original.start_ms,
            end_ms,
            preview_source_ms: end_ms.saturating_sub(1),
        }
    }
}

/// Source bounds imposed by the neighbouring timeline sections. Adjacent
/// sections of one recording may not overlap, so a head trim cannot reach back
/// past the previous section's source end and a tail trim cannot reach past the
/// next section's source start.
fn trim_neighbor_source_bounds(segments: &[Segment], index: usize, trim_start: bool) -> (u64, u64) {
    let Some(segment) = segments.get(index) else {
        return (0, 0);
    };
    let full_source = segment.source_duration_ms.max(segment.end_ms);
    let previous_end = index
        .checked_sub(1)
        .and_then(|previous| segments.get(previous))
        .filter(|previous| previous.path == segment.path)
        .map_or(0, |previous| previous.end_ms.min(full_source));
    let next_start = segments
        .get(index.saturating_add(1))
        .filter(|next| next.path == segment.path)
        .map_or(full_source, |next| next.start_ms.min(full_source));
    if trim_start {
        (previous_end, full_source)
    } else {
        (0, next_start)
    }
}

fn update_trim_candidate(
    ui: &egui::Ui,
    studio: &mut Studio,
    gesture: &mut TimelineGesture,
    delta_ms: i64,
    trim_start: bool,
) -> u64 {
    let (bypass_snap, ripple) = ui.input(|input| (input.modifiers.shift, input.modifiers.alt));
    gesture.ripple = ripple;
    let snap_threshold = (gesture.source_ms_per_point * 8.0).max(1.0) as u64;
    let playhead_source = studio
        .project
        .as_ref()
        .and_then(|project| project.timeline_position(studio.playhead_ms))
        .filter(|position| position.segment_index == gesture.segment_index)
        .map(|position| position.source_ms);
    let (mut source_floor_ms, mut source_ceiling_ms) =
        studio.project.as_ref().map_or((0, 0), |project| {
            trim_neighbor_source_bounds(&project.segments, gesture.segment_index, trim_start)
        });
    // Growing an edge stops at the neighbour's timeline edge. The empty gap is
    // the only room an ordinary trim may consume; Alt trim moves neighbours.
    if !ripple
        && let Some(project) = studio.project.as_ref()
        && let Some(room_ms) = project.trim_room_ms(gesture.segment_index, trim_start)
        && room_ms != u64::MAX
    {
        let room_source_ms = (room_ms as f64 * gesture.original.effective_speed()).floor() as u64;
        if trim_start {
            source_floor_ms =
                source_floor_ms.max(gesture.original.start_ms.saturating_sub(room_source_ms));
        } else {
            source_ceiling_ms =
                source_ceiling_ms.min(gesture.original.end_ms.saturating_add(room_source_ms));
        }
    }
    let candidate = trim_candidate_bounded(
        &gesture.original,
        trim_start,
        delta_ms,
        playhead_source,
        studio.timeline_snap && !bypass_snap,
        snap_threshold,
        source_floor_ms,
        source_ceiling_ms,
    );
    gesture.candidate.start_ms = candidate.start_ms;
    gesture.candidate.end_ms = candidate.end_ms;
    candidate.preview_source_ms
}

/// Converts pointer movement from the grab point into a source-time delta at the
/// frozen pixels-per-ms. Scroll changes are folded in so the edge keeps tracking
/// the pointer while the viewport auto-pans or when the pointer travels outside
/// the panel. The result is intentionally not clamped; `trim_candidate` enforces
/// the source bounds.
fn trim_pointer_delta_ms(
    pointer_x: f32,
    anchor_x: f32,
    scroll: f32,
    grab_scroll: f32,
    source_ms_per_point: f64,
) -> i64 {
    let points = (pointer_x - anchor_x) as f64 + (scroll - grab_scroll) as f64;
    (points * source_ms_per_point).round() as i64
}

/// Scroll-offset change for one auto-pan frame. Positive offsets move the
/// content left. Speed grows with how far the pointer has been dragged toward
/// the edge and is capped at `AUTO_PAN_MAX_POINTS`; the scale is never touched.
/// A small arming movement from the grab point is required so grabbing an edge
/// handle that sits on the viewport boundary does not pan before the user drags.
fn auto_pan_delta(pointer_x: f32, anchor_x: f32, viewport_left: f32, viewport_right: f32) -> f32 {
    const ARM_POINTS: f32 = 2.0;
    const RAMP_POINTS: f32 = 24.0;
    if viewport_right <= viewport_left {
        return 0.0;
    }
    let left_boundary = viewport_left + AUTO_PAN_MARGIN;
    let right_boundary = viewport_right - AUTO_PAN_MARGIN;
    if pointer_x < left_boundary {
        let past = anchor_x - pointer_x - ARM_POINTS;
        if past > 0.0 {
            -(past / RAMP_POINTS).clamp(0.0, 1.0) * AUTO_PAN_MAX_POINTS
        } else {
            0.0
        }
    } else if pointer_x > right_boundary {
        let past = pointer_x - anchor_x - ARM_POINTS;
        if past > 0.0 {
            (past / RAMP_POINTS).clamp(0.0, 1.0) * AUTO_PAN_MAX_POINTS
        } else {
            0.0
        }
    } else {
        0.0
    }
}

/// One frame of trim source-delta, including edge-hold extension.
#[derive(Clone, Copy, Debug, PartialEq)]
struct TrimFrameDelta {
    delta_ms: i64,
    edge_hold_points: f32,
    frames_in_margin: u32,
}

/// Extra pointer travel earned by one edge-held frame. Zero unless the pointer
/// has dwelt inside the extending edge's margin for [`EDGE_HOLD_ARM_FRAMES`] and
/// the view cannot scroll any further that way. Negative for a head extension,
/// positive for a tail extension, ramped by how deep into or past the margin the
/// pointer sits and capped at [`AUTO_PAN_MAX_POINTS`].
fn edge_hold_step_points(
    pointer_x: f32,
    viewport_left: f32,
    viewport_right: f32,
    extending_left: bool,
    can_scroll: bool,
    frames_in_margin: u32,
) -> f32 {
    if can_scroll || viewport_right <= viewport_left || frames_in_margin < EDGE_HOLD_ARM_FRAMES {
        return 0.0;
    }
    let (depth, sign) = if extending_left {
        ((viewport_left + AUTO_PAN_MARGIN) - pointer_x, -1.0)
    } else {
        (pointer_x - (viewport_right - AUTO_PAN_MARGIN), 1.0)
    };
    if depth <= 0.0 {
        return 0.0;
    }
    sign * (depth / EDGE_HOLD_RAMP_POINTS).clamp(0.0, 1.0) * AUTO_PAN_MAX_POINTS
}

/// Largest edge-hold offset (points) that keeps the dragged edge on its source
/// side of `room_ms` of remaining footage or the neighbouring bound, given the
/// base pointer travel this frame.
fn edge_hold_limit_points(
    extending_left: bool,
    room_ms: u64,
    base_points: f32,
    source_ms_per_point: f64,
) -> f32 {
    let room_points = room_ms as f32 / source_ms_per_point.max(f64::EPSILON) as f32;
    if extending_left {
        -room_points - base_points
    } else {
        room_points - base_points
    }
}

/// Adds one frame of edge-hold travel and clamps the accumulated offset so the
/// edge stops exactly at its bound without drifting past it.
fn accumulate_edge_hold(current: f32, step: f32, extending_left: bool, limit_points: f32) -> f32 {
    if step == 0.0 {
        return current;
    }
    let proposed = current + step;
    if extending_left {
        proposed.clamp(limit_points.min(0.0), 0.0)
    } else {
        proposed.clamp(0.0, limit_points.max(0.0))
    }
}

/// Resolves one trim frame: pointer travel, optional scroll auto-pan travel, and
/// edge-hold extension folded into a source-millisecond delta. The layout that
/// uses this result is the exact commit layout, so no scroll correction follows.
#[allow(clippy::too_many_arguments)]
fn trim_frame_delta(
    pointer_x: f32,
    anchor_x: f32,
    scroll: f32,
    grab_scroll: f32,
    viewport_left: f32,
    viewport_right: f32,
    extending_left: bool,
    can_scroll: bool,
    primary_down: bool,
    edge_points: f32,
    frames_in_margin: u32,
    room_ms: u64,
    source_ms_per_point: f64,
) -> TrimFrameDelta {
    let in_margin = if extending_left {
        pointer_x < viewport_left + AUTO_PAN_MARGIN
    } else {
        pointer_x > viewport_right - AUTO_PAN_MARGIN
    };
    let frames = if primary_down && in_margin {
        frames_in_margin.saturating_add(1)
    } else {
        0
    };
    let step = edge_hold_step_points(
        pointer_x,
        viewport_left,
        viewport_right,
        extending_left,
        can_scroll,
        frames,
    );
    let base_points = (pointer_x - anchor_x) + (scroll - grab_scroll);
    let limit = edge_hold_limit_points(extending_left, room_ms, base_points, source_ms_per_point);
    let edge = accumulate_edge_hold(edge_points, step, extending_left, limit);
    let delta_ms = trim_pointer_delta_ms(
        pointer_x,
        anchor_x,
        scroll,
        grab_scroll,
        source_ms_per_point,
    ) + (edge as f64 * source_ms_per_point).round() as i64;
    TrimFrameDelta {
        delta_ms,
        edge_hold_points: edge,
        frames_in_margin: frames,
    }
}

/// Remaining source footage from the grabbed edge to its hard bound: the end of
/// the source, or the neighbouring section's shared boundary.
fn trim_room_to_bound(
    studio: &Studio,
    segment_index: usize,
    trim_start: bool,
    original: &Segment,
) -> u64 {
    let (floor, ceiling) = studio.project.as_ref().map_or((0, 0), |project| {
        trim_neighbor_source_bounds(&project.segments, segment_index, trim_start)
    });
    if trim_start {
        original.start_ms.saturating_sub(floor)
    } else {
        ceiling.saturating_sub(original.end_ms)
    }
}

/// Extra canvas extent required to drag a trimmed edge back to its source bound.
/// Reserving this room lets a shortened clip be restored even when the timeline
/// scale is retained instead of refitted.
fn trim_restore_extent_ms(
    canvas_extent_ms: u64,
    duration_ms: u64,
    segment: &Segment,
    speed: f64,
    trim_start: bool,
) -> u64 {
    let extra_source_ms = if trim_start {
        segment.start_ms
    } else {
        segment
            .source_duration_ms
            .max(segment.end_ms)
            .saturating_sub(segment.end_ms)
    };
    let extra_timeline_ms = if !speed.is_finite() || speed <= 0.0 {
        0
    } else {
        (extra_source_ms as f64 / speed).round() as u64
    };
    canvas_extent_ms
        .max(duration_ms.saturating_add(extra_timeline_ms))
        .max(1)
}

fn primary_pointer_frame(ui: &egui::Ui) -> PrimaryPointerFrame {
    let mut frame = PrimaryPointerFrame::default();
    if egui::Popup::is_any_open(ui.ctx()) {
        return frame;
    }
    ui.input(|input| {
        frame.latest = input.pointer.latest_pos();
        for event in &input.events {
            match event {
                egui::Event::PointerMoved(position) => frame.latest = Some(*position),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    ..
                } => {
                    frame.latest = Some(*pos);
                    if *pressed {
                        frame.press = Some(*pos);
                    } else {
                        frame.release = Some(*pos);
                    }
                }
                _ => {}
            }
        }
    });
    frame
}

fn preview_trim_edge(
    studio: &mut Studio,
    segment_index: usize,
    source_ms: u64,
    last_preview: &mut Option<Instant>,
) {
    let now = Instant::now();
    if last_preview.is_none_or(|last| now.duration_since(last) >= SOURCE_PREVIEW_INTERVAL) {
        studio.preview_source_edge(segment_index, source_ms);
        *last_preview = Some(now);
    }
}

fn snap_source_time(
    value: u64,
    minimum: u64,
    maximum: u64,
    segment: &Segment,
    playhead_source: Option<u64>,
    enabled: bool,
    threshold_ms: u64,
) -> u64 {
    if !enabled {
        return value.clamp(minimum, maximum);
    }
    let mut candidates = Vec::new();
    if value <= threshold_ms {
        candidates.push(0_u64);
    }
    if segment.source_duration_ms > 0 && segment.source_duration_ms.abs_diff(value) <= threshold_ms
    {
        candidates.push(segment.source_duration_ms);
    }
    if let Some(source) = playhead_source.filter(|source| source.abs_diff(value) <= threshold_ms) {
        candidates.push(source);
    }
    if segment.source_fps.is_finite() && segment.source_fps > 0.0 {
        let frame = (value as f64 * segment.source_fps / 1_000.0).round();
        let frame_ms = (frame * 1_000.0 / segment.source_fps).round();
        if frame_ms.is_finite() && frame_ms >= 0.0 {
            candidates.push(frame_ms as u64);
        }
    }
    candidates
        .into_iter()
        .min_by_key(|candidate| candidate.abs_diff(value))
        .unwrap_or(value)
        .clamp(minimum, maximum)
}

fn commit_gesture(studio: &mut Studio, gesture: TimelineGesture) {
    match gesture.kind {
        GestureKind::TrimStart | GestureKind::TrimEnd => {
            let original_playhead_ms = gesture.original_playhead_ms;
            let Some(project) = &mut studio.project else {
                return;
            };
            let candidate = gesture.candidate.clone();
            match project.trim_segment(
                gesture.segment_index,
                candidate.start_ms,
                candidate.end_ms,
                gesture.ripple,
            ) {
                Ok(()) => {
                    let settled_playhead = project
                        .timeline_map()
                        .spans
                        .into_iter()
                        .find(|span| span.segment_index == gesture.segment_index)
                        .map_or(original_playhead_ms, |span| {
                            if gesture.kind == GestureKind::TrimStart {
                                span.timeline_start_ms
                            } else {
                                span.timeline_end_ms.saturating_sub(1)
                            }
                        });
                    finish_edit(studio, Some(gesture.segment_index), settled_playhead, false);
                }
                Err(error) => {
                    studio.set_playhead(original_playhead_ms);
                    studio.set_error(error);
                }
            }
        }
        GestureKind::Reorder => {
            let index = gesture.segment_index;
            let Some(project) = &mut studio.project else {
                return;
            };
            let target = gesture
                .reorder_target
                .min(project.segments.len().saturating_sub(1));
            if target != index {
                match project.reorder_segment(index, target) {
                    Ok(()) => finish_edit(studio, Some(target), 0, true),
                    Err(error) => studio.set_error(error),
                }
            } else if gesture.move_shift_ms != 0 {
                // A body drag that stayed between its neighbours slides the
                // clip through the free space instead of reordering it.
                match project.move_segment_in_time(index, gesture.move_shift_ms) {
                    Ok(true) => {
                        let playhead = studio.playhead_ms;
                        finish_edit(studio, Some(index), playhead, false);
                    }
                    Ok(false) => {}
                    Err(error) => studio.set_error(error),
                }
            }
        }
    }
}

fn same_source_path(left: &std::path::Path, right: &std::path::Path) -> bool {
    left.to_string_lossy()
        .replace('/', "\\")
        .eq_ignore_ascii_case(&right.to_string_lossy().replace('/', "\\"))
}

fn same_source_section_count(segments: &[Segment], index: usize) -> usize {
    let Some(segment) = segments.get(index) else {
        return 0;
    };
    segments
        .iter()
        .filter(|section| same_source_path(&section.path, &segment.path))
        .count()
}

fn can_reset_timeline_trim(segments: &[Segment], index: usize) -> bool {
    let Some(segment) = segments.get(index) else {
        return false;
    };
    same_source_section_count(segments, index) == 1
        && segment.source_duration_ms > 0
        && (segment.start_ms != 0 || segment.end_ms != segment.source_duration_ms)
}

fn apply_action(studio: &mut Studio, action: TimelineAction) {
    match action {
        TimelineAction::Split => {
            studio.split_at_playhead();
        }
        TimelineAction::Duplicate => {
            let Some(project) = &mut studio.project else {
                return;
            };
            let Some(index) = studio.selected_segment else {
                return;
            };
            match project.duplicate_segment(index) {
                Ok(index) => finish_edit(studio, Some(index), 0, true),
                Err(error) => studio.set_error(error),
            }
        }
        TimelineAction::ResetTrim => {
            let Some(index) = studio.selected_segment else {
                return;
            };
            let Some((same_source_sections, source_end)) =
                studio.project.as_ref().and_then(|project| {
                    let segment = project.segments.get(index)?;
                    Some((
                        same_source_section_count(&project.segments, index),
                        segment.source_duration_ms,
                    ))
                })
            else {
                return;
            };
            if same_source_sections > 1 {
                studio.status =
                    "Reset trim is unavailable while this recording has multiple timeline sections."
                        .to_owned();
                return;
            }
            if source_end == 0 {
                studio.set_error(
                    "The source duration is unavailable, so the full trim cannot be restored.",
                );
                return;
            }
            let Some(project) = &mut studio.project else {
                return;
            };
            match project.trim_segment(index, 0, source_end, false) {
                Ok(()) => finish_edit(studio, Some(index), 0, true),
                Err(error) => studio.set_error(error),
            }
        }
        TimelineAction::RippleDelete => {
            studio.ripple_delete_selected_segment();
        }
    }
}

fn finish_edit(
    studio: &mut Studio,
    selected: Option<usize>,
    preferred_playhead_ms: u64,
    jump_to_selected: bool,
) {
    let selected = selected.filter(|index| {
        studio
            .project
            .as_ref()
            .is_some_and(|project| *index < project.segments.len())
    });
    if let Some(index) = selected {
        studio.select_timeline_segment(index, false);
    } else {
        studio.selected_segment = None;
    }
    let target = if jump_to_selected {
        studio
            .project
            .as_ref()
            .zip(studio.selected_segment)
            .and_then(|(project, index)| {
                project
                    .timeline_map()
                    .spans
                    .into_iter()
                    .find(|span| span.segment_index == index)
                    .map(|span| span.timeline_start_ms)
            })
            .unwrap_or(0)
    } else {
        preferred_playhead_ms
    };
    studio.set_playhead(target);
    studio.save_editor_now();
}

/// Dispatches a right-click menu by the kind of timeline item that was hit.
///
/// R5-SELECT owns this dispatcher; R5-EMBED builds the embedded-audio menu and
/// R5-EXTAUDIO builds the audio-clip menu. Text and Blur keep their existing
/// `timing_context_menu` (opened from the effect block itself).
fn timeline_context_menu(ui: &mut egui::Ui, studio: &mut Studio, item: TimelineItem) {
    if !studio.timeline_item_selected(item) {
        studio.select_timeline_item(item, false);
    }
    match item {
        TimelineItem::Video { segment } => video_context_menu(ui, studio, segment),
        TimelineItem::EmbeddedAudio { segment, track_id } => {
            super::audio::embedded_audio_menu(ui, studio, segment, track_id);
        }
        TimelineItem::AudioClip { id } => {
            super::timeline_audio_clips::audio_clip_menu(ui, studio, id);
        }
        TimelineItem::Text { .. } | TimelineItem::Blur { .. } => {}
    }
}

fn video_context_menu(ui: &mut egui::Ui, studio: &mut Studio, index: usize) {
    if !studio.timeline_segment_selected(index) {
        studio.select_timeline_segment(index, false);
    }
    let (can_undo, can_redo) = studio.project.as_ref().map_or((false, false), |project| {
        (project.can_undo(), project.can_redo())
    });
    let undo = ui
        .add_enabled_ui(can_undo, |ui| {
            theme::menu_item(ui, Some(icons::ARROW_COUNTER_CLOCKWISE), "Undo", None)
        })
        .inner;
    if undo.clicked() {
        studio.change_history(false);
        ui.close();
    }
    let redo = ui
        .add_enabled_ui(can_redo, |ui| {
            theme::menu_item(ui, Some(icons::ARROW_CLOCKWISE), "Redo", None)
        })
        .inner;
    if redo.clicked() {
        studio.change_history(true);
        ui.close();
    }
    theme::divider(ui);
    if theme::menu_item(ui, Some(icons::SCISSORS), "Split at playhead", Some("S")).clicked() {
        apply_action(studio, TimelineAction::Split);
        ui.close();
    }
    if theme::menu_item(ui, Some(icons::COPY), "Duplicate clip", None).clicked() {
        apply_action(studio, TimelineAction::Duplicate);
        ui.close();
    }
    if let Some(current_speed) = studio
        .project
        .as_ref()
        .and_then(|project| project.segments.get(index))
        .map(|segment| segment.speed)
    {
        ui.menu_button(format!("Speed · {}", format_speed(current_speed)), |ui| {
            for preset in SPEED_PRESETS {
                let selected = (current_speed - preset).abs() < 1e-6;
                if theme::menu_item(
                    ui,
                    selected.then_some(icons::CHECK),
                    &format_speed(preset),
                    None,
                )
                .clicked()
                {
                    if let Err(error) = studio.apply_segment_speed(index, preset) {
                        studio.set_error(error);
                    }
                    ui.close();
                }
            }
        });
    }
    ui.menu_button("Join clips", |ui| {
        let clip_count = studio
            .project
            .as_ref()
            .map_or(0, |project| project.segments.len());
        let join_selected = ui
            .add_enabled_ui(studio.can_join_selected_segments(), |ui| {
                theme::menu_item(ui, Some(icons::LINK), "Join selected clips", None)
            })
            .inner;
        let join_selected = match studio.join_selected_unavailable_reason() {
            Some(reason) => join_selected.on_disabled_hover_text(reason),
            None => join_selected
                .on_hover_text("Remove compatible cuts between the selected or neighbouring clips"),
        };
        if join_selected.clicked() {
            studio.join_selected_segments();
            ui.close();
        }
        let previous = ui
            .add_enabled_ui(index > 0 && index < clip_count, |ui| {
                theme::menu_item(ui, Some(icons::ARROW_LEFT), "Join with previous clip", None)
            })
            .inner
            .on_hover_text("Remove the cut before this clip when the source is continuous");
        if previous.clicked() {
            studio.join_timeline_cut(index - 1);
            ui.close();
        }
        let next = ui
            .add_enabled_ui(index.saturating_add(1) < clip_count, |ui| {
                theme::menu_item(ui, Some(icons::ARROW_RIGHT), "Join with next clip", None)
            })
            .inner
            .on_hover_text("Remove the cut after this clip when the source is continuous");
        if next.clicked() {
            studio.join_timeline_cut(index);
            ui.close();
        }
        if let Some(removed_ms) = studio.restore_join_removed_footage_ms() {
            let restore = theme::menu_item(
                ui,
                Some(icons::ARROW_U_UP_LEFT),
                &format!(
                    "Join and restore removed footage ({})",
                    format_duration(removed_ms)
                ),
                None,
            )
            .on_hover_text(
                "Restores exactly the source range an earlier trim removed, then joins the clips",
            );
            if restore.clicked() {
                studio.join_selected_restoring_removed_footage();
                ui.close();
            }
        }
    });
    let can_reset = studio
        .project
        .as_ref()
        .is_some_and(|project| can_reset_timeline_trim(&project.segments, index));
    let reset = ui
        .add_enabled_ui(can_reset, |ui| {
            theme::menu_item(ui, Some(icons::ARROW_U_UP_LEFT), "Reset trim", None)
        })
        .inner;
    let reset = if can_reset {
        reset.on_hover_text("Restore the full source range for this clip")
    } else {
        reset.on_disabled_hover_text(
            "Reset trim is unavailable while this recording has multiple timeline sections.",
        )
    };
    if reset.clicked() {
        apply_action(studio, TimelineAction::ResetTrim);
        ui.close();
    }
    if theme::menu_item_danger(ui, Some(icons::TRASH), "Delete (leave gap)").clicked() {
        studio.delete_timeline_selection();
        ui.close();
    }
    if theme::menu_item(
        ui,
        Some(icons::ARROW_LINE_LEFT),
        "Ripple delete",
        Some("Shift+Del"),
    )
    .clicked()
    {
        apply_action(studio, TimelineAction::RippleDelete);
        ui.close();
    }
    let mute_state = studio
        .project
        .as_ref()
        .and_then(|project| project.segments.get(index))
        .filter(|segment| !segment.audio_tracks.is_empty())
        .map(|segment| segment.audio_tracks.iter().all(|track| track.muted));
    if let Some(all_muted) = mute_state
        && theme::menu_item(
            ui,
            Some(if all_muted {
                icons::SPEAKER_HIGH
            } else {
                icons::SPEAKER_SLASH
            }),
            if all_muted {
                "Unmute clip audio"
            } else {
                "Mute clip audio"
            },
            None,
        )
        .clicked()
    {
        toggle_clip_audio_mute(studio, index, !all_muted);
        ui.close();
    }
    theme::divider(ui);
    if theme::menu_item(ui, Some(icons::WAVEFORM), "Audio tools", None).clicked() {
        super::select_editor_tool(ui, EditorTool::Audio);
        ui.close();
    }
    if theme::menu_item(ui, Some(icons::TEXT_T), "Text tools", None).clicked() {
        super::select_editor_tool(ui, EditorTool::Text);
        ui.close();
    }
    if theme::menu_item(ui, Some(icons::DROP), "Blur tools", None).clicked() {
        super::select_editor_tool(ui, EditorTool::Blur);
        ui.close();
    }
}

fn toggle_clip_audio_mute(studio: &mut Studio, index: usize, muted: bool) {
    let Some(project) = &mut studio.project else {
        return;
    };
    match project.edit_segment(index, |segment| {
        for track in &mut segment.audio_tracks {
            track.muted = muted;
        }
        Ok(())
    }) {
        Ok(()) => {
            studio.refresh_live_audio();
            studio.save_editor_now();
        }
        Err(error) => studio.set_error(error),
    }
}

fn reorder_target(
    rect: egui::Rect,
    duration: u64,
    map: &noisetoggle_clip_studio::project::TimelineMap,
    source: &noisetoggle_clip_studio::project::TimelineSpan,
    pointer_x: f32,
) -> usize {
    let mut target = 0_usize;
    for span in &map.spans {
        if span.segment_index == source.segment_index {
            continue;
        }
        let center = (timeline_x(rect, span.timeline_start_ms, duration)
            + timeline_x(rect, span.timeline_end_ms, duration))
            * 0.5;
        if pointer_x > center {
            target += 1;
        }
    }
    target.min(map.spans.len().saturating_sub(1))
}

/// Snap distance for a dragged clip body, in points (pixels).
const MOVE_SNAP_POINTS: f64 = 8.0;

/// Converts body-drag pointer travel into the gap shift to commit.
///
/// The gesture freezes its pixels-per-millisecond ratio at drag start, so the
/// mapping stays stable while the project duration changes.
#[allow(clippy::too_many_arguments)]
fn move_shift_for_pointer(
    segments: &[Segment],
    index: usize,
    span: &noisetoggle_clip_studio::project::TimelineSpan,
    delta_points: f32,
    pixels_per_ms: f64,
    playhead_ms: u64,
    map: &noisetoggle_clip_studio::project::TimelineMap,
    snap: bool,
    allow_move: bool,
) -> i64 {
    if !allow_move {
        return 0;
    }
    let scale = pixels_per_ms.max(1.0e-9);
    let raw_delta_ms = (delta_points as f64 / scale).round() as i64;
    let snap_threshold_ms = (MOVE_SNAP_POINTS / scale).ceil() as u64;
    let anchors = move_snap_anchors(map, index, playhead_ms);
    plan_move_shift(
        segments,
        index,
        span.timeline_start_ms,
        span.timeline_duration_ms(),
        raw_delta_ms,
        &anchors,
        snap,
        snap_threshold_ms,
    )
}

/// Anchors a moved clip's edges may snap to: every other section's timeline
/// edges, the playhead, and the timeline start.
fn move_snap_anchors(
    map: &noisetoggle_clip_studio::project::TimelineMap,
    index: usize,
    playhead_ms: u64,
) -> Vec<u64> {
    let mut anchors = Vec::with_capacity(map.spans.len() * 2 + 2);
    anchors.push(0);
    anchors.push(playhead_ms);
    for span in &map.spans {
        if span.segment_index == index {
            continue;
        }
        anchors.push(span.timeline_start_ms);
        anchors.push(span.timeline_end_ms);
    }
    anchors
}

/// Snap and clamp maths for moving one section through free timeline space.
///
/// `raw_delta_ms` is unsnapped pointer travel. With snapping enabled the moved
/// clip's start or end snaps to the nearest anchor within `snap_threshold_ms`;
/// the shift is then clamped to the free space the project allows: the clip's
/// own leading gap on the left and the following section's leading gap on the
/// right. The last section has unlimited room on the right, where trailing
/// empty space extends the project.
#[allow(clippy::too_many_arguments)]
fn plan_move_shift(
    segments: &[Segment],
    index: usize,
    span_start_ms: u64,
    span_duration_ms: u64,
    raw_delta_ms: i64,
    anchors_ms: &[u64],
    snap: bool,
    snap_threshold_ms: u64,
) -> i64 {
    let Some(segment) = segments.get(index) else {
        return 0;
    };
    let minimum = -(segment.gap_before_ms as i64);
    let maximum = segments
        .get(index + 1)
        .map_or(i64::MAX, |next| next.gap_before_ms as i64);
    let mut shift = raw_delta_ms;
    if snap {
        let candidate_start = span_start_ms as i64 + raw_delta_ms;
        let candidate_end = candidate_start.saturating_add(span_duration_ms as i64);
        let mut best: Option<(u64, i64)> = None;
        for anchor in anchors_ms.iter().copied() {
            for edge in [candidate_start, candidate_end] {
                let correction = anchor as i64 - edge;
                let distance = correction.unsigned_abs();
                if distance <= snap_threshold_ms
                    && best.is_none_or(|(best_distance, _)| distance < best_distance)
                {
                    best = Some((distance, correction));
                }
            }
        }
        if let Some((_, correction)) = best {
            shift = raw_delta_ms.saturating_add(correction);
        }
    }
    shift.clamp(minimum, maximum)
}

fn scrub_target(
    rect: &egui::Rect,
    duration: u64,
    map: &noisetoggle_clip_studio::project::TimelineMap,
    segments: &[Segment],
    pointer_x: f32,
    snap: bool,
) -> u64 {
    let mut target = x_to_ms(*rect, duration, pointer_x);
    if !snap {
        return target;
    }
    let threshold = (duration as f32 * 8.0 / rect.width().max(1.0)).max(1.0) as u64;
    let mut snapped_to_cut = false;
    for span in &map.spans {
        for boundary in [span.timeline_start_ms, span.timeline_end_ms] {
            if target.abs_diff(boundary) <= threshold {
                target = boundary;
                snapped_to_cut = true;
            }
        }
    }
    if !snapped_to_cut
        && let Some(position) = map.timeline_to_source(target)
        && let Some(span) = map
            .spans
            .iter()
            .find(|span| span.segment_index == position.segment_index)
        && let Some(segment) = segments.get(position.segment_index)
        && segment.source_fps.is_finite()
        && segment.source_fps > 0.0
    {
        let local = target.saturating_sub(span.timeline_start_ms);
        target = span
            .timeline_start_ms
            .saturating_add(snap_timeline_to_source_frame(
                local,
                span.speed,
                segment.source_fps,
                span.timeline_duration_ms(),
            ));
    }
    target.min(duration)
}

fn snap_timeline_to_source_frame(
    local_timeline_ms: u64,
    speed: f64,
    fps: f64,
    maximum_local_timeline_ms: u64,
) -> u64 {
    let speed = speed.max(0.001);
    let source_ms = local_timeline_ms as f64 * speed;
    let frame = (source_ms * fps / 1_000.0).round();
    let source_frame_ms = frame * 1_000.0 / fps;
    let snapped_local_ms = (source_frame_ms / speed).round();
    if snapped_local_ms.is_finite() && snapped_local_ms >= 0.0 {
        (snapped_local_ms as u64).min(maximum_local_timeline_ms)
    } else {
        0
    }
}

fn timeline_x(rect: egui::Rect, time_ms: u64, duration: u64) -> f32 {
    if duration == 0 {
        rect.left()
    } else {
        rect.left() + rect.width() * time_ms.min(duration) as f32 / duration as f32
    }
}

fn x_to_ms(rect: egui::Rect, duration: u64, x: f32) -> u64 {
    let fraction = ((x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0);
    (duration as f32 * fraction) as u64
}

fn ruler_step(duration: u64, width: f32) -> u64 {
    const STEPS_MS: &[u64] = &[
        100, 200, 500, 1_000, 2_000, 5_000, 10_000, 15_000, 30_000, 60_000, 120_000, 300_000,
        600_000, 1_800_000, 3_600_000,
    ];
    let target = duration as f32 * 132.0 / width.max(1.0);
    STEPS_MS
        .iter()
        .copied()
        .find(|step| *step as f32 >= target)
        .unwrap_or(3_600_000)
}

fn ruler_label(milliseconds: u64, step: u64) -> String {
    let total_seconds = milliseconds / 1_000;
    let hours = total_seconds / 3_600;
    let minutes = (total_seconds % 3_600) / 60;
    let seconds = total_seconds % 60;
    if step < 1_000 {
        let millis = milliseconds % 1_000;
        if hours > 0 {
            format!("{hours}:{minutes:02}:{seconds:02}.{millis:03}")
        } else {
            format!("{minutes}:{seconds:02}.{millis:03}")
        }
    } else if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn timecode(milliseconds: u64) -> String {
    let hours = milliseconds / 3_600_000;
    let minutes = (milliseconds % 3_600_000) / 60_000;
    let seconds = (milliseconds % 60_000) / 1_000;
    let millis = milliseconds % 1_000;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}.{millis:03}")
    } else {
        format!("{minutes}:{seconds:02}.{millis:03}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use noisetoggle_clip_studio::project::{Project, TimelineMap, TimelineSpan};
    use std::path::PathBuf;

    fn segment(fps: f64) -> Segment {
        let mut segment = Segment::full(PathBuf::from("fixture.mp4"), 10_000);
        segment.source_fps = fps;
        segment
    }

    #[test]
    fn speed_badge_only_appears_for_non_unit_speeds() {
        assert_eq!(speed_badge(1.0), None);
        assert_eq!(speed_badge(2.0).as_deref(), Some("2x"));
        assert_eq!(speed_badge(0.5).as_deref(), Some("0.5x"));
        assert_eq!(speed_badge(1.25).as_deref(), Some("1.25x"));
        assert_eq!(speed_badge(4.0).as_deref(), Some("4x"));
    }

    #[test]
    fn trim_snap_prefers_playhead_inside_frame_threshold() {
        let segment = segment(30.0);
        assert_eq!(
            snap_source_time(1_016, 0, 10_000, &segment, None, true, 8),
            1_000
        );
        assert_eq!(
            snap_source_time(1_016, 0, 10_000, &segment, Some(1_014), true, 8),
            1_014
        );
        assert_eq!(
            snap_source_time(1_016, 0, 10_000, &segment, None, false, 8),
            1_016
        );
    }

    #[test]
    fn reorder_drop_uses_final_index_after_removal() {
        let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(300.0, 80.0));
        let map = TimelineMap {
            duration_ms: 3_000,
            spans: vec![
                TimelineSpan {
                    segment_index: 0,
                    timeline_start_ms: 0,
                    timeline_end_ms: 1_000,
                    source_start_ms: 0,
                    source_end_ms: 1_000,
                    source_duration_ms: 1_000,
                    speed: 1.0,
                },
                TimelineSpan {
                    segment_index: 1,
                    timeline_start_ms: 1_000,
                    timeline_end_ms: 2_500,
                    source_start_ms: 0,
                    source_end_ms: 1_500,
                    source_duration_ms: 1_500,
                    speed: 1.0,
                },
                TimelineSpan {
                    segment_index: 2,
                    timeline_start_ms: 2_500,
                    timeline_end_ms: 3_000,
                    source_start_ms: 0,
                    source_end_ms: 500,
                    source_duration_ms: 500,
                    speed: 1.0,
                },
            ],
        };

        assert_eq!(reorder_target(rect, 3_000, &map, &map.spans[0], 10.0), 0);
        assert_eq!(reorder_target(rect, 3_000, &map, &map.spans[0], 200.0), 1);
        assert_eq!(reorder_target(rect, 3_000, &map, &map.spans[0], 290.0), 2);
    }

    #[test]
    fn collapsed_waveform_span_mapping_matches_clip_positions() {
        let timeline = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1_000.0, 80.0));
        let span = |start: u64, end: u64| TimelineSpan {
            segment_index: 0,
            timeline_start_ms: start,
            timeline_end_ms: end,
            source_start_ms: start,
            source_end_ms: end,
            source_duration_ms: end.saturating_sub(start),
            speed: 1.0,
        };
        // A leading gap has no span, so the collapsed row draws nothing there.
        let (left, right) = span_x_range(timeline, 10_000, &span(1_000, 2_500)).unwrap();
        assert!((left - 100.0).abs() < 0.01);
        assert!((right - 250.0).abs() < 0.01);
        // A later, independent clip keeps its absolute position (gap between).
        let (left, right) = span_x_range(timeline, 10_000, &span(3_000, 4_000)).unwrap();
        assert!((left - 300.0).abs() < 0.01);
        assert!((right - 400.0).abs() < 0.01);
        // Degenerate spans and empty timeline space produce no waveform rect.
        assert!(span_x_range(timeline, 10_000, &span(2_500, 2_500)).is_none());
        assert!(span_x_range(timeline, 0, &span(0, 1_000)).is_none());
    }

    /// Two sections with 300 ms of free space after the first one.
    fn project_with_free_space() -> Project {
        let mut project = Project::new(PathBuf::from("move.mp4"), 2_000);
        project.split_at_timeline_ms(1_000).unwrap();
        project.segments[1].gap_before_ms = 300;
        project
    }

    #[test]
    fn move_gesture_geometry_freezes_the_live_pixels_per_millisecond() {
        let gesture = new_move_gesture(0, 0.0, 800.0, 10_000, &segment(30.0), 0);
        assert!((gesture.geometry.pixels_per_ms - 0.08).abs() < 1.0e-12);
        // The content canvas must equal the viewport width at drag start, not
        // duration^2 / width (the old inverted ratio).
        assert!((gesture.geometry.content_width() - 800.0).abs() < 0.01);
        assert_eq!(gesture.kind, GestureKind::Reorder);
        assert_eq!(gesture.move_shift_ms, 0);
    }

    #[test]
    fn move_snap_aligns_dragged_edges_to_neighbour_edges_and_the_playhead() {
        let project = project_with_free_space();
        let segments = project.segments.clone();
        let map = project.timeline_map();
        assert_eq!(map.spans[1].timeline_start_ms, 1_300);

        // Dragging the first clip right by 280 ms puts its tail 20 ms short of
        // the next clip's start; snapping closes that 20 ms.
        let anchors = move_snap_anchors(&map, 0, 9_000);
        assert!(anchors.contains(&1_300));
        assert_eq!(
            plan_move_shift(&segments, 0, 0, 1_000, 280, &anchors, true, 30),
            300
        );
        // Without snapping, or outside the threshold, the raw shift stands.
        assert_eq!(
            plan_move_shift(&segments, 0, 0, 1_000, 280, &anchors, false, 30),
            280
        );
        assert_eq!(
            plan_move_shift(&segments, 0, 0, 1_000, 280, &anchors, true, 10),
            280
        );

        // The playhead is an anchor too: a clip head 20 ms from it snaps onto it.
        let anchors = move_snap_anchors(&map, 1, 1_600);
        assert_eq!(
            plan_move_shift(&segments, 1, 1_300, 1_000, 280, &anchors, true, 30),
            300
        );
    }

    #[test]
    fn move_shift_clamps_to_the_free_space_either_side() {
        let project = project_with_free_space();
        let segments = project.segments.clone();

        // First section: no room before, 300 ms after.
        assert_eq!(
            plan_move_shift(&segments, 0, 0, 1_000, -5_000, &[], false, 0),
            0
        );
        assert_eq!(
            plan_move_shift(&segments, 0, 0, 1_000, 5_000, &[], false, 0),
            300
        );

        // Last section: room before is its own gap, trailing space is unlimited.
        assert_eq!(
            plan_move_shift(&segments, 1, 1_300, 1_000, -5_000, &[], false, 0),
            -300
        );
        assert_eq!(
            plan_move_shift(&segments, 1, 1_300, 1_000, 5_000, &[], false, 0),
            5_000
        );
    }

    #[test]
    fn move_preview_trades_the_gap_with_the_next_section_only() {
        let project = project_with_free_space();
        let map = project.timeline_map();
        let mut gesture = new_move_gesture(0, 0.0, 1_000.0, map.duration_ms, &segment(30.0), 0);
        gesture.move_shift_ms = 250;

        let preview = trim_preview_map(&map, &project.segments, Some(&gesture));
        assert_eq!(preview.spans[0].timeline_start_ms, 250);
        assert_eq!(preview.spans[0].timeline_end_ms, 1_250);
        // The neighbour keeps its absolute position and the duration is stable.
        assert_eq!(preview.spans[1].timeline_start_ms, 1_300);
        assert_eq!(preview.duration_ms, map.duration_ms);
        // No shift means the original map is returned untouched.
        gesture.move_shift_ms = 0;
        assert_eq!(
            trim_preview_map(&map, &project.segments, Some(&gesture)),
            map
        );
    }

    #[test]
    fn zooming_out_shows_about_four_project_lengths_and_fit_stays_exact() {
        let viewport = 1_000.0_f32;
        let duration = 60_000_u64;
        let fit_scale = viewport as f64 / duration as f64;
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(viewport, 80.0));

        // Fit (zoom 1.0): the project fills the viewport exactly.
        assert_eq!(TIMELINE_MIN_ZOOM, 0.25);
        assert_eq!(TIMELINE_FIT_ZOOM, 1.0);
        assert_eq!(
            visible_timeline_duration(viewport, viewport, fit_scale, duration),
            duration
        );
        assert_eq!(timeline_x(rect, duration, duration), viewport);

        // Zoom 0.25: the canvas stays viewport-wide and shows 4x the project;
        // the project end sits a quarter of the way across it.
        let scale = fit_scale * f64::from(TIMELINE_MIN_ZOOM);
        let content_width = (duration as f64 * scale) as f32;
        let view_duration = visible_timeline_duration(viewport, content_width, scale, duration);
        assert_eq!(view_duration, duration * 4);
        let project_end_x = timeline_x(rect, duration, view_duration);
        assert!((project_end_x - viewport * 0.25).abs() < 0.5);
        // Pointer-to-time mapping is exact inside the project.
        assert_eq!(x_to_ms(rect, view_duration, project_end_x), duration);
        assert_eq!(
            timeline_x(rect, duration / 2, view_duration),
            viewport * 0.125
        );

        // Zoomed in, the visible span is still the project mapped over a wider
        // scrollable canvas (historical behaviour).
        let zoom_in = fit_scale * 2.0;
        let wide_content = (duration as f64 * zoom_in) as f32;
        assert_eq!(
            visible_timeline_duration(wide_content, wide_content, zoom_in, duration),
            duration
        );
    }

    #[test]
    fn trim_hits_cover_captured_pointer_positions() {
        let clip = egui::Rect::from_min_max(egui::pos2(17.0, 680.0), egui::pos2(1223.0, 774.0));
        let hits = trim_hit_rects(clip);
        assert!(hits.start.contains(egui::pos2(16.0, 715.0)));
        assert!(hits.start.contains(egui::pos2(22.0, 733.0)));
        assert!(hits.end.contains(egui::pos2(1226.0, 733.0)));
        assert!(!hits.body.contains(egui::pos2(22.0, 733.0)));
    }

    #[test]
    fn scrub_snap_keeps_non_frame_aligned_cut() {
        let mut project = Project::new(PathBuf::from("one.mp4"), 1_017);
        let close = segment(30.0);
        project.append_existing_segment(close).unwrap();
        project.segments[1].end_ms = 1_000;
        project.segments[1].source_duration_ms = 1_000;
        let map = project.timeline_map();
        let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(300.0, 80.0));
        let pointer = timeline_x(rect, map.spans[0].timeline_end_ms, map.duration_ms);

        assert_eq!(
            scrub_target(
                &rect,
                map.duration_ms,
                &map,
                &project.segments,
                pointer,
                true,
            ),
            map.spans[0].timeline_end_ms
        );
    }

    #[test]
    fn scrub_snap_uses_source_frames_at_changed_speed() {
        let mut project = Project::new(PathBuf::from("slow.mp4"), 10_000);
        project.segments[0].source_fps = 30.0;
        project.set_segment_speed(0, 0.5).unwrap();
        let map = project.timeline_map();
        let rect = egui::Rect::from_min_max(
            egui::pos2(0.0, 0.0),
            egui::pos2(map.duration_ms as f32, 80.0),
        );

        assert_eq!(
            scrub_target(
                &rect,
                map.duration_ms,
                &map,
                &project.segments,
                2_020.0,
                true,
            ),
            2_000
        );
    }

    #[test]
    fn playhead_stem_hit_is_narrow_and_spans_the_tracks() {
        let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(500.0, 220.0));
        let hit = playhead_hit_rect(rect, 250.0);
        assert!(hit.contains(egui::pos2(246.0, 10.0)));
        assert!(hit.contains(egui::pos2(254.0, 210.0)));
        assert!(!hit.contains(egui::pos2(240.0, 110.0)));
        assert!((hit.height() - rect.height()).abs() < f32::EPSILON);
    }

    #[test]
    fn scrub_pointer_preserves_grab_offset_and_clamps_to_timeline() {
        let rect = egui::Rect::from_min_max(egui::pos2(20.0, 0.0), egui::pos2(1_020.0, 200.0));
        assert!((scrub_pointer_x(&rect, 500.0, 8.0) - 492.0).abs() < f32::EPSILON);
        assert!((scrub_pointer_x(&rect, 10.0, 8.0) - rect.left()).abs() < f32::EPSILON);
        assert!((scrub_pointer_x(&rect, 1_100.0, 8.0) - rect.right()).abs() < f32::EPSILON);
    }

    #[test]
    fn nearest_trim_edge_prefers_the_clip_under_the_pointer_at_a_cut() {
        let hits = [
            TrimPressHit {
                segment_index: 0,
                side: TrimSide::End,
                edge_x: 100.0,
            },
            TrimPressHit {
                segment_index: 1,
                side: TrimSide::Start,
                edge_x: 100.0,
            },
        ];
        let left = nearest_trim_hit(&hits, 99.0).unwrap();
        assert_eq!(left.segment_index, 0);
        assert_eq!(left.side, TrimSide::End);
        let right = nearest_trim_hit(&hits, 101.0).unwrap();
        assert_eq!(right.segment_index, 1);
        assert_eq!(right.side, TrimSide::Start);
        assert_eq!(nearest_trim_hit(&hits, 100.0).unwrap().segment_index, 0);
    }

    #[test]
    fn zoom_keeps_pointer_and_playhead_at_the_same_screen_position() {
        let pointer_offset = zoom_anchored_scroll_offset(ZoomAnchor {
            viewport_width: 500.0,
            previous_scale: 0.5,
            scale: 1.0,
            duration_ms: 1_000,
            current_scroll: 100.0,
            pointer_x: Some(250.0),
            playhead_ms: 0,
            new_content_width: 1_000.0,
        });
        assert!((pointer_offset - 450.0).abs() < 0.01);

        let playhead_offset = zoom_anchored_scroll_offset(ZoomAnchor {
            viewport_width: 500.0,
            previous_scale: 0.5,
            scale: 1.0,
            duration_ms: 1_000,
            current_scroll: 100.0,
            pointer_x: None,
            playhead_ms: 750,
            new_content_width: 1_000.0,
        });
        assert!((playhead_offset - 475.0).abs() < 0.01);
    }

    #[test]
    fn duration_changes_keep_scale_and_scroll_extent_until_reset() {
        let scale = resolve_timeline_scale(1_000.0, 10_000, 1.0, Some(1.0), Some(0.1), false);
        assert!((scale - 0.1).abs() < 1.0e-9);

        let zoomed = resolve_timeline_scale(1_000.0, 10_000, 2.0, Some(1.0), Some(0.1), false);
        assert!((zoomed - 0.2).abs() < 1.0e-9);

        let fit = resolve_timeline_scale(1_000.0, 5_000, 1.0, Some(2.0), Some(0.2), true);
        assert!((fit - 0.2).abs() < 1.0e-9);
        // A viewport resize (reset) refits the scale to the new width while
        // keeping the same zoom factor; it does not keep the old width's scale.
        let refit = resolve_timeline_scale(2_000.0, 10_000, 1.0, Some(1.0), Some(0.05), true);
        assert!((refit - 0.2).abs() < 1.0e-9);
        let refit_zoomed =
            resolve_timeline_scale(2_000.0, 10_000, 2.0, Some(2.0), Some(0.05), true);
        assert!((refit_zoomed - 0.4).abs() < 1.0e-9);
        assert_eq!(retained_scroll_extent(Some(10_000), 6_000, false), 10_000);
        assert_eq!(retained_scroll_extent(Some(10_000), 6_000, true), 6_000);
    }

    #[test]
    fn frozen_geometry_keeps_the_trim_edge_x_when_duration_changes() {
        let geometry = TimelineViewGeometry {
            duration_ms: 10_000,
            pixels_per_ms: 0.1,
        };
        let rect = egui::Rect::from_min_size(
            egui::pos2(20.0, 0.0),
            Vec2::new(geometry.content_width(), 160.0),
        );
        let edge_before = timeline_x(rect, 7_500, geometry.duration_ms);
        let shorter_rect = egui::Rect::from_min_size(rect.min, Vec2::new(600.0, rect.height()));
        let live_edge_after = timeline_x(shorter_rect, 6_500, 6_000);
        let frozen_edge_after = timeline_x(rect, 7_500, geometry.duration_ms);
        assert!((live_edge_after - edge_before).abs() > 1.0);
        assert!((frozen_edge_after - edge_before).abs() < 0.01);
    }

    #[test]
    fn trim_preview_leaves_a_gap_and_ripples_only_with_alt() {
        let mut project =
            noisetoggle_clip_studio::project::Project::new(PathBuf::from("wardogs.mp4"), 10_000);
        project.split_at_timeline_ms(4_000).unwrap();
        let map = project.timeline_map();
        assert_eq!(map.spans[1].timeline_start_ms, 4_000);
        let first = project.segments[0].clone();
        let geometry = TrimGestureGeometry {
            total_duration_ms: 10_000,
            speed: 1.0,
            width: 1_000.0,
            original_playhead_ms: 0,
        };

        // Ordinary tail trim: the neighbour stays at 4 s and a gap appears.
        let mut tail = new_trim_gesture(0, GestureKind::TrimEnd, 400.0, geometry, &first);
        tail.candidate.end_ms -= 1_000;
        let preview = trim_preview_map(&map, &project.segments, Some(&tail));
        assert_eq!(preview.spans[0].timeline_end_ms, 3_000);
        assert_eq!(preview.spans[0].source_end_ms, 3_000);
        assert_eq!(preview.spans[1].timeline_start_ms, 4_000);
        assert_eq!(preview.spans[1].timeline_end_ms, 10_000);
        assert_eq!(preview.duration_ms, 10_000);
        assert_eq!(preview.gap_at(3_500), Some((3_000, 4_000)));

        // Alt ripples: the neighbour closes up exactly like the old model.
        tail.ripple = true;
        let preview = trim_preview_map(&map, &project.segments, Some(&tail));
        assert_eq!(preview.spans[1].timeline_start_ms, 3_000);
        assert_eq!(preview.spans[1].timeline_end_ms, 9_000);
        assert_eq!(preview.duration_ms, 9_000);
        assert!(preview.gap_at(3_500).is_none());

        // Extending the second section's head consumes the gap created by the
        // committed tail trim and touches the neighbour without moving it.
        project.trim_segment(0, 0, 3_000, false).unwrap();
        let map = project.timeline_map();
        let second = project.segments[1].clone();
        let mut head = new_trim_gesture(1, GestureKind::TrimStart, 400.0, geometry, &second);
        head.candidate.start_ms = 3_500;
        let preview = trim_preview_map(&map, &project.segments, Some(&head));
        assert_eq!(preview.spans[0].timeline_end_ms, 3_000);
        assert_eq!(preview.spans[1].timeline_start_ms, 3_500);
        assert_eq!(preview.spans[1].timeline_end_ms, 10_000);
        assert_eq!(preview.spans[1].source_start_ms, 3_500);
        assert_eq!(preview.duration_ms, 10_000);
    }

    #[test]
    fn trim_neighbor_bounds_block_duplicate_footage() {
        let reference = Segment::full(PathBuf::from("wardogs.mp4"), 10_000);
        let mut first = reference.clone();
        first.end_ms = 4_000;
        let mut second = reference.clone();
        second.start_ms = 4_000;
        let segments = vec![first.clone(), second.clone()];

        assert_eq!(trim_neighbor_source_bounds(&segments, 0, false), (0, 4_000));
        assert_eq!(
            trim_neighbor_source_bounds(&segments, 1, true),
            (4_000, 10_000)
        );

        // A contiguous cut cannot be extended into the neighbour's footage.
        let tail = trim_candidate_bounded(&first, false, 3_000, None, false, 1, 0, 4_000);
        assert_eq!(tail.end_ms, 4_000);
        let head = trim_candidate_bounded(&second, true, -3_000, None, false, 1, 4_000, 10_000);
        assert_eq!(head.start_ms, 4_000);

        // The same bounds let a section restore into a source gap but no
        // further than the neighbour's edge.
        let mut gapped_first = reference.clone();
        gapped_first.end_ms = 3_000;
        let gapped = vec![gapped_first.clone(), second.clone()];
        let ceiling = trim_neighbor_source_bounds(&gapped, 0, false).1;
        assert_eq!(ceiling, 4_000);
        let tail = trim_candidate_bounded(&gapped_first, false, 3_000, None, false, 1, 0, ceiling);
        assert_eq!(tail.end_ms, 4_000);
        let floor = trim_neighbor_source_bounds(&gapped, 1, true).0;
        assert_eq!(floor, 3_000);
        let head = trim_candidate_bounded(&second, true, -3_000, None, false, 1, floor, 10_000);
        assert_eq!(head.start_ms, 3_000);

        // A different recording imposes no neighbour bound.
        let other = Segment::full(PathBuf::from("other.mp4"), 10_000);
        let mixed = vec![first.clone(), other.clone()];
        assert_eq!(trim_neighbor_source_bounds(&mixed, 0, false), (0, 10_000));
        assert_eq!(trim_neighbor_source_bounds(&mixed, 1, true), (0, 10_000));
    }

    #[test]
    fn multi_frame_tail_drag_is_monotonic_and_never_moves_the_neighbour_source() {
        let mut project =
            noisetoggle_clip_studio::project::Project::new(PathBuf::from("wardogs.mp4"), 10_000);
        project.split_at_timeline_ms(4_000).unwrap();
        project.trim_segment(0, 0, 3_500, false).unwrap();
        let map = project.timeline_map();
        assert_eq!(map.spans[1].timeline_start_ms, 4_000);
        let first = project.segments[0].clone();
        let neighbour_source = (project.segments[1].start_ms, project.segments[1].end_ms);
        let ceiling = trim_neighbor_source_bounds(&project.segments, 0, false).1;
        assert_eq!(ceiling, 4_000);

        let geometry = TrimGestureGeometry {
            total_duration_ms: 10_000,
            speed: 1.0,
            width: 1_000.0,
            original_playhead_ms: 0,
        };
        let gesture = new_trim_gesture(0, GestureKind::TrimEnd, 350.0, geometry, &first);

        let mut previous_end = 0;
        for pointer_x in [340.0, 360.0, 380.0, 400.0, 450.0] {
            let delta = trim_pointer_delta_ms(
                pointer_x,
                gesture.anchor_x,
                0.0,
                0.0,
                gesture.source_ms_per_point,
            );
            let candidate =
                trim_candidate_bounded(&first, false, delta, None, false, 1, 0, ceiling);
            assert!(candidate.end_ms >= previous_end);
            previous_end = candidate.end_ms;
            assert!(candidate.end_ms > first.start_ms && candidate.end_ms <= ceiling);

            let mut frame = gesture.clone();
            frame.candidate.end_ms = candidate.end_ms;
            let preview = trim_preview_map(&map, &project.segments, Some(&frame));
            assert_eq!(preview.spans.len(), 2);
            assert!(
                preview.spans[0].timeline_end_ms <= preview.spans[1].timeline_start_ms,
                "sections must never overlap"
            );
            // The neighbour never moves while the selected tail grows into the
            // gap; only the empty interval shrinks.
            assert_eq!(preview.spans[1].timeline_start_ms, 4_000);
            assert_eq!(
                (
                    preview.spans[1].source_start_ms,
                    preview.spans[1].source_end_ms
                ),
                neighbour_source
            );
            assert_eq!(preview.duration_ms, preview.spans[1].timeline_end_ms);
        }
        assert_eq!(previous_end, ceiling);

        // Holding still repeats the same edge; reversing moves it back without
        // oscillation.
        let still_a = trim_candidate_bounded(&first, false, 0, None, false, 1, 0, ceiling).end_ms;
        let still_b = trim_candidate_bounded(&first, false, 0, None, false, 1, 0, ceiling).end_ms;
        assert_eq!(still_a, still_b);
        let back = trim_candidate_bounded(&first, false, -200, None, false, 1, 0, ceiling).end_ms;
        assert!(back <= previous_end);
    }

    #[test]
    fn multi_frame_head_drag_pins_the_edit_point_and_ripples_forward() {
        let mut project =
            noisetoggle_clip_studio::project::Project::new(PathBuf::from("wardogs.mp4"), 10_000);
        project.split_at_timeline_ms(3_000).unwrap();
        project.split_at_timeline_ms(7_000).unwrap();
        let map = project.timeline_map();
        let middle = project.segments[1].clone();
        let last_source = (project.segments[2].start_ms, project.segments[2].end_ms);
        let floor = trim_neighbor_source_bounds(&project.segments, 1, true).0;
        assert_eq!(floor, 3_000);

        let geometry = TrimGestureGeometry {
            total_duration_ms: 10_000,
            speed: 1.0,
            width: 1_000.0,
            original_playhead_ms: 0,
        };
        // The middle section starts at 3000 ms, which is 300 px at 0.1 px/ms.
        let gesture = new_trim_gesture(1, GestureKind::TrimStart, 300.0, geometry, &middle);

        let mut previous_start = 3_000;
        for pointer_x in [300.0, 330.0, 360.0, 400.0] {
            let delta = trim_pointer_delta_ms(
                pointer_x,
                gesture.anchor_x,
                0.0,
                0.0,
                gesture.source_ms_per_point,
            );
            let candidate =
                trim_candidate_bounded(&middle, true, delta, None, false, 1, floor, 10_000);
            let mut frame = gesture.clone();
            frame.candidate.start_ms = candidate.start_ms;
            let preview = trim_preview_map(&map, &project.segments, Some(&frame));
            assert_eq!(preview.spans.len(), 3);
            // The removed head becomes empty space: the section's start moves
            // right, its end and the following section never move.
            assert_eq!(preview.spans[1].timeline_start_ms, candidate.start_ms);
            assert_eq!(preview.spans[1].timeline_end_ms, 7_000);
            assert_eq!(preview.spans[2].timeline_start_ms, 7_000);
            assert!(candidate.start_ms >= previous_start);
            previous_start = candidate.start_ms;
            assert_eq!(
                (
                    preview.spans[2].source_start_ms,
                    preview.spans[2].source_end_ms
                ),
                last_source
            );
            assert_eq!(preview.duration_ms, 10_000);
        }
    }

    #[test]
    fn edge_hold_restores_first_head_by_holding_at_the_left_edge() {
        let mut segment = Segment::full(PathBuf::from("wardogs.mp4"), 10_000);
        segment.start_ms = 3_000;
        let floor = 0_u64;
        let room = segment.start_ms - floor;
        let source_ms_per_point = 10.0_f64; // 0.1 px/ms
        let (left, right) = (0.0_f32, 1_000.0_f32);
        let mut edge = 0.0_f32;
        let mut frames = 0_u32;
        let mut previous_start = segment.start_ms;
        let mut previous_edge = 0.0_f32;
        let mut states = Vec::new();

        for _ in 0..400 {
            // The handle sits on the left viewport edge; the pointer holds there
            // without moving and the view cannot scroll further left.
            let frame = trim_frame_delta(
                0.0,
                0.0,
                0.0,
                0.0,
                left,
                right,
                true,
                false,
                true,
                edge,
                frames,
                room,
                source_ms_per_point,
            );
            edge = frame.edge_hold_points;
            frames = frame.frames_in_margin;
            let candidate = trim_candidate_bounded(
                &segment,
                true,
                frame.delta_ms,
                None,
                false,
                1,
                floor,
                10_000,
            );
            assert!(
                candidate.start_ms <= previous_start,
                "head must not move later while held at the left edge"
            );
            previous_start = candidate.start_ms;
            assert!(
                edge <= previous_edge + 1.0e-6,
                "edge offset must grow monotonically toward the bound"
            );
            previous_edge = edge;
            states.push((frame.delta_ms, candidate.start_ms, edge));
        }

        // The dwell before arming changes nothing.
        for state in states.iter().take(EDGE_HOLD_ARM_FRAMES as usize - 1) {
            assert_eq!(state.1, 3_000);
        }
        // Full source head restored, exactly at the bound, and stable there.
        assert_eq!(previous_start, 0);
        let bound_points = room as f32 / source_ms_per_point as f32;
        assert!((edge + bound_points).abs() < 0.01);
        let last = *states.last().unwrap();
        assert_eq!(last.1, 0);
        assert_eq!(last.0, -3_000);
    }

    #[test]
    fn edge_hold_does_not_accumulate_away_from_the_margin_or_when_the_view_can_scroll() {
        let (left, right) = (0.0_f32, 1_000.0_f32);

        // Pointer well inside the viewport: no dwell, no extension.
        let frame = trim_frame_delta(
            500.0, 500.0, 0.0, 0.0, left, right, true, false, true, 0.0, 0, 3_000, 10.0,
        );
        assert_eq!(frame.edge_hold_points, 0.0);
        assert_eq!(frame.frames_in_margin, 0);
        assert_eq!(frame.delta_ms, 0);

        // Dwelling at the edge with a view that can still scroll uses auto-pan,
        // not edge-hold.
        let mut edge = 0.0_f32;
        let mut frames = 0_u32;
        for _ in 0..200 {
            let frame = trim_frame_delta(
                0.0, 0.0, 0.0, 0.0, left, right, true, true, true, edge, frames, 3_000, 10.0,
            );
            assert_eq!(frame.edge_hold_points, 0.0);
            assert_eq!(frame.delta_ms, 0);
            edge = frame.edge_hold_points;
            frames = frame.frames_in_margin;
        }
    }

    #[test]
    fn edge_hold_tail_stops_exactly_at_the_neighbour_bound() {
        let mut segment = Segment::full(PathBuf::from("wardogs.mp4"), 10_000);
        segment.end_ms = 3_500;
        let ceiling = 4_000_u64; // next section's source start
        let room = ceiling - segment.end_ms;
        let source_ms_per_point = 10.0_f64;
        let (left, right) = (0.0_f32, 1_000.0_f32);
        let mut edge = 0.0_f32;
        let mut frames = 0_u32;
        let mut previous_end = segment.end_ms;
        let mut previous_edge = 0.0_f32;

        for _ in 0..400 {
            // The tail handle sits on the right viewport edge at maximum scroll.
            let frame = trim_frame_delta(
                right,
                right,
                0.0,
                0.0,
                left,
                right,
                false,
                false,
                true,
                edge,
                frames,
                room,
                source_ms_per_point,
            );
            edge = frame.edge_hold_points;
            frames = frame.frames_in_margin;
            let candidate =
                trim_candidate_bounded(&segment, false, frame.delta_ms, None, false, 1, 0, ceiling);
            assert!(candidate.end_ms >= previous_end);
            previous_end = candidate.end_ms;
            assert!(edge >= previous_edge - 1.0e-6);
            previous_edge = edge;
        }

        assert_eq!(previous_end, ceiling);
        assert!((edge - room as f32 / source_ms_per_point as f32).abs() < 0.01);
    }

    fn trim_gesture_for(
        segment: &Segment,
        kind: GestureKind,
        anchor_x: f32,
        extent_ms: u64,
        pixels_per_ms: f64,
    ) -> TimelineGesture {
        new_trim_gesture(
            0,
            kind,
            anchor_x,
            TrimGestureGeometry {
                total_duration_ms: extent_ms,
                speed: 1.0,
                width: (extent_ms as f64 * pixels_per_ms) as f32,
                original_playhead_ms: 0,
            },
            segment,
        )
    }

    fn drag_delta(gesture: &TimelineGesture, pointer_x: f32) -> i64 {
        trim_pointer_delta_ms(
            pointer_x,
            gesture.anchor_x,
            0.0,
            0.0,
            gesture.source_ms_per_point,
        )
    }

    #[test]
    fn shortened_right_edge_can_be_extended_back_to_full_source() {
        let full = Segment::full(PathBuf::from("recording.mp4"), 10_000);
        let mut shortened = full.clone();
        shortened.end_ms = 5_000;

        // The retained canvas still covers the original ten seconds.
        let extent = trim_restore_extent_ms(
            10_000,
            shortened.timeline_duration_ms(),
            &shortened,
            1.0,
            false,
        );
        assert_eq!(extent, 10_000);

        // At fit scale the shortened end sits at 500 px and the full source end
        // at 1000 px; the old content-width clamp stopped at 500 px.
        let gesture = trim_gesture_for(&shortened, GestureKind::TrimEnd, 500.0, extent, 0.1);
        let candidate = trim_candidate(
            &shortened,
            false,
            drag_delta(&gesture, 1_000.0),
            None,
            false,
            1,
        );
        assert_eq!(candidate.start_ms, 0);
        assert_eq!(candidate.end_ms, 10_000);
        assert_eq!(candidate.preview_source_ms, 9_999);

        // Dragging past the source end still settles on the exact bound.
        let past = trim_candidate(
            &shortened,
            false,
            drag_delta(&gesture, 1_500.0),
            None,
            false,
            1,
        );
        assert_eq!(past.end_ms, 10_000);
    }

    #[test]
    fn first_clip_head_trim_restores_full_source() {
        let full = Segment::full(PathBuf::from("recording.mp4"), 10_000);
        let mut shortened = full.clone();
        shortened.start_ms = 3_000;

        let extent = trim_restore_extent_ms(
            10_000,
            shortened.timeline_duration_ms(),
            &shortened,
            1.0,
            true,
        );
        assert_eq!(extent, 10_000);

        // Ten seconds fit into 1000 px (0.1 px/ms), so restoring the 3000 ms
        // head needs a 300 px drag. No gutter is involved any more.
        let gesture = trim_gesture_for(&shortened, GestureKind::TrimStart, 20.0, extent, 0.1);

        // Holding the grab point still must not pan or move the edge.
        assert_eq!(auto_pan_delta(20.0, 20.0, 0.0, 1_000.0), 0.0);
        assert_eq!(
            trim_pointer_delta_ms(20.0, 20.0, 0.0, 0.0, gesture.source_ms_per_point),
            0
        );

        // A 300 px leftward drag restores the source start exactly.
        let delta = trim_pointer_delta_ms(-280.0, 20.0, 0.0, 0.0, gesture.source_ms_per_point);
        assert_eq!(delta, -3_000);
        let candidate = trim_candidate(&shortened, true, delta, None, false, 1);
        assert_eq!(candidate.start_ms, 0);
        assert_eq!(candidate.end_ms, 10_000);
        assert_eq!(candidate.preview_source_ms, 0);

        // Auto-pan folds scroll into the same delta without changing the scale.
        let panned = trim_pointer_delta_ms(-40.0, 20.0, 30.0, 0.0, gesture.source_ms_per_point);
        assert_eq!(panned, -300);

        // Dragging past the start clamps at the first frame.
        let past = trim_candidate(&shortened, true, delta - 100_000, None, false, 1);
        assert_eq!(past.start_ms, 0);
    }

    #[test]
    fn grabbed_edge_stays_under_pointer_across_auto_pan_frames() {
        // Screen mapping: edge_x = viewport_left - scroll + base_px + delta_px.
        // `trim_pointer_delta_ms` folds the scroll change into delta_px, so the
        // edge stays under a held pointer while the content auto-pans.
        let source_ms_per_point = 10.0_f64;
        let viewport_left = 0.0_f32;
        let anchor = 500.0_f32;
        let pointer = 480.0_f32;
        let base_px = 500.0_f32;
        let grab_scroll = 0.0_f32;

        let mut last_delta = i64::MIN;
        for scroll in [0.0_f32, 40.0, 120.0, 250.0] {
            let delta_ms =
                trim_pointer_delta_ms(pointer, anchor, scroll, grab_scroll, source_ms_per_point);
            assert!(delta_ms >= last_delta);
            last_delta = delta_ms;
            let delta_px = delta_ms as f64 / source_ms_per_point;
            let edge_x = viewport_left as f64 - scroll as f64 + base_px as f64 + delta_px;
            assert!((edge_x as f32 - pointer).abs() < 0.01);
        }
    }

    #[test]
    fn pointer_outside_panel_still_maps_through_scroll() {
        let mut shortened = Segment::full(PathBuf::from("recording.mp4"), 10_000);
        shortened.start_ms = 5_000;
        let gesture = trim_gesture_for(&shortened, GestureKind::TrimStart, 0.0, 10_000, 0.1);

        // Pointer 40 px left of the panel while the view has panned 250 px.
        let delta = trim_pointer_delta_ms(-40.0, 0.0, 250.0, 0.0, gesture.source_ms_per_point);
        // (-40 + 250) points * 10 ms/point = +2100 ms, so the head moves in.
        assert_eq!(delta, 2_100);
        let candidate = trim_candidate(&shortened, true, delta, None, false, 1);
        assert_eq!(candidate.start_ms, 7_100);
    }

    #[test]
    fn auto_pan_changes_scroll_not_scale_and_is_capped() {
        let viewport_left = 0.0;
        let viewport_right = 1_000.0;
        assert_eq!(
            auto_pan_delta(500.0, 500.0, viewport_left, viewport_right),
            0.0
        );
        // Grabbing on the boundary must not pan before the pointer moves.
        assert_eq!(
            auto_pan_delta(viewport_left, viewport_left, viewport_left, viewport_right),
            0.0
        );

        let anchor = 980.0;
        let near = auto_pan_delta(985.0, anchor, viewport_left, viewport_right);
        let mid = auto_pan_delta(995.0, anchor, viewport_left, viewport_right);
        let far = auto_pan_delta(2_000.0, anchor, viewport_left, viewport_right);
        assert!(near > 0.0 && near < mid);
        assert!(mid < far);
        assert!((far - AUTO_PAN_MAX_POINTS).abs() < 0.01);
        // Moving further past the edge cannot exceed the cap.
        assert!(
            (auto_pan_delta(20_000.0, anchor, viewport_left, viewport_right) - AUTO_PAN_MAX_POINTS)
                .abs()
                < 0.01
        );

        // Dragging toward the left edge pans the other way.
        assert!(auto_pan_delta(20.0, 500.0, viewport_left, viewport_right) < 0.0);
        assert!((auto_pan_delta(0.0, 20.0, viewport_left, viewport_right) + 13.5).abs() < 0.01);

        // Auto-pan only moves the scroll offset; the frozen scale is unchanged.
        let scale = resolve_timeline_scale(1_000.0, 10_000, 1.0, Some(1.0), None, false);
        let mut scroll = 0.0_f32;
        for _ in 0..10 {
            scroll = (scroll + auto_pan_delta(1_200.0, 500.0, viewport_left, viewport_right))
                .clamp(0.0, 5_000.0);
            let frame_scale =
                resolve_timeline_scale(1_000.0, 10_000, 1.0, Some(1.0), Some(scale), false);
            assert!((frame_scale - scale).abs() < f64::EPSILON);
        }
        assert!(scroll > 0.0);
    }

    #[test]
    fn preview_timestamp_tracks_the_dragged_edge_source_time() {
        let full = Segment::full(PathBuf::from("recording.mp4"), 10_000);
        let mut shortened = full.clone();
        shortened.end_ms = 5_000;

        let gesture = trim_gesture_for(&shortened, GestureKind::TrimEnd, 500.0, 10_000, 0.1);
        let tail = trim_candidate(
            &shortened,
            false,
            drag_delta(&gesture, 750.0),
            None,
            false,
            1,
        );
        assert_eq!(tail.end_ms, 7_500);
        assert_eq!(tail.preview_source_ms, 7_499);

        let mut head = full.clone();
        head.start_ms = 3_000;
        let gesture = trim_gesture_for(&head, GestureKind::TrimStart, 2.0, 10_000, 0.1);
        let start = trim_candidate(&head, true, drag_delta(&gesture, 202.0), None, false, 1);
        assert_eq!(start.start_ms, 5_000);
        assert_eq!(start.preview_source_ms, 5_000);
    }

    #[test]
    fn trim_extension_clamps_exactly_at_source_bounds() {
        let full = Segment::full(PathBuf::from("recording.mp4"), 10_000);

        let past_end = trim_candidate(&full, false, 50_000, None, false, 1);
        assert_eq!(past_end.end_ms, 10_000);
        assert_eq!(past_end.preview_source_ms, 9_999);

        let before_start = trim_candidate(&full, true, -50_000, None, false, 1);
        assert_eq!(before_start.start_ms, 0);
        assert_eq!(before_start.preview_source_ms, 0);

        let mut trimmed = full.clone();
        trimmed.start_ms = 4_000;
        trimmed.end_ms = 7_000;
        assert_eq!(
            trim_candidate(&trimmed, false, 1_000_000, None, false, 1).end_ms,
            10_000
        );
        assert_eq!(
            trim_candidate(&trimmed, true, -1_000_000, None, false, 1).start_ms,
            0
        );
        // Opposing edges cannot cross each other.
        assert_eq!(
            trim_candidate(&trimmed, false, -1_000_000, None, false, 1).end_ms,
            4_001
        );
        assert_eq!(
            trim_candidate(&trimmed, true, 1_000_000, None, false, 1).start_ms,
            6_999
        );
    }

    #[test]
    fn trim_scale_and_canvas_stay_stable_across_the_whole_drag() {
        let scale = resolve_timeline_scale(1_000.0, 10_000, 1.0, Some(1.0), None, false);
        assert!((scale - 0.1).abs() < 1.0e-9);
        let extent = retained_scroll_extent(None, 10_000, true);
        let width_before = extent as f64 * scale;

        // A shorten edit changes the project duration but not the zoom.
        let during_scale =
            resolve_timeline_scale(1_000.0, 5_000, 1.0, Some(1.0), Some(scale), false);
        let during_extent = retained_scroll_extent(Some(extent), 5_000, false);
        assert!((during_scale - scale).abs() < 1.0e-12);
        assert_eq!(during_extent, extent);
        assert!((during_extent as f64 * during_scale - width_before).abs() < 1.0e-6);

        let full = Segment::full(PathBuf::from("recording.mp4"), 10_000);
        let mut shortened = full.clone();
        shortened.end_ms = 5_000;
        let gesture = trim_gesture_for(
            &shortened,
            GestureKind::TrimEnd,
            500.0,
            during_extent,
            during_scale,
        );
        let mut previous_end = 0;
        for pointer_x in [480.0, 520.0, 640.0, 800.0, 1_000.0] {
            let candidate = trim_candidate(
                &shortened,
                false,
                drag_delta(&gesture, pointer_x),
                None,
                false,
                1,
            );
            assert!(candidate.end_ms >= previous_end);
            previous_end = candidate.end_ms;
            let frame_scale = resolve_timeline_scale(
                1_000.0,
                shortened.timeline_duration_ms(),
                1.0,
                Some(1.0),
                Some(during_scale),
                false,
            );
            assert!((frame_scale - during_scale).abs() < 1.0e-12);
        }
        assert_eq!(previous_end, 10_000);
    }

    #[test]
    fn reset_trim_rejects_other_sections_from_the_same_source() {
        let mut section = Segment::full(PathBuf::from("C:/Clips/Capture.MP4"), 10_000);
        section.start_ms = 1_000;
        section.end_ms = 4_000;
        assert!(can_reset_timeline_trim(std::slice::from_ref(&section), 0));

        let mut other = section.clone();
        other.path = PathBuf::from("c:\\clips\\capture.mp4");
        other.start_ms = 4_000;
        other.end_ms = 8_000;
        assert!(!can_reset_timeline_trim(&[section, other], 0));
    }

    #[test]
    fn gain_line_maps_vertically_and_round_trips() {
        let lane = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(100.0, 20.0));
        let inner = gain_inner_rect(lane);
        assert!((gain_to_y(lane, 2.0) - inner.top()).abs() < 0.01);
        assert!((gain_to_y(lane, 0.0) - inner.bottom()).abs() < 0.01);
        assert!((gain_to_y(lane, 1.0) - inner.center().y).abs() < 0.01);
        assert!(
            (gain_from_vertical_drag(lane, inner.center().y, 1.0, inner.top()) - 2.0).abs() < 0.001
        );
        assert!(
            (gain_from_vertical_drag(lane, inner.center().y, 1.0, inner.bottom())).abs() < 0.001
        );
    }

    #[test]
    fn expanded_audio_layout_uses_comfortable_rows_and_vertical_scroll() {
        let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(860.0, 183.0));
        let layout = timeline_layout(
            rect,
            true,
            4,
            0,
            0.0,
            false,
            &crate::app::TrackHeights::default(),
            &[],
        );
        assert!(layout.audio_expanded);
        assert_eq!(layout.audio_visible_rows, 4);
        assert_eq!(layout.audio_rows.len(), 4);
        assert!(layout.clip_bottom - layout.clip_top >= CLIP_MIN_HEIGHT);
        let last = *layout.audio_rows.last().unwrap();
        assert!(last.height() >= AUDIO_ROW_HEIGHT - 0.01);
        assert!(layout.content_height > rect.height());

        let scrolled = timeline_layout(
            rect,
            true,
            4,
            0,
            layout.content_height - rect.height(),
            false,
            &crate::app::TrackHeights::default(),
            &[],
        );
        let last = *scrolled.audio_rows.last().unwrap();
        assert!(last.bottom() <= rect.bottom() - AUDIO_BOTTOM_PADDING + 0.01);
    }

    #[test]
    fn row_boundaries_include_the_last_audio_row() {
        let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(860.0, 320.0));
        let layout = timeline_layout(
            rect,
            true,
            5,
            0,
            0.0,
            false,
            &crate::app::TrackHeights::default(),
            &[],
        );
        assert_eq!(layout.audio_rows.len(), 5);
        let boundaries = row_boundaries(&layout, None, None);
        for (index, row) in layout.audio_rows.iter().enumerate() {
            let boundary = boundaries
                .iter()
                .find(|boundary| boundary.key == RowBoundaryKey::Audio(index))
                .unwrap_or_else(|| panic!("missing boundary for audio row {index}"));
            assert!((boundary.y - row.bottom()).abs() < 0.01);
            assert!((boundary.start_height - row.height()).abs() < 0.01);
        }
        // The bottom edge of the final (Microphone-like) row has a handle too.
        assert_eq!(
            boundaries.last().map(|boundary| boundary.key),
            Some(RowBoundaryKey::Audio(4))
        );
    }

    #[test]
    fn row_boundaries_include_the_last_external_lane() {
        let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(860.0, 320.0));
        let layout = timeline_layout(
            rect,
            true,
            5,
            0,
            0.0,
            false,
            &crate::app::TrackHeights::default(),
            &[7, 8, 9],
        );
        assert_eq!(layout.external_rows.len(), 3);
        let boundaries = row_boundaries(&layout, None, None);
        for (index, (_, row)) in layout.external_rows.iter().enumerate() {
            let boundary = boundaries
                .iter()
                .find(|boundary| boundary.key == RowBoundaryKey::ExternalAudio(index))
                .unwrap_or_else(|| panic!("missing boundary for external lane {index}"));
            assert!((boundary.y - row.bottom()).abs() < 0.01);
        }
        assert_eq!(
            boundaries.last().map(|boundary| boundary.key),
            Some(RowBoundaryKey::ExternalAudio(2))
        );
    }

    #[test]
    fn last_row_handle_stays_reachable_at_full_scroll() {
        let heights = crate::app::TrackHeights::default();
        let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(860.0, 183.0));
        let lane_clip = rect;
        let full_strip = 2.0 * TRACK_RESIZE_HANDLE_HALF;

        // Expanded embedded audio rows (the reported case): the final row's
        // strip keeps its full height once the lane is scrolled to the bottom.
        let unscrolled = timeline_layout(rect, true, 5, 0, 0.0, false, &heights, &[]);
        let scroll = (unscrolled.content_height - rect.height()).max(0.0);
        let layout = timeline_layout(rect, true, 5, 0, scroll, false, &heights, &[]);
        let boundaries = row_boundaries(&layout, None, None);
        let last = *boundaries.last().unwrap();
        assert_eq!(last.key, RowBoundaryKey::Audio(4));
        let strip = row_boundary_strip(rect, lane_clip, &last).expect("last audio strip");
        assert!((strip.height() - full_strip).abs() < 0.01);

        // Collapsed group with external lanes: the last external lane's strip
        // is reserved by the content padding instead of sitting on the canvas
        // bottom edge.
        let unscrolled = timeline_layout(rect, false, 5, 0, 0.0, false, &heights, &[7, 8, 9]);
        let external_bottom = unscrolled
            .external_rows
            .last()
            .map(|(_, row)| row.bottom())
            .unwrap();
        assert!(
            unscrolled.content_height - external_bottom >= TRACK_RESIZE_HANDLE_HALF,
            "content {} leaves no room below the final row at {}",
            unscrolled.content_height,
            external_bottom
        );
        let scroll = (unscrolled.content_height - rect.height()).max(0.0);
        let layout = timeline_layout(rect, false, 5, 0, scroll, false, &heights, &[7, 8, 9]);
        let boundaries = row_boundaries(&layout, None, None);
        let last = *boundaries.last().unwrap();
        assert_eq!(last.key, RowBoundaryKey::ExternalAudio(2));
        let strip = row_boundary_strip(rect, lane_clip, &last).expect("last external strip");
        assert!((strip.height() - full_strip).abs() < 0.01);
    }

    #[test]
    fn row_boundary_strips_clip_to_the_visible_lanes() {
        let region = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(400.0, 200.0));
        let lane_clip = egui::Rect::from_min_max(egui::pos2(0.0, 20.0), egui::pos2(400.0, 120.0));
        let inside = RowBoundary {
            key: RowBoundaryKey::Video,
            y: 60.0,
            start_height: 100.0,
        };
        let strip = row_boundary_strip(region, lane_clip, &inside).unwrap();
        assert!((strip.height() - 2.0 * TRACK_RESIZE_HANDLE_HALF).abs() < 0.01);
        let partially_clipped = RowBoundary { y: 19.0, ..inside };
        let strip = row_boundary_strip(region, lane_clip, &partially_clipped).unwrap();
        assert!((strip.top() - lane_clip.top()).abs() < 0.01);
        assert!(strip.height() < 2.0 * TRACK_RESIZE_HANDLE_HALF);
        let above = RowBoundary { y: 15.0, ..inside };
        assert!(row_boundary_strip(region, lane_clip, &above).is_none());
        let below = RowBoundary { y: 130.0, ..inside };
        assert!(row_boundary_strip(region, lane_clip, &below).is_none());
    }

    #[test]
    fn collapsed_audio_layout_keeps_a_disclosure_footer() {
        let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(860.0, 183.0));
        let layout = timeline_layout(
            rect,
            false,
            2,
            0,
            0.0,
            false,
            &crate::app::TrackHeights::default(),
            &[],
        );
        assert!(!layout.audio_expanded);
        assert!(layout.audio_rows.is_empty());
        assert!(
            layout
                .audio_footer
                .is_some_and(|footer| footer.width() > 0.0)
        );
    }

    #[test]
    fn compact_tracks_keep_audio_targets_usable() {
        let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(860.0, 183.0));
        let comfortable = timeline_layout(
            rect,
            true,
            2,
            0,
            0.0,
            false,
            &crate::app::TrackHeights::default(),
            &[],
        );
        let compact = timeline_layout(
            rect,
            true,
            2,
            0,
            0.0,
            true,
            &crate::app::TrackHeights::default(),
            &[],
        );
        assert!(compact.audio_rows[0].height() >= 24.0);
        assert!(compact.content_height < comfortable.content_height);
        let (text, blur) = timing_lane_rects(rect, true, &crate::app::TrackHeights::default());
        assert!(text.height() >= 18.0);
        assert!(blur.height() >= 18.0);
    }

    #[test]
    fn custom_track_heights_apply_and_clamp() {
        let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(860.0, 400.0));
        let heights = crate::app::TrackHeights {
            video: Some(120.0),
            audio_rows: vec![40.0, 50.0],
            ..Default::default()
        };
        let layout = timeline_layout(rect, true, 2, 0, 0.0, false, &heights, &[]);
        assert!((layout.clip_bottom - layout.clip_top - 120.0).abs() < 0.01);
        assert!((layout.audio_rows[0].height() - 40.0).abs() < 0.01);
        assert!((layout.audio_rows[1].height() - 50.0).abs() < 0.01);

        let mut clamped = crate::app::TrackHeights::default();
        apply_track_height(&mut clamped, HeightTarget::AudioRow(0), 1_000.0, false);
        apply_track_height(&mut clamped, HeightTarget::Video, 1.0, false);
        apply_track_height(&mut clamped, HeightTarget::Text, 1_000.0, false);
        assert_eq!(clamped.audio_rows[0], AUDIO_ROW_MAX_HEIGHT);
        assert_eq!(clamped.video, Some(VIDEO_MIN_HEIGHT));
        assert_eq!(clamped.text, Some(TRACK_LANE_MAX_HEIGHT));
    }

    #[test]
    fn audio_group_header_pins_inside_the_visible_clip() {
        let clip = egui::Rect::from_min_max(egui::pos2(0.0, 100.0), egui::pos2(400.0, 200.0));
        let above = egui::Rect::from_min_max(egui::pos2(0.0, 20.0), egui::pos2(400.0, 42.0));
        assert!((clamp_row_visible(above, clip).top() - clip.top()).abs() < 0.01);
        let below = egui::Rect::from_min_max(egui::pos2(0.0, 260.0), egui::pos2(400.0, 282.0));
        assert!(clamp_row_visible(below, clip).bottom() <= clip.bottom() + 0.01);
        let inside = egui::Rect::from_min_max(egui::pos2(0.0, 140.0), egui::pos2(400.0, 162.0));
        assert_eq!(clamp_row_visible(inside, clip), inside);
    }

    #[test]
    fn timecode_keeps_milliseconds() {
        assert_eq!(timecode(3_723_004), "1:02:03.004");
        assert_eq!(ruler_label(100, 100), "0:00.100");
        assert_eq!(ruler_label(60_000, 1_000), "1:00");
    }
}
