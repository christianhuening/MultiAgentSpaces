//! Test kits that a provider publishes with a change of its contract.

use std::path::{Path, PathBuf};

use mas_trust::{KitManifest, OracleClass, Verifier};
use mas_vocab::kinds::{Realm, TestKit};
use mas_vocab::{out_kind, pack_dir, scan_pages, tree_digest, BlobStore, Kind, KitSelector, Typed};
use serde::Serialize;

use crate::checkout::Checkout;
use crate::files::private_temp_dir;
use crate::moves::OwnRealm;
use crate::participant::Participant;
use crate::rehearsal::{rehearse, Rehearsal};
use crate::setup::check_framework;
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
    /// The directory with the test files themselves.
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
pub async fn publish(p: &Participant, source: &KitSource) -> Result<Published> {
    let own = OwnRealm::enter(p, &source.realm).await?;
    let realm = &own.realm;
    check_framework(&realm.framework)
        .map_err(|why| Error::new(format!("realm {}: {why}", realm.realm)))?;
    check_directory(&source.dir, realm)?;

    let rehearsal = match &source.against {
        Some(dir) => {
            let scratch = private_temp_dir(None, "mas-checkout-")?;
            let checkout = scratch.path().join("checkout");
            copy_checkout(dir, &checkout)?;
            rehearse(&source.dir, &checkout, &realm.test_dir).await?
        }
        None => {
            let head = Checkout::of(&realm.repo_url, &realm.branch).await?;
            rehearse(&source.dir, head.root(), &realm.test_dir).await?
        }
    };

    let tree = |e: mas_vocab::TreeError| Error::new(e.to_string());
    let archive = pack_dir(&source.dir).map_err(tree)?;
    let archive = p.blobs().put(&archive).await?;
    let manifest = KitManifest {
        name: source.name.clone(),
        role: source.role.name().into(),
        oracle: OracleClass::Provider,
        realm: Some(source.realm.clone()),
        framework: realm.framework.clone(),
        test_dir: realm.test_dir.to_string(),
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

    let mut warnings = Vec::new();
    let (name, passed) = (&source.name, rehearsal.passed());
    let unexpected = match source.role {
        // Also on a checkout of the caller's: it would be one that has both behaviours.
        KitRole::Removal if passed => Some(format!(
            "{name} passes although the old behaviour is still there, so it cannot tell a \
             removal from a patch that removes nothing"
        )),
        KitRole::NewShape if passed && source.against.is_none() => Some(format!(
            "{name} passes on the provider as it is now, so it cannot tell whether the new \
             behaviour was added"
        )),
        KitRole::OldShape if !passed => Some(format!(
            "{name} does not pass, so it does not describe the old behaviour: {}",
            [&rehearsal.failed[..], &rehearsal.skipped[..]]
                .concat()
                .join(", ")
        )),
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
    Ok(Published {
        digest: kit.digest.to_string(),
        id,
        created: out.created,
        rehearsal,
        warnings,
    })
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

fn check_directory(dir: &Path, realm: &Realm) -> Result<()> {
    let is_test = |entry: &std::fs::DirEntry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        name.starts_with("test") && name.ends_with(".py")
    };
    let entries = std::fs::read_dir(dir).map_err(Error::io(dir))?;
    if entries.flatten().any(|e| is_test(&e)) {
        return Ok(());
    }
    let inner = dir.join(realm.test_dir.as_str());
    let hint = match inner.is_dir() {
        true => format!(". Did you mean {}?", inner.display()),
        false => String::new(),
    };
    Err(Error::new(format!(
        "{} has no test*.py. Give the directory with the test files themselves; its content \
         takes the place of {}/ in the provider's checkout{hint}",
        dir.display(),
        realm.test_dir
    )))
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
