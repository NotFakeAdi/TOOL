//! Accounting from chain truth: wallet effects, lots, PnL and reconciliation.
//!
//! Nothing here uses a quoted number. A transaction's effect on a wallet is
//! decoded from the transaction itself — balance snapshots, the fee the
//! runtime charged, and system instructions — and split into:
//!
//! | component | source |
//! |---|---|
//! | base + priority fee | `meta.fee` (the wallet pays it only as fee payer) |
//! | tips | decoded system transfers from the wallet to a tip account |
//! | rent deposits | decoded system creations/transfers from the wallet into a new token account the wallet owns (refundable, so an asset, not an expense); lamports into accounts others own (vaults, program state) are trade value |
//! | rent reclaimed | accounts the wallet owned that closed (lamports returned) |
//! | trade value | the remainder of the wallet's SOL change |
//! | token deltas | pre/post token balances owned by the wallet, wSOL included |
//!
//! PnL uses FIFO lots with cost basis in lamports. A position with no price
//! is reported as unpriced, never as zero. Reconciliation compares what the
//! ledger believes a wallet holds with what the chain says; any drift for a
//! live wallet is a halt condition.

pub mod pnl;
pub mod store;

use std::collections::BTreeMap;

use thiserror::Error;
use tool_chain_tx::ChainTransaction;
use tool_types::programs::{SYSTEM_PROGRAM, decode_system_transfer};
use tool_types::tx::Instruction;
use tool_types::{Pubkey, Signature, Slot};

pub use pnl::{Lot, MarkPrice, PnlReport, PositionBook, PositionPnl, Unpriced};
pub use store::{LedgerStore, SettlementRecord, StoreError};

/// `So11111111111111111111111111111111111111112`, whose token balances are
/// SOL value.
pub const WSOL_MINT: Pubkey = Pubkey::new([
    6, 155, 136, 87, 254, 171, 129, 132, 251, 104, 127, 99, 70, 24, 192, 53, 218, 196, 57, 220, 26,
    235, 59, 85, 152, 160, 240, 0, 0, 0, 0, 1,
]);

/// Accounting failures.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum LedgerError {
    /// The wallet is not in the transaction.
    #[error("wallet {0:?} does not appear in the transaction")]
    WalletNotInTransaction(Pubkey),
    /// The transaction lacks data needed to account for it.
    #[error("transaction lacks {0}")]
    Incomplete(&'static str),
    /// Arithmetic overflowed.
    #[error("arithmetic overflow in {0}")]
    Overflow(&'static str),
}

/// How one transaction changed one wallet, decoded from chain truth.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalletEffects {
    /// The transaction.
    pub signature: Signature,
    /// Slot.
    pub slot: Slot,
    /// Whether it failed (a failed transaction still pays its fee).
    pub failed: bool,
    /// Net SOL change of the wallet account, lamports.
    pub sol_delta: i128,
    /// Fee charged, when this wallet paid it.
    pub fee: u64,
    /// Tips sent to tip accounts.
    pub tips: u64,
    /// Lamports moved into accounts created in this transaction.
    pub rent_deposits: u64,
    /// Lamports returned from closed accounts the wallet owned.
    pub rent_reclaimed: u64,
    /// SOL value exchanged in trades: `sol_delta + fee + tips +
    /// rent_deposits − rent_reclaimed` (negative when the wallet spent).
    pub trade_sol: i128,
    /// Net token change per mint in accounts owned by the wallet, wSOL
    /// included (wSOL is SOL value held as a token).
    pub tokens: BTreeMap<Pubkey, i128>,
}

impl WalletEffects {
    /// Trade value including wrapped SOL: native trade SOL plus the wSOL
    /// token delta.
    #[must_use]
    pub fn trade_sol_including_wsol(&self) -> i128 {
        self.trade_sol + self.tokens.get(&WSOL_MINT).copied().unwrap_or(0)
    }
}

fn all_instructions(tx: &ChainTransaction) -> Result<Vec<Instruction>, LedgerError> {
    let invocations = tx
        .invocations()
        .map_err(|_| LedgerError::Incomplete("inner instructions"))?;
    Ok(invocations
        .into_iter()
        .map(|inv| Instruction {
            program_id: inv.program_id,
            accounts: inv
                .account_indices
                .iter()
                .map(|i| {
                    let i = usize::from(*i);
                    tool_types::tx::AccountMeta {
                        pubkey: tx.account_keys[i],
                        is_signer: false,
                        is_writable: false,
                    }
                })
                .collect(),
            data: inv.data.to_vec(),
        })
        .collect())
}

/// Lamports a system `CreateAccount` moves: `(from, new, lamports)`.
fn decode_create_account(ix: &Instruction) -> Option<(Pubkey, Pubkey, u64)> {
    if ix.program_id != SYSTEM_PROGRAM || ix.data.len() < 52 {
        return None;
    }
    if u32::from_le_bytes(ix.data[..4].try_into().ok()?) != 0 {
        return None;
    }
    let lamports = u64::from_le_bytes(ix.data[4..12].try_into().ok()?);
    Some((
        ix.accounts.first()?.pubkey,
        ix.accounts.get(1)?.pubkey,
        lamports,
    ))
}

fn wallet_token_account_mint(
    tx: &ChainTransaction,
    account: &Pubkey,
    wallet: &Pubkey,
) -> Option<Pubkey> {
    let index = u8::try_from(tx.index_of(account)?).ok()?;
    tx.meta
        .post_token_balances
        .iter()
        .find(|b| b.account_index == index && b.owner == Some(*wallet))
        .map(|b| b.mint)
}

/// Decode what `tx` did to `wallet`.
///
/// # Errors
/// [`LedgerError`] when the wallet is absent or the transaction lacks the
/// inner instructions needed to attribute transfers.
pub fn wallet_effects(
    tx: &ChainTransaction,
    wallet: &Pubkey,
    tip_accounts: &[Pubkey],
) -> Result<WalletEffects, LedgerError> {
    let (pre, post) = tx
        .lamports(wallet)
        .ok_or(LedgerError::WalletNotInTransaction(*wallet))?;
    let sol_delta = i128::from(post) - i128::from(pre);
    let fee = if tx.account_keys.first() == Some(wallet) {
        tx.meta.fee
    } else {
        0
    };

    let mut tips = 0u64;
    let mut rent_deposits = 0u64;
    if !tx.failed() {
        for ix in all_instructions(tx)? {
            let moved = decode_system_transfer(&ix).or_else(|| decode_create_account(&ix));
            let Some((from, to, lamports)) = moved else {
                continue;
            };
            if from != *wallet {
                continue;
            }
            let created = decode_create_account(&ix).is_some();
            let owned_mint = wallet_token_account_mint(tx, &to, wallet);
            let new_account = tx
                .lamports(&to)
                .is_some_and(|(before, after)| before == 0 && after > 0);
            if tip_accounts.contains(&to) {
                tips = tips
                    .checked_add(lamports)
                    .ok_or(LedgerError::Overflow("tips"))?;
            } else if new_account
                && owned_mint.is_some()
                && (created || owned_mint != Some(WSOL_MINT))
            {
                // Rent into a new token account the wallet owns: refundable.
                // A plain transfer into the wallet's own wSOL account is
                // wrapping, which reappears as the wSOL token delta.
                rent_deposits = rent_deposits
                    .checked_add(lamports)
                    .ok_or(LedgerError::Overflow("rent"))?;
            }
        }
    }

    // Token accounts the wallet owned that closed: their lamports came back.
    let mut rent_reclaimed = 0u64;
    let mut tokens: BTreeMap<Pubkey, i128> = BTreeMap::new();
    let owned = |b: &tool_chain_tx::TokenBalance| b.owner == Some(*wallet);
    for b in tx.meta.pre_token_balances.iter().filter(|b| owned(b)) {
        *tokens.entry(b.mint).or_default() -= i128::from(b.amount);
        let key = tx.account_keys[usize::from(b.account_index)];
        let closed = !tx
            .meta
            .post_token_balances
            .iter()
            .any(|p| p.account_index == b.account_index);
        if closed && !tx.failed() {
            let (before, after) = tx.lamports(&key).unwrap_or((0, 0));
            if after == 0 {
                // A closing wSOL account returns its wrapped amount as well
                // as its rent; only the rent is a reclaimed deposit.
                let wrapped = if b.mint == WSOL_MINT { b.amount } else { 0 };
                let rent = before.saturating_sub(wrapped);
                rent_reclaimed = rent_reclaimed
                    .checked_add(rent)
                    .ok_or(LedgerError::Overflow("reclaim"))?;
            }
        }
    }
    for b in tx.meta.post_token_balances.iter().filter(|b| owned(b)) {
        *tokens.entry(b.mint).or_default() += i128::from(b.amount);
    }
    tokens.retain(|_, v| *v != 0);
    // wSOL closed into the wallet shows up as both a token decrease and a
    // lamport return; the lamports are counted as reclaim above.

    let trade_sol = sol_delta + i128::from(fee) + i128::from(tips) + i128::from(rent_deposits)
        - i128::from(rent_reclaimed);
    Ok(WalletEffects {
        signature: tx.signature,
        slot: tx.slot,
        failed: tx.failed(),
        sol_delta,
        fee,
        tips,
        rent_deposits,
        rent_reclaimed,
        trade_sol,
        tokens,
    })
}

/// A wallet's believed holdings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Holdings {
    /// Native SOL, lamports.
    pub sol: i128,
    /// Token base units by mint.
    pub tokens: BTreeMap<Pubkey, i128>,
}

impl Holdings {
    /// Apply one transaction's effects.
    pub fn apply(&mut self, effects: &WalletEffects) {
        self.sol += effects.sol_delta;
        for (mint, delta) in &effects.tokens {
            *self.tokens.entry(*mint).or_default() += delta;
        }
        self.tokens.retain(|_, v| *v != 0);
    }
}

/// A difference between the ledger and the chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Drift {
    /// `None` for native SOL, else the mint.
    pub asset: Option<Pubkey>,
    /// What the ledger believes.
    pub ledger: i128,
    /// What the chain holds.
    pub chain: i128,
}

/// Compare ledger holdings with chain holdings. Any drift on a live wallet
/// is a trading halt.
#[must_use]
pub fn reconcile(ledger: &Holdings, chain: &Holdings) -> Vec<Drift> {
    let mut out = Vec::new();
    if ledger.sol != chain.sol {
        out.push(Drift {
            asset: None,
            ledger: ledger.sol,
            chain: chain.sol,
        });
    }
    let mints: std::collections::BTreeSet<&Pubkey> =
        ledger.tokens.keys().chain(chain.tokens.keys()).collect();
    for mint in mints {
        let l = ledger.tokens.get(mint).copied().unwrap_or(0);
        let c = chain.tokens.get(mint).copied().unwrap_or(0);
        if l != c {
            out.push(Drift {
                asset: Some(*mint),
                ledger: l,
                chain: c,
            });
        }
    }
    out
}
