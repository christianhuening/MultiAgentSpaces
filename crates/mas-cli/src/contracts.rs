//! Drafting the change of a contract from a file with its new version.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use mas_go::{COMPILES, OLD_PATH_OFF_TAG, TESTS_COMPILE};
use mas_trust::{
    Digest, KitManifest, OnOff, OracleClass, Phase, RequireLine, SubjectSelector, TaskRole,
    TestResult,
};
use mas_vocab::kinds::{
    Change, ChangeRequire, ContextDoc, Dependency, Lineage, OpenTo, Realm, Task, TaskBrief, TestKit,
};
use mas_vocab::{
    rd_kind, realm_by_owner, scan_pages, Dependencies, Framework, Git, Kind, RelPath, TestFiles,
    FIRST_ROUND,
};

use crate::kits::{self, KitRole};
use crate::moves::OwnRealm;
use crate::participant::Participant;
use crate::proposal::Proposal;
use crate::setup::test_files;
use crate::{Error, Result};

const NOW: Duration = Duration::ZERO;
/// Tuples read in one go.
const PAGE: usize = 1_000;

/// A kit that the provider's first patch must pass, written `NAME`, `NAME@on` or
/// `NAME@off`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KitChoice {
    /// Name or digest.
    pub kit: String,
    /// The setting of the old behaviour. By default both, or `on` for a kit that describes
    /// the old behaviour.
    pub old_path: Option<OnOff>,
}

impl FromStr for KitChoice {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let (kit, old_path) = match s.rsplit_once('@') {
            None => (s, None),
            Some((kit, "on")) => (kit, Some(OnOff::On)),
            Some((kit, "off")) => (kit, Some(OnOff::Off)),
            Some((_, other)) => {
                return Err(format!("write NAME, NAME@on or NAME@off, not @{other}"))
            }
        };
        if kit.is_empty() {
            return Err("the name of the kit is missing".into());
        }
        Ok(KitChoice {
            kit: kit.into(),
            old_path,
        })
    }
}

/// What the owner of a contract wants to change.
#[derive(Debug, Clone, PartialEq)]
pub struct Draft {
    /// The contract.
    pub contract: String,
    /// The file with its new version, in which old and new behaviour are both there.
    pub new: PathBuf,
    /// Where that file belongs in the provider's repository.
    pub place: Option<RelPath>,
    /// Name of the new version, instead of the file's SHA-256.
    pub to: Option<String>,
    /// What changes and why, for everybody's agents.
    pub description: String,
    /// Kits the provider must pass when it has added the new behaviour.
    pub expand_kits: Vec<KitChoice>,
    /// Kits that show that the old behaviour is gone.
    pub removal_kits: Vec<String>,
    /// Go on although there is no such kit.
    pub without_removal_kit: bool,
}

/// What happens to a change without a removal kit.
const NO_REMOVAL_KIT: &str =
    "no removal kit: nothing could tell the removal of the old behaviour from a patch that \
     removes nothing, so the merge actor will never merge the removal. This change could not be \
     finished, it cannot be amended later, and it would hold up every further change of the \
     contract";

/// Turns a draft into the change and the provider's first task. The second value says what is
/// unlikely to be meant. Publishes nothing.
pub async fn draft(p: &Participant, draft: &Draft) -> Result<(Proposal, Vec<String>)> {
    let contract = draft.contract.as_str();
    let name = &p.profile.space;
    let own = own_provider(p, contract).await?;
    let realm = &own.realm;
    let mut warnings = Vec::new();

    let lineage = Lineage::template_in(name).contract(contract);
    let from = rd_kind(p.space(), &lineage, NOW).await?.ok_or_else(|| {
        Error::new(format!(
            "contract {contract} has no version yet; publish it with mas apply"
        ))
    })?;
    let bytes = std::fs::read(&draft.new).map_err(Error::io(&draft.new))?;
    let to = match &draft.to {
        Some(to) => to.clone(),
        None => Digest::of_bytes(&bytes).to_string(),
    };
    if to == from.head {
        return Err(Error::new(format!(
            "contract {contract} is at version {to} already"
        )));
    }
    let content = String::from_utf8(bytes)
        .map_err(|_| Error::new(format!("{} is not text", draft.new.display())))?;

    if draft.removal_kits.is_empty() {
        if !draft.without_removal_kit {
            return Err(Error::new(format!(
                "{NO_REMOVAL_KIT}. Publish a kit with mas kit publish --role removal and name \
                 it with --removal-kit; or go on with --without-removal-kit"
            )));
        }
        warnings.push(NO_REMOVAL_KIT.into());
    }
    if draft.description.trim().is_empty() {
        warnings.push(
            "no --description: everybody's agents get the new version of the contract, but \
             nobody tells them what has changed and why"
                .into(),
        );
    }
    let mut expand = Vec::new();
    let mut used: Vec<KitManifest> = Vec::new();
    for choice in &draft.expand_kits {
        let (kit, manifest) = kits::find(p, &own.verifier, &realm.realm, &choice.kit).await?;
        let settings = match choice.old_path {
            Some(one) => vec![one],
            None if kit.role == KitRole::OldShape.name() => vec![OnOff::On],
            None => vec![OnOff::On, OnOff::Off],
        };
        expand.extend(settings.into_iter().map(|s| pinned(&kit.digest, Some(s))));
        used.push(manifest);
    }
    if !used.iter().any(|k| k.role == KitRole::NewShape.name()) {
        warnings.push(
            "no kit with the role new-shape among the expand kits: a first patch that adds \
             nothing would be merged, and the consumers could not adapt to it"
                .into(),
        );
    }
    if !used.iter().any(|k| k.role == KitRole::OldShape.name()) {
        warnings.push(
            "no kit with the role old-shape among the expand kits: a first patch that breaks \
             the old behaviour at once would be merged if the provider's own tests allow it"
                .into(),
        );
    }
    let mut removal = Vec::new();
    for kit in &draft.removal_kits {
        let (kit, _) = kits::find(p, &own.verifier, &realm.realm, kit).await?;
        if kit.role != KitRole::Removal.name() {
            warnings.push(format!(
                "kit {} was published with the role {} and not as a removal kit; if it passes \
                 while the old behaviour is still there, a removal that removes nothing would be \
                 merged",
                kit.name, kit.role
            ));
        }
        removal.push(pinned(&kit.digest, None));
    }
    let consumers = Dependency::template_in(name).contract(contract);
    if scan_pages(p.space(), &consumers, PAGE)
        .await?
        .items
        .is_empty()
    {
        warnings.push(format!(
            "nobody depends on {contract} in the space. The removal is proven by the tests of \
             the consumers, so the merge actor will never merge it: this change could not be \
             finished. Publish the dependencies first (mas apply)"
        ));
    }

    let head = Git::new()
        .branch_head(&realm.repo_url, &realm.branch)
        .await?;
    let document = ContextDoc {
        name: match &draft.place {
            Some(place) => place.to_string(),
            None => format!("{contract}, new version"),
        },
        content,
    };
    let tests = test_files(&realm.framework, Some(&realm.test_dir))
        .map_err(|why| Error::new(format!("realm {}: {why}", realm.realm)))?;
    let brief = brief(draft, &tests, &from.head, &to, &used);
    let change = Change {
        contract: contract.into(),
        from: from.head.clone(),
        to: to.clone(),
        realm: realm.realm.clone(),
        breaking: true,
        require: ChangeRequire {
            expand,
            contract: removal,
        },
        description: draft.description.clone(),
        context: vec![document.clone()],
    };
    let task = Task {
        realm: realm.realm.clone(),
        contract: contract.into(),
        target: to,
        role: TaskRole::Expand,
        round: FIRST_ROUND,
        open_to: OpenTo::Owner,
        obligation: None,
        brief: TaskBrief {
            context: vec![document],
            ..brief
        },
        base_hint: head,
        fixture: None,
    };
    Ok((Proposal { change, task }, warnings))
}

/// Who depends on a contract.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Consumers {
    /// The realms, by name.
    pub all: Vec<String>,
    /// Those of them that are in Go. A test there that names what a change takes away does not
    /// compile any more then, and no agent may touch it.
    pub in_go: Vec<String>,
}

/// The realms that depend on a contract, besides `provider`.
pub async fn consumers(p: &Participant, contract: &str, provider: &str) -> Result<Consumers> {
    let name = &p.profile.space;
    let verifier = p.require_verifier().await?;
    let known = Dependencies::read(p.space(), name, &verifier, Some(contract)).await?;
    let all = scan_pages(p.space(), &Realm::template_in(name), PAGE).await?;
    let is_in_go = |realm: &&String| {
        realm_by_owner(&verifier, &all.items, realm)
            .is_some_and(|r| Framework::named(&r.framework) == Some(Framework::GoTest))
    };
    let consumers = known.in_force.iter().map(|d| d.realm.clone());
    let consumers: BTreeSet<String> = consumers.filter(|realm| realm != provider).collect();
    Ok(Consumers {
        in_go: consumers.iter().filter(is_in_go).cloned().collect(),
        all: consumers.into_iter().collect(),
    })
}

/// Refuses a change that pins a kit which no run could count for: a runner has more to say of
/// tests in Go today than when the kit was published, and accepts no kit that does not declare it.
/// Nobody could exchange it later.
pub async fn check_kits(p: &Participant, change: &Change) -> Result<()> {
    let verifier = p.require_verifier().await?;
    let lines = change.require.expand.iter().chain(&change.require.contract);
    let pinned: BTreeSet<&Digest> = lines.filter_map(|line| line.kit.as_ref()).collect();
    for digest in pinned {
        let template = TestKit::template_in(&p.profile.space).digest(digest);
        let found = scan_pages(p.space(), &template, PAGE).await?.items;
        let kit = found.iter().find_map(|kit| kit.verify(&verifier).ok());
        let Some(kit) = kit.as_ref().and_then(|kit| kit.get::<KitManifest>()) else {
            continue;
        };
        if Framework::named(&kit.framework) != Some(Framework::GoTest) {
            continue;
        }
        let declared = |test: &&str| kit.declared_tests.iter().any(|t| t == test);
        let lacking = [COMPILES, TESTS_COMPILE];
        let lacking: Vec<&str> = lacking.into_iter().filter(|t| !declared(t)).collect();
        if !lacking.is_empty() {
            return Err(Error::new(format!(
                "test kit {} ({digest}) was published with an older version of mas. It does not \
                 declare \"{}\", which belongs to every run of tests in Go now, so no patch could \
                 ever pass it, and a change cannot be altered once it is proposed. Publish the kit \
                 again with mas kit publish, from the same directory, and then propose the change \
                 with that",
                kit.name,
                lacking.join("\" and \"")
            )));
        }
    }
    Ok(())
}

/// The caller's realm that provides the contract.
async fn own_provider(p: &Participant, contract: &str) -> Result<OwnRealm> {
    let mut refused = None;
    for realm in &p.profile.realms {
        match OwnRealm::enter(p, realm).await {
            Ok(own) if own.realm.provides.iter().any(|c| c == contract) => return Ok(own),
            Ok(_) => {}
            Err(e) if e.is_unavailable() => return Err(e),
            Err(e) => refused = Some(e),
        }
    }
    Err(refused.unwrap_or_else(|| {
        Error::new(format!(
            "none of the realms of {} provides {contract}",
            p.profile.principal
        ))
    }))
}

fn pinned(kit: &Digest, fixture_old_path: Option<OnOff>) -> RequireLine {
    RequireLine {
        phase: Phase::Green,
        oracle: vec![OracleClass::Provider],
        subject: SubjectSelector::Candidate,
        fixture_old_path,
        expect: TestResult::Passed,
        min_runs: 1,
        applies_to: None,
        kit: Some(kit.clone()),
    }
}

fn brief(
    draft: &Draft,
    tests: &TestFiles,
    from: &str,
    to: &str,
    kits: &[KitManifest],
) -> TaskBrief {
    let contract = &draft.contract;
    let mut constraints = vec![
        format!("Do not touch {tests}."),
        "Do not remove the old behaviour yet: others still rely on it. It goes in a later task."
            .into(),
    ];
    let expected_output = match &draft.place {
        Some(place) => format!(
            "The provider has both behaviours, and {place} has exactly the content given in the \
             context."
        ),
        None => "The provider has both behaviours, as described in the context.".into(),
    };
    for kit in kits {
        constraints.push(format!(
            "The patch is judged by the test kit {} ({}): {}",
            kit.name,
            kit.role,
            kit.declared_tests.join(", ")
        ));
    }
    // How the two files look that this takes is what the worker tells its agent.
    let compiled = match tests.framework() {
        Framework::PythonUnittest => String::new(),
        Framework::GoTest => format!(
            " What only the compiler can leave out, such as a field of a struct, is left out \
             with the build tag {OLD_PATH_OFF_TAG}."
        ),
    };
    TaskBrief {
        objective: format!(
            "Contract {contract} goes from version {from} to {to}. {}\n\nAdd the new behaviour \
             beside the old one. When the environment variable MAS_OLD_PATH is \"off\" at the \
             time of a call, leave the old behaviour out; otherwise have both.{compiled}",
            draft.description.trim()
        ),
        context: Vec::new(),
        constraints,
        expected_output,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kit_can_be_asked_for_with_one_setting() {
        let choice = |s: &str| s.parse::<KitChoice>();
        assert_eq!(choice("price-v2").unwrap().old_path, None);
        let one = choice("price-v1@on").unwrap();
        assert_eq!(
            (one.kit.as_str(), one.old_path),
            ("price-v1", Some(OnOff::On))
        );
        assert_eq!(choice("x@off").unwrap().old_path, Some(OnOff::Off));
        assert!(choice("x@maybe").is_err());
        assert!(choice("@on").is_err());
    }

    #[test]
    fn a_provider_is_told_what_its_tests_are_and_how_to_leave_the_old_out() {
        let draft = Draft {
            contract: "price".into(),
            new: "price.json".into(),
            place: None,
            to: None,
            description: "Cents go.".into(),
            expand_kits: Vec::new(),
            removal_kits: Vec::new(),
            without_removal_kit: false,
        };
        let told = |framework: &str| {
            let tests = test_files(framework, None).unwrap();
            let brief = brief(&draft, &tests, "v1", "v2", &[]);
            (brief.objective, brief.constraints[0].clone())
        };
        let (objective, constraint) = told("python-unittest");
        assert!(objective.ends_with("leave the old behaviour out; otherwise have both."));
        assert_eq!(constraint, "Do not touch anything below tests/.");
        let (objective, constraint) = told("go-test");
        let says = "MAS_OLD_PATH is \"off\" at the time of a call, leave the old behaviour out";
        assert!(objective.contains(says), "{objective}");
        assert!(objective.ends_with("the build tag mas_old_path_off."));
        assert!(
            constraint.starts_with("Do not touch any *_test.go file, nor"),
            "{constraint}"
        );
    }
}
