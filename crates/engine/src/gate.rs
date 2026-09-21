//! The live-trading gate.
//!
//! LIVE requires all of:
//! 1. `allow_live_trading` in configuration;
//! 2. a known cluster, identified by its genesis hash (never by URL);
//! 3. an operator arm file for that cluster, unexpired, written by the
//!    `engine arm` command;
//! 4. for mainnet-beta, a build with the `mainnet-live` feature. This build
//!    does not enable it: funded mainnet execution is refused with a typed
//!    error regardless of configuration.

use std::path::{Path, PathBuf};

/// Genesis hash of mainnet-beta.
pub const MAINNET_GENESIS: &str = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
/// Genesis hash of devnet.
pub const DEVNET_GENESIS: &str = "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG";
/// Genesis hash of testnet.
pub const TESTNET_GENESIS: &str = "4uhcVJyU9pJkvQyS88uRDiswHXSCkY3zQawwpjk2NsNY";

/// A cluster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cluster {
    /// Mainnet-beta.
    Mainnet,
    /// Devnet.
    Devnet,
    /// Testnet.
    Testnet,
    /// Anything else (a local validator), by genesis hash.
    Other(String),
}

impl Cluster {
    /// From a genesis hash.
    #[must_use]
    pub fn from_genesis(hash: &str) -> Self {
        match hash {
            MAINNET_GENESIS => Self::Mainnet,
            DEVNET_GENESIS => Self::Devnet,
            TESTNET_GENESIS => Self::Testnet,
            other => Self::Other(other.to_owned()),
        }
    }

    /// Name used in arm files.
    #[must_use]
    pub fn name(&self) -> String {
        match self {
            Self::Mainnet => "mainnet".into(),
            Self::Devnet => "devnet".into(),
            Self::Testnet => "testnet".into(),
            Self::Other(h) => format!("genesis-{h}"),
        }
    }
}

/// Why LIVE is refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum GateRefusal {
    /// Configuration does not allow it.
    #[error("allow_live_trading is false")]
    NotAllowedByConfig,
    /// Mainnet live is not built in.
    #[error("funded mainnet execution is disabled in this build")]
    MainnetDisabled,
    /// No arm file.
    #[error("not armed: no arm file at {0}")]
    NotArmed(String),
    /// Arm file for another cluster, malformed, or expired.
    #[error("arm file invalid: {0}")]
    InvalidArm(String),
}

/// The gate.
#[derive(Clone, Debug)]
pub struct LiveGate {
    allow: bool,
    cluster: Cluster,
    arm_file: PathBuf,
}

impl LiveGate {
    /// A gate.
    #[must_use]
    pub fn new(allow: bool, cluster: Cluster, arm_file: impl AsRef<Path>) -> Self {
        Self {
            allow,
            cluster,
            arm_file: arm_file.as_ref().to_path_buf(),
        }
    }

    /// The cluster.
    #[must_use]
    pub const fn cluster(&self) -> &Cluster {
        &self.cluster
    }

    /// Check at `now_unix` seconds.
    ///
    /// # Errors
    /// [`GateRefusal`].
    pub fn check(&self, now_unix: u64) -> Result<(), GateRefusal> {
        if !self.allow {
            return Err(GateRefusal::NotAllowedByConfig);
        }
        if self.cluster == Cluster::Mainnet && !cfg!(feature = "mainnet-live") {
            return Err(GateRefusal::MainnetDisabled);
        }
        let text = std::fs::read_to_string(&self.arm_file)
            .map_err(|_| GateRefusal::NotArmed(self.arm_file.display().to_string()))?;
        let parts: Vec<&str> = text.split_whitespace().collect();
        let [tag, cluster, expiry] = parts.as_slice() else {
            return Err(GateRefusal::InvalidArm(
                "expected: ARM <cluster> <expiry-unix>".into(),
            ));
        };
        if *tag != "ARM" {
            return Err(GateRefusal::InvalidArm("missing ARM tag".into()));
        }
        if *cluster != self.cluster.name() {
            return Err(GateRefusal::InvalidArm(format!(
                "armed for {cluster}, running on {}",
                self.cluster.name()
            )));
        }
        let expiry: u64 = expiry
            .parse()
            .map_err(|_| GateRefusal::InvalidArm("expiry is not a number".into()))?;
        if now_unix >= expiry {
            return Err(GateRefusal::InvalidArm("expired".into()));
        }
        Ok(())
    }

    /// Write an arm file valid for `seconds` (the operator command). Mainnet
    /// is refused outright in a build without `mainnet-live`: an arm file it
    /// could never honour would only suggest otherwise.
    ///
    /// # Errors
    /// I/O, or mainnet in this build.
    pub fn arm(&self, now_unix: u64, seconds: u64) -> std::io::Result<()> {
        if self.cluster == Cluster::Mainnet && !cfg!(feature = "mainnet-live") {
            return Err(std::io::Error::other(
                "mainnet cannot be armed: this build does not include the mainnet-live feature",
            ));
        }
        std::fs::write(
            &self.arm_file,
            format!(
                "ARM {} {}\n",
                self.cluster.name(),
                now_unix.saturating_add(seconds)
            ),
        )
    }

    /// Remove the arm file.
    ///
    /// # Errors
    /// I/O other than absence.
    pub fn disarm(&self) -> std::io::Result<()> {
        match std::fs::remove_file(&self.arm_file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("tool-gate-{}-{name}", std::process::id()))
    }

    #[test]
    fn live_needs_config_cluster_and_an_unexpired_matching_arm() {
        let p = path("devnet");
        let gate = LiveGate::new(true, Cluster::Devnet, &p);
        assert!(matches!(gate.check(100), Err(GateRefusal::NotArmed(_))));
        gate.arm(100, 60).unwrap();
        assert_eq!(gate.check(120), Ok(()));
        assert!(matches!(gate.check(160), Err(GateRefusal::InvalidArm(_))));
        let testnet = LiveGate::new(true, Cluster::Testnet, &p);
        assert!(matches!(
            testnet.check(120),
            Err(GateRefusal::InvalidArm(_))
        ));
        assert_eq!(
            LiveGate::new(false, Cluster::Devnet, &p).check(120),
            Err(GateRefusal::NotAllowedByConfig)
        );
        gate.disarm().unwrap();
        assert!(matches!(gate.check(120), Err(GateRefusal::NotArmed(_))));
    }

    #[test]
    fn mainnet_is_refused_even_when_armed_and_allowed() {
        let p = path("mainnet");
        let gate = LiveGate::new(true, Cluster::from_genesis(MAINNET_GENESIS), &p);
        assert!(gate.arm(0, 1_000).is_err(), "arming mainnet is refused");
        assert!(!p.exists(), "and writes nothing");
        // An arm file written by hand (or left from elsewhere) changes nothing.
        std::fs::write(&p, "ARM mainnet 1000\n").unwrap();
        assert_eq!(gate.check(1), Err(GateRefusal::MainnetDisabled));
        gate.disarm().unwrap();
    }
}
