//! Journal payloads for attempts, and restart recovery.
//!
//! Restart never re-decides; it re-tracks (05-tx-lifecycle.md §7). From the
//! journal alone this module rebuilds every signed, non-terminal attempt with
//! its exact bytes and last valid block height, and lists the attempts that
//! were planned but never signed — those can never have reached the network
//! (the signed record precedes every submission), so they are closed as
//! abandoned rather than resumed.

use base64::Engine as _;
use serde_json::{Value, json};
use thiserror::Error;
use tool_chain_tx::TransactionFailure;
use tool_journal::{JournalRecord, RecordKind};
use tool_types::{IntentId, Signature, Slot};

use crate::RouteId;
use crate::lifecycle::{Outcome, SignedMember, TrackedAttempt};

/// A payload that does not have the documented shape.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[error("journal payload for intent {intent} attempt {attempt} ({kind:?}) is malformed: {reason}")]
pub struct PayloadError {
    /// Intent.
    pub intent: String,
    /// Attempt.
    pub attempt: u32,
    /// Record kind.
    pub kind: RecordKind,
    /// What was wrong.
    pub reason: &'static str,
}

const fn route_name(route: RouteId) -> &'static str {
    match route {
        RouteId::Rpc => "rpc",
        RouteId::JitoBundle => "jito_bundle",
    }
}

fn route_of(name: &str) -> Option<RouteId> {
    match name {
        "rpc" => Some(RouteId::Rpc),
        "jito_bundle" => Some(RouteId::JitoBundle),
        _ => None,
    }
}

/// `Planned` payload: the route, validity bound and policy ids recorded
/// before signing.
#[must_use]
pub fn planned(
    route: RouteId,
    last_valid_block_height: u64,
    policy_ids: &[&str],
    summary: Value,
) -> Vec<u8> {
    json!({
        "route": route_name(route),
        "last_valid_block_height": last_valid_block_height,
        "policies": policy_ids,
        "summary": summary,
    })
    .to_string()
    .into_bytes()
}

/// `Signed` payload: every member's signature and exact bytes.
#[must_use]
pub fn signed(members: &[SignedMember]) -> Vec<u8> {
    json!({
        "members": members.iter().map(|m| json!({
            "signature": tool_chain_tx::signature_to_base58(&m.signature),
            "bytes": base64::engine::general_purpose::STANDARD.encode(&m.bytes),
        })).collect::<Vec<_>>(),
    })
    .to_string()
    .into_bytes()
}

/// `Submitted` payload: bundle id or error text.
#[must_use]
pub fn submitted(bundle_id: Option<&str>, error: Option<&str>) -> Vec<u8> {
    json!({ "bundle_id": bundle_id, "error": error })
        .to_string()
        .into_bytes()
}

/// `Terminal` payload.
#[must_use]
pub fn terminal(outcome: &TerminalRecord) -> Vec<u8> {
    let value = match outcome {
        TerminalRecord::Outcome(Outcome::LandedOk { slot }) => {
            json!({"outcome": "landed_ok", "slot": slot.0})
        }
        TerminalRecord::Outcome(Outcome::LandedFailed {
            slot,
            member,
            failure,
        }) => {
            json!({"outcome": "landed_failed", "slot": slot.0, "member": member, "failure": format!("{failure:?}")})
        }
        TerminalRecord::Outcome(Outcome::Expired) => json!({"outcome": "expired"}),
        TerminalRecord::Rejected(reason) => json!({"outcome": "rejected", "reason": reason}),
        TerminalRecord::AbandonedBeforeSigning => json!({"outcome": "abandoned_before_signing"}),
        TerminalRecord::PaperComplete => json!({"outcome": "paper_complete"}),
        TerminalRecord::Simulated { ok, detail } => {
            json!({"outcome": "simulated", "ok": ok, "detail": detail})
        }
    };
    value.to_string().into_bytes()
}

/// What a terminal record says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalRecord {
    /// A chain outcome.
    Outcome(Outcome),
    /// Refused before signing (risk, signer policy, simulation).
    Rejected(String),
    /// Planned, never signed, found at restart.
    AbandonedBeforeSigning,
    /// Paper mode: stopped before submission by design.
    PaperComplete,
    /// Simulate mode: simulated against the cluster, never signed.
    Simulated {
        /// Whether the simulation succeeded.
        ok: bool,
        /// Failure or consumption summary.
        detail: String,
    },
}

/// The result of recovery.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Recovered {
    /// Signed, non-terminal attempts to resume tracking.
    pub resume: Vec<TrackedAttempt>,
    /// Planned, unsigned, non-terminal attempts to close as abandoned.
    pub abandon: Vec<(IntentId, u32)>,
    /// Terminal attempts that landed, with their signed members: the caller
    /// settles any whose settlement the ledger does not hold (a crash between
    /// the terminal record and settlement).
    pub landed: Vec<(TrackedAttempt, Outcome)>,
}

fn err(r: &JournalRecord, reason: &'static str) -> PayloadError {
    PayloadError {
        intent: r.intent_id.to_hex(),
        attempt: r.attempt,
        kind: r.kind,
        reason,
    }
}

/// Rebuild open attempts from journal records (in file order).
///
/// # Errors
/// [`PayloadError`] for a record the pipeline did not write.
pub fn recover(records: &[JournalRecord]) -> Result<Recovered, PayloadError> {
    struct Partial {
        route: RouteId,
        last_valid: u64,
        members: Option<Vec<SignedMember>>,
        bundle_id: Option<String>,
        sends: u32,
        send_errors: u32,
        terminal: bool,
        outcome: Option<Outcome>,
    }
    let mut attempts: Vec<((IntentId, u32), Partial)> = Vec::new();
    for r in records {
        let doc: Value = serde_json::from_slice(&r.payload).map_err(|_| err(r, "not JSON"))?;
        let key = (r.intent_id, r.attempt);
        let position = attempts.iter().position(|(k, _)| *k == key);
        match r.kind {
            RecordKind::Planned => {
                let route = doc["route"]
                    .as_str()
                    .and_then(route_of)
                    .ok_or_else(|| err(r, "route"))?;
                let last_valid = doc["last_valid_block_height"]
                    .as_u64()
                    .ok_or_else(|| err(r, "last_valid_block_height"))?;
                attempts.push((
                    key,
                    Partial {
                        route,
                        last_valid,
                        members: None,
                        bundle_id: None,
                        sends: 0,
                        send_errors: 0,
                        terminal: false,
                        outcome: None,
                    },
                ));
            }
            kind => {
                let p = &mut attempts
                    .get_mut(position.ok_or_else(|| err(r, "record before its plan"))?)
                    .ok_or_else(|| err(r, "plan"))?
                    .1;
                match kind {
                    RecordKind::Signed => {
                        let members = doc["members"]
                            .as_array()
                            .ok_or_else(|| err(r, "members"))?
                            .iter()
                            .map(|m| {
                                let signature: Signature = tool_chain_tx::signature_from_base58(
                                    m["signature"].as_str().unwrap_or_default(),
                                )
                                .map_err(|_| err(r, "signature"))?;
                                let bytes = base64::engine::general_purpose::STANDARD
                                    .decode(m["bytes"].as_str().unwrap_or_default())
                                    .map_err(|_| err(r, "bytes"))?;
                                // The recorded signature must be the one in the bytes.
                                let decoded = tool_chain_tx::wire::decode(&bytes)
                                    .map_err(|_| err(r, "bytes do not decode"))?;
                                if decoded.signatures.first() != Some(&signature) {
                                    return Err(err(r, "signature does not match bytes"));
                                }
                                Ok(SignedMember { signature, bytes })
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        p.members = Some(members);
                    }
                    RecordKind::Submitted => {
                        p.sends += 1;
                        if doc["error"].is_string() {
                            p.send_errors += 1;
                        }
                        if let Some(id) = doc["bundle_id"].as_str() {
                            p.bundle_id = Some(id.to_owned());
                        }
                    }
                    RecordKind::Terminal => {
                        p.terminal = true;
                        p.outcome = match doc["outcome"].as_str() {
                            Some("landed_ok") => doc["slot"]
                                .as_u64()
                                .map(|s| Outcome::LandedOk { slot: Slot(s) }),
                            Some("landed_failed") => {
                                doc["slot"].as_u64().map(|s| Outcome::LandedFailed {
                                    slot: Slot(s),
                                    member: doc["member"]
                                        .as_u64()
                                        .and_then(|m| usize::try_from(m).ok())
                                        .unwrap_or(0),
                                    failure: TransactionFailure::Transaction(
                                        doc["failure"]
                                            .as_str()
                                            .unwrap_or("recorded failure")
                                            .to_owned(),
                                    ),
                                })
                            }
                            _ => None,
                        };
                    }
                    RecordKind::Planned => unreachable!("handled above"),
                }
            }
        }
    }
    let mut out = Recovered::default();
    for ((intent_id, attempt), p) in attempts {
        if p.terminal {
            if let (Some(outcome), Some(members)) = (p.outcome, p.members) {
                out.landed.push((
                    TrackedAttempt {
                        intent_id,
                        attempt,
                        members,
                        last_valid_block_height: p.last_valid,
                        route: p.route,
                        bundle_id: p.bundle_id,
                        sends: p.sends,
                        send_errors: p.send_errors,
                    },
                    outcome,
                ));
            }
            continue;
        }
        match p.members {
            Some(members) => out.resume.push(TrackedAttempt {
                intent_id,
                attempt,
                members,
                last_valid_block_height: p.last_valid,
                route: p.route,
                bundle_id: p.bundle_id,
                sends: p.sends,
                send_errors: p.send_errors,
            }),
            None => out.abandon.push((intent_id, attempt)),
        }
    }
    Ok(out)
}
