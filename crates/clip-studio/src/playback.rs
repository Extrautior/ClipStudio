//! Native preview playback through one embedded mpv process.
//!
//! `Player` owns a single mpv child window rendered inside a caller supplied
//! HWND. Commands and events travel over a randomly named Windows named pipe
//! (`--input-ipc-server`); no shell is involved. The pipe name has 244 random
//! bits and the connected server is checked against the child process ID.
//!
//! The adapter is deliberately bounded. Commands, events and stderr lines use
//! fixed size queues. Position notifications are coalesced, and stale positions
//! are evicted before lifecycle or error notifications. mpv's demuxer buffer is
//! limited to 160 MiB ahead and 32 MiB behind so a recording is never loaded
//! into memory in full.
//!
//! mpv rejects a seek before `file-loaded`. A `Seek` sent immediately after
//! `Load` is therefore held by the controller and applied when the file is
//! ready. This lets the editor open a recording directly at the playhead.
//!
//! Hardware decoding is requested as `d3d11va` first. `auto-safe` lets mpv fall
//! back to another safe hardware decoder and then to software; the diagnostics
//! report the decoder and renderer that are actually active. Rendering uses
//! `gpu-next` on a D3D11 context. Passing `hardware = false` disables hardware
//! decoding while keeping the GPU renderer.
//!
//! Scrubbing keeps only the newest unwritten exact seek and gates position
//! updates until that seek's probe replies. Source changes use `LoadWith` to
//! apply start time, pause state and speed in one `loadfile` command. Named
//! lavfi video filters, ASS OSD overlays and audio-only lavfi complex graphs
//! are separate typed commands so the app never constructs raw IPC.
//! Interactive video filters and ASS overlays use latest-value lanes keyed by
//! filter label or overlay ID. A lane keeps one command in flight and replaces
//! its queued value, preventing pointer-rate edits from accumulating an mpv
//! compositing backlog.
//!
//! `Player` must be dropped before the host window it was started with. mpv
//! renders into a child of that window, so destroying the host first leaves mpv
//! without a surface.
//!
//! ```no_run
//! use noisetoggle_clip_studio::playback::{Command, Player};
//! use std::path::Path;
//!
//! # fn demo(host: isize) -> anyhow::Result<()> {
//! let player = Player::start(Path::new("mpv.exe"), host, true)?;
//! player.send(Command::Load("recording.mp4".into()))?;
//! player.send(Command::Pause(false))?;
//! while let Some(event) = player.poll() {
//!     println!("{event:?}");
//! }
//! # Ok(()) }
//! ```

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::media_process::media_command;
const PIPE_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const PIPE_RETRY_DELAY: Duration = Duration::from_millis(10);
const GRACEFUL_EXIT: Duration = Duration::from_millis(800);
const COMMAND_QUEUE_LIMIT: usize = 256;
const RENDER_LATEST_LIMIT: usize = 64;
const EVENT_QUEUE_LIMIT: usize = 512;
const PENDING_LIMIT: usize = 768;
const STDERR_LINE_LIMIT: usize = 64;
const STDERR_CHAR_LIMIT: usize = 500;
const MAX_WIRE_LINE: usize = 256 * 1024;
const MAX_INJECTED_PAYLOAD: usize = 64 * 1024;
const POSITION_PROBE_LABEL: &str = "__position_probe";
/// If mpv never sends `playback-restart` for a seek (for example a paused
/// keyframe seek that produces no visible restart), release the waiting seek
/// after this long so trimming cannot stall.
const SEEK_STALL_TIMEOUT: Duration = Duration::from_millis(300);
const HWDEC_DIRECT: &str = "d3d11va,auto-safe";
const HWDEC_FILTER_COPY: &str = "d3d11va-copy,auto-copy";

/// Properties observed through mpv's JSON IPC. They drive `Snapshot` and the
/// event stream. `track-list`, `video-params` and `video-dec-params` are
/// maps/arrays, not scalars.
const OBSERVED_PROPERTIES: &[&str] = &[
    "time-pos",
    "duration",
    "pause",
    "speed",
    "volume",
    "aid",
    "vid",
    "sid",
    "track-list",
    "path",
    "media-title",
    "width",
    "height",
    "container-fps",
    "video-params",
    "video-dec-params",
    "video-codec",
    "video-format",
    "audio-codec",
    "audio-codec-name",
    "hwdec-current",
    "current-vo",
    "current-gpu-context",
    "current-ao",
    "eof-reached",
    "paused-for-cache",
    "idle-active",
    "frame-drop-count",
    "decoder-frame-drop-count",
    "vo-delayed-frame-count",
    "estimated-vf-fps",
    "demuxer-cache-duration",
    "cache-speed",
];

/// Initial state applied atomically by mpv while opening a source.
///
/// The values are passed through the fourth argument of mpv's `loadfile`
/// command, so source transitions do not need a follow-up seek, pause or speed
/// request.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadRequest {
    pub path: PathBuf,
    /// Absolute source time in seconds.
    pub start_seconds: f64,
    pub paused: bool,
    /// Playback speed in `0.05..=16.0`.
    pub speed: f64,
    /// When true, `path` is a raw mpv URL such as `av://lavfi:...` rather than
    /// a filesystem path. It is passed to mpv verbatim: no existence check and
    /// no `std::path::absolute`, which would corrupt the URL.
    pub raw_url: bool,
}

impl LoadRequest {
    pub fn new(path: impl Into<PathBuf>, start_seconds: f64, paused: bool, speed: f64) -> Self {
        Self {
            path: path.into(),
            start_seconds,
            paused,
            speed,
            raw_url: false,
        }
    }

    /// A load of a raw mpv URL (for example an `av://lavfi:` generator).
    pub fn from_url(url: impl Into<PathBuf>, start_seconds: f64, paused: bool, speed: f64) -> Self {
        Self {
            path: url.into(),
            start_seconds,
            paused,
            speed,
            raw_url: true,
        }
    }
}

/// A named libavfilter graph applied to the decoded video stream.
///
/// mpv may insert a hardware download for CPU-only filters such as
/// `boxblur`. Acceptance of the graph does not establish zero-copy playback.
#[derive(Clone, Debug, PartialEq)]
pub struct VideoFilter {
    /// Stable mpv filter label, without the leading `@` or trailing `:`.
    pub label: String,
    /// The filter expression inside `lavfi=[...]`.
    pub graph: String,
}

impl VideoFilter {
    pub fn new(label: impl Into<String>, graph: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            graph: graph.into(),
        }
    }
}

/// An ASS event list rendered by mpv on the video surface.
#[derive(Clone, Debug, PartialEq)]
pub struct AssOverlay {
    /// Unique identifier within this IPC client.
    pub id: i64,
    /// Newline-separated ASS dialogue text, without `Dialogue:` prefixes.
    pub data: String,
    pub res_x: u32,
    pub res_y: u32,
    pub z: i32,
}

impl AssOverlay {
    pub fn new(id: i64, data: impl Into<String>, res_x: u32, res_y: u32) -> Self {
        Self {
            id,
            data: data.into(),
            res_x,
            res_y,
            z: 0,
        }
    }
}

/// Commands accepted by a player. Units are the ones mpv itself uses.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Replace the current file and start loading it. The path must exist.
    Load(PathBuf),
    /// Seek to an absolute position in seconds. A negative value is clamped to
    /// zero. Seeking is frame exact.
    Seek(f64),
    /// Seek to the keyframe at or before an absolute position in seconds.
    ///
    /// Cheaper than [`Command::Seek`] because mpv does not have to decode from
    /// the keyframe to the exact target. The editor uses it while a trim handle
    /// is dragged and follows up with one exact [`Command::Seek`] on release.
    /// Like `Seek`, only the newest target is kept and a new seek is not
    /// written until mpv has restarted playback for the previous one.
    SeekKeyframes(f64),
    /// Set the paused state. `true` pauses, `false` resumes.
    Pause(bool),
    /// Step whole frames. Positive values step forward, negative values step
    /// backward. Zero is a no-op.
    Step(i8),
    /// Playback speed multiplier in `0.05..=16.0`.
    Speed(f64),
    /// Volume in percent in `0.0..=100.0`. Use `volume_percent_from_fraction`
    /// for a UI slider expressed as `0.0..=1.0`.
    Volume(f64),
    /// Select an mpv audio track ID. Negative values disable audio (`aid=no`).
    AudioTrack(i64),
    /// Replace the current file and apply start, pause and speed in one
    /// `loadfile` command.
    LoadWith(LoadRequest),
    /// Add or replace a named lavfi video filter. Reusing a label replaces the
    /// previous graph without disturbing other filters. Rapid replacements on
    /// the same label are coalesced to the newest pending graph. CPU-only
    /// graphs can leave mpv's zero-copy hardware path.
    SetVideoFilter(VideoFilter),
    /// Remove a named video filter. Missing labels are ignored.
    ClearVideoFilter(String),
    /// Add or replace an ASS OSD overlay. Rapid replacements on the same ID are
    /// coalesced to the newest pending value; other overlay IDs are independent.
    SetAssOverlay(AssOverlay),
    /// Remove an ASS OSD overlay.
    ClearAssOverlay(i64),
    /// Replace the audio-only `lavfi-complex` graph. `None` clears it.
    /// Changing the graph also changes track selection for its `aidN` labels.
    SetAudioGraph(Option<String>),
    /// Set mpv's clockwise display rotation. Allowed values are `no`, `0`,
    /// `90`, `180` and `270`; `no` also suppresses container metadata rotation.
    SetVideoRotation(String),
    /// Declare whether a CPU video filter is active. With hardware requested,
    /// this switches between direct `d3d11va,auto-safe` and copy-back
    /// `d3d11va-copy,auto-copy`; software mode is unchanged. Enter copy-back
    /// and wait for [`Player::cpu_filter_decode_ready`] before installing the
    /// CPU filter. Remove the filter before restoring direct mode.
    SetHardwareDecodeForFilters(bool),
    /// Write the current video frame to `path` as PNG. `video_only` drops
    /// subtitles, OSD and selection chrome. The editor uses this to freeze a
    /// clean frame while a blur region is dragged.
    ScreenshotToFile { path: PathBuf, video_only: bool },
}

/// Convert a normalized UI volume to the percent value used by `Command::Volume`.
pub fn volume_percent_from_fraction(fraction: f64) -> f64 {
    if !fraction.is_finite() {
        return 0.0;
    }
    (fraction.clamp(0.0, 1.0) * 100.0).clamp(0.0, 100.0)
}

/// Notifications produced by `Player::poll` and `Player::recv_timeout`.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// The IPC thread pair is running. Emitted once by `Player::start`.
    Ready {
        pid: u32,
    },
    /// A file is being opened or stopped.
    Loading(bool),
    /// A file finished loading. The payload can be incomplete because mpv emits
    /// metadata properties just after this event; `Snapshot::media` and later
    /// `MediaInfo` events are authoritative.
    Loaded(MediaInfo),
    /// Duration, dimensions, codecs, title or path changed.
    MediaInfo(MediaInfo),
    /// Current playback position in seconds. Only the newest undelivered
    /// position is retained.
    Position(f64),
    Paused(bool),
    Speed(f64),
    Volume(f64),
    /// The track list changed. Includes video, audio and subtitle tracks.
    Tracks(Vec<Track>),
    /// The selected audio track changed. `-1` means audio is disabled.
    AudioTrack(i64),
    Buffering(bool),
    Diagnostics(Diagnostics),
    /// Playback reached the end of the file. `keep-open` keeps the last frame.
    EndOfFile,
    /// A command was rejected, decoding failed, or the IPC pipe failed.
    Error(String),
    /// The mpv child exited. This is the terminal event.
    Exited(Option<i32>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
    Subtitle,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    pub id: i64,
    pub kind: TrackKind,
    pub title: Option<String>,
    pub language: Option<String>,
    pub codec: Option<String>,
    pub codec_description: Option<String>,
    pub selected: bool,
    pub default: bool,
    pub external: bool,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<f64>,
    pub channels: Option<u32>,
    pub sample_rate: Option<u32>,
}

/// Geometry reported by one of mpv's video parameter maps.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoGeometry {
    /// Decoded width before aspect correction.
    pub width: Option<u32>,
    /// Decoded height before aspect correction.
    pub height: Option<u32>,
    /// Width after display aspect correction.
    pub display_width: Option<u32>,
    /// Height after display aspect correction.
    pub display_height: Option<u32>,
    pub crop_x: Option<i32>,
    pub crop_y: Option<i32>,
    pub crop_width: Option<u32>,
    pub crop_height: Option<u32>,
    /// Display aspect ratio.
    pub display_aspect_ratio: Option<f64>,
    /// Pixel aspect ratio.
    pub pixel_aspect_ratio: Option<f64>,
    /// Storage aspect ratio.
    pub storage_aspect_ratio: Option<f64>,
    /// Clockwise rotation intended for display, in degrees.
    pub rotation: Option<i32>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaInfo {
    pub path: Option<PathBuf>,
    pub title: Option<String>,
    pub duration: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<f64>,
    pub video_codec: Option<String>,
    pub video_format: Option<String>,
    pub audio_codec: Option<String>,
    pub audio_format: Option<String>,
    /// Decoder parameters with no mpv overrides applied.
    pub coded_geometry: VideoGeometry,
    /// Display parameters after mpv overrides.
    pub display_geometry: VideoGeometry,
    pub tracks: Vec<Track>,
}

/// Runtime decoder and renderer facts, not assumptions made from the options.
#[derive(Clone, Debug, PartialEq)]
pub struct Diagnostics {
    pub hardware_requested: bool,
    pub preferred_decoder: String,
    /// `hwdec-current`; `None` before a file is active, `Some("no")` for software.
    pub active_decoder: Option<String>,
    /// `current-vo`.
    pub video_output: Option<String>,
    /// `current-gpu-context`.
    pub gpu_context: Option<String>,
    pub audio_output: Option<String>,
    pub pixel_format: Option<String>,
    pub hardware_pixel_format: Option<String>,
    pub dropped_frames: u64,
    pub decoder_dropped_frames: u64,
    /// `vo-delayed-frame-count`: frames the VO scheduled late because the
    /// renderer could not keep up.
    pub delayed_frames: u64,
    /// `estimated-vf-fps`: decoded/rendered frame rate as measured by mpv.
    pub estimated_fps: Option<f64>,
}

impl Default for Diagnostics {
    fn default() -> Self {
        Self {
            hardware_requested: false,
            preferred_decoder: "software".into(),
            active_decoder: None,
            video_output: None,
            gpu_context: None,
            audio_output: None,
            pixel_format: None,
            hardware_pixel_format: None,
            dropped_frames: 0,
            decoder_dropped_frames: 0,
            delayed_frames: 0,
            estimated_fps: None,
        }
    }
}

impl Diagnostics {
    pub fn hardware_active(&self) -> bool {
        self.active_decoder
            .as_deref()
            .is_some_and(|decoder| !decoder.is_empty() && decoder != "no")
    }

    pub fn decoder_label(&self) -> String {
        match self.active_decoder.as_deref() {
            Some("no") => "software".into(),
            Some(decoder) if !decoder.is_empty() => format!("{decoder} (hardware)"),
            _ if self.hardware_requested => "hardware requested, decoder inactive".into(),
            _ => "software".into(),
        }
    }

    pub fn renderer_label(&self) -> String {
        match (self.video_output.as_deref(), self.gpu_context.as_deref()) {
            (Some(output), Some(context)) => format!("{output} ({context})"),
            (Some(output), None) => output.into(),
            _ => "renderer inactive".into(),
        }
    }
}

/// A consistent view of the player. Read it every UI frame if event payloads
/// are not enough; it is updated by the IPC reader thread.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub media: MediaInfo,
    pub position: Option<f64>,
    pub paused: bool,
    pub speed: f64,
    pub volume: f64,
    pub selected_audio: Option<i64>,
    pub selected_video: Option<i64>,
    pub selected_subtitle: Option<i64>,
    pub buffering: bool,
    pub eof: bool,
    pub idle: bool,
    pub loading: bool,
    pub buffered_seconds: Option<f64>,
    pub cache_speed: Option<f64>,
    pub diagnostics: Diagnostics,
}

/// Health counters for the two IPC threads. Useful in diagnostics when a
/// command is accepted but no reply arrives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IpcStats {
    pub reader_alive: bool,
    pub writer_alive: bool,
    pub reader_lines: u64,
    pub writer_writes: u64,
    pub outbox_depth: usize,
    pub pending_commands: usize,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            media: MediaInfo::default(),
            position: None,
            paused: false,
            speed: 1.0,
            volume: 100.0,
            selected_audio: None,
            selected_video: None,
            selected_subtitle: None,
            buffering: false,
            eof: false,
            idle: true,
            loading: false,
            buffered_seconds: None,
            cache_speed: None,
            diagnostics: Diagnostics::default(),
        }
    }
}

/// One embedded mpv child. The player is `Send`; calls may be made from one
/// controlling thread while the UI reads snapshots.
pub struct Player {
    shared: Arc<Shared>,
    child: Mutex<Child>,
    job: Option<job::JobHandle>,
    reader: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<()>>,
    pid: u32,
    hardware: bool,
    filter_decode: Mutex<FilterDecodeMode>,
    exited: AtomicBool,
    started: Instant,
}

impl Player {
    /// Start mpv embedded in `host`. `host` is the HWND of a child preview
    /// surface (see `native::VideoHost::handle`). `hardware` selects D3D11VA
    /// decoding; software decoding remains available when the format or GPU is
    /// unsupported. For an embedded window mpv deliberately ignores
    /// `input-cursor-passthrough`; keeping the host disabled is the Win32
    /// mechanism that prevents the video child from taking mouse or key input.
    pub fn start(exe: &Path, host: isize, hardware: bool) -> Result<Self> {
        Self::start_with_cancel(exe, host, hardware, None)
    }

    /// Start mpv with cooperative cancellation while waiting for its IPC pipe.
    /// The process tree and stderr reader are cleaned up if cancellation wins.
    pub fn start_cancellable(
        exe: &Path,
        host: isize,
        hardware: bool,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        Self::start_with_cancel(exe, host, hardware, Some(cancel))
    }

    fn start_with_cancel(
        exe: &Path,
        host: isize,
        hardware: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<Self> {
        #[cfg(not(windows))]
        bail!("Clip Studio playback requires Windows");

        ensure!(!startup_cancelled(cancel), "player startup cancelled");
        ensure!(exe.is_file(), "mpv executable not found: {}", exe.display());
        ensure!(host != 0, "a valid preview window handle is required");

        let pipe_path = unique_pipe_path();
        let mut process = media_command(exe);
        process
            .arg("--no-config")
            .arg("--load-scripts=no")
            .arg("--no-osc")
            .arg("--osd-level=0")
            .arg("--no-input-default-bindings")
            .arg("--input-vo-keyboard=no")
            .arg("--no-input-terminal")
            .arg("--terminal=no")
            .arg("--msg-level=all=warn")
            .arg("--idle=yes")
            .arg("--keep-open=yes")
            .arg("--force-window=immediate")
            .arg("--vo=gpu-next")
            .arg("--gpu-context=d3d11")
            .arg(if hardware {
                format!("--hwdec={HWDEC_DIRECT}")
            } else {
                "--hwdec=no".to_owned()
            })
            .arg("--hwdec-software-fallback=yes")
            .arg("--volume=100")
            .arg("--volume-max=100")
            .arg("--audio-client-name=NoiseToggle Clip Studio")
            // Clip speed is applied through mpv's own `speed` property, so the
            // voice/music pitch must be corrected explicitly rather than
            // relying on whichever scaletempo default a future mpv build picks.
            .arg("--audio-pitch-correction=yes")
            .arg("--save-position-on-quit=no")
            .arg("--sub-auto=no")
            .arg("--sid=no")
            // Frame capture for the interactive blur preview. PNG with
            // compression disabled keeps the one-off capture near the render
            // cost; 8-bit output avoids a 16-bit decode of every frame.
            .arg("--screenshot-format=png")
            .arg("--screenshot-png-compression=0")
            .arg("--screenshot-high-bit-depth=no")
            .arg("--screenshot-sw=no")
            .arg("--audio-file-auto=no")
            .arg("--drag-and-drop=no")
            .arg("--input-builtin-drag-and-drop=no")
            .arg("--window-dragging=no")
            .arg("--cursor-autohide=no")
            .arg("--input-cursor=no")
            .arg("--demuxer-max-bytes=160MiB")
            .arg("--demuxer-max-back-bytes=32MiB")
            // mpv's `--cache=auto` keeps only about one second read ahead for
            // local files. On slower disks (the Medal library often lives on a
            // spinning HDD) that margin is not enough to ride out short I/O
            // stalls, and the video output misses its frame deadlines even
            // though mpv reports no drops. A bounded forward cache keeps
            // playback smooth without loading the file into memory.
            .arg("--cache=yes")
            .arg("--cache-secs=30")
            .arg("--cache-pause-initial=no")
            .arg(format!("--wid={}", host as usize))
            .arg(format!("--input-ipc-server={pipe_path}"));
        // QA-only hook: an automated GUI harness can append extra mpv arguments
        // through `NOISETOGGLE_QA_MPV_ARGS` to capture the real audio output
        // (`--ao=pcm --ao-pcm-file=<path>`) or to inspect the player. The
        // variable is empty in normal use, so shipping behaviour is unchanged.
        for extra in qa_mpv_args() {
            process.arg(extra);
        }
        process
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let child = process
            .spawn()
            .with_context(|| format!("Start mpv from {}", exe.display()))?;
        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
        let mut startup = Startup {
            child: Some(child),
            job: None,
            stderr: None,
        };

        let stderr_pipe = startup
            .child
            .as_mut()
            .and_then(|child| child.stderr.take())
            .context("Capture mpv diagnostics")?;
        let tail = stderr_tail.clone();
        startup.stderr = Some(
            thread::Builder::new()
                .name("clip-mpv-stderr".into())
                .spawn(move || stderr_loop(stderr_pipe, tail))
                .context("Start mpv diagnostics reader")?,
        );

        let pid = startup.child.as_ref().expect("mpv child present").id();
        match job::JobHandle::create_and_assign(startup.child.as_ref().expect("mpv child present"))
        {
            Ok(job) => startup.job = Some(job),
            Err(error) => note(
                &stderr_tail,
                format!("lifecycle: mpv job object unavailable: {error}"),
            ),
        }

        let pipe_file = connect_pipe(&pipe_path, &mut startup, &stderr_tail, cancel)?;
        match job::pipe_server_pid(&pipe_file) {
            Ok(server) if server != pid => bail!("mpv IPC pipe belongs to another process"),
            Ok(_) => {}
            Err(error) => note(
                &stderr_tail,
                format!("lifecycle: could not verify mpv pipe owner: {error}"),
            ),
        }

        let shared = Arc::new(Shared::new(
            hardware,
            stderr_tail.clone(),
            OBSERVED_PROPERTIES.len() as u64 + 1,
        ));
        let mut pipe_write = pipe_file;
        for (index, name) in OBSERVED_PROPERTIES.iter().enumerate() {
            let id = index as u64 + 1;
            lock(&shared.pending).add(id, format!("observe {name}"));
            let request = json!({
                "command": ["observe_property", id, name],
                "request_id": id,
            });
            write_json_line(&mut pipe_write, &request)
                .context("Initialize mpv property observation")?;
        }
        let reader_file = pipe_write
            .try_clone()
            .context("Duplicate the mpv IPC handle")?;

        let child = startup.child.take().expect("mpv child present");
        let job = startup.job.take();
        let stderr_reader = startup.stderr.take();
        let mut player = Self {
            shared: shared.clone(),
            child: Mutex::new(child),
            job,
            reader: None,
            writer: None,
            stderr_reader,
            pid,
            hardware,
            filter_decode: Mutex::new(FilterDecodeMode::Direct),
            exited: AtomicBool::new(false),
            started: Instant::now(),
        };
        player.spawn_ipc_threads(reader_file, pipe_write)?;
        shared.push(Event::Ready { pid });
        Ok(player)
    }

    /// Enqueue a command. The queue is bounded; a full queue is reported as an
    /// error so the caller can retry on the next frame.
    pub fn send(&self, command: Command) -> Result<()> {
        ensure!(
            !self.shared.stopping.load(Ordering::SeqCst),
            "player is stopping"
        );
        ensure!(!self.exited.load(Ordering::SeqCst), "mpv has exited");
        match &command {
            Command::Load(path) => {
                let mut item = encode_load(path, None, 0)?;
                let generation = self.begin_position_change();
                item.position_generation = Some(generation);
                let absolute = absolute_media_path(path);
                lock(&self.shared.load_pending).replace(PendingLoad {
                    seek: None,
                    position_generation: generation,
                    playlist_entry_id: None,
                });
                self.reset_for_load(absolute, None);
                self.shared.reset_seek_gate();
                if let Err(error) = self.shared.enqueue(vec![item]) {
                    lock(&self.shared.load_pending).take();
                    lock(&self.shared.snapshot).loading = false;
                    lock(&self.shared.position_gate).settle(generation);
                    return Err(error);
                }
                lock(&self.shared.active_playlist_entry).take();
            }
            Command::LoadWith(request) => {
                let mut item = encode_load(&request.path, Some(request), 0)?;
                let generation = self.begin_position_change();
                item.position_generation = Some(generation);
                let absolute = if request.raw_url {
                    request.path.clone()
                } else {
                    absolute_media_path(&request.path)
                };
                lock(&self.shared.load_pending).replace(PendingLoad {
                    seek: None,
                    position_generation: generation,
                    playlist_entry_id: None,
                });
                self.reset_for_load(
                    absolute,
                    Some((request.start_seconds, request.paused, request.speed)),
                );
                self.shared.reset_seek_gate();
                if let Err(error) = self.shared.enqueue(vec![item]) {
                    lock(&self.shared.load_pending).take();
                    lock(&self.shared.snapshot).loading = false;
                    lock(&self.shared.position_gate).settle(generation);
                    return Err(error);
                }
                lock(&self.shared.active_playlist_entry).take();
            }
            Command::Seek(seconds) => self.request_seek(*seconds, SeekMode::Exact)?,
            Command::SeekKeyframes(seconds) => self.request_seek(*seconds, SeekMode::Keyframes)?,
            Command::Step(_) => {
                let mut items = encode_command(&command)?;
                if !items.is_empty() {
                    let generation = self.begin_position_change();
                    for item in &mut items {
                        item.position_generation = Some(generation);
                    }
                    // mpv does not always emit `time-pos` after a paused frame
                    // step. A direct property read makes the playhead advance.
                    items.push(Outbound::position_probe(Some(generation)));
                    if let Err(error) = self.shared.enqueue(items) {
                        lock(&self.shared.position_gate).settle(generation);
                        return Err(error);
                    }
                } else {
                    self.shared.enqueue(items)?;
                }
            }
            Command::SetHardwareDecodeForFilters(cpu_filter_present) => {
                let mut current = lock(&self.filter_decode);
                if let Some(desired) =
                    hardware_decode_transition(self.hardware, *current, *cpu_filter_present)
                {
                    let item = encode_command(&command)?
                        .into_iter()
                        .next()
                        .expect("hardware decode command present");
                    self.shared.enqueue(vec![item])?;
                    *current = desired;
                }
            }
            _ => self.shared.enqueue(encode_command(&command)?)?,
        }
        Ok(())
    }

    /// Queue a seek with latest-wins coalescing.
    ///
    /// While a seek is outstanding the newest target waits in the seek gate
    /// ([`Shared::seek_gate`]) and is released when mpv restarts playback for
    /// the previous seek. This keeps a pointer-rate trim scrub from writing a
    /// re-decode seek on every UI frame.
    fn request_seek(&self, seconds: f64, mode: SeekMode) -> Result<()> {
        self.shared.seek_requests.fetch_add(1, Ordering::Relaxed);
        if let Some(load) = lock(&self.shared.load_pending).as_mut() {
            load.seek = Some(seconds.max(0.0));
            return Ok(());
        }
        let mut seek = encode_seek(seconds, mode, 0)?;
        let generation = self.begin_position_change();
        seek.position_generation = Some(generation);
        if let Err(error) = self
            .shared
            .enqueue_latest_seek(seek, Outbound::position_probe(Some(generation)))
        {
            lock(&self.shared.position_gate).settle(generation);
            return Err(error);
        }
        Ok(())
    }

    fn begin_position_change(&self) -> u64 {
        self.shared.discard_queued_positions();
        lock(&self.shared.position_gate).begin()
    }

    fn reset_for_load(&self, path: PathBuf, initial: Option<(f64, bool, f64)>) {
        self.shared.ended.store(false, Ordering::SeqCst);
        let mut snapshot = lock(&self.shared.snapshot);
        snapshot.media = MediaInfo {
            path: Some(path),
            ..MediaInfo::default()
        };
        snapshot.position = initial.map(|(start, _, _)| start);
        if let Some((_, paused, speed)) = initial {
            snapshot.paused = paused;
            snapshot.speed = speed;
        }
        snapshot.loading = true;
        snapshot.eof = false;
        snapshot.buffering = false;
        snapshot.buffered_seconds = None;
        snapshot.cache_speed = None;
        snapshot.selected_audio = None;
        snapshot.selected_video = None;
        snapshot.selected_subtitle = None;
        snapshot.diagnostics.pixel_format = None;
        snapshot.diagnostics.hardware_pixel_format = None;
        snapshot.diagnostics.dropped_frames = 0;
        snapshot.diagnostics.decoder_dropped_frames = 0;
    }

    /// Return the next queued event without blocking.
    pub fn poll(&self) -> Option<Event> {
        self.refresh_exit();
        self.shared.release_stalled_seek();
        self.shared.take_event()
    }

    /// Wait up to `timeout` for an event. Child liveness is checked every 100 ms
    /// so an exit wakes the waiter even when mpv produced no final event.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<Event> {
        let deadline = Instant::now() + timeout;
        loop {
            self.refresh_exit();
            self.shared.release_stalled_seek();
            if let Some(event) = self.shared.take_event() {
                return Some(event);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let wait = (deadline - now).min(Duration::from_millis(100));
            self.shared.wait_event(wait);
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        lock(&self.shared.snapshot).clone()
    }

    pub fn diagnostics(&self) -> Diagnostics {
        lock(&self.shared.snapshot).diagnostics.clone()
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn hardware_requested(&self) -> bool {
        self.hardware
    }

    /// Synchronize decoder mode with the CPU-filter part of the effect chain.
    ///
    /// Pass `true` immediately after installing any CPU lavfi video filter and
    /// `false` immediately after removing the last one. The command is a no-op
    /// in software mode or when the requested mode is already active.
    pub fn set_hardware_decode_for_filters(&self, cpu_video_filter_present: bool) -> Result<()> {
        self.send(Command::SetHardwareDecodeForFilters(
            cpu_video_filter_present,
        ))
    }

    /// Whether mpv currently reports copy-back decode and can expose frames to
    /// a CPU lavfi filter. Poll this before installing the first CPU VF.
    pub fn cpu_filter_decode_ready(&self) -> bool {
        lock(&self.shared.snapshot)
            .diagnostics
            .active_decoder
            .as_deref()
            .is_some_and(|decoder| decoder.starts_with("d3d11va-copy"))
    }

    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    pub fn is_running(&self) -> bool {
        self.refresh_exit();
        !self.exited.load(Ordering::SeqCst)
    }

    /// Commands written to mpv per label since startup. Useful for spotting a
    /// command that is re-sent every UI frame during playback.
    pub fn command_counts(&self) -> HashMap<String, u64> {
        lock(&self.shared.commands).clone()
    }

    /// Number of seek targets deferred behind an in-flight seek. Diagnostic
    /// only; a trim scrub raises this instead of writing every target.
    pub fn seek_coalesced(&self) -> u64 {
        self.shared.seek_coalesced()
    }

    pub fn ipc_stats(&self) -> IpcStats {
        IpcStats {
            reader_alive: self.shared.reader_alive.load(Ordering::SeqCst),
            writer_alive: self.shared.writer_alive.load(Ordering::SeqCst),
            reader_lines: self.shared.reader_lines.load(Ordering::Relaxed),
            writer_writes: self.shared.writer_writes.load(Ordering::Relaxed),
            outbox_depth: lock(&self.shared.outbox).queue.len(),
            pending_commands: lock(&self.shared.pending).labels.len(),
        }
    }

    /// Diagnostic seek accounting: (app requests, seeks written, loads written).
    pub fn seek_stats(&self) -> (u64, u64, u64) {
        (
            self.shared.seek_requests.load(Ordering::Relaxed),
            self.shared.seek_writes.load(Ordering::Relaxed),
            self.shared.load_writes.load(Ordering::Relaxed),
        )
    }

    /// True while a seek is outstanding in mpv or waiting behind it. Preview
    /// analysis uses this to step aside instead of competing for the disk.
    pub fn seek_busy(&self) -> bool {
        let gate_busy = {
            let gate = lock(&self.shared.seek_gate);
            gate.in_flight || gate.pending.is_some()
        };
        if gate_busy {
            return true;
        }
        // Never hold `seek_gate` while taking `outbox`: the writer takes
        // `outbox` first and then `seek_gate`.
        lock(&self.shared.outbox)
            .queue
            .iter()
            .any(|item| item.kind == OutboundKind::Seek)
    }

    /// Most recent mpv stderr lines, oldest first. Bounded to 64 lines of at
    /// most 500 characters each.
    pub fn recent_stderr(&self, max_lines: usize) -> Vec<String> {
        let tail = lock(&self.shared.stderr);
        tail.iter().rev().take(max_lines).rev().cloned().collect()
    }

    fn spawn_ipc_threads(&mut self, reader_file: File, writer_file: File) -> Result<()> {
        let reader_shared = self.shared.clone();
        self.shared.reader_alive.store(true, Ordering::SeqCst);
        self.reader = Some(
            thread::Builder::new()
                .name("clip-mpv-reader".into())
                .spawn(move || reader_loop(reader_shared, reader_file))
                .inspect_err(|_| self.shared.reader_alive.store(false, Ordering::SeqCst))
                .context("Start mpv IPC reader")?,
        );
        let writer_shared = self.shared.clone();
        self.shared.writer_alive.store(true, Ordering::SeqCst);
        self.writer = Some(
            thread::Builder::new()
                .name("clip-mpv-writer".into())
                .spawn(move || writer_loop(writer_shared, writer_file))
                .inspect_err(|_| self.shared.writer_alive.store(false, Ordering::SeqCst))
                .context("Start mpv IPC writer")?,
        );
        Ok(())
    }

    fn refresh_exit(&self) {
        if self.exited.load(Ordering::SeqCst) {
            return;
        }
        let kill = self.shared.pipe_broken.load(Ordering::SeqCst)
            && !self.shared.stopping.load(Ordering::SeqCst);
        let mut child = lock(&self.child);
        if kill {
            let _ = child.kill();
        }
        if let Ok(Some(status)) = child.try_wait() {
            drop(child);
            if !self.exited.swap(true, Ordering::SeqCst) {
                self.shared.push(Event::Exited(status.code()));
                self.shared.close_events();
            }
        }
    }

    fn request_quit(&self) {
        let mut outbox = lock(&self.shared.outbox);
        if outbox.closed {
            return;
        }
        outbox.queue.clear();
        outbox
            .queue
            .push_back(Outbound::new("quit", vec![json!("quit")]));
        drop(outbox);
        self.shared.outbox_signal.notify_one();
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::SeqCst);
        self.request_quit();
        let deadline = Instant::now() + GRACEFUL_EXIT;
        loop {
            let mut child = lock(&self.child);
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    drop(child);
                    thread::sleep(Duration::from_millis(20));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
        self.job.take();
        self.shared.close_outbox();
        self.shared.close_events();
        if let Some(handle) = self.writer.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_reader.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

struct Startup {
    child: Option<Child>,
    job: Option<job::JobHandle>,
    stderr: Option<JoinHandle<()>>,
}

impl Drop for Startup {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.job.take();
        if let Some(handle) = self.stderr.take() {
            let _ = handle.join();
        }
    }
}

fn connect_pipe(
    path: &str,
    startup: &mut Startup,
    stderr: &Mutex<VecDeque<String>>,
    cancel: Option<&AtomicBool>,
) -> Result<File> {
    let deadline = Instant::now() + PIPE_CONNECT_TIMEOUT;
    loop {
        if startup_cancelled(cancel) {
            bail!("player startup cancelled");
        }
        match OpenOptions::new().read(true).write(true).open(path) {
            Ok(file) => return Ok(file),
            Err(error) => {
                let child = startup.child.as_mut().expect("mpv child present");
                if let Ok(Some(status)) = child.try_wait() {
                    thread::sleep(Duration::from_millis(80));
                    let tail = stderr_text(stderr, 8);
                    bail!(
                        "mpv exited before opening its IPC pipe ({status}){}",
                        tail_suffix(&tail)
                    );
                }
                if Instant::now() >= deadline {
                    let tail = stderr_text(stderr, 8);
                    bail!(
                        "mpv did not open its IPC pipe in time{} ({error})",
                        tail_suffix(&tail)
                    );
                }
                thread::sleep(PIPE_RETRY_DELAY);
            }
        }
    }
}

fn startup_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|cancel| cancel.load(Ordering::SeqCst))
}

fn unique_pipe_path() -> String {
    let first = Uuid::new_v4().simple();
    let second = Uuid::new_v4().simple();
    format!(r"\\.\pipe\noisetoggle-clip-{first}{second}")
}

/// Extra mpv arguments supplied by an automated QA harness.
///
/// `NOISETOGGLE_QA_MPV_ARGS` is QA-only: it lets a GUI test make mpv write its
/// real audio output to a file (`--ao=pcm`, `--ao-pcm-file=...`) or inspect the
/// player, so a preview can be compared with the decoded sources. It is unset
/// in normal use, so shipping behaviour is unchanged. A variable containing a
/// line break is split one argument per line (which keeps Windows paths with
/// spaces intact); otherwise it is split on whitespace.
fn qa_mpv_args() -> Vec<String> {
    let Some(raw) = std::env::var_os("NOISETOGGLE_QA_MPV_ARGS") else {
        return Vec::new();
    };
    split_qa_mpv_args(&raw.to_string_lossy())
}

fn split_qa_mpv_args(raw: &str) -> Vec<String> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    if raw.contains('\n') || raw.contains('\r') {
        raw.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        raw.split_whitespace().map(str::to_owned).collect()
    }
}

fn absolute_media_path(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn encode_load(path: &Path, initial: Option<&LoadRequest>, generation: u64) -> Result<Outbound> {
    let text = if initial.is_some_and(|request| request.raw_url) {
        // A raw mpv URL is not a filesystem path: pass it through untouched.
        path.to_string_lossy().into_owned()
    } else {
        ensure!(
            path.is_file(),
            "recording does not exist: {}",
            path.display()
        );
        let absolute = absolute_media_path(path);
        absolute.to_string_lossy().into_owned()
    };
    let parts = if let Some(request) = initial {
        validate_start_and_speed(request.start_seconds, request.speed)?;
        vec![
            json!("loadfile"),
            json!(text),
            json!("replace"),
            json!(-1),
            json!({
                "start": format!("{:.9}", request.start_seconds),
                "pause": if request.paused { "yes" } else { "no" },
                "speed": format!("{:.9}", request.speed),
            }),
        ]
    } else {
        vec![json!("loadfile"), json!(text), json!("replace")]
    };
    Ok(Outbound::load("loadfile", parts, generation))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SeekMode {
    Exact,
    Keyframes,
}

impl SeekMode {
    fn flag(self) -> &'static str {
        match self {
            Self::Exact => "absolute+exact",
            Self::Keyframes => "absolute+keyframes",
        }
    }
}

fn encode_seek(seconds: f64, mode: SeekMode, generation: u64) -> Result<Outbound> {
    ensure!(seconds.is_finite(), "seek target must be finite");
    let parts = vec![json!("seek"), json!(seconds.max(0.0)), json!(mode.flag())];
    Ok(match mode {
        SeekMode::Exact => Outbound::seek(parts, generation),
        SeekMode::Keyframes => Outbound::keyframe_seek(parts, generation),
    })
}

fn encode_exact_seek(seconds: f64, generation: u64) -> Result<Outbound> {
    encode_seek(seconds, SeekMode::Exact, generation)
}

fn validate_start_and_speed(start_seconds: f64, speed: f64) -> Result<()> {
    ensure!(
        start_seconds.is_finite() && start_seconds >= 0.0,
        "load start time must be finite and non-negative"
    );
    ensure!(speed.is_finite(), "playback speed must be finite");
    ensure!(
        (0.05..=16.0).contains(&speed),
        "playback speed must be between 0.05 and 16.0"
    );
    Ok(())
}

fn validate_payload(label: &str, value: &str) -> Result<()> {
    ensure!(!value.trim().is_empty(), "{label} cannot be empty");
    ensure!(!value.contains('\0'), "{label} cannot contain NUL");
    ensure!(
        value.len() <= MAX_INJECTED_PAYLOAD,
        "{label} exceeds the {MAX_INJECTED_PAYLOAD}-byte IPC payload limit"
    );
    Ok(())
}

fn validate_filter_label(label: &str) -> Result<()> {
    ensure!(!label.is_empty(), "video filter label cannot be empty");
    ensure!(
        label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')),
        "video filter label must contain only ASCII letters, digits, '_' or '-'"
    );
    Ok(())
}

fn encode_command(command: &Command) -> Result<Vec<Outbound>> {
    let mut items = match command {
        Command::Load(path) => vec![encode_load(path, None, 0)?],
        Command::LoadWith(request) => vec![encode_load(&request.path, Some(request), 0)?],
        Command::Seek(seconds) => {
            vec![encode_exact_seek(*seconds, 0)?]
        }
        Command::SeekKeyframes(seconds) => {
            vec![encode_seek(*seconds, SeekMode::Keyframes, 0)?]
        }
        Command::Pause(paused) => vec![Outbound::new(
            "pause",
            vec![json!("set_property"), json!("pause"), json!(paused)],
        )],
        Command::Step(frames) => {
            let count = i16::from(*frames).unsigned_abs() as usize;
            let name = if *frames >= 0 {
                "frame-step"
            } else {
                "frame-back-step"
            };
            (0..count)
                .map(|_| Outbound::new(name, vec![json!(name)]))
                .collect()
        }
        Command::Speed(speed) => {
            ensure!(speed.is_finite(), "playback speed must be finite");
            ensure!(
                (0.05..=16.0).contains(speed),
                "playback speed must be between 0.05 and 16.0"
            );
            vec![Outbound::new(
                "speed",
                vec![json!("set_property"), json!("speed"), json!(speed)],
            )]
        }
        Command::Volume(volume) => {
            ensure!(volume.is_finite(), "volume must be finite");
            ensure!(
                (0.0..=100.0).contains(volume),
                "volume must be between 0 and 100 percent"
            );
            vec![Outbound::new(
                "volume",
                vec![json!("set_property"), json!("volume"), json!(volume)],
            )]
        }
        Command::AudioTrack(id) => vec![Outbound::new(
            "audio track",
            vec![
                json!("set_property"),
                json!("aid"),
                if *id < 0 { json!("no") } else { json!(id) },
            ],
        )],
        Command::SetVideoFilter(filter) => {
            validate_filter_label(&filter.label)?;
            validate_payload("video filter graph", &filter.graph)?;
            vec![Outbound::new(
                &format!("video filter @{}", filter.label),
                vec![
                    json!("vf"),
                    json!("add"),
                    json!(format!("@{}:lavfi=[{}]", filter.label, filter.graph)),
                ],
            )]
        }
        Command::ClearVideoFilter(label) => {
            validate_filter_label(label)?;
            vec![Outbound::new(
                &format!("video filter @{label}"),
                vec![json!("vf"), json!("remove"), json!(format!("@{label}"))],
            )]
        }
        Command::SetAssOverlay(overlay) => {
            validate_payload("ASS overlay data", &overlay.data)?;
            ensure!(
                overlay.res_x > 0 && overlay.res_y > 0,
                "ASS overlay resolution must be positive"
            );
            // Pinned mpv accepts this true positional form and a named command
            // map. An array containing a map is the form it rejects.
            vec![Outbound::new(
                &format!("ASS overlay {}", overlay.id),
                vec![
                    json!("osd-overlay"),
                    json!(overlay.id),
                    json!("ass-events"),
                    json!(overlay.data),
                    json!(overlay.res_x),
                    json!(overlay.res_y),
                    json!(overlay.z),
                    json!(false),
                    json!(false),
                ],
            )]
        }
        Command::ClearAssOverlay(id) => vec![Outbound::new(
            &format!("ASS overlay {id}"),
            vec![
                json!("osd-overlay"),
                json!(id),
                json!("none"),
                json!(""),
                json!(0),
                json!(720),
                json!(0),
                json!(false),
                json!(false),
            ],
        )],
        Command::SetAudioGraph(graph) => {
            if let Some(graph) = graph {
                validate_payload("audio graph", graph)?;
                ensure!(
                    graph.contains("[ao]"),
                    "audio graph must name its output [ao]"
                );
                ensure!(
                    !graph.contains("[vo]") && !graph.contains("[vid"),
                    "audio graph cannot claim video tracks or the [vo] output"
                );
            }
            vec![Outbound::new(
                "audio graph",
                vec![
                    json!("set_property"),
                    json!("lavfi-complex"),
                    json!(graph.as_deref().unwrap_or_default()),
                ],
            )]
        }
        Command::SetVideoRotation(rotation) => {
            ensure!(
                matches!(rotation.as_str(), "no" | "0" | "90" | "180" | "270"),
                "video rotation must be no, 0, 90, 180 or 270 degrees"
            );
            vec![Outbound::new(
                "video rotation",
                vec![
                    json!("set_property"),
                    json!("video-rotate"),
                    json!(rotation),
                ],
            )]
        }
        Command::SetHardwareDecodeForFilters(cpu_filter_present) => {
            let mode = FilterDecodeMode::from_cpu_filter(*cpu_filter_present).hwdec();
            vec![Outbound::new(
                "hardware decode",
                vec![json!("set_property"), json!("hwdec"), json!(mode)],
            )]
        }
        Command::ScreenshotToFile { path, video_only } => {
            let path = path
                .to_str()
                .context("screenshot path is not valid UTF-8")?;
            ensure!(!path.is_empty(), "screenshot path must not be empty");
            ensure!(!path.contains('\0'), "screenshot path must not contain NUL");
            let mut parts = vec![json!("screenshot-to-file"), json!(path)];
            if *video_only {
                parts.push(json!("video"));
            }
            vec![Outbound::new("screenshot", parts)]
        }
    };
    let latest_render_key = match command {
        Command::SetVideoFilter(filter) => Some(LatestRenderKey::VideoFilter(filter.label.clone())),
        Command::ClearVideoFilter(label) => Some(LatestRenderKey::VideoFilter(label.clone())),
        Command::SetAssOverlay(overlay) => Some(LatestRenderKey::AssOverlay(overlay.id)),
        Command::ClearAssOverlay(id) => Some(LatestRenderKey::AssOverlay(*id)),
        _ => None,
    };
    for item in &mut items {
        item.latest_render_key.clone_from(&latest_render_key);
    }
    Ok(items)
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum LatestRenderKey {
    VideoFilter(String),
    AssOverlay(i64),
}

#[derive(Clone)]
struct Outbound {
    label: String,
    parts: Vec<Value>,
    kind: OutboundKind,
    position_generation: Option<u64>,
    latest_render_key: Option<LatestRenderKey>,
    sequence: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutboundKind {
    Command,
    Load,
    Seek,
    PositionProbe,
}

impl Outbound {
    fn new(label: &str, parts: Vec<Value>) -> Self {
        Self {
            label: label.to_string(),
            parts,
            kind: OutboundKind::Command,
            position_generation: None,
            latest_render_key: None,
            sequence: 0,
        }
    }

    fn load(label: &str, parts: Vec<Value>, position_generation: u64) -> Self {
        Self {
            label: label.to_string(),
            parts,
            kind: OutboundKind::Load,
            position_generation: Some(position_generation),
            latest_render_key: None,
            sequence: 0,
        }
    }

    fn seek(parts: Vec<Value>, position_generation: u64) -> Self {
        Self::named_seek("seek", parts, position_generation)
    }

    fn keyframe_seek(parts: Vec<Value>, position_generation: u64) -> Self {
        Self::named_seek("seek-keyframes", parts, position_generation)
    }

    fn named_seek(label: &str, parts: Vec<Value>, position_generation: u64) -> Self {
        Self {
            label: label.into(),
            parts,
            kind: OutboundKind::Seek,
            position_generation: Some(position_generation),
            latest_render_key: None,
            sequence: 0,
        }
    }

    fn position_probe(position_generation: Option<u64>) -> Self {
        Self::new(
            POSITION_PROBE_LABEL,
            vec![json!("get_property"), json!("time-pos")],
        )
        .tagged(OutboundKind::PositionProbe, position_generation)
    }

    fn tagged(mut self, kind: OutboundKind, position_generation: Option<u64>) -> Self {
        self.kind = kind;
        self.position_generation = position_generation;
        self
    }
}

struct Shared {
    events: Mutex<EventQueue>,
    event_signal: Condvar,
    outbox: Mutex<Outbox>,
    render_gate: Mutex<RenderGate>,
    outbox_signal: Condvar,
    snapshot: Mutex<Snapshot>,
    pending: Mutex<Pending>,
    /// Number of commands written to mpv per label since startup. Diagnostic
    /// only; used by the playback trace to spot per-frame command churn.
    commands: Mutex<HashMap<String, u64>>,
    load_pending: Mutex<Option<PendingLoad>>,
    active_playlist_entry: Mutex<Option<i64>>,
    position_gate: Mutex<PositionGate>,
    seek_gate: Mutex<SeekGate>,
    stderr: Arc<Mutex<VecDeque<String>>>,
    stopping: AtomicBool,
    pipe_broken: AtomicBool,
    fault_reported: AtomicBool,
    ended: AtomicBool,
    next_request: AtomicU64,
    reader_alive: AtomicBool,
    writer_alive: AtomicBool,
    reader_lines: AtomicU64,
    writer_writes: AtomicU64,
    /// Diagnostic seek accounting: app-level seek requests vs. seeks that
    /// actually reached mpv (after latest-wins coalescing).
    seek_requests: AtomicU64,
    seek_writes: AtomicU64,
    load_writes: AtomicU64,
}

impl Shared {
    fn new(hardware: bool, stderr: Arc<Mutex<VecDeque<String>>>, next_request: u64) -> Self {
        let mut snapshot = Snapshot::default();
        snapshot.diagnostics.hardware_requested = hardware;
        snapshot.diagnostics.preferred_decoder = if hardware {
            "d3d11va,auto-safe".into()
        } else {
            "software".into()
        };
        Self {
            events: Mutex::new(EventQueue::default()),
            event_signal: Condvar::new(),
            outbox: Mutex::new(Outbox::default()),
            render_gate: Mutex::new(RenderGate::default()),
            outbox_signal: Condvar::new(),
            snapshot: Mutex::new(snapshot),
            pending: Mutex::new(Pending::default()),
            commands: Mutex::new(HashMap::new()),
            load_pending: Mutex::new(None),
            active_playlist_entry: Mutex::new(None),
            position_gate: Mutex::new(PositionGate::default()),
            seek_gate: Mutex::new(SeekGate::default()),
            stderr,
            stopping: AtomicBool::new(false),
            pipe_broken: AtomicBool::new(false),
            fault_reported: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            next_request: AtomicU64::new(next_request),
            reader_alive: AtomicBool::new(false),
            writer_alive: AtomicBool::new(false),
            reader_lines: AtomicU64::new(0),
            writer_writes: AtomicU64::new(0),
            seek_requests: AtomicU64::new(0),
            seek_writes: AtomicU64::new(0),
            load_writes: AtomicU64::new(0),
        }
    }

    fn enqueue(&self, items: Vec<Outbound>) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let mut outbox = lock(&self.outbox);
        let mut render_gate = lock(&self.render_gate);
        ensure!(!outbox.closed, "player is stopping");

        // A command batch can contain at most one value per latest-value lane.
        // Keep the last occurrence so callers can safely stage several updates
        // in one request without replaying obsolete geometry.
        let mut last_in_batch = HashMap::new();
        for (index, item) in items.iter().enumerate() {
            if let Some(key) = &item.latest_render_key {
                last_in_batch.insert(key.clone(), index);
            }
        }
        let mut items = items
            .into_iter()
            .enumerate()
            .filter(|(index, item)| {
                item.latest_render_key
                    .as_ref()
                    .is_none_or(|key| last_in_batch.get(key) == Some(index))
            })
            .map(|(_, item)| item)
            .collect::<Vec<_>>();
        for item in &mut items {
            outbox.next_sequence = outbox.next_sequence.wrapping_add(1);
            item.sequence = outbox.next_sequence;
        }

        let mut removed = 0;
        let mut added_to_queue = 0;
        let mut staged_new_lanes = 0;
        for item in &items {
            let Some(key) = &item.latest_render_key else {
                added_to_queue += 1;
                continue;
            };
            if render_gate.in_flight.contains_key(key) {
                if !render_gate.latest.contains_key(key) {
                    staged_new_lanes += 1;
                }
                continue;
            }
            removed += outbox
                .queue
                .iter()
                .filter(|queued| queued.latest_render_key.as_ref() == Some(key))
                .count();
            added_to_queue += 1;
        }
        ensure!(
            outbox.queue.len() - removed + added_to_queue <= COMMAND_QUEUE_LIMIT,
            "player command queue is full"
        );
        ensure!(
            render_gate.latest.len() + staged_new_lanes <= RENDER_LATEST_LIMIT,
            "player render-update queue is full"
        );

        for item in items {
            let Some(key) = item.latest_render_key.clone() else {
                outbox.queue.push_back(item);
                continue;
            };
            if render_gate.in_flight.contains_key(&key) {
                render_gate.latest.insert(key, item);
            } else {
                outbox
                    .queue
                    .retain(|queued| queued.latest_render_key.as_ref() != Some(&key));
                outbox.queue.push_back(item);
            }
        }
        drop(render_gate);
        drop(outbox);
        self.outbox_signal.notify_one();
        Ok(())
    }

    /// Replace unwritten seeks after the latest load request and keep at most
    /// one seek outstanding in mpv.
    ///
    /// Earlier seeks that are still in mpv cannot be retracted, so their tagged
    /// position replies are ignored by [`PositionGate`] once a newer request
    /// exists. While a seek is outstanding, only the newest target is retained
    /// in [`SeekGate::pending`]; it is written when mpv restarts playback for
    /// the previous seek. This turns a pointer-rate trim scrub into at most one
    /// in-flight seek plus one queued target instead of a re-decode seek on
    /// every UI frame.
    fn enqueue_latest_seek(&self, seek: Outbound, probe: Outbound) -> Result<()> {
        let mut outbox = lock(&self.outbox);
        ensure!(!outbox.closed, "player is stopping");
        remove_queued_seeks(&mut outbox.queue);

        let mut gate = lock(&self.seek_gate);
        if gate.in_flight && !gate.stalled() {
            gate.pending = Some((seek, probe));
            gate.coalesced = gate.coalesced.saturating_add(1);
            return Ok(());
        }
        gate.in_flight = false;
        gate.in_flight_since = None;
        gate.pending = None;
        drop(gate);
        ensure!(
            outbox.queue.len() + 2 <= COMMAND_QUEUE_LIMIT,
            "player command queue is full"
        );
        push_latest_seek(&mut outbox, seek, probe);
        drop(outbox);
        self.outbox_signal.notify_one();
        Ok(())
    }

    fn reset_seek_gate(&self) {
        *lock(&self.seek_gate) = SeekGate::default();
    }

    /// mpv restarted playback, so the outstanding seek has landed. Write the
    /// newest waiting target, if any.
    fn settle_seek(&self) {
        let pending = {
            let mut gate = lock(&self.seek_gate);
            if !gate.in_flight {
                return;
            }
            gate.in_flight = false;
            gate.in_flight_since = None;
            gate.pending.take()
        };
        if let Some((seek, probe)) = pending {
            let mut outbox = lock(&self.outbox);
            if outbox.closed {
                return;
            }
            remove_queued_seeks(&mut outbox.queue);
            push_latest_seek(&mut outbox, seek, probe);
            drop(outbox);
            self.outbox_signal.notify_one();
        }
    }

    /// Release a waiting seek if mpv never confirms the outstanding one.
    fn release_stalled_seek(&self) {
        let pending = {
            let mut gate = lock(&self.seek_gate);
            if !gate.in_flight || !gate.stalled() {
                return;
            }
            gate.in_flight = false;
            gate.in_flight_since = None;
            gate.pending.take()
        };
        if let Some((seek, probe)) = pending {
            let mut outbox = lock(&self.outbox);
            if outbox.closed {
                return;
            }
            remove_queued_seeks(&mut outbox.queue);
            push_latest_seek(&mut outbox, seek, probe);
            drop(outbox);
            self.outbox_signal.notify_one();
        }
    }

    fn seek_coalesced(&self) -> u64 {
        lock(&self.seek_gate).coalesced
    }

    fn release_render(&self, request_id: u64) {
        let mut outbox = lock(&self.outbox);
        let mut render_gate = lock(&self.render_gate);
        let Some(key) = render_gate.by_request.remove(&request_id) else {
            return;
        };
        render_gate.in_flight.remove(&key);
        if !outbox.closed
            && let Some(item) = render_gate.latest.remove(&key)
        {
            let position = outbox
                .queue
                .iter()
                .position(|queued| queued.sequence > item.sequence)
                .unwrap_or(outbox.queue.len());
            outbox.queue.insert(position, item);
        }
        drop(render_gate);
        drop(outbox);
        self.outbox_signal.notify_one();
    }

    fn discard_queued_positions(&self) {
        lock(&self.events)
            .queue
            .retain(|event| !matches!(event, Event::Position(_)));
    }

    fn push(&self, event: Event) {
        let mut queue = lock(&self.events);
        if queue.closed {
            return;
        }
        if matches!(event, Event::Position(_)) {
            queue
                .queue
                .retain(|queued| !matches!(queued, Event::Position(_)));
        }
        if let Some(back) = queue.queue.back_mut() {
            match (back, &event) {
                (Event::Position(slot), Event::Position(value)) => {
                    *slot = *value;
                    return;
                }
                (Event::MediaInfo(slot), Event::MediaInfo(value)) => {
                    *slot = value.clone();
                    return;
                }
                (Event::Diagnostics(slot), Event::Diagnostics(value)) => {
                    *slot = value.clone();
                    return;
                }
                _ => {}
            }
        }
        if queue.queue.len() >= EVENT_QUEUE_LIMIT {
            if let Some(index) = queue
                .queue
                .iter()
                .position(|event| matches!(event, Event::Position(_)))
            {
                queue.queue.remove(index);
            } else {
                queue.queue.pop_front();
            }
        }
        queue.queue.push_back(event);
        drop(queue);
        self.event_signal.notify_all();
    }

    fn take_event(&self) -> Option<Event> {
        lock(&self.events).queue.pop_front()
    }

    fn wait_event(&self, timeout: Duration) {
        let queue = lock(&self.events);
        if !queue.queue.is_empty() || queue.closed {
            return;
        }
        match self.event_signal.wait_timeout(queue, timeout) {
            Ok(_) => {}
            Err(poisoned) => {
                let _ = poisoned;
            }
        }
    }

    fn close_events(&self) {
        lock(&self.events).closed = true;
        self.event_signal.notify_all();
    }

    fn close_outbox(&self) {
        lock(&self.outbox).closed = true;
        let mut render_gate = lock(&self.render_gate);
        render_gate.in_flight.clear();
        render_gate.by_request.clear();
        render_gate.latest.clear();
        drop(render_gate);
        self.outbox_signal.notify_all();
    }

    fn stderr_text(&self, max_lines: usize) -> String {
        stderr_text(&self.stderr, max_lines)
    }

    fn report_fault(&self, message: String) {
        if !self.fault_reported.swap(true, Ordering::SeqCst) {
            self.push(Event::Error(message));
        }
    }
}

#[derive(Default)]
struct EventQueue {
    queue: VecDeque<Event>,
    closed: bool,
}

#[derive(Default)]
struct Outbox {
    queue: VecDeque<Outbound>,
    closed: bool,
    next_sequence: u64,
}

#[derive(Default)]
struct RenderGate {
    in_flight: HashMap<LatestRenderKey, ()>,
    by_request: HashMap<u64, LatestRenderKey>,
    latest: HashMap<LatestRenderKey, Outbound>,
}

fn next_writer_candidate(queue: &VecDeque<Outbound>, render_gate: &RenderGate) -> Option<usize> {
    queue.iter().enumerate().find_map(|(index, item)| {
        // Preserve FIFO order while skipping only the lane that is already in
        // flight. A preceding rotation or decoder command must therefore stay
        // ahead of both its filter and any independent render lane.
        (!item
            .latest_render_key
            .as_ref()
            .is_some_and(|key| render_gate.in_flight.contains_key(key)))
        .then_some(index)
    })
}

#[derive(Default)]
struct Pending {
    labels: HashMap<u64, PendingRequest>,
    order: VecDeque<u64>,
}

#[derive(Clone, Copy, Debug, Default)]
struct PositionGate {
    latest: u64,
    settled: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum FilterDecodeMode {
    #[default]
    Direct,
    CopyBack,
}

impl FilterDecodeMode {
    fn from_cpu_filter(cpu_filter_present: bool) -> Self {
        if cpu_filter_present {
            Self::CopyBack
        } else {
            Self::Direct
        }
    }

    fn hwdec(self) -> &'static str {
        match self {
            Self::Direct => HWDEC_DIRECT,
            Self::CopyBack => HWDEC_FILTER_COPY,
        }
    }
}

fn hardware_decode_transition(
    hardware_requested: bool,
    current: FilterDecodeMode,
    cpu_filter_present: bool,
) -> Option<FilterDecodeMode> {
    if !hardware_requested {
        return None;
    }
    let desired = FilterDecodeMode::from_cpu_filter(cpu_filter_present);
    (desired != current).then_some(desired)
}

impl PositionGate {
    fn begin(&mut self) -> u64 {
        self.latest = self.latest.wrapping_add(1);
        self.latest
    }

    fn accepts_property(&self) -> bool {
        self.latest == self.settled
    }

    fn settle(&mut self, generation: u64) -> bool {
        if generation == self.latest {
            self.settled = generation;
            true
        } else {
            false
        }
    }
}

/// One seek outstanding in mpv plus the newest target waiting for the
/// corresponding `playback-restart` event.
#[derive(Default)]
struct SeekGate {
    in_flight: bool,
    in_flight_since: Option<Instant>,
    pending: Option<(Outbound, Outbound)>,
    coalesced: u64,
}

impl SeekGate {
    fn stalled(&self) -> bool {
        self.in_flight_since
            .is_some_and(|since| since.elapsed() >= SEEK_STALL_TIMEOUT)
    }
}

/// Drop every unwritten seek and position probe after the last load command.
fn remove_queued_seeks(queue: &mut VecDeque<Outbound>) {
    let load_boundary = queue
        .iter()
        .rposition(|item| item.kind == OutboundKind::Load)
        .map_or(0, |index| index + 1);
    let existing = std::mem::take(queue);
    for (index, item) in existing.into_iter().enumerate() {
        if index >= load_boundary
            && matches!(item.kind, OutboundKind::Seek | OutboundKind::PositionProbe)
        {
            continue;
        }
        queue.push_back(item);
    }
}

fn push_latest_seek(outbox: &mut Outbox, mut seek: Outbound, mut probe: Outbound) {
    outbox.next_sequence = outbox.next_sequence.wrapping_add(1);
    seek.sequence = outbox.next_sequence;
    outbox.next_sequence = outbox.next_sequence.wrapping_add(1);
    probe.sequence = outbox.next_sequence;
    outbox.queue.push_back(seek);
    outbox.queue.push_back(probe);
}

struct PendingLoad {
    seek: Option<f64>,
    position_generation: u64,
    playlist_entry_id: Option<i64>,
}

struct PendingRequest {
    label: String,
    position_generation: Option<u64>,
}

impl Pending {
    fn add(&mut self, id: u64, label: String) {
        self.add_request(
            id,
            PendingRequest {
                label,
                position_generation: None,
            },
        );
    }

    fn add_outbound(&mut self, id: u64, item: &Outbound) {
        self.add_request(
            id,
            PendingRequest {
                label: item.label.clone(),
                position_generation: item.position_generation,
            },
        );
    }

    fn add_request(&mut self, id: u64, request: PendingRequest) {
        if self.order.len() >= PENDING_LIMIT
            && let Some(oldest) = self.order.pop_front()
        {
            self.labels.remove(&oldest);
        }
        self.order.push_back(id);
        self.labels.insert(id, request);
    }

    fn take(&mut self, id: u64) -> Option<PendingRequest> {
        self.labels.remove(&id)
    }
}

fn writer_loop(shared: Arc<Shared>, mut pipe: File) {
    let _alive = AliveGuard(&shared.writer_alive);
    loop {
        let item = {
            let mut outbox = lock(&shared.outbox);
            loop {
                let candidate = {
                    let render_gate = lock(&shared.render_gate);
                    next_writer_candidate(&outbox.queue, &render_gate)
                };
                if let Some(index) = candidate
                    && let Some(item) = outbox.queue.remove(index)
                {
                    if let Some(key) = item.latest_render_key.clone() {
                        lock(&shared.render_gate).in_flight.insert(key, ());
                    }
                    if item.kind == OutboundKind::Seek {
                        // The seek is about to reach mpv. Later targets wait
                        // for the matching `playback-restart`.
                        let mut gate = lock(&shared.seek_gate);
                        gate.in_flight = true;
                        gate.in_flight_since = Some(Instant::now());
                    }
                    break Some(item);
                }
                if outbox.closed {
                    break None;
                }
                outbox = match shared.outbox_signal.wait(outbox) {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
            }
        };
        let Some(item) = item else {
            break;
        };
        let id = shared.next_request.fetch_add(1, Ordering::Relaxed);
        if let Some(key) = item.latest_render_key.clone() {
            let mut render_gate = lock(&shared.render_gate);
            render_gate.by_request.insert(id, key);
        }
        lock(&shared.pending).add_outbound(id, &item);
        let request = json!({"command": item.parts, "request_id": id});
        if let Err(error) = write_json_line(&mut pipe, &request) {
            if !shared.stopping.load(Ordering::SeqCst) {
                shared.pipe_broken.store(true, Ordering::SeqCst);
                shared.report_fault(format!("mpv IPC write failed: {error}"));
            }
            break;
        }
        shared.writer_writes.fetch_add(1, Ordering::Relaxed);
        match item.kind {
            OutboundKind::Seek => shared.seek_writes.fetch_add(1, Ordering::Relaxed),
            OutboundKind::Load => shared.load_writes.fetch_add(1, Ordering::Relaxed),
            OutboundKind::Command | OutboundKind::PositionProbe => 0,
        };
        *lock(&shared.commands).entry(item.label).or_insert(0) += 1;
    }
}

fn reader_loop(shared: Arc<Shared>, mut pipe: File) {
    let _alive = AliveGuard(&shared.reader_alive);
    let mut pending: Vec<u8> = Vec::with_capacity(16 * 1024);
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        if shared.stopping.load(Ordering::SeqCst) {
            break;
        }
        let available = match job::pipe_bytes_available(&pipe) {
            Ok(available) => available,
            Err(error) => {
                if !shared.stopping.load(Ordering::SeqCst) {
                    shared.pipe_broken.store(true, Ordering::SeqCst);
                    shared.report_fault(format!("mpv IPC peek failed: {error}"));
                }
                break;
            }
        };
        if available == 0 {
            thread::sleep(Duration::from_millis(4));
            continue;
        }
        let to_read = (available as usize).min(chunk.len());
        match pipe.read(&mut chunk[..to_read]) {
            Ok(0) => {
                if !shared.stopping.load(Ordering::SeqCst) {
                    shared.pipe_broken.store(true, Ordering::SeqCst);
                    let tail = shared.stderr_text(4);
                    shared.report_fault(format!("mpv closed its IPC pipe{}", tail_suffix(&tail)));
                }
                break;
            }
            Ok(read) => {
                pending.extend_from_slice(&chunk[..read]);
                let (lines, overflow) = drain_complete_lines(&mut pending, MAX_WIRE_LINE);
                if overflow {
                    shared.report_fault("mpv sent an oversized IPC message".into());
                }
                for line in lines {
                    shared.reader_lines.fetch_add(1, Ordering::Relaxed);
                    match serde_json::from_slice::<Value>(&line) {
                        Ok(message) => process_message(&shared, &message),
                        Err(error) => {
                            shared.report_fault(format!("Invalid mpv IPC reply: {error}"))
                        }
                    }
                }
            }
            Err(error) => {
                if !shared.stopping.load(Ordering::SeqCst) {
                    shared.pipe_broken.store(true, Ordering::SeqCst);
                    shared.report_fault(format!("mpv IPC read failed: {error}"));
                }
                break;
            }
        }
    }
}

struct AliveGuard<'a>(&'a AtomicBool);

impl Drop for AliveGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn process_message(shared: &Shared, message: &Value) {
    if let Some(event) = message.get("event").and_then(Value::as_str) {
        match event {
            "start-file" => {
                let entry = message.get("playlist_entry_id").and_then(Value::as_i64);
                if entry.is_some_and(|entry| lifecycle_entry_is_stale(shared, entry)) {
                    return;
                }
                if let Some(entry) = entry {
                    lock(&shared.active_playlist_entry).replace(entry);
                }
                lock(&shared.snapshot).loading = true;
                shared.push(Event::Loading(true));
            }
            "file-loaded" => {
                let current_entry = *lock(&shared.active_playlist_entry);
                let pending_load = {
                    let mut slot = lock(&shared.load_pending);
                    let belongs_to_latest = slot.as_ref().is_none_or(|load| {
                        match (load.playlist_entry_id, current_entry) {
                            (Some(expected), Some(active)) => expected == active,
                            (None, None) => true,
                            (Some(_), None) | (None, Some(_)) => false,
                        }
                    });
                    if belongs_to_latest { slot.take() } else { None }
                };
                if lock(&shared.load_pending).is_some() {
                    // An older file completed loading after replacement was
                    // requested. Its properties must not settle the new load.
                    return;
                }
                if let Some(seek) = pending_load.as_ref().and_then(|load| load.seek) {
                    let generation = pending_load
                        .as_ref()
                        .expect("pending load present")
                        .position_generation;
                    match encode_exact_seek(seek, generation) {
                        Ok(seek) => {
                            if let Err(error) = shared.enqueue_latest_seek(
                                seek,
                                Outbound::position_probe(Some(generation)),
                            ) {
                                lock(&shared.position_gate).settle(generation);
                                shared.push(Event::Error(format!(
                                    "Could not apply the queued seek: {error}"
                                )));
                            }
                        }
                        Err(error) => {
                            lock(&shared.position_gate).settle(generation);
                            shared.push(Event::Error(format!(
                                "Could not apply the queued seek: {error}"
                            )));
                        }
                    }
                } else if let Some(load) = pending_load {
                    lock(&shared.position_gate).settle(load.position_generation);
                }
                shared.ended.store(false, Ordering::SeqCst);
                let (media, tracks, diagnostics) = {
                    let mut snapshot = lock(&shared.snapshot);
                    snapshot.loading = false;
                    snapshot.idle = false;
                    snapshot.eof = false;
                    if snapshot.position.is_none() {
                        snapshot.position = Some(0.0);
                    }
                    (
                        snapshot.media.clone(),
                        snapshot.media.tracks.clone(),
                        snapshot.diagnostics.clone(),
                    )
                };
                shared.push(Event::Loading(false));
                shared.push(Event::MediaInfo(media.clone()));
                if !tracks.is_empty() {
                    shared.push(Event::Tracks(tracks));
                }
                shared.push(Event::Diagnostics(diagnostics));
                shared.push(Event::Loaded(media));
            }
            "end-file" => {
                let entry = message.get("playlist_entry_id").and_then(Value::as_i64);
                if entry.is_some_and(|entry| lifecycle_entry_is_stale(shared, entry)) {
                    return;
                }
                lock(&shared.active_playlist_entry).take();
                let reason = message.get("reason").and_then(Value::as_str).unwrap_or("");
                lock(&shared.snapshot).loading = false;
                match reason {
                    "eof" => emit_end(shared),
                    "error" => {
                        if let Some(load) = lock(&shared.load_pending).take() {
                            lock(&shared.position_gate).settle(load.position_generation);
                        }
                        let path = lock(&shared.snapshot).media.path.clone();
                        let name = path
                            .as_deref()
                            .and_then(Path::file_name)
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "the recording".into());
                        let tail = shared.stderr_text(5);
                        shared.push(Event::Error(format!(
                            "mpv could not play {name}{}",
                            tail_suffix(&tail)
                        )));
                    }
                    _ => {}
                }
            }
            "playback-restart" => shared.settle_seek(),
            "property-change" => process_property(shared, message),
            "shutdown" if !shared.stopping.load(Ordering::SeqCst) => {
                shared.push(Event::Error("mpv is shutting down".into()));
            }
            _ => {}
        }
        return;
    }
    if message.get("request_id").is_some() {
        process_response(shared, message);
    }
}

fn lifecycle_entry_is_stale(shared: &Shared, entry: i64) -> bool {
    let pending = lock(&shared.load_pending)
        .as_ref()
        .and_then(|load| load.playlist_entry_id);
    let expected = pending.or(*lock(&shared.active_playlist_entry));
    expected.is_some_and(|expected| expected != entry)
}

fn process_response(shared: &Shared, message: &Value) {
    let Some(id) = message.get("request_id").and_then(Value::as_u64) else {
        return;
    };
    let error = message
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("success");
    let pending = lock(&shared.pending)
        .take(id)
        .unwrap_or_else(|| PendingRequest {
            label: format!("command #{id}"),
            position_generation: None,
        });
    shared.release_render(id);
    if error != "success" {
        if let Some(generation) = pending.position_generation {
            lock(&shared.position_gate).settle(generation);
        }
        shared.push(Event::Error(format!(
            "mpv rejected {}: {error}",
            pending.label
        )));
        return;
    }
    if pending.label == "loadfile"
        && let Some(entry) = message
            .get("data")
            .and_then(|data| data.get("playlist_entry_id"))
            .and_then(Value::as_i64)
        && let Some(generation) = pending.position_generation
    {
        let mut slot = lock(&shared.load_pending);
        if let Some(load) = slot.as_mut()
            && load.position_generation == generation
        {
            load.playlist_entry_id = Some(entry);
        }
    }
    if pending.label == POSITION_PROBE_LABEL {
        if let Some(generation) = pending.position_generation
            && !lock(&shared.position_gate).settle(generation)
        {
            return;
        }
        // A null or otherwise nonnumeric time can occur while mpv is between
        // files. Settle the generation so ordinary property notifications are
        // not discarded forever, but keep the last valid playhead value.
        let Some(position) = message.get("data").and_then(Value::as_f64) else {
            return;
        };
        lock(&shared.snapshot).position = Some(position);
        shared.push(Event::Position(position));
    }
}

fn process_property(shared: &Shared, message: &Value) {
    let name = message
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let value = message.get("data").unwrap_or(&Value::Null);
    match name {
        "time-pos" => {
            if let Some(position) = value.as_f64() {
                if !lock(&shared.position_gate).accepts_property() {
                    return;
                }
                lock(&shared.snapshot).position = Some(position);
                shared.push(Event::Position(position));
            }
        }
        "duration" => update_media(shared, |media| media.duration = value.as_f64()),
        "width" => {
            if let Some(width) = value.as_u64() {
                update_media(shared, |media| media.width = Some(width as u32));
            }
        }
        "height" => {
            if let Some(height) = value.as_u64() {
                update_media(shared, |media| media.height = Some(height as u32));
            }
        }
        "container-fps" => {
            if value.is_null() {
                update_media(shared, |media| media.frame_rate = None);
            } else if let Some(fps) = value.as_f64() {
                update_media(shared, |media| media.frame_rate = Some(fps));
            }
        }
        "path" => {
            if let Some(path) = value.as_str() {
                update_media(shared, |media| media.path = Some(PathBuf::from(path)));
            }
        }
        "media-title" => {
            update_media(shared, |media| {
                media.title = value.as_str().map(str::to_string);
            });
        }
        "video-codec" => {
            update_media(shared, |media| {
                media.video_codec = value.as_str().map(str::to_string);
            });
        }
        "video-format" => {
            update_media(shared, |media| {
                media.video_format = value.as_str().map(str::to_string);
            });
        }
        "audio-codec" => {
            update_media(shared, |media| {
                media.audio_codec = value.as_str().map(str::to_string);
            });
        }
        "audio-codec-name" => {
            update_media(shared, |media| {
                media.audio_format = value.as_str().map(str::to_string);
            });
        }
        "track-list" => {
            let tracks = parse_tracks(value);
            let changed = {
                let mut snapshot = lock(&shared.snapshot);
                let changed = snapshot.media.tracks != tracks;
                snapshot.media.tracks = tracks.clone();
                changed
            };
            if changed {
                shared.push(Event::Tracks(tracks));
                let media = lock(&shared.snapshot).media.clone();
                shared.push(Event::MediaInfo(media));
            }
        }
        "video-params" => process_video_params(shared, value, VideoParamsKind::Display),
        "video-dec-params" => process_video_params(shared, value, VideoParamsKind::Coded),
        "pause" => {
            if let Some(paused) = value.as_bool() {
                lock(&shared.snapshot).paused = paused;
                shared.push(Event::Paused(paused));
            }
        }
        "speed" => {
            if let Some(speed) = value.as_f64() {
                lock(&shared.snapshot).speed = speed;
                shared.push(Event::Speed(speed));
            }
        }
        "volume" => {
            if let Some(volume) = value.as_f64() {
                lock(&shared.snapshot).volume = volume;
                shared.push(Event::Volume(volume));
            }
        }
        "aid" => {
            if let Some(id) = parse_track_id(value) {
                lock(&shared.snapshot).selected_audio = (id >= 0).then_some(id);
                shared.push(Event::AudioTrack(id));
            }
        }
        "vid" => {
            if let Some(id) = parse_track_id(value) {
                lock(&shared.snapshot).selected_video = (id >= 0).then_some(id);
            }
        }
        "sid" => {
            if let Some(id) = parse_track_id(value) {
                lock(&shared.snapshot).selected_subtitle = (id >= 0).then_some(id);
            }
        }
        "eof-reached" => {
            let eof = value.as_bool().unwrap_or(false);
            lock(&shared.snapshot).eof = eof;
            if eof {
                emit_end(shared);
            } else {
                shared.ended.store(false, Ordering::SeqCst);
            }
        }
        "paused-for-cache" => {
            if let Some(buffering) = value.as_bool() {
                lock(&shared.snapshot).buffering = buffering;
                shared.push(Event::Buffering(buffering));
            }
        }
        "idle-active" => {
            if let Some(idle) = value.as_bool() {
                lock(&shared.snapshot).idle = idle;
            }
        }
        "hwdec-current" => update_diagnostics(shared, |diagnostics| {
            diagnostics.active_decoder = value.as_str().map(str::to_string);
        }),
        "current-vo" => update_diagnostics(shared, |diagnostics| {
            diagnostics.video_output = value.as_str().map(str::to_string);
        }),
        "current-gpu-context" => update_diagnostics(shared, |diagnostics| {
            diagnostics.gpu_context = value.as_str().map(str::to_string);
        }),
        "current-ao" => update_diagnostics(shared, |diagnostics| {
            diagnostics.audio_output = value.as_str().map(str::to_string);
        }),
        "frame-drop-count" => {
            if let Some(count) = value.as_u64() {
                update_diagnostics(shared, |diagnostics| diagnostics.dropped_frames = count);
            }
        }
        "decoder-frame-drop-count" => {
            if let Some(count) = value.as_u64() {
                update_diagnostics(shared, |diagnostics| {
                    diagnostics.decoder_dropped_frames = count;
                });
            }
        }
        "vo-delayed-frame-count" => {
            if let Some(count) = value.as_u64() {
                update_diagnostics(shared, |diagnostics| diagnostics.delayed_frames = count);
            }
        }
        "estimated-vf-fps" => {
            update_diagnostics(shared, |diagnostics| {
                diagnostics.estimated_fps = value.as_f64()
            });
        }
        "demuxer-cache-duration" => {
            lock(&shared.snapshot).buffered_seconds = value.as_f64();
        }
        "cache-speed" => {
            lock(&shared.snapshot).cache_speed = value.as_f64();
        }
        _ => {}
    }
}

#[derive(Clone, Copy)]
enum VideoParamsKind {
    Coded,
    Display,
}

fn parse_video_geometry(value: &Value) -> VideoGeometry {
    let Some(params) = value.as_object() else {
        return VideoGeometry::default();
    };
    VideoGeometry {
        width: params.get("w").and_then(Value::as_u64).map(|v| v as u32),
        height: params.get("h").and_then(Value::as_u64).map(|v| v as u32),
        display_width: params.get("dw").and_then(Value::as_u64).map(|v| v as u32),
        display_height: params.get("dh").and_then(Value::as_u64).map(|v| v as u32),
        crop_x: params
            .get("crop-x")
            .and_then(Value::as_i64)
            .map(|v| v as i32),
        crop_y: params
            .get("crop-y")
            .and_then(Value::as_i64)
            .map(|v| v as i32),
        crop_width: params
            .get("crop-w")
            .and_then(Value::as_u64)
            .map(|v| v as u32),
        crop_height: params
            .get("crop-h")
            .and_then(Value::as_u64)
            .map(|v| v as u32),
        display_aspect_ratio: params.get("aspect").and_then(Value::as_f64),
        pixel_aspect_ratio: params.get("par").and_then(Value::as_f64),
        storage_aspect_ratio: params.get("sar").and_then(Value::as_f64),
        rotation: params
            .get("rotate")
            .and_then(Value::as_i64)
            .map(|v| v as i32),
    }
}

fn process_video_params(shared: &Shared, value: &Value, kind: VideoParamsKind) {
    let geometry = parse_video_geometry(value);
    let params = value.as_object();
    let pixel_format = params
        .and_then(|params| params.get("pixelformat"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let hardware_pixel_format = params
        .and_then(|params| params.get("hw-pixelformat"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let (old_media, new_media, old_diagnostics, new_diagnostics) = {
        let mut snapshot = lock(&shared.snapshot);
        let old_media = snapshot.media.clone();
        let old_diagnostics = snapshot.diagnostics.clone();
        match kind {
            VideoParamsKind::Coded => {
                snapshot.media.coded_geometry = geometry;
            }
            VideoParamsKind::Display => {
                snapshot.media.width = geometry.width;
                snapshot.media.height = geometry.height;
                snapshot.media.display_geometry = geometry;
                snapshot.diagnostics.pixel_format = pixel_format;
                snapshot.diagnostics.hardware_pixel_format = hardware_pixel_format;
            }
        }
        (
            old_media,
            snapshot.media.clone(),
            old_diagnostics,
            snapshot.diagnostics.clone(),
        )
    };
    if old_media != new_media {
        shared.push(Event::MediaInfo(new_media));
    }
    if old_diagnostics != new_diagnostics {
        shared.push(Event::Diagnostics(new_diagnostics));
    }
}

fn update_media(shared: &Shared, update: impl FnOnce(&mut MediaInfo)) {
    let (old, new) = {
        let mut snapshot = lock(&shared.snapshot);
        let old = snapshot.media.clone();
        update(&mut snapshot.media);
        (old, snapshot.media.clone())
    };
    if old != new {
        shared.push(Event::MediaInfo(new));
    }
}

fn update_diagnostics(shared: &Shared, update: impl FnOnce(&mut Diagnostics)) {
    let (old, new) = {
        let mut snapshot = lock(&shared.snapshot);
        let old = snapshot.diagnostics.clone();
        update(&mut snapshot.diagnostics);
        (old, snapshot.diagnostics.clone())
    };
    if old != new {
        shared.push(Event::Diagnostics(new));
    }
}

fn emit_end(shared: &Shared) {
    if !shared.ended.swap(true, Ordering::SeqCst) {
        shared.push(Event::EndOfFile);
    }
}

fn parse_tracks(value: &Value) -> Vec<Track> {
    value
        .as_array()
        .map(|items| items.iter().filter_map(parse_track).collect())
        .unwrap_or_default()
}

fn parse_track(value: &Value) -> Option<Track> {
    let kind = match value.get("type").and_then(Value::as_str)? {
        "video" => TrackKind::Video,
        "audio" => TrackKind::Audio,
        "sub" => TrackKind::Subtitle,
        _ => return None,
    };
    Some(Track {
        id: value.get("id").and_then(Value::as_i64)?,
        kind,
        title: string_field(value, "title"),
        language: string_field(value, "lang"),
        codec: string_field(value, "codec"),
        codec_description: string_field(value, "codec-desc"),
        selected: bool_field(value, "selected"),
        default: bool_field(value, "default"),
        external: bool_field(value, "external"),
        width: u32_field(value, "demux-w"),
        height: u32_field(value, "demux-h"),
        frame_rate: value.get("demux-fps").and_then(Value::as_f64),
        channels: u32_field(value, "demux-channel-count"),
        sample_rate: u32_field(value, "demux-samplerate"),
    })
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn bool_field(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn u32_field(value: &Value, key: &str) -> Option<u32> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .map(|value| value as u32)
}

fn parse_track_id(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        Value::Bool(false) => Some(-1),
        Value::String(text) if text == "no" => Some(-1),
        _ => None,
    }
}

fn drain_complete_lines(pending: &mut Vec<u8>, max: usize) -> (Vec<Vec<u8>>, bool) {
    let mut lines = Vec::new();
    let mut overflow = false;
    loop {
        let Some(index) = pending.iter().position(|byte| *byte == b'\n') else {
            if pending.len() > max {
                pending.clear();
                overflow = true;
            }
            break;
        };
        if index > max {
            pending.drain(..=index);
            overflow = true;
            continue;
        }
        let mut line: Vec<u8> = pending.drain(..=index).collect();
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if !line.is_empty() {
            lines.push(line);
        }
    }
    (lines, overflow)
}

fn write_json_line(file: &mut File, value: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    bytes.push(b'\n');
    // Named pipes are unbuffered. `FlushFileBuffers` waits for the peer to
    // consume the message and can stall the writer while mpv is frame stepping.
    file.write_all(&bytes)
}

fn stderr_loop(stderr: std::process::ChildStderr, tail: Arc<Mutex<VecDeque<String>>>) {
    let reader = BufReader::new(stderr);
    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        note(&tail, truncate_chars(line, STDERR_CHAR_LIMIT));
    }
}

fn note(tail: &Mutex<VecDeque<String>>, line: impl Into<String>) {
    let mut tail = lock(tail);
    if tail.len() >= STDERR_LINE_LIMIT {
        tail.pop_front();
    }
    tail.push_back(line.into());
}

fn stderr_text(tail: &Mutex<VecDeque<String>>, max_lines: usize) -> String {
    let tail = lock(tail);
    tail.iter()
        .rev()
        .take(max_lines)
        .rev()
        .cloned()
        .collect::<Vec<_>>()
        .join(" | ")
}

fn tail_suffix(tail: &str) -> String {
    if tail.is_empty() {
        String::new()
    } else {
        format!("; mpv said: {tail}")
    }
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push('…');
    out
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(windows)]
mod job {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    type Handle = *mut c_void;

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimitInformation {
        basic: BasicLimitInformation,
        io: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(
            job: Handle,
            class: i32,
            info: *const c_void,
            length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
        fn GetNamedPipeServerProcessId(pipe: Handle, server_pid: *mut u32) -> i32;
        fn PeekNamedPipe(
            pipe: Handle,
            buffer: *mut c_void,
            size: u32,
            bytes_read: *mut u32,
            total_available: *mut u32,
            left_this_message: *mut u32,
        ) -> i32;
    }

    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;

    /// A job object with `KILL_ON_JOB_CLOSE` so mpv cannot outlive a crashed
    /// Clip Studio process, even though it is a separate executable.
    pub struct JobHandle(Handle);

    unsafe impl Send for JobHandle {}

    impl JobHandle {
        pub fn create_and_assign(child: &Child) -> io::Result<Self> {
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let handle = Self(job);
                let mut limits = ExtendedLimitInformation::default();
                limits.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let configured = SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    &limits as *const _ as *const c_void,
                    std::mem::size_of::<ExtendedLimitInformation>() as u32,
                );
                if configured == 0 {
                    return Err(io::Error::last_os_error());
                }
                let process = child.as_raw_handle() as Handle;
                if AssignProcessToJobObject(job, process) == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(handle)
            }
        }
    }

    impl Drop for JobHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    /// Ask Windows which process created the named pipe. A mismatch means the
    /// random name was squatted and the connection must be refused.
    pub fn pipe_server_pid(pipe: &File) -> io::Result<u32> {
        let mut pid = 0u32;
        let ok = unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle() as Handle, &mut pid) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(pid)
    }

    /// Number of bytes ready to read on a named pipe without blocking.
    pub fn pipe_bytes_available(pipe: &File) -> io::Result<u32> {
        let mut available = 0u32;
        let ok = unsafe {
            PeekNamedPipe(
                pipe.as_raw_handle() as Handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut available,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(available)
        }
    }
}

#[cfg(not(windows))]
mod job {
    use std::fs::File;
    use std::io;
    use std::process::Child;

    pub struct JobHandle;

    impl JobHandle {
        pub fn create_and_assign(_child: &Child) -> io::Result<Self> {
            Ok(Self)
        }
    }

    pub fn pipe_server_pid(_pipe: &File) -> io::Result<u32> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "named pipe ownership is only available on Windows",
        ))
    }

    pub fn pipe_bytes_available(_pipe: &File) -> io::Result<u32> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "named pipe polling is only available on Windows",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(command: &Command) -> Vec<Vec<Value>> {
        encode_command(command)
            .unwrap()
            .into_iter()
            .map(|item| item.parts)
            .collect()
    }

    fn wire(command: &Command) -> Value {
        json!(
            encode_command(command)
                .unwrap()
                .into_iter()
                .next()
                .expect("command present")
                .parts
        )
    }

    #[test]
    fn pipe_names_are_unique_and_use_the_windows_pipe_namespace() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..64 {
            let path = unique_pipe_path();
            assert!(path.starts_with(r"\\.\pipe\noisetoggle-clip-"));
            assert!(seen.insert(path));
        }
    }

    #[test]
    fn cancelled_startup_stops_before_opening_the_ipc_pipe() {
        let cancel = AtomicBool::new(true);
        let stderr = Mutex::new(VecDeque::new());
        let mut startup = Startup {
            child: None,
            job: None,
            stderr: None,
        };
        let error = connect_pipe(
            "cancelled-before-pipe",
            &mut startup,
            &stderr,
            Some(&cancel),
        )
        .expect_err("cancelled startup must not open the pipe");
        assert!(error.to_string().contains("startup cancelled"));
        assert!(!startup_cancelled(None));
    }

    #[test]
    fn qa_mpv_args_split_on_whitespace_or_lines() {
        assert!(split_qa_mpv_args("").is_empty());
        assert!(split_qa_mpv_args("   \t ").is_empty());
        assert_eq!(
            split_qa_mpv_args("--ao=pcm --ao-pcm-file=C:/qa/out.wav"),
            vec!["--ao=pcm", "--ao-pcm-file=C:/qa/out.wav"]
        );
        // A line break keeps an argument with spaces in its path intact.
        assert_eq!(
            split_qa_mpv_args("--ao=pcm\n--ao-pcm-file=C:/qa dir/out.wav\n"),
            vec!["--ao=pcm", "--ao-pcm-file=C:/qa dir/out.wav"]
        );
    }

    #[test]
    fn commands_use_mpv_units_and_exact_seeks() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"fixture").unwrap();
        let load = parts(&Command::Load(file.path().to_path_buf()));
        assert_eq!(load.len(), 1);
        assert_eq!(load[0][0], json!("loadfile"));
        assert_eq!(load[0][2], json!("replace"));

        let seek = parts(&Command::Seek(-4.5));
        assert_eq!(seek[0][0], json!("seek"));
        assert_eq!(seek[0][1].as_f64(), Some(0.0));
        assert_eq!(seek[0][2], json!("absolute+exact"));

        assert_eq!(
            parts(&Command::Pause(true))[0],
            vec![json!("set_property"), json!("pause"), json!(true)]
        );
        assert_eq!(
            parts(&Command::Speed(2.0))[0],
            vec![json!("set_property"), json!("speed"), json!(2.0)]
        );
        assert_eq!(
            parts(&Command::Volume(42.5))[0],
            vec![json!("set_property"), json!("volume"), json!(42.5)]
        );
        assert_eq!(
            parts(&Command::AudioTrack(3))[0],
            vec![json!("set_property"), json!("aid"), json!(3)]
        );
        assert_eq!(
            parts(&Command::AudioTrack(-1))[0],
            vec![json!("set_property"), json!("aid"), json!("no")]
        );
    }

    #[test]
    fn load_with_applies_initial_state_in_one_loadfile_command() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"fixture").unwrap();
        let command = Command::LoadWith(LoadRequest::new(file.path(), 12.25, true, 1.5));
        let load = parts(&command);
        assert_eq!(load.len(), 1);
        assert_eq!(load[0][0], json!("loadfile"));
        assert_eq!(load[0][2], json!("replace"));
        assert_eq!(load[0][3], json!(-1));
        assert_eq!(load[0][4]["start"], json!("12.250000000"));
        assert_eq!(load[0][4]["pause"], json!("yes"));
        assert_eq!(load[0][4]["speed"], json!("1.500000000"));
    }

    #[test]
    fn load_with_raw_url_passes_the_url_verbatim() {
        // No temp file exists: a raw URL load must bypass the filesystem check
        // and `std::path::absolute`, which would turn `av://` into an absolute
        // filesystem path.
        let url = "av://lavfi:color=c=black:s=640x360:r=30:d=1.500";
        let load = parts(&Command::LoadWith(LoadRequest::from_url(
            url, 0.0, false, 1.0,
        )));
        assert_eq!(load.len(), 1);
        assert_eq!(load[0][0], json!("loadfile"));
        assert_eq!(load[0][1], json!(url));
        assert_eq!(load[0][4]["pause"], json!("no"));
    }

    #[test]
    fn typed_render_commands_encode_filters_ass_audio_and_rotation() {
        assert_eq!(
            parts(&Command::SetVideoFilter(VideoFilter::new(
                "nt_blur",
                "boxblur=luma_radius=8:luma_power=2"
            )))[0],
            vec![
                json!("vf"),
                json!("add"),
                json!("@nt_blur:lavfi=[boxblur=luma_radius=8:luma_power=2]"),
            ]
        );
        assert_eq!(
            parts(&Command::ClearVideoFilter("nt_blur".into()))[0],
            vec![json!("vf"), json!("remove"), json!("@nt_blur")]
        );

        let overlay = AssOverlay {
            id: 7,
            data: r"{\an8\pos(640,720)}Title".into(),
            res_x: 1280,
            res_y: 1440,
            z: 2,
        };
        let ass = wire(&Command::SetAssOverlay(overlay));
        assert_eq!(ass[0], json!("osd-overlay"));
        assert_eq!(ass[1], json!(7));
        assert_eq!(ass[2], json!("ass-events"));
        assert_eq!(ass[3], json!(r"{\an8\pos(640,720)}Title"));
        assert_eq!(ass[4], json!(1280));
        assert_eq!(ass[5], json!(1440));
        assert_eq!(
            wire(&Command::ClearAssOverlay(7)),
            json!(["osd-overlay", 7, "none", "", 0, 720, 0, false, false,])
        );

        assert_eq!(
            parts(&Command::SetAudioGraph(Some("[aid1]volume=0.5[ao]".into())))[0],
            vec![
                json!("set_property"),
                json!("lavfi-complex"),
                json!("[aid1]volume=0.5[ao]"),
            ]
        );
        assert_eq!(
            parts(&Command::SetAudioGraph(None))[0],
            vec![json!("set_property"), json!("lavfi-complex"), json!(""),]
        );
        assert_eq!(
            parts(&Command::SetVideoRotation("90".into()))[0],
            vec![json!("set_property"), json!("video-rotate"), json!("90")]
        );
        assert_eq!(
            parts(&Command::SetVideoRotation("no".into()))[0],
            vec![json!("set_property"), json!("video-rotate"), json!("no")]
        );
        assert_eq!(
            parts(&Command::SetHardwareDecodeForFilters(true))[0],
            vec![
                json!("set_property"),
                json!("hwdec"),
                json!("d3d11va-copy,auto-copy"),
            ]
        );
        assert_eq!(
            parts(&Command::SetHardwareDecodeForFilters(false))[0],
            vec![
                json!("set_property"),
                json!("hwdec"),
                json!("d3d11va,auto-safe"),
            ]
        );
    }

    #[test]
    fn latest_render_values_are_coalesced_per_filter_and_overlay_id() {
        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);
        let encode = |command| encode_command(&command).unwrap();

        shared
            .enqueue(encode(Command::SetVideoFilter(VideoFilter::new(
                "blur_a",
                "boxblur=luma_radius=2",
            ))))
            .unwrap();
        shared.enqueue(encode(Command::Pause(true))).unwrap();
        shared
            .enqueue(encode(Command::SetVideoFilter(VideoFilter::new(
                "blur_a",
                "boxblur=luma_radius=12",
            ))))
            .unwrap();
        shared
            .enqueue(encode(Command::SetVideoFilter(VideoFilter::new(
                "blur_b",
                "boxblur=luma_radius=4",
            ))))
            .unwrap();
        shared
            .enqueue(encode(Command::SetAssOverlay(AssOverlay::new(
                7, "first", 320, 180,
            ))))
            .unwrap();
        shared
            .enqueue(encode(Command::SetAssOverlay(AssOverlay::new(
                7, "second", 320, 180,
            ))))
            .unwrap();
        shared
            .enqueue(encode(Command::SetAssOverlay(AssOverlay::new(
                8,
                "independent",
                320,
                180,
            ))))
            .unwrap();

        let outbox = lock(&shared.outbox);
        assert_eq!(outbox.queue.len(), 5);
        assert_eq!(outbox.queue[0].label, "pause");
        assert!(matches!(
            &outbox.queue[1].latest_render_key,
            Some(LatestRenderKey::VideoFilter(label)) if label == "blur_a"
        ));
        assert!(
            outbox.queue[1].parts[2]
                .as_str()
                .unwrap()
                .contains("radius=12")
        );
        assert!(matches!(
            &outbox.queue[2].latest_render_key,
            Some(LatestRenderKey::VideoFilter(label)) if label == "blur_b"
        ));
        assert!(
            outbox.queue[3].parts[3]
                .as_str()
                .unwrap()
                .contains("second")
        );
        assert!(
            outbox.queue[4].parts[3]
                .as_str()
                .unwrap()
                .contains("independent")
        );
    }

    #[test]
    fn set_and_clear_commands_share_each_render_lane() {
        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);
        let encode = |command| encode_command(&command).unwrap();
        shared
            .enqueue(encode(Command::SetVideoFilter(VideoFilter::new(
                "blur", "null",
            ))))
            .unwrap();
        shared
            .enqueue(encode(Command::SetAssOverlay(AssOverlay::new(
                7,
                "selection",
                320,
                180,
            ))))
            .unwrap();
        shared
            .enqueue(encode(Command::SetAssOverlay(AssOverlay::new(
                8, "effect", 320, 180,
            ))))
            .unwrap();
        shared
            .enqueue(encode(Command::ClearVideoFilter("blur".into())))
            .unwrap();
        shared.enqueue(encode(Command::ClearAssOverlay(7))).unwrap();

        let outbox = lock(&shared.outbox);
        assert_eq!(outbox.queue.len(), 3);
        assert_eq!(outbox.queue[0].parts[2], json!("ass-events"));
        assert_eq!(outbox.queue[1].parts[1], json!("remove"));
        assert_eq!(outbox.queue[2].parts[2], json!("none"));
        assert!(matches!(
            &outbox.queue[0].latest_render_key,
            Some(LatestRenderKey::AssOverlay(8))
        ));
    }

    #[test]
    fn in_flight_render_lane_holds_only_the_newest_replacement() {
        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);
        let encode = |command| encode_command(&command).unwrap();
        let key = LatestRenderKey::AssOverlay(0x4e54_5345);
        lock(&shared.render_gate).in_flight.insert(key.clone(), ());
        lock(&shared.render_gate).by_request.insert(41, key.clone());

        shared.enqueue(encode(Command::Pause(true))).unwrap();
        for data in ["old", "middle", "newest"] {
            shared
                .enqueue(encode(Command::SetAssOverlay(AssOverlay::new(
                    0x4e54_5345,
                    data,
                    320,
                    180,
                ))))
                .unwrap();
        }

        {
            let outbox = lock(&shared.outbox);
            assert_eq!(outbox.queue.len(), 1);
            assert_eq!(outbox.queue[0].label, "pause");
        }
        let render_gate = lock(&shared.render_gate);
        assert_eq!(render_gate.latest.len(), 1);
        assert!(
            render_gate.latest[&key].parts[3]
                .as_str()
                .unwrap()
                .contains("newest")
        );
        drop(render_gate);

        shared.release_render(41);
        let outbox = lock(&shared.outbox);
        assert_eq!(outbox.queue.len(), 2);
        assert_eq!(outbox.queue[0].label, "pause");
        assert!(
            outbox.queue[1].parts[3]
                .as_str()
                .unwrap()
                .contains("newest")
        );
        assert!(!lock(&shared.render_gate).in_flight.contains_key(&key));
    }

    #[test]
    fn blocked_render_lane_preserves_rotation_before_independent_render() {
        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);
        let encode = |command| encode_command(&command).unwrap();
        shared
            .enqueue(encode(Command::SetVideoFilter(VideoFilter::new(
                "blur", "null",
            ))))
            .unwrap();
        shared
            .enqueue(encode(Command::SetVideoRotation("no".into())))
            .unwrap();
        shared
            .enqueue(encode(Command::SetAssOverlay(AssOverlay::new(
                8,
                "selection",
                320,
                180,
            ))))
            .unwrap();

        {
            let mut outbox = lock(&shared.outbox);
            outbox.queue.remove(0).unwrap();
        }
        lock(&shared.render_gate)
            .in_flight
            .insert(LatestRenderKey::VideoFilter("blur".into()), ());
        {
            let mut outbox = lock(&shared.outbox);
            let render_gate = lock(&shared.render_gate);
            assert_eq!(next_writer_candidate(&outbox.queue, &render_gate), Some(0));
            assert_eq!(outbox.queue[0].parts[1], json!("video-rotate"));
            outbox.queue.remove(0);
            assert_eq!(next_writer_candidate(&outbox.queue, &render_gate), Some(0));
            assert!(matches!(
                &outbox.queue[0].latest_render_key,
                Some(LatestRenderKey::AssOverlay(8))
            ));
            outbox.queue.remove(0);
        }
        shared
            .enqueue(encode(Command::SetVideoFilter(VideoFilter::new(
                "other", "null",
            ))))
            .unwrap();
        {
            let outbox = lock(&shared.outbox);
            let render_gate = lock(&shared.render_gate);
            assert_eq!(next_writer_candidate(&outbox.queue, &render_gate), Some(0));
            assert!(matches!(
                &outbox.queue[0].latest_render_key,
                Some(LatestRenderKey::VideoFilter(label)) if label == "other"
            ));
        }
    }

    #[test]
    fn cpu_filter_decode_mode_restores_direct_hardware_decode() {
        assert_eq!(FilterDecodeMode::default().hwdec(), "d3d11va,auto-safe");
        assert_eq!(
            FilterDecodeMode::from_cpu_filter(true).hwdec(),
            "d3d11va-copy,auto-copy"
        );
        assert_eq!(
            FilterDecodeMode::from_cpu_filter(false).hwdec(),
            "d3d11va,auto-safe"
        );
        assert_eq!(
            hardware_decode_transition(false, FilterDecodeMode::Direct, true),
            None
        );
        assert_eq!(
            hardware_decode_transition(true, FilterDecodeMode::Direct, true),
            Some(FilterDecodeMode::CopyBack)
        );
        assert_eq!(
            hardware_decode_transition(true, FilterDecodeMode::CopyBack, true),
            None
        );
        assert_eq!(
            hardware_decode_transition(true, FilterDecodeMode::CopyBack, false),
            Some(FilterDecodeMode::Direct)
        );
    }

    #[test]
    fn frame_steps_encode_one_command_per_frame() {
        let forward = parts(&Command::Step(3));
        assert_eq!(forward.len(), 3);
        assert!(
            forward
                .iter()
                .all(|item| item == &vec![json!("frame-step")])
        );

        let backward = parts(&Command::Step(-2));
        assert_eq!(backward.len(), 2);
        assert!(
            backward
                .iter()
                .all(|item| item == &vec![json!("frame-back-step")])
        );

        assert!(parts(&Command::Step(0)).is_empty());
    }

    #[test]
    fn screenshot_command_passes_the_path_and_video_flag() {
        let parts = |command: Command| {
            encode_command(&command)
                .unwrap()
                .into_iter()
                .map(|outbound| outbound.parts)
                .collect::<Vec<_>>()
        };
        let path = PathBuf::from(r"C:\Temp\noisetoggle-blur-frame.png");
        let encoded = parts(Command::ScreenshotToFile {
            path: path.clone(),
            video_only: true,
        });
        assert_eq!(encoded.len(), 1);
        assert_eq!(encoded[0][0], json!("screenshot-to-file"));
        assert_eq!(encoded[0][1], json!(path.to_str().unwrap()));
        assert_eq!(encoded[0][2], json!("video"));
        let encoded = parts(Command::ScreenshotToFile {
            path: path.clone(),
            video_only: false,
        });
        assert_eq!(encoded[0].len(), 2);
        assert_eq!(encoded[0][0], json!("screenshot-to-file"));
    }

    #[test]
    fn invalid_commands_are_rejected_before_they_reach_mpv() {
        assert!(encode_command(&Command::Load(PathBuf::from("missing-recording.mp4"))).is_err());
        assert!(encode_command(&Command::Seek(f64::NAN)).is_err());
        assert!(encode_command(&Command::Speed(f64::NAN)).is_err());
        assert!(encode_command(&Command::Speed(0.0)).is_err());
        assert!(encode_command(&Command::Speed(-1.0)).is_err());
        assert!(encode_command(&Command::Speed(16.1)).is_err());
        // 0.25x clips combined with 0.25x preview and 4x clips combined with
        // 4x preview are valid, so the preview rate range is 0.05..=16.0.
        assert!(encode_command(&Command::Speed(0.05)).is_ok());
        assert!(encode_command(&Command::Speed(9.0)).is_ok());
        assert!(encode_command(&Command::Speed(16.0)).is_ok());
        assert!(encode_command(&Command::Volume(-0.1)).is_err());
        assert!(encode_command(&Command::Volume(100.1)).is_err());
        assert!(
            encode_command(&Command::SetVideoFilter(VideoFilter::new(
                "bad:label",
                "null"
            )))
            .is_err()
        );
        assert!(encode_command(&Command::SetAudioGraph(Some("[aid1]anull".into()))).is_err());
        assert!(
            encode_command(&Command::SetAudioGraph(Some(
                "[vid1]null[vo];[aid1]anull[ao]".into()
            )))
            .is_err()
        );
        assert!(encode_command(&Command::SetVideoRotation("45".into())).is_err());
        assert!(encode_command(&Command::SetVideoRotation("360".into())).is_err());
    }

    #[test]
    fn video_parameter_maps_preserve_coded_and_display_geometry() {
        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);
        process_property(
            &shared,
            &json!({
                "name": "video-dec-params",
                "data": {
                    "w": 1440,
                    "h": 1080,
                    "dw": 1920,
                    "dh": 1080,
                    "crop-x": 2,
                    "crop-y": 4,
                    "crop-w": 1436,
                    "crop-h": 1072,
                    "aspect": 1.7777777777777777,
                    "par": 1.3333333333333333,
                    "sar": 1.3333333333333333,
                    "rotate": 90
                }
            }),
        );
        process_property(
            &shared,
            &json!({
                "name": "video-params",
                "data": {
                    "w": 1440,
                    "h": 1080,
                    "dw": 1920,
                    "dh": 1080,
                    "aspect": 1.7777777777777777,
                    "par": 1.3333333333333333,
                    "sar": 1.3333333333333333,
                    "rotate": 270,
                    "pixelformat": "nv12",
                    "hw-pixelformat": "d3d11"
                }
            }),
        );

        let (media, pixel_format) = {
            let snapshot = lock(&shared.snapshot);
            (
                snapshot.media.clone(),
                snapshot.diagnostics.pixel_format.clone(),
            )
        };
        assert_eq!(media.coded_geometry.width, Some(1440));
        assert_eq!(media.coded_geometry.crop_width, Some(1436));
        assert_eq!(media.coded_geometry.display_aspect_ratio, Some(16.0 / 9.0));
        assert_eq!(media.coded_geometry.storage_aspect_ratio, Some(4.0 / 3.0));
        assert_eq!(media.coded_geometry.rotation, Some(90));
        assert_eq!(media.display_geometry.display_width, Some(1920));
        assert_eq!(media.display_geometry.rotation, Some(270));
        assert_eq!(media.width, Some(1440));
        assert_eq!(pixel_format.as_deref(), Some("nv12"));
    }

    #[test]
    fn latest_unwritten_scrub_seek_replaces_the_previous_one() {
        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);
        let first = lock(&shared.position_gate).begin();
        shared
            .enqueue(vec![
                Outbound::seek(
                    vec![json!("seek"), json!(1.0), json!("absolute+exact")],
                    first,
                ),
                Outbound::position_probe(Some(first)),
            ])
            .unwrap();

        let second = lock(&shared.position_gate).begin();
        shared
            .enqueue_latest_seek(
                Outbound::seek(
                    vec![json!("seek"), json!(2.0), json!("absolute+exact")],
                    second,
                ),
                Outbound::position_probe(Some(second)),
            )
            .unwrap();

        let outbox = lock(&shared.outbox);
        assert_eq!(outbox.queue.len(), 2);
        assert_eq!(outbox.queue[0].kind, OutboundKind::Seek);
        assert_eq!(outbox.queue[0].position_generation, Some(second));
        assert_eq!(outbox.queue[0].parts[1], json!(2.0));
        assert_eq!(outbox.queue[1].kind, OutboundKind::PositionProbe);
        assert_eq!(outbox.queue[1].position_generation, Some(second));
        assert!(outbox.queue[0].sequence > 0);
        assert_eq!(outbox.queue[1].sequence, outbox.queue[0].sequence + 1);
    }

    #[test]
    fn keyframe_and_exact_seeks_use_their_own_mode_and_label() {
        let keyframe = encode_seek(12.5, SeekMode::Keyframes, 0).unwrap();
        assert_eq!(keyframe.label, "seek-keyframes");
        assert_eq!(keyframe.kind, OutboundKind::Seek);
        assert_eq!(
            keyframe.parts,
            vec![json!("seek"), json!(12.5), json!("absolute+keyframes")]
        );
        let exact = encode_seek(12.5, SeekMode::Exact, 0).unwrap();
        assert_eq!(exact.label, "seek");
        assert_eq!(exact.parts[2], json!("absolute+exact"));
    }

    #[test]
    fn trim_scrub_keeps_one_seek_in_flight_and_only_the_newest_target() {
        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);

        // The first target is queued for the writer.
        let first = lock(&shared.position_gate).begin();
        shared
            .enqueue_latest_seek(
                encode_seek(1.0, SeekMode::Keyframes, first).unwrap(),
                Outbound::position_probe(Some(first)),
            )
            .unwrap();

        // Simulate the writer handing the seek to mpv.
        {
            let mut outbox = lock(&shared.outbox);
            let index = outbox
                .queue
                .iter()
                .position(|item| item.kind == OutboundKind::Seek)
                .unwrap();
            outbox.queue.remove(index);
            let mut gate = lock(&shared.seek_gate);
            gate.in_flight = true;
            gate.in_flight_since = Some(Instant::now());
        }

        // Pointer-rate targets replace one another; none is written while the
        // previous seek is still in mpv.
        for target in [2.0_f64, 3.0, 4.0] {
            let generation = lock(&shared.position_gate).begin();
            shared
                .enqueue_latest_seek(
                    encode_seek(target, SeekMode::Keyframes, generation).unwrap(),
                    Outbound::position_probe(Some(generation)),
                )
                .unwrap();
            assert!(
                !lock(&shared.outbox)
                    .queue
                    .iter()
                    .any(|item| item.kind == OutboundKind::Seek),
                "a seek was written while another was in flight"
            );
        }
        {
            let gate = lock(&shared.seek_gate);
            assert_eq!(gate.coalesced, 3);
            let (seek, _) = gate.pending.as_ref().expect("newest target is pending");
            assert_eq!(seek.parts[1], json!(4.0));
        }

        // mpv confirms the in-flight seek; only the newest target is written.
        shared.settle_seek();
        let outbox = lock(&shared.outbox);
        let seeks = outbox
            .queue
            .iter()
            .filter(|item| item.kind == OutboundKind::Seek)
            .collect::<Vec<_>>();
        assert_eq!(seeks.len(), 1);
        assert_eq!(seeks[0].parts[1], json!(4.0));
        assert_eq!(seeks[0].parts[2], json!("absolute+keyframes"));
        assert!(!lock(&shared.seek_gate).in_flight);
    }

    #[test]
    fn trim_scrub_write_rate_is_bounded_by_seek_completion() {
        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);
        let mut written = 0_u32;
        // Two seconds of a 30 Hz trim drag.
        for step in 0..60 {
            let generation = lock(&shared.position_gate).begin();
            shared
                .enqueue_latest_seek(
                    encode_seek(step as f64 * 0.05, SeekMode::Keyframes, generation).unwrap(),
                    Outbound::position_probe(Some(generation)),
                )
                .unwrap();

            // Simulated writer: emit at most one seek while none is in flight.
            {
                let mut outbox = lock(&shared.outbox);
                let mut gate = lock(&shared.seek_gate);
                if !gate.in_flight
                    && let Some(index) = outbox
                        .queue
                        .iter()
                        .position(|item| item.kind == OutboundKind::Seek)
                {
                    outbox.queue.remove(index);
                    if let Some(probe) = outbox
                        .queue
                        .iter()
                        .position(|item| item.kind == OutboundKind::PositionProbe)
                    {
                        outbox.queue.remove(probe);
                    }
                    gate.in_flight = true;
                    gate.in_flight_since = Some(Instant::now());
                    written += 1;
                }
            }

            // mpv confirms a seek roughly every 100 ms (3 UI steps at 30 Hz).
            if step % 3 == 2 {
                shared.settle_seek();
            }
        }
        // Without the gate this would be 60 writes (one per UI frame).
        assert!(written <= 22, "wrote {written} seeks in 2 s");
        assert!(written >= 8, "wrote {written} seeks in 2 s");
        assert!(shared.seek_coalesced() >= 30);
    }

    #[test]
    fn stalled_seek_releases_the_newest_waiting_target() {
        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);
        let generation = lock(&shared.position_gate).begin();
        {
            let mut gate = lock(&shared.seek_gate);
            gate.in_flight = true;
            gate.in_flight_since = Some(
                Instant::now()
                    .checked_sub(SEEK_STALL_TIMEOUT + Duration::from_millis(10))
                    .expect("clock supports the timeout"),
            );
            gate.pending = Some((
                encode_seek(7.0, SeekMode::Exact, generation).unwrap(),
                Outbound::position_probe(Some(generation)),
            ));
        }
        shared.release_stalled_seek();
        let outbox = lock(&shared.outbox);
        let seeks = outbox
            .queue
            .iter()
            .filter(|item| item.kind == OutboundKind::Seek)
            .collect::<Vec<_>>();
        assert_eq!(seeks.len(), 1);
        assert_eq!(seeks[0].parts[1], json!(7.0));
        assert!(!lock(&shared.seek_gate).in_flight);
        assert!(lock(&shared.seek_gate).pending.is_none());
    }

    #[test]
    fn stale_positions_are_ignored_until_the_latest_probe_settles() {
        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);
        let older = lock(&shared.position_gate).begin();
        let latest = lock(&shared.position_gate).begin();

        process_property(&shared, &json!({"name": "time-pos", "data": 4.0}));
        assert!(shared.take_event().is_none());

        lock(&shared.pending).add_request(
            41,
            PendingRequest {
                label: POSITION_PROBE_LABEL.into(),
                position_generation: Some(older),
            },
        );
        process_response(
            &shared,
            &json!({"request_id": 41, "error": "success", "data": 4.0}),
        );
        assert!(shared.take_event().is_none());
        assert_eq!(lock(&shared.snapshot).position, None);

        lock(&shared.pending).add_request(
            42,
            PendingRequest {
                label: POSITION_PROBE_LABEL.into(),
                position_generation: Some(latest),
            },
        );
        process_response(
            &shared,
            &json!({"request_id": 42, "error": "success", "data": 5.0}),
        );
        assert!(matches!(shared.take_event(), Some(Event::Position(value)) if value == 5.0));

        process_property(&shared, &json!({"name": "time-pos", "data": 5.25}));
        assert!(matches!(shared.take_event(), Some(Event::Position(value)) if value == 5.25));
    }

    #[test]
    fn nonnumeric_and_error_probe_replies_settle_the_latest_generation() {
        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);
        let generation = lock(&shared.position_gate).begin();
        lock(&shared.pending).add_request(
            51,
            PendingRequest {
                label: POSITION_PROBE_LABEL.into(),
                position_generation: Some(generation),
            },
        );
        process_response(
            &shared,
            &json!({"request_id": 51, "error": "success", "data": null}),
        );
        assert!(lock(&shared.position_gate).accepts_property());
        assert_eq!(lock(&shared.snapshot).position, None);
        assert!(shared.take_event().is_none());
        process_property(&shared, &json!({"name": "time-pos", "data": 2.5}));
        assert!(matches!(shared.take_event(), Some(Event::Position(value)) if value == 2.5));

        let generation = lock(&shared.position_gate).begin();
        lock(&shared.pending).add_request(
            52,
            PendingRequest {
                label: POSITION_PROBE_LABEL.into(),
                position_generation: Some(generation),
            },
        );
        process_response(
            &shared,
            &json!({"request_id": 52, "error": "property unavailable"}),
        );
        assert!(lock(&shared.position_gate).accepts_property());
        assert!(
            matches!(shared.take_event(), Some(Event::Error(message)) if message.contains("property unavailable"))
        );
    }

    #[test]
    fn stale_file_loaded_events_do_not_settle_a_newer_source() {
        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);
        let latest = lock(&shared.position_gate).begin();
        lock(&shared.load_pending).replace(PendingLoad {
            seek: None,
            position_generation: latest,
            playlist_entry_id: Some(2),
        });

        process_message(
            &shared,
            &json!({"event": "start-file", "playlist_entry_id": 1}),
        );
        process_message(&shared, &json!({"event": "file-loaded"}));
        assert!(lock(&shared.load_pending).is_some());
        assert!(!lock(&shared.position_gate).accepts_property());

        process_message(
            &shared,
            &json!({"event": "start-file", "playlist_entry_id": 2}),
        );
        process_message(&shared, &json!({"event": "file-loaded"}));
        assert!(lock(&shared.load_pending).is_none());
        assert!(lock(&shared.position_gate).accepts_property());
    }

    #[test]
    fn stale_end_file_event_does_not_clear_a_newer_source() {
        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);
        let latest = lock(&shared.position_gate).begin();
        lock(&shared.snapshot).loading = true;
        lock(&shared.active_playlist_entry).replace(1);
        lock(&shared.load_pending).replace(PendingLoad {
            seek: None,
            position_generation: latest,
            playlist_entry_id: Some(2),
        });

        process_message(
            &shared,
            &json!({
                "event": "end-file",
                "reason": "error",
                "playlist_entry_id": 1
            }),
        );

        assert!(lock(&shared.load_pending).is_some());
        assert_eq!(*lock(&shared.active_playlist_entry), Some(1));
        assert!(lock(&shared.snapshot).loading);
        assert!(!shared.ended.load(Ordering::SeqCst));
        assert!(shared.take_event().is_none());
    }

    #[test]
    fn matching_end_file_event_finishes_the_current_source() {
        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);
        lock(&shared.snapshot).loading = true;
        lock(&shared.active_playlist_entry).replace(2);

        process_message(
            &shared,
            &json!({
                "event": "end-file",
                "reason": "eof",
                "playlist_entry_id": 2
            }),
        );

        assert_eq!(*lock(&shared.active_playlist_entry), None);
        assert!(!lock(&shared.snapshot).loading);
        assert!(shared.ended.load(Ordering::SeqCst));
        assert!(matches!(shared.take_event(), Some(Event::EndOfFile)));
    }

    #[test]
    fn position_events_keep_only_the_latest_across_other_events() {
        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);
        shared.push(Event::Position(1.0));
        shared.push(Event::Paused(true));
        shared.push(Event::Position(2.0));

        let events = &lock(&shared.events).queue;
        assert_eq!(events.len(), 2);
        assert!(matches!(events[0], Event::Paused(true)));
        assert!(matches!(events[1], Event::Position(value) if value == 2.0));
    }

    #[test]
    fn normalized_volume_converts_to_percent() {
        assert_eq!(volume_percent_from_fraction(0.5), 50.0);
        assert_eq!(volume_percent_from_fraction(1.0), 100.0);
        assert_eq!(volume_percent_from_fraction(-3.0), 0.0);
        assert_eq!(volume_percent_from_fraction(f64::NAN), 0.0);
    }

    #[test]
    fn track_list_keeps_audio_metadata_and_skips_unknown_types() {
        let value = json!([
            {"id": 1, "type": "video", "codec": "h264", "selected": true, "demux-w": 2560, "demux-h": 1440, "demux-fps": 59.94},
            {"id": 2, "type": "audio", "title": "Game", "lang": "eng", "codec": "aac", "selected": true, "demux-channel-count": 2, "demux-samplerate": 48000},
            {"id": 3, "type": "audio", "title": "Microphone", "selected": false, "external": true},
            {"id": 4, "type": "sub", "title": "English", "lang": "eng"},
            {"id": 5, "type": "attachment"}
        ]);
        let tracks = parse_tracks(&value);
        assert_eq!(tracks.len(), 4);
        assert_eq!(tracks[0].kind, TrackKind::Video);
        assert_eq!(tracks[0].width, Some(2560));
        assert_eq!(tracks[1].title.as_deref(), Some("Game"));
        assert_eq!(tracks[1].channels, Some(2));
        assert_eq!(tracks[1].sample_rate, Some(48_000));
        assert!(tracks[2].external);
        assert_eq!(tracks[3].kind, TrackKind::Subtitle);
    }

    #[test]
    fn track_ids_handle_mpv_disable_marker() {
        assert_eq!(parse_track_id(&json!(7)), Some(7));
        assert_eq!(parse_track_id(&json!("no")), Some(-1));
        assert_eq!(parse_track_id(&json!(false)), Some(-1));
        assert_eq!(parse_track_id(&json!(null)), None);
    }

    #[test]
    fn diagnostics_only_report_hardware_when_the_decoder_is_active() {
        let mut diagnostics = Diagnostics {
            hardware_requested: true,
            preferred_decoder: "d3d11va,auto-safe".into(),
            ..Diagnostics::default()
        };
        assert!(!diagnostics.hardware_active());
        diagnostics.active_decoder = Some("no".into());
        assert!(!diagnostics.hardware_active());
        diagnostics.active_decoder = Some("d3d11va".into());
        assert!(diagnostics.hardware_active());
        assert!(diagnostics.decoder_label().contains("hardware"));
        diagnostics.video_output = Some("gpu-next".into());
        diagnostics.gpu_context = Some("d3d11".into());
        assert_eq!(diagnostics.renderer_label(), "gpu-next (d3d11)");
    }

    #[test]
    fn player_can_move_between_threads() {
        fn assert_send<T: Send>() {}
        assert_send::<Player>();
        assert_send::<Event>();
    }

    #[test]
    fn position_probe_updates_the_playhead_after_a_step() {
        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);
        lock(&shared.pending).add(42, POSITION_PROBE_LABEL.into());
        process_response(
            &shared,
            &json!({"request_id": 42, "error": "success", "data": 1.5}),
        );
        assert_eq!(lock(&shared.snapshot).position, Some(1.5));
        assert!(matches!(shared.take_event(), Some(Event::Position(position)) if position == 1.5));
    }

    #[test]
    fn event_queue_is_bounded_and_keeps_lifecycle_errors() {
        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);
        for index in 0..10_000 {
            shared.push(Event::Position(index as f64));
        }
        assert_eq!(lock(&shared.events).queue.len(), 1);
        assert!(matches!(shared.take_event(), Some(Event::Position(value)) if value == 9_999.0));

        let shared = Shared::new(true, Arc::new(Mutex::new(VecDeque::new())), 1);
        for index in 0..EVENT_QUEUE_LIMIT {
            shared.push(Event::Error(format!("e{index}")));
        }
        for index in 0..100 {
            shared.push(Event::Position(index as f64));
        }
        let queue = lock(&shared.events);
        assert_eq!(queue.queue.len(), EVENT_QUEUE_LIMIT);
        assert_eq!(
            queue
                .queue
                .iter()
                .filter(|event| matches!(event, Event::Position(_)))
                .count(),
            1
        );
        match queue.queue.front() {
            Some(Event::Error(text)) => assert_eq!(text, "e1"),
            other => panic!("unexpected front event: {other:?}"),
        }
        assert!(matches!(queue.queue.back(), Some(Event::Position(position)) if *position == 99.0));
        drop(queue);

        shared.push(Event::Error("last".into()));
        let queue = lock(&shared.events);
        assert_eq!(queue.queue.len(), EVENT_QUEUE_LIMIT);
        assert!(
            queue
                .queue
                .iter()
                .all(|event| !matches!(event, Event::Position(_)))
        );
        assert!(matches!(queue.queue.back(), Some(Event::Error(text)) if text == "last"));
    }

    #[test]
    fn complete_lines_are_drained_without_blocking_reads() {
        let mut pending = b"{\"a\":1}\nsecond\r\nthird".to_vec();
        let (lines, overflow) = drain_complete_lines(&mut pending, 1024);
        assert!(!overflow);
        assert_eq!(lines, vec![b"{\"a\":1}".to_vec(), b"second".to_vec()]);
        assert_eq!(pending, b"third");
        pending.push(b'\n');
        let (lines, overflow) = drain_complete_lines(&mut pending, 1024);
        assert!(!overflow);
        assert_eq!(lines, vec![b"third".to_vec()]);
        assert!(pending.is_empty());

        let mut pending = vec![b'x'; 64];
        pending.push(b'\n');
        let (lines, overflow) = drain_complete_lines(&mut pending, 8);
        assert!(overflow);
        assert!(lines.is_empty());
        assert!(pending.is_empty());

        let mut pending = vec![b'x'; 64];
        let (lines, overflow) = drain_complete_lines(&mut pending, 8);
        assert!(overflow);
        assert!(lines.is_empty());
        assert!(pending.is_empty());
    }

    #[test]
    fn truncation_preserves_utf8_boundaries() {
        let text = truncate_chars("héllo wörld", 5);
        assert!(text.starts_with("héllo"));
        assert_eq!(text.chars().count(), 6);
    }
}
