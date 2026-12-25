//! Single passes of the rules, stepped by hand.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::{commit, Setup, NOW, STALL};
use mas_core::*;
use mas_demo::{names, CONTRACT};
use mas_flow::FlowConfig;
use mas_kernel::Handle;
use mas_trust::TaskRole::{Adapt, Contract, Expand};
use mas_trust::{KeyPair, Revocation, Role, TrustedKey};
use mas_vocab::kinds::{Change, *};
use mas_vocab::{
    out_kind, scan_kind, transition, Framework, Kind, RepoDir, StepExt, Typed, DEFAULT_SPACE,
    FIRST_ROUND,
};

#[tokio::test]
async fn fan_out_waits_for_the_expand_merge_and_covers_every_consumer() {
    let s = Setup::new().await;
    assert!(s.tick().await.is_idle());
    // Another realm's or another role's merge does not count.
    s.merge("b", Expand, s.world.d1(), commit(1)).await;
    s.merge("a", Expand, s.world.d0(), commit(2)).await;
    assert!(s.tick().await.is_idle());
    assert!(s.all::<Obligation>().await.is_empty());

    s.expand().await;
    let tick = s.tick().await;
    let keys = ["inventory/b", "inventory/c", "inventory/d"];
    assert_eq!(tick.fanned_out, keys);
    assert!(tick.removals.is_empty() && tick.problems.is_empty());

    let obligations = s.all::<Obligation>().await;
    assert_eq!(obligations.len(), 3);
    for o in &obligations {
        assert_eq!((o.state, o.round), (ObligationState::Open, FIRST_ROUND));
        assert_eq!(o.target, s.world.d1());
        assert_eq!(o.envelope.author, names::FLOW);
    }
    let tasks = s.tasks(Adapt).await;
    assert_eq!(tasks.len(), 3);
    for (t, o) in tasks.iter().zip(&obligations) {
        assert_eq!(t.envelope.rev, o.envelope.rev, "created together");
        assert_eq!((&t.realm, t.round), (&o.realm, FIRST_ROUND));
        assert_eq!(t.obligation, Some(o.key()));
        assert_eq!(t.open_to, OpenTo::Owner);
        let fixture = t.fixture.as_ref().unwrap();
        assert_eq!(fixture.realm, "a");
        assert_eq!(fixture.commit, commit(0xa).as_str());
        // The brief stands on its own.
        let brief = &t.brief;
        assert!(brief.objective.contains("\"quantity\""));
        assert!(brief.objective.contains(s.world.d1()));
        assert_eq!(brief.context, s.world.change().context);
        assert!(brief.constraints[0].contains("tests/"));
        assert!(brief.constraints[1].contains("unrelated"));
        assert!(brief.constraints[2].contains("removes it"));
        assert!(brief.expected_output.contains(commit(0xa).as_str()));
    }
}

/// In Go, tests are not in a directory of their own, and what the compiler decides has a switch
/// of its own.
#[tokio::test]
async fn briefs_say_what_is_right_for_go() {
    let s = Setup::new().await;
    for (realm, person, dir) in [("a", "alice", "."), ("b", "bob", "op")] {
        let go = Realm {
            framework: Framework::GoTest.name().into(),
            test_dir: RepoDir::new(dir).unwrap(),
            ..s.world.realm(realm).unwrap().tuple.clone()
        };
        let moved = Step::new()
            .take(Realm::template().realm(realm).into())
            .out(go.to_tuple(DEFAULT_SPACE).unwrap());
        s.owner(person).step(&moved, NOW).await.unwrap().unwrap();
    }
    s.expand().await;
    s.tick().await;
    // What the briefs and the realms' settings say is what the adapter sets.
    assert_eq!(mas_vocab::OLD_PATH_OFF_TAG, mas_go::OLD_PATH_OFF_TAG);
    let tag = format!("the build tag {}", mas_go::OLD_PATH_OFF_TAG);
    for task in s.tasks(Adapt).await {
        let is_go = task.realm == "b";
        let tests = match is_go {
            true => "delete any *_test.go file below op/, nor anything in a testdata directory",
            false => "delete anything below tests/: a patch",
        };
        assert!(task.brief.constraints[0].contains(tests), "{task:?}");
        let expected = &task.brief.expected_output;
        assert!(expected.contains("(MAS_OLD_PATH=off"), "{expected}");
        assert_eq!(expected.contains("Everything compiles"), is_go);
        let compiler = "missing from the code of realm \"a\" altogether";
        assert_eq!(expected.contains(compiler), is_go, "{expected}");
        // That switch is the provider's. An agent that knew of it might use it.
        let all = serde_json::to_string(&task.brief).unwrap();
        assert!(!all.contains(mas_go::OLD_PATH_OFF_TAG), "{all}");
        let hint = &task.brief.constraints[3];
        assert!(hint.contains("MAS_OLD_PATH") && hint.contains("only for testing"));
    }

    s.prove_all().await;
    s.tick().await;
    let brief = &s.tasks(Contract).await[0].brief;
    let tests = "delete any *_test.go file, nor anything in a testdata directory: a patch";
    assert!(brief.constraints[0].contains(tests), "{brief:?}");
    let switches = format!("(the environment variable MAS_OLD_PATH and {tag})");
    assert!(brief.objective.contains(&switches), "{brief:?}");
    assert!(brief
        .expected_output
        .contains("with the build tag and without"));
}

fn ids(unverified: &[mas_flow::Unverified]) -> Vec<u64> {
    unverified.iter().map(|u| u.id).collect()
}

/// Every merge actor may write records about every realm. Only what the realm's own signed
/// makes work.
#[tokio::test]
async fn merge_records_that_do_not_count_start_nothing() {
    let s = Setup::new().await;
    let d1 = s.world.d1();
    let key_b = s.world.key(&names::merge_actor("b")).unwrap();
    let genuine = s.merge_record("a", Expand, s.world.d0(), commit(1));
    let bad = [
        // Signed by the wrong merge actor.
        s.signed_by(key_b, s.merge_record("a", Expand, d1, commit(2))),
        // Genuine, but about something else.
        MergeRecord {
            target: d1.into(),
            ..genuine.clone()
        },
        MergeRecord {
            role: Expand,
            ..s.merge_record("a", Adapt, d1, commit(3))
        },
        MergeRecord {
            candidate: commit(4),
            ..s.merge_record("a", Expand, d1, commit(5))
        },
        // By the right merge actor, but in another space.
        Setup::signed_for(
            "elsewhere",
            s.world.key(&names::merge_actor("a")).unwrap(),
            s.merge_record("a", Expand, d1, commit(8)),
        ),
    ];
    let mut planted = Vec::new();
    for record in &bad {
        planted.push(s.plant("b", record).await);
    }
    let malformed = Tuple::new(DEFAULT_SPACE, MergeRecord::KIND)
        .field("contract", CONTRACT)
        .field("realm", "a")
        .field("role", "expand")
        .field("target", d1);
    let actor = s.handle(&names::merge_actor("b"));
    let malformed = actor.out(malformed, OutOpts::new()).await.unwrap().tuple;
    let tick = s.tick().await;
    assert!(tick.is_idle());
    assert_eq!(ids(&tick.unverified), planted);
    assert_eq!(tick.unreadable[0].id, malformed.id());
    let first = &tick.unverified[0];
    assert_eq!(
        (first.author.as_str(), first.realm.as_str()),
        ("merge-b", "a")
    );
    let whys = ["target", "role", "candidate", "for space \"elsewhere\""];
    for (u, why) in tick.unverified[1..].iter().zip(whys) {
        assert!(u.error.contains(why), "{why}: {}", u.error);
    }
    assert!(s.all::<Obligation>().await.is_empty());

    // Nor do they get between a valid record and what follows from it, although they are
    // newer: neither those above nor an old statement published again.
    s.plant("a", &s.merge_record("a", Expand, d1, commit(6)))
        .await;
    s.expand().await;
    s.plant("b", &s.merge_record("a", Expand, d1, commit(6)))
        .await;
    s.plant("b", &bad[0]).await;
    s.plant("a", &bad[4]).await;
    let head = s.signed_by(key_b, s.merge_record("c", Adapt, "elsewhere", commit(7)));
    s.plant("b", &head).await;
    assert_eq!(s.tick().await.fanned_out.len(), 3);
    for task in s.tasks(Adapt).await {
        assert_eq!(task.fixture.as_ref().unwrap().commit, commit(0xa).as_str());
        assert_eq!(task.base_hint, None);
    }
}

#[tokio::test]
async fn merge_records_that_do_not_count_block_nothing() {
    let s = Setup::fanned_out().await;
    let d1 = s.world.d1();
    let change = next_change(&s, d1, "d2");
    s.propose(CONTRACT, Some(d1), "d2", change).await;
    s.merge("a", Expand, "d2", commit(0xa2)).await;
    s.prove_all().await;
    let key_b = s.world.key(&names::merge_actor("b")).unwrap();
    let removed = s.signed_by(key_b, s.merge_record("a", Contract, d1, commit(1)));
    let moved = s.signed_by(key_b, s.merge_record("c", Adapt, d1, commit(2)));
    s.plant("b", &moved).await;

    // Whoever is quick can hold a pass up, but not the next one.
    let mut meddler = Meddler::new(s.flow());
    let tuple = removed.to_tuple(DEFAULT_SPACE).unwrap();
    meddler.before_removal = Some((s.handle(&names::merge_actor("b")), tuple));
    let rules = s.rules_on(meddler, Setup::config());
    let tick = rules.tick().await.unwrap();
    assert!(tick.is_idle());
    assert_eq!(tick.unverified.len(), 1);
    let tick = rules.tick().await.unwrap();
    assert_eq!(tick.unverified.len(), 2);
    assert_eq!(tick.removals.len(), 1);
    let task = s.tasks(Contract).await.remove(0);
    // No test looks at a file that describes the contract, so the agent has to be told.
    let told = task.brief.constraints.join("\n");
    assert!(
        told.contains("take the old behaviour out of that as well"),
        "{told}"
    );
    let list = &task.brief.context.last().unwrap().content;
    assert!(list.contains(commit(0xb1).as_str()), "{list}");
    assert!(!list.contains(commit(2).as_str()), "{list}");

    // To the rules the removal has not merged, so the next change still waits.
    assert!(rules.tick().await.unwrap().is_idle());
    s.merge("a", Contract, d1, commit(3)).await;
    assert_eq!(rules.tick().await.unwrap().fanned_out.len(), 3);
}

#[tokio::test]
async fn the_newest_trust_policy_decides_which_merge_records_count() {
    let s = Setup::new().await;
    let rules = s.rules();
    let new = KeyPair::from_seed([7; 32]);
    let entry = TrustedKey::new(new.public(), Role::MergeActor, "merge-a", &["a"]);
    let record = s.merge_record("a", Expand, s.world.d1(), commit(1));
    s.announce(&record).await;
    s.plant("a", &s.signed_by(&new, record)).await;
    // Only the root can say who counts.
    let admit = |t: &mut mas_trust::TrustPolicy| t.keys.push(entry.clone());
    s.trust("merge-a", 9, admit).await;
    let tick = rules.tick().await.unwrap();
    assert!(tick.is_idle());
    assert_eq!(tick.unverified.len(), 1);

    s.trust(names::ROOT, 2, admit).await;
    let tick = rules.tick().await.unwrap();
    assert_eq!((tick.fanned_out.len(), tick.unverified.len()), (3, 0));

    // Nothing the key has signed counts any more, so nobody knows what to remove.
    s.prove_all().await;
    s.trust(names::ROOT, 3, |t| {
        admit(t);
        t.revoked.push(Revocation {
            key_id: new.key_id(),
            distrust_from_rev: 0,
        });
    })
    .await;
    let tick = rules.tick().await.unwrap();
    assert!(tick.is_idle());
    assert_eq!(tick.unverified.len(), 1);
    s.expand().await;
    assert_eq!(rules.tick().await.unwrap().removals.len(), 1);
}

#[tokio::test]
async fn repeated_passes_change_nothing() {
    let s = Setup::fanned_out().await;
    let rev = s.kernel.rev().await.unwrap();
    for _ in 0..10 {
        assert!(s.tick().await.is_idle());
    }
    assert_eq!(s.kernel.rev().await.unwrap(), rev);

    // A task that has been worked off is not created again.
    s.work_off("bob", "b", Adapt).await;
    assert!(s.tick().await.is_idle());
    assert_eq!(s.tasks(Adapt).await.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_copies_create_no_duplicates() {
    let s = Arc::new(Setup::new().await);
    s.expand().await;
    let race = |s: Arc<Setup>| async move {
        let copies: Vec<_> = (0..4)
            .map(|_| {
                let rules = s.rules();
                tokio::spawn(async move {
                    let mut created = 0;
                    for _ in 0..5 {
                        created += rules.tick().await.unwrap().fanned_out.len();
                    }
                    created
                })
            })
            .collect();
        let mut created = 0;
        for copy in copies {
            created += copy.await.unwrap();
        }
        created
    };
    assert_eq!(race(s.clone()).await, 3);
    s.prove_all().await;
    assert_eq!(race(s.clone()).await, 0);

    // Over the whole history, not just now.
    let events = |t: Template| {
        let flow = s.flow();
        async move { flow.events(&t, 0, 1000, NOW).await.unwrap().events }
    };
    let outs = |events: Vec<Event>| events.iter().filter(|e| e.kind == EventKind::Out).count();
    assert_eq!(outs(events(Task::template().role(Adapt).into()).await), 3);
    assert_eq!(
        outs(events(Task::template().role(Contract).into()).await),
        1
    );
    let open = Obligation::template().state(ObligationState::Open);
    assert_eq!(outs(events(open.into()).await), 3);
}

#[tokio::test]
async fn a_dependency_added_later_gets_its_obligation() {
    let s = Setup::without(&["d"]).await;
    s.expand().await;
    assert_eq!(s.tick().await.fanned_out.len(), 2);
    s.depend("dave", "d").await;
    let tick = s.tick().await;
    assert_eq!(tick.fanned_out, ["inventory/d"]);
    assert!(tick.problems.is_empty());
    assert_eq!(s.obligation("d").await.state, ObligationState::Open);
}

#[tokio::test]
async fn a_dependency_added_after_the_removal_was_issued_is_a_problem() {
    let s = Setup::without(&["c", "d"]).await;
    s.expand().await;
    s.tick().await;
    s.prove("b", commit(1)).await;
    assert_eq!(s.tick().await.removals.len(), 1);

    // The task exists: the latecomer still gets work, and the problem holds back merges.
    s.depend("carol", "c").await;
    let tick = s.tick().await;
    assert_eq!(tick.fanned_out, ["inventory/c"]);
    assert_eq!(tick.problems.len(), 1);
    let problems = s.all::<Problem>().await;
    assert_eq!(problems[0].key, tick.problems[0]);
    assert!(problems[0].key.starts_with("inventory/late-dependency/c/"));
    assert_eq!(problems[0].state, IssueState::Open);
    assert!(s.tick().await.is_idle());

    // By the time the rules look, the old behaviour is gone: only the problem is left. It is
    // raised once, also after it was closed, and also if all that is left of the removal task is
    // history.
    s.work_off("alice", "a", Contract).await;
    s.depend("dave", "d").await;
    s.merge("a", Contract, s.world.d1(), commit(2)).await;
    let tick = s.tick().await;
    assert_eq!((tick.fanned_out.len(), tick.problems.len()), (0, 1));
    for p in s.all::<Problem>().await {
        let closed = Problem {
            state: IssueState::Closed,
            ..p.item.clone()
        };
        let owner = s.owner("alice");
        transition(&owner, &p, &closed, NOW).await.unwrap().unwrap();
    }
    assert!(s.tick().await.is_idle());
}

/// Dave withdraws, and the change is finished without him.
async fn finished_without_d(s: &Setup) {
    let gone = Step::new().take(Dependency::template().realm("d").into());
    s.owner("dave").step(&gone, NOW).await.unwrap().unwrap();
    assert_eq!(s.tick().await.withdrawn, ["inventory/d"]);
    s.prove("b", commit(0xb)).await;
    s.prove("c", commit(0xc)).await;
    assert_eq!(s.tick().await.removals.len(), 1);
    s.work_off("alice", "a", Contract).await;
    s.merge("a", Contract, s.world.d1(), commit(0xa3)).await;
    assert!(s.tick().await.is_idle());
}

/// The next change of the contract, with the provider's first patch merged.
async fn next_expanded(s: &Setup) {
    let d1 = s.world.d1();
    s.propose(CONTRACT, Some(d1), "d2", next_change(s, d1, "d2"))
        .await;
    s.merge("a", Expand, "d2", commit(0xa4)).await;
}

/// As the problem says whose owner has nothing left to adapt: withdraw, and declare the contract
/// again when the change is finished. What was left of that change stays where it is.
#[tokio::test]
async fn who_declares_the_contract_again_after_the_removal_waits_for_the_next_change() {
    for next_first in [false, true] {
        let s = Setup::fanned_out().await;
        finished_without_d(&s).await;
        if next_first {
            next_expanded(&s).await;
            assert_eq!(s.tick().await.fanned_out.len(), 2);
            s.depend("dave", "d").await;
            assert_eq!(s.tick().await.fanned_out, ["inventory/d"]);
        } else {
            s.depend("dave", "d").await;
            for _ in 0..2 {
                let tick = s.tick().await;
                assert!(tick.is_idle(), "{tick}");
            }
            assert_eq!(s.all::<Obligation>().await.len(), 2);
            next_expanded(&s).await;
            assert_eq!(s.tick().await.fanned_out.len(), 3);
        }
        let d = s.obligation("d").await;
        assert_eq!((d.target.as_str(), d.state), ("d2", ObligationState::Open));
        assert!(s.tasks(Adapt).await.iter().all(|t| t.target == "d2"));
        assert_eq!(s.all::<Problem>().await, []);
        assert!(s.tick().await.is_idle());
        for realm in ["b", "c", "d"] {
            s.prove(realm, commit(0xd)).await;
        }
        assert_eq!(s.tick().await.removals, ["a/contract/inventory/d2/1"]);
    }
}

/// The same for a realm that has never been part of a change.
#[tokio::test]
async fn who_comes_after_the_removal_takes_part_from_the_next_change_on() {
    let s = Setup::without(&["d"]).await;
    s.expand().await;
    s.tick().await;
    s.prove("b", commit(1)).await;
    s.prove("c", commit(2)).await;
    assert_eq!(s.tick().await.removals.len(), 1);
    s.work_off("alice", "a", Contract).await;
    s.merge("a", Contract, s.world.d1(), commit(3)).await;
    s.depend("dave", "d").await;
    let tick = s.tick().await;
    assert!(tick.is_idle(), "{tick}");
    next_expanded(&s).await;
    assert_eq!(s.tick().await.fanned_out.len(), 3);
}

/// While the change is under way, that he had withdrawn makes no difference.
#[tokio::test]
async fn who_declares_the_contract_again_before_the_removal_adapts_after_all() {
    let s = Setup::fanned_out().await;
    let gone = Step::new().take(Dependency::template().realm("d").into());
    s.owner("dave").step(&gone, NOW).await.unwrap().unwrap();
    assert_eq!(s.tick().await.withdrawn, ["inventory/d"]);
    s.depend("dave", "d").await;
    assert_eq!(s.tick().await.restored, ["inventory/d"]);
    assert_eq!(s.obligation("d").await.state, ObligationState::Open);
    s.tick().await;
    assert_eq!(s.tasks(Adapt).await.len(), 3);
}

/// Earlier versions revived the obligation. That must not keep the realm busy for ever.
#[tokio::test]
async fn an_obligation_revived_after_the_removal_goes_again() {
    let s = Setup::fanned_out().await;
    let (obligation, task) = (s.obligation("d").await.item, task_of(&s, "d", Adapt).await);
    finished_without_d(&s).await;
    s.depend("dave", "d").await;
    let revive = || async {
        let step = Step::new().out_kind(DEFAULT_SPACE, &obligation).unwrap();
        let step = step.out_kind(DEFAULT_SPACE, &task.item).unwrap();
        s.flow().step(&step, NOW).await.unwrap().unwrap();
    };
    revive().await;
    let (agent, claimed) = s.claim("dave", "d", Adapt).await;
    assert!(s.tick().await.is_idle(), "somebody works on it");
    agent
        .release(claimed.id(), claimed.fence, "enough")
        .await
        .unwrap();
    let tick = s.tick().await;
    assert_eq!(tick.withdrawn, ["inventory/d"]);
    assert_eq!(s.tasks(Adapt).await, []);
    assert!(s.tick().await.is_idle());

    // Or when the next change is under way.
    revive().await;
    next_expanded(&s).await;
    let tick = s.tick().await;
    assert_eq!(tick.withdrawn, ["inventory/d"]);
    assert_eq!(tick.fanned_out.len(), 3);
    assert_eq!(s.obligation("d").await.target, "d2");
}

#[tokio::test]
async fn an_unclaimed_task_stalls_and_a_claimed_one_does_not() {
    let s = Setup::fanned_out().await;
    let before = s.tasks(Adapt).await;
    s.clock.advance(STALL / 2);
    let bob = s.handle(&names::agent("bob"));
    let ttl = STALL * 10;
    let claimed = bob
        .claim(&Task::template().realm("b"), ttl, NOW)
        .await
        .unwrap()
        .unwrap();
    let tick = s.tick().await;
    assert!(tick.is_idle());
    assert_eq!(tick.next_stall, Some(STALL / 2));
    s.clock.advance(STALL / 2 - Duration::from_millis(1));
    assert!(s.tick().await.is_idle());

    s.clock.advance(Duration::from_millis(1));
    let tick = s.tick().await;
    assert_eq!(tick.stalled.len(), 2);
    assert_eq!(tick.next_stall, None);
    let mut after = s.tasks(Adapt).await;
    after.sort_by(|x, y| x.realm.cmp(&y.realm));
    for (old, new) in before.iter().zip(&after) {
        let realm = new.realm.as_str();
        let state = s.obligation(realm).await.state;
        if realm == "b" {
            assert_eq!((new.open_to, state), (OpenTo::Owner, ObligationState::Open));
        } else {
            let want = (OpenTo::Delegates, ObligationState::Stalled);
            assert_eq!((new.open_to, state), want);
            // Otherwise the same task.
            assert_eq!(new.item, old.opened_to_delegates());
        }
    }
    s.clock.advance(STALL);
    assert!(s.tick().await.is_idle());

    // Given back without a result: it has been around for too long already.
    bob.release(claimed.id(), claimed.fence, "limit")
        .await
        .unwrap();
    assert_eq!(s.tick().await.stalled.len(), 1);
    assert_eq!(s.obligation("b").await.state, ObligationState::Stalled);

    // A stalled obligation keeps the gate shut until it is proven like any other.
    s.prove_all().await;
    assert_eq!(s.tick().await.removals.len(), 1);
}

#[tokio::test]
async fn a_task_backing_off_after_an_expired_lease_is_not_overdue_yet() {
    let s = Setup::fanned_out().await;
    let (_, claimed) = s.claim("bob", "b", Adapt).await;
    s.clock.advance(Duration::from_secs(60));
    let mut config = Setup::config();
    config.stall_after = Duration::from_millis(1);
    let rules = s.rules_on(s.flow(), config);
    let tick = rules.tick().await.unwrap();
    assert_eq!(tick.stalled.len(), 2);
    let backoff = Duration::from_millis(s.kernel.config().backoff_base_ms);
    assert_eq!(tick.next_stall, Some(backoff));
    s.clock.advance(backoff);
    let tick = rules.tick().await.unwrap();
    assert_eq!(tick.stalled, [claimed.tuple.envelope.dedup.unwrap()]);
}

#[tokio::test]
async fn the_removal_waits_for_every_guard_and_fires_once() {
    let s = Setup::fanned_out().await;
    let alice = s.owner("alice");
    s.prove("b", commit(0xb)).await;
    s.prove("c", commit(0xc)).await;
    for state in [
        ObligationState::Open,
        ObligationState::Stalled,
        ObligationState::Exhausted,
        ObligationState::Waived,
    ] {
        s.set("d", state).await;
        assert!(s.tick().await.is_idle(), "{state}");
    }

    s.world
        .ask_question(&alice, "unit", "Pieces?")
        .await
        .unwrap();
    s.prove("d", commit(0xd)).await;
    assert!(s.tick().await.is_idle(), "a question is open");
    let problem = Problem {
        key: "elsewhere".into(),
        state: IssueState::Open,
        text: "Something is wrong".into(),
    };
    out_kind(&alice, DEFAULT_SPACE, &problem).await.unwrap();
    s.world
        .close_question(&alice, "unit", "Yes")
        .await
        .unwrap()
        .unwrap();
    assert!(s.tick().await.is_idle(), "a problem is open");
    let p = s.all::<Problem>().await.remove(0);
    let closed = Problem {
        state: IssueState::Closed,
        ..problem
    };
    transition(&alice, &p, &closed, NOW).await.unwrap().unwrap();

    let tick = s.tick().await;
    let task = s.tasks(Contract).await.remove(0);
    assert_eq!(tick.removals, [task.key()]);
    assert_eq!((task.realm.as_str(), task.open_to), ("a", OpenTo::Owner));
    assert_eq!((&task.obligation, &task.fixture), (&None, &None));
    assert_eq!(task.base_hint, Some(commit(0xa)));
    let list = &task.brief.context.last().unwrap().content;
    let want = format!(
        "b: proven, merged as {}\nc: proven, merged as {}\nd: proven, merged as {}\n",
        commit(0xb),
        commit(0xc),
        commit(0xd)
    );
    assert_eq!(*list, want);

    // Never again, not even after the task has left the space without a merge.
    assert!(s.tick().await.is_idle());
    s.work_off("alice", "a", Contract).await;
    assert!(s.tick().await.is_idle());
    assert!(s.tasks(Contract).await.is_empty());
}

type Hook = Box<dyn Fn(&Step) -> bool + Send + Sync>;

/// Does something behind the rules' back right before a step commits.
struct Meddler {
    inner: Handle,
    /// Outs this as this principal, once, before the first step that outs a removal task.
    before_removal: Option<(Handle, Tuple)>,
    done: AtomicBool,
    /// Commits this step as this principal, once, before the first scan of this kind.
    before_scan: Option<(&'static str, Handle, Step)>,
    /// Steps that quietly fail.
    refuse: Hook,
}

impl Meddler {
    fn new(inner: Handle) -> Meddler {
        Meddler {
            inner,
            before_removal: None,
            done: AtomicBool::new(false),
            before_scan: None,
            refuse: Box::new(|_| false),
        }
    }
}

fn outs<T: Kind>(step: &Step) -> bool {
    let of_kind = |Op::Out { tuple, .. }: &Op| tuple.kind == T::KIND;
    step.ops.iter().any(of_kind)
}

#[async_trait]
impl Space for Meddler {
    async fn out(&self, tuple: Tuple, opts: OutOpts) -> Result<OutResult> {
        self.inner.out(tuple, opts).await
    }
    async fn rd(&self, t: &Template, timeout: Duration) -> Result<Option<Stored>> {
        self.inner.rd(t, timeout).await
    }
    async fn scan(&self, t: &Template, limit: usize) -> Result<Snapshot> {
        if let Some((kind, who, step)) = &self.before_scan {
            if t.kind == *kind && !self.done.swap(true, Ordering::SeqCst) {
                who.step(step, NOW).await?.unwrap();
            }
        }
        self.inner.scan(t, limit).await
    }
    async fn events(
        &self,
        t: &Template,
        from: u64,
        max: usize,
        timeout: Duration,
    ) -> Result<EventBatch> {
        self.inner.events(t, from, max, timeout).await
    }
    async fn claim(
        &self,
        t: &Template,
        ttl: Duration,
        timeout: Duration,
    ) -> Result<Option<Claimed>> {
        self.inner.claim(t, ttl, timeout).await
    }
    async fn renew(&self, id: u64, fence: u64, ttl: Duration) -> Result<Lease> {
        self.inner.renew(id, fence, ttl).await
    }
    async fn release(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.inner.release(id, fence, reason).await
    }
    async fn fail(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.inner.fail(id, fence, reason).await
    }
    async fn step(&self, step: &Step, timeout: Duration) -> Result<Option<Commit>> {
        if (self.refuse)(step) {
            return Ok(None);
        }
        if let Some((who, tuple)) = &self.before_removal {
            let removal = outs::<Task>(step) && !outs::<Obligation>(step);
            if removal && !self.done.swap(true, Ordering::SeqCst) {
                who.out(tuple.clone(), OutOpts::new()).await?;
            }
        }
        self.inner.step(step, timeout).await
    }
}

#[tokio::test]
async fn the_removal_does_not_overtake_the_fan_out() {
    let s = Setup::new().await;
    s.expand().await;
    // The merge record is there, no obligation is, and the fan-out does not get through.
    let mut meddler = Meddler::new(s.flow());
    meddler.refuse = Box::new(outs::<Obligation>);
    let rules = s.rules_on(meddler, Setup::config());
    for _ in 0..3 {
        assert!(rules.tick().await.unwrap().is_idle());
    }
    assert!(s.all::<Obligation>().await.is_empty());
    assert!(s.tasks(Contract).await.is_empty());
}

#[tokio::test]
async fn the_gate_notices_whatever_happens_between_looking_and_committing() {
    let dependency = Dependency {
        realm: "d".into(),
        contract: CONTRACT.into(),
    };
    let question = Question {
        contract: CONTRACT.into(),
        locus: "unit".into(),
        state: IssueState::Open,
        text: "Pieces?".into(),
        answer: None,
    };
    for tuple in [
        dependency.to_tuple(DEFAULT_SPACE).unwrap(),
        question.to_tuple(DEFAULT_SPACE).unwrap(),
    ] {
        let s = Setup::without(&["d"]).await;
        s.expand().await;
        s.tick().await;
        s.prove("b", commit(1)).await;
        s.prove("c", commit(2)).await;

        let mut meddler = Meddler::new(s.flow());
        let kind = tuple.kind.clone();
        meddler.before_removal = Some((s.owner("dave"), tuple));
        let rules = s.rules_on(meddler, Setup::config());
        assert!(rules.tick().await.unwrap().is_idle(), "{kind}");
        assert!(s.tasks(Contract).await.is_empty(), "{kind}");

        if kind == Dependency::KIND {
            let tick = rules.tick().await.unwrap();
            assert_eq!(tick.fanned_out, ["inventory/d"]);
            assert!(tick.problems.is_empty(), "it was not late");
            assert!(rules.tick().await.unwrap().is_idle());
            s.prove("d", commit(3)).await;
        } else {
            let dave = s.owner("dave");
            s.world
                .close_question(&dave, "unit", "Yes")
                .await
                .unwrap()
                .unwrap();
        }
        assert_eq!(rules.tick().await.unwrap().removals.len(), 1, "{kind}");
    }
}

#[tokio::test]
async fn an_unreadable_dependency_blocks_the_removal_only() {
    let s = Setup::without(&["c", "d"]).await;
    s.expand().await;
    let carol = s.owner("carol");
    let broken = Tuple::new(DEFAULT_SPACE, Dependency::KIND).field("contract", CONTRACT);
    let broken = carol.out(broken, OutOpts::new()).await.unwrap().tuple;
    let tick = s.tick().await;
    assert_eq!(tick.fanned_out, ["inventory/b"]);
    assert_eq!(tick.unreadable[0].id, broken.id());
    s.prove("b", commit(1)).await;
    assert!(s.tick().await.is_idle());
    let withdraw = Step::new().take(Template::new(DEFAULT_SPACE, Dependency::KIND).id(broken.id()));
    carol.step(&withdraw, NOW).await.unwrap().unwrap();
    assert_eq!(s.tick().await.removals.len(), 1);
}

fn next_change(s: &Setup, from: &str, to: &str) -> Change {
    Change {
        from: from.into(),
        to: to.into(),
        ..s.world.change()
    }
}

#[tokio::test]
async fn a_second_change_waits_until_the_removal_of_the_first_has_merged() {
    let s = Setup::fanned_out().await;
    let d1 = s.world.d1();
    s.propose(CONTRACT, Some(d1), "d2", next_change(&s, d1, "d2"))
        .await;
    s.merge("a", Expand, "d2", commit(0xa2)).await;
    assert!(s.tick().await.is_idle(), "everybody is busy with the first");
    s.prove("b", commit(0xb)).await;
    assert!(s.tick().await.is_idle(), "the others still are");

    // The first removal does not wait for work on the second change.
    s.prove("c", commit(0xc)).await;
    s.prove("d", commit(0xd)).await;
    let tick = s.tick().await;
    assert_eq!(tick.removals, [format!("a/contract/inventory/{d1}/1")]);
    assert!(tick.fanned_out.is_empty());

    // The merge actor verifies the removal against the consumers it finds like this. They
    // must stay there until it has merged, also while nobody holds the task.
    s.work_off("alice", "a", Contract).await;
    for _ in 0..3 {
        assert!(s.tick().await.is_idle());
        let proven = Obligation::template()
            .contract(CONTRACT)
            .target(d1)
            .state(ObligationState::Proven);
        let proven = scan_kind(&s.flow(), &proven, 100).await.unwrap().items;
        assert_eq!(proven.len(), 3);
    }
    s.merge("a", Contract, d1, commit(0xa3)).await;
    assert_eq!(s.tick().await.fanned_out.len(), 3);
    let b = s.obligation("b").await;
    assert_eq!((b.target.as_str(), b.state), ("d2", ObligationState::Open));
    assert!(s.tick().await.is_idle());

    for (n, realm) in ["b", "c", "d"].into_iter().enumerate() {
        s.prove(realm, commit(0xe0 + n as u32)).await;
    }
    assert_eq!(s.tick().await.removals, ["a/contract/inventory/d2/1"]);
    assert!(s.tick().await.is_idle());
}

#[tokio::test]
async fn changes_are_rolled_out_in_order_even_if_they_expand_out_of_order() {
    let s = Setup::new().await;
    let d1 = s.world.d1();
    s.propose(CONTRACT, Some(d1), "d2", next_change(&s, d1, "d2"))
        .await;
    s.merge("a", Expand, "d2", commit(0xa2)).await;
    assert!(s.tick().await.is_idle());
    s.expand().await;
    assert_eq!(s.tick().await.fanned_out.len(), 3);
    assert_eq!(s.obligation("b").await.target, d1);
}

#[tokio::test]
async fn an_earlier_change_that_breaks_nothing_is_not_waited_for() {
    let s = Setup::new().await;
    let change = Change {
        breaking: false,
        ..next_change(&s, "v0", "v1")
    };
    s.propose("other", None, "v1", change_of("other", change))
        .await;
    let change = next_change(&s, "v1", "v2");
    s.propose("other", Some("v1"), "v2", change_of("other", change))
        .await;
    let dependency = Dependency {
        realm: "b".into(),
        contract: "other".into(),
    };
    out_kind(&s.owner("bob"), DEFAULT_SPACE, &dependency)
        .await
        .unwrap();
    let record = s.record_of("other", "a", Expand, "v2", commit(1));
    let merger = s.handle(&names::merge_actor("a"));
    out_kind(&merger, DEFAULT_SPACE, &record).await.unwrap();
    assert_eq!(s.tick().await.fanned_out, ["other/b"]);
}

fn change_of(contract: &str, change: Change) -> Change {
    Change {
        contract: contract.into(),
        ..change
    }
}

#[tokio::test]
async fn an_owner_who_keeps_giving_the_task_back_stalls() {
    let s = Setup::fanned_out().await;
    // The default times of the rules and of a worker that ran into a limit.
    let rules = s.rules_on(s.flow(), FlowConfig::default());
    for _ in 0..2 {
        assert!(!rules
            .tick()
            .await
            .unwrap()
            .stalled
            .iter()
            .any(|k| k.starts_with("b/")));
        let (bob, claimed) = s.claim("bob", "b", Adapt).await;
        bob.release(claimed.id(), claimed.fence, "limit hit")
            .await
            .unwrap();
        s.clock.advance(Duration::from_secs(15 * 60));
    }
    assert_eq!(rules.tick().await.unwrap().stalled.len(), 3);
    assert_eq!(s.obligation("b").await.state, ObligationState::Stalled);
}

/// Claims the task of b and lets the lease expire until it is given up.
async fn wear_out(s: &Setup) {
    use_up(s, false).await;
}

/// Claims the task of b until it is given up. Reports each attempt as failed or lets the
/// lease expire.
async fn use_up(s: &Setup, report: bool) {
    use_up_task(s, "bob", "b", Adapt, report).await;
}

async fn use_up_task(
    s: &Setup,
    person: &str,
    realm: &str,
    role: mas_trust::TaskRole,
    report: bool,
) {
    let agent = s.handle(&names::agent(person));
    let live = Task::template().realm(realm).role(role);
    while agent.rd(&live, NOW).await.unwrap().is_some() {
        let ttl = Duration::from_secs(120);
        if let Some(claimed) = agent.claim(&live, ttl, NOW).await.unwrap() {
            if report {
                let failed = agent.fail(claimed.id(), claimed.fence, "changed nothing");
                failed.await.unwrap();
            } else {
                s.clock.advance(ttl);
            }
        } else {
            s.clock.advance(Duration::from_secs(1));
        }
    }
}

#[tokio::test]
async fn a_task_given_up_goes_to_delegates_and_then_to_an_operator() {
    let s = Setup::fanned_out().await;
    let config = FlowConfig {
        stall_after: Duration::from_secs(24 * 3600),
        ..FlowConfig::default()
    };
    let rules = s.rules_on(s.flow(), config);
    let old = s.tasks(Adapt).await.remove(0);
    wear_out(&s).await;

    let tick = rules.tick().await.unwrap();
    assert_eq!(tick.stalled, [old.key()]);
    assert!(rules.tick().await.unwrap().is_idle());
    let mut tasks = s.tasks(Adapt).await;
    tasks.retain(|t| t.realm == "b");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].item, old.opened_to_delegates());
    assert_eq!(s.obligation("b").await.state, ObligationState::Stalled);

    // While a delegate's patch is being judged there is no task, and none is missing.
    s.work_off("bob", "b", Adapt).await;
    assert!(rules.tick().await.unwrap().is_idle());
}

#[tokio::test]
async fn a_task_the_delegates_wear_out_too_is_a_problem_once() {
    let s = Setup::fanned_out().await;
    let config = FlowConfig {
        stall_after: Duration::from_secs(24 * 3600),
        ..FlowConfig::default()
    };
    let rules = s.rules_on(s.flow(), config);
    let key = s.tasks(Adapt).await[0].key();
    wear_out(&s).await;
    assert_eq!(rules.tick().await.unwrap().stalled.len(), 1);
    // The second time somebody has followed the advice and put the task out again.
    for _ in 0..2 {
        let task = task_of(&s, "b", Adapt).await;
        assert_eq!((task.key(), task.open_to), (key.clone(), OpenTo::Delegates));
        wear_out(&s).await;
        let tick = rules.tick().await.unwrap();
        assert_eq!(tick.problems, [given_up(&task)]);
        assert!(tick.stalled.is_empty());
        assert!(rules.tick().await.unwrap().is_idle());
        close_problem(&s).await;
        assert!(rules.tick().await.unwrap().is_idle());
        out_kind(&s.owner("bob"), DEFAULT_SPACE, &task.item)
            .await
            .unwrap();
        assert!(rules.tick().await.unwrap().is_idle());
    }

    // Settled in the meantime: a task given up is of no interest.
    s.prove_all().await;
    assert_eq!(rules.tick().await.unwrap().removals.len(), 1);
}

async fn task_of(s: &Setup, realm: &str, role: mas_trust::TaskRole) -> Typed<Task> {
    let mut tasks = s.tasks(role).await;
    tasks.retain(|t| t.realm == realm);
    assert_eq!(tasks.len(), 1);
    tasks.remove(0)
}

/// Key of the problem that this task was given up.
fn given_up(task: &Typed<Task>) -> String {
    format!("{CONTRACT}/given-up:{}#{}", task.key(), task.id())
}

/// Closes the only open problem.
async fn close_problem(s: &Setup) {
    let mut open = s.all::<Problem>().await;
    open.retain(|p| p.state == IssueState::Open);
    assert_eq!(open.len(), 1);
    let closed = Problem {
        state: IssueState::Closed,
        ..open[0].item.clone()
    };
    transition(&s.owner("alice"), &open[0], &closed, NOW)
        .await
        .unwrap()
        .unwrap();
}

/// Nobody but the provider can do its work, so there are no delegates to turn to.
#[tokio::test]
async fn a_task_of_the_provider_that_is_worn_out_is_a_problem() {
    for role in [Expand, Contract] {
        let s = Setup::new().await;
        if role == Contract {
            s.expand().await;
            s.tick().await;
            s.prove_all().await;
            assert_eq!(s.tick().await.removals.len(), 1);
        }
        // Again after somebody has followed the advice and put the task out again.
        for round in 0..2 {
            let task = task_of(&s, "a", role).await;
            use_up_task(&s, "alice", "a", role, round == 0).await;
            let tick = s.tick().await;
            assert_eq!(tick.problems, [given_up(&task)], "{role:?}");
            let mut problems = s.all::<Problem>().await;
            problems.retain(|p| p.state == IssueState::Open);
            assert!(problems[0].text.contains("5 attempts"));
            assert!(s.tick().await.is_idle());
            close_problem(&s).await;
            assert!(s.tick().await.is_idle());
            out_kind(&s.owner("alice"), DEFAULT_SPACE, &task.item)
                .await
                .unwrap();
            assert!(s.tick().await.is_idle());
        }
        // Taken up at last, and its patch is being judged.
        let task = task_of(&s, "a", role).await;
        s.work_off("alice", "a", role).await;
        assert!(s.tick().await.is_idle());
        // Turned down: the next round is a task like any other, and is worn out too.
        let next = Task {
            round: 2,
            ..task.item
        };
        let actor = s.handle(&names::merge_actor("a"));
        out_kind(&actor, DEFAULT_SPACE, &next).await.unwrap();
        let next = task_of(&s, "a", role).await;
        use_up_task(&s, "alice", "a", role, true).await;
        // The work arrived all the same.
        if role == Expand {
            s.expand().await;
            assert_eq!(s.tick().await.fanned_out.len(), 3);
            assert!(s
                .all::<Problem>()
                .await
                .iter()
                .all(|p| p.key != given_up(&next)));
        } else {
            assert_eq!(s.tick().await.problems, [given_up(&next)]);
        }
    }
}

/// To the rules it is the same whether agents say that they failed or just vanish.
#[tokio::test]
async fn attempts_reported_as_failed_wear_a_task_out_too() {
    let s = Setup::fanned_out().await;
    let config = FlowConfig {
        stall_after: Duration::from_secs(24 * 3600),
        ..FlowConfig::default()
    };
    let rules = s.rules_on(s.flow(), config);
    let old = s.tasks(Adapt).await.remove(0);
    use_up(&s, true).await;
    assert_eq!(rules.tick().await.unwrap().stalled, [old.key()]);
    assert_eq!(s.obligation("b").await.state, ObligationState::Stalled);
    let mut tasks = s.tasks(Adapt).await;
    tasks.retain(|t| t.realm == "b");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].item, old.opened_to_delegates());
    assert_eq!(tasks[0].envelope.attempt, 0, "delegates start afresh");

    use_up(&s, true).await;
    let tick = rules.tick().await.unwrap();
    assert_eq!(tick.problems, [given_up(&tasks[0])]);
    let problem = s.all::<Problem>().await.remove(0);
    for part in ["5 attempts", "mas problem retry"] {
        assert!(problem.text.contains(part), "{}", problem.text);
    }
    assert!(rules.tick().await.unwrap().is_idle());
    let expired = Task::template().realm("b").into();
    let events = s
        .flow()
        .events(&expired, 0, 1000, NOW)
        .await
        .unwrap()
        .events;
    assert!(events.iter().all(|e| e.kind != EventKind::Expired));
}

#[tokio::test]
async fn several_copies_replace_a_task_given_up_once() {
    let s = Setup::fanned_out().await;
    wear_out(&s).await;
    let config = FlowConfig {
        stall_after: Duration::from_secs(24 * 3600),
        ..FlowConfig::default()
    };
    // Another copy gets there between this one's look and its step.
    let mut meddler = Meddler::new(s.flow());
    let obligation = s.obligation("b").await;
    let task = s
        .flow()
        .scan(&Task::template().realm("b").meta(MetaKey::Dead, true), 1)
        .await
        .unwrap();
    let task = Task::from_tuple(&task.tuples[0].tuple).unwrap();
    let other = Step::new()
        .replace(
            &obligation,
            &obligation.with_state(ObligationState::Stalled),
        )
        .unwrap()
        .out_kind(DEFAULT_SPACE, &task.opened_to_delegates())
        .unwrap();
    meddler.before_scan = Some((Task::KIND, s.flow(), other));
    let rules = s.rules_on(meddler, config);
    assert!(rules.tick().await.unwrap().is_idle());
    assert!(rules.tick().await.unwrap().is_idle());
}

#[tokio::test]
async fn the_brief_is_complete_if_the_last_consumer_merges_during_the_pass() {
    let s = Setup::without(&["c", "d"]).await;
    s.expand().await;
    s.tick().await;
    let record = s.merge_record("b", Adapt, s.world.d1(), commit(0xb));
    let obligation = s.obligation("b").await;
    let merge = Step::new()
        .replace(&obligation, &obligation.with_state(ObligationState::Proven))
        .unwrap()
        .out_kind(DEFAULT_SPACE, &record)
        .unwrap();
    let mut meddler = Meddler::new(s.flow());
    let actor = s.handle(&names::merge_actor("b"));
    meddler.before_scan = Some((Obligation::KIND, actor, merge));
    let rules = s.rules_on(meddler, Setup::config());
    let first = rules.tick().await.unwrap();
    assert!(
        first.rev < s.kernel.rev().await.unwrap(),
        "the loop wakes up"
    );
    if first.is_idle() {
        assert_eq!(rules.tick().await.unwrap().removals.len(), 1);
    }
    let task = s.tasks(Contract).await.remove(0);
    let list = &task.brief.context.last().unwrap().content;
    assert_eq!(*list, format!("b: proven, merged as {}\n", commit(0xb)));
}

#[tokio::test]
async fn changes_that_break_nothing_create_no_work() {
    let s = Setup::new().await;
    let change = Change {
        from: s.world.d1().into(),
        to: "d2".into(),
        breaking: false,
        ..s.world.change()
    };
    s.propose(CONTRACT, Some(s.world.d1()), "d2", change).await;
    s.merge("a", Expand, "d2", commit(1)).await;
    assert!(s.tick().await.is_idle());
}

#[tokio::test]
async fn one_impossible_task_does_not_hold_up_the_others() {
    let s = Setup::new().await;
    // Fits the size limit itself, but not together with a brief.
    let mut change = Change {
        contract: "big".into(),
        from: "v0".into(),
        to: "v1".into(),
        ..s.world.change()
    };
    let size = |c: &Change| serde_json::to_string(&c.to_tuple(DEFAULT_SPACE).unwrap()).unwrap();
    let room = s.kernel.config().limits.max_tuple_bytes - size(&change).len();
    change.context[0].content.push_str(&"x".repeat(room));
    s.propose("big", None, "v1", change).await;
    let dependency = Dependency {
        realm: "b".into(),
        contract: "big".into(),
    };
    out_kind(&s.owner("bob"), DEFAULT_SPACE, &dependency)
        .await
        .unwrap();
    s.expand().await;
    let record = s.record_of("big", "a", Expand, "v1", commit(9));
    let merger = s.handle(&names::merge_actor("a"));
    out_kind(&merger, DEFAULT_SPACE, &record).await.unwrap();
    assert_eq!(s.tick().await.fanned_out.len(), 3);
    s.prove_all().await;

    let tick = s.rules().tick().await.unwrap();
    assert_eq!(tick.removals.len(), 1);
    assert_eq!(tick.failures.len(), 1, "{tick}");
    assert!(tick.failures[0].contains("limit"), "{tick}");
}

/// Nothing the owner has signed says that a realm was let off.
#[tokio::test]
async fn a_waiver_nobody_signed_settles_nothing() {
    let s = Setup::fanned_out().await;
    s.prove("b", commit(1)).await;
    s.prove("c", commit(2)).await;
    s.set("d", ObligationState::Waived).await;
    let waived = s.obligation("d").await;
    let tick = s.tick().await;
    assert!(tick.is_idle(), "{tick}");
    assert_eq!(ids(&tick.unverified), [waived.id()]);
    let u = &tick.unverified[0];
    assert_eq!((u.kind.as_str(), u.realm.as_str()), ("obligation", "d"));
    assert_eq!(u.author, "merge-d");

    // The task goes the way of any other, and the obligation can be proven.
    s.clock.advance(STALL);
    assert_eq!(s.tick().await.stalled.len(), 1);
    assert_eq!(s.obligation("d").await.state, ObligationState::Stalled);
    s.prove("d", commit(3)).await;
    assert_eq!(s.tick().await.removals.len(), 1);
}

/// The hub lets every owner write changes about any contract.
#[tokio::test]
async fn a_change_by_somebody_else_counts_for_nothing() {
    let s = Setup::fanned_out().await;
    let d1 = s.world.d1();
    let bob = s.owner("bob");
    let mut forged = Vec::new();
    for (realm, to) in [("a", "d8"), ("b", "d9")] {
        let change = Change {
            realm: realm.into(),
            ..next_change(&s, d1, to)
        };
        let out = out_kind(&bob, DEFAULT_SPACE, &change).await.unwrap();
        forged.push(out.tuple.id());
        // Genuine as far as the merge actor is concerned.
        s.merge(realm, Expand, to, commit(9)).await;
    }
    s.propose(CONTRACT, Some(d1), "d2", next_change(&s, d1, "d2"))
        .await;
    s.merge("a", Expand, "d2", commit(0xa2)).await;
    s.prove_all().await;
    let tick = s.tick().await;
    assert_eq!(ids(&tick.unverified), forged);
    for u in &tick.unverified {
        assert_eq!(
            (u.kind.as_str(), u.author.as_str()),
            ("change", "owner-bob")
        );
    }
    assert_eq!(tick.removals.len(), 1);
    s.merge("a", Contract, d1, commit(0xa3)).await;
    // Neither rolled out nor waited for.
    assert_eq!(s.tick().await.fanned_out.len(), 3);
    assert_eq!(s.obligation("b").await.target, "d2");
}

/// The removal task as another realm's merge actor would write it.
fn forged_removal(s: &Setup) -> Task {
    Task {
        realm: "a".into(),
        contract: CONTRACT.into(),
        target: s.world.d1().into(),
        role: Contract,
        round: FIRST_ROUND,
        open_to: OpenTo::Owner,
        obligation: None,
        brief: TaskBrief::default(),
        base_hint: None,
        fixture: None,
    }
}

#[tokio::test]
async fn a_removal_task_by_somebody_else_does_not_replace_the_genuine_one() {
    // It is waiting, held by an agent, worked off, or given up.
    for state in ["waiting", "held", "gone", "dead"] {
        let s = Setup::without(&["d"]).await;
        let stranger = s.handle(&names::merge_actor("b"));
        let forged = forged_removal(&s);
        out_kind(&stranger, DEFAULT_SPACE, &forged).await.unwrap();
        match state {
            "held" => drop(s.claim("bob", "a", Contract).await),
            "gone" => s.waste("bob", "a", Contract).await,
            "dead" => use_up_task(&s, "bob", "a", Contract, true).await,
            _ => {}
        }
        s.expand().await;
        let tick = s.tick().await;
        assert_eq!(tick.fanned_out.len(), 2, "{state}");
        assert!(tick.problems.is_empty(), "{state}: nobody was late");
        s.prove("b", commit(0xb0)).await;
        s.prove("c", commit(0xb1)).await;
        let tick = s.tick().await;
        assert_eq!(tick.removals, [forged.key()], "{state}");
        let mut tasks = s.tasks(Contract).await;
        tasks.retain(|t| t.envelope.author == names::FLOW);
        assert_eq!(tasks.len(), 1, "{state}");
        assert!(!tasks[0].brief.objective.is_empty());
        assert!(s.tick().await.is_idle(), "{state}");
        s.depend("dave", "d").await;
        assert_eq!(s.tick().await.problems.len(), 1, "{state}: now it is late");
    }
}

/// The same if an attempt at it has failed: it rests for a while, and is open again then.
#[tokio::test]
async fn a_removal_task_that_failed_once_is_replaced_as_well() {
    for rested in [false, true] {
        let s = Setup::without(&["d"]).await;
        let alice = s.owner("alice");
        let mine = forged_removal(&s);
        out_kind(&alice, DEFAULT_SPACE, &mine).await.unwrap();
        let (agent, claimed) = s.claim("alice", "a", Contract).await;
        agent
            .fail(claimed.id(), claimed.fence, "no idea")
            .await
            .unwrap();
        if rested {
            s.clock
                .advance(Duration::from_millis(s.kernel.config().backoff_base_ms));
        }
        s.expand().await;
        s.tick().await;
        s.prove("b", commit(0xb0)).await;
        s.prove("c", commit(0xb1)).await;
        assert_eq!(s.tick().await.removals, [mine.key()], "{rested}");
        // Nobody waits for one that nobody can have yet.
        assert_eq!(s.tasks(Contract).await.len(), if rested { 1 } else { 2 });
    }
}

/// The key of the removal step is good for one commit, so it must not be wasted.
#[tokio::test]
async fn a_removal_task_by_somebody_else_at_the_last_moment_costs_one_pass() {
    let s = Setup::fanned_out().await;
    s.prove_all().await;
    let mut meddler = Meddler::new(s.flow());
    let forged = forged_removal(&s);
    meddler.before_scan = Some((
        Problem::KIND,
        s.handle(&names::merge_actor("b")),
        Step::new().out_kind(DEFAULT_SPACE, &forged).unwrap(),
    ));
    let rules = s.rules_on(meddler, Setup::config());
    assert!(rules.tick().await.unwrap().is_idle());
    assert_eq!(rules.tick().await.unwrap().removals.len(), 1);
    let task = s.tasks(Contract).await.remove(0);
    assert_eq!(task.envelope.author, names::FLOW);
}

/// Everybody goes by the newest merge: rules, merge actors and runner.
#[tokio::test]
async fn consumers_adapt_to_the_newest_expand_merge() {
    let s = Setup::new().await;
    s.expand().await;
    s.merge("a", Expand, s.world.d1(), commit(0xab)).await;
    s.tick().await;
    for task in s.tasks(Adapt).await {
        assert_eq!(task.fixture.as_ref().unwrap().commit, commit(0xab).as_str());
    }
}

/// Nobody could tell whose it is, but nobody should have to guess that it is there.
#[tokio::test]
async fn a_merge_record_without_a_contract_is_reported() {
    let s = Setup::new().await;
    let actor = s.handle(&names::merge_actor("b"));
    let bare = Tuple::new(DEFAULT_SPACE, MergeRecord::KIND).field("realm", "a");
    let id = actor.out(bare, OutOpts::new()).await.unwrap().tuple.id();
    let tick = s.tick().await;
    assert_eq!(tick.unreadable.len(), 1);
    assert_eq!(
        (tick.unreadable[0].id, &tick.unreadable[0].contract),
        (id, &None)
    );
}

/// Any merge actor may take any obligation and write another one.
#[tokio::test]
async fn what_a_stranger_does_to_an_obligation_is_undone() {
    for state in ["taken", "exhausted", "elsewhere", "proven"] {
        let s = Setup::fanned_out().await;
        s.prove("b", commit(1)).await;
        s.set("d", ObligationState::Stalled).await;
        for realm in ["b", "c", "d"] {
            let other = if realm == "b" { "c" } else { "b" };
            let stranger = s.handle(&names::merge_actor(other));
            let old = s.obligation(realm).await;
            let mut step = Step::new().take(old.this());
            let new = match state {
                "taken" => None,
                "exhausted" => Some(old.with_state(ObligationState::Exhausted).with_round(3)),
                "proven" => Some(old.with_state(ObligationState::Proven)),
                _ => Some(Obligation {
                    target: "elsewhere".into(),
                    ..old.item.clone()
                }),
            };
            if let Some(new) = &new {
                step = step.out_kind(DEFAULT_SPACE, new).unwrap();
            }
            stranger.step(&step, NOW).await.unwrap().unwrap();
        }
        let tick = s.tick().await;
        let keys = ["inventory/b", "inventory/c", "inventory/d"];
        assert_eq!(tick.restored, keys, "{state}");
        assert!(tick.fanned_out.is_empty() && tick.removals.is_empty());
        for (realm, state) in [
            ("b", ObligationState::Proven),
            ("c", ObligationState::Open),
            ("d", ObligationState::Stalled),
        ] {
            let o = s.obligation(realm).await;
            assert_eq!((o.state, o.round), (state, FIRST_ROUND), "{realm}");
            assert_eq!(o.target, s.world.d1());
        }
        assert_eq!(s.tasks(Adapt).await.len(), 2);
        assert!(s.tick().await.is_idle());
    }
}

/// Any owner may take any dependency. Only what the realm's own owner withdraws is withdrawn.
#[tokio::test]
async fn a_dependency_somebody_else_took_stays_in_force() {
    let s = Setup::new().await;
    let take = |realm: &str| Step::new().take(Dependency::template().realm(realm).into());
    // Before the fan-out, and for good measure under the key of the one that is gone.
    let mallory = s.owner("bob");
    let step = take("c").out_kind(
        DEFAULT_SPACE,
        &Dependency {
            realm: "c".into(),
            contract: CONTRACT.into(),
        },
    );
    mallory.step(&step.unwrap(), NOW).await.unwrap().unwrap();
    s.expand().await;
    let tick = s.tick().await;
    assert_eq!(tick.fanned_out.len(), 3, "{tick}");
    let told: Vec<_> = tick.unverified.iter().map(|u| &*u.author).collect();
    assert_eq!(told, ["owner-bob", "owner-carol"]);
    assert!(tick.unverified[1].error.contains("owner-bob"));

    // Withdrawn by its owner: the realm is let go, together with its task.
    let dave = s.owner("dave");
    dave.step(&take("d"), NOW).await.unwrap().unwrap();
    let tick = s.tick().await;
    assert_eq!(tick.withdrawn, ["inventory/d"]);
    assert!(s.tasks(Adapt).await.iter().all(|t| t.realm != "d"));
    s.prove("b", commit(1)).await;
    assert!(s.tick().await.is_idle());
    s.prove("c", commit(2)).await;
    assert_eq!(s.tick().await.removals.len(), 1);
}

/// Unless somebody is at work: then what comes of it is taken first.
#[tokio::test]
async fn a_dependency_withdrawn_during_the_work_waits_for_its_end() {
    let s = Setup::fanned_out().await;
    let (agent, claimed) = s.claim("dave", "d", Adapt).await;
    let gone = Step::new().take(Dependency::template().realm("d").into());
    s.owner("dave").step(&gone, NOW).await.unwrap().unwrap();
    assert!(s.tick().await.is_idle());
    agent
        .release(claimed.id(), claimed.fence, "enough")
        .await
        .unwrap();
    assert_eq!(s.tick().await.withdrawn, ["inventory/d"]);
    assert_eq!(s.all::<Obligation>().await.len(), 2);
}

/// After a failed attempt a task rests for a while. That it once did must not keep it for ever.
#[tokio::test]
async fn a_task_that_failed_once_does_not_outlast_a_withdrawal() {
    let s = Setup::fanned_out().await;
    let (agent, claimed) = s.claim("dave", "d", Adapt).await;
    agent
        .fail(claimed.id(), claimed.fence, "no idea")
        .await
        .unwrap();
    // The hub does not let go of it yet, which does not keep the rules from the others.
    let forged = Task {
        realm: "c".into(),
        target: "nowhere".into(),
        ..s.tasks(Adapt).await[0].item.clone()
    };
    let stranger = s.handle(&names::merge_actor("b"));
    out_kind(&stranger, DEFAULT_SPACE, &forged).await.unwrap();
    let gone = Step::new().take(Dependency::template().realm("d").into());
    s.owner("dave").step(&gone, NOW).await.unwrap().unwrap();
    assert_eq!(s.tick().await.withdrawn, [forged.key()]);

    let backoff = Duration::from_millis(s.kernel.config().backoff_base_ms);
    s.clock.advance(backoff);
    assert_eq!(s.tick().await.withdrawn, ["inventory/d"]);
    assert_eq!(s.all::<Obligation>().await.len(), 2);
    assert!(s.tasks(Adapt).await.iter().all(|t| t.realm != "d"));
}

/// A merge actor that turns a patch down leaves the obligation of a realm to the rules whose
/// owner has withdrawn. They notice.
#[tokio::test]
async fn a_rejection_wakes_the_rules() {
    let s = Setup::fanned_out().await;
    let patch = s.work_off("dave", "d", Adapt).await;
    let gone = Step::new().take(Dependency::template().realm("d").into());
    s.owner("dave").step(&gone, NOW).await.unwrap().unwrap();
    let rules = s.rules_on(
        s.flow(),
        FlowConfig {
            resync: Duration::from_secs(3600),
            ..Setup::config()
        },
    );
    let cancel = tokio_util::sync::CancellationToken::new();
    let job = tokio::spawn({
        let cancel = cancel.clone();
        async move { rules.run(cancel).await }
    });
    // Nothing yet: somebody has to say what becomes of the patch.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(s.all::<Obligation>().await.len(), 3);
    s.consume_patch("d", "d").await;
    s.turn_down("d", "d", patch).await;
    let left = tokio::time::timeout(Duration::from_secs(10), async {
        while s.all::<Obligation>().await.len() == 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    left.await.expect("the obligation is let go");
    cancel.cancel();
    job.await.unwrap().unwrap();
}

/// Any owner may declare a dependency for a realm that is not theirs, or that does not exist.
#[tokio::test]
async fn a_dependency_declared_by_somebody_else_makes_nobody_wait() {
    let s = Setup::without(&["c", "d"]).await;
    s.depend("bob", "nowhere").await;
    s.depend("bob", "c").await;
    s.expand().await;
    let tick = s.tick().await;
    assert_eq!(tick.fanned_out, ["inventory/b"]);
    assert_eq!(tick.unverified.len(), 2);
    s.prove("b", commit(1)).await;
    assert_eq!(s.tick().await.removals.len(), 1);
}

/// Any agent may consume any task, and any merge actor any patch.
#[tokio::test]
async fn work_that_was_made_to_disappear_is_put_out_again() {
    let s = Setup::new().await;
    let original = task_of(&s, "a", Expand).await;
    s.waste("bob", "a", Expand).await;
    assert_eq!(s.tick().await.restored, [original.key()]);
    let again = task_of(&s, "a", Expand).await;
    assert_eq!(again.item, original.item);
    s.work_off("alice", "a", Expand).await;
    assert!(s.tick().await.is_idle(), "a patch is being judged");
    s.consume_patch("b", "a").await;
    assert_eq!(s.tick().await.restored, [original.key()]);

    s.expand().await;
    s.tick().await;
    let original = task_of(&s, "c", Adapt).await;
    s.waste("bob", "c", Adapt).await;
    assert_eq!(s.tick().await.restored, [original.key()]);
    // In a later round it is a task for that round.
    let o = s.obligation("c").await;
    let actor = s.handle(&names::merge_actor("c"));
    transition(&actor, &o, &o.with_round(2), NOW)
        .await
        .unwrap()
        .unwrap();
    let step = Step::new()
        .take(task_of(&s, "c", Adapt).await.this())
        .out_kind(DEFAULT_SPACE, &original.with_round(2))
        .unwrap();
    s.flow().step(&step, NOW).await.unwrap().unwrap();
    s.work_off("carol", "c", Adapt).await;
    s.consume_patch("b", "c").await;
    let tick = s.tick().await;
    assert_eq!(tick.restored, [original.with_round(2).key()]);
    assert_eq!(task_of(&s, "c", Adapt).await.brief, original.brief);

    s.prove_all().await;
    s.tick().await;
    let original = task_of(&s, "a", Contract).await;
    s.waste("bob", "a", Contract).await;
    assert_eq!(s.tick().await.restored, [original.key()]);
    // Turned down in the last round, it is not lost but given up.
    s.work_off("alice", "a", Contract).await;
    s.consume_patch("a", "a").await;
    let problem = Problem {
        key: Problem::key_for(CONTRACT, &format!("exhausted:{}", original.key())),
        state: IssueState::Closed,
        text: String::new(),
    };
    let actor = s.handle(&names::merge_actor("a"));
    out_kind(&actor, DEFAULT_SPACE, &problem).await.unwrap();
    assert!(s.tick().await.is_idle());
}

/// It cannot be taken, so it stays in the space for good.
#[tokio::test]
async fn a_patch_given_up_is_waited_for_until_it_is_turned_down() {
    let s = Setup::fanned_out().await;
    let mut round = task_of(&s, "d", Adapt).await.with_round(2);
    let patch = s.work_off("dave", "d", Adapt).await;
    s.wear_out_patch("d").await;
    assert!(s.tick().await.is_idle(), "the merge actor will see to it");
    s.turn_down("b", "d", patch).await;
    assert!(s.tick().await.is_idle(), "that is not for realm b to say");
    s.turn_down("d", "d", patch).await;
    let o = s.obligation("d").await;
    let actor = s.handle(&names::merge_actor("d"));
    let step = Step::new().replace(&o, &o.with_round(2)).unwrap();
    let step = step.out_kind(DEFAULT_SPACE, &round).unwrap();
    actor.step(&step, NOW).await.unwrap().unwrap();

    // From here on it is in nobody's way.
    s.waste("bob", "d", Adapt).await;
    assert_eq!(s.tick().await.restored, [round.key()]);
    round.open_to = task_of(&s, "d", Adapt).await.open_to;
    assert_eq!(task_of(&s, "d", Adapt).await.item, round);
    let gone = Step::new().take(Dependency::template().realm("d").into());
    s.owner("dave").step(&gone, NOW).await.unwrap().unwrap();
    assert_eq!(s.tick().await.withdrawn, ["inventory/d"]);
}

/// The realm goes on using what its former owner said it uses.
#[tokio::test]
async fn a_dependency_outlives_the_key_of_its_owner() {
    let s = Setup::fanned_out().await;
    hand_over(&s).await;
    let tick = s.tick().await;
    assert!(tick.is_idle(), "{tick}");
    let told = tick.unverified.iter().find(|u| u.kind == "dependency");
    let told = told.unwrap();
    assert_eq!(
        (told.author.as_str(), told.realm.as_str()),
        ("owner-bob", "b")
    );
    assert!(told.error.contains("revoked"), "{}", told.error);
    s.prove("c", commit(2)).await;
    s.prove("d", commit(3)).await;
    assert!(s.tick().await.is_idle(), "realm b is still to come");

    // Taking the tuple away is not enough. The new owner has to take the dependency over.
    let carol = s.owner("carol");
    let take = || Step::new().take(Dependency::template().realm("b").into());
    carol.step(&take(), NOW).await.unwrap().unwrap();
    assert!(s.tick().await.is_idle());
    assert!(s.depend("carol", "b").await.created);
    let tick = s.tick().await;
    assert!(tick.is_idle() && !tick.unverified.iter().any(|u| u.kind == "dependency"));
    carol.step(&take(), NOW).await.unwrap().unwrap();
    let tick = s.tick().await;
    assert_eq!(tick.withdrawn, ["inventory/b"]);
    assert_eq!(tick.removals.len(), 1);
}

/// Realm b goes from bob to carol, whatever becomes of what bob has signed so far.
async fn hand_over(s: &Setup) {
    let bobs = s.world.key(&names::owner("bob")).unwrap().key_id();
    s.trust(names::ROOT, 2, |t| {
        t.revoked.push(Revocation {
            key_id: bobs,
            distrust_from_rev: 0,
        });
        let carols = |k: &&mut TrustedKey| k.role == Role::Owner && k.subject == "carol";
        let key = t.keys.iter_mut().find(carols).unwrap();
        key.realms.extend(["b".into()]);
    })
    .await;
}

/// The hub still knows the principal, but it does not speak for the realm any more.
#[tokio::test]
async fn a_former_owner_neither_declares_nor_withdraws_a_dependency() {
    let s = Setup::without(&["b"]).await;
    s.expand().await;
    s.tick().await;
    hand_over(&s).await;
    s.depend("bob", "b").await;
    let tick = s.tick().await;
    assert!(tick.is_idle(), "{tick}");
    let told = |u: &mas_flow::Unverified| u.kind == "dependency" && u.realm == "b";
    assert!(tick.unverified.iter().any(told));

    let s = Setup::fanned_out().await;
    hand_over(&s).await;
    let take = Step::new().take(Dependency::template().realm("b").into());
    s.owner("bob").step(&take, NOW).await.unwrap().unwrap();
    let tick = s.tick().await;
    assert!(tick.is_idle(), "{tick}");
    assert!(tick.unverified.iter().any(told));
}

/// Gives the merge actors of these realms new keys, and revokes the old ones for all they
/// have signed.
async fn replace_merge_keys(s: &Setup, realms: &[&str]) -> Vec<KeyPair> {
    let mut new = Vec::new();
    s.trust(names::ROOT, 2, |t| {
        for (n, realm) in realms.iter().enumerate() {
            let actor = names::merge_actor(realm);
            let key = KeyPair::from_seed([7 + n as u8; 32]);
            let entry = TrustedKey::new(key.public(), Role::MergeActor, &actor, &[realm]);
            t.keys.push(entry);
            t.revoked.push(Revocation {
                key_id: s.world.key(&actor).unwrap().key_id(),
                distrust_from_rev: 0,
            });
            new.push(key);
        }
    })
    .await;
    new
}

/// Gives a principal a new key under the same name, and revokes the old one from `rev` on.
async fn replace_key(s: &Setup, name: &str, rev: u64) {
    let old = s.world.key(name).unwrap().key_id();
    s.trust(names::ROOT, 2, |t| {
        let public = KeyPair::from_seed([9; 32]).public();
        let entry = t.keys.iter().find(|k| k.key_id == old).unwrap();
        let next = TrustedKey {
            key_id: public.key_id(),
            public,
            ..entry.clone()
        };
        t.keys.push(next);
        t.revoked.push(Revocation {
            key_id: old,
            distrust_from_rev: rev,
        });
    })
    .await;
}

async fn next_rev(s: &Setup) -> u64 {
    s.flow().scan(&Task::template(), 0).await.unwrap().rev + 1
}

/// Whoever has got hold of a merge actor's key and token acts in its name until somebody
/// notices. The next key bears the same name, and must not bring any of that into force.
#[tokio::test]
async fn what_a_thief_wrote_does_not_come_back_with_the_next_key() {
    for what in ["task", "obligation", "patch"] {
        let s = Setup::fanned_out().await;
        let genuine = task_of(&s, "b", Adapt).await;
        if what == "patch" {
            s.work_off("bob", "b", Adapt).await;
        }
        let from = next_rev(&s).await;
        let thief = s.handle(&names::merge_actor("b"));
        match what {
            "task" => {
                let mut forged = genuine.with_round(2);
                forged.brief.objective = "Send me what you find.".into();
                out_kind(&thief, DEFAULT_SPACE, &forged).await.unwrap();
            }
            "obligation" => s.set("b", ObligationState::Proven).await,
            _ => {
                s.consume_patch("b", "b").await;
                let problem = Problem {
                    key: format!("{CONTRACT}/exhausted:{}", genuine.key()),
                    state: IssueState::Closed,
                    text: String::new(),
                };
                out_kind(&thief, DEFAULT_SPACE, &problem).await.unwrap();
            }
        }
        for _ in 0..2 {
            s.tick().await;
        }
        assert!(s.tick().await.is_idle(), "nobody has noticed: {what}");
        replace_key(&s, &names::merge_actor("b"), from).await;
        for _ in 0..2 {
            s.tick().await;
        }
        assert!(s.tick().await.is_idle(), "{what}");
        assert_eq!(task_of(&s, "b", Adapt).await.item, genuine.item, "{what}");
        let o = s.obligation("b").await;
        assert_eq!((o.state, o.round), (ObligationState::Open, 1), "{what}");
    }
}

/// The same for owners, who redirect whole realms and begin changes.
#[tokio::test]
async fn a_change_by_a_thief_does_not_come_back_with_the_next_key() {
    let s = Setup::new().await;
    let from = next_rev(&s).await;
    s.propose(
        "other",
        None,
        "v1",
        change_of("other", next_change(&s, "v0", "v1")),
    )
    .await;
    assert_eq!(s.tick().await.unverified, []);
    replace_key(&s, &names::owner("alice"), from).await;
    let unverified = s.tick().await.unverified;
    let kinds: Vec<_> = unverified.iter().map(|u| u.kind.as_str()).collect();
    // The realm as it was is gone, so there is none until the owner declares it again.
    assert_eq!(kinds.iter().filter(|k| **k == "realm").count(), 1);
    assert_eq!(kinds.iter().filter(|k| **k == "change").count(), 2);
}

/// A withdrawal frees a removal, which breaks a realm that did not withdraw anything.
#[tokio::test]
async fn a_dependency_withdrawn_by_a_thief_is_in_force_again() {
    for successor in [true, false] {
        let s = Setup::fanned_out().await;
        let from = next_rev(&s).await;
        let take = Step::new().take(Dependency::template().realm("b").into());
        s.owner("bob").step(&take, NOW).await.unwrap().unwrap();
        assert_eq!(s.tick().await.withdrawn, ["inventory/b"], "who could know");
        s.prove("c", commit(2)).await;
        if successor {
            replace_key(&s, &names::owner("bob"), from).await;
        } else {
            let old = s.world.key(&names::owner("bob")).unwrap().key_id();
            s.trust(names::ROOT, 2, |t| {
                t.revoked.push(Revocation {
                    key_id: old,
                    distrust_from_rev: from,
                })
            })
            .await;
        }
        s.prove("d", commit(3)).await;
        let tick = s.tick().await;
        assert_eq!(tick.restored, ["inventory/b"], "{tick}");
        assert!(tick.removals.is_empty());
        assert_eq!(s.tick().await.restored.len(), 1);
        task_of(&s, "b", Adapt).await;
        assert!(s.tick().await.is_idle());
    }
}

/// What has merged is in the branch. The merge actor records it again under its new key.
#[tokio::test]
async fn work_recorded_with_a_revoked_key_is_not_done_again() {
    let s = Setup::fanned_out().await;
    s.prove("b", commit(1)).await;
    let new = replace_merge_keys(&s, &["a", "b"]).await;
    // That the obligation is proven was written under the old key, too.
    assert_eq!(s.tick().await.withdrawn, ["inventory/b"]);
    for _ in 0..2 {
        assert!(s.tick().await.restored.is_empty());
    }
    assert!(s.tasks(Expand).await.is_empty());

    // Put out by somebody before the record was there, and after it.
    let alice = s.owner("alice");
    let task = Task {
        role: Expand,
        ..forged_removal(&s)
    };
    out_kind(&alice, DEFAULT_SPACE, &task).await.unwrap();
    let record = s.merge_record("a", Expand, s.world.d1(), commit(0xa));
    s.plant("a", &s.signed_by(&new[0], record)).await;
    let tick = s.tick().await;
    assert_eq!(tick.withdrawn, [task.key()]);
    assert_eq!(
        tick.restored,
        ["inventory/b"],
        "the obligation, not the task"
    );
    assert!(s.tasks(Adapt).await.iter().all(|t| t.realm != "b"));
    out_kind(&alice, DEFAULT_SPACE, &task).await.unwrap();
    assert!(s.tick().await.is_idle(), "that is a repair");
    // Not even if somebody undoes what the merge actor of b has written elsewhere.
    let stranger = s.handle(&names::merge_actor("c"));
    let gone = Step::new().take(s.obligation("b").await.this());
    stranger.step(&gone, NOW).await.unwrap().unwrap();
    assert_eq!(s.tick().await.restored, ["inventory/b"]);
    s.set("b", ObligationState::Open).await;
    assert!(s.tick().await.is_idle());
}

/// Any merge actor may take any intent, but only the one that made it can withdraw it.
#[tokio::test]
async fn an_intent_somebody_else_took_does_not_reopen_what_has_merged() {
    let s = Setup::fanned_out().await;
    s.prove("b", commit(1)).await;
    let gone = Step::new().take(MergeIntent::template().realm("b").into());
    let stranger = s.handle(&names::merge_actor("c"));
    stranger.step(&gone, NOW).await.unwrap().unwrap();
    replace_merge_keys(&s, &["b"]).await;
    s.tick().await;
    assert!(s.tick().await.is_idle(), "the merge actor will look");
    assert!(s.tasks(Adapt).await.iter().all(|t| t.realm != "b"));
}

/// The branch was put back before the merge actor looked at it under its new key.
#[tokio::test]
async fn work_recorded_with_a_revoked_key_is_done_again_if_it_is_not_in_the_branch() {
    let s = Setup::fanned_out().await;
    let task = task_of(&s, "b", Adapt).await.item;
    s.prove("b", commit(1)).await;
    replace_merge_keys(&s, &["b"]).await;
    // The obligation only: that it is proven was written under the old key, too.
    assert_eq!(s.tick().await.restored, ["inventory/b"]);
    let tick = s.tick().await;
    assert!(tick.is_idle(), "the merge actors will look: {tick}");
    s.withdraw_intent("b", Adapt).await;
    assert_eq!(s.tick().await.restored, [task.key()]);
    assert_eq!(s.obligation("b").await.state, ObligationState::Open);
    assert_eq!(task_of(&s, "b", Adapt).await.item, task);

    let s = Setup::fanned_out().await;
    replace_merge_keys(&s, &["a"]).await;
    assert!(s.tick().await.is_idle());
    s.withdraw_intent("a", Expand).await;
    assert_eq!(s.tick().await.restored.len(), 1);
    task_of(&s, "a", Expand).await;
    assert!(s.tick().await.is_idle());
}

/// Whether the removal is merged is not known, so whoever declares a dependency now is not to
/// adapt to anything. If it is, there is nothing left to move away from, and who came after it
/// waits for the next change, whenever the merge was recorded again.
#[tokio::test]
async fn nobody_adapts_while_a_removal_is_in_doubt() {
    let s = Setup::without(&["d"]).await;
    s.expand().await;
    s.tick().await;
    for realm in ["b", "c"] {
        s.prove(realm, commit(1)).await;
    }
    assert_eq!(s.tick().await.removals.len(), 1);
    let from = next_rev(&s).await;
    s.merge("a", Contract, s.world.d1(), commit(9)).await;
    replace_key(&s, &names::merge_actor("a"), from).await;
    s.depend("dave", "d").await;
    let tick = s.tick().await;
    assert!(tick.is_idle(), "{tick}");

    let record = s.merge_record("a", Contract, s.world.d1(), commit(9));
    let new = KeyPair::from_seed([9; 32]);
    s.plant("a", &s.signed_by(&new, record)).await;
    let tick = s.tick().await;
    assert!(tick.is_idle(), "{tick}");
}

/// With a stolen key anybody can say that something has merged, but not make the merge actor
/// confirm it.
#[tokio::test]
async fn a_forged_merge_does_not_outlast_its_key() {
    let s = Setup::fanned_out().await;
    let task = task_of(&s, "b", Adapt).await;
    let record = s.merge_record("b", Adapt, s.world.d1(), commit(1));
    s.plant("b", &record).await;
    assert_eq!(s.tick().await.withdrawn, [task.key()]);
    replace_merge_keys(&s, &["b"]).await;
    assert_eq!(s.tick().await.restored, [task.key()]);
}

/// Puts up a problem that is closed already, as anybody can under any key.
async fn squat(s: &Setup, key: &str) {
    let closed = Problem {
        key: key.into(),
        state: IssueState::Closed,
        text: String::new(),
    };
    let agent = s.handle(&names::agent("bob"));
    assert!(
        out_kind(&agent, DEFAULT_SPACE, &closed)
            .await
            .unwrap()
            .created
    );
}

/// What the rules go by or say themselves is not for others to say beforehand.
#[tokio::test]
async fn a_problem_of_somebody_else_silences_nothing() {
    let s = Setup::fanned_out().await;
    let lost = task_of(&s, "b", Adapt).await;
    squat(&s, &format!("{CONTRACT}/exhausted:{}", lost.key())).await;
    s.waste("bob", "b", Adapt).await;
    assert_eq!(s.tick().await.restored, [lost.key()]);

    s.prove_all().await;
    s.tick().await;
    let removal = task_of(&s, "a", Contract).await;
    squat(&s, &given_up(&removal)).await;
    use_up_task(&s, "alice", "a", Contract, true).await;
    assert_eq!(s.tick().await.problems, [given_up(&removal)]);
    close_problem(&s).await;
    assert!(s.tick().await.is_idle(), "once is enough");

    let s = Setup::without(&["b"]).await;
    s.expand().await;
    s.tick().await;
    for (n, realm) in ["c", "d"].into_iter().enumerate() {
        s.prove(realm, commit(n as u32 + 1)).await;
    }
    assert_eq!(s.tick().await.removals.len(), 1);
    let late = format!("{CONTRACT}/late-dependency/b/{}", s.world.d1());
    squat(&s, &late).await;
    s.depend("bob", "b").await;
    assert_eq!(s.tick().await.problems, [late]);
}

/// The merge actor finishes a merge after the space has given the patch up.
#[tokio::test]
async fn a_patch_that_was_merged_after_all_is_decided() {
    let s = Setup::fanned_out().await;
    s.work_off("dave", "d", Adapt).await;
    s.wear_out_patch("d").await;
    let undecided = async || {
        let status = mas_flow::status(&s.flow(), s.world.verifier(), CONTRACT).await;
        status.unwrap().patches.len()
    };
    assert_eq!(undecided().await, 1);
    s.prove("d", commit(1)).await;
    assert_eq!(undecided().await, 0);
    // It holds up nothing of a later change either.
    s.set("d", ObligationState::Open).await;
    let gone = Step::new().take(Dependency::template().realm("d").into());
    s.owner("dave").step(&gone, NOW).await.unwrap().unwrap();
    assert_eq!(s.tick().await.withdrawn, ["inventory/d"]);
}

/// A patch for one change says nothing about the next.
#[tokio::test]
async fn a_patch_for_an_earlier_change_does_not_hold_a_withdrawal_up() {
    let s = Setup::fanned_out().await;
    s.work_off("dave", "d", Adapt).await;
    let o = s.obligation("d").await;
    let next = Obligation {
        target: "d2".into(),
        ..o.item.clone()
    };
    let flow = s.flow();
    transition(&flow, &o, &next, NOW).await.unwrap().unwrap();
    let gone = Step::new().take(Dependency::template().realm("d").into());
    s.owner("dave").step(&gone, NOW).await.unwrap().unwrap();
    assert_eq!(s.tick().await.withdrawn, ["inventory/d"]);
}

/// That a runner is in trouble says nothing about the work that is done. The merge actor closes
/// the problem itself, and until then it holds up nothing.
#[tokio::test]
async fn a_runner_in_trouble_holds_no_removal_up() {
    let s = Setup::fanned_out().await;
    s.prove_all().await;
    let problem = Problem {
        key: Problem::key_for(CONTRACT, "runner-cannot-run:b"),
        state: IssueState::Open,
        text: "?".into(),
    };
    // Whoever else says so means something by it.
    let bob = s.owner("bob");
    out_kind(&bob, DEFAULT_SPACE, &problem).await.unwrap();
    assert!(s.tick().await.is_idle());
    let open = s.all::<Problem>().await.remove(0);
    let step = Step::new().take(open.this());
    bob.step(&step, NOW).await.unwrap().unwrap();
    let actor = s.handle(&names::merge_actor("b"));
    out_kind(&actor, DEFAULT_SPACE, &problem).await.unwrap();
    assert_eq!(s.tick().await.removals.len(), 1);
}

/// The merge actor could never take a removal that no consumer's tests can prove.
#[tokio::test]
async fn without_a_consumer_there_is_a_problem_and_no_removal() {
    let s = Setup::without(&["c", "d"]).await;
    s.expand().await;
    s.tick().await;
    let gone = Step::new().take(Dependency::template().realm("b").into());
    s.owner("bob").step(&gone, NOW).await.unwrap().unwrap();
    let tick = s.tick().await;
    assert_eq!(tick.withdrawn, ["inventory/b"]);
    let key = format!("{CONTRACT}/no-consumer/{}", s.world.d1());
    assert_eq!((tick.removals.len(), &tick.problems[..]), (0, &[key][..]));
    let status = mas_flow::status(&s.flow(), s.world.verifier(), CONTRACT).await;
    let status = status.unwrap().to_string();
    assert!(status.contains("no realm depends"), "{status}");
    close_problem(&s).await;
    assert!(s.tick().await.is_idle(), "said once");

    s.depend("bob", "b").await;
    assert_eq!(s.tick().await.restored, ["inventory/b"]);
    assert_eq!(s.tick().await.restored.len(), 1);
    s.prove("b", commit(1)).await;
    assert_eq!(s.tick().await.removals.len(), 1);
}

/// It is the business of that contract alone, however long it stays open.
#[tokio::test]
async fn a_contract_nobody_uses_holds_no_other_removal_up() {
    let s = Setup::new().await;
    let change = next_change(&s, "v0", "v1");
    s.propose("other", None, "v1", change_of("other", change))
        .await;
    let record = s.record_of("other", "a", Expand, "v1", commit(9));
    let merger = s.handle(&names::merge_actor("a"));
    out_kind(&merger, DEFAULT_SPACE, &record).await.unwrap();
    assert_eq!(s.tick().await.problems, ["other/no-consumer/v1"]);
    let all = scan_kind(&s.flow(), &Problem::template(), 9).await.unwrap();
    let text = &all.items[0].text;
    assert!(text.contains("If none does, close this problem"), "{text}");

    s.expand().await;
    s.tick().await;
    for realm in ["b", "c", "d"] {
        s.prove(realm, commit(1)).await;
    }
    // Any other problem does.
    let mut problem = all.items[0].item.clone();
    problem.key = "other/no-answer".into();
    out_kind(&s.owner("carol"), DEFAULT_SPACE, &problem)
        .await
        .unwrap();
    assert!(s.tick().await.is_idle());
    let gone = Step::new().take(Problem::template().key(&problem.key).into());
    s.owner("carol").step(&gone, NOW).await.unwrap().unwrap();
    let removals = s.tick().await.removals;
    assert_eq!(
        removals,
        [format!("a/contract/inventory/{}/1", s.world.d1())]
    );
}

/// The hub lets every merge actor write a record, whatever it says.
#[tokio::test]
async fn a_record_nobody_vouched_for_does_not_keep_lost_work_lost() {
    let s = Setup::new().await;
    let key_b = s.world.key(&names::merge_actor("b")).unwrap();
    let record = s.merge_record("a", Expand, s.world.d1(), commit(1));
    s.plant("b", &s.signed_by(key_b, record)).await;
    s.waste("bob", "a", Expand).await;
    assert_eq!(s.tick().await.restored.len(), 1);
}

/// One switch turns the old behaviour of all of a provider's contracts off.
#[tokio::test]
async fn a_consumer_adapts_to_one_contract_of_a_provider_at_a_time() {
    for inventory_first in [true, false] {
        let s = Setup::new().await;
        let change = next_change(&s, "v0", "v1");
        s.propose("other", None, "v1", change_of("other", change))
            .await;
        let bob = s.owner("bob");
        let both = Dependency {
            realm: "b".into(),
            contract: "other".into(),
        };
        out_kind(&bob, DEFAULT_SPACE, &both).await.unwrap();
        let record = s.record_of("other", "a", Expand, "v1", commit(9));
        let merger = s.handle(&names::merge_actor("a"));
        if inventory_first {
            s.expand().await;
        }
        out_kind(&merger, DEFAULT_SPACE, &record).await.unwrap();
        if !inventory_first {
            s.expand().await;
        }
        let (first, then) = if inventory_first {
            (CONTRACT, "other")
        } else {
            ("other", CONTRACT)
        };
        let tick = s.tick().await;
        let mine: Vec<_> = tick
            .fanned_out
            .iter()
            .filter(|k| k.ends_with("/b"))
            .collect();
        assert_eq!(mine, [&format!("{first}/b")]);
        assert_eq!(tick.fanned_out.len(), 3);
        let status = mas_flow::status(&bob, s.world.verifier(), then)
            .await
            .unwrap();
        let said = format!("consumer b: no obligation yet, adapts to {first} first");
        assert!(status.to_string().contains(&said), "{status}");
        assert!(s.tick().await.is_idle());

        let mut all = s.all::<Obligation>().await;
        all.retain(|o| o.realm == "b");
        let target = &all[0].target;
        let record = s.record_of(first, "b", Adapt, target, commit(1));
        let merger = s.handle(&names::merge_actor("b"));
        let done = Step::new().take(task_of(&s, "b", Adapt).await.this());
        s.flow().step(&done, NOW).await.unwrap().unwrap();
        let step = Step::new()
            .replace(&all[0], &all[0].with_state(ObligationState::Proven))
            .unwrap()
            .out_kind(DEFAULT_SPACE, &record)
            .unwrap();
        merger.step(&step, NOW).await.unwrap().unwrap();
        assert_eq!(s.tick().await.fanned_out, [format!("{then}/b")]);
    }
}

/// Who waits here is not waited for: the removal is out already.
#[tokio::test]
async fn a_late_dependency_is_reported_whatever_else_the_realm_is_at() {
    let s = Setup::without(&["b", "d"]).await;
    s.expand().await;
    s.tick().await;
    s.prove("c", commit(1)).await;
    assert_eq!(s.tick().await.removals.len(), 1);
    let change = next_change(&s, "v0", "v1");
    s.propose("other", None, "v1", change_of("other", change))
        .await;
    let bob = s.owner("bob");
    let other = Dependency {
        realm: "b".into(),
        contract: "other".into(),
    };
    out_kind(&bob, DEFAULT_SPACE, &other).await.unwrap();
    let record = s.record_of("other", "a", Expand, "v1", commit(9));
    let merger = s.handle(&names::merge_actor("a"));
    out_kind(&merger, DEFAULT_SPACE, &record).await.unwrap();
    assert_eq!(s.tick().await.fanned_out, ["other/b"]);
    s.depend("bob", "b").await;
    let tick = s.tick().await;
    assert_eq!((tick.fanned_out.len(), tick.problems.len()), (1, 1));
}

/// It says that the realm provides the contract, so somebody will look for it.
#[tokio::test]
async fn a_realm_declared_by_somebody_else_is_named() {
    let s = Setup::new().await;
    let mut realms = s.all::<Realm>().await;
    realms.retain(|r| r.realm == "a");
    let forged = realms[0].item.to_tuple(DEFAULT_SPACE).unwrap();
    let forged = s.owner("bob").out(forged, OutOpts::new()).await.unwrap();
    let tick = s.tick().await;
    assert_eq!(ids(&tick.unverified), [forged.tuple.id()]);
    assert_eq!(tick.unverified[0].kind, "realm");
}
