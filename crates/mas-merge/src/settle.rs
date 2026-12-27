//! How a decision takes effect: the merge and the rejection.

use std::time::Duration;

use mas_core::{
    Claimed, Commit, Constraint, Envelope, EventKind, MetaKey, OutOpts, Space, Step, Stored,
    Template,
};
use mas_trust::{
    evaluate_with, sign_statement, verdict_statement, Audience, Evaluation, Lineage, Statement,
    TaskRole, Verifier,
};
use mas_vocab::kinds::{
    self, ContextDoc, IssueState, Obligation, ObligationState, Task, TicketState,
};
use mas_vocab::{
    task_counts, written_by_merge_actor, BlobStore, CommitId, GitError, Kind, StepExt, TemplateOf,
    Typed, VocabError, EXHAUSTED, FIRST_ROUND,
};

use crate::actor::has_moved;
use crate::blame::TEST_OUTPUT;
use crate::config::{reason, Checkpoint, Halt, Next, Outcome, Refusal};
use crate::evidence::Gathered;
use crate::plan::{provable, Plan};
use crate::rules::{newer_than, Rules};
use crate::ticket::wants_code;
use crate::waiting::lets_pass;
use crate::{MergeActor, MergeError};

/// Longest explanation put into a rejection and into the next brief.
const MAX_DETAIL: usize = 16 * 1024;

/// How often a rejection that is not the patch's fault opens the same round again. Then it
/// counts like any other, so that nothing goes on for ever.
const UNCOUNTED: usize = 20;
/// Reasons after which this actor does not put the work out again.
const NOTHING_FOLLOWS: [&str; 5] = [
    reason::ALREADY_REMOVED,
    reason::DEPENDENCY_WITHDRAWN,
    reason::TICKET_WITHDRAWN,
    // The job has to begin anew, with tests.
    reason::TESTS_DO_NOT_APPLY,
    reason::NOT_IN_POLICY,
];
/// Most of a rejected diff passed on to the next round.
const MAX_DIFF: usize = 16 * 1024;
/// What the next round learns of a patch by somebody whose work the realm does not accept, beside
/// the reason. The next agent works for somebody else and would take what is quoted for the merge
/// actor's words; even the name of a file can hold instructions.
const NOTHING_PASSED_ON: &str =
    "what was offered did not come from somebody whose work this realm \
     accepts for this task, so nothing of it is passed on.";
/// Name of the document with a rejected diff.
const REJECTED_PATCH: &str = "rejected patch";

/// Attempts at a step that depends on tuples others may change meanwhile.
const TRIES: u32 = 20;
const TRY_AGAIN: Duration = Duration::from_millis(25);

/// Cuts a text to at most `max` bytes.
pub(crate) fn cut(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// Appends an `out` without a dedup key.
///
/// The kernel lets every merge actor write these kinds, under any key, and what it finds
/// under a key it keeps. So another realm's actor could occupy ours, and a verdict or record
/// of our own that lost its standing would shut out its replacement. Instead, steps
/// make sure by guards that there is nothing by *this* principal yet that counts.
pub(crate) fn out_undeduped<T: Kind>(
    step: Step,
    space: &str,
    item: &T,
) -> Result<Step, VocabError> {
    Ok(step.out_with(item.to_tuple(space)?, OutOpts::new()))
}

pub(crate) fn by(author: &str, template: impl Into<Template>) -> Template {
    template.into().meta(MetaKey::Author, author)
}

/// Makes a step depend on the rules being still in force.
fn unchanged(step: Step, rules: &Rules) -> Step {
    let guards = rules.unchanged.iter().cloned();
    guards.fold(step, Step::guard)
}

/// The tuple of a kind that a commit created, as the space stamped it.
pub(crate) fn stored<T: Kind>(commit: &Commit) -> Option<Typed<T>> {
    let outs = commit.outs.iter().filter(|o| o.created);
    let mut outs = outs.filter(|o| o.tuple.tuple.kind == T::KIND);
    outs.find_map(|o| Typed::try_from(o.tuple.clone()).ok())
}

/// Whether `record` is this actor's valid record of what `intent` announced.
fn records_intent(
    record: &Typed<kinds::MergeRecord>,
    intent: &kinds::MergeIntent,
    identity: &str,
    verifier: &Verifier,
) -> bool {
    record.envelope.author == identity
        && (&record.contract, &record.target, record.role)
            == (&intent.contract, &intent.target, intent.role)
        && record.candidate == intent.candidate
        && record.verify(verifier).is_ok()
}

/// A task to put out again.
struct Again<'a> {
    task: &'a Task,
    /// Whether the rejection uses up a round.
    counts: bool,
    reason: &'a str,
    detail: &'a str,
    /// Whether the patch came from somebody the realm accepts work from.
    accepted: bool,
    context: &'a [ContextDoc],
    at_last: Option<&'a str>,
    /// See [`Refusal::is_last`].
    is_last: bool,
    /// The commit to begin with.
    hint: &'a Option<CommitId>,
}

impl<S: Space, B: BlobStore> MergeActor<S, B> {
    /// First phase: verdict and intent, provided the lease is held, nothing blocks and the
    /// rules are still the same. `None` if they are not, so that all has to be looked at
    /// again. Replaces the intent of a former decision, unless that was the very same one:
    /// then it stays, with its verdict, however often it is made again.
    pub(crate) async fn decide(
        &self,
        rules: &Rules,
        (held, former): (Option<&Claimed>, Option<&Typed<kinds::MergeIntent>>),
        patch: &Typed<kinds::Patch>,
        plan: &Plan,
        evaluation: &Evaluation,
        candidate: &CommitId,
    ) -> Result<Option<Typed<kinds::MergeIntent>>, Halt> {
        let space = &self.config.space;
        let intent = kinds::MergeIntent {
            realm: patch.realm.clone(),
            contract: patch.contract.clone(),
            target: patch.target.clone(),
            base: plan.base.clone(),
            candidate: candidate.clone(),
            role: patch.role,
            patch: patch.id(),
            task: patch.task.clone(),
        };
        let contract = &patch.contract;
        let mut same = by(
            &rules.identity,
            kinds::MergeIntent::template_in(space)
                .realm(&patch.realm)
                .candidate(candidate),
        );
        if let Some(former) = former {
            let id = i64::try_from(former.id()).unwrap_or(i64::MAX);
            same = same.meta(MetaKey::Id, Constraint::Ne(id.into()));
        }
        let mut blocking: Vec<(Template, String)> = vec![(
            same,
            format!("candidate {candidate} is being merged for another patch"),
        )];
        // Those of a ticket are for people to see to, and keep nobody from merging the rest.
        if !patch.role.is_for_ticket() {
            let problems = self.blocking_problems(patch).await?;
            let open = |problem| (problem, format!("a problem is open for {contract}"));
            blocking.extend(problems.into_iter().map(open));
        }
        if let Some(last) = plan.last_dependency {
            let dependencies = kinds::Dependency::template_in(space).contract(contract);
            blocking.push((
                newer_than(dependencies, last),
                format!("another realm has declared that it depends on {contract}"),
            ));
        }
        if patch.role == TaskRole::Contract {
            // The flow rule checks these before it issues the task, but a patch can be
            // offered without one, and either can come up while the task is worked on.
            let obligations = Obligation::template_in(space)
                .contract(contract)
                .target(&patch.target)
                .state(ObligationState::BLOCKING);
            let questions = kinds::Question::template_in(space)
                .contract(contract)
                .state(IssueState::Open);
            blocking.push((
                obligations.into(),
                format!("an unproven obligation is open for {contract}"),
            ));
            blocking.push((
                questions.into(),
                format!("a question is open for {contract}"),
            ));
        }
        let mut step = Step::new();
        if let Some(claimed) = held {
            step = step.guard(claimed.holds());
        }
        for (template, _) in &blocking {
            step = step.absent(template.clone());
        }
        step = plan.rest_on_ticket(step);
        let verdict = self.verdict(rules, plan, evaluation, candidate)?;
        let stands = match former {
            Some(former) if former.item == intent => self.is_given(rules, &verdict).await?,
            _ => false,
        };
        if let Some(former) = former {
            step = if stands {
                step.read(former.this())
            } else {
                step.take(former.this())
            };
        }
        step = if stands {
            unchanged(step, rules)
        } else {
            let step = self.out_verdict(step, rules, &verdict).await?;
            out_undeduped(step, space, &intent)?
        };
        let Some(commit) = self.space.step(&step, Duration::ZERO).await? else {
            for (template, why) in blocking {
                let Some(there) = self.space.rd(&template, Duration::ZERO).await? else {
                    continue;
                };
                // One that does not block may have come up just now.
                let problem = Typed::<kinds::Problem>::try_from(there);
                if !problem.is_ok_and(|problem| lets_pass(&problem, patch)) {
                    return Err(Halt::Defer(why));
                }
            }
            return Ok(None);
        };
        if stands {
            return Ok(former.cloned());
        }
        self.check_verdict(rules, &commit)?;
        let intent = stored::<kinds::MergeIntent>(&commit);
        // The reconciler only believes intents of this principal, so without this a crash
        // from here on could not be repaired.
        match intent.filter(|i| i.envelope.author == rules.identity) {
            Some(intent) => Ok(Some(intent)),
            None => {
                let why = "the merge intent is not in the space under this actor's name";
                Err(MergeError::NotReady(why.into()).into())
            }
        }
    }

    /// What an evaluation comes to, signed.
    pub(crate) fn verdict(
        &self,
        rules: &Rules,
        plan: &Plan,
        evaluation: &Evaluation,
        candidate: &CommitId,
    ) -> Result<kinds::Verdict, Halt> {
        let (context, lineage) = (&plan.context, &plan.context.lineage);
        let statement = verdict_statement(&rules.policy, context, evaluation)?;
        Ok(kinds::Verdict {
            realm: context.realm.clone(),
            contract: lineage.contract.clone(),
            target: lineage.target.clone(),
            subject: candidate.clone(),
            satisfied: evaluation.satisfied,
            envelope: sign_statement(&statement, &self.key)?,
            evaluation: serde_json::to_value(evaluation).unwrap_or_default(),
        })
    }

    /// Whether this actor has given exactly this verdict before and it still counts. The
    /// same statement signed with the same key is the same envelope.
    async fn is_given(&self, rules: &Rules, verdict: &kinds::Verdict) -> Result<bool, MergeError> {
        let given = kinds::Verdict::template_in(&self.config.space)
            .realm(&verdict.realm)
            .subject(&verdict.subject);
        let given = self.all(&given).await?;
        Ok(given.iter().any(|g| {
            g.envelope.author == rules.identity
                && g.item.envelope == verdict.envelope
                && g.verify(&rules.verifier).is_ok()
        }))
    }

    /// Adds the verdict to a step, on condition that the rules it goes by are still in force
    /// and that no other instance of this actor was faster.
    pub(crate) async fn out_verdict(
        &self,
        mut step: Step,
        rules: &Rules,
        verdict: &kinds::Verdict,
    ) -> Result<Step, MergeError> {
        let space = &self.config.space;
        // There may be one from an attempt whose intent was withdrawn, or by a key that has
        // been revoked. It stays, as history, and the new one stands beside it.
        let earlier = kinds::Verdict::template_in(space)
            .realm(&verdict.realm)
            .subject(&verdict.subject);
        let (_, last) = self.all_seen(&earlier).await?;
        step = step.absent(by(&rules.identity, newer_than(earlier, last)));
        Ok(out_undeduped(unchanged(step, rules), space, verdict)?)
    }

    /// Nothing may be pushed on a verdict that others will not accept.
    fn check_verdict(&self, rules: &Rules, commit: &Commit) -> Result<(), MergeError> {
        match stored::<kinds::Verdict>(commit) {
            Some(verdict) => Ok(verdict.verify(&rules.verifier).map(drop)?),
            None => Err(MergeError::NotReady(
                "the space did not store the verdict".into(),
            )),
        }
    }

    /// `None` if there is a valid verdict for what an intent announces, or else what is wrong
    /// with those of this actor.
    pub(crate) async fn unvouched(
        &self,
        rules: &Rules,
        intent: &kinds::MergeIntent,
    ) -> Result<Option<String>, MergeError> {
        let verdicts = kinds::Verdict::template_in(&self.config.space)
            .realm(&intent.realm)
            .subject(&intent.candidate)
            .contract(&intent.contract)
            .target(&intent.target)
            .satisfied(true);
        let verdicts = self.all(&verdicts).await?;
        let mut why = format!("no valid verdict on candidate {}", intent.candidate);
        for verdict in &verdicts {
            match verdict.verify(&rules.verifier) {
                Ok(_) => return Ok(None),
                Err(e) if verdict.envelope.author == rules.identity => {
                    why.push_str(&format!("; verdict tuple {}: {e}", verdict.id()));
                }
                Err(_) => {}
            }
        }
        Ok(Some(why))
    }

    /// Judges a candidate anew that is in the branch already, on an intent of this actor
    /// whose verdict has lost its standing. The author is not judged again: that was done
    /// before the branch moved and cannot be undone by leaving the merge unrecorded.
    ///
    /// Does not wait for evidence. What is missing is asked for and used by a later pass.
    pub(crate) async fn vouch_again(
        &self,
        rules: &Rules,
        intent: &Typed<kinds::MergeIntent>,
        held: Option<&Claimed>,
    ) -> Result<(), Halt> {
        let patch = match held {
            Some(c) => Some(c.tuple.clone()),
            None => self.former_patch(intent.patch).await?,
        };
        let Some(patch) = patch else {
            let why = format!("patch {} is nowhere to be found", intent.patch);
            return Err(Halt::Defer(why));
        };
        let patch = Typed::<kinds::Patch>::try_from(patch)?;
        let commits = (&intent.base, &intent.candidate);
        let plan = self.plan(rules, &patch, commits, true).await?;
        let (found, none) = self.gather(rules, plan.questions(), &[]).await?;
        self.wait_for(rules, &patch, intent.patch, true, [&found, &none])
            .await?;
        if let Some(halt) = self.quarrel(rules, &found, &Gathered::default()).await? {
            return Err(halt);
        }
        if !found.unproven.is_empty() {
            for (request, _) in &found.unproven {
                self.ask(request).await?;
            }
            return Err(Halt::Defer(found.missing()));
        }
        self.waits_no_more(intent.patch).await?;
        let statements = found.statements();
        let evaluation = evaluate_with(&rules.policy, &plan.extra, &plan.context, &statements);
        if !evaluation.satisfied {
            let why = evaluation.explain();
            return Err(self.not_vouched(rules, intent, &plan, &found, why).await?);
        }
        let mut step = Step::new().read(intent.this());
        if let Some(claimed) = held {
            step = step.guard(claimed.holds());
        }
        let verdict = self.verdict(rules, &plan, &evaluation, &intent.candidate)?;
        let step = self.out_verdict(step, rules, &verdict).await?;
        match self.space.step(&step, Duration::ZERO).await? {
            Some(commit) => Ok(self.check_verdict(rules, &commit)?),
            None => Err(Halt::Defer(
                "the rules changed while the merge was judged again".into(),
            )),
        }
    }

    /// Rejects the patch of an intent because the branch went elsewhere, and withdraws the
    /// intent.
    pub(crate) async fn overtaken(
        &self,
        rules: &Rules,
        intent: &Typed<kinds::MergeIntent>,
        held: Option<&Claimed>,
        head: &CommitId,
    ) -> Result<Outcome, MergeError> {
        let detail = format!(
            "the branch moved from {} to {head} before the patch could land",
            intent.base
        );
        let patch = match held {
            Some(c) => Some(c.tuple.clone()),
            None => self.former_patch(intent.patch).await?,
        };
        let why = Refusal::new(reason::STALE_BASE, detail);
        self.reject(rules, held, Some(intent), patch.as_ref(), why)
            .await
    }

    /// Second and third phase, for an intent with a valid verdict: advances the branch
    /// unless that has happened, and records it. If the branch went elsewhere, rejects the
    /// patch and withdraws the intent. For a ticket both stay, and the next attempt judges the
    /// patch anew.
    pub(crate) async fn land(
        &self,
        rules: &Rules,
        intent: &Typed<kinds::MergeIntent>,
        held: Option<&Claimed>,
    ) -> Result<Outcome, MergeError> {
        let realm = &rules.realm;
        let advance = self.git.advance_branch(
            &realm.repo_url,
            &realm.branch,
            &intent.base,
            &intent.candidate,
        );
        match self.bounded(advance).await {
            Ok(_) => {}
            Err(GitError::BranchMoved {
                actual: Some(head), ..
            }) => {
                // Somebody may have built on the candidate before its merge was recorded.
                let built_on = self.git.contains(&realm.repo_url, &head, &intent.candidate);
                if !self.bounded(built_on).await? {
                    if intent.role.is_for_ticket() {
                        let why = has_moved(&intent.base, &head);
                        return Ok(Outcome::Deferred { why });
                    }
                    return self.overtaken(rules, intent, held, &head).await;
                }
            }
            Err(e) => return Err(e.into()),
        }
        self.checkpoint(Checkpoint::Pushed)?;
        self.record(rules, intent, held).await
    }

    async fn record(
        &self,
        rules: &Rules,
        intent: &Typed<kinds::MergeIntent>,
        held: Option<&Claimed>,
    ) -> Result<Outcome, MergeError> {
        let statement = Statement::new(mas_trust::MergeRecord {
            audience: Audience::new(&self.config.space_id),
            realm: intent.realm.clone(),
            base: intent.base.to_string(),
            candidate: intent.candidate.to_string(),
            observed_ref: format!("refs/heads/{}", rules.realm.branch),
            role: intent.role,
            lineage: Lineage {
                contract: intent.contract.clone(),
                target: intent.target.clone(),
            },
        })?;
        let record = kinds::MergeRecord {
            realm: intent.realm.clone(),
            contract: intent.contract.clone(),
            target: intent.target.clone(),
            base: intent.base.clone(),
            candidate: intent.candidate.clone(),
            role: intent.role,
            envelope: sign_statement(&statement, &self.key)?,
            patch: intent.patch,
            task: intent.task.clone(),
        };
        let space = &self.config.space;
        let own = by(
            &rules.identity,
            kinds::MergeRecord::template_in(space)
                .realm(&record.realm)
                .candidate(&record.candidate),
        );
        let merged = Outcome::Merged {
            candidate: intent.candidate.clone(),
        };
        for _ in 0..TRIES {
            let mut step = Step::new();
            if let Some(claimed) = held {
                step = step.guard(claimed.consume());
            }
            if intent.role == TaskRole::Adapt {
                // The branch has moved, so the record must be written whatever became of
                // the obligation meanwhile. If another patch exhausted it, the realm has
                // adapted all the same.
                let obligation = self.obligation(&rules.verifier, &intent.contract).await?;
                if let Some(o) = obligation.filter(|o| {
                    o.target == intent.target && ObligationState::BLOCKING.contains(&o.state)
                }) {
                    step = step.replace(&o, &o.with_state(ObligationState::Proven))?;
                }
            }
            let (records, last) = self.records(intent).await?;
            let recorded = records
                .iter()
                .any(|r| records_intent(r, intent, &rules.identity, &rules.verifier));
            if !recorded {
                step = step.absent(newer_than(own.clone(), last));
                step = out_undeduped(step, space, &record)?;
            }
            if step.guards.is_empty() {
                return Ok(merged);
            }
            if let Some(commit) = self.space.step(&step, Duration::ZERO).await? {
                let valid = |r: Typed<_>| {
                    records_intent(&r, intent, &rules.identity, &rules.verifier).then_some(())
                };
                if !recorded && stored(&commit).and_then(valid).is_none() {
                    // The intent is still there, so the reconciler comes back to it.
                    let why = "the merge record this actor wrote does not verify";
                    return Err(MergeError::NotReady(why.into()));
                }
                return Ok(merged);
            }
            tokio::time::sleep(TRY_AGAIN).await;
        }
        Err(MergeError::Contended("record the merge"))
    }

    /// Everything that calls itself a record of the intent's merge, and the last id.
    async fn records(
        &self,
        intent: &kinds::MergeIntent,
    ) -> Result<(Vec<Typed<kinds::MergeRecord>>, u64), MergeError> {
        let template = kinds::MergeRecord::template_in(&self.config.space)
            .realm(&intent.realm)
            .candidate(&intent.candidate);
        self.all_seen(&template).await
    }

    /// Whether the intent's merge is validly on record.
    pub(crate) async fn is_recorded(
        &self,
        rules: &Rules,
        intent: &kinds::MergeIntent,
    ) -> Result<bool, MergeError> {
        self.is_recorded_by(&rules.identity, rules, intent).await
    }

    /// The same for an intent that the merge actor called `identity` has made.
    pub(crate) async fn is_recorded_by(
        &self,
        identity: &str,
        rules: &Rules,
        intent: &kinds::MergeIntent,
    ) -> Result<bool, MergeError> {
        let (records, _) = self.records(intent).await?;
        let verifier = &rules.verifier;
        Ok(records
            .iter()
            .any(|r| records_intent(r, intent, identity, verifier)))
    }

    /// Turns a patch down in one step: consumes it, withdraws the intent if there is one,
    /// says why, and reopens or exhausts the work.
    ///
    /// `patch` is the tuple as it is or was; it may be unknown if the patch is gone. A patch
    /// that is neither held nor has an intent is one the space has given up.
    pub(crate) async fn reject(
        &self,
        rules: &Rules,
        held: Option<&Claimed>,
        intent: Option<&Typed<kinds::MergeIntent>>,
        patch: Option<&Stored>,
        why: Refusal,
    ) -> Result<Outcome, MergeError> {
        let space = &self.config.space;
        let reason = why.reason;
        let mut context = why.context;
        let accepted = match patch {
            Some(patch) => self.is_from_accepted(rules, patch, reason).await?,
            None => true,
        };
        if !accepted {
            context.clear();
        } else if let Some(patch) = patch {
            context.extend(self.rejected_diff(patch).await);
        }
        let task = match patch {
            Some(patch) => self.consumed_task(rules, &patch.envelope).await?,
            None => None,
        };
        let mut detail = cut(why.detail, MAX_DETAIL);
        if let Some(task) = task.as_ref().filter(|_| why.until_closed.is_some()) {
            let known = self.nothing_to_adapt_known(rules, task).await?.0;
            let key = known.map_or_else(|| kinds::Problem::nothing_to_adapt(task), |p| p.item.key);
            detail.push_str(&format!(", see problem {key}"));
        }
        let id = patch
            .map(Stored::id)
            .or(intent.map(|i| i.patch))
            .unwrap_or_default();
        let rejection = kinds::Rejection {
            realm: self.config.realm.clone(),
            reason: reason.into(),
            patch: id,
            // Not the one the patch names: that is up to whoever offers it, and rejections are
            // counted by this.
            task: task
                .as_ref()
                .map_or(mas_vocab::NONE.into(), kinds::Task::key),
            detail: detail.clone(),
        };
        let hint = match &task {
            Some(task) if !NOTHING_FOLLOWS.contains(&reason) => {
                self.to_begin_with(rules, task).await
            }
            _ => None,
        };
        let counts = match (&task, patch) {
            (Some(task), Some(patch)) => {
                let free = why.is_free || self.is_free(rules, task, patch, reason).await?;
                !free || self.has_been_free_too_often(rules, task).await?
            }
            _ => true,
        };

        for _ in 0..TRIES {
            let mut step = Step::new();
            if let Some(claimed) = held {
                step = step.guard(claimed.consume());
            }
            if let Some(intent) = intent {
                step = step.take(intent.this());
            }
            if held.is_none() {
                let (done, last) = self.is_rejected(rules, id).await?;
                if done {
                    break;
                }
                let another = self.rejections().patch(id);
                step = step.absent(by(&rules.identity, newer_than(another, last)));
            }
            step = out_undeduped(step, space, &rejection)?;
            let mut next = Next::Nothing;
            if let Some(task) = &task {
                let again = Again {
                    task,
                    counts,
                    reason,
                    detail: &detail,
                    accepted,
                    context: &context,
                    at_last: why.at_last.as_deref(),
                    is_last: why.is_last,
                    hint: &hint,
                };
                (step, next) = self.follow_up(rules, step, again).await?;
                if let Some(text) = why.until_closed.as_ref().filter(|_| next != Next::Nothing) {
                    step = self.out_until_closed(rules, step, task, text).await?;
                }
            }
            if self.space.step(&step, Duration::ZERO).await?.is_some() {
                return Ok(Outcome::Rejected {
                    reason: reason.into(),
                    detail,
                    next,
                });
            }
            tokio::time::sleep(TRY_AGAIN).await;
        }
        Err(MergeError::Contended("reject the patch"))
    }

    /// Adds to a step the problem that keeps anybody from working on a task, unless it is there.
    async fn out_until_closed(
        &self,
        rules: &Rules,
        step: Step,
        task: &Task,
        text: &str,
    ) -> Result<Step, MergeError> {
        let (known, newer) = self.nothing_to_adapt_known(rules, task).await?;
        if known.is_some() {
            return Ok(step);
        }
        let problem = kinds::Problem {
            key: kinds::Problem::nothing_to_adapt(task),
            state: IssueState::Open,
            text: text.to_owned(),
        };
        Ok(out_undeduped(
            step.absent(newer),
            &self.config.space,
            &problem,
        )?)
    }

    /// The open problem of this actor that there is nothing to adapt, whichever round it is from:
    /// others may have used up rounds meanwhile. And what matches a newer one.
    async fn nothing_to_adapt_known(
        &self,
        rules: &Rules,
        task: &Task,
    ) -> Result<(Option<Typed<kinds::Problem>>, Template), MergeError> {
        let any_round = kinds::Problem::nothing_to_adapt_in_any_round(task);
        let open = kinds::Problem::template_in(&self.config.space)
            .key(Constraint::Prefix(any_round))
            .state(IssueState::Open);
        let (found, last) = self.all_seen(&open).await?;
        let mut found = found.into_iter();
        let own =
            found.find(|p| p.envelope.author == rules.identity && p.is_nothing_to_adapt(task));
        Ok((own, by(&rules.identity, newer_than(open, last))))
    }

    /// Matches the rejections of patches for the realm.
    fn rejections(&self) -> TemplateOf<kinds::Rejection> {
        kinds::Rejection::template_in(&self.config.space).realm(&self.config.realm)
    }

    /// Whether this actor has turned the patch down, and the id of the last tuple that says
    /// so, whether it counts or not.
    pub(crate) async fn is_rejected(
        &self,
        rules: &Rules,
        patch: u64,
    ) -> Result<(bool, u64), MergeError> {
        let (found, last) = self.all_seen(&self.rejections().patch(patch)).await?;
        let own = |r: &Typed<kinds::Rejection>| {
            written_by_merge_actor(&rules.verifier, &r.envelope, &r.realm)
        };
        Ok((found.iter().any(own), last))
    }

    /// The commit that work on a task put out again begins with, if that can be told now: the
    /// head of the branch, and for code the one with the tests on top.
    async fn to_begin_with(&self, rules: &Rules, task: &Task) -> Option<CommitId> {
        let head = self.head(rules).await.ok()?;
        if task.role != TaskRole::Code {
            return Some(head);
        }
        let tests = self.tests_on(rules, &task.contract, &task.target, &head);
        tests.await.ok().map(|tests| tests.candidate.commit)
    }

    /// Whether a rejection uses up no round. That is so if the branch has moved on, if the
    /// space gave the patch up, if there was nothing to adapt, or if somebody who has no
    /// business in the realm offered it: any agent may claim any task, and must not be able to
    /// use up the work of others.
    async fn is_free(
        &self,
        rules: &Rules,
        task: &Task,
        patch: &Stored,
        why: &str,
    ) -> Result<bool, MergeError> {
        Ok(match why {
            reason::STALE_BASE
            | reason::GIVEN_UP
            | reason::BAD_SIGNATURE
            | reason::NOTHING_TO_ADAPT => true,
            reason::AUTHOR_NOT_ADMITTED => {
                let author = patch.tuple.get_str("author").unwrap_or_default();
                author != rules.realm.owner
                    && (task.role.is_for_ticket()
                        || self.delegations(rules, author).await?.0.is_empty())
            }
            _ => false,
        })
    }

    /// See [`UNCOUNTED`].
    async fn has_been_free_too_often(
        &self,
        rules: &Rules,
        task: &Task,
    ) -> Result<bool, MergeError> {
        let mut earlier = self.all(&self.rejections().task(task.key())).await?;
        earlier.retain(|r| written_by_merge_actor(&rules.verifier, &r.envelope, &r.realm));
        Ok(earlier.len() >= UNCOUNTED)
    }

    /// Whether a rejected patch is work of somebody the realm accepts work from. Not every reason
    /// says so: some are found before the author is looked at.
    async fn is_from_accepted(
        &self,
        rules: &Rules,
        patch: &Stored,
        why: &str,
    ) -> Result<bool, MergeError> {
        if reason::OF_STRANGERS.contains(&why) {
            return Ok(false);
        }
        let Ok(patch) = Typed::<kinds::Patch>::try_from(patch.clone()) else {
            return Ok(false);
        };
        if patch.verify(&rules.verifier).is_err() {
            return Ok(false);
        }
        match self.admit_author(rules, &patch, &[]).await {
            Ok(()) => Ok(true),
            Err(Halt::Fail(e)) => Err(e),
            Err(_) => Ok(false),
        }
    }

    /// The diff of a patch, for whoever tries again.
    async fn rejected_diff(&self, patch: &Stored) -> Option<ContextDoc> {
        let digest = patch.tuple.get_str("diff")?.parse().ok()?;
        let diff = self.blobs().get(&digest).await.ok()?;
        let diff = String::from_utf8(diff.to_vec()).ok()?;
        let whole = diff.len() <= MAX_DIFF;
        let shown = cut(diff, MAX_DIFF);
        Some(ContextDoc {
            name: REJECTED_PATCH.into(),
            content: format!(
                "What was offered last and turned down{}. The workspace does not contain it.\n\n\
                 {shown}",
                if whole { "" } else { " (only its beginning)" }
            ),
        })
    }

    /// Adds to a rejection step what becomes of the task.
    async fn follow_up(
        &self,
        rules: &Rules,
        mut step: Step,
        again: Again<'_>,
    ) -> Result<(Step, Next), MergeError> {
        let Again {
            task,
            counts,
            reason,
            detail,
            accepted,
            context,
            at_last,
            is_last,
            hint,
        } = again;
        let space = &self.config.space;
        if NOTHING_FOLLOWS.contains(&reason) {
            return Ok((step, Next::Nothing));
        }
        if task.role.is_for_ticket() {
            // The flow rules end what is out by now, but not what comes later.
            match self.ticket(rules, &task.contract).await? {
                Some(ticket) if ticket.state != TicketState::Open => {
                    return Ok((step, Next::Nothing));
                }
                Some(ticket) => step = step.read(ticket.this()),
                None => {}
            }
            match self.job(&task.contract, &task.target).await? {
                Some(job) if wants_code(&job, &task.realm) => step = step.read(job.this()),
                _ => return Ok((step, Next::Nothing)),
            }
        }
        let obligation = match task.role {
            TaskRole::Adapt => self.obligation(&rules.verifier, &task.contract).await?,
            _ => None,
        };
        if let Some(o) = &obligation {
            // In another round, the work goes on without this patch: a sibling of it, or
            // somebody else, has taken it there.
            if o.target != task.target || !provable(o.state) || o.round != task.round {
                return Ok((step, Next::Nothing));
            }
        }
        let is_last = is_last && task.round > FIRST_ROUND;
        if counts && (is_last || task.round >= self.config.max_rounds) {
            if task.role.is_for_ticket() {
                // The flow rules go by the rejection. They raise one problem, for the job.
                return Ok((step, Next::Exhausted));
            }
            if let Some(o) = &obligation {
                step = step.replace(o, &o.with_state(ObligationState::Exhausted))?;
            }
            let slug = format!("{EXHAUSTED}{}", task.key());
            let round = match task.round >= self.config.max_rounds {
                true => "its last round".to_owned(),
                false => format!("round {}, and there is no other for now", task.round),
            };
            let problem = kinds::Problem {
                key: kinds::Problem::key_for(&task.contract, &slug),
                state: IssueState::Open,
                text: format!(
                    "Task {} was rejected in {round} ({reason}).{}\n{detail}",
                    task.key(),
                    at_last.map_or_else(String::new, |more| format!(" {more}")),
                ),
            };
            // Without a dedup key, under which somebody else may have put up a closed one.
            let step = out_undeduped(step, space, &problem)?;
            return Ok((step, Next::Exhausted));
        }
        let round = task.round.saturating_add(u32::from(counts));
        if let Some(o) = &obligation {
            step = if counts {
                step.replace(o, &o.with_round(round))?
            } else {
                step.read(o.this())
            };
        }
        let mut again = task.with_round(round);
        let detail = if accepted { detail } else { NOTHING_PASSED_ON };
        let rejection = ContextDoc {
            name: format!("rejection of round {}", task.round),
            content: format!("{reason}: {detail}"),
        };
        // Reasons add up, but of logs and diffs only the last are of use. A stranger's patch has
        // none, and must not cost the next agent those of others.
        again.brief.context.retain(|doc| {
            let of_patch = doc.name == REJECTED_PATCH || doc.name.starts_with(TEST_OUTPUT);
            doc.name != rejection.name && !(of_patch && accepted)
        });
        again.brief.context.push(rejection);
        again.brief.context.extend_from_slice(context);
        if hint.is_some() {
            again.base_hint.clone_from(hint);
        }
        Ok((step.out_kind(space, &again)?, Next::Reopened { round }))
    }

    /// The task that was consumed by the very step that offered the patch. Only then does
    /// a rejection leave work undone: a patch that merely names a task takes nothing away,
    /// and must not be able to multiply tasks.
    ///
    /// Nor must several patches offered by one step. One answers for the task: the first
    /// that names it, or the first of all if none does.
    ///
    /// Nor does a task count that somebody wrote whose business it is not: its brief would go
    /// out again under this actor's name.
    pub(crate) async fn consumed_task(
        &self,
        rules: &Rules,
        patch: &Envelope,
    ) -> Result<Option<Task>, MergeError> {
        let rev = patch.rev;
        let realm = &self.config.realm;
        let tasks = Task::template_in(&self.config.space).realm(realm);
        let tasks = self.happened(&tasks, rev, EventKind::Taken).await?;
        let tasks = tasks.into_iter().filter_map(|t| Typed::try_from(t).ok());
        let tasks: Vec<_> = tasks.filter(|t| task_counts(&rules.verifier, t)).collect();
        if tasks.is_empty() {
            return Ok(None);
        }
        let patches =
            Template::new(&self.config.space, kinds::Patch::KIND).eq("realm", realm.as_str());
        let mut patches = self.happened(&patches, rev, EventKind::Out).await?;
        patches.sort_by_key(Stored::id);
        let answers = |task: &Task| {
            let key = task.key();
            let naming = patches
                .iter()
                .find(|p| p.tuple.get_str("task") == Some(&key));
            naming.or(patches.first()).map(Stored::id) == Some(patch.id)
        };
        Ok(tasks.into_iter().map(|t| t.item).find(answers))
    }

    /// What happened to matching tuples in one revision.
    pub(crate) async fn happened(
        &self,
        template: &Template,
        rev: u64,
        kind: EventKind,
    ) -> Result<Vec<Stored>, MergeError> {
        // Revisions are never split, so this gets all of it.
        let batch = self
            .space
            .events(template, rev.saturating_sub(1), 1, Duration::ZERO)
            .await?;
        let events = batch.events.into_iter();
        Ok(events
            .filter(|e| e.rev == rev && e.kind == kind)
            .map(|e| e.tuple)
            .collect())
    }

    /// A patch that is no longer alive, as it was offered.
    pub(crate) async fn former_patch(&self, id: u64) -> Result<Option<Stored>, MergeError> {
        let template = Template::new(&self.config.space, kinds::Patch::KIND).id(id);
        let batch = self.space.events(&template, 0, 1, Duration::ZERO).await?;
        Ok(batch.events.into_iter().next().map(|e| e.tuple))
    }
}
