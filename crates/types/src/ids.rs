//! Identifiers. `IntentId` is deterministic, which is what makes duplicate
//! triggers harmless (see `docs/05-tx-lifecycle.md` §3).

use core::fmt;

/// A Solana account address.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Pubkey([u8; 32]);

impl Pubkey {
    /// Wrap raw bytes.
    #[must_use]
    pub const fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The raw bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for Pubkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Pubkey({:02x}{:02x}..{:02x}{:02x})",
            self.0[0], self.0[1], self.0[30], self.0[31]
        )
    }
}

/// A transaction signature.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Signature([u8; 64]);

impl Signature {
    /// Wrap raw bytes.
    #[must_use]
    pub const fn new(bytes: [u8; 64]) -> Self {
        Self(bytes)
    }

    /// The raw bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 64] {
        &self.0
    }
}

impl Default for Signature {
    fn default() -> Self {
        Self([0u8; 64])
    }
}

impl fmt::Debug for Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Signature({:02x}{:02x}..)", self.0[0], self.0[1])
    }
}

/// A slot number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Slot(pub u64);

/// Identifies a strategy instance.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StrategyId(pub String);

impl fmt::Display for StrategyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Identifies a wallet in the registry. Never a key, only a reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WalletId(pub u32);

/// Deterministic identity of a trading intent.
///
/// Derived from the strategy, the triggering event, the leg index and the
/// configuration epoch, so the same trigger delivered twice produces the same
/// id and the journal rejects the duplicate.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IntentId([u8; 32]);

impl IntentId {
    /// Domain-separated derivation. Stable across processes and runs.
    #[must_use]
    pub fn derive(strategy: &StrategyId, trigger: &[u8], leg: u16, config_epoch: u32) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"tool.intent.v1");
        hasher.update(
            &u32::try_from(strategy.0.len())
                .unwrap_or(u32::MAX)
                .to_le_bytes(),
        );
        hasher.update(strategy.0.as_bytes());
        hasher.update(
            &u32::try_from(trigger.len())
                .unwrap_or(u32::MAX)
                .to_le_bytes(),
        );
        hasher.update(trigger);
        hasher.update(&leg.to_le_bytes());
        hasher.update(&config_epoch.to_le_bytes());
        Self(*hasher.finalize().as_bytes())
    }

    /// The raw bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Rebuild from stored bytes, for journal recovery and database reads.
    ///
    /// Deliberately not a general constructor: ids are *derived*, and this
    /// exists only to read back one that was already derived.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Lowercase hex, for logs and database keys.
    #[must_use]
    pub fn to_hex(&self) -> String {
        let mut out = String::with_capacity(64);
        for byte in self.0 {
            out.push_str(&format!("{byte:02x}"));
        }
        out
    }

    /// Read back an id written by [`Self::to_hex`] (journal recovery).
    /// `None` unless the text is exactly 64 hex digits.
    #[must_use]
    pub fn from_hex(text: &str) -> Option<Self> {
        if text.len() != 64 {
            return None;
        }
        let mut bytes = [0u8; 32];
        for (i, pair) in text.as_bytes().chunks(2).enumerate() {
            let s = std::str::from_utf8(pair).ok()?;
            bytes[i] = u8::from_str_radix(s, 16).ok()?;
        }
        Some(Self(bytes))
    }
}

impl fmt::Debug for IntentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "IntentId({:02x}{:02x}{:02x}{:02x}..)",
            self.0[0], self.0[1], self.0[2], self.0[3]
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sid() -> StrategyId {
        StrategyId("sniper-1".to_owned())
    }

    #[test]
    fn derivation_is_deterministic() {
        let a = IntentId::derive(&sid(), b"sig-bytes", 0, 1);
        let b = IntentId::derive(&sid(), b"sig-bytes", 0, 1);
        assert_eq!(a, b, "same inputs must produce the same intent id");
    }

    #[test]
    fn leg_strategy_trigger_and_epoch_all_change_the_id() {
        let base = IntentId::derive(&sid(), b"sig-bytes", 0, 1);
        assert_ne!(
            base,
            IntentId::derive(&sid(), b"sig-bytes", 1, 1),
            "leg must matter"
        );
        assert_ne!(
            base,
            IntentId::derive(&sid(), b"other", 0, 1),
            "trigger must matter"
        );
        assert_ne!(
            base,
            IntentId::derive(&sid(), b"sig-bytes", 0, 2),
            "epoch must matter"
        );
        let other = StrategyId("sniper-2".to_owned());
        assert_ne!(
            base,
            IntentId::derive(&other, b"sig-bytes", 0, 1),
            "strategy must matter"
        );
    }

    #[test]
    fn length_prefixing_prevents_field_smearing() {
        // Without length prefixes these two would hash identically.
        let a = IntentId::derive(&StrategyId("ab".to_owned()), b"c", 0, 0);
        let b = IntentId::derive(&StrategyId("a".to_owned()), b"bc", 0, 0);
        assert_ne!(a, b);
    }

    #[test]
    fn hex_is_64_chars() {
        assert_eq!(IntentId::derive(&sid(), b"x", 0, 0).to_hex().len(), 64);
    }

    #[test]
    fn hex_reads_back_exactly_and_rejects_anything_else() {
        let id = IntentId::derive(&sid(), b"x", 0, 0);
        assert_eq!(IntentId::from_hex(&id.to_hex()), Some(id));
        assert_eq!(IntentId::from_hex(&id.to_hex()[..62]), None);
        assert_eq!(IntentId::from_hex(&"zz".repeat(32)), None);
    }
}
