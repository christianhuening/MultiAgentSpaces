//! Test kits that a provider publishes with a change of its contract.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use mas_trust::{KitManifest, OracleClass, Verifier};
use mas_vocab::kinds::TestKit;
use mas_vocab::{
    out_kind, pack_dir, scan_pages, tree_digest, BlobStore, Framework, Kind, KitSelector,
    TestFiles, TreeError, Typed,
};
use serde::Serialize;

use crate::actors::WorkDir;
use crate::checkout::{files_below, Checkout};
use crate::moves::OwnRealm;
use crate::participant::Participant;
use crate::rehearsal::{is_about_the_module, rehearse, Rehearsal, ENVIRONMENT};
use crate::setup::test_files;
use crate::{Error, Result};

/// Tuples read in one go.
const PAGE: usize = 1_000;

/// What a kit is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KitRole {
    /// The new behaviour is there. With `MAS_OLD_PATH=off` it should also check that the
    /// old one is not.
    NewShape,
    /// The old behaviour is still there, for those who have not moved yet.
    OldShape,
    /// The old behaviour is gone, even with `MAS_OLD_PATH=on`.
    Removal,
}

impl KitRole {
    /// As it stands in the kit's manifest.
    pub fn name(self) -> &'static str {
        match self {
            KitRole::NewShape => "new-shape",
            KitRole::OldShape => "old-shape",
            KitRole::Removal => "removal",
        }
    }
}

/// What to publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KitSource {
    /// The directory whose content takes the place of the provider's own tests: in Python of
    /// its `test_dir`, in Go of all `*_test.go` files below that.
    pub dir: PathBuf,
    /// The realm of the provider.
    pub realm: String,
    /// A name for people, and for `mas propose`.
    pub name: String,
    /// What it is for.
    pub role: KitRole,
    /// A checkout to try it on, instead of the head of the provider's branch.
    pub against: Option<PathBuf>,
}

/// A published kit.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Published {
    /// Its manifest digest, by which it is pinned.
    pub digest: String,
    /// The tuple.
    pub id: u64,
    /// Whether it is new.
    pub created: bool,
    /// What its tests did before publication.
    pub rehearsal: Rehearsal,
    /// What is unlikely to be meant.
    pub warnings: Vec<String>,
}

/// Tries a kit, signs its manifest and publishes it. Takes the owner of the realm.
///
/// In Go, a kit that names what the change is to add does not compile yet. For the role
/// `new-shape` that is as good as failing. A kit that has to compile where it was tried, and
/// does not, could never pass and is refused, as is one that no change of the provider can make
/// compile, or that has tests which nobody would run.
pub async fn publish(p: &Participant, source: &KitSource) -> Result<Published> {
    let own = OwnRealm::enter(p, &source.realm).await?;
    let realm = &own.realm;
    let tests = test_files(&realm.framework, Some(&realm.test_dir))
        .map_err(|why| Error::new(format!("realm {}: {why}", realm.realm)))?;
    check_directory(&source.dir, &tests)?;

    // Both are removed when dropped.
    let (scratch, head);
    let checkout = match &source.against {
        Some(dir) => {
            scratch = WorkDir::open(None, "checkout")?;
            let checkout = scratch.path().join("checkout");
            copy_checkout(dir, &checkout)?;
            checkout
        }
        None => {
            head = Checkout::of(&realm.repo_url, &realm.branch).await?;
            head.root().to_owned()
        }
    };
    check_modules(&source.dir, &tests, &checkout)?;
    let hint = meant_instead(&source.dir, &tests, &checkout)?;
    let hint = hint.map_or(String::new(), |dir| {
        format!(" Did you mean {}?", dir.display())
    });
    let runner = &p.profile.runner;
    let rehearsal = rehearse(&source.dir, &checkout, &tests, &realm.go, runner).await?;
    if let (Some(messages), Some(why)) = (&rehearsal.does_not_compile, why_broken(source)) {
        return Err(Error::new(format!(
            "{} does not compile {why}.{hint} The compiler says:\n{messages}",
            source.name
        )));
    }

    let tree = |e: mas_vocab::TreeError| Error::new(e.to_string());
    let archive = pack_dir(&source.dir).map_err(tree)?;
    let archive = p.blobs().put(&archive).await?;
    let manifest = KitManifest {
        name: source.name.clone(),
        role: source.role.name().into(),
        oracle: OracleClass::Provider,
        realm: Some(source.realm.clone()),
        framework: tests.framework().to_string(),
        test_dir: tests.dir().to_string(),
        tree_digest: tree_digest(&source.dir).map_err(tree)?,
        declared_tests: rehearsal.tests.clone(),
        network: "none".into(),
    };
    let kit = TestKit::sign(&manifest, &source.realm, p.person()?, archive, &p.key()?)?;
    let out = out_kind(p.space(), &p.profile.space, &kit).await?;
    let id = out.tuple.id();
    if !out.created {
        let genuine = Typed::<TestKit>::try_from(out.tuple);
        if !genuine.is_ok_and(|known| known.verify(&own.verifier).is_ok()) {
            return Err(Error::new(format!(
                "tuple {id} is this very kit, but signed with a key that does not count any \
                 more. Publish it under another --name"
            )));
        }
    }

    Ok(Published {
        digest: kit.digest.to_string(),
        id,
        created: out.created,
        warnings: unlikely(source, &rehearsal, &hint),
        rehearsal,
    })
}

/// What a kit should not have done in rehearsal. `hint` says which directory may be meant.
fn unlikely(source: &KitSource, rehearsal: &Rehearsal, hint: &str) -> Vec<String> {
    let mut warnings = Vec::new();
    let (name, passed) = (&source.name, rehearsal.passed());
    let compiles = rehearsal.does_not_compile.is_none();
    let unexpected = match source.role {
        KitRole::Removal if !compiles => Some(format!(
            "{name} does not compile on the provider as it is now, so that it fails says nothing \
             about whether it notices the old behaviour. Have it compile while only the old is \
             there, for example by looking for fields with package reflect, or try it with \
             --against on a checkout that has both.{hint}"
        )),
        // Also on a checkout of the caller's: it would be one that has both behaviours.
        KitRole::Removal if passed => Some(format!(
            "{name} passes although the old behaviour is still there, so it cannot tell a \
             removal from a patch that removes nothing"
        )),
        KitRole::NewShape if passed && source.against.is_none() => Some(format!(
            "{name} passes on the provider as it is now, so it cannot tell whether the new \
             behaviour was added"
        )),
        KitRole::NewShape if !compiles && !hint.is_empty() => Some(format!(
            "{name} does not compile, perhaps only because its directories are not those of the \
             provider's module.{hint}"
        )),
        KitRole::NewShape if !passed && source.against.is_some() => Some(format!(
            "{name} does not pass on a checkout that has the change, so no patch that adds the \
             new behaviour like that would be merged. {ENVIRONMENT}"
        )),
        KitRole::OldShape if !passed => {
            let mut which = [&rehearsal.failed[..], &rehearsal.skipped[..]].concat();
            which.retain(|test| !is_about_the_module(test));
            Some(format!(
                "{name} does not pass, so it does not describe the old behaviour: {}. {ENVIRONMENT}",
                which.join(", ")
            ))
        }
        _ => None,
    };
    warnings.extend(unexpected);
    if !rehearsal.skipped.is_empty() {
        warnings.push(format!(
            "tests were skipped; evidence with skipped tests does not count unless the policy \
             of {} has max_skipped",
            source.realm
        ));
    }
    warnings
}

/// The kit that a name or a digest stands for, with its signed manifest: of several with the
/// same name the newest that the realm's owner signed.
pub async fn find(
    p: &Participant,
    verifier: &Verifier,
    realm: &str,
    kit: &str,
) -> Result<(TestKit, KitManifest)> {
    let template = TestKit::template_in(&p.profile.space).realm(realm);
    let template = match kit.parse() {
        Ok(KitSelector::Manifest(digest)) => template.digest(digest),
        _ => template.name(kit),
    };
    let found = scan_pages(p.space(), &template, PAGE).await?.items;
    let mut genuine = found.into_iter().filter_map(|k| {
        let verified = k.verify(verifier).ok()?;
        let manifest = verified.get::<KitManifest>()?;
        // The runner's own kits have the same kind.
        let provided = manifest.oracle == OracleClass::Provider;
        provided.then(|| (k.item.clone(), manifest.clone()))
    });
    genuine.next_back().ok_or_else(|| {
        Error::new(format!(
            "realm {realm} has published no kit {kit}. Publish it with mas kit publish"
        ))
    })
}

/// Why a kit that does not compile where it was tried can never pass, or `None` if it can.
fn why_broken(source: &KitSource) -> Option<String> {
    let place = match &source.against {
        Some(dir) => format!("on {}", dir.display()),
        None => "on the provider as it is now".into(),
    };
    match (source.role, &source.against) {
        (KitRole::OldShape, _) => Some(format!(
            "{place}, although it is to describe the behaviour that is there"
        )),
        (KitRole::NewShape, Some(_)) => Some(format!(
            "{place}. Name a checkout that has the change with --against, or leave that out"
        )),
        (KitRole::Removal, Some(_)) => Some(format!(
            "{place}. Name a checkout that has both behaviours with --against, or leave that out"
        )),
        (KitRole::NewShape | KitRole::Removal, None) => None,
    }
}

/// Refuses a directory that is no kit.
fn check_directory(dir: &Path, tests: &TestFiles) -> Result<()> {
    let shown = dir.display();
    if tests.framework() == Framework::GoTest {
        let layout = format!(
            "A kit has nothing but *_test.go files and testdata directories, at the places that \
             they have in the provider's module: what is to be prices/price_test.go there is \
             {shown}/prices/price_test.go"
        );
        tests.check(dir).map_err(|e| match e {
            TreeError::BadPath { path, .. } => {
                Error::new(format!("{shown}/{path} is no test file. {layout}"))
            }
            other => Error::new(other.to_string()),
        })?;
        return match files_below(dir)?.iter().any(|f| f.ends_with("_test.go")) {
            true => Ok(()),
            false => Err(Error::new(format!("{shown} has no *_test.go. {layout}"))),
        };
    }
    let is_test = |entry: &std::fs::DirEntry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        name.starts_with("test") && name.ends_with(".py")
    };
    let entries = std::fs::read_dir(dir).map_err(Error::io(dir))?;
    if entries.flatten().any(|e| is_test(&e)) {
        return Ok(());
    }
    let inner = tests.dir().in_checkout(dir);
    let hint = match inner.is_dir() {
        true => format!(". Did you mean {}?", inner.display()),
        false => String::new(),
    };
    Err(Error::new(format!(
        "{shown} has no test*.py. Give the directory with the test files themselves; its content \
         takes the place of {}/ in the provider's checkout{hint}",
        tests.dir()
    )))
}

/// Refuses a kit in Go with tests that would be in another module than the provider's, one in a
/// directory of it: only those of the module itself are run.
fn check_modules(kit: &Path, tests: &TestFiles, checkout: &Path) -> Result<()> {
    if tests.framework() != Framework::GoTest {
        return Ok(());
    }
    let module = tests.dir().in_checkout(checkout);
    let is_module = |dir: &&str| module.join(dir).join("go.mod").is_file();
    let mut elsewhere = Vec::new();
    let mut modules = BTreeSet::new();
    for file in files_below(kit)? {
        // What is in testdata is nothing but data.
        if !file.ends_with("_test.go") || file.split('/').any(|name| name == "testdata") {
            continue;
        }
        let mut above = file.rmatch_indices('/').map(|(at, _)| &file[..at]);
        if let Some(dir) = above.find(is_module) {
            modules.insert(format!("{dir}/go.mod"));
            elsewhere.push(file.clone());
        }
    }
    if elsewhere.is_empty() {
        return Ok(());
    }
    let own = match tests.dir().below_root() {
        Some(dir) => format!("{dir}/go.mod"),
        None => "go.mod".into(),
    };
    Err(Error::new(format!(
        "{} would be in another module of the provider, that of {}. Only the tests in that of {own} \
         are run, so nobody would ever run these. Put them where no other go.mod is above them, such \
         as in {}/. They can import the packages of the other module from there, as long as {own} \
         requires it",
        elsewhere.join(", "),
        Vec::from_iter(modules).join(" or "),
        kit.join("conformance").display()
    )))
}

/// The directory that is probably meant if the directories in a kit for Go are not those of the
/// provider's module, but those of one next to it are. A guess: a kit may well have directories
/// of its own.
fn meant_instead(kit: &Path, tests: &TestFiles, checkout: &Path) -> Result<Option<PathBuf>> {
    if tests.framework() != Framework::GoTest {
        return Ok(None);
    }
    let module = tests.dir().in_checkout(checkout);
    let absolute = std::path::absolute(kit).map_err(Error::io(kit))?;
    for file in files_below(kit)? {
        match file.rsplit_once('/').map(|(dir, _)| dir) {
            _ if !file.ends_with("_test.go") => {}
            Some(dir) if module.join(dir).is_dir() => {}
            // One too high.
            Some(dir) => {
                if let Some((first, rest)) = dir.split_once('/') {
                    if module.join(rest).is_dir() {
                        return Ok(Some(kit.join(first)));
                    }
                }
            }
            // One too deep.
            None => {
                if let (Some(above), Some(name)) = (absolute.parent(), absolute.file_name()) {
                    if module.join(name).is_dir() {
                        return Ok(Some(above.to_owned()));
                    }
                }
            }
        }
    }
    Ok(None)
}

/// Copies a working tree without its repository.
fn copy_checkout(from: &Path, to: &Path) -> Result<()> {
    let mut left = vec![(from.to_owned(), to.to_owned())];
    while let Some((from, to)) = left.pop() {
        std::fs::create_dir_all(&to).map_err(Error::io(&to))?;
        for entry in std::fs::read_dir(&from).map_err(Error::io(&from))? {
            let entry = entry.map_err(Error::io(&from))?;
            let (path, name) = (entry.path(), entry.file_name());
            let kind = entry.file_type().map_err(Error::io(&path))?;
            if name == ".git" || name == "__pycache__" {
                continue;
            } else if kind.is_dir() {
                left.push((path, to.join(name)));
            } else if kind.is_file() {
                std::fs::copy(&path, to.join(name)).map_err(Error::io(&path))?;
            } else {
                return Err(Error::new(format!(
                    "{} is neither a file nor a directory",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}
