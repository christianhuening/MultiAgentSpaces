mod claude;
pub(crate) mod env;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use futures_util::stream::BoxStream;
use tokio_util::sync::CancellationToken;

pub use claude::ClaudeMapper;

use crate::error::clip;
use crate::process::Job;
use crate::redact::Secrets;
use crate::run_mark::hide_own_process;
use crate::stream::{channel, check_workspace};
use crate::{BillingPath, Brief, Caps, Harness, HarnessError, HarnessEvent, Limits, Mode};

/// Argument that is replaced by the rendered brief.
pub const PROMPT_PLACEHOLDER: &str = "{prompt}";

/// Linux rejects a single argument of 128 KiB or more.
const MAX_PROMPT_ARG: usize = 128 * 1024 - 1;

const MAX_PROGRESS: usize = 4000;

/// Who pays for a [`CliHarness`] run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliBilling {
    /// The CLI's own subscription login. Removed from the child's environment are known
    /// credential, endpoint and provider-selection variables, any other variable named
    /// like a provider credential (such as `*_API_KEY` or `*_AUTH_TOKEN`; see
    /// [`CliHarness::env_keep`]) and the space's own `MAS_*` variables, and so are those by
    /// which programs in a pod find its cluster (`KUBERNETES_SERVICE_HOST` and `_PORT`). A
    /// credential under an unusual name has to be named with [`CliHarness::env_remove`].
    Seat,
    /// An API key that the CLI itself reads from its inherited environment.
    ApiKey {
        /// Name of that variable; it must be set and not empty. Its value is read only to
        /// mask it in events. Everything else that [`CliBilling::Seat`] removes is removed
        /// here too, except for `ANTHROPIC_BASE_URL` and `ANTHROPIC_CUSTOM_HEADERS`, and
        /// so is the subscription token `CLAUDE_CODE_OAUTH_TOKEN`.
        key_env: String,
    },
}

impl CliBilling {
    /// The billing path stamped on usage.
    pub fn path(&self) -> BillingPath {
        match self {
            Self::Seat => BillingPath::Subscription,
            Self::ApiKey { .. } => BillingPath::Api,
        }
    }
}

/// How to call an agent CLI in headless mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandTemplate {
    /// The program; looked up in `PATH` unless it is a path. Use an absolute path rather
    /// than a relative one, as the child starts in the workspace.
    pub program: PathBuf,
    /// Arguments. An argument equal to [`PROMPT_PLACEHOLDER`] is replaced by the prompt;
    /// without one, the prompt is written to the child's stdin.
    pub args: Vec<String>,
    /// Flag that takes the most turns, if the CLI has one.
    pub max_turns_flag: Option<String>,
    /// Flag that takes the budget in US dollars, if the CLI has one.
    pub max_budget_usd_flag: Option<String>,
}

/// What is known about a CLI process that has exited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitInfo {
    /// Whether the exit status was zero.
    pub success: bool,
    /// The exit status in words.
    pub status: String,
    /// The end of stderr, with credentials masked.
    pub stderr_tail: String,
}

/// Turns the output of one CLI run into events.
///
/// The harness overwrites `billing_path` of every `Usage` event with the pinned one, and
/// masks credentials in the text of all events.
pub trait EventMapper: Send {
    /// Handles one line of stdout. Must tolerate any input. Returning a terminal event
    /// ends the run and kills the CLI.
    fn line(&mut self, line: &str) -> Vec<HarnessEvent>;

    /// Handles the end of the process. Should end with a terminal event.
    fn finish(&mut self, exit: &ExitInfo) -> Vec<HarnessEvent>;

    /// Called instead of [`Self::finish`] when the run was cancelled or timed out, to
    /// report usage not reported so far. Terminal events are ignored.
    fn interrupted(&mut self) -> Vec<HarnessEvent> {
        Vec::new()
    }

    /// Whether the model has worked, or may have, according to the lines so far. If not, a
    /// failure at the end is reported as [`HarnessEvent::Unavailable`]. For a CLI whose
    /// output does not tell, the answer is the default: yes.
    fn model_worked(&self) -> bool {
        true
    }
}

/// Makes a fresh mapper for each run.
pub type MapperFactory = Arc<dyn Fn() -> Box<dyn EventMapper> + Send + Sync>;

/// Drives an agent CLI as a child process.
///
/// It never reads the CLI's credentials or login state; it only starts the program the
/// owner has set up and reads what it prints.
#[derive(Clone)]
pub struct CliHarness {
    /// How to call the CLI. May be changed freely before a run.
    pub command: CommandTemplate,
    provider: String,
    model: Option<String>,
    billing: CliBilling,
    mapper: MapperFactory,
    env: BTreeMap<String, String>,
    env_remove: Vec<String>,
    env_keep: Vec<String>,
    /// Whether the CLI reads the prompt from stdin if it is not among the arguments.
    reads_stdin: bool,
}

impl CliHarness {
    /// Any CLI, with its own event mapper.
    pub fn new(
        provider: impl Into<String>,
        command: CommandTemplate,
        billing: CliBilling,
        mapper: MapperFactory,
    ) -> Self {
        Self {
            command,
            provider: provider.into(),
            model: None,
            billing,
            mapper,
            env: BTreeMap::new(),
            env_remove: Vec::new(),
            env_keep: Vec::new(),
            reads_stdin: false,
        }
    }

    /// Claude Code: `claude -p <prompt> --output-format stream-json --verbose
    /// --setting-sources user`. A prompt that is too long for an argument, as the documents of a
    /// ticket can make it, goes through stdin.
    ///
    /// The last option keeps the CLI from loading the settings, hooks and MCP servers of
    /// the repository. Those come from everybody who can write to it, take effect without
    /// a question in headless mode, and can send the run to another endpoint and
    /// credential. For a trusted repository, append `--setting-sources user,project` with
    /// [`Self::args`]; the last one counts.
    ///
    /// Without further arguments the CLI denies what its permission mode would ask for;
    /// pass e.g. `--permission-mode acceptEdits` and `--allowedTools …` with [`Self::args`].
    pub fn claude(program: impl Into<PathBuf>, billing: CliBilling) -> Self {
        let path = billing.path();
        let bearer = matches!(&billing, CliBilling::ApiKey { key_env }
            if key_env == "ANTHROPIC_AUTH_TOKEN");
        let harness = Self::new(
            "anthropic",
            CommandTemplate {
                program: program.into(),
                // The prompt directly follows -p, since options such as --allowedTools
                // would swallow a positional argument after them.
                args: [
                    "-p",
                    PROMPT_PLACEHOLDER,
                    "--output-format",
                    "stream-json",
                    "--verbose",
                    "--setting-sources",
                    "user",
                ]
                .map(String::from)
                .to_vec(),
                max_turns_flag: Some("--max-turns".into()),
                max_budget_usd_flag: Some("--max-budget-usd".into()),
            },
            billing,
            Arc::new(move || {
                let mapper = ClaudeMapper::new(path);
                Box::new(if bearer {
                    mapper.key_source_unreported()
                } else {
                    mapper
                })
            }),
        );
        Self {
            reads_stdin: true,
            ..harness
        }
    }

    /// Appends arguments to the command.
    #[must_use]
    pub fn args<A: Into<String>>(mut self, args: impl IntoIterator<Item = A>) -> Self {
        self.command.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Selects a model by appending `--model <model>`, and records it in [`Caps`].
    #[must_use]
    pub fn model(mut self, model: impl Into<String>) -> Self {
        let model = model.into();
        self.command.args.extend(["--model".into(), model.clone()]);
        self.model = Some(model);
        self
    }

    /// Always sends the prompt through stdin, for prompts too long for an argument or not meant
    /// to be visible in the process list.
    #[must_use]
    pub fn prompt_on_stdin(mut self) -> Self {
        self.command.args.retain(|arg| arg != PROMPT_PLACEHOLDER);
        self
    }

    /// Sets a variable for the child. Variables that are removed from its environment make
    /// [`Harness::run`] fail; see [`CliBilling`] and [`Self::env_keep`].
    #[must_use]
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(name.into(), value.into());
        self
    }

    /// Removes a further variable from the child's environment.
    #[must_use]
    pub fn env_remove(mut self, name: impl Into<String>) -> Self {
        self.env_remove.push(name.into());
        self
    }

    /// Lets the child have a variable that is removed only because of the form of its
    /// name, for example a key that the repository's tests need, or because it leads to the
    /// cluster that this process runs in. Variables known to change
    /// the billing path make [`Harness::run`] fail.
    #[must_use]
    pub fn env_keep(mut self, name: impl Into<String>) -> Self {
        self.env_keep.push(name.into());
        self
    }
}

#[async_trait]
impl Harness for CliHarness {
    fn caps(&self) -> Caps {
        Caps {
            mode: match self.billing {
                CliBilling::Seat => Mode::Seat,
                CliBilling::ApiKey { .. } => Mode::Api,
            },
            provider: self.provider.clone(),
            model: self.model.clone(),
            billing_path: self.billing.path(),
            runs_programs: true,
        }
    }

    async fn run(
        &self,
        brief: Brief,
        workspace: &Path,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, HarnessEvent>, HarnessError> {
        check_workspace(workspace)?;
        let mut secrets = Secrets::default();
        if let CliBilling::ApiKey { key_env } = &self.billing {
            let key = std::env::var_os(key_env).filter(|value| !value.is_empty());
            let key = key.ok_or_else(|| HarnessError::MissingCredential {
                var: key_env.clone(),
            })?;
            secrets = Secrets::new(&key.to_string_lossy());
        }
        if let Some(name) = self
            .env_keep
            .iter()
            .find(|name| env::is_pinned(name, &self.billing))
        {
            return Err(HarnessError::Config(format!(
                "{name} must not be kept for the child: it would change the billing path"
            )));
        }
        if let Some(name) = self
            .env
            .keys()
            .find(|name| env::is_stripped(name, &self.billing, &self.env_keep))
        {
            return Err(HarnessError::Config(format!(
                "{name} must not be set for the child: it may change the billing path or \
                 expose a credential of the space"
            )));
        }
        // That somebody has listed them for the tests is enough for those that only look like
        // credentials.
        let refused =
            |name: &&String| env::is_pinned(name, &self.billing) || env::is_space_variable(name);
        if let Some(name) = brief.env.keys().find(refused) {
            return Err(HarnessError::Config(format!(
                "the brief must not set {name}: it may change the billing path or expose a \
                 credential of the space"
            )));
        }
        let mut env_remove = env::to_strip(&self.billing, &self.env_keep);
        env_remove.extend(self.env_remove.iter().map(Into::into));

        let prompt = brief.render_prompt();
        let mut args = self.command.args.clone();
        if self.reads_stdin && prompt.len() > MAX_PROMPT_ARG {
            args.retain(|arg| arg != PROMPT_PLACEHOLDER);
        }
        let mut stdin = Some(prompt.clone());
        for arg in args.iter_mut().filter(|arg| *arg == PROMPT_PLACEHOLDER) {
            if prompt.len() > MAX_PROMPT_ARG {
                return Err(HarnessError::Config(format!(
                    "a prompt of {} bytes is too long for an argument; send it on stdin",
                    prompt.len()
                )));
            }
            arg.clone_from(&prompt);
            stdin = None;
        }
        let limits = &brief.limits;
        if let (Some(flag), Some(turns)) = (&self.command.max_turns_flag, limits.max_turns) {
            args.extend([flag.clone(), turns.to_string()]);
        }
        if let (Some(flag), Some(budget)) =
            (&self.command.max_budget_usd_flag, limits.max_budget_usd)
        {
            args.extend([flag.clone(), budget.to_string()]);
        }

        let (emitter, stream) = channel(cancel, limits.max_wall_clock, secrets.clone());
        hide_own_process();
        Job {
            program: self.command.program.clone(),
            args,
            env: with_brief(&self.env, &brief),
            env_remove,
            stdin,
            workspace: workspace.to_owned(),
            billing_path: self.billing.path(),
            secrets,
            preface: unenforced_limits(
                limits,
                self.command.max_turns_flag.is_some(),
                self.command.max_budget_usd_flag.is_some(),
            ),
        }
        .start((self.mapper)(), emitter)?;
        Ok(stream)
    }
}

/// The variables a harness was configured with, and on top of them those of a brief.
pub(crate) fn with_brief(
    env: &BTreeMap<String, String>,
    brief: &Brief,
) -> BTreeMap<String, String> {
    let mut env = env.clone();
    env.extend(brief.env.clone());
    env
}

/// Says which limits of a brief a harness will not enforce.
pub(crate) fn unenforced_limits(limits: &Limits, turns: bool, budget: bool) -> Vec<HarnessEvent> {
    let mut names = Vec::new();
    if limits.max_turns.is_some() && !turns {
        names.push("max_turns");
    }
    if limits.max_budget_usd.is_some() && !budget {
        names.push("max_budget_usd");
    }
    if names.is_empty() {
        return Vec::new();
    }
    vec![HarnessEvent::progress(format!(
        "warning: this harness cannot enforce {}",
        names.join(" and ")
    ))]
}

/// Mapper for a CLI that prints plain text: lines become `Progress`, the exit status
/// decides the outcome, and the last line is the summary, as nothing tells where the last message
/// begins. An answer of several lines has to be left in a file. It reports no usage.
#[derive(Debug, Default)]
pub struct PlainTextMapper {
    last_line: String,
}

impl EventMapper for PlainTextMapper {
    fn line(&mut self, line: &str) -> Vec<HarnessEvent> {
        if line.trim().is_empty() {
            return Vec::new();
        }
        self.last_line = clip(line, MAX_PROGRESS);
        vec![HarnessEvent::progress(self.last_line.clone())]
    }

    fn finish(&mut self, exit: &ExitInfo) -> Vec<HarnessEvent> {
        vec![if exit.success {
            HarnessEvent::Done {
                summary: std::mem::take(&mut self.last_line),
            }
        } else {
            HarnessEvent::failed(describe_exit(exit))
        }]
    }
}

fn describe_exit(exit: &ExitInfo) -> String {
    if exit.stderr_tail.is_empty() {
        exit.status.clone()
    } else {
        format!("{}: {}", exit.status, exit.stderr_tail)
    }
}
