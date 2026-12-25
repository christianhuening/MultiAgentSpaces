//! `mas demo`: the reference scenario of the specification's section 6, with a process for
//! every actor.

mod code;
mod history;
mod stage;
mod story;
mod tell;

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::Path;
use std::time::Duration;

use mas_demo::{names, Language, CONTRACT};
use tokio_util::sync::CancellationToken;

use crate::actors::WorkDir;
use crate::cli::args::{Demo, DemoHarness};
use crate::cli::End;
use crate::profile::WorkerTuning;
use crate::world::{Pace, WorldDir, WorldOptions};
use crate::{process, Error, Result, Span};
use code::Toolchain;
use history::{Stop, Told};
use stage::Stage;
use story::{describe_agents, Agents, Story, MAX_TURNS, MAX_WALL_CLOCK};
use tell::Teller;

/// Time to think again before a subscription is used.
const SECOND_THOUGHTS: Duration = Duration::from_secs(5);

/// Why there is no happy end.
struct Failure {
    why: Error,
    /// Whether the world may help to find out more.
    look: bool,
}

impl From<Error> for Failure {
    fn from(why: Error) -> Self {
        Failure { why, look: false }
    }
}

/// A port that nobody listens on at the moment. The hub comes back to it after its restart.
fn free_port() -> Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0));
    let address = listener.and_then(|l| l.local_addr());
    let address = address.map_err(|e| Error::new(format!("no free port: {e}")))?;
    Ok(address.port())
}

/// Fails if the Claude CLI cannot be started. Says nothing about its login.
async fn check_claude(program: &Path) -> Result<()> {
    let limit = Duration::from_secs(30);
    let command = process::command(program, ["--version"]);
    let done = process::run("the Claude CLI", command, limit).await?;
    if done.status.success() {
        return Ok(());
    }
    Err(Error::new(format!(
        "{} --version ended with {}",
        program.display(),
        done.status
    )))
}

/// Runs the demo. Fails if anything in the story does not come true.
pub async fn run(args: Demo, verbose: bool) -> Result<End> {
    let cancel = crate::stop_token(false)?;
    // For everything temporary, so that it is found after a crash. The world is in there as
    // well unless it was given a place.
    let scratch = WorkDir::open(None, "demo")?;
    let _ = tempfile::env::override_temp_dir(scratch.path());
    let code = Toolchain::find(args.language.into(), scratch.path()).await?;
    let (given, keep) = (args.dir.clone(), args.keep);
    let world = given.clone().unwrap_or(scratch.path().join("world"));

    // When this returns, every process has ended or was killed.
    let ended = play(args, code, &world, verbose, &cancel).await;
    let keep = given.is_none()
        && match &ended {
            Ok(_) => keep,
            Err(failure) => failure.look,
        };
    let left = if keep {
        if ended.is_err() {
            eprintln!("Everything is still in {}.", world.display());
        }
        scratch.keep()
    } else {
        scratch.remove().await
    };
    if let Err(e) = left {
        tracing::warn!("{e}");
    }
    ended.map_err(|failure| failure.why)
}

async fn play(
    args: Demo,
    code: Toolchain,
    world: &Path,
    verbose: bool,
    cancel: &CancellationToken,
) -> std::result::Result<End, Failure> {
    let seconds = |n| Span(Duration::from_secs(n));
    let mut worker = WorkerTuning::default();
    let (agents, patience, pace) = match args.harness {
        DemoHarness::Scripted => {
            let pace = Pace {
                lease: seconds(4),
                stall_after: seconds(8),
                poll: Span(Duration::from_millis(500)),
                backoff_ms: 200,
            };
            // For one step of the story, not for a request of the actors.
            let patience = match code.language() {
                Language::Python => Duration::from_secs(60),
                // Much of the standard library may have to be built, on one slow processor.
                Language::Go => Duration::from_secs(5 * 60),
            };
            (Agents::Scripted, patience, pace)
        }
        DemoHarness::Claude => {
            check_claude(&args.claude_bin).await?;
            worker.max_turns = Some(MAX_TURNS);
            worker.max_wall_clock = Some(Span(MAX_WALL_CLOCK));
            let agents = Agents::Claude {
                program: args.claude_bin,
                model: args.model,
            };
            let pace = Pace {
                lease: seconds(10),
                stall_after: seconds(20),
                poll: seconds(1),
                backoff_ms: 500,
            };
            (agents, Duration::from_secs(45 * 60), pace)
        }
    };

    let mut tell = Teller::new(verbose);
    let port = args.port.map_or_else(free_port, Ok)?;
    let options = WorldOptions {
        language: code.language(),
        fixtures: args
            .fixtures
            .unwrap_or_else(|| code.language().fixtures_dir()),
        listen: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        pace: Some(pace),
        worker,
    };
    if let Err(stop) = introduce(&tell, code.language(), &agents, cancel).await {
        return Err(report(&tell, None, stop).await.into());
    }

    let made = async {
        let world = WorldDir::create(world, &options).await?;
        Stage::open(world, patience, verbose, cancel.clone()).await
    };
    // Dropping what is half done stops the processes.
    let Some(made) = cancel.run_until_cancelled(made).await else {
        return Err(report(&tell, None, Stop::Interrupted).await.into());
    };
    let mut stage = made?;

    tell.paragraph(&format!(
        "Repositories, keys, the hub's database and all logs are in {}.",
        world.display()
    ))
    .map_err(into_error)?;

    let mut story = Story {
        stage: &mut stage,
        tell,
        agents,
        code,
        used: BTreeMap::new(),
    };
    let told = story.tell().await;
    tell = story.tell;
    match told {
        Ok(()) => {
            let end = format!("\nThe demo took {:.0} s.", tell.seconds());
            let more = if args.keep || args.dir.is_some() {
                // Perhaps it was started by cargo and is not in PATH.
                let mas = std::env::current_exe();
                let mas = mas.map_or_else(|_| "mas".into(), |p| p.display().to_string());
                format!(
                    "\nLook at the evidence:  {mas} evidence verify {0}/evidence.json --root \
                     {0}/keys/root.pub.json\nOpen the space again:  {mas} serve --config \
                     {0}/server.toml\nand ask it questions:  {mas} --profile \
                     {0}/profiles/{1}.toml status {CONTRACT}",
                    world.display(),
                    names::ADMIN
                )
            } else {
                " The directory is removed; keep it with --keep or --dir DIR.".into()
            };
            let told = tell.title(&(end + &more));
            told.map(|()| End::Done).map_err(|stop| Failure {
                why: into_error(stop),
                look: args.keep,
            })
        }
        Err(stop) => {
            let look = !matches!(stop, Stop::Interrupted);
            let why = report(&tell, Some(&mut stage), stop).await;
            for error in stage.stop_all().await {
                tracing::warn!("{error}");
            }
            Err(Failure { why, look })
        }
    }
}

fn into_error(stop: Stop) -> Error {
    match stop {
        Stop::Failed(e) => e,
        Stop::Waited { what, .. } => Error::new(format!("waited in vain for {what}")),
        Stop::Ended { name, how } => Error::new(format!("{name} ended with {how}")),
        Stop::Interrupted => Error::new("interrupted"),
    }
}

async fn introduce(
    tell: &Teller,
    language: Language,
    agents: &Agents,
    cancel: &CancellationToken,
) -> Told {
    tell.title("A breaking change travels through four services of four people\n")?;
    match language {
        Language::Python => tell.paragraph(
            "Service a belongs to alice and provides the contract \"inventory\". Services b \
             (bob), c (carol) and d (dave) consume it. Each has its own repository and its own \
             policy, signed by its owner, for what may be merged. Alice wants to rename the \
             field qty to quantity.",
        )?,
        Language::Go => {
            tell.paragraph(
                "Service a is a Kubernetes operator in Go. It belongs to alice and owns the \
                 custom resource Item, whose definition is the contract \"inventory\". Services \
                 b (bob), c (carol) and d (dave) are controllers that read items: b and d with \
                 the operator's Go types, c as JSON. Each has its own repository and its own \
                 policy, signed by its owner, for what may be merged. Alice wants to rename the \
                 field qty in the spec of an item to quantity.",
            )?;
            tell.paragraph(
                "Of operator and controllers there is only what the change touches, so no \
                 cluster is needed, and nothing is downloaded. If little has been built with Go \
                 on this machine so far, the first steps take longer: its standard library is \
                 built along with them.",
            )?;
        }
    }
    tell.paragraph(&describe_agents(agents))?;
    if matches!(agents, Agents::Claude { .. }) && std::io::stdout().is_terminal() {
        let seconds = SECOND_THOUGHTS.as_secs();
        tell.paragraph(&format!(
            "Press Ctrl-C within {seconds} seconds if you do not want that."
        ))?;
        let wait = tokio::time::sleep(SECOND_THOUGHTS);
        if cancel.run_until_cancelled(wait).await.is_none() {
            return Err(Stop::Interrupted);
        }
    }
    Ok(())
}

/// Says how things stand, and returns why the story ended early.
async fn report(tell: &Teller, stage: Option<&mut Stage>, stop: Stop) -> Error {
    let (what, on) = match stop {
        Stop::Interrupted => return Error::new("interrupted; all processes are stopped"),
        Stop::Waited { what, on } => (format!("waited in vain for {what}"), on),
        Stop::Ended { name, how } => (format!("{name} ended with {how}"), vec![name]),
        Stop::Failed(error) => (error.to_string(), Vec::new()),
    };
    if let Some(stage) = stage {
        let admin = Some(names::ADMIN);
        let status = stage
            .command(admin, vec!["status".into(), CONTRACT.into()])
            .await
            .unwrap_or_else(|e| e.to_string());
        eprintln!("\nWhere things stand:\n{}", crate::text::block(&status));
        eprintln!("{}", stage.tails(&on));
    }
    Error::new(format!(
        "the demo failed after {:.0} s: {what}",
        tell.seconds()
    ))
}
