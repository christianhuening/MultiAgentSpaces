//! The search for a way to satisfy a step's guards, compared with trying everything.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use mas_core::*;
use mas_kernel::{Config, Engine, Location, ManualClock};
use proptest::prelude::*;

const KINDS: [&str; 2] = ["a", "b"];
const FIELDS: [&str; 2] = ["f", "g"];
const VARS: [&str; 3] = ["x", "y", "z"];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Fate {
    Open,
    Leased,
    Dead,
}

/// Kind, a value or nothing for each field, and what became of the tuple.
type Row = (usize, [Option<i64>; 2], Fate);

#[derive(Debug, Clone, Copy)]
enum Want {
    Any,
    Is(i64),
    Not(i64),
    Var(usize),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum How {
    Take,
    Read,
    Absent,
}

type Spec = (How, usize, [Want; 2]);

fn row() -> impl Strategy<Value = Row> {
    let v = || prop::option::weighted(0.9, 0i64..3);
    let fate = prop_oneof![6 => Just(Fate::Open), 1 => Just(Fate::Leased), 1 => Just(Fate::Dead)];
    (0..KINDS.len(), [v(), v()], fate)
}

fn spec() -> impl Strategy<Value = Spec> {
    let want = || {
        prop_oneof![
            2 => Just(Want::Any),
            1 => (0i64..3).prop_map(Want::Is),
            1 => (0i64..3).prop_map(Want::Not),
            4 => (0..VARS.len()).prop_map(Want::Var),
        ]
    };
    let how = prop_oneof![3 => Just(How::Take), 2 => Just(How::Read), 2 => Just(How::Absent)];
    (how, 0..KINDS.len(), [want(), want()])
}

type Bound = BTreeMap<usize, i64>;

/// Whether the row matches, and the variables bound afterwards.
fn matches(row: &Row, spec: &Spec, bound: &Bound) -> Option<Bound> {
    let mut bound = bound.clone();
    if row.0 != spec.1 {
        return None;
    }
    for (value, want) in row.1.iter().zip(spec.2) {
        let ok = match (want, *value) {
            (Want::Any, _) => true,
            (_, None) => false,
            (Want::Is(w), Some(v)) => v == w,
            (Want::Not(w), Some(v)) => v != w,
            (Want::Var(x), Some(v)) => *bound.entry(x).or_insert(v) == v,
        };
        if !ok {
            return None;
        }
    }
    Some(bound)
}

/// Whether these choices, one per guard, satisfy all guards.
fn holds(rows: &[Row], specs: &[Spec], picks: &[Option<usize>]) -> Option<Bound> {
    let mut bound = Bound::new();
    for (i, (spec, pick)) in specs.iter().zip(picks).enumerate() {
        match (spec.0, pick) {
            (How::Absent, _) => {
                let there = |r: &Row| r.2 != Fate::Dead && matches(r, spec, &bound).is_some();
                if rows.iter().any(there) {
                    return None;
                }
            }
            (How::Take, Some(p)) => {
                let again = (0..i).any(|j| specs[j].0 == How::Take && picks[j] == Some(*p));
                if again || rows[*p].2 != Fate::Open {
                    return None;
                }
                bound = matches(&rows[*p], spec, &bound)?;
            }
            (How::Read, Some(p)) => {
                if rows[*p].2 == Fate::Dead {
                    return None;
                }
                bound = matches(&rows[*p], spec, &bound)?;
            }
            (_, None) => return None,
        }
    }
    Some(bound)
}

/// The first solution in guard order, then order of creation.
fn brute_force(rows: &[Row], specs: &[Spec]) -> Option<(Vec<Option<usize>>, Bound)> {
    let mut all: Vec<Vec<Option<usize>>> = vec![vec![]];
    for spec in specs {
        let choices: Vec<Option<usize>> = match spec.0 {
            How::Absent => vec![None],
            _ => (0..rows.len()).map(Some).collect(),
        };
        all = all
            .iter()
            .flat_map(|p| choices.iter().map(move |c| [&p[..], &[*c]].concat()))
            .collect();
    }
    all.into_iter()
        .find_map(|picks| holds(rows, specs, &picks).map(|bound| (picks, bound)))
}

fn check(rows: Vec<Row>, specs: Vec<Spec>) {
    let clock = Arc::new(ManualClock::new(0));
    let mut e = Engine::open(&Location::Memory, Config::open("t"), clock.clone()).unwrap();
    let bob = e.principal("bob").unwrap();
    let mut ids = vec![];
    for row in &rows {
        let mut tuple = Tuple::new("s", KINDS[row.0]);
        for (name, v) in FIELDS.iter().zip(row.1) {
            if let Some(v) = v {
                tuple = tuple.field(*name, v);
            }
        }
        let out = e.out(&bob, tuple, &OutOpts::new().max_attempts(1));
        ids.push(out.unwrap().tuple.id());
    }
    for (fate, ms) in [(Fate::Dead, 10), (Fate::Leased, 1_000)] {
        for (row, id) in rows.iter().zip(&ids).filter(|(r, _)| r.2 == fate) {
            let t = Template::new("s", KINDS[row.0]).id(*id);
            let c = e.claim(&bob, &t, Duration::from_millis(ms)).unwrap();
            assert!(c.is_some());
        }
        clock.advance(Duration::from_millis(10));
        e.tick().unwrap();
    }

    let mut step = Step::new();
    for (how, kind, wants) in &specs {
        let mut t = Template::new("s", KINDS[*kind]);
        for (name, want) in FIELDS.iter().zip(wants) {
            t = match want {
                Want::Any => t,
                Want::Is(v) => t.eq(*name, *v),
                Want::Not(v) => t.ne(*name, *v),
                Want::Var(x) => t.var(*name, VARS[*x]),
            };
        }
        step = step.guard(match how {
            How::Take => Guard::Take(t),
            How::Read => Guard::Read(t),
            How::Absent => Guard::Absent(t),
        });
    }
    let got = e.step(&bob, &step).unwrap().map(|c| {
        let list = |s: &[Stored]| s.iter().map(Stored::id).collect::<Vec<_>>();
        (list(&c.taken), list(&c.read), c.bindings)
    });
    let expected = brute_force(&rows, &specs).map(|(picks, bound)| {
        let chosen = |how| {
            let all = specs.iter().zip(&picks);
            all.filter(|(s, _)| s.0 == how)
                .map(|(_, p)| ids[p.unwrap()])
                .collect::<Vec<_>>()
        };
        let bound = bound.into_iter();
        let bindings: Bindings = bound
            .map(|(x, v)| (VARS[x].to_owned(), Value::from(v)))
            .collect();
        (chosen(How::Take), chosen(How::Read), bindings)
    });
    assert_eq!(got, expected);
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 1500, failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn finds_the_first_solution_exactly_when_there_is_one(
        rows in prop::collection::vec(row(), 0..7),
        specs in prop::collection::vec(spec(), 1..5),
    ) {
        check(rows, specs);
    }
}
