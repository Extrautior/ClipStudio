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

The complete font license texts are shipped in `docs/clip-studio-media/licenses/` and in the installed `media\licenses\` directory.

## Rust crates

The following crates are included in the Clip Studio dependency graph. Each entry is shown as `name version` under its declared SPDX license expression. Where a crate offers a choice (`OR`), the project relies on one of the permissive alternatives.


### (MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0 (1)

`epaint_default_fonts 0.33.3`

### (MIT OR Apache-2.0) AND Unicode-3.0 (1)

`unicode-ident 1.0.27`

### 0BSD OR MIT OR Apache-2.0 (1)

`adler2 2.0.1`

### Apache-2.0 (12)

`ab_glyph 0.2.32`, `ab_glyph_rasterizer 0.1.10`, `accesskit_winit 0.29.2`, `gethostname 1.1.0`, `gl_generator 0.14.0`, `glutin 0.32.3`, `glutin_egl_sys 0.7.1`, `glutin_wgl_sys 0.6.1`, `khronos_api 3.1.0`, `owned_ttf_parser 0.25.1`, `sync_wrapper 1.0.2`, `winit 0.30.13`

### Apache-2.0 AND ISC (1)

`ring 0.17.14`

### Apache-2.0 AND MIT (1)

`dpi 0.1.2`

### Apache-2.0 OR BSL-1.0 (1)

`ryu 1.0.23`

### Apache-2.0 OR ISC OR MIT (2)

`hyper-rustls 0.27.10`, `rustls 0.23.46`

### Apache-2.0 OR MIT (34)

`async-channel 2.5.0`, `async-executor 1.14.1`, `async-io 2.6.0`, `async-lock 3.5.0`, `async-process 2.5.0`, `async-signal 0.2.14`, `async-task 4.7.1`, `atomic-waker 1.1.2`, `atspi 0.25.0`, `atspi-common 0.9.0`, `atspi-connection 0.9.0`, `atspi-proxies 0.9.0`, `autocfg 1.5.1`, `blocking 1.7.0`, `concurrent-queue 2.5.0`, `equivalent 1.0.3`, `event-listener 5.4.2`, `event-listener-strategy 0.5.4`, `fastrand 2.5.0`, `futures-lite 2.6.1`, `idna_adapter 1.2.2`, `indexmap 2.14.2`, `nohash-hasher 0.2.0`, `parking 2.2.1`, `pin-project 1.2.0`, `pin-project-internal 1.2.0`, `pin-project-lite 0.2.18`, `polling 3.11.0`, `rustc-hash 2.1.3`, `simd_cesu8 1.2.0`, `utf_types 1.0.0`, `utf8_iter 1.1.0`, `uuid 1.29.3`, `zeroize 1.9.2`

### Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT (5)

`linux-raw-sys 0.12.1`, `linux-raw-sys 0.4.15`, `rustix 0.38.44`, `rustix 1.1.6`, `wasi 0.11.1+wasi-snapshot-preview1`

### BSD-2-Clause OR Apache-2.0 OR MIT (2)

`zerocopy 0.8.66`, `zerocopy-derive 0.8.66`

### BSD-3-Clause (1)

`subtle 2.6.1`

### BSD-3-Clause OR Apache-2.0 (2)

`moxcms 0.8.1`, `pxfm 0.1.30`

### BSD-3-Clause OR MIT OR Apache-2.0 (2)

`num_enum 0.7.6`, `num_enum_derive 0.7.6`

### BSL-1.0 (3)

`clipboard-win 5.4.3`, `error-code 3.4.0`, `xxhash-rust 0.8.21`

### CC0-1.0 (1)

`notify 8.2.2`

### CDLA-Permissive-2.0 (1)

`webpki-roots 1.0.12`

### ISC (5)

`inotify 0.11.5`, `inotify-sys 0.1.8`, `libloading 0.8.9`, `rustls-webpki 0.103.17`, `untrusted 0.9.0`

### MIT (99)

`android-properties 0.2.2`, `block2 0.5.1`, `block2 0.6.2`, `bytes 1.12.2`, `calloop 0.13.0`, `calloop 0.14.5`, `calloop-wayland-source 0.3.0`, `calloop-wayland-source 0.4.1`, `cfg_aliases 0.2.2`, `combine 4.6.9`, `crunchy 0.2.4`, `dispatch 0.2.0`, `dlib 0.5.3`, `endi 1.1.1`, `fax 0.2.7`, `glutin-winit 0.5.0`, `http-body 1.1.0`, `http-body-util 0.1.5`, `hyper 1.13.0`, `hyper-util 0.1.21`, `kqueue 1.2.1`, `kqueue-sys 1.1.2`, `libredox 0.1.25`, `libsqlite3-sys 0.35.0`, `memoffset 0.9.1`, `mime_guess 2.0.5`, `mio 1.2.5`, `objc-sys 0.3.5`, `objc2 0.5.3`, `objc2 0.6.5`, `objc2-app-kit 0.2.2`, `objc2-cloud-kit 0.2.2`, `objc2-contacts 0.2.2`, `objc2-core-data 0.2.2`, `objc2-core-image 0.2.2`, `objc2-core-location 0.2.2`, `objc2-encode 4.1.0`, `objc2-foundation 0.2.2`, `objc2-foundation 0.3.2`, `objc2-link-presentation 0.2.2`, `objc2-metal 0.2.2`, `objc2-quartz-core 0.2.2`, `objc2-symbols 0.2.2`, `objc2-ui-kit 0.2.2`, `objc2-uniform-type-identifiers 0.2.2`, `objc2-user-notifications 0.2.2`, `orbclient 0.3.55`, `quick-xml 0.41.0`, `redox_syscall 0.4.1`, `redox_syscall 0.5.18`, `redox_syscall 0.9.5`, `rfd 0.15.4`, `rusqlite 0.37.0`, `simd-adler32 0.3.10`, `slab 0.4.12`, `smithay-client-toolkit 0.19.2`, `smithay-client-toolkit 0.20.0`, `smithay-clipboard 0.7.3`, `synstructure 0.14.0`, `tiff 0.11.3`, `tokio 1.54.1`, `tokio-macros 2.7.2`, `tower 0.5.3`, `tower-http 0.6.11`, `tower-layer 0.3.3`, `tower-service 0.3.3`, `tracing 0.1.44`, `tracing-attributes 0.1.31`, `tracing-core 0.1.36`, `try-lock 0.2.5`, `uds_windows 1.2.1`, `want 0.3.2`, `wayland-backend 0.3.17`, `wayland-client 0.31.15`, `wayland-csd-frame 0.3.0`, `wayland-cursor 0.31.14`, `wayland-protocols 0.32.13`, `wayland-protocols-experimental 20250721.0.1`, `wayland-protocols-misc 0.3.12`, `wayland-protocols-plasma 0.3.12`, `wayland-protocols-wlr 0.3.12`, `wayland-scanner 0.31.11`, `wayland-sys 0.31.11`, `winnow 1.0.5`, `x11-dl 2.21.0`, `xcursor 0.3.11`, `xkbcommon-dl 0.4.2`, `xml-rs 0.8.29`, `zbus 5.19.0`, `zbus_macros 5.19.0`, `zbus_names 4.3.5`, `zbus_xml 5.2.1`, `zbus-lockstep 0.5.2`, `zbus-lockstep-macros 0.5.2`, `zcheapstr 1.4.0`, `zmij 1.0.23`, `zvariant 5.15.1`, `zvariant_derive 5.15.1`, `zvariant_utils 4.2.0`

### MIT / Apache-2.0 (1)

`cgl 0.3.2`

### MIT OR Apache-2.0 (178)

`accesskit 0.21.1`, `accesskit_atspi_common 0.14.2`, `accesskit_consumer 0.31.0`, `accesskit_macos 0.22.2`, `accesskit_unix 0.17.2`, `accesskit_windows 0.29.2`, `ahash 0.8.15`, `android_system_properties 0.1.6`, `android-activity 0.6.1`, `anyhow 1.0.105`, `arboard 3.7.0`, `as-raw-xcb-connection 1.0.1`, `async-broadcast 0.7.2`, `async-recursion 1.2.0`, `async-trait 0.1.92`, `base64 0.22.1`, `base64 0.23.1`, `bitflags 2.13.2`, `bumpalo 3.20.4`, `cc 1.12.0`, `cfg-if 1.0.5`, `chacha20 0.10.2`, `chrono 0.4.45`, `core-foundation 0.9.4`, `core-foundation-sys 0.8.7`, `core-graphics 0.23.2`, `core-graphics-types 0.1.3`, `cpufeatures 0.3.1`, `crc32fast 1.5.6`, `crossbeam-utils 0.8.23`, `displaydoc 0.2.7`, `document-features 0.2.12`, `ecolor 0.33.3`, `eframe 0.33.3`, `egui 0.33.3`, `egui_glow 0.33.3`, `egui-winit 0.33.3`, `emath 0.33.3`, `enumflags2 0.7.12`, `enumflags2_derive 0.7.12`, `epaint 0.33.3`, `errno 0.3.15`, `fdeflate 0.3.7`, `find-msvc-tools 0.1.16`, `flate2 1.1.11`, `form_urlencoded 1.2.3`, `futures-channel 0.3.34`, `futures-core 0.3.34`, `futures-io 0.3.34`, `futures-macro 0.3.34`, `futures-sink 0.3.34`, `futures-task 0.3.34`, `futures-util 0.3.34`, `getrandom 0.2.17`, `getrandom 0.4.3`, `half 2.7.1`, `hashbrown 0.15.5`, `hashbrown 0.17.2`, `hashlink 0.10.0`, `hermit-abi 0.5.3`, `hex 0.4.3`, `http 1.5.0`, `httparse 1.10.1`, `httpdate 1.0.3`, `iana-time-zone 0.1.65`, `iana-time-zone-haiku 0.1.2`, `idna 1.1.0`, `image 0.25.10`, `ipnet 2.12.2`, `itoa 1.0.19`, `jni 0.22.4`, `jni-macros 0.22.4`, `jni-sys 0.3.1`, `jni-sys 0.4.1`, `jni-sys-macros 0.4.1`, `jobserver 0.1.35`, `js-sys 0.3.107`, `libc 0.2.191`, `litrs 1.1.0`, `lock_api 0.4.14`, `log 0.4.35`, `memmap2 0.9.12`, `mime 0.3.18`, `ndk 0.9.0`, `ndk-context 0.1.1`, `ndk-sys 0.6.0+11769913`, `notify-types 2.3.1`, `num-traits 0.2.19`, `once_cell 1.21.4`, `ordered-stream 0.2.0`, `parking_lot 0.12.5`, `parking_lot_core 0.9.12`, `percent-encoding 2.3.2`, `piper 0.2.5`, `pkg-config 0.3.34`, `png 0.18.1`, `proc-macro-crate 3.5.0`, `proc-macro2 1.0.107`, `profiling 1.0.18`, `quinn 0.11.12`, `quinn-proto 0.11.19`, `quinn-udp 0.5.16`, `quote 1.0.47`, `rand 0.10.4`, `rand_core 0.10.1`, `rand_pcg 0.10.3`, `reqwest 0.12.28`, `rustc_version 0.4.1`, `rustls-pki-types 1.16.0`, `rustversion 1.0.23`, `scopeguard 1.2.0`, `semver 1.0.28`, `serde 1.0.229`, `serde_core 1.0.229`, `serde_derive 1.0.229`, `serde_json 1.0.154`, `serde_repr 0.1.21`, `shlex 2.0.1`, `signal-hook-registry 1.4.8`, `simdutf8 0.1.5`, `smallvec 1.16.6`, `smol_str 0.2.2`, `socket2 0.6.5`, `stable_deref_trait 1.2.1`, `static_assertions 1.1.0`, `syn 2.0.119`, `syn 3.0.10`, `tempfile 3.27.0`, `thiserror 1.0.69`, `thiserror 2.0.21`, `thiserror-impl 1.0.69`, `thiserror-impl 2.0.21`, `tokio-rustls 0.26.6`, `toml_datetime 1.1.3+spec-1.1.0`, `toml_edit 0.25.21+spec-1.1.0`, `toml_parser 1.1.7+spec-1.1.0`, `ttf-parser 0.25.1`, `unicase 2.10.0`, `unicode-segmentation 1.13.3`, `url 2.5.9`, `wasm-bindgen 0.2.130`, `wasm-bindgen-futures 0.4.80`, `wasm-bindgen-macro 0.2.130`, `wasm-bindgen-macro-support 0.2.130`, `wasm-bindgen-shared 0.2.130`, `web-sys 0.3.107`, `web-time 1.1.0`, `webbrowser 1.2.8`, `weezl 0.1.12`, `windows 0.61.3`, `windows_aarch64_gnullvm 0.52.6`, `windows_aarch64_msvc 0.52.6`, `windows_i686_gnu 0.52.6`, `windows_i686_gnullvm 0.52.6`, `windows_i686_msvc 0.52.6`, `windows_x86_64_gnu 0.52.6`, `windows_x86_64_gnullvm 0.52.6`, `windows_x86_64_msvc 0.52.6`, `windows-collections 0.2.0`, `windows-core 0.61.2`, `windows-core 0.62.2`, `windows-future 0.2.1`, `windows-implement 0.60.2`, `windows-interface 0.59.3`, `windows-link 0.1.3`, `windows-link 0.2.1`, `windows-numerics 0.2.0`, `windows-result 0.3.4`, `windows-result 0.4.1`, `windows-strings 0.4.2`, `windows-strings 0.5.1`, `windows-sys 0.52.0`, `windows-sys 0.59.0`, `windows-sys 0.61.2`, `windows-targets 0.52.6`, `windows-threading 0.1.0`, `x11rb 0.13.2`, `x11rb-protocol 0.13.2`

### MIT OR Apache-2.0 OR LGPL-2.1-or-later (1)

`r-efi 6.0.0`

### MIT OR Apache-2.0 OR Zlib (7)

`cursor-icon 1.2.0`, `glow 0.16.0`, `lru-slab 0.1.3`, `raw-window-handle 0.6.2`, `xkeysym 0.2.1`, `zune-core 0.5.4`, `zune-jpeg 0.5.15`

### MIT OR Zlib OR Apache-2.0 (2)

`miniz_oxide 0.8.9`, `miniz_oxide 0.9.1`

### MIT/Apache-2.0 (13)

`bitflags 1.3.2`, `downcast-rs 1.2.1`, `fallible-iterator 0.3.0`, `fallible-streaming-iterator 0.1.9`, `foreign-types 0.5.0`, `foreign-types-macros 0.2.4`, `foreign-types-shared 0.3.1`, `plain 0.2.3`, `quick-error 2.0.1`, `scoped-tls 1.0.1`, `serde_urlencoded 0.7.1`, `vcpkg 0.2.15`, `version_check 0.9.5`

### Unicode-3.0 (18)

`icu_collections 2.4.0`, `icu_locale_core 2.4.0`, `icu_normalizer 2.4.0`, `icu_normalizer_data 2.4.0`, `icu_properties 2.4.0`, `icu_properties_data 2.4.0`, `icu_provider 2.4.0`, `litemap 0.8.3`, `potential_utf 0.1.6`, `tinystr 0.8.5`, `writeable 0.6.4`, `yoke 0.8.4`, `yoke-derive 0.8.4`, `zerofrom 0.1.8`, `zerofrom-derive 0.1.8`, `zerotrie 0.2.5`, `zerovec 0.11.9`, `zerovec-derive 0.11.7`

### Unlicense OR MIT (3)

`byteorder-lite 0.1.0`, `memchr 2.8.3`, `winapi-util 0.1.11`

### Unlicense/MIT (2)

`same-file 1.0.6`, `walkdir 2.5.1`

### Zlib (4)

`foldhash 0.1.5`, `foldhash 0.2.0`, `slotmap 1.1.1`, `zlib-rs 0.6.9`

### Zlib OR Apache-2.0 OR MIT (9)

`bytemuck 1.25.2`, `bytemuck_derive 1.12.1`, `dispatch2 0.3.1`, `objc2-app-kit 0.3.2`, `objc2-core-foundation 0.3.2`, `objc2-core-graphics 0.3.2`, `objc2-core-services 0.3.2`, `objc2-io-surface 0.3.2`, `tinyvec 1.13.3`

## Notes

- `libsqlite3-sys` statically links SQLite, which is in the public domain.
- `epaint_default_fonts` is licensed `(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0`; the font texts above satisfy those terms.
- `r-efi` is triple-licensed `MIT OR Apache-2.0 OR LGPL-2.1-or-later`; the project uses the MIT/Apache-2.0 option.
- No Rust dependency is licensed under MPL-2.0, OpenSSL, GPL, AGPL or another copyleft license that would extend to Clip Studio's own code.
