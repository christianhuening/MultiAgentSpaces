//! Running tests outside of a runner.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use mas_go::{Alone, Answer, Missing, OWN_GO_MOD};
use mas_trust::OnOff;
use mas_vocab::kinds::GoSettings;
use mas_vocab::{block, unpack_archive, Framework, TestFiles, TreeError};
use tempfile::TempDir;
use tokio::time::Instant;

use crate::adapter::{
    end_of, short_name, text, AdapterError, Outcome, Problem, Sandbox, FAILED_IMPORT,
};
use crate::files::{copy_dir, Contents};
use crate::runner::{interpreter, GO, PREPARE_TIMEOUT, PYTHON, RUN_TIMEOUT};
use crate::suite::{self, blocking, temp_dir, time_left, Files, Suite, Workspace};

/// Most bytes kept of what the tests print.
const LOG_LIMIT: usize = 16 * 1024 * 1024;
/// Lines of it that an error ends with, and most characters.
const LAST_LINES: usize = 20;
const LAST_CHARS: usize = 20_000;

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
    /// Wall-clock limit of the run, and of listing the tests in Python.
    pub run_timeout: Duration,
    /// Limit for what comes before the run in Go: downloading modules, and listing the tests, for
    /// which everything is built.
    pub prepare_timeout: Duration,
    /// Where the directory is made that all of this is done in. Must exist. Its path should have at
    /// most 28 characters, for the reason given at [`crate::RunnerConfig::work_dir`].
    pub work_dir: PathBuf,
}

/// What a runner has unless told otherwise.
impl Default for TrialConfig {
    fn default() -> Self {
        TrialConfig {
            python: PYTHON.into(),
            go: GO.into(),
            go_env: BTreeMap::new(),
            test_env: BTreeMap::new(),
            test_path: mas_go::TEST_PATH.into(),
            run_timeout: RUN_TIMEOUT,
            prepare_timeout: PREPARE_TIMEOUT,
            work_dir: std::env::temp_dir(),
        }
    }
}

/// Runs tests like a [`crate::Runner`] does, with the same steps, adapters, limits and
/// environment, but without a space or a signature: for whoever wants to know beforehand what a
/// runner will see.
#[derive(Debug)]
pub struct Trial {
    sandbox: Sandbox,
    prepare_timeout: Duration,
    /// Has the adapters, the checkouts and what the tests' programs are built to.
    _work_dir: TempDir,
}

/// What a [`Trial`] is to run.
#[derive(Debug, Clone, Copy)]
pub struct TrialRun<'a> {
    /// Which files are tests, and how they are run: for a kit as its manifest will say, otherwise
    /// as the realm does.
    pub tests: &'a TestFiles,
    /// What the realm of `checkout` says about building it.
    pub go: &'a GoSettings,
    /// The archive of a kit, as [`mas_vocab::pack_dir`] makes it, whose files take the place of
    /// the tests that `checkout` has. Without one, those are run.
    pub kit: Option<&'a [u8]>,
    /// The code under test. It is copied and stays as it is. A runner has nothing that is left out
    /// of the export of a commit ([`mas_vocab::Git::export_commit`]), so this should be one, or
    /// what [`mas_vocab::copy_checkout`] makes of somebody's own checkout. The same goes for
    /// [`Self::provider`].
    pub checkout: &'a Path,
    /// The checkout of its provider, which is `checkout` itself if it is its own.
    pub provider: &'a Path,
    /// Whether the provider shows its old behaviour. Tests that are not of a kit are listed as if
    /// it did, as a runner does.
    pub old_path: OnOff,
}

/// What the tests did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tried {
    /// All tests, sorted. In Go [`mas_go::COMPILES`] and [`mas_go::TESTS_COMPILE`] are always
    /// among them. [`mas_go::OWN_GO_MOD`] is there if [`Self::alone`] says yes, as it will be for
    /// each patch then, although no kit declares it.
    pub tests: Vec<String>,
    /// Those that failed.
    pub failed: Vec<String>,
    /// Those that were skipped.
    pub skipped: Vec<String>,
    /// Why some failed, in the order in which they did. It is not there for all if there are very
    /// many.
    pub reasons: Vec<Reason>,
    /// In Go, what the compiler or vet says if not everything compiles. No patch can be judged by
    /// tests that are like that without any: a runner says so in a `control` run.
    pub broken: Option<String>,
    /// If it is [`Self::broken`], whether everything, tests included, is in order without the
    /// checkout of the provider, with the version that `go.mod` names. If so, it is the provider
    /// that has changed something else. `None` if there is no provider, or nothing is taken from it.
    pub broken_alone: Option<Answer>,
    /// If it is [`Self::broken`], whether nobody got as far as looking for tests, because `go.mod`
    /// cannot be read, for example. Then nothing is known of what that requires either.
    pub tests_unknown: bool,
    /// In a run in Go without the old behaviour, what the compiler says of tests that use what the
    /// provider has no longer, if the code compiles. No change of the code can mend that.
    pub uses_gone: Option<String>,
    /// In Go, whether the code under test also builds without the checkout of its provider, if
    /// that is another. Only if it does, or if it is known here, will a runner on this machine
    /// notice a patch that changes it.
    pub alone: Option<Alone>,
    /// In Go, the files with tests that build constraints leave out, seen from the module. Nobody
    /// runs those tests. With a kit, only its files are there to be named.
    pub ignored: Vec<String>,
    /// The same for the files in packages whose tests [`GoSettings::skip_packages`] leaves out.
    pub left_out: Vec<String>,
    /// In Go, the directories of other modules in the repository that have tests, seen from its
    /// root, which is `.`. Nobody runs those either.
    pub nested: Vec<String>,
    /// In Go, the mistakes in files with tests that keep them from compiling whatever the code
    /// under test will have, each with its place: what is no Go, and packages of modules that
    /// `go.mod` does not require and the provider does not have. There are none if everything
    /// compiles. Fit to be shown to people.
    pub hopeless: Vec<String>,
    /// In Go, whether a package with tests uses a module of the provider's, itself or through
    /// others. If none does, all that shows what a change breaks is that something does not
    /// compile. `None` if the provider is not another, or `go.mod` requires none of its modules.
    pub reaches_provider: Option<bool>,
    /// In Go, the versions of modules that could not be downloaded, each with the reason. The tests
    /// have done without them, but perhaps it is why [`Self::alone`] is not known.
    pub missing: Vec<Missing>,
    /// What there is to tell about the settings of this machine, such as that `GOFLAGS` is not used.
    /// Each is there once for all runs of a [`Trial`].
    pub notes: Vec<String>,
    /// How long the run took. The limit for that is [`TrialConfig::run_timeout`].
    pub took: Duration,
    /// What was printed during the run.
    pub log: String,
}

/// Why tests failed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Reason {
    /// The tests. In Go those of a whole package if its program failed.
    pub tests: Vec<String>,
    /// The end of what they printed, or what the compiler says. In Python it is the error. Fit to
    /// be shown to people.
    pub text: String,
}

/// A part of a trial that has a time limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Downloading modules.
    Fetch,
    /// Finding out which tests there are. In Go everything is built for that.
    List,
    /// Running the tests. In Go the packages under test are built again, as a runner has a new
    /// checkout for every run.
    Run,
}

impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Step::Fetch => "downloading what the tests need",
            Step::List => "listing the tests",
            Step::Run => "running the tests",
        })
    }
}

/// Why it is not known what the tests do. Each `output` is the end of what was printed, unless
/// it says otherwise. It is fit to be shown to people.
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
    /// There was not enough time.
    #[error(
        "{step} was not done within {} s, which is what {setting} allows; this was \
         printed:\n{output}",
        .limit.as_secs()
    )]
    TooLong {
        /// What was not done.
        step: Step,
        /// The limit.
        limit: Duration,
        /// The setting that has it, by its name in [`TrialConfig`] and in
        /// [`crate::RunnerConfig`].
        setting: &'static str,
        /// See above. For a run in Go, which tests were running, and the last that they printed.
        output: String,
    },
    /// They ended early, or something they need could not be had. If that is a module, the text has
    /// [`mas_go::NOT_DOWNLOADED`] in it, and that of [`mas_go::Absence::NoSuchVersion`] if that is
    /// why.
    #[error("the tests ended before their report was complete; their output ends with:\n{0}")]
    Incomplete(String),
    /// They came to their end, but in a way that a runner does not accept, whatever they say.
    #[error("no run like this one counts: {why}; the output ends with:\n{output}")]
    NotCounted {
        /// What is wrong with it.
        why: String,
        /// See above.
        output: String,
    },
}

/// Why the tests are not in place.
#[derive(Debug, thiserror::Error)]
enum Failed {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Tree(#[from] TreeError),
}

fn not_run(e: impl std::fmt::Display) -> TrialError {
    TrialError::NotRun(e.to_string())
}

impl Trial {
    /// Makes a directory for itself that others cannot look into. That a program is missing
    /// shows when tests need it. The adapter for Go is built once, so for several runs one of
    /// these should do.
    pub fn new(config: TrialConfig) -> Result<Self, TrialError> {
        let work_dir = short_name("mas")
            .permissions(PermissionsExt::from_mode(0o700))
            .tempdir_in(&config.work_dir)
            .and_then(|dir| Ok((dir.path().canonicalize()?, dir)));
        let (path, work_dir) = work_dir.map_err(|e| {
            let parent = config.work_dir.display();
            TrialError::NotRun(format!("no directory in {parent}: {e}"))
        })?;
        Ok(Trial {
            prepare_timeout: config.prepare_timeout,
            _work_dir: work_dir,
            sandbox: Sandbox {
                python: interpreter(&config.python).ok_or(config.python),
                go: config.go,
                go_env: config.go_env,
                path: config.test_path,
                env: config.test_env,
                work_dir: path,
                timeout: config.run_timeout,
                log_limit: LOG_LIMIT,
                go_adapter: Default::default(),
                notes: Default::default(),
            },
        })
    }

    /// Lists the tests in one copy of the checkouts and runs them once in another.
    pub async fn run(&self, what: &TrialRun<'_>) -> Result<Tried, TrialError> {
        let real = |path: &Path| {
            let real = std::fs::canonicalize(path);
            real.map_err(|e| TrialError::NotRun(format!("{}: {e}", path.display())))
        };
        let (subject, provider) = (real(what.checkout)?, real(what.provider)?);
        let fixture = (subject != provider).then_some(provider);
        let work_dir = &self.sandbox.work_dir;
        let tests = what.tests;
        // There until the copies are made.
        let pristine = temp_dir(work_dir, "mas-checkout-").map_err(not_run)?;
        let copy = pristine.path().join("subject");
        let files = blocking({
            let (tests, archive) = (tests.clone(), what.kit.map(<[u8]>::to_vec));
            let (to, staged) = (copy.clone(), pristine.path().join("tests"));
            move || {
                copy_dir(&subject, &to)?;
                Ok::<_, Failed>(match archive {
                    // As from a commit: with plain files in the place of links.
                    None => {
                        tests.take(&subject, &staged)?;
                        tests.replace(&to, &staged)?;
                        Files::Own(Arc::new(Contents::of(&tests, &staged)?))
                    }
                    Some(archive) => {
                        unpack_archive(&archive, &staged)?;
                        Files::Kit(Arc::new(tests.put_kit(&to, &staged)?))
                    }
                })
            }
        });
        let (files, subject) = (files.await.map_err(not_run)?, copy);
        let place = || Workspace::new(work_dir, subject.clone(), fixture.clone());

        let settings = suite::settings(what.go);
        let until = Instant::now() + self.prepare_timeout;
        let listed = place().await.map_err(not_run)?;
        let old_path = what.kit.map_or(OnOff::On, |_| what.old_path);
        let target = listed.to_list(tests, &settings, old_path, fixture.is_some());
        let too_long = |step, output: &str| {
            let is_run = step == Step::Run
                || step == Step::List && tests.framework() == Framework::PythonUnittest;
            let (setting, limit) = match is_run {
                true => ("run_timeout", self.sandbox.timeout),
                false => ("prepare_timeout", self.prepare_timeout),
            };
            TrialError::TooLong {
                step,
                limit,
                setting,
                output: last_lines(output),
            }
        };
        let failed = |step, e: AdapterError| match e {
            AdapterError::Fetching { output, .. }
            | AdapterError::NotStarted {
                late: true, output, ..
            } => too_long(step, &output),
            other => not_run(other),
        };
        // It serves the run as well.
        let fetched = self.sandbox.fetch(target, time_left(until)).await;
        let fetched = fetched.map_err(|e| failed(Step::Fetch, e))?;
        // If something could not be downloaded, that may be why there is no result.
        let with_fetched = |output: &str| last_lines(&format!("{}\n{output}", fetched.said));
        // What was said about it is what people can do something about.
        let lacking = |output: &str| {
            let last = output.trim_end().lines().next_back();
            TrialError::Incomplete(with_fetched(last.unwrap_or_default()))
        };
        let left = time_left(until);
        let listing = match self.sandbox.list(target, left, &fetched.missing).await {
            Ok(listing) => listing,
            Err(AdapterError::Lacking { output, .. }) => return Err(lacking(&output)),
            Err(AdapterError::Listing { late, output, .. }) => {
                return Err(match late {
                    true => too_long(Step::List, &output),
                    false => TrialError::Incomplete(with_fetched(&output)),
                });
            }
            Err(other) => return Err(failed(Step::List, other)),
        };
        drop(listed);

        let mut all: BTreeSet<String> = listing.tests.into_iter().collect();
        let suite = Suite {
            tests: tests.clone(),
            settings,
            files,
            declared: all.clone(),
            alone: listing.alone,
        };
        let place = place().await.map_err(not_run)?;
        let started = Instant::now();
        let run = suite.run(&self.sandbox, &place, what.old_path).await;
        let took = started.elapsed();
        let mut run = run.map_err(|e| failed(Step::Run, e))?;
        let log = text(&run.output);
        match run.lack.take() {
            None => {}
            // That is told apart.
            Some(lack) if lack.test == OWN_GO_MOD => run.does_not_tell(),
            Some(_) => return Err(lacking(&log)),
        }
        match &run.problem {
            None => {}
            Some(Problem::Timeout) => return Err(too_long(Step::Run, what_was_running(&log))),
            Some(Problem::Exited(_)) => return Err(TrialError::Incomplete(with_fetched(&log))),
            Some(other) => {
                return Err(TrialError::NotCounted {
                    why: block(&other.to_string()),
                    output: with_fetched(&log),
                })
            }
        }
        let modules: Vec<String> = all
            .iter()
            .filter_map(|t| t.strip_prefix(FAILED_IMPORT))
            .map(str::to_owned)
            .collect();
        if !modules.is_empty() {
            let output = last_lines(&log);
            return Err(TrialError::NotImportable { modules, output });
        }
        if run.own_go_mod {
            all.insert(OWN_GO_MOD.into());
        }
        if all.is_empty() {
            return Err(TrialError::NoTests);
        }
        let with = |outcome| {
            let all = run.outcomes.iter().filter(|(_, o)| **o == outcome);
            all.map(|(test, _)| test.clone()).collect()
        };
        let reasons = run.why.iter().map(|(tests, text)| Reason {
            tests: tests.clone(),
            text: block(text),
        });
        let broken = listing.broken.as_ref();
        Ok(Tried {
            failed: with(Outcome::Failed),
            skipped: with(Outcome::Skipped),
            reasons: reasons.collect(),
            tests: all.into_iter().collect(),
            broken: broken.map(|b| block(&b.text)),
            broken_alone: broken.and_then(|b| b.alone),
            tests_unknown: broken.is_some_and(|b| b.tests_unknown),
            uses_gone: run.uses_gone.as_deref().map(block),
            alone: suite.alone,
            ignored: listing.seen.ignored,
            left_out: listing.seen.left_out,
            nested: listing.seen.nested,
            hopeless: listing.seen.hopeless.iter().map(|h| block(h)).collect(),
            reaches_provider: listing.seen.reaches_provider,
            missing: fetched.missing,
            notes: self.sandbox.new_notes().iter().map(|n| block(n)).collect(),
            took,
            log,
        })
    }
}

/// The part of a log that people want to see if there was no time left. In Go the stacks of all
/// goroutines and the processor's registers follow, which are for those who read the whole log.
fn what_was_running(log: &str) -> &str {
    let from = log.find(mas_go::NO_TIME_LEFT).unwrap_or(0);
    let log = &log[from..];
    &log[..log.find("\nSIGQUIT: quit\n").unwrap_or(log.len())]
}

fn last_lines(text: &str) -> String {
    let text = end_of(text, LAST_CHARS);
    let lines: Vec<&str> = text.trim().lines().collect();
    if lines.is_empty() {
        return "(nothing)".into();
    }
    block(&lines[lines.len().saturating_sub(LAST_LINES)..].join("\n"))
}
