//! Where a contract change stands, for people.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use mas_core::{EventKind, Lease, Space, Template, Timestamp};
use mas_trust::{Phase, TaskRole, TestExecution, TestResult, Verifier};
use mas_vocab::kinds::{
    Evidence, Lineage, Obligation, ObligationState, OpenTo, Patch, Task, VerifyRequest,
};
use mas_vocab::{in_charge, one_line, scan_kind, CommitId, Field, Kind, VocabError, DEFAULT_SPACE};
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
    /// Patches the merge actors have not decided on.
    pub patches: Vec<PatchStatus>,
    /// Requests the runner has not answered.
    pub pending: Vec<RequestStatus>,
    /// The newest valid evidence for each realm, role, phase and kit.
    pub evidence: Vec<EvidenceStatus>,
    /// Loci of open questions on the contract.
    pub questions: Vec<String>,
    /// Keys of all open problems, about any contract: the removal waits for every one, except
    /// that another contract has no consumer.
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
    /// Other contracts of the same provider that it has yet to adapt to. As long as it has no
    /// obligation, those come first.
    pub others: Vec<String>,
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

/// How often a tuple was claimed and given back without a result, and why the last time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GivenBack {
    /// How often, lost leases included.
    pub times: u32,
    /// Who did it last.
    pub by: String,
    /// The reason given, or what the space noted.
    pub reason: String,
}

impl fmt::Display for GivenBack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let times = match self.times {
            1 => "once".to_owned(),
            n => format!("{n} times"),
        };
        let reason = self.reason.trim_end().replace('\n', "; ");
        write!(f, "given back {times}, last by {}: {reason}", self.by)
    }
}

/// An undecided patch.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PatchStatus {
    /// Id of the tuple.
    pub id: u64,
    /// Realm it is for.
    pub realm: String,
    /// What kind of work.
    pub role: TaskRole,
    /// Version aimed at.
    pub target: String,
    /// Round of the task it answers.
    pub round: u32,
    /// Person whose agent wrote it.
    pub author: String,
    /// When it was offered, by the hub's clock.
    pub offered_at: Timestamp,
    /// The merge actor that is judging it, until when.
    pub lease: Option<Lease>,
    /// How often a merge actor gave it back undecided. The last reason says what it waits
    /// for.
    pub given_back: Option<GivenBack>,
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
    /// How often a worker gave it back.
    pub given_back: Option<GivenBack>,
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
    /// How often a runner gave it back.
    pub given_back: Option<GivenBack>,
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
    /// Whether the run was cut short, so that `result` says nothing about the tests.
    pub cut_short: bool,
    /// Whether the realm did not even compile before the change, so that a failed `control`
    /// says nothing either.
    pub broken: bool,
}

/// Events read at a time.
const EVENTS: usize = 1_000;

/// Who gave which of these tuples back, by id. They are of one kind and about one contract.
async fn given_back<T: Kind>(
    space: &(impl Space + ?Sized),
    space_name: &str,
    contract: &str,
    ids: BTreeMap<u64, u64>,
) -> Result<BTreeMap<u64, GivenBack>, VocabError> {
    let mut found = BTreeMap::<u64, GivenBack>::new();
    let Some(first) = ids.values().min() else {
        return Ok(found);
    };
    let template = Template::new(space_name, T::KIND).eq("contract", contract);
    let mut since = first.saturating_sub(1);
    loop {
        let batch = space
            .events(&template, since, EVENTS, Duration::ZERO)
            .await?;
        if batch.events.is_empty() {
            return Ok(found);
        }
        since = batch.next_rev;
        for event in batch.events {
            let reason = match event.kind {
                EventKind::Released | EventKind::Failed => event.reason.unwrap_or_default(),
                EventKind::Expired => "the lease ran out".into(),
                _ => continue,
            };
            let id = event.tuple.id();
            if !ids.contains_key(&id) {
                continue;
            }
            let times = found.get(&id).map_or(0, |g| g.times);
            let by = event.lease.map(|l| l.holder).or(event.principal);
            let last = GivenBack {
                times: times.saturating_add(1),
                by: by.unwrap_or_default(),
                reason,
            };
            found.insert(id, last);
        }
    }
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

    let depending: BTreeSet<_> = world.consumers(contract).map(|d| &d.realm).collect();
    let obliged = world.obligations.iter().map(|o| &o.realm);
    let realms: BTreeSet<_> = depending.iter().copied().chain(obliged).collect();
    // The world has those towards this contract only.
    let unproven = Obligation::template_in(space_name).state(ObligationState::BLOCKING);
    let mut others = scan_kind(space, &unproven, usize::MAX).await?.items;
    others.retain(|o| {
        let provides = |r: &str, c: &str| {
            let r = world.realm(r);
            r.is_some_and(|r| r.provides.iter().any(|p| p == c))
        };
        o.contract != contract
            && in_charge(&verifier, &o.envelope, &o.realm)
            && world
                .changes
                .iter()
                .any(|c| provides(&c.realm, &o.contract))
    });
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
        others: {
            let others = others.iter().filter(|o| o.realm == **realm);
            others.map(|o| o.contract.clone()).collect()
        },
    });

    let ids = world.tasks.iter().map(|t| (t.id(), t.envelope.rev));
    let mut back = given_back::<Task>(space, space_name, contract, ids.collect()).await?;
    let genuine = world.tasks.iter().filter(|t| world.is_genuine(t));
    let tasks = genuine.map(|t| TaskStatus {
        given_back: back.remove(&t.id()),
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

    let tasks: Vec<_> = tasks.collect();

    let ids = world.patches.iter().map(|p| (p.id(), p.envelope.rev));
    let mut back = given_back::<Patch>(space, space_name, contract, ids.collect()).await?;
    let patches = world.patches.iter().map(|p| PatchStatus {
        id: p.id(),
        realm: p.realm.clone(),
        role: p.role,
        target: p.target.clone(),
        round: p.round,
        author: p.author.clone(),
        offered_at: p.envelope.created_at,
        lease: p.envelope.lease.clone(),
        given_back: back.remove(&p.id()),
    });
    let patches: Vec<_> = patches.collect();

    let ids = requests.iter().map(|r| (r.id(), r.envelope.rev));
    let mut back = given_back::<VerifyRequest>(space, space_name, contract, ids.collect()).await?;
    let pending = requests.into_iter().map(|r| RequestStatus {
        given_back: back.remove(&r.id()),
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
        let expected = match e.request.phase {
            Phase::Control => TestResult::Failed,
            _ => TestResult::Passed,
        };
        let (cut_short, broken) = match e.verify(&verifier) {
            Ok(statement) => statement
                .get::<TestExecution>()
                .map_or((false, false), |run| {
                    (run.leaves_open(expected), run.was_broken())
                }),
            Err(error) => {
                let r = &e.request;
                unverified.push(Unverified::new(&e, &r.realm, &r.contract, &error));
                continue;
            }
        };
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
                cut_short,
                broken,
            },
        );
    }

    Ok(Status {
        contract: contract.to_owned(),
        rev: world.rev,
        head: lineage.into_iter().next().map(|l| l.item.head),
        changes,
        consumers: consumers.collect(),
        tasks,
        patches,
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
        // Anybody can choose most of the names and texts, so none may break its line.
        for line in self.lines() {
            writeln!(f, "{}", one_line(&line))?;
        }
        Ok(())
    }
}

impl Status {
    fn lines(&self) -> Vec<String> {
        let head = self.head.as_deref().map_or("unknown", short);
        let mut lines = vec![format!(
            "contract {}: head {head} (rev {})",
            self.contract, self.rev
        )];
        for c in &self.changes {
            let expanded = match &c.expanded {
                Some(e) => format!("{} expanded as {}", c.provider, short(e.as_str())),
                None => format!("{} not expanded", c.provider),
            };
            let (from, to) = (short(&c.from), short(&c.to));
            lines.push(format!("  change {from} -> {to}, {expanded}"));
            lines.push(format!("    removal {}", c.removal));
        }
        for r in &self.consumers {
            let mut line = format!("  consumer {}", r.realm);
            if !r.depends {
                line.push_str(" (dependency withdrawn)");
            }
            match &r.obligation {
                None if r.others.is_empty() => line.push_str(": no obligation"),
                None => line.push_str(&format!(
                    ": no obligation yet, adapts to {} first",
                    r.others.join(", ")
                )),
                Some(o) => {
                    let target = short(&o.target);
                    line.push_str(&format!(": {target}, round {}, {}", o.round, o.state));
                    if let Some(m) = &o.merged {
                        line.push_str(&format!(", merged as {}", short(m.as_str())));
                    }
                }
            }
            lines.push(line);
        }
        for t in &self.tasks {
            let state = match (&t.lease, t.dead) {
                (_, true) => "given up".into(),
                (Some(l), _) => format!("claimed by {}", l.holder),
                (None, _) => "unclaimed".into(),
            };
            lines.push(format!(
                "  task {} {} {} round {}: open to {}, attempt {}/{}, {state}{}",
                t.realm,
                word(&t.role),
                short(&t.target),
                t.round,
                t.open_to,
                t.attempt,
                t.max_attempts,
                also(&t.given_back),
            ));
        }
        for p in &self.patches {
            let state = match (&p.lease, &p.given_back) {
                (Some(l), _) => format!("being judged by {}", l.holder),
                (None, Some(_)) => "undecided".into(),
                (None, None) => format!("no merge actor of {} has taken it yet", p.realm),
            };
            lines.push(format!(
                "  patch #{} {} {} {} round {} by {}: {state}{}",
                p.id,
                p.realm,
                word(&p.role),
                short(&p.target),
                p.round,
                p.author,
                also(&p.given_back),
            ));
        }
        for r in &self.pending {
            let state = match &r.claimed_by {
                Some(who) => format!("running at {who}"),
                None => "waiting for a runner".into(),
            };
            lines.push(format!(
                "  verify {} {} {} {} with {}: {state}{}",
                r.realm,
                word(&r.role),
                word(&r.phase),
                short(r.subject.as_str()),
                short(&r.kit),
                also(&r.given_back),
            ));
        }
        for e in &self.evidence {
            let result = if e.cut_short {
                "cut short, shows nothing".into()
            } else if e.broken {
                "did not compile before the change either, shows nothing".into()
            } else {
                e.result.to_string()
            };
            lines.push(format!(
                "  evidence {} {} {} {} with {}: {result}",
                e.realm,
                word(&e.role),
                word(&e.phase),
                short(e.subject.as_str()),
                short(&e.kit),
            ));
        }
        for q in &self.questions {
            lines.push(format!("  open question on {q}"));
        }
        for p in &self.problems {
            lines.push(format!("  open problem {p}"));
        }
        for u in &self.unreadable {
            lines.push(format!(
                "  unreadable {} tuple {}: {}",
                u.kind, u.id, u.error
            ));
        }
        for u in &self.unverified {
            lines.push(format!(
                "  unverified {} tuple {} by {}, about realm {}: {}",
                u.kind, u.id, u.author, u.realm, u.error
            ));
        }
        lines
    }
}

fn also(given_back: &Option<GivenBack>) -> String {
    given_back
        .as_ref()
        .map_or_else(String::new, |g| format!("; {g}"))
}
