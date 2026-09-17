//! Engine-built, signer-signed transactions executed against the dumped
//! pump program on recorded mainnet state.
//!
//! This is the whole construction path, not the adapter alone: market state
//! resolves the curve from accounts, the builder adds the idempotent token
//! account creation and the fee directive, the signer revalidates the plan
//! and signs, and the exact signed bytes are decoded and executed. The wallet
//! starts with SOL only; the buy must create its own token account.

mod harness;

use harness::{Snapshot, Vm, to_address};
use solana_message::compiled_instruction::CompiledInstruction as SolCompiled;
use solana_message::v0::{Message as V0Message, MessageAddressTableLookup};
use solana_message::{Hash, MessageHeader, VersionedMessage};
use solana_transaction::versioned::VersionedTransaction;
use tool_chain_state::AccountRecord;
use tool_chain_tx::wire::{self, MessageVersion};
use tool_engine::builder::{self, FeeInputs};
use tool_fees::{Congestion, TieredFeePolicy, Urgency};
use tool_market::state::{MarketState, PoolEntry};
use tool_signer::{ApprovedPlan, JournalCheck, LocalSigner, RateLimit, SignRequest, SigningKey};
use tool_txfmt::V0Format;
use tool_types::{
    Amount, Guard, IntentId, Lamports, ProtocolId, Pubkey, Side, Slot, StrategyId, SwapIntent,
    WalletId,
};
use tool_wallet_graph::GraphConfig;

struct Journaled;

impl JournalCheck for Journaled {
    fn is_journaled(&self, _: &IntentId, _: u32) -> bool {
        true
    }
}

fn recorded_mint() -> Pubkey {
    let path = harness::fixtures_root().join("mainnet/pump/snapshot-sol-accounts.txt");
    let list = std::fs::read_to_string(path).unwrap();
    tool_chain_tx::pubkey_from_base58(list.lines().nth(1).unwrap().trim()).unwrap()
}

fn state(snapshot: &Snapshot, mint: Pubkey) -> MarketState {
    let mut s = MarketState::new(
        GraphConfig {
            funding_link_lamports: 1,
            co_trade_link: 1,
            snipe_window_slots: 1,
            scalp_hold_slots: 1,
            hold_slots: 1,
            min_closed_to_classify: 1,
        },
        vec![tool_adapters::keys::WSOL_MINT],
    );
    for a in snapshot.accounts.values() {
        s.apply_account(AccountRecord {
            pubkey: a.pubkey,
            owner: a.owner,
            lamports: a.lamports,
            data: a.data.clone().into(),
            slot: Slot(snapshot.context_slot),
            write_version: 1,
            executable: false,
        });
    }
    s.register_pool(
        tool_market::pump_curve_address(&mint),
        PoolEntry {
            protocol: ProtocolId::PumpFun,
            base_mint: mint,
            quote_mint: tool_adapters::keys::WSOL_MINT,
            first_seen: Slot(snapshot.context_slot),
        },
    );
    s
}

fn to_versioned(bytes: &[u8]) -> VersionedTransaction {
    let tx = wire::decode(bytes).unwrap();
    assert_eq!(tx.version, MessageVersion::V0);
    VersionedTransaction {
        signatures: tx
            .signatures
            .iter()
            .map(|s| solana_signature::Signature::from(*s.as_bytes()))
            .collect(),
        message: VersionedMessage::V0(V0Message {
            header: MessageHeader {
                num_required_signatures: tx.header.num_required_signatures,
                num_readonly_signed_accounts: tx.header.num_readonly_signed,
                num_readonly_unsigned_accounts: tx.header.num_readonly_unsigned,
            },
            account_keys: tx.static_keys.iter().map(to_address).collect(),
            recent_blockhash: Hash::new_from_array(tx.recent_blockhash),
            instructions: tx
                .instructions
                .iter()
                .map(|i| SolCompiled {
                    program_id_index: i.program_id_index,
                    accounts: i.accounts.clone(),
                    data: i.data.clone(),
                })
                .collect(),
            address_table_lookups: tx
                .lookups
                .iter()
                .map(|l| MessageAddressTableLookup {
                    account_key: to_address(&l.table),
                    writable_indexes: l.writable_indexes.clone(),
                    readonly_indexes: l.readonly_indexes.clone(),
                })
                .collect(),
        }),
    }
}

fn intent(
    side: Side,
    pool: Pubkey,
    mint: Pubkey,
    size: u64,
    min_out: u64,
    wallet: u32,
) -> SwapIntent {
    let s = StrategyId("conformance".into());
    SwapIntent {
        intent_id: IntentId::derive(&s, &size.to_le_bytes(), 0, 0),
        strategy: s,
        wallet: WalletId(wallet),
        base_mint: mint,
        pool,
        side,
        size: Amount::new(size, 9),
        guard: Guard::MinOut(Amount::new(min_out, 6)),
        max_slippage_bps: 500,
        trigger_slot: Slot(0),
        fee_cap: Lamports::new(200_000),
        tip_cap: Lamports::ZERO,
        group: None,
    }
}

fn sign(
    signer: &mut LocalSigner,
    built: &builder::BuiltTrade,
    id: IntentId,
    user: Pubkey,
) -> Vec<u8> {
    let plan = ApprovedPlan {
        intent_id: id,
        attempt: 0,
        allowed_signers: vec![user],
        program_allowlist: built.programs.clone(),
        approved: built.approved.clone(),
        max_fee: Lamports::new(200_000),
        max_tip: Lamports::ZERO,
        tip_accounts: vec![],
        max_system_outflow: built.max_system_outflow,
    };
    signer
        .sign(
            &SignRequest {
                plan: &plan,
                draft: &built.draft,
                format: &V0Format,
                slot: Slot(1),
                block_height: 1,
                last_valid_block_height: 150,
            },
            &Journaled,
        )
        .expect("the signer accepts the engine's own plan")
        .bytes
}

#[test]
fn an_engine_built_buy_and_sell_execute_and_the_buy_fills_the_quote_exactly() {
    let snapshot = Snapshot::load_file("pump", "snapshot-sol.json");
    let mint = recorded_mint();
    let pool = tool_market::pump_curve_address(&mint);
    let market = state(&snapshot, mint);
    let key = SigningKey::from_seed(&[77; 32]);
    let user = key.pubkey();
    let mut signer = LocalSigner::new(
        vec![SigningKey::from_seed(&[77; 32])],
        RateLimit {
            max_signatures: 10,
            window_slots: 1_000,
        },
        None,
    );
    let fee = FeeInputs {
        urgency: Urgency::Normal,
        congestion: Congestion {
            typical_priority_fee: Lamports::new(10_000),
        },
        execution_units: 300_000,
    };

    let (snap, _) = market.resolve(&pool).unwrap();
    let (_, quote) = tool_market::quote_facts(&snap, Side::Buy, 50_000_000, 500).unwrap();
    let buy = intent(Side::Buy, pool, mint, 50_000_000, quote.guard_limit, 1);
    let built = builder::build(
        &[&buy],
        user,
        &market,
        [3; 32],
        &V0Format,
        &TieredFeePolicy::default(),
        fee,
    )
    .unwrap();
    assert_eq!(
        built.creates.len(),
        1,
        "native-SOL curve: only the base token account is created"
    );
    let bytes = sign(&mut signer, &built, buy.intent_id, user);

    // Determinism: the same intent over the same state builds the same
    // unsigned message and therefore the same signature.
    let again = builder::build(
        &[&buy],
        user,
        &market,
        [3; 32],
        &V0Format,
        &TieredFeePolicy::default(),
        fee,
    )
    .unwrap();
    assert_eq!(again.draft, built.draft);

    let decoded = wire::decode(&bytes).unwrap();
    assert!(tool_signer::verify(
        &user,
        &wire::message_bytes(&decoded).unwrap(),
        &decoded.signatures[0]
    ));

    let mut vm = Vm::new(&snapshot);
    vm.svm.airdrop(&to_address(&user), 2_000_000_000).unwrap();
    let base_ata = built.creates[0];
    assert!(
        vm.token_balance(&base_ata).is_none(),
        "the wallet starts without a token account"
    );
    let before = vm.lamports(&user);
    let result = vm.svm.send_transaction(to_versioned(&bytes));
    let meta =
        result.unwrap_or_else(|e| panic!("buy failed: {:?}\n{}", e.err, e.meta.logs.join("\n")));
    let received = vm.token_balance(&base_ata).unwrap();
    assert_eq!(received, quote.amount_out, "exact base-unit fill");
    let spent = before - vm.lamports(&user);
    assert!(
        spent >= quote.amount_in,
        "spent {spent} for a quote of {}",
        quote.amount_in
    );

    // Sell everything back through the same path, guarded at 5% below the
    // quote on the pre-buy state (the curve moved; the guard must hold).
    let (_, sell_quote) = tool_market::quote_facts(&snap, Side::Sell, received, 500).unwrap();
    let sell = intent(
        Side::Sell,
        pool,
        mint,
        received,
        sell_quote.guard_limit / 2,
        1,
    );
    let built = builder::build(
        &[&sell],
        user,
        &market,
        [4; 32],
        &V0Format,
        &TieredFeePolicy::default(),
        fee,
    )
    .unwrap();
    let mut signer = LocalSigner::new(
        vec![key],
        RateLimit {
            max_signatures: 10,
            window_slots: 1_000,
        },
        None,
    );
    let bytes = sign(&mut signer, &built, sell.intent_id, user);
    let before = vm.lamports(&user);
    let result = vm.svm.send_transaction(to_versioned(&bytes));
    result.unwrap_or_else(|e| panic!("sell failed: {:?}\n{}", e.err, e.meta.logs.join("\n")));
    assert_eq!(vm.token_balance(&base_ata), Some(0));
    assert!(vm.lamports(&user) > before, "the sell returned SOL");
}
