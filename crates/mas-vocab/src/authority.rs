//! Which tuples count. The hub's permissions know roles, not realms (see
//! [`crate::standard_rules`]), so whoever acts on a tuple has to ask who wrote or signed it.
//! Every actor that decides something by such tuples goes by the rules in this module, so
//! that all of them come to the same answer.

use std::collections::BTreeSet;

use mas_core::Envelope;
use mas_trust::{Digest, Role, TaskRole, TrustedKey, Verifier};

use crate::kinds::{Change, MergeRecord, Realm};
use crate::{roles, Typed, VocabError};

/// Whether the hub saw the tuple come from an owner who, by the trust policy, answered for
/// `realm` at the time.
///
/// For tuples that are not signed. There the owner's key stands for the owner: what is
/// written once it has expired or been revoked counts for nothing, just like a signature.
pub fn written_by_owner(verifier: &Verifier, envelope: &Envelope, realm: &str) -> bool {
    envelope.role == roles::OWNER
        && has_standing(verifier, envelope, realm, |k| {
            k.role == Role::Owner && envelope.owner.as_ref() == Some(&k.subject)
        })
}

/// Whether the hub saw the tuple come from the merge actor that, by the trust policy,
/// answered for `realm` at the time. Its principal is named like the subject of its key.
/// Otherwise like [`written_by_owner`].
pub fn written_by_merge_actor(verifier: &Verifier, envelope: &Envelope, realm: &str) -> bool {
    envelope.role == roles::MERGE_ACTOR
        && has_standing(verifier, envelope, realm, |k| {
            k.role == Role::MergeActor && envelope.author == k.subject
        })
}

fn has_standing(
    verifier: &Verifier,
    envelope: &Envelope,
    realm: &str,
    is_writers: impl Fn(&TrustedKey) -> bool,
) -> bool {
    let trust = verifier.trust_policy();
    trust.keys.iter().any(|k| {
        is_writers(k)
            && k.realms.iter().any(|r| r == realm)
            && k.not_after
                .map_or(true, |t| envelope.created_at.0 <= t.timestamp_millis())
            && !trust
                .revoked
                .iter()
                .any(|r| r.key_id == k.key_id && envelope.rev >= r.distrust_from_rev)
    })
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
