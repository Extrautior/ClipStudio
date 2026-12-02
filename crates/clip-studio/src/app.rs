mod qa;

use anyhow::{Context, Result, anyhow};
use eframe::egui::{self, TextureHandle};
use noisetoggle_clip_studio::cache::{
    Cache, CacheConfig, CacheError, CachedArtifact, CachedWaveform, MediaTime, Peak,
    RequestReceiver, SourceStamp,
};
use noisetoggle_clip_studio::export::{
    CancellationToken, CutMode, ExportOutcome, ExportPreset, ExportProgress, ExportSettings,
    HdrMode, OutputContainer,
};
use noisetoggle_clip_studio::fireshare::{
    FireshareClient, ServerAddress, UploadToken, UploadTokenStore,
};
use noisetoggle_clip_studio::hardware::{
    Backend, Codec, EncoderCatalog, EncoderPolicy, EncoderProbe, Quality,
};
use noisetoggle_clip_studio::library::{
    Catalog, CatalogEvent, CatalogOptions, CatalogStatus, DeleteOptions, LibraryFolder,
    LibraryQuery, Page, Recording, RecordingCorrection, RecordingSort, RecordingSource,
    common_recording_folders,
};
use noisetoggle_clip_studio::load_trace;
use noisetoggle_clip_studio::media_install::{
    self, InstallProgress, MediaConfiguration, MediaHealth, MediaLocation,
};
use noisetoggle_clip_studio::playback::{
    Command as PlayerCommand, Event as PlaybackEvent, LoadRequest, Player, Snapshot,
};
use noisetoggle_clip_studio::project::{
    AudioRemovalScope, AudioTrackSettings, BlurRegion, Project, Segment, TextOverlay,
};
use noisetoggle_clip_studio::queue::{
    DeliveryOption, JobId, JobStage, RenderUploadRequest, UploadJob, UploadQueue,
    UploadQueueConfig, UploadRequest,
};
use noisetoggle_clip_studio::selection::{TimelineItem, TimelineSelection};
use noisetoggle_clip_studio::storage::{MediaTools, Storage};
use noisetoggle_clip_studio::updates::{self, InstallSafety};
use serde::{Deserialize, Serialize};

use app_update::{
    InstallMode, Preferences as UpdatePreferences, UpdateController, UpdateStatus, UpdaterConfig,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use xxhash_rust::xxh3::Xxh3;

use crate::live_effects::{
    self, LiveEffectCommand, LiveEffectOptions, LiveEffectPlan, SourceGeometry, TargetGeometry,
};
use crate::native::{self, LaunchRequest, VideoHost};
use crate::ui;

const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mkv", "mov", "webm", "avi", "m4v"];
/// Extensions accepted as external audio clips (imported with FFprobe).
const AUDIO_EXTENSIONS: &[&str] = &["mp3", "wav", "aac", "m4a", "flac", "ogg", "opus"];

/// Cursor position in this window's egui points.
///
/// An OLE file drop delivers no pointer position to egui, so the last egui
/// pointer sample is stale (it still names the drag source). Ask Windows where
/// the pointer is at drop time instead, then convert physical pixels to points
/// and remove the viewport origin.
fn drop_cursor_position(context: &egui::Context) -> Option<egui::Pos2> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut point = POINT::default();
    unsafe {
        GetCursorPos(&mut point).ok()?;
    }
    let scale = context.pixels_per_point();
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let screen = egui::pos2(point.x as f32 / scale, point.y as f32 / scale);
    let origin = context.input(|input| input.viewport().inner_rect)?.min;
    Some(screen - origin.to_vec2())
}

/// True when Explorer dropped a file the editor can open as a recording.
fn is_video_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            VIDEO_EXTENSIONS
                .iter()
                .any(|known| known.eq_ignore_ascii_case(extension))
        })
}

/// True when Explorer dropped a file that can join the edit as an audio clip.
fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            AUDIO_EXTENSIONS
                .iter()
                .any(|known| known.eq_ignore_ascii_case(extension))
        })
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Tab {
    #[default]
    Library,
    Editor,
    Uploads,
    Settings,
}

/// Visual intent of the transient status toast.
///
/// Explicit kinds keep a success such as "Clips joined" from inheriting the
/// styling of an older error that happened to share the status label.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum StatusKind {
    /// Neutral information: scanning, editing title, progress.
    #[default]
    Info,
    /// A completed action the user should notice.
    Success,
    /// A genuine failure.
    Error,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
pub enum LibraryLayout {
    #[default]
    Grid,
    List,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LibraryScope {
    #[default]
    All,
    Favorites,
    Recent,
    Shared,
    /// Saved edits with real changes (the Editor's drafts).
    Projects,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
pub enum LibrarySort {
    #[default]
    Newest,
    Oldest,
    Name,
    Duration,
    Size,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DateFilter {
    #[default]
    Any,
    LastDay,
    LastWeek,
    LastMonth,
}

/// Last saved window rectangle and maximized state.
///
/// Restored on launch only when it still fits a visible work area; otherwise
/// the window falls back to centered defaults.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct WindowPlacement {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
    /// False until a placement has been captured at least once.
    pub saved: bool,
}

/// Presentation-only timeline track heights. `None` means "use the timeline's
/// default / fill behaviour"; values are raw logical pixels and are clamped by
/// the timeline when drawn. Never part of a project or an edit.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct TrackHeights {
    /// Main video track height; `None` lets it fill the space above the audio.
    pub video: Option<f32>,
    /// Text effect lane height; `None` uses the default row.
    pub text: Option<f32>,
    /// Blur effect lane height; `None` uses the default row.
    pub blur: Option<f32>,
    /// Per-individual-audio-track row heights, indexed by track order. Missing
    /// entries use the default row height.
    pub audio_rows: Vec<f32>,
    /// Per-external-audio-lane row heights, indexed by lane order. Missing
    /// entries use the default row height.
    pub external_audio_rows: Vec<f32>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Preferences {
    pub recording_directories: Vec<PathBuf>,
    pub library_layout: LibraryLayout,
    pub library_sort: LibrarySort,
    pub timeline_panel_height: Option<f32>,
    pub track_heights: TrackHeights,
    pub window: WindowPlacement,
    pub default_preset: String,
    pub custom_width: u32,
    pub custom_height: u32,
    pub custom_fps: f64,
    pub export_codec: String,
    pub export_quality: String,
    pub audio_bitrate_kbps: u32,
    pub tone_map_hdr: bool,
    pub cut_mode: String,
    pub custom_presets: Vec<CustomPreset>,
    pub output_directory: PathBuf,
    pub output_filename: String,
    pub fireshare_url: String,
    pub fireshare_folder: String,
    pub default_tag_ids: Vec<u64>,
    pub auto_copy_link: bool,
    pub preferred_encoder: String,
    pub preferred_gpu: Option<u32>,
    pub allow_software_fallback: bool,
    pub hardware_decoding: bool,
    pub cache_bytes: u64,
    pub notifications: bool,
    pub monitor_while_closed: bool,
    pub gaming_export_mode: GamingExportMode,
    pub concurrent_exports: usize,
    pub chunk_bytes: u64,
    pub upload_bandwidth_kib: u64,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            recording_directories: Vec::new(),
            library_layout: LibraryLayout::Grid,
            library_sort: LibrarySort::Newest,
            timeline_panel_height: None,
            track_heights: TrackHeights::default(),
            window: WindowPlacement::default(),
            default_preset: "original".to_owned(),
            custom_width: 1920,
            custom_height: 1080,
            custom_fps: 60.0,
            export_codec: "h264".to_owned(),
            export_quality: "balanced".to_owned(),
            audio_bitrate_kbps: 192,
            tone_map_hdr: true,
            cut_mode: "auto".to_owned(),
            custom_presets: Vec::new(),
            output_directory: PathBuf::new(),
            output_filename: "{title}-clip".to_owned(),
            fireshare_url: String::new(),
            fireshare_folder: String::new(),
            default_tag_ids: Vec::new(),
            auto_copy_link: true,
            preferred_encoder: String::new(),
            preferred_gpu: None,
            allow_software_fallback: true,
            hardware_decoding: true,
            cache_bytes: 64 * 1024 * 1024,
            notifications: true,
            monitor_while_closed: false,
            gaming_export_mode: GamingExportMode::Ask,
            concurrent_exports: 1,
            chunk_bytes: 8 * 1024 * 1024,
            upload_bandwidth_kib: 0,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CustomPreset {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub codec: String,
    pub quality: String,
    pub audio_bitrate_kbps: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
pub enum GamingExportMode {
    Allow,
    Queue,
    #[default]
    Ask,
}

#[derive(Clone, Debug)]
pub struct Clip {
    pub id: String,
    pub path: PathBuf,
    pub title: String,
    pub game: String,
    pub recorded_at: String,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub video_codec: String,
    pub audio_codecs: Vec<String>,
    pub audio_tracks: usize,
    pub initial_audio_tracks: Vec<AudioTrackSettings>,
    /// The stored stream metadata predates the extended audio tags, so its
    /// labels may be the generic `Audio N` fallback. Re-probed when opened.
    pub audio_metadata_stale: bool,
    pub size_bytes: u64,
    /// Modification time of the file when the row's metadata was probed.
    /// Compared with the file on disk before the project is built so a
    /// replaced/modified file is re-probed once, and only then.
    pub modified_ns: i64,
    pub bitrate: u64,
    pub hdr: bool,
    pub source: String,
    pub error: Option<String>,
    pub favorite: bool,
    pub upload_status: String,
    pub share_url: Option<String>,
}

impl Clip {
    pub fn subtitle(&self) -> String {
        let resolution = if self.width > 0 && self.height > 0 {
            format!("{}×{}", self.width, self.height)
        } else {
            "Resolution unavailable".to_owned()
        };
        let frame_rate = if self.fps > 0.0 {
            format!("{:.2} fps", self.fps)
        } else {
            "Frame rate unavailable".to_owned()
        };
        format!(
            "{resolution} · {frame_rate} · {}",
            format_duration(self.duration_ms)
        )
    }
}

/// What a timeline pointer press addressed, before modifier handling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TimelineClickTarget {
    Video { segment: usize },
    EmbeddedAudio { segment: usize, track_id: u32 },
    AudioClip { id: u64 },
    Text { index: usize },
    Blur { index: usize },
    Empty,
}

impl TimelineClickTarget {
    fn as_item(self) -> Option<TimelineItem> {
        match self {
            TimelineClickTarget::Video { segment } => Some(TimelineItem::Video { segment }),
            TimelineClickTarget::EmbeddedAudio { segment, track_id } => {
                Some(TimelineItem::EmbeddedAudio { segment, track_id })
            }
            TimelineClickTarget::AudioClip { id } => Some(TimelineItem::AudioClip { id }),
            TimelineClickTarget::Text { index } => Some(TimelineItem::Text { index }),
            TimelineClickTarget::Blur { index } => Some(TimelineItem::Blur { index }),
            TimelineClickTarget::Empty => None,
        }
    }
}

/// Resulting selection for one pointer click. Pure so it can be unit tested.
///
/// `extend` is Ctrl+click: it toggles the item. An empty click clears the
/// selection. A plain click replaces it with exactly that item.
pub(crate) fn selection_after_click(
    current: &TimelineSelection,
    target: TimelineClickTarget,
    extend: bool,
) -> TimelineSelection {
    let mut next = current.clone();
    match target.as_item() {
        Some(item) if extend => next.toggle(item),
        Some(item) => next.select(item),
        None => next.clear(),
    }
    next
}

/// Maps a selected item back to the click target used for selection.
pub(crate) fn click_target_for(item: TimelineItem) -> TimelineClickTarget {
    match item {
        TimelineItem::Video { segment } => TimelineClickTarget::Video { segment },
        TimelineItem::EmbeddedAudio { segment, track_id } => {
            TimelineClickTarget::EmbeddedAudio { segment, track_id }
        }
        TimelineItem::AudioClip { id } => TimelineClickTarget::AudioClip { id },
        TimelineItem::Text { index } => TimelineClickTarget::Text { index },
        TimelineItem::Blur { index } => TimelineClickTarget::Blur { index },
    }
}

/// What the Delete key removes for one selected item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TimelineDeleteAction {
    VideoLeaveGap { segment: usize },
    RemoveEmbeddedAudio { segment: usize, track_id: u32 },
    AudioClip { id: u64 },
    Text { index: usize },
    Blur { index: usize },
}

/// Maps a selected item to its Delete behaviour. Pure so it can be unit tested.
pub(crate) fn delete_action_for(item: TimelineItem) -> TimelineDeleteAction {
    match item {
        TimelineItem::Video { segment } => TimelineDeleteAction::VideoLeaveGap { segment },
        TimelineItem::EmbeddedAudio { segment, track_id } => {
            TimelineDeleteAction::RemoveEmbeddedAudio { segment, track_id }
        }
        TimelineItem::AudioClip { id } => TimelineDeleteAction::AudioClip { id },
        TimelineItem::Text { index } => TimelineDeleteAction::Text { index },
        TimelineItem::Blur { index } => TimelineDeleteAction::Blur { index },
    }
}

pub struct Studio {
    pub(crate) root: PathBuf,
    profile_isolated: bool,
    pub(crate) media: MediaTools,
    pub(crate) media_location: MediaLocation,
    pub(crate) media_health: MediaHealth,
    media_health_rx: Option<Receiver<MediaHealth>>,
    pub(crate) media_consent_open: bool,
    pub(crate) media_consent_dismissed: bool,
    pub(crate) media_error: Option<String>,
    pub(crate) media_download: Option<MediaDownloadTask>,
    pub(crate) updater: Option<UpdateController>,
    pub(crate) update_config: Option<UpdaterConfig>,
    pub(crate) update_preferences: UpdatePreferences,
    pub(crate) updater_error: Option<String>,
    pub(crate) update_install_error: Option<String>,
    pub(crate) update_available_version: Option<String>,
    update_notice_version: Option<String>,
    pub(crate) update_handoff: bool,
    pub(crate) storage: Storage,
    pub(crate) catalog: Catalog,
    pub(crate) folders: Vec<LibraryFolder>,
    pub(crate) catalog_status: CatalogStatus,
    /// Catalog events/status sampled off the UI thread. The catalog's SQLite
    /// queries must never run inside a preview frame: under a scan they can
    /// wait on the writer, which froze the editor for seconds.
    catalog_monitor_rx: Receiver<(Vec<CatalogEvent>, Result<CatalogStatus, String>)>,
    catalog_monitor_cancel: Arc<AtomicBool>,
    pub(crate) cache: Cache,
    pub(crate) preferences: Preferences,
    pub(crate) tab: Tab,
    pub(crate) layout: LibraryLayout,
    pub(crate) scope: LibraryScope,
    pub(crate) sort: LibrarySort,
    pub(crate) search: String,
    pub(crate) game_filter: Option<String>,
    pub(crate) source_filter: Option<String>,
    pub(crate) date_filter: DateFilter,
    library_date_anchor_ms: i64,
    pub(crate) clips: Vec<Clip>,
    loaded_total: usize,
    library_page_rx: Option<Receiver<LibraryPageResult>>,
    pending_library_page: Option<LibraryPageRequest>,
    library_query_generation: u64,
    pub(crate) selected: Option<String>,
    pub(crate) project: Option<Project>,
    pub(crate) project_clip: Option<String>,
    editor_recording: Option<Clip>,
    draft_save_at: Option<Instant>,
    pub(crate) playhead_ms: u64,
    pub(crate) timeline_zoom: f32,
    pub(crate) timeline_snap: bool,
    pub(crate) selected_segment: Option<usize>,
    timeline_multi_selection: HashSet<usize>,
    /// Item-level selection (video, embedded audio, audio clip, text, blur).
    /// The legacy `selected_segment`/`timeline_multi_selection` above are kept
    /// derived from this so older features keep working.
    pub(crate) timeline_selection: TimelineSelection,
    pub(crate) selected_overlay: Option<u64>,
    pub(crate) new_overlay_text: String,
    pub(crate) new_overlay_ms: u64,
    pub(crate) status: String,
    pub(crate) status_kind: StatusKind,
    pub(crate) error: Option<String>,
    window_placement_applied: bool,
    pub(crate) scanning: bool,
    pub(crate) scanned: bool,
    /// Failure adding a configured recording folder at startup (diagnostic).
    startup_folder_error: Option<String>,
    pub(crate) thumbnails: HashMap<String, ThumbnailSlot>,
    pub(crate) timeline_previews: Vec<TimelineSegmentPreview>,
    timeline_preview_keys: Vec<TimelinePreviewKey>,
    timeline_waveforms: HashMap<TimelineWaveformKey, TimelineWaveformEntry>,
    /// Receivers whose requested waveform has been applied but whose worker is
    /// still filling the sibling streams from the same demux. Keeping them
    /// alive lets that work finish; dropping one cancels it.
    waveform_drains: Vec<RequestReceiver<CachedWaveform>>,
    /// Set once the expanded Audio rows (or a collapsed Individual summary)
    /// ask for stem waveforms. The studio then keeps those requests alive:
    /// a seek cancels queued analysis (dropping their pending receivers), and
    /// unlike the summary waveform stems have no per-preview retry slot.
    stem_waveforms_wanted: bool,
    /// Backs off re-requesting stems whose last extraction failed so a bad
    /// stream is not retried on every frame.
    stem_waveform_retry_at: Option<Instant>,
    /// Background PNG decoder shared by library and timeline previews.
    image_decode_tx: mpsc::Sender<ImageDecodeJob>,
    image_decode_rx: mpsc::Receiver<ImageDecodeResult>,
    /// Bumped whenever the timeline preview set changes, so decoded batches
    /// for a previous edit are discarded instead of misapplied.
    timeline_preview_generation: u64,
    /// Incremented on every editor open, so the timeline re-requests stem
    /// waveforms even when the same project is reopened unchanged.
    editor_open_epoch: u64,
    player: Option<Player>,
    player_start: Option<PendingPlayerStart>,
    player_clip: Option<String>,
    playback_snapshot: Snapshot,
    playback_segment: Option<usize>,
    playback_source_position: f64,
    playback_poll_until: Instant,
    playback_trace: Option<PlaybackTrace>,
    /// Wall-clock spans for the current frame, used only when tracing.
    trace_spans: FrameSpans,
    trace_last_update: Option<Instant>,
    /// Latest user seek target and when it was requested, for settle timing.
    trace_seek_target: Option<(Instant, f64)>,
    /// Last user-issued seek, used to defer preview analysis behind the seek.
    last_seek_at: Option<Instant>,
    /// Last playhead seek, used to treat rapid repeats as a drag and use
    /// keyframe seeks until the pointer settles.
    playhead_seek_at: Option<Instant>,
    /// The final playhead target that still needs one exact seek after a
    /// burst of keyframe scrub seeks.
    pending_exact_playhead: Option<(Instant, u64)>,
    /// Last (time, target) playhead seek, used to drop the duplicate update
    /// that a click produces on its press frame.
    last_playhead_seek: Option<(Instant, u64)>,
    /// Current state handed to the cache worker gate.
    cache_interactive: bool,
    /// Analysis stays out of the way until this instant after a recording was
    /// handed to the preview player (its first decode is the most I/O heavy).
    cache_hold_until: Option<Instant>,
    /// First UI update, used for a boot grace period independent of how long
    /// eframe takes to produce the first frame.
    analysis_boot_at: Option<Instant>,
    listening_volume: f64,
    listening_muted: bool,
    preview_range: Option<(u64, u64)>,
    append_result: Option<PendingAppend>,
    append_queue: VecDeque<AppendRequest>,
    /// Index of the section added by the previous batch item, so a multi-file
    /// drop keeps the dropped order.
    append_cursor: Option<usize>,
    append_batch_total: usize,
    append_batch_done: usize,
    /// Where the current append batch lands, for the completion status line.
    pub(crate) append_note: Option<&'static str>,
    /// Non-video names skipped by an Explorer drop during the active batch.
    append_skipped: Option<String>,
    /// The Add clip recording picker is open.
    pub(crate) picker_open: bool,
    pub(crate) playback_error: Option<String>,
    pub(crate) preview_fullscreen: bool,
    live_effects: Option<LiveEffectPlan>,
    preview_source_sizes: HashMap<PathBuf, (u32, u32)>,
    live_effects_dirty: bool,
    live_effects_next_update: Instant,
    live_effects_copyback_requested: Option<Instant>,
    pub(crate) preview_text_position: Option<(u64, f64, f64, u32)>,
    pub(crate) preview_blur_region: Option<BlurRegion>,
    pub(crate) blur_preview: BlurPreview,
    /// The Crop inspector is open. It only changes the preview while the
    /// segment named by [`Self::crop_preview_segment`] is the one on screen.
    crop_preview: bool,
    crop_preview_segment: Option<usize>,
    preview_selection: Option<noisetoggle_clip_studio::playback::AssOverlay>,
    /// Active empty-timeline interval during playback. The playhead advances on
    /// a wall clock while the picture is black and mpv is paused (silence).
    gap_playback: Option<GapPlayback>,
    gap_overlay: Option<noisetoggle_clip_studio::playback::AssOverlay>,
    playback_path: Option<PathBuf>,
    playback_rate: f64,
    playback_finished: bool,
    playback_handoff: bool,
    requested_pause: bool,
    trim_preview: bool,
    pub(crate) preview_solo: Option<(usize, u32)>,
    audition_start_pending: bool,
    live_audio_graph: Option<String>,
    live_audio_dirty: bool,
    live_audio_next_update: Instant,
    /// A discrete audio edit asked for the new graph to be heard immediately.
    live_audio_apply_now: bool,
    /// Earliest instant a live graph may reload the player again.
    live_audio_next_reload: Instant,
    pub(crate) preview_host: Option<VideoHost>,
    pub(crate) notifier: Option<noisetoggle_clip_studio::notification::ShellNotifier>,
    pub(crate) hardware_catalog: Option<EncoderCatalog>,
    hardware_rx: Option<Receiver<Result<EncoderCatalog, String>>>,
    pub(crate) export_tasks: Vec<ExportTask>,
    pending_exports: VecDeque<ExportPlan>,
    queued_exports: VecDeque<ExportPlan>,
    pub(crate) export_confirmation: Option<ExportPlan>,
    pub(crate) uploads: Option<UploadQueue>,
    pub(crate) upload_jobs: Vec<UploadJob>,
    upload_events: Option<Receiver<noisetoggle_clip_studio::queue::UploadNotification>>,
    known_upload_states: HashMap<String, noisetoggle_clip_studio::queue::UploadStatus>,
    /// Smoothed transfer speed per active job, keyed by job id.
    upload_speeds: HashMap<String, UploadSpeedSample>,
    /// Share links cached from `upload_shares` so drawing never queries SQLite.
    persisted_shares: Vec<(String, String)>,
    /// Last submit signature and time, so a double-click cannot queue twice.
    last_upload_submit: Option<(Instant, String)>,
    /// "Upload original" choice shown on the Uploads page when the recording
    /// has a separate microphone file.
    pub(crate) pending_original_upload: Option<PendingOriginalUpload>,
    combined_original_tasks: Vec<CombinedOriginalTask>,
    pub(crate) token_present: bool,
    connection_rx: Option<Receiver<Result<FireshareConnection, String>>>,
    pub(crate) fireshare_folders: Vec<String>,
    pub(crate) fireshare_games: Vec<(u64, String)>,
    pub(crate) fireshare_tags: Vec<(u64, String)>,
    pub(crate) confirm_delete: Option<String>,
    pub(crate) confirm_start_new_edit: bool,
    pub(crate) share_confirmation: Option<ShareConfirmation>,
    preview_export_options: Option<ExportOptions>,
    pub(crate) rename_target: Option<String>,
    /// Recordings hidden with "Remove from library", listed for restore.
    pub(crate) removed_recordings: Option<Vec<noisetoggle_clip_studio::library::Recording>>,
    pub(crate) rename_text: String,
    /// Rename dialog: also rename the file on disk (default off).
    pub(crate) rename_also_file: bool,
    pub(crate) date_edit_id: Option<String>,
    pub(crate) date_edit_text: String,
    pub(crate) game_edit_id: Option<String>,
    pub(crate) game_edit_text: String,
    pub(crate) settings_new_directory: String,
    pub(crate) settings_token: String,
    pub(crate) settings_token_dirty: bool,
    pub(crate) settings_preset_name: String,
    pub(crate) last_request_poll: Instant,
    pub(crate) startup_latest_pending: bool,
    pending_latest_confirmation: bool,
    pub(crate) hotkeys: native::HotkeyPreferences,
    pub(crate) hotkeys_dirty: bool,
    pub(crate) uploads_revision: u64,
    last_upload_refresh: Instant,
    pending_clipboard: Option<String>,
    pub(crate) confirm_exit: bool,
    closing_after_cancel: bool,
    cancel_deadline: Option<Instant>,
    continue_jobs_then_exit: bool,
    /// QA-only screenshot script; `None` unless its environment variable is set.
    qa: Option<qa::QaScript>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum BlurPreviewPhase {
    #[default]
    Idle,
    /// mpv is rendering the clean frame and writing it to disk.
    Capturing,
    /// The frame texture is shown; patches follow the pointer.
    Frozen,
    /// The authoritative blur was requested; keep the frozen frame until mpv
    /// has had time to rebuild so the preview does not flash.
    Releasing,
}

/// Frozen base texture and an optional `(patch texture, normalized region)`.
pub(crate) type BlurPreviewTextures = (TextureHandle, Option<(TextureHandle, [f64; 4])>);

pub(crate) struct BlurFrameTexture {
    pub(crate) texture: TextureHandle,
    pub(crate) pixels: Arc<Vec<u8>>,
    pub(crate) key: live_effects::BlurFrameKey,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

struct PendingBlurCapture {
    path: PathBuf,
    deadline: Instant,
    last_size: u64,
    stable_polls: u8,
}

/// Advances a pending screenshot file. `true` once its size stopped changing.
fn capture_file_stable(capture: &mut PendingBlurCapture) -> bool {
    let size = fs::metadata(&capture.path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let stable = size > 0 && size == capture.last_size;
    capture.stable_polls = if stable {
        capture.stable_polls.saturating_add(1)
    } else {
        0
    };
    capture.last_size = size;
    capture.stable_polls >= 2
}

/// Reads a completed screenshot and removes the file.
fn load_capture(capture: PendingBlurCapture) -> Option<(Arc<Vec<u8>>, u32, u32)> {
    let loaded = image::open(&capture.path).map(|image| image.to_rgba8());
    let _ = fs::remove_file(&capture.path);
    let image = loaded.ok()?;
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    Some((Arc::new(image.into_raw()), width, height))
}

/// Uploads one frozen base frame under the shared texture name.
fn blur_frame_texture(
    context: &egui::Context,
    pixels: &Arc<Vec<u8>>,
    width: u32,
    height: u32,
) -> TextureHandle {
    let color = egui::ColorImage::from_rgba_unmultiplied(
        [width as usize, height as usize],
        pixels.as_slice(),
    );
    context.load_texture("blur-preview-frame", color, egui::TextureOptions::LINEAR)
}

pub(crate) struct BlurPreview {
    phase: BlurPreviewPhase,
    /// Region omitted from the installed graph while the gesture is active.
    exclude: Option<u64>,
    /// Fingerprint of the clean plan that must be installed before capturing.
    expected_fingerprint: Option<u64>,
    capture: Option<PendingBlurCapture>,
    /// Frame as displayed before the dragged region is removed from the graph.
    /// It freezes the gesture immediately and proves the clean capture is not a
    /// stale copy served by an unfinished re-decode.
    reference_capture: Option<PendingBlurCapture>,
    reference_pixels: Option<Arc<Vec<u8>>>,
    /// The exclusion installs only after the reference frame is captured, so a
    /// quick gesture never flashes the unblurred source.
    exclusion_pending: bool,
    /// When set, wait until mpv reports the pause before capturing.
    await_pause_until: Option<Instant>,
    /// Clean captures rejected as stale while the paused re-decode ran.
    clean_attempts: u8,
    clean_retry_at: Option<Instant>,
    clean_deadline: Option<Instant>,
    frame: Option<BlurFrameTexture>,
    patch_texture: Option<TextureHandle>,
    patch_region: Option<[f64; 4]>,
    pending: live_effects::LatestWins<BlurRegion>,
    /// Last geometry pushed by the gesture, re-used when a base frame swaps so
    /// the patch never disappears for a frame.
    last_region: Option<BlurRegion>,
    gate: live_effects::RateGate,
    release_at: Option<Instant>,
    release_deadline: Option<Instant>,
    release_target: Option<u64>,
    started: Option<Instant>,
    capture_counter: u64,
}

impl Default for BlurPreview {
    fn default() -> Self {
        Self {
            phase: BlurPreviewPhase::Idle,
            exclude: None,
            expected_fingerprint: None,
            capture: None,
            reference_capture: None,
            reference_pixels: None,
            exclusion_pending: false,
            await_pause_until: None,
            clean_attempts: 0,
            clean_retry_at: None,
            clean_deadline: None,
            frame: None,
            patch_texture: None,
            patch_region: None,
            pending: live_effects::LatestWins::default(),
            last_region: None,
            // 60 Hz interactive pacing; pointer events coalesce until then.
            gate: live_effects::RateGate::new(Duration::from_millis(16)),
            release_at: None,
            release_deadline: None,
            release_target: None,
            started: None,
            capture_counter: 0,
        }
    }
}

/// OSD identifier for the full-frame black cover used across a gap. Distinct
/// from the selection/crop overlays so it can coexist with them.
const GAP_OVERLAY_ID: i64 = 0x4e54_5347;

/// Full-frame opaque black ASS rectangle at the video canvas size.
/// mpv `av://lavfi:` black colour source that keeps external audio sounding
/// across a gap. It must be handed to mpv verbatim; it is not a filesystem
/// path. `duration_seconds` is the remaining timeline length, played at the
/// preview rate so the wall-clock gap matches.
fn gap_lavfi_url(width: u32, height: u32, fps: u32, duration_seconds: f64) -> String {
    let width = width.max(2);
    let height = height.max(2);
    let fps = fps.max(1);
    let duration = if duration_seconds.is_finite() {
        duration_seconds.max(0.0)
    } else {
        0.0
    };
    format!("av://lavfi:color=c=black:s={width}x{height}:r={fps}:d={duration:.3}")
}

fn gap_ass_overlay(width: u32, height: u32) -> noisetoggle_clip_studio::playback::AssOverlay {
    let width = width.max(2);
    let height = height.max(2);
    noisetoggle_clip_studio::playback::AssOverlay {
        id: GAP_OVERLAY_ID,
        data: format!(
            "{{\\an7\\pos(0,0)\\p1\\bord0\\shad0\\1c&H000000&\\1a&H00&}}m 0 0 l {width} 0 {width} {height} 0 {height}"
        ),
        res_x: width,
        res_y: height,
        z: 0,
    }
}

/// The next step when the playhead reaches the end of the loaded section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SegmentTransition {
    /// Still inside the loaded section.
    Stay,
    /// The next section starts exactly here; load it without a gap.
    NextSegment(u64),
    /// Empty timeline time: show black and silence until `end_ms`.
    EnterGap { start_ms: u64, end_ms: u64 },
    /// The timeline ended.
    Finish,
}

/// Pure transition decision for a playback position inside `segment_index`.
///
/// `source_position_seconds` is mpv's position in the source file. Time before
/// the next section's timeline start is an explicit gap only when the sections
/// do not abut, which is exactly what the timeline map records.
fn segment_transition(
    map: &noisetoggle_clip_studio::project::TimelineMap,
    segment_index: usize,
    source_position_seconds: f64,
) -> SegmentTransition {
    let Some(span) = map
        .spans
        .iter()
        .find(|span| span.segment_index == segment_index)
    else {
        return SegmentTransition::Finish;
    };
    let source_ms = (source_position_seconds.max(0.0) * 1_000.0).round() as u64;
    let local_ms = source_ms.saturating_sub(span.source_start_ms);
    let timeline_ms = span
        .timeline_start_ms
        .saturating_add((local_ms as f64 / span.speed.max(0.001)).round() as u64);
    if timeline_ms < span.timeline_end_ms {
        return SegmentTransition::Stay;
    }
    let Some(next) = map
        .spans
        .iter()
        .find(|next| next.segment_index == segment_index.saturating_add(1))
    else {
        return SegmentTransition::Finish;
    };
    if next.timeline_start_ms > span.timeline_end_ms {
        SegmentTransition::EnterGap {
            start_ms: span.timeline_end_ms,
            end_ms: next.timeline_start_ms,
        }
    } else {
        SegmentTransition::NextSegment(next.timeline_start_ms)
    }
}

/// Active empty-timeline interval. `anchor` is `None` while paused; otherwise
/// the playhead is `anchor_ms` plus the wall-clock time since `anchor`, scaled
/// by the preview rate.
#[derive(Clone, Copy, Debug, PartialEq)]
struct GapPlayback {
    start_ms: u64,
    end_ms: u64,
    anchor_ms: u64,
    anchor: Option<Instant>,
    /// True once a black lavfi source carrying external-clip audio is loaded and
    /// driving preview through this gap. When false the gap is the original
    /// silent black interval and mpv stays paused.
    audio: bool,
}

impl GapPlayback {
    fn new(start_ms: u64, end_ms: u64, playhead_ms: u64, playing: bool) -> Self {
        Self {
            start_ms,
            end_ms,
            anchor_ms: playhead_ms.clamp(start_ms, end_ms),
            anchor: playing.then(Instant::now),
            audio: false,
        }
    }

    fn position_ms(&self, rate: f64, now: Instant) -> u64 {
        let Some(anchor) = self.anchor else {
            return self.anchor_ms;
        };
        let elapsed = now.saturating_duration_since(anchor).as_secs_f64() * rate.max(0.05);
        self.anchor_ms
            .saturating_add((elapsed * 1_000.0).round() as u64)
            .min(self.end_ms)
    }

    fn set_playing(&mut self, playing: bool, playhead_ms: u64) {
        self.anchor_ms = playhead_ms.clamp(self.start_ms, self.end_ms);
        self.anchor = playing.then(Instant::now);
    }
}

/// Opt-in, one-line-per-second playback diagnostics.
///
/// Enabled with `NOISETOGGLE_PLAYBACK_TRACE=<path>`. It records the UI frame
/// time that eframe reports, the commands actually written to mpv (per label),
/// mpv drop counters and the live-effect plan identity. When the variable is
/// unset the struct does not exist, so there is no per-frame overhead.
struct PlaybackTrace {
    file: std::io::BufWriter<std::fs::File>,
    /// Start of the current one-second reporting window.
    window_started: Instant,
    started: Instant,
    frames: u64,
    sum_frame_ms: f64,
    max_frame_ms: f64,
    /// Every frame's update time, for a cumulative p95.
    samples_ms: Vec<f32>,
    /// Worst wall-clock gap between the start of consecutive UI updates. A
    /// value much larger than `max_frame_ms` means the event loop itself was
    /// stalled (not the update body).
    max_gap_ms: f64,
    max_poll_ms: f64,
    max_ui_ms: f64,
    max_player_ms: f64,
    max_open_ms: f64,
    max_artifact_ms: f64,
    max_thumb_ms: f64,
    /// Wall time spent inside `eframe::App::update`, as opposed to the whole
    /// frame time eframe reports (which also covers paint/AccessKit).
    max_update_wall_ms: f64,
    max_settle_ms: f64,
    settle_count: u64,
    first_frame_s: f64,
    events: u64,
    last_counts: HashMap<String, u64>,
    last_writes: u64,
    last_reads: u64,
    last_dropped: u64,
}

/// Per-frame wall-clock spans, accumulated while the trace is enabled.
#[derive(Default, Clone, Copy)]
struct FrameSpans {
    poll_ms: f64,
    ui_ms: f64,
    player_ms: f64,
    open_ms: f64,
    artifact_ms: f64,
    thumb_ms: f64,
    settle_ms: f64,
    settles: u64,
    events: u64,
}

impl FrameSpans {
    fn clear(&mut self) {
        *self = Self::default();
    }
}

impl PlaybackTrace {
    fn from_env() -> Option<Self> {
        let path = std::env::var_os("NOISETOGGLE_PLAYBACK_TRACE")?;
        if path.is_empty() {
            return None;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(std::path::PathBuf::from(path))
            .ok()?;
        let now = Instant::now();
        Some(Self {
            file: std::io::BufWriter::new(file),
            window_started: now,
            started: now,
            frames: 0,
            sum_frame_ms: 0.0,
            max_frame_ms: 0.0,
            samples_ms: Vec::new(),
            max_gap_ms: 0.0,
            max_poll_ms: 0.0,
            max_ui_ms: 0.0,
            max_player_ms: 0.0,
            max_open_ms: 0.0,
            max_artifact_ms: 0.0,
            max_thumb_ms: 0.0,
            max_update_wall_ms: 0.0,
            max_settle_ms: 0.0,
            settle_count: 0,
            first_frame_s: 0.0,
            events: 0,
            last_counts: HashMap::new(),
            last_writes: 0,
            last_reads: 0,
            last_dropped: 0,
        })
    }

    fn record_frame(
        &mut self,
        cpu_ms: Option<f64>,
        gap_ms: f64,
        update_wall_ms: f64,
        spans: &FrameSpans,
    ) {
        self.max_update_wall_ms = self.max_update_wall_ms.max(update_wall_ms);
        self.max_gap_ms = self.max_gap_ms.max(gap_ms);
        self.max_poll_ms = self.max_poll_ms.max(spans.poll_ms);
        self.max_ui_ms = self.max_ui_ms.max(spans.ui_ms);
        self.max_player_ms = self.max_player_ms.max(spans.player_ms);
        self.max_open_ms = self.max_open_ms.max(spans.open_ms);
        self.max_artifact_ms = self.max_artifact_ms.max(spans.artifact_ms);
        self.max_thumb_ms = self.max_thumb_ms.max(spans.thumb_ms);
        self.max_settle_ms = self.max_settle_ms.max(spans.settle_ms);
        self.settle_count += spans.settles;
        self.events += spans.events;
        let Some(ms) = cpu_ms else { return };
        self.frames += 1;
        self.sum_frame_ms += ms;
        self.max_frame_ms = self.max_frame_ms.max(ms);
        self.samples_ms.push(ms as f32);
    }

    /// Cumulative p95 of UI update time in milliseconds.
    fn frame_p95(&self) -> f64 {
        if self.samples_ms.is_empty() {
            return 0.0;
        }
        let mut sorted = self.samples_ms.clone();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let index = ((sorted.len() - 1) as f64 * 0.95).round() as usize;
        f64::from(sorted[index])
    }

    fn tick(&mut self, studio: &Studio) {
        if self.window_started.elapsed() < Duration::from_millis(1_000) {
            return;
        }
        let elapsed = self.window_started.elapsed().as_secs_f64();
        let total = self.started.elapsed().as_secs_f64();
        let avg_ms = if self.frames > 0 {
            self.sum_frame_ms / self.frames as f64
        } else {
            0.0
        };
        let (writes, reads) = studio.player.as_ref().map_or((0, 0), |player| {
            let stats = player.ipc_stats();
            (stats.writer_writes, stats.reader_lines)
        });
        let diagnostics = studio
            .player
            .as_ref()
            .map(Player::diagnostics)
            .unwrap_or_default();
        let counts = studio
            .player
            .as_ref()
            .map(Player::command_counts)
            .unwrap_or_default();
        let mut deltas = Vec::new();
        for (label, count) in &counts {
            let previous = self.last_counts.get(label).copied().unwrap_or(0);
            if *count > previous {
                deltas.push((label.clone(), count - previous));
            }
        }
        deltas.sort_by_key(|item| std::cmp::Reverse(item.1));
        let delta_json = deltas
            .iter()
            .take(8)
            .map(|(label, count)| format!("{label:?}:{count}"))
            .collect::<Vec<_>>()
            .join(",");
        let plan = studio.live_effects.as_ref();
        if self.first_frame_s == 0.0
            && !studio.playback_snapshot.loading
            && studio.playback_snapshot.position.is_some()
            && diagnostics
                .active_decoder
                .as_deref()
                .is_some_and(|decoder| !decoder.is_empty())
        {
            self.first_frame_s = total;
        }
        let (seek_requests, seek_writes, load_writes) =
            studio.player.as_ref().map_or((0, 0, 0), Player::seek_stats);
        let line = format!(
            concat!(
                "{{\"t\":{:.3},\"uptime\":{:.3},\"frames\":{},\"max_ms\":{:.3},",
                "\"update_wall_max_ms\":{:.3},",
                "\"avg_ms\":{:.3},\"p95_ms\":{:.3},\"gap_max_ms\":{:.3},\"poll_max_ms\":{:.3},",
                "\"ui_max_ms\":{:.3},\"player_max_ms\":{:.3},\"open_max_ms\":{:.3},",
                "\"artifact_max_ms\":{:.3},\"thumb_max_ms\":{:.3},\"events\":{},",
                "\"settle_max_ms\":{:.3},\"settles\":{},\"first_frame_s\":{:.3},",
                "\"folders\":{},\"prefs_dirs\":{},\"clips\":{},\"folder_error\":{:?},",
                "\"cache_started\":{},\"cache_gate\":{},",
                "\"seek_req\":{},\"seek_written\":{},\"loads_written\":{},",
                "\"writes\":{},\"reads\":{},\"writes_delta\":{},",
                "\"reads_delta\":{},\"dropped\":{},\"dropped_delta\":{},\"delayed\":{},",
                "\"est_fps\":{:.3},\"buffering\":{},\"decoder\":{:?},\"pos\":{:.3},",
                "\"seek_coalesced\":{},",
                "\"plan_fp\":{},\"next_change\":{},\"dirty\":{},\"blur\":\"{:?}\",\"cmd\":{{{}}}}}"
            ),
            elapsed,
            total,
            self.frames,
            self.max_frame_ms,
            self.max_update_wall_ms,
            avg_ms,
            self.frame_p95(),
            self.max_gap_ms,
            self.max_poll_ms,
            self.max_ui_ms,
            self.max_player_ms,
            self.max_open_ms,
            self.max_artifact_ms,
            self.max_thumb_ms,
            self.events,
            self.max_settle_ms,
            self.settle_count,
            self.first_frame_s,
            studio.folders.len(),
            studio.preferences.recording_directories.len(),
            studio.clips.len(),
            studio.startup_folder_error.as_deref().unwrap_or(""),
            studio.cache.started_jobs(),
            studio.cache_interactive,
            seek_requests,
            seek_writes,
            load_writes,
            writes,
            reads,
            writes.saturating_sub(self.last_writes),
            reads.saturating_sub(self.last_reads),
            diagnostics.dropped_frames,
            diagnostics.dropped_frames.saturating_sub(self.last_dropped),
            diagnostics.delayed_frames,
            diagnostics.estimated_fps.unwrap_or(-1.0),
            studio.playback_snapshot.buffering,
            diagnostics.active_decoder.as_deref().unwrap_or(""),
            studio.playback_source_position,
            studio.player.as_ref().map_or(0, Player::seek_coalesced),
            plan.map_or(0, |plan| plan.fingerprint),
            plan.and_then(|plan| plan.next_change_ms).unwrap_or(0),
            studio.live_effects_dirty,
            studio.blur_preview.phase,
            delta_json,
        );
        let _ = writeln!(self.file, "{line}");
        let _ = self.file.flush();
        self.last_writes = writes;
        self.last_reads = reads;
        self.last_dropped = diagnostics.dropped_frames;
        self.last_counts = counts;
        self.window_started = Instant::now();
        self.frames = 0;
        self.sum_frame_ms = 0.0;
        self.max_frame_ms = 0.0;
        self.max_gap_ms = 0.0;
        self.max_poll_ms = 0.0;
        self.max_ui_ms = 0.0;
        self.max_player_ms = 0.0;
        self.max_open_ms = 0.0;
        self.max_artifact_ms = 0.0;
        self.max_thumb_ms = 0.0;
        self.max_update_wall_ms = 0.0;
        self.max_settle_ms = 0.0;
        self.settle_count = 0;
        self.events = 0;
    }
}

#[derive(Default)]
pub struct ThumbnailSlot {
    pub texture: Option<TextureHandle>,
    pub receiver: Option<RequestReceiver<CachedArtifact>>,
    pub error: Option<String>,
    last_visible: Option<Instant>,
}

/// PNG decoding for previews runs on its own thread: the files live on the
/// same volume as the recording, and decoding eight preview images inline in a
/// UI frame turns a slow-disk seek into an apparent freeze.
enum ImageDecodeJob {
    Library {
        id: String,
        path: std::path::PathBuf,
    },
    Timeline {
        generation: u64,
        index: usize,
        frames: Vec<(MediaTime, std::path::PathBuf)>,
    },
}

enum ImageDecodeResult {
    Library {
        id: String,
        image: Result<egui::ColorImage, String>,
    },
    Timeline {
        generation: u64,
        index: usize,
        frames: Vec<(MediaTime, egui::ColorImage)>,
    },
}

fn decode_png(path: &std::path::Path) -> Result<egui::ColorImage, String> {
    let image = image::open(path)
        .map_err(|error| error.to_string())?
        .to_rgba8();
    let size = [image.width() as usize, image.height() as usize];
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        size,
        image.as_raw(),
    ))
}

fn image_decode_loop(
    receiver: mpsc::Receiver<ImageDecodeJob>,
    sender: mpsc::Sender<ImageDecodeResult>,
) {
    for job in receiver {
        let result = match job {
            ImageDecodeJob::Library { id, path } => ImageDecodeResult::Library {
                id,
                image: decode_png(&path),
            },
            ImageDecodeJob::Timeline {
                generation,
                index,
                frames,
            } => {
                let mut decoded = Vec::with_capacity(frames.len());
                for (timestamp, path) in frames {
                    if let Ok(image) = decode_png(&path) {
                        decoded.push((timestamp, image));
                    }
                }
                ImageDecodeResult::Timeline {
                    generation,
                    index,
                    frames: decoded,
                }
            }
        };
        if sender.send(result).is_err() {
            break;
        }
    }
}

struct LibraryPageRequest {
    query: LibraryQuery,
    generation: u64,
    report_empty: bool,
}

struct LibraryPageResult {
    request: LibraryPageRequest,
    page: Result<Page<Recording>, String>,
}

struct PendingPlayerStart {
    receiver: Receiver<Result<Player, String>>,
    cancel: Arc<AtomicBool>,
    worker: std::thread::JoinHandle<()>,
}

/// Where a newly probed recording goes in the current edit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AppendPlacement {
    /// Append after the last section.
    Append,
    /// Insert at an output-timeline millisecond (timeline drop).
    InsertAt(u64),
    /// Insert right after the section added by the previous batch item.
    AfterPrevious,
}

struct AppendRequest {
    path: PathBuf,
    placement: AppendPlacement,
}

struct PendingAppend {
    receiver: Receiver<Result<AppendedSource, String>>,
    cancel: Arc<AtomicBool>,
    worker: std::thread::JoinHandle<()>,
    placement: AppendPlacement,
}

struct AppendedSource {
    segment: Segment,
    display_size: (u32, u32),
}

#[derive(Default)]
pub struct TimelineSegmentPreview {
    pub thumbnails: Vec<TimelineThumbnail>,
    pub waveform: Option<Vec<Peak>>,
    pub thumbnail_error: Option<String>,
    pub waveform_error: Option<String>,
    thumbnail_rx: Option<RequestReceiver<Vec<CachedArtifact>>>,
    thumbnail_retry_at: Option<Instant>,
    /// Thumbnails found on disk when this preview was built. They are decoded
    /// straight away; only the remaining times are requested from the worker.
    cached_thumbnails: Vec<(MediaTime, PathBuf)>,
    waveform_source: Option<SourceStamp>,
    waveform_track: Option<u32>,
    /// File that actually carries `waveform_track`: the video, or a companion
    /// microphone file. Defaults to `waveform_source`.
    waveform_track_source: Option<SourceStamp>,
    /// Companion (separate-file) sources by track id. Only files that exist at
    /// preview-build time appear.
    companion_sources: HashMap<u32, SourceStamp>,
    /// Companion `(offset_ms, duration_ms)` by track id, used to slice its
    /// waveform window in the companion file's own timebase.
    companion_windows: HashMap<u32, (i64, u64)>,
    track_waveforms: HashMap<u32, Vec<Peak>>,
    waveform_start_ms: u64,
    waveform_end_ms: u64,
    waveform_source_duration_ms: u64,
}

#[derive(Clone)]
pub struct TimelineThumbnail {
    timestamp: MediaTime,
    pub texture: TextureHandle,
}

impl TimelineSegmentPreview {
    pub fn track_waveform(&self, track_id: u32) -> Option<&[Peak]> {
        self.track_waveforms.get(&track_id).map(Vec::as_slice)
    }
}

// Mix settings are intentionally absent: changing gain, mute, or a track name
// must not discard previews or enqueue another decode.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TimelinePreviewKey {
    path: PathBuf,
    start_ms: u64,
    end_ms: u64,
    source_duration_ms: u64,
    waveform_track: Option<u32>,
    waveform_tracks: Vec<u32>,
    /// Identity of every companion file, so replacing or removing one rebuilds
    /// the preview (and its waveform) instead of reusing stale peaks. The last
    /// entry is `offset_ms`, part of the waveform window.
    companions: Vec<(u32, PathBuf, u64, i64, i64)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TimelineWaveformKey {
    source: SourceStamp,
    track_id: u32,
}

impl std::hash::Hash for TimelineWaveformKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.source.path, state);
        std::hash::Hash::hash(&self.source.len, state);
        std::hash::Hash::hash(&self.source.modified_nanos, state);
        std::hash::Hash::hash(&self.track_id, state);
    }
}

enum TimelineWaveformEntry {
    Pending(RequestReceiver<CachedWaveform>),
    Ready(Arc<Vec<Peak>>),
    /// `retryable` is false for permanent failures (a stream that does not
    /// exist, an undecodable stream), so they do not keep a retry timer alive.
    Failed {
        error: String,
        retryable: bool,
    },
}

pub struct ShareConfirmation {
    pub clip_id: String,
    pub title: String,
    pub folder: String,
    pub game_id: Option<i64>,
    pub game: String,
    pub game_explicit: bool,
    pub tag_ids: Vec<i64>,
    pub options: ExportOptions,
    pub details: String,
}

#[derive(Clone, PartialEq)]
pub struct ExportOptions {
    pub preset: String,
    pub codec: String,
    pub quality: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

impl From<&Preferences> for ExportOptions {
    fn from(preferences: &Preferences) -> Self {
        Self {
            preset: preferences.default_preset.clone(),
            codec: preferences.export_codec.clone(),
            quality: preferences.export_quality.clone(),
            width: preferences.custom_width,
            height: preferences.custom_height,
            fps: preferences.custom_fps,
        }
    }
}

#[derive(Clone, Debug)]
pub struct UploadDetails {
    pub title: String,
    pub folder: Option<String>,
    pub game_id: Option<i64>,
    pub game: Option<String>,
    pub tag_ids: Vec<i64>,
}

#[derive(Clone, Debug)]
pub(crate) struct ExportPlan {
    clip_id: String,
    label: String,
    project: Project,
    settings: ExportSettings,
    upload: Option<UploadDetails>,
    delivery: DeliveryOption,
    /// Set when this plan creates an upload job before rendering.
    job_id: Option<JobId>,
}

pub struct ExportTask {
    pub progress: ExportProgress,
    pub label: String,
    pub cancellation: CancellationToken,
    receiver: Receiver<ExportMessage>,
    clip_id: String,
    upload: Option<UploadDetails>,
    job_id: Option<JobId>,
}

/// A smoothed live transfer sample for one active job.
#[derive(Clone, Copy, Debug)]
pub(crate) struct UploadSpeedSample {
    at: Instant,
    bytes: u64,
    speed_bps: f64,
}

/// A running "original + microphone" combine whose output feeds an upload job.
struct CombinedOriginalTask {
    job_id: JobId,
    clip_id: String,
    receiver: mpsc::Receiver<std::result::Result<PathBuf, String>>,
}

/// Recording whose separate microphone file needs an "Upload original" choice.
#[derive(Clone, Debug)]
pub(crate) struct PendingOriginalUpload {
    pub clip_id: String,
    pub title: String,
    pub companion: PathBuf,
    pub companion_audio: noisetoggle_clip_studio::companion_audio::CompanionAudio,
}

/// How a job's temporary export ended up.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportDisposition {
    /// A managed temporary export still exists (failed/cancelled or cleanup could not run).
    Kept,
    /// The managed temporary export was removed after a confirmed upload.
    Removed,
}

enum ExportMessage {
    Progress(ExportProgress),
    Finished(Result<ExportOutcome, String>),
}

pub(crate) enum MediaDownloadEvent {
    Progress(InstallProgress),
    Finished(Result<media_install::InstallOutcome, String>),
}

/// Background media download state owned by the UI thread.
pub(crate) struct MediaDownloadTask {
    pub(crate) receiver: Receiver<MediaDownloadEvent>,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) progress: Option<InstallProgress>,
    pub(crate) error: Option<String>,
}

pub struct UploadView {
    pub id: String,
    pub title: String,
    /// Fine-grained phase label shown to the user.
    pub stage_label: &'static str,
    pub stage: JobStage,
    pub detail: String,
    pub fraction: f32,
    /// The job has no reliable total yet; draw an indeterminate bar.
    pub indeterminate: bool,
    pub delivery: DeliveryOption,
    pub bytes_sent: u64,
    pub total_bytes: u64,
    pub speed_bps: Option<u64>,
    pub error: Option<String>,
    pub share_url: Option<String>,
    pub export_disposition: Option<ExportDisposition>,
    pub cleanup_warning: Option<String>,
    pub can_reveal: bool,
    pub can_retry: bool,
    pub can_cancel: bool,
    pub can_pause: bool,
    pub can_resume: bool,
}

pub struct FireshareConnection {
    pub message: String,
    pub default_folder: Option<String>,
    pub folders: Vec<String>,
    pub games: Vec<(u64, String)>,
    pub tags: Vec<(u64, String)>,
}

impl Studio {
    pub fn open(
        context: &eframe::CreationContext<'_>,
        root: &Path,
        media: MediaConfiguration,
        latest: bool,
        discover_common_folders: bool,
    ) -> Result<Self> {
        let MediaConfiguration {
            tools: media,
            location: media_location,
        } = media;
        let media_health = media_install::quick_health(&media_location.directory);
        let media_usable = media_health.usable();
        let media_consent_open = !media_usable;
        let media_health_rx = if matches!(media_health, MediaHealth::Checking) {
            let directory = media_location.directory.clone();
            let (sender, receiver) = mpsc::channel();
            std::thread::Builder::new()
                .name("clip-media-verify".into())
                .spawn(move || {
                    // Let the first frames and the initial library page finish
                    // before reading ~300 MB for verification.
                    std::thread::sleep(Duration::from_millis(1_500));
                    let _ = sender.send(media_install::check_health(&directory));
                })
                .ok();
            Some(receiver)
        } else {
            None
        };
        let (updater, update_config, update_preferences, updater_error) = {
            let repaint = context.egui_ctx.clone();
            match updates::start(root, move || repaint.request_repaint()) {
                Ok(updates::StartedUpdater {
                    controller,
                    config,
                    preferences,
                }) => (Some(controller), Some(config), preferences, None),
                Err(error) => (
                    None,
                    None,
                    UpdatePreferences::default(),
                    Some(format!("{error:#}")),
                ),
            }
        };
        ui::install_style(&context.egui_ctx);
        let storage = Storage::open(root)?;
        let preferences = storage
            .load_preferences::<Preferences>()
            .unwrap_or_default();
        let mut cache_config = CacheConfig::new(root.join("cache"));
        cache_config.ffmpeg = media.ffmpeg.clone();
        if preferences.cache_bytes > 0 {
            cache_config.max_bytes = preferences.cache_bytes;
        }
        let cache = Cache::new(cache_config)?;
        // Decode preview PNGs off the UI thread so a slow disk never stalls a
        // frame while thumbnails arrive.
        let (image_decode_tx, decode_jobs) = mpsc::channel();
        let (decode_results, image_decode_rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("clip-preview-decode".into())
            .spawn(move || image_decode_loop(decode_jobs, decode_results))
            .ok();
        // Build the installed-font catalog off the UI thread. The first text
        // overlay otherwise pays the registry/font-directory scan and font
        // parse inside a preview frame when it becomes visible.
        std::thread::Builder::new()
            .name("clip-font-warm".into())
            .spawn(|| noisetoggle_clip_studio::text_render::warm_fonts(&[]))
            .ok();
        crate::window_chrome::install(context, &context.egui_ctx);
        let preview_host = VideoHost::create(context).ok();
        let notifier = preview_host.as_ref().and_then(|host| {
            let handle = windows::Win32::Foundation::HWND(host.handle() as *mut _);
            noisetoggle_clip_studio::notification::ShellNotifier::new(handle).ok()
        });
        let hotkeys = native::HotkeyPreferences::load(root).unwrap_or_default();
        // Probing without the media runtime would only fail; wait until the
        // user installs the components (the download path starts the probe).
        let hardware_rx = media_usable.then(|| {
            let (hardware_sender, hardware_rx) = mpsc::channel();
            let probe = EncoderProbe::new(
                media.ffmpeg.clone(),
                media.ffprobe.clone(),
                root.join("encoder-capabilities.json"),
            );
            std::thread::spawn(move || {
                let result = probe
                    .load_or_probe(&AtomicBool::new(false))
                    .map_err(|error| error.to_string());
                let _ = hardware_sender.send(result);
            });
            hardware_rx
        });
        let library_path = root.join("library.sqlite3");
        let mut catalog_options = CatalogOptions::new(media.ffprobe.clone());
        catalog_options.include_common_folders = discover_common_folders;
        catalog_options.watch = true;
        // Scanning needs FFprobe. With the runtime missing, keep the existing
        // catalog visible and rescan once the components are installed.
        catalog_options.initial_scan = media_usable;
        let catalog = Catalog::open(&library_path, catalog_options)?;
        let (catalog_monitor_tx, catalog_monitor_rx) = mpsc::channel();
        let catalog_monitor_cancel = Arc::new(AtomicBool::new(false));
        {
            let monitor_catalog = catalog.clone();
            let monitor_cancel = Arc::clone(&catalog_monitor_cancel);
            std::thread::Builder::new()
                .name("clip-catalog-monitor".into())
                .spawn(move || {
                    while !monitor_cancel.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(120));
                        let events = monitor_catalog.poll_events();
                        let status = monitor_catalog
                            .status()
                            .map_err(|error| format!("{error:#}"));
                        if catalog_monitor_tx.send((events, status)).is_err() {
                            break;
                        }
                    }
                })
                .ok();
        }
        let discovered_roots = discover_common_folders
            .then(common_recording_folders)
            .unwrap_or_default();
        let mut startup_folder_error = None;
        for directory in &preferences.recording_directories {
            if discovered_roots
                .iter()
                .any(|root| normalize_directory(root) == normalize_directory(directory))
            {
                continue;
            }
            let already_present = catalog
                .folders()?
                .iter()
                .any(|folder| folder.path == *directory);
            if !already_present && let Err(error) = catalog.add_folder(directory) {
                startup_folder_error = Some(format!("{error:#}"));
            }
        }
        let folders = catalog.folders()?;
        let catalog_status = catalog.status()?;
        let folders_empty = folders.is_empty();
        let catalog_total = catalog_status.total;
        let catalog_busy = catalog_status.busy;
        let layout = preferences.library_layout;
        let sort = preferences.library_sort;
        let mut studio = Self {
            root: root.to_path_buf(),
            profile_isolated: !discover_common_folders,
            media,
            media_location,
            media_health,
            media_health_rx,
            media_consent_open,
            media_consent_dismissed: false,
            media_error: None,
            media_download: None,
            updater,
            update_config,
            update_preferences,
            updater_error,
            update_install_error: None,
            update_available_version: None,
            update_notice_version: None,
            update_handoff: false,
            storage,
            catalog,
            folders,
            catalog_status,
            catalog_monitor_rx,
            catalog_monitor_cancel,
            cache,
            preferences,
            tab: Tab::Library,
            layout,
            scope: LibraryScope::All,
            sort,
            search: String::new(),
            game_filter: None,
            source_filter: None,
            date_filter: DateFilter::Any,
            library_date_anchor_ms: chrono::Utc::now().timestamp_millis(),
            clips: Vec::new(),
            loaded_total: 0,
            library_page_rx: None,
            pending_library_page: None,
            library_query_generation: 0,
            selected: None,
            project: None,
            project_clip: None,
            editor_recording: None,
            draft_save_at: None,
            playhead_ms: 0,
            timeline_zoom: 1.0,
            timeline_snap: true,
            selected_segment: None,
            timeline_multi_selection: HashSet::new(),
            timeline_selection: TimelineSelection::new(),
            selected_overlay: None,
            new_overlay_text: String::new(),
            new_overlay_ms: 0,
            status: if folders_empty {
                "Add a recording folder in Settings to build the library.".to_owned()
            } else if catalog_total > 0 {
                format!(
                    "{} recording{} ready",
                    catalog_total,
                    if catalog_total == 1 { "" } else { "s" }
                )
            } else {
                "Scanning recording folders…".to_owned()
            },
            error: None,
            status_kind: StatusKind::Info,
            window_placement_applied: false,
            scanning: catalog_busy,
            startup_folder_error,
            scanned: false,
            thumbnails: HashMap::new(),
            timeline_previews: Vec::new(),
            timeline_preview_keys: Vec::new(),
            timeline_waveforms: HashMap::new(),
            waveform_drains: Vec::new(),
            stem_waveforms_wanted: false,
            stem_waveform_retry_at: None,
            image_decode_tx,
            image_decode_rx,
            timeline_preview_generation: 0,
            editor_open_epoch: 0,
            player: None,
            player_start: None,
            player_clip: None,
            playback_snapshot: Snapshot::default(),
            playback_segment: None,
            playback_source_position: 0.0,
            playback_poll_until: Instant::now(),
            playback_trace: PlaybackTrace::from_env(),
            trace_spans: FrameSpans::default(),
            trace_last_update: None,
            trace_seek_target: None,
            last_seek_at: None,
            playhead_seek_at: None,
            pending_exact_playhead: None,
            last_playhead_seek: None,
            cache_hold_until: Some(Instant::now() + Duration::from_millis(1200)),
            analysis_boot_at: None,
            cache_interactive: false,
            listening_volume: 1.0,
            listening_muted: false,
            preview_range: None,
            append_result: None,
            append_queue: VecDeque::new(),
            append_cursor: None,
            append_batch_total: 0,
            append_batch_done: 0,
            append_note: None,
            append_skipped: None,
            picker_open: false,
            playback_error: None,
            preview_fullscreen: false,
            live_effects: None,
            preview_source_sizes: HashMap::new(),
            live_effects_dirty: true,
            live_effects_next_update: Instant::now(),
            live_effects_copyback_requested: None,
            preview_text_position: None,
            preview_blur_region: None,
            blur_preview: BlurPreview::default(),
            crop_preview: false,
            crop_preview_segment: None,
            preview_selection: None,
            gap_playback: None,
            gap_overlay: None,
            playback_path: None,
            playback_rate: 1.0,
            playback_finished: false,
            playback_handoff: false,
            requested_pause: true,
            trim_preview: false,
            preview_solo: None,
            audition_start_pending: false,
            live_audio_graph: None,
            live_audio_dirty: true,
            live_audio_next_update: Instant::now(),
            live_audio_apply_now: false,
            live_audio_next_reload: Instant::now(),
            preview_host,
            notifier,
            hardware_catalog: None,
            hardware_rx,
            export_tasks: Vec::new(),
            pending_exports: VecDeque::new(),
            queued_exports: VecDeque::new(),
            export_confirmation: None,
            uploads: None,
            upload_jobs: Vec::new(),
            upload_events: None,
            known_upload_states: HashMap::new(),
            upload_speeds: HashMap::new(),
            persisted_shares: Vec::new(),
            last_upload_submit: None,
            pending_original_upload: None,
            combined_original_tasks: Vec::new(),
            removed_recordings: None,
            token_present: false,
            connection_rx: None,
            fireshare_folders: Vec::new(),
            fireshare_games: Vec::new(),
            fireshare_tags: Vec::new(),
            confirm_delete: None,
            confirm_start_new_edit: false,
            share_confirmation: None,
            preview_export_options: None,
            rename_target: None,
            rename_text: String::new(),
            rename_also_file: false,
            date_edit_id: None,
            date_edit_text: String::new(),
            game_edit_id: None,
            game_edit_text: String::new(),
            settings_new_directory: String::new(),
            settings_token: String::new(),
            settings_token_dirty: false,
            settings_preset_name: String::new(),
            last_request_poll: Instant::now() - Duration::from_secs(1),
            startup_latest_pending: latest,
            pending_latest_confirmation: false,
            hotkeys,
            hotkeys_dirty: false,
            uploads_revision: 0,
            last_upload_refresh: Instant::now(),
            pending_clipboard: None,
            confirm_exit: false,
            closing_after_cancel: false,
            cancel_deadline: None,
            continue_jobs_then_exit: false,
            qa: qa::QaScript::from_env(),
        };
        studio.sync_hotkey_environment();
        studio.reload_page(false);
        studio.initialize_uploads();
        // QA-only screenshot hook; has no effect unless the variable is set.
        if let Some(zoom) = std::env::var_os("NOISETOGGLE_CLIP_STUDIO_QA_ZOOM")
            && let Some(zoom) = zoom
                .to_str()
                .and_then(|value| value.parse::<f32>().ok())
                .filter(|zoom| (0.1..=2.0).contains(zoom))
        {
            context.egui_ctx.set_zoom_factor(zoom);
        }
        if let Some(panel) = std::env::var_os("NOISETOGGLE_CLIP_STUDIO_QA_PANEL") {
            match panel.to_str() {
                Some("about") => {
                    studio.tab = Tab::Settings;
                    studio.media_consent_open = false;
                    crate::ui::open_settings_about(&context.egui_ctx);
                }
                Some("media") => studio.media_consent_open = true,
                _ => {}
            }
        }
        Ok(studio)
    }

    pub fn refresh(&mut self) {
        self.rescan_library();
    }

    pub fn rescan_library(&mut self) {
        match self.catalog.rescan() {
            Ok(()) => {
                self.scanning = true;
                self.set_status("Scanning recording folders…".to_owned());
                self.error = None;
            }
            Err(error) => self.set_error(error),
        }
    }

    pub fn select_clip(&mut self, id: &str) {
        self.selected = Some(id.to_owned());
    }

    pub fn open_editor(&mut self, id: &str) {
        let started = Instant::now();
        self.open_editor_inner(id);
        self.trace_spans.open_ms = self
            .trace_spans
            .open_ms
            .max(started.elapsed().as_secs_f64() * 1_000.0);
    }

    fn open_editor_inner(&mut self, id: &str) {
        let Some(mut clip) = self.clips.iter().find(|clip| clip.id == id).cloned() else {
            return;
        };
        load_trace::begin();
        load_trace!(
            "open-request",
            "clip={} audio_tracks={}",
            clip.id,
            clip.audio_tracks
        );
        // Re-check the file before building the project: the stored status may
        // be stale after a folder removal, disconnect or external replacement.
        match self.catalog.resolve_source(&clip.id) {
            Ok(source) if source.exists && source.identity_matches => clip.path = source.path,
            Ok(source) if source.exists => {
                self.set_error(
                    "The recording was replaced on disk. Rescan the library before opening it.",
                );
                return;
            }
            Ok(_) => {
                self.set_error(
                    "The recording file is missing. Reconnect the drive or remove the entry from the library.",
                );
                return;
            }
            Err(error) => {
                self.set_error(format!("Could not open the recording: {error}"));
                return;
            }
        }
        if let Err(error) = self.flush_pending_draft() {
            self.set_error(error);
            return;
        }
        // Re-probe this one recording before building the project when the
        // stored labels predate the extended audio metadata (generic
        // `Audio N`/`SoundHandler`), or when the file's identity (size +
        // modification time) no longer matches the stamp stored with the row
        // and the names may describe an older version of the file. An
        // unchanged, already-repaired row is never probed.
        let audio_identity_changed = noisetoggle_clip_studio::library::audio_metadata_file_changed(
            &clip.path,
            clip.size_bytes,
            clip.modified_ns,
        );
        let reprobe_started = Instant::now();
        if (clip.audio_metadata_stale || audio_identity_changed)
            && let Ok(Some(tracks)) = self.catalog.refresh_audio_tracks(&clip.path)
        {
            load_trace!(
                "ffprobe-reprobe",
                "tracks={} ms={:.0}",
                tracks.len(),
                reprobe_started.elapsed().as_secs_f64() * 1_000.0
            );
            clip.audio_metadata_stale = false;
            clip.audio_tracks = tracks.len();
            clip.initial_audio_tracks =
                noisetoggle_clip_studio::library::initial_audio_track_settings_from_sources(
                    &tracks,
                );
            if let Some(stored) = self.clips.iter_mut().find(|stored| stored.id == clip.id) {
                stored.audio_metadata_stale = false;
                stored.audio_tracks = clip.audio_tracks;
                stored
                    .initial_audio_tracks
                    .clone_from(&clip.initial_audio_tracks);
            }
        }
        match self.load_project(&clip) {
            Ok(mut project) => {
                // A saved draft keeps whatever labels it was created with.
                // Adopt the file's real names for tracks still using the
                // generic fallback; user-chosen names stay untouched.
                let healed_audio_names =
                    adopt_source_audio_names(&mut project, &clip.path, &clip.initial_audio_tracks);
                self.selected = Some(id.to_owned());
                self.cancel_append();
                self.project = Some(project);
                if healed_audio_names {
                    // A draft keeps its old labels until it is written back, so
                    // schedule one autosave even when the user makes no edit.
                    self.draft_save_at = Some(Instant::now() + Duration::from_millis(180));
                }
                self.stem_waveforms_wanted = false;
                self.stem_waveform_retry_at = None;
                // Sibling work from the previous recording is no longer
                // visible; stop it instead of letting it read the disk.
                self.waveform_drains.clear();
                self.editor_open_epoch = self.editor_open_epoch.wrapping_add(1);
                // A permanent extraction failure from an earlier visit gets
                // one fresh attempt per open.
                self.timeline_waveforms
                    .retain(|_, entry| !matches!(entry, TimelineWaveformEntry::Failed { .. }));
                if let Some(project) = &self.project
                    && !project.overlays.is_empty()
                {
                    // Resolve this project's font faces before playback reaches
                    // each text overlay boundary.
                    let overlays = project.overlays.clone();
                    std::thread::Builder::new()
                        .name("clip-font-warm-project".into())
                        .spawn(move || noisetoggle_clip_studio::text_render::warm_fonts(&overlays))
                        .ok();
                }
                self.preview_source_sizes.clear();
                self.project_clip = Some(id.to_owned());
                self.editor_recording = Some(clip.clone());
                // Give the preview's first decode the disk to itself; timeline
                // thumbnails and the waveform follow once it is on screen.
                self.cache_hold_until = Some(Instant::now() + Duration::from_millis(1500));
                self.cache.set_interactive(true);
                self.cache_interactive = true;
                self.playhead_ms = 0;
                self.selected_segment = Some(0);
                self.timeline_multi_selection.clear();
                self.timeline_selection.clear();
                self.timeline_selection
                    .select(TimelineItem::Video { segment: 0 });
                self.selected_overlay = None;
                self.preview_solo = None;
                self.audition_start_pending = false;
                self.preview_export_options = None;
                self.preview_text_position = None;
                self.preview_blur_region = None;
                self.reset_blur_preview();
                self.requested_pause = true;
                self.playback_finished = false;
                self.trim_preview = false;
                if let Some(player) = &self.player {
                    let _ = player.send(PlayerCommand::Pause(true));
                }
                self.new_overlay_ms = 0;
                self.tab = Tab::Editor;
                self.set_status(format!("Editing {}", clip.title));
                load_trace!(
                    "project-set",
                    "segments={} duration_ms={}",
                    self.project
                        .as_ref()
                        .map_or(0, |project| project.segments.len()),
                    self.project.as_ref().map_or(0, Project::duration_ms)
                );
                if let Err(error) = self.ensure_player(&clip) {
                    self.set_error(error);
                }
                self.refresh_timeline_previews();
            }
            Err(error) => self.set_error(error),
        }
    }

    /// Builds the complete, unedited project for one recording.
    ///
    /// First-time opening and "Start new edit" share this constructor, so a
    /// reset produces exactly the project a fresh import would.
    fn fresh_project(clip: &Clip) -> Project {
        let mut project = Project::new(clip.path.clone(), clip.duration_ms);
        if let Some(segment) = project.segments.first_mut() {
            segment.audio_tracks.clone_from(&clip.initial_audio_tracks);
            segment.source_fps = clip.fps;
        }
        project
    }

    fn load_project(&self, clip: &Clip) -> Result<Project> {
        if let Some(mut draft) = self.storage.load_draft::<Project>(&clip.id)?
            && !draft.segments.is_empty()
        {
            self.apply_recording_companion(&mut draft, clip);
            noisetoggle_clip_studio::project::refresh_companions(&mut draft);
            draft.validate()?;
            return Ok(draft);
        }
        let mut project = Self::fresh_project(clip);
        self.apply_recording_companion(&mut project, clip);
        noisetoggle_clip_studio::project::refresh_companions(&mut project);
        Ok(project)
    }

    /// Restores the recording's recording-owned microphone file onto the
    /// project's own segments.
    ///
    /// The association lives in two places: the library row (automatic
    /// detection) and each segment (the draft, which also keeps a manual
    /// choice). Reconciling here means an old draft gains the microphone, a
    /// moved/replaced file updates its identity, and a manual choice is never
    /// overwritten by automatic detection. `refresh_companions` then marks a
    /// missing file unavailable without dropping the association.
    fn apply_recording_companion(&self, project: &mut Project, clip: &Clip) {
        let Ok(Some(recording)) = self.catalog.recording(&clip.id) else {
            return;
        };
        let path = recording.path.clone();
        noisetoggle_clip_studio::project::reconcile_recording_companion(
            project,
            &path,
            recording.companion_audio,
        );
    }

    /// Opens an edit by recording id even when that recording is not on the
    /// current library page (removed folders and excluded rows keep drafts).
    pub(crate) fn open_recording_edit(&mut self, recording_id: &str) -> Result<()> {
        self.open_recording_edit_with(recording_id, None)
    }

    fn open_recording_edit_with(&mut self, recording_id: &str, clip: Option<Clip>) -> Result<()> {
        let injected = !self.clips.iter().any(|clip| clip.id == recording_id);
        if injected {
            let clip = match clip {
                Some(clip) => clip,
                None => self.recording_clip_for_edit(recording_id)?,
            };
            self.clips.push(clip);
        }
        self.open_editor(recording_id);
        if injected {
            self.clips.retain(|clip| clip.id != recording_id);
            if self.selected.as_deref() == Some(recording_id) {
                self.selected = None;
            }
        }
        if self.project_clip.as_deref() == Some(recording_id) {
            Ok(())
        } else {
            Err(anyhow!("Could not open this saved edit"))
        }
    }

    /// A clip for opening an edit whose recording may no longer be in the
    /// library. Falls back to the draft's own source metadata so an orphaned
    /// saved edit still opens (and reports a missing file) instead of failing.
    fn recording_clip_for_edit(&self, recording_id: &str) -> Result<Clip> {
        if let Some(recording) = self.catalog.recording(recording_id)? {
            return Ok(clip_from_recording(recording));
        }
        let project = self
            .storage
            .load_draft::<Project>(recording_id)?
            .with_context(|| format!("Recording {recording_id} is no longer in the library"))?;
        clip_from_saved_project(recording_id, &project)
            .with_context(|| format!("Saved edit {recording_id} has no source recording"))
    }

    /// Opens a saved edit from the Projects scope or the context menu.
    pub(crate) fn open_saved_project(&mut self, recording_id: &str) -> Result<()> {
        if !self.storage.has_draft(recording_id)? {
            anyhow::bail!("There is no saved edit for this recording");
        }
        self.open_recording_edit(recording_id)
    }

    /// Discards a recording's saved draft and opens the untouched original.
    /// Only the draft row is deleted; recording files and exports are kept.
    pub(crate) fn discard_saved_edit_and_open_new(&mut self, recording_id: &str) -> Result<()> {
        self.flush_pending_draft()?;
        if self.project_clip.as_deref() == Some(recording_id) {
            self.start_new_edit()?;
            // `start_new_edit` schedules a write of the new default project;
            // the user chose to discard, so cancel it and remove the row.
            self.draft_save_at = None;
            self.storage.delete_draft(recording_id)?;
            return Ok(());
        }
        // Capture a clip before deleting the draft: when the library row is
        // gone, the draft itself is the only remaining source metadata.
        let fallback = if self.clips.iter().any(|clip| clip.id == recording_id) {
            None
        } else {
            self.recording_clip_for_edit(recording_id).ok()
        };
        self.storage.delete_draft(recording_id)?;
        self.open_recording_edit_with(recording_id, fallback)
    }

    /// Removes only the saved draft row. When that recording is open, the
    /// in-memory edit stays visible but any pending autosave is cancelled so
    /// the removed row is not recreated immediately.
    pub(crate) fn remove_saved_edit(&mut self, recording_id: &str) -> Result<()> {
        let removed = self.storage.delete_draft(recording_id)?;
        if self.project_clip.as_deref() == Some(recording_id) {
            self.draft_save_at = None;
        }
        if removed {
            self.set_success("Saved edit removed");
        } else {
            self.set_status("There was no saved edit to remove");
        }
        Ok(())
    }

    /// Re-reads the open recording's probed stream names after a background
    /// re-probe. Results are matched by recording id and only that recording's
    /// own segments are touched, so another project's metadata cannot leak in.
    fn refresh_open_project_audio_names(&mut self) {
        let Some(active) = self.project_clip.clone() else {
            return;
        };
        let Some(project) = self.project.as_mut() else {
            return;
        };
        let Ok(Some(recording)) = self.catalog.recording(&active) else {
            return;
        };
        let sources = noisetoggle_clip_studio::library::initial_audio_track_settings_from_sources(
            &recording.audio_tracks,
        );
        let healed = adopt_source_audio_names(project, &recording.path, &sources);
        // A recording whose microphone file was detected, replaced or removed
        // since the draft was written heals here too.
        let companion_healed = noisetoggle_clip_studio::project::reconcile_recording_companion(
            project,
            &recording.path,
            recording.companion_audio.clone(),
        );
        let companion_refreshed = noisetoggle_clip_studio::project::refresh_companions(project);
        if healed || companion_healed || companion_refreshed {
            // Persist the names/association the background migration recovered.
            self.draft_save_at = Some(Instant::now() + Duration::from_millis(180));
        }
    }

    /// Number of distinct recordings in the open edit beyond its original.
    pub(crate) fn added_recording_count(&self) -> usize {
        let (Some(project), Some(primary)) = (&self.project, self.editor_clip()) else {
            return 0;
        };
        let mut other: Vec<&Path> = Vec::new();
        for segment in &project.segments {
            if segment.path == primary.path {
                continue;
            }
            if !other.contains(&segment.path.as_path()) {
                other.push(segment.path.as_path());
            }
        }
        other.len()
    }

    /// Restores the complete original recording as a single undoable edit.
    ///
    /// Clears trims, splits, gaps, crop and transform, blur regions, text
    /// overlays, clip speed and individual audio settings, and removes any
    /// clips added from other recordings. Undo restores the previous edit
    /// exactly. Recording files and other drafts are never touched.
    pub(crate) fn start_new_edit(&mut self) -> Result<()> {
        let Some(clip) = self.editor_clip().cloned() else {
            anyhow::bail!("Open a recording in the editor before starting a new edit");
        };
        let mut fresh = Self::fresh_project(&clip);
        self.apply_recording_companion(&mut fresh, &clip);
        noisetoggle_clip_studio::project::refresh_companions(&mut fresh);
        let Some(project) = self.project.as_mut() else {
            anyhow::bail!("No editing project is open");
        };
        project.reset_to(fresh)?;
        self.selected_segment = Some(0);
        self.timeline_multi_selection.clear();
        self.timeline_selection.clear();
        self.timeline_selection
            .select(TimelineItem::Video { segment: 0 });
        self.selected_overlay = None;
        self.new_overlay_ms = 0;
        self.preview_solo = None;
        self.preview_text_position = None;
        self.preview_blur_region = None;
        self.reset_blur_preview();
        self.set_playhead(0);
        self.live_effects_dirty = true;
        self.save_editor_now();
        self.set_success(format!("Started a new edit from {}", clip.title));
        Ok(())
    }

    pub fn save_project(&mut self) -> Result<()> {
        let (Some(project), Some(clip_id)) = (&self.project, &self.project_clip) else {
            anyhow::bail!("No editing project is open");
        };
        project.validate()?;
        self.storage.save_draft(clip_id, project)?;
        self.draft_save_at = None;
        Ok(())
    }

    fn flush_pending_draft(&mut self) -> Result<()> {
        if self.draft_save_at.is_some() && self.project.is_some() {
            self.save_project()?;
        }
        Ok(())
    }

    pub fn save_preferences(&mut self) -> Result<()> {
        self.sync_hotkey_environment();
        self.hotkeys.save(&self.root)?;
        self.storage.save_preferences(&self.preferences)?;
        Ok(())
    }

    pub(crate) fn remember_timeline_height(&mut self, height: f32) {
        if !height.is_finite() || height <= 0.0 {
            return;
        }
        let height = height.round();
        if self.preferences.timeline_panel_height == Some(height) {
            return;
        }
        let mut preferences = self.preferences.clone();
        preferences.timeline_panel_height = Some(height);
        match self.storage.save_preferences(&preferences) {
            Ok(()) => self.preferences.timeline_panel_height = Some(height),
            Err(error) => self.set_error(error),
        }
    }

    /// Persists the presentation-only track heights currently on `preferences`.
    pub(crate) fn save_track_heights(&mut self) {
        let preferences = self.preferences.clone();
        if let Err(error) = self.storage.save_preferences(&preferences) {
            self.set_error(error);
        }
    }

    pub fn save_hotkeys(&mut self) -> Result<()> {
        self.sync_hotkey_environment();
        self.hotkeys.save(&self.root)?;
        self.hotkeys_dirty = false;
        self.set_success("Keyboard shortcuts saved".to_owned());
        Ok(())
    }

    fn sync_hotkey_environment(&mut self) {
        self.preferences.recording_directories = self
            .folders
            .iter()
            .map(|folder| folder.path.clone())
            .collect();
        self.hotkeys.recording_directories = self.preferences.recording_directories.clone();
        self.hotkeys.monitor_while_closed = self.preferences.monitor_while_closed;
        self.hotkeys.notify_recordings = self.preferences.notifications;
    }

    pub fn clean_cache(&mut self) -> Result<(usize, u64)> {
        let stats = self
            .cache
            .cleanup()
            .map_err(|error| anyhow::anyhow!(error))?;
        self.thumbnails.clear();
        Ok((stats.removed, stats.bytes_removed))
    }

    pub fn token_configured(&self) -> bool {
        self.token_present
    }

    fn initialize_uploads(&mut self) {
        self.token_present = false;
        let Ok(server) = ServerAddress::parse(&self.preferences.fireshare_url) else {
            return;
        };
        let store = match self.upload_token_store(&server) {
            Ok(store) => store,
            Err(error) => return self.set_error(error),
        };
        let Some(token) = store.load().ok().flatten() else {
            return;
        };
        self.token_present = true;
        let client = match FireshareClient::new(server, token) {
            Ok(client) => client,
            Err(error) => {
                self.set_error(error);
                return;
            }
        };
        let mut config = UploadQueueConfig::new(self.preferences.fireshare_url.clone());
        config.temp_export_root = Some(self.root.join("temp-exports"));
        if self.preferences.chunk_bytes > 0 {
            config.chunk_size = self.preferences.chunk_bytes;
        }
        let bandwidth_bytes_per_second = self.preferences.upload_bandwidth_kib.saturating_mul(1024);
        if bandwidth_bytes_per_second > 0 {
            config.single_upload_threshold = 0;
        }
        let transport = Arc::new(
            noisetoggle_clip_studio::queue::FireshareUploadTransport::new(client)
                .with_bandwidth(bandwidth_bytes_per_second),
        );
        if let Some(queue) = &self.uploads {
            match queue.reconfigure(config, transport) {
                Ok(()) => self.refresh_uploads(),
                Err(error) => self.set_error(error),
            }
            return;
        }
        match UploadQueue::open(&self.root, config, transport) {
            Ok(queue) => {
                self.upload_events = Some(queue.subscribe());
                self.uploads = Some(queue);
                self.refresh_uploads();
            }
            Err(error) => self.set_error(error),
        }
    }

    fn upload_token_store(&self, server: &ServerAddress) -> Result<UploadTokenStore> {
        let profile = self
            .profile_isolated
            .then(|| isolated_credential_profile(&self.root));
        UploadTokenStore::for_server_with_profile(server, profile.as_deref())
            .map_err(|error| anyhow::anyhow!(error))
    }

    pub fn apply_upload_settings(&mut self) {
        if self.upload_jobs.iter().any(UploadJob::is_active) {
            self.set_status("Upload settings will apply after active transfers finish".to_owned());
        } else {
            self.initialize_uploads();
        }
    }

    pub fn save_fireshare_token(&mut self) {
        let server = match ServerAddress::parse(&self.preferences.fireshare_url) {
            Ok(server) => server,
            Err(error) => return self.set_error(error),
        };
        let token = match UploadToken::new(self.settings_token.trim()) {
            Ok(token) => token,
            Err(error) => return self.set_error(error),
        };
        let store = match self.upload_token_store(&server) {
            Ok(store) => store,
            Err(error) => return self.set_error(error),
        };
        if let Err(error) = store.save(&token) {
            self.set_error(error);
            return;
        }
        self.settings_token.clear();
        self.settings_token_dirty = false;
        self.token_present = true;
        self.set_success("FireShare upload token saved securely".to_owned());
        self.initialize_uploads();
    }

    pub fn test_fireshare_connection(&mut self) {
        let server = match ServerAddress::parse(&self.preferences.fireshare_url) {
            Ok(server) => server,
            Err(error) => return self.set_error(error),
        };
        let store = match self.upload_token_store(&server) {
            Ok(store) => store,
            Err(error) => return self.set_error(error),
        };
        let token = match store.load() {
            Ok(Some(token)) => token,
            Ok(None) => {
                return self
                    .set_error("Save a FireShare upload token before testing the connection.");
            }
            Err(error) => return self.set_error(error),
        };
        let client = match FireshareClient::new(server, token) {
            Ok(client) => client,
            Err(error) => return self.set_error(error),
        };
        let (sender, receiver) = mpsc::channel();
        self.connection_rx = Some(receiver);
        self.set_status("Testing FireShare connection…".to_owned());
        std::thread::spawn(move || {
            let result = client
                .token_status()
                .map_err(|error| error.to_string())
                .and_then(|status| {
                    let message = if status.username.trim().is_empty() {
                        "Connected to FireShare".to_owned()
                    } else {
                        format!("Connected as {}", status.username)
                    };
                    let options = client.upload_options().map_err(|error| error.to_string())?;
                    Ok(FireshareConnection {
                        message,
                        default_folder: options.default_folder,
                        folders: options.folders.video,
                        games: options
                            .games
                            .into_iter()
                            .map(|game| (game.id, game.name))
                            .collect(),
                        tags: options
                            .tags
                            .unwrap_or_default()
                            .into_iter()
                            .map(|tag| (tag.id, tag.name))
                            .collect(),
                    })
                });
            let _ = sender.send(result);
        });
    }

    fn refresh_uploads(&mut self) {
        let jobs = self
            .uploads
            .as_ref()
            .and_then(|queue| queue.list_jobs().ok());
        let Some(jobs) = jobs else {
            return;
        };
        let announce = !self.known_upload_states.is_empty();
        let mut newest_job_per_clip = HashSet::new();
        for job in &jobs {
            let id = job.id.as_str().to_owned();
            let previous = self.known_upload_states.insert(id.clone(), job.status);
            let clip_id = job.request.source_clip_id.clone().or_else(|| {
                self.catalog
                    .recording_by_path(&job.request.source_path)
                    .ok()
                    .flatten()
                    .map(|recording| recording.id)
            });
            let newest_for_clip = clip_id
                .as_ref()
                .is_none_or(|clip_id| newest_job_per_clip.insert(clip_id.clone()));
            if previous != Some(job.status) && newest_for_clip {
                let library_status = match job.status {
                    noisetoggle_clip_studio::queue::UploadStatus::Pending => {
                        Some(noisetoggle_clip_studio::library::UploadStatus::Pending)
                    }
                    noisetoggle_clip_studio::queue::UploadStatus::Uploading => {
                        Some(noisetoggle_clip_studio::library::UploadStatus::Uploading)
                    }
                    noisetoggle_clip_studio::queue::UploadStatus::Processing => {
                        Some(noisetoggle_clip_studio::library::UploadStatus::Processing)
                    }
                    noisetoggle_clip_studio::queue::UploadStatus::Completed => {
                        Some(noisetoggle_clip_studio::library::UploadStatus::Completed)
                    }
                    noisetoggle_clip_studio::queue::UploadStatus::Failed => {
                        Some(noisetoggle_clip_studio::library::UploadStatus::Failed)
                    }
                    noisetoggle_clip_studio::queue::UploadStatus::Paused => {
                        Some(noisetoggle_clip_studio::library::UploadStatus::Paused)
                    }
                    noisetoggle_clip_studio::queue::UploadStatus::Canceled => {
                        Some(noisetoggle_clip_studio::library::UploadStatus::Canceled)
                    }
                };
                if let Some(library_status) = library_status
                    && let Some(clip_id) = clip_id.as_deref()
                {
                    let _ = self.catalog.set_upload_state(
                        clip_id,
                        library_status,
                        job.share_url.as_deref(),
                    );
                    if let Some(clip) = self.clips.iter_mut().find(|clip| clip.id == clip_id) {
                        clip.upload_status = library_upload_label(library_status).to_owned();
                        if job.share_url.is_some() {
                            clip.share_url = job.share_url.clone();
                        }
                    }
                }
            }
            if announce
                && job.status == noisetoggle_clip_studio::queue::UploadStatus::Completed
                && previous != Some(job.status)
                && let Some(url) = &job.share_url
            {
                if self.preferences.auto_copy_link {
                    self.pending_clipboard = Some(url.clone());
                }
                if self.preferences.notifications
                    && let Some(notifier) = &mut self.notifier
                {
                    let title = job
                        .share_title
                        .as_deref()
                        .or(job.request.title.as_deref())
                        .unwrap_or("Clip Studio recording");
                    let _ = notifier.notify(
                        noisetoggle_clip_studio::notification::ShellNotification::ShareCompleted {
                            title,
                            url: Some(url),
                        },
                    );
                }
            }
        }
        self.upload_jobs = jobs;
        self.persisted_shares = self
            .uploads
            .as_ref()
            .and_then(|queue| queue.list_shares().ok())
            .map(|shares| {
                shares
                    .into_iter()
                    .map(|share| {
                        (
                            share.title.unwrap_or_else(|| "Shared recording".to_owned()),
                            share.url,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.uploads_revision = self.uploads_revision.wrapping_add(1);
    }

    fn enqueue_upload(
        &mut self,
        path: PathBuf,
        details: UploadDetails,
        clip_id: &str,
        delivery: DeliveryOption,
    ) -> Result<()> {
        let Some(queue) = self.uploads.as_ref() else {
            anyhow::bail!("Configure a FireShare server and save an upload token first")
        };
        let signature = format!("{}|{}|{}", path.display(), clip_id, delivery.as_str());
        if self
            .last_upload_submit
            .as_ref()
            .is_some_and(|(at, previous)| {
                *previous == signature && at.elapsed() < Duration::from_millis(800)
            })
        {
            return Ok(());
        }
        self.last_upload_submit = Some((Instant::now(), signature));
        if let Some(existing) = queue.active_job_for_source(&path)? {
            self.focus_upload_job(existing.as_str());
            self.set_status("That upload is already running.".to_owned());
            return Ok(());
        }
        let mut request = UploadRequest::new(path);
        request.source_clip_id = Some(clip_id.to_owned());
        request.title = Some(details.title);
        request.folder = details.folder;
        request.game_id = details.game_id;
        request.game = details.game;
        request.tag_ids = details.tag_ids;
        request.delivery = delivery;
        let job = queue.enqueue(request)?;
        let _ = self.catalog.set_upload_state(
            clip_id,
            noisetoggle_clip_studio::library::UploadStatus::Pending,
            None,
        );
        if let Some(clip) = self.clips.iter_mut().find(|clip| clip.id == clip_id) {
            clip.upload_status =
                library_upload_label(noisetoggle_clip_studio::library::UploadStatus::Pending)
                    .to_owned();
            clip.share_url = None;
        }
        self.refresh_uploads();
        self.focus_upload_job(job.as_str());
        self.set_success("Upload queued. Follow it on the Uploads page.".to_owned());
        Ok(())
    }

    /// Switches to Uploads and marks the job as the current focus without
    /// touching the editor project, playback, or any unsaved edits.
    fn focus_upload_job(&mut self, id: &str) {
        self.tab = Tab::Uploads;
        self.set_status(format!("Upload {id} is in progress"));
    }

    /// Opens Explorer with the retained managed export selected.
    pub fn reveal_retained_export(&mut self, id: &str) {
        let Some(job) = self.upload_jobs.iter().find(|job| job.id.as_str() == id) else {
            return;
        };
        let Some(path) = job.owned_export_path.as_deref() else {
            return;
        };
        if !path.exists() {
            self.set_error("The retained export is no longer on disk.");
            return;
        }
        // Explorer selects the file when it is passed after /select,.
        let _ = std::process::Command::new("explorer.exe")
            .arg(format!("/select,{}", path.display()))
            .spawn();
    }

    /// Removes owned temporary exports of failed or cancelled jobs.
    pub fn cleanup_retained_exports(&mut self) {
        let Some(queue) = self.uploads.as_ref() else {
            return;
        };
        match queue.cleanup_retained_exports() {
            Ok(report) => {
                let removed = report.removed.len();
                if let Some((_, reason)) = report.skipped.first() {
                    self.set_error(format!("Removed {removed} retained export(s). {}", reason));
                } else if report.warnings.is_empty() {
                    self.set_success(format!(
                        "Removed {removed} retained export{}",
                        if removed == 1 { "" } else { "s" }
                    ));
                } else {
                    self.set_status(format!(
                        "Removed {removed} retained export(s). {}",
                        report.warnings.join(" ")
                    ));
                }
                self.refresh_uploads();
            }
            Err(error) => self.set_error(format!("{error:#}")),
        }
    }

    /// Deletes completed job rows. The files themselves are never touched.
    pub fn clear_completed_uploads(&mut self) {
        let Some(queue) = self.uploads.as_ref() else {
            return;
        };
        match queue.clear_completed_jobs() {
            Ok(0) => self.set_status("No completed uploads to clear.".to_owned()),
            Ok(removed) => {
                self.set_success(format!(
                    "Cleared {removed} completed upload{}",
                    if removed == 1 { "" } else { "s" }
                ));
                self.known_upload_states.clear();
                self.refresh_uploads();
            }
            Err(error) => self.set_error(format!("{error:#}")),
        }
    }

    pub fn retained_export_count(&self) -> usize {
        self.upload_jobs
            .iter()
            .filter(|job| {
                job.owned_export_path.as_deref().is_some_and(Path::exists)
                    && matches!(
                        job.status,
                        noisetoggle_clip_studio::queue::UploadStatus::Failed
                            | noisetoggle_clip_studio::queue::UploadStatus::Canceled
                    )
            })
            .count()
    }

    pub fn completed_upload_count(&self) -> usize {
        self.upload_jobs
            .iter()
            .filter(|job| {
                job.status == noisetoggle_clip_studio::queue::UploadStatus::Completed
                    && job.owned_export_path.is_none()
            })
            .count()
    }

    pub fn start_original_upload(&mut self) {
        let clip_id = original_upload_source_id(
            self.tab,
            self.project_clip.as_deref(),
            self.selected.as_deref(),
        )
        .map(str::to_owned);
        let Some(clip_id) = clip_id else {
            self.set_error("Select a recording before uploading.");
            return;
        };
        self.start_original_upload_id(&clip_id);
    }

    pub fn start_original_upload_id(&mut self, clip_id: &str) {
        let Some(clip) = self.clips.iter().find(|clip| clip.id == clip_id).cloned() else {
            self.set_error("The recording to upload is no longer in the library.");
            return;
        };
        // Re-check the disk rather than trusting a possibly stale stored status.
        let source = self
            .catalog
            .resolve_source(clip_id)
            .ok()
            .filter(|source| source.exists && source.identity_matches)
            .map(|source| source.path);
        let Some(source) = source else {
            self.set_error(
                "The recording file is missing or was replaced; rescan it before uploading.",
            );
            return;
        };
        if let Some(existing) = self.uploads.as_ref().and_then(|queue| {
            queue
                .active_job_for_clip(clip_id, DeliveryOption::UploadOriginal)
                .ok()
                .flatten()
        }) {
            self.focus_upload_job(existing.as_str());
            self.set_status("That recording is already uploading.".to_owned());
            return;
        }
        // The catalog stores the positively identified separate microphone
        // (`Recording::companion_audio`); ambiguous files are never attached.
        let companion_audio = self
            .catalog
            .recording(clip_id)
            .ok()
            .flatten()
            .and_then(|recording| recording.companion_audio)
            .filter(|companion| companion.path.is_file());
        if let Some(companion_audio) = companion_audio {
            self.pending_original_upload = Some(PendingOriginalUpload {
                clip_id: clip.id.clone(),
                title: clip.title.clone(),
                companion: companion_audio.path.clone(),
                companion_audio,
            });
            self.tab = Tab::Uploads;
            self.set_status("Choose how the microphone track should be handled.".to_owned());
            return;
        }
        let details = self.default_upload_details(&clip);
        if let Err(error) =
            self.enqueue_upload(source, details, &clip.id, DeliveryOption::UploadOriginal)
        {
            self.set_error(error);
        }
    }

    /// Confirms "Upload original video only" for a recording with a separate
    /// microphone file.
    pub fn confirm_original_upload_without_microphone(&mut self) {
        let Some(pending) = self.pending_original_upload.take() else {
            return;
        };
        let Some(clip) = self
            .clips
            .iter()
            .find(|clip| clip.id == pending.clip_id)
            .cloned()
        else {
            self.set_error("The recording to upload is no longer in the library.");
            return;
        };
        let source = self
            .catalog
            .resolve_source(&clip.id)
            .ok()
            .filter(|source| source.exists && source.identity_matches)
            .map(|source| source.path);
        let Some(source) = source else {
            self.set_error("The recording file is missing or was replaced.");
            return;
        };
        let details = self.default_upload_details(&clip);
        if let Err(error) =
            self.enqueue_upload(source, details, &clip.id, DeliveryOption::UploadOriginal)
        {
            self.set_error(error);
        }
    }

    /// Confirms "Upload with microphone". This needs the combined-original
    /// export path (W7: `export::combined_original_job`).
    pub fn confirm_original_upload_with_microphone(&mut self) {
        let Some(pending) = self.pending_original_upload.take() else {
            return;
        };
        if let Err(error) = self.begin_combined_original_upload(pending) {
            self.set_error(format!("{error:#}"));
        }
    }

    /// Creates a job-owned copy of the original recording with its separate
    /// microphone mixed in (video stream-copied), then uploads that copy. The
    /// untouched original and the microphone file are never modified; the
    /// temporary copy is removed by the queue only after a confirmed upload.
    fn begin_combined_original_upload(&mut self, pending: PendingOriginalUpload) -> Result<()> {
        if !self.media.ffmpeg.is_file() {
            self.require_media();
            anyhow::bail!(
                "FFmpeg is not installed. Add the media components to combine the microphone."
            );
        }
        let Some(clip) = self
            .clips
            .iter()
            .find(|clip| clip.id == pending.clip_id)
            .cloned()
        else {
            anyhow::bail!("The recording to upload is no longer in the library.");
        };
        let source = self
            .catalog
            .resolve_source(&clip.id)
            .ok()
            .filter(|source| source.exists && source.identity_matches)
            .map(|source| source.path)
            .context("The recording file is missing or was replaced.")?;
        self.upload_request_ready()?;
        let Some(queue) = self.uploads.as_ref() else {
            anyhow::bail!("Configure FireShare and save an upload token first");
        };
        let job_id = JobId::new();
        let directory = self.root.join("temp-exports").join(job_id.as_str());
        fs::create_dir_all(&directory)?;
        let destination = directory.join(format!("{}.mp4", export_stem(&clip.title)));
        let job = noisetoggle_clip_studio::export::combined_original_job(
            &source,
            &pending.companion_audio,
            &destination,
        )?;
        let details = self.default_upload_details(&clip);
        queue.enqueue_render(
            job_id.clone(),
            RenderUploadRequest {
                planned_path: destination,
                source_clip_id: Some(clip.id.clone()),
                title: Some(details.title.clone()),
                folder: details.folder.clone(),
                game_id: details.game_id,
                game: details.game.clone(),
                tag_ids: details.tag_ids.clone(),
                last_modified_ms: None,
                delivery: DeliveryOption::UploadOriginal,
                owned: true,
            },
        )?;
        let ffmpeg = self.media.ffmpeg.clone();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(job.run(&ffmpeg).map_err(|error| format!("{error:#}")));
        });
        self.combined_original_tasks.push(CombinedOriginalTask {
            job_id: job_id.clone(),
            clip_id: clip.id.clone(),
            receiver,
        });
        self.refresh_uploads();
        self.focus_upload_job(job_id.as_str());
        self.tab = Tab::Uploads;
        self.set_status(format!(
            "Combining the microphone into {} for upload",
            clip.title
        ));
        Ok(())
    }

    pub(crate) fn open_removed_recordings(&mut self) {
        match self.catalog.excluded_recordings() {
            Ok(recordings) => self.removed_recordings = Some(recordings),
            Err(error) => self.set_error(format!("{error:#}")),
        }
    }

    pub(crate) fn restore_removed_recording(&mut self, id: &str) {
        match self.catalog.restore_excluded(id) {
            Ok(()) => {
                if let Some(list) = self.removed_recordings.as_mut() {
                    list.retain(|recording| recording.id != id);
                }
                self.reload_page(false);
                self.set_success("Recording restored to the library".to_owned());
            }
            Err(error) => self.set_error(format!("{error:#}")),
        }
    }

    fn poll_combined_original_uploads(&mut self) {
        let mut finished = Vec::new();
        self.combined_original_tasks
            .retain(|task| match task.receiver.try_recv() {
                Ok(result) => {
                    finished.push((task.job_id.clone(), task.clip_id.clone(), result));
                    false
                }
                Err(mpsc::TryRecvError::Empty) => true,
                Err(mpsc::TryRecvError::Disconnected) => {
                    finished.push((
                        task.job_id.clone(),
                        task.clip_id.clone(),
                        Err("The microphone combine worker stopped unexpectedly".to_owned()),
                    ));
                    false
                }
            });
        for (job_id, clip_id, result) in finished {
            let Some(queue) = self.uploads.as_ref() else {
                continue;
            };
            match result {
                Ok(path) => match queue.settle_render(&job_id, &path, Some(&clip_id)) {
                    Ok(true) => self.set_success(
                        "Microphone combined. Uploading the recording to Fireshare.".to_owned(),
                    ),
                    Ok(false) => self.set_status("Upload cancelled".to_owned()),
                    Err(error) => self.set_error(format!("{error:#}")),
                },
                Err(error) => {
                    let _ = queue.fail_render(&job_id, error.clone(), false);
                    self.set_error(error);
                }
            }
            self.refresh_uploads();
        }
    }

    pub fn cancel_original_upload_choice(&mut self) {
        self.pending_original_upload = None;
        self.set_status("Upload cancelled".to_owned());
    }

    fn default_upload_details(&self, clip: &Clip) -> UploadDetails {
        let (game_id, game) = default_server_game(&clip.game, &self.fireshare_games);
        UploadDetails {
            title: clip.title.clone(),
            folder: Some(self.preferences.fireshare_folder.clone())
                .filter(|folder| !folder.trim().is_empty()),
            game_id,
            game,
            tag_ids: self
                .preferences
                .default_tag_ids
                .iter()
                .filter_map(|id| i64::try_from(*id).ok())
                .collect(),
        }
    }

    pub fn upload_views(&self) -> Vec<UploadView> {
        self.upload_jobs
            .iter()
            .map(|job| self.upload_view(job))
            .collect()
    }

    pub fn cancel_upload_id(&mut self, id: &str) {
        // A job in its render phase is owned by an export task, not by the
        // upload worker; cancel that render first so the file stops growing.
        for task in &self.export_tasks {
            if task.job_id.as_ref().is_some_and(|job| job.as_str() == id) {
                task.cancellation.cancel();
            }
        }
        let result = self.uploads.as_ref().and_then(|queue| {
            self.upload_jobs
                .iter()
                .find(|job| job.id.as_str() == id)
                .and_then(|job| queue.cancel(&job.id).ok())
        });
        if result == Some(true) {
            self.set_status("Upload cancelled".to_owned());
            self.refresh_uploads();
        }
    }

    pub fn retry_upload_id(&mut self, id: &str) {
        let Some(job) = self
            .upload_jobs
            .iter()
            .find(|job| job.id.as_str() == id)
            .cloned()
        else {
            return;
        };
        if !job.request.source_path.is_file() {
            self.set_error(
                "The export for this upload is gone, so it cannot be retried. Export or share the recording again.",
            );
            return;
        }
        let mut request = sanitize_retry_request(job.request.clone(), &self.fireshare_games);
        if request.source_clip_id.is_none() {
            request.source_clip_id = self
                .catalog
                .recording_by_path(&request.source_path)
                .ok()
                .flatten()
                .map(|recording| recording.id);
        }
        let result = self.uploads.as_ref().and_then(|queue| {
            queue
                .update_request(&job.id, &request)
                .ok()
                .filter(|updated| *updated)
                .and_then(|_| queue.retry(&job.id).ok())
        });
        if result == Some(true) {
            self.set_success("Upload queued again".to_owned());
            self.refresh_uploads();
        }
    }

    pub fn pause_upload_id(&mut self, id: &str) {
        let result = self.uploads.as_ref().and_then(|queue| {
            self.upload_jobs
                .iter()
                .find(|job| job.id.as_str() == id)
                .and_then(|job| queue.pause(&job.id).ok())
        });
        if result == Some(true) {
            self.set_status("Upload paused".to_owned());
            self.refresh_uploads();
        }
    }

    pub fn resume_upload_id(&mut self, id: &str) {
        let result = self.uploads.as_ref().and_then(|queue| {
            self.upload_jobs
                .iter()
                .find(|job| job.id.as_str() == id)
                .and_then(|job| queue.resume(&job.id).ok())
        });
        if result == Some(true) {
            self.set_success("Upload resumed".to_owned());
            self.refresh_uploads();
        }
    }

    fn upload_view(&self, job: &UploadJob) -> UploadView {
        use noisetoggle_clip_studio::queue::UploadStatus;
        let metrics = job.metrics();
        let live = self
            .uploads
            .as_ref()
            .and_then(|queue| queue.live_progress(&job.id));
        let render_task = self
            .export_tasks
            .iter()
            .find(|task| task.job_id.as_ref() == Some(&job.id));
        let title = job
            .share_title
            .as_deref()
            .or(job.request.title.as_deref())
            .map(str::to_owned)
            .or_else(|| {
                job.request
                    .source_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "Recording".to_owned());

        let mut bytes_sent = live.map_or(job.uploaded_bytes, |value| value.uploaded_bytes);
        let mut total_bytes = live.map_or(metrics.total_bytes, |value| value.total_bytes);
        if total_bytes == 0 {
            total_bytes = metrics.total_bytes.max(job.source_size);
        }
        bytes_sent = bytes_sent.min(total_bytes.max(bytes_sent));
        let mut fraction = if total_bytes > 0 {
            (bytes_sent as f32 / total_bytes as f32).clamp(0.0, 1.0)
        } else {
            metrics.progress
        };
        let mut indeterminate = total_bytes == 0 && job.stage.is_active();
        if job.status == UploadStatus::Processing && total_bytes == 0 {
            indeterminate = true;
        }

        let stage = job.stage;
        let mut render_message: Option<(f32, String, Option<u64>)> = None;
        if let Some(task) = render_task
            && stage == JobStage::Rendering
        {
            let percent = task.progress.percent.clamp(0.0, 100.0);
            fraction = percent / 100.0;
            indeterminate = false;
            render_message = Some((percent, task.progress.message.clone(), task.progress.eta_ms));
        }

        let sample = self.upload_speeds.get(job.id.as_str());
        let speed_bps = sample
            .map(|sample| sample.speed_bps.round().max(0.0) as u64)
            .filter(|speed| *speed > 0)
            .or(job.speed_bps);
        let eta_seconds = if let Some(speed) = speed_bps.filter(|speed| *speed > 0) {
            let remaining = total_bytes.saturating_sub(bytes_sent);
            (remaining > 0).then(|| remaining.div_ceil(speed))
        } else {
            job.eta_seconds
        };

        let stage_label = if job.status == UploadStatus::Paused {
            "Paused"
        } else {
            stage.label()
        };
        let detail = if let Some((percent, ref message, eta)) = render_message {
            let mut text = format!("{percent:.0}% · {message}");
            if let Some(eta) = eta {
                text.push_str(&format!(" · {} left", format_duration(eta)));
            }
            text
        } else if job.stage == JobStage::Rendering {
            "Preparing the render".to_owned()
        } else {
            match job.status {
                UploadStatus::Uploading => format!(
                    "{} of {} · {}{}",
                    format_bytes(bytes_sent),
                    format_bytes(total_bytes),
                    speed_bps.map_or("Measuring speed".to_owned(), |speed| format!(
                        "{}/s",
                        format_bytes(speed)
                    )),
                    eta_seconds.map_or(String::new(), |seconds| format!(
                        " · {} left",
                        format_duration(seconds.saturating_mul(1_000))
                    )),
                ),
                UploadStatus::Processing => {
                    "Upload sent. Waiting for Fireshare to verify the clip.".to_owned()
                }
                UploadStatus::Completed => job
                    .share_url
                    .clone()
                    .unwrap_or_else(|| "Upload complete".to_owned()),
                UploadStatus::Failed => job
                    .error
                    .clone()
                    .unwrap_or_else(|| "Upload failed.".to_owned()),
                UploadStatus::Canceled => "Cancelled.".to_owned(),
                UploadStatus::Paused => "Paused. Resume when you are ready.".to_owned(),
                UploadStatus::Pending => {
                    format!("{} · {}", stage.label(), format_bytes(total_bytes))
                }
            }
        };

        let source_exists = job.request.source_path.is_file();
        let owned_exists = job.owned_export_path.as_deref().is_some_and(Path::exists);
        let owns_export = job.delivery.uses_owned_export()
            || job.owned_export_path.is_some()
            || job.owned_export_retained;
        let export_disposition = if owns_export {
            match job.status {
                UploadStatus::Completed => Some(if job.owned_export_path.is_some() {
                    ExportDisposition::Kept
                } else {
                    ExportDisposition::Removed
                }),
                UploadStatus::Failed | UploadStatus::Canceled if owned_exists => {
                    Some(ExportDisposition::Kept)
                }
                _ if job.owned_export_retained => Some(ExportDisposition::Kept),
                _ => None,
            }
        } else {
            None
        };

        UploadView {
            id: job.id.as_str().to_owned(),
            title,
            stage_label,
            stage,
            detail,
            fraction,
            indeterminate,
            delivery: job.delivery,
            bytes_sent,
            total_bytes,
            speed_bps,
            error: job.error.clone().filter(|error| !error.trim().is_empty()),
            share_url: job.share_url.clone(),
            export_disposition,
            cleanup_warning: job.cleanup_warning.clone(),
            can_reveal: owned_exists,
            can_retry: matches!(job.status, UploadStatus::Failed | UploadStatus::Canceled)
                && source_exists,
            can_cancel: job.is_active() || job.status == UploadStatus::Paused,
            can_pause: job.is_active() && stage != JobStage::Rendering,
            can_resume: job.status == UploadStatus::Paused,
        }
    }

    pub fn cancel_all_uploads(&mut self) {
        let Some(queue) = &self.uploads else {
            return;
        };
        let jobs = self
            .upload_jobs
            .iter()
            .filter(|job| {
                job.is_active()
                    || job.status == noisetoggle_clip_studio::queue::UploadStatus::Paused
            })
            .map(|job| job.id.clone())
            .collect::<Vec<_>>();
        for id in jobs {
            let _ = queue.cancel(&id);
        }
        self.refresh_uploads();
    }

    fn has_pending_jobs(&self) -> bool {
        !self.export_tasks.is_empty()
            || !self.pending_exports.is_empty()
            || !self.queued_exports.is_empty()
            || self.upload_jobs.iter().any(UploadJob::is_active)
    }

    fn release_interactive_work(&mut self) {
        self.stop_playback();
        self.cancel_append();
        self.cache.cancel_current_work();
        self.thumbnails.clear();
        self.timeline_previews.clear();
        self.timeline_preview_keys.clear();
        self.timeline_waveforms.clear();
        self.stem_waveforms_wanted = false;
        self.stem_waveform_retry_at = None;
        if let Some(host) = &mut self.preview_host {
            host.hide();
        }
    }

    pub fn request_background_and_exit(&mut self) {
        if let Err(error) = self.flush_pending_draft() {
            self.confirm_exit = false;
            self.set_error(error);
            return;
        }
        self.confirm_exit = false;
        self.closing_after_cancel = false;
        self.cancel_deadline = None;
        self.export_confirmation = None;
        self.share_confirmation = None;
        self.continue_jobs_then_exit = true;
        self.release_interactive_work();
        self.status =
            "Continuing exports and uploads. Clip Studio will close when they finish.".to_owned();
    }

    pub fn request_cancel_and_close(&mut self) {
        if let Err(error) = self.flush_pending_draft() {
            self.confirm_exit = false;
            self.set_error(error);
            return;
        }
        self.continue_jobs_then_exit = false;
        self.confirm_exit = false;
        self.export_confirmation = None;
        self.share_confirmation = None;
        self.pending_exports.clear();
        self.queued_exports.clear();
        self.cancel_export();
        self.cancel_all_uploads();
        self.release_interactive_work();
        self.closing_after_cancel = true;
        self.cancel_deadline = Some(Instant::now() + Duration::from_secs(5));
        self.set_status("Cancelling active jobs before closing…".to_owned());
    }

    pub fn completed_shares(&self) -> Vec<(String, String)> {
        let mut shares = self
            .upload_jobs
            .iter()
            .filter_map(|job| {
                job.share_url.clone().map(|url| {
                    let title = job
                        .share_title
                        .as_deref()
                        .or(job.request.title.as_deref())
                        .unwrap_or("Shared recording")
                        .to_owned();
                    (title, url)
                })
            })
            .collect::<Vec<_>>();
        // Share links are persisted independently of job history, so clearing
        // completed rows never loses a link. The cache is refreshed with the
        // job list so drawing never queries SQLite.
        for (title, url) in &self.persisted_shares {
            if shares.iter().any(|(_, existing)| existing == url) {
                continue;
            }
            shares.push((title.clone(), url.clone()));
        }
        shares
    }

    pub fn request_share(&mut self) {
        let Some(clip) = self.editor_clip().cloned() else {
            self.set_error("Open a recording in the editor before sharing.");
            return;
        };
        self.share_confirmation = Some(self.share_confirmation_for(&clip));
    }

    fn share_confirmation_for(&self, clip: &Clip) -> ShareConfirmation {
        let upload = self.default_upload_details(clip);
        ShareConfirmation {
            details: clip.subtitle(),
            clip_id: clip.id.clone(),
            title: clip.title.clone(),
            folder: upload.folder.unwrap_or_default(),
            game_id: upload.game_id,
            game: clip.game.clone(),
            game_explicit: false,
            tag_ids: upload.tag_ids,
            options: self
                .preview_export_options
                .clone()
                .unwrap_or_else(|| (&self.preferences).into()),
        }
    }

    pub fn set_preview_export_options(&mut self, options: &ExportOptions) {
        if self.preview_export_options.as_ref() != Some(options) {
            self.preview_export_options = Some(options.clone());
            self.refresh_live_effects();
        }
    }

    pub fn confirm_configured_export(
        &mut self,
        confirmation: ShareConfirmation,
        delivery: DeliveryOption,
    ) {
        if delivery.is_upload()
            && let Err(error) = self.upload_request_ready()
        {
            self.set_error(error);
            return;
        }
        // Double-clicking the primary button must not queue two renders.
        let submit_signature = format!(
            "{}|{}|{}|{}|{}",
            confirmation.clip_id,
            delivery.as_str(),
            confirmation.options.preset,
            confirmation.options.codec,
            confirmation.options.quality
        );
        if self
            .last_upload_submit
            .as_ref()
            .is_some_and(|(at, previous)| {
                *previous == submit_signature && at.elapsed() < Duration::from_millis(800)
            })
        {
            return;
        }
        self.last_upload_submit = Some((Instant::now(), submit_signature));
        if self.project_clip.as_deref() != Some(confirmation.clip_id.as_str()) {
            self.set_error(
                "The editor selection changed. Review the share again before exporting.",
            );
            return;
        }
        let Some(mut clip) = self.editor_clip().cloned() else {
            self.set_error("The confirmed recording is no longer in the library.");
            return;
        };
        let Some(project) = self.project.clone() else {
            self.set_error("No editing project is open");
            return;
        };
        if !confirmation.title.trim().is_empty() {
            clip.title = confirmation.title.trim().to_owned();
        }
        let upload = delivery.is_upload().then(|| UploadDetails {
            title: clip.title.clone(),
            folder: Some(confirmation.folder).filter(|folder| !folder.trim().is_empty()),
            game_id: if confirmation.game_explicit {
                None
            } else {
                confirmation.game_id
            },
            game: confirmation
                .game_explicit
                .then_some(confirmation.game)
                .filter(|game| !game.trim().is_empty()),
            tag_ids: confirmation.tag_ids,
        });
        match self.build_export_plan(clip, project, upload, &confirmation.options, delivery) {
            Ok(plan) => self.request_export(plan),
            Err(error) => self.set_error(error),
        }
    }

    pub fn start_local_export(&mut self) {
        let Some(clip) = self.editor_clip().cloned() else {
            self.set_error("Open a recording in the editor before exporting.");
            return;
        };
        let Some(project) = self.project.clone() else {
            self.set_error("No editing project is open");
            return;
        };
        match self.build_export_plan(
            clip,
            project,
            None,
            &(&self.preferences).into(),
            DeliveryOption::SaveToDisk,
        ) {
            Ok(plan) => self.request_export(plan),
            Err(error) => self.set_error(error),
        }
    }

    fn request_export(&mut self, plan: ExportPlan) {
        if plan.upload.is_some()
            && let Err(error) = self.upload_request_ready()
        {
            self.set_error(error);
            return;
        }
        if plan.delivery.is_upload()
            && let Some(existing) = self.uploads.as_ref().and_then(|queue| {
                queue
                    .active_job_for_clip(&plan.clip_id, plan.delivery)
                    .ok()
                    .flatten()
            })
        {
            self.focus_upload_job(existing.as_str());
            self.set_status("That recording is already rendering or uploading.".to_owned());
            return;
        }
        if native::fullscreen_game_active() {
            match self.preferences.gaming_export_mode {
                GamingExportMode::Allow => {}
                GamingExportMode::Queue => {
                    self.queued_exports.push_back(plan);
                    self.set_status("Export queued until fullscreen gaming ends".to_owned());
                    return;
                }
                GamingExportMode::Ask => {
                    self.export_confirmation = Some(plan);
                    return;
                }
            }
        }
        let limit = self.preferences.concurrent_exports.clamp(1, 4);
        if self.export_tasks.len() >= limit {
            self.pending_exports.push_back(plan);
            self.set_status(format!(
                "Export queued behind {} active render{}",
                self.export_tasks.len(),
                if self.export_tasks.len() == 1 {
                    ""
                } else {
                    "s"
                }
            ));
            return;
        }
        if let Err(error) = self.begin_export(plan) {
            self.set_error(error);
        }
    }

    pub fn confirm_heavy_export(&mut self) {
        if let Some(plan) = self.export_confirmation.take()
            && let Err(error) = self.begin_export(plan)
        {
            self.set_error(error);
        }
    }

    fn upload_request_ready(&self) -> Result<()> {
        if self.uploads.is_none() {
            anyhow::bail!("Configure FireShare and save an upload token in Settings first");
        }
        ServerAddress::parse(&self.preferences.fireshare_url)?;
        Ok(())
    }

    fn build_export_plan(
        &self,
        clip: Clip,
        project: Project,
        upload: Option<UploadDetails>,
        options: &ExportOptions,
        delivery: DeliveryOption,
    ) -> Result<ExportPlan> {
        if !self.media.ffmpeg.is_file() || !self.media.ffprobe.is_file() {
            anyhow::bail!(
                "FFmpeg is not installed. Add the media components in Settings › Media components."
            );
        }
        let Some(catalog) = self.hardware_catalog.as_ref() else {
            anyhow::bail!(
                "Hardware capability verification is still running. Try again in a moment."
            );
        };
        let policy = EncoderPolicy {
            exact_encoder: (!self.preferences.preferred_encoder.is_empty())
                .then(|| self.preferences.preferred_encoder.clone()),
            preferred_gpu: self.preferences.preferred_gpu,
            allow_software_fallback: self.preferences.allow_software_fallback,
            ..EncoderPolicy::default()
        };
        let codec = match options.codec.as_str() {
            "hevc" => Codec::Hevc,
            "av1" => Codec::Av1,
            _ => Codec::H264,
        };
        let quality = match options.quality.as_str() {
            "high" => Quality::High,
            "smaller" => Quality::SmallerFile,
            _ => Quality::Balanced,
        };
        let encoder = catalog.select(codec, quality, &policy)?;
        let fallback_encoder =
            if self.preferences.allow_software_fallback && encoder.backend.is_hardware() {
                let software = EncoderPolicy {
                    exact_encoder: Some(Backend::Software.encoder_name(codec).to_owned()),
                    allow_software_fallback: true,
                    ..EncoderPolicy::default()
                };
                catalog.select(codec, quality, &software).ok()
            } else {
                None
            };
        let mut output_preferences = self.preferences.clone();
        output_preferences
            .default_preset
            .clone_from(&options.preset);
        if self.profile_isolated && output_preferences.output_directory.as_os_str().is_empty() {
            output_preferences.output_directory = self.root.join("exports");
        }
        // A share-only job renders into a directory that belongs to the job.
        // Nothing else is ever recorded as owned or eligible for cleanup.
        let job_id = delivery.is_upload().then(JobId::new);
        let destination = if delivery == DeliveryOption::ShareOnly {
            let job_id = job_id.as_ref().expect("share-only plans carry a job id");
            let directory = self.root.join("temp-exports").join(job_id.as_str());
            directory.join(format!("{}.mp4", export_stem(&clip.title)))
        } else {
            unique_export_path(&output_preferences, &clip)
        };
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        let settings = ExportSettings {
            // Share-only must materialize a copy; uploading and deleting the
            // original recording is never allowed.
            require_output_file: !delivery.is_upload() || delivery == DeliveryOption::ShareOnly,
            destination,
            preset: parse_preset(&options.preset),
            codec,
            quality,
            encoder: Some(encoder),
            fallback_encoder,
            container: OutputContainer::Mp4,
            width: (options.preset == "custom").then_some(options.width),
            height: (options.preset == "custom").then_some(options.height),
            fps: (options.preset == "custom").then_some(options.fps),
            audio_bitrate_kbps: self.preferences.audio_bitrate_kbps,
            hdr: if self.preferences.tone_map_hdr {
                HdrMode::ToneMapSdr
            } else {
                HdrMode::Preserve
            },
            allow_upscale: false,
            allow_frame_duplication: false,
            cut_mode: match self.preferences.cut_mode.as_str() {
                "keyframe" => CutMode::KeyframeCopy,
                "reencode" => CutMode::Reencode,
                _ => CutMode::Auto,
            },
        };
        Ok(ExportPlan {
            clip_id: clip.id.clone(),
            label: clip.title,
            project,
            settings,
            upload,
            delivery,
            job_id,
        })
    }

    fn begin_export(&mut self, plan: ExportPlan) -> Result<()> {
        if !self.media.ffmpeg.is_file() || !self.media.ffprobe.is_file() {
            self.require_media();
            anyhow::bail!("FFmpeg is not installed. Add the media components to export video.");
        }
        if self.export_tasks.len() >= self.preferences.concurrent_exports.clamp(1, 4) {
            self.pending_exports.push_back(plan);
            return Ok(());
        }
        if plan.upload.is_some() {
            self.upload_request_ready()?;
        }
        // Create the durable job before rendering so Uploads can show the
        // Rendering stage and a restart reports an interrupted render.
        let mut created_render_job = false;
        if let Some(id) = plan.job_id.clone() {
            let Some(queue) = self.uploads.as_ref() else {
                anyhow::bail!("Configure FireShare and save an upload token first");
            };
            let details = plan.upload.clone();
            let request = RenderUploadRequest {
                planned_path: plan.settings.destination.clone(),
                source_clip_id: Some(plan.clip_id.clone()),
                title: details
                    .as_ref()
                    .map(|details| details.title.clone())
                    .or_else(|| Some(plan.label.clone())),
                folder: details.as_ref().and_then(|details| details.folder.clone()),
                game_id: details.as_ref().and_then(|details| details.game_id),
                game: details.as_ref().and_then(|details| details.game.clone()),
                tag_ids: details
                    .as_ref()
                    .map(|details| details.tag_ids.clone())
                    .unwrap_or_default(),
                last_modified_ms: None,
                delivery: plan.delivery,
                owned: plan.delivery == DeliveryOption::ShareOnly,
            };
            queue.enqueue_render(id, request)?;
            created_render_job = true;
        }
        if created_render_job {
            self.refresh_uploads();
        }
        let ffmpeg = self.media.ffmpeg.clone();
        let ffprobe = self.media.ffprobe.clone();
        let cancellation = CancellationToken::default();
        let worker_cancel = cancellation.clone();
        let (sender, receiver) = mpsc::channel();
        let ExportPlan {
            clip_id,
            label,
            project,
            settings,
            upload,
            delivery: _,
            job_id,
        } = plan;
        let has_upload_job = job_id.is_some();
        let total_ms = project.duration_ms();
        let worker_project = project;
        std::thread::spawn(move || {
            let progress_sender = sender.clone();
            let result = noisetoggle_clip_studio::export::export(
                &worker_project,
                &settings,
                &ffmpeg,
                &ffprobe,
                &worker_cancel,
                |progress| {
                    let _ = progress_sender.send(ExportMessage::Progress(progress));
                },
            )
            .map_err(|error| error.to_string());
            let _ = sender.send(ExportMessage::Finished(result));
        });
        self.export_tasks.push(ExportTask {
            progress: ExportProgress {
                stage: noisetoggle_clip_studio::export::ExportStage::Preparing,
                completed_ms: 0,
                total_ms,
                percent: 0.0,
                eta_ms: None,
                message: "Preparing export".to_owned(),
            },
            label: label.clone(),
            cancellation,
            receiver,
            clip_id,
            upload,
            job_id,
        });
        if has_upload_job {
            // The job is accepted; show its live render/upload state. The
            // editor project, edits and playhead are untouched.
            self.tab = Tab::Uploads;
            self.set_status(format!("Rendering {label} for upload"));
        } else {
            self.set_status(format!("Exporting {label}"));
        }
        Ok(())
    }

    pub fn cancel_export(&mut self) {
        if !self.export_tasks.is_empty() {
            self.set_status("Cancelling export…".to_owned());
        }
        for task in &self.export_tasks {
            task.cancellation.cancel();
        }
    }

    pub fn cancel_export_at(&mut self, index: usize) {
        if let Some(task) = self.export_tasks.get(index) {
            task.cancellation.cancel();
            self.set_status("Cancelling export…".to_owned());
        }
    }

    fn poll_export(&mut self) {
        self.poll_combined_original_uploads();
        if !native::fullscreen_game_active() {
            while let Some(plan) = self.queued_exports.pop_front() {
                if let Err(error) = self.begin_export(plan) {
                    self.set_error(error);
                    break;
                }
            }
        }
        let mut finished = Vec::new();
        for (index, task) in self.export_tasks.iter_mut().enumerate() {
            loop {
                match task.receiver.try_recv() {
                    Ok(ExportMessage::Progress(progress)) => task.progress = progress,
                    Ok(ExportMessage::Finished(result)) => {
                        finished.push((index, result));
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        finished.push((
                            index,
                            Err("The export worker stopped unexpectedly".to_owned()),
                        ));
                        break;
                    }
                }
            }
        }
        for (index, result) in finished.into_iter().rev() {
            let task = self.export_tasks.remove(index);
            match result {
                Ok(outcome) => {
                    if let Some(job_id) = task.job_id.clone() {
                        let settled = self.uploads.as_ref().map(|queue| {
                            queue.settle_render(&job_id, &outcome.output_path, Some(&task.clip_id))
                        });
                        match settled {
                            Some(Ok(true)) => {
                                self.focus_upload_job(job_id.as_str());
                                self.set_success(
                                    "Export complete. Uploading the clip to Fireshare.".to_owned(),
                                );
                                self.refresh_uploads();
                            }
                            Some(Ok(false)) => {
                                // The job was cancelled while the file was
                                // finalizing; its owned copy is already gone.
                                self.set_status("Export cancelled".to_owned());
                                self.refresh_uploads();
                            }
                            Some(Err(error)) => {
                                self.set_error(format!("{error:#}"));
                                self.refresh_uploads();
                            }
                            None => {}
                        }
                    } else {
                        self.set_success(format!(
                            "Export complete · {} · {}",
                            outcome
                                .output_path
                                .file_name()
                                .and_then(|name| name.to_str())
                                .unwrap_or("Video saved"),
                            outcome.encoder.as_deref().unwrap_or("Original video")
                        ));
                        if !self.closing_after_cancel
                            && let Some(upload) = task.upload
                            && let Err(error) = self.enqueue_upload(
                                outcome.output_path,
                                upload,
                                &task.clip_id,
                                DeliveryOption::SaveAndShare,
                            )
                        {
                            self.set_error(error);
                        }
                    }
                }
                Err(error) => {
                    if let Some(job_id) = task.job_id.clone() {
                        if let Some(queue) = self.uploads.as_ref() {
                            let _ = queue.fail_render(
                                &job_id,
                                error.clone(),
                                task.cancellation.is_cancelled(),
                            );
                        }
                        self.refresh_uploads();
                    }
                    if task.cancellation.is_cancelled() {
                        self.set_status("Export cancelled".to_owned());
                    } else {
                        self.set_error(error);
                    }
                }
            }
        }
        while self.export_tasks.len() < self.preferences.concurrent_exports.clamp(1, 4) {
            let Some(plan) = self.pending_exports.pop_front() else {
                break;
            };
            if let Err(error) = self.begin_export(plan) {
                self.set_error(error);
                break;
            }
        }
    }

    fn poll_hardware(&mut self) {
        let Some(receiver) = &self.hardware_rx else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("Hardware capability worker stopped".to_owned())
            }
        };
        self.hardware_rx = None;
        match result {
            Ok(catalog) => {
                let hardware = catalog.verified_backends(Codec::H264);
                self.hardware_catalog = Some(catalog);
                self.set_status(format!(
                    "Verified encoders: {}",
                    hardware
                        .iter()
                        .map(|backend| format!("{backend:?}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            Err(error) => self.set_error(format!("Hardware encoder probe failed: {error}")),
        }
    }

    /// Smooths the transfer speed over roughly the last few seconds. Sampling
    /// reads the transport's live byte counter, so the figure follows actual
    /// transmission instead of the planned total.
    fn sample_upload_speeds(&mut self) {
        use noisetoggle_clip_studio::queue::UploadStatus;
        let now = Instant::now();
        let samples = self
            .upload_jobs
            .iter()
            .filter(|job| {
                matches!(
                    job.status,
                    UploadStatus::Uploading | UploadStatus::Processing
                )
            })
            .filter_map(|job| {
                self.uploads
                    .as_ref()
                    .and_then(|queue| queue.live_progress(&job.id))
                    .map(|progress| (job.id.as_str().to_owned(), progress.uploaded_bytes))
            })
            .collect::<Vec<_>>();
        let mut active = HashSet::new();
        for (id, bytes) in samples {
            active.insert(id.clone());
            match self.upload_speeds.get_mut(&id) {
                Some(sample) => {
                    let elapsed = now.duration_since(sample.at).as_secs_f64();
                    if elapsed >= 0.25 {
                        let delta = bytes.saturating_sub(sample.bytes) as f64;
                        let instant = delta / elapsed;
                        sample.speed_bps = if sample.speed_bps <= 0.0 {
                            instant
                        } else {
                            sample.speed_bps * 0.7 + instant * 0.3
                        };
                        sample.at = now;
                        sample.bytes = bytes;
                    }
                }
                None => {
                    self.upload_speeds.insert(
                        id,
                        UploadSpeedSample {
                            at: now,
                            bytes,
                            speed_bps: 0.0,
                        },
                    );
                }
            }
        }
        self.upload_speeds.retain(|id, _| active.contains(id));
    }

    fn poll_uploads(&mut self) {
        self.sample_upload_speeds();
        let mut received_event = false;
        if let Some(receiver) = &self.upload_events {
            while receiver.try_recv().is_ok() {
                received_event = true;
            }
        }
        if received_event
            || (self.uploads.is_some()
                && self.last_upload_refresh.elapsed() >= Duration::from_millis(500))
        {
            self.refresh_uploads();
            self.last_upload_refresh = Instant::now();
        }
        if let Some(receiver) = &self.connection_rx {
            match receiver.try_recv() {
                Ok(Ok(connection)) => {
                    self.set_status(connection.message);
                    if self.preferences.fireshare_folder.trim().is_empty() {
                        self.preferences.fireshare_folder =
                            connection.default_folder.unwrap_or_default();
                    }
                    self.fireshare_folders = connection.folders;
                    self.fireshare_games = connection.games;
                    self.fireshare_tags = connection.tags;
                    self.connection_rx = None;
                }
                Ok(Err(error)) => {
                    self.set_error(error);
                    self.connection_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.set_error("The FireShare connection test stopped unexpectedly");
                    self.connection_rx = None;
                }
            }
        }
    }

    fn start_hardware_probe(&mut self) {
        let (sender, receiver) = mpsc::channel();
        let probe = EncoderProbe::new(
            self.media.ffmpeg.clone(),
            self.media.ffprobe.clone(),
            self.root.join("encoder-capabilities.json"),
        );
        std::thread::spawn(move || {
            let result = probe
                .load_or_probe(&AtomicBool::new(false))
                .map_err(|error| error.to_string());
            let _ = sender.send(result);
        });
        self.hardware_rx = Some(receiver);
    }

    /// Starts the background media-runtime download after the user accepted
    /// the consent panel. Never touches the network before this call.
    pub fn start_media_download(&mut self) {
        if self.media_download.is_some() {
            return;
        }
        self.media_error = None;
        let target = self.media_location.install_target.clone();
        let temp_parent = target
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.root.join("media-download"));
        let (sender, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let spawned = std::thread::Builder::new()
            .name("clip-media-download".into())
            .spawn(move || {
                let progress_sender = sender.clone();
                let result = media_install::install_media(
                    &target,
                    &temp_parent,
                    |progress| {
                        let _ = progress_sender.send(MediaDownloadEvent::Progress(progress));
                    },
                    &worker_cancel,
                )
                .map_err(|error| format!("{error:#}"));
                let _ = sender.send(MediaDownloadEvent::Finished(result));
            });
        match spawned {
            Ok(_) => {
                self.media_download = Some(MediaDownloadTask {
                    receiver,
                    cancel,
                    progress: None,
                    error: None,
                });
            }
            Err(error) => {
                self.media_error = Some(format!("Could not start the media download: {error}"));
            }
        }
    }

    pub fn cancel_media_download(&mut self) {
        if let Some(task) = &self.media_download {
            task.cancel.store(true, Ordering::SeqCst);
            self.set_status("Cancelling media download…".to_owned());
        }
    }

    /// Ask the user for a folder that already contains the pinned binaries.
    pub fn choose_media_folder(&mut self) {
        let Some(folder) = rfd::FileDialog::new()
            .set_title("Choose the folder containing ffmpeg.exe, ffprobe.exe and mpv.exe")
            .pick_folder()
        else {
            return;
        };
        match media_install::check_health(&folder) {
            MediaHealth::Verified => {
                self.media = MediaTools::from_directory(&folder);
                self.media_location.directory = folder.clone();
                self.media_location.install_target = folder;
                self.media_health = MediaHealth::Verified;
                self.media_error = None;
                self.media_consent_open = false;
                self.media_consent_dismissed = true;
                self.rescan_library();
                self.start_hardware_probe();
                self.set_success("Media components verified".to_owned());
            }
            health => {
                self.media_error = Some(format!("That folder is not usable: {}", health.summary()));
                self.media_consent_open = true;
            }
        }
    }

    /// Refresh the media health and, when tools are unusable, open the
    /// consent panel for a feature that needs them.
    pub(crate) fn require_media(&mut self) {
        self.media_health = media_install::quick_health(&self.media_location.directory);
        if self.media_health.usable() {
            return;
        }
        self.media_consent_dismissed = false;
        self.media_consent_open = true;
    }

    fn finish_media_install(&mut self) {
        self.media_health = MediaHealth::Verified;
        self.media_error = None;
        self.media_consent_open = false;
        self.media_consent_dismissed = true;
        self.media = MediaTools::from_directory(&self.media_location.install_target);
        self.media_location.directory = self.media_location.install_target.clone();
        self.rescan_library();
        self.start_hardware_probe();
        self.set_success("Media components installed and verified".to_owned());
    }

    fn poll_media(&mut self, context: &egui::Context) {
        let verification = self
            .media_health_rx
            .as_ref()
            .map(|receiver| receiver.try_recv());
        match verification {
            Some(Ok(health)) => {
                self.media_health_rx = None;
                let usable = health.usable();
                self.media_health = health;
                if !usable && !self.media_consent_dismissed {
                    self.media_consent_open = true;
                }
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.media_health_rx = None;
                self.media_health = MediaHealth::Checking;
            }
            Some(Err(mpsc::TryRecvError::Empty)) => {
                context.request_repaint_after(Duration::from_millis(200));
            }
            None => {}
        }

        let mut events = Vec::new();
        if let Some(task) = &self.media_download {
            loop {
                match task.receiver.try_recv() {
                    Ok(event) => events.push(event),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        events.push(MediaDownloadEvent::Finished(Err(
                            "The media download worker stopped unexpectedly.".to_owned(),
                        )));
                        break;
                    }
                }
            }
        }
        for event in events {
            match event {
                MediaDownloadEvent::Progress(progress) => {
                    if let Some(task) = &mut self.media_download {
                        task.progress = Some(progress);
                        task.error = None;
                    }
                }
                MediaDownloadEvent::Finished(result) => {
                    let cancelled = self
                        .media_download
                        .as_ref()
                        .is_some_and(|task| task.cancel.load(Ordering::Relaxed));
                    self.media_download = None;
                    match result {
                        Ok(_) => self.finish_media_install(),
                        Err(error) => {
                            if cancelled {
                                self.media_error = None;
                                self.set_status("Media download cancelled".to_owned());
                            } else {
                                self.media_error = Some(error);
                            }
                        }
                    }
                }
            }
        }
        if self.media_download.is_some() {
            context.request_repaint_after(Duration::from_millis(120));
        }
    }

    fn poll_updates(&mut self, context: &egui::Context) {
        let Some(status) = self.updater.as_ref().map(UpdateController::status) else {
            return;
        };
        let safety = self.current_install_safety();
        match &status {
            UpdateStatus::Available(info) | UpdateStatus::Ready(info, _) => {
                self.update_available_version = Some(info.version.to_string());
                if let UpdateStatus::Ready(info, _) = &status {
                    let key = info.version.to_string();
                    if self.update_notice_version.as_deref() != Some(key.as_str()) {
                        let notice = match self.update_preferences.install_mode {
                            InstallMode::Ask => format!(
                                "Clip Studio {} is ready to install. Open Settings › About & Updates to restart and update.",
                                info.version
                            ),
                            InstallMode::Automatic if !safety.is_safe() => {
                                "Update ready — will install when Clip Studio is idle or closed."
                                    .to_owned()
                            }
                            InstallMode::Automatic => String::new(),
                        };
                        if !notice.is_empty() {
                            self.update_notice_version = Some(key);
                            self.set_status(notice);
                        }
                    }
                }
            }
            UpdateStatus::UpToDate { .. } => {
                self.update_available_version = None;
            }
            UpdateStatus::Downloading { .. } => {
                context.request_repaint_after(Duration::from_millis(250));
            }
            _ => {}
        }
    }

    /// Host-side install gate: exports/queues, uploads and unsaved edits.
    pub(crate) fn current_install_safety(&self) -> InstallSafety {
        InstallSafety {
            export_running: !self.export_tasks.is_empty()
                || !self.pending_exports.is_empty()
                || !self.queued_exports.is_empty(),
            upload_running: self.upload_jobs.iter().any(UploadJob::is_active),
            unsaved_changes: self.draft_save_at.is_some(),
        }
    }

    pub fn set_update_preferences(&mut self, preferences: UpdatePreferences) {
        if preferences == self.update_preferences {
            return;
        }
        self.update_preferences = preferences;
        if let Err(error) = updates::save_preferences(&updates::state_dir(&self.root), &preferences)
        {
            self.set_error(format!("Save update preferences: {error:#}"));
        }
        if let Some(controller) = &self.updater {
            controller.set_preferences(preferences);
        }
    }

    pub fn check_for_updates(&mut self) {
        self.update_install_error = None;
        if let Some(controller) = &self.updater {
            controller.check_now();
        }
    }

    pub fn download_update(&mut self) {
        if let Some(controller) = &self.updater {
            controller.download_now();
        }
    }

    /// Explicit "Restart and update": launches the installer with `--relaunch`
    /// and closes normally. Refused while an export/upload runs or the edit is
    /// dirty.
    pub fn restart_and_update(&mut self, context: &egui::Context) -> Result<()> {
        let safety = self.current_install_safety();
        if !safety.is_safe() {
            anyhow::bail!("{}", safety.reasons().join(" "));
        }
        let Some(controller) = &self.updater else {
            anyhow::bail!("The updater is not available");
        };
        let UpdateStatus::Ready(release, package) = controller.status() else {
            anyhow::bail!("No verified update is ready to install");
        };
        let Some(config) = self.update_config.clone() else {
            anyhow::bail!("The updater is not available");
        };
        self.flush_pending_draft()?;
        let safety = self.current_install_safety();
        if !safety.is_safe() {
            anyhow::bail!("{}", safety.reasons().join(" "));
        }
        updates::launch_installer(&config, &package, &release, true, std::process::id())?;
        self.update_handoff = true;
        self.update_install_error = None;
        self.set_status("Restarting to finish the update…".to_owned());
        context.send_viewport_cmd(egui::ViewportCommand::Close);
        Ok(())
    }

    /// Automatic installation on a normal close. The app has already saved and
    /// released its work before this runs; anything busy simply defers.
    fn install_update_on_exit(&mut self) {
        if self.update_handoff
            || self.closing_after_cancel
            || self.update_preferences.install_mode != InstallMode::Automatic
        {
            return;
        }
        let Some(controller) = &self.updater else {
            return;
        };
        let UpdateStatus::Ready(release, package) = controller.status() else {
            return;
        };
        let Some(config) = self.update_config.clone() else {
            return;
        };
        if !self.current_install_safety().is_safe() {
            return;
        }
        match updates::launch_installer(&config, &package, &release, false, std::process::id()) {
            Ok(()) => self.update_handoff = true,
            Err(error) => {
                let message = format!("Could not start the update installer: {error}");
                let _ = fs::write(
                    updates::state_dir(&self.root).join("install-error.txt"),
                    &message,
                );
                self.update_install_error = Some(message);
            }
        }
    }

    pub fn set_error(&mut self, error: impl std::fmt::Display) {
        let text = error.to_string();
        self.error = Some(text.clone());
        self.status = text;
        self.status_kind = StatusKind::Error;
    }

    /// Shows a neutral information message, clearing any earlier error styling.
    pub(crate) fn set_status(&mut self, status: impl Into<String>) {
        self.status = status.into();
        self.error = None;
        self.status_kind = StatusKind::Info;
    }

    /// Shows a completed-action message with success styling.
    pub(crate) fn set_success(&mut self, status: impl Into<String>) {
        self.status = status.into();
        self.error = None;
        self.status_kind = StatusKind::Success;
    }

    pub fn selected_clip(&self) -> Option<&Clip> {
        let id = self.selected.as_deref()?;
        self.clips.iter().find(|clip| clip.id == id)
    }

    pub fn editor_clip(&self) -> Option<&Clip> {
        let id = self.project_clip.as_deref()?;
        self.clips
            .iter()
            .find(|clip| clip.id == id)
            .or(self.editor_recording.as_ref())
    }

    pub fn request_thumbnail(&mut self, clip: &Clip) {
        self.request_thumbnail_inner(clip, false);
    }

    /// Thumbnails for the Add clip picker. The picker is a modal user action,
    /// so its rows may load even while the editor owns the preview player.
    pub(crate) fn request_picker_thumbnail(&mut self, clip: &Clip) {
        self.request_thumbnail_inner(clip, true);
    }

    fn request_thumbnail_inner(&mut self, clip: &Clip, from_picker: bool) {
        // Library cards are not visible while the editor owns the preview
        // player; their previews must not compete with the recording's decode.
        if !from_picker && self.player_active() {
            return;
        }
        if !from_picker && !self.analysis_allowed() {
            // The library UI asks for visible cards every frame; retry once
            // the preview player is ready and no seek is in flight.
            return;
        }
        let now = Instant::now();
        if let Some(slot) = self.thumbnails.get_mut(&clip.id) {
            slot.last_visible = Some(now);
            if slot.texture.is_some() || slot.receiver.is_some() || slot.error.is_some() {
                return;
            }
        }
        if self.thumbnails.len() >= 128
            && let Some(oldest) = self
                .thumbnails
                .iter()
                .min_by_key(|(_, slot)| slot.last_visible)
                .map(|(id, _)| id.clone())
        {
            self.thumbnails.remove(&oldest);
        }
        let source = match SourceStamp::read(&clip.path) {
            Ok(source) => source,
            Err(error) => {
                self.thumbnails.insert(
                    clip.id.clone(),
                    ThumbnailSlot {
                        error: Some(error.to_string()),
                        last_visible: Some(now),
                        ..Default::default()
                    },
                );
                return;
            }
        };
        let time = MediaTime::from_millis(clip.duration_ms.saturating_mul(12) / 100);
        let request = self.cache.request_thumbnail(source, time);
        self.thumbnails.insert(
            clip.id.clone(),
            ThumbnailSlot {
                receiver: Some(request.into_cancellable_receiver()),
                last_visible: Some(now),
                ..Default::default()
            },
        );
    }

    fn refresh_timeline_previews(&mut self) {
        let keys = self
            .project
            .as_ref()
            .map(timeline_preview_keys)
            .unwrap_or_default();
        if keys == self.timeline_preview_keys {
            return;
        }
        load_trace!(
            "previews-refresh",
            "segments={} previous={}",
            keys.len(),
            self.timeline_preview_keys.len()
        );
        self.timeline_preview_generation = self.timeline_preview_generation.wrapping_add(1);
        let mut reusable = HashMap::<_, VecDeque<_>>::new();
        let mut textures = HashMap::<_, Vec<_>>::new();
        for (key, preview) in std::mem::take(&mut self.timeline_preview_keys)
            .into_iter()
            .zip(std::mem::take(&mut self.timeline_previews))
        {
            if let Some(source) = &preview.waveform_source {
                textures.entry(key.path.clone()).or_default().extend(
                    preview
                        .thumbnails
                        .iter()
                        .cloned()
                        .map(|thumb| (source.clone(), thumb)),
                );
            }
            reusable.entry(key).or_default().push_back(preview);
        }
        let segments = self
            .project
            .as_ref()
            .map(|project| project.segments.clone())
            .unwrap_or_default();
        let exact_matches: Vec<_> = keys
            .iter()
            .map(|key| reusable.get_mut(key).and_then(VecDeque::pop_front))
            .collect();
        // Anything left over belongs to a previous edit or recording. Cancel
        // its in-flight batch instead of letting it keep reading the disk.
        for leftovers in reusable.into_values() {
            for mut preview in leftovers {
                if let Some(receiver) = preview.thumbnail_rx.take() {
                    receiver.cancel();
                }
            }
        }
        self.timeline_previews = segments
            .iter()
            .zip(exact_matches)
            .map(|(segment, exact)| {
                exact.unwrap_or_else(|| {
                    self.start_timeline_preview(
                        segment,
                        textures.get(&segment.path).map_or(&[], Vec::as_slice),
                    )
                })
            })
            .collect();
        self.timeline_preview_keys = keys;
        // Decode the thumbnails that were already on disk right away.
        let generation = self.timeline_preview_generation;
        for (index, preview) in self.timeline_previews.iter_mut().enumerate() {
            if preview.cached_thumbnails.is_empty() {
                continue;
            }
            let frames = std::mem::take(&mut preview.cached_thumbnails);
            load_trace!(
                "thumbnails-cache-hit",
                "index={index} frames={}",
                frames.len()
            );
            let _ = self.image_decode_tx.send(ImageDecodeJob::Timeline {
                generation,
                index,
                frames,
            });
        }
        // Cancel waveform extraction for sources that are no longer open.
        let mut keep: HashSet<PathBuf> = segments
            .iter()
            .filter_map(|segment| SourceStamp::read(&segment.path).ok())
            .map(|source| source.path)
            .collect();
        // Companion microphone files are their own waveform sources.
        for segment in &segments {
            for track in &segment.audio_tracks {
                if let Some(companion) = &track.companion
                    && let Ok(source) = SourceStamp::read(&companion.path)
                {
                    keep.insert(source.path);
                }
            }
        }
        // Independent audio clips share the same waveform cache, so their
        // pending requests must survive a preview refresh too.
        if let Some(project) = &self.project {
            for clip in &project.audio_clips {
                if let Ok(source) = SourceStamp::read(&clip.path) {
                    keep.insert(source.path);
                }
            }
        }
        retain_timeline_waveforms(&mut self.timeline_waveforms, &keep);
    }

    fn start_timeline_preview(
        &mut self,
        segment: &Segment,
        reusable: &[(SourceStamp, TimelineThumbnail)],
    ) -> TimelineSegmentPreview {
        let mut preview = TimelineSegmentPreview {
            waveform_start_ms: segment.start_ms,
            waveform_end_ms: segment.end_ms,
            waveform_source_duration_ms: segment.source_duration_ms,
            ..Default::default()
        };
        let source = match SourceStamp::read(&segment.path) {
            Ok(source) => source,
            Err(error) => {
                let message = format!("Preview unavailable: {error}");
                preview.thumbnail_error = Some(message.clone());
                if !segment.audio_tracks.is_empty() {
                    preview.waveform_error = Some(message);
                }
                return preview;
            }
        };
        preview.waveform_source = Some(source.clone());
        // Companion microphone files are their own sources: remember each
        // file's stamp and timebase so its row slices the right peaks.
        for track in &segment.audio_tracks {
            let Some(companion) = &track.companion else {
                continue;
            };
            preview
                .companion_windows
                .insert(track.track_id, (companion.offset_ms, companion.duration_ms));
            if !track.companion_unavailable
                && let Ok(companion_source) = SourceStamp::read(&companion.path)
            {
                preview
                    .companion_sources
                    .insert(track.track_id, companion_source);
            }
        }
        preview.thumbnails = reusable_timeline_thumbnails(reusable, &source, segment);
        // Thumbnails already on disk are a few kilobytes from the cache
        // volume: hand them to the decoder immediately instead of queueing
        // them behind the preview player's first decode. Only the missing
        // times cost a source read.
        let times = timeline_sample_times(preview.waveform_start_ms, preview.waveform_end_ms)
            .into_iter()
            .map(MediaTime::from_millis)
            .collect::<Vec<_>>();
        preview.cached_thumbnails = self
            .cache
            .cached_thumbnails(&source, &times)
            .unwrap_or_default()
            .into_iter()
            .map(|artifact| (artifact.timestamp, artifact.path))
            .collect();
        let allowed = self.analysis_allowed();
        if allowed {
            let reuse = preview.thumbnails.len() + preview.cached_thumbnails.len();
            request_missing_timeline_thumbnails(&self.cache, &mut preview);
            load_trace!(
                "thumbnails-request",
                "reused={} requested={}",
                reuse,
                preview.thumbnail_rx.is_some()
            );
        } else {
            load_trace!("thumbnails-hold", "analysis not allowed");
            preview.thumbnail_retry_at = Some(Instant::now() + Duration::from_millis(300));
        }
        if let Some(track) = segment.audio_tracks.iter().find(|track| track.enabled) {
            // The summary row may be a companion file rather than the video.
            let (track_source, decode_stream) = if track.is_companion() {
                match preview.companion_sources.get(&track.track_id) {
                    Some(companion_source) => (companion_source.clone(), 0),
                    None => {
                        preview.waveform_error = Some("Microphone file unavailable".to_owned());
                        return preview;
                    }
                }
            } else {
                (source.clone(), track.track_id)
            };
            preview.waveform_track = Some(track.track_id);
            preview.waveform_track_source = Some(track_source.clone());
            let key = TimelineWaveformKey {
                source: track_source.clone(),
                track_id: track.track_id,
            };
            // A waveform already on disk appears without waiting for the
            // analysis gate; generating a missing one still reads the source.
            if !self.timeline_waveforms.contains_key(&key)
                && let Ok(Some(waveform)) = self.cache.cached_waveform(&track_source, decode_stream)
            {
                load_trace!("waveform-cache-hit", "track={}", track.track_id);
                self.timeline_waveforms.insert(
                    key.clone(),
                    TimelineWaveformEntry::Ready(Arc::new(waveform.peaks)),
                );
            }
            if allowed && !self.timeline_waveforms.contains_key(&key) {
                let companions = if track.is_companion() {
                    Vec::new()
                } else {
                    segment
                        .audio_tracks
                        .iter()
                        .filter(|track| !track.is_companion())
                        .map(|track| track.track_id)
                        .collect()
                };
                self.request_waveform_key(key.clone(), decode_stream, companions);
            }
            if let Some(result) = self
                .timeline_waveforms
                .get(&key)
                .and_then(timeline_waveform_result)
            {
                load_trace!("waveform-from-memory", "track={}", track.track_id);
                apply_timeline_waveform_result(&mut preview, track.track_id, &result);
            }
        } else if segment.audio_tracks.is_empty() {
            preview.waveform_error = Some("No audio".to_owned());
        } else {
            preview.waveform_error = Some("No enabled audio".to_owned());
        }
        preview
    }

    /// Requests a waveform for an explicit key and decode stream.
    ///
    /// Embedded streams decode `decode_stream` from the video and fill their
    /// siblings in the same demux pass; a companion file decodes stream 0 of
    /// its own source and fetches no siblings.
    fn request_waveform_key(
        &mut self,
        key: TimelineWaveformKey,
        decode_stream: u32,
        companions: Vec<u32>,
    ) {
        if self.timeline_waveforms.contains_key(&key) {
            return;
        }
        let receiver = self
            .cache
            .request_waveform_with_companions(key.source.clone(), decode_stream, companions)
            .into_cancellable_receiver();
        self.timeline_waveforms
            .insert(key, TimelineWaveformEntry::Pending(receiver));
    }

    /// Requests the source-track waveforms needed by expanded audio lanes.
    pub(crate) fn editor_open_epoch(&self) -> u64 {
        self.editor_open_epoch
    }

    pub(crate) fn request_timeline_track_waveforms(&mut self) {
        if self.project.is_none() {
            return;
        }
        self.stem_waveforms_wanted = true;
        self.refresh_timeline_previews();
        let _ = self.service_stem_waveforms();
    }

    /// Applies ready stem peaks and re-issues missing stem extractions while
    /// the expanded Audio rows want them. Returns true when some stem still
    /// awaits its waveform.
    ///
    /// Seeking cancels queued analysis (`preempt_preview_analysis` drops the
    /// pending receivers). The summary waveform is re-requested through
    /// `preview.thumbnail_retry_at`, but a stem had no such retry, so a seek
    /// during the first player load left every individual lane flat for the
    /// rest of the session. This runs on every poll once the UI asks for stems.
    fn service_stem_waveforms(&mut self) -> bool {
        if !self.stem_waveforms_wanted {
            return false;
        }
        let now = Instant::now();
        let retry_due = self.stem_waveform_retry_at.is_none_or(|at| at <= now);
        let Some(project) = self.project.as_ref() else {
            return false;
        };
        let mut requests: Vec<(TimelineWaveformKey, u32, Vec<u32>)> = Vec::new();
        let mut apply: Vec<(usize, u32, Arc<Vec<Peak>>)> = Vec::new();
        let mut from_cache: Vec<(TimelineWaveformKey, Arc<Vec<Peak>>)> = Vec::new();
        let mut waiting = false;
        let mut requested = HashSet::new();
        for (index, segment) in project.segments.iter().enumerate() {
            let Some(preview) = self.timeline_previews.get(index) else {
                continue;
            };
            let Some(source) = preview.waveform_source.clone() else {
                continue;
            };
            // The summary ("All Audio") row is what the user watches while the
            // first extraction runs. Stems wait for it so only one full-source
            // read is in flight; they then come from the same demux pass.
            if !summary_settled(preview, &self.timeline_waveforms) {
                waiting = true;
                continue;
            }
            let embedded_companions = segment
                .audio_tracks
                .iter()
                .filter(|track| !track.is_companion())
                .map(|track| track.track_id)
                .collect::<Vec<_>>();
            for track in &segment.audio_tracks {
                if preview.track_waveform(track.track_id).is_some() {
                    continue;
                }
                // A companion file decodes its own first stream; an embedded
                // stream decodes from the video (and feeds its siblings).
                let (track_source, decode_stream, companions) = if track.is_companion() {
                    match preview.companion_sources.get(&track.track_id) {
                        Some(companion_source) => (companion_source.clone(), 0, Vec::new()),
                        // Missing file: nothing to decode, nothing to wait for.
                        None => continue,
                    }
                } else {
                    (source.clone(), track.track_id, embedded_companions.clone())
                };
                let key = TimelineWaveformKey {
                    source: track_source.clone(),
                    track_id: track.track_id,
                };
                // Segments can share one source and track; each preview needs
                // its own copy of the peaks, but the extraction is requested
                // once.
                match self.timeline_waveforms.get(&key) {
                    Some(TimelineWaveformEntry::Ready(peaks)) => {
                        apply.push((index, track.track_id, Arc::clone(peaks)));
                    }
                    Some(TimelineWaveformEntry::Pending(_)) => waiting = true,
                    Some(TimelineWaveformEntry::Failed {
                        retryable: true, ..
                    }) if retry_due => {
                        if requested.insert(key.clone()) {
                            requests.push((key, decode_stream, companions));
                        }
                    }
                    Some(TimelineWaveformEntry::Failed {
                        retryable: true, ..
                    }) => waiting = true,
                    Some(TimelineWaveformEntry::Failed {
                        retryable: false, ..
                    }) => {}
                    None => match self.cache.cached_waveform(&track_source, decode_stream) {
                        Ok(Some(waveform)) => {
                            let peaks = Arc::new(waveform.peaks);
                            apply.push((index, track.track_id, Arc::clone(&peaks)));
                            from_cache.push((key, peaks));
                        }
                        _ => {
                            if requested.insert(key.clone()) {
                                requests.push((key, decode_stream, companions));
                            }
                        }
                    },
                }
            }
        }
        if !requests.is_empty() || !apply.is_empty() {
            load_trace!(
                "stems-wanted",
                "requests={} applied={}",
                requests.len(),
                apply.len()
            );
        }
        for (index, track_id, peaks) in apply {
            if let Some(preview) = self.timeline_previews.get_mut(index) {
                apply_timeline_waveform_result(preview, track_id, &Ok(peaks));
            }
        }
        for (key, peaks) in from_cache {
            self.timeline_waveforms
                .insert(key.clone(), TimelineWaveformEntry::Ready(peaks));
        }
        if requests.is_empty() {
            return waiting;
        }
        if !self.analysis_allowed() {
            return true;
        }
        let mut retried_failure = false;
        for (key, decode_stream, companions) in requests {
            if matches!(
                self.timeline_waveforms.get(&key),
                Some(TimelineWaveformEntry::Failed {
                    retryable: true,
                    ..
                })
            ) {
                self.timeline_waveforms.remove(&key);
                retried_failure = true;
            }
            if !self.timeline_waveforms.contains_key(&key) {
                self.request_waveform_key(key, decode_stream, companions);
            }
        }
        if retried_failure {
            // A failed extraction (queue full, timeout, decode error) is not
            // retried on every frame.
            self.stem_waveform_retry_at = Some(now + Duration::from_secs(1));
        }
        true
    }

    pub fn poll_thumbnails(&mut self, context: &egui::Context) {
        let _ = context;
        let decode_tx = self.image_decode_tx.clone();
        let mut completed = 0;
        for (id, slot) in &mut self.thumbnails {
            if completed >= 4 {
                break;
            }
            if slot.texture.is_some() || slot.error.is_some() {
                continue;
            }
            let Some(receiver) = &slot.receiver else {
                continue;
            };
            let result = match receiver.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => continue,
                Err(mpsc::TryRecvError::Disconnected) => {
                    slot.error = Some("Thumbnail worker stopped".to_owned());
                    slot.receiver = None;
                    continue;
                }
            };
            completed += 1;
            slot.receiver = None;
            match result {
                Ok(artifact) => {
                    if decode_tx
                        .send(ImageDecodeJob::Library {
                            id: id.clone(),
                            path: artifact.path,
                        })
                        .is_err()
                    {
                        slot.error = Some("Thumbnail decoder stopped".to_owned());
                    }
                }
                Err(error) => slot.error = Some(error.to_string()),
            }
        }
    }

    /// Applies finished background PNG decodes. Texture upload stays on the
    /// UI thread; reading and decoding the files does not.
    fn poll_image_decodes(&mut self, context: &egui::Context) {
        let mut changed = false;
        while let Ok(result) = self.image_decode_rx.try_recv() {
            match result {
                ImageDecodeResult::Library { id, image } => {
                    let Some(slot) = self.thumbnails.get_mut(&id) else {
                        continue;
                    };
                    match image {
                        Ok(pixels) => {
                            slot.texture = Some(context.load_texture(
                                format!("thumbnail-{id}"),
                                pixels,
                                egui::TextureOptions::LINEAR,
                            ));
                        }
                        Err(error) => slot.error = Some(error),
                    }
                }
                ImageDecodeResult::Timeline {
                    generation,
                    index,
                    frames,
                } => {
                    if generation != self.timeline_preview_generation {
                        load_trace!(
                            "image-decode-stale",
                            "index={index} frames={}",
                            frames.len()
                        );
                        continue;
                    }
                    load_trace!("image-decode", "index={index} frames={}", frames.len());
                    let Some(preview) = self.timeline_previews.get_mut(index) else {
                        continue;
                    };
                    let expected =
                        timeline_sample_times(preview.waveform_start_ms, preview.waveform_end_ms);
                    let mut fresh = std::collections::BTreeMap::new();
                    for (timestamp, pixels) in frames {
                        let texture = context.load_texture(
                            format!("timeline-{index}-{}", timestamp.millis()),
                            pixels,
                            egui::TextureOptions::LINEAR,
                        );
                        fresh.insert(timestamp, TimelineThumbnail { timestamp, texture });
                    }
                    if !fresh.is_empty() {
                        for old in &preview.thumbnails {
                            if expected.contains(&old.timestamp.millis()) {
                                fresh.entry(old.timestamp).or_insert_with(|| old.clone());
                            }
                        }
                        preview.thumbnails = fresh.into_values().collect();
                        preview.thumbnail_error = None;
                        load_trace!(
                            "thumbnails-applied",
                            "index={index} count={} expected={}",
                            preview.thumbnails.len(),
                            expected.len()
                        );
                        changed = true;
                    } else if preview.thumbnails.is_empty() {
                        preview.thumbnail_error = Some("Thumbnail preview unavailable".to_owned());
                        changed = true;
                    }
                }
            }
        }
        if changed {
            context.request_repaint();
        }
    }

    fn poll_timeline_artifacts(&mut self, context: &egui::Context) {
        let mut changed = false;
        let interacting = context.input(|input| input.pointer.primary_down());
        let now = Instant::now();
        let mut thumbnail_batch_processed = false;
        let decode_tx = self.image_decode_tx.clone();
        let generation = self.timeline_preview_generation;
        let allowed = self.analysis_allowed();
        // A retried summary request still carries the segment's streams so the
        // one demux pass fills the sibling lanes too. Only computed on the
        // frames that actually have a retry due.
        let retry_due = self
            .timeline_previews
            .iter()
            .any(|preview| preview.thumbnail_retry_at.is_some_and(|retry| retry <= now));
        let companions_by_segment: Vec<Vec<u32>> = if retry_due {
            self.project
                .as_ref()
                .map(|project| {
                    project
                        .segments
                        .iter()
                        .map(|segment| {
                            segment
                                .audio_tracks
                                .iter()
                                .filter(|track| !track.is_companion())
                                .map(|track| track.track_id)
                                .collect()
                        })
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut waveform_retries: Vec<(TimelineWaveformKey, u32, Vec<u32>)> = Vec::new();
        for (index, preview) in self.timeline_previews.iter_mut().enumerate() {
            if preview.thumbnail_retry_at.is_some_and(|retry| retry <= now) {
                preview.thumbnail_retry_at = None;
                load_trace!("thumbnails-retry", "index={index} allowed={allowed}");
                if allowed {
                    request_missing_timeline_thumbnails(&self.cache, preview);
                    if let (Some(source), Some(track)) = (
                        preview
                            .waveform_track_source
                            .clone()
                            .or_else(|| preview.waveform_source.clone()),
                        preview.waveform_track,
                    ) {
                        let is_companion = preview.companion_sources.contains_key(&track);
                        let decode_stream = if is_companion { 0 } else { track };
                        let companions = if is_companion {
                            Vec::new()
                        } else {
                            companions_by_segment
                                .get(index)
                                .cloned()
                                .unwrap_or_default()
                        };
                        waveform_retries.push((
                            TimelineWaveformKey {
                                source,
                                track_id: track,
                            },
                            decode_stream,
                            companions,
                        ));
                    }
                } else {
                    preview.thumbnail_retry_at = Some(now + Duration::from_millis(300));
                }
            }
            if interacting || thumbnail_batch_processed {
                continue;
            }
            if let Some(receiver) = preview.thumbnail_rx.take() {
                match receiver.try_recv() {
                    Ok(Ok(artifacts)) => {
                        load_trace!(
                            "thumbnails-batch",
                            "index={index} frames={}",
                            artifacts.len()
                        );
                        let frames = artifacts
                            .into_iter()
                            .map(|artifact| (artifact.timestamp, artifact.path))
                            .collect::<Vec<_>>();
                        if frames.is_empty() {
                            preview.thumbnail_error =
                                Some("Thumbnail preview unavailable".to_owned());
                            changed = true;
                        } else if decode_tx
                            .send(ImageDecodeJob::Timeline {
                                generation,
                                index,
                                frames,
                            })
                            .is_err()
                        {
                            preview.thumbnail_error = Some("Thumbnail decoder stopped".to_owned());
                            changed = true;
                        }
                        thumbnail_batch_processed = true;
                    }
                    Ok(Err(CacheError::QueueFull)) => {
                        preview.thumbnail_retry_at = Some(now + Duration::from_millis(300));
                    }
                    Ok(Err(error)) => {
                        preview.thumbnail_error =
                            Some(format!("Thumbnail preview unavailable: {error}"));
                        changed = true;
                    }
                    Err(mpsc::TryRecvError::Empty) => preview.thumbnail_rx = Some(receiver),
                    Err(mpsc::TryRecvError::Disconnected) => {
                        preview.thumbnail_error =
                            Some("Thumbnail preview worker stopped".to_owned());
                        changed = true;
                    }
                }
            }
        }

        for (key, decode_stream, companions) in waveform_retries {
            self.request_waveform_key(key, decode_stream, companions);
        }

        let mut completed = Vec::new();
        let mut drains: Vec<RequestReceiver<CachedWaveform>> = Vec::new();
        for (key, entry) in &mut self.timeline_waveforms {
            let TimelineWaveformEntry::Pending(receiver) = entry else {
                continue;
            };
            match receiver.try_recv() {
                Ok(Ok(artifact)) => {
                    let peaks = Arc::new(artifact.waveform.peaks);
                    // Keep the receiver until the worker drops its sender:
                    // the same job is still filling the sibling streams.
                    let previous =
                        std::mem::replace(entry, TimelineWaveformEntry::Ready(Arc::clone(&peaks)));
                    if let TimelineWaveformEntry::Pending(receiver) = previous {
                        drains.push(receiver);
                    }
                    completed.push((key.clone(), Ok(peaks)));
                }
                Ok(Err(error)) => {
                    let retryable = waveform_error_retryable(&error);
                    completed.push((key.clone(), Err((error.to_string(), retryable))));
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    completed.push((
                        key.clone(),
                        Err(("Waveform preview worker stopped".to_owned(), false)),
                    ));
                }
            }
        }
        self.waveform_drains.extend(drains);
        self.waveform_drains.retain(|receiver| {
            !matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Disconnected))
        });
        for (key, result) in completed {
            let entry = match &result {
                Ok(peaks) => TimelineWaveformEntry::Ready(Arc::clone(peaks)),
                Err((error, retryable)) => TimelineWaveformEntry::Failed {
                    error: error.clone(),
                    retryable: *retryable,
                },
            };
            self.timeline_waveforms.insert(key.clone(), entry);
            let applied = match &result {
                Ok(peaks) => Ok(Arc::clone(peaks)),
                Err((error, _)) => Err(error.clone()),
            };
            let mut summary = false;
            for preview in &mut self.timeline_previews {
                if preview_accepts_waveform(preview, &key) {
                    summary |= preview.waveform_track == Some(key.track_id);
                    apply_timeline_waveform_result(preview, key.track_id, &applied);
                }
            }
            if load_trace::enabled() {
                load_trace!(
                    "waveform-complete",
                    "track={} summary={summary} ok={}",
                    key.track_id,
                    result.is_ok()
                );
            }
            changed = true;
        }
        // Keep individually displayed stem waveforms loading. They have no
        // per-preview retry (unlike the summary waveform) and are dropped when
        // a seek cancels queued analysis.
        if self.service_stem_waveforms() {
            context.request_repaint_after(Duration::from_millis(300));
        }
        if changed {
            context.request_repaint();
        }
    }

    pub fn add_recording_directory(&mut self, path: PathBuf) {
        let path = normalize_directory(&path);
        if self.folders.iter().any(|folder| folder.path == path) {
            return;
        }
        match self.catalog.add_folder(&path) {
            Ok(folder) => {
                // The catalog canonicalizes paths and returns the existing row
                // for a folder that is already monitored under another
                // spelling; never list it twice.
                if self.folders.iter().any(|existing| existing.id == folder.id) {
                    return;
                }
                self.folders.push(folder);
                self.sync_hotkey_environment();
                let _ = self.save_preferences();
                self.scanning = true;
                self.set_status("Scanning the new recording folder…".to_owned());
            }
            Err(error) => self.set_error(error),
        }
    }

    pub fn choose_recording_directory(&mut self) {
        if let Some(path) = rfd::FileDialog::new().pick_folder() {
            self.add_recording_directory(path);
        }
    }

    pub fn import_files(&mut self) {
        let Some(files) = rfd::FileDialog::new()
            .add_filter("Video", VIDEO_EXTENSIONS)
            .pick_files()
        else {
            return;
        };
        let parents = files
            .into_iter()
            .filter_map(|path| path.parent().map(Path::to_path_buf))
            .collect::<HashSet<_>>();
        for parent in parents {
            self.add_recording_directory(parent);
        }
    }

    /// Handles files dropped from Explorer.
    ///
    /// In the editor, supported videos join the current edit: dropped over the
    /// timeline they land at that position (snapping when it is enabled), and
    /// dropped anywhere else they are appended. Other drops keep the original
    /// library-folder behaviour.
    fn import_dropped_paths(
        &mut self,
        paths: Vec<PathBuf>,
        pointer: Option<egui::Pos2>,
        context: &egui::Context,
    ) {
        if self.tab == Tab::Editor && self.project.is_some() {
            let mut videos = Vec::new();
            let mut audios = Vec::new();
            let mut others = Vec::new();
            for path in paths {
                if path.is_file() && is_video_file(&path) {
                    videos.push(path);
                } else if path.is_file() && is_audio_file(&path) {
                    audios.push(path);
                } else {
                    others.push(path);
                }
            }
            let has_videos = !videos.is_empty();
            if has_videos {
                let placement = self.drop_placement(pointer, context);
                self.append_recording_paths(videos, placement);
            }
            let has_audio = !audios.is_empty();
            if has_audio {
                // Dropping on the timeline places the clip there, otherwise it
                // lands at the playhead. The lane under the pointer wins when
                // it is free; the model picks the first free lane otherwise.
                let (at_ms, lane) = self.audio_drop_position(pointer, context);
                self.import_audio_paths(audios, at_ms, lane);
            }
            let unsupported = others
                .iter()
                .filter(|path| path.is_file())
                .filter_map(|path| path.file_name())
                .filter_map(|name| name.to_str())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            if !unsupported.is_empty() {
                let names = unsupported.join(", ");
                if !has_videos && !has_audio {
                    self.set_error(format!(
                        "Can't add {names}: only video and audio files can join the edit."
                    ));
                } else {
                    // Keep the message until the probes finish so the append
                    // progress does not immediately overwrite it.
                    self.append_skipped = Some(names);
                }
            }
            let directories = others
                .into_iter()
                .filter(|path| path.is_dir())
                .collect::<Vec<_>>();
            self.import_paths_into_library(directories);
            return;
        }
        self.import_paths_into_library(paths);
    }

    fn import_paths_into_library(&mut self, paths: Vec<PathBuf>) {
        for path in paths {
            if path.is_dir() {
                self.add_recording_directory(path);
            } else if path.is_file() {
                let inside_library = self
                    .folders
                    .iter()
                    .any(|folder| path.starts_with(&folder.path));
                if inside_library {
                    let _ = self.catalog.refresh(&path);
                } else if let Some(parent) = path.parent() {
                    self.add_recording_directory(parent.to_path_buf());
                }
            }
        }
    }

    /// Maps a drop position onto the timeline, snapping to section boundaries
    /// when Snap is on (Shift bypasses it, as with trims).
    fn drop_placement(
        &self,
        pointer: Option<egui::Pos2>,
        context: &egui::Context,
    ) -> AppendPlacement {
        let Some((rect, duration_ms)) = crate::ui::timeline_drop_target(context) else {
            return AppendPlacement::Append;
        };
        let Some(position) = pointer else {
            return AppendPlacement::Append;
        };
        if duration_ms == 0 || !rect.contains(position) {
            return AppendPlacement::Append;
        }
        let fraction = ((position.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0);
        let mut timeline_ms = (duration_ms as f64 * fraction as f64).round() as u64;
        if self.timeline_snap && !context.input(|input| input.modifiers.shift) {
            let threshold = ((duration_ms as f32 / rect.width().max(1.0)) * 8.0).max(1.0) as u64;
            if let Some(project) = &self.project {
                let map = project.timeline_map();
                let mut candidates = Vec::with_capacity(map.spans.len() * 2 + 2);
                candidates.push(0);
                candidates.push(map.duration_ms);
                for span in &map.spans {
                    candidates.push(span.timeline_start_ms);
                    candidates.push(span.timeline_end_ms);
                }
                let mut best = timeline_ms;
                let mut best_distance = u64::MAX;
                for candidate in candidates {
                    let distance = candidate.abs_diff(timeline_ms);
                    if distance <= threshold && distance < best_distance {
                        best_distance = distance;
                        best = candidate;
                    }
                }
                timeline_ms = best;
            }
        }
        AppendPlacement::InsertAt(timeline_ms)
    }

    pub fn toggle_favorite(&mut self, id: &str) {
        let favorite = self
            .clips
            .iter()
            .find(|clip| clip.id == id)
            .is_some_and(|clip| clip.favorite);
        match self.catalog.set_favorite(id, !favorite) {
            Ok(()) => self.reload_page(false),
            Err(error) => self.set_error(error),
        }
    }

    pub fn set_game_correction(&mut self, id: &str, game: Option<String>) {
        let result = self.catalog.recording(id).and_then(|recording| {
            let recording = recording.context("Recording was not found")?;
            let game = game.filter(|value| !value.trim().is_empty());
            let correction = (game.is_some()
                || recording.title_override.is_some()
                || recording.recorded_at_override_ms.is_some())
            .then_some(RecordingCorrection {
                game,
                title: recording.title_override.clone(),
                recorded_at_ms: recording.recorded_at_override_ms,
            });
            self.catalog.set_correction(id, correction.as_ref())
        });
        match result {
            Ok(()) => self.reload_page(false),
            Err(error) => self.set_error(error),
        }
    }

    pub fn set_date_correction(&mut self, id: &str, value: &str) {
        let parsed = if value.trim().is_empty() {
            None
        } else {
            match chrono::NaiveDateTime::parse_from_str(value.trim(), "%Y-%m-%d %H:%M") {
                Ok(date) => match date.and_local_timezone(chrono::Local).single() {
                    Some(date) => Some(date.timestamp_millis()),
                    None => {
                        return self.set_error("The recording date is ambiguous in local time.");
                    }
                },
                Err(_) => return self.set_error("Use the recording date format YYYY-MM-DD HH:MM."),
            }
        };
        let result = self.catalog.recording(id).and_then(|recording| {
            let recording = recording.context("Recording was not found")?;
            let correction = (parsed.is_some()
                || recording.game_override.is_some()
                || recording.title_override.is_some())
            .then_some(RecordingCorrection {
                game: recording.game_override.clone(),
                title: recording.title_override.clone(),
                recorded_at_ms: parsed,
            });
            self.catalog.set_correction(id, correction.as_ref())
        });
        match result {
            Ok(()) => self.reload_page(false),
            Err(error) => self.set_error(error),
        }
    }

    pub fn remove_recording_directory(&mut self, index: usize) -> Option<PathBuf> {
        let folder = self.folders.get(index)?.clone();
        match self.catalog.remove_folder(folder.id) {
            Ok(()) => {
                self.folders.remove(index);
                self.sync_hotkey_environment();
                let _ = self.save_preferences();
                self.reload_page(false);
                Some(folder.path)
            }
            Err(error) => {
                self.set_error(error);
                None
            }
        }
    }

    pub fn begin_rename(&mut self, id: &str) {
        let Some(clip) = self.clips.iter().find(|clip| clip.id == id) else {
            return;
        };
        self.rename_text = clip.title.clone();
        self.rename_also_file = false;
        self.rename_target = Some(id.to_owned());
    }

    pub fn apply_rename(&mut self) {
        let (Some(id), mut name) = (
            self.rename_target.take(),
            self.rename_text.trim().to_owned(),
        ) else {
            return;
        };
        let also_file = self.rename_also_file;
        self.rename_also_file = false;
        if name.is_empty() {
            self.set_error(if also_file {
                "A recording filename cannot be empty."
            } else {
                "A recording name cannot be empty."
            });
            return;
        }
        if !also_file {
            match self.catalog.rename_recording_display(&id, &name) {
                Ok(_) => {
                    self.reload_page(false);
                    self.set_success(format!("Renamed recording to {name}"));
                }
                Err(error) => self.set_error(error),
            }
            return;
        }
        let old_path = self
            .clips
            .iter()
            .find(|clip| clip.id == id)
            .map(|clip| clip.path.clone());
        if Path::new(&name).extension().is_none()
            && let Some(extension) = old_path
                .as_ref()
                .and_then(|path| path.extension())
                .and_then(|extension| extension.to_str())
        {
            name.push('.');
            name.push_str(extension);
        }
        match self.catalog.rename_recording_paths(&id, &name) {
            Ok(outcome) => {
                if let Some((old, new)) = outcome.renamed.first() {
                    self.rewrite_draft_paths(old, new);
                }
                self.thumbnails.remove(&id);
                self.reload_page(false);
                self.set_success(format!("Renamed recording file to {name}"));
            }
            Err(error) => self.set_error(error),
        }
    }

    /// Updates saved drafts (and a currently open edit) after a physical rename.
    pub fn rewrite_draft_paths(&mut self, old: &Path, new: &Path) {
        if let Err(error) = self.storage.rewrite_source_path(old, new) {
            self.set_error(format!("Could not update saved edits: {error}"));
        }
        let mut changed = false;
        if let Some(project) = self.project.as_mut() {
            for segment in &mut project.segments {
                if segment.path == old {
                    segment.path = new.to_path_buf();
                    changed = true;
                }
            }
        }
        if self.playback_path.as_deref() == Some(old) {
            self.playback_path = Some(new.to_path_buf());
        }
        if changed {
            self.refresh_timeline_previews();
            self.save_editor_now();
        }
    }

    pub fn begin_delete(&mut self, id: &str) {
        self.confirm_delete = Some(id.to_owned());
    }

    pub fn delete_recording(&mut self, id: &str, include_companion: bool) {
        let Some(clip) = self.clips.iter().find(|clip| clip.id == id).cloned() else {
            return;
        };
        match self.catalog.delete_recording(
            id,
            DeleteOptions::recycle_bin_confirmed_with_companion(include_companion),
        ) {
            Ok(()) => {
                self.forget_clip(id);
                self.set_success(format!("Deleted {}", clip.title));
            }
            Err(error) => self.set_error(format!("Could not delete the recording: {error}")),
        }
    }

    /// Hides a recording without touching its file. Favorites, corrections,
    /// upload state and saved drafts are preserved for a later restore.
    pub fn remove_from_library(&mut self, id: &str) {
        let Some(clip) = self.clips.iter().find(|clip| clip.id == id).cloned() else {
            return;
        };
        match self.catalog.remove_from_library(id) {
            Ok(()) => {
                self.forget_clip(id);
                self.set_success(format!("Removed {} from the library", clip.title));
            }
            Err(error) => self.set_error(format!("Could not remove the recording: {error}")),
        }
    }

    /// Drops every in-memory trace of a recording after it left the library or
    /// the disk. The saved draft is intentionally kept.
    fn forget_clip(&mut self, id: &str) {
        self.clips.retain(|item| item.id != id);
        self.thumbnails.remove(id);
        if self.selected.as_deref() == Some(id) {
            self.selected = None;
        }
        if self.project_clip.as_deref() == Some(id) {
            self.project = None;
            self.project_clip = None;
            self.editor_recording = None;
            self.timeline_previews.clear();
            self.timeline_preview_keys.clear();
            self.timeline_waveforms.clear();
            self.stem_waveforms_wanted = false;
            self.stem_waveform_retry_at = None;
            self.tab = Tab::Library;
        }
    }

    /// Opens the details panel for one clip even when it was previously hidden.
    pub fn open_details(&mut self, id: &str) {
        self.tab = Tab::Library;
        self.selected = Some(id.to_owned());
    }

    pub(crate) fn has_saved_project(&self, id: &str) -> bool {
        self.storage.has_draft(id).unwrap_or(false)
    }

    fn select_latest(&mut self, confirm_share: bool) {
        self.startup_latest_pending = true;
        self.pending_latest_confirmation = confirm_share;
    }

    fn finish_latest_request(&mut self, confirm_share: bool) {
        let query = LibraryQuery {
            sort: RecordingSort::Recent,
            descending: true,
            page: noisetoggle_clip_studio::library::PageRequest {
                offset: 0,
                limit: 1,
            },
            ..LibraryQuery::default()
        };
        let Some(recording) = self
            .catalog
            .page(query)
            .ok()
            .and_then(|page| page.items.into_iter().next())
        else {
            return;
        };
        let clip = clip_from_recording(recording);
        self.clips.retain(|item| item.id != clip.id);
        self.clips.insert(0, clip.clone());
        self.select_clip(&clip.id);
        self.open_editor(&clip.id);
        if confirm_share {
            self.share_confirmation = Some(self.share_confirmation_for(&clip));
            self.set_status("Review the share details before confirming.".to_owned());
        }
    }

    fn poll_launch_requests(&mut self) {
        if self.last_request_poll.elapsed() < Duration::from_millis(250) {
            return;
        }
        self.last_request_poll = Instant::now();
        for request in native::take_launch_requests(&self.root) {
            match request {
                LaunchRequest::OpenLatest => self.select_latest(false),
                LaunchRequest::ConfirmQuickShare => self.select_latest(true),
            }
        }
    }

    fn reload_page(&mut self, report_empty: bool) {
        let previous = self.pending_library_page.take();
        let report_empty = report_empty || previous.is_some_and(|request| request.report_empty);
        self.queue_library_page(self.library_query(0), report_empty);
    }

    fn queue_library_page(&mut self, query: LibraryQuery, report_empty: bool) {
        self.pending_library_page = Some(LibraryPageRequest {
            query,
            report_empty,
            generation: self.library_query_generation,
        });
        self.begin_library_page();
    }

    fn begin_library_page(&mut self) {
        if self.library_page_rx.is_some() {
            return;
        }
        let Some(request) = self.pending_library_page.take() else {
            return;
        };
        let catalog = self.catalog.clone();
        let (sender, receiver) = mpsc::channel();
        self.library_page_rx = Some(receiver);
        std::thread::spawn(move || {
            let page = catalog
                .page(request.query.clone())
                .map_err(|error| format!("{error:#}"));
            let _ = sender.send(LibraryPageResult { request, page });
        });
    }

    fn poll_library_page(&mut self) {
        let Some(receiver) = &self.library_page_rx else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
        self.library_page_rx = None;
        if let Some(LibraryPageResult { request, page }) = result
            && request.generation == self.library_query_generation
        {
            match page {
                Ok(page) => {
                    self.loaded_total = page.total;
                    if request.query.page.offset == 0 {
                        self.clips = page.items.into_iter().map(clip_from_recording).collect();
                        self.scanned = true;
                        if request.report_empty && self.tab == Tab::Library && !self.scanning {
                            self.set_status(if self.clips.is_empty() {
                                "No matching recordings.".to_owned()
                            } else {
                                format!("{} recordings", self.loaded_total)
                            });
                        }
                    } else if request.query.page.offset == self.clips.len() {
                        let loaded = self
                            .clips
                            .iter()
                            .map(|clip| clip.id.clone())
                            .collect::<HashSet<_>>();
                        self.clips.extend(
                            page.items
                                .into_iter()
                                .filter(|recording| !loaded.contains(recording.recording_id()))
                                .map(clip_from_recording),
                        );
                    }
                }
                Err(error) => self.set_error(error),
            }
        }
        self.begin_library_page();
    }

    pub fn load_more_library(&mut self) {
        if self.library_page_rx.is_none() && self.pending_library_page.is_none() {
            self.queue_library_page(self.library_query(self.clips.len()), false);
        }
    }

    pub fn library_has_more(&self) -> bool {
        self.clips.len() < self.loaded_total
    }

    pub fn library_page_pending(&self) -> bool {
        self.library_page_rx.is_some()
    }

    pub fn cancel_library_scan(&mut self) {
        if self.catalog.cancel_scan() {
            self.set_status("Stopping the current scan…".to_owned());
        }
    }

    pub fn apply_library_filters(&mut self) {
        self.library_date_anchor_ms = chrono::Utc::now().timestamp_millis();
        self.library_query_generation = self.library_query_generation.wrapping_add(1);
        self.reload_page(true);
    }

    fn library_query(&self, offset: usize) -> LibraryQuery {
        let now_ms = self.library_date_anchor_ms;
        let recorded_from_ms = match self.date_filter {
            DateFilter::Any => None,
            DateFilter::LastDay => Some(now_ms - 86_400_000),
            DateFilter::LastWeek => Some(now_ms - 7 * 86_400_000),
            DateFilter::LastMonth => Some(now_ms - 30 * 86_400_000),
        };
        LibraryQuery {
            search: (!self.search.trim().is_empty()).then(|| self.search.clone()),
            game: self.game_filter.clone(),
            source: self.source_filter.as_deref().map(|source| match source {
                "NVIDIA" => RecordingSource::Nvidia,
                "AMD" => RecordingSource::Amd,
                "OBS" => RecordingSource::Obs,
                _ => RecordingSource::Other,
            }),
            favorites_only: self.scope == LibraryScope::Favorites,
            shared_only: self.scope == LibraryScope::Shared,
            recorded_from_ms: if self.scope == LibraryScope::Recent {
                Some(now_ms - 7 * 86_400_000)
            } else {
                recorded_from_ms
            },
            sort: match self.sort {
                LibrarySort::Newest | LibrarySort::Oldest => RecordingSort::Recent,
                LibrarySort::Name => RecordingSort::Filename,
                LibrarySort::Duration => RecordingSort::Duration,
                LibrarySort::Size => RecordingSort::Size,
            },
            descending: self.sort != LibrarySort::Oldest,
            page: noisetoggle_clip_studio::library::PageRequest { offset, limit: 200 },
            ..LibraryQuery::default()
        }
    }

    fn poll_scan(&mut self) {
        let mut events = Vec::new();
        let mut status = None;
        while let Ok((sample_events, sample_status)) = self.catalog_monitor_rx.try_recv() {
            events.extend(sample_events);
            status = Some(sample_status);
        }
        let Some(status) = status else {
            return;
        };
        let was_busy = self.catalog_status.busy;
        let reload = match status {
            Ok(status) => {
                self.scanning = status.busy;
                self.catalog_status = status;
                !events.is_empty() || (was_busy && !self.catalog_status.busy)
            }
            Err(error) => {
                self.set_error(error);
                false
            }
        };
        if let Some(folder_error) = events.iter().find_map(|event| match event {
            CatalogEvent::Error { message, .. } => Some(message.clone()),
            _ => None,
        }) {
            self.set_error(folder_error);
        }
        if self.scanned && self.preferences.notifications {
            for event in &events {
                let CatalogEvent::RecordingAdded { path, .. } = event else {
                    continue;
                };
                if let Some(notifier) = &mut self.notifier {
                    let title = path
                        .file_stem()
                        .and_then(|name| name.to_str())
                        .unwrap_or("recording");
                    let _ = notifier.notify(noisetoggle_clip_studio::notification::ShellNotification::RecordingDiscovered {
                        title,
                    });
                }
            }
        }
        // A background re-probe of the recording that is currently open (the
        // startup migration or the open-time repair) may have produced real
        // stream names. Match it by recording id so another recording's
        // metadata can never be adopted by the open project.
        if recording_update_targets_open_project(self.project_clip.as_deref(), &events) {
            self.refresh_open_project_audio_names();
        }
        if reload {
            self.reload_page(false);
        }
        if !self.scanning && !events.is_empty() {
            self.set_status(if self.catalog_status.total == 0 {
                "No recordings found in the configured folders.".to_owned()
            } else {
                format!(
                    "{} recording{} ready",
                    self.catalog_status.total,
                    if self.catalog_status.total == 1 {
                        ""
                    } else {
                        "s"
                    }
                )
            });
        }
        if !self.catalog_status.busy && !self.scanned && self.library_page_rx.is_none() {
            self.reload_page(true);
        }
        if !self.catalog_status.busy && self.scanned && self.startup_latest_pending {
            self.startup_latest_pending = false;
            let confirm = std::mem::take(&mut self.pending_latest_confirmation);
            self.finish_latest_request(confirm);
        }
    }

    pub(crate) fn save_editor_now(&mut self) {
        self.draft_save_at = Some(Instant::now() + Duration::from_millis(180));
        self.refresh_timeline_previews();
        self.refresh_live_effects();
        self.live_audio_dirty = true;
        // A saved audio edit is a discrete request to hear it right away.
        self.live_audio_apply_now = true;
    }

    pub fn change_history(&mut self, redo: bool) {
        let Some(project) = &mut self.project else {
            return;
        };
        // Remember which recording the selection named. A snapshot restore can
        // change the segment list (undoing a split, reorder or delete); the old
        // index must never silently point at a different clip afterwards, or a
        // join started from a stale selection can compare the wrong pair.
        let previous_path = self
            .selected_segment
            .and_then(|index| project.segments.get(index))
            .map(|segment| segment.path.clone());
        let result = if redo { project.redo() } else { project.undo() };
        if let Err(error) = result {
            self.set_error(error);
            return;
        }
        self.selected_segment = history_selection_after_restore(
            &project.segments,
            self.selected_segment,
            previous_path.as_deref(),
        );
        self.timeline_multi_selection.clear();
        // The restored project may have a different segment list; rebuild the
        // item selection from the restored legacy target so no stale index
        // survives the undo/redo.
        self.timeline_selection.clear();
        if let Some(index) = self.selected_segment {
            self.timeline_selection
                .select(TimelineItem::Video { segment: index });
        }
        self.set_playhead(self.playhead_ms);
        self.save_editor_now();
    }

    /// Changes one clip's playback speed as a single undoable edit while
    /// keeping the frame under the playhead over the same source content.
    ///
    /// The mpv preview is refreshed immediately: `set_playhead` re-resolves
    /// the segment and `seek_segment_source` sends the new rate before the
    /// seek, so playback never continues at a stale speed.
    pub fn apply_segment_speed(&mut self, index: usize, speed: f64) -> Result<()> {
        let speed = noisetoggle_clip_studio::project::normalize_speed(speed);
        let Some(project) = self.project.as_ref() else {
            return Err(anyhow!("Open a project before changing clip speed"));
        };
        let old_span = project
            .timeline_map()
            .spans
            .into_iter()
            .find(|span| span.segment_index == index)
            .ok_or_else(|| anyhow!("Clip {index} is not on the timeline"))?;
        let playhead_inside =
            (old_span.timeline_start_ms..=old_span.timeline_end_ms).contains(&self.playhead_ms);
        let source_under = old_span.timeline_to_source(self.playhead_ms);
        let Some(project) = self.project.as_mut() else {
            return Err(anyhow!("Open a project before changing clip speed"));
        };
        project.set_segment_speed(index, speed)?;
        let new_playhead = if playhead_inside {
            self.project
                .as_ref()
                .and_then(|project| {
                    project
                        .timeline_map()
                        .spans
                        .into_iter()
                        .find(|span| span.segment_index == index)
                })
                .map(|span| span.source_to_timeline(source_under))
        } else {
            None
        };
        self.set_playhead(new_playhead.unwrap_or(self.playhead_ms));
        self.live_audio_dirty = true;
        self.save_editor_now();
        self.set_success(format!(
            "Clip speed {}",
            noisetoggle_clip_studio::project::format_speed(speed)
        ));
        Ok(())
    }

    pub fn split_at_playhead(&mut self) {
        let Some(project) = &mut self.project else {
            return;
        };
        match project.split_at(self.playhead_ms) {
            Ok(index) => {
                self.selected_segment = Some(index);
                self.timeline_multi_selection.clear();
                // A split inserts the right half at `index`; every old index
                // before it keeps its meaning, so revalidate rather than trust
                // the old item list.
                self.timeline_selection.clear();
                self.timeline_selection
                    .select(TimelineItem::Video { segment: index });
                self.set_playhead(self.playhead_ms);
                self.save_editor_now();
                // A successful split is an info/success message, never an error.
                // `set_success` also clears a stale error so the toast is not
                // rendered in the error style.
                self.set_success("Clip split");
            }
            Err(error) => self.set_error(error),
        }
    }

    pub(crate) fn join_selected_segments(&mut self) {
        let Some(project) = self.project.as_ref() else {
            return;
        };
        let resolved = join_indices_for_selection(
            project,
            self.selected_segment,
            &self.timeline_multi_selection,
        );
        match resolved {
            Ok(indices) => self.join_timeline_segments(&indices),
            Err(error) => self.set_error(error),
        }
    }

    pub(crate) fn can_join_selected_segments(&self) -> bool {
        self.project.as_ref().is_some_and(|project| {
            join_indices_for_selection(
                project,
                self.selected_segment,
                &self.timeline_multi_selection,
            )
            .is_ok()
        })
    }

    /// Human-readable explanation for a disabled join action. Keeps the reason
    /// visible instead of silently doing nothing.
    pub(crate) fn join_selected_unavailable_reason(&self) -> Option<String> {
        let project = self.project.as_ref()?;
        join_indices_for_selection(
            project,
            self.selected_segment,
            &self.timeline_multi_selection,
        )
        .err()
        .map(|error| format!("{error:#}"))
    }

    pub(crate) fn join_timeline_cut(&mut self, left_index: usize) {
        self.join_timeline_segments(&[left_index, left_index.saturating_add(1)]);
    }

    /// Timeline milliseconds of footage trimmed away between the selected clip
    /// and a neighbour that could otherwise join. Drives the explicit
    /// "Join and restore removed footage" menu item, which never runs silently.
    pub(crate) fn restore_join_removed_footage_ms(&self) -> Option<u64> {
        let project = self.project.as_ref()?;
        let indices = restore_join_indices_for_selection(
            project,
            self.selected_segment,
            &self.timeline_multi_selection,
        )
        .ok()?;
        project
            .join_removed_footage(&indices)
            .ok()
            .map(|removed| removed.timeline_ms)
    }

    pub(crate) fn join_selected_restoring_removed_footage(&mut self) {
        let Some(project) = self.project.as_ref() else {
            return;
        };
        let resolved = restore_join_indices_for_selection(
            project,
            self.selected_segment,
            &self.timeline_multi_selection,
        );
        let indices = match resolved {
            Ok(indices) => indices,
            Err(error) => {
                self.set_error(error);
                return;
            }
        };
        let Some(project) = &mut self.project else {
            return;
        };
        match project.join_restoring_removed_footage(&indices) {
            Ok(index) => {
                self.selected_segment = Some(index);
                self.timeline_multi_selection.clear();
                self.timeline_selection.clear();
                self.timeline_selection
                    .select(TimelineItem::Video { segment: index });
                self.preview_solo = None;
                self.set_playhead(self.playhead_ms);
                self.save_editor_now();
                self.set_success("Clips joined and removed footage restored".to_owned());
            }
            Err(error) => self.set_error(error),
        }
    }

    fn join_timeline_segments(&mut self, indices: &[usize]) {
        let Some(project) = &mut self.project else {
            return;
        };
        match project.join_segments(indices) {
            Ok(index) => {
                self.selected_segment = Some(index);
                self.timeline_multi_selection.clear();
                self.timeline_selection.clear();
                self.timeline_selection
                    .select(TimelineItem::Video { segment: index });
                self.preview_solo = None;
                self.set_playhead(self.playhead_ms);
                self.save_editor_now();
                self.set_success("Clips joined".to_owned());
            }
            Err(error) => self.set_error(error),
        }
    }

    pub fn select_timeline_segment(&mut self, index: usize, extend: bool) {
        self.select_timeline_item(TimelineItem::Video { segment: index }, extend);
    }

    /// Selects (or Ctrl-toggles) one timeline item, then derives the legacy
    /// `selected_segment` / `timeline_multi_selection` values from it.
    pub(crate) fn select_timeline_item(&mut self, item: TimelineItem, extend: bool) {
        let target = click_target_for(item);
        self.timeline_selection = selection_after_click(&self.timeline_selection, target, extend);
        self.sync_legacy_selection();
    }

    /// Empty-space click: nothing is selected any more.
    pub(crate) fn clear_timeline_selection(&mut self) {
        self.timeline_selection =
            selection_after_click(&self.timeline_selection, TimelineClickTarget::Empty, false);
        self.selected_segment = None;
        self.timeline_multi_selection.clear();
    }

    /// Derives the legacy segment selection from the item selection.
    fn sync_legacy_selection(&mut self) {
        self.timeline_multi_selection = self
            .timeline_selection
            .items
            .iter()
            .filter_map(|item| match item {
                TimelineItem::Video { segment } => Some(*segment),
                _ => None,
            })
            .collect();
        match self.timeline_selection.legacy_selected_segment() {
            Some(segment) => self.selected_segment = Some(segment),
            // Text, Blur and AudioClip leave the legacy segment target alone;
            // only an empty selection clears it.
            None if self.timeline_selection.items.is_empty() => self.selected_segment = None,
            None => {}
        }
    }

    /// Drops selection entries that no longer address the project and re-derives
    /// the legacy values. Call after any operation that changes segments or
    /// clips (split, delete, join, undo/redo, reorder, insert, start new edit).
    pub(crate) fn revalidate_timeline_selection(&mut self) {
        match &self.project {
            Some(project) => self.timeline_selection.revalidate(project),
            None => self.timeline_selection.clear(),
        }
        self.sync_legacy_selection();
    }

    /// True when `item` is directly selected (drawn with the prominent outline).
    pub(crate) fn timeline_item_selected(&self, item: TimelineItem) -> bool {
        self.timeline_selection.is_selected(item)
    }

    /// True when `item` is the linked partner of a selected item (drawn with the
    /// subtle secondary indication).
    pub(crate) fn timeline_item_linked(&self, item: TimelineItem) -> bool {
        self.timeline_selection.is_linked_to_selection(item)
    }

    pub fn timeline_segment_selected(&self, index: usize) -> bool {
        self.timeline_selection
            .items
            .iter()
            .any(|item| matches!(item, TimelineItem::Video { segment } if *segment == index))
    }

    /// Delete key / toolbar Delete: acts on the actual selection per kind.
    pub fn delete_selected_segment(&mut self) {
        self.delete_timeline_selection();
    }

    /// Deletes every selected item by kind. Video is a non-ripple delete (the
    /// vacated span becomes a gap); embedded audio removes only that source;
    /// audio clips remove the clip; text and blur remove their effect.
    pub(crate) fn delete_timeline_selection(&mut self) {
        let items = self.timeline_selection.items.clone();
        if items.is_empty() {
            self.delete_legacy_selected_segment();
            return;
        }
        let Some(project) = self.project.as_mut() else {
            return;
        };
        let mut changed = false;
        let mut error = None;
        let mut video_segments: Vec<usize> = Vec::new();
        // A multi-item Delete is one user action, so coalesce every edit it
        // makes (audio removal, clip/effect delete, several segment deletes)
        // into a single undo step.
        project.set_history_gesture(true);
        for item in &items {
            match delete_action_for(*item) {
                TimelineDeleteAction::VideoLeaveGap { segment } => video_segments.push(segment),
                TimelineDeleteAction::RemoveEmbeddedAudio { segment, track_id } => {
                    match project.remove_audio_source(
                        segment,
                        track_id,
                        AudioRemovalScope::ThisClip,
                    ) {
                        Ok(()) => changed = true,
                        Err(problem) => error = Some(problem),
                    }
                }
                TimelineDeleteAction::AudioClip { id } => match project.delete_audio_clip(id) {
                    Ok(_) => changed = true,
                    Err(problem) => error = Some(problem),
                },
                TimelineDeleteAction::Text { index } => {
                    if let Some(id) = project.overlays.get(index).map(|overlay| overlay.id) {
                        match project.remove_text_overlay(id) {
                            Ok(_) => changed = true,
                            Err(problem) => error = Some(problem),
                        }
                    }
                }
                TimelineDeleteAction::Blur { index } => {
                    if let Some(id) = project.blur_regions.get(index).map(|region| region.id) {
                        match project.remove_blur_region(id) {
                            Ok(_) => changed = true,
                            Err(problem) => error = Some(problem),
                        }
                    }
                }
            }
        }
        video_segments.sort_unstable();
        video_segments.dedup();
        // Delete from the highest index so the lower indices remain valid.
        for segment in video_segments.iter().rev() {
            match project.delete_segment_leave_gap(*segment) {
                Ok(_) => changed = true,
                Err(problem) => error = Some(problem),
            }
        }
        project.set_history_gesture(false);
        if let Some(error) = error {
            self.set_error(error);
        }
        // Videos were removed highest-index first, so remap in the same order;
        // otherwise a surviving index could silently name a different clip.
        for segment in video_segments.iter().rev() {
            self.timeline_selection.remap_after_segment_delete(*segment);
        }
        self.revalidate_timeline_selection();
        if changed {
            self.set_playhead(self.playhead_ms);
            self.save_editor_now();
        }
    }

    /// Legacy single-segment Delete used when no item selection exists.
    fn delete_legacy_selected_segment(&mut self) {
        let (Some(index), Some(project)) = (self.selected_segment, &mut self.project) else {
            return;
        };
        let group = self.timeline_multi_selection.contains(&index)
            && self.timeline_multi_selection.len() > 1;
        let result = if group {
            let indices = self
                .timeline_multi_selection
                .iter()
                .copied()
                .collect::<Vec<_>>();
            project.delete_segments(&indices)
        } else {
            project.delete_segment_leave_gap(index).map(|_| ())
        };
        match result {
            Ok(()) => {
                self.timeline_multi_selection.clear();
                self.selected_segment = project
                    .segments
                    .len()
                    .checked_sub(1)
                    .map(|last| index.min(last));
                self.set_playhead(self.playhead_ms);
                self.save_editor_now();
            }
            Err(error) => self.set_error(error),
        }
    }

    /// Removes the selected section and closes the hole it leaves.
    ///
    /// The ordinary delete (`delete_selected_segment`) leaves the vacated
    /// space as a gap; this explicit ripple action removes it instead.
    pub fn ripple_delete_selected_segment(&mut self) {
        self.ripple_delete_timeline_selection();
    }

    /// Ripple Delete (Shift+Delete and the clip context menu): closes the gap
    /// after removing the selected video section(s).
    pub(crate) fn ripple_delete_timeline_selection(&mut self) {
        let mut segments = self
            .timeline_selection
            .items
            .iter()
            .filter_map(|item| match item {
                TimelineItem::Video { segment } => Some(*segment),
                _ => None,
            })
            .collect::<Vec<_>>();
        if segments.is_empty()
            && let Some(selected) = self.selected_segment
        {
            segments.push(selected);
        }
        if segments.is_empty() {
            return;
        }
        segments.sort_unstable();
        segments.dedup();
        let Some(project) = self.project.as_mut() else {
            return;
        };
        let result = if segments.len() == 1 {
            project.ripple_delete_segment(segments[0]).map(|_| ())
        } else {
            project.delete_segments(&segments)
        };
        let remaining = project.segments.len();
        match result {
            Ok(()) => {
                // Ripple shifts every later segment; rebuild the selection from
                // the clip that moved into the hole instead of keeping indices.
                let target = remaining.checked_sub(1).map(|last| segments[0].min(last));
                self.timeline_selection.clear();
                self.timeline_multi_selection.clear();
                if let Some(index) = target {
                    self.timeline_selection
                        .select(TimelineItem::Video { segment: index });
                }
                self.selected_segment = target;
                self.revalidate_timeline_selection();
                self.set_playhead(self.playhead_ms);
                self.save_editor_now();
            }
            Err(error) => self.set_error(error),
        }
    }

    pub fn add_text_overlay(&mut self) {
        let Some(project) = &mut self.project else {
            return;
        };
        let end_ms = project
            .duration_ms()
            .min(self.playhead_ms.max(self.new_overlay_ms) + 3_000);
        let start_ms = self.playhead_ms.min(end_ms.saturating_sub(1));
        let mut overlay = TextOverlay::new(self.new_overlay_text.trim(), start_ms, end_ms);
        overlay.x = 0.5;
        overlay.y = 0.82;
        match project.add_text_overlay(overlay) {
            Ok(id) => {
                self.selected_overlay = Some(id);
                self.new_overlay_text.clear();
                self.save_editor_now();
            }
            Err(error) => self.set_error(error),
        }
    }

    pub fn add_blur_region(&mut self) {
        let Some(project) = &mut self.project else {
            return;
        };
        let duration = project.duration_ms();
        let start_ms = self.playhead_ms.min(duration.saturating_sub(1));
        let end_ms = (start_ms + 3_000).min(duration);
        let region = BlurRegion {
            start_ms,
            end_ms,
            x: 0.35,
            y: 0.35,
            width: 0.30,
            height: 0.18,
            ..Default::default()
        };
        match project.add_blur_region(region) {
            Ok(_) => self.save_editor_now(),
            Err(error) => self.set_error(error),
        }
    }

    pub(crate) fn restart_preview(&mut self, clip: &Clip) -> Result<()> {
        self.ensure_player(clip)
    }

    fn ensure_player(&mut self, clip: &Clip) -> Result<()> {
        if !self.media.mpv.is_file() || !self.media_health.usable() {
            self.require_media();
            anyhow::bail!("mpv is not installed. Add the media components to preview video.");
        }
        let Some(host) = &self.preview_host else {
            anyhow::bail!("The native preview surface is unavailable");
        };
        if self.player.is_none() && self.player_start.is_none() {
            load_trace!("player-start", "spawning mpv");
            let exe = self.media.mpv.clone();
            let hwnd = host.handle();
            let hardware = self.preferences.hardware_decoding;
            let (sender, receiver) = mpsc::channel();
            let cancel = Arc::new(AtomicBool::new(false));
            let worker_cancel = Arc::clone(&cancel);
            let worker = std::thread::Builder::new()
                .name("clip-start-playback".into())
                .spawn(move || {
                    let result = Player::start_cancellable(&exe, hwnd, hardware, &worker_cancel)
                        .map_err(|error| format!("Could not open the video preview: {error:#}"));
                    let _ = sender.send(result);
                })?;
            self.player_start = Some(PendingPlayerStart {
                receiver,
                cancel,
                worker,
            });
        }
        if self.player_clip.as_deref() != Some(&clip.id) {
            self.player_clip = Some(clip.id.clone());
            self.playback_segment = None;
        }
        self.load_segment_for_project_time(self.playhead_ms)?;
        Ok(())
    }

    fn poll_player_start(&mut self) {
        let Some(start) = &self.player_start else {
            return;
        };
        let result = match start.receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("The preview worker stopped unexpectedly.".into())
            }
        };
        self.player_start = None;
        load_trace!("player-process-ready", "ok={}", result.is_ok());
        match result {
            Ok(player) => {
                self.playback_snapshot = player.snapshot();
                self.player = Some(player);
                self.apply_listening_volume();
                if let Err(error) = self.load_segment_for_project_time(self.playhead_ms) {
                    self.playback_error = Some(error.to_string());
                }
            }
            Err(error) => self.playback_error = Some(error),
        }
    }

    fn load_segment_for_project_time(&mut self, timeline_ms: u64) -> Result<()> {
        self.load_segment_for_project_time_mode(timeline_ms, false)
    }

    fn load_segment_for_project_time_mode(&mut self, timeline_ms: u64, scrub: bool) -> Result<()> {
        let gap = self
            .project
            .as_ref()
            .and_then(|project| project.timeline_map().gap_at(timeline_ms));
        if let Some((start_ms, end_ms)) = gap {
            let playing = !self.requested_pause;
            self.show_gap_frame(start_ms, end_ms, timeline_ms, playing);
            return Ok(());
        }
        let target = self.project.as_ref().and_then(|project| {
            let map = project.timeline_map();
            let position = map.timeline_to_source(timeline_ms)?;
            let segment = project.segments.get(position.segment_index)?;
            Some((
                position.segment_index,
                position.source_ms.min(segment.end_ms.saturating_sub(1)),
            ))
        });
        if self.gap_playback.is_some() {
            self.clear_gap_playback();
        }
        let Some((index, source_ms)) = target else {
            return Ok(());
        };
        self.seek_segment_source_mode(index, source_ms, scrub)
    }

    /// The gap overlay's drawing canvas. The video surface may not have a
    /// reported frame size yet, so fall back to the loaded media's display size
    /// and finally to a neutral HD canvas.
    fn gap_overlay_dimensions(&self) -> (u32, u32) {
        if let Some((width, height)) = self.preview_dimensions() {
            return (width, height);
        }
        let geometry = &self.playback_snapshot.media.display_geometry;
        if let (Some(width), Some(height)) = (
            geometry.display_width.or(geometry.width),
            geometry.display_height.or(geometry.height),
        ) && width > 1
            && height > 1
        {
            return (width, height);
        }
        (1_280, 720)
    }

    fn show_gap_overlay(&mut self) {
        let Some(player) = &self.player else {
            return;
        };
        let (width, height) = self.gap_overlay_dimensions();
        let overlay = gap_ass_overlay(width, height);
        if self.gap_overlay.as_ref() == Some(&overlay) {
            return;
        }
        if player
            .send(PlayerCommand::SetAssOverlay(overlay.clone()))
            .is_ok()
        {
            self.gap_overlay = Some(overlay);
        }
    }

    fn clear_gap_overlay(&mut self) {
        if self.gap_overlay.take().is_none() {
            return;
        }
        if let Some(player) = &self.player {
            let _ = player.send(PlayerCommand::ClearAssOverlay(GAP_OVERLAY_ID));
        }
    }

    /// Shows black at `timeline_ms` while it lies in empty timeline time. The
    /// gap clock is created paused unless this was reached by playback.
    fn show_gap_frame(&mut self, start_ms: u64, end_ms: u64, timeline_ms: u64, playing: bool) {
        self.show_gap_overlay();
        self.playhead_ms = timeline_ms.clamp(start_ms, end_ms);
        match self.gap_playback.as_mut() {
            Some(gap) => {
                gap.start_ms = start_ms;
                gap.end_ms = end_ms;
                // A seek inside the gap invalidates the loaded gap source's
                // position; re-load it (when playing) or leave it paused.
                gap.audio = false;
                gap.set_playing(playing && !self.requested_pause, timeline_ms);
            }
            None => {
                self.gap_playback = Some(GapPlayback::new(
                    start_ms,
                    end_ms,
                    timeline_ms,
                    playing && !self.requested_pause,
                ));
            }
        }
        if (!playing || self.requested_pause)
            && let Some(player) = &self.player
        {
            let _ = player.send(PlayerCommand::Pause(true));
        } else {
            self.ensure_gap_audio(start_ms, end_ms, timeline_ms);
        }
    }

    fn begin_gap_playback(&mut self, start_ms: u64, end_ms: u64) {
        self.playhead_ms = start_ms;
        self.gap_playback = Some(GapPlayback::new(
            start_ms,
            end_ms,
            start_ms,
            !self.requested_pause,
        ));
        self.show_gap_overlay();
        if let Some(player) = &self.player {
            let _ = player.send(PlayerCommand::Pause(true));
        }
        if !self.requested_pause {
            self.ensure_gap_audio(start_ms, end_ms, start_ms);
        }
    }

    /// Loads the black lavfi source with an `amovie` graph so external audio
    /// clips keep sounding across an empty gap. Does nothing when no audible
    /// clip overlaps the gap, leaving the original silent black path intact.
    fn ensure_gap_audio(&mut self, start_ms: u64, end_ms: u64, timeline_ms: u64) {
        if self.requested_pause {
            return;
        }
        let position = timeline_ms.clamp(start_ms, end_ms);
        let Some(player) = &self.player else {
            return;
        };
        let Some(project) = &self.project else {
            return;
        };
        let Some(graph) = crate::live_audio::gap_audio_graph(project, position, end_ms) else {
            return;
        };
        let (width, height) = self.gap_overlay_dimensions();
        let duration = end_ms.saturating_sub(position) as f64 / 1_000.0;
        let url = gap_lavfi_url(width, height, 30, duration);
        let speed = self.playback_rate.clamp(0.05, 16.0);
        // The graph is set before the load so mpv applies it to the new source,
        // matching the live-audio reload ordering.
        let sent = player
            .send(PlayerCommand::SetAudioGraph(Some(graph.clone())))
            .and_then(|_| {
                player.send(PlayerCommand::LoadWith(LoadRequest::from_url(
                    url.clone(),
                    0.0,
                    false,
                    speed,
                )))
            });
        match sent {
            Ok(()) => {
                self.live_audio_graph = Some(graph);
                self.playback_path = Some(PathBuf::from(&url));
                self.playback_handoff = false;
                self.live_audio_dirty = false;
                if let Some(gap) = self.gap_playback.as_mut() {
                    gap.audio = true;
                }
            }
            Err(error) => self.playback_error = Some(format!("Preview gap audio: {error}")),
        }
    }

    fn clear_gap_playback(&mut self) {
        self.gap_playback = None;
        self.clear_gap_overlay();
    }

    /// Advances the black interval on a wall clock and loads the next section
    /// exactly when it ends. Audio is silent because mpv stays paused.
    fn advance_gap_playback(&mut self, context: &egui::Context) {
        let Some(gap) = self.gap_playback else {
            return;
        };
        if self.requested_pause {
            return;
        }
        let position = gap.position_ms(self.playback_rate, Instant::now());
        if position < gap.end_ms {
            self.playhead_ms = position;
            context.request_repaint_after(Duration::from_millis(16));
            return;
        }
        self.playhead_ms = gap.end_ms;
        let had_audio = gap.audio;
        self.gap_playback = None;
        self.clear_gap_overlay();
        if had_audio {
            // Drop the gap audio graph before the next section loads so the
            // segment rebuilds its own track graph from a clean state.
            if let Some(player) = &self.player {
                let _ = player.send(PlayerCommand::SetAudioGraph(None));
            }
            self.live_audio_graph = None;
        }
        if let Err(error) = self.load_segment_for_project_time(self.playhead_ms) {
            self.playback_error = Some(error.to_string());
        }
        // mpv was paused for the whole gap; a same-file seek does not carry the
        // handoff flag that normally resumes playback.
        if !self.requested_pause
            && let Some(player) = &self.player
        {
            let _ = player.send(PlayerCommand::Pause(false));
        }
        self.playback_poll_until = Instant::now() + Duration::from_millis(160);
        context.request_repaint();
    }

    /// Same-segment seek. `scrub` selects a keyframe seek for pointer-rate
    /// trim dragging; the release path calls the exact variant once.
    fn seek_segment_source_mode(
        &mut self,
        index: usize,
        source_ms: u64,
        scrub: bool,
    ) -> Result<()> {
        // A real section is about to be shown: leave any black gap state.
        if self.gap_playback.is_some() {
            self.gap_playback = None;
            self.clear_gap_overlay();
        }
        let Some(player) = &self.player else {
            return Ok(());
        };
        let Some(project) = &self.project else {
            return Ok(());
        };
        let Some(segment) = project.segments.get(index) else {
            return Ok(());
        };
        let source = source_ms.min(segment.source_duration_ms.saturating_sub(1)) as f64 / 1_000.0;
        let speed = (segment.speed * self.playback_rate).clamp(0.05, 16.0);
        let path = std::path::absolute(&segment.path).unwrap_or_else(|_| segment.path.clone());
        if self.playback_path.as_ref() == Some(&path) {
            let previous_speed = self
                .playback_segment
                .and_then(|index| project.segments.get(index))
                .map(|segment| (segment.speed * self.playback_rate).clamp(0.05, 16.0));
            if previous_speed != Some(speed) || (self.playback_snapshot.speed - speed).abs() > 0.001
            {
                player.send(PlayerCommand::Speed(speed))?;
            }
            if scrub {
                player.send(PlayerCommand::SeekKeyframes(source))?;
            } else {
                player.send(PlayerCommand::Seek(source))?;
            }
        } else {
            if self.live_effects_copyback_requested.take().is_some() {
                player.set_hardware_decode_for_filters(false)?;
            }
            if self.live_audio_graph.is_some() {
                player.send(PlayerCommand::SetAudioGraph(None))?;
                self.live_audio_graph = None;
            }
            if let Some(plan) = self.live_effects.take() {
                if plan.video_filter.is_some() {
                    player.send(PlayerCommand::ClearVideoFilter(
                        live_effects::VIDEO_FILTER_LABEL.into(),
                    ))?;
                    player.set_hardware_decode_for_filters(false)?;
                }
                if plan.ass_overlay.is_some() {
                    player.send(PlayerCommand::ClearAssOverlay(live_effects::ASS_OVERLAY_ID))?;
                }
                if plan
                    .mpv_properties
                    .iter()
                    .any(|property| property.value == "no")
                {
                    player.send(PlayerCommand::SetVideoRotation("0".into()))?;
                }
            }
            if self.preview_selection.take().is_some() {
                player.send(PlayerCommand::ClearAssOverlay(
                    live_effects::SELECTION_OVERLAY_ID,
                ))?;
            }
            player.send(PlayerCommand::LoadWith(LoadRequest::new(
                path.clone(),
                source,
                true,
                speed,
            )))?;
            self.playback_path = Some(path);
            self.playback_handoff = true;
        }
        if self
            .preview_solo
            .is_some_and(|(segment, _)| segment != index)
        {
            self.preview_solo = None;
            self.audition_start_pending = false;
        }
        self.trace_seek_target = Some((Instant::now(), source));
        load_trace!("seek", "segment={index} source={source:.3}s");
        let seek_at = Instant::now();
        let preempt = self
            .last_seek_at
            .is_none_or(|at| seek_at.duration_since(at) > Duration::from_millis(250));
        self.last_seek_at = Some(seek_at);
        if preempt {
            self.preempt_preview_analysis();
        }
        // Stop preview analysis from claiming a worker between this seek and
        // the next UI poll.
        self.cache.set_interactive(true);
        self.cache_interactive = true;
        // A new clip can route audio differently, and mpv will not rebuild its
        // running chain for a property change alone; flag the transition so the
        // first update after it reloads the graph at the new source position.
        let clip_changed = self.playback_segment != Some(index);
        self.playback_segment = Some(index);
        self.live_audio_dirty = true;
        if clip_changed {
            self.live_audio_apply_now = true;
        }
        self.playback_source_position = source;
        self.playback_poll_until = Instant::now() + Duration::from_millis(160);
        self.live_effects_dirty = true;
        Ok(())
    }

    pub fn stop_playback(&mut self) {
        if let Some(start) = self.player_start.take() {
            start.cancel.store(true, Ordering::Relaxed);
            drop(start.receiver);
            let _ = start.worker.join();
        }
        self.player = None;
        self.player_clip = None;
        self.playback_segment = None;
        self.playback_path = None;
        self.live_effects = None;
        self.live_effects_copyback_requested = None;
        self.preview_selection = None;
        self.crop_preview_segment = None;
        self.reset_blur_preview();
        self.live_audio_graph = None;
        self.live_audio_dirty = true;
        self.live_effects_dirty = true;
        self.playback_finished = false;
        self.playback_handoff = false;
        self.requested_pause = true;
        self.gap_playback = None;
        self.gap_overlay = None;
        self.playback_snapshot = Snapshot::default();
        self.playback_source_position = 0.0;
        self.preview_range = None;
        self.trim_preview = false;
    }

    pub fn player_active(&self) -> bool {
        self.player.is_some() || self.player_start.is_some()
    }

    pub fn playback_diagnostics(&self) -> noisetoggle_clip_studio::playback::Diagnostics {
        self.player
            .as_ref()
            .map(Player::diagnostics)
            .unwrap_or_default()
    }

    pub fn preview_dimensions(&self) -> Option<(u32, u32)> {
        if let Some(frame) = &self.blur_preview.frame
            && self.blur_preview_frozen()
        {
            return Some((frame.width, frame.height));
        }
        if self.crop_preview_visible()
            && let Ok(source) = SourceGeometry::from_playback(&self.playback_snapshot.media)
        {
            return Some(source.display_dimensions());
        }
        if let Some(plan) = &self.live_effects {
            return Some((plan.target.width, plan.target.height));
        }
        let media = &self.playback_snapshot.media;
        media.width.zip(media.height).or_else(|| {
            self.editor_clip()
                .filter(|clip| clip.width > 0 && clip.height > 0)
                .map(|clip| (clip.width, clip.height))
        })
    }

    pub fn preview_loading(&self) -> bool {
        self.player_start.is_some() || self.playback_snapshot.loading
    }

    pub fn refresh_live_effects(&mut self) {
        self.live_effects_dirty = true;
    }

    pub(crate) fn set_crop_preview(&mut self, active: bool) {
        if self.crop_preview != active {
            self.crop_preview = active;
            self.live_effects_next_update = Instant::now();
            self.refresh_live_effects();
        }
    }

    /// Binds the crop preview to one segment. Playback keeps running: the raw
    /// source preview and the crop overlay only appear while that segment is
    /// the one on screen, and every other segment renders normally.
    pub(crate) fn set_crop_preview_segment(&mut self, segment: Option<usize>) {
        if self.crop_preview_segment != segment {
            self.crop_preview_segment = segment;
            self.live_effects_next_update = Instant::now();
            self.refresh_live_effects();
        }
    }

    pub(crate) fn crop_preview_visible(&self) -> bool {
        crop_preview_shown(
            self.crop_preview,
            self.crop_preview_segment,
            self.playback_segment,
        )
    }

    /// Segment currently loaded into the preview player, if any.
    pub(crate) fn preview_segment(&self) -> Option<usize> {
        self.playback_segment
    }

    /// Display dimensions of the segment at `index`, preferring the live frame
    /// when that segment is the one currently loaded.
    pub(crate) fn segment_preview_dimensions(&self, index: usize) -> Option<(u32, u32)> {
        if self.playback_segment == Some(index)
            && let Some(size) = self.preview_dimensions()
        {
            return Some(size);
        }
        let segment = self.project.as_ref()?.segments.get(index)?;
        if let Some(size) = self.preview_source_sizes.get(&segment.path).copied() {
            return Some(size);
        }
        self.clips
            .iter()
            .chain(self.editor_recording.iter())
            .find(|clip| clip.path == segment.path && clip.width > 0 && clip.height > 0)
            .map(|clip| (clip.width, clip.height))
    }

    pub fn show_preview_selection(&mut self, bounds: Option<[f64; 4]>, handles: bool) {
        let Some((width, height)) = self.preview_dimensions() else {
            return;
        };
        let target = TargetGeometry::new(width, height);
        let selection = if handles {
            live_effects::selection_overlay(bounds, target)
        } else {
            live_effects::selection_overlay_with_handles(bounds, target, false)
        };
        self.set_preview_selection(selection);
    }

    pub(crate) fn show_crop_selection(&mut self, bounds: Option<[f64; 4]>) {
        let selection = bounds.and_then(|bounds| {
            let (width, height) = self.preview_dimensions()?;
            live_effects::crop_selection_overlay(bounds, TargetGeometry::new(width, height))
        });
        self.set_preview_selection(selection);
    }

    fn set_preview_selection(
        &mut self,
        selection: Option<noisetoggle_clip_studio::playback::AssOverlay>,
    ) {
        let Some(player) = &self.player else { return };
        if selection != self.preview_selection {
            let command = selection.as_ref().map_or(
                PlayerCommand::ClearAssOverlay(live_effects::SELECTION_OVERLAY_ID),
                |overlay| PlayerCommand::SetAssOverlay(overlay.clone()),
            );
            if player.send(command).is_ok() {
                self.preview_selection = selection;
            }
        }
    }

    /// Builds the live plan for the current frame, optionally omitting one blur
    /// region. Returns `None` until mpv has reported the loaded media, matching
    /// the prerequisites of [`Self::update_live_effects`].
    fn current_live_plan(&mut self, exclude_blur: Option<u64>) -> Option<Result<LiveEffectPlan>> {
        let index = self.playback_segment?;
        if self.playback_snapshot.loading
            || self.playback_snapshot.media.path.as_ref() != self.playback_path.as_ref()
        {
            return None;
        }
        let mut source = SourceGeometry::from_playback(&self.playback_snapshot.media).ok()?;
        let display_size = source.display_dimensions();
        let (segment_path, first_path, hdr) = {
            let project = self.project.as_ref()?;
            let segment = project.segments.get(index)?;
            let first = project.segments.first()?;
            let hdr = self
                .clips
                .iter()
                .chain(self.editor_recording.iter())
                .any(|clip| clip.hdr && segment.path == clip.path);
            (segment.path.clone(), first.path.clone(), hdr)
        };
        self.preview_source_sizes.insert(segment_path, display_size);
        source.hdr = hdr;
        let (width, height) = self
            .preview_source_sizes
            .get(&first_path)
            .copied()
            .or_else(|| {
                self.editor_clip()
                    .filter(|clip| clip.path == first_path)
                    .filter(|clip| clip.width > 0 && clip.height > 0)
                    .map(|clip| (clip.width, clip.height))
            })
            .unwrap_or(display_size);
        let export_options = self
            .preview_export_options
            .clone()
            .unwrap_or_else(|| (&self.preferences).into());
        let (width, height) = match parse_preset(&export_options.preset) {
            ExportPreset::Custom => (export_options.width, export_options.height),
            preset => preset
                .standard_dimensions()
                .map_or((width, height), |(width, height, _)| (width, height)),
        };
        let target = TargetGeometry::new(width.max(2) & !1, height.max(2) & !1);
        let options = LiveEffectOptions {
            tone_map_hdr_to_sdr: self.preferences.tone_map_hdr,
            ..Default::default()
        };
        let project = self.project.as_ref()?;
        let plan = if self.crop_preview_visible() {
            let (width, height) = display_size;
            Ok(live_effects::source_only_plan(
                index,
                self.playhead_ms,
                TargetGeometry::new(width, height),
            ))
        } else if let Some(excluded) = exclude_blur {
            live_effects::build_excluding_blur(
                project,
                index,
                self.playhead_ms,
                &source,
                target,
                options,
                Some(excluded),
            )
        } else {
            live_effects::build(project, index, self.playhead_ms, &source, target, options)
        };
        Some(plan)
    }

    fn update_live_effects(&mut self) {
        let Some(player) = &self.player else { return };
        let Some(project) = &self.project else { return };
        let Some(index) = self.playback_segment else {
            return;
        };
        let media = &self.playback_snapshot.media;
        if self.playback_snapshot.loading || media.path.as_ref() != self.playback_path.as_ref() {
            return;
        }
        let boundary_changed = self.live_effects.as_ref().is_none_or(|plan| {
            plan.segment_index != index
                || self.playhead_ms < plan.timeline_ms
                || plan
                    .next_change_ms
                    .is_some_and(|boundary| self.playhead_ms >= boundary)
        });
        let now = Instant::now();
        if (!self.live_effects_dirty && !boundary_changed) || now < self.live_effects_next_update {
            return;
        }
        self.live_effects_next_update = now + Duration::from_millis(32);
        self.live_effects_dirty = false;
        if !boundary_changed
            && !self.crop_preview_visible()
            && self.live_effects_copyback_requested.is_none()
            && let Some(position) = self.preview_text_position
            && let Some(plan) = &mut self.live_effects
        {
            match live_effects::text_overlay_for_drag(
                project,
                self.playhead_ms,
                plan.target,
                position,
            ) {
                Ok(overlay) if overlay != plan.ass_overlay => {
                    let command = overlay.as_ref().map_or(
                        PlayerCommand::ClearAssOverlay(live_effects::ASS_OVERLAY_ID),
                        |overlay| PlayerCommand::SetAssOverlay(overlay.clone()),
                    );
                    match player.send(command) {
                        Ok(()) => plan.ass_overlay = overlay,
                        Err(error) => {
                            self.playback_error = Some(error.to_string());
                            self.live_effects_dirty = true;
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => self.playback_error = Some(format!("Preview text: {error}")),
            }
            return;
        }

        let Some(plan) = self.current_live_plan(self.installed_blur_exclusion()) else {
            return;
        };
        let Some(player) = &self.player else { return };
        match plan {
            Ok(plan) => {
                let wants_cpu_filter = plan.video_filter.is_some();
                let decoder_ready = !player.hardware_requested()
                    || player.cpu_filter_decode_ready()
                    || player.diagnostics().active_decoder.as_deref() == Some("no");
                if wants_cpu_filter && !decoder_ready {
                    if let Err(error) = player.set_hardware_decode_for_filters(true) {
                        self.playback_error = Some(error.to_string());
                        self.live_effects_dirty = true;
                        return;
                    }
                    let requested = self.live_effects_copyback_requested.get_or_insert(now);
                    if now.duration_since(*requested) < Duration::from_millis(450) {
                        self.live_effects_dirty = true;
                        return;
                    }
                }
                let was_waiting_for_copyback =
                    self.live_effects_copyback_requested.take().is_some();
                let previous_filter = self
                    .live_effects
                    .as_ref()
                    .and_then(|previous| previous.video_filter.as_ref());
                let filter_changed = previous_filter != plan.video_filter.as_ref();
                if self.live_effects.as_ref().is_none_or(|previous| {
                    previous.fingerprint != plan.fingerprint
                        || previous.ass_overlay != plan.ass_overlay
                }) {
                    for update in live_effects::update_from(self.live_effects.as_ref(), &plan) {
                        let command = match update {
                            LiveEffectCommand::Playback(command) => command,
                            LiveEffectCommand::Property(property) => {
                                PlayerCommand::SetVideoRotation(property.value)
                            }
                        };
                        if let Err(error) = player.send(command) {
                            self.playback_error = Some(error.to_string());
                            self.live_effects_dirty = true;
                            return;
                        }
                    }
                }
                if !wants_cpu_filter
                    && !self.blur_preview_holds_copyback()
                    && (previous_filter.is_some() || was_waiting_for_copyback)
                    && let Err(error) = player.set_hardware_decode_for_filters(false)
                {
                    self.playback_error = Some(error.to_string());
                    self.live_effects_dirty = true;
                    return;
                }
                if filter_changed
                    && self.requested_pause
                    && live_effects::paused_redecode_required(
                        self.live_effects.as_ref(),
                        &plan,
                        was_waiting_for_copyback,
                    )
                    && let Err(error) =
                        player.send(PlayerCommand::Seek(self.playback_source_position))
                {
                    self.playback_error = Some(error.to_string());
                }
                self.live_effects = Some(plan);
                self.live_effects_dirty |=
                    self.preview_text_position.is_some() && !self.crop_preview_visible();
            }
            Err(error) => self.playback_error = Some(format!("Preview effect: {error}")),
        }
    }

    /// True while a blur gesture is shown from the frozen capture instead of
    /// the live mpv surface.
    pub(crate) fn blur_preview_active(&self) -> bool {
        self.blur_preview.phase != BlurPreviewPhase::Idle
    }

    pub(crate) fn blur_preview_frozen(&self) -> bool {
        matches!(
            self.blur_preview.phase,
            BlurPreviewPhase::Frozen | BlurPreviewPhase::Releasing
        )
    }

    /// Copy-back decoding is kept for the whole gesture so the clean capture and
    /// the committed rebuild do not each pay a decoder reinitialisation.
    fn blur_preview_holds_copyback(&self) -> bool {
        matches!(
            self.blur_preview.phase,
            BlurPreviewPhase::Capturing | BlurPreviewPhase::Frozen
        )
    }

    /// Exclusion currently installed in the graph. The committed blur stays on
    /// screen until the reference frame has been captured.
    fn installed_blur_exclusion(&self) -> Option<u64> {
        if self.blur_preview.exclusion_pending {
            None
        } else {
            self.blur_preview.exclude
        }
    }

    /// Frozen frame texture plus optional blur patch texture and the normalized
    /// region the patch covers.
    pub(crate) fn blur_preview_textures(&self) -> Option<BlurPreviewTextures> {
        if !self.blur_preview_frozen() {
            return None;
        }
        let frame = self.blur_preview.frame.as_ref()?;
        let patch = self
            .blur_preview
            .patch_texture
            .as_ref()
            .zip(self.blur_preview.patch_region)
            .map(|(texture, region)| (texture.clone(), region));
        Some((frame.texture.clone(), patch))
    }

    /// Starts the frozen interactive preview for a blur draw/move/resize.
    ///
    /// Playback is paused once so the captured frame stays valid. Moving or
    /// resizing freezes the displayed frame (still carrying the region's blur)
    /// immediately, then rebuilds the graph without the region so a clean base
    /// can replace it; the clean capture is verified against the reference
    /// before it is used. The authoritative graph is restored on release.
    pub(crate) fn begin_blur_interaction(&mut self, exclude_blur: Option<u64>) {
        if self.blur_preview.phase == BlurPreviewPhase::Releasing {
            // A new gesture started before the previous overlay timed out.
            self.reset_blur_preview();
        }
        if self.blur_preview.phase != BlurPreviewPhase::Idle || self.player.is_none() {
            return;
        }
        let was_paused = self.playback_paused();
        if !was_paused {
            if let Some(player) = &self.player {
                let _ = player.send(PlayerCommand::Pause(true));
            }
            self.requested_pause = true;
            self.playback_poll_until = Instant::now() + Duration::from_millis(160);
        }
        self.blur_preview.exclude = exclude_blur;
        self.blur_preview.expected_fingerprint = self
            .current_live_plan(exclude_blur)
            .and_then(|plan| plan.ok())
            .map(|plan| plan.fingerprint);
        self.blur_preview.phase = BlurPreviewPhase::Capturing;
        self.blur_preview.started = Some(Instant::now());
        self.blur_preview.capture = None;
        self.blur_preview.reference_capture = None;
        self.blur_preview.reference_pixels = None;
        self.blur_preview.frame = None;
        self.blur_preview.patch_texture = None;
        self.blur_preview.patch_region = None;
        self.blur_preview.pending = live_effects::LatestWins::default();
        self.blur_preview.last_region = None;
        self.blur_preview.gate.reset();
        self.blur_preview.clean_attempts = 0;
        self.blur_preview.clean_retry_at = None;
        self.blur_preview.clean_deadline = None;
        self.blur_preview.await_pause_until = None;
        self.live_effects_dirty = true;
        self.live_effects_next_update = Instant::now();
        if exclude_blur.is_some() {
            self.blur_preview.exclusion_pending = true;
            self.blur_preview.clean_deadline = Some(Instant::now() + Duration::from_millis(3_000));
            if was_paused {
                self.request_reference_capture();
            } else {
                // Wait for mpv to report the pause before reading the frame, so
                // the reference and the clean capture show the same instant.
                self.blur_preview.await_pause_until =
                    Some(Instant::now() + Duration::from_millis(450));
            }
        } else {
            // Drawing a new region: the frame already excludes it.
            self.blur_preview.exclusion_pending = false;
            self.update_live_effects();
            self.request_blur_capture();
        }
    }

    /// Queues the newest geometry for the interactive preview.
    pub(crate) fn request_blur_preview(&mut self, region: &BlurRegion) {
        if self.blur_preview.phase == BlurPreviewPhase::Idle {
            return;
        }
        self.blur_preview.last_region = Some(region.clone());
        self.blur_preview.pending.push(region.clone());
    }

    /// Applies the committed project state and starts the authoritative rebuild.
    pub(crate) fn finish_blur_interaction(&mut self) {
        if self.blur_preview.phase == BlurPreviewPhase::Idle {
            return;
        }
        self.blur_preview.exclude = None;
        self.blur_preview.pending = live_effects::LatestWins::default();
        self.blur_preview.release_target = self
            .current_live_plan(None)
            .and_then(|plan| plan.ok())
            .map(|plan| plan.fingerprint);
        self.live_effects_dirty = true;
        self.live_effects_next_update = Instant::now();
        self.update_live_effects();
        self.playback_poll_until = Instant::now() + Duration::from_millis(220);
        if self.blur_preview.frame.is_some() {
            self.blur_preview.phase = BlurPreviewPhase::Releasing;
            // Keep the frozen frame until the authoritative graph is installed
            // (copy-back can take up to ~900ms), with a hard deadline so an
            // mpv failure cannot pin the overlay.
            self.blur_preview.release_at = Some(Instant::now() + Duration::from_millis(120));
            self.blur_preview.release_deadline =
                Some(Instant::now() + Duration::from_millis(1_200));
        } else {
            self.reset_blur_preview();
        }
    }

    /// Abandons the interaction without committing (Escape, player loss).
    pub(crate) fn cancel_blur_interaction(&mut self) {
        if self.blur_preview.phase == BlurPreviewPhase::Idle {
            return;
        }
        self.blur_preview.exclude = None;
        self.blur_preview.pending = live_effects::LatestWins::default();
        self.live_effects_dirty = true;
        self.live_effects_next_update = Instant::now();
        self.update_live_effects();
        self.reset_blur_preview();
    }

    fn reset_blur_preview(&mut self) {
        if let Some(capture) = self.blur_preview.capture.take() {
            let _ = fs::remove_file(capture.path);
        }
        if let Some(capture) = self.blur_preview.reference_capture.take() {
            let _ = fs::remove_file(capture.path);
        }
        self.blur_preview.phase = BlurPreviewPhase::Idle;
        self.blur_preview.exclude = None;
        self.blur_preview.expected_fingerprint = None;
        self.blur_preview.reference_pixels = None;
        self.blur_preview.exclusion_pending = false;
        self.blur_preview.await_pause_until = None;
        self.blur_preview.clean_attempts = 0;
        self.blur_preview.clean_retry_at = None;
        self.blur_preview.clean_deadline = None;
        self.blur_preview.frame = None;
        self.blur_preview.patch_texture = None;
        self.blur_preview.patch_region = None;
        self.blur_preview.last_region = None;
        self.blur_preview.release_at = None;
        self.blur_preview.release_deadline = None;
        self.blur_preview.release_target = None;
        self.blur_preview.started = None;
        // Re-evaluate the decoder mode now that the gesture no longer holds
        // copy-back decoding.
        self.live_effects_dirty = true;
        self.live_effects_next_update = Instant::now();
    }

    /// Requests the frame as displayed before the dragged region is removed
    /// from the graph. It freezes the gesture immediately.
    fn request_reference_capture(&mut self) {
        if self.blur_preview.phase != BlurPreviewPhase::Capturing
            || !self.blur_preview.exclusion_pending
            || self.blur_preview.reference_capture.is_some()
            || self.blur_preview.reference_pixels.is_some()
            || self.blur_preview.frame.is_some()
        {
            return;
        }
        let Some(player) = &self.player else { return };
        self.blur_preview.capture_counter = self.blur_preview.capture_counter.wrapping_add(1);
        let path = std::env::temp_dir().join(format!(
            "noisetoggle-blur-ref-{}-{}.png",
            std::process::id(),
            self.blur_preview.capture_counter
        ));
        if player
            .send(PlayerCommand::ScreenshotToFile {
                path: path.clone(),
                video_only: true,
            })
            .is_err()
        {
            return;
        }
        self.blur_preview.reference_capture = Some(PendingBlurCapture {
            path,
            deadline: Instant::now() + Duration::from_millis(900),
            last_size: 0,
            stable_polls: 0,
        });
    }

    /// Installs the graph without the dragged region and asks for the clean
    /// frame.
    fn install_exclusion_plan(&mut self) {
        if !self.blur_preview.exclusion_pending {
            return;
        }
        self.blur_preview.exclusion_pending = false;
        self.blur_preview.clean_deadline = Some(Instant::now() + Duration::from_millis(1_800));
        self.blur_preview.expected_fingerprint = self
            .current_live_plan(self.blur_preview.exclude)
            .and_then(|plan| plan.ok())
            .map(|plan| plan.fingerprint);
        self.live_effects_dirty = true;
        self.live_effects_next_update = Instant::now();
        self.update_live_effects();
        self.request_blur_capture();
    }

    /// Requests the clean frame as soon as the clean plan is installed.
    fn request_blur_capture(&mut self) {
        if self.blur_preview.exclusion_pending
            || !matches!(
                self.blur_preview.phase,
                BlurPreviewPhase::Capturing | BlurPreviewPhase::Frozen
            )
            || self.blur_preview.capture.is_some()
        {
            return;
        }
        let installed = self.live_effects.as_ref().map(|plan| plan.fingerprint);
        let ready = match (installed, self.blur_preview.expected_fingerprint) {
            (Some(installed), Some(expected)) => installed == expected,
            _ => false,
        };
        if !ready {
            return;
        }
        let Some(player) = &self.player else { return };
        // "video" excludes subtitles and every OSD/ASS overlay, so the frozen
        // base holds only program video. Text overlays are hidden for the
        // duration of the gesture and return with the authoritative rebuild.
        self.blur_preview.capture_counter = self.blur_preview.capture_counter.wrapping_add(1);
        let path = std::env::temp_dir().join(format!(
            "noisetoggle-blur-frame-{}-{}.png",
            std::process::id(),
            self.blur_preview.capture_counter
        ));
        if player
            .send(PlayerCommand::ScreenshotToFile {
                path: path.clone(),
                video_only: true,
            })
            .is_err()
        {
            return;
        }
        self.blur_preview.capture = Some(PendingBlurCapture {
            path,
            deadline: Instant::now() + Duration::from_millis(2_500),
            last_size: 0,
            stable_polls: 0,
        });
    }

    fn poll_blur_preview(&mut self, context: &egui::Context) {
        if self.blur_preview.phase == BlurPreviewPhase::Idle {
            return;
        }
        let interval = if self.blur_preview.phase == BlurPreviewPhase::Capturing {
            8
        } else {
            16
        };
        context.request_repaint_after(Duration::from_millis(interval));
        match self.blur_preview.phase {
            BlurPreviewPhase::Idle => {}
            BlurPreviewPhase::Capturing => {
                self.poll_reference_capture(context);
                if self.blur_preview.phase == BlurPreviewPhase::Capturing
                    && self.blur_preview.frame.is_none()
                    && self
                        .blur_preview
                        .started
                        .is_some_and(|started| started.elapsed() > Duration::from_millis(3_000))
                {
                    // Loading, copy-back or a screenshot error kept both frames
                    // away. Fall back to the committed preview instead of
                    // blocking the gesture.
                    self.cancel_blur_interaction();
                    return;
                }
                self.poll_clean_capture(context);
            }
            BlurPreviewPhase::Frozen => {
                // The gesture may have frozen on the reference frame before the
                // clean capture was verified.
                if self.blur_preview.reference_pixels.is_some() {
                    self.poll_clean_capture(context);
                }
                if self.blur_preview.phase != BlurPreviewPhase::Frozen {
                    return;
                }
                // Playback, a seek, a segment change or a player restart
                // invalidates the frozen frame. Classification latency after
                // the pause means positions can differ by a few milliseconds,
                // so a quarter second of tolerance is allowed.
                let stale = match self.blur_preview.frame.as_ref() {
                    None => true,
                    Some(frame) => {
                        !self.playback_paused()
                            || self.playback_segment != Some(frame.key.segment_index)
                            || (self.playback_source_position.max(0.0) - frame.key.source_ms as f64)
                                .abs()
                                > 250.0
                    }
                };
                if stale {
                    self.cancel_blur_interaction();
                } else {
                    self.apply_pending_blur_patch(context);
                }
            }
            BlurPreviewPhase::Releasing => {
                let now = Instant::now();
                let installed = self.live_effects.as_ref().map(|plan| plan.fingerprint);
                let matched = match (installed, self.blur_preview.release_target) {
                    (Some(installed), Some(target)) => installed == target,
                    _ => true,
                };
                let minimum_elapsed = self
                    .blur_preview
                    .release_at
                    .is_none_or(|minimum| now >= minimum);
                let deadline_passed = self
                    .blur_preview
                    .release_deadline
                    .is_some_and(|deadline| now >= deadline);
                if (matched && minimum_elapsed) || deadline_passed {
                    self.reset_blur_preview();
                }
            }
        }
    }

    /// Freezes the frame that is still on screen (with the region's blur) as
    /// soon as the pause has landed and its bytes are on disk.
    fn poll_reference_capture(&mut self, context: &egui::Context) {
        if self.blur_preview.phase != BlurPreviewPhase::Capturing {
            return;
        }
        if let Some(until) = self.blur_preview.await_pause_until {
            if !self.playback_snapshot.paused && Instant::now() < until {
                return;
            }
            self.blur_preview.await_pause_until = None;
            self.request_reference_capture();
            return;
        }
        let Some(capture) = self.blur_preview.reference_capture.as_mut() else {
            return;
        };
        let expired = Instant::now() >= capture.deadline;
        if !capture_file_stable(capture) {
            if expired {
                if let Some(capture) = self.blur_preview.reference_capture.take() {
                    let _ = fs::remove_file(capture.path);
                }
                // No reference frame: fall back to capturing the clean frame.
                self.install_exclusion_plan();
            }
            return;
        }
        let Some(capture) = self.blur_preview.reference_capture.take() else {
            return;
        };
        let Some((pixels, width, height)) = load_capture(capture) else {
            self.install_exclusion_plan();
            return;
        };
        let texture = blur_frame_texture(context, &pixels, width, height);
        let key = live_effects::BlurFrameKey::new(
            self.playback_segment.unwrap_or_default(),
            self.playback_source_position.round().max(0.0) as u64,
            width,
            height,
        );
        self.blur_preview.reference_pixels = Some(Arc::clone(&pixels));
        self.blur_preview.frame = Some(BlurFrameTexture {
            texture,
            pixels,
            key,
            width,
            height,
        });
        self.blur_preview.phase = BlurPreviewPhase::Frozen;
        self.blur_preview.gate.reset();
        self.requeue_last_blur_region();
        self.apply_pending_blur_patch(context);
        // The reference bytes are on the CPU now, so installing the exclusion
        // cannot change what the overlay shows.
        self.install_exclusion_plan();
    }

    fn poll_clean_capture(&mut self, context: &egui::Context) {
        let now = Instant::now();
        if self.blur_preview.capture.is_none() {
            if let Some(at) = self.blur_preview.clean_retry_at {
                if now >= at {
                    self.blur_preview.clean_retry_at = None;
                    self.request_blur_capture();
                }
                return;
            }
            // The clean plan can take a frame or two (decoder copy-back) before
            // it is installed; keep asking until the screenshot is queued.
            if !self.blur_preview.exclusion_pending {
                self.request_blur_capture();
            }
            return;
        }
        let Some(capture) = self.blur_preview.capture.as_mut() else {
            return;
        };
        let expired = now >= capture.deadline;
        if !capture_file_stable(capture) {
            if expired {
                if let Some(capture) = self.blur_preview.capture.take() {
                    let _ = fs::remove_file(capture.path);
                }
                self.retry_or_accept_clean_capture(context, None);
            }
            return;
        }
        let Some(capture) = self.blur_preview.capture.take() else {
            return;
        };
        self.retry_or_accept_clean_capture(context, load_capture(capture));
    }

    /// Replaces the reference base only when the clean capture demonstrably
    /// re-rendered. A stale screenshot (the paused re-decode is asynchronous)
    /// is requested again until the deadline.
    fn retry_or_accept_clean_capture(
        &mut self,
        context: &egui::Context,
        frame: Option<(Arc<Vec<u8>>, u32, u32)>,
    ) {
        let now = Instant::now();
        let verified = match (&frame, &self.blur_preview.reference_pixels) {
            (Some((pixels, width, height)), Some(reference)) => self
                .excluded_region_bounds()
                .and_then(|bounds| {
                    live_effects::region_change(reference, pixels, *width, *height, bounds)
                })
                .is_none_or(|change| live_effects::clean_capture_rendered(&change)),
            (Some(_), None) => true,
            (None, _) => false,
        };
        let deadline_passed = self
            .blur_preview
            .clean_deadline
            .is_some_and(|deadline| now >= deadline);
        if verified {
            if let Some((pixels, width, height)) = frame {
                self.accept_clean_frame(context, pixels, width, height);
            }
            self.blur_preview.reference_pixels = None;
            self.blur_preview.clean_retry_at = None;
        } else if deadline_passed || self.blur_preview.clean_attempts >= 6 {
            // Give up asking: keep the reference base (the committed rebuild
            // restores the authored blur on release) or abandon an empty draw.
            self.blur_preview.reference_pixels = None;
            self.blur_preview.clean_retry_at = None;
            if self.blur_preview.frame.is_none() {
                self.cancel_blur_interaction();
            }
        } else {
            self.blur_preview.clean_attempts += 1;
            self.blur_preview.clean_retry_at = Some(now + Duration::from_millis(40));
        }
    }

    fn accept_clean_frame(
        &mut self,
        context: &egui::Context,
        pixels: Arc<Vec<u8>>,
        width: u32,
        height: u32,
    ) {
        let texture = blur_frame_texture(context, &pixels, width, height);
        let key = live_effects::BlurFrameKey::new(
            self.playback_segment.unwrap_or_default(),
            self.playback_source_position.round().max(0.0) as u64,
            width,
            height,
        );
        self.blur_preview.frame = Some(BlurFrameTexture {
            texture,
            pixels,
            key,
            width,
            height,
        });
        self.blur_preview.reference_pixels = None;
        self.blur_preview.clean_retry_at = None;
        self.blur_preview.phase = BlurPreviewPhase::Frozen;
        self.blur_preview.gate.reset();
        self.requeue_last_blur_region();
        self.apply_pending_blur_patch(context);
    }

    /// Normalized bounds of the dragged region as the committed project still
    /// holds them (the gesture only writes the project on release).
    fn excluded_region_bounds(&self) -> Option<[f64; 4]> {
        let id = self.blur_preview.exclude?;
        let region = self
            .project
            .as_ref()?
            .blur_regions
            .iter()
            .find(|region| region.id == id)?;
        Some([region.x, region.y, region.width, region.height])
    }

    /// Keeps the patch visible across a base-frame swap: the newest pointer
    /// geometry is re-queued when the swap has already consumed the pending
    /// request.
    fn requeue_last_blur_region(&mut self) {
        if self.blur_preview.pending.has_pending() {
            return;
        }
        if let Some(region) = self.blur_preview.last_region.clone() {
            self.blur_preview.pending.push(region);
        }
    }

    fn apply_pending_blur_patch(&mut self, context: &egui::Context) {
        if !self.blur_preview.pending.has_pending() {
            return;
        }
        let now = Instant::now();
        if !self.blur_preview.gate.ready(now) {
            return;
        }
        let frame = self.blur_preview.frame.as_ref();
        let pending = self.blur_preview.pending.latest();
        let rendered = frame.zip(pending).and_then(|(frame, region)| {
            let dims = TargetGeometry::new(frame.width, frame.height);
            let layout = live_effects::blur_patch_layout(region, dims).ok()?;
            let pixels = live_effects::render_blur_patch(
                frame.pixels.as_slice(),
                frame.width,
                frame.height,
                &layout,
            )
            .ok()?;
            Some((layout, region.clone(), pixels))
        });
        let Some((layout, region, pixels)) = rendered else {
            // Collapsed or out-of-frame geometry leaves the last valid patch
            // in place; drop the request so it cannot spin.
            let _ = self.blur_preview.pending.take();
            return;
        };
        let _ = self.blur_preview.pending.take();
        let color = egui::ColorImage::from_rgba_unmultiplied(
            [
                layout.texture_width as usize,
                layout.texture_height as usize,
            ],
            &pixels,
        );
        match &mut self.blur_preview.patch_texture {
            Some(texture) => texture.set(color, egui::TextureOptions::LINEAR),
            None => {
                let texture =
                    context.load_texture("blur-preview-patch", color, egui::TextureOptions::LINEAR);
                self.blur_preview.patch_texture = Some(texture);
            }
        }
        self.blur_preview.patch_region = Some([region.x, region.y, region.width, region.height]);
        self.blur_preview.gate.mark(now);
    }

    fn update_live_audio(&mut self) {
        let now = Instant::now();
        // While a gap drives preview, the segment graph must not overwrite the
        // gap's amovie graph (this runs every 75 ms while `playback_segment`
        // still points at the section before the gap).
        if self.gap_playback.is_some() {
            return;
        }
        let Some(player) = &self.player else { return };
        let Some((project, index)) = self.project.as_ref().zip(self.playback_segment) else {
            return;
        };
        if !self.live_audio_dirty
            || now < self.live_audio_next_update
            || self.playback_snapshot.loading
            || self.playback_snapshot.media.path.as_ref() != self.playback_path.as_ref()
        {
            return;
        }
        self.live_audio_dirty = false;
        self.live_audio_next_update = now + Duration::from_millis(75);
        let apply_now = std::mem::take(&mut self.live_audio_apply_now);
        let tracks = &self.playback_snapshot.media.tracks;
        if self.playback_handoff && tracks.is_empty() {
            self.live_audio_dirty = true;
            return;
        }
        let preview_solo = self.preview_solo.filter(|(segment, _)| *segment == index);
        // A companion (separate microphone file) has no mpv track, so its
        // Solo is passed through by track id instead of an mpv audition.
        let segment_solo = preview_solo.map(|(_, track_id)| track_id);
        let audition = preview_solo
            .and_then(|(_, ordinal)| {
                tracks
                    .iter()
                    .filter(|track| {
                        track.kind == noisetoggle_clip_studio::playback::TrackKind::Audio
                            && !track.external
                    })
                    .nth(ordinal as usize)
            })
            .map(|track| track.id);
        let source_ms = (self.playback_source_position * 1_000.0).round().max(0.0) as u64;
        let graph = crate::live_audio::mix_graph_at_with_segment_solo(
            project,
            index,
            tracks,
            audition,
            segment_solo,
            source_ms,
        );
        if graph != self.live_audio_graph {
            // mpv keeps the lavfi graph that was active when playback started;
            // setting the property during playback is acknowledged but the
            // running audio chain is not rebuilt until the next load. Reload the
            // same source at the current position so a live mute/volume/solo
            // edit is heard immediately instead of at the next clip boundary.
            let live_playing = !self.playback_snapshot.paused
                && !self.playback_handoff
                && !self.playback_snapshot.loading;
            let reload_now = live_playing && apply_now && now >= self.live_audio_next_reload;
            match player.send(PlayerCommand::SetAudioGraph(graph.clone())) {
                Ok(()) => {
                    self.live_audio_graph = graph;
                    if reload_now && let Some(segment) = project.segments.get(index) {
                        self.live_audio_next_reload = now + Duration::from_millis(400);
                        // Re-loading the same source at the current position is
                        // what actually rebuilds mpv's audio chain with the new
                        // lavfi graph; a property set on a running chain is
                        // acknowledged but not heard until the next load/seek.
                        let speed = (segment.speed * self.playback_rate).clamp(0.05, 16.0);
                        let path = std::path::absolute(&segment.path)
                            .unwrap_or_else(|_| segment.path.clone());
                        let source = self.playback_source_position.max(0.0);
                        match player.send(PlayerCommand::LoadWith(LoadRequest::new(
                            path.clone(),
                            source,
                            false,
                            speed,
                        ))) {
                            Ok(()) => {
                                self.playback_path = Some(path);
                                self.playback_handoff = true;
                                self.requested_pause = false;
                                // The reload clears mpv's video filter chain too;
                                // forget the applied plan so live effects return.
                                self.live_effects = None;
                                self.live_effects_dirty = true;
                            }
                            Err(error) => {
                                self.playback_error = Some(format!("Preview audio: {error}"));
                            }
                        }
                    }
                }
                Err(error) => {
                    self.playback_error = Some(format!("Preview audio: {error}"));
                    self.live_audio_dirty = true;
                    return;
                }
            }
        }
        let resume_after_load = self.playback_handoff && !self.requested_pause;
        self.playback_handoff = false;
        let start_audition = audition.is_some() && std::mem::take(&mut self.audition_start_pending);
        if resume_after_load || start_audition {
            if let Err(error) = player.send(PlayerCommand::Pause(false)) {
                self.playback_error = Some(error.to_string());
            } else {
                self.requested_pause = false;
            }
        }
    }

    pub(crate) fn audition_audio_track(&mut self, target: Option<(usize, u32)>) {
        if let Some((index, _)) = target {
            let Some(span) = self.project.as_ref().and_then(|project| {
                project
                    .timeline_map()
                    .spans
                    .into_iter()
                    .find(|span| span.segment_index == index)
            }) else {
                return;
            };
            if !(span.timeline_start_ms..span.timeline_end_ms).contains(&self.playhead_ms) {
                self.set_playhead(span.timeline_start_ms);
            }
            if self.player.is_none()
                && let Some(clip) = self.editor_clip().cloned()
                && let Err(error) = self.ensure_player(&clip)
            {
                self.set_error(error);
                return;
            }
        }
        self.preview_solo = target;
        self.audition_start_pending = target.is_some() && self.playback_paused();
        self.live_audio_next_update = Instant::now();
        self.live_audio_apply_now = true;
        self.refresh_live_audio();
    }

    pub fn refresh_live_audio(&mut self) {
        self.live_audio_dirty = true;
    }

    pub fn preview_source_edge(&mut self, index: usize, source_ms: u64) {
        if !self.trim_preview {
            self.requested_pause = true;
            if let Some(player) = &self.player {
                let _ = player.send(PlayerCommand::Pause(true));
            }
        }
        self.trim_preview = true;
        // Keyframe seeks stay responsive while the handle moves; the playback
        // layer coalesces them to one in-flight target plus the newest queued
        // one. The release path (`set_playhead` after the edit commits) sends
        // one exact seek.
        if let Err(error) = self.seek_segment_source_mode(index, source_ms, true) {
            self.playback_error = Some(error.to_string());
        }
    }

    pub fn set_playhead(&mut self, timeline_ms: u64) {
        self.trim_preview = false;
        self.preview_range = None;
        let duration = self.project.as_ref().map_or(0, Project::duration_ms);
        self.playhead_ms = timeline_ms.min(duration);
        self.playback_finished = duration > 0 && self.playhead_ms == duration;
        if self.playback_finished {
            self.requested_pause = true;
            if let Some(player) = &self.player {
                let _ = player.send(PlayerCommand::Pause(true));
            }
        }
        // A burst of playhead updates is a scrub (ruler drag or repeated
        // clicks). Keyframe seeks stay responsive; one exact seek follows once
        // the target stops moving, so the final frame is always exact.
        let now = Instant::now();
        let duplicate = self.last_playhead_seek.is_some_and(|(at, target)| {
            target == self.playhead_ms && now.duration_since(at) < Duration::from_millis(60)
        });
        self.last_playhead_seek = Some((now, self.playhead_ms));
        if duplicate {
            // A press and its drag frame report the same target in one frame.
            // The first request already covers it.
            return;
        }
        let burst = self
            .playhead_seek_at
            .is_some_and(|last| now.duration_since(last) < Duration::from_millis(180));
        self.playhead_seek_at = Some(now);
        if let Err(error) = self.load_segment_for_project_time_mode(self.playhead_ms, burst) {
            self.playback_error = Some(error.to_string());
        }
        self.pending_exact_playhead =
            burst.then(|| (now + Duration::from_millis(200), self.playhead_ms));
    }

    /// After a scrub stops, send one exact seek to the final target.
    fn flush_pending_exact_playhead(&mut self, context: &egui::Context) {
        let Some((due, timeline_ms)) = self.pending_exact_playhead else {
            return;
        };
        let now = Instant::now();
        if now < due {
            context.request_repaint_after(due - now);
            return;
        }
        self.pending_exact_playhead = None;
        if timeline_ms != self.playhead_ms || self.trim_preview {
            return;
        }
        if let Err(error) = self.load_segment_for_project_time_mode(timeline_ms, false) {
            self.playback_error = Some(error.to_string());
        }
    }

    pub fn toggle_playback(&mut self) {
        self.audition_start_pending = false;
        let should_pause = !self.playback_paused();
        if self.player.is_none()
            && let Some(clip) = self.editor_clip().cloned()
            && let Err(error) = self.ensure_player(&clip)
        {
            self.set_error(error);
        }
        if self.playback_finished {
            self.set_playhead(0);
        }
        self.requested_pause = should_pause;
        self.playback_poll_until = Instant::now() + Duration::from_millis(250);
        if let Some(gap) = self.gap_playback.as_mut() {
            // The gap clock starts or stops. When external audio is loaded mpv
            // runs the black source in step; otherwise it stays paused and only
            // the clock moves.
            gap.set_playing(!should_pause, self.playhead_ms);
            let (start_ms, end_ms, audible) = (gap.start_ms, gap.end_ms, gap.audio);
            if should_pause {
                if audible && let Some(player) = &self.player {
                    let _ = player.send(PlayerCommand::Pause(true));
                }
            } else if audible {
                if let Some(player) = &self.player {
                    let _ = player.send(PlayerCommand::Pause(false));
                }
            } else {
                self.ensure_gap_audio(start_ms, end_ms, self.playhead_ms);
            }
            return;
        }
        if let Some(player) = &self.player
            && !self.playback_handoff
            && let Err(error) = player.send(PlayerCommand::Pause(self.requested_pause))
        {
            self.playback_error = Some(error.to_string());
            self.requested_pause = self.playback_snapshot.paused;
        }
    }

    pub fn preview_selected_section(&mut self) {
        let Some(index) = self.selected_segment else {
            return;
        };
        let Some(span) = self.project.as_ref().and_then(|project| {
            project
                .timeline_map()
                .spans
                .into_iter()
                .find(|span| span.segment_index == index)
        }) else {
            return;
        };
        self.set_playhead(span.timeline_start_ms);
        self.preview_range = Some((span.timeline_start_ms, span.timeline_end_ms));
        self.requested_pause = false;
        if let Some(player) = &self.player
            && !self.playback_handoff
        {
            let _ = player.send(PlayerCommand::Pause(false));
        }
    }

    pub fn step_frame(&mut self, frames: i8) {
        self.requested_pause = true;
        if let Some(project) = &self.project
            && let Some(index) = self.playback_segment
            && let Some(segment) = project.segments.get(index)
        {
            let map = project.timeline_map();
            let fps = if segment.source_fps > 0.0 {
                segment.source_fps
            } else {
                self.playback_snapshot
                    .media
                    .frame_rate
                    .unwrap_or(30.0)
                    .max(1.0)
            };
            let source_ms = (self.playback_source_position * 1_000.0).round() as u64;
            let frame_ms = (1_000.0 / fps).ceil() as u64;
            let adjacent = if frames < 0 && source_ms < segment.start_ms.saturating_add(frame_ms) {
                index
                    .checked_sub(1)
                    .and_then(|index| map.spans.get(index))
                    .map(|previous| {
                        let rate = project.segments[previous.segment_index].source_fps;
                        let rate = if rate > 0.0 { rate } else { fps };
                        let frame = (1_000.0 / rate / previous.speed).ceil() as u64;
                        previous
                            .timeline_end_ms
                            .saturating_sub(frame.max(1))
                            .max(previous.timeline_start_ms)
                    })
                    .or(Some(0))
            } else if frames > 0 && source_ms.saturating_add(frame_ms) >= segment.end_ms {
                Some(
                    map.spans
                        .get(index + 1)
                        .map_or(map.duration_ms, |next| next.timeline_start_ms),
                )
            } else {
                None
            };
            if let Some(position) = adjacent {
                if let Some(player) = &self.player {
                    let _ = player.send(PlayerCommand::Pause(true));
                }
                self.set_playhead(position);
                return;
            }
        }
        if let Some(player) = &self.player
            && let Err(error) = player.send(PlayerCommand::Step(frames))
        {
            self.playback_error = Some(error.to_string());
        }
    }

    pub fn playback_speed(&self) -> f64 {
        self.playback_rate
    }

    pub fn set_playback_speed(&mut self, speed: f64) {
        let segment_rate = self
            .playback_segment
            .and_then(|index| self.project.as_ref()?.segments.get(index))
            .map_or(1.0, |segment| segment.speed);
        self.playback_rate = speed;
        if let Some(player) = &self.player
            && let Err(error) = player.send(PlayerCommand::Speed(
                (speed * segment_rate).clamp(0.05, 16.0),
            ))
        {
            self.playback_error = Some(error.to_string());
        }
    }

    pub fn playback_volume(&self) -> f64 {
        self.listening_volume
    }

    pub fn set_playback_volume(&mut self, volume: f64) {
        self.listening_volume = volume.clamp(0.0, 1.0);
        self.listening_muted = false;
        self.apply_listening_volume();
    }

    pub fn playback_paused(&self) -> bool {
        if self.gap_playback.is_some() {
            // mpv is deliberately paused across a gap; the gap clock decides
            // whether the editor is playing.
            return self.requested_pause;
        }
        if self.player.is_none() || self.playback_finished {
            true
        } else if self.playback_handoff || self.playback_snapshot.loading {
            self.requested_pause
        } else {
            self.playback_snapshot.paused || self.playback_snapshot.eof
        }
    }

    pub fn playback_muted(&self) -> bool {
        self.listening_muted
    }

    pub fn toggle_listening_mute(&mut self) {
        self.listening_muted = !self.listening_muted;
        self.apply_listening_volume();
    }

    fn apply_listening_volume(&self) {
        let volume = if self.listening_muted {
            0.0
        } else {
            self.listening_volume
        };
        if let Some(player) = &self.player {
            let _ = player.send(PlayerCommand::Volume(volume * 100.0));
        }
    }

    pub fn open_recording_picker(&mut self) {
        self.picker_open = true;
    }

    pub fn close_recording_picker(&mut self) {
        self.picker_open = false;
    }

    /// Opens a file chooser for local videos and adds them to the edit.
    pub fn choose_files_for_edit(&mut self) {
        let Some(files) = rfd::FileDialog::new()
            .add_filter("Video", VIDEO_EXTENSIONS)
            .pick_files()
        else {
            return;
        };
        self.append_recording_paths(files, AppendPlacement::Append);
    }

    /// Opens a file chooser for local audio files and adds them at the playhead.
    pub fn choose_audio_files_for_edit(&mut self) {
        let Some(files) = rfd::FileDialog::new()
            .add_filter("Audio", AUDIO_EXTENSIONS)
            .pick_files()
        else {
            return;
        };
        let at_ms = self.playhead_ms;
        self.import_audio_paths(files, at_ms, None);
    }

    /// Manual "Associate microphone file…" / "Replace…" for the selected
    /// segment's recording. Applies to every segment of that source path.
    pub(crate) fn choose_companion_for_segment(&mut self, segment: usize) {
        let Some(source_path) = self
            .project
            .as_ref()
            .and_then(|project| project.segments.get(segment))
            .map(|segment| segment.path.clone())
        else {
            return;
        };
        let Some(picked) = rfd::FileDialog::new()
            .add_filter("Microphone audio", AUDIO_EXTENSIONS)
            .pick_file()
        else {
            return;
        };
        let ffprobe = self.media.ffprobe.clone();
        let ffprobe = (!ffprobe.as_os_str().is_empty()).then_some(ffprobe.as_path());
        let mut companion =
            match noisetoggle_clip_studio::companion_audio::probe_companion(&picked, ffprobe) {
                Ok(companion) => companion,
                Err(error) => {
                    self.set_error(format!("Could not read the microphone file: {error:#}"));
                    return;
                }
            };
        companion.origin = noisetoggle_clip_studio::companion_audio::CompanionOrigin::Manual;
        if let Some(ffprobe) = ffprobe
            && let Ok(offset) = noisetoggle_clip_studio::companion_audio::estimate_offset_ms(
                &source_path,
                &picked,
                ffprobe,
            )
        {
            companion.offset_ms = offset;
        }
        let result = match self.project.as_mut() {
            Some(project) => project.set_companion_for_source(&source_path, Some(companion)),
            None => return,
        };
        match result {
            Ok(()) => {
                self.refresh_live_audio();
                self.refresh_timeline_previews();
                self.save_editor_now();
                self.set_success("Microphone file associated");
            }
            Err(error) => self.set_error(error),
        }
    }

    /// Manual "Remove microphone file" for the selected segment's recording.
    pub(crate) fn clear_companion_for_segment(&mut self, segment: usize) {
        let Some(source_path) = self
            .project
            .as_ref()
            .and_then(|project| project.segments.get(segment))
            .map(|segment| segment.path.clone())
        else {
            return;
        };
        let result = match self.project.as_mut() {
            Some(project) => project.set_companion_for_source(&source_path, None),
            None => return,
        };
        match result {
            Ok(()) => {
                self.refresh_live_audio();
                self.refresh_timeline_previews();
                self.save_editor_now();
                self.set_success("Microphone file removed");
            }
            Err(error) => self.set_error(error),
        }
    }

    /// Timeline position and optional lane for an Explorer audio drop.
    ///
    /// Over the timeline the clip lands at the pointer (snapping when enabled);
    /// anywhere else it lands at the playhead.
    fn audio_drop_position(
        &self,
        pointer: Option<egui::Pos2>,
        context: &egui::Context,
    ) -> (u64, Option<u32>) {
        let Some((rect, duration_ms)) = crate::ui::timeline_drop_target(context) else {
            return (self.playhead_ms, None);
        };
        let Some(position) = pointer else {
            return (self.playhead_ms, None);
        };
        if duration_ms == 0 || !rect.contains(position) {
            return (self.playhead_ms, None);
        }
        let fraction = ((position.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0);
        let mut timeline_ms = (duration_ms as f64 * fraction as f64).round() as u64;
        if self.timeline_snap && !context.input(|input| input.modifiers.shift) {
            let threshold = ((duration_ms as f32 / rect.width().max(1.0)) * 8.0).max(1.0) as u64;
            let mut candidates = vec![0_u64, duration_ms, self.playhead_ms];
            if let Some(project) = &self.project {
                for span in project.timeline_map().spans {
                    candidates.push(span.timeline_start_ms);
                    candidates.push(span.timeline_end_ms);
                }
                for clip in &project.audio_clips {
                    candidates.push(clip.timeline_start_ms);
                    candidates.push(clip.timeline_end_ms());
                }
            }
            if let Some(best) = candidates
                .into_iter()
                .filter(|candidate| candidate.abs_diff(timeline_ms) <= threshold)
                .min_by_key(|candidate| candidate.abs_diff(timeline_ms))
            {
                timeline_ms = best;
            }
        }
        let lane = crate::ui::timeline_audio_clips::lane_under_pointer(context, position.y);
        (timeline_ms, lane)
    }

    /// Probes and adds independent audio clips at `at_ms`.
    ///
    /// `lane` is honoured only when that lane is free at the position; otherwise
    /// the project's first-free-lane rule (or a new lane) applies so a drop can
    /// never overlap an existing clip.
    pub(crate) fn import_audio_paths(
        &mut self,
        paths: Vec<PathBuf>,
        at_ms: u64,
        lane: Option<u32>,
    ) {
        if self.project.is_none() {
            self.set_error("Open a recording in the editor before adding audio.");
            return;
        }
        let ffprobe = self.media.ffprobe.clone();
        let mut added = 0_usize;
        let mut errors = Vec::new();
        for path in paths {
            if !path.is_file() {
                continue;
            }
            match crate::ui::timeline_audio_clips::probe_audio_file(&ffprobe, &path) {
                Ok(probe) => {
                    let mut result = Err(anyhow!("The edit is not open."));
                    if let Some(project) = self.project.as_mut() {
                        result = project.add_audio_clip(
                            path.clone(),
                            Some(probe.first_stream_index),
                            probe.duration_ms,
                            at_ms,
                            lane,
                        );
                        // A hint lane that is not free falls back to the
                        // first-free-or-new rule instead of failing the drop.
                        if result.is_err() {
                            result = project.add_audio_clip(
                                path.clone(),
                                Some(probe.first_stream_index),
                                probe.duration_ms,
                                at_ms,
                                None,
                            );
                        }
                    }
                    match result {
                        Ok(_) => added += 1,
                        Err(error) => {
                            errors.push(format!("{}: {error}", path.display()));
                        }
                    }
                }
                Err(error) => errors.push(error.to_string()),
            }
        }
        if added > 0 {
            self.set_status(format!(
                "Added {added} audio clip{} at {}.",
                if added == 1 { "" } else { "s" },
                format_duration(at_ms)
            ));
            self.refresh_live_audio();
            self.save_editor_now();
        }
        if !errors.is_empty() {
            self.set_error(errors.join(" · "));
        }
    }

    /// Waveform peaks for an independent audio clip, keyed by path and stream.
    ///
    /// Mirrors the embedded lanes: the first request starts a cache job and the
    /// waveform appears once the worker publishes it.
    pub(crate) fn audio_clip_waveform(
        &mut self,
        path: &Path,
        stream: Option<u32>,
    ) -> Option<Arc<Vec<Peak>>> {
        let stream = stream.unwrap_or(0);
        let source = SourceStamp::read(path).ok()?;
        let key = TimelineWaveformKey {
            source: source.clone(),
            track_id: stream,
        };
        if !self.timeline_waveforms.contains_key(&key) {
            let receiver = self
                .cache
                .request_waveform(source, stream)
                .into_cancellable_receiver();
            self.timeline_waveforms
                .insert(key.clone(), TimelineWaveformEntry::Pending(receiver));
            return None;
        }
        match self.timeline_waveforms.get(&key) {
            Some(TimelineWaveformEntry::Ready(peaks)) => Some(Arc::clone(peaks)),
            Some(TimelineWaveformEntry::Pending(_) | TimelineWaveformEntry::Failed { .. })
            | None => None,
        }
    }

    /// Queues one or more recordings for probing and insertion.
    ///
    /// The first item uses `placement`; later items follow it in order so a
    /// multi-file drop lands as one contiguous block.
    pub(crate) fn append_recording_paths(
        &mut self,
        paths: Vec<PathBuf>,
        placement: AppendPlacement,
    ) {
        let paths = paths
            .into_iter()
            .filter(|path| path.is_file())
            .collect::<Vec<_>>();
        if paths.is_empty() {
            self.set_status("No video files were found in that selection.");
            return;
        }
        if self.append_batch_total == 0 {
            self.append_note = Some(match placement {
                AppendPlacement::InsertAt(_) => "at the drop position",
                AppendPlacement::Append | AppendPlacement::AfterPrevious => {
                    "at the end of the edit"
                }
            });
            self.append_cursor = None;
        }
        self.append_batch_total = self.append_batch_total.saturating_add(paths.len());
        for (index, path) in paths.into_iter().enumerate() {
            self.append_queue.push_back(AppendRequest {
                path,
                placement: if index == 0 {
                    placement
                } else {
                    AppendPlacement::AfterPrevious
                },
            });
        }
        self.start_next_append();
    }

    fn start_next_append(&mut self) {
        if self.append_result.is_some() {
            return;
        }
        let Some(request) = self.append_queue.pop_front() else {
            return;
        };
        let path = request.path;
        let ffprobe = self.media.ffprobe.clone();
        let (sender, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        if self.append_batch_total > 1 {
            self.set_status(format!(
                "Reading recording {} of {}…",
                self.append_batch_done.saturating_add(1),
                self.append_batch_total
            ));
        } else {
            self.set_status("Reading recording…");
        }
        let worker = std::thread::spawn(move || {
            let result =
                noisetoggle_clip_studio::library::probe_cancellable(
                    &ffprobe,
                    &path,
                    &worker_cancel,
                )
                .map_err(|error| format!("Could not read the recording: {error:#}"))
                .map(|media| {
                    let mut segment = Segment::full(path, media.duration_ms);
                    segment.source_fps = media.fps;
                    segment.audio_tracks =
                        noisetoggle_clip_studio::library::initial_audio_track_settings_from_sources(
                            &media.audio_tracks,
                        );
                    // A dropped/picked file may have its recorder microphone file
                    // beside it. Ambiguous matches add nothing; the Audio inspector
                    // then offers a manual association.
                    if let noisetoggle_clip_studio::companion_audio::CompanionMatch::Found(
                        mut companion,
                    ) = noisetoggle_clip_studio::companion_audio::find_companion_audio(
                        &segment.path,
                        media.duration_ms,
                        Some(ffprobe.as_path()),
                    ) {
                        if let Ok(offset) =
                            noisetoggle_clip_studio::companion_audio::estimate_offset_ms(
                                &segment.path,
                                &companion.path,
                                ffprobe.as_path(),
                            )
                        {
                            companion.offset_ms = offset;
                        }
                        noisetoggle_clip_studio::project::upsert_companion(&mut segment, companion);
                    }
                    AppendedSource {
                        segment,
                        display_size: (media.display_width, media.display_height),
                    }
                });
            let _ = sender.send(result);
        });
        self.append_result = Some(PendingAppend {
            receiver,
            cancel,
            worker,
            placement: request.placement,
        });
    }

    fn cancel_append(&mut self) {
        if let Some(pending) = self.append_result.take() {
            pending.cancel.store(true, Ordering::Relaxed);
            let _ = pending.worker.join();
        }
        self.append_queue.clear();
        self.append_cursor = None;
        self.append_batch_total = 0;
        self.append_batch_done = 0;
        self.append_note = None;
        self.append_skipped = None;
    }

    fn poll_append_recording(&mut self) {
        let Some(pending) = &self.append_result else {
            return;
        };
        let segment = match pending.receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("The recording reader stopped unexpectedly.".into())
            }
        };
        let placement = pending.placement;
        self.append_result = None;
        let AppendedSource {
            segment,
            display_size,
        } = match segment {
            Ok(source) => source,
            Err(error) => {
                self.set_error(error);
                self.append_batch_done = self.append_batch_done.saturating_add(1);
                self.finish_append_batch(None);
                self.start_next_append();
                return;
            }
        };
        let path = segment.path.clone();
        let display_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("recording")
            .to_owned();
        let mut applied = None;
        if let Some(project) = self.project.as_mut() {
            let result = match placement {
                AppendPlacement::Append => project.append_existing_segment(segment),
                AppendPlacement::InsertAt(timeline_ms) => {
                    project.insert_segment_at_timeline(timeline_ms, segment)
                }
                AppendPlacement::AfterPrevious => {
                    let index = self
                        .append_cursor
                        .map(|index| index.saturating_add(1))
                        .unwrap_or(project.segments.len())
                        .min(project.segments.len());
                    project.insert_segment(index, segment)
                }
            };
            match result {
                Ok(index) => {
                    self.append_cursor = Some(index);
                    self.preview_source_sizes.insert(path, display_size);
                    applied = Some(index);
                }
                Err(error) => self.set_error(error),
            }
        }
        self.append_batch_done = self.append_batch_done.saturating_add(1);
        if let Some(index) = applied {
            self.save_editor_now();
            if self.append_queue.is_empty() {
                self.select_timeline_segment(index, false);
            }
        }
        self.finish_append_batch(applied.map(|_| display_name));
        self.start_next_append();
    }

    fn finish_append_batch(&mut self, last_name: Option<String>) {
        if !self.append_queue.is_empty() || self.append_result.is_some() {
            return;
        }
        let done = self.append_batch_done;
        let total = self.append_batch_total;
        let note = self.append_note.unwrap_or("to the edit");
        self.append_batch_total = 0;
        self.append_batch_done = 0;
        self.append_cursor = None;
        self.append_note = None;
        let skipped = self
            .append_skipped
            .take()
            .map(|names| format!(" · skipped {names}: not a video file"))
            .unwrap_or_default();
        if total > 1 {
            self.set_status(format!(
                "Added {done} of {total} recordings {note}{skipped}"
            ));
        } else if let Some(name) = last_name {
            self.set_status(format!("Added {name} {note}{skipped}"));
        } else if !skipped.is_empty() {
            self.set_status(format!("Nothing was added{skipped}"));
        }
    }

    fn poll_player(&mut self) {
        let mut next_position = None;
        let mut events = 0u64;
        while let Some(event) = self.player.as_ref().and_then(Player::poll) {
            events += 1;
            match event {
                PlaybackEvent::Position(position) => {
                    if self.playback_finished || self.trim_preview || self.gap_playback.is_some() {
                        continue;
                    }
                    self.playback_source_position = position;
                    if let Some((started, target)) = self.trace_seek_target
                        && (position - target).abs() <= 0.35
                    {
                        let settle = started.elapsed().as_secs_f64() * 1_000.0;
                        self.trace_spans.settle_ms = self.trace_spans.settle_ms.max(settle);
                        self.trace_spans.settles += 1;
                        self.trace_seek_target = None;
                    }
                    let Some(project) = &self.project else {
                        continue;
                    };
                    let map = project.timeline_map();
                    let Some(span) = self.playback_segment.and_then(|index| {
                        map.spans.iter().find(|span| span.segment_index == index)
                    }) else {
                        continue;
                    };
                    let source_ms = (position.max(0.0) * 1_000.0).round() as u64;
                    let local_ms = source_ms.saturating_sub(span.source_start_ms);
                    let timeline_ms = span
                        .timeline_start_ms
                        .saturating_add((local_ms as f64 / span.speed.max(0.001)).round() as u64);
                    self.playhead_ms = timeline_ms.min(project.duration_ms());
                    if let Some((_start, end)) = self.preview_range
                        && timeline_ms >= end
                    {
                        self.requested_pause = true;
                        if let Some(player) = &self.player {
                            let _ = player.send(PlayerCommand::Pause(true));
                        }
                        self.playhead_ms = end;
                        self.preview_range = None;
                        continue;
                    }
                    if timeline_ms >= span.timeline_end_ms {
                        match segment_transition(&map, span.segment_index, position) {
                            SegmentTransition::EnterGap { start_ms, end_ms } => {
                                self.begin_gap_playback(start_ms, end_ms);
                                break;
                            }
                            SegmentTransition::NextSegment(start_ms) => {
                                next_position = Some(start_ms);
                                break;
                            }
                            SegmentTransition::Finish => {
                                self.playback_finished = true;
                                self.requested_pause = true;
                                if let Some(player) = &self.player {
                                    let _ = player.send(PlayerCommand::Pause(true));
                                }
                            }
                            SegmentTransition::Stay => {}
                        }
                    }
                }
                PlaybackEvent::EndOfFile => {
                    if self.gap_playback.is_some() {
                        continue;
                    }
                    let step = self.project.as_ref().and_then(|project| {
                        let map = project.timeline_map();
                        let current = self.playback_segment?;
                        let span = map
                            .spans
                            .iter()
                            .find(|span| span.segment_index == current)?;
                        let next = map
                            .spans
                            .iter()
                            .find(|span| span.segment_index == current + 1)?;
                        Some((span.timeline_end_ms, next.timeline_start_ms))
                    });
                    match step {
                        Some((end_ms, start_ms)) if start_ms > end_ms => {
                            self.begin_gap_playback(end_ms, start_ms);
                            break;
                        }
                        Some((_, start_ms)) => {
                            next_position = Some(start_ms);
                            break;
                        }
                        None => {
                            self.playback_finished = true;
                            self.requested_pause = true;
                            self.playhead_ms =
                                self.project.as_ref().map_or(0, Project::duration_ms);
                        }
                    }
                }
                PlaybackEvent::Error(error) => self.playback_error = Some(error),
                PlaybackEvent::Loaded(_) | PlaybackEvent::Tracks(_) => self.live_audio_dirty = true,
                PlaybackEvent::Exited(Some(code)) if code != 0 => {
                    self.playback_error =
                        Some(format!("The video preview process exited with code {code}"));
                }
                _ => {}
            }
        }
        if let Some(player) = &self.player {
            let was_loading = self.playback_snapshot.loading;
            let had_position = self.playback_snapshot.position.is_some();
            let snapshot = player.snapshot();
            if was_loading && !snapshot.loading {
                load_trace!("player-loaded", "buffered={:?}", snapshot.buffered_seconds);
            }
            if !had_position && snapshot.position.is_some() && !snapshot.loading {
                load_trace!("first-frame", "position={:?}", snapshot.position);
            }
            self.playback_snapshot = snapshot;
        }
        if let Some(timeline_ms) = next_position {
            self.playhead_ms = timeline_ms;
            if let Err(error) = self.load_segment_for_project_time(timeline_ms) {
                self.playback_error = Some(error.to_string());
            }
        }
        self.trace_spans.events = self.trace_spans.events.saturating_add(events);
    }

    /// Cancels queued and running preview analysis because the user started
    /// seeking: on a slow volume an ffmpeg read in progress is exactly what
    /// makes a seek take seconds. Requests are re-issued once the seeks stop.
    fn preempt_preview_analysis(&mut self) {
        load_trace!("preempt", "seeking cancels preview analysis");
        self.cache.cancel_current_work();
        let retry_at = Instant::now() + Duration::from_millis(400);
        for preview in &mut self.timeline_previews {
            if let Some(receiver) = preview.thumbnail_rx.take() {
                receiver.cancel();
            }
            preview.thumbnail_retry_at = Some(retry_at);
        }
        self.timeline_waveforms
            .retain(|_, entry| !matches!(entry, TimelineWaveformEntry::Pending(_)));
        // Sibling streams still being filled for an applied waveform are
        // analysis too; a seek should stop them like any other decode.
        self.waveform_drains.clear();
        // Stems have no `thumbnail_retry_at` slot; clear any failure backoff so
        // the poll loop re-requests them as soon as analysis is allowed again.
        self.stem_waveform_retry_at = None;
        for slot in self.thumbnails.values_mut() {
            if let Some(receiver) = slot.receiver.take() {
                receiver.cancel();
            }
        }
    }

    /// True when preview analysis (timeline thumbnails, waveforms, library
    /// thumbnails) may start without competing with the preview player. The
    /// player's first decode and any seek burst get the disk to themselves.
    fn analysis_allowed(&self) -> bool {
        let now = Instant::now();
        if self.cache_hold_until.is_some_and(|until| now < until) {
            return false;
        }
        if self
            .last_seek_at
            .is_some_and(|at| now.duration_since(at) < Duration::from_millis(500))
        {
            return false;
        }
        if self.player_start.is_some() || self.playback_snapshot.loading {
            return false;
        }
        if self.player.is_some() {
            return self.playback_snapshot.diagnostics.active_decoder.is_some();
        }
        true
    }

    /// Keeps thumbnail and waveform extraction out of the way while mpv is
    /// opening a recording, seeking or the user is dragging. Analysis reads
    /// the same file from the same disk, so on a slow volume an ffmpeg job
    /// started at the wrong moment turns a seek into a multi-second stall.
    fn update_analysis_gate(&mut self, context: &egui::Context) {
        let pointer = context.input(|input| input.pointer.primary_down());
        let now = Instant::now();
        let boot = *self.analysis_boot_at.get_or_insert(now);
        if now.duration_since(boot) < Duration::from_millis(1200) {
            // Even before --latest has opened a recording, eframe startup is
            // the worst time to start reading the library's recordings.
            self.cache_hold_until = Some(now + Duration::from_millis(200));
        }
        // Keep analysis out of the way for the whole first decode, however
        // long it takes on this machine, not just a fixed head start.
        if self.player_start.is_some() || self.playback_snapshot.loading {
            self.cache_hold_until = Some(now + Duration::from_millis(400));
        }
        let holding = self.cache_hold_until.is_some_and(|until| now < until);
        if !holding {
            self.cache_hold_until = None;
        }
        let player_loading = self.player_start.is_some() || self.playback_snapshot.loading;
        let seek_busy = self.player.as_ref().is_some_and(Player::seek_busy);
        let seeking_recently = self
            .last_seek_at
            .is_some_and(|at| now.duration_since(at) < Duration::from_millis(450));
        let interactive = pointer || seek_busy || seeking_recently || player_loading || holding;
        if interactive != self.cache_interactive {
            load_trace!(
                "gate",
                "interactive={interactive} pointer={pointer} seek_busy={seek_busy} seeking={seeking_recently} loading={player_loading} holding={holding}"
            );
            self.cache.set_interactive(interactive);
            self.cache_interactive = interactive;
        }
    }

    pub fn poll(&mut self, context: &egui::Context) {
        if self.continue_jobs_then_exit {
            self.poll_background_jobs(context);
            return;
        }
        self.update_analysis_gate(context);
        self.poll_launch_requests();
        if let Some(deadline) = self.draft_save_at {
            if let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                context.request_repaint_after(remaining);
            } else if !context.input(|input| input.pointer.primary_down())
                && let Err(error) = self.flush_pending_draft()
            {
                let retry_after = Duration::from_secs(1);
                self.draft_save_at = Some(Instant::now() + retry_after);
                context.request_repaint_after(retry_after);
                self.set_error(error);
            }
        }
        self.poll_scan();
        self.poll_library_page();
        self.poll_hardware();
        self.poll_media(context);
        self.poll_updates(context);
        self.poll_export();
        self.poll_uploads();
        // Live upload progress only needs redraws while transfers are active.
        if self.upload_jobs.iter().any(UploadJob::is_active) {
            context.request_repaint_after(Duration::from_millis(200));
        }
        self.poll_player_start();
        self.flush_pending_exact_playhead(context);
        let player_started = Instant::now();
        self.poll_player();
        self.trace_spans.player_ms = self
            .trace_spans
            .player_ms
            .max(player_started.elapsed().as_secs_f64() * 1_000.0);
        self.advance_gap_playback(context);
        self.update_live_effects();
        self.poll_blur_preview(context);
        self.update_live_audio();
        self.poll_append_recording();
        self.poll_image_decodes(context);
        let artifacts_started = Instant::now();
        self.poll_timeline_artifacts(context);
        self.trace_spans.artifact_ms = self
            .trace_spans
            .artifact_ms
            .max(artifacts_started.elapsed().as_secs_f64() * 1_000.0);
        if let Some(text) = self.pending_clipboard.take() {
            context.copy_text(text);
        }
        if !context.input(|input| input.pointer.primary_down()) {
            let thumbs_started = Instant::now();
            self.poll_thumbnails(context);
            self.trace_spans.thumb_ms = self
                .trace_spans
                .thumb_ms
                .max(thumbs_started.elapsed().as_secs_f64() * 1_000.0);
        }
        if self.scanning
            || self.library_page_rx.is_some()
            || self.append_result.is_some()
            || !self.export_tasks.is_empty()
            || self.hardware_rx.is_some()
            || self.connection_rx.is_some()
            || self.timeline_previews.iter().any(|preview| {
                preview.thumbnail_rx.is_some() || preview.thumbnail_retry_at.is_some()
            })
            || self
                .timeline_waveforms
                .values()
                .any(|entry| matches!(entry, TimelineWaveformEntry::Pending(_)))
            || self.thumbnails.values().any(|slot| slot.receiver.is_some())
        {
            context.request_repaint_after(Duration::from_millis(120));
        }
        if self.closing_after_cancel
            && (self.export_tasks.is_empty() && !self.upload_jobs.iter().any(UploadJob::is_active)
                || self
                    .cancel_deadline
                    .is_some_and(|deadline| Instant::now() >= deadline))
        {
            self.closing_after_cancel = false;
            context.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn trace_frame(&mut self, cpu_ms: Option<f64>, gap_ms: f64, update_wall_ms: f64) {
        if let Some(mut trace) = self.playback_trace.take() {
            trace.record_frame(cpu_ms, gap_ms, update_wall_ms, &self.trace_spans);
            trace.tick(self);
            self.playback_trace = Some(trace);
        }
        self.trace_spans.clear();
    }

    fn poll_background_jobs(&mut self, context: &egui::Context) {
        self.poll_export();
        self.poll_uploads();
        if let Some(text) = self.pending_clipboard.take() {
            context.copy_text(text);
        }
        if !self.has_pending_jobs() {
            self.continue_jobs_then_exit = false;
            context.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

impl eframe::App for Studio {
    fn update(&mut self, context: &egui::Context, frame: &mut eframe::Frame) {
        if self.qa.is_some() {
            self.run_qa_script(context);
        }
        if !self.window_placement_applied {
            self.window_placement_applied = true;
            crate::window_chrome::apply_placement(&self.preferences.window);
        }
        let frame_started = Instant::now();
        let gap_ms = self
            .trace_last_update
            .replace(frame_started)
            .map_or(0.0, |previous| {
                (frame_started - previous).as_secs_f64() * 1_000.0
            });
        if !self.continue_jobs_then_exit {
            let (dropped_paths, egui_pointer) = context.input(|input| {
                (
                    input
                        .raw
                        .dropped_files
                        .iter()
                        .filter_map(|file| file.path.clone())
                        .collect::<Vec<_>>(),
                    input.pointer.latest_pos(),
                )
            });
            if !dropped_paths.is_empty() {
                // A shell (OLE) drop does not move egui's pointer, so prefer the
                // real cursor position; fall back to egui's sample.
                let drop_pointer = drop_cursor_position(context).or(egui_pointer);
                self.import_dropped_paths(dropped_paths, drop_pointer, context);
            }
            let text_focused = context
                .memory(|memory| memory.focused())
                .is_some_and(|id| egui::TextEdit::load_state(context, id).is_some());
            let focus_owns_key = context.memory(|memory| memory.focused()).is_some();
            if self.tab == Tab::Editor
                && !text_focused
                && !ui::dialog_visible(self)
                && !egui::Popup::is_any_open(context)
            {
                use egui::Key;
                let shortcut = context.input_mut(|input| {
                    // The modifier can be released in the same input batch as
                    // the key. Use the modifiers attached to the key event.
                    let shortcut = input.events.iter().find_map(|event| {
                        let egui::Event::Key {
                            key,
                            modifiers,
                            pressed: true,
                            ..
                        } = *event
                        else {
                            return None;
                        };
                        let recognized = if modifiers.command && !modifiers.alt {
                            key == Key::Z || (key == Key::Y && !modifiers.shift)
                        } else if key == Key::Delete && modifiers.shift && !modifiers.alt {
                            // Shift+Delete is Ripple Delete.
                            true
                        } else {
                            modifiers == egui::Modifiers::NONE
                                && matches!(
                                    key,
                                    Key::Delete
                                        | Key::S
                                        | Key::Space
                                        | Key::ArrowLeft
                                        | Key::ArrowRight
                                        | Key::Comma
                                        | Key::Period
                                        | Key::M
                                        | Key::F
                                        | Key::Escape
                                )
                        };
                        if focus_owns_key
                            && matches!(key, Key::Space | Key::ArrowLeft | Key::ArrowRight)
                        {
                            return None;
                        }
                        recognized.then_some((key, modifiers))
                    });
                    if let Some((key, modifiers)) = shortcut
                        && key != Key::Escape
                    {
                        input.consume_key(modifiers, key);
                    }
                    shortcut
                });
                match shortcut {
                    Some((Key::Z, modifiers)) => {
                        if !ui::editor_crop_history_shortcut(self, context, modifiers.shift) {
                            self.change_history(modifiers.shift);
                        }
                    }
                    Some((Key::Y, _)) => {
                        if !ui::editor_crop_history_shortcut(self, context, true) {
                            self.change_history(true);
                        }
                    }
                    Some((Key::Delete, modifiers)) => {
                        if modifiers.shift {
                            self.ripple_delete_selected_segment();
                        } else {
                            ui::delete_editor_selection(self, context);
                        }
                    }
                    Some((Key::S, _)) => self.split_at_playhead(),
                    Some((Key::Space, _)) => self.toggle_playback(),
                    Some((Key::ArrowLeft, _)) => {
                        self.set_playhead(self.playhead_ms.saturating_sub(1_000));
                    }
                    Some((Key::ArrowRight, _)) => {
                        self.set_playhead(self.playhead_ms.saturating_add(1_000));
                    }
                    Some((Key::Comma, _)) => self.step_frame(-1),
                    Some((Key::Period, _)) => self.step_frame(1),
                    Some((Key::M, _)) => self.toggle_listening_mute(),
                    Some((Key::F, _)) => {
                        self.preview_fullscreen = !self.preview_fullscreen;
                        context.send_viewport_cmd(egui::ViewportCommand::Fullscreen(
                            self.preview_fullscreen,
                        ));
                    }
                    Some((Key::Escape, _)) if self.preview_fullscreen => {
                        self.preview_fullscreen = false;
                        context.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                    }
                    _ => {}
                }
            }
            if context.input(|input| input.viewport().close_requested())
                && !self.confirm_exit
                && !self.closing_after_cancel
            {
                if let Err(error) = self.flush_pending_draft() {
                    context.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    self.set_error(error);
                } else if self.has_pending_jobs() {
                    context.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    self.confirm_exit = true;
                }
            }
        }
        let poll_started = Instant::now();
        self.poll(context);
        self.trace_spans.poll_ms = self
            .trace_spans
            .poll_ms
            .max(poll_started.elapsed().as_secs_f64() * 1_000.0);
        if !self.continue_jobs_then_exit {
            if let Some(project) = &mut self.project
                && context.input(|input| input.pointer.primary_down())
            {
                project.set_history_gesture(true);
            }
            let ui_started = Instant::now();
            ui::show(self, context);
            self.trace_spans.ui_ms = self
                .trace_spans
                .ui_ms
                .max(ui_started.elapsed().as_secs_f64() * 1_000.0);
            if let Some(project) = &mut self.project
                && !context.input(|input| input.pointer.primary_down())
            {
                project.set_history_gesture(false);
            }
            let interval = if self.player_start.is_some()
                || Instant::now() < self.playback_poll_until
                || self.blur_preview_active()
                || (self.player.is_some() && (self.live_effects_dirty || self.live_audio_dirty))
            {
                16
            } else if self.player.is_some() && !self.playback_snapshot.paused {
                33
            } else {
                120
            };
            context.request_repaint_after(Duration::from_millis(interval));
        } else {
            context.request_repaint_after(Duration::from_millis(120));
        }
        let update_wall_ms = frame_started.elapsed().as_secs_f64() * 1_000.0;
        self.trace_frame(
            frame
                .info()
                .cpu_usage
                .map(|seconds| f64::from(seconds) * 1_000.0),
            gap_ms,
            update_wall_ms,
        );
        let _ = frame;
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.catalog_monitor_cancel.store(true, Ordering::Relaxed);
        if let Some(placement) = crate::window_chrome::current_placement() {
            self.preferences.window = placement;
        }
        // Every edit schedules a draft save, so flushing the pending one keeps
        // all edits without re-creating a saved edit the user just removed.
        let saved = self.flush_pending_draft().is_ok();
        let _ = self.save_preferences();
        self.stop_playback();
        self.cancel_append();
        if let Some(mut notifier) = self.notifier.take() {
            let _ = notifier.remove();
        }
        if let Some(host) = &mut self.preview_host {
            host.hide();
        }
        if saved {
            self.install_update_on_exit();
        }
    }
}

fn library_upload_label(status: noisetoggle_clip_studio::library::UploadStatus) -> &'static str {
    match status {
        noisetoggle_clip_studio::library::UploadStatus::NotUploaded => "Not uploaded",
        noisetoggle_clip_studio::library::UploadStatus::Pending => "Pending",
        noisetoggle_clip_studio::library::UploadStatus::Uploading => "Uploading",
        noisetoggle_clip_studio::library::UploadStatus::Processing => "Processing",
        noisetoggle_clip_studio::library::UploadStatus::Completed => "Shared",
        noisetoggle_clip_studio::library::UploadStatus::Failed => "Failed",
        noisetoggle_clip_studio::library::UploadStatus::Paused => "Paused",
        noisetoggle_clip_studio::library::UploadStatus::Canceled => "Canceled",
    }
}

fn isolated_credential_profile(root: &Path) -> String {
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut hasher = Xxh3::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    format!("data-dir-{:032x}", hasher.digest128())
}

fn matched_server_game(source_game: &str, server_games: &[(u64, String)]) -> Option<i64> {
    let source_game = source_game.trim();
    if source_game.is_empty() {
        return None;
    }
    server_games
        .iter()
        .find(|(_, name)| name.trim().eq_ignore_ascii_case(source_game))
        .and_then(|(id, _)| i64::try_from(*id).ok())
}

fn default_server_game(
    source_game: &str,
    server_games: &[(u64, String)],
) -> (Option<i64>, Option<String>) {
    (matched_server_game(source_game, server_games), None)
}

fn sanitize_retry_request(
    mut request: UploadRequest,
    server_games: &[(u64, String)],
) -> UploadRequest {
    if request.game_id.is_none() {
        request.game_id =
            matched_server_game(request.game.as_deref().unwrap_or_default(), server_games);
    }
    request.game = None;
    request
}

fn original_upload_source_id<'a>(
    tab: Tab,
    editor_clip: Option<&'a str>,
    selected_clip: Option<&'a str>,
) -> Option<&'a str> {
    match tab {
        Tab::Editor => editor_clip,
        Tab::Library => selected_clip,
        Tab::Uploads | Tab::Settings => selected_clip.or(editor_clip),
    }
}

/// Filesystem-safe file stem for a managed temporary export.
fn export_stem(title: &str) -> String {
    let mut stem = title
        .chars()
        .map(|character| {
            if character.is_alphanumeric() || matches!(character, ' ' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .take(80)
        .collect::<String>();
    stem = stem.trim().trim_matches('_').trim().to_owned();
    if stem.is_empty() {
        "clip".to_owned()
    } else {
        stem
    }
}

/// True when the batch of catalog events contains an update for the recording
/// that is currently open in the editor. The comparison is by recording id, so
/// a probe result for any other recording is ignored; a `None` active project
/// matches nothing.
fn recording_update_targets_open_project(active: Option<&str>, events: &[CatalogEvent]) -> bool {
    active.is_some_and(|active| {
        events
            .iter()
            .any(|event| matches!(event, CatalogEvent::RecordingUpdated { id, .. } if id == active))
    })
}

/// True for the labels `library::audio_track_label` invents when a stream had
/// no tag: `Audio 1`, `Audio 2`, ...
fn is_generic_audio_track_label(name: &str) -> bool {
    let Some(ordinal) = name.trim().strip_prefix("Audio ") else {
        return false;
    };
    !ordinal.is_empty() && ordinal.chars().all(|character| character.is_ascii_digit())
}

/// A stored track label that carries no identity of its own: empty, the
/// `Audio N` fallback, or a generic container handler name such as
/// `SoundHandler` that older builds saved for every stream.
fn is_placeholder_audio_track_label(name: &str) -> bool {
    let name = name.trim();
    name.is_empty()
        || is_generic_audio_track_label(name)
        || noisetoggle_clip_studio::library::is_generic_audio_handler_name(name)
}

/// Replaces placeholder labels (`Audio N`, `SoundHandler`, ...) on a
/// recording's own segments with the names its file actually reports, or with
/// distinct `Audio N` fallbacks when the file has no meaningful names. Only the
/// primary recording's segments are touched (appended sources are always
/// probed when they are added), and a label the user chose is never
/// overwritten. Correct names also let the combined "All Audio" stream be
/// recognised again, so Individual mode stops mixing it with the stems.
///
/// Returns `true` when at least one label changed, so the caller can persist
/// the healed draft even if the user makes no other edit.
fn adopt_source_audio_names(
    project: &mut Project,
    path: &Path,
    sources: &[AudioTrackSettings],
) -> bool {
    let mut changed = false;
    for segment in &mut project.segments {
        if segment.path != path {
            continue;
        }
        for track in &mut segment.audio_tracks {
            let Some(source) = sources
                .iter()
                .find(|source| source.track_id == track.track_id)
            else {
                continue;
            };
            let source_name = source.name.trim();
            if source_name.is_empty()
                || noisetoggle_clip_studio::library::is_generic_audio_handler_name(source_name)
                || track.name.trim() == source_name
            {
                continue;
            }
            // A real file name always replaces a placeholder. An `Audio N`
            // fallback replaces only a generic handler name (or an empty
            // label), so every stream stays distinguishable.
            let replace = if is_generic_audio_track_label(source_name) {
                track.name.trim().is_empty()
                    || noisetoggle_clip_studio::library::is_generic_audio_handler_name(&track.name)
            } else {
                is_placeholder_audio_track_label(&track.name)
            };
            if replace {
                track.name.clone_from(&source.name);
                changed = true;
            }
        }
    }
    changed
}

fn clip_from_recording(recording: Recording) -> Clip {
    let audio_metadata_stale =
        noisetoggle_clip_studio::library::audio_tracks_need_reprobe(&recording.audio_tracks);
    let audio_codecs = recording
        .audio_tracks
        .iter()
        .map(|track| track.codec.clone())
        .filter(|codec| !codec.is_empty())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    Clip {
        id: recording.recording_id().to_owned(),
        path: recording.path,
        title: recording.title,
        game: recording.game.unwrap_or_else(|| "Unsorted".to_owned()),
        recorded_at: format_epoch_ms(recording.recorded_at_ms),
        duration_ms: recording.duration_ms,
        width: recording.width,
        height: recording.height,
        fps: recording.fps,
        video_codec: recording.video_codec,
        audio_codecs,
        audio_tracks: recording.audio_tracks.len(),
        initial_audio_tracks:
            noisetoggle_clip_studio::library::initial_audio_track_settings_from_sources(
                &recording.audio_tracks,
            ),
        audio_metadata_stale,
        size_bytes: recording.file_size,
        modified_ns: recording.modified_ns,
        bitrate: recording.bitrate,
        hdr: recording.hdr,
        source: match recording.source {
            RecordingSource::Nvidia => "NVIDIA",
            RecordingSource::Amd => "AMD",
            RecordingSource::Obs => "OBS",
            RecordingSource::Other => "Other",
        }
        .to_owned(),
        error: recording.error,
        favorite: recording.favorite,
        upload_status: format!("{:?}", recording.upload_status),
        share_url: recording.share_url,
    }
}

/// Builds the clip the editor needs from a saved draft's own source metadata.
/// Used only when the library row is gone: the draft still opens, and a
/// missing file surfaces through the normal preview error path.
fn clip_from_saved_project(recording_id: &str, project: &Project) -> Option<Clip> {
    let segment = project.segments.first()?;
    let duration_ms = if segment.source_duration_ms > 0 {
        segment.source_duration_ms
    } else {
        segment.end_ms
    };
    let title = segment
        .path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Saved edit".to_owned());
    Some(Clip {
        id: recording_id.to_owned(),
        path: segment.path.clone(),
        title,
        game: "Unsorted".to_owned(),
        recorded_at: String::new(),
        duration_ms,
        width: 0,
        height: 0,
        fps: segment.source_fps,
        video_codec: String::new(),
        audio_codecs: Vec::new(),
        audio_tracks: segment.audio_tracks.len(),
        initial_audio_tracks: segment.audio_tracks.clone(),
        audio_metadata_stale: false,
        size_bytes: 0,
        modified_ns: 0,
        bitrate: 0,
        hdr: false,
        source: String::new(),
        error: None,
        favorite: false,
        upload_status: String::new(),
        share_url: None,
    })
}

fn timeline_preview_keys(project: &Project) -> Vec<TimelinePreviewKey> {
    project
        .segments
        .iter()
        .map(|segment| TimelinePreviewKey {
            path: segment.path.clone(),
            start_ms: segment.start_ms,
            end_ms: segment.end_ms,
            source_duration_ms: segment.source_duration_ms,
            waveform_track: segment
                .audio_tracks
                .iter()
                .find(|track| track.enabled)
                .map(|track| track.track_id),
            waveform_tracks: segment
                .audio_tracks
                .iter()
                .map(|track| track.track_id)
                .collect(),
            companions: segment
                .audio_tracks
                .iter()
                .filter_map(|track| {
                    track.companion.as_ref().map(|companion| {
                        (
                            track.track_id,
                            companion.path.clone(),
                            companion.file_size,
                            companion.modified_ns,
                            companion.offset_ms,
                        )
                    })
                })
                .collect(),
        })
        .collect()
}

/// A waveform completion is only shown on previews of the same recording
/// version (path + size + modification time). A result that arrives after a
/// project switch or a file replacement is ignored, and one extraction feeds
/// every trim of that source.
fn preview_accepts_waveform(preview: &TimelineSegmentPreview, key: &TimelineWaveformKey) -> bool {
    // The video's own streams, or a companion file that is genuinely this
    // preview's (matched by track id so two recordings cannot cross-apply).
    preview.waveform_source.as_ref() == Some(&key.source)
        || preview.companion_sources.get(&key.track_id) == Some(&key.source)
}

/// Number of completed waveforms kept in memory for recording switches.
/// Each is a few kilobytes of peaks.
const CACHED_WAVEFORM_LIMIT: usize = 512;

/// Drops work for recordings that are no longer open but keeps completed
/// peaks, so switching back to a recording shows its waveform immediately
/// instead of queueing another extraction.
fn retain_timeline_waveforms(
    waveforms: &mut HashMap<TimelineWaveformKey, TimelineWaveformEntry>,
    keep: &HashSet<PathBuf>,
) {
    waveforms.retain(|key, entry| {
        if keep.contains(&key.source.path) {
            return true;
        }
        match entry {
            TimelineWaveformEntry::Ready(_) => true,
            TimelineWaveformEntry::Pending(receiver) => {
                receiver.cancel();
                false
            }
            TimelineWaveformEntry::Failed { .. } => false,
        }
    });
    if waveforms.len() > CACHED_WAVEFORM_LIMIT {
        waveforms.retain(|key, _| keep.contains(&key.source.path));
    }
}

/// Whether this preview's summary waveform has finished (or failed for good).
/// Stems are requested only afterwards so the visible row never waits behind
/// five sibling extractions.
fn summary_settled(
    preview: &TimelineSegmentPreview,
    waveforms: &HashMap<TimelineWaveformKey, TimelineWaveformEntry>,
) -> bool {
    let source = preview
        .waveform_track_source
        .as_ref()
        .or(preview.waveform_source.as_ref());
    let (Some(source), Some(track_id)) = (source, preview.waveform_track) else {
        return true;
    };
    matches!(
        waveforms.get(&TimelineWaveformKey {
            source: source.clone(),
            track_id,
        }),
        Some(TimelineWaveformEntry::Ready(_))
            | Some(TimelineWaveformEntry::Failed {
                retryable: false,
                ..
            })
    )
}

/// Whether a failed stem extraction is worth re-requesting. Cancelled work
/// (a seek preempted it), a full queue and timeouts are transient; a missing
/// stream, an undecodable stream or a changed source is not.
fn waveform_error_retryable(error: &CacheError) -> bool {
    matches!(
        error,
        CacheError::Cancelled
            | CacheError::QueueFull
            | CacheError::Timeout
            | CacheError::Unavailable
            | CacheError::Io(_)
    )
}

fn timeline_waveform_result(
    entry: &TimelineWaveformEntry,
) -> Option<Result<Arc<Vec<Peak>>, String>> {
    match entry {
        TimelineWaveformEntry::Pending(_) => None,
        TimelineWaveformEntry::Ready(peaks) => Some(Ok(Arc::clone(peaks))),
        TimelineWaveformEntry::Failed { error, .. } => Some(Err(error.clone())),
    }
}

fn apply_timeline_waveform_result(
    preview: &mut TimelineSegmentPreview,
    track_id: u32,
    result: &Result<Arc<Vec<Peak>>, String>,
) {
    if preview.track_waveforms.contains_key(&track_id) {
        return;
    }
    let summary = preview.waveform_track == Some(track_id);
    match result {
        Ok(peaks) => {
            // A companion file has its own timebase: shift the visible source
            // window by the recorder offset and slice within its duration.
            let (start_ms, end_ms, duration_ms) = if let Some((offset_ms, companion_duration)) =
                preview.companion_windows.get(&track_id).copied()
            {
                let start = (i64::try_from(preview.waveform_start_ms).unwrap_or(i64::MAX)
                    - offset_ms)
                    .max(0) as u64;
                let end = (i64::try_from(preview.waveform_end_ms).unwrap_or(i64::MAX) - offset_ms)
                    .max(0) as u64;
                let duration = if companion_duration > 0 {
                    companion_duration
                } else {
                    preview.waveform_source_duration_ms
                };
                (start, end, duration)
            } else {
                (
                    preview.waveform_start_ms,
                    preview.waveform_end_ms,
                    preview.waveform_source_duration_ms,
                )
            };
            if end_ms <= start_ms {
                // The clip lies entirely in the companion's leading/trailing
                // silence; a flat row is the honest picture.
                return;
            }
            let peaks = waveform_window(peaks, start_ms, end_ms, duration_ms);
            if peaks.is_empty() {
                if summary {
                    preview.waveform_error = Some("Waveform preview unavailable".to_owned());
                }
                return;
            }
            preview.track_waveforms.insert(track_id, peaks.clone());
            if summary {
                preview.waveform = Some(peaks);
                preview.waveform_error = None;
            }
        }
        Err(error) if summary => {
            preview.waveform_error = Some(format!("Waveform preview unavailable: {error}"));
        }
        Err(_) => {}
    }
}

fn waveform_window(peaks: &[Peak], start_ms: u64, end_ms: u64, duration_ms: u64) -> Vec<Peak> {
    if peaks.is_empty() {
        return Vec::new();
    }
    let total_ms = duration_ms.max(end_ms).max(1) as u128;
    let peak_count = peaks.len() as u128;
    let start = (peak_count * start_ms as u128 / total_ms) as usize;
    let end = (peak_count * end_ms as u128).div_ceil(total_ms) as usize;
    let start = start.min(peaks.len() - 1);
    let end = end.max(start + 1).min(peaks.len());
    peaks[start..end].to_vec()
}

fn reusable_timeline_thumbnails(
    candidates: &[(SourceStamp, TimelineThumbnail)],
    source: &SourceStamp,
    segment: &Segment,
) -> Vec<TimelineThumbnail> {
    let range = segment.start_ms..segment.end_ms;
    let mut retained = std::collections::BTreeMap::new();
    for (stamp, candidate) in candidates {
        if stamp == source && range.contains(&candidate.timestamp.millis()) {
            retained.entry(candidate.timestamp).or_insert(candidate);
        }
    }
    let retained = retained.into_values().collect::<Vec<_>>();
    let sample_count = retained.len().min(8);
    (0..sample_count)
        .map(|index| retained[index * retained.len() / sample_count].clone())
        .collect()
}

fn request_missing_timeline_thumbnails(cache: &Cache, preview: &mut TimelineSegmentPreview) {
    let Some(source) = &preview.waveform_source else {
        return;
    };
    let times = timeline_sample_times(preview.waveform_start_ms, preview.waveform_end_ms)
        .into_iter()
        .map(MediaTime::from_millis)
        .filter(|time| {
            !preview
                .thumbnails
                .iter()
                .any(|thumb| thumb.timestamp == *time)
                && !preview
                    .cached_thumbnails
                    .iter()
                    .any(|(cached, _)| cached == time)
        })
        .collect::<Vec<_>>();
    if !times.is_empty() {
        preview.thumbnail_rx = Some(
            cache
                .request_timeline_thumbnails(source.clone(), times)
                .into_cancellable_receiver(),
        );
    }
}

fn timeline_sample_times(start_ms: u64, end_ms: u64) -> Vec<u64> {
    let interval = end_ms.saturating_sub(start_ms);
    let sample_count = interval.div_ceil(1_000).clamp(1, 8);
    (0..sample_count)
        .map(|index| {
            let bin_start = interval.saturating_mul(index) / sample_count;
            let bin_end = interval.saturating_mul(index + 1) / sample_count;
            start_ms.saturating_add(bin_start.saturating_add(bin_end) / 2)
        })
        .collect()
}

fn normalize_directory(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn format_epoch_ms(milliseconds: i64) -> String {
    let seconds = milliseconds.max(0) / 1_000;
    chrono::DateTime::from_timestamp(seconds, 0)
        .map(|time| {
            time.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "Unknown date".to_owned())
}

pub fn format_duration(ms: u64) -> String {
    let seconds = ms / 1000;
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

pub fn preset_label(id: &str) -> &str {
    match id {
        "1440p60" => "1440p 60 FPS",
        "1440p30" => "1440p 30 FPS",
        "1080p60" => "1080p 60 FPS",
        "1080p30" => "1080p 30 FPS",
        "720p60" => "720p 60 FPS",
        "720p30" => "720p 30 FPS",
        "custom" => "Custom",
        _ => "Original quality",
    }
}

pub fn exported_path(preferences: &Preferences, clip: &Clip) -> PathBuf {
    let directory = if preferences.output_directory.as_os_str().is_empty() {
        clip.path.parent().unwrap_or_else(|| Path::new("."))
    } else {
        &preferences.output_directory
    };
    let mut safe_name = clip
        .title
        .chars()
        .map(|character| {
            if matches!(
                character,
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
            ) || character.is_control()
            {
                '_'
            } else {
                character
            }
        })
        .collect::<String>();
    safe_name = safe_name.trim().trim_end_matches(['.', ' ']).to_owned();
    if safe_name.is_empty() {
        safe_name = "recording".to_owned();
    }
    let template = if preferences.output_filename.trim().is_empty() {
        "{title}-clip"
    } else {
        preferences.output_filename.trim()
    };
    let stem = template
        .replace("{title}", &safe_name)
        .replace("{preset}", preset_label(&preferences.default_preset))
        .replace(['<', '>', ':', '"', '/', '\\', '|', '?', '*'], "_");
    directory.join(format!("{}.mp4", stem.trim().trim_end_matches('.')))
}

/// Resolves the timeline selection after an undo or redo snapshot restore.
///
/// The index is kept only when it still names the same recording it named
/// before the restore. Snapshot restores can grow or shrink the segment list
/// (undoing a split, reorder or delete), and a stale index that now lands on a
/// different clip would let a later join compare the wrong pair.
fn history_selection_after_restore(
    segments: &[Segment],
    selected: Option<usize>,
    previous_path: Option<&std::path::Path>,
) -> Option<usize> {
    selected.and_then(|index| {
        segments
            .get(index)
            .filter(|segment| previous_path.is_none_or(|path| segment.path.as_path() == path))
            .map(|_| index)
    })
}

/// Resolves which segments a join command should combine from the current
/// selection. Two or more selected sections join as one contiguous run. A
/// single selected section pairs with whichever adjacent section can be joined,
/// preferring the following one, so joining works from either side of a cut.
fn join_indices_for_selection(
    project: &Project,
    selected: Option<usize>,
    multi: &HashSet<usize>,
) -> Result<Vec<usize>> {
    let count = project.segments.len();
    let mut multi: Vec<usize> = multi
        .iter()
        .copied()
        .filter(|index| *index < count)
        .collect();
    multi.sort_unstable();
    if multi.len() >= 2 {
        project.validate_join(&multi)?;
        return Ok(multi);
    }
    let Some(index) = selected
        .filter(|index| *index < count)
        .or_else(|| multi.first().copied())
    else {
        anyhow::bail!("Select a clip to join");
    };
    let candidates: [Option<[usize; 2]>; 2] = [
        (index + 1 < count).then(|| [index, index + 1]),
        (index > 0).then(|| [index - 1, index]),
    ];
    let mut reason = None;
    for pair in candidates.into_iter().flatten() {
        match project.validate_join(&pair) {
            Ok(()) => return Ok(pair.to_vec()),
            Err(error) => {
                if reason.is_none() {
                    reason = Some(error);
                }
            }
        }
    }
    match reason {
        Some(error) => Err(anyhow!("{error:#}")),
        None => anyhow::bail!("There is no adjacent clip to join"),
    }
}

/// Like [`join_indices_for_selection`] but resolves a pair whose clips are
/// compatible in every respect except that an earlier trim removed footage
/// between them, so the explicit restore-and-join can run.
fn restore_join_indices_for_selection(
    project: &Project,
    selected: Option<usize>,
    multi: &HashSet<usize>,
) -> Result<Vec<usize>> {
    let count = project.segments.len();
    let mut multi: Vec<usize> = multi
        .iter()
        .copied()
        .filter(|index| *index < count)
        .collect();
    multi.sort_unstable();
    if multi.len() >= 2 {
        if multi.len() != 2 {
            anyhow::bail!("restoring removed footage joins one pair of clips at a time");
        }
        project.join_removed_footage(&multi)?;
        return Ok(multi);
    }
    let Some(index) = selected
        .filter(|index| *index < count)
        .or_else(|| multi.first().copied())
    else {
        anyhow::bail!("Select a clip to join");
    };
    let candidates: [Option<[usize; 2]>; 2] = [
        (index + 1 < count).then(|| [index, index + 1]),
        (index > 0).then(|| [index - 1, index]),
    ];
    let mut reason = None;
    for pair in candidates.into_iter().flatten() {
        match project.join_removed_footage(&pair) {
            Ok(_) => return Ok(pair.to_vec()),
            Err(error) => {
                if reason.is_none() {
                    reason = Some(error);
                }
            }
        }
    }
    match reason {
        Some(error) => Err(anyhow!("{error:#}")),
        None => anyhow::bail!("There is no removed footage to restore"),
    }
}

/// Whether the Crop inspector's clean-source preview should render for the
/// frame currently on screen. The crop panel stays open while playback runs,
/// but it never replaces the rendering of any other clip.
fn crop_preview_shown(active: bool, target: Option<usize>, on_screen: Option<usize>) -> bool {
    active && target.is_some() && target == on_screen
}

fn parse_preset(value: &str) -> ExportPreset {
    match value {
        "1440p60" => ExportPreset::P1440p60,
        "1440p30" => ExportPreset::P1440p30,
        "1080p60" => ExportPreset::P1080p60,
        "1080p30" => ExportPreset::P1080p30,
        "720p60" => ExportPreset::P720p60,
        "720p30" => ExportPreset::P720p30,
        "custom" => ExportPreset::Custom,
        _ => ExportPreset::Original,
    }
}

fn unique_export_path(preferences: &Preferences, clip: &Clip) -> PathBuf {
    let base = exported_path(preferences, clip);
    if !base.exists() {
        return base;
    }
    let parent = base.parent().unwrap_or_else(|| Path::new("."));
    let stem = base
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("clip");
    for number in 2..10_000 {
        let candidate = parent.join(format!("{stem}-{number}.mp4"));
        if !candidate.exists() {
            return candidate;
        }
    }
    base
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_transition_state_machine_crosses_gaps_and_abutted_cuts() {
        let mut packed = Project::new(PathBuf::from("wardogs.mp4"), 10_000);
        packed.split_at_timeline_ms(4_000).unwrap();
        let map = packed.timeline_map();
        assert_eq!(segment_transition(&map, 0, 3.2), SegmentTransition::Stay);
        assert_eq!(
            segment_transition(&map, 0, 4.0),
            SegmentTransition::NextSegment(4_000),
            "abutted sections load the next one immediately"
        );
        assert_eq!(segment_transition(&map, 1, 10.0), SegmentTransition::Finish);

        // Trim the first tail: a 500 ms black interval appears at 3.5-4 s.
        let mut gapped = Project::new(PathBuf::from("wardogs.mp4"), 10_000);
        gapped.split_at_timeline_ms(4_000).unwrap();
        gapped.trim_segment(0, 0, 3_500, false).unwrap();
        let map = gapped.timeline_map();
        assert_eq!(segment_transition(&map, 0, 3.0), SegmentTransition::Stay);
        assert_eq!(
            segment_transition(&map, 0, 3.9),
            SegmentTransition::EnterGap {
                start_ms: 3_500,
                end_ms: 4_000
            }
        );
        assert_eq!(
            segment_transition(&map, 1, 3.9),
            SegmentTransition::Stay,
            "the next section is not entered until the gap clock expires"
        );
    }

    #[test]
    fn gap_clock_advances_on_wall_time_and_clamps_to_the_next_section() {
        let mut paused = GapPlayback::new(3_500, 4_000, 3_700, false);
        assert_eq!(paused.position_ms(1.0, Instant::now()), 3_700);
        paused.set_playing(true, 3_700);
        assert!(paused.anchor.is_some());

        let mut playing = GapPlayback::new(3_500, 4_000, 3_500, true);
        playing.anchor = Some(Instant::now() - Duration::from_millis(250));
        let position = playing.position_ms(1.0, Instant::now());
        assert!((position as i64 - 3_750).abs() <= 2, "got {position}");

        playing.anchor = Some(Instant::now() - Duration::from_secs(5));
        assert_eq!(
            playing.position_ms(1.0, Instant::now()),
            4_000,
            "the gap never runs into the next section"
        );
    }

    #[test]
    fn gap_audio_source_url_is_a_verbatim_lavfi_colour() {
        assert_eq!(
            gap_lavfi_url(1_280, 720, 30, 1.5),
            "av://lavfi:color=c=black:s=1280x720:r=30:d=1.500"
        );
        // Degenerate geometry and non-finite durations stay valid.
        let url = gap_lavfi_url(1, 0, 0, f64::NAN);
        assert_eq!(url, "av://lavfi:color=c=black:s=2x2:r=1:d=0.000");
    }

    #[test]
    fn gap_clock_starts_without_audio() {
        // The silent black path is the default; audio is only enabled once a
        // black lavfi source is actually loaded.
        let gap = GapPlayback::new(3_500, 4_000, 3_700, true);
        assert!(!gap.audio);
        assert!(gap.anchor.is_some());
    }

    #[test]
    fn gap_overlay_covers_the_whole_canvas_in_opaque_black() {
        let overlay = gap_ass_overlay(1_280, 720);
        assert_eq!(overlay.id, GAP_OVERLAY_ID);
        assert_eq!((overlay.res_x, overlay.res_y), (1_280, 720));
        assert!(overlay.data.contains("\\1c&H000000&"));
        assert!(overlay.data.contains("\\1a&H00&"));
        assert!(overlay.data.contains("m 0 0 l 1280 0 1280 720 0 720"));
    }

    #[test]
    fn crop_preview_only_replaces_the_frame_of_the_cropped_segment() {
        assert!(!crop_preview_shown(false, Some(1), Some(1)));
        assert!(!crop_preview_shown(true, None, Some(1)));
        assert!(!crop_preview_shown(true, Some(1), Some(0)));
        assert!(!crop_preview_shown(true, Some(1), None));
        assert!(crop_preview_shown(true, Some(1), Some(1)));
    }

    #[test]
    fn crop_preview_uses_display_rotation_and_sample_aspect_ratio() {
        let source = SourceGeometry::from_coded(720, 480, 90, (8, 9), false).unwrap();
        assert_eq!(source.display_dimensions(), (480, 640));
    }

    #[test]
    fn timeline_height_is_backward_compatible_and_round_trips() {
        let mut preferences: Preferences = serde_json::from_str("{}").unwrap();
        assert_eq!(preferences.timeline_panel_height, None);
        preferences.timeline_panel_height = Some(301.0);
        let serialized = serde_json::to_vec(&preferences).unwrap();
        let restored: Preferences = serde_json::from_slice(&serialized).unwrap();
        assert_eq!(restored.timeline_panel_height, Some(301.0));
    }

    #[test]
    fn track_heights_are_optional_and_round_trip() {
        let mut preferences: Preferences = serde_json::from_str("{}").unwrap();
        assert_eq!(preferences.track_heights, TrackHeights::default());
        preferences.track_heights.video = Some(140.0);
        preferences.track_heights.text = Some(30.0);
        preferences.track_heights.audio_rows = vec![36.0, 48.0];
        let serialized = serde_json::to_vec(&preferences).unwrap();
        let restored: Preferences = serde_json::from_slice(&serialized).unwrap();
        assert_eq!(restored.track_heights.video, Some(140.0));
        assert_eq!(restored.track_heights.text, Some(30.0));
        assert_eq!(restored.track_heights.audio_rows, vec![36.0, 48.0]);
    }

    #[test]
    fn thumbnail_reuse_keeps_only_matching_source_samples_inside_the_trim() {
        let source = SourceStamp {
            path: PathBuf::from("recording.mp4"),
            len: 70,
            modified_nanos: 1,
        };
        let older_source = SourceStamp {
            modified_nanos: 0,
            ..source.clone()
        };
        let context = egui::Context::default();
        let texture = context.load_texture(
            "thumbnail",
            egui::ColorImage::filled([1, 1], egui::Color32::WHITE),
            egui::TextureOptions::LINEAR,
        );
        let samples = [
            (source.clone(), 200),
            (older_source, 450),
            (source.clone(), 500),
        ]
        .map(|(stamp, time)| {
            (
                stamp,
                TimelineThumbnail {
                    timestamp: MediaTime::from_millis(time),
                    texture: texture.clone(),
                },
            )
        });
        let mut segment = Segment::full(source.path.clone(), 1_000);
        segment.start_ms = 400;
        segment.end_ms = 650;
        let retained = reusable_timeline_thumbnails(&samples, &source, &segment);
        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0].timestamp.millis(), 500);
        assert_eq!(retained[0].texture.id(), texture.id());
    }

    #[test]
    fn duration_and_size_are_readable() {
        assert_eq!(format_duration(0), "0:00");
        assert_eq!(format_duration(65_000), "1:05");
        assert_eq!(format_duration(3_661_000), "1:01:01");
        assert_eq!(format_bytes(1024), "1.0 KB");
    }

    #[test]
    fn preset_ids_map_to_export_shapes() {
        assert_eq!(parse_preset("1080p60"), ExportPreset::P1080p60);
        assert_eq!(parse_preset("720p30"), ExportPreset::P720p30);
        assert_eq!(parse_preset("custom"), ExportPreset::Custom);
        assert_eq!(parse_preset("unexpected"), ExportPreset::Original);
    }

    #[test]
    fn export_filename_template_is_safe_for_windows() {
        let preferences = Preferences {
            output_directory: PathBuf::from(r"C:\clips"),
            output_filename: "{preset}/{title}".to_owned(),
            ..Preferences::default()
        };
        let clip = Clip {
            id: "test".to_owned(),
            path: PathBuf::from(r"C:\recordings\source.mp4"),
            title: "Boss: final?".to_owned(),
            game: "Game".to_owned(),
            recorded_at: "2026-11-29 12:00".to_owned(),
            duration_ms: 10_000,
            width: 1920,
            height: 1080,
            fps: 60.0,
            video_codec: "h264".to_owned(),
            audio_codecs: vec!["aac".to_owned()],
            audio_tracks: 1,
            initial_audio_tracks: vec![AudioTrackSettings {
                name: "Game".to_owned(),
                ..Default::default()
            }],
            audio_metadata_stale: false,
            size_bytes: 1,
            modified_ns: 1,
            bitrate: 1,
            hdr: false,
            source: "Other".to_owned(),
            error: None,
            favorite: false,
            upload_status: "NotUploaded".to_owned(),
            share_url: None,
        };
        let path = unique_export_path(&preferences, &clip);
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(name.ends_with(".mp4"));
        assert!(!name.contains(':'));
        assert!(!name.contains('/'));
        assert!(!name.contains('?'));
    }

    #[test]
    fn waveform_window_follows_the_segment_trim() {
        let peaks = (0..100)
            .map(|value| Peak {
                min: -value,
                max: value,
            })
            .collect::<Vec<_>>();
        let window = waveform_window(&peaks, 2_500, 5_000, 10_000);
        assert_eq!(window.len(), 25);
        assert_eq!(window.first().unwrap().max, 25);
        assert_eq!(window.last().unwrap().max, 49);
    }

    #[test]
    fn opening_a_draft_replaces_generic_labels_with_the_files_own_names() {
        let path = PathBuf::from(r"C:\recordings\wardogs.mp4");
        let mut project = Project::new(path.clone(), 10_000);
        let settings = |id: u32, name: &str| AudioTrackSettings {
            track_id: id,
            name: name.to_owned(),
            ..Default::default()
        };
        project.segments[0].audio_tracks = vec![
            settings(0, "All Audio"),
            settings(1, "Audio 2"),
            settings(2, "My own label"),
            settings(3, "Audio 4"),
        ];
        let sources = vec![
            settings(0, "All Audio"),
            settings(1, "Discord"),
            settings(2, "Elgato.WaveLink"),
            settings(3, "Audio 4"),
        ];

        adopt_source_audio_names(&mut project, &path, &sources);

        // The generic fallback is replaced, a user label is kept, and a source
        // that is itself generic never overwrites anything.
        assert_eq!(
            project.segments[0]
                .audio_tracks
                .iter()
                .map(|track| track.name.as_str())
                .collect::<Vec<_>>(),
            ["All Audio", "Discord", "My own label", "Audio 4"]
        );
        // A different recording's segment is never touched.
        assert!(is_generic_audio_track_label("Audio 2"));
        assert!(!is_generic_audio_track_label("Discord"));
        assert!(!is_generic_audio_track_label("Audio Two"));
    }

    #[test]
    fn opening_a_draft_replaces_stale_sound_handler_labels() {
        let path = PathBuf::from(r"recordings\wardogs.mp4");
        let settings = |id: u32, name: &str| AudioTrackSettings {
            track_id: id,
            name: name.to_owned(),
            enabled: true,
            ..Default::default()
        };
        // A draft saved by an older build: every stream was "SoundHandler", so
        // the combined stream could not be recognised.
        let mut project = Project::new(path.clone(), 10_000);
        project.segments[0].audio_tracks = vec![
            settings(0, "SoundHandler"),
            settings(1, "SoundHandler"),
            settings(2, "My own label"),
            settings(3, "SoundHandler"),
            settings(4, "soundhandler"),
        ];
        assert_eq!(project.segments[0].combined_audio_track_id(), None);
        let sources = vec![
            settings(0, "All Audio"),
            settings(1, "WardogsClient-Win64-Shipping"),
            settings(2, "Discord"),
            settings(3, "Elgato.WaveLink"),
            settings(4, "Microphone"),
        ];

        adopt_source_audio_names(&mut project, &path, &sources);

        let names = project.segments[0]
            .audio_tracks
            .iter()
            .map(|track| track.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "All Audio",
                "WardogsClient-Win64-Shipping",
                "My own label",
                "Elgato.WaveLink",
                "Microphone"
            ]
        );
        // All Audio is the combined stream again, so Individual mode no longer
        // mixes it together with the stems.
        assert_eq!(project.segments[0].combined_audio_track_id(), Some(0));

        // A recording with no meaningful names gets distinct fallbacks, not
        // "SoundHandler" for every stream.
        let mut unnamed = Project::new(path.clone(), 10_000);
        unnamed.segments[0].audio_tracks =
            vec![settings(0, "SoundHandler"), settings(1, "SoundHandler")];
        adopt_source_audio_names(
            &mut unnamed,
            &path,
            &[settings(0, "Audio 1"), settings(1, "Audio 2")],
        );
        assert_eq!(unnamed.segments[0].audio_tracks[0].name, "Audio 1");
        assert_eq!(unnamed.segments[0].audio_tracks[1].name, "Audio 2");
    }

    #[test]
    fn a_healed_draft_saves_the_files_names_and_keeps_a_user_label() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::open(root.path()).unwrap();
        let path = PathBuf::from(r"recordings\wardogs.exe-layout.mp4");
        let settings = |id: u32, name: &str| AudioTrackSettings {
            track_id: id,
            name: name.to_owned(),
            enabled: true,
            ..Default::default()
        };
        // The draft on disk still names every stream with the old build's
        // container handler; one lane carries a name the user chose.
        let mut project = Project::new(path.clone(), 10_000);
        project.segments[0].audio_tracks = vec![
            settings(0, "SoundHandler"),
            settings(1, "SoundHandler"),
            settings(2, "My own label"),
            settings(3, "SoundHandler"),
            settings(4, "SoundHandler"),
        ];
        storage.save_draft("recording", &project).unwrap();

        let mut healed: Project = storage.load_draft("recording").unwrap().unwrap();
        assert!(adopt_source_audio_names(
            &mut healed,
            &path,
            &[
                settings(0, "All Audio"),
                settings(1, "WardogsClient-Win64-Shipping"),
                settings(2, "Discord"),
                settings(3, "Elgato.WaveLink.exe"),
                settings(4, "Microphone"),
            ],
        ));
        // Healing is idempotent, so re-reading the saved draft reports no
        // further change and never schedules another save.
        assert!(!adopt_source_audio_names(
            &mut healed,
            &path,
            &[settings(0, "All Audio")]
        ));
        storage.save_draft("recording", &healed).unwrap();

        // Saving and reloading keeps the healed names, so the next open does
        // not need to heal again, and the user's label is untouched.
        let saved: Project = storage.load_draft("recording").unwrap().unwrap();
        assert_eq!(
            saved.segments[0]
                .audio_tracks
                .iter()
                .map(|track| track.name.as_str())
                .collect::<Vec<_>>(),
            [
                "All Audio",
                "WardogsClient-Win64-Shipping",
                "My own label",
                "Elgato.WaveLink.exe",
                "Microphone"
            ]
        );
        assert_eq!(saved.segments[0].combined_audio_track_id(), Some(0));
    }

    #[test]
    fn a_recording_update_for_another_project_is_ignored() {
        let update = |id: &str| CatalogEvent::RecordingUpdated {
            id: id.to_owned(),
            path: PathBuf::from(format!(r"recordings\{id}.mp4")),
        };
        assert!(!recording_update_targets_open_project(None, &[update("a")]));
        assert!(!recording_update_targets_open_project(
            Some("b"),
            &[update("a")]
        ));
        assert!(recording_update_targets_open_project(
            Some("b"),
            &[update("a"), update("b")]
        ));
        // Events that are not detail updates never trigger a name refresh.
        assert!(!recording_update_targets_open_project(
            Some("b"),
            &[CatalogEvent::RecordingAdded {
                id: "b".to_owned(),
                path: PathBuf::from(r"recordings\b.mp4"),
            }]
        ));
    }

    #[test]
    fn only_transient_waveform_failures_are_retried() {
        assert!(waveform_error_retryable(&CacheError::Cancelled));
        assert!(waveform_error_retryable(&CacheError::QueueFull));
        assert!(waveform_error_retryable(&CacheError::Timeout));
        assert!(!waveform_error_retryable(&CacheError::Decode(
            "no stream".to_owned()
        )));
        assert!(!waveform_error_retryable(&CacheError::Ffmpeg(
            "ffmpeg exited with exit status: 1".to_owned()
        )));
        assert!(!waveform_error_retryable(&CacheError::SourceChanged));
    }

    #[test]
    fn waveform_results_only_apply_to_their_own_source_version() {
        let stamp = |path: &str, len: u64| SourceStamp {
            path: PathBuf::from(path),
            len,
            modified_nanos: u128::from(len),
        };
        let mut preview = TimelineSegmentPreview {
            waveform_source: Some(stamp(r"C:\clips\wardogs.mp4", 10)),
            ..Default::default()
        };
        let matching = TimelineWaveformKey {
            source: stamp(r"C:\clips\wardogs.mp4", 10),
            track_id: 1,
        };
        let another_track = TimelineWaveformKey {
            source: stamp(r"C:\clips\wardogs.mp4", 10),
            track_id: 4,
        };
        let replaced_file = TimelineWaveformKey {
            source: stamp(r"C:\clips\wardogs.mp4", 11),
            track_id: 1,
        };
        let other_recording = TimelineWaveformKey {
            source: stamp(r"C:\clips\other.mp4", 10),
            track_id: 1,
        };
        assert!(preview_accepts_waveform(&preview, &matching));
        assert!(preview_accepts_waveform(&preview, &another_track));
        assert!(!preview_accepts_waveform(&preview, &replaced_file));
        assert!(!preview_accepts_waveform(&preview, &other_recording));

        preview.waveform_source = None;
        assert!(!preview_accepts_waveform(&preview, &matching));
    }

    #[test]
    fn completed_waveforms_survive_a_recording_switch() {
        let stamp = |path: &str| SourceStamp {
            path: PathBuf::from(path),
            len: 10,
            modified_nanos: 10,
        };
        let key = |path: &str, track_id: u32| TimelineWaveformKey {
            source: stamp(path),
            track_id,
        };
        let mut waveforms = HashMap::new();
        waveforms.insert(
            key(r"C:\clips\previous.mp4", 0),
            TimelineWaveformEntry::Ready(Arc::new(Vec::new())),
        );
        waveforms.insert(
            key(r"C:\clips\previous.mp4", 1),
            TimelineWaveformEntry::Failed {
                error: "gone".to_owned(),
                retryable: false,
            },
        );
        waveforms.insert(
            key(r"C:\clips\open.mp4", 0),
            TimelineWaveformEntry::Ready(Arc::new(Vec::new())),
        );

        let keep = HashSet::from([PathBuf::from(r"C:\clips\open.mp4")]);
        retain_timeline_waveforms(&mut waveforms, &keep);

        assert!(
            waveforms.contains_key(&key(r"C:\clips\previous.mp4", 0)),
            "switching back must not queue another extraction"
        );
        assert!(
            !waveforms.contains_key(&key(r"C:\clips\previous.mp4", 1)),
            "failures are retried on the next open"
        );
        assert!(waveforms.contains_key(&key(r"C:\clips\open.mp4", 0)));
    }

    #[test]
    fn stems_wait_until_the_summary_waveform_is_settled() {
        let source = SourceStamp {
            path: PathBuf::from(r"C:\clips\source.mp4"),
            len: 10,
            modified_nanos: 10,
        };
        let key = TimelineWaveformKey {
            source: source.clone(),
            track_id: 0,
        };
        let mut preview = TimelineSegmentPreview {
            waveform_source: Some(source),
            waveform_track: Some(0),
            ..Default::default()
        };
        let mut waveforms = HashMap::new();

        assert!(!summary_settled(&preview, &waveforms));
        waveforms.insert(
            key.clone(),
            TimelineWaveformEntry::Ready(Arc::new(Vec::new())),
        );
        assert!(summary_settled(&preview, &waveforms));
        waveforms.insert(
            key.clone(),
            TimelineWaveformEntry::Failed {
                error: "no stream".to_owned(),
                retryable: false,
            },
        );
        assert!(summary_settled(&preview, &waveforms));
        waveforms.insert(
            key,
            TimelineWaveformEntry::Failed {
                error: "cancelled".to_owned(),
                retryable: true,
            },
        );
        assert!(!summary_settled(&preview, &waveforms));

        preview.waveform_track = None;
        assert!(summary_settled(&preview, &waveforms));
    }

    #[test]
    fn timeline_waveform_keys_ignore_mix_edits() {
        let mut project = Project::new(PathBuf::from(r"C:\recordings\source.mp4"), 10_000);
        project.segments[0].audio_tracks = vec![
            noisetoggle_clip_studio::project::AudioTrackSettings {
                track_id: 0,
                name: "Game".to_owned(),
                ..Default::default()
            },
            noisetoggle_clip_studio::project::AudioTrackSettings {
                track_id: 1,
                name: "Microphone".to_owned(),
                ..Default::default()
            },
        ];
        let original = timeline_preview_keys(&project);

        project.segments[0].audio_tracks[0].gain = 0.4;
        project.segments[0].audio_tracks[0].muted = true;
        project.segments[0].audio_tracks[0].name = "Renamed".to_owned();

        assert_eq!(timeline_preview_keys(&project), original);
    }

    #[test]
    fn timeline_samples_use_one_midpoint_per_second_within_bounds() {
        let samples = timeline_sample_times(2_000, 7_000);
        assert_eq!(samples, [2_500, 3_500, 4_500, 5_500, 6_500]);
        assert!(samples.iter().all(|sample| (2_000..7_000).contains(sample)));
        assert_eq!(timeline_sample_times(0, 60_000).len(), 8);
    }

    #[test]
    fn unmatched_source_game_is_omitted() {
        let games = vec![(7, "NoiseToggle QA".to_owned())];
        assert_eq!(
            default_server_game("noisetoggle qa", &games),
            (Some(7), None)
        );
        assert_eq!(
            default_server_game("NoiseToggle Clip Studio QA - SYNTHETIC", &games),
            (None, None)
        );
    }

    #[test]
    fn library_upload_uses_the_selected_recording() {
        assert_eq!(
            original_upload_source_id(Tab::Library, Some("editor"), Some("selected")),
            Some("selected")
        );
        assert_eq!(
            original_upload_source_id(Tab::Editor, Some("editor"), Some("selected")),
            Some("editor")
        );
    }

    #[test]
    fn retry_drops_an_unmatched_game_name() {
        let games = vec![(9, "NoiseToggle QA".to_owned())];
        let mut rejected = UploadRequest::new("clip.mp4");
        rejected.game = Some("NoiseToggle Clip Studio QA - SYNTHETIC".to_owned());
        let retry = sanitize_retry_request(rejected, &games);
        assert_eq!(retry.game_id, None);
        assert_eq!(retry.game, None);

        let mut matched = UploadRequest::new("clip.mp4");
        matched.game = Some("noisetoggle qa".to_owned());
        let retry = sanitize_retry_request(matched, &games);
        assert_eq!(retry.game_id, Some(9));
        assert_eq!(retry.game, None);
    }

    fn split_three(path: &str) -> Project {
        let mut project = Project::new(PathBuf::from(path), 10_000);
        project.split_at_timeline_ms(3_000).unwrap();
        project.split_at_timeline_ms(7_000).unwrap();
        project
    }

    #[test]
    fn history_restore_drops_a_selection_index_that_now_names_another_clip() {
        let one = Segment::full(PathBuf::from("a.mp4"), 1_000);
        let other = Segment::full(PathBuf::from("b.mp4"), 1_000);
        let path = one.path.clone();
        // Same clip at the same index survives a restore.
        assert_eq!(
            history_selection_after_restore(std::slice::from_ref(&one), Some(0), Some(&path)),
            Some(0)
        );
        // Out-of-range stale index is dropped, never clamped onto another clip.
        assert_eq!(
            history_selection_after_restore(std::slice::from_ref(&one), Some(1), Some(&path)),
            None
        );
        // In-range index that now names a different recording is dropped.
        assert_eq!(
            history_selection_after_restore(std::slice::from_ref(&other), Some(0), Some(&path)),
            None
        );
        // No previous selection stays empty.
        assert_eq!(history_selection_after_restore(&[], Some(0), None), None);
    }

    #[test]
    fn join_handler_picks_the_adjacent_pair_from_either_single_selection() {
        let project = split_three("wardogs.mp4");
        // Left section joins with the following one.
        assert_eq!(
            join_indices_for_selection(&project, Some(0), &HashSet::new()).unwrap(),
            vec![0, 1]
        );
        // Middle section prefers the following cut.
        assert_eq!(
            join_indices_for_selection(&project, Some(1), &HashSet::new()).unwrap(),
            vec![1, 2]
        );
        // Right section falls back to the preceding cut.
        assert_eq!(
            join_indices_for_selection(&project, Some(2), &HashSet::new()).unwrap(),
            vec![1, 2]
        );
    }

    #[test]
    fn join_handler_uses_multi_selection_and_reports_the_reason() {
        let project = split_three("wardogs.mp4");
        let multi: HashSet<usize> = [0, 1].into_iter().collect();
        assert_eq!(
            join_indices_for_selection(&project, Some(1), &multi).unwrap(),
            vec![0, 1]
        );

        // A trimmed gap makes the pair non-jointeable; the handler surfaces the
        // specific reason instead of doing nothing.
        let mut gapped = split_three("wardogs.mp4");
        gapped
            .edit_segment(0, |segment| {
                segment.end_ms = 2_500;
                Ok(())
            })
            .unwrap();
        let error = join_indices_for_selection(&gapped, Some(0), &HashSet::new())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("footage was removed"),
            "unexpected reason: {error}"
        );
    }

    #[test]
    fn restore_join_handler_offers_the_removed_footage_span_from_either_side() {
        let mut gapped = split_three("wardogs.mp4");
        gapped
            .edit_segment(0, |segment| {
                segment.end_ms = 2_500;
                Ok(())
            })
            .unwrap();
        // 500 source ms were removed then the trim was packed (no timeline gap).
        let removed = gapped.join_removed_footage(&[0, 1]).unwrap();
        assert_eq!(removed.source_ms, 500);
        assert_eq!(removed.timeline_ms, 500);
        // Selecting either side of the cut resolves the same pair.
        assert_eq!(
            restore_join_indices_for_selection(&gapped, Some(0), &HashSet::new()).unwrap(),
            vec![0, 1]
        );
        assert_eq!(
            restore_join_indices_for_selection(&gapped, Some(1), &HashSet::new()).unwrap(),
            vec![0, 1]
        );
        // An exact split has nothing to restore, so no menu item is offered.
        let exact = split_three("wardogs.mp4");
        assert!(restore_join_indices_for_selection(&exact, Some(0), &HashSet::new()).is_err());
    }
}

#[cfg(test)]
mod selection_dispatch_tests {
    use super::*;
    use super::{
        TimelineClickTarget, TimelineDeleteAction, delete_action_for, selection_after_click,
    };
    use noisetoggle_clip_studio::project::Project;
    use noisetoggle_clip_studio::selection::{TimelineItem, TimelineSelection};
    use std::path::PathBuf;

    #[test]
    fn a_click_selects_exactly_the_clicked_item() {
        let start = TimelineSelection::new();

        let video = selection_after_click(&start, TimelineClickTarget::Video { segment: 2 }, false);
        assert_eq!(video.items, vec![TimelineItem::Video { segment: 2 }]);
        assert_eq!(video.primary, Some(TimelineItem::Video { segment: 2 }));

        // Clicking an embedded audio lane must not select the video too.
        let audio = selection_after_click(
            &video,
            TimelineClickTarget::EmbeddedAudio {
                segment: 2,
                track_id: 7,
            },
            false,
        );
        assert_eq!(
            audio.items,
            vec![TimelineItem::EmbeddedAudio {
                segment: 2,
                track_id: 7
            }]
        );
        assert!(!audio.is_selected(TimelineItem::Video { segment: 2 }));
        assert!(audio.is_linked_to_selection(TimelineItem::Video { segment: 2 }));
    }

    #[test]
    fn ctrl_click_toggles_and_empty_click_clears() {
        let first = selection_after_click(
            &TimelineSelection::new(),
            TimelineClickTarget::Video { segment: 0 },
            false,
        );
        let two = selection_after_click(&first, TimelineClickTarget::Text { index: 3 }, true);
        assert_eq!(two.items.len(), 2);
        assert_eq!(two.primary, Some(TimelineItem::Text { index: 3 }));

        let back = selection_after_click(&two, TimelineClickTarget::Text { index: 3 }, true);
        assert_eq!(back.items, vec![TimelineItem::Video { segment: 0 }]);

        let cleared = selection_after_click(&back, TimelineClickTarget::Empty, false);
        assert!(cleared.items.is_empty());
        assert_eq!(cleared.primary, None);
    }

    #[test]
    fn delete_maps_by_item_kind() {
        assert_eq!(
            delete_action_for(TimelineItem::Video { segment: 4 }),
            TimelineDeleteAction::VideoLeaveGap { segment: 4 }
        );
        assert_eq!(
            delete_action_for(TimelineItem::EmbeddedAudio {
                segment: 4,
                track_id: 1
            }),
            TimelineDeleteAction::RemoveEmbeddedAudio {
                segment: 4,
                track_id: 1
            }
        );
        assert_eq!(
            delete_action_for(TimelineItem::AudioClip { id: 9 }),
            TimelineDeleteAction::AudioClip { id: 9 }
        );
        assert_eq!(
            delete_action_for(TimelineItem::Text { index: 2 }),
            TimelineDeleteAction::Text { index: 2 }
        );
        assert_eq!(
            delete_action_for(TimelineItem::Blur { index: 5 }),
            TimelineDeleteAction::Blur { index: 5 }
        );
    }

    #[test]
    fn selection_is_revalidated_after_a_segment_delete() {
        let mut project = Project::new(PathBuf::from("fixtures/a.mp4"), 4_000);
        project
            .append_segment(PathBuf::from("fixtures/b.mp4"), 4_000)
            .unwrap();
        let mut selection = TimelineSelection::new();
        selection.select(TimelineItem::Video { segment: 1 });

        project.delete_segment_leave_gap(0).unwrap();
        selection.remap_after_segment_delete(0);
        selection.revalidate(&project);

        assert_eq!(
            selection.primary,
            Some(TimelineItem::Video { segment: 0 }),
            "the surviving clip is now index 0"
        );

        // Deleting that last clip drops the selection instead of leaving a
        // stale index pointing at nothing.
        project.delete_segment_leave_gap(0).unwrap();
        selection.remap_after_segment_delete(0);
        selection.revalidate(&project);
        assert!(selection.items.is_empty());
        assert_eq!(selection.primary, None);
    }

    /// End-to-end check against a copy of the user's real data directory
    /// (`library.sqlite3` + `studio.sqlite3`), with every library row rewritten
    /// to the older build's shape (all streams named `SoundHandler`, no
    /// extended metadata) and the real recordings on F: probed for real.
    ///
    /// Run with:
    /// `NOISETOGGLE_REAL_DATA=<copy dir> NOISETOGGLE_FFPROBE=<ffprobe.exe>`
    /// and `cargo test -p noisetoggle-clip-studio --bin NoiseToggleClipStudio
    /// real_saved_projects_heal_handler_names_end_to_end -- --ignored --nocapture`
    #[test]
    #[ignore = "requires a copied real data directory and the packaged FFprobe"]
    fn real_saved_projects_heal_handler_names_end_to_end() {
        use rusqlite::{Connection, params};

        let Ok(data) = std::env::var("NOISETOGGLE_REAL_DATA") else {
            eprintln!("skipped: NOISETOGGLE_REAL_DATA is not set");
            return;
        };
        let ffprobe = PathBuf::from(
            std::env::var("NOISETOGGLE_FFPROBE")
                .expect("set NOISETOGGLE_FFPROBE to the packaged ffprobe.exe"),
        );
        let data = PathBuf::from(data);
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        std::fs::copy(data.join("library.sqlite3"), dir.join("library.sqlite3")).unwrap();
        std::fs::copy(data.join("studio.sqlite3"), dir.join("studio.sqlite3")).unwrap();
        let database = dir.join("library.sqlite3");

        // Reproduce the rows written by the older build: one handler name for
        // every stream and no `metadata_version`, so each file must be probed
        // again to recover its real per-stream names.
        {
            let connection = Connection::open(&database).unwrap();
            let rows: Vec<(String, String)> = connection
                .prepare("SELECT path, audio_tracks_json FROM recordings")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(rows.len(), 10, "expected the ten WARDOGS recordings");
            for (path, json) in rows {
                let tracks: Vec<noisetoggle_clip_studio::library::AudioTrack> =
                    serde_json::from_str(&json).unwrap();
                let legacy: Vec<serde_json::Value> = tracks
                    .iter()
                    .map(|track| {
                        serde_json::json!({
                            "index": track.index,
                            "name": "SoundHandler",
                            "codec": track.codec,
                        })
                    })
                    .collect();
                connection
                    .execute(
                        "UPDATE recordings SET audio_tracks_json = ?1 WHERE path = ?2",
                        params![serde_json::to_string(&legacy).unwrap(), path],
                    )
                    .unwrap();
            }
        }

        let drafts: Vec<(String, String)> = {
            let connection = Connection::open(dir.join("studio.sqlite3")).unwrap();
            connection
                .prepare("SELECT recording_id, data FROM drafts")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };

        let options = CatalogOptions {
            ffprobe: ffprobe.clone(),
            include_common_folders: false,
            watch: false,
            initial_scan: false,
            ..CatalogOptions::default()
        };
        let catalog = Catalog::open(&database, options.clone()).unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(120)).unwrap());

        // Every row now carries the real names, and the Elgato lane follows the
        // file's own layout rather than another recording's.
        let mut healed = std::collections::BTreeMap::new();
        let connection = Connection::open(&database).unwrap();
        let rows: Vec<(String, String)> = connection
            .prepare("SELECT path, audio_tracks_json FROM recordings ORDER BY path")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        drop(connection);
        for (path, json) in &rows {
            let tracks: Vec<noisetoggle_clip_studio::library::AudioTrack> =
                serde_json::from_str(json).unwrap();
            assert!(
                !noisetoggle_clip_studio::library::audio_tracks_need_reprobe(&tracks),
                "{path} still looks stale: {tracks:?}"
            );
            let names: Vec<&str> = tracks.iter().map(|track| track.name.as_str()).collect();
            assert_eq!(names.first(), Some(&"All Audio"), "{path}: {names:?}");
            assert!(
                names.iter().all(|name| *name != "SoundHandler"),
                "{path} kept a handler name"
            );
            let elgato = names.get(3).copied().unwrap_or_default();
            let expected = if path.contains("20261019204424068")
                || path.contains("20261019215435853")
                || path.contains("20261020005337028")
            {
                "Elgato.WaveLink.exe"
            } else {
                "Elgato.WaveLink"
            };
            assert_eq!(elgato, expected, "{path} got another file's layout");
            healed.insert(path.clone(), json.clone());
        }
        assert_eq!(healed.len(), 10);

        // Exercise the editor's on-demand repair path (`refresh_audio_tracks`,
        // called synchronously by `open_editor_inner`) against the real file:
        // store the old shape for one row, then repair that single recording.
        let target = healed
            .keys()
            .find(|path| path.contains("20261021145658522"))
            .cloned()
            .expect("the 21 Oct 14:56 recording");
        {
            let tracks: Vec<noisetoggle_clip_studio::library::AudioTrack> =
                serde_json::from_str(&healed[&target]).unwrap();
            let legacy: Vec<serde_json::Value> = tracks
                .iter()
                .map(|track| {
                    serde_json::json!({
                        "index": track.index,
                        "name": "SoundHandler",
                        "codec": track.codec,
                    })
                })
                .collect();
            let connection = Connection::open(&database).unwrap();
            connection
                .execute(
                    "UPDATE recordings SET audio_tracks_json = ?1 WHERE path = ?2",
                    params![serde_json::to_string(&legacy).unwrap(), &target],
                )
                .unwrap();
        }
        let fresh = catalog
            .refresh_audio_tracks(Path::new(&target))
            .unwrap()
            .unwrap();
        assert!(
            !noisetoggle_clip_studio::library::audio_tracks_need_reprobe(&fresh),
            "on-demand repair kept handler names"
        );
        assert_eq!(
            fresh
                .iter()
                .map(|track| track.name.as_str())
                .collect::<Vec<_>>(),
            [
                "All Audio",
                "WardogsClient-Win64-Shipping",
                "Discord",
                "Elgato.WaveLink",
                "Microphone"
            ]
        );
        healed.insert(target.clone(), serde_json::to_string(&fresh).unwrap());

        // Open each saved draft exactly as the editor does, heal placeholder
        // labels, save, and reload: the real names and the user's own label
        // must survive in the database.
        let storage = Storage::open(dir).unwrap();
        for (recording_id, data_json) in &drafts {
            let mut project: Project = serde_json::from_str(data_json).unwrap();
            let recording = catalog
                .recording(recording_id)
                .unwrap()
                .unwrap_or_else(|| panic!("draft {recording_id} has no recording"));
            let user_names: Vec<String> = project
                .segments
                .iter()
                .flat_map(|segment| &segment.audio_tracks)
                .filter(|track| !is_placeholder_audio_track_label(&track.name))
                .map(|track| track.name.clone())
                .collect();
            let sources =
                noisetoggle_clip_studio::library::initial_audio_track_settings_from_sources(
                    &recording.audio_tracks,
                );
            adopt_source_audio_names(&mut project, &recording.path, &sources);
            storage.save_draft(recording_id, &project).unwrap();
            let saved: Project = storage.load_draft(recording_id).unwrap().unwrap();
            for segment in &saved.segments {
                for track in &segment.audio_tracks {
                    assert!(
                        !is_placeholder_audio_track_label(&track.name),
                        "draft {recording_id} saved a placeholder {}",
                        track.name
                    );
                }
                assert_eq!(
                    segment.combined_audio_track_id(),
                    Some(0),
                    "draft {recording_id} lost the combined stream"
                );
            }
            for name in user_names {
                assert!(
                    saved
                        .segments
                        .iter()
                        .flat_map(|segment| &segment.audio_tracks)
                        .any(|track| track.name == name),
                    "draft {recording_id} lost the user label {name}"
                );
            }
        }
        drop(catalog);

        // Reopening with a deliberately broken FFprobe proves nothing is
        // probed again: the repaired rows are already current.
        let catalog = Catalog::open(
            &database,
            CatalogOptions {
                ffprobe: PathBuf::from("does-not-exist.exe"),
                include_common_folders: false,
                watch: false,
                initial_scan: false,
                ..CatalogOptions::default()
            },
        )
        .unwrap();
        assert!(catalog.wait_until_idle(Duration::from_secs(30)).unwrap());
        for (path, json) in healed {
            let recording = catalog
                .recording_by_path(Path::new(&path))
                .unwrap()
                .unwrap();
            let previously: Vec<noisetoggle_clip_studio::library::AudioTrack> =
                serde_json::from_str(&json).unwrap();
            assert_eq!(
                recording.audio_tracks, previously,
                "{path} was re-probed on the second open"
            );
        }
    }
}
