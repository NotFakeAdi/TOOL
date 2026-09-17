//! Protocol adapters: the only place protocol knowledge lives (ADR-018).
//!
//! Position in the pipeline:
//! `raw chain data → normalized transaction (tool-chain-tx) → **adapter** →
//! normalized swap / market event → strategy`.
//!
//! Each protocol module turns a [`ChainTransaction`] into [`Observed`]
//! events, turns accounts into a [`PoolSnapshot`], quotes against a snapshot
//! with the program's own integer arithmetic and rounding, builds swap
//! instructions carrying the on-chain guard, and classifies program errors.
//! There is no universal parser: every module decodes only its own program.
//!
//! **Invariants every adapter holds** (`docs/04-protocol-adapters.md` §1):
//! quoting is pure and deterministic; the guard in a built instruction comes
//! from the same numbers as the quote; arithmetic is integer, in base units,
//! rounding as the program rounds; hostile bytes produce [`DecodeError`], never
//! a panic; an unknown layout is an error, never a best-effort parse.
//!
//! Nothing here executes, signs or submits anything.

pub mod bytes;
mod claims;
pub mod common_errors;
pub mod keys;
pub mod math;
pub mod pda;
pub mod pump;
pub mod pumpswap;
pub mod raydium_amm_v4;
pub mod raydium_cpmm;

use thiserror::Error;
use tool_chain_tx::{
    ChainTransaction, ChainTxError, InstructionFailure, InvocationPosition, TransactionFailure,
};
use tool_types::{
    Amount, EventKey, EventKind, EventProvenance, Guard, MarketEvent, MarketPayload, ProtocolId,
    Pubkey, Side, Signature, Slot,
};

pub use tool_token_safety as token_safety;

/// Why bytes could not be decoded.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum DecodeError {
    /// Input ended early.
    #[error("{what}: needed {needed} bytes, have {available}")]
    Truncated {
        /// Structure being decoded.
        what: &'static str,
        /// Bytes required.
        needed: usize,
        /// Bytes present.
        available: usize,
    },
    /// A field held an impossible value.
    #[error("{what}: {reason}")]
    Invalid {
        /// Structure being decoded.
        what: &'static str,
        /// What was wrong.
        reason: &'static str,
    },
    /// The layout is newer, older or otherwise different from the known one.
    #[error("{what}: unsupported layout ({detail})")]
    UnsupportedLayout {
        /// Structure being decoded.
        what: &'static str,
        /// What differed.
        detail: &'static str,
    },
    /// The leading discriminator is not the expected one.
    #[error("{what}: wrong discriminator")]
    WrongDiscriminator {
        /// Structure being decoded.
        what: &'static str,
    },
    /// The account is not owned by the expected program.
    #[error("{what}: wrong owner")]
    WrongOwner {
        /// Structure being decoded.
        what: &'static str,
    },
    /// An instruction had fewer accounts than its layout requires.
    #[error("{what}: {found} accounts, layout needs {needed}")]
    MissingAccounts {
        /// Instruction being decoded.
        what: &'static str,
        /// Accounts present.
        found: usize,
        /// Accounts required.
        needed: usize,
    },
    /// Two sources inside one transaction disagree (e.g. an instruction's
    /// accounts and the event it emitted).
    #[error("{what}: inconsistent ({detail})")]
    Inconsistent {
        /// What was being reconciled.
        what: &'static str,
        /// The disagreement.
        detail: String,
    },
    /// Data needed for decoding is not in the transaction (e.g. truncated logs).
    #[error("{what}: required data unavailable ({detail})")]
    Unavailable {
        /// What was needed.
        what: &'static str,
        /// Why it is missing.
        detail: String,
    },
    /// The normalized transaction could not be read.
    #[error(transparent)]
    Chain(#[from] ChainTxError),
}

/// Why a quote cannot be produced.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum QuoteError {
    /// Zero-sized trade.
    #[error("amount is zero")]
    ZeroAmount,
    /// The pool cannot supply the requested output.
    #[error("insufficient liquidity: {0}")]
    InsufficientLiquidity(&'static str),
    /// Fees would consume the whole trade.
    #[error("fees exceed the trade")]
    FeesExceedTrade,
    /// Intermediate arithmetic overflowed.
    #[error("arithmetic overflow in {0}")]
    Overflow(&'static str),
    /// The pool is not currently tradable.
    #[error("pool not tradable: {0}")]
    NotTradable(&'static str),
    /// The token cannot be safely traded.
    #[error("token blocked: {0:?}")]
    TokenBlocked(token_safety::SafetyVerdict),
    /// This adapter was given another protocol's snapshot.
    #[error("snapshot belongs to a different protocol")]
    WrongProtocol,
    /// A request shape the protocol, or this adapter, does not support.
    #[error("not supported: {0}")]
    NotSupported(&'static str),
    /// The slippage tolerance is outside 0..=10_000 bps.
    #[error("slippage {0} bps is out of range")]
    SlippageOutOfRange(u16),
}

/// Why instructions cannot be built.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum BuildError {
    /// The quote was not produced from this snapshot.
    #[error("quote does not match the snapshot: {0}")]
    QuoteMismatch(&'static str),
    /// A required address could not be derived.
    #[error("could not derive {0}")]
    Derivation(&'static str),
    /// This adapter was given another protocol's snapshot.
    #[error("snapshot belongs to a different protocol")]
    WrongProtocol,
    /// Not supported by this adapter.
    #[error("not supported: {0}")]
    NotSupported(&'static str),
}

/// An account as read from chain state.
#[derive(Clone, Copy, Debug)]
pub struct AccountView<'a> {
    /// Address.
    pub pubkey: Pubkey,
    /// Owning program.
    pub owner: Pubkey,
    /// Lamports.
    pub lamports: u64,
    /// Data.
    pub data: &'a [u8],
    /// Slot of this version.
    pub slot: Slot,
}

/// Exactly what the trader fixes; the other side floats within the guard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapAmount {
    /// Spend exactly this much input.
    ExactIn(u64),
    /// Receive exactly this much output.
    ExactOut(u64),
}

/// A request for a quote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuoteRequest {
    /// Buy (receive base) or sell (give base).
    pub side: Side,
    /// Fixed amount.
    pub amount: SwapAmount,
    /// Tolerance used to derive the guard.
    pub slippage_bps: u16,
}

/// Fees a quote pays, in the mint named by `mint`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct FeeBreakdown {
    /// Mint the protocol fees are denominated in.
    pub mint: Pubkey,
    /// Liquidity-provider fee.
    pub lp: u64,
    /// Protocol fee.
    pub protocol: u64,
    /// Creator fee.
    pub creator: u64,
    /// Any other protocol fee (fund, buyback share, cashback), summed.
    pub other: u64,
    /// Token-2022 transfer fee withheld on the input transfer.
    pub input_transfer_fee: u64,
    /// Token-2022 transfer fee withheld on the output transfer.
    pub output_transfer_fee: u64,
}

/// A deterministic quote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quote {
    /// Protocol.
    pub protocol: ProtocolId,
    /// Pool or curve.
    pub pool: Pubkey,
    /// What was requested.
    pub request: QuoteRequest,
    /// Mint the trader pays.
    pub input_mint: Pubkey,
    /// Mint the trader receives.
    pub output_mint: Pubkey,
    /// Everything leaving the trader, fees included, base units.
    pub amount_in: Amount,
    /// Everything reaching the trader, net of every fee, base units.
    pub amount_out: Amount,
    /// The on-chain guard, derived from these amounts and the slippage.
    pub guard: Guard,
    /// Fees.
    pub fees: FeeBreakdown,
    /// Slot of the state this quote was computed from.
    pub pool_slot: Slot,
}

impl Quote {
    /// Derive the guard for `request` from exact amounts.
    ///
    /// Exact-in guards the minimum output, rounding **down**; exact-out
    /// guards the maximum input, rounding **up**. Both directions tighten
    /// towards the quote, never loosen past the tolerance.
    ///
    /// # Errors
    /// [`QuoteError::SlippageOutOfRange`] above 10 000 bps, or overflow.
    pub fn derive_guard(
        request: &QuoteRequest,
        amount_in: Amount,
        amount_out: Amount,
    ) -> Result<Guard, QuoteError> {
        if request.slippage_bps > 10_000 {
            return Err(QuoteError::SlippageOutOfRange(request.slippage_bps));
        }
        let bps = u128::from(request.slippage_bps);
        match request.amount {
            SwapAmount::ExactIn(_) => {
                let min = math::mul_div_floor(u128::from(amount_out.raw()), 10_000 - bps, 10_000)
                    .and_then(math::to_u64)
                    .ok_or(QuoteError::Overflow("guard"))?;
                Ok(Guard::MinOut(Amount::new(min, amount_out.decimals())))
            }
            SwapAmount::ExactOut(_) => {
                let max = math::mul_div_ceil(u128::from(amount_in.raw()), 10_000 + bps, 10_000)
                    .and_then(math::to_u64)
                    .ok_or(QuoteError::Overflow("guard"))?;
                Ok(Guard::MaxIn(Amount::new(max, amount_in.decimals())))
            }
        }
    }
}

/// An instruction account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccountMeta {
    /// Address.
    pub pubkey: Pubkey,
    /// Must sign.
    pub is_signer: bool,
    /// Will be written.
    pub is_writable: bool,
}

impl AccountMeta {
    /// Writable, not signing.
    #[must_use]
    pub const fn writable(pubkey: Pubkey) -> Self {
        Self {
            pubkey,
            is_signer: false,
            is_writable: true,
        }
    }

    /// Read-only, not signing.
    #[must_use]
    pub const fn readonly(pubkey: Pubkey) -> Self {
        Self {
            pubkey,
            is_signer: false,
            is_writable: false,
        }
    }
}

/// A protocol instruction with ordered accounts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instruction {
    /// Target program.
    pub program_id: Pubkey,
    /// Accounts, in the order the program reads them.
    pub accounts: Vec<AccountMeta>,
    /// Data.
    pub data: Vec<u8>,
}

/// Accounts a swap reads and writes, for lock-conflict analysis.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct LockSet {
    /// Written, sorted and unique.
    pub writable: Vec<Pubkey>,
    /// Read only, sorted and unique, excluding anything writable.
    pub readonly: Vec<Pubkey>,
}

impl LockSet {
    /// The lock set implied by instructions: an account written by any
    /// instruction is writable.
    #[must_use]
    pub fn of(instructions: &[Instruction]) -> Self {
        let mut writable: Vec<Pubkey> = Vec::new();
        let mut readonly: Vec<Pubkey> = Vec::new();
        for ix in instructions {
            readonly.push(ix.program_id);
            for meta in &ix.accounts {
                if meta.is_writable {
                    writable.push(meta.pubkey);
                } else {
                    readonly.push(meta.pubkey);
                }
            }
        }
        writable.sort();
        writable.dedup();
        readonly.sort();
        readonly.dedup();
        readonly.retain(|k| writable.binary_search(k).is_err());
        Self { writable, readonly }
    }
}

/// Instructions for one swap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwapInstructions {
    /// In execution order.
    pub instructions: Vec<Instruction>,
    /// Their combined lock set.
    pub lock_set: LockSet,
}

/// Who is swapping and with which token accounts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuildContext {
    /// Signer and owner of the token accounts.
    pub user: Pubkey,
    /// Token account for the base mint.
    pub user_base_account: Pubkey,
    /// Token account for the quote mint.
    pub user_quote_account: Pubkey,
    /// Which of a protocol's permitted fee recipients to use, where the
    /// program lets the caller choose.
    pub fee_recipient_index: usize,
}

/// A program error translated into what the pipeline can do about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureClass {
    /// The guard tripped; retryable with a fresh decision.
    SlippageExceeded,
    /// The trader lacked funds; not retryable.
    InsufficientFunds,
    /// Pool state no longer allows the trade (e.g. curve complete).
    PoolStateChanged,
    /// A required account was missing or wrong: a build bug.
    AccountMissing,
    /// The token restricts transfers.
    TokenRestriction,
    /// Out of compute.
    ComputeBudgetExceeded,
    /// The program appears to have changed.
    ProgramUpgraded,
    /// Anything else; never auto-retried.
    Unknown,
}

/// A failure attributed to this adapter's program.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassifiedFailure {
    /// The program that failed (this adapter's, or a program it called).
    pub program: Pubkey,
    /// The raw error.
    pub error: InstructionFailure,
    /// The class.
    pub class: FailureClass,
    /// The program's own name for the error, when known.
    pub name: Option<&'static str>,
}

/// A swap observed in a transaction, normalized.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwapObservation {
    /// Protocol.
    pub protocol: ProtocolId,
    /// Pool or curve.
    pub pool: Pubkey,
    /// Signer that owns the trade.
    pub trader: Pubkey,
    /// Base mint.
    pub base_mint: Pubkey,
    /// Quote mint.
    pub quote_mint: Pubkey,
    /// Direction from the trader's side.
    pub side: Side,
    /// Base amount that moved between trader and pool.
    pub base_amount: Amount,
    /// Quote amount that moved between trader and pool, fees included on
    /// the trader's side.
    pub quote_amount: Amount,
    /// The instruction that executed it.
    pub position: InvocationPosition,
    /// The instruction's fixed amount and guard, as submitted.
    pub requested: QuoteRequestObserved,
}

/// What the trader submitted, decoded from instruction data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuoteRequestObserved {
    /// Fixed amount.
    pub amount: SwapAmount,
    /// Guard limit, raw base units.
    pub limit: u64,
}

/// Something an adapter observed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Observed {
    /// A swap.
    Swap(SwapObservation),
    /// A pool or curve was created.
    PoolCreated {
        /// Protocol.
        protocol: ProtocolId,
        /// Pool or curve.
        pool: Pubkey,
        /// Base mint.
        base_mint: Pubkey,
        /// Quote mint.
        quote_mint: Pubkey,
        /// Creator, where exposed.
        creator: Option<Pubkey>,
        /// Instruction.
        position: InvocationPosition,
    },
    /// Liquidity migrated out of this protocol.
    Migration {
        /// From.
        from: ProtocolId,
        /// To.
        to: ProtocolId,
        /// Base mint.
        base_mint: Pubkey,
        /// Destination pool.
        pool: Option<Pubkey>,
        /// Instruction.
        position: InvocationPosition,
    },
}

impl Observed {
    /// Convert to the strategy-facing event model.
    ///
    /// `index` distinguishes several events from one transaction and must be
    /// assigned in a stable order (the order [`ProtocolAdapter::decode_transaction`]
    /// returns them) so replays produce identical keys.
    #[must_use]
    pub fn to_market_event(
        &self,
        signature: Signature,
        index: u16,
        provenance: EventProvenance,
    ) -> MarketEvent {
        let (kind, payload) = match self {
            Self::Swap(swap) => (
                EventKind::Swap,
                MarketPayload::Swap {
                    protocol: swap.protocol,
                    pool: swap.pool,
                    trader: swap.trader,
                    base_in: swap.base_amount,
                    quote_in: swap.quote_amount,
                    base_is_input: swap.side == Side::Sell,
                },
            ),
            Self::PoolCreated {
                protocol,
                pool,
                base_mint,
                quote_mint,
                creator,
                ..
            } => (
                EventKind::PoolCreated,
                MarketPayload::PoolCreated {
                    protocol: *protocol,
                    pool: *pool,
                    base_mint: *base_mint,
                    quote_mint: *quote_mint,
                    creator: *creator,
                },
            ),
            Self::Migration {
                from,
                to,
                base_mint,
                pool,
                ..
            } => (
                EventKind::Migration,
                MarketPayload::Migration {
                    from: *from,
                    to: *to,
                    base_mint: *base_mint,
                    pool: *pool,
                },
            ),
        };
        MarketEvent {
            key: EventKey {
                kind,
                signature,
                index,
            },
            provenance,
            payload,
        }
    }
}

/// A layout version an adapter understands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayoutVersion {
    /// What the layout describes.
    pub structure: &'static str,
    /// Exact byte length(s) accepted, or the rule.
    pub rule: &'static str,
}

/// The per-protocol state a quote is computed from.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PoolSnapshot {
    /// pump.fun bonding curve.
    PumpCurve(pump::CurveSnapshot),
    /// PumpSwap pool.
    PumpSwap(pumpswap::PoolSnapshot),
    /// Raydium CPMM pool.
    RaydiumCpmm(Box<raydium_cpmm::PoolSnapshot>),
    /// Raydium AMM v4 pool.
    RaydiumAmmV4(raydium_amm_v4::PoolSnapshot),
}

/// The adapter interface.
pub trait ProtocolAdapter: Send + Sync {
    /// Which protocol.
    fn id(&self) -> ProtocolId;

    /// Programs this adapter decodes.
    fn program_ids(&self) -> &'static [Pubkey];

    /// Layouts this build understands.
    fn supported_layouts(&self) -> &'static [LayoutVersion];

    /// Decode every event of this protocol in a transaction, in execution
    /// order. Pure. A transaction that does not touch the protocol yields an
    /// empty list; one that does but cannot be decoded is an error.
    ///
    /// # Errors
    /// [`DecodeError`].
    fn decode_transaction(&self, tx: &ChainTransaction) -> Result<Vec<Observed>, DecodeError>;

    /// Quote against a snapshot. Pure and deterministic.
    ///
    /// # Errors
    /// [`QuoteError`].
    fn quote(&self, snapshot: &PoolSnapshot, request: &QuoteRequest) -> Result<Quote, QuoteError>;

    /// Build the swap for a quote, guard included.
    ///
    /// # Errors
    /// [`BuildError`].
    fn build_swap(
        &self,
        snapshot: &PoolSnapshot,
        quote: &Quote,
        ctx: &BuildContext,
    ) -> Result<SwapInstructions, BuildError>;

    /// Classify why a transaction failed, if this protocol's program (or a
    /// program it called) is the one that failed.
    fn classify_failure(&self, tx: &ChainTransaction) -> Option<ClassifiedFailure>;
}

/// Mints treated as the quote side of a pair when a pool itself does not say
/// which token is which (the Raydium pools are "token 0 / token 1").
pub const QUOTE_ASSETS: &[Pubkey] = &[keys::WSOL_MINT, keys::USDC_MINT];

/// Decide base, quote and direction for a swap between two mints.
///
/// A pool that names no base or quote side is oriented by convention: the
/// side that is a [`QUOTE_ASSETS`] member is the quote. When both or neither
/// are, the input mint is taken as the base and the trade as a sell, which is
/// deterministic and stated rather than guessed per pool.
#[must_use]
pub fn orient(input_mint: Pubkey, output_mint: Pubkey) -> (Pubkey, Pubkey, Side) {
    let quote_in = QUOTE_ASSETS.contains(&input_mint);
    let quote_out = QUOTE_ASSETS.contains(&output_mint);
    if quote_out && !quote_in {
        (input_mint, output_mint, Side::Sell)
    } else if quote_in && !quote_out {
        (output_mint, input_mint, Side::Buy)
    } else {
        (input_mint, output_mint, Side::Sell)
    }
}

/// Find the deepest failed invocation and who called it, from the logs.
///
/// Returns `(failed program, its caller chain from outermost, error)`.
/// `None` when the transaction succeeded, failed outside any instruction,
/// or logs are unavailable.
#[must_use]
pub fn failing_invocation(
    tx: &ChainTransaction,
) -> Option<(Pubkey, Vec<Pubkey>, InstructionFailure)> {
    let Some(TransactionFailure::Instruction { index, error }) = &tx.meta.failure else {
        return None;
    };
    let lines = tx.meta.log_messages.as_ref()?;
    let parsed = tool_chain_tx::LogFrames::parse(lines);
    // The failed frame is the one whose outcome is Failed; with nesting,
    // callers are Incomplete. Take the last Failed frame.
    let (failed_at, failed) = parsed
        .frames
        .iter()
        .enumerate()
        .rev()
        .find(|(_, f)| matches!(f.outcome, tool_chain_tx::FrameOutcome::Failed(_)))?;
    // Callers: walk back for strictly decreasing depths.
    let mut chain = Vec::new();
    let mut depth = failed.depth;
    for frame in parsed.frames[..failed_at].iter().rev() {
        if frame.depth < depth {
            chain.push(frame.program);
            depth = frame.depth;
        }
    }
    chain.reverse();
    // The failing frame must sit under the top-level instruction the error
    // names; if the logs disagree, attribute nothing rather than guess.
    let outer_frames: Vec<usize> = parsed
        .frames
        .iter()
        .enumerate()
        .filter(|(_, f)| f.depth == 1)
        .map(|(i, _)| i)
        .collect();
    let owner = outer_frames.iter().rposition(|&i| i <= failed_at)?;
    if owner != usize::from(*index) {
        return None;
    }
    Some((failed.program, chain, error.clone()))
}
