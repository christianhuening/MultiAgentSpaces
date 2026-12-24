//! Random schedules under virtual time, checked against the event log and a small model
//! of who holds which lease (specification 3.7, points 1 to 6).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use mas_core::*;
use mas_kernel::{Config, Engine, Location, ManualClock};
use proptest::prelude::*;

const KINDS: [&str; 2] = ["a", "b"];
const PEOPLE: [&str; 3] = ["ann", "bob", "cat"];

#[derive(Debug, Clone)]
enum Action {
    Out {
        kind: usize,
        dedup: Option<u8>,
        ttl: Option<u64>,
        max_attempts: u32,
    },
    Claim {
        who: usize,
        kind: usize,
        ttl: u64,
    },
    // The following pick any claim ever made, so most fences are stale.
    Renew {
        claim: usize,
        ttl: u64,
    },
    Release {
        claim: usize,
    },
    /// Give back with the attempt counted.
    Fail {
        claim: usize,
    },
    /// Consume under a lease and out a successor; optionally with a guard that fails.
    Consume {
        claim: usize,
        spoil: bool,
    },
    /// Present the right fence as the wrong principal.
    Steal {
        claim: usize,
    },
    /// Take two tuples at once and out one.
    TakeTwo {
        who: usize,
        first: usize,
        second: usize,
    },
    /// Repeat the last keyed out and the last keyed step.
    Retry,
    Advance {
        ms: u64,
    },
    /// Crash, stay down for a while, open again.
    Restart {
        down: u64,
    },
}

fn action() -> impl Strategy<Value = Action> {
    let kind = 0..KINDS.len();
    let who = 0..PEOPLE.len();
    prop_oneof![
        4 => (kind.clone(), prop::option::of(0u8..3), prop::option::weighted(0.2, 1u64..400), 1u32..4)
            .prop_map(|(kind, dedup, ttl, max_attempts)| Action::Out { kind, dedup, ttl, max_attempts }),
        5 => (who.clone(), kind.clone(), 1u64..100)
            .prop_map(|(who, kind, ttl)| Action::Claim { who, kind, ttl }),
        2 => (any::<usize>(), 1u64..100).prop_map(|(claim, ttl)| Action::Renew { claim, ttl }),
        1 => any::<usize>().prop_map(|claim| Action::Release { claim }),
        2 => any::<usize>().prop_map(|claim| Action::Fail { claim }),
        3 => (any::<usize>(), any::<bool>()).prop_map(|(claim, spoil)| Action::Consume { claim, spoil }),
        1 => any::<usize>().prop_map(|claim| Action::Steal { claim }),
        2 => (who, kind.clone(), kind).prop_map(|(who, first, second)| Action::TakeTwo { who, first, second }),
        1 => Just(Action::Retry),
        4 => (1u64..80).prop_map(|ms| Action::Advance { ms }),
        1 => (0u64..500).prop_map(|down| Action::Restart { down }),
    ]
}

struct Held {
    who: usize,
    id: u64,
    fence: u64,
}

struct World {
    file: Option<tempfile::TempDir>,
    clock: Arc<ManualClock>,
    engine: Option<Engine>,
    claims: Vec<Held>,
    /// Model: current lease of each tuple as (fence, expiry).
    leases: HashMap<u64, (u64, i64)>,
    ttls: HashMap<u64, i64>,
    last_out: Option<(Tuple, OutOpts, OutResult)>,
    last_step: Option<(usize, Step, Commit)>,
    keys: u64,
}

fn config() -> Config {
    Config {
        backoff_base_ms: 10,
        backoff_max_ms: 30,
        heartbeat_ms: 1,
        ..Config::open("props")
    }
}

fn template(kind: usize) -> Template {
    Template::new("s", KINDS[kind])
}

impl World {
    fn new(on_disk: bool) -> World {
        let mut w = World {
            file: on_disk.then(|| tempfile::tempdir().unwrap()),
            clock: Arc::new(ManualClock::new(1_000)),
            engine: None,
            claims: vec![],
            leases: HashMap::new(),
            ttls: HashMap::new(),
            last_out: None,
            last_step: None,
            keys: 0,
        };
        w.open();
        w
    }

    fn open(&mut self) {
        let location = match &self.file {
            Some(dir) => Location::File(dir.path().join("space.db")),
            None => Location::Memory,
        };
        self.engine = Some(Engine::open(&location, config(), self.clock.clone()).unwrap());
    }

    fn e(&mut self) -> &mut Engine {
        self.engine.as_mut().unwrap()
    }

    fn who(&mut self, i: usize) -> Principal {
        self.e().principal(PEOPLE[i]).unwrap()
    }

    fn now(&self) -> i64 {
        mas_kernel::Clock::now(&*self.clock).0
    }

    fn key(&mut self) -> String {
        self.keys += 1;
        format!("key-{}", self.keys)
    }

    /// Whether the model says this claim is still good.
    fn valid(&self, claim: usize) -> bool {
        let c = &self.claims[claim];
        self.leases
            .get(&c.id)
            .is_some_and(|(fence, until)| *fence == c.fence && *until > self.now())
            && self.ttls.get(&c.id).map_or(true, |t| *t > self.now())
    }

    fn run(&mut self, action: Action) {
        let claims = self.claims.len();
        let pick = |claim: usize| claim.checked_rem(claims);
        let rev = self.e().rev();
        match action {
            Action::Out {
                kind,
                dedup,
                ttl,
                max_attempts,
            } => {
                let bob = self.who(1);
                let tuple = Tuple::new("s", KINDS[kind]).payload(serde_json::json!({"x": 0.1}));
                let mut opts = OutOpts::new().max_attempts(max_attempts).idem(self.key());
                opts.dedup = dedup.map(|d| d.to_string());
                opts.ttl_ms = ttl;
                let before = self.all();
                let got = self.e().out(&bob, tuple.clone(), &opts).unwrap();
                let twin = before
                    .iter()
                    .find(|s| {
                        dedup.is_some()
                            && !s.envelope.dead
                            && s.tuple.kind == KINDS[kind]
                            && s.envelope.dedup == opts.dedup
                    })
                    .cloned();
                assert_eq!(got.created, twin.is_none());
                match twin {
                    Some(twin) => assert_eq!(got.tuple, twin),
                    None => {
                        if let Some(ms) = ttl {
                            let until = self.now() + ms as i64;
                            self.ttls.insert(got.tuple.id(), until);
                        }
                    }
                }
                self.last_out = Some((tuple, opts, got));
            }
            Action::Claim { who, kind, ttl } => {
                let p = self.who(who);
                let now = Timestamp(self.now());
                let free = self
                    .all()
                    .into_iter()
                    .find(|s| s.tuple.kind == KINDS[kind] && s.available(now));
                let got = self
                    .e()
                    .claim(&p, &template(kind), Duration::from_millis(ttl))
                    .unwrap();
                assert_eq!(
                    got.as_ref().map(Claimed::id),
                    free.map(|s| s.id()),
                    "the oldest available"
                );
                if let Some(c) = got {
                    assert!(
                        self.claims.iter().all(|old| old.fence < c.fence),
                        "fences grow"
                    );
                    self.leases
                        .insert(c.id(), (c.fence, self.now() + ttl as i64));
                    self.claims.push(Held {
                        who,
                        id: c.id(),
                        fence: c.fence,
                    });
                }
            }
            Action::Renew { claim, ttl } => {
                let Some(i) = pick(claim) else { return };
                let valid = self.valid(i);
                let (who, id, fence) = self.claim(i);
                let p = self.who(who);
                let got = self.e().renew(&p, id, fence, Duration::from_millis(ttl));
                assert_eq!(got.is_ok(), valid, "{got:?}");
                if valid {
                    self.leases.insert(id, (fence, self.now() + ttl as i64));
                } else {
                    self.refused(got, rev);
                }
            }
            Action::Release { claim } => {
                let Some(i) = pick(claim) else { return };
                let valid = self.valid(i);
                let (who, id, fence) = self.claim(i);
                let p = self.who(who);
                let got = self.e().release(&p, id, fence, "no");
                assert_eq!(got.is_ok(), valid, "{got:?}");
                if valid {
                    self.leases.remove(&id);
                } else {
                    self.refused(got, rev);
                }
            }
            Action::Fail { claim } => {
                let Some(i) = pick(claim) else { return };
                let valid = self.valid(i);
                let (who, id, fence) = self.claim(i);
                let p = self.who(who);
                let before = self.all().into_iter().find(|s| s.id() == id);
                let got = self.e().fail(&p, id, fence, "no");
                assert_eq!(got.is_ok(), valid, "{got:?}");
                if !valid {
                    self.refused(got, rev);
                    return;
                }
                self.leases.remove(&id);
                let (mut expected, after) = (before.unwrap(), self.all());
                let e = &mut expected.envelope;
                e.lease = None;
                e.attempt += 1;
                e.dead = e.attempt >= e.max_attempts;
                let backoff = (10 << (e.attempt - 1)).min(30);
                e.not_before = (!e.dead).then(|| Timestamp(self.now() + backoff));
                assert!(after.contains(&expected), "{expected:?} not in {after:?}");
            }
            Action::Consume { claim, spoil } => {
                let Some(i) = pick(claim) else { return };
                let valid = self.valid(i);
                let (who, id, fence) = self.claim(i);
                let p = self.who(who);
                let mut step = Step::new()
                    .consume(id, fence)
                    .out(Tuple::new("s", "a").field("from", id as i64))
                    .out(Tuple::new("s", "b").field("from", id as i64))
                    .idem(self.key());
                if spoil {
                    step = step.read(Template::new("s", "never"));
                }
                let got = self.e().step(&p, &step);
                if !valid {
                    self.refused(got, rev);
                    return;
                }
                let got = got.unwrap();
                assert_eq!(got.is_some(), !spoil);
                match got {
                    None => assert_eq!(self.e().rev(), rev, "nothing applied"),
                    Some(commit) => {
                        self.leases.remove(&id);
                        self.whole(&commit, 1, 2);
                        assert_eq!(commit.outs[1].tuple.envelope.parents, [id]);
                        self.last_step = Some((who, step, commit));
                    }
                }
            }
            Action::Steal { claim } => {
                let Some(i) = pick(claim) else { return };
                let (who, id, fence) = self.claim(i);
                let thief = self.who((who + 1) % PEOPLE.len());
                let got = self.e().step(&thief, &Step::new().consume(id, fence));
                self.refused(got, rev);
                let got = self.e().fail(&thief, id, fence, "no");
                self.refused(got, rev);
            }
            Action::TakeTwo { who, first, second } => {
                let p = self.who(who);
                let now = Timestamp(self.now());
                let count = |all: &[Stored], k: usize| {
                    all.iter()
                        .filter(|s| s.tuple.kind == KINDS[k] && s.available(now))
                        .count()
                };
                let all = self.all();
                let enough = if first == second {
                    count(&all, first) >= 2
                } else {
                    count(&all, first) >= 1 && count(&all, second) >= 1
                };
                let step = Step::new()
                    .take(template(first))
                    .take(template(second))
                    .out(Tuple::new("s", "a"))
                    .idem(self.key());
                let got = self.e().step(&p, &step).unwrap();
                assert_eq!(got.is_some(), enough);
                match got {
                    None => assert_eq!(self.e().rev(), rev, "nothing applied"),
                    Some(commit) => {
                        self.whole(&commit, 2, 1);
                        self.last_step = Some((who, step, commit));
                    }
                }
            }
            Action::Retry => {
                if let Some((tuple, opts, result)) = self.last_out.clone() {
                    let bob = self.who(1);
                    assert_eq!(self.e().out(&bob, tuple, &opts).unwrap(), result);
                }
                if let Some((who, step, commit)) = self.last_step.clone() {
                    let p = self.who(who);
                    assert_eq!(self.e().step(&p, &step).unwrap(), Some(commit));
                }
                assert_eq!(self.e().rev(), rev, "a retry changes nothing");
            }
            Action::Advance { ms } => {
                self.clock.advance(Duration::from_millis(ms));
                self.e().tick().unwrap();
            }
            Action::Restart { down } => {
                if self.file.is_none() {
                    return;
                }
                let before = self.all();
                self.engine = None;
                self.clock.advance(Duration::from_millis(down));
                self.open();
                let by = down as i64;
                for (_, until) in self.leases.values_mut() {
                    *until += by;
                }
                for until in self.ttls.values_mut() {
                    *until += by;
                }
                // A backoff that is over stays over; by how much does not matter.
                let now = Timestamp(self.now());
                let settle = |mut s: Stored| {
                    let e = &mut s.envelope;
                    e.not_before = e.not_before.filter(|t| *t > now);
                    s
                };
                let expected: Vec<Stored> = before
                    .into_iter()
                    .map(|mut s| {
                        let e = &mut s.envelope;
                        e.not_before = e.not_before.map(|t| t.shifted(by));
                        e.expires_at = e.expires_at.map(|t| t.shifted(by));
                        if let Some(l) = &mut e.lease {
                            l.expires_at = l.expires_at.shifted(by);
                        }
                        settle(s)
                    })
                    .collect();
                let after: Vec<Stored> = self.all().into_iter().map(settle).collect();
                assert_eq!(after, expected, "only the clocks moved");
            }
        }
    }

    fn claim(&self, i: usize) -> (usize, u64, u64) {
        let c = &self.claims[i];
        (c.who, c.id, c.fence)
    }

    fn refused<T: std::fmt::Debug>(&mut self, got: Result<T>, rev: u64) {
        assert!(matches!(got, Err(SpaceError::LeaseLost { .. })), "{got:?}");
        assert_eq!(self.e().rev(), rev, "a refusal commits nothing");
    }

    /// The commit is one record holding all the takes and outs of the step.
    fn whole(&mut self, commit: &Commit, taken: usize, outs: usize) {
        let records = self.e().log(commit.rev - 1, 10).unwrap();
        assert_eq!(records.len(), 1);
        let kinds: Vec<EventKind> = records[0].events().map(|e| e.kind).collect();
        let mut expected = vec![EventKind::Taken; taken];
        expected.extend(vec![EventKind::Out; outs]);
        assert_eq!(kinds, expected);
    }

    /// Every tuple in the space, dead ones included, in id order.
    fn all(&mut self) -> Vec<Stored> {
        let ann = self.who(0);
        let mut all = vec![];
        for kind in 0..KINDS.len() {
            let t = template(kind).meta(MetaKey::Dead, Constraint::Exists);
            all.extend(self.e().scan(&ann, &t, usize::MAX).unwrap().tuples);
        }
        all.sort_by_key(Stored::id);
        all
    }

    /// Conservation: the event log takes every tuple through legal transitions only, and
    /// where it ends is what the space shows.
    fn check(&mut self) {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Is {
            Open,
            Leased,
            Consumed,
            Dead,
            Removed,
        }
        let mut is: HashMap<u64, Is> = HashMap::new();
        let mut attempts: HashMap<u64, u32> = HashMap::new();
        for event in self
            .e()
            .log(0, usize::MAX)
            .unwrap()
            .iter()
            .flat_map(LogRecord::events)
        {
            let id = event.tuple.id();
            let next = match (is.get(&id), event.kind) {
                (None, EventKind::Out) => Is::Open,
                (Some(Is::Open), EventKind::Claimed) => Is::Leased,
                (Some(Is::Leased), EventKind::Released) => Is::Open,
                (Some(Is::Leased), EventKind::Expired | EventKind::Failed) => {
                    *attempts.entry(id).or_default() += 1;
                    Is::Open
                }
                (Some(Is::Open), EventKind::Dead) => Is::Dead,
                (Some(Is::Open | Is::Leased), EventKind::Taken) => Is::Consumed,
                (Some(Is::Open | Is::Leased | Is::Dead), EventKind::Ttl) => Is::Removed,
                (was, kind) => panic!("tuple {id} was {was:?}, then {kind:?}"),
            };
            is.insert(id, next);
        }
        let mut shown = 0;
        for s in self.all() {
            shown += 1;
            let e = &s.envelope;
            let state = match (&e.lease, e.dead) {
                (None, false) => Is::Open,
                (Some(_), false) => Is::Leased,
                (None, true) => Is::Dead,
                (Some(_), true) => panic!("dead and leased"),
            };
            assert_eq!(is.get(&s.id()), Some(&state));
            assert_eq!(attempts.get(&s.id()).copied().unwrap_or(0), e.attempt);
            assert_eq!(e.dead, e.attempt >= e.max_attempts);
        }
        let present = is
            .values()
            .filter(|s| matches!(s, Is::Open | Is::Leased | Is::Dead))
            .count();
        assert_eq!(present, shown);
        let report = self.e().verify_replay().unwrap();
        assert!(report.is_ok(), "{:?}", report.differences);
    }
}

fn run(on_disk: bool, actions: Vec<Action>) {
    let mut w = World::new(on_disk);
    for a in actions {
        w.run(a);
    }
    w.check();
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 400, failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn random_schedules(actions in prop::collection::vec(action(), 1..120)) {
        run(false, actions);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 25, failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn random_schedules_with_restarts(actions in prop::collection::vec(action(), 1..60)) {
        run(true, actions);
    }
}
