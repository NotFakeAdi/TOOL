//! Wallet intelligence and the wallet graph.
//!
//! Per wallet, from observed trades only: trade count, closed round trips,
//! wins, realized PnL on SOL-quoted trades, entry market cap, mean hold,
//! preferred protocols, last activity and a behaviour class.
//!
//! Realized PnL is computed by the **same ledger crate** that settles our own
//! trades (FIFO lots in `tool_ledger::PositionBook`), so a leader's record
//! and ours are measured identically. Units sold that were bought before
//! observation have no cost basis and realize nothing.
//!
//! The graph keeps two kinds of edge apart:
//! - **observed**: a funding transfer decoded from a transaction, or two
//!   wallets trading the same mint in the same slot;
//! - **inferred**: clusters, derived from observed edges by explicit rules
//!   (a funding edge, or repeated same-slot co-trading). A cluster carries
//!   the evidence that formed it.
//!
//! [`score`](mod@score) ranks wallets deterministically from these facts alone and
//! renders every component in plain English.

pub mod score;

use std::collections::{BTreeMap, BTreeSet};

use tool_ledger::PositionBook;
use tool_types::{ProtocolId, Pubkey, Side, Slot, WalletClass, WalletFacts, WalletId};

pub use score::{Component, ScoreWeights, WalletScore, leaders, score};

/// Every observed wallet's lots live in its own book under this id.
const BOOK_WALLET: WalletId = WalletId(0);

/// Identifies a cluster of wallets believed to be one actor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClusterId(pub u64);

/// A funding transfer, observed on chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FundingEdge {
    /// Sender.
    pub from: Pubkey,
    /// Receiver.
    pub to: Pubkey,
    /// Lamports.
    pub lamports: u64,
    /// Slot.
    pub slot: Slot,
}

/// Co-trading evidence between two wallets, observed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CoTradeStats {
    /// Same mint, same slot, same side.
    pub same_slot_trades: u32,
    /// Distinct mints both traded.
    pub shared_mints: u32,
}

/// Why two wallets were placed in one cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evidence {
    /// A funding transfer at or above the threshold.
    Funding(FundingEdge),
    /// Repeated same-slot co-trading.
    CoTrading {
        /// First wallet.
        a: Pubkey,
        /// Second wallet.
        b: Pubkey,
        /// Same-slot trades.
        same_slot_trades: u32,
    },
}

/// One observed trade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TradeObservation {
    /// Trader.
    pub wallet: Pubkey,
    /// Mint.
    pub mint: Pubkey,
    /// Pool.
    pub pool: Pubkey,
    /// Protocol.
    pub protocol: ProtocolId,
    /// Direction.
    pub side: Side,
    /// Base units.
    pub base: u64,
    /// Lamports (SOL-quoted trades only).
    pub lamports: u64,
    /// Slot.
    pub slot: Slot,
    /// Pool market cap in lamports at the trade, when known.
    pub market_cap: Option<u128>,
    /// Slot the mint launched, when observed.
    pub launched: Option<Slot>,
}

/// Rules turning observations into inferences.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphConfig {
    /// Funding at or above this links two wallets.
    pub funding_link_lamports: u64,
    /// This many same-slot co-trades link two wallets.
    pub co_trade_link: u32,
    /// Buys within this many slots of launch count as sniping.
    pub snipe_window_slots: u64,
    /// Mean hold below this is scalping.
    pub scalp_hold_slots: u64,
    /// Mean hold above this is holding.
    pub hold_slots: u64,
    /// Closed round trips needed to classify at all.
    pub min_closed_to_classify: u32,
}

#[derive(Clone, Debug, Default)]
struct Wallet {
    trades: u32,
    closed: u32,
    wins: u32,
    realized: i128,
    closed_cost: u128,
    hold_sum: u128,
    last: Option<Slot>,
    book: PositionBook,
    protocols: BTreeMap<ProtocolId, u32>,
    buys: u32,
    snipes: u32,
    entry_caps: Vec<u128>,
    same_slot_round_trips: u32,
    last_buy: BTreeMap<Pubkey, Slot>,
}

/// Extended per-wallet report for the dashboard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalletReport {
    /// Core facts.
    pub facts: WalletFacts,
    /// Protocols by trade count, descending.
    pub protocols: Vec<(ProtocolId, u32)>,
    /// Median entry market cap, lamports, over buys where it was known.
    pub median_entry_market_cap: Option<u128>,
    /// Win rate over closed round trips, bps; `None` with none closed.
    pub win_rate_bps: Option<u16>,
    /// Realized PnL over closed cost, bps; `None` with none closed.
    pub roi_bps: Option<i64>,
    /// Funders observed.
    pub funded_by: Vec<FundingEdge>,
    /// Cluster, when inferred.
    pub cluster: Option<ClusterId>,
}

/// The wallet graph.
#[derive(Clone, Debug)]
pub struct WalletGraph {
    config: GraphConfig,
    wallets: BTreeMap<Pubkey, Wallet>,
    funding: Vec<FundingEdge>,
    /// (mint, slot, side) → traders.
    slot_trades: BTreeMap<(Pubkey, Slot, bool), BTreeSet<Pubkey>>,
    co: BTreeMap<(Pubkey, Pubkey), CoTradeStats>,
    mints_of: BTreeMap<Pubkey, BTreeSet<Pubkey>>,
}

fn pair(a: Pubkey, b: Pubkey) -> (Pubkey, Pubkey) {
    if a <= b { (a, b) } else { (b, a) }
}

impl WalletGraph {
    /// An empty graph.
    #[must_use]
    pub fn new(config: GraphConfig) -> Self {
        Self {
            config,
            wallets: BTreeMap::new(),
            funding: Vec::new(),
            slot_trades: BTreeMap::new(),
            co: BTreeMap::new(),
            mints_of: BTreeMap::new(),
        }
    }

    /// Record a trade.
    pub fn trade(&mut self, t: &TradeObservation) {
        let buy = t.side == Side::Buy;
        let w = self.wallets.entry(t.wallet).or_default();
        w.trades += 1;
        w.last = Some(w.last.map_or(t.slot, |l| l.max(t.slot)));
        *w.protocols.entry(t.protocol).or_default() += 1;
        if buy {
            w.buys += 1;
            if let Some(l) = t.launched
                && t.slot.0.saturating_sub(l.0) <= self.config.snipe_window_slots
            {
                w.snipes += 1;
            }
            if let Some(cap) = t.market_cap {
                w.entry_caps.push(cap);
            }
            w.last_buy.insert(t.pool, t.slot);
            w.book.apply_trade(
                BOOK_WALLET,
                t.mint,
                Side::Buy,
                i128::from(t.base),
                -i128::from(t.lamports),
                t.slot,
            );
        } else {
            if w.last_buy.get(&t.pool) == Some(&t.slot) {
                w.same_slot_round_trips += 1;
            }
            // Sells of units bought before observation have no cost basis:
            // not a closed round trip, not PnL (the ledger's own rule).
            if let Some((_, cost_before, oldest)) = w.book.position(BOOK_WALLET, &t.mint) {
                let (pnl, _) = w.book.apply_trade(
                    BOOK_WALLET,
                    t.mint,
                    Side::Sell,
                    -i128::from(t.base),
                    i128::from(t.lamports),
                    t.slot,
                );
                let cost_after = w
                    .book
                    .position(BOOK_WALLET, &t.mint)
                    .map_or(0, |(_, cost, _)| cost);
                w.closed += 1;
                if pnl > 0 {
                    w.wins += 1;
                }
                w.realized += pnl;
                w.closed_cost += cost_before - cost_after;
                w.hold_sum += u128::from(t.slot.0.saturating_sub(oldest.0));
            }
        }
        self.mints_of.entry(t.wallet).or_default().insert(t.mint);
        let others = self.slot_trades.entry((t.mint, t.slot, buy)).or_default();
        let peers: Vec<Pubkey> = others.iter().copied().filter(|o| *o != t.wallet).collect();
        others.insert(t.wallet);
        for peer in peers {
            self.co
                .entry(pair(peer, t.wallet))
                .or_default()
                .same_slot_trades += 1;
        }
    }

    /// Record an observed funding transfer.
    pub fn funding(&mut self, edge: FundingEdge) {
        self.funding.push(edge);
    }

    /// Drop per-slot co-trade buckets older than `before` (bounded memory).
    pub fn prune(&mut self, before: Slot) {
        self.slot_trades.retain(|(_, s, _), _| *s >= before);
    }

    fn class(&self, w: &Wallet) -> WalletClass {
        let c = &self.config;
        if w.closed < c.min_closed_to_classify {
            return WalletClass::Undetermined;
        }
        if w.same_slot_round_trips * 2 >= w.closed {
            return WalletClass::Arbitrageur;
        }
        if w.buys > 0 && w.snipes * 2 >= w.buys {
            return WalletClass::Sniper;
        }
        let mean = w.hold_sum / u128::from(w.closed.max(1));
        if mean < u128::from(c.scalp_hold_slots) {
            WalletClass::Scalper
        } else if mean > u128::from(c.hold_slots) {
            WalletClass::Holder
        } else {
            WalletClass::Undetermined
        }
    }

    /// Facts for a wallet.
    #[must_use]
    pub fn facts(&self, wallet: &Pubkey) -> Option<WalletFacts> {
        let w = self.wallets.get(wallet)?;
        Some(WalletFacts {
            wallet: *wallet,
            trades: w.trades,
            closed: w.closed,
            wins: w.wins,
            realized_pnl_lamports: (w.closed > 0).then_some(w.realized),
            closed_cost_lamports: w.closed_cost,
            mean_hold_slots: (w.closed > 0)
                .then(|| u64::try_from(w.hold_sum / u128::from(w.closed)).unwrap_or(u64::MAX)),
            last_trade_slot: w.last,
            class: self.class(w),
        })
    }

    /// Co-trading evidence between two wallets.
    #[must_use]
    pub fn co_trading(&self, a: &Pubkey, b: &Pubkey) -> CoTradeStats {
        let mut stats = self.co.get(&pair(*a, *b)).copied().unwrap_or_default();
        if let (Some(x), Some(y)) = (self.mints_of.get(a), self.mints_of.get(b)) {
            stats.shared_mints = u32::try_from(x.intersection(y).count()).unwrap_or(u32::MAX);
        }
        stats
    }

    /// Clusters inferred from observed edges, each with its evidence. Only
    /// multi-wallet clusters are returned; ids are the smallest member's
    /// leading bytes, stable across runs over the same observations.
    #[must_use]
    pub fn clusters(&self) -> Vec<(ClusterId, BTreeSet<Pubkey>, Vec<Evidence>)> {
        let mut parent: BTreeMap<Pubkey, Pubkey> = BTreeMap::new();
        fn find(parent: &mut BTreeMap<Pubkey, Pubkey>, x: Pubkey) -> Pubkey {
            let p = *parent.entry(x).or_insert(x);
            if p == x {
                return x;
            }
            let root = find(parent, p);
            parent.insert(x, root);
            root
        }
        let mut evidence: Vec<(Pubkey, Pubkey, Evidence)> = Vec::new();
        for e in &self.funding {
            if e.lamports >= self.config.funding_link_lamports {
                evidence.push((e.from, e.to, Evidence::Funding(*e)));
            }
        }
        for ((a, b), s) in &self.co {
            if s.same_slot_trades >= self.config.co_trade_link {
                evidence.push((
                    *a,
                    *b,
                    Evidence::CoTrading {
                        a: *a,
                        b: *b,
                        same_slot_trades: s.same_slot_trades,
                    },
                ));
            }
        }
        for (a, b, _) in &evidence {
            let (ra, rb) = (find(&mut parent, *a), find(&mut parent, *b));
            if ra != rb {
                let (lo, hi) = if ra < rb { (ra, rb) } else { (rb, ra) };
                parent.insert(hi, lo);
            }
        }
        let keys: Vec<Pubkey> = parent.keys().copied().collect();
        let mut groups: BTreeMap<Pubkey, BTreeSet<Pubkey>> = BTreeMap::new();
        for k in keys {
            let r = find(&mut parent, k);
            groups.entry(r).or_default().insert(k);
        }
        groups
            .into_iter()
            .filter(|(_, m)| m.len() > 1)
            .map(|(root, members)| {
                let ev = evidence
                    .iter()
                    .filter(|(a, _, _)| members.contains(a))
                    .map(|(_, _, e)| *e)
                    .collect();
                let b = root.as_bytes();
                let id = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
                (ClusterId(id), members, ev)
            })
            .collect()
    }

    /// The inferred cluster of a wallet.
    #[must_use]
    pub fn cluster_of(&self, wallet: &Pubkey) -> Option<ClusterId> {
        self.clusters()
            .into_iter()
            .find(|(_, m, _)| m.contains(wallet))
            .map(|(id, _, _)| id)
    }

    /// Full report for a wallet.
    #[must_use]
    pub fn report(&self, wallet: &Pubkey) -> Option<WalletReport> {
        let facts = self.facts(wallet)?;
        let w = &self.wallets[wallet];
        let mut protocols: Vec<(ProtocolId, u32)> =
            w.protocols.iter().map(|(p, n)| (*p, *n)).collect();
        protocols.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let mut caps = w.entry_caps.clone();
        caps.sort_unstable();
        Some(WalletReport {
            win_rate_bps: (facts.closed > 0).then(|| {
                u16::try_from(u64::from(facts.wins) * 10_000 / u64::from(facts.closed))
                    .unwrap_or(10_000)
            }),
            roi_bps: (w.closed_cost > 0).then(|| {
                i64::try_from(
                    w.realized * 10_000 / i128::try_from(w.closed_cost).unwrap_or(i128::MAX),
                )
                .unwrap_or(0)
            }),
            median_entry_market_cap: caps.get(caps.len() / 2).copied(),
            funded_by: self
                .funding
                .iter()
                .filter(|e| e.to == *wallet)
                .copied()
                .collect(),
            cluster: self.cluster_of(wallet),
            protocols,
            facts,
        })
    }

    /// Wallets observed.
    pub fn wallets(&self) -> impl Iterator<Item = &Pubkey> {
        self.wallets.keys()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> GraphConfig {
        GraphConfig {
            funding_link_lamports: 1_000_000_000,
            co_trade_link: 3,
            snipe_window_slots: 5,
            scalp_hold_slots: 150,
            hold_slots: 216_000,
            min_closed_to_classify: 2,
        }
    }

    fn t(
        wallet: u8,
        mint: u8,
        side: Side,
        base: u64,
        lamports: u64,
        slot: u64,
    ) -> TradeObservation {
        TradeObservation {
            wallet: Pubkey::new([wallet; 32]),
            mint: Pubkey::new([mint; 32]),
            pool: Pubkey::new([mint + 100; 32]),
            protocol: ProtocolId::PumpFun,
            side,
            base,
            lamports,
            slot: Slot(slot),
            market_cap: Some(u128::from(slot)),
            launched: Some(Slot(0)),
        }
    }

    #[test]
    fn realized_pnl_wins_and_holds_come_from_closed_round_trips_only() {
        let mut g = WalletGraph::new(cfg());
        let w = Pubkey::new([1; 32]);
        g.trade(&t(1, 9, Side::Sell, 10, 10, 1));
        assert_eq!(
            g.facts(&w).unwrap().realized_pnl_lamports,
            None,
            "no basis, no PnL"
        );
        g.trade(&t(1, 9, Side::Buy, 100, 1_000, 10));
        g.trade(&t(1, 9, Side::Sell, 50, 800, 20));
        g.trade(&t(1, 9, Side::Sell, 50, 400, 40));
        let f = g.facts(&w).unwrap();
        assert_eq!((f.trades, f.closed, f.wins), (4, 2, 1));
        assert_eq!(f.realized_pnl_lamports, Some(200));
        assert_eq!(f.mean_hold_slots, Some(20));
        assert_eq!(f.class, WalletClass::Scalper);
        let r = g.report(&w).unwrap();
        assert_eq!((r.win_rate_bps, r.roi_bps), (Some(5_000), Some(2_000)));
    }

    #[test]
    fn a_leaders_pnl_and_ours_come_from_the_same_ledger_rule() {
        use tool_ledger::{SettlementRecord, WalletEffects};

        // One fixture, two paths: the wallet graph (a leader's record) and
        // our own settlement (SettlementRecord → ledger). Multiple lots,
        // partial sales, and a sale of units bought before observation.
        let trades = [
            (Side::Sell, 30u64, 900u64), // untracked units: no basis
            (Side::Buy, 100, 1_000),
            (Side::Buy, 50, 1_000),
            (Side::Sell, 120, 2_400),
            (Side::Buy, 10, 300),
            (Side::Sell, 90, 1_000), // more than held: 40 tracked of 90
        ];
        let mut g = WalletGraph::new(cfg());
        let mut records = Vec::new();
        for (i, (side, base, lamports)) in trades.iter().enumerate() {
            let slot = 10 * (i as u64 + 1);
            g.trade(&t(1, 9, *side, *base, *lamports, slot));
            let (units, sol) = match side {
                Side::Buy => (i128::from(*base), -i128::from(*lamports)),
                Side::Sell => (-i128::from(*base), i128::from(*lamports)),
            };
            records.push(SettlementRecord {
                wallet: WalletId(1),
                legs: vec![(Pubkey::new([9; 32]), *side)],
                effects: WalletEffects {
                    signature: tool_types::Signature::new([u8::try_from(i).unwrap(); 64]),
                    slot: Slot(slot),
                    failed: false,
                    sol_delta: sol,
                    fee: 0,
                    tips: 0,
                    rent_deposits: 0,
                    rent_reclaimed: 0,
                    trade_sol: sol,
                    tokens: BTreeMap::from([(Pubkey::new([9; 32]), units)]),
                },
            });
        }
        let ours = tool_ledger::store::replay(&records).report(&BTreeMap::new());
        let theirs = g.facts(&Pubkey::new([1; 32])).unwrap();
        assert_eq!(theirs.realized_pnl_lamports, Some(ours.realized));
        // FIFO by hand: lots 100@10 and 50@20. Sell 120 for 2_400:
        // cost 1_000 + 20×20 = 1_400 → +1_000. Buy 10@30. Sell 90 with 40
        // tracked (30@20 + 10@30 = 900 cost) for 40/90 × 1_000 = 444 → −456.
        assert_eq!(ours.realized, 1_000 - 456);
    }

    #[test]
    fn clusters_form_from_funding_or_repeated_co_trading_with_evidence() {
        let mut g = WalletGraph::new(cfg());
        g.funding(FundingEdge {
            from: Pubkey::new([1; 32]),
            to: Pubkey::new([2; 32]),
            lamports: 2_000_000_000,
            slot: Slot(1),
        });
        g.funding(FundingEdge {
            from: Pubkey::new([1; 32]),
            to: Pubkey::new([5; 32]),
            lamports: 10,
            slot: Slot(1),
        });
        for s in 0..3 {
            g.trade(&t(3, 9, Side::Buy, 1, 1, 100 + s));
            g.trade(&t(4, 9, Side::Buy, 1, 1, 100 + s));
        }
        let clusters = g.clusters();
        assert_eq!(clusters.len(), 2);
        assert!(
            clusters
                .iter()
                .all(|(_, m, e)| m.len() == 2 && e.len() == 1)
        );
        assert_eq!(
            g.cluster_of(&Pubkey::new([5; 32])),
            None,
            "small funding is not evidence"
        );
        assert_eq!(
            g.co_trading(&Pubkey::new([3; 32]), &Pubkey::new([4; 32]))
                .same_slot_trades,
            3
        );
        assert_eq!(
            g.cluster_of(&Pubkey::new([2; 32])),
            g.cluster_of(&Pubkey::new([1; 32]))
        );
    }

    #[test]
    fn snipers_and_arbitrageurs_are_classified_by_behaviour() {
        let mut g = WalletGraph::new(cfg());
        for m in 0..2 {
            g.trade(&t(7, m, Side::Buy, 10, 10, 2));
            g.trade(&t(7, m, Side::Sell, 10, 20, 500));
            g.trade(&t(8, m, Side::Buy, 10, 10, 1_000));
            g.trade(&t(8, m, Side::Sell, 10, 11, 1_000));
        }
        assert_eq!(
            g.facts(&Pubkey::new([7; 32])).unwrap().class,
            WalletClass::Sniper
        );
        assert_eq!(
            g.facts(&Pubkey::new([8; 32])).unwrap().class,
            WalletClass::Arbitrageur
        );
    }
}
