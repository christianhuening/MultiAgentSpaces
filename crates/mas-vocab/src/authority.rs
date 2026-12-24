//! Which tuples count. The hub's permissions know roles, not realms (see
//! [`crate::standard_rules`]), so whoever acts on a tuple has to ask who wrote or signed it.
//! Every actor that decides something by such tuples goes by the rules in this module, so
//! that all of them come to the same answer.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use mas_core::{Constraint, Envelope, EventKind, Space};
use mas_trust::{Digest, KeyId, Role, TaskRole, TrustedKey, Verifier};

use crate::kinds::{Change, Dependency, MergeRecord, Realm, TrustPolicy};
use crate::{roles, scan_kind, Kind, Typed, VocabError};

/// Events read at a time.
const EVENTS: usize = 1_000;

/// Whether the hub saw the tuple come from an owner who, by the trust policy, answered for
/// `realm` at the time.
///
/// For tuples that are not signed. There the owner's key stands for the owner: what is
/// written once it has expired or been revoked counts for nothing, just like a signature.
pub fn written_by_owner(verifier: &Verifier, envelope: &Envelope, realm: &str) -> bool {
    owners_keys(verifier, envelope, realm).any(|k| !is_revoked(verifier, envelope, k))
}

/// The keys under which the author was an owner of the realm at the time, including those
/// revoked since.
fn owners_keys<'a>(
    verifier: &'a Verifier,
    envelope: &'a Envelope,
    realm: &'a str,
) -> impl Iterator<Item = &'a TrustedKey> {
    let all = verifier.trust_policy().keys.iter();
    all.filter(move |k| {
        k.role == Role::Owner
            && envelope.role == roles::OWNER
            && envelope.owner.as_ref() == Some(&k.subject)
            && covers(k, envelope, realm)
    })
}

/// Whether the hub saw the tuple come from the merge actor that, by the trust policy,
/// answered for `realm` at the time. Its principal is named like the subject of its key.
/// Otherwise like [`written_by_owner`].
pub fn written_by_merge_actor(verifier: &Verifier, envelope: &Envelope, realm: &str) -> bool {
    envelope.role == roles::MERGE_ACTOR
        && verifier.trust_policy().keys.iter().any(|k| {
            k.role == Role::MergeActor
                && envelope.author == k.subject
                && covers(k, envelope, realm)
                && !is_revoked(verifier, envelope, k)
        })
}

/// Whether the key speaks for the realm and had not expired when the tuple was written.
fn covers(key: &TrustedKey, envelope: &Envelope, realm: &str) -> bool {
    key.realms.iter().any(|r| r == realm)
        && key
            .not_after
            .map_or(true, |t| envelope.created_at.0 <= t.timestamp_millis())
}

fn is_revoked(verifier: &Verifier, envelope: &Envelope, key: &TrustedKey) -> bool {
    let revoked = verifier.trust_policy().revoked.iter();
    let mut of_key = revoked.filter(|r| r.key_id == key.key_id);
    of_key.any(|r| envelope.rev >= r.distrust_from_rev)
}

/// Whether an unsigned tuple about work in `realm`, a `task` or an `obligation`, was written
/// by somebody whose business that is: the flow rules, an owner of the realm, or the realm's
/// merge actor, which puts turned-down work out again. Others can write one just as well, but
/// it counts for nothing.
pub fn in_charge(verifier: &Verifier, envelope: &Envelope, realm: &str) -> bool {
    envelope.role == roles::FLOW
        || written_by_owner(verifier, envelope, realm)
        || written_by_merge_actor(verifier, envelope, realm)
}

/// The realm called `name`: the first tuple about it that its owner wrote.
pub fn realm_by_owner<'a>(
    verifier: &Verifier,
    realms: &'a [Typed<Realm>],
    name: &str,
) -> Option<&'a Typed<Realm>> {
    realms
        .iter()
        .find(|r| r.realm == name && written_by_owner(verifier, &r.envelope, name))
}

/// Whether a proposed change counts: an owner of the realm it names wrote it, and that
/// realm, as its owner declared it, provides the contract. Otherwise says why not.
///
/// `realms` are the realm tuples of the space, or at least those of the change's realm.
pub fn check_change(
    verifier: &Verifier,
    change: &Typed<Change>,
    realms: &[Typed<Realm>],
) -> Result<(), String> {
    let (name, contract) = (&change.realm, &change.contract);
    if !written_by_owner(verifier, &change.envelope, name) {
        return Err(format!("not written by an owner of realm {name:?}"));
    }
    match realm_by_owner(verifier, realms, name) {
        None => Err(format!("no realm {name:?} was declared by its owner")),
        Some(r) if !r.provides.iter().any(|c| c == contract) => {
            Err(format!("realm {name:?} does not provide {contract:?}"))
        }
        Some(_) => Ok(()),
    }
}

/// Which realms consume a contract, by the word of their owners.
///
/// The hub lets every owner take every dependency, so that one is gone does not say that its
/// owner withdrew it. The space's history does: **a dependency that an owner of its realm
/// declared stays in force until the principal that declared it takes it back**, or until it
/// reaches the time to live it was given.
///
/// That holds also if the owner's key is revoked later, whatever for. The realm has not
/// stopped using the contract by that, and to act as if it had could break it. A present owner
/// who declares the dependency takes it over, and can then withdraw it. Once the revocation is
/// published, the former owner can neither declare nor withdraw anything.
#[derive(Debug, Default)]
pub struct Dependencies {
    /// Those in force, whether or not the tuple is still there, in the order they were
    /// declared.
    pub in_force: Vec<Typed<Dependency>>,
    /// By the id of a dependency in force whose tuple is gone: the principal that took it.
    pub taken: BTreeMap<u64, String>,
    /// Ids of those in force that were declared with a key that is revoked by now.
    pub orphaned: BTreeSet<u64>,
    /// Tuples in the space that no owner of the realm they name wrote.
    pub foreign: Vec<Typed<Dependency>>,
    /// Highest id of any dependency tuple there has been, readable or not; 0 if there was
    /// none. For guards against later ones.
    pub last: u64,
}

impl Dependencies {
    /// Reads the history of the dependencies on one contract, or on all.
    pub async fn read(
        space: &(impl Space + ?Sized),
        space_name: &str,
        verifier: &Verifier,
        contract: Option<&str>,
    ) -> Result<Self, VocabError> {
        let which = contract.map_or(Constraint::Exists, Constraint::from);
        let template = Dependency::template_in(space_name).contract(which);
        let mut found = Dependencies::default();
        let mut live = BTreeMap::<u64, Typed<Dependency>>::new();
        let mut declared = BTreeMap::<(String, String), Typed<Dependency>>::new();
        let revoked = revocations(space, space_name, verifier).await?;
        // Whether the author was known as an owner when the envelope was stamped.
        let was_owner = |envelope: &Envelope, realm: &str| {
            owners_keys(verifier, envelope, realm).any(|key| {
                !is_revoked(verifier, envelope, key)
                    || revoked
                        .get(&key.key_id)
                        .map_or(true, |published| envelope.rev < *published)
            })
        };
        let mut since = 0;
        loop {
            let batch = space
                .events(&template, since, EVENTS, Duration::ZERO)
                .await?;
            if batch.events.is_empty() {
                break;
            }
            since = batch.next_rev;
            for event in batch.events {
                let id = event.tuple.id();
                found.last = found.last.max(id);
                let Ok(d) = Typed::<Dependency>::try_from(event.tuple) else {
                    continue;
                };
                let key = (d.realm.clone(), d.contract.clone());
                match event.kind {
                    EventKind::Out => {
                        let counts = |d: &Typed<Dependency>| {
                            written_by_owner(verifier, &d.envelope, &d.realm)
                        };
                        let did = was_owner(&d.envelope, &d.realm);
                        if counts(&d) || (did && !declared.get(&key).is_some_and(counts)) {
                            declared.insert(key, d.clone());
                        }
                        live.insert(id, d);
                    }
                    EventKind::Taken | EventKind::Ttl => {
                        live.remove(&id);
                        let expired = event.kind == EventKind::Ttl;
                        if !declared.get(&key).is_some_and(|known| known.id() == id) {
                            continue;
                        }
                        let taker = event.principal.unwrap_or_default();
                        let then = Envelope {
                            rev: event.rev,
                            created_at: event.at,
                            ..d.envelope.clone()
                        };
                        let own = taker == d.envelope.author && was_owner(&then, &d.realm);
                        if expired || own {
                            declared.remove(&key);
                        } else {
                            found.taken.insert(id, taker);
                        }
                    }
                    _ => {}
                }
            }
        }
        found.in_force = declared.into_values().collect();
        found.in_force.sort_by_key(Typed::id);
        let kept: BTreeSet<u64> = found.in_force.iter().map(Typed::id).collect();
        found.taken.retain(|id, _| kept.contains(id));
        let foreign = |d: &&Typed<Dependency>| !written_by_owner(verifier, &d.envelope, &d.realm);
        let orphaned = found.in_force.iter().filter(foreign);
        found.orphaned = orphaned.map(Typed::id).collect();
        found.foreign = live.into_values().filter(|d| foreign(&d)).collect();
        found.foreign.retain(|d| !kept.contains(&d.id()));
        Ok(found)
    }
}

/// By key, the revision at which its revocation was published first.
async fn revocations(
    space: &(impl Space + ?Sized),
    space_name: &str,
    verifier: &Verifier,
) -> Result<BTreeMap<KeyId, u64>, VocabError> {
    let mut found = BTreeMap::new();
    let template = TrustPolicy::template_in(space_name);
    for tuple in scan_kind(space, &template, usize::MAX).await?.items {
        let Ok(policy) = verifier.read_trust_policy(&tuple.item.envelope) else {
            continue;
        };
        for revocation in policy.revoked {
            let first = found.entry(revocation.key_id).or_insert(tuple.envelope.rev);
            *first = tuple.envelope.rev.min(*first);
        }
    }
    Ok(found)
}

/// Merge records, sorted into those that count and those that do not.
///
/// A record counts if a merge actor of the realm it is about signed what its fields say,
/// whoever wrote the tuple. **The newest one decides**: if a realm has merged several
/// patches of one role for the same contract and target, the last of them is the one that
/// stands. A repaired expand patch, for instance, comes after the one it repairs.
#[derive(Debug, Default)]
pub struct Merges {
    /// Those that count, each statement once, in the order they were first published.
    /// Anybody may publish a valid statement again; that does not make it the newest.
    pub valid: Vec<Typed<MergeRecord>>,
    /// The others, with the reason.
    pub rejected: Vec<(Typed<MergeRecord>, VocabError)>,
}

impl Merges {
    /// Sorts records given in the order of a scan, which is that of publication.
    pub fn sift(verifier: &Verifier, records: Vec<Typed<MergeRecord>>) -> Self {
        let mut known = BTreeSet::<Digest>::new();
        let mut merges = Merges::default();
        for record in records {
            match record.verify(verifier) {
                Ok(v) if known.insert(v.digest().clone()) => merges.valid.push(record),
                Ok(_) => {}
                Err(e) => merges.rejected.push((record, e)),
            }
        }
        merges
    }

    /// The merge that stands for this kind of work in the realm, if there is one.
    pub fn newest(
        &self,
        realm: &str,
        role: TaskRole,
        contract: &str,
        target: &str,
    ) -> Option<&Typed<MergeRecord>> {
        self.valid.iter().rev().find(|m| {
            m.realm == realm && m.role == role && m.contract == contract && m.target == target
        })
    }
}
