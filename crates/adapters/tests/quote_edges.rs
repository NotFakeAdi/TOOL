//! Quoting edge cases, the same for every adapter.
//!
//! The corpus tests prove the arithmetic on real trades; these prove what
//! happens off the well-trodden path: zero and maximal amounts, outputs the
//! pool cannot supply, out-of-range slippage, guard rounding, decimals,
//! blocked tokens, pools that are not tradable, another protocol's snapshot,
//! and — by property test — no panics and no output that shrinks as the
//! input grows.
//!
//! Pump and PumpSwap snapshots are synthetic (their state is a handful of
//! integers). CPMM and AMM v4 use a recorded mainnet pool account with its
//! vault balances set, so the fee configuration and mints are real.

mod support;

use proptest::prelude::*;
use tool_adapters::pump::curve::{CurveFees, CurveSnapshot};
use tool_adapters::pump::layout::BondingCurve;
use tool_adapters::pumpswap::layout::Pool;
use tool_adapters::pumpswap::pool::{PoolFees, PoolSnapshot as SwapPool};
use tool_adapters::token_safety::{self, SafetyVerdict, Tristate};
use tool_adapters::{
    PoolSnapshot as AnySnapshot, ProtocolAdapter, Quote, QuoteError, QuoteRequest, SwapAmount, keys,
};
use tool_types::{Guard, Pubkey, Side, Slot};

use support::load_accounts;

fn allow() -> SafetyVerdict {
    SafetyVerdict {
        sellable: Tristate::Yes,
        blocks: Vec::new(),
        unknown: Vec::new(),
        risks: Vec::new(),
    }
}

fn blocked() -> SafetyVerdict {
    SafetyVerdict {
        sellable: Tristate::No,
        blocks: Vec::new(),
        unknown: Vec::new(),
        risks: Vec::new(),
    }
}

/// One adapter with a tradable snapshot and what the tests need to know
/// about it.
struct Subject {
    name: &'static str,
    adapter: &'static dyn ProtocolAdapter,
    snapshot: AnySnapshot,
    base_decimals: u8,
    quote_decimals: u8,
    /// Whether an exact-output buy is a supported request.
    exact_out_buy: bool,
    /// A copy whose tokens the safety policy blocks.
    blocked: AnySnapshot,
    /// A copy the protocol says is not tradable.
    not_tradable: AnySnapshot,
}

fn pump() -> Subject {
    let state = BondingCurve {
        virtual_token_reserves: 1_000_000_000_000_000,
        virtual_quote_reserves: 40_000_000_000,
        real_token_reserves: 720_000_000_000_000,
        real_quote_reserves: 10_000_000_000,
        token_total_supply: 1_000_000_000_000_000,
        complete: false,
        creator: Pubkey::new([3; 32]),
        is_mayhem_mode: false,
        is_cashback_coin: false,
        quote_mint: Pubkey::default(),
        creator_fee_bps: 0,
        can_edit_creator_fee: false,
        is_holder_reward: false,
    };
    let snapshot = CurveSnapshot {
        curve: Pubkey::new([1; 32]),
        base_mint: Pubkey::new([2; 32]),
        quote_mint: keys::WSOL_MINT,
        base_decimals: 6,
        quote_decimals: 9,
        state,
        fees: CurveFees {
            protocol_bps: 95,
            creator_bps: 30,
            buyback_share_bps: 5_000,
        },
        base_safety: allow(),
        base_token_program: keys::TOKEN_2022_PROGRAM,
        quote_token_program: keys::TOKEN_PROGRAM,
        slot: Slot(1),
        fee_recipients: Vec::new(),
        buyback_fee_recipients: Vec::new(),
    };
    let mut blocked_copy = snapshot.clone();
    blocked_copy.base_safety = blocked();
    let mut complete = snapshot.clone();
    complete.state.complete = true;
    Subject {
        name: "pump",
        adapter: &tool_adapters::pump::PumpAdapter,
        snapshot: AnySnapshot::PumpCurve(snapshot),
        base_decimals: 6,
        quote_decimals: 9,
        exact_out_buy: true,
        blocked: AnySnapshot::PumpCurve(blocked_copy),
        not_tradable: AnySnapshot::PumpCurve(complete),
    }
}

fn pumpswap() -> Subject {
    let snapshot = SwapPool {
        pool: Pubkey::new([4; 32]),
        state: Pool {
            index: 0,
            creator: Pubkey::new([5; 32]),
            base_mint: Pubkey::new([6; 32]),
            quote_mint: keys::WSOL_MINT,
            base_token_account: Pubkey::new([7; 32]),
            quote_token_account: Pubkey::new([8; 32]),
            lp_supply: 1,
            coin_creator: Pubkey::new([9; 32]),
            is_mayhem_mode: false,
            is_cashback_coin: false,
            virtual_quote_reserves: 0,
            creator_fee_bps: 0,
            can_edit_creator_fee: false,
            is_holder_reward: false,
        },
        base_reserve: 200_000_000_000_000,
        quote_reserve: 90_000_000_000,
        base_decimals: 6,
        quote_decimals: 9,
        fees: PoolFees {
            lp_bps: 20,
            protocol_bps: 5,
            creator_bps: 5,
            buyback_share_bps: 5_000,
        },
        base_safety: allow(),
        buys_disabled: false,
        sells_disabled: false,
        slot: Slot(1),
        protocol_fee_recipients: Vec::new(),
        buyback_fee_recipients: Vec::new(),
        base_token_program: keys::TOKEN_PROGRAM,
        quote_token_program: keys::TOKEN_PROGRAM,
    };
    let mut blocked_copy = snapshot.clone();
    blocked_copy.base_safety = blocked();
    let mut disabled = snapshot.clone();
    disabled.buys_disabled = true;
    disabled.sells_disabled = true;
    Subject {
        name: "pumpswap",
        adapter: &tool_adapters::pumpswap::PumpSwapAdapter,
        snapshot: AnySnapshot::PumpSwap(snapshot),
        base_decimals: 6,
        quote_decimals: 9,
        exact_out_buy: true,
        blocked: AnySnapshot::PumpSwap(blocked_copy),
        not_tradable: AnySnapshot::PumpSwap(disabled),
    }
}

fn raydium_cpmm() -> Subject {
    use tool_adapters::raydium_cpmm::layout::{decode_amm_config, decode_pool_state};
    use tool_adapters::raydium_cpmm::pool::PoolSnapshot;
    let accounts = load_accounts("raydium-cpmm");
    let (pool, state, config, mint_0, mint_1) = accounts
        .values()
        .filter_map(|a| decode_pool_state(&a.data).ok().map(|s| (a.pubkey, s)))
        .filter(|(_, s)| s.swap_enabled())
        .find_map(|(pool, state)| {
            let config = decode_amm_config(&accounts.get(&state.amm_config)?.data).ok()?;
            let m0 = accounts.get(&state.token_0_mint)?;
            let m1 = accounts.get(&state.token_1_mint)?;
            let mint_0 = token_safety::decode_mint(&m0.owner, &m0.data).ok()?;
            let mint_1 = token_safety::decode_mint(&m1.owner, &m1.data).ok()?;
            // Plain mints keep the arithmetic here about the pool; transfer
            // fees are covered by the corpus.
            (mint_0.extensions.is_empty() && mint_1.extensions.is_empty())
                .then_some((pool, state, config, mint_0, mint_1))
        })
        .expect("a recorded CPMM pool with plain mints and its config");
    let (base, _, _) = tool_adapters::orient(state.token_0_mint, state.token_1_mint);
    let (base_decimals, quote_decimals) = if base == state.token_0_mint {
        (mint_0.decimals, mint_1.decimals)
    } else {
        (mint_1.decimals, mint_0.decimals)
    };
    let accrued_0 =
        state.protocol_fees_token_0 + state.fund_fees_token_0 + state.creator_fees_token_0;
    let accrued_1 =
        state.protocol_fees_token_1 + state.fund_fees_token_1 + state.creator_fees_token_1;
    let snapshot = PoolSnapshot {
        pool,
        vault_0: accrued_0 + 800_000_000_000,
        vault_1: accrued_1 + 300_000_000_000,
        state,
        config,
        mint_0,
        mint_1,
        safety_0: allow(),
        safety_1: allow(),
        epoch: 0,
        slot: Slot(1),
    };
    let mut blocked_copy = snapshot.clone();
    blocked_copy.safety_0 = blocked();
    blocked_copy.safety_1 = blocked();
    let mut disabled = snapshot.clone();
    disabled.state.status = 0b111;
    assert!(
        !disabled.state.swap_enabled(),
        "status bits must disable swaps"
    );
    Subject {
        name: "raydium-cpmm",
        adapter: &tool_adapters::raydium_cpmm::RaydiumCpmmAdapter,
        snapshot: AnySnapshot::RaydiumCpmm(Box::new(snapshot)),
        base_decimals,
        quote_decimals,
        exact_out_buy: true,
        blocked: AnySnapshot::RaydiumCpmm(Box::new(blocked_copy)),
        not_tradable: AnySnapshot::RaydiumCpmm(Box::new(disabled)),
    }
}

fn raydium_amm_v4() -> Subject {
    use tool_adapters::raydium_amm_v4::layout::decode_amm_info;
    use tool_adapters::raydium_amm_v4::pool::PoolSnapshot;
    let accounts = load_accounts("raydium-amm-v4");
    let (amm, state) = accounts
        .values()
        .filter_map(|a| decode_amm_info(&a.data).ok().map(|s| (a.pubkey, s)))
        .find(|(_, s)| s.swap_permitted())
        .expect("a recorded AMM v4 pool that permits swaps");
    let (base, _, _) = tool_adapters::orient(state.coin_mint, state.pc_mint);
    let (base_decimals, quote_decimals) = if base == state.coin_mint {
        (state.coin_decimals, state.pc_decimals)
    } else {
        (state.pc_decimals, state.coin_decimals)
    };
    let snapshot = PoolSnapshot {
        amm,
        coin_vault_amount: state.need_take_pnl_coin + 700_000_000_000,
        pc_vault_amount: state.need_take_pnl_pc + 400_000_000_000,
        state,
        coin_safety: allow(),
        pc_safety: allow(),
        slot: Slot(1),
    };
    let mut blocked_copy = snapshot.clone();
    blocked_copy.coin_safety = blocked();
    blocked_copy.pc_safety = blocked();
    let mut disabled = snapshot.clone();
    disabled.state.status = 0;
    assert!(
        !disabled.state.swap_permitted(),
        "status 0 must not permit swaps"
    );
    Subject {
        name: "raydium-amm-v4",
        adapter: &tool_adapters::raydium_amm_v4::RaydiumAmmV4Adapter,
        snapshot: AnySnapshot::RaydiumAmmV4(snapshot),
        base_decimals,
        quote_decimals,
        exact_out_buy: true,
        blocked: AnySnapshot::RaydiumAmmV4(blocked_copy),
        not_tradable: AnySnapshot::RaydiumAmmV4(disabled),
    }
}

fn subjects() -> Vec<Subject> {
    vec![pump(), pumpswap(), raydium_cpmm(), raydium_amm_v4()]
}

fn quote(
    s: &Subject,
    snapshot: &AnySnapshot,
    side: Side,
    amount: SwapAmount,
    slippage_bps: u16,
) -> Result<Quote, QuoteError> {
    s.adapter.quote(
        snapshot,
        &QuoteRequest {
            side,
            amount,
            slippage_bps,
        },
    )
}

#[test]
fn zero_amounts_are_refused() {
    for s in subjects() {
        for (side, amount) in [
            (Side::Sell, SwapAmount::ExactIn(0)),
            (Side::Buy, SwapAmount::ExactIn(0)),
            (Side::Buy, SwapAmount::ExactOut(0)),
        ] {
            let result = quote(&s, &s.snapshot, side, amount, 50);
            assert!(
                matches!(result, Err(QuoteError::ZeroAmount)),
                "{}: {side:?} {amount:?} gave {result:?}",
                s.name
            );
        }
    }
}

#[test]
fn slippage_beyond_one_hundred_percent_is_refused() {
    for s in subjects() {
        let result = quote(
            &s,
            &s.snapshot,
            Side::Sell,
            SwapAmount::ExactIn(1_000_000),
            10_001,
        );
        assert!(
            matches!(result, Err(QuoteError::SlippageOutOfRange(10_001))),
            "{}: {result:?}",
            s.name
        );
    }
}

#[test]
fn guards_round_towards_the_quote_and_carry_decimals() {
    const BPS: u128 = 137;
    for s in subjects() {
        let sell = quote(
            &s,
            &s.snapshot,
            Side::Sell,
            SwapAmount::ExactIn(1_000_000),
            137,
        )
        .expect("sell quote");
        assert_eq!(
            sell.amount_in.decimals(),
            s.base_decimals,
            "{}: sell input decimals",
            s.name
        );
        assert_eq!(
            sell.amount_out.decimals(),
            s.quote_decimals,
            "{}: sell output decimals",
            s.name
        );
        assert_eq!(
            sell.amount_in.raw(),
            1_000_000,
            "{}: exact input is kept",
            s.name
        );
        let out = u128::from(sell.amount_out.raw());
        let min = u64::try_from(out * (10_000 - BPS) / 10_000).unwrap();
        assert_eq!(
            sell.guard,
            Guard::MinOut(tool_types::Amount::new(min, s.quote_decimals)),
            "{}: min out floors",
            s.name
        );

        if s.exact_out_buy {
            let buy = quote(
                &s,
                &s.snapshot,
                Side::Buy,
                SwapAmount::ExactOut(1_000_000),
                137,
            )
            .expect("buy quote");
            assert_eq!(
                buy.amount_out.raw(),
                1_000_000,
                "{}: exact output is kept",
                s.name
            );
            assert_eq!(
                buy.amount_in.decimals(),
                s.quote_decimals,
                "{}: buy input decimals",
                s.name
            );
            let paid = u128::from(buy.amount_in.raw());
            let max = u64::try_from((paid * (10_000 + BPS)).div_ceil(10_000)).unwrap();
            assert_eq!(
                buy.guard,
                Guard::MaxIn(tool_types::Amount::new(max, s.quote_decimals)),
                "{}: max in ceils",
                s.name
            );
        }
    }
}

#[test]
fn outputs_the_pool_cannot_supply_are_refused() {
    for s in subjects() {
        let result = quote(
            &s,
            &s.snapshot,
            Side::Buy,
            SwapAmount::ExactOut(u64::MAX),
            50,
        );
        assert!(
            matches!(
                result,
                Err(QuoteError::InsufficientLiquidity(_) | QuoteError::Overflow(_))
            ),
            "{}: buying u64::MAX base gave {result:?}",
            s.name
        );
    }
}

#[test]
fn maximal_inputs_do_not_panic() {
    for s in subjects() {
        for (side, amount) in [
            (Side::Sell, SwapAmount::ExactIn(u64::MAX)),
            (Side::Buy, SwapAmount::ExactIn(u64::MAX)),
        ] {
            // Either a quote or a typed refusal; a panic fails the test.
            if let Ok(q) = quote(&s, &s.snapshot, side, amount, 10_000) {
                assert!(
                    q.amount_out.raw() > 0,
                    "{}: a successful quote moves something",
                    s.name
                );
            }
        }
    }
}

#[test]
fn blocked_tokens_and_untradable_pools_are_refused() {
    for s in subjects() {
        let result = quote(
            &s,
            &s.blocked,
            Side::Sell,
            SwapAmount::ExactIn(1_000_000),
            50,
        );
        assert!(
            matches!(result, Err(QuoteError::TokenBlocked(_))),
            "{}: blocked token gave {result:?}",
            s.name
        );
        let result = quote(
            &s,
            &s.not_tradable,
            Side::Sell,
            SwapAmount::ExactIn(1_000_000),
            50,
        );
        assert!(
            matches!(result, Err(QuoteError::NotTradable(_))),
            "{}: untradable pool gave {result:?}",
            s.name
        );
    }
}

#[test]
fn another_protocols_snapshot_is_refused() {
    let all = subjects();
    for s in &all {
        for other in all.iter().filter(|o| o.name != s.name) {
            let result = quote(
                s,
                &other.snapshot,
                Side::Sell,
                SwapAmount::ExactIn(1_000_000),
                50,
            );
            assert!(
                matches!(result, Err(QuoteError::WrongProtocol)),
                "{} given a {} snapshot gave {result:?}",
                s.name,
                other.name
            );
            let built = s.adapter.build_swap(
                &other.snapshot,
                &quote(
                    other,
                    &other.snapshot,
                    Side::Sell,
                    SwapAmount::ExactIn(1_000_000),
                    50,
                )
                .expect("own quote"),
                &tool_adapters::BuildContext {
                    user: Pubkey::new([1; 32]),
                    user_base_account: Pubkey::new([2; 32]),
                    user_quote_account: Pubkey::new([3; 32]),
                    fee_recipient_index: 0,
                },
            );
            assert!(
                built.is_err(),
                "{} built from a {} snapshot",
                s.name,
                other.name
            );
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Selling more never yields less, and no amount panics.
    #[test]
    fn sell_output_never_shrinks_as_input_grows(a in any::<u64>(), b in any::<u64>()) {
        let (small, large) = if a <= b { (a, b) } else { (b, a) };
        for s in subjects() {
            let lo = quote(&s, &s.snapshot, Side::Sell, SwapAmount::ExactIn(small), 10_000);
            let hi = quote(&s, &s.snapshot, Side::Sell, SwapAmount::ExactIn(large), 10_000);
            if let (Ok(lo), Ok(hi)) = (lo, hi) {
                prop_assert!(lo.amount_out.raw() <= hi.amount_out.raw(), "{}: {small} -> {}, {large} -> {}", s.name, lo.amount_out.raw(), hi.amount_out.raw());
            }
        }
    }

    /// Buying more base never costs less, and no amount panics.
    #[test]
    fn buy_cost_never_shrinks_as_output_grows(a in 1u64..10_000_000_000_000, b in 1u64..10_000_000_000_000) {
        let (small, large) = if a <= b { (a, b) } else { (b, a) };
        for s in subjects().into_iter().filter(|s| s.exact_out_buy) {
            let lo = quote(&s, &s.snapshot, Side::Buy, SwapAmount::ExactOut(small), 10_000);
            let hi = quote(&s, &s.snapshot, Side::Buy, SwapAmount::ExactOut(large), 10_000);
            if let (Ok(lo), Ok(hi)) = (lo, hi) {
                prop_assert!(lo.amount_in.raw() <= hi.amount_in.raw(), "{}: {small} costs {}, {large} costs {}", s.name, lo.amount_in.raw(), hi.amount_in.raw());
            }
        }
    }
}
