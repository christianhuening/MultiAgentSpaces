//! All actors together over HTTP, each with its own profile and nothing else, and the
//! evidence they leave behind.

mod common;

use std::sync::OnceLock;

use common::{Assembled, A_MINUTE};
use mas_cli::actors::Extent;
use mas_cli::evidence::{self, Bundle, Report};
use mas_cli::{doctor, ledger, moves, owner};
use mas_core::{OutOpts, Space};
use mas_demo::{names, repo_fixtures_dir, DemoOptions, DemoWorld, CONTRACT};
use mas_trust::{
    canonical_json, sign_statement, Audience, DsseEnvelope, KeyPair, Predicate, PublicKey,
    Revocation, Role, Statement, TaskRole, TrustedKey, Verifier,
};
use mas_vocab::kinds::{MergeRecord, Patch, Policy, Rejection, Task, Verdict};
use mas_vocab::{scan_kind, CommitId, Kind, DEFAULT_SPACE};
use serde_json::{json, Value};

/// The evidence of a change that went all the way, the key to check it with, and those of
/// everybody who took part.
type Finished = (Bundle, PublicKey, Vec<KeyPair>);

fn finished() -> &'static Finished {
    static ONCE: OnceLock<Finished> = OnceLock::new();
    ONCE.get_or_init(|| {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(a_change_with_dave_away())
    })
}

async fn a_change_with_dave_away() -> Finished {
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

    let (entries, unreadable) = ledger::ledger(&space, "dev", None).await.unwrap();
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
    let keys = s.world.world.keys().values().cloned().collect();
    s.stop().await;
    (bundle, root, keys)
}

#[test]
fn a_breaking_change_goes_all_the_way() {
    let (bundle, root, _) = finished();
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

/// The number of the patch is not signed, and anybody can put a record up again with another one.
#[test]
fn a_spoilt_copy_of_a_merge_record_says_nothing_against_the_merge() {
    let of_b = |t: &Value| t["fields"]["realm"] == "b";
    let mut bundle = serde_json::to_value(&finished().0).unwrap();
    let mut copy = pick(&mut bundle, "merge-record", of_b)[0].clone();
    copy["tuple"]["payload"]["patch"] = json!(999_999);
    let end = bundle["exported"]["rev"].as_u64().unwrap();
    copy["envelope"]["id"] = json!(1_000_000);
    copy["envelope"]["rev"] = json!(end + 1);
    bundle["tuples"].as_array_mut().unwrap().push(copy);
    let report = check(&bundle);
    assert_eq!(report.failures, Vec::<String>::new());
    assert_eq!(report.merges.len(), 5);
    // By itself it is nothing.
    drop_tuples(&mut bundle, "evidence", of_b);
    assert!(!check(&bundle).verified);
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
            "statement was made for space \"mas-demo\", this is space \"elsewhere\"",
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

/// One that could not be carried out is made again, and the merge rests on the second.
#[test]
fn the_last_decision_before_a_merge_is_the_one_that_is_checked() {
    let mut bundle = serde_json::to_value(&finished().0).unwrap();
    let of_b = |t: &Value| t["fields"]["realm"] == "b";
    let mut first = pick(&mut bundle, "verdict", of_b).remove(0).clone();
    first["tuple"]["payload"]["evaluation"]["lines"] = json!([]);
    first["envelope"]["id"] = json!(1_000_000);
    let rev = first["envelope"]["rev"].as_u64().unwrap();
    first["envelope"]["rev"] = json!(rev - 1);
    bundle["tuples"].as_array_mut().unwrap().insert(0, first);
    let report = check(&bundle);
    assert!(report.verified, "{report}");
}

/// A consumer whose owner's key was revoked since is still one.
#[test]
fn a_consumer_does_not_disappear_with_the_key_of_its_owner() {
    let (bundle, root, keys) = finished();
    let mut bundle = serde_json::to_value(bundle).unwrap();
    let of_c = |t: &Value| t["fields"]["realm"] == "c";
    drop_tuples(&mut bundle, "obligation", of_c);
    drop_tuples(&mut bundle, "merge-record", of_c);
    let mut newer = pick(&mut bundle, "trust-policy", |_| true)
        .remove(0)
        .clone();
    let envelope = newer["tuple"]["payload"]["envelope"].clone();
    let envelope: DsseEnvelope = serde_json::from_value(envelope).unwrap();
    let mut trust = Verifier::new(root.clone(), "mas-demo", &envelope)
        .unwrap()
        .trust_policy()
        .clone();
    let carol = |k: &&TrustedKey| k.role == Role::Owner && k.subject == "carol";
    let key_id = trust.keys.iter().find(carol).unwrap().key_id.clone();
    trust.version += 1;
    trust.revoked.push(Revocation {
        key_id,
        distrust_from_rev: 0,
    });
    let root_key = keys.iter().find(|k| k.public() == *root).unwrap();
    let signed = sign_statement(&Statement::new(trust.clone()).unwrap(), root_key).unwrap();
    newer["tuple"]["payload"]["envelope"] = serde_json::to_value(signed).unwrap();
    newer["tuple"]["fields"]["version"] = json!(trust.version);
    newer["envelope"]["id"] = json!(1_000_000);
    bundle["tuples"].as_array_mut().unwrap().push(newer);
    let failures = check(&bundle).failures.join("\n");
    assert!(
        failures.contains("no earlier merge of theirs: c"),
        "{failures}"
    );
}

/// The keys of two merge actors were stolen, all they have signed is signed again, in the
/// opposite order, and another realm has begun to use the contract in between. What was so when
/// a merge was decided on is what counts.
#[test]
fn merges_put_on_record_again_are_judged_by_when_they_were_decided() {
    let (bundle, root, keys) = finished();
    let mut bundle = serde_json::to_value(bundle).unwrap();
    let root_key = keys.iter().find(|k| k.public() == *root).unwrap();
    let mut newer = pick(&mut bundle, "trust-policy", |_| true)
        .remove(0)
        .clone();
    let envelope = newer["tuple"]["payload"]["envelope"].clone();
    let envelope: DsseEnvelope = serde_json::from_value(envelope).unwrap();
    let mut trust = Verifier::new(root.clone(), "mas-demo", &envelope)
        .unwrap()
        .trust_policy()
        .clone();
    let mut successors = Vec::new();
    for realm in ["a", "b"] {
        let name = names::merge_actor(realm);
        let old = |k: &&TrustedKey| k.role == Role::MergeActor && k.subject == name;
        let key_id = trust.keys.iter().find(old).unwrap().key_id.clone();
        trust.revoked.push(Revocation {
            key_id,
            distrust_from_rev: 0,
        });
        let new = KeyPair::generate();
        let listed = TrustedKey::new(new.public(), Role::MergeActor, &name, &[realm]);
        trust.keys.push(listed);
        successors.push((realm, new));
    }
    let dave = |k: &&mut TrustedKey| k.role == Role::Owner && k.subject == "dave";
    let dave = trust.keys.iter_mut().find(dave).unwrap();
    dave.realms.push("e".into());
    trust.version += 1;

    let mut last = 1_000_000;
    let mut stamp = |tuple: &mut Value| {
        last += 1;
        tuple["envelope"]["id"] = json!(last);
        tuple["envelope"]["rev"] = json!(last);
    };
    let signed = sign_statement(&Statement::new(trust.clone()).unwrap(), root_key).unwrap();
    newer["tuple"]["payload"]["envelope"] = serde_json::to_value(signed).unwrap();
    newer["tuple"]["fields"]["version"] = json!(trust.version);
    stamp(&mut newer);
    let mut late = pick(&mut bundle, "dependency", |t| t["fields"]["realm"] == "d")
        .remove(0)
        .clone();
    late["tuple"]["fields"]["realm"] = json!("e");
    stamp(&mut late);
    let tuples = bundle["tuples"].as_array_mut().unwrap();
    for kind in ["verdict", "merge-record"] {
        for tuple in tuples.iter_mut().rev() {
            let realm = tuple["tuple"]["fields"]["realm"].clone();
            let new = successors.iter().find(|(r, _)| realm == *r);
            if let Some((_, key)) = new.filter(|_| tuple["tuple"]["kind"] == kind) {
                let envelope = &mut tuple["tuple"]["payload"]["envelope"];
                let old: DsseEnvelope = serde_json::from_value(envelope.clone()).unwrap();
                let payload = old.payload_bytes().unwrap();
                let mut signed = DsseEnvelope::unsigned(old.payload_type.clone(), &payload);
                signed.add_signature(key).unwrap();
                *envelope = serde_json::to_value(signed).unwrap();
                stamp(tuple);
            }
        }
    }
    tuples.extend([newer, late]);
    tuples.sort_by_key(|t| t["envelope"]["id"].as_u64());
    let report = check(&bundle);
    assert!(report.verified, "{report}");
    let covered = |m: &evidence::Merge| m.consumers.iter().map(|c| c.realm.clone()).collect();
    let covered: Vec<Vec<String>> = report.merges.iter().map(covered).collect();
    assert!(
        covered.contains(&vec!["b".into(), "c".into(), "d".into()]),
        "{report}"
    );

    // Unless it is known when that was, the newcomer would have had to adapt.
    drop_tuples(&mut bundle, "merge-intent", |_| true);
    let failures = check(&bundle).failures.join("\n");
    assert!(failures.contains("no earlier merge"), "{failures}");
}

#[test]
fn a_bundle_counts_for_nothing_under_another_root_key() {
    let bundle = &finished().0;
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

/// The envelope of a tuple as the same keys would sign it in the space `elsewhere`.
fn moved_elsewhere(tuple: &mut Value) {
    let envelope = &tuple["tuple"]["payload"]["envelope"];
    let old: DsseEnvelope = serde_json::from_value(envelope.clone()).unwrap();
    let mut statement: Value = serde_json::from_slice(&old.payload_bytes().unwrap()).unwrap();
    let audience = &mut statement["predicate"]["audience"]["space_id"];
    assert_eq!(*audience, "mas-demo");
    *audience = json!("elsewhere");
    // Some are named by their own digest.
    fn renamed<P: Predicate>(statement: Value) -> Vec<u8> {
        let predicate = serde_json::from_value(statement["predicate"].clone()).unwrap();
        Statement::<P>::new(predicate).unwrap().payload().unwrap()
    }
    let payload = match tuple["tuple"]["kind"].as_str().unwrap() {
        "trust-policy" => renamed::<mas_trust::TrustPolicy>(statement),
        "policy" => renamed::<mas_trust::Policy>(statement),
        "delegation" => renamed::<mas_trust::Delegation>(statement),
        _ => canonical_json(&statement).unwrap(),
    };
    let mut new = DsseEnvelope::unsigned(old.payload_type.clone(), &payload);
    for signature in &old.signatures {
        let mut keys = finished().2.iter();
        let key = keys.find(|k| k.key_id() == signature.keyid).unwrap();
        new.add_signature(key).unwrap();
    }
    tuple["tuple"]["payload"]["envelope"] = serde_json::to_value(new).unwrap();
}

/// Two spaces with the same root key and the same people can be told apart, whatever is
/// mixed.
#[test]
fn a_bundle_that_mixes_spaces_is_not_verified() {
    let genuine = serde_json::to_value(&finished().0).unwrap();
    for kind in [
        "trust-policy",
        "policy",
        "delegation",
        "evidence",
        "verdict",
        "merge-record",
    ] {
        // In place of a genuine one, and beside them all.
        for instead in [true, false] {
            let mut bundle = genuine.clone();
            let tuple = pick(&mut bundle, kind, |_| true).remove(0);
            if instead {
                moved_elsewhere(tuple);
            } else {
                let mut more = tuple.clone();
                more["envelope"]["id"] = json!(1_000_000);
                moved_elsewhere(&mut more);
                bundle["tuples"].as_array_mut().unwrap().push(more);
            }
            let report = check(&bundle);
            assert!(!report.verified, "{kind}");
            assert!(report.to_string().starts_with("NOT VERIFIED"), "{kind}");
            let why = "statement was made for space \"elsewhere\", this is space \"mas-demo\"";
            let failures = report.failures.join("\n");
            let line = format!("{kind} tuple ");
            let named = report.failures.iter();
            let mut named = named.filter(|f| f.starts_with(&line) && f.contains(why));
            assert!(named.next().is_some(), "{kind}: {failures}");
        }
    }
}

/// Everything here was signed by those entitled to, and put up by themselves, but for another
/// space.
#[tokio::test(flavor = "multi_thread")]
async fn what_was_signed_for_another_space_does_not_get_into_the_evidence() {
    let s = Assembled::hub_only().await;
    let here = &s.world.world;
    let options = DemoOptions {
        space_id: "elsewhere".into(),
        ..DemoOptions::default()
    };
    let dir = s.dir.path().join("there");
    let there = DemoWorld::create(&repo_fixtures_dir(), &dir, options)
        .await
        .unwrap();
    assert_eq!(there.root_public(), here.root_public());

    let realm = there.realm("b").unwrap();
    let mut policy = realm.policy.clone();
    policy.version = 2;
    let policy = Policy::sign(&policy, there.key(&names::owner("bob")).unwrap()).unwrap();
    let candidate = CommitId::new("ab".repeat(20)).unwrap();
    let key = there.key(&names::merge_actor("b")).unwrap();
    let audience = Audience::new(there.space_id());
    let lineage = mas_trust::Lineage {
        contract: CONTRACT.into(),
        target: there.d1().into(),
    };
    let record = Statement::new(mas_trust::MergeRecord {
        audience: audience.clone(),
        realm: "b".into(),
        base: realm.head.to_string(),
        candidate: candidate.to_string(),
        observed_ref: "refs/heads/main".into(),
        role: TaskRole::Adapt,
        lineage: lineage.clone(),
    });
    let record = MergeRecord {
        realm: "b".into(),
        contract: lineage.contract.clone(),
        target: lineage.target.clone(),
        base: realm.head.clone(),
        candidate: candidate.clone(),
        role: TaskRole::Adapt,
        envelope: mas_trust::sign_statement(&record.unwrap(), key).unwrap(),
        patch: 1,
        task: "none".into(),
    };
    let nothing = || mas_trust::Digest::of_bytes("");
    let verdict = Statement::new(mas_trust::Verdict {
        audience,
        realm: "b".into(),
        obligation: None,
        candidate: candidate.to_string(),
        policy_digest: nothing(),
        extra_lines_digest: None,
        bundle_digest: nothing(),
        satisfied: true,
    });
    let verdict = Verdict {
        realm: "b".into(),
        contract: lineage.contract,
        target: lineage.target,
        subject: candidate,
        satisfied: true,
        envelope: mas_trust::sign_statement(&verdict.unwrap(), key).unwrap(),
        evaluation: Value::Null,
    };
    let delegation = there.delegation("d", "alice").unwrap();
    let mut planted = Vec::new();
    for (who, tuple) in [
        (names::owner("bob"), policy.to_tuple(DEFAULT_SPACE)),
        (names::owner("dave"), delegation.to_tuple(DEFAULT_SPACE)),
        (names::merge_actor("b"), verdict.to_tuple(DEFAULT_SPACE)),
        (names::merge_actor("b"), record.to_tuple(DEFAULT_SPACE)),
    ] {
        let p = s.world.participant(&who).unwrap();
        let out = p.space().out(tuple.unwrap(), OutOpts::new()).await.unwrap();
        planted.push((out.tuple.tuple.kind.clone(), out.tuple.id()));
    }

    let why = "statement was made for space \"elsewhere\", this is space \"mas-demo\"";
    let (bundle, left_out) = evidence::export(&s.observer, CONTRACT).await.unwrap();
    for (kind, id) in &planted {
        let line = format!("{kind} tuple {id}: {why}");
        assert!(left_out.contains(&line), "{line}: {left_out:#?}");
        assert!(bundle.tuples.iter().all(|t| t.id() != *id), "{kind}");
    }
    assert_eq!(left_out.len(), planted.len(), "{left_out:#?}");

    let alice = s.world.participant(&names::agent("alice")).unwrap();
    let report = doctor::examine(&alice, &doctor::Agent::Command, &mut |_| ()).await;
    let about = |what: &str| report.checks.iter().find(|c| c.what == what);
    let delegated = about("delegation from realm d").unwrap();
    assert_eq!(delegated.finding, doctor::Finding::Warning);
    assert!(delegated.detail.contains(why), "{}", delegated.detail);
    assert!(about("realm a").is_some() && about("realm d").is_none());
    s.stop().await;
}
