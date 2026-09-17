//! The signing boundary.
//!
//! This is the hard security boundary. Its job is not to decide whether a
//! trade is wise — risk does that — but to answer one question:
//!
//! > *Is the message I am about to sign the one that was approved?*
//!
//! It re-derives the answer itself rather than trusting the caller: it
//! compares every instruction with the approved fingerprints, decodes system
//! transfers from instruction bytes to bound SOL leaving the wallet, re-derives
//! the fee from the message, compiles the message itself and signs exactly
//! those bytes. The only differences it tolerates between the approved plan
//! and the final message are compute-budget instructions and a tip within cap
//! to an allowlisted account.
//!
//! Callers never receive key material. There is no API that signs arbitrary
//! bytes.

pub mod key;
pub mod keystore;

use std::collections::HashMap;
use std::path::PathBuf;

use thiserror::Error;
use tool_txfmt::{
    CompileError, Compiled, FeeError, InstructionDraft, InstructionTag, MessageDraft,
    TransactionFormat,
};
use tool_types::{IntentId, Lamports, Pubkey, Signature, Slot};

pub use key::{SigningKey, verify};
pub use keystore::{KdfParams, KeyInfo, KeyRole, Keystore, KeystoreError};

/// The system program id.
pub const SYSTEM_PROGRAM: Pubkey = Pubkey::new([0; 32]);

/// A fingerprint of an approved instruction: program, every account with its
/// signer and writable flags in order, and a hash of the data. A changed
/// account, role, program or amount makes the instruction unrecognised.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionFingerprint {
    /// Target program.
    pub program: Pubkey,
    /// Accounts with (signer, writable), in order.
    pub accounts: Vec<(Pubkey, bool, bool)>,
    /// blake3 of the instruction data.
    pub data_hash: [u8; 32],
}

impl InstructionFingerprint {
    /// Fingerprint an instruction.
    #[must_use]
    pub fn of(draft: &InstructionDraft) -> Self {
        let ix = &draft.instruction;
        Self {
            program: ix.program_id,
            accounts: ix
                .accounts
                .iter()
                .map(|m| (m.pubkey, m.is_signer, m.is_writable))
                .collect(),
            data_hash: *blake3::hash(&ix.data).as_bytes(),
        }
    }
}

/// What risk approved, and the bounds the signer holds to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovedPlan {
    /// The intent this plan belongs to.
    pub intent_id: IntentId,
    /// Which attempt of the intent this is (0 for the first).
    pub attempt: u32,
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
    /// Maximum SOL leaving signers through system transfers and account
    /// creation (wrapping, rent, tips), decoded from the instruction bytes.
    pub max_system_outflow: Lamports,
}

/// Why the signer refused. Every variant is an alert.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum PolicyRejection {
    /// No journal record exists for this intent.
    #[error("intent {0} has no journal record; refusing to sign")]
    NotJournaled(String),
    /// The kill switch is engaged (in memory or by flag file).
    #[error("kill switch engaged")]
    KillSwitchEngaged,
    /// A signer appeared that the plan did not allow.
    #[error("message requires an unapproved signer {0:?}")]
    UnexpectedSigner(Pubkey),
    /// No key is loaded for a required signer.
    #[error("no key loaded for required signer {0:?}")]
    NoKey(Pubkey),
    /// An instruction was neither approved nor an allowed addition.
    #[error("unapproved instruction ({tag:?} targeting {program:?})")]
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
    /// A tip instruction is not a plain system transfer.
    #[error("tip instruction is not a system transfer")]
    MalformedTip,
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
    /// SOL leaving signers exceeds the plan.
    #[error("system outflow {outflow} exceeds cap {cap}")]
    OutflowAboveCap {
        /// Decoded outflow.
        outflow: u64,
        /// The cap.
        cap: u64,
    },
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
    /// The message cannot be compiled.
    #[error("could not compile the message: {0}")]
    Compile(#[from] CompileError),
    /// This intent already has a live signed attempt.
    #[error(
        "intent {intent} attempt {previous} is unexpired until block height {valid_until}; a new signature would allow double execution"
    )]
    PreviousAttemptLive {
        /// The intent.
        intent: String,
        /// The earlier attempt.
        previous: u32,
        /// Its last valid block height.
        valid_until: u64,
    },
    /// Attempts must strictly increase.
    #[error("attempt {got} does not follow previous attempt {previous}")]
    AttemptOutOfOrder {
        /// Requested attempt.
        got: u32,
        /// Previous attempt.
        previous: u32,
    },
    /// Too many signatures for a wallet within the window.
    #[error("rate limit: {count} signatures for {wallet:?} within {window_slots} slots")]
    RateLimited {
        /// The wallet.
        wallet: Pubkey,
        /// Signatures in the window.
        count: usize,
        /// Window length.
        window_slots: u64,
    },
}

/// Does a durable journal record exist for this intent attempt?
pub trait JournalCheck {
    /// Whether the intent attempt has a durable journal record.
    fn is_journaled(&self, intent_id: &IntentId, attempt: u32) -> bool;
}

/// Everything a signature request carries. The plan and draft come from the
/// pipeline; heights come from the streamed chain, never the wall clock.
pub struct SignRequest<'a> {
    /// What was approved.
    pub plan: &'a ApprovedPlan,
    /// The final message.
    pub draft: &'a MessageDraft,
    /// Its format.
    pub format: &'a dyn TransactionFormat,
    /// Current slot, for rate limiting.
    pub slot: Slot,
    /// Current block height, for the one-live-attempt rule.
    pub block_height: u64,
    /// The last block height at which this attempt's blockhash is valid.
    pub last_valid_block_height: u64,
}

/// A signed transaction ready for submission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedTransaction {
    /// Exact wire bytes.
    pub bytes: Vec<u8>,
    /// Signatures in slot order; the first is the transaction id.
    pub signatures: Vec<Signature>,
    /// The compiled message that was signed.
    pub compiled: Compiled,
}

impl SignedTransaction {
    /// The transaction's identity.
    #[must_use]
    pub fn signature(&self) -> Signature {
        self.signatures[0]
    }
}

/// Rate limit applied per signing wallet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RateLimit {
    /// Maximum signatures in a window.
    pub max_signatures: usize,
    /// Window length in slots.
    pub window_slots: u64,
}

/// Signs messages that pass policy, with keys it never exposes.
pub struct LocalSigner {
    keys: Vec<SigningKey>,
    kill_switch: bool,
    kill_file: Option<PathBuf>,
    rate: RateLimit,
    recent: HashMap<Pubkey, Vec<Slot>>,
    live_attempts: HashMap<IntentId, (u32, u64)>,
}

impl std::fmt::Debug for LocalSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalSigner")
            .field(
                "wallets",
                &self.keys.iter().map(SigningKey::pubkey).collect::<Vec<_>>(),
            )
            .field("kill_switch", &self.kill_switch)
            .finish_non_exhaustive()
    }
}

/// Decoded system transfer or account creation: (from, to, lamports).
fn system_outflow(draft: &InstructionDraft) -> Option<(Pubkey, Pubkey, u64)> {
    let ix = &draft.instruction;
    if ix.program_id != SYSTEM_PROGRAM || ix.data.len() < 12 {
        return None;
    }
    let tag = u32::from_le_bytes(ix.data[..4].try_into().ok()?);
    let lamports = u64::from_le_bytes(ix.data[4..12].try_into().ok()?);
    // 0 = CreateAccount, 2 = Transfer: first account funds, second receives.
    if (tag == 0 && ix.data.len() >= 52) || (tag == 2 && ix.data.len() == 12) {
        let from = ix.accounts.first()?.pubkey;
        let to = ix.accounts.get(1)?.pubkey;
        return Some((from, to, lamports));
    }
    None
}

impl LocalSigner {
    /// A signer holding `keys`, with a rate limit and an optional kill-switch
    /// flag file checked before every signature.
    #[must_use]
    pub fn new(keys: Vec<SigningKey>, rate: RateLimit, kill_file: Option<PathBuf>) -> Self {
        Self {
            keys,
            kill_switch: false,
            kill_file,
            rate,
            recent: HashMap::new(),
            live_attempts: HashMap::new(),
        }
    }

    /// Wallets this signer can sign for.
    #[must_use]
    pub fn wallets(&self) -> Vec<Pubkey> {
        self.keys.iter().map(SigningKey::pubkey).collect()
    }

    /// Engage the in-memory kill switch. Re-arming is not possible in-process.
    pub const fn engage_kill_switch(&mut self) {
        self.kill_switch = true;
    }

    /// Whether either kill switch is engaged.
    #[must_use]
    pub fn kill_switch_engaged(&self) -> bool {
        self.kill_switch || self.kill_file.as_ref().is_some_and(|p| p.exists())
    }

    /// Re-validate a request against its plan without signing.
    ///
    /// # Errors
    /// The first [`PolicyRejection`] found.
    pub fn revalidate(
        &self,
        req: &SignRequest<'_>,
        journal: &dyn JournalCheck,
    ) -> Result<Compiled, PolicyRejection> {
        let plan = req.plan;
        let message = req.draft;
        if self.kill_switch_engaged() {
            return Err(PolicyRejection::KillSwitchEngaged);
        }
        // 1. Nothing is signed that was not durably recorded first (ADR-007).
        if !journal.is_journaled(&plan.intent_id, plan.attempt) {
            return Err(PolicyRejection::NotJournaled(plan.intent_id.to_hex()));
        }
        // 2. One live signed attempt per intent (05-tx-lifecycle §5 rule 3).
        if let Some(&(previous, valid_until)) = self.live_attempts.get(&plan.intent_id) {
            if plan.attempt <= previous {
                return Err(PolicyRejection::AttemptOutOfOrder {
                    got: plan.attempt,
                    previous,
                });
            }
            if req.block_height <= valid_until {
                return Err(PolicyRejection::PreviousAttemptLive {
                    intent: plan.intent_id.to_hex(),
                    previous,
                    valid_until,
                });
            }
        }
        // 3. Only approved signers, each with a loaded key.
        let signers = message.signers();
        for signer in &signers {
            if !plan.allowed_signers.contains(signer) {
                return Err(PolicyRejection::UnexpectedSigner(*signer));
            }
            if !self.keys.iter().any(|k| k.pubkey() == *signer) {
                return Err(PolicyRejection::NoKey(*signer));
            }
        }
        // 4. Every instruction is approved or an allowed addition; nothing
        //    approved is dropped or duplicated.
        let mut matched = vec![false; plan.approved.len()];
        let mut outflow: u64 = 0;
        for draft in &message.instructions {
            if let Some((from, _, lamports)) = system_outflow(draft)
                && signers.contains(&from)
            {
                outflow = outflow.saturating_add(lamports);
            }
            let fingerprint = InstructionFingerprint::of(draft);
            if let Some(i) =
                (0..plan.approved.len()).find(|i| !matched[*i] && plan.approved[*i] == fingerprint)
            {
                matched[i] = true;
                continue;
            }
            match draft.tag {
                InstructionTag::ComputeBudget
                    if draft.instruction.program_id == tool_txfmt::v0::COMPUTE_BUDGET_PROGRAM => {}
                InstructionTag::Tip => Self::check_tip(plan, draft, &signers)?,
                tag => {
                    return Err(PolicyRejection::UnapprovedInstruction {
                        tag,
                        program: draft.instruction.program_id,
                    });
                }
            }
        }
        if matched.iter().any(|found| !found) {
            return Err(PolicyRejection::MissingApprovedInstruction);
        }
        // 5. Program allowlist over everything but compute-budget scaffolding.
        for draft in &message.instructions {
            let program = draft.instruction.program_id;
            if program != tool_txfmt::v0::COMPUTE_BUDGET_PROGRAM
                && !plan.program_allowlist.contains(&program)
            {
                return Err(PolicyRejection::ProgramNotAllowed(program));
            }
        }
        // 6. SOL leaving signers, decoded from bytes rather than trusted.
        if outflow > plan.max_system_outflow.get() {
            return Err(PolicyRejection::OutflowAboveCap {
                outflow,
                cap: plan.max_system_outflow.get(),
            });
        }
        // 7. The fee the message really pays (ADR-027 §6.3).
        let fee = req.format.fee_of(message)?;
        if fee.get() > plan.max_fee.get() {
            return Err(PolicyRejection::FeeAboveCap {
                fee: fee.get(),
                cap: plan.max_fee.get(),
            });
        }
        // 8. The bytes to sign are compiled here, from the draft just checked.
        Ok(req.format.compile(message)?)
    }

    fn check_tip(
        plan: &ApprovedPlan,
        draft: &InstructionDraft,
        signers: &[Pubkey],
    ) -> Result<(), PolicyRejection> {
        let (from, to, tip) = system_outflow(draft).ok_or(PolicyRejection::MalformedTip)?;
        if u32::from_le_bytes(
            draft.instruction.data[..4]
                .try_into()
                .map_err(|_| PolicyRejection::MalformedTip)?,
        ) != 2
            || !signers.contains(&from)
        {
            return Err(PolicyRejection::MalformedTip);
        }
        if tip > plan.max_tip.get() {
            return Err(PolicyRejection::TipAboveCap {
                tip,
                cap: plan.max_tip.get(),
            });
        }
        if !plan.tip_accounts.contains(&to) {
            return Err(PolicyRejection::TipDestinationNotAllowed(to));
        }
        Ok(())
    }

    /// Re-validate and sign.
    ///
    /// # Errors
    /// [`PolicyRejection`] if the message is not exactly what was approved,
    /// or a limit would be exceeded.
    pub fn sign(
        &mut self,
        req: &SignRequest<'_>,
        journal: &dyn JournalCheck,
    ) -> Result<SignedTransaction, PolicyRejection> {
        let compiled = self.revalidate(req, journal)?;
        // Rate limit per signer, by slot window.
        for signer in &compiled.signers {
            let recent = self.recent.entry(*signer).or_default();
            recent.retain(|s| req.slot.0.saturating_sub(s.0) < self.rate.window_slots);
            if recent.len() >= self.rate.max_signatures {
                return Err(PolicyRejection::RateLimited {
                    wallet: *signer,
                    count: recent.len(),
                    window_slots: self.rate.window_slots,
                });
            }
        }
        let mut signatures = Vec::with_capacity(compiled.signers.len());
        for signer in &compiled.signers {
            let key = self
                .keys
                .iter()
                .find(|k| k.pubkey() == *signer)
                .ok_or(PolicyRejection::NoKey(*signer))?;
            signatures.push(key.sign(&compiled.message));
        }
        let bytes = compiled.with_signatures(&signatures)?;
        for signer in &compiled.signers {
            self.recent.entry(*signer).or_default().push(req.slot);
        }
        self.live_attempts.insert(
            req.plan.intent_id,
            (req.plan.attempt, req.last_valid_block_height),
        );
        Ok(SignedTransaction {
            bytes,
            signatures,
            compiled,
        })
    }
}
