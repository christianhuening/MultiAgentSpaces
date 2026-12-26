//! What operators see at each stage.

mod common;

use std::time::Duration;

use common::{commit, Setup, NOW};
use mas_core::{OutOpts, Space, Step, Template, Tuple};
use mas_demo::{names, CONTRACT, TRUST_DOMAIN};
use mas_flow::{status, Blocker, Removal, Status};
use mas_trust::{
    sign_statement, Audience, BaseRef, Digest, Discharges, FixtureRun, KitRef, LogRef,
    NonVacuityCounts, OnOff, OracleClass, Phase, Revocation, RunCounts, RunnerIdentity, Statement,
    TaskRole, TestExecution, TestResult, TestsRef,
};
use mas_vocab::kinds::*;
use mas_vocab::{
    obligation_key, out_kind, CommitId, Kind, KitSelector, DEFAULT_SPACE, FIRST_ROUND,
};

async fn look(s: &Setup) -> Status {
    // Anybody may ask, not only the rules.
    let carol = s.owner("carol");
    status(&carol, s.world.verifier(), CONTRACT).await.unwrap()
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
    let green = |n| request(commit(n), Phase::Green, OnOff::Off);
    let failed = evidence(&s, green(5), TestResult::Failed);
    let passed = evidence(&s, green(6), TestResult::Passed);
    // Newer, but the runner did not sign it like this.
    let lie = Evidence {
        result: TestResult::Failed,
        ..evidence(&s, green(7), TestResult::Passed)
    };
    for evidence in [failed, passed, lie] {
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
    assert_eq!((o.state, o.round), (ObligationState::Open, FIRST_ROUND));

    assert_eq!(status.tasks.len(), 3);
    let task = status.tasks.iter().find(|t| t.realm == "b").unwrap();
    assert_eq!(task.lease, claimed.tuple.envelope.lease);
    assert_eq!((task.attempt, task.dead), (0, false));

    assert_eq!(status.pending.len(), 1);
    assert_eq!(status.pending[0].phase, Phase::Regression);
    assert_eq!(status.evidence.len(), 1, "only the newest");
    assert_eq!(status.evidence[0].result, TestResult::Passed);
    assert_eq!(status.evidence[0].subject, commit(6));
    assert_eq!(status.unverified.len(), 1);
    assert_eq!(status.unverified[0].kind, Evidence::KIND);

    let printed = status.to_string();
    for part in [
        "contract inventory: head ",
        "a expanded as 0000000000",
        "removal blocked: obligation of b is open, c is open, d is open",
        "open to owner, attempt 0/5, claimed by agent-bob",
        "verify b adapt regression 0000000000 with pre-existing: waiting for a runner (mas run runner)",
        "evidence b adapt green 0000000000 with pre-existing: PASSED",
        "unverified evidence tuple ",
        " by runner, about realm b: ",
    ] {
        assert!(printed.contains(part), "{part:?} missing in\n{printed}");
    }
    serde_json::to_string(&status).unwrap();
}

/// A control has to fail. If it did for a reason that shows nothing, that must be seen.
#[tokio::test]
async fn failures_that_show_nothing_are_called_that() {
    let s = Setup::fanned_out().await;
    let runner = s.handle(names::RUNNER);
    for (reason, broken, cut_short, printed) in [
        ("t.T.other", false, false, "FAILED"),
        (
            TestExecution::BROKEN,
            true,
            false,
            "did not compile before the change either, shows nothing",
        ),
        (
            TestExecution::TIMED_OUT,
            false,
            true,
            "cut short, shows nothing",
        ),
    ] {
        let request = VerifyRequest {
            realm: "b".into(),
            base: commit(1),
            tests_from: commit(1),
            subject: commit(1),
            phase: Phase::Control,
            kit: KitSelector::PreExisting,
            fixture: None,
            contract: CONTRACT.into(),
            target: s.world.d1().into(),
            role: TaskRole::Adapt,
            obligation: None,
            runs: 1,
            policy: None,
        };
        let evidence = signed(&s, request, TestResult::Failed, |run| {
            run.failed_tests.push(reason.into());
        });
        let tuple = evidence.to_tuple(DEFAULT_SPACE).unwrap();
        runner.out(tuple, OutOpts::new()).await.unwrap();
        let status = look(&s).await;
        let shown = &status.evidence[0];
        assert_eq!((shown.broken, shown.cut_short), (broken, cut_short));
        let line = format!("evidence b adapt control 0000000000 with pre-existing: {printed}\n");
        assert!(status.to_string().contains(&line), "{status}");
    }
}

fn evidence(s: &Setup, request: VerifyRequest, result: TestResult) -> Evidence {
    signed(s, request, result, |_| {})
}

/// The runner's word on a request.
fn signed(
    s: &Setup,
    request: VerifyRequest,
    result: TestResult,
    edit: impl FnOnce(&mut TestExecution),
) -> Evidence {
    let passed = result == TestResult::Passed;
    let test = |yes: bool| Vec::from_iter(yes.then(|| "t.T.test".to_owned()));
    let kit = Digest::of_bytes("kit");
    let mut run = TestExecution {
        result,
        audience: Audience {
            space_id: s.world.space_id().into(),
        },
        runner: RunnerIdentity {
            identity: names::RUNNER.into(),
            trust_domain: TRUST_DOMAIN.into(),
        },
        phase: request.phase,
        kit: KitRef {
            manifest_digest: kit.clone(),
            role: "pre-existing".into(),
            oracle: OracleClass::PreExisting,
            author: names::RUNNER.into(),
        },
        tests: TestsRef {
            tree_digest: Digest::of_bytes("tests"),
            source_commit: Some(request.tests_from.to_string()),
        },
        fixture: request.fixture.clone(),
        lineage: mas_trust::Lineage {
            contract: request.contract.clone(),
            target: request.target.clone(),
        },
        discharges: request.obligation.clone().map(|obligation| Discharges {
            obligation,
            attempt: 1,
        }),
        base: BaseRef {
            commit: request.base.to_string(),
        },
        runs: RunCounts {
            n: 1,
            passed: passed.into(),
        },
        non_vacuity: NonVacuityCounts {
            declared: 1,
            executed: 1,
            skipped: 0,
        },
        passed_tests: test(passed),
        failed_tests: test(!passed),
        policy: None,
        log: LogRef { rev: 1 },
        started_at: Default::default(),
        finished_at: Default::default(),
    };
    edit(&mut run);
    let statement = Statement::test_execution(&request.realm, request.subject.as_str(), run);
    let envelope = sign_statement(&statement, s.world.key(names::RUNNER).unwrap()).unwrap();
    Evidence {
        request,
        result,
        statement: envelope.statement_digest().unwrap(),
        kit_manifest: kit,
        envelope,
        log: Digest::of_bytes("log"),
    }
}

/// What people are told has merged is what a merge actor signed, by the newest trust policy.
#[tokio::test]
async fn merge_records_that_do_not_count_are_named_and_not_believed() {
    let s = Setup::new().await;
    let d1 = s.world.d1();
    let key_b = s.world.key(&names::merge_actor("b")).unwrap();
    let forged = s.signed_by(
        key_b,
        s.merge_record("a", TaskRole::Contract, d1, commit(1)),
    );
    let mut want = vec![s.plant("b", &forged).await];
    let forged = MergeRecord {
        role: TaskRole::Expand,
        ..s.merge_record("a", TaskRole::Contract, "d9", commit(2))
    };
    want.push(s.plant("b", &forged).await);
    let status = look(&s).await;
    assert_eq!(status.changes[0].expanded, None);
    let Removal::Blocked(by) = &status.changes[0].removal else {
        panic!("{status}")
    };
    assert_eq!(by[0], Blocker::ExpandNotMerged);
    let ids: Vec<_> = status.unverified.iter().map(|u| u.id).collect();
    assert_eq!(ids, want);
    let line = format!(
        "unverified merge-record tuple {} by merge-b, about realm a: ",
        want[0]
    );
    assert!(status.to_string().contains(&line), "{status}");

    s.expand().await;
    assert_eq!(look(&s).await.changes[0].expanded, Some(commit(0xa)));
    let key_id = s.world.key(&names::merge_actor("a")).unwrap().key_id();
    let distrust_from_rev = 0;
    s.trust(names::ROOT, 2, |t| {
        t.revoked.push(Revocation {
            key_id,
            distrust_from_rev,
        })
    })
    .await;
    let status = look(&s).await;
    assert_eq!(status.changes[0].expanded, None);
    assert_eq!(status.unverified.len(), 3);
}

/// The merge actors work in two spaces. What they did in the other one opens no gate here,
/// and people are told which space it was.
#[tokio::test]
async fn merges_of_another_space_open_no_gate() {
    let s = Setup::fanned_out().await;
    let d1 = s.world.d1();
    let mut replayed = Vec::new();
    for (n, realm) in ["b", "c", "d"].into_iter().enumerate() {
        let record = s.merge_record(realm, TaskRole::Adapt, d1, commit(0xb0 + n as u32));
        let key = s.world.key(&names::merge_actor(realm)).unwrap();
        let record = Setup::signed_for("elsewhere", key, record);
        replayed.push(s.plant(realm, &record).await);
        s.set(realm, ObligationState::Proven).await;
    }
    assert!(s.tick().await.removals.is_empty());
    let status = look(&s).await;
    let Removal::Blocked(by) = &status.changes[0].removal else {
        panic!("{status}")
    };
    let missing = ["b", "c", "d"].map(String::from).to_vec();
    assert_eq!(by[..], [Blocker::MergeNotRecorded(missing)]);
    let ids: Vec<_> = status.unverified.iter().map(|u| u.id).collect();
    assert_eq!(ids, replayed);
    let why = format!(
        "statement was made for space \"elsewhere\", this is space {:?}",
        s.world.space_id()
    );
    assert!(status.to_string().contains(&why), "{status}");

    // Those of this space do.
    for (n, realm) in ["b", "c", "d"].into_iter().enumerate() {
        let candidate = commit(0xb0 + n as u32);
        s.merge(realm, TaskRole::Adapt, d1, candidate).await;
    }
    assert_eq!(s.tick().await.removals.len(), 1);
}

#[tokio::test]
async fn an_unknown_contract_has_an_empty_status() {
    let s = Setup::new().await;
    let verifier = s.world.verifier();
    let status = status(&s.flow(), verifier, "nothing").await.unwrap();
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
            .field("target", s.world.d1())
            .field("candidate", commit(9).as_str()),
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
    ] {
        let s = Setup::fanned_out().await;
        let who = match kind {
            Obligation::KIND => s.handle(&names::merge_actor("b")),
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

        let step = Step::new().take(Template::new(DEFAULT_SPACE, kind).id(id));
        who.step(&step, NOW).await.unwrap().unwrap();
        let removal = look(&s).await.changes[0].removal.clone();
        assert_eq!(removal, Removal::Satisfiable, "{kind}");
        assert_eq!(s.tick().await.removals.len(), 1, "{kind}");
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
        // Looks like a record of the removal, but proves none. Nobody could withdraw it.
        (MergeRecord::KIND, "realm", "a"),
    ] {
        let tuple = broken(&s, kind).field(field, value);
        actor.out(tuple, OutOpts::new()).await.unwrap();
    }
    assert_eq!(look(&s).await.changes[0].removal, Removal::Satisfiable);
    assert_eq!(s.tick().await.removals.len(), 1);
}

#[tokio::test]
async fn a_merge_record_without_a_contract_is_reported() {
    let s = Setup::new().await;
    let actor = s.handle(&names::merge_actor("b"));
    let mut ids = Vec::new();
    let bare = || Tuple::new(DEFAULT_SPACE, MergeRecord::KIND).field("realm", "a");
    for tuple in [bare(), bare().field("contract", 7)] {
        ids.push(actor.out(tuple, OutOpts::new()).await.unwrap().tuple.id());
    }
    let other = bare().field("contract", "another");
    actor.out(other, OutOpts::new()).await.unwrap();
    let status = look(&s).await;
    let found: Vec<_> = status.unreadable.iter().map(|u| u.id).collect();
    assert_eq!(found, ids);
    assert!(status.unreadable.iter().all(|u| u.contract.is_none()));
}

#[tokio::test]
async fn a_removal_that_was_given_up_is_not_under_way() {
    let s = Setup::fanned_out().await;
    s.prove_all().await;
    s.tick().await;
    let alice = s.handle(&names::agent("alice"));
    let live = Task::template().role(TaskRole::Contract);
    let task = s.tasks(TaskRole::Contract).await.remove(0);
    let ttl = Duration::from_secs(120);
    while alice.rd(&live, NOW).await.unwrap().is_some() {
        s.clock.advance(ttl);
        let _ = alice.claim(&live, ttl, NOW).await.unwrap();
    }
    let status = look(&s).await;
    assert_eq!(status.changes[0].removal, Removal::GivenUp);
    assert!(status.to_string().contains("removal given up"), "{status}");
    out_kind(&s.owner("alice"), DEFAULT_SPACE, &task.item)
        .await
        .unwrap();
    assert_eq!(look(&s).await.changes[0].removal, Removal::Issued);
}

#[tokio::test]
async fn a_waiver_and_a_change_nobody_vouches_for_are_named() {
    let s = Setup::fanned_out().await;
    s.set("b", ObligationState::Waived).await;
    let forged = Change {
        from: s.world.d1().into(),
        to: "d9".into(),
        ..s.world.change()
    };
    let bob = s.owner("bob");
    let out = out_kind(&bob, DEFAULT_SPACE, &forged).await.unwrap();
    let status = look(&s).await;
    assert_eq!(status.changes.len(), 1);
    let found: Vec<_> = status.unverified.iter().map(|u| u.id).collect();
    assert_eq!(found, [out.tuple.id(), s.obligation("b").await.id()]);
    let blocked = blockers(&s).await;
    assert!(
        matches!(&blocked[..], [Blocker::Obligations(o)] if o.len() == 3),
        "{blocked:?}"
    );
}

/// Whoever waits has to be able to see for whom.
#[tokio::test]
async fn status_says_who_has_a_patch_and_why_work_was_given_back() {
    let s = Setup::fanned_out().await;
    let ttl = std::time::Duration::from_secs(60);
    let patch = s.work_off("bob", "b", TaskRole::Adapt).await;
    let printed = look(&s).await.to_string();
    let line = format!("patch #{patch} b adapt");
    assert!(printed.contains(&line), "{printed}");
    assert!(
        printed.contains("by bob: no merge actor of b has taken it yet (mas run merge)"),
        "{printed}"
    );

    let actor = s.handle(&names::merge_actor("b"));
    for why in [
        "no evidence yet",
        "a problem is open\n  removal merged as d1",
    ] {
        let claimed = actor.claim(&Patch::template(), ttl, NOW).await.unwrap();
        let claimed = claimed.unwrap();
        let printed = look(&s).await.to_string();
        assert!(printed.contains("being judged by merge-b"), "{printed}");
        actor
            .release(claimed.id(), claimed.fence, why)
            .await
            .unwrap();
    }
    let (agent, claimed) = s.claim("carol", "c", TaskRole::Adapt).await;
    agent
        .release(claimed.id(), claimed.fence, "no space left on device")
        .await
        .unwrap();
    let status = look(&s).await;
    let back = status.patches[0].given_back.as_ref().unwrap();
    assert_eq!((back.times, back.by.as_str()), (2, "merge-b"));
    let printed = status.to_string();
    assert!(
        printed.contains(
            "undecided; given back 2 times, last by merge-b: a problem is open;   removal"
        ),
        "{printed}"
    );
    assert!(
        printed.contains("given back once, last by agent-carol: no space left on device"),
        "{printed}"
    );
}

/// Nearly everything in it was written by others, and none of it may pass for a line of ours.
#[tokio::test]
async fn no_text_breaks_out_of_its_line() {
    let s = Setup::fanned_out().await;
    let before = look(&s).await.to_string().lines().count();
    let bob = s.owner("bob");
    let nasty = "x\n  change d0 -> d1, a expanded\u{202e}\n    removal merged as deadbeef";
    let question = Question {
        contract: mas_demo::CONTRACT.into(),
        locus: nasty.into(),
        state: IssueState::Open,
        text: String::new(),
        answer: None,
    };
    out_kind(&bob, DEFAULT_SPACE, &question).await.unwrap();
    let problem = Problem {
        key: nasty.into(),
        state: IssueState::Open,
        text: String::new(),
    };
    out_kind(&bob, DEFAULT_SPACE, &problem).await.unwrap();
    let printed = look(&s).await.to_string();
    assert_eq!(printed.lines().count(), before + 2, "{printed}");
    assert!(!printed.contains('\u{202e}'));
}
