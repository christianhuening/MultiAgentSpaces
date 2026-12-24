//! `mas demo`: the reference scenario of the specification's section 6, with a process for
//! every actor.

mod history;
mod stage;
mod story;
mod tell;

use std::io::IsTerminal;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::time::Duration;

use mas_demo::{names, CONTRACT};
use tempfile::TempDir;

use crate::cli::args::{Demo, DemoHarness};
use crate::cli::End;
use crate::profile::WorkerTuning;
use crate::world::{Pace, WorldDir, WorldOptions};
use crate::{process, Error, Result, Span};
use history::{Stop, Told};
use stage::Stage;
use story::{describe_agents, Agents, Story, MAX_TURNS, MAX_WALL_CLOCK};
use tell::Teller;

/// Time to think again before a subscription is used.
const SECOND_THOUGHTS: Duration = Duration::from_secs(5);

/// Where the world is.
enum Place {
    Given(PathBuf),
    Temporary(TempDir),
}

impl Place {
    fn choose(dir: Option<PathBuf>) -> Result<Self> {
        if let Some(dir) = dir {
            return Ok(Place::Given(dir));
        }
        let made = tempfile::Builder::new().prefix("mas-demo-").tempdir();
        let made = made.map_err(Error::io(&std::env::temp_dir()))?;
        Ok(Place::Temporary(made))
    }

    fn world(&self) -> PathBuf {
        match self {
            Place::Given(dir) => dir.clone(),
            Place::Temporary(dir) => dir.path().join("world"),
        }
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

/// Fails unless the programs are there that the demo runs whatever its agents are.
async fn check_programs() -> Result<()> {
    for program in ["git", "python3"] {
        let command = process::command(Path::new(program), ["--version"]);
        let started = process::run(program, command, Duration::from_secs(30)).await;
        started.map_err(|e| Error::new(format!("the demo needs {program}, but {e}")))?;
    }
    Ok(())
}

/// Runs the demo. Fails if anything in the story does not come true.
pub async fn run(args: Demo, verbose: bool) -> Result<End> {
    let cancel = crate::stop_token(false)?;
    check_programs().await?;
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
            (Agents::Scripted, Duration::from_secs(60), pace)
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
    let place = Place::choose(args.dir)?;
    let port = args.port.map_or_else(free_port, Ok)?;
    let options = WorldOptions {
        fixtures: args.fixtures.unwrap_or_else(mas_demo::repo_fixtures_dir),
        listen: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        pace: Some(pace),
        worker,
    };
    let told = introduce(&tell, &agents, &cancel).await;
    if let Err(stop) = told {
        return report(&tell, None, stop).await;
    }

    let made = async {
        let world = WorldDir::create(&place.world(), &options).await?;
        Stage::open(world, patience, verbose, cancel.clone()).await
    };
    // Dropping what is half done stops the processes.
    let Some(made) = cancel.run_until_cancelled(made).await else {
        return report(&tell, None, Stop::Interrupted).await;
    };
    let mut stage = made?;

    let world = place.world();
    tell.paragraph(&format!(
        "Repositories, keys, the hub's database and all logs are in {}.",
        world.display()
    ))
    .map_err(into_error)?;

    let mut story = Story {
        stage: &mut stage,
        tell,
        agents,
    };
    let told = story.tell().await;
    tell = story.tell;
    match told {
        Ok(()) => {
            let end = format!("\nThe demo took {:.0} s.", tell.seconds());
            let keep = match place {
                Place::Temporary(dir) if args.keep => {
                    let _ = dir.keep();
                    true
                }
                Place::Temporary(_) => false,
                Place::Given(_) => true,
            };
            let more = if keep {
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
            tell.title(&(end + &more)).map_err(into_error)?;
            Ok(End::Done)
        }
        Err(stop) => {
            let failed = !matches!(stop, Stop::Interrupted);
            let end = report(&tell, Some(&mut stage), stop).await;
            for error in stage.stop_all().await {
                tracing::warn!("{error}");
            }
            if let (true, Place::Temporary(dir)) = (failed, place) {
                let _ = dir.keep();
                eprintln!("Everything is still in {}.", world.display());
            }
            end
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
    agents: &Agents,
    cancel: &tokio_util::sync::CancellationToken,
) -> Told {
    tell.title("A breaking change travels through four services of four people\n")?;
    tell.paragraph(
        "Service a belongs to alice and provides the contract \"inventory\". Services b (bob), c \
         (carol) and d (dave) consume it. Each has its own repository and its own policy, signed \
         by its owner, for what may be merged. Alice wants to rename the field qty to quantity.",
    )?;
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

/// Says why the story ended early.
async fn report(tell: &Teller, stage: Option<&mut Stage>, stop: Stop) -> Result<End> {
    let (what, on) = match stop {
        Stop::Interrupted => return Err(Error::new("interrupted; all processes are stopped")),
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
    Err(Error::new(format!(
        "the demo failed after {:.0} s: {what}",
        tell.seconds()
    )))
}
