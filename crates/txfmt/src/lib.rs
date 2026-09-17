//! Transaction message model and the format boundary.
//!
//! **This crate is the only place compute-unit vocabulary may appear**
//! (enforced by `cargo xtask check`, ADR-027). Everything above it speaks
//! lamports.
//!
//! A [`MessageDraft`] is a real transaction under construction: a fee payer,
//! ordered instructions with account roles, address lookup tables and a
//! recent blockhash. A [`TransactionFormat`] applies a fee decision to it and
//! compiles it into exact wire bytes (legacy, v0 or v1). Compilation is
//! deterministic: the same draft always yields the same unsigned bytes.

pub mod compile;
pub mod v0;
pub mod v1;

use thiserror::Error;
use tool_types::tx::Instruction;
use tool_types::{Lamports, Pubkey};

pub use compile::{CompileError, Compiled};
pub use v0::{ComputeBudgetFormat, LegacyFormat, V0Format};
pub use v1::V1Format;

/// Legacy and v0 transaction size limit, in bytes, signatures included
/// (`solana-packet` `PACKET_DATA_SIZE`).
pub const MAX_TX_SIZE_BYTES: usize = 1232;

/// v1 transaction size limit.
///
/// **Assumption, not verified locally**: 4 096 bytes as proposed for larger
/// transactions. Evidence bounds it from below only — 170 of 190 recorded
/// mainnet v1 transactions exceed 1 232 bytes, the largest 2 489. A
/// transaction over the real limit is refused at submission with a typed
/// error, never silently truncated.
pub const V1_MAX_TX_SIZE_BYTES: usize = 4096;

/// Base fee per signature, in lamports, for every current format.
pub const BASE_FEE_PER_SIGNATURE: u64 = 5_000;

/// Signature-verification precompiles, whose verified signatures are charged
/// the base fee: `Ed25519SigVerify111…`, `KeccakSecp256k1111…`,
/// `Secp256r1SigVerify111…`.
pub const PRECOMPILES: [Pubkey; 3] = [
    Pubkey::new([
        3, 125, 70, 214, 124, 147, 251, 190, 18, 249, 66, 143, 131, 141, 64, 255, 5, 112, 116, 73,
        39, 244, 138, 100, 252, 202, 112, 68, 128, 0, 0, 0,
    ]),
    Pubkey::new([
        4, 198, 252, 32, 240, 80, 204, 240, 85, 132, 215, 33, 28, 159, 140, 245, 158, 193, 71, 133,
        187, 22, 106, 30, 40, 48, 232, 18, 32, 0, 0, 0,
    ]),
    Pubkey::new([
        6, 146, 13, 236, 47, 234, 113, 181, 183, 35, 129, 77, 116, 45, 169, 3, 28, 131, 231, 95,
        219, 121, 93, 86, 142, 117, 71, 128, 32, 0, 0, 0,
    ]),
];

/// Identifies a transaction message format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FormatId {
    /// Legacy messages: no lookup tables, compute-budget instructions.
    Legacy,
    /// Version 0: address lookup tables, compute-budget instructions.
    V0,
    /// Version 1 (SIMD-0385): fee and limits in message configuration.
    V1,
    /// A format supplied by a test or a future implementation.
    Other(&'static str),
}

/// How a fee is expressed inside a message.
///
/// Opaque to every crate above the format layer: they read lamports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FeeEncoding {
    /// Legacy and v0: a compute-unit limit and a per-unit price.
    ComputeBudget {
        /// Requested compute-unit limit. The priority fee is charged on this
        /// requested value, not on what the transaction consumes.
        cu_limit: u32,
        /// Price per compute unit, in micro-lamports.
        cu_price_micro_lamports: u64,
    },
    /// v1: an absolute priority fee and a compute-unit limit in the message
    /// configuration. Verified on all 190 recorded mainnet v1 transactions:
    /// `fee = 5 000 × signatures + priority_fee`.
    MessageLevelFee {
        /// Priority fee, in lamports.
        priority_fee_lamports: u64,
        /// Requested compute-unit limit.
        compute_unit_limit: u32,
    },
}

/// What an instruction is for.
///
/// Assigned by whoever builds the message. The signer additionally checks
/// program ids against its allowlist, so this is a classification, never the
/// only check.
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
    /// A plain transfer (wSOL wrapping, treasury movements).
    Transfer,
    /// Token account closure (wSOL unwrapping).
    CloseAccount,
}

/// One instruction of a draft, with its classification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionDraft {
    /// The instruction, with ordered account roles.
    pub instruction: Instruction,
    /// Lamports this instruction moves out of a signer, where it moves any.
    ///
    /// Set for transfers and tips so the signer can bound value leaving the
    /// wallet without understanding every instruction encoding.
    pub lamports: Option<u64>,
    /// Classification.
    pub tag: InstructionTag,
}

/// An address lookup table and the addresses it held when fetched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LookupTable {
    /// The table account.
    pub key: Pubkey,
    /// Its addresses, in table order.
    pub addresses: Vec<Pubkey>,
}

/// A transaction under construction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageDraft {
    /// Fee payer; always the first signer.
    pub payer: Pubkey,
    /// Instructions, in execution order.
    pub instructions: Vec<InstructionDraft>,
    /// Lookup tables the v0 compiler may resolve accounts through.
    pub lookup_tables: Vec<LookupTable>,
    /// The fee directive, set by [`TransactionFormat::apply_fee`].
    pub fee: Option<FeeEncoding>,
    /// The recent blockhash this message commits to.
    pub recent_blockhash: [u8; 32],
}

impl MessageDraft {
    /// A draft with no instructions.
    #[must_use]
    pub const fn new(payer: Pubkey, recent_blockhash: [u8; 32]) -> Self {
        Self {
            payer,
            instructions: Vec::new(),
            lookup_tables: Vec::new(),
            fee: None,
            recent_blockhash,
        }
    }

    /// Every account that must sign, fee payer first, in first-seen order.
    #[must_use]
    pub fn signers(&self) -> Vec<Pubkey> {
        let mut out = vec![self.payer];
        for draft in &self.instructions {
            for meta in &draft.instruction.accounts {
                if meta.is_signer && !out.contains(&meta.pubkey) {
                    out.push(meta.pubkey);
                }
            }
        }
        out
    }

    /// Number of signatures this message requires.
    #[must_use]
    pub fn signature_count(&self) -> u32 {
        u32::try_from(self.signers().len()).unwrap_or(u32::MAX)
    }

    /// Signatures the base fee is charged on: the transaction's own plus
    /// every signature a precompile instruction verifies (its first data
    /// byte). Found from chain truth: a recorded transaction with one
    /// Ed25519 precompile verification paid exactly one extra 5 000.
    #[must_use]
    pub fn fee_signature_count(&self) -> u32 {
        let precompiled: u32 = self
            .instructions
            .iter()
            .filter(|d| PRECOMPILES.contains(&d.instruction.program_id))
            .map(|d| u32::from(d.instruction.data.first().copied().unwrap_or(0)))
            .sum();
        self.signature_count().saturating_add(precompiled)
    }

    /// Instructions carrying a given tag.
    pub fn tagged(&self, tag: InstructionTag) -> impl Iterator<Item = &InstructionDraft> {
        self.instructions.iter().filter(move |i| i.tag == tag)
    }

    /// True when a lookup table holds `account` (the v0 compiler may then
    /// load it from the table).
    #[must_use]
    pub fn resolves_via_lookup_table(&self, account: &Pubkey) -> bool {
        self.lookup_tables
            .iter()
            .any(|t| t.addresses.contains(account))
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
/// or the execution interfaces; `tool-txfmt-fixture` holds that acceptance
/// test.
pub trait TransactionFormat: Send + Sync {
    /// Which format this is.
    fn id(&self) -> FormatId;

    /// Whether this format can apply the given encoding.
    fn supports(&self, encoding: &FeeEncoding) -> bool;

    /// The unavoidable fee for `signatures` signatures.
    fn base_fee(&self, signatures: u32) -> Lamports {
        Lamports::new(u64::from(signatures).saturating_mul(BASE_FEE_PER_SIGNATURE))
    }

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
        self.fee_of_encoding(encoding, message.fee_signature_count())
    }

    /// Compile a draft into exact unsigned wire bytes.
    ///
    /// # Errors
    /// [`CompileError`] for anything the format cannot express.
    fn compile(&self, message: &MessageDraft) -> Result<Compiled, CompileError>;
}
