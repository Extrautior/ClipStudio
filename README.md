# NoiseToggle Clip Studio

NoiseToggle Clip Studio is a lightweight Windows application for finding gameplay recordings, trimming and editing them on a timeline, and exporting or sharing the result. It is the optional video companion to [NoiseToggle](https://github.com/Extrautior/NoiseToggle) and also installs and runs on its own.

It is built in native Rust and uses FFmpeg/FFprobe for encoding and mpv for preview. Those media tools are not bundled: Clip Studio downloads the exact pinned builds from their official publishers on first use, after asking you.

![Clip Studio library](docs/screenshots/library.png)

![Clip Studio editor](docs/screenshots/editor.png)

| About & Updates | Media components on first use |
|---|---|
| ![About and Updates](docs/screenshots/about-updates.png) | ![Media components consent](docs/screenshots/media-components.png) |

Screenshots use generated test patterns, not real recordings.

## What it does

- **Find:** scan your recording folders into a thumbnail-led library with search, filters, favorites, duration and technical metadata.
- **Edit:** trim directly, then split, reorder, append, add text or blur, crop, fit/fill, rotate, change speed, fade, and adjust audio — all non-destructively on a draft. Original recordings are read-only.
- **Mix:** control each audio track independently with gain, pan, mute and enable, plus a master level. Import external audio; see waveforms for every track.
- **Deliver:** export locally at an explicit quality and shape, or send the result to your own Fireshare server and get a share link when the server reports it is ready.

## Features

- Recording library backed by SQLite, with filesystem watching and incremental updates.
- Thumbnail, contact-sheet and waveform caches with bounded background workers.
- Non-destructive timeline: trim, split, delete, reorder, append, speed, crop, fit/fill/stretch, scale, offset, rotation, fades and 200-step undo/redo.
- Multiple timed text overlays with font, size, colour, alignment, outline, shadow and background.
- Timed normalized blur regions.
- Per-track audio: gain, pan, mute, enable, master gain/mute, and external audio import.
- Embedded mpv preview with hardware decoding where available, and a bounded, latest-value scrubbing model.
- Export paths for unedited originals, keyframe-aligned stream copy (clearly marked as not frame-accurate), and frame-accurate re-encode.
- H.264, HEVC and AV1 output with High / Balanced / Smaller File quality tiers and HDR-to-SDR tone mapping.
- FFprobe validation of duration, codecs, dimensions, frame rate and streams before an export is marked complete; outputs are written atomically.
- Durable upload queue with checkpoints, retry, pause/resume and readiness checks.
- Optional global hotkeys for open, latest clip and quick share, plus new-recording notifications.
- Automatic updates with a signed manifest.

## Hardware acceleration

Clip Studio supports four encoding backends: NVIDIA NVENC, AMD AMF, Intel Quick Sync, and a software fallback (libx264, libx265, libsvtav1). Availability is never inferred from an encoder name in `ffmpeg -encoders`. On first use Clip Studio runs a real one-frame encode and validates the output with FFprobe, then caches the result against the GPU/driver fingerprint and the exact FFmpeg build.

**Verification status (1.0.0):**

- **NVIDIA NVENC** and the **software** encoders are exercised by the project's test evidence.
- **AMD AMF** is implemented but has **not** been verified on physical AMD hardware.
- **Intel Quick Sync** is implemented but has **not** been verified on physical Intel hardware.
- AV1 NVENC requires newer NVIDIA hardware than the test system used; it was not exercised there.

If a hardware backend is unavailable, Clip Studio falls back to software when you allow it, and the export UI shows the encoder that is actually in use.

## Fireshare integration

Fireshare support is generic. You supply your own server; Clip Studio does not ship with, or default to, any third-party Fireshare instance.

- Enter an HTTPS server address in **Settings**. Clip Studio validates the origin, disables redirects, and never forwards your token to another origin.
- Your upload token is stored in Windows Credential Manager, never in settings JSON, logs, command arguments or URLs.
- Clip Studio uses the token API (`/api/upload/token`, `/options`, `/exists`) to validate the token, list folders/games/tags, and check for duplicates.
- Uploads use single or chunked requests with durable checkpoints and resume. The share link is shown only after the server reports the item is ready.

If you do not run Fireshare, leave the server blank and use local export only.

## Installation

Download `NoiseToggleClipStudio-1.0.0-x64-Setup.exe` from the [latest release](https://github.com/Extrautior/ClipStudio/releases/latest) and run it. The installer is per-user and does not request elevation. It installs to:

```text
%LOCALAPPDATA%\Programs\NoiseToggle Clip Studio
```

It creates a Start Menu shortcut, registers an uninstall entry and an `App Paths` entry. If you installed Clip Studio through the NoiseToggle combined installer, you already have it and do not need the standalone setup.

### Media tools on first use

Clip Studio does not bundle FFmpeg, FFprobe or mpv. On first use it detects that the media runtime is missing and shows a consent panel describing:

- what will be downloaded (FFmpeg/FFprobe 8.1.2 full build by GyanD, from its official GitHub mirror; mpv from shinchiro's official builds),
- the publisher URLs, sizes and licenses (FFmpeg: GPL-3.0; mpv: GPL-2.0-or-later),
- the SHA-256 values used to verify the archives and the extracted executables.

Nothing is downloaded until you confirm. The files are placed in `media\` beside `NoiseToggleClipStudio.exe`. You can also point Clip Studio at an existing folder that already contains the exact pinned binaries.

### Windows SmartScreen

The Windows binaries are not Authenticode-signed. Windows SmartScreen may show an "Unknown publisher" warning on first run. Verify the download against `SHA256SUMS.txt` from the release if you want to confirm integrity.

## Usage

### Library

Add one or more recording folders in **Settings**. Clip Studio scans them, keeps thumbnails and metadata, and watches for new files. Use search, filters and favorites to find a clip.

### Editor

Select a recording to open it in the timeline. Drag the in/out handles to trim, and use split, delete, reorder and append to build the cut. The properties panel exposes crop, fit/fill, scale, rotation, speed, fades, text and blur for the selected segment. Audio tracks have their own gain, pan, mute and enable controls, and waveforms are drawn as they are cached.

### Export

Choose a preset or set width, height, frame rate, codec and quality. Clip Studio tells you whether the export will copy the original, copy keyframes (not frame-accurate), or re-encode frame-accurately. You can cancel during export, and an output is only published after FFprobe validation succeeds.

### Uploads

If a Fireshare server is configured, **Export & Share** adds the result to a durable upload queue. The Uploads view shows progress, retry, cancellation and the final share link.

### Settings

Settings store folders, export presets and destination, notifications, hotkeys, hardware preferences and the Fireshare server. Data lives in:

```text
%LOCALAPPDATA%\NoiseToggle\ClipStudio
```

## Automatic updates

Clip Studio checks for updates about 15 seconds after opening when the last successful check is more than 6 hours old, then every 12 hours while open. You can also check manually from **About & Updates**.

The update model matches NoiseToggle's:

- HTTPS-only metadata requests with no tokens.
- `update-manifest.json` plus an Ed25519 `update-manifest.json.sig`, verified with a public key embedded in the binary before parsing.
- Manifest app id, repository, version, architecture and expected asset name are all checked; equal or lower versions are refused (downgrade protection).
- The package is downloaded from restricted GitHub hosts, its size and SHA-256 are verified while streaming, and the hash is checked again before launch.
- Installation is deferred while an export or upload is running or there are unsaved changes, so work is never discarded.

## Building from source

Requirements:

- Windows 10/11 x64.
- A recent stable Rust toolchain (edition 2024).
- The Windows SDK.
- FFmpeg, FFprobe and mpv only at runtime; they are not needed to compile.

```powershell
cargo build --release --bin NoiseToggleClipStudio
cargo test -p noisetoggle-clip-studio
```

The executable is written to `target\release\NoiseToggleClipStudio.exe`. Release installers are built by GitHub Actions from a version tag; see [docs/RELEASING.md](docs/RELEASING.md).

## License

MIT. See [LICENSE](LICENSE).

FFmpeg, FFprobe and mpv are downloaded separately under their own licenses; fonts and Rust dependencies are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
