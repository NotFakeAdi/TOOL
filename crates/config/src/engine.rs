//! Engine sections: cluster, data source, bus, metrics, and typed strategy
//! parameters. Addresses are base58 strings here and are parsed (and
//! rejected when malformed) by the engine at startup.

use serde::Deserialize;

/// Serde default for switches that are on unless configured off.
const fn yes() -> bool {
    true
}

/// Engine process settings.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineSection {
    /// Engine id: lease owner and audit identity.
    pub id: String,
    /// Directory for the journal, leases, arm file and logs.
    pub data_dir: String,
    /// Environment variable holding the keystore passphrase.
    pub keystore_passphrase_env: String,
    /// Attempts per intent.
    pub max_attempts: u32,
    /// Queue entries older than this are released.
    pub queue_ttl_slots: u64,
    /// Reservations older than this are reported stuck.
    pub stuck_slots: u64,
    /// Slots between reconciliation reads per live wallet.
    pub reconcile_every_slots: u64,
    /// Paper wallets start with this many lamports.
    pub paper_balance: u64,
    /// Engines sharing wallets, for deterministic partitioning; empty when
    /// this engine owns every configured wallet.
    #[serde(default)]
    pub fleet: Vec<String>,
    /// Execution budget hint handed to the transaction format.
    pub execution_units: u32,
    /// Priority fee assumed when no recent observation exists, lamports.
    pub typical_priority_fee: u64,
    /// Free space the data volume must have for the engine to start
    /// (default 2 GiB): the journal and ledger must be able to grow.
    #[serde(default = "two_gib")]
    pub min_free_disk_bytes: u64,
}

/// Serde default for `min_free_disk_bytes`.
const fn two_gib() -> u64 {
    2 * 1024 * 1024 * 1024
}

/// The cluster.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClusterSection {
    /// JSON-RPC endpoint.
    pub rpc_url: String,
    /// Block engine endpoint, when bundles are enabled.
    pub jito_url: Option<String>,
    /// The genesis hash the endpoint must report; the engine refuses to start
    /// against any other cluster.
    pub expected_genesis: String,
}

/// Where market data comes from.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SourceSection {
    /// A recording file.
    Replay {
        /// Path.
        path: String,
    },
    /// Yellowstone gRPC.
    Yellowstone {
        /// Endpoint.
        endpoint: String,
        /// Environment variable holding the provider token.
        x_token_env: Option<String>,
        /// Extra accounts to watch.
        #[serde(default)]
        accounts: Vec<String>,
    },
}

/// The message bus.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BusSection {
    /// No cross-process bus (single-process operation, tests).
    None,
    /// NATS.
    Nats {
        /// Server URL.
        url: String,
    },
}

/// The metrics endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsSection {
    /// Listen address; loopback unless a scraper needs otherwise.
    pub listen: String,
}

/// Exit rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExitParams {
    /// Take profit, bps.
    pub take_profit_bps: Option<u16>,
    /// Stop loss, bps.
    pub stop_loss_bps: Option<u16>,
    /// Time stop, slots.
    pub time_stop_slots: Option<u64>,
}

/// Caps and slippage every executor carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecParams {
    /// Guard slippage, bps.
    pub slippage_bps: u16,
    /// Fee cap per trade, lamports.
    pub fee_cap: u64,
    /// Tip cap per trade, lamports.
    pub tip_cap: u64,
}

/// Sniper parameters.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SniperParams {
    /// `pump`, `pumpswap`, `raydium_cpmm`, `raydium_amm_v4`.
    pub protocols: Vec<String>,
    /// Accepted quote mints.
    pub quote_mints: Vec<String>,
    /// Spend per snipe.
    pub spend: u64,
    /// Daily spend.
    pub daily_spend: u64,
    /// Minimum quote liquidity.
    pub min_liquidity: u64,
    /// Maximum quote liquidity.
    pub max_liquidity: Option<u64>,
    /// Market cap bounds.
    pub min_market_cap: Option<u64>,
    /// See `min_market_cap`.
    pub max_market_cap: Option<u64>,
    /// Minimum observed holders.
    pub min_holders: Option<u32>,
    /// Creators never bought.
    #[serde(default)]
    pub creator_denylist: Vec<String>,
    /// When set, only these creators.
    pub creator_allowlist: Option<Vec<String>>,
    /// Serial launcher bound.
    pub max_creator_prior_launches: Option<u32>,
    /// Refuse mint authority.
    pub require_no_mint_authority: bool,
    /// Refuse freeze authority.
    pub require_no_freeze_authority: bool,
    /// Largest Token-2022 transfer fee, bps.
    pub max_transfer_fee_bps: u16,
    /// Whether Token-2022 mints are bought at all (default: yes).
    #[serde(default = "yes")]
    pub allow_token_2022: bool,
    /// Largest share of supply, bps, the ten largest holders may hold.
    #[serde(default)]
    pub max_top_holders_bps: Option<u16>,
    /// Largest share of supply, bps, the creator may hold.
    #[serde(default)]
    pub max_creator_bps: Option<u16>,
    /// Youngest token bought, slots since its first pool.
    #[serde(default)]
    pub min_token_age_slots: Option<u64>,
    /// Oldest token bought, slots since its first pool.
    #[serde(default)]
    pub max_token_age_slots: Option<u64>,
    /// Most mints held or being bought at once.
    #[serde(default)]
    pub max_open_positions: Option<u32>,
    /// Buy with every configured wallet in one atomic bundle.
    #[serde(default)]
    pub multi_wallet_bundle: bool,
    /// Slots between snipes.
    pub cooldown_slots: u64,
    /// Oldest launch event acted on.
    pub max_event_age_slots: u64,
    /// Largest stream lag.
    pub max_stream_lag_slots: u64,
    /// Wait for pool facts.
    pub max_pending_slots: u64,
    /// Execution caps.
    pub exec: ExecParams,
    /// Exits.
    pub exit: ExitParams,
}

/// One copied leader.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeaderParams {
    /// Leader wallet.
    pub wallet: String,
    /// Fixed lamports per copy (exclusive with `proportional_bps`).
    pub fixed: Option<u64>,
    /// Share of the leader's spend, bps.
    pub proportional_bps: Option<u16>,
    /// Largest copy.
    pub max_trade: u64,
    /// Daily cap from this leader.
    pub daily_cap: u64,
    /// Mirror sells.
    pub mirror_sells: bool,
}

/// Copy trading parameters.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopyParams {
    /// Leaders.
    pub leaders: Vec<LeaderParams>,
    /// Template for leaders adopted from wallet-following signals.
    pub followed_template: Option<LeaderParams>,
    /// Protocols.
    pub protocols: Vec<String>,
    /// Quote mints.
    pub quote_mints: Vec<String>,
    /// Oldest leader trade copied, slots.
    pub max_delay_slots: u64,
    /// Largest adverse price move, bps.
    pub max_price_move_bps: u32,
    /// Largest stream lag.
    pub max_stream_lag_slots: u64,
    /// Minimum liquidity.
    pub min_liquidity: u64,
    /// Largest transfer fee, bps.
    pub max_transfer_fee_bps: u16,
    /// Same-cluster window.
    pub cluster_window_slots: u64,
    /// Execution caps.
    pub exec: ExecParams,
}

/// Momentum parameters.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MomentumParams {
    /// `momentum`, `whale_flow`, `launch_detected`.
    pub signals: Vec<String>,
    /// Weakest signal acted on.
    pub min_strength_bps: u16,
    /// Quote mints.
    pub quote_mints: Vec<String>,
    /// Spend at full strength.
    pub max_spend: u64,
    /// Daily spend.
    pub daily_spend: u64,
    /// Minimum liquidity.
    pub min_liquidity: u64,
    /// Largest transfer fee, bps.
    pub max_transfer_fee_bps: u16,
    /// Oldest signal.
    pub max_signal_age_slots: u64,
    /// Largest stream lag.
    pub max_stream_lag_slots: u64,
    /// Slots between entries per mint.
    pub cooldown_slots: u64,
    /// Execution caps.
    pub exec: ExecParams,
    /// Exits.
    pub exit: ExitParams,
}

/// Flow producer parameters.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlowParams {
    /// Quote mints measured.
    pub quote_mints: Vec<String>,
    /// Window, slots.
    pub window_slots: u64,
    /// Whale threshold, quote units.
    pub whale_threshold: u64,
    /// Momentum buy volume.
    pub min_buy_volume: u64,
    /// Momentum imbalance, bps.
    pub min_imbalance_bps: u16,
    /// Momentum price change, bps.
    pub min_price_change_bps: u32,
    /// Momentum distinct buyers.
    pub min_buyers: u32,
    /// Slots between momentum signals per mint.
    pub cooldown_slots: u64,
}

/// Launch intelligence parameters.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchParams {
    /// Observation window.
    pub observe_slots: u64,
    /// Distinct buyers.
    pub min_buyers: u32,
    /// Buy volume.
    pub min_buy_volume: u64,
    /// Reject creator sells.
    pub reject_creator_sells: bool,
    /// Launches tracked at once.
    pub max_tracked: usize,
}

/// Wallet following parameters.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FollowingParams {
    /// Closed round trips needed.
    pub min_closed: u32,
    /// Win rate, bps.
    pub min_win_rate_bps: u16,
    /// Realized PnL, lamports.
    pub min_realized_pnl: i64,
    /// `sniper`, `scalper`, `holder`, `arbitrageur`.
    pub classes: Vec<String>,
    /// Slots between signals per wallet.
    pub resignal_slots: u64,
}

/// Arbitrage parameters.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArbParams {
    /// Lamport quote mints.
    pub quote_mints: Vec<String>,
    /// Probe size.
    pub probe: u64,
    /// Smallest divergence, bps.
    pub min_divergence_bps: u64,
    /// Input sizes.
    pub sizes: Vec<u64>,
    /// Minimum net profit.
    pub min_net_profit: u64,
    /// Guard slippage per leg.
    pub slippage_bps: u16,
    /// Base fee per signature.
    pub base_fee_per_signature: u64,
    /// Priority fee per route.
    pub priority_fee: u64,
    /// Tip per route.
    pub tip: u64,
    /// Allow bundles.
    pub allow_bundle: bool,
}

/// Parameters by strategy family.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StrategyParams {
    /// Launch sniper.
    Sniper(SniperParams),
    /// Copy trading.
    Copy(CopyParams),
    /// Momentum executor.
    Momentum(MomentumParams),
    /// Flow and whale producer.
    Flow(FlowParams),
    /// Launch intelligence producer.
    Launch(LaunchParams),
    /// Wallet following producer.
    Following(FollowingParams),
    /// Two-pool arbitrage.
    Arbitrage(ArbParams),
}
