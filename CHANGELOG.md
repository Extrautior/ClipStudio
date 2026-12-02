# Changelog

All notable changes to NoiseToggle Clip Studio are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses [Semantic Versioning](https://semver.org/).

## [1.0.3] - 2026-12-02

### Added

- Saved projects can be removed directly from **Projects**: each row has a remove button and a right-click menu with **Continue editing** and **Remove saved edit**. This also covers projects whose recording is no longer in the library (for example after its folder was removed), which previously could not be removed at all. Removing a project deletes only the saved edit; the recording, its microphone file and exported videos are kept.

## [1.0.2] - 2026-12-02

### Fixed

- A recording's right-click menu could act on a different recording. Right-clicking selected the recording and opened the details panel, which reflowed the grid under the open menu, so the menu then belonged to whichever card moved beneath it. Right-clicking no longer reflows the library, and each card's menu is tied to its own recording.
- Reveal in Explorer now uses the Windows Shell to open the folder with the recording selected, including when an Explorer window for that folder is already open. The 1.0.1 change did not select the file reliably.

## [1.0.1] - 2026-12-02

### Added

- AMD Adrenalin "Separate Microphone Track" support: the microphone `.m4a` written beside a recording is detected automatically (library scan, file picker, drag-and-drop, and files that appear later), never listed as its own recording, and added as a **Microphone** track with its own volume, mute, solo, pan, waveform, removal and restore. It stays aligned through trim, split, move, join and speed changes, each recording keeps its own microphone, and the start offset is measured from the files' timing metadata rather than stretched. Ambiguous matches are never guessed; a manual **Associate / Replace / Remove microphone file** action is in the audio inspector.
- The microphone is mixed into preview, regular, Quick Trim and original-quality exports without doubling a microphone that is already embedded.
- **Upload original** for a recording with a separate microphone asks whether to upload the untouched video only or a combined copy (video stream-copied, microphone mixed in).
- **Projects** in the library sidebar lists recordings with real saved edits (thumbnail, last edited, edited duration, source status, Continue editing). Recordings with saved edits show an **Edited** chip, and the context menu offers Continue editing, Start new edit and Remove saved edit.
- **Share to Fireshare only** delivery: renders a temporary copy, uploads it and removes only that copy after the server confirms the upload. Failed uploads keep the copy so Retry does not render again.
- Uploads page shows each job's real stage, render progress, bytes actually sent, speed and estimated time, whether the export was kept or removed, and offers cancel, retry, copy/open link, reveal retained export, clear completed history and clean up retained exports.
- **Remove from library** and **Delete from disk** are now separate choices, and removed recordings can be restored with **Show removed recordings…**.
- Rename keeps the file name unchanged by default; **Also rename the file on disk** renames the video (and a matching microphone file) safely and updates saved projects.

### Changed

- Sharing (Save and share, Share only, Upload original) switches to the Uploads tab once the job is accepted; edits and the editor state are kept.
- Interrupted renders and uploads are reported after a restart with Retry available when the export still exists. Repeated clicks no longer create duplicate upload jobs.

### Fixed

- Removing a monitored folder left its recordings in the library as broken "missing" entries. Recordings that belonged only to that folder are now hidden, recordings that are also under another folder or were imported separately stay, files are never touched, and re-adding the folder restores them with favorites and details. Libraries already affected are repaired on first start.
- Rename and Delete reported "recording file is missing" for files that existed, because they trusted a stale stored status. All library actions now resolve the file on disk through one shared resolver.
- Reveal in Explorer now selects the recording instead of only opening its folder.
- Open details now opens the details panel even when it is hidden.
- AMD AMF encoders were always reported unavailable because the capability probe used a frame size AMF rejects. The probe now uses a supported size, so AMF H.264, HEVC and AV1 are detected on AMD GPUs.
- The encoder capability cache was not refreshed after a GPU change when a probe step failed, and a failure in one encoder aborted the whole probe. Each encoder is now probed independently and the cache is rebuilt after a GPU, driver or FFmpeg change.
- 10-bit HDR exports with AMD AMF now use constant-QP rate control and correct HEVC Main 10 signalling; when the hardware encoder cannot be configured for an export (for example AMF H.264 with HDR, or AMD AV1 with a width that is not a multiple of 8), the software fallback runs instead of the export failing.
- Removing the saved edit of the recording that is currently open no longer re-creates it when Clip Studio closes.
- Recordings with a single keyframe at the start (for example clips trimmed by Medal) showed "Preview unavailable"; thumbnails now fall back to a normal decode when the fast keyframe-only path finds no frame.
- Adding a folder that is already monitored no longer lists it twice in the sidebar.

### Verification notes

- AMD AMF H.264, HEVC and AV1 encoding and D3D11VA decoding were verified on a physical AMD Radeon RX 9070.
- No real Adrenalin separate-microphone recording was available; microphone matching and synchronization were verified with generated recordings that follow the observed Adrenalin behaviour.
- Intel Quick Sync is still not verified on physical Intel hardware.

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
