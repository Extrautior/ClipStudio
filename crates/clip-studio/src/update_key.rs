//! Ed25519 public key used to verify the signed update manifest.
//!
//! The matching private key lives only in the GitHub Actions secret
//! `UPDATE_SIGNING_KEY` and the coordinator's offline backup. It is never part
//! of this repository or of a shipped binary. This key is unique to NoiseToggle
//! Clip Studio; NoiseToggle embeds a different one.

/// Base64 of the 32-byte Ed25519 public key for the Clip Studio update channel.
pub const UPDATE_PUBLIC_KEY_B64: &str = "oehoMRtbX4pmih/1vlKoz5KhGom3euiAxKyZBCrzdFI=";

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    #[test]
    fn key_is_a_32_byte_ed25519_public_key() {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(UPDATE_PUBLIC_KEY_B64)
            .expect("embedded key is valid base64");
        assert_eq!(decoded.len(), 32);
    }
}
