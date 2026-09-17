//! Operator commands: bounded, audited, and unable to express a trade.
//!
//! There is deliberately no command that carries instructions, bytes,
//! destinations or amounts to sign. The strongest a command can do is stop
//! trading, lower limits or modes, or ask for exits, which still pass risk,
//! the builder and the signer's plan checks.

use serde::{Deserialize, Serialize};

/// Kill switch scope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum KillScope {
    /// Everything; also engages the signer's kill switch.
    Global,
    /// One strategy.
    Strategy {
        /// Strategy id.
        id: String,
    },
    /// One wallet; its queue is released.
    Wallet {
        /// Wallet id.
        id: u32,
    },
}

/// A mode, as commands name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModeArg {
    /// Off.
    Off,
    /// Paper.
    Paper,
    /// Simulate.
    Simulate,
    /// Live (still subject to the configured ceiling and the live gate).
    Live,
}

impl From<ModeArg> for tool_types::Mode {
    fn from(m: ModeArg) -> Self {
        match m {
            ModeArg::Off => Self::Off,
            ModeArg::Paper => Self::Paper,
            ModeArg::Simulate => Self::Simulate,
            ModeArg::Live => Self::Live,
        }
    }
}

/// A command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    /// Stop entries; exits continue.
    Pause {},
    /// Undo a pause (never an engaged kill switch).
    Resume {},
    /// Engage a kill switch.
    Kill {
        /// Scope.
        scope: KillScope,
    },
    /// Set a strategy's mode at or below its configured mode.
    SetMode {
        /// Strategy id.
        strategy: String,
        /// Mode.
        mode: ModeArg,
    },
    /// Lower limits; any raise is refused.
    ReduceLimits {
        /// Lamports.
        max_notional_per_tx: Option<u64>,
        /// Lamports.
        max_total_exposure: Option<u64>,
        /// Lamports.
        max_fee_per_tx: Option<u64>,
        /// Lamports.
        max_tip_per_tx: Option<u64>,
        /// Lamports.
        daily_loss_stop: Option<u64>,
        /// Count.
        max_open_positions: Option<u32>,
    },
    /// Request exits for live positions (one wallet or all), through risk.
    Flatten {
        /// Wallet id, or all.
        wallet: Option<u32>,
    },
}

/// Why a command was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CommandError {
    /// Not allowed.
    #[error("refused: {0}")]
    Refused(String),
    /// Unknown target.
    #[error("unknown: {0}")]
    Unknown(String),
}

/// An audit record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AuditEntry {
    /// Unix seconds.
    pub unix: u64,
    /// Authenticated actor.
    pub actor: String,
    /// The command.
    pub command: Command,
    /// Outcome.
    pub result: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_parse_strictly_and_carry_no_transaction() {
        let c: Command =
            serde_json::from_str(r#"{"command":"kill","scope":{"kind":"wallet","id":3}}"#).unwrap();
        assert_eq!(
            c,
            Command::Kill {
                scope: KillScope::Wallet { id: 3 }
            }
        );
        let c: Command =
            serde_json::from_str(r#"{"command":"set_mode","strategy":"sniper","mode":"paper"}"#)
                .unwrap();
        assert!(matches!(c, Command::SetMode { .. }));
        for hostile in [
            r#"{"command":"sign","bytes":"AAAA"}"#,
            r#"{"command":"pause","transaction":"AAAA"}"#,
            r#"{"command":"flatten","wallet":1,"destination":"x"}"#,
        ] {
            assert!(
                serde_json::from_str::<Command>(hostile).is_err(),
                "{hostile}"
            );
        }
    }
}
