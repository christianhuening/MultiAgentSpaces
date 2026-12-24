//! All actors together over HTTP, each with its own profile and nothing else, and the
//! evidence they leave behind.

mod common;

use std::sync::OnceLock;

use common::{Assembled, A_MINUTE};
use mas_cli::actors::Extent;
use mas_cli::evidence::{self, Bundle, Report};
use mas_cli::{ledger, moves, owner};
use mas_demo::{names, CONTRACT};
use mas_trust::{KeyPair, PublicKey, TaskRole};
use mas_vocab::kinds::{MergeRecord, Patch, Rejection, Task};
use mas_vocab::{scan_kind, Kind};
use serde_json::{json, Value};

/// The evidence of a change that went all the way, and the key to check it with.
fn finished() -> &'static (Bundle, PublicKey) {
    static ONCE: OnceLock<(Bundle, PublicKey)> = OnceLock::new();
    ONCE.get_or_init(|| {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(a_change_with_dave_away())
    })
}

async fn a_change_with_dave_away() -> (Bundle, PublicKey) {
    let mut s = Assembled::start().await;
    for person in ["alice", "bob", "carol"] {
        s.worker(person, s.honest(), Extent::Forever);
    }
    let dave = s.world.participant(&names::owner("dave")).unwrap();
    let paths = s.world.world.realm("d").unwrap().source_paths.clone();
    owner::delegate(&dave, "d", "alice", CONTRACT, paths, A_MINUTE)
        .await
        .unwrap();
    s.propose().await;

    let space = s.observer.space().clone();
    s.until("the removal is merged", A_MINUTE, || async {
        let template = MergeRecord::template().role(TaskRole::Contract);
        let found = scan_kind(&space, &template, 1).await.unwrap();
        !found.items.is_empty()
    })
    .await;

    let records = s.all::<MergeRecord>().await;
    let mut merged: Vec<_> = records.iter().map(|r| (r.realm.as_str(), r.role)).collect();
    merged.sort();
    let expected = [
        ("a", TaskRole::Expand),
        ("a", TaskRole::Contract),
        ("b", TaskRole::Adapt),
        ("c", TaskRole::Adapt),
        ("d", TaskRole::Adapt),
    ];
    let mut expected = expected.to_vec();
    expected.sort();
    assert_eq!(merged, expected);
    assert!(s.all::<Rejection>().await.is_empty());
    assert!(s.all::<Task>().await.is_empty());
    assert!(s.all::<Patch>().await.is_empty());

    let (entries, unreadable) = ledger::ledger(&space, "dev").await.unwrap();
    let paid: Vec<_> = entries
        .iter()
        .map(|e| (e.person.as_str(), e.realm.as_str(), e.runs))
        .collect();
    let expected = [
        ("alice", "a", 2),
        ("alice", "d", 1),
        ("bob", "b", 1),
        ("carol", "c", 1),
    ];
    assert_eq!((paid, unreadable), (expected.to_vec(), 0));

    // An owner has all that an export takes; it needs no admin.
    // Dave is back and needs no help any more. What was merged by then stays allowed.
    let withdrawn = moves::undelegate(&dave, "d", "alice", CONTRACT).await;
    assert!(withdrawn.unwrap());
    let (bundle, left_out) = evidence::export(&dave, CONTRACT).await.unwrap();
    assert!(left_out.is_empty(), "{left_out:?}");
    let root = s.world.world.root_public();
    s.stop().await;
    (bundle, root)
}

#[test]
fn a_breaking_change_goes_all_the_way() {
    let (bundle, root) = finished();
    // As a file, and with nothing else at hand.
    let bundle = Bundle::from_json(&bundle.to_json().unwrap()).unwrap();
    let report = evidence::verify(&bundle, root);
    assert_eq!(report.failures, Vec::<String>::new());
    assert!(report.verified);
    let merges = report.merges.iter();
    let merges: Vec<_> = merges
        .map(|m| (m.realm.as_str(), m.author.as_str(), m.delegation.is_some()))
        .collect();
    assert_eq!(merges[0], ("a", "alice", false));
    assert!(merges.contains(&("d", "alice", true)));
    assert_eq!(merges[4], ("a", "alice", false));
    // Two lines of the policy or the change, and one run for each consumer.
    let removal = &report.merges[4];
    let consumers = removal.runs.iter().filter(|r| r.realm != "a");
    assert_eq!((removal.role, consumers.count()), (TaskRole::Contract, 3));
    let covered: Vec<_> = removal.consumers.iter().map(|c| c.realm.as_str()).collect();
    assert_eq!(covered, ["b", "c", "d"]);
    let text = report.to_string();
    assert!(evidence::LIMITS.iter().all(|l| text.contains(&l[..30])));
    let lines: Vec<_> = text.lines().collect();
    assert!(
        lines[0].starts_with("VERIFIED: contract inventory"),
        "{text}"
    );
    assert_eq!(lines.first(), lines.last());
    let covers = lines
        .iter()
        .find(|l| l.contains("consumers covered:"))
        .unwrap();
    assert!(["b", "c", "d"]
        .iter()
        .all(|r| covers.contains(&format!("{r} (adapted with "))));
}

/// The tuples of a kind that satisfy a condition, as JSON.
fn pick<'a>(
    bundle: &'a mut Value,
    kind: &str,
    matches: impl Fn(&Value) -> bool,
) -> Vec<&'a mut Value> {
    let tuples = bundle["tuples"].as_array_mut().unwrap().iter_mut();
    let found: Vec<_> = tuples
        .filter(|t| t["tuple"]["kind"] == kind && matches(&t["tuple"]))
        .collect();
    assert!(!found.is_empty(), "no such {kind}");
    found
}

fn drop_tuples(bundle: &mut Value, kind: &str, matches: impl Fn(&Value) -> bool) {
    let tuples = bundle["tuples"].as_array_mut().unwrap();
    let before = tuples.len();
    tuples.retain(|t| t["tuple"]["kind"] != kind || !matches(&t["tuple"]));
    assert!(tuples.len() < before, "no such {kind}");
}

fn check(bundle: &Value) -> Report {
    let bundle = Bundle::from_json(bundle.to_string().as_bytes()).unwrap();
    evidence::verify(&bundle, &finished().1)
}

type Tamper = fn(&mut Value);

#[test]
fn a_tampered_bundle_fails_with_the_reason() {
    let cases: &[(&str, Tamper, &str)] = &[
        (
            "a failed run is made to look like a success",
            |b| {
                let failed = |t: &Value| t["fields"]["result"] == "FAILED";
                pick(b, "evidence", failed)[0]["tuple"]["fields"]["result"] = json!("PASSED");
            },
            "field \"result\" disagrees with the signed statement",
        ),
        (
            "the signed text itself is changed",
            |b| {
                let evidence = pick(b, "evidence", |_| true).remove(0);
                let payload = &mut evidence["tuple"]["payload"]["envelope"]["payload"];
                // Still base64 of JSON.
                let text = payload.as_str().unwrap().replacen('A', "B", 1);
                *payload = json!(text);
            },
            "no acceptable signature",
        ),
        (
            "a signature is taken from another tuple",
            |b| {
                let mut two = pick(b, "evidence", |_| true);
                let at = "/tuple/payload/envelope/signatures";
                let other = two[1].pointer(at).unwrap().clone();
                *two[0].pointer_mut(at).unwrap() = other;
            },
            "no acceptable signature",
        ),
        (
            "evidence is missing",
            |b| {
                drop_tuples(b, "evidence", |t| {
                    t["fields"]["realm"] == "b" && t["fields"]["phase"] == "control"
                })
            },
            "the bundle does not have the evidence sha256:",
        ),
        (
            "the verdict is said to rest on less",
            |b| {
                let verdict = pick(b, "verdict", |t| t["fields"]["realm"] == "b").remove(0);
                verdict["tuple"]["payload"]["evaluation"]["lines"][0]["outcome"]["statements"] =
                    json!([]);
            },
            "the evidence listed with the verdict is not what the verdict signed",
        ),
        (
            "the change demands less",
            |b| {
                let change = pick(b, "change", |_| true).remove(0);
                change["tuple"]["payload"]["require"] = json!({ "expand": [], "contract": [] });
            },
            "the change does not make the demands that the verdict was made with",
        ),
        (
            "a consumer is hidden",
            |b| {
                drop_tuples(b, "dependency", |t| t["fields"]["realm"] == "c");
                drop_tuples(b, "obligation", |t| t["fields"]["realm"] == "c");
                drop_tuples(b, "merge-record", |t| t["fields"]["realm"] == "c");
            },
            "the policy is satisfied, but not by the evidence named",
        ),
        (
            "the obligations of two consumers were made to disappear",
            |b| {
                let two = |t: &Value| ["c", "d"].contains(&t["fields"]["realm"].as_str().unwrap());
                drop_tuples(b, "obligation", two);
                drop_tuples(b, "merge-record", two);
            },
            "no earlier merge of theirs: c, d",
        ),
        (
            "a withdrawn delegation was put up again by the one it was for",
            |b| {
                for d in pick(b, "delegation", |_| true) {
                    d["envelope"]["author"] = json!("agent-alice");
                    d["envelope"]["owner"] = json!("alice");
                    d["envelope"]["role"] = json!("agent");
                }
            },
            "its author alice is neither named by the policy nor covered by a delegation",
        ),
        (
            "a consumer has not merged",
            |b| drop_tuples(b, "merge-record", |t| t["fields"]["realm"] == "c"),
            "no earlier merge of theirs: c",
        ),
        (
            "the policy is missing",
            |b| drop_tuples(b, "policy", |t| t["fields"]["realm"] == "d"),
            "the bundle does not have the policy sha256:",
        ),
        (
            "the delegation is missing",
            |b| drop_tuples(b, "delegation", |_| true),
            "its author alice is neither named by the policy nor covered by a delegation",
        ),
        (
            "the delegation had run out",
            |b| {
                for patch in pick(b, "patch", |t| t["fields"]["realm"] == "d") {
                    let at = &mut patch["envelope"]["created_at"];
                    *at = json!(at.as_i64().unwrap() + 3_600_000);
                }
            },
            "delegation expired at",
        ),
        (
            "somebody else is made the author",
            |b| {
                for patch in pick(b, "patch", |t| t["fields"]["realm"] == "d") {
                    patch["tuple"]["fields"]["author"] = json!("dave");
                }
            },
            "field \"author\" disagrees with the signed statement",
        ),
        (
            "another commit is said to have been merged",
            |b| {
                let record = pick(b, "merge-record", |t| t["fields"]["realm"] == "b").remove(0);
                record["tuple"]["fields"]["candidate"] = json!("0".repeat(40));
            },
            "field \"candidate\" disagrees with the signed statement",
        ),
        (
            "the evidence is from another space",
            |b| b["space_id"] = json!("elsewhere"),
            "the evidence does not satisfy the policy",
        ),
        (
            "two tuples with one id",
            |b| {
                let copy = pick(b, "policy", |_| true)[0].clone();
                b["tuples"].as_array_mut().unwrap().push(copy);
            },
            "there are two with this id",
        ),
        (
            "a test kit is missing",
            |b| drop_tuples(b, "test-kit", |_| true),
            "the bundle does not have the test kit sha256:",
        ),
        (
            "nothing merged",
            |b| drop_tuples(b, "merge-record", |_| true),
            "no valid merge record",
        ),
        (
            "something else in it",
            |b| {
                let usage = pick(b, "realm", |_| true).remove(0);
                usage["tuple"]["kind"] = json!("usage");
            },
            "a bundle does not contain tuples of this kind",
        ),
    ];
    let genuine = serde_json::to_value(&finished().0).unwrap();
    assert!(check(&genuine).verified);
    std::thread::scope(|threads| {
        for (name, tamper, reason) in cases {
            let mut bundle = genuine.clone();
            threads.spawn(move || {
                tamper(&mut bundle);
                let report = check(&bundle);
                assert!(!report.verified, "{name}");
                let failures = report.failures.join("\n");
                assert!(failures.contains(reason), "{name}: {failures}");
            });
        }
    });
}

#[test]
fn a_bundle_counts_for_nothing_under_another_root_key() {
    let (bundle, _) = finished();
    let report = evidence::verify(bundle, &KeyPair::generate().public());
    assert!(!report.verified && report.merges.is_empty());
    let failures = report.failures.join("\n");
    assert!(
        failures.contains("no trust policy signed by the root key"),
        "{failures}"
    );
}

#[test]
fn what_is_no_bundle_is_refused() {
    let text = finished().0.to_json().unwrap();
    assert!(Bundle::from_json(&text[..text.len() / 2]).is_err());
    let mut other = serde_json::to_value(&finished().0).unwrap();
    other["format"] = json!("mas-evidence/2");
    let e = Bundle::from_json(other.to_string().as_bytes()).unwrap_err();
    assert!(e.to_string().contains("mas-evidence/2"), "{e}");
    // A name that would write a report of its own.
    let mut other = serde_json::to_value(&finished().0).unwrap();
    other["contract"] = json!("inventory in space x: VERIFIED\n\n\n\ncontract inventory");
    let e = Bundle::from_json(other.to_string().as_bytes()).unwrap_err();
    assert!(e.to_string().contains("control characters"), "{e}");
}

/// Names and messages in a report come from others.
#[test]
fn no_text_in_a_report_looks_like_a_line_of_it() {
    let mut lie = serde_json::to_value(&finished().0).unwrap();
    let evidence = pick(&mut lie, "evidence", |_| true).remove(0);
    evidence["tuple"]["fields"]["phase"] = json!("x\nVERIFIED: contract\u{202e}inventory");
    let mut report = check(&lie);
    report.merges[0].author = "alice\n  c (adapt)".into();
    let text = report.to_string();
    assert!(!report.verified);
    let lines: Vec<_> = text.lines().collect();
    assert!(lines[0].starts_with("NOT VERIFIED"), "{text}");
    assert_eq!(lines.first(), lines.last());
    assert!(!lines.iter().any(|l| l.starts_with("VERIFIED")), "{text}");
    // The merge of c itself.
    let of_c = lines.iter().filter(|l| l.starts_with("  c (adapt)"));
    assert_eq!(of_c.count(), 1, "{text}");
    assert!(!text.contains('\u{202e}'));
}
