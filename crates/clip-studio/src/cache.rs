use std::collections::VecDeque;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use uuid::Uuid;
use xxhash_rust::xxh3::xxh3_128;

use crate::load_trace;
use crate::media_process::media_command;

/// Preview analysis reads the recording from the same disk mpv is playing
/// from, so its ffmpeg children run at below-normal priority. That keeps a
/// seek from queueing behind thumbnail or waveform extraction on a slow
/// (spinning) volume.
fn cache_media_command(program: &Path) -> Command {
    let mut command = media_command(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        command.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    command
}

const WAVEFORM_MAGIC: &[u8; 4] = b"NTW1";
const MAX_WORKER_THREADS: usize = 64;
const MAX_QUEUED_JOBS: usize = 4096;

#[derive(Debug)]
pub enum CacheError {
    Io(io::Error),
    Ffmpeg(String),
    Decode(String),
    Cancelled,
    Timeout,
    TooLarge,
    QueueFull,
    Unavailable,
    SourceChanged,
    SourceInsideCache(String),
    InvalidConfig(String),
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "cache io error: {e}"),
            Self::Ffmpeg(e) => write!(f, "ffmpeg error: {e}"),
            Self::Decode(e) => write!(f, "decode error: {e}"),
            Self::Cancelled => write!(f, "request cancelled"),
            Self::Timeout => write!(f, "request deadline exceeded"),
            Self::TooLarge => write!(f, "generated artifact exceeds configured bound"),
            Self::QueueFull => write!(f, "cache work queue is full"),
            Self::Unavailable => write!(f, "cache work queue is unavailable"),
            Self::SourceChanged => {
                write!(f, "source changed while the artifact was being generated")
            }
            Self::SourceInsideCache(path) => {
                write!(f, "source {path} is inside the cache directory")
            }
            Self::InvalidConfig(e) => write!(f, "invalid cache configuration: {e}"),
        }
    }
}

impl std::error::Error for CacheError {}

impl From<io::Error> for CacheError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArtifactKind {
    Thumbnail,
    Waveform,
}

impl ArtifactKind {
    fn dir(self) -> &'static str {
        match self {
            Self::Thumbnail => "thumb",
            Self::Waveform => "wave",
        }
    }

    fn ext(self) -> &'static str {
        match self {
            Self::Thumbnail => "jpg",
            Self::Waveform => "bin",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CacheKey {
    kind: ArtifactKind,
    hex: String,
}

impl CacheKey {
    fn new(kind: ArtifactKind, hex: String) -> Self {
        Self { kind, hex }
    }

    pub fn kind(&self) -> ArtifactKind {
        self.kind
    }

    pub fn hex(&self) -> &str {
        &self.hex
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceStamp {
    pub path: PathBuf,
    pub len: u64,
    pub modified_nanos: u128,
}

impl SourceStamp {
    pub fn read(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = fs::canonicalize(path.as_ref())?;
        let meta = fs::metadata(&path)?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cache source must be a regular file",
            ));
        }
        let modified_nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Ok(Self {
            path,
            len: meta.len(),
            modified_nanos,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MediaTime {
    millis: u64,
}

impl MediaTime {
    pub const fn from_millis(millis: u64) -> Self {
        Self { millis }
    }

    pub const fn millis(self) -> u64 {
        self.millis
    }

    fn ffmpeg_seconds(self) -> String {
        format!("{}.{:03}", self.millis / 1000, self.millis % 1000)
    }
}

#[derive(Clone, Debug)]
pub struct CacheConfig {
    pub root: PathBuf,
    pub max_bytes: u64,
    pub max_entries: usize,
    pub max_queued_jobs: usize,
    pub ttl: Duration,
    pub cleanup_interval: Duration,
    pub job_timeout: Duration,
    pub max_artifact_bytes: u64,
    pub max_concurrent_jobs: usize,
    pub ffmpeg: PathBuf,
    pub thumbnail_max: (u32, u32),
    pub waveform_sample_rate: u32,
    pub waveform_buckets: usize,
    pub waveform_max_seconds: u64,
}

impl CacheConfig {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            max_bytes: 64 * 1024 * 1024,
            max_entries: 1024,
            max_queued_jobs: 64,
            ttl: Duration::from_secs(7 * 24 * 60 * 60),
            cleanup_interval: Duration::from_secs(300),
            job_timeout: Duration::from_secs(30),
            max_artifact_bytes: 8 * 1024 * 1024,
            max_concurrent_jobs: 2,
            ffmpeg: PathBuf::from("ffmpeg"),
            thumbnail_max: (320, 180),
            waveform_sample_rate: 8000,
            waveform_buckets: 800,
            waveform_max_seconds: 600,
        }
    }

    fn validate(&self) -> Result<(), CacheError> {
        if self.root.as_os_str().is_empty() {
            return Err(CacheError::InvalidConfig("root is empty".into()));
        }
        if self.max_bytes == 0 {
            return Err(CacheError::InvalidConfig("max_bytes is zero".into()));
        }
        if self.max_entries == 0 {
            return Err(CacheError::InvalidConfig("max_entries is zero".into()));
        }
        if self.max_queued_jobs == 0 || self.max_queued_jobs > MAX_QUEUED_JOBS {
            return Err(CacheError::InvalidConfig(format!(
                "max_queued_jobs must be between 1 and {MAX_QUEUED_JOBS}"
            )));
        }
        if self.job_timeout.is_zero() {
            return Err(CacheError::InvalidConfig("job_timeout is zero".into()));
        }
        if self.max_artifact_bytes == 0 {
            return Err(CacheError::InvalidConfig(
                "max_artifact_bytes is zero".into(),
            ));
        }
        if self.max_concurrent_jobs == 0 || self.max_concurrent_jobs > MAX_WORKER_THREADS {
            return Err(CacheError::InvalidConfig(format!(
                "max_concurrent_jobs must be between 1 and {MAX_WORKER_THREADS}"
            )));
        }
        if self.thumbnail_max.0 == 0 || self.thumbnail_max.1 == 0 {
            return Err(CacheError::InvalidConfig(
                "thumbnail dimensions are zero".into(),
            ));
        }
        if self.waveform_sample_rate == 0 {
            return Err(CacheError::InvalidConfig(
                "waveform_sample_rate is zero".into(),
            ));
        }
        if self.waveform_buckets == 0 {
            return Err(CacheError::InvalidConfig("waveform_buckets is zero".into()));
        }
        if self.waveform_max_seconds == 0 {
            return Err(CacheError::InvalidConfig(
                "waveform_max_seconds is zero".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peak {
    pub min: i16,
    pub max: i16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Waveform {
    pub sample_rate: u32,
    pub peaks: Vec<Peak>,
}

#[derive(Clone, Debug)]
pub struct CachedArtifact {
    pub key: CacheKey,
    pub timestamp: MediaTime,
    pub path: PathBuf,
    pub bytes: u64,
    pub media_type: &'static str,
}

#[derive(Clone, Debug)]
pub struct CachedWaveform {
    pub key: CacheKey,
    pub path: PathBuf,
    pub bytes: u64,
    pub waveform: Waveform,
}

#[derive(Debug)]
pub struct CleanupStats {
    pub removed: usize,
    pub bytes_removed: u64,
}

pub struct Request<T> {
    rx: Option<Receiver<Result<T, CacheError>>>,
    cancel: Arc<AtomicBool>,
    abandoned: Arc<AtomicBool>,
    cancel_on_drop: bool,
}

/// A cache receiver that cancels its queued or active work when dropped.
///
/// Timeline previews are replaced whenever an edit changes their range. The
/// receiver keeps that cancellation signal attached after the request itself
/// has been consumed, so stale contact sheets release their worker promptly.
pub struct RequestReceiver<T> {
    rx: Option<Receiver<Result<T, CacheError>>>,
    cancel: Arc<AtomicBool>,
    abandoned: Arc<AtomicBool>,
}

impl<T> RequestReceiver<T> {
    fn new(
        rx: Receiver<Result<T, CacheError>>,
        cancel: Arc<AtomicBool>,
        abandoned: Arc<AtomicBool>,
    ) -> Self {
        Self {
            rx: Some(rx),
            cancel,
            abandoned,
        }
    }

    fn receiver(&self) -> &Receiver<Result<T, CacheError>> {
        self.rx
            .as_ref()
            .expect("a request receiver is available until it is dropped")
    }

    pub fn try_recv(&self) -> Result<Result<T, CacheError>, mpsc::TryRecvError> {
        self.receiver().try_recv()
    }

    pub fn recv(&self) -> Result<Result<T, CacheError>, mpsc::RecvError> {
        self.receiver().recv()
    }

    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Result<T, CacheError>, mpsc::RecvTimeoutError> {
        self.receiver().recv_timeout(timeout)
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

impl<T> Drop for RequestReceiver<T> {
    fn drop(&mut self) {
        self.cancel();
        self.abandoned.store(true, Ordering::SeqCst);
    }
}

impl<T> Request<T> {
    pub fn receiver(&self) -> &Receiver<Result<T, CacheError>> {
        self.rx
            .as_ref()
            .expect("a request receiver is available until the request is consumed")
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    pub fn wait(mut self) -> Result<T, CacheError> {
        let result = self.receiver().recv().map_err(|_| CacheError::Cancelled)?;
        self.cancel_on_drop = false;
        result
    }

    pub fn into_receiver(mut self) -> Receiver<Result<T, CacheError>> {
        self.cancel_on_drop = false;
        self.rx
            .take()
            .expect("a request receiver is available until the request is consumed")
    }

    pub fn into_cancellable_receiver(mut self) -> RequestReceiver<T> {
        self.cancel_on_drop = false;
        RequestReceiver::new(
            self.rx
                .take()
                .expect("a request receiver is available until the request is consumed"),
            Arc::clone(&self.cancel),
            Arc::clone(&self.abandoned),
        )
    }
}

impl<T> Drop for Request<T> {
    fn drop(&mut self) {
        if self.cancel_on_drop {
            self.cancel.store(true, Ordering::SeqCst);
            self.abandoned.store(true, Ordering::SeqCst);
        }
    }
}

pub struct Cache {
    inner: Arc<Inner>,
    workers: WorkerPool,
    stop_tx: Option<Sender<()>>,
    cleanup_handle: Option<JoinHandle<()>>,
}

impl Cache {
    pub fn new(config: CacheConfig) -> Result<Self, CacheError> {
        Self::build(config, Arc::new(FfmpegDecoder))
    }

    fn build(config: CacheConfig, decoder: Arc<dyn Decoder>) -> Result<Self, CacheError> {
        let cleanup_interval = config.cleanup_interval;
        let inner = Arc::new(Inner::new(config, decoder)?);
        let workers = WorkerPool::new(
            inner.config.max_concurrent_jobs,
            inner.config.max_queued_jobs,
        )?;
        let _ = inner.cleanup();

        let mut stop_tx = None;
        let mut cleanup_handle = None;

        if !cleanup_interval.is_zero() {
            let (tx, rx) = mpsc::channel::<()>();
            let weak = Arc::downgrade(&inner);
            let handle = thread::spawn(move || {
                loop {
                    match rx.recv_timeout(cleanup_interval) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            let Some(inner) = Weak::upgrade(&weak) else {
                                break;
                            };
                            let _ = inner.cleanup();
                        }
                    }
                }
            });
            stop_tx = Some(tx);
            cleanup_handle = Some(handle);
        }

        Ok(Self {
            inner,
            workers,
            stop_tx,
            cleanup_handle,
        })
    }

    #[cfg(test)]
    fn new_with_decoder(
        config: CacheConfig,
        decoder: Arc<dyn Decoder>,
    ) -> Result<Self, CacheError> {
        Self::build(config, decoder)
    }

    pub fn request_thumbnail(
        &self,
        source: SourceStamp,
        time: MediaTime,
    ) -> Request<CachedArtifact> {
        self.inner.queue_thumbnail(&self.workers, source, time)
    }

    pub fn request_timeline_thumbnails(
        &self,
        source: SourceStamp,
        times: Vec<MediaTime>,
    ) -> Request<Vec<CachedArtifact>> {
        self.inner.queue_timeline(&self.workers, source, times)
    }

    pub fn request_waveform(&self, source: SourceStamp, track: u32) -> Request<CachedWaveform> {
        self.request_waveform_with_companions(source, track, Vec::new())
    }

    /// Requests a waveform and, in the same source read, the waveforms of the
    /// recording's other audio streams.
    ///
    /// A recoding interleaves its audio with the video, so extracting one
    /// stream already reads the whole file. Producing the sibling streams from
    /// the same demux pass turns six full reads into one; the actual peak
    /// computation still runs on each stream's copied data, so every waveform
    /// keeps its own stream and its own accuracy.
    pub fn request_waveform_with_companions(
        &self,
        source: SourceStamp,
        track: u32,
        companions: Vec<u32>,
    ) -> Request<CachedWaveform> {
        self.inner
            .queue_waveform(&self.workers, source, track, companions)
    }

    /// Reads an already generated waveform without touching the source or the
    /// worker queue. Cache hits must not wait behind interactive gating: they
    /// are a few kilobytes from the cache volume, not a decode of the media.
    pub fn cached_waveform(
        &self,
        source: &SourceStamp,
        track: u32,
    ) -> Result<Option<Waveform>, CacheError> {
        let key = self.inner.waveform_key(source, track);
        self.read_waveform(&key)
    }

    /// Reads the timeline thumbnails that already exist for `times`.
    ///
    /// Missing times are simply absent from the result; the caller requests
    /// only those from the worker pool.
    pub fn cached_thumbnails(
        &self,
        source: &SourceStamp,
        times: &[MediaTime],
    ) -> Result<Vec<CachedArtifact>, CacheError> {
        let mut artifacts = Vec::new();
        for time in times {
            let key = self.inner.thumbnail_key(source, *time);
            if let Some((path, bytes)) = self.inner.cached_artifact_metadata(&key)? {
                artifacts.push(CachedArtifact {
                    key,
                    timestamp: *time,
                    path,
                    bytes,
                    media_type: "image/jpeg",
                });
            }
        }
        Ok(artifacts)
    }

    pub fn read(&self, key: &CacheKey) -> Result<Option<Vec<u8>>, CacheError> {
        self.inner.read_artifact_bytes(key)
    }

    pub fn read_waveform(&self, key: &CacheKey) -> Result<Option<Waveform>, CacheError> {
        match self.read(key)? {
            Some(bytes) => Ok(Some(decode_waveform(&bytes)?)),
            None => Ok(None),
        }
    }

    pub fn evict(&self, key: &CacheKey) -> Result<bool, CacheError> {
        let path = self.inner.artifact_path(key);
        match fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    pub fn cleanup(&self) -> Result<CleanupStats, CacheError> {
        self.inner.cleanup()
    }

    /// Cancels queued and active thumbnail, timeline, and waveform work while
    /// leaving the cache available for later requests.
    pub fn cancel_current_work(&self) {
        self.workers.cancel_current_work();
    }

    /// Defers starting queued thumbnail and waveform jobs while the editor is
    /// starting playback, seeking or handling pointer input. Running jobs are
    /// left alone; new jobs resume when this is cleared.
    pub fn set_interactive(&self, interactive: bool) {
        self.workers.set_interactive(interactive);
    }

    /// Number of preview-analysis jobs started since the cache was created.
    pub fn started_jobs(&self) -> u64 {
        self.workers.started_jobs()
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        self.workers.shutdown();
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.cleanup_handle.take() {
            let _ = handle.join();
        }
    }
}

struct Inner {
    config: CacheConfig,
    canonical_root: PathBuf,
    thumb_dir: PathBuf,
    wave_dir: PathBuf,
    tmp_dir: PathBuf,
    decoder: Arc<dyn Decoder>,
    /// Serializes full-source audio demuxes. A recording interleaves its
    /// audio with the video, so each extraction reads the whole file; two
    /// running at once thrash the volume and finish later than back to back.
    waveform_gate: Mutex<()>,
}

impl Inner {
    fn new(config: CacheConfig, decoder: Arc<dyn Decoder>) -> Result<Self, CacheError> {
        config.validate()?;
        fs::create_dir_all(&config.root)?;
        let canonical_root = fs::canonicalize(&config.root)?;
        let thumb_dir = config.root.join(ArtifactKind::Thumbnail.dir());
        let wave_dir = config.root.join(ArtifactKind::Waveform.dir());
        let tmp_dir = config.root.join("tmp");
        prepare_cache_directory(&canonical_root, &thumb_dir)?;
        prepare_cache_directory(&canonical_root, &wave_dir)?;
        prepare_cache_directory(&canonical_root, &tmp_dir)?;
        Ok(Self {
            config,
            canonical_root,
            thumb_dir,
            wave_dir,
            tmp_dir,
            decoder,
            waveform_gate: Mutex::new(()),
        })
    }

    fn artifact_path(&self, key: &CacheKey) -> PathBuf {
        let dir = match key.kind {
            ArtifactKind::Thumbnail => &self.thumb_dir,
            ArtifactKind::Waveform => &self.wave_dir,
        };
        dir.join(format!("{}.{}", key.hex, key.kind.ext()))
    }

    fn queue_thumbnail(
        self: &Arc<Self>,
        workers: &WorkerPool,
        stamp: SourceStamp,
        time: MediaTime,
    ) -> Request<CachedArtifact> {
        let key = thumbnail_key(
            &stamp,
            time,
            self.config.thumbnail_max.0,
            self.config.thumbnail_max.1,
        );
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let abandoned = Arc::new(AtomicBool::new(false));
        let job = Job::Thumbnail {
            inner: Arc::clone(self),
            key,
            stamp,
            time,
            cancel: Arc::clone(&cancel),
            abandoned: Arc::clone(&abandoned),
            deadline: Instant::now() + self.config.job_timeout,
            tx,
        };
        queued_request(workers, job, rx, cancel, abandoned)
    }

    fn queue_timeline(
        self: &Arc<Self>,
        workers: &WorkerPool,
        stamp: SourceStamp,
        times: Vec<MediaTime>,
    ) -> Request<Vec<CachedArtifact>> {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let abandoned = Arc::new(AtomicBool::new(false));
        let frame_count = times.len();
        if frame_count > 64 {
            let _ = tx.send(Err(CacheError::InvalidConfig(
                "A timeline request can contain at most 64 frames".to_owned(),
            )));
            return Request {
                rx: Some(rx),
                cancel,
                abandoned,
                cancel_on_drop: true,
            };
        }
        // Contact sheets decode multiple frames within one bounded worker slot.
        let budget = self
            .config
            .job_timeout
            .saturating_mul(if frame_count > 1 { 2 } else { 1 });
        let job = Job::Timeline {
            inner: Arc::clone(self),
            stamp,
            times,
            cancel: Arc::clone(&cancel),
            abandoned: Arc::clone(&abandoned),
            deadline: Instant::now() + budget,
            tx,
        };
        queued_request(workers, job, rx, cancel, abandoned)
    }

    fn queue_waveform(
        self: &Arc<Self>,
        workers: &WorkerPool,
        stamp: SourceStamp,
        track: u32,
        companions: Vec<u32>,
    ) -> Request<CachedWaveform> {
        let key = self.waveform_key(&stamp, track);
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let abandoned = Arc::new(AtomicBool::new(false));
        let job = Job::Waveform {
            inner: Arc::clone(self),
            request: WaveformRequest {
                key,
                stamp,
                track,
                companions,
            },
            cancel: Arc::clone(&cancel),
            abandoned: Arc::clone(&abandoned),
            deadline: Instant::now() + self.config.job_timeout,
            tx,
        };
        queued_request(workers, job, rx, cancel, abandoned)
    }

    fn waveform_key(&self, stamp: &SourceStamp, track: u32) -> CacheKey {
        waveform_key(
            stamp,
            track,
            self.config.waveform_sample_rate,
            self.config.waveform_buckets,
            self.config.waveform_max_seconds,
        )
    }

    fn thumbnail_key(&self, stamp: &SourceStamp, time: MediaTime) -> CacheKey {
        thumbnail_key(
            stamp,
            time,
            self.config.thumbnail_max.0,
            self.config.thumbnail_max.1,
        )
    }

    fn thumbnail_job(
        &self,
        key: CacheKey,
        stamp: SourceStamp,
        time: MediaTime,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<CachedArtifact, CacheError> {
        self.ensure_source_outside_cache(&stamp.path)?;
        if cancel.load(Ordering::SeqCst) {
            return Err(CacheError::Cancelled);
        }

        if let Some((path, bytes)) = self.cached_artifact_metadata(&key)? {
            load_trace!("cache-hit", "thumbnail t={}ms", time.millis());
            return Ok(CachedArtifact {
                key,
                timestamp: time,
                path,
                bytes,
                media_type: "image/jpeg",
            });
        }

        if Instant::now() >= deadline {
            return Err(CacheError::Timeout);
        }
        self.verify_source_stamp(&stamp)?;

        if cancel.load(Ordering::SeqCst) {
            return Err(CacheError::Cancelled);
        }

        if let Some((path, bytes)) = self.cached_artifact_metadata(&key)? {
            return Ok(CachedArtifact {
                key,
                timestamp: time,
                path,
                bytes,
                media_type: "image/jpeg",
            });
        }

        load_trace!("cache-miss", "thumbnail t={}ms", time.millis());
        let tmp = self.tmp_dir.join(format!("{}.jpg", Uuid::new_v4()));
        let job = ThumbnailJob {
            source: stamp.path.clone(),
            timestamp: time,
            max_width: self.config.thumbnail_max.0,
            max_height: self.config.thumbnail_max.1,
            ffmpeg: self.config.ffmpeg.clone(),
        };

        if let Err(e) = self.decoder.thumbnail(&job, &tmp, cancel, deadline) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }

        if cancel.load(Ordering::SeqCst) {
            let _ = fs::remove_file(&tmp);
            return Err(CacheError::Cancelled);
        }
        if let Err(e) = self.verify_source_stamp(&stamp) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }

        let tmp_len = match fs::metadata(&tmp) {
            Ok(meta) => meta.len(),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e.into());
            }
        };
        if tmp_len > self.config.max_artifact_bytes {
            let _ = fs::remove_file(&tmp);
            return Err(CacheError::TooLarge);
        }

        let final_path = self.artifact_path(&key);
        publish_artifact(&tmp, &final_path)?;

        let (final_path, bytes) = self.cached_artifact_metadata(&key)?.ok_or_else(|| {
            CacheError::Decode("published thumbnail is not a bounded regular file".into())
        })?;
        Ok(CachedArtifact {
            key,
            timestamp: time,
            path: final_path,
            bytes,
            media_type: "image/jpeg",
        })
    }

    fn waveform_job(
        &self,
        request: WaveformRequest,
        cancel: &AtomicBool,
        deadline: Instant,
        tx: &Sender<Result<CachedWaveform, CacheError>>,
    ) {
        let track = request.track;
        if let Err(error) = self.deliver_waveform(request, cancel, deadline, tx) {
            if matches!(error, CacheError::Cancelled) {
                load_trace!("cache-cancel", "waveform track={track}");
            }
            let _ = tx.send(Err(error));
        }
    }

    /// Sends exactly one result. Success is sent as soon as the requested
    /// stream's waveform is published, before the sibling streams are
    /// generated, so the visible row does not wait for the whole bundle.
    fn deliver_waveform(
        &self,
        request: WaveformRequest,
        cancel: &AtomicBool,
        deadline: Instant,
        tx: &Sender<Result<CachedWaveform, CacheError>>,
    ) -> Result<(), CacheError> {
        let WaveformRequest {
            key,
            stamp,
            track,
            companions,
        } = request;
        self.ensure_source_outside_cache(&stamp.path)?;
        if cancel.load(Ordering::SeqCst) {
            return Err(CacheError::Cancelled);
        }

        if let Some(cached) = self.published_waveform(&key)? {
            load_trace!("cache-hit", "waveform track={track}");
            let _ = tx.send(Ok(cached));
            return Ok(());
        }

        if Instant::now() >= deadline {
            return Err(CacheError::Timeout);
        }
        self.verify_source_stamp(&stamp)?;

        if cancel.load(Ordering::SeqCst) {
            return Err(CacheError::Cancelled);
        }

        if let Some(cached) = self.published_waveform(&key)? {
            let _ = tx.send(Ok(cached));
            return Ok(());
        }

        load_trace!("cache-miss", "waveform track={track}");
        // One full demux of the interleaved source at a time. Two concurrent
        // extractions would thrash a spinning volume and finish later than
        // the same work run back to back.
        let _gate = self
            .waveform_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cancel.load(Ordering::SeqCst) {
            return Err(CacheError::Cancelled);
        }
        // Another job for this source may have published while this one waited.
        if let Some(cached) = self.published_waveform(&key)? {
            let _ = tx.send(Ok(cached));
            return Ok(());
        }

        let audio_copy = self.tmp_dir.join(format!("{}.audio.mka", Uuid::new_v4()));
        let audio_copy = match self.extract_audio_streams(&stamp, &audio_copy, cancel, deadline) {
            Ok(audio_copy) => audio_copy,
            Err(error) => {
                if cancel.load(Ordering::SeqCst) || Instant::now() >= deadline {
                    return Err(error);
                }
                // Not every container allows copying every audio codec. Fall
                // back to a direct decode of just the requested stream so
                // previews still work.
                let requested = self.waveform_from_source(&stamp, key, track, cancel, deadline)?;
                let _ = tx.send(Ok(requested));
                return Ok(());
            }
        };

        // The requested stream is what the visible row is waiting for; the
        // siblings follow from the same demux and are then pure cache hits, so
        // an expanded Audio group never re-reads the recording.
        let requested =
            self.publish_waveform_from_audio(&audio_copy, &stamp, key, track, cancel, deadline)?;
        let _ = tx.send(Ok(requested));
        // The receiver is kept alive by the caller while siblings finish; if
        // the row or project went away, my drop already raised `cancel`.
        for companion in companions {
            if companion == track {
                continue;
            }
            let companion_key = self.waveform_key(&stamp, companion);
            if self.published_waveform(&companion_key)?.is_some() {
                continue;
            }
            if cancel.load(Ordering::SeqCst) || Instant::now() >= deadline {
                break;
            }
            match self.publish_waveform_from_audio(
                &audio_copy,
                &stamp,
                companion_key,
                companion,
                cancel,
                deadline,
            ) {
                Ok(_) => {
                    load_trace!("waveform-companion", "track={companion}");
                }
                Err(CacheError::Cancelled | CacheError::Timeout) => break,
                Err(_) => {}
            }
        }
        let _ = fs::remove_file(&audio_copy);
        Ok(())
    }

    fn published_waveform(&self, key: &CacheKey) -> Result<Option<CachedWaveform>, CacheError> {
        let Some(bytes) = self.read_artifact_bytes(key)? else {
            return Ok(None);
        };
        let waveform = decode_waveform(&bytes)?;
        Ok(Some(CachedWaveform {
            path: self.artifact_path(key),
            key: key.clone(),
            bytes: bytes.len() as u64,
            waveform,
        }))
    }

    /// Demuxes every audio stream of the source into one local Matroska file.
    fn extract_audio_streams(
        &self,
        stamp: &SourceStamp,
        out: &Path,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<PathBuf, CacheError> {
        let job = AudioDemuxJob {
            source: stamp.path.clone(),
            max_seconds: self.config.waveform_max_seconds,
            ffmpeg: self.config.ffmpeg.clone(),
        };
        self.decoder.demux_audio(&job, out, cancel, deadline)?;
        Ok(out.to_path_buf())
    }

    /// Decodes one audio stream from the demuxed copy into peaks and publishes
    /// them under `key`.
    fn publish_waveform_from_audio(
        &self,
        audio: &Path,
        stamp: &SourceStamp,
        key: CacheKey,
        track: u32,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<CachedWaveform, CacheError> {
        let waveform = self.decode_stream_peaks(audio, track, cancel, deadline)?;
        self.publish_waveform(stamp, key, waveform)
    }

    fn decode_stream_peaks(
        &self,
        audio: &Path,
        track: u32,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<Waveform, CacheError> {
        let tmp = self.tmp_dir.join(format!("{}.s16le", Uuid::new_v4()));
        let job = WaveformJob {
            source: audio.to_path_buf(),
            track,
            sample_rate: self.config.waveform_sample_rate,
            max_seconds: self.config.waveform_max_seconds,
            ffmpeg: self.config.ffmpeg.clone(),
        };
        if let Err(e) = self.decoder.decode_audio(&job, &tmp, cancel, deadline) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if cancel.load(Ordering::SeqCst) {
            let _ = fs::remove_file(&tmp);
            return Err(CacheError::Cancelled);
        }
        let raw_limit = (self.config.waveform_sample_rate as u64)
            .saturating_mul(self.config.waveform_max_seconds)
            .saturating_mul(2)
            .max(2);
        let raw = match read_limited_file(&tmp, raw_limit) {
            Ok(raw) => raw,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        };
        let _ = fs::remove_file(&tmp);
        Ok(compute_waveform(
            &raw,
            self.config.waveform_sample_rate,
            self.config.waveform_buckets,
        ))
    }

    fn publish_waveform(
        &self,
        stamp: &SourceStamp,
        key: CacheKey,
        waveform: Waveform,
    ) -> Result<CachedWaveform, CacheError> {
        self.verify_source_stamp(stamp)?;
        let encoded = encode_waveform(&waveform);
        if encoded.len() as u64 > self.config.max_artifact_bytes {
            return Err(CacheError::TooLarge);
        }
        let final_path = self.artifact_path(&key);
        let write_tmp = self.tmp_dir.join(format!("{}.bin", Uuid::new_v4()));
        if let Err(e) = fs::write(&write_tmp, &encoded) {
            let _ = fs::remove_file(&write_tmp);
            return Err(e.into());
        }
        publish_artifact(&write_tmp, &final_path)?;
        let (final_path, bytes) = self.cached_artifact_metadata(&key)?.ok_or_else(|| {
            CacheError::Decode("published waveform is not a bounded regular file".into())
        })?;
        Ok(CachedWaveform {
            key,
            path: final_path,
            bytes,
            waveform,
        })
    }

    /// Direct single-stream decode, used when the container cannot copy its
    /// audio out.
    fn waveform_from_source(
        &self,
        stamp: &SourceStamp,
        key: CacheKey,
        track: u32,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<CachedWaveform, CacheError> {
        let tmp = self.tmp_dir.join(format!("{}.s16le", Uuid::new_v4()));
        let job = WaveformJob {
            source: stamp.path.clone(),
            track,
            sample_rate: self.config.waveform_sample_rate,
            max_seconds: self.config.waveform_max_seconds,
            ffmpeg: self.config.ffmpeg.clone(),
        };
        if let Err(e) = self.decoder.waveform(&job, &tmp, cancel, deadline) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if cancel.load(Ordering::SeqCst) {
            let _ = fs::remove_file(&tmp);
            return Err(CacheError::Cancelled);
        }
        let raw_limit = (self.config.waveform_sample_rate as u64)
            .saturating_mul(self.config.waveform_max_seconds)
            .saturating_mul(2)
            .max(2);
        let raw = match read_limited_file(&tmp, raw_limit) {
            Ok(raw) => raw,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        };
        let _ = fs::remove_file(&tmp);
        let waveform = compute_waveform(
            &raw,
            self.config.waveform_sample_rate,
            self.config.waveform_buckets,
        );
        self.publish_waveform(stamp, key, waveform)
    }

    fn ensure_source_outside_cache(&self, path: &Path) -> Result<(), CacheError> {
        let canonical_source = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if canonical_source.starts_with(&self.canonical_root) {
            return Err(CacheError::SourceInsideCache(
                canonical_source.display().to_string(),
            ));
        }
        Ok(())
    }

    fn verify_source_stamp(&self, expected: &SourceStamp) -> Result<(), CacheError> {
        let current = match SourceStamp::read(&expected.path) {
            Ok(current) => current,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(CacheError::SourceChanged);
            }
            Err(error) => return Err(error.into()),
        };
        if &current != expected {
            return Err(CacheError::SourceChanged);
        }
        Ok(())
    }

    fn read_artifact_bytes(&self, key: &CacheKey) -> Result<Option<Vec<u8>>, CacheError> {
        let Some((path, _)) = self.cached_artifact_metadata(key)? else {
            return Ok(None);
        };
        read_limited_file(&path, self.config.max_artifact_bytes).map(Some)
    }

    fn cached_artifact_metadata(
        &self,
        key: &CacheKey,
    ) -> Result<Option<(PathBuf, u64)>, CacheError> {
        let path = self.artifact_path(key);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if !meta.file_type().is_file() {
            return Ok(None);
        }
        if meta.len() == 0 || meta.len() > self.config.max_artifact_bytes {
            discard_cache_file(&path)?;
            return Ok(None);
        }
        if !artifact_has_valid_header(key.kind, &path)? {
            discard_cache_file(&path)?;
            return Ok(None);
        }
        Ok(Some((path, meta.len())))
    }

    fn cleanup(&self) -> Result<CleanupStats, CacheError> {
        let now = SystemTime::now();
        let mut entries: Vec<(PathBuf, u64, SystemTime)> = Vec::new();

        for dir in [&self.thumb_dir, &self.wave_dir] {
            let read_dir = match fs::read_dir(dir) {
                Ok(read_dir) => read_dir,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            for entry in read_dir {
                let entry = entry?;
                let file_type = entry.file_type()?;
                if !file_type.is_file() {
                    continue;
                }
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if !is_cache_file(&name) {
                    continue;
                }
                let meta = entry.metadata()?;
                let modified = meta.modified().unwrap_or(UNIX_EPOCH);
                entries.push((entry.path(), meta.len(), modified));
            }
        }

        let mut stats = CleanupStats {
            removed: 0,
            bytes_removed: 0,
        };
        let mut kept = Vec::with_capacity(entries.len());

        for (path, len, modified) in entries {
            let expired = now
                .duration_since(modified)
                .map(|age| age > self.config.ttl)
                .unwrap_or(false);
            if expired {
                if fs::remove_file(&path).is_ok() {
                    stats.removed += 1;
                    stats.bytes_removed += len;
                }
            } else {
                kept.push((path, len, modified));
            }
        }

        kept.sort_by_key(|(_, _, modified)| *modified);
        let mut total_bytes: u64 = kept.iter().map(|(_, len, _)| *len).sum();
        let mut total_entries = kept.len();
        let mut index = 0;

        while (total_bytes > self.config.max_bytes || total_entries > self.config.max_entries)
            && index < kept.len()
        {
            let (path, len, _) = &kept[index];
            if fs::remove_file(path).is_ok() {
                stats.removed += 1;
                stats.bytes_removed += *len;
                total_bytes = total_bytes.saturating_sub(*len);
                total_entries = total_entries.saturating_sub(1);
            }
            index += 1;
        }

        Ok(stats)
    }
}

fn is_cache_file(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    matches!(ext, "jpg" | "bin") && stem.len() == 32 && stem.bytes().all(|b| b.is_ascii_hexdigit())
}

fn read_limited_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>, CacheError> {
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(CacheError::TooLarge);
    }
    Ok(bytes)
}

fn artifact_has_valid_header(kind: ArtifactKind, path: &Path) -> Result<bool, CacheError> {
    let expected = match kind {
        ArtifactKind::Thumbnail => &[0xff_u8, 0xd8][..],
        ArtifactKind::Waveform => &WAVEFORM_MAGIC[..],
    };
    let mut prefix = [0_u8; 4];
    let count = File::open(path)?.read(&mut prefix)?;
    Ok(count >= expected.len() && prefix.starts_with(expected))
}

fn discard_cache_file(path: &Path) -> Result<(), CacheError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn thumbnail_key(
    source: &SourceStamp,
    time: MediaTime,
    max_width: u32,
    max_height: u32,
) -> CacheKey {
    source_key(
        ArtifactKind::Thumbnail,
        b"thumbnail-v2",
        source,
        &[time.millis, max_width as u64, max_height as u64],
    )
}

fn waveform_key(
    source: &SourceStamp,
    track: u32,
    sample_rate: u32,
    buckets: usize,
    max_seconds: u64,
) -> CacheKey {
    source_key(
        ArtifactKind::Waveform,
        b"waveform-v2",
        source,
        &[
            track as u64,
            sample_rate as u64,
            buckets as u64,
            max_seconds,
        ],
    )
}

fn source_key(
    kind: ArtifactKind,
    domain: &[u8],
    source: &SourceStamp,
    arguments: &[u64],
) -> CacheKey {
    let mut identity = Vec::new();
    append_identity_bytes(&mut identity, domain);
    append_identity_path(&mut identity, &source.path);
    identity.extend_from_slice(&source.len.to_le_bytes());
    identity.extend_from_slice(&source.modified_nanos.to_le_bytes());
    identity.extend_from_slice(&(arguments.len() as u64).to_le_bytes());
    for argument in arguments {
        identity.extend_from_slice(&argument.to_le_bytes());
    }
    CacheKey::new(kind, format!("{:032x}", xxh3_128(&identity)))
}

fn append_identity_bytes(identity: &mut Vec<u8>, bytes: &[u8]) {
    identity.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    identity.extend_from_slice(bytes);
}

#[cfg(unix)]
fn append_identity_path(identity: &mut Vec<u8>, path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    append_identity_bytes(identity, path.as_os_str().as_bytes());
}

#[cfg(windows)]
fn append_identity_path(identity: &mut Vec<u8>, path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    let units: Vec<_> = path.as_os_str().encode_wide().collect();
    identity.extend_from_slice(&(units.len() as u64).to_le_bytes());
    for unit in units {
        identity.extend_from_slice(&unit.to_le_bytes());
    }
}

#[cfg(not(any(unix, windows)))]
fn append_identity_path(identity: &mut Vec<u8>, path: &Path) {
    append_identity_bytes(identity, path.to_string_lossy().as_bytes());
}

fn compute_waveform(raw: &[u8], sample_rate: u32, buckets: usize) -> Waveform {
    let samples: Vec<i16> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| i16::from_le_bytes(*chunk))
        .collect();

    if samples.is_empty() {
        return Waveform {
            sample_rate,
            peaks: Vec::new(),
        };
    }

    let bucket_count = buckets.min(samples.len()).max(1);
    let per_bucket = samples.len().div_ceil(bucket_count);
    let mut peaks = Vec::with_capacity(bucket_count);

    for chunk in samples.chunks(per_bucket) {
        let min = *chunk.iter().min().expect("chunk is never empty");
        let max = *chunk.iter().max().expect("chunk is never empty");
        peaks.push(Peak { min, max });
    }

    Waveform { sample_rate, peaks }
}

fn encode_waveform(waveform: &Waveform) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + waveform.peaks.len() * 4);
    out.extend_from_slice(WAVEFORM_MAGIC);
    out.extend_from_slice(&waveform.sample_rate.to_le_bytes());
    out.extend_from_slice(&(waveform.peaks.len() as u32).to_le_bytes());
    for peak in &waveform.peaks {
        out.extend_from_slice(&peak.min.to_le_bytes());
        out.extend_from_slice(&peak.max.to_le_bytes());
    }
    out
}

fn decode_waveform(bytes: &[u8]) -> Result<Waveform, CacheError> {
    if bytes.len() < 12 || &bytes[..4] != WAVEFORM_MAGIC {
        return Err(CacheError::Decode("invalid waveform header".into()));
    }
    let sample_rate = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let count = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    let expected = 12usize
        .checked_add(
            count
                .checked_mul(4)
                .ok_or_else(|| CacheError::Decode("waveform peak count overflows".into()))?,
        )
        .ok_or_else(|| CacheError::Decode("waveform size overflows".into()))?;
    if bytes.len() != expected {
        return Err(CacheError::Decode("invalid waveform payload length".into()));
    }

    let mut peaks = Vec::with_capacity(count);
    for chunk in bytes[12..].as_chunks::<4>().0 {
        let min = i16::from_le_bytes([chunk[0], chunk[1]]);
        let max = i16::from_le_bytes([chunk[2], chunk[3]]);
        peaks.push(Peak { min, max });
    }
    Ok(Waveform { sample_rate, peaks })
}

enum Job {
    Thumbnail {
        inner: Arc<Inner>,
        key: CacheKey,
        stamp: SourceStamp,
        time: MediaTime,
        cancel: Arc<AtomicBool>,
        abandoned: Arc<AtomicBool>,
        deadline: Instant,
        tx: Sender<Result<CachedArtifact, CacheError>>,
    },
    Timeline {
        inner: Arc<Inner>,
        stamp: SourceStamp,
        times: Vec<MediaTime>,
        cancel: Arc<AtomicBool>,
        abandoned: Arc<AtomicBool>,
        deadline: Instant,
        tx: Sender<Result<Vec<CachedArtifact>, CacheError>>,
    },
    Waveform {
        inner: Arc<Inner>,
        request: WaveformRequest,
        cancel: Arc<AtomicBool>,
        abandoned: Arc<AtomicBool>,
        deadline: Instant,
        tx: Sender<Result<CachedWaveform, CacheError>>,
    },
}

impl Job {
    fn cancellation(&self) -> &Arc<AtomicBool> {
        match self {
            Self::Thumbnail { cancel, .. }
            | Self::Timeline { cancel, .. }
            | Self::Waveform { cancel, .. } => cancel,
        }
    }

    fn cancel(&self) {
        self.cancellation().store(true, Ordering::SeqCst);
    }

    fn is_abandoned(&self) -> bool {
        match self {
            Self::Thumbnail { abandoned, .. }
            | Self::Timeline { abandoned, .. }
            | Self::Waveform { abandoned, .. } => abandoned.load(Ordering::SeqCst),
        }
    }

    fn run(self) {
        match self {
            Self::Thumbnail {
                inner,
                key,
                stamp,
                time,
                cancel,
                abandoned: _,
                deadline,
                tx,
            } => {
                let result = inner.thumbnail_job(key, stamp, time, &cancel, deadline);
                if matches!(result, Err(CacheError::Cancelled)) {
                    load_trace!("cache-cancel", "thumbnail t={}ms", time.millis());
                }
                let _ = tx.send(result);
            }
            Self::Timeline {
                inner,
                stamp,
                times,
                cancel,
                abandoned: _,
                deadline,
                tx,
            } => {
                let mut artifacts = Vec::with_capacity(times.len());
                let mut last_frame_error = None;
                for time in times {
                    if cancel.load(Ordering::SeqCst) {
                        load_trace!("cache-cancel", "timeline t={}ms", time.millis());
                        let _ = tx.send(Err(CacheError::Cancelled));
                        return;
                    }
                    let key = thumbnail_key(
                        &stamp,
                        time,
                        inner.config.thumbnail_max.0,
                        inner.config.thumbnail_max.1,
                    );
                    match inner.thumbnail_job(key, stamp.clone(), time, &cancel, deadline) {
                        Ok(artifact) => artifacts.push(artifact),
                        Err(
                            error @ (CacheError::Cancelled
                            | CacheError::Timeout
                            | CacheError::Io(_)
                            | CacheError::Unavailable
                            | CacheError::SourceChanged
                            | CacheError::SourceInsideCache(_)),
                        ) => {
                            let _ = tx.send(Err(error));
                            return;
                        }
                        Err(error) => last_frame_error = Some(error),
                    }
                }
                let result = match last_frame_error {
                    Some(error) if artifacts.is_empty() => Err(error),
                    _ => Ok(artifacts),
                };
                let _ = tx.send(result);
            }
            Self::Waveform {
                inner,
                request,
                cancel,
                abandoned: _,
                deadline,
                tx,
            } => {
                inner.waveform_job(request, &cancel, deadline, &tx);
            }
        }
    }

    fn send_error(self, error: CacheError) {
        match self {
            Self::Thumbnail { tx, .. } => {
                let _ = tx.send(Err(error));
            }
            Self::Timeline { tx, .. } => {
                let _ = tx.send(Err(error));
            }
            Self::Waveform { tx, .. } => {
                let _ = tx.send(Err(error));
            }
        }
    }
}

struct WorkerPool {
    state: Arc<(Mutex<VecDeque<Job>>, Condvar)>,
    shutdown: Arc<AtomicBool>,
    /// While set, workers stop claiming new jobs. Thumbnail and waveform
    /// decoding is disk- and CPU-heavy, so the editor raises this during
    /// playback start, seeks and pointer interaction; mpv must never queue
    /// behind preview analysis.
    interactive: Arc<AtomicBool>,
    /// Jobs actually handed to a worker (diagnostic).
    started: Arc<AtomicU64>,
    active_cancellations: Arc<Mutex<Vec<Weak<AtomicBool>>>>,
    capacity: usize,
    workers: Vec<JoinHandle<()>>,
}

impl WorkerPool {
    fn new(worker_count: usize, capacity: usize) -> Result<Self, CacheError> {
        let state = Arc::new((
            Mutex::new(VecDeque::with_capacity(capacity)),
            Condvar::new(),
        ));
        let shutdown = Arc::new(AtomicBool::new(false));
        let interactive = Arc::new(AtomicBool::new(false));
        let started = Arc::new(AtomicU64::new(0));
        let active_cancellations = Arc::new(Mutex::new(Vec::new()));
        let mut workers: Vec<JoinHandle<()>> = Vec::with_capacity(worker_count);

        for index in 0..worker_count {
            let worker_state = Arc::clone(&state);
            let worker_shutdown = Arc::clone(&shutdown);
            let worker_interactive = Arc::clone(&interactive);
            let worker_started = Arc::clone(&started);
            let worker_cancellations = Arc::clone(&active_cancellations);
            let handle = match thread::Builder::new()
                .name(format!("clip-cache-worker-{index}"))
                .spawn(move || {
                    worker_loop(
                        worker_state,
                        worker_shutdown,
                        worker_interactive,
                        worker_started,
                        worker_cancellations,
                    )
                }) {
                Ok(handle) => handle,
                Err(error) => {
                    shutdown.store(true, Ordering::SeqCst);
                    state.1.notify_all();
                    for worker in workers.drain(..) {
                        let _ = worker.join();
                    }
                    return Err(error.into());
                }
            };
            workers.push(handle);
        }

        Ok(Self {
            state,
            shutdown,
            interactive,
            started,
            active_cancellations,
            capacity,
            workers,
        })
    }

    /// Number of preview-analysis jobs handed to workers since startup.
    fn started_jobs(&self) -> u64 {
        self.started.load(Ordering::Relaxed)
    }

    /// Defer or resume claiming queued analysis jobs. Jobs already running are
    /// not interrupted; this only stops new ffmpeg work from competing with
    /// playback start and seek bursts.
    fn set_interactive(&self, interactive: bool) {
        self.interactive.store(interactive, Ordering::SeqCst);
        if !interactive {
            self.state.1.notify_all();
        }
    }

    fn try_enqueue(&self, job: Job) -> Result<(), Box<(CacheError, Job)>> {
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(Box::new((CacheError::Unavailable, job)));
        }
        let (queue, available) = &*self.state;
        let mut queue = queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(Box::new((CacheError::Unavailable, job)));
        }
        queue.retain(|queued| !queued.is_abandoned());
        if queue.len() >= self.capacity {
            return Err(Box::new((CacheError::QueueFull, job)));
        }
        queue.push_back(job);
        available.notify_one();
        Ok(())
    }

    fn cancel_current_work(&self) {
        let (queue, available) = &*self.state;
        let cancelled = {
            let mut queue = queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.drain(..).collect::<Vec<_>>()
        };
        for job in cancelled {
            job.cancel();
            job.send_error(CacheError::Cancelled);
        }
        cancel_active(&self.active_cancellations);
        available.notify_all();
    }

    fn shutdown(&mut self) {
        if self.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }

        {
            let (queue, _) = &*self.state;
            let queue = queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for job in queue.iter() {
                job.cancel();
            }
        }
        cancel_active(&self.active_cancellations);
        self.state.1.notify_all();

        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn worker_loop(
    state: Arc<(Mutex<VecDeque<Job>>, Condvar)>,
    shutdown: Arc<AtomicBool>,
    interactive: Arc<AtomicBool>,
    started: Arc<AtomicU64>,
    active_cancellations: Arc<Mutex<Vec<Weak<AtomicBool>>>>,
) {
    let (queue, available) = &*state;
    loop {
        let job = {
            let mut queue = queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let job = loop {
                if shutdown.load(Ordering::SeqCst) {
                    return;
                }
                if interactive.load(Ordering::SeqCst) {
                    // Do not start new ffmpeg work while mpv is loading or
                    // seeking. Re-check periodically so a forgotten flag can
                    // never wedge the queue.
                    let (guard, _) = available
                        .wait_timeout(queue, Duration::from_millis(50))
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    queue = guard;
                    continue;
                }
                if let Some(job) = queue.pop_front() {
                    started.fetch_add(1, Ordering::Relaxed);
                    break job;
                }
                queue = available
                    .wait(queue)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            };
            let mut active = active_cancellations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            active.retain(|cancel| cancel.strong_count() > 0);
            active.push(Arc::downgrade(job.cancellation()));
            job
        };
        if shutdown.load(Ordering::SeqCst) {
            job.cancel();
        }
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.run()));
    }
}

fn cancel_active(active_cancellations: &Mutex<Vec<Weak<AtomicBool>>>) {
    let mut active = active_cancellations
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for cancel in active.drain(..) {
        if let Some(cancel) = cancel.upgrade() {
            cancel.store(true, Ordering::SeqCst);
        }
    }
}

fn prepare_cache_directory(root: &Path, directory: &Path) -> Result<(), CacheError> {
    fs::create_dir_all(directory)?;
    let canonical = fs::canonicalize(directory)?;
    if !canonical.starts_with(root) {
        return Err(CacheError::InvalidConfig(format!(
            "cache subdirectory {} resolves outside the cache root",
            directory.display()
        )));
    }
    Ok(())
}

fn publish_artifact(temporary: &Path, final_path: &Path) -> Result<(), CacheError> {
    match fs::rename(temporary, final_path) {
        Ok(()) => Ok(()),
        Err(rename_error) => {
            let existing = match fs::symlink_metadata(final_path) {
                Ok(metadata) if metadata.file_type().is_file() => {
                    let _ = fs::remove_file(temporary);
                    return Ok(());
                }
                Ok(_) => {
                    return Err(CacheError::Decode(format!(
                        "{} exists and is not a regular file",
                        final_path.display()
                    )));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => Some(error),
            };
            let _ = fs::remove_file(temporary);
            match existing {
                Some(error) => Err(error.into()),
                None => Err(rename_error.into()),
            }
        }
    }
}

fn queued_request<T>(
    workers: &WorkerPool,
    job: Job,
    rx: Receiver<Result<T, CacheError>>,
    cancel: Arc<AtomicBool>,
    abandoned: Arc<AtomicBool>,
) -> Request<T> {
    if let Err(rejection) = workers.try_enqueue(job) {
        let (error, job) = *rejection;
        job.send_error(error);
    }
    Request {
        rx: Some(rx),
        cancel,
        abandoned,
        cancel_on_drop: true,
    }
}

struct ThumbnailJob {
    source: PathBuf,
    timestamp: MediaTime,
    max_width: u32,
    max_height: u32,
    ffmpeg: PathBuf,
}

/// One waveform extraction: the requested stream plus the siblings that share
/// its demux pass.
struct WaveformRequest {
    key: CacheKey,
    stamp: SourceStamp,
    track: u32,
    companions: Vec<u32>,
}

struct WaveformJob {
    source: PathBuf,
    track: u32,
    sample_rate: u32,
    max_seconds: u64,
    ffmpeg: PathBuf,
}

/// Copies every audio stream of an interleaved recording into one local file.
struct AudioDemuxJob {
    source: PathBuf,
    max_seconds: u64,
    ffmpeg: PathBuf,
}

trait Decoder: Send + Sync {
    fn thumbnail(
        &self,
        job: &ThumbnailJob,
        out: &Path,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<(), CacheError>;

    fn waveform(
        &self,
        job: &WaveformJob,
        out: &Path,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<(), CacheError>;

    /// Decodes one stream straight to raw mono samples. The input is already
    /// an audio-only demux, so no copy step is needed.
    fn decode_audio(
        &self,
        job: &WaveformJob,
        out: &Path,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<(), CacheError> {
        self.waveform(job, out, cancel, deadline)
    }

    /// Demuxes all audio streams into `out`. Test decoders inherit a
    /// placeholder: they generate their audio without reading a source.
    fn demux_audio(
        &self,
        _job: &AudioDemuxJob,
        out: &Path,
        _cancel: &AtomicBool,
        _deadline: Instant,
    ) -> Result<(), CacheError> {
        fs::write(out, [])?;
        Ok(())
    }
}

struct FfmpegDecoder;

impl FfmpegDecoder {
    fn thumbnail(
        &self,
        job: &ThumbnailJob,
        out: &Path,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<(), CacheError> {
        let fast = self.thumbnail_attempt(job, out, cancel, deadline, true);
        let produced = fast.is_ok() && fs::metadata(out).is_ok_and(|meta| meta.len() > 0);
        if produced || cancel.load(Ordering::Relaxed) {
            return fast;
        }
        // Some recordings (for example clips trimmed by Medal) contain a single
        // keyframe at the very start, so keyframe-only decoding after the seek
        // point yields no frame at all. Fall back to a normal decode once.
        let _ = fs::remove_file(out);
        self.thumbnail_attempt(job, out, cancel, deadline, false)
    }

    fn thumbnail_attempt(
        &self,
        job: &ThumbnailJob,
        out: &Path,
        cancel: &AtomicBool,
        deadline: Instant,
        keyframes_only: bool,
    ) -> Result<(), CacheError> {
        let mut command = cache_media_command(&job.ffmpeg);
        command
            .arg("-nostdin")
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-y")
            .arg("-ss")
            .arg(job.timestamp.ffmpeg_seconds());
        if keyframes_only {
            // A 320x180 timeline thumbnail does not need an exact frame; the
            // nearest keyframe avoids decoding a whole GOP per sample, which
            // used to cost seconds of disk reads per timeline row.
            command
                .arg("-noaccurate_seek")
                .arg("-skip_frame")
                .arg("nokey");
        }
        command
            .arg("-i")
            .arg(&job.source)
            .arg("-map")
            .arg("0:v:0")
            .arg("-frames:v")
            .arg("1")
            .arg("-an")
            .arg("-vf")
            .arg(format!(
                "scale={}:{}:force_original_aspect_ratio=decrease",
                job.max_width, job.max_height
            ))
            .arg("-q:v")
            .arg("3")
            .arg("-f")
            .arg("image2")
            .arg(out);
        spawn_traced(&mut command, cancel, deadline, "thumbnail")
    }

    fn waveform(
        &self,
        job: &WaveformJob,
        out: &Path,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<(), CacheError> {
        // Demuxing only the audio track and copying it (no decode) reads far
        // less of an interleaved recording than decoding it in one pass:
        // ~150 MB instead of ~440 MB for a 9-minute 1440p clip. The small
        // audio-only file is then decoded into peaks at negligible cost.
        let audio_copy = out.with_extension("audio.mka");
        let copy = {
            let mut command = cache_media_command(&job.ffmpeg);
            command
                .arg("-nostdin")
                .arg("-hide_banner")
                .arg("-loglevel")
                .arg("error")
                .arg("-y")
                .arg("-i")
                .arg(&job.source)
                .arg("-map")
                .arg(format!("0:a:{}", job.track))
                .arg("-vn")
                .arg("-c:a")
                .arg("copy")
                .arg("-t")
                .arg(job.max_seconds.to_string())
                .arg("-f")
                .arg("matroska")
                .arg(&audio_copy);
            spawn_traced(&mut command, cancel, deadline, "waveform-demux")
        };
        let result = match copy {
            Ok(()) => {
                let mut command = cache_media_command(&job.ffmpeg);
                command
                    .arg("-nostdin")
                    .arg("-hide_banner")
                    .arg("-loglevel")
                    .arg("error")
                    .arg("-y")
                    .arg("-i")
                    .arg(&audio_copy)
                    .arg("-vn")
                    .arg("-ac")
                    .arg("1")
                    .arg("-ar")
                    .arg(job.sample_rate.to_string())
                    .arg("-f")
                    .arg("s16le")
                    .arg("-acodec")
                    .arg("pcm_s16le")
                    .arg(out);
                spawn_traced(&mut command, cancel, deadline, "waveform-decode")
            }
            Err(error) => {
                if cancel.load(Ordering::SeqCst) || Instant::now() >= deadline {
                    let _ = fs::remove_file(&audio_copy);
                    return Err(error);
                }
                // Not every container allows a copy of every audio codec.
                // Fall back to the single-pass decode so previews still work.
                let mut command = cache_media_command(&job.ffmpeg);
                command
                    .arg("-nostdin")
                    .arg("-hide_banner")
                    .arg("-loglevel")
                    .arg("error")
                    .arg("-y")
                    .arg("-i")
                    .arg(&job.source)
                    .arg("-map")
                    .arg(format!("0:a:{}", job.track))
                    .arg("-vn")
                    .arg("-ac")
                    .arg("1")
                    .arg("-ar")
                    .arg(job.sample_rate.to_string())
                    .arg("-t")
                    .arg(job.max_seconds.to_string())
                    .arg("-f")
                    .arg("s16le")
                    .arg("-acodec")
                    .arg("pcm_s16le")
                    .arg(out);
                let fallback =
                    spawn_traced(&mut command, cancel, deadline, "waveform-decode-direct");
                if fallback.is_err() {
                    let _ = fs::remove_file(&audio_copy);
                    return Err(error);
                }
                fallback
            }
        };
        let _ = fs::remove_file(&audio_copy);
        result
    }

    fn demux_audio(
        &self,
        job: &AudioDemuxJob,
        out: &Path,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<(), CacheError> {
        let mut command = cache_media_command(&job.ffmpeg);
        command
            .arg("-nostdin")
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-y")
            .arg("-i")
            .arg(&job.source)
            .arg("-map")
            .arg("0:a")
            .arg("-vn")
            .arg("-c:a")
            .arg("copy")
            .arg("-t")
            .arg(job.max_seconds.to_string())
            .arg("-f")
            .arg("matroska")
            .arg(out);
        spawn_traced(&mut command, cancel, deadline, "waveform-demux")
    }

    fn decode_audio(
        &self,
        job: &WaveformJob,
        out: &Path,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<(), CacheError> {
        let mut command = cache_media_command(&job.ffmpeg);
        command
            .arg("-nostdin")
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-y")
            .arg("-i")
            .arg(&job.source)
            .arg("-map")
            .arg(format!("0:a:{}", job.track))
            .arg("-vn")
            .arg("-ac")
            .arg("1")
            .arg("-ar")
            .arg(job.sample_rate.to_string())
            .arg("-t")
            .arg(job.max_seconds.to_string())
            .arg("-f")
            .arg("s16le")
            .arg("-acodec")
            .arg("pcm_s16le")
            .arg(out);
        spawn_traced(&mut command, cancel, deadline, "waveform-decode-direct")
    }
}

impl Decoder for FfmpegDecoder {
    fn decode_audio(
        &self,
        job: &WaveformJob,
        out: &Path,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<(), CacheError> {
        FfmpegDecoder::decode_audio(self, job, out, cancel, deadline)?;
        if cancel.load(Ordering::SeqCst) {
            return Err(CacheError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(CacheError::Timeout);
        }
        if !out.is_file() {
            return Err(CacheError::Decode(
                "ffmpeg produced no waveform output".into(),
            ));
        }
        Ok(())
    }

    fn demux_audio(
        &self,
        job: &AudioDemuxJob,
        out: &Path,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<(), CacheError> {
        FfmpegDecoder::demux_audio(self, job, out, cancel, deadline)?;
        if cancel.load(Ordering::SeqCst) {
            return Err(CacheError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(CacheError::Timeout);
        }
        if !out.is_file() {
            return Err(CacheError::Decode(
                "ffmpeg produced no audio demux output".into(),
            ));
        }
        Ok(())
    }

    fn thumbnail(
        &self,
        job: &ThumbnailJob,
        out: &Path,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<(), CacheError> {
        FfmpegDecoder::thumbnail(self, job, out, cancel, deadline)?;
        if cancel.load(Ordering::SeqCst) {
            return Err(CacheError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(CacheError::Timeout);
        }
        if !out.is_file() {
            return Err(CacheError::Decode(
                "ffmpeg produced no thumbnail output".into(),
            ));
        }
        Ok(())
    }

    fn waveform(
        &self,
        job: &WaveformJob,
        out: &Path,
        cancel: &AtomicBool,
        deadline: Instant,
    ) -> Result<(), CacheError> {
        FfmpegDecoder::waveform(self, job, out, cancel, deadline)?;
        if cancel.load(Ordering::SeqCst) {
            return Err(CacheError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(CacheError::Timeout);
        }
        if !out.is_file() {
            return Err(CacheError::Decode(
                "ffmpeg produced no waveform output".into(),
            ));
        }
        Ok(())
    }
}

/// Spawns one ffmpeg child and traces its lifetime (opt-in).
///
/// Preview extraction is the only place this crate spawns media processes, so
/// the load trace can attribute every disk-heavy child to its job kind.
fn spawn_traced(
    command: &mut Command,
    cancel: &AtomicBool,
    deadline: Instant,
    kind: &str,
) -> Result<(), CacheError> {
    let started = load_trace::enabled().then(Instant::now);
    load_trace!("ffmpeg-spawn", "{kind}");
    let result = run_ffmpeg(command, cancel, deadline);
    if let Some(started) = started {
        load_trace!(
            "ffmpeg-exit",
            "{kind} ok={} ms={:.0}",
            result.is_ok(),
            started.elapsed().as_secs_f64() * 1_000.0
        );
    }
    result
}

fn run_ffmpeg(
    command: &mut Command,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Result<(), CacheError> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    wait_child(&mut child, cancel, deadline)
}

fn wait_child(child: &mut Child, cancel: &AtomicBool, deadline: Instant) -> Result<(), CacheError> {
    loop {
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CacheError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                return Err(CacheError::Ffmpeg(format!("ffmpeg exited with {status}")));
            }
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.into());
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CacheError::Timeout);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::Arc;
    use tempfile::TempDir;

    struct FakeDecoder {
        delay: Duration,
        thumbnail: Vec<u8>,
        raw_audio: Vec<u8>,
    }

    impl FakeDecoder {
        fn new(delay: Duration, thumbnail: Vec<u8>, raw_audio: Vec<u8>) -> Self {
            Self {
                delay,
                thumbnail,
                raw_audio,
            }
        }

        fn wait(&self, cancel: &AtomicBool, deadline: Instant) -> Result<(), CacheError> {
            let start = Instant::now();
            while start.elapsed() < self.delay {
                if cancel.load(Ordering::SeqCst) {
                    return Err(CacheError::Cancelled);
                }
                if Instant::now() >= deadline {
                    return Err(CacheError::Timeout);
                }
                thread::sleep(Duration::from_millis(5));
            }
            if cancel.load(Ordering::SeqCst) {
                return Err(CacheError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(CacheError::Timeout);
            }
            Ok(())
        }
    }

    impl Decoder for FakeDecoder {
        fn thumbnail(
            &self,
            _job: &ThumbnailJob,
            out: &Path,
            cancel: &AtomicBool,
            deadline: Instant,
        ) -> Result<(), CacheError> {
            self.wait(cancel, deadline)?;
            fs::write(out, &self.thumbnail)?;
            Ok(())
        }

        fn waveform(
            &self,
            _job: &WaveformJob,
            out: &Path,
            cancel: &AtomicBool,
            deadline: Instant,
        ) -> Result<(), CacheError> {
            self.wait(cancel, deadline)?;
            fs::write(out, &self.raw_audio)?;
            Ok(())
        }
    }

    struct SelectiveDelayDecoder {
        slow: Duration,
        fast_at: u64,
    }

    impl SelectiveDelayDecoder {
        fn wait_for(
            &self,
            time: MediaTime,
            cancel: &AtomicBool,
            deadline: Instant,
        ) -> Result<(), CacheError> {
            if time.millis() == self.fast_at {
                return Ok(());
            }
            let start = Instant::now();
            while start.elapsed() < self.slow {
                if cancel.load(Ordering::SeqCst) {
                    return Err(CacheError::Cancelled);
                }
                if Instant::now() >= deadline {
                    return Err(CacheError::Timeout);
                }
                thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        }
    }

    impl Decoder for SelectiveDelayDecoder {
        fn thumbnail(
            &self,
            job: &ThumbnailJob,
            out: &Path,
            cancel: &AtomicBool,
            deadline: Instant,
        ) -> Result<(), CacheError> {
            self.wait_for(job.timestamp, cancel, deadline)?;
            fs::write(out, b"\xff\xd8\xffselected")?;
            Ok(())
        }

        fn waveform(
            &self,
            _job: &WaveformJob,
            _out: &Path,
            _cancel: &AtomicBool,
            _deadline: Instant,
        ) -> Result<(), CacheError> {
            Ok(())
        }
    }

    struct OneBadTimestampDecoder {
        bad_timestamp: u64,
    }

    impl Decoder for OneBadTimestampDecoder {
        fn thumbnail(
            &self,
            job: &ThumbnailJob,
            out: &Path,
            _cancel: &AtomicBool,
            _deadline: Instant,
        ) -> Result<(), CacheError> {
            if job.timestamp.millis() == self.bad_timestamp {
                return Err(CacheError::Decode("sample could not be decoded".into()));
            }
            fs::write(out, b"\xff\xd8\xffgood-frame")?;
            Ok(())
        }

        fn waveform(
            &self,
            _job: &WaveformJob,
            _out: &Path,
            _cancel: &AtomicBool,
            _deadline: Instant,
        ) -> Result<(), CacheError> {
            Ok(())
        }
    }

    struct MutatingSourceDecoder {
        source: PathBuf,
    }

    impl Decoder for MutatingSourceDecoder {
        fn thumbnail(
            &self,
            _job: &ThumbnailJob,
            out: &Path,
            _cancel: &AtomicBool,
            _deadline: Instant,
        ) -> Result<(), CacheError> {
            fs::write(out, b"stale artifact")?;
            fs::write(&self.source, b"a source changed while decoding")?;
            Ok(())
        }

        fn waveform(
            &self,
            _job: &WaveformJob,
            _out: &Path,
            _cancel: &AtomicBool,
            _deadline: Instant,
        ) -> Result<(), CacheError> {
            Ok(())
        }
    }

    fn fake_cache(
        dir: &TempDir,
        decoder: Arc<dyn Decoder>,
        tune: impl FnOnce(&mut CacheConfig),
    ) -> Cache {
        let mut config = CacheConfig::new(dir.path().join("cache"));
        config.cleanup_interval = Duration::from_secs(3600);
        config.ttl = Duration::from_secs(3600);
        config.job_timeout = Duration::from_secs(3);
        config.max_bytes = 8 * 1024 * 1024;
        config.max_entries = 128;
        config.max_artifact_bytes = 1024 * 1024;
        tune(&mut config);
        Cache::new_with_decoder(config, decoder).expect("cache")
    }

    fn stamp(dir: &TempDir) -> SourceStamp {
        let path = dir.path().join("source.mp4");
        fs::write(&path, b"source bytes").expect("source fixture");
        SourceStamp::read(path).expect("source stamp")
    }

    fn samples_to_raw(samples: &[i16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(samples.len() * 2);
        for sample in samples {
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }

    #[test]
    fn keys_are_stable_and_sensitive() {
        let source = SourceStamp {
            path: PathBuf::from("/media/input.mp4"),
            len: 10,
            modified_nanos: 20,
        };
        let a = thumbnail_key(&source, MediaTime::from_millis(100), 320, 180);
        let b = thumbnail_key(&source, MediaTime::from_millis(100), 320, 180);
        assert_eq!(a, b);

        let later = thumbnail_key(&source, MediaTime::from_millis(101), 320, 180);
        assert_ne!(a, later);

        let mut changed = source.clone();
        changed.modified_nanos += 1;
        let changed_key = thumbnail_key(&changed, MediaTime::from_millis(100), 320, 180);
        assert_ne!(a, changed_key);

        let w0 = waveform_key(&source, 0, 8000, 800, 600);
        let w1 = waveform_key(&source, 1, 8000, 800, 600);
        assert_ne!(w0, w1);
        assert_eq!(w0.kind(), ArtifactKind::Waveform);
        assert_eq!(a.kind(), ArtifactKind::Thumbnail);
    }

    #[cfg(windows)]
    #[test]
    fn windows_source_keys_preserve_distinct_utf16_names() {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;

        let source_a = SourceStamp {
            path: PathBuf::from(OsString::from_wide(&['a' as u16, 0xD800])),
            len: 10,
            modified_nanos: 20,
        };
        let source_b = SourceStamp {
            path: PathBuf::from(OsString::from_wide(&['a' as u16, 0xDC00])),
            len: 10,
            modified_nanos: 20,
        };

        assert_eq!(
            source_a.path.to_string_lossy(),
            source_b.path.to_string_lossy()
        );
        assert_ne!(
            thumbnail_key(&source_a, MediaTime::from_millis(100), 320, 180),
            thumbnail_key(&source_b, MediaTime::from_millis(100), 320, 180)
        );
    }

    #[test]
    fn request_is_nonblocking_and_cache_roundtrip() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let decoder = Arc::new(FakeDecoder::new(
            Duration::from_millis(500),
            b"\xff\xd8\xffjpeg-data".to_vec(),
            Vec::new(),
        ));
        let cache = fake_cache(&temp, decoder, |config| {
            config.job_timeout = Duration::from_secs(3);
        });

        let started = Instant::now();
        let request = cache.request_thumbnail(stamp(&temp), MediaTime::from_millis(0));
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "request blocked the caller"
        );

        let artifact = request
            .receiver()
            .recv_timeout(Duration::from_secs(3))
            .expect("completion")
            .expect("artifact");
        assert_eq!(fs::read(&artifact.path).unwrap(), b"\xff\xd8\xffjpeg-data");
        assert!(artifact.path.starts_with(temp.path()));

        let cached = cache.read(&artifact.key).unwrap().expect("cached bytes");
        assert_eq!(cached, b"\xff\xd8\xffjpeg-data");

        assert!(cache.evict(&artifact.key).unwrap());
        assert!(cache.read(&artifact.key).unwrap().is_none());
    }

    #[test]
    fn timeline_returns_bounded_contact_thumbnails() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let decoder = Arc::new(FakeDecoder::new(
            Duration::ZERO,
            b"\xff\xd8\xffframe".to_vec(),
            Vec::new(),
        ));
        let cache = fake_cache(&temp, decoder, |config| {
            config.thumbnail_max = (160, 90);
        });

        let request = cache.request_timeline_thumbnails(
            stamp(&temp),
            vec![
                MediaTime::from_millis(0),
                MediaTime::from_millis(1000),
                MediaTime::from_millis(2500),
            ],
        );
        let artifacts = request
            .receiver()
            .recv_timeout(Duration::from_secs(3))
            .expect("completion")
            .expect("timeline");

        assert_eq!(artifacts.len(), 3);
        assert_eq!(artifacts[0].key.kind(), ArtifactKind::Thumbnail);
        assert_ne!(artifacts[0].key, artifacts[1].key);
        assert_ne!(artifacts[1].key, artifacts[2].key);
        for artifact in artifacts {
            assert!(artifact.path.is_file());
            assert!(artifact.path.starts_with(temp.path()));
        }
    }

    #[test]
    fn timeline_keeps_successful_frames_when_one_sample_fails() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let decoder = Arc::new(OneBadTimestampDecoder {
            bad_timestamp: 1_000,
        });
        let cache = fake_cache(&temp, decoder, |_| {});

        let artifacts = cache
            .request_timeline_thumbnails(
                stamp(&temp),
                vec![
                    MediaTime::from_millis(0),
                    MediaTime::from_millis(1_000),
                    MediaTime::from_millis(2_000),
                ],
            )
            .receiver()
            .recv_timeout(Duration::from_secs(3))
            .expect("completion")
            .expect("partial timeline");

        assert_eq!(artifacts.len(), 2);
        assert!(artifacts.iter().all(|artifact| artifact.path.is_file()));
    }

    #[test]
    fn waveform_is_sampled_and_peak_reduced() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let raw = samples_to_raw(&[0, 0, 1000, -1000, 2000, -2000, 3000, -3000]);
        let decoder = Arc::new(FakeDecoder::new(Duration::ZERO, Vec::new(), raw));
        let cache = fake_cache(&temp, decoder, |config| {
            config.waveform_sample_rate = 4;
            config.waveform_buckets = 2;
            config.waveform_max_seconds = 10;
        });

        let request = cache.request_waveform(stamp(&temp), 0);
        let artifact = request
            .receiver()
            .recv_timeout(Duration::from_secs(3))
            .expect("completion")
            .expect("waveform");

        assert_eq!(artifact.waveform.sample_rate, 4);
        assert_eq!(
            artifact.waveform.peaks,
            vec![
                Peak {
                    min: -1000,
                    max: 1000,
                },
                Peak {
                    min: -3000,
                    max: 3000,
                },
            ]
        );
        let read_back = cache
            .read_waveform(&artifact.key)
            .unwrap()
            .expect("cached waveform");
        assert_eq!(read_back, artifact.waveform);
    }

    /// Writes a constant-amplitude block whose level is derived from the
    /// requested stream, so a wrong stream mapping or a shared cache key
    /// cannot go unnoticed.
    struct StreamAmplitudeDecoder;

    impl Decoder for StreamAmplitudeDecoder {
        fn thumbnail(
            &self,
            _job: &ThumbnailJob,
            out: &Path,
            _cancel: &AtomicBool,
            _deadline: Instant,
        ) -> Result<(), CacheError> {
            fs::write(out, b"\xff\xd8\xffstream")?;
            Ok(())
        }

        fn waveform(
            &self,
            job: &WaveformJob,
            out: &Path,
            _cancel: &AtomicBool,
            _deadline: Instant,
        ) -> Result<(), CacheError> {
            let Some(amplitude) = [1200_i16, 300, 0].get(job.track as usize).copied() else {
                return Err(CacheError::Decode(format!(
                    "stream {} does not exist",
                    job.track
                )));
            };
            let mut samples = Vec::new();
            for _ in 0..8 {
                samples.extend_from_slice(&[-amplitude, amplitude]);
            }
            fs::write(out, samples_to_raw(&samples))?;
            Ok(())
        }
    }

    #[derive(Default)]
    struct DecoderCounters {
        demuxes: AtomicU64,
        waveforms: AtomicU64,
        thumbnails: AtomicU64,
    }

    /// Delegates to `StreamAmplitudeDecoder` and records every decode call.
    struct CountingDecoder {
        counters: Arc<DecoderCounters>,
    }

    impl Decoder for CountingDecoder {
        fn thumbnail(
            &self,
            job: &ThumbnailJob,
            out: &Path,
            cancel: &AtomicBool,
            deadline: Instant,
        ) -> Result<(), CacheError> {
            self.counters.thumbnails.fetch_add(1, Ordering::SeqCst);
            StreamAmplitudeDecoder.thumbnail(job, out, cancel, deadline)
        }

        fn waveform(
            &self,
            job: &WaveformJob,
            out: &Path,
            cancel: &AtomicBool,
            deadline: Instant,
        ) -> Result<(), CacheError> {
            self.counters.waveforms.fetch_add(1, Ordering::SeqCst);
            StreamAmplitudeDecoder.waveform(job, out, cancel, deadline)
        }

        fn demux_audio(
            &self,
            _job: &AudioDemuxJob,
            out: &Path,
            _cancel: &AtomicBool,
            _deadline: Instant,
        ) -> Result<(), CacheError> {
            self.counters.demuxes.fetch_add(1, Ordering::SeqCst);
            fs::write(out, b"matroska")?;
            Ok(())
        }
    }

    fn amplitude_decoder() -> (Arc<dyn Decoder>, Arc<DecoderCounters>) {
        let counters = Arc::new(DecoderCounters::default());
        let decoder = Arc::new(CountingDecoder {
            counters: Arc::clone(&counters),
        });
        (decoder, counters)
    }

    fn peak_level(waveform: &Waveform) -> u16 {
        waveform
            .peaks
            .iter()
            .map(|peak| peak.max.unsigned_abs().max(peak.min.unsigned_abs()))
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn a_companion_file_has_its_own_stable_waveform_key() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let (decoder, counters) = amplitude_decoder();
        let cache = fake_cache(&temp, decoder, |config| {
            config.waveform_sample_rate = 4;
            config.waveform_buckets = 2;
            config.waveform_max_seconds = 10;
        });
        let video = stamp(&temp);
        let audio_path = temp.path().join("source.m4a");
        fs::write(&audio_path, b"microphone bytes").expect("companion fixture");
        let companion = SourceStamp::read(&audio_path).expect("companion stamp");

        let request = |source: &SourceStamp| {
            cache
                .request_waveform(source.clone(), 0)
                .receiver()
                .recv_timeout(Duration::from_secs(5))
                .expect("completion")
                .expect("waveform")
        };

        let first = request(&companion);
        assert_eq!(peak_level(&first.waveform), 1200);
        let demux_after_first = counters.demuxes.load(Ordering::SeqCst);
        let decodes_after_first = counters.waveforms.load(Ordering::SeqCst);
        assert_eq!(demux_after_first, 1);

        // The unchanged m4a is served from the cache, never re-decoded.
        let second = request(&companion);
        assert_eq!(peak_level(&second.waveform), 1200);
        assert_eq!(
            counters.demuxes.load(Ordering::SeqCst),
            demux_after_first,
            "an unchanged companion must not be re-demuxed"
        );
        assert_eq!(
            counters.waveforms.load(Ordering::SeqCst),
            decodes_after_first,
            "an unchanged companion must not be re-decoded"
        );

        // The video and the companion never share a key, even for stream 0.
        let _ = request(&video);
        assert_eq!(
            counters.demuxes.load(Ordering::SeqCst),
            demux_after_first + 1,
            "the video is a different waveform source"
        );

        // Replacing the m4a changes only the companion key.
        thread::sleep(Duration::from_millis(5));
        fs::write(&audio_path, b"microphone bytes replaced").expect("replacement fixture");
        let replaced = SourceStamp::read(&audio_path).expect("replacement stamp");
        assert_ne!(replaced, companion);
        let _ = request(&replaced);
        assert_eq!(
            counters.demuxes.load(Ordering::SeqCst),
            demux_after_first + 2,
            "a changed companion is decoded once more"
        );
    }

    #[test]
    fn one_demux_pass_produces_every_companion_waveform() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let (decoder, counters) = amplitude_decoder();
        let cache = fake_cache(&temp, decoder, |config| {
            config.waveform_sample_rate = 4;
            config.waveform_buckets = 2;
            config.waveform_max_seconds = 10;
        });
        let source = stamp(&temp);

        let receiver = cache
            .request_waveform_with_companions(source.clone(), 0, vec![0, 1, 2])
            .into_cancellable_receiver();
        let first = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("completion")
            .expect("waveform");
        assert_eq!(peak_level(&first.waveform), 1200);
        assert_eq!(counters.demuxes.load(Ordering::SeqCst), 1);
        // The requested stream is delivered first; the caller keeps the
        // receiver so the sibling streams can finish from the same read.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match receiver.try_recv() {
                Err(mpsc::TryRecvError::Disconnected) => break,
                Err(mpsc::TryRecvError::Empty) => {
                    assert!(
                        Instant::now() < deadline,
                        "sibling waveforms did not finish"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                Ok(_) => {}
            }
        }
        drop(receiver);

        // The siblings requested with the first waveform are already cached;
        // asking for them later must not read the recording again.
        for (track, expected) in [(1_u32, 300_u16), (2, 0)] {
            let artifact = cache
                .request_waveform(source.clone(), track)
                .receiver()
                .recv_timeout(Duration::from_secs(5))
                .expect("completion")
                .expect("waveform");
            assert_eq!(peak_level(&artifact.waveform), expected);
        }
        assert_eq!(
            counters.demuxes.load(Ordering::SeqCst),
            1,
            "sibling waveforms come from the same demux pass"
        );
    }

    #[test]
    fn cached_artifacts_are_read_without_decoding() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let (decoder, counters) = amplitude_decoder();
        let cache = fake_cache(&temp, decoder, |config| {
            config.waveform_sample_rate = 4;
            config.waveform_buckets = 2;
            config.waveform_max_seconds = 10;
        });
        let source = stamp(&temp);
        let times = [MediaTime::from_millis(1_000), MediaTime::from_millis(2_000)];

        // Nothing has been generated yet.
        assert!(
            cache
                .cached_thumbnails(&source, &times)
                .expect("cache read")
                .is_empty()
        );
        assert!(
            cache
                .cached_waveform(&source, 0)
                .expect("cache read")
                .is_none()
        );

        cache
            .request_timeline_thumbnails(source.clone(), times.to_vec())
            .receiver()
            .recv_timeout(Duration::from_secs(5))
            .expect("completion")
            .expect("thumbnails");
        cache
            .request_waveform(source.clone(), 0)
            .receiver()
            .recv_timeout(Duration::from_secs(5))
            .expect("completion")
            .expect("waveform");
        let decodes = (
            counters.thumbnails.load(Ordering::SeqCst),
            counters.waveforms.load(Ordering::SeqCst),
        );

        let thumbnails = cache
            .cached_thumbnails(&source, &times)
            .expect("cache read");
        assert_eq!(thumbnails.len(), 2);
        assert_eq!(thumbnails[0].timestamp, times[0]);
        let waveform = cache
            .cached_waveform(&source, 0)
            .expect("cache read")
            .expect("cached waveform");
        assert_eq!(peak_level(&waveform), 1200);
        assert_eq!(
            (
                counters.thumbnails.load(Ordering::SeqCst),
                counters.waveforms.load(Ordering::SeqCst)
            ),
            decodes,
            "cache reads never spawn a decoder"
        );
    }

    #[test]
    fn waveform_requests_keep_their_own_stream_and_cache_key() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let cache = fake_cache(&temp, Arc::new(StreamAmplitudeDecoder), |config| {
            config.waveform_sample_rate = 4;
            config.waveform_buckets = 2;
            config.waveform_max_seconds = 10;
        });
        let source = stamp(&temp);
        let mut keys = Vec::new();
        let mut levels = Vec::new();
        for track in 0..3 {
            let artifact = cache
                .request_waveform(source.clone(), track)
                .receiver()
                .recv_timeout(Duration::from_secs(3))
                .expect("completion")
                .expect("waveform");
            keys.push(artifact.key.clone());
            levels.push(
                artifact
                    .waveform
                    .peaks
                    .iter()
                    .map(|peak| peak.max.unsigned_abs().max(peak.min.unsigned_abs()))
                    .max()
                    .unwrap_or(0),
            );
        }
        assert_eq!(levels, [1200, 300, 0]);
        assert_eq!(keys.iter().collect::<HashSet<_>>().len(), 3);

        // A stream that does not exist must not silently return another
        // stream's waveform.
        let missing = cache
            .request_waveform(source, 9)
            .receiver()
            .recv_timeout(Duration::from_secs(3))
            .expect("completion");
        assert!(missing.is_err());
    }

    #[test]
    fn a_changed_source_never_reuses_the_previous_waveform() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let decoder = Arc::new(FakeDecoder::new(
            Duration::ZERO,
            b"\xff\xd8\xff".to_vec(),
            samples_to_raw(&[100, -100]),
        ));
        let cache = fake_cache(&temp, decoder, |config| {
            config.waveform_buckets = 1;
        });
        let original = stamp(&temp);
        let first = cache
            .request_waveform(original.clone(), 0)
            .receiver()
            .recv_timeout(Duration::from_secs(3))
            .expect("completion")
            .expect("waveform");

        // Replacing the recording (a new length/mtime) must not hand back the
        // old peaks for the same path and stream.
        fs::write(&original.path, b"a different recording").expect("replacement");
        let replacement = SourceStamp::read(&original.path).expect("source stamp");
        assert_ne!(replacement, original);
        assert!(cache.read_waveform(&first.key).unwrap().is_some());

        let second = cache
            .request_waveform(replacement, 0)
            .receiver()
            .recv_timeout(Duration::from_secs(3))
            .expect("completion")
            .expect("waveform");
        assert_ne!(second.key, first.key);
    }

    /// End-to-end check of `-map 0:a:N`: the fixture has a video stream first,
    /// so FFprobe's global audio indices (1, 2, 3) differ from the
    /// audio-relative indices (0, 1, 2) the editor selects with.
    #[test]
    #[ignore = "set NOISETOGGLE_FFMPEG to the staged ffmpeg executable"]
    fn stem_waveforms_are_decoded_from_the_requested_stream() {
        let Some(ffmpeg) = std::env::var_os("NOISETOGGLE_FFMPEG").map(PathBuf::from) else {
            eprintln!("Skipped stem waveform fixture: NOISETOGGLE_FFMPEG is unset");
            return;
        };
        let temp = tempfile::tempdir().expect("temporary test directory");
        let media = temp.path().join("stems.mp4");
        let status = Command::new(&ffmpeg)
            .args([
                "-v",
                "error",
                "-nostdin",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=64x64:r=10:d=2",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=2",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000:duration=2,volume=0.02",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=mono:d=2",
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:a",
                "-map",
                "3:a",
                "-c:v",
                "mpeg4",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&media)
            .status()
            .expect("run ffmpeg");
        assert!(status.success(), "ffmpeg could not build the fixture");

        let mut config = CacheConfig::new(temp.path().join("cache"));
        config.ffmpeg = ffmpeg;
        config.cleanup_interval = Duration::from_secs(3600);
        config.ttl = Duration::from_secs(3600);
        let cache = Cache::new(config).expect("cache");
        let source = SourceStamp::read(&media).expect("source stamp");
        let level = |track: u32| -> u16 {
            let artifact = cache
                .request_waveform(source.clone(), track)
                .receiver()
                .recv_timeout(Duration::from_secs(30))
                .expect("completion")
                .expect("waveform");
            artifact
                .waveform
                .peaks
                .iter()
                .map(|peak| peak.max.unsigned_abs().max(peak.min.unsigned_abs()))
                .max()
                .unwrap_or(0)
        };
        let loud = level(0);
        let quiet = level(1);
        let silent = level(2);
        assert!(loud > 1_000, "first stream decoded {loud}");
        assert!(
            quiet > 0 && quiet < loud / 10,
            "quiet stream decoded {quiet}"
        );
        assert_eq!(silent, 0, "silent stream decoded {silent}");
    }

    #[test]
    fn cache_directories_are_isolated() {
        let first = tempfile::tempdir().expect("temporary test directory");
        let second = tempfile::tempdir().expect("temporary test directory");
        let decoder = Arc::new(FakeDecoder::new(
            Duration::ZERO,
            b"\xff\xd8\xffisolated".to_vec(),
            Vec::new(),
        ));
        let first_cache = fake_cache(&first, Arc::clone(&decoder) as Arc<dyn Decoder>, |_| {});
        let second_cache = fake_cache(&second, decoder, |_| {});

        let source = stamp(&first);
        let first_artifact = first_cache
            .request_thumbnail(source.clone(), MediaTime::from_millis(5))
            .receiver()
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();
        let second_artifact = second_cache
            .request_thumbnail(source, MediaTime::from_millis(5))
            .receiver()
            .recv_timeout(Duration::from_secs(3))
            .unwrap()
            .unwrap();

        assert!(first_artifact.path.starts_with(first.path()));
        assert!(second_artifact.path.starts_with(second.path()));
        assert_ne!(first_artifact.path, second_artifact.path);

        assert!(first_cache.evict(&first_artifact.key).unwrap());
        assert!(!first_artifact.path.is_file());
        assert!(second_artifact.path.is_file());
    }

    #[test]
    fn cleanup_enforces_entry_bound() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let decoder = Arc::new(FakeDecoder::new(
            Duration::ZERO,
            b"\xff\xd8\xffbounded".to_vec(),
            Vec::new(),
        ));
        let cache = fake_cache(&temp, decoder, |config| {
            config.max_entries = 2;
            config.max_bytes = 1024 * 1024;
        });

        for index in 0..4 {
            cache
                .request_thumbnail(stamp(&temp), MediaTime::from_millis(index * 1000))
                .receiver()
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .unwrap();
        }

        let stats = cache.cleanup().unwrap();
        assert!(stats.removed >= 2);

        let thumb_dir = temp.path().join("cache").join("thumb");
        let count = fs::read_dir(thumb_dir)
            .unwrap()
            .filter(|entry| entry.is_ok())
            .count();
        assert!(count <= 2, "cleanup left {count} entries");
    }

    #[test]
    fn cancellation_is_observed() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let decoder = Arc::new(FakeDecoder::new(
            Duration::from_millis(500),
            b"\xff\xd8\xffcancelled".to_vec(),
            Vec::new(),
        ));
        let cache = fake_cache(&temp, decoder, |config| {
            config.job_timeout = Duration::from_secs(5);
        });

        let request = cache.request_thumbnail(stamp(&temp), MediaTime::from_millis(0));
        thread::sleep(Duration::from_millis(30));
        request.cancel();

        let result = request
            .receiver()
            .recv_timeout(Duration::from_secs(3))
            .expect("completion");
        assert!(matches!(result, Err(CacheError::Cancelled)));
    }

    #[test]
    fn dropped_receiver_cancels_active_work_and_releases_the_worker() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let decoder = Arc::new(SelectiveDelayDecoder {
            slow: Duration::from_secs(5),
            fast_at: u64::MAX,
        });
        let cache = fake_cache(&temp, decoder, |config| {
            config.max_concurrent_jobs = 1;
            config.job_timeout = Duration::from_secs(10);
        });
        let source = stamp(&temp);

        let receiver = cache
            .request_thumbnail(source.clone(), MediaTime::from_millis(0))
            .into_cancellable_receiver();
        thread::sleep(Duration::from_millis(30));
        drop(receiver);

        let artifact = cache
            .request_thumbnail(source, MediaTime::from_millis(u64::MAX))
            .receiver()
            .recv_timeout(Duration::from_secs(1))
            .expect("the abandoned request kept the only worker occupied")
            .expect("probe artifact");
        assert!(artifact.path.is_file());
    }

    #[test]
    fn deadline_is_observed() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let decoder = Arc::new(FakeDecoder::new(
            Duration::from_millis(500),
            b"\xff\xd8\xffdeadline".to_vec(),
            Vec::new(),
        ));
        let cache = fake_cache(&temp, decoder, |config| {
            config.job_timeout = Duration::from_millis(50);
        });

        let request = cache.request_thumbnail(stamp(&temp), MediaTime::from_millis(0));
        let result = request
            .receiver()
            .recv_timeout(Duration::from_secs(3))
            .expect("completion");
        assert!(matches!(result, Err(CacheError::Timeout)));
    }

    #[test]
    fn oversized_artifact_is_rejected() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let decoder = Arc::new(FakeDecoder::new(Duration::ZERO, vec![0u8; 64], Vec::new()));
        let cache = fake_cache(&temp, decoder, |config| {
            config.max_artifact_bytes = 16;
        });

        let request = cache.request_thumbnail(stamp(&temp), MediaTime::from_millis(0));
        let result = request
            .receiver()
            .recv_timeout(Duration::from_secs(3))
            .expect("completion");
        assert!(matches!(result, Err(CacheError::TooLarge)));
    }

    #[test]
    fn invalid_cached_thumbnail_is_discarded_and_regenerated() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let decoder = Arc::new(FakeDecoder::new(
            Duration::ZERO,
            b"\xff\xd8\xffregenerated".to_vec(),
            Vec::new(),
        ));
        let cache = fake_cache(&temp, decoder, |_| {});
        let source = stamp(&temp);
        let time = MediaTime::from_millis(500);

        let first = cache
            .request_thumbnail(source.clone(), time)
            .receiver()
            .recv_timeout(Duration::from_secs(3))
            .expect("completion")
            .expect("initial thumbnail");
        fs::write(&first.path, b"not a jpeg").expect("corrupt cache fixture");

        let regenerated = cache
            .request_thumbnail(source, time)
            .receiver()
            .recv_timeout(Duration::from_secs(3))
            .expect("completion")
            .expect("regenerated thumbnail");
        assert_eq!(regenerated.key, first.key);
        assert_eq!(
            fs::read(&regenerated.path).expect("regenerated cache file"),
            b"\xff\xd8\xffregenerated"
        );
    }

    #[test]
    fn bounded_queue_reports_pressure_and_dropped_requests_release_workers() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let decoder = Arc::new(SelectiveDelayDecoder {
            slow: Duration::from_secs(5),
            fast_at: u64::MAX,
        });
        let cache = fake_cache(&temp, decoder, |config| {
            config.max_concurrent_jobs = 1;
            config.max_queued_jobs = 4;
            config.job_timeout = Duration::from_secs(10);
        });
        let source = stamp(&temp);
        let mut requests = Vec::new();
        let mut queue_full = 0;

        for time in 0..32 {
            let request = cache.request_thumbnail(source.clone(), MediaTime::from_millis(time));
            match request.receiver().try_recv() {
                Ok(result) => {
                    assert!(matches!(result, Err(CacheError::QueueFull)));
                    queue_full += 1;
                }
                Err(mpsc::TryRecvError::Empty) => requests.push(request),
                Err(mpsc::TryRecvError::Disconnected) => panic!("request channel closed early"),
            }
        }

        assert!(queue_full > 0, "the request queue grew without a bound");
        drop(requests);

        let probe = cache.request_thumbnail(source, MediaTime::from_millis(u64::MAX));
        let artifact = probe
            .receiver()
            .recv_timeout(Duration::from_secs(1))
            .expect("cancelled requests kept the only worker occupied")
            .expect("probe artifact");
        assert!(artifact.path.is_file());
    }

    #[test]
    fn source_inside_cache_is_rejected_without_removing_it() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let cache = fake_cache(
            &temp,
            Arc::new(FakeDecoder::new(
                Duration::ZERO,
                b"\xff\xd8\xffjpeg".to_vec(),
                Vec::new(),
            )),
            |_| {},
        );
        let source_path = temp
            .path()
            .join("cache")
            .join("thumb")
            .join("recording.mp4");
        fs::write(&source_path, b"do not delete").expect("source fixture");
        let source = SourceStamp::read(&source_path).expect("source stamp");

        let result = cache
            .request_thumbnail(source, MediaTime::from_millis(0))
            .receiver()
            .recv_timeout(Duration::from_secs(3))
            .expect("completion");

        assert!(matches!(result, Err(CacheError::SourceInsideCache(_))));
        assert_eq!(
            fs::read(&source_path).expect("preserved source"),
            b"do not delete"
        );
    }

    #[test]
    fn source_changes_during_decode_are_not_published() {
        let temp = tempfile::tempdir().expect("temporary test directory");
        let source = stamp(&temp);
        let decoder = Arc::new(MutatingSourceDecoder {
            source: source.path.clone(),
        });
        let cache = fake_cache(&temp, decoder, |_| {});

        let result = cache
            .request_thumbnail(source, MediaTime::from_millis(0))
            .receiver()
            .recv_timeout(Duration::from_secs(3))
            .expect("completion");

        assert!(matches!(result, Err(CacheError::SourceChanged)));
        let thumb_dir = temp.path().join("cache").join("thumb");
        assert_eq!(
            fs::read_dir(thumb_dir)
                .expect("thumbnail directory")
                .count(),
            0
        );
    }
}
