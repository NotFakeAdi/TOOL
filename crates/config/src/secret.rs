//! Secret handling: references, never values.
//!
//! The config file names *where* a secret lives. It never contains one. The
//! types here exist so that a secret which does pass through memory cannot be
//! printed, logged or serialized by accident.

use core::fmt;

use serde::Deserialize;

/// A pointer to a secret held outside the configuration.
///
/// `keystore_id` identifies a key inside the encrypted keystore. It is not a
/// key, and resolving it is the engine's job at startup.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretRef {
    /// Path to the encrypted store holding the secret.
    pub store_path: String,
    /// Identifier of the entry inside that store.
    pub entry_id: String,
}

impl fmt::Debug for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The path and id are not secrets, but printing them invites copying
        // them into tickets and screenshots. Name the entry, not the location.
        write!(f, "SecretRef(entry={})", self.entry_id)
    }
}

/// A secret value in memory, with no way to print or serialize it.
///
/// Deliberately not `Serialize`, not `Display`, and its `Debug` is redacted.
/// Construct only from a resolved secret; drop as early as possible.
#[derive(Clone, PartialEq, Eq)]
pub struct Redacted<T>(T);

impl<T> Redacted<T> {
    /// Wrap a value so it cannot be printed.
    pub const fn new(value: T) -> Self {
        Self(value)
    }

    /// Borrow the inner value. Every call site is an audit point.
    pub const fn expose(&self) -> &T {
        &self.0
    }
}

impl<T> fmt::Debug for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Redacted(<hidden>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_debug_never_prints_the_value() {
        let secret = Redacted::new("super-secret-passphrase".to_owned());
        let printed = format!("{secret:?}");
        assert_eq!(printed, "Redacted(<hidden>)");
        assert!(
            !printed.contains("super-secret"),
            "the secret leaked into Debug output: {printed}"
        );
    }

    #[test]
    fn redacted_still_allows_deliberate_access() {
        let secret = Redacted::new(7u8);
        assert_eq!(*secret.expose(), 7);
    }

    #[test]
    fn secret_ref_debug_does_not_print_the_store_path() {
        let reference = SecretRef {
            store_path: "/home/op/.keystore/prod.age".to_owned(),
            entry_id: "trading-1".to_owned(),
        };
        let printed = format!("{reference:?}");
        assert!(
            printed.contains("trading-1"),
            "should name the entry: {printed}"
        );
        assert!(
            !printed.contains(".keystore"),
            "should not print the store path: {printed}"
        );
    }
}
