//! Market scanner: a ranked universe of pools from observed activity and
//! resolved pool facts.
//!
//! The scanner records, per pool, when it was first seen and its swap
//! activity over a rolling slot window. A scan joins that with current pool
//! facts supplied by the caller and filters and ranks. A pool whose facts do
//! not resolve is listed as unresolved, not dropped silently and not given
//! zero liquidity.

use std::collections::{BTreeMap, VecDeque};

use tool_types::{MarketEvent, MarketPayload, PoolFacts, Pubkey, Slot};

/// What to look for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanCriteria {
    /// Minimum quote liquidity.
    pub min_liquidity: Option<u64>,
    /// Pools first seen at most this many slots ago.
    pub max_age_slots: Option<u64>,
    /// Minimum window volume, quote units.
    pub min_volume: Option<u128>,
    /// Quote mints accepted (empty: any).
    pub quote_mints: Vec<Pubkey>,
    /// Only tradable pools.
    pub tradable_only: bool,
    /// Most hits returned.
    pub limit: usize,
}

/// A pool that matched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanHit {
    /// Current facts.
    pub facts: PoolFacts,
    /// First observed.
    pub first_seen: Slot,
    /// Swaps in window.
    pub swaps: u32,
    /// Quote volume in window.
    pub volume: u128,
}

/// A scan's result.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanResult {
    /// Matches, by volume then liquidity, descending.
    pub hits: Vec<ScanHit>,
    /// Pools with activity whose facts did not resolve.
    pub unresolved: Vec<Pubkey>,
}

#[derive(Clone, Debug, Default)]
struct Activity {
    first_seen: Slot,
    swaps: VecDeque<(Slot, u64)>,
}

/// The scanner.
#[derive(Clone, Debug)]
pub struct Scanner {
    window_slots: u64,
    pools: BTreeMap<Pubkey, Activity>,
}

impl Scanner {
    /// A scanner measuring volume over `window_slots`.
    #[must_use]
    pub const fn new(window_slots: u64) -> Self {
        Self {
            window_slots,
            pools: BTreeMap::new(),
        }
    }

    /// Feed an event.
    pub fn observe(&mut self, event: &MarketEvent) {
        let slot = event.provenance.slot;
        match &event.payload {
            MarketPayload::PoolCreated { pool, .. } => {
                self.pools.entry(*pool).or_insert_with(|| Activity {
                    first_seen: slot,
                    swaps: VecDeque::new(),
                });
            }
            MarketPayload::Swap { pool, quote_in, .. } => {
                let a = self.pools.entry(*pool).or_insert_with(|| Activity {
                    first_seen: slot,
                    swaps: VecDeque::new(),
                });
                a.swaps.push_back((slot, quote_in.raw()));
            }
            _ => {}
        }
    }

    /// Drop activity outside the window ending at `now`.
    pub fn evict(&mut self, now: Slot) {
        for a in self.pools.values_mut() {
            while a
                .swaps
                .front()
                .is_some_and(|(s, _)| s.0.saturating_add(self.window_slots) <= now.0)
            {
                a.swaps.pop_front();
            }
        }
    }

    /// Pools tracked.
    #[must_use]
    pub fn len(&self) -> usize {
        self.pools.len()
    }

    /// Whether nothing is tracked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pools.is_empty()
    }

    /// Scan.
    pub fn scan(
        &mut self,
        criteria: &ScanCriteria,
        now: Slot,
        facts: &dyn Fn(&Pubkey) -> Option<PoolFacts>,
    ) -> ScanResult {
        self.evict(now);
        let mut result = ScanResult::default();
        for (pool, a) in &self.pools {
            let Some(f) = facts(pool) else {
                result.unresolved.push(*pool);
                continue;
            };
            let volume: u128 = a.swaps.iter().map(|(_, q)| u128::from(*q)).sum();
            let keep = criteria.min_liquidity.is_none_or(|m| f.quote_reserve >= m)
                && criteria
                    .max_age_slots
                    .is_none_or(|m| now.0.saturating_sub(a.first_seen.0) <= m)
                && criteria.min_volume.is_none_or(|m| volume >= m)
                && (criteria.quote_mints.is_empty()
                    || criteria.quote_mints.contains(&f.quote_mint))
                && (!criteria.tradable_only || f.tradable);
            if keep {
                result.hits.push(ScanHit {
                    facts: f,
                    first_seen: a.first_seen,
                    swaps: u32::try_from(a.swaps.len()).unwrap_or(u32::MAX),
                    volume,
                });
            }
        }
        result.hits.sort_by(|x, y| {
            y.volume
                .cmp(&x.volume)
                .then(y.facts.quote_reserve.cmp(&x.facts.quote_reserve))
                .then(x.facts.pool.cmp(&y.facts.pool))
        });
        result.hits.truncate(criteria.limit);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tool_types::{
        Amount, Certainty, EventKey, EventKind, EventProvenance, ProtocolId, Signature, SourceId,
        Tristate,
    };

    fn swap(pool: u8, quote: u64, slot: u64) -> MarketEvent {
        MarketEvent {
            key: EventKey {
                kind: EventKind::Swap,
                signature: Signature::default(),
                index: 0,
            },
            provenance: EventProvenance {
                source_id: SourceId::Fixture,
                certainty: Certainty::Processed,
                slot: Slot(slot),
                write_version: None,
                recv_millis: 0,
            },
            payload: MarketPayload::Swap {
                protocol: ProtocolId::PumpSwap,
                pool: Pubkey::new([pool; 32]),
                trader: Pubkey::new([1; 32]),
                base_in: Amount::new(1, 6),
                quote_in: Amount::new(quote, 9),
                base_is_input: false,
            },
        }
    }

    fn facts(pool: &Pubkey) -> Option<PoolFacts> {
        (pool.as_bytes()[0] != 3).then(|| PoolFacts {
            protocol: ProtocolId::PumpSwap,
            pool: *pool,
            base_mint: Pubkey::new([50; 32]),
            quote_mint: Pubkey::new([6; 32]),
            base_reserve: 1,
            quote_reserve: u64::from(pool.as_bytes()[0]) * 1_000,
            base_decimals: 6,
            quote_decimals: 9,
            base_supply: 1,
            market_cap_quote: None,
            tradable: true,
            sellable: Tristate::Yes,
            mint_authority: false,
            freeze_authority: false,
            transfer_fee_bps: Some(0),
            base_token_2022: false,
            slot: Slot(1),
        })
    }

    #[test]
    fn ranks_by_window_volume_and_reports_unresolved() {
        let mut s = Scanner::new(10);
        s.observe(&swap(1, 500, 100));
        s.observe(&swap(2, 300, 100));
        s.observe(&swap(2, 300, 105));
        s.observe(&swap(3, 900, 105));
        let criteria = ScanCriteria {
            min_liquidity: Some(1_000),
            max_age_slots: None,
            min_volume: None,
            quote_mints: vec![],
            tradable_only: true,
            limit: 10,
        };
        let r = s.scan(&criteria, Slot(106), &facts);
        let order: Vec<u8> = r.hits.iter().map(|h| h.facts.pool.as_bytes()[0]).collect();
        assert_eq!(order, vec![2, 1]);
        assert_eq!(r.unresolved, vec![Pubkey::new([3; 32])]);
        let r = s.scan(&criteria, Slot(112), &facts);
        assert_eq!(r.hits[0].volume, 300, "window evicted the older swaps");
    }
}
