//! Where a contract change stands, for people.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Mutex, PoisonError};

use mas_core::{Lease, Space};
use mas_trust::{Phase, TaskRole, TestResult, Verifier};
use mas_vocab::kinds::{Evidence, Lineage, ObligationState, OpenTo, VerifyRequest};
use mas_vocab::{CommitId, Field, Kind, VocabError, DEFAULT_SPACE};
use serde::Serialize;

use crate::world::{Blocker, Scanner, Unreadable, Unverified, World};

/// A snapshot of everything about one contract. `Display` prints it for operators.
///
/// Merges and test results are reported only as far as signatures vouch for them, and changes
/// only if an owner of a realm that provides the contract proposed them. Whatever claims to be
/// one and is not is listed under `unverified`, and so is an obligation marked as waived. The
/// rest stands as it is in the space.
///
/// Each kind of tuple is read at its own revision, the first one being `rev`: while the
/// space is busy, parts of the snapshot can be a few revisions apart.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Status {
    /// The contract.
    pub contract: String,
    /// Revision of the first read.
    pub rev: u64,
    /// Current version, if the contract is known.
    pub head: Option<String>,
    /// All changes that count, oldest first.
    pub changes: Vec<ChangeStatus>,
    /// Realms that depend on the contract or have an obligation, by name.
    pub consumers: Vec<RealmStatus>,
    /// Tasks nobody has finished, including those given up after too many attempts.
    pub tasks: Vec<TaskStatus>,
    /// Requests the runner has not answered.
    pub pending: Vec<RequestStatus>,
    /// The newest valid evidence for each realm, role, phase and kit.
    pub evidence: Vec<EvidenceStatus>,
    /// Loci of open questions on the contract.
    pub questions: Vec<String>,
    /// Keys of all open problems: the removal waits for every one, about any contract.
    pub problems: Vec<String>,
    /// Tuples left out because they do not follow the vocabulary.
    pub unreadable: Vec<Unreadable>,
    /// Merge records, evidence and changes left out, and obligations said to be waived,
    /// because nobody entitled to them vouches for them.
    pub unverified: Vec<Unverified>,
}

/// One change of the contract.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChangeStatus {
    /// Version it starts from.
    pub from: String,
    /// Version it leads to.
    pub to: String,
    /// The provider's realm.
    pub provider: String,
    /// The provider's merged expand commit.
    pub expanded: Option<CommitId>,
    /// Where the removal of the old behaviour stands.
    pub removal: Removal,
}

/// State of the removal gate of a change.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Removal {
    /// The gate is shut.
    Blocked(Vec<Blocker>),
    /// Nothing kept the gate shut when this was read; the rules' next pass creates the task.
    Satisfiable,
    /// The task was created.
    Issued,
    /// The task was created and given up after too many failed attempts, and nobody has put
    /// it out again. The rules raise a problem when that happens.
    GivenUp,
    /// The removal has merged as this commit.
    Merged(CommitId),
}

/// A consumer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RealmStatus {
    /// The realm.
    pub realm: String,
    /// Whether it currently declares the dependency.
    pub depends: bool,
    /// Its obligation, if it has one yet.
    pub obligation: Option<ObligationStatus>,
}

/// A consumer's obligation.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ObligationStatus {
    /// Version to move to.
    pub target: String,
    /// Where it stands.
    pub state: ObligationState,
    /// Which attempt.
    pub round: u32,
    /// The commit that merged for it.
    pub merged: Option<CommitId>,
}

/// A task.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TaskStatus {
    /// Its key: realm, role, contract, target and round.
    pub key: String,
    /// Realm to work in.
    pub realm: String,
    /// What kind of work.
    pub role: TaskRole,
    /// Version aimed at.
    pub target: String,
    /// Which attempt of the obligation.
    pub round: u32,
    /// Who may claim it.
    pub open_to: OpenTo,
    /// Who holds it, until when.
    pub lease: Option<Lease>,
    /// How many attempts at it have failed or ended with an expired lease.
    pub attempt: u32,
    /// After how many it is given up.
    pub max_attempts: u32,
    /// Whether it was given up. Nobody can claim it any more. The rules replace an adapt
    /// task once, for delegates, under the same key; the old one stays in this list.
    pub dead: bool,
}

/// An unanswered request to the runner.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RequestStatus {
    /// Realm to test.
    pub realm: String,
    /// What kind of work is being verified.
    pub role: TaskRole,
    /// Which question is asked.
    pub phase: Phase,
    /// Which tests: `pre-existing` or a manifest digest.
    pub kit: String,
    /// Commit to test.
    pub subject: CommitId,
    /// Name of the runner working on it.
    pub claimed_by: Option<String>,
}

/// A test result, signed by a trusted runner. Whether it satisfies a policy is for the merge
/// actor to say.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EvidenceStatus {
    /// Realm tested.
    pub realm: String,
    /// What kind of work was verified.
    pub role: TaskRole,
    /// Which question was asked.
    pub phase: Phase,
    /// Which tests: `pre-existing` or a manifest digest.
    pub kit: String,
    /// Commit tested.
    pub subject: CommitId,
    /// What was observed.
    pub result: TestResult,
}

/// [`status_in`] the space `dev`.
pub async fn status(
    space: &(impl Space + ?Sized),
    verifier: &Verifier,
    contract: &str,
) -> Result<Status, VocabError> {
    status_in(space, verifier, DEFAULT_SPACE, contract).await
}

/// Where the contract stands in the named space. Only reads. Signatures are checked by
/// `verifier`, or by the newest trust policy in the space if its root signed a newer one.
pub async fn status_in(
    space: &(impl Space + ?Sized),
    verifier: &Verifier,
    space_name: &str,
    contract: &str,
) -> Result<Status, VocabError> {
    let verifier = Mutex::new(verifier.clone());
    let mut world = World::read(space, space_name, Some(contract), &verifier).await?;
    let verifier = verifier
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    let mut scan = Scanner {
        space,
        rev: None,
        unreadable: std::mem::take(&mut world.unreadable),
        malformed: Vec::new(),
    };
    let lineage = scan
        .all(Lineage::template_in(space_name).contract(contract))
        .await?;
    let requests = scan
        .all(VerifyRequest::template_in(space_name).contract(contract))
        .await?;
    let evidence = scan
        .all(Evidence::template_in(space_name).contract(contract))
        .await?;
    world.unreadable = scan.unreadable;
    let mut unverified = std::mem::take(&mut world.unverified);

    let mut changes = Vec::new();
    for change in &world.changes {
        let merged = |role| {
            let record = world.provider_merge(change, role);
            record.map(|m| m.candidate.clone())
        };
        let removal = if let Some(commit) = merged(TaskRole::Contract) {
            Removal::Merged(commit)
        } else if world.removal_issued(space, change).await? {
            let role = TaskRole::Contract;
            match world.given_up(space, change, role).await? {
                Some(_) => Removal::GivenUp,
                None => Removal::Issued,
            }
        } else {
            match world.blockers(change) {
                b if b.is_empty() => Removal::Satisfiable,
                b => Removal::Blocked(b),
            }
        };
        changes.push(ChangeStatus {
            from: change.from.clone(),
            to: change.to.clone(),
            provider: change.realm.clone(),
            expanded: merged(TaskRole::Expand),
            removal,
        });
    }

    let depending: BTreeSet<_> = world.dependencies.iter().map(|d| &d.realm).collect();
    let obliged = world.obligations.iter().map(|o| &o.realm);
    let realms: BTreeSet<_> = depending.iter().copied().chain(obliged).collect();
    let consumers = realms.iter().map(|realm| RealmStatus {
        realm: realm.to_string(),
        depends: depending.contains(*realm),
        obligation: world.obligation(contract, realm).map(|o| ObligationStatus {
            target: o.target.clone(),
            state: o.state,
            round: o.round,
            merged: world
                .merged(realm, TaskRole::Adapt, contract, &o.target)
                .map(|m| m.candidate.clone()),
        }),
    });

    let tasks = world.tasks.iter().map(|t| TaskStatus {
        key: t.key(),
        realm: t.realm.clone(),
        role: t.role,
        target: t.target.clone(),
        round: t.round,
        open_to: t.open_to,
        lease: t.envelope.lease.clone(),
        attempt: t.envelope.attempt,
        max_attempts: t.envelope.max_attempts,
        dead: t.envelope.dead,
    });

    let pending = requests.into_iter().map(|r| RequestStatus {
        kit: r.item.kit.to_string(),
        realm: r.item.realm,
        role: r.item.role,
        phase: r.item.phase,
        subject: r.item.subject,
        claimed_by: r.envelope.lease.map(|l| l.holder),
    });

    // In order of creation, so the newest stays.
    let mut newest = BTreeMap::new();
    for e in evidence {
        if let Err(error) = e.verify(&verifier) {
            let r = &e.request;
            unverified.push(Unverified::new(&e, &r.realm, &r.contract, &error));
            continue;
        }
        let r = e.item.request;
        let kit = r.kit.to_string();
        newest.insert(
            (r.realm.clone(), r.role, r.phase, kit.clone()),
            EvidenceStatus {
                realm: r.realm,
                role: r.role,
                phase: r.phase,
                kit,
                subject: r.subject,
                result: e.item.result,
            },
        );
    }

    Ok(Status {
        contract: contract.to_owned(),
        rev: world.rev,
        head: lineage.into_iter().next().map(|l| l.item.head),
        changes,
        consumers: consumers.collect(),
        tasks: tasks.collect(),
        pending: pending.collect(),
        evidence: newest.into_values().collect(),
        questions: world.questions.iter().map(|q| q.locus.clone()).collect(),
        problems: world.problems.iter().map(|p| p.key.clone()).collect(),
        unreadable: world.unreadable,
        unverified,
    })
}

/// The word for an enum, as it stands in tuples.
fn word(v: &impl Field) -> String {
    v.to_value().map_or_else(|e| e, |v| v.to_string())
}

/// Digests and commits, shortened to what people compare; other names stay whole.
fn short(s: &str) -> &str {
    let hex = s.strip_prefix("sha256:").unwrap_or(s);
    let is_hex = hex.len() >= 40 && hex.bytes().all(|b| b.is_ascii_hexdigit());
    if is_hex {
        &hex[..10]
    } else {
        s
    }
}

impl fmt::Display for Removal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Removal::Blocked(by) => {
                f.write_str("blocked: ")?;
                for (i, b) in by.iter().enumerate() {
                    if i > 0 {
                        f.write_str("; ")?;
                    }
                    b.fmt(f)?;
                }
                Ok(())
            }
            Removal::Satisfiable => f.write_str("ready to be issued"),
            Removal::Issued => f.write_str("issued"),
            Removal::GivenUp => f.write_str("given up"),
            Removal::Merged(commit) => write!(f, "merged as {}", short(commit.as_str())),
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let head = self.head.as_deref().map_or("unknown", short);
        writeln!(
            f,
            "contract {}: head {head} (rev {})",
            self.contract, self.rev
        )?;
        for c in &self.changes {
            write!(f, "  change {} -> {}", short(&c.from), short(&c.to))?;
            match &c.expanded {
                Some(e) => writeln!(f, ", {} expanded as {}", c.provider, short(e.as_str()))?,
                None => writeln!(f, ", {} not expanded", c.provider)?,
            }
            writeln!(f, "    removal {}", c.removal)?;
        }
        for r in &self.consumers {
            write!(f, "  consumer {}", r.realm)?;
            if !r.depends {
                f.write_str(" (dependency withdrawn)")?;
            }
            match &r.obligation {
                None => writeln!(f, ": no obligation")?,
                Some(o) => {
                    write!(f, ": {}, round {}, {}", short(&o.target), o.round, o.state)?;
                    match &o.merged {
                        Some(m) => writeln!(f, ", merged as {}", short(m.as_str()))?,
                        None => writeln!(f)?,
                    }
                }
            }
        }
        for t in &self.tasks {
            write!(
                f,
                "  task {} {} {} round {}: open to {}, attempt {}/{}, ",
                t.realm,
                word(&t.role),
                short(&t.target),
                t.round,
                t.open_to,
                t.attempt,
                t.max_attempts,
            )?;
            match (&t.lease, t.dead) {
                (_, true) => writeln!(f, "given up")?,
                (Some(l), _) => writeln!(f, "claimed by {}", l.holder)?,
                (None, _) => writeln!(f, "unclaimed")?,
            }
        }
        for r in &self.pending {
            writeln!(
                f,
                "  verify {} {} {} {} with {}: {}",
                r.realm,
                word(&r.role),
                word(&r.phase),
                short(r.subject.as_str()),
                short(&r.kit),
                r.claimed_by.as_deref().map_or_else(
                    || "waiting for a runner".to_owned(),
                    |who| format!("running at {who}")
                ),
            )?;
        }
        for e in &self.evidence {
            writeln!(
                f,
                "  evidence {} {} {} {} with {}: {}",
                e.realm,
                word(&e.role),
                word(&e.phase),
                short(e.subject.as_str()),
                short(&e.kit),
                e.result,
            )?;
        }
        for q in &self.questions {
            writeln!(f, "  open question on {q}")?;
        }
        for p in &self.problems {
            writeln!(f, "  open problem {p}")?;
        }
        for u in &self.unreadable {
            writeln!(f, "  unreadable {} tuple {}: {}", u.kind, u.id, u.error)?;
        }
        for u in &self.unverified {
            writeln!(
                f,
                "  unverified {} tuple {} by {}, about realm {}: {}",
                u.kind, u.id, u.author, u.realm, u.error
            )?;
        }
        Ok(())
    }
}
