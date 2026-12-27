//! The command line: [`args`] says what can be asked for, [`run`] does it.

pub mod args;
mod group;
mod space;
mod ticket;

use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

use crate::actors::{self, AgentCommand, Ended, Extent, HarnessSpec, DEFAULT_CLAUDE_ARGS};
use crate::evidence::{self, Bundle};
use crate::text::{abbreviate, block};
use crate::world::{Pace, WorldDir, WorldOptions};
use crate::{demo, ledger, logging, owner, tickets, Error, Participant, Result, Span};
use args::*;

/// How a command ended, apart from errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// It did what was asked.
    Done,
    /// It answered the question with no.
    No,
    /// Nothing matched in time.
    Nothing,
}

impl End {
    /// The process's exit status.
    pub fn code(self) -> u8 {
        match self {
            End::Done => 0,
            End::No => 1,
            End::Nothing => 3,
        }
    }
}

/// Where a command's result goes.
struct Output {
    json: bool,
    verbose: bool,
}

impl Output {
    /// Prints one result: as JSON on one line, or as text with long digests cut.
    fn show(&self, json: &impl Serialize, text: impl FnOnce() -> String) -> Result<()> {
        if self.json {
            let line = serde_json::to_string(json)
                .map_err(|e| Error::new(format!("cannot write JSON: {e}")))?;
            return self.line(&line);
        }
        self.text(&text())
    }

    /// Prints a text, with long digests cut.
    fn text(&self, text: &str) -> Result<()> {
        let text = block(text);
        self.line(
            if self.verbose {
                text
            } else {
                abbreviate(&text)
            }
            .trim_end(),
        )
    }

    /// Fails if nobody reads, so that `mas watch | head` ends.
    fn line(&self, line: &str) -> Result<()> {
        let mut out = std::io::stdout().lock();
        writeln!(out, "{line}")
            .and_then(|()| out.flush())
            .map_err(|e| Error::new(format!("standard output: {e}")))
    }
}

impl Global {
    /// The caller, by the profile given.
    pub fn participant(&self) -> Result<Participant> {
        let path = self
            .profile
            .as_deref()
            .ok_or_else(|| Error::new("which profile? Give --profile FILE or set MAS_PROFILE"))?;
        Participant::load(path)
    }
}

/// Carries out a command. Must be called within a multi-threaded Tokio runtime.
pub async fn run(cli: Cli) -> Result<End> {
    let Cli { global, command } = cli;
    logging::init(global.verbose);
    let out = Output {
        json: global.json,
        verbose: global.verbose,
    };
    match command {
        Command::Serve(args) => serve(args).await?,
        Command::World(world) => run_world(world, &out).await?,
        Command::Demo(args) => return demo::run(args, global.verbose).await,
        Command::Run(run) => return run_actor(&global.participant()?, run).await,

        Command::Delegate(d) => {
            let p = global.participant()?;
            let lifetime = d.lifetime.into();
            let paths = group::delegated_paths(&d)?;
            let done =
                owner::delegate(&p, &d.realm, &d.grantee, &d.contract, paths, lifetime).await?;
            for line in &done.warnings {
                tracing::warn!("{line}");
            }
            out.show(&done, || {
                let mut text = format!(
                    "{} may offer patches to {} for {} (tuple {})",
                    d.grantee,
                    d.realm,
                    d.contract,
                    done.out.tuple.id()
                );
                for old in &done.replaced {
                    text.push_str(&format!(", in place of tuple {old}"));
                }
                text
            })?;
        }
        Command::Ask {
            contract,
            locus,
            text,
        } => {
            let p = global.participant()?;
            let id = owner::ask(p.space(), &p.profile.space, &contract, &locus, &text).await?;
            out.show(&serde_json::json!({ "id": id }), || {
                format!("question {id} on {locus} is open; the removal waits for the answer")
            })?;
        }
        Command::Close {
            contract,
            locus,
            answer,
        } => {
            let p = global.participant()?;
            let rev = owner::close(p.space(), &p.profile.space, &contract, &locus, &answer).await?;
            out.show(&serde_json::json!({ "rev": rev }), || {
                format!("closed the question on {locus} at revision {rev}")
            })?;
        }

        Command::Ticket(command) => {
            return ticket::run(&global.participant()?, command, &out).await
        }
        Command::Status { name } => ticket::status(&global.participant()?, name, &out).await?,
        Command::Ledger { name } => {
            let p = global.participant()?;
            let work = match &name {
                Some(name) => Some(tickets::called(&p, name).await?),
                None => None,
            };
            let (space, id) = (&p.profile.space, work.as_ref().map(|(id, _)| id.as_str()));
            let (entries, unreadable) = ledger::ledger(p.space(), space, id).await?;
            // A ticket can be gone from the space, and what was done for it stays in the books.
            if let (Some((name, false)), true) = (&work, entries.is_empty()) {
                return Err(tickets::nothing_called(name));
            }
            let other_runs = match id {
                Some(id) => tickets::other_runs(&p, id).await?,
                None => Vec::new(),
            };
            let json = serde_json::json!({
                "note": ledger::CAVEAT, "entries": entries, "unreadable": unreadable,
                "name": id, "other_runs": other_runs,
            });
            out.show(&json, || {
                let mut text = ledger::render(&entries);
                if unreadable > 0 {
                    text.push_str(&format!("\n{unreadable} usage tuples cannot be read."));
                }
                if let Some(line) = id.and_then(|id| tickets::only_one_run(id, &other_runs)) {
                    text.push_str(&format!("\n{line}."));
                }
                text
            })?;
        }
        Command::Evidence(Evidence::Export { contract, output }) => {
            let p = global.participant()?;
            let (contract, _) = tickets::called(&p, &contract).await?;
            let (bundle, left_out) = evidence::export(&p, &contract).await?;
            for line in left_out {
                tracing::warn!("left out {line}");
            }
            write_output(&output, &bundle.to_json()?)?;
            tracing::info!(
                "{} tuples about {contract} as of revision {}",
                bundle.tuples.len(),
                bundle.exported.rev
            );
            let other_runs = tickets::other_runs(&p, &contract).await?;
            if let Some(line) = tickets::only_one_run(&contract, &other_runs) {
                tracing::warn!("{line}");
            }
        }
        Command::Evidence(Evidence::Verify { file, root }) => {
            let root = evidence::read_root_key(&root)?;
            let report = evidence::verify(&Bundle::load(&file)?, &root);
            out.show(&report, || report.to_string())?;
            if !report.verified {
                return Ok(End::No);
            }
        }
        Command::Replay { database } => {
            let (space_id, report) = mas_kernel::check_database(&database).map_err(|e| {
                let hint = "The hub it belongs to must be stopped.";
                Error::new(format!("{}: {e}. {hint}", database.display()))
            })?;
            let json = serde_json::json!({ "space_id": space_id, "report": report });
            out.show(&json, || {
                let place = format!("space {space_id}, revision {}", report.rev);
                if report.is_ok() {
                    return format!(
                        "{place}: replaying the log from the beginning gives exactly the {} \
                         tuples in the space",
                        report.live
                    );
                }
                let list = report.differences.join("\n  ");
                format!("{place}: the log and the space DISAGREE:\n  {list}")
            })?;
            if !report.is_ok() {
                return Ok(End::No);
            }
        }
        command @ (Command::Key(_)
        | Command::Init(_)
        | Command::Reissue(_)
        | Command::Apply(_)
        | Command::Doctor(_)
        | Command::Kit(_)
        | Command::Propose(_)
        | Command::Undelegate { .. }
        | Command::Problem(_)) => return group::run(&global, command, &out).await,
        command => return space::run(&global.participant()?, command, &out).await,
    }
    Ok(End::Done)
}

/// Does something that takes a while and leaves files about while it does, unless a signal comes
/// first. Either way they are gone in the end; after a crash, whoever is next removes them. They
/// are in `parent`, or in the usual place for temporary files.
async fn with_scratch<T>(
    what: &str,
    parent: Option<&Path>,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let scratch = actors::WorkDir::open(parent)?;
    let _ = tempfile::env::override_temp_dir(scratch.path());
    let cancel = crate::stop_token(false)?;
    let done = cancel.run_until_cancelled(work).await;
    // By now, whatever was started has been killed.
    if let Err(e) = scratch.remove().await {
        tracing::warn!("{e}");
    }
    done.unwrap_or_else(|| Err(Error::new(format!("{what} was interrupted"))))
}

fn write_output(path: &Path, bytes: &[u8]) -> Result<()> {
    if path == Path::new("-") {
        let mut out = std::io::stdout().lock();
        return out
            .write_all(bytes)
            .and_then(|()| out.flush())
            .map_err(|e| Error::new(format!("standard output: {e}")));
    }
    std::fs::write(path, bytes).map_err(Error::io(path))
}

async fn serve(args: Serve) -> Result<()> {
    let cancel = crate::stop_token(args.until_stdin_closes)?;
    let config = mas_server::ServerConfig::load(&args.config)?;
    let server = mas_server::serve(config).await?;
    tracing::info!(
        "hub of space {} at {}, revision {}",
        server.kernel().space_id(),
        server.url(),
        server.kernel().rev().await?
    );
    if args.print_ready {
        let mut out = std::io::stdout().lock();
        writeln!(out, "ready {}", server.url())
            .and_then(|()| out.flush())
            .map_err(|e| Error::new(format!("standard output: {e}")))?;
    }
    cancel.cancelled().await;
    server.shutdown().await?;
    tracing::info!("hub stopped");
    Ok(())
}

async fn run_world(world: World, out: &Output) -> Result<()> {
    match world {
        World::Create {
            dir,
            listen,
            language,
            fixtures,
            fast,
        } => {
            let language = mas_demo::Language::from(language);
            let second = |n| Span(Duration::from_secs(n));
            let pace = fast.then(|| Pace {
                lease: second(5),
                stall_after: second(20),
                poll: second(1),
                backoff_ms: 500,
            });
            let options = WorldOptions {
                language,
                fixtures: fixtures.unwrap_or_else(|| language.fixtures_dir()),
                listen,
                pace,
                worker: Default::default(),
            };
            let world = WorldDir::create(&dir, &options).await?;
            let config = world.server_config();
            let json = serde_json::json!({
                "server_config": config,
                "profiles": world.world.work_dir().join("profiles"),
                "root_key": world.root_key(),
                "proposal": world.proposal(),
            });
            out.show(&json, || {
                let dir = world.world.work_dir().display();
                format!(
                    "world created in {dir}. Next:\n  mas serve --config {}\n  mas world seed \
                     {dir}\n  mas --profile {dir}/profiles/{}.toml propose {}",
                    config.display(),
                    mas_demo::names::owner("alice"),
                    world.proposal().display()
                )
            })
        }
        World::Seed { dir } => {
            let world = WorldDir::open(&dir)?;
            world.seed().await?;
            out.show(&serde_json::json!({ "seeded": true }), || {
                "the starting state is in the space".into()
            })
        }
    }
}

fn extent(length: &Length) -> Extent {
    if length.once {
        Extent::Once {
            wait: length.wait.map(Into::into),
        }
    } else {
        Extent::Forever
    }
}

async fn run_actor(p: &Participant, run: Run) -> Result<End> {
    let parent = match &run {
        Run::Runner(_) => p.profile.runner.work_dir.as_deref(),
        Run::Worker(_) => p.profile.worker.work_dir.as_deref(),
        Run::Flow(_) | Run::Merge(_) | Run::Bridge(_) => None,
    };
    // For everything temporary that any library makes as well, so that it is found after a crash.
    let scratch = actors::WorkDir::open(parent)?;
    let _ = tempfile::env::override_temp_dir(scratch.path());
    let (Run::Runner(length) | Run::Flow(length) | Run::Merge(length) | Run::Bridge(length)) = &run
    else {
        let Run::Worker(worker) = run else {
            return Err(Error::new("no such actor"));
        };
        let spec = harness_spec(&worker)?;
        let cancel = crate::stop_token(worker.length.until_stdin_closes)?;
        let extent = extent(&worker.length);
        let ended = actors::worker(p, scratch.path(), &spec, extent, &cancel).await?;
        return Ok(end_of("worker", ended));
    };
    let cancel = crate::stop_token(length.until_stdin_closes)?;
    let extent = extent(length);
    Ok(match run {
        Run::Runner(_) => end_of(
            "runner",
            actors::runner(p, scratch.path(), extent, &cancel).await?,
        ),
        Run::Flow(_) => end_of("flow", actors::flow(p, extent, &cancel).await?),
        Run::Bridge(_) => end_of("bridge", actors::bridge(p, extent, &cancel).await?),
        _ => end_of("merge actor", actors::merge(p, extent, &cancel).await?),
    })
}

fn end_of(actor: &str, ended: Ended) -> End {
    match ended {
        Ended::Idle => End::Nothing,
        Ended::Stopped | Ended::Worked => {
            tracing::info!("{actor} stopped");
            End::Done
        }
    }
}

/// A program given by a relative path, as seen from here. Agents start in the checkout they
/// work on, where it would mean something else. A bare name is looked for in PATH.
fn from_here(program: &Path) -> Result<PathBuf> {
    if program.components().count() < 2 {
        return Ok(program.to_owned());
    }
    std::path::absolute(program).map_err(Error::io(program))
}

fn harness_spec(w: &Worker) -> Result<HarnessSpec> {
    let programs = [
        (mas_trust::TaskRole::Expand, &w.expand),
        (mas_trust::TaskRole::Adapt, &w.adapt),
        (mas_trust::TaskRole::Contract, &w.contract),
        (mas_trust::TaskRole::Test, &w.test),
        (mas_trust::TaskRole::Code, &w.code),
        (mas_trust::TaskRole::Answer, &w.answer),
    ];
    if w.harness != HarnessKind::Command && programs.iter().any(|(_, p)| p.is_some()) {
        return Err(Error::new(
            "a program for the tasks of one role, such as --code, goes with --harness command only",
        ));
    }
    let command = |program: &Path, args: &[String]| -> Result<AgentCommand> {
        Ok(AgentCommand {
            program: from_here(program)?,
            args: args.to_vec(),
        })
    };
    Ok(match w.harness {
        HarnessKind::Command => HarnessSpec::Command {
            default: match w.rest.split_first() {
                Some((program, args)) => Some(command(Path::new(program), args)?),
                None => None,
            },
            by_role: programs
                .into_iter()
                .filter_map(|(role, program)| Some((role, program.as_ref()?)))
                .map(|(role, program)| Ok((role, command(program, &[])?)))
                .collect::<Result<_>>()?,
        },
        HarnessKind::Claude => HarnessSpec::Claude {
            program: from_here(&w.claude_bin)?,
            model: w.model.clone(),
            args: if w.rest.is_empty() {
                DEFAULT_CLAUDE_ARGS.map(String::from).to_vec()
            } else {
                w.rest.clone()
            },
        },
        HarnessKind::Api => HarnessSpec::Api {
            model: w
                .model
                .clone()
                .ok_or_else(|| Error::new("--harness api needs --model"))?,
            base_url: w.api_url.clone(),
            key_env: w.key_env.clone(),
            max_tokens: w.max_tokens,
            allow_commands: w.allow_commands,
        },
    })
}
