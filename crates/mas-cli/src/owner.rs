//! Moves that a person makes, as an owner or on behalf of anybody.

use std::time::Duration;

use chrono::Utc;
use mas_core::{OutResult, Space, Step};
use mas_trust::{sign_statement, Audience, Role, Statement, TrustedKey};
use mas_vocab::kinds::{Delegation, IssueState, Question, Realm};
use mas_vocab::{
    out_kind, rd_kind, scan_pages, transition, written_by_owner, Framework, Kind, StepExt, Typed,
};
use serde::Serialize;

use crate::checkout::Checkout;
use crate::moves::OwnRealm;
use crate::participant::Participant;
use crate::{Error, Result};

const NOW: Duration = Duration::ZERO;
/// Tuples read in one go.
const PAGE: usize = 1_000;

/// Longest time for a look into the repository.
const LOOK: Duration = Duration::from_secs(60);

/// A published delegation.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Delegated {
    /// The new tuple.
    #[serde(flatten)]
    pub out: OutResult,
    /// Ids of the tuples it replaces.
    pub replaced: Vec<u64>,
    /// What is unlikely to be meant.
    pub warnings: Vec<String>,
}

/// Signs and publishes the permission for `grantee` to offer patches to `realm` for one
/// contract, to files that match `paths`, for as long as `lifetime`. It takes the place of
/// any earlier one for the same realm, person and contract.
pub async fn delegate(
    p: &Participant,
    realm: &str,
    grantee: &str,
    contract: &str,
    paths: Vec<String>,
    lifetime: Duration,
) -> Result<Delegated> {
    let own = OwnRealm::enter(p, realm).await?;
    let trust = own.verifier.trust_policy();
    let is_grantee = |k: &&TrustedKey| k.role == Role::Agent && k.subject == grantee;
    if !trust.keys.iter().any(|k| is_grantee(&k)) {
        return Err(Error::new(format!(
            "trust policy version {} lists no agent of a person called {grantee:?}",
            trust.version
        )));
    }
    let name = &p.profile.space;
    let realms = scan_pages(p.space(), &Realm::template_in(name), PAGE).await?;
    let is_provided = realms.items.iter().any(|r| {
        written_by_owner(&own.verifier, &r.envelope, &r.realm)
            && r.provides.iter().any(|c| c == contract)
    });
    if !is_provided {
        return Err(Error::new(format!(
            "no realm in the space provides a contract called {contract:?}"
        )));
    }
    let expires_at = chrono::TimeDelta::from_std(lifetime)
        .ok()
        .and_then(|lifetime| Utc::now().checked_add_signed(lifetime))
        .ok_or_else(|| Error::new("the delegation would last too long"))?;
    let permission = mas_trust::Delegation {
        audience: Audience::new(&p.profile.space_id),
        realm: realm.into(),
        grantee: grantee.into(),
        contract: contract.into(),
        paths,
        expires_at,
    };
    let statement = Statement::new(permission.clone())?;
    let delegation = Delegation {
        realm: realm.into(),
        grantee: grantee.into(),
        contract: contract.into(),
        envelope: sign_statement(&statement, &p.key()?)?,
    };
    let mut warnings = Vec::new();
    let files = async {
        let head = Checkout::of(&own.realm.repo_url, &own.realm.branch).await?;
        head.files()
    };
    match tokio::time::timeout(LOOK, files).await {
        Ok(Ok(files)) => {
            if permission.not_covered(&files).len() == files.len() {
                warnings.push(format!(
                    "no file at the head of {} matches {}",
                    own.realm.branch,
                    permission.paths.join(", ")
                ));
            }
            warnings.extend(modules_not_covered(&own.realm, &permission, &files));
        }
        Ok(Err(e)) => warnings.push(format!("whether any file matches was not checked: {e}")),
        Err(_) => warnings.push("whether any file matches was not checked: no answer".into()),
    }

    let earlier = Delegation::template_in(name)
        .realm(realm)
        .grantee(grantee)
        .contract(contract);
    let earlier = scan_pages(p.space(), &earlier, PAGE).await?.items;
    let mut step = Step::new();
    for old in &earlier {
        step = step.take(old.this());
    }
    let step = step.out_kind(name, &delegation)?;
    let done = p.space().step(&step, NOW).await?;
    let out = done.and_then(|commit| commit.outs.into_iter().next());
    let out = out.filter(|out| out.created).ok_or_else(|| {
        Error::new("somebody else changed the delegation at the same time; try again")
    })?;
    Ok(Delegated {
        out,
        replaced: earlier.iter().map(Typed::id).collect(),
        warnings,
    })
}

/// Says which files the adaptation of a consumer in Go cannot do without that a delegation does
/// not allow.
fn modules_not_covered(
    realm: &Realm,
    permission: &mas_trust::Delegation,
    files: &[String],
) -> Option<String> {
    let provides = realm.provides.contains(&permission.contract);
    if provides || Framework::named(&realm.framework) != Some(Framework::GoTest) {
        return None;
    }
    let below = |name: &str| match realm.test_dir.below_root() {
        Some(dir) => format!("{dir}/{name}"),
        None => name.to_owned(),
    };
    let vendor = below("vendor/");
    // Whether or not there is a go.sum already.
    let mut missing = permission.not_covered(&[below("go.mod"), below("go.sum")]);
    let vendored: Vec<&String> = files.iter().filter(|f| f.starts_with(&vendor)).collect();
    if !permission.not_covered(&vendored).is_empty() {
        missing.push(format!("{vendor}**"));
    }
    if missing.is_empty() {
        return None;
    }
    let options = missing.iter().map(|path| format!(" --path '{path}'"));
    Some(format!(
        "{} may not change {}. In Go, a patch that adapts a consumer has to raise the version of the \
         provider there, and one that touches other files than those allowed is turned down. Delegate \
         again with{} besides, or with these in source_paths of the manifest",
        permission.grantee,
        missing.join(", "),
        options.collect::<String>()
    ))
}

/// Raises a question about a contract, which holds back the removal of the old behaviour.
/// Fails if there is one about the same `locus`, open or closed.
pub async fn ask(
    space: &(impl Space + ?Sized),
    name: &str,
    contract: &str,
    locus: &str,
    text: &str,
) -> Result<u64> {
    let question = Question {
        contract: contract.into(),
        locus: locus.into(),
        state: IssueState::Open,
        text: text.into(),
        answer: None,
    };
    let out = out_kind(space, name, &question).await?;
    if !out.created {
        return Err(Error::new(format!(
            "there is a question about {locus:?} already: tuple {}",
            out.tuple.id()
        )));
    }
    Ok(out.tuple.id())
}

/// Answers and closes the open question about `locus`. Takes an owner.
pub async fn close(
    space: &(impl Space + ?Sized),
    name: &str,
    contract: &str,
    locus: &str,
    answer: &str,
) -> Result<u64> {
    let open = Question::template_in(name)
        .contract(contract)
        .locus(locus)
        .state(IssueState::Open);
    let none = || Error::new(format!("{contract} has no open question about {locus:?}"));
    let question = rd_kind(space, &open, NOW).await?.ok_or_else(none)?;
    let closed = Question {
        state: IssueState::Closed,
        answer: Some(answer.into()),
        ..question.item.clone()
    };
    let commit = transition(space, &question, &closed, NOW).await?;
    Ok(commit.ok_or_else(none)?.rev)
}

#[cfg(test)]
mod tests {
    use mas_vocab::{BranchName, RepoDir, RepoUrl};

    use super::*;

    #[test]
    fn a_delegation_in_go_takes_what_belongs_to_the_module() {
        let missing = |framework: &str, dir: &str, paths: &[&str], files: &[&str]| {
            let mut realm = Realm {
                realm: "shop".into(),
                repo_url: RepoUrl::new("https://git.example.com/shop.git").unwrap(),
                branch: BranchName::new("main").unwrap(),
                owner: "ben".into(),
                framework: framework.into(),
                test_dir: RepoDir::new(dir).unwrap(),
                go: Default::default(),
                provides: Vec::new(),
            };
            let permission = mas_trust::Delegation {
                audience: Audience::new("acme"),
                realm: "shop".into(),
                grantee: "ann".into(),
                contract: "price".into(),
                paths: paths.iter().map(|p| (*p).to_owned()).collect(),
                expires_at: Utc::now(),
            };
            let files: Vec<String> = files.iter().map(|f| (*f).to_owned()).collect();
            let warning = modules_not_covered(&realm, &permission, &files);
            realm.provides.push("price".into());
            assert_eq!(modules_not_covered(&realm, &permission, &files), None);
            warning
        };
        let vendored = ["a.go", "go.mod", "vendor/modules.txt", "vendor/b/b.go"];
        let says = missing("go-test", ".", &["shop/**", "go.mod"], &vendored).unwrap();
        for part in [
            "ann may not change go.sum, vendor/**.",
            " with --path 'go.sum' --path 'vendor/**' besides",
        ] {
            assert!(says.contains(part), "{part}: {says}");
        }
        let says = missing("go-test", "svc", &["svc/shop/**"], &vendored).unwrap();
        assert!(says.contains("change svc/go.mod, svc/go.sum."), "{says}");
        let all = ["go.mod", "go.sum", "vendor/**"];
        assert_eq!(missing("go-test", ".", &all, &vendored), None);
        assert_eq!(
            missing("go-test", "svc", &["svc/**"], &["svc/vendor/x"]),
            None
        );
        assert_eq!(missing("python-unittest", ".", &["a.py"], &vendored), None);
    }
}
