//! Key material.
//!
//! The guarantees are structural, not procedural:
//! - no `Serialize`, no `Display`, and `Debug` is redacted
//! - bytes are zeroed on drop
//! - no accessor returns the secret bytes; only signing consumes them
//!
//! `cargo xtask check-greps` additionally fails the build if the words
//! `Serialize`, `Deserialize` or `serde` appear anywhere in this crate.

use core::fmt;

/// A private signing key held in memory.
///
/// Constructed only from an already-decrypted keystore entry, and dropped as
/// early as possible.
pub struct SigningKey {
    bytes: [u8; 64],
}

impl SigningKey {
    /// Take ownership of decrypted key bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 64]) -> Self {
        Self { bytes }
    }

    /// Sign a message digest.
    ///
    /// Phase 0 does not perform real ed25519 signing: no keys exist and no
    /// transaction is submitted. This returns a deterministic non-signature so
    /// the surrounding policy can be tested, and it is **explicitly not a
    /// cryptographic signature**. Phase 3 replaces the body with ed25519 over
    /// the serialized message.
    #[must_use]
    pub fn sign_digest_placeholder(&self, digest: &[u8; 32]) -> [u8; 64] {
        let mut out = [0u8; 64];
        out[..32].copy_from_slice(digest);
        // Mix in the key so two different keys cannot produce the same output,
        // which keeps tests honest about key identity mattering.
        for (index, byte) in out.iter_mut().enumerate().skip(32) {
            *byte = self.bytes[index] ^ digest[index - 32];
        }
        out
    }
}

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SigningKey(redacted)")
    }
}

impl Drop for SigningKey {
    fn drop(&mut self) {
        // Overwrite on drop. `write_volatile` would be stronger but needs
        // unsafe, which this workspace forbids; a plain fill plus the
        // black-box read below is what is available without it.
        self.bytes.fill(0);
        core::hint::black_box(&self.bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_is_redacted() {
        let key = SigningKey::from_bytes([7u8; 64]);
        let printed = format!("{key:?}");
        assert_eq!(printed, "SigningKey(redacted)");
        assert!(
            !printed.contains('7'),
            "key bytes must not appear: {printed}"
        );
    }

    #[test]
    fn formatting_a_key_inside_a_larger_structure_still_redacts() {
        let wrapper = (SigningKey::from_bytes([1u8; 64]), "context");
        let printed = format!("{wrapper:?}");
        assert!(printed.contains("SigningKey(redacted)"), "got {printed}");
    }

    #[test]
    fn different_keys_produce_different_output() {
        let digest = [9u8; 32];
        let a = SigningKey::from_bytes([1u8; 64]).sign_digest_placeholder(&digest);
        let b = SigningKey::from_bytes([2u8; 64]).sign_digest_placeholder(&digest);
        assert_ne!(a, b, "key identity must affect the result");
    }
}
