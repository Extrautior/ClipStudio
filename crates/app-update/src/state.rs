use std::fs;
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::status::ReleaseInfo;
use crate::timeutil;

/// Persistent updater state, stored as `update-state.json`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// RFC 3339 timestamp of the last successful check.
    pub last_check_utc: Option<String>,
    /// ETag of the last successfully validated release JSON.
    pub etag: Option<String>,
    /// Summary of the last validated available release.
    pub cached_latest: Option<ReleaseInfo>,
    /// Consecutive failed checks, drives exponential backoff.
    pub consecutive_failures: u32,
    /// RFC 3339 timestamp before which no check should run.
    pub retry_at_utc: Option<String>,
    /// True when `retry_at_utc` came from a rate-limit response and therefore
    /// also binds manual checks.
    pub retry_is_ratelimit: bool,
}

impl State {
    /// Load state, falling back to defaults if missing or corrupt.
    pub fn load(state_dir: &Path) -> Self {
        let path = state_dir.join("update-state.json");
        fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Persist atomically (temp file + rename).
    pub fn save(&self, state_dir: &Path) -> Result<()> {
        fs::create_dir_all(state_dir)?;
        let bytes = serde_json::to_vec_pretty(self)?;
        let tmp = state_dir.join(format!("update-state.json.tmp-{}", std::process::id()));
        {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        fs::rename(&tmp, state_dir.join("update-state.json"))?;
        Ok(())
    }

    /// Epoch seconds of `last_check_utc`, if parseable.
    pub fn last_check_epoch(&self) -> Option<i64> {
        self.last_check_utc
            .as_deref()
            .and_then(timeutil::parse_rfc3339)
    }

    /// Epoch seconds of `retry_at_utc`, if parseable.
    pub fn retry_at_epoch(&self) -> Option<i64> {
        self.retry_at_utc
            .as_deref()
            .and_then(timeutil::parse_rfc3339)
    }

    /// Record a successful check and clear failures/backoff.
    pub(crate) fn mark_success(&mut self, now: i64) {
        self.last_check_utc = Some(timeutil::format_rfc3339(now));
        self.retry_at_utc = None;
        self.retry_is_ratelimit = false;
        self.consecutive_failures = 0;
    }

    /// Record a failure and compute persistent exponential backoff
    /// (1h, 2h, 4h ... capped at 24h).
    pub(crate) fn mark_failure(&mut self, now: i64) -> i64 {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let exponent = self.consecutive_failures.saturating_sub(1).min(5);
        let hours = 1_i64.checked_shl(exponent).unwrap_or(24).min(24);
        let until = now + hours * 3600;
        self.retry_at_utc = Some(timeutil::format_rfc3339(until));
        self.retry_is_ratelimit = false;
        until
    }

    /// Record a rate-limit response that supplies the exact retry time.
    pub(crate) fn mark_rate_limited(&mut self, until: i64) {
        self.retry_at_utc = Some(timeutil::format_rfc3339(until));
        self.retry_is_ratelimit = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        let mut state = State::default();
        let now = 1_000_000;
        let mut expected_hours = 1;
        for _ in 0..8 {
            let until = state.mark_failure(now);
            assert_eq!(until, now + expected_hours * 3600);
            expected_hours = (expected_hours * 2).min(24);
        }
        assert_eq!(state.consecutive_failures, 8);
        assert_eq!(state.retry_at_epoch(), Some(now + 24 * 3600));
    }

    #[test]
    fn success_clears_backoff() {
        let mut state = State::default();
        state.mark_failure(100);
        state.mark_success(200);
        assert_eq!(state.consecutive_failures, 0);
        assert_eq!(state.retry_at_epoch(), None);
        assert_eq!(state.last_check_epoch(), Some(200));
    }
}
