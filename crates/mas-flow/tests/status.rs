//! What operators see at each stage.

mod common;

use common::{commit, Setup, NOW};
use mas_core::{OutOpts, Space, Step, Template, Tuple};
use mas_demo::{names, CONTRACT};
use mas_flow::{status, Blocker, Removal, Status};
use mas_trust::{Digest, FixtureRun, OnOff, Phase, TaskRole, TestResult};
use mas_vocab::kinds::*;
use mas_vocab::{obligation_key, out_kind, CommitId, Kind, KitSelector, DEFAULT_SPACE};

async fn look(s: &Setup) -> Status {
    // Anybody may ask, not only the rules.
    status(&s.owner("carol"), CONTRACT).await.unwrap()
}

/// The blockers, after checking that a pass indeed does not issue the removal.
async fn blockers(s: &Setup) -> Vec<Blocker> {
    let status = look(s).await;
    let printed = status.to_string();
    assert!(printed.contains("removal blocked: "), "{printed}");
    match &status.changes[0].removal {
        Removal::Blocked(by) => {
            assert!(!by.is_empty());
            by.clone()
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn status_names_the_blocking_guard_at_each_stage() {
    let s = Setup::new().await;
    let all = || ["b", "c", "d"].map(String::from).to_vec();
    let not_fanned_out = Blocker::FanOutIncomplete(all());
    let want = [Blocker::ExpandNotMerged, not_fanned_out.clone()];
    assert_eq!(blockers(&s).await, want);
    s.expand().await;
    assert_eq!(blockers(&s).await, [not_fanned_out]);
    s.tick().await;

    let states = |state| all().into_iter().map(|r| (r, state)).collect();
    let open = Blocker::Obligations(states(ObligationState::Open));
    assert_eq!(blockers(&s).await, [open]);
    s.set("d", ObligationState::Exhausted).await;
    s.prove("b", commit(1)).await;
    s.prove("c", commit(2)).await;
    let last = Blocker::Obligations(vec![("d".into(), ObligationState::Exhausted)]);
    assert_eq!(blockers(&s).await, [last]);

    let alice = s.owner("alice");
    s.world
        .ask_question(&alice, "unit", "Pieces?")
        .await
        .unwrap();
    s.prove("d", commit(3)).await;
    let question = Blocker::OpenQuestions(vec!["unit".into()]);
    assert_eq!(blockers(&s).await, [question]);
    assert!(s.tick().await.is_idle());

    s.world
        .close_question(&alice, "unit", "Yes")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(look(&s).await.changes[0].removal, Removal::Satisfiable);
    assert_eq!(s.tick().await.removals.len(), 1);
    assert_eq!(look(&s).await.changes[0].removal, Removal::Issued);

    // Still known once the task is gone.
    s.work_off("alice", "a", TaskRole::Contract).await;
    assert_eq!(look(&s).await.changes[0].removal, Removal::Issued);
    s.merge("a", TaskRole::Contract, s.world.d1(), commit(4))
        .await;
    let removal = look(&s).await.changes[0].removal.clone();
    assert_eq!(removal, Removal::Merged(commit(4)));

    let problem = Problem {
        key: "elsewhere".into(),
        state: IssueState::Open,
        text: "Something is wrong".into(),
    };
    out_kind(&alice, DEFAULT_SPACE, &problem).await.unwrap();
    assert_eq!(look(&s).await.problems, ["elsewhere"]);
}

#[tokio::test]
async fn status_shows_work_in_progress() {
    let s = Setup::fanned_out().await;
    let (_, claimed) = s.claim("bob", "b", TaskRole::Adapt).await;
    let request = |subject: CommitId, phase, old_path| VerifyRequest {
        realm: "b".into(),
        base: commit(1),
        tests_from: commit(1),
        subject,
        phase,
        kit: KitSelector::PreExisting,
        fixture: Some(FixtureRun {
            realm: "a".into(),
            commit: commit(0xa).into(),
            old_path,
        }),
        contract: CONTRACT.into(),
        target: s.world.d1().into(),
        role: TaskRole::Adapt,
        obligation: Some(obligation_key(CONTRACT, "b")),
        runs: 1,
        policy: None,
    };
    let runner = s.handle(names::RUNNER);
    // The content is not status's business, so any envelope will do.
    let envelope = s.world.realm("b").unwrap().signed_policy.envelope.clone();
    for (n, result) in [TestResult::Failed, TestResult::Passed]
        .into_iter()
        .enumerate()
    {
        let evidence = Evidence {
            request: request(commit(5 + n as u32), Phase::Green, OnOff::Off),
            result,
            statement: Digest::of_bytes([n as u8]),
            kit_manifest: Digest::of_bytes("kit"),
            envelope: envelope.clone(),
            log: Digest::of_bytes("log"),
        };
        out_kind(&runner, DEFAULT_SPACE, &evidence).await.unwrap();
    }
    let pending = request(commit(6), Phase::Regression, OnOff::On);
    let merger = s.handle(&names::merge_actor("b"));
    out_kind(&merger, DEFAULT_SPACE, &pending).await.unwrap();

    let status = look(&s).await;
    assert_eq!(status.head.as_deref(), Some(s.world.d1()));
    assert_eq!(status.changes[0].expanded, Some(commit(0xa)));
    let realms: Vec<_> = status.consumers.iter().map(|c| c.realm.as_str()).collect();
    assert_eq!(realms, ["b", "c", "d"]);
    let o = status.consumers[0].obligation.as_ref().unwrap();
    assert_eq!((o.state, o.round), (ObligationState::Open, 0));

    // The expand task was never worked off in this test.
    assert_eq!(status.tasks.len(), 4);
    let task = status.tasks.iter().find(|t| t.realm == "b").unwrap();
    assert_eq!(task.lease, claimed.tuple.envelope.lease);
    assert_eq!((task.attempt, task.dead), (0, false));

    assert_eq!(status.pending.len(), 1);
    assert_eq!(status.pending[0].phase, Phase::Regression);
    assert_eq!(status.evidence.len(), 1, "only the newest");
    assert_eq!(status.evidence[0].result, TestResult::Passed);

    let printed = status.to_string();
    for part in [
        "contract inventory: head ",
        "a expanded as 0000000000",
        "removal blocked: obligation of b is open, c is open, d is open",
        "open to owner, attempt 0/5, claimed by agent-bob",
        "verify b adapt regression 0000000000 with pre-existing: waiting for a runner",
        "evidence b adapt green 0000000000 with pre-existing: PASSED",
    ] {
        assert!(printed.contains(part), "{part:?} missing in\n{printed}");
    }
    serde_json::to_string(&status).unwrap();
}

#[tokio::test]
async fn an_unknown_contract_has_an_empty_status() {
    let s = Setup::new().await;
    let status = status(&s.flow(), "nothing").await.unwrap();
    assert_eq!(status.head, None);
    assert!(status.changes.is_empty() && status.tasks.is_empty());
    assert!(status
        .to_string()
        .starts_with("contract nothing: head unknown"));
}

/// Matches the guards of the gate's step, but cannot be read.
fn broken(s: &Setup, kind: &str) -> Tuple {
    let t = Tuple::new(DEFAULT_SPACE, kind);
    match kind {
        Problem::KIND => t.field("key", "x").field("state", "open"),
        Question::KIND => t
            .field("contract", CONTRACT)
            .field("locus", "x")
            .field("state", "open"),
        Obligation::KIND => t
            .field("contract", CONTRACT)
            .field("target", s.world.d1())
            .field("state", "open"),
        MergeRecord::KIND => t
            .field("contract", CONTRACT)
            .field("realm", "a")
            .field("role", "contract")
            .field("target", s.world.d1()),
        _ => t.field("contract", CONTRACT),
    }
}

#[tokio::test]
async fn ready_means_that_the_next_pass_issues_the_removal() {
    for kind in [
        Problem::KIND,
        Question::KIND,
        Obligation::KIND,
        Dependency::KIND,
        MergeRecord::KIND,
    ] {
        let s = Setup::fanned_out().await;
        let who = match kind {
            Obligation::KIND | MergeRecord::KIND => s.handle(&names::merge_actor("b")),
            _ => s.owner("carol"),
        };
        s.prove_all().await;
        let out = who.out(broken(&s, kind), OutOpts::new()).await.unwrap();
        assert!(s.tick().await.is_idle(), "{kind}");
        let id = out.tuple.id();
        let want = Blocker::Unreadable {
            kind: kind.into(),
            ids: vec![id],
        };
        assert_eq!(blockers(&s).await, [want], "{kind}");

        // Merge records are there to stay.
        if kind != MergeRecord::KIND {
            let step = Step::new().take(Template::new(DEFAULT_SPACE, kind).id(id));
            who.step(&step, NOW).await.unwrap().unwrap();
            let removal = look(&s).await.changes[0].removal.clone();
            assert_eq!(removal, Removal::Satisfiable, "{kind}");
            assert_eq!(s.tick().await.removals.len(), 1, "{kind}");
        }
    }
}

#[tokio::test]
async fn a_proven_consumer_without_a_merge_record_holds_the_removal_back() {
    let s = Setup::without(&["c", "d"]).await;
    s.expand().await;
    s.tick().await;
    s.set("b", ObligationState::Proven).await;
    assert!(s.tick().await.is_idle());
    let missing = Blocker::MergeNotRecorded(vec!["b".into()]);
    assert_eq!(blockers(&s).await, [missing]);
}

#[tokio::test]
async fn status_says_that_a_change_waits_for_the_one_before() {
    let s = Setup::fanned_out().await;
    let d1 = s.world.d1();
    let change = Change {
        from: d1.into(),
        to: "d2".into(),
        ..s.world.change()
    };
    s.propose(CONTRACT, Some(d1), "d2", change).await;
    s.merge("a", TaskRole::Expand, "d2", commit(0xa2)).await;
    s.prove_all().await;
    s.tick().await;
    let status = look(&s).await;
    assert_eq!(status.changes[0].removal, Removal::Issued);
    match &status.changes[1].removal {
        Removal::Blocked(by) => assert_eq!(by[0], Blocker::EarlierRemoval(d1.into())),
        other => panic!("{other:?}"),
    }
    let printed = status.to_string();
    assert!(printed.contains("has not merged"), "{printed}");
}

#[tokio::test]
async fn an_unreadable_tuple_the_gate_ignores_blocks_nothing() {
    let s = Setup::fanned_out().await;
    s.prove_all().await;
    let actor = s.handle(&names::merge_actor("b"));
    for (kind, field, value) in [
        (Question::KIND, "contract", "another"),
        (Question::KIND, "state", "closed"),
        (Problem::KIND, "state", "closed"),
        // Nobody could withdraw it.
        (MergeRecord::KIND, "realm", "b"),
    ] {
        let tuple = broken(&s, kind).field(field, value);
        actor.out(tuple, OutOpts::new()).await.unwrap();
    }
    assert_eq!(look(&s).await.changes[0].removal, Removal::Satisfiable);
    assert_eq!(s.tick().await.removals.len(), 1);
}
