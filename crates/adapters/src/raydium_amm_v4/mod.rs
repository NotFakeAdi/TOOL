//! Raydium AMM v4 adapter.
//!
//! Program `675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8` (devnet
//! `DRaya7Kj3aMWQSy19kSjvmuwq9docCHofyP9kanQGaav`).
//!
//! This program is not Anchor and emits no structured event: it writes a
//! `ray_log:` line, base64 of a bincode struct, into its logs. That line
//! carries the reserves it priced against, so a swap is reconstructed from
//! it — and, like the CPMM adapter, a swap whose log the runtime truncated
//! is reported as unavailable rather than guessed.

pub mod build;
pub mod layout;
pub mod pool;

use base64::Engine as _;
use tool_chain_tx::{ChainTransaction, InstructionFailure, Invocation, InvocationPosition};
use tool_types::{Amount, ProtocolId, Pubkey, Side};

use crate::common_errors::classify_common;
use crate::{
    BuildContext, BuildError, ClassifiedFailure, DecodeError, FailureClass, FeeBreakdown,
    LayoutVersion, Observed, PoolSnapshot as AnySnapshot, ProtocolAdapter, Quote, QuoteError,
    QuoteRequest, QuoteRequestObserved, SwapAmount, SwapInstructions, SwapObservation,
    failing_invocation, keys, orient,
};
use layout::{RayLog, SwapDirection, SwapInstruction};

pub use pool::{PoolFill, PoolSnapshot};

/// The prefix the program writes its trade log with.
const RAY_LOG_PREFIX: &str = "ray_log: ";

/// The accounts of an AMM v4 swap the adapter reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwapAccounts {
    /// AMM account.
    pub amm: Pubkey,
    /// Coin vault.
    pub coin_vault: Pubkey,
    /// Priced-coin vault.
    pub pc_vault: Pubkey,
    /// Trader's source token account.
    pub user_source: Pubkey,
    /// Trader's destination token account.
    pub user_destination: Pubkey,
    /// Trader.
    pub user_owner: Pubkey,
}

impl SwapAccounts {
    fn from_invocation(ix: &SwapInstruction, list: &[Pubkey]) -> Result<Self, DecodeError> {
        let (coin, pc) = ix
            .vault_indices(list.len())
            .ok_or(DecodeError::MissingAccounts {
                what: "Raydium AMM v4 swap",
                found: list.len(),
                needed: if ix.is_v2() { 8 } else { 17 },
            })?;
        let (source, destination, owner) =
            ix.user_indices(list.len())
                .ok_or(DecodeError::MissingAccounts {
                    what: "Raydium AMM v4 swap",
                    found: list.len(),
                    needed: if ix.is_v2() { 8 } else { 17 },
                })?;
        Ok(Self {
            amm: list[SwapInstruction::AMM_INDEX],
            coin_vault: list[coin],
            pc_vault: list[pc],
            user_source: list[source],
            user_destination: list[destination],
            user_owner: list[owner],
        })
    }
}

/// A decoded swap: instruction, accounts and the `ray_log` line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedSwap {
    /// Position of the swap instruction.
    pub position: InvocationPosition,
    /// The instruction.
    pub instruction: SwapInstruction,
    /// Its accounts.
    pub accounts: SwapAccounts,
    /// The logged trade.
    pub log: RayLog,
    /// Coin decimals, from the transaction's token balances.
    pub coin_decimals: u8,
    /// Priced-coin decimals.
    pub pc_decimals: u8,
    /// Coin mint, from the transaction's token balances.
    pub coin_mint: Pubkey,
    /// Priced-coin mint.
    pub pc_mint: Pubkey,
    /// The program that invoked the swap, when it was a CPI.
    pub caller: Option<Pubkey>,
}

impl DecodedSwap {
    /// Input and output mints, from the logged direction.
    #[must_use]
    pub const fn mints(&self) -> (Pubkey, Pubkey) {
        match self.log.direction {
            SwapDirection::CoinToPc => (self.coin_mint, self.pc_mint),
            SwapDirection::PcToCoin => (self.pc_mint, self.coin_mint),
        }
    }

    /// Input and output decimals.
    #[must_use]
    pub const fn decimals(&self) -> (u8, u8) {
        match self.log.direction {
            SwapDirection::CoinToPc => (self.coin_decimals, self.pc_decimals),
            SwapDirection::PcToCoin => (self.pc_decimals, self.coin_decimals),
        }
    }

    /// The vault the trader's input lands in, and the one it comes from.
    #[must_use]
    pub const fn vaults(&self) -> (Pubkey, Pubkey) {
        match self.log.direction {
            SwapDirection::CoinToPc => (self.accounts.coin_vault, self.accounts.pc_vault),
            SwapDirection::PcToCoin => (self.accounts.pc_vault, self.accounts.coin_vault),
        }
    }
}

fn mint_and_decimals(
    tx: &ChainTransaction,
    account: &Pubkey,
    what: &'static str,
) -> Result<(Pubkey, u8), DecodeError> {
    tx.token_change(account)
        .map(|c| (c.mint, c.decimals))
        .ok_or_else(|| DecodeError::Unavailable {
            what,
            detail: "vault has no balance snapshot in the transaction".to_owned(),
        })
}

fn caller_of(invocations: &[Invocation<'_>], index: usize) -> Option<Pubkey> {
    let inv = &invocations[index];
    if inv.stack_height <= 1 {
        return None;
    }
    invocations[..index]
        .iter()
        .rev()
        .take_while(|p| p.position.outer == inv.position.outer)
        .find(|p| p.stack_height + 1 == inv.stack_height)
        .map(|p| p.program_id)
}

/// The trade `ray_log` in one log line, if the line is one.
///
/// # Errors
/// [`DecodeError`] for a `ray_log:` line whose payload does not decode.
fn trade_log(message: &str) -> Result<Option<layout::RayLog>, DecodeError> {
    let Some(payload) = message.strip_prefix(RAY_LOG_PREFIX) else {
        return Ok(None);
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .map_err(|_| DecodeError::Invalid {
            what: "Raydium AMM v4 ray_log",
            reason: "payload is not base64",
        })?;
    layout::decode_ray_log(&bytes)
}

/// Decode every swap in a successful transaction.
///
/// # Errors
/// [`DecodeError`], including [`DecodeError::Unavailable`] when the logs were
/// truncated and a `ray_log` line is therefore missing.
pub fn decode_swaps(tx: &ChainTransaction) -> Result<Vec<DecodedSwap>, DecodeError> {
    if tx.failed() {
        return Ok(Vec::new());
    }
    let invocations = tx.invocations()?;
    if !invocations
        .iter()
        .any(|i| i.program_id == keys::RAYDIUM_AMM_V4_PROGRAM)
    {
        return Ok(Vec::new());
    }
    let (frames, parsed) = tx.frames_by_invocation()?;
    let mut out = Vec::new();
    for (index, inv) in invocations.iter().enumerate() {
        if inv.program_id != keys::RAYDIUM_AMM_V4_PROGRAM {
            continue;
        }
        let Some(instruction) = layout::decode_swap_instruction(inv.data)? else {
            // Fail closed: a trade ray_log from an instruction this adapter
            // does not recognise is a trade it would otherwise miss.
            let frame = frames.get(index).and_then(Option::as_ref);
            if frame.is_some_and(|f| {
                f.messages
                    .iter()
                    .any(|m| trade_log(m).is_ok_and(|l| l.is_some()))
            }) {
                return Err(DecodeError::UnsupportedLayout {
                    what: "Raydium AMM v4 ray_log",
                    detail: "a trade ray_log was written by an instruction this adapter does not recognise",
                });
            }
            continue;
        };
        let accounts = SwapAccounts::from_invocation(&instruction, &inv.accounts)?;
        let Some(frame) = frames.get(index).and_then(Option::as_ref) else {
            return Err(DecodeError::Unavailable {
                what: "Raydium AMM v4 ray_log",
                detail: if parsed.truncated {
                    "the runtime truncated the logs".to_owned()
                } else {
                    "no log frame for this invocation".to_owned()
                },
            });
        };
        let mut logs = Vec::new();
        for message in &frame.messages {
            if let Some(log) = trade_log(message)? {
                logs.push(log);
            }
        }
        let [log] = logs.as_slice() else {
            return Err(DecodeError::Inconsistent {
                what: "Raydium AMM v4 swap",
                detail: format!(
                    "{} trade ray_log lines for one swap instruction",
                    logs.len()
                ),
            });
        };
        if log.base_in != instruction.base_in() {
            return Err(DecodeError::Inconsistent {
                what: "Raydium AMM v4 swap",
                detail: "ray_log direction differs from the instruction".to_owned(),
            });
        }
        let (coin_mint, coin_decimals) =
            mint_and_decimals(tx, &accounts.coin_vault, "Raydium AMM v4 coin vault")?;
        let (pc_mint, pc_decimals) =
            mint_and_decimals(tx, &accounts.pc_vault, "Raydium AMM v4 pc vault")?;
        out.push(DecodedSwap {
            position: inv.position,
            instruction,
            accounts,
            log: *log,
            coin_decimals,
            pc_decimals,
            coin_mint,
            pc_mint,
            caller: caller_of(&invocations, index),
        });
    }
    Ok(out)
}

/// What the trader submitted.
#[must_use]
pub const fn requested(ix: &SwapInstruction) -> QuoteRequestObserved {
    match *ix {
        SwapInstruction::BaseIn {
            amount_in,
            minimum_amount_out,
            ..
        } => QuoteRequestObserved {
            amount: SwapAmount::ExactIn(amount_in),
            limit: minimum_amount_out,
        },
        SwapInstruction::BaseOut {
            max_amount_in,
            amount_out,
            ..
        } => QuoteRequestObserved {
            amount: SwapAmount::ExactOut(amount_out),
            limit: max_amount_in,
        },
    }
}

/// Protocol error names and classes, by `AmmError` ordinal.
#[must_use]
pub const fn program_error(code: u32) -> Option<(FailureClass, &'static str)> {
    use FailureClass::{
        AccountMissing, InsufficientFunds, PoolStateChanged, SlippageExceeded, Unknown,
    };
    Some(match code {
        0 => (Unknown, "AlreadyInUse"),
        1 => (AccountMissing, "InvalidProgramAddress"),
        2 => (AccountMissing, "ExpectedMint"),
        3 => (AccountMissing, "ExpectedAccount"),
        4 => (AccountMissing, "InvalidCoinVault"),
        5 => (AccountMissing, "InvalidPCVault"),
        10 => (AccountMissing, "InvalidOpenOrders"),
        11 => (AccountMissing, "InvalidMarket"),
        12 => (AccountMissing, "InvalidMarketProgram"),
        13 => (AccountMissing, "InvalidTargetOrders"),
        14 => (AccountMissing, "AccountNeedWriteable"),
        15 => (AccountMissing, "AccountNeedReadOnly"),
        16 => (AccountMissing, "InvalidCoinMint"),
        17 => (AccountMissing, "InvalidPCMint"),
        18 => (AccountMissing, "InvalidOwner"),
        21 => (AccountMissing, "InvalidSignAccount"),
        22 => (PoolStateChanged, "InvalidStatus"),
        23 => (Unknown, "InvalidInstruction"),
        24 => (AccountMissing, "WrongAccountsNumber"),
        27 => (AccountMissing, "InvalidAmmAccountOwner"),
        29 => (Unknown, "InvalidInput"),
        30 => (SlippageExceeded, "ExceededSlippage"),
        31 => (Unknown, "CalculationExRateFailure"),
        32 => (Unknown, "CheckedSubOverflow"),
        33 => (Unknown, "CheckedAddOverflow"),
        34 => (Unknown, "CheckedMulOverflow"),
        35 => (Unknown, "CheckedDivOverflow"),
        38 => (AccountMissing, "InvalidSplTokenProgram"),
        40 => (InsufficientFunds, "InsufficientFunds"),
        41 => (Unknown, "ConversionFailure"),
        42 => (AccountMissing, "InvalidUserToken"),
        47 => (AccountMissing, "InvalidSysProgramAddress"),
        48 => (Unknown, "InvalidFee"),
        59 => (PoolStateChanged, "NotAllowed"),
        60 => (Unknown, "LamportsCalculateError"),
        _ => return None,
    })
}

/// Classify a failure where AMM v4, or a program it called, failed.
#[must_use]
pub fn classify(tx: &ChainTransaction) -> Option<ClassifiedFailure> {
    let (program, callers, error) = failing_invocation(tx)?;
    let amm_failed = program == keys::RAYDIUM_AMM_V4_PROGRAM;
    if !amm_failed && callers.last() != Some(&keys::RAYDIUM_AMM_V4_PROGRAM) {
        return None;
    }
    let (class, name) = match (&error, amm_failed) {
        (InstructionFailure::Custom(code), true) => program_error(*code)
            .map(|(c, n)| (c, Some(n)))
            .or_else(|| classify_common(&program, &error).map(|(c, n)| (c, Some(n))))
            .unwrap_or((FailureClass::Unknown, None)),
        _ => classify_common(&program, &error)
            .map_or((FailureClass::Unknown, None), |(c, n)| (c, Some(n))),
    };
    Some(ClassifiedFailure {
        program,
        error,
        class,
        name,
    })
}

const LAYOUTS: &[LayoutVersion] = &[
    LayoutVersion {
        structure: "AmmInfo",
        rule: "exactly 752 bytes",
    },
    LayoutVersion {
        structure: "ray_log",
        rule: "57-byte bincode SwapBaseIn/SwapBaseOut logs",
    },
];

impl PoolSnapshot {
    /// The direction a [`Side`] means for this pool, using the shared
    /// orientation rule: buying takes the quote asset in.
    #[must_use]
    pub fn direction_for_side(&self, side: Side) -> SwapDirection {
        let (base, _quote, _side) = orient(self.state.coin_mint, self.state.pc_mint);
        let base_is_coin = base == self.state.coin_mint;
        match (side, base_is_coin) {
            (Side::Sell, true) | (Side::Buy, false) => SwapDirection::CoinToPc,
            (Side::Sell, false) | (Side::Buy, true) => SwapDirection::PcToCoin,
        }
    }
}

/// Quote against a pool snapshot.
///
/// # Errors
/// [`QuoteError`].
pub fn quote(snapshot: &PoolSnapshot, request: &QuoteRequest) -> Result<Quote, QuoteError> {
    let direction = snapshot.direction_for_side(request.side);
    let fill = match request.amount {
        SwapAmount::ExactIn(amount) => snapshot.swap_base_in(direction, amount)?,
        SwapAmount::ExactOut(amount) => snapshot.swap_base_out(direction, amount)?,
    };
    let (input_decimals, output_decimals) = snapshot.decimals(direction);
    let (input_mint, output_mint) = snapshot.mints(direction);
    let amount_in = Amount::new(fill.amount_in, input_decimals);
    let amount_out = Amount::new(fill.amount_out, output_decimals);
    let guard = Quote::derive_guard(request, amount_in, amount_out)?;
    Ok(Quote {
        protocol: ProtocolId::RaydiumAmmV4,
        pool: snapshot.amm,
        request: *request,
        input_mint,
        output_mint,
        amount_in,
        amount_out,
        guard,
        fees: FeeBreakdown {
            mint: input_mint,
            // The whole swap fee stays with the pool's liquidity.
            lp: fill.fee,
            protocol: 0,
            creator: 0,
            other: 0,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
        },
        pool_slot: snapshot.slot,
    })
}

/// The Raydium AMM v4 adapter.
#[derive(Clone, Copy, Debug, Default)]
pub struct RaydiumAmmV4Adapter;

impl ProtocolAdapter for RaydiumAmmV4Adapter {
    fn id(&self) -> ProtocolId {
        ProtocolId::RaydiumAmmV4
    }

    fn program_ids(&self) -> &'static [Pubkey] {
        &[keys::RAYDIUM_AMM_V4_PROGRAM]
    }

    fn supported_layouts(&self) -> &'static [LayoutVersion] {
        LAYOUTS
    }

    fn decode_transaction(&self, tx: &ChainTransaction) -> Result<Vec<Observed>, DecodeError> {
        let swaps = decode_swaps(tx)?;
        Ok(swaps
            .into_iter()
            .map(|swap| {
                let (input_mint, output_mint) = swap.mints();
                let (input_decimals, output_decimals) = swap.decimals();
                let (base_mint, quote_mint, side) = orient(input_mint, output_mint);
                let (base_amount, quote_amount) = if side == Side::Sell {
                    (
                        Amount::new(swap.log.amount_in(), input_decimals),
                        Amount::new(swap.log.amount_out(), output_decimals),
                    )
                } else {
                    (
                        Amount::new(swap.log.amount_out(), output_decimals),
                        Amount::new(swap.log.amount_in(), input_decimals),
                    )
                };
                Observed::Swap(SwapObservation {
                    protocol: ProtocolId::RaydiumAmmV4,
                    pool: swap.accounts.amm,
                    trader: swap.accounts.user_owner,
                    base_mint,
                    quote_mint,
                    side,
                    base_amount,
                    quote_amount,
                    position: swap.position,
                    requested: requested(&swap.instruction),
                })
            })
            .collect())
    }

    fn quote(&self, snapshot: &AnySnapshot, request: &QuoteRequest) -> Result<Quote, QuoteError> {
        match snapshot {
            AnySnapshot::RaydiumAmmV4(pool) => quote(pool, request),
            _ => Err(QuoteError::WrongProtocol),
        }
    }

    fn build_swap(
        &self,
        snapshot: &AnySnapshot,
        quote: &Quote,
        ctx: &BuildContext,
    ) -> Result<SwapInstructions, BuildError> {
        match snapshot {
            AnySnapshot::RaydiumAmmV4(pool) => build::build_swap(pool, quote, ctx),
            _ => Err(BuildError::WrongProtocol),
        }
    }

    fn classify_failure(&self, tx: &ChainTransaction) -> Option<ClassifiedFailure> {
        classify(tx)
    }
}
