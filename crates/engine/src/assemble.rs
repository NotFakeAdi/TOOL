//! Configuration → a running engine's parts.
//!
//! Every address is parsed here and a malformed one stops startup; nothing
//! is defaulted. Strategy families map one-to-one onto their typed
//! parameters.

use std::collections::BTreeMap;
use std::path::PathBuf;

use tool_config::{
    ArbParams, Config, CopyParams, ExecParams, ExitParams, FlowParams, FollowingParams,
    LaunchParams, LeaderParams, MomentumParams, SniperParams, StrategyParams,
};
use tool_risk::RiskLimits;
use tool_strategy::arb::{ArbConfig, Arbitrage};
use tool_strategy::common::{ExitPolicy, ExitRule};
use tool_strategy::copy::{CopyConfig, CopySizing, CopyTrader, LeaderConfig};
use tool_strategy::flow::{FlowConfig, FlowTracker};
use tool_strategy::following::{FollowingConfig, WalletFollowing};
use tool_strategy::launch::{LaunchConfig, LaunchIntel};
use tool_strategy::momentum::{MomentumConfig, MomentumTrader};
use tool_strategy::sniper::{Sniper, SniperConfig};
use tool_strategy::{SignalKind, Strategy};
use tool_types::{Lamports, Mode, ProtocolId, Pubkey, StrategyId, WalletClass, WalletId};

use crate::engine::StrategySlot;
use crate::wallets::WalletSpec;

/// Why configuration cannot become an engine.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AssembleError {
    /// A malformed address.
    #[error("{field}: '{value}' is not a base58 address")]
    Address {
        /// Where.
        field: String,
        /// What.
        value: String,
    },
    /// An unknown name.
    #[error("{field}: unknown value '{value}'")]
    Unknown {
        /// Where.
        field: String,
        /// What.
        value: String,
    },
    /// Inconsistent settings.
    #[error("{0}")]
    Invalid(String),
}

fn key(field: &str, value: &str) -> Result<Pubkey, AssembleError> {
    tool_chain_tx::pubkey_from_base58(value).map_err(|_| AssembleError::Address {
        field: field.to_owned(),
        value: value.to_owned(),
    })
}

fn keys(field: &str, values: &[String]) -> Result<Vec<Pubkey>, AssembleError> {
    values.iter().map(|v| key(field, v)).collect()
}

fn protocols(field: &str, values: &[String]) -> Result<Vec<ProtocolId>, AssembleError> {
    values
        .iter()
        .map(|v| match v.as_str() {
            "pump" => Ok(ProtocolId::PumpFun),
            "pumpswap" => Ok(ProtocolId::PumpSwap),
            "raydium_cpmm" => Ok(ProtocolId::RaydiumCpmm),
            "raydium_amm_v4" => Ok(ProtocolId::RaydiumAmmV4),
            other => Err(AssembleError::Unknown {
                field: field.to_owned(),
                value: other.to_owned(),
            }),
        })
        .collect()
}

fn exit(e: ExitParams) -> ExitPolicy {
    let mut rules = Vec::new();
    if let Some(bps) = e.stop_loss_bps {
        rules.push(ExitRule::StopLoss { loss_bps: bps });
    }
    if let Some(bps) = e.take_profit_bps {
        rules.push(ExitRule::TakeProfit { gain_bps: bps });
    }
    if let Some(slots) = e.time_stop_slots {
        rules.push(ExitRule::TimeStop { slots });
    }
    ExitPolicy::new(rules)
}

fn leader(p: &LeaderParams) -> Result<LeaderConfig, AssembleError> {
    let sizing = match (p.fixed, p.proportional_bps) {
        (Some(x), None) => CopySizing::Fixed(x),
        (None, Some(bps)) => CopySizing::ProportionalBps(bps),
        _ => {
            return Err(AssembleError::Invalid(format!(
                "leader {}: set exactly one of fixed or proportional_bps",
                p.wallet
            )));
        }
    };
    Ok(LeaderConfig {
        leader: key("leaders.wallet", &p.wallet)?,
        sizing,
        max_trade: p.max_trade,
        daily_cap: p.daily_cap,
        mirror_sells: p.mirror_sells,
    })
}

/// Build one strategy.
///
/// # Errors
/// [`AssembleError`].
pub fn strategy(
    id: &str,
    mode: Mode,
    wallets: Vec<WalletId>,
    params: &StrategyParams,
) -> Result<Box<dyn Strategy + Send>, AssembleError> {
    let id = StrategyId(id.to_owned());
    let caps = |e: ExecParams| {
        (
            Lamports::new(e.fee_cap),
            Lamports::new(e.tip_cap),
            e.slippage_bps,
        )
    };
    Ok(match params {
        StrategyParams::Sniper(p) => {
            let SniperParams { exec, .. } = p;
            let (fee_cap, tip_cap, slippage_bps) = caps(*exec);
            if let Some(min) = p.min_token_age_slots
                && (min > p.max_pending_slots || min > p.max_event_age_slots)
            {
                return Err(AssembleError::Invalid(format!(
                    "sniper.min_token_age_slots {min} can never be reached: a launch waits at \
                     most max_pending_slots {} and is stale after max_event_age_slots {}",
                    p.max_pending_slots, p.max_event_age_slots
                )));
            }
            if p.multi_wallet_bundle && !(2..=5).contains(&wallets.len()) {
                return Err(AssembleError::Invalid(format!(
                    "sniper.multi_wallet_bundle needs 2 to 5 wallets (one bundle), got {}",
                    wallets.len()
                )));
            }
            if p.multi_wallet_bundle && exec.tip_cap < tool_execution::MIN_TIP_LAMPORTS {
                return Err(AssembleError::Invalid(format!(
                    "sniper.multi_wallet_bundle needs exec.tip_cap of at least {} lamports \
                     (the block engine's minimum tip), got {}",
                    tool_execution::MIN_TIP_LAMPORTS,
                    exec.tip_cap
                )));
            }
            Box::new(Sniper::new(SniperConfig {
                id,
                mode,
                wallets,
                protocols: protocols("sniper.protocols", &p.protocols)?,
                quote_mints: keys("sniper.quote_mints", &p.quote_mints)?,
                spend: p.spend,
                daily_spend: p.daily_spend,
                min_liquidity: p.min_liquidity,
                max_liquidity: p.max_liquidity,
                min_market_cap: p.min_market_cap.map(u128::from),
                max_market_cap: p.max_market_cap.map(u128::from),
                min_holders: p.min_holders,
                creator_denylist: keys("sniper.creator_denylist", &p.creator_denylist)?,
                creator_allowlist: p
                    .creator_allowlist
                    .as_ref()
                    .map(|l| keys("sniper.creator_allowlist", l))
                    .transpose()?,
                max_creator_prior_launches: p.max_creator_prior_launches,
                require_no_mint_authority: p.require_no_mint_authority,
                require_no_freeze_authority: p.require_no_freeze_authority,
                max_transfer_fee_bps: p.max_transfer_fee_bps,
                allow_token_2022: p.allow_token_2022,
                max_top_holders_bps: p.max_top_holders_bps,
                max_creator_bps: p.max_creator_bps,
                min_token_age_slots: p.min_token_age_slots,
                max_token_age_slots: p.max_token_age_slots,
                max_open_positions: p.max_open_positions,
                multi_wallet_bundle: p.multi_wallet_bundle,
                slippage_bps,
                fee_cap,
                tip_cap,
                cooldown_slots: p.cooldown_slots,
                max_event_age_slots: p.max_event_age_slots,
                max_stream_lag_slots: p.max_stream_lag_slots,
                max_pending_slots: p.max_pending_slots,
                exit: exit(p.exit),
            }))
        }
        StrategyParams::Copy(p) => {
            let CopyParams { exec, .. } = p;
            let (fee_cap, tip_cap, slippage_bps) = caps(*exec);
            Box::new(CopyTrader::new(CopyConfig {
                id,
                mode,
                wallets,
                leaders: p.leaders.iter().map(leader).collect::<Result<_, _>>()?,
                followed_template: p.followed_template.as_ref().map(leader).transpose()?,
                protocols: protocols("copy.protocols", &p.protocols)?,
                quote_mints: keys("copy.quote_mints", &p.quote_mints)?,
                max_delay_slots: p.max_delay_slots,
                max_price_move_bps: p.max_price_move_bps,
                max_stream_lag_slots: p.max_stream_lag_slots,
                min_liquidity: p.min_liquidity,
                max_transfer_fee_bps: p.max_transfer_fee_bps,
                cluster_window_slots: p.cluster_window_slots,
                slippage_bps,
                fee_cap,
                tip_cap,
            }))
        }
        StrategyParams::Momentum(p) => {
            let MomentumParams { exec, .. } = p;
            let (fee_cap, tip_cap, slippage_bps) = caps(*exec);
            let kinds = p
                .signals
                .iter()
                .map(|s| match s.as_str() {
                    "momentum" => Ok(SignalKind::Momentum),
                    "whale_flow" => Ok(SignalKind::WhaleFlow),
                    "launch_detected" => Ok(SignalKind::LaunchDetected),
                    other => Err(AssembleError::Unknown {
                        field: "momentum.signals".into(),
                        value: other.into(),
                    }),
                })
                .collect::<Result<_, _>>()?;
            Box::new(MomentumTrader::new(MomentumConfig {
                id,
                mode,
                wallets,
                kinds,
                min_strength_bps: p.min_strength_bps,
                quote_mints: keys("momentum.quote_mints", &p.quote_mints)?,
                max_spend: p.max_spend,
                daily_spend: p.daily_spend,
                min_liquidity: p.min_liquidity,
                max_transfer_fee_bps: p.max_transfer_fee_bps,
                max_signal_age_slots: p.max_signal_age_slots,
                max_stream_lag_slots: p.max_stream_lag_slots,
                cooldown_slots: p.cooldown_slots,
                slippage_bps,
                fee_cap,
                tip_cap,
                exit: exit(p.exit),
            }))
        }
        StrategyParams::Flow(FlowParams {
            quote_mints,
            window_slots,
            whale_threshold,
            min_buy_volume,
            min_imbalance_bps,
            min_price_change_bps,
            min_buyers,
            cooldown_slots,
        }) => Box::new(FlowTracker::new(FlowConfig {
            id,
            mode,
            quote_mints: keys("flow.quote_mints", quote_mints)?,
            window_slots: *window_slots,
            whale_threshold: *whale_threshold,
            min_buy_volume: *min_buy_volume,
            min_imbalance_bps: *min_imbalance_bps,
            min_price_change_bps: *min_price_change_bps,
            min_buyers: *min_buyers,
            cooldown_slots: *cooldown_slots,
        })),
        StrategyParams::Launch(LaunchParams {
            observe_slots,
            min_buyers,
            min_buy_volume,
            reject_creator_sells,
            max_tracked,
        }) => Box::new(LaunchIntel::new(LaunchConfig {
            id,
            mode,
            observe_slots: *observe_slots,
            min_buyers: *min_buyers,
            min_buy_volume: *min_buy_volume,
            reject_creator_sells: *reject_creator_sells,
            max_tracked: *max_tracked,
        })),
        StrategyParams::Following(FollowingParams {
            min_closed,
            min_win_rate_bps,
            min_realized_pnl,
            classes,
            resignal_slots,
        }) => Box::new(WalletFollowing::new(FollowingConfig {
            id,
            mode,
            min_closed: *min_closed,
            min_win_rate_bps: *min_win_rate_bps,
            min_realized_pnl: i128::from(*min_realized_pnl),
            classes: classes
                .iter()
                .map(|c| match c.as_str() {
                    "sniper" => Ok(WalletClass::Sniper),
                    "scalper" => Ok(WalletClass::Scalper),
                    "holder" => Ok(WalletClass::Holder),
                    "arbitrageur" => Ok(WalletClass::Arbitrageur),
                    other => Err(AssembleError::Unknown {
                        field: "following.classes".into(),
                        value: other.into(),
                    }),
                })
                .collect::<Result<_, _>>()?,
            resignal_slots: *resignal_slots,
        })),
        StrategyParams::Arbitrage(ArbParams {
            quote_mints,
            probe,
            min_divergence_bps,
            sizes,
            min_net_profit,
            slippage_bps,
            base_fee_per_signature,
            priority_fee,
            tip,
            allow_bundle,
        }) => Box::new(Arbitrage::new(ArbConfig {
            id,
            mode,
            wallets,
            quote_mints: keys("arbitrage.quote_mints", quote_mints)?,
            probe: *probe,
            min_divergence_bps: *min_divergence_bps,
            sizes: sizes.clone(),
            min_net_profit: *min_net_profit,
            slippage_bps: *slippage_bps,
            base_fee_per_signature: *base_fee_per_signature,
            priority_fee: *priority_fee,
            tip: *tip,
            allow_bundle: *allow_bundle,
        })),
    })
}

/// Everything the engine binary builds from configuration before touching
/// keys or the network.
pub struct Plan {
    /// Strategies.
    pub strategies: Vec<StrategySlot>,
    /// Wallets and the keystore entry of each: (spec, store path, label).
    pub wallets: Vec<(WalletSpec, PathBuf, String)>,
    /// Limits.
    pub limits: RiskLimits,
    /// Priorities.
    pub priorities: BTreeMap<StrategyId, u32>,
}

/// Assemble from validated configuration.
///
/// # Errors
/// [`AssembleError`].
pub fn plan(config: &Config) -> Result<Plan, AssembleError> {
    let r = &config.risk;
    let limits = RiskLimits {
        max_notional_per_tx: Lamports::new(r.max_notional_per_tx),
        max_exposure_per_wallet: Lamports::new(r.max_exposure_per_wallet),
        max_exposure_per_mint: Lamports::new(r.max_exposure_per_mint),
        max_exposure_per_strategy: Lamports::new(r.max_exposure_per_strategy),
        max_total_exposure: Lamports::new(r.max_total_exposure),
        max_fee_per_tx: Lamports::new(r.max_fee_per_tx),
        max_tip_per_tx: Lamports::new(r.max_tip_per_tx),
        max_open_reservations: r.max_open_reservations,
        max_open_positions: r.max_open_positions,
        daily_loss_stop: Lamports::new(r.daily_loss_stop),
        daily_fee_tip_cap: Lamports::new(r.daily_fee_tip_cap),
        max_trades_per_window: r.max_trades_per_window,
        rate_window_slots: r.rate_window_slots,
        sol_balance_floor: Lamports::new(r.sol_balance_floor),
        max_cost_bps: r.max_cost_bps,
    };
    let mut wallets = Vec::new();
    for w in &config.wallets {
        if w.role == tool_config::WalletRole::Treasury {
            continue;
        }
        let address = w
            .address
            .as_ref()
            .map(|a| key(&format!("wallets.{}.address", w.id), a))
            .transpose()?;
        wallets.push((
            WalletSpec {
                id: WalletId(w.id),
                pubkey: address.unwrap_or_default(),
                label: w.label.clone(),
                max_mode: w.max_mode.into(),
                max_queue: w.max_queue,
            },
            PathBuf::from(&w.key.store_path),
            w.key.entry_id.clone(),
        ));
    }
    let mut strategies = Vec::new();
    let mut priorities = BTreeMap::new();
    for s in &config.strategies {
        let mode: Mode = s.mode.into();
        let ids = s.wallets.iter().copied().map(WalletId).collect();
        strategies.push(StrategySlot {
            strategy: strategy(&s.id, mode, ids, &s.params)?,
            configured: mode,
        });
        priorities.insert(StrategyId(s.id.clone()), s.priority);
    }
    Ok(Plan {
        strategies,
        wallets,
        limits,
        priorities,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> SniperParams {
        SniperParams {
            protocols: vec!["pump".into()],
            quote_mints: vec!["So11111111111111111111111111111111111111112".into()],
            spend: 10_000_000,
            daily_spend: 100_000_000,
            min_liquidity: 1,
            max_liquidity: None,
            min_market_cap: None,
            max_market_cap: None,
            min_holders: None,
            creator_denylist: vec![],
            creator_allowlist: None,
            max_creator_prior_launches: None,
            require_no_mint_authority: true,
            require_no_freeze_authority: true,
            max_transfer_fee_bps: 0,
            allow_token_2022: true,
            max_top_holders_bps: Some(3_000),
            max_creator_bps: Some(1_000),
            min_token_age_slots: None,
            max_token_age_slots: Some(100),
            max_open_positions: Some(3),
            multi_wallet_bundle: false,
            cooldown_slots: 0,
            max_event_age_slots: 10,
            max_stream_lag_slots: 5,
            max_pending_slots: 5,
            exec: ExecParams {
                slippage_bps: 500,
                fee_cap: 100_000,
                tip_cap: 0,
            },
            exit: ExitParams {
                take_profit_bps: None,
                stop_loss_bps: None,
                time_stop_slots: Some(3),
            },
        }
    }

    fn build(p: SniperParams, wallets: &[u32]) -> Result<(), AssembleError> {
        strategy(
            "sniper",
            Mode::Paper,
            wallets.iter().map(|w| WalletId(*w)).collect(),
            &StrategyParams::Sniper(p),
        )
        .map(|_| ())
    }

    fn invalid(r: Result<(), AssembleError>, field: &str) -> bool {
        matches!(r, Err(AssembleError::Invalid(m)) if m.contains(field))
    }

    #[test]
    fn sniper_settings_that_can_never_work_stop_startup() {
        assert_eq!(build(params(), &[1]), Ok(()));

        let mut p = params();
        p.min_token_age_slots = Some(6);
        assert!(
            invalid(build(p.clone(), &[1]), "min_token_age_slots"),
            "a launch never waits that long"
        );
        p.min_token_age_slots = Some(5);
        assert_eq!(build(p, &[1]), Ok(()));

        let mut p = params();
        p.multi_wallet_bundle = true;
        p.exec.tip_cap = 10_000;
        assert!(invalid(build(p.clone(), &[1]), "2 to 5 wallets"));
        assert!(invalid(
            build(p.clone(), &[1, 2, 3, 4, 5, 6]),
            "2 to 5 wallets"
        ));
        assert_eq!(build(p.clone(), &[1, 2]), Ok(()));
        p.exec.tip_cap = 999;
        assert!(
            invalid(build(p, &[1, 2]), "tip_cap"),
            "a bundle below the minimum tip would never be sent"
        );
    }
}
