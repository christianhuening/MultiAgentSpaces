//! The story itself. Every sentence is built from tuples and events the demo has seen, from
//! repositories it has read, or from what a command printed.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::code::{self, Served, Toolchain, NEW, OLD};
use super::history::{Seen, Stop, Told};
use super::stage::{Stage, HUB};
use super::tell::Teller;
use crate::checkout::Checkout;
use crate::evidence::named_statements;
use crate::process::is_running;
use crate::{Error, Result};
use mas_core::{EventKind, Space, Stored, Template};
use mas_demo::{names, Language, CONSUMERS, CONTRACT, PROVIDER};
use mas_flow::Removal;
use mas_trust::{Phase, TaskRole, TestExecution, TestResult};
use mas_vocab::kinds::{
    Change, Delegation, Evidence, MergeRecord, Obligation, ObligationState, OpenTo, Patch,
    Question, Rejection, Task, TestKit, Usage, Verdict, VerifyRequest,
};
use mas_vocab::{BlobStore, Typed, DEFAULT_SPACE};

const FLOW: &str = "flow";
const RUNNER: &str = "runner";
const ALICE: &str = "worker-alice";
const BOB_1: &str = "worker-bob-1";
const BOB_2: &str = "worker-bob-2";
const CAROL_1: &str = "worker-carol-1";
const CAROL_2: &str = "worker-carol-2";

/// How long an agent may live on after its worker was killed.
const GONE: Duration = Duration::from_secs(10);

/// The question Bob raises.
const LOCUS: &str = "item.quantity";
const QUESTION: &str = "Can quantity be absent for an item that was never counted?";
const ANSWER: &str = "No. Every item has a quantity; it is 0 if there are none.";

/// Most lines shown from the log of a test run.
const LOG_LINES: usize = 3;

/// Limits for one task of the Claude CLI in this demo. Its tasks are small.
pub(super) const MAX_TURNS: u32 = 60;
pub(super) const MAX_WALL_CLOCK: Duration = Duration::from_secs(15 * 60);

/// What the honest agents are.
#[derive(Debug, Clone)]
pub(super) enum Agents {
    Scripted,
    Claude {
        program: PathBuf,
        model: Option<String>,
    },
}

/// Fails unless something the story is about to claim is so.
fn ensure(so: bool, claim: &str) -> Told {
    match so {
        true => Ok(()),
        false => Err(Error::new(format!("the story does not hold; it needs that {claim}")).into()),
    }
}

fn args<const N: usize>(list: [&str; N]) -> Vec<OsString> {
    list.map(OsString::from).to_vec()
}

/// A merge with everything that led to it.
struct Merged {
    record: Typed<MergeRecord>,
    patch: Typed<Patch>,
    /// What the verdict relies on, in the order of publication.
    evidence: Vec<Typed<Evidence>>,
    /// Attempts at the task of the merged patch, as principal and number.
    claims: Vec<(String, u32)>,
}

impl Merged {
    /// `None` until everything about it has been seen.
    fn find(seen: &Seen, realm: &str, role: TaskRole) -> Option<Self> {
        let record = seen.first::<MergeRecord>(|r| r.realm == realm && r.role == role)?;
        let patch = seen.first::<Patch>(|p| p.id() == record.patch)?;
        let verdict =
            seen.first::<Verdict>(|v| v.realm == realm && v.subject == record.candidate)?;
        let evidence: Vec<_> = named_statements(&verdict.evaluation)
            .iter()
            .map(|digest| seen.first::<Evidence>(|e| e.statement == *digest))
            .collect::<Option<_>>()?;
        let mut evidence = evidence;
        evidence.sort_by_key(Typed::id);
        let claims: Vec<_> = seen
            .of::<Task>(EventKind::Claimed, |t| t.key() == patch.task)
            .map(|(e, t)| {
                (
                    e.principal.clone().unwrap_or_default(),
                    t.envelope.attempt + 1,
                )
            })
            .collect();
        (!claims.is_empty()).then_some(Merged {
            record,
            patch,
            evidence,
            claims,
        })
    }

    /// `control FAILED (evidence 12), …`
    fn proof(&self) -> String {
        let phase = |e: &Typed<Evidence>| match e.request.phase {
            Phase::ProviderVerify => format!("{} against the new a", e.request.realm),
            phase => format!("{phase:?}").to_lowercase(),
        };
        let runs = self.evidence.iter();
        let runs = runs.map(|e| format!("{} {} (evidence #{})", phase(e), e.result, e.id()));
        runs.collect::<Vec<_>>().join(", ")
    }

    fn merge(&self) -> String {
        format!(
            "{} moved main of {} from {} to {} and signed merge record #{}",
            self.record.envelope.author,
            self.record.realm,
            self.record.base,
            self.record.candidate,
            self.record.id()
        )
    }
}

pub(super) struct Story<'a> {
    pub(super) stage: &'a mut Stage,
    pub(super) tell: Teller,
    pub(super) agents: Agents,
    pub(super) code: Toolchain,
    /// How each consumer gets at the field, as of the last look at its main branch.
    pub(super) used: BTreeMap<String, String>,
}

/// A patch that was turned down.
struct Rejected {
    patch: Typed<Patch>,
    rejection: Typed<Rejection>,
    /// The task that came of it.
    task: Typed<Task>,
    /// Whether it had been tested.
    tested: bool,
}

/// All tuples but those with a time to live, which come and go by themselves.
async fn snapshot(space: &mas_client::Client) -> Result<(u64, Vec<Stored>)> {
    let mut all = Vec::new();
    let mut rev = 0;
    for kind in crate::watch::interesting_kinds() {
        let found = space
            .scan(&Template::new(DEFAULT_SPACE, &kind), 10_000)
            .await?;
        rev = found.rev;
        all.extend(found.tuples);
    }
    Ok((rev, all))
}

impl Story<'_> {
    pub(super) async fn tell(&mut self) -> Told {
        self.start().await?;
        self.permission().await?;
        self.expand().await?;
        self.fan_out().await?;
        self.crash().await?;
        self.cheat().await?;
        self.absence().await?;
        self.gate().await?;
        self.removal().await?;
        self.accounts().await
    }

    /// Arguments of a worker with an honest agent.
    fn honest(&self) -> Vec<OsString> {
        let mut run = args(["worker", "--until-stdin-closes", "--harness"]);
        match &self.agents {
            Agents::Scripted => {
                run.push("command".into());
                let scripts = self.stage.world.world.agents().clone();
                for (role, script) in [
                    ("--expand", scripts.expand),
                    ("--adapt", scripts.adapt),
                    ("--contract", scripts.contract),
                ] {
                    run.push(role.into());
                    run.push(script.into());
                }
            }
            Agents::Claude { program, model } => {
                run.extend(args(["claude", "--claude-bin"]));
                run.push(program.into());
                if let Some(model) = model {
                    run.push("--model".into());
                    run.push(model.into());
                }
            }
        }
        run
    }

    fn agent_file(&self) -> PathBuf {
        self.stage.world.world.work_dir().join("bob-agent.pid")
    }

    async fn start(&mut self) -> Told {
        let watched = "--until-stdin-closes";
        let stage = &mut *self.stage;
        stage.start_actor(FLOW, names::FLOW, args(["flow", watched]), false)?;
        stage.start_actor(RUNNER, names::RUNNER, args(["runner", watched]), false)?;
        for realm in [PROVIDER].into_iter().chain(CONSUMERS) {
            let name = names::merge_actor(realm);
            stage.start_actor(&name, &name, args(["merge", watched]), false)?;
        }
        let honest = self.honest();
        self.stage
            .start_actor(ALICE, &names::agent("alice"), honest, false)?;

        let scripts = self.stage.world.world.agents().clone();
        // The shell leaves its process id behind and becomes the agent, so that the demo can
        // take the agent down together with the worker.
        let mut slow = args(["worker", watched, "--harness", "command", "--"]);
        slow.extend(args(["sh", "-c", "echo $$ > \"$0\"; exec \"$1\" 600"]));
        slow.push(self.agent_file().into());
        slow.push(scripts.slow.into());
        let bob = names::agent("bob");
        self.stage.start_actor(BOB_1, &bob, slow, false)?;

        let mut cheat = args(["worker", watched, "--once", "--harness", "command", "--"]);
        cheat.push(scripts.bad_edit_tests.into());
        let carol = names::agent("carol");
        self.stage.start_actor(CAROL_1, &carol, cheat, true)?;

        let actors = self.stage.actors();
        let pid = |name: &str| self.stage.pid(name).unwrap_or_default();
        self.tell.paragraph(&format!(
            "{} processes are running besides this one: the hub ({}), the flow rules ({}), the \
             test runner ({}), a merge actor for each service, and a worker each for alice ({}), \
             bob ({}) and carol ({}). Each has a profile with its own token and key, and knows \
             the others only through the space. There is no worker for dave.",
            actors.len() + 1,
            pid(HUB),
            pid(FLOW),
            pid(RUNNER),
            pid(ALICE),
            pid(BOB_1),
            pid(CAROL_1),
        ))?;
        self.mains().await
    }

    /// What the repositories say.
    async fn mains(&mut self) -> Told {
        let served = self.served().await?;
        let mut rows = vec![["service", "main is at", "what its code does"].map(String::from)];
        let head = self.stage.main_head(PROVIDER).await?;
        rows.push([format!("{PROVIDER} (provider)"), head, served.to_string()]);
        for realm in CONSUMERS {
            let head = self.stage.main_head(realm).await?;
            let info = self.stage.world.world.realm(realm)?;
            let consumer = Checkout::of(&info.tuple.repo_url, &info.tuple.branch).await?;
            let used = code::used(self.code.language(), &consumer)?;
            self.used.insert(realm.into(), used.clone());
            rows.push([realm.into(), head, used]);
        }
        self.tell.table(
            "The main branches. The code of a was run, the others were read:",
            &rows,
        )
    }

    /// Runs the code on the provider's main branch.
    async fn served(&self) -> Told<Served> {
        let provider = &self.stage.world.world.realm(PROVIDER)?.tuple;
        let checkout = Checkout::of(&provider.repo_url, &provider.branch).await?;
        let scratch = self.stage.scratch();
        let served = self.code.served(&checkout, &scratch);
        match self.stage.cancel.run_until_cancelled(served).await {
            Some(served) => Ok(served?),
            None => Err(Stop::Interrupted),
        }
    }

    async fn permission(&mut self) -> Told {
        self.tell
            .step("Dave is going away and leaves a permission behind")?;
        let mut delegate = args([
            "delegate",
            "d",
            "alice",
            "--contract",
            CONTRACT,
            "--for",
            "7d",
        ]);
        for path in &self.stage.world.world.realm("d")?.source_paths {
            delegate.push("--path".into());
            delegate.push(path.into());
        }
        let dave = names::owner("dave");
        self.stage.command(Some(&dave), delegate).await?;
        let what = "dave's delegation to appear in the space";
        let tuple = self
            .stage
            .until(what, &[HUB], |seen| {
                seen.first::<Delegation>(|d| d.realm == "d")
            })
            .await?;
        let verifier = self.stage.observer.require_verifier().await?;
        let statement = tuple.verify(&verifier)?;
        let signed: &mas_trust::Delegation = statement
            .get()
            .ok_or_else(|| Error::new("the delegation has a statement of another type"))?;
        let admitted = &self.stage.world.world.realm("d")?.policy.patch_from;
        let signer = statement.signers().iter().map(|s| s.subject.as_str());
        self.tell.paragraph(&format!(
            "Delegation #{} says that {} may offer patches to service {} for the contract {}, to \
             files that match {} only, until {}. It is signed by {}, with a key that the trust \
             policy lists for the owner of d. The policy of d itself admits patches by {} only.",
            tuple.id(),
            signed.grantee,
            signed.realm,
            signed.contract,
            signed.paths.join(", "),
            signed.expires_at.format("%Y-%m-%d"),
            signer.collect::<Vec<_>>().join(", "),
            admitted.join(", "),
        ))
    }

    async fn expand(&mut self) -> Told {
        self.tell
            .step("Alice proposes the change; service a learns to serve both versions")?;
        let mut propose = args(["propose"]);
        propose.push(self.stage.world.proposal().into());
        let alice = names::owner("alice");
        self.stage.command(Some(&alice), propose).await?;
        let (change, merged) = self
            .stage
            .until(
                "the expand patch of service a to be merged",
                &[ALICE, RUNNER, "merge-a"],
                |seen| {
                    let change = seen.first::<Change>(|_| true)?;
                    Some((change, Merged::find(seen, PROVIDER, TaskRole::Expand)?))
                },
            )
            .await?;
        let served = self.served().await?;
        let has = |fields: &[String], field: &str| fields.iter().any(|f| f == field);
        ensure(
            has(&served.on, OLD) && has(&served.on, NEW) && !has(&served.off, OLD),
            "the code on main of a serves both fields, and the old one only if it is switched on",
        )?;
        self.tell.paragraph(&format!(
            "{} put out change #{}: {CONTRACT} goes from version {} to {}. {} claimed the task \
             that came with it, and offered patch #{}, signed by {}. The runner tested the \
             result and signed: {}. The policy of a was satisfied: {}. By the code on main of a, \
             {served}.{}",
            change.envelope.author,
            change.id(),
            change.from,
            change.to,
            merged.patch.envelope.author,
            merged.patch.id(),
            merged.patch.author,
            merged.proof(),
            merged.merge(),
            match self.code.language() {
                Language::Python => "",
                Language::Go => {
                    " No program can leave a field out of a struct while it runs, so without the \
                     old behaviour the operator's code is compiled anew, with the tag. That of its \
                     users is compiled as ever."
                }
            },
        ))
    }

    async fn fan_out(&mut self) -> Told {
        self.tell
            .step("The change fans out to its consumers, and Bob has a question")?;
        let found = self
            .stage
            .until(
                "an obligation and a task for each consumer",
                &[FLOW],
                |seen| {
                    let each = CONSUMERS.iter().map(|realm| {
                        let task = |t: &Typed<Task>| t.realm == *realm;
                        Some((
                            seen.first::<Obligation>(|o| o.realm == *realm)?,
                            seen.first::<Task>(task)?,
                        ))
                    });
                    each.collect::<Option<Vec<_>>>()
                },
            )
            .await?;
        let mut ask = args(["ask", CONTRACT, LOCUS]);
        ask.push(QUESTION.into());
        let bob = names::owner("bob");
        self.stage.command(Some(&bob), ask).await?;
        let question = self
            .stage
            .until("bob's question to appear in the space", &[HUB], |seen| {
                seen.first::<Question>(|_| true)
            })
            .await?;
        let author = &found[0].0.envelope.author;
        let list: Vec<_> = found
            .iter()
            .map(|(o, t)| format!("{} (obligation #{}, task #{})", o.realm, o.id(), t.id()))
            .collect();
        self.tell.paragraph(&format!(
            "With the merge record of a in the space, {author} put out an obligation and a task \
             for every service that had declared a dependency on {CONTRACT}: {}. {} asked, in \
             question #{} about {}: \"{}\" The question is {}.",
            list.join(", "),
            question.envelope.author,
            question.id(),
            question.locus,
            question.text,
            question.state,
        ))
    }

    async fn crash(&mut self) -> Told {
        self.tell
            .step("Bob's machine dies in the middle of the work")?;
        let file = self.agent_file();
        let (task, agent) = self
            .stage
            .until("bob's agent to be at work", &[BOB_1], |seen| {
                let mut claims = seen.of::<Task>(EventKind::Claimed, |t| t.realm == "b");
                let task = claims.next()?.1;
                let pid = std::fs::read_to_string(&file).ok()?;
                Some((task, pid.trim().parse::<u32>().ok()?))
            })
            .await?;
        let worker = self.stage.pid(BOB_1).unwrap_or_default();
        ensure(is_running(agent).await, "bob's agent is running")?;
        self.stage.crash(BOB_1).await?;
        let killed = chrono::Utc::now().timestamp_millis();
        let deadline = Instant::now() + GONE;
        while is_running(agent).await {
            let claim =
                format!("bob's agent, process {agent}, ends with the worker that started it");
            ensure(Instant::now() < deadline, &claim)?;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let honest = self.honest();
        let bob = names::agent("bob");
        self.stage.start_actor(BOB_2, &bob, honest, false)?;
        // The next step tells of this. If it had to wait for bob, carol's task could count as
        // stalled.
        self.rejected().await?;
        let honest = self.honest();
        let carol = names::agent("carol");
        self.stage.start_actor(CAROL_2, &carol, honest, false)?;
        let (expired, merged) = self
            .stage
            .until(
                "bob's second worker to take over and its patch to be merged",
                &[BOB_2, RUNNER, "merge-b"],
                |seen| {
                    let mut expired = seen.of::<Task>(EventKind::Expired, |t| t.realm == "b");
                    let expired = expired.next()?.0.clone();
                    Some((expired, Merged::find(seen, "b", TaskRole::Adapt)?))
                },
            )
            .await?;
        let run = |phase, result| {
            let mut runs = merged.evidence.iter();
            runs.any(|e| e.request.phase == phase && e.result == result)
        };
        ensure(
            run(Phase::Control, TestResult::Failed)
                && run(Phase::Green, TestResult::Passed)
                && run(Phase::Regression, TestResult::Passed),
            "the tests of b fail without the patch and pass with it",
        )?;
        let attempts: Vec<_> = merged
            .claims
            .iter()
            .map(|(who, n)| format!("{who} as attempt {n}"))
            .collect();
        self.tell.paragraph(&format!(
            "This and the next two steps happen at the same time and are told one after the \
             other. Bob's worker (process {worker}) had claimed task #{} at revision {}, and its \
             agent (process {agent}) was running, when the worker was killed with SIGKILL. The \
             agent is gone, too. Nobody told the hub. {:.1} s later the lease ran out (revision {}) and the task was free again; another worker process \
             of bob (process {}) took it. The hub's record of claims: {}. Patch #{}, signed by \
             {}: {}. The tests fail without the patch once the old field is switched off, and \
             pass with it either way. {}.",
            task.id(),
            task.envelope.rev,
            Duration::from_millis((expired.at.0 - killed).max(0).unsigned_abs()).as_secs_f64(),
            expired.rev,
            self.stage.pid(BOB_2).unwrap_or_default(),
            attempts.join(", "),
            merged.patch.id(),
            merged.patch.author,
            merged.proof(),
            merged.merge(),
        ))?;
        self.what_breaks(&merged).await
    }

    /// Shows why the tests of a consumer fail without its patch, if that is worth a look: in Go
    /// it depends on the consumer whether the compiler misses the old field, or nobody before
    /// the code runs.
    async fn what_breaks(&self, merged: &Merged) -> Told {
        let mut runs = merged.evidence.iter();
        let control = runs.find(|e| e.request.phase == Phase::Control);
        let (Language::Go, Some(control)) = (self.code.language(), control) else {
            return Ok(());
        };
        let observer = &self.stage.observer;
        let statement = control.verify(&observer.require_verifier().await?)?;
        let signed: &TestExecution = statement
            .get()
            .ok_or_else(|| Error::new("the evidence has a statement of another type"))?;
        let how = match signed.failed_tests.iter().any(|t| t == mas_go::COMPILES) {
            true => "it does not compile",
            false => "it still compiles, but fails when it runs",
        };
        let log = observer.blobs().get(&control.log).await?;
        let mut lines = code::objections(&String::from_utf8_lossy(&log));
        if lines.is_empty() {
            return Ok(());
        }
        lines.truncate(LOG_LINES);
        let realm = &merged.record.realm;
        self.tell.block(
            &format!(
                "{realm} {}. Without the old field, and without the patch, {how}. From the log of \
                 evidence #{}:",
                self.used.get(realm).map_or("", String::as_str),
                control.id()
            ),
            &lines.join("\n"),
        )
    }

    /// Waits until the patch of carol's first agent was turned down and there is a new task.
    async fn rejected(&mut self) -> Told<Rejected> {
        self.stage
            .until(
                "carol's patch to be rejected and a second round to begin",
                &[CAROL_1, "merge-c", FLOW],
                |seen| {
                    let rejection = seen.first::<Rejection>(|r| r.realm == "c")?;
                    let patch = seen.first::<Patch>(|p| p.id() == rejection.patch)?;
                    let later = |t: &Typed<Task>| t.realm == "c" && t.round > patch.round;
                    let task = seen.first::<Task>(later)?;
                    let before = |r: &Typed<VerifyRequest>| {
                        r.realm == "c" && r.envelope.rev < rejection.envelope.rev
                    };
                    let tested = seen.first::<VerifyRequest>(before).is_some();
                    Some(Rejected {
                        patch,
                        rejection,
                        task,
                        tested,
                    })
                },
            )
            .await
    }

    async fn cheat(&mut self) -> Told {
        self.tell
            .step("Carol's agent edits the tests instead of the code")?;
        let Rejected {
            patch,
            rejection,
            task,
            tested,
        } = self.rejected().await?;
        let brief = task.brief.context.iter().map(|c| c.content.as_str());
        let told = |c: &str| c.contains(&rejection.reason) && c.contains(&rejection.detail);
        ensure(
            brief.into_iter().any(told),
            "the brief of the next round gives the reason for the rejection",
        )?;
        let merged = self
            .stage
            .until(
                "carol's honest patch to be merged",
                &[CAROL_2, RUNNER, "merge-c"],
                |seen| Merged::find(seen, "c", TaskRole::Adapt),
            )
            .await?;
        self.tell.paragraph(&format!(
            "Patch #{} from {} changed {}. {} turned it down{}, in \
             rejection #{} with the reason {}: \"{}\". {} put out task #{} for round {}, with \
             the reason in its brief. Another worker of carol, this time with an honest agent, \
             claimed it; patch #{} of round {}: {}. {}.",
            patch.id(),
            patch.envelope.author,
            patch.touched.join(", "),
            rejection.envelope.author,
            if tested {
                ""
            } else {
                " without asking for a test run"
            },
            rejection.id(),
            rejection.reason,
            rejection.detail,
            task.envelope.author,
            task.id(),
            task.round,
            merged.patch.id(),
            merged.patch.round,
            merged.proof(),
            merged.merge(),
        ))?;
        self.what_breaks(&merged).await
    }

    async fn absence(&mut self) -> Told {
        self.tell
            .step("Dave is away, and Alice's agent does his work on Alice's account")?;
        let (first, opened, usage, merged) = self
            .stage
            .until(
                "alice's worker to do dave's stalled task",
                &[FLOW, ALICE, RUNNER, "merge-d"],
                |seen| {
                    let first = seen.first::<Task>(|t| t.realm == "d")?;
                    let open = |t: &Typed<Task>| t.realm == "d" && t.open_to == OpenTo::Delegates;
                    let opened = seen.first::<Task>(open)?;
                    seen.first::<Obligation>(|o| {
                        o.realm == "d" && o.state == ObligationState::Stalled
                    })?;
                    let merged = Merged::find(seen, "d", TaskRole::Adapt)?;
                    let paid = |u: &Typed<Usage>| u.task == merged.patch.task;
                    let usage = seen.first::<Usage>(paid)?;
                    Some((first, opened, usage, merged))
                },
            )
            .await?;
        let waited = opened.envelope.created_at.0 - first.envelope.created_at.0;
        let seen = self.stage.history.so_far();
        let mut claims = seen.of::<Task>(EventKind::Claimed, |t| t.id() == first.id());
        ensure(claims.next().is_none(), "nobody claimed dave's first task")?;
        let admitted = &self.stage.world.world.realm("d")?.policy.patch_from;
        ensure(
            !admitted.contains(&merged.patch.author),
            "the policy of d does not admit the author by itself",
        )?;
        self.tell.paragraph(&format!(
            "Nobody claimed task #{} for {:.1} s, so {} marked the obligation as stalled and \
             put the task out again as #{}, open to people with a delegation. {} claimed it and \
             offered patch #{}, signed by {}: {}. Dave's policy admits patches by {} only, so it \
             took his delegation for merge-d to accept this one: {}. The usage is booked on {} (tuple \
             #{}: person {}, realm {}), not on dave.",
            first.id(),
            Duration::from_millis(waited.max(0).unsigned_abs()).as_secs_f64(),
            opened.envelope.author,
            opened.id(),
            merged.patch.envelope.author,
            merged.patch.id(),
            merged.patch.author,
            merged.proof(),
            admitted.join(", "),
            merged.merge(),
            usage.person,
            usage.id(),
            usage.person,
            usage.realm,
        ))
    }

    /// Why the removal is blocked. Fails if it is not, or if there is a task for it.
    async fn blocked(&self) -> Told<String> {
        let p = &self.stage.observer;
        let verifier = p.require_verifier().await?;
        let status = mas_flow::status(p.space(), &verifier, CONTRACT).await?;
        let started = status.tasks.iter().any(|t| t.role == TaskRole::Contract);
        match status.changes.first().map(|c| &c.removal) {
            Some(removal @ Removal::Blocked(_)) if !started => Ok(removal.to_string()),
            other => Err(Stop::Failed(Error::new(format!(
                "the removal should wait for the open question, but it does not: {other:?}"
            )))),
        }
    }

    async fn gate(&mut self) -> Told {
        self.tell
            .step("Every consumer is proven, the question is open, and the hub is killed")?;
        self.stage
            .until("all obligations to be proven", &[FLOW], |seen| {
                let proven = |realm: &&str| {
                    let is = |o: &Typed<Obligation>| {
                        o.realm == **realm && o.state == ObligationState::Proven
                    };
                    seen.first::<Obligation>(is).is_some()
                };
                CONSUMERS.iter().all(proven).then_some(())
            })
            .await?;
        let why = self.blocked().await?;
        let space = self.stage.observer.space().clone();
        let (rev, before) = snapshot(&space).await?;
        let hub = self.stage.pid(HUB).unwrap_or_default();
        let actors = self.stage.actors();
        self.stage.crash(HUB).await?;
        // Long enough for every actor to notice.
        let down = Duration::from_millis(1_500);
        tokio::select! {
            () = self.stage.cancel.cancelled() => return Err(Stop::Interrupted),
            () = tokio::time::sleep(down) => {}
        }
        self.stage.start_hub().await?;
        self.stage.observer.confirm().await?;
        let (after_rev, after) = snapshot(&space).await?;
        if before != after {
            return Err(Error::new("the restarted hub does not have the same tuples").into());
        }
        let still = self.blocked().await?;
        if self.stage.actors() != actors {
            return Err(Error::new("not all actors have survived the restart").into());
        }
        self.tell.paragraph(&format!(
            "b, c and d are proven and merged. Still, nobody has put out a task to remove the \
             old field. \"mas status\" gives the reason: {why}. While the question waits, the \
             hub (process {hub}) is killed with SIGKILL at revision {rev} and started again \
             after {:.1} s as process {}. It has the same {} tuples as before, now at revision \
             {after_rev}. The removal is still {still}. The {} actors \
             were not restarted; the next step needs them to have found the hub again.",
            down.as_secs_f64(),
            self.stage.pid(HUB).unwrap_or_default(),
            after.len(),
            actors.len(),
        ))
    }

    async fn removal(&mut self) -> Told {
        self.tell
            .step("The question is answered, and the old field goes")?;
        let mut close = args(["close", CONTRACT, LOCUS]);
        close.push(ANSWER.into());
        let alice = names::owner("alice");
        self.stage.command(Some(&alice), close).await?;
        let (answer, task, merged) = self
            .stage
            .until(
                "the removal of the old field to be merged",
                &[FLOW, ALICE, RUNNER, "merge-a"],
                |seen| {
                    let answer = seen.first::<Question>(|q| q.answer.is_some())?;
                    let task = seen.first::<Task>(|t| t.role == TaskRole::Contract)?;
                    Some((
                        answer,
                        task,
                        Merged::find(seen, PROVIDER, TaskRole::Contract)?,
                    ))
                },
            )
            .await?;
        let seen = self.stage.history.so_far();
        let kits: BTreeSet<String> = merged
            .evidence
            .iter()
            .filter(|e| e.request.phase == Phase::Green)
            .filter_map(|e| {
                Some(
                    seen.first::<TestKit>(|k| k.digest == e.kit_manifest)?
                        .name
                        .clone(),
                )
            })
            .collect();
        let provers = merged.evidence.iter();
        let provers = provers.filter(|e| e.request.phase == Phase::ProviderVerify);
        let provers: BTreeSet<_> = provers.map(|e| e.request.realm.clone()).collect();
        ensure(
            CONSUMERS.iter().all(|c| provers.contains(*c)),
            "the new a was tried with every consumer",
        )?;
        self.tell.paragraph(&format!(
            "{} closed the question at revision {}: \"{}\" At revision {} the task to remove \
             the old field was there: {} had put it out as #{}, as soon as nothing stood in the \
             way; nobody had scheduled it. {} offered patch #{}. This time the policy of a asks \
             for the tests of all consumers against the new a, and the change itself for the \
             kit {}. The runner ran the services {} as they are on their main branches: {}. {}.",
            answer.envelope.author,
            answer.envelope.rev,
            answer.answer.as_deref().unwrap_or_default(),
            task.envelope.rev,
            task.envelope.author,
            task.id(),
            merged.patch.envelope.author,
            merged.patch.id(),
            kits.into_iter().collect::<Vec<_>>().join(", "),
            provers.into_iter().collect::<Vec<_>>().join(", "),
            merged.proof(),
            merged.merge(),
        ))?;
        self.mains().await?;
        let served = self.served().await?;
        let has = |fields: &[String], field: &str| fields.iter().any(|f| f == field);
        ensure(
            !has(&served.on, OLD) && !has(&served.off, OLD) && has(&served.on, NEW),
            &format!("the code on main of a does not serve {OLD} any more, but {served}"),
        )?;
        // In Go a kit looks at the file.
        if self.code.language() == Language::Python {
            let file = Language::Python.contract_file();
            let contract = self.stage.on_main(PROVIDER, file).await;
            if contract.is_ok_and(|text| text.contains(&format!("\"{OLD}\""))) {
                self.tell.paragraph(&format!(
                    "The file {file} still mentions {OLD}. The agent was asked to take it out, \
                     but no test looks at the file."
                ))?;
            }
        }
        for realm in [PROVIDER].into_iter().chain(CONSUMERS) {
            let head = self.stage.main_head(realm).await?;
            let records = seen.all::<MergeRecord>(|r| r.realm == realm);
            if records.last().map(|r| r.candidate.as_str()) != Some(head.as_str()) {
                let why = format!("main of {realm} is at {head}, which no merge record names last");
                return Err(Error::new(why).into());
            }
        }
        Ok(())
    }

    async fn accounts(&mut self) -> Told {
        self.tell.step("The books")?;
        let seen = self.stage.history.so_far();

        let heading = [
            "service", "work", "patch by", "rounds", "attempts", "commit",
        ];
        let mut rows = vec![heading.map(String::from)];
        for record in seen.all::<MergeRecord>(|_| true) {
            let of = |realm: &str, role| realm == record.realm && role == record.role;
            let patch = seen.first::<Patch>(|p| p.id() == record.patch);
            let claims = seen.of::<Task>(EventKind::Claimed, |t| of(&t.realm, t.role));
            rows.push([
                record.realm.clone(),
                format!("{:?}", record.role).to_lowercase(),
                patch.as_ref().map(|p| p.author.clone()).unwrap_or_default(),
                patch.map(|p| p.round.to_string()).unwrap_or_default(),
                claims.count().to_string(),
                record.candidate.to_string(),
            ]);
        }
        self.tell.table(
            "Merges, from the merge records and the claims on tasks:",
            &rows,
        )?;

        let mut rows = vec![["service", "patch by", "round", "reason", "detail"].map(String::from)];
        for rejection in seen.all::<Rejection>(|_| true) {
            let patch = seen.first::<Patch>(|p| p.id() == rejection.patch);
            rows.push([
                rejection.realm.clone(),
                patch.as_ref().map(|p| p.author.clone()).unwrap_or_default(),
                patch.map(|p| p.round.to_string()).unwrap_or_default(),
                rejection.reason.clone(),
                crate::describe::excerpt(&rejection.detail),
            ]);
        }
        self.tell.table("Rejections:", &rows)?;

        let admin = Some(names::ADMIN);
        let ledger = self.stage.command(admin, args(["ledger"])).await?;
        self.tell.block(
            "What \"mas ledger\" prints. The agent that was killed did not \
                         get to report anything:",
            &ledger,
        )?;

        let dir = self.stage.world.world.work_dir();
        let bundle = dir.join("evidence.json");
        let mut export = args(["evidence", "export", CONTRACT, "-o"]);
        export.push(bundle.clone().into());
        self.stage.command(admin, export).await?;
        let mut verify = args(["evidence", "verify", "--json"]);
        verify.push(bundle.clone().into());
        verify.push("--root".into());
        verify.push(self.stage.world.root_key().into());
        let report = self.stage.command(None, verify).await?;
        let report: serde_json::Value = serde_json::from_str(&report)
            .map_err(|e| Error::new(format!("mas evidence verify: {e}")))?;
        let merges = report["merges"].as_array().map_or(0, Vec::len);
        let runs = |m: &serde_json::Value| m["runs"].as_array().map_or(0, Vec::len);
        let runs: usize = report["merges"]
            .as_array()
            .into_iter()
            .flatten()
            .map(runs)
            .sum();
        self.tell.paragraph(&format!(
            "Everything behind these merges is exported to one file ({} kB). Another process, \
             with no profile and no hub, checks it with the root public key alone: verified {}, \
             {} signatures, {merges} merges whose policies are satisfied by {runs} signed test \
             runs. \"mas evidence verify\" also lists what this does not prove.",
            std::fs::metadata(&bundle).map_or(0, |m| m.len()) / 1_000,
            report["verified"],
            report["signed"],
        ))?;

        let errors = self.stage.stop_all().await;
        if let Some(error) = errors.into_iter().next() {
            return Err(error.into());
        }
        let mut replay = args(["replay", "--database"]);
        replay.push(self.stage.world.database().into());
        let replay = self.stage.command(None, replay).await?;
        self.tell.paragraph(&format!(
            "All processes have stopped when asked to. The log of the hub is checked last: {}.",
            replay.trim()
        ))
    }
}

/// Used by tests and by the message at the beginning.
pub(super) fn describe_agents(agents: &Agents) -> String {
    match agents {
        Agents::Scripted => "The agents that write the code are SCRIPTED: shell scripts that make \
                             a prepared change. No model is involved and nothing is paid for. \
                             Everything else is real."
            .into(),
        Agents::Claude { program, .. } => format!(
            "The honest agents are your own Claude CLI ({}), logged in as you are. They CONSUME \
             YOUR SUBSCRIPTION: about five tasks, more if a patch is rejected, each with at most \
             {MAX_TURNS} turns and {} minutes. The agent that is killed and the one that cheats \
             are scripts.",
            program.display(),
            MAX_WALL_CLOCK.as_secs() / 60
        ),
    }
}
