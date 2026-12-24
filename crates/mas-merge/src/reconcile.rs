//! Repairs merges that a crash interrupted.

use std::future::Future;
use std::time::Duration;

use mas_core::{Claimed, Space, Step, Template};
use mas_vocab::{kinds, BlobStore, Kind, Typed};
use tokio_util::sync::CancellationToken;

use crate::actor::hurry;
use crate::config::{reason, Halt, Outcome};
use crate::rules::Rules;
use crate::settle::Refusal;
use crate::{MergeActor, MergeError, Report};

/// Most given-up patches looked at in one pass.
const DEAD: usize = 10_000;

impl<S: Space, B: BlobStore> MergeActor<S, B> {
    /// One pass over the realm's merge intents without a valid merge record. Finishes each
    /// merge whose branch has moved, retries the advance where it has not, and rejects the
    /// patch where the branch went elsewhere. Then turns down the patches that the space has
    /// given up after too many lost leases, so that their tasks are not lost with them.
    ///
    /// An intent whose patch is leased belongs to a merge in progress, or to one whose
    /// lease has yet to run out, and is left alone. Trouble with one intent or patch is
    /// reported as [`Outcome::Deferred`] and does not keep the pass from the others.
    pub async fn reconcile(&self, cancel: &CancellationToken) -> Result<Vec<Report>, MergeError> {
        let pass = hurry(cancel, self.pass(cancel)).await;
        pass.unwrap_or(Ok(Vec::new()))
    }

    async fn pass(&self, cancel: &CancellationToken) -> Result<Vec<Report>, MergeError> {
        let rules = self.rules().await?;
        let mut reports = Vec::new();
        let intents = self.intents(&rules).await?;
        for intent in &intents {
            if cancel.is_cancelled() {
                return Ok(reports);
            }
            if self.is_recorded(&rules, intent).await? {
                continue;
            }
            let patch = Template::new(&self.config.space, kinds::Patch::KIND).id(intent.patch);
            let outcome = match self.space.rd(&patch, Duration::ZERO).await? {
                Some(_) => {
                    let lease = self.config.lease;
                    let claimed = self.space.claim(&patch, lease, Duration::ZERO).await?;
                    // Leased by a merge in progress, or still backing off.
                    let Some(claimed) = claimed else { continue };
                    let work = self.resolve(&rules, intent, Some(&claimed));
                    self.under_lease(&claimed, cancel, work).await?
                }
                None => {
                    // The patch goes together with either the record or the intent.
                    let gone = self.space.rd(&intent.this(), Duration::ZERO).await?;
                    if gone.is_none() || self.is_recorded(&rules, intent).await? {
                        continue;
                    }
                    let work = self.resolve(&rules, intent, None);
                    without_lease(cancel, work).await?
                }
            };
            reports.push(Report {
                patch: intent.patch,
                outcome,
            });
        }

        let dead = Template::new(&self.config.space, kinds::Patch::KIND)
            .eq("realm", self.config.realm.as_str())
            .dead(true);
        for patch in self.space.scan(&dead, DEAD).await?.tuples {
            if cancel.is_cancelled() {
                break;
            }
            let id = patch.id();
            // With an intent, the merge is what counts. If it is withdrawn, the next pass
            // gets here.
            if intents.iter().any(|i| i.patch == id) {
                continue;
            }
            let rejected = self.own_rejection(&rules, id);
            if self.space.rd(&rejected, Duration::ZERO).await?.is_some() {
                continue;
            }
            let why = Refusal::new(
                reason::GIVEN_UP,
                format!(
                    "{} leases on the patch ran out without a decision",
                    patch.envelope.attempt
                ),
            );
            let work = self.reject(&rules, None, None, Some(&patch), why);
            reports.push(Report {
                patch: id,
                outcome: without_lease(cancel, work).await?,
            });
        }
        Ok(reports)
    }

    /// The realm's intents, as far as this principal made them.
    pub(crate) async fn intents(
        &self,
        rules: &Rules,
    ) -> Result<Vec<Typed<kinds::MergeIntent>>, MergeError> {
        let template =
            kinds::MergeIntent::template_in(&self.config.space).realm(&self.config.realm);
        let mut intents = self.all(&template).await?;
        intents.retain(|i| i.envelope.author == rules.identity);
        Ok(intents)
    }

    /// Finishes the merge an intent announced.
    pub(crate) async fn resolve(
        &self,
        rules: &Rules,
        intent: &Typed<kinds::MergeIntent>,
        held: Option<&Claimed>,
    ) -> Result<Outcome, MergeError> {
        if self.vouched(rules, intent).await? {
            return self.land(rules, intent, held).await;
        }
        // The key that signed the verdict has lost its standing since. If the branch has not
        // moved, the patch is judged from the start; if it has, only the paperwork is missing.
        let realm = &rules.realm;
        let head = self.git.branch_head(&realm.repo_url, &realm.branch);
        let Some(head) = self.bounded(head).await? else {
            let why = format!("the repository has no branch {}", realm.branch);
            return Err(MergeError::NotReady(why));
        };
        let mut why = format!("no valid verdict on candidate {}", intent.candidate);
        if head == intent.base {
            let mut step = Step::new().take(intent.this());
            if let Some(claimed) = held {
                step = step.guard(claimed.holds());
            }
            if self.space.step(&step, Duration::ZERO).await?.is_some() {
                why.push_str("; the merge intent was withdrawn");
            }
            return Ok(Outcome::Deferred { why });
        }
        let landed = self.git.contains(&realm.repo_url, &head, &intent.candidate);
        if !self.bounded(landed).await? {
            return self.overtaken(rules, intent, held, &head).await;
        }
        match self.vouch_again(rules, intent, held).await {
            Ok(()) => self.land(rules, intent, held).await,
            Err(Halt::Fail(e)) => Err(e),
            Err(Halt::Defer(more) | Halt::Reject { detail: more, .. }) => {
                why.push_str(&format!(", which is in the branch already: {more}"));
                Ok(Outcome::Deferred { why })
            }
        }
    }
}

/// Runs work on something that cannot be leased, because its patch is gone.
async fn without_lease(
    cancel: &CancellationToken,
    work: impl Future<Output = Result<Outcome, MergeError>>,
) -> Result<Outcome, MergeError> {
    tokio::select! {
        result = work => match result {
            Err(e) if !matches!(e, MergeError::Stopped(_)) => {
                Ok(Outcome::Deferred { why: e.to_string() })
            }
            result => result,
        },
        _ = cancel.cancelled() => Ok(Outcome::Cancelled),
    }
}
