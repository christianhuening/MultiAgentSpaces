//! Runs that no runner can do for now. A runner that lacks something gives the request back and
//! signs nothing, which is no verdict on the patch and costs no round. But somebody has to hear
//! of it, or the patch would wait for ever.
//!
//! The problem that says so passes by itself. This actor raises it, closes it as soon as the
//! run is through or nobody waits for it any more, and nothing waits for it in between.

use std::collections::BTreeMap;
use std::time::Duration;

use mas_core::{Constraint, MetaKey, OutOpts, Range, Space, SpaceError, Step, Template};
use mas_trust::TaskRole;
use mas_vocab::kinds::{self, IssueState, Problem, VerifyRequest};
use mas_vocab::{
    is_passing, BlobStore, CommitId, GivenBack, Kind, Returned, Typed, NOTHING_TO_ADAPT,
    RUNNER_CANNOT_RUN,
};

use crate::evidence::Gathered;
use crate::rules::Rules;
use crate::settle::{by, cut, out_undeduped};
use crate::{MergeActor, MergeError};

/// Most of the reason a runner has given that is shown.
const REASON: usize = 1_000;
/// Most problems of this sort that a merge is made to pass by. Each makes its step longer.
const PASSED_BY: usize = 100;

/// What this actor waits for, by the id of the patch.
#[derive(Default)]
pub(crate) struct Waiting {
    patches: BTreeMap<u64, Wait>,
    /// By contract, which requests have been given back.
    returned: BTreeMap<String, Returned>,
    /// Whether the space has refused to let a problem go.
    refused: bool,
    /// The commits that patches amount to, each with the head of the branch it was built for, by
    /// the id of the patch.
    pub(crate) candidates: BTreeMap<u64, (CommitId, CommitId)>,
    /// Whether the space has refused to let a request go.
    pub(crate) may_not_take: bool,
}

struct Wait {
    contract: String,
    requests: Vec<VerifyRequest>,
    /// Whether the merge is in the branch already. Then it does not end with the patch tuple.
    landed: bool,
}

/// A request that is given back again and again.
struct Stuck {
    request: VerifyRequest,
    /// The patch it is for.
    patch: u64,
    back: GivenBack,
}

/// Whether an open problem does not keep a patch from being merged: it passes by itself, or it says
/// that a consumer has nothing to adapt to the version of an expand patch. The provider may have
/// left the old behaviour in where it has to be off, and then this is the patch that mends it.
pub(crate) fn lets_pass(problem: &Typed<Problem>, patch: &kinds::Patch) -> bool {
    let of_this_change = || {
        let task = problem.slug()?.strip_prefix(NOTHING_TO_ADAPT)?;
        let (task, _round) = task.rsplit_once('/')?;
        Some(task.ends_with(&format!("/{}/{}", patch.contract, patch.target)))
    };
    is_passing(problem) || patch.role == TaskRole::Expand && of_this_change() == Some(true)
}

impl<S: Space, B: BlobStore> MergeActor<S, B> {
    pub(crate) fn waiting(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Notes what a patch waits for, and tells people if no runner can do it.
    pub(crate) async fn wait_for(
        &self,
        rules: &Rules,
        patch: &kinds::Patch,
        id: u64,
        landed: bool,
        missing: [&Gathered<'_>; 2],
    ) -> Result<(), MergeError> {
        let requests = missing.into_iter().flat_map(|gathered| &gathered.unproven);
        let wait = Wait {
            contract: patch.contract.clone(),
            requests: requests.map(|(request, _)| (*request).clone()).collect(),
            landed,
        };
        self.waiting().patches.insert(id, wait);
        self.say_what_is_stuck(rules, &patch.contract).await
    }

    /// The patch is decided on, or the merge vouched for.
    pub(crate) async fn waits_no_more(&self, id: u64) -> Result<(), MergeError> {
        let wait = self.waiting().patches.remove(&id);
        if let Some(wait) = wait.filter(|wait| !wait.requests.is_empty()) {
            let rules = self.rules().await?;
            self.say_what_is_stuck(&rules, &wait.contract).await?;
        }
        Ok(())
    }

    /// Closes the problems of this sort that this actor has raised and that are over, whoever
    /// has decided on the patches meanwhile.
    pub(crate) async fn close_what_is_over(&self, rules: &Rules) -> Result<(), MergeError> {
        let mut contracts: Vec<String> = Vec::new();
        for problem in self.own_passing(rules, "").await? {
            if let Some((contract, _)) = problem.key.split_once('/') {
                if !contracts.iter().any(|known| known == contract) {
                    contracts.push(contract.to_owned());
                }
            }
        }
        for contract in contracts {
            self.say_what_is_stuck(rules, &contract).await?;
        }
        Ok(())
    }

    /// The problems of this sort that this actor has raised, about contracts with this prefix.
    async fn own_passing(
        &self,
        rules: &Rules,
        prefix: &str,
    ) -> Result<Vec<Typed<Problem>>, MergeError> {
        let open = Problem::template_in(&self.config.space)
            .key(Constraint::Prefix(prefix.into()))
            .state(IssueState::Open)
            .meta(MetaKey::Author, rules.identity.as_str());
        let mut open = self.all(&open).await?;
        open.retain(is_passing);
        Ok(open)
    }

    async fn say_what_is_stuck(&self, rules: &Rules, contract: &str) -> Result<(), MergeError> {
        // Those that are gone need nothing any more, whoever took them.
        let patches = kinds::Patch::template_in(&self.config.space)
            .realm(&self.config.realm)
            .contract(contract);
        let patches = self.all(&patches).await?;
        let mut asked: Vec<(u64, VerifyRequest)> = Vec::new();
        let all_known = {
            let mut waiting = self.waiting();
            let there = |id: &u64| patches.iter().any(|p| p.id() == *id);
            let over =
                |id: &u64, wait: &Wait| wait.contract == contract && !wait.landed && !there(id);
            waiting.patches.retain(|id, wait| !over(id, wait));
            for (id, wait) in &waiting.patches {
                if wait.contract == contract {
                    asked.extend(wait.requests.iter().map(|r| (*id, r.clone())));
                }
            }
            patches
                .iter()
                .all(|p| waiting.patches.contains_key(&p.id()))
        };
        let mut stuck = self.stuck(contract, asked).await?;
        for open in self.own_passing(rules, &format!("{contract}/")).await? {
            let slug = open.slug().unwrap_or_default();
            let realm = slug.strip_prefix(RUNNER_CANNOT_RUN).unwrap_or_default();
            // One at a time. If there is another, or the reason has changed, mas status tells.
            if stuck.remove(realm).is_some() {
                continue;
            }
            // After a restart, or beside another instance, this one may not know who waits.
            if all_known {
                self.close_passing(open).await?;
            }
        }
        for (realm, stuck) in stuck {
            let problem = self.cannot_run(contract, &realm, &stuck);
            let same = Problem::template_in(&self.config.space)
                .key(problem.key.as_str())
                .state(IssueState::Open);
            let step = Step::new().absent(by(&rules.identity, same));
            let step = out_undeduped(step, &self.config.space, &problem)?;
            self.space.step(&step, Duration::ZERO).await?;
        }
        Ok(())
    }

    /// Of these requests the ones that are given back again and again, one for each realm.
    async fn stuck(
        &self,
        contract: &str,
        asked: Vec<(u64, VerifyRequest)>,
    ) -> Result<BTreeMap<String, Stuck>, MergeError> {
        let mut stuck = BTreeMap::<String, Stuck>::new();
        if asked.is_empty() {
            return Ok(stuck);
        }
        let space = &self.config.space;
        let out = VerifyRequest::template_in(space).contract(contract);
        let out = self.all(&out).await?;
        let Some(first) = out.iter().map(|r| r.envelope.rev).min() else {
            return Ok(stuck);
        };
        // Not held across the call. Whoever comes in between reads the history once more.
        let known = self.waiting().returned.remove(contract);
        let mut returned = known.unwrap_or_default();
        returned
            .read::<VerifyRequest>(&self.space, space, contract, first)
            .await?;
        for request in out {
            let Some(back) = returned.of(request.id()) else {
                continue;
            };
            let lasted = back.last.0.saturating_sub(back.first.0);
            let lasted = Duration::from_millis(u64::try_from(lasted).unwrap_or(0));
            if back.times < self.config.stuck_tries || lasted < self.config.stuck_after {
                continue;
            }
            let Some((patch, _)) = asked.iter().find(|(_, r)| *r == request.item) else {
                continue;
            };
            let worst = stuck.get(&request.realm);
            if worst.map_or(true, |worst| worst.back.times < back.times) {
                let one = Stuck {
                    patch: *patch,
                    back: back.clone(),
                    request: request.item,
                };
                stuck.insert(one.request.realm.clone(), one);
            }
        }
        self.waiting().returned.insert(contract.into(), returned);
        Ok(stuck)
    }

    fn cannot_run(&self, contract: &str, realm: &str, stuck: &Stuck) -> Problem {
        let Stuck {
            request,
            patch,
            back,
        } = stuck;
        let minutes = back.last.0.saturating_sub(back.first.0) / 60_000;
        let since = match minutes {
            0 => String::new(),
            1 => " within a minute".into(),
            n => format!(" within {n} minutes"),
        };
        let what = format!("{:?} run of realm {realm:?}", request.phase);
        Problem {
            key: Problem::key_for(contract, &format!("{RUNNER_CANNOT_RUN}{realm}")),
            state: IssueState::Open,
            text: format!(
                "No runner can do the {what} at {} that patch #{patch} for realm {:?} waits for. It \
                 was given back {} times{since}, last by {:?} with this reason:\n\n{}\n\nSee to \
                 what is said there; the run is tried again by itself. If that is something that \
                 the patch itself has brought in and that does not exist, nobody has to do \
                 anything: once the runner has waited long enough for it, the run counts as failed, \
                 and the work gets another round. If the cause is in the branch of realm {realm:?}, \
                 its owner has to mend it there. Merges of others do not wait for this problem, but \
                 the runner spends time on each try. mas status shows the reason given last. The \
                 problem is closed by itself when the run is through or nobody waits for it any \
                 more.",
                request.subject,
                self.config.realm,
                back.times,
                back.by,
                cut(back.reason.trim().to_owned(), REASON),
            ),
        }
    }

    /// Closes a problem that is over.
    async fn close_passing(&self, open: Typed<Problem>) -> Result<(), MergeError> {
        if self.waiting().refused {
            return Ok(());
        }
        let closed = Problem {
            state: IssueState::Closed,
            text: format!(
                "{}\n\nClosed: the run is through, or nobody waits for it any more.",
                open.text
            ),
            ..open.item.clone()
        };
        let step = Step::new().take(open.this());
        let step = step.out_with(closed.to_tuple(&self.config.space)?, OutOpts::new());
        match self.space.step(&step, Duration::ZERO).await {
            Err(e @ SpaceError::Denied { .. }) => {
                // A space that was made before merge actors had the permission. The problem
                // stays until an owner closes it, which keeps nobody from anything.
                tracing::warn!("cannot close problem {}: {e}", open.key);
                self.waiting().refused = true;
                Ok(())
            }
            done => Ok(done.map(drop)?),
        }
    }

    /// The open problems with a contract that the merge of a patch has to wait for.
    pub(crate) async fn blocking_problems(
        &self,
        patch: &kinds::Patch,
    ) -> Result<Vec<Template>, MergeError> {
        let about = Problem::about(&self.config.space, &patch.contract);
        let open = self.all(&about).await?;
        let passing = open.iter().filter(|p| lets_pass(p, patch)).take(PASSED_BY);
        let mut passing: Vec<i64> = passing.filter_map(|p| i64::try_from(p.id()).ok()).collect();
        passing.sort_unstable();
        // There is no template for "none of these", so one for each gap between them.
        let mut gaps = Vec::new();
        let mut min = None;
        for id in passing {
            gaps.push(Range {
                min,
                max: Some(id.saturating_sub(1)),
            });
            min = Some(id.saturating_add(1));
        }
        gaps.push(Range { min, max: None });
        let template = Template::from(about);
        let within = |gap| template.clone().meta(MetaKey::Id, Constraint::Range(gap));
        Ok(gaps.into_iter().map(within).collect())
    }
}
