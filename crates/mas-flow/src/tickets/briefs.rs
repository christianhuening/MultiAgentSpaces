//! What an agent is told about a job (section 14.5). How it is to report, the worker adds, as
//! that is what reads the report.

use mas_trust::TaskRole;
use mas_vocab::kinds::{
    ContextDoc, FollowUp, Job, JobState, Realm, Task, TaskBrief, Ticket, Wants,
};
use mas_vocab::{one_line, split_run, Typed};

use super::board::Desk;
use super::text::{cut, quote, room, title};
use crate::briefs::SCOPE;

/// Most room for one document, and for all of a brief. A task has to fit into a tuple together
/// with what the merge actor adds when it turns a patch down.
const MAX_DOCUMENT: usize = 32 << 10;
const MAX_DOCUMENTS: usize = 256 << 10;
/// Longest title in the objective.
const MAX_TITLE: usize = 200;

/// A ticket as it is once the step is done that a brief goes out with.
pub(super) struct Scene<'a> {
    pub desk: &'a Desk<'a>,
    /// All of them, by their numbers.
    pub jobs: Vec<&'a Job>,
}

pub(super) fn document(name: impl Into<String>, content: impl Into<String>) -> ContextDoc {
    ContextDoc {
        name: name.into(),
        content: content.into(),
    }
}

/// What an earlier agent said about a round, and what is to be said about that.
pub(super) fn said(round: u32, why: &str, summary: &str) -> ContextDoc {
    let agent = "the agent that worked on this job before";
    document(
        format!("report of round {round}"),
        format!("{why}\n\n{}", quote(agent, summary)),
    )
}

impl Scene<'_> {
    /// The task for the present role of a job. It begins at the job's tests if it is to write the
    /// code, or else at the head of the branch, which the worker looks up.
    pub fn task(
        &self,
        job: &Job,
        round: u32,
        former: &[ContextDoc],
        news: Vec<ContextDoc>,
    ) -> Task {
        let tests = self.desk.tests_in_force(job);
        let tests = tests.filter(|_| job.role == TaskRole::Code);
        let base = tests.map(|t| t.commit.clone());
        job.task(round, self.brief(job, former, news), base)
    }

    /// The brief for the present role of a job. `former` are the documents of the last task of
    /// that role: what has gone wrong so far stays there, and everything else is as of now.
    /// `news` say why there is another task.
    fn brief(&self, job: &Job, former: &[ContextDoc], news: Vec<ContextDoc>) -> TaskBrief {
        let (realm, wanted) = (&job.realm, title(&job.title, MAX_TITLE));
        let asked = match &job.found_by {
            None => "The document \"ticket\" says what is asked for.",
            Some(_) => {
                "It is one part of what the document \"ticket\" asks for: the document \"job\" says \
                 which."
            }
        };
        let of = format!(
            "job {} of ticket {}, {wanted:?}. {asked}",
            job.job,
            shown(self.desk.ticket)
        );
        let (objective, mut constraints, expected_output) = match job.role {
            TaskRole::Test => (
                format!("Write the tests for {of} Another agent writes the code afterwards."),
                vec![SCOPE.to_owned()],
                "Tests for what the job asks for. They fail now, and pass once the code does it.",
            ),
            TaskRole::Code => (
                format!("Write the code for {of} Its tests are there already."),
                vec![SCOPE.to_owned()],
                "The tests for the job pass, and so do all others that pass now.",
            ),
            _ => (
                format!("Find the answer to {of}"),
                Vec::new(),
                "The answer, for people. Changes to files are thrown away.",
            ),
        };
        constraints.push(format!(
            "This repository, realm {realm:?}, is the only one you work in. If something is \
             missing in another realm, do not make up for it here: report what is needed there, \
             and that you are blocked if you cannot go on without it."
        ));
        if self.desk.ticket.wants == Wants::Answer {
            constraints.push(
                "The ticket wants an answer and no code. So nothing is changed for it anywhere: a \
                 change that you hold necessary belongs into the answer, and becomes a ticket of its \
                 own if you report it."
                    .to_owned(),
            );
        }
        let mut context = self.documents(job);
        let is_former = |doc: &&ContextDoc| {
            let new = context.iter().chain(&news);
            !IS_NOW.contains(&&*doc.name)
                && !doc.name.starts_with(RESULT)
                && !new.into_iter().any(|n| n.name == doc.name)
        };
        let former: Vec<_> = former.iter().filter(is_former).cloned().collect();
        context.extend(former);
        context.extend(news);
        shorten(&mut context);
        TaskBrief {
            objective,
            context,
            constraints,
            expected_output: expected_output.to_owned(),
        }
    }

    fn documents(&self, job: &Job) -> Vec<ContextDoc> {
        let mut all = vec![document(TICKET, about(self.desk.ticket))];
        if let Some(by) = &job.found_by {
            let agent = format!("the agent that worked on job {by} and found that this is needed");
            let text = format!("{}\n\n{}", job.title, job.description);
            all.push(document(JOB, quote(&agent, &text)));
        }
        all.push(document(JOBS, self.overview(job)));
        all.push(document(
            REALMS,
            realms(&self.desk.world.realms, &job.realm),
        ));
        let tests = self.desk.tests_in_force(job);
        if let Some(tests) = tests.filter(|_| job.role == TaskRole::Code) {
            let mut text =
                "These files are what the tests for this job have added or changed:\n".to_owned();
            for path in &tests.touched {
                text.push_str(&format!("- {}\n", one_line(path)));
            }
            all.push(document(TESTS, text));
        }
        let needed = self.jobs.iter().filter(|j| job.needs.contains(&j.job));
        all.extend(needed.filter_map(|j| result(j)));
        all.extend(self.earlier_runs());
        all
    }

    fn overview(&self, this: &Job) -> String {
        let mut text = "The jobs of the ticket. Agents have named those after the first.\n".into();
        for job in &self.jobs {
            list(&mut text, job);
            if job.job == this.job {
                text.push_str(" (this one)");
            }
        }
        text
    }

    /// What there is from the times that the ticket was started before.
    fn earlier_runs(&self) -> Option<ContextDoc> {
        let (base, run) = split_run(self.desk.id());
        let mut text = String::new();
        // Of those that there are: somebody may have chosen the number.
        for (earlier, id) in self.desk.board.runs(base).range(..run) {
            let jobs = self.desk.board.jobs(id);
            let ticket = self.desk.board.ticket(&self.desk.world.verifier, id);
            let state = ticket.map(|t| t.state.to_string());
            let state = state.map_or_else(String::new, |s| format!(", {s}"));
            text.push_str(&format!("Run {earlier}{state}:\n"));
            for job in jobs {
                list(&mut text, job);
                if let Some(why) = &job.why {
                    let why = quote("the rules and the agents of that run", why);
                    text.push_str(&format!("\n\nWhy it had failed. {why}\n"));
                }
                if let Some(result) = &job.result {
                    if let Some(commit) = &result.commit {
                        text.push_str(&format!("\n\nMerged as commit {commit}."));
                    }
                    let said = quote("the last agent on this job", &result.summary);
                    text.push_str(&format!("\n\n{said}\n"));
                }
            }
            let found = self.desk.found_earlier().filter(|f| f.ticket == *id);
            let found: Vec<_> = found.map(|f| found_line(f)).collect();
            if !found.is_empty() {
                text.push_str(&format!(
                    "\nFound on the way then, and an issue of its own by now or soon. It need not \
                     be reported again:\n{}\n",
                    found.concat()
                ));
            }
            text.push('\n');
        }
        let intro = "The ticket was started before. What was merged then is in the repositories.";
        (!text.is_empty()).then(|| document(RUNS, format!("{intro}\n\n{text}")))
    }
}

const TICKET: &str = "ticket";
const JOB: &str = "job";
const JOBS: &str = "jobs";
const REALMS: &str = "realms";
const TESTS: &str = "tests";
const RUNS: &str = "earlier runs";
/// Documents that are written anew for every task.
const IS_NOW: [&str; 6] = [TICKET, JOB, JOBS, REALMS, TESTS, RUNS];
const RESULT: &str = "result of job ";

/// How people call a ticket.
pub(super) fn shown(ticket: &Ticket) -> String {
    one_line(ticket.shown.as_deref().unwrap_or(&ticket.ticket))
}

fn about(ticket: &Ticket) -> String {
    let mut text = format!("Ticket {}: {}\n", shown(ticket), one_line(&ticket.title));
    if let Some(url) = &ticket.url {
        text.push_str(&format!("{}\n", one_line(url)));
    }
    text.push_str(&format!("It is about realm {:?}.\n", ticket.realm));
    if !ticket.body.trim().is_empty() {
        text.push_str(&format!("\n{}\n", ticket.body.trim()));
    }
    text
}

/// Adds a line about a job.
fn list(text: &mut String, job: &Job) {
    let (number, realm, state) = (&job.job, &job.realm, job.state);
    let title = one_line(&title(&job.title, MAX_TITLE));
    text.push_str(&format!(
        "\n- job {number}, realm {realm}, {state}: {title}"
    ));
}

/// A line about what was found on the way.
fn found_line(follow_up: &FollowUp) -> String {
    let title = one_line(&title(&follow_up.title, MAX_TITLE));
    let url = follow_up.url.as_deref();
    let url = url.map_or_else(String::new, |url| format!(" ({})", one_line(url)));
    format!("\n- realm {}: {title}{url}", follow_up.realm)
}

fn realms(all: &[Typed<Realm>], this: &str) -> String {
    let mut text = "The repositories that the space knows. Each is a realm.\n".to_owned();
    for realm in all {
        text.push_str(&format!("\n- {}", realm.realm));
        if !realm.provides.is_empty() {
            let provides = realm.provides.join(", ");
            text.push_str(&format!(", provides {}", one_line(&provides)));
        }
        if realm.realm == this {
            text.push_str(" (this repository)");
        }
    }
    text
}

/// What has come out of a job that is done.
fn result(job: &Job) -> Option<ContextDoc> {
    let result = job
        .result
        .as_ref()
        .filter(|_| job.state == JobState::Done)?;
    let commit = match &result.commit {
        Some(commit) => format!("Merged as commit {commit} of realm {:?}.", job.realm),
        None => "Nothing was merged for it.".into(),
    };
    let agent = format!("the agent that worked on job {}", job.job);
    let said = quote(&agent, &format!("{}\n\n{}", job.title, result.summary));
    Some(document(
        format!("{RESULT}{}", job.job),
        format!("{commit}\n\n{said}"),
    ))
}

/// Cuts documents until they fit, the longest first.
fn shorten(documents: &mut [ContextDoc]) {
    for doc in documents.iter_mut() {
        doc.content = cut(&doc.content, MAX_DOCUMENT);
    }
    let size = |doc: &ContextDoc| room(&doc.content);
    while documents.iter().map(size).sum::<usize>() > MAX_DOCUMENTS {
        let Some(longest) = documents.iter_mut().max_by_key(|doc| size(doc)) else {
            return;
        };
        longest.content = cut(&longest.content, size(longest) / 2);
    }
}
