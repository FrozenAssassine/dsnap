//! Optional AES-256-GCM encryption of image blocks.
//!
//! The key is derived from the user's password with Argon2id using a
//! per-image random salt. Every block gets its own nonce, built from a
//! random per-image 4-byte prefix and the 8-byte block index, so nonces
//! never repeat within an image.

use crate::error::{Error, Result};
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use zeroize::Zeroize;

pub const SALT_LEN: usize = 16;
pub const NONCE_PREFIX_LEN: usize = 4;
/// GCM authentication tag length, appended to every encrypted block.
pub const TAG_LEN: usize = 16;

/// A derived image key. Zeroized on drop.
pub struct ImageKey {
    cipher: Aes256Gcm,
    nonce_prefix: [u8; NONCE_PREFIX_LEN],
}

impl ImageKey {
    /// Derive a key from a password plus the image's salt and nonce prefix.
    pub fn derive(
        password: &str,
        salt: &[u8; SALT_LEN],
        nonce_prefix: [u8; NONCE_PREFIX_LEN],
    ) -> Result<Self> {
        use argon2::{Algorithm, Argon2, Params, Version};

        // 64 MiB / 3 passes: strong enough for an at-rest backup image while
        // still being a fraction of a second on any machine that can run a
        // disk image in the first place.
        let params = Params::new(64 * 1024, 3, 1, Some(32))
            .map_err(|e| Error::other(format!("argon2 params: {e}")))?;
        let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);

        let mut key_bytes = [0u8; 32];
        argon
            .hash_password_into(password.as_bytes(), salt, &mut key_bytes)
            .map_err(|e| Error::other(format!("argon2: {e}")))?;

        let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key_bytes));
        key_bytes.zeroize();

        Ok(ImageKey {
            cipher,
            nonce_prefix,
        })
    }

    fn nonce(&self, block_index: u64) -> Nonce<aes_gcm::aead::consts::U12> {
        let mut n = [0u8; 12];
        n[..NONCE_PREFIX_LEN].copy_from_slice(&self.nonce_prefix);
        n[NONCE_PREFIX_LEN..].copy_from_slice(&block_index.to_le_bytes());
        *Nonce::from_slice(&n)
    }

    /// Encrypt one block. The 16-byte tag is appended to the ciphertext.
    ///
    /// The block index is bound in as associated data, so a block cannot be
    /// silently moved to a different position in the image.
    pub fn encrypt(&self, block_index: u64, plaintext: &[u8]) -> Result<Vec<u8>> {
        self.cipher
            .encrypt(
                &self.nonce(block_index),
                Payload {
                    msg: plaintext,
                    aad: &block_index.to_le_bytes(),
                },
            )
            .map_err(|_| Error::other("aes-gcm encryption failed"))
    }

    /// Decrypt one block, verifying its tag.
    pub fn decrypt(&self, block_index: u64, ciphertext: &[u8]) -> Result<Vec<u8>> {
        if ciphertext.len() < TAG_LEN {
            return Err(Error::DecryptFailed { index: block_index });
        }
        self.cipher
            .decrypt(
                &self.nonce(block_index),
                Payload {
                    msg: ciphertext,
                    aad: &block_index.to_le_bytes(),
                },
            )
            .map_err(|_| Error::DecryptFailed { index: block_index })
    }
}

impl std::fmt::Debug for ImageKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ImageKey(<redacted>)")
    }
}

/// A short verifier stored in the metadata so a wrong password is reported
/// immediately instead of as a corrupt first block.
pub fn password_check(key: &ImageKey) -> Result<Vec<u8>> {
    key.encrypt(u64::MAX, b"dsnap-password-check")
}

pub fn verify_password(key: &ImageKey, check: &[u8]) -> Result<()> {
    match key.decrypt(u64::MAX, check) {
        Ok(v) if v == b"dsnap-password-check" => Ok(()),
        _ => Err(Error::BadPassword),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(pw: &str) -> ImageKey {
        ImageKey::derive(pw, &[7u8; SALT_LEN], [1, 2, 3, 4]).unwrap()
    }

    #[test]
    fn roundtrip() {
        let k = key("hunter2");
        let ct = k.encrypt(42, b"secret block").unwrap();
        assert_eq!(k.decrypt(42, &ct).unwrap(), b"secret block");
    }

    #[test]
    fn wrong_index_is_rejected() {
        let k = key("hunter2");
        let ct = k.encrypt(42, b"secret block").unwrap();
        assert!(k.decrypt(43, &ct).is_err());
    }

    #[test]
    fn wrong_password_is_rejected() {
        let good = key("hunter2");
        let bad = key("hunter3");
        let check = password_check(&good).unwrap();
        assert!(verify_password(&good, &check).is_ok());
        assert!(verify_password(&bad, &check).is_err());
    }
}
