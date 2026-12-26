//! Who does the work of the honest agents.

use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::history::{Stop, Told};
use super::stage::args;
use super::tell::Teller;

/// What a worker is started with for an agent that begins and never gets anywhere: `program` with
/// the argument 600. The shell leaves its process id in `file` and becomes the agent, so that the
/// demo can see to it that the agent goes down together with the worker.
pub(super) fn asleep(file: &Path, program: &Path) -> Vec<OsString> {
    let mut run = args(["--", "sh", "-c", "echo $$ > \"$0\"; exec \"$1\" 600"]);
    run.push(file.into());
    run.push(program.into());
    run
}

/// The process id that such an agent has left, once it runs.
pub(super) fn pid_in(file: &Path) -> Option<u32> {
    let pid = std::fs::read_to_string(file).ok()?;
    pid.trim().parse().ok()
}

/// Time to think again before a subscription is used.
const SECOND_THOUGHTS: Duration = Duration::from_secs(5);

/// Limits for one task of the Claude CLI in a demo. Its tasks are small.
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

/// What a story has to add about its agents.
pub(super) struct Notes {
    /// If they are scripts.
    pub(super) scripted: &'static str,
    /// If they are the Claude CLI.
    pub(super) claude: &'static str,
}

impl Agents {
    /// Arguments of a worker with such an agent. The scripts are for tasks of the role that their
    /// option names.
    pub(super) fn worker(&self, scripts: &[(&str, &Path)]) -> Vec<OsString> {
        let mut run = args(["worker", "--until-stdin-closes", "--harness"]);
        match self {
            Agents::Scripted => {
                run.push("command".into());
                for (role, script) in scripts {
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

    fn describe(&self, notes: &Notes) -> String {
        match self {
            Agents::Scripted => format!(
                "The agents that write the code are SCRIPTED: shell scripts that make a prepared \
                 change. No model is involved and nothing is paid for. {}",
                notes.scripted
            ),
            Agents::Claude { program, .. } => format!(
                "The honest agents are your own Claude CLI ({}), logged in as you are. They \
                 CONSUME YOUR SUBSCRIPTION: about five tasks, more if a patch is rejected, each \
                 with at most {MAX_TURNS} turns and {} minutes. {}",
                program.display(),
                MAX_WALL_CLOCK.as_secs() / 60,
                notes.claude
            ),
        }
    }

    /// Says who they are, and leaves some time to think again if that costs something.
    pub(super) async fn introduce(
        &self,
        tell: &Teller,
        notes: &Notes,
        cancel: &CancellationToken,
    ) -> Told {
        tell.paragraph(&self.describe(notes))?;
        if matches!(self, Agents::Claude { .. }) && std::io::stdout().is_terminal() {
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
}
