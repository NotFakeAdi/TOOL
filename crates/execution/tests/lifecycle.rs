//! The attempt lifecycle against scripted chain behaviour.
//!
//! Every scenario the double-execution rules exist for: confirmation depth,
//! failure, expiry decided by finalized height, a landing in the last valid
//! block, throttled and failing submissions, all-or-nothing bundles, and a
//! restart that resumes from the journal without re-deciding or re-signing.

use std::cell::RefCell;
use std::collections::VecDeque;

use tool_chain_tx::wire::{
    CompiledInstruction, MessageHeader, MessageVersion, WireTransaction, encode,
};
use tool_chain_tx::{InstructionFailure, TransactionFailure};
use tool_execution::lifecycle::{
    ChainView, Outcome, Router, SignedMember, Stalled, Step, TrackedAttempt,
};
use tool_execution::records::{self, TerminalRecord};
use tool_execution::{DefaultV1Submission, RouteId};
use tool_journal::{FileJournal, FileSyncer, RecordKind};
use tool_rpc::{Commitment, RpcError, SignatureStatus};
use tool_testkit::TempDir;
use tool_types::{IntentId, Pubkey, Signature, Slot, StrategyId};

fn member(n: u8) -> SignedMember {
    let signature = Signature::new([n; 64]);
    let tx = WireTransaction {
        version: MessageVersion::Legacy,
        signatures: vec![signature],
        header: MessageHeader {
            num_required_signatures: 1,
            num_readonly_signed: 0,
            num_readonly_unsigned: 1,
        },
        static_keys: vec![Pubkey::new([1; 32]), Pubkey::new([0; 32])],
        recent_blockhash: [n; 32],
        instructions: vec![CompiledInstruction {
            program_id_index: 1,
            accounts: vec![0],
            data: vec![n],
        }],
        lookups: vec![],
        v1_config: None,
    };
    SignedMember {
        signature,
        bytes: encode(&tx).unwrap(),
    }
}

fn attempt(members: Vec<SignedMember>, route: RouteId) -> TrackedAttempt {
    TrackedAttempt {
        intent_id: IntentId::derive(&StrategyId("t".into()), b"x", 0, 1),
        attempt: 0,
        members,
        last_valid_block_height: 1_000,
        route,
        bundle_id: None,
        sends: 1,
        send_errors: 0,
    }
}

/// One chain observation per step: (confirmed height, finalized height, statuses).
type Round = (u64, u64, Vec<Option<SignatureStatus>>);

struct Script {
    rounds: RefCell<VecDeque<Round>>,
    current: RefCell<(u64, u64)>,
}

impl Script {
    fn new(rounds: Vec<Round>) -> Self {
        Self {
            rounds: RefCell::new(rounds.into()),
            current: RefCell::new((0, 0)),
        }
    }
}

impl ChainView for Script {
    fn block_height(&self, commitment: Commitment) -> Result<u64, RpcError> {
        if commitment == Commitment::Finalized {
            let (confirmed, finalized, statuses) = self
                .rounds
                .borrow_mut()
                .pop_front()
                .expect("unscripted step");
            *self.current.borrow_mut() = (confirmed, finalized);
            self.rounds
                .borrow_mut()
                .push_front((confirmed, finalized, statuses));
            Ok(finalized)
        } else {
            Ok(self.current.borrow().0)
        }
    }
    fn statuses(&self, _: &[Signature]) -> Result<Vec<Option<SignatureStatus>>, RpcError> {
        Ok(self
            .rounds
            .borrow_mut()
            .pop_front()
            .expect("unscripted step")
            .2)
    }
}

#[derive(Default)]
struct Recorder {
    sent: RefCell<Vec<Vec<Vec<u8>>>>,
    failures: RefCell<VecDeque<RpcError>>,
}

impl Router for Recorder {
    fn submit(&self, _: RouteId, members: &[SignedMember]) -> Result<Option<String>, RpcError> {
        self.sent
            .borrow_mut()
            .push(members.iter().map(|m| m.bytes.clone()).collect());
        self.failures.borrow_mut().pop_front().map_or(Ok(None), Err)
    }
}

fn landed(
    slot: u64,
    commitment: Commitment,
    failure: Option<TransactionFailure>,
) -> Option<SignatureStatus> {
    Some(SignatureStatus {
        slot: Slot(slot),
        commitment: Some(commitment),
        failure,
    })
}

#[test]
fn a_landing_is_terminal_only_at_the_required_commitment() {
    let chain = Script::new(vec![
        (900, 870, vec![landed(50, Commitment::Processed, None)]),
        (901, 871, vec![landed(50, Commitment::Confirmed, None)]),
    ]);
    let mut a = attempt(vec![member(1)], RouteId::Rpc);
    let router = Recorder::default();
    assert!(matches!(
        a.step(&chain, &router, &DefaultV1Submission),
        Step::Continue {
            reason: Stalled::AwaitingCommitment,
            resent: false
        }
    ));
    assert_eq!(
        a.step(&chain, &router, &DefaultV1Submission),
        Step::Terminal(Outcome::LandedOk { slot: Slot(50) })
    );
    assert!(
        router.sent.borrow().is_empty(),
        "nothing is resent once a status exists"
    );
}

#[test]
fn a_failed_landing_is_terminal_immediately() {
    let failure = TransactionFailure::Instruction {
        index: 2,
        error: InstructionFailure::Custom(6004),
    };
    let chain = Script::new(vec![(
        900,
        870,
        vec![landed(51, Commitment::Processed, Some(failure.clone()))],
    )]);
    let mut a = attempt(vec![member(1)], RouteId::Rpc);
    assert_eq!(
        a.step(&chain, &Recorder::default(), &DefaultV1Submission),
        Step::Terminal(Outcome::LandedFailed {
            slot: Slot(51),
            member: 0,
            failure
        })
    );
}

#[test]
fn expiry_waits_for_the_finalized_height_to_pass_validity() {
    let chain = Script::new(vec![
        // Confirmed height is past validity, finalized is not: a landing in
        // the last valid block could still appear.
        (1_010, 1_000, vec![None]),
        (1_040, 1_001, vec![None]),
    ]);
    let mut a = attempt(vec![member(1)], RouteId::Rpc);
    let router = Recorder::default();
    assert!(matches!(
        a.step(&chain, &router, &DefaultV1Submission),
        Step::Continue {
            reason: Stalled::Pending,
            resent: false
        }
    ));
    assert_eq!(
        a.step(&chain, &router, &DefaultV1Submission),
        Step::Terminal(Outcome::Expired)
    );
    assert!(router.sent.borrow().is_empty(), "no resend past validity");
}

#[test]
fn a_transaction_that_landed_in_its_last_valid_block_is_not_expired() {
    let chain = Script::new(vec![(
        1_050,
        1_020,
        vec![landed(99, Commitment::Finalized, None)],
    )]);
    let mut a = attempt(vec![member(1)], RouteId::Rpc);
    assert_eq!(
        a.step(&chain, &Recorder::default(), &DefaultV1Submission),
        Step::Terminal(Outcome::LandedOk { slot: Slot(99) })
    );
}

#[test]
fn throttled_and_failing_resends_keep_identical_bytes_and_stay_pending() {
    let chain = Script::new(vec![
        (900, 870, vec![None]),
        (901, 871, vec![None]),
        (902, 872, vec![None]),
        (903, 873, vec![landed(60, Commitment::Confirmed, None)]),
    ]);
    let router = Recorder::default();
    router.failures.borrow_mut().extend([
        RpcError::RateLimited {
            method: "sendTransaction".into(),
        },
        RpcError::Server {
            method: "sendTransaction".into(),
            status: 503,
        },
        RpcError::Transport {
            method: "sendTransaction".into(),
            reason: "reset".into(),
        },
    ]);
    let mut a = attempt(vec![member(7)], RouteId::Rpc);
    let original = a.members[0].bytes.clone();
    for _ in 0..3 {
        assert!(matches!(
            a.step(&chain, &router, &DefaultV1Submission),
            Step::Continue {
                reason: Stalled::Pending,
                resent: true
            }
        ));
    }
    assert_eq!(
        a.step(&chain, &router, &DefaultV1Submission),
        Step::Terminal(Outcome::LandedOk { slot: Slot(60) })
    );
    let sent = router.sent.borrow();
    assert_eq!(sent.len(), 3);
    assert!(
        sent.iter().all(|s| s == &vec![original.clone()]),
        "every resend is the identical signed transaction"
    );
    assert_eq!((a.sends, a.send_errors), (4, 3));
}

#[test]
fn a_partially_visible_bundle_is_not_a_landing() {
    let chain = Script::new(vec![
        (
            900,
            870,
            vec![landed(70, Commitment::Confirmed, None), None],
        ),
        (
            901,
            871,
            vec![
                landed(70, Commitment::Confirmed, None),
                landed(70, Commitment::Confirmed, None),
            ],
        ),
    ]);
    let mut a = attempt(vec![member(1), member(2)], RouteId::JitoBundle);
    let router = Recorder::default();
    assert!(matches!(
        a.step(&chain, &router, &DefaultV1Submission),
        Step::Continue {
            reason: Stalled::AwaitingCommitment,
            ..
        }
    ));
    assert_eq!(
        a.step(&chain, &router, &DefaultV1Submission),
        Step::Terminal(Outcome::LandedOk { slot: Slot(70) })
    );
}

#[test]
fn chain_read_failures_decide_nothing() {
    struct Down;
    impl ChainView for Down {
        fn block_height(&self, _: Commitment) -> Result<u64, RpcError> {
            Err(RpcError::Server {
                method: "getBlockHeight".into(),
                status: 502,
            })
        }
        fn statuses(&self, _: &[Signature]) -> Result<Vec<Option<SignatureStatus>>, RpcError> {
            unreachable!()
        }
    }
    let mut a = attempt(vec![member(1)], RouteId::Rpc);
    let router = Recorder::default();
    assert!(matches!(
        a.step(&Down, &router, &DefaultV1Submission),
        Step::Continue {
            reason: Stalled::ChainUnavailable(_),
            resent: false
        }
    ));
    assert!(router.sent.borrow().is_empty());
}

#[test]
fn restart_resumes_signed_attempts_with_their_exact_bytes_and_abandons_unsigned_ones() {
    let dir = TempDir::new("exec-recovery");
    let path = dir.join("wal");
    let resumed = IntentId::derive(&StrategyId("s".into()), b"resumed", 0, 1);
    let unsigned = IntentId::derive(&StrategyId("s".into()), b"unsigned", 0, 1);
    let finished = IntentId::derive(&StrategyId("s".into()), b"finished", 0, 1);
    let members = vec![member(9)];
    {
        let mut j = FileJournal::open(&path, FileSyncer).unwrap();
        j.append(
            resumed,
            0,
            RecordKind::Planned,
            &records::planned(RouteId::Rpc, 5_000, &["default-v1"], serde_json::json!({})),
        )
        .unwrap();
        j.append(resumed, 0, RecordKind::Signed, &records::signed(&members))
            .unwrap();
        j.append(
            resumed,
            0,
            RecordKind::Submitted,
            &records::submitted(None, Some("503")),
        )
        .unwrap();
        j.append(
            unsigned,
            0,
            RecordKind::Planned,
            &records::planned(RouteId::JitoBundle, 5_000, &[], serde_json::json!({})),
        )
        .unwrap();
        j.append(
            finished,
            0,
            RecordKind::Planned,
            &records::planned(RouteId::Rpc, 5_000, &[], serde_json::json!({})),
        )
        .unwrap();
        j.append(
            finished,
            0,
            RecordKind::Terminal,
            &records::terminal(&TerminalRecord::Outcome(Outcome::Expired)),
        )
        .unwrap();
    }
    // Crash here. On restart, recovery works from the journal alone.
    let scan = FileJournal::<FileSyncer>::scan(&path).unwrap();
    let recovered = records::recover(&scan.records).unwrap();
    assert_eq!(recovered.abandon, vec![(unsigned, 0)]);
    assert_eq!(recovered.resume.len(), 1);
    let r = &recovered.resume[0];
    assert_eq!(
        (
            r.intent_id,
            r.last_valid_block_height,
            r.route,
            r.sends,
            r.send_errors
        ),
        (resumed, 5_000, RouteId::Rpc, 1, 1)
    );
    assert_eq!(
        r.members, members,
        "the exact signed bytes are resumed, never rebuilt"
    );

    // A journal whose signed record does not match its bytes is refused.
    let mut bad = scan.records.clone();
    let signed_at = bad
        .iter()
        .position(|r| r.kind == RecordKind::Signed)
        .unwrap();
    bad[signed_at].payload = records::signed(&[SignedMember {
        signature: Signature::new([1; 64]),
        bytes: members[0].bytes.clone(),
    }]);
    assert!(records::recover(&bad).is_err());
}

/// Routes the block engine refuses; RPC accepts.
#[derive(Default)]
struct FailingBlockEngine {
    sent: RefCell<Vec<(RouteId, Vec<Vec<u8>>)>>,
}

impl Router for FailingBlockEngine {
    fn submit(&self, route: RouteId, members: &[SignedMember]) -> Result<Option<String>, RpcError> {
        self.sent
            .borrow_mut()
            .push((route, members.iter().map(|m| m.bytes.clone()).collect()));
        match route {
            RouteId::JitoBundle => Err(RpcError::RateLimited {
                method: "sendBundle".into(),
            }),
            RouteId::Rpc => Ok(None),
        }
    }
}

fn pending(rounds: usize) -> Script {
    Script::new(
        (0..rounds)
            .map(|i| (100 + i as u64, 99, vec![None]))
            .collect(),
    )
}

#[test]
fn fallback_sends_a_single_transaction_bundle_over_rpc_once_the_block_engine_fails() {
    use tool_execution::FallbackV1Submission;
    let chain = pending(3);
    let router = FailingBlockEngine::default();
    let mut a = attempt(vec![member(7)], RouteId::JitoBundle);
    a.send_errors = 1; // the first submission already failed
    for _ in 0..2 {
        a.step(&chain, &router, &FallbackV1Submission);
    }
    let sent = router.sent.borrow();
    let rpc: Vec<&Vec<Vec<u8>>> = sent
        .iter()
        .filter(|(r, _)| *r == RouteId::Rpc)
        .map(|(_, b)| b)
        .collect();
    assert!(
        !rpc.is_empty(),
        "RPC used after repeated block-engine failures"
    );
    assert!(
        sent.iter()
            .all(|(_, b)| *b == vec![member(7).bytes.clone()]),
        "every route carries the identical signed bytes: nothing is re-signed"
    );
}

#[test]
fn fallback_never_splits_a_multi_transaction_bundle_and_default_never_falls_back() {
    use tool_execution::FallbackV1Submission;
    let router = FailingBlockEngine::default();
    let mut bundle = attempt(vec![member(1), member(2)], RouteId::JitoBundle);
    bundle.send_errors = 5;
    bundle.step(&pending(1), &router, &FallbackV1Submission);
    let mut single = attempt(vec![member(3)], RouteId::JitoBundle);
    single.send_errors = 5;
    single.step(&pending(1), &router, &DefaultV1Submission);
    assert!(
        router
            .sent
            .borrow()
            .iter()
            .all(|(r, _)| *r == RouteId::JitoBundle),
        "atomic bundles stay atomic; the default policy keeps one route"
    );
}

#[test]
fn policies_resolve_by_configured_name() {
    assert!(tool_execution::submission_policy("default-v1").is_some());
    assert!(tool_execution::submission_policy("fallback-v1").is_some());
    assert!(tool_execution::submission_policy("fast-and-loose").is_none());
}
