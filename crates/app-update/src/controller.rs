//! Background update controller.
//!
//! One thread, woken by a condvar with a timeout. It sleeps whenever there is
//! nothing to do (zero CPU when idle) and never installs anything: at most it
//! stages a verified package and reports [`UpdateStatus::Ready`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::config::{Preferences, UpdaterConfig};
use crate::error::{ErrorKind, Result, UpdateError};
use crate::state::State;
use crate::status::{CheckOutcome, ReleaseInfo, UpdateStatus};
use crate::timeutil;
use crate::{check_latest, download_verified};

/// Callback invoked after every status change (for repaints / window messages).
pub type ChangeCallback = Arc<dyn Fn() + Send + Sync>;

/// Schedule parameters for [`UpdateController`].
#[derive(Clone, Copy, Debug)]
pub struct Schedule {
    /// Delay after startup before the first check is eligible.
    pub initial_delay: Duration,
    /// A check is due at startup only if the last successful check is older.
    pub min_interval_since_last_check: Duration,
    /// Interval between checks while running.
    pub periodic_interval: Duration,
}

impl Schedule {
    /// NoiseToggle defaults: first check ~60 s after startup when the last
    /// successful check is > 20 h old, then every 24 h.
    pub const fn for_noisetoggle() -> Self {
        Self {
            initial_delay: Duration::from_secs(60),
            min_interval_since_last_check: Duration::from_secs(20 * 3600),
            periodic_interval: Duration::from_secs(24 * 3600),
        }
    }

    /// Clip Studio defaults: first check ~15 s after opening when the last
    /// successful check is > 6 h old, then every 12 h.
    pub const fn for_clip_studio() -> Self {
        Self {
            initial_delay: Duration::from_secs(15),
            min_interval_since_last_check: Duration::from_secs(6 * 3600),
            periodic_interval: Duration::from_secs(12 * 3600),
        }
    }
}

impl Default for Schedule {
    fn default() -> Self {
        Self::for_noisetoggle()
    }
}

struct Inner {
    cfg: UpdaterConfig,
    schedule: Schedule,
    prefs: Mutex<Preferences>,
    status: Mutex<UpdateStatus>,
    state: Mutex<State>,
    available: Mutex<Option<ReleaseInfo>>,
    cancel: AtomicBool,
    shutdown: AtomicBool,
    check_requested: AtomicBool,
    download_requested: AtomicBool,
    wake: Mutex<()>,
    wake_cv: Condvar,
    on_change: Option<ChangeCallback>,
}

impl Inner {
    fn publish(&self, status: UpdateStatus) {
        *lock(&self.status) = status;
        if let Some(callback) = &self.on_change {
            callback();
        }
    }

    fn notify(&self) {
        let _guard = lock(&self.wake);
        self.wake_cv.notify_all();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn instant_after(now: Instant, seconds: u64) -> Instant {
    now + Duration::from_secs(seconds)
}

fn next_due(inner: &Inner, start: Instant, now: Instant) -> Instant {
    let prefs = *lock(&inner.prefs);
    if !prefs.auto_check {
        return now + inner.schedule.periodic_interval;
    }

    let state = lock(&inner.state).clone();
    let now_epoch = timeutil::now_epoch();

    if let Some(retry_at) = state.retry_at_epoch()
        && retry_at > now_epoch
    {
        return instant_after(now, (retry_at - now_epoch) as u64);
    }

    let startup_due = start + inner.schedule.initial_delay;
    let Some(last_check) = state.last_check_epoch() else {
        return startup_due.max(now);
    };

    let min_interval = inner.schedule.min_interval_since_last_check.as_secs() as i64;
    // A completed check must never immediately re-arm the startup rule, even
    // when the caller configures a zero minimum interval.
    if now_epoch - last_check >= min_interval.max(1) {
        return startup_due.max(now);
    }

    let periodic = inner.schedule.periodic_interval.as_secs() as i64;
    let seconds_until = (last_check + periodic - now_epoch).max(0) as u64;
    instant_after(now, seconds_until)
}

fn run(inner: Arc<Inner>) {
    let start = Instant::now();
    let mut wake = lock(&inner.wake);

    loop {
        if inner.shutdown.load(Ordering::Acquire) {
            return;
        }
        if inner.check_requested.swap(false, Ordering::AcqRel) {
            drop(wake);
            do_check(&inner, true);
            wake = lock(&inner.wake);
            continue;
        }
        if inner.download_requested.swap(false, Ordering::AcqRel) {
            drop(wake);
            do_download_pending(&inner);
            wake = lock(&inner.wake);
            continue;
        }

        let now = Instant::now();
        let due = next_due(&inner, start, now);
        if now >= due {
            drop(wake);
            do_check(&inner, false);
            wake = lock(&inner.wake);
            continue;
        }

        let (guard, _) = inner
            .wake_cv
            .wait_timeout(wake, due - now)
            .unwrap_or_else(|poison| poison.into_inner());
        wake = guard;
    }
}

fn do_check(inner: &Arc<Inner>, manual: bool) {
    let prefs = *lock(&inner.prefs);
    if !manual && !prefs.auto_check {
        inner.publish(UpdateStatus::Disabled);
        return;
    }

    inner.publish(UpdateStatus::Checking);

    let mut state = lock(&inner.state).clone();
    let outcome = check_latest(&inner.cfg, &mut state, manual);
    *lock(&inner.state) = state.clone();

    match outcome {
        Ok(CheckOutcome::UpToDate { checked_at }) => {
            *lock(&inner.available) = None;
            inner.publish(UpdateStatus::UpToDate { checked_at });
        }
        Ok(CheckOutcome::NotModified { checked_at }) => {
            let cached = lock(&inner.available).clone();
            let cached = cached.or_else(|| lock(&inner.state).cached_latest.clone());
            match cached {
                Some(info) if info.version > inner.cfg.current_version => {
                    *lock(&inner.available) = Some(info.clone());
                    inner.publish(UpdateStatus::Available(info));
                }
                _ => inner.publish(UpdateStatus::UpToDate { checked_at }),
            }
        }
        Ok(CheckOutcome::Available(info)) => {
            *lock(&inner.available) = Some(info.clone());
            inner.publish(UpdateStatus::Available(info.clone()));
            if prefs.auto_download {
                do_download(inner, &info);
            }
        }
        Ok(CheckOutcome::Deferred { until }) => inner.publish(UpdateStatus::Error {
            message: "Update check deferred by rate limit".to_owned(),
            retry_at: Some(until),
        }),
        Err(error) => inner.publish(UpdateStatus::Error {
            message: error.to_string(),
            retry_at: state.retry_at_utc.clone(),
        }),
    }
}

fn do_download_pending(inner: &Arc<Inner>) {
    let already_ready = matches!(&*lock(&inner.status), UpdateStatus::Ready(..));
    if already_ready {
        return;
    }
    let info = lock(&inner.available).clone();
    match info {
        Some(info) => do_download(inner, &info),
        None => inner.publish(UpdateStatus::Error {
            message: "no update available to download".to_owned(),
            retry_at: None,
        }),
    }
}

fn do_download(inner: &Arc<Inner>, info: &ReleaseInfo) {
    if inner.shutdown.load(Ordering::Acquire) {
        return;
    }
    inner.cancel.store(false, Ordering::SeqCst);
    inner.publish(UpdateStatus::Downloading {
        received: 0,
        total: info.size,
    });

    let result = download_verified(
        &inner.cfg,
        info,
        |received, total| {
            inner.publish(UpdateStatus::Downloading { received, total });
        },
        &inner.cancel,
    );

    match result {
        Ok(path) => inner.publish(UpdateStatus::Ready(info.clone(), path)),
        Err(error) if error.kind() == ErrorKind::Cancelled => {
            if !inner.shutdown.load(Ordering::Acquire) {
                inner.publish(UpdateStatus::Available(info.clone()));
            }
        }
        Err(error) => inner.publish(UpdateStatus::Error {
            message: error.to_string(),
            retry_at: None,
        }),
    }
}

/// Background updater. Dropping the controller stops and joins its thread.
pub struct UpdateController {
    inner: Arc<Inner>,
    thread: Option<JoinHandle<()>>,
}

impl UpdateController {
    /// Start the controller. `on_change` runs after every status change and
    /// should be cheap and non-blocking (post a message, request a repaint).
    pub fn start(
        cfg: UpdaterConfig,
        preferences: Preferences,
        schedule: Schedule,
        on_change: Option<ChangeCallback>,
    ) -> Result<Self> {
        let state = State::load(&cfg.state_dir);
        let _ = crate::download::clean_partials(&cfg.downloads_dir());
        let available = state
            .cached_latest
            .clone()
            .filter(|info| info.version > cfg.current_version);
        let status = if !preferences.auto_check {
            UpdateStatus::Disabled
        } else if let Some(info) = &available {
            UpdateStatus::Available(info.clone())
        } else {
            UpdateStatus::Idle
        };

        let inner = Arc::new(Inner {
            cfg,
            schedule,
            prefs: Mutex::new(preferences),
            status: Mutex::new(status),
            state: Mutex::new(state),
            available: Mutex::new(available),
            cancel: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            check_requested: AtomicBool::new(false),
            download_requested: AtomicBool::new(false),
            wake: Mutex::new(()),
            wake_cv: Condvar::new(),
            on_change,
        });

        let worker = {
            let inner = Arc::clone(&inner);
            thread::Builder::new()
                .name("app-update".to_owned())
                .spawn(move || run(inner))
                .map_err(|error| {
                    UpdateError::new(
                        ErrorKind::Io,
                        format!("failed to start updater thread: {error}"),
                    )
                })?
        };

        Ok(Self {
            inner,
            thread: Some(worker),
        })
    }

    /// Current status snapshot.
    pub fn status(&self) -> UpdateStatus {
        lock(&self.inner.status).clone()
    }

    /// Request an immediate manual check. Manual checks bypass the schedule
    /// but not a rate-limit backoff.
    pub fn check_now(&self) {
        self.inner.check_requested.store(true, Ordering::Release);
        self.inner.notify();
    }

    /// Request a download of the currently available release.
    pub fn download_now(&self) {
        if matches!(self.status(), UpdateStatus::Downloading { .. }) {
            return;
        }
        self.inner.download_requested.store(true, Ordering::Release);
        self.inner.notify();
    }

    /// Replace preferences. Disabling `auto_check` stops all background
    /// network traffic; enabling it resumes the schedule.
    pub fn set_preferences(&self, preferences: Preferences) {
        {
            let mut guard = lock(&self.inner.prefs);
            *guard = preferences;
        }
        let current = self.status();
        if !preferences.auto_check {
            self.inner.publish(UpdateStatus::Disabled);
        } else if matches!(current, UpdateStatus::Disabled) {
            self.inner.publish(UpdateStatus::Idle);
        }
        self.inner.notify();
    }

    /// Stop the worker thread and wait for it.
    pub fn shutdown(&mut self) {
        if let Some(worker) = self.thread.take() {
            self.inner.shutdown.store(true, Ordering::SeqCst);
            self.inner.cancel.store(true, Ordering::SeqCst);
            self.inner.notify();
            let _ = worker.join();
        }
    }
}

impl Drop for UpdateController {
    fn drop(&mut self) {
        self.shutdown();
    }
}
