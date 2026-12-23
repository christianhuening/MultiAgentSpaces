//! Single passes of the rules, stepped by hand.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use common::{commit, Setup, NOW, STALL};
use mas_core::*;
use mas_demo::{names, CONTRACT};
use mas_flow::{FlowConfig, Rules, FIRST_ROUND};
use mas_kernel::Handle;
use mas_trust::TaskRole::{Adapt, Contract, Expand};
use mas_vocab::kinds::{Change, *};
use mas_vocab::{out_kind, scan_kind, transition, Kind, StepExt, DEFAULT_SPACE};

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
        assert_eq!((o.state, o.round), (ObligationState::Open, 0));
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

    // The old behaviour is gone: only the problem is left. It is raised once, also after
    // it was closed, and also if all that is left of the removal task is history.
    s.work_off("alice", "a", Contract).await;
    s.merge("a", Contract, s.world.d1(), commit(2)).await;
    s.depend("dave", "d").await;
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
    let rules = Rules::new(s.flow(), config);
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
    s.set("c", ObligationState::Waived).await;
    for state in [
        ObligationState::Open,
        ObligationState::Stalled,
        ObligationState::Exhausted,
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
        "b: proven, merged as {}\nc: waived by its owner, not proven\nd: proven, merged as {}\n",
        commit(0xb),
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
    let rules = Rules::new(meddler, Setup::config());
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
        let rules = Rules::new(meddler, Setup::config());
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
    assert_eq!(tick.removals, [format!("a/contract/inventory/{d1}/0")]);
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
    assert_eq!(s.tick().await.removals, ["a/contract/inventory/d2/0"]);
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
    let record = MergeRecord {
        contract: "other".into(),
        ..s.merge_record("a", Expand, "v2", commit(1))
    };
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
    let rules = Rules::new(s.flow(), FlowConfig::default());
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
    let agent = s.handle(&names::agent("bob"));
    let live = Task::template().realm("b").role(Adapt);
    while agent.rd(&live, NOW).await.unwrap().is_some() {
        let ttl = Duration::from_secs(120);
        if agent.claim(&live, ttl, NOW).await.unwrap().is_some() {
            s.clock.advance(ttl);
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
    let rules = Rules::new(s.flow(), config);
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
    let rules = Rules::new(s.flow(), config);
    let key = s.tasks(Adapt).await[0].key();
    wear_out(&s).await;
    assert_eq!(rules.tick().await.unwrap().stalled.len(), 1);
    wear_out(&s).await;
    let tick = rules.tick().await.unwrap();
    assert_eq!(tick.problems, [format!("{CONTRACT}/given-up:{key}")]);
    assert!(tick.stalled.is_empty());
    assert!(rules.tick().await.unwrap().is_idle());

    let problem = s.all::<Problem>().await.remove(0);
    let closed = Problem {
        state: IssueState::Closed,
        ..problem.item.clone()
    };
    let alice = s.owner("alice");
    transition(&alice, &problem, &closed, NOW)
        .await
        .unwrap()
        .unwrap();
    assert!(rules.tick().await.unwrap().is_idle());

    // Settled in the meantime: a task given up is of no interest.
    s.prove_all().await;
    assert_eq!(rules.tick().await.unwrap().removals.len(), 1);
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
    let rules = Rules::new(meddler, config);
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
    let rules = Rules::new(meddler, Setup::config());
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
    let record = scan_kind(&s.flow(), &MergeRecord::template(), 1)
        .await
        .unwrap();
    let record = MergeRecord {
        contract: "big".into(),
        target: "v1".into(),
        candidate: commit(9),
        ..record.items[0].item.clone()
    };
    let merger = s.handle(&names::merge_actor("a"));
    out_kind(&merger, DEFAULT_SPACE, &record).await.unwrap();

    let tick = s.rules().tick().await.unwrap();
    assert_eq!(tick.fanned_out.len(), 3);
    assert_eq!(tick.failures.len(), 1, "{tick}");
    assert!(tick.failures[0].contains("limit"), "{tick}");
}
