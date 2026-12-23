//! JSON forms and matcher behaviour.

use std::collections::BTreeMap;

use mas_core::*;
use proptest::prelude::*;
use serde_json::json;

fn stored(tuple: Tuple) -> Stored {
    Stored {
        envelope: Envelope {
            id: 7,
            rev: 3,
            author: "bob".into(),
            owner: None,
            role: "agent".into(),
            provider: None,
            model: None,
            parents: vec![],
            trace: None,
            created_at: Timestamp(5),
            attempt: 1,
            max_attempts: 5,
            not_before: None,
            expires_at: None,
            dedup: None,
            lease: None,
            dead: false,
        },
        tuple,
    }
}

fn value() -> impl Strategy<Value = Value> {
    prop_oneof![
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::Int),
        ".{0,8}".prop_map(Value::Str),
    ]
}

fn constraint() -> impl Strategy<Value = Constraint> {
    prop_oneof![
        value().prop_map(Constraint::Eq),
        value().prop_map(Constraint::Ne),
        prop::collection::vec(value(), 0..4).prop_map(Constraint::In),
        ".{0,8}".prop_map(Constraint::Prefix),
        (any::<Option<i64>>(), any::<Option<i64>>())
            .prop_map(|(min, max)| Constraint::Range(Range { min, max })),
        Just(Constraint::Exists),
        Just(Constraint::Missing),
        "[a-z]{1,4}".prop_map(Constraint::Var),
    ]
}

fn meta_key() -> impl Strategy<Value = MetaKey> {
    use MetaKey::*;
    prop::sample::select(vec![
        Id, Author, Owner, Role, Provider, Model, Attempt, Leased, Dead,
    ])
}

proptest! {
    #[test]
    fn template_round_trips(
        fields in prop::collection::btree_map(".{0,6}", constraint(), 0..5),
        meta in prop::collection::btree_map(meta_key(), constraint(), 0..5),
    ) {
        let t = Template { space: "dev".into(), kind: "task".into(), fields, meta };
        let text = serde_json::to_string(&t).unwrap();
        prop_assert_eq!(serde_json::from_str::<Template>(&text).unwrap(), t);
    }

    #[test]
    fn glob_star_is_substring(a in "[ab]{0,5}", b in "[ab]{0,5}", c in "[ab]{0,5}") {
        let pattern = format!("*{b}*");
        let text = format!("{a}{b}{c}");
        prop_assert!(glob_match(&pattern, &text));
        prop_assert_eq!(glob_match(&pattern, &a), a.contains(&b));
    }
}

#[test]
fn hand_written_template() {
    let t: Template = serde_json::from_value(json!({
        "space": "dev", "kind": "task",
        "fields": {
            "realm": "B", "round": 2, "open": true,
            "role": {"ne": "expand"}, "state": {"in": ["open", "stalled"]},
            "ref": {"prefix": "refs/"}, "n": {"range": {"min": 0, "max": 3}},
            "a": {"exists": true}, "b": {"missing": true}, "c": {"var": "x"}
        },
        "meta": {"attempt": {"range": {"max": 1}}, "leased": false}
    }))
    .unwrap();
    let built = Template::new("dev", "task")
        .eq("realm", "B")
        .field("round", 2)
        .eq("open", true)
        .ne("role", "expand")
        .one_of("state", ["open", "stalled"])
        .prefix("ref", "refs/")
        .range("n", Some(0), Some(3))
        .exists("a")
        .missing("b")
        .var("c", "x")
        .meta(
            MetaKey::Attempt,
            Constraint::Range(Range {
                min: None,
                max: Some(1),
            }),
        )
        .leased(false);
    assert_eq!(t, built);
}

#[test]
fn malformed_templates_are_rejected() {
    for bad in [
        json!({"space": "s", "kind": "k", "fields": {"a": 1.5}}),
        json!({"space": "s", "kind": "k", "fields": {"a": 9223372036854775808u64}}),
        json!({"space": "s", "kind": "k", "fields": {"a": {}}}),
        json!({"space": "s", "kind": "k", "fields": {"a": {"nee": 1}}}),
        json!({"space": "s", "kind": "k", "fields": {"a": {"ne": 1, "prefix": "x"}}}),
        json!({"space": "s", "kind": "k", "fields": {"a": {"exists": false}}}),
        json!({"space": "s", "kind": "k", "fields": {"a": {"range": {"mn": 1}}}}),
        json!({"space": "s", "kind": "k", "meta": {"rev": 1}}),
        json!({"space": "s", "kind": "k", "field": {}}),
        json!({"space": "s"}),
    ] {
        assert!(
            serde_json::from_value::<Template>(bad.clone()).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn step_json_is_hand_writable() {
    let text = json!({
        "guards": [
            {"take": {"space": "dev", "kind": "lineage", "fields": {"head": {"var": "h"}}}},
            {"read": {"space": "dev", "kind": "policy"}},
            {"absent": {"space": "dev", "kind": "problem"}},
            {"consume": {"id": 1, "fence": 2}},
            {"holds": {"id": 3, "fence": 4}}
        ],
        "ops": [{"out": {
            "tuple": {"space": "dev", "kind": "change", "fields": {"from": {"$var": "h"}, "n": 1}},
            "opts": {"dedup": "k", "ttl_ms": 1000}
        }}],
        "idem": "once"
    });
    let step: Step = serde_json::from_value(text.clone()).unwrap();
    let built = Step::new()
        .take(Template::new("dev", "lineage").var("head", "h"))
        .read(Template::new("dev", "policy"))
        .absent(Template::new("dev", "problem"))
        .consume(1, 2)
        .holds(3, 4)
        .out_with(
            TupleExpr::new("dev", "change")
                .var("from", "h")
                .field("n", 1),
            OutOpts::new()
                .dedup("k")
                .ttl(std::time::Duration::from_secs(1)),
        )
        .idem("once");
    assert_eq!(step, built);
    assert_eq!(serde_json::to_value(&step).unwrap(), text);
    step.validate().unwrap();
}

#[test]
fn step_validation() {
    let t = || Template::new("s", "k");
    let invalid = [
        Step::new(),
        Step::new().out(TupleExpr::new("s", "k").var("a", "x")),
        Step::new()
            .absent(t().var("a", "x"))
            .out(TupleExpr::new("s", "k").var("a", "x")),
        Step::new().consume(1, 1).consume(1, 1),
        Step::new().out_with(Tuple::new("s", "k"), OutOpts::new().idem("x")),
    ];
    for step in invalid {
        assert!(matches!(step.validate(), Err(SpaceError::Invalid { .. })));
    }
}

#[test]
fn matching() {
    let s = stored(
        Tuple::new("s", "k")
            .field("str", "hello")
            .field("int", 5)
            .field("same", 5)
            .field("yes", true),
    );
    let t = || Template::new("s", "k");
    for m in [
        t(),
        t().eq("int", 5).eq("yes", true),
        t().ne("int", "5"),
        t().one_of("str", ["x", "hello"]),
        t().prefix("str", "he"),
        t().range("int", Some(5), Some(5)),
        t().range("int", None, None),
        t().exists("int").missing("nope"),
        t().var("int", "x").var("same", "x"),
        t().id(7).meta(MetaKey::Author, "bob").dead(false),
        t().meta(MetaKey::Owner, Constraint::Missing),
    ] {
        assert!(m.matches(&s), "{m:?}");
    }
    for m in [
        Template::new("s", "other"),
        Template::new("other", "k"),
        t().eq("int", "5"),
        t().ne("nope", 1),
        t().prefix("int", ""),
        t().range("str", None, None),
        t().range("int", Some(6), None),
        t().missing("int"),
        t().var("nope", "x"),
        t().var("int", "x").var("str", "x"),
        t().leased(true),
        t().id(u64::MAX),
    ] {
        assert!(!m.matches(&s), "{m:?}");
    }

    let bound: Bindings = BTreeMap::from([("x".to_string(), Value::Int(6))]);
    assert!(t().var("int", "x").match_with(&s, &bound).is_none());
    let got = t().var("int", "y").match_with(&s, &bound).unwrap();
    assert_eq!(got.get("y"), Some(&Value::Int(5)));
    assert_eq!(got.get("x"), Some(&Value::Int(6)));
}

#[test]
fn envelope_and_errors_round_trip() {
    let mut s = stored(Tuple::new("s", "k").payload(json!({"a": [1.5, null]})));
    s.envelope.lease = Some(Lease {
        holder: "w".into(),
        expires_at: Timestamp(9),
        fence: 4,
    });
    let text = serde_json::to_string(&s).unwrap();
    assert_eq!(serde_json::from_str::<Stored>(&text).unwrap(), s);

    let e = SpaceError::Denied {
        principal: "p".into(),
        verb: Verb::Take,
        space: "s".into(),
        kind: "k".into(),
    };
    let v = serde_json::to_value(&e).unwrap();
    assert_eq!(v["code"], "denied");
    assert_eq!(serde_json::from_value::<SpaceError>(v).unwrap(), e);
}

#[test]
fn rules_and_globs() {
    assert!(glob_match("merge-*", "merge-record"));
    assert!(!glob_match("merge-*", "verdict"));
    assert!(glob_match("a?c*", "abc"));
    assert!(!glob_match("", "x"));
    let bob = Principal::new("bob", "agent");
    let rule = Rule::role("agent", "dev", "task*", [Verb::Read, Verb::Claim]);
    assert!(rule.permits(&bob, Verb::Claim, "dev", "task"));
    assert!(!rule.permits(&bob, Verb::Out, "dev", "task"));
    assert!(!rule.permits(&bob, Verb::Read, "prod", "task"));
    let nobody = Rule {
        role: None,
        principal: None,
        ..rule
    };
    assert!(!nobody.permits(&bob, Verb::Claim, "dev", "task"));
}
