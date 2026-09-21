//! Wallets: ownership, per-wallet actors and failure isolation.
//!
//! **Ownership.** Exactly one engine trades a wallet. Each engine takes an
//! exclusive lease per wallet before loading it: [`FileLease`] holds an OS
//! file lock on a shared state directory (one host), and deployments with
//! several hosts use a Postgres advisory lock (`tool-persist`). A wallet
//! whose lease is held elsewhere is not loaded. [`partition`] assigns wallets
//! to engines deterministically so a fleet agrees without coordination.
//!
//! **Actors.** Each wallet executes one attempt at a time; approved trades
//! queue behind it in order. A wallet that fails repeatedly is isolated
//! (its own kill switch), leaving other wallets trading.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use tool_types::{IntentId, Mode, Pubkey, Slot, WalletId};

/// Why a lease could not be taken.
#[derive(Debug, thiserror::Error)]
pub enum LeaseError {
    /// Another process holds it.
    #[error("wallet {0} is owned by another engine")]
    Held(String),
    /// Filesystem failure.
    #[error("lease io: {0}")]
    Io(#[from] std::io::Error),
}

/// An exclusive hold on a wallet, released on drop.
#[derive(Debug)]
pub struct LeaseGuard {
    _file: File,
    /// Path of the lock file.
    pub path: PathBuf,
}

/// File-lock leases in a directory shared by every engine on a host.
#[derive(Clone, Debug)]
pub struct FileLease {
    dir: PathBuf,
}

impl FileLease {
    /// Leases under `dir`.
    #[must_use]
    pub fn new(dir: impl AsRef<Path>) -> Self {
        Self {
            dir: dir.as_ref().to_path_buf(),
        }
    }

    /// Take the lease for `wallet`, recording `engine` as owner.
    ///
    /// # Errors
    /// [`LeaseError::Held`] when another holder exists.
    pub fn acquire(&self, wallet: &Pubkey, engine: &str) -> Result<LeaseGuard, LeaseError> {
        std::fs::create_dir_all(&self.dir)?;
        let name = blake3::hash(wallet.as_bytes()).to_hex();
        let path = self.dir.join(format!("wallet-{}.lock", &name[..32]));
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(LeaseError::Held(name[..16].to_owned()));
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(LeaseError::Io(e)),
        }
        file.set_len(0)?;
        file.write_all(engine.as_bytes())?;
        file.sync_all()?;
        Ok(LeaseGuard { _file: file, path })
    }
}

/// Which engine (index into `engines`) owns `wallet`: rendezvous hashing,
/// so adding or removing an engine moves only that engine's wallets.
#[must_use]
pub fn partition(wallet: &Pubkey, engines: &[String]) -> Option<usize> {
    engines
        .iter()
        .enumerate()
        .max_by_key(|(_, e)| {
            let mut h = blake3::Hasher::new();
            h.update(e.as_bytes());
            h.update(wallet.as_bytes());
            *h.finalize().as_bytes()
        })
        .map(|(i, _)| i)
}

/// Per-wallet configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalletSpec {
    /// Id.
    pub id: WalletId,
    /// Address.
    pub pubkey: Pubkey,
    /// Label.
    pub label: String,
    /// Highest mode trades from this wallet may run in.
    pub max_mode: Mode,
    /// Queue depth before new approvals are refused.
    pub max_queue: usize,
}

/// Health of a wallet actor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WalletHealth {
    /// Trading.
    Healthy,
    /// Isolated after failures or drift; needs an operator.
    Isolated(String),
    /// Kill switch engaged.
    Killed,
}

/// A queued unit of work: one attempt of one or more legs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Queued<T> {
    /// The work.
    pub work: T,
    /// When it was approved.
    pub approved_slot: Slot,
}

/// Why work was not accepted.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ActorRefusal {
    /// Unknown wallet.
    #[error("wallet not loaded")]
    Unknown,
    /// Not healthy.
    #[error("wallet not healthy: {0:?}")]
    Unhealthy(WalletHealth),
    /// Queue full.
    #[error("wallet queue full")]
    QueueFull,
}

/// One wallet's actor.
#[derive(Clone, Debug)]
pub struct WalletActor<T> {
    /// Configuration.
    pub spec: WalletSpec,
    /// Health.
    pub health: WalletHealth,
    /// The in-flight attempt.
    pub inflight: Option<(IntentId, u32)>,
    queue: VecDeque<Queued<T>>,
    consecutive_failures: u32,
}

impl<T> WalletActor<T> {
    /// Queue depth.
    #[must_use]
    pub fn queued(&self) -> usize {
        self.queue.len()
    }
}

/// Every loaded wallet.
#[derive(Clone, Debug)]
pub struct Wallets<T> {
    actors: BTreeMap<WalletId, WalletActor<T>>,
    isolate_after: u32,
}

impl<T> Wallets<T> {
    /// Actors for `specs`; a wallet is isolated after `isolate_after`
    /// consecutive failed attempts.
    #[must_use]
    pub fn new(specs: Vec<WalletSpec>, isolate_after: u32) -> Self {
        Self {
            actors: specs
                .into_iter()
                .map(|spec| {
                    (
                        spec.id,
                        WalletActor {
                            spec,
                            health: WalletHealth::Healthy,
                            inflight: None,
                            queue: VecDeque::new(),
                            consecutive_failures: 0,
                        },
                    )
                })
                .collect(),
            isolate_after: isolate_after.max(1),
        }
    }

    /// An actor.
    #[must_use]
    pub fn get(&self, id: WalletId) -> Option<&WalletActor<T>> {
        self.actors.get(&id)
    }

    /// Every actor.
    pub fn iter(&self) -> impl Iterator<Item = &WalletActor<T>> {
        self.actors.values()
    }

    /// Queue work.
    ///
    /// # Errors
    /// [`ActorRefusal`].
    pub fn enqueue(&mut self, wallet: WalletId, work: T, slot: Slot) -> Result<(), ActorRefusal> {
        let a = self.actors.get_mut(&wallet).ok_or(ActorRefusal::Unknown)?;
        if a.health != WalletHealth::Healthy {
            return Err(ActorRefusal::Unhealthy(a.health.clone()));
        }
        if a.queue.len() >= a.spec.max_queue {
            return Err(ActorRefusal::QueueFull);
        }
        a.queue.push_back(Queued {
            work,
            approved_slot: slot,
        });
        Ok(())
    }

    /// Work ready to start: the head of each idle, healthy wallet's queue.
    pub fn ready(&mut self) -> Vec<(WalletId, Queued<T>)> {
        let mut out = Vec::new();
        for (id, a) in &mut self.actors {
            if a.inflight.is_none()
                && a.health == WalletHealth::Healthy
                && let Some(q) = a.queue.pop_front()
            {
                out.push((*id, q));
            }
        }
        out
    }

    /// Whether a wallet could start work now: known, healthy and idle.
    #[must_use]
    pub fn available(&self, wallet: WalletId) -> bool {
        self.actors
            .get(&wallet)
            .is_some_and(|a| a.inflight.is_none() && a.health == WalletHealth::Healthy)
    }

    /// Put work taken by [`Self::ready`] back at the head of its queue (a
    /// multi-wallet group waiting for its other wallets).
    pub fn requeue_front(&mut self, wallet: WalletId, queued: Queued<T>) {
        if let Some(a) = self.actors.get_mut(&wallet) {
            a.queue.push_front(queued);
        }
    }

    /// Drain everything queued for a wallet (kill, isolation, flatten).
    pub fn drain(&mut self, wallet: WalletId) -> Vec<Queued<T>> {
        self.actors
            .get_mut(&wallet)
            .map(|a| a.queue.drain(..).collect())
            .unwrap_or_default()
    }

    /// Mark an attempt started.
    pub fn started(&mut self, wallet: WalletId, attempt: (IntentId, u32)) {
        if let Some(a) = self.actors.get_mut(&wallet) {
            a.inflight = Some(attempt);
        }
    }

    /// Mark the in-flight attempt finished. Returns `true` if this failure
    /// isolated the wallet.
    pub fn finished(&mut self, wallet: WalletId, success: bool, reason: &str) -> bool {
        let Some(a) = self.actors.get_mut(&wallet) else {
            return false;
        };
        a.inflight = None;
        if success {
            a.consecutive_failures = 0;
            return false;
        }
        a.consecutive_failures += 1;
        if a.consecutive_failures >= self.isolate_after && a.health == WalletHealth::Healthy {
            a.health = WalletHealth::Isolated(format!(
                "{} consecutive failures; last: {reason}",
                a.consecutive_failures
            ));
            return true;
        }
        false
    }

    /// Isolate a wallet (drift, operator).
    pub fn isolate(&mut self, wallet: WalletId, reason: String) {
        if let Some(a) = self.actors.get_mut(&wallet)
            && a.health == WalletHealth::Healthy
        {
            a.health = WalletHealth::Isolated(reason);
        }
    }

    /// Engage a wallet's kill switch.
    pub fn kill(&mut self, wallet: WalletId) {
        if let Some(a) = self.actors.get_mut(&wallet) {
            a.health = WalletHealth::Killed;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(id: u32) -> WalletSpec {
        WalletSpec {
            id: WalletId(id),
            pubkey: Pubkey::new([u8::try_from(id).unwrap(); 32]),
            label: format!("w{id}"),
            max_mode: Mode::Paper,
            max_queue: 2,
        }
    }

    #[test]
    fn a_lease_is_exclusive_until_dropped() {
        let dir = std::env::temp_dir().join(format!("tool-lease-{}", std::process::id()));
        let lease = FileLease::new(&dir);
        let w = Pubkey::new([7; 32]);
        let held = lease.acquire(&w, "engine-a").unwrap();
        assert!(matches!(
            lease.acquire(&w, "engine-b"),
            Err(LeaseError::Held(_))
        ));
        assert!(lease.acquire(&Pubkey::new([8; 32]), "engine-b").is_ok());
        drop(held);
        assert!(lease.acquire(&w, "engine-b").is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn partitioning_is_deterministic_and_moves_only_the_removed_engines_wallets() {
        let engines: Vec<String> = ["a", "b", "c"].iter().map(|s| (*s).to_owned()).collect();
        let wallets: Vec<Pubkey> = (0..64).map(|i| Pubkey::new([i; 32])).collect();
        let before: Vec<usize> = wallets
            .iter()
            .map(|w| partition(w, &engines).unwrap())
            .collect();
        assert_eq!(
            before,
            wallets
                .iter()
                .map(|w| partition(w, &engines).unwrap())
                .collect::<Vec<_>>()
        );
        assert!((0..3).all(|e| before.contains(&e)));
        let fewer = vec!["a".to_owned(), "c".to_owned()];
        for (w, b) in wallets.iter().zip(&before) {
            let now = &fewer[partition(w, &fewer).unwrap()];
            if *b != 1 {
                assert_eq!(
                    *now, engines[*b],
                    "a wallet not on the removed engine moved"
                );
            }
        }
    }

    #[test]
    fn one_attempt_per_wallet_and_failures_isolate_only_that_wallet() {
        let mut w: Wallets<&str> = Wallets::new(vec![spec(1), spec(2)], 2);
        w.enqueue(WalletId(1), "a1", Slot(1)).unwrap();
        w.enqueue(WalletId(1), "a2", Slot(1)).unwrap();
        assert_eq!(
            w.enqueue(WalletId(1), "a3", Slot(1)),
            Err(ActorRefusal::QueueFull)
        );
        w.enqueue(WalletId(2), "b1", Slot(1)).unwrap();
        let ready = w.ready();
        assert_eq!(ready.len(), 2);
        let id = IntentId::from_bytes([1; 32]);
        w.started(WalletId(1), (id, 0));
        w.started(WalletId(2), (id, 0));
        assert!(w.ready().is_empty(), "both busy");
        assert!(!w.finished(WalletId(1), false, "expired"));
        assert_eq!(w.ready().len(), 1);
        w.started(WalletId(1), (id, 1));
        assert!(w.finished(WalletId(1), false, "slippage"));
        assert!(matches!(
            w.get(WalletId(1)).unwrap().health,
            WalletHealth::Isolated(_)
        ));
        assert!(matches!(
            w.enqueue(WalletId(1), "x", Slot(2)),
            Err(ActorRefusal::Unhealthy(_))
        ));
        assert!(!w.finished(WalletId(2), true, ""));
        assert!(w.enqueue(WalletId(2), "b2", Slot(2)).is_ok());
    }

    #[test]
    fn requeued_work_keeps_its_place_and_availability_means_idle_and_healthy() {
        let mut w: Wallets<&str> = Wallets::new(vec![spec(1), spec(2)], 2);
        w.enqueue(WalletId(1), "group", Slot(1)).unwrap();
        w.enqueue(WalletId(1), "later", Slot(1)).unwrap();
        let (wallet, queued) = w.ready().into_iter().next().unwrap();
        assert_eq!(queued.work, "group");
        // Waiting for a co-wallet: back at the head, ahead of later work.
        w.requeue_front(wallet, queued);
        assert_eq!(w.get(WalletId(1)).unwrap().queued(), 2);
        assert_eq!(w.ready()[0].1.work, "group");

        assert!(w.available(WalletId(2)));
        w.started(WalletId(2), (IntentId::from_bytes([2; 32]), 0));
        assert!(!w.available(WalletId(2)), "busy");
        w.finished(WalletId(2), true, "");
        assert!(w.available(WalletId(2)));
        w.isolate(WalletId(2), "drift".into());
        assert!(!w.available(WalletId(2)), "unhealthy");
        assert!(!w.available(WalletId(9)), "unknown");
    }
}
