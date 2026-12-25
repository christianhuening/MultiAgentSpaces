//! Commands for a group with repositories of its own.

use std::path::Path;

use mas_go::COMPILES;
use mas_trust::KeyPair;
use serde_json::json;

use super::args::{self, Command, Doctor, Global, HarnessKind, Kit, Problem, Propose};
use super::{End, Output};
use crate::contracts::{self, Draft};
use crate::doctor::{self, Agent, Finding};
use crate::files::check_private;
use crate::kits::{self, KitRole, KitSource};
use crate::setup::{self, Applied, Issued, Manifest, Revoke, Source, TRUST_POLICY_FILE};
use crate::text::{indented, table};
use crate::{moves, Error, Proposal, Result};

pub(super) async fn run(global: &Global, command: Command, out: &Output) -> Result<End> {
    match command {
        Command::Key(key) => run_key(key, out)?,
        Command::Init(a) => {
            let manifest = load(&a.manifest)?;
            let issued = setup::init(&manifest, &a.out, a.root_key.as_deref())?;
            out.show(&issued, || first_steps(&a, &issued))?;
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
            let kit = kits::publish(&global.participant()?, &source).await?;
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
                // That everything compiles is a test for the runner, but not for people.
                let count = |tests: &[String]| tests.iter().filter(|t| *t != COMPILES).count();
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
                    if source.role == KitRole::NewShape {
                        text.push_str(
                            "\nThat is as it should be, if nothing is missing but what the change \
                             is to add. Once there is a checkout that has it, try the kit on that \
                             with --against",
                        );
                    }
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

fn first_steps(a: &args::Init, issued: &Issued) -> String {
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
         4. hand the directories to their receivers and remove them here",
        match &a.root_key {
            Some(_) => " (yours was not copied)".into(),
            None => format!(": {dir}/root/root.json"),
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

async fn run_doctor(global: &Global, a: Doctor, out: &Output) -> Result<End> {
    let agent = match a.harness {
        HarnessKind::Claude => Agent::Claude(a.claude_bin),
        HarnessKind::Api => Agent::Api(a.key_env),
        HarnessKind::Command => Agent::Command,
    };
    let report = doctor::examine(&global.participant()?, &agent).await;
    let healthy = report.is_healthy();
    let json = json!({ "healthy": healthy, "checks": report.checks });
    out.show(&json, || {
        let mut text = String::new();
        for check in &report.checks {
            let mark = match check.finding {
                Finding::Ok => "ok",
                Finding::Warning => "WARNING",
                Finding::Failed => "FAILED",
            };
            text.push_str(&format!("{mark:<8} {}: {}\n", check.what, check.detail));
        }
        text.push_str(match healthy {
            true => "Everything is in place.",
            false => "Something has to be mended first.",
        });
        text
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
    if let Some(path) = a.draft {
        proposal.save(&path, &p.profile.space)?;
        return out.show(&json!({ "draft": path }), || {
            format!(
                "nothing is proposed yet. Edit {0} as you like, then: mas propose {0}",
                path.display()
            )
        });
    }
    let commit = proposal.submit(p.space(), &p.profile.space).await?;
    let change = &proposal.change;
    out.show(&commit, || {
        format!(
            "proposed the change of {} from {} to {} at revision {}.\nIf tests of realm {} itself \
             expect the old behaviour, change them by hand on its main branch once its first patch \
             has merged and before the removal: patches may not touch them, and the removal cannot \
             pass them",
            change.contract, change.from, change.to, commit.rev, change.realm
        )
    })
}

async fn run_problem(global: &Global, problem: Problem, out: &Output) -> Result<()> {
    let p = global.participant()?;
    match problem {
        Problem::List { contract, all } => {
            let found = moves::problems(&p, contract.as_deref(), all).await?;
            // They name no contract that one could go by.
            let unreadable = moves::unreadable(&p).await?;
            let mut json: Vec<_> = found
                .iter()
                .map(|o| json!({ "id": o.id(), "key": o.key, "state": o.state, "text": o.text }))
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
                text.push_str(
                    "\nOnce the cause is mended: mas problem retry NUMBER puts a task out again \
                     that was given up or turned down too often; mas problem close NUMBER settles \
                     the others.",
                );
                text
            })
        }
        Problem::Close { problem, note } => {
            let commit = moves::close_problem(&p, &problem, note.as_deref()).await?;
            let mut keys = commit
                .outs
                .iter()
                .filter_map(|o| o.tuple.tuple.get_str("key"));
            let worn_out = keys.find(|key| moves::is_about_a_worn_out_task(key));
            out.show(&commit, || {
                let mut said = format!("problem {problem} is closed at revision {}", commit.rev);
                if let Some(key) = worn_out {
                    said.push_str(&format!(
                        ". Its task is not out again by that. If the work is still to be done: \
                         mas problem retry \"{key}\""
                    ));
                }
                said
            })
        }
        Problem::Retry { problem, note } => {
            let task = moves::retry(&p, &problem, note.as_deref()).await?;
            let key = task.key();
            out.show(&json!({ "task": key }), || {
                format!("task {key} is out again, and problem {problem} is closed")
            })
        }
    }
}
