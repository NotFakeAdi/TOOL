//! Transaction message model and the format boundary.
//!
//! **This crate is the only place compute-unit vocabulary may appear**
//! (enforced by `cargo xtask check-greps`, see ADR-027). Everything above it
//! speaks lamports.
//!
//! # Phase 0 scope
//!
//! [`MessageDraft`] is a deliberately small model of a transaction: signers,
//! instructions with their account roles, and the fee directive. It is *not*
//! a Solana transaction. Phase 3 replaces the internals with real
//! `solana-message` types; the traits here are what the rest of the workspace
//! is written against, so that swap does not reach strategies, risk or the
//! signer.

pub mod v0;

use thiserror::Error;
use tool_types::{Lamports, Pubkey};

pub use v0::V0Format;

/// Identifies a transaction message format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FormatId {
    /// The current (v0) message format: fees via compute-budget instructions.
    V0,
    /// A format supplied by a test or a future implementation.
    Other(&'static str),
}

/// How a fee is expressed inside a message.
///
/// Opaque to every crate above the format layer: they read
/// [`FeePlan`](crate::FeePlan)-level lamports instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FeeEncoding {
    /// Current format: a compute-unit limit and a per-unit price.
    ComputeBudget {
        /// Requested compute-unit limit. The priority fee is charged on this
        /// requested value, not on what the transaction consumes.
        cu_limit: u32,
        /// Price per compute unit, in micro-lamports.
        cu_price_micro_lamports: u64,
    },
    /// Reserved for a future message-level fee field.
    ///
    /// Nothing in this workspace implements it; [`V0Format`] refuses it. It
    /// exists so the shape of that change is already expressible.
    MessageLevelFee {
        /// Absolute maximum fee, in lamports.
        max_fee_lamports: u64,
    },
}

/// What an instruction is for.
///
/// Assigned by whoever builds the message. Phase 3 derives it from real
/// program ids; the signer additionally checks program ids against its
/// allowlist, so this is a convenience for classification, never the only
/// check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InstructionTag {
    /// The trade itself.
    Trade,
    /// Fee/compute-budget scaffolding.
    ComputeBudget,
    /// A tip transfer.
    Tip,
    /// Associated-token-account creation.
    AtaCreate,
    /// A plain transfer (treasury movements).
    Transfer,
}

/// One instruction in the Phase 0 message model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionDraft {
    /// Program this instruction targets.
    pub program: Pubkey,
    /// Accounts written by this instruction.
    pub writable: Vec<Pubkey>,
    /// Accounts only read.
    pub readonly: Vec<Pubkey>,
    /// Instruction data.
    pub data: Vec<u8>,
    /// Lamports this instruction moves, where it moves any.
    ///
    /// Set for transfers and tips so the signer can bound value leaving the
    /// wallet without understanding instruction encodings.
    pub lamports: Option<u64>,
    /// Classification, used by signer revalidation.
    pub tag: InstructionTag,
}

/// A message under construction.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct MessageDraft {
    /// Accounts that must sign. The first is the fee payer.
    pub signers: Vec<Pubkey>,
    /// Instructions, in execution order.
    pub instructions: Vec<InstructionDraft>,
    /// Accounts resolved through an address lookup table.
    pub lookup_table_accounts: Vec<Pubkey>,
    /// The fee directive, set by [`TransactionFormat::apply_fee`].
    pub fee: Option<FeeEncoding>,
}

impl MessageDraft {
    /// Number of signatures this message requires.
    #[must_use]
    pub fn signature_count(&self) -> u32 {
        u32::try_from(self.signers.len()).unwrap_or(u32::MAX)
    }

    /// Instructions carrying a given tag.
    pub fn tagged(&self, tag: InstructionTag) -> impl Iterator<Item = &InstructionDraft> {
        self.instructions.iter().filter(move |i| i.tag == tag)
    }

    /// True when any lookup table resolves `account`.
    #[must_use]
    pub fn resolves_via_lookup_table(&self, account: &Pubkey) -> bool {
        self.lookup_table_accounts.contains(account)
    }
}

/// Fee and format failures.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum FeeError {
    /// The format cannot express this encoding.
    #[error("format {format:?} does not support this fee encoding")]
    UnsupportedEncoding {
        /// The format that refused.
        format: FormatId,
    },
    /// The message has no fee directive, so no fee can be derived.
    #[error("message has no fee directive")]
    MissingFeeDirective,
    /// The cap is below the unavoidable base fee.
    #[error("fee cap {cap} lamports is below the base fee {base} lamports")]
    CapBelowBaseFee {
        /// The configured cap.
        cap: u64,
        /// The base fee that cannot be avoided.
        base: u64,
    },
    /// Arithmetic overflowed while computing a fee.
    #[error("fee arithmetic overflow")]
    Overflow,
    /// The operation is reserved and deliberately not implemented.
    #[error(transparent)]
    NotSupported(#[from] tool_errors::NotSupported),
}

/// One transaction message format.
///
/// Adding a format must not require changes to `strategy`, `risk`, `signer`
/// or the execution interfaces; the Phase 0 acceptance test for that lives in
/// `tool-txfmt-fixture`.
pub trait TransactionFormat: Send + Sync {
    /// Which format this is.
    fn id(&self) -> FormatId;

    /// Whether this format can apply the given encoding.
    fn supports(&self, encoding: &FeeEncoding) -> bool;

    /// The unavoidable fee for `signatures` signatures.
    fn base_fee(&self, signatures: u32) -> Lamports;

    /// Choose an encoding that spends at most `priority_budget` on priority.
    ///
    /// # Errors
    /// [`FeeError`] if no encoding can satisfy the budget.
    fn encode_fee(
        &self,
        priority_budget: Lamports,
        measured_cu: Option<u32>,
    ) -> Result<FeeEncoding, FeeError>;

    /// Total fee implied by an encoding plus signature count.
    ///
    /// # Errors
    /// [`FeeError`] if the encoding is unsupported or the maths overflows.
    fn fee_of_encoding(
        &self,
        encoding: &FeeEncoding,
        signatures: u32,
    ) -> Result<Lamports, FeeError>;

    /// Attach a fee decision to a message.
    ///
    /// # Errors
    /// [`FeeError`] if the encoding is unsupported by this format.
    fn apply_fee(&self, message: &mut MessageDraft, encoding: FeeEncoding) -> Result<(), FeeError>;

    /// Re-derive what a built message will actually pay.
    ///
    /// This is the question the signer asks before signing, and every format
    /// can answer it in lamports (ADR-027 §6.3).
    ///
    /// # Errors
    /// [`FeeError`] if the message has no fee directive or it is unsupported.
    fn fee_of(&self, message: &MessageDraft) -> Result<Lamports, FeeError> {
        let encoding = message.fee.as_ref().ok_or(FeeError::MissingFeeDirective)?;
        self.fee_of_encoding(encoding, message.signature_count())
    }
}
