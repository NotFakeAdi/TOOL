//! The engine's cluster over JSON-RPC (and a Jito block engine when bundles
//! are enabled).

use std::collections::BTreeMap;

use tool_adapters::keys;
use tool_chain_tx::ChainTransaction;
use tool_execution::RouteId;
use tool_execution::lifecycle::{ChainView, Router, SignedMember};
use tool_execution::route::{LiveChain, LiveRouter};
use tool_ledger::Holdings;
use tool_rpc::solana::{Commitment, Simulation};
use tool_rpc::{InflightState, JitoClient, RpcError, SignatureStatus, SolanaRpc};
use tool_types::{Pubkey, Signature, Slot};

use crate::engine::Cluster;

/// RPC-backed cluster.
pub struct RpcCluster {
    /// JSON-RPC.
    pub rpc: SolanaRpc,
    /// Block engine.
    pub jito: Option<JitoClient>,
}

impl ChainView for RpcCluster {
    fn block_height(&self, commitment: Commitment) -> Result<u64, RpcError> {
        LiveChain {
            rpc: &self.rpc,
            jito: self.jito.as_ref(),
        }
        .block_height(commitment)
    }

    fn statuses(&self, signatures: &[Signature]) -> Result<Vec<Option<SignatureStatus>>, RpcError> {
        LiveChain {
            rpc: &self.rpc,
            jito: self.jito.as_ref(),
        }
        .statuses(signatures)
    }

    fn bundle_state(&self, bundle_id: &str) -> Result<Option<InflightState>, RpcError> {
        LiveChain {
            rpc: &self.rpc,
            jito: self.jito.as_ref(),
        }
        .bundle_state(bundle_id)
    }
}

impl Router for RpcCluster {
    fn submit(&self, route: RouteId, members: &[SignedMember]) -> Result<Option<String>, RpcError> {
        LiveRouter {
            rpc: &self.rpc,
            jito: self.jito.as_ref(),
        }
        .submit(route, members)
    }
}

impl Cluster for RpcCluster {
    fn latest_blockhash(&self) -> Result<([u8; 32], u64), RpcError> {
        self.rpc
            .latest_blockhash(Commitment::Confirmed)
            .map(|(h, last, _)| (h, last))
    }

    fn block_height(&self) -> Result<u64, RpcError> {
        self.rpc.block_height(Commitment::Confirmed)
    }

    fn simulate(&self, bytes: &[u8]) -> Result<Simulation, RpcError> {
        self.rpc.simulate(bytes, Commitment::Confirmed)
    }

    fn transaction(&self, signature: &Signature) -> Result<Option<ChainTransaction>, RpcError> {
        self.rpc.transaction(signature, Commitment::Confirmed)
    }

    fn holdings(&self, wallet: &Pubkey) -> Result<Holdings, RpcError> {
        self.holdings_at(wallet).map(|(h, _)| h)
    }

    fn holdings_at(&self, wallet: &Pubkey) -> Result<(Holdings, Option<Slot>), RpcError> {
        let (sol, sol_slot) = self.rpc.balance_at(wallet, Commitment::Confirmed)?;
        let mut read_at = sol_slot;
        let mut tokens: BTreeMap<Pubkey, i128> = BTreeMap::new();
        for program in [keys::TOKEN_PROGRAM, keys::TOKEN_2022_PROGRAM] {
            let (slot, accounts) =
                self.rpc
                    .token_accounts_by_owner(wallet, &program, Commitment::Confirmed)?;
            // Every read covers at least the earliest context slot.
            read_at = read_at.min(slot);
            for (_, mint, amount) in accounts {
                if amount > 0 {
                    *tokens.entry(mint).or_default() += i128::from(amount);
                }
            }
        }
        // The ledger counts wrapped SOL as a token; a wrapped-SOL account's
        // lamports beyond its amount are rent, included in no balance here.
        Ok((
            Holdings {
                sol: i128::from(sol),
                tokens,
            },
            Some(read_at),
        ))
    }

    fn chain(&self) -> &dyn ChainView {
        self
    }

    fn router(&self) -> &dyn Router {
        self
    }
}
