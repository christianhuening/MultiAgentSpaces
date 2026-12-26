//! Evidence for a ticket, checked by somebody who has nothing but the file and the root key.
//!
//! `fixtures/ticket-evidence.json` is what "mas evidence export" gave after a hub, a runner, a
//! merge actor and a scripted agent had done a ticket with one job.

use std::path::{Path, PathBuf};

use mas_cli::evidence::{self, Bundle, Report, LIMITS, TICKET_LIMITS};
use mas_trust::TaskRole;
use serde_json::Value;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn check(change: impl FnOnce(&mut Bundle)) -> Report {
    let mut bundle = Bundle::load(&fixture("ticket-evidence.json")).unwrap();
    change(&mut bundle);
    let root = evidence::read_root_key(&fixture("ticket-root.pub.json")).unwrap();
    evidence::verify(&bundle, &root)
}

/// Keeps the tuples for which this holds; at least one has to go.
fn only(bundle: &mut Bundle, keep: impl Fn(&str, &Value) -> bool) {
    let before = bundle.tuples.len();
    bundle.tuples.retain(|t| {
        let fields = serde_json::to_value(&t.tuple.fields).unwrap();
        keep(&t.tuple.kind, &fields)
    });
    assert!(bundle.tuples.len() < before);
}

#[test]
fn a_merge_for_a_ticket_can_be_checked_without_the_hub() {
    let report = check(|_| {});
    assert!(report.verified && report.is_ticket, "{report}");
    let merge = &report.merges[0];
    assert_eq!((merge.role, merge.target.as_str()), (TaskRole::Code, "1"));
    assert_eq!((merge.runs.len(), merge.delegation.as_ref()), (3, None));
    let text = report.to_string();
    for says in [
        "VERIFIED: ticket double-prices-1649b5 in space acme-dev\n",
        "Job 1:\n",
        "FAILED the tests with those written for the ticket",
        "PASSED the tests it had before the patch",
    ] {
        assert!(text.contains(says), "{says}: {text}");
    }
    assert!(!text.contains("contract double"), "{text}");
    for limit in LIMITS.iter().chain(&TICKET_LIMITS) {
        assert!(text.contains(limit), "{limit}: {text}");
    }
}

#[test]
fn evidence_for_a_ticket_with_a_gap_is_not_accepted() {
    let is_run = |kind: &str, fields: &Value, phase: &str| {
        kind == "evidence" && fields["role"] == "code" && fields["phase"] == phase
    };
    for phase in ["control", "green", "regression"] {
        let report = check(|b| only(b, |kind, fields| !is_run(kind, fields, phase)));
        assert!(!report.verified, "{phase}: {report}");
        assert!(report.failures[0].contains("does not have the evidence"));
    }
    for (kind, says) in [
        ("patch", "does not have its signed patch"),
        ("verdict", "no positive verdict"),
        ("policy", "does not have the policy"),
        ("test-kit", "does not have the test kit"),
        ("merge-record", "no valid merge record"),
    ] {
        let report = check(|b| only(b, |k, _| k != kind));
        assert!(!report.verified, "{kind}");
        assert!(report.failures.iter().any(|f| f.contains(says)), "{report}");
    }
    // Another ticket's.
    let report = check(|b| b.contract = "other".into());
    assert!(!report.verified);
    assert!(report.failures[0].contains("it is about double-prices-1649b5"));
    // What is written beside the signature counts for nothing.
    let report = check(|b| {
        for t in &mut b.tuples {
            if t.tuple.kind == "evidence" {
                t.tuple.fields.insert("result".into(), "PASSED".into());
            }
        }
    });
    assert!(!report.verified, "{report}");
}
