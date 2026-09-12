//! A second transaction format, implemented outside the core crates.
//!
//! This crate is the **acceptance evidence for ADR-027**: it adds a format
//! whose fees are a message-level lamport amount — the shape Solana documents
//! for a future message version — and the tests show that the fee policy and
//! the signer work with it unchanged.
//!
//! If adding a format ever required editing `tool-strategy`, `tool-risk`,
//! `tool-signer` or `tool-execution`, the abstraction has leaked and these
//! tests are where that shows up.
//!
//! Test-only: `cargo xtask check-deps` fails the build if any shipping crate
//! depends on it.

use tool_txfmt::{FeeEncoding, FeeError, FormatId, MessageDraft, TransactionFormat};
use tool_types::Lamports;

/// Base fee per signature for this fixture format.
const BASE_FEE_PER_SIGNATURE: u64 = 5_000;

/// A format that carries its fee as an absolute lamport amount in the message.
#[derive(Clone, Copy, Debug, Default)]
pub struct MessageLevelFeeFormat;

impl TransactionFormat for MessageLevelFeeFormat {
    fn id(&self) -> FormatId {
        FormatId::Other("fixture-message-level-fee")
    }

    fn supports(&self, encoding: &FeeEncoding) -> bool {
        matches!(encoding, FeeEncoding::MessageLevelFee { .. })
    }

    fn base_fee(&self, signatures: u32) -> Lamports {
        Lamports::new(u64::from(signatures).saturating_mul(BASE_FEE_PER_SIGNATURE))
    }

    fn encode_fee(
        &self,
        priority_budget: Lamports,
        _measured_cu: Option<u32>,
    ) -> Result<FeeEncoding, FeeError> {
        // No compute-unit arithmetic: the budget *is* the fee field. This is
        // the whole reason fee amounts cross module boundaries in lamports.
        Ok(FeeEncoding::MessageLevelFee {
            max_fee_lamports: priority_budget.get(),
        })
    }

    fn fee_of_encoding(
        &self,
        encoding: &FeeEncoding,
        signatures: u32,
    ) -> Result<Lamports, FeeError> {
        match encoding {
            FeeEncoding::MessageLevelFee { max_fee_lamports } => {
                let base = self.base_fee(signatures).get();
                base.checked_add(*max_fee_lamports)
                    .map(Lamports::new)
                    .ok_or(FeeError::Overflow)
            }
            // An encoding this format does not understand is refused, not
            // guessed at. `FeeEncoding` is non-exhaustive precisely so that a
            // future variant cannot be silently mishandled here.
            _ => Err(FeeError::UnsupportedEncoding { format: self.id() }),
        }
    }

    fn apply_fee(&self, message: &mut MessageDraft, encoding: FeeEncoding) -> Result<(), FeeError> {
        if !self.supports(&encoding) {
            return Err(FeeError::UnsupportedEncoding { format: self.id() });
        }
        // No scaffolding instruction is added: that difference between formats
        // is exactly what the abstraction hides.
        message.fee = Some(encoding);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tool_fees::{Congestion, FeeCtx, FeeIntent, FeePolicy, TieredFeePolicy, Urgency};
    use tool_signer::{ApprovedPlan, InstructionFingerprint, JournalCheck, SignerPolicy};
    use tool_txfmt::{InstructionDraft, InstructionTag};
    use tool_types::{IntentId, Pubkey, StrategyId};

    struct Journaled;
    impl JournalCheck for Journaled {
        fn is_journaled(&self, _intent_id: &IntentId) -> bool {
            true
        }
    }

    fn trade() -> InstructionDraft {
        InstructionDraft {
            program: Pubkey::new([10; 32]),
            writable: vec![Pubkey::new([20; 32])],
            readonly: vec![],
            data: vec![1, 2, 3],
            lamports: None,
            tag: InstructionTag::Trade,
        }
    }

    #[test]
    fn the_unchanged_fee_policy_plans_for_this_new_format() {
        // The policy under test is the shipping one from tool-fees. It was not
        // modified to know about this format.
        let policy = TieredFeePolicy::default();
        let ctx = FeeCtx {
            format: &MessageLevelFeeFormat,
            congestion: Congestion {
                typical_priority_fee: Lamports::new(20_000),
            },
        };
        let intent = FeeIntent {
            urgency: Urgency::Elevated,
            max_total_fee: Lamports::new(100_000),
            measured_cu: None,
            signatures: 1,
        };

        let plan = policy
            .plan(&intent, &ctx)
            .expect("the policy must work with any format");
        assert!(
            matches!(plan.encoding, FeeEncoding::MessageLevelFee { .. }),
            "got {:?}",
            plan.encoding
        );
        assert_eq!(
            plan.expected_fee.get(),
            5_000 + 40_000,
            "base plus 2x the observed level"
        );
        assert!(plan.expected_fee.get() <= plan.max_fee.get());
    }

    #[test]
    fn the_cap_still_binds_under_the_new_format() {
        let policy = TieredFeePolicy::default();
        let ctx = FeeCtx {
            format: &MessageLevelFeeFormat,
            congestion: Congestion {
                typical_priority_fee: Lamports::new(10_000_000),
            },
        };
        let intent = FeeIntent {
            urgency: Urgency::Critical,
            max_total_fee: Lamports::new(30_000),
            measured_cu: None,
            signatures: 1,
        };
        let plan = policy.plan(&intent, &ctx).unwrap();
        assert!(
            plan.expected_fee.get() <= 30_000,
            "cap must hold: {}",
            plan.expected_fee.get()
        );
    }

    #[test]
    fn the_unchanged_signer_revalidates_a_message_in_this_format() {
        // The signer bounds the fee by asking the format, so it needs no
        // knowledge of how the fee is expressed.
        let format = MessageLevelFeeFormat;
        let mut message = MessageDraft {
            signers: vec![Pubkey::new([1; 32])],
            instructions: vec![trade()],
            lookup_table_accounts: vec![],
            fee: None,
        };
        format
            .apply_fee(
                &mut message,
                FeeEncoding::MessageLevelFee {
                    max_fee_lamports: 20_000,
                },
            )
            .unwrap();

        let plan = ApprovedPlan {
            intent_id: IntentId::derive(&StrategyId("s".to_owned()), b"t", 0, 0),
            allowed_signers: vec![Pubkey::new([1; 32])],
            program_allowlist: vec![Pubkey::new([10; 32])],
            approved: vec![InstructionFingerprint::of(&trade())],
            max_fee: Lamports::new(30_000),
            max_tip: Lamports::new(0),
            tip_accounts: vec![],
        };

        let policy = SignerPolicy::new();
        assert!(
            policy
                .revalidate(&plan, &message, &format, &Journaled)
                .is_ok(),
            "the signer must work with a format it has never heard of"
        );
    }

    #[test]
    fn the_signer_still_enforces_the_cap_under_the_new_format() {
        let format = MessageLevelFeeFormat;
        let mut message = MessageDraft {
            signers: vec![Pubkey::new([1; 32])],
            instructions: vec![trade()],
            lookup_table_accounts: vec![],
            fee: None,
        };
        format
            .apply_fee(
                &mut message,
                FeeEncoding::MessageLevelFee {
                    max_fee_lamports: 500_000,
                },
            )
            .unwrap();

        let plan = ApprovedPlan {
            intent_id: IntentId::derive(&StrategyId("s".to_owned()), b"t", 0, 0),
            allowed_signers: vec![Pubkey::new([1; 32])],
            program_allowlist: vec![Pubkey::new([10; 32])],
            approved: vec![InstructionFingerprint::of(&trade())],
            max_fee: Lamports::new(30_000),
            max_tip: Lamports::new(0),
            tip_accounts: vec![],
        };

        let err = SignerPolicy::new()
            .revalidate(&plan, &message, &format, &Journaled)
            .expect_err("fee above cap must be refused regardless of format");
        assert!(err.to_string().contains("exceeds cap"), "got {err}");
    }

    #[test]
    fn each_format_refuses_the_other_format_encoding() {
        let fixture = MessageLevelFeeFormat;
        let v0 = tool_txfmt::V0Format;
        // Each encoding is produced by its own format, so this test never
        // spells out another format's internals.
        let compute_budget = v0.encode_fee(Lamports::new(1_000), None).unwrap();
        let message_level = fixture.encode_fee(Lamports::new(1_000), None).unwrap();

        assert!(!fixture.supports(&compute_budget));
        assert!(!v0.supports(&message_level));
        assert!(fixture.fee_of_encoding(&compute_budget, 1).is_err());
        assert!(v0.fee_of_encoding(&message_level, 1).is_err());
    }
}
