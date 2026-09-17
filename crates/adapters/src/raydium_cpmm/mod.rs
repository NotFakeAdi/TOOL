//! Raydium CPMM adapter.
//!
//! Program `CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C` (devnet
//! `DRaycpLY18LhpbydsBWbVJtxpNv9oXPgjRSfpF2bWpYb`).
//!
//! Unlike the pump programs, CPMM publishes its `SwapEvent` with Anchor's
//! `emit!`, which writes it to the **logs**. Logs are truncated by the
//! runtime under load, so a swap whose event was truncated away is reported
//! as [`DecodeError::Unavailable`] rather than guessed at.

pub mod build;
pub mod layout;
pub mod pool;

use tool_chain_tx::anchor::log_events;
use tool_chain_tx::{ChainTransaction, InstructionFailure, Invocation, InvocationPosition};
use tool_types::{Amount, ProtocolId, Pubkey, Side};

use crate::common_errors::classify_common;
use crate::{
    BuildContext, BuildError, ClassifiedFailure, DecodeError, FailureClass, FeeBreakdown,
    LayoutVersion, Observed, PoolSnapshot as AnySnapshot, ProtocolAdapter, Quote, QuoteError,
    QuoteRequest, QuoteRequestObserved, SwapAmount, SwapInstructions, SwapObservation,
    failing_invocation, keys,
};
use layout::{SwapEvent, SwapInstruction, accounts};

pub use pool::{PoolFill, PoolSnapshot, TradeDirection};

/// The accounts of a CPMM swap the adapter reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwapAccounts {
    /// Signer.
    pub payer: Pubkey,
    /// Fee config.
    pub amm_config: Pubkey,
    /// Pool.
    pub pool: Pubkey,
    /// Trader's input token account.
    pub user_input_account: Pubkey,
    /// Trader's output token account.
    pub user_output_account: Pubkey,
    /// Pool's input vault.
    pub input_vault: Pubkey,
    /// Pool's output vault.
    pub output_vault: Pubkey,
    /// Input mint.
    pub input_mint: Pubkey,
    /// Output mint.
    pub output_mint: Pubkey,
}

impl SwapAccounts {
    fn from_invocation(list: &[Pubkey]) -> Result<Self, DecodeError> {
        if list.len() < accounts::COUNT {
            return Err(DecodeError::MissingAccounts {
                what: "Raydium CPMM swap",
                found: list.len(),
                needed: accounts::COUNT,
            });
        }
        Ok(Self {
            payer: list[accounts::PAYER],
            amm_config: list[accounts::AMM_CONFIG],
            pool: list[accounts::POOL_STATE],
            user_input_account: list[accounts::INPUT_TOKEN_ACCOUNT],
            user_output_account: list[accounts::OUTPUT_TOKEN_ACCOUNT],
            input_vault: list[accounts::INPUT_VAULT],
            output_vault: list[accounts::OUTPUT_VAULT],
            input_mint: list[accounts::INPUT_MINT],
            output_mint: list[accounts::OUTPUT_MINT],
        })
    }
}

/// A decoded swap: instruction, accounts and the logged event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedSwap {
    /// Position of the swap instruction.
    pub position: InvocationPosition,
    /// The instruction.
    pub instruction: SwapInstruction,
    /// Its accounts.
    pub accounts: SwapAccounts,
    /// The logged event.
    pub event: SwapEvent,
    /// Input decimals, from the transaction's token balances.
    pub input_decimals: u8,
    /// Output decimals.
    pub output_decimals: u8,
    /// The program that invoked the swap, when it was a CPI.
    pub caller: Option<Pubkey>,
}

fn decimals_of(
    tx: &ChainTransaction,
    account: &Pubkey,
    what: &'static str,
) -> Result<u8, DecodeError> {
    tx.token_change(account)
        .map(|c| c.decimals)
        .ok_or_else(|| DecodeError::Unavailable {
            what,
            detail: "token account has no balance snapshot in the transaction".to_owned(),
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

/// Decode every swap in a successful transaction.
///
/// # Errors
/// [`DecodeError`], including [`DecodeError::Unavailable`] when the logs were
/// truncated and an event is therefore missing.
pub fn decode_swaps(tx: &ChainTransaction) -> Result<Vec<DecodedSwap>, DecodeError> {
    if tx.failed() {
        return Ok(Vec::new());
    }
    let invocations = tx.invocations()?;
    if !invocations
        .iter()
        .any(|i| i.program_id == keys::RAYDIUM_CPMM_PROGRAM)
    {
        return Ok(Vec::new());
    }
    let (events, truncated) = log_events(tx, &keys::RAYDIUM_CPMM_PROGRAM)?;
    let mut out = Vec::new();
    let mut claimed = Vec::new();
    for (index, inv) in invocations.iter().enumerate() {
        if inv.program_id != keys::RAYDIUM_CPMM_PROGRAM {
            continue;
        }
        let Some(instruction) = layout::decode_swap_instruction(inv.data)? else {
            continue;
        };
        claimed.push(index);
        let accounts = SwapAccounts::from_invocation(&inv.accounts)?;
        let mine: Vec<_> = events
            .iter()
            .filter(|e| e.emitter_index == index && e.discriminator == layout::event::SWAP)
            .collect();
        let [emitted] = mine.as_slice() else {
            return Err(if truncated {
                DecodeError::Unavailable {
                    what: "Raydium CPMM SwapEvent",
                    detail: "the runtime truncated the logs this event was written to".to_owned(),
                }
            } else {
                DecodeError::Inconsistent {
                    what: "Raydium CPMM swap",
                    detail: format!("{} swap events for one swap instruction", mine.len()),
                }
            });
        };
        let event = layout::decode_swap_event(&emitted.body)?;
        let inconsistent = |detail: &str| DecodeError::Inconsistent {
            what: "Raydium CPMM swap",
            detail: detail.to_owned(),
        };
        if event.pool_id != accounts.pool {
            return Err(inconsistent("event pool differs from instruction pool"));
        }
        if event.input_mint != accounts.input_mint || event.output_mint != accounts.output_mint {
            return Err(inconsistent("event mints differ from instruction mints"));
        }
        if event.base_input != matches!(instruction, SwapInstruction::BaseInput { .. }) {
            return Err(inconsistent("event direction differs from instruction"));
        }
        out.push(DecodedSwap {
            position: inv.position,
            instruction,
            accounts,
            event,
            input_decimals: decimals_of(tx, &accounts.input_vault, "Raydium CPMM input decimals")?,
            output_decimals: decimals_of(
                tx,
                &accounts.output_vault,
                "Raydium CPMM output decimals",
            )?,
            caller: caller_of(&invocations, index),
        });
    }
    crate::claims::every_trade_event_claimed(
        &events,
        &[layout::event::SWAP],
        &claimed,
        "Raydium CPMM SwapEvent",
    )?;
    Ok(out)
}

/// What the trader submitted.
#[must_use]
pub const fn requested(ix: &SwapInstruction) -> QuoteRequestObserved {
    match *ix {
        SwapInstruction::BaseInput {
            amount_in,
            minimum_amount_out,
        } => QuoteRequestObserved {
            amount: SwapAmount::ExactIn(amount_in),
            limit: minimum_amount_out,
        },
        SwapInstruction::BaseOutput {
            max_amount_in,
            amount_out,
        } => QuoteRequestObserved {
            amount: SwapAmount::ExactOut(amount_out),
            limit: max_amount_in,
        },
    }
}

/// Protocol error names and classes, from the program's `ErrorCode`.
#[must_use]
pub const fn program_error(code: u32) -> Option<(FailureClass, &'static str)> {
    use FailureClass::{AccountMissing, PoolStateChanged, SlippageExceeded, Unknown};
    Some(match code {
        6000 => (PoolStateChanged, "NotApproved"),
        6001 => (AccountMissing, "InvalidOwner"),
        6002 => (PoolStateChanged, "EmptySupply"),
        6003 => (Unknown, "InvalidInput"),
        6004 => (AccountMissing, "IncorrectLpMint"),
        6005 => (SlippageExceeded, "ExceededSlippage"),
        6006 => (PoolStateChanged, "ZeroTradingTokens"),
        6007 => (AccountMissing, "NotSupportMint"),
        6008 => (AccountMissing, "InvalidVault"),
        6009 => (PoolStateChanged, "InitLpAmountTooLess"),
        6010 => (Unknown, "TransferFeeCalculateNotMatch"),
        6011 => (Unknown, "MathOverflow"),
        6012 => (PoolStateChanged, "InsufficientVault"),
        6013 => (Unknown, "InvalidFeeModel"),
        6014 => (Unknown, "NoFeeCollect"),
        6015 => (Unknown, "LamportsCalculateError"),
        _ => return None,
    })
}

/// Classify a failure where CPMM, or a program it called, failed.
#[must_use]
pub fn classify(tx: &ChainTransaction) -> Option<ClassifiedFailure> {
    let (program, callers, error) = failing_invocation(tx)?;
    let cpmm_failed = program == keys::RAYDIUM_CPMM_PROGRAM;
    if !cpmm_failed && callers.last() != Some(&keys::RAYDIUM_CPMM_PROGRAM) {
        return None;
    }
    let (class, name) = match (&error, cpmm_failed) {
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
        structure: "PoolState",
        rule: "637 bytes (source LEN), reserved padding all zero",
    },
    LayoutVersion {
        structure: "AmmConfig",
        rule: "fields through creator_fee_rate, reserved padding all zero",
    },
    LayoutVersion {
        structure: "SwapEvent",
        rule: "exact layout of commit 59fb845",
    },
];

/// Quote against a pool snapshot.
///
/// The pool names its tokens 0 and 1, so the request's side is mapped to a
/// direction with the same orientation rule the decoder uses
/// ([`crate::orient`]): buying means the quote asset goes in.
///
/// # Errors
/// [`QuoteError`].
pub fn quote(snapshot: &PoolSnapshot, request: &QuoteRequest) -> Result<Quote, QuoteError> {
    let direction = snapshot.direction_for_side(request.side);
    let fill = match request.amount {
        SwapAmount::ExactIn(amount) => snapshot.swap_base_input(direction, amount)?,
        SwapAmount::ExactOut(amount) => snapshot.swap_base_output(direction, amount)?,
    };
    let (input_decimals, output_decimals) = snapshot.decimals_of(direction);
    let (input_mint, output_mint) = match direction {
        TradeDirection::ZeroForOne => (snapshot.state.token_0_mint, snapshot.state.token_1_mint),
        TradeDirection::OneForZero => (snapshot.state.token_1_mint, snapshot.state.token_0_mint),
    };
    let amount_in = Amount::new(fill.total_input(), input_decimals);
    let amount_out = Amount::new(fill.received(), output_decimals);
    let guard = Quote::derive_guard(request, amount_in, amount_out)?;
    Ok(Quote {
        protocol: ProtocolId::RaydiumCpmm,
        pool: snapshot.pool,
        request: *request,
        input_mint,
        output_mint,
        amount_in,
        amount_out,
        guard,
        fees: FeeBreakdown {
            mint: if fill.creator_fee_on_input {
                input_mint
            } else {
                output_mint
            },
            lp: fill.trade_fee - fill.protocol_fee - fill.fund_fee,
            protocol: fill.protocol_fee,
            creator: fill.creator_fee,
            other: fill.fund_fee,
            input_transfer_fee: fill.input_transfer_fee,
            output_transfer_fee: fill.output_transfer_fee,
        },
        pool_slot: snapshot.slot,
    })
}

/// The Raydium CPMM adapter.
#[derive(Clone, Copy, Debug, Default)]
pub struct RaydiumCpmmAdapter;

impl ProtocolAdapter for RaydiumCpmmAdapter {
    fn id(&self) -> ProtocolId {
        ProtocolId::RaydiumCpmm
    }

    fn program_ids(&self) -> &'static [Pubkey] {
        &[keys::RAYDIUM_CPMM_PROGRAM]
    }

    fn supported_layouts(&self) -> &'static [LayoutVersion] {
        LAYOUTS
    }

    fn decode_transaction(&self, tx: &ChainTransaction) -> Result<Vec<Observed>, DecodeError> {
        let swaps = decode_swaps(tx)?;
        Ok(swaps
            .into_iter()
            .map(|swap| {
                let e = &swap.event;
                let (base_mint, quote_mint, side) = crate::orient(e.input_mint, e.output_mint);
                let (base_amount, quote_amount) = if side == Side::Sell {
                    // Base went in, quote came out.
                    (
                        Amount::new(e.input_amount + e.input_transfer_fee, swap.input_decimals),
                        Amount::new(
                            e.output_amount - e.output_transfer_fee,
                            swap.output_decimals,
                        ),
                    )
                } else {
                    (
                        Amount::new(
                            e.output_amount - e.output_transfer_fee,
                            swap.output_decimals,
                        ),
                        Amount::new(e.input_amount + e.input_transfer_fee, swap.input_decimals),
                    )
                };
                Observed::Swap(SwapObservation {
                    protocol: ProtocolId::RaydiumCpmm,
                    pool: swap.accounts.pool,
                    trader: swap.accounts.payer,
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
            AnySnapshot::RaydiumCpmm(pool) => quote(pool, request),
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
            AnySnapshot::RaydiumCpmm(pool) => build::build_swap(pool, quote, ctx),
            _ => Err(BuildError::WrongProtocol),
        }
    }

    fn classify_failure(&self, tx: &ChainTransaction) -> Option<ClassifiedFailure> {
        classify(tx)
    }
}
