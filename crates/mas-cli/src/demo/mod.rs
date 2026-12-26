//! `mas demo`: stories that are played by a process for every actor. [`tickets`] is the general way
//! of working, [`contract`] the reference scenario of the specification's section 6.

mod agents;
mod code;
mod contract;
mod group;
mod history;
mod merged;
mod stage;
mod tell;
mod tickets;

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::time::Duration;

use mas_demo::{names, Language};
use tokio_util::sync::CancellationToken;

use crate::actors::WorkDir;
use crate::cli::args::{Demo, DemoHarness, DemoStory};
use crate::cli::End;
use crate::profile::WorkerTuning;
use crate::world::Pace;
use crate::{process, Error, Result, Span};
use agents::{Agents, MAX_TURNS, MAX_WALL_CLOCK};
use code::Toolchain;
use history::{Stop, Told};
use stage::Stage;
use tell::Teller;

/// Why there is no happy end.
struct Failure {
    why: Error,
    /// Whether the world may help to find out more.
    look: bool,
}

/// What a story is played with.
struct Setting {
    /// Where everything goes. Must be missing or empty.
    dir: PathBuf,
    code: Toolchain,
    /// The directory with the services and the scripted agents.
    fixtures: PathBuf,
    agents: Agents,
    /// Further settings for all workers.
    worker: WorkerTuning,
    pace: Pace,
    /// For one step of the story, not for a request of the actors.
    patience: Duration,
    /// Address of the hub.
    listen: SocketAddr,
    verbose: bool,
    cancel: CancellationToken,
}

impl Setting {
    async fn new(
        args: &Demo,
        code: Toolchain,
        dir: &Path,
        verbose: bool,
        cancel: &CancellationToken,
    ) -> Result<Self> {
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
                let patience = match code.language() {
                    Language::Python => Duration::from_secs(60),
                    // Much of the standard library may have to be built, on one slow processor.
                    Language::Go => Duration::from_secs(5 * 60),
                };
                (Agents::Scripted, patience, pace)
            }
            DemoHarness::Claude => {
                let program = args.claude_bin.clone().unwrap_or_else(|| "claude".into());
                check_claude(&program).await?;
                worker.max_turns = Some(MAX_TURNS);
                worker.max_wall_clock = Some(Span(MAX_WALL_CLOCK));
                let agents = Agents::Claude {
                    program,
                    model: args.model.clone(),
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
        let port = args.port.map_or_else(free_port, Ok)?;
        let usual = || match args.story {
            DemoStory::Tickets => code.language().tickets_dir(),
            DemoStory::Contract => code.language().fixtures_dir(),
        };
        Ok(Setting {
            dir: dir.to_owned(),
            fixtures: args.fixtures.clone().unwrap_or_else(usual),
            code,
            agents,
            worker,
            pace,
            patience,
            listen: SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            verbose,
            cancel: cancel.clone(),
        })
    }

    /// Does something that takes a while. If the user does not want to wait for it, what is half
    /// done is dropped, and that stops the processes it has started.
    async fn unless_cancelled<T>(&self, work: impl Future<Output = Result<T>>) -> Told<T> {
        match self.cancel.run_until_cancelled(work).await {
            Some(done) => Ok(done?),
            None => Err(Stop::Interrupted),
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

/// Fails if an option would have no effect: somebody expects one.
fn check(args: &Demo) -> Result<()> {
    if args.harness != DemoHarness::Claude {
        for (option, is_there) in [
            ("--claude-bin", args.claude_bin.is_some()),
            ("--model", args.model.is_some()),
        ] {
            if is_there {
                return Err(Error::new(format!(
                    "{option} is for --harness claude. Without that the agents are scripts, and no \
                     model is involved"
                )));
            }
        }
    }
    Ok(())
}

/// Runs the demo. Fails if anything in the story does not come true.
pub async fn run(args: Demo, verbose: bool) -> Result<End> {
    check(&args)?;
    let cancel = crate::stop_token(false)?;
    // For everything temporary, so that it is found after a crash. The world is in there as
    // well unless it was given a place.
    let scratch = WorkDir::open(None)?;
    let _ = tempfile::env::override_temp_dir(scratch.path());
    let code = Toolchain::find(args.language.into(), scratch.path()).await?;
    let world = args.dir.clone().unwrap_or(scratch.path().join("world"));

    // When this returns, every process has ended or was killed.
    let ended = play(&args, code, &world, verbose, &cancel).await;
    let keep = args.dir.is_none()
        && match &ended {
            Ok(_) => args.keep,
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
    args: &Demo,
    code: Toolchain,
    dir: &Path,
    verbose: bool,
    cancel: &CancellationToken,
) -> std::result::Result<End, Failure> {
    let setting = Setting::new(args, code, dir, verbose, cancel).await;
    let setting = setting.map_err(|why| Failure { why, look: false })?;
    let mut tell = Teller::new(verbose);
    let mut stage = None;
    let told = match args.story {
        DemoStory::Tickets => tickets::play(&setting, &mut tell, &mut stage).await,
        DemoStory::Contract => contract::play(&setting, &mut tell, &mut stage).await,
    };
    match told {
        Ok(what_to_try) => {
            let end = format!("\nThe demo took {:.0} s.", tell.seconds());
            let more = if args.keep || args.dir.is_some() {
                format!("\n{what_to_try}")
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
            // Nothing has happened yet.
            let Some(mut stage) = stage else {
                let why = match stop {
                    Stop::Failed(why) => why,
                    stop => report(&tell, None, stop).await,
                };
                return Err(Failure { why, look: false });
            };
            let look = !matches!(stop, Stop::Interrupted);
            let why = report(&tell, Some(&mut stage), stop).await;
            for error in stage.stop_all().await {
                tracing::warn!("{error}");
            }
            Err(Failure { why, look })
        }
    }
}

/// How to start this program. Perhaps it was started by cargo and is not in PATH.
fn this_program() -> String {
    let mas = std::env::current_exe();
    mas.map_or_else(|_| "mas".into(), |p| p.display().to_string())
}

fn into_error(stop: Stop) -> Error {
    match stop {
        Stop::Failed(e) => e,
        Stop::Waited { what, .. } => Error::new(format!("waited in vain for {what}")),
        Stop::Ended { name, how } => Error::new(format!("{name} ended with {how}")),
        Stop::Interrupted => Error::new("interrupted"),
    }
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
            .command(admin, vec!["status".into()])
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
