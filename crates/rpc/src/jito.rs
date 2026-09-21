//! Jito block-engine JSON-RPC.
//!
//! Methods and shapes follow Jito's low-latency transaction send API:
//! `sendBundle`, `getBundleStatuses`, `getInflightBundleStatuses` and
//! `getTipAccounts` on `/api/v1/bundles`, and the public tip-floor endpoint.
//! Bundles are at most five transactions and commit atomically: either every
//! transaction lands in order, or none does.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::json;
use tool_types::{Pubkey, Signature, Slot};

use crate::solana::Commitment;
use crate::{RpcError, Transport, call, sol_to_lamports};

/// Maximum transactions in one bundle.
pub const MAX_BUNDLE_TRANSACTIONS: usize = 5;

/// A landed bundle, from `getBundleStatuses`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleStatus {
    /// Bundle id.
    pub bundle_id: String,
    /// Its transactions, in bundle order.
    pub transactions: Vec<Signature>,
    /// Slot it landed in.
    pub slot: Slot,
    /// Confirmation reached.
    pub commitment: Option<Commitment>,
    /// Whether the bundle reported an error.
    pub errored: bool,
}

/// In-flight state, from `getInflightBundleStatuses`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InflightState {
    /// Not found, or not accepted by the auction.
    Invalid,
    /// Waiting for an auction.
    Pending,
    /// Every leader's auction for it failed or it expired.
    Failed,
    /// Landed.
    Landed,
}

/// An in-flight status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InflightStatus {
    /// Bundle id.
    pub bundle_id: String,
    /// State.
    pub state: InflightState,
    /// Landed slot, when landed.
    pub landed_slot: Option<Slot>,
}

/// Recent landed-tip percentiles, in lamports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TipFloor {
    /// 25th percentile.
    pub p25: u64,
    /// 50th percentile.
    pub p50: u64,
    /// 75th percentile.
    pub p75: u64,
    /// 95th percentile.
    pub p95: u64,
    /// 99th percentile.
    pub p99: u64,
}

/// The block engine's documented default limit: one request per second per
/// region. Submissions are paced to it locally, before the network.
pub const DEFAULT_SEND_INTERVAL: Duration = Duration::from_secs(1);

/// A block-engine endpoint (e.g. `https://mainnet.block-engine.jito.wtf`).
pub struct JitoClient {
    transport: Arc<dyn Transport>,
    base: String,
    tip_floor_url: String,
    send_interval: Duration,
    last_send: Mutex<Option<Instant>>,
}

impl JitoClient {
    /// A client for a block engine, with the tip-floor URL to use, paced to
    /// [`DEFAULT_SEND_INTERVAL`].
    #[must_use]
    pub fn new(
        transport: Arc<dyn Transport>,
        base: impl Into<String>,
        tip_floor_url: impl Into<String>,
    ) -> Self {
        Self {
            transport,
            base: base.into(),
            tip_floor_url: tip_floor_url.into(),
            send_interval: DEFAULT_SEND_INTERVAL,
            last_send: Mutex::new(None),
        }
    }

    /// The same client with another minimum interval between `sendBundle`
    /// calls (an authenticated key may be allowed more).
    #[must_use]
    pub fn with_send_interval(mut self, interval: Duration) -> Self {
        self.send_interval = interval;
        self
    }

    /// Take the send slot, or refuse locally when the last send was too
    /// recent. A refusal is a `RateLimited` error that never reached the
    /// network; the caller keeps the identical bytes for the next attempt.
    fn pace(&self, method: &str) -> Result<(), RpcError> {
        let mut last = self
            .last_send
            .lock()
            .map_err(|_| RpcError::malformed(method, "pacing lock poisoned"))?;
        let now = Instant::now();
        if let Some(t) = *last
            && now.duration_since(t) < self.send_interval
        {
            return Err(RpcError::RateLimited {
                method: format!(
                    "{method} (paced locally to one per {:?})",
                    self.send_interval
                ),
            });
        }
        *last = Some(now);
        Ok(())
    }

    fn bundles_url(&self) -> String {
        format!("{}/api/v1/bundles", self.base.trim_end_matches('/'))
    }

    /// `getTipAccounts`.
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn tip_accounts(&self) -> Result<Vec<Pubkey>, RpcError> {
        const M: &str = "getTipAccounts";
        let r = call(self.transport.as_ref(), &self.bundles_url(), M, json!([]))?;
        let list = r
            .as_array()
            .ok_or_else(|| RpcError::malformed(M, "result is not an array"))?;
        if list.is_empty() {
            return Err(RpcError::malformed(M, "no tip accounts"));
        }
        list.iter()
            .map(|k| {
                let text = k
                    .as_str()
                    .ok_or_else(|| RpcError::malformed(M, "tip account is not a string"))?;
                tool_chain_tx::pubkey_from_base58(text)
                    .map_err(|e| RpcError::malformed(M, e.to_string()))
            })
            .collect()
    }

    /// `sendBundle` of exact signed transactions, in order. Returns the
    /// bundle id.
    ///
    /// # Errors
    /// [`RpcError`]; an empty or oversized bundle is refused before sending.
    pub fn send_bundle(&self, transactions: &[Vec<u8>]) -> Result<String, RpcError> {
        const M: &str = "sendBundle";
        if transactions.is_empty() || transactions.len() > MAX_BUNDLE_TRANSACTIONS {
            return Err(RpcError::malformed(M, "a bundle holds 1 to 5 transactions"));
        }
        self.pace(M)?;
        let encoded: Vec<String> = transactions
            .iter()
            .map(|t| base64::engine::general_purpose::STANDARD.encode(t))
            .collect();
        let r = call(
            self.transport.as_ref(),
            &self.bundles_url(),
            M,
            json!([encoded, { "encoding": "base64" }]),
        )?;
        r.as_str()
            .map(str::to_owned)
            .ok_or_else(|| RpcError::malformed(M, "result is not a bundle id"))
    }

    /// `getBundleStatuses`: `None` for bundles the engine has not seen land.
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn bundle_statuses(&self, ids: &[String]) -> Result<Vec<Option<BundleStatus>>, RpcError> {
        const M: &str = "getBundleStatuses";
        let r = call(
            self.transport.as_ref(),
            &self.bundles_url(),
            M,
            json!([ids]),
        )?;
        let values = r["value"]
            .as_array()
            .ok_or_else(|| RpcError::malformed(M, "value is not an array"))?;
        let mut out: Vec<Option<BundleStatus>> = vec![None; ids.len()];
        for v in values.iter().filter(|v| !v.is_null()) {
            let id = v["bundle_id"]
                .as_str()
                .ok_or_else(|| RpcError::malformed(M, "bundle_id missing"))?;
            let Some(at) = ids.iter().position(|i| i == id) else {
                return Err(RpcError::malformed(
                    M,
                    "status for a bundle that was not requested",
                ));
            };
            let transactions = v["transactions"]
                .as_array()
                .ok_or_else(|| RpcError::malformed(M, "transactions missing"))?
                .iter()
                .map(|s| {
                    tool_chain_tx::signature_from_base58(s.as_str().unwrap_or_default())
                        .map_err(|e| RpcError::malformed(M, e.to_string()))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let commitment = match v["confirmation_status"].as_str() {
                Some("processed") => Some(Commitment::Processed),
                Some("confirmed") => Some(Commitment::Confirmed),
                Some("finalized") => Some(Commitment::Finalized),
                _ => None,
            };
            out[at] = Some(BundleStatus {
                bundle_id: id.to_owned(),
                transactions,
                slot: Slot(
                    v["slot"]
                        .as_u64()
                        .ok_or_else(|| RpcError::malformed(M, "slot missing"))?,
                ),
                commitment,
                // `err` is `{"Ok": null}` on success.
                errored: !(v["err"].is_null() || v["err"].get("Ok").is_some()),
            });
        }
        Ok(out)
    }

    /// `getInflightBundleStatuses` (a five-minute look-back on the engine).
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn inflight_bundle_statuses(
        &self,
        ids: &[String],
    ) -> Result<Vec<InflightStatus>, RpcError> {
        const M: &str = "getInflightBundleStatuses";
        let r = call(
            self.transport.as_ref(),
            &self.bundles_url(),
            M,
            json!([ids]),
        )?;
        let values = r["value"]
            .as_array()
            .ok_or_else(|| RpcError::malformed(M, "value is not an array"))?;
        values
            .iter()
            .map(|v| {
                let state = match v["status"].as_str() {
                    Some("Invalid") => InflightState::Invalid,
                    Some("Pending") => InflightState::Pending,
                    Some("Failed") => InflightState::Failed,
                    Some("Landed") => InflightState::Landed,
                    other => {
                        return Err(RpcError::malformed(M, format!("unknown status {other:?}")));
                    }
                };
                Ok(InflightStatus {
                    bundle_id: v["bundle_id"].as_str().unwrap_or_default().to_owned(),
                    state,
                    landed_slot: v["landed_slot"].as_u64().map(Slot),
                })
            })
            .collect()
    }

    /// The most recent tip floor.
    ///
    /// # Errors
    /// [`RpcError`].
    pub fn tip_floor(&self) -> Result<TipFloor, RpcError> {
        const M: &str = "tip_floor";
        let doc = self.transport.get(&self.tip_floor_url, M)?;
        let latest = doc
            .as_array()
            .and_then(|a| a.first())
            .ok_or_else(|| RpcError::malformed(M, "empty tip floor"))?;
        let field = |name: &str| -> Result<u64, RpcError> {
            latest[name]
                .as_number()
                .and_then(sol_to_lamports)
                .ok_or_else(|| RpcError::malformed(M, format!("{name} is not a SOL amount")))
        };
        Ok(TipFloor {
            p25: field("landed_tips_25th_percentile")?,
            p50: field("landed_tips_50th_percentile")?,
            p75: field("landed_tips_75th_percentile")?,
            p95: field("landed_tips_95th_percentile")?,
            p99: field("landed_tips_99th_percentile")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scripted::Scripted;
    use serde_json::Value;

    fn client(responses: Vec<Result<Value, RpcError>>) -> (JitoClient, Arc<Scripted>) {
        let t = Arc::new(Scripted::new(responses));
        (
            JitoClient::new(t.clone(), "https://engine/", "https://floor"),
            t,
        )
    }

    #[test]
    fn sends_are_paced_locally_to_the_block_engines_rate() {
        let (c, t) = client(vec![Ok(json!({"result": "a"})), Ok(json!({"result": "b"}))]);
        assert_eq!(c.send_bundle(&[vec![1]]).unwrap(), "a");
        assert!(matches!(
            c.send_bundle(&[vec![2]]),
            Err(RpcError::RateLimited { .. })
        ));
        assert_eq!(
            t.requests.lock().unwrap().len(),
            1,
            "the paced call never reached the network"
        );
        let c = c.with_send_interval(Duration::ZERO);
        assert_eq!(c.send_bundle(&[vec![3]]).unwrap(), "b");
    }
    #[test]
    fn bundles_are_bounded_before_anything_is_sent() {
        let (c, t) = client(vec![]);
        assert!(c.send_bundle(&[]).is_err());
        assert!(c.send_bundle(&vec![vec![1]; 6]).is_err());
        assert!(t.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn send_bundle_posts_base64_in_order_to_the_bundles_path() {
        let (c, t) = client(vec![Ok(json!({"result": "abc123"}))]);
        assert_eq!(c.send_bundle(&[vec![1, 2, 3], vec![4]]).unwrap(), "abc123");
        let (url, body) = &t.requests.lock().unwrap()[0];
        assert_eq!(url, "https://engine/api/v1/bundles");
        assert_eq!(body["params"][0], json!(["AQID", "BA=="]));
        assert_eq!(body["params"][1]["encoding"], "base64");
    }

    #[test]
    fn statuses_align_to_requested_ids_and_read_errors() {
        let sig = tool_chain_tx::signature_to_base58(&Signature::new([3; 64]));
        let (c, _) = client(vec![Ok(
            json!({"result": {"context": {"slot": 1}, "value": [
                {"bundle_id": "b", "transactions": [sig], "slot": 42, "confirmation_status": "confirmed", "err": {"Ok": null}},
            ]}}),
        )]);
        let s = c.bundle_statuses(&["a".into(), "b".into()]).unwrap();
        assert_eq!(s[0], None);
        let landed = s[1].clone().unwrap();
        assert_eq!(
            (landed.slot, landed.errored, landed.commitment),
            (Slot(42), false, Some(Commitment::Confirmed))
        );
    }

    #[test]
    fn inflight_states_and_unknown_states() {
        let (c, _) = client(vec![
            Ok(json!({"result": {"context": {"slot": 1}, "value": [
                {"bundle_id": "a", "status": "Landed", "landed_slot": 9},
                {"bundle_id": "b", "status": "Failed", "landed_slot": null},
            ]}})),
            Ok(
                json!({"result": {"context": {"slot": 1}, "value": [{"bundle_id": "a", "status": "Weird"}]}}),
            ),
        ]);
        let s = c
            .inflight_bundle_statuses(&["a".into(), "b".into()])
            .unwrap();
        assert_eq!(s[0].state, InflightState::Landed);
        assert_eq!(s[0].landed_slot, Some(Slot(9)));
        assert_eq!(s[1].state, InflightState::Failed);
        assert!(c.inflight_bundle_statuses(&["a".into()]).is_err());
    }

    #[test]
    fn tip_floor_reads_exponent_notation_exactly() {
        let (c, _) = client(vec![Ok(json!([{
            "time": "2026-09-17T00:00:00Z",
            "landed_tips_25th_percentile": 6e-06,
            "landed_tips_50th_percentile": 1.0e-05,
            "landed_tips_75th_percentile": 3.6e-05,
            "landed_tips_95th_percentile": 0.001,
            "landed_tips_99th_percentile": 0.0125,
        }]))]);
        assert_eq!(
            c.tip_floor().unwrap(),
            TipFloor {
                p25: 6_000,
                p50: 10_000,
                p75: 36_000,
                p95: 1_000_000,
                p99: 12_500_000
            }
        );
    }
}
