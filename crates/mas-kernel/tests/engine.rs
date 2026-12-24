//! Semantics of single operations, on the synchronous engine under virtual time.

use std::sync::Arc;
use std::time::Duration;

use mas_core::*;
use mas_kernel::{Config, Engine, Limits, Location, ManualClock};
use serde_json::json;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn t(kind: &str) -> Template {
    Template::new("s", kind)
}

fn tuple(kind: &str) -> Tuple {
    Tuple::new("s", kind)
}

struct Fixture {
    clock: Arc<ManualClock>,
    e: Engine,
    bob: Principal,
}

fn with(config: Config) -> Fixture {
    let clock = Arc::new(ManualClock::new(1_000));
    let e = Engine::open(&Location::Memory, config, clock.clone()).unwrap();
    let bob = e.principal("bob").unwrap();
    Fixture { clock, e, bob }
}

fn fixture() -> Fixture {
    with(Config {
        backoff_base_ms: 100,
        backoff_max_ms: 150,
        ..Config::open("test")
    })
}

impl Fixture {
    fn out(&mut self, tuple: Tuple) -> u64 {
        self.out_with(tuple, OutOpts::new()).tuple.id()
    }
    fn out_with(&mut self, tuple: Tuple, opts: OutOpts) -> OutResult {
        self.e.out(&self.bob, tuple, &opts).unwrap()
    }
    fn step(&mut self, step: Step) -> Option<Commit> {
        self.e.step(&self.bob, &step).unwrap()
    }
    fn claim(&mut self, kind: &str, ttl: u64) -> Option<Claimed> {
        self.e.claim(&self.bob, &t(kind), ms(ttl)).unwrap()
    }
    fn rd(&self, t: &Template) -> Option<Stored> {
        self.e.rd(&self.bob, t).unwrap()
    }
    fn wait(&mut self, n: u64) {
        self.clock.advance(ms(n));
        self.e.tick().unwrap();
    }
}

#[test]
fn guards_backtrack_over_bindings() {
    let mut f = fixture();
    // The first pair of head and change does not agree on the contract; only y does.
    f.out(tuple("lineage").field("contract", "x").field("head", "x0"));
    f.out(tuple("lineage").field("contract", "y").field("head", "y0"));
    f.out(tuple("lineage").field("contract", "z").field("head", "z0"));
    f.out(tuple("proposal").field("contract", "z").field("n", 1));
    f.out(tuple("proposal").field("contract", "y").field("n", 2));
    f.out(tuple("problem").field("contract", "z"));
    let c = f
        .step(
            Step::new()
                .take(t("lineage").var("contract", "c").var("head", "h"))
                .read(t("proposal").var("contract", "c"))
                .absent(t("problem").var("contract", "c"))
                .out(
                    TupleExpr::new("s", "change")
                        .var("contract", "c")
                        .var("from", "h"),
                ),
        )
        .unwrap();
    assert_eq!(c.bindings["c"], Value::from("y"));
    let change = &c.outs[0].tuple;
    assert_eq!(change.tuple.get_str("from"), Some("y0"));
    assert_eq!(change.envelope.parents, [2, 5]);
    assert_eq!(c.taken[0].id(), 2);
    assert_eq!(c.read[0].id(), 5);
}

#[test]
fn takes_in_one_step_pick_distinct_tuples() {
    let mut f = fixture();
    f.out(tuple("a").field("n", 1));
    let two = Step::new().take(t("a")).take(t("a").eq("n", 1));
    assert!(f.step(two.clone()).is_none());
    f.out(tuple("a").field("n", 2));
    // The first take must give up tuple 1 for the second one.
    let c = f.step(two).unwrap();
    assert_eq!(
        c.taken.iter().map(Stored::id).collect::<Vec<_>>(),
        [2, 1],
        "guard order"
    );
}

#[test]
fn absent_with_an_unbound_variable_means_any() {
    let mut f = fixture();
    let step = Step::new()
        .absent(t("a").var("x", "v").var("y", "v"))
        .out(tuple("ok"));
    f.out(tuple("a").field("x", 1).field("y", 2));
    assert!(f.step(step.clone()).is_some());
    f.out(tuple("a").field("x", 2).field("y", 2));
    assert!(f.step(step).is_none());
}

#[test]
fn visibility_of_leased_dead_and_backing_off() {
    let mut f = fixture();
    f.out_with(tuple("a"), OutOpts::new().max_attempts(2));
    let absent = Step::new().absent(t("a"));
    let take = Step::new().take(t("a"));

    let claimed = f.claim("a", 50).unwrap();
    assert!(f.claim("a", 50).is_none(), "leased");
    assert!(f.step(take.clone()).is_none(), "leased");
    assert!(f.rd(&t("a")).is_some(), "rd sees leased");
    assert!(f.rd(&t("a").leased(true)).is_some());
    assert!(f.step(absent.clone()).is_none(), "absent sees leased");

    f.wait(50);
    let s = f.rd(&t("a")).unwrap();
    assert_eq!(s.envelope.attempt, 1);
    assert_eq!(s.envelope.not_before, Some(Timestamp(1_150)));
    assert!(f.claim("a", 50).is_none(), "backing off");
    assert!(f.step(take.clone()).is_none(), "backing off");
    assert!(f.step(absent.clone()).is_none(), "still living");
    let late = Step::new().guard(claimed.consume());
    assert!(matches!(
        f.e.step(&f.bob, &late),
        Err(SpaceError::LeaseLost { .. })
    ));

    f.wait(100);
    let again = f.claim("a", 50).unwrap();
    assert!(again.fence > claimed.fence);
    for guard in [claimed.holds(), claimed.consume()] {
        assert!(f.e.step(&f.bob, &Step::new().guard(guard)).is_err());
    }

    f.wait(50);
    assert!(f.rd(&t("a")).is_none(), "dead");
    assert!(f.rd(&t("a").dead(true)).unwrap().envelope.dead);
    assert!(f.step(take).is_none());
    assert!(f.step(absent).is_some(), "absent ignores dead");
    f.wait(1_000_000);
    assert!(f.claim("a", 50).is_none(), "dead for good");
    let kinds: Vec<EventKind> =
        f.e.events(&f.bob, &t("a"), 0, 100)
            .unwrap()
            .events
            .iter()
            .map(|e| e.kind)
            .collect();
    use EventKind::*;
    assert_eq!(kinds, [Out, Claimed, Expired, Claimed, Expired, Dead]);
}

#[test]
fn backoff_doubles_up_to_the_limit() {
    let mut f = fixture();
    f.out(tuple("a"));
    for backoff in [100, 150, 150] {
        assert!(f.claim("a", 10).is_some());
        f.wait(10);
        f.wait(backoff - 1);
        assert!(f.claim("a", 10).is_none());
        f.wait(1);
    }
    assert!(f.claim("a", 10).is_some());
}

#[test]
fn renew_and_release() {
    let mut f = fixture();
    let id = f.out(tuple("a"));
    let c = f.claim("a", 50).unwrap();
    f.wait(40);
    let bob = f.bob.clone();
    let lease = f.e.renew(&bob, id, c.fence, ms(50)).unwrap();
    assert_eq!(lease.expires_at, Timestamp(1_090));
    assert_eq!(lease.fence, c.fence);
    f.wait(40);
    let held = f.step(Step::new().guard(c.holds()).out(tuple("note")));
    let held = held.unwrap();
    assert_eq!(held.read[0].id(), id);
    assert_eq!(held.outs[0].tuple.envelope.parents, [id]);
    f.e.release(&bob, id, c.fence, "out of quota").unwrap();
    let s = f.rd(&t("a")).unwrap();
    assert_eq!((s.envelope.attempt, s.envelope.lease), (0, None));
    assert!(f.e.renew(&bob, id, c.fence, ms(50)).is_err());
    assert!(f.e.release(&bob, id, c.fence, "again").is_err());
    assert!(f.claim("a", 50).is_some(), "at once, without backoff");
}

/// The holder says so at once what the reaper would find out later; nothing else differs.
#[test]
fn a_failure_is_an_expiry_caused_by_the_holder() {
    let mut f = fixture();
    let bob = f.bob.clone();
    for kind in ["failed", "expired"] {
        f.out_with(tuple(kind), OutOpts::new().max_attempts(2));
    }
    let after = |f: &Fixture, kind| {
        let e = f.rd(&t(kind).meta(MetaKey::Dead, Constraint::Exists));
        let e = e.unwrap().envelope;
        (e.attempt, e.not_before, e.lease, e.dead)
    };
    for attempt in 1..=2 {
        f.claim("expired", 10).unwrap();
        let c = f.claim("failed", 1_000).unwrap();
        f.wait(10);
        f.e.fail(&bob, c.id(), c.fence, "no diff").unwrap();
        assert_eq!(after(&f, "failed"), after(&f, "expired"));
        assert_eq!(after(&f, "failed").0, attempt);
        // The fence is spent, and nothing that carries it commits.
        let (rev, lost) = (
            f.e.rev(),
            SpaceError::LeaseLost {
                id: c.id(),
                fence: c.fence,
            },
        );
        assert_eq!(f.e.fail(&bob, c.id(), c.fence, "again"), Err(lost.clone()));
        assert_eq!(
            f.e.release(&bob, c.id(), c.fence, "again"),
            Err(lost.clone())
        );
        for guard in [c.consume(), c.holds()] {
            let late = f.e.step(&bob, &Step::new().guard(guard).out(tuple("late")));
            assert_eq!(late.map(drop), Err(lost.clone()));
        }
        assert_eq!(f.e.rev(), rev);
        assert!(f.claim("failed", 10).is_none(), "backing off or dead");
        f.wait(100);
    }
    assert!(after(&f, "failed").3, "dead-lettered");

    let events = f.e.events(&bob, &t("failed"), 0, 100).unwrap().events;
    use EventKind::*;
    let kinds: Vec<EventKind> = events.iter().map(|e| e.kind).collect();
    assert_eq!(kinds, [Out, Claimed, Failed, Claimed, Failed, Dead]);
    assert_eq!(
        events[4].rev, events[5].rev,
        "failed and dead are one commit"
    );
    let failed = &events[2];
    assert_eq!(failed.reason.as_deref(), Some("no diff"));
    assert_eq!(failed.principal.as_deref(), Some("bob"));
    assert_eq!(failed.lease.as_ref().unwrap().holder, "bob");
    assert_eq!(failed.tuple.envelope.lease, None);
    assert!(f.e.verify_replay().unwrap().is_ok());
}

/// Holding a lease from better times is not enough.
#[test]
fn failing_takes_the_right_to_claim() {
    let dir = tempfile::tempdir().unwrap();
    let at = Location::File(dir.path().join("space.db"));
    let clock = Arc::new(ManualClock::new(0));
    let mut e = Engine::open(&at, Config::open("test"), clock.clone()).unwrap();
    let bob = e.principal("bob").unwrap();
    e.out(&bob, tuple("a"), &OutOpts::new()).unwrap();
    let c = e.claim(&bob, &t("a"), ms(1_000)).unwrap().unwrap();
    drop(e);
    let config = Config {
        space_id: "test".into(),
        principals: vec![bob.clone()],
        rules: vec![Rule::principal("bob", "s", "a", [Verb::Read])],
        ..Config::default()
    };
    let mut e = Engine::open(&at, config, clock).unwrap();
    let denied = e.fail(&bob, c.id(), c.fence, "").unwrap_err();
    assert!(
        matches!(
            denied,
            SpaceError::Denied {
                verb: Verb::Claim,
                ..
            }
        ),
        "{denied}"
    );
    assert_eq!(e.rd(&bob, &t("a")).unwrap().unwrap().envelope.attempt, 0);
}

#[test]
fn ttl_removes_even_a_leased_tuple() {
    let mut f = fixture();
    f.out_with(tuple("a"), OutOpts::new().ttl(ms(30)).dedup("k"));
    let c = f.claim("a", 1_000).unwrap();
    f.wait(30);
    assert!(f.rd(&t("a")).is_none());
    assert!(f.e.step(&f.bob, &Step::new().guard(c.consume())).is_err());
    assert!(f.out_with(tuple("a"), OutOpts::new().dedup("k")).created);
}

#[test]
fn dedup() {
    let mut f = fixture();
    let k = || OutOpts::new().dedup("k");
    let first = f.out_with(tuple("a").field("v", 1), k());
    let again = f.out_with(tuple("a").field("v", 2), k());
    assert!(first.created && !again.created);
    assert_eq!(again.tuple, first.tuple);
    assert_eq!(f.e.rev(), 1, "a hit commits nothing");
    assert!(f.out_with(tuple("b"), k()).created, "scoped to the kind");
    assert!(
        f.out_with(Tuple::new("s2", "a"), k()).created,
        "scoped to the space"
    );

    // Replacing a tuple under the same key inside one step.
    let c = f
        .step(
            Step::new()
                .take(t("a"))
                .out_with(tuple("a").field("v", 3), k())
                .out_with(tuple("a").field("v", 4), k()),
        )
        .unwrap();
    assert!(c.outs[0].created);
    assert!(!c.outs[1].created, "the step's own out counts");
    assert_eq!(c.outs[1].tuple, c.outs[0].tuple);
    let now = f.out_with(tuple("a"), k());
    assert_eq!(now.tuple.tuple.get_int("v"), Some(3));

    // Consumed for good: the key is free.
    f.step(Step::new().take(t("a"))).unwrap();
    assert!(f.out_with(tuple("a"), k()).created);
}

#[test]
fn a_dead_tuple_does_not_hold_its_dedup_key() {
    let mut f = fixture();
    let opts = || OutOpts::new().dedup("k").max_attempts(1);
    f.out_with(tuple("a"), opts());
    f.claim("a", 10).unwrap();
    f.wait(10);
    assert!(f.rd(&t("a").dead(true)).is_some());
    assert!(f.out_with(tuple("a"), opts()).created);
}

#[test]
fn idempotency() {
    let mut f = fixture();
    let first = f.out_with(tuple("a"), OutOpts::new().idem("1"));
    f.step(Step::new().take(t("a"))).unwrap();
    let rev = f.e.rev();
    let again = f.out_with(tuple("a"), OutOpts::new().idem("1"));
    assert_eq!(first, again, "even though the tuple is gone by now");
    assert_eq!(f.e.rev(), rev);

    let step = Step::new().absent(t("b")).out(tuple("b")).idem("2");
    let done = f.step(step.clone()).unwrap();
    assert_eq!(
        f.step(step.clone()),
        Some(done.clone()),
        "its guard no longer holds"
    );
    f.step(Step::new().take(t("b"))).unwrap();
    let ann = f.e.principal("ann").unwrap();
    let hers = f.e.step(&ann, &step).unwrap().unwrap();
    assert_ne!(hers.rev, done.rev, "keys are per principal");

    // A dedup hit is remembered too: the retry must not create.
    f.out_with(tuple("c"), OutOpts::new().dedup("k"));
    let keyed = || OutOpts::new().dedup("k").idem("3");
    assert!(!f.out_with(tuple("c"), keyed()).created);
    f.step(Step::new().take(t("c"))).unwrap();
    assert!(!f.out_with(tuple("c"), keyed()).created);

    let clash = f.e.step(&f.bob, &Step::new().out(tuple("a")).idem("1"));
    assert!(matches!(clash, Err(SpaceError::IdemConflict { .. })));
    assert!(f.e.verify_replay().unwrap().is_ok());
}

#[test]
fn events_resume_and_never_split_a_revision() {
    let mut f = fixture();
    f.out(tuple("a"));
    f.out(tuple("other"));
    f.step(
        Step::new()
            .take(t("a"))
            .out(tuple("a"))
            .out(tuple("a").field("n", 1)),
    );
    f.claim("a", 10).unwrap();
    let batch = f.e.events(&f.bob, &t("a"), 0, 2).unwrap();
    assert_eq!(batch.events.len(), 4, "revision 3 is complete");
    assert_eq!(batch.next_rev, 3);
    let rest = f.e.events(&f.bob, &t("a"), batch.next_rev, 2).unwrap();
    assert_eq!(rest.events.len(), 1);
    let claimed = &rest.events[0];
    assert_eq!(claimed.kind, EventKind::Claimed);
    assert_eq!(claimed.principal.as_deref(), Some("bob"));
    assert_eq!(claimed.lease.as_ref().unwrap().holder, "bob");
    let narrow = f.e.events(&f.bob, &t("a").eq("n", 1), 0, 10).unwrap();
    assert_eq!(narrow.events.len(), 1);
    assert_eq!(narrow.next_rev, 4);
}

#[test]
fn scan_is_ordered_and_limited() {
    let mut f = fixture();
    for n in 0..5 {
        f.out(tuple("a").field("n", n));
    }
    let snap = f.e.scan(&f.bob, &t("a"), 3).unwrap();
    assert_eq!(
        snap.tuples.iter().map(Stored::id).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert!(snap.truncated);
    assert_eq!(snap.rev, 5);
    assert!(!f.e.scan(&f.bob, &t("a"), 5).unwrap().truncated);
}

#[test]
fn permissions_default_to_deny() {
    use Verb::*;
    let mut f = with(Config {
        space_id: "test".into(),
        principals: vec![
            Principal::new("bob", "agent").owner("Bob"),
            Principal::new("ann", "agent"),
            Principal::new("eve", "guest"),
        ],
        rules: vec![
            Rule::role("agent", "dev", "task*", [Read, Claim]),
            Rule::principal("ann", "dev", "*", [Out, Take]),
        ],
        ..Config::default()
    });
    let (bob, ann) = (f.bob.clone(), f.e.principal("ann").unwrap());
    let eve = f.e.principal("eve").unwrap();
    assert!(matches!(
        f.e.principal("mallory"),
        Err(SpaceError::UnknownPrincipal { .. })
    ));
    let denied = |r: Result<()>, v: Verb| match r {
        Err(SpaceError::Denied { verb, .. }) => assert_eq!(verb, v),
        other => panic!("{other:?}"),
    };
    let task = || Tuple::new("dev", "task");
    let tt = Template::new("dev", "task");
    let id = f.e.out(&ann, task(), &OutOpts::new()).unwrap().tuple.id();
    denied(f.e.out(&bob, task(), &OutOpts::new()).map(drop), Out);
    denied(
        f.e.out(&ann, Tuple::new("prod", "task"), &OutOpts::new())
            .map(drop),
        Out,
    );
    denied(f.e.rd(&eve, &tt).map(drop), Read);
    denied(f.e.scan(&eve, &tt, 1).map(drop), Read);
    denied(f.e.events(&eve, &tt, 0, 1).map(drop), Read);
    denied(f.e.claim(&eve, &tt, ms(1)).map(drop), Claim);
    let other = Template::new("dev", "policy");
    let rev = f.e.rev();
    for (who, step, verb) in [
        (&bob, Step::new().take(tt.clone()), Take),
        (&bob, Step::new().read(tt.clone()).out(task()), Out),
        (
            &ann,
            Step::new().take(tt.clone()).absent(other.clone()),
            Read,
        ),
        (&ann, Step::new().read(other), Read),
    ] {
        denied(f.e.step(who, &step).map(drop), verb);
    }
    assert_eq!(f.e.rev(), rev);

    // A claim right carries through to consuming.
    let c = f.e.claim(&bob, &tt, ms(10)).unwrap().unwrap();
    let done = f.e.step(&bob, &Step::new().guard(c.consume())).unwrap();
    assert_eq!(done.unwrap().taken[0].id(), id);
    assert_eq!(c.tuple.envelope.author, "ann");
}

#[test]
fn envelope_is_stamped_from_the_principal() {
    let mut bob = Principal::new("bob-agent", "agent").owner("bob");
    bob.provider = Some("p".into());
    bob.model = Some("m".into());
    let mut f = with(Config {
        principals: vec![Principal::new("bob", "x"), bob],
        ..Config::open("test")
    });
    let who = f.e.principal("bob-agent").unwrap();
    let e =
        f.e.out(&who, tuple("a"), &OutOpts::new().trace("t1"))
            .unwrap()
            .tuple
            .envelope;
    assert_eq!((e.author.as_str(), e.role.as_str()), ("bob-agent", "agent"));
    assert_eq!(e.owner.as_deref(), Some("bob"));
    assert_eq!(e.provider.as_deref(), Some("p"));
    assert_eq!(e.model.as_deref(), Some("m"));
    assert_eq!(e.trace.as_deref(), Some("t1"));
    assert_eq!((e.id, e.rev, e.created_at), (1, 1, Timestamp(1_000)));
    assert_eq!(f.e.principal("someone").unwrap().role, "anon");
}

#[test]
fn limits() {
    let mut f = with(Config {
        limits: Limits {
            max_tuples_per_author: Some(2),
            max_tuple_bytes: 200,
            max_step_work: 100,
            ..Limits::default()
        },
        ..Config::open("test")
    });
    let bob = f.bob.clone();
    let limited = |r: Result<()>| assert!(matches!(r, Err(SpaceError::Limit { .. })), "{r:?}");
    f.out(tuple("a"));
    f.out(tuple("a"));
    limited(f.e.out(&bob, tuple("a"), &OutOpts::new()).map(drop));
    f.step(Step::new().take(t("a")).out(tuple("a"))).unwrap();

    let ann = f.e.principal("ann").unwrap();
    let big = tuple("a").payload(json!("x".repeat(300)));
    limited(f.e.out(&ann, big, &OutOpts::new()).map(drop));
    let mut deep = json!(1);
    for _ in 0..100 {
        deep = json!([deep]);
    }
    limited(
        f.e.out(&ann, tuple("a").payload(deep), &OutOpts::new())
            .map(drop),
    );
    for bad in [
        OutOpts::new().max_attempts(0),
        OutOpts::new().ttl(Duration::ZERO),
    ] {
        assert!(matches!(
            f.e.out(&ann, tuple("a"), &bad),
            Err(SpaceError::Invalid { .. })
        ));
    }

    // Many ways to fail are cut off instead of stalling the space.
    for name in ["c", "d", "e", "g"] {
        let p = f.e.principal(name).unwrap();
        for n in 0..2 {
            f.e.out(&p, tuple("m").field(name, n), &OutOpts::new())
                .unwrap();
        }
    }
    let h = f.e.principal("h").unwrap();
    for (kind, v) in [("left", 1), ("right", 2)] {
        f.e.out(&h, tuple(kind).field("v", v), &OutOpts::new())
            .unwrap();
    }
    let mut step = Step::new();
    for _ in 0..8 {
        step = step.take(t("m"));
    }
    // Either read has a match, but never both with the same value.
    let step = step
        .read(t("left").var("v", "x"))
        .read(t("right").var("v", "x"));
    limited(f.e.step(&bob, &step).map(drop));
}

/// Neither the order of the guards nor the number of tuples a guard does not care about
/// decides whether a step can be evaluated.
#[test]
fn guards_without_a_common_variable_do_not_multiply() {
    let mut f = with(Config {
        limits: Limits {
            max_step_work: 500,
            ..Limits::default()
        },
        ..Config::open("test")
    });
    for n in 0..50 {
        f.out(tuple("a").field("n", n));
        f.out(tuple("b").field("ok", false));
        f.out(tuple("left").field("v", 1));
        f.out(tuple("right").field("v", 2));
    }
    let ok = || t("b").eq("ok", true);
    let any = || t("a").var("n", "n");
    for step in [
        Step::new().take(t("a")).take(ok()),
        Step::new().take(ok()).take(t("a")),
        Step::new().take(any()).take(ok()),
        Step::new().take(any()).read(ok()),
        Step::new().read(any()).read(ok()),
        Step::new().read(any()).absent(t("b")),
        // Matches that bind the same values fail for the same reason.
        Step::new()
            .take(t("left").var("v", "x"))
            .take(t("right").var("v", "x")),
    ] {
        assert_eq!(f.e.step(&f.bob, &step), Ok(None), "{step:?}");
    }
    let id = f.out(tuple("b").field("ok", true));
    let c = f.step(Step::new().take(any()).take(ok())).unwrap();
    assert_eq!(c.taken[1].id(), id);
}

/// Being allowed to write is not being allowed to read, even with a key in common.
#[test]
fn a_dedup_hit_discloses_only_what_the_caller_may_read() {
    use Verb::*;
    let mut f = with(Config {
        space_id: "test".into(),
        principals: ["bob", "ann", "eve"]
            .map(|n| Principal::new(n, "agent"))
            .into(),
        rules: vec![
            Rule::role("agent", "s", "a", [Out]),
            Rule::principal("bob", "s", "a", [Claim]),
            Rule::principal("ann", "s", "a", [Read]),
        ],
        ..Config::default()
    });
    let (bob, ann) = (f.bob.clone(), f.e.principal("ann").unwrap());
    let eve = f.e.principal("eve").unwrap();
    let opts = || OutOpts::new().dedup("k");
    let secret = tuple("a").field("v", 7).payload(json!("secret"));
    let id = f.e.out(&bob, secret, &opts()).unwrap().tuple.id();
    f.e.claim(&bob, &t("a"), ms(50)).unwrap().unwrap();

    let step = Step::new().out_with(tuple("a"), opts());
    let hits = [
        f.e.out(&eve, tuple("a"), &opts()).unwrap(),
        f.e.step(&eve, &step).unwrap().unwrap().outs[0].clone(),
        f.e.out(&eve, tuple("a"), &opts().idem("i")).unwrap(),
        f.e.out(&eve, tuple("a"), &opts().idem("i")).unwrap(),
    ];
    for hit in hits {
        assert!(!hit.created);
        assert_eq!(hit.tuple.id(), id);
        assert_eq!(hit.tuple.tuple, tuple("a"), "no fields, no payload");
        let e = &hit.tuple.envelope;
        assert_eq!((e.author.as_str(), &e.lease), ("", &None));
        assert_eq!(e.dedup.as_deref(), Some("k"));
    }
    for who in [&bob, &ann] {
        let hit = f.e.out(who, tuple("a"), &opts()).unwrap().tuple;
        assert_eq!(hit.tuple.get_int("v"), Some(7), "{}", who.name);
        assert!(hit.envelope.lease.is_some());
    }
    assert!(f.e.verify_replay().unwrap().is_ok());
}

#[test]
fn dead_tuples_do_not_count_against_the_quota() {
    let mut f = with(Config {
        limits: Limits {
            max_tuples_per_author: Some(2),
            ..Limits::default()
        },
        ..Config::open("test")
    });
    for _ in 0..2 {
        f.out_with(tuple("a"), OutOpts::new().max_attempts(1));
        f.claim("a", 10).unwrap();
    }
    let bob = f.bob.clone();
    let full = |e: &mut Engine| e.out(&bob, tuple("a"), &OutOpts::new()).is_err();
    assert!(full(&mut f.e), "leased tuples count");
    f.wait(10);
    f.out(tuple("a"));
    f.out(tuple("a"));
    assert!(full(&mut f.e));
}

#[test]
fn lease_times_are_capped() {
    let mut f = with(Config {
        max_lease_ms: 500,
        default_lease_ms: 200,
        ..Config::open("test")
    });
    let id = f.out(tuple("a"));
    let c = f.claim("a", 1_000_000).unwrap();
    let until = |l: &Lease| l.expires_at.0 - 1_000;
    assert_eq!(until(c.tuple.envelope.lease.as_ref().unwrap()), 500);
    for (asked, got) in [(1_000_000, 500), (0, 200), (300, 300)] {
        let bob = f.bob.clone();
        let lease = f.e.renew(&bob, id, c.fence, ms(asked)).unwrap();
        assert_eq!(until(&lease), got);
    }
}

/// However much falls due at once, no single log record grows without bound.
#[test]
fn mass_expiry_is_split_into_bounded_commits() {
    let mut f = fixture();
    let short = || OutOpts::new().ttl(ms(100));
    for _ in 0..600 {
        f.out_with(tuple("small"), short());
    }
    f.out_with(tuple("task"), OutOpts::new().max_attempts(1));
    f.claim("task", 100).unwrap();
    let big = "x".repeat(1_000_000);
    for _ in 0..20 {
        f.out_with(tuple("big").payload(json!(big)), short());
    }
    let rev = f.e.rev();
    f.wait(100);
    let records = f.e.log(rev, usize::MAX).unwrap();
    assert!(records.len() > 3);
    let mut events = 0;
    for r in &records {
        assert_eq!(r.op, "expire");
        events += r.changes.len();
        assert!(r.changes.len() <= 257, "{}", r.changes.len());
        assert!(serde_json::to_vec(r).unwrap().len() < 20_000_000);
        // The end of a tuple's last lease and its death belong together.
        let kinds: Vec<_> = r.events().map(|e| e.kind).collect();
        let ends = |k| kinds.contains(&k);
        assert_eq!(ends(EventKind::Expired), ends(EventKind::Dead));
    }
    assert_eq!(events, 622);
    assert!(f.rd(&t("small")).is_none() && f.rd(&t("big")).is_none());
    let rev = f.e.rev();
    f.wait(1);
    assert_eq!(f.e.rev(), rev, "nothing left to do");
    assert!(f.e.verify_replay().unwrap().is_ok());
}

/// A crash, not a clean close: the leases keep what they had left at the last sign of
/// life, and the past of the clock does not matter.
#[test]
fn restart_keeps_remaining_times() {
    let dir = tempfile::tempdir().unwrap();
    let at = Location::File(dir.path().join("space.db"));
    let config = || Config {
        backoff_base_ms: 100,
        ..Config::open("test")
    };
    let clock = Arc::new(ManualClock::new(1_000_000));
    let mut e = Engine::open(&at, config(), clock.clone()).unwrap();
    let bob = e.principal("bob").unwrap();
    e.out(&bob, tuple("leased"), &OutOpts::new()).unwrap();
    e.out(&bob, tuple("ttl"), &OutOpts::new().ttl(ms(5_000)))
        .unwrap();
    e.out(&bob, tuple("late"), &OutOpts::new()).unwrap();
    let c = e.claim(&bob, &t("leased"), ms(10_000)).unwrap().unwrap();
    e.claim(&bob, &t("late"), ms(2_990)).unwrap().unwrap();
    e.out(&bob, tuple("failed"), &OutOpts::new()).unwrap();
    let failed = e.claim(&bob, &t("failed"), ms(10_000)).unwrap().unwrap();
    clock.advance(ms(2_990)); // "late" expires and backs off for 100 ms
    e.tick().unwrap();
    // So does "failed", given back at the same moment.
    e.fail(&bob, failed.id(), failed.fence, "no").unwrap();
    clock.advance(ms(10));
    e.tick().unwrap();
    drop(e);

    // Down for an hour; then the machine comes back with its clock set an hour early.
    for boot in [1_003_000 + 3_600_000, 500_000] {
        clock.set(boot);
        let mut e = Engine::open(&at, config(), clock.clone()).unwrap();
        e.tick().unwrap();
        let get = |kind| e.rd(&bob, &t(kind)).unwrap().unwrap().envelope;
        let left = |t: Option<Timestamp>| t.unwrap().0 - boot;
        assert_eq!(left(get("leased").lease.map(|l| l.expires_at)), 7_010);
        assert_eq!(left(get("ttl").expires_at), 2_010);
        assert_eq!(left(get("late").not_before), 100);
        assert_eq!(left(get("failed").not_before), 100);
        assert_eq!(get("failed").attempt, 1);
        assert!(e.verify_replay().unwrap().is_ok());
        assert!(e.claim(&bob, &t("late"), ms(1)).unwrap().is_none());
    }

    let mut e = Engine::open(&at, config(), clock.clone()).unwrap();
    clock.advance(ms(7_009));
    e.tick().unwrap();
    assert!(e.rd(&bob, &t("ttl")).unwrap().is_none());
    let step = Step::new().guard(c.consume()).out(tuple("done"));
    let commit = e.step(&bob, &step).unwrap().unwrap();
    assert_eq!(commit.outs[0].tuple.id(), 5, "ids go on");
    assert!(e.verify_replay().unwrap().is_ok());
}

/// A clean close records the exact moment, however recent the last heartbeat.
#[test]
fn a_clean_close_costs_a_lease_nothing_and_gains_it_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let at = Location::File(dir.path().join("space.db"));
    let clock = Arc::new(ManualClock::new(0));
    let mut e = Engine::open(&at, Config::open("test"), clock.clone()).unwrap();
    let bob = e.principal("bob").unwrap();
    e.out(&bob, tuple("a"), &OutOpts::new()).unwrap();
    e.claim(&bob, &t("a"), ms(10_000)).unwrap().unwrap();
    clock.advance(ms(Config::default().heartbeat_ms - 1));
    e.close().unwrap();
    clock.advance(ms(3_600_000));
    let boot = mas_kernel::Clock::now(&*clock).0;
    let e = Engine::open(&at, Config::open("test"), clock).unwrap();
    let lease = e.rd(&bob, &t("a")).unwrap().unwrap().envelope.lease;
    assert_eq!(lease.unwrap().expires_at.0 - boot, 10_000 - 999);
}

#[test]
fn an_ended_backoff_stays_ended_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let at = Location::File(dir.path().join("space.db"));
    let config = || Config {
        backoff_base_ms: 100,
        ..Config::open("test")
    };
    let clock = Arc::new(ManualClock::new(0));
    let mut e = Engine::open(&at, config(), clock.clone()).unwrap();
    let bob = e.principal("bob").unwrap();
    e.out(&bob, tuple("a"), &OutOpts::new()).unwrap();
    e.claim(&bob, &t("a"), ms(10)).unwrap().unwrap();
    for pause in [10, 100, 1_000_000] {
        clock.advance(ms(pause));
        e.tick().unwrap();
    }
    drop(e);
    clock.advance(ms(5));
    let mut e = Engine::open(&at, config(), clock).unwrap();
    assert!(e.claim(&bob, &t("a"), ms(10)).unwrap().is_some());
}

#[test]
fn a_database_belongs_to_one_space() {
    let dir = tempfile::tempdir().unwrap();
    let at = Location::File(dir.path().join("space.db"));
    let clock = Arc::new(ManualClock::new(0));
    Engine::open(&at, Config::open("one"), clock.clone())
        .unwrap()
        .close()
        .unwrap();
    assert!(Engine::open(&at, Config::open("two"), clock.clone()).is_err());
    let _first = Engine::open(&at, Config::open("one"), clock.clone()).unwrap();
    assert!(
        Engine::open(&at, Config::open("one"), clock).is_err(),
        "one kernel at a time"
    );
}

#[test]
fn bad_configurations_are_refused() {
    let nameless = Rule {
        role: None,
        principal: None,
        space: "*".into(),
        kind: "*".into(),
        verbs: vec![Verb::Out],
    };
    for config in [
        Config {
            rules: vec![nameless],
            ..Config::default()
        },
        Config {
            rules: vec![Rule::role("r", "*", "*", [Verb::Out])],
            ..Config::open("x")
        },
        Config {
            principals: vec![Principal::new("a", "r"), Principal::new("a", "q")],
            ..Config::default()
        },
        Config::open(""),
    ] {
        let clock = Arc::new(ManualClock::new(0));
        assert!(Engine::open(&Location::Memory, config, clock).is_err());
    }
}
