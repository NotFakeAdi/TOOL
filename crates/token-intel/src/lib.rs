//! Token intelligence: facts about mints, accumulated from observed events.
//!
//! Every count covers what this process observed, not the token's life. A
//! fact with no observation behind it is `None`: a mint whose balances were
//! never seen has unknown holders, not zero; a mint whose launch was not
//! observed has an unknown creator history.

use std::collections::{BTreeMap, BTreeSet};

use tool_types::{MarketEvent, MarketPayload, ProtocolId, Pubkey, Slot, TokenFacts};

/// Holders counted in the concentration figure.
pub const TOP_HOLDERS: usize = 10;

#[derive(Clone, Debug, Default)]
struct Mint {
    creator: Option<Pubkey>,
    launched: Option<Slot>,
    protocol: Option<ProtocolId>,
    /// Creator launches observed before this one; set at launch observation.
    creator_prior: Option<(u32, u32)>,
    migrated: bool,
    buys: u32,
    sells: u32,
    balances: Option<BTreeMap<Pubkey, u64>>,
}

/// The token intelligence store.
#[derive(Clone, Debug, Default)]
pub struct TokenIntel {
    mints: BTreeMap<Pubkey, Mint>,
    /// Creator → mints launched, in observation order.
    creators: BTreeMap<Pubkey, Vec<Pubkey>>,
    pools: BTreeMap<Pubkey, Pubkey>,
    seen: BTreeSet<tool_types::EventKey>,
}

impl TokenIntel {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a normalized event. Repeated keys (certainty upgrades, replays)
    /// are counted once.
    pub fn observe(&mut self, event: &MarketEvent) {
        if !self.seen.insert(event.key) {
            return;
        }
        match &event.payload {
            MarketPayload::PoolCreated {
                protocol,
                pool,
                base_mint,
                creator,
                ..
            } => {
                self.pools.insert(*pool, *base_mint);
                if self
                    .mints
                    .get(base_mint)
                    .is_some_and(|m| m.launched.is_some())
                {
                    return;
                }
                let prior = creator.map(|c| {
                    let launched = self.creators.get(&c).map_or(&[][..], Vec::as_slice);
                    let migrated = launched
                        .iter()
                        .filter(|m| self.mints.get(m).is_some_and(|x| x.migrated))
                        .count();
                    (
                        u32::try_from(launched.len()).unwrap_or(u32::MAX),
                        u32::try_from(migrated).unwrap_or(u32::MAX),
                    )
                });
                let m = self.mints.entry(*base_mint).or_default();
                m.creator = *creator;
                m.launched = Some(event.provenance.slot);
                m.protocol = Some(*protocol);
                m.creator_prior = prior;
                if let Some(c) = creator {
                    self.creators.entry(*c).or_default().push(*base_mint);
                }
            }
            MarketPayload::Migration {
                base_mint, pool, ..
            } => {
                self.mints.entry(*base_mint).or_default().migrated = true;
                if let Some(p) = pool {
                    self.pools.insert(*p, *base_mint);
                }
            }
            MarketPayload::Swap {
                pool,
                base_is_input,
                ..
            } => {
                if let Some(mint) = self.pools.get(pool) {
                    let m = self.mints.entry(*mint).or_default();
                    if *base_is_input {
                        m.sells += 1;
                    } else {
                        m.buys += 1;
                    }
                }
            }
            _ => {}
        }
    }

    /// Register the base mint of a pool whose creation was not observed.
    pub fn register_pool(&mut self, pool: Pubkey, mint: Pubkey) {
        self.pools.insert(pool, mint);
    }

    /// A token balance read from a transaction's post balances: the owner's
    /// balance of `mint` as of that transaction.
    pub fn observe_balance(&mut self, mint: Pubkey, owner: Pubkey, amount: u64) {
        let balances = self
            .mints
            .entry(mint)
            .or_default()
            .balances
            .get_or_insert_with(BTreeMap::new);
        if amount == 0 {
            balances.remove(&owner);
        } else {
            balances.insert(owner, amount);
        }
    }

    /// Facts for a mint.
    #[must_use]
    pub fn facts(&self, mint: &Pubkey) -> TokenFacts {
        let Some(m) = self.mints.get(mint) else {
            return TokenFacts {
                mint: *mint,
                ..TokenFacts::default()
            };
        };
        let traded = m.launched.is_some() || m.buys + m.sells > 0;
        // The token's own pools hold most of its supply early on; they are
        // not holders in the concentration sense.
        let top_holders_units = m.balances.as_ref().map(|b| {
            let mut amounts: Vec<u64> = b
                .iter()
                .filter(|(owner, _)| self.pools.get(*owner) != Some(mint))
                .map(|(_, amount)| *amount)
                .collect();
            amounts.sort_unstable_by(|a, b| b.cmp(a));
            amounts
                .iter()
                .take(TOP_HOLDERS)
                .fold(0u64, |a, x| a.saturating_add(*x))
        });
        let creator_units = match (m.creator, m.balances.as_ref()) {
            (Some(creator), Some(b)) => Some(b.get(&creator).copied().unwrap_or(0)),
            _ => None,
        };
        TokenFacts {
            mint: *mint,
            creator: m.creator,
            launched_slot: m.launched,
            observed_holders: m
                .balances
                .as_ref()
                .map(|b| u32::try_from(b.len()).unwrap_or(u32::MAX)),
            creator_prior_launches: m.creator_prior.map(|p| p.0),
            creator_prior_migrations: m.creator_prior.map(|p| p.1),
            buys: traded.then_some(m.buys),
            sells: traded.then_some(m.sells),
            top_holders_units,
            creator_units,
        }
    }

    /// Largest holders observed, descending, and the share of observed
    /// balances they hold in bps. `None` when no balance was observed.
    #[must_use]
    pub fn top_holders(&self, mint: &Pubkey, n: usize) -> Option<(Vec<(Pubkey, u64)>, u16)> {
        let balances = self.mints.get(mint)?.balances.as_ref()?;
        let mut all: Vec<(Pubkey, u64)> = balances.iter().map(|(k, v)| (*k, *v)).collect();
        all.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let total: u128 = all.iter().map(|x| u128::from(x.1)).sum();
        all.truncate(n);
        let top: u128 = all.iter().map(|x| u128::from(x.1)).sum();
        let share = (top * 10_000).checked_div(total).unwrap_or(0);
        Some((all, u16::try_from(share).unwrap_or(10_000)))
    }

    /// Mints known, for listings.
    pub fn mints(&self) -> impl Iterator<Item = &Pubkey> {
        self.mints.keys()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tool_types::{
        Amount, Certainty, EventKey, EventKind, EventProvenance, Signature, SourceId,
    };

    fn event(n: u64, slot: u64, payload: MarketPayload) -> MarketEvent {
        let mut s = [0u8; 64];
        s[..8].copy_from_slice(&n.to_le_bytes());
        MarketEvent {
            key: EventKey {
                kind: EventKind::Swap,
                signature: Signature::new(s),
                index: 0,
            },
            provenance: EventProvenance {
                source_id: SourceId::Fixture,
                certainty: Certainty::Confirmed,
                slot: Slot(slot),
                write_version: None,
                recv_millis: 0,
            },
            payload,
        }
    }

    fn created(n: u64, mint: u8, creator: u8) -> MarketEvent {
        event(
            n,
            n * 10,
            MarketPayload::PoolCreated {
                protocol: ProtocolId::PumpFun,
                pool: Pubkey::new([mint + 100; 32]),
                base_mint: Pubkey::new([mint; 32]),
                quote_mint: Pubkey::new([6; 32]),
                creator: Some(Pubkey::new([creator; 32])),
            },
        )
    }

    #[test]
    fn unknown_stays_unknown_until_observed() {
        let intel = TokenIntel::new();
        let f = intel.facts(&Pubkey::new([1; 32]));
        assert_eq!(f.observed_holders, None);
        assert_eq!(f.creator_prior_launches, None);
        assert_eq!(f.buys, None);
    }

    #[test]
    fn creator_history_counts_prior_launches_and_migrations() {
        let mut intel = TokenIntel::new();
        intel.observe(&created(1, 1, 50));
        intel.observe(&event(
            2,
            15,
            MarketPayload::Migration {
                from: ProtocolId::PumpFun,
                to: ProtocolId::PumpSwap,
                base_mint: Pubkey::new([1; 32]),
                pool: None,
            },
        ));
        intel.observe(&created(3, 2, 50));
        intel.observe(&created(3, 2, 50));
        let f = intel.facts(&Pubkey::new([2; 32]));
        assert_eq!(
            (f.creator_prior_launches, f.creator_prior_migrations),
            (Some(1), Some(1))
        );
        assert_eq!(
            intel.facts(&Pubkey::new([1; 32])).creator_prior_launches,
            Some(0)
        );
    }

    #[test]
    fn swaps_and_balances_accumulate() {
        let mut intel = TokenIntel::new();
        intel.observe(&created(1, 1, 50));
        let swap = |n, sell| {
            event(
                n,
                20,
                MarketPayload::Swap {
                    protocol: ProtocolId::PumpFun,
                    pool: Pubkey::new([101; 32]),
                    trader: Pubkey::new([9; 32]),
                    base_in: Amount::new(1, 6),
                    quote_in: Amount::new(1, 9),
                    base_is_input: sell,
                },
            )
        };
        intel.observe(&swap(2, false));
        intel.observe(&swap(3, true));
        intel.observe(&swap(3, true));
        let mint = Pubkey::new([1; 32]);
        intel.observe_balance(mint, Pubkey::new([9; 32]), 900);
        intel.observe_balance(mint, Pubkey::new([8; 32]), 100);
        intel.observe_balance(mint, Pubkey::new([7; 32]), 0);
        let f = intel.facts(&mint);
        assert_eq!(
            (f.buys, f.sells, f.observed_holders),
            (Some(1), Some(1), Some(2))
        );
        let (top, share) = intel.top_holders(&mint, 1).unwrap();
        assert_eq!((top[0].1, share), (900, 9_000));
    }

    #[test]
    fn concentration_counts_the_largest_holders_but_not_the_tokens_own_pool() {
        let mut intel = TokenIntel::new();
        intel.observe(&created(1, 1, 50));
        let mint = Pubkey::new([1; 32]);
        let f = intel.facts(&mint);
        assert_eq!(
            (f.top_holders_units, f.creator_units),
            (None, None),
            "no balance observed: unknown, not zero"
        );
        // The curve (the pool) holds most of the supply; it is not a holder.
        intel.observe_balance(mint, Pubkey::new([101; 32]), 800_000);
        for i in 0..12u8 {
            intel.observe_balance(mint, Pubkey::new([10 + i; 32]), 1_000 + u64::from(i));
        }
        let f = intel.facts(&mint);
        let expected: u64 = (2..12u64).map(|i| 1_000 + i).sum();
        assert_eq!(
            f.top_holders_units,
            Some(expected),
            "ten largest, pool excluded"
        );
        assert_eq!(
            f.creator_units,
            Some(0),
            "balances observed and the creator holds none"
        );
        intel.observe_balance(mint, Pubkey::new([50; 32]), 5_000);
        let f = intel.facts(&mint);
        assert_eq!(f.creator_units, Some(5_000));
        assert_eq!(
            f.top_holders_units,
            Some(expected - 1_002 + 5_000),
            "the creator is a holder like any other"
        );
    }
}
