//! Which tuples count. The hub's permissions know roles, not realms (see
//! [`crate::standard_rules`]), so whoever acts on a tuple has to ask who wrote or signed it.
//! Every actor that decides something by such tuples goes by the rules in this module, so
//! that all of them come to the same answer.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use mas_core::{Constraint, Envelope, EventKind, Space, Stored, Template};
use mas_trust::{Digest, PublicKey, Role, TaskRole, TrustError, TrustedKey, Verifier};

use crate::kinds::{
    Change, Dependency, FollowUp, FollowUpState, Job, MergeIntent, MergeRecord, Patch, Policy,
    Realm, Report, Task, Tests, Ticket, TicketState, TrustPolicy,
};
use crate::{job_number, roles, scan_kind, CommitId, GithubIssue, Kind, Typed, VocabError};

/// Events read at a time.
const EVENTS: usize = 1_000;

/// Teaches a verifier the trust policies found in the space, in whichever order they are
/// given: the newest that the root signed for the space comes into force, unless the verifier
/// knows a newer one. Give all there are, as the older ones tell since when a key counts.
///
/// Returns those that count for nothing, by their ids. Versions that are out of date are not
/// among them.
pub fn adopt(verifier: &mut Verifier, found: &[Typed<TrustPolicy>]) -> Vec<(u64, TrustError)> {
    let mut found: Vec<_> = found.iter().collect();
    found.sort_by_key(|p| p.version);
    let mut refused = Vec::new();
    for policy in found {
        match verifier.update(&policy.item.envelope, policy.observed()) {
            Err(TrustError::TrustPolicyRollback { current, offered }) if offered < current => {}
            Err(error) => refused.push((policy.id(), error)),
            Ok(()) => {}
        }
    }
    refused
}

/// A verifier for the space `space_id` that knows the trust policies found there, as by
/// [`adopt`]; `None` if `root` signed none of them for this space.
pub fn verifier_from(
    root: &PublicKey,
    space_id: &str,
    found: &[Typed<TrustPolicy>],
) -> Option<Verifier> {
    let signed =
        |p: &Typed<TrustPolicy>| Verifier::new(root.clone(), space_id, &p.item.envelope).ok();
    let mut verifier = found.iter().find_map(signed)?;
    adopt(&mut verifier, found);
    Some(verifier)
}

/// Whether the hub saw the tuple come from an owner who, by the trust policy, answered for
/// `realm` at the time.
///
/// For tuples that are not signed. There the owner's key stands for the owner: what is
/// written once it has expired or been revoked counts for nothing, just like a signature.
/// Nor does what was written before the key was published. The next key bears the same name
/// as the one it replaces, and must not vouch for what was done with that.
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
            && covers(verifier, k, envelope, realm)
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
                && covers(verifier, k, envelope, realm)
                && !is_revoked(verifier, envelope, k)
        })
}

/// Whether the key speaks for the realm, and was known already and had not expired when the
/// tuple was written.
fn covers(verifier: &Verifier, key: &TrustedKey, envelope: &Envelope, realm: &str) -> bool {
    key.realms.iter().any(|r| r == realm)
        && envelope.rev >= verifier.known_since(&key.key_id)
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

/// Whether anything follows from work on a task. One for a ticket has to be put out by the flow
/// rules or the merge actor of its realm, an owner's word is not enough; for others, see
/// [`in_charge`].
pub fn task_counts(verifier: &Verifier, task: &Typed<Task>) -> bool {
    let (envelope, realm) = (&task.envelope, &task.realm);
    match task.role.is_for_ticket() {
        true => envelope.role == roles::FLOW || written_by_merge_actor(verifier, envelope, realm),
        false => in_charge(verifier, envelope, realm),
    }
}

/// The newest policy for `realm` that an owner of it signed and that can be followed; `None` if
/// there is none. Read from the space called `space_name`.
pub async fn newest_policy(
    space: &(impl Space + ?Sized),
    space_name: &str,
    verifier: &Verifier,
    realm: &str,
) -> Result<Option<mas_trust::Policy>, VocabError> {
    let policies = Policy::template_in(space_name).realm(realm);
    let policies = scan_kind(space, &policies, usize::MAX).await?.items;
    let signed = policies.iter().filter_map(|p| p.verify(verifier).ok());
    let signed = signed.filter_map(|p| p.get::<mas_trust::Policy>().cloned());
    Ok(signed.max_by_key(|p| p.version))
}

/// Whether a ticket counts: the bridge, the flow rules or an owner of its realm wrote it.
///
/// The names of issues on GitHub are for the bridge to give. Any owner could write a ticket for
/// their own realm under the name of somebody else's issue, before that is a ticket itself. All an
/// owner can do with one of these is to withdraw it. The flow rules only write what counted before.
pub fn ticket_counts(verifier: &Verifier, ticket: &Typed<Ticket>) -> bool {
    [roles::BRIDGE, roles::FLOW].contains(&ticket.envelope.role.as_str())
        || written_by_owner(verifier, &ticket.envelope, &ticket.realm)
            && (GithubIssue::of_ticket(&ticket.ticket).is_none()
                || ticket.state == TicketState::Withdrawn)
}

/// Whether a job counts: only the flow rules write jobs.
pub fn job_counts(job: &Typed<Job>) -> bool {
    job.envelope.role == roles::FLOW
}

/// The ticket called `id`, whatever state it is in: of those that count, the newest for the realm
/// of its first job, as far as there is one among `jobs`.
///
/// By the hub's permissions any owner can put a ticket of their own realm in the place of any
/// other, and it must not take over the jobs. The flow rules put the right one back. For the same
/// reason one by the bridge or the flow rules comes before an owner's beside it: an owner who may
/// withdraw a ticket puts the new one in its place.
pub fn ticket_in_force<'a>(
    verifier: &Verifier,
    tickets: impl IntoIterator<Item = &'a Typed<Ticket>>,
    jobs: impl IntoIterator<Item = &'a Typed<Job>>,
    id: &str,
) -> Option<&'a Typed<Ticket>> {
    let jobs = jobs.into_iter().filter(|j| j.ticket == id && job_counts(j));
    let first = jobs.min_by_key(|j| job_number(&j.job));
    let of_id = tickets.into_iter().filter(|t| {
        t.ticket == id
            && ticket_counts(verifier, t)
            && first.map_or(true, |job| job.realm == t.realm)
    });
    of_id.max_by_key(|t| (t.envelope.role != roles::OWNER, t.id()))
}

/// Whether a follow-up counts: the flow rules wrote it, or the bridge that has filed it.
pub fn follow_up_counts(follow_up: &Typed<FollowUp>) -> bool {
    let role = follow_up.envelope.role.as_str();
    role == roles::FLOW || role == roles::BRIDGE && follow_up.state == FollowUpState::Filed
}

/// The tests that code for a job has to pass: the newest that the merge actor of the job's
/// realm has written for it. In a task or a patch, `contract` and `target` name ticket and job.
///
/// Nobody takes older ones away. If a job has gone back to writing tests, only some that are
/// newer than the job's tuple are what it waits for.
pub fn tests_in_force<'a>(
    verifier: &Verifier,
    tests: impl IntoIterator<Item = &'a Typed<Tests>>,
    realm: &str,
    ticket: &str,
    job: &str,
) -> Option<&'a Typed<Tests>> {
    let of_job = tests.into_iter().filter(|t| {
        (&*t.realm, &*t.ticket, &*t.job) == (realm, ticket, job)
            && written_by_merge_actor(verifier, &t.envelope, &t.realm)
    });
    of_job.max_by_key(|t| t.id())
}

/// The tasks that were consumed by the very step that wrote a tuple, by the space's history. That
/// a tuple merely names a task says nothing: anybody can write that.
///
/// Whether a task counts is another question, see [`task_counts`].
pub async fn consumed_tasks<T>(
    space: &(impl Space + ?Sized),
    written: &Typed<T>,
) -> Result<Vec<Typed<Task>>, VocabError> {
    let taken = in_same_step::<Task, T>(space, written, EventKind::Taken).await?;
    Ok(readable(taken))
}

/// The task that a report is about, if the report counts. It does if
///
/// - the step that wrote it consumed that task, and the flow rules or the merge actor of the
///   realm had put it out;
/// - it is by the person it names, and says truly whether that step offered a patch for the task;
/// - the realm accepts work from that person: an owner of the realm, or whoever its
///   [`newest_policy`] names in `patch_from`. Any agent may take any task, and must not be able
///   to answer questions or to have others work on what it likes. If there is no policy, only an
///   owner counts;
/// - it is the first in that step about this task. Several would multiply what an agent finds.
///
/// Otherwise it is to be taken away, nothing follows from it, and the task is put out again.
pub async fn answered_task(
    space: &(impl Space + ?Sized),
    verifier: &Verifier,
    report: &Typed<Report>,
) -> Result<Option<Typed<Task>>, VocabError> {
    if report.envelope.owner.as_ref() != Some(&report.author) {
        return Ok(None);
    }
    let mut tasks = consumed_tasks(space, report).await?.into_iter();
    let task = tasks.find(|t| t.key() == report.task && task_counts(verifier, t));
    let Some(task) = task else {
        return Ok(None);
    };
    let patches = in_same_step::<Patch, _>(space, report, EventKind::Out).await?;
    let offers = |p: &Stored| p.tuple.get_str("task") == Some(&report.task);
    let reports = in_same_step::<Report, _>(space, report, EventKind::Out).await?;
    let same = readable::<Report>(reports).into_iter();
    let first = same.filter(|r| r.task == report.task).map(|r| r.id()).min();
    let counts = patches.iter().any(offers) == report.offers && first == Some(report.id());
    let counts = counts && is_accepted_from(space, verifier, report, &task.realm).await?;
    Ok(counts.then_some(task))
}

/// Whether the realm accepts work from the person whose agent wrote the report.
async fn is_accepted_from(
    space: &(impl Space + ?Sized),
    verifier: &Verifier,
    report: &Typed<Report>,
    realm: &str,
) -> Result<bool, VocabError> {
    let (author, envelope) = (&report.author, &report.envelope);
    let mut owners = verifier.trust_policy().keys.iter().filter(|k| {
        k.role == Role::Owner && k.subject == *author && covers(verifier, k, envelope, realm)
    });
    if owners.any(|k| !is_revoked(verifier, envelope, k)) {
        return Ok(true);
    }
    let policy = newest_policy(space, &report.space, verifier, realm).await?;
    Ok(policy.is_some_and(|p| p.patch_from.contains(author)))
}

/// What happened to tuples of kind `K` in the step that wrote a tuple.
async fn in_same_step<K: Kind, T>(
    space: &(impl Space + ?Sized),
    written: &Typed<T>,
    what: EventKind,
) -> Result<Vec<Stored>, VocabError> {
    let (template, rev) = (Template::new(&written.space, K::KIND), written.envelope.rev);
    // One step is one revision, and these are never split, so this gets all of it.
    let batch = space
        .events(&template, rev.saturating_sub(1), 1, Duration::ZERO)
        .await?;
    let events = batch.events.into_iter();
    let events = events.filter(|e| e.rev == rev && e.kind == what);
    Ok(events.map(|e| e.tuple).collect())
}

fn readable<T: Kind>(tuples: Vec<Stored>) -> Vec<Typed<T>> {
    let tuples = tuples.into_iter();
    tuples.filter_map(|t| t.try_into().ok()).collect()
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
/// who declares the dependency takes it over, and can then withdraw it.
///
/// So a declaration counts if it was made before the revocation was published. A withdrawal
/// does not, if it was made when the key was not to be trusted any more: it would free the
/// removal of what the realm still uses. In doubt, the dependency is in force.
#[derive(Debug, Default)]
pub struct Dependencies {
    /// Those in force, whether or not the tuple is still there, in the order they were
    /// declared.
    pub in_force: Vec<Typed<Dependency>>,
    /// By the id of a dependency in force: the revision since which the realm has depended on
    /// the contract without a break, whoever has declared it again in between.
    pub since: BTreeMap<u64, u64>,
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
        // Whether the author passed for an owner when the envelope was stamped.
        let was_owner = |envelope: &Envelope, realm: &str| {
            owners_keys(verifier, envelope, realm).any(|key| {
                let revoked = verifier.revoked_since(&key.key_id);
                !is_revoked(verifier, envelope, key) || revoked.map_or(true, |r| envelope.rev < r)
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
                            let before = declared.insert(key, d.clone());
                            let before = before.and_then(|b| found.since.remove(&b.id()));
                            let since = before.unwrap_or(d.envelope.rev);
                            found.since.insert(id, since);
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
                        let own = taker == d.envelope.author
                            && written_by_owner(verifier, &then, &d.realm);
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
        found.since.retain(|id, _| kept.contains(id));
        found.taken.retain(|id, _| kept.contains(id));
        let foreign = |d: &&Typed<Dependency>| !written_by_owner(verifier, &d.envelope, &d.realm);
        let orphaned = found.in_force.iter().filter(foreign);
        found.orphaned = orphaned.map(Typed::id).collect();
        found.foreign = live.into_values().filter(|d| foreign(&d)).collect();
        found.foreign.retain(|d| !kept.contains(&d.id()));
        Ok(found)
    }
}

/// A merge that a realm's merge actor has announced and not called off.
#[derive(Debug, Clone, PartialEq)]
pub struct Announced {
    /// The tuple by which it did so.
    pub first: Typed<MergeIntent>,
    /// The latest one that says the same, if the first was put back since. It need not be
    /// there either.
    pub intent: Typed<MergeIntent>,
    /// Whether that one is there.
    pub is_there: bool,
}

/// Since when the merge of a candidate into a realm has been decided on, by the first tuples
/// of what was [`Announced`]. The merge record can be much later than that: it is made again
/// if the key that signed it is revoked.
pub fn decided_at<'a>(
    first: impl IntoIterator<Item = &'a Typed<MergeIntent>>,
    realm: &str,
    candidate: &CommitId,
) -> Option<u64> {
    let of_it = first.into_iter();
    let of_it = of_it.filter(|i| i.realm == realm && i.candidate == *candidate);
    of_it.map(|i| i.envelope.rev).min()
}

impl Announced {
    /// Reads the history of the merge intents for one realm, or for all.
    ///
    /// The hub lets every merge actor take every intent, so that one is gone does not say
    /// that the merge was called off: only a merge actor of the realm can do that. An intent
    /// made with a key that is revoked by now counts, as somebody has to look whether the
    /// merge is in the branch.
    pub async fn read(
        space: &(impl Space + ?Sized),
        space_name: &str,
        verifier: &Verifier,
        realm: Option<&str>,
    ) -> Result<Vec<Self>, VocabError> {
        let which = realm.map_or(Constraint::Exists, Constraint::from);
        let template = MergeIntent::template_in(space_name).realm(which);
        let ever = verifier.without_revocations();
        let mut found = Vec::<Announced>::new();
        let mut since = 0;
        loop {
            let batch = space
                .events(&template, since, EVENTS, Duration::ZERO)
                .await?;
            if batch.events.is_empty() {
                return Ok(found);
            }
            since = batch.next_rev;
            for event in batch.events {
                let Ok(intent) = Typed::<MergeIntent>::try_from(event.tuple) else {
                    continue;
                };
                match event.kind {
                    EventKind::Out
                        if written_by_merge_actor(&ever, &intent.envelope, &intent.realm) =>
                    {
                        // It may have been put back.
                        let same = |a: &Announced| !a.is_there && a.intent.item == intent.item;
                        let first = found.iter().find(|a| same(a)).map(|a| a.first.clone());
                        found.retain(|a| !same(a));
                        found.push(Announced {
                            first: first.unwrap_or_else(|| intent.clone()),
                            intent,
                            is_there: true,
                        });
                    }
                    EventKind::Taken => {
                        let then = Envelope {
                            rev: event.rev,
                            created_at: event.at,
                            ..intent.envelope.clone()
                        };
                        let own = event.principal.as_ref() == Some(&intent.envelope.author)
                            && written_by_merge_actor(verifier, &then, &intent.realm);
                        let known = |a: &Announced| a.intent.id() == intent.id();
                        if own {
                            found.retain(|a| !known(a));
                        } else if let Some(a) = found.iter_mut().find(|a| known(a)) {
                            a.is_there = false;
                        }
                    }
                    _ => {}
                }
            }
        }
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
