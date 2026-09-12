//! Wallet graph and clustering. **Reserved: interfaces only** (ADR-025).
//!
//! Deferred because it needs history that only accumulates once ingest runs.
//! Built when copy trading needs to know that five "independent" leaders are
//! one person.

use tool_errors::NotSupported;
use tool_types::{Lamports, Pubkey, Slot};

/// Identifies a cluster of wallets believed to be one actor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ClusterId(pub u64);

/// A funding relationship.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FundingEdge {
    /// Wallet that sent funds.
    pub from: Pubkey,
    /// Wallet that received them.
    pub to: Pubkey,
    /// Amount.
    pub amount: Lamports,
    /// When.
    pub slot: Slot,
}

/// Evidence that two wallets act together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoTradeStats {
    /// Times they traded the same mint in the same slot.
    pub same_slot_trades: u32,
    /// Distinct mints they both traded.
    pub shared_mints: u32,
}

/// Queries the wallet graph.
pub trait WalletGraph {
    /// The cluster a wallet belongs to.
    ///
    /// # Errors
    /// [`NotSupported`] while reserved.
    fn cluster_of(&self, wallet: &Pubkey) -> Result<Option<ClusterId>, NotSupported>;

    /// Who funded this wallet.
    ///
    /// # Errors
    /// [`NotSupported`] while reserved.
    fn funders(&self, wallet: &Pubkey) -> Result<Vec<FundingEdge>, NotSupported>;

    /// Wallets that trade alongside this one.
    ///
    /// # Errors
    /// [`NotSupported`] while reserved.
    fn co_traders(&self, wallet: &Pubkey) -> Result<Vec<(Pubkey, CoTradeStats)>, NotSupported>;
}

/// The reserved implementation. Refuses.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReservedWalletGraph;

const WHY: &str = "reserved; requires trade history that accumulates only once ingest runs";

impl WalletGraph for ReservedWalletGraph {
    fn cluster_of(&self, _wallet: &Pubkey) -> Result<Option<ClusterId>, NotSupported> {
        Err(NotSupported::new("wallet_graph::cluster_of", WHY))
    }

    fn funders(&self, _wallet: &Pubkey) -> Result<Vec<FundingEdge>, NotSupported> {
        Err(NotSupported::new("wallet_graph::funders", WHY))
    }

    fn co_traders(&self, _wallet: &Pubkey) -> Result<Vec<(Pubkey, CoTradeStats)>, NotSupported> {
        Err(NotSupported::new("wallet_graph::co_traders", WHY))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_query_refuses_rather_than_returning_an_empty_graph() {
        let graph = ReservedWalletGraph;
        // An empty Vec would read as "no funders", which is a claim we cannot make.
        assert!(graph.cluster_of(&Pubkey::default()).is_err());
        assert!(graph.funders(&Pubkey::default()).is_err());
        assert!(graph.co_traders(&Pubkey::default()).is_err());
    }
}
