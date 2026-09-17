//! Live routes and chain views over RPC and a Jito block engine.

use tool_rpc::{Commitment, InflightState, JitoClient, RpcError, SignatureStatus, SolanaRpc};
use tool_types::Signature;

use crate::RouteId;
use crate::lifecycle::{ChainView, Router, SignedMember};

/// Submits over RPC and, when configured, a block engine.
pub struct LiveRouter<'a> {
    /// RPC endpoint.
    pub rpc: &'a SolanaRpc,
    /// Block engine, when bundles are enabled.
    pub jito: Option<&'a JitoClient>,
}

impl Router for LiveRouter<'_> {
    fn submit(&self, route: RouteId, members: &[SignedMember]) -> Result<Option<String>, RpcError> {
        match route {
            RouteId::Rpc => {
                // A standalone send carries exactly one transaction; several
                // non-atomic transactions are separate attempts.
                let [member] = members else {
                    return Err(RpcError::Malformed {
                        method: "sendTransaction".to_owned(),
                        reason: format!("{} members on the RPC route; expected 1", members.len()),
                    });
                };
                let signature = self.rpc.send_transaction(&member.bytes)?;
                if signature != member.signature {
                    return Err(RpcError::Malformed {
                        method: "sendTransaction".to_owned(),
                        reason: "node returned a different signature".to_owned(),
                    });
                }
                Ok(None)
            }
            RouteId::JitoBundle => {
                let jito = self.jito.ok_or_else(|| RpcError::Malformed {
                    method: "sendBundle".to_owned(),
                    reason: "no block engine configured".to_owned(),
                })?;
                let bytes: Vec<Vec<u8>> = members.iter().map(|m| m.bytes.clone()).collect();
                jito.send_bundle(&bytes).map(Some)
            }
        }
    }
}

/// Chain truth over RPC (and bundle state over a block engine).
pub struct LiveChain<'a> {
    /// RPC endpoint.
    pub rpc: &'a SolanaRpc,
    /// Block engine, when bundles are enabled.
    pub jito: Option<&'a JitoClient>,
}

impl ChainView for LiveChain<'_> {
    fn block_height(&self, commitment: Commitment) -> Result<u64, RpcError> {
        self.rpc.block_height(commitment)
    }

    fn statuses(&self, signatures: &[Signature]) -> Result<Vec<Option<SignatureStatus>>, RpcError> {
        self.rpc.signature_statuses(signatures)
    }

    fn bundle_state(&self, bundle_id: &str) -> Result<Option<InflightState>, RpcError> {
        let Some(jito) = self.jito else {
            return Ok(None);
        };
        Ok(jito
            .inflight_bundle_statuses(&[bundle_id.to_owned()])?
            .into_iter()
            .next()
            .map(|s| s.state))
    }
}
