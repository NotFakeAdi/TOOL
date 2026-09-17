//! Key material.
//!
//! The guarantees are structural, not procedural:
//! - no `Clone`, no `Display`, no serialization, and `Debug` is redacted
//! - the secret is zeroed on drop (`ed25519-dalek`'s `zeroize` support)
//! - no accessor returns the secret; only signing consumes it
//!
//! `cargo xtask check` additionally fails the build if the words `Serialize`,
//! `Deserialize` or `serde` appear anywhere in this crate.

use core::fmt;

use ed25519_dalek::Signer as _;
use tool_types::{Pubkey, Signature};

/// A private ed25519 signing key held in memory.
///
/// Constructed only from a decrypted keystore entry or fresh randomness.
pub struct SigningKey {
    inner: ed25519_dalek::SigningKey,
    public: Pubkey,
}

impl SigningKey {
    /// Take ownership of a 32-byte secret seed. The caller's copy should be a
    /// `Zeroizing` buffer.
    #[must_use]
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        let inner = ed25519_dalek::SigningKey::from_bytes(seed);
        let public = Pubkey::new(inner.verifying_key().to_bytes());
        Self { inner, public }
    }

    /// The public key, which is the wallet address.
    #[must_use]
    pub const fn pubkey(&self) -> Pubkey {
        self.public
    }

    /// Sign exact message bytes. Only [`crate::LocalSigner`] calls this, after
    /// policy revalidation.
    pub(crate) fn sign(&self, message: &[u8]) -> Signature {
        Signature::new(self.inner.sign(message).to_bytes())
    }

    /// The seed, for re-encryption inside the keystore only.
    pub(crate) fn seed(&self) -> zeroize::Zeroizing<[u8; 32]> {
        zeroize::Zeroizing::new(self.inner.to_bytes())
    }
}

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SigningKey(redacted, {:?})", self.public)
    }
}

/// Verify an ed25519 signature over message bytes.
#[must_use]
pub fn verify(pubkey: &Pubkey, message: &[u8], signature: &Signature) -> bool {
    let Ok(key) = ed25519_dalek::VerifyingKey::from_bytes(pubkey.as_bytes()) else {
        return false;
    };
    let sig = ed25519_dalek::Signature::from_bytes(signature.as_bytes());
    key.verify_strict(message, &sig).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_is_redacted_and_shows_only_the_public_key() {
        let key = SigningKey::from_seed(&[7u8; 32]);
        let text = format!("{key:?} {:?}", Some(&key));
        assert!(text.contains("redacted"));
        let seed_hex: String = [7u8; 32].iter().map(|b| format!("{b:02x}")).collect();
        assert!(!text.contains(&seed_hex));
        assert!(!text.contains("[7, 7"));
    }

    #[test]
    fn signatures_verify_and_bind_key_and_message() {
        let a = SigningKey::from_seed(&[1u8; 32]);
        let b = SigningKey::from_seed(&[2u8; 32]);
        let sig = a.sign(b"message");
        assert!(verify(&a.pubkey(), b"message", &sig));
        assert!(!verify(&a.pubkey(), b"messagf", &sig));
        assert!(!verify(&b.pubkey(), b"message", &sig));
    }

    /// RFC 8032 test vector 1: empty message.
    #[test]
    fn rfc8032_vector_one() {
        let seed: [u8; 32] =
            hex32("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
        let key = SigningKey::from_seed(&seed);
        assert_eq!(
            key.pubkey().as_bytes(),
            &hex32("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
        );
        let sig = key.sign(b"");
        let want = "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b";
        let got: String = sig.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(got, want);
    }

    fn hex32(text: &str) -> [u8; 32] {
        let mut out = [0u8; 32];
        for (i, chunk) in text.as_bytes().chunks(2).enumerate() {
            out[i] = u8::from_str_radix(std::str::from_utf8(chunk).unwrap(), 16).unwrap();
        }
        out
    }
}
