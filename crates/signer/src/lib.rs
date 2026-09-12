//! The signing boundary.
//!
//! This is the hard security boundary. Its job is not to decide whether a
//! trade is wise — risk does that — but to answer one question:
//!
//! > *Is the message I am about to sign the one that was approved?*
//!
//! It re-derives the answer itself rather than trusting the caller, so a bug
//! anywhere between risk approval and signing cannot produce a signature over
//! something unapproved. The only differences it tolerates between the
//! approved plan and the final message are compute-budget instructions and a
//! tip within cap to an allowlisted account.

pub mod key;

use thiserror::Error;
use tool_txfmt::{FeeError, InstructionDraft, InstructionTag, MessageDraft, TransactionFormat};
use tool_types::{IntentId, Lamports, Pubkey};

pub use key::SigningKey;

/// A fingerprint of an approved instruction.
///
/// Compared by value, so a changed account, a changed program or changed data
/// all make the instruction unrecognised.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionFingerprint {
    /// Target program.
    pub program: Pubkey,
    /// Accounts written.
    pub writable: Vec<Pubkey>,
    /// Accounts read.
    pub readonly: Vec<Pubkey>,
    /// Hash of the instruction data.
    pub data_hash: [u8; 32],
    /// Lamports moved, if any.
    pub lamports: Option<u64>,
}

impl InstructionFingerprint {
    /// Fingerprint an instruction.
    #[must_use]
    pub fn of(instruction: &InstructionDraft) -> Self {
        Self {
            program: instruction.program,
            writable: instruction.writable.clone(),
            readonly: instruction.readonly.clone(),
            data_hash: *blake3_hash(&instruction.data).as_bytes(),
            lamports: instruction.lamports,
        }
    }
}

fn blake3_hash(data: &[u8]) -> blake3::Hash {
    blake3::hash(data)
}

/// What risk approved, and the bounds the signer must hold to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovedPlan {
    /// The intent this plan belongs to.
    pub intent_id: IntentId,
    /// Accounts permitted to sign.
    pub allowed_signers: Vec<Pubkey>,
    /// Programs permitted to appear.
    pub program_allowlist: Vec<Pubkey>,
    /// Instructions that were approved, fingerprinted.
    pub approved: Vec<InstructionFingerprint>,
    /// Maximum total fee, in lamports.
    pub max_fee: Lamports,
    /// Maximum tip, in lamports.
    pub max_tip: Lamports,
    /// Accounts a tip may be sent to.
    pub tip_accounts: Vec<Pubkey>,
}

/// Why the signer refused.
///
/// Every variant is an alert: policy should never fire in normal operation.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum PolicyRejection {
    /// No journal record exists for this intent.
    #[error("intent {0} has no journal record; refusing to sign")]
    NotJournaled(String),
    /// The kill switch is engaged.
    #[error("kill switch engaged")]
    KillSwitchEngaged,
    /// A signer appeared that the plan did not allow.
    #[error("message requires an unapproved signer {0:?}")]
    UnexpectedSigner(Pubkey),
    /// An instruction appeared that was neither approved nor an allowed
    /// addition.
    #[error(
        "message contains an instruction that was not approved ({tag:?} targeting {program:?})"
    )]
    UnapprovedInstruction {
        /// Its classification.
        tag: InstructionTag,
        /// Its target program.
        program: Pubkey,
    },
    /// An approved instruction went missing.
    #[error("an approved instruction is missing from the final message")]
    MissingApprovedInstruction,
    /// A program outside the allowlist appeared.
    #[error("program {0:?} is not on the allowlist")]
    ProgramNotAllowed(Pubkey),
    /// The tip exceeds its cap.
    #[error("tip {tip} exceeds cap {cap}")]
    TipAboveCap {
        /// The tip found.
        tip: u64,
        /// The cap.
        cap: u64,
    },
    /// The tip goes somewhere it should not.
    #[error("tip destination {0:?} is not an allowlisted tip account")]
    TipDestinationNotAllowed(Pubkey),
    /// The fee the message will actually pay exceeds its cap.
    #[error("fee {fee} exceeds cap {cap}")]
    FeeAboveCap {
        /// Fee re-derived from the message.
        fee: u64,
        /// The cap.
        cap: u64,
    },
    /// The fee could not be re-derived, so it cannot be bounded.
    #[error("could not re-derive the fee: {0}")]
    FeeUndeterminable(#[from] FeeError),
}

/// Does a journal record exist for this intent?
///
/// A trait so the signer does not depend on the journal implementation; the
/// pipeline supplies it.
pub trait JournalCheck {
    /// Whether the intent has a durable journal record.
    fn is_journaled(&self, intent_id: &IntentId) -> bool;
}

/// The policy gate.
#[derive(Debug, Default)]
pub struct SignerPolicy {
    kill_switch: bool,
}

impl SignerPolicy {
    /// A policy with the kill switch released.
    #[must_use]
    pub const fn new() -> Self {
        Self { kill_switch: false }
    }

    /// Engage the kill switch. Checked before every signature, independently
    /// of the risk engine, so one bug cannot disable both.
    pub const fn engage_kill_switch(&mut self) {
        self.kill_switch = true;
    }

    /// Whether the kill switch is engaged.
    #[must_use]
    pub const fn kill_switch_engaged(&self) -> bool {
        self.kill_switch
    }

    /// Re-validate a final message against the approved plan.
    ///
    /// # Errors
    /// The first [`PolicyRejection`] found.
    pub fn revalidate(
        &self,
        plan: &ApprovedPlan,
        message: &MessageDraft,
        format: &dyn TransactionFormat,
        journal: &dyn JournalCheck,
    ) -> Result<(), PolicyRejection> {
        if self.kill_switch {
            return Err(PolicyRejection::KillSwitchEngaged);
        }

        // 1. Nothing is signed that was not durably recorded first (ADR-007).
        if !journal.is_journaled(&plan.intent_id) {
            return Err(PolicyRejection::NotJournaled(plan.intent_id.to_hex()));
        }

        // 2. Only approved signers.
        for signer in &message.signers {
            if !plan.allowed_signers.contains(signer) {
                return Err(PolicyRejection::UnexpectedSigner(*signer));
            }
        }

        // 3. Every instruction is either approved, or an allowed addition.
        let mut matched = vec![false; plan.approved.len()];
        for instruction in &message.instructions {
            let fingerprint = InstructionFingerprint::of(instruction);
            // Match each approved instruction at most once, so duplicating an
            // approved instruction is not silently accepted.
            let unmatched = plan
                .approved
                .iter()
                .enumerate()
                .position(|(index, approved)| !matched[index] && *approved == fingerprint);
            if let Some(index) = unmatched {
                matched[index] = true;
                continue;
            }
            match instruction.tag {
                InstructionTag::ComputeBudget => {}
                InstructionTag::Tip => Self::check_tip(plan, instruction)?,
                _ => {
                    return Err(PolicyRejection::UnapprovedInstruction {
                        tag: instruction.tag,
                        program: instruction.program,
                    });
                }
            }
        }

        // 4. Nothing approved was dropped, so the trade cannot be replaced by
        //    a fee-only transaction.
        if matched.iter().any(|found| !found) {
            return Err(PolicyRejection::MissingApprovedInstruction);
        }

        // 5. Program allowlist, over every instruction that is not scaffolding.
        for instruction in &message.instructions {
            if instruction.tag == InstructionTag::ComputeBudget {
                continue;
            }
            if !plan.program_allowlist.contains(&instruction.program) {
                return Err(PolicyRejection::ProgramNotAllowed(instruction.program));
            }
        }

        // 6. The fee the message will really pay, re-derived here rather than
        //    taken on trust, in lamports so any format can be checked the same
        //    way (ADR-027 §6.3).
        let fee = format.fee_of(message)?;
        if fee.get() > plan.max_fee.get() {
            return Err(PolicyRejection::FeeAboveCap {
                fee: fee.get(),
                cap: plan.max_fee.get(),
            });
        }

        Ok(())
    }

    fn check_tip(
        plan: &ApprovedPlan,
        instruction: &InstructionDraft,
    ) -> Result<(), PolicyRejection> {
        let tip = instruction.lamports.unwrap_or(0);
        if tip > plan.max_tip.get() {
            return Err(PolicyRejection::TipAboveCap {
                tip,
                cap: plan.max_tip.get(),
            });
        }
        let destination = instruction
            .writable
            .iter()
            .find(|account| plan.tip_accounts.contains(account));
        if destination.is_none() {
            let attempted = instruction.writable.first().copied().unwrap_or_default();
            return Err(PolicyRejection::TipDestinationNotAllowed(attempted));
        }
        Ok(())
    }
}

/// Signs messages that pass policy.
pub trait Signer {
    /// Re-validate and sign.
    ///
    /// # Errors
    /// [`PolicyRejection`] if the message is not exactly what was approved.
    fn sign(
        &self,
        plan: &ApprovedPlan,
        message: &MessageDraft,
        format: &dyn TransactionFormat,
        journal: &dyn JournalCheck,
    ) -> Result<[u8; 64], PolicyRejection>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tool_txfmt::V0Format;
    use tool_types::StrategyId;

    struct AlwaysJournaled;
    impl JournalCheck for AlwaysJournaled {
        fn is_journaled(&self, _intent_id: &IntentId) -> bool {
            true
        }
    }

    struct NeverJournaled;
    impl JournalCheck for NeverJournaled {
        fn is_journaled(&self, _intent_id: &IntentId) -> bool {
            false
        }
    }

    fn key(byte: u8) -> Pubkey {
        Pubkey::new([byte; 32])
    }

    fn intent() -> IntentId {
        IntentId::derive(&StrategyId("sniper-1".to_owned()), b"trigger", 0, 1)
    }

    fn trade_instruction() -> InstructionDraft {
        InstructionDraft {
            program: key(10),
            writable: vec![key(20), key(21)],
            readonly: vec![key(22)],
            data: vec![1, 2, 3],
            lamports: None,
            tag: InstructionTag::Trade,
        }
    }

    fn tip_instruction(amount: u64, destination: Pubkey) -> InstructionDraft {
        InstructionDraft {
            program: key(11),
            writable: vec![destination],
            readonly: vec![],
            data: vec![],
            lamports: Some(amount),
            tag: InstructionTag::Tip,
        }
    }

    fn plan() -> ApprovedPlan {
        ApprovedPlan {
            intent_id: intent(),
            allowed_signers: vec![key(1)],
            program_allowlist: vec![key(10), key(11)],
            approved: vec![InstructionFingerprint::of(&trade_instruction())],
            max_fee: Lamports::new(500_000),
            max_tip: Lamports::new(2_000_000),
            tip_accounts: vec![key(99)],
        }
    }

    fn message(instructions: Vec<InstructionDraft>) -> MessageDraft {
        MessageDraft {
            signers: vec![key(1)],
            instructions,
            lookup_table_accounts: vec![],
            // Built through the format API rather than by naming the v0
            // encoding's fields: the signer must not know how a fee is
            // expressed, only how many lamports it costs (ADR-027).
            fee: Some(
                V0Format
                    .encode_fee(Lamports::new(200), None)
                    .expect("v0 encodes a 200 lamport priority budget"),
            ),
        }
    }

    #[test]
    fn the_approved_message_is_accepted() {
        let policy = SignerPolicy::new();
        let result = policy.revalidate(
            &plan(),
            &message(vec![trade_instruction()]),
            &V0Format,
            &AlwaysJournaled,
        );
        assert!(result.is_ok(), "got {result:?}");
    }

    #[test]
    fn compute_budget_and_a_capped_tip_are_the_only_permitted_additions() {
        let policy = SignerPolicy::new();
        let mut instructions = vec![trade_instruction()];
        instructions.push(InstructionDraft {
            program: key(12),
            writable: vec![],
            readonly: vec![],
            data: vec![],
            lamports: None,
            tag: InstructionTag::ComputeBudget,
        });
        instructions.push(tip_instruction(10_000, key(99)));
        assert!(
            policy
                .revalidate(&plan(), &message(instructions), &V0Format, &AlwaysJournaled)
                .is_ok()
        );
    }

    #[test]
    fn an_unjournaled_intent_is_refused() {
        let policy = SignerPolicy::new();
        let err = policy
            .revalidate(
                &plan(),
                &message(vec![trade_instruction()]),
                &V0Format,
                &NeverJournaled,
            )
            .expect_err("must refuse");
        assert!(
            matches!(err, PolicyRejection::NotJournaled(_)),
            "got {err:?}"
        );
    }

    #[test]
    fn a_single_changed_account_makes_the_instruction_unrecognised() {
        // This is the failure the whole boundary exists for: a pipeline bug
        // swapping one account must not be signed.
        let policy = SignerPolicy::new();
        let mut tampered = trade_instruction();
        tampered.writable[0] = key(77);
        let err = policy
            .revalidate(
                &plan(),
                &message(vec![tampered]),
                &V0Format,
                &AlwaysJournaled,
            )
            .expect_err("a changed account must be refused");
        assert!(
            matches!(err, PolicyRejection::UnapprovedInstruction { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn changed_instruction_data_is_refused() {
        let policy = SignerPolicy::new();
        let mut tampered = trade_instruction();
        tampered.data = vec![9, 9, 9];
        let err = policy
            .revalidate(
                &plan(),
                &message(vec![tampered]),
                &V0Format,
                &AlwaysJournaled,
            )
            .expect_err("changed data must be refused");
        assert!(
            matches!(err, PolicyRejection::UnapprovedInstruction { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn dropping_the_approved_trade_is_refused() {
        let policy = SignerPolicy::new();
        let only_scaffolding = vec![InstructionDraft {
            program: key(10),
            writable: vec![],
            readonly: vec![],
            data: vec![],
            lamports: None,
            tag: InstructionTag::ComputeBudget,
        }];
        assert_eq!(
            policy.revalidate(
                &plan(),
                &message(only_scaffolding),
                &V0Format,
                &AlwaysJournaled
            ),
            Err(PolicyRejection::MissingApprovedInstruction)
        );
    }

    #[test]
    fn an_unapproved_signer_is_refused() {
        let policy = SignerPolicy::new();
        let mut msg = message(vec![trade_instruction()]);
        msg.signers.push(key(2));
        assert_eq!(
            policy.revalidate(&plan(), &msg, &V0Format, &AlwaysJournaled),
            Err(PolicyRejection::UnexpectedSigner(key(2)))
        );
    }

    #[test]
    fn a_tip_above_the_cap_is_refused() {
        let policy = SignerPolicy::new();
        let instructions = vec![trade_instruction(), tip_instruction(2_000_001, key(99))];
        assert_eq!(
            policy.revalidate(&plan(), &message(instructions), &V0Format, &AlwaysJournaled),
            Err(PolicyRejection::TipAboveCap {
                tip: 2_000_001,
                cap: 2_000_000
            })
        );
    }

    #[test]
    fn a_tip_to_an_unknown_destination_is_refused() {
        let policy = SignerPolicy::new();
        let instructions = vec![trade_instruction(), tip_instruction(1_000, key(55))];
        assert_eq!(
            policy.revalidate(&plan(), &message(instructions), &V0Format, &AlwaysJournaled),
            Err(PolicyRejection::TipDestinationNotAllowed(key(55)))
        );
    }

    #[test]
    fn a_program_outside_the_allowlist_is_refused() {
        let policy = SignerPolicy::new();
        let mut plan = plan();
        plan.program_allowlist = vec![key(10)];
        let instructions = vec![trade_instruction(), tip_instruction(1_000, key(99))];
        assert_eq!(
            policy.revalidate(&plan, &message(instructions), &V0Format, &AlwaysJournaled),
            Err(PolicyRejection::ProgramNotAllowed(key(11)))
        );
    }

    #[test]
    fn a_fee_above_the_cap_is_refused_using_the_fee_the_message_really_pays() {
        let policy = SignerPolicy::new();
        let mut plan = plan();
        plan.max_fee = Lamports::new(5_100); // base 5_000 + 200 priority = 5_200
        let err = policy
            .revalidate(
                &plan,
                &message(vec![trade_instruction()]),
                &V0Format,
                &AlwaysJournaled,
            )
            .expect_err("must refuse");
        assert_eq!(
            err,
            PolicyRejection::FeeAboveCap {
                fee: 5_200,
                cap: 5_100
            }
        );
    }

    #[test]
    fn a_message_with_no_fee_directive_cannot_be_bounded_and_is_refused() {
        let policy = SignerPolicy::new();
        let mut msg = message(vec![trade_instruction()]);
        msg.fee = None;
        let err = policy
            .revalidate(&plan(), &msg, &V0Format, &AlwaysJournaled)
            .expect_err("must refuse");
        assert!(
            matches!(err, PolicyRejection::FeeUndeterminable(_)),
            "got {err:?}"
        );
    }

    #[test]
    fn the_kill_switch_refuses_before_anything_else_is_checked() {
        let mut policy = SignerPolicy::new();
        policy.engage_kill_switch();
        assert_eq!(
            policy.revalidate(
                &plan(),
                &message(vec![trade_instruction()]),
                &V0Format,
                &AlwaysJournaled
            ),
            Err(PolicyRejection::KillSwitchEngaged)
        );
    }
}
