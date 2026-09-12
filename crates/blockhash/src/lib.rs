//! Blockhash tracking and expiry.
//!
//! Three rules from `docs/decisions.md` ADR-009 and `docs/05-tx-lifecycle.md`:
//!
//! 1. Blockhashes are taken at **confirmed** commitment. A `processed`
//!    blockhash can belong to a fork that loses, and the transaction then
//!    never lands.
//! 2. A blockhash is valid for **150 blocks**. `last_valid_block_height =
//!    block_height + 150`.
//! 3. **Expiry is decided by block height, never by wall clock.** This is the
//!    rule that makes "may I create a second signature?" answerable, so no
//!    clock appears anywhere in this crate.

use thiserror::Error;
use tool_types::Slot;

/// How many blocks a blockhash remains usable, per Solana's documented
/// transaction expiry rule.
pub const MAX_PROCESSING_AGE: u64 = 150;

/// A blockhash plus the height at which it dies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockhashLease {
    /// The blockhash bytes.
    pub blockhash: [u8; 32],
    /// Block height of the block it came from.
    pub block_height: u64,
    /// Last block height at which a transaction using it can still land.
    pub last_valid_block_height: u64,
    /// Slot it was observed in, for provenance.
    pub observed_slot: Slot,
}

impl BlockhashLease {
    /// Blocks left before expiry. Negative once expired.
    #[must_use]
    pub fn blocks_until_expiry(&self, current_block_height: u64) -> i64 {
        let last = i64::try_from(self.last_valid_block_height).unwrap_or(i64::MAX);
        let current = i64::try_from(current_block_height).unwrap_or(i64::MAX);
        last - current
    }

    /// Whether a transaction using this lease could still land.
    ///
    /// This is the only definition of "expired" in the system: strictly past
    /// `last_valid_block_height`.
    #[must_use]
    pub fn is_expired(&self, current_block_height: u64) -> bool {
        current_block_height > self.last_valid_block_height
    }
}

/// Why a submission was refused.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum BlockhashError {
    /// No block meta has been observed yet.
    #[error("no confirmed blockhash has been observed yet")]
    NoBlockhashYet,
    /// The lease is too close to expiry to be worth sending.
    #[error("blockhash has {remaining} blocks left, below the {margin} block safety margin")]
    TooCloseToExpiry {
        /// Blocks remaining.
        remaining: i64,
        /// Configured margin.
        margin: u64,
    },
    /// The lease is already dead.
    #[error("blockhash expired: height {current} is past {last_valid}")]
    Expired {
        /// Current height.
        current: u64,
        /// The height it died at.
        last_valid: u64,
    },
}

/// Tracks the newest confirmed blockhash and the chain's block height.
///
/// Fed from the ingest stream's block-meta events, so the hot path never makes
/// an RPC call to learn a blockhash.
#[derive(Debug, Default)]
pub struct BlockhashService {
    current: Option<BlockhashLease>,
    current_block_height: u64,
    safety_margin_blocks: u64,
}

impl BlockhashService {
    /// A service that refuses to submit within `safety_margin_blocks` of
    /// expiry.
    ///
    /// The margin exists because a transaction sent at the very edge is likely
    /// to expire in flight, which wastes an opportunity and muddies the
    /// outcome statistics.
    #[must_use]
    pub const fn new(safety_margin_blocks: u64) -> Self {
        Self {
            current: None,
            current_block_height: 0,
            safety_margin_blocks,
        }
    }

    /// Observe a confirmed block.
    ///
    /// Older slots are ignored, so a replayed or out-of-order block cannot
    /// move the chain backwards.
    pub fn observe(&mut self, slot: Slot, block_height: u64, blockhash: [u8; 32]) -> bool {
        if let Some(current) = self.current
            && slot <= current.observed_slot
        {
            return false;
        }
        self.current_block_height = self.current_block_height.max(block_height);
        self.current = Some(BlockhashLease {
            blockhash,
            block_height,
            last_valid_block_height: block_height.saturating_add(MAX_PROCESSING_AGE),
            observed_slot: slot,
        });
        true
    }

    /// Advance the chain height without adopting a new blockhash.
    ///
    /// This models the case the safety margin exists for: the block-meta
    /// stream stalls or lags while height keeps moving (learned from slot
    /// updates or a second stream). The held blockhash then ages towards
    /// expiry, and submission must stop before it dies rather than send a
    /// transaction that cannot land.
    ///
    /// Height never moves backwards.
    pub const fn observe_height(&mut self, block_height: u64) {
        if block_height > self.current_block_height {
            self.current_block_height = block_height;
        }
    }

    /// The chain's current block height as we understand it.
    #[must_use]
    pub const fn current_block_height(&self) -> u64 {
        self.current_block_height
    }

    /// The newest lease, without any usability check.
    #[must_use]
    pub const fn current(&self) -> Option<BlockhashLease> {
        self.current
    }

    /// A lease that is safe to build a transaction against.
    ///
    /// # Errors
    /// [`BlockhashError`] when nothing has been observed, the newest lease has
    /// expired, or it is inside the safety margin.
    pub fn lease_for_submission(&self) -> Result<BlockhashLease, BlockhashError> {
        let lease = self.current.ok_or(BlockhashError::NoBlockhashYet)?;
        if lease.is_expired(self.current_block_height) {
            return Err(BlockhashError::Expired {
                current: self.current_block_height,
                last_valid: lease.last_valid_block_height,
            });
        }
        let remaining = lease.blocks_until_expiry(self.current_block_height);
        if remaining < i64::try_from(self.safety_margin_blocks).unwrap_or(i64::MAX) {
            return Err(BlockhashError::TooCloseToExpiry {
                remaining,
                margin: self.safety_margin_blocks,
            });
        }
        Ok(lease)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(byte: u8) -> [u8; 32] {
        [byte; 32]
    }

    fn service() -> BlockhashService {
        BlockhashService::new(10)
    }

    #[test]
    fn nothing_is_served_before_any_block_is_observed() {
        assert_eq!(
            service().lease_for_submission(),
            Err(BlockhashError::NoBlockhashYet)
        );
    }

    #[test]
    fn validity_is_one_hundred_and_fifty_blocks_past_the_observed_height() {
        let mut service = service();
        service.observe(Slot(100), 1_000, hash(1));
        let lease = service.current().unwrap();
        assert_eq!(lease.last_valid_block_height, 1_150);
    }

    #[test]
    fn a_fresh_lease_is_usable() {
        let mut service = service();
        service.observe(Slot(100), 1_000, hash(1));
        assert_eq!(service.lease_for_submission().unwrap().blockhash, hash(1));
    }

    #[test]
    fn an_older_slot_cannot_move_the_chain_backwards() {
        let mut service = service();
        assert!(service.observe(Slot(200), 2_000, hash(2)));
        assert!(
            !service.observe(Slot(199), 1_900, hash(1)),
            "a replayed older block is ignored"
        );
        assert_eq!(service.current().unwrap().blockhash, hash(2));
        assert_eq!(service.current_block_height(), 2_000);
    }

    #[test]
    fn the_same_slot_twice_is_ignored() {
        let mut service = service();
        service.observe(Slot(200), 2_000, hash(2));
        assert!(!service.observe(Slot(200), 2_000, hash(9)));
        assert_eq!(service.current().unwrap().blockhash, hash(2));
    }

    #[test]
    fn expiry_is_strictly_past_the_last_valid_height() {
        let lease = BlockhashLease {
            blockhash: hash(1),
            block_height: 1_000,
            last_valid_block_height: 1_150,
            observed_slot: Slot(100),
        };
        assert!(!lease.is_expired(1_149));
        assert!(
            !lease.is_expired(1_150),
            "the last valid height is still valid"
        );
        assert!(lease.is_expired(1_151));
    }

    #[test]
    fn blocks_until_expiry_goes_negative_after_death() {
        let lease = BlockhashLease {
            blockhash: hash(1),
            block_height: 1_000,
            last_valid_block_height: 1_150,
            observed_slot: Slot(100),
        };
        assert_eq!(lease.blocks_until_expiry(1_100), 50);
        assert_eq!(lease.blocks_until_expiry(1_150), 0);
        assert_eq!(lease.blocks_until_expiry(1_160), -10);
    }

    #[test]
    fn height_advances_without_adopting_a_blockhash() {
        let mut service = service();
        service.observe(Slot(100), 1_000, hash(1));
        service.observe_height(1_050);
        assert_eq!(service.current_block_height(), 1_050);
        assert_eq!(
            service.current().unwrap().block_height,
            1_000,
            "the lease is unchanged"
        );
    }

    #[test]
    fn height_never_moves_backwards() {
        let mut service = service();
        service.observe_height(500);
        service.observe_height(400);
        assert_eq!(service.current_block_height(), 500);
    }

    #[test]
    fn submission_is_refused_inside_the_safety_margin() {
        // The block-meta stream stalls at height 1_000 while the chain reaches
        // 1_145, leaving 5 blocks of validity against a 10 block margin.
        let mut service = BlockhashService::new(10);
        service.observe(Slot(100), 1_000, hash(1));
        service.observe_height(1_145);
        let err = service
            .lease_for_submission()
            .expect_err("must refuse near expiry");
        assert_eq!(
            err,
            BlockhashError::TooCloseToExpiry {
                remaining: 5,
                margin: 10
            }
        );
    }

    #[test]
    fn an_expired_lease_is_refused_rather_than_served() {
        // The failure this prevents: building a transaction on a blockhash the
        // cluster has already forgotten, which simply never lands.
        let mut service = BlockhashService::new(0);
        service.observe(Slot(100), 1_000, hash(1));
        service.observe_height(1_151);
        assert_eq!(
            service.lease_for_submission(),
            Err(BlockhashError::Expired {
                current: 1_151,
                last_valid: 1_150
            })
        );
    }

    #[test]
    fn a_fresh_blockhash_recovers_a_stalled_service() {
        let mut service = BlockhashService::new(10);
        service.observe(Slot(100), 1_000, hash(1));
        service.observe_height(1_151);
        assert!(service.lease_for_submission().is_err());
        service.observe(Slot(200), 1_151, hash(2));
        assert_eq!(service.lease_for_submission().unwrap().blockhash, hash(2));
    }

    #[test]
    fn a_soak_over_five_thousand_blocks_never_serves_an_unusable_lease() {
        // Acceptance criterion 6, asserted continuously: the chain advances
        // every block while the blockhash is only refreshed every 40, so the
        // margin shrinks and recovers repeatedly.
        let mut service = BlockhashService::new(5);
        service.observe(Slot(0), 0, hash(0));
        let mut refreshed_at = 0u64;
        let mut served = 0u64;
        let mut refused = 0u64;

        for height in 1..=5_000u64 {
            service.observe_height(height);
            if height - refreshed_at >= 40 {
                let byte = u8::try_from(height % 251).unwrap_or(0);
                service.observe(Slot(height), height, hash(byte));
                refreshed_at = height;
            }

            match service.lease_for_submission() {
                Ok(lease) => {
                    served += 1;
                    assert!(
                        !lease.is_expired(service.current_block_height()),
                        "served an expired lease at height {height}"
                    );
                    assert!(
                        lease.blocks_until_expiry(service.current_block_height()) >= 5,
                        "served a lease inside the safety margin at height {height}"
                    );
                }
                Err(_) => refused += 1,
            }
        }

        assert!(served > 0, "the soak must exercise the success path");
        assert_eq!(
            refused, 0,
            "a 40 block refresh interval should never hit the margin"
        );
    }

    #[test]
    fn a_soak_with_a_stalled_stream_refuses_rather_than_serving_a_dead_lease() {
        // Same soak, but the blockhash is never refreshed: every check past
        // height 145 must refuse.
        let mut service = BlockhashService::new(5);
        service.observe(Slot(0), 0, hash(0));
        let mut refused_after_expiry = 0u64;

        for height in 1..=400u64 {
            service.observe_height(height);
            match service.lease_for_submission() {
                Ok(lease) => assert!(
                    lease.blocks_until_expiry(height) >= 5,
                    "served an unusable lease at height {height}"
                ),
                Err(_) if height >= 146 => refused_after_expiry += 1,
                Err(_) => {}
            }
        }

        assert_eq!(
            refused_after_expiry, 255,
            "every height from 146 to 400 must be refused once the lease is dead"
        );
    }
}
