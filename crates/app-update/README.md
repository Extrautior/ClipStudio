# app-update

A small, Windows-first signed-update client for desktop apps that publish through
GitHub Releases. It performs a single job: find the latest release, prove that its
metadata was signed by the publisher, download the exact named package, verify it,
and hand a staged installer to the host application.

It does **not** install anything by itself. The host decides when it is safe,
then calls `launch_installer`.

- Edition 2024, `publish = false`.
- Dependencies: `reqwest` (blocking, rustls), `sha2`, `serde`, `serde_json`,
  `semver`, `ed25519-dalek` (verification only), `base64`, and the `windows`
  crate for one Win32 process-liveness probe.
- All network and filesystem error paths return `UpdateError` with an
  `ErrorKind`; nothing panics on bad server input.

## Quick start

```rust
use std::sync::Arc;
use app_update::{
    launch_installer, Preferences, Schedule, UpdateController, UpdateStatus, UpdaterConfig,
};

fn update_asset(version: &semver::Version) -> String {
    format!("NoiseToggle-{version}-x64-Update.exe")
}

let cfg = UpdaterConfig {
    app_id: "noisetoggle",
    app_name: "NoiseToggle",
    owner: "Extrautior",
    repo: "NoiseToggle",
    current_version: semver::Version::parse(env!("CARGO_PKG_VERSION")).unwrap(),
    public_key_b64: UPDATE_PUBLIC_KEY, // embedded constant from src/update_key.rs
    update_asset,
    state_dir: state_dir.clone(),
};

// The controller owns its config, so keep a clone for the install handoff.
let controller_cfg = cfg.clone();
let mut controller = UpdateController::start(
    cfg,
    Preferences::default(),
    Schedule::for_noisetoggle(), // or Schedule::for_clip_studio()
    Some(Arc::new(|| { /* post a window message / request a repaint */ })),
)?;

// On the UI thread, poll controller.status() (or react to on_change).
match controller.status() {
    UpdateStatus::Ready(info, path) if safe_to_install => {
        launch_installer(
            &controller_cfg,
            &path,
            &info,
            &["--relaunch"],
            std::process::id(),
        )?;
        // Return from the event loop so the installer can replace this process.
    }
    _ => {}
}
```

`UpdateController::start` returns `Result`. Dropping the controller (or calling
`shutdown`) stops and joins its single worker thread.

## Public API

### `UpdaterConfig`

```rust
pub struct UpdaterConfig {
    pub app_id: &'static str,
    pub app_name: &'static str,
    pub owner: &'static str,
    pub repo: &'static str,
    pub current_version: semver::Version,
    pub public_key_b64: &'static str,
    pub update_asset: fn(&semver::Version) -> String,
    pub state_dir: PathBuf,
}
```

Helpers: `api_url()`, `download_url(tag, name)`, `user_agent()`,
`expected_repository()`, `downloads_dir()`, `state_file()`, `install_lock_file()`.

### Preferences and status

```rust
pub struct Preferences {
    pub auto_check: bool,     // default true; false stops all background traffic
    pub auto_download: bool,  // default true
    pub install_mode: InstallMode, // Automatic (default) | Ask
}

pub enum UpdateStatus {
    Idle,
    Checking,
    UpToDate { checked_at: String },
    Available(ReleaseInfo),
    Downloading { received: u64, total: u64 },
    Ready(ReleaseInfo, PathBuf),
    Installing,
    Error { message: String, retry_at: Option<String> },
    Disabled,
}

pub struct ReleaseInfo {
    pub version: semver::Version,
    pub tag: String,
    pub notes: String,       // plain text, <= 8 KiB
    pub html_url: String,
    pub published: String,
    pub asset_name: String,
    pub size: u64,
    pub sha256: String,      // 64 lowercase hex
}
```

### Low-level functions

```rust
pub fn check_latest(cfg: &UpdaterConfig, state: &mut State, force: bool)
    -> Result<CheckOutcome>;
// CheckOutcome::{ UpToDate{checked_at}, Available(ReleaseInfo),
//                 NotModified{checked_at}, Deferred{until} }

pub fn download_verified<F: FnMut(u64, u64)>(
    cfg: &UpdaterConfig,
    info: &ReleaseInfo,
    progress: F,
    cancel: &AtomicBool,
) -> Result<PathBuf>;

pub fn verify_package(path: &Path, info: &ReleaseInfo) -> Result<()>;

pub fn launch_installer(
    cfg: &UpdaterConfig,
    package: &Path,
    info: &ReleaseInfo,
    extra_args: &[&str],
    wait_pid: u32,
) -> Result<()>;
```

`check_latest` with `force = false` respects the persisted failure backoff and
returns `Deferred` without touching the network. `force = true` (a manual
"Check for updates") bypasses the failure backoff but **not** a rate-limit
backoff from HTTP 403/429.

`download_verified` streams to `downloads/<name>.partial` (exclusive create),
enforces the manifest size, hashes while writing, flushes and `sync_all`s, and
renames to the final name only when size and SHA-256 match. Any mismatch or
cancellation deletes the partial file.

`launch_installer` re-verifies the package's size and hash immediately before
spawning, takes `install.lock` (PID) in `state_dir`, refuses to start if another
live process holds it, then spawns:

```text
<package> --update --silent --wait-pid <wait_pid> [extra_args...]
```

The lock file is intentionally left behind; it identifies the waiting process
and becomes stale when that process exits.

### Controller

```rust
pub struct Schedule {
    pub initial_delay: Duration,
    pub min_interval_since_last_check: Duration,
    pub periodic_interval: Duration,
}
// Schedule::for_noisetoggle(): 60 s / 20 h / 24 h
// Schedule::for_clip_studio(): 15 s / 6 h / 12 h

impl UpdateController {
    pub fn start(
        cfg: UpdaterConfig,
        preferences: Preferences,
        schedule: Schedule,
        on_change: Option<ChangeCallback>,
    ) -> Result<Self>;
    pub fn status(&self) -> UpdateStatus;
    pub fn check_now(&self);
    pub fn download_now(&self);
    pub fn set_preferences(&self, preferences: Preferences);
    pub fn shutdown(&mut self);
}
```

`ChangeCallback = Arc<dyn Fn() + Send + Sync>`. It runs after every status
change; keep it cheap (post a message, invalidate a window).

The worker sleeps on a condvar with a timeout, so idle cost is zero. Startup
behaviour: if the last successful check is older than
`min_interval_since_last_check`, a check runs after `initial_delay`; otherwise
the next check is `periodic_interval` after the last successful one. Manual
requests wake the thread immediately. Manual checks work even when
`auto_check` is false; the background schedule does not.

## Persisted state

`state_dir/update-state.json` is written atomically (temp file + rename):

| Field | Meaning |
|---|---|
| `last_check_utc` | last successful check (200 or 304) |
| `etag` | ETag of the last validated release JSON |
| `cached_latest` | last validated `ReleaseInfo`, shown after restart |
| `consecutive_failures` | drives 1h, 2h, 4h ... 24h backoff |
| `retry_at_utc` | earliest next check |
| `retry_is_ratelimit` | true when the retry came from HTTP 403/429 |

Other files: `downloads/<name>.partial` while downloading,
`downloads/<name>` once verified (stale partials are cleaned at startup), and
`install.lock`.

## Security behaviour

Implemented and tested:

- HTTPS-only. API URL is `https://api.github.com/repos/{owner}/{repo}/releases/latest`;
  any non-HTTPS endpoint is refused at runtime.
- `Accept: application/vnd.github+json`, `User-Agent: <AppName>-Updater/<version>`,
  `If-None-Match` with the cached ETag. No `Authorization` header, ever.
- Timeouts: connect 10 s; metadata operations 20 s per read/write; package
  downloads 30 s per read (read-idle). At most 2 retries with exponential
  backoff; persistent failure backoff 1h, 2h, 4h ... capped at 24h.
- HTTP 403/429 honour `Retry-After` and `x-ratelimit-reset`; such a backoff also
  binds manual checks.
- Size caps: release JSON 1 MiB, manifest and signature 64 KiB (enforced while
  reading), package 256 MiB.
- Rejects `draft` and `prerelease` releases, and semver with prerelease or
  build metadata.
- Requires `version > current_version`; equal/lower is reported as up to date.
- Requires exactly one `update-manifest.json` and one `update-manifest.json.sig`
  in the release's asset list.
- Verifies the Ed25519 signature over the **raw manifest bytes before parsing**
  them, using the key embedded in the app.
- Validates manifest `schema == 1`, `app`, `repository`, `version`, `tag`,
  exactly one `update-installer`, its name equals `update_asset(version)`,
  `arch == "x64"`, size limit, and a 64-character lowercase hex SHA-256.
- Download URL is constructed from configuration, never taken from JSON:
  `https://github.com/{owner}/{repo}/releases/download/{tag}/{name}`.
- Redirect policy: at most 10 hops, HTTPS only, host restricted to
  `github.com`, `objects.githubusercontent.com`,
  `release-assets.githubusercontent.com`,
  `github-releases.githubusercontent.com`.
- Release notes are the release body, treated as plain text, truncated on a
  UTF-8 boundary to at most 8 KiB. `html_url` must start with
  `https://github.com/{owner}/{repo}/releases/`.
- Streaming SHA-256 plus exact size; `create_new`, `flush`, `sync_all`, rename
  only on match, delete on mismatch/cancel.

## Threat model (honest version)

What this protects against:

- **Corrupted or swapped download**: SHA-256 compared against the signed
  manifest rejects a package that differs by even one byte.
- **Tampered release metadata**: the manifest is authenticated with Ed25519.
  An attacker who controls the GitHub account, a release, or the download
  path cannot change the version, asset name, size or hash without the private
  key.
- **Protocol confusion / downgrade**: the client ignores asset URLs in JSON,
  compares versions with `semver`, and refuses drafts, prereleases and
  downgrades.
- **Hostile redirects**: the custom policy cannot be steered to an arbitrary
  host, and never downgrades to plain HTTP.
- **UI thread stalls**: all network work happens outside the host's UI thread;
  the controller is one sleeping thread.

What it does **not** protect against:

- **Compromise of the signing key.** Anyone holding the Ed25519 private key can
  publish a valid manifest for malicious bytes. Key custody (GitHub Actions
  secret + offline backup) is the real trust anchor.
- **A compromised publisher account before signing** (e.g. a malicious release
  workflow). Signing only authenticates what the workflow produced.
- **Binary authenticity at rest.** The downloaded package is *not*
  Authenticode-signed and Windows will not show a verified publisher for it.
  SHA-256 + the signed manifest give integrity and publisher attribution for
  the update channel, not OS-level code-signing identity. Treat the installer
  as trusted only because of the key that signed its manifest.
- **A compromised local machine or state directory.** An attacker who can
  modify `update-state.json`, the downloads directory or the executable can
  bypass the updater; this is not a defense against a local administrator.
- **TLS or DNS compromise of GitHub itself**, beyond normal WebPKI trust.
- **TOCTOU at the final handoff.** The hash is re-checked immediately before
  spawn, which narrows but does not eliminate the window; the installer is a
  local executable and must itself be trustworthy.
- **Rollback/roll-forward policy in the installer.** This crate stages and
  launches; the installer owns staging, rollback and registry work.

## Feature flag: `test-endpoints`

`test-endpoints` is **off by default and must never be enabled in a release
build**. It exists only so tests can point the updater at an in-process
`http://127.0.0.1:<port>` server and allows loopback HTTP through the redirect
policy (public hosts still require HTTPS). The override is process-global and
guarded by a mutex; the guard returned by `set_test_endpoints` restores the
defaults on drop.

Run the full suite, including the end-to-end tests:

```text
cargo test --features test-endpoints
```

`cargo test` without the feature runs the remaining unit tests (time, hashing,
state, redirect policy, installer lock).

## Known limitations

- `reqwest`'s blocking client applies its `timeout` per read/write operation,
  not as a hard total-request deadline. Metadata requests are additionally
  bounded by the 1 MiB / 64 KiB read caps.
- Download progress is reported per 64 KiB chunk; hosts should coalesce
  repaints.
- A failed automatic download is reported as `Error`; the next automatic check
  follows the normal schedule rather than an immediate retry.
- Windows process liveness uses `OpenProcess`; on non-Windows targets a stale
  lock (rather than a foreign live process) is assumed.
