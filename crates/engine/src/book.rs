//! Positions and holdings as the engine believes them, from chain truth
//! (live) or from quoted fills with estimated costs (paper). The two are
//! separate books and are never mixed.

use std::collections::BTreeMap;

use tool_adapters::keys;
use tool_ledger::{Drift, Holdings, PnlReport, PositionBook, WalletEffects, reconcile};
use tool_market::state::{MarketState, PositionSource};
use tool_types::{PositionFacts, Pubkey, Side, Slot, WalletId};

use crate::builder::SPL_TOKEN_ACCOUNT_RENT;

/// Which book.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum BookKind {
    /// From chain truth.
    Live,
    /// From quotes and estimated costs; never reconciled against chain.
    Paper,
}

/// A book of holdings and positions.
#[derive(Debug)]
pub struct Book {
    /// Which kind.
    pub kind: BookKind,
    holdings: BTreeMap<WalletId, Holdings>,
    /// Lots and cost lines.
    pub positions: PositionBook,
    /// Fills recorded.
    pub fills: u64,
}

impl Book {
    /// An empty book.
    #[must_use]
    pub fn new(kind: BookKind) -> Self {
        Self {
            kind,
            holdings: BTreeMap::new(),
            positions: PositionBook::default(),
            fills: 0,
        }
    }

    /// Set a wallet's opening holdings (read from chain at startup).
    pub fn open_wallet(&mut self, wallet: WalletId, holdings: Holdings) {
        self.holdings.insert(wallet, holdings);
    }

    /// A wallet's holdings.
    #[must_use]
    pub fn holdings(&self, wallet: WalletId) -> Option<&Holdings> {
        self.holdings.get(&wallet)
    }

    /// A wallet's holdings, mutably (paper fills).
    pub fn holdings_mut(&mut self, wallet: WalletId) -> Option<&mut Holdings> {
        self.holdings.get_mut(&wallet)
    }

    /// Apply a landed transaction's decoded effects for one leg's mint.
    /// Returns realized PnL (sells) and the position change.
    pub fn apply_effects(
        &mut self,
        wallet: WalletId,
        mint: Pubkey,
        side: Side,
        effects: &WalletEffects,
    ) -> (i128, i8) {
        self.apply_holdings_and_costs(wallet, effects);
        let units = effects.tokens.get(&mint).copied().unwrap_or(0);
        let lamports = effects.trade_sol_including_wsol();
        self.fills += 1;
        self.record_trade(wallet, mint, side, units, lamports, effects.slot)
    }

    /// Apply a transaction's balance changes and cost lines, without trades.
    pub fn apply_holdings_and_costs(&mut self, wallet: WalletId, effects: &WalletEffects) {
        if let Some(h) = self.holdings.get_mut(&wallet) {
            h.apply(effects);
        }
        self.positions.costs(
            effects.fee,
            effects.tips,
            0,
            i128::from(effects.rent_deposits) - i128::from(effects.rent_reclaimed),
        );
    }

    /// Record a trade: `units` base delta (positive on buys) against
    /// `lamports` (negative when paying).
    pub fn record_trade(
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
                let had = self.positions.held(wallet, &mint) > 0;
                self.positions.buy(
                    wallet,
                    mint,
                    units.unsigned_abs(),
                    lamports.unsigned_abs(),
                    slot,
                );
                (0, i8::from(!had))
            }
            Side::Sell if units < 0 => {
                let sold = units.unsigned_abs().min(self.positions.held(wallet, &mint));
                let realized = self
                    .positions
                    .sell(wallet, mint, sold, lamports.max(0).unsigned_abs())
                    .unwrap_or(0);
                let closed = self.positions.held(wallet, &mint) == 0;
                (realized, -i8::from(closed))
            }
            _ => (0, 0),
        }
    }

    /// Record estimated costs of a paper fill.
    pub fn paper_costs(&mut self, fee: u64, tip: u64, rent: u64) {
        self.positions.costs(fee, tip, 0, i128::from(rent));
    }

    /// Compare with chain holdings.
    #[must_use]
    pub fn drift(&self, wallet: WalletId, chain: &Holdings) -> Vec<Drift> {
        self.holdings
            .get(&wallet)
            .map_or_else(Vec::new, |h| reconcile(h, chain))
    }

    /// A PnL report with marks from current state.
    #[must_use]
    pub fn report(&self, marks: &BTreeMap<Pubkey, tool_ledger::MarkPrice>) -> PnlReport {
        self.positions.report(marks)
    }
}

/// A book as a strategy position source, with account existence from state.
pub struct Positions<'a> {
    /// The book.
    pub book: &'a Book,
    /// State, for token-account existence.
    pub state: &'a MarketState,
    /// Wallet addresses.
    pub wallets: &'a BTreeMap<WalletId, Pubkey>,
}

impl PositionSource for Positions<'_> {
    fn position(&self, wallet: WalletId, mint: &Pubkey) -> Option<PositionFacts> {
        self.book
            .positions
            .position(wallet, mint)
            .map(|(units, cost, slot)| PositionFacts {
                units,
                cost_lamports: cost,
                opened_slot: slot,
            })
    }

    fn token_account_rent(&self, wallet: WalletId, mint: &Pubkey) -> Option<u64> {
        let owner = self.wallets.get(&wallet)?;
        let mint_account = self.state.account(mint)?;
        let program = mint_account.owner;
        let ata = tool_adapters::pda::associated_token_account(owner, mint, &program)?;
        if self.state.account(&ata).is_some() {
            return Some(0);
        }
        // Token-2022 account sizes depend on the mint's extensions: unknown.
        (program == keys::TOKEN_PROGRAM).then_some(SPL_TOKEN_ACCOUNT_RENT)
    }

    fn holds(&self, mint: &Pubkey) -> bool {
        self.book.positions.open().any(|(_, m)| m == mint)
    }
}
