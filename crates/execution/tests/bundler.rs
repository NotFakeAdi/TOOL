//! The bundler's invariants, and that its output passes the unchanged signer.

use tool_execution::bundle::{
    AssembledBundle, BundleClassification, BundleError, BundleLeg, BundleRequest, Bundler,
    TipInLastLeg, TipInputs, bundle_id, classify_bundle,
};
use tool_execution::{RouteId, TipConditions, TipLimits, TipSource};
use tool_signer::{
    ApprovedPlan, InstructionFingerprint, JournalCheck, LocalSigner, RateLimit, SignRequest,
    SigningKey,
};
use tool_txfmt::{
    InstructionDraft, InstructionTag, LookupTable, MessageDraft, TransactionFormat, V0Format,
};
use tool_types::tx::{AccountMeta, Instruction};
use tool_types::{IntentId, Lamports, Pubkey, Rng, Slot, StrategyId};

struct SeqRng(u64);
impl Rng for SeqRng {
    fn next_u64(&mut self) -> u64 {
        self.0 += 1;
        self.0
    }
}

const PROGRAM: Pubkey = Pubkey::new([42; 32]);

fn wallet(n: u8) -> SigningKey {
    SigningKey::from_seed(&[n; 32])
}

fn trade(user: Pubkey, pool: Pubkey, data: u8) -> InstructionDraft {
    InstructionDraft {
        instruction: Instruction {
            program_id: PROGRAM,
            accounts: vec![
                AccountMeta {
                    pubkey: user,
                    is_signer: true,
                    is_writable: true,
                },
                AccountMeta::writable(pool),
            ],
            data: vec![data],
        },
        lamports: None,
        tag: InstructionTag::Trade,
    }
}

fn leg(n: u8, pool: Pubkey) -> BundleLeg {
    let user = wallet(n).pubkey();
    let mut draft = MessageDraft::new(user, [9; 32]);
    draft.instructions.push(trade(user, pool, n));
    V0Format
        .apply_fee(
            &mut draft,
            V0Format
                .encode_fee(Lamports::new(1_000), Some(50_000))
                .unwrap(),
        )
        .unwrap();
    BundleLeg {
        intent_id: IntentId::derive(&StrategyId("arb".into()), &[n], 0, 1),
        draft,
    }
}

fn tip_accounts() -> Vec<Pubkey> {
    (100..108).map(|b| Pubkey::new([b; 32])).collect()
}

fn assemble(
    bundler: &mut Bundler,
    request: BundleRequest,
    cap: u64,
) -> Result<AssembledBundle, BundleError> {
    bundler.assemble(
        request,
        &V0Format,
        &TipInputs {
            policy: &TipInLastLeg {
                source: TipSource::FloorPercentile { percentile: 50 },
            },
            conditions: TipConditions {
                floor: Lamports::new(5_000),
                expected_profit: None,
            },
            limits: TipLimits {
                max_tip: Lamports::new(cap),
            },
            accounts: &tip_accounts(),
        },
        &mut SeqRng(0),
    )
}

fn request(legs: Vec<BundleLeg>) -> BundleRequest {
    BundleRequest {
        legs,
        atomic: true,
        intended_conflicts: vec![],
        expected_profit: None,
    }
}

fn owned() -> Bundler {
    Bundler::new((1..=6).map(|n| wallet(n).pubkey()))
}

#[test]
fn a_multi_wallet_ordered_bundle_tips_in_its_last_leg_and_goes_to_jito() {
    let legs = vec![
        leg(1, Pubkey::new([50; 32])),
        leg(2, Pubkey::new([51; 32])),
        leg(3, Pubkey::new([52; 32])),
    ];
    let id = bundle_id(&legs);
    let bundle = assemble(&mut owned(), request(legs.clone()), 10_000).unwrap();
    assert_eq!(bundle.bundle_id, id);
    assert_eq!(bundle.route, RouteId::JitoBundle);
    assert_eq!(bundle.policy_ids, vec!["tip-in-last-leg-v1", "bundler-v1"]);
    let (index, account, amount) = bundle.tip.unwrap();
    assert_eq!((index, amount), (2, Lamports::new(5_000)));
    assert!(tip_accounts().contains(&account));
    assert_eq!(
        bundle.legs[0], legs[0],
        "legs before the last are untouched"
    );
    assert_eq!(bundle.legs[2].draft.tagged(InstructionTag::Tip).count(), 1);
}

#[test]
fn every_hard_rule_fails_closed() {
    let pool = Pubkey::new([50; 32]);
    assert_eq!(
        assemble(
            &mut owned(),
            request((1..=6).map(|n| leg(n, Pubkey::new([n; 32]))).collect()),
            10_000
        ),
        Err(BundleError::LegCount(6))
    );
    assert_eq!(
        assemble(&mut owned(), request(vec![]), 10_000),
        Err(BundleError::LegCount(0))
    );
    assert!(
        matches!(assemble(&mut owned(), request(vec![leg(1, pool), leg(2, pool)]), 10_000), Err(BundleError::WriteConflict { account, .. }) if account == pool)
    );
    let mut intended = request(vec![leg(1, pool), leg(2, pool)]);
    intended.intended_conflicts = vec![pool];
    assert!(assemble(&mut owned(), intended, 10_000).is_ok());
    assert!(matches!(
        assemble(
            &mut Bundler::new([wallet(1).pubkey()]),
            request(vec![leg(1, pool), leg(2, Pubkey::new([51; 32]))]),
            10_000
        ),
        Err(BundleError::UnownedSigner { leg: 1, .. })
    ));
    assert!(matches!(
        assemble(&mut owned(), request(vec![leg(1, pool)]), 4_999),
        Err(BundleError::Tip {
            reason: "above the configured cap",
            ..
        })
    ));
    let mut in_table = leg(1, pool);
    in_table.draft.lookup_tables = vec![LookupTable {
        key: Pubkey::new([7; 32]),
        addresses: tip_accounts(),
    }];
    assert!(matches!(
        assemble(&mut owned(), request(vec![in_table]), 10_000),
        Err(BundleError::Tip {
            reason: "tip account is inside a lookup table",
            ..
        })
    ));
    let mut bundler = owned();
    assert!(
        bundler.assemble(
            request(vec![leg(1, pool)]),
            &V0Format,
            &TipInputs {
                policy: &TipInLastLeg {
                    source: TipSource::Fixed(Lamports::new(5_000))
                },
                conditions: TipConditions::default(),
                limits: TipLimits {
                    max_tip: Lamports::new(9_000)
                },
                accounts: &[]
            },
            &mut SeqRng(0)
        ) == Err(BundleError::NoTipAccounts)
    );
}

#[test]
fn the_same_bundle_is_assembled_once() {
    let mut bundler = owned();
    let legs = vec![leg(1, Pubkey::new([50; 32]))];
    assert!(assemble(&mut bundler, request(legs.clone()), 10_000).is_ok());
    assert!(matches!(
        assemble(&mut bundler, request(legs), 10_000),
        Err(BundleError::Duplicate(_))
    ));
}

#[test]
fn tips_below_the_network_minimum_are_raised_not_sent_short() {
    let mut bundler = owned();
    let bundle = bundler
        .assemble(
            request(vec![leg(1, Pubkey::new([50; 32]))]),
            &V0Format,
            &TipInputs {
                policy: &TipInLastLeg {
                    source: TipSource::Fixed(Lamports::new(10)),
                },
                conditions: TipConditions::default(),
                limits: TipLimits {
                    max_tip: Lamports::new(9_000),
                },
                accounts: &tip_accounts(),
            },
            &mut SeqRng(0),
        )
        .unwrap();
    assert_eq!(bundle.tip.unwrap().2, Lamports::new(1_000));
}

#[test]
fn a_non_atomic_request_is_untipped_and_goes_to_rpc() {
    let mut r = request(vec![leg(1, Pubkey::new([50; 32]))]);
    r.atomic = false;
    let bundle = assemble(&mut owned(), r, 10_000).unwrap();
    assert_eq!((bundle.route, bundle.tip), (RouteId::Rpc, None));
}

#[test]
fn an_assembled_leg_passes_the_unchanged_signer_with_its_tip() {
    struct Journaled;
    impl JournalCheck for Journaled {
        fn is_journaled(&self, _: &IntentId, _: u32) -> bool {
            true
        }
    }
    let original = leg(1, Pubkey::new([50; 32]));
    let bundle = assemble(&mut owned(), request(vec![original.clone()]), 10_000).unwrap();
    let (_, account, _) = bundle.tip.unwrap();
    let user = wallet(1).pubkey();
    let plan = ApprovedPlan {
        intent_id: original.intent_id,
        attempt: 0,
        allowed_signers: vec![user],
        program_allowlist: vec![PROGRAM, Pubkey::new([0; 32])],
        approved: vec![InstructionFingerprint::of(&trade(
            user,
            Pubkey::new([50; 32]),
            1,
        ))],
        max_fee: Lamports::new(100_000),
        max_tip: Lamports::new(10_000),
        tip_accounts: vec![account],
        max_system_outflow: Lamports::new(10_000),
    };
    let signed = LocalSigner::new(
        vec![wallet(1)],
        RateLimit {
            max_signatures: 5,
            window_slots: 10,
        },
        None,
    )
    .sign(
        &SignRequest {
            plan: &plan,
            draft: &bundle.legs[0].draft,
            format: &V0Format,
            slot: Slot(1),
            block_height: 1,
            last_valid_block_height: 100,
        },
        &Journaled,
    )
    .unwrap();
    assert!(tool_signer::verify(
        &user,
        &signed.compiled.message,
        &signed.signature()
    ));
}

#[test]
fn partial_bundle_landings_are_anomalies() {
    assert_eq!(classify_bundle(&[true, true]), BundleClassification::Landed);
    assert_eq!(
        classify_bundle(&[false, false]),
        BundleClassification::NotLanded
    );
    assert_eq!(
        classify_bundle(&[true, false, true]),
        BundleClassification::PartialAnomaly {
            landed: 2,
            total: 3
        }
    );
}
