//! PumpSwap AMM adapter.
//!
//! Program `pAMMBay6oceH9fJKBRHGP5D4bD4sWpmSwMn52FMfXEA`. Swaps are decoded
//! from the instruction and the `BuyEvent`/`SellEvent` it emits by self-CPI,
//! cross-checked against each other. The events carry the **pre-trade** pool
//! reserves, so a quote can be reproduced from the trade's own transaction
//! without any other source.

pub mod build;
pub mod layout;
pub mod pool;

use tool_chain_tx::anchor::{EmittedEvent, cpi_events};
use tool_chain_tx::{ChainTransaction, InstructionFailure, Invocation, InvocationPosition};
use tool_types::{Amount, ProtocolId, Pubkey, Side};

use crate::common_errors::classify_common;
use crate::{
    BuildContext, BuildError, ClassifiedFailure, DecodeError, FailureClass, FeeBreakdown,
    LayoutVersion, Observed, PoolSnapshot as AnySnapshot, ProtocolAdapter, Quote, QuoteError,
    QuoteRequest, QuoteRequestObserved, SwapAmount, SwapInstructions, SwapObservation,
    failing_invocation, keys,
};
use layout::{TradeEvent, TradeInstruction};

pub use pool::{PoolFees, PoolFill, PoolSnapshot};

/// The accounts of a trade instruction the adapter reads, by role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TradeAccounts {
    /// Pool.
    pub pool: Pubkey,
    /// Trader.
    pub user: Pubkey,
    /// Base mint.
    pub base_mint: Pubkey,
    /// Quote mint.
    pub quote_mint: Pubkey,
    /// Trader's base token account.
    pub user_base_account: Pubkey,
    /// Trader's quote token account.
    pub user_quote_account: Pubkey,
    /// Pool base vault.
    pub pool_base_account: Pubkey,
    /// Pool quote vault.
    pub pool_quote_account: Pubkey,
    /// Protocol fee recipient.
    pub protocol_fee_recipient: Pubkey,
    /// Protocol fee recipient's quote token account.
    pub protocol_fee_recipient_token_account: Pubkey,
    /// Coin-creator vault quote token account.
    pub coin_creator_vault_ata: Pubkey,
    /// Accounts passed after the ones the IDL names.
    ///
    /// Upgrades append accounts here (`pool_v2`, a buyback fee recipient and
    /// its quote ATA, cashback accounts). Their number and order vary in
    /// practice — recorded `buy_exact_quote_in` instructions carry between
    /// three and seven — so the adapter keeps them rather than assigning
    /// roles by position.
    pub extra_accounts: Vec<Pubkey>,
}

impl TradeAccounts {
    fn from_invocation(ix: &TradeInstruction, accounts: &[Pubkey]) -> Result<Self, DecodeError> {
        let needed = ix.named_accounts();
        if accounts.len() < needed {
            return Err(DecodeError::MissingAccounts {
                what: "PumpSwap trade instruction",
                found: accounts.len(),
                needed,
            });
        }
        Ok(Self {
            pool: accounts[0],
            user: accounts[1],
            base_mint: accounts[3],
            quote_mint: accounts[4],
            user_base_account: accounts[5],
            user_quote_account: accounts[6],
            pool_base_account: accounts[7],
            pool_quote_account: accounts[8],
            protocol_fee_recipient: accounts[9],
            protocol_fee_recipient_token_account: accounts[10],
            coin_creator_vault_ata: accounts[17],
            extra_accounts: accounts[needed..].to_vec(),
        })
    }
}

/// A decoded trade: instruction, accounts, and the event it emitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedTrade {
    /// Position of the trade instruction.
    pub position: InvocationPosition,
    /// The instruction.
    pub instruction: TradeInstruction,
    /// Its accounts by role.
    pub accounts: TradeAccounts,
    /// The emitted event, carrying pre-trade reserves.
    pub event: TradeEvent,
    /// Base decimals, from the transaction's token balances.
    pub base_decimals: u8,
    /// Quote decimals, from the transaction's token balances.
    pub quote_decimals: u8,
    /// The program that invoked the trade, when it was a CPI.
    pub caller: Option<Pubkey>,
}

/// A `boost_buy_and_burn`: the boost authority spends the pool's boost vault
/// on base tokens and burns them. It moves the pool's reserves like any buy,
/// so it is observed as a swap; the program charges it no fees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedBoost {
    /// Position of the instruction.
    pub position: InvocationPosition,
    /// Quote the instruction asked to spend.
    pub quote_amount_in: u64,
    /// The instruction's guard: least base to burn.
    pub min_base_amount_burned: u64,
    /// Pool.
    pub pool: Pubkey,
    /// Base mint.
    pub base_mint: Pubkey,
    /// Quote mint.
    pub quote_mint: Pubkey,
    /// Pool base vault.
    pub pool_base_account: Pubkey,
    /// Pool quote vault.
    pub pool_quote_account: Pubkey,
    /// The vault authority that bought (the event's `user`).
    pub boost_vault_authority: Pubkey,
    /// The `BuyEvent` it emitted, carrying pre-trade reserves.
    pub event: TradeEvent,
    /// Base decimals.
    pub base_decimals: u8,
    /// Quote decimals.
    pub quote_decimals: u8,
}

/// Accounts the IDL names for `boost_buy_and_burn`.
const BOOST_ACCOUNTS: usize = 13;

fn decode_boost_at(
    tx: &ChainTransaction,
    events: &[EmittedEvent],
    invocations: &[Invocation<'_>],
    index: usize,
) -> Result<Option<DecodedBoost>, DecodeError> {
    let inv = &invocations[index];
    if inv.program_id != keys::PUMP_AMM_PROGRAM
        || !inv
            .data
            .starts_with(&layout::instruction::BOOST_BUY_AND_BURN)
    {
        return Ok(None);
    }
    let mut r = crate::bytes::Reader::new(&inv.data[8..], "PumpSwap boost_buy_and_burn args");
    let quote_amount_in = r.u64()?;
    let min_base_amount_burned = r.u64()?;
    if inv.accounts.len() < BOOST_ACCOUNTS {
        return Err(DecodeError::MissingAccounts {
            what: "PumpSwap boost_buy_and_burn",
            found: inv.accounts.len(),
            needed: BOOST_ACCOUNTS,
        });
    }
    let inconsistent = |detail: &str| DecodeError::Inconsistent {
        what: "PumpSwap boost_buy_and_burn",
        detail: detail.to_owned(),
    };
    let mine: Vec<&EmittedEvent> = events
        .iter()
        .filter(|e| {
            e.emitter_index == index
                && (e.discriminator == layout::event::BUY || e.discriminator == layout::event::SELL)
        })
        .collect();
    let [emitted] = mine.as_slice() else {
        return Err(inconsistent(&format!(
            "{} trade events emitted by one boost",
            mine.len()
        )));
    };
    if emitted.discriminator != layout::event::BUY {
        return Err(inconsistent("a boost emitted a sell event"));
    }
    let event = layout::decode_buy_event(&emitted.body)?;
    let pool = inv.accounts[0];
    let boost_vault_authority = inv.accounts[7];
    if event.pool != pool {
        return Err(inconsistent("event pool differs from instruction pool"));
    }
    if event.user != boost_vault_authority {
        return Err(inconsistent("event buyer is not the boost vault authority"));
    }
    if event.lp_fee != 0
        || event.protocol_fee != 0
        || event.coin_creator_fee != 0
        || event.buyback_fee != 0
    {
        return Err(inconsistent("a boost was charged fees"));
    }
    if event.user_quote_amount > quote_amount_in {
        return Err(inconsistent("boost spent more than it asked to"));
    }
    let pool_base_account = inv.accounts[5];
    let pool_quote_account = inv.accounts[6];
    Ok(Some(DecodedBoost {
        position: inv.position,
        quote_amount_in,
        min_base_amount_burned,
        pool,
        base_mint: inv.accounts[3],
        quote_mint: inv.accounts[4],
        pool_base_account,
        pool_quote_account,
        boost_vault_authority,
        event,
        base_decimals: decimals_of(tx, &pool_base_account, "PumpSwap base decimals")?,
        quote_decimals: decimals_of(tx, &pool_quote_account, "PumpSwap quote decimals")?,
    }))
}

/// Indices of invocations this adapter reads trade events from: user trades
/// and boosts.
fn trade_emitters(invocations: &[Invocation<'_>]) -> Vec<usize> {
    invocations
        .iter()
        .enumerate()
        .filter(|(_, i)| {
            i.program_id == keys::PUMP_AMM_PROGRAM
                && (matches!(layout::decode_trade_instruction(i.data), Ok(Some(_)))
                    || i.data.starts_with(&layout::instruction::BOOST_BUY_AND_BURN))
        })
        .map(|(index, _)| index)
        .collect()
}

/// Decode every boost in a successful transaction.
///
/// # Errors
/// [`DecodeError`] when a boost cannot be reconciled with its event.
pub fn decode_boosts(tx: &ChainTransaction) -> Result<Vec<DecodedBoost>, DecodeError> {
    if tx.failed() {
        return Ok(Vec::new());
    }
    let invocations = tx.invocations()?;
    if !invocations
        .iter()
        .any(|i| i.program_id == keys::PUMP_AMM_PROGRAM)
    {
        return Ok(Vec::new());
    }
    let events = cpi_events(tx, &keys::PUMP_AMM_PROGRAM)?;
    let mut out = Vec::new();
    for index in 0..invocations.len() {
        if let Some(boost) = decode_boost_at(tx, &events, &invocations, index)? {
            out.push(boost);
        }
    }
    Ok(out)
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

fn decode_trade_at(
    tx: &ChainTransaction,
    events: &[EmittedEvent],
    invocations: &[Invocation<'_>],
    index: usize,
) -> Result<Option<DecodedTrade>, DecodeError> {
    let inv = &invocations[index];
    if inv.program_id != keys::PUMP_AMM_PROGRAM {
        return Ok(None);
    }
    let Some(instruction) = layout::decode_trade_instruction(inv.data)? else {
        return Ok(None);
    };
    let accounts = TradeAccounts::from_invocation(&instruction, &inv.accounts)?;
    let mine: Vec<&EmittedEvent> = events
        .iter()
        .filter(|e| {
            e.emitter_index == index
                && (e.discriminator == layout::event::BUY || e.discriminator == layout::event::SELL)
        })
        .collect();
    let [emitted] = mine.as_slice() else {
        return Err(DecodeError::Inconsistent {
            what: "PumpSwap trade",
            detail: format!(
                "{} trade events emitted by one trade instruction",
                mine.len()
            ),
        });
    };
    let event = if emitted.discriminator == layout::event::BUY {
        layout::decode_buy_event(&emitted.body)?
    } else {
        layout::decode_sell_event(&emitted.body)?
    };

    let inconsistent = |detail: &str| DecodeError::Inconsistent {
        what: "PumpSwap trade",
        detail: detail.to_owned(),
    };
    if event.pool != accounts.pool {
        return Err(inconsistent("event pool differs from instruction pool"));
    }
    if event.user != accounts.user {
        return Err(inconsistent("event user differs from instruction user"));
    }
    if event.protocol_fee_recipient != accounts.protocol_fee_recipient {
        return Err(inconsistent(
            "event protocol fee recipient differs from instruction",
        ));
    }
    if event.is_buy != instruction.is_buy() {
        return Err(inconsistent("event direction differs from instruction"));
    }
    if event.protocol_fee < event.buyback_fee {
        return Err(inconsistent("buyback share exceeds protocol fee"));
    }
    let base_decimals = decimals_of(tx, &accounts.pool_base_account, "PumpSwap base decimals")?;
    let quote_decimals = decimals_of(tx, &accounts.pool_quote_account, "PumpSwap quote decimals")?;
    Ok(Some(DecodedTrade {
        position: inv.position,
        instruction,
        accounts,
        event,
        base_decimals,
        quote_decimals,
        caller: caller_of(invocations, index),
    }))
}

/// Decode every user trade (`buy`, `sell`, `buy_exact_quote_in`) in a
/// successful transaction. Boosts are decoded by [`decode_boosts`]; both are
/// observed by [`PumpSwapAdapter`].
///
/// # Errors
/// [`DecodeError`] when a trade cannot be reconciled with its event, or when
/// a trade event came from an instruction this adapter does not recognise.
pub fn decode_trades(tx: &ChainTransaction) -> Result<Vec<DecodedTrade>, DecodeError> {
    if tx.failed() {
        return Ok(Vec::new());
    }
    let invocations = tx.invocations()?;
    if !invocations
        .iter()
        .any(|i| i.program_id == keys::PUMP_AMM_PROGRAM)
    {
        return Ok(Vec::new());
    }
    let events = cpi_events(tx, &keys::PUMP_AMM_PROGRAM)?;
    crate::claims::every_trade_event_claimed(
        &events,
        &[layout::event::BUY, layout::event::SELL],
        &trade_emitters(&invocations),
        "PumpSwap trade event",
    )?;
    let mut out = Vec::new();
    for index in 0..invocations.len() {
        if let Some(trade) = decode_trade_at(tx, &events, &invocations, index)? {
            out.push(trade);
        }
    }
    Ok(out)
}

/// What the trader submitted.
#[must_use]
pub const fn requested(ix: &TradeInstruction) -> (Side, QuoteRequestObserved) {
    match *ix {
        TradeInstruction::Buy {
            base_out,
            max_quote,
        } => (
            Side::Buy,
            QuoteRequestObserved {
                amount: SwapAmount::ExactOut(base_out),
                limit: max_quote,
            },
        ),
        TradeInstruction::BuyExactQuoteIn {
            spendable,
            min_base,
        } => (
            Side::Buy,
            QuoteRequestObserved {
                amount: SwapAmount::ExactIn(spendable),
                limit: min_base,
            },
        ),
        TradeInstruction::Sell { base_in, min_quote } => (
            Side::Sell,
            QuoteRequestObserved {
                amount: SwapAmount::ExactIn(base_in),
                limit: min_quote,
            },
        ),
    }
}

/// Protocol error names and classes, from the program IDL.
#[must_use]
pub const fn program_error(code: u32) -> Option<(FailureClass, &'static str)> {
    use FailureClass::{
        AccountMissing, InsufficientFunds, PoolStateChanged, SlippageExceeded, Unknown,
    };
    Some(match code {
        6000 => (Unknown, "FeeBasisPointsExceedsMaximum"),
        6001 => (Unknown, "ZeroBaseAmount"),
        6002 => (Unknown, "ZeroQuoteAmount"),
        6003 => (PoolStateChanged, "TooLittlePoolTokenLiquidity"),
        6004 => (SlippageExceeded, "ExceededSlippage"),
        6005 => (AccountMissing, "InvalidAdmin"),
        6006 => (AccountMissing, "UnsupportedBaseMint"),
        6007 => (AccountMissing, "UnsupportedQuoteMint"),
        6008 => (AccountMissing, "InvalidBaseMint"),
        6009 => (AccountMissing, "InvalidQuoteMint"),
        6010 => (AccountMissing, "InvalidLpMint"),
        6011 => (AccountMissing, "AllProtocolFeeRecipientsShouldBeNonZero"),
        6012 => (AccountMissing, "UnsortedNotUniqueProtocolFeeRecipients"),
        6013 => (AccountMissing, "InvalidProtocolFeeRecipient"),
        6014 => (AccountMissing, "InvalidPoolBaseTokenAccount"),
        6015 => (AccountMissing, "InvalidPoolQuoteTokenAccount"),
        6016 => (PoolStateChanged, "BuyMoreBaseAmountThanPoolReserves"),
        6017 => (PoolStateChanged, "DisabledCreatePool"),
        6018 => (PoolStateChanged, "DisabledDeposit"),
        6019 => (PoolStateChanged, "DisabledWithdraw"),
        6020 => (PoolStateChanged, "DisabledBuy"),
        6021 => (PoolStateChanged, "DisabledSell"),
        6022 => (AccountMissing, "SameMint"),
        6023 => (Unknown, "Overflow"),
        6024 => (Unknown, "Truncation"),
        6025 => (Unknown, "DivisionByZero"),
        6026 => (Unknown, "NewSizeLessThanCurrentSize"),
        6027 => (AccountMissing, "AccountTypeNotSupported"),
        6028 => (Unknown, "OnlyCanonicalPumpPoolsCanHaveCoinCreator"),
        6029 => (AccountMissing, "InvalidAdminSetCoinCreatorAuthority"),
        6030 => (Unknown, "StartTimeInThePast"),
        6031 => (Unknown, "EndTimeInThePast"),
        6032 => (Unknown, "EndTimeBeforeStartTime"),
        6033 => (Unknown, "TimeRangeTooLarge"),
        6034 => (Unknown, "EndTimeBeforeCurrentDay"),
        6035 => (Unknown, "SupplyUpdateForFinishedRange"),
        6036 => (Unknown, "DayIndexAfterEndIndex"),
        6037 => (Unknown, "DayInActiveRange"),
        6038 => (AccountMissing, "InvalidIncentiveMint"),
        6039 => (InsufficientFunds, "BuyNotEnoughQuoteTokensToCoverFees"),
        6040 => (SlippageExceeded, "BuySlippageBelowMinBaseAmountOut"),
        6041 => (PoolStateChanged, "MayhemModeDisabled"),
        6042 => (Unknown, "OnlyPumpPoolsMayhemMode"),
        6043 => (PoolStateChanged, "MayhemModeInDesiredState"),
        6044 => (AccountMissing, "NotEnoughRemainingAccounts"),
        6045 => (AccountMissing, "InvalidSharingConfigBaseMint"),
        6046 => (AccountMissing, "InvalidSharingConfigCoinCreator"),
        6047 => (PoolStateChanged, "CoinCreatorMigratedToSharingConfig"),
        6048 => (PoolStateChanged, "CreatorVaultMigratedToSharingConfig"),
        6049 => (PoolStateChanged, "CashbackNotEnabled"),
        6050 => (Unknown, "OnlyPumpPoolsCashback"),
        6051 => (PoolStateChanged, "CashbackNotInDesiredState"),
        6052 => (Unknown, "TokensInVaultLessThanCashbackEarned"),
        6053 => (AccountMissing, "BuybackFeeRecipientNotAuthorized"),
        6054 => (AccountMissing, "AllBuybackFeeRecipientsShouldBeNonZero"),
        6055 => (AccountMissing, "NotUniqueBuybackFeeRecipients"),
        6056 => (Unknown, "BuybackBasisPointsOutOfRange"),
        6057 => (AccountMissing, "WrongBuybackFeeRecipientsCount"),
        6058 => (AccountMissing, "BuybackFeeRecipientMissing"),
        6059 => (AccountMissing, "MissingCashbackAccounts"),
        6060 => (AccountMissing, "InvalidCashbackAccumulator"),
        6061 => (AccountMissing, "InvalidCashbackAccumulatorAta"),
        6062 => (AccountMissing, "InvalidPoolV2"),
        6063 => (PoolStateChanged, "InsufficientRealQuoteReserves"),
        6066 => (PoolStateChanged, "BoostDisabled"),
        6073 => (AccountMissing, "NotAuthorized"),
        _ => return None,
    })
}

/// Classify a failure where PumpSwap, or a program it called, failed.
#[must_use]
pub fn classify(tx: &ChainTransaction) -> Option<ClassifiedFailure> {
    let (program, callers, error) = failing_invocation(tx)?;
    let amm_failed = program == keys::PUMP_AMM_PROGRAM;
    if !amm_failed && callers.last() != Some(&keys::PUMP_AMM_PROGRAM) {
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
        structure: "Pool",
        rule: "lengths 211/243/245/261, or >=271 with zero padding",
    },
    LayoutVersion {
        structure: "GlobalConfig",
        rule: "fields through the configurable creator fee, zero padding after",
    },
    LayoutVersion {
        structure: "BuyEvent / SellEvent",
        rule: "exact current layout (IDL 2026-09-16)",
    },
];

/// Quote against a pool snapshot.
///
/// # Errors
/// [`QuoteError`].
pub fn quote(snapshot: &PoolSnapshot, request: &QuoteRequest) -> Result<Quote, QuoteError> {
    let fill = match (request.side, request.amount) {
        (Side::Buy, SwapAmount::ExactOut(base)) => snapshot.buy_exact_base(base)?,
        (Side::Buy, SwapAmount::ExactIn(spend)) => snapshot.buy_exact_quote(spend)?,
        (Side::Sell, SwapAmount::ExactIn(base)) => snapshot.sell_exact_base(base)?,
        (Side::Sell, SwapAmount::ExactOut(_)) => {
            return Err(QuoteError::NotSupported(
                "PumpSwap has no exact-output sell",
            ));
        }
    };
    let base = |raw| Amount::new(raw, snapshot.base_decimals);
    let quote_amt = |raw| Amount::new(raw, snapshot.quote_decimals);
    let (input_mint, output_mint, amount_in, amount_out) = if request.side == Side::Buy {
        let paid = fill
            .quote_amount
            .checked_add(fill.total_fee())
            .ok_or(QuoteError::Overflow("buy total"))?;
        (
            snapshot.state.quote_mint,
            snapshot.state.base_mint,
            quote_amt(paid),
            base(fill.base_amount),
        )
    } else {
        let received = fill
            .quote_amount
            .checked_sub(fill.total_fee())
            .ok_or(QuoteError::FeesExceedTrade)?;
        (
            snapshot.state.base_mint,
            snapshot.state.quote_mint,
            base(fill.base_amount),
            quote_amt(received),
        )
    };
    let guard = Quote::derive_guard(request, amount_in, amount_out)?;
    Ok(Quote {
        protocol: ProtocolId::PumpSwap,
        pool: snapshot.pool,
        request: *request,
        input_mint,
        output_mint,
        amount_in,
        amount_out,
        guard,
        fees: FeeBreakdown {
            mint: snapshot.state.quote_mint,
            lp: fill.lp_fee,
            protocol: fill.protocol_fee - fill.buyback_fee,
            creator: fill.creator_fee,
            other: fill.buyback_fee,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
        },
        pool_slot: snapshot.slot,
    })
}

/// The PumpSwap adapter.
#[derive(Clone, Copy, Debug, Default)]
pub struct PumpSwapAdapter;

impl ProtocolAdapter for PumpSwapAdapter {
    fn id(&self) -> ProtocolId {
        ProtocolId::PumpSwap
    }

    fn program_ids(&self) -> &'static [Pubkey] {
        &[keys::PUMP_AMM_PROGRAM]
    }

    fn supported_layouts(&self) -> &'static [LayoutVersion] {
        LAYOUTS
    }

    fn decode_transaction(&self, tx: &ChainTransaction) -> Result<Vec<Observed>, DecodeError> {
        if tx.failed() {
            return Ok(Vec::new());
        }
        let invocations = tx.invocations()?;
        if !invocations
            .iter()
            .any(|i| i.program_id == keys::PUMP_AMM_PROGRAM)
        {
            return Ok(Vec::new());
        }
        let events = cpi_events(tx, &keys::PUMP_AMM_PROGRAM)?;
        crate::claims::every_trade_event_claimed(
            &events,
            &[layout::event::BUY, layout::event::SELL],
            &trade_emitters(&invocations),
            "PumpSwap trade event",
        )?;
        let mut out = Vec::new();
        for index in 0..invocations.len() {
            if let Some(boost) = decode_boost_at(tx, &events, &invocations, index)? {
                out.push(Observed::Swap(SwapObservation {
                    protocol: ProtocolId::PumpSwap,
                    pool: boost.pool,
                    trader: boost.boost_vault_authority,
                    base_mint: boost.base_mint,
                    quote_mint: boost.quote_mint,
                    side: Side::Buy,
                    base_amount: Amount::new(boost.event.base_amount, boost.base_decimals),
                    quote_amount: Amount::new(boost.event.user_quote_amount, boost.quote_decimals),
                    position: boost.position,
                    requested: QuoteRequestObserved {
                        amount: SwapAmount::ExactIn(boost.quote_amount_in),
                        limit: boost.min_base_amount_burned,
                    },
                }));
                continue;
            }
            if let Some(trade) = decode_trade_at(tx, &events, &invocations, index)? {
                let (side, requested) = requested(&trade.instruction);
                out.push(Observed::Swap(SwapObservation {
                    protocol: ProtocolId::PumpSwap,
                    pool: trade.accounts.pool,
                    trader: trade.accounts.user,
                    base_mint: trade.accounts.base_mint,
                    quote_mint: trade.accounts.quote_mint,
                    side,
                    base_amount: Amount::new(trade.event.base_amount, trade.base_decimals),
                    // What the trader actually paid or received, as the
                    // program reports it.
                    quote_amount: Amount::new(trade.event.user_quote_amount, trade.quote_decimals),
                    position: trade.position,
                    requested,
                }));
            }
        }
        for event in &events {
            if event.discriminator != layout::event::CREATE_POOL {
                continue;
            }
            let created = layout::decode_create_pool_event(&event.body)?;
            out.push(Observed::PoolCreated {
                protocol: ProtocolId::PumpSwap,
                pool: created.pool,
                base_mint: created.base_mint,
                quote_mint: created.quote_mint,
                creator: Some(created.coin_creator),
                position: invocations[event.emitter_index].position,
            });
        }
        out.sort_by_key(|o| match o {
            Observed::Swap(s) => s.position,
            Observed::PoolCreated { position, .. } | Observed::Migration { position, .. } => {
                *position
            }
        });
        Ok(out)
    }

    fn quote(&self, snapshot: &AnySnapshot, request: &QuoteRequest) -> Result<Quote, QuoteError> {
        match snapshot {
            AnySnapshot::PumpSwap(pool) => quote(pool, request),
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
            AnySnapshot::PumpSwap(pool) => build::build_swap(pool, quote, ctx),
            _ => Err(BuildError::WrongProtocol),
        }
    }

    fn classify_failure(&self, tx: &ChainTransaction) -> Option<ClassifiedFailure> {
        classify(tx)
    }
}
