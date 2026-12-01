//! Opt-in loading diagnostics.
//!
//! Set `NOISETOGGLE_LOAD_TRACE` to a file path (or `1` for
//! `%TEMP%\noisetoggle-load-trace.log`) to append timestamped milestones for
//! the editor open path: project set, first preview frame, thumbnails,
//! waveforms, cache hits/misses and every ffmpeg child process. Every
//! milestone is relative to the most recent [`begin`] (an editor-open
//! request), which is what a loading measurement compares against.
//!
//! When the variable is unset the module resolves to a single `None` and the
//! [`load_trace!`] macro returns before formatting, so it costs a branch.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

struct Trace {
    started: Mutex<Instant>,
    file: Mutex<File>,
}

static TRACE: OnceLock<Option<Trace>> = OnceLock::new();

fn trace() -> Option<&'static Trace> {
    TRACE
        .get_or_init(|| {
            let value = std::env::var_os("NOISETOGGLE_LOAD_TRACE")?;
            let path = if value == "1" {
                std::env::temp_dir().join("noisetoggle-load-trace.log")
            } else {
                std::path::PathBuf::from(value)
            };
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()?;
            Some(Trace {
                started: Mutex::new(Instant::now()),
                file: Mutex::new(file),
            })
        })
        .as_ref()
}

/// True once a trace file is configured.
pub fn enabled() -> bool {
    trace().is_some()
}

/// Starts a new milestone clock for a freshly opened project.
pub fn begin() {
    let Some(trace) = trace() else {
        return;
    };
    *trace
        .started
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
    write(trace, "open", "");
}

/// Appends one milestone. `detail` is free-form context.
pub fn mark(event: &str, detail: &str) {
    let Some(trace) = trace() else {
        return;
    };
    write(trace, event, detail);
}

fn write(trace: &Trace, event: &str, detail: &str) {
    let elapsed = trace
        .started
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .elapsed()
        .as_secs_f64()
        * 1_000.0;
    let thread = std::thread::current();
    let thread = thread.name().unwrap_or("unnamed");
    let line = if detail.is_empty() {
        format!("T+{elapsed:>10.3}ms [{thread:>22}] {event}\n")
    } else {
        format!("T+{elapsed:>10.3}ms [{thread:>22}] {event} {detail}\n")
    };
    let _ = trace
        .file
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .write_all(line.as_bytes());
}

/// Appends a milestone without evaluating its arguments while tracing is off.
#[macro_export]
macro_rules! load_trace {
    ($event:expr) => {
        $crate::load_trace::mark($event, "")
    };
    ($event:expr, $($arg:tt)*) => {
        if $crate::load_trace::enabled() {
            $crate::load_trace::mark($event, &format!($($arg)*));
        }
    };
}
