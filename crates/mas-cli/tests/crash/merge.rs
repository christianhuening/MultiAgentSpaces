//! Merge actors are killed or stopped between the phases of a merge.

use std::time::Duration;

use mas_core::EventKind;
use mas_demo::{names, CONSUMERS};
use mas_vocab::kinds::{MergeRecord, Patch, VerifyRequest};

use crate::stage::{actors, second, Setup, Stage};

fn quick() -> Setup {
    Setup {
        lease: Duration::from_secs(2),
        ..Setup::default()
    }
}

impl Stage {
    /// Kills the merge actor of a realm once its `n`-th push is under way and the branch
    /// has not moved yet. What the actor had started goes on without it: the push is then
    /// refused, or it lands.
    async fn kill_before_push(&mut self, realm: &str, n: usize, lands: bool) {
        let actor = names::merge_actor(realm);
        self.pushed(realm, "before", n).await;
        let head = self.head(realm);
        self.kill(&actor);
        if lands {
            self.let_go(realm, "hold-before");
            self.pushed(realm, "after", n).await;
        } else {
            self.hold(realm, "refuse");
            self.let_go(realm, "hold-before");
        }
        self.no_strays().await;
        if !lands {
            assert_eq!(self.head(realm), head);
            self.let_go(realm, "refuse");
        }
        assert!(!self.recorded(realm, n).await, "recorded by nobody");
        self.start(&actor);
    }

    /// Kills it when the branch has moved, but before it knows.
    async fn kill_after_push(&mut self, realm: &str, n: usize) {
        let actor = names::merge_actor(realm);
        self.pushed(realm, "after", n).await;
        self.kill(&actor);
        self.let_go(realm, "hold-after");
        self.no_strays().await;
        assert!(!self.recorded(realm, n).await, "recorded by nobody");
        self.start(&actor);
    }

    /// Whether there are `n` merge records of a realm.
    async fn recorded(&self, realm: &str, n: usize) -> bool {
        let records = self.events::<MergeRecord>().await;
        records.iter().filter(|(_, r)| r.realm == realm).count() >= n
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killed_between_verdict_and_push() {
    let mut stage = Stage::open(quick()).await;
    for realm in ["a", "b", "c", "d"] {
        stage.hold(realm, "hold-before");
    }
    actors().iter().for_each(|name| stage.start(name));
    stage.propose().await;
    stage.kill_before_push("a", 1, false).await;
    for (realm, lands) in CONSUMERS.into_iter().zip([false, true, true]) {
        stage.kill_before_push(realm, 1, lands).await;
    }
    stage
        .event::<MergeRecord>("the first merge", |_, r| r.realm == "a")
        .await;
    stage.hold("a", "hold-before");
    stage.kill_before_push("a", 2, true).await;
    stage.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killed_between_push_and_record() {
    let mut stage = Stage::open(quick()).await;
    for realm in ["a", "b", "c", "d"] {
        stage.hold(realm, "hold-after");
    }
    actors().iter().for_each(|name| stage.start(name));
    stage.propose().await;
    stage.kill_after_push("a", 1).await;
    for realm in CONSUMERS {
        // Also while it waits for the evidence, when there is no verdict yet.
        stage
            .event::<VerifyRequest>("a request", |_, r| r.realm == realm)
            .await;
        stage.restart(&names::merge_actor(realm));
        stage.kill_after_push(realm, 1).await;
    }
    stage
        .event::<MergeRecord>("the first merge", |_, r| r.realm == "a")
        .await;
    stage.hold("a", "hold-after");
    stage.kill_after_push("a", 2).await;
    stage.finish().await;
}

/// Three merge actors stop at different points for longer than their leases last. Others
/// take over, and then the first ones go on where they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_until_somebody_else_has_merged() {
    let mut stage = Stage::open(quick()).await;
    stage.hold("b", "hold-before");
    stage.hold("c", "hold-after");
    actors().iter().for_each(|name| stage.start(name));
    stage.propose().await;

    stage
        .event::<VerifyRequest>("a request", |_, r| r.realm == "d")
        .await;
    stage.freeze("merge-d");
    stage.pushed("b", "before", 1).await;
    stage.freeze("merge-b");
    stage.pushed("c", "after", 1).await;
    stage.freeze("merge-c");
    stage.let_go("b", "hold-before");
    stage.let_go("c", "hold-after");
    for realm in CONSUMERS {
        let actor = names::merge_actor(realm);
        stage.start(&second(&actor));
    }
    for realm in CONSUMERS {
        stage
            .event::<MergeRecord>("a merge by the second", |_, r| r.realm == realm)
            .await;
    }
    for realm in CONSUMERS {
        stage.thaw(&names::merge_actor(realm));
    }
    for realm in CONSUMERS {
        let expired = stage.events::<Patch>().await;
        let expired = expired
            .iter()
            .filter(|(e, p)| p.realm == realm && e.kind == EventKind::Expired);
        assert_eq!(expired.count(), 1, "{realm}");
        stage.logged(&names::merge_actor(realm), "lease").await;
    }
    stage.finish().await;
}
