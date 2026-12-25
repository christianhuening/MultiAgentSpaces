//! From the manifest into the space, each tuple by the principal who answers for it.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use mas_core::{Constraint, Space, Step, Template};
use mas_trust::{DsseEnvelope, Role, Verifier};
use mas_vocab::kinds::{Dependency, IssueState, Lineage, Policy, Problem, Realm, TrustPolicy};
use mas_vocab::{
    is_passing, out_kind, rd_kind, realm_by_owner, roles, scan_kind, scan_pages, transition,
    written_by_owner, Dependencies, Kind, RelPath, StepExt, Typed,
};
use serde::Serialize;

use super::issue::read_envelope;
use super::{Identity, Manifest, RealmEntry, TRUST_POLICY_FILE};
use crate::checkout::{without_tests, Checkout};
use crate::participant::Participant;
use crate::{Error, Result};

const NOW: Duration = Duration::ZERO;
/// Tuples read in one go.
const PAGE: usize = 1_000;
/// Policy versions tried before giving up.
const VERSIONS: u64 = 1_000;

/// One thing the manifest asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Change {
    /// The principal who answers for it.
    pub who: String,
    /// What it is, and what was done about it.
    pub what: String,
    /// Whether the space was changed.
    pub changed: bool,
}

/// What [`apply`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Applied {
    /// Everything that was looked at.
    pub done: Vec<Change>,
    /// What does not fit the manifest and was left alone.
    pub warnings: Vec<String>,
    /// What somebody else has to do, as whom the caller cannot act.
    pub left: Vec<String>,
    /// What would keep the work from going on, although the space has what the manifest says.
    pub hints: Vec<String>,
}

impl Applied {
    fn note(&mut self, who: &str, what: String, changed: bool) {
        self.done.push(Change {
            who: who.into(),
            what,
            changed,
        });
    }
}

/// Puts into the space what the manifest says and is not there yet.
///
/// - With `dir`, a directory of [`super::init`]: everything, as admin and as every owner
///   whose profile and key are there.
/// - Otherwise as `caller` alone: the trust policy as admin, the own realms with their
///   policies, dependencies and contracts as an owner. The trust policy is read from
///   `trust_policy`.
///
/// What is in the space but not in the manifest is left alone, unless `withdraw` is set.
/// Harmless to repeat.
pub async fn apply(manifest: &Manifest, from: Source<'_>, withdraw: bool) -> Result<Applied> {
    let mut applied = Applied::default();
    let result = apply_from(manifest, from, withdraw, &mut applied).await;
    let changed = applied.done.iter().filter(|c| c.changed);
    let changed: Vec<_> = changed
        .map(|c| format!("\n  {}: {}", c.who, c.what))
        .collect();
    match result {
        Ok(()) => Ok(applied),
        Err(e) if changed.is_empty() => Err(e),
        Err(e) => Err(Error::new(format!(
            "{e}\nBefore that, this was done:{}",
            changed.concat()
        ))),
    }
}

async fn apply_from(
    manifest: &Manifest,
    from: Source<'_>,
    withdraw: bool,
    applied: &mut Applied,
) -> Result<()> {
    match from {
        Source::Caller {
            caller,
            trust_policy,
        } => {
            let info = caller.confirm().await?;
            match info.principal.role.as_str() {
                roles::ADMIN => {
                    let envelope = read_envelope(trust_policy)?;
                    publish_trust(caller, &envelope, applied).await?;
                    left_behind(caller, manifest, &[], applied).await?;
                }
                roles::OWNER => {
                    Owner::enter(caller, manifest)
                        .await?
                        .publish(withdraw, applied)
                        .await?;
                }
                role => {
                    return Err(Error::new(format!(
                        "{} has the role {role} and answers for nothing in the manifest. Use \
                         the profile of the admin or of an owner",
                        caller.profile.principal
                    )))
                }
            }
        }
        Source::Dir(dir) => apply_all(manifest, dir, withdraw, applied).await?,
    }
    Ok(())
}

async fn apply_all(
    manifest: &Manifest,
    dir: &Path,
    withdraw: bool,
    applied: &mut Applied,
) -> Result<()> {
    let admin = enter(dir, &Identity::Admin).await?;
    let (mut former, mut owners) = (Vec::new(), Vec::new());
    let mut people: Vec<String> = manifest.people.iter().map(|p| p.name.clone()).collect();
    if withdraw {
        people.extend(former_people(manifest, dir)?);
    }
    for person in people {
        let realms = manifest.owned_by(&person);
        let identity = Identity::Owner(person.clone());
        match enter(dir, &identity).await? {
            Ok(owner) if manifest.person(&person).is_none() => former.push(owner),
            Ok(owner) => owners.push(owner),
            // An agent only.
            Err(_) if realms.is_empty() => {}
            Err(missing) => applied.left.push(format!(
                "{identity}: apply {}; {missing}. {} runs: mas --profile owner.toml apply \
                 MANIFEST",
                realms.join(", "),
                person
            )),
        }
    }
    // Every token has been accepted by now, so this does not stop halfway for want of one.
    //
    // Those who leave come first. The others may have to wait for a trust policy, and for that
    // the leavers' keys may have to be revoked.
    for owner in &former {
        let owner = Owner::enter(owner, manifest).await?;
        owner.publish(withdraw, applied).await?;
    }
    let observer = match &admin {
        Ok(admin) => Some(admin),
        Err(_) => owners.first(),
    };
    match &admin {
        Ok(admin) => {
            let file = dir.join(Identity::Admin.profile_file());
            let envelope = read_envelope(&file.with_file_name(TRUST_POLICY_FILE))?;
            publish_trust(admin, &envelope, applied).await?;
        }
        Err(missing) => applied
            .left
            .push(format!("admin: publish the trust policy; {missing}")),
    }
    let mut present = Vec::new();
    for owner in &owners {
        let owner = Owner::enter(owner, manifest).await?;
        owner.publish(withdraw, applied).await?;
        present.push(owner.person);
    }
    match observer {
        Some(observer) => left_behind(observer, manifest, &present, applied).await,
        None => Ok(()),
    }
}

/// Warns of realms that the space still has, although the manifest does not and nobody who is
/// left can take them back. What they depend on holds removals up.
async fn left_behind(
    p: &Participant,
    manifest: &Manifest,
    present: &[&str],
    applied: &mut Applied,
) -> Result<()> {
    let Some(verifier) = p.verifier().await? else {
        return Ok(());
    };
    let (space, name) = (p.space(), &p.profile.space);
    let mut realms = BTreeMap::<String, Vec<String>>::new();
    for d in Dependencies::read(space, name, &verifier, None)
        .await?
        .in_force
    {
        realms
            .entry(d.item.realm)
            .or_default()
            .push(d.item.contract);
    }
    let mut there = scan_pages(space, &Realm::template_in(name), PAGE)
        .await?
        .items;
    there.retain(|r| written_by_owner(&verifier, &r.envelope, &r.realm));
    for realm in &there {
        realms.entry(realm.realm.clone()).or_default();
    }
    let trust = verifier.trust_policy();
    for (realm, contracts) in realms {
        if manifest.realm(&realm).is_some() {
            continue;
        }
        // Who can take it back as it is.
        let tuple = there.iter().find(|r| r.realm == realm);
        let owner = tuple.map(|r| r.owner.as_str()).filter(|owner| {
            trust.keys.iter().any(|k| {
                let revoked = trust.revoked.iter().any(|r| r.key_id == k.key_id);
                let speaks = k.role == Role::Owner && k.realms.contains(&realm);
                speaks && k.subject == *owner && !revoked
            })
        });
        if owner.is_some_and(|o| present.contains(&o)) {
            // Has been told how.
            continue;
        }
        let mut what = format!("realm {realm} is in the space but not in the manifest");
        if !contracts.is_empty() {
            what.push_str(&format!(
                ", and depends on {}: every removal of old behaviour there waits for it",
                contracts.join(", ")
            ));
        }
        let way_out = match owner {
            Some(owner) => format!(
                "{} can take it back: mas --profile owner.toml apply MANIFEST --withdraw",
                Identity::Owner(owner.into())
            ),
            None => "To take it back, enter it in the manifest under an owner who is there, \
                     without consumes; then mas reissue and mas apply --withdraw. After that it \
                     can leave the manifest for good"
                .into(),
        };
        applied.warnings.push(format!("{what}. {way_out}"));
    }
    Ok(())
}

/// People who are not in the manifest any more but whose files are still in the directory.
fn former_people(manifest: &Manifest, dir: &Path) -> Result<Vec<String>> {
    let people = dir.join("people");
    if !people.exists() {
        return Ok(Vec::new());
    }
    let entries = std::fs::read_dir(&people).map_err(Error::io(&people))?;
    let names = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok());
    let mut names: Vec<String> = names.filter(|n| manifest.person(n).is_none()).collect();
    names.sort();
    Ok(names)
}

/// Somebody whose files are in the directory, once the hub has accepted the token.
/// Otherwise says what is missing.
async fn enter(dir: &Path, identity: &Identity) -> Result<Result<Participant, &'static str>> {
    let path = dir.join(identity.profile_file());
    if !path.exists() {
        return Ok(Err("the profile is not here"));
    }
    let who = Participant::load(&path)?;
    if who.profile.key.as_ref().is_some_and(|key| !key.exists()) {
        return Ok(Err("the key is not here"));
    }
    who.confirm().await.map_err(|e| {
        let hint = if e.is_refused() {
            ". The hub has to be started again with the newest hub/server.toml, which has the \
             hash of this token"
        } else if e.is_unavailable() {
            ". Is the hub running? mas serve --config hub/server.toml starts it"
        } else {
            ""
        };
        Error::new(format!("{identity}: {e}{hint}"))
    })?;
    Ok(Ok(who))
}

/// As whom to act.
#[derive(Debug, Clone, Copy)]
pub enum Source<'a> {
    /// As everybody whose files are in this directory.
    Dir(&'a Path),
    /// As one principal.
    Caller {
        /// The admin or an owner.
        caller: &'a Participant,
        /// The file with the signed trust policy, for the admin.
        trust_policy: &'a Path,
    },
}

async fn publish_trust(
    admin: &Participant,
    envelope: &DsseEnvelope,
    applied: &mut Applied,
) -> Result<()> {
    let who = &admin.profile.principal;
    let space_id = &admin.profile.space_id;
    let offered = Verifier::new(admin.profile.root.clone(), space_id, envelope)?;
    let version = offered.trust_policy().version;
    if let Some(current) = admin.verifier().await? {
        let current = current.trust_policy();
        if current == offered.trust_policy() {
            applied.note(who, format!("trust policy version {version}"), false);
            return Ok(());
        }
        if current.version >= version {
            return Err(Error::new(format!(
                "the space has version {} of the trust policy, and the file is version {version} \
                 with another content. Use the newest file",
                current.version
            )));
        }
    }
    let policy = TrustPolicy {
        version,
        envelope: envelope.clone(),
    };
    let out = out_kind(admin.space(), &admin.profile.space, &policy).await?;
    if !out.created {
        return Err(Error::new(format!(
            "tuple {} takes the place of version {version} of the trust policy, but the root key \
             of the profile did not sign it for this space. Issue a further version",
            out.tuple.id()
        )));
    }
    applied.note(
        who,
        format!("trust policy version {version} published"),
        true,
    );
    Ok(())
}

/// An owner at work.
struct Owner<'a> {
    p: &'a Participant,
    person: &'a str,
    manifest: &'a Manifest,
    verifier: Verifier,
}

impl<'a> Owner<'a> {
    async fn enter(p: &'a Participant, manifest: &'a Manifest) -> Result<Owner<'a>> {
        let person = p.person()?;
        if p.profile.space_id != manifest.space_id {
            return Err(Error::new(format!(
                "the manifest is for space {:?}, but the profile of {} for {:?}",
                manifest.space_id, p.profile.principal, p.profile.space_id
            )));
        }
        let verifier = p.require_verifier().await?;
        let this = Owner {
            p,
            person,
            manifest,
            verifier,
        };
        this.check_key()?;
        Ok(this)
    }

    /// What an owner publishes counts only if the trust policy in the space says so.
    fn check_key(&self) -> Result<()> {
        let id = self.p.key()?.key_id();
        let trust = self.verifier.trust_policy();
        let who = &self.p.profile.principal;
        let known = trust.keys.iter().find(|k| k.key_id == id);
        let revoked = trust.revoked.iter().any(|r| r.key_id == id);
        let version = trust.version;
        let Some(key) = known.filter(|k| !revoked && k.subject == self.person) else {
            return Err(Error::new(format!(
                "trust policy version {version} in the space does not accept key {id} for {who}. \
                 If there is a newer one, the admin has to publish it first",
            )));
        };
        let realms = self.manifest.owned_by(self.person);
        match realms.iter().find(|r| !key.realms.contains(r)) {
            None => Ok(()),
            Some(realm) => Err(Error::new(format!(
                "by trust policy version {version} in the space, {who} does not speak for realm \
                 {realm}. A new one is needed (mas reissue), which the admin has to publish first"
            ))),
        }
    }

    fn realms(&self) -> impl Iterator<Item = &'a RealmEntry> + '_ {
        let mine = |r: &&RealmEntry| r.owner == self.person;
        self.manifest.realms.iter().filter(mine)
    }

    async fn publish(&self, withdraw: bool, applied: &mut Applied) -> Result<()> {
        // Before anything is written: a realm nobody can fetch stops all work on it.
        for realm in self.realms() {
            let head = Checkout::of(&realm.repo_url()?, &realm.branch).await;
            let head = head.map_err(|e| Error::new(format!("realm {}: {e}", realm.name)))?;
            // Whoever sets up a group may well add the tests later.
            if let Some((why, more)) = without_tests(&realm.tests()?, &head) {
                applied.hints.push(format!(
                    "realm {}: {why} at the head of {}{more}. Until that is mended, no patch for it \
                     can be tested",
                    realm.name, realm.branch
                ));
            }
        }
        for realm in self.realms() {
            self.realm(realm, applied).await?;
            self.policy(realm, applied).await?;
            self.dependencies(realm, withdraw, applied).await?;
            for contract in &realm.provides {
                self.lineage(realm, contract, applied).await?;
            }
        }
        self.former_realms(withdraw, applied).await
    }

    fn note(&self, applied: &mut Applied, what: String, changed: bool) {
        applied.note(&self.p.profile.principal, what, changed);
    }

    async fn realm(&self, entry: &RealmEntry, applied: &mut Applied) -> Result<()> {
        let (space, name) = (self.p.space(), entry.name.as_str());
        let wanted = Realm {
            realm: name.into(),
            owner: entry.owner.clone(),
            repo_url: entry.repo_url()?,
            branch: entry.branch.clone(),
            test_dir: entry.tests()?.dir().clone(),
            framework: entry.framework.clone(),
            provides: entry.provides.clone(),
            go: entry.go_settings()?,
        };
        let template = Realm::template_in(&self.p.profile.space).realm(name);
        let found = scan_pages(space, &template, PAGE).await?.items;
        if let Some(current) = realm_by_owner(&self.verifier, &found, name) {
            if current.item == wanted {
                self.note(applied, format!("realm {name}"), false);
                return Ok(());
            }
        }
        // One that somebody else wrote only has to go; the owner's own is what changes.
        let current = realm_by_owner(&self.verifier, &found, name);
        if let Some(old) = current.or(found.first()) {
            if transition(space, old, &wanted, NOW).await?.is_none() {
                return Err(meanwhile(&format!("realm {name}")));
            }
            let what = differences(&old.item, &wanted);
            self.note(applied, format!("realm {name} replaced: {what}"), true);
            return Ok(());
        }
        let out = out_kind(space, &self.p.profile.space, &wanted).await?;
        if !out.created {
            return Err(Error::new(format!(
                "tuple {} takes the place of realm {name} but cannot be read",
                out.tuple.id()
            )));
        }
        self.note(applied, format!("realm {name} published"), true);
        Ok(())
    }

    async fn policy(&self, entry: &RealmEntry, applied: &mut Applied) -> Result<()> {
        let (space, name) = (self.p.space(), entry.name.as_str());
        let template = Policy::template_in(&self.p.profile.space).realm(name);
        let found = scan_pages(space, &template, PAGE).await?.items;
        // As the merge actor does: the newest that an owner signed, whether it can be
        // followed or not.
        let signed = |t: &Typed<Policy>| {
            self.verifier
                .policy_version(&t.item.envelope, name, t.observed())
        };
        let newest = found
            .iter()
            .filter_map(|t| Some((signed(t)?, t)))
            .max_by_key(|(version, _)| *version);
        let mut version = 1;
        if let Some((current, tuple)) = newest {
            let verified = tuple.verify(&self.verifier).ok();
            let policy = verified.as_ref().and_then(|v| v.get::<mas_trust::Policy>());
            if policy == Some(&self.manifest.policy(entry, current)?) {
                let what = format!("policy of {name}, version {current}");
                self.note(applied, what, false);
                return Ok(());
            }
            version = current.saturating_add(1);
        }
        let key = self.p.key()?;
        // Others can take up versions with policies that nobody follows.
        for version in version..version.saturating_add(VERSIONS) {
            let policy = Policy::sign(&self.manifest.policy(entry, version)?, &key)?;
            if out_kind(space, &self.p.profile.space, &policy)
                .await?
                .created
            {
                let what = format!("policy of {name}, version {version}, signed and published");
                self.note(applied, what, true);
                return Ok(());
            }
        }
        Err(Error::new(format!(
            "no version from {version} on is free for the policy of {name}"
        )))
    }

    async fn dependencies(
        &self,
        entry: &RealmEntry,
        withdraw: bool,
        applied: &mut Applied,
    ) -> Result<()> {
        let (space, name) = (self.p.space(), entry.name.as_str());
        let template = Dependency::template_in(&self.p.profile.space).realm(name);
        let found = scan_pages(space, &template, PAGE).await?.items;
        for contract in &entry.consumes {
            let what = format!("{name} depends on {contract}");
            let same = || found.iter().filter(|d| d.contract == *contract);
            // One that somebody else declared counts for nothing.
            let known = same().any(|d| written_by_owner(&self.verifier, &d.envelope, name));
            if !known {
                let dependency = Dependency {
                    realm: name.into(),
                    contract: contract.clone(),
                };
                let foreign = same().fold(Step::new(), |step, d| step.take(d.this()));
                let step = foreign.out_kind(&self.p.profile.space, &dependency)?;
                if space.step(&step, NOW).await?.is_none() {
                    return Err(meanwhile(&what));
                }
            }
            self.note(applied, what, !known);
        }
        for (contract, declared) in self.other_dependencies(name, &entry.consumes).await? {
            let what = format!("{name} depends on {contract}");
            if withdraw {
                self.withdraw(name, &contract, declared).await?;
                self.note(applied, format!("{what}: withdrawn"), true);
                self.still_open(name, &contract, applied).await?;
            } else {
                applied.warnings.push(format!(
                    "the space says that {what}, the manifest does not. To take it back, add \
                     --withdraw"
                ));
            }
        }
        Ok(())
    }

    /// The contracts that the realm depends on by the word of the space, but for those in
    /// `keep`: because the dependency is in force, whether its tuple is there or not, or
    /// because there is a tuple that says so. With the author of the one in force.
    async fn other_dependencies(
        &self,
        realm: &str,
        keep: &[String],
    ) -> Result<BTreeMap<String, Option<String>>> {
        let (space, name) = (self.p.space(), &self.p.profile.space);
        let known = Dependencies::read(space, name, &self.verifier, None).await?;
        let template = Dependency::template_in(name).realm(realm);
        let there = scan_pages(space, &template, PAGE).await?.items;
        let there = there.into_iter().map(|d| (d.item.contract, None));
        let in_force = known.in_force.into_iter().filter(|d| d.realm == realm);
        let in_force = in_force.map(|d| (d.item.contract, Some(d.envelope.author)));
        let mut found: BTreeMap<_, _> = there.chain(in_force).collect();
        found.retain(|contract, _| !keep.contains(contract));
        Ok(found)
    }

    /// Takes a dependency back, in force by the word of `declared` or of nobody.
    ///
    /// Only the principal that declared a dependency can end it. If that is somebody else,
    /// for instance because the realm has changed hands, or if the tuple is gone, this owner
    /// takes the dependency over first.
    async fn withdraw(&self, realm: &str, contract: &str, declared: Option<String>) -> Result<()> {
        let (space, name) = (self.p.space(), &self.p.profile.space);
        let what = format!("{realm} depends on {contract}");
        let template = Dependency::template_in(name)
            .realm(realm)
            .contract(contract);
        let there = scan_pages(space, &template, PAGE).await?.items;
        let clear = there
            .iter()
            .fold(Step::new(), |step, d| step.take(d.this()));
        let me = &self.p.profile.principal;
        let mine = there.iter().any(|d| d.envelope.author == *me);
        let last = if mine || declared.is_none() {
            clear
        } else {
            let own = Dependency {
                realm: realm.into(),
                contract: contract.into(),
            };
            let step = clear.out_kind(name, &own)?;
            let commit = space.step(&step, NOW).await?;
            let commit = commit.ok_or_else(|| meanwhile(&what))?;
            let mut step = Step::new();
            for out in &commit.outs {
                if !out.created {
                    return Err(Error::new(format!(
                        "tuple {} takes the place of the dependency of {realm} on {contract} \
                         but cannot be read",
                        out.tuple.id()
                    )));
                }
                step = step.take(Template::new(name, Dependency::KIND).id(out.tuple.id()));
            }
            step
        };
        match space.step(&last, NOW).await? {
            Some(_) => Ok(()),
            None => Err(meanwhile(&what)),
        }
    }

    /// Names the problems about a realm that has just stopped to depend on a contract. Nobody has to
    /// solve them any more, but they hold things up until they are closed.
    async fn still_open(&self, realm: &str, contract: &str, applied: &mut Applied) -> Result<()> {
        let about = Problem::template_in(&self.p.profile.space)
            .key(Constraint::Prefix(format!("{contract}/")))
            .state(IssueState::Open);
        for problem in scan_pages(self.p.space(), &about, PAGE).await?.items {
            let subject = problem.slug().and_then(|slug| slug.split_once(':'));
            let rest = subject.and_then(|(_, subject)| subject.strip_prefix(realm));
            if rest.is_some_and(|rest| rest.starts_with(['/', '#'])) && !is_passing(&problem) {
                applied.hints.push(format!(
                    "problem #{0}, {1}, is still open and holds the removal of old behaviour of \
                     {contract} up. If it was only about what {realm} had to adapt, it is settled \
                     now: mas problem close {0}",
                    problem.id(),
                    problem.key
                ));
            }
        }
        Ok(())
    }

    async fn lineage(
        &self,
        entry: &RealmEntry,
        contract: &str,
        applied: &mut Applied,
    ) -> Result<()> {
        let (space, name) = (self.p.space(), &self.p.profile.space);
        let template = Lineage::template_in(name).contract(contract);
        if let Some(current) = rd_kind(space, &template, NOW).await? {
            let what = format!("contract {contract} at version {}", current.head);
            self.note(applied, what, false);
            return Ok(());
        }
        let source = self.manifest.contracts.get(contract);
        let head = match source.map(|s| (&s.file, &s.version)) {
            Some((_, Some(version))) => version.clone(),
            Some((Some(file), _)) => {
                let bytes = file_at_head(entry, file).await?;
                mas_trust::Digest::of_bytes(bytes).to_string()
            }
            _ => {
                return Err(Error::new(format!(
                    "contract {contract} has neither a file nor a version"
                )))
            }
        };
        let lineage = Lineage {
            contract: contract.into(),
            head,
        };
        out_kind(space, name, &lineage).await?;
        let what = format!("contract {contract} begins at version {}", lineage.head);
        self.note(applied, what, true);
        Ok(())
    }

    async fn former_realms(&self, withdraw: bool, applied: &mut Applied) -> Result<()> {
        let template = Realm::template_in(&self.p.profile.space).owner(self.person);
        let found = scan_kind(self.p.space(), &template, PAGE).await?.items;
        for old in found {
            let genuine = written_by_owner(&self.verifier, &old.envelope, &old.realm);
            if !genuine || self.manifest.realm(&old.realm).is_some() {
                continue;
            }
            let what = format!("realm {}", old.realm);
            if withdraw {
                // What nobody can answer for would hold every removal up.
                for (contract, declared) in self.other_dependencies(&old.realm, &[]).await? {
                    self.withdraw(&old.realm, &contract, declared).await?;
                    let what = format!("{} depends on {contract}", old.realm);
                    self.note(applied, format!("{what}: withdrawn"), true);
                    self.still_open(&old.realm, &contract, applied).await?;
                }
                let step = Step::new().take(old.this());
                if self.p.space().step(&step, NOW).await?.is_none() {
                    return Err(meanwhile(&what));
                }
                self.note(applied, format!("{what}: withdrawn"), true);
            } else {
                applied.warnings.push(format!(
                    "{what} is in the space but not in the manifest. To take it back, add \
                     --withdraw"
                ));
            }
        }
        Ok(())
    }
}

fn meanwhile(what: &str) -> Error {
    Error::new(format!(
        "somebody else changed {what} at the same time; try again"
    ))
}

/// A file at the head of a realm's branch.
pub(crate) async fn file_at_head(realm: &RealmEntry, file: &RelPath) -> Result<Vec<u8>> {
    let checkout = Checkout::of(&realm.repo_url()?, &realm.branch).await;
    let checkout = checkout.map_err(|e| Error::new(format!("realm {}: {e}", realm.name)))?;
    std::fs::read(checkout.root().join(file.as_str())).map_err(|e| {
        Error::new(format!(
            "realm {}: {file} at the head of {}: {e}",
            realm.name, realm.branch
        ))
    })
}

fn list<T: ToString>(items: &[T]) -> String {
    let items: Vec<String> = items.iter().map(T::to_string).collect();
    items.join(", ")
}

fn differences(old: &Realm, new: &Realm) -> String {
    let provides = |r: &Realm| r.provides.join(", ");
    let tags = |r: &Realm| list(&r.go.build_tags);
    let skipped = |r: &Realm| list(&r.go.skip_packages);
    let fields = [
        ("owner", old.owner.clone(), new.owner.clone()),
        ("repo", old.repo_url.to_string(), new.repo_url.to_string()),
        ("branch", old.branch.to_string(), new.branch.to_string()),
        (
            "test_dir",
            old.test_dir.to_string(),
            new.test_dir.to_string(),
        ),
        ("framework", old.framework.clone(), new.framework.clone()),
        ("provides", provides(old), provides(new)),
        ("go.build_tags", tags(old), tags(new)),
        ("go.skip_packages", skipped(old), skipped(new)),
    ];
    let changed = fields.iter().filter(|(_, a, b)| a != b);
    let changed: Vec<String> = changed
        .map(|(what, a, b)| format!("{what} {a:?} is now {b:?}"))
        .collect();
    if changed.is_empty() {
        return "no key that counts stood for it".into();
    }
    changed.join("; ")
}
