//! From command-line options to a [`Harness`].

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use mas_harness::{
    ApiConfig, ApiHarness, CliBilling, CliHarness, CommandAccess, Harness, HarnessEvent,
    MockHarness,
};
use mas_trust::TaskRole;
use mas_worker::test_env;

use crate::{Error, Result};

/// Where the API harness sends its requests unless told otherwise.
pub const DEFAULT_API_URL: &str = "https://api.anthropic.com";

/// Arguments for the Claude CLI unless others are given: it may look at the run directory,
/// which holds the provider's code beside the checkout, edit files without asking, since
/// nobody is there to answer, and run what tests take: Python, or for Go the program that the
/// worker has left in the run directory, the go command, which also changes go.mod, and gofmt.
/// Everything else its permission mode would ask for is denied.
///
/// This keeps an agent to its task and does not confine it: Python, `go run` and tests in Go
/// start any program with the rights of whoever runs the worker, and `go get` uses the network.
pub const DEFAULT_CLAUDE_ARGS: [&str; 6] = [
    "--add-dir",
    "..",
    "--permission-mode",
    "acceptEdits",
    "--allowedTools",
    "Bash(python3:*),Bash(../check/run:*),Bash(go:*),Bash(gofmt:*)",
];

/// Every task would fail that sets a budget for the API harness.
pub(crate) const API_BUDGET: &str =
    "max_budget_usd works with --harness claude only, as mas does not know the prices of the API. \
     Take it out of the table [worker] of the profile and set max_turns instead";

/// A program with its arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCommand {
    /// The program. A bare name is looked up in `PATH`.
    pub program: PathBuf,
    /// Its arguments.
    pub args: Vec<String>,
}

/// Which agent a worker drives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessSpec {
    /// A program that is no model, for tests and demonstrations. It runs in the checkout,
    /// with [`test_env`] set.
    Command {
        /// For tasks of any role without a program of its own.
        default: Option<AgentCommand>,
        /// For tasks of particular roles.
        by_role: BTreeMap<TaskRole, AgentCommand>,
    },
    /// The person's own Claude CLI, logged in with a subscription.
    Claude {
        /// The program.
        program: PathBuf,
        /// Passed as `--model`, if given.
        model: Option<String>,
        /// Further arguments, usually [`DEFAULT_CLAUDE_ARGS`].
        args: Vec<String>,
    },
    /// Requests to the Messages API.
    Api {
        /// Model id.
        model: String,
        /// Base URL.
        base_url: String,
        /// Name of the environment variable that holds the key.
        key_env: String,
        /// `max_tokens` of each request.
        max_tokens: u32,
        /// Whether the model may run commands, with all rights of the current user.
        allow_commands: bool,
    },
}

/// Harnesses ready for a worker.
pub(super) struct Built {
    pub(super) default: Arc<dyn Harness>,
    pub(super) by_role: BTreeMap<TaskRole, Arc<dyn Harness>>,
    /// For the log.
    pub(super) name: &'static str,
}

fn scripted(command: &AgentCommand, role: TaskRole) -> Arc<dyn Harness> {
    let harness = MockHarness::command(&command.program, command.args.iter().cloned());
    let with = |h: MockHarness, (name, value): (&str, &str)| h.env(name, value);
    Arc::new(test_env(role).into_iter().fold(harness, with))
}

impl HarnessSpec {
    /// Values besides the profile's that must not get into a patch. The worker finds the
    /// variables of its environment that are named like credentials by itself; this one may
    /// have any name.
    pub(super) fn secrets(&self) -> Vec<String> {
        match self {
            HarnessSpec::Api { key_env, .. } => std::env::var(key_env).into_iter().collect(),
            HarnessSpec::Command { .. } | HarnessSpec::Claude { .. } => Vec::new(),
        }
    }

    /// Fails if a budget cannot be kept to, `max_budget_usd` of the profile.
    pub(super) fn check_budget(&self, budget: Option<f64>) -> Result<()> {
        match (self, budget) {
            (HarnessSpec::Api { .. }, Some(_)) => Err(Error::new(API_BUDGET)),
            _ => Ok(()),
        }
    }

    pub(super) fn build(&self) -> Result<Built> {
        let mut by_role = BTreeMap::new();
        let (default, name): (Arc<dyn Harness>, _) = match self {
            HarnessSpec::Command {
                default,
                by_role: programs,
            } => {
                if default.is_none() && programs.is_empty() {
                    return Err(Error::new("no program was given for the agent"));
                }
                for role in TaskRole::ALL {
                    if let Some(command) = programs.get(&role).or(default.as_ref()) {
                        by_role.insert(role, scripted(command, role));
                    }
                }
                let none = MockHarness::from_fn(|_, _| {
                    vec![HarnessEvent::Unavailable {
                        error: "no program was given for tasks of this role".into(),
                    }]
                });
                (Arc::new(none), "scripted agent, no model")
            }
            HarnessSpec::Claude {
                program,
                model,
                args,
            } => {
                let mut harness = CliHarness::claude(program, CliBilling::Seat).args(args.clone());
                if let Some(model) = model {
                    harness = harness.model(model);
                }
                for role in TaskRole::ALL {
                    let harness = test_env(role)
                        .into_iter()
                        .fold(harness.clone(), |h, (name, value)| {
                            h.env(name, value).env_keep(name)
                        });
                    by_role.insert(role, Arc::new(harness));
                }
                (Arc::new(harness), "Claude CLI on the person's subscription")
            }
            HarnessSpec::Api {
                model,
                base_url,
                key_env,
                max_tokens,
                allow_commands,
            } => {
                if std::env::var(key_env).map_or(true, |key| key.trim().is_empty()) {
                    // Found out now rather than with a claimed task in hand.
                    return Err(Error::new(format!(
                        "the environment variable {key_env}, which should hold the API key, is \
                         not set"
                    )));
                }
                let mut config = ApiConfig::new(model, base_url, *max_tokens, key_env);
                // What the brief of a consumer's task points to.
                config.readable = vec![test_env(TaskRole::Adapt)[0].1.to_owned()];
                if *allow_commands {
                    config.commands = CommandAccess::Unconfined;
                }
                let harness = ApiHarness::new(config)?;
                for role in TaskRole::ALL {
                    let harness = test_env(role)
                        .into_iter()
                        .fold(harness.clone(), |h, (name, value)| h.env(name, value));
                    by_role.insert(role, Arc::new(harness));
                }
                (Arc::new(harness), "Messages API on the person's key")
            }
        };
        Ok(Built {
            default,
            by_role,
            name,
        })
    }
}
