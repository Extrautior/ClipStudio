//! FireShare upload-token API support.
//!
//! Upload authentication is always sent to the configured API origin. Upload
//! receipts describe files the server accepted, while [`ExistingMedia`] is the
//! only type that carries a link. A caller should treat an accepted upload as
//! processing until [`FireshareClient::exists`] returns a verified link.

use std::{
    fmt,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    num::NonZeroU32,
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use reqwest::{
    Method, StatusCode, Url,
    blocking::{
        self,
        multipart::{Form, Part},
    },
    header::{AUTHORIZATION, HeaderValue, RETRY_AFTER},
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use serde_json::Value;
use xxhash_rust::xxh3::Xxh3;

/// FireShare hashes at most the first 16 MiB for a media identity.
pub const MEDIA_IDENTITY_BYTES: u64 = 16 * 1024 * 1024;
/// FireShare's documented maximum number of chunks for one upload.
pub const MAX_CHUNKS: u32 = 20_000;
/// A conservative default for reverse proxies and the built-in upload UI.
pub const DEFAULT_CHUNK_BYTES: u64 = 8 * 1024 * 1024;

const MAX_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TOKEN_BYTES: usize = 512;
const MAX_CREDENTIAL_TARGET_UTF16: usize = 1_024;
const CREDENTIAL_TARGET_PREFIX: &str = "NoiseToggle/ClipStudio/FireShare";

/// The media kind determines which FireShare identity and existence fields apply.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Video,
    Image,
}

impl MediaKind {
    fn from_path(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        match extension.as_str() {
            "mp4" | "m4v" | "mov" | "webm" => Some(Self::Video),
            "jpg" | "jpeg" | "png" | "webp" | "gif" => Some(Self::Image),
            _ => None,
        }
    }

    fn identity_field(self) -> &'static str {
        match self {
            Self::Video => "video_id",
            Self::Image => "image_id",
        }
    }

    fn route_segment(self) -> &'static str {
        match self {
            Self::Video => "w",
            Self::Image => "i",
        }
    }
}

impl fmt::Display for MediaKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Video => "video",
            Self::Image => "image",
        })
    }
}

/// The 32-character, lowercase XXH3-128 identity used by FireShare.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct MediaHash(String);

impl MediaHash {
    pub fn new(value: impl Into<String>) -> Result<Self, FireshareError> {
        let value = value.into();
        if value.len() != 32
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err(FireshareError::InvalidInput(
                "A FireShare media identity must be 32 lowercase hexadecimal characters".into(),
            ));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for MediaHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for MediaHash {
    type Err = FireshareError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}

impl Serialize for MediaHash {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for MediaHash {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

/// Computes FireShare's identity exactly: XXH3-128 over the first 16 MiB.
///
/// The same rule is used by FireShare's video and image identities. Formatting
/// the high 64 bits first matches Python xxhash's 32-character hex digest.
pub fn media_identity(path: &Path) -> io::Result<MediaHash> {
    let mut source = File::open(path)?.take(MEDIA_IDENTITY_BYTES);
    let mut hasher = Xxh3::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = source.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    MediaHash::new(format!("{:032x}", hasher.digest128()))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// A validated HTTPS FireShare API origin, optionally with a deployment path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerAddress(Url);

impl ServerAddress {
    pub fn parse(value: impl AsRef<str>) -> Result<Self, FireshareError> {
        let mut url = Url::parse(value.as_ref()).map_err(|error| {
            FireshareError::InvalidInput(format!("Invalid FireShare server URL: {error}"))
        })?;
        if url.scheme() != "https" {
            return Err(FireshareError::InvalidInput(
                "FireShare must use HTTPS so upload tokens are protected in transit".into(),
            ));
        }
        if url.host_str().is_none() {
            return Err(FireshareError::InvalidInput(
                "The FireShare server URL needs a host".into(),
            ));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(FireshareError::InvalidInput(
                "The FireShare server URL must not contain user information".into(),
            ));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(FireshareError::InvalidInput(
                "The FireShare server URL must not contain a query or fragment".into(),
            ));
        }
        let path = url.path().trim_end_matches('/').to_owned();
        url.set_path(&path);
        Ok(Self(url))
    }

    pub fn as_url(&self) -> &Url {
        &self.0
    }

    pub fn origin(&self) -> String {
        self.0.origin().ascii_serialization()
    }

    fn with_fixed_path(&self, suffix: &str) -> Url {
        let mut url = self.0.clone();
        let base = url.path().trim_end_matches('/');
        url.set_path(&format!("{base}{suffix}"));
        url
    }

    fn with_relative_path(&self, relative: &str) -> Result<Url, FireshareError> {
        let relative = relative.trim();
        if relative.starts_with('/') {
            let mut url = self.0.clone();
            let base = url.path().trim_end_matches('/');
            url.set_path(&format!("{base}{relative}"));
            url.set_query(None);
            url.set_fragment(None);
            Ok(url)
        } else {
            let mut url = self.0.clone();
            let mut path = url.path().trim_end_matches('/').to_owned();
            path.push('/');
            path.push_str(relative.trim_start_matches('/'));
            url.set_path(&path);
            url.set_query(None);
            url.set_fragment(None);
            Ok(url)
        }
    }
}

impl FromStr for ServerAddress {
    type Err = FireshareError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// A bearer token that never reveals itself through Debug formatting.
#[derive(Clone)]
pub struct UploadToken(String);

impl UploadToken {
    pub fn new(secret: impl Into<String>) -> Result<Self, FireshareError> {
        let secret = secret.into();
        if secret.is_empty() || secret.len() > MAX_TOKEN_BYTES {
            return Err(FireshareError::InvalidInput(
                "The FireShare upload token has an invalid length".into(),
            ));
        }
        if !secret.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(FireshareError::InvalidInput(
                "The FireShare upload token contains whitespace or control characters".into(),
            ));
        }
        Ok(Self(secret))
    }

    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for UploadToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("UploadToken([REDACTED])")
    }
}

/// Errors from the Windows credential vault. Secret material is never formatted.
#[derive(Debug)]
pub enum CredentialError {
    Unsupported,
    InvalidTarget(String),
    Storage(String),
    InvalidData(String),
}

impl fmt::Display for CredentialError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => {
                formatter.write_str("Secure FireShare token storage is available on Windows only")
            }
            Self::InvalidTarget(detail) => write!(formatter, "Invalid credential target: {detail}"),
            Self::Storage(detail) => {
                write!(formatter, "Windows Credential Manager error: {detail}")
            }
            Self::InvalidData(detail) => write!(formatter, "Invalid stored credential: {detail}"),
        }
    }
}

impl std::error::Error for CredentialError {}

/// Stores one token per HTTPS deployment in Windows Credential Manager.
///
/// The production constructor uses the default namespace. Isolated profiles
/// must use [`UploadTokenStore::for_server_with_profile`] with a distinct
/// profile so a disposable data directory cannot read a resident token.
#[derive(Clone, Debug)]
pub struct UploadTokenStore {
    target: String,
}

impl UploadTokenStore {
    pub fn for_server(server: &ServerAddress) -> Self {
        Self::for_server_with_profile(server, None)
            .expect("the default credential profile is valid")
    }

    /// Creates a credential scope for one complete deployment and an optional
    /// profile. `None` is the production namespace and preserves the legacy
    /// root-deployment target. Isolated `--data-dir` runs should provide a
    /// stable profile derived from that data directory.
    pub fn for_server_with_profile(
        server: &ServerAddress,
        profile: Option<&str>,
    ) -> Result<Self, CredentialError> {
        let host = server.as_url().host_str().unwrap_or("unknown");
        let port = server.as_url().port_or_known_default().unwrap_or(443);
        let path = server.as_url().path().trim_end_matches('/');
        let deployment = if path.is_empty() {
            format!("{host}:{port}")
        } else {
            format!("{host}:{port}{path}")
        };
        let target = match profile {
            None => format!("{CREDENTIAL_TARGET_PREFIX}/{deployment}"),
            Some(profile) => {
                let profile = profile.trim();
                if profile.is_empty() || profile.len() > 128 {
                    return Err(CredentialError::InvalidTarget(
                        "profiles must contain 1 to 128 bytes".into(),
                    ));
                }
                if profile.chars().any(char::is_control) {
                    return Err(CredentialError::InvalidTarget(
                        "profiles must not contain control characters".into(),
                    ));
                }
                let encoded_profile = profile
                    .as_bytes()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>();
                format!("{CREDENTIAL_TARGET_PREFIX}/profile/{encoded_profile}/{deployment}")
            }
        };
        if target.encode_utf16().count() > MAX_CREDENTIAL_TARGET_UTF16 {
            return Err(CredentialError::InvalidTarget(
                "the complete credential target is too long".into(),
            ));
        }
        Ok(Self { target })
    }

    #[cfg(windows)]
    pub fn save(&self, token: &UploadToken) -> Result<(), CredentialError> {
        windows_credentials::write(&self.target, token.expose().as_bytes())
    }

    #[cfg(not(windows))]
    pub fn save(&self, _token: &UploadToken) -> Result<(), CredentialError> {
        Err(CredentialError::Unsupported)
    }

    #[cfg(windows)]
    pub fn load(&self) -> Result<Option<UploadToken>, CredentialError> {
        let Some(bytes) = windows_credentials::read(&self.target)? else {
            return Ok(None);
        };
        let secret = String::from_utf8(bytes).map_err(|_| {
            CredentialError::InvalidData("the stored token is not valid UTF-8".into())
        })?;
        UploadToken::new(secret)
            .map(Some)
            .map_err(|error| CredentialError::InvalidData(error.to_string()))
    }

    #[cfg(not(windows))]
    pub fn load(&self) -> Result<Option<UploadToken>, CredentialError> {
        Err(CredentialError::Unsupported)
    }

    #[cfg(windows)]
    pub fn delete(&self) -> Result<(), CredentialError> {
        windows_credentials::delete(&self.target)
    }

    #[cfg(not(windows))]
    pub fn delete(&self) -> Result<(), CredentialError> {
        Err(CredentialError::Unsupported)
    }
}

#[cfg(windows)]
mod windows_credentials {
    use std::{ffi::c_void, ptr};

    use windows::{
        Win32::Security::Credentials::{
            CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree,
            CredReadW, CredWriteW,
        },
        core::{PCWSTR, PWSTR},
    };

    use super::{
        CREDENTIAL_TARGET_PREFIX, CredentialError, MAX_CREDENTIAL_TARGET_UTF16, MAX_TOKEN_BYTES,
    };

    const ERROR_NOT_FOUND_HRESULT: i32 = 0x8007_0490_u32 as i32;

    pub(super) fn write(target: &str, secret: &[u8]) -> Result<(), CredentialError> {
        if secret.is_empty() || secret.len() > MAX_TOKEN_BYTES {
            return Err(CredentialError::InvalidData(
                "the upload token has an invalid length".into(),
            ));
        }
        let mut target_wide = wide_target(target)?;
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(target_wide.as_mut_ptr()),
            CredentialBlobSize: secret.len() as u32,
            CredentialBlob: secret.as_ptr().cast_mut(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..Default::default()
        };
        unsafe { CredWriteW(&credential, 0) }
            .map_err(|error| CredentialError::Storage(error.to_string()))
    }

    pub(super) fn read(target: &str) -> Result<Option<Vec<u8>>, CredentialError> {
        let target_wide = wide_target(target)?;
        let mut pointer = ptr::null_mut::<CREDENTIALW>();
        if let Err(error) = unsafe {
            CredReadW(
                PCWSTR(target_wide.as_ptr()),
                CRED_TYPE_GENERIC,
                None,
                &mut pointer,
            )
        } {
            if error.code().0 == ERROR_NOT_FOUND_HRESULT {
                return Ok(None);
            }
            return Err(CredentialError::Storage(error.to_string()));
        }
        if pointer.is_null() {
            return Err(CredentialError::Storage(
                "Credential Manager returned an empty credential".into(),
            ));
        }
        let _credential_memory = CredentialMemory(pointer);
        let credential = unsafe { &*pointer };
        let size = credential.CredentialBlobSize as usize;
        if size == 0 || size > MAX_TOKEN_BYTES || (size > 0 && credential.CredentialBlob.is_null())
        {
            return Err(CredentialError::InvalidData(
                "the stored credential has an invalid size".into(),
            ));
        }
        let bytes = unsafe { std::slice::from_raw_parts(credential.CredentialBlob, size).to_vec() };
        Ok(Some(bytes))
    }

    pub(super) fn delete(target: &str) -> Result<(), CredentialError> {
        let target_wide = wide_target(target)?;
        if let Err(error) =
            unsafe { CredDeleteW(PCWSTR(target_wide.as_ptr()), CRED_TYPE_GENERIC, None) }
        {
            if error.code().0 == ERROR_NOT_FOUND_HRESULT {
                return Ok(());
            }
            return Err(CredentialError::Storage(error.to_string()));
        }
        Ok(())
    }

    fn wide_target(target: &str) -> Result<Vec<u16>, CredentialError> {
        if target.is_empty() || !target.starts_with(CREDENTIAL_TARGET_PREFIX) {
            return Err(CredentialError::InvalidTarget(
                "credential targets must use the NoiseToggle Clip Studio namespace".into(),
            ));
        }
        let wide: Vec<u16> = target.encode_utf16().collect();
        if wide.is_empty() || wide.len() >= MAX_CREDENTIAL_TARGET_UTF16 || wide.contains(&0) {
            return Err(CredentialError::InvalidTarget(
                "the credential target has an invalid length or NUL character".into(),
            ));
        }
        let mut terminated = wide;
        terminated.push(0);
        Ok(terminated)
    }

    struct CredentialMemory(*mut CREDENTIALW);

    impl Drop for CredentialMemory {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CredFree(self.0.cast::<c_void>()) };
            }
        }
    }
}

/// Connection and transfer limits for the blocking HTTP client.
#[derive(Clone, Debug)]
pub struct ClientConfig {
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(15),
            request_timeout: Duration::from_secs(30 * 60),
        }
    }
}

/// Errors from API setup, transport, or a server response.
#[derive(Debug)]
pub enum FireshareError {
    InvalidInput(String),
    Configuration(String),
    Io(io::Error),
    Transport(reqwest::Error),
    RedirectRejected {
        status: u16,
    },
    Unauthorized {
        retry_after: Option<Duration>,
    },
    RateLimited {
        retry_after: Option<Duration>,
    },
    PayloadTooLarge {
        retry_after: Option<Duration>,
    },
    Http {
        status: u16,
        code: Option<String>,
        message: Option<String>,
        retry_after: Option<Duration>,
    },
    InvalidResponse {
        status: Option<u16>,
        detail: String,
    },
    ChunkSetLost {
        expected_at_least: u32,
        received: Option<u32>,
        reason: String,
    },
    /// The caller asked to stop while the request body was in flight.
    Cancelled,
}

impl FireshareError {
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::RedirectRejected { status } | Self::Http { status, .. } => Some(*status),
            Self::Unauthorized { .. } => Some(401),
            Self::RateLimited { .. } => Some(429),
            Self::PayloadTooLarge { .. } => Some(413),
            Self::InvalidResponse { status, .. } => *status,
            _ => None,
        }
    }

    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Unauthorized { retry_after }
            | Self::RateLimited { retry_after }
            | Self::PayloadTooLarge { retry_after }
            | Self::Http { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Transport(_) | Self::RateLimited { .. } => true,
            Self::Http { status, .. } => (500..=599).contains(status),
            _ => false,
        }
    }
}

impl fmt::Display for FireshareError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(detail) => write!(formatter, "Invalid FireShare input: {detail}"),
            Self::Configuration(detail) => {
                write!(formatter, "FireShare client setup failed: {detail}")
            }
            Self::Io(error) => write!(formatter, "FireShare file operation failed: {error}"),
            Self::Transport(error) => write!(formatter, "FireShare request failed: {error}"),
            Self::RedirectRejected { status } => write!(
                formatter,
                "FireShare returned HTTP {status}; redirects are refused to protect the upload token",
            ),
            Self::Unauthorized { .. } => {
                formatter.write_str("FireShare rejected the upload token (HTTP 401)")
            }
            Self::RateLimited { retry_after } => {
                write!(
                    formatter,
                    "FireShare rate limit reached (HTTP 429){}",
                    format_retry(*retry_after)
                )
            }
            Self::PayloadTooLarge { .. } => {
                formatter.write_str("The server rejected the upload as too large (HTTP 413)")
            }
            Self::Http {
                status,
                code,
                message,
                retry_after,
            } => {
                write!(formatter, "FireShare returned HTTP {status}")?;
                if let Some(code) = code {
                    write!(formatter, " ({code})")?;
                }
                if let Some(message) = message {
                    write!(formatter, ": {message}")?;
                }
                write!(formatter, "{}", format_retry(*retry_after))
            }
            Self::InvalidResponse { status, detail } => {
                if let Some(status) = status {
                    write!(
                        formatter,
                        "Invalid FireShare response (HTTP {status}): {detail}"
                    )
                } else {
                    write!(formatter, "Invalid FireShare response: {detail}")
                }
            }
            Self::ChunkSetLost {
                expected_at_least,
                received,
                reason,
            } => {
                write!(
                    formatter,
                    "FireShare lost the chunk set at part {expected_at_least}"
                )?;
                if let Some(received) = received {
                    write!(formatter, " (server holds {received})")?;
                }
                write!(formatter, ": {reason}")
            }
            Self::Cancelled => formatter.write_str("The upload was cancelled"),
        }
    }
}

impl std::error::Error for FireshareError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Transport(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for FireshareError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

fn format_retry(retry_after: Option<Duration>) -> String {
    retry_after.map_or_else(String::new, |duration| {
        format!("; retry after {} seconds", duration.as_secs())
    })
}

/// Public UI configuration returned by `GET /api/config`.
///
/// Deployments expose the UI settings either at the top level or below the
/// nested `ui_config` object. Both shapes are accepted so canonical share links
/// work across server releases.
#[derive(Clone, Debug, Default, Serialize)]
pub struct SiteConfig {
    pub shareable_link_domain: String,
    pub transcoding_enabled: bool,
    pub upload_limit_mb: Option<u64>,
}

#[derive(Default, Deserialize)]
struct SiteConfigWire {
    #[serde(default)]
    ui_config: Option<UiConfigWire>,
    #[serde(default)]
    shareable_link_domain: Option<String>,
    #[serde(default)]
    transcoding_enabled: Option<bool>,
    #[serde(default)]
    upload_limit_mb: Option<u64>,
}

#[derive(Default, Deserialize)]
struct UiConfigWire {
    #[serde(default)]
    shareable_link_domain: Option<String>,
    #[serde(default)]
    transcoding_enabled: Option<bool>,
}

impl<'de> Deserialize<'de> for SiteConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = SiteConfigWire::deserialize(deserializer)?;
        let nested = wire.ui_config.unwrap_or_default();
        let shareable_link_domain = nested
            .shareable_link_domain
            .filter(|value| !value.trim().is_empty())
            .or(wire.shareable_link_domain)
            .unwrap_or_default();
        Ok(Self {
            shareable_link_domain,
            transcoding_enabled: nested.transcoding_enabled.unwrap_or(false)
                || wire.transcoding_enabled.unwrap_or(false),
            upload_limit_mb: wire.upload_limit_mb,
        })
    }
}

impl SiteConfig {
    fn share_origin(&self, api: &ServerAddress) -> ServerAddress {
        let configured = self.shareable_link_domain.trim();
        if configured.is_empty() {
            return api.clone();
        }
        let value = if configured.contains("://") {
            configured.to_owned()
        } else {
            format!("https://{configured}")
        };
        ServerAddress::parse(value).unwrap_or_else(|_| api.clone())
    }
}

/// Successful token validation from `GET /api/upload/token`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TokenStatus {
    pub ok: bool,
    pub username: String,
    #[serde(default)]
    pub default_folder: Option<String>,
    #[serde(default)]
    pub images_enabled: bool,
    #[serde(default)]
    pub supported_video_types: Vec<String>,
    #[serde(default)]
    pub supported_image_types: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct UploadFolders {
    #[serde(default)]
    pub video: Vec<String>,
    #[serde(default)]
    pub image: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UploadGame {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub steamgriddb_id: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UploadTag {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub color: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct FolderRule {
    pub folder: String,
    pub game_id: u64,
    pub game: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct FolderRules {
    #[serde(default)]
    pub video: Vec<FolderRule>,
    #[serde(default)]
    pub image: Vec<FolderRule>,
}

/// Server-provided choices from `GET /api/upload/token/options`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UploadOptions {
    #[serde(default)]
    pub default_folder: Option<String>,
    #[serde(default)]
    pub folders: UploadFolders,
    #[serde(default)]
    pub folder_rules: FolderRules,
    #[serde(default)]
    pub games: Vec<UploadGame>,
    /// `None` means this older server does not provide a tag listing.
    #[serde(default)]
    pub tags: Option<Vec<UploadTag>>,
}

/// Optional metadata sent with a single upload and every chunk.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct UploadMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tag_ids: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified_ms: Option<u64>,
}

impl UploadMetadata {
    fn fields(&self) -> Vec<(&'static str, String)> {
        let mut fields = Vec::new();
        push_optional(&mut fields, "title", self.title.as_deref());
        push_optional(&mut fields, "folder", self.folder.as_deref());
        if let Some(game_id) = self.game_id {
            fields.push(("game_id", game_id.to_string()));
        }
        push_optional(&mut fields, "game", self.game.as_deref());
        if !self.tag_ids.is_empty() {
            fields.push((
                "tag_ids",
                self.tag_ids
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            ));
        }
        if let Some(last_modified_ms) = self.last_modified_ms {
            fields.push(("lastModified", last_modified_ms.to_string()));
        }
        fields
    }

    fn into_form(self, mut form: Form) -> Form {
        for (name, value) in self.fields() {
            form = form.text(name, value);
        }
        form
    }
}

fn push_optional(
    fields: &mut Vec<(&'static str, String)>,
    name: &'static str,
    value: Option<&str>,
) {
    if let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) {
        fields.push((name, value.to_owned()));
    }
}

/// A server `200` upload that is stored but still being scanned.
#[derive(Clone, Debug)]
pub struct AcceptedUpload {
    pub media_type: MediaKind,
    pub filename: String,
    pub folder: Option<String>,
    pub identity: MediaHash,
}

/// A verified media row with the URL supplied by the server.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExistingMedia {
    pub media_type: MediaKind,
    pub media_id: MediaHash,
    pub title: String,
    pub relative_url: String,
    pub share_url: Url,
}

/// Availability distinguishes a missing row from a verified, usable link.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MediaAvailability {
    Absent,
    /// The database row and backing file exist. Metadata or posters may still finish.
    Ready(ExistingMedia),
}

/// A single upload finishes as either processing or an existing verified item.
#[derive(Clone, Debug)]
pub enum UploadOutcome {
    Accepted(AcceptedUpload),
    AlreadyExists(ExistingMedia),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChunkProgress {
    pub received: u32,
    pub total: u32,
}

/// The first chunk can return progress; the completed request returns a full receipt.
#[derive(Clone, Debug)]
pub enum ChunkOutcome {
    Partial(ChunkProgress),
    Completed(UploadOutcome),
}

/// Deterministic plan for bounded, sequential chunks of one file.
#[derive(Clone, Debug)]
pub struct ChunkPlan {
    path: PathBuf,
    file_name: String,
    file_size: u64,
    media_type: MediaKind,
    chunk_size: u64,
    total_chunks: NonZeroU32,
    check_sum: String,
}

impl ChunkPlan {
    pub fn new(
        path: impl Into<PathBuf>,
        chunk_size: u64,
        check_sum: impl Into<String>,
    ) -> Result<Self, FireshareError> {
        if chunk_size == 0 {
            return Err(FireshareError::InvalidInput(
                "Chunk size must be positive".into(),
            ));
        }
        let path = path.into();
        let metadata = std::fs::metadata(&path)?;
        if !metadata.is_file() || metadata.len() == 0 {
            return Err(FireshareError::InvalidInput(
                "A chunked upload needs a non-empty regular file".into(),
            ));
        }
        let check_sum = check_sum.into();
        if check_sum.is_empty()
            || !check_sum
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        {
            return Err(FireshareError::InvalidInput(
                "checkSum must contain only A-Z, a-z, 0-9, underscore, or hyphen".into(),
            ));
        }
        let file_size = metadata.len();
        let total = file_size.div_ceil(chunk_size);
        if total > u64::from(MAX_CHUNKS) {
            return Err(FireshareError::InvalidInput(format!(
                "The configured chunk size needs {total} parts; FireShare accepts at most {MAX_CHUNKS}"
            )));
        }
        let total_chunks = u32::try_from(total)
            .ok()
            .and_then(NonZeroU32::new)
            .ok_or_else(|| FireshareError::InvalidInput("Invalid chunk count".into()))?;
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                FireshareError::InvalidInput("The upload filename must be valid Unicode".into())
            })?
            .to_owned();
        let media_type = MediaKind::from_path(&path).ok_or_else(|| {
            FireshareError::InvalidInput(
                "The chunked upload has no FireShare-supported media extension".into(),
            )
        })?;
        Ok(Self {
            path,
            file_name,
            file_size,
            media_type,
            chunk_size,
            total_chunks,
            check_sum,
        })
    }

    pub fn file_name(&self) -> &str {
        &self.file_name
    }
    pub fn file_size(&self) -> u64 {
        self.file_size
    }
    pub fn media_type(&self) -> MediaKind {
        self.media_type
    }
    pub fn chunk_size(&self) -> u64 {
        self.chunk_size
    }
    pub fn total_chunks(&self) -> u32 {
        self.total_chunks.get()
    }
    pub fn check_sum(&self) -> &str {
        &self.check_sum
    }
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn part_len(&self, part: u32) -> Result<usize, FireshareError> {
        if part == 0 || part > self.total_chunks() {
            return Err(FireshareError::InvalidInput(format!(
                "Chunk part {part} is outside 1..={}",
                self.total_chunks()
            )));
        }
        let offset = u64::from(part - 1)
            .checked_mul(self.chunk_size)
            .ok_or_else(|| FireshareError::InvalidInput("Chunk offset overflow".into()))?;
        let remaining = self.file_size.saturating_sub(offset);
        usize::try_from(remaining.min(self.chunk_size))
            .map_err(|_| FireshareError::InvalidInput("Chunk does not fit in memory".into()))
    }

    /// Reads one part after checking the file has not changed size since planning.
    pub fn read_part(&self, part: u32) -> Result<Vec<u8>, FireshareError> {
        let length = self.part_len(part)?;
        let mut file = File::open(&self.path)?;
        if file.metadata()?.len() != self.file_size {
            return Err(FireshareError::InvalidInput(
                "The upload file changed after the chunk plan was created".into(),
            ));
        }
        let offset = u64::from(part - 1) * self.chunk_size;
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = vec![0_u8; length];
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    }
}

/// Blocking FireShare upload-token client.
pub struct FireshareClient {
    server: ServerAddress,
    token: UploadToken,
    http: blocking::Client,
    site_config: OnceLock<SiteConfig>,
}

impl fmt::Debug for FireshareClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FireshareClient")
            .field("server", &self.server)
            .field("token", &self.token)
            .finish_non_exhaustive()
    }
}

impl FireshareClient {
    pub fn new(server: ServerAddress, token: UploadToken) -> Result<Self, FireshareError> {
        Self::with_config(server, token, ClientConfig::default())
    }

    pub fn from_url(server: impl AsRef<str>, token: UploadToken) -> Result<Self, FireshareError> {
        Self::new(ServerAddress::parse(server)?, token)
    }

    pub fn with_config(
        server: ServerAddress,
        token: UploadToken,
        config: ClientConfig,
    ) -> Result<Self, FireshareError> {
        let http = blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .https_only(true)
            .connect_timeout(config.connect_timeout)
            .timeout(config.request_timeout)
            .user_agent(concat!("NoiseToggleClipStudio/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| FireshareError::Configuration(error.to_string()))?;
        Ok(Self {
            server,
            token,
            http,
            site_config: OnceLock::new(),
        })
    }

    /// Plain-HTTP client for an in-process test server only. Never compiled
    /// into a shipping binary.
    #[cfg(test)]
    pub(crate) fn for_local_testing(origin: &str, token: UploadToken) -> Self {
        let url = Url::parse(origin).expect("valid test origin");
        let http = blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .https_only(false)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            .build()
            .expect("build test HTTP client");
        Self {
            server: ServerAddress(url),
            token,
            http,
            site_config: OnceLock::new(),
        }
    }

    pub fn server(&self) -> &ServerAddress {
        &self.server
    }

    pub fn credential_store(&self) -> UploadTokenStore {
        UploadTokenStore::for_server(&self.server)
    }

    /// Validates the bearer token without uploading anything.
    pub fn token_status(&self) -> Result<TokenStatus, FireshareError> {
        let url = self.server.with_fixed_path("/api/upload/token");
        let body = self.execute_auth(Method::GET, url, "token check")?;
        body.require_status(StatusCode::OK, "token check")?;
        let status: TokenStatus = body.json("token check")?;
        if !status.ok {
            return Err(FireshareError::InvalidResponse {
                status: Some(200),
                detail: "token check did not report ok=true".into(),
            });
        }
        Ok(status)
    }

    /// Reads real folders, games, and tags offered to this token.
    pub fn upload_options(&self) -> Result<UploadOptions, FireshareError> {
        let url = self.server.with_fixed_path("/api/upload/token/options");
        let body = self.execute_auth(Method::GET, url, "upload options")?;
        body.require_status(StatusCode::OK, "upload options")?;
        body.json("upload options")
    }

    /// Reads the public UI configuration without sending authentication.
    pub fn site_config(&self) -> Result<SiteConfig, FireshareError> {
        let url = self.server.with_fixed_path("/api/config");
        let response = self
            .http
            .get(url)
            .send()
            .map_err(FireshareError::Transport)?;
        let body = read_response(response, "site configuration")?;
        body.require_status(StatusCode::OK, "site configuration")?;
        body.json("site configuration")
    }

    /// Checks whether a finished, on-disk media row already exists.
    pub fn exists(
        &self,
        media_type: MediaKind,
        identity: &MediaHash,
    ) -> Result<MediaAvailability, FireshareError> {
        let mut url = self.server.with_fixed_path("/api/upload/token/exists");
        url.query_pairs_mut()
            .append_pair(media_type.identity_field(), identity.as_str());
        let body = self.execute_auth(Method::GET, url, "media existence check")?;
        body.require_status(StatusCode::OK, "media existence check")?;
        let value: Value = body.json("media existence check")?;
        let exists = value
            .get("exists")
            .and_then(Value::as_bool)
            .ok_or_else(|| FireshareError::InvalidResponse {
                status: Some(200),
                detail: "existence response has no boolean exists field".into(),
            })?;
        if !exists {
            return Ok(MediaAvailability::Absent);
        }
        self.existing_from_json(&value, media_type, identity)
            .map(MediaAvailability::Ready)
    }

    /// Uploads one file as a streaming multipart request and hashes its prefix.
    ///
    /// Call [`Self::exists`] first when duplicate avoidance matters. A `201`
    /// result deliberately contains no link.
    pub fn upload_file(
        &self,
        path: &Path,
        media_type: MediaKind,
        metadata: UploadMetadata,
    ) -> Result<UploadOutcome, FireshareError> {
        let identity = media_identity(path)?;
        self.upload_file_with_identity(path, media_type, metadata, identity)
    }

    /// Uploads a file whose identity was already computed.
    pub fn upload_file_with_identity(
        &self,
        path: &Path,
        media_type: MediaKind,
        metadata: UploadMetadata,
        identity: MediaHash,
    ) -> Result<UploadOutcome, FireshareError> {
        let form = metadata.into_form(Form::new().file("file", path)?);
        let url = self.server.with_fixed_path("/api/upload/token");
        let body = self.execute_multipart(url, form, "single upload")?;
        let outcome =
            self.upload_outcome_from_body(body, media_type, identity.clone(), "single upload")?;
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "upload.mp4".into());
        self.confirm_duplicate_outcome(outcome, media_type, &identity, &file_name)
    }

    /// Streams one file and reports bytes as the request body reader is
    /// consumed, which tracks the socket rather than the planned total.
    ///
    /// `cancelled` is shared with the caller; setting it aborts the reader and
    /// the call returns [`FireshareError::Cancelled`].
    pub fn upload_file_with_progress(
        &self,
        path: &Path,
        media_type: MediaKind,
        metadata: UploadMetadata,
        identity: MediaHash,
        progress: Arc<dyn Fn(u64) + Send + Sync>,
        cancelled: Arc<AtomicBool>,
    ) -> Result<UploadOutcome, FireshareError> {
        let file = File::open(path)?;
        let length = file.metadata()?.len();
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "upload.mp4".into());
        let reader = ProgressReader::new(file, length, progress, Arc::clone(&cancelled));
        let part = Part::reader_with_length(reader, length).file_name(file_name.clone());
        let form = metadata.into_form(Form::new()).part("file", part);
        let url = self.server.with_fixed_path("/api/upload/token");
        let body = match self.execute_multipart(url, form, "single upload") {
            Ok(body) => body,
            Err(error) => {
                return Err(if cancelled.load(Ordering::Acquire) {
                    FireshareError::Cancelled
                } else {
                    error
                });
            }
        };
        let outcome =
            self.upload_outcome_from_body(body, media_type, identity.clone(), "single upload")?;
        self.confirm_duplicate_outcome(outcome, media_type, &identity, &file_name)
    }

    /// Sends exactly one numbered chunk. Callers must use parts sequentially.
    pub fn upload_chunk(
        &self,
        plan: &ChunkPlan,
        part: u32,
        bytes: Vec<u8>,
        metadata: &UploadMetadata,
    ) -> Result<ChunkOutcome, FireshareError> {
        let expected_len = plan.part_len(part)?;
        if bytes.len() != expected_len {
            return Err(FireshareError::InvalidInput(format!(
                "Chunk {part} has {} bytes; expected {expected_len}",
                bytes.len()
            )));
        }
        let blob = Part::bytes(bytes).file_name(format!("{}.part{part:04}", plan.check_sum()));
        let form = Form::new()
            .part("blob", blob)
            .text("chunkPart", part.to_string())
            .text("totalChunks", plan.total_chunks().to_string())
            .text("checkSum", plan.check_sum().to_owned())
            .text("fileName", plan.file_name().to_owned())
            .text("fileSize", plan.file_size().to_string());
        let form = metadata.clone().into_form(form);
        let url = self.server.with_fixed_path("/api/upload/token/chunked");
        let body = self.execute_multipart(url, form, "chunk upload")?;
        self.finish_chunk_upload(body, plan, part)
    }

    /// Chunk variant of [`Self::upload_file_with_progress`]. The callback
    /// reports bytes of this part handed to the transport.
    pub fn upload_chunk_with_progress(
        &self,
        plan: &ChunkPlan,
        part: u32,
        bytes: Vec<u8>,
        metadata: &UploadMetadata,
        progress: Arc<dyn Fn(u64) + Send + Sync>,
        cancelled: Arc<AtomicBool>,
    ) -> Result<ChunkOutcome, FireshareError> {
        let expected_len = plan.part_len(part)?;
        if bytes.len() != expected_len {
            return Err(FireshareError::InvalidInput(format!(
                "Chunk {part} has {} bytes; expected {expected_len}",
                bytes.len()
            )));
        }
        let length = bytes.len() as u64;
        let reader = ProgressReader::new(
            io::Cursor::new(bytes),
            length,
            progress,
            Arc::clone(&cancelled),
        );
        let blob = Part::reader_with_length(reader, length)
            .file_name(format!("{}.part{part:04}", plan.check_sum()));
        let form = Form::new()
            .part("blob", blob)
            .text("chunkPart", part.to_string())
            .text("totalChunks", plan.total_chunks().to_string())
            .text("checkSum", plan.check_sum().to_owned())
            .text("fileName", plan.file_name().to_owned())
            .text("fileSize", plan.file_size().to_string());
        let form = metadata.clone().into_form(form);
        let url = self.server.with_fixed_path("/api/upload/token/chunked");
        let body = match self.execute_multipart(url, form, "chunk upload") {
            Ok(body) => body,
            Err(error) => {
                return Err(if cancelled.load(Ordering::Acquire) {
                    FireshareError::Cancelled
                } else {
                    error
                });
            }
        };
        self.finish_chunk_upload(body, plan, part)
    }

    fn finish_chunk_upload(
        &self,
        body: ResponseBody,
        plan: &ChunkPlan,
        part: u32,
    ) -> Result<ChunkOutcome, FireshareError> {
        match body.status {
            StatusCode::ACCEPTED => {
                let value: Value = body.json("chunk upload")?;
                if value.get("status").and_then(Value::as_str) != Some("partial") {
                    return Err(invalid_json(
                        "chunk upload",
                        Some(202),
                        "expected status=partial",
                    ));
                }
                let received = value
                    .get("received")
                    .and_then(Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok())
                    .ok_or_else(|| {
                        invalid_json("chunk upload", Some(202), "missing received count")
                    })?;
                let total = value
                    .get("total")
                    .and_then(Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok())
                    .ok_or_else(|| {
                        invalid_json("chunk upload", Some(202), "missing total count")
                    })?;
                if total != plan.total_chunks() || received > total {
                    return Err(invalid_json(
                        "chunk upload",
                        Some(202),
                        "invalid chunk progress",
                    ));
                }
                Ok(ChunkOutcome::Partial(ChunkProgress { received, total }))
            }
            StatusCode::CREATED | StatusCode::CONFLICT => {
                let identity = media_identity(plan.path())?;
                let outcome = self.upload_outcome_from_body(
                    body,
                    plan.media_type(),
                    identity.clone(),
                    "chunk upload",
                )?;
                self.confirm_duplicate_outcome(
                    outcome,
                    plan.media_type(),
                    &identity,
                    plan.file_name(),
                )
                .map(ChunkOutcome::Completed)
            }
            _ if body.is_chunk_reassembly_size_mismatch() => Err(FireshareError::ChunkSetLost {
                expected_at_least: part,
                received: None,
                reason: "the server discarded consumed parts after a size mismatch".into(),
            }),
            _ => Err(body.into_error()),
        }
    }

    /// Reads and uploads every remaining chunk one at a time.
    ///
    /// `first_part` is the next part after a persisted `received` count. A 202
    /// count below the part just sent, or an oversized reassembly failure, means
    /// the set expired and must restart with a new checkSum.
    pub fn upload_chunks(
        &self,
        plan: &ChunkPlan,
        metadata: &UploadMetadata,
        first_part: u32,
    ) -> Result<UploadOutcome, FireshareError> {
        if first_part == 0 || first_part > plan.total_chunks() {
            return Err(FireshareError::InvalidInput(format!(
                "Resume part must be in 1..={}",
                plan.total_chunks()
            )));
        }
        for part in first_part..=plan.total_chunks() {
            let bytes = plan.read_part(part)?;
            match self.upload_chunk(plan, part, bytes, metadata) {
                Ok(ChunkOutcome::Partial(progress)) => {
                    if progress.received < part {
                        return Err(FireshareError::ChunkSetLost {
                            expected_at_least: part,
                            received: Some(progress.received),
                            reason: "the server's received count went backwards".into(),
                        });
                    }
                    if part == plan.total_chunks() {
                        return Err(invalid_json(
                            "chunk upload",
                            Some(202),
                            "all chunks were sent but the server did not finish reassembly",
                        ));
                    }
                }
                Ok(ChunkOutcome::Completed(outcome)) => return Ok(outcome),
                Err(FireshareError::Http {
                    status: 500,
                    message: Some(message),
                    ..
                }) if message.contains("File size mismatch after reassembly") => {
                    return Err(FireshareError::ChunkSetLost {
                        expected_at_least: part,
                        received: None,
                        reason: "the server discarded consumed parts after a size mismatch".into(),
                    });
                }
                Err(error) => return Err(error),
            }
        }
        Err(invalid_json(
            "chunk upload",
            None,
            "chunk sequence ended without a completion response",
        ))
    }

    fn execute_auth(
        &self,
        method: Method,
        url: Url,
        operation: &str,
    ) -> Result<ResponseBody, FireshareError> {
        let request = self.http.request(method, url);
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", self.token.expose()))
            .map_err(|error| FireshareError::Configuration(error.to_string()))?;
        auth.set_sensitive(true);
        let response = request
            .header(AUTHORIZATION, auth)
            .send()
            .map_err(FireshareError::Transport)?;
        read_response(response, operation).map(|body| body.redact_secret(self.token.expose()))
    }

    fn execute_multipart(
        &self,
        url: Url,
        form: Form,
        operation: &str,
    ) -> Result<ResponseBody, FireshareError> {
        let request = self.http.post(url).multipart(form);
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", self.token.expose()))
            .map_err(|error| FireshareError::Configuration(error.to_string()))?;
        auth.set_sensitive(true);
        let response = request
            .header(AUTHORIZATION, auth)
            .send()
            .map_err(FireshareError::Transport)?;
        read_response(response, operation).map(|body| body.redact_secret(self.token.expose()))
    }

    fn upload_outcome_from_body(
        &self,
        body: ResponseBody,
        media_type: MediaKind,
        identity: MediaHash,
        operation: &str,
    ) -> Result<UploadOutcome, FireshareError> {
        match body.status {
            StatusCode::CREATED => {
                #[derive(Deserialize)]
                struct AcceptedWire {
                    status: String,
                    media_type: MediaKind,
                    filename: String,
                    #[serde(default)]
                    folder: Option<String>,
                }
                let accepted: AcceptedWire = body.json(operation)?;
                if accepted.status != "accepted" {
                    return Err(invalid_json(
                        operation,
                        Some(201),
                        "expected status=accepted",
                    ));
                }
                if accepted.media_type != media_type {
                    return Err(invalid_json(
                        operation,
                        Some(201),
                        "the server filed a different media type",
                    ));
                }
                Ok(UploadOutcome::Accepted(AcceptedUpload {
                    media_type,
                    filename: accepted.filename,
                    folder: accepted.folder,
                    identity,
                }))
            }
            StatusCode::CONFLICT => {
                let value: Value = body.json_any(operation)?;
                if value.get("error").and_then(Value::as_str) != Some("duplicate") {
                    return Err(body.into_error());
                }
                self.existing_from_json(&value, media_type, &identity)
                    .map(UploadOutcome::AlreadyExists)
            }
            _ => Err(body.into_error()),
        }
    }

    fn confirm_duplicate_outcome(
        &self,
        outcome: UploadOutcome,
        media_type: MediaKind,
        identity: &MediaHash,
        fallback_file_name: &str,
    ) -> Result<UploadOutcome, FireshareError> {
        let UploadOutcome::AlreadyExists(_candidate) = outcome else {
            return Ok(outcome);
        };
        let availability = self.exists(media_type, identity)?;
        Ok(resolve_duplicate_outcome(
            availability,
            media_type,
            identity.clone(),
            fallback_file_name,
        ))
    }

    fn existing_from_json(
        &self,
        value: &Value,
        media_type: MediaKind,
        expected_identity: &MediaHash,
    ) -> Result<ExistingMedia, FireshareError> {
        let id = value
            .get(media_type.identity_field())
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_json("existence response", None, "missing media identity"))?;
        let media_id = MediaHash::new(id)
            .map_err(|_| invalid_json("existence response", None, "invalid media identity"))?;
        if &media_id != expected_identity {
            return Err(invalid_json(
                "existence response",
                None,
                "the server returned a different media identity",
            ));
        }
        let title = value
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let relative_url = value
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_json("existence response", None, "missing share URL"))?
            .to_owned();
        let share_url = self.resolve_share_url(&relative_url, media_type, &media_id)?;
        Ok(ExistingMedia {
            media_type,
            media_id,
            title,
            relative_url,
            share_url,
        })
    }

    fn resolve_share_url(
        &self,
        value: &str,
        media_type: MediaKind,
        media_id: &MediaHash,
    ) -> Result<Url, FireshareError> {
        let canonical = self.canonical_share_origin();
        let parsed = Url::parse(value).ok();
        let url = match parsed {
            Some(url) => url,
            None => canonical.with_relative_path(value)?,
        };
        if url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid_json("existence response", None, "unsafe share URL"));
        }
        let allowed_origins = [self.server.origin(), canonical.origin()];
        if !allowed_origins
            .iter()
            .any(|origin| origin == &url.origin().ascii_serialization())
        {
            return Err(invalid_json(
                "existence response",
                None,
                "share URL uses an origin neither configured for API nor advertised by the server",
            ));
        }
        let suffix = format!("/{}/{}", media_type.route_segment(), media_id.as_str());
        if !url.path().ends_with(&suffix) {
            return Err(invalid_json(
                "existence response",
                None,
                "share URL does not point at the reported media",
            ));
        }
        Ok(url)
    }

    fn canonical_share_origin(&self) -> ServerAddress {
        if let Some(config) = self.site_config.get() {
            return config.share_origin(&self.server);
        }
        match self.site_config() {
            Ok(config) => {
                let origin = config.share_origin(&self.server);
                let _ = self.site_config.set(config);
                origin
            }
            Err(_) => self.server.clone(),
        }
    }
}

/// Reads a request body while reporting the bytes the transport consumed.
///
/// reqwest pulls from this reader as it writes the request, so the reported
/// count reflects transmission (modulo the HTTP stack's small write buffer)
/// rather than a pre-computed total. Cancellation aborts the read, which makes
/// the transport return immediately instead of finishing the body.
struct ProgressReader<R> {
    inner: R,
    total: u64,
    sent: u64,
    progress: Arc<dyn Fn(u64) + Send + Sync>,
    cancelled: Arc<AtomicBool>,
}

impl<R> ProgressReader<R> {
    fn new(
        inner: R,
        total: u64,
        progress: Arc<dyn Fn(u64) + Send + Sync>,
        cancelled: Arc<AtomicBool>,
    ) -> Self {
        Self {
            inner,
            total,
            sent: 0,
            progress,
            cancelled,
        }
    }
}

impl<R: Read> Read for ProgressReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "upload cancelled",
            ));
        }
        let read = self.inner.read(buffer)?;
        if read > 0 {
            self.sent = self.sent.saturating_add(read as u64).min(self.total);
            (self.progress)(self.sent);
        }
        Ok(read)
    }
}

#[derive(Clone)]
struct ResponseBody {
    status: StatusCode,
    retry_after: Option<Duration>,
    bytes: Vec<u8>,
    redaction: Option<String>,
}

impl ResponseBody {
    fn redact_secret(mut self, secret: &str) -> Self {
        self.redaction = Some(secret.to_owned());
        self
    }

    fn require_status(&self, expected: StatusCode, operation: &str) -> Result<(), FireshareError> {
        if self.status == expected {
            Ok(())
        } else if self.status.is_success() {
            Err(FireshareError::InvalidResponse {
                status: Some(self.status.as_u16()),
                detail: format!("{operation} returned an unexpected status"),
            })
        } else {
            Err(self.clone().into_error())
        }
    }

    fn json<T: DeserializeOwned>(&self, operation: &str) -> Result<T, FireshareError> {
        if !self.status.is_success() {
            return Err(self.clone().into_error());
        }
        self.json_any(operation)
    }

    fn json_any<T: DeserializeOwned>(&self, operation: &str) -> Result<T, FireshareError> {
        serde_json::from_slice(&self.bytes).map_err(|error| {
            let detail = safe_message(&error.to_string(), self.redaction.as_deref());
            FireshareError::InvalidResponse {
                status: Some(self.status.as_u16()),
                detail: format!("{operation} returned invalid JSON: {detail}"),
            }
        })
    }

    fn is_chunk_reassembly_size_mismatch(&self) -> bool {
        if self.status != StatusCode::INTERNAL_SERVER_ERROR {
            return false;
        }
        let (_, message) = error_fields(&self.bytes, self.redaction.as_deref());
        if let Some(message) = message {
            return message.contains("File size mismatch after reassembly");
        }
        std::str::from_utf8(&self.bytes)
            .is_ok_and(|body| body.contains("File size mismatch after reassembly"))
    }

    fn into_error(self) -> FireshareError {
        let status = self.status.as_u16();
        if self.status.is_redirection() {
            return FireshareError::RedirectRejected { status };
        }
        let (code, message) = error_fields(&self.bytes, self.redaction.as_deref());
        match self.status {
            StatusCode::UNAUTHORIZED => FireshareError::Unauthorized {
                retry_after: self.retry_after,
            },
            StatusCode::TOO_MANY_REQUESTS => FireshareError::RateLimited {
                retry_after: self.retry_after,
            },
            StatusCode::PAYLOAD_TOO_LARGE => FireshareError::PayloadTooLarge {
                retry_after: self.retry_after,
            },
            _ => FireshareError::Http {
                status,
                code,
                message,
                retry_after: self.retry_after,
            },
        }
    }
}

fn read_response(
    mut response: blocking::Response,
    operation: &str,
) -> Result<ResponseBody, FireshareError> {
    let status = response.status();
    let retry_after = parse_retry_after(response.headers(), SystemTime::now());
    let mut bytes = Vec::new();
    response
        .by_ref()
        .take(MAX_RESPONSE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(FireshareError::Io)?;
    if bytes.len() as u64 > MAX_RESPONSE_BYTES {
        return Err(FireshareError::InvalidResponse {
            status: Some(status.as_u16()),
            detail: format!(
                "{operation} returned a response larger than {MAX_RESPONSE_BYTES} bytes"
            ),
        });
    }
    Ok(ResponseBody {
        status,
        retry_after,
        bytes,
        redaction: None,
    })
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap, now: SystemTime) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(date.duration_since(now).unwrap_or(Duration::ZERO))
}

fn error_fields(bytes: &[u8], secret: Option<&str>) -> (Option<String>, Option<String>) {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return (None, None);
    };
    let code = value
        .get("error")
        .and_then(Value::as_str)
        .map(|value| safe_message(value, secret));
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .map(|value| safe_message(value, secret));
    (code, message)
}

fn safe_message(value: &str, secret: Option<&str>) -> String {
    let mut result = value
        .chars()
        .filter(|character| !character.is_control())
        .take(500)
        .collect::<String>();
    if let Some(secret) = secret.filter(|secret| !secret.is_empty()) {
        result = result.replace(secret, "[REDACTED]");
    }
    if result.trim().is_empty() {
        result = "no details supplied".into();
    }
    result
}

fn invalid_json(operation: &str, status: Option<u16>, detail: &str) -> FireshareError {
    FireshareError::InvalidResponse {
        status,
        detail: format!("{operation}: {detail}"),
    }
}

fn resolve_duplicate_outcome(
    availability: MediaAvailability,
    media_type: MediaKind,
    identity: MediaHash,
    fallback_file_name: &str,
) -> UploadOutcome {
    match availability {
        MediaAvailability::Ready(existing) => UploadOutcome::AlreadyExists(existing),
        MediaAvailability::Absent => UploadOutcome::Accepted(AcceptedUpload {
            media_type,
            filename: fallback_file_name.to_owned(),
            folder: None,
            identity,
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};

    use super::*;

    fn server(value: &str) -> ServerAddress {
        ServerAddress::parse(value).unwrap()
    }

    fn client(share_domain: &str) -> FireshareClient {
        let client = FireshareClient::new(
            server("https://api.example.test"),
            UploadToken::new("fsk_test_token").unwrap(),
        )
        .unwrap();
        client
            .site_config
            .set(SiteConfig {
                shareable_link_domain: share_domain.into(),
                ..Default::default()
            })
            .unwrap();
        client
    }

    fn response(status: StatusCode, value: Value, redaction: Option<&str>) -> ResponseBody {
        ResponseBody {
            status,
            retry_after: None,
            bytes: serde_json::to_vec(&value).unwrap(),
            redaction: redaction.map(str::to_owned),
        }
    }

    #[test]
    fn server_addresses_require_verified_https_without_link_parts() {
        assert_eq!(
            server("https://replay.example.test/fireshare/")
                .as_url()
                .path(),
            "/fireshare"
        );
        assert!(ServerAddress::parse("http://replay.example.test").is_err());
        assert!(ServerAddress::parse("https://user:pass@replay.example.test").is_err());
        assert!(ServerAddress::parse("https://replay.example.test/?token=x").is_err());
        assert!(ServerAddress::parse("https://replay.example.test/#part").is_err());
    }

    #[test]
    fn endpoint_paths_keep_a_configured_deployment_prefix() {
        let address = server("https://replay.example.test/fireshare/");
        assert_eq!(
            address.with_fixed_path("/api/upload/token").as_str(),
            "https://replay.example.test/fireshare/api/upload/token"
        );
        assert_eq!(
            address
                .with_relative_path("/w/0123456789abcdef0123456789abcdef")
                .unwrap()
                .as_str(),
            "https://replay.example.test/fireshare/w/0123456789abcdef0123456789abcdef"
        );
    }

    #[test]
    fn token_is_validated_and_redacted() {
        let token = UploadToken::new("fsk_example").unwrap();
        assert_eq!(format!("{token:?}"), "UploadToken([REDACTED])");
        assert!(UploadToken::new("").is_err());
        assert!(UploadToken::new("fsk_bad\ntoken").is_err());
    }

    #[test]
    fn identity_hashes_exactly_the_first_sixteen_mebibytes() {
        let folder = tempfile::tempdir().unwrap();
        let first = folder.path().join("first.mp4");
        let second = folder.path().join("second.mp4");
        let changed = folder.path().join("changed.mp4");
        let mut prefix = vec![0x5a; MEDIA_IDENTITY_BYTES as usize];

        write_file(&first, &prefix, b"tail-one");
        write_file(&second, &prefix, b"tail-two");
        let first_hash = media_identity(&first).unwrap();
        let second_hash = media_identity(&second).unwrap();
        assert_eq!(first_hash, second_hash);
        assert_eq!(first_hash.as_str().len(), 32);
        assert!(
            first_hash
                .as_str()
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );

        prefix[MEDIA_IDENTITY_BYTES as usize - 1] ^= 1;
        write_file(&changed, &prefix, b"tail-one");
        assert_ne!(first_hash, media_identity(&changed).unwrap());
    }

    #[test]
    fn identity_matches_python_xxhash_canonical_hexdigest() {
        // python-xxhash's xxh3_128(b"a").intdigest() is
        // 225219434562328483135862406050043285023.
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("a.mp4");
        std::fs::write(&path, b"a").unwrap();
        assert_eq!(
            media_identity(&path).unwrap().as_str(),
            "a96faf705af16834e6c632b61e964e1f"
        );
    }

    fn write_file(path: &Path, prefix: &[u8], tail: &[u8]) {
        let mut file = File::create(path).unwrap();
        file.write_all(prefix).unwrap();
        file.write_all(tail).unwrap();
        file.flush().unwrap();
    }

    #[test]
    fn chunk_plan_is_bounded_and_reads_one_part_at_a_time() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("clip.mp4");
        std::fs::write(&path, b"abcdefghij").unwrap();
        let plan = ChunkPlan::new(&path, 4, "queue_123-abc").unwrap();
        assert_eq!(plan.total_chunks(), 3);
        assert_eq!(plan.part_len(1).unwrap(), 4);
        assert_eq!(plan.part_len(3).unwrap(), 2);
        assert_eq!(plan.read_part(1).unwrap(), b"abcd");
        assert_eq!(plan.read_part(2).unwrap(), b"efgh");
        assert_eq!(plan.read_part(3).unwrap(), b"ij");
        assert!(plan.part_len(0).is_err());
        assert!(ChunkPlan::new(&path, 1, "bad/checksum").is_err());
        let too_many = folder.path().join("too-many.mp4");
        File::create(&too_many)
            .unwrap()
            .set_len(u64::from(MAX_CHUNKS) + 1)
            .unwrap();
        assert!(ChunkPlan::new(&too_many, 1, "x").is_err());
    }

    #[test]
    fn metadata_sends_supported_upload_fields_on_every_request() {
        let metadata = UploadMetadata {
            title: Some("Ace on Ascent".into()),
            folder: Some("valorant".into()),
            game_id: Some(3),
            game: Some("VALORANT".into()),
            tag_ids: vec![7, 9],
            last_modified_ms: Some(1_700_000_000_000),
        };
        assert_eq!(
            metadata.fields(),
            vec![
                ("title", "Ace on Ascent".into()),
                ("folder", "valorant".into()),
                ("game_id", "3".into()),
                ("game", "VALORANT".into()),
                ("tag_ids", "7,9".into()),
                ("lastModified", "1700000000000".into()),
            ]
        );
    }

    #[test]
    fn options_preserve_missing_tags_as_unknown() {
        let options: UploadOptions = serde_json::from_str(
            r#"{"default_folder":"uploads","folders":{"video":["uploads"],"image":[]},"games":[],"folder_rules":{"video":[],"image":[]}}"#,
        )
        .unwrap();
        assert!(options.tags.is_none());
        assert_eq!(options.folders.video, ["uploads"]);
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("45"));
        assert_eq!(
            parse_retry_after(&headers, UNIX_EPOCH),
            Some(Duration::from_secs(45))
        );

        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let later = now + Duration::from_secs(90);
        headers.insert(
            RETRY_AFTER,
            HeaderValue::from_str(&httpdate::fmt_http_date(later)).unwrap(),
        );
        assert_eq!(
            parse_retry_after(&headers, now),
            Some(Duration::from_secs(90))
        );

        headers.insert(RETRY_AFTER, HeaderValue::from_static("not-a-delay"));
        assert_eq!(parse_retry_after(&headers, SystemTime::now()), None);
    }

    #[test]
    fn site_config_can_advertise_a_distinct_https_share_origin() {
        let api = server("https://api.example.test");
        let config = SiteConfig {
            shareable_link_domain: "links.example.test".into(),
            ..Default::default()
        };
        assert_eq!(
            config.share_origin(&api),
            server("https://links.example.test")
        );

        let insecure = SiteConfig {
            shareable_link_domain: "http://links.example.test".into(),
            ..Default::default()
        };
        assert_eq!(insecure.share_origin(&api), api);
    }

    #[test]
    fn site_config_reads_nested_and_flat_public_ui_shapes() {
        let api = server("https://api.example.test/fireshare");
        let nested: SiteConfig = serde_json::from_str(
            r#"{"ui_config":{"shareable_link_domain":"links.example.test/fireshare","transcoding_enabled":true},"upload_limit_mb":25}"#,
        )
        .unwrap();
        assert_eq!(
            nested.share_origin(&api),
            server("https://links.example.test/fireshare")
        );
        assert!(nested.transcoding_enabled);
        assert_eq!(nested.upload_limit_mb, Some(25));

        let flat: SiteConfig = serde_json::from_str(
            r#"{"shareable_link_domain":"flat.example.test","transcoding_enabled":true}"#,
        )
        .unwrap();
        assert_eq!(flat.share_origin(&api), server("https://flat.example.test"));
    }

    #[test]
    fn credential_targets_include_deployment_and_isolated_profile() {
        let root = server("https://api.example.test");
        let subpath = server("https://api.example.test/fireshare");
        let production = UploadTokenStore::for_server(&root);
        assert_eq!(
            production.target,
            "NoiseToggle/ClipStudio/FireShare/api.example.test:443"
        );

        let first =
            UploadTokenStore::for_server_with_profile(&subpath, Some("data-dir-one")).unwrap();
        let second =
            UploadTokenStore::for_server_with_profile(&subpath, Some("data-dir-two")).unwrap();
        let advertised = UploadTokenStore::for_server_with_profile(&subpath, None).unwrap();
        assert!(first.target.contains("api.example.test:443/fireshare"));
        assert_ne!(first.target, second.target);
        assert_ne!(first.target, advertised.target);
        assert_ne!(production.target, advertised.target);
    }

    #[test]
    fn accepted_upload_is_processing_without_a_share_link() {
        let identity = MediaHash::new("0123456789abcdef0123456789abcdef").unwrap();
        let body = response(
            StatusCode::CREATED,
            serde_json::json!({
                "status": "accepted",
                "media_type": "video",
                "filename": "clip.mp4",
                "folder": "uploads"
            }),
            Some("fsk_test_token"),
        );
        let outcome = client("")
            .upload_outcome_from_body(body, MediaKind::Video, identity.clone(), "upload")
            .unwrap();
        match outcome {
            UploadOutcome::Accepted(accepted) => {
                assert_eq!(accepted.identity, identity);
                assert_eq!(accepted.filename, "clip.mp4");
            }
            UploadOutcome::AlreadyExists(_) => panic!("201 must remain a processing receipt"),
        }
    }

    #[test]
    fn duplicate_response_resolves_the_advertised_canonical_link() {
        let identity = MediaHash::new("0123456789abcdef0123456789abcdef").unwrap();
        let body = response(
            StatusCode::CONFLICT,
            serde_json::json!({
                "error": "duplicate",
                "message": "This video is already in the library.",
                "video_id": identity.as_str(),
                "title": "Ace on Ascent",
                "url": format!("/w/{identity}")
            }),
            Some("fsk_test_token"),
        );
        let outcome = client("links.example.test/fireshare")
            .upload_outcome_from_body(body, MediaKind::Video, identity.clone(), "upload")
            .unwrap();
        match outcome {
            UploadOutcome::AlreadyExists(existing) => {
                assert_eq!(existing.media_id, identity);
                assert_eq!(
                    existing.share_url.as_str(),
                    format!("https://links.example.test/fireshare/w/{identity}")
                );
            }
            UploadOutcome::Accepted(_) => panic!("409 must resolve to the existing media"),
        }
    }

    #[test]
    fn duplicate_readiness_falls_back_to_processing_when_exists_is_false() {
        let identity = MediaHash::new("0123456789abcdef0123456789abcdef").unwrap();
        let existing = ExistingMedia {
            media_type: MediaKind::Video,
            media_id: identity.clone(),
            title: "Server title".into(),
            relative_url: format!("/w/{identity}"),
            share_url: Url::parse(&format!("https://links.example.test/w/{identity}")).unwrap(),
        };
        let ready = resolve_duplicate_outcome(
            MediaAvailability::Ready(existing),
            MediaKind::Video,
            identity.clone(),
            "clip.mp4",
        );
        assert!(matches!(ready, UploadOutcome::AlreadyExists(_)));

        let pending = resolve_duplicate_outcome(
            MediaAvailability::Absent,
            MediaKind::Video,
            identity.clone(),
            "clip.mp4",
        );
        match pending {
            UploadOutcome::Accepted(upload) => {
                assert_eq!(upload.identity, identity);
                assert_eq!(upload.filename, "clip.mp4");
            }
            UploadOutcome::AlreadyExists(_) => panic!("exists=false cannot complete an upload"),
        }
    }

    #[test]
    fn redirects_rate_limits_and_reflected_secrets_are_typed_and_safe() {
        let redirect = response(StatusCode::FOUND, Value::Null, Some("fsk_test_token"));
        assert!(matches!(
            redirect.require_status(StatusCode::OK, "check"),
            Err(FireshareError::RedirectRejected { status: 302 })
        ));

        let secret = "fsk_test_token";
        let limited = ResponseBody {
            status: StatusCode::TOO_MANY_REQUESTS,
            retry_after: Some(Duration::from_secs(12)),
            bytes: serde_json::to_vec(&serde_json::json!({
                "error": "rate_limited",
                "message": format!("credential {secret} was rejected")
            }))
            .unwrap(),
            redaction: Some(secret.into()),
        };
        let error = limited.into_error();
        assert!(matches!(
            error,
            FireshareError::RateLimited {
                retry_after: Some(delay)
            } if delay == Duration::from_secs(12)
        ));
        assert!(!error.to_string().contains(secret));
        assert_eq!(error.retry_after(), Some(Duration::from_secs(12)));
    }

    #[test]
    fn json_type_errors_redact_reflected_secrets() {
        let secret = "fsk_test_token";
        let body = ResponseBody {
            status: StatusCode::OK,
            retry_after: None,
            bytes: br#"{"upload_limit_mb":"fsk_test_token"}"#.to_vec(),
            redaction: Some(secret.into()),
        };
        let error = body.json::<SiteConfig>("site configuration").unwrap_err();
        assert!(!error.to_string().contains(secret));
        assert!(error.to_string().contains("[REDACTED]"));
    }

    /// A local HTTP listener that accepts one multipart upload and reads the
    /// body slowly, so a buffered client would finish instantly while a
    /// streaming client's progress follows the socket.
    #[test]
    fn upload_progress_follows_bytes_the_socket_accepts() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::sync::Mutex;
        use std::thread;
        use std::time::Instant;

        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("slow.mp4");
        let file_bytes = vec![0x5a_u8; 8 * 1024 * 1024];
        std::fs::write(&path, &file_bytes).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut headers = Vec::new();
            let mut buffer = [0_u8; 64 * 1024];
            let header_end = loop {
                let read = stream.read(&mut buffer).unwrap();
                if read == 0 {
                    return 0;
                }
                headers.extend_from_slice(&buffer[..read]);
                if let Some(position) = headers.windows(4).position(|window| window == b"\r\n\r\n")
                {
                    break position + 4;
                }
            };
            let text = String::from_utf8_lossy(&headers[..header_end]).to_ascii_lowercase();
            if text.contains("expect: 100-continue") {
                write!(stream, "HTTP/1.1 100 Continue\r\n\r\n").unwrap();
                stream.flush().unwrap();
            }
            let content_length = text
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map(|value| value.trim().parse::<u64>().unwrap())
                .unwrap();
            // A single socket read can contain headers and the start of the
            // body; those leftover bytes already count as transmitted.
            let mut body_read = (headers.len() - header_end) as u64;
            while body_read < content_length {
                let read = stream.read(&mut buffer).unwrap();
                if read == 0 {
                    break;
                }
                body_read += read as u64;
                thread::sleep(Duration::from_millis(2));
            }
            let body = r#"{"status":"accepted","media_type":"video","filename":"slow.mp4"}"#;
            write!(
                stream,
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            body_read
        });

        let client = FireshareClient::for_local_testing(
            &format!("http://{address}"),
            UploadToken::new("fsk_test_token").unwrap(),
        );
        let identity = media_identity(&path).unwrap();
        let samples = Arc::new(Mutex::new(Vec::<(Instant, u64)>::new()));
        let sink = Arc::clone(&samples);
        let progress: Arc<dyn Fn(u64) + Send + Sync> =
            Arc::new(move |sent: u64| sink.lock().unwrap().push((Instant::now(), sent)));
        let outcome = client
            .upload_file_with_progress(
                &path,
                MediaKind::Video,
                UploadMetadata::default(),
                identity,
                progress,
                Arc::new(AtomicBool::new(false)),
            )
            .unwrap();
        assert!(matches!(outcome, UploadOutcome::Accepted(_)));
        let body_read = server.join().unwrap();
        assert!(
            body_read > file_bytes.len() as u64,
            "the multipart body includes the file plus form framing"
        );

        let samples = samples.lock().unwrap().clone();
        assert!(
            samples.len() >= 3,
            "progress must be reported while the body streams; got {} samples",
            samples.len()
        );
        assert!(
            samples
                .iter()
                .all(|(_, sent)| *sent <= file_bytes.len() as u64)
        );
        assert_eq!(
            samples.last().unwrap().1,
            file_bytes.len() as u64,
            "the final count is the whole file"
        );
        let distinct = samples
            .iter()
            .map(|(_, sent)| *sent)
            .collect::<std::collections::BTreeSet<_>>();
        assert!(distinct.len() >= 3, "progress advanced incrementally");
        let span = samples
            .last()
            .unwrap()
            .0
            .duration_since(samples.first().unwrap().0);
        assert!(
            span >= Duration::from_millis(50),
            "progress spanned real transmission, not an instant buffer: {span:?}"
        );
    }

    #[test]
    fn pre_cancelled_upload_returns_cancelled() {
        use std::net::TcpListener;
        use std::thread;

        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("cancel.mp4");
        std::fs::write(&path, vec![1_u8; 16 * 1024]).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0_u8; 2048];
                let _ = stream.read(&mut buffer);
                let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                let _ = stream.flush();
                let _ = stream.read(&mut buffer);
            }
        });
        let client = FireshareClient::for_local_testing(
            &format!("http://{address}"),
            UploadToken::new("fsk_test_token").unwrap(),
        );
        let identity = media_identity(&path).unwrap();
        let error = client
            .upload_file_with_progress(
                &path,
                MediaKind::Video,
                UploadMetadata::default(),
                identity,
                Arc::new(|_sent: u64| {}),
                Arc::new(AtomicBool::new(true)),
            )
            .unwrap_err();
        assert!(matches!(error, FireshareError::Cancelled));
        let _ = server.join();
    }
}
