//! What the actor decides by: trust policy, realm, policy and the provider's change, each
//! held to what makes it believable.

use mas_core::{Constraint, Envelope, Guard, MetaKey, Range, Space, Template};
use mas_trust::{Digest, Role, TaskRole, Verifier};
use mas_vocab::{kinds, roles, scan_kind, BlobStore, Kind, TemplateOf, Typed};

use crate::{MergeActor, MergeError};

/// Most tuples read by one scan. Deciding on part of them could overlook the one that
/// matters, so more than this is an error.
const SCAN_LIMIT: usize = 10_000;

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

/// Whether the hub saw the tuple come from an owner who, by the trust policy, answered for
/// `realm` at the time. These tuples are not signed, so the owner's key stands for the
/// owner: what is written once it has expired or been revoked counts for nothing, just like
/// a signature.
fn written_by_owner(verifier: &Verifier, envelope: &Envelope, realm: &str) -> bool {
    let trust = verifier.trust_policy();
    envelope.role == roles::OWNER
        && trust.keys.iter().any(|k| {
            k.role == Role::Owner
                && envelope.owner.as_ref() == Some(&k.subject)
                && k.realms.iter().any(|r| r == realm)
                && k.not_after
                    .map_or(true, |t| envelope.created_at.0 <= t.timestamp_millis())
                && !trust
                    .revoked
                    .iter()
                    .any(|r| r.key_id == k.key_id && envelope.rev >= r.distrust_from_rev)
        })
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
        let found = scan_kind(&self.space, template, SCAN_LIMIT).await?;
        for m in &found.malformed {
            tracing::debug!(
                id = m.stored.id(),
                "ignoring a malformed tuple: {}",
                m.error
            );
        }
        if found.truncated {
            let why = format!("more than {SCAN_LIMIT} {} tuples", T::KIND);
            return Err(MergeError::NotReady(why));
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
                    Verifier::new(self.root.clone(), &t.item.envelope).map(|v| *current = Some(v))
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
        let (mut policies, last_policy) = self.all_seen(&template).await?;
        policies.sort_by_key(|p| p.version);
        let newest = policies.iter().rev().find_map(|p| {
            let verified = p
                .verify(&verifier)
                .map_err(|e| tracing::warn!(id = p.id(), "ignoring a policy: {e}"))
                .ok()?;
            let policy = verified.get::<mas_trust::Policy>().cloned()?;
            Some((policy, p.this()))
        });
        let Some((policy, tuple)) = newest else {
            return not_ready(format!("no policy signed by an owner of realm {name:?}"));
        };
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
    async fn realm(
        &self,
        verifier: &Verifier,
        name: &str,
    ) -> Result<Option<Typed<kinds::Realm>>, MergeError> {
        let template = kinds::Realm::template_in(&self.config.space).realm(name);
        let found = self.all(&template).await?;
        Ok(found
            .into_iter()
            .find(|r| written_by_owner(verifier, &r.envelope, name)))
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
            if !written_by_owner(verifier, &change.envelope, &change.realm) {
                continue;
            }
            let realm = self.realm(verifier, &change.realm).await?;
            if realm.is_some_and(|r| r.provides.iter().any(|c| c == contract)) {
                return Ok(Some(change.item));
            }
        }
        Ok(None)
    }

    /// Verified merge records, oldest first. The signature does not cover contract, target
    /// and role, so the record must also come from the principal that signed it: another
    /// merge actor could otherwise republish it with other values.
    pub(crate) async fn merged(
        &self,
        verifier: &Verifier,
        realm: &str,
        role: TaskRole,
        contract: &str,
        target: &str,
    ) -> Result<Vec<Typed<kinds::MergeRecord>>, MergeError> {
        let template = kinds::MergeRecord::template_in(&self.config.space)
            .realm(realm)
            .role(role)
            .contract(contract)
            .target(target);
        let mut records = self.all(&template).await?;
        records.retain(|r| is_genuine(r, verifier));
        Ok(records)
    }
}

/// Whether the merge record is signed by the very principal that wrote it.
pub(crate) fn is_genuine(record: &Typed<kinds::MergeRecord>, verifier: &Verifier) -> bool {
    match record.verify(verifier) {
        Ok(v) => {
            let author = &record.envelope.author;
            v.signers().iter().any(|s| s.subject == *author)
        }
        Err(e) => {
            tracing::warn!(id = record.id(), "ignoring a merge record: {e}");
            false
        }
    }
}
