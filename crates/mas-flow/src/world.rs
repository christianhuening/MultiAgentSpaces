//! What the rules and the status function read, and the questions both ask of it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use mas_core::{Constraint, EventKind, Guard, MetaKey, Range, Space, Step, Stored, Template};
use mas_trust::{TaskRole, Verifier};
use mas_vocab::kinds::{
    Change, Dependency, IssueState, Job, MergeIntent, MergeRecord, Obligation, ObligationState,
    Patch, Problem, Question, Realm, Rejection, Task, Ticket, TrustPolicy,
};
use mas_vocab::{
    adopt, check_change, in_charge, is_passing, job_counts, roles, scan_kind, ticket_counts,
    written_by_merge_actor, written_by_owner, Announced, Dependencies, Kind, Merges, TemplateOf,
    Typed, VocabError,
};
use serde::Serialize;
use tracing::debug;

/// Events read at a time when looking for one that counts.
const EVENTS: usize = 100;

/// A tuple of a kind the rules depend on that does not follow the vocabulary. It is
/// ignored, except that it can hold back the removal: see [`Blocker::Unreadable`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unreadable {
    /// The tuple's kind.
    pub kind: String,
    /// The tuple's id.
    pub id: u64,
    /// The contract it names, if any.
    pub contract: Option<String>,
    /// What is wrong with it.
    pub error: String,
}

/// A tuple that counts for nothing because nobody entitled to it vouches for what it says:
///
/// - a merge record or evidence that no key trusted to speak for the realm has signed as it
///   stands, or whose key was revoked since;
/// - a change that was not proposed by an owner of a realm that provides the contract;
/// - an obligation marked as waived: there is no statement by which its owner could sign that;
/// - a realm that somebody other than its owner declared;
/// - a dependency, obligation or task that neither the realm's owner nor, for the latter two,
///   the flow rules or the realm's merge actor wrote.
///
/// Listed too, although it stays in force: a dependency that somebody other than its owner
/// took away, or whose owner's key has been revoked since.
///
/// The hub's permissions know roles, not realms, so an owner or merge actor of any realm may
/// have written it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unverified {
    /// The tuple's kind.
    pub kind: String,
    /// The tuple's id.
    pub id: u64,
    /// Name of the principal that wrote it.
    pub author: String,
    /// The realm it claims to be about.
    pub realm: String,
    /// The contract it claims to be about.
    pub contract: String,
    /// Why it was not believed.
    pub error: String,
}

impl Unverified {
    pub(crate) fn new<T: Kind>(
        t: &Typed<T>,
        realm: &str,
        contract: &str,
        error: impl ToString,
    ) -> Self {
        Unverified {
            kind: T::KIND.into(),
            id: t.id(),
            author: t.envelope.author.clone(),
            realm: realm.into(),
            contract: contract.into(),
            error: error.to_string(),
        }
    }
}

/// Something that keeps the removal gate shut: a guard of the gate's step that does not
/// hold, or a condition under which that step is not issued at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Blocker {
    /// The change is not breaking: there is no old behaviour to remove.
    NotBreaking,
    /// The removal belonging to the earlier change to this version has not merged. The
    /// changes of a contract are rolled out one after the other.
    EarlierRemoval(String),
    /// `read(merge-record{provider, expand})`: no valid merge record says that the provider's
    /// expand patch has merged.
    ExpandNotMerged,
    /// These realms declared a dependency and have no obligation for this change yet: the
    /// fan-out has not got to them, or they still work on an earlier change or on another
    /// contract of the provider.
    FanOutIncomplete(Vec<String>),
    /// No realm depends on the contract or has adapted to this change. Its consumers' tests
    /// are what proves a removal, so nothing could prove this one, and the merge actor would
    /// never take a patch for it.
    NoConsumers,
    /// Tuples that do not follow the vocabulary: dependencies and obligations on the
    /// contract, since nobody knows whose they are, and whatever matches a guard of the
    /// gate, such as an open question or problem. Somebody has to withdraw them.
    Unreadable {
        /// Their kind.
        kind: String,
        /// Their ids.
        ids: Vec<u64>,
    },
    /// `absent(obligation{open, stalled, waived, exhausted})`: nothing proves that these
    /// realms have adapted.
    Obligations(Vec<(String, ObligationState)>),
    /// These realms are proven, but no valid merge records that say by which commit have
    /// been seen. The removal is verified against those commits.
    MergeNotRecorded(Vec<String>),
    /// `absent(question{contract, open})`: the loci of the open questions.
    OpenQuestions(Vec<String>),
    /// `absent(problem{open})`: the keys of the open problems, about any contract. That another
    /// one has no consumer is not among them, nor is any about a ticket.
    OpenProblems(Vec<String>),
}

impl fmt::Display for Blocker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Blocker::NotBreaking => f.write_str("the change is not breaking"),
            Blocker::EarlierRemoval(version) => write!(
                f,
                "the removal of the earlier change to {version} has not merged"
            ),
            Blocker::ExpandNotMerged => f.write_str("the expand patch has not merged"),
            Blocker::FanOutIncomplete(realms) => {
                write!(f, "no obligation yet for {}", realms.join(", "))
            }
            Blocker::NoConsumers => {
                f.write_str("no realm depends on the contract, so no tests could prove the removal")
            }
            Blocker::Unreadable { kind, ids } => {
                let ids: Vec<_> = ids.iter().map(u64::to_string).collect();
                write!(f, "unreadable {kind} tuple {}", ids.join(", "))
            }
            Blocker::Obligations(list) => {
                let list: Vec<_> = list.iter().map(|(r, s)| format!("{r} is {s}")).collect();
                write!(f, "obligation of {}", list.join(", "))
            }
            Blocker::MergeNotRecorded(realms) => {
                write!(f, "no merge record of {}", realms.join(", "))
            }
            Blocker::OpenQuestions(loci) => write!(f, "open question on {}", loci.join(", ")),
            Blocker::OpenProblems(keys) => write!(f, "open problem {}", keys.join(", ")),
        }
    }
}

/// Where a consumer stands with regard to one change.
pub(crate) enum Duty<'a> {
    /// It has an obligation for this change.
    Assigned,
    /// It has none.
    Missing,
    /// It has settled an earlier change; that obligation makes way for the next.
    Settled(&'a Typed<Obligation>),
    /// It has not settled an earlier change, has gone on to a later one, or its obligation
    /// names an unknown version.
    Busy,
}

/// The tuples the rules depend on, for one contract or for all.
///
/// Every kind is read at its own revision. The order matters: dependencies come before
/// obligations, so that an obligation seen here is there for good, and everything is read
/// before the steps that build on it.
pub(crate) struct World {
    pub space: String,
    /// Revision of the first scan; nothing that happens later is missed by watching from
    /// here.
    pub rev: u64,
    /// Under the newest trust policy there was.
    pub verifier: Verifier,
    /// As their owners declared them.
    pub realms: Vec<Typed<Realm>>,
    /// Those that count, in the order they were proposed.
    pub changes: Vec<Typed<Change>>,
    pub merges: Merges,
    /// Id of the last merge record seen, valid or not.
    pub last_merge: u64,
    /// By the merge actors of the realms they are about, whatever has become of their keys.
    /// Only read if there are merge records that do not count.
    intents: Vec<Typed<MergeIntent>>,
    /// Changes and merge records that do not count, and waivers.
    pub unverified: Vec<Unverified>,
    pub dependencies: Dependencies,
    /// Those written by somebody in charge of the realm.
    pub obligations: Vec<Typed<Obligation>>,
    /// The others. They count for nothing, but can be in the way.
    pub foreign_obligations: Vec<Typed<Obligation>>,
    /// Id of the last obligation seen, readable or not.
    last_obligation: u64,
    /// Whoever wrote them. Includes dead-lettered ones.
    pub tasks: Vec<Typed<Task>>,
    /// Id of the last task seen, readable or not.
    pub last_task: u64,
    /// Undecided, whoever wrote them. Includes dead-lettered ones until the merge actor has
    /// turned them down or merged them after all. They cannot be taken, so they stay in the
    /// space after that.
    pub patches: Vec<Typed<Patch>>,
    /// Id of the last patch seen, readable or not.
    pub last_patch: u64,
    /// Open ones.
    pub questions: Vec<Typed<Question>>,
    /// Open ones, about any contract.
    pub problems: Vec<Typed<Problem>>,
    last_problem: u64,
    /// The tickets that open problems are about, by their ids. Never a name that is a contract's.
    tickets: BTreeSet<String>,
    pub unreadable: Vec<Unreadable>,
    /// The same tuples in full.
    malformed: Vec<Stored>,
}

pub(crate) struct Scanner<'a, S: ?Sized> {
    pub space: &'a S,
    pub rev: Option<u64>,
    pub unreadable: Vec<Unreadable>,
    pub malformed: Vec<Stored>,
}

impl<S: Space + ?Sized> Scanner<'_, S> {
    pub async fn all<T: Kind>(&mut self, t: TemplateOf<T>) -> Result<Vec<Typed<T>>, VocabError> {
        let found = scan_kind(self.space, &t, usize::MAX).await?;
        self.rev.get_or_insert(found.rev);
        for m in found.malformed {
            self.unreadable.push(Unreadable {
                kind: T::KIND.into(),
                id: m.stored.id(),
                contract: m.stored.tuple.get_str("contract").map(str::to_owned),
                error: m.error.to_string(),
            });
            self.malformed.push(m.stored);
        }
        Ok(found.items)
    }

    /// The highest id among these tuples and the unreadable ones of their kind.
    pub fn last<T: Kind>(&self, items: &[Typed<T>]) -> u64 {
        let malformed = self.malformed.iter().filter(|m| m.tuple.kind == T::KIND);
        let ids = items.iter().map(Typed::id).chain(malformed.map(Stored::id));
        ids.max().unwrap_or(0)
    }

    /// Drops the unreadable tuples of a kind unless `keep` holds for the contract they name.
    fn forget<T: Kind>(&mut self, keep: impl Fn(Option<&str>) -> bool) {
        self.unreadable
            .retain(|u| u.kind != T::KIND || keep(u.contract.as_deref()));
        self.malformed
            .retain(|m| m.tuple.kind != T::KIND || keep(m.tuple.get_str("contract")));
    }
}

fn is_for(obligation: &Obligation, change: &Change) -> bool {
    (&obligation.contract, &obligation.target) == (&change.contract, &change.to)
}

/// Slug of the problem that nobody uses a contract, up to the version.
pub const NO_CONSUMER: &str = "no-consumer/";

/// The contract or ticket that the key of a problem names.
fn subject(key: &str) -> Option<&str> {
    key.split_once('/').map(|(name, _)| name)
}

/// Matches tuples created after the one with this id.
pub(crate) fn after(id: u64) -> Constraint {
    Constraint::Range(Range {
        min: Some(i64::try_from(id).unwrap_or(i64::MAX).saturating_add(1)),
        max: None,
    })
}

/// The last tuple of its kind written after revision `since` that `counts`.
pub(crate) async fn last_out<T: Kind>(
    space: &(impl Space + ?Sized),
    template: &Template,
    mut since: u64,
    counts: impl Fn(&Typed<T>) -> bool,
) -> Result<Option<Typed<T>>, VocabError> {
    let mut last = None;
    loop {
        let batch = space
            .events(template, since, EVENTS, Duration::ZERO)
            .await?;
        if batch.events.is_empty() {
            return Ok(last);
        }
        since = batch.next_rev;
        let outs = batch.events.into_iter();
        let outs = outs.filter(|event| event.kind == EventKind::Out);
        let outs = outs.filter_map(|event| Typed::try_from(event.tuple).ok());
        last = outs.filter(|t| counts(t)).last().or(last);
    }
}

/// How many tuples of a kind that `count` were written after revision `since`.
pub(crate) async fn times_out<T: Kind>(
    space: &(impl Space + ?Sized),
    template: &Template,
    mut since: u64,
    counts: impl Fn(&Typed<T>) -> bool,
) -> Result<usize, VocabError> {
    let mut times = 0;
    loop {
        let batch = space
            .events(template, since, EVENTS, Duration::ZERO)
            .await?;
        if batch.events.is_empty() {
            return Ok(times);
        }
        since = batch.next_rev;
        let outs = batch.events.into_iter();
        let outs = outs.filter(|event| event.kind == EventKind::Out);
        let outs = outs.filter_map(|event| Typed::try_from(event.tuple).ok());
        times += outs.filter(|t| counts(t)).count();
    }
}

/// The name of whoever took this tuple out of the space, or consumed it.
pub(crate) async fn taken_by<T: Kind>(
    space: &(impl Space + ?Sized),
    tuple: &Typed<T>,
) -> Result<Option<String>, VocabError> {
    let (this, mut since) = (tuple.this(), tuple.envelope.rev);
    loop {
        let batch = space.events(&this, since, EVENTS, Duration::ZERO).await?;
        if batch.events.is_empty() {
            return Ok(None);
        }
        since = batch.next_rev;
        let mut events = batch.events.into_iter();
        if let Some(event) = events.find(|e| e.kind == EventKind::Taken) {
            return Ok(event.principal);
        }
    }
}

impl World {
    /// Reads the space, after teaching `verifier` the newest trust policy in it that the
    /// root signed.
    pub async fn read(
        space: &(impl Space + ?Sized),
        name: &str,
        contract: Option<&str>,
        verifier: &Mutex<Verifier>,
    ) -> Result<World, VocabError> {
        let which = || contract.map_or(Constraint::Exists, Constraint::from);
        let mut scan = Scanner {
            space,
            rev: None,
            unreadable: Vec::new(),
            malformed: Vec::new(),
        };
        // First, so that a policy published later is an event after `rev`.
        let policies = scan.all(TrustPolicy::template_in(name)).await?;
        let verifier = {
            // An update takes effect completely or not at all.
            let mut verifier = verifier.lock().unwrap_or_else(PoisonError::into_inner);
            for (id, error) in adopt(&mut verifier, &policies) {
                debug!(id, %error, "ignored a trust policy");
            }
            verifier.clone()
        };
        let mut realms = scan.all(Realm::template_in(name)).await?;
        let mut unverified = Vec::new();
        realms.retain(|r| {
            let genuine = written_by_owner(&verifier, &r.envelope, &r.realm);
            let provides = || {
                r.provides
                    .iter()
                    .find(|c| contract.map_or(true, |of| *c == of))
            };
            if let Some(contract) = provides().filter(|_| !genuine) {
                let why = "not declared by an owner of the realm";
                unverified.push(Unverified::new(r, &r.realm, contract, why));
            }
            genuine
        });
        let mut changes = scan
            .all(Change::template_in(name).contract(which()))
            .await?;
        changes.retain(|c| match check_change(&verifier, c, &realms) {
            Ok(()) => true,
            Err(why) => {
                unverified.push(Unverified::new(c, &c.realm, &c.contract, why));
                false
            }
        });
        // One that names no contract would go unnoticed if only this one's were asked for.
        let mut merges = scan.all(MergeRecord::template_in(name)).await?;
        let last_merge = scan.last(&merges);
        merges.retain(|m| contract.map_or(true, |c| m.contract == c));
        scan.forget::<MergeRecord>(|of| of.is_none() || contract.is_none() || of == contract);
        let merges = Merges::sift(&verifier, merges);
        unverified.extend(
            merges
                .rejected
                .iter()
                .map(|(m, e)| Unverified::new(m, &m.realm, &m.contract, e)),
        );
        let mut intents = Vec::new();
        if !merges.rejected.is_empty() {
            let announced = Announced::read(space, name, &verifier, None).await?;
            intents = announced.into_iter().map(|a| a.intent).collect();
        }
        // Unreadable ones can only be found among those that are there.
        scan.all(Dependency::template_in(name).contract(which()))
            .await?;
        let dependencies = Dependencies::read(space, name, &verifier, contract).await?;
        unverified.extend(dependencies.foreign.iter().map(|d| {
            let why = "not declared by an owner of the realm";
            Unverified::new(d, &d.realm, &d.contract, why)
        }));
        unverified.extend(dependencies.in_force.iter().filter_map(|d| {
            let taker = dependencies.taken.get(&d.id())?;
            let why = format!(
                "taken away by {taker}, who did not declare it or does not speak for the realm any \
                 more; it stays in force until its owner declares and withdraws it"
            );
            Some(Unverified::new(d, &d.realm, &d.contract, why))
        }));
        let orphaned = dependencies.in_force.iter();
        let orphaned = orphaned.filter(|d| dependencies.orphaned.contains(&d.id()));
        unverified.extend(orphaned.map(|d| {
            let why = "the key of the owner who declared it is revoked; it stays in force until \
                       a present owner of the realm declares or withdraws it, with mas apply";
            Unverified::new(d, &d.realm, &d.contract, why)
        }));
        let obligations = scan
            .all(Obligation::template_in(name).contract(which()))
            .await?;
        let last_obligation = scan.last(&obligations);
        let (obligations, foreign_obligations): (Vec<_>, Vec<_>) = obligations
            .into_iter()
            .partition(|o| in_charge(&verifier, &o.envelope, &o.realm));
        unverified.extend(foreign_obligations.iter().map(|o| {
            let why = "written by nobody in charge of the realm";
            Unverified::new(o, &o.realm, &o.contract, why)
        }));
        unverified.extend(
            obligations
                .iter()
                .filter(|o| o.state == ObligationState::Waived)
                .map(|o| {
                    let why = "nothing signed by the realm's owner says that it was waived";
                    Unverified::new(o, &o.realm, &o.contract, why)
                }),
        );
        let tasks = Task::template_in(name)
            .contract(which())
            .meta(MetaKey::Dead, Constraint::Exists);
        let tasks = scan.all(tasks).await?;
        let last_task = scan.last(&tasks);
        unverified.extend(
            tasks
                .iter()
                .filter(|t| !in_charge(&verifier, &t.envelope, &t.realm))
                .map(|t| {
                    let why = "written by nobody in charge of the realm";
                    Unverified::new(t, &t.realm, &t.contract, why)
                }),
        );
        let patches = Patch::template_in(name)
            .contract(which())
            .meta(MetaKey::Dead, Constraint::Exists);
        let mut patches = scan.all(patches).await?;
        let last_patch = scan.last(&patches);
        if patches.iter().any(|p| p.envelope.dead) {
            let rejections = scan.all(Rejection::template_in(name)).await?;
            let turned_down = |p: &Typed<Patch>| {
                rejections.iter().any(|r| {
                    (r.patch, &r.realm) == (p.id(), &p.realm)
                        && written_by_merge_actor(&verifier, &r.envelope, &r.realm)
                })
            };
            let merged = |p: &Typed<Patch>| {
                let last = merges.newest(&p.realm, p.role, &p.contract, &p.target);
                last.is_some_and(|m| m.id() > p.id())
            };
            patches.retain(|p| !p.envelope.dead || !(turned_down(p) || merged(p)));
            scan.forget::<Rejection>(|_| false);
        }
        let questions = Question::template_in(name)
            .contract(which())
            .state(IssueState::Open);
        let questions = scan.all(questions).await?;
        let problems = scan
            .all(Problem::template_in(name).state(IssueState::Open))
            .await?;
        let last_problem = scan.last(&problems);

        // By the key of a problem alone, a ticket is no different from a contract. Anybody who may
        // write a ticket could name it like a contract, and that contract's problems would hold
        // nothing up any more: so a name that anything says to be a contract's is one.
        let mut contracts: BTreeSet<&str> = contract.into_iter().collect();
        contracts.extend(realms.iter().flat_map(|r| &r.provides).map(String::as_str));
        contracts.extend(changes.iter().map(|c| c.contract.as_str()));
        contracts.extend(obligations.iter().map(|o| o.contract.as_str()));
        let used = dependencies.in_force.iter();
        contracts.extend(used.map(|d| d.contract.as_str()));
        let unreadable = scan.malformed.iter();
        let unreadable = unreadable.filter(|m| m.tuple.kind == Problem::KIND);
        let keys = problems.iter().map(|p| p.key.as_str());
        let keys = keys.chain(unreadable.filter_map(|m| m.tuple.get_str("key")));
        let mut tickets: BTreeSet<_> = keys.filter_map(subject).map(str::to_owned).collect();
        tickets.retain(|name| !contracts.contains(name.as_str()));
        if !tickets.is_empty() {
            let there = scan_kind(space, &Ticket::template_in(name), usize::MAX).await?;
            let there = there.items.into_iter();
            let there = there.filter(|t| ticket_counts(&verifier, t));
            let mut known: BTreeSet<_> = there.map(|t| t.item.ticket).collect();
            // Somebody may have taken the ticket.
            let jobs = scan_kind(space, &Job::template_in(name), usize::MAX).await?;
            let jobs = jobs.items.into_iter().filter(job_counts);
            known.extend(jobs.map(|j| j.item.ticket));
            tickets.retain(|name| known.contains(name));
        }
        Ok(World {
            space: name.to_owned(),
            rev: scan.rev.unwrap_or(0),
            verifier,
            realms,
            changes,
            merges,
            last_merge,
            intents,
            unverified,
            dependencies,
            obligations,
            foreign_obligations,
            last_obligation,
            tasks,
            last_task,
            patches,
            last_patch,
            questions,
            problems,
            last_problem,
            tickets,
            unreadable: scan.unreadable,
            malformed: scan.malformed,
        })
    }

    pub fn realm(&self, name: &str) -> Option<&Realm> {
        self.realms
            .iter()
            .find(|r| r.realm == name)
            .map(|r| &r.item)
    }

    /// The newest merge of this kind of work into the realm that counts.
    pub fn merged(
        &self,
        realm: &str,
        role: TaskRole,
        contract: &str,
        target: &str,
    ) -> Option<&Typed<MergeRecord>> {
        self.merges.newest(realm, role, contract, target)
    }

    /// The last merge into the realm, whatever it was for.
    pub fn last_merge_into(&self, realm: &str) -> Option<&Typed<MergeRecord>> {
        self.merges.valid.iter().rev().find(|m| m.realm == realm)
    }

    pub fn provider_merge(&self, change: &Change, role: TaskRole) -> Option<&Typed<MergeRecord>> {
        self.merged(&change.realm, role, &change.contract, &change.to)
    }

    pub fn consumers<'a>(
        &'a self,
        contract: &'a str,
    ) -> impl Iterator<Item = &'a Typed<Dependency>> {
        self.dependencies
            .in_force
            .iter()
            .filter(move |d| d.contract == contract)
    }

    /// The revision at which the removal for a change was first on record, if it is. A merge
    /// recorded again, because the key that signed it was revoked, was there all the time.
    fn removed_at(&self, change: &Change) -> Option<u64> {
        let role = TaskRole::Contract;
        let stands = self.provider_merge(change, role)?;
        let mut before = self.merged_before(&change.realm, role, &change.contract, &change.to);
        let earlier = before.find(|m| m.candidate == stands.candidate);
        Some(earlier.map_or(stands.envelope.rev, |m| {
            m.envelope.rev.min(stands.envelope.rev)
        }))
    }

    /// Whether the realm has come to depend on the contract only after the removal for a change
    /// had merged. It never had the old behaviour, or had withdrawn while that was there, and
    /// has no part in the change. If it uses the old all the same, the next change finds that
    /// out: its tests fail then with the patch and without.
    pub fn came_after(&self, change: &Change, dependency: &Typed<Dependency>) -> bool {
        // Its owner may have declared it again since, without having withdrawn it.
        let since = self.dependencies.since.get(&dependency.id());
        let since = since.copied().unwrap_or(dependency.envelope.rev);
        self.removed_at(change)
            .is_some_and(|removed| since > removed)
    }

    /// Whether the realm of an obligation still has to do with the change that it is about: its
    /// owner has not withdrawn the dependency, nor declared it only after the change was
    /// finished.
    pub fn still_concerns(&self, obligation: &Obligation) -> bool {
        let mut own = self.consumers(&obligation.contract);
        let own = own.find(|d| d.realm == obligation.realm);
        own.is_some_and(|d| {
            let mut changes = self.changes.iter();
            let change = changes.find(|c| is_for(obligation, c));
            !change.is_some_and(|c| self.came_after(c, d))
        })
    }

    /// Whether the tuple of a dependency in force is still there.
    pub fn is_there(&self, dependency: &Typed<Dependency>) -> bool {
        !self.dependencies.taken.contains_key(&dependency.id())
    }

    pub fn obligation(&self, contract: &str, realm: &str) -> Option<&Typed<Obligation>> {
        self.obligations
            .iter()
            .find(|o| o.contract == contract && o.realm == realm)
    }

    /// Matches declarations by a realm, or by any, that these scans missed.
    pub fn newer_dependency(&self, contract: &str, realm: Option<&str>) -> Template {
        Dependency::template_in(&self.space)
            .contract(contract)
            .realm(realm.map_or(Constraint::Exists, Constraint::from))
            .meta(MetaKey::Id, after(self.dependencies.last))
            .into()
    }

    /// Matches obligations of a realm these scans missed.
    pub fn newer_obligation(&self, contract: &str, realm: &str) -> Template {
        Obligation::template_in(&self.space)
            .contract(contract)
            .realm(realm)
            .meta(MetaKey::Id, after(self.last_obligation))
            .into()
    }

    /// Matches unproven obligations of the realm towards other contracts of the provider that
    /// these scans missed.
    pub fn newer_work(&self, change: &Change, realm: &str) -> Template {
        let provider = self.realm(&change.realm);
        let others = provider.into_iter().flat_map(|r| &r.provides);
        let others = others.filter(|c| **c != change.contract);
        Obligation::template_in(&self.space)
            .contract(Constraint::In(others.map(|c| c.as_str().into()).collect()))
            .realm(realm)
            .state(ObligationState::BLOCKING)
            .meta(MetaKey::Id, after(self.last_obligation))
            .into()
    }

    /// The last obligation somebody in charge wrote for a realm that has none now. Those in
    /// charge replace it in one step, so then somebody else took it.
    pub async fn former_obligation(
        &self,
        space: &(impl Space + ?Sized),
        contract: &str,
        realm: &str,
    ) -> Result<Option<Typed<Obligation>>, VocabError> {
        let template = Obligation::template_in(&self.space)
            .contract(contract)
            .realm(realm);
        self.last_out(space, &template, realm, 0).await
    }

    /// The last tuple of its kind that somebody in charge of the realm wrote after `since`.
    async fn last_out<T: Kind>(
        &self,
        space: &(impl Space + ?Sized),
        template: &Template,
        realm: &str,
        since: u64,
    ) -> Result<Option<Typed<T>>, VocabError> {
        let counts = |t: &Typed<T>| in_charge(&self.verifier, &t.envelope, realm);
        last_out(space, template, since, counts).await
    }

    /// Whether a change comes before another version of the contract.
    pub fn is_before(&self, change: &Change, version: &str) -> bool {
        let of = |v| self.position(&change.contract, v);
        matches!((of(&change.to), of(version)), (Some(a), Some(b)) if a < b)
    }

    /// Position of a version in the contract's chain of changes. A change can only be
    /// proposed from the head of the lineage, so the order of creation is the order of the
    /// chain.
    fn position(&self, contract: &str, version: &str) -> Option<usize> {
        self.changes
            .iter()
            .filter(|c| c.contract == contract)
            .position(|c| c.to == version)
    }

    /// The first earlier change of the contract whose old behaviour is still to be
    /// removed. Until that is done nothing happens for this one: a realm has only one
    /// obligation per contract, and the merge actor finds the consumers to verify a
    /// removal against by their obligations for that change.
    pub fn unfinished_before(&self, change: &Change) -> Option<&Change> {
        self.changes
            .iter()
            .filter(|c| c.contract == change.contract)
            .take_while(|c| c.to != change.to)
            .find(|c| c.breaking && self.provider_merge(c, TaskRole::Contract).is_none())
            .map(|c| &c.item)
    }

    pub fn duty(&self, change: &Change, realm: &str) -> Duty<'_> {
        let Some(obligation) = self.obligation(&change.contract, realm) else {
            return Duty::Missing;
        };
        let has = self.position(&change.contract, &obligation.target);
        let wants = self.position(&change.contract, &change.to);
        match (has, wants) {
            (Some(has), Some(wants)) if has == wants => Duty::Assigned,
            (Some(has), Some(wants))
                if has < wants && !ObligationState::BLOCKING.contains(&obligation.state) =>
            {
                Duty::Settled(obligation)
            }
            _ => Duty::Busy,
        }
    }

    /// Whether the key of a problem begins with the id of a ticket. It is then for people to see
    /// to, whoever has raised it and about what.
    pub fn is_about_a_ticket(&self, key: &str) -> bool {
        subject(key).is_some_and(|name| self.tickets.contains(name))
    }

    /// Whether the removal for a change has to wait for an open problem. That the rules found no
    /// consumer of another contract says nothing about this one, and that a runner is in trouble or
    /// that something is wrong with a ticket nothing about any.
    fn concerns(&self, problem: &Typed<Problem>, change: &Change) -> bool {
        let elsewhere = problem.envelope.role == roles::FLOW
            && problem.key.split_once('/').is_some_and(|(contract, slug)| {
                contract != change.contract && slug.starts_with(NO_CONSUMER)
            });
        !elsewhere && !is_passing(problem) && !self.is_about_a_ticket(&problem.key)
    }

    /// Everything that keeps the removal gate for this change shut, as of the scans.
    pub fn blockers(&self, change: &Change) -> Vec<Blocker> {
        if !change.breaking {
            return vec![Blocker::NotBreaking];
        }
        let mut found = Vec::new();
        if let Some(earlier) = self.unfinished_before(change) {
            found.push(Blocker::EarlierRemoval(earlier.to.clone()));
        }
        if self.provider_merge(change, TaskRole::Expand).is_none() {
            found.push(Blocker::ExpandNotMerged);
        }
        let uncovered: Vec<_> = self
            .consumers(&change.contract)
            .filter(|d| !matches!(self.duty(change, &d.realm), Duty::Assigned))
            .map(|d| d.realm.clone())
            .collect();
        if !uncovered.is_empty() {
            found.push(Blocker::FanOutIncomplete(uncovered));
        } else if !self.obligations.iter().any(|o| is_for(o, change)) {
            found.push(Blocker::NoConsumers);
        }
        // A guard matches fields and does not care whether the rest can be read.
        let absent = self.nothing_open(change);
        let shuts = |m: &&Stored| {
            !m.envelope.dead
                && absent
                    .guards
                    .iter()
                    .any(|g| matches!(g, Guard::Absent(t) if t.matches(m)))
        };
        let unknown = |m: &&Stored| match m.tuple.kind.as_str() {
            Problem::KIND => !m
                .tuple
                .get_str("key")
                .is_some_and(|k| self.is_about_a_ticket(k)),
            Dependency::KIND | Obligation::KIND => {
                m.tuple.get_str("contract") == Some(&change.contract)
            }
            _ => false,
        };
        let mut unreadable = BTreeMap::<_, Vec<_>>::new();
        for m in self.malformed.iter().filter(|m| shuts(m) || unknown(m)) {
            unreadable
                .entry(m.tuple.kind.clone())
                .or_default()
                .push(m.id());
        }
        found.extend(
            unreadable
                .into_iter()
                .map(|(kind, ids)| Blocker::Unreadable { kind, ids }),
        );
        let unsettled: Vec<_> = self
            .obligations
            .iter()
            .filter(|o| is_for(o, change))
            .filter(|o| ObligationState::BLOCKING.contains(&o.state))
            .map(|o| (o.realm.clone(), o.state))
            .collect();
        if !unsettled.is_empty() {
            found.push(Blocker::Obligations(unsettled));
        }
        // Usually the merge happened between the scans, and the next pass sees both.
        let unrecorded: Vec<_> = self
            .obligations
            .iter()
            .filter(|o| is_for(o, change))
            .filter(|o| o.state == ObligationState::Proven)
            .filter(|o| {
                self.merged(&o.realm, TaskRole::Adapt, &o.contract, &o.target)
                    .is_none()
            })
            .map(|o| o.realm.clone())
            .collect();
        if !unrecorded.is_empty() {
            found.push(Blocker::MergeNotRecorded(unrecorded));
        }
        let questions: Vec<_> = self
            .questions
            .iter()
            .filter(|q| q.contract == change.contract)
            .map(|q| q.locus.clone())
            .collect();
        if !questions.is_empty() {
            found.push(Blocker::OpenQuestions(questions));
        }
        let problems = self.problems.iter().filter(|p| self.concerns(p, change));
        let problems: Vec<_> = problems.map(|p| p.key.clone()).collect();
        if !problems.is_empty() {
            found.push(Blocker::OpenProblems(problems));
        }
        found
    }

    /// The guards of the removal gate: section 6 step 6, plus "no dependency was added
    /// since these scans" (see the crate documentation), plus "not issued already". Only
    /// to be issued if [`Self::blockers`] is empty.
    pub fn gate(&self, change: &Change, expand: &Typed<MergeRecord>) -> Step {
        self.nothing_open(change).read(expand.this())
    }

    /// The gate's guards on what must not be there.
    ///
    /// Nobody can withdraw a merge record, and guards cannot check signatures. So a record
    /// of the removal shuts the gate only if it is newer than those seen: the next pass will
    /// have found out whether it is valid. The same goes for tasks to remove something,
    /// which the merge actor of any realm can write: see [`Self::removal_issued`]. And for
    /// problems, as one with another contract may have nothing to do with this.
    fn nothing_open(&self, change: &Change) -> Step {
        let (contract, to) = (&change.contract, &change.to);
        let space = self.space.as_str();
        let newest = self.dependencies.last;
        Step::new()
            .absent(
                Obligation::template_in(space)
                    .contract(contract)
                    .target(to)
                    .state(ObligationState::BLOCKING)
                    .into(),
            )
            .absent(
                Question::template_in(space)
                    .contract(contract)
                    .state(IssueState::Open)
                    .into(),
            )
            .absent(
                Problem::template_in(space)
                    .state(IssueState::Open)
                    .meta(MetaKey::Id, after(self.last_problem))
                    .into(),
            )
            .absent(
                Dependency::template_in(space)
                    .contract(contract)
                    .meta(MetaKey::Id, after(newest))
                    .into(),
            )
            .absent(self.newer_task(change, TaskRole::Contract, self.last_task))
            .absent(self.newer_merge(change, &change.realm, TaskRole::Contract))
    }

    /// Guards against news about the provider's work for a change that these scans missed.
    pub fn no_news(&self, change: &Change, role: TaskRole) -> Step {
        Step::new()
            .absent(self.newer_task(change, role, self.last_task))
            .absent(self.newer_merge(change, &change.realm, role))
    }

    /// Matches records of a realm's work on a change that these scans missed.
    pub fn newer_merge(&self, change: &Change, realm: &str, role: TaskRole) -> Template {
        MergeRecord::template_in(&self.space)
            .realm(realm)
            .role(role)
            .contract(&change.contract)
            .target(&change.to)
            .meta(MetaKey::Id, after(self.last_merge))
            .into()
    }

    /// Matches tasks for the provider's work on a change created after the one with this id.
    fn newer_task(&self, change: &Change, role: TaskRole, id: u64) -> Template {
        Task::template_in(&self.space)
            .realm(&change.realm)
            .role(role)
            .contract(&change.contract)
            .target(&change.to)
            .meta(MetaKey::Id, after(id))
            .into()
    }

    /// Whether the rules ever created the removal task. It disappears when it is worked on,
    /// so if neither it nor the merge is there, the space's history decides.
    ///
    /// Only a task written under the role of the rules counts. The merge actors of other
    /// realms may write one too, and it must not take the place of the genuine one.
    pub async fn removal_issued(
        &self,
        space: &(impl Space + ?Sized),
        change: &Typed<Change>,
    ) -> Result<bool, VocabError> {
        let live = self
            .provider_tasks(change, TaskRole::Contract)
            .any(|t| t.envelope.role == roles::FLOW);
        if live || self.provider_merge(change, TaskRole::Contract).is_some() {
            return Ok(true);
        }
        let since = change.envelope.rev.saturating_sub(1);
        let task = self.newer_task(change, TaskRole::Contract, 0);
        let task = task.meta(MetaKey::Role, roles::FLOW);
        let batch = space.events(&task, since, 1, Duration::ZERO).await?;
        Ok(!batch.events.is_empty())
    }

    fn provider_tasks<'a>(
        &'a self,
        change: &'a Change,
        role: TaskRole,
    ) -> impl Iterator<Item = &'a Typed<Task>> {
        self.tasks.iter().filter(move |t| {
            t.realm == change.realm
                && t.role == role
                && t.contract == change.contract
                && t.target == change.to
        })
    }

    /// Whether somebody whose business it is wrote the task.
    pub fn is_genuine(&self, task: &Typed<Task>) -> bool {
        in_charge(&self.verifier, &task.envelope, &task.realm)
    }

    /// The provider's other contracts that the realm has to adapt to before this change.
    ///
    /// A provider has one switch for the old behaviour of all its contracts, and the commit
    /// with a later expansion has the earlier ones in it. With several of them to adapt to, no
    /// patch for a single one could pass with the old behaviour off.
    pub fn others_first(
        &self,
        change: &Change,
        expand: &Typed<MergeRecord>,
        realm: &str,
    ) -> Vec<&Change> {
        let first = |c: &&Typed<Change>| {
            if !c.breaking || c.realm != change.realm || c.contract == change.contract {
                return false;
            }
            if self.provider_merge(c, TaskRole::Contract).is_some() {
                return false;
            }
            match self.duty(c, realm) {
                Duty::Assigned => self
                    .obligation(&c.contract, realm)
                    .is_some_and(|o| ObligationState::BLOCKING.contains(&o.state)),
                Duty::Missing | Duty::Settled(_) => {
                    let expanded = self.provider_merge(c, TaskRole::Expand);
                    expanded.is_some_and(|e| e.id() < expand.id())
                        && self.unfinished_before(c).is_none()
                        && self.consumers(&c.contract).any(|d| d.realm == realm)
                }
                Duty::Busy => false,
            }
        };
        let first = self.changes.iter().filter(first);
        first.map(|c| &c.item).collect()
    }

    /// The merges that the realm's merge actor has recorded for this kind of work with a key that
    /// was revoked since, the oldest first.
    fn merged_before<'a>(
        &'a self,
        realm: &'a str,
        role: TaskRole,
        contract: &'a str,
        target: &'a str,
    ) -> impl Iterator<Item = &'a Typed<MergeRecord>> {
        let before = self.verifier.without_revocations();
        let records = self.merges.rejected.iter().map(|(m, _)| m);
        records.filter(move |m| {
            (&*m.realm, m.role, &*m.contract, &*m.target) == (realm, role, contract, target)
                && m.verify(&before).is_ok()
        })
    }

    /// Whether the realm once had adapted to a change by a merge that counts no more.
    pub fn had_adapted(&self, realm: &str, change: &Change) -> bool {
        let mut merged = self.merged_before(realm, TaskRole::Adapt, &change.contract, &change.to);
        merged.next().is_some()
    }

    /// Whether this work is on record only by a key that was revoked since, and the merge actor
    /// has yet to see what is in the branch. If the merge is, it records it again under its
    /// new key. If not, it withdraws the merge intent, and the work is to be done again. A
    /// record without an intent was not written by the merge actor but with its stolen key.
    pub fn is_in_doubt(&self, realm: &str, role: TaskRole, contract: &str, target: &str) -> bool {
        let recorded = self.merged(realm, role, contract, target);
        let mut merged = self.merged_before(realm, role, contract, target);
        recorded.is_none()
            && merged.any(|m| {
                let mut intents = self.intents.iter();
                intents.any(|i| i.realm == realm && i.candidate == m.candidate)
            })
    }

    /// The last task for this work, if it was consumed and nothing came of it: there is no
    /// task, no patch for it is waiting for a decision, none was turned down for good, and
    /// none has merged. With it, the guards under which that is still so.
    ///
    /// A worker consumes the task and offers its patch in one step, and the merge actor
    /// consumes the patch together with writing what follows. But any agent may consume any
    /// task and any merge actor any patch, and then the work would be lost.
    pub async fn lost_task(
        &self,
        space: &(impl Space + ?Sized),
        change: &Typed<Change>,
        realm: &str,
        role: TaskRole,
    ) -> Result<Option<(Task, Step)>, VocabError> {
        let (contract, target) = (&change.contract, &change.to);
        let waiting = self.tasks.iter().any(|t| {
            (t.realm.as_str(), t.role, &t.contract, &t.target) == (realm, role, contract, target)
                && !t.envelope.dead
                && self.is_genuine(t)
        });
        let judged = self.patches.iter().any(|p| {
            (p.realm.as_str(), p.role, &p.contract, &p.target) == (realm, role, contract, target)
        });
        if waiting || judged || self.is_in_doubt(realm, role, contract, target) {
            return Ok(None);
        }
        let tasks = Task::template_in(&self.space)
            .realm(realm)
            .role(role)
            .contract(contract)
            .target(target);
        let since = change.envelope.rev.saturating_sub(1);
        let last = self.last_out::<Task>(space, &tasks, realm, since).await?;
        // One given up after too many attempts is dealt with elsewhere.
        let Some(last) = last.filter(|l| self.tasks.iter().all(|t| t.id() != l.id())) else {
            return Ok(None);
        };
        // Turned down in its last round, it is not lost. Anybody can raise a problem under
        // that key; what counts is that the realm's merge actor has, closed or not.
        let slug = format!("exhausted:{}", last.key());
        let exhausted = Problem::template_in(&self.space).key(Problem::key_for(contract, &slug));
        let mut last_problem = 0;
        let mut since = last.envelope.rev;
        loop {
            let batch = space
                .events(&exhausted, since, EVENTS, Duration::ZERO)
                .await?;
            if batch.events.is_empty() {
                break;
            }
            since = batch.next_rev;
            for event in batch.events {
                if written_by_merge_actor(&self.verifier, &event.tuple.envelope, realm) {
                    return Ok(None);
                }
                last_problem = last_problem.max(event.tuple.id());
            }
        }
        // Those seen are gone by now or turned down.
        let patches = Patch::template_in(&self.space)
            .realm(realm)
            .role(role)
            .contract(contract)
            .target(target)
            .meta(MetaKey::Id, after(self.last_patch))
            .meta(MetaKey::Dead, Constraint::Exists);
        let guards = Step::new()
            .absent(tasks.meta(MetaKey::Id, after(self.last_task)).into())
            .absent(patches.into())
            .absent(exhausted.meta(MetaKey::Id, after(last_problem)).into());
        Ok(Some((last.item, guards)))
    }

    /// The provider's task for this kind of work, if it was given up after too many failed
    /// attempts and that was the end of it: the work has not merged, and nobody in charge has
    /// put the task out again, in whichever round. While a patch is being judged there is no
    /// task, so the history decides.
    pub async fn given_up<'a>(
        &'a self,
        space: &(impl Space + ?Sized),
        change: &'a Typed<Change>,
        role: TaskRole,
    ) -> Result<Option<&'a Typed<Task>>, VocabError> {
        if self.provider_merge(change, role).is_some() {
            return Ok(None);
        }
        let tasks = self.provider_tasks(change, role);
        let last = tasks.filter(|t| self.is_genuine(t)).max_by_key(|t| t.id());
        let Some(dead) = last.filter(|t| t.envelope.dead) else {
            return Ok(None);
        };
        // Written by hand before the rules had anything to remove.
        if role == TaskRole::Contract && !self.removal_issued(space, change).await? {
            return Ok(None);
        }
        let newer = self.newer_task(change, role, dead.id());
        let mut since = dead.envelope.rev;
        loop {
            let batch = space.events(&newer, since, EVENTS, Duration::ZERO).await?;
            if batch.events.is_empty() {
                return Ok(Some(dead));
            }
            let again = |t: &Stored| {
                in_charge(&self.verifier, &t.envelope, &dead.realm)
                    && Task::from_tuple(&t.tuple).is_ok()
            };
            if batch.events.iter().any(|e| again(&e.tuple)) {
                return Ok(None);
            }
            since = batch.next_rev;
        }
    }
}
