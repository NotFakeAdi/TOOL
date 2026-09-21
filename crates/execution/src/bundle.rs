//! The bundler: turns approved legs into submittable bundles.
//!
//! Independent of strategy code: it sees message drafts, payers and caps,
//! never why a trade exists. Policies ([`TipPolicy`](crate::TipPolicy), [`SubmissionPolicy`](crate::SubmissionPolicy),
//! the planner) choose tactics; this module holds the invariants no tactic
//! may break, and fails closed when one would be:
//!
//! - at most five transactions, each within its format's size limit;
//! - no unintended write-lock conflict between members;
//! - every required signer is a wallet this engine owns;
//! - a tip is at least 1 000 lamports, at most the cap, sent to a published
//!   tip account chosen at random, never resolved through a lookup table;
//! - a bundle id is used once (idempotency), derived from its legs.
//!
//! Every assembled bundle carries the ids of the policies that shaped it, so
//! execution analytics can compare them.

use std::collections::{BTreeSet, HashSet};

use thiserror::Error;
use tool_txfmt::{InstructionDraft, InstructionTag, MessageDraft, TransactionFormat};
use tool_types::programs::system_transfer;
use tool_types::{IntentId, Lamports, Pubkey, Rng};

use crate::invariants::{MAX_TXS_PER_BUNDLE, MIN_TIP_LAMPORTS};
use crate::{RouteId, TipConditions, TipLimits, TipPlacement, TipSource};

/// One transaction of a bundle, already approved by risk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleLeg {
    /// The leg's intent.
    pub intent_id: IntentId,
    /// The message, fee directive applied.
    pub draft: MessageDraft,
}

/// A request to bundle legs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleRequest {
    /// Legs, in execution order.
    pub legs: Vec<BundleLeg>,
    /// Whether all-or-nothing execution is required.
    pub atomic: bool,
    /// Accounts several legs may write on purpose (e.g. the same pool in a
    /// buy-then-sell arbitrage).
    pub intended_conflicts: Vec<Pubkey>,
    /// Expected profit, for edge-fraction tipping.
    pub expected_profit: Option<Lamports>,
}

/// Why a bundle cannot be assembled.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum BundleError {
    /// No legs, or too many.
    #[error("a bundle needs 1 to {MAX_TXS_PER_BUNDLE} transactions, got {0}")]
    LegCount(usize),
    /// A leg does not compile or is too large.
    #[error("leg {leg}: {reason}")]
    Leg {
        /// Leg index.
        leg: usize,
        /// Why.
        reason: String,
    },
    /// Two legs write the same account unintentionally.
    #[error("legs {first} and {second} both write {account:?}")]
    WriteConflict {
        /// First leg.
        first: usize,
        /// Second leg.
        second: usize,
        /// The account.
        account: Pubkey,
    },
    /// A leg needs a signature from a wallet this engine does not own.
    #[error("leg {leg} requires signer {signer:?}, which this engine does not own")]
    UnownedSigner {
        /// Leg index.
        leg: usize,
        /// The signer.
        signer: Pubkey,
    },
    /// The tip breaks a hard rule.
    #[error("tip {amount}: {reason}")]
    Tip {
        /// Amount.
        amount: u64,
        /// Why.
        reason: &'static str,
    },
    /// This bundle id was already assembled.
    #[error("bundle {0} was already assembled; refusing a duplicate")]
    Duplicate(String),
    /// No tip accounts were supplied for a tipped bundle.
    #[error("no tip accounts available")]
    NoTipAccounts,
}

/// Tip decisions for bundles.
pub trait BundleTipPolicy: Send + Sync {
    /// Policy id recorded on every attempt.
    fn id(&self) -> &'static str;
    /// Amount and placement for a request.
    fn decide(
        &self,
        request: &BundleRequest,
        conditions: &TipConditions,
    ) -> (Lamports, TipPlacement);
}

/// Tip a source-derived amount inside the last leg (the leg that completes
/// the bundle pays for it, so a tip cannot land without the trade).
#[derive(Clone, Copy, Debug)]
pub struct TipInLastLeg {
    /// Amount source.
    pub source: TipSource,
}

impl BundleTipPolicy for TipInLastLeg {
    fn id(&self) -> &'static str {
        "tip-in-last-leg-v1"
    }

    fn decide(
        &self,
        request: &BundleRequest,
        conditions: &TipConditions,
    ) -> (Lamports, TipPlacement) {
        if !request.atomic {
            return (Lamports::ZERO, TipPlacement::None);
        }
        let amount = match self.source {
            TipSource::Fixed(a) => a.get(),
            TipSource::FloorPercentile { .. } => conditions.floor.get(),
            TipSource::EdgeFraction { bps, floor } => {
                let profit = request.expected_profit.unwrap_or(Lamports::ZERO).get();
                u64::try_from(u128::from(profit) * u128::from(bps) / 10_000)
                    .unwrap_or(u64::MAX)
                    .max(floor.get())
            }
        };
        (
            Lamports::new(amount.max(MIN_TIP_LAMPORTS)),
            TipPlacement::InTradeTx {
                tx_index: request.legs.len().saturating_sub(1),
            },
        )
    }
}

/// Everything tipping needs for one assembly.
pub struct TipInputs<'a> {
    /// The tip policy.
    pub policy: &'a dyn BundleTipPolicy,
    /// Observed conditions.
    pub conditions: TipConditions,
    /// Caps.
    pub limits: TipLimits,
    /// Published tip accounts.
    pub accounts: &'a [Pubkey],
}

/// An assembled bundle, ready for signing leg by leg.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssembledBundle {
    /// Bundle-level id: blake3 over the legs' intent ids in order.
    pub bundle_id: IntentId,
    /// Legs with the tip instruction added where placed.
    pub legs: Vec<BundleLeg>,
    /// Tip paid, and by which leg.
    pub tip: Option<(usize, Pubkey, Lamports)>,
    /// Route chosen.
    pub route: RouteId,
    /// Policies that shaped this bundle.
    pub policy_ids: Vec<&'static str>,
}

/// Assembles bundles and remembers which ids it has produced.
pub struct Bundler {
    owned_signers: BTreeSet<Pubkey>,
    seen: HashSet<IntentId>,
}

/// The bundle-level id for legs in order.
#[must_use]
pub fn bundle_id(legs: &[BundleLeg]) -> IntentId {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"bundle-v1");
    for leg in legs {
        hasher.update(leg.intent_id.as_bytes());
    }
    IntentId::from_bytes(*hasher.finalize().as_bytes())
}

/// Every account a draft write-locks, its fee payer included.
#[must_use]
pub fn write_set(draft: &MessageDraft) -> BTreeSet<Pubkey> {
    let mut out: BTreeSet<Pubkey> = draft
        .instructions
        .iter()
        .flat_map(|d| d.instruction.accounts.iter())
        .filter(|m| m.is_writable)
        .map(|m| m.pubkey)
        .collect();
    out.insert(draft.payer);
    out
}

impl Bundler {
    /// A bundler for wallets this engine owns.
    #[must_use]
    pub fn new(owned_signers: impl IntoIterator<Item = Pubkey>) -> Self {
        Self {
            owned_signers: owned_signers.into_iter().collect(),
            seen: HashSet::new(),
        }
    }

    /// Assemble a request.
    ///
    /// # Errors
    /// [`BundleError`] for the first broken invariant; nothing is recorded as
    /// seen unless assembly succeeds.
    pub fn assemble(
        &mut self,
        request: BundleRequest,
        format: &dyn TransactionFormat,
        tip: &TipInputs<'_>,
        rng: &mut dyn Rng,
    ) -> Result<AssembledBundle, BundleError> {
        let count = request.legs.len();
        if count == 0 || (request.atomic && count > MAX_TXS_PER_BUNDLE) {
            return Err(BundleError::LegCount(count));
        }
        let id = bundle_id(&request.legs);
        if self.seen.contains(&id) {
            return Err(BundleError::Duplicate(id.to_hex()));
        }

        // Signers must be owned.
        for (leg, l) in request.legs.iter().enumerate() {
            for signer in l.draft.signers() {
                if !self.owned_signers.contains(&signer) {
                    return Err(BundleError::UnownedSigner { leg, signer });
                }
            }
        }

        // Write-lock conflicts between members.
        if request.atomic {
            let sets: Vec<BTreeSet<Pubkey>> =
                request.legs.iter().map(|l| write_set(&l.draft)).collect();
            for (i, a) in sets.iter().enumerate() {
                for (j, b) in sets.iter().enumerate().skip(i + 1) {
                    if let Some(account) = a
                        .intersection(b)
                        .find(|k| !request.intended_conflicts.contains(k))
                    {
                        return Err(BundleError::WriteConflict {
                            first: i,
                            second: j,
                            account: *account,
                        });
                    }
                }
            }
        }

        // Tip.
        let (amount, placement) = tip.policy.decide(&request, &tip.conditions);
        let mut legs = request.legs;
        let tipped = match placement {
            TipPlacement::None => None,
            TipPlacement::InTradeTx { tx_index } => {
                if amount.get() < MIN_TIP_LAMPORTS {
                    return Err(BundleError::Tip {
                        amount: amount.get(),
                        reason: "below the 1 000 lamport minimum",
                    });
                }
                if amount > tip.limits.max_tip {
                    return Err(BundleError::Tip {
                        amount: amount.get(),
                        reason: "above the configured cap",
                    });
                }
                if tip.accounts.is_empty() {
                    return Err(BundleError::NoTipAccounts);
                }
                let index =
                    usize::try_from(rng.next_u64() % tip.accounts.len() as u64).unwrap_or(0);
                let account = tip.accounts[index];
                let leg = legs.get_mut(tx_index).ok_or(BundleError::Tip {
                    amount: amount.get(),
                    reason: "placement references no leg",
                })?;
                if leg.draft.resolves_via_lookup_table(&account) {
                    return Err(BundleError::Tip {
                        amount: amount.get(),
                        reason: "tip account is inside a lookup table",
                    });
                }
                let payer = leg.draft.payer;
                leg.draft.instructions.push(InstructionDraft {
                    instruction: system_transfer(payer, account, amount.get()),
                    lamports: Some(amount.get()),
                    tag: InstructionTag::Tip,
                });
                Some((tx_index, account, amount))
            }
            TipPlacement::SeparateTx { .. } => {
                return Err(BundleError::Tip {
                    amount: amount.get(),
                    reason: "separate tip transactions are not used: a tip that can land without its trade pays for nothing",
                });
            }
        };

        // Every leg compiles within its size limit, tip included.
        for (leg, l) in legs.iter().enumerate() {
            format.compile(&l.draft).map_err(|e| BundleError::Leg {
                leg,
                reason: e.to_string(),
            })?;
        }

        let route = if request.atomic {
            RouteId::JitoBundle
        } else {
            RouteId::Rpc
        };
        self.seen.insert(id);
        Ok(AssembledBundle {
            bundle_id: id,
            legs,
            tip: tipped,
            route,
            policy_ids: vec![tip.policy.id(), "bundler-v1"],
        })
    }
}

/// Classify a bundle from its members' landing: bundles are all-or-nothing,
/// so a partial landing is not an outcome but an anomaly to alarm on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BundleClassification {
    /// Every member landed.
    Landed,
    /// No member landed.
    NotLanded,
    /// Some but not all members landed: should be impossible for a bundle.
    PartialAnomaly {
        /// Members landed.
        landed: usize,
        /// Members total.
        total: usize,
    },
}

/// Classify from per-member landed flags.
#[must_use]
pub fn classify_bundle(landed: &[bool]) -> BundleClassification {
    let count = landed.iter().filter(|l| **l).count();
    match count {
        0 => BundleClassification::NotLanded,
        n if n == landed.len() => BundleClassification::Landed,
        n => BundleClassification::PartialAnomaly {
            landed: n,
            total: landed.len(),
        },
    }
}
