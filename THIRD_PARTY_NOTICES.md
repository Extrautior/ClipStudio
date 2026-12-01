# Third-party notices — NoiseToggle Clip Studio

NoiseToggle Clip Studio is licensed under the MIT License (see `LICENSE`). It includes or depends on the third-party components listed below.

## Media tools (not bundled)

Clip Studio does **not** include FFmpeg, FFprobe or mpv in this repository or in its installer. On first use, after you confirm, the application downloads the exact pinned builds from their official publishers over HTTPS, verifies the archive SHA-256, extracts only the required executables and license files, and verifies each executable's SHA-256 before use. You may instead provide an existing folder containing the exact pinned binaries.

### FFmpeg and FFprobe

- Package: GyanD FFmpeg 8.1.2 full build (`8.1.2-full_build-www.gyan.dev`)
- License: GNU General Public License version 3 (`GPL-3.0-only`)
- Publisher: https://www.gyan.dev/ffmpeg/builds/
- Source: https://github.com/FFmpeg/FFmpeg
- Archive SHA-256: `0fff188997a499b5382e0f66e845d4556c48c54f0113ebed4853d556dbdd7059`
- Runtime SHA-256: `ffmpeg.exe` `ad8f211bc894755e0061c55ab280ae00e8d3d4f15a8cc4372b24cfa247b5942e`; `ffprobe.exe` `9df3b0b5275e830961df6d94e1f7a71121a7abd5ff708e9fec8a0b6084a55015`
- The build is configured with `--enable-gpl --enable-version3` and includes external libraries such as x264, x265, aom and dav1d. Their notices are included in the downloaded license files.

### mpv

- Package: shinchiro Windows build dated 2026-11-11 (`v0.42.0-38-gbcde6b93c`)
- License: GNU General Public License version 2 or later (`GPL-2.0-or-later`) by default
- Publisher: https://github.com/shinchiro/mpv-winbuild-cmake/releases/tag/20261111
- Source: https://github.com/mpv-player/mpv
- Archive SHA-256: `f259b5fd4b5c395617c948a4fadcdf55bba1c5282fb7c13e88626b3f71072baf`
- Runtime SHA-256: `mpv.exe` `3ea89fe7a4284b25dff3c72e1bde83e27324c90cfc4a074fe679293d19ee7c85`
- mpv embeds FFmpeg and other libraries; their individual licenses apply.

Because these binaries are downloaded by you from their publishers and are separate processes invoked by Clip Studio, they are not distributed with this project. Clip Studio's own code remains MIT. The license texts supplied with the downloads are retained in the `media\licenses\` directory.

## Bundled fonts

These fonts are embedded in the Clip Studio executable.

- **Phosphor** (`assets/fonts/Phosphor.ttf`): Copyright (c) 2023 Romet Tagobert, MIT.
- **Ubuntu Light** (egui default fonts): Ubuntu Font Licence 1.0.
- **Noto Emoji** (egui default fonts): SIL Open Font License 1.1.
- **emoji-icon-font** (egui default fonts): Copyright (c) 2014 John Slegers, MIT.
- **Hack** (egui default fonts): Copyright 2018 Source Foundry Authors, MIT (with Bitstream Vera and DejaVu components).

The complete font license texts are in this repository's `licenses/` directory and are installed into `licenses\` next to the application.

## Rust crates

Generated with `cargo tree -e normal,build --target x86_64-pc-windows-msvc` for the shipped application and installer binaries. Each entry is `name version`, grouped by its declared SPDX license expression. Where a crate offers a choice (`OR`), the project relies on one of the permissive alternatives.

### Unicode-3.0 (18)

`icu_collections v2.4.0`, `icu_locale_core v2.4.0`, `icu_normalizer v2.4.0`, `icu_normalizer_data v2.4.0`, `icu_properties v2.4.0`, `icu_properties_data v2.4.0`, `icu_provider v2.4.0`, `litemap v0.8.3`, `potential_utf v0.1.6`, `tinystr v0.8.5`, `writeable v0.6.4`, `yoke v0.8.4`, `yoke-derive v0.8.4`, `zerofrom v0.1.8`, `zerofrom-derive v0.1.8`, `zerotrie v0.2.5`, `zerovec v0.11.9`, `zerovec-derive v0.11.7`

### (MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0 (1)

`epaint_default_fonts v0.33.3`

### 0BSD OR MIT OR Apache-2.0 (1)

`adler2 v2.0.1`

### MIT OR Apache-2.0 (107)

`accesskit v0.21.1`, `accesskit_consumer v0.31.0`, `accesskit_windows v0.29.2`, `ahash v0.8.15`, `anyhow v1.0.105`, `arboard v3.7.0`, `base64 v0.22.1`, `base64 v0.23.1`, `bitflags v2.13.2`, `block-buffer v0.10.4`, `cc v1.12.0`, `cfg-if v1.0.5`, `chrono v0.4.45`, `cpufeatures v0.2.17`, `crc32fast v1.5.6`, `crypto-common v0.1.7`, `digest v0.10.7`, `displaydoc v0.2.7`, `document-features v0.2.12`, `ecolor v0.33.3`, `eframe v0.33.3`, `egui v0.33.3`, `egui-winit v0.33.3`, `egui_glow v0.33.3`, `emath v0.33.3`, `epaint v0.33.3`, `fdeflate v0.3.7`, `find-msvc-tools v0.1.16`, `flate2 v1.1.11`, `form_urlencoded v1.2.3`, `futures-channel v0.3.34`, `futures-core v0.3.34`, `futures-io v0.3.34`, `futures-sink v0.3.34`, `futures-task v0.3.34`, `futures-util v0.3.34`, `getrandom v0.2.17`, `getrandom v0.4.3`, `hashbrown v0.15.5`, `hashlink v0.10.0`, `http v1.5.0`, `httparse v1.10.1`, `httpdate v1.0.3`, `idna v1.1.0`, `image v0.25.10`, `ipnet v2.12.2`, `itoa v1.0.19`, `libc v0.2.191`, `litrs v1.1.0`, `lock_api v0.4.14`, `log v0.4.35`, `mime v0.3.18`, `notify-types v2.3.1`, `num-traits v0.2.19`, `once_cell v1.21.4`, `parking_lot v0.12.5`, `parking_lot_core v0.9.12`, `percent-encoding v2.3.2`, `pkg-config v0.3.34`, `png v0.18.1`, `proc-macro2 v1.0.107`, `profiling v1.0.18`, `quote v1.0.47`, `reqwest v0.12.28`, `rustc_version v0.4.1`, `rustls-pki-types v1.16.0`, `scopeguard v1.2.0`, `semver v1.0.28`, `serde v1.0.229`, `serde_core v1.0.229`, `serde_derive v1.0.229`, `serde_json v1.0.154`, `sha2 v0.10.9`, `shlex v2.0.1`, `smallvec v1.16.6`, `smol_str v0.2.2`, `socket2 v0.6.5`, `stable_deref_trait v1.2.1`, `static_assertions v1.1.0`, `syn v2.0.119`, `syn v3.0.10`, `tempfile v3.27.0`, `tokio-rustls v0.26.6`, `ttf-parser v0.25.1`, `typenum v1.20.1`, `unicase v2.10.0`, `unicode-segmentation v1.13.3`, `url v2.5.9`, `web-time v1.1.0`, `webbrowser v1.2.8`, `windows v0.61.3`, `windows-collections v0.2.0`, `windows-core v0.61.2`, `windows-future v0.2.1`, `windows-implement v0.60.2`, `windows-interface v0.59.3`, `windows-link v0.1.3`, `windows-link v0.2.1`, `windows-numerics v0.2.0`, `windows-result v0.3.4`, `windows-strings v0.4.2`, `windows-sys v0.52.0`, `windows-sys v0.59.0`, `windows-sys v0.61.2`, `windows-targets v0.52.6`, `windows-threading v0.1.0`, `windows_x86_64_msvc v0.52.6`

### Apache-2.0 OR ISC OR MIT (2)

`hyper-rustls v0.27.10`, `rustls v0.23.46`

### MIT/Apache-2.0 (6)

`curve25519-dalek-derive v0.1.1`, `fallible-iterator v0.3.0`, `fallible-streaming-iterator v0.1.9`, `serde_urlencoded v0.7.1`, `vcpkg v0.2.15`, `version_check v0.9.5`

### Apache-2.0 (11)

`ab_glyph v0.2.32`, `ab_glyph_rasterizer v0.1.10`, `accesskit_winit v0.29.2`, `gl_generator v0.14.0`, `glutin v0.32.3`, `glutin_egl_sys v0.7.1`, `glutin_wgl_sys v0.6.1`, `khronos_api v3.1.0`, `owned_ttf_parser v0.25.1`, `sync_wrapper v1.0.2`, `winit v0.30.13`

### CDLA-Permissive-2.0 (1)

`webpki-roots v1.0.12`

### Apache-2.0 OR MIT (12)

`atomic-waker v1.1.2`, `autocfg v1.5.1`, `ed25519 v2.2.3`, `fastrand v2.5.0`, `idna_adapter v1.2.2`, `nohash-hasher v0.2.0`, `pin-project-lite v0.2.18`, `signature v2.2.0`, `utf8_iter v1.1.0`, `utf_types v1.0.0`, `uuid v1.29.3`, `zeroize v1.9.2`

### (MIT OR Apache-2.0) AND Unicode-3.0 (1)

`unicode-ident v1.0.27`

### BSD-3-Clause OR Apache-2.0 (2)

`moxcms v0.8.1`, `pxfm v0.1.30`

### MIT OR Zlib OR Apache-2.0 (2)

`miniz_oxide v0.8.9`, `miniz_oxide v0.9.1`

### BSD-2-Clause OR Apache-2.0 OR MIT (1)

`zerocopy v0.8.66`

### Apache-2.0 AND ISC (1)

`ring v0.17.14`

### Apache-2.0 AND MIT (1)

`dpi v0.1.2`

### Unlicense/MIT (2)

`same-file v1.0.6`, `walkdir v2.5.1`

### ISC (3)

`libloading v0.8.9`, `rustls-webpki v0.103.17`, `untrusted v0.9.0`

### BSD-3-Clause (3)

`curve25519-dalek v4.1.3`, `ed25519-dalek v2.2.0`, `subtle v2.6.1`

### Apache-2.0 OR BSL-1.0 (1)

`ryu v1.0.23`

### MIT (28)

`bytes v1.12.2`, `cfg_aliases v0.2.2`, `generic-array v0.14.7`, `glutin-winit v0.5.0`, `http-body v1.1.0`, `http-body-util v0.1.5`, `hyper v1.13.0`, `hyper-util v0.1.21`, `libsqlite3-sys v0.35.0`, `memoffset v0.9.1`, `mime_guess v2.0.5`, `mio v1.2.5`, `rfd v0.15.4`, `rusqlite v0.37.0`, `simd-adler32 v0.3.10`, `slab v0.4.12`, `synstructure v0.14.0`, `tokio v1.54.1`, `tower v0.5.3`, `tower-http v0.6.11`, `tower-layer v0.3.3`, `tower-service v0.3.3`, `tracing v0.1.44`, `tracing-core v0.1.36`, `try-lock v0.2.5`, `want v0.3.2`, `xml-rs v0.8.29`, `zmij v1.0.23`

### Zlib OR Apache-2.0 OR MIT (2)

`bytemuck v1.25.2`, `bytemuck_derive v1.12.1`

### CC0-1.0 (1)

`notify v8.2.2`

### Unlicense OR MIT (3)

`byteorder-lite v0.1.0`, `memchr v2.8.3`, `winapi-util v0.1.11`

### BSL-1.0 (3)

`clipboard-win v5.4.3`, `error-code v3.4.0`, `xxhash-rust v0.8.21`

### Zlib (1)

`foldhash v0.1.5`

### MIT OR Apache-2.0 OR Zlib (5)

`cursor-icon v1.2.0`, `glow v0.16.0`, `raw-window-handle v0.6.2`, `zune-core v0.5.4`, `zune-jpeg v0.5.15`

## Notes

- `libsqlite3-sys` statically links SQLite, which is in the public domain.
- `epaint_default_fonts` is licensed `(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0`; the font texts above satisfy those terms.
- No Rust dependency is licensed under MPL-2.0, OpenSSL, GPL, AGPL or another copyleft license that would extend to Clip Studio's own code.
