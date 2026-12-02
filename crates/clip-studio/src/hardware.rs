//! Hardware encoder discovery for NoiseToggle Clip Studio.
//!
//! FFmpeg reporting an encoder is not proof that the installed adapter and
//! driver can use it. This module performs a one-frame encode and validates the
//! result with FFprobe. Results are cached against the Windows adapter/driver
//! fingerprint and the exact FFmpeg build.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::media_process::media_command;

// Bumped whenever probe arguments or invalidation rules change so a catalog
// written by an older build (for example the NVIDIA-era cache left behind
// after a GPU swap) is discarded and re-probed exactly once.
const CACHE_SCHEMA_VERSION: u32 = 2;
// AMD's AMF encoders reject tiny frames (160x96 fails with AMF_INVALID_ARG /
// AMF_OUT_OF_RANGE for H.264, HEVC and AV1). A 640x360 one-frame probe stays
// cheap while satisfying every encoder family's minimum size; all three AMF
// encoders were verified at exactly 640x360 on RDNA4.
const PROBE_WIDTH: u32 = 640;
const PROBE_HEIGHT: u32 = 360;
const PROCESS_OUTPUT_LIMIT: u64 = 256 * 1024;
const ERROR_DETAIL_LIMIT: usize = 2_048;

/// Video codecs that may be encoded by the available FFmpeg build.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

impl Codec {
    pub const ALL: [Self; 3] = [Self::H264, Self::Hevc, Self::Av1];

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }

    pub const fn ffprobe_name(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Av1 => "av1",
        }
    }
}

/// Encoding engine families, including the CPU fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    Nvenc,
    Amf,
    Qsv,
    Software,
}

impl Backend {
    pub const ALL: [Self; 4] = [Self::Nvenc, Self::Amf, Self::Qsv, Self::Software];

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Nvenc => "NVIDIA NVENC",
            Self::Amf => "AMD AMF",
            Self::Qsv => "Intel Quick Sync",
            Self::Software => "Software",
        }
    }

    pub const fn is_hardware(self) -> bool {
        !matches!(self, Self::Software)
    }

    /// FFmpeg exposes a useful per-adapter selector for NVENC (`-gpu`) and QSV
    /// (`-qsv_device`). AMF uses the Windows-selected adapter in this build.
    pub const fn supports_device_index(self) -> bool {
        matches!(self, Self::Nvenc | Self::Qsv)
    }

    pub const fn encoder_name(self, codec: Codec) -> &'static str {
        match (self, codec) {
            (Self::Nvenc, Codec::H264) => "h264_nvenc",
            (Self::Nvenc, Codec::Hevc) => "hevc_nvenc",
            (Self::Nvenc, Codec::Av1) => "av1_nvenc",
            (Self::Amf, Codec::H264) => "h264_amf",
            (Self::Amf, Codec::Hevc) => "hevc_amf",
            (Self::Amf, Codec::Av1) => "av1_amf",
            (Self::Qsv, Codec::H264) => "h264_qsv",
            (Self::Qsv, Codec::Hevc) => "hevc_qsv",
            (Self::Qsv, Codec::Av1) => "av1_qsv",
            (Self::Software, Codec::H264) => "libx264",
            (Self::Software, Codec::Hevc) => "libx265",
            (Self::Software, Codec::Av1) => "libsvtav1",
        }
    }
}

/// User-facing quality tiers used by all encoder families.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    High,
    #[default]
    Balanced,
    SmallerFile,
}

/// Outcome of an actual one-frame encode and FFprobe validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncoderStatus {
    /// FFmpeg encoded and FFprobe recognized the expected codec and dimensions.
    Verified,
    /// The adapter vendor is present, but FFmpeg could not use it.
    Unavailable,
    /// The expected vendor adapter was not discovered. The path was still
    /// attempted, but must remain explicitly unverified for that vendor.
    UnverifiedNoHardware,
    /// This FFmpeg binary was not built with the expected encoder.
    NotProvided,
    /// Encoding worked but FFprobe could not validate the generated stream.
    FailedValidation,
}

impl EncoderStatus {
    pub const fn is_verified(self) -> bool {
        matches!(self, Self::Verified)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Verified => "Verified",
            Self::Unavailable => "Unavailable on this adapter",
            Self::UnverifiedNoHardware => "Unverified (vendor hardware absent)",
            Self::NotProvided => "Not provided by FFmpeg",
            Self::FailedValidation => "Failed output validation",
        }
    }
}

/// One encoder/codec combination and the evidence collected for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncoderCheck {
    pub backend: Backend,
    pub codec: Codec,
    pub encoder: String,
    pub status: EncoderStatus,
    pub detail: Option<String>,
    pub ffprobe_verified: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
    Other,
}

/// Minimal adapter identity used for cache invalidation and diagnostics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuIdentity {
    pub name: String,
    pub driver_version: String,
    pub pnp_device_id: String,
    pub compatibility: String,
}

impl GpuIdentity {
    pub fn vendor(&self) -> GpuVendor {
        let text = format!(
            "{} {} {}",
            self.name.to_ascii_lowercase(),
            self.compatibility.to_ascii_lowercase(),
            self.pnp_device_id.to_ascii_uppercase()
        );
        if text.contains("nvidia") || text.contains("VEN_10DE") {
            GpuVendor::Nvidia
        } else if text.contains("amd")
            || text.contains("radeon")
            || text.contains("advanced micro devices")
            || text.contains("VEN_1002")
        {
            GpuVendor::Amd
        } else if text.contains("intel") || text.contains("VEN_8086") {
            GpuVendor::Intel
        } else {
            GpuVendor::Other
        }
    }
}

/// Changes to any of these values invalidate cached encoder results.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverFingerprint {
    pub gpus: Vec<GpuIdentity>,
    pub discovery_error: Option<String>,
    pub ffmpeg_version: String,
    pub ffmpeg_binary_stamp: String,
}

impl DriverFingerprint {
    pub fn vendor_present(&self, backend: Backend) -> bool {
        let wanted = match backend {
            Backend::Nvenc => Some(GpuVendor::Nvidia),
            Backend::Amf => Some(GpuVendor::Amd),
            Backend::Qsv => Some(GpuVendor::Intel),
            Backend::Software => None,
        };
        wanted.is_none_or(|vendor| self.gpus.iter().any(|gpu| gpu.vendor() == vendor))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSource {
    Probe,
    Cache,
}

/// Complete validated capability catalog for one GPU/driver/FFmpeg combination.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncoderCatalog {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub hardware: DriverFingerprint,
    pub checks: Vec<EncoderCheck>,
    pub probed_at_unix_secs: u64,
    pub source: CatalogSource,
}

impl EncoderCatalog {
    pub fn check(&self, backend: Backend, codec: Codec) -> Option<&EncoderCheck> {
        self.checks
            .iter()
            .find(|check| check.backend == backend && check.codec == codec)
    }

    pub fn status(&self, backend: Backend, codec: Codec) -> Option<EncoderStatus> {
        self.check(backend, codec).map(|check| check.status)
    }

    pub fn is_verified(&self, backend: Backend, codec: Codec) -> bool {
        self.status(backend, codec)
            .is_some_and(EncoderStatus::is_verified)
    }

    pub fn verified_backends(&self, codec: Codec) -> Vec<Backend> {
        Backend::ALL
            .into_iter()
            .filter(|backend| self.is_verified(*backend, codec))
            .collect()
    }

    /// Selects a verified encoder. An exact encoder is strict. A preferred
    /// backend is tried first, then the remaining verified backends. Software is
    /// returned only when explicitly exact or when policy permits fallback.
    pub fn select(
        &self,
        codec: Codec,
        quality: Quality,
        policy: &EncoderPolicy,
    ) -> Result<SelectedEncoder> {
        ensure!(
            policy.exact_encoder.is_none() || policy.preferred_backend.is_none(),
            "choose an exact encoder or a preferred backend, not both"
        );

        if let Some(exact) = policy.exact_encoder.as_deref() {
            let check = self
                .checks
                .iter()
                .find(|check| check.codec == codec && check.encoder == exact)
                .with_context(|| {
                    format!("{} is not a known {} encoder", exact, codec.display_name())
                })?;
            ensure!(
                check.status.is_verified(),
                "{} cannot encode {}: {} ({})",
                exact,
                codec.display_name(),
                check.status.label(),
                check.detail.as_deref().unwrap_or("no additional detail")
            );
            return self.selected_from_check(check, quality, policy, false);
        }

        let mut candidates = Vec::new();
        if let Some(preferred) = policy.preferred_backend {
            candidates.push(preferred);
        }
        candidates.extend(Backend::ALL);
        candidates.dedup();

        for backend in candidates {
            if backend == Backend::Software && !policy.allow_software_fallback {
                continue;
            }
            if policy.preferred_gpu.is_some()
                && backend.is_hardware()
                && !backend.supports_device_index()
            {
                continue;
            }
            let Some(check) = self.check(backend, codec) else {
                continue;
            };
            if !check.status.is_verified() {
                continue;
            }
            let fallback = backend == Backend::Software;
            return self.selected_from_check(check, quality, policy, fallback);
        }

        let reasons = self
            .checks
            .iter()
            .filter(|check| check.codec == codec)
            .map(|check| format!("{}: {}", check.encoder, check.status.label()))
            .collect::<Vec<_>>()
            .join("; ");
        bail!(
            "no verified {} encoder is available with the current fallback policy ({reasons})",
            codec.display_name()
        )
    }

    fn selected_from_check(
        &self,
        check: &EncoderCheck,
        quality: Quality,
        policy: &EncoderPolicy,
        used_software_fallback: bool,
    ) -> Result<SelectedEncoder> {
        let gpu = match (policy.preferred_gpu, check.backend) {
            (Some(index), backend) if backend.supports_device_index() => Some(index),
            (Some(_), Backend::Software) if used_software_fallback => None,
            (Some(_), backend) => bail!(
                "{} does not expose an adapter index selector in this FFmpeg build",
                backend.display_name()
            ),
            (None, _) => None,
        };
        let arguments = encoder_arguments(check.backend, check.codec, quality, gpu);
        let notice = if used_software_fallback {
            Some(format!(
                "Hardware encoding was unavailable; {} is using the verified CPU fallback",
                check.encoder
            ))
        } else if policy.preferred_gpu.is_some() && check.backend == Backend::Software {
            Some(format!(
                "The CPU fallback cannot select GPU device {}",
                policy.preferred_gpu.unwrap_or_default()
            ))
        } else {
            None
        };
        Ok(SelectedEncoder {
            ffmpeg: self.ffmpeg.clone(),
            encoder: check.encoder.clone(),
            backend: check.backend,
            codec: check.codec,
            quality,
            gpu,
            arguments,
            hardware_verified: check.backend.is_hardware(),
            used_software_fallback,
            notice,
        })
    }
}

/// Selection preferences exposed by the export settings UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncoderPolicy {
    /// Strict encoder name, for example `hevc_nvenc`.
    pub exact_encoder: Option<String>,
    /// Auto-selection priority. Other verified hardware may still be used.
    pub preferred_backend: Option<Backend>,
    /// Adapter index for NVENC or QSV.
    pub preferred_gpu: Option<u32>,
    /// Must be explicitly enabled by the user for automatic CPU fallback.
    pub allow_software_fallback: bool,
}

impl Default for EncoderPolicy {
    fn default() -> Self {
        Self {
            exact_encoder: None,
            preferred_backend: None,
            preferred_gpu: None,
            allow_software_fallback: true,
        }
    }
}

/// Explicit command data passed from the encoder planner to the export engine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedEncoder {
    pub ffmpeg: PathBuf,
    pub encoder: String,
    pub backend: Backend,
    pub codec: Codec,
    pub quality: Quality,
    pub gpu: Option<u32>,
    /// Safe argv entries for video encoding. The caller supplies input and
    /// output muxing arguments around these entries.
    pub arguments: Vec<String>,
    pub hardware_verified: bool,
    pub used_software_fallback: bool,
    pub notice: Option<String>,
}

/// Builds the codec, device, pixel-format, and quality arguments shared by
/// probing and export. Arguments are passed directly to FFmpeg without a shell.
pub fn encoder_arguments(
    backend: Backend,
    codec: Codec,
    quality: Quality,
    gpu: Option<u32>,
) -> Vec<String> {
    let encoder = backend.encoder_name(codec);
    let mut arguments = Vec::new();
    if let Some(index) = gpu
        && backend == Backend::Qsv
    {
        arguments.extend(["-qsv_device".to_owned(), index.to_string()]);
    }
    arguments.extend(["-c:v".to_owned(), encoder.to_owned()]);
    if let Some(index) = gpu
        && backend == Backend::Nvenc
    {
        arguments.extend(["-gpu".to_owned(), index.to_string()]);
    }
    arguments.extend(quality_arguments(backend, codec, quality));
    arguments.extend(["-pix_fmt".to_owned(), "yuv420p".to_owned()]);
    arguments
}

fn quality_arguments(backend: Backend, codec: Codec, quality: Quality) -> Vec<String> {
    let pair = |first: &str, second: &str| vec![first.to_owned(), second.to_owned()];
    match backend {
        Backend::Nvenc => {
            let (preset, cq) = match (codec, quality) {
                (Codec::Av1, Quality::High) => ("p6", "26"),
                (Codec::Av1, Quality::Balanced) => ("p5", "32"),
                (Codec::Av1, Quality::SmallerFile) => ("p4", "40"),
                (_, Quality::High) => ("p6", "20"),
                (_, Quality::Balanced) => ("p5", "25"),
                (_, Quality::SmallerFile) => ("p4", "31"),
            };
            [
                pair("-preset", preset),
                pair("-tune", "hq"),
                pair("-rc", "vbr"),
                pair("-cq", cq),
                pair("-b:v", "0"),
            ]
            .concat()
        }
        Backend::Amf => {
            let (preset, qvbr) = match quality {
                Quality::High => ("quality", "20"),
                Quality::Balanced => ("balanced", "26"),
                Quality::SmallerFile => ("speed", "33"),
            };
            [
                pair("-quality", preset),
                pair("-rc", "qvbr"),
                pair("-qvbr_quality_level", qvbr),
            ]
            .concat()
        }
        Backend::Qsv => {
            let (preset, global_quality) = match quality {
                Quality::High => ("slow", "20"),
                Quality::Balanced => ("medium", "24"),
                Quality::SmallerFile => ("fast", "30"),
            };
            [
                pair("-preset", preset),
                pair("-global_quality", global_quality),
            ]
            .concat()
        }
        Backend::Software => match (codec, quality) {
            (Codec::H264, Quality::High) => [pair("-preset", "slow"), pair("-crf", "18")].concat(),
            (Codec::H264, Quality::Balanced) => {
                [pair("-preset", "medium"), pair("-crf", "23")].concat()
            }
            (Codec::H264, Quality::SmallerFile) => {
                [pair("-preset", "veryfast"), pair("-crf", "28")].concat()
            }
            (Codec::Hevc, Quality::High) => [pair("-preset", "slow"), pair("-crf", "20")].concat(),
            (Codec::Hevc, Quality::Balanced) => {
                [pair("-preset", "medium"), pair("-crf", "25")].concat()
            }
            (Codec::Hevc, Quality::SmallerFile) => {
                [pair("-preset", "veryfast"), pair("-crf", "30")].concat()
            }
            (Codec::Av1, Quality::High) => [pair("-preset", "4"), pair("-crf", "28")].concat(),
            (Codec::Av1, Quality::Balanced) => [pair("-preset", "8"), pair("-crf", "35")].concat(),
            (Codec::Av1, Quality::SmallerFile) => {
                [pair("-preset", "12"), pair("-crf", "42")].concat()
            }
        },
    }
}

/// Returns the encoder argv to use for a 10-bit (HDR) render.
///
/// The catalog always probes the 8-bit path. AMD's AMF runtime rejects QVBR
/// rate control for 10-bit input (`AMF_NOT_SUPPORTED`, verified on RDNA4 with
/// driver 32.0.32029.2010), so HDR needs a constant-QP command instead.
/// AMF H.264 is 8-bit only; callers must surface that as an error rather than
/// silently writing an SDR file. Every other backend keeps the exact arguments
/// it was probed and selected with.
pub fn ten_bit_encoder_arguments(selected: &SelectedEncoder) -> Result<Vec<String>> {
    match selected.backend {
        Backend::Amf => {
            ensure!(
                selected.codec != Codec::H264,
                "AMD AMF H.264 cannot encode 10-bit HDR; choose HEVC, AV1, or a software encoder"
            );
            Ok(amf_ten_bit_arguments(selected.codec, selected.quality))
        }
        _ => Ok(selected.arguments.clone()),
    }
}

fn amf_ten_bit_arguments(codec: Codec, quality: Quality) -> Vec<String> {
    // Higher tiers get lower QP, matching the intent of the 8-bit quality
    // levels without relying on an unsupported 10-bit QVBR path.
    let (qp_i, qp_p) = match quality {
        Quality::High => ("20", "22"),
        Quality::Balanced => ("26", "28"),
        Quality::SmallerFile => ("32", "34"),
    };
    let preset = match quality {
        Quality::High => "quality",
        Quality::Balanced => "balanced",
        Quality::SmallerFile => "speed",
    };
    let mut arguments = vec![
        vec![
            "-c:v".to_owned(),
            Backend::Amf.encoder_name(codec).to_owned(),
        ],
        vec!["-quality".to_owned(), preset.to_owned()],
        vec![
            "-rc".to_owned(),
            "cqp".to_owned(),
            "-qp_i".to_owned(),
            qp_i.to_owned(),
            "-qp_p".to_owned(),
            qp_p.to_owned(),
        ],
    ];
    if codec == Codec::Hevc {
        // Without an explicit Main10 profile the AMF encoder writes 10-bit
        // samples under a Main profile header; D3D11VA then refuses to decode
        // the stream (verified on RDNA4). `-profile:v` avoids the ambiguity
        // warning when an audio stream is also configured.
        arguments.push(vec!["-profile:v".to_owned(), "main10".to_owned()]);
    }
    arguments.push(vec!["-pix_fmt".to_owned(), "yuv420p10le".to_owned()]);
    arguments.concat()
}

/// Configured probe/cache client used by the application and export planner.
#[derive(Clone, Debug)]
pub struct EncoderProbe {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    cache_path: PathBuf,
    timeout: Duration,
}

impl EncoderProbe {
    pub fn new(
        ffmpeg: impl Into<PathBuf>,
        ffprobe: impl Into<PathBuf>,
        cache_path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            ffmpeg: ffmpeg.into(),
            ffprobe: ffprobe.into(),
            cache_path: cache_path.into(),
            // A one-frame probe is normally well under a second, but the first
            // AMF session after a driver update or resume can take several
            // seconds to initialise. Ten seconds proved tight enough to abort
            // the whole catalog on a slow first launch.
            timeout: Duration::from_secs(20),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn ffmpeg(&self) -> &Path {
        &self.ffmpeg
    }

    pub fn ffprobe(&self) -> &Path {
        &self.ffprobe
    }

    pub fn cache_path(&self) -> &Path {
        &self.cache_path
    }

    /// Uses a matching cache, otherwise performs all real smoke tests and writes
    /// a new cache atomically. A canceled or timed-out probe returns an error.
    pub fn load_or_probe(&self, cancel: &AtomicBool) -> Result<EncoderCatalog> {
        ensure!(
            self.timeout > Duration::ZERO,
            "probe timeout must be positive"
        );
        ensure!(
            !self.cache_path.as_os_str().is_empty(),
            "cache path is empty"
        );
        check_cancel(cancel)?;

        let hardware = self.driver_fingerprint(cancel)?;
        if let Some(mut catalog) = self.load_cache(&hardware)? {
            catalog.ffmpeg = self.ffmpeg.clone();
            catalog.ffprobe = self.ffprobe.clone();
            catalog.source = CatalogSource::Cache;
            return Ok(catalog);
        }
        self.probe(cancel)
    }

    /// Forces a real probe, replacing any matching cached result after success.
    pub fn probe(&self, cancel: &AtomicBool) -> Result<EncoderCatalog> {
        ensure!(
            self.timeout > Duration::ZERO,
            "probe timeout must be positive"
        );
        check_cancel(cancel)?;
        let hardware = self.driver_fingerprint(cancel)?;
        let listed = self.list_encoder_names(cancel)?;
        let mut checks = Vec::with_capacity(Backend::ALL.len() * Codec::ALL.len());
        // A single encoder whose smoke test cannot finish (a slow AMF session,
        // an antivirus stall) must not discard the results for every other
        // encoder, and must not leave an outdated cache in place: the catalog
        // is still usable this session, but a transient result is not cached so
        // the next launch probes again.
        let mut transient = false;
        for backend in Backend::ALL {
            for codec in Codec::ALL {
                check_cancel(cancel)?;
                checks.push(self.test_encoder(
                    backend,
                    codec,
                    &listed,
                    &hardware,
                    cancel,
                    &mut transient,
                )?);
            }
        }
        let catalog = EncoderCatalog {
            ffmpeg: self.ffmpeg.clone(),
            ffprobe: self.ffprobe.clone(),
            hardware,
            checks,
            probed_at_unix_secs: unix_timestamp(),
            source: CatalogSource::Probe,
        };
        if !transient {
            self.write_cache(&catalog)?;
        }
        Ok(catalog)
    }

    pub fn driver_fingerprint(&self, cancel: &AtomicBool) -> Result<DriverFingerprint> {
        check_cancel(cancel)?;
        let (gpus, discovery_error) = self.query_windows_gpus(cancel)?;
        let version = self.run_ffmpeg(&["-hide_banner", "-version"], cancel)?;
        ensure!(
            version.status.success(),
            "FFmpeg version check failed: {}",
            output_tail(&version)
        );
        let ffmpeg_version = String::from_utf8_lossy(&version.stdout)
            .lines()
            .next()
            .unwrap_or("unknown FFmpeg version")
            .trim()
            .to_owned();
        let metadata = fs::metadata(&self.ffmpeg)
            .with_context(|| format!("Inspect FFmpeg at {}", self.ffmpeg.display()))?;
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_nanos());
        Ok(DriverFingerprint {
            gpus,
            discovery_error,
            ffmpeg_version,
            ffmpeg_binary_stamp: format!("{}:{modified}", metadata.len()),
        })
    }

    fn query_windows_gpus(
        &self,
        cancel: &AtomicBool,
    ) -> Result<(Vec<GpuIdentity>, Option<String>)> {
        #[cfg(not(windows))]
        {
            let _ = cancel;
            return Ok((
                Vec::new(),
                Some("GPU discovery is implemented only on Windows".to_owned()),
            ));
        }

        #[cfg(windows)]
        {
            let script = "$ErrorActionPreference='Stop'; Get-CimInstance Win32_VideoController | Select-Object Name,DriverVersion,PNPDeviceID,AdapterCompatibility | ConvertTo-Json -Compress";
            let mut command = media_command("powershell.exe");
            command.args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                script,
            ]);
            let output =
                match run_bounded(command, Duration::from_secs(5).min(self.timeout), cancel) {
                    Ok(output) => output,
                    Err(error) if is_cancelled(&error) => return Err(error),
                    Err(error) => {
                        return Ok((Vec::new(), Some(format!("GPU discovery failed: {error:#}"))));
                    }
                };
            if !output.status.success() {
                return Ok((
                    Vec::new(),
                    Some(format!("GPU discovery failed: {}", output_tail(&output))),
                ));
            }
            let text = String::from_utf8_lossy(&output.stdout);
            if text.trim().is_empty() {
                return Ok((
                    Vec::new(),
                    Some("Windows reported no display adapters".to_owned()),
                ));
            }
            let value: serde_json::Value = match serde_json::from_str(text.trim()) {
                Ok(value) => value,
                Err(error) => {
                    return Ok((
                        Vec::new(),
                        Some(format!("Could not parse GPU discovery result: {error}")),
                    ));
                }
            };
            let values = match value {
                serde_json::Value::Array(values) => values,
                value => vec![value],
            };
            let mut gpus = values
                .into_iter()
                .filter_map(|value| {
                    Some(GpuIdentity {
                        name: json_string(&value, "Name")?,
                        driver_version: json_string(&value, "DriverVersion").unwrap_or_default(),
                        pnp_device_id: json_string(&value, "PNPDeviceID").unwrap_or_default(),
                        compatibility: json_string(&value, "AdapterCompatibility")
                            .unwrap_or_default(),
                    })
                })
                .collect::<Vec<_>>();
            gpus.sort_by(|left, right| {
                left.pnp_device_id
                    .cmp(&right.pnp_device_id)
                    .then_with(|| left.name.cmp(&right.name))
            });
            Ok((gpus, None))
        }
    }

    fn list_encoder_names(&self, cancel: &AtomicBool) -> Result<HashSet<String>> {
        let output = self.run_ffmpeg(&["-hide_banner", "-encoders"], cancel)?;
        ensure!(
            output.status.success(),
            "FFmpeg encoder listing failed: {}",
            output_tail(&output)
        );
        let text = String::from_utf8_lossy(&output.stdout);
        let mut names = HashSet::new();
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            let Some(flags) = fields.next() else {
                continue;
            };
            if flags.starts_with('V')
                && let Some(name) = fields.next()
            {
                names.insert(name.to_owned());
            }
        }
        Ok(names)
    }

    fn test_encoder(
        &self,
        backend: Backend,
        codec: Codec,
        listed: &HashSet<String>,
        hardware: &DriverFingerprint,
        cancel: &AtomicBool,
        transient: &mut bool,
    ) -> Result<EncoderCheck> {
        let encoder = backend.encoder_name(codec);
        if !listed.contains(encoder) {
            return Ok(EncoderCheck {
                backend,
                codec,
                encoder: encoder.to_owned(),
                status: EncoderStatus::NotProvided,
                detail: Some(format!("{} was not listed by this FFmpeg build", encoder)),
                ffprobe_verified: false,
            });
        }

        let folder = tempfile::Builder::new()
            .prefix("noisetoggle-encoder-probe-")
            .tempdir()
            .context("Create encoder probe directory")?;
        let output_path = folder.path().join(format!("probe-{encoder}.mp4"));
        let mut command = media_command(&self.ffmpeg);
        command.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!("color=c=black:s={PROBE_WIDTH}x{PROBE_HEIGHT}:r=1:d=1"),
            "-frames:v",
            "1",
        ]);
        command.args(encoder_arguments(backend, codec, Quality::Balanced, None));
        command.args(["-an", "-f", "mp4"]).arg(&output_path);
        let encoded = match run_bounded(command, self.timeout, cancel) {
            Ok(output) => output,
            Err(error) if is_cancelled(&error) => return Err(error),
            Err(error) => {
                *transient = true;
                return Ok(contained_probe_failure(
                    backend,
                    codec,
                    encoder,
                    hardware,
                    format!("Encoder smoke test did not finish: {error:#}"),
                ));
            }
        };
        if !encoded.status.success() || !output_path.is_file() {
            return Ok(contained_probe_failure(
                backend,
                codec,
                encoder,
                hardware,
                output_tail(&encoded),
            ));
        }

        check_cancel(cancel)?;
        let probe = match self.run_ffprobe(&output_path, cancel) {
            Ok(probe) => probe,
            Err(error) if is_cancelled(&error) => return Err(error),
            Err(error) => {
                *transient = true;
                return Ok(EncoderCheck {
                    backend,
                    codec,
                    encoder: encoder.to_owned(),
                    status: EncoderStatus::FailedValidation,
                    detail: Some(format!(
                        "FFprobe could not validate the probe output: {error:#}"
                    )),
                    ffprobe_verified: false,
                });
            }
        };
        if !probe.status.success() {
            return Ok(EncoderCheck {
                backend,
                codec,
                encoder: encoder.to_owned(),
                status: EncoderStatus::FailedValidation,
                detail: Some(format!("FFprobe failed: {}", output_tail(&probe))),
                ffprobe_verified: false,
            });
        }
        let validation: ProbeValidation = match serde_json::from_slice(&probe.stdout) {
            Ok(value) => value,
            Err(error) => {
                return Ok(EncoderCheck {
                    backend,
                    codec,
                    encoder: encoder.to_owned(),
                    status: EncoderStatus::FailedValidation,
                    detail: Some(format!("FFprobe JSON could not be read: {error}")),
                    ffprobe_verified: false,
                });
            }
        };
        let valid = validation.streams.iter().any(|stream| {
            stream.codec_name == codec.ffprobe_name()
                && stream.width == PROBE_WIDTH
                && stream.height == PROBE_HEIGHT
                && stream.nb_read_frames.as_deref() == Some("1")
        });
        if !valid {
            return Ok(EncoderCheck {
                backend,
                codec,
                encoder: encoder.to_owned(),
                status: EncoderStatus::FailedValidation,
                detail: Some(format!(
                    "FFprobe stream did not match {} at {PROBE_WIDTH}x{PROBE_HEIGHT} with one frame",
                    codec.display_name()
                )),
                ffprobe_verified: false,
            });
        }
        Ok(EncoderCheck {
            backend,
            codec,
            encoder: encoder.to_owned(),
            status: EncoderStatus::Verified,
            detail: Some(format!(
                "Encoded one {PROBE_WIDTH}x{PROBE_HEIGHT} frame and verified it with FFprobe"
            )),
            ffprobe_verified: true,
        })
    }

    fn run_ffmpeg(&self, arguments: &[&str], cancel: &AtomicBool) -> Result<BoundedOutput> {
        let mut command = media_command(&self.ffmpeg);
        command.args(arguments);
        run_bounded(command, self.timeout, cancel)
    }

    fn run_ffprobe(&self, input: &Path, cancel: &AtomicBool) -> Result<BoundedOutput> {
        let mut command = media_command(&self.ffprobe);
        command
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-count_frames",
                "-show_entries",
                "stream=codec_name,width,height,nb_read_frames",
                "-of",
                "json",
            ])
            .arg(input);
        run_bounded(command, self.timeout, cancel)
    }

    fn load_cache(&self, hardware: &DriverFingerprint) -> Result<Option<EncoderCatalog>> {
        let bytes = match fs::read(&self.cache_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Ok(None),
        };
        let cache: CachedCatalog = match serde_json::from_slice(&bytes) {
            Ok(cache) => cache,
            Err(_) => return Ok(None),
        };
        // The fingerprint already contains the full ordered GPU set (name,
        // driver version and PnP id) plus the FFmpeg build, so replacing a GPU
        // or updating a driver invalidates the catalog. A catalog recorded
        // while GPU discovery itself was failing cannot prove which adapter it
        // belongs to, so it is never trusted.
        if cache.schema_version != CACHE_SCHEMA_VERSION
            || cache.hardware.discovery_error.is_some()
            || &cache.hardware != hardware
        {
            return Ok(None);
        }
        Ok(Some(EncoderCatalog {
            ffmpeg: self.ffmpeg.clone(),
            ffprobe: self.ffprobe.clone(),
            hardware: cache.hardware,
            checks: cache.checks,
            probed_at_unix_secs: cache.probed_at_unix_secs,
            source: CatalogSource::Cache,
        }))
    }

    fn write_cache(&self, catalog: &EncoderCatalog) -> Result<()> {
        let parent = self
            .cache_path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .with_context(|| format!("Create encoder cache directory {}", parent.display()))?;
        let bytes = serde_json::to_vec_pretty(&CachedCatalog {
            schema_version: CACHE_SCHEMA_VERSION,
            hardware: catalog.hardware.clone(),
            checks: catalog.checks.clone(),
            probed_at_unix_secs: catalog.probed_at_unix_secs,
        })?;
        let file_name = self
            .cache_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("encoder-cache.json");
        let temporary = parent.join(format!(
            ".{file_name}.{}.{}.tmp",
            std::process::id(),
            unix_timestamp()
        ));
        let write_result = (|| -> Result<()> {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temporary)
                .with_context(|| format!("Create encoder cache {}", temporary.display()))?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            match fs::rename(&temporary, &self.cache_path) {
                Ok(()) => Ok(()),
                Err(first_error) if self.cache_path.exists() => {
                    fs::remove_file(&self.cache_path).with_context(|| {
                        format!("Replace stale encoder cache {}", self.cache_path.display())
                    })?;
                    fs::rename(&temporary, &self.cache_path).with_context(|| {
                        format!(
                            "Atomically install encoder cache after {first_error} at {}",
                            self.cache_path.display()
                        )
                    })
                }
                Err(error) => Err(error).with_context(|| {
                    format!("Install encoder cache {}", self.cache_path.display())
                }),
            }
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        write_result
    }
}

#[derive(Serialize, Deserialize)]
struct CachedCatalog {
    schema_version: u32,
    hardware: DriverFingerprint,
    checks: Vec<EncoderCheck>,
    probed_at_unix_secs: u64,
}

#[derive(Debug)]
struct BoundedOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

#[derive(Deserialize)]
struct ProbeValidation {
    #[serde(default)]
    streams: Vec<ProbeStream>,
}

#[derive(Deserialize)]
struct ProbeStream {
    codec_name: String,
    width: u32,
    height: u32,
    nb_read_frames: Option<String>,
}

fn run_bounded(
    mut command: Command,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<BoundedOutput> {
    check_cancel(cancel)?;
    ensure!(!timeout.is_zero(), "process timeout must be positive");
    let folder = tempfile::Builder::new()
        .prefix("noisetoggle-process-")
        .tempdir()
        .context("Create bounded-process output directory")?;
    let stdout_path = folder.path().join("stdout.log");
    let stderr_path = folder.path().join("stderr.log");
    let stdout_file = File::create(&stdout_path)?;
    let stderr_file = File::create(&stderr_path)?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    let mut child = command.spawn().context("Start bounded FFmpeg process")?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        if cancel.load(Ordering::Acquire) {
            terminate(&mut child);
            bail!("encoder probe cancelled");
        }
        if Instant::now() >= deadline {
            terminate(&mut child);
            bail!(
                "encoder probe timed out after {} seconds",
                timeout.as_secs_f32()
            );
        }
        let size = fs::metadata(&stdout_path).map_or(0, |meta| meta.len())
            + fs::metadata(&stderr_path).map_or(0, |meta| meta.len());
        if size > PROCESS_OUTPUT_LIMIT {
            terminate(&mut child);
            bail!("encoder probe produced excessive diagnostic output");
        }
        if let Some(status) = child.try_wait().context("Wait for FFmpeg process")? {
            break status;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Ok(BoundedOutput {
        status,
        stdout: read_bounded(&stdout_path),
        stderr: read_bounded(&stderr_path),
    })
}

fn terminate(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn read_bounded(path: &Path) -> Vec<u8> {
    let mut bytes = fs::read(path).unwrap_or_default();
    if bytes.len() > PROCESS_OUTPUT_LIMIT as usize {
        bytes.truncate(PROCESS_OUTPUT_LIMIT as usize);
    }
    bytes
}

/// Builds the status for an encoder whose smoke test could not complete. The
/// vendor-presence distinction matches the normal failure path so an absent
/// adapter is still reported as explicitly unverified rather than broken.
fn contained_probe_failure(
    backend: Backend,
    codec: Codec,
    encoder: &str,
    hardware: &DriverFingerprint,
    detail: String,
) -> EncoderCheck {
    let vendor_present = hardware.vendor_present(backend);
    let status = if backend.is_hardware() && !vendor_present {
        EncoderStatus::UnverifiedNoHardware
    } else {
        EncoderStatus::Unavailable
    };
    let vendor_note = if backend.is_hardware() && !vendor_present {
        format!(
            "; no {} adapter was discovered, so this vendor path remains unverified",
            backend.display_name()
        )
    } else {
        String::new()
    };
    EncoderCheck {
        backend,
        codec,
        encoder: encoder.to_owned(),
        status,
        detail: Some(format!("{detail}{vendor_note}")),
        ffprobe_verified: false,
    }
}

fn output_tail(output: &BoundedOutput) -> String {
    let mut text = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if text.is_empty() {
        text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    }
    if text.is_empty() {
        text = format!("FFmpeg exited with {}", output.status);
    }
    if text.len() > ERROR_DETAIL_LIMIT {
        let mut boundary = ERROR_DETAIL_LIMIT;
        while !text.is_char_boundary(boundary) {
            boundary -= 1;
        }
        text.truncate(boundary);
    }
    text
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Acquire) {
        bail!("encoder probe cancelled");
    }
    Ok(())
}

fn is_cancelled(error: &anyhow::Error) -> bool {
    error.to_string().contains("cancelled")
}

fn json_string(value: &serde_json::Value, key: &str) -> Option<String> {
    value.get(key)?.as_str().map(str::to_owned)
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hardware() -> DriverFingerprint {
        DriverFingerprint {
            gpus: vec![GpuIdentity {
                name: "Test GPU".to_owned(),
                driver_version: "1.2.3".to_owned(),
                pnp_device_id: "PCI\\TEST".to_owned(),
                compatibility: "Test".to_owned(),
            }],
            discovery_error: None,
            ffmpeg_version: "ffmpeg test".to_owned(),
            ffmpeg_binary_stamp: "1:2".to_owned(),
        }
    }

    fn check(backend: Backend, codec: Codec, status: EncoderStatus) -> EncoderCheck {
        EncoderCheck {
            backend,
            codec,
            encoder: backend.encoder_name(codec).to_owned(),
            status,
            detail: None,
            ffprobe_verified: status == EncoderStatus::Verified,
        }
    }

    fn catalog(checks: Vec<EncoderCheck>) -> EncoderCatalog {
        EncoderCatalog {
            ffmpeg: PathBuf::from("media/ffmpeg.exe"),
            ffprobe: PathBuf::from("media/ffprobe.exe"),
            hardware: hardware(),
            checks,
            probed_at_unix_secs: 1,
            source: CatalogSource::Probe,
        }
    }

    #[test]
    fn quality_and_device_arguments_are_concrete() {
        let nvenc = encoder_arguments(Backend::Nvenc, Codec::Hevc, Quality::High, Some(2));
        assert_eq!(&nvenc[..5], ["-c:v", "hevc_nvenc", "-gpu", "2", "-preset"]);
        assert!(nvenc.windows(2).any(|pair| pair == ["-cq", "20"]));
        assert!(nvenc.windows(2).any(|pair| pair == ["-pix_fmt", "yuv420p"]));

        let qsv = encoder_arguments(Backend::Qsv, Codec::Av1, Quality::SmallerFile, Some(1));
        assert_eq!(&qsv[..4], ["-qsv_device", "1", "-c:v", "av1_qsv"]);
        assert!(qsv.windows(2).any(|pair| pair == ["-global_quality", "30"]));

        let amf = encoder_arguments(Backend::Amf, Codec::H264, Quality::Balanced, None);
        assert!(amf.windows(2).any(|pair| pair == ["-rc", "qvbr"]));
        assert!(!amf.iter().any(|part| part == "-gpu"));
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn selected(backend: Backend, codec: Codec, quality: Quality) -> SelectedEncoder {
        SelectedEncoder {
            ffmpeg: PathBuf::from("media/ffmpeg.exe"),
            encoder: backend.encoder_name(codec).to_owned(),
            backend,
            codec,
            quality,
            gpu: None,
            arguments: encoder_arguments(backend, codec, quality, None),
            hardware_verified: backend.is_hardware(),
            used_software_fallback: false,
            notice: None,
        }
    }

    #[test]
    fn hardware_and_software_arguments_are_unchanged() {
        // These exact argv lists are the contract for every non-AMF backend.
        // They must not drift when AMF fixes are added.
        assert_eq!(
            encoder_arguments(Backend::Nvenc, Codec::H264, Quality::High, None),
            strings(&[
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p6",
                "-tune",
                "hq",
                "-rc",
                "vbr",
                "-cq",
                "20",
                "-b:v",
                "0",
                "-pix_fmt",
                "yuv420p",
            ])
        );
        assert_eq!(
            encoder_arguments(Backend::Nvenc, Codec::Av1, Quality::High, Some(0)),
            strings(&[
                "-c:v",
                "av1_nvenc",
                "-gpu",
                "0",
                "-preset",
                "p6",
                "-tune",
                "hq",
                "-rc",
                "vbr",
                "-cq",
                "26",
                "-b:v",
                "0",
                "-pix_fmt",
                "yuv420p",
            ])
        );
        assert_eq!(
            encoder_arguments(Backend::Qsv, Codec::Hevc, Quality::Balanced, Some(1)),
            strings(&[
                "-qsv_device",
                "1",
                "-c:v",
                "hevc_qsv",
                "-preset",
                "medium",
                "-global_quality",
                "24",
                "-pix_fmt",
                "yuv420p",
            ])
        );
        assert_eq!(
            encoder_arguments(Backend::Software, Codec::Av1, Quality::SmallerFile, None),
            strings(&[
                "-c:v",
                "libsvtav1",
                "-preset",
                "12",
                "-crf",
                "42",
                "-pix_fmt",
                "yuv420p",
            ])
        );
        assert_eq!(
            encoder_arguments(Backend::Amf, Codec::Hevc, Quality::Balanced, None),
            strings(&[
                "-c:v",
                "hevc_amf",
                "-quality",
                "balanced",
                "-rc",
                "qvbr",
                "-qvbr_quality_level",
                "26",
                "-pix_fmt",
                "yuv420p",
            ])
        );
    }

    #[test]
    fn ten_bit_amf_uses_supported_constant_qp() -> Result<()> {
        for codec in [Codec::Hevc, Codec::Av1] {
            for (quality, qp_i, qp_p) in [
                (Quality::High, "20", "22"),
                (Quality::Balanced, "26", "28"),
                (Quality::SmallerFile, "32", "34"),
            ] {
                let arguments = ten_bit_encoder_arguments(&selected(Backend::Amf, codec, quality))?;
                assert!(
                    arguments.windows(2).any(|pair| pair == ["-rc", "cqp"]),
                    "{codec:?} {quality:?}: {arguments:?}"
                );
                assert!(
                    !arguments.iter().any(|part| part == "qvbr"),
                    "{arguments:?}"
                );
                assert!(
                    arguments.windows(2).any(|pair| pair == ["-qp_i", qp_i]),
                    "{arguments:?}"
                );
                assert!(
                    arguments.windows(2).any(|pair| pair == ["-qp_p", qp_p]),
                    "{arguments:?}"
                );
                assert!(
                    arguments
                        .windows(2)
                        .any(|pair| pair == ["-pix_fmt", "yuv420p10le"]),
                    "{arguments:?}"
                );
                // HEVC must declare Main10 or hardware decoders reject the
                // stream; AV1 signals bit depth under its single Main profile.
                assert_eq!(
                    arguments
                        .windows(2)
                        .any(|pair| pair == ["-profile:v", "main10"]),
                    codec == Codec::Hevc,
                    "{codec:?}: {arguments:?}"
                );
            }
        }

        let error = ten_bit_encoder_arguments(&selected(Backend::Amf, Codec::H264, Quality::High))
            .expect_err("AMF H.264 cannot encode 10-bit");
        assert!(error.to_string().contains("10-bit"));

        // Non-AMF backends keep the exact catalog arguments.
        let nvenc = selected(Backend::Nvenc, Codec::Hevc, Quality::High);
        assert_eq!(ten_bit_encoder_arguments(&nvenc)?, nvenc.arguments.clone());
        let software = selected(Backend::Software, Codec::Av1, Quality::Balanced);
        assert_eq!(
            ten_bit_encoder_arguments(&software)?,
            software.arguments.clone()
        );
        Ok(())
    }

    #[test]
    fn software_fallback_covers_every_codec_when_amf_is_unusable() -> Result<()> {
        for codec in Codec::ALL {
            for hardware_status in [
                EncoderStatus::Unavailable,
                EncoderStatus::UnverifiedNoHardware,
            ] {
                let catalog = catalog(vec![
                    check(Backend::Amf, codec, hardware_status),
                    check(Backend::Software, codec, EncoderStatus::Verified),
                ]);
                let picked = catalog.select(codec, Quality::Balanced, &EncoderPolicy::default())?;
                assert_eq!(picked.backend, Backend::Software);
                assert_eq!(picked.encoder, Backend::Software.encoder_name(codec));
                assert!(picked.used_software_fallback);
            }
        }
        Ok(())
    }

    #[test]
    fn probe_dimensions_are_amf_compatible() {
        // 160x96 was rejected by every AMF encoder; this exact size is verified
        // on RDNA4 for H.264, HEVC and AV1.
        assert_eq!((PROBE_WIDTH, PROBE_HEIGHT), (640, 360));
    }

    #[test]
    fn transient_probe_failures_are_reported_not_fatal() {
        let error = anyhow::anyhow!("encoder probe timed out after 20 seconds");
        let mut amd = hardware();
        amd.gpus[0].name = "AMD Radeon RX 9070".to_owned();
        amd.gpus[0].compatibility = "Advanced Micro Devices, Inc.".to_owned();
        amd.gpus[0].pnp_device_id = "PCI\\VEN_1002&DEV_7550".to_owned();
        let check = contained_probe_failure(
            Backend::Amf,
            Codec::Hevc,
            "hevc_amf",
            &amd,
            error.to_string(),
        );
        assert_eq!(check.status, EncoderStatus::Unavailable);
        assert!(check.detail.unwrap_or_default().contains("timed out"));
        assert!(!check.ffprobe_verified);

        let mut nvidia_only = hardware();
        nvidia_only.gpus[0].name = "NVIDIA GeForce RTX 3060 Ti".to_owned();
        nvidia_only.gpus[0].pnp_device_id = "PCI\\VEN_10DE&DEV_2489".to_owned();
        let check = contained_probe_failure(
            Backend::Amf,
            Codec::Hevc,
            "hevc_amf",
            &nvidia_only,
            "timed out".to_owned(),
        );
        assert_eq!(check.status, EncoderStatus::UnverifiedNoHardware);
    }

    #[test]
    fn automatic_selection_honors_preference_and_explicit_fallback() -> Result<()> {
        let preferred_catalog = catalog(vec![
            check(Backend::Nvenc, Codec::H264, EncoderStatus::Verified),
            check(Backend::Qsv, Codec::H264, EncoderStatus::Verified),
            check(Backend::Software, Codec::H264, EncoderStatus::Verified),
        ]);
        let policy = EncoderPolicy {
            preferred_backend: Some(Backend::Qsv),
            preferred_gpu: Some(1),
            ..EncoderPolicy::default()
        };
        let selected = preferred_catalog.select(Codec::H264, Quality::Balanced, &policy)?;
        assert_eq!(selected.backend, Backend::Qsv);
        assert_eq!(selected.gpu, Some(1));
        assert_eq!(selected.ffmpeg, PathBuf::from("media/ffmpeg.exe"));

        let cpu_only = catalog(vec![
            check(Backend::Nvenc, Codec::H264, EncoderStatus::Unavailable),
            check(Backend::Software, Codec::H264, EncoderStatus::Verified),
        ]);
        let fallback =
            cpu_only.select(Codec::H264, Quality::Balanced, &EncoderPolicy::default())?;
        assert_eq!(fallback.backend, Backend::Software);
        assert!(fallback.used_software_fallback);
        assert!(fallback.notice.is_some());

        let strict = EncoderPolicy {
            allow_software_fallback: false,
            ..EncoderPolicy::default()
        };
        assert!(
            cpu_only
                .select(Codec::H264, Quality::Balanced, &strict)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn exact_encoder_is_strict_and_validated() {
        let catalog = catalog(vec![
            check(Backend::Nvenc, Codec::Hevc, EncoderStatus::Unavailable),
            check(Backend::Software, Codec::Hevc, EncoderStatus::Verified),
        ]);
        let policy = EncoderPolicy {
            exact_encoder: Some("hevc_nvenc".to_owned()),
            ..EncoderPolicy::default()
        };
        assert!(catalog.select(Codec::Hevc, Quality::High, &policy).is_err());

        let policy = EncoderPolicy {
            exact_encoder: Some("libx265".to_owned()),
            allow_software_fallback: false,
            ..EncoderPolicy::default()
        };
        let selected = catalog
            .select(Codec::Hevc, Quality::High, &policy)
            .expect("an explicitly selected verified CPU encoder is valid");
        assert_eq!(selected.encoder, "libx265");
        assert!(!selected.used_software_fallback);
    }

    #[test]
    fn driver_and_tool_changes_invalidate_cache() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let cache_path = folder.path().join("hardware.json");
        let probe = EncoderProbe::new("ffmpeg.exe", "ffprobe.exe", &cache_path);
        let original = hardware();
        let catalog = catalog(vec![check(
            Backend::Software,
            Codec::H264,
            EncoderStatus::Verified,
        )]);
        probe.write_cache(&EncoderCatalog {
            hardware: original.clone(),
            ..catalog
        })?;
        assert!(probe.load_cache(&original)?.is_some());

        let mut changed_driver = original.clone();
        changed_driver.gpus[0].driver_version = "2.0.0".to_owned();
        assert!(probe.load_cache(&changed_driver)?.is_none());

        let mut changed_tool = original;
        changed_tool.ffmpeg_binary_stamp = "9:10".to_owned();
        assert!(probe.load_cache(&changed_tool)?.is_none());
        Ok(())
    }

    #[test]
    fn gpu_set_and_failed_discovery_invalidate_cache() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let cache_path = folder.path().join("hardware.json");
        let probe = EncoderProbe::new("ffmpeg.exe", "ffprobe.exe", &cache_path);
        let original = hardware();
        let cached = catalog(vec![check(
            Backend::Software,
            Codec::H264,
            EncoderStatus::Verified,
        )]);
        probe.write_cache(&EncoderCatalog {
            hardware: original.clone(),
            ..cached
        })?;
        assert!(probe.load_cache(&original)?.is_some());

        // Replacing the adapter is a different name, PnP id and driver, and
        // each of those alone must invalidate the catalog.
        let mut renamed = original.clone();
        renamed.gpus[0].name = "AMD Radeon RX 9070".to_owned();
        assert!(probe.load_cache(&renamed)?.is_none());

        let mut different_pnp = original.clone();
        different_pnp.gpus[0].pnp_device_id = "PCI\\VEN_1002&DEV_7550".to_owned();
        assert!(probe.load_cache(&different_pnp)?.is_none());

        let mut added_adapter = original.clone();
        added_adapter.gpus.push(GpuIdentity {
            name: "AMD Radeon(TM) Graphics".to_owned(),
            driver_version: "32.0.32029.2010".to_owned(),
            pnp_device_id: "PCI\\VEN_1002&DEV_164E".to_owned(),
            compatibility: "Advanced Micro Devices, Inc.".to_owned(),
        });
        assert!(probe.load_cache(&added_adapter)?.is_none());

        // A catalog written while discovery was failing cannot identify its
        // adapter and must never be reused, even if the error text matches.
        let mut failed_discovery = original.clone();
        failed_discovery.gpus.clear();
        failed_discovery.discovery_error = Some("GPU discovery failed: timeout".to_owned());
        let cached = catalog(vec![check(
            Backend::Software,
            Codec::H264,
            EncoderStatus::Verified,
        )]);
        probe.write_cache(&EncoderCatalog {
            hardware: failed_discovery.clone(),
            ..cached
        })?;
        assert!(probe.load_cache(&failed_discovery)?.is_none());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn bounded_process_enforces_timeout_and_cancellation() {
        let mut command = media_command("powershell.exe");
        command.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 5",
        ]);
        let error = run_bounded(command, Duration::from_millis(100), &AtomicBool::new(false))
            .expect_err("the sleeping process must time out");
        assert!(error.to_string().contains("timed out"));

        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let setter = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            setter.store(true, Ordering::Release);
        });
        let mut command = media_command("powershell.exe");
        command.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 5",
        ]);
        let error = run_bounded(command, Duration::from_secs(5), cancel.as_ref())
            .expect_err("the sleeping process must be canceled");
        assert!(error.to_string().contains("cancelled"));
    }

    /// Real integration test. Run with:
    /// `NOISETOGGLE_FFMPEG=<ffmpeg> NOISETOGGLE_FFPROBE=<ffprobe>` and
    /// `--ignored staged_ffmpeg_hardware_probe`.
    #[test]
    #[ignore = "requires a staged FFmpeg/FFprobe pair and access to the current GPU"]
    fn staged_ffmpeg_hardware_probe() -> Result<()> {
        use std::env;

        let ffmpeg: PathBuf = env::var_os("NOISETOGGLE_FFMPEG")
            .context("set NOISETOGGLE_FFMPEG to the staged ffmpeg executable")?
            .into();
        let ffprobe: PathBuf = env::var_os("NOISETOGGLE_FFPROBE")
            .context("set NOISETOGGLE_FFPROBE to the staged ffprobe executable")?
            .into();
        let folder = tempfile::tempdir()?;
        let probe = EncoderProbe::new(&ffmpeg, &ffprobe, folder.path().join("cache.json"))
            .with_timeout(Duration::from_secs(15));
        let first = probe.probe(&AtomicBool::new(false))?;
        for codec in Codec::ALL {
            assert_eq!(
                first.status(Backend::Software, codec),
                Some(EncoderStatus::Verified),
                "software {} probe failed: {:?}",
                codec.display_name(),
                first.check(Backend::Software, codec)
            );
        }
        assert_eq!(first.source, CatalogSource::Probe);

        let cached = probe.load_or_probe(&AtomicBool::new(false))?;
        assert_eq!(cached.source, CatalogSource::Cache);
        assert_eq!(cached.hardware, first.hardware);

        let rtx_3060_ti = first
            .hardware
            .gpus
            .iter()
            .any(|gpu| gpu.name.contains("RTX 3060 Ti"));
        if rtx_3060_ti {
            assert_eq!(
                first.status(Backend::Nvenc, Codec::H264),
                Some(EncoderStatus::Verified)
            );
            assert_eq!(
                first.status(Backend::Nvenc, Codec::Hevc),
                Some(EncoderStatus::Verified)
            );
            assert_ne!(
                first.status(Backend::Nvenc, Codec::Av1),
                Some(EncoderStatus::Verified),
                "Ampere RTX 3060 Ti must not report AV1 NVENC as verified"
            );
            let selected = cached.select(
                Codec::H264,
                Quality::Balanced,
                &EncoderPolicy {
                    preferred_gpu: Some(0),
                    ..EncoderPolicy::default()
                },
            )?;
            assert_eq!(selected.backend, Backend::Nvenc);
            assert_eq!(selected.gpu, Some(0));
            assert_eq!(selected.ffmpeg, PathBuf::from(&ffmpeg));
        }

        let rx_9070 = first
            .hardware
            .gpus
            .iter()
            .any(|gpu| gpu.name.contains("Radeon RX 9070"));
        if rx_9070 {
            // Verified physically on RDNA4 (Radeon RX 9070, driver
            // 32.0.32029.2010): H.264, HEVC and AV1 AMF all encode from the
            // shipped gyan FFmpeg build through the driver-provided amfrt64.dll.
            for codec in Codec::ALL {
                assert_eq!(
                    first.status(Backend::Amf, codec),
                    Some(EncoderStatus::Verified),
                    "AMD AMF {} probe failed: {:?}",
                    codec.display_name(),
                    first.check(Backend::Amf, codec)
                );
            }
        }

        for backend in [Backend::Amf, Backend::Qsv] {
            if !first.hardware.vendor_present(backend) {
                for codec in Codec::ALL {
                    assert_eq!(
                        first.status(backend, codec),
                        Some(EncoderStatus::UnverifiedNoHardware),
                        "{} {} must remain explicitly unverified without its vendor adapter",
                        backend.display_name(),
                        codec.display_name()
                    );
                }
            }
        }
        Ok(())
    }

    /// Proves on real hardware that a catalog left behind by a previous GPU is
    /// rejected and replaced, even when the FFmpeg build is identical.
    /// `NOISETOGGLE_FFMPEG=<ffmpeg> NOISETOGGLE_FFPROBE=<ffprobe>` and
    /// `--ignored staged_stale_gpu_cache_is_reprobed`.
    #[test]
    #[ignore = "requires a staged FFmpeg/FFprobe pair and access to the current GPU"]
    fn staged_stale_gpu_cache_is_reprobed() -> Result<()> {
        use std::env;

        let ffmpeg: PathBuf = env::var_os("NOISETOGGLE_FFMPEG")
            .context("set NOISETOGGLE_FFMPEG to the staged ffmpeg executable")?
            .into();
        let ffprobe: PathBuf = env::var_os("NOISETOGGLE_FFPROBE")
            .context("set NOISETOGGLE_FFPROBE to the staged ffprobe executable")?
            .into();
        let folder = tempfile::tempdir()?;
        let cache_path = folder.path().join("encoder-capabilities.json");
        let probe =
            EncoderProbe::new(&ffmpeg, &ffprobe, &cache_path).with_timeout(Duration::from_secs(20));
        let cancel = AtomicBool::new(false);

        // Same FFmpeg build, different adapter: the only difference from the
        // machine's real fingerprint is the GPU set, so acceptance would mean
        // the cache key ignores the adapter.
        let mut stale = probe.driver_fingerprint(&cancel)?;
        stale.gpus = vec![GpuIdentity {
            name: "NVIDIA GeForce RTX 3060 Ti".to_owned(),
            driver_version: "32.0.16.2114".to_owned(),
            pnp_device_id: "PCI\\VEN_10DE&DEV_2489&SUBSYS_88291043&REV_A1\\4&2BA2BF07&0&0008"
                .to_owned(),
            compatibility: "NVIDIA".to_owned(),
        }];
        probe.write_cache(&EncoderCatalog {
            ffmpeg: ffmpeg.clone(),
            ffprobe: ffprobe.clone(),
            hardware: stale.clone(),
            checks: vec![check(Backend::Nvenc, Codec::H264, EncoderStatus::Verified)],
            probed_at_unix_secs: 1,
            source: CatalogSource::Probe,
        })?;

        let fresh = probe.load_or_probe(&cancel)?;
        assert_eq!(
            fresh.source,
            CatalogSource::Probe,
            "a cache for another GPU must be re-probed"
        );
        assert_ne!(fresh.hardware.gpus, stale.gpus);
        assert!(
            !fresh.hardware.gpus.is_empty(),
            "the live fingerprint should discover the installed adapter"
        );
        // The successful probe replaced the stale file.
        let reloaded = probe.load_or_probe(&cancel)?;
        assert_eq!(reloaded.source, CatalogSource::Cache);
        assert_eq!(reloaded.hardware, fresh.hardware);
        Ok(())
    }
}
