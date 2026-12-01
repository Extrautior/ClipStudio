# Changelog

All notable changes to NoiseToggle Clip Studio are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses [Semantic Versioning](https://semver.org/).

## [1.0.0] - 2026-12-01

First public release.

### Added

- Recording library with SQLite catalog, filesystem watching, thumbnails, metadata, search, filters and favorites.
- Non-destructive timeline editing: trim, split, delete, reorder, append, speed, crop, fit/fill/stretch, scale, offset, rotation, fades and 200-step undo/redo.
- Timed text overlays and timed blur regions.
- Per-track audio controls (gain, pan, mute, enable) and a master level, with external audio import and waveform display.
- Embedded mpv preview with hardware decoding where available and bounded, latest-value scrubbing.
- Export paths for unedited originals, keyframe-aligned stream copy (marked as not frame-accurate) and frame-accurate re-encode, with FFprobe validation and atomic output.
- H.264, HEVC and AV1 output with quality tiers and HDR-to-SDR tone mapping.
- Encoder discovery by real one-frame encode: NVIDIA NVENC, AMD AMF, Intel Quick Sync and software, with cached results and a visible fallback.
- Generic Fireshare upload with Credential Manager token storage, HTTPS-only origins, chunked/resumable uploads, duplicate checks and readiness-based share links.
- Durable upload queue with checkpoints, retry, pause/resume and cancellation.
- Optional open/latest/quick-share hotkeys and new-recording notifications.
- Automatic updates with a signed Ed25519 manifest, SHA-256 verification and downgrade protection.
- Standalone per-user installer; the media runtime (FFmpeg/FFprobe/mpv) is downloaded from official publishers on first use after consent and SHA-256 verification.

### Verification notes

- NVIDIA NVENC and the software encoders are covered by test evidence.
- AMD AMF and Intel Quick Sync are implemented but were not verified on physical AMD or Intel hardware in this release.
- AV1 NVENC requires newer NVIDIA hardware than the test system and was not exercised there.
- Windows binaries are not Authenticode-signed; SmartScreen may warn on first run.
