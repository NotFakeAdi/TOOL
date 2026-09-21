//! A deterministic market view for strategy tests.
//!
//! Quotes follow a fixed price so expectations are exact: buying spends
//! lamports at 1 000 000 per base unit; selling returns 1 lamport per unit
//! unless a pool-specific sell rate is set.

use std::collections::BTreeMap;

use tool_types::{
    Certainty, EventKey, EventKind, EventProvenance, MarketEvent, MarketPayload, PoolFacts,
    PositionFacts, ProtocolId, Pubkey, QuoteFacts, Side, Signature, Slot, SourceId, TokenFacts,
    Tristate, WalletFacts, WalletId,
};

use crate::MarketView;

pub struct FakeView {
    pub slot: Slot,
    pub lag: Option<u64>,
    pub pools: BTreeMap<Pubkey, PoolFacts>,
    pub positions: BTreeMap<(WalletId, Pubkey), PositionFacts>,
    pub tokens: BTreeMap<Pubkey, TokenFacts>,
    pub wallets: BTreeMap<Pubkey, WalletFacts>,
    pub clusters: BTreeMap<Pubkey, u64>,
    /// Lamports per base unit when buying, per pool (default 1 000 000).
    pub buy_price: BTreeMap<Pubkey, u64>,
    /// Lamports per base unit when selling, per pool (default 1).
    pub sell_price: BTreeMap<Pubkey, u64>,
    pub rent: Option<u64>,
}

pub fn pool_of(mint: Pubkey) -> Pubkey {
    let mut b = *mint.as_bytes();
    b[31] ^= 0xFF;
    Pubkey::new(b)
}

pub fn pool_facts(mint: Pubkey, quote: Pubkey) -> PoolFacts {
    PoolFacts {
        protocol: ProtocolId::PumpFun,
        pool: pool_of(mint),
        base_mint: mint,
        quote_mint: quote,
        base_reserve: 1_000_000_000,
        quote_reserve: 30_000_000_000,
        base_decimals: 6,
        quote_decimals: 9,
        base_supply: 1_000_000_000_000,
        market_cap_quote: Some(30_000_000_000),
        tradable: true,
        sellable: Tristate::Yes,
        mint_authority: false,
        freeze_authority: false,
        transfer_fee_bps: Some(0),
        base_token_2022: false,
        slot: Slot(1),
    }
}

fn provenance(slot: u64) -> EventProvenance {
    EventProvenance {
        source_id: SourceId::Fixture,
        certainty: Certainty::Processed,
        slot: Slot(slot),
        write_version: None,
        recv_millis: 0,
    }
}

fn signature(n: u64) -> Signature {
    let mut b = [0u8; 64];
    b[..8].copy_from_slice(&n.to_le_bytes());
    Signature::new(b)
}

pub fn launch(mint: Pubkey, creator: Option<Pubkey>, slot: u64, sig: u64) -> MarketEvent {
    MarketEvent {
        key: EventKey {
            kind: EventKind::PoolCreated,
            signature: signature(sig),
            index: 0,
        },
        provenance: provenance(slot),
        payload: MarketPayload::PoolCreated {
            protocol: ProtocolId::PumpFun,
            pool: pool_of(mint),
            base_mint: mint,
            quote_mint: Pubkey::new([6; 32]),
            creator,
        },
    }
}

/// A swap: `buy` from the trader's side, with base and quote amounts.
pub fn swap(
    trader: Pubkey,
    mint: Pubkey,
    buy: bool,
    base: u64,
    quote: u64,
    slot: u64,
    sig: u64,
) -> MarketEvent {
    MarketEvent {
        key: EventKey {
            kind: EventKind::Swap,
            signature: signature(sig),
            index: 0,
        },
        provenance: provenance(slot),
        payload: MarketPayload::Swap {
            protocol: ProtocolId::PumpFun,
            pool: pool_of(mint),
            trader,
            base_in: tool_types::Amount::new(base, 6),
            quote_in: tool_types::Amount::new(quote, 9),
            base_is_input: !buy,
        },
    }
}

impl FakeView {
    pub fn new(slot: u64) -> Self {
        Self {
            slot: Slot(slot),
            lag: Some(0),
            pools: BTreeMap::new(),
            positions: BTreeMap::new(),
            tokens: BTreeMap::new(),
            wallets: BTreeMap::new(),
            clusters: BTreeMap::new(),
            buy_price: BTreeMap::new(),
            sell_price: BTreeMap::new(),
            rent: Some(0),
        }
    }

    pub fn with_pool(mut self, facts: PoolFacts) -> Self {
        self.pools.insert(facts.pool, facts);
        self
    }
}

impl MarketView for FakeView {
    fn slot(&self) -> Slot {
        self.slot
    }

    fn holds_position(&self, mint: &Pubkey) -> bool {
        self.positions.keys().any(|(_, m)| m == mint)
    }

    fn stream_lag_slots(&self) -> Option<u64> {
        self.lag
    }

    fn pool(&self, pool: &Pubkey) -> Option<PoolFacts> {
        self.pools.get(pool).cloned()
    }

    fn pools_for_mint(&self, mint: &Pubkey) -> Vec<PoolFacts> {
        self.pools
            .values()
            .filter(|p| p.base_mint == *mint)
            .cloned()
            .collect()
    }

    fn quote(
        &self,
        pool: &Pubkey,
        side: Side,
        amount_in: u64,
        slippage_bps: u16,
    ) -> Option<QuoteFacts> {
        let facts = self.pools.get(pool)?;
        let amount_out = match side {
            Side::Buy => amount_in / self.buy_price.get(pool).copied().unwrap_or(1_000_000),
            Side::Sell => amount_in.checked_mul(self.sell_price.get(pool).copied().unwrap_or(1))?,
        };
        Some(QuoteFacts {
            pool: *pool,
            side,
            amount_in,
            amount_out,
            guard_limit: u64::try_from(
                u128::from(amount_out) * u128::from(10_000 - slippage_bps) / 10_000,
            )
            .ok()?,
            protocol_fees: 0,
            fee_mint: facts.quote_mint,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            pool_slot: facts.slot,
        })
    }

    fn token(&self, mint: &Pubkey) -> TokenFacts {
        self.tokens.get(mint).cloned().unwrap_or(TokenFacts {
            mint: *mint,
            ..TokenFacts::default()
        })
    }

    fn position(&self, wallet: WalletId, mint: &Pubkey) -> Option<PositionFacts> {
        self.positions.get(&(wallet, *mint)).copied()
    }

    fn wallet(&self, wallet: &Pubkey) -> Option<WalletFacts> {
        self.wallets.get(wallet).cloned()
    }

    fn wallet_cluster(&self, wallet: &Pubkey) -> Option<u64> {
        self.clusters.get(wallet).copied()
    }

    fn token_account_rent(&self, _wallet: WalletId, _mint: &Pubkey) -> Option<u64> {
        self.rent
    }
}
