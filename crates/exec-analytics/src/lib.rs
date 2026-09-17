//! Execution analytics over terminal attempts.
//!
//! Answers the questions execution policy settings imply: how often does
//! each route and policy land, how many slots does landing take, what did
//! landed trades cost, and what was spent on attempts that did not land.
//! A query matching no attempts is [`NoData`], never a zero rate.

use std::collections::BTreeMap;

use tool_types::{Lamports, Slot};

/// How an attempt ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Outcome {
    /// Landed and succeeded.
    LandedOk,
    /// Landed and failed (fee paid).
    LandedFailed,
    /// Blockhash expired without landing.
    Expired,
}

/// One terminal attempt, as recorded by the engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptRecord {
    /// Strategy.
    pub strategy: String,
    /// Route (`rpc`, `jito-bundle`).
    pub route: String,
    /// Policy ids that shaped it.
    pub policies: Vec<String>,
    /// Outcome.
    pub outcome: Outcome,
    /// Fee paid (zero unless landed), from chain truth.
    pub fee: Lamports,
    /// Tip paid (zero unless landed), from chain truth.
    pub tip: Lamports,
    /// Tip offered.
    pub tip_offered: Lamports,
    /// Slot first submitted.
    pub submitted: Slot,
    /// Slot landed.
    pub landed: Option<Slot>,
    /// Sends of the same signed bytes.
    pub sends: u32,
}

/// Nothing matched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("no attempts match the query")]
pub struct NoData;

/// A filter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    /// Strategy.
    pub strategy: Option<String>,
    /// Route.
    pub route: Option<String>,
    /// A policy id that must be present.
    pub policy: Option<String>,
}

impl Query {
    fn matches(&self, a: &AttemptRecord) -> bool {
        self.strategy.as_ref().is_none_or(|s| *s == a.strategy)
            && self.route.as_ref().is_none_or(|r| *r == a.route)
            && self.policy.as_ref().is_none_or(|p| a.policies.contains(p))
    }
}

/// Landing statistics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandReport {
    /// Attempts.
    pub attempts: u64,
    /// Landed (ok or failed).
    pub landed: u64,
    /// Landed and succeeded.
    pub succeeded: u64,
    /// Expired.
    pub expired: u64,
    /// Landed share, bps.
    pub land_rate_bps: u16,
    /// Slots from submission to landing: p50, p95, max.
    pub slots_to_land: Option<(u64, u64, u64)>,
    /// Mean sends per attempt ×100.
    pub sends_per_attempt_x100: u64,
}

/// Cost attribution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CostReport {
    /// Fees on successful trades.
    pub fees_succeeded: u128,
    /// Tips on successful trades.
    pub tips_succeeded: u128,
    /// Fees and tips paid by landed failures.
    pub wasted_on_failures: u128,
}

/// Land rate per tip bucket (offered tip, lamports, bucket lower bound).
pub type TipCurve = Vec<(u64, u64, u16)>;

fn percentile(sorted: &[u64], p: usize) -> u64 {
    let i = (sorted.len().saturating_sub(1) * p).div_ceil(100);
    sorted[i.min(sorted.len() - 1)]
}

/// The analytics store.
#[derive(Clone, Debug, Default)]
pub struct Analytics {
    attempts: Vec<AttemptRecord>,
}

impl Analytics {
    /// Record a terminal attempt.
    pub fn record(&mut self, a: AttemptRecord) {
        self.attempts.push(a);
    }

    fn select(&self, q: &Query) -> Result<Vec<&AttemptRecord>, NoData> {
        let v: Vec<_> = self.attempts.iter().filter(|a| q.matches(a)).collect();
        if v.is_empty() { Err(NoData) } else { Ok(v) }
    }

    /// Landing statistics.
    ///
    /// # Errors
    /// [`NoData`].
    pub fn land(&self, q: &Query) -> Result<LandReport, NoData> {
        let v = self.select(q)?;
        let n = v.len() as u64;
        let landed = v.iter().filter(|a| a.outcome != Outcome::Expired).count() as u64;
        let mut delays: Vec<u64> = v
            .iter()
            .filter_map(|a| a.landed.map(|l| l.0.saturating_sub(a.submitted.0)))
            .collect();
        delays.sort_unstable();
        Ok(LandReport {
            attempts: n,
            landed,
            succeeded: v.iter().filter(|a| a.outcome == Outcome::LandedOk).count() as u64,
            expired: n - landed,
            land_rate_bps: u16::try_from(landed * 10_000 / n).unwrap_or(10_000),
            slots_to_land: (!delays.is_empty()).then(|| {
                (
                    percentile(&delays, 50),
                    percentile(&delays, 95),
                    delays[delays.len() - 1],
                )
            }),
            sends_per_attempt_x100: v.iter().map(|a| u64::from(a.sends)).sum::<u64>() * 100 / n,
        })
    }

    /// Cost attribution.
    ///
    /// # Errors
    /// [`NoData`].
    pub fn costs(&self, q: &Query) -> Result<CostReport, NoData> {
        let v = self.select(q)?;
        let mut r = CostReport {
            fees_succeeded: 0,
            tips_succeeded: 0,
            wasted_on_failures: 0,
        };
        for a in v {
            match a.outcome {
                Outcome::LandedOk => {
                    r.fees_succeeded += u128::from(a.fee.get());
                    r.tips_succeeded += u128::from(a.tip.get());
                }
                Outcome::LandedFailed => {
                    r.wasted_on_failures += u128::from(a.fee.get()) + u128::from(a.tip.get());
                }
                Outcome::Expired => {}
            }
        }
        Ok(r)
    }

    /// Land rate by offered-tip bucket: (bucket start, attempts, land rate).
    ///
    /// # Errors
    /// [`NoData`].
    pub fn tip_curve(&self, q: &Query, bucket: u64) -> Result<TipCurve, NoData> {
        let v = self.select(q)?;
        let mut b: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
        for a in v {
            let k = a.tip_offered.get() / bucket.max(1) * bucket.max(1);
            let e = b.entry(k).or_default();
            e.0 += 1;
            if a.outcome != Outcome::Expired {
                e.1 += 1;
            }
        }
        Ok(b.into_iter()
            .map(|(k, (n, l))| (k, n, u16::try_from(l * 10_000 / n).unwrap_or(10_000)))
            .collect())
    }

    /// Distinct values for filters.
    #[must_use]
    pub fn routes(&self) -> Vec<String> {
        let mut r: Vec<String> = self.attempts.iter().map(|a| a.route.clone()).collect();
        r.sort();
        r.dedup();
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(route: &str, outcome: Outcome, tip: u64, delay: Option<u64>) -> AttemptRecord {
        AttemptRecord {
            strategy: "sniper".into(),
            route: route.into(),
            policies: vec!["tip-in-last-leg-v1".into()],
            outcome,
            fee: Lamports::new(if outcome == Outcome::Expired {
                0
            } else {
                5_000
            }),
            tip: Lamports::new(if outcome == Outcome::Expired { 0 } else { tip }),
            tip_offered: Lamports::new(tip),
            submitted: Slot(100),
            landed: delay.map(|d| Slot(100 + d)),
            sends: 2,
        }
    }

    #[test]
    fn land_rates_delays_and_costs_by_route() {
        let mut x = Analytics::default();
        x.record(a("jito-bundle", Outcome::LandedOk, 10_000, Some(1)));
        x.record(a("jito-bundle", Outcome::LandedFailed, 10_000, Some(3)));
        x.record(a("jito-bundle", Outcome::Expired, 1_000, None));
        x.record(a("rpc", Outcome::LandedOk, 0, Some(2)));
        let q = Query {
            route: Some("jito-bundle".into()),
            ..Query::default()
        };
        let l = x.land(&q).unwrap();
        assert_eq!(
            (l.attempts, l.landed, l.expired, l.land_rate_bps),
            (3, 2, 1, 6_666)
        );
        assert_eq!(l.slots_to_land, Some((3, 3, 3)));
        let c = x.costs(&q).unwrap();
        assert_eq!(
            (c.fees_succeeded, c.tips_succeeded, c.wasted_on_failures),
            (5_000, 10_000, 15_000)
        );
        assert_eq!(
            x.tip_curve(&q, 5_000).unwrap(),
            vec![(0, 1, 0), (10_000, 2, 10_000)]
        );
    }

    #[test]
    fn no_matches_is_no_data_not_zero() {
        let x = Analytics::default();
        assert_eq!(x.land(&Query::default()), Err(NoData));
    }
}
