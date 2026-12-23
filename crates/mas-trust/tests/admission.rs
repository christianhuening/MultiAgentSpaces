//! Who may offer a patch, and which paths it may touch.
mod common;
use common::*;
use mas_trust::*;

fn delegated(change: impl FnOnce(&mut Delegation)) -> VerifiedStatement {
    let mut d = delegation();
    change(&mut d);
    let signer = if d.realm == "C" { owner_c() } else { owner_b() };
    verifier()
        .verify(&sign(d, &signer), Observed::default())
        .unwrap()
}

fn admit(author: &str, d: &[VerifiedStatement], paths: &[&str]) -> Admission {
    is_patch_author_admitted(&policy(), author, d, t(11), "orders", paths)
}

fn refusal(d: VerifiedStatement, paths: &[&str]) -> DelegationRefusal {
    match admit("dave", &[d], paths) {
        Admission::Refused(mut r) if r.len() == 1 => r.remove(0).1,
        other => panic!("{other:?}"),
    }
}

#[test]
fn listed_persons_and_delegates_are_admitted() {
    assert_eq!(admit("bob", &[], &["x"]), Admission::PatchFrom);
    assert_eq!(admit("dave", &[], &["x"]), Admission::Refused(vec![]));
    let d = delegated(|_| {});
    let digest = d.digest().clone();
    // One that does not fit does not spoil one that does.
    let other = delegated(|d| d.contract = "billing".into());
    let got = admit("dave", &[other, d], &["src/a/b.rs", "Cargo.toml"]);
    assert!(got.is_admitted());
    assert_eq!(got, Admission::Delegated(digest));
}

#[test]
fn delegations_are_scoped() {
    use DelegationRefusal::*;
    let ok = ["src/a.rs"];
    assert_eq!(
        refusal(delegated(|d| d.contract = "billing".into()), &ok),
        WrongContract("billing".into())
    );
    assert_eq!(
        refusal(delegated(|d| d.grantee = "erin".into()), &ok),
        WrongGrantee("erin".into())
    );
    assert_eq!(
        refusal(delegated(|d| d.realm = "C".into()), &ok),
        WrongRealm("C".into())
    );
    assert_eq!(
        refusal(delegated(|d| d.expires_at = t(11)), &ok),
        Expired(t(11))
    );
    assert_eq!(
        refusal(delegated(|d| d.paths.clear()), &ok),
        PathsOutsideAllowlist(vec!["src/a.rs".into()])
    );
    for path in [
        "deploy.yaml",
        "sub/Cargo.toml",
        "src/../deploy.yaml",
        "/src/a.rs",
        "src",
    ] {
        assert_eq!(
            refusal(delegated(|_| {}), &["src/a.rs", path]),
            PathsOutsideAllowlist(vec![path.into()]),
        );
    }
    assert_eq!(refusal(verified("B", "cand", green()), &ok), NotADelegation);
}

#[test]
fn forbidden_paths_match_globs() {
    let mut p = policy();
    p.forbid_paths = vec!["tests/**".into(), "*.lock".into(), "**/ci/*.yml".into()];
    let touched = [
        "src/lib.rs",
        "tests/a.py",
        "tests/deep/b.py",
        "tests",
        "src/tests/c.py",
        "Cargo.lock",
        "sub/Cargo.lock",
        "ci/x.yml",
        "a/ci/x.yml",
        "src/../tests/a.py",
        "./tests/a.py",
    ];
    assert_eq!(
        forbidden_paths(&p, &touched).unwrap(),
        [
            "tests/a.py",
            "tests/deep/b.py",
            "tests",
            "Cargo.lock",
            "ci/x.yml",
            "a/ci/x.yml",
            "src/../tests/a.py",
            "./tests/a.py",
        ]
    );
    assert!(forbidden_paths(&p, &["src/lib.rs"]).unwrap().is_empty());
}

/// Without `-z`, git prints unusual names in quotes with octal escapes, which no glob
/// would match.
#[test]
fn quoted_paths_are_forbidden() {
    let quoted = "\"tests/\\303\\251.py\"";
    let touched = ["src/lib.rs", quoted, "tests/é.py"];
    assert_eq!(
        forbidden_paths(&policy(), &touched).unwrap(),
        [quoted, "tests/é.py"]
    );
    let everything = delegated(|d| d.paths = vec!["**".into()]);
    assert_eq!(
        refusal(everything, &["src/é.rs", quoted]),
        DelegationRefusal::PathsOutsideAllowlist(vec![quoted.into()])
    );
}

#[test]
fn globs_that_could_never_match_are_refused() {
    for bad in ["tests/", "/tests/**", "./tests/**", "a[", "", "\"tests/**"] {
        let mut p = policy();
        p.forbid_paths = vec![bad.into()];
        assert!(forbidden_paths(&p, &["x"]).is_err(), "{bad:?}");
        assert!(p.validate().is_err(), "{bad:?}");
    }
}
