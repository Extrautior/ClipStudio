//! Ed25519 key generation, signing and verification.

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rand_core::OsRng;

use crate::util;

/// Generate a fresh key pair. Returns the key, its 32-byte seed and the
/// base64 public key.
pub fn generate() -> (SigningKey, [u8; 32], String) {
    let key = SigningKey::generate(&mut OsRng);
    let seed = key.to_bytes();
    let public = util::encode_b64(&key.verifying_key().to_bytes());
    (key, seed, public)
}

/// Reconstruct a signing key from its 32-byte seed.
pub fn from_seed(seed: [u8; 32]) -> SigningKey {
    SigningKey::from_bytes(&seed)
}

/// Base64 public key for an embedded `update_key.rs` constant.
pub fn public_b64(key: &SigningKey) -> String {
    util::encode_b64(&key.verifying_key().to_bytes())
}

/// Sign raw bytes and return the signature as base64.
pub fn sign_b64(key: &SigningKey, bytes: &[u8]) -> String {
    util::encode_b64(&key.sign(bytes).to_bytes())
}

/// Verify a base64 Ed25519 signature over raw bytes.
pub fn verify_b64(public_key_b64: &str, bytes: &[u8], signature_b64: &str) -> Result<(), String> {
    let key_bytes = util::decode_32(public_key_b64, "public key")?;
    let key = VerifyingKey::from_bytes(&key_bytes)
        .map_err(|error| format!("invalid public key: {error}"))?;
    let signature_bytes = util::decode_64(signature_b64, "signature")?;
    let signature = Signature::from_bytes(&signature_bytes);
    key.verify_strict(bytes, &signature)
        .map_err(|_| "signature verification failed".to_owned())
}

/// Build a signing key from the value of `UPDATE_SIGNING_KEY`.
pub fn key_from_env_value(value: Option<String>) -> Result<SigningKey, String> {
    let text = value.ok_or_else(|| "UPDATE_SIGNING_KEY is not set".to_owned())?;
    let seed = util::decode_32(&text, "UPDATE_SIGNING_KEY")?;
    Ok(from_seed(seed))
}

/// Read the signing key from `UPDATE_SIGNING_KEY` (base64 32-byte seed).
pub fn load_env_key() -> Result<SigningKey, String> {
    key_from_env_value(std::env::var("UPDATE_SIGNING_KEY").ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_verify_round_trip() {
        let (key, seed, public) = generate();
        let message = b"exact manifest bytes";
        let signature = sign_b64(&key, message);

        verify_b64(&public, message, &signature).expect("valid signature");
        verify_b64(&public, b"tampered bytes", &signature).expect_err("tampered");
        assert_eq!(util::decode_64(&signature, "sig").expect("sig").len(), 64);

        let (_other, _, other_public) = generate();
        verify_b64(&other_public, message, &signature).expect_err("wrong key");

        let restored = from_seed(util::decode_32(&util::encode_b64(&seed), "seed").expect("seed"));
        assert_eq!(
            restored.verifying_key().to_bytes(),
            key.verifying_key().to_bytes()
        );
        assert_eq!(public_b64(&restored), public);
    }

    #[test]
    fn env_value_handling() {
        assert!(key_from_env_value(None).is_err());
        let seed = [3_u8; 32];
        let key = key_from_env_value(Some(util::encode_b64(&seed))).expect("key");
        assert_eq!(key.to_bytes(), seed);
        assert!(key_from_env_value(Some("not base64".to_owned())).is_err());
    }
}
