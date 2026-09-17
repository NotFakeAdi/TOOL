//! The signer against hostile and malformed requests.
//!
//! Each test starts from a request that signs, changes one thing an attacker
//! or a pipeline bug could change, and requires a specific refusal. The
//! happy path proves the signature is real: it verifies over the exact
//! compiled message and decodes from the returned wire bytes.

use std::fs;

use tool_signer::{
    ApprovedPlan, InstructionFingerprint, JournalCheck, KdfParams, KeyRole, Keystore,
    KeystoreError, LocalSigner, PolicyRejection, RateLimit, SignRequest, SigningKey, verify,
};
use tool_txfmt::{
    InstructionDraft, InstructionTag, MessageDraft, TransactionFormat, V0Format, V1Format,
};
use tool_types::tx::{AccountMeta, Instruction};
use tool_types::{IntentId, Lamports, Pubkey, Slot, StrategyId};
use zeroize::Zeroizing;

struct Journal(bool);
impl JournalCheck for Journal {
    fn is_journaled(&self, _: &IntentId, _: u32) -> bool {
        self.0
    }
}

const PROGRAM: Pubkey = Pubkey::new([42; 32]);
const TIP_ACCOUNT: Pubkey = Pubkey::new([77; 32]);

fn wallet() -> SigningKey {
    SigningKey::from_seed(&[5; 32])
}

fn trade(user: Pubkey) -> InstructionDraft {
    InstructionDraft {
        instruction: Instruction {
            program_id: PROGRAM,
            accounts: vec![
                AccountMeta {
                    pubkey: user,
                    is_signer: true,
                    is_writable: true,
                },
                AccountMeta {
                    pubkey: Pubkey::new([43; 32]),
                    is_signer: false,
                    is_writable: true,
                },
            ],
            data: vec![1, 2, 3, 4],
        },
        lamports: None,
        tag: InstructionTag::Trade,
    }
}

fn transfer(from: Pubkey, to: Pubkey, lamports: u64, tag: InstructionTag) -> InstructionDraft {
    let mut data = 2u32.to_le_bytes().to_vec();
    data.extend_from_slice(&lamports.to_le_bytes());
    InstructionDraft {
        instruction: Instruction {
            program_id: Pubkey::new([0; 32]),
            accounts: vec![
                AccountMeta {
                    pubkey: from,
                    is_signer: true,
                    is_writable: true,
                },
                AccountMeta {
                    pubkey: to,
                    is_signer: false,
                    is_writable: true,
                },
            ],
            data,
        },
        lamports: Some(lamports),
        tag,
    }
}

fn plan(user: Pubkey) -> ApprovedPlan {
    ApprovedPlan {
        intent_id: IntentId::derive(&StrategyId("sniper".into()), b"trigger", 0, 1),
        attempt: 0,
        allowed_signers: vec![user],
        program_allowlist: vec![PROGRAM, Pubkey::new([0; 32])],
        approved: vec![InstructionFingerprint::of(&trade(user))],
        max_fee: Lamports::new(50_000),
        max_tip: Lamports::new(10_000),
        tip_accounts: vec![TIP_ACCOUNT],
        max_system_outflow: Lamports::new(10_000),
    }
}

fn draft(user: Pubkey, extra: Vec<InstructionDraft>) -> MessageDraft {
    let mut d = MessageDraft::new(user, [9; 32]);
    d.instructions.push(trade(user));
    d.instructions.extend(extra);
    V0Format
        .apply_fee(
            &mut d,
            V0Format
                .encode_fee(Lamports::new(10000), Some(100_000))
                .unwrap(),
        )
        .unwrap();
    d
}

fn signer() -> LocalSigner {
    LocalSigner::new(
        vec![wallet()],
        RateLimit {
            max_signatures: 3,
            window_slots: 100,
        },
        None,
    )
}

fn request<'a>(
    plan: &'a ApprovedPlan,
    draft: &'a MessageDraft,
    format: &'a dyn TransactionFormat,
) -> SignRequest<'a> {
    SignRequest {
        plan,
        draft,
        format,
        slot: Slot(1_000),
        block_height: 500,
        last_valid_block_height: 650,
    }
}

fn refusal(plan: &ApprovedPlan, draft: &MessageDraft) -> PolicyRejection {
    signer()
        .sign(&request(plan, draft, &V0Format), &Journal(true))
        .unwrap_err()
}

#[test]
fn an_approved_message_is_signed_with_a_real_verifiable_signature() {
    let user = wallet().pubkey();
    let (p, d) = (
        plan(user),
        draft(
            user,
            vec![transfer(user, TIP_ACCOUNT, 5_000, InstructionTag::Tip)],
        ),
    );
    let signed = signer()
        .sign(&request(&p, &d, &V0Format), &Journal(true))
        .unwrap();
    assert!(verify(&user, &signed.compiled.message, &signed.signature()));
    let decoded = tool_chain_tx::wire::decode(&signed.bytes).unwrap();
    assert_eq!(decoded.signatures, signed.signatures);
    assert_eq!(
        tool_chain_tx::wire::message_bytes(&decoded).unwrap(),
        signed.compiled.message
    );
    // Deterministic: the same draft compiles to the same bytes, so the same
    // key yields the same signature (ed25519 is deterministic).
    let again = LocalSigner::new(
        vec![wallet()],
        RateLimit {
            max_signatures: 3,
            window_slots: 100,
        },
        None,
    )
    .sign(&request(&p, &d, &V0Format), &Journal(true))
    .unwrap();
    assert_eq!(again.bytes, signed.bytes);
}

#[test]
fn v1_messages_sign_too() {
    let user = wallet().pubkey();
    let p = plan(user);
    let mut d = MessageDraft::new(user, [9; 32]);
    d.instructions.push(trade(user));
    V1Format
        .apply_fee(
            &mut d,
            V1Format.encode_fee(Lamports::new(1_000), None).unwrap(),
        )
        .unwrap();
    let signed = signer()
        .sign(&request(&p, &d, &V1Format), &Journal(true))
        .unwrap();
    assert_eq!(
        tool_chain_tx::wire::decode(&signed.bytes).unwrap().version,
        tool_chain_tx::wire::MessageVersion::V1
    );
    assert!(verify(&user, &signed.compiled.message, &signed.signature()));
}

#[test]
fn unjournaled_intents_are_refused() {
    let user = wallet().pubkey();
    let (p, d) = (plan(user), draft(user, vec![]));
    let err = signer()
        .sign(&request(&p, &d, &V0Format), &Journal(false))
        .unwrap_err();
    assert!(matches!(err, PolicyRejection::NotJournaled(_)));
}

#[test]
fn a_changed_account_role_amount_or_program_is_unapproved() {
    let user = wallet().pubkey();
    let p = plan(user);
    let mut changed_account = draft(user, vec![]);
    changed_account.instructions[2].instruction.accounts[1].pubkey = Pubkey::new([44; 32]);
    let mut changed_role = draft(user, vec![]);
    changed_role.instructions[2].instruction.accounts[1].is_writable = false;
    let mut changed_data = draft(user, vec![]);
    changed_data.instructions[2].instruction.data[3] = 99;
    for d in [changed_account, changed_role, changed_data] {
        assert!(matches!(
            refusal(&p, &d),
            PolicyRejection::UnapprovedInstruction { .. }
        ));
    }
}

#[test]
fn dropping_or_duplicating_the_approved_trade_is_refused() {
    let user = wallet().pubkey();
    let p = plan(user);
    let mut dropped = draft(user, vec![]);
    dropped.instructions.remove(2);
    assert_eq!(
        refusal(&p, &dropped),
        PolicyRejection::MissingApprovedInstruction
    );
    let duplicated = draft(user, vec![trade(user)]);
    assert!(matches!(
        refusal(&p, &duplicated),
        PolicyRejection::UnapprovedInstruction { .. }
    ));
}

#[test]
fn an_arbitrary_extra_instruction_cannot_hide_behind_a_tag() {
    let user = wallet().pubkey();
    let p = plan(user);
    // A drain disguised as compute-budget scaffolding.
    let mut disguised = transfer(
        user,
        Pubkey::new([66; 32]),
        1_000_000,
        InstructionTag::ComputeBudget,
    );
    disguised.lamports = None;
    // Injected after fee application, as a bug or attacker downstream would.
    let mut d = draft(user, vec![]);
    d.instructions.push(disguised);
    assert!(matches!(
        refusal(&p, &d),
        PolicyRejection::UnapprovedInstruction { .. }
    ));
    // A drain tagged as a plain transfer.
    let drain = transfer(user, Pubkey::new([66; 32]), 1, InstructionTag::Transfer);
    assert!(matches!(
        refusal(&p, &draft(user, vec![drain])),
        PolicyRejection::UnapprovedInstruction { .. }
    ));
}

#[test]
fn tips_are_decoded_from_bytes_not_trusted() {
    let user = wallet().pubkey();
    let p = plan(user);
    // The claimed amount lies; the bytes say 20 000.
    let mut lying = transfer(user, TIP_ACCOUNT, 20_000, InstructionTag::Tip);
    lying.lamports = Some(1);
    assert_eq!(
        refusal(&p, &draft(user, vec![lying])),
        PolicyRejection::TipAboveCap {
            tip: 20_000,
            cap: 10_000
        }
    );
    let elsewhere = transfer(user, Pubkey::new([66; 32]), 1_000, InstructionTag::Tip);
    assert_eq!(
        refusal(&p, &draft(user, vec![elsewhere])),
        PolicyRejection::TipDestinationNotAllowed(Pubkey::new([66; 32]))
    );
    let mut not_system = transfer(user, TIP_ACCOUNT, 1_000, InstructionTag::Tip);
    not_system.instruction.program_id = PROGRAM;
    assert_eq!(
        refusal(&p, &draft(user, vec![not_system])),
        PolicyRejection::MalformedTip
    );
}

#[test]
fn signers_programs_fees_and_outflow_are_bounded() {
    let user = wallet().pubkey();
    let p = plan(user);
    let stranger = Pubkey::new([99; 32]);
    let mut foreign_signer = draft(user, vec![]);
    foreign_signer.instructions[2]
        .instruction
        .accounts
        .push(AccountMeta {
            pubkey: stranger,
            is_signer: true,
            is_writable: false,
        });
    let mut with_foreign = p.clone();
    with_foreign.approved = vec![InstructionFingerprint::of(&foreign_signer.instructions[2])];
    assert_eq!(
        refusal(&with_foreign, &foreign_signer),
        PolicyRejection::UnexpectedSigner(stranger)
    );
    let mut unkeyed = with_foreign.clone();
    unkeyed.allowed_signers.push(stranger);
    assert_eq!(
        refusal(&unkeyed, &foreign_signer),
        PolicyRejection::NoKey(stranger)
    );

    let mut no_program = p.clone();
    no_program.program_allowlist = vec![];
    assert_eq!(
        refusal(&no_program, &draft(user, vec![])),
        PolicyRejection::ProgramNotAllowed(PROGRAM)
    );

    let mut expensive = draft(user, vec![]);
    V0Format
        .apply_fee(
            &mut expensive,
            V0Format
                .encode_fee(Lamports::new(1400000), Some(1_400_000))
                .unwrap(),
        )
        .unwrap();
    assert!(matches!(
        refusal(&p, &expensive),
        PolicyRejection::FeeAboveCap { .. }
    ));

    let mut tight = p.clone();
    tight.max_system_outflow = Lamports::new(4_999);
    assert_eq!(
        refusal(
            &tight,
            &draft(
                user,
                vec![transfer(user, TIP_ACCOUNT, 5_000, InstructionTag::Tip)]
            )
        ),
        PolicyRejection::OutflowAboveCap {
            outflow: 5_000,
            cap: 4_999
        }
    );
}

#[test]
fn kill_switches_refuse_before_anything_else() {
    let user = wallet().pubkey();
    let (p, d) = (plan(user), draft(user, vec![]));
    let mut s = signer();
    s.engage_kill_switch();
    assert_eq!(
        s.sign(&request(&p, &d, &V0Format), &Journal(false))
            .unwrap_err(),
        PolicyRejection::KillSwitchEngaged
    );

    let flag = std::env::temp_dir().join(format!("tool-signer-kill-{}", std::process::id()));
    let mut f = LocalSigner::new(
        vec![wallet()],
        RateLimit {
            max_signatures: 3,
            window_slots: 100,
        },
        Some(flag.clone()),
    );
    assert!(f.sign(&request(&p, &d, &V0Format), &Journal(true)).is_ok());
    fs::write(&flag, b"").unwrap();
    let mut next = p.clone();
    next.attempt = 1;
    let mut later = request(&next, &d, &V0Format);
    later.block_height = 700;
    assert_eq!(
        f.sign(&later, &Journal(true)).unwrap_err(),
        PolicyRejection::KillSwitchEngaged
    );
    fs::remove_file(flag).unwrap();
}

#[test]
fn a_second_signature_waits_for_the_first_attempt_to_expire() {
    let user = wallet().pubkey();
    let (p, d) = (plan(user), draft(user, vec![]));
    let mut s = signer();
    s.sign(&request(&p, &d, &V0Format), &Journal(true)).unwrap();
    // Same attempt again: never re-signed.
    assert!(matches!(
        s.sign(&request(&p, &d, &V0Format), &Journal(true))
            .unwrap_err(),
        PolicyRejection::AttemptOutOfOrder { .. }
    ));
    let mut next = p.clone();
    next.attempt = 1;
    let mut live = request(&next, &d, &V0Format);
    live.block_height = 650; // still valid (inclusive)
    assert!(matches!(
        s.sign(&live, &Journal(true)).unwrap_err(),
        PolicyRejection::PreviousAttemptLive {
            valid_until: 650,
            ..
        }
    ));
    live.block_height = 651;
    assert!(s.sign(&live, &Journal(true)).is_ok());
}

#[test]
fn signatures_are_rate_limited_per_wallet() {
    let user = wallet().pubkey();
    let d = draft(user, vec![]);
    let mut s = signer();
    for n in 0..4u16 {
        let mut p = plan(user);
        p.intent_id = IntentId::derive(&StrategyId("s".into()), &n.to_le_bytes(), 0, 1);
        let result = s.sign(&request(&p, &d, &V0Format), &Journal(true));
        assert_eq!(result.is_ok(), n < 3, "signature {n}");
    }
}

#[test]
fn keystore_round_trips_and_resists_tampering_and_wrong_passphrases() {
    let dir = std::env::temp_dir().join(format!("tool-keystore-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("keys.bin");
    let params = KdfParams {
        m_cost: 64,
        t_cost: 1,
        p_cost: 1,
    };
    let mut store = Keystore::create(&path, params).unwrap();
    assert!(
        matches!(Keystore::create(&path, params), Err(KeystoreError::Io(_))),
        "never overwrites"
    );
    let generated = store
        .add("pass", "trading-1", KeyRole::Trading, None)
        .unwrap();
    let imported = store
        .add(
            "pass",
            "fees",
            KeyRole::FeePayer,
            Some(Zeroizing::new([5; 32])),
        )
        .unwrap();
    assert_eq!(imported, wallet().pubkey());
    assert!(matches!(
        store.add("wrong", "x", KeyRole::Trading, None),
        Err(KeystoreError::Decrypt { .. })
    ));

    let reopened = Keystore::open(&path).unwrap();
    assert_eq!(
        reopened.list().iter().map(|k| k.pubkey).collect::<Vec<_>>(),
        vec![generated, imported]
    );
    let keys = reopened.unlock("pass", &["trading-1", "fees"]).unwrap();
    assert_eq!(keys[0].pubkey(), generated);
    assert!(matches!(
        reopened.unlock("nope", &["fees"]),
        Err(KeystoreError::Decrypt { .. })
    ));

    // Relabel an entry in the file: the associated data no longer matches.
    let mut bytes = fs::read(&path).unwrap();
    let at = bytes.windows(9).position(|w| w == b"trading-1").unwrap();
    bytes[at] = b'T';
    fs::write(&path, &bytes).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(
            Keystore::open(&path)
                .unwrap()
                .unlock("pass", &["Trading-1"]),
            Err(KeystoreError::Decrypt { .. })
        ));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            Keystore::open(&path),
            Err(KeystoreError::InsecurePermissions { mode: 0o644, .. })
        ));
    }
    fs::remove_dir_all(dir).unwrap();
}
