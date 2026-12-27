use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use mas_core::Stored;
use mas_trust::{
    evaluate_with, is_patch_author_admitted, Admission, ConsumerRef, Digest, EvaluationContext,
    FixtureRef, Lineage, OnOff, OracleClass, Phase, PublicKey, RequireLine, TaskRole, TestResult,
    VerifiedStatement, Verifier,
};
use mas_vocab::kinds::{
    self, Change, Delegation, Dependency, Evidence, Job, MergeIntent, MergeRecord, Obligation,
    Patch, Policy, Realm, TestKit, Tests, Ticket, TrustPolicy,
};
use mas_vocab::{
    check_change, decided_at, in_charge, obligation_key, one_line, takes_tickets_for,
    verifier_from, written_by_merge_actor, written_by_owner, CommitId, Kind, SignedKind, Typed,
};
use serde::{Deserialize, Serialize};

use super::ticket::{self, JobTests, TicketView};
use super::Bundle;
use crate::text::abbreviate;
use crate::{Error, Result};

/// What a successful check does not show. Printed with every report.
pub const LIMITS: [&str; 7] = [
    "Revisions and times are the hub's word. They decide which merge came before which and \
     whether a key or a delegation was still valid. No signature covers them.",
    "That the tests really ran, and with this result, is the word of the runner that signed \
     it. The runner's key is trusted by the trust policy.",
    "A passing run is evidence against mistakes, not against a dishonest author: the tested \
     code runs in the same process as the tests and can falsify their results.",
    "That a commit is what its patch makes of its base, which files a patch touches, and that \
     a consumer still had its adaptation when the removal was tried with it, is not \
     recomputed here. That takes the repositories.",
    "Which services depend on the contract comes from the hub. A consumer that never declared \
     itself does not appear.",
    "The bundle shows what it contains. Whoever made it may have left out a merge, or a newer \
     trust policy that revokes a key.",
    "What each repository's main branch is at today is not looked at.",
];

/// What it does not show if the merges were for a ticket. Printed with every report about one,
/// instead of [`LIMITS`].
pub const TICKET_LIMITS: [&str; 10] = [
    "That the tests say what the ticket asks for. They failed without the change and pass with it, \
     and that is all. Which of them are new is not shown either.",
    "Answers. What an agent has found out is its own word.",
    "The text of the ticket and the list of its jobs with their states. They are the hub's word, and \
     no signature covers them. A bundle from which somebody has removed a job can look the same.",
    "That two people's agents did the tests and the code. They are from separate tasks, but the \
     same agent may have done both.",
    LIMITS[0],
    LIMITS[1],
    LIMITS[2],
    "That a commit is what its patches make of its base, and which files they touch, is not \
     recomputed here. That takes the repositories.",
    LIMITS[5],
    LIMITS[6],
];

/// A test run that a merge relies on.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Run {
    /// Which question it answers.
    pub phase: Phase,
    /// Realm whose code was tested.
    pub realm: String,
    /// The tested commit.
    pub subject: String,
    /// The outcome.
    pub result: TestResult,
    /// Name of the test kit.
    pub kit: String,
    /// Who wrote the tests.
    pub oracle: OracleClass,
    /// The provider's old behaviour, if a provider took part.
    pub old_path: Option<OnOff>,
    /// Who ran it and signed.
    pub runner: String,
    /// Digest of the signed statement.
    pub statement: Digest,
}

/// A consumer that a removal takes the old behaviour away from.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Consumer {
    /// Its realm.
    pub realm: String,
    /// The commit with which it adapted.
    pub adapted: String,
    /// The commit that the removal was tried with, which may be a later one.
    pub tried: String,
}

/// A merge whose evidence holds.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Merge {
    /// Realm merged into.
    pub realm: String,
    /// What kind of work.
    pub role: TaskRole,
    /// Version arrived at, or the job of the ticket.
    pub target: String,
    /// The commit before.
    pub base: String,
    /// The commit after.
    pub candidate: String,
    /// Person whose key signed the patch.
    pub author: String,
    /// Digest of the delegation that allowed the author to work there, if it took one.
    pub delegation: Option<Digest>,
    /// Version of the realm's policy.
    pub policy: u64,
    /// Requirements the contract's change adds to the policy.
    pub extra_lines: usize,
    /// The runs that satisfy the policy.
    pub runs: Vec<Run>,
    /// For a ticket: the tests that came before the code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests: Option<JobTests>,
    /// For a removal: all consumers that the bundle knows of.
    pub consumers: Vec<Consumer>,
    /// Revision at which the hub saw the merge record.
    pub rev: u64,
}

/// What the check of a bundle found.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    /// Whether everything in the bundle holds.
    pub verified: bool,
    /// The space, as named in everything the owners, runners and merge actors have signed.
    pub space_id: String,
    /// The contract, or the id of the ticket.
    pub contract: String,
    /// Whether it is a ticket.
    pub is_ticket: bool,
    /// What the hub says of the ticket and its jobs, if it is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ticket: Option<TicketView>,
    /// The newest trust policy in the bundle.
    pub trust_policy: Option<u64>,
    /// Number of signed tuples whose signature holds.
    pub signed: usize,
    /// Merges whose evidence holds, oldest first.
    pub merges: Vec<Merge>,
    /// Everything that does not hold.
    pub failures: Vec<String>,
}

/// Reads the root public key from the file that `mas world create` writes
/// (`{"public": "<hex>"}`), or from one that contains only the hexadecimal key.
pub fn read_root_key(path: &Path) -> Result<PublicKey> {
    #[derive(Deserialize)]
    struct File {
        public: String,
    }
    let bad = |e: String| Error::new(format!("{}: {e}", path.display()));
    let text = std::fs::read_to_string(path).map_err(Error::io(path))?;
    let hex = match serde_json::from_str::<File>(&text) {
        Ok(file) => file.public,
        Err(e) if text.trim_start().starts_with('{') => return Err(bad(e.to_string())),
        Err(_) => text.trim().to_owned(),
    };
    PublicKey::from_hex(&hex).map_err(|e| bad(e.to_string()))
}

/// Signed tuples with their statements.
type Signed<T> = Vec<(Typed<T>, VerifiedStatement)>;

/// The contents of a bundle, sorted by kind.
#[derive(Default)]
pub(super) struct Contents {
    realms: Vec<Typed<Realm>>,
    changes: Vec<Typed<Change>>,
    dependencies: Vec<Typed<Dependency>>,
    obligations: Vec<Typed<Obligation>>,
    pub(super) intents: Vec<Typed<MergeIntent>>,
    pub(super) tickets: Vec<Typed<Ticket>>,
    pub(super) jobs: Vec<Typed<Job>>,
    pub(super) tests: Vec<Typed<Tests>>,
    policies: Signed<Policy>,
    delegations: Signed<Delegation>,
    kits: Signed<TestKit>,
    pub(super) patches: Signed<Patch>,
    evidence: Signed<Evidence>,
    verdicts: Signed<kinds::Verdict>,
    pub(super) records: Signed<MergeRecord>,
}

fn plain<T: Kind>(stored: &Stored, into: &mut Vec<Typed<T>>) -> Result<(), String> {
    into.push(Typed::try_from(stored.clone()).map_err(|e| e.to_string())?);
    Ok(())
}

fn signed<T: SignedKind>(
    stored: &Stored,
    verifier: &Verifier,
    into: &mut Signed<T>,
) -> Result<(), String> {
    let item = Typed::<T>::try_from(stored.clone()).map_err(|e| e.to_string())?;
    let statement = item.verify(verifier).map_err(|e| e.to_string())?;
    into.push((item, statement));
    Ok(())
}

impl Contents {
    fn add(&mut self, stored: &Stored, verifier: &Verifier) -> Result<(), String> {
        let v = verifier;
        match stored.tuple.kind.as_str() {
            TrustPolicy::KIND => Ok(()),
            Realm::KIND => plain(stored, &mut self.realms),
            Change::KIND => plain(stored, &mut self.changes),
            Dependency::KIND => plain(stored, &mut self.dependencies),
            Obligation::KIND => plain(stored, &mut self.obligations),
            MergeIntent::KIND => plain(stored, &mut self.intents),
            Ticket::KIND => plain(stored, &mut self.tickets),
            Job::KIND => plain(stored, &mut self.jobs),
            Tests::KIND => plain(stored, &mut self.tests),
            Policy::KIND => signed(stored, v, &mut self.policies),
            Delegation::KIND => signed(stored, v, &mut self.delegations),
            TestKit::KIND => signed(stored, v, &mut self.kits),
            Patch::KIND => signed(stored, v, &mut self.patches),
            Evidence::KIND => signed(stored, v, &mut self.evidence),
            kinds::Verdict::KIND => signed(stored, v, &mut self.verdicts),
            MergeRecord::KIND => signed(stored, v, &mut self.records),
            _ => Err("a bundle does not contain tuples of this kind".into()),
        }
    }

    fn signed_count(&self) -> usize {
        self.policies.len()
            + self.delegations.len()
            + self.kits.len()
            + self.patches.len()
            + self.evidence.len()
            + self.verdicts.len()
            + self.records.len()
    }

    /// The revision at which a merge was decided on. It is announced then, and may be put on
    /// record again long after, because a key was revoked.
    fn decided(&self, verifier: &Verifier, record: &Typed<MergeRecord>) -> u64 {
        // Whatever became of the key of the actor that announced it.
        let ever = verifier.without_revocations();
        let own = |i: &&Typed<_>| written_by_merge_actor(&ever, &i.envelope, &record.realm);
        let own = self.intents.iter().filter(own);
        let announced = decided_at(own, &record.realm, &record.candidate);
        announced.map_or(record.envelope.rev, |rev| rev.min(record.envelope.rev))
    }

    /// The policy of a realm at a revision: the newest version that its owner had signed by then.
    pub(super) fn policy_at(&self, realm: &str, rev: u64) -> Option<&mas_trust::Policy> {
        let by_then = |p: &Typed<Policy>| p.realm == realm && p.envelope.rev <= rev;
        let policies = self.policies.iter().filter(|(p, _)| by_then(p));
        let newest = policies.max_by_key(|(p, _)| (p.version, p.envelope.rev));
        newest.and_then(|(_, statement)| statement.get())
    }

    /// The last decision for a commit up to a revision, with the policy that it goes by.
    pub(super) fn decision(
        &self,
        realm: &str,
        commit: &CommitId,
        role: TaskRole,
        until: u64,
    ) -> Result<Decision<'_>, String> {
        let verdicts = self.verdicts.iter().filter(|(v, _)| {
            v.realm == *realm && v.subject == *commit && v.satisfied && v.envelope.rev <= until
        });
        // A decision that was not carried out at once is made again before the merge.
        let (verdict, statement) = verdicts
            .max_by_key(|(v, _)| v.envelope.rev)
            .ok_or("the bundle has no positive verdict on this commit from before the merge")?;
        let says: &mas_trust::Verdict = statement
            .get()
            .ok_or("the verdict's statement is of another type")?;

        let rev = verdict.envelope.rev;
        let policy = self.policies.iter().find(|(p, _)| {
            p.digest == says.policy_digest && p.realm == *realm && p.envelope.rev <= rev
        });
        let (_, policy) = policy.ok_or_else(|| {
            format!(
                "the bundle does not have the policy {} that the verdict was made by",
                says.policy_digest
            )
        })?;
        let policy: &mas_trust::Policy = policy
            .get()
            .ok_or("the policy's statement is of another type")?;
        if role.is_for_ticket() {
            let in_force = self.policy_at(realm, rev).map_or(0, |p| p.version);
            if in_force != policy.version {
                return Err(format!(
                    "the verdict was made by version {} of the policy, but version {in_force} was \
                     in force by then",
                    policy.version
                ));
            }
            // The merge actor decides nothing by such a policy.
            takes_tickets_for(policy, role)?;
        }
        Ok(Decision {
            verdict,
            says,
            policy,
        })
    }

    /// The runs that a verdict names, and the statements about them.
    pub(super) fn named(
        &self,
        decision: &Decision<'_>,
        role: TaskRole,
        change: Option<&Change>,
    ) -> Result<Named, String> {
        let digests = decision.named();
        let (mut runs, mut statements) = (Vec::new(), Vec::new());
        for digest in &digests {
            let found = self.evidence.iter().find(|(e, s)| {
                s.digest() == digest && e.envelope.rev <= decision.verdict.envelope.rev
            });
            let (evidence, statement) =
                found.ok_or_else(|| format!("the bundle does not have the evidence {digest}"))?;
            if role.is_for_ticket() {
                ticket::check_labels(evidence, statement, role)
                    .map_err(|why| format!("the evidence {digest} {why}"))?;
            }
            runs.push(check_run(self, change, evidence, statement)?);
            statements.push(statement.clone());
        }
        Ok(Named {
            digests,
            runs,
            statements,
        })
    }

    /// Valid merges for the same change that were decided on before, newest first.
    fn earlier(
        &self,
        verifier: &Verifier,
        record: &Typed<MergeRecord>,
        realm: &str,
        role: TaskRole,
    ) -> Vec<&Typed<MergeRecord>> {
        let decided = self.decided(verifier, record);
        let mut found: Vec<_> = self
            .records
            .iter()
            .map(|(r, _)| r)
            .filter(|r| {
                r.realm == realm
                    && r.role == role
                    && r.contract == record.contract
                    && r.target == record.target
                    && self.decided(verifier, r) < decided
            })
            .collect();
        found.reverse();
        found
    }
}

/// A positive verdict and the policy that it was made by.
pub(super) struct Decision<'a> {
    verdict: &'a Typed<kinds::Verdict>,
    says: &'a mas_trust::Verdict,
    pub(super) policy: &'a mas_trust::Policy,
}

/// What a verdict rests on.
pub(super) struct Named {
    digests: Vec<Digest>,
    pub(super) runs: Vec<Run>,
    pub(super) statements: Vec<VerifiedStatement>,
}

impl Decision<'_> {
    /// The digests of the evidence that it names, in their order.
    fn named(&self) -> Vec<Digest> {
        let named = named_statements(&self.verdict.evaluation);
        named.into_iter().collect()
    }

    /// Whether the evidence listed is what was signed: the list itself is not.
    pub(super) fn check_named(&self) -> Result<(), String> {
        match mas_trust::bundle_digest(&self.named()) == self.says.bundle_digest {
            true => Ok(()),
            false => {
                Err("the evidence listed with the verdict is not what the verdict signed".into())
            }
        }
    }

    /// Evaluates the policy once more, on what the verdict names and nothing else. One of the
    /// contexts has to fit.
    pub(super) fn check(
        &self,
        extra: &[RequireLine],
        contexts: &[EvaluationContext],
        named: &Named,
    ) -> Result<(), String> {
        let mut last = None;
        for context in contexts {
            let evaluation = evaluate_with(self.policy, extra, context, &named.statements);
            if evaluation.extra_lines_digest != self.says.extra_lines_digest {
                return Err(
                    "the change does not make the demands that the verdict was made with".into(),
                );
            }
            if evaluation.satisfied {
                if evaluation.evidence_digests() != named.digests {
                    return Err("the policy is satisfied, but not by the evidence named".into());
                }
                return Ok(());
            }
            last.get_or_insert(evaluation);
        }
        Err(match last {
            None => "there is nothing to evaluate the policy for".into(),
            Some(evaluation) => format!(
                "the evidence does not satisfy the policy: {}",
                evaluation.explain().trim_end()
            ),
        })
    }
}

/// The digests that a verdict's explanation names. It is not signed itself, but a digest
/// over exactly these is.
pub(crate) fn named_statements(evaluation: &serde_json::Value) -> BTreeSet<Digest> {
    ["lines", "extra_lines"]
        .iter()
        .filter_map(|part| evaluation.get(part)?.as_array())
        .flatten()
        .filter_map(|line| line.get("outcome")?.get("statements")?.as_array())
        .flatten()
        .filter_map(|digest| serde_json::from_value(digest.clone()).ok())
        .collect()
}

/// Checks a bundle against the root key alone. The verdicts of the merge actors are not
/// taken at their word: every policy is evaluated again on the signed evidence, and the
/// result compared with what they signed.
pub fn verify(bundle: &Bundle, root: &PublicKey) -> Report {
    let mut report = Report {
        verified: false,
        space_id: bundle.space_id.clone(),
        contract: bundle.contract.clone(),
        is_ticket: false,
        ticket: None,
        trust_policy: None,
        signed: 0,
        merges: Vec::new(),
        failures: Vec::new(),
    };

    let space_id = &bundle.space_id;
    let mut trust = Vec::new();
    for stored in &bundle.tuples {
        if stored.tuple.kind != TrustPolicy::KIND {
            continue;
        }
        let checked = Typed::<TrustPolicy>::try_from(stored.clone())
            .map_err(|e| e.to_string())
            .and_then(
                |t| match Verifier::new(root.clone(), space_id, &t.item.envelope) {
                    Ok(_) => Ok(t),
                    Err(e) => Err(e.to_string()),
                },
            );
        match checked {
            Ok(t) => trust.push(t),
            Err(e) => report
                .failures
                .push(format!("trust-policy tuple {}: {e}", stored.id())),
        }
    }
    let Some(verifier) = verifier_from(root, space_id, &trust) else {
        report.failures.push(format!(
            "the bundle has no trust policy signed by the root key {}",
            root.key_id()
        ));
        return report;
    };
    report.trust_policy = Some(verifier.trust_policy().version);

    let mut contents = Contents::default();
    let mut ids = BTreeSet::new();
    for stored in &bundle.tuples {
        let kind = &stored.tuple.kind;
        if !ids.insert(stored.id()) {
            let line = format!("{kind} tuple {}: there are two with this id", stored.id());
            report.failures.push(line);
        }
        if let Err(e) = contents.add(stored, &verifier) {
            let line = format!("{kind} tuple {}: {e}", stored.id());
            report.failures.push(line);
        }
    }
    report.signed = trust.len() + contents.signed_count();
    report.is_ticket = ticket::is_about_one(&contents);

    if contents.records.is_empty() {
        let mut line = String::from("the bundle has no valid merge record");
        if report.is_ticket {
            line += ", so it proves nothing about the ticket";
        }
        report.failures.push(line);
    }
    let checked: Vec<_> = contents
        .records
        .iter()
        .map(|(record, says)| {
            let merge = check_merge(bundle, &verifier, &contents, record);
            (record, says.digest(), merge)
        })
        .collect();
    // The number of the patch is not signed, so anybody can put a record up again with another one.
    // Such a copy is later than the genuine record, and says nothing against it. One that comes
    // before all that verify is no copy.
    let mut genuine = BTreeMap::new();
    for (record, says, _) in checked.iter().filter(|(_, _, merge)| merge.is_ok()) {
        let first = genuine.entry(*says).or_insert(record.id());
        *first = record.id().min(*first);
    }
    let is_copy = |id: u64, says| genuine.get(says).is_some_and(|first| *first < id);
    for (record, says, merge) in checked {
        match merge {
            // A valid record can be there twice: anybody may put it there again.
            Ok(merge) if report.is_ticket && report.has(&merge) => {}
            Ok(merge) => report.merges.push(merge),
            Err(_) if is_copy(record.id(), says) => {}
            Err(e) => report.failures.push(format!(
                "merge of {} into realm {}: {e}",
                record.candidate, record.realm
            )),
        }
    }
    if report.is_ticket {
        let (ticket, failures) = ticket::view(bundle, &verifier, &contents, &report.merges);
        report.ticket = ticket;
        report.failures.extend(failures);
    }
    report.verified = report.failures.is_empty();
    report
}

fn check_merge(
    bundle: &Bundle,
    verifier: &Verifier,
    contents: &Contents,
    record: &Typed<MergeRecord>,
) -> Result<Merge, String> {
    let (realm, contract, target) = (&record.realm, &record.contract, &record.target);
    if *contract != bundle.contract {
        return Err(format!("it is about {contract}"));
    }
    let for_ticket = record.role.is_for_ticket();
    if for_ticket {
        ticket::check_record(verifier, contents, record)?;
    }

    // Who wrote it, and whether he may.
    let patch = contents.patches.iter().find(|(p, _)| {
        p.id() == record.patch
            && p.realm == *realm
            && p.role == record.role
            && p.contract == *contract
            && p.target == *target
            // For a ticket the merge actor applies a patch to the head of the branch.
            && (for_ticket || p.base == record.base)
    });
    let (patch, _) = patch.ok_or("the bundle does not have its signed patch")?;

    // The decision.
    let until = record.envelope.rev;
    let decision = contents.decision(realm, &record.candidate, record.role, until)?;
    let (verdict, policy) = (decision.verdict, decision.policy);
    let delegations: Vec<VerifiedStatement> = contents
        .delegations
        .iter()
        // None covers work for a ticket.
        .filter(|_| !for_ticket)
        // Whoever puts a withdrawn delegation up again does not renew it.
        .filter(|(d, _)| written_by_owner(verifier, &d.envelope, &d.realm))
        .filter(|(d, _)| d.envelope.rev <= verdict.envelope.rev)
        .map(|(_, statement)| statement.clone())
        .collect();
    let delegation = check_author(policy, patch, &delegations)?;

    // What the decision rests on.
    decision.check_named()?;
    let change = contents
        .changes
        .iter()
        .filter(|c| !for_ticket && c.to == *target)
        .find(|c| check_change(verifier, c, &contents.realms).is_ok());
    let change = change.map(|c| &c.item);
    if !for_ticket && change.is_none() {
        return Err("the bundle has no change to this version by the owner of the contract".into());
    }
    let mut named = contents.named(&decision, record.role, change)?;

    let decided = contents.decided(verifier, record);
    let consumers = match record.role {
        TaskRole::Contract => {
            let decided = decided.min(verdict.envelope.rev);
            consumers(verifier, contents, record, decided, &named.runs)?
        }
        _ => Vec::new(),
    };

    // The policy, once more.
    let extra = change.map_or(&[][..], |c| c.require.lines(record.role));
    let contexts = contexts(
        bundle, verifier, contents, record, patch, change, &consumers,
    )?;
    decision.check(extra, &contexts, &named)?;
    let tests = match for_ticket {
        true => Some(ticket::check_tests(
            bundle, verifier, contents, record, decided, &named,
        )?),
        false => None,
    };
    sort(&mut named.runs);

    Ok(Merge {
        realm: realm.clone(),
        role: record.role,
        target: target.clone(),
        base: record.base.to_string(),
        candidate: record.candidate.to_string(),
        author: patch.author.clone(),
        delegation,
        policy: policy.version,
        extra_lines: extra.len(),
        runs: named.runs,
        tests,
        consumers,
        rev: record.envelope.rev,
    })
}

/// In the order in which a report has them.
pub(super) fn sort(runs: &mut [Run]) {
    runs.sort_by(|a, b| (a.phase as u8, &a.realm).cmp(&(b.phase as u8, &b.realm)));
}

/// Whether the realm accepts patches from the author. If it takes a delegation, which one.
pub(super) fn check_author(
    policy: &mas_trust::Policy,
    patch: &Typed<Patch>,
    delegations: &[VerifiedStatement],
) -> Result<Option<Digest>, String> {
    let offered = patch.observed().time.ok_or("the patch has no valid time")?;
    let admission = is_patch_author_admitted(
        policy,
        &patch.author,
        delegations,
        offered,
        &patch.contract,
        &patch.touched,
    );
    match admission {
        Admission::PatchFrom => Ok(None),
        Admission::Delegated(digest) => Ok(Some(digest)),
        Admission::Refused(why) => {
            let why: Vec<_> = why.iter().map(|(d, r)| format!("; {d}: {r}")).collect();
            Err(format!(
                "its author {} is neither named by the policy nor covered by a delegation{}",
                patch.author,
                why.concat()
            ))
        }
    }
}

/// Checks the kit behind a piece of evidence and sums the evidence up. `change` is what the
/// evidence is for, unless that is a ticket.
fn check_run(
    contents: &Contents,
    change: Option<&Change>,
    evidence: &Typed<Evidence>,
    statement: &VerifiedStatement,
) -> Result<Run, String> {
    let digest = statement.digest();
    let says: &mas_trust::TestExecution = statement
        .get()
        .ok_or_else(|| format!("{digest} is no evidence"))?;
    let kit = contents
        .kits
        .iter()
        .find(|(kit, _)| kit.digest == says.kit.manifest_digest);
    let (kit, _) = kit.ok_or_else(|| {
        format!(
            "the bundle does not have the test kit {} of the evidence {digest}",
            says.kit.manifest_digest
        )
    })?;
    if kit.oracle != says.kit.oracle {
        return Err(format!(
            "the evidence {digest} says something else about its test kit than the kit does"
        ));
    }
    // The same rule as the merge actor's: the statement tells only the class.
    if kit.oracle == OracleClass::Provider && !change.is_some_and(|c| kit.realm == c.realm) {
        return Err(format!(
            "the evidence {digest} is about a test kit of realm {}, which does not provide {}",
            kit.realm,
            change.map_or("anything here", |c| &c.contract)
        ));
    }
    Ok(Run {
        phase: says.phase,
        realm: evidence.request.realm.clone(),
        subject: evidence.request.subject.to_string(),
        result: says.result,
        kit: kit.name.clone(),
        oracle: says.kit.oracle,
        old_path: says.fixture.as_ref().map(|f| f.old_path),
        runner: says.runner.identity.clone(),
        statement: digest.clone(),
    })
}

/// The consumers of a removal decided at revision `decided`: the realms whose owners had
/// declared the dependency and those that had to adapt. Fails unless all had adapted before.
fn consumers(
    verifier: &Verifier,
    contents: &Contents,
    record: &Typed<MergeRecord>,
    decided: u64,
    runs: &[Run],
) -> Result<Vec<Consumer>, String> {
    let (contract, target) = (&record.contract, &record.target);
    // A dependency outlives the key of the owner who declared it.
    let ever = verifier.without_revocations();
    let dependencies = contents.dependencies.iter().filter(|d| {
        d.contract == *contract
            && d.envelope.rev <= decided
            && written_by_owner(&ever, &d.envelope, &d.realm)
    });
    let obligations = contents.obligations.iter().filter(|o| {
        o.contract == *contract && o.target == *target && in_charge(verifier, &o.envelope, &o.realm)
    });
    let adapted = contents.records.iter().map(|(r, _)| r).filter(|r| {
        r.role == TaskRole::Adapt
                && r.contract == *contract
                && r.target == *target
                // Whoever came later had nothing to adapt to before the removal.
                && contents.decided(verifier, r) < decided
    });
    let realms: BTreeSet<&str> = dependencies
        .map(|d| d.realm.as_str())
        .chain(obligations.map(|o| o.realm.as_str()))
        .chain(adapted.map(|r| r.realm.as_str()))
        .collect();
    let (mut consumers, mut missing) = (Vec::new(), Vec::new());
    for realm in realms {
        let Some(merge) = contents
            .earlier(verifier, record, realm, TaskRole::Adapt)
            .into_iter()
            .next()
        else {
            missing.push(realm);
            continue;
        };
        let tried = runs
            .iter()
            .find(|r| r.phase == Phase::ProviderVerify && r.realm == realm);
        let adapted = merge.candidate.to_string();
        consumers.push(Consumer {
            realm: realm.into(),
            // Without a run the policy decides, and says for whom it misses one.
            tried: tried.map_or_else(|| adapted.clone(), |r| r.subject.clone()),
            adapted,
        });
    }
    if !missing.is_empty() {
        return Err(format!(
            "these consumers had to adapt before, but the bundle has no earlier merge of theirs: \
             {}",
            missing.join(", ")
        ));
    }
    Ok(consumers)
}

/// The circumstances under which the policy may have been evaluated. For an adaptation the
/// provider may have merged more than once before; every such merge is a genuine one. Only for a
/// ticket there is no `change`, and no provider either.
fn contexts(
    bundle: &Bundle,
    verifier: &Verifier,
    contents: &Contents,
    record: &Typed<MergeRecord>,
    patch: &Typed<Patch>,
    change: Option<&Change>,
    consumers: &[Consumer],
) -> Result<Vec<EvaluationContext>, String> {
    let (realm, contract) = (&record.realm, &record.contract);
    let own = FixtureRef {
        realm: realm.clone(),
        commit: record.candidate.to_string(),
    };
    let (fixtures, obligation) =
        if let Some(change) = change.filter(|_| record.role == TaskRole::Adapt) {
            let provider = contents.earlier(verifier, record, &change.realm, TaskRole::Expand);
            if provider.is_empty() {
                return Err(format!(
                    "the bundle has no earlier merge of the provider {}",
                    change.realm
                ));
            }
            let fixtures = provider.iter().map(|r| {
                Some(FixtureRef {
                    realm: r.realm.clone(),
                    commit: r.candidate.to_string(),
                })
            });
            (fixtures.collect(), Some(obligation_key(contract, realm)))
        } else if let Some(change) = change {
            if change.realm != *realm {
                return Err(format!(
                    "realm {realm} is not the provider of {contract}, but {} is",
                    change.realm
                ));
            }
            (vec![Some(own)], None)
        } else {
            (vec![None], None)
        };

    let consumers: Vec<ConsumerRef> = consumers
        .iter()
        .map(|c| ConsumerRef {
            realm: c.realm.clone(),
            commit: c.tried.clone(),
        })
        .collect();
    Ok(fixtures
        .into_iter()
        .map(|fixture| EvaluationContext {
            space_id: bundle.space_id.clone(),
            realm: realm.clone(),
            role: record.role,
            base: record.base.to_string(),
            candidate: record.candidate.to_string(),
            patch_author: patch.author.clone(),
            obligation: obligation.clone(),
            lineage: Lineage {
                contract: contract.clone(),
                target: record.target.clone(),
            },
            fixture,
            consumers: consumers.clone(),
        })
        .collect())
}

fn word<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(s)) => s,
        _ => "?".into(),
    }
}

impl Report {
    fn has(&self, merge: &Merge) -> bool {
        let commit = (&merge.realm, &merge.candidate);
        self.merges
            .iter()
            .any(|m| (&m.realm, &m.candidate) == commit)
    }

    /// The first and the last line of the text.
    fn verdict(&self) -> String {
        let (name, space) = (&self.contract, &self.space_id);
        match (self.verified, self.is_ticket) {
            (true, true) => {
                let merges = count(self.merges.len(), "merge", "merges");
                let undone = self.ticket.as_ref().map(TicketView::undone);
                let undone = undone.filter(|line| !line.is_empty());
                let undone = undone.map_or_else(String::new, |line| format!(". {line}"));
                format!("VERIFIED: {merges} for ticket {name} in space {space}{undone}")
            }
            (true, false) => format!("VERIFIED: contract {name} in space {space}"),
            (false, true) => format!("NOT VERIFIED: ticket {name} in space {space}"),
            (false, false) => format!("NOT VERIFIED: contract {name} in space {space}"),
        }
    }

    /// The merges for each version, in the order they happened.
    fn by_target(&self) -> BTreeMap<&str, Vec<&Merge>> {
        let mut targets = BTreeMap::<&str, Vec<&Merge>>::new();
        for merge in &self.merges {
            targets.entry(&merge.target).or_default().push(merge);
        }
        targets
    }
}

impl fmt::Display for Report {
    /// The verdict comes first and last. Everything else may contain text that somebody else
    /// wrote, so each line is made safe as a whole.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut lines = Vec::new();
        let verdict = self.verdict();
        lines.push(verdict.clone());
        for failure in &self.failures {
            for (i, line) in failure.lines().enumerate() {
                let start = if i == 0 { "  FAILED " } else { "    " };
                lines.push(format!("{start}{line}"));
            }
        }
        if let Some(version) = self.trust_policy {
            lines.push(String::new());
            lines.push(format!(
                "{} signatures hold, all by keys that version {version} of the trust policy \
                 lists, which the root key signed.",
                self.signed
            ));
        }
        if let Some(ticket) = &self.ticket {
            lines.push(String::new());
            ticket.describe(&self.contract, &mut lines);
        }
        for (target, merges) in self.by_target() {
            lines.push(String::new());
            lines.push(match self.is_ticket {
                true => format!("Job {target}:"),
                false => format!("Towards version {target}:"),
            });
            for merge in merges {
                merge.describe(&mut lines);
            }
        }
        if self.verified {
            lines.push(String::new());
            lines.push(
                "What this proves, given the root key: the merges above were recorded by the \
                 merge actors that answer for the realms, the patches were signed by the persons \
                 named, and the owners' signed policies are satisfied by test runs that a trusted \
                 runner signed for exactly these commits. The policies were evaluated again for \
                 this report."
                    .into(),
            );
            if self.is_ticket {
                lines.push(
                    "For each of these merges, the tests failed without the change and pass with it."
                        .into(),
                );
            }
        }
        lines.push(String::new());
        lines.push("What this does not prove:".into());
        let limits: &[&str] = match self.is_ticket {
            true => &TICKET_LIMITS,
            false => &LIMITS,
        };
        lines.extend(limits.iter().map(|limit| format!("  - {limit}")));
        lines.push(String::new());
        lines.push(verdict);
        for line in lines {
            writeln!(f, "{}", one_line(&abbreviate(&line)))?;
        }
        Ok(())
    }
}

/// A number of things.
fn count(n: usize, one: &str, more: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { more })
}

impl Run {
    /// A line of the report. `role` is that of the patch that was tested.
    pub(super) fn describe(&self, role: TaskRole) -> String {
        let old = match self.old_path {
            Some(OnOff::On) => ", old path on",
            Some(OnOff::Off) => ", old path off",
            None => "",
        };
        let tests = match self.oracle {
            OracleClass::PreExisting if role.is_for_ticket() && self.phase != Phase::Regression => {
                "the tests with those written for the ticket".into()
            }
            OracleClass::PreExisting => "the tests it had before the patch".into(),
            class => format!("kit {} (class {})", self.kit, word(&class)),
        };
        format!(
            "    {}: {} at {} {} {tests}{old} (signed by {})",
            word(&self.phase),
            self.realm,
            self.subject,
            self.result,
            self.runner
        )
    }
}

impl Merge {
    fn describe(&self, lines: &mut Vec<String>) {
        let mut line = format!(
            "  {} ({}): {} -> {}, patch signed by {}",
            self.realm,
            word(&self.role),
            self.base,
            self.candidate,
            self.author
        );
        if let Some(digest) = &self.delegation {
            line += &format!(", allowed by the owner's delegation {digest}");
        }
        lines.push(line);
        let mut line = format!("    policy version {} is satisfied", self.policy);
        if self.extra_lines > 0 {
            line += ", and so is what the change demands on top";
        }
        lines.push(line + ":");
        lines.extend(self.runs.iter().map(|run| run.describe(self.role)));
        let is_kept = |run: &Run| run.phase == Phase::Regression;
        if self.role.is_for_ticket() && !self.runs.iter().any(is_kept) {
            let why = "the policy does not ask whether the tests from before still pass, so they \
                       may say something else now";
            lines.push(format!("    {why}"));
        }
        if let Some(tests) = &self.tests {
            tests.describe(lines);
        }
        if self.role != TaskRole::Contract {
            return;
        }
        let covered: Vec<String> = self
            .consumers
            .iter()
            .map(|c| {
                format!(
                    "{} (adapted with {}, tried at {})",
                    c.realm, c.adapted, c.tried
                )
            })
            .collect();
        lines.push(match covered.is_empty() {
            true => "    consumers covered: none, because the bundle knows of none".into(),
            false => format!("    consumers covered: {}", covered.join(", ")),
        });
    }
}
