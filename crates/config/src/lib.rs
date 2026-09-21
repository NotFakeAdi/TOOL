//! The typed configuration model.
//!
//! Three rules:
//! - Unknown keys are an error, so a typo cannot silently disable a limit.
//! - Secrets appear only as references ([`SecretRef`]), never as values.
//! - `live` mode requires an explicit acknowledgement in addition to the
//!   mode itself, so no single edit can start real trading.

pub mod engine;
pub mod secret;

use std::collections::BTreeSet;

use serde::Deserialize;
use thiserror::Error;

pub use engine::{
    ArbParams, BusSection, ClusterSection, CopyParams, EngineSection, ExecParams, ExitParams,
    FlowParams, FollowingParams, LaunchParams, LeaderParams, MetricsSection, MomentumParams,
    SniperParams, SourceSection, StrategyParams,
};
pub use secret::{Redacted, SecretRef};

/// Trading mode for a strategy. Default is [`Mode::Off`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Emits nothing.
    #[default]
    Off,
    /// Runs the whole pipeline but stops before submission.
    Paper,
    /// As paper, plus cluster simulation of every built message.
    Simulate,
    /// Submits real transactions.
    Live,
}

impl From<Mode> for tool_types::Mode {
    fn from(mode: Mode) -> Self {
        match mode {
            Mode::Off => Self::Off,
            Mode::Paper => Self::Paper,
            Mode::Simulate => Self::Simulate,
            Mode::Live => Self::Live,
        }
    }
}

/// What a wallet is allowed to be used for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WalletRole {
    /// Executes strategy trades.
    Trading,
    /// Pays fees only; holds no positions.
    FeePayer,
    /// Holds funds; not loaded by the engine in normal operation.
    Treasury,
}

/// A wallet entry. Carries a key *reference*, never a key.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WalletConfig {
    /// Stable numeric id used everywhere else.
    pub id: u32,
    /// Human label.
    pub label: String,
    /// What it may be used for.
    pub role: WalletRole,
    /// Where its key lives: `store_path` is the keystore file, `entry_id` the
    /// key's label in it.
    pub key: SecretRef,
    /// Highest mode trades from this wallet may run in.
    #[serde(default)]
    pub max_mode: Mode,
    /// The public address, required for wallets that trade without a loaded
    /// key (paper and simulate); checked against the key when one is loaded.
    pub address: Option<String>,
    /// Queue depth before approvals are refused.
    #[serde(default = "default_queue")]
    pub max_queue: usize,
}

const fn default_queue() -> usize {
    4
}

/// Risk limits, all denominated in lamports or plain counts.
///
/// No compute-unit or micro-lamport values appear here: fee caps are
/// lamport-denominated so they keep their meaning across transaction formats
/// (ADR-027).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskConfig {
    /// Maximum notional per transaction, in lamports.
    pub max_notional_per_tx: u64,
    /// Maximum exposure per wallet, in lamports.
    pub max_exposure_per_wallet: u64,
    /// Maximum total exposure across all wallets, in lamports.
    pub max_total_exposure: u64,
    /// Maximum combined base + priority fee per transaction, in lamports.
    pub max_fee_per_tx: u64,
    /// Maximum tip per transaction, in lamports.
    pub max_tip_per_tx: u64,
    /// Realized loss that stops trading for the day, in lamports.
    pub daily_loss_stop: u64,
    /// Reserve kept for exits and rent, in lamports.
    pub sol_balance_floor: u64,
    /// Maximum simultaneous open positions.
    pub max_open_positions: u32,
    /// Maximum exposure per mint, in lamports.
    pub max_exposure_per_mint: u64,
    /// Maximum exposure per strategy, in lamports.
    pub max_exposure_per_strategy: u64,
    /// Maximum open reservations.
    pub max_open_reservations: u32,
    /// Daily fee and tip spend cap, in lamports.
    pub daily_fee_tip_cap: u64,
    /// Entries per strategy within the rate window.
    pub max_trades_per_window: u32,
    /// Rate window, slots.
    pub rate_window_slots: u64,
    /// Largest fee+tip share of notional, bps.
    pub max_cost_bps: u32,
}

/// A strategy entry.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrategyConfig {
    /// Strategy id, unique within the config.
    pub id: String,
    /// Mode; defaults to off when omitted.
    #[serde(default)]
    pub mode: Mode,
    /// Wallet ids this strategy may use.
    pub wallets: Vec<u32>,
    /// Ranking priority when strategies compete (higher first).
    #[serde(default)]
    pub priority: u32,
    /// Family and parameters.
    pub params: StrategyParams,
}

/// Execution policy selection. The named policy is resolved at startup.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionConfig {
    /// Policy bundle name, e.g. `default-v1`.
    pub policy: String,
}

/// The whole configuration.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Explicit acknowledgement required before any strategy may be `live`.
    ///
    /// A mode change alone is not enough: this must also be set, which makes
    /// starting real trading a two-place decision.
    #[serde(default)]
    pub allow_live_trading: bool,
    /// Wallet registry.
    pub wallets: Vec<WalletConfig>,
    /// Risk limits.
    pub risk: RiskConfig,
    /// Strategies.
    pub strategies: Vec<StrategyConfig>,
    /// Execution policy selection.
    pub execution: ExecutionConfig,
    /// Engine process.
    pub engine: EngineSection,
    /// Cluster.
    pub cluster: ClusterSection,
    /// Market data.
    pub source: SourceSection,
    /// Message bus.
    pub bus: BusSection,
    /// Metrics endpoint.
    pub metrics: Option<MetricsSection>,
}

/// Why a configuration was rejected.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    /// The file was not valid TOML, or contained unknown keys.
    #[error("could not parse configuration: {0}")]
    Parse(String),
    /// A strategy referenced a wallet that does not exist.
    #[error("strategy '{strategy}' references unknown wallet id {wallet}")]
    UnknownWallet {
        /// Offending strategy.
        strategy: String,
        /// The missing wallet id.
        wallet: u32,
    },
    /// Two wallets or strategies shared an id.
    #[error("duplicate {kind} id: {id}")]
    DuplicateId {
        /// Either `wallet` or `strategy`.
        kind: &'static str,
        /// The repeated id.
        id: String,
    },
    /// A strategy is `live` without the global acknowledgement.
    #[error("strategy '{0}' is live but allow_live_trading is false")]
    LiveWithoutAcknowledgement(String),
    /// A strategy is `live` and is allowed a treasury wallet.
    #[error("strategy '{strategy}' may not use treasury wallet {wallet}")]
    TreasuryWalletInStrategy {
        /// Offending strategy.
        strategy: String,
        /// The treasury wallet id.
        wallet: u32,
    },
    /// A limit is zero or inconsistent.
    #[error("invalid limit: {0}")]
    InvalidLimit(&'static str),
}

impl Config {
    /// Parse and validate a configuration from TOML text.
    ///
    /// # Errors
    /// [`ConfigError`] if parsing fails, an unknown key is present, or
    /// validation finds an inconsistency.
    pub fn load_str(text: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(text).map_err(|e| ConfigError::Parse(e.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    /// Check internal consistency.
    ///
    /// # Errors
    /// [`ConfigError`] describing the first problem found.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut wallet_ids = BTreeSet::new();
        for wallet in &self.wallets {
            if !wallet_ids.insert(wallet.id) {
                return Err(ConfigError::DuplicateId {
                    kind: "wallet",
                    id: wallet.id.to_string(),
                });
            }
        }

        let mut strategy_ids = BTreeSet::new();
        for strategy in &self.strategies {
            if !strategy_ids.insert(strategy.id.clone()) {
                return Err(ConfigError::DuplicateId {
                    kind: "strategy",
                    id: strategy.id.clone(),
                });
            }
            for wallet_id in &strategy.wallets {
                let Some(wallet) = self.wallets.iter().find(|w| w.id == *wallet_id) else {
                    return Err(ConfigError::UnknownWallet {
                        strategy: strategy.id.clone(),
                        wallet: *wallet_id,
                    });
                };
                if wallet.role == WalletRole::Treasury {
                    return Err(ConfigError::TreasuryWalletInStrategy {
                        strategy: strategy.id.clone(),
                        wallet: *wallet_id,
                    });
                }
            }
            if strategy.mode == Mode::Live && !self.allow_live_trading {
                return Err(ConfigError::LiveWithoutAcknowledgement(strategy.id.clone()));
            }
        }

        if self.risk.max_notional_per_tx == 0 {
            return Err(ConfigError::InvalidLimit(
                "max_notional_per_tx must be greater than zero",
            ));
        }
        if self.risk.max_exposure_per_wallet > self.risk.max_total_exposure {
            return Err(ConfigError::InvalidLimit(
                "max_exposure_per_wallet must not exceed max_total_exposure",
            ));
        }
        if self.risk.max_notional_per_tx > self.risk.max_exposure_per_wallet {
            return Err(ConfigError::InvalidLimit(
                "max_notional_per_tx must not exceed max_exposure_per_wallet",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = r#"
allow_live_trading = false

[[wallets]]
id = 1
label = "trading-1"
role = "trading"
key = { store_path = "/keystore/prod.age", entry_id = "trading-1" }

[[wallets]]
id = 9
label = "treasury"
role = "treasury"
key = { store_path = "/keystore/prod.age", entry_id = "treasury" }

[risk]
max_notional_per_tx = 50_000_000
max_exposure_per_wallet = 250_000_000
max_total_exposure = 500_000_000
max_fee_per_tx = 500_000
max_tip_per_tx = 2_000_000
daily_loss_stop = 100_000_000
sol_balance_floor = 50_000_000
max_open_positions = 5
max_exposure_per_mint = 100_000_000
max_exposure_per_strategy = 250_000_000
max_open_reservations = 5
daily_fee_tip_cap = 50_000_000
max_trades_per_window = 6
rate_window_slots = 150
max_cost_bps = 500

[[strategies]]
id = "sniper-1"
mode = "paper"
wallets = [1]

[strategies.params]
kind = "launch"
observe_slots = 5
min_buyers = 2
min_buy_volume = 1000
reject_creator_sells = true
max_tracked = 100

[execution]
policy = "default-v1"

[engine]
id = "engine-a"
data_dir = "/var/lib/tool"
keystore_passphrase_env = "TOOL_KEYSTORE_PASSPHRASE"
max_attempts = 2
queue_ttl_slots = 50
stuck_slots = 1500
reconcile_every_slots = 150
paper_balance = 1_000_000_000
execution_units = 300_000
typical_priority_fee = 10_000

[cluster]
rpc_url = "https://api.devnet.solana.com"
expected_genesis = "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG"

[source]
kind = "replay"
path = "/var/lib/tool/recording.jsonl"

[bus]
kind = "none"
"#;

    #[test]
    fn the_deployment_example_parses_and_keeps_live_off() {
        let config = Config::load_str(include_str!("../../../deploy/config/engine.example.toml"))
            .expect("deploy/config/engine.example.toml must stay valid");
        assert!(!config.allow_live_trading);
        assert!(
            config
                .strategies
                .iter()
                .all(|s| matches!(s.mode, Mode::Off | Mode::Paper))
        );
        assert!(config.metrics.is_some());
    }

    #[test]
    fn a_valid_configuration_parses() {
        let config = Config::load_str(VALID).expect("valid config should parse");
        assert_eq!(config.strategies[0].mode, Mode::Paper);
        assert_eq!(config.risk.max_fee_per_tx, 500_000);
    }

    #[test]
    fn an_unknown_key_is_rejected_rather_than_ignored() {
        let text = VALID.replace(
            "policy = \"default-v1\"",
            "policy = \"default-v1\"\nunknown_key = 1",
        );
        let err = Config::load_str(&text).expect_err("unknown keys must be rejected");
        assert!(matches!(err, ConfigError::Parse(_)), "got {err:?}");
    }

    #[test]
    fn a_misspelled_limit_is_a_parse_error_not_a_silent_default() {
        // The failure this prevents: `max_fee_per_tx` typed as `max_fee_per_txn`
        // silently leaving the real limit at a default.
        let text = VALID.replace("max_fee_per_tx =", "max_fee_per_txn =");
        assert!(
            Config::load_str(&text).is_err(),
            "a typo must not be ignored"
        );
    }

    #[test]
    fn mode_defaults_to_off_when_omitted() {
        let text = VALID.replace("mode = \"paper\"\n", "");
        let config = Config::load_str(&text).expect("mode is optional");
        assert_eq!(
            config.strategies[0].mode,
            Mode::Off,
            "omitted mode must default to off"
        );
    }

    #[test]
    fn live_mode_without_acknowledgement_is_rejected() {
        let text = VALID.replace("mode = \"paper\"", "mode = \"live\"");
        let err = Config::load_str(&text).expect_err("live requires acknowledgement");
        assert_eq!(
            err,
            ConfigError::LiveWithoutAcknowledgement("sniper-1".to_owned())
        );
    }

    #[test]
    fn live_mode_with_acknowledgement_is_allowed() {
        let text = VALID
            .replace("mode = \"paper\"", "mode = \"live\"")
            .replace("allow_live_trading = false", "allow_live_trading = true");
        assert!(Config::load_str(&text).is_ok());
    }

    #[test]
    fn a_strategy_cannot_reference_an_unknown_wallet() {
        let text = VALID.replace("wallets = [1]", "wallets = [42]");
        let err = Config::load_str(&text).expect_err("dangling wallet reference");
        assert_eq!(
            err,
            ConfigError::UnknownWallet {
                strategy: "sniper-1".to_owned(),
                wallet: 42
            }
        );
    }

    #[test]
    fn a_strategy_cannot_use_the_treasury_wallet() {
        let text = VALID.replace("wallets = [1]", "wallets = [9]");
        let err = Config::load_str(&text).expect_err("treasury must not be strategy-usable");
        assert_eq!(
            err,
            ConfigError::TreasuryWalletInStrategy {
                strategy: "sniper-1".to_owned(),
                wallet: 9
            }
        );
    }

    #[test]
    fn inconsistent_limits_are_rejected() {
        let text = VALID.replace(
            "max_exposure_per_wallet = 250_000_000",
            "max_exposure_per_wallet = 600_000_000",
        );
        assert!(matches!(
            Config::load_str(&text),
            Err(ConfigError::InvalidLimit(_))
        ));
    }

    #[test]
    fn duplicate_wallet_ids_are_rejected() {
        let text = VALID.replace("id = 9", "id = 1");
        assert!(matches!(
            Config::load_str(&text),
            Err(ConfigError::DuplicateId { .. })
        ));
    }

    #[test]
    fn strategy_parameters_are_typed_and_strict() {
        let config = Config::load_str(VALID).unwrap();
        assert!(matches!(
            config.strategies[0].params,
            StrategyParams::Launch(_)
        ));
        let text = VALID.replace("max_tracked = 100", "max_tracked = 100\nmax_trackd = 3");
        assert!(Config::load_str(&text).is_err(), "unknown parameter");
        let text = VALID.replace("kind = \"launch\"", "kind = \"lottery\"");
        assert!(Config::load_str(&text).is_err(), "unknown family");
        let text = VALID.replace(
            "[bus]\nkind = \"none\"",
            "[bus]\nkind = \"nats\"\nurl = \"nats://127.0.0.1:4222\"",
        );
        assert!(matches!(
            Config::load_str(&text).unwrap().bus,
            BusSection::Nats { .. }
        ));
    }

    #[test]
    fn debug_output_of_a_whole_config_contains_no_store_paths() {
        let config = Config::load_str(VALID).unwrap();
        let printed = format!("{config:?}");
        assert!(
            !printed.contains("/keystore/"),
            "config Debug leaked a secret location: {printed}"
        );
    }
}
