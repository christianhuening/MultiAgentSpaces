//! From verified evidence to a merge, or not.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use mas_core::{Space, Step, Template};
use mas_demo::{names, CONSUMERS, CONTRACT};
use mas_kernel::SystemClock;
use mas_merge::{reason, MergeConfig, MergeError, Outcome};
use mas_trust::{
    sign_statement, Lineage, OnOff, OracleClass, Phase, Policy, RequireLine, Statement,
    SubjectSelector, TaskRole, TestResult,
};
use mas_vocab::kinds::{
    Evidence, IssueState, MergeIntent, MergeRecord, Obligation, ObligationState, Patch, Problem,
    Rejection, Verdict, VerifyRequest,
};
use mas_vocab::{
    out_kind, BlobStore, CommitId, Git, Kind, KitSelector, StepExt, DEFAULT_SPACE as DEV,
};
use tokio_util::sync::CancellationToken;

type Answers = Box<dyn Fn(&VerifyRequest) -> Answer + Send>;

fn hasty(b: &Bench, realm: &str) -> Actor {
    b.actor_with(MergeConfig {
        evidence_timeout: Duration::from_millis(150),
        ..b.config(realm)
    })
}

#[tokio::test]
async fn adapt_lands_the_deterministic_candidate() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    let base = b.head("b").await;
    let id = b.offer("bob", "b", "stock_report/x.py").await;
    let patch = b.all::<Patch>().await.remove(0);
    let candidate = b.expect_merge("b").await;

    let diff = b.world.blobs().get(&patch.diff).await.unwrap();
    let url = &b.world.realm("b").unwrap().tuple.repo_url;
    let again = Git::new()
        .build_candidate(url, "b", &base, &diff, patch.envelope.created_at)
        .await
        .unwrap();
    assert_eq!(candidate, again.commit);
    assert_eq!(b.head("b").await, candidate);
    assert_eq!(b.moves("b"), 1);

    let verdicts = b.all::<Verdict>().await;
    let verdict = verdicts.iter().find(|v| v.realm == "b").unwrap();
    assert!(verdict.satisfied);
    let signed = verdict.verify(b.world.verifier()).unwrap();
    assert_eq!(signed.signers()[0].subject, "merge-b");
    let record = b.records("b").await.remove(0);
    record.verify(b.world.verifier()).unwrap();
    assert_eq!((record.patch, &record.base), (id, &base));
    assert_eq!(b.obligation("b").await, (ObligationState::Proven, 1));
    assert!(b.all::<Patch>().await.is_empty());
    assert!(b.all::<Rejection>().await.is_empty());

    // The requests of section 11.4, against the provider's merged expansion.
    let expanded = b.records("a").await.remove(0).candidate.to_string();
    let evidence = b.all::<Evidence>().await;
    let mut asked: Vec<_> = evidence
        .iter()
        .filter(|e| e.request.realm == "b")
        .map(|e| {
            let r = &e.request;
            let fixture = r.fixture.clone().unwrap();
            assert_eq!((fixture.realm.as_str(), &fixture.commit), ("a", &expanded));
            assert_eq!((&r.tests_from, &r.base), (&base, &base));
            assert_eq!(r.obligation.as_deref(), Some("inventory/b"));
            (r.phase, r.subject.clone(), fixture.old_path, r.runs)
        })
        .collect();
    asked.sort_by_key(|a| a.0);
    let want = [
        (Phase::Control, base, OnOff::Off, 1),
        (Phase::Green, candidate.clone(), OnOff::Off, 2),
        (Phase::Regression, candidate, OnOff::On, 1),
    ];
    assert_eq!(asked, want);
}

#[tokio::test]
async fn tests_that_do_not_discriminate_are_no_proof() {
    let b = Bench::expanded().await;
    let _runner = b.runner(|_| Answer::Signed(TestResult::Passed));
    let base = b.head("b").await;
    b.offer("bob", "b", "stock_report/x.py").await;
    let detail = rejected(one(&b.actor("b")).await, reason::POLICY_UNSATISFIED);
    assert!(detail.contains("[0] Control: not satisfied"), "{detail}");
    assert_eq!(b.head("b").await, base);
    assert_eq!(b.tasks("b").await[0].round, 2);
    let verdicts = b.all::<Verdict>().await;
    assert!(verdicts.iter().all(|v| v.realm != "b"));
}

#[tokio::test]
async fn forged_or_misplaced_evidence_never_satisfies() {
    let b = Bench::expanded().await;
    let base = b.head("b").await;
    let elsewhere = base.clone();
    let bad: [Answers; 2] = [
        Box::new(|r| match r.phase {
            Phase::Green => Answer::Forged(names::agent("bob")),
            _ => truth(r),
        }),
        Box::new(move |r| match r.phase {
            Phase::Green => Answer::Misplaced(elsewhere.clone()),
            _ => truth(r),
        }),
    ];
    b.offer("bob", "b", "stock_report/x.py").await;
    for answer in bad {
        let _runner = b.runner(answer);
        let why = deferred(one(&hasty(&b, "b")).await);
        assert!(why.contains("Green of b"), "{why}");
        assert_eq!(b.head("b").await, base);
        // Nor does it cost the author a round.
        assert_eq!(b.obligation("b").await, (ObligationState::Open, 1));
        assert!(b.all::<Rejection>().await.is_empty());
    }
}

/// Bad evidence that arrives first does not shut out the genuine answer.
#[tokio::test]
async fn a_forgery_does_not_forestall_the_truth() {
    let b = Bench::expanded().await;
    b.offer("bob", "b", "stock_report/x.py").await;
    let _forger = b.runner(|_| Answer::Forged(names::agent("bob")));
    let actor = b.actor("b");
    let job = tokio::spawn(async move { one(&actor).await });
    let forged = loop {
        let all = b.all::<Evidence>().await;
        let forged: Vec<_> = all.into_iter().filter(|e| e.request.realm == "b").collect();
        if forged.len() == 3 {
            break forged;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    // Every request is answered, and still the actor waits.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!job.is_finished());
    let runner = b.handle(names::RUNNER);
    for f in forged {
        // The forgery is on the same statement, whose digest is the dedup key.
        let genuine = later_evidence(&b, &f.request);
        out_kind(&runner, DEV, &genuine).await.unwrap();
    }
    assert!(matches!(job.await.unwrap(), Outcome::Merged { .. }));
}

/// True evidence, observed one revision later than [`common::evidence`] says.
fn later_evidence(b: &Bench, r: &VerifyRequest) -> Evidence {
    use mas_trust::{sign_statement, Observed, Statement, TestExecution};
    let mut e = common::evidence(&b.world, r, &truth(r));
    let verified = b.world.verifier().verify(&e.envelope, Observed::default());
    let mut run: TestExecution = verified.unwrap().get::<TestExecution>().unwrap().clone();
    run.log.rev = 2;
    let statement = Statement::test_execution(&r.realm, r.subject.as_str(), run);
    let key = b.world.key(names::RUNNER).unwrap();
    e.envelope = sign_statement(&statement, key).unwrap();
    e.statement = e.envelope.statement_digest().unwrap();
    e
}

#[tokio::test]
async fn missing_evidence_releases_the_patch() {
    let b = Bench::expanded().await;
    let base = b.head("b").await;
    b.offer("bob", "b", "stock_report/x.py").await;
    // Only two of three are answered; and there is evidence about some other candidate.
    let runner = b.handle(names::RUNNER);
    let why = {
        let actor = hasty(&b, "b");
        let job = tokio::spawn(async move { one(&actor).await });
        b.requested().await;
        for phase in [Phase::Control, Phase::Regression] {
            let template = VerifyRequest::template().phase(phase);
            let lease = Duration::from_secs(60);
            let c = runner.claim(&template, lease, lease).await.unwrap();
            let c = c.unwrap();
            let r = VerifyRequest::from_tuple(&c.tuple.tuple).unwrap();
            let e = common::evidence(&b.world, &r, &truth(&r));
            let step = Step::new().guard(c.consume()).out_kind(DEV, &e).unwrap();
            runner.step(&step, NOW).await.unwrap().unwrap();
            let other = VerifyRequest {
                phase: Phase::Green,
                subject: b.head("c").await,
                ..r
            };
            let e = common::evidence(&b.world, &other, &truth(&other));
            out_kind(&runner, DEV, &e).await.unwrap();
        }
        deferred(job.await.unwrap())
    };
    assert!(why.contains("Green of b"), "{why}");
    let patch = b.all::<Patch>().await.remove(0);
    assert!(patch.envelope.lease.is_none());
    assert_eq!(patch.envelope.attempt, 0);
    assert!(b.all::<Rejection>().await.is_empty());
    assert_eq!(b.head("b").await, base);
    // Just the missing one is still asked for, and once it is there the patch lands.
    assert_eq!(b.all::<VerifyRequest>().await.len(), 1);
    let _runner = b.runner(truth);
    b.expect_merge("b").await;
}

#[tokio::test]
async fn an_open_problem_blocks_the_verdict() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    let base = b.head("b").await;
    let problem = Problem {
        key: Problem::key_for(CONTRACT, "rounding"),
        state: IssueState::Open,
        text: "?".into(),
    };
    let carol = b.handle(&names::owner("carol"));
    out_kind(&carol, DEV, &problem).await.unwrap();
    b.offer("bob", "b", "stock_report/x.py").await;
    let why = deferred(one(&b.actor("b")).await);
    assert!(why.contains("problem"), "{why}");
    let intents = b.all::<MergeIntent>().await;
    assert!(intents.iter().all(|i| i.realm != "b"));
    assert_eq!(b.head("b").await, base);

    let open: Template = Problem::about(DEV, CONTRACT).into();
    carol.step(&Step::new().take(open), NOW).await.unwrap();
    b.expect_merge("b").await;
}

#[tokio::test]
async fn a_lost_lease_ends_the_attempt_without_a_trace() {
    // Noticed when the evidence is in: the step that writes the verdict refuses.
    // Noticed earlier, by the failing renewal.
    for (lease, answered) in [
        (Duration::from_secs(30), true),
        (Duration::from_millis(300), false),
    ] {
        let (b, clock) = Bench::manual().await;
        let base = b.head("b").await;
        b.offer("bob", "b", "stock_report/x.py").await;
        let actor = b.actor_with(MergeConfig {
            lease,
            ..b.config("b")
        });
        let job = tokio::spawn(async move { one(&actor).await });
        b.requested().await;
        clock.advance(lease + Duration::from_secs(1));
        b.kernel.tick().await.unwrap();
        let runner = answered.then(|| b.runner(truth));
        assert_eq!(job.await.unwrap(), Outcome::LeaseLost);
        drop(runner);
        let verdicts = b.all::<Verdict>().await;
        assert!(verdicts.iter().all(|v| v.realm != "b"));
        assert_eq!(b.head("b").await, base);
        assert_eq!(b.all::<Patch>().await[0].envelope.attempt, 1);
    }
}

#[tokio::test]
async fn the_loop_runs_and_stops_promptly() {
    let b = Bench::expanded().await;
    let cancel = CancellationToken::new();
    let actor = Arc::new(b.actor("b"));
    let job = {
        let (actor, cancel) = (actor.clone(), cancel.clone());
        tokio::spawn(async move { actor.run(&cancel).await })
    };
    b.offer("bob", "b", "tests/cheat.py").await;
    let flow = b.handle(names::FLOW);
    let second = mas_vocab::kinds::Task::template().realm("b").round(2);
    let found = flow.rd(&second, Duration::from_secs(10)).await.unwrap();
    assert!(found.is_some());
    // Nobody answers this one: it is waiting for evidence when the actor is stopped.
    b.offer("bob", "b", "stock_report/x.py").await;
    b.requested().await;
    cancel.cancel();
    let end = tokio::time::timeout(Duration::from_secs(2), job).await;
    end.unwrap().unwrap().unwrap();
    let patch = b.all::<Patch>().await.remove(0);
    assert!(patch.envelope.lease.is_none());
}

#[tokio::test]
async fn a_key_without_standing_gets_nowhere() {
    let b = Bench::expanded().await;
    b.offer("bob", "b", "stock_report/x.py").await;
    let actor = mas_merge::MergeActor::new(
        b.handle("merge-b"),
        b.world.blobs().clone(),
        b.world.key("merge-c").unwrap().clone(),
        b.world.root_public(),
        b.config("b"),
    );
    let result = actor.process_one(NOW, &CancellationToken::new()).await;
    assert!(matches!(result, Err(MergeError::NotReady(_))), "{result:?}");
    assert!(b.all::<Patch>().await[0].envelope.lease.is_none());
}

/// Answers that no longer count are no answers: a runner that is merely slow must not cost a
/// round.
#[tokio::test]
async fn distrusted_evidence_is_asked_for_again_and_waited_for() {
    let b = Bench::expanded().await;
    let carol = b.handle(&names::owner("carol"));
    let problem = Problem {
        key: Problem::key_for(CONTRACT, "rounding"),
        state: IssueState::Open,
        text: "?".into(),
    };
    let before = b.rev().await;
    let runner = b.runner(truth);
    b.offer("bob", "b", "stock_report/x.py").await;
    out_kind(&carol, DEV, &problem).await.unwrap();
    deferred(one(&b.actor("b")).await);
    drop(runner);
    let open: Template = Problem::about(DEV, CONTRACT).into();
    carol.step(&Step::new().take(open), NOW).await.unwrap();
    b.revoke(names::RUNNER, before).await;

    for _ in 0..2 {
        let why = deferred(one(&hasty(&b, "b")).await);
        assert!(why.contains("no valid evidence yet"), "{why}");
        assert_eq!(b.all::<VerifyRequest>().await.len(), 3);
    }
    assert!(b.all::<Rejection>().await.is_empty());
    assert_eq!(b.obligation("b").await, (ObligationState::Open, 1));
}

/// Section 6 step 5.3: what is asked for follows from the lines of the policy.
#[tokio::test]
async fn an_additional_line_leads_to_an_additional_request() {
    let b = Bench::expanded().await;
    let v2 = b.world.kits().v2.digest.clone();
    b.repolicy("b", |p| {
        p.require.push(RequireLine {
            kit: Some(v2.clone()),
            oracle: vec![OracleClass::Provider],
            min_runs: 3,
            ..p.require[1].clone()
        })
    })
    .await;
    let _runner = b.runner(truth);
    b.offer("bob", "b", "stock_report/x.py").await;
    let candidate = b.expect_merge("b").await;
    let evidence = b.all::<Evidence>().await;
    let mut mine = evidence.iter().filter(|e| e.request.realm == "b");
    assert_eq!(mine.clone().count(), 4);
    let kit = KitSelector::Manifest(v2);
    let r = &mine.find(|e| e.request.kit == kit).unwrap().request;
    assert_eq!((r.phase, &r.subject, r.runs), (Phase::Green, &candidate, 3));
    let fixture = r.fixture.as_ref().unwrap();
    assert_eq!(
        (fixture.realm.as_str(), fixture.old_path),
        ("a", OnOff::Off)
    );
}

/// A policy nobody can satisfy is its owner's doing, not that of whoever offers patches.
#[tokio::test]
async fn a_line_that_cannot_be_answered_defers() {
    type Edit = fn(&mut Policy);
    let cases: [(Edit, &str); 7] = [
        (|p| p.signers.threshold = 2, "2 signers"),
        (
            |p| p.signers.roles = vec![mas_trust::Role::Owner],
            "signature of a runner",
        ),
        (
            |p| p.require[2].oracle = vec![OracleClass::Independent],
            "line [2] (Regression)",
        ),
        (
            |p| {
                let kit = mas_trust::Digest::of_bytes("nowhere");
                p.require[1].kit = Some(kit);
                p.require[0].kit = p.require[1].kit.clone();
            },
            "no usable test kit",
        ),
        (
            |p| p.require[2].phase = Phase::ProviderVerify,
            "no consumer to verify",
        ),
        (
            |p| {
                for l in &mut p.require {
                    l.applies_to = Some(vec![TaskRole::Expand]);
                }
            },
            "no line for Adapt patches",
        ),
        // The green line does not say, and then the old path is off (section 11.4).
        (
            |p| {
                p.require[0].fixture_old_path = Some(OnOff::On);
                p.require[1].fixture_old_path = None;
            },
            "line [0] (Control)",
        ),
    ];
    for (edit, want) in cases {
        let b = Bench::expanded().await;
        b.repolicy("b", edit).await;
        let _runner = b.runner(truth);
        b.offer("bob", "b", "stock_report/x.py").await;
        let why = deferred(one(&hasty(&b, "b")).await);
        assert!(why.contains(want), "{want}: {why}");
        assert_eq!(b.obligation("b").await, (ObligationState::Open, 1));
        assert!(b.all::<VerifyRequest>().await.is_empty());
    }

    // Tests seen to fail that no line wants to see pass.
    let b = Bench::expanded().await;
    let v2 = b.world.kits().v2.digest.clone();
    b.repolicy("b", |p| {
        p.require[0].kit = Some(v2);
        p.require[0].oracle = vec![OracleClass::Provider];
        p.require[1].oracle.push(OracleClass::Provider);
    })
    .await;
    b.offer("bob", "b", "stock_report/x.py").await;
    let why = deferred(one(&hasty(&b, "b")).await);
    assert!(why.contains("line [0] (Control)"), "{why}");
}

/// The same in what a change asks for, which no policy has been checked against.
#[tokio::test]
async fn a_control_line_without_any_green_line_defers() {
    type Answer = fn(&RequireLine) -> Vec<RequireLine>;
    let cases: [(Answer, &str); 3] = [
        (|_| vec![], "there is no green line"),
        (
            |green| {
                vec![RequireLine {
                    subject: SubjectSelector::Base,
                    ..green.clone()
                }]
            },
            "there is no green line",
        ),
        (
            |green| {
                vec![RequireLine {
                    fixture_old_path: Some(OnOff::Off),
                    ..green.clone()
                }]
            },
            "same setting of the old path",
        ),
    ];
    for (answer, want) in cases {
        let b = Bench::bare(Arc::new(SystemClock::new())).await;
        let mut change = b.world.change();
        let green = change.require.expand[0].clone();
        assert_ne!(green.fixture_old_path, Some(OnOff::Off));
        change.require.expand = answer(&green);
        let control = RequireLine {
            phase: Phase::Control,
            subject: SubjectSelector::Base,
            expect: TestResult::Failed,
            ..green
        };
        change.require.expand.push(control);
        let alice = b.handle(&names::owner("alice"));
        out_kind(&alice, DEV, &change).await.unwrap();
        out_kind(&alice, DEV, &b.world.expand_task()).await.unwrap();
        let _runner = b.runner(truth);
        b.offer("alice", "a", "inventory_api/x.py").await;
        let why = deferred(one(&hasty(&b, "a")).await);
        assert!(why.contains("] (Control)"), "{why}");
        assert!(why.contains(want), "{want}: {why}");
        assert!(b.all::<VerifyRequest>().await.is_empty());
    }
}

// --- the provider's own patches ------------------------------------------------------------

#[tokio::test]
async fn expand_is_held_to_the_pinned_kits() {
    let b = Bench::proposed().await;
    let v1 = b.world.kits().v1.digest.clone();
    let bad = KitSelector::Manifest(v1);
    let runner = b.runner(move |r| match &r.kit {
        kit if *kit == bad => Answer::Signed(TestResult::Failed),
        _ => truth(r),
    });
    b.offer("alice", "a", "inventory_api/x.py").await;
    let detail = rejected(one(&b.actor("a")).await, reason::POLICY_UNSATISFIED);
    assert!(
        detail.contains("[extra 2] Green: not satisfied"),
        "{detail}"
    );
    assert!(detail.contains("[extra 1] Green: satisfied"), "{detail}");
    drop(runner);

    let _runner = b.runner(truth);
    let base = b.head("a").await;
    b.offer("alice", "a", "inventory_api/y.py").await;
    let candidate = b.expect_merge("a").await;
    let verdict = b.all::<Verdict>().await.remove(0);
    let signed = verdict.verify(b.world.verifier()).unwrap();
    let statement: &mas_trust::Verdict = signed.get().unwrap();
    let lines = &b.world.change().require.expand;
    let digest = mas_trust::extra_lines_digest(lines).unwrap();
    assert_eq!(statement.extra_lines_digest, digest);

    let evidence = b.all::<Evidence>().await;
    let of = |kit: &KitSelector| {
        let mine = evidence.iter().filter(|e| e.request.kit == *kit);
        let mine = mine.filter(|e| e.request.subject == candidate);
        mine.map(|e| e.request.clone()).collect::<Vec<_>>()
    };
    let own = of(&KitSelector::PreExisting);
    assert_eq!(own.len(), 1);
    assert_eq!((own[0].phase, &own[0].fixture), (Phase::Regression, &None));
    assert_eq!(own[0].tests_from, base);
    let v2 = of(&KitSelector::Manifest(b.world.kits().v2.digest.clone()));
    assert_eq!(v2.len(), 2);
    for r in &v2 {
        let fixture = r.fixture.as_ref().unwrap();
        assert_eq!(fixture.realm, "a");
        assert_eq!(fixture.commit, candidate.as_str());
    }
}

/// Every consumer has adapted and the provider's contract task is out.
async fn all_adapted() -> Bench {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    for (person, realm) in [("bob", "b"), ("carol", "c"), ("dave", "d")] {
        b.offer(person, realm, "stock_report/x.py").await;
        b.expect_merge(realm).await;
    }
    b.task("a", TaskRole::Contract, None).await;
    b
}

#[tokio::test]
async fn contract_needs_the_removal_kit_and_every_consumer() {
    let b = all_adapted().await;
    let runner = b.runner(|r| match (r.phase, r.realm.as_str()) {
        (Phase::ProviderVerify, "c") => Answer::Signed(TestResult::Failed),
        _ => truth(r),
    });
    b.offer("alice", "a", "inventory_api/x.py").await;
    let detail = rejected(one(&b.actor("a")).await, reason::POLICY_UNSATISFIED);
    assert!(detail.contains("consumer c at"), "{detail}");
    assert!(!detail.contains("consumer b at"), "{detail}");
    drop(runner);

    // A removal that removes nothing.
    let removal = KitSelector::Manifest(b.world.kits().qty_removed.digest.clone());
    let kit = removal.clone();
    let runner = b.runner(move |r| match &r.kit {
        k if *k == kit => Answer::Signed(TestResult::Failed),
        _ => truth(r),
    });
    b.offer("alice", "a", "inventory_api/x.py").await;
    let detail = rejected(one(&b.actor("a")).await, reason::POLICY_UNSATISFIED);
    assert!(
        detail.contains("[extra 0] Green: not satisfied"),
        "{detail}"
    );
    drop(runner);

    let _runner = b.runner(truth);
    b.offer("alice", "a", "inventory_api/x.py").await;
    let candidate = b.expect_merge("a").await;
    assert_eq!(b.head("a").await, candidate);
    assert_eq!(b.records("a").await.len(), 2);
    let evidence = b.all::<Evidence>().await;
    let against: Vec<_> = evidence
        .iter()
        .map(|e| &e.request)
        .filter(|r| {
            r.fixture
                .as_ref()
                .is_some_and(|f| f.commit == candidate.as_str())
        })
        .collect();
    assert_eq!(against.len(), 4);
    for realm in CONSUMERS {
        let r = against.iter().find(|r| r.realm == realm).unwrap();
        let merged = b.head(realm).await;
        assert_eq!(r.phase, Phase::ProviderVerify);
        assert_eq!((&r.subject, &r.tests_from), (&merged, &merged));
    }
    let r = against.iter().find(|r| r.realm == "a").unwrap();
    assert_eq!((&r.kit, &r.subject), (&removal, &candidate));
}

/// The hub lets every merge actor write records about every realm, and the newest valid one
/// says which commit of a consumer the removal is tried with.
#[tokio::test]
async fn only_what_a_consumers_merge_actor_signed_says_where_the_consumer_is() {
    let b = all_adapted().await;
    let old = b.records("c").await.remove(0).item;
    let commit = |c: char| CommitId::new(c.to_string().repeat(40)).unwrap();
    let signed = |key: &str, candidate: CommitId| {
        let statement = Statement::new(mas_trust::MergeRecord {
            realm: "c".into(),
            base: old.base.to_string(),
            candidate: candidate.to_string(),
            observed_ref: "refs/heads/main".into(),
            role: old.role,
            lineage: Lineage {
                contract: old.contract.clone(),
                target: old.target.clone(),
            },
        });
        let key = b.world.key(key).unwrap();
        MergeRecord {
            candidate,
            envelope: sign_statement(&statement.unwrap(), key).unwrap(),
            ..old.clone()
        }
    };
    let publish = |who: &str, record: MergeRecord| {
        let actor = b.handle(who);
        let tuple = record.to_tuple(DEV).unwrap();
        async move { actor.out(tuple, Default::default()).await.unwrap() }
    };
    publish("merge-c", signed("merge-c", commit('1'))).await;
    publish("merge-b", signed("merge-b", commit('2'))).await;
    let renamed = MergeRecord {
        candidate: commit('3'),
        ..signed("merge-c", commit('1'))
    };
    publish("merge-b", renamed).await;
    publish("merge-b", old.clone()).await;

    let _runner = b.runner(truth);
    b.offer("alice", "a", "inventory_api/x.py").await;
    b.expect_merge("a").await;
    let evidence = b.all::<Evidence>().await;
    let tried: Vec<_> = evidence
        .iter()
        .map(|e| &e.request)
        .filter(|r| r.realm == "c" && r.phase == Phase::ProviderVerify)
        .map(|r| r.subject.clone())
        .collect();
    assert_eq!(tried, [commit('1')]);
}

/// Nor can another realm's merge actor stop this one by writing more than fits in one scan.
#[tokio::test]
async fn a_flood_of_records_stops_nobody() {
    let b = Bench::expanded().await;
    let genuine = b.records("a").await.remove(0).item;
    let mut junk = genuine.to_tuple(DEV).unwrap();
    junk.payload = serde_json::Value::Null;
    let other = b.handle("merge-c");
    for _ in 0..101 {
        let mut step = Step::new();
        for _ in 0..100 {
            step = step.out(junk.clone());
        }
        other.step(&step, NOW).await.unwrap().unwrap();
    }
    let _runner = b.runner(truth);
    let first = b.offer("bob", "b", "stock_report/x.py").await;
    assert!(first > 10_000);
    b.expect_merge("b").await;
}

/// An agent can offer a contract patch without having been given the task.
#[tokio::test]
async fn contract_waits_for_unproven_consumers() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    b.task("a", TaskRole::Contract, None).await;
    b.offer("alice", "a", "inventory_api/x.py").await;
    let why = deferred(one(&b.actor("a")).await);
    assert!(why.contains("obligation is open"), "{why}");
}

/// Any merge actor may write any obligation, and nothing an owner has signed says that this
/// one was waived.
#[tokio::test]
async fn a_waiver_frees_no_consumer_and_stops_none() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    for (person, realm) in [("bob", "b"), ("carol", "c")] {
        b.offer(person, realm, "stock_report/x.py").await;
        b.expect_merge(realm).await;
    }
    let all = b.all::<Obligation>().await;
    let d = all.iter().find(|o| o.realm == "d").unwrap();
    let waived = Obligation {
        state: ObligationState::Waived,
        ..d.item.clone()
    };
    let step = Step::new().replace(d, &waived).unwrap();
    let done = b.handle("merge-b").step(&step, NOW).await.unwrap();
    assert!(done.is_some());

    let before = b.head("a").await;
    b.task("a", TaskRole::Contract, None).await;
    b.offer("alice", "a", "inventory_api/x.py").await;
    let why = deferred(one(&hasty(&b, "a")).await);
    assert!(why.contains("realm d"), "{why}");
    assert!(why.contains("waived"), "{why}");
    assert_eq!(b.head("a").await, before);

    b.offer("dave", "d", "stock_report/x.py").await;
    b.expect_merge("d").await;
    assert_eq!(b.obligation("d").await.0, ObligationState::Proven);
    b.expect_merge("a").await;
}

/// An expand that turns out to be wrong is repaired by another one.
#[tokio::test]
async fn consumers_are_tested_against_the_newest_expand_merge() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    let first = b.records("a").await.remove(0);
    b.task("a", TaskRole::Expand, None).await;
    b.offer("alice", "a", "inventory_api/again.py").await;
    let second = b.expect_merge("a").await;
    assert_ne!(first.candidate, second);
    // Publishing the first one again does not make it the newest.
    let tuple = first.item.to_tuple(DEV).unwrap();
    let again = b.handle("merge-b").out(tuple, Default::default()).await;
    assert!(again.unwrap().created);

    b.offer("bob", "b", "stock_report/x.py").await;
    b.expect_merge("b").await;
    let evidence = b.all::<Evidence>().await;
    let fixtures: Vec<_> = evidence
        .iter()
        .filter(|e| e.request.realm == "b")
        .map(|e| e.request.fixture.clone().unwrap().commit)
        .collect();
    assert_eq!(fixtures.len(), 3);
    assert!(fixtures.iter().all(|c| *c == second.as_str()));
}

/// Section 6 step 6. The flow rule issues no task while a question is open, but a patch can
/// come without one, and a question after it.
#[tokio::test]
async fn the_removal_waits_for_open_questions() {
    let b = all_adapted().await;
    let _runner = b.runner(truth);
    let before = b.head("a").await;
    let carol = b.handle(&names::owner("carol"));
    b.world.ask_question(&carol, "qty", "?").await.unwrap();
    b.offer("alice", "a", "inventory_api/x.py").await;
    let why = deferred(one(&b.actor("a")).await);
    assert!(why.contains("question"), "{why}");
    assert_eq!(b.head("a").await, before);
    b.world.close_question(&carol, "qty", "!").await.unwrap();
    b.expect_merge("a").await;
}
