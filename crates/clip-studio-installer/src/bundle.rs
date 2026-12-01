//! Embedded payload (`NTSPKG01`) parsing, validation and SHA-256 verification.
//!
//! The format is byte-for-byte identical to the NoiseToggle installer bundle
//! so the packaging scripts can share the encoder. Clip Studio's payload has a
//! single component (the application files); it never contains FFmpeg, FFprobe
//! or mpv.

use std::collections::HashSet;
use std::fmt;

use windows::Win32::Foundation::E_FAIL;
use windows::core::{Error, Result};

pub const PAYLOAD_MAGIC: &[u8; 8] = b"NTSPKG01";
pub const PAYLOAD_TRAILER: &[u8; 8] = b"NTSPEND1";
pub const PAYLOAD_VERSION: u16 = 1;
pub const PAYLOAD_HEADER_LEN: usize = 16;
pub const PAYLOAD_ENTRY_HEADER_LEN: usize = 44;
pub const MAX_PAYLOAD_ENTRIES: u32 = 64;
pub const MAX_PAYLOAD_PATH_LEN: u16 = 160;
pub const COMPONENT_BASE: u16 = 1;

pub const APP_EXE: &str = "NoiseToggleClipStudio.exe";
pub const NOTICES: &str = "THIRD_PARTY_NOTICES.md";
pub const LICENSE: &str = "LICENSE";

/// A semantic version reduced to its numeric `major.minor.patch` triple.
/// Pre-release and build metadata are ignored for comparison; registry
/// `DisplayVersion` values are plain semver and the installer only needs
/// upgrade/downgrade ordering.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Version {
    major: u64,
    minor: u64,
    patch: u64,
}

impl Version {
    pub fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let text = text.strip_prefix('v').unwrap_or(text);
        let base = text.split(['-', '+']).next()?;
        let mut parts = base.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next().unwrap_or("0").parse().ok()?;
        let patch = parts.next().unwrap_or("0").parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self::new(major, minor, patch))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

#[derive(Debug)]
pub struct PayloadEntry<'a> {
    pub name: String,
    pub data: &'a [u8],
    pub sha256: [u8; 32],
}

#[derive(Debug)]
pub struct Package<'a> {
    pub entries: Vec<PayloadEntry<'a>>,
}

impl<'a> Package<'a> {
    pub fn parse(payload: &'a [u8]) -> Result<Self> {
        let entries = parse_bundle(payload)?;
        validate_manifest(&entries)?;
        Ok(Self { entries })
    }

    pub fn verify_hashes(&self) -> Result<()> {
        for entry in &self.entries {
            if sha256(entry.data) != entry.sha256 {
                return Err(payload_error(format!(
                    "Payload integrity check failed for {}",
                    entry.name
                )));
            }
        }
        Ok(())
    }

    /// Size used for the Apps & Features `EstimatedSize` value, in KiB.
    pub fn estimated_size_kib(&self) -> u32 {
        let total: u64 = self
            .entries
            .iter()
            .map(|entry| entry.data.len() as u64)
            .sum();
        u32::try_from(total.div_ceil(1024))
            .unwrap_or(u32::MAX)
            .max(1)
    }
}

fn parse_bundle(payload: &[u8]) -> Result<Vec<PayloadEntry<'_>>> {
    if payload.len() < PAYLOAD_HEADER_LEN + PAYLOAD_TRAILER.len() {
        return Err(payload_error("Embedded installer payload is truncated"));
    }
    if &payload[..PAYLOAD_MAGIC.len()] != PAYLOAD_MAGIC {
        return Err(payload_error(
            "Embedded installer payload has an invalid signature",
        ));
    }

    let version = read_u16(payload, 8)?;
    let reserved = read_u16(payload, 10)?;
    let entry_count = read_u32(payload, 12)?;
    if version != PAYLOAD_VERSION {
        return Err(payload_error(format!(
            "Unsupported installer payload version {version}"
        )));
    }
    if reserved != 0 {
        return Err(payload_error(
            "Installer payload header has unsupported flags",
        ));
    }
    if entry_count == 0 || entry_count > MAX_PAYLOAD_ENTRIES {
        return Err(payload_error(format!(
            "Installer payload has an invalid entry count {entry_count}"
        )));
    }

    let mut cursor = PAYLOAD_HEADER_LEN;
    let mut entries = Vec::with_capacity(entry_count as usize);
    let mut names = HashSet::with_capacity(entry_count as usize);
    for _ in 0..entry_count {
        require_bytes(
            payload,
            cursor,
            PAYLOAD_ENTRY_HEADER_LEN,
            "payload entry header",
        )?;
        let path_len = read_u16(payload, cursor)? as usize;
        let component_flags = read_u16(payload, cursor + 2)?;
        let data_len = read_u64(payload, cursor + 4)?;
        let expected_sha256: [u8; 32] = payload[cursor + 12..cursor + 44]
            .try_into()
            .map_err(|_| payload_error("Payload entry checksum is truncated"))?;
        cursor += PAYLOAD_ENTRY_HEADER_LEN;

        if path_len == 0 || path_len > MAX_PAYLOAD_PATH_LEN as usize {
            return Err(payload_error("Payload entry has an invalid path length"));
        }
        if component_flags != COMPONENT_BASE {
            return Err(payload_error(
                "Clip Studio payload entry has an invalid component flag",
            ));
        }
        require_bytes(payload, cursor, path_len, "payload entry path")?;
        let name = std::str::from_utf8(&payload[cursor..cursor + path_len])
            .map_err(|_| payload_error("Payload entry path is not UTF-8"))?
            .to_owned();
        validate_relative_name(&name)?;
        let folded = name.to_ascii_lowercase();
        if !names.insert(folded) {
            return Err(payload_error(format!(
                "Installer payload contains the path {name} more than once"
            )));
        }
        cursor += path_len;

        let data_len = usize::try_from(data_len)
            .map_err(|_| payload_error("Payload entry size does not fit this platform"))?;
        require_bytes(payload, cursor, data_len, "payload entry data")?;
        let data = &payload[cursor..cursor + data_len];
        cursor += data_len;
        entries.push(PayloadEntry {
            name,
            data,
            sha256: expected_sha256,
        });
    }

    require_bytes(payload, cursor, PAYLOAD_TRAILER.len(), "payload trailer")?;
    if &payload[cursor..cursor + PAYLOAD_TRAILER.len()] != PAYLOAD_TRAILER {
        return Err(payload_error(
            "Embedded installer payload has an invalid trailer",
        ));
    }
    cursor += PAYLOAD_TRAILER.len();
    if cursor != payload.len() {
        return Err(payload_error(
            "Embedded installer payload has trailing data",
        ));
    }

    Ok(entries)
}

fn validate_manifest(entries: &[PayloadEntry<'_>]) -> Result<()> {
    let has = |name: &str| entries.iter().any(|entry| entry.name == name);
    if !has(APP_EXE) {
        return Err(payload_error(format!(
            "Installer payload is missing {APP_EXE}"
        )));
    }
    if !has(NOTICES) {
        return Err(payload_error(format!(
            "Installer payload is missing {NOTICES}"
        )));
    }
    if entries.iter().any(|entry| entry.name.starts_with("media/")) {
        return Err(payload_error(
            "Clip Studio payload must not contain FFmpeg, FFprobe or mpv media files",
        ));
    }
    Ok(())
}

pub fn validate_relative_name(name: &str) -> Result<()> {
    if name.len() > MAX_PAYLOAD_PATH_LEN as usize
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains('\0')
    {
        return Err(payload_error(format!("Unsafe payload path: {name}")));
    }
    for segment in name.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.starts_with('.')
            || !segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        {
            return Err(payload_error(format!("Unsafe payload path: {name}")));
        }
    }
    Ok(())
}

fn payload_error(message: impl Into<String>) -> Error {
    Error::new(E_FAIL, message.into())
}

fn require_bytes(payload: &[u8], offset: usize, length: usize, field: &str) -> Result<()> {
    let end = offset
        .checked_add(length)
        .ok_or_else(|| payload_error(format!("{field} offset overflows")))?;
    if end > payload.len() {
        return Err(payload_error(format!("{field} is truncated")));
    }
    Ok(())
}

fn read_u16(payload: &[u8], offset: usize) -> Result<u16> {
    require_bytes(payload, offset, 2, "payload header")?;
    Ok(u16::from_le_bytes([payload[offset], payload[offset + 1]]))
}

fn read_u32(payload: &[u8], offset: usize) -> Result<u32> {
    require_bytes(payload, offset, 4, "payload header")?;
    Ok(u32::from_le_bytes(
        payload[offset..offset + 4].try_into().unwrap(),
    ))
}

fn read_u64(payload: &[u8], offset: usize) -> Result<u64> {
    require_bytes(payload, offset, 8, "payload header")?;
    Ok(u64::from_le_bytes(
        payload[offset..offset + 8].try_into().unwrap(),
    ))
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};

    Sha256::digest(data).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(entries: &[(&str, u16, &[u8])]) -> Vec<u8> {
        let mut output = Vec::new();
        output.extend_from_slice(PAYLOAD_MAGIC);
        output.extend_from_slice(&PAYLOAD_VERSION.to_le_bytes());
        output.extend_from_slice(&0_u16.to_le_bytes());
        output.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for (name, component, data) in entries {
            output.extend_from_slice(&(name.len() as u16).to_le_bytes());
            output.extend_from_slice(&component.to_le_bytes());
            output.extend_from_slice(&(data.len() as u64).to_le_bytes());
            output.extend_from_slice(&sha256(data));
            output.extend_from_slice(name.as_bytes());
            output.extend_from_slice(data);
        }
        output.extend_from_slice(PAYLOAD_TRAILER);
        output
    }

    fn valid_payload() -> Vec<u8> {
        encode(&[
            (APP_EXE, COMPONENT_BASE, b"clip studio exe"),
            (NOTICES, COMPONENT_BASE, b"# third party notices"),
            (LICENSE, COMPONENT_BASE, b"MIT License"),
            ("licenses/example.txt", COMPONENT_BASE, b"license text"),
        ])
    }

    #[test]
    fn parses_and_verifies_a_complete_payload() {
        let payload = valid_payload();
        let package = Package::parse(&payload).unwrap();
        package.verify_hashes().unwrap();
        assert_eq!(package.entries.len(), 4);
        assert!(package.estimated_size_kib() >= 1);
    }

    #[test]
    fn sha256_matches_standard_vectors() {
        fn hex(value: [u8; 32]) -> String {
            value.iter().map(|b| format!("{b:02x}")).collect()
        }
        assert_eq!(
            hex(sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn rejects_unsafe_duplicate_and_media_entries() {
        assert!(Package::parse(&encode(&[(r"..\x.exe", COMPONENT_BASE, b"x")])).is_err());
        assert!(
            Package::parse(&encode(&[
                (APP_EXE, COMPONENT_BASE, b"a"),
                ("noisetoggleclipstudio.exe", COMPONENT_BASE, b"b"),
            ]))
            .is_err()
        );
        assert!(
            Package::parse(&encode(&[
                (APP_EXE, COMPONENT_BASE, b"a"),
                (NOTICES, COMPONENT_BASE, b"n"),
                ("media/ffmpeg.exe", COMPONENT_BASE, b"ffmpeg"),
            ]))
            .is_err()
        );
    }

    #[test]
    fn rejects_missing_required_entries_and_bad_component() {
        assert!(Package::parse(&encode(&[(APP_EXE, COMPONENT_BASE, b"a")])).is_err());
        assert!(
            Package::parse(&encode(&[
                (APP_EXE, 2, b"a"),
                (NOTICES, COMPONENT_BASE, b"n"),
            ]))
            .is_err()
        );
    }

    #[test]
    fn rejects_a_modified_file() {
        let mut payload = valid_payload();
        let offset = payload
            .windows(b"clip studio exe".len())
            .position(|window| window == b"clip studio exe")
            .unwrap();
        payload[offset] = b'C';
        let package = Package::parse(&payload).unwrap();
        assert!(package.verify_hashes().is_err());
    }

    #[test]
    fn rejects_trailing_data_and_truncation() {
        let mut payload = valid_payload();
        payload.push(0);
        assert!(Package::parse(&payload).is_err());
        assert!(Package::parse(&valid_payload()[..20]).is_err());
    }

    #[test]
    fn version_parsing_and_ordering() {
        assert_eq!(Version::parse("1.0.0"), Some(Version::new(1, 0, 0)));
        assert_eq!(Version::parse("v1.2"), Some(Version::new(1, 2, 0)));
        assert_eq!(Version::parse("0.2.0-alpha.1"), Some(Version::new(0, 2, 0)));
        assert!(Version::parse("nope").is_none());
        assert!(Version::new(1, 0, 1) > Version::new(1, 0, 0));
        assert_eq!(Version::new(1, 2, 3).to_string(), "1.2.3");
    }
}
