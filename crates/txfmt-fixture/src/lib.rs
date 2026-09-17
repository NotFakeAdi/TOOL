//! A transaction format implemented outside the core crates.
//!
//! This crate is the **acceptance evidence for ADR-027**: it adds a format
//! whose fee is a message-level lamport amount, and the tests show that the
//! shipping fee policy and the signer work with it unchanged.
//!
//! If adding a format ever required editing `tool-strategy`, `tool-risk`,
//! `tool-signer` or `tool-execution`, the abstraction has leaked and these
//! tests are where that shows up.
//!
//! Test-only: `cargo xtask check` fails the build if any shipping crate
//! depends on it.

use tool_txfmt::{
    CompileError, Compiled, FeeEncoding, FeeError, FormatId, MessageDraft, TransactionFormat,
    V1Format,
};
use tool_types::Lamports;

/// A format that carries its fee as an absolute lamport amount in the
/// message. It reuses the v1 wire layout, but is its own format as far as the
/// rest of the workspace can tell.
#[derive(Clone, Copy, Debug, Default)]
pub struct MessageLevelFeeFormat;

impl TransactionFormat for MessageLevelFeeFormat {
    fn id(&self) -> FormatId {
        FormatId::Other("fixture-message-level-fee")
    }

    fn supports(&self, encoding: &FeeEncoding) -> bool {
        matches!(encoding, FeeEncoding::MessageLevelFee { .. })
    }

    fn encode_fee(
        &self,
        priority_budget: Lamports,
        _measured_cu: Option<u32>,
    ) -> Result<FeeEncoding, FeeError> {
        // The budget is the fee field; the rest of the encoding is v1's.
        V1Format.encode_fee(priority_budget, _measured_cu)
    }

    fn fee_of_encoding(
        &self,
        encoding: &FeeEncoding,
        signatures: u32,
    ) -> Result<Lamports, FeeError> {
        match encoding {
            FeeEncoding::MessageLevelFee {
                priority_fee_lamports,
                ..
            } => self
                .base_fee(signatures)
                .get()
                .checked_add(*priority_fee_lamports)
                .map(Lamports::new)
                .ok_or(FeeError::Overflow),
            // An encoding this format does not understand is refused, not
            // guessed at. `FeeEncoding` is non-exhaustive for this reason.
            _ => Err(FeeError::UnsupportedEncoding { format: self.id() }),
        }
    }

    fn apply_fee(&self, message: &mut MessageDraft, encoding: FeeEncoding) -> Result<(), FeeError> {
        if !self.supports(&encoding) {
            return Err(FeeError::UnsupportedEncoding { format: self.id() });
        }
        message.fee = Some(encoding);
        Ok(())
    }

    fn compile(&self, message: &MessageDraft) -> Result<Compiled, CompileError> {
        V1Format.compile(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tool_fees::{Congestion, FeeCtx, FeeIntent, FeePolicy, TieredFeePolicy, Urgency};
    use tool_signer::{
        ApprovedPlan, InstructionFingerprint, JournalCheck, LocalSigner, PolicyRejection,
        RateLimit, SignRequest, SignedTransaction, SigningKey,
    };
    use tool_txfmt::{InstructionDraft, InstructionTag};
    use tool_types::tx::{AccountMeta, Instruction};
    use tool_types::{IntentId, Pubkey, Slot, StrategyId};

    struct Journaled;
    impl JournalCheck for Journaled {
        fn is_journaled(&self, _: &IntentId, _: u32) -> bool {
            true
        }
    }

    fn key() -> SigningKey {
        SigningKey::from_seed(&[1; 32])
    }

    fn trade() -> InstructionDraft {
        InstructionDraft {
            instruction: Instruction {
                program_id: Pubkey::new([10; 32]),
                accounts: vec![
                    AccountMeta {
                        pubkey: key().pubkey(),
                        is_signer: true,
                        is_writable: true,
                    },
                    AccountMeta::writable(Pubkey::new([20; 32])),
                ],
                data: vec![1, 2, 3],
            },
            lamports: None,
            tag: InstructionTag::Trade,
        }
    }

    fn plan(max_fee: u64) -> ApprovedPlan {
        ApprovedPlan {
            intent_id: IntentId::derive(&StrategyId("s".to_owned()), b"t", 0, 0),
            attempt: 0,
            allowed_signers: vec![key().pubkey()],
            program_allowlist: vec![Pubkey::new([10; 32])],
            approved: vec![InstructionFingerprint::of(&trade())],
            max_fee: Lamports::new(max_fee),
            max_tip: Lamports::new(0),
            tip_accounts: vec![],
            max_system_outflow: Lamports::new(0),
        }
    }

    fn message(priority: u64) -> MessageDraft {
        let mut message = MessageDraft::new(key().pubkey(), [7; 32]);
        message.instructions.push(trade());
        MessageLevelFeeFormat
            .apply_fee(
                &mut message,
                MessageLevelFeeFormat
                    .encode_fee(Lamports::new(priority), None)
                    .unwrap(),
            )
            .unwrap();
        message
    }

    fn sign(
        plan: &ApprovedPlan,
        message: &MessageDraft,
    ) -> Result<SignedTransaction, PolicyRejection> {
        LocalSigner::new(
            vec![key()],
            RateLimit {
                max_signatures: 10,
                window_slots: 10,
            },
            None,
        )
        .sign(
            &SignRequest {
                plan,
                draft: message,
                format: &MessageLevelFeeFormat,
                slot: Slot(1),
                block_height: 1,
                last_valid_block_height: 150,
            },
            &Journaled,
        )
    }

    #[test]
    fn the_unchanged_fee_policy_plans_for_this_new_format() {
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
        let plan = TieredFeePolicy::default()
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
        let plan = TieredFeePolicy::default().plan(&intent, &ctx).unwrap();
        assert!(
            plan.expected_fee.get() <= 30_000,
            "cap must hold: {}",
            plan.expected_fee.get()
        );
    }

    #[test]
    fn the_unchanged_signer_signs_a_message_in_this_format() {
        let signed = sign(&plan(30_000), &message(20_000))
            .expect("the signer must work with a format it has never heard of");
        assert!(tool_signer::verify(
            &key().pubkey(),
            &signed.compiled.message,
            &signed.signature()
        ));
    }

    #[test]
    fn the_signer_still_enforces_the_cap_under_the_new_format() {
        let err = sign(&plan(30_000), &message(500_000))
            .expect_err("fee above cap must be refused regardless of format");
        assert!(err.to_string().contains("exceeds cap"), "got {err}");
    }

    #[test]
    fn each_format_refuses_the_other_format_encoding() {
        let fixture = MessageLevelFeeFormat;
        let v0 = tool_txfmt::V0Format;
        let compute_budget = v0.encode_fee(Lamports::new(1_000), None).unwrap();
        let message_level = fixture.encode_fee(Lamports::new(1_000), None).unwrap();
        assert!(!fixture.supports(&compute_budget));
        assert!(!v0.supports(&message_level));
        assert!(fixture.fee_of_encoding(&compute_budget, 1).is_err());
        assert!(v0.fee_of_encoding(&message_level, 1).is_err());
    }
}
