//! A ticket from the label on GitHub to the closed issue, with work in two repositories. The group
//! is set up as people do it, see [`super::group`]; GitHub is simulated. As in the other story, every
//! sentence is built from what the demo has seen.
//!
//! What a model does cannot be foreseen. With one, the story says what it did instead, as long as
//! that leads to the end.

use std::path::{Path, PathBuf};
use std::time::Duration;

use mas_core::EventKind;
use mas_demo::{names, Language};
use mas_flow::shell_word;
use mas_github::fake::{FakeGithub, Role, TOKEN};
use mas_trust::{Phase, TaskRole, TestExecution, TestResult};
use mas_vocab::kinds::{
    Evidence, FollowUp, FollowUpState, Job, JobState, MergeRecord, Report, ReportOutcome, Task,
    Tests, Ticket, TicketState,
};
use mas_vocab::{
    newest_policy, one_line, scan_kind, BlobStore, CommitId, Kind, Typed, DEFAULT_SPACE,
};

use super::agents::{self, Agents, Notes};
use super::code;
use super::group::{self, Repository, COMMANDS, GUEST, LABEL, PRICING, REPOSITORIES, SHOP};
use super::history::{ensure, Seen, Told};
use super::merged::Merged;
use super::stage::{args, Stage, HUB};
use super::tell::Teller;
use super::Setting;
use crate::profile::TOKEN_ENV;
use crate::setup::Identity;
use crate::text::wrap;
use crate::Error;

const FLOW: &str = "flow";
const RUNNER: &str = "runner";
const BRIDGE: &str = "bridge";
const ANN: &str = "worker-ann";
const BEN: &str = "worker-ben";
const CLEO: &str = "worker-cleo";

/// The account that writes for the group on GitHub.
const BOT: &str = "mas-bot";

const TITLE: &str = "Customers can use a voucher";
const BODY: &str = "\
Some customers have a voucher with a code, such as WELCOME10. The checkout has to
take that code. The receipt says in a line of its own how much it takes off, and
the total is that much lower. How much that is, is for pricing to say, like all
prices. A code that nobody knows takes nothing off.";

/// Most lines shown from the log of a test run.
const LOG_LINES: usize = 3;
/// Most characters in a line of what is shown from elsewhere.
const WIDTH: usize = 88;

pub(super) async fn play(
    setting: &Setting,
    tell: &mut Teller,
    stage: &mut Option<Stage>,
) -> Told<String> {
    group::check(setting)?;
    introduce(setting, tell).await?;
    let made = async {
        let github = FakeGithub::start(BOT).await;
        let github = github.map_err(|e| Error::new(format!("the simulated GitHub: {e}")))?;
        for Repository {
            github: name,
            owner,
            ..
        } in REPOSITORIES
        {
            github.add_repository(name);
            github.allow(name, owner, Role::Maintain);
        }
        let stage = group::open(setting, github.url()).await?;
        Ok((github, stage))
    };
    let (github, made) = setting.unless_cancelled(made).await?;
    let mut story = Story {
        stage: stage.insert(made),
        tell,
        setting,
        github,
        issue: 0,
        ticket: String::new(),
    };
    story.tell().await?;
    Ok(what_to_try(&story.stage.files.dir, &story.ticket))
}

/// Where to look afterwards, and what to type.
fn what_to_try(dir: &Path, ticket: &str) -> String {
    let mas = shell_word(&super::this_program());
    let admin = group::profile(&Identity::Admin);
    let ask = format!("{mas} --profile {}", admin.display());
    let lines = [
        "Everything is still there. To look at it, begin with:".to_owned(),
        format!("cd {}", shell_word(&dir.display().to_string())),
        "What the agents have written, and what each process has logged:".to_owned(),
        format!("git -C git/{}.git log -p main", SHOP.realm),
        "ls logs".to_owned(),
        "The proof again, in full, with what it does not show:".to_owned(),
        format!("{mas} evidence verify evidence.json --root setup/root.pub.json"),
        "To open the space again, and to ask it something from another terminal:".to_owned(),
        format!("{mas} serve --config setup/hub/server.toml"),
        format!("{ask} ticket show {ticket}"),
        format!("{ask} log"),
    ];
    let lines = lines.iter().map(|line| match line.ends_with(':') {
        true => format!("\n{line}"),
        false => format!("  {line}"),
    });
    lines.collect::<Vec<_>>().join("\n")
}

async fn introduce(setting: &Setting, tell: &Teller) -> Told {
    tell.title("An issue in one repository needs a change in another\n")?;
    tell.paragraph(&format!(
        "Ann looks after the repository {}, and Ben after {}. Cleo has none here, but Ben lets her \
         agent work on his. Each of the three has a worker with an agent of their own, as if on \
         three machines. Nobody tells the agents who does what.",
        SHOP.github, PRICING.github
    ))?;
    tell.paragraph(
        "GitHub is SIMULATED by this program, so no account is needed, and nothing leaves this \
         machine.",
    )?;
    if setting.code.language() == Language::Go {
        tell.paragraph(
            "Both repositories are Go modules that need nothing else, so nothing is downloaded. If \
             little has been built with Go on this machine so far, the first tests take longer: \
             the standard library is built along with them.",
        )?;
    }
    let notes = Notes {
        scripted: "Everything but GitHub and these agents is real: the processes, the \
                   repositories, the keys and signatures, and the test runs.",
        claude: "What they do is up to them, so the story can take another turn. The agent that \
                 is killed is a script.",
    };
    let agents = &setting.agents;
    agents.introduce(tell, &notes, &setting.cancel).await
}

/// The name of a person, as in a sentence: `agent-ben` and `ben` are Ben.
fn person(name: &str) -> String {
    let name = name.strip_prefix("agent-").unwrap_or(name);
    let mut letters = name.chars();
    let first = letters.next().map(|c| c.to_ascii_uppercase());
    first.into_iter().chain(letters).collect()
}

fn later(ms: i64) -> String {
    match Duration::from_millis(ms.max(0).unsigned_abs()).as_secs_f64() {
        soon if soon < 0.1 => "Right after that".into(),
        time => format!("{time:.1} s later"),
    }
}

/// A text whose lines are not too long to be read.
fn fitting(text: &str) -> String {
    let lines = text.lines().map(|line| match line.chars().count() {
        n if n <= WIDTH => line.to_owned(),
        _ => wrap(line, WIDTH, ""),
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// A line from a log, not all of it if it is very long.
fn cut(line: &str) -> String {
    let mut chars = line.chars();
    let mut shown: String = chars.by_ref().take(3 * WIDTH).collect();
    if chars.next().is_some() {
        shown.push('…');
    }
    shown
}

/// A text by an agent in one line, as part of a sentence.
fn said(text: &str) -> String {
    format!("\"{}\"", one_line(text.trim()))
}

/// What people see of a comment by the bridge, as plain text: no hidden mark, no signs for bold or
/// small print, and links to issues in short, as GitHub shows them. `github` is its address.
fn as_text(comment: &str, github: &str) -> String {
    let shown = match comment.strip_prefix("<!--") {
        Some(rest) => rest.split_once("-->").map_or("", |(_, shown)| shown),
        None => comment,
    };
    let mut text = shown.trim().to_owned();
    for sign in ["**", "<sub>", "</sub>"] {
        text = text.replace(sign, "");
    }
    let lines = text.lines().map(|line| {
        let link = line
            .split_once("- [")
            .and_then(|(before, rest)| Some((before, rest.strip_suffix(">)")?.split_once("](<")?)));
        let Some((before, (title, url))) = link else {
            return line.to_owned();
        };
        let url = url.strip_prefix(github).unwrap_or(url);
        let url = url.trim_start_matches('/').replace("/issues/", "#");
        format!("{before}- {title}: {url}")
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// The jobs of a ticket as they are now.
fn jobs(seen: &Seen) -> Vec<Typed<Job>> {
    let mut jobs: Vec<Typed<Job>> = Vec::new();
    for job in seen.all::<Job>(|_| true) {
        match jobs.iter_mut().find(|j| j.job == job.job) {
            Some(before) => *before = job,
            None => jobs.push(job),
        }
    }
    jobs
}

/// The first report, with the jobs that the first one waits for because of it. `None` until all of
/// them have been seen: the flow puts them out in one step, but they arrive one after the other.
fn first_report(seen: &Seen) -> Option<(Typed<Report>, Vec<Typed<Job>>)> {
    let report = seen.first::<Report>(|_| true)?;
    if report.outcome != ReportOutcome::Blocked {
        return Some((report, Vec::new()));
    }
    let waiting = seen.first::<Job>(|j| j.job == report.job && j.state == JobState::Waiting)?;
    let jobs = jobs(seen);
    let one = |name: &String| jobs.iter().find(|j| j.job == *name).cloned();
    let needed = waiting.needs.iter().map(one).collect::<Option<_>>()?;
    Some((report, needed))
}

/// The task for the first job after it has waited, the job that it needed, and the last report
/// about that. `None` until all of them have been seen.
#[allow(clippy::type_complexity)]
fn goes_on(seen: &Seen, first: &Job) -> Option<(Typed<Task>, Typed<Job>, Option<Typed<Report>>)> {
    let task = seen.first::<Task>(|t| {
        let mut documents = t.brief.context.iter();
        t.target == first.job && documents.any(|d| d.name.starts_with("result of job"))
    })?;
    // It has a result before it is done, too: that of its tests.
    let is_over = |j: &Typed<Job>| first.needs.contains(&j.job) && j.state == JobState::Done;
    let needed = jobs(seen).into_iter().find(is_over)?;
    let result = needed.result.as_ref()?;
    let summary = result.summary.trim();
    let report = seen.first::<Report>(|r| r.job == needed.job && r.summary.trim() == summary);
    if report.is_none() && result.commit.is_some() {
        return None;
    }
    Some((task, needed, report))
}

/// The jobs of a ticket that is done, once their ends and their merges have all been seen.
fn all_done(seen: &Seen) -> Option<Vec<Typed<Job>>> {
    let jobs = jobs(seen);
    let is_seen = |j: &Typed<Job>| {
        let merged = j.result.as_ref().and_then(|r| r.commit.as_ref());
        let record = |commit: &CommitId| seen.first::<MergeRecord>(|r| r.candidate == *commit);
        j.state == JobState::Done && merged.map_or(true, |commit| record(commit).is_some())
    };
    (!jobs.is_empty() && jobs.iter().all(is_seen)).then_some(jobs)
}

struct Story<'a> {
    stage: &'a mut Stage,
    tell: &'a mut Teller,
    setting: &'a Setting,
    github: FakeGithub,
    /// The number of the issue in the shop, once it is there.
    issue: u64,
    /// The id of its ticket, once it is there.
    ticket: String,
}

impl Story<'_> {
    async fn tell(&mut self) -> Told {
        self.start().await?;
        self.label().await?;
        self.first_report().await?;
        self.crash().await?;
        self.go_on().await?;
        self.done().await?;
        self.accounts().await
    }

    /// Like [`Stage::until`], but does not wait any longer if a job has failed, as that needs a
    /// person.
    async fn until<T>(
        &mut self,
        what: &str,
        on: &[&str],
        look: impl Fn(&Seen) -> Option<T>,
    ) -> Told<T> {
        let look = |seen: &Seen| match look(seen) {
            Some(found) => Some(Ok(found)),
            None => jobs(seen)
                .into_iter()
                .find(|j| j.state == JobState::Failed)
                .map(Err),
        };
        let found = self.stage.until(what, on, look).await?;
        found.map_err(|job| {
            let why = job.why.as_deref().unwrap_or("no reason is known");
            Error::new(format!(
                "job {} in {} needs a person: {why}",
                job.job, job.realm
            ))
            .into()
        })
    }

    fn agent_file(&self) -> PathBuf {
        self.stage.files.dir.join("ben-agent.pid")
    }

    fn script(&self, name: &str) -> PathBuf {
        self.setting.fixtures.join("agents").join(name)
    }

    /// Starts the worker of somebody with an honest agent.
    fn start_worker(&mut self, name: &str, person: &str) -> Told {
        let (test, code) = (self.script("test.sh"), self.script("code.sh"));
        let run = self
            .setting
            .agents
            .worker(&[("--test", &test), ("--code", &code)]);
        Ok(self
            .stage
            .start_actor(name, &names::agent(person), run, false)?)
    }

    /// Starts the worker of ben, whose agent will not get to the end of its work. Scripts write the
    /// tests before that, as they fit to the others. Real agents would not.
    fn start_worker_that_dies(&mut self) -> Told {
        let mut run = args(["worker", "--until-stdin-closes", "--harness", "command"]);
        if let Agents::Scripted = self.setting.agents {
            run.extend(["--test".into(), self.script("test.sh").into()]);
        }
        run.extend(agents::asleep(&self.agent_file(), Path::new("sleep")));
        let who = names::agent(PRICING.owner);
        Ok(self.stage.start_actor(BEN, &who, run, false)?)
    }

    async fn start(&mut self) -> Told {
        self.tell.step("The three set up a space for themselves")?;
        self.stage.give(BRIDGE, TOKEN_ENV, TOKEN);
        let mut actors = vec![FLOW.to_owned(), RUNNER.to_owned(), BRIDGE.to_owned()];
        actors.extend(REPOSITORIES.map(|r| names::merge_actor(r.realm)));
        for name in &actors {
            // The name begins with what it does.
            let what = name.split('-').next().unwrap_or(name);
            let run = args([what, "--until-stdin-closes"]);
            self.stage.start_actor(name, name, run, false)?;
        }
        self.start_worker(ANN, SHOP.owner)?;
        self.start_worker_that_dies()?;

        let dir = self.stage.files.dir.display().to_string();
        self.tell.paragraph(
            "A space is where they meet: a list of small records on a server, the hub. Tickets, \
             jobs, tasks, reports and test results are such records. Everybody works by reading \
             some and adding others, and nobody has to know who else is there.",
        )?;
        let width = COMMANDS.iter().map(|(command, _)| command.len()).max();
        let width = width.unwrap_or_default();
        let commands = COMMANDS.map(|(command, what)| format!("{command:<width$}   {what}"));
        self.tell.block(
            &format!(
                "The file space.toml names the people and their repositories. These commands did \
                 the rest, as they would for a real group. All of it is in {dir}:"
            ),
            &commands.join("\n"),
        )?;
        let verifier = self.stage.observer.require_verifier().await?;
        let space = self.stage.observer.space().clone();
        let mut may = Vec::new();
        for Repository { realm, .. } in REPOSITORIES {
            let policy = newest_policy(&space, DEFAULT_SPACE, &verifier, realm).await?;
            let policy =
                policy.ok_or_else(|| Error::new(format!("{realm} has no valid policy")))?;
            let from: Vec<_> = policy.patch_from.iter().map(|p| person(p)).collect();
            may.push(format!("{} in {realm}", from.join(" and ")));
        }
        self.tell.paragraph(&format!(
            "Each owner has signed a policy for their repository: who may offer changes ({}), and \
             which test runs have to prove them.",
            may.join(", ")
        ))?;
        let rows = [
            ["process", "what it does"],
            [HUB, "keeps the space"],
            [
                FLOW,
                "makes jobs of tickets, and tasks of jobs, by fixed rules",
            ],
            [RUNNER, "runs tests and signs what came out"],
            [
                BRIDGE,
                "makes tickets of issues on GitHub, and reports there",
            ],
            [
                "merge-shop, merge-pricing",
                "let a change in if the policy of the repository is satisfied",
            ],
            [
                "worker-ann, worker-ben",
                "take a task, have an agent do it, and hand in the result",
            ],
        ];
        let running = self.stage.actors().len() + 1;
        self.tell.table(
            &format!(
                "{running} processes are running now besides this one. They know each other only \
                 through the space:"
            ),
            &rows.map(|row| row.map(String::from)),
        )
    }

    /// Shows the comment that says how things stand, the first one of the bridge, once all of
    /// `parts` are in it.
    async fn show_comment(&mut self, caption: &str, parts: &[String]) -> Told {
        // Not in the closure, as the bridge goes on writing.
        let (github, issue) = (&self.github, self.issue);
        let look = |_: &Seen| {
            let comments = github.issue(SHOP.github, issue).comments.into_iter();
            let mut own = comments.filter(|c| c.author == BOT);
            let body = own.next()?.body;
            parts.iter().all(|p| body.contains(p)).then_some(body)
        };
        let what = "the comment on the issue to say how things stand";
        let comment = self.stage.until(what, &[BRIDGE], look).await?;
        self.show_on_github(caption, &as_text(&comment, self.github.url()))
    }

    /// Shows a text that is on GitHub, with a line at the side.
    fn show_on_github(&self, caption: &str, text: &str) -> Told {
        let text = fitting(&self.tell.short(text));
        let lines: Vec<_> = text.lines().map(|l| format!("| {l}")).collect();
        self.tell.block(caption, &lines.join("\n"))
    }

    async fn label(&mut self) -> Told {
        self.tell
            .step("Ann opens an issue in the shop and sets the label")?;
        self.issue = self.github.open_issue(SHOP.github, SHOP.owner, TITLE, BODY);
        self.github
            .label(SHOP.github, self.issue, SHOP.owner, LABEL);
        let labelled = chrono::Utc::now().timestamp_millis();
        self.show_on_github(
            &format!("{}#{} on GitHub:", SHOP.github, self.issue),
            &format!("{TITLE}   [{LABEL}]\n\n{BODY}"),
        )?;
        let (ticket, job, claim) = self
            .until(
                "the issue to become a ticket and somebody to work on it",
                &[BRIDGE, FLOW, ANN],
                |seen| {
                    let ticket = seen.first::<Ticket>(|_| true)?;
                    let job = seen.first::<Job>(|_| true)?;
                    let claim = seen.of::<Task>(EventKind::Claimed, |_| true).next()?.0;
                    Some((ticket, job, claim.clone()))
                },
            )
            .await?;
        self.ticket = ticket.ticket.clone();
        ensure(
            ticket.envelope.author == BRIDGE && job.envelope.author == FLOW,
            "the bridge made a ticket of the issue, and the flow rules a job of that",
        )?;
        self.tell.paragraph(&format!(
            "The label \"{LABEL}\" is the go-ahead, and counts only if it is set by somebody who \
             looks after the repository. The bridge looks for such issues all the time. {}, this \
             one was in the space as ticket {}. The flow rules made it job {} and put out a task for it: write tests that \
             fail as long as this is missing. {}'s worker took it.",
            later(ticket.envelope.created_at.0 - labelled),
            ticket.ticket,
            job.job,
            person(claim.principal.as_deref().unwrap_or_default()),
        ))
    }

    async fn first_report(&mut self) -> Told {
        let (report, needed) = self
            .until("the first report of an agent", &[ANN, FLOW], first_report)
            .await?;
        let who = person(&report.author);
        if report.outcome != ReportOutcome::Blocked {
            self.tell.step(&format!("{who}'s agent begins"))?;
            self.tell.paragraph(&format!(
                "It did not ask for anything elsewhere first. Its report: {}",
                said(&report.summary)
            ))?;
            let part = format!("**{}**", report.job);
            return self
                .show_comment("The comment on the issue:", &[part])
                .await;
        }
        let mut places: Vec<_> = needed.iter().map(|j| j.realm.clone()).collect();
        places.dedup();
        self.tell.step(&format!(
            "{who}'s agent finds that {} has to change first",
            places.join(" and ")
        ))?;
        self.tell.paragraph(&format!(
            "The agent has a checkout of the shop and nothing else. It offers no change, and its \
             report says why it cannot go on yet: {}",
            said(&report.summary)
        ))?;
        let mut rows = vec![["found on the way", "where", "needed for this"].map(String::from)];
        for found in &report.found {
            let needed = if found.needed { "yes" } else { "no" };
            let realm = found.realm.as_ref().unwrap_or(&report.realm);
            rows.push([found.title.clone(), realm.clone(), needed.into()]);
        }
        if rows.len() > 1 {
            self.tell.table("With it came:", &rows)?;
        }
        let numbers: Vec<_> = needed.iter().map(|j| format!("job {}", j.job)).collect();
        let mut text = format!(
            "What is needed became {} in {}, and job {} waits for it. No person had to plan that, \
             and no model decides what comes of a report: the flow rules are a program.",
            numbers.join(" and "),
            places.join(" and "),
            report.job
        );
        // They came with the job, in the same step.
        let others = FollowUp::template_in(DEFAULT_SPACE).ticket(&self.ticket);
        let others = scan_kind(self.stage.observer.space(), &others, usize::MAX).await?;
        let filed = self
            .until("the other work to get an issue", &[FLOW, BRIDGE], |seen| {
                let filed = seen.all::<FollowUp>(|f| f.state == FollowUpState::Filed);
                (filed.len() >= others.items.len()).then_some(filed)
            })
            .await?;
        let urls: Vec<String> = filed.iter().filter_map(|f| f.url.clone()).collect();
        if !urls.is_empty() {
            let issues: Vec<_> = urls.iter().map(|u| self.short(u)).collect();
            text += &format!(
                " What is not needed holds up nothing, and nobody starts on it: the bridge has \
                 opened {} for it, without the label.",
                issues.join(" and ")
            );
        }
        self.tell.paragraph(&text)?;
        let mut parts: Vec<_> = needed.iter().map(|j| format!("**{}**", j.job)).collect();
        parts.extend(urls);
        self.show_comment(
            "The bridge keeps one comment on the issue up to date. It says now:",
            &parts,
        )
        .await
    }

    /// `acme/shop#2` for the address of an issue.
    fn short(&self, url: &str) -> String {
        let url = url.strip_prefix(self.github.url()).unwrap_or(url);
        url.trim_start_matches('/').replace("/issues/", "#")
    }

    /// Says how new tests failed, with the reason from the log of that run.
    async fn why_they_failed(&mut self, tests: &Typed<Tests>) -> Told {
        let run = self
            .until("the test run that has failed", &[RUNNER], |seen| {
                seen.first::<Evidence>(|e| {
                    let request = &e.request;
                    request.phase == Phase::Control
                        && request.role == TaskRole::Test
                        && request.realm == tests.realm
                        && request.target == tests.job
                        && e.result == TestResult::Failed
                })
            })
            .await?;
        let observer = &self.stage.observer;
        let statement = run.verify(&observer.require_verifier().await?)?;
        let signed: &TestExecution = statement
            .get()
            .ok_or_else(|| Error::new("the evidence has a statement of another type"))?;
        let compiles = !signed
            .failed_tests
            .iter()
            .any(|t| t == mas_go::TESTS_COMPILE);
        let log = observer.blobs().get(&run.log).await?;
        let language = self.setting.code.language();
        let lines = code::objections(language, &String::from_utf8_lossy(&log));
        let lines: Vec<_> = lines.iter().take(LOG_LINES).map(|l| cut(l)).collect();
        self.tell.block(
            &format!(
                "Tests come first, written by {}'s agent. The runner has tried them on {} as it \
                 is, and they fail, as they have to: tests that pass already would show \
                 nothing.{} From the log of that run:",
                person(&tests.author),
                tests.realm,
                match compiles {
                    true => "",
                    false => " They do not even compile without the code, and that counts as well.",
                }
            ),
            &fitting(&lines.join("\n")),
        )
    }

    async fn crash(&mut self) -> Told {
        let file = self.agent_file();
        let ben = names::agent(PRICING.owner);
        let merge = names::merge_actor(PRICING.realm);
        let at_work = self
            .until(
                "ben's agent to be at work",
                &[BEN, RUNNER, &merge, FLOW],
                |seen| {
                    let is_over = |t: &Typed<Ticket>| t.state != TicketState::Open;
                    if seen.first::<Ticket>(is_over).is_some() {
                        return Some(None);
                    }
                    agents::pid_in(&file).map(Some)
                },
            )
            .await?;
        // Unless nobody has asked for anything in pricing.
        let Some(agent) = at_work else {
            return Ok(());
        };
        // The agent can be there before anybody has seen that its worker took the task.
        let tasks = Task::template_in(DEFAULT_SPACE);
        let tasks = scan_kind(self.stage.observer.space(), &tasks, usize::MAX).await?;
        let holder = |t: &Typed<Task>| t.envelope.lease.as_ref().map(|l| l.holder.clone());
        let mut own = tasks.items.into_iter();
        let task = own.find(|t| holder(t).as_ref() == Some(&ben));
        let task = task.ok_or_else(|| Error::new("ben's agent is at work, but not on any task"))?;
        let (who, next) = (person(PRICING.owner), person(GUEST));
        self.tell.step(&format!(
            "{who} is cut off in the middle of the work, and {next} takes over"
        ))?;
        self.tell.paragraph(&format!(
            "Job {} is for {}, so {who}'s worker took it.",
            task.target, task.realm
        ))?;
        let is_code = task.role == TaskRole::Code;
        if is_code {
            self.first_tests(&task.realm, &task.target).await?;
        }

        // Has nothing to do yet, as there is one task and somebody has it.
        self.start_worker(CLEO, GUEST)?;
        self.tell.paragraph(&format!(
            "{}{who}'s agent is busy writing {}. {next} has started a worker by now, too, but \
             there is nothing for it to do. Then {who}'s worker is killed, as if his machine had \
             lost power. The agent is gone with it, and nobody tells the space.",
            if is_code {
                "So the tests are accepted, and "
            } else {
                ""
            },
            if is_code { "the code" } else { "tests" },
        ))?;
        let killed = self.stage.crash_worker(BEN, agent).await?;

        let key = task.key();
        let (expired, claim, again) = self
            .until("somebody else to take over", &[CLEO, HUB], |seen| {
                let mut expired = seen.of::<Task>(EventKind::Expired, |t| t.key() == key);
                let expired = expired.next()?.0.clone();
                let mut claims = seen.of::<Task>(EventKind::Claimed, |t| t.key() == key);
                let (claim, task) = claims.find(|(e, _)| e.rev > expired.rev)?;
                Some((expired, claim.clone(), task))
            })
            .await?;
        ensure(
            claim.principal.as_deref() == Some(&*names::agent(GUEST)),
            "somebody else has taken over",
        )?;
        self.tell.paragraph(&format!(
            "But a worker only borrows a task, and has to say every now and then that it is still \
             there. {}, that had run out, and the task was free again. {next}'s worker took it as \
             attempt {}.{}",
            later(expired.at.0 - killed),
            again.envelope.attempt + 1,
            match is_code {
                true => " The tests are there already, so its agent starts with those.",
                false => "",
            },
        ))?;
        if !is_code {
            self.first_tests(&task.realm, &task.target).await?;
        }
        let (merged, report) = self.merged(&task.realm, &[CLEO, RUNNER, &merge]).await?;
        self.tell.paragraph(&format!(
            "{} That is what the policy of {} asks for, so {} has pushed the tests and the code to \
             main. No person had to look at them.",
            self.how_it_went(&merged, &report)?,
            merged.record.realm,
            merged.record.envelope.author,
        ))?;
        self.show_comment(
            "The comment on the issue says now:",
            &[merged.record.candidate.to_string()],
        )
        .await
    }

    /// Waits for the tests of a job to be accepted, and says how they failed.
    async fn first_tests(&mut self, realm: &str, job: &str) -> Told {
        let merge = names::merge_actor(realm);
        let tests = self
            .until(
                "tests to be accepted",
                &[ANN, CLEO, RUNNER, &merge],
                |seen| seen.first::<Tests>(|t| t.realm == realm && t.job == job),
            )
            .await?;
        self.why_they_failed(&tests).await
    }

    /// A merge, and the report that came with the patch.
    async fn merged(&mut self, realm: &str, on: &[&str]) -> Told<(Merged, Typed<Report>)> {
        let what = format!("the change of {realm} to be merged");
        let look = |seen: &Seen| {
            let merged = Merged::find(seen, realm, TaskRole::Code)?;
            let report = seen.first::<Report>(|r| r.task == merged.record.task && r.offers)?;
            Some((merged, report))
        };
        self.until(&what, on, look).await
    }

    /// What the agent of a merged patch said, and why the patch was merged.
    fn how_it_went(&self, merged: &Merged, report: &Report) -> Told<String> {
        let runs = |phase, result| {
            let of_phase = merged.evidence.iter().filter(|e| e.request.phase == phase);
            let (good, bad): (Vec<_>, Vec<_>) = of_phase.partition(|e| e.result == result);
            let runs: u32 = good.iter().map(|e| e.request.runs).sum();
            if bad.is_empty() {
                runs
            } else {
                0
            }
        };
        let (control, green, regression) = (
            runs(Phase::Control, TestResult::Failed),
            runs(Phase::Green, TestResult::Passed),
            runs(Phase::Regression, TestResult::Passed),
        );
        let record = &merged.record;
        ensure(
            control > 0 && green > 0 && regression > 0,
            &format!(
                "the tests in {} fail without the code and pass with it",
                record.realm
            ),
        )?;
        Ok(format!(
            "The agent's report: {} The runner has tested the result and signed what came out: without the code \
             the new tests fail, with it they pass ({green} runs), and all tests from before still \
             pass.",
            said(&report.summary),
        ))
    }

    async fn go_on(&mut self) -> Told {
        let first = self
            .until("the first job", &[FLOW], |seen| {
                jobs(seen).into_iter().next()
            })
            .await?;
        let who = person(SHOP.owner);
        if first.needs.is_empty() {
            self.tell.step(&format!("{who}'s agent does the work"))?;
        } else {
            self.tell
                .step(&format!("{who}'s agent goes on with what it knows now"))?;
            let what = "the first job to go on";
            let look = |seen: &Seen| goes_on(seen, &first);
            let (task, needed, by) = self.until(what, &[FLOW], look).await?;
            let summary = needed.result.as_ref().map_or("", |r| r.summary.trim());
            let mut documents = task.brief.context.iter();
            ensure(
                documents.any(|d| d.content.contains(summary)),
                "the brief of the waiting job has the result of the one it needed",
            )?;
            self.tell.paragraph(&format!(
                "As soon as job {} was done, job {} went out again, with the last report of {} \
                 agent in its brief. So {who}'s agent knows what to expect from {} without having \
                 seen the code there.",
                needed.job,
                first.job,
                by.map_or("the other".into(), |r| format!("{}'s", person(&r.author))),
                needed.realm,
            ))?;
        }
        self.first_tests(SHOP.realm, &first.job).await?;
        let merge = names::merge_actor(SHOP.realm);
        let (merged, report) = self.merged(SHOP.realm, &[ANN, RUNNER, &merge]).await?;
        let went = self.how_it_went(&merged, &report)?;
        self.tell.paragraph(&format!(
            "Then comes the code. {went} So {} has pushed this, too.",
            merged.record.envelope.author
        ))
    }

    async fn done(&mut self) -> Told {
        let (github, issue) = (&self.github, self.issue);
        let closed = |seen: &Seen| {
            let issue = github.issue(SHOP.github, issue);
            let jobs = all_done(seen)?;
            (!issue.is_open).then(|| (issue, jobs, seen.clone()))
        };
        let what = "the issue to be closed";
        let closed = self.stage.until(what, &[FLOW, BRIDGE], closed).await?;
        let (closed, jobs, seen) = closed;
        self.tell.step("The issue is closed")?;
        let heads: Vec<_> = jobs
            .iter()
            .filter_map(|j| j.result.as_ref()?.commit.as_ref().map(ToString::to_string))
            .collect();
        let reason = closed.reason.as_deref().unwrap_or("closed").to_owned();
        self.show_comment(
            &format!(
                "All jobs are done, so the bridge has closed {}#{} as {reason}. Its comment for the \
                 last time:",
                SHOP.github, self.issue
            ),
            &[vec!["**Done.**".to_owned()], heads].concat(),
        )
        .await?;

        let mut rows = vec![["repository", "commit", "what", "files"].map(String::from)];
        for Repository { realm, github, .. } in REPOSITORIES.into_iter().rev() {
            let head = self.stage.main_head(realm).await?;
            let last = seen.all::<MergeRecord>(|r| r.realm == realm);
            let last = last.last().map(|r| r.candidate.to_string());
            ensure(
                last.map_or(true, |last| last == head),
                &format!("main of {realm} is where its merge actor has put it"),
            )?;
            let format = "--format=%x00%H%x09%s";
            let log = ["log", "--reverse", format, "--name-only", "main"];
            let log = self.stage.git(realm, log).await?;
            // Before the first there is nothing, and that is what it began with.
            for commit in log.split('\0').skip(2) {
                let mut lines = commit.lines();
                let (id, subject) = lines
                    .next()
                    .and_then(|l| l.split_once('\t'))
                    .unwrap_or_default();
                let files: Vec<_> = lines.filter(|l| !l.is_empty()).collect();
                rows.push([github.into(), id.into(), subject.into(), files.join(", ")]);
            }
        }
        self.tell
            .table("What has been added to the main branches:", &rows)?;

        let issues = REPOSITORIES.map(|r| r.github);
        let issues =
            issues.map(|name| self.github.issues(name).into_iter().map(move |i| (name, i)));
        for (name, issue) in issues.into_iter().flatten() {
            if issue.author != BOT {
                continue;
            }
            ensure(
                issue.is_open && issue.labels.is_empty(),
                "the new issue is open and has no label",
            )?;
            self.show_on_github(
                &format!(
                    "The other thing that the agent found is {}#{}. It is for a person to say \
                     whether agents are to work on it, with the label:",
                    name, issue.number
                ),
                &format!(
                    "{}   [no label]\n\n{}",
                    issue.title,
                    as_text(&issue.body, self.github.url())
                ),
            )?;
        }
        Ok(())
    }

    async fn accounts(&mut self) -> Told {
        self.tell.step("Anybody can check it")?;
        let (bundle, report) = self.stage.prove(&self.ticket).await?;
        let verified = report["verified"].as_bool() == Some(true);
        ensure(verified, "the evidence for the ticket holds")?;
        let merges = report["merges"].as_array().map_or(0, Vec::len);
        self.tell.paragraph(&format!(
            "Everything that was signed for this ticket is exported to one file ({} kB). Another \
             process checks it, with no access to the space or to GitHub and nothing but the root's \
             public key: {} signatures hold, and for {merges} merges the signed test runs are what \
             the policies ask for. \"mas evidence verify\" also lists what this does not prove, \
             such as that the tests say what the issue asks for.",
            std::fs::metadata(&bundle).map_or(0, |m| m.len()) / 1_000,
            report["signed"],
        ))?;
        let admin = Some(names::ADMIN);
        let ledger = args(["ledger", self.ticket.as_str()]);
        let ledger = self.stage.command(admin, ledger).await?;
        self.tell.block(
            "Who has worked on it, by \"mas ledger\". Everybody pays for their own agent. The one that \
             was killed did not get to report anything:",
            &ledger,
        )?;
        let replay = self.stage.close().await?;
        self.tell.paragraph(&format!(
            "All processes have stopped when asked to. The log of the hub is checked last: {replay}."
        ))
    }
}

#[cfg(test)]
mod tests {
    use mas_core::Event;
    use mas_trust::DsseEnvelope;
    use mas_vocab::kinds::{ContextDoc, JobResult, OpenTo, TaskBrief, Wants};
    use serde_json::json;

    use super::*;

    /// What arrives when somebody puts out a tuple.
    fn put_out<T: Kind>(item: &T) -> Event {
        let envelope = json!({
            "id": 1, "rev": 1, "author": "flow", "role": "flow", "created_at": 0, "attempt": 0,
            "max_attempts": 5,
        });
        let tuple = item.to_tuple(DEFAULT_SPACE).unwrap();
        let tuple = json!({ "envelope": envelope, "tuple": tuple });
        let event = json!({ "rev": 1, "at": 0, "kind": "out", "tuple": tuple });
        serde_json::from_value(event).unwrap()
    }

    fn a_job(job: &str, state: JobState, needs: &[&str]) -> Job {
        Job {
            ticket: "t".into(),
            job: job.into(),
            realm: "shop".into(),
            state,
            wants: Wants::Code,
            role: TaskRole::Test,
            depth: 0,
            title: "Vouchers".into(),
            description: String::new(),
            found_by: None,
            needs: needs.iter().map(|n| n.to_string()).collect(),
            result: None,
            why: None,
        }
    }

    fn a_report(job: &str, outcome: ReportOutcome, summary: &str) -> Report {
        Report {
            ticket: "t".into(),
            job: job.into(),
            realm: "shop".into(),
            author: "ann".into(),
            role: TaskRole::Code,
            round: 1,
            task: format!("shop/code/t/{job}/1"),
            outcome,
            offers: false,
            summary: summary.into(),
            needs: Vec::new(),
            found: Vec::new(),
        }
    }

    fn commit(digit: &str) -> CommitId {
        serde_json::from_value(json!(digit.repeat(40))).unwrap()
    }

    /// Whatever arrives first, `look` finds nothing in what was `before` until all has arrived.
    fn takes_all<T>(before: &[Event], step: &[Event], look: impl Fn(&Seen) -> Option<T>) -> T {
        for first in 0..step.len() {
            let mut turned = step.to_vec();
            turned.rotate_left(first);
            for order in [turned.clone(), turned.into_iter().rev().collect()] {
                for arrived in 0..step.len() {
                    let seen = Seen([before, &order[..arrived]].concat());
                    assert!(look(&seen).is_none(), "{first}, {arrived}: {seen:?}");
                }
                assert!(look(&Seen([before, &order[..]].concat())).is_some());
            }
        }
        look(&Seen([before, step].concat())).unwrap()
    }

    #[test]
    fn the_first_report_is_told_with_all_that_came_of_it() {
        let before = [put_out(&a_job("1", JobState::Open, &[]))];
        let blocked = put_out(&a_report("1", ReportOutcome::Blocked, "Not yet."));
        let step = [
            blocked,
            put_out(&a_job("1", JobState::Waiting, &["2", "3"])),
            put_out(&a_job("2", JobState::Open, &[])),
            put_out(&a_job("3", JobState::Open, &[])),
        ];
        let (_, needed) = takes_all(&before, &step, first_report);
        let needed: Vec<_> = needed.iter().map(|j| j.job.as_str()).collect();
        assert_eq!(needed, ["2", "3"]);
        // Nothing comes of this one.
        let done = [put_out(&a_report("1", ReportOutcome::Done, "Tests."))];
        assert_eq!(takes_all(&before, &done, first_report).1, []);
    }

    #[test]
    fn a_job_goes_on_with_what_the_other_one_ended_with() {
        let with = |state, summary: &str, commit| Job {
            result: Some(JobResult {
                summary: summary.into(),
                commit,
            }),
            ..a_job("2", state, &[])
        };
        let first = a_job("1", JobState::Waiting, &["2"]);
        // The tests of the other job were reported on earlier.
        let before = [
            put_out(&first),
            put_out(&with(JobState::Open, "Tests.", None)),
            put_out(&a_report("2", ReportOutcome::Done, "Tests.")),
        ];
        let task = Task {
            realm: "shop".into(),
            contract: "t".into(),
            target: "1".into(),
            role: TaskRole::Test,
            round: 1,
            open_to: OpenTo::Owner,
            obligation: None,
            brief: TaskBrief {
                context: vec![ContextDoc {
                    name: "result of job 2".into(),
                    content: "discount()".into(),
                }],
                ..TaskBrief::default()
            },
            base_hint: None,
            fixture: None,
        };
        let step = [
            put_out(&with(JobState::Done, "discount()", Some(commit("a")))),
            put_out(&task),
            put_out(&a_report("2", ReportOutcome::Done, "discount()")),
        ];
        let (_, needed, report) = takes_all(&before, &step, |seen| goes_on(seen, &first));
        assert_eq!(needed.result.as_ref().unwrap().summary, "discount()");
        assert_eq!(report.unwrap().summary, "discount()");
    }

    #[test]
    fn the_end_is_told_with_all_merges() {
        let done = |job: &str, commit| Job {
            result: Some(JobResult {
                summary: "Done.".into(),
                commit: Some(commit),
            }),
            ..a_job(job, JobState::Done, &[])
        };
        let merge = |job: &str, commit: CommitId| MergeRecord {
            realm: "shop".into(),
            contract: "t".into(),
            target: job.into(),
            base: commit.clone(),
            candidate: commit,
            role: TaskRole::Code,
            envelope: DsseEnvelope::unsigned("text", b"nobody reads it here"),
            patch: 1,
            task: "shop/code/t/1/1".into(),
        };
        let before = [
            put_out(&a_job("1", JobState::Waiting, &["2"])),
            put_out(&a_job("2", JobState::Open, &[])),
        ];
        let step = [
            put_out(&done("1", commit("a"))),
            put_out(&done("2", commit("b"))),
            put_out(&merge("1", commit("a"))),
            put_out(&merge("2", commit("b"))),
        ];
        assert_eq!(takes_all(&before, &step, all_done).len(), 2);
    }

    #[test]
    fn a_path_is_one_word_of_the_commands() {
        let text = what_to_try(Path::new("/tmp/two words/it's"), "acme.shop.1");
        assert!(
            text.contains("\n  cd '/tmp/two words/it'\\''s'\n"),
            "{text}"
        );
        let text = what_to_try(Path::new("/tmp/demo"), "acme.shop.1");
        assert!(text.contains("\n  cd /tmp/demo\n"), "{text}");
    }

    #[test]
    fn a_comment_is_shown_as_people_see_it() {
        let github = "http://127.0.0.1:1";
        let comment = "<!-- mas:status acme.shop.1 -->\n**Done.**\n\n\
            - [x] **1** Use a voucher (shop): done with acme/shop@12\n\n\
            Found on the way, and not needed for this:\n\n\
            - [A [b] (c)](<http://127.0.0.1:1/acme/shop/issues/2>)\n\n\
            <sub>This comment is kept up to date.</sub>";
        let text = "Done.\n\n\
            - [x] 1 Use a voucher (shop): done with acme/shop@12\n\n\
            Found on the way, and not needed for this:\n\n\
            - A [b] (c): acme/shop#2\n\n\
            This comment is kept up to date.";
        assert_eq!(as_text(comment, github), text);
        assert_eq!(as_text("<!-- not closed", github), "");
        assert_eq!(as_text("plain", github), "plain");
    }

    #[test]
    fn people_are_called_by_their_names() {
        for (name, called) in [("agent-ben", "Ben"), ("ann", "Ann"), ("", "")] {
            assert_eq!(person(name), called);
        }
    }
}
