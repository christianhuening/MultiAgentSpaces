use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use futures_util::stream::BoxStream;
use futures_util::StreamExt;
use tokio_util::sync::CancellationToken;

use crate::cli::env::credentials;
use crate::cli::{unenforced_limits, with_brief, EventMapper, ExitInfo, PlainTextMapper};
use crate::process::Job;
use crate::redact::Secrets;
use crate::stream::{channel, check_workspace};
use crate::{BillingPath, Brief, Caps, Harness, HarnessError, HarnessEvent, Mode};

type MockFn = dyn Fn(&Brief, &Path) -> Vec<HarnessEvent> + Send + Sync;

/// A harness without a model, for tests and the demo.
#[derive(Clone)]
pub struct MockHarness {
    action: Action,
    input_tokens: u64,
    output_tokens: u64,
}

#[derive(Clone)]
enum Action {
    Command {
        program: PathBuf,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    },
    Closure(Arc<MockFn>),
}

impl MockHarness {
    /// Runs a program in the workspace, with the rendered brief on standard input, which it need
    /// not read. Its stdout lines become `Progress`, its exit status decides between `Done` and
    /// `Failed`; a synthetic `Usage` precedes either.
    ///
    /// Like the child of a [`CliHarness`](crate::CliHarness), the program does not inherit
    /// `MAS_*` variables nor those that look like a provider's credentials or lead to the cluster
    /// that this process runs in. What it needs of them is given with [`Self::env`].
    pub fn command<A: Into<String>>(
        program: impl Into<PathBuf>,
        args: impl IntoIterator<Item = A>,
    ) -> Self {
        Self::with_action(Action::Command {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            env: BTreeMap::new(),
        })
    }

    /// Runs a closure in-process. Its events are passed on up to the first terminal one;
    /// if there is none, a `Done` is added. The closure blocks, so keep it short; it
    /// cannot be cancelled and no limits apply.
    pub fn from_fn(f: impl Fn(&Brief, &Path) -> Vec<HarnessEvent> + Send + Sync + 'static) -> Self {
        Self::with_action(Action::Closure(Arc::new(f)))
    }

    fn with_action(action: Action) -> Self {
        Self {
            action,
            input_tokens: 0,
            output_tokens: 0,
        }
    }

    /// Sets an environment variable for the command, whatever its name. No effect on a
    /// closure.
    #[must_use]
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        if let Action::Command { env, .. } = &mut self.action {
            env.insert(name.into(), value.into());
        }
        self
    }

    /// Sets the numbers reported by the synthetic `Usage` event (zero by default). No
    /// effect on a closure, which emits its own.
    #[must_use]
    pub fn usage(mut self, input_tokens: u64, output_tokens: u64) -> Self {
        self.input_tokens = input_tokens;
        self.output_tokens = output_tokens;
        self
    }
}

#[async_trait]
impl Harness for MockHarness {
    fn caps(&self) -> Caps {
        Caps {
            mode: Mode::Mock,
            provider: "mock".into(),
            model: None,
            billing_path: BillingPath::Mock,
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
        match &self.action {
            Action::Closure(f) => {
                let mut events = f(&brief, workspace);
                match events.iter().position(HarnessEvent::is_terminal) {
                    Some(at) => events.truncate(at + 1),
                    None => events.push(HarnessEvent::Done {
                        summary: String::new(),
                    }),
                }
                let events = events
                    .into_iter()
                    .map(|event| Secrets::default().scrub_event(event));
                Ok(futures_util::stream::iter(events).boxed())
            }
            Action::Command { program, args, env } => {
                let (emitter, stream) =
                    channel(cancel, brief.limits.max_wall_clock, Secrets::default());
                Job {
                    program: program.clone(),
                    args: args.clone(),
                    env: with_brief(env, &brief),
                    env_remove: credentials(),
                    stdin: Some(brief.render_prompt()),
                    workspace: workspace.to_owned(),
                    billing_path: BillingPath::Mock,
                    secrets: Secrets::default(),
                    preface: unenforced_limits(&brief.limits, false, false),
                }
                .start(
                    Box::new(MockMapper {
                        plain: PlainTextMapper::default(),
                        usage: HarnessEvent::Usage {
                            input_tokens: self.input_tokens,
                            output_tokens: self.output_tokens,
                            cost_usd: None,
                            billing_path: BillingPath::Mock,
                        },
                    }),
                    emitter,
                )?;
                Ok(stream)
            }
        }
    }
}

struct MockMapper {
    plain: PlainTextMapper,
    usage: HarnessEvent,
}

impl EventMapper for MockMapper {
    fn line(&mut self, line: &str) -> Vec<HarnessEvent> {
        self.plain.line(line)
    }

    fn finish(&mut self, exit: &ExitInfo) -> Vec<HarnessEvent> {
        let mut events = vec![self.usage.clone()];
        events.extend(self.plain.finish(exit));
        events
    }
}
