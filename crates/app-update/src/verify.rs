//! Hash and signature verification.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest, Sha256};

use crate::error::{Result, UpdateError};
use crate::status::ReleaseInfo;

/// Lowercase hex encoding of a byte slice.
pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(DIGITS[(byte >> 4) as usize] as char);
        output.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    output
}

/// SHA-256 of a byte slice as lowercase hex.
#[cfg(test)]
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex(&hasher.finalize())
}

/// SHA-256 of a file's contents as lowercase hex, streamed in 64 KiB chunks.
pub fn sha256_file(path: &Path) -> Result<String> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

/// True when `text` is exactly 64 lowercase hex characters.
pub fn is_lower_hex_64(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Verify an already downloaded package's size and SHA-256.
pub fn verify_package(path: &Path, info: &ReleaseInfo) -> Result<()> {
    let size = std::fs::metadata(path)?.len();
    if size != info.size {
        return Err(UpdateError::hash(format!(
            "package size {size} does not match expected {}",
            info.size
        )));
    }
    let digest = sha256_file(path)?;
    if digest != info.sha256 {
        return Err(UpdateError::hash(format!(
            "package SHA-256 {digest} does not match expected {}",
            info.sha256
        )));
    }
    Ok(())
}

/// Verify the detached Ed25519 signature over the raw manifest bytes.
///
/// This runs before the manifest is parsed.
pub fn verify_manifest_signature(
    public_key_b64: &str,
    manifest: &[u8],
    signature_b64: &str,
) -> Result<()> {
    let key_bytes: [u8; 32] = STANDARD
        .decode(public_key_b64.trim())
        .map_err(|error| UpdateError::config(format!("invalid embedded public key: {error}")))?
        .try_into()
        .map_err(|_| UpdateError::config("embedded public key is not 32 bytes"))?;
    let key = VerifyingKey::from_bytes(&key_bytes)
        .map_err(|error| UpdateError::config(format!("invalid public key: {error}")))?;

    let signature_bytes: [u8; 64] = STANDARD
        .decode(signature_b64.trim())
        .map_err(|error| UpdateError::signature(format!("invalid signature encoding: {error}")))?
        .try_into()
        .map_err(|_| UpdateError::signature("signature is not 64 bytes"))?;
    let signature = Signature::from_bytes(&signature_bytes);

    key.verify_strict(manifest, &signature)
        .map_err(|_| UpdateError::signature("manifest signature verification failed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_is_lowercase() {
        assert_eq!(hex(&[0x00, 0xab, 0xff]), "00abff");
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn lowercase_hex_validation() {
        assert!(is_lower_hex_64(&"a".repeat(64)));
        assert!(is_lower_hex_64(&"0123456789abcdef".repeat(4)));
        assert!(!is_lower_hex_64(&"A".repeat(64)));
        assert!(!is_lower_hex_64(&"a".repeat(63)));
        assert!(!is_lower_hex_64(&"g".repeat(64)));
    }
}
