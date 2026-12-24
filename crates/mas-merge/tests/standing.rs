//! Keys and rules that change under way, and tuples of principals who have no say.

mod common;

use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use common::*;
use mas_core::{
    Claimed, Commit, EventBatch, Lease, Op, OutOpts, OutResult, Result, Snapshot, Space, Step,
    Stored, Template, Tuple,
};
use mas_demo::{names, CONTRACT};
use mas_kernel::Handle;
use mas_merge::{reason, Checkpoint, MergeActor, MergeConfig, MergeError, Outcome};
use mas_trust::{
    sign_statement, Audience, DsseEnvelope, KeyPair, Lineage, Phase, Role, Statement, TaskRole,
    TestResult, TrustedKey,
};
use mas_vocab::kinds::{
    Dependency, MergeIntent, MergeRecord, Obligation, ObligationState, Patch, Problem, Realm,
    Rejection, Verdict, VerifyRequest,
};
use mas_vocab::{out_kind, Kind, RepoUrl, StepExt, Typed, DEFAULT_SPACE as DEV};
use tokio_util::sync::CancellationToken;

/// Verdicts on realm b that count.
async fn verdicts(b: &Bench) -> Vec<Typed<Verdict>> {
    let verifier = b.verifier().await;
    let mut all = b.all::<Verdict>().await;
    all.retain(|v| v.realm == "b" && v.verify(&verifier).is_ok());
    all
}

/// Merge records of realm b that count.
async fn records(b: &Bench) -> Vec<Typed<MergeRecord>> {
    let verifier = b.verifier().await;
    let mut all = b.records("b").await;
    all.retain(|r| r.envelope.author == "merge-b" && r.verify(&verifier).is_ok());
    all
}

async fn all_in_order(b: &Bench, actor: &Actor) {
    assert_eq!(verdicts(b).await.len(), 1);
    let records = records(b).await;
    assert_eq!(records.len(), 1);
    assert_eq!(b.head("b").await, records[0].candidate);
    assert_eq!(b.moves("b"), 1);
    assert_eq!(b.obligation("b").await, (ObligationState::Proven, 1));
    assert!(b.all::<Patch>().await.is_empty());
    let cancel = CancellationToken::new();
    assert_eq!(actor.reconcile(&cancel).await.unwrap(), []);
}

/// Works until there is a merge.
async fn finish(actor: &Actor) {
    let cancel = CancellationToken::new();
    for _ in 0..200 {
        let mut reports = actor.reconcile(&cancel).await.unwrap();
        reports.extend(actor.process_one(NOW, &cancel).await.unwrap());
        for r in reports {
            match r.outcome {
                Outcome::Merged { .. } => return,
                Outcome::Deferred { .. } => {}
                other => panic!("{other:?}"),
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no merge");
}

#[tokio::test]
async fn a_merge_survives_the_rotation_of_the_actors_key() {
    for at in [Checkpoint::Decided, Checkpoint::Pushed] {
        // Without the patch, too: whether it is still there makes a difference.
        for patch_gone in [false, true] {
            let (b, clock) = Bench::manual().await;
            let runner = b.runner(truth);
            let before = b.rev().await;
            b.offer("bob", "b", "stock_report/x.py").await;
            let doomed = crash_at(b.actor("b"), at);
            let result = doomed.process_one(NOW, &CancellationToken::new()).await;
            assert!(matches!(result, Err(MergeError::Stopped(_))));
            let key = rotate(&b, "b", before).await;
            if patch_gone && at == Checkpoint::Pushed {
                let space = b.handle("merge-b");
                let any = Template::new(DEV, Patch::KIND);
                for _ in 0..b.kernel.config().default_max_attempts {
                    clock.advance(Duration::from_secs(3600));
                    b.kernel.tick().await.unwrap();
                    clock.advance(Duration::from_secs(1));
                    let lease = Duration::from_secs(1);
                    space.claim(&any, lease, NOW).await.unwrap();
                }
            } else {
                clock.advance(Duration::from_secs(61));
                b.kernel.tick().await.unwrap();
                clock.advance(Duration::from_secs(1));
            }
            let actor = b.actor_with_key(b.config("b"), key);
            finish(&actor).await;
            all_in_order(&b, &actor).await;
            drop(runner);
        }
    }
}

/// A record by a key distrusted afterwards is replaced, or the provider could never show
/// that this consumer has adapted.
#[tokio::test]
async fn a_finished_merge_is_put_on_record_again_after_a_rotation() {
    for intent_gone in [false, true] {
        let b = Bench::expanded().await;
        let before = b.rev().await;
        let runner = b.runner(truth);
        b.offer("bob", "b", "stock_report/x.py").await;
        b.expect_merge("b").await;
        drop(runner);
        if intent_gone {
            // Nobody needs it any more, it seems, and any merge actor may take it.
            let gone = Step::new().take(MergeIntent::template().realm("b").into());
            let stranger = b.handle("merge-c");
            stranger.step(&gone, NOW).await.unwrap().unwrap();
        }
        let key = rotate(&b, "b", before).await;
        assert!(records(&b).await.is_empty());
        let actor = b.actor_with_key(b.config("b"), key);
        finish(&actor).await;
        all_in_order(&b, &actor).await;
    }
}

/// The removal of old behaviour is merged. Since then, consumer c has gone on, and realm d has
/// begun to use the contract. Returns a revision from before the merge.
async fn removed(b: &Bench) -> u64 {
    let d = Step::new().take(Dependency::template().realm("d").into());
    b.handle("owner-dave").step(&d, NOW).await.unwrap().unwrap();
    let d = Step::new().take(Obligation::template().realm("d").into());
    b.handle(names::FLOW).step(&d, NOW).await.unwrap().unwrap();
    let _runner = b.runner(truth);
    for (person, realm) in [("bob", "b"), ("carol", "c")] {
        b.offer(person, realm, "stock_report/x.py").await;
        b.expect_merge(realm).await;
    }
    b.task("a", TaskRole::Contract, None).await;
    let before = b.rev().await;
    b.offer("alice", "a", "inventory_api/x.py").await;
    b.expect_merge("a").await;
    move_on(b, "c").await;
    let dependency = Dependency {
        realm: "d".into(),
        contract: CONTRACT.into(),
    };
    let dave = b.handle("owner-dave");
    out_kind(&dave, DEV, &dependency).await.unwrap();
    before
}

/// Whether the removal is on record.
async fn removal_counts(b: &Bench) -> bool {
    let verifier = b.verifier().await;
    let records = b.records("a").await;
    let mut removals = records.iter().filter(|r| r.role == TaskRole::Contract);
    removals.any(|r| r.verify(&verifier).is_ok())
}

/// The commits it was tried with then count, not what consumers have come to since.
#[tokio::test]
async fn a_removal_is_vouched_for_again_after_the_consumers_have_moved_on() {
    let b = Bench::expanded().await;
    let before = removed(&b).await;
    let key = rotate(&b, "a", before).await;
    assert!(!removal_counts(&b).await);
    let actor = b.actor_with_key(b.config("a"), key);
    // There is no runner: all it takes has been shown.
    finish(&actor).await;
    assert!(removal_counts(&b).await);
    assert!(b.all::<VerifyRequest>().await.is_empty());
    assert!(b.all::<Problem>().await.is_empty());
}

/// What the evidence speaks against by now is in the branch all the same. That has to be said,
/// and there has to be a way out.
#[tokio::test]
async fn a_merge_that_cannot_be_vouched_for_again_is_a_problem() {
    let b = Bench::expanded().await;
    let before = removed(&b).await;
    let key = rotate(&b, "a", before).await;
    // Everything has to be shown once more.
    b.repolicy("a", |p| p.require.iter_mut().for_each(|l| l.min_runs = 3))
        .await;
    let runner = b.runner(|r| match (r.phase, r.realm.as_str()) {
        (Phase::ProviderVerify, "c") => Answer::Signed(TestResult::Failed),
        _ => truth(r),
    });
    let actor = b.actor_with_key(b.config("a"), key);
    let cancel = CancellationToken::new();
    let mut problems = Vec::new();
    for _ in 0..200 {
        let reports = actor.reconcile(&cancel).await.unwrap();
        assert!(matches!(&reports[0].outcome, Outcome::Deferred { .. }));
        problems = b.all::<Problem>().await;
        if !problems.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drop(runner);
    assert_eq!(problems.len(), 1);
    let text = &problems[0].text;
    assert!(text.contains("in the branch"), "{text}");
    assert!(text.contains("realm \"c\""), "{text}");
    actor.reconcile(&cancel).await.unwrap();
    assert_eq!(b.all::<Problem>().await.len(), 1, "said once");
    assert!(!removal_counts(&b).await);

    // Seen to.
    let _runner = b.runner(truth);
    close(&b, &problems[0]).await;
    finish(&actor).await;
    assert!(removal_counts(&b).await);
}

/// Somebody with the stolen token has turned a patch down in the actor's name, and nothing
/// followed. Under the next key the actor does not take that for its own word.
#[tokio::test]
async fn a_rejection_by_a_thief_does_not_end_the_work() {
    let (b, clock) = Bench::manual().await;
    let patch = b.offer("bob", "b", "stock_report/x.py").await;
    wear_out(&b, &clock).await;
    let from = b.rev().await + 1;
    let rejection = Rejection {
        realm: "b".into(),
        reason: reason::GIVEN_UP.into(),
        patch,
        task: mas_vocab::NONE.into(),
        detail: String::new(),
    };
    let thief = b.handle("merge-b");
    out_kind(&thief, DEV, &rejection).await.unwrap();
    let cancel = CancellationToken::new();
    let before = b.actor("b").reconcile(&cancel).await.unwrap();
    assert_eq!(before, [], "nobody has noticed");

    let key = rotate(&b, "b", from).await;
    let actor = b.actor_with_key(b.config("b"), key);
    let mut reports = actor.reconcile(&cancel).await.unwrap();
    assert_eq!(reports.len(), 1);
    rejected(reports.remove(0).outcome, reason::GIVEN_UP);
    assert_eq!(b.tasks("b").await.len(), 1);
    assert_eq!(actor.reconcile(&cancel).await.unwrap(), []);
}

/// The hub lets any merge actor write verdicts, intents and records about any realm, under
/// any key. Who is faster must gain nothing by it.
#[tokio::test]
async fn squatters_do_not_get_in_the_way() {
    for kind in [MergeRecord::KIND, Verdict::KIND, MergeIntent::KIND] {
        squat(kind).await;
    }
}

async fn squat(kind: &str) {
    let b = Bench::expanded().await;
    b.offer("bob", "b", "stock_report/x.py").await;
    let actor = b.actor("b");
    let job = tokio::spawn(async move { one(&actor).await });
    b.requested().await;
    let candidate = loop {
        let all = b.all::<VerifyRequest>().await;
        if let Some(r) = all.iter().find(|r| r.phase == mas_trust::Phase::Green) {
            break r.subject.clone();
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    let base = b.head("b").await;
    let key = b.world.key("merge-c").unwrap();
    let statement = Statement::new(mas_trust::MergeRecord {
        audience: Audience::new(b.world.space_id()),
        realm: "b".into(),
        base: base.to_string(),
        candidate: candidate.to_string(),
        observed_ref: "refs/heads/main".into(),
        role: TaskRole::Adapt,
        lineage: Lineage {
            contract: CONTRACT.into(),
            target: b.world.d1().into(),
        },
    });
    let envelope = sign_statement(&statement.unwrap(), key).unwrap();
    let (realm, contract, target): (String, String, String) =
        ("b".into(), CONTRACT.into(), b.world.d1().into());
    let verdict = Verdict {
        realm: realm.clone(),
        contract: contract.clone(),
        target: target.clone(),
        subject: candidate.clone(),
        satisfied: true,
        envelope: envelope.clone(),
        evaluation: serde_json::Value::Null,
    };
    let intent = MergeIntent {
        realm: realm.clone(),
        contract: contract.clone(),
        target: target.clone(),
        base: base.clone(),
        candidate: candidate.clone(),
        role: TaskRole::Adapt,
        patch: 1,
        task: "none".into(),
    };
    let record = MergeRecord {
        realm,
        contract,
        target,
        base,
        candidate,
        role: TaskRole::Adapt,
        envelope,
        patch: 1,
        task: "none".into(),
    };
    let squatter = b.handle("merge-c");
    let out = match kind {
        Verdict::KIND => out_kind(&squatter, DEV, &verdict).await,
        MergeIntent::KIND => out_kind(&squatter, DEV, &intent).await,
        _ => out_kind(&squatter, DEV, &record).await,
    };
    assert!(out.unwrap().created);

    let _runner = b.runner(truth);
    let outcome = job.await.unwrap();
    assert!(matches!(outcome, Outcome::Merged { .. }), "{outcome:?}");
    all_in_order(&b, &b.actor("b")).await;
}

#[tokio::test]
async fn a_former_owner_cannot_redirect_the_actor() {
    // Revoked, or expired.
    for expired in [false, true] {
        let b = Bench::expanded().await;
        let _runner = b.runner(truth);
        b.offer("bob", "b", "stock_report/x.py").await;
        let real = b.world.realm("b").unwrap().tuple.clone();
        let copy = b.world.work_dir().join("copy.git");
        let status = Command::new("git")
            .args(["clone", "--quiet", "--bare", real.repo_url.as_str()])
            .arg(&copy)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status();
        assert!(status.unwrap().success());

        let dana = KeyPair::from_seed([8; 32]);
        let dana = TrustedKey::new(dana.public(), Role::Owner, "dana", &["b"]);
        b.trust(|t| t.keys.push(dana)).await;
        if expired {
            let bob = b.world.key("owner-bob").unwrap().key_id();
            let all = b.all::<Realm>().await;
            let written = all.iter().find(|r| r.realm == "b").unwrap();
            let time = written.observed().time;
            tokio::time::sleep(Duration::from_millis(5)).await;
            b.trust(|t| {
                let key = t.keys.iter_mut().find(|k| k.key_id == bob).unwrap();
                key.not_after = time;
            })
            .await;
        } else {
            b.revoke("owner-bob", b.rev().await + 1).await;
        }
        let bob = b.handle(&names::owner("bob"));
        let elsewhere = Realm {
            repo_url: RepoUrl::new(copy.to_str().unwrap()).unwrap(),
            ..real.clone()
        };
        let step = Step::new().take(Realm::template().realm("b").into());
        let step = step.out_kind(DEV, &elsewhere).unwrap();
        bob.step(&step, NOW).await.unwrap().unwrap();
        let actor = b.actor("b");
        let result = actor.process_one(NOW, &CancellationToken::new()).await;
        let Err(MergeError::NotReady(why)) = result else {
            panic!("{result:?}")
        };
        assert!(why.contains("no realm"), "{why}");
        assert!(b.records("b").await.is_empty());
    }

    // What the owner wrote before still stands.
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    b.revoke("owner-bob", b.rev().await + 1).await;
    b.offer("bob", "b", "stock_report/x.py").await;
    b.expect_merge("b").await;
}

/// Starts judging a patch by bob, lets `change` happen while the actor waits for evidence,
/// and then provides it.
async fn meanwhile<F: std::future::Future>(b: &Bench, change: impl FnOnce(u64) -> F) -> Outcome {
    let before = b.rev().await;
    b.offer("bob", "b", "stock_report/x.py").await;
    let actor = b.actor("b");
    let job = tokio::spawn(async move { one(&actor).await });
    b.requested().await;
    change(before).await;
    let _runner = b.runner(truth);
    job.await.unwrap()
}

#[tokio::test]
async fn the_rules_are_those_at_the_time_of_the_decision() {
    let b = Bench::expanded().await;
    let base = b.head("b").await;
    let change = |_| b.repolicy("b", |p| p.patch_from.clear());
    rejected(meanwhile(&b, change).await, reason::AUTHOR_NOT_ADMITTED);
    assert_eq!(b.head("b").await, base);

    let b = Bench::expanded().await;
    let change = |_| b.repolicy("b", |p| p.forbid_paths.push("stock_report/**".into()));
    rejected(meanwhile(&b, change).await, reason::FORBIDDEN_PATH);
    assert_eq!(b.moves("b"), 0);

    let b = Bench::expanded().await;
    let change = |rev| b.revoke("agent-bob", rev);
    rejected(meanwhile(&b, change).await, reason::BAD_SIGNATURE);
    assert_eq!(b.moves("b"), 0);

    // A policy that still admits the patch gets the evidence it asks for.
    let b = Bench::expanded().await;
    let change = |_| b.repolicy("b", |p| p.require[1].min_runs = 5);
    let outcome = meanwhile(&b, change).await;
    assert!(matches!(outcome, Outcome::Merged { .. }), "{outcome:?}");
    assert!(b.all::<Rejection>().await.is_empty());
    let policy = b.next_policy("b", |p| p.require[1].min_runs = 5).digest;
    let verdict = verdicts(&b).await.remove(0);
    let verified = verdict.verify(b.world.verifier()).unwrap();
    let statement = verified.get::<mas_trust::Verdict>().unwrap();
    assert_eq!(statement.policy_digest, policy);
}

/// The owner of realm b publishes this as its next policy, whether or not it is one.
async fn publish_policy(b: &Bench, signer: &str, version: u64, predicate: serde_json::Value) {
    let statement = serde_json::json!({
        "_type": mas_trust::STATEMENT_TYPE,
        "subject": [],
        "predicateType": <mas_trust::Policy as mas_trust::Predicate>::TYPE,
        "predicate": predicate,
    });
    let payload = mas_trust::canonical_json(&statement).unwrap();
    let mut envelope = DsseEnvelope::unsigned(mas_trust::IN_TOTO_PAYLOAD_TYPE, &payload);
    envelope
        .add_signature(b.world.key(signer).unwrap())
        .unwrap();
    let policy = mas_vocab::kinds::Policy {
        realm: "b".into(),
        version,
        digest: mas_trust::Digest::of_bytes(&payload),
        envelope,
    };
    out_kind(&b.handle(signer), DEV, &policy).await.unwrap();
}

/// Rules get stricter from one release of this software to the next. A policy its owner
/// could sign and this actor refuses must not bring the one before it back into force.
#[tokio::test]
async fn a_refused_policy_does_not_bring_an_older_one_back() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    let base = b.head("b").await;
    b.repolicy("b", |p| p.require = vec![p.require[2].clone()])
        .await;
    let mut third = b.world.realm("b").unwrap().policy.clone();
    third.version = 3;
    third.patch_from.clear();
    third.require.remove(1);
    let third = serde_json::to_value(third).unwrap();
    // Not by the owner of this realm, so of no consequence.
    let (mut other, carol) = (third.clone(), names::owner("carol"));
    other["version"] = 9.into();
    publish_policy(&b, &carol, 9, other).await;
    let actor = b.actor("b");
    let cancel = CancellationToken::new();
    assert_eq!(actor.process_one(NOW, &cancel).await.unwrap(), None);

    let refused = |version: u64, why: &'static str| {
        let (actor, cancel, b) = (&actor, &cancel, &b);
        async move {
            let e = actor.process_one(NOW, cancel).await.unwrap_err();
            assert!(matches!(e, MergeError::NotReady(_)), "{e:?}");
            let e = e.to_string();
            assert!(e.contains(&format!("version {version}")), "{e}");
            assert!(e.contains(why), "{e}");
            assert_eq!(b.all::<Patch>().await.len(), 1);
        }
    };
    let bob = names::owner("bob");
    publish_policy(&b, &bob, 3, third.clone()).await;
    b.offer("bob", "b", "stock_report/x.py").await;
    refused(3, "control line").await;
    // Nor one with a rule this release does not know.
    let mut fourth = third.clone();
    fourth["version"] = 4.into();
    fourth["quorum"] = 2.into();
    publish_policy(&b, &bob, 4, fourth).await;
    refused(4, "quorum").await;
    assert_eq!(b.head("b").await, base);

    // Until there is a newer one that can be used.
    let mut fifth = b.world.realm("b").unwrap().policy.clone();
    fifth.version = 5;
    let key = b.world.key(&bob).unwrap();
    let fifth = mas_vocab::kinds::Policy::sign(&fifth, key).unwrap();
    out_kind(&b.handle(&bob), DEV, &fifth).await.unwrap();
    let outcome = one(&actor).await;
    assert!(matches!(outcome, Outcome::Merged { .. }), "{outcome:?}");
}

/// Bob owns the realm in two spaces. What he asks for there does not become the rule here,
/// although it is newer, and one that this actor cannot follow does not stop it either.
#[tokio::test]
async fn a_policy_of_another_space_changes_nothing() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    let mut lax = b.elsewhere().await.realm("b").unwrap().policy.clone();
    lax.version = 9;
    lax.forbid_paths.clear();
    let mut unknown = serde_json::to_value(&lax).unwrap();
    unknown["version"] = 10.into();
    unknown["quorum"] = 2.into();
    let bob = names::owner("bob");
    let replayed = mas_vocab::kinds::Policy::sign(&lax, b.world.key(&bob).unwrap()).unwrap();
    out_kind(&b.handle(&bob), DEV, &replayed).await.unwrap();
    publish_policy(&b, &bob, 10, unknown).await;

    b.offer("bob", "b", "tests/x.py").await;
    rejected(one(&b.actor("b")).await, reason::FORBIDDEN_PATH);
    b.offer("bob", "b", "stock_report/x.py").await;
    b.expect_merge("b").await;
    let verdict = verdicts(&b).await.remove(0);
    let verified = verdict.verify(b.world.verifier()).unwrap();
    let statement = verified.get::<mas_trust::Verdict>().unwrap();
    let own = &b.world.realm("b").unwrap().signed_policy;
    assert_eq!(statement.policy_digest, own.digest);
}

/// Publishes a policy at the last moment: right before the step with the verdict.
struct Meddler {
    actor: Handle,
    owner: Handle,
    policy: Mutex<Option<mas_vocab::kinds::Policy>>,
}

#[async_trait]
impl Space for Meddler {
    async fn out(&self, tuple: Tuple, opts: OutOpts) -> Result<OutResult> {
        self.actor.out(tuple, opts).await
    }
    async fn rd(&self, template: &Template, timeout: Duration) -> Result<Option<Stored>> {
        self.actor.rd(template, timeout).await
    }
    async fn scan(&self, template: &Template, limit: usize) -> Result<Snapshot> {
        self.actor.scan(template, limit).await
    }
    async fn events(
        &self,
        template: &Template,
        from_rev: u64,
        max: usize,
        timeout: Duration,
    ) -> Result<EventBatch> {
        self.actor.events(template, from_rev, max, timeout).await
    }
    async fn claim(
        &self,
        template: &Template,
        ttl: Duration,
        timeout: Duration,
    ) -> Result<Option<Claimed>> {
        self.actor.claim(template, ttl, timeout).await
    }
    async fn renew(&self, id: u64, fence: u64, ttl: Duration) -> Result<Lease> {
        self.actor.renew(id, fence, ttl).await
    }
    async fn release(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.actor.release(id, fence, reason).await
    }
    async fn fail(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.actor.fail(id, fence, reason).await
    }
    async fn step(&self, step: &Step, timeout: Duration) -> Result<Option<Commit>> {
        let decides = |op: &Op| matches!(op, Op::Out { tuple, .. } if tuple.kind == Verdict::KIND);
        if step.ops.iter().any(decides) {
            let policy = self.policy.lock().unwrap().take();
            if let Some(policy) = policy {
                out_kind(&self.owner, DEV, &policy).await.unwrap();
            }
        }
        self.actor.step(step, timeout).await
    }
}

#[tokio::test]
async fn no_verdict_by_a_policy_replaced_at_the_last_moment() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    b.offer("bob", "b", "stock_report/x.py").await;
    let policy = b.next_policy("b", |p| p.patch_from.clear());
    let meddler = Meddler {
        actor: b.handle("merge-b"),
        owner: b.handle("owner-bob"),
        policy: Mutex::new(Some(policy)),
    };
    let actor = MergeActor::new(
        meddler,
        b.world.blobs().clone(),
        b.world.key("merge-b").unwrap().clone(),
        b.world.root_public(),
        MergeConfig::clone(&b.config("b")),
    );
    let report = actor.process_one(NOW, &CancellationToken::new()).await;
    let outcome = report.unwrap().unwrap().outcome;
    rejected(outcome, reason::AUTHOR_NOT_ADMITTED);
    assert!(verdicts(&b).await.is_empty());
    assert_eq!(b.moves("b"), 0);
}

/// Intents and records of an actor under another name than its key's would count for nothing.
#[tokio::test]
async fn an_actor_under_another_name_touches_nothing() {
    let b = Bench::expanded().await;
    let _runner = b.runner(truth);
    b.offer("bob", "b", "stock_report/x.py").await;
    let actor = MergeActor::new(
        b.handle("merge-c"),
        b.world.blobs().clone(),
        b.world.key("merge-b").unwrap().clone(),
        b.world.root_public(),
        b.config("b"),
    );
    let why = deferred(one(&actor).await);
    assert!(why.contains("not named like"), "{why}");
    assert!(b.all::<VerifyRequest>().await.is_empty());
    assert_eq!(b.moves("b"), 0);
}

#[tokio::test]
async fn an_expired_key_decides_nothing() {
    let b = Bench::expanded().await;
    b.offer("bob", "b", "stock_report/x.py").await;
    let own = b.world.key("merge-b").unwrap().key_id();
    b.trust(|t| {
        let key = t.keys.iter_mut().find(|k| k.key_id == own).unwrap();
        key.not_after = chrono::DateTime::from_timestamp(1_000_000_000, 0);
    })
    .await;
    let actor = b.actor("b");
    let result = actor.process_one(NOW, &CancellationToken::new()).await;
    assert!(matches!(result, Err(MergeError::NotReady(_))), "{result:?}");
}
