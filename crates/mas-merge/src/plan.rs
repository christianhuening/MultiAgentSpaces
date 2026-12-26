//! Which evidence a patch needs (section 11.4).

use std::collections::{BTreeMap, BTreeSet};

use mas_core::{Space, Step, Template};
use mas_trust::{
    ConsumerRef, EvaluationContext, FixtureRef, FixtureRun, Lineage, OnOff, OracleClass, Phase,
    RequireLine, Role, SubjectSelector, TaskRole, TestResult, Verifier,
};
use mas_vocab::kinds::{self, Obligation, ObligationState, VerifyRequest};
use mas_vocab::{
    decided_at, in_charge, written_by_owner, Announced, BlobStore, CommitId, Dependencies, Kind,
    KitSelector, Merges, Typed,
};

use crate::config::{reason, Halt};
use crate::rules::Rules;
use crate::MergeActor;

/// Everything needed to ask for and judge the evidence on one candidate.
pub(crate) struct Plan {
    pub requests: Vec<VerifyRequest>,
    /// What the line behind each request expects.
    pub expects: Vec<TestResult>,
    /// Id of the last dependency on the contract that was looked at, if consumers matter.
    pub last_dependency: Option<u64>,
    pub context: EvaluationContext,
    /// Lines the change adds to the policy.
    pub extra: Vec<RequireLine>,
    /// Head of the branch that the evidence is about.
    pub base: CommitId,
    /// The ticket that it is for, as it must still be when the decision is written.
    pub ticket: Option<Template>,
}

impl Plan {
    /// The requests, each with the result it must have.
    pub fn questions(&self) -> Vec<(&VerifyRequest, TestResult)> {
        let expected = self.expects.iter().copied();
        self.requests.iter().zip(expected).collect()
    }

    /// Makes a step depend on the ticket being as it was.
    pub fn rest_on_ticket(&self, step: Step) -> Step {
        match &self.ticket {
            Some(ticket) => step.read(ticket.clone()),
            None => step,
        }
    }

    /// The result a request must have.
    pub fn expected(&self, request: &VerifyRequest) -> TestResult {
        let at = self.requests.iter().position(|r| r == request);
        at.and_then(|i| self.expects.get(i))
            .copied()
            .unwrap_or(TestResult::Passed)
    }
}

/// A consumer that has adapted, as it is now.
struct Consumer {
    realm: String,
    /// Head of its branch.
    head: CommitId,
}

/// States in which an obligation can still be proven.
pub(crate) fn provable(state: ObligationState) -> bool {
    ObligationState::PROVABLE.contains(&state)
}

/// How the provider's old path is set in the runs for a line; `None` means they need no
/// fixture.
fn old_path(line: &RequireLine, role: TaskRole) -> Option<OnOff> {
    match line.fixture_old_path {
        Some(setting) => Some(setting),
        // Section 11.4: only the regression run gets the old behaviour.
        None if role == TaskRole::Adapt && line.phase != Phase::Regression => Some(OnOff::Off),
        None if role == TaskRole::Adapt => Some(OnOff::On),
        // A removal must hold even where the old behaviour could be had.
        None if line.kit.is_some() => Some(OnOff::On),
        None => None,
    }
}

/// Defers if nothing that a runner signs can satisfy the policy.
pub(crate) fn check_signers(rules: &Rules) -> Result<(), Halt> {
    let signers = &rules.policy.signers;
    if signers.threshold > 1 {
        // A request is consumed by the runner that answers it.
        return Err(Halt::Defer(format!(
            "the policy wants {} signers per line, but each request gets one answer",
            signers.threshold
        )));
    }
    if !signers.roles.contains(&Role::Runner) {
        let why = "the policy does not accept the signature of a runner";
        return Err(Halt::Defer(why.into()));
    }
    Ok(())
}

/// A deferral because of a line that no request can answer. Judging a patch by it would turn
/// down every patch, whatever its author does.
pub(crate) fn unanswerable(name: &str, why: impl std::fmt::Display) -> Halt {
    Halt::Defer(format!("{name} cannot be answered: {why}"))
}

fn not_adapted(realm: &str) -> Halt {
    Halt::Defer(format!("no valid merge record for realm {realm}"))
}

fn no_realm(name: &str) -> Halt {
    Halt::Defer(format!("no realm {name:?} written by its owner"))
}

fn unreadable(realm: &str, why: impl std::fmt::Display) -> Halt {
    Halt::Defer(format!(
        "cannot read the repository of realm {realm}: {why}"
    ))
}

/// Defers if a line does not take tests of this class.
pub(crate) fn check_oracle(
    rules: &Rules,
    name: &str,
    line: &RequireLine,
    oracle: OracleClass,
) -> Result<(), Halt> {
    let excluded = &rules.policy.independence.exclude_oracles;
    if !line.oracle.contains(&oracle) || excluded.contains(&oracle) {
        let why = format!("the policy does not accept the oracle class {oracle:?} there");
        return Err(unanswerable(name, why));
    }
    Ok(())
}

/// Every `control` line needs a `green` line (section 4.4): one whose run differs from its
/// own in nothing but the patch. This compares the runs that will be asked for.
pub(crate) fn check_pairs(controls: &[Line], greens: &[Line], role: TaskRole) -> Result<(), Halt> {
    let is_control =
        |l: &&Line| l.line.phase == Phase::Control && l.line.expect == TestResult::Failed;
    let is_green = |l: &&Line| {
        l.line.phase == Phase::Green
            && l.line.expect == TestResult::Passed
            && l.line.subject == SubjectSelector::Candidate
    };
    for control in controls.iter().filter(is_control) {
        let greens: Vec<_> = greens.iter().filter(is_green).map(|g| g.line).collect();
        let same_kit = |g: &&RequireLine| g.kit == control.line.kit;
        let same_path = |g: &RequireLine| old_path(g, role) == old_path(control.line, role);
        let why = if greens.is_empty() {
            "there is no green line for the candidate"
        } else if !greens.iter().any(same_kit) {
            "no green line is about the same kit"
        } else if !greens.iter().copied().filter(same_kit).any(same_path) {
            "no green line for that kit has the same setting of the old path"
        } else {
            continue;
        };
        return Err(unanswerable(&control.name, why));
    }
    Ok(())
}

/// Requests with what is expected of each.
pub(crate) type Requests = (Vec<VerifyRequest>, Vec<TestResult>);

/// Adds a request, or raises the runs of the one that asks for the same.
pub(crate) fn add((requests, expects): &mut Requests, new: VerifyRequest, expect: TestResult) {
    let same = requests.iter_mut().find(|r| {
        let runs = r.runs;
        **r == VerifyRequest {
            runs,
            ..new.clone()
        }
    });
    match same {
        Some(r) => r.runs = r.runs.max(new.runs),
        None => {
            requests.push(new);
            expects.push(expect);
        }
    }
}

/// A line that applies to the patch, with a name for messages.
#[derive(Clone)]
pub(crate) struct Line<'a> {
    pub name: String,
    pub line: &'a RequireLine,
}

pub(crate) fn applicable<'a>(
    what: &str,
    lines: &'a [RequireLine],
    role: TaskRole,
) -> Vec<Line<'a>> {
    let lines = lines.iter().enumerate().filter(|(_, l)| l.applies(role));
    lines
        .map(|(i, line)| Line {
            name: format!("{what} [{i}] ({:?})", line.phase),
            line,
        })
        .collect()
}

impl<S: Space, B: BlobStore> MergeActor<S, B> {
    /// Turns every applicable line of the policy and the change into requests. Defers if
    /// there is a line that evidence cannot satisfy.
    ///
    /// The commits are the head of the branch and the candidate on top. `landed` says that the
    /// branch has the candidate already, so that the obligation may be settled.
    pub(crate) async fn plan(
        &self,
        rules: &Rules,
        patch: &kinds::Patch,
        (base, candidate): (&CommitId, &CommitId),
        landed: bool,
    ) -> Result<Plan, Halt> {
        if patch.role.is_for_ticket() {
            let commits = (base, candidate);
            return self.plan_for_ticket(rules, patch, commits, landed).await;
        }
        let own = &self.config.realm;
        let (contract, target) = (&patch.contract, &patch.target);
        let Some(change) = self.change(&rules.verifier, contract, target).await? else {
            return Err(Halt::Defer(format!(
                "no change of {contract} to {target} by the owner of its provider"
            )));
        };
        let adapting = patch.role == TaskRole::Adapt;
        if !adapting && change.realm != *own {
            return Err(Halt::reject(
                reason::NOT_PROVIDER,
                format!("{contract} is provided by realm {}", change.realm),
            ));
        }
        if patch.role == TaskRole::Expand && !landed {
            let (verifier, role) = (&rules.verifier, TaskRole::Contract);
            let removed = self.merged(verifier, own, role, contract, target).await?;
            if let Some(removed) = removed {
                return Err(Halt::reject(
                    reason::ALREADY_REMOVED,
                    format!(
                        "the old behaviour of {contract} has been removed already, by {}",
                        removed.candidate
                    ),
                ));
            }
        }
        check_signers(rules)?;

        // The provider commit evidence must be about. The provider's own patches are judged
        // with the candidate as the provider.
        let mut obligation = None;
        if adapting && !landed && !self.depends(rules, contract).await? {
            return Err(Halt::reject(
                reason::DEPENDENCY_WITHDRAWN,
                format!("realm {own} does not depend on {contract} any more, by its owner's word"),
            ));
        }
        let fixture = if adapting {
            obligation = Some(if landed {
                mas_vocab::obligation_key(contract, own)
            } else {
                self.provable_obligation(&rules.verifier, patch).await?
            });
            let (verifier, role) = (&rules.verifier, TaskRole::Expand);
            let expanded = self
                .merged(verifier, &change.realm, role, contract, target)
                .await?;
            let Some(provider) = expanded else {
                return Err(Halt::Defer(format!(
                    "realm {} has not merged its expand patch",
                    change.realm
                )));
            };
            FixtureRef {
                realm: provider.realm,
                commit: provider.candidate.to_string(),
            }
        } else {
            FixtureRef {
                realm: own.clone(),
                commit: candidate.to_string(),
            }
        };
        let (consumers, last_dependency) = match patch.role {
            TaskRole::Contract => {
                let landed = landed.then_some(candidate);
                let (consumers, last) = self.consumers(rules, patch, landed).await?;
                (consumers, Some(last))
            }
            _ => (Vec::new(), None),
        };

        let extra = change.require.lines(patch.role).to_vec();
        let lines = applicable("line", &rules.policy.require, patch.role);
        let mut all = lines.clone();
        all.extend(applicable("the change's line", &extra, patch.role));
        if lines.is_empty() {
            let role = patch.role;
            let why = format!("the policy has no line for {role:?} patches");
            return Err(Halt::Defer(why));
        }
        check_pairs(&lines, &lines, patch.role)?;
        check_pairs(&all[lines.len()..], &all, patch.role)?;
        if patch.role == TaskRole::Contract {
            // Consumers' runs cannot tell a removal from a change that does nothing, and
            // the kit cannot tell whether consumers still work (section 6 step 6). Without
            // a rule for both, nothing would hold the patch to them.
            if !lines.iter().any(|l| l.line.phase == Phase::ProviderVerify) {
                let why = "the policy has no provider-verify line for contract patches";
                return Err(Halt::Defer(why.into()));
            }
            if all.len() == lines.len() {
                let why = "the change pins no kit that shows the removal";
                return Err(Halt::Defer(why.into()));
            }
        }

        let mut requests = (Vec::new(), Vec::new());
        for (i, Line { name, line }) in all.iter().enumerate() {
            if i >= lines.len() && line.kit.is_none() {
                return Err(unanswerable(name, "it pins no kit"));
            }
            let kit = self.kit(rules, &change, name, line).await?;
            let subject = match line.subject {
                SubjectSelector::Base => base,
                SubjectSelector::Candidate => candidate,
            };
            // Tests of the realm itself, as of the base.
            let request = VerifyRequest {
                realm: own.clone(),
                subject: subject.clone(),
                phase: line.phase,
                kit,
                tests_from: base.clone(),
                base: base.clone(),
                fixture: None,
                contract: contract.clone(),
                target: target.clone(),
                role: patch.role,
                obligation: obligation.clone(),
                runs: line.min_runs.max(1),
                policy: Some(rules.policy_digest.clone()),
            };
            if line.phase == Phase::ProviderVerify {
                if consumers.is_empty() {
                    return Err(unanswerable(name, "there is no consumer to verify"));
                }
                for consumer in &consumers {
                    let request = VerifyRequest {
                        realm: consumer.realm.clone(),
                        subject: consumer.head.clone(),
                        tests_from: consumer.head.clone(),
                        base: consumer.head.clone(),
                        fixture: Some(FixtureRun {
                            realm: own.clone(),
                            commit: subject.to_string(),
                            old_path: line.fixture_old_path.unwrap_or(OnOff::On),
                        }),
                        ..request.clone()
                    };
                    add(&mut requests, request, line.expect);
                }
                continue;
            }
            let fixture = old_path(line, patch.role).map(|old_path| FixtureRun {
                realm: fixture.realm.clone(),
                commit: fixture.commit.clone(),
                old_path,
            });
            add(
                &mut requests,
                VerifyRequest { fixture, ..request },
                line.expect,
            );
        }

        let context = EvaluationContext {
            space_id: self.config.space_id.clone(),
            realm: own.clone(),
            role: patch.role,
            base: base.to_string(),
            candidate: candidate.to_string(),
            patch_author: patch.author.clone(),
            obligation,
            lineage: Lineage {
                contract: contract.clone(),
                target: target.clone(),
            },
            fixture: Some(fixture),
            consumers: consumers
                .into_iter()
                .map(|r| ConsumerRef {
                    realm: r.realm,
                    commit: r.head.to_string(),
                })
                .collect(),
        };
        let (requests, expects) = requests;
        Ok(Plan {
            requests,
            expects,
            last_dependency,
            context,
            extra,
            base: base.clone(),
            ticket: None,
        })
    }

    /// Whether this realm depends on a contract, as far as its owners have said and not taken
    /// back.
    async fn depends(&self, rules: &Rules, contract: &str) -> Result<bool, crate::MergeError> {
        let (space, realm) = (&self.config.space, &self.config.realm);
        let declared = kinds::Dependency::template_in(space)
            .realm(realm)
            .contract(contract);
        let declared = self.all(&declared).await?;
        let stands =
            |d: &Typed<kinds::Dependency>| written_by_owner(&rules.verifier, &d.envelope, realm);
        if declared.iter().any(stands) {
            return Ok(true);
        }
        // Anybody may have taken it. That takes reading the history.
        let all = Dependencies::read(&self.space, space, &rules.verifier, Some(contract)).await?;
        Ok(all.in_force.iter().any(|d| d.realm == *realm))
    }

    /// Key of the obligation an adapt patch would discharge.
    async fn provable_obligation(
        &self,
        verifier: &Verifier,
        patch: &kinds::Patch,
    ) -> Result<String, Halt> {
        let found = self.obligation(verifier, &patch.contract).await?;
        let Some(obligation) = found else {
            return Err(Halt::Defer(format!(
                "no obligation to adapt to {}",
                patch.contract
            )));
        };
        if obligation.target != patch.target || !provable(obligation.state) {
            return Err(Halt::reject(
                reason::OBLIGATION_SETTLED,
                format!(
                    "the obligation is {} for target {}",
                    obligation.state, obligation.target
                ),
            ));
        }
        Ok(obligation.key())
    }

    /// The realm's obligation towards a contract. One that somebody else wrote does not
    /// count; the flow rules put the genuine one back.
    pub(crate) async fn obligation(
        &self,
        verifier: &Verifier,
        contract: &str,
    ) -> Result<Option<Typed<Obligation>>, crate::MergeError> {
        let template = Obligation::template_in(&self.config.space)
            .contract(contract)
            .realm(&self.config.realm);
        let mut found = self.all(&template).await?;
        found.retain(|o| in_charge(verifier, &o.envelope, &o.realm));
        Ok(found.pop())
    }

    /// The kit to answer a line with: the realm's own tests, or the one it pins, provided
    /// that is published by the contract's provider, which is the only sort the runner takes.
    async fn kit(
        &self,
        rules: &Rules,
        change: &kinds::Change,
        name: &str,
        line: &RequireLine,
    ) -> Result<KitSelector, Halt> {
        let (kit, oracle) = match &line.kit {
            None => (KitSelector::PreExisting, OracleClass::PreExisting),
            Some(digest) => {
                let template = kinds::TestKit::template_in(&self.config.space).digest(digest);
                // Evidence repeats only the oracle class, not whose kit it was.
                let usable = self.all(&template).await?.into_iter().any(|kit| {
                    kit.verify(&rules.verifier).is_ok()
                        && kit.oracle == OracleClass::Provider
                        && kit.realm == change.realm
                });
                if !usable {
                    let why = format!("no usable test kit {digest} by realm {}", change.realm);
                    return Err(unanswerable(name, why));
                }
                (KitSelector::Manifest(digest.clone()), OracleClass::Provider)
            }
        };
        check_oracle(rules, name, line, oracle)?;
        Ok(kit)
    }

    /// The consumers a removal is verified against, and the id of the last dependency seen.
    ///
    /// They are the realms whose owners declared the dependency and have not withdrawn it, and
    /// those with an obligation for this version. None may still have to adapt, and that
    /// somebody wrote that one has, or need not (`waived`), is not enough: each needs a merge
    /// record signed by its own merge actor.
    ///
    /// What they merged may be old by now, and later work may use the old behaviour again. So
    /// it is the heads of their branches that must work without it.
    ///
    /// If the removal has `landed`, as the given commit, it is judged by what was so when that
    /// was decided. The consumers are the realms that depended on the contract already, and
    /// those that had adapted. Whoever came later never had the old behaviour, and those that
    /// were there may need a newer version of the provider by now: see [`Self::tried`].
    async fn consumers(
        &self,
        rules: &Rules,
        patch: &kinds::Patch,
        landed: Option<&CommitId>,
    ) -> Result<(Vec<Consumer>, u64), Halt> {
        let (space, contract) = (&self.config.space, &patch.contract);
        let verifier = &rules.verifier;
        // Before the obligations: whatever is declared later is caught by a guard.
        let dependencies = Dependencies::read(&self.space, space, verifier, Some(contract)).await?;
        let last = dependencies.last;
        let consumers = match landed {
            Some(removal) => self.former(rules, patch, removal, dependencies).await?,
            None => self.present(rules, patch, dependencies).await?,
        };
        Ok((consumers, last))
    }

    /// The consumers of a removal that is still to come.
    async fn present(
        &self,
        rules: &Rules,
        patch: &kinds::Patch,
        dependencies: Dependencies,
    ) -> Result<Vec<Consumer>, Halt> {
        let (contract, target) = (&patch.contract, &patch.target);
        let verifier = &rules.verifier;
        let depend = dependencies.in_force.iter().map(|d| d.realm.clone());
        let mut realms: BTreeSet<String> = depend.collect();
        let obligations = Obligation::template_in(&self.config.space)
            .contract(contract)
            .target(target);
        for obligation in self.all(&obligations).await? {
            if !in_charge(verifier, &obligation.envelope, &obligation.realm) {
                continue;
            }
            if ObligationState::BLOCKING.contains(&obligation.state) {
                return Err(Halt::Defer(format!(
                    "realm {} still depends on the old behaviour: its obligation is {}",
                    obligation.realm, obligation.state
                )));
            }
            realms.insert(obligation.realm.clone());
        }
        let mut consumers = Vec::new();
        for realm in realms {
            let role = TaskRole::Adapt;
            let merged = self
                .merged(verifier, &realm, role, contract, target)
                .await?;
            let record = merged.ok_or_else(|| not_adapted(&realm))?;
            let head = self.head_of(rules, &realm, &record.candidate).await?;
            consumers.push(Consumer { realm, head });
        }
        Ok(consumers)
    }

    /// The consumers of a removal that is in the branch already.
    async fn former(
        &self,
        rules: &Rules,
        patch: &kinds::Patch,
        removal: &CommitId,
        dependencies: Dependencies,
    ) -> Result<Vec<Consumer>, Halt> {
        let (space, verifier) = (&self.config.space, &rules.verifier);
        let announced = Announced::read(&self.space, space, verifier, None).await?;
        let first = || announced.iter().map(|a| &a.first);
        let removed = decided_at(first(), &self.config.realm, removal).unwrap_or(u64::MAX);
        let adapted = kinds::MergeRecord::template_in(space)
            .role(TaskRole::Adapt)
            .contract(&patch.contract)
            .target(&patch.target);
        // By realm, what it has adapted with, the oldest first.
        let mut realms = BTreeMap::<String, Vec<CommitId>>::new();
        for record in Merges::sift(verifier, self.all(&adapted).await?).valid {
            let merged = decided_at(first(), &record.realm, &record.candidate);
            if merged.unwrap_or(record.envelope.rev) < removed {
                let of_it = realms.entry(record.item.realm).or_default();
                of_it.push(record.item.candidate);
            }
        }
        for dependency in dependencies.in_force {
            let since = dependencies.since.get(&dependency.id());
            if since.is_some_and(|since| *since < removed) {
                realms.entry(dependency.item.realm).or_default();
            }
        }
        let mut consumers = Vec::new();
        for (realm, adapted) in realms {
            let head = self.tried(rules, patch, removal, &realm, &adapted).await?;
            consumers.push(Consumer { realm, head });
        }
        Ok(consumers)
    }

    /// The commit of a consumer that a removal has been found to work with, of those that are
    /// in its branch and have its adaptation in them; the head if there is none. If the
    /// evidence for it does not count any more, the runner is asked for that commit again.
    async fn tried(
        &self,
        rules: &Rules,
        patch: &kinds::Patch,
        removal: &CommitId,
        name: &str,
        adapted: &[CommitId],
    ) -> Result<CommitId, Halt> {
        let newest = adapted.last().ok_or_else(|| not_adapted(name))?;
        let template = kinds::Evidence::template_in(&self.config.space)
            .realm(name)
            .phase(Phase::ProviderVerify)
            .result(TestResult::Passed)
            .contract(&patch.contract)
            .target(&patch.target)
            .fixture_realm(self.config.realm.as_str())
            .fixture_commit(Some(removal.clone()));
        let ever = rules.verifier.without_revocations();
        let mut tried = self.all(&template).await?;
        tried.retain(|e| e.verify(&ever).is_ok());
        tried.sort_by_key(|e| (e.verify(&rules.verifier).is_ok(), e.id()));
        let mut tried = tried.into_iter().rev().map(|e| e.item.request.subject);
        let Some(realm) = self.realm(&rules.verifier, name).await? else {
            // Dissolved since. There is nothing left to compare the commits with.
            return tried.next().ok_or_else(|| no_realm(name));
        };
        let head = self.head_of(rules, name, newest).await?;
        for commit in tried {
            if !self.has(&realm, &head, &commit).await? {
                continue;
            }
            for merged in adapted {
                if self.has(&realm, &commit, merged).await? {
                    return Ok(commit);
                }
            }
        }
        Ok(head)
    }

    /// Head of another realm's branch, provided it has a commit in its history.
    async fn head_of(
        &self,
        rules: &Rules,
        name: &str,
        merged: &CommitId,
    ) -> Result<CommitId, Halt> {
        let Some(realm) = self.realm(&rules.verifier, name).await? else {
            return Err(no_realm(name));
        };
        let head = self.git.branch_head(&realm.repo_url, &realm.branch);
        let head = self.bounded(head).await;
        let Some(head) = head.map_err(|e| unreadable(name, e))? else {
            return Err(Halt::Defer(format!(
                "the repository of realm {name} has no branch {}",
                realm.branch
            )));
        };
        if !self.has(&realm, &head, merged).await? {
            return Err(Halt::Defer(format!(
                "the adaptation of realm {name}, {merged}, is no longer in its branch"
            )));
        }
        Ok(head)
    }

    /// Whether a commit in a realm's repository has another one in its history.
    async fn has(
        &self,
        realm: &kinds::Realm,
        commit: &CommitId,
        earlier: &CommitId,
    ) -> Result<bool, Halt> {
        let known = (realm.repo_url.clone(), commit.clone(), earlier.clone());
        let contained = || self.contained.lock().unwrap_or_else(|e| e.into_inner());
        if commit == earlier || contained().contains(&known) {
            return Ok(true);
        }
        let has = self.git.contains(&realm.repo_url, commit, earlier);
        let has = self.bounded(has).await;
        let has = has.map_err(|e| unreadable(&realm.realm, e))?;
        if has {
            contained().insert(known);
        }
        Ok(has)
    }
}
