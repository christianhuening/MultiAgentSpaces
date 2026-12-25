//! Running tests once, outside of a runner.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mas_go::Mode;
use mas_trust::OnOff;
use mas_vocab::{block, TestFiles};
use tempfile::TempDir;

use crate::adapter::{end_of, AdapterError, Outcome, Problem, Run, Sandbox, Target, FAILED_IMPORT};
use crate::process::Captured;
use crate::runner::{interpreter, GO, PYTHON};

/// Most bytes kept of what the tests print.
const LOG_LIMIT: usize = 16 * 1024 * 1024;
/// Lines of it that an error ends with.
const LAST_LINES: usize = 20;

/// Settings of a [`Trial`]; see those of the same names in [`crate::RunnerConfig`].
#[derive(Debug, Clone)]
pub struct TrialConfig {
    /// Python interpreter.
    pub python: PathBuf,
    /// The go command.
    pub go: PathBuf,
    /// Variables for downloading modules.
    pub go_env: BTreeMap<String, String>,
    /// Variables for the tests.
    pub test_env: BTreeMap<String, String>,
    /// `PATH` given to the tests.
    pub test_path: OsString,
    /// Wall-clock limit of the tests, and once more for downloading what they need. For Go it
    /// has to be enough to build everything for the first time.
    pub limit: Duration,
}

/// What a runner has unless told otherwise, but with the `PATH` of this process.
impl Default for TrialConfig {
    fn default() -> Self {
        TrialConfig {
            python: PYTHON.into(),
            go: GO.into(),
            go_env: BTreeMap::new(),
            test_env: BTreeMap::new(),
            test_path: std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
            limit: Duration::from_secs(600),
        }
    }
}

/// Runs tests once like a [`crate::Runner`] does, with the same adapters and the same
/// environment, but without a space or a signature: for whoever wants to know beforehand what a
/// runner will see.
#[derive(Debug)]
pub struct Trial {
    sandbox: Sandbox,
    /// Has the adapters and what the tests' programs are built to.
    _work_dir: TempDir,
}

/// What the tests did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tried {
    /// All tests, sorted. In Go [`mas_go::COMPILES`] is always one of them; if it failed, there
    /// are packages that do not compile, whose tests have failed as well.
    pub tests: Vec<String>,
    /// Those that failed.
    pub failed: Vec<String>,
    /// Those that were skipped.
    pub skipped: Vec<String>,
    /// What was printed meanwhile.
    pub log: String,
}

/// Why it is not known what the tests do. Each `output` is the end of what was printed, fit to
/// be shown to people.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TrialError {
    /// The tests were not started, through no fault of theirs: a program is missing, for
    /// example.
    #[error("the tests could not be run: {0}")]
    NotRun(String),
    /// Test files in Python that cannot be imported.
    #[error(
        "{} cannot be imported, so nobody can tell which tests are in there; the output ends \
         with:\n{output}",
        .modules.join(", ")
    )]
    NotImportable {
        /// The modules.
        modules: Vec<String>,
        /// See above.
        output: String,
    },
    /// There are none. In Go that everything compiles is one.
    #[error("there are no tests: those in test*.py files with unittest.TestCase classes count")]
    NoTests,
    /// They, or downloading what they need, took longer than [`TrialConfig::limit`].
    #[error(
        "the tests did not finish within {} s; their output ends with:\n{output}",
        .limit.as_secs()
    )]
    TooLong {
        /// The limit.
        limit: Duration,
        /// See above.
        output: String,
    },
    /// They ended early, or something they need could not be had, such as a module.
    #[error("the tests ended before their report was complete; their output ends with:\n{0}")]
    Incomplete(String),
}

impl Trial {
    /// Makes a directory for itself that others cannot look into. That a program is missing
    /// shows when tests need it. The adapter for Go is built once, so for several runs one of
    /// these should do.
    pub fn new(config: TrialConfig) -> Result<Self, TrialError> {
        let work_dir = tempfile::Builder::new()
            .prefix("mas-trial-")
            .permissions(PermissionsExt::from_mode(0o700))
            .tempdir()
            .and_then(|dir| Ok((dir.path().canonicalize()?, dir)));
        let (path, work_dir) = work_dir.map_err(|e| {
            let parent = std::env::temp_dir();
            TrialError::NotRun(format!("no directory in {}: {e}", parent.display()))
        })?;
        Ok(Trial {
            _work_dir: work_dir,
            sandbox: Sandbox {
                python: interpreter(&config.python).ok_or(config.python),
                go: config.go,
                go_env: config.go_env,
                path: config.test_path,
                env: config.test_env,
                work_dir: path,
                timeout: config.limit,
                log_limit: LOG_LIMIT,
                go_adapter: Default::default(),
            },
        })
    }

    /// Runs the tests that `checkout` has, with the code in `provider` as the provider's; that
    /// is `checkout` itself if it is its own. [`TestFiles::replace`] puts others there.
    ///
    /// With `own_go_mod`, [`mas_go::OWN_GO_MOD`] is a test as well. It fails also if a module
    /// cannot be downloaded. A runner has it only for a consumer that passes it before the
    /// change.
    pub async fn run(
        &self,
        tests: &TestFiles,
        checkout: &Path,
        provider: &Path,
        old_path: OnOff,
        own_go_mod: bool,
    ) -> Result<Tried, TrialError> {
        // The tests are told these paths, and may change their working directory.
        let real = |path: &Path| {
            std::fs::canonicalize(path)
                .map_err(|e| TrialError::NotRun(format!("{}: {e}", path.display())))
        };
        let (subject, fixture) = (real(checkout)?, real(provider)?);
        let target = Target {
            tests,
            subject: &subject,
            fixture: &fixture,
            old_path,
            own_go_mod,
        };
        let limit = self.sandbox.timeout;
        let fetched = match self.sandbox.fetch(target, limit).await {
            Ok(said) => said,
            Err(AdapterError::Fetching { limit, output }) => {
                let output = last_lines(&output);
                return Err(TrialError::TooLong { limit, output });
            }
            Err(other) => return Err(TrialError::NotRun(other.to_string())),
        };
        let started = self.sandbox.start(Mode::Run, target, limit).await;
        let (mut report, exit, output) = started.map_err(|e| TrialError::NotRun(e.to_string()))?;
        if exit.is_some() {
            report.settle_own_go_mod();
        }
        let tests = report.discovered.clone().unwrap_or_default();
        let run = Run::judge(report, exit, &tests);
        let log = text(&output);
        // If something could not be downloaded, that may be why.
        let output = || last_lines(&format!("{fetched}\n{}", end_of(&log, 20_000)));
        match run.problem {
            None => {}
            Some(Problem::Timeout) => {
                let output = last_lines(&log);
                return Err(TrialError::TooLong { limit, output });
            }
            Some(Problem::Exited(_)) => return Err(TrialError::Incomplete(output())),
            Some(other) => {
                let output = format!("{}\n{other}", output());
                return Err(TrialError::Incomplete(output));
            }
        }
        let modules: Vec<String> = tests
            .iter()
            .filter_map(|t| t.strip_prefix(FAILED_IMPORT))
            .map(str::to_owned)
            .collect();
        if !modules.is_empty() {
            let output = output();
            return Err(TrialError::NotImportable { modules, output });
        }
        if tests.is_empty() {
            return Err(TrialError::NoTests);
        }
        let with = |outcome| {
            let all = run.outcomes.iter().filter(|(_, o)| **o == outcome);
            all.map(|(test, _)| test.clone()).collect()
        };
        Ok(Tried {
            failed: with(Outcome::Failed),
            skipped: with(Outcome::Skipped),
            tests: tests.into_iter().collect(),
            log,
        })
    }
}

fn text(output: &Captured) -> String {
    let mut text = String::from_utf8_lossy(&output.bytes).into_owned();
    if output.truncated {
        text.push_str("\n[output truncated]");
    }
    text
}

fn last_lines(text: &str) -> String {
    let lines: Vec<&str> = text.trim().lines().collect();
    block(&lines[lines.len().saturating_sub(LAST_LINES)..].join("\n"))
}
