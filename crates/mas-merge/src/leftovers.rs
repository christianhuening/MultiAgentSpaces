//! Requests that nobody waits for any more. A patch that is turned down leaves them behind, and
//! so does one that a request was not needed for in the end. A runner would do them all the same,
//! the oldest first, and those that none can do it would try again for ever.
//!
//! A request is the same tuple for all who ask the same, so what matters is not who has made it,
//! but whether anything in the space still needs it. In doubt it stays: the next pass knows more.
//! If one is taken all the same, whoever waits for it makes it again when it looks at its patch
//! anew.

use std::time::Duration;

use mas_core::{MetaKey, Space, SpaceError, Step};
use mas_trust::{Phase, TaskRole};
use mas_vocab::kinds::{Patch, VerifyRequest};
use mas_vocab::{roles, Announced, BlobStore, CommitId, Kind};

use crate::rules::{newer_than, Rules};
use crate::{MergeActor, MergeError};

/// A patch of the realm, or a merge that is not on record yet.
struct Work<'a> {
    contract: &'a str,
    target: &'a str,
    role: TaskRole,
    /// The head of the branch that it is judged for. `None` if this actor does not know which:
    /// a patch for a ticket does not say.
    base: Option<&'a CommitId>,
    /// The commit that it amounts to, if this actor knows it.
    candidate: Option<&'a CommitId>,
}

impl Work<'_> {
    /// Whether it may still need the answer to a request of its realm. It asks about its base
    /// and its candidate, and nothing else.
    fn needs(&self, own: &str, request: &VerifyRequest) -> bool {
        let about = (
            request.contract.as_str(),
            request.target.as_str(),
            request.role,
        );
        if (self.contract, self.target, self.role) != about {
            return false;
        }
        let Some(tried) = tried(own, request) else {
            return false;
        };
        let Some(base) = self.base else {
            return true;
        };
        match self.candidate {
            _ if tried == base.as_str() => true,
            Some(candidate) => tried == candidate.as_str(),
            // The base of a consumer's run is the consumer's.
            None => request.phase == Phase::ProviderVerify || request.base == *base,
        }
    }
}

/// The commit of this realm that a request is about. `None` if it is another realm's request.
fn tried<'a>(own: &str, request: &'a VerifyRequest) -> Option<&'a str> {
    if request.phase == Phase::ProviderVerify {
        // About a consumer, but asked by the realm that provides.
        let provider = request.fixture.as_ref().filter(|f| f.realm == own);
        return provider.map(|f| f.commit.as_str());
    }
    (request.realm == own).then_some(request.subject.as_str())
}

impl<S: Space, B: BlobStore> MergeActor<S, B> {
    /// Takes back the requests of merge actors about this realm that no patch of it and no merge
    /// waits for. One that a runner has is left alone, and so is one that is to rest a while; if
    /// the runner gives it back, a later pass takes it.
    pub(crate) async fn take_leftovers(&self, rules: &Rules) -> Result<(), MergeError> {
        if self.waiting().may_not_take {
            return Ok(());
        }
        let (space, own) = (&self.config.space, self.config.realm.as_str());
        let free = VerifyRequest::template_in(space).meta(MetaKey::Leased, false);
        let mut requests = self.all(&free).await?;
        requests.retain(|r| r.envelope.role == roles::MERGE_ACTOR && tried(own, r).is_some());
        if requests.is_empty() {
            return Ok(());
        }
        let patches = Patch::template_in(space).realm(own);
        let (patches, last) = self.all_seen(&patches).await?;
        {
            let mut waiting = self.waiting();
            let there = |id: &u64| patches.iter().any(|p| p.id() == *id);
            waiting.candidates.retain(|id, _| there(id));
            for patch in &patches {
                let known = waiting.candidates.get(&patch.id());
                let offered = (!patch.role.is_for_ticket()).then_some(&patch.base);
                let patch = Work {
                    contract: &patch.contract,
                    target: &patch.target,
                    role: patch.role,
                    base: known.map(|(base, _)| base).or(offered),
                    candidate: known.map(|(_, candidate)| candidate),
                };
                requests.retain(|r| !patch.needs(own, r));
            }
        }
        if requests.is_empty() {
            return Ok(());
        }
        // After the patches: one that has gone since then has its intent, or is decided on.
        for announced in Announced::read(&self.space, space, &rules.verifier, Some(own)).await? {
            let intent = announced.intent;
            let merge = Work {
                contract: &intent.contract,
                target: &intent.target,
                role: intent.role,
                base: Some(&intent.base),
                candidate: Some(&intent.candidate),
            };
            if !requests.iter().any(|r| merge.needs(own, r)) {
                continue;
            }
            // By another instance perhaps, under another name.
            let author = &intent.envelope.author;
            if !self.is_recorded_by(author, rules, &intent).await? {
                requests.retain(|r| !merge.needs(own, r));
            }
        }
        for request in requests {
            // Only if no patch has come meanwhile that asks the same.
            let newer = newer_than(Patch::template_in(space).realm(own), last);
            let step = Step::new().take(request.this()).absent(newer);
            match self.space.step(&step, Duration::ZERO).await {
                Err(e @ SpaceError::Denied { .. }) => {
                    // A space that was made before merge actors had the permission.
                    tracing::warn!(
                        "requests that nobody waits for any more stay, and runners go on with \
                         them, until the space has got its new permissions by mas reissue: {e}"
                    );
                    self.waiting().may_not_take = true;
                    return Ok(());
                }
                done => drop(done?),
            }
        }
        Ok(())
    }
}
