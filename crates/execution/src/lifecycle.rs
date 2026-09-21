//! Attempt tracking: submission, rebroadcast, confirmation and expiry.
//!
//! The rules from 05-tx-lifecycle.md, held in code:
//! - only identical signed bytes are ever resent; this module has no way to
//!   obtain a new signature;
//! - a failed submission does not mean the transaction was not accepted, so
//!   the attempt stays pending until chain truth decides;
//! - expiry is declared only when the **finalized** block height is past the
//!   attempt's last valid block height and no member signature has a status,
//!   so a transaction that landed in the last valid block cannot be mistaken
//!   for an expired one;
//! - a bundle lands all-or-nothing, so its outcome is read from every member.

use std::collections::BTreeMap;

use tool_chain_tx::TransactionFailure;
use tool_rpc::{Commitment, InflightState, RpcError, SignatureStatus};
use tool_types::{IntentId, Signature, Slot};

use crate::{RebroadcastAction, RouteId, SubmissionPolicy};

/// One signed transaction of an attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedMember {
    /// Its signature (identity).
    pub signature: Signature,
    /// Exact wire bytes.
    pub bytes: Vec<u8>,
}

/// An attempt from signing to a terminal outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackedAttempt {
    /// The intent.
    pub intent_id: IntentId,
    /// Attempt number.
    pub attempt: u32,
    /// Signed members, in bundle order (one for a standalone transaction).
    pub members: Vec<SignedMember>,
    /// Last block height at which the blockhash is valid.
    pub last_valid_block_height: u64,
    /// Where it is sent.
    pub route: RouteId,
    /// Bundle id, once a bundle submission was accepted.
    pub bundle_id: Option<String>,
    /// Submissions made (first send included).
    pub sends: u32,
    /// Submissions that returned an error.
    pub send_errors: u32,
}

/// A terminal outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Every member landed and succeeded.
    LandedOk {
        /// Slot of landing.
        slot: Slot,
    },
    /// A member landed and failed (standalone transactions pay the fee).
    LandedFailed {
        /// Slot of landing.
        slot: Slot,
        /// Which member.
        member: usize,
        /// The failure.
        failure: TransactionFailure,
    },
    /// The blockhash expired with no member landed.
    Expired,
}

/// Why a step could not decide anything this round.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stalled {
    /// Chain state could not be read.
    ChainUnavailable(RpcError),
    /// A member landed but has not reached the required commitment.
    AwaitingCommitment,
    /// Still pending.
    Pending,
}

/// What one tracking step did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Terminal.
    Terminal(Outcome),
    /// Not terminal yet.
    Continue {
        /// Why.
        reason: Stalled,
        /// Whether identical bytes were resent this step.
        resent: bool,
    },
}

/// Read access to chain truth.
pub trait ChainView {
    /// Current block height at `commitment`.
    ///
    /// # Errors
    /// [`RpcError`].
    fn block_height(&self, commitment: Commitment) -> Result<u64, RpcError>;

    /// Statuses of signatures, `None` where unknown.
    ///
    /// # Errors
    /// [`RpcError`].
    fn statuses(&self, signatures: &[Signature]) -> Result<Vec<Option<SignatureStatus>>, RpcError>;

    /// In-flight bundle state, where the route has one.
    ///
    /// # Errors
    /// [`RpcError`].
    fn bundle_state(&self, _bundle_id: &str) -> Result<Option<InflightState>, RpcError> {
        Ok(None)
    }
}

/// Sends signed bytes. Implementations never alter the bytes.
pub trait Router {
    /// Submit an attempt's members to its route: one transaction via RPC, or
    /// the whole ordered bundle via a block engine. Returns a bundle id for
    /// bundle routes.
    ///
    /// # Errors
    /// [`RpcError`]; the caller treats it as "may have been accepted" unless
    /// the error says otherwise.
    fn submit(&self, route: RouteId, members: &[SignedMember]) -> Result<Option<String>, RpcError>;
}

/// Commitment an outcome must reach before it is terminal.
pub const REQUIRED_COMMITMENT: Commitment = Commitment::Confirmed;

impl TrackedAttempt {
    /// First submission. Errors are recorded, not fatal: the bytes may be
    /// live anyway.
    pub fn submit(&mut self, router: &dyn Router) -> Result<(), RpcError> {
        self.sends += 1;
        match router.submit(self.route, &self.members) {
            Ok(id) => {
                if id.is_some() {
                    self.bundle_id = id;
                }
                Ok(())
            }
            Err(e) => {
                self.send_errors += 1;
                Err(e)
            }
        }
    }

    fn signatures(&self) -> Vec<Signature> {
        self.members.iter().map(|m| m.signature).collect()
    }

    /// One tracking step.
    pub fn step(
        &mut self,
        chain: &dyn ChainView,
        router: &dyn Router,
        policy: &dyn SubmissionPolicy,
    ) -> Step {
        // Read the finalized height before statuses: if statuses are then
        // empty and that height is past validity, nothing can still land.
        let finalized = match chain.block_height(Commitment::Finalized) {
            Ok(h) => h,
            Err(e) => {
                return Step::Continue {
                    reason: Stalled::ChainUnavailable(e),
                    resent: false,
                };
            }
        };
        let statuses = match chain.statuses(&self.signatures()) {
            Ok(s) => s,
            Err(e) => {
                return Step::Continue {
                    reason: Stalled::ChainUnavailable(e),
                    resent: false,
                };
            }
        };

        let landed: BTreeMap<usize, SignatureStatus> = statuses
            .into_iter()
            .enumerate()
            .filter_map(|(i, s)| s.map(|s| (i, s)))
            .collect();
        if let Some((member, status)) = landed.iter().find(|(_, s)| s.failure.is_some()) {
            // A failure is final at any commitment once it has a status: the
            // same bytes cannot land again successfully.
            return Step::Terminal(Outcome::LandedFailed {
                slot: status.slot,
                member: *member,
                failure: status
                    .failure
                    .clone()
                    .unwrap_or(TransactionFailure::Transaction("unknown".to_owned())),
            });
        }
        if !landed.is_empty() {
            let all = landed.len() == self.members.len();
            let committed = landed
                .values()
                .all(|s| s.commitment.is_none_or(|c| c >= REQUIRED_COMMITMENT));
            if all && committed {
                let slot = landed.values().map(|s| s.slot).max().unwrap_or_default();
                return Step::Terminal(Outcome::LandedOk { slot });
            }
            return Step::Continue {
                reason: Stalled::AwaitingCommitment,
                resent: false,
            };
        }

        if finalized > self.last_valid_block_height {
            return Step::Terminal(Outcome::Expired);
        }

        let current = chain
            .block_height(Commitment::Confirmed)
            .unwrap_or(finalized);
        let blocks_left = i64::try_from(self.last_valid_block_height).unwrap_or(i64::MAX)
            - i64::try_from(current).unwrap_or(i64::MAX);
        let resent = match policy.rebroadcast(blocks_left) {
            RebroadcastAction::ResendIdentical => {
                let _ = self.submit(router);
                if let Some(route) =
                    policy.rebroadcast_fallback(self.route, self.members.len(), self.send_errors)
                {
                    // The same bytes on a second route: one signature, so at
                    // most one copy can land.
                    self.sends += 1;
                    if router.submit(route, &self.members).is_err() {
                        self.send_errors += 1;
                    }
                }
                true
            }
            RebroadcastAction::Wait | RebroadcastAction::Stop => false,
        };
        Step::Continue {
            reason: Stalled::Pending,
            resent,
        }
    }
}
