//! From verified evidence to a merge, or not.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use mas_core::{OutOpts, Space, Step, Template};
use mas_demo::{names, CONSUMERS, CONTRACT};
use mas_kernel::SystemClock;
use mas_merge::{reason, MergeConfig, MergeError, Outcome};
use mas_trust::{
    sign_statement, Audience, Lineage, OnOff, OracleClass, Phase, Policy, RequireLine, Statement,
    SubjectSelector, TaskRole, TestExecution, TestResult,
};
use mas_vocab::kinds::{
    Dependency, Evidence, IssueState, MergeIntent, MergeRecord, Obligation, ObligationState, Patch,
    Problem, Rejection, TestKit, Verdict, VerifyRequest,
};
use mas_vocab::{
    out_kind, transition, BlobStore, CommitId, Git, Kind, KitSelector, StepExt,
    DEFAULT_SPACE as DEV,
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

/// The owner has the control run with the old behaviour, where everything passes. That says
/// nothing about whether there is something to adapt.
#[tokio::test]
async fn tests_that_do_not_discriminate_are_no_proof() {
    let b = Bench::expanded().await;
    b.repolicy("b", |p| {
        for line in &mut p.require[..2] {
            line.fixture_old_path = Some(OnOff::On);
        }
    })
    .await;
    let _runner = b.runner(|_| Answer::Signed(TestResult::Passed));
    let base = b.head("b").await;
    b.offer("bob", "b", "stock_report/x.py").await;
    let why = deferred(one(&b.actor("b")).await);
    assert!(why.contains("tests of realm b passed without the patch"));
    assert_eq!(b.head("b").await, base);
    // No patch could have changed that, so it costs no round. People are told.
    assert_eq!(b.obligation("b").await, (ObligationState::Open, 1));
    let problem = b.all::<Problem>().await.remove(0);
    assert!(why.contains(&problem.key), "{why}");
    assert!(problem.text.contains("must fail there"), "{}", problem.text);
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

#[tokio::test]
async fn contract_needs_the_removal_kit_and_every_consumer() {
    let b = Bench::all_adapted().await;
    let runner = b.runner(|r| match (r.phase, r.realm.as_str()) {
        // Not without the patch: that is asked for before the patch is blamed.
        (Phase::ProviderVerify, "c") if old_path(r) == OnOff::On => {
            Answer::Signed(TestResult::Failed)
        }
        _ => truth(r),
    });
    b.offer("alice", "a", "inventory_api/x.py").await;
    let detail = rejected(one(&b.actor("a")).await, reason::POLICY_UNSATISFIED);
    assert!(detail.contains("consumer c at"), "{detail}");
    assert!(!detail.contains("consumer b at"), "{detail}");
    assert!(detail.contains("log of the ProviderVerify run of realm c at"));
    // It passes without the patch, but that does not say whose fault it is.
    assert!(
        detail.contains("realm \"c\" may be at fault, too"),
        "{detail}"
    );
    assert!(detail.contains("Its owner is \"carol\""), "{detail}");
    assert!(!detail.contains("realm \"b\" may be"), "{detail}");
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

fn old_path(r: &VerifyRequest) -> OnOff {
    r.fixture.as_ref().unwrap().old_path
}

/// What a consumer merged when it adapted may be long gone by the time of the removal.
#[tokio::test]
async fn a_removal_is_tried_with_the_consumers_as_they_are_now() {
    let b = Bench::all_adapted().await;
    let merged = b.records("c").await.remove(0).candidate.clone();
    let broken = move_on(&b, "c").await;
    let commit = broken.clone();
    // Its later work uses the old behaviour again.
    let _runner = b.runner(move |r| match r.phase {
        Phase::ProviderVerify if r.subject == commit => Answer::Signed(TestResult::Failed),
        _ => truth(r),
    });
    let before = b.head("a").await;
    b.offer("alice", "a", "inventory_api/x.py").await;
    let why = deferred(one(&b.actor("a")).await);
    assert!(why.contains("tests of realm c failed"), "{why}");
    assert_eq!(b.head("a").await, before);
    assert!(b.all::<Rejection>().await.is_empty(), "not alice's fault");
    let problem = b.all::<Problem>().await.remove(0);
    assert!(problem.text.contains(broken.as_str()));
    assert!(problem.text.contains("without the old behaviour"));

    // Corrected, but nobody has said so yet.
    let mended = move_on(&b, "c").await;
    let why = deferred(one(&b.actor("a")).await);
    assert!(why.contains("a problem is open"), "{why}");
    close(&b, &problem).await;
    b.expect_merge("a").await;
    let evidence = b.all::<Evidence>().await;
    let tried: Vec<_> = evidence
        .iter()
        .map(|e| &e.request)
        .filter(|r| r.realm == "c" && r.phase == Phase::ProviderVerify)
        .collect();
    assert!(tried.iter().all(|r| r.subject != merged));
    assert!(tried
        .iter()
        .any(|r| r.subject == mended && r.tests_from == mended));
}

/// Nobody but its own merge actor says that a consumer has adapted, and nobody but its owner
/// that it is none.
#[tokio::test]
async fn hiding_a_consumer_does_not_let_a_removal_through() {
    // Its obligation is moved out of sight, called proven, or taken together with its
    // dependency.
    for trick in ["elsewhere", "proven", "gone"] {
        let b = Bench::expanded().await;
        let _runner = b.runner(truth);
        b.offer("bob", "b", "stock_report/x.py").await;
        b.expect_merge("b").await;
        let stranger = b.handle("merge-b");
        for o in b.all::<Obligation>().await {
            if o.realm == "b" {
                continue;
            }
            let step = Step::new().take(o.this());
            let step = match trick {
                "elsewhere" => {
                    let away = Obligation {
                        target: "elsewhere".into(),
                        ..o.item.clone()
                    };
                    step.out_kind(DEV, &away).unwrap()
                }
                "proven" => step
                    .out_kind(DEV, &o.with_state(ObligationState::Proven))
                    .unwrap(),
                _ => {
                    let bob = b.handle(&names::owner("bob"));
                    let dependency = Dependency::template().realm(&o.realm);
                    let taken = Step::new().take(dependency.into());
                    bob.step(&taken, NOW).await.unwrap().unwrap();
                    step
                }
            };
            stranger.step(&step, NOW).await.unwrap().unwrap();
        }
        let before = b.head("a").await;
        b.task("a", TaskRole::Contract, None).await;
        b.offer("alice", "a", "inventory_api/x.py").await;
        let why = deferred(one(&b.actor("a")).await);
        assert!(why.contains("no valid merge record for realm c"), "{why}");
        assert_eq!(b.head("a").await, before, "{trick}");
    }
}

/// Between the look at the consumers and the verdict, another one may turn up.
#[tokio::test]
async fn a_consumer_declared_at_the_last_moment_is_waited_for() {
    let b = Bench::all_adapted().await;
    let dave = b.handle(&names::owner("dave"));
    let gone = Step::new().take(Dependency::template().realm("d").into());
    dave.step(&gone, NOW).await.unwrap().unwrap();
    for o in b.all::<Obligation>().await {
        if o.realm == "d" {
            let step = Step::new().take(o.this());
            b.handle(names::FLOW)
                .step(&step, NOW)
                .await
                .unwrap()
                .unwrap();
        }
    }
    let back = Dependency {
        realm: "d".into(),
        contract: CONTRACT.into(),
    };
    let late = std::sync::Mutex::new(Some(dave));
    let handle = tokio::runtime::Handle::current();
    let _runner = b.runner(move |r| {
        // While the last evidence is being made.
        if let Some(dave) = late.lock().unwrap().take() {
            let back = back.clone();
            handle.spawn(async move { out_kind(&dave, DEV, &back).await.unwrap() });
        }
        truth(r)
    });
    b.offer("alice", "a", "inventory_api/x.py").await;
    b.expect_merge("a").await;
    let consumers = b.all::<Evidence>().await;
    let d = consumers
        .iter()
        .filter(|e| e.request.phase == Phase::ProviderVerify && e.request.realm == "d");
    assert_eq!(d.count(), 1, "adapted, so it only has to be tried");
}

/// A run that is cut short, by a slow or full machine for example, shows nothing.
#[tokio::test]
async fn a_run_cut_short_is_asked_for_again() {
    let b = Bench::expanded().await;
    let left = std::sync::atomic::AtomicUsize::new(2);
    let runner = b.runner(move |r| {
        let counter = &left;
        let once_more = || {
            use std::sync::atomic::Ordering::SeqCst;
            counter
                .fetch_update(SeqCst, SeqCst, |n| n.checked_sub(1))
                .is_ok()
        };
        if r.phase == Phase::Control && once_more() {
            Answer::CutShort
        } else {
            truth(r)
        }
    });
    b.offer("bob", "b", "stock_report/x.py").await;
    b.expect_merge("b").await;
    let evidence = b.all::<Evidence>().await;
    let controls = evidence
        .iter()
        .filter(|e| e.request.phase == Phase::Control && e.request.realm == "b");
    assert_eq!(controls.count(), 3);
    drop(runner);

    // If that happens every time, it is something for people to look at.
    let runner = b.runner(|r| match r.phase {
        Phase::Control => Answer::CutShort,
        _ => truth(r),
    });
    b.offer("carol", "c", "reorder/x.py").await;
    let why = deferred(one(&b.actor("c")).await);
    assert!(why.contains("tests of realm c were cut short"), "{why}");
    assert_eq!(b.obligation("c").await, (ObligationState::Open, 1));
    drop(runner);
    // Once that is done, all is asked again.
    let problem = b.all::<Problem>().await.remove(0);
    close(&b, &problem).await;
    let _runner = b.runner(truth);
    b.expect_merge("c").await;
}

/// A test that has failed is no less broken for the run having been killed afterwards.
#[tokio::test]
async fn a_failure_in_a_run_cut_short_counts() {
    let b = Bench::expanded().await;
    let left = std::sync::atomic::AtomicUsize::new(2);
    let _runner = b.runner(move |r| {
        use std::sync::atomic::Ordering::SeqCst;
        let bad = || left.fetch_update(SeqCst, SeqCst, |n| n.checked_sub(1));
        if r.phase == Phase::Green && bad().is_ok() {
            Answer::FailedAndCutShort
        } else {
            truth(r)
        }
    });
    b.offer("bob", "b", "stock_report/x.py").await;
    let detail = rejected(one(&b.actor("b")).await, reason::POLICY_UNSATISFIED);
    assert!(detail.contains("Green"), "{detail}");
    let evidence = b.all::<Evidence>().await;
    let greens = evidence
        .iter()
        .filter(|e| e.request.phase == Phase::Green && e.request.realm == "b");
    assert_eq!(greens.count(), 1);
}

/// While the run without the patch is awaited, somebody has the failed one done again.
#[tokio::test]
async fn a_second_answer_does_not_outvote_the_first() {
    let b = Bench::expanded().await;
    let base = b.head("b").await;
    let meddler = b.handle("merge-c");
    let handle = tokio::runtime::Handle::current();
    let greens = std::sync::atomic::AtomicUsize::new(0);
    let failed = std::sync::Mutex::new(None);
    let _runner = b.runner(move |r| match r.phase {
        Phase::Green => {
            if greens.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                return truth(r);
            }
            *failed.lock().unwrap() = Some(r.clone());
            Answer::Signed(TestResult::Failed)
        }
        Phase::Regression if r.subject == base => {
            // Out before the answer to this one is.
            if let Some(again) = failed.lock().unwrap().take() {
                let meddler = meddler.clone();
                handle.spawn(async move { out_kind(&meddler, DEV, &again).await.unwrap() });
                std::thread::sleep(Duration::from_millis(200));
            }
            truth(r)
        }
        _ => truth(r),
    });
    b.offer("bob", "b", "stock_report/x.py").await;
    // Not before the second answer is there.
    let actor = b
        .actor("b")
        .with_checkpoints(|_| std::ops::ControlFlow::Continue(()));
    rejected(one(&actor).await, reason::POLICY_UNSATISFIED);
}

/// Everybody may write a closed problem.
#[tokio::test]
async fn only_those_concerned_dismiss_evidence() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    let forged = |id: u64| Problem {
        key: format!("{CONTRACT}/tests-fail-without-patch:b#{id}"),
        state: IssueState::Closed,
        text: "nothing to see here".into(),
    };
    let agent = b.handle(&names::agent("carol"));
    out_kind(&agent, DEV, &forged(u64::MAX)).await.unwrap();
    // An owner who has nothing to do with either realm, and the one of the realm, each with
    // one that they have raised themselves and no merge actor has.
    for (person, id) in [("carol", u64::MAX - 1), ("bob", u64::MAX - 2)] {
        let owner = b.handle(&names::owner(person));
        let open = Problem {
            state: IssueState::Open,
            ..forged(id)
        };
        out_kind(&owner, DEV, &open).await.unwrap();
        let raised = b.all::<Problem>().await;
        let raised = raised.iter().find(|p| p.state == IssueState::Open).unwrap();
        let done = transition(&owner, raised, &forged(id), NOW).await;
        assert!(done.unwrap().is_some());
    }

    b.offer("bob", "b", "stock_report/x.py").await;
    b.expect_merge("b").await;
    let evidence = b.all::<Evidence>().await;
    let own = evidence.iter().filter(|e| e.request.realm == "b");
    assert_eq!(own.count(), 3, "each question once");
}

/// Somebody has put up a closed problem beforehand, under the very key that the merge actor is
/// going to raise it by, and an owner without a say closes it.
#[tokio::test]
async fn a_problem_with_the_tests_can_neither_be_hidden_nor_talked_away() {
    let b = Bench::expanded().await;
    let agent = b.handle(&names::agent("carol"));
    // The key ends with the id of the evidence, which is not there yet.
    const FORGED: u64 = 300;
    let forged = |id: u64| Problem {
        key: format!("{CONTRACT}/tests-fail-without-patch:b#{id}"),
        state: IssueState::Closed,
        text: String::new(),
    };
    let first = out_kind(&agent, DEV, &forged(0)).await.unwrap().tuple.id() + FORGED;
    for id in first..first + FORGED {
        out_kind(&agent, DEV, &forged(id)).await.unwrap();
    }
    let runner = b.runner(|_| Answer::Signed(TestResult::Failed));
    b.offer("bob", "b", "stock_report/x.py").await;
    let open = |b: &Bench| {
        let all = b.handle(names::FLOW);
        async move {
            let open = Problem::template().state(IssueState::Open);
            let mut open = mas_vocab::scan_kind(&all, &open, 10).await.unwrap().items;
            assert_eq!(open.len(), 1);
            open.remove(0)
        }
    };
    deferred(one(&b.actor("b")).await);
    let count = b.all::<Evidence>().await.len();
    let raised = open(&b).await;
    let id: u64 = raised.key.rsplit_once('#').unwrap().1.parse().unwrap();
    assert!((first..first + FORGED).contains(&id), "{id} was not forged");
    for _ in 0..2 {
        // Dave answers for realm d.
        let problem = open(&b).await;
        let dave = b.handle(&names::owner("dave"));
        let closed = Problem {
            state: IssueState::Closed,
            ..problem.item.clone()
        };
        let step = Step::new().take(problem.this());
        let step = step.out_with(closed.to_tuple(DEV).unwrap(), OutOpts::new());
        dave.step(&step, NOW).await.unwrap().unwrap();
        let why = deferred(one(&b.actor("b")).await);
        assert!(why.contains(&raised.key), "{why}");
        assert_eq!(open(&b).await.key, raised.key);
        assert_eq!(b.all::<Evidence>().await.len(), count);
    }
    drop(runner);
    // The owner of the realm takes the others away with it.
    let problem = open(&b).await;
    let bob = b.handle(&names::owner("bob"));
    let same = Problem::template()
        .key(problem.key.as_str())
        .state(IssueState::Closed);
    let mut step = Step::new().take(problem.this());
    for forged in bob.scan(&same.into(), 10).await.unwrap().tuples {
        step = step.take(Template::new(DEV, Problem::KIND).id(forged.id()));
    }
    let closed = Problem {
        state: IssueState::Closed,
        ..problem.item.clone()
    };
    let step = step.out_kind(DEV, &closed).unwrap();
    bob.step(&step, NOW).await.unwrap().unwrap();
    let why = deferred(one(&hasty(&b, "b")).await);
    assert!(why.contains(&problem.key), "says what was dismissed: {why}");
    let _runner = b.runner(truth);
    b.expect_merge("b").await;
}

/// Nothing is wrong with such tests but the policy, whose owner may be somebody else.
#[tokio::test]
async fn skipped_tests_are_called_that() {
    let b = Bench::all_adapted().await;
    let runner = b.runner(|r| match (r.phase, r.realm.as_str()) {
        (Phase::ProviderVerify, "c") => Answer::Skipped,
        _ => truth(r),
    });
    b.offer("alice", "a", "inventory_api/x.py").await;
    let why = deferred(one(&b.actor("a")).await);
    assert!(
        why.contains("tests of realm c passed with too many skipped"),
        "{why}"
    );
    let problem = b.all::<Problem>().await.remove(0);
    for part in [
        "Skipped: 1. The policy of realm \"a\"",
        "allows 0 (max_skipped)",
    ] {
        assert!(problem.text.contains(part), "{}", problem.text);
    }
    assert!(!problem.text.contains("uses the old behaviour"));
    drop(runner);
}

/// The tests of the realm need something the runner does not have, or never passed.
#[tokio::test]
async fn tests_that_fail_without_the_patch_too_cost_no_round() {
    let b = Bench::expanded().await;
    let runner = b.runner(|_| Answer::Signed(TestResult::Failed));
    b.offer("bob", "b", "stock_report/x.py").await;
    let why = deferred(one(&b.actor("b")).await);
    assert!(why.contains("tests of realm b failed without the patch"));
    let count = b.all::<Evidence>().await.len();
    // As long as the problem is open, nothing is run again.
    deferred(one(&b.actor("b")).await);
    assert_eq!(b.all::<Evidence>().await.len(), count);
    assert_eq!(b.obligation("b").await, (ObligationState::Open, 1));
    drop(runner);
    let problems = b.all::<Problem>().await;
    assert_eq!(problems.len(), 1);
    assert!(problems[0].text.contains("the runner lacks something"));
    assert!(problems[0].text.contains("test_it.T.b"));
    close(&b, &problems[0]).await;
    let _runner = b.runner(truth);
    b.expect_merge("b").await;
}

/// The provider's own tests assert the behaviour that is to go, and no patch may touch them.
#[tokio::test]
async fn tests_of_the_old_behaviour_cost_the_removal_no_round() {
    let b = Bench::all_adapted().await;
    let _runner = b.runner(|r| match (r.phase, r.realm.as_str()) {
        (Phase::Regression, "a") => Answer::Signed(TestResult::Failed),
        _ => truth(r),
    });
    b.repolicy("a", |p| {
        p.require.push(RequireLine {
            applies_to: Some(vec![TaskRole::Contract]),
            phase: Phase::Regression,
            subject: SubjectSelector::Candidate,
            expect: TestResult::Passed,
            fixture_old_path: None,
            oracle: vec![OracleClass::PreExisting],
            kit: None,
            min_runs: 1,
        })
    })
    .await;
    b.offer("alice", "a", "inventory_api/x.py").await;
    let why = deferred(one(&b.actor("a")).await);
    assert!(why.contains("tests of realm a failed"), "{why}");
    let problem = b.all::<Problem>().await.remove(0);
    assert!(problem.text.contains("have to be taken out"));
    assert!(b.all::<Rejection>().await.is_empty());
    // The same without the patch and without the old behaviour.
    let evidence = b.all::<Evidence>().await;
    let last = &evidence.last().unwrap().request;
    assert_eq!(last.subject, last.base);
    assert_eq!(old_path(last), OnOff::Off);
}

const COMPILES: &str = mas_go::COMPILES;
const TESTS_COMPILE: &str = mas_go::TESTS_COMPILE;
/// A test of the realm's own.
const OWN: &str = "example.com/b/report.TestSum";

/// What a run of tests in Go leaves in its log if something does not compile.
const LOG: &str = "== run 1 of 1: 0 passed, 3 failed, 0 skipped\n\
    # example.com/b/report [example.com/b/report.test]\n\
    Not checked: whether it builds alone. It did not before: a/a.go:4:8: missing\n\
    vet: report/report_test.go:12:20: unknown field Size in struct literal of type v1.Spec\n\
    report/report_test.go:14:3: undefined: Old\n\
    \u{20}   report_test.go:20: this is what a test says\n\
    report/report_test.go:14:3: undefined: Old\n\
    FAIL\texample.com/b/report [build failed]\n";

/// The consumer's code does not compile, though the provider still has the old behaviour and
/// nobody has changed the consumer. What is red about it shows nothing.
#[tokio::test]
async fn a_realm_that_was_broken_before_the_change_costs_no_round() {
    let b = Bench::expanded().await;
    let log = b.world.blobs().put(LOG.as_bytes()).await.unwrap();
    let base = b.head("b").await;
    // The others take their time. They are not waited for.
    let runner = b.runner_with_log(log, |r| match (r.phase, r.realm.as_str()) {
        (Phase::Control, "b") => Answer::Ran(vec![], vec![COMPILES, OWN, TestExecution::BROKEN]),
        (_, "b") => Answer::Silence,
        _ => truth(r),
    });
    b.offer("bob", "b", "stock_report/x.py").await;
    let why = deferred(one(&b.actor("b")).await);
    assert!(
        why.contains("realm b does not compile without the change either"),
        "{why}"
    );
    let evidence = || async {
        let all = b.all::<Evidence>().await;
        all.iter().filter(|e| e.request.realm == "b").count()
    };
    assert_eq!(evidence().await, 1, "asked once");
    assert_eq!(b.obligation("b").await, (ObligationState::Open, 1));
    assert!(b.all::<Rejection>().await.is_empty());

    let problem = b.all::<Problem>().await.remove(0);
    let key = format!("{CONTRACT}/tests-fail-without-patch:b#");
    assert!(problem.key.starts_with(&key), "{}", problem.key);
    assert!(why.contains(&problem.key), "{why}");
    let expanded = b.records("a").await.remove(0).candidate.clone();
    for part in [
        base.as_str(),
        expanded.as_str(),
        "\nreport/report_test.go:12:20: unknown field Size in struct literal of type v1.Spec\n\
         report/report_test.go:14:3: undefined: Old",
        "close this problem",
    ] {
        assert!(problem.text.contains(part), "{part}: {}", problem.text);
    }
    assert!(!problem.text.contains("a test says"), "{}", problem.text);
    assert!(!problem.text.contains("Not checked"), "{}", problem.text);
    assert!(!problem.text.contains(TestExecution::BROKEN));

    // Nothing is run or raised again as long as it is open.
    deferred(one(&b.actor("b")).await);
    assert_eq!(evidence().await, 1);
    assert_eq!(b.all::<Problem>().await.len(), 1);

    drop(runner);
    close(&b, &problem).await;
    let _runner = b.runner(truth);
    b.expect_merge("b").await;
}

/// Whose fault it is depends on what the runner has found out, and so does who has to do what.
#[tokio::test]
async fn a_broken_realm_is_blamed_on_whoever_broke_it() {
    const ALONE: &str = TestExecution::BUILDS_ALONE;
    const BROKEN: &str = TestExecution::BROKEN;
    type Case = (Vec<&'static str>, Vec<&'static str>, Vec<&'static str>);
    let cases: [Case; 4] = [
        // With the version that its go.mod names, it builds.
        (
            vec![ALONE],
            vec![COMPILES, OWN, BROKEN],
            vec![
                "does not compile at",
                "does compile with the version of \"a\"",
                "The owner of realm \"a\", \"alice\", sees whether",
                "leaves the rest to the patch",
            ],
        ),
        // Not even that.
        (
            vec![],
            vec![COMPILES, OWN, BROKEN, ALONE],
            vec!["Nor does it", "so its branch is broken"],
        ),
        // The runner is older than that, or could not tell.
        (
            vec![],
            vec![COMPILES, OWN, BROKEN],
            vec!["Either its branch is broken, or", "alice"],
        ),
        // It does build, but its tests could not even be started.
        (
            vec![COMPILES, ALONE],
            vec![TESTS_COMPILE, OWN, BROKEN],
            vec!["go vet objects to realm \"b\"", "as go test would"],
        ),
    ];
    for (passed, failed, parts) in cases {
        let vet = passed.contains(&COMPILES);
        let b = Bench::expanded().await;
        let _runner = b.runner(move |r| match r.phase {
            Phase::Control => Answer::Ran(passed.clone(), failed.clone()),
            _ => Answer::Silence,
        });
        b.offer("bob", "b", "stock_report/x.py").await;
        let why = deferred(one(&b.actor("b")).await);
        let text = b.all::<Problem>().await.remove(0).text.clone();
        let expanded = b.records("a").await.remove(0).candidate.clone();
        let always = [
            "\"bob\"",
            "by hand",
            "branch main",
            expanded.as_str(),
            "close this problem",
        ];
        for part in parts.into_iter().chain(always) {
            assert!(text.contains(part), "{part}: {text}");
        }
        for text in [&text, &why] {
            assert_eq!(text.contains("compile"), !vet, "{text}");
            assert!(!text.contains("no patch can help"), "{text}");
            assert!(!text.contains("mas-runner:"), "{text}");
        }
        assert!(!text.contains("proves nothing"), "{text}");
        assert_eq!(b.obligation("b").await, (ObligationState::Open, 1));
    }
}

/// The patch mends what is broken. Whoever sees its tests pass wants to know why that does not do.
#[tokio::test]
async fn a_patch_that_repairs_a_broken_realm_is_told_so() {
    for repairs in [true, false] {
        let b = Bench::expanded().await;
        let _runner = b.runner(move |r| match r.phase {
            Phase::Control => Answer::Ran(vec![], vec![COMPILES, OWN, TestExecution::BROKEN]),
            Phase::Green if !repairs => Answer::Ran(vec![], vec![COMPILES, OWN]),
            _ => {
                // After the first has been judged.
                std::thread::sleep(Duration::from_millis(300));
                Answer::Ran(vec![COMPILES, OWN], vec![])
            }
        });
        let patch = b.offer("bob", "b", "stock_report/x.py").await;
        for _ in 0..200 {
            deferred(one(&b.actor("b")).await);
            if b.all::<VerifyRequest>().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        deferred(one(&b.actor("b")).await);
        deferred(one(&b.actor("b")).await);
        let problems = b.all::<Problem>().await;
        assert_eq!(problems.len(), 1);
        let text = &problems[0].text;
        let says = format!("Patch #{patch} repairs that, but proves nothing");
        assert_eq!(text.contains(&says), repairs, "{text}");
        // Closing it has its effect all the same.
        let count = b.answered("b").await;
        close(&b, &problems[0]).await;
        deferred(one(&b.actor("b")).await);
        assert!(b.answered("b").await > count);
    }
}

/// The problem shows what the compiler said, or how the log ends if that was something else.
#[tokio::test]
async fn the_problem_quotes_what_matters_of_the_log() {
    let b = Bench::expanded().await;
    let many: Vec<String> = (1..20).map(|i| format!("a.go:{i}:1: wrong")).collect();
    let long = format!("a.go:1:1: {}", "ä".repeat(1_000));
    let cases: [(Vec<u8>, String); 5] = [
        (many.join("\n").into(), many[..10].join("\n")),
        (long.clone().into(), long[..300].to_owned()),
        (
            b"go: updates to go.mod needed\n\n\tdo this\n".into(),
            "go: updates to go.mod needed\n\tdo this".into(),
        ),
        (
            b"x\n.go:\n.go:1\n.go:1:\n.go:1:2\n.go:a:1:\n.go::: \n\xff\n".into(),
            "x\n.go:\n.go:1\n.go:1:\n.go:1:2\n.go:a:1:\n.go::: \n\u{fffd}".into(),
        ),
        (vec![], String::new()),
    ];
    b.offer("bob", "b", "stock_report/x.py").await;
    for (log, shown) in cases {
        let log = b.world.blobs().put(&log).await.unwrap();
        let _runner = b.runner_with_log(log.clone(), |r| match r.phase {
            Phase::Control => Answer::Ran(vec![], vec![COMPILES, TestExecution::BROKEN]),
            _ => truth(r),
        });
        deferred(one(&b.actor("b")).await);
        let mut problems = b.all::<Problem>().await;
        problems.retain(|p| p.state == IssueState::Open);
        let text = &problems[0].text;
        let end = match shown.is_empty() {
            true => format!("Log: mas blob get {log}."),
            false => format!("Log: mas blob get {log}. From it:\n\n{shown}"),
        };
        assert!(text.ends_with(&end), "{text}");
        close(&b, &problems[0]).await;
    }
}

/// The realm's tests name the field that goes. No agent may change them, so no round could
/// mend that.
#[tokio::test]
async fn tests_that_use_what_is_to_go_are_for_the_owner() {
    const GONE: &str = TestExecution::TESTS_USE_WHAT_IS_GONE;
    let b = Bench::expanded().await;
    let log = b.world.blobs().put(LOG.as_bytes()).await.unwrap();
    let runner = b.runner_with_log(log, |r| match r.phase {
        Phase::Control => Answer::Ran(vec![], vec![COMPILES, TESTS_COMPILE, OWN]),
        Phase::Green => Answer::Ran(vec![COMPILES], vec![TESTS_COMPILE, OWN, GONE]),
        _ => Answer::Ran(vec![COMPILES, TESTS_COMPILE, OWN], vec![]),
    });
    b.offer("bob", "b", "stock_report/x.py").await;
    let why = deferred(one(&b.actor("b")).await);
    assert!(
        why.contains("tests of realm b use the old behaviour"),
        "{why}"
    );
    assert_eq!(b.obligation("b").await, (ObligationState::Open, 1));
    assert!(b.all::<Rejection>().await.is_empty());
    let problem = b.all::<Problem>().await.remove(0);
    let key = Problem::tests_use_what_is_gone(CONTRACT, "b", b.world.d1());
    assert_eq!(problem.key, key);
    let expanded = b.records("a").await.remove(0).candidate.clone();
    for part in [
        "\nreport/report_test.go:12:20: unknown field Size",
        "\"bob\"",
        "go.mod",
        "branch main",
        expanded.as_str(),
        "close this problem",
    ] {
        assert!(problem.text.contains(part), "{part}: {}", problem.text);
    }
    let count = b.all::<Evidence>().await.len();
    deferred(one(&b.actor("b")).await);
    assert_eq!(b.all::<Evidence>().await.len(), count);
    drop(runner);

    // The owner does as told. The patch is for another commit now, which costs no round.
    move_on(&b, "b").await;
    close(&b, &problem).await;
    let _runner = b.runner(truth);
    rejected(one(&b.actor("b")).await, reason::STALE_BASE);
    b.offer("bob", "b", "stock_report/x.py").await;
    b.expect_merge("b").await;
    assert_eq!(b.obligation("b").await, (ObligationState::Proven, 1));
}

/// If the patch has a part in it, it is turned down as ever.
#[tokio::test]
async fn what_the_patch_breaks_is_not_blamed_on_the_tests() {
    let all = || Answer::Ran(vec![COMPILES, TESTS_COMPILE, OWN], vec![]);
    let no_tests = || Answer::Ran(vec![COMPILES], vec![TESTS_COMPILE, OWN]);
    let nothing = || Answer::Ran(vec![], vec![COMPILES, TESTS_COMPILE, OWN]);
    let cases: [(Answer, Answer); 2] = [
        // The tests do not compile with the old behaviour either.
        (no_tests(), no_tests()),
        // Nor does the code without it.
        (nothing(), all()),
    ];
    for (green, regression) in cases {
        let b = Bench::expanded().await;
        let base = b.head("b").await;
        let _runner = b.runner(move |r| match r.phase {
            Phase::Control => nothing(),
            Phase::Green => green.clone(),
            _ if r.subject == base => all(),
            _ => regression.clone(),
        });
        b.offer("bob", "b", "stock_report/x.py").await;
        rejected(one(&b.actor("b")).await, reason::POLICY_UNSATISFIED);
        assert!(b.all::<Problem>().await.is_empty());
        assert_eq!(b.obligation("b").await, (ObligationState::Open, 2));
    }
}

/// While a patch waits for evidence, the owner corrects the branch, for example because its
/// tests could not even be listed.
#[tokio::test]
async fn a_branch_that_moves_while_the_patch_waits_is_noticed() {
    let b = Bench::expanded().await;
    b.offer("bob", "b", "stock_report/x.py").await;
    let actor = b.actor_with(MergeConfig {
        evidence_timeout: Duration::from_secs(60),
        head_every: Duration::from_millis(50),
        ..b.config("b")
    });
    let job = tokio::spawn(async move { one(&actor).await });
    b.requested().await;
    // A repository that cannot be reached for a while changes nothing.
    let url = b.world.realm("b").unwrap().tuple.repo_url.to_string();
    let away = format!("{url}.away");
    std::fs::rename(&url, &away).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::fs::rename(&away, &url).unwrap();
    assert!(!job.is_finished());

    let head = move_on(&b, "b").await;
    let outcome = tokio::time::timeout(Duration::from_secs(10), job).await;
    let detail = rejected(outcome.unwrap().unwrap(), reason::STALE_BASE);
    assert!(detail.contains(head.as_str()), "{detail}");
    let task = b.tasks("b").await.remove(0);
    assert_eq!((task.round, task.base_hint.clone()), (1, Some(head)));
}

/// Nobody can exchange a kit that a change pins, so trying again does not help if it is the kit
/// that is wrong.
#[tokio::test]
async fn the_last_rejection_says_so_if_a_pinned_kit_failed() {
    for failing in ["inventory-v1", "inventory-v2", "its own tests"] {
        let b = Bench::proposed().await;
        let kits = b.all::<TestKit>().await;
        let bad = kits.iter().find(|k| k.name == failing);
        let bad = bad.map(|k| k.digest.clone());
        let selected = bad.clone().map_or(KitSelector::PreExisting, |digest| {
            KitSelector::Manifest(digest)
        });
        let base = b.head("a").await;
        let _runner = b.runner(move |r| match r.kit == selected && r.subject != base {
            true => Answer::Signed(TestResult::Failed),
            false => truth(r),
        });
        let actor = b.actor_with(MergeConfig {
            max_rounds: 2,
            ..b.config("a")
        });
        for _ in 0..2 {
            b.offer("alice", "a", "inventory_api/x.py").await;
            // Whoever is to try again has no use for it.
            let detail = rejected(one(&actor).await, reason::POLICY_UNSATISFIED);
            assert!(!detail.contains("be exchanged"), "{detail}");
        }
        let text = b.all::<Problem>().await.remove(0).text.clone();
        let Some(bad) = bad else {
            assert!(!text.contains("be exchanged"), "{text}");
            continue;
        };
        for part in [
            &format!("It failed test kit {failing:?} ({bad})"),
            "cannot be exchanged",
            "no patch will ever pass it",
            "has to wait for it",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(!text.contains("retry"), "{text}");
    }
}

/// Whoever tries again gets to see how the tests failed.
#[tokio::test]
async fn the_next_round_gets_the_log() {
    let b = Bench::expanded().await;
    let log = "x".repeat(20_000) + "AssertionError: 4 != 5";
    let log = b.world.blobs().put(log.as_bytes()).await.unwrap();
    let base = b.head("b").await;
    let _runner = b.runner_with_log(log.clone(), move |r| match r.phase {
        Phase::Green => Answer::Signed(TestResult::Failed),
        _ if r.subject == base => truth(r),
        _ => truth(r),
    });
    b.offer("bob", "b", "stock_report/x.py").await;
    let detail = rejected(one(&b.actor("b")).await, reason::POLICY_UNSATISFIED);
    assert!(detail.contains(log.as_str()), "{detail}");
    let task = b.tasks("b").await.remove(0);
    assert_eq!(task.round, 2);
    let docs = &task.brief.context;
    let doc = docs.iter().find(|d| d.name.starts_with("test output: "));
    let doc = &doc.unwrap().content;
    assert!(doc.ends_with("AssertionError: 4 != 5"));
    assert!(doc.len() < 9_000);
}

/// The hub lets every merge actor write records about every realm.
#[tokio::test]
async fn only_what_a_consumers_merge_actor_signed_says_that_it_has_adapted() {
    let b = Bench::all_adapted().await;
    let old = b.records("c").await.remove(0).item;
    let commit = |c: char| CommitId::new(c.to_string().repeat(40)).unwrap();
    let signed_for = |space_id: &str, key: &str, candidate: CommitId| {
        let statement = Statement::new(mas_trust::MergeRecord {
            audience: Audience::new(space_id),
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
    let signed = |key: &str, candidate| signed_for(b.world.space_id(), key, candidate);
    let publish = |who: &str, record: MergeRecord| {
        let actor = b.handle(who);
        let tuple = record.to_tuple(DEV).unwrap();
        async move { actor.out(tuple, Default::default()).await.unwrap() }
    };
    publish("merge-b", signed("merge-b", commit('2'))).await;
    let renamed = MergeRecord {
        candidate: commit('3'),
        ..signed("merge-c", commit('1'))
    };
    publish("merge-b", renamed).await;
    // Adapted by the same merge actor, but to what another space asks for.
    let elsewhere = b.elsewhere().await;
    let elsewhere = signed_for(elsewhere.space_id(), "merge-c", commit('4'));
    publish("merge-c", elsewhere).await;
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
    assert_eq!(tried, [b.head("c").await]);
}

/// The newest merge is no longer in the branch: somebody has taken it back by force.
#[tokio::test]
async fn a_consumer_that_undid_its_adaptation_holds_the_removal_back() {
    let b = Bench::all_adapted().await;
    let _runner = b.runner(truth);
    let tuple = b.world.realm("c").unwrap().tuple.clone();
    let record = b.records("c").await.remove(0);
    let done = std::process::Command::new("git")
        .args(["-C", tuple.repo_url.as_str(), "update-ref"])
        .args(["refs/heads/main", record.base.as_str()])
        .status();
    assert!(done.unwrap().success());
    b.offer("alice", "a", "inventory_api/x.py").await;
    let why = deferred(one(&b.actor("a")).await);
    assert!(why.contains("no longer in its branch"), "{why}");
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

/// Nothing an owner has signed says that this one was waived.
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
    let done = b.handle("merge-d").step(&step, NOW).await.unwrap();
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
    let b = Bench::all_adapted().await;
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
