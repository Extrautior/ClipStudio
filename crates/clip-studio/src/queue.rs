//! Persistent, non-blocking Fireshare upload jobs.
//!
//! The queue owns upload state and retry policy.  A [`UploadTransport`]
//! implementation maps the semantic operations used here onto the FireShare
//! client.  This boundary keeps the state machine testable with local fixtures
//! and prevents credentials from entering persisted job data.

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, TimeZone, Utc};
use reqwest::Url;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;

use crate::fireshare::{
    ChunkOutcome as FireShareChunkOutcome, ChunkPlan, DEFAULT_CHUNK_BYTES, ExistingMedia,
    FireshareClient, FireshareError, MAX_CHUNKS, MediaAvailability, MediaHash, MediaKind,
    UploadMetadata as FireShareUploadMetadata, UploadOutcome as FireShareUploadOutcome,
    media_identity,
};

/// Stable identifier for one persistent upload job.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct JobId(String);

impl JobId {
    pub fn new() -> Self {
        Self(Uuid::new_v4().to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for JobId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The durable state of an upload job.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadStatus {
    Pending,
    Uploading,
    Processing,
    Completed,
    Failed,
    Paused,
    Canceled,
}

impl UploadStatus {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Pending | Self::Uploading | Self::Processing)
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Uploading => "uploading",
            Self::Processing => "processing",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Paused => "paused",
            Self::Canceled => "canceled",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "pending" => Ok(Self::Pending),
            "uploading" => Ok(Self::Uploading),
            "processing" => Ok(Self::Processing),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "paused" => Ok(Self::Paused),
            "canceled" => Ok(Self::Canceled),
            other => bail!("Unknown persisted upload status {other:?}"),
        }
    }
}

impl fmt::Display for UploadStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// What the user asked to have happen with the rendered clip.
///
/// `ShareOnly` renders into a managed temporary directory; that copy is owned
/// by the job and is removed after FireShare confirms the upload. The other
/// options never delete a file the user asked to keep.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryOption {
    /// Export to the user's output folder. Nothing is uploaded.
    SaveToDisk,
    /// Export to the output folder and upload the export.
    #[default]
    SaveAndShare,
    /// Render a temporary export, upload it, and remove the generated copy.
    ShareOnly,
    /// Upload the recording's own file without rendering an export.
    UploadOriginal,
}

impl DeliveryOption {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SaveToDisk => "save_to_disk",
            Self::SaveAndShare => "save_and_share",
            Self::ShareOnly => "share_only",
            Self::UploadOriginal => "upload_original",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "save_to_disk" => Ok(Self::SaveToDisk),
            "save_and_share" => Ok(Self::SaveAndShare),
            "share_only" => Ok(Self::ShareOnly),
            "upload_original" => Ok(Self::UploadOriginal),
            other => bail!("Unknown persisted delivery option {other:?}"),
        }
    }

    /// Short label used by the Uploads screen and the export dialog.
    pub fn label(self) -> &'static str {
        match self {
            Self::SaveToDisk => "Saved to disk",
            Self::SaveAndShare => "Saved and shared",
            Self::ShareOnly => "Shared · no local copy",
            Self::UploadOriginal => "Original uploaded",
        }
    }

    pub fn is_share(self) -> bool {
        matches!(self, Self::SaveAndShare | Self::ShareOnly)
    }

    pub fn is_upload(self) -> bool {
        self != Self::SaveToDisk
    }

    /// `ShareOnly` renders into a temporary export directory owned by the job.
    pub fn uses_owned_export(self) -> bool {
        self == Self::ShareOnly
    }
}

impl fmt::Display for DeliveryOption {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Precise phase of a job, finer than [`UploadStatus`].
///
/// Rendering is persisted so a restart can report an interrupted render
/// instead of silently losing the row. The worker only processes rows whose
/// status is active and whose `next_attempt_at` has arrived, so a rendering
/// row (status `pending`, stage `rendering`, far-future wake) is never uploaded.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStage {
    #[default]
    Queued,
    Rendering,
    Preparing,
    Uploading,
    Waiting,
    Completed,
    Failed,
    Cancelled,
}

impl JobStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Rendering => "rendering",
            Self::Preparing => "preparing",
            Self::Uploading => "uploading",
            Self::Waiting => "waiting",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "queued" => Ok(Self::Queued),
            "rendering" => Ok(Self::Rendering),
            "preparing" => Ok(Self::Preparing),
            "uploading" => Ok(Self::Uploading),
            "waiting" => Ok(Self::Waiting),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" | "canceled" => Ok(Self::Cancelled),
            other => bail!("Unknown persisted job stage {other:?}"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Rendering => "Rendering",
            Self::Preparing => "Preparing upload",
            Self::Uploading => "Uploading",
            Self::Waiting => "Waiting for server",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Rendering | Self::Preparing | Self::Uploading | Self::Waiting
        )
    }
}

impl fmt::Display for JobStage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Live, in-memory transfer counters for one job.
///
/// The transport updates `uploaded` as the request body reader is consumed,
/// so this reflects bytes handed to the socket rather than a planned total.
/// It is deliberately not persisted: after a restart the durable
/// `uploaded_bytes` from the last confirmed chunk is used instead.
#[derive(Debug)]
pub struct LiveProgress {
    uploaded: Arc<AtomicU64>,
    total: AtomicU64,
    cancelled: Arc<AtomicBool>,
}

impl LiveProgress {
    fn new(total: u64) -> Self {
        Self {
            uploaded: Arc::new(AtomicU64::new(0)),
            total: AtomicU64::new(total),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn snapshot(&self) -> LiveProgressSnapshot {
        LiveProgressSnapshot {
            uploaded_bytes: self.uploaded.load(Ordering::Acquire),
            total_bytes: self.total.load(Ordering::Acquire),
            cancelled: self.cancelled.load(Ordering::Acquire),
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    fn reset(&self, total: u64) {
        self.total.store(total, Ordering::Release);
        self.uploaded.store(0, Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LiveProgressSnapshot {
    pub uploaded_bytes: u64,
    pub total_bytes: u64,
    pub cancelled: bool,
}

/// Sink handed to an [`UploadTransport`] so a blocking transfer can report
/// how many body bytes it has actually written.
#[derive(Clone, Debug)]
pub struct ProgressSink {
    uploaded: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    base: u64,
}

impl ProgressSink {
    fn new(progress: &Arc<LiveProgress>, base: u64) -> Self {
        Self {
            uploaded: Arc::clone(&progress.uploaded),
            cancel: Arc::clone(&progress.cancelled),
            base,
        }
    }

    /// Records the cumulative body bytes consumed for this transfer step.
    pub fn report(&self, step_bytes: u64) {
        self.uploaded
            .store(self.base.saturating_add(step_bytes), Ordering::Release);
    }

    /// Shared with the live entry so cancellation aborts the reader.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }
}

/// How the current source is sent to FireShare.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadMode {
    WholeFile,
    Chunked,
}

impl UploadMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::WholeFile => "whole_file",
            Self::Chunked => "chunked",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "whole_file" => Ok(Self::WholeFile),
            "chunked" => Ok(Self::Chunked),
            other => bail!("Unknown persisted upload mode {other:?}"),
        }
    }
}

/// User supplied metadata for a new job.  Filesystem paths and server tokens
/// are intentionally separate: credentials live in the FireShare transport.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UploadRequest {
    pub source_path: PathBuf,
    /// Recording shown in Clip Studio when this job was created.  Export jobs
    /// use a different temporary path, so the path alone cannot restore this
    /// association after a restart.
    #[serde(default)]
    pub source_clip_id: Option<String>,
    pub title: Option<String>,
    pub folder: Option<String>,
    pub game_id: Option<i64>,
    pub game: Option<String>,
    pub tag_ids: Vec<i64>,
    /// Original recording time in Unix milliseconds.  The file's modified
    /// time is used when this is absent.
    pub last_modified_ms: Option<i64>,
    /// What the user asked to do with the rendered or original source.
    #[serde(default)]
    pub delivery: DeliveryOption,
}

impl UploadRequest {
    pub fn new(source_path: impl Into<PathBuf>) -> Self {
        Self {
            source_path: source_path.into(),
            source_clip_id: None,
            title: None,
            folder: None,
            game_id: None,
            game: None,
            tag_ids: Vec::new(),
            last_modified_ms: None,
            delivery: DeliveryOption::default(),
        }
    }

    pub fn with_delivery(mut self, delivery: DeliveryOption) -> Self {
        self.delivery = delivery;
        self
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn with_folder(mut self, folder: impl Into<String>) -> Self {
        self.folder = Some(folder.into());
        self
    }
}

/// Parameters for a job created before its export has been rendered.
#[derive(Clone, Debug)]
pub struct RenderUploadRequest {
    /// Destination the exporter will write, and the source the worker uploads
    /// once [`UploadQueue::settle_render`] records the final path.
    pub planned_path: PathBuf,
    pub source_clip_id: Option<String>,
    pub title: Option<String>,
    pub folder: Option<String>,
    pub game_id: Option<i64>,
    pub game: Option<String>,
    pub tag_ids: Vec<i64>,
    pub last_modified_ms: Option<i64>,
    pub delivery: DeliveryOption,
    /// The planned path is a temporary export created and owned by this job,
    /// so it may be removed after a confirmed upload (or on failure).
    pub owned: bool,
}

/// Durable checkpoint for a FireShare chunk set.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UploadCheckpoint {
    pub upload_id: String,
    pub chunk_size: u64,
    pub total_parts: u32,
    pub parts_received: u32,
    pub updated_at: DateTime<Utc>,
}

/// Progress and retry observations exposed to the GUI.
#[derive(Clone, Debug)]
pub struct UploadMetrics {
    pub total_bytes: u64,
    pub uploaded_bytes: u64,
    pub progress: f32,
    pub speed_bps: Option<u64>,
    pub eta_seconds: Option<u64>,
    pub retry_attempts: u32,
    pub consecutive_failures: u32,
    pub checkpoint_restarts: u32,
}

/// One queue entry as rendered by the upload screen.
#[derive(Clone, Debug)]
pub struct UploadJob {
    pub id: JobId,
    pub request: UploadRequest,
    pub status: UploadStatus,
    pub video_id: Option<String>,
    pub upload_mode: Option<UploadMode>,
    pub checkpoint: Option<UploadCheckpoint>,
    pub source_size: u64,
    pub source_modified_ms: Option<i64>,
    pub uploaded_bytes: u64,
    pub speed_bps: Option<u64>,
    pub eta_seconds: Option<u64>,
    pub retry_attempts: u32,
    pub consecutive_failures: u32,
    pub checkpoint_restarts: u32,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub resume_status: Option<UploadStatus>,
    pub share_url: Option<String>,
    pub share_title: Option<String>,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub upload_started_at: Option<DateTime<Utc>>,
    pub accepted_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    /// Durable phase, finer than [`UploadStatus`].
    pub stage: JobStage,
    /// Delivery option selected when the job was created.
    pub delivery: DeliveryOption,
    /// A temporary export created by this job and owned (and therefore
    /// removable) by it. Never a user-selected file.
    pub owned_export_path: Option<PathBuf>,
    /// Size recorded when the owned export was finalized, used to verify the
    /// file before any deletion.
    pub owned_export_size: u64,
    /// The owned export still exists after a failure, cancellation, or a
    /// cleanup that could not run.
    pub owned_export_retained: bool,
    /// Cleanup failure reported after an otherwise successful upload.
    pub cleanup_warning: Option<String>,
}

impl UploadJob {
    pub fn metrics(&self) -> UploadMetrics {
        let total_bytes = self.source_size.max(self.uploaded_bytes);
        let progress = if total_bytes == 0 {
            0.0
        } else {
            (self.uploaded_bytes as f64 / total_bytes as f64).clamp(0.0, 1.0) as f32
        };
        UploadMetrics {
            total_bytes,
            uploaded_bytes: self.uploaded_bytes,
            progress,
            speed_bps: self.speed_bps,
            eta_seconds: self.eta_seconds,
            retry_attempts: self.retry_attempts,
            consecutive_failures: self.consecutive_failures,
            checkpoint_restarts: self.checkpoint_restarts,
        }
    }

    pub fn is_active(&self) -> bool {
        self.status.is_active()
    }
}

/// Aggregate states for the Uploads navigation badge and dashboard.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct QueueMetrics {
    pub pending: usize,
    pub uploading: usize,
    pub processing: usize,
    pub completed: usize,
    pub failed: usize,
    pub paused: usize,
    pub canceled: usize,
}

impl QueueMetrics {
    pub fn active(&self) -> usize {
        self.pending + self.uploading + self.processing
    }
}

/// An owned temporary export still on disk after a failed or cancelled job.
#[derive(Clone, Debug)]
pub struct RetainedExport {
    pub job_id: JobId,
    pub path: PathBuf,
    pub size: u64,
    pub status: UploadStatus,
    pub title: String,
}

/// Result of cleaning up owned temporary exports.
#[derive(Clone, Debug, Default)]
pub struct CleanupReport {
    pub removed: Vec<PathBuf>,
    pub skipped: Vec<(PathBuf, String)>,
    pub warnings: Vec<String>,
}

/// A share link persisted in `upload_shares`, independent of its job row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PersistedShare {
    pub video_id: String,
    pub url: String,
    pub title: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// State-change notification.  Notifications are persisted so a newly opened
/// window can reconstruct recent upload activity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotificationKind {
    Queued,
    UploadStarted,
    Paused,
    Resumed,
    Canceled,
    RetryScheduled,
    Processing,
    Completed,
    DuplicateReused,
    Failed,
    CheckpointExpired,
    /// A render or upload was still marked active when Clip Studio started.
    Interrupted,
}

impl NotificationKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::UploadStarted => "upload_started",
            Self::Paused => "paused",
            Self::Resumed => "resumed",
            Self::Canceled => "canceled",
            Self::RetryScheduled => "retry_scheduled",
            Self::Processing => "processing",
            Self::Completed => "completed",
            Self::DuplicateReused => "duplicate_reused",
            Self::Failed => "failed",
            Self::CheckpointExpired => "checkpoint_expired",
            Self::Interrupted => "interrupted",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "queued" => Ok(Self::Queued),
            "upload_started" => Ok(Self::UploadStarted),
            "paused" => Ok(Self::Paused),
            "resumed" => Ok(Self::Resumed),
            "canceled" => Ok(Self::Canceled),
            "retry_scheduled" => Ok(Self::RetryScheduled),
            "processing" => Ok(Self::Processing),
            "completed" => Ok(Self::Completed),
            "duplicate_reused" => Ok(Self::DuplicateReused),
            "failed" => Ok(Self::Failed),
            "checkpoint_expired" => Ok(Self::CheckpointExpired),
            "interrupted" => Ok(Self::Interrupted),
            other => bail!("Unknown persisted upload notification {other:?}"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct UploadNotification {
    pub id: i64,
    pub job_id: JobId,
    pub kind: NotificationKind,
    pub message: String,
    pub created_at: DateTime<Utc>,
}

/// Metadata captured from the immutable export before uploading.
#[derive(Clone, Debug)]
pub struct UploadMetadata {
    pub file_name: String,
    pub file_size: u64,
    pub title: Option<String>,
    pub folder: Option<String>,
    pub game_id: Option<i64>,
    pub game: Option<String>,
    pub tag_ids: Vec<i64>,
    pub last_modified_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct UploadSource {
    pub path: PathBuf,
    pub file_size: u64,
    pub video_id: String,
    pub last_modified_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct UploadChunk {
    pub upload_id: String,
    pub part: u32,
    pub total_parts: u32,
    pub chunk_size: u64,
    pub offset: u64,
    pub length: u32,
    pub file_size: u64,
}

/// The server-recognized identity and URL returned by FireShare.  `url` may be
/// relative; the queue resolves it against the configured server URL.
#[derive(Clone, Debug)]
pub struct RemoteShare {
    pub url: String,
    pub title: Option<String>,
}

#[derive(Clone, Debug)]
pub enum UploadOutcome {
    Accepted,
    Duplicate(RemoteShare),
}

#[derive(Clone, Debug)]
pub enum ChunkOutcome {
    Partial { received: u32, total: u32 },
    Complete(UploadOutcome),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransportFailureKind {
    /// A network error, timeout, 5xx response or applicable 429.  The same
    /// checkpoint can be resumed after a delay.
    Transient,
    /// Configuration or request error that needs user action.
    Permanent,
    /// FireShare discarded the chunk set or reassembly failed.  A fresh upload
    /// identifier is required.
    RestartRequired,
    /// The user cancelled the job while the request body was in flight.
    Cancelled,
}

/// Errors crossing the transport boundary must already be safe to show and
/// store.  Implementations must never include a bearer token in `message`.
#[derive(Clone, Debug)]
pub struct TransportError {
    pub kind: TransportFailureKind,
    pub message: String,
    pub retry_after: Option<Duration>,
}

impl TransportError {
    pub fn new(kind: TransportFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after: None,
        }
    }

    pub fn transient(message: impl Into<String>) -> Self {
        Self::new(TransportFailureKind::Transient, message)
    }

    pub fn permanent(message: impl Into<String>) -> Self {
        Self::new(TransportFailureKind::Permanent, message)
    }

    pub fn restart_required(message: impl Into<String>) -> Self {
        Self::new(TransportFailureKind::RestartRequired, message)
    }

    pub fn cancelled() -> Self {
        Self::new(
            TransportFailureKind::Cancelled,
            "The transfer was cancelled",
        )
    }

    pub fn with_retry_after(mut self, delay: Duration) -> Self {
        self.retry_after = Some(delay);
        self
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TransportError {}

/// FireShare primitives used by the persistent queue.
///
/// `video_id` must be FireShare's lowercase XXH3-128 identity of the first
/// 16 MiB.  `check_existing` and chunk replies must represent server responses;
/// implementations must not synthesize a share URL on upload acceptance.
pub trait UploadTransport: Send + Sync + 'static {
    fn video_id(&self, source_path: &Path) -> std::result::Result<String, TransportError>;

    fn check_existing(
        &self,
        video_id: &str,
    ) -> std::result::Result<Option<RemoteShare>, TransportError>;

    fn upload_whole(
        &self,
        source: &UploadSource,
        metadata: &UploadMetadata,
        progress: &ProgressSink,
    ) -> std::result::Result<UploadOutcome, TransportError>;

    fn upload_chunk(
        &self,
        source: &UploadSource,
        metadata: &UploadMetadata,
        chunk: &UploadChunk,
        progress: &ProgressSink,
    ) -> std::result::Result<ChunkOutcome, TransportError>;
}

/// Production adapter over the authenticated FireShare client.  Upload jobs in
/// Clip Studio are video jobs, so existence checks use FireShare's `video_id`
/// identity endpoint.
#[derive(Clone, Debug)]
pub struct FireshareUploadTransport {
    client: Arc<FireshareClient>,
    bandwidth_bytes_per_second: Arc<AtomicU64>,
}

impl FireshareUploadTransport {
    pub fn new(client: FireshareClient) -> Self {
        Self {
            client: Arc::new(client),
            bandwidth_bytes_per_second: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn from_shared(client: Arc<FireshareClient>) -> Self {
        Self {
            client,
            bandwidth_bytes_per_second: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Chunk pacing is applied before each transport call.  A value of zero
    /// disables the limit.
    pub fn with_bandwidth(mut self, bytes_per_second: u64) -> Self {
        self.bandwidth_bytes_per_second = Arc::new(AtomicU64::new(bytes_per_second));
        self
    }

    pub fn set_bandwidth(&self, bytes_per_second: u64) {
        self.bandwidth_bytes_per_second
            .store(bytes_per_second, Ordering::Release);
    }

    fn pace(&self, bytes: u64) {
        let bandwidth = self.bandwidth_bytes_per_second.load(Ordering::Acquire);
        if bandwidth > 0 {
            let delay = Duration::from_secs_f64(bytes as f64 / bandwidth as f64);
            thread::sleep(delay.min(Duration::from_secs(30)));
        }
    }
}

impl UploadTransport for FireshareUploadTransport {
    fn video_id(&self, source_path: &Path) -> std::result::Result<String, TransportError> {
        media_identity(source_path)
            .map(|identity| identity.as_str().to_owned())
            .map_err(|error| {
                TransportError::permanent(format!("Read FireShare media identity: {error}"))
            })
    }

    fn check_existing(
        &self,
        video_id: &str,
    ) -> std::result::Result<Option<RemoteShare>, TransportError> {
        let identity = MediaHash::new(video_id).map_err(map_fireshare_error)?;
        self.client
            .exists(MediaKind::Video, &identity)
            .map(|availability| match availability {
                MediaAvailability::Absent => None,
                MediaAvailability::Ready(media) => Some(remote_from_existing(media)),
            })
            .map_err(map_fireshare_error)
    }

    fn upload_whole(
        &self,
        source: &UploadSource,
        metadata: &UploadMetadata,
        progress: &ProgressSink,
    ) -> std::result::Result<UploadOutcome, TransportError> {
        self.pace(source.file_size);
        let identity = MediaHash::new(&source.video_id).map_err(map_fireshare_error)?;
        let metadata = fireshare_metadata(metadata)?;
        let report = progress.clone();
        let cancel = progress.cancel_flag();
        self.client
            .upload_file_with_progress(
                &source.path,
                MediaKind::Video,
                metadata,
                identity,
                Arc::new(move |sent| report.report(sent)),
                cancel,
            )
            .map(outcome_from_fireshare)
            .map_err(|error| map_fireshare_error_with_cancel(error, progress))
    }

    fn upload_chunk(
        &self,
        source: &UploadSource,
        metadata: &UploadMetadata,
        chunk: &UploadChunk,
        progress: &ProgressSink,
    ) -> std::result::Result<ChunkOutcome, TransportError> {
        self.pace(u64::from(chunk.length));
        let plan = ChunkPlan::new(&source.path, chunk.chunk_size, chunk.upload_id.clone())
            .map_err(map_fireshare_error)?;
        if plan.file_size() != chunk.file_size || plan.total_chunks() != chunk.total_parts {
            return Err(TransportError::restart_required(
                "The source no longer matches the persisted FireShare chunk plan",
            ));
        }
        let bytes = plan.read_part(chunk.part).map_err(map_fireshare_error)?;
        if plan.part_len(chunk.part).ok() != Some(chunk.length as usize) {
            return Err(TransportError::restart_required(
                "The persisted chunk length no longer matches the export",
            ));
        }
        let metadata = fireshare_metadata(metadata)?;
        let report = progress.clone();
        let cancel = progress.cancel_flag();
        self.client
            .upload_chunk_with_progress(
                &plan,
                chunk.part,
                bytes,
                &metadata,
                Arc::new(move |sent| report.report(sent)),
                cancel,
            )
            .map(|outcome| match outcome {
                FireShareChunkOutcome::Partial(progress) => ChunkOutcome::Partial {
                    received: progress.received,
                    total: progress.total,
                },
                FireShareChunkOutcome::Completed(outcome) => {
                    ChunkOutcome::Complete(outcome_from_fireshare(outcome))
                }
            })
            .map_err(|error| map_fireshare_error_with_cancel(error, progress))
    }
}

fn fireshare_metadata(
    metadata: &UploadMetadata,
) -> std::result::Result<FireShareUploadMetadata, TransportError> {
    let game_id = metadata
        .game_id
        .map(u64::try_from)
        .transpose()
        .map_err(|_| TransportError::permanent("FireShare game IDs must be non-negative"))?;
    let tag_ids = metadata
        .tag_ids
        .iter()
        .map(|value| {
            u64::try_from(*value)
                .map_err(|_| TransportError::permanent("FireShare tag IDs must be non-negative"))
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let last_modified_ms = metadata
        .last_modified_ms
        .map(u64::try_from)
        .transpose()
        .map_err(|_| TransportError::permanent("The recording date predates the Unix epoch"))?;
    Ok(FireShareUploadMetadata {
        title: metadata.title.clone(),
        folder: metadata.folder.clone(),
        game_id,
        game: metadata.game.clone(),
        tag_ids,
        last_modified_ms,
    })
}

fn outcome_from_fireshare(outcome: FireShareUploadOutcome) -> UploadOutcome {
    match outcome {
        FireShareUploadOutcome::Accepted(_) => UploadOutcome::Accepted,
        FireShareUploadOutcome::AlreadyExists(media) => {
            UploadOutcome::Duplicate(remote_from_existing(media))
        }
    }
}

fn remote_from_existing(media: ExistingMedia) -> RemoteShare {
    RemoteShare {
        url: media.share_url.to_string(),
        title: (!media.title.trim().is_empty()).then_some(media.title),
    }
}

fn map_fireshare_error(error: FireshareError) -> TransportError {
    let kind = match &error {
        FireshareError::ChunkSetLost { .. } => TransportFailureKind::RestartRequired,
        FireshareError::Cancelled => TransportFailureKind::Cancelled,
        FireshareError::Http {
            status: 500,
            message: Some(message),
            ..
        } if message.contains("File size mismatch after reassembly") => {
            TransportFailureKind::RestartRequired
        }
        _ if error.is_retryable() => TransportFailureKind::Transient,
        _ => TransportFailureKind::Permanent,
    };
    let retry_after = error.retry_after();
    TransportError {
        kind,
        message: error.to_string(),
        retry_after,
    }
}

/// A reader abort raises a transport error; the live cancellation flag is the
/// authoritative signal, so a cancelled transfer is never mistaken for a
/// transient network failure.
fn map_fireshare_error_with_cancel(
    error: FireshareError,
    progress: &ProgressSink,
) -> TransportError {
    if progress.is_cancelled() || matches!(error, FireshareError::Cancelled) {
        return TransportError::cancelled();
    }
    map_fireshare_error(error)
}

/// Queue behavior that is safe to tune without changing the database schema.
#[derive(Clone, Debug)]
pub struct UploadQueueConfig {
    /// Origin used to turn server-returned `/w/id` links into clickable URLs.
    pub server_url: String,
    pub chunk_size: u64,
    /// Files no larger than this are sent as one multipart request.  Set to zero
    /// to use a resumable one-part chunk upload for every file.
    pub single_upload_threshold: u64,
    pub max_transient_failures: u32,
    pub initial_retry_delay: Duration,
    pub max_retry_delay: Duration,
    pub checkpoint_ttl: Duration,
    pub max_checkpoint_restarts: u32,
    pub initial_poll_delay: Duration,
    pub max_poll_delay: Duration,
    pub processing_timeout: Duration,
    pub notification_limit: usize,
    pub idle_wait: Duration,
    /// Root of the managed temporary export directories. A job owns
    /// `<root>/<job-id>/<file>`; nothing outside it is ever deleted.
    pub temp_export_root: Option<PathBuf>,
}

impl UploadQueueConfig {
    pub fn new(server_url: impl Into<String>) -> Self {
        Self {
            server_url: server_url.into(),
            chunk_size: DEFAULT_CHUNK_BYTES,
            single_upload_threshold: 2 * 1024 * 1024,
            max_transient_failures: 8,
            initial_retry_delay: Duration::from_secs(2),
            max_retry_delay: Duration::from_secs(5 * 60),
            checkpoint_ttl: Duration::from_secs(23 * 60 * 60),
            max_checkpoint_restarts: 4,
            initial_poll_delay: Duration::from_secs(2),
            max_poll_delay: Duration::from_secs(30),
            processing_timeout: Duration::from_secs(60 * 60),
            notification_limit: 1_000,
            idle_wait: Duration::from_secs(60),
            temp_export_root: None,
        }
    }

    fn validate(&self) -> Result<Url> {
        ensure!(self.chunk_size > 0, "FireShare chunk size must be positive");
        ensure!(
            self.max_transient_failures > 0,
            "At least one transient upload attempt must be allowed"
        );
        ensure!(
            self.notification_limit > 0,
            "The upload notification limit must be positive"
        );
        ensure!(
            self.initial_poll_delay > Duration::ZERO && self.max_poll_delay > Duration::ZERO,
            "Upload polling delays must be positive"
        );
        ensure!(
            self.checkpoint_ttl > Duration::ZERO,
            "The FireShare checkpoint lifetime must be positive"
        );
        ensure!(
            self.processing_timeout > Duration::ZERO,
            "The FireShare processing deadline must be positive"
        );
        let mut url = Url::parse(&self.server_url).context("Parse the FireShare server URL")?;
        ensure!(
            matches!(url.scheme(), "http" | "https") && url.host().is_some(),
            "The FireShare server URL must use http or https and include a host"
        );
        url.set_query(None);
        url.set_fragment(None);
        if !url.path().ends_with('/') {
            let path = format!("{}/", url.path());
            url.set_path(&path);
        }
        Ok(url)
    }
}

struct Shared {
    db: Mutex<Connection>,
    runtime: RwLock<QueueRuntime>,
    stop: AtomicBool,
    wake_state: Mutex<bool>,
    wake: Condvar,
    subscribers: Mutex<Vec<mpsc::SyncSender<UploadNotification>>>,
    /// Live byte counters for active transfers, keyed by job id. Never
    /// persisted; cleared when a job settles.
    live: Mutex<HashMap<String, Arc<LiveProgress>>>,
}

struct QueueRuntime {
    transport: Arc<dyn UploadTransport>,
    config: UploadQueueConfig,
    base_url: Url,
}

impl Shared {
    fn database(&self) -> MutexGuard<'_, Connection> {
        recover_lock(&self.db)
    }

    fn runtime(&self) -> RwLockReadGuard<'_, QueueRuntime> {
        self.runtime
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn settings(&self) -> UploadQueueConfig {
        self.runtime().config.clone()
    }

    fn upload_transport(&self) -> Arc<dyn UploadTransport> {
        Arc::clone(&self.runtime().transport)
    }

    fn live_entry(&self, id: &JobId) -> Option<Arc<LiveProgress>> {
        recover_lock(&self.live).get(id.as_str()).cloned()
    }

    fn ensure_live(&self, id: &JobId, total: u64) -> Arc<LiveProgress> {
        let mut live = recover_lock(&self.live);
        live.entry(id.as_str().to_owned())
            .or_insert_with(|| Arc::new(LiveProgress::new(total)))
            .clone()
    }

    fn clear_live(&self, id: &JobId) {
        recover_lock(&self.live).remove(id.as_str());
    }

    fn cancel_live(&self, id: &JobId) {
        if let Some(entry) = self.live_entry(id) {
            entry.cancel();
        }
    }

    fn temp_export_root(&self) -> Option<PathBuf> {
        self.settings().temp_export_root
    }

    fn wake_worker(&self) {
        *recover_lock(&self.wake_state) = true;
        self.wake.notify_all();
    }

    fn wait_for_work(&self, delay: Duration) {
        let state = recover_lock(&self.wake_state);
        let (mut state, _) = self
            .wake
            .wait_timeout_while(state, delay, |wake| {
                !*wake && !self.stop.load(Ordering::Acquire)
            })
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *state = false;
    }

    fn emit(
        &self,
        job_id: &JobId,
        kind: NotificationKind,
        message: impl Into<String>,
    ) -> Result<()> {
        let message = message.into();
        let created_at = now_ms();
        let id = {
            let connection = self.database();
            connection.execute(
                "INSERT INTO upload_notifications
                 (job_id, kind, message, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![job_id.as_str(), kind.as_str(), message, created_at],
            )?;
            let id = connection.last_insert_rowid();
            let limit = i64::try_from(self.runtime().config.notification_limit).unwrap_or(i64::MAX);
            connection.execute(
                "DELETE FROM upload_notifications
                 WHERE id NOT IN (
                     SELECT id FROM upload_notifications ORDER BY id DESC LIMIT ?1
                 )",
                [limit],
            )?;
            id
        };
        let notification = UploadNotification {
            id,
            job_id: job_id.clone(),
            kind,
            message,
            created_at: time_from_ms(created_at),
        };
        recover_lock(&self.subscribers).retain(|sender| {
            match sender.try_send(notification.clone()) {
                Ok(()) | Err(mpsc::TrySendError::Full(_)) => true,
                Err(mpsc::TrySendError::Disconnected(_)) => false,
            }
        });
        Ok(())
    }

    fn normalized_share_url(&self, value: &str) -> Result<String> {
        let runtime = self.runtime();
        let base_url = &runtime.base_url;
        let raw = value.trim();
        ensure!(!raw.is_empty(), "FireShare returned an empty share URL");
        ensure!(
            !raw.starts_with("//"),
            "FireShare returned a protocol-relative share URL"
        );
        let url = if raw.starts_with('/') {
            let mut url = base_url.clone();
            let base_path = url.path().trim_end_matches('/');
            url.set_path(&format!("{base_path}{raw}"));
            url
        } else {
            base_url
                .join(raw)
                .context("Resolve the FireShare share URL")?
        };
        ensure!(
            matches!(url.scheme(), "http" | "https") && url.host().is_some(),
            "FireShare returned a share URL that is not HTTP(S)"
        );
        Ok(url.into())
    }
}

/// Persistent upload queue.  All public operations return promptly; network
/// work takes place on the owned background thread.
pub struct UploadQueue {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    worker_lease: Option<WorkerLease>,
}

impl UploadQueue {
    /// Opens the queue tables in `data_dir/studio.sqlite3` and begins resuming
    /// durable jobs.  The database may be shared with the rest of Clip Studio.
    pub fn open(
        data_dir: impl AsRef<Path>,
        config: UploadQueueConfig,
        transport: Arc<dyn UploadTransport>,
    ) -> Result<Self> {
        let base_url = config.validate()?;
        let data_dir = data_dir.as_ref();
        std::fs::create_dir_all(data_dir).context("Create the Clip Studio data directory")?;
        let data_dir =
            std::fs::canonicalize(data_dir).context("Resolve the Clip Studio data directory")?;
        let worker_lease = WorkerLease::acquire(&data_dir)?;
        let connection = Connection::open(data_dir.join("studio.sqlite3"))
            .context("Open the persistent upload queue")?;
        connection.busy_timeout(Duration::from_secs(5))?;
        initialize_schema(&connection)?;
        recover_interrupted_jobs(&connection, config.temp_export_root.as_deref())?;

        let shared = Arc::new(Shared {
            db: Mutex::new(connection),
            runtime: RwLock::new(QueueRuntime {
                transport,
                config,
                base_url,
            }),
            stop: AtomicBool::new(false),
            wake_state: Mutex::new(false),
            wake: Condvar::new(),
            subscribers: Mutex::new(Vec::new()),
            live: Mutex::new(HashMap::new()),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("NoiseToggle-FireShareUploads".into())
            .spawn(move || run_worker(worker_shared))
            .context("Start the FireShare upload worker")?;
        Ok(Self {
            shared,
            worker: Some(worker),
            worker_lease: Some(worker_lease),
        })
    }

    /// Applies new server settings to the existing worker.  Keeping one worker
    /// ensures that a token or chunk-size change cannot process the same
    /// durable job twice.  Reconfiguration waits for an in-flight transport
    /// call, then applies before the next job step.
    pub fn reconfigure(
        &self,
        config: UploadQueueConfig,
        transport: Arc<dyn UploadTransport>,
    ) -> Result<()> {
        let base_url = config.validate()?;
        let mut runtime = self
            .shared
            .runtime
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *runtime = QueueRuntime {
            transport,
            config,
            base_url,
        };
        drop(runtime);
        self.shared.wake_worker();
        Ok(())
    }

    /// Saves a job before waking the worker.  Completed exports are expected;
    /// an absent or non-file source is rejected immediately.
    pub fn enqueue(&self, request: UploadRequest) -> Result<JobId> {
        let source = std::fs::canonicalize(&request.source_path)
            .with_context(|| format!("Resolve upload source {}", request.source_path.display()))?;
        ensure!(
            std::fs::metadata(&source)?.is_file(),
            "The upload source must be a file"
        );
        let mut request = request;
        request.source_path = source;
        if let Some(existing) = self.active_job_for_source(&request.source_path)? {
            return Ok(existing);
        }
        let id = JobId::new();
        let created_at = now_ms();
        let source_size = std::fs::metadata(&request.source_path)?.len();
        self.shared.database().execute(
            "INSERT INTO upload_jobs
             (id, request_json, status, stage, delivery, source_path, source_clip_id,
              source_size, total_bytes, created_at, updated_at)
             VALUES (?1, ?2, 'pending', 'queued', ?3, ?4, ?5, ?6, ?6, ?7, ?7)",
            params![
                id.as_str(),
                serde_json::to_string(&request)?,
                request.delivery.as_str(),
                request.source_path.to_string_lossy().into_owned(),
                request.source_clip_id.as_deref(),
                sql_u64(source_size)?,
                created_at
            ],
        )?;
        self.shared
            .emit(&id, NotificationKind::Queued, "Upload queued")?;
        self.shared.wake_worker();
        Ok(id)
    }

    pub fn job(&self, id: &JobId) -> Result<Option<UploadJob>> {
        load_job(&self.shared.database(), id)
    }

    pub fn list_jobs(&self) -> Result<Vec<UploadJob>> {
        load_jobs(&self.shared.database(), None)
    }

    /// Returns the active job already uploading `path`, if any.
    ///
    /// Double-clicks and repeated "upload" clicks focus the existing transfer
    /// instead of queueing the same file twice.
    pub fn active_job_for_source(&self, path: &Path) -> Result<Option<JobId>> {
        let id = self
            .shared
            .database()
            .query_row(
                "SELECT id FROM upload_jobs
                 WHERE status IN ('pending', 'uploading', 'processing')
                   AND source_path = ?1
                 ORDER BY created_at ASC LIMIT 1",
                [path.to_string_lossy().into_owned()],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(id.map(JobId))
    }

    /// Returns an active job for the same recording and delivery option.
    pub fn active_job_for_clip(
        &self,
        clip_id: &str,
        delivery: DeliveryOption,
    ) -> Result<Option<JobId>> {
        let id = self
            .shared
            .database()
            .query_row(
                "SELECT id FROM upload_jobs
                 WHERE status IN ('pending', 'uploading', 'processing')
                   AND delivery = ?1 AND source_clip_id = ?2
                 ORDER BY created_at ASC LIMIT 1",
                params![delivery.as_str(), clip_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(id.map(JobId))
    }

    /// Creates a durable row for a render that has not produced a file yet.
    ///
    /// The row is visible in Uploads as "Rendering" but the worker never picks
    /// it up because `next_attempt_at` is parked far in the future. Call
    /// [`Self::settle_render`] when the export finalizes, or
    /// [`Self::fail_render`] when it does not.
    pub fn enqueue_render(&self, id: JobId, request: RenderUploadRequest) -> Result<JobId> {
        let created_at = now_ms();
        let owned = request.owned;
        let request = UploadRequest {
            source_path: request.planned_path.clone(),
            source_clip_id: request.source_clip_id,
            title: request.title,
            folder: request.folder,
            game_id: request.game_id,
            game: request.game,
            tag_ids: request.tag_ids,
            last_modified_ms: request.last_modified_ms,
            delivery: request.delivery,
        };
        let owned_path = owned.then(|| request.source_path.clone());
        self.shared.database().execute(
            "INSERT INTO upload_jobs
             (id, request_json, status, stage, delivery, source_path, source_clip_id,
              source_size, total_bytes, owned_export_path, owned_export_size,
              owned_export_retained, next_attempt_at, created_at, updated_at)
             VALUES (?1, ?2, 'pending', 'rendering', ?3, ?4, ?5, 0, 0, ?6, 0, 0, ?7, ?8, ?8)",
            params![
                id.as_str(),
                serde_json::to_string(&request)?,
                request.delivery.as_str(),
                request.source_path.to_string_lossy().into_owned(),
                request.source_clip_id.as_deref(),
                owned_path.map(|path| path.to_string_lossy().into_owned()),
                i64::MAX / 2,
                created_at
            ],
        )?;
        self.shared
            .emit(&id, NotificationKind::Queued, "Export queued for upload")?;
        Ok(id)
    }

    /// Marks a rendered job ready to upload and wakes the worker.
    ///
    /// `output_path` is the finalized file (for `ShareOnly` this is the owned
    /// temporary export). Its size is recorded so a later cleanup can verify
    /// the file before deleting it.
    pub fn settle_render(
        &self,
        id: &JobId,
        output_path: &Path,
        source_clip_id: Option<&str>,
    ) -> Result<bool> {
        let metadata = std::fs::metadata(output_path)
            .with_context(|| format!("Resolve rendered output {}", output_path.display()))?;
        ensure!(metadata.is_file(), "The rendered output is not a file");
        let size = metadata.len();
        let mut request = self
            .job(id)?
            .map(|job| job.request)
            .context("The render job disappeared before its export finished")?;
        request.source_path = output_path.to_path_buf();
        if request.source_clip_id.is_none() {
            request.source_clip_id = source_clip_id.map(str::to_owned);
        }
        let changed = self.shared.database().execute(
            "UPDATE upload_jobs
             SET request_json = ?2, source_path = ?3, source_clip_id = COALESCE(?4, source_clip_id),
                 source_size = ?5, total_bytes = ?5, source_modified_ms = ?6,
                 stage = 'preparing', status = 'pending', error = NULL,
                 owned_export_size = CASE WHEN owned_export_path IS NOT NULL THEN ?5 ELSE 0 END,
                 owned_export_retained = CASE WHEN owned_export_path IS NOT NULL THEN 1 ELSE 0 END,
                 next_attempt_at = 0, updated_at = ?7
             WHERE id = ?1 AND stage = 'rendering'",
            params![
                id.as_str(),
                serde_json::to_string(&request)?,
                request.source_path.to_string_lossy().into_owned(),
                source_clip_id,
                sql_u64(size)?,
                modified_ms(&metadata),
                now_ms()
            ],
        )? == 1;
        if changed {
            self.shared.wake_worker();
        }
        Ok(changed)
    }

    /// Marks a render that failed or was cancelled. A partial owned export is
    /// removed only after confirming it sits in this job's managed directory.
    pub fn fail_render(
        &self,
        id: &JobId,
        message: impl Into<String>,
        cancelled: bool,
    ) -> Result<bool> {
        let status = if cancelled { "canceled" } else { "failed" };
        let stage = if cancelled { "cancelled" } else { "failed" };
        let current = self.job(id)?;
        let Some(job) = current else {
            return Ok(false);
        };
        if job.stage != JobStage::Rendering {
            return Ok(false);
        }
        if let Some(path) = job.owned_export_path.as_deref() {
            // A render failure leaves an incomplete file. It is safe to remove
            // because it sits at the exact planned path inside this job's own
            // directory; a user file is never recorded here.
            let _ = remove_owned_path(&self.shared, id, path, None);
        }
        let changed = self.shared.database().execute(
            "UPDATE upload_jobs
             SET status = ?2, stage = ?3, error = ?4, next_attempt_at = 0,
                 owned_export_path = NULL, owned_export_retained = 0, updated_at = ?5
             WHERE id = ?1 AND stage = 'rendering'",
            params![id.as_str(), status, stage, message.into(), now_ms()],
        )? == 1;
        if changed {
            self.shared.emit(
                id,
                if cancelled {
                    NotificationKind::Canceled
                } else {
                    NotificationKind::Failed
                },
                if cancelled {
                    "Export cancelled"
                } else {
                    "Export failed"
                },
            )?;
        }
        Ok(changed)
    }

    /// Live byte counters for an active transfer.
    pub fn live_progress(&self, id: &JobId) -> Option<LiveProgressSnapshot> {
        self.shared.live_entry(id).map(|live| live.snapshot())
    }

    /// Owned temporary exports kept because the job failed or was cancelled.
    ///
    /// Only jobs whose recorded file still passes the ownership check are
    /// returned, so the UI never offers to reveal or clean a foreign file.
    pub fn retained_exports(&self) -> Result<Vec<RetainedExport>> {
        let jobs = load_jobs(&self.shared.database(), None)?;
        let temp_root = self.shared.temp_export_root();
        let mut retained = Vec::new();
        for job in jobs {
            if !matches!(job.status, UploadStatus::Failed | UploadStatus::Canceled) {
                continue;
            }
            let Some(path) = job.owned_export_path.clone() else {
                continue;
            };
            match check_owned_file(
                temp_root.as_deref(),
                &path,
                job.id.as_str(),
                job.owned_export_size,
            ) {
                Ownership::Owned { size } => retained.push(RetainedExport {
                    job_id: job.id,
                    path,
                    size,
                    status: job.status,
                    title: job.share_title.or(job.request.title).unwrap_or_else(|| {
                        job.request
                            .source_path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "Recording".to_owned())
                    }),
                }),
                Ownership::Missing | Ownership::NotOwned(_) => {}
            }
        }
        Ok(retained)
    }

    /// Removes only owned temporary exports of failed or cancelled jobs.
    ///
    /// The caller must confirm first. Each path is re-checked against the
    /// managed root, the job directory and the recorded size before deletion.
    /// Completed jobs and user-selected files are never touched.
    pub fn cleanup_retained_exports(&self) -> Result<CleanupReport> {
        let jobs = load_jobs(&self.shared.database(), None)?;
        let temp_root = self.shared.temp_export_root();
        let mut report = CleanupReport::default();
        for job in jobs {
            if !matches!(job.status, UploadStatus::Failed | UploadStatus::Canceled) {
                continue;
            }
            let Some(path) = job.owned_export_path.clone() else {
                continue;
            };
            match check_owned_file(
                temp_root.as_deref(),
                &path,
                job.id.as_str(),
                job.owned_export_size,
            ) {
                Ownership::Owned { .. } => match std::fs::remove_file(&path) {
                    Ok(()) => {
                        self.shared.database().execute(
                            "UPDATE upload_jobs
                             SET owned_export_path = NULL, owned_export_retained = 0,
                                 updated_at = ?2
                             WHERE id = ?1",
                            params![job.id.as_str(), now_ms()],
                        )?;
                        report.removed.push(path);
                    }
                    Err(error) => report
                        .skipped
                        .push((path, format!("Could not remove the file: {error}"))),
                },
                Ownership::Missing => {
                    self.shared.database().execute(
                        "UPDATE upload_jobs
                         SET owned_export_path = NULL, owned_export_retained = 0, updated_at = ?2
                         WHERE id = ?1",
                        params![job.id.as_str(), now_ms()],
                    )?;
                }
                Ownership::NotOwned(reason) => {
                    report.skipped.push((path, reason));
                    report.warnings.push(
                        "A retained export was left in place because it did not match the job record."
                            .to_owned(),
                    );
                }
            }
        }
        Ok(report)
    }

    /// Deletes completed job rows that no longer own a file. Files are never
    /// touched; rows that still own a temporary export are kept so the export
    /// stays revealable and cleanable.
    pub fn clear_completed_jobs(&self) -> Result<usize> {
        let mut connection = self.shared.database();
        let transaction = connection.transaction()?;
        let ids = {
            let mut statement = transaction.prepare(
                "SELECT id FROM upload_jobs
                 WHERE status = 'completed' AND owned_export_path IS NULL",
            )?;
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        if ids.is_empty() {
            transaction.commit()?;
            return Ok(0);
        }
        for id in &ids {
            transaction.execute("DELETE FROM upload_notifications WHERE job_id = ?1", [id])?;
        }
        let removed = transaction.execute(
            "DELETE FROM upload_jobs
             WHERE status = 'completed' AND owned_export_path IS NULL",
            [],
        )?;
        transaction.commit()?;
        Ok(removed)
    }

    /// Share links survive restarts independently of job history.
    pub fn list_shares(&self) -> Result<Vec<PersistedShare>> {
        let connection = self.shared.database();
        let mut statement = connection.prepare(
            "SELECT video_id, url, title, updated_at FROM upload_shares ORDER BY updated_at DESC",
        )?;
        statement
            .query_map([], |row| {
                Ok(PersistedShare {
                    video_id: row.get(0)?,
                    url: row.get(1)?,
                    title: row.get(2)?,
                    updated_at: time_from_ms(row.get(3)?),
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn metrics(&self) -> Result<QueueMetrics> {
        let mut metrics = QueueMetrics::default();
        for job in self.list_jobs()? {
            match job.status {
                UploadStatus::Pending => metrics.pending += 1,
                UploadStatus::Uploading => metrics.uploading += 1,
                UploadStatus::Processing => metrics.processing += 1,
                UploadStatus::Completed => metrics.completed += 1,
                UploadStatus::Failed => metrics.failed += 1,
                UploadStatus::Paused => metrics.paused += 1,
                UploadStatus::Canceled => metrics.canceled += 1,
            }
        }
        Ok(metrics)
    }

    /// Returns durable notifications newer than `after_id`, oldest first.
    pub fn list_notifications(
        &self,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<UploadNotification>> {
        let limit = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);
        let connection = self.shared.database();
        let mut statement = connection.prepare(
            "SELECT id, job_id, kind, message, created_at
             FROM upload_notifications WHERE id > ?1 ORDER BY id ASC LIMIT ?2",
        )?;
        let rows = statement.query_map(params![after_id, limit], notification_from_row)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Subscribes to live state events.  A slow or disconnected receiver does
    /// not block the upload worker; durable history remains in the database.
    pub fn subscribe(&self) -> mpsc::Receiver<UploadNotification> {
        let (sender, receiver) = mpsc::sync_channel(64);
        recover_lock(&self.shared.subscribers).push(sender);
        receiver
    }

    /// Pauses an active job.  A request already in flight finishes, then the
    /// worker exits at the next checkpoint without losing it.
    pub fn pause(&self, id: &JobId) -> Result<bool> {
        let changed = self.shared.database().execute(
            "UPDATE upload_jobs
             SET status = 'paused', paused_from = status, next_attempt_at = 0, updated_at = ?2
             WHERE id = ?1 AND status IN ('pending', 'uploading', 'processing')",
            params![id.as_str(), now_ms()],
        )? == 1;
        if changed {
            self.shared
                .emit(id, NotificationKind::Paused, "Upload paused")?;
            self.shared.wake_worker();
        }
        Ok(changed)
    }

    /// Resumes a paused job.  FireShare processing resumes polling; an upload
    /// resumes from its last server-confirmed chunk.
    pub fn resume(&self, id: &JobId) -> Result<bool> {
        let resumed_at = now_ms();
        let changed = self.shared.database().execute(
            "UPDATE upload_jobs
             SET status = CASE paused_from
                          WHEN 'uploading' THEN 'uploading'
                          WHEN 'processing' THEN 'processing'
                          ELSE 'pending' END,
                 accepted_at = CASE
                     WHEN paused_from = 'processing' AND accepted_at IS NOT NULL
                     THEN accepted_at + MAX(0, ?2 - updated_at)
                     ELSE accepted_at END,
                 paused_from = NULL,
                 next_attempt_at = ?2,
                 updated_at = ?2
             WHERE id = ?1 AND status = 'paused'",
            params![id.as_str(), resumed_at],
        )? == 1;
        if changed {
            self.shared
                .emit(id, NotificationKind::Resumed, "Upload resumed")?;
            self.shared.wake_worker();
        }
        Ok(changed)
    }

    /// Cancels a current or retryable job.  The chunk-set identifier is dropped
    /// locally; FireShare cleans the abandoned server parts after its expiry.
    pub fn cancel(&self, id: &JobId) -> Result<bool> {
        // A cancelled render never produced a valid export; remove its partial
        // owned file now so cleanup only ever reports real retained exports.
        // Bind the row first so the DB lock is not held through the body.
        let rendering = self.job(id)?;
        if let Some(job) = rendering
            && job.stage == JobStage::Rendering
            && let Some(path) = job.owned_export_path.as_deref()
        {
            let _ = remove_owned_path(&self.shared, id, path, None);
            self.shared.database().execute(
                "UPDATE upload_jobs
                 SET owned_export_path = NULL, owned_export_retained = 0 WHERE id = ?1",
                [id.as_str()],
            )?;
        }
        // Abort an in-flight body reader so a large transfer stops promptly.
        self.shared.cancel_live(id);
        let changed = self.shared.database().execute(
            "UPDATE upload_jobs
             SET status = 'canceled', stage = 'cancelled',
                 upload_mode = NULL, upload_id = NULL,
                 parts_received = 0, uploaded_bytes = 0, speed_bps = NULL,
                 eta_seconds = NULL, paused_from = NULL, next_attempt_at = 0,
                 error = NULL, updated_at = ?2
             WHERE id = ?1
               AND status IN ('pending', 'uploading', 'processing', 'paused', 'failed')",
            params![id.as_str(), now_ms()],
        )? == 1;
        if changed {
            self.shared
                .emit(id, NotificationKind::Canceled, "Upload canceled")?;
            self.shared.wake_worker();
        }
        Ok(changed)
    }

    /// Queues a failed or canceled job again.  A failed upload with a valid
    /// chunk checkpoint and unchanged source resumes without re-encoding.
    pub fn retry(&self, id: &JobId) -> Result<bool> {
        let changed = self.shared.database().execute(
            "UPDATE upload_jobs
             SET status = 'pending', stage = 'queued', error = NULL,
                 consecutive_failures = 0, poll_rounds = 0, paused_from = NULL,
                 next_attempt_at = 0, accepted_at = NULL, completed_at = NULL,
                 speed_bps = NULL, eta_seconds = NULL, updated_at = ?2
             WHERE id = ?1 AND status IN ('failed', 'canceled')",
            params![id.as_str(), now_ms()],
        )? == 1;
        if changed {
            self.shared
                .emit(id, NotificationKind::Queued, "Upload queued again")?;
            self.shared.wake_worker();
        }
        Ok(changed)
    }

    /// Replaces user metadata on a terminal job before retrying it.  The
    /// source path and transfer checkpoint stay unchanged.
    pub fn update_request(&self, id: &JobId, request: &UploadRequest) -> Result<bool> {
        let request_json = serde_json::to_string(request)?;
        let changed = self.shared.database().execute(
            "UPDATE upload_jobs
             SET request_json = ?2, updated_at = ?3
             WHERE id = ?1 AND status IN ('failed', 'canceled')",
            params![id.as_str(), request_json, now_ms()],
        )? == 1;
        Ok(changed)
    }

    /// Signals the worker and waits for the current database or network step to
    /// finish. Dropping the handle performs the same join before releasing its
    /// worker lease.
    pub fn shutdown(&mut self) -> Result<()> {
        self.stop_worker()
    }

    fn stop_worker(&mut self) -> Result<()> {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.wake_worker();
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("Upload worker panicked"))?;
        }
        self.worker_lease.take();
        Ok(())
    }
}

impl Drop for UploadQueue {
    fn drop(&mut self) {
        let _ = self.stop_worker();
    }
}

#[cfg(windows)]
struct WorkerLease(windows::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl WorkerLease {
    fn acquire(data_dir: &Path) -> Result<Self> {
        use windows::{
            Win32::{
                Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError},
                System::Threading::CreateMutexW,
            },
            core::PCWSTR,
        };

        let identity = data_dir.to_string_lossy().to_lowercase();
        let digest = xxhash_rust::xxh3::xxh3_128(identity.as_bytes());
        let name: Vec<u16> = format!("Local\\NoiseToggle.ClipStudio.UploadQueue.{digest:032x}")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let handle = unsafe { CreateMutexW(None, true, PCWSTR(name.as_ptr())) }
            .context("Acquire the upload worker lease")?;
        let already_active = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        if already_active {
            unsafe {
                let _ = CloseHandle(handle);
            }
            bail!("An upload worker is already active for this Clip Studio data directory");
        }
        Ok(Self(handle))
    }
}

#[cfg(windows)]
impl Drop for WorkerLease {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
// SAFETY: the lease owns a kernel handle and does not expose thread-affine state.
unsafe impl Send for WorkerLease {}
#[cfg(windows)]
// SAFETY: the lease owns a kernel handle and does not expose thread-affine state.
unsafe impl Sync for WorkerLease {}

#[cfg(not(windows))]
struct WorkerLease;

#[cfg(not(windows))]
impl WorkerLease {
    fn acquire(_data_dir: &Path) -> Result<Self> {
        Ok(Self)
    }
}

fn initialize_schema(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA foreign_keys = ON;
         CREATE TABLE IF NOT EXISTS upload_jobs (
             id TEXT PRIMARY KEY,
             request_json TEXT NOT NULL,
             status TEXT NOT NULL,
             video_id TEXT,
             upload_mode TEXT,
             upload_id TEXT,
             chunk_size INTEGER NOT NULL DEFAULT 0,
             total_parts INTEGER NOT NULL DEFAULT 0,
             parts_received INTEGER NOT NULL DEFAULT 0,
             checkpoint_updated_at INTEGER,
             source_size INTEGER NOT NULL DEFAULT 0,
             source_modified_ms INTEGER,
             total_bytes INTEGER NOT NULL DEFAULT 0,
             uploaded_bytes INTEGER NOT NULL DEFAULT 0,
             speed_bps INTEGER,
             eta_seconds INTEGER,
             retry_attempts INTEGER NOT NULL DEFAULT 0,
             consecutive_failures INTEGER NOT NULL DEFAULT 0,
             checkpoint_restarts INTEGER NOT NULL DEFAULT 0,
             poll_rounds INTEGER NOT NULL DEFAULT 0,
             next_attempt_at INTEGER NOT NULL DEFAULT 0,
             paused_from TEXT,
             share_url TEXT,
             share_title TEXT,
             error TEXT,
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL,
             upload_started_at INTEGER,
             accepted_at INTEGER,
             completed_at INTEGER,
             source_path TEXT,
             source_clip_id TEXT,
             stage TEXT NOT NULL DEFAULT 'queued',
             delivery TEXT NOT NULL DEFAULT 'save_and_share',
             owned_export_path TEXT,
             owned_export_size INTEGER NOT NULL DEFAULT 0,
             owned_export_retained INTEGER NOT NULL DEFAULT 0,
             cleanup_warning TEXT
         );
         CREATE INDEX IF NOT EXISTS upload_jobs_due
             ON upload_jobs(status, next_attempt_at, created_at);
         CREATE TABLE IF NOT EXISTS upload_shares (
             video_id TEXT PRIMARY KEY,
             url TEXT NOT NULL,
             title TEXT,
             updated_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS upload_notifications (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             job_id TEXT NOT NULL,
             kind TEXT NOT NULL,
             message TEXT NOT NULL,
             created_at INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS upload_notifications_job
             ON upload_notifications(job_id, id);
         PRAGMA user_version = 2;",
    )?;
    // Older databases predate the delivery/stage/ownership columns. Adding
    // them in place keeps existing rows and share links readable.
    for (name, definition) in [
        ("source_path", "TEXT"),
        ("source_clip_id", "TEXT"),
        ("stage", "TEXT NOT NULL DEFAULT 'queued'"),
        ("delivery", "TEXT NOT NULL DEFAULT 'save_and_share'"),
        ("owned_export_path", "TEXT"),
        ("owned_export_size", "INTEGER NOT NULL DEFAULT 0"),
        ("owned_export_retained", "INTEGER NOT NULL DEFAULT 0"),
        ("cleanup_warning", "TEXT"),
    ] {
        ensure_column(connection, "upload_jobs", name, definition)?;
    }
    // Backfill the plain-text lookup columns from the legacy JSON request.
    let rows = {
        let mut statement = connection
            .prepare("SELECT id, request_json FROM upload_jobs WHERE source_path IS NULL")?;
        statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?
    };
    for (id, request_json) in rows {
        if let Ok(request) = serde_json::from_str::<UploadRequest>(&request_json) {
            connection.execute(
                "UPDATE upload_jobs
                 SET source_path = ?2, source_clip_id = ?3, delivery = ?4
                 WHERE id = ?1",
                params![
                    id,
                    request.source_path.to_string_lossy().into_owned(),
                    request.source_clip_id.as_deref(),
                    request.delivery.as_str()
                ],
            )?;
        }
    }
    Ok(())
}

/// Adds a column when an older table does not already have it.
fn ensure_column(
    connection: &Connection,
    table: &str,
    column: &str,
    definition: &str,
) -> Result<()> {
    let exists: bool = connection
        .prepare(&format!("PRAGMA table_info({table})"))?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?
        .iter()
        .any(|name| name == column);
    if !exists {
        connection.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN {column} {definition}"
        ))?;
    }
    Ok(())
}

/// Jobs still marked active when the process last exited cannot resume a
/// render. Upload-stage work can be retried from its retained file, so those
/// rows become failed with their source intact. Partial owned renders are
/// removed because no valid export exists yet.
fn recover_interrupted_jobs(connection: &Connection, temp_root: Option<&Path>) -> Result<()> {
    let now = now_ms();
    let interrupted = {
        let mut statement = connection.prepare(
            "SELECT id, stage, owned_export_path, owned_export_size
             FROM upload_jobs
             WHERE status IN ('pending', 'uploading', 'processing')
               AND stage IN ('rendering', 'preparing', 'uploading', 'waiting')",
        )?;
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?
    };
    for (id, stage, owned_path, owned_size) in interrupted {
        let interrupted_render = stage == "rendering";
        if interrupted_render && let Some(path) = owned_path {
            let path = PathBuf::from(path);
            let job_id = JobId(id.clone());
            let _ = remove_owned_path_with_root(temp_root, &job_id, &path, owned_size);
        }
        connection.execute(
            "UPDATE upload_jobs
             SET status = 'failed', stage = 'failed',
                 error = 'Interrupted because Clip Studio closed before the job finished.',
                 next_attempt_at = 0, paused_from = NULL,
                 owned_export_path = CASE WHEN ?2 THEN NULL ELSE owned_export_path END,
                 owned_export_retained = CASE WHEN ?2 THEN 0 ELSE owned_export_retained END,
                 updated_at = ?3
             WHERE id = ?1",
            params![id, interrupted_render, now],
        )?;
        connection.execute(
            "INSERT INTO upload_notifications (job_id, kind, message, created_at)
             VALUES (?1, 'interrupted', ?2, ?3)",
            params![
                id,
                if interrupted_render {
                    "Rendering was interrupted when Clip Studio closed."
                } else {
                    "The upload was interrupted when Clip Studio closed."
                },
                now
            ],
        )?;
    }
    Ok(())
}

/// Ownership check for recovery, where the queue's [`Shared`] state does not
/// exist yet.
fn remove_owned_path_with_root(
    temp_root: Option<&Path>,
    id: &JobId,
    path: &Path,
    recorded_size: i64,
) -> bool {
    let recorded = u64::try_from(recorded_size).unwrap_or(0);
    match check_owned_file(temp_root, path, id.as_str(), recorded) {
        Ownership::Owned { .. } => std::fs::remove_file(path).is_ok(),
        Ownership::Missing => true,
        Ownership::NotOwned(_) => false,
    }
}

const JOB_COLUMNS: &str = "id, request_json, status, video_id, upload_mode, upload_id,
    chunk_size, total_parts, parts_received, checkpoint_updated_at, source_size,
    source_modified_ms, total_bytes, uploaded_bytes, speed_bps, eta_seconds,
    retry_attempts, consecutive_failures, checkpoint_restarts, poll_rounds,
    next_attempt_at, paused_from, share_url, share_title, error, created_at,
    updated_at, upload_started_at, accepted_at, completed_at,
    stage, delivery, owned_export_path, owned_export_size, owned_export_retained,
    cleanup_warning";

fn load_job(connection: &Connection, id: &JobId) -> Result<Option<UploadJob>> {
    let sql = format!("SELECT {JOB_COLUMNS} FROM upload_jobs WHERE id = ?1");
    connection
        .query_row(&sql, [id.as_str()], job_from_row)
        .optional()
        .map_err(Into::into)
}

fn load_jobs(connection: &Connection, limit: Option<usize>) -> Result<Vec<UploadJob>> {
    let (sql, parameter): (String, i64) = match limit {
        Some(limit) => (
            format!("SELECT {JOB_COLUMNS} FROM upload_jobs ORDER BY created_at DESC LIMIT ?1"),
            i64::try_from(limit).unwrap_or(i64::MAX),
        ),
        None => (
            format!("SELECT {JOB_COLUMNS} FROM upload_jobs ORDER BY created_at DESC"),
            -1,
        ),
    };
    let mut statement = connection.prepare(&sql)?;
    let mapper = |row: &rusqlite::Row<'_>| job_from_row(row);
    let rows = if limit.is_some() {
        statement
            .query_map([parameter], mapper)?
            .collect::<std::result::Result<Vec<_>, _>>()?
    } else {
        statement
            .query_map([], mapper)?
            .collect::<std::result::Result<Vec<_>, _>>()?
    };
    Ok(rows)
}

fn job_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<UploadJob> {
    let id: String = row.get(0)?;
    let request_json: String = row.get(1)?;
    let request = serde_json::from_str(&request_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let status_text: String = row.get(2)?;
    let status = UploadStatus::parse(&status_text).map_err(|error| conversion_error(2, error))?;
    let video_id: Option<String> = row.get(3)?;
    let upload_mode = row
        .get::<_, Option<String>>(4)?
        .map(|value| UploadMode::parse(&value).map_err(|error| conversion_error(4, error)))
        .transpose()?;
    let upload_id: Option<String> = row.get(5)?;
    let chunk_size = db_u64(row, 6)?;
    let total_parts = db_u32(row, 7)?;
    let parts_received = db_u32(row, 8)?;
    let checkpoint_updated_at: Option<i64> = row.get(9)?;
    let source_size = db_u64(row, 10)?;
    let source_modified_ms: Option<i64> = row.get(11)?;
    let total_bytes = db_u64(row, 12)?;
    let uploaded_bytes = db_u64(row, 13)?;
    let speed_bps = db_optional_u64(row, 14)?;
    let eta_seconds = db_optional_u64(row, 15)?;
    let retry_attempts = db_u32(row, 16)?;
    let consecutive_failures = db_u32(row, 17)?;
    let checkpoint_restarts = db_u32(row, 18)?;
    let next_attempt_at: i64 = row.get(20)?;
    let paused_from: Option<String> = row.get(21)?;
    let resume_status = paused_from
        .as_deref()
        .map(UploadStatus::parse)
        .transpose()
        .map_err(|error| conversion_error(21, error))?;
    let share_url: Option<String> = row.get(22)?;
    let share_title: Option<String> = row.get(23)?;
    let error: Option<String> = row.get(24)?;
    let created_at: i64 = row.get(25)?;
    let updated_at: i64 = row.get(26)?;
    let upload_started_at: Option<i64> = row.get(27)?;
    let accepted_at: Option<i64> = row.get(28)?;
    let completed_at: Option<i64> = row.get(29)?;
    let stage_text: String = row.get(30)?;
    let stage = JobStage::parse(&stage_text).map_err(|error| conversion_error(30, error))?;
    let delivery_text: String = row.get(31)?;
    let delivery =
        DeliveryOption::parse(&delivery_text).map_err(|error| conversion_error(31, error))?;
    let owned_export_path = row
        .get::<_, Option<String>>(32)?
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from);
    let owned_export_size = db_u64(row, 33)?;
    let owned_export_retained: i64 = row.get(34)?;
    let cleanup_warning: Option<String> = row.get(35)?;

    let checkpoint = upload_id.map(|upload_id| UploadCheckpoint {
        upload_id,
        chunk_size,
        total_parts,
        parts_received,
        updated_at: checkpoint_updated_at.map(time_from_ms).unwrap_or_else(now),
    });
    Ok(UploadJob {
        id: JobId(id),
        request,
        status,
        video_id,
        upload_mode,
        checkpoint,
        source_size: source_size.max(total_bytes),
        source_modified_ms,
        uploaded_bytes,
        speed_bps,
        eta_seconds,
        retry_attempts,
        consecutive_failures,
        checkpoint_restarts,
        next_attempt_at: (next_attempt_at > 0).then(|| time_from_ms(next_attempt_at)),
        resume_status,
        share_url,
        share_title,
        error,
        created_at: time_from_ms(created_at),
        updated_at: time_from_ms(updated_at),
        upload_started_at: upload_started_at.map(time_from_ms),
        accepted_at: accepted_at.map(time_from_ms),
        completed_at: completed_at.map(time_from_ms),
        stage,
        delivery,
        owned_export_path,
        owned_export_size,
        owned_export_retained: owned_export_retained != 0,
        cleanup_warning,
    })
}

fn notification_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<UploadNotification> {
    let kind_text: String = row.get(2)?;
    let kind = NotificationKind::parse(&kind_text).map_err(|error| conversion_error(2, error))?;
    Ok(UploadNotification {
        id: row.get(0)?,
        job_id: JobId(row.get(1)?),
        kind,
        message: row.get(3)?,
        created_at: time_from_ms(row.get(4)?),
    })
}

fn conversion_error(index: usize, error: anyhow::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::other(error.to_string())),
    )
}

fn db_u64(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}

fn db_optional_u64(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    let value: Option<i64> = row.get(index)?;
    value
        .map(|value| {
            u64::try_from(value).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Integer,
                    Box::new(error),
                )
            })
        })
        .transpose()
}

fn db_u32(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u32> {
    let value: i64 = row.get(index)?;
    u32::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}

fn sql_u64(value: u64) -> rusqlite::Result<i64> {
    i64::try_from(value).map_err(|error| {
        rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(error.to_string())))
    })
}

/// Outcome of verifying that a path belongs to a job's managed export.
#[derive(Debug)]
enum Ownership {
    Owned { size: u64 },
    Missing,
    NotOwned(String),
}

/// A file is owned only when it is inside the managed export root, sits in the
/// directory named by the job id, is a regular file, and (when a recorded size
/// exists) still has that exact size. Anything else is left untouched.
fn check_owned_file(
    temp_root: Option<&Path>,
    path: &Path,
    job_id: &str,
    recorded_size: u64,
) -> Ownership {
    let Some(root) = temp_root else {
        return Ownership::NotOwned("The managed export directory is not configured.".into());
    };
    if !path.starts_with(root) {
        return Ownership::NotOwned("The file is outside the managed export directory.".into());
    }
    let expected_parent = root.join(job_id);
    if path.parent() != Some(expected_parent.as_path()) {
        return Ownership::NotOwned("The file is not inside this job's directory.".into());
    }
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ownership::Missing,
        Err(error) => return Ownership::NotOwned(format!("The file could not be read: {error}")),
    };
    if !metadata.is_file() {
        return Ownership::NotOwned("The path is not a regular file.".into());
    }
    if recorded_size > 0 && metadata.len() != recorded_size {
        return Ownership::NotOwned(
            "The file size no longer matches the job record, so it was not removed.".into(),
        );
    }
    Ownership::Owned {
        size: metadata.len(),
    }
}

/// Deletes an owned managed export, returning whether the file is now gone.
fn remove_owned_path(shared: &Shared, id: &JobId, path: &Path, recorded_size: Option<u64>) -> bool {
    match check_owned_file(
        shared.temp_export_root().as_deref(),
        path,
        id.as_str(),
        recorded_size.unwrap_or(0),
    ) {
        Ownership::Owned { .. } => std::fs::remove_file(path).is_ok(),
        Ownership::Missing => true,
        Ownership::NotOwned(_) => false,
    }
}

fn recover_lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn now() -> DateTime<Utc> {
    Utc::now()
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn time_from_ms(value: i64) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp_millis(value).unwrap_or_else(|| {
        Utc.timestamp_opt(0, 0)
            .single()
            .expect("Unix epoch is representable")
    })
}

fn run_worker(shared: Arc<Shared>) {
    while !shared.stop.load(Ordering::Acquire) {
        let due = next_due_job(&shared);
        match due {
            Ok(Some(id)) => {
                if let Err(error) = process_job(&shared, &id) {
                    let _ = fail_job(
                        &shared,
                        &id,
                        format!("Upload worker error: {error:#}"),
                        true,
                    );
                }
            }
            Ok(None) => shared.wait_for_work(next_wait_delay(&shared)),
            Err(_) => shared.wait_for_work(Duration::from_secs(1)),
        }
    }
}

fn next_due_job(shared: &Shared) -> Result<Option<JobId>> {
    let connection = shared.database();
    let id = connection
        .query_row(
            "SELECT id FROM upload_jobs
             WHERE status IN ('pending', 'uploading', 'processing')
               AND next_attempt_at <= ?1
             ORDER BY CASE status
                        WHEN 'uploading' THEN 0
                        WHEN 'processing' THEN 1
                        ELSE 2 END,
                      created_at ASC
             LIMIT 1",
            [now_ms()],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(id.map(JobId))
}

fn next_wait_delay(shared: &Shared) -> Duration {
    let next: Option<i64> = {
        let connection = shared.database();
        connection
            .query_row(
                "SELECT MIN(next_attempt_at) FROM upload_jobs
                 WHERE status IN ('pending', 'uploading', 'processing')",
                [],
                |row| row.get(0),
            )
            .unwrap_or(None)
    };
    let config = shared.settings();
    next.map_or(config.idle_wait, |deadline| {
        let delta = deadline.saturating_sub(now_ms());
        Duration::from_millis(u64::try_from(delta).unwrap_or(0)).clamp(
            Duration::from_millis(10),
            config.idle_wait.max(Duration::from_millis(10)),
        )
    })
}

fn process_job(shared: &Shared, id: &JobId) -> Result<()> {
    let Some(job) = load_job(&shared.database(), id)? else {
        return Ok(());
    };
    match job.status {
        UploadStatus::Pending => process_pending(shared, id),
        UploadStatus::Uploading => process_uploading(shared, id),
        UploadStatus::Processing => process_processing(shared, id),
        UploadStatus::Completed
        | UploadStatus::Failed
        | UploadStatus::Paused
        | UploadStatus::Canceled => Ok(()),
    }
}

fn process_pending(shared: &Shared, id: &JobId) -> Result<()> {
    let now = now_ms();
    let changed = shared.database().execute(
        "UPDATE upload_jobs
         SET status = 'uploading', stage = 'preparing',
             upload_started_at = COALESCE(upload_started_at, ?2),
             next_attempt_at = 0, updated_at = ?2
         WHERE id = ?1 AND status = 'pending'",
        params![id.as_str(), now],
    )? == 1;
    if changed {
        shared.emit(id, NotificationKind::UploadStarted, "Upload started")?;
    }
    Ok(())
}

fn process_uploading(shared: &Shared, id: &JobId) -> Result<()> {
    let Some(job) = load_job(&shared.database(), id)? else {
        return Ok(());
    };
    if job.status != UploadStatus::Uploading {
        return Ok(());
    }
    if job.upload_mode.is_none() {
        prepare_upload(shared, id, &job)
    } else {
        upload_next_piece(shared, id, &job)
    }
}

fn prepare_upload(shared: &Shared, id: &JobId, job: &UploadJob) -> Result<()> {
    let before = std::fs::metadata(&job.request.source_path)
        .with_context(|| format!("Read upload source {}", job.request.source_path.display()))?;
    ensure!(before.is_file(), "The upload source is no longer a file");
    ensure!(before.len() > 0, "An empty file cannot be uploaded");
    let before_size = before.len();
    let before_modified = modified_ms(&before);

    let transport = shared.upload_transport();
    let video_id = match transport.video_id(&job.request.source_path) {
        Ok(value) => validate_video_id(value),
        Err(error) => {
            handle_upload_error(shared, id, error)?;
            return Ok(());
        }
    };
    let video_id = match video_id {
        Ok(value) => value,
        Err(error) => {
            fail_job(shared, id, error.to_string(), true)?;
            return Ok(());
        }
    };

    let after = std::fs::metadata(&job.request.source_path)?;
    if after.len() != before_size || modified_ms(&after) != before_modified {
        reset_upload_plan(shared, id)?;
        fail_job(
            shared,
            id,
            "The source file changed while its identity was being read. Retry after the export is stable."
                .into(),
            true,
        )?;
        return Ok(());
    }

    shared.database().execute(
        "UPDATE upload_jobs
         SET video_id = ?2, source_size = ?3, total_bytes = ?3,
             source_modified_ms = ?4, updated_at = ?5
         WHERE id = ?1 AND status = 'uploading'",
        params![
            id.as_str(),
            video_id,
            sql_u64(before_size)?,
            before_modified,
            now_ms()
        ],
    )?;

    let Some(current) = load_job(&shared.database(), id)? else {
        return Ok(());
    };
    if current.status != UploadStatus::Uploading {
        return Ok(());
    }

    match transport.check_existing(&video_id) {
        Ok(Some(share)) => {
            complete_job(shared, id, share, true)?;
            return Ok(());
        }
        Ok(None) => {}
        Err(error) => {
            handle_upload_error(shared, id, error)?;
            return Ok(());
        }
    }

    let config = shared.settings();
    let (mode, upload_id, total_parts) = if before_size <= config.single_upload_threshold {
        (UploadMode::WholeFile, None, 1)
    } else {
        let parts = before_size.div_ceil(config.chunk_size);
        ensure!(
            parts <= u64::from(MAX_CHUNKS),
            "The source needs more than FireShare's {MAX_CHUNKS} chunk limit"
        );
        let total_parts = u32::try_from(parts).expect("FireShare chunk count was range checked");
        (UploadMode::Chunked, Some(new_upload_id()), total_parts)
    };
    if !wait_until_active(shared, id)? {
        return Ok(());
    }
    let checkpoint_updated_at = (mode == UploadMode::Chunked).then(now_ms);
    shared.database().execute(
        "UPDATE upload_jobs
         SET upload_mode = ?2, upload_id = ?3, chunk_size = ?4,
             total_parts = ?5, parts_received = 0, uploaded_bytes = 0,
             checkpoint_updated_at = ?6, speed_bps = NULL, eta_seconds = NULL,
             error = NULL, consecutive_failures = 0, updated_at = ?7
         WHERE id = ?1 AND status = 'uploading'",
        params![
            id.as_str(),
            mode.as_str(),
            upload_id,
            sql_u64(config.chunk_size)?,
            i64::from(total_parts),
            checkpoint_updated_at,
            now_ms()
        ],
    )?;
    Ok(())
}

fn upload_next_piece(shared: &Shared, id: &JobId, job: &UploadJob) -> Result<()> {
    if !ensure_source_unchanged(shared, id, job)? {
        return Ok(());
    }
    let source = UploadSource {
        path: job.request.source_path.clone(),
        file_size: job.source_size,
        video_id: job
            .video_id
            .clone()
            .context("Upload job has a mode but no FireShare identity")?,
        last_modified_ms: job.request.last_modified_ms.or(job.source_modified_ms),
    };
    let metadata = upload_metadata(job);
    let start_bytes = job.uploaded_bytes;
    let started = Instant::now();
    let transport = shared.upload_transport();
    let live = shared.ensure_live(id, job.source_size);
    if start_bytes == 0 {
        live.reset(job.source_size);
    }
    shared.database().execute(
        "UPDATE upload_jobs SET stage = 'uploading', updated_at = ?2
         WHERE id = ?1 AND status = 'uploading'",
        params![id.as_str(), now_ms()],
    )?;

    match job.upload_mode.context("Upload job has no transfer mode")? {
        UploadMode::WholeFile => {
            match transport.upload_whole(&source, &metadata, &ProgressSink::new(&live, 0)) {
                Ok(outcome) => {
                    let Some(current) = load_job(&shared.database(), id)? else {
                        return Ok(());
                    };
                    if matches!(
                        current.status,
                        UploadStatus::Paused | UploadStatus::Canceled
                    ) {
                        return Ok(());
                    }
                    record_whole_progress(shared, id, &current, start_bytes, started)?;
                    match outcome {
                        UploadOutcome::Accepted => mark_processing(shared, id)?,
                        UploadOutcome::Duplicate(_) => {
                            confirm_duplicate(shared, id, &source.video_id)?;
                        }
                    }
                }
                Err(error) => handle_upload_error(shared, id, error)?,
            }
        }
        UploadMode::Chunked => {
            let mut checkpoint = job
                .checkpoint
                .clone()
                .context("Chunked upload has no checkpoint")?;
            let age = now_ms().saturating_sub(checkpoint.updated_at.timestamp_millis());
            if age >= duration_ms(shared.settings().checkpoint_ttl) {
                rotate_checkpoint(
                    shared,
                    id,
                    "FireShare's upload checkpoint expired; restarting with a fresh upload ID.",
                )?;
                return Ok(());
            }
            if checkpoint.parts_received >= checkpoint.total_parts {
                match transport.check_existing(&source.video_id) {
                    Ok(Some(share)) => {
                        complete_job(shared, id, share, true)?;
                    }
                    Ok(None) => {
                        rotate_checkpoint(
                            shared,
                            id,
                            "The server no longer has the completed chunk set; restarting.",
                        )?;
                    }
                    Err(error) => handle_upload_error(shared, id, error)?,
                }
                return Ok(());
            }

            let part = checkpoint.parts_received + 1;
            let offset = u64::from(part - 1)
                .saturating_mul(checkpoint.chunk_size)
                .min(job.source_size);
            let remaining = job.source_size.saturating_sub(offset);
            let length_u64 = remaining.min(checkpoint.chunk_size);
            let length = u32::try_from(length_u64).context("Chunk length exceeds 4 GiB")?;
            let chunk = UploadChunk {
                upload_id: checkpoint.upload_id.clone(),
                part,
                total_parts: checkpoint.total_parts,
                chunk_size: checkpoint.chunk_size,
                offset,
                length,
                file_size: job.source_size,
            };
            match transport.upload_chunk(
                &source,
                &metadata,
                &chunk,
                &ProgressSink::new(&live, chunk.offset),
            ) {
                Ok(ChunkOutcome::Partial { received, total }) => {
                    if total != checkpoint.total_parts
                        || received <= checkpoint.parts_received
                        || received > total
                    {
                        rotate_checkpoint(
                            shared,
                            id,
                            "FireShare discarded or reassembled the chunk set; restarting.",
                        )?;
                        return Ok(());
                    }
                    checkpoint.parts_received = received;
                    let bytes = u64::from(received)
                        .saturating_mul(checkpoint.chunk_size)
                        .min(job.source_size);
                    record_chunk_progress(
                        shared,
                        id,
                        bytes,
                        start_bytes,
                        started,
                        job.source_size,
                    )?;
                    if !wait_until_active(shared, id)? {
                        return Ok(());
                    }
                }
                Ok(ChunkOutcome::Complete(outcome)) => {
                    let Some(current) = load_job(&shared.database(), id)? else {
                        return Ok(());
                    };
                    if matches!(current.status, UploadStatus::Canceled) {
                        return Ok(());
                    }
                    record_chunk_progress(
                        shared,
                        id,
                        job.source_size,
                        start_bytes,
                        started,
                        job.source_size,
                    )?;
                    if current.status == UploadStatus::Paused {
                        return Ok(());
                    }
                    match outcome {
                        UploadOutcome::Accepted => mark_processing(shared, id)?,
                        UploadOutcome::Duplicate(_) => {
                            confirm_duplicate(shared, id, &source.video_id)?;
                        }
                    }
                }
                Err(error) => handle_upload_error(shared, id, error)?,
            }
        }
    }
    Ok(())
}

fn process_processing(shared: &Shared, id: &JobId) -> Result<()> {
    let Some(job) = load_job(&shared.database(), id)? else {
        return Ok(());
    };
    if job.status != UploadStatus::Processing {
        return Ok(());
    }
    let video_id = job
        .video_id
        .as_deref()
        .context("Processing upload has no FireShare identity")?;
    match shared.upload_transport().check_existing(video_id) {
        Ok(Some(share)) => complete_job(shared, id, share, false)?,
        Ok(None) => {
            let accepted_at = job.accepted_at.unwrap_or(job.updated_at);
            if now()
                .signed_duration_since(accepted_at)
                .to_std()
                .unwrap_or_default()
                >= shared.settings().processing_timeout
            {
                fail_job(
                    shared,
                    id,
                    "FireShare did not make the uploaded clip available before the processing deadline."
                        .into(),
                    true,
                )?;
                return Ok(());
            }
            let poll_round: u32 = u32::try_from(shared.database().query_row(
                "SELECT poll_rounds FROM upload_jobs WHERE id = ?1",
                [id.as_str()],
                |row| row.get::<_, i64>(0),
            )?)
            .unwrap_or(u32::MAX);
            let delay = exponential_delay(
                shared.settings().initial_poll_delay,
                shared.settings().max_poll_delay,
                poll_round,
            );
            shared.database().execute(
                "UPDATE upload_jobs
                 SET poll_rounds = poll_rounds + 1, next_attempt_at = ?2,
                     stage = 'waiting', consecutive_failures = 0, error = NULL,
                     updated_at = ?3
                 WHERE id = ?1 AND status = 'processing'",
                params![id.as_str(), now_ms() + duration_ms_i64(delay), now_ms()],
            )?;
        }
        Err(error) => handle_upload_error(shared, id, error)?,
    }
    Ok(())
}

/// A `409 duplicate` is only a candidate until the existence endpoint reports
/// the server-backed row. If indexing has not finished, keep polling.
fn confirm_duplicate(shared: &Shared, id: &JobId, video_id: &str) -> Result<()> {
    match shared.upload_transport().check_existing(video_id) {
        Ok(Some(share)) => complete_job(shared, id, share, true),
        Ok(None) => mark_processing(shared, id),
        Err(error) => handle_upload_error(shared, id, error),
    }
}

fn mark_processing(shared: &Shared, id: &JobId) -> Result<()> {
    let now = now_ms();
    let changed = shared.database().execute(
        "UPDATE upload_jobs
         SET status = 'processing', stage = 'waiting',
             upload_mode = NULL, upload_id = NULL,
             parts_received = total_parts,
             uploaded_bytes = total_bytes, speed_bps = NULL, eta_seconds = NULL,
             accepted_at = ?2, poll_rounds = 0,
             next_attempt_at = ?3, consecutive_failures = 0, error = NULL,
             updated_at = ?2
         WHERE id = ?1 AND status = 'uploading'",
        params![
            id.as_str(),
            now,
            now + duration_ms_i64(shared.settings().initial_poll_delay)
        ],
    )? == 1;
    if changed {
        shared.emit(
            id,
            NotificationKind::Processing,
            "Upload received. Waiting for FireShare to verify the clip.",
        )?;
    }
    Ok(())
}

fn complete_job(shared: &Shared, id: &JobId, share: RemoteShare, duplicate: bool) -> Result<()> {
    let url = match shared.normalized_share_url(&share.url) {
        Ok(url) => url,
        Err(error) => {
            fail_job(
                shared,
                id,
                format!("FireShare supplied an invalid share link: {error}"),
                true,
            )?;
            return Ok(());
        }
    };
    let now = now_ms();
    let title = share.title;
    {
        let mut connection = shared.database();
        let transaction = connection.transaction()?;
        let row = transaction
            .query_row(
                "SELECT video_id, status FROM upload_jobs WHERE id = ?1",
                [id.as_str()],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        let Some((video_id, status)) = row else {
            transaction.commit()?;
            return Ok(());
        };
        let status = UploadStatus::parse(&status)?;
        if !status.is_active() {
            transaction.commit()?;
            return Ok(());
        }
        let video_id = video_id.context("FireShare confirmed a job without a video identity")?;
        transaction.execute(
            "UPDATE upload_jobs
             SET status = 'completed', stage = 'completed',
                 share_url = ?2, share_title = ?3,
                 error = NULL, speed_bps = NULL, eta_seconds = NULL,
                 upload_mode = NULL, upload_id = NULL,
                 parts_received = total_parts, uploaded_bytes = total_bytes,
                 next_attempt_at = 0, completed_at = ?4, updated_at = ?4
             WHERE id = ?1",
            params![id.as_str(), url, title, now],
        )?;
        transaction.execute(
            "INSERT INTO upload_shares (video_id, url, title, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(video_id) DO UPDATE SET
                 url = excluded.url, title = excluded.title,
                 updated_at = excluded.updated_at",
            params![&video_id, &url, &title, now],
        )?;
        transaction.commit()?;
    }
    shared.clear_live(id);
    // A job that produced a managed temporary export (share-only today, and a
    // combined original once that path lands) deletes it only after the server
    // confirmed the upload, and only when the path still matches this job's
    // managed directory and recorded size. A cleanup failure never changes the
    // completed state; it is reported separately as a warning.
    // Bind the row first: a lock held inside an `if let` scrutinee would live
    // through the body and deadlock the updates below.
    let completed = load_job(&shared.database(), id)?;
    if let Some(job) = completed
        && let Some(path) = job.owned_export_path.clone()
    {
        match check_owned_file(
            shared.temp_export_root().as_deref(),
            &path,
            id.as_str(),
            job.owned_export_size,
        ) {
            Ownership::Owned { .. } => match std::fs::remove_file(&path) {
                Ok(()) => {
                    shared.database().execute(
                        "UPDATE upload_jobs
                         SET owned_export_path = NULL, owned_export_retained = 0,
                             cleanup_warning = NULL WHERE id = ?1",
                        [id.as_str()],
                    )?;
                }
                Err(error) => {
                    let warning = format!(
                        "Shared successfully, but the temporary export could not be removed: {error}"
                    );
                    shared.database().execute(
                        "UPDATE upload_jobs
                         SET owned_export_retained = 1, cleanup_warning = ?2 WHERE id = ?1",
                        params![id.as_str(), warning],
                    )?;
                }
            },
            Ownership::Missing => {
                shared.database().execute(
                    "UPDATE upload_jobs
                     SET owned_export_path = NULL, owned_export_retained = 0 WHERE id = ?1",
                    [id.as_str()],
                )?;
            }
            Ownership::NotOwned(reason) => {
                let warning = format!(
                    "Shared successfully, but the temporary export was left in place: {reason}"
                );
                shared.database().execute(
                    "UPDATE upload_jobs
                     SET owned_export_retained = 1, cleanup_warning = ?2 WHERE id = ?1",
                    params![id.as_str(), warning],
                )?;
            }
        }
    }
    let (kind, message) = if duplicate {
        (
            NotificationKind::DuplicateReused,
            "Clip already existed on FireShare. The server's share link was reused.",
        )
    } else {
        (
            NotificationKind::Completed,
            "Clip is ready to share. FireShare supplied the share link.",
        )
    };
    shared.emit(id, kind, message)
}

fn handle_upload_error(shared: &Shared, id: &JobId, error: TransportError) -> Result<()> {
    let Some(job) = load_job(&shared.database(), id)? else {
        return Ok(());
    };
    if !job.status.is_active() {
        return Ok(());
    }
    match error.kind {
        TransportFailureKind::Permanent => fail_job(shared, id, error.message, true),
        TransportFailureKind::Cancelled => mark_cancelled(shared, id),
        TransportFailureKind::RestartRequired => {
            if job.upload_mode == Some(UploadMode::Chunked) {
                rotate_checkpoint(shared, id, &error.message)
            } else {
                reset_upload_plan(shared, id)?;
                schedule_retry(shared, id, &job, error)
            }
        }
        TransportFailureKind::Transient => schedule_retry(shared, id, &job, error),
    }
}

fn schedule_retry(
    shared: &Shared,
    id: &JobId,
    job: &UploadJob,
    error: TransportError,
) -> Result<()> {
    let failures = job.consecutive_failures.saturating_add(1);
    if failures >= shared.settings().max_transient_failures {
        return fail_job(shared, id, error.message, true);
    }
    let backoff = exponential_delay(
        shared.settings().initial_retry_delay,
        shared.settings().max_retry_delay,
        failures.saturating_sub(1),
    );
    let delay = error.retry_after.unwrap_or(backoff).max(backoff);
    let next_at = now_ms().saturating_add(duration_ms_i64(delay));
    let keep_processing = job.status == UploadStatus::Processing;
    let next_status = if keep_processing {
        UploadStatus::Processing
    } else {
        UploadStatus::Pending
    };
    let message = format!(
        "{} Retrying in {}. ",
        error.message,
        display_duration(delay)
    );
    let changed = shared.database().execute(
        "UPDATE upload_jobs
         SET status = ?2, stage = ?3, retry_attempts = retry_attempts + 1,
             consecutive_failures = ?4, next_attempt_at = ?5,
             error = ?6, updated_at = ?7
         WHERE id = ?1 AND status IN ('pending', 'uploading', 'processing')",
        params![
            id.as_str(),
            next_status.as_str(),
            if keep_processing { "waiting" } else { "queued" },
            i64::from(failures),
            next_at,
            message.trim(),
            now_ms()
        ],
    )? == 1;
    if changed {
        shared.emit(
            id,
            NotificationKind::RetryScheduled,
            format!("Upload attempt failed. {}", message.trim()),
        )?;
    }
    Ok(())
}

fn fail_job(shared: &Shared, id: &JobId, message: String, wake: bool) -> Result<()> {
    let changed = shared.database().execute(
        "UPDATE upload_jobs
         SET status = 'failed', stage = 'failed', error = ?2, next_attempt_at = 0,
             paused_from = NULL, speed_bps = NULL, eta_seconds = NULL,
             owned_export_retained = CASE WHEN owned_export_path IS NOT NULL THEN 1 ELSE 0 END,
             updated_at = ?3
         WHERE id = ?1 AND status IN ('pending', 'uploading', 'processing')",
        params![id.as_str(), message, now_ms()],
    )? == 1;
    if changed {
        shared.clear_live(id);
        shared.emit(id, NotificationKind::Failed, "Upload failed")?;
        if wake {
            shared.wake_worker();
        }
    }
    Ok(())
}

fn mark_cancelled(shared: &Shared, id: &JobId) -> Result<()> {
    let changed = shared.database().execute(
        "UPDATE upload_jobs
         SET status = 'canceled', stage = 'cancelled', upload_mode = NULL,
             upload_id = NULL, speed_bps = NULL, eta_seconds = NULL,
             next_attempt_at = 0, updated_at = ?2
         WHERE id = ?1 AND status IN ('pending', 'uploading', 'processing')",
        params![id.as_str(), now_ms()],
    )? == 1;
    if changed {
        shared.clear_live(id);
        shared.emit(id, NotificationKind::Canceled, "Upload cancelled")?;
    }
    Ok(())
}

fn rotate_checkpoint(shared: &Shared, id: &JobId, reason: &str) -> Result<()> {
    let Some(job) = load_job(&shared.database(), id)? else {
        return Ok(());
    };
    if job.status != UploadStatus::Uploading {
        return Ok(());
    }
    if job.checkpoint_restarts >= shared.settings().max_checkpoint_restarts {
        reset_upload_plan(shared, id)?;
        return fail_job(
            shared,
            id,
            format!("{reason} The fresh-upload retry limit was reached."),
            true,
        );
    }
    let now = now_ms();
    shared.database().execute(
        "UPDATE upload_jobs
         SET upload_id = ?2, parts_received = 0, uploaded_bytes = 0,
             checkpoint_updated_at = ?3, checkpoint_restarts = checkpoint_restarts + 1,
             speed_bps = NULL, eta_seconds = NULL, error = NULL,
             consecutive_failures = 0, next_attempt_at = 0, updated_at = ?3
         WHERE id = ?1 AND status = 'uploading'",
        params![id.as_str(), new_upload_id(), now],
    )?;
    shared.emit(id, NotificationKind::CheckpointExpired, reason)?;
    Ok(())
}

fn reset_upload_plan(shared: &Shared, id: &JobId) -> Result<()> {
    shared.database().execute(
        "UPDATE upload_jobs
         SET upload_mode = NULL, upload_id = NULL, parts_received = 0,
             uploaded_bytes = 0, speed_bps = NULL, eta_seconds = NULL,
             next_attempt_at = 0, updated_at = ?2
         WHERE id = ?1",
        params![id.as_str(), now_ms()],
    )?;
    Ok(())
}

fn ensure_source_unchanged(shared: &Shared, id: &JobId, job: &UploadJob) -> Result<bool> {
    let metadata = match std::fs::metadata(&job.request.source_path) {
        Ok(metadata) => metadata,
        Err(error) => {
            reset_upload_plan(shared, id)?;
            fail_job(
                shared,
                id,
                format!("The upload source is unavailable: {error}"),
                false,
            )?;
            return Ok(false);
        }
    };
    if !metadata.is_file()
        || metadata.len() != job.source_size
        || modified_ms(&metadata) != job.source_modified_ms
    {
        reset_upload_plan(shared, id)?;
        fail_job(
            shared,
            id,
            "The source changed after upload began. The incomplete chunk set was discarded.".into(),
            false,
        )?;
        return Ok(false);
    }
    Ok(true)
}

fn wait_until_active(shared: &Shared, id: &JobId) -> Result<bool> {
    let Some(job) = load_job(&shared.database(), id)? else {
        bail!("Upload job disappeared");
    };
    Ok(job.status == UploadStatus::Uploading)
}

fn record_whole_progress(
    shared: &Shared,
    id: &JobId,
    job: &UploadJob,
    start_bytes: u64,
    started: Instant,
) -> Result<()> {
    let (speed, eta) = transfer_estimate(job.source_size, start_bytes, job.source_size, started);
    shared.database().execute(
        "UPDATE upload_jobs
         SET uploaded_bytes = total_bytes, speed_bps = ?2, eta_seconds = ?3,
             consecutive_failures = 0, error = NULL, updated_at = ?4
         WHERE id = ?1 AND status = 'uploading'",
        params![id.as_str(), speed, eta, now_ms()],
    )?;
    Ok(())
}

fn record_chunk_progress(
    shared: &Shared,
    id: &JobId,
    bytes: u64,
    start_bytes: u64,
    started: Instant,
    total: u64,
) -> Result<()> {
    let (speed, eta) = transfer_estimate(bytes, start_bytes, total, started);
    let received =
        u32::try_from(bytes.div_ceil(shared.settings().chunk_size.max(1))).unwrap_or(MAX_CHUNKS);
    shared.database().execute(
        "UPDATE upload_jobs
         SET uploaded_bytes = ?2, parts_received = ?3,
             checkpoint_updated_at = ?4, speed_bps = ?5, eta_seconds = ?6,
             consecutive_failures = 0, error = NULL, updated_at = ?4
         WHERE id = ?1 AND status IN ('uploading', 'paused')",
        params![
            id.as_str(),
            sql_u64(bytes)?,
            i64::from(received),
            now_ms(),
            speed,
            eta
        ],
    )?;
    Ok(())
}

fn upload_metadata(job: &UploadJob) -> UploadMetadata {
    let file_name = job
        .request
        .source_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip.mp4".into());
    UploadMetadata {
        file_name,
        file_size: job.source_size,
        title: job.request.title.clone(),
        folder: job.request.folder.clone(),
        game_id: job.request.game_id,
        game: job.request.game.clone(),
        tag_ids: job.request.tag_ids.clone(),
        last_modified_ms: job.request.last_modified_ms.or(job.source_modified_ms),
    }
}

fn validate_video_id(mut value: String) -> Result<String> {
    ensure!(
        value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "FireShare identity must be 32 hexadecimal characters"
    );
    value.make_ascii_lowercase();
    Ok(value)
}

fn new_upload_id() -> String {
    format!("nt{}", Uuid::new_v4().simple())
}

fn modified_ms(metadata: &Metadata) -> Option<i64> {
    metadata.modified().ok().and_then(|value| {
        value
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .and_then(|duration| i64::try_from(duration.as_millis()).ok())
    })
}

fn transfer_estimate(
    uploaded: u64,
    start_bytes: u64,
    total: u64,
    started: Instant,
) -> (Option<u64>, Option<u64>) {
    let elapsed = started.elapsed();
    if elapsed.is_zero() {
        return (None, None);
    }
    let delta = uploaded.saturating_sub(start_bytes);
    let speed = (delta as f64 / elapsed.as_secs_f64()).round() as u64;
    if speed == 0 {
        return (Some(0), None);
    }
    let remaining = total.saturating_sub(uploaded);
    let eta = remaining.div_ceil(speed);
    (Some(speed), Some(eta))
}

fn exponential_delay(initial: Duration, maximum: Duration, exponent: u32) -> Duration {
    let factor = 1_u32.checked_shl(exponent.min(31)).unwrap_or(u32::MAX);
    initial.saturating_mul(factor).min(maximum)
}

fn duration_ms(duration: Duration) -> i64 {
    duration_ms_i64(duration)
}

fn duration_ms_i64(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

fn display_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds >= 60 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else if seconds > 0 {
        format!("{seconds}s")
    } else {
        format!("{}ms", duration.as_millis())
    }
}

/// Local implementation of the documented first-16-MiB XXH3 identity.  The
/// FireShare adapter may delegate to its own `hash_file` primitive; this helper
/// is public for integrations that need the same identity for preflight.
pub fn video_identity(path: &Path) -> std::result::Result<String, TransportError> {
    media_identity(path)
        .map(|identity| identity.as_str().to_owned())
        .map_err(|error| {
            TransportError::permanent(format!("Read FireShare media identity: {error}"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::fs;
    use std::thread;

    type TestResult<T> = std::result::Result<T, TransportError>;

    #[derive(Debug, Default)]
    struct CallLog {
        exists: usize,
        whole: usize,
        chunks: Vec<(String, u32, u32)>,
    }

    struct ChunkGate {
        reached: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    struct FakePlan {
        exists: VecDeque<TestResult<Option<RemoteShare>>>,
        chunks: VecDeque<TestResult<ChunkOutcome>>,
        whole: VecDeque<TestResult<UploadOutcome>>,
    }

    struct FakeTransport {
        plan: Mutex<FakePlan>,
        calls: Mutex<CallLog>,
        gate: Mutex<Option<ChunkGate>>,
    }

    impl FakeTransport {
        fn new(
            exists: Vec<TestResult<Option<RemoteShare>>>,
            chunks: Vec<TestResult<ChunkOutcome>>,
        ) -> Arc<Self> {
            Arc::new(Self {
                plan: Mutex::new(FakePlan {
                    exists: exists.into(),
                    chunks: chunks.into(),
                    whole: VecDeque::new(),
                }),
                calls: Mutex::new(CallLog::default()),
                gate: Mutex::new(None),
            })
        }

        fn calls(&self) -> (usize, usize, Vec<(String, u32, u32)>) {
            let calls = recover_lock(&self.calls);
            (calls.exists, calls.whole, calls.chunks.clone())
        }
    }

    impl UploadTransport for FakeTransport {
        fn video_id(&self, source_path: &Path) -> TestResult<String> {
            video_identity(source_path)
        }

        fn check_existing(&self, _video_id: &str) -> TestResult<Option<RemoteShare>> {
            recover_lock(&self.calls).exists += 1;
            recover_lock(&self.plan)
                .exists
                .pop_front()
                .unwrap_or(Ok(None))
        }

        fn upload_whole(
            &self,
            _source: &UploadSource,
            _metadata: &UploadMetadata,
            _progress: &ProgressSink,
        ) -> TestResult<UploadOutcome> {
            recover_lock(&self.calls).whole += 1;
            recover_lock(&self.plan)
                .whole
                .pop_front()
                .unwrap_or(Ok(UploadOutcome::Accepted))
        }

        fn upload_chunk(
            &self,
            _source: &UploadSource,
            _metadata: &UploadMetadata,
            chunk: &UploadChunk,
            _progress: &ProgressSink,
        ) -> TestResult<ChunkOutcome> {
            recover_lock(&self.calls).chunks.push((
                chunk.upload_id.clone(),
                chunk.part,
                chunk.total_parts,
            ));
            if let Some(gate) = recover_lock(&self.gate).take() {
                gate.reached.send(()).expect("test observes gated chunk");
                recover_lock(&gate.release)
                    .recv()
                    .expect("test releases gated chunk");
            }
            if let Some(result) = recover_lock(&self.plan).chunks.pop_front() {
                return result;
            }
            if chunk.part == chunk.total_parts {
                Ok(ChunkOutcome::Complete(UploadOutcome::Accepted))
            } else {
                Ok(ChunkOutcome::Partial {
                    received: chunk.part,
                    total: chunk.total_parts,
                })
            }
        }
    }

    fn test_config() -> UploadQueueConfig {
        let mut config = UploadQueueConfig::new("https://fireshare.example/");
        config.chunk_size = 4;
        config.single_upload_threshold = 0;
        config.initial_retry_delay = Duration::from_millis(10);
        config.max_retry_delay = Duration::from_millis(30);
        config.initial_poll_delay = Duration::from_millis(10);
        config.max_poll_delay = Duration::from_millis(30);
        config.processing_timeout = Duration::from_secs(2);
        config.checkpoint_ttl = Duration::from_secs(60 * 60);
        config.max_checkpoint_restarts = 4;
        config.idle_wait = Duration::from_millis(50);
        config
    }

    fn fixture(bytes: &[u8]) -> Result<(tempfile::TempDir, PathBuf)> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("fixture.mp4");
        fs::write(&path, bytes)?;
        Ok((directory, path))
    }

    fn server_share() -> RemoteShare {
        RemoteShare {
            url: "/w/0123456789abcdef".into(),
            title: Some("Server title".into()),
        }
    }

    fn wait_for_job(
        queue: &UploadQueue,
        id: &JobId,
        predicate: impl Fn(&UploadJob) -> bool,
    ) -> Result<UploadJob> {
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let job = queue.job(id)?.context("queued job disappeared")?;
            if predicate(&job) {
                return Ok(job);
            }
            if Instant::now() >= deadline {
                bail!("Timed out waiting for upload state; last was {job:#?}");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_notification(
        queue: &UploadQueue,
        kind: NotificationKind,
    ) -> Result<UploadNotification> {
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            if let Some(notification) = queue
                .list_notifications(0, 200)?
                .into_iter()
                .find(|notification| notification.kind == kind)
            {
                return Ok(notification);
            }
            if Instant::now() >= deadline {
                bail!("Timed out waiting for {kind:?} upload notification");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn one_worker_lease_is_exclusive_per_data_directory() -> Result<()> {
        let fixture_dir = tempfile::tempdir()?;
        let data_dir = fixture_dir.path().join("data");
        let first = UploadQueue::open(
            &data_dir,
            test_config(),
            FakeTransport::new(Vec::new(), Vec::new()),
        )?;
        let second = UploadQueue::open(
            &data_dir,
            test_config(),
            FakeTransport::new(Vec::new(), Vec::new()),
        );
        let error = second.err().context("a second worker must be rejected")?;
        assert!(error.to_string().contains("already active"));

        drop(first);
        let mut reopened = UploadQueue::open(
            &data_dir,
            test_config(),
            FakeTransport::new(Vec::new(), Vec::new()),
        )?;
        reopened.shutdown()?;
        Ok(())
    }

    #[test]
    fn source_clip_association_round_trips_and_old_jobs_stay_readable() -> Result<()> {
        let mut request = UploadRequest::new(r"C:\recordings\clip.mp4");
        request.source_clip_id = Some("recording-42".to_owned());
        let encoded = serde_json::to_string(&request)?;
        let decoded: UploadRequest = serde_json::from_str(&encoded)?;
        assert_eq!(decoded.source_clip_id.as_deref(), Some("recording-42"));

        let legacy: UploadRequest = serde_json::from_str(
            r#"{"source_path":"old.mp4","title":null,"folder":null,"game_id":null,"game":null,"tag_ids":[],"last_modified_ms":null}"#,
        )?;
        assert_eq!(legacy.source_clip_id, None);
        Ok(())
    }

    #[test]
    fn chunked_upload_completes_only_with_the_server_returned_link() -> Result<()> {
        let (_fixture_dir, path) = fixture(b"0123456789")?;
        let transport = FakeTransport::new(vec![Ok(None), Ok(Some(server_share()))], Vec::new());
        let mut queue = UploadQueue::open(
            _fixture_dir.path().join("data"),
            test_config(),
            transport.clone(),
        )?;
        let id = queue.enqueue(UploadRequest::new(path))?;
        let job = wait_for_job(&queue, &id, |job| job.status == UploadStatus::Completed)?;

        assert_eq!(
            job.share_url.as_deref(),
            Some("https://fireshare.example/w/0123456789abcdef")
        );
        assert_eq!(job.share_title.as_deref(), Some("Server title"));
        assert_eq!(job.metrics().progress, 1.0);
        let (exists, whole, chunks) = transport.calls();
        assert_eq!(exists, 2, "one preflight and one readiness poll");
        assert_eq!(whole, 0);
        assert_eq!(
            chunks.iter().map(|(_, part, _)| *part).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        wait_for_notification(&queue, NotificationKind::Completed)?;
        queue.shutdown()?;
        Ok(())
    }

    #[test]
    fn confirmed_duplicate_reuses_the_server_link_without_transfer() -> Result<()> {
        let (fixture_dir, path) = fixture(b"duplicate")?;
        let transport = FakeTransport::new(vec![Ok(Some(server_share()))], Vec::new());
        let mut queue = UploadQueue::open(
            fixture_dir.path().join("data"),
            test_config(),
            transport.clone(),
        )?;
        let id = queue.enqueue(UploadRequest::new(path))?;
        let job = wait_for_job(&queue, &id, |job| job.status == UploadStatus::Completed)?;

        assert!(job.share_url.is_some());
        let (_, whole, chunks) = transport.calls();
        assert_eq!(whole, 0);
        assert!(chunks.is_empty());
        wait_for_notification(&queue, NotificationKind::DuplicateReused)?;
        queue.shutdown()?;
        Ok(())
    }

    #[test]
    fn duplicate_upload_reply_is_completed_only_after_exists_confirmation() -> Result<()> {
        let (fixture_dir, path) = fixture(b"duplicate race")?;
        let mut config = test_config();
        config.single_upload_threshold = 1_024;
        let transport = FakeTransport::new(
            vec![Ok(None), Ok(None), Ok(Some(server_share()))],
            Vec::new(),
        );
        recover_lock(&transport.plan)
            .whole
            .push_back(Ok(UploadOutcome::Duplicate(server_share())));
        let mut queue =
            UploadQueue::open(fixture_dir.path().join("data"), config, transport.clone())?;
        let id = queue.enqueue(UploadRequest::new(path))?;
        let job = wait_for_job(&queue, &id, |job| job.status == UploadStatus::Completed)?;

        assert_eq!(
            job.share_url.as_deref(),
            Some("https://fireshare.example/w/0123456789abcdef")
        );
        let (exists, whole, chunks) = transport.calls();
        assert_eq!(exists, 3, "preflight, 409 confirmation, and readiness poll");
        assert_eq!(whole, 1);
        assert!(chunks.is_empty());
        queue.shutdown()?;
        Ok(())
    }

    #[test]
    fn paused_processing_time_does_not_count_toward_the_deadline() -> Result<()> {
        let (fixture_dir, path) = fixture(b"pause processing")?;
        let mut config = test_config();
        config.single_upload_threshold = 1_024;
        config.processing_timeout = Duration::from_millis(350);
        config.initial_poll_delay = Duration::from_millis(5);
        config.max_poll_delay = Duration::from_millis(10);
        let mut exists = vec![Ok(None); 8];
        exists.push(Ok(Some(server_share())));
        let transport = FakeTransport::new(exists, Vec::new());
        let mut queue = UploadQueue::open(fixture_dir.path().join("data"), config, transport)?;
        let id = queue.enqueue(UploadRequest::new(path))?;
        wait_for_job(&queue, &id, |job| job.status == UploadStatus::Processing)?;

        assert!(queue.pause(&id)?);
        thread::sleep(Duration::from_millis(500));
        assert!(queue.resume(&id)?);
        wait_for_job(&queue, &id, |job| job.status == UploadStatus::Completed)?;
        queue.shutdown()?;
        Ok(())
    }

    #[test]
    fn retry_after_is_respected_and_the_same_chunk_is_resumed() -> Result<()> {
        let (fixture_dir, path) = fixture(b"0123456789")?;
        let rate_limit = TransportError::transient("Too many requests")
            .with_retry_after(Duration::from_millis(20));
        let transport = FakeTransport::new(
            vec![Ok(None), Ok(Some(server_share()))],
            vec![Err(rate_limit)],
        );
        let mut queue = UploadQueue::open(
            fixture_dir.path().join("data"),
            test_config(),
            transport.clone(),
        )?;
        let id = queue.enqueue(UploadRequest::new(path))?;
        let job = wait_for_job(&queue, &id, |job| job.status == UploadStatus::Completed)?;

        assert_eq!(job.retry_attempts, 1);
        assert_eq!(job.consecutive_failures, 0);
        let parts = transport
            .calls()
            .2
            .into_iter()
            .map(|(_, part, _)| part)
            .collect::<Vec<_>>();
        assert_eq!(parts, vec![1, 1, 2, 3]);
        assert!(
            queue
                .list_notifications(0, 100)?
                .iter()
                .any(|notification| notification.kind == NotificationKind::RetryScheduled)
        );
        queue.shutdown()?;
        Ok(())
    }

    #[test]
    fn restart_resumes_the_persisted_chunk_without_sending_earlier_parts() -> Result<()> {
        let (fixture_dir, path) = fixture(b"0123456789ab")?;
        let mut first_config = test_config();
        first_config.initial_retry_delay = Duration::from_secs(60 * 60);
        first_config.max_retry_delay = Duration::from_secs(60 * 60);
        let interrupted = TransportError::transient("Connection reset");
        let first_transport = FakeTransport::new(
            vec![Ok(None)],
            vec![
                Ok(ChunkOutcome::Partial {
                    received: 1,
                    total: 3,
                }),
                Err(interrupted),
            ],
        );
        let data_dir = fixture_dir.path().join("data");
        let mut first = UploadQueue::open(&data_dir, first_config, first_transport)?;
        let id = first.enqueue(UploadRequest::new(path))?;
        let paused_by_retry = wait_for_job(&first, &id, |job| {
            job.status == UploadStatus::Pending
                && job
                    .checkpoint
                    .as_ref()
                    .is_some_and(|checkpoint| checkpoint.parts_received == 1)
        })?;
        let old_upload_id = paused_by_retry
            .checkpoint
            .as_ref()
            .expect("checkpoint exists")
            .upload_id
            .clone();
        // Keep the job at its queued stage across the restart so the next open
        // resumes it rather than treating an in-flight transfer as interrupted.
        first.shared.database().execute(
            "UPDATE upload_jobs SET next_attempt_at = ?2 WHERE id = ?1",
            params![id.as_str(), i64::MAX / 2],
        )?;
        first.shutdown()?;

        let second_transport = FakeTransport::new(vec![Ok(Some(server_share()))], Vec::new());
        let mut second = UploadQueue::open(&data_dir, test_config(), second_transport.clone())?;
        second.shared.database().execute(
            "UPDATE upload_jobs SET next_attempt_at = 0 WHERE id = ?1",
            [id.as_str()],
        )?;
        second.shared.wake_worker();
        // A queued (not in-flight) job resumes on the next start and reuses its
        // persisted chunk checkpoint.
        let completed = wait_for_job(&second, &id, |job| job.status == UploadStatus::Completed)?;
        let resumed = second_transport.calls().2;
        assert_eq!(resumed[0].1, 2);
        assert_eq!(resumed[0].0, old_upload_id);
        assert_eq!(
            completed.share_url.as_deref(),
            Some("https://fireshare.example/w/0123456789abcdef")
        );
        second.shutdown()?;
        Ok(())
    }

    #[test]
    fn expired_checkpoint_starts_a_new_server_upload_identifier() -> Result<()> {
        let (fixture_dir, path) = fixture(b"0123456789ab")?;
        let mut first_config = test_config();
        first_config.initial_retry_delay = Duration::from_secs(60 * 60);
        first_config.max_retry_delay = Duration::from_secs(60 * 60);
        let first_transport = FakeTransport::new(
            vec![Ok(None)],
            vec![
                Ok(ChunkOutcome::Partial {
                    received: 1,
                    total: 3,
                }),
                Err(TransportError::transient("reset")),
            ],
        );
        let data_dir = fixture_dir.path().join("data");
        let mut first = UploadQueue::open(&data_dir, first_config, first_transport)?;
        let id = first.enqueue(UploadRequest::new(path))?;
        let pending = wait_for_job(&first, &id, |job| {
            job.status == UploadStatus::Pending
                && job
                    .checkpoint
                    .as_ref()
                    .is_some_and(|checkpoint| checkpoint.parts_received == 1)
        })?;
        let old_upload_id = pending.checkpoint.as_ref().unwrap().upload_id.clone();
        first.shared.database().execute(
            "UPDATE upload_jobs
             SET checkpoint_updated_at = ?2, next_attempt_at = ?3 WHERE id = ?1",
            params![
                id.as_str(),
                now_ms() - duration_ms_i64(Duration::from_secs(2 * 60 * 60)),
                i64::MAX / 2
            ],
        )?;
        first.shutdown()?;

        let mut second_config = test_config();
        second_config.checkpoint_ttl = Duration::from_secs(60);
        let second_transport = FakeTransport::new(vec![Ok(Some(server_share()))], Vec::new());
        let mut second = UploadQueue::open(&data_dir, second_config, second_transport.clone())?;
        second.shared.database().execute(
            "UPDATE upload_jobs SET next_attempt_at = 0 WHERE id = ?1",
            [id.as_str()],
        )?;
        second.shared.wake_worker();
        wait_for_job(&second, &id, |job| job.status == UploadStatus::Completed)?;
        let chunks = second_transport.calls().2;
        assert_eq!(chunks[0].1, 1, "an expired set restarts at the first chunk");
        assert_ne!(chunks[0].0, old_upload_id);
        assert!(
            second
                .list_notifications(0, 100)?
                .iter()
                .any(|notification| notification.kind == NotificationKind::CheckpointExpired)
        );
        second.shutdown()?;
        Ok(())
    }

    #[test]
    fn pause_is_checked_between_chunks_and_resume_continues_the_checkpoint() -> Result<()> {
        let (fixture_dir, path) = fixture(b"0123456789ab")?;
        let transport = FakeTransport::new(vec![Ok(None), Ok(Some(server_share()))], Vec::new());
        let (reached_tx, reached_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *recover_lock(&transport.gate) = Some(ChunkGate {
            reached: reached_tx,
            release: Mutex::new(release_rx),
        });
        let mut queue = UploadQueue::open(
            fixture_dir.path().join("data"),
            test_config(),
            transport.clone(),
        )?;
        let id = queue.enqueue(UploadRequest::new(path))?;
        reached_rx
            .recv_timeout(Duration::from_secs(5))
            .context("worker reached the first chunk")?;
        assert!(queue.pause(&id)?);
        release_tx.send(())?;
        let paused = wait_for_job(&queue, &id, |job| job.status == UploadStatus::Paused)?;
        assert!(paused.checkpoint.is_some());

        assert!(queue.resume(&id)?);
        wait_for_job(&queue, &id, |job| job.status == UploadStatus::Completed)?;
        let parts = transport
            .calls()
            .2
            .into_iter()
            .map(|(_, part, _)| part)
            .collect::<Vec<_>>();
        assert_eq!(parts, vec![1, 2, 3]);
        queue.shutdown()?;
        Ok(())
    }

    #[test]
    fn cancel_drops_the_local_upload_identifier() -> Result<()> {
        let (fixture_dir, path) = fixture(b"0123456789ab")?;
        let transport = FakeTransport::new(vec![Ok(None)], Vec::new());
        let (reached_tx, reached_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *recover_lock(&transport.gate) = Some(ChunkGate {
            reached: reached_tx,
            release: Mutex::new(release_rx),
        });
        let mut queue = UploadQueue::open(
            fixture_dir.path().join("data"),
            test_config(),
            transport.clone(),
        )?;
        let id = queue.enqueue(UploadRequest::new(path))?;
        reached_rx
            .recv_timeout(Duration::from_secs(5))
            .context("worker reached the first chunk")?;
        assert!(queue.cancel(&id)?);
        release_tx.send(())?;
        let canceled = wait_for_job(&queue, &id, |job| job.status == UploadStatus::Canceled)?;
        assert!(canceled.checkpoint.is_none());
        assert_eq!(canceled.uploaded_bytes, 0);
        assert_eq!(transport.calls().2.len(), 1);
        queue.shutdown()?;
        Ok(())
    }

    #[test]
    fn small_file_uses_the_whole_file_transport_path() -> Result<()> {
        let (fixture_dir, path) = fixture(b"small clip")?;
        let mut config = test_config();
        config.single_upload_threshold = 1024;
        let transport = FakeTransport::new(vec![Ok(None), Ok(Some(server_share()))], Vec::new());
        let mut queue =
            UploadQueue::open(fixture_dir.path().join("data"), config, transport.clone())?;
        let id = queue.enqueue(UploadRequest::new(path))?;
        wait_for_job(&queue, &id, |job| job.status == UploadStatus::Completed)?;

        let (_, whole, chunks) = transport.calls();
        assert_eq!(whole, 1);
        assert!(chunks.is_empty());
        queue.shutdown()?;
        Ok(())
    }

    #[test]
    fn accepted_upload_without_a_server_link_never_fabricates_completion() -> Result<()> {
        let (fixture_dir, path) = fixture(b"0123456789")?;
        let mut config = test_config();
        config.processing_timeout = Duration::from_millis(200);
        let transport = FakeTransport::new(vec![Ok(None)], Vec::new());
        let mut queue = UploadQueue::open(fixture_dir.path().join("data"), config, transport)?;
        let id = queue.enqueue(UploadRequest::new(path))?;
        let failed = wait_for_job(&queue, &id, |job| job.status == UploadStatus::Failed)?;

        assert!(failed.share_url.is_none());
        assert!(
            failed
                .error
                .as_deref()
                .is_some_and(|error| error.contains("did not make the uploaded clip available"))
        );
        assert!(failed.checkpoint.is_none());
        queue.shutdown()?;
        Ok(())
    }

    #[test]
    fn fireshare_errors_preserve_retry_and_restart_semantics() {
        let limited = map_fireshare_error(FireshareError::RateLimited {
            retry_after: Some(Duration::from_secs(7)),
        });
        assert_eq!(limited.kind, TransportFailureKind::Transient);
        assert_eq!(limited.retry_after, Some(Duration::from_secs(7)));

        let lost = map_fireshare_error(FireshareError::ChunkSetLost {
            expected_at_least: 4,
            received: Some(1),
            reason: "server sweep".into(),
        });
        assert_eq!(lost.kind, TransportFailureKind::RestartRequired);

        let consumed = map_fireshare_error(FireshareError::Http {
            status: 500,
            code: None,
            message: Some("File size mismatch after reassembly".into()),
            retry_after: None,
        });
        assert_eq!(consumed.kind, TransportFailureKind::RestartRequired);

        assert_eq!(
            map_fireshare_error(FireshareError::Cancelled).kind,
            TransportFailureKind::Cancelled
        );
    }

    fn insert_terminal_job(
        queue: &UploadQueue,
        id: &JobId,
        status: &str,
        stage: &str,
        delivery: DeliveryOption,
        source_path: &Path,
        owned: Option<(&Path, u64)>,
    ) -> Result<()> {
        let request = UploadRequest::new(source_path.to_path_buf()).with_delivery(delivery);
        let (owned_path, owned_size) = owned
            .map(|(path, size)| (Some(path.to_string_lossy().into_owned()), size))
            .unwrap_or((None, 0));
        queue.shared.database().execute(
            "INSERT INTO upload_jobs
             (id, request_json, status, stage, delivery, source_path, source_size,
              total_bytes, owned_export_path, owned_export_size, owned_export_retained,
              created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?9, 1, ?10, ?10)",
            params![
                id.as_str(),
                serde_json::to_string(&request)?,
                status,
                stage,
                delivery.as_str(),
                source_path.to_string_lossy().into_owned(),
                sql_u64(owned.map_or(0, |(_, size)| size).max(1))?,
                owned_path,
                sql_u64(owned_size)?,
                now_ms()
            ],
        )?;
        Ok(())
    }

    #[test]
    fn share_only_retains_then_removes_its_owned_export() -> Result<()> {
        let fixture_dir = tempfile::tempdir()?;
        let data_dir = fixture_dir.path().join("data");
        let temp_root = data_dir.join("temp-exports");
        let id = JobId::new();
        let job_dir = temp_root.join(id.as_str());
        fs::create_dir_all(&job_dir)?;
        let owned = job_dir.join("clip.mp4");
        fs::write(&owned, b"owned export bytes")?;

        let mut config = test_config();
        config.single_upload_threshold = 1_024;
        config.temp_export_root = Some(temp_root.clone());
        let transport = FakeTransport::new(
            vec![Ok(None), Ok(None), Ok(Some(server_share()))],
            Vec::new(),
        );
        recover_lock(&transport.plan)
            .whole
            .push_back(Err(TransportError::permanent("network unavailable")));
        let mut queue = UploadQueue::open(&data_dir, config, transport)?;
        queue.enqueue_render(
            id.clone(),
            RenderUploadRequest {
                planned_path: owned.clone(),
                source_clip_id: Some("recording-1".into()),
                title: Some("Clip".into()),
                folder: None,
                game_id: None,
                game: None,
                tag_ids: Vec::new(),
                last_modified_ms: None,
                delivery: DeliveryOption::ShareOnly,
                owned: true,
            },
        )?;
        assert!(queue.settle_render(&id, &owned, Some("recording-1"))?);

        let failed = wait_for_job(&queue, &id, |job| job.status == UploadStatus::Failed)?;
        assert_eq!(failed.stage, JobStage::Failed);
        assert!(failed.owned_export_retained);
        assert!(
            owned.exists(),
            "the owned export survives a failed upload so it can be retried"
        );
        let retained = queue.retained_exports()?;
        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0].path, owned);

        // Retrying reuses the retained file; there is no render in this path.
        assert!(queue.retry(&id)?);
        let completed = wait_for_job(&queue, &id, |job| {
            job.status == UploadStatus::Completed && job.owned_export_path.is_none()
        })?;
        assert_eq!(completed.stage, JobStage::Completed);
        assert!(completed.cleanup_warning.is_none());
        assert!(completed.owned_export_path.is_none());
        assert!(
            !owned.exists(),
            "a confirmed share-only upload removes only its owned export"
        );
        assert!(completed.share_url.is_some());
        assert!(queue.retained_exports()?.is_empty());
        queue.shutdown()?;
        Ok(())
    }

    #[test]
    fn cleanup_only_removes_verified_owned_exports() -> Result<()> {
        let fixture_dir = tempfile::tempdir()?;
        let data_dir = fixture_dir.path().join("data");
        let temp_root = data_dir.join("temp-exports");
        fs::create_dir_all(&temp_root)?;

        let owned_id = JobId::new();
        let owned_dir = temp_root.join(owned_id.as_str());
        fs::create_dir_all(&owned_dir)?;
        let owned = owned_dir.join("owned.mp4");
        fs::write(&owned, b"owned")?;

        let foreign = fixture_dir.path().join("user-export.mp4");
        fs::write(&foreign, b"user")?;

        let wrong_id = JobId::new();
        let wrong = owned_dir.join("mismatched.mp4");
        fs::write(&wrong, b"mismatch")?;

        let mut config = test_config();
        config.temp_export_root = Some(temp_root.clone());
        let mut queue = UploadQueue::open(
            &data_dir,
            config,
            FakeTransport::new(Vec::new(), Vec::new()),
        )?;

        insert_terminal_job(
            &queue,
            &owned_id,
            "failed",
            "failed",
            DeliveryOption::ShareOnly,
            &owned,
            Some((&owned, 5)),
        )?;
        insert_terminal_job(
            &queue,
            &JobId::new(),
            "failed",
            "failed",
            DeliveryOption::ShareOnly,
            &foreign,
            Some((&foreign, 4)),
        )?;
        insert_terminal_job(
            &queue,
            &wrong_id,
            "canceled",
            "cancelled",
            DeliveryOption::ShareOnly,
            &wrong,
            Some((&wrong, 8)),
        )?;

        // Only the file in this job's directory with the recorded size counts.
        assert!(matches!(
            check_owned_file(Some(&temp_root), &owned, owned_id.as_str(), 5),
            Ownership::Owned { .. }
        ));
        assert!(matches!(
            check_owned_file(Some(&temp_root), &owned, owned_id.as_str(), 6),
            Ownership::NotOwned(_)
        ));
        assert_eq!(queue.retained_exports()?.len(), 1);

        let report = queue.cleanup_retained_exports()?;
        assert_eq!(report.removed, vec![owned.clone()]);
        assert_eq!(report.skipped.len(), 2);
        assert!(!owned.exists());
        assert!(foreign.exists(), "a user export is never deleted");
        assert!(
            wrong.exists(),
            "a file outside the job directory is never deleted"
        );
        queue.shutdown()?;
        Ok(())
    }

    #[test]
    fn interrupted_render_fails_and_partial_owned_export_is_removed_on_open() -> Result<()> {
        let fixture_dir = tempfile::tempdir()?;
        let data_dir = fixture_dir.path().join("data");
        let temp_root = data_dir.join("temp-exports");
        let id = JobId::new();
        let job_dir = temp_root.join(id.as_str());
        fs::create_dir_all(&job_dir)?;
        let partial = job_dir.join("clip.mp4");
        fs::write(&partial, b"partial render")?;

        let mut config = test_config();
        config.temp_export_root = Some(temp_root.clone());
        let mut first = UploadQueue::open(
            &data_dir,
            config.clone(),
            FakeTransport::new(Vec::new(), Vec::new()),
        )?;
        first.enqueue_render(
            id.clone(),
            RenderUploadRequest {
                planned_path: partial.clone(),
                source_clip_id: Some("recording-1".into()),
                title: Some("Clip".into()),
                folder: None,
                game_id: None,
                game: None,
                tag_ids: Vec::new(),
                last_modified_ms: None,
                delivery: DeliveryOption::ShareOnly,
                owned: true,
            },
        )?;
        first.shutdown()?;

        let mut second = UploadQueue::open(
            &data_dir,
            config,
            FakeTransport::new(Vec::new(), Vec::new()),
        )?;
        let job = second.job(&id)?.context("interrupted job")?;
        assert_eq!(job.status, UploadStatus::Failed);
        assert_eq!(job.stage, JobStage::Failed);
        assert!(
            job.error
                .as_deref()
                .is_some_and(|error| error.contains("Interrupted"))
        );
        assert!(!partial.exists(), "a partial owned render is removed");
        assert!(
            second
                .list_notifications(0, 50)?
                .iter()
                .any(|notification| notification.kind == NotificationKind::Interrupted)
        );
        second.shutdown()?;
        Ok(())
    }

    #[test]
    fn clearing_completed_history_keeps_files_and_share_links() -> Result<()> {
        let (fixture_dir, path) = fixture(b"small clip")?;
        let mut config = test_config();
        config.single_upload_threshold = 1_024;
        let transport = FakeTransport::new(vec![Ok(None), Ok(Some(server_share()))], Vec::new());
        let mut queue = UploadQueue::open(fixture_dir.path().join("data"), config, transport)?;
        let id = queue.enqueue(UploadRequest::new(path.clone()))?;
        wait_for_job(&queue, &id, |job| job.status == UploadStatus::Completed)?;
        assert_eq!(queue.list_shares()?.len(), 1);

        let removed = queue.clear_completed_jobs()?;
        assert_eq!(removed, 1);
        assert!(queue.list_jobs()?.is_empty(), "completed rows are cleared");
        assert!(path.exists(), "clearing history never deletes files");
        let shares = queue.list_shares()?;
        assert_eq!(shares.len(), 1, "share links persist across history clears");
        assert!(shares[0].url.contains("/w/"));
        queue.shutdown()?;
        Ok(())
    }

    #[test]
    fn active_render_job_is_found_for_clip_and_source_dedupe() -> Result<()> {
        let fixture_dir = tempfile::tempdir()?;
        let data_dir = fixture_dir.path().join("data");
        let temp_root = data_dir.join("temp-exports");
        let id = JobId::new();
        let planned = temp_root.join(id.as_str()).join("clip.mp4");
        fs::create_dir_all(planned.parent().expect("job dir"))?;
        let mut config = test_config();
        config.temp_export_root = Some(temp_root);
        let mut queue = UploadQueue::open(
            &data_dir,
            config,
            FakeTransport::new(Vec::new(), Vec::new()),
        )?;
        queue.enqueue_render(
            id.clone(),
            RenderUploadRequest {
                planned_path: planned.clone(),
                source_clip_id: Some("recording-1".into()),
                title: None,
                folder: None,
                game_id: None,
                game: None,
                tag_ids: Vec::new(),
                last_modified_ms: None,
                delivery: DeliveryOption::ShareOnly,
                owned: false,
            },
        )?;
        assert_eq!(
            queue.active_job_for_clip("recording-1", DeliveryOption::ShareOnly)?,
            Some(id.clone())
        );
        assert_eq!(queue.active_job_for_source(&planned)?, Some(id));
        queue.shutdown()?;
        Ok(())
    }
}
