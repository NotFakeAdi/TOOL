//! Hard rules no execution policy may break.
//!
//! Checked in the planner and re-checked before submission. A policy that
//! would violate one of these fails closed: the attempt is rejected, never
//! silently adjusted.

use std::collections::BTreeSet;

use thiserror::Error;
use tool_types::Pubkey;

use crate::{BundlePlan, TipDecision, TipLimits, TipPlacement};

/// Maximum transactions in one bundle, per the Jito documentation.
pub const MAX_TXS_PER_BUNDLE: usize = 5;

/// Maximum serialized transaction size, in bytes.
pub const MAX_TX_SIZE_BYTES: usize = 1232;

/// Minimum tip the block engine accepts, in lamports.
pub const MIN_TIP_LAMPORTS: u64 = 1_000;

/// A broken invariant.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum InvariantViolation {
    /// Too many transactions in one bundle.
    #[error("bundle has {count} transactions, maximum is {MAX_TXS_PER_BUNDLE}")]
    BundleTooLarge {
        /// How many were planned.
        count: usize,
    },
    /// A transaction exceeds the wire size limit.
    #[error("transaction is {size} bytes, maximum is {MAX_TX_SIZE_BYTES}")]
    TransactionTooLarge {
        /// The offending size.
        size: usize,
    },
    /// An empty bundle.
    #[error("bundle has no members")]
    EmptyBundle,
    /// Tip below the network minimum while still tipping.
    #[error("tip {tip} lamports is below the minimum {MIN_TIP_LAMPORTS}")]
    TipBelowMinimum {
        /// The attempted tip.
        tip: u64,
    },
    /// Tip above the configured cap.
    #[error("tip {tip} lamports exceeds cap {cap}")]
    TipAboveCap {
        /// The attempted tip.
        tip: u64,
        /// The cap it broke.
        cap: u64,
    },
    /// A tip was decided without a destination account.
    #[error("tip decided without a tip account")]
    TipWithoutAccount,
    /// The tip account is resolved through an address lookup table.
    #[error("tip account must not be resolved through an address lookup table")]
    TipAccountInLookupTable,
    /// The tip points at a transaction index that does not exist.
    #[error("tip placement references transaction {index}, bundle has {count}")]
    TipPlacementOutOfRange {
        /// Referenced index.
        index: usize,
        /// Member count.
        count: usize,
    },
    /// Two members write the same account without that being intended.
    #[error("unintended write conflict on {account:?} between bundle members")]
    UnintendedWriteConflict {
        /// The contended account.
        account: Pubkey,
    },
}

/// Check a planned bundle.
///
/// # Errors
/// The first [`InvariantViolation`] found.
pub fn check_plan(plan: &BundlePlan) -> Result<(), InvariantViolation> {
    if plan.members.is_empty() {
        return Err(InvariantViolation::EmptyBundle);
    }
    if plan.members.len() > MAX_TXS_PER_BUNDLE {
        return Err(InvariantViolation::BundleTooLarge {
            count: plan.members.len(),
        });
    }
    for member in &plan.members {
        if member.size_bytes > MAX_TX_SIZE_BYTES {
            return Err(InvariantViolation::TransactionTooLarge {
                size: member.size_bytes,
            });
        }
    }
    check_write_conflicts(plan)
}

/// Check that no two members write the same account unintentionally.
///
/// # Errors
/// [`InvariantViolation::UnintendedWriteConflict`] on the first clash.
fn check_write_conflicts(plan: &BundlePlan) -> Result<(), InvariantViolation> {
    let mut seen: BTreeSet<Pubkey> = BTreeSet::new();
    for member in &plan.members {
        let mut this_tx: BTreeSet<Pubkey> = BTreeSet::new();
        for instruction in &member.message.instructions {
            for meta in instruction
                .instruction
                .accounts
                .iter()
                .filter(|m| m.is_writable)
            {
                this_tx.insert(meta.pubkey);
            }
        }
        for account in this_tx {
            if !seen.insert(account) && !plan.intended_conflicts.contains(&account) {
                return Err(InvariantViolation::UnintendedWriteConflict { account });
            }
        }
    }
    Ok(())
}

/// Check a tip decision against the plan and the caps.
///
/// # Errors
/// The first [`InvariantViolation`] found.
pub fn check_tip(
    plan: &BundlePlan,
    decision: &TipDecision,
    limits: &TipLimits,
) -> Result<(), InvariantViolation> {
    match decision.placement {
        TipPlacement::None => return Ok(()),
        TipPlacement::InTradeTx { tx_index } => {
            if tx_index >= plan.members.len() {
                return Err(InvariantViolation::TipPlacementOutOfRange {
                    index: tx_index,
                    count: plan.members.len(),
                });
            }
        }
        TipPlacement::SeparateTx { .. } => {}
    }

    let tip = decision.amount.get();
    if tip < MIN_TIP_LAMPORTS {
        return Err(InvariantViolation::TipBelowMinimum { tip });
    }
    if tip > limits.max_tip.get() {
        return Err(InvariantViolation::TipAboveCap {
            tip,
            cap: limits.max_tip.get(),
        });
    }

    let Some(account) = decision.account else {
        return Err(InvariantViolation::TipWithoutAccount);
    };
    if plan
        .members
        .iter()
        .any(|m| m.message.resolves_via_lookup_table(&account))
    {
        return Err(InvariantViolation::TipAccountInLookupTable);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PendingAttempt;
    use tool_txfmt::{InstructionDraft, InstructionTag, MessageDraft};
    use tool_types::{IntentId, Lamports, StrategyId};

    fn key(byte: u8) -> Pubkey {
        Pubkey::new([byte; 32])
    }

    fn member(size: usize, writes: &[u8]) -> PendingAttempt {
        let instruction = InstructionDraft {
            instruction: tool_types::tx::Instruction {
                program_id: key(0),
                accounts: writes
                    .iter()
                    .map(|b| tool_types::tx::AccountMeta::writable(key(*b)))
                    .collect(),
                data: Vec::new(),
            },
            lamports: None,
            tag: InstructionTag::Trade,
        };
        PendingAttempt {
            intent_id: IntentId::derive(&StrategyId("s".to_owned()), b"t", 0, 0),
            message: MessageDraft {
                instructions: vec![instruction],
                ..MessageDraft::new(key(200), [0; 32])
            },
            atomic_required: true,
            size_bytes: size,
        }
    }

    fn plan_of(members: Vec<PendingAttempt>) -> BundlePlan {
        BundlePlan {
            members,
            atomic: true,
            intended_conflicts: Vec::new(),
        }
    }

    fn limits(max: u64) -> TipLimits {
        TipLimits {
            max_tip: Lamports::new(max),
        }
    }

    #[test]
    fn a_valid_plan_passes() {
        assert!(check_plan(&plan_of(vec![member(500, &[1]), member(500, &[2])])).is_ok());
    }

    #[test]
    fn an_empty_bundle_is_rejected() {
        assert_eq!(
            check_plan(&plan_of(vec![])),
            Err(InvariantViolation::EmptyBundle)
        );
    }

    #[test]
    fn six_transactions_exceed_the_documented_bundle_limit() {
        let members: Vec<_> = (0..6).map(|i| member(100, &[i])).collect();
        assert_eq!(
            check_plan(&plan_of(members)),
            Err(InvariantViolation::BundleTooLarge { count: 6 })
        );
    }

    #[test]
    fn five_transactions_are_allowed() {
        let members: Vec<_> = (0..5).map(|i| member(100, &[i])).collect();
        assert!(check_plan(&plan_of(members)).is_ok());
    }

    #[test]
    fn an_oversized_transaction_is_rejected() {
        assert_eq!(
            check_plan(&plan_of(vec![member(1233, &[1])])),
            Err(InvariantViolation::TransactionTooLarge { size: 1233 })
        );
        assert!(
            check_plan(&plan_of(vec![member(1232, &[1])])).is_ok(),
            "the limit itself is allowed"
        );
    }

    #[test]
    fn an_unintended_write_conflict_between_members_is_rejected() {
        let err = check_plan(&plan_of(vec![member(100, &[7]), member(100, &[7])]))
            .expect_err("two members writing the same account must be caught");
        assert_eq!(
            err,
            InvariantViolation::UnintendedWriteConflict { account: key(7) }
        );
    }

    #[test]
    fn an_intended_write_conflict_is_allowed() {
        let mut plan = plan_of(vec![member(100, &[7]), member(100, &[7])]);
        plan.intended_conflicts = vec![key(7)];
        assert!(
            check_plan(&plan).is_ok(),
            "a deliberate ordering must remain possible"
        );
    }

    #[test]
    fn the_same_account_written_twice_inside_one_transaction_is_not_a_conflict() {
        let mut single = member(100, &[7]);
        single
            .message
            .instructions
            .push(single.message.instructions[0].clone());
        assert!(check_plan(&plan_of(vec![single])).is_ok());
    }

    #[test]
    fn a_tip_below_the_network_minimum_is_rejected() {
        let plan = plan_of(vec![member(100, &[1])]);
        let decision = TipDecision {
            amount: Lamports::new(999),
            placement: TipPlacement::InTradeTx { tx_index: 0 },
            account: Some(key(9)),
        };
        assert_eq!(
            check_tip(&plan, &decision, &limits(10_000)),
            Err(InvariantViolation::TipBelowMinimum { tip: 999 })
        );
    }

    #[test]
    fn a_tip_without_an_account_is_rejected() {
        let plan = plan_of(vec![member(100, &[1])]);
        let decision = TipDecision {
            amount: Lamports::new(5_000),
            placement: TipPlacement::InTradeTx { tx_index: 0 },
            account: None,
        };
        assert_eq!(
            check_tip(&plan, &decision, &limits(10_000)),
            Err(InvariantViolation::TipWithoutAccount)
        );
    }

    #[test]
    fn a_tip_account_behind_a_lookup_table_is_rejected() {
        let mut attempt = member(100, &[1]);
        attempt.message.lookup_tables = vec![tool_txfmt::LookupTable {
            key: key(8),
            addresses: vec![key(9)],
        }];
        let plan = plan_of(vec![attempt]);
        let decision = TipDecision {
            amount: Lamports::new(5_000),
            placement: TipPlacement::InTradeTx { tx_index: 0 },
            account: Some(key(9)),
        };
        assert_eq!(
            check_tip(&plan, &decision, &limits(10_000)),
            Err(InvariantViolation::TipAccountInLookupTable)
        );
    }

    #[test]
    fn tip_placement_must_reference_a_real_member() {
        let plan = plan_of(vec![member(100, &[1])]);
        let decision = TipDecision {
            amount: Lamports::new(5_000),
            placement: TipPlacement::InTradeTx { tx_index: 3 },
            account: Some(key(9)),
        };
        assert_eq!(
            check_tip(&plan, &decision, &limits(10_000)),
            Err(InvariantViolation::TipPlacementOutOfRange { index: 3, count: 1 })
        );
    }

    #[test]
    fn not_tipping_is_always_valid() {
        let plan = plan_of(vec![member(100, &[1])]);
        assert!(check_tip(&plan, &TipDecision::none(), &limits(0)).is_ok());
    }
}
