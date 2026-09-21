//! Solana JSON-RPC methods the engine uses.

use std::sync::Arc;

use base64::Engine as _;
use serde_json::{Value, json};
use tool_chain_tx::{ChainTransaction, TransactionFailure, rpc as chain_rpc};
use tool_types::{Pubkey, Signature, Slot};

use crate::{RpcError, Transport, call};

/// Commitment levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Commitment {
    /// Processed.
    Processed,
    /// Confirmed.
    Confirmed,
    /// Finalized.
    Finalized,
}

impl Commitment {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Processed => "processed",
            Self::Confirmed => "confirmed",
            Self::Finalized => "finalized",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "processed" => Some(Self::Processed),
            "confirmed" => Some(Self::Confirmed),
            "finalized" => Some(Self::Finalized),
            _ => None,
        }
    }
}

/// A simulation result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Simulation {
    /// Slot simulated at.
    pub slot: Slot,
    /// The failure, if the simulation failed.
    pub failure: Option<TransactionFailure>,
    /// Program logs.
    pub logs: Vec<String>,
    /// Compute units consumed.
    pub units_consumed: Option<u64>,
}

/// A signature's status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureStatus {
    /// Slot it landed in.
    pub slot: Slot,
    /// Confirmation level reached; `None` for statuses older than the
    /// server's commitment window (rooted).
    pub commitment: Option<Commitment>,
    /// The failure, if it landed failed.
    pub failure: Option<TransactionFailure>,
}

/// Account contents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountData {
    /// Owner program.
    pub owner: Pubkey,
    /// Lamports.
    pub lamports: u64,
    /// Data.
    pub data: Vec<u8>,
    /// Executable flag.
    pub executable: bool,
}

/// A Solana JSON-RPC endpoint.
pub struct SolanaRpc {
    transport: Arc<dyn Transport>,
    url: String,
}

/// A token account: (address, mint, amount).
pub type TokenAccount = (Pubkey, Pubkey, u64);

fn u64_of(method: &str, v: &Value, what: &str) -> Result<u64, RpcError> {
    v.as_u64()
        .ok_or_else(|| RpcError::malformed(method, format!("{what} is not a u64")))
}

fn key(method: &str, v: &Value, what: &str) -> Result<Pubkey, RpcError> {
    let text = v
        .as_str()
        .ok_or_else(|| RpcError::malformed(method, format!("{what} is not a string")))?;
    tool_chain_tx::pubkey_from_base58(text)
        .map_err(|e| RpcError::malformed(method, format!("{what}: {e}")))
}

fn failure(method: &str, v: &Value) -> Result<Option<TransactionFailure>, RpcError> {
    chain_rpc::parse_failure(v).map_err(|e| RpcError::malformed(method, e.to_string()))
}

impl SolanaRpc {
    /// An endpoint reached over `transport`.
    #[must_use]
    pub fn new(transport: Arc<dyn Transport>, url: impl Into<String>) -> Self {
        Self {
            transport,
            url: url.into(),
        }
    }

    /// The endpoint URL.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        call(self.transport.as_ref(), &self.url, method, params)
    }

    /// `getLatestBlockhash`: (blockhash, last valid block height, context slot).
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn latest_blockhash(
        &self,
        commitment: Commitment,
    ) -> Result<([u8; 32], u64, Slot), RpcError> {
        const M: &str = "getLatestBlockhash";
        let r = self.call(M, json!([{ "commitment": commitment.as_str() }]))?;
        let value = &r["value"];
        let hash = bs58::decode(value["blockhash"].as_str().unwrap_or_default())
            .into_vec()
            .ok()
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
            .ok_or_else(|| RpcError::malformed(M, "blockhash is not 32 base58 bytes"))?;
        Ok((
            hash,
            u64_of(M, &value["lastValidBlockHeight"], "lastValidBlockHeight")?,
            Slot(u64_of(M, &r["context"]["slot"], "context.slot")?),
        ))
    }

    /// `getBlockHeight`.
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn block_height(&self, commitment: Commitment) -> Result<u64, RpcError> {
        const M: &str = "getBlockHeight";
        u64_of(
            M,
            &self.call(M, json!([{ "commitment": commitment.as_str() }]))?,
            "block height",
        )
    }

    /// `simulateTransaction` of exact signed or unsigned bytes. Signature
    /// verification is off (so unsigned drafts can be validated) and the
    /// blockhash is not replaced (so what is simulated is what will be sent).
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn simulate(&self, bytes: &[u8], commitment: Commitment) -> Result<Simulation, RpcError> {
        const M: &str = "simulateTransaction";
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let r = self.call(
            M,
            json!([encoded, {
                "encoding": "base64",
                "sigVerify": false,
                "replaceRecentBlockhash": false,
                "commitment": commitment.as_str(),
            }]),
        )?;
        let value = &r["value"];
        Ok(Simulation {
            slot: Slot(u64_of(M, &r["context"]["slot"], "context.slot")?),
            failure: failure(M, &value["err"])?,
            logs: value["logs"]
                .as_array()
                .map(|l| {
                    l.iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
            units_consumed: value["unitsConsumed"].as_u64(),
        })
    }

    /// `sendTransaction` with preflight skipped and RPC retries disabled: the
    /// lifecycle owns rebroadcasting, with identical bytes.
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn send_transaction(&self, bytes: &[u8]) -> Result<Signature, RpcError> {
        const M: &str = "sendTransaction";
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let r = self.call(
            M,
            json!([encoded, { "encoding": "base64", "skipPreflight": true, "maxRetries": 0 }]),
        )?;
        let text = r
            .as_str()
            .ok_or_else(|| RpcError::malformed(M, "result is not a signature"))?;
        tool_chain_tx::signature_from_base58(text)
            .map_err(|e| RpcError::malformed(M, e.to_string()))
    }

    /// `getSignatureStatuses`, searching history so a restart can find old
    /// attempts.
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn signature_statuses(
        &self,
        signatures: &[Signature],
    ) -> Result<Vec<Option<SignatureStatus>>, RpcError> {
        const M: &str = "getSignatureStatuses";
        let sigs: Vec<String> = signatures
            .iter()
            .map(tool_chain_tx::signature_to_base58)
            .collect();
        let r = self.call(M, json!([sigs, { "searchTransactionHistory": true }]))?;
        let list = r["value"]
            .as_array()
            .ok_or_else(|| RpcError::malformed(M, "value is not an array"))?;
        if list.len() != signatures.len() {
            return Err(RpcError::malformed(M, "status count differs from request"));
        }
        list.iter()
            .map(|s| {
                if s.is_null() {
                    return Ok(None);
                }
                Ok(Some(SignatureStatus {
                    slot: Slot(u64_of(M, &s["slot"], "slot")?),
                    commitment: s["confirmationStatus"].as_str().and_then(Commitment::parse),
                    failure: failure(M, &s["err"])?,
                }))
            })
            .collect()
    }

    /// `getTransaction` (base64, v1-capable) converted to the normalized
    /// transaction; `None` if the node does not have it.
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn transaction(
        &self,
        signature: &Signature,
        commitment: Commitment,
    ) -> Result<Option<ChainTransaction>, RpcError> {
        const M: &str = "getTransaction";
        let sig = tool_chain_tx::signature_to_base58(signature);
        let r = self.call(
            M,
            json!([sig, {
                "encoding": "base64",
                "commitment": commitment.as_str(),
                "maxSupportedTransactionVersion": 1,
            }]),
        )?;
        if r.is_null() {
            return Ok(None);
        }
        chain_rpc::from_get_transaction(&sig, &r)
            .map(Some)
            .map_err(|e| RpcError::malformed(M, e.to_string()))
    }

    /// `getMultipleAccounts` (at most 100 keys): the context slot and each
    /// account, `None` where it does not exist.
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn multiple_accounts(
        &self,
        keys: &[Pubkey],
        commitment: Commitment,
    ) -> Result<(Slot, Vec<Option<AccountData>>), RpcError> {
        const M: &str = "getMultipleAccounts";
        if keys.len() > 100 {
            return Err(RpcError::malformed(M, "more than 100 keys requested"));
        }
        let list: Vec<String> = keys.iter().map(tool_chain_tx::pubkey_to_base58).collect();
        let r = self.call(
            M,
            json!([list, { "encoding": "base64", "commitment": commitment.as_str() }]),
        )?;
        let values = r["value"]
            .as_array()
            .ok_or_else(|| RpcError::malformed(M, "value is not an array"))?;
        if values.len() != keys.len() {
            return Err(RpcError::malformed(M, "account count differs from request"));
        }
        let accounts = values
            .iter()
            .map(|a| {
                if a.is_null() {
                    return Ok(None);
                }
                let data = base64::engine::general_purpose::STANDARD
                    .decode(a["data"][0].as_str().unwrap_or_default())
                    .map_err(|_| RpcError::malformed(M, "account data is not base64"))?;
                Ok(Some(AccountData {
                    owner: key(M, &a["owner"], "owner")?,
                    lamports: u64_of(M, &a["lamports"], "lamports")?,
                    data,
                    executable: a["executable"].as_bool().unwrap_or(false),
                }))
            })
            .collect::<Result<Vec<_>, RpcError>>()?;
        Ok((
            Slot(u64_of(M, &r["context"]["slot"], "context.slot")?),
            accounts,
        ))
    }

    /// `getBalance`.
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn balance(&self, key: &Pubkey, commitment: Commitment) -> Result<u64, RpcError> {
        self.balance_at(key, commitment)
            .map(|(lamports, _)| lamports)
    }

    /// `getBalance` with the context slot the balance reflects.
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn balance_at(
        &self,
        key: &Pubkey,
        commitment: Commitment,
    ) -> Result<(u64, Slot), RpcError> {
        const M: &str = "getBalance";
        let r = self.call(
            M,
            json!([tool_chain_tx::pubkey_to_base58(key), { "commitment": commitment.as_str() }]),
        )?;
        Ok((
            u64_of(M, &r["value"], "value")?,
            Slot(u64_of(M, &r["context"]["slot"], "context.slot")?),
        ))
    }

    /// `getMinimumBalanceForRentExemption`.
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn minimum_balance_for_rent_exemption(&self, data_len: usize) -> Result<u64, RpcError> {
        const M: &str = "getMinimumBalanceForRentExemption";
        u64_of(M, &self.call(M, json!([data_len]))?, "result")
    }

    /// `getRecentPrioritizationFees` for accounts: (slot, micro-lamport
    /// price) pairs as the node reports them. Converting to lamports is the
    /// format layer's job.
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn recent_prioritization_fees(
        &self,
        accounts: &[Pubkey],
    ) -> Result<Vec<(Slot, u64)>, RpcError> {
        const M: &str = "getRecentPrioritizationFees";
        let list: Vec<String> = accounts
            .iter()
            .map(tool_chain_tx::pubkey_to_base58)
            .collect();
        let r = self.call(M, json!([list]))?;
        r.as_array()
            .ok_or_else(|| RpcError::malformed(M, "result is not an array"))?
            .iter()
            .map(|e| {
                Ok((
                    Slot(u64_of(M, &e["slot"], "slot")?),
                    u64_of(M, &e["prioritizationFee"], "prioritizationFee")?,
                ))
            })
            .collect()
    }

    /// `requestAirdrop` — devnet and testnet only; mainnet refuses it.
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn request_airdrop(&self, to: &Pubkey, lamports: u64) -> Result<Signature, RpcError> {
        const M: &str = "requestAirdrop";
        let r = self.call(M, json!([tool_chain_tx::pubkey_to_base58(to), lamports]))?;
        let text = r
            .as_str()
            .ok_or_else(|| RpcError::malformed(M, "result is not a signature"))?;
        tool_chain_tx::signature_from_base58(text)
            .map_err(|e| RpcError::malformed(M, e.to_string()))
    }

    /// `getSignaturesForAddress`: newest first, at most `limit` (≤ 1000).
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn signatures_for_address(
        &self,
        address: &Pubkey,
        limit: usize,
        commitment: Commitment,
    ) -> Result<Vec<(Signature, Slot, bool)>, RpcError> {
        self.signatures_for_address_before(address, None, limit, commitment)
    }

    /// One page of an address's history, newest first, strictly older than
    /// `before` when given: `(signature, slot, succeeded)`.
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn signatures_for_address_before(
        &self,
        address: &Pubkey,
        before: Option<&Signature>,
        limit: usize,
        commitment: Commitment,
    ) -> Result<Vec<(Signature, Slot, bool)>, RpcError> {
        const M: &str = "getSignaturesForAddress";
        let mut params = json!({ "limit": limit.min(1_000), "commitment": commitment.as_str() });
        if let Some(before) = before {
            params["before"] = json!(tool_chain_tx::signature_to_base58(before));
        }
        let r = self.call(M, json!([tool_chain_tx::pubkey_to_base58(address), params]))?;
        r.as_array()
            .ok_or_else(|| RpcError::malformed(M, "result is not an array"))?
            .iter()
            .map(|e| {
                let sig = tool_chain_tx::signature_from_base58(
                    e["signature"].as_str().unwrap_or_default(),
                )
                .map_err(|err| RpcError::malformed(M, err.to_string()))?;
                Ok((
                    sig,
                    Slot(u64_of(M, &e["slot"], "slot")?),
                    e["err"].is_null(),
                ))
            })
            .collect()
    }

    /// Token accounts owned by `owner` under `program`: (account, mint,
    /// amount), decoded from base64 account data.
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn token_accounts_by_owner(
        &self,
        owner: &Pubkey,
        program: &Pubkey,
        commitment: Commitment,
    ) -> Result<(Slot, Vec<TokenAccount>), RpcError> {
        const M: &str = "getTokenAccountsByOwner";
        let r = self.call(
            M,
            json!([
                tool_chain_tx::pubkey_to_base58(owner),
                { "programId": tool_chain_tx::pubkey_to_base58(program) },
                { "encoding": "base64", "commitment": commitment.as_str() }
            ]),
        )?;
        let accounts = r["value"]
            .as_array()
            .ok_or_else(|| RpcError::malformed(M, "value is not an array"))?
            .iter()
            .map(|e| {
                let data = base64::engine::general_purpose::STANDARD
                    .decode(e["account"]["data"][0].as_str().unwrap_or_default())
                    .map_err(|_| RpcError::malformed(M, "account data is not base64"))?;
                if data.len() < 72 {
                    return Err(RpcError::malformed(
                        M,
                        "token account shorter than 72 bytes",
                    ));
                }
                let mint = Pubkey::new(data[0..32].try_into().unwrap_or([0; 32]));
                let amount = u64::from_le_bytes(data[64..72].try_into().unwrap_or([0; 8]));
                Ok((key(M, &e["pubkey"], "pubkey")?, mint, amount))
            })
            .collect::<Result<Vec<_>, RpcError>>()?;
        Ok((
            Slot(u64_of(M, &r["context"]["slot"], "context.slot")?),
            accounts,
        ))
    }

    /// `getGenesisHash`, used to refuse talking to the wrong cluster.
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn genesis_hash(&self) -> Result<String, RpcError> {
        const M: &str = "getGenesisHash";
        self.call(M, json!([]))?
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| RpcError::malformed(M, "result is not a string"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scripted::Scripted;

    fn rpc(responses: Vec<Result<Value, RpcError>>) -> (SolanaRpc, Arc<Scripted>) {
        let t = Arc::new(Scripted::new(responses));
        (SolanaRpc::new(t.clone(), "http://node"), t)
    }

    #[test]
    fn send_transaction_skips_preflight_and_disables_node_retries() {
        let sig = tool_chain_tx::signature_to_base58(&Signature::new([7; 64]));
        let (rpc, t) = rpc(vec![Ok(json!({"result": sig}))]);
        assert_eq!(
            rpc.send_transaction(&[1, 2, 3]).unwrap(),
            Signature::new([7; 64])
        );
        let (_, body) = &t.requests.lock().unwrap()[0];
        assert_eq!(body["params"][1]["skipPreflight"], true);
        assert_eq!(body["params"][1]["maxRetries"], 0);
        assert_eq!(body["params"][0], "AQID");
    }

    #[test]
    fn rpc_errors_and_throttling_are_typed() {
        let (rpc, _) = rpc(vec![
            Ok(json!({"error": {"code": -32002, "message": "Transaction simulation failed"}})),
            Ok(json!({"error": {"code": 429, "message": "Too many requests"}})),
        ]);
        assert!(matches!(
            rpc.block_height(Commitment::Confirmed),
            Err(RpcError::Rpc { code: -32002, .. })
        ));
        assert!(matches!(
            rpc.block_height(Commitment::Confirmed),
            Err(RpcError::RateLimited { .. })
        ));
    }

    #[test]
    fn statuses_parse_failures_and_unknown_signatures() {
        let (rpc, _) = rpc(vec![Ok(
            json!({"result": {"context": {"slot": 5}, "value": [
                null,
                {"slot": 9, "confirmations": null, "err": {"InstructionError": [1, {"Custom": 6002}]}, "confirmationStatus": "finalized"},
            ]}}),
        )]);
        let statuses = rpc
            .signature_statuses(&[Signature::new([1; 64]), Signature::new([2; 64])])
            .unwrap();
        assert_eq!(statuses[0], None);
        let landed = statuses[1].clone().unwrap();
        assert_eq!(landed.commitment, Some(Commitment::Finalized));
        assert!(matches!(
            landed.failure,
            Some(TransactionFailure::Instruction { index: 1, .. })
        ));
    }

    #[test]
    fn a_short_status_list_is_malformed_not_silently_misaligned() {
        let (rpc, _) = rpc(vec![Ok(
            json!({"result": {"context": {"slot": 5}, "value": [null]}}),
        )]);
        assert!(matches!(
            rpc.signature_statuses(&[Signature::new([1; 64]), Signature::new([2; 64])]),
            Err(RpcError::Malformed { .. })
        ));
    }

    #[test]
    fn simulation_reads_failure_logs_and_units() {
        let (rpc, _) = rpc(vec![Ok(
            json!({"result": {"context": {"slot": 77}, "value": {
            "err": {"InstructionError": [0, "InsufficientFunds"]}, "logs": ["a", "b"], "unitsConsumed": 1234}}}),
        )]);
        let sim = rpc.simulate(&[0], Commitment::Processed).unwrap();
        assert_eq!(sim.slot, Slot(77));
        assert_eq!(sim.units_consumed, Some(1234));
        assert_eq!(sim.logs, vec!["a", "b"]);
        assert!(sim.failure.is_some());
    }
}
