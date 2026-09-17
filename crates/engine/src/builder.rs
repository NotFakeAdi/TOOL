//! Intent → message draft, and the plan the signer will hold it to.
//!
//! For each leg: resolve the pool from current state, re-quote the intent's
//! exact input, refuse if the current quote can no longer satisfy the
//! intent's approved guard, then build. The on-chain guard is the intent's
//! approved guard, so the same intent over the same state and configuration
//! yields the same unsigned bytes.
//!
//! Around the swaps the builder adds only what the trade needs: idempotent
//! creation of the wallet's token accounts, wrapping of SOL spent through a
//! wrapped-SOL account, and closing that account afterwards so no wrapped SOL
//! is left behind. Pump bonding curves trade native SOL and need neither.

use tool_adapters::{BuildContext, BuildError, PoolSnapshot, Quote, QuoteError, keys, pda};
use tool_fees::{Congestion, FeeCtx, FeeIntent, FeePolicy, Urgency};
use tool_market::ResolveError;
use tool_market::state::MarketState;
use tool_signer::InstructionFingerprint;
use tool_txfmt::{FeeError, InstructionDraft, InstructionTag, MessageDraft, TransactionFormat};
use tool_types::programs::{SYSTEM_PROGRAM, system_transfer};
use tool_types::tx::{AccountMeta, Instruction};
use tool_types::{Guard, Lamports, ProtocolId, Pubkey, Side, SwapAmount, SwapIntent};

/// Upper bound on rent for one token account the builder may create:
/// SPL Token accounts need 2 039 280 lamports; Token-2022 accounts with the
/// extensions the ATA program adds need more, bounded here.
pub const MAX_TOKEN_ACCOUNT_RENT: u64 = 3_000_000;

/// Rent for a plain SPL Token account (165 bytes).
pub const SPL_TOKEN_ACCOUNT_RENT: u64 = 2_039_280;

/// Why a trade could not be built.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BuildFailure {
    /// No legs, or legs for different wallets.
    #[error("invalid leg set: {0}")]
    Legs(&'static str),
    /// Pool state is not resolvable.
    #[error("pool unresolved: {0}")]
    Unresolved(ResolveError),
    /// The quote failed.
    #[error("quote failed: {0}")]
    Quote(QuoteError),
    /// Current state cannot satisfy the approved guard.
    #[error("stale: guard requires {required}, state now gives {available}")]
    StaleQuote {
        /// Guard minimum.
        required: u64,
        /// Current output.
        available: u64,
    },
    /// The adapter refused.
    #[error("build failed: {0}")]
    Build(BuildError),
    /// Fee planning failed.
    #[error("fee: {0}")]
    Fee(FeeError),
    /// An address could not be derived.
    #[error("address derivation failed for {0}")]
    Address(&'static str),
}

/// Fee inputs.
#[derive(Clone, Copy, Debug)]
pub struct FeeInputs {
    /// Urgency.
    pub urgency: Urgency,
    /// Observed congestion.
    pub congestion: Congestion,
    /// Execution budget hint handed to the format.
    pub execution_units: u32,
}

/// A built trade.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltTrade {
    /// The draft, fee applied, no tip.
    pub draft: MessageDraft,
    /// Fingerprints of every instruction the signer must find.
    pub approved: Vec<InstructionFingerprint>,
    /// Programs the draft invokes.
    pub programs: Vec<Pubkey>,
    /// Upper bound on lamports leaving the wallet by system instructions and
    /// account creation.
    pub max_system_outflow: Lamports,
    /// The quotes each leg was checked against.
    pub quotes: Vec<Quote>,
    /// Token accounts the draft creates if absent.
    pub creates: Vec<Pubkey>,
    /// Lamports wrapped.
    pub wrapped: u64,
}

fn token_programs(s: &PoolSnapshot) -> Option<(Pubkey, Pubkey, Pubkey, Pubkey)> {
    Some(match s {
        PoolSnapshot::PumpCurve(c) => (
            c.base_mint,
            c.quote_mint,
            c.base_token_program,
            c.quote_token_program,
        ),
        PoolSnapshot::PumpSwap(p) => (
            p.state.base_mint,
            p.state.quote_mint,
            p.base_token_program,
            p.quote_token_program,
        ),
        PoolSnapshot::RaydiumCpmm(p) => {
            let (base, quote, _) =
                tool_adapters::orient(p.state.token_0_mint, p.state.token_1_mint);
            let program = |m: Pubkey| {
                if m == p.state.token_0_mint {
                    p.state.token_0_program
                } else {
                    p.state.token_1_program
                }
            };
            (base, quote, program(base), program(quote))
        }
        PoolSnapshot::RaydiumAmmV4(p) => {
            let (base, quote, _) = tool_adapters::orient(p.state.coin_mint, p.state.pc_mint);
            (base, quote, keys::TOKEN_PROGRAM, keys::TOKEN_PROGRAM)
        }
        _ => return None,
    })
}

fn create_ata(
    payer: Pubkey,
    ata: Pubkey,
    owner: Pubkey,
    mint: Pubkey,
    program: Pubkey,
) -> InstructionDraft {
    InstructionDraft {
        instruction: Instruction {
            program_id: keys::ASSOCIATED_TOKEN_PROGRAM,
            accounts: vec![
                AccountMeta {
                    pubkey: payer,
                    is_signer: true,
                    is_writable: true,
                },
                AccountMeta::writable(ata),
                AccountMeta::readonly(owner),
                AccountMeta::readonly(mint),
                AccountMeta::readonly(SYSTEM_PROGRAM),
                AccountMeta::readonly(program),
            ],
            // CreateIdempotent.
            data: vec![1],
        },
        lamports: None,
        tag: InstructionTag::AtaCreate,
    }
}

fn sync_native(account: Pubkey) -> InstructionDraft {
    InstructionDraft {
        instruction: Instruction {
            program_id: keys::TOKEN_PROGRAM,
            accounts: vec![AccountMeta::writable(account)],
            data: vec![17],
        },
        lamports: None,
        tag: InstructionTag::Transfer,
    }
}

fn close_account(account: Pubkey, owner: Pubkey) -> InstructionDraft {
    InstructionDraft {
        instruction: Instruction {
            program_id: keys::TOKEN_PROGRAM,
            accounts: vec![
                AccountMeta::writable(account),
                AccountMeta::writable(owner),
                AccountMeta {
                    pubkey: owner,
                    is_signer: true,
                    is_writable: false,
                },
            ],
            data: vec![9],
        },
        lamports: None,
        tag: InstructionTag::CloseAccount,
    }
}

/// Build one transaction holding every leg, in order.
///
/// # Errors
/// [`BuildFailure`] for the first leg that cannot be built.
pub fn build(
    legs: &[&SwapIntent],
    wallet: Pubkey,
    state: &MarketState,
    recent_blockhash: [u8; 32],
    format: &dyn TransactionFormat,
    fees: &dyn FeePolicy,
    fee_inputs: FeeInputs,
) -> Result<BuiltTrade, BuildFailure> {
    let first = legs.first().ok_or(BuildFailure::Legs("no legs"))?;
    if legs.iter().any(|l| l.wallet != first.wallet) {
        return Err(BuildFailure::Legs("legs for different wallets"));
    }
    let mut instructions: Vec<InstructionDraft> = Vec::new();
    let mut quotes = Vec::new();
    let mut creates: Vec<Pubkey> = Vec::new();
    let mut programs: Vec<Pubkey> = vec![keys::ASSOCIATED_TOKEN_PROGRAM, SYSTEM_PROGRAM];
    let mut wsol_account: Option<Pubkey> = None;
    let mut wrapped = 0u64;

    for intent in legs {
        let (snapshot, _) = state
            .resolve(&intent.pool)
            .map_err(BuildFailure::Unresolved)?;
        let protocol =
            tool_market::protocol(&snapshot).ok_or(BuildFailure::Legs("unsupported snapshot"))?;
        let adapter = tool_market::adapter(protocol).ok_or(BuildFailure::Legs("no adapter"))?;
        let (quote, _) = tool_market::quote_facts(
            &snapshot,
            intent.side,
            intent.size.raw(),
            intent.max_slippage_bps,
        )
        .map_err(BuildFailure::Quote)?;
        let Guard::MinOut(required) = intent.guard else {
            return Err(BuildFailure::Legs(
                "exact-in intents carry a minimum-out guard",
            ));
        };
        if quote.amount_out.raw() < required.raw() {
            return Err(BuildFailure::StaleQuote {
                required: required.raw(),
                available: quote.amount_out.raw(),
            });
        }
        // The approved guard goes on chain, not the fresh one.
        let quote = Quote {
            guard: Guard::MinOut(required),
            request: tool_adapters::QuoteRequest {
                side: intent.side,
                amount: SwapAmount::ExactIn(intent.size.raw()),
                slippage_bps: intent.max_slippage_bps,
            },
            ..quote
        };
        let (base_mint, quote_mint, base_program, quote_program) =
            token_programs(&snapshot).ok_or(BuildFailure::Legs("unsupported snapshot"))?;
        let base_ata = pda::associated_token_account(&wallet, &base_mint, &base_program)
            .ok_or(BuildFailure::Address("base token account"))?;
        let quote_ata = pda::associated_token_account(&wallet, &quote_mint, &quote_program)
            .ok_or(BuildFailure::Address("quote token account"))?;
        let native_sol = protocol == ProtocolId::PumpFun && quote_mint == keys::WSOL_MINT;

        let mut ensure =
            |ata: Pubkey, mint: Pubkey, program: Pubkey, out: &mut Vec<InstructionDraft>| {
                if !creates.contains(&ata) {
                    creates.push(ata);
                    out.push(create_ata(wallet, ata, wallet, mint, program));
                }
            };
        ensure(base_ata, base_mint, base_program, &mut instructions);
        if !native_sol {
            ensure(quote_ata, quote_mint, quote_program, &mut instructions);
            if quote_mint == keys::WSOL_MINT {
                wsol_account = Some(quote_ata);
                if intent.side == Side::Buy {
                    let amount = quote.amount_in.raw();
                    wrapped += amount;
                    instructions.push(InstructionDraft {
                        instruction: system_transfer(wallet, quote_ata, amount),
                        lamports: Some(amount),
                        tag: InstructionTag::Transfer,
                    });
                    instructions.push(sync_native(quote_ata));
                }
            }
        }
        let built = adapter
            .build_swap(
                &snapshot,
                &quote,
                &BuildContext {
                    user: wallet,
                    user_base_account: base_ata,
                    user_quote_account: quote_ata,
                    fee_recipient_index: 0,
                },
            )
            .map_err(BuildFailure::Build)?;
        for ix in built.instructions {
            if !programs.contains(&ix.program_id) {
                programs.push(ix.program_id);
            }
            instructions.push(InstructionDraft {
                instruction: ix,
                lamports: None,
                tag: InstructionTag::Trade,
            });
        }
        for p in [base_program, quote_program] {
            if !programs.contains(&p) {
                programs.push(p);
            }
        }
        quotes.push(quote);
    }
    if let Some(account) = wsol_account {
        instructions.push(close_account(account, wallet));
        if !programs.contains(&keys::TOKEN_PROGRAM) {
            programs.push(keys::TOKEN_PROGRAM);
        }
    }

    let mut draft = MessageDraft::new(wallet, recent_blockhash);
    draft.instructions = instructions;
    let approved = draft
        .instructions
        .iter()
        .filter(|d| !matches!(d.tag, InstructionTag::ComputeBudget | InstructionTag::Tip))
        .map(InstructionFingerprint::of)
        .collect();
    let cap = legs.iter().map(|l| l.fee_cap.get()).max().unwrap_or(0);
    let plan = fees
        .plan(
            &FeeIntent {
                urgency: fee_inputs.urgency,
                max_total_fee: Lamports::new(cap),
                measured_cu: Some(fee_inputs.execution_units),
                signatures: draft.signature_count(),
            },
            &FeeCtx {
                format,
                congestion: fee_inputs.congestion,
            },
        )
        .map_err(BuildFailure::Fee)?;
    format
        .apply_fee(&mut draft, plan.encoding)
        .map_err(BuildFailure::Fee)?;
    for d in &draft.instructions {
        if !programs.contains(&d.instruction.program_id) {
            programs.push(d.instruction.program_id);
        }
    }
    let rent_bound = u64::try_from(creates.len())
        .unwrap_or(u64::MAX)
        .saturating_mul(MAX_TOKEN_ACCOUNT_RENT);
    Ok(BuiltTrade {
        draft,
        approved,
        programs,
        max_system_outflow: Lamports::new(wrapped.saturating_add(rent_bound)),
        quotes,
        creates,
        wrapped,
    })
}
