//! Test doubles and fixtures.
//!
//! Nothing may depend on this crate outside `[dev-dependencies]`; `cargo xtask
//! check-deps` fails the build if anything does, so test doubles cannot reach
//! a release binary.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use tool_journal::Syncer;
use tool_types::{Clock, Rng, Slot};

/// A clock the test drives by hand.
#[derive(Debug, Default)]
pub struct FakeClock {
    slot: AtomicU64,
    millis: AtomicU64,
}

impl FakeClock {
    /// Start at a given slot.
    #[must_use]
    pub fn at_slot(slot: u64) -> Self {
        Self {
            slot: AtomicU64::new(slot),
            millis: AtomicU64::new(0),
        }
    }

    /// Advance by `slots`.
    pub fn advance_slots(&self, slots: u64) {
        self.slot.fetch_add(slots, Ordering::SeqCst);
        // ~400ms per slot is a convenience for log readability only; nothing
        // under test may depend on wall-clock time.
        self.millis.fetch_add(slots * 400, Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn slot(&self) -> Slot {
        Slot(self.slot.load(Ordering::SeqCst))
    }

    fn now_millis(&self) -> u64 {
        self.millis.load(Ordering::SeqCst)
    }
}

/// A deterministic RNG (xorshift64*), so replay reproduces choices exactly.
#[derive(Debug)]
pub struct DeterministicRng {
    state: u64,
}

impl DeterministicRng {
    /// Seed it. Zero is remapped, since xorshift cannot leave zero.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0x9E37_79B9_7F4A_7C15
            } else {
                seed
            },
        }
    }
}

impl Rng for DeterministicRng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

/// A syncer that counts calls, and can be told to fail.
///
/// Used to prove the journal syncs *before* returning, and that a failed sync
/// is not treated as a commit.
#[derive(Debug, Default)]
pub struct SpySyncer {
    calls: AtomicUsize,
    fail: bool,
}

impl SpySyncer {
    /// A syncer that succeeds and counts.
    #[must_use]
    pub fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            fail: false,
        }
    }

    /// A syncer that always fails.
    #[must_use]
    pub fn failing() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            fail: true,
        }
    }

    /// How many times `sync` was called.
    #[must_use]
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Syncer for SpySyncer {
    fn sync(&self, _file: &File) -> io::Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            Err(io::Error::other("injected sync failure"))
        } else {
            Ok(())
        }
    }
}

/// A temporary directory removed on drop.
#[derive(Debug)]
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// Create a uniquely named directory under the system temp directory.
    ///
    /// # Panics
    /// If the directory cannot be created, which makes the test unable to run.
    #[must_use]
    pub fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let unique = format!(
            "tool-test-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        let path = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&path).expect("temp dir must be creatable");
        Self { path }
    }

    /// The directory path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// A path inside the directory.
    #[must_use]
    pub fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Best effort: a leftover temp directory must never fail a test.
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_clock_advances_only_when_told() {
        let clock = FakeClock::at_slot(100);
        assert_eq!(clock.slot(), Slot(100));
        clock.advance_slots(5);
        assert_eq!(clock.slot(), Slot(105));
    }

    #[test]
    fn deterministic_rng_reproduces_its_sequence() {
        let mut a = DeterministicRng::new(42);
        let mut b = DeterministicRng::new(42);
        let left: Vec<u64> = (0..8).map(|_| a.next_u64()).collect();
        let right: Vec<u64> = (0..8).map(|_| b.next_u64()).collect();
        assert_eq!(left, right, "same seed must give the same sequence");
    }

    #[test]
    fn deterministic_rng_differs_across_seeds() {
        let mut a = DeterministicRng::new(1);
        let mut b = DeterministicRng::new(2);
        assert_ne!(a.next_u64(), b.next_u64());
    }

    #[test]
    fn temp_dir_is_removed_on_drop() {
        let path = {
            let dir = TempDir::new("drop");
            std::fs::write(dir.join("f"), b"x").unwrap();
            dir.path().to_path_buf()
        };
        assert!(!path.exists(), "temp dir should be gone after drop");
    }
}
