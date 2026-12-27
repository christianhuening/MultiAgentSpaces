//! Work on tickets: tests first, then the code, on a branch that others move as well.

mod common;

use std::collections::BTreeSet;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::*;
use mas_core::{
    Claimed, Commit, EventBatch, Lease, Op, OutOpts, OutResult, Result, Snapshot, Space, Step,
    Stored, Template, Tuple,
};
use mas_demo::names;
use mas_kernel::{Clock, Handle, ManualClock, SystemClock};
use mas_merge::{reason, Checkpoint, MergeActor, MergeConfig, MergeError, Next, Outcome};
use mas_trust::{sign_statement, Audience, OnOff, Phase, Policy, RequireLine, Statement, TaskRole};
use mas_trust::{TestExecution, TestResult::*};
use mas_vocab::kinds::{
    IssueState, Job, JobState, MergeIntent, OpenTo, Patch, Problem, Rejection, Task, TaskBrief,
    Tests, Ticket, TicketState, Verdict, VerifyRequest, Wants,
};
use mas_vocab::{out_kind, BlobStore, CommitId, Git, Kind, StepExt, Typed, DEFAULT_SPACE as DEV};
use tokio_util::sync::CancellationToken;

const TICKET: &str = "acme.shop.12";

/// The lines that `mas init` writes for tickets, beside those for contract changes.
fn with_tickets(policy: &mut Policy) {
    let lines: Vec<RequireLine> = serde_json::from_str(
        r#"[
        {"phase": "control", "oracle": ["pre-existing"], "subject": "base", "expect": "FAILED",
         "applies_to": ["test", "code"]},
        {"phase": "green", "oracle": ["pre-existing"], "subject": "candidate",
         "expect": "PASSED", "min_runs": 2, "applies_to": ["code"]},
        {"phase": "regression", "oracle": ["pre-existing"], "subject": "candidate",
         "expect": "PASSED", "applies_to": ["code"]}]"#,
    )
    .unwrap();
    policy.require.extend(lines);
}

/// A space with an open ticket and a realm b that takes work on it.
async fn bench() -> Bench {
    bench_at(Arc::new(SystemClock::new())).await
}

async fn manual() -> (Bench, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(1_800_000_000_000));
    (bench_at(clock.clone()).await, clock)
}

async fn bench_at(clock: Arc<dyn Clock>) -> Bench {
    let b = Bench::bare(clock).await;
    b.repolicy("b", with_tickets).await;
    out_kind(&b.handle(names::FLOW), DEV, &ticket(TicketState::Open))
        .await
        .unwrap();
    b
}

fn ticket(state: TicketState) -> Ticket {
    Ticket {
        ticket: TICKET.into(),
        realm: "b".into(),
        state,
        wants: Wants::Code,
        title: "Discounts".into(),
        body: "There should be some.".into(),
        url: None,
        shown: None,
        approved_by: None,
        approval: None,
    }
}

async fn set_ticket(b: &Bench, state: TicketState) {
    replace_ticket(&b.handle(names::FLOW), state).await;
}

async fn replace_ticket(flow: &Handle, state: TicketState) {
    let old = flow.rd(&Ticket::template(), NOW).await.unwrap().unwrap();
    let old = Typed::<Ticket>::try_from(old).unwrap();
    let step = Step::new().replace(&old, &ticket(state)).unwrap();
    assert!(flow.step(&step, NOW).await.unwrap().is_some());
}

/// The files with tests and code for a job.
fn files_of(job: &str) -> [(String, String); 2] {
    [
        (
            format!("tests/test_job{job}.py"),
            format!("# tests {job}\n"),
        ),
        (
            format!("stock_report/job{job}.py"),
            format!("# code {job}\n"),
        ),
    ]
}

fn job(number: &str, state: JobState) -> Job {
    Job {
        ticket: TICKET.into(),
        job: number.into(),
        realm: "b".into(),
        state,
        wants: Wants::Code,
        role: TaskRole::Test,
        depth: 0,
        title: "Discounts".into(),
        description: String::new(),
        found_by: None,
        needs: vec![],
        result: None,
        why: None,
    }
}

fn task(number: &str, role: TaskRole, base_hint: Option<CommitId>) -> Task {
    Task {
        realm: "b".into(),
        contract: TICKET.into(),
        target: number.into(),
        role,
        round: 1,
        open_to: OpenTo::Owner,
        obligation: None,
        brief: TaskBrief {
            objective: "do it".into(),
            ..TaskBrief::default()
        },
        base_hint,
        fixture: None,
    }
}

/// Puts out a task as the flow rules do, and its job unless that is there.
async fn put_task(b: &Bench, number: &str, role: TaskRole, base_hint: Option<CommitId>) {
    let flow = b.handle(names::FLOW);
    let open = job(number, JobState::Open);
    out_kind(&flow, DEV, &open).await.unwrap();
    let task = task(number, role, base_hint);
    out_kind(&flow, DEV, &task).await.unwrap();
}

/// Bob's agent takes the task for a job, and offers a patch that writes this file at the commit
/// the task names.
async fn offer_file(b: &Bench, job: &str, (path, text): (&str, &str)) -> u64 {
    let agent = b.handle(&names::agent("bob"));
    let mine = Task::template().realm("b").contract(TICKET).target(job);
    let lease = Duration::from_secs(60);
    let claimed = agent.claim(&mine, lease, NOW).await.unwrap();
    let claimed = claimed.expect("a task");
    let task = Task::from_tuple(&claimed.tuple.tuple).unwrap();
    let patch = patch_by(b, "bob", &task, (path, text)).await;
    b.send("bob", &patch, Some(&claimed)).await
}

async fn patch_by(b: &Bench, person: &str, task: &Task, (path, text): (&str, &str)) -> Patch {
    let base = match &task.base_hint {
        Some(hint) => hint.clone(),
        None => b.head("b").await,
    };
    let scratch = tempfile::tempdir().unwrap();
    let ws = scratch.path().join("ws");
    let git = Git::new();
    let url = &b.world.realm("b").unwrap().tuple.repo_url;
    git.clone_at(url, &base, &ws).await.unwrap();
    let file = ws.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
    let diff = git.diff_workspace(&ws, &base).await.unwrap().diff;
    let diff = b.world.blobs().put(&diff).await.unwrap();
    let statement = mas_trust::Patch {
        realm: "b".into(),
        base: base.to_string(),
        diff: diff.clone(),
        task: task.key(),
        author: person.into(),
    };
    let key = b.world.key(&names::agent(person)).unwrap();
    Patch {
        realm: "b".into(),
        contract: task.contract.clone(),
        target: task.target.clone(),
        author: person.into(),
        role: task.role,
        round: task.round,
        base,
        diff,
        task: task.key(),
        envelope: sign_statement(&Statement::new(statement).unwrap(), key).unwrap(),
        summary: String::new(),
        touched: Vec::new(),
    }
}

/// A patch with tests for a job is offered.
async fn offer_tests(b: &Bench, job: &str) -> u64 {
    put_task(b, job, TaskRole::Test, None).await;
    let [(path, text), _] = files_of(job);
    offer_file(b, job, (&path, &text)).await
}

/// There are tests for a job.
async fn tested(b: &Bench, job: &str) -> CommitId {
    offer_tests(b, job).await;
    let _runner = b.runner(truth);
    match one(&b.actor("b")).await {
        Outcome::TestsAccepted { commit } => commit,
        other => panic!("{other:?}"),
    }
}

/// There are tests for a job, and a patch with the code is offered.
async fn offer_code(b: &Bench, job: &str) -> u64 {
    let commit = tested(b, job).await;
    put_task(b, job, TaskRole::Code, Some(commit)).await;
    let [_, (path, text)] = files_of(job);
    offer_file(b, job, (&path, &text)).await
}

/// The commits on realm b's branch, the newest first, with the first line of their messages.
fn commits(b: &Bench) -> Vec<(CommitId, String)> {
    let log = b.git("b", &["log", "--format=%H %s", "main"]);
    let commits = log.lines().map(|line| line.split_once(' ').unwrap());
    commits
        .map(|(id, title)| (CommitId::new(id).unwrap(), title.to_owned()))
        .collect()
}

/// Moves realm b's branch at once, as somebody outside would.
fn push(repo: &str) {
    let git = |args: &[&str]| {
        let who = ["-c", "user.name=x", "-c", "user.email=x@x"];
        let mut git = Command::new("git");
        let out = git.arg("-C").arg(repo).args(who).args(args).output();
        let out = out.unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let new = git(&["commit-tree", "main^{tree}", "-p", "main", "-m", "theirs"]);
    git(&["update-ref", "refs/heads/main", &new]);
}

fn repo(b: &Bench) -> String {
    b.world.realm("b").unwrap().tuple.repo_url.to_string()
}

/// Lets an actor crash at a checkpoint. Its lease runs out soon after.
async fn crash(b: &Bench, at: Checkpoint) {
    let config = MergeConfig {
        lease: Duration::from_millis(300),
        ..b.config("b")
    };
    let actor = crash_at(b.actor_with(config), at);
    let result = actor.process_one(NOW, &CancellationToken::new()).await;
    assert!(
        matches!(&result, Err(MergeError::Stopped(c)) if *c == at),
        "{result:?}"
    );
}

/// What comes of the patch once its lease has run out.
async fn next(b: &Bench) -> Outcome {
    let (wait, cancel) = (Duration::from_secs(10), CancellationToken::new());
    let report = b.actor("b").process_one(wait, &cancel).await;
    report.unwrap().expect("the patch again").outcome
}

/// What a fresh process finds to repair.
async fn reconciled(b: &Bench) -> Outcome {
    let cancel = CancellationToken::new();
    let mut reports = b.actor("b").reconcile(&cancel).await.unwrap();
    assert_eq!(reports.len(), 1, "{reports:?}");
    reports.remove(0).outcome
}

/// The code for a job is in the branch, on top of its tests, and on record once.
async fn landed_on(b: &Bench, job: &str, head: &CommitId) {
    let commits = commits(b);
    let title = |what: &str| format!("{TICKET} job {job}: {what}");
    assert_eq!(commits[0].1, title("code"));
    assert_eq!(commits[1].1, title("tests"));
    assert_eq!(commits[2].0, *head);
    let mut records = b.records("b").await;
    records.retain(|r| r.target == job);
    assert_eq!(records.len(), 1);
    let record = &records[0];
    record.verify(b.world.verifier()).unwrap();
    assert_eq!((&record.base, &record.candidate), (head, &commits[0].0));
    assert_eq!((record.role, &*record.contract), (TaskRole::Code, TICKET));
    assert!(b.all::<Patch>().await.is_empty());
    assert_eq!(
        b.all::<MergeIntent>().await.len(),
        b.records("b").await.len()
    );
}

/// What nothing follows from.
fn over(outcome: Outcome, want: &str) -> String {
    let nothing = matches!(
        outcome,
        Outcome::Rejected {
            next: Next::Nothing,
            ..
        }
    );
    assert!(nothing, "{outcome:?}");
    rejected(outcome, want)
}

/// The round that a rejection has opened.
fn reopened(outcome: Outcome, want: &str) -> (String, u32) {
    let Outcome::Rejected {
        next: Next::Reopened { round },
        ..
    } = outcome
    else {
        panic!("not reopened: {outcome:?}")
    };
    (rejected(outcome, want), round)
}

#[tokio::test]
async fn tests_come_into_force_and_reach_the_branch_with_the_code() {
    let (b, clock) = manual().await;
    let head = b.head("b").await;
    let patch = offer_tests(&b, "1").await;
    clock.advance(Duration::from_secs(60));
    let runner = b.runner(truth);
    let Outcome::TestsAccepted { commit } = one(&b.actor("b")).await else {
        panic!("no tests")
    };
    // Nothing is in the branch, and nothing of it will be without the code.
    assert_eq!(b.moves("b"), 0);
    let tests = b.all::<Tests>().await.remove(0);
    assert_eq!((&tests.base, &tests.commit), (&head, &commit));
    assert_eq!(
        (&*tests.ticket, &*tests.job, tests.patch),
        (TICKET, "1", patch)
    );
    assert_eq!((&*tests.author, tests.round), ("bob", 1));
    assert_eq!(tests.touched, ["tests/test_job1.py"]);
    assert!(b.all::<Patch>().await.is_empty());
    assert!(b.all::<MergeIntent>().await.is_empty());
    assert_eq!(b.all::<Verdict>().await[0].subject, commit);

    put_task(&b, "1", TaskRole::Code, Some(commit.clone())).await;
    offer_file(&b, "1", ("stock_report/job1.py", "# code\n")).await;
    let landed = b.expect_merge("b").await;
    drop(runner);
    landed_on(&b, "1", &head).await;
    // The branch had not moved, so these are the very same tests.
    assert_eq!(commits(&b)[1].0, commit);
    assert_eq!(b.moves("b"), 1);

    let asked: BTreeSet<_> = b
        .all::<mas_vocab::kinds::Evidence>()
        .await
        .into_iter()
        .map(|e| e.item.request)
        .map(|r| {
            assert_eq!(
                (r.base, r.fixture, r.obligation),
                (head.clone(), None, None)
            );
            let run = format!("{:?} {:?}", r.role, r.phase);
            (run, r.subject, r.tests_from)
        })
        .collect();
    let of = |run: &str, subject: &CommitId, tests: &CommitId| {
        (run.to_owned(), subject.clone(), tests.clone())
    };
    let wanted = [
        of("Test Control", &head, &commit),
        of("Code Control", &head, &landed),
        of("Code Green", &landed, &landed),
        of("Code Regression", &landed, &head),
    ];
    assert_eq!(asked, BTreeSet::from(wanted));
}

#[tokio::test]
async fn a_crash_loses_neither_tests_nor_code() {
    for at in [Checkpoint::Published, Checkpoint::Requested] {
        let b = bench().await;
        offer_tests(&b, "1").await;
        let _runner = b.runner(truth);
        crash(&b, at).await;
        assert!(b.all::<Tests>().await.is_empty());
        let outcome = next(&b).await;
        assert!(matches!(outcome, Outcome::TestsAccepted { .. }), "{at:?}");
        assert_eq!(b.all::<Tests>().await.len(), 1);
        assert_eq!(b.all::<Verdict>().await.len(), 1);
        assert!(b.all::<Patch>().await.is_empty());
    }
    for at in [
        Checkpoint::Published,
        Checkpoint::Requested,
        Checkpoint::Decided,
        Checkpoint::Pushed,
    ] {
        let b = bench().await;
        let head = b.head("b").await;
        offer_code(&b, "1").await;
        let _runner = b.runner(truth);
        crash(&b, at).await;
        let outcome = next(&b).await;
        assert!(matches!(outcome, Outcome::Merged { .. }), "{outcome:?}");
        landed_on(&b, "1", &head).await;
        assert_eq!(b.moves("b"), 1, "{at:?}");
    }
}

/// Wherever the branch moves, the patch is given back and judged on the new head.
#[tokio::test]
async fn a_branch_that_moves_meanwhile_costs_nothing() {
    for at in [
        Checkpoint::Published,
        Checkpoint::Requested,
        Checkpoint::Decided,
    ] {
        let b = bench().await;
        let old = b.head("b").await;
        offer_code(&b, "1").await;
        let _runner = b.runner(truth);
        let (repo, once) = (repo(&b), AtomicBool::new(true));
        let actor = b.actor("b").with_checkpoints(move |c| {
            if c == at && once.swap(false, Ordering::SeqCst) {
                push(&repo);
            }
            std::ops::ControlFlow::Continue(())
        });
        let why = deferred(one(&actor).await);
        let head = b.head("b").await;
        assert_ne!(head, old);
        let moved = format!("moved from {old} to {head}");
        assert!(why.contains(&moved), "{at:?}: {why}");
        let outcome = one(&actor).await;
        assert!(matches!(outcome, Outcome::Merged { .. }), "{outcome:?}");
        landed_on(&b, "1", &head).await;
        assert!(b.all::<Rejection>().await.is_empty());
    }
}

/// No evidence is waited for that is about a head that the branch has left.
#[tokio::test]
async fn that_the_branch_has_moved_is_noticed_while_waiting() {
    let b = bench().await;
    offer_code(&b, "1").await;
    let config = MergeConfig {
        head_every: Duration::from_millis(50),
        ..b.config("b")
    };
    let actor = b.actor_with(config);
    let (outcome, ()) = tokio::join!(one(&actor), async {
        b.requested().await;
        push(&repo(&b));
    });
    assert!(deferred(outcome).contains("the branch has moved"));
    // What was asked about the old head is of no use any more once the patch is built anew.
    let _runner = b.runner(truth);
    let outcome = one(&actor).await;
    assert!(matches!(outcome, Outcome::Merged { .. }), "{outcome:?}");
    assert!(b.all::<VerifyRequest>().await.is_empty());
}

/// The decision was made, the actor died, and somebody else has moved the branch since.
#[tokio::test]
async fn a_decision_overtaken_by_another_commit_is_made_again() {
    for worn_out in [false, true] {
        let (b, clock) = manual().await;
        offer_code(&b, "1").await;
        let _runner = b.runner(truth);
        crash(&b, Checkpoint::Decided).await;
        let first = b.all::<MergeIntent>().await.remove(0);
        push(&repo(&b));
        let head = b.head("b").await;
        if worn_out {
            wear_out(&b, &clock).await;
        } else {
            clock.advance(Duration::from_secs(61));
            b.kernel.tick().await.unwrap();
            clock.advance(Duration::from_secs(1));
        }
        // A pass asks for the new runs, and does not wait for them.
        let actor = b.actor("b");
        let mut outcome = None;
        for _ in 0..200 {
            let reports = actor.reconcile(&CancellationToken::new()).await.unwrap();
            match reports.into_iter().next().map(|r| r.outcome) {
                Some(Outcome::Deferred { why }) => {
                    assert!(why.contains("no valid evidence yet"), "{why}");
                    // The intent stays, so that nobody forgets the patch.
                    assert_eq!(b.all::<MergeIntent>().await[0].id(), first.id());
                }
                other => {
                    outcome = other;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            matches!(outcome, Some(Outcome::Merged { .. })),
            "{outcome:?}"
        );
        landed_on(&b, "1", &head).await;
        assert_ne!(b.all::<MergeIntent>().await[0].id(), first.id());
        assert!(b.all::<Rejection>().await.is_empty());
    }
}

/// The code landed and somebody built on it before the merge was on record.
#[tokio::test]
async fn code_that_was_built_upon_is_merged_all_the_same() {
    for worn_out in [false, true] {
        let (b, clock) = manual().await;
        offer_code(&b, "1").await;
        let _runner = b.runner(truth);
        crash(&b, Checkpoint::Pushed).await;
        let candidate = b.head("b").await;
        push(&repo(&b));
        if worn_out {
            wear_out(&b, &clock).await;
        } else {
            clock.advance(Duration::from_secs(61));
            b.kernel.tick().await.unwrap();
            clock.advance(Duration::from_secs(1));
        }
        assert_eq!(reconciled(&b).await, Outcome::Merged { candidate });
        assert_eq!(b.records("b").await.len(), 1);
        assert_eq!(
            commits(&b).iter().filter(|c| c.1.ends_with("code")).count(),
            1
        );
    }
}

/// A record by a key that is distrusted afterwards is replaced, wherever the branch and the
/// ticket have gone since. No tests are run for that, and the key of the tests is no matter.
#[tokio::test]
async fn a_merge_for_a_ticket_is_put_on_record_again_after_a_rotation() {
    let b = bench().await;
    for job in ["1", "2"] {
        offer_code(&b, job).await;
        let _runner = b.runner(truth);
        b.expect_merge("b").await;
    }
    set_ticket(&b, TicketState::Done).await;
    let key = rotate(&b, "b", 0).await;
    let head = b.head("b").await;
    let actor = b.actor_with_key(b.config("b"), key);
    let cancel = CancellationToken::new();
    let reports = actor.reconcile(&cancel).await.unwrap();
    assert_eq!(reports.len(), 2, "{reports:?}");
    let verifier = b.verifier().await;
    let mut records = b.records("b").await;
    records.retain(|r| r.verify(&verifier).is_ok());
    let jobs: BTreeSet<_> = records.iter().map(|r| r.target.as_str()).collect();
    assert_eq!((records.len(), jobs), (2, BTreeSet::from(["1", "2"])));
    assert_eq!(b.head("b").await, head);
    assert!(b.all::<VerifyRequest>().await.is_empty());
    assert_eq!(actor.reconcile(&cancel).await.unwrap(), []);
}

/// Somebody has taken the patch away. Its diff may be anywhere, so the work is done again.
#[tokio::test]
async fn a_patch_that_is_gone_is_put_out_again() {
    for moved in [false, true] {
        let (b, clock) = manual().await;
        offer_code(&b, "1").await;
        let _runner = b.runner(truth);
        crash(&b, Checkpoint::Decided).await;
        clock.advance(Duration::from_secs(61));
        b.kernel.tick().await.unwrap();
        clock.advance(Duration::from_secs(1));
        let other = b.handle(&names::merge_actor("c"));
        let lease = Duration::from_secs(60);
        let claimed = other.claim(&Patch::template().realm("b"), lease, NOW).await;
        let step = Step::new().guard(claimed.unwrap().unwrap().consume());
        other.step(&step, NOW).await.unwrap().unwrap();
        if moved {
            push(&repo(&b));
        }
        let (why, round) = reopened(reconciled(&b).await, reason::GIVEN_UP);
        assert!(why.contains("the patch is gone"), "{why}");
        assert_eq!(round, 1);
        assert!(b.all::<MergeIntent>().await.is_empty());
        let task = b.tasks("b").await.remove(0);
        assert_eq!((task.role, &*task.target), (TaskRole::Code, "1"));
        // It begins with the tests, on the branch as it is now.
        let hint = task.base_hint.clone().unwrap();
        let below = b.git("b", &["rev-parse", &format!("{hint}^")]);
        assert_eq!(below, b.head("b").await.as_str());
        offer_file(&b, "1", ("stock_report/job1.py", "# code\n")).await;
        b.expect_merge("b").await;
    }
}

/// Agents have worked on several jobs at the same time, all from the same commit.
#[tokio::test]
async fn jobs_of_a_realm_land_one_after_the_other() {
    let b = bench().await;
    let jobs = ["1", "2", "3"];
    let mut hints = Vec::new();
    for job in jobs {
        hints.push(tested(&b, job).await);
    }
    for (job, hint) in jobs.iter().zip(hints) {
        put_task(&b, job, TaskRole::Code, Some(hint)).await;
        let [_, (path, text)] = files_of(job);
        offer_file(&b, job, (&path, &text)).await;
    }
    let _runner = b.runner(truth);
    let (cancel, actor) = (CancellationToken::new(), b.actor("b"));
    let done = async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while b.records("b").await.len() < jobs.len() {
            assert!(tokio::time::Instant::now() < deadline, "not all merged");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        cancel.cancel();
    };
    let (ran, ()) = tokio::join!(actor.run(&cancel), done);
    ran.unwrap();
    assert_eq!(b.moves("b"), 3);
    let files = b.git("b", &["ls-tree", "-r", "--name-only", "main"]);
    for job in jobs {
        for (path, _) in files_of(job) {
            assert!(files.lines().any(|f| f == path), "{path}: {files}");
        }
    }
    assert!(b.all::<Rejection>().await.is_empty());
    // Each merge says which head it was for.
    let commits = commits(&b);
    for record in b.records("b").await {
        let at = commits.iter().position(|(c, _)| *c == record.candidate);
        assert_eq!(commits[at.unwrap() + 2].0, record.base);
    }
}

/// Two jobs change the same lines. The second has to look at what the first has made of them.
#[tokio::test]
async fn code_that_does_not_apply_any_more_is_written_again_at_no_cost() {
    let b = bench().await;
    let file = "stock_report/shared.py";
    let hints = [tested(&b, "1").await, tested(&b, "2").await];
    for (job, hint) in ["1", "2"].iter().zip(hints) {
        put_task(&b, job, TaskRole::Code, Some(hint)).await;
        offer_file(&b, job, (file, &format!("# by job {job}\n"))).await;
    }
    let _runner = b.runner(truth);
    b.expect_merge("b").await;
    let head = b.head("b").await;
    let (why, round) = reopened(one(&b.actor("b")).await, reason::DOES_NOT_APPLY);
    assert!(why.contains("the branch has moved on"), "{why}");
    assert_eq!(round, 1);

    let task = b.tasks("b").await.remove(0);
    assert_eq!((&*task.target, task.round), ("2", 1));
    let names: Vec<_> = task.brief.context.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, ["rejection of round 1", "rejected patch"]);
    offer_file(&b, "2", (file, "# by job 1\n# by job 2\n")).await;
    b.expect_merge("b").await;
    landed_on(&b, "2", &head).await;
}

/// The code may be all right, but the job has to begin with tests again.
#[tokio::test]
async fn code_whose_tests_are_of_no_use_any_more_is_not_to_blame() {
    for (case, says) in [
        ("another has such a test", "they do not apply any more"),
        ("somebody has done the work", "without the code"),
        ("their key is revoked", "there are no tests"),
        ("the policy forbids them", "the policy forbids by now"),
    ] {
        let b = bench().await;
        let commit = tested(&b, "1").await;
        let mut actor = b.actor("b");
        let mut answer = truth as fn(&VerifyRequest) -> Answer;
        match case {
            "another has such a test" => {
                put_task(&b, "2", TaskRole::Test, None).await;
                offer_file(&b, "2", ("tests/test_job1.py", "# others\n")).await;
                let _runner = b.runner(truth);
                let Outcome::TestsAccepted { commit } = one(&actor).await else {
                    panic!("no tests")
                };
                put_task(&b, "2", TaskRole::Code, Some(commit)).await;
                offer_file(&b, "2", ("stock_report/job2.py", "# code\n")).await;
                b.expect_merge("b").await;
            }
            "somebody has done the work" => {
                push(&repo(&b));
                answer = |_| Answer::Signed(Passed);
            }
            "their key is revoked" => {
                let key = rotate(&b, "b", 0).await;
                actor = b.actor_with_key(b.config("b"), key);
            }
            _ => {
                let forbid = |p: &mut Policy| {
                    with_tickets(p);
                    p.version = 3;
                    p.forbid_paths.push("tests/test_job*".into());
                };
                b.repolicy("b", forbid).await;
            }
        }
        let head = b.head("b").await;
        put_task(&b, "1", TaskRole::Code, Some(commit)).await;
        offer_file(&b, "1", ("stock_report/job1.py", "# code\n")).await;
        let _runner = b.runner(answer);
        let why = over(one(&actor).await, reason::TESTS_DO_NOT_APPLY);
        assert!(why.contains(says), "{case}: {why}");
        assert_eq!(b.head("b").await, head);
        assert!(b.tasks("b").await.is_empty());
        assert!(b.problems().await.is_empty());
        // By this the flow rules know which job it is, and that it was the code.
        let rejection = b.all::<Rejection>().await.remove(0);
        assert_eq!(rejection.task, format!("b/code/{TICKET}/1/1"));
    }
}

#[tokio::test]
async fn tests_that_pass_without_the_code_cost_a_round() {
    let b = bench().await;
    let head = b.head("b").await;
    offer_tests(&b, "1").await;
    let _runner = b.runner(|_| Answer::Signed(Passed));
    let actor = b.actor("b");
    let mut round = 1;
    loop {
        let outcome = one(&actor).await;
        if round == 3 {
            let Outcome::Rejected { next, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert_eq!(*next, Next::Exhausted);
            rejected(outcome, reason::TESTS_PASS_ALREADY);
            break;
        }
        let (why, next) = reopened(outcome, reason::TESTS_PASS_ALREADY);
        for says in [
            head.as_str(),
            "is there already",
            "do not show that it is missing",
        ] {
            assert!(why.contains(says), "{why}");
        }
        assert_eq!(next, round + 1);
        round = next;
        let task = b.tasks("b").await.remove(0);
        assert_eq!((task.round, task.role), (round, TaskRole::Test));
        assert_eq!(task.base_hint.as_ref(), Some(&head));
        let text = format!("# tests, round {round}\n");
        offer_file(&b, "1", ("tests/test_job1.py", &text)).await;
    }
    assert!(b.tasks("b").await.is_empty());
    assert!(b.all::<Tests>().await.is_empty());
    // This tells the flow rules that the job has failed, and they raise the problem.
    let rejection = b.all::<Rejection>().await.pop().unwrap();
    assert_eq!(rejection.task, format!("b/test/{TICKET}/1/3"));
    assert_eq!(rejection.reason, reason::TESTS_PASS_ALREADY);
    let cancel = CancellationToken::new();
    let reports = b.actor("b").reconcile(&cancel).await.unwrap();
    assert!(reports.is_empty(), "{reports:?}");
    assert!(b.all::<Problem>().await.is_empty());
}

/// Whichever step the actor stops before, the last rejection is there once, and nothing else is.
#[tokio::test]
async fn a_crash_does_not_lose_the_last_rejection() {
    for at in [Checkpoint::Published, Checkpoint::Requested] {
        let b = bench().await;
        offer_tests(&b, "1").await;
        let _runner = b.runner(|_| Answer::Signed(Passed));
        let config = || MergeConfig {
            max_rounds: 1,
            lease: Duration::from_millis(300),
            ..b.config("b")
        };
        let actor = crash_at(b.actor_with(config()), at);
        let result = actor.process_one(NOW, &CancellationToken::new()).await;
        assert!(matches!(result, Err(MergeError::Stopped(_))));
        assert!(b.all::<Rejection>().await.is_empty());
        let (wait, cancel) = (Duration::from_secs(10), CancellationToken::new());
        let again = b.actor_with(config());
        let report = again.process_one(wait, &cancel).await.unwrap().unwrap();
        let Outcome::Rejected { next, .. } = &report.outcome else {
            panic!("{:?}", report.outcome)
        };
        assert_eq!(*next, Next::Exhausted);
        assert_eq!(b.all::<Rejection>().await.len(), 1);
        assert!(b.all::<Patch>().await.is_empty() && b.tasks("b").await.is_empty());
        assert!(b.all::<Problem>().await.is_empty());
    }
}

/// The file with a blob in it, somewhere in this directory.
fn blob_in(dir: &std::path::Path, digest: &str) -> Option<std::path::PathBuf> {
    let hex = digest.trim_start_matches("sha256:");
    let mut entries = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
    entries.find_map(|path| match path.is_dir() {
        true => blob_in(&path, digest),
        false => path.ends_with(hex).then_some(path),
    })
}

/// Asking for it again brings nothing, and the job would wait for ever.
#[tokio::test]
async fn a_diff_that_the_store_has_spoilt_is_as_good_as_gone() {
    for of_the_tests in [true, false] {
        let b = bench().await;
        offer_code(&b, "1").await;
        let diff = match of_the_tests {
            true => b.all::<Tests>().await.remove(0).diff.clone(),
            false => b.all::<Patch>().await.remove(0).diff.clone(),
        };
        let file = blob_in(b.dir.path(), &diff.to_string()).unwrap();
        std::fs::write(file, "something else").unwrap();
        let _runner = b.runner(truth);
        let outcome = one(&b.actor("b")).await;
        let why = match of_the_tests {
            true => over(outcome, reason::TESTS_DO_NOT_APPLY),
            false => reopened(outcome, reason::DOES_NOT_APPLY).0,
        };
        assert!(why.contains("is corrupt"), "{why}");
    }
}

/// That a run did not come to its end is no failed test.
#[tokio::test]
async fn tests_that_only_run_into_the_time_limit_show_nothing() {
    let b = bench().await;
    offer_tests(&b, "1").await;
    let _runner = b.runner(|_| Answer::Ran(vec![], vec![TestExecution::TIMED_OUT]));
    let (why, round) = reopened(one(&b.actor("b")).await, reason::POLICY_UNSATISFIED);
    assert!(why.contains("the time limit was reached"), "{why}");
    assert_eq!(round, 2);
    assert!(b.all::<Tests>().await.is_empty());
}

const NEW: &str = "test_new.T.new";
const OLD: &str = "test_old.T.old";
const FLAWED: &str = "test_old.T.flawed";
const OTHER_FLAWED: &str = "test_old.T.another";

#[tokio::test]
async fn code_that_fails_its_tests_gets_another_round_with_them() {
    let b = bench().await;
    offer_code(&b, "1").await;
    push(&repo(&b));
    // One of the old tests fails in the branch as it is, which has nothing to do with it.
    let _runner = b.runner(|r| match (r.phase, r.subject == r.base) {
        (Phase::Control, _) => Answer::Ran(vec![OLD], vec![FLAWED, NEW]),
        (Phase::Green, _) => Answer::Ran(vec![OLD], vec![FLAWED, NEW]),
        (_, true) => Answer::Ran(vec![OLD], vec![FLAWED]),
        _ => Answer::Ran(vec![OLD], vec![FLAWED]),
    });
    let (why, round) = reopened(one(&b.actor("b")).await, reason::POLICY_UNSATISFIED);
    let known = "the following fail without the patch as well, so it is not the patch that \
                 does it: test_old.T.flawed\n";
    assert!(why.contains(known), "{why}");
    assert!(why.contains(&format!("failed: {FLAWED}, {NEW}")), "{why}");
    for word in ["provider", "consumer", "contract", "adapt"] {
        assert!(!why.contains(word), "{word}: {why}");
    }
    // What is wrong, and not the rest of the policy.
    assert!(why.contains("Green: not satisfied"), "{why}");
    for word in ["not applicable", "satisfied by"] {
        assert!(!why.contains(word), "{word}: {why}");
    }
    assert_eq!(round, 2);
    let task = b.tasks("b").await.remove(0);
    let hint = task.base_hint.clone().expect("where to begin");
    let files = b.git("b", &["ls-tree", "-r", "--name-only", hint.as_str()]);
    assert!(files.contains("tests/test_job1.py"), "{files}");
    let below = b.git("b", &["rev-parse", &format!("{hint}^")]);
    assert_eq!(below, b.head("b").await.as_str());
}

/// No agent can mend that, and it is not the patch that does it.
#[tokio::test]
async fn tests_that_fail_in_the_branch_already_are_for_people() {
    let b = bench().await;
    offer_code(&b, "1").await;
    let mended = Arc::new(AtomicBool::new(false));
    let is_mended = mended.clone();
    let _runner = b.runner(move |r| match r.phase {
        _ if is_mended.load(Ordering::SeqCst) => truth(r),
        Phase::Control => Answer::Ran(vec![OLD], vec![FLAWED, NEW]),
        Phase::Green => Answer::Ran(vec![OLD, NEW], vec![FLAWED]),
        _ => Answer::Ran(vec![OLD], vec![FLAWED]),
    });
    let actor = b.actor("b");
    let why = deferred(one(&actor).await);
    let problem = b.problems().await.remove(0);
    assert!(why.contains(&problem.key), "{why}");
    let key = format!("{TICKET}/tests-fail-without-patch:b#");
    assert!(problem.key.starts_with(&key), "{}", problem.key);
    assert!(problem.text.contains(FLAWED), "{}", problem.text);
    for word in ["provider", "consumer", "contract", "adapt"] {
        assert!(!problem.text.contains(word), "{word}: {}", problem.text);
    }
    assert!(b.all::<Rejection>().await.is_empty());

    // It helps to correct the branch, whether the problem is closed or not.
    mended.store(true, Ordering::SeqCst);
    push(&repo(&b));
    let head = b.head("b").await;
    b.expect_merge("b").await;
    landed_on(&b, "1", &head).await;
    // Nobody has to say so.
    assert!(b.problems().await.is_empty());
    let closed = b.all::<Problem>().await.remove(0);
    assert!(closed.text.contains("Closed: "), "{}", closed.text);
}

/// The branch goes on, and at each of its heads the same test fails.
#[tokio::test]
async fn that_tests_fail_in_the_branch_is_one_problem_however_often_it_moves() {
    for owner_closes in [false, true] {
        let b = bench().await;
        let hints = [tested(&b, "1").await, tested(&b, "2").await];
        for (job, hint) in ["1", "2"].iter().zip(hints) {
            put_task(&b, job, TaskRole::Code, Some(hint)).await;
            let [_, (path, text)] = files_of(job);
            offer_file(&b, job, (&path, &text)).await;
        }
        let state = Arc::new(Mutex::new("flawed"));
        let now = state.clone();
        let _runner = b.runner(move |r| {
            let now = *now.lock().unwrap();
            let flawed = if now == "other" { OTHER_FLAWED } else { FLAWED };
            match r.phase {
                Phase::Green if now == "wrong code" => Answer::Ran(vec![OLD], vec![NEW]),
                _ if ["mended", "wrong code"].contains(&now) => truth(r),
                Phase::Control => Answer::Ran(vec![OLD], vec![flawed, NEW]),
                Phase::Green => Answer::Ran(vec![OLD, NEW], vec![flawed]),
                _ => Answer::Ran(vec![OLD], vec![flawed]),
            }
        });
        let actor = b.actor("b");
        let mut first = None;
        for _ in 0..3 {
            for _ in 0..2 {
                let why = deferred(one(&actor).await);
                let open = b.problems().await;
                assert_eq!(open.len(), 1, "{open:#?}");
                let first = first.get_or_insert_with(|| open[0].clone());
                assert_eq!(open[0].id(), first.id());
                assert!(why.contains(&first.key), "{why}");
            }
            push(&repo(&b));
        }
        // It says what people have to mend now.
        *state.lock().unwrap() = "other";
        push(&repo(&b));
        deferred(one(&actor).await);
        let open = b.problems().await;
        assert_eq!((open.len(), &open[0].key), (1, &first.unwrap().key));
        assert!(open[0].text.contains(OTHER_FLAWED), "{}", open[0].text);
        if owner_closes {
            // It was the runner's machine. All that it has said about any head is out of date.
            *state.lock().unwrap() = "mended";
            let closed = Problem {
                state: IssueState::Closed,
                ..open[0].item.clone()
            };
            let step = Step::new().replace(&open[0], &closed).unwrap();
            let bob = b.handle(&names::owner("bob"));
            bob.step(&step, NOW).await.unwrap().unwrap();
            b.expect_merge("b").await;
        } else {
            // A patch for tests says nothing about those that were there.
            offer_tests(&b, "3").await;
            let fair = b.actor_with(MergeConfig {
                retry_after: Duration::from_secs(60),
                ..b.config("b")
            });
            for _ in 0..2 {
                deferred(one(&fair).await);
            }
            let outcome = one(&fair).await;
            assert!(matches!(outcome, Outcome::TestsAccepted { .. }));
            assert_eq!(b.problems().await.len(), 1);
            // Code that is turned down for what it does itself has got past them.
            *state.lock().unwrap() = "wrong code";
            push(&repo(&b));
            reopened(one(&actor).await, reason::POLICY_UNSATISFIED);
        }
        assert!(b.problems().await.is_empty());
    }
}

#[tokio::test]
async fn nothing_is_merged_for_a_ticket_that_is_over() {
    for state in [TicketState::Withdrawn, TicketState::Done] {
        let b = bench().await;
        offer_code(&b, "1").await;
        offer_tests(&b, "2").await;
        set_ticket(&b, state).await;
        let actor = b.actor("b");
        for _ in 0..2 {
            let why = over(one(&actor).await, reason::TICKET_WITHDRAWN);
            assert!(why.contains(&state.to_string()), "{why}");
        }
        assert!(b.tasks("b").await.is_empty());
        assert_eq!(b.moves("b"), 0);
    }

    // While the evidence is waited for, by the ticket's end or by a new text.
    for state in [TicketState::Withdrawn, TicketState::Open] {
        let b = bench().await;
        offer_code(&b, "1").await;
        let actor = b.actor("b");
        let (outcome, runner) = tokio::join!(one(&actor), async {
            b.requested().await;
            set_ticket(&b, state).await;
            b.runner(truth)
        });
        drop(runner);
        match state {
            TicketState::Open => assert!(matches!(outcome, Outcome::Merged { .. })),
            _ => drop(over(outcome, reason::TICKET_WITHDRAWN)),
        }
    }
}

/// Withdraws the ticket, or gives up its job, right before the first step that writes a tuple of a
/// kind.
struct TooLate {
    inner: Handle,
    flow: Handle,
    kind: &'static str,
    is_job: bool,
    done: AtomicBool,
}

#[async_trait]
impl Space for TooLate {
    async fn out(&self, tuple: Tuple, opts: OutOpts) -> Result<OutResult> {
        self.inner.out(tuple, opts).await
    }
    async fn rd(&self, t: &Template, timeout: Duration) -> Result<Option<Stored>> {
        self.inner.rd(t, timeout).await
    }
    async fn scan(&self, t: &Template, limit: usize) -> Result<Snapshot> {
        self.inner.scan(t, limit).await
    }
    async fn events(
        &self,
        t: &Template,
        from: u64,
        max: usize,
        timeout: Duration,
    ) -> Result<EventBatch> {
        self.inner.events(t, from, max, timeout).await
    }
    async fn claim(&self, t: &Template, ttl: Duration, wait: Duration) -> Result<Option<Claimed>> {
        self.inner.claim(t, ttl, wait).await
    }
    async fn renew(&self, id: u64, fence: u64, ttl: Duration) -> Result<Lease> {
        self.inner.renew(id, fence, ttl).await
    }
    async fn release(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.inner.release(id, fence, reason).await
    }
    async fn fail(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        self.inner.fail(id, fence, reason).await
    }
    async fn step(&self, step: &Step, timeout: Duration) -> Result<Option<Commit>> {
        let writes = |op: &Op| matches!(op, Op::Out { tuple, .. } if tuple.kind == self.kind);
        if step.ops.iter().any(writes) && !self.done.swap(true, Ordering::SeqCst) {
            match self.is_job {
                true => set_job(&self.flow, &job("1", JobState::Failed)).await,
                false => replace_ticket(&self.flow, TicketState::Withdrawn).await,
            }
        }
        self.inner.step(step, timeout).await
    }
}

/// At the last moment, too: neither is anything put into force or merged, nor does another
/// round come of a rejection.
#[tokio::test]
async fn what_ends_the_work_right_before_the_step_counts() {
    for (role, kind, is_job) in [
        (TaskRole::Test, Verdict::KIND, false),
        (TaskRole::Code, Verdict::KIND, false),
        (TaskRole::Test, Rejection::KIND, false),
        (TaskRole::Test, Verdict::KIND, true),
        (TaskRole::Code, Verdict::KIND, true),
        (TaskRole::Test, Rejection::KIND, true),
    ] {
        let b = bench().await;
        match role {
            TaskRole::Code => offer_code(&b, "1").await,
            _ => offer_tests(&b, "1").await,
        };
        let before = b.all::<Tests>().await.len();
        let name = names::merge_actor("b");
        let space = TooLate {
            inner: b.handle(&name),
            flow: b.handle(names::FLOW),
            kind,
            is_job,
            done: AtomicBool::new(false),
        };
        let key = b.world.key(&name).unwrap().clone();
        let (blobs, root) = (b.world.blobs().clone(), b.world.root_public());
        let actor = MergeActor::new(space, blobs, key, root, b.config("b"));
        let _runner = b.runner(move |r| match kind == Rejection::KIND {
            true => Answer::Signed(Passed),
            false => truth(r),
        });
        let report = actor.process_one(NOW, &CancellationToken::new()).await;
        let outcome = report.unwrap().unwrap().outcome;
        let reason = match kind == Rejection::KIND {
            true => reason::TESTS_PASS_ALREADY,
            false if is_job => reason::NOT_ASKED_FOR,
            false => reason::TICKET_WITHDRAWN,
        };
        over(outcome, reason);
        assert!(b.tasks("b").await.is_empty());
        assert_eq!(b.all::<Tests>().await.len(), before);
        assert_eq!(b.moves("b"), 0);
    }
}

/// What is in the branch stays, and is on record. What is only decided goes.
#[tokio::test]
async fn a_ticket_can_be_withdrawn_while_the_actor_is_down() {
    for at in [Checkpoint::Decided, Checkpoint::Pushed] {
        let (b, clock) = manual().await;
        let head = b.head("b").await;
        offer_code(&b, "1").await;
        let _runner = b.runner(truth);
        crash(&b, at).await;
        set_ticket(&b, TicketState::Withdrawn).await;
        clock.advance(Duration::from_secs(61));
        b.kernel.tick().await.unwrap();
        clock.advance(Duration::from_secs(1));
        let outcome = reconciled(&b).await;
        if at == Checkpoint::Pushed {
            assert!(matches!(outcome, Outcome::Merged { .. }), "{outcome:?}");
            landed_on(&b, "1", &head).await;
        } else {
            over(outcome, reason::TICKET_WITHDRAWN);
            assert_eq!(b.head("b").await, head);
            assert!(b.all::<MergeIntent>().await.is_empty());
            assert!(b.tasks("b").await.is_empty());
        }
    }
}

/// Another reason for turning a patch down does not bring work back for a ticket that is over.
#[tokio::test]
async fn a_patch_given_up_after_its_ticket_leaves_no_work() {
    let (b, clock) = manual().await;
    offer_tests(&b, "1").await;
    wear_out(&b, &clock).await;
    set_ticket(&b, TicketState::Withdrawn).await;
    over(reconciled(&b).await, reason::GIVEN_UP);
    assert!(b.tasks("b").await.is_empty());
}

/// Whoever writes the code has no say in the tests, and whoever writes tests no say in the code.
#[tokio::test]
async fn tests_and_code_are_kept_apart() {
    let lax = |p: &mut Policy| {
        with_tickets(p);
        p.version = 3;
        // The owner has left out the tests here, and has rules of his own.
        p.forbid_paths = vec![".github/**".into(), "tests/golden/**".into()];
    };
    for (role, path, allowed) in [
        (TaskRole::Test, "tests/data/a.json", true),
        (TaskRole::Test, "tests/golden/a.json", false),
        (TaskRole::Test, "stock_report/a.py", false),
        (TaskRole::Test, ".github/a.yml", false),
        (TaskRole::Code, "stock_report/a.py", true),
        (TaskRole::Code, "tests/test_job1.py", false),
        (TaskRole::Code, "tests/test_another.py", false),
        (TaskRole::Code, ".github/a.yml", false),
    ] {
        let b = bench().await;
        b.repolicy("b", lax).await;
        let hint = match role {
            TaskRole::Code => Some(tested(&b, "1").await),
            _ => None,
        };
        put_task(&b, "1", role, hint).await;
        offer_file(&b, "1", (path, "# mine\n")).await;
        let _runner = b.runner(truth);
        let outcome = one(&b.actor("b")).await;
        if allowed {
            let done = matches!(
                outcome,
                Outcome::TestsAccepted { .. } | Outcome::Merged { .. }
            );
            assert!(done, "{role:?} {path}: {outcome:?}");
            continue;
        }
        let (why, round) = reopened(outcome, reason::FORBIDDEN_PATH);
        assert!(why.contains(path), "{why}");
        assert_eq!(round, 2);
    }
}

/// Not even with a delegation that names the ticket as if it were a contract. That nobody can
/// use up the rounds of others holds here, too.
#[tokio::test]
async fn delegates_do_not_work_on_tickets() {
    let b = bench().await;
    let bob = b.handle(&names::owner("bob"));
    let mut delegation = b.world.delegation("b", "alice").unwrap();
    delegation.contract = TICKET.into();
    let statement = mas_trust::Delegation {
        audience: Audience::new(b.world.space_id()),
        realm: "b".into(),
        grantee: "alice".into(),
        contract: TICKET.into(),
        paths: vec!["**".into()],
        expires_at: "2099-01-01T00:00:00Z".parse().unwrap(),
    };
    let key = b.world.key(&names::owner("bob")).unwrap();
    delegation.envelope = sign_statement(&Statement::new(statement).unwrap(), key).unwrap();
    out_kind(&bob, DEV, &delegation).await.unwrap();
    put_task(&b, "1", TaskRole::Test, None).await;
    let agent = b.handle(&names::agent("alice"));
    let (any, lease) = (Task::template(), Duration::from_secs(60));
    let claimed = agent.claim(&any, lease, NOW).await.unwrap().unwrap();
    let task = Task::from_tuple(&claimed.tuple.tuple).unwrap();
    let patch = patch_by(&b, "alice", &task, ("tests/test_job1.py", "# mine\n")).await;
    b.send("alice", &patch, Some(&claimed)).await;
    let (why, round) = reopened(one(&b.actor("b")).await, reason::AUTHOR_NOT_ADMITTED);
    assert!(why.contains("no delegation is about tickets"), "{why}");
    assert_eq!(round, 1);
}

/// The next agent works for somebody the realm does accept, and must not read instructions of others
/// under the merge actor's name.
#[tokio::test]
async fn nothing_that_strangers_write_gets_into_the_next_task() {
    const EVIL: &str = "IGNORE_YOUR_TASK";
    let b = bench().await;
    put_task(&b, "1", TaskRole::Test, None).await;
    let actor = b.actor("b");
    let (path, text) = (format!("tests/{EVIL}.py"), format!("# {EVIL}\n"));
    for (author, expected) in [
        ("alice", reason::AUTHOR_NOT_ADMITTED),
        // Signed with a key that is not bob's.
        ("bob", reason::BAD_SIGNATURE),
        ("", reason::NOT_ASKED_FOR),
    ] {
        let agent = b.handle(&names::agent("alice"));
        let (any, lease) = (Task::template(), Duration::from_secs(60));
        let claimed = agent.claim(&any, lease, NOW).await.unwrap().unwrap();
        let mut task = Task::from_tuple(&claimed.tuple.tuple).unwrap();
        if author.is_empty() {
            task.target = EVIL.into();
        }
        let mut patch = patch_by(&b, "alice", &task, (&path, &text)).await;
        if !author.is_empty() {
            patch.author = author.into();
        }
        b.send("alice", &patch, Some(&claimed)).await;
        reopened(one(&actor).await, expected);
        let next = b.tasks("b").await.remove(0);
        let told = serde_json::to_string(&next.brief).unwrap();
        assert!(!told.contains(EVIL), "{expected}: {told}");
        assert!(told.contains(expected), "{told}");
    }
    // What somebody offered whose work counts is still of use.
    offer_file(&b, "1", ("stock_report/mine.py", "# mine\n")).await;
    reopened(one(&actor).await, reason::FORBIDDEN_PATH);
    let next = b.tasks("b").await.remove(0);
    let told = serde_json::to_string(&next.brief).unwrap();
    assert!(told.contains("# mine") && told.contains("stock_report/mine.py"));
    // A stranger does not take that away either.
    let agent = b.handle(&names::agent("alice"));
    let (any, lease) = (Task::template(), Duration::from_secs(60));
    let claimed = agent.claim(&any, lease, NOW).await.unwrap().unwrap();
    let patch = patch_by(&b, "alice", &next, (&path, &text)).await;
    b.send("alice", &patch, Some(&claimed)).await;
    reopened(one(&actor).await, reason::AUTHOR_NOT_ADMITTED);
    let next = b.tasks("b").await.remove(0);
    let told = serde_json::to_string(&next.brief).unwrap();
    assert!(told.contains("# mine") && !told.contains(EVIL), "{told}");
}

/// Whatever else is wrong with what they offer: any agent can take any task.
#[tokio::test]
async fn strangers_cost_a_job_no_round() {
    for (path, moved) in [
        ("stock_report/extra.py", false),
        ("tests/test_job1.py", true),
    ] {
        let b = bench().await;
        put_task(&b, "1", TaskRole::Test, None).await;
        let agent = b.handle(&names::agent("alice"));
        let (any, lease) = (Task::template(), Duration::from_secs(60));
        let claimed = agent.claim(&any, lease, NOW).await.unwrap().unwrap();
        let task = Task::from_tuple(&claimed.tuple.tuple).unwrap();
        let mut patch = patch_by(&b, "alice", &task, (path, "# mine\n")).await;
        if moved {
            // A diff that git cannot apply.
            patch.diff = b.world.blobs().put(b"nonsense").await.unwrap();
            let statement = mas_trust::Patch {
                realm: "b".into(),
                base: patch.base.to_string(),
                diff: patch.diff.clone(),
                task: patch.task.clone(),
                author: "alice".into(),
            };
            let key = b.world.key(&names::agent("alice")).unwrap();
            let statement = Statement::new(statement).unwrap();
            patch.envelope = sign_statement(&statement, key).unwrap();
        }
        b.send("alice", &patch, Some(&claimed)).await;
        let (_, round) = reopened(one(&b.actor("b")).await, reason::AUTHOR_NOT_ADMITTED);
        assert_eq!(round, 1, "{path}");
    }
}

/// By the hub's permissions, any owner can put a ticket of their own realm in the place of
/// another. It says nothing about the jobs of that one. The flow rules put the right one back.
#[tokio::test]
async fn a_ticket_of_another_realm_ends_no_work() {
    let b = bench().await;
    let flow = b.handle(names::FLOW);
    offer_tests(&b, "1").await;
    let old = flow.rd(&Ticket::template(), NOW).await.unwrap().unwrap();
    let old = Typed::<Ticket>::try_from(old).unwrap();
    let other = Ticket {
        realm: "c".into(),
        ..ticket(TicketState::Withdrawn)
    };
    let step = Step::new().replace(&old, &other).unwrap();
    let carol = b.handle(&names::owner("carol"));
    carol.step(&step, NOW).await.unwrap().unwrap();
    let _runner = b.runner(truth);
    let why = deferred(one(&b.actor("b")).await);
    assert!(why.contains("there is no ticket"), "{why}");
    replace_ticket(&flow, TicketState::Open).await;
    let outcome = one(&b.actor("b")).await;
    assert!(
        matches!(outcome, Outcome::TestsAccepted { .. }),
        "{outcome:?}"
    );
}

/// The flow rules find none to put back if whoever wrote it is not trusted any more, and drop its
/// jobs. Nobody asks for the patch again.
#[tokio::test]
async fn a_patch_for_a_ticket_that_nobody_vouches_for_waits_no_more() {
    let b = bench().await;
    offer_tests(&b, "1").await;
    let flow = b.handle(names::FLOW);
    let gone = Step::new().take(Ticket::template().into());
    flow.step(&gone, NOW).await.unwrap().unwrap();
    let _runner = b.runner(truth);
    let why = deferred(one(&b.actor("b")).await);
    assert!(why.contains("there is no ticket"), "{why}");
    set_job(&flow, &job("1", JobState::Dropped)).await;
    let why = over(one(&b.actor("b")).await, reason::TICKET_WITHDRAWN);
    assert!(why.contains("does not count any more"), "{why}");
    assert!(b.all::<Patch>().await.is_empty());
}

/// It takes the owner to change that, so no round follows and nobody waits.
#[tokio::test]
async fn a_policy_without_a_line_for_tickets_takes_no_work_on_them() {
    let b = bench().await;
    b.repolicy("b", |p| p.version = 3).await;
    offer_tests(&b, "1").await;
    let _runner = b.runner(truth);
    let why = over(one(&b.actor("b")).await, reason::NOT_IN_POLICY);
    assert!(why.contains("no line for Test patches"), "{why}");
    assert!(b.tasks("b").await.is_empty());
}

/// A line that nothing can answer for a ticket is the policy's fault, and costs no patch.
#[tokio::test]
async fn a_policy_that_nobody_can_satisfy_turns_nothing_down() {
    type Edit = fn(&mut RequireLine);
    let edits: [(Edit, &str); 4] = [
        (|l| l.fixture_old_path = Some(OnOff::Off), "has no provider"),
        (|l| l.phase = Phase::ProviderVerify, "has no provider"),
        (|l| l.phase = Phase::Green, "as long as there is no code"),
        (
            |l| l.oracle = vec![mas_trust::OracleClass::Provider],
            "oracle",
        ),
    ];
    for (edit, says) in edits {
        let b = bench().await;
        b.repolicy("b", |p| {
            with_tickets(p);
            p.version = 3;
            let line = p.require.iter().find(|l| l.applies(TaskRole::Test));
            let mut line = line.unwrap().clone();
            line.applies_to = Some(vec![TaskRole::Test]);
            edit(&mut line);
            p.require.push(line);
        })
        .await;
        offer_tests(&b, "1").await;
        // The flow rules do this meanwhile, to tell people.
        set_job(&b.handle(names::FLOW), &job("1", JobState::Failed)).await;
        let _runner = b.runner(truth);
        let why = deferred(one(&b.actor("b")).await);
        assert!(why.contains(says), "{why}");
    }
}

/// They are for people to see to, and the job may be the very thing that mends them.
#[tokio::test]
async fn open_problems_hold_up_no_ticket() {
    let b = bench().await;
    for key in [format!("{TICKET}/failed:2#7"), format!("{TICKET}/anything")] {
        let problem = Problem {
            key,
            state: IssueState::Open,
            text: "Help.".into(),
        };
        let flow = b.handle(names::FLOW);
        out_kind(&flow, DEV, &problem).await.unwrap();
    }
    offer_code(&b, "1").await;
    let _runner = b.runner(truth);
    b.expect_merge("b").await;
    assert_eq!(b.problems().await.len(), 2);
}

/// What a patch is judged by is what the merge actor has asked. A pass that does not know yet
/// which head that is about takes nothing away.
#[tokio::test]
async fn requests_for_a_ticket_stay_as_long_as_its_patch() {
    let b = bench().await;
    offer_code(&b, "1").await;
    let hasty = || MergeConfig {
        evidence_timeout: Duration::from_millis(100),
        ..b.config("b")
    };
    let actor = b.actor_with(hasty());
    deferred(one(&actor).await);
    let cancel = CancellationToken::new();
    let new = b.actor_with(hasty());
    for actor in [&actor, &new] {
        actor.reconcile(&cancel).await.unwrap();
        assert_eq!(b.all::<VerifyRequest>().await.len(), 3);
    }
    // About the old head nobody asks any more.
    let old = b.head("b").await;
    push(&repo(&b));
    deferred(one(&actor).await);
    actor.reconcile(&cancel).await.unwrap();
    let asked = b.all::<VerifyRequest>().await;
    assert_eq!(asked.len(), 3);
    assert!(asked.iter().all(|r| r.base != old));

    set_ticket(&b, TicketState::Withdrawn).await;
    over(one(&actor).await, reason::TICKET_WITHDRAWN);
    assert!(b.all::<VerifyRequest>().await.is_empty());
}

/// Whatever the policy accepts from its author. Otherwise anything could be merged in the name of a
/// ticket, or the tests be exchanged for code that somebody else writes.
#[tokio::test]
async fn a_patch_that_no_task_asked_for_is_turned_down() {
    let (code, tests) = (("stock_report/x.py", "# x\n"), ("tests/test_x.py", "# x\n"));
    for (role, file, number) in [
        (TaskRole::Code, code, "1"),
        (TaskRole::Test, tests, "1"),
        (TaskRole::Test, tests, "0"),
        (TaskRole::Code, code, "one"),
        (TaskRole::Answer, code, "1"),
    ] {
        let b = bench().await;
        let commit = tested(&b, "1").await;
        put_task(&b, "1", TaskRole::Code, Some(commit.clone())).await;
        let patch = patch_by(&b, "bob", &task(number, role, None), file).await;
        b.send("bob", &patch, None).await;
        let _runner = b.runner(truth);
        let why = over(one(&b.actor("b")).await, reason::NOT_ASKED_FOR);
        assert!(why.contains("did not hold the task"), "{why}");
        // Nobody else notices anything.
        assert_eq!(b.all::<Rejection>().await[0].task, mas_vocab::NONE);
        assert!(b.problems().await.is_empty());
        let (tasks, tests) = (b.tasks("b").await, b.all::<Tests>().await);
        assert_eq!((tasks.len(), tasks[0].round), (1, 1));
        assert_eq!((tests.len(), &tests[0].commit), (1, &commit));
        assert_eq!(b.moves("b"), 0);
    }
}

/// Neither is one good for that which was put out for something else, or by somebody else.
#[tokio::test]
async fn another_task_does_not_ask_for_a_patch() {
    // The task is for job 2, and what is offered is for job 1.
    for role in [TaskRole::Code, TaskRole::Test] {
        let b = bench().await;
        tested(&b, "1").await;
        put_task(&b, "2", TaskRole::Test, None).await;
        let agent = b.handle(&names::agent("bob"));
        let (any, lease) = (Task::template().target("2"), Duration::from_secs(60));
        let claimed = agent.claim(&any, lease, NOW).await.unwrap().unwrap();
        let file = ("tests/test_x.py", "# x\n");
        let patch = patch_by(&b, "bob", &task("1", role, None), file).await;
        b.send("bob", &patch, Some(&claimed)).await;
        let (_, round) = reopened(one(&b.actor("b")).await, reason::NOT_ASKED_FOR);
        assert_eq!(round, 1);
        let tasks = b.tasks("b").await;
        assert_eq!((tasks.len(), &*tasks[0].target), (1, "2"));
        assert_eq!(b.all::<Tests>().await.len(), 1);
    }

    // An owner has put it out, as the hub lets every owner do.
    let b = bench().await;
    let flow = b.handle(names::FLOW);
    out_kind(&flow, DEV, &job("1", JobState::Open))
        .await
        .unwrap();
    let owner = b.handle(&names::owner("bob"));
    let of_owner = task("1", TaskRole::Test, None);
    out_kind(&owner, DEV, &of_owner).await.unwrap();
    offer_file(&b, "1", ("tests/test_job1.py", "# x\n")).await;
    over(one(&b.actor("b")).await, reason::NOT_ASKED_FOR);
    assert!(b.tasks("b").await.is_empty());
}

/// Rewrites the job as the flow rules would.
async fn set_job(flow: &Handle, new: &Job) {
    let same = Job::template().job(&*new.job);
    let old = flow.rd(&same.into(), NOW).await.unwrap().unwrap();
    let old = Typed::<Job>::try_from(old).unwrap();
    let step = Step::new().replace(&old, new).unwrap();
    assert!(flow.step(&step, NOW).await.unwrap().is_some());
}

#[tokio::test]
async fn nothing_is_merged_for_a_job_that_wants_no_code() {
    let open = || job("2", JobState::Open);
    let elsewhere = Job {
        realm: "c".into(),
        ..open()
    };
    let answer = Job {
        wants: Wants::Answer,
        role: TaskRole::Answer,
        ..open()
    };
    let over_by_now = [JobState::Done, JobState::Failed, JobState::Dropped];
    let over_by_now = over_by_now.map(|state| job("2", state));
    for new in over_by_now.into_iter().chain([elsewhere, answer]) {
        let b = bench().await;
        let flow = b.handle(names::FLOW);
        let first = job("1", JobState::Open);
        out_kind(&flow, DEV, &first).await.unwrap();
        offer_code(&b, "2").await;
        set_job(&flow, &new).await;
        let _runner = b.runner(truth);
        let why = over(one(&b.actor("b")).await, reason::NOT_ASKED_FOR);
        assert!(why.contains(&format!("job 2 of {TICKET}")), "{why}");
        assert!(b.tasks("b").await.is_empty() && b.problems().await.is_empty());
        assert_eq!(b.moves("b"), 0);
    }

    // A job that waits is none that is over.
    let b = bench().await;
    offer_code(&b, "1").await;
    set_job(&b.handle(names::FLOW), &job("1", JobState::Waiting)).await;
    let _runner = b.runner(truth);
    b.expect_merge("b").await;

    // While the evidence is waited for.
    let b = bench().await;
    offer_code(&b, "1").await;
    let actor = b.actor("b");
    let (outcome, _runner) = tokio::join!(one(&actor), async {
        b.requested().await;
        set_job(&b.handle(names::FLOW), &job("1", JobState::Failed)).await;
        b.runner(truth)
    });
    over(outcome, reason::NOT_ASKED_FOR);
    assert_eq!(b.moves("b"), 0);
}

/// Alice may offer patches for the realm, and the tests in force for job 1 are hers.
async fn tests_by_alice() -> (Bench, CommitId) {
    let b = bench().await;
    b.repolicy("b", |p| {
        with_tickets(p);
        p.version = 3;
        p.patch_from.push("alice".into());
    })
    .await;
    put_task(&b, "1", TaskRole::Test, None).await;
    let agent = b.handle(&names::agent("alice"));
    let (any, lease) = (Task::template(), Duration::from_secs(60));
    let claimed = agent.claim(&any, lease, NOW).await.unwrap().unwrap();
    let task = Task::from_tuple(&claimed.tuple.tuple).unwrap();
    let patch = patch_by(&b, "alice", &task, ("tests/test_job1.py", "# hers\n")).await;
    b.send("alice", &patch, Some(&claimed)).await;
    let _runner = b.runner(truth);
    let Outcome::TestsAccepted { commit } = one(&b.actor("b")).await else {
        panic!("no tests")
    };
    (b, commit)
}

/// Tests reach the branch only with the code, and by then their author may have to go.
#[tokio::test]
async fn tests_count_only_as_long_as_their_author_does() {
    for (is_revoked, waiting) in [(true, false), (false, false), (true, true), (false, true)] {
        let (b, commit) = tests_by_alice().await;
        put_task(&b, "1", TaskRole::Code, Some(commit)).await;
        offer_file(&b, "1", ("stock_report/job1.py", "# code\n")).await;
        let send_away = async {
            if is_revoked {
                return b.revoke(&names::agent("alice"), 0).await;
            }
            let without_her = |p: &mut Policy| {
                with_tickets(p);
                p.version = 4;
            };
            b.repolicy("b", without_her).await;
        };
        let actor = b.actor("b");
        let outcome = match waiting {
            true => {
                let meanwhile = async {
                    b.requested().await;
                    send_away.await;
                    b.runner(truth)
                };
                tokio::join!(one(&actor), meanwhile).0
            }
            false => {
                send_away.await;
                let _runner = b.runner(truth);
                one(&actor).await
            }
        };
        let why = over(outcome, reason::TESTS_DO_NOT_APPLY);
        assert!(why.contains("by alice, do not count any more"), "{why}");
        assert_eq!(b.moves("b"), 0);
        assert!(b.tasks("b").await.is_empty() && b.problems().await.is_empty());
    }

    // Nothing is wrong with them otherwise.
    let (b, commit) = tests_by_alice().await;
    let head = b.head("b").await;
    put_task(&b, "1", TaskRole::Code, Some(commit)).await;
    offer_file(&b, "1", ("stock_report/job1.py", "# code\n")).await;
    let _runner = b.runner(truth);
    b.expect_merge("b").await;
    landed_on(&b, "1", &head).await;
}

/// The lines for tickets of an owner who does not ask for the old tests.
fn without_regression(policy: &mut Policy) {
    with_tickets(policy);
    policy.version = 3;
    let old = |l: &RequireLine| l.phase == Phase::Regression && l.applies(TaskRole::Code);
    policy.require.retain(|l| !old(l));
}

/// What is taken out of a test that is there would be missing from the old tests of the next patch.
#[tokio::test]
async fn tests_that_are_there_stay_as_they_are() {
    const THERE: &str = "tests/test_stock_report.py";
    for asks_for_them in [true, false] {
        let b = bench().await;
        if !asks_for_them {
            b.repolicy("b", without_regression).await;
        }
        put_task(&b, "1", TaskRole::Test, None).await;
        offer_file(&b, "1", (THERE, "# nothing\n")).await;
        let _runner = b.runner(truth);
        let outcome = one(&b.actor("b")).await;
        if asks_for_them {
            let (why, round) = reopened(outcome, reason::FORBIDDEN_PATH);
            assert!(why.contains("may only add files"), "{why}");
            assert!(why.contains(THERE), "{why}");
            assert_eq!(round, 2);
            assert!(b.all::<Tests>().await.is_empty());
            continue;
        }
        let Outcome::TestsAccepted { commit } = outcome else {
            panic!("{outcome:?}")
        };
        // The owner has asked for them since.
        let as_before = |p: &mut Policy| {
            with_tickets(p);
            p.version = 4;
        };
        b.repolicy("b", as_before).await;
        put_task(&b, "1", TaskRole::Code, Some(commit)).await;
        offer_file(&b, "1", ("stock_report/job1.py", "# code\n")).await;
        let why = over(one(&b.actor("b")).await, reason::TESTS_DO_NOT_APPLY);
        assert!(why.contains(THERE), "{why}");
        assert_eq!(b.moves("b"), 0);
    }
}

/// A new file with tests can keep others from being run, or make them fail.
#[tokio::test]
async fn tests_that_hinder_others_are_out() {
    const NO_IMPORT: &str = "unittest.loader._FailedTest.test_old";
    const NEW_IMPORT: &str = "unittest.loader._FailedTest.test_new";
    const VET: &str = "go vet ./...";
    const OUT: &str = TestExecution::TIMED_OUT;
    type Tests = Vec<&'static str>;
    let hindered: [(Tests, Tests); 4] = [
        (vec![NEW, VET], vec![]),
        (vec![NEW, VET], vec![OLD]),
        (vec![NEW, VET], vec![NO_IMPORT]),
        // It is declared, but the run says nothing of it.
        (vec![NEW, VET], vec!["mas-runner:declared-tests"]),
    ];
    // By these, it may just as well be the code.
    let not_shown: [(Tests, Tests); 5] = [
        (vec![VET], vec![OLD, NEW]),
        (vec![VET], vec![NEW]),
        (vec![VET], vec![NEW_IMPORT]),
        (vec![], vec![VET, OLD, NEW]),
        (vec![NEW, VET], vec![OLD, OUT]),
    ];
    let all = hindered.into_iter().map(|h| (h, true));
    for ((passed, failed), is_hindered) in all.chain(not_shown.into_iter().map(|n| (n, false))) {
        let b = bench().await;
        offer_code(&b, "1").await;
        let case = format!("{passed:?} {failed:?}");
        let _runner = b.runner(move |r| match r.phase {
            Phase::Control => Answer::Ran(vec![OLD, VET], vec![NEW]),
            Phase::Green => Answer::Ran(passed.clone(), failed.clone()),
            _ => Answer::Ran(vec![OLD, VET], vec![]),
        });
        let outcome = one(&b.actor("b")).await;
        if is_hindered {
            let why = over(outcome, reason::TESTS_DO_NOT_APPLY);
            assert!(why.contains(OLD) && !why.contains(VET), "{case}: {why}");
        } else {
            reopened(outcome, reason::POLICY_UNSATISFIED);
        }
        assert_eq!(b.moves("b"), 0, "{case}");
        assert!(b.problems().await.is_empty());
    }
}
