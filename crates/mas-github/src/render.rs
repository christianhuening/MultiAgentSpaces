//! What the bridge writes: into tickets from issues, and on GitHub from tickets.

use std::fmt::Write;

use mas_trust::TaskRole;
use mas_vocab::kinds::{FollowUp, FollowUpState, Job, JobState, Problem, Ticket, TicketState};
use mas_vocab::{is_passing, GithubIssue, Typed};

use crate::client::{Comment, Issue, User};
use crate::config::same;
use crate::text::{block, line, size, MAX_BODY};
use crate::visible;
use crate::world::{Activity, Lack, World};
use crate::BridgeConfig;

/// Begins everything that the bridge writes on GitHub, so that it finds it again. It does not
/// show there. By others than the bridge's account it means nothing.
const MARK: &str = "<!-- mas:";
/// Most characters of a title that are shown in a line.
const IN_LINE: usize = 200;
/// Room for what a status says after its lists.
const RESERVE: usize = 2_000;

// Heads of comments about what waits for a person, and what takes their place once it does not.
const JOB_NEEDS: &str = "needs a person:**";
const JOB_GOES_ON: &str = "goes on.**";
const PROBLEM: &str = "**A problem needs a person.**";
const SETTLED: &str = "**This problem holds up nothing any more.**";

// Why a label starts nothing although somebody has set it who may.
pub(crate) const CHANGED: &str = "somebody who may not set labels has changed the title or the \
    text since, or less than a minute before. Read both again.";
pub(crate) const NOT_SHOWN: &str = "GitHub did not tell how it shows the text or a comment, and \
    agents get only what people see there.";
pub(crate) const GONE: &str = "somebody has taken its ticket out of the space.";

/// The mark of one comment or issue. Tickets can have any name, so what could end the mark is
/// written as a number.
pub(crate) fn mark(what: &str, name: &str) -> String {
    mark_of_all(what, name) + " -->"
}

/// How all marks begin whose name begins with this.
pub(crate) fn mark_of_all(what: &str, name: &str) -> String {
    let mut mark = format!("{MARK}{what} ");
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || "-_.+/#".contains(c) {
            mark.push(c);
        } else {
            let _ = write!(mark, "%{:x}%", u32::from(c));
        }
    }
    mark
}

/// Whether the text is by this account and begins with the mark.
pub(crate) fn is_marked(by: Option<&User>, body: Option<&str>, account: &str, mark: &str) -> bool {
    by.is_some_and(|user| same(&user.login, account)) && has_mark(body, mark)
}

pub(crate) fn has_mark(body: Option<&str>, mark: &str) -> bool {
    body.is_some_and(|body| body.starts_with(mark))
}

/// Whether the bridge wrote the comment. The account can be that of a person who also comments
/// by hand.
pub(crate) fn is_own(comment: &Comment, account: &str) -> bool {
    is_marked(
        comment.user.as_ref(),
        comment.body.as_deref(),
        account,
        MARK,
    )
}

// --- for the space -------------------------------------------------------------------------------

/// The title of a ticket, in one line, and its text: what GitHub shows of the issue and of the
/// comments that belong to it, in at most about `max` bytes. If that is too little, older comments
/// give way to newer ones, which can be answers to agents. `None` if GitHub has not told what it
/// shows: what is in a text beyond that is not for agents.
pub(crate) fn ticket_text(
    issue: &Issue,
    comments: &[Comment],
    max: usize,
) -> Option<(String, String)> {
    let shown = |text: Option<&str>, html: Option<&str>| match html {
        Some(html) => Some(visible::markdown(html)),
        None => text.unwrap_or_default().trim().is_empty().then(String::new),
    };
    let mut text = shown(issue.body.as_deref(), issue.body_html.as_deref())?;
    let most = max * 3 / 4;
    if text.len() > most {
        let end = (0..=most).rev().find(|at| text.is_char_boundary(*at));
        text.truncate(end.unwrap_or(0));
        text.push_str("\n\n(The rest is left out.)");
    }
    let mut room = max.saturating_sub(text.len());
    let mut kept = Vec::new();
    for comment in comments.iter().rev() {
        let author = comment.user.as_ref().map_or("", |u| &u.login);
        let date = comment.created_at.format("%Y-%m-%d %H:%M");
        let text = shown(comment.body.as_deref(), comment.body_html.as_deref())?;
        let entry = format!("\n\n---\n\nComment by {author}, {date} UTC:\n\n{text}");
        if entry.len() > room {
            break;
        }
        room -= entry.len();
        kept.push(entry);
    }
    let left_out = comments.len() - kept.len();
    if left_out > 0 {
        let _ = write!(text, "\n\n({left_out} earlier comments are left out.)");
    }
    kept.reverse();
    text.push_str(&kept.concat());
    Some((one_title(&visible::plain(&issue.title)), text))
}

/// The title of an issue in one line.
fn one_title(title: &str) -> String {
    let words = title.split(|c: char| c.is_whitespace() || c.is_control());
    let words: Vec<&str> = words.filter(|w| !w.is_empty()).collect();
    match words.is_empty() {
        true => "(no title)".into(),
        false => words.join(" "),
    }
}

// --- for GitHub ----------------------------------------------------------------------------------

/// The comment that says where a ticket stands. It says the same as long as nothing changes.
pub(crate) fn status(config: &BridgeConfig, world: &World, ticket: &Ticket) -> String {
    let jobs = world.jobs_of(&ticket.ticket);
    let follow_ups = world.follow_ups_of(&ticket.ticket);
    let label = config.label_for(ticket.wants);
    let waits_for_person = jobs.iter().any(|j| j.state == JobState::Failed)
        || world.problems_with(&ticket.ticket).next().is_some();
    let at_work = [Activity::Working, Activity::Judged];
    let is_going_on =
        |j: &&Typed<Job>| j.state == JobState::Open && at_work.contains(&world.activity(j));
    let is_going_on = jobs.iter().any(is_going_on);
    let done = jobs.iter().filter(|j| j.state == JobState::Done).count();
    let head = match ticket.state {
        TicketState::Done => "**Done.**".to_owned(),
        TicketState::Withdrawn => format!(
            "**Agents do not work on this any more.** What has been merged stays. To start anew, \
             set the label `{label}` again while the issue is open."
        ),
        TicketState::Open if waits_for_person => format!(
            "**Agents {} without a person.** What to do is in a comment of its own.",
            match is_going_on {
                true => "are working on this, but a part of it gets no further",
                false => "get no further here",
            }
        ),
        TicketState::Open if jobs.is_empty() => {
            let realm = line(&ticket.realm, IN_LINE);
            match world.lack_of(ticket) {
                None => "**Agents are about to work on this.**".to_owned(),
                Some(Lack::Realm) => format!(
                    "**This waits for a person.** No owner has declared the realm {realm} in the \
                     space. Agents begin once an owner has done that with `mas apply`."
                ),
                Some(Lack::Policy) => format!(
                    "**This waits for a person.** No owner has published a policy for the realm \
                     {realm}, so nothing can be merged there. Agents begin once an owner has done \
                     that with `mas apply`."
                ),
            }
        }
        TicketState::Open => format!(
            "{} {done} of {} jobs are done.",
            match is_going_on {
                true => "**Agents are working on this.**",
                false => "**Nobody works on this at the moment.**",
            },
            jobs.len()
        ),
    };
    let mut lines = vec![head, String::new()];
    lines.extend(jobs.iter().map(|job| job_line(config, world, job, &jobs)));
    if !follow_ups.is_empty() {
        let intro = "Found on the way, and not needed for this:";
        lines.extend([String::new(), intro.to_owned(), String::new()]);
        lines.extend(follow_ups.iter().map(|f| follow_up_line(f)));
    }
    let stop = match ticket.state {
        TicketState::Open => format!(" To stop the work, take the label `{label}` off."),
        _ => String::new(),
    };
    let foot = format!("\n\n<sub>This comment is kept up to date.{stop}</sub>");
    let mut text = mark("status", &ticket.ticket);
    let mut room = MAX_BODY.saturating_sub(size(&text) + RESERVE);
    let count = lines.len();
    for (i, line) in lines.into_iter().enumerate() {
        let needs = size(&line) + 1;
        if needs > room {
            let _ = write!(text, "\n\nand {} more", count - i);
            break;
        }
        room -= needs;
        text.push('\n');
        text.push_str(&line);
    }
    text + &foot
}

fn job_line(config: &BridgeConfig, world: &World, job: &Job, jobs: &[&Typed<Job>]) -> String {
    let needs_person = "**needs a person**, see the comment about it".to_owned();
    let what = match job.role {
        TaskRole::Test => " (tests)",
        TaskRole::Code => " (code)",
        _ => "",
    };
    let state = match job.state {
        JobState::Open => match world.activity(job) {
            Activity::Free => format!("waits for a free agent{what}"),
            Activity::Working => format!("in work{what}"),
            Activity::HandedIn => "waits to be tested".to_owned(),
            Activity::Judged => "being tested".to_owned(),
            Activity::Stuck => needs_person,
        },
        JobState::Waiting => {
            let is_done = |n: &String| {
                let mut jobs = jobs.iter();
                jobs.any(|j| j.job == *n && j.state == JobState::Done)
            };
            let open: Vec<&str> = job
                .needs
                .iter()
                .filter(|n| !is_done(n))
                .map(|n| &**n)
                .collect();
            match open.is_empty() {
                true => "about to go on".to_owned(),
                false => format!("waits for {}", open.join(", ")),
            }
        }
        JobState::Done => match job.result.as_ref().and_then(|r| r.commit.as_ref()) {
            Some(commit) => {
                let mut repositories = config.repositories.iter();
                match repositories.find(|r| r.realm() == job.realm) {
                    // GitHub makes a link of that.
                    Some(repository) => format!("done with {repository}@{commit}"),
                    None => format!("done with commit {commit}"),
                }
            }
            None => "done".to_owned(),
        },
        JobState::Failed => needs_person,
        JobState::Dropped => "dropped".to_owned(),
    };
    let tick = if job.state == JobState::Done {
        'x'
    } else {
        ' '
    };
    let (title, realm) = (line(&job.title, IN_LINE), line(&job.realm, IN_LINE));
    format!("- [{tick}] **{}** {title} ({realm}): {state}", job.job)
}

fn follow_up_line(follow_up: &FollowUp) -> String {
    let title = line(&follow_up.title, IN_LINE);
    let is_plain = |url: &&String| {
        let odd = |c: char| c.is_whitespace() || c.is_control() || "<>\\".contains(c);
        url.starts_with("http") && !url.contains(odd)
    };
    match follow_up.url.as_ref().filter(is_plain) {
        Some(url) if follow_up.state == FollowUpState::Filed => format!("- [{title}](<{url}>)"),
        _ => format!("- {title} ({})", line(&follow_up.realm, IN_LINE)),
    }
}

/// The comment that a label does not count.
pub(crate) fn void(label: &str, why: &str, mark: &str) -> String {
    format!(
        "{mark}\n**The label `{label}` does not count:** {why} To have agents work on this, take \
         the label off and set it again."
    )
}

/// The same for the log.
pub(crate) fn void_in_log(comment: &str) -> String {
    let text = comment.lines().nth(1).unwrap_or_default();
    text.replace(['*', '`'], "")
}

/// The comment that a job has failed, to somebody who can help. `mark` comes first. `problem` is
/// the key of the problem in the space, if it is known.
pub(crate) fn failure(
    config: &BridgeConfig,
    ticket: &Ticket,
    job: &Job,
    problem: Option<&str>,
    mark: &str,
) -> String {
    let label = config.label_for(ticket.wants);
    let head = format!(
        "{mark}\n**Job {} {JOB_NEEDS} {} ({})",
        job.job,
        line(&job.title, IN_LINE),
        line(&job.realm, IN_LINE)
    );
    let mut foot = format!(
        "---\n\nTo go on, answer here what is missing. Then take the label `{label}` off and set it \
         again. That starts the work anew, with all comments of people who may set labels. What \
         has been merged stays."
    );
    if let Some(problem) = problem.filter(|key| is_typed_easily(key)) {
        let _ = write!(
            foot,
            "\n\nAn owner in the space can also give this job one more attempt without starting \
             anew: `mas problem retry \"{problem}\" --note \"what is missing\"`"
        );
    }
    framed(
        &head,
        job.why.as_deref().unwrap_or("No reason is known."),
        &foot,
    )
}

/// The comment about any other problem with a ticket.
pub(crate) fn problem(problem: &Typed<Problem>, mark: &str) -> String {
    let key = &problem.key;
    let close = match is_typed_easily(key) {
        true => format!("`mas problem close \"{key}\"`"),
        false => "`mas problem list` shows it".to_owned(),
    };
    let what = match is_passing(problem) {
        true => "The rest goes on by itself.".to_owned(),
        false => format!(
            "Then an owner in the space closes the problem, and the work goes on without anybody \
             setting the label anew: {close}"
        ),
    };
    let foot = format!("---\n\nTo go on, see to the cause. {what}");
    framed(&format!("{mark}\n{PROBLEM}"), &problem.text, &foot)
}

/// Whether a key can be typed into a shell as it is, between quotation marks.
fn is_typed_easily(key: &str) -> bool {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "-_.+/#:".contains(c);
    key.chars().all(is_plain)
}

/// What takes the place of a comment by [`failure`] or [`problem`] once it calls for nobody any
/// more. Why it was there stays. `None` if it says so already, or if somebody has
/// changed it by hand.
pub(crate) fn settled(comment: &str) -> Option<String> {
    let lines: Vec<&str> = comment.lines().collect();
    let [mark, head, text @ ..] = &lines[..] else {
        return None;
    };
    let head = match head.split_once(JOB_NEEDS) {
        // The title of the job comes after that.
        Some((job, title)) if !job.contains(JOB_GOES_ON) => format!("{job}{JOB_GOES_ON}{title}"),
        _ if *head == PROBLEM => SETTLED.to_owned(),
        _ => return None,
    };
    // The last one is the bridge's own.
    let end = text.iter().rposition(|line| *line == "---")?;
    let text = text[..end].join("\n");
    Some(format!(
        "{mark}\n{head}\n{text}\n---\n\n<sub>That had stopped the work. Nobody has to do anything \
         about it here any more.</sub>"
    ))
}

/// The comment with the answer that a ticket wanted.
pub(crate) fn answer(text: &str, label: &str, mark: &str) -> String {
    let foot = format!(
        "---\n\n<sub>An agent has written this answer. Nobody has checked it. To ask again, say in \
         a comment what is missing, open the issue, take the label `{label}` off and set it \
         again.</sub>"
    );
    framed(mark, text, &foot)
}

/// The text of the issue for work that was found with a ticket. `ticket` is that one, if it is
/// known.
pub(crate) fn follow_up(
    config: &BridgeConfig,
    follow_up: &FollowUp,
    ticket: Option<&Ticket>,
    mark: &str,
) -> String {
    // Naming an issue leaves a trace there, so not for any name that an owner has thought of.
    let is_known = |i: &GithubIssue| config.repositories.iter().any(|r| r.has(i));
    let found_with = match GithubIssue::of_ticket(&follow_up.ticket).filter(is_known) {
        Some(issue) => issue.to_string(),
        None => {
            let shown = ticket.and_then(|t| t.shown.as_deref());
            line(shown.unwrap_or(&follow_up.ticket), IN_LINE)
        }
    };
    let foot = format!(
        "---\n\n<sub>An agent found this while working on {found_with}, which does not need it. \
         If agents are to work on it, set the label `{}`. If nobody is to, close the issue.</sub>",
        config.label
    );
    framed(mark, &follow_up.body, &foot)
}

/// Puts what an agent wrote between what the bridge has to say.
fn framed(head: &str, text: &str, foot: &str) -> String {
    let frame = size(head) + size(foot) + "\n\n\n\n".len();
    let text = block(text, MAX_BODY.saturating_sub(frame));
    format!("{head}\n\n{text}\n\n{foot}")
}
