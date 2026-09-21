//! Market state: executable pool snapshots resolved from cached accounts.
//!
//! The adapters quote and build from a [`PoolSnapshot`]; this crate is the
//! one place that assembles those snapshots from raw accounts — pool state,
//! global/fee configuration, vault balances and mints — so the engine, the
//! backtester and the conformance tests all resolve a pool the same way.
//!
//! Resolution is strict. A required account that is not cached is
//! [`ResolveError::Missing`], never a default: a pump curve without its fee
//! configuration would quote the wrong fee, and a quote that is wrong in a
//! plausible way is worse than none.
//!
//! [`facts`] derives the strategy-facing [`PoolFacts`]; unknowable values
//! stay `None`.

pub mod state;

use std::collections::BTreeMap;

use thiserror::Error;
use tool_adapters::pump::curve::CurveSnapshot;
use tool_adapters::pump::layout as pump_layout;
use tool_adapters::pumpswap::layout as swap_layout;
use tool_adapters::pumpswap::pool::PoolSnapshot as SwapSnapshot;
use tool_adapters::raydium_amm_v4::layout as amm_layout;
use tool_adapters::raydium_amm_v4::pool::PoolSnapshot as AmmSnapshot;
use tool_adapters::raydium_cpmm::layout as cpmm_layout;
use tool_adapters::raydium_cpmm::pool::PoolSnapshot as CpmmSnapshot;
use tool_adapters::token_safety::{self, MintInfo, SafetyVerdict};
use tool_adapters::{
    AccountView, DecodeError, PoolSnapshot, ProtocolAdapter, QuoteError, QuoteRequest, keys, pda,
};
use tool_types::{PoolFacts, ProtocolId, Pubkey, QuoteFacts, Side, Slot, SwapAmount, Tristate};

/// Slots per epoch on mainnet-beta and devnet (after warmup).
pub const SLOTS_PER_EPOCH: u64 = 432_000;

/// Anything that can hand out accounts by address.
pub trait AccountSource {
    /// The account, if held.
    fn account(&self, key: &Pubkey) -> Option<AccountView<'_>>;
}

impl AccountSource for tool_chain_state::Snapshot {
    fn account(&self, key: &Pubkey) -> Option<AccountView<'_>> {
        self.get(key).map(|r| AccountView {
            pubkey: r.pubkey,
            owner: r.owner,
            lamports: r.lamports,
            data: &r.data,
            slot: r.slot,
        })
    }
}

/// A plain map of accounts: fixtures, backtests, RPC fetches.
#[derive(Clone, Debug, Default)]
pub struct AccountMap {
    accounts: BTreeMap<Pubkey, (Pubkey, u64, Vec<u8>, Slot)>,
}

impl AccountMap {
    /// Insert or replace an account.
    pub fn insert(&mut self, key: Pubkey, owner: Pubkey, lamports: u64, data: Vec<u8>, slot: Slot) {
        self.accounts.insert(key, (owner, lamports, data, slot));
    }

    /// Addresses held.
    pub fn keys(&self) -> impl Iterator<Item = &Pubkey> {
        self.accounts.keys()
    }
}

impl AccountSource for AccountMap {
    fn account(&self, key: &Pubkey) -> Option<AccountView<'_>> {
        self.accounts
            .get(key)
            .map(|(owner, lamports, data, slot)| AccountView {
                pubkey: *key,
                owner: *owner,
                lamports: *lamports,
                data,
                slot: *slot,
            })
    }
}

/// Why a pool could not be resolved.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ResolveError {
    /// A required account is not held.
    #[error("{what} {key:?} is not in the account cache")]
    Missing {
        /// Which account.
        what: &'static str,
        /// Its address.
        key: Pubkey,
    },
    /// An account did not decode.
    #[error("{what}: {source}")]
    Decode {
        /// Which account.
        what: &'static str,
        /// Why.
        source: DecodeError,
    },
    /// A mint did not decode.
    #[error("mint {0:?} did not decode: {1}")]
    Mint(Pubkey, String),
    /// Fees could not be resolved from the configuration.
    #[error("fees: {0}")]
    Fees(QuoteError),
    /// An account is owned by an unexpected program.
    #[error("{what} {key:?} is owned by {owner:?}, expected {expected:?}")]
    WrongOwner {
        /// Which account.
        what: &'static str,
        /// Address.
        key: Pubkey,
        /// Actual owner.
        owner: Pubkey,
        /// Expected owner.
        expected: Pubkey,
    },
}

fn get<'a>(
    source: &'a dyn AccountSource,
    what: &'static str,
    key: &Pubkey,
) -> Result<AccountView<'a>, ResolveError> {
    source
        .account(key)
        .ok_or(ResolveError::Missing { what, key: *key })
}

fn owned<'a>(
    source: &'a dyn AccountSource,
    what: &'static str,
    key: &Pubkey,
    expected: &Pubkey,
) -> Result<AccountView<'a>, ResolveError> {
    let view = get(source, what, key)?;
    if view.owner != *expected {
        return Err(ResolveError::WrongOwner {
            what,
            key: *key,
            owner: view.owner,
            expected: *expected,
        });
    }
    Ok(view)
}

fn decode<T>(what: &'static str, r: Result<T, DecodeError>) -> Result<T, ResolveError> {
    r.map_err(|source| ResolveError::Decode { what, source })
}

fn mint(
    source: &dyn AccountSource,
    key: &Pubkey,
) -> Result<(MintInfo, Pubkey, Slot), ResolveError> {
    let view = get(source, "mint", key)?;
    let info = token_safety::decode_mint(&view.owner, view.data)
        .map_err(|e| ResolveError::Mint(*key, e.to_string()))?;
    Ok((info, view.owner, view.slot))
}

/// Base units held by an SPL / Token-2022 token account.
fn token_amount(
    source: &dyn AccountSource,
    what: &'static str,
    key: &Pubkey,
) -> Result<(u64, Slot), ResolveError> {
    let view = get(source, what, key)?;
    if view.owner != keys::TOKEN_PROGRAM && view.owner != keys::TOKEN_2022_PROGRAM {
        return Err(ResolveError::WrongOwner {
            what,
            key: *key,
            owner: view.owner,
            expected: keys::TOKEN_PROGRAM,
        });
    }
    let bytes = view.data.get(64..72).ok_or(ResolveError::Decode {
        what,
        source: DecodeError::Truncated {
            what,
            needed: 72,
            available: view.data.len(),
        },
    })?;
    let mut buf = [0u8; 8];
    buf.copy_from_slice(bytes);
    Ok((u64::from_le_bytes(buf), view.slot))
}

/// The pump global account.
#[must_use]
pub fn pump_global_address() -> Pubkey {
    pda::find_program_address(&[b"global"], &keys::PUMP_PROGRAM)
        .map(|(k, _)| k)
        .unwrap_or_default()
}

/// The fee configuration the pump fees program keeps for `program`.
#[must_use]
pub fn fee_config_address(program: &Pubkey) -> Pubkey {
    pda::find_program_address(
        &[b"fee_config", program.as_bytes()],
        &keys::PUMP_FEES_PROGRAM,
    )
    .map(|(k, _)| k)
    .unwrap_or_default()
}

/// The PumpSwap global configuration.
#[must_use]
pub fn pumpswap_global_config_address() -> Pubkey {
    pda::find_program_address(&[b"global_config"], &keys::PUMP_AMM_PROGRAM)
        .map(|(k, _)| k)
        .unwrap_or_default()
}

/// The bonding curve address for a mint.
#[must_use]
pub fn pump_curve_address(mint: &Pubkey) -> Pubkey {
    pda::find_program_address(&[b"bonding-curve", mint.as_bytes()], &keys::PUMP_PROGRAM)
        .map(|(k, _)| k)
        .unwrap_or_default()
}

/// Resolve the pump.fun bonding curve of `base_mint`. A curve account does
/// not store its mint (the mint is its PDA seed), so pump curves are
/// addressed by mint.
///
/// # Errors
/// [`ResolveError`].
pub fn pump_curve(
    source: &dyn AccountSource,
    base_mint: &Pubkey,
) -> Result<CurveSnapshot, ResolveError> {
    let curve = pump_curve_address(base_mint);
    let view = owned(source, "bonding curve", &curve, &keys::PUMP_PROGRAM)?;
    let state = decode(
        "bonding curve",
        pump_layout::decode_bonding_curve(view.data),
    )?;
    let global_view = owned(
        source,
        "pump global",
        &pump_global_address(),
        &keys::PUMP_PROGRAM,
    )?;
    let global = decode("pump global", pump_layout::decode_global(global_view.data))?;
    let fee_view = owned(
        source,
        "pump fee config",
        &fee_config_address(&keys::PUMP_PROGRAM),
        &keys::PUMP_FEES_PROGRAM,
    )?;
    let fee_config = decode(
        "pump fee config",
        pump_layout::decode_fee_config(fee_view.data),
    )?;
    let (base_info, base_program, base_slot) = mint(source, base_mint)?;
    let quote_mint = if state.quote_mint == Pubkey::default() {
        keys::WSOL_MINT
    } else {
        state.quote_mint
    };
    let (quote_info, quote_program, quote_slot) = mint(source, &quote_mint)?;
    let slot = [
        view.slot,
        global_view.slot,
        fee_view.slot,
        base_slot,
        quote_slot,
    ]
    .into_iter()
    .max()
    .unwrap_or_default();
    let fees = tool_adapters::pump::curve::resolve_fees(
        &global,
        Some(&fee_config),
        &state,
        base_info.supply,
    )
    .map_err(ResolveError::Fees)?;
    Ok(CurveSnapshot {
        curve,
        base_mint: *base_mint,
        quote_mint,
        base_decimals: base_info.decimals,
        quote_decimals: quote_info.decimals,
        fee_recipients: if state.is_mayhem_mode {
            global.reserved_fee_recipients.clone()
        } else {
            global.fee_recipients.clone()
        },
        buyback_fee_recipients: global.buyback_fee_recipients.clone(),
        state,
        fees,
        base_safety: token_safety::assess(&base_info),
        base_token_program: base_program,
        quote_token_program: quote_program,
        slot,
    })
}

/// Resolve a PumpSwap pool.
///
/// # Errors
/// [`ResolveError`].
pub fn pumpswap_pool(
    source: &dyn AccountSource,
    pool: &Pubkey,
) -> Result<SwapSnapshot, ResolveError> {
    let view = owned(source, "pumpswap pool", pool, &keys::PUMP_AMM_PROGRAM)?;
    let state = decode("pumpswap pool", swap_layout::decode_pool(view.data))?;
    let global_view = owned(
        source,
        "pumpswap global config",
        &pumpswap_global_config_address(),
        &keys::PUMP_AMM_PROGRAM,
    )?;
    let global = decode(
        "pumpswap global config",
        swap_layout::decode_global_config(global_view.data),
    )?;
    let fee_view = owned(
        source,
        "pumpswap fee config",
        &fee_config_address(&keys::PUMP_AMM_PROGRAM),
        &keys::PUMP_FEES_PROGRAM,
    )?;
    let fee_config = decode(
        "pumpswap fee config",
        pump_layout::decode_fee_config(fee_view.data),
    )?;
    let (base_reserve, base_slot) = token_amount(source, "base vault", &state.base_token_account)?;
    let (quote_reserve, quote_slot) =
        token_amount(source, "quote vault", &state.quote_token_account)?;
    let (base_info, base_program, base_mint_slot) = mint(source, &state.base_mint)?;
    let (quote_info, quote_program, quote_mint_slot) = mint(source, &state.quote_mint)?;
    let is_pump_pool = pda::find_program_address(
        &[b"pool-authority", state.base_mint.as_bytes()],
        &keys::PUMP_PROGRAM,
    )
    .is_some_and(|(authority, _)| authority == state.creator);
    let fees = tool_adapters::pumpswap::pool::resolve_fees(
        &global,
        Some(&fee_config),
        &state,
        base_reserve,
        quote_reserve,
        base_info.supply,
        is_pump_pool,
    )
    .map_err(ResolveError::Fees)?;
    let slot = [
        view.slot,
        global_view.slot,
        fee_view.slot,
        base_slot,
        quote_slot,
        base_mint_slot,
        quote_mint_slot,
    ]
    .into_iter()
    .max()
    .unwrap_or_default();
    Ok(SwapSnapshot {
        pool: *pool,
        state,
        base_reserve,
        quote_reserve,
        base_decimals: base_info.decimals,
        quote_decimals: quote_info.decimals,
        fees,
        base_safety: token_safety::assess(&base_info),
        buys_disabled: global.buys_disabled(),
        sells_disabled: global.sells_disabled(),
        slot,
        protocol_fee_recipients: global.protocol_fee_recipients.clone(),
        buyback_fee_recipients: global.buyback_fee_recipients.clone(),
        base_token_program: base_program,
        quote_token_program: quote_program,
    })
}

/// Resolve a Raydium CPMM pool.
///
/// # Errors
/// [`ResolveError`].
pub fn raydium_cpmm(
    source: &dyn AccountSource,
    pool: &Pubkey,
) -> Result<CpmmSnapshot, ResolveError> {
    let view = owned(source, "cpmm pool", pool, &keys::RAYDIUM_CPMM_PROGRAM)?;
    let state = decode("cpmm pool", cpmm_layout::decode_pool_state(view.data))?;
    let config_view = owned(
        source,
        "cpmm amm config",
        &state.amm_config,
        &keys::RAYDIUM_CPMM_PROGRAM,
    )?;
    let config = decode(
        "cpmm amm config",
        cpmm_layout::decode_amm_config(config_view.data),
    )?;
    let (vault_0, s0) = token_amount(source, "token 0 vault", &state.token_0_vault)?;
    let (vault_1, s1) = token_amount(source, "token 1 vault", &state.token_1_vault)?;
    let (mint_0, _, m0) = mint(source, &state.token_0_mint)?;
    let (mint_1, _, m1) = mint(source, &state.token_1_mint)?;
    let slot = [view.slot, config_view.slot, s0, s1, m0, m1]
        .into_iter()
        .max()
        .unwrap_or_default();
    Ok(CpmmSnapshot {
        pool: *pool,
        safety_0: token_safety::assess(&mint_0),
        safety_1: token_safety::assess(&mint_1),
        state,
        config,
        vault_0,
        vault_1,
        mint_0,
        mint_1,
        epoch: slot.0 / SLOTS_PER_EPOCH,
        slot,
    })
}

/// Resolve a Raydium AMM v4 pool.
///
/// # Errors
/// [`ResolveError`].
pub fn raydium_amm_v4(
    source: &dyn AccountSource,
    amm: &Pubkey,
) -> Result<AmmSnapshot, ResolveError> {
    let view = owned(source, "amm v4 pool", amm, &keys::RAYDIUM_AMM_V4_PROGRAM)?;
    let state = decode("amm v4 pool", amm_layout::decode_amm_info(view.data))?;
    let (coin_vault_amount, s0) = token_amount(source, "coin vault", &state.coin_vault)?;
    let (pc_vault_amount, s1) = token_amount(source, "pc vault", &state.pc_vault)?;
    let (coin, _, m0) = mint(source, &state.coin_mint)?;
    let (pc, _, m1) = mint(source, &state.pc_mint)?;
    let slot = [view.slot, s0, s1, m0, m1]
        .into_iter()
        .max()
        .unwrap_or_default();
    Ok(AmmSnapshot {
        amm: *amm,
        state,
        coin_vault_amount,
        pc_vault_amount,
        coin_safety: token_safety::assess(&coin),
        pc_safety: token_safety::assess(&pc),
        slot,
    })
}

/// Resolve any supported pool. Pump curves need their mint (the curve
/// account does not store it): pass it as `pump_mint`.
///
/// # Errors
/// [`ResolveError`].
pub fn resolve(
    source: &dyn AccountSource,
    protocol: ProtocolId,
    pool: &Pubkey,
    pump_mint: Option<&Pubkey>,
) -> Result<PoolSnapshot, ResolveError> {
    Ok(match protocol {
        ProtocolId::PumpFun => {
            let mint = pump_mint.ok_or(ResolveError::Missing {
                what: "mint for bonding curve",
                key: *pool,
            })?;
            let snapshot = pump_curve(source, mint)?;
            if snapshot.curve != *pool {
                return Err(ResolveError::Missing {
                    what: "bonding curve for the given mint",
                    key: *pool,
                });
            }
            PoolSnapshot::PumpCurve(snapshot)
        }
        ProtocolId::PumpSwap => PoolSnapshot::PumpSwap(pumpswap_pool(source, pool)?),
        ProtocolId::RaydiumCpmm => PoolSnapshot::RaydiumCpmm(Box::new(raydium_cpmm(source, pool)?)),
        ProtocolId::RaydiumAmmV4 => PoolSnapshot::RaydiumAmmV4(raydium_amm_v4(source, pool)?),
        _ => {
            return Err(ResolveError::Missing {
                what: "adapter for protocol",
                key: *pool,
            });
        }
    })
}

/// Accounts a pool's resolution reads besides the pool itself, once the pool
/// account is known: what the engine must subscribe to.
///
/// # Errors
/// [`ResolveError`] if the pool account is missing or does not decode.
pub fn dependencies(
    source: &dyn AccountSource,
    protocol: ProtocolId,
    pool: &Pubkey,
    pump_mint: Option<&Pubkey>,
) -> Result<Vec<Pubkey>, ResolveError> {
    let view = get(source, "pool", pool)?;
    Ok(match protocol {
        ProtocolId::PumpFun => {
            let state = decode(
                "bonding curve",
                pump_layout::decode_bonding_curve(view.data),
            )?;
            let quote = if state.quote_mint == Pubkey::default() {
                keys::WSOL_MINT
            } else {
                state.quote_mint
            };
            let mut out = vec![
                pump_global_address(),
                fee_config_address(&keys::PUMP_PROGRAM),
                quote,
            ];
            out.extend(pump_mint.copied());
            out
        }
        ProtocolId::PumpSwap => {
            let s = decode("pumpswap pool", swap_layout::decode_pool(view.data))?;
            vec![
                pumpswap_global_config_address(),
                fee_config_address(&keys::PUMP_AMM_PROGRAM),
                s.base_token_account,
                s.quote_token_account,
                s.base_mint,
                s.quote_mint,
            ]
        }
        ProtocolId::RaydiumCpmm => {
            let s = decode("cpmm pool", cpmm_layout::decode_pool_state(view.data))?;
            vec![
                s.amm_config,
                s.token_0_vault,
                s.token_1_vault,
                s.token_0_mint,
                s.token_1_mint,
            ]
        }
        ProtocolId::RaydiumAmmV4 => {
            let s = decode("amm v4 pool", amm_layout::decode_amm_info(view.data))?;
            vec![s.coin_vault, s.pc_vault, s.coin_mint, s.pc_mint]
        }
        _ => Vec::new(),
    })
}

/// The adapter for a protocol.
#[must_use]
pub fn adapter(protocol: ProtocolId) -> Option<&'static dyn ProtocolAdapter> {
    match protocol {
        ProtocolId::PumpFun => Some(&tool_adapters::pump::PumpAdapter),
        ProtocolId::PumpSwap => Some(&tool_adapters::pumpswap::PumpSwapAdapter),
        ProtocolId::RaydiumCpmm => Some(&tool_adapters::raydium_cpmm::RaydiumCpmmAdapter),
        ProtocolId::RaydiumAmmV4 => Some(&tool_adapters::raydium_amm_v4::RaydiumAmmV4Adapter),
        _ => None,
    }
}

/// Every adapter, for decoding.
#[must_use]
pub fn adapters() -> [&'static dyn ProtocolAdapter; 4] {
    [
        &tool_adapters::pump::PumpAdapter,
        &tool_adapters::pumpswap::PumpSwapAdapter,
        &tool_adapters::raydium_cpmm::RaydiumCpmmAdapter,
        &tool_adapters::raydium_amm_v4::RaydiumAmmV4Adapter,
    ]
}

fn sellable(verdict: &SafetyVerdict) -> Tristate {
    verdict.sellable
}

fn market_cap(quote_reserve: u128, supply: u64, base_reserve: u128) -> Option<u128> {
    if base_reserve == 0 {
        return None;
    }
    quote_reserve
        .checked_mul(u128::from(supply))
        .map(|n| n / base_reserve)
}

fn fee_bps(info: &MintInfo, epoch: u64) -> Option<u16> {
    Some(
        info.transfer_fee
            .map_or(0, |c| c.at_epoch(epoch).basis_points),
    )
}

/// Strategy-facing facts for a resolved pool. `base` is the decoded base
/// mint (for supply, authorities and transfer fees).
#[must_use]
pub fn facts(snapshot: &PoolSnapshot, base: &MintInfo) -> PoolFacts {
    let authorities = (
        base.mint_authority.is_some(),
        base.freeze_authority.is_some(),
    );
    let t22 = base.program == token_safety::TokenProgramKind::Token2022;
    match snapshot {
        PoolSnapshot::PumpCurve(c) => PoolFacts {
            protocol: ProtocolId::PumpFun,
            pool: c.curve,
            base_mint: c.base_mint,
            quote_mint: c.quote_mint,
            base_reserve: c.state.real_token_reserves,
            quote_reserve: c.state.real_quote_reserves,
            base_decimals: c.base_decimals,
            quote_decimals: c.quote_decimals,
            base_supply: base.supply,
            market_cap_quote: market_cap(
                u128::from(c.state.virtual_quote_reserves),
                base.supply,
                u128::from(c.state.virtual_token_reserves),
            ),
            tradable: !c.state.complete,
            sellable: sellable(&c.base_safety),
            mint_authority: authorities.0,
            freeze_authority: authorities.1,
            transfer_fee_bps: fee_bps(base, c.slot.0 / SLOTS_PER_EPOCH),
            base_token_2022: t22,
            slot: c.slot,
        },
        PoolSnapshot::PumpSwap(p) => PoolFacts {
            protocol: ProtocolId::PumpSwap,
            pool: p.pool,
            base_mint: p.state.base_mint,
            quote_mint: p.state.quote_mint,
            base_reserve: p.base_reserve,
            quote_reserve: p.quote_reserve,
            base_decimals: p.base_decimals,
            quote_decimals: p.quote_decimals,
            base_supply: base.supply,
            market_cap_quote: p
                .effective_quote_reserve()
                .ok()
                .and_then(|q| market_cap(q, base.supply, u128::from(p.base_reserve))),
            tradable: !p.buys_disabled && !p.sells_disabled,
            sellable: sellable(&p.base_safety),
            mint_authority: authorities.0,
            freeze_authority: authorities.1,
            transfer_fee_bps: fee_bps(base, p.slot.0 / SLOTS_PER_EPOCH),
            base_token_2022: t22,
            slot: p.slot,
        },
        PoolSnapshot::RaydiumCpmm(p) => {
            let (base_mint, quote_mint, _) =
                tool_adapters::orient(p.state.token_0_mint, p.state.token_1_mint);
            let base_is_0 = base_mint == p.state.token_0_mint;
            let (r0, r1) = p
                .state
                .reserves_without_fees(p.vault_0, p.vault_1)
                .unwrap_or((0, 0));
            let (base_reserve, quote_reserve) = if base_is_0 { (r0, r1) } else { (r1, r0) };
            let (bd, qd) = if base_is_0 {
                (p.state.mint_0_decimals, p.state.mint_1_decimals)
            } else {
                (p.state.mint_1_decimals, p.state.mint_0_decimals)
            };
            let safety = if base_is_0 { &p.safety_0 } else { &p.safety_1 };
            PoolFacts {
                protocol: ProtocolId::RaydiumCpmm,
                pool: p.pool,
                base_mint,
                quote_mint,
                base_reserve,
                quote_reserve,
                base_decimals: bd,
                quote_decimals: qd,
                base_supply: base.supply,
                market_cap_quote: market_cap(
                    u128::from(quote_reserve),
                    base.supply,
                    u128::from(base_reserve),
                ),
                tradable: p.state.swap_enabled(),
                sellable: sellable(safety),
                mint_authority: authorities.0,
                freeze_authority: authorities.1,
                transfer_fee_bps: fee_bps(base, p.epoch),
                base_token_2022: t22,
                slot: p.slot,
            }
        }
        PoolSnapshot::RaydiumAmmV4(p) => {
            let (base_mint, quote_mint, _) =
                tool_adapters::orient(p.state.coin_mint, p.state.pc_mint);
            let base_is_coin = base_mint == p.state.coin_mint;
            let (coin, pc) = p
                .state
                .reserves(p.coin_vault_amount, p.pc_vault_amount)
                .unwrap_or((0, 0));
            let (base_reserve, quote_reserve) = if base_is_coin { (coin, pc) } else { (pc, coin) };
            let (bd, qd) = if base_is_coin {
                (p.state.coin_decimals, p.state.pc_decimals)
            } else {
                (p.state.pc_decimals, p.state.coin_decimals)
            };
            let safety = if base_is_coin {
                &p.coin_safety
            } else {
                &p.pc_safety
            };
            PoolFacts {
                protocol: ProtocolId::RaydiumAmmV4,
                pool: p.amm,
                base_mint,
                quote_mint,
                base_reserve,
                quote_reserve,
                base_decimals: bd,
                quote_decimals: qd,
                base_supply: base.supply,
                market_cap_quote: market_cap(
                    u128::from(quote_reserve),
                    base.supply,
                    u128::from(base_reserve),
                ),
                tradable: p.state.swap_permitted(),
                sellable: sellable(safety),
                mint_authority: authorities.0,
                freeze_authority: authorities.1,
                transfer_fee_bps: fee_bps(base, p.slot.0 / SLOTS_PER_EPOCH),
                base_token_2022: t22,
                slot: p.slot,
            }
        }
        _ => PoolFacts {
            protocol: ProtocolId::PumpFun,
            pool: Pubkey::default(),
            base_mint: Pubkey::default(),
            quote_mint: Pubkey::default(),
            base_reserve: 0,
            quote_reserve: 0,
            base_decimals: 0,
            quote_decimals: 0,
            base_supply: 0,
            market_cap_quote: None,
            tradable: false,
            sellable: Tristate::Unknown,
            mint_authority: true,
            freeze_authority: true,
            transfer_fee_bps: None,
            base_token_2022: t22,
            slot: Slot(0),
        },
    }
}

/// The base mint address of a snapshot.
#[must_use]
pub fn base_mint(snapshot: &PoolSnapshot) -> Option<Pubkey> {
    match snapshot {
        PoolSnapshot::PumpCurve(c) => Some(c.base_mint),
        PoolSnapshot::PumpSwap(p) => Some(p.state.base_mint),
        PoolSnapshot::RaydiumCpmm(p) => {
            Some(tool_adapters::orient(p.state.token_0_mint, p.state.token_1_mint).0)
        }
        PoolSnapshot::RaydiumAmmV4(p) => {
            Some(tool_adapters::orient(p.state.coin_mint, p.state.pc_mint).0)
        }
        _ => None,
    }
}

/// Protocol of a snapshot.
#[must_use]
pub const fn protocol(snapshot: &PoolSnapshot) -> Option<ProtocolId> {
    match snapshot {
        PoolSnapshot::PumpCurve(_) => Some(ProtocolId::PumpFun),
        PoolSnapshot::PumpSwap(_) => Some(ProtocolId::PumpSwap),
        PoolSnapshot::RaydiumCpmm(_) => Some(ProtocolId::RaydiumCpmm),
        PoolSnapshot::RaydiumAmmV4(_) => Some(ProtocolId::RaydiumAmmV4),
        _ => None,
    }
}

/// Quote exact-in with the protocol's adapter and express it as facts.
///
/// # Errors
/// [`QuoteError`].
pub fn quote_facts(
    snapshot: &PoolSnapshot,
    side: Side,
    amount_in: u64,
    slippage_bps: u16,
) -> Result<(tool_adapters::Quote, QuoteFacts), QuoteError> {
    let adapter = protocol(snapshot)
        .and_then(adapter)
        .ok_or(QuoteError::WrongProtocol)?;
    let quote = adapter.quote(
        snapshot,
        &QuoteRequest {
            side,
            amount: SwapAmount::ExactIn(amount_in),
            slippage_bps,
        },
    )?;
    let guard_limit = match quote.guard {
        tool_types::Guard::MinOut(a) | tool_types::Guard::MaxIn(a) => a.raw(),
    };
    let facts = QuoteFacts {
        pool: quote.pool,
        side,
        amount_in: quote.amount_in.raw(),
        amount_out: quote.amount_out.raw(),
        guard_limit,
        protocol_fees: quote.fees.lp + quote.fees.protocol + quote.fees.creator + quote.fees.other,
        fee_mint: quote.fees.mint,
        input_transfer_fee: quote.fees.input_transfer_fee,
        output_transfer_fee: quote.fees.output_transfer_fee,
        pool_slot: quote.pool_slot,
    };
    Ok((quote, facts))
}
