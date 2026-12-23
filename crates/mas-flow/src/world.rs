//! What the rules and the status function read, and the questions both ask of it.

use std::collections::BTreeMap;
use std::fmt;

use mas_core::{Constraint, Guard, MetaKey, Range, Space, Step, Stored, Template};
use mas_trust::TaskRole;
use mas_vocab::kinds::{
    Change, Dependency, IssueState, MergeRecord, Obligation, ObligationState, Problem, Question,
    Realm, Task,
};
use mas_vocab::{scan_kind, Kind, TemplateOf, Typed, VocabError};
use serde::Serialize;
use std::time::Duration;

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
    /// `read(merge-record{provider, expand})`: the provider's expand patch has not merged.
    ExpandNotMerged,
    /// These realms declared a dependency and have no obligation for this change yet: the
    /// fan-out has not got to them, or they still work on an earlier change.
    FanOutIncomplete(Vec<String>),
    /// Tuples that do not follow the vocabulary: dependencies and obligations on the
    /// contract, since nobody knows whose they are, and whatever matches a guard of the
    /// gate, such as an open question or problem. Somebody has to withdraw them.
    Unreadable {
        /// Their kind.
        kind: String,
        /// Their ids.
        ids: Vec<u64>,
    },
    /// `absent(obligation{open, stalled, exhausted})`: these realms are not settled.
    Obligations(Vec<(String, ObligationState)>),
    /// These realms are proven, but the merge records that say by which commit have not
    /// been seen. The removal is verified against those commits.
    MergeNotRecorded(Vec<String>),
    /// `absent(question{contract, open})`: the loci of the open questions.
    OpenQuestions(Vec<String>),
    /// `absent(problem{open})`: the keys of the open problems, about any contract.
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
    space: String,
    /// Revision of the first scan; nothing that happens later is missed by watching from
    /// here.
    pub rev: u64,
    pub realms: Vec<Typed<Realm>>,
    /// In the order they were proposed.
    pub changes: Vec<Typed<Change>>,
    pub merges: Vec<Typed<MergeRecord>>,
    pub dependencies: Vec<Typed<Dependency>>,
    pub obligations: Vec<Typed<Obligation>>,
    /// Includes dead-lettered ones.
    pub tasks: Vec<Typed<Task>>,
    /// Open ones.
    pub questions: Vec<Typed<Question>>,
    /// Open ones, about any contract.
    pub problems: Vec<Typed<Problem>>,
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
}

impl World {
    pub async fn read(
        space: &(impl Space + ?Sized),
        name: &str,
        contract: Option<&str>,
    ) -> Result<World, VocabError> {
        let which = || contract.map_or(Constraint::Exists, Constraint::from);
        let mut scan = Scanner {
            space,
            rev: None,
            unreadable: Vec::new(),
            malformed: Vec::new(),
        };
        let realms = scan.all(Realm::template_in(name)).await?;
        let changes = scan
            .all(Change::template_in(name).contract(which()))
            .await?;
        let merges = scan
            .all(MergeRecord::template_in(name).contract(which()))
            .await?;
        let dependencies = scan
            .all(Dependency::template_in(name).contract(which()))
            .await?;
        let obligations = scan
            .all(Obligation::template_in(name).contract(which()))
            .await?;
        let tasks = Task::template_in(name)
            .contract(which())
            .meta(MetaKey::Dead, Constraint::Exists);
        let tasks = scan.all(tasks).await?;
        let questions = Question::template_in(name)
            .contract(which())
            .state(IssueState::Open);
        let questions = scan.all(questions).await?;
        let problems = scan
            .all(Problem::template_in(name).state(IssueState::Open))
            .await?;
        Ok(World {
            space: name.to_owned(),
            rev: scan.rev.unwrap_or(0),
            realms,
            changes,
            merges,
            dependencies,
            obligations,
            tasks,
            questions,
            problems,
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

    /// The newest merge of this kind of work into the realm.
    pub fn merged(
        &self,
        realm: &str,
        role: TaskRole,
        contract: &str,
        target: &str,
    ) -> Option<&Typed<MergeRecord>> {
        self.merges.iter().rev().find(|m| {
            m.realm == realm && m.role == role && m.contract == contract && m.target == target
        })
    }

    pub fn provider_merge(&self, change: &Change, role: TaskRole) -> Option<&Typed<MergeRecord>> {
        self.merged(&change.realm, role, &change.contract, &change.to)
    }

    pub fn consumers<'a>(
        &'a self,
        contract: &'a str,
    ) -> impl Iterator<Item = &'a Typed<Dependency>> {
        self.dependencies
            .iter()
            .filter(move |d| d.contract == contract)
    }

    pub fn obligation(&self, contract: &str, realm: &str) -> Option<&Typed<Obligation>> {
        self.obligations
            .iter()
            .find(|o| o.contract == contract && o.realm == realm)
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
        }
        // A guard matches fields and does not care whether the rest can be read.
        let gate = self.gate(change);
        let shuts = |m: &&Stored| {
            !m.envelope.dead
                && gate
                    .guards
                    .iter()
                    .any(|g| matches!(g, Guard::Absent(t) if t.matches(m)))
        };
        let unknown = |m: &&Stored| {
            [Dependency::KIND, Obligation::KIND].contains(&m.tuple.kind.as_str())
                && m.tuple.get_str("contract") == Some(&change.contract)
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
            .filter(|o| o.contract == change.contract && o.target == change.to)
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
            .filter(|o| o.contract == change.contract && o.target == change.to)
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
        if !self.problems.is_empty() {
            let keys = self.problems.iter().map(|p| p.key.clone()).collect();
            found.push(Blocker::OpenProblems(keys));
        }
        found
    }

    /// The guards of the removal gate: section 6 step 6, plus "no dependency was added
    /// since these scans" (see the crate documentation), plus "not issued already". Only
    /// to be issued if [`Self::blockers`] is empty.
    pub fn gate(&self, change: &Change) -> Step {
        let Change {
            realm,
            contract,
            to,
            ..
        } = change;
        let space = self.space.as_str();
        let provider = |role| {
            MergeRecord::template_in(space)
                .realm(realm)
                .role(role)
                .contract(contract)
                .target(to)
        };
        let newest = self.consumers(contract).map(|d| d.id()).max().unwrap_or(0);
        let newer = Constraint::Range(Range {
            min: Some(i64::try_from(newest).unwrap_or(i64::MAX).saturating_add(1)),
            max: None,
        });
        Step::new()
            .read(provider(TaskRole::Expand).into())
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
            .absent(Problem::template_in(space).state(IssueState::Open).into())
            .absent(
                Dependency::template_in(space)
                    .contract(contract)
                    .meta(MetaKey::Id, newer)
                    .into(),
            )
            .absent(self.removal_task(change))
            .absent(provider(TaskRole::Contract).into())
    }

    fn removal_task(&self, change: &Change) -> Template {
        Task::template_in(&self.space)
            .realm(&change.realm)
            .role(TaskRole::Contract)
            .contract(&change.contract)
            .target(&change.to)
            .into()
    }

    /// Whether the removal task was ever created. The task disappears when it is worked
    /// on, so if neither it nor the merge is there, the space's history decides.
    pub async fn removal_issued(
        &self,
        space: &(impl Space + ?Sized),
        change: &Typed<Change>,
    ) -> Result<bool, VocabError> {
        let live = self.tasks.iter().any(|t| {
            t.realm == change.realm
                && t.role == TaskRole::Contract
                && t.contract == change.contract
                && t.target == change.to
        });
        if live || self.provider_merge(change, TaskRole::Contract).is_some() {
            return Ok(true);
        }
        let since = change.envelope.rev.saturating_sub(1);
        let task = self.removal_task(change);
        let batch = space.events(&task, since, 1, Duration::ZERO).await?;
        Ok(!batch.events.is_empty())
    }
}
