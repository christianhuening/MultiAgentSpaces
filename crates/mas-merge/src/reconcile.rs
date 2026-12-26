//! Repairs merges that a crash interrupted.

use std::future::Future;
use std::time::Duration;

use mas_core::{Claimed, Space, Step, Stored, Template};
use mas_vocab::{kinds, Announced, BlobStore, Kind, Typed};
use tokio_util::sync::CancellationToken;

use crate::actor::hurry;
use crate::config::{reason, Halt, Outcome, Refusal};
use crate::rules::Rules;
use crate::settle::{by, out_undeduped, stored};
use crate::{MergeActor, MergeError, Report};

/// Most given-up patches looked at in one pass.
const DEAD: usize = 10_000;

impl<S: Space, B: BlobStore> MergeActor<S, B> {
    /// One pass over the realm's merge intents without a valid merge record. Finishes each
    /// merge whose branch has moved, decides anew where it has not, and rejects the patch
    /// where the branch went elsewhere. Then turns down the patches that the space has
    /// given up after too many lost leases, so that their tasks are not lost with them.
    ///
    /// Does not wait for evidence, or one patch would hold up all others of the realm. What
    /// is missing is asked for and used later.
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
                // Perhaps by another instance.
                self.waits_no_more(intent.patch).await?;
                continue;
            }
            let patch = Template::new(&self.config.space, kinds::Patch::KIND).id(intent.patch);
            let outcome = match self.space.rd(&patch, Duration::ZERO).await? {
                Some(_) => {
                    let lease = self.config.lease;
                    let claimed = self.space.claim(&patch, lease, Duration::ZERO).await?;
                    // Leased by a merge in progress, or still backing off.
                    let Some(claimed) = claimed else { continue };
                    let work = self.resolve(&rules, intent, Some(&claimed), Duration::ZERO);
                    self.under_lease(&claimed, cancel, work).await?
                }
                None => {
                    // The patch goes together with either the record or the intent.
                    let gone = self.space.rd(&intent.this(), Duration::ZERO).await?;
                    if gone.is_none() || self.is_recorded(&rules, intent).await? {
                        continue;
                    }
                    let work = self.resolve(&rules, intent, None, Duration::ZERO);
                    without_lease(cancel, work).await?
                }
            };
            self.decided(intent.patch, &outcome, cancel).await;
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
            if self.is_rejected(&rules, id).await?.0 {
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
        self.close_what_is_over(&rules).await?;
        self.take_leftovers(&rules).await?;
        Ok(reports)
    }

    /// The realm's intents, as far as this principal made them. Puts those back that somebody
    /// else took: without its intent, a merge that has landed would look like a commit of
    /// somebody else's.
    pub(crate) async fn intents(
        &self,
        rules: &Rules,
    ) -> Result<Vec<Typed<kinds::MergeIntent>>, MergeError> {
        let (space, realm) = (&self.config.space, &self.config.realm);
        let announced = Announced::read(&self.space, space, &rules.verifier, Some(realm)).await?;
        let mut intents = Vec::new();
        for Announced {
            intent, is_there, ..
        } in announced
        {
            if intent.envelope.author != rules.identity {
                continue;
            }
            if is_there {
                intents.push(intent);
                continue;
            }
            tracing::warn!(id = intent.id(), "somebody else took a merge intent");
            let same = kinds::MergeIntent::template_in(space)
                .realm(realm)
                .candidate(&intent.candidate);
            let step = Step::new().absent(by(&rules.identity, same));
            let step = out_undeduped(step, space, &intent.item)?;
            // Otherwise another instance has done it just now.
            if let Some(commit) = self.space.step(&step, Duration::ZERO).await? {
                intents.extend(stored(&commit));
            }
        }
        Ok(intents)
    }

    /// Finishes the merge an intent announced, or decides on the patch anew if nothing has
    /// come of the intent yet. Then it waits for evidence as long as `patience` says.
    ///
    /// If the branch went elsewhere, that is the end of the patch, unless it is for a ticket:
    /// that is judged anew on what the branch is now.
    pub(crate) async fn resolve(
        &self,
        rules: &Rules,
        intent: &Typed<kinds::MergeIntent>,
        held: Option<&Claimed>,
        patience: Duration,
    ) -> Result<Outcome, MergeError> {
        let realm = &rules.realm;
        let head = self.head(rules).await?;
        let is_there = head == intent.base;
        if !is_there {
            let landed = self.git.contains(&realm.repo_url, &head, &intent.candidate);
            if self.bounded(landed).await? {
                return self.complete(rules, intent, held).await;
            }
        }
        let for_ticket = intent.role.is_for_ticket();
        if is_there || for_ticket {
            // It may be long since the decision, and what it rests on may be different now:
            // keys, consumers' branches, questions.
            let given_up;
            let patch = match held {
                Some(claimed) => Some(&claimed.tuple),
                None => {
                    given_up = self.given_up(intent.patch).await?;
                    given_up.as_ref()
                }
            };
            if let Some(patch) = patch {
                return self
                    .settle(rules, patch, held, Some(intent), patience)
                    .await;
            }
            if for_ticket {
                return self.lost(rules, intent).await;
            }
            let mut why = format!(
                "patch {} is gone, and the branch is where it was",
                intent.patch
            );
            let step = Step::new().take(intent.this());
            if self.space.step(&step, Duration::ZERO).await?.is_some() {
                why.push_str("; the merge intent was withdrawn");
            }
            return Ok(Outcome::Deferred { why });
        }
        self.overtaken(rules, intent, held, &head).await
    }

    /// Withdraws an intent for a ticket whose patch is gone and not in the branch either, and
    /// has the work done again.
    async fn lost(
        &self,
        rules: &Rules,
        intent: &Typed<kinds::MergeIntent>,
    ) -> Result<Outcome, MergeError> {
        let patch = self.former_patch(intent.patch).await?;
        let why = Refusal::new(
            reason::GIVEN_UP,
            "the patch is gone from the space, and the branch does not have it",
        );
        self.reject(rules, None, Some(intent), patch.as_ref(), why)
            .await
    }

    /// Whether the branch contains by now what an intent announced.
    pub(crate) async fn has_landed(
        &self,
        rules: &Rules,
        intent: &kinds::MergeIntent,
    ) -> Result<bool, MergeError> {
        let realm = &rules.realm;
        let head = self.git.branch_head(&realm.repo_url, &realm.branch);
        match self.bounded(head).await? {
            Some(head) if head != intent.base => {
                let landed = self.git.contains(&realm.repo_url, &head, &intent.candidate);
                Ok(self.bounded(landed).await?)
            }
            _ => Ok(false),
        }
    }

    /// Finishes a merge that is in the branch already.
    pub(crate) async fn complete(
        &self,
        rules: &Rules,
        intent: &Typed<kinds::MergeIntent>,
        held: Option<&Claimed>,
    ) -> Result<Outcome, MergeError> {
        // Only the paperwork is missing. If the key that signed the verdict has lost its
        // standing since, so is the verdict.
        if let Some(mut why) = self.unvouched(rules, intent).await? {
            match self.vouch_again(rules, intent, held).await {
                Ok(()) => {}
                Err(Halt::Fail(e)) => return Err(e),
                Err(Halt::Defer(more) | Halt::Reject(Refusal { detail: more, .. })) => {
                    why.push_str(&format!(", which is in the branch already: {more}"));
                    return Ok(Outcome::Deferred { why });
                }
            }
        }
        self.land(rules, intent, held).await
    }

    /// A patch that the space has given up.
    async fn given_up(&self, id: u64) -> Result<Option<Stored>, MergeError> {
        let dead = Template::new(&self.config.space, kinds::Patch::KIND)
            .id(id)
            .dead(true);
        Ok(self.space.scan(&dead, 1).await?.tuples.pop())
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
