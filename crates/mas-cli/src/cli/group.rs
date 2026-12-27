//! Commands for a group with repositories of its own.

use std::collections::BTreeSet;
use std::path::Path;

use mas_trust::KeyPair;
use mas_vocab::kinds::{IssueState, Problem as ProblemTuple};
use mas_vocab::{is_passing, Typed};
use serde_json::json;

use super::args::{self, Command, Doctor, Global, HarnessKind, Kit, Problem, Propose};
use super::{with_scratch, End, Output};
use crate::contracts::{self, Consumers, Draft};
use crate::doctor::{self, Agent, Check, Finding, News};
use crate::files::check_private;
use crate::kits::{self, KitRole, KitSource};
use crate::moves::{self, Resumed, Retried};
use crate::rehearsal::{is_about_the_module, LINES};
use crate::setup::{self, Applied, Issued, Manifest, Revoke, Source, TRUST_POLICY_FILE};
use crate::text::{ending, indented, table};
use crate::{tickets, Error, Proposal, Result};

/// What there is to know about a kit that is wrong.
const A_PINNED_KIT: &str = "a change pins its kits, so a wrong one cannot be exchanged, and no \
                            patch will ever pass it";

pub(super) async fn run(global: &Global, command: Command, out: &Output) -> Result<End> {
    match command {
        Command::Key(key) => run_key(key, out)?,
        Command::Init(a) => {
            let manifest = load(&a.manifest)?;
            let issued = setup::init(&manifest, &a.out, a.root_key.as_deref())?;
            out.show(&issued, || first_steps(&a, &manifest, &issued))?;
        }
        Command::Reissue(a) => {
            let manifest = load(&a.manifest)?;
            let revoke = Revoke {
                who: a.revoke,
                from_rev: a.from_rev,
            };
            let issued = setup::reissue(&manifest, &a.dir, a.root_key.as_deref(), &revoke)?;
            out.show(&issued, || describe_issued(&issued))?;
        }
        Command::Apply(a) => {
            let manifest = load(&a.manifest)?;
            let applied = match &a.dir {
                Some(dir) => setup::apply(&manifest, Source::Dir(dir), a.withdraw).await?,
                None => {
                    let caller = global.participant()?;
                    let beside = global.profile.as_deref().unwrap_or(Path::new(""));
                    let beside = beside.with_file_name(TRUST_POLICY_FILE);
                    let source = Source::Caller {
                        caller: &caller,
                        trust_policy: a.trust_policy.as_deref().unwrap_or(&beside),
                    };
                    setup::apply(&manifest, source, a.withdraw).await?
                }
            };
            for line in &applied.warnings {
                tracing::warn!("{line}");
            }
            let whole = a.dir.is_some();
            out.show(&applied, || describe_applied(&applied, whole))?;
        }
        Command::Doctor(a) => return run_doctor(global, a, out).await,
        Command::Kit(Kit::Publish {
            dir,
            realm,
            name,
            role,
            against,
        }) => {
            let source = KitSource {
                dir,
                realm,
                name,
                role: match role {
                    args::KitRole::NewShape => KitRole::NewShape,
                    args::KitRole::OldShape => KitRole::OldShape,
                    args::KitRole::Removal => KitRole::Removal,
                },
                against,
            };
            let p = global.participant()?;
            let place = p.profile.runner.work_dir.as_deref();
            let kit = with_scratch("kit", place, kits::publish(&p, &source)).await?;
            for line in &kit.warnings {
                tracing::warn!("{line}");
            }
            out.show(&kit, || {
                let done = match kit.created {
                    true => "published",
                    false => "was published before",
                };
                let place = match &source.against {
                    Some(dir) => dir.display().to_string(),
                    None => "the provider as it is now".into(),
                };
                let tests = &kit.rehearsal;
                // Others are tests for the runner, but nobody has written them.
                let count = |tests: &[String]| {
                    tests
                        .iter()
                        .filter(|test| !is_about_the_module(test))
                        .count()
                };
                let mut text = format!(
                    "kit {} {done}: {}\ntests: {}; failed on {place}: {}",
                    source.name,
                    kit.digest,
                    count(&tests.tests),
                    count(&tests.failed)
                );
                if let Some(messages) = &tests.does_not_compile {
                    text.push_str(&format!(
                        "\nIt does not compile there:\n{}",
                        indented(messages, "  ")
                    ));
                }
                for why in &tests.reasons {
                    text.push_str(&format!(
                        "\n{} failed:\n{}",
                        why.tests.join(", "),
                        indented(&ending(&why.text, LINES), "  ")
                    ));
                }
                let meant = match source.role {
                    _ if tests.failed.is_empty() => None,
                    KitRole::NewShape if source.against.is_none() => {
                        Some("nothing is missing but what the change is to add")
                    }
                    KitRole::Removal => Some("the old behaviour is what it objects to"),
                    _ => None,
                };
                if let Some(meant) = meant {
                    text.push_str(&format!(
                        "\nThat is as it should be, if {meant}. Make sure of that: a change pins \
                         its kits, and one that fails for any other reason blocks the contract \
                         and cannot be exchanged"
                    ));
                }
                if source.role == KitRole::NewShape && source.against.is_none() {
                    text.push_str(
                        "\nOnce there is a checkout that has the new behaviour, try the kit on \
                         that with --against",
                    );
                }
                if source.role == KitRole::Removal && source.against.is_none() {
                    text.push_str(
                        "\nIt has to fail on a provider that has both behaviours, too. If there \
                         is such a checkout, try the kit on it with --against",
                    );
                }
                text
            })?;
        }
        Command::Propose(a) => propose(global, *a, out).await?,
        Command::Undelegate {
            realm,
            grantee,
            contract,
        } => {
            let p = global.participant()?;
            let taken = moves::undelegate(&p, &realm, &grantee, &contract).await?;
            out.show(&json!({ "withdrawn": taken }), || {
                if taken {
                    format!("{grantee} may no longer offer patches to {realm} for {contract}")
                } else {
                    format!("{grantee} has no delegation from {realm} for {contract}")
                }
            })?;
            if !taken {
                return Ok(End::Nothing);
            }
        }
        Command::Problem(problem) => run_problem(global, problem, out).await?,
        _ => return Err(Error::new("no such command")),
    }
    Ok(End::Done)
}

fn load(path: &Path) -> Result<Manifest> {
    let manifest = Manifest::load(path)?;
    for line in manifest.warnings() {
        tracing::warn!("{line}");
    }
    Ok(manifest)
}

/// The globs for a delegation.
pub(super) fn delegated_paths(d: &args::Delegate) -> Result<Vec<String>> {
    let Some(path) = &d.manifest else {
        return Ok(d.paths.clone());
    };
    let manifest = Manifest::load(path)?;
    let realm = manifest.realm(&d.realm);
    let paths = realm.map(|r| r.source_paths.clone()).unwrap_or_default();
    if paths.is_empty() {
        return Err(Error::new(format!(
            "{} has no source_paths for realm {}. Add them, or give --path",
            path.display(),
            d.realm
        )));
    }
    Ok(paths)
}

fn run_key(key: args::Key, out: &Output) -> Result<()> {
    let (file, key) = match key {
        args::Key::New { file } => {
            let key = KeyPair::generate();
            key.save(&file)?;
            (file, key)
        }
        args::Key::Show { file } => {
            check_private(&file)?;
            let key = KeyPair::load(&file)?;
            (file, key)
        }
    };
    let file = std::path::absolute(&file).map_err(Error::io(&file))?;
    let public = key.public();
    if out.json {
        return out.show(
            &json!({ "key_id": key.key_id(), "public": public, "file": file }),
            String::new,
        );
    }
    // In full: it is there to be copied.
    let file = toml::Value::String(file.display().to_string());
    out.line(&format!(
        "key {}\nFor the manifest, which gets the public half only:\n  {{ public = \"{}\", file \
         = {file} }}",
        key.key_id(),
        public.to_hex()
    ))
}

fn first_steps(a: &args::Init, plan: &Manifest, issued: &Issued) -> String {
    let (dir, manifest) = (a.out.display(), a.manifest.display());
    let mut text = format!("made in {dir}:\n");
    for line in &issued.changes {
        text.push_str(&format!("  {line}\n"));
    }
    text.push_str(&format!(
        "\n{dir}/HANDOUT.txt says who gets what. Next:\n  \
         1. move the root key away from here and off the network{}\n  \
         2. mas serve --config {dir}/hub/server.toml\n  \
         3. mas apply {manifest} --dir {dir}\n  \
         4. hand the directories to their receivers and remove them here, but keep {manifest} and\n     \
         a copy of hub/server.toml, operator/ and root.pub.json: mas reissue and mas apply need\n     \
         them when somebody joins or leaves\n\
         Once the actors and a worker run, an owner starts work with \"mas ticket new\"{}",
        match &a.root_key {
            Some(_) => " (yours was not copied)".into(),
            None => format!(": {dir}/root/root.json"),
        },
        match plan.github.is_some() {
            true => ", and anybody\nwho maintains a repository on GitHub with the label there",
            false => "",
        }
    ));
    text
}

fn describe_issued(issued: &Issued) -> String {
    if issued.changes.is_empty() {
        return format!(
            "nothing to change; trust policy version {} is up to date",
            issued.version
        );
    }
    let list = |lines: &[String]| -> String { lines.iter().map(|l| format!("  {l}\n")).collect() };
    format!(
        "changed:\n{}to do, in this order:\n{}",
        list(&issued.changes),
        list(&issued.to_do)
    )
}

/// `whole`: whether the caller has acted for everybody whose files are there.
fn describe_applied(applied: &Applied, whole: bool) -> String {
    let mut text = String::new();
    for change in &applied.done {
        let mark = if change.changed {
            "changed"
        } else {
            "as it is"
        };
        text.push_str(&format!("{mark:<9} {}: {}\n", change.who, change.what));
    }
    for line in &applied.left {
        text.push_str(&format!("left      {line}\n"));
    }
    for line in &applied.hints {
        text.push_str(&format!("hint      {line}\n"));
    }
    let changed = applied.done.iter().filter(|c| c.changed).count();
    text.push_str(&match changed {
        0 => "nothing to change; ".to_owned(),
        1 => "1 change; ".to_owned(),
        n => format!("{n} changes; "),
    });
    text.push_str(match (whole, applied.left.is_empty()) {
        (true, true) if !applied.warnings.is_empty() => {
            "the space has what the manifest says, and more: see the warnings"
        }
        (true, true) => "the space has all of the manifest",
        (true, false) => "others have to apply the rest",
        (false, _) => "the space has your part of the manifest",
    });
    text
}

fn describe_check(check: &Check) -> String {
    let mark = match check.finding {
        Finding::Ok => "ok",
        Finding::Warning => "WARNING",
        Finding::Failed => "FAILED",
    };
    let mut text = format!("{mark:<8} {}: {}", check.what, check.detail);
    if let Some(output) = &check.output {
        text.push_str(&format!("\n{}", indented(output, "         | ")));
    }
    text
}

async fn run_doctor(global: &Global, a: Doctor, out: &Output) -> Result<End> {
    let agent = match a.harness {
        HarnessKind::Claude => Agent::Claude(a.claude_bin),
        HarnessKind::Api => Agent::Api(a.key_env),
        HarnessKind::Command => Agent::Command,
    };
    let p = global.participant()?;
    // Nobody reads any more if this fails.
    let mut shown = Ok(());
    let mut tell = |news: News<'_>| {
        if !out.json && shown.is_ok() {
            shown = out.text(&match news {
                News::Begins(what) => format!("running  {what}"),
                News::Done(check) => describe_check(check),
            });
        }
    };
    let place = p.profile.runner.work_dir.as_deref();
    let look = async { Ok(doctor::examine(&p, &agent, &mut tell).await) };
    let report = with_scratch("doctor", place, look).await?;
    shown?;
    let healthy = report.is_healthy();
    let json = json!({ "healthy": healthy, "checks": report.checks });
    out.show(&json, || {
        match healthy {
            true => "Everything is in place.",
            false => "Something has to be mended first.",
        }
        .into()
    })?;
    Ok(if healthy { End::Done } else { End::No })
}

async fn propose(global: &Global, a: Propose, out: &Output) -> Result<()> {
    let p = global.participant()?;
    let proposal = match (a.file, a.contract, a.new) {
        (Some(file), ..) => Proposal::load(&file)?,
        (None, Some(contract), Some(new)) => {
            let draft = Draft {
                contract,
                new,
                place: a.place,
                to: a.to,
                description: a.description,
                expand_kits: a.expand_kits,
                removal_kits: a.removal_kits,
                without_removal_kit: a.without_removal_kit,
            };
            let (proposal, warnings) = contracts::draft(&p, &draft).await?;
            for line in warnings {
                tracing::warn!("{line}");
            }
            proposal
        }
        _ => return Err(Error::new("give a FILE, or --contract and --new")),
    };
    let change = &proposal.change;
    contracts::check_kits(&p, change).await?;
    let consumers = contracts::consumers(&p, &change.contract, &change.realm).await?;
    let tests_of_consumers = tests_of_consumers(&change.contract, &consumers);
    if let Some(path) = a.draft {
        proposal.save(&path, &p.profile.space)?;
        return out.show(&json!({ "draft": path }), || {
            format!(
                "nothing is proposed yet. Edit {0} as you like, then: mas propose {0}{1}",
                path.display(),
                tests_of_consumers
            )
        });
    }
    let commit = proposal.submit(p.space(), &p.profile.space).await?;
    out.show(&commit, || {
        format!(
            "proposed the change of {} from {} to {} at revision {}.\nIf tests of realm {} itself \
             expect the old behaviour, change them by hand on its main branch once its first patch \
             has merged and before the removal: patches may not touch them, and the removal cannot \
             pass them{}",
            change.contract, change.from, change.to, commit.rev, change.realm, tests_of_consumers
        )
    })
}

/// What the owners of consumers may have to do by hand, and when.
fn tests_of_consumers(contract: &str, consumers: &Consumers) -> String {
    let Consumers { all, in_go } = consumers;
    if all.is_empty() {
        return String::new();
    }
    let go = match in_go.is_empty() {
        true => "",
        false => {
            ". In Go, a test that names it, such as a field of a struct, does not even compile once \
             it is gone"
        }
    };
    let raise = match in_go.is_empty() {
        true => String::new(),
        false => {
            " (in Go, raises the version of the provider in go.mod to that patch first)".into()
        }
    };
    format!(
        "\nTests of the consumers may use what is to go, too: in their code, or in test data such as \
         JSON and YAML files. No agent may change either{go}. For {}, the owners best see now that \
         their tests do without that. Where some do not, a problem will say so once the first patch \
         of the provider has merged, where old and new are both there. Then the owner changes them by \
         hand{raise}, pushes to the main branch, and has the work go on as \"mas problem list\" \
         says.\nWhoever uses nothing of what changes takes {contract} out of what the realm consumes \
         and publishes that with mas apply --withdraw",
        all.join(" and ")
    )
}

/// What to do about open problems once their causes are mended. `tickets` are the ids of all
/// tickets: a problem with one of them holds up nothing else.
fn ways_out(open: &[Typed<ProblemTuple>], tickets: &BTreeSet<String>) -> String {
    let open = open.iter().filter(|o| o.state == IssueState::Open);
    let (passing, open): (Vec<_>, Vec<_>) = open.partition(|o| is_passing(o));
    let of_ticket = |o: &&Typed<ProblemTuple>| {
        let name = o.key.split_once('/').map(|(name, _)| name);
        name.is_some_and(|name| tickets.contains(name))
    };
    let (of_tickets, open): (Vec<_>, Vec<_>) = open.into_iter().partition(of_ticket);
    let failed = |o: &&Typed<ProblemTuple>| moves::is_about_a_failed_job(o);
    let (failed, of_tickets): (Vec<_>, Vec<_>) = of_tickets.into_iter().partition(failed);
    let worn_out = |o: &&Typed<ProblemTuple>| moves::is_about_a_worn_out_task(&o.key);
    let (retry, close): (Vec<_>, Vec<_>) = open.into_iter().partition(worn_out);
    let numbers = |which: &[&Typed<ProblemTuple>]| -> String {
        let numbers: Vec<String> = which.iter().map(|o| format!("#{}", o.id())).collect();
        numbers.join(", ")
    };
    let mut text = String::new();
    let mut say = |which: &[&Typed<ProblemTuple>], what: &str| {
        if !which.is_empty() {
            text.push_str(&format!("\n{}: {what}.", numbers(which)));
        }
    };
    say(
        &failed,
        "a job of a ticket got no further. mas problem retry NUMBER, or mas problem close NUMBER, gives \
         it one more attempt; what --note says is for its agent, such as the answer to what it asks. \
         That takes an owner of the realm of the job or of the ticket. If the ticket is not worth it: \
         mas ticket withdraw",
    );
    say(
        &of_tickets,
        "once the cause is mended, mas problem close NUMBER lets the ticket go on. No other work waits \
         for that",
    );
    say(
        &retry,
        "a task was given up or turned down too often. Once the cause is mended, mas problem retry \
         NUMBER puts it out again, with what --note says for the agent. Closing the problem \
         instead leaves the work undone",
    );
    say(
        &close,
        "once the cause is mended, mas problem close NUMBER lets things go on. As long as it is open, \
         no old behaviour of that contract is removed",
    );
    say(
        &passing,
        "runs are not done for now: a runner could not do one, or there is none. See to what the \
         problem says. The runs are tried again by themselves, and the problem closes then. Merges \
         of others do not wait for that",
    );
    let pinned: Vec<_> = retry
        .into_iter()
        .filter(|o| moves::is_about_a_pinned_kit(o))
        .collect();
    say(
        &pinned,
        &format!(
            "retrying helps only if the patches were wrong, and not the test kit: {A_PINNED_KIT}"
        ),
    );
    text
}

async fn run_problem(global: &Global, problem: Problem, out: &Output) -> Result<()> {
    let p = global.participant()?;
    match problem {
        Problem::List { contract, all } => {
            let work = match &contract {
                Some(name) => Some(tickets::called(&p, name).await?),
                None => None,
            };
            let id = work.as_ref().map(|(id, _)| id.as_str());
            let found = moves::problems(&p, id, all).await?;
            if let (Some((name, false)), true) = (&work, found.is_empty()) {
                return Err(tickets::nothing_called(name));
            }
            let ids = moves::ticket_ids(&p).await?;
            // They name no contract that one could go by.
            let unreadable = moves::unreadable(&p).await?;
            let mut json: Vec<_> = found
                .iter()
                .map(|o| {
                    json!({
                        "id": o.id(), "key": o.key, "state": o.state, "text": o.text,
                        "author": o.envelope.author,
                    })
                })
                .collect();
            json.extend(unreadable.iter().map(|u| {
                let (tuple, envelope) = (&u.stored.tuple, &u.stored.envelope);
                json!({
                    "id": u.stored.id(), "unreadable": tuple.kind, "author": envelope.author,
                    "error": u.error,
                })
            }));
            out.show(&json, || {
                if json.is_empty() {
                    return "no problems".into();
                }
                let mut rows = vec![["number", "state", "problem"].map(String::from).to_vec()];
                for o in &found {
                    let key = o.key.clone();
                    rows.push(vec![format!("#{}", o.id()), o.state.to_string(), key]);
                }
                for u in &unreadable {
                    let what = format!(
                        "an unreadable {} by {}",
                        u.stored.tuple.kind, u.stored.envelope.author
                    );
                    rows.push(vec![format!("#{}", u.stored.id()), "open".into(), what]);
                }
                let mut text = table(&rows);
                let texts = found.iter().map(|o| (o.id(), &o.text));
                let errors = unreadable.iter().map(|u| (u.stored.id(), &u.error));
                for (id, said) in texts.chain(errors) {
                    text.push_str(&format!("\n#{id}:\n{}\n", indented(said, "  ")));
                }
                text.push_str(&ways_out(&found, &ids));
                if !unreadable.is_empty() {
                    text.push_str(
                        "\nWhat is unreadable holds things up like the others; mas problem close \
                         NUMBER takes it out of the space.",
                    );
                }
                text
            })
        }
        Problem::Close { problem, note } => {
            let closed = moves::close_problem(&p, &problem, note.as_deref()).await?;
            let tuples = closed.commit.outs.iter();
            let mut tuples =
                tuples.filter_map(|o| Typed::<ProblemTuple>::try_from(o.tuple.clone()).ok());
            let worn_out = tuples.find(|o| moves::is_about_a_worn_out_task(&o.key));
            out.show(&closed, || {
                let rev = closed.commit.rev;
                let mut said = format!("problem {problem} is closed at revision {rev}");
                if let Some(job) = &closed.resumed {
                    said.push_str(&format!(". {}", goes_on(job, note.as_deref())));
                }
                if let Some(problem) = &worn_out {
                    said.push_str(&format!(
                        ". Its task is not out again by that. If the work is still to be done: \
                         mas problem retry \"{}\"",
                        problem.key
                    ));
                    if moves::is_about_a_pinned_kit(problem) {
                        said.push_str(&format!(
                            ". That helps only if the patches were wrong, and not the test kit: \
                             {A_PINNED_KIT}"
                        ));
                    }
                }
                said
            })
        }
        Problem::Retry { problem, note } => {
            match moves::retry(&p, &problem, note.as_deref()).await? {
                Retried::Task(task) => {
                    let key = task.key();
                    out.show(&json!({ "task": key }), || {
                        format!("task {key} is out again, and problem {problem} is closed")
                    })
                }
                Retried::Job(job) => out.show(&job, || {
                    let next = goes_on(&job, note.as_deref());
                    format!("problem {problem} is closed. {next}")
                }),
            }
        }
    }
}

/// What follows from an owner's word about a job that has failed.
fn goes_on(job: &Resumed, note: Option<&str>) -> String {
    let Resumed { ticket, job } = job;
    let note = match note {
        Some(_) => "whose agent gets to read the note",
        None => "though its agent gets to read nothing new: --note was not given",
    };
    format!(
        "Job {job} of ticket {ticket} gets one more attempt as soon as the flow rules see this, {note}"
    )
}
