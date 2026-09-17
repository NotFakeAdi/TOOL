//! pump.fun bonding-curve adapter.
//!
//! Program `6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P` (mainnet and devnet).
//!
//! Swaps are decoded from the instruction *and* the `TradeEvent` it emits by
//! self-CPI, cross-checked against each other: the event carries the amounts
//! and post-trade reserves, the instruction carries the trader's requested
//! amount and guard and the accounts. A trade instruction without exactly one
//! matching event in a successful transaction is an error, never a guess.

pub mod build;
pub mod curve;
pub mod layout;

use tool_chain_tx::anchor::{EmittedEvent, cpi_events};
use tool_chain_tx::{ChainTransaction, InstructionFailure, Invocation, InvocationPosition};
use tool_types::{Amount, ProtocolId, Pubkey, Side};

use crate::common_errors::classify_common;
use crate::{
    BuildContext, BuildError, ClassifiedFailure, DecodeError, FailureClass, FeeBreakdown,
    LayoutVersion, Observed, PoolSnapshot, ProtocolAdapter, Quote, QuoteError, QuoteRequest,
    QuoteRequestObserved, SwapAmount, SwapInstructions, SwapObservation, failing_invocation, keys,
};
use curve::CurveFill;
use layout::{TradeEvent, TradeInstruction};

pub use curve::CurveSnapshot;

/// SOL decimals.
const SOL_DECIMALS: u8 = 9;

/// The accounts of a trade instruction the adapter reads, by role.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TradeAccounts {
    /// Base mint.
    pub mint: Pubkey,
    /// Bonding curve.
    pub curve: Pubkey,
    /// Curve's base token account.
    pub curve_base_account: Pubkey,
    /// Curve's quote token account (v2 only).
    pub curve_quote_account: Option<Pubkey>,
    /// Trader.
    pub user: Pubkey,
    /// Trader's base token account.
    pub user_base_account: Pubkey,
    /// Protocol fee recipient.
    pub fee_recipient: Pubkey,
    /// Buyback fee recipient, when passed.
    pub buyback_fee_recipient: Option<Pubkey>,
    /// Creator vault.
    pub creator_vault: Pubkey,
}

impl TradeAccounts {
    fn from_invocation(ix: &TradeInstruction, accounts: &[Pubkey]) -> Result<Self, DecodeError> {
        let needed = ix.named_accounts();
        if accounts.len() < needed {
            return Err(DecodeError::MissingAccounts {
                what: "pump trade instruction",
                found: accounts.len(),
                needed,
            });
        }
        Ok(if ix.is_v2() {
            Self {
                mint: accounts[1],
                curve: accounts[10],
                curve_base_account: accounts[11],
                curve_quote_account: Some(accounts[12]),
                user: accounts[13],
                user_base_account: accounts[14],
                fee_recipient: accounts[6],
                buyback_fee_recipient: Some(accounts[8]),
                creator_vault: accounts[16],
            }
        } else {
            let creator_vault = match ix {
                TradeInstruction::Sell { .. } => accounts[8],
                _ => accounts[9],
            };
            Self {
                mint: accounts[2],
                curve: accounts[3],
                curve_base_account: accounts[4],
                curve_quote_account: None,
                user: accounts[6],
                user_base_account: accounts[5],
                fee_recipient: accounts[1],
                // Legacy trades append `bonding_curve_v2` and the buyback
                // recipient after the named accounts; the recipient is last.
                buyback_fee_recipient: (accounts.len() > needed)
                    .then(|| accounts[accounts.len() - 1]),
                creator_vault,
            }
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
    /// The emitted event.
    pub event: TradeEvent,
    /// Base mint decimals, from the transaction's token balances.
    pub base_decimals: u8,
    /// Quote decimals: 9 for SOL, otherwise from token balances.
    pub quote_decimals: u8,
    /// The program that invoked the trade, when it was a CPI.
    pub caller: Option<Pubkey>,
}

impl DecodedTrade {
    /// Whether the curve is quoted in SOL.
    #[must_use]
    pub fn is_sol_quoted(&self) -> bool {
        self.event.quote_mint == Pubkey::default()
    }

    /// Resolved quote mint (wrapped SOL for SOL curves).
    #[must_use]
    pub fn quote_mint(&self) -> Pubkey {
        if self.is_sol_quoted() {
            keys::WSOL_MINT
        } else {
            self.event.quote_mint
        }
    }

    /// The pre-fee quote amount the event reports, in the curve's quote unit.
    #[must_use]
    pub const fn quote_amount(&self) -> u64 {
        self.event.quote_amount
    }

    /// The curve state immediately before this trade, reconstructed from
    /// the event's post-trade reserves and the amounts it moved.
    ///
    /// # Errors
    /// [`DecodeError::Inconsistent`] if the reconstruction under- or
    /// overflows, which a real trade cannot produce.
    pub fn pre_trade_reserves(&self) -> Result<(u64, u64, u64, u64), DecodeError> {
        let e = &self.event;
        let q = e.quote_amount;
        let t = e.token_amount;
        let bad = || DecodeError::Inconsistent {
            what: "pump pre-trade reserves",
            detail: "reconstruction out of range".to_owned(),
        };
        if e.is_buy {
            Ok((
                e.virtual_token_reserves.checked_add(t).ok_or_else(bad)?,
                e.virtual_quote_reserves.checked_sub(q).ok_or_else(bad)?,
                e.real_token_reserves.checked_add(t).ok_or_else(bad)?,
                e.real_quote_reserves.checked_sub(q).ok_or_else(bad)?,
            ))
        } else {
            Ok((
                e.virtual_token_reserves.checked_sub(t).ok_or_else(bad)?,
                e.virtual_quote_reserves.checked_add(q).ok_or_else(bad)?,
                e.real_token_reserves.checked_sub(t).ok_or_else(bad)?,
                e.real_quote_reserves.checked_add(q).ok_or_else(bad)?,
            ))
        }
    }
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

fn events_of<'a>(
    events: &'a [EmittedEvent],
    emitter: usize,
    disc: &[u8; 8],
) -> Vec<&'a EmittedEvent> {
    events
        .iter()
        .filter(|e| e.emitter_index == emitter && e.discriminator == *disc)
        .collect()
}

/// Decode every trade in a successful transaction.
///
/// # Errors
/// [`DecodeError`] when a trade instruction cannot be reconciled with its event.
pub fn decode_trades(tx: &ChainTransaction) -> Result<Vec<DecodedTrade>, DecodeError> {
    if tx.failed() {
        return Ok(Vec::new());
    }
    let invocations = tx.invocations()?;
    if !invocations
        .iter()
        .any(|i| i.program_id == keys::PUMP_PROGRAM)
    {
        return Ok(Vec::new());
    }
    let events = cpi_events(tx, &keys::PUMP_PROGRAM)?;
    let mut out = Vec::new();
    let mut claimed = Vec::new();
    for index in 0..invocations.len() {
        if let Some(trade) = decode_trade_at(tx, &events, &invocations, index)? {
            claimed.push(index);
            out.push(trade);
        }
    }
    crate::claims::every_trade_event_claimed(
        &events,
        &[layout::event::TRADE],
        &claimed,
        "pump TradeEvent",
    )?;
    Ok(out)
}

/// The program that invoked invocation `index`, if it was a CPI.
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
    if inv.program_id != keys::PUMP_PROGRAM {
        return Ok(None);
    }
    let Some(instruction) = layout::decode_trade_instruction(inv.data)? else {
        return Ok(None);
    };
    let accounts = TradeAccounts::from_invocation(&instruction, &inv.accounts)?;
    let emitted = events_of(events, index, &layout::event::TRADE);
    let [emitted] = emitted.as_slice() else {
        return Err(DecodeError::Inconsistent {
            what: "pump trade",
            detail: format!(
                "{} TradeEvents emitted by one trade instruction",
                emitted.len()
            ),
        });
    };
    let event = layout::decode_trade_event(&emitted.body)?;

    let inconsistent = |detail: &str| DecodeError::Inconsistent {
        what: "pump trade",
        detail: detail.to_owned(),
    };
    if event.mint != accounts.mint {
        return Err(inconsistent("event mint differs from instruction mint"));
    }
    if event.user != accounts.user {
        return Err(inconsistent("event user differs from instruction user"));
    }
    if event.fee_recipient != accounts.fee_recipient {
        return Err(inconsistent("event fee recipient differs from instruction"));
    }
    let is_buy_ix = !matches!(
        instruction,
        TradeInstruction::Sell { .. } | TradeInstruction::SellV2 { .. }
    );
    if event.is_buy != is_buy_ix {
        return Err(inconsistent("event direction differs from instruction"));
    }
    if event.quote_mint == Pubkey::default()
        && (event.sol_amount != event.quote_amount
            || event.virtual_sol_reserves != event.virtual_quote_reserves)
    {
        return Err(inconsistent(
            "SOL curve reports different sol and quote fields",
        ));
    }
    if event.fee < event.buyback_fee {
        return Err(inconsistent("buyback share exceeds protocol fee"));
    }

    let base_decimals = decimals_of(tx, &accounts.curve_base_account, "pump base decimals")?;
    let quote_decimals = if event.quote_mint == Pubkey::default() {
        SOL_DECIMALS
    } else {
        let quote_account = accounts
            .curve_quote_account
            .ok_or_else(|| inconsistent("non-SOL quote on a legacy instruction"))?;
        decimals_of(tx, &quote_account, "pump quote decimals")?
    };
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

/// The trader's fixed amount and guard, as submitted.
#[must_use]
pub const fn requested(ix: &TradeInstruction) -> (Side, QuoteRequestObserved) {
    match *ix {
        TradeInstruction::Buy { amount, max_quote }
        | TradeInstruction::BuyV2 { amount, max_quote } => (
            Side::Buy,
            QuoteRequestObserved {
                amount: SwapAmount::ExactOut(amount),
                limit: max_quote,
            },
        ),
        TradeInstruction::BuyExactSolIn {
            spendable,
            min_tokens,
        }
        | TradeInstruction::BuyExactQuoteInV2 {
            spendable,
            min_tokens,
        } => (
            Side::Buy,
            QuoteRequestObserved {
                amount: SwapAmount::ExactIn(spendable),
                limit: min_tokens,
            },
        ),
        TradeInstruction::Sell { amount, min_quote }
        | TradeInstruction::SellV2 { amount, min_quote } => (
            Side::Sell,
            QuoteRequestObserved {
                amount: SwapAmount::ExactIn(amount),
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
        6000 => (AccountMissing, "NotAuthorized"),
        6001 => (Unknown, "AlreadyInitialized"),
        6002 => (SlippageExceeded, "TooMuchSolRequired"),
        6003 => (SlippageExceeded, "TooLittleSolReceived"),
        6004 => (AccountMissing, "MintDoesNotMatchBondingCurve"),
        6005 => (PoolStateChanged, "BondingCurveComplete"),
        6006 => (PoolStateChanged, "BondingCurveNotComplete"),
        6007 => (Unknown, "NotInitialized"),
        6008 => (Unknown, "WithdrawTooFrequent"),
        6009 => (Unknown, "NewSizeShouldBeGreaterThanCurrentSize"),
        6010 => (AccountMissing, "AccountTypeNotSupported"),
        6011 => (
            Unknown,
            "InitialRealTokenReservesShouldBeLessThanTokenTotalSupply",
        ),
        6012 => (
            Unknown,
            "InitialVirtualTokenReservesShouldBeGreaterThanInitialRealTokenReserves",
        ),
        6013 => (Unknown, "FeeBasisPointsGreaterThanMaximum"),
        6014 => (Unknown, "AllZerosWithdrawAuthority"),
        6015 => (
            Unknown,
            "PoolMigrationFeeShouldBeLessThanFinalRealSolReserves",
        ),
        6016 => (
            Unknown,
            "PoolMigrationFeeShouldBeGreaterThanCreatorFeePlusMaxMigrateFees",
        ),
        6017 => (PoolStateChanged, "DisabledWithdraw"),
        6018 => (PoolStateChanged, "DisabledMigrate"),
        6019 => (AccountMissing, "InvalidCreator"),
        6020 => (Unknown, "BuyZeroAmount"),
        6021 => (PoolStateChanged, "NotEnoughTokensToBuy"),
        6022 => (Unknown, "SellZeroAmount"),
        6023 => (InsufficientFunds, "NotEnoughTokensToSell"),
        6024 => (Unknown, "Overflow"),
        6025 => (Unknown, "Truncation"),
        6026 => (Unknown, "DivisionByZero"),
        6027 => (AccountMissing, "NotEnoughRemainingAccounts"),
        6028 => (AccountMissing, "AllFeeRecipientsShouldBeNonZero"),
        6029 => (AccountMissing, "UnsortedNotUniqueFeeRecipients"),
        6030 => (AccountMissing, "CreatorShouldNotBeZero"),
        6031 => (Unknown, "StartTimeInThePast"),
        6032 => (Unknown, "EndTimeInThePast"),
        6033 => (Unknown, "EndTimeBeforeStartTime"),
        6034 => (Unknown, "TimeRangeTooLarge"),
        6035 => (Unknown, "EndTimeBeforeCurrentDay"),
        6036 => (Unknown, "SupplyUpdateForFinishedRange"),
        6037 => (Unknown, "DayIndexAfterEndIndex"),
        6038 => (Unknown, "DayInActiveRange"),
        6039 => (AccountMissing, "InvalidIncentiveMint"),
        6040 => (InsufficientFunds, "BuyNotEnoughSolToCoverRent"),
        6041 => (InsufficientFunds, "BuyNotEnoughSolToCoverFees"),
        6042 => (SlippageExceeded, "BuySlippageBelowMinTokensOut"),
        6043 => (Unknown, "NameTooLong"),
        6044 => (Unknown, "SymbolTooLong"),
        6045 => (Unknown, "UriTooLong"),
        6046 => (PoolStateChanged, "CreateV2Disabled"),
        6047 => (Unknown, "CpitializeMayhemFailed"),
        6048 => (PoolStateChanged, "MayhemModeDisabled"),
        6049 => (PoolStateChanged, "CreatorMigratedToSharingConfig"),
        6050 => (
            PoolStateChanged,
            "UnableToDistributeCreatorVaultMigratedToSharingConfig",
        ),
        6051 => (PoolStateChanged, "SharingConfigNotActive"),
        6052 => (
            AccountMissing,
            "UnableToDistributeCreatorFeesToExecutableRecipient",
        ),
        6053 => (
            AccountMissing,
            "BondingCurveAndSharingConfigCreatorMismatch",
        ),
        6054 => (AccountMissing, "ShareholdersAndRemainingAccountsMismatch"),
        6055 => (AccountMissing, "InvalidShareBps"),
        6056 => (PoolStateChanged, "CashbackNotEnabled"),
        6057 => (AccountMissing, "BuybackFeeRecipientNotAuthorized"),
        6058 => (AccountMissing, "AllBuybackFeeRecipientsShouldBeNonZero"),
        6059 => (AccountMissing, "NotUniqueBuybackFeeRecipients"),
        6060 => (Unknown, "BuybackBasisPointsOutOfRange"),
        6061 => (AccountMissing, "WrongBuybackFeeRecipientsCount"),
        6062 => (AccountMissing, "BuybackFeeRecipientMissing"),
        6063 => (AccountMissing, "UnsupportedQuoteMint"),
        6064 => (AccountMissing, "InvalidQuoteTokenProgram"),
        6065 => (AccountMissing, "InvalidAssociatedQuoteBondingCurve"),
        6066 => (PoolStateChanged, "QuoteMintWhitelistFull"),
        6067 => (PoolStateChanged, "QuoteMintAlreadyWhitelisted"),
        6068 => (PoolStateChanged, "QuoteMintNotWhitelisted"),
        6069 => (PoolStateChanged, "QuoteMintNotEligibleForWhitelist"),
        6070 => (
            AccountMissing,
            "UnableToDistributeCreatorFeesToUninitializedAccount",
        ),
        6071 => (PoolStateChanged, "MayhemModeQuoteMintNotAllowed"),
        6072 => (AccountMissing, "MissingCashbackAccounts"),
        6073 => (AccountMissing, "InvalidCashbackAccumulator"),
        6074 => (AccountMissing, "InvalidBondingCurveV2"),
        6075 => (AccountMissing, "InvalidQuoteControl"),
        6076 => (AccountMissing, "InvalidCashbackRecipient"),
        6077 => (PoolStateChanged, "CreatorFeeNotConfigurable"),
        6078 => (Unknown, "CreatorFeeBpsOutOfRange"),
        6079 => (PoolStateChanged, "CreatorFeeNotEditable"),
        6080 => (PoolStateChanged, "CreatorFeeNotAllowedForCashbackCoin"),
        6081 => (PoolStateChanged, "BondingCurveAlreadyMigrated"),
        6082 => (PoolStateChanged, "CashbackDeprecated"),
        6083 => (PoolStateChanged, "HolderRewardCreatorImmutable"),
        6084 => (PoolStateChanged, "HolderRewardDisabled"),
        6085 => (AccountMissing, "HolderRewardRecipientsMismatch"),
        6086 => (PoolStateChanged, "HolderRewardsRentFloor"),
        6087 => (AccountMissing, "HolderRewardTokenAccountMissing"),
        6088 => (PoolStateChanged, "CtoNotAllowedForMayhemCoin"),
        6089 => (AccountMissing, "CtoNewCreatorRequired"),
        6090 => (PoolStateChanged, "CtoNewCreatorNotAllowed"),
        6091 => (PoolStateChanged, "CreatorFeeNotConfigurableForQuote"),
        6092 => (AccountMissing, "CtoCreatorAccountNotWritable"),
        6093 => (PoolStateChanged, "CtoSharedVaultFrozen"),
        _ => return None,
    })
}

/// Classify a failure where pump, or a program pump called, is the program
/// that failed.
#[must_use]
pub fn classify(tx: &ChainTransaction) -> Option<ClassifiedFailure> {
    let (program, callers, error) = failing_invocation(tx)?;
    let pump_failed = program == keys::PUMP_PROGRAM;
    let called_by_pump = callers.last() == Some(&keys::PUMP_PROGRAM);
    if !pump_failed && !called_by_pump {
        return None;
    }
    let (class, name) = match (&error, pump_failed) {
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

/// The pump.fun adapter.
#[derive(Clone, Copy, Debug, Default)]
pub struct PumpAdapter;

const LAYOUTS: &[LayoutVersion] = &[
    LayoutVersion {
        structure: "BondingCurve",
        rule: "lengths 49/81/82/83/115, or >=125 with zero padding",
    },
    LayoutVersion {
        structure: "Global",
        rule: ">=1045 bytes, fields to 1087, zero padding after",
    },
    LayoutVersion {
        structure: "FeeConfig",
        rule: "tiers + optional exotic fees, zero padding after",
    },
    LayoutVersion {
        structure: "TradeEvent",
        rule: "exact current layout (IDL 2026-09-16)",
    },
];

impl CurveSnapshot {
    fn quote_request(&self, request: &QuoteRequest) -> Result<(CurveFill, Side), QuoteError> {
        Ok(match (request.side, request.amount) {
            (Side::Buy, SwapAmount::ExactOut(tokens)) => {
                (self.buy_exact_tokens(tokens)?, Side::Buy)
            }
            (Side::Buy, SwapAmount::ExactIn(spend)) => (self.buy_exact_quote(spend)?, Side::Buy),
            (Side::Sell, SwapAmount::ExactIn(tokens)) => {
                (self.sell_exact_tokens(tokens)?, Side::Sell)
            }
            (Side::Sell, SwapAmount::ExactOut(_)) => {
                return Err(QuoteError::NotSupported("pump has no exact-output sell"));
            }
        })
    }
}

/// Quote against a curve snapshot.
///
/// # Errors
/// [`QuoteError`].
pub fn quote(snapshot: &CurveSnapshot, request: &QuoteRequest) -> Result<Quote, QuoteError> {
    let (fill, side) = snapshot.quote_request(request)?;
    let base = |raw| Amount::new(raw, snapshot.base_decimals);
    let quote_amt = |raw| Amount::new(raw, snapshot.quote_decimals);
    let (input_mint, output_mint, amount_in, amount_out) = match side {
        Side::Buy => {
            let paid = fill
                .quote
                .checked_add(fill.total_fee())
                .ok_or(QuoteError::Overflow("buy total"))?;
            (
                snapshot.quote_mint,
                snapshot.base_mint,
                quote_amt(paid),
                base(fill.tokens),
            )
        }
        Side::Sell => {
            let received = fill.quote - fill.total_fee();
            (
                snapshot.base_mint,
                snapshot.quote_mint,
                base(fill.tokens),
                quote_amt(received),
            )
        }
    };
    let guard = Quote::derive_guard(request, amount_in, amount_out)?;
    Ok(Quote {
        protocol: ProtocolId::PumpFun,
        pool: snapshot.curve,
        request: *request,
        input_mint,
        output_mint,
        amount_in,
        amount_out,
        guard,
        fees: FeeBreakdown {
            mint: snapshot.quote_mint,
            lp: 0,
            protocol: fill.protocol_fee - fill.buyback_fee,
            creator: fill.creator_fee,
            other: fill.buyback_fee,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
        },
        pool_slot: snapshot.slot,
    })
}

impl ProtocolAdapter for PumpAdapter {
    fn id(&self) -> ProtocolId {
        ProtocolId::PumpFun
    }

    fn program_ids(&self) -> &'static [Pubkey] {
        &[keys::PUMP_PROGRAM]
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
            .any(|i| i.program_id == keys::PUMP_PROGRAM)
        {
            return Ok(Vec::new());
        }
        let events = cpi_events(tx, &keys::PUMP_PROGRAM)?;
        let recognised: Vec<usize> = invocations
            .iter()
            .enumerate()
            .filter(|(_, i)| {
                i.program_id == keys::PUMP_PROGRAM
                    && matches!(layout::decode_trade_instruction(i.data), Ok(Some(_)))
            })
            .map(|(index, _)| index)
            .collect();
        crate::claims::every_trade_event_claimed(
            &events,
            &[layout::event::TRADE],
            &recognised,
            "pump TradeEvent",
        )?;
        let mut out = Vec::new();
        for index in 0..invocations.len() {
            if let Some(trade) = decode_trade_at(tx, &events, &invocations, index)? {
                let (side, requested) = requested(&trade.instruction);
                let fees = trade.event.fee + trade.event.creator_fee;
                let trader_quote = match side {
                    Side::Buy => trade.event.quote_amount.checked_add(fees),
                    Side::Sell => trade.event.quote_amount.checked_sub(fees),
                }
                .ok_or_else(|| DecodeError::Inconsistent {
                    what: "pump trade",
                    detail: "fees do not fit the quote amount".to_owned(),
                })?;
                out.push(Observed::Swap(SwapObservation {
                    protocol: ProtocolId::PumpFun,
                    pool: trade.accounts.curve,
                    trader: trade.accounts.user,
                    base_mint: trade.accounts.mint,
                    quote_mint: trade.quote_mint(),
                    side,
                    base_amount: Amount::new(trade.event.token_amount, trade.base_decimals),
                    quote_amount: Amount::new(trader_quote, trade.quote_decimals),
                    position: trade.position,
                    requested,
                }));
            }
        }
        for event in &events {
            let position = invocations[event.emitter_index].position;
            if event.discriminator == layout::event::CREATE {
                let create = layout::decode_create_event(&event.body)?;
                out.push(Observed::PoolCreated {
                    protocol: ProtocolId::PumpFun,
                    pool: create.bonding_curve,
                    base_mint: create.mint,
                    quote_mint: if create.quote_mint == Pubkey::default() {
                        keys::WSOL_MINT
                    } else {
                        create.quote_mint
                    },
                    creator: Some(create.creator),
                    position,
                });
            } else if event.discriminator == layout::event::COMPLETE_PUMP_AMM_MIGRATION {
                let migration = layout::decode_migration_event(&event.body)?;
                out.push(Observed::Migration {
                    from: ProtocolId::PumpFun,
                    to: ProtocolId::PumpSwap,
                    base_mint: migration.mint,
                    pool: Some(migration.pool),
                    position,
                });
            }
        }
        out.sort_by_key(|o| match o {
            Observed::Swap(s) => s.position,
            Observed::PoolCreated { position, .. } | Observed::Migration { position, .. } => {
                *position
            }
        });
        Ok(out)
    }

    fn quote(&self, snapshot: &PoolSnapshot, request: &QuoteRequest) -> Result<Quote, QuoteError> {
        match snapshot {
            PoolSnapshot::PumpCurve(curve) => quote(curve, request),
            _ => Err(QuoteError::WrongProtocol),
        }
    }

    fn build_swap(
        &self,
        snapshot: &PoolSnapshot,
        quote: &Quote,
        ctx: &BuildContext,
    ) -> Result<SwapInstructions, BuildError> {
        match snapshot {
            PoolSnapshot::PumpCurve(curve) => build::build_swap(curve, quote, ctx),
            _ => Err(BuildError::WrongProtocol),
        }
    }

    fn classify_failure(&self, tx: &ChainTransaction) -> Option<ClassifiedFailure> {
        classify(tx)
    }
}
