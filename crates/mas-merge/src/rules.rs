//! What the actor decides by: trust policy, realm, policy and the provider's change, each
//! held to what makes it believable.

use mas_core::{Constraint, Guard, MetaKey, Range, Space, Template};
use mas_trust::{Digest, Role, TaskRole, Verifier};
use mas_vocab::{
    check_change, kinds, realm_by_owner, scan_pages, BlobStore, Kind, Merges, TemplateOf, Typed,
};

use crate::{MergeActor, MergeError};

/// Most tuples read by one scan. If there are more, further scans get the rest: deciding on
/// part of them could overlook the one that matters, and an error would let anybody who
/// writes enough of them stop the actor.
const PAGE: usize = 10_000;

/// The rules in force at some moment.
pub(crate) struct Rules {
    pub verifier: Verifier,
    /// Subject of the actor's own key, and name of its principal.
    pub identity: String,
    pub realm: Typed<kinds::Realm>,
    pub policy: mas_trust::Policy,
    pub policy_digest: Digest,
    /// Hold as long as nobody has touched what the rules were read from. A tuple that turns
    /// out not to count breaks them too, but only until the rules are read again.
    pub unchanged: Vec<Guard>,
}

/// Matches what `template` does, as far as it is newer than `last`: ids grow.
pub(crate) fn newer_than(template: impl Into<Template>, last: u64) -> Template {
    let newer = Range {
        min: Some(i64::try_from(last).unwrap_or(i64::MAX).saturating_add(1)),
        max: None,
    };
    template.into().meta(MetaKey::Id, Constraint::Range(newer))
}

fn unix_millis() -> i64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

impl<S: Space, B: BlobStore> MergeActor<S, B> {
    /// All matches; malformed ones are skipped.
    pub(crate) async fn all<T: Kind>(
        &self,
        template: &TemplateOf<T>,
    ) -> Result<Vec<Typed<T>>, MergeError> {
        Ok(self.all_seen(template).await?.0)
    }

    /// Like [`Self::all`], with the highest id among the matches, malformed ones included;
    /// 0 if there are none. For guards against what has not been seen.
    pub(crate) async fn all_seen<T: Kind>(
        &self,
        template: &TemplateOf<T>,
    ) -> Result<(Vec<Typed<T>>, u64), MergeError> {
        let found = scan_pages(&self.space, template, PAGE).await?;
        for m in &found.malformed {
            tracing::debug!(
                id = m.stored.id(),
                "ignoring a malformed tuple: {}",
                m.error
            );
        }
        let ids = found.items.iter().map(Typed::id);
        let last = ids.chain(found.malformed.iter().map(|m| m.stored.id()));
        let last = last.max().unwrap_or(0);
        Ok((found.items, last))
    }

    /// A verifier with the newest trust policy the pinned root signed. Never goes back to
    /// an older one within the life of the actor. Also returns the id of the last trust
    /// policy seen, whether it counts or not.
    async fn verifier(&self) -> Result<(Verifier, u64), MergeError> {
        let template = kinds::TrustPolicy::template_in(&self.config.space);
        let (mut offered, last) = self.all_seen(&template).await?;
        offered.sort_by_key(|t| t.version);
        let mut current = self.verifier.lock().unwrap_or_else(|e| e.into_inner());
        for t in offered {
            let result = match current.as_mut() {
                Some(v) => v.update(&t.item.envelope),
                None => {
                    let space_id = &self.config.space_id;
                    Verifier::new(self.root.clone(), space_id, &t.item.envelope)
                        .map(|v| *current = Some(v))
                }
            };
            if let Err(e) = result {
                tracing::debug!(id = t.id(), "ignoring a trust policy: {e}");
            }
        }
        current
            .clone()
            .map(|v| (v, last))
            .ok_or_else(|| MergeError::NotReady("no trust policy signed by the root".into()))
    }

    /// Loads the rules afresh.
    pub(crate) async fn rules(&self) -> Result<Rules, MergeError> {
        let not_ready = |why: String| Err(MergeError::NotReady(why));
        let name = &self.config.realm;
        let (verifier, last_trust) = self.verifier().await?;
        let trust = verifier.trust_policy();
        let own = self.key.key_id();
        let Some(key) = trust.keys.iter().find(|k| {
            k.key_id == own
                && k.role == Role::MergeActor
                && k.realms.contains(name)
                && !trust.revoked.iter().any(|r| r.key_id == own)
                && k.not_after
                    .map_or(true, |t| unix_millis() <= t.timestamp_millis())
        }) else {
            return not_ready(format!(
                "{own} is no valid merge-actor key for realm {name:?}"
            ));
        };
        let identity = key.subject.clone();

        let Some(realm) = self.realm(&verifier, name).await? else {
            return not_ready(format!("no realm {name:?} written by its owner"));
        };

        let template = kinds::Policy::template_in(&self.config.space).realm(name);
        let (policies, last_policy) = self.all_seen(&template).await?;
        let (policy, tuple) = policy_in_force(&verifier, name, &policies)?;
        let space = &self.config.space;
        let unchanged = vec![
            Guard::Read(realm.this()),
            Guard::Read(tuple),
            Guard::Absent(newer_than(template, last_policy)),
            Guard::Absent(newer_than(
                kinds::TrustPolicy::template_in(space),
                last_trust,
            )),
        ];
        Ok(Rules {
            unchanged,
            policy_digest: policy.digest()?,
            verifier,
            identity,
            realm,
            policy,
        })
    }

    /// The realm called `name`, if its owner declared it.
    pub(crate) async fn realm(
        &self,
        verifier: &Verifier,
        name: &str,
    ) -> Result<Option<Typed<kinds::Realm>>, MergeError> {
        let found = self.realms(name).await?;
        Ok(realm_by_owner(verifier, &found, name).cloned())
    }

    /// Everything that calls itself the realm `name`.
    async fn realms(&self, name: &str) -> Result<Vec<Typed<kinds::Realm>>, MergeError> {
        let template = kinds::Realm::template_in(&self.config.space).realm(name);
        self.all(&template).await
    }

    /// The change that leads `contract` to `target`, if the owner of a realm that provides
    /// the contract wrote it.
    pub(crate) async fn change(
        &self,
        verifier: &Verifier,
        contract: &str,
        target: &str,
    ) -> Result<Option<kinds::Change>, MergeError> {
        let template = kinds::Change::template_in(&self.config.space)
            .contract(contract)
            .to(target);
        for change in self.all(&template).await? {
            let realms = self.realms(&change.realm).await?;
            match check_change(verifier, &change, &realms) {
                Ok(()) => return Ok(Some(change.item)),
                Err(why) => tracing::warn!(id = change.id(), "ignoring a change: {why}"),
            }
        }
        Ok(None)
    }

    /// The newest merge of this kind of work into the realm, as its merge actor signed it.
    pub(crate) async fn merged(
        &self,
        verifier: &Verifier,
        realm: &str,
        role: TaskRole,
        contract: &str,
        target: &str,
    ) -> Result<Option<kinds::MergeRecord>, MergeError> {
        let template = kinds::MergeRecord::template_in(&self.config.space)
            .realm(realm)
            .role(role)
            .contract(contract)
            .target(target);
        let merges = Merges::sift(verifier, self.all(&template).await?);
        // One line, however many somebody has written.
        if let Some((first, e)) = merges.rejected.first() {
            let count = merges.rejected.len();
            tracing::warn!(id = first.id(), count, "ignoring merge records: {e}");
        }
        let newest = merges.newest(realm, role, contract, target);
        Ok(newest.map(|r| r.item.clone()))
    }
}

/// The newest policy an owner of `realm` signed, and the tuple it is in.
///
/// Whatever nobody entitled to it signed is ignored. But a policy that an owner did sign and
/// that this actor cannot follow replaces the older ones all the same. They may be laxer, so
/// then nothing is decided until there is a newer one.
fn policy_in_force(
    verifier: &Verifier,
    realm: &str,
    policies: &[Typed<kinds::Policy>],
) -> Result<(mas_trust::Policy, Template), MergeError> {
    let mut newest: Option<(mas_trust::Policy, Template)> = None;
    let mut refused: Option<(u64, String)> = None;
    for p in policies {
        let e = match p.verify(verifier) {
            Ok(verified) => {
                let policy = verified.get::<mas_trust::Policy>();
                if let Some(policy) = policy.filter(|new| {
                    let known = newest.as_ref();
                    known.map_or(true, |(known, _)| known.version <= new.version)
                }) {
                    newest = Some((policy.clone(), p.this()));
                }
                continue;
            }
            Err(e) => e,
        };
        let (envelope, observed) = p.signed();
        match verifier.policy_version(envelope, realm, observed) {
            Some(version) if refused.as_ref().map_or(true, |(v, _)| *v < version) => {
                let why = format!(
                    "tuple {} holds version {version} of the policy of realm {realm:?}, signed \
                     by its owner, which cannot be followed: {e}",
                    p.id()
                );
                refused = Some((version, why));
            }
            Some(_) => {}
            None => tracing::warn!(id = p.id(), "ignoring a policy: {e}"),
        }
    }
    match (newest, refused) {
        (Some(newest), None) => Ok(newest),
        (Some(newest), Some((version, _))) if version <= newest.0.version => Ok(newest),
        (_, Some((_, why))) => Err(MergeError::NotReady(why)),
        (None, None) => Err(MergeError::NotReady(format!(
            "no policy signed by an owner of realm {realm:?}"
        ))),
    }
}
