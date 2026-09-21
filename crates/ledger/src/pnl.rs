//! FIFO lots and profit and loss.
//!
//! Cost basis is lamports of trade value only; fees, tips and transfer fees
//! are separate lines so each cost stays visible. Realized PnL is proceeds
//! minus the FIFO cost of the units sold. Unrealized PnL needs a mark; a
//! position without one is reported in `unpriced`, never valued at zero.

use std::collections::{BTreeMap, VecDeque};

use tool_types::{Pubkey, Side, Slot, WalletId};

/// Units bought together at one cost.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lot {
    /// Remaining base units.
    pub units: u128,
    /// Remaining cost basis, lamports (pro-rated as units are sold).
    pub cost: u128,
    /// Slot acquired.
    pub slot: Slot,
}

/// A mark: lamports per `per_units` base units, with its provenance slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MarkPrice {
    /// Lamports.
    pub lamports: u128,
    /// For this many base units.
    pub per_units: u128,
    /// Slot the price was observed.
    pub slot: Slot,
}

/// A position that cannot be valued.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unpriced {
    /// Wallet.
    pub wallet: WalletId,
    /// Mint.
    pub mint: Pubkey,
    /// Units held.
    pub units: u128,
    /// Cost basis held, lamports.
    pub cost: u128,
}

/// PnL for one position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PositionPnl {
    /// Wallet.
    pub wallet: WalletId,
    /// Mint.
    pub mint: Pubkey,
    /// Units held.
    pub units: u128,
    /// Cost basis held.
    pub cost: u128,
    /// Market value at the mark.
    pub value: u128,
    /// Unrealized PnL.
    pub unrealized: i128,
    /// The mark used.
    pub mark: MarkPrice,
}

/// A PnL report.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PnlReport {
    /// Realized trade PnL, lamports.
    pub realized: i128,
    /// Base + priority fees paid.
    pub fees: u128,
    /// Tips paid.
    pub tips: u128,
    /// Token-2022 transfer fees paid, in lamport value where known.
    pub transfer_fees: u128,
    /// Rent currently deposited in accounts (refundable).
    pub rent_deposited: i128,
    /// Priced open positions.
    pub positions: Vec<PositionPnl>,
    /// Positions without a price.
    pub unpriced: Vec<Unpriced>,
    /// Realized minus every cost line: the number that matters.
    pub net_realized: i128,
}

/// Sale that exceeded held units.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Oversold {
    /// Units requested.
    pub requested: u128,
    /// Units held.
    pub held: u128,
}

/// FIFO lots per wallet and mint, with cost lines.
#[derive(Clone, Debug, Default)]
pub struct PositionBook {
    lots: BTreeMap<(WalletId, Pubkey), VecDeque<Lot>>,
    realized: i128,
    fees: u128,
    tips: u128,
    transfer_fees: u128,
    rent: i128,
}

impl PositionBook {
    /// Record a buy of `units` for `cost` lamports of trade value.
    pub fn buy(&mut self, wallet: WalletId, mint: Pubkey, units: u128, cost: u128, slot: Slot) {
        if units == 0 {
            return;
        }
        self.lots
            .entry((wallet, mint))
            .or_default()
            .push_back(Lot { units, cost, slot });
    }

    /// Record a sale of `units` for `proceeds` lamports; returns realized PnL.
    ///
    /// # Errors
    /// [`Oversold`] if more units are sold than held — the ledger is wrong,
    /// which is a reconciliation failure, not something to guess past.
    pub fn sell(
        &mut self,
        wallet: WalletId,
        mint: Pubkey,
        units: u128,
        proceeds: u128,
    ) -> Result<i128, Oversold> {
        let lots = self.lots.entry((wallet, mint)).or_default();
        let held: u128 = lots.iter().map(|l| l.units).sum();
        if units > held {
            return Err(Oversold {
                requested: units,
                held,
            });
        }
        let mut remaining = units;
        let mut cost = 0u128;
        while remaining > 0 {
            let Some(lot) = lots.front_mut() else { break };
            let take = remaining.min(lot.units);
            // Pro-rate cost, rounding the consumed cost up so no cost basis
            // is ever silently dropped by truncation.
            let part = if take == lot.units {
                lot.cost
            } else {
                (lot.cost * take).div_ceil(lot.units)
            };
            cost += part;
            lot.units -= take;
            lot.cost -= part;
            remaining -= take;
            if lot.units == 0 {
                lots.pop_front();
            }
        }
        if lots.is_empty() {
            self.lots.remove(&(wallet, mint));
        }
        let pnl = i128::try_from(proceeds).unwrap_or(i128::MAX)
            - i128::try_from(cost).unwrap_or(i128::MAX);
        self.realized += pnl;
        Ok(pnl)
    }

    /// Realize a SOL result that has no lot behind it (several legs settled
    /// in one transaction, where the net SOL flow is the result).
    pub fn realize(&mut self, lamports: i128) {
        self.realized += lamports;
    }

    /// Record one trade from decoded deltas: `units` base delta (positive on
    /// buys) against `lamports` of trade value (negative when paying).
    /// Returns realized PnL and the change in open positions (+1 opened,
    /// −1 closed, 0 otherwise). A sale larger than the tracked position (units
    /// acquired outside this book, with no known cost) realizes only the
    /// tracked share, at its share of the proceeds; a sale of nothing tracked
    /// realizes nothing, rather than booking the whole proceeds as profit.
    pub fn apply_trade(
        &mut self,
        wallet: WalletId,
        mint: Pubkey,
        side: Side,
        units: i128,
        lamports: i128,
        slot: Slot,
    ) -> (i128, i8) {
        match side {
            Side::Buy if units > 0 => {
                let had = self.held(wallet, &mint) > 0;
                self.buy(
                    wallet,
                    mint,
                    units.unsigned_abs(),
                    lamports.unsigned_abs(),
                    slot,
                );
                (0, i8::from(!had))
            }
            Side::Sell if units < 0 => {
                let held = self.held(wallet, &mint);
                if held == 0 {
                    return (0, 0);
                }
                let requested = units.unsigned_abs();
                let sold = requested.min(held);
                let proceeds = lamports.max(0).unsigned_abs();
                // Proceeds of the tracked share, rounded down: untracked
                // units never lend their proceeds to tracked PnL.
                let proceeds = if sold == requested {
                    proceeds
                } else {
                    proceeds * sold / requested
                };
                let realized = self.sell(wallet, mint, sold, proceeds).unwrap_or(0);
                let closed = self.held(wallet, &mint) == 0;
                (realized, -i8::from(closed))
            }
            _ => (0, 0),
        }
    }

    /// Record costs.
    pub fn costs(&mut self, fee: u64, tip: u64, transfer_fee: u64, rent_net: i128) {
        self.fees += u128::from(fee);
        self.tips += u128::from(tip);
        self.transfer_fees += u128::from(transfer_fee);
        self.rent += rent_net;
    }

    /// Open positions count.
    #[must_use]
    pub fn open_positions(&self) -> usize {
        self.lots.len()
    }

    /// Units held.
    #[must_use]
    pub fn held(&self, wallet: WalletId, mint: &Pubkey) -> u128 {
        self.lots
            .get(&(wallet, *mint))
            .map_or(0, |l| l.iter().map(|x| x.units).sum())
    }

    /// Units, remaining cost and the oldest lot's slot for a position.
    #[must_use]
    pub fn position(&self, wallet: WalletId, mint: &Pubkey) -> Option<(u128, u128, Slot)> {
        let lots = self.lots.get(&(wallet, *mint))?;
        let first = lots.front()?;
        Some((
            lots.iter().map(|l| l.units).sum(),
            lots.iter().map(|l| l.cost).sum(),
            first.slot,
        ))
    }

    /// Every open (wallet, mint).
    pub fn open(&self) -> impl Iterator<Item = &(WalletId, Pubkey)> {
        self.lots.keys()
    }

    /// A report, valuing positions at the marks supplied.
    #[must_use]
    pub fn report(&self, marks: &BTreeMap<Pubkey, MarkPrice>) -> PnlReport {
        let mut report = PnlReport {
            realized: self.realized,
            fees: self.fees,
            tips: self.tips,
            transfer_fees: self.transfer_fees,
            rent_deposited: self.rent,
            ..PnlReport::default()
        };
        for ((wallet, mint), lots) in &self.lots {
            let units: u128 = lots.iter().map(|l| l.units).sum();
            let cost: u128 = lots.iter().map(|l| l.cost).sum();
            match marks.get(mint) {
                Some(mark) if mark.per_units > 0 => {
                    let value = mark.lamports * units / mark.per_units;
                    report.positions.push(PositionPnl {
                        wallet: *wallet,
                        mint: *mint,
                        units,
                        cost,
                        value,
                        unrealized: i128::try_from(value).unwrap_or(i128::MAX)
                            - i128::try_from(cost).unwrap_or(i128::MAX),
                        mark: *mark,
                    });
                }
                _ => report.unpriced.push(Unpriced {
                    wallet: *wallet,
                    mint: *mint,
                    units,
                    cost,
                }),
            }
        }
        let costs = i128::try_from(self.fees + self.tips + self.transfer_fees).unwrap_or(i128::MAX);
        report.net_realized = self.realized - costs;
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const W: WalletId = WalletId(1);
    const M: Pubkey = Pubkey::new([7; 32]);

    #[test]
    fn fifo_realizes_against_the_oldest_lots() {
        let mut book = PositionBook::default();
        book.buy(W, M, 100, 1_000, Slot(1));
        book.buy(W, M, 100, 3_000, Slot(2));
        assert_eq!(
            book.sell(W, M, 150, 3_000).unwrap(),
            3_000 - (1_000 + 1_500)
        );
        assert_eq!(book.held(W, &M), 50);
        assert_eq!(book.sell(W, M, 50, 2_000).unwrap(), 500);
        assert_eq!(book.open_positions(), 0);
        assert_eq!(
            book.sell(W, M, 1, 1),
            Err(Oversold {
                requested: 1,
                held: 0
            })
        );
    }

    #[test]
    fn unpriced_positions_are_reported_not_zeroed_and_costs_reduce_net() {
        let mut book = PositionBook::default();
        book.buy(W, M, 10, 500, Slot(1));
        book.buy(W, Pubkey::new([8; 32]), 5, 100, Slot(1));
        book.costs(5_000, 1_000, 0, 2_039_280);
        let marks = BTreeMap::from([(
            M,
            MarkPrice {
                lamports: 60,
                per_units: 1,
                slot: Slot(2),
            },
        )]);
        let r = book.report(&marks);
        assert_eq!(r.positions.len(), 1);
        assert_eq!(
            (r.positions[0].value, r.positions[0].unrealized),
            (600, 100)
        );
        assert_eq!(
            r.unpriced,
            vec![Unpriced {
                wallet: W,
                mint: Pubkey::new([8; 32]),
                units: 5,
                cost: 100
            }]
        );
        assert_eq!(r.net_realized, -6_000);
    }

    #[test]
    fn untracked_units_lend_no_proceeds_to_realized_pnl() {
        let mut book = PositionBook::default();
        // Nothing tracked: a sale books nothing, not its proceeds as profit.
        assert_eq!(
            book.apply_trade(W, M, Side::Sell, -100, 5_000, Slot(1)),
            (0, 0)
        );
        assert_eq!(book.report(&BTreeMap::new()).realized, 0);
        // 40 tracked at cost 400; 100 sold for 1_000: only 40/100 of the
        // proceeds belong to the tracked units.
        book.apply_trade(W, M, Side::Buy, 40, -400, Slot(2));
        assert_eq!(
            book.apply_trade(W, M, Side::Sell, -100, 1_000, Slot(3)),
            (400 - 400, -1)
        );
        assert_eq!(book.open_positions(), 0);
    }

    proptest! {
        /// Buying then selling everything realizes exactly proceeds − cost,
        /// whatever the split into lots and sales.
        #[test]
        fn total_realized_equals_total_proceeds_minus_total_cost(
            buys in proptest::collection::vec((1u64..1_000_000, 1u64..1_000_000_000), 1..10),
            cuts in proptest::collection::vec(1u64..1_000_000, 0..10),
        ) {
            let mut book = PositionBook::default();
            let mut units = 0u128;
            let mut cost = 0u128;
            for (u, c) in &buys {
                book.buy(W, M, u128::from(*u), u128::from(*c), Slot(1));
                units += u128::from(*u);
                cost += u128::from(*c);
            }
            let mut sold = 0u128;
            let mut proceeds = 0u128;
            let mut realized = 0i128;
            for cut in cuts {
                let take = u128::from(cut).min(units - sold);
                if take == 0 { break; }
                realized += book.sell(W, M, take, take * 3).unwrap();
                sold += take;
                proceeds += take * 3;
            }
            realized += book.sell(W, M, units - sold, 0).unwrap();
            prop_assert_eq!(realized, i128::try_from(proceeds).unwrap() - i128::try_from(cost).unwrap());
            prop_assert_eq!(book.open_positions(), 0);
        }
    }
}
