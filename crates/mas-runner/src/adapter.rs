//! Framework adapters: listing and running the tests of a checkout, and judging the report
//! of a run.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::PoisonError;
use std::time::Duration;

use mas_go::{
    Absence, Alone, Answer, Go, GoError, Missing, Mode, Options, OwnGoMod, COMPILES, GO,
    OWN_GO_MOD, TESTS_COMPILE,
};
use mas_trust::{Digest, OnOff, TestExecution};
use mas_vocab::{Framework, TestFiles};
use serde::Deserialize;
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::process::{self, Captured};

const REPORT_LIMIT: usize = 16 * 1024 * 1024;
/// Most characters of what was printed that a reason ends with.
const TAIL: usize = 600;
/// Most modules that a reason names, and most characters of each.
const NAMED: usize = 3;
const NAME: usize = 150;

/// The program that lists and runs `unittest` tests. How to talk to it is said at its
/// beginning.
const PYTHON_UNITTEST: &str = include_str!("python_unittest.py");

/// How to start test processes.
#[derive(Debug)]
pub(crate) struct Sandbox {
    /// The interpreter, or what was looked for if there is none, which only matters to tests in
    /// Python.
    pub(crate) python: Result<PathBuf, PathBuf>,
    /// The go command, looked for when it is needed.
    pub(crate) go: PathBuf,
    /// Variables for fetching modules, besides those of this process.
    pub(crate) go_env: BTreeMap<String, String>,
    pub(crate) path: OsString,
    /// Variables for the tests besides those that every run has.
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) work_dir: PathBuf,
    /// For one run.
    pub(crate) timeout: Duration,
    pub(crate) log_limit: usize,
    pub(crate) go_adapter: Mutex<Option<GoAdapter>>,
    pub(crate) notes: std::sync::Mutex<Notes>,
}

/// What the adapter tells about the settings of this machine. It does so again in every run.
#[derive(Debug, Default)]
pub(crate) struct Notes {
    known: BTreeSet<String>,
    new: Vec<String>,
}

/// The program that runs Go's tests, built with the Go that was found.
#[derive(Debug)]
pub(crate) struct GoAdapter {
    go: Go,
    program: PathBuf,
    /// Of the program, which earlier tests may have changed.
    digest: Digest,
    _dir: tempfile::TempDir,
}

/// A checkout under test.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Target<'a> {
    pub(crate) tests: &'a TestFiles,
    /// The checkout: a directory used for this one process only.
    pub(crate) subject: &'a Path,
    /// The provider; the subject itself if it is its own.
    pub(crate) fixture: &'a Path,
    pub(crate) old_path: OnOff,
    /// Only for Go.
    pub(crate) options: Options<'a>,
}

/// What listing tells of a checkout.
#[derive(Debug, Default)]
pub(crate) struct Listing {
    /// The ids of its tests, sorted.
    pub(crate) tests: Vec<String>,
    /// If it does not compile. Only for Go.
    pub(crate) broken: Option<Broken>,
    /// How it builds without the provider's checkout, if [`OwnGoMod::Ask`] asked for that.
    pub(crate) alone: Option<Alone>,
    pub(crate) seen: Seen,
}

/// What is wrong with a checkout that does not compile.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Broken {
    /// What the compiler says, or vet.
    pub(crate) text: String,
    /// Whether it is only about tests: [`COMPILES`] would pass.
    pub(crate) compiles: bool,
    /// Whether nobody got as far as looking for tests, as `go.mod` cannot be read, for example.
    pub(crate) tests_unknown: bool,
    /// Whether everything is in order without the provider's checkout, if [`OwnGoMod::Ask`] asked for
    /// that and there is something of the provider's.
    pub(crate) alone: Option<Answer>,
}

/// What fetching could not get, each with the reason. It need not matter.
#[derive(Debug, Default)]
pub(crate) struct Fetched {
    pub(crate) missing: Vec<Missing>,
    /// What was printed about it. Not for everybody, see [`AdapterError::Fetching`].
    pub(crate) said: String,
}

/// Modules without which something cannot be told, as they are not on this machine. That says
/// nothing about the code under test, unless they are nowhere else either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lack {
    /// The test that needs them: one of [`COMPILES`], [`TESTS_COMPILE`] and [`OWN_GO_MOD`].
    pub(crate) test: String,
    /// Empty if nobody knows which they are.
    pub(crate) modules: Vec<Missing>,
}

impl Lack {
    /// With the reasons that fetching has found.
    pub(crate) fn explained_by(self, fetched: &[Missing]) -> Self {
        let modules = self.modules.into_iter();
        Lack {
            modules: modules.map(|m| m.explained_by(fetched)).collect(),
            ..self
        }
    }

    /// Whether it is known of all that they do not exist.
    pub(crate) fn is_nowhere(&self) -> bool {
        let is_nowhere = |m: &Missing| m.reason == Some(Absence::NoSuchVersion);
        !self.modules.is_empty() && self.modules.iter().all(is_nowhere)
    }

    /// The first modules, with the reasons. Fit to be shown to anybody.
    pub(crate) fn named(&self) -> String {
        match self.modules.is_empty() {
            true => "nobody can tell here which".into(),
            false => first(&self.modules, "; ", Missing::to_string),
        }
    }

    /// Whether what is lacking is a newer Go.
    pub(crate) fn is_of_go(&self) -> bool {
        self.modules.iter().any(|m| m.module == GO)
    }
}

/// The first of some modules, in short. Whoever wrote `go.mod` wrote their names.
fn first(modules: &[Missing], between: &str, say: impl Fn(&Missing) -> String) -> String {
    let short = |text: &str| text.chars().take(NAME).collect::<String>();
    let named = modules.iter().take(NAMED).map(|m| {
        let m = Missing {
            module: short(&m.module),
            version: short(&m.version),
            reason: m.reason,
        };
        mas_vocab::one_line(&say(&m))
    });
    let named = named.collect::<Vec<_>>().join(between);
    match modules.len().saturating_sub(NAMED) {
        0 => named,
        more => format!("{named} and {more} more"),
    }
}

/// What go says of a module that it would have to download while tests are run.
const OFFLINE: &[u8] = b"module lookup disabled by GOPROXY=off";

/// What whoever runs a runner has to do about modules that it cannot get.
pub(crate) const GIVE_ACCESS: &str = "Whoever runs it has to give it access: for private ones \
     GOPRIVATE, in its environment or in go_env, and what git or the proxy asks for. Its log says more.";

impl std::fmt::Display for Lack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self.test.as_str() {
            TESTS_COMPILE => "the tests need",
            OWN_GO_MOD => "to see whether it builds with its own go.mod takes",
            _ => "the code needs",
        };
        let named = self.named();
        if self.is_of_go() {
            return write!(
                f,
                "{what} a newer Go than this runner has. {named}. Whoever runs it has to install a \
                 newer one."
            );
        }
        write!(f, "{what} modules that this runner does not have: {named}.")?;
        match self.is_nowhere() {
            true => Ok(()),
            false => write!(f, " {GIVE_ACCESS}"),
        }
    }
}

/// What listing notices about tests in Go, for people.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct Seen {
    /// Files with tests that build constraints leave out.
    pub(crate) ignored: Vec<String>,
    /// Those in packages whose tests the realm leaves out.
    pub(crate) left_out: Vec<String>,
    /// Directories of other modules in the repository that have tests, seen from its root.
    pub(crate) nested: Vec<String>,
    /// Mistakes in the others that no change of other files can mend.
    pub(crate) hopeless: Vec<String>,
    /// Whether a package with tests uses the provider, itself or through others.
    pub(crate) reaches_provider: Option<bool>,
}

/// Why no report could be had at all, through no fault of the tests.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AdapterError {
    #[error("cannot run the test adapter: {0}")]
    Io(#[from] io::Error),
    #[error("no program {} found, which tests in Python need", .0.display())]
    NoPython(PathBuf),
    #[error(transparent)]
    Go(#[from] GoError),
    /// The output is not shown to everybody: it is by programs that have the credentials of
    /// whoever runs this.
    #[error(
        "the modules that the tests need could not be fetched within {} s; {}the log of whoever \
         tried says more",
        .limit.as_secs(), still_missing(.missing)
    )]
    Fetching {
        limit: Duration,
        /// What was still missing then, as far as that is known.
        missing: Vec<Missing>,
        output: String,
    },
    #[error("the test adapter did not start ({status}): {}", end_of(.output, TAIL))]
    NotStarted {
        status: String,
        /// There was no time left.
        late: bool,
        output: String,
    },
    /// Nobody can tell what the tests are, or whether they compile. What was printed is about the
    /// same, and shown to those who may see it.
    #[error("no test can be run: {lack}")]
    Lacking { lack: Lack, output: String },
    #[error("the tests cannot be listed ({why}): {}", end_of(.output, TAIL))]
    Listing {
        why: String,
        /// There was no time left.
        late: bool,
        output: String,
    },
}

/// Which modules were waited for, in the middle of a sentence.
pub(crate) fn still_missing(modules: &[Missing]) -> String {
    let named = first(modules, ", ", |m| format!("{} {}", m.module, m.version));
    match modules.is_empty() {
        true => String::new(),
        false => format!("still missing: {named}; "),
    }
}

/// Outcome of a test within one run, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Outcome {
    Passed,
    Skipped,
    Failed,
}

#[derive(Deserialize)]
struct Line {
    token: String,
    #[serde(flatten)]
    event: Event,
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Event {
    /// The adapter is up. From here on code under test may have run.
    Ready,
    Discovered {
        tests: Vec<String>,
    },
    Start {
        test: String,
    },
    /// Can come repeatedly for a test; the worst counts.
    Result {
        test: String,
        outcome: Outcome,
    },
    /// What people want to know about tests that have failed. It is not there for all of them.
    Why {
        tests: Vec<String>,
        text: String,
    },
    /// Something about the settings of this machine, for people.
    Note {
        text: String,
    },
    /// Modules that are not on this machine. If nobody can tell a test without them, it says which.
    Missing {
        test: Option<String>,
        modules: Vec<Missing>,
    },
    /// What the compiler says of tests that use what the provider has no longer.
    UsesGone {
        text: String,
    },
    /// A listing found that the subject does not compile.
    Broken(Broken),
    /// How it builds without the provider's checkout, also for a listing.
    Alone(Alone),
    /// What else a listing has noticed.
    Seen(Seen),
    /// Code under test has replaced a part of the framework, which decides what passes.
    Replaced {
        what: String,
    },
    /// The framework gave up waiting for a test, shortly before this process would have.
    Timeout,
    Done,
}

/// What the adapter reported.
#[derive(Debug, Default)]
pub(crate) struct Report {
    ready: bool,
    pub(crate) discovered: Option<BTreeSet<String>>,
    outcomes: BTreeMap<String, Outcome>,
    started: BTreeSet<String>,
    why: Vec<(Vec<String>, String)>,
    notes: Vec<String>,
    /// Without a test that needs them.
    missing: Vec<Missing>,
    lack: Option<Lack>,
    uses_gone: Option<String>,
    broken: Option<Broken>,
    alone: Option<Alone>,
    seen: Seen,
    timeout: bool,
    done: bool,
    /// The report is not one the adapter writes, so somebody else did.
    violation: Option<String>,
}

impl Report {
    fn read(bytes: &[u8], token: &str) -> Self {
        let mut report = Report::default();
        // The last piece is empty, or a line cut off when the process was killed.
        let mut lines: Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();
        lines.pop();
        for line in lines {
            if let Err(why) = report.line(line, token) {
                report.violation = Some(why);
                break;
            }
        }
        report
    }

    fn line(&mut self, line: &[u8], token: &str) -> Result<(), String> {
        let line: Line = serde_json::from_slice(line).map_err(|e| e.to_string())?;
        if line.token != token {
            return Err("a line has the wrong token".into());
        }
        // Without a module there is no more to tell, unless it is only for the module's own go.mod.
        let gave_up = matches!(&self.lack, Some(lack) if lack.test != OWN_GO_MOD);
        if self.done || self.timeout || gave_up {
            return Err("there are lines after the end".into());
        }
        let known = |test: &String| match &self.discovered {
            Some(all) if all.contains(test) => Ok(()),
            _ => Err(format!("{test:?} was not discovered")),
        };
        match line.event {
            Event::Ready if !self.ready => self.ready = true,
            Event::Discovered { tests } if self.ready && self.discovered.is_none() => {
                let count = tests.len();
                let set: BTreeSet<_> = tests.into_iter().collect();
                if set.len() != count {
                    return Err("a test was discovered twice".into());
                }
                self.discovered = Some(set);
            }
            Event::Start { test } => {
                known(&test)?;
                if !self.started.insert(test) {
                    return Err("a test was started twice".into());
                }
            }
            Event::Result { test, outcome } => {
                known(&test)?;
                if self.lack.as_ref().is_some_and(|lack| lack.test == test) {
                    return Err(format!("{test:?} has a result, but needs modules"));
                }
                self.outcomes
                    .entry(test)
                    .and_modify(|o| *o = outcome.max(*o))
                    .or_insert(outcome);
            }
            Event::Why { tests, text } => {
                tests.iter().try_for_each(known)?;
                self.why.push((tests, text));
            }
            Event::Note { text } if self.ready => self.notes.push(text),
            Event::Missing {
                test: None,
                modules,
            } if self.ready && self.discovered.is_none() => self.missing.extend(modules),
            Event::Missing {
                test: Some(test),
                modules,
            } if self.ready && self.lack.is_none() => {
                match test.as_str() {
                    // Perhaps there are no tests yet.
                    COMPILES | TESTS_COMPILE => {}
                    OWN_GO_MOD => known(&test)?,
                    _ => return Err(format!("{test:?} needs no modules")),
                }
                if self.outcomes.contains_key(&test) {
                    return Err(format!("{test:?} has a result, but needs modules"));
                }
                self.lack = Some(Lack { test, modules });
            }
            // Otherwise it is the code, and nobody can tell yet.
            Event::UsesGone { text }
                if self.outcomes.get(COMPILES) == Some(&Outcome::Passed)
                    && self.outcomes.get(TESTS_COMPILE) == Some(&Outcome::Failed) =>
            {
                self.uses_gone = Some(text);
            }
            Event::Broken(broken) if self.discovered.is_some() => self.broken = Some(broken),
            Event::Alone(alone) if self.discovered.is_some() => self.alone = Some(alone),
            Event::Seen(seen) if self.discovered.is_some() => self.seen = seen,
            Event::Replaced { what } => return Err(format!("the tested code replaced {what}")),
            Event::Timeout => self.timeout = true,
            Event::Done if self.discovered.is_some() => self.done = true,
            _ => return Err("the events are out of order".into()),
        }
        Ok(())
    }

    /// Whether it says something that only the adapter for Go has to say. That for Python shares
    /// its process with the code under test, which could have a request given back for ever.
    fn is_about_go(&self) -> bool {
        self.lack.is_some()
            || !self.missing.is_empty()
            || !self.notes.is_empty()
            || self.uses_gone.is_some()
    }
}

/// The verdict on one run.
#[derive(Debug)]
pub(crate) struct Run {
    pub(crate) outcomes: BTreeMap<String, Outcome>,
    /// What was said of tests that have failed.
    pub(crate) why: Vec<(Vec<String>, String)>,
    /// Whether it also had to see that the subject builds with its own go.mod, which is not
    /// among the declared tests.
    pub(crate) own_go_mod: bool,
    /// Whether the subject has the first package of all. Without any, there is nothing for `go vet`,
    /// so that this is not among the declared tests either.
    pub(crate) first_package: bool,
    /// What the compiler says if only tests keep it from compiling, as they use what the provider
    /// has no longer. No patch can mend that.
    pub(crate) uses_gone: Option<String>,
    /// If this machine lacks something. Then the run shows nothing, until it is decided what
    /// that means: [`Self::lacks`] or [`Self::does_not_tell`].
    pub(crate) lack: Option<Lack>,
    /// What went wrong apart from failing tests.
    pub(crate) problem: Option<Problem>,
    pub(crate) output: Captured,
    /// What this crate has to add to the output, for people.
    pub(crate) remarks: Vec<String>,
}

/// Why a run does not count as passed whatever its tests say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Problem {
    /// The subject did not even compile before the change.
    Broken {
        /// It is only tests that do not, or that vet objects to.
        only_tests: bool,
    },
    /// It was killed at the timeout.
    Timeout,
    /// The process ended before the adapter was finished.
    Exited(String),
    /// The report was tampered with.
    Report(String),
    /// Other tests were found than the kit declares.
    DeclaredTests,
    /// The test files were changed during the run.
    TestTree,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Problem::Broken { only_tests: false } => {
                f.write_str("it does not compile without the change either")
            }
            Problem::Broken { only_tests: true } => {
                f.write_str("go vet objects to it without the change too, as go test does")
            }
            Problem::Timeout => f.write_str("killed at the timeout"),
            Problem::Exited(status) => write!(f, "the process ended early ({status})"),
            Problem::Report(why) => write!(f, "the report cannot be trusted: {why}"),
            Problem::DeclaredTests => f.write_str("other tests were found than the kit declares"),
            Problem::TestTree => f.write_str("the test files were changed during the run"),
        }
    }
}

impl Problem {
    /// The failed pseudo-test that stands for it. No run can pass it.
    fn test_id(&self) -> &'static str {
        match self {
            Problem::Broken { .. } => TestExecution::BROKEN,
            Problem::Timeout => TestExecution::TIMED_OUT,
            Problem::Exited(_) => TestExecution::EXITED,
            Problem::Report(_) => "mas-runner:report",
            Problem::DeclaredTests => "mas-runner:declared-tests",
            Problem::TestTree => "mas-runner:test-tree",
        }
    }
}

/// The failed pseudo-test that stands for a test which a run did not get to the end of.
pub(crate) fn interrupted(test: &str) -> String {
    format!("{}{test}", TestExecution::INTERRUPTED)
}

/// How `unittest` names the test that stands for a module it could not import.
pub(crate) const FAILED_IMPORT: &str = "unittest.loader._FailedTest.";

impl Report {
    /// If a module could not be imported, everything declared in it failed, as with a
    /// failing module fixture. Without this, tests that fail so in `control` could not be
    /// compared with the same tests in `green`.
    ///
    /// Tests are told to be a module's by their ids. Test classes a module only imports
    /// from elsewhere are not recognized; they stay missing.
    fn attribute_failed_imports(&mut self, declared: &BTreeSet<String>) {
        let Some(discovered) = &mut self.discovered else {
            return;
        };
        let stand_ins: Vec<String> = discovered
            .difference(declared)
            .filter(|id| self.outcomes.get(*id) == Some(&Outcome::Failed))
            .cloned()
            .collect();
        for id in stand_ins {
            let Some(module) = id.strip_prefix(FAILED_IMPORT) else {
                continue;
            };
            let scope = format!("{module}.");
            let mut tests = declared.iter().filter(|t| t.starts_with(&scope)).peekable();
            if tests.peek().is_none() {
                continue;
            }
            discovered.remove(&id);
            self.outcomes.remove(&id);
            for test in tests {
                discovered.insert(test.clone());
                self.outcomes.insert(test.clone(), Outcome::Failed);
            }
        }
    }
}

impl Run {
    /// The verdict on a subject that did not compile before the change. There is no use in running
    /// its tests: that they fail shows nothing.
    pub(crate) fn of_broken(broken: &Broken) -> Self {
        let mut run = Run {
            outcomes: BTreeMap::new(),
            why: Vec::new(),
            own_go_mod: false,
            first_package: false,
            uses_gone: None,
            lack: None,
            problem: None,
            output: Captured {
                bytes: broken.text.as_str().into(),
                truncated: false,
            },
            remarks: Vec::new(),
        };
        run.fail(Problem::Broken {
            only_tests: broken.compiles,
        });
        // So that people can be told where to look.
        if broken.compiles {
            run.outcomes.insert(COMPILES.into(), Outcome::Passed);
        }
        let (outcome, says) = match broken.alone {
            Some(Answer::Yes) => (Outcome::Passed, "everything is in order"),
            Some(Answer::No) => (Outcome::Failed, "it is no better"),
            Some(Answer::Unknown) | None => return run,
        };
        let id = TestExecution::BUILDS_ALONE;
        run.outcomes.insert(id.into(), outcome);
        run.remarks.push(format!(
            "With its own go.mod, without the provider's checkout, {says}."
        ));
        run
    }

    /// `exit` is the exit status, `None` after a timeout.
    pub(crate) fn judge(
        mut report: Report,
        exit: Option<String>,
        declared: &BTreeSet<String>,
        own_go_mod: OwnGoMod<'_>,
    ) -> Self {
        report.attribute_failed_imports(declared);
        let discovered = report.discovered.unwrap_or_default();
        // No kit declares it, since whether it can be told depends on the machine.
        let own_go_mod = match own_go_mod {
            OwnGoMod::Compare(base) => {
                base.answer == Answer::Yes || discovered.contains(OWN_GO_MOD)
            }
            OwnGoMod::Skip | OwnGoMod::Ask => false,
        };
        let first_package = declared.iter().eq([COMPILES]) && discovered.contains(TESTS_COMPILE);
        let is_expected = |t: &String| {
            declared.contains(t)
                || own_go_mod && t == OWN_GO_MOD
                || first_package && t == TESTS_COMPILE
        };
        let mut outcomes = report.outcomes;
        let is_sound = report.violation.is_none();
        let lack = report.lack.filter(|_| is_sound);
        let gave_up = lack.is_some() && !report.done && !report.timeout;
        let problem = if let Some(why) = report.violation {
            outcomes.clear();
            Some(Problem::Report(why))
        } else if gave_up {
            None
        } else if !report.done {
            // The test it was in the middle of did not pass, but did not fail either.
            for test in report.started {
                if !outcomes.contains_key(&test) {
                    outcomes.insert(interrupted(&test), Outcome::Failed);
                }
            }
            let exit = exit.filter(|_| !report.timeout);
            Some(exit.map_or(Problem::Timeout, Problem::Exited))
        } else if discovered
            .iter()
            .any(|t| !outcomes.contains_key(t) && lack.as_ref().map_or(true, |l| l.test != *t))
        {
            Some(Problem::Report("a test has no result".into()))
        } else if !discovered.iter().all(is_expected)
            || discovered.len()
                != declared.len() + usize::from(own_go_mod) + usize::from(first_package)
        {
            Some(Problem::DeclaredTests)
        } else {
            None
        };
        let mut run = Run {
            outcomes,
            why: report.why,
            own_go_mod,
            first_package,
            uses_gone: report.uses_gone.filter(|_| is_sound),
            lack,
            problem: None,
            output: Captured::default(),
            remarks: Vec::new(),
        };
        if run.uses_gone.is_some() {
            run.remarks.push(
                "No patch can mend this: only tests use what the provider no longer has.".into(),
            );
        }
        if let Some(problem) = problem {
            run.fail(problem);
        }
        run
    }

    /// Records a problem, unless there is one already.
    ///
    /// The pseudo-test is there even if tests failed as well. In a `control` run they may
    /// have failed only because the run was cut off, on a slow machine for example; since
    /// no `green` run passes the pseudo-test, such a run proves nothing.
    pub(crate) fn fail(&mut self, problem: Problem) {
        if self.problem.is_none() {
            self.outcomes
                .insert(problem.test_id().into(), Outcome::Failed);
        }
        self.problem.get_or_insert(problem);
    }

    /// Has the subject answer for a module that nobody has: the test that needs it has failed.
    pub(crate) fn lacks(&mut self, lack: &Lack, more: &str) {
        self.lack = None;
        self.outcomes.insert(lack.test.clone(), Outcome::Failed);
        // go says at the import that it must not download anything. That is how tests are run and
        // nobody's mistake, but people would be shown it as the reason.
        let lines = self.output.bytes.split_inclusive(|b| *b == b'\n');
        let lines = lines.filter(|line| !line.windows(OFFLINE.len()).any(|w| w == OFFLINE));
        self.output.bytes = lines.flatten().copied().collect();
        self.remarks
            .push(format!("FAILED {}\n{}.\n{more}", lack.test, lack.named()));
    }

    /// Leaves open whether the subject builds with its own go.mod. The rest is as good as ever.
    pub(crate) fn does_not_tell(&mut self) {
        self.lack = None;
        self.own_go_mod = false;
    }

    /// Whether it ended before its tests did.
    pub(crate) fn was_cut_short(&self) -> bool {
        matches!(self.problem, Some(Problem::Timeout | Problem::Exited(_)))
    }

    /// Whether a test has failed, or something else is wrong with it.
    pub(crate) fn has_failed(&self) -> bool {
        self.count(Outcome::Failed) > 0
    }

    pub(crate) fn count(&self, outcome: Outcome) -> usize {
        self.outcomes.values().filter(|o| **o == outcome).count()
    }

    /// At least one test was executed and every executed one passed.
    pub(crate) fn passed(&self) -> bool {
        self.problem.is_none()
            && self.lack.is_none()
            && !self.has_failed()
            && self.count(Outcome::Passed) > 0
    }
}

impl Sandbox {
    /// Downloads what the target's tests need, for frameworks whose tests need something. None
    /// of the target's code is run. What cannot be had shows when the tests are run.
    pub(crate) async fn fetch(
        &self,
        target: Target<'_>,
        limit: Duration,
    ) -> Result<Fetched, AdapterError> {
        if target.tests.framework() == Framework::PythonUnittest {
            return Ok(Fetched::default());
        }
        let (report, exit, output) = self.start(Mode::Fetch, target, limit).await?;
        let output = String::from_utf8_lossy(&output.bytes);
        let lines = output.lines().filter(|l| {
            // What went well.
            !l.starts_with("go: downloading ") && !l.starts_with("go: finding ")
        });
        let output = end_of(&lines.collect::<Vec<_>>().join("\n"), 4_000);
        let missing = report.missing;
        match exit {
            Some(_) if !report.timeout => Ok(Fetched {
                missing,
                said: output,
            }),
            _ => Err(AdapterError::Fetching {
                limit,
                missing,
                output,
            }),
        }
    }

    /// How long listing may take if there is `left` for it. Where the tests are not built for it,
    /// it takes no longer than a run may.
    pub(crate) fn listing_limit(&self, framework: Framework, left: Duration) -> Duration {
        match framework {
            Framework::PythonUnittest => self.timeout,
            Framework::GoTest => left,
        }
    }

    /// Tells which tests the target has. `limit` is what there is for frameworks that build them
    /// for that, see [`Self::listing_limit`]. `fetched` is what is known of modules that it may lack.
    pub(crate) async fn list(
        &self,
        target: Target<'_>,
        limit: Duration,
        fetched: &[Missing],
    ) -> Result<Listing, AdapterError> {
        let limit = self.listing_limit(target.tests.framework(), limit);
        let (mut report, exit, output) = self.start(Mode::List, target, limit).await?;
        let output = text(&output);
        if let Some(lack) = report.lack.take().filter(|_| report.violation.is_none()) {
            let lack = lack.explained_by(fetched);
            return Err(AdapterError::Lacking { lack, output });
        }
        let late = report.violation.is_none() && (report.timeout || exit.is_none());
        let why = match (report.violation, report.done, exit) {
            (None, true, _) => {
                tracing::debug!("the tests were listed: {}", end_of(&output, TAIL));
                return Ok(Listing {
                    tests: report.discovered.unwrap_or_default().into_iter().collect(),
                    broken: report.broken,
                    alone: report.alone,
                    seen: report.seen,
                });
            }
            (Some(why), ..) => why,
            (None, false, Some(status)) if !late => status,
            (None, false, _) => format!("not done after {} s", limit.as_secs()),
        };
        Err(AdapterError::Listing { why, late, output })
    }

    /// Runs the target's tests once.
    pub(crate) async fn run(
        &self,
        target: Target<'_>,
        declared: &BTreeSet<String>,
    ) -> Result<Run, AdapterError> {
        let (mut report, exit, output) = self.start(Mode::Run, target, self.timeout).await?;
        // With the old behaviour on, nothing is gone.
        if report.uses_gone.is_some() && target.old_path == OnOff::On {
            report.violation = Some("nothing of the provider's is gone".into());
        }
        Ok(Run {
            output,
            ..Run::judge(report, exit, declared, target.options.own_go_mod)
        })
    }

    /// Runs the adapter. The second value is the exit status, `None` after a timeout.
    pub(crate) async fn start(
        &self,
        mode: Mode,
        target: Target<'_>,
        limit: Duration,
    ) -> Result<(Report, Option<String>, Captured), AdapterError> {
        // A short name, as the paths of sockets that tests in Go make in there have to be short, see
        // [`Go::environment`].
        let private = short_name("a").tempdir_in(&self.work_dir)?;
        let mut command = match target.tests.framework() {
            Framework::PythonUnittest => self.python_command(mode, target, private.path())?,
            Framework::GoTest => self.go_command(mode, target, private.path(), limit).await?,
        };
        let mut token = [0u8; 16];
        getrandom::getrandom(&mut token).map_err(io::Error::other)?;
        let token = hex::encode(token);
        command
            .current_dir(target.subject)
            .env("MAS_FIXTURE_DIR", target.fixture)
            .env("MAS_OLD_PATH", on_off(target.old_path));
        let finished = process::run(
            &mut command,
            &[target.subject, target.fixture, private.path()],
            format!("{token}\n").as_bytes(),
            limit,
            REPORT_LIMIT,
            self.log_limit,
        )
        .await?;
        let mut report = Report::read(&finished.stdout.bytes, &token);
        if finished.stdout.truncated {
            report.violation = Some("the report is too long".into());
        }
        if target.tests.framework() == Framework::GoTest {
            self.note(std::mem::take(&mut report.notes));
        } else if report.is_about_go() {
            report.violation = Some("it has events that this adapter does not know".into());
        }
        let exit = finished.status.map(|s| s.to_string());
        if !report.ready {
            return Err(AdapterError::NotStarted {
                late: exit.is_none(),
                status: exit.unwrap_or_else(|| "timeout".into()),
                output: text(&finished.stderr),
            });
        }
        Ok((report, exit, finished.stderr))
    }

    fn note(&self, notes: Vec<String>) {
        let mut all = self.notes.lock().unwrap_or_else(PoisonError::into_inner);
        for note in notes {
            if all.known.insert(note.clone()) {
                all.new.push(note);
            }
        }
    }

    /// What there is to tell whoever runs this about their settings, each once.
    pub(crate) fn new_notes(&self) -> Vec<String> {
        let mut all = self.notes.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut all.new)
    }

    fn python_command(
        &self,
        mode: Mode,
        target: Target<'_>,
        private: &Path,
    ) -> Result<Command, AdapterError> {
        let missing = |name: &PathBuf| AdapterError::NoPython(name.clone());
        let python = self.python.as_ref().map_err(missing)?;
        // Written afresh each time, as earlier tests may have changed an old copy.
        let script = private.join("python_unittest.py");
        std::fs::write(&script, PYTHON_UNITTEST)?;
        // Without one, Python looks up that of the user.
        std::fs::create_dir(private.join("home"))?;
        let mut command = Command::new(python);
        command
            .args(["-I", "-B"])
            .arg(&script)
            .arg(if mode == Mode::Run { "run" } else { "list" })
            .arg(target.tests.dir().as_str())
            .env_clear()
            .envs(&self.env)
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PATH", &self.path);
        Ok(command)
    }

    async fn go_command(
        &self,
        mode: Mode,
        target: Target<'_>,
        private: &Path,
        limit: Duration,
    ) -> Result<Command, AdapterError> {
        let mut adapter = self.go_adapter.lock().await;
        let changed = |a: &GoAdapter| {
            !std::fs::read(&a.program).is_ok_and(|now| Digest::of_bytes(now) == a.digest)
        };
        if adapter.as_ref().map_or(true, changed) {
            let go = Go::find(&self.go, &self.work_dir).await?;
            let dir = tempfile::Builder::new()
                .prefix("mas-go-adapter-")
                .tempdir_in(&self.work_dir)?;
            let program = go.build_adapter(dir.path()).await?;
            *adapter = Some(GoAdapter {
                digest: Digest::of_bytes(std::fs::read(&program)?),
                go,
                program,
                _dir: dir,
            });
        }
        let Some(adapter) = adapter.as_ref() else {
            return Err(io::Error::other("there is no adapter for Go").into());
        };
        let mut command = Command::new(&adapter.program);
        command.args(adapter.go.arguments(
            mode,
            target.tests.dir().as_str(),
            limit,
            &target.options,
        ));
        match mode {
            // It runs programs like git with what they need to get at private modules, but no
            // code of a repository. What decides which modules are needed is as for the tests.
            Mode::Fetch => {
                let ours = std::env::vars_os().filter(|(name, _)| is_ours(name));
                for (name, _) in ours {
                    command.env_remove(name);
                }
                command.envs(&self.env).envs(&self.go_env);
            }
            Mode::List | Mode::Run => {
                command.env_clear().envs(&self.env);
            }
        }
        command.envs(adapter.go.environment(mode, &self.path, private)?);
        Ok(command)
    }
}

/// For directories whose paths should be hardly longer than those of their parents. Another name is
/// tried if one is taken.
pub(crate) fn short_name(prefix: &str) -> tempfile::Builder<'_, '_> {
    let mut dir = tempfile::Builder::new();
    dir.prefix(prefix).rand_bytes(3);
    dir
}

/// Settings of MultiAgentSpaces, which may be secret.
fn is_ours(name: &OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b"MAS_")
}

fn on_off(v: OnOff) -> &'static str {
    match v {
        OnOff::On => "on",
        OnOff::Off => "off",
    }
}

/// All that was printed.
pub(crate) fn text(output: &Captured) -> String {
    let mut text = String::from_utf8_lossy(&output.bytes).into_owned();
    if output.truncated {
        text.push_str("\n[output truncated]");
    }
    text
}

/// The last characters of a text, at most `most`.
pub(crate) fn end_of(text: &str, most: usize) -> String {
    let text = text.trim_end();
    let skip = text.chars().count().saturating_sub(most);
    text.chars().skip(skip).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(lines: &[&str]) -> Report {
        let text: String = lines
            .iter()
            .map(|l| format!("{{\"token\":\"t\",{l}}}\n"))
            .collect();
        Report::read(text.as_bytes(), "t")
    }

    const READY: &str = r#""event":"ready""#;
    const FOUND: &str = r#""event":"discovered","tests":["a","b"]"#;
    const A_STARTS: &str = r#""event":"start","test":"a""#;
    const A_OK: &str = r#""event":"result","test":"a","outcome":"passed""#;
    const B_OK: &str = r#""event":"result","test":"b","outcome":"passed""#;
    const A_BAD: &str = r#""event":"result","test":"a","outcome":"failed""#;
    const DONE: &str = r#""event":"done""#;

    fn judge(lines: &[&str]) -> Run {
        judge_with(lines, OwnGoMod::Skip)
    }

    fn judge_with(lines: &[&str], own: OwnGoMod<'_>) -> Run {
        let declared = ["a", "b"].map(String::from).into();
        let exit = Some("exit status: 0".into());
        Run::judge(report(lines), exit, &declared, own)
    }

    #[test]
    fn a_complete_report_passes_and_the_worst_result_counts() {
        assert!(judge(&[READY, FOUND, A_OK, B_OK, DONE]).passed());
        for order in [[A_OK, A_BAD], [A_BAD, A_OK]] {
            let run = judge(&[READY, FOUND, order[0], order[1], B_OK, DONE]);
            assert!(!run.passed());
            assert_eq!(run.problem, None);
            assert_eq!(run.outcomes["a"], Outcome::Failed);
        }
    }

    #[test]
    fn a_failed_import_fails_what_was_declared_in_the_module() {
        let judge = |declared: &[&str], found: &str, outcome: &str| {
            let declared = declared.iter().map(|t| t.to_string()).collect();
            let lines = [
                READY.to_owned(),
                format!(r#""event":"discovered","tests":["{found}"]"#),
                format!(r#""event":"result","test":"{found}","outcome":"{outcome}""#),
                DONE.to_owned(),
            ];
            Run::judge(
                report(&lines.each_ref().map(|l| l.as_str())),
                None,
                &declared,
                OwnGoMod::Skip,
            )
        };
        let import = "unittest.loader._FailedTest.p.x";
        let run = judge(&["p.x.T.a", "p.x.T.b"], import, "failed");
        assert_eq!(run.problem, None);
        assert_eq!(run.count(Outcome::Failed), 2);
        assert!(run.outcomes.contains_key("p.x.T.a"));

        // Not if others are missing too, or nothing is known of the module.
        let run = judge(&["p.x.T.a", "p.xy.T.b"], import, "failed");
        assert_eq!(run.problem, Some(Problem::DeclaredTests));
        let run = judge(&["p.y.T.a"], import, "failed");
        assert_eq!(run.problem, Some(Problem::DeclaredTests));
        // Nor does it help to pass under that name, or to be declared.
        let run = judge(&["p.x.T.a"], import, "passed");
        assert_eq!(run.problem, Some(Problem::DeclaredTests));
        let run = judge(&[import], import, "failed");
        assert_eq!((run.problem, run.outcomes[import]), (None, Outcome::Failed));
    }

    /// A module without packages has nothing for `go vet`. One that has lost them has to miss it.
    #[test]
    fn only_the_first_package_brings_a_test_that_is_not_declared() {
        let judge = |declared: &[&str], found: &[&str]| {
            let result = |t: &&str| format!(r#""event":"result","test":"{t}","outcome":"passed""#);
            let results: Vec<_> = found.iter().map(result).collect();
            let found = format!(r#""event":"discovered","tests":{found:?}"#);
            let mut lines = vec![READY, &found];
            lines.extend(results.iter().map(String::as_str));
            lines.push(DONE);
            let declared = declared.iter().map(|t| (*t).to_owned()).collect();
            let exit = Some("exit status: 0".into());
            Run::judge(report(&lines), exit, &declared, OwnGoMod::Skip)
        };
        for (declared, found, is_fine) in [
            (&[COMPILES][..], &[COMPILES][..], true),
            (&[COMPILES], &[COMPILES, TESTS_COMPILE], true),
            (&[COMPILES], &[COMPILES, TESTS_COMPILE, "a"], false),
            (&[COMPILES], &[TESTS_COMPILE], false),
            (&[COMPILES, TESTS_COMPILE], &[COMPILES], false),
            (&[COMPILES, "a"], &[COMPILES, TESTS_COMPILE, "a"], false),
            (&["a"], &["a", TESTS_COMPILE], false),
        ] {
            let run = judge(declared, found);
            assert_eq!(run.passed(), is_fine, "{declared:?} {found:?}");
            let problem = (!is_fine).then_some(Problem::DeclaredTests);
            assert_eq!(run.problem, problem, "{declared:?} {found:?}");
        }
    }

    /// The check that no kit declares has to be there if the base has passed it, may be there if
    /// not, and is not to be there if nobody asked.
    #[test]
    fn one_test_can_come_on_top_of_the_declared_ones() {
        let found = format!(r#""event":"discovered","tests":["a","b","{OWN_GO_MOD}"]"#);
        let result =
            |outcome| format!(r#""event":"result","test":"{OWN_GO_MOD}","outcome":"{outcome}""#);
        let (good, bad) = (result("passed"), result("failed"));
        let base = |answer| Alone {
            answer,
            text: String::new(),
            outside: Vec::new(),
            vendor_differs: false,
        };
        let (yes, no, unknown) = (base(Answer::Yes), base(Answer::No), base(Answer::Unknown));
        let with = [READY, &found, A_OK, B_OK, &good, DONE];
        let without = [READY, FOUND, A_OK, B_OK, DONE];
        let missing = Some(Problem::DeclaredTests);
        for (base, lines, own_go_mod, problem) in [
            (OwnGoMod::Compare(&yes), &with[..], true, None),
            (OwnGoMod::Compare(&yes), &without, true, missing.clone()),
            (OwnGoMod::Compare(&no), &with, true, None),
            (OwnGoMod::Compare(&no), &without, false, None),
            (OwnGoMod::Compare(&unknown), &without, false, None),
            (OwnGoMod::Skip, &with, false, missing.clone()),
            (OwnGoMod::Skip, &without, false, None),
        ] {
            let run = judge_with(lines, base);
            assert_eq!((run.own_go_mod, run.problem), (own_go_mod, problem));
        }
        let run = judge_with(
            &[READY, &found, A_OK, B_OK, &bad, DONE],
            OwnGoMod::Compare(&unknown),
        );
        assert_eq!(run.problem, None);
        assert!(!run.passed());
        // Not in the place of another.
        let found = found.replace(r#","b""#, "");
        let run = judge_with(&[READY, &found, A_OK, &good, DONE], OwnGoMod::Compare(&yes));
        assert_eq!(run.problem, missing);
    }

    #[test]
    fn a_report_can_say_more_for_people() {
        let why = r#""event":"why","tests":["a"],"text":"no \u001b""#;
        let run = judge(&[READY, FOUND, A_BAD, why, B_OK, DONE]);
        assert_eq!(run.why, [(vec!["a".to_owned()], "no \u{1b}".to_owned())]);
        assert_eq!(run.problem, None);
        let other = why.replace("[\"a\"]", "[\"a\",\"c\"]");
        let run = judge(&[READY, FOUND, A_BAD, &other, B_OK, DONE]);
        assert!(matches!(run.problem, Some(Problem::Report(_))));

        let broken =
            r#""event":"broken","text":"a.go:1:2: no","compiles":false,"tests_unknown":false,
            "alone":"yes""#
                .replace('\n', "");
        let alone = r#""event":"alone","answer":"no","text":"x","outside":[],
            "vendor_differs":false"#
            .replace('\n', "");
        let seen = r#""event":"seen","ignored":["x_test.go"],"left_out":[],"nested":["e2e"],
            "hopeless":["y_test.go:1:1: no"],"reaches_provider":false"#
            .replace('\n', "");
        let listed = report(&[READY, FOUND, &broken, &alone, &seen, DONE]);
        assert!(listed.done && listed.violation.is_none());
        let is_broken = listed.broken.unwrap();
        assert_eq!(is_broken.text, "a.go:1:2: no");
        assert_eq!(is_broken.alone, Some(Answer::Yes));
        assert!(!is_broken.compiles && !is_broken.tests_unknown);
        assert_eq!(listed.alone.unwrap().answer, Answer::No);
        assert_eq!(listed.seen.ignored, ["x_test.go"]);
        assert_eq!(listed.seen.hopeless, ["y_test.go:1:1: no"]);
        assert_eq!(listed.seen.nested, ["e2e"]);
        assert_eq!(listed.seen.reaches_provider, Some(false));
        for early in [&broken, &alone, &seen, why] {
            assert!(report(&[READY, early]).violation.is_some(), "{early}");
        }
    }

    const NOTE: &str = r#""event":"note","text":"GOFLAGS is not used""#;

    #[test]
    fn a_note_can_come_at_any_time_and_changes_nothing() {
        let run = judge(&[READY, NOTE, FOUND, A_OK, NOTE, B_OK, NOTE, DONE]);
        assert!(run.passed());
        assert!(report(&[NOTE]).violation.is_some());
        assert_eq!(report(&[READY, NOTE]).notes, ["GOFLAGS is not used"]);
    }

    fn missing(test: &str, modules: &str) -> String {
        format!(r#""event":"missing","test":{test},"modules":[{modules}]"#)
    }
    const DEP: &str = r#"{"module":"example.com/dep","version":"v1.0.0","reason":null}"#;

    #[test]
    fn what_fetching_cannot_get_is_only_told() {
        let gone = DEP.replace("null", "\"no-such-version\"");
        let hidden = DEP.replace("null", "\"unavailable\"").replace("dep", "own");
        let none = r#""event":"discovered","tests":[]"#;
        let all = [missing("null", &gone), missing("null", &hidden)];
        let fetched = report(&[READY, &all[0], NOTE, &all[1], none, DONE]);
        assert!(fetched.done && fetched.violation.is_none() && fetched.lack.is_none());
        let reasons: Vec<_> = fetched.missing.iter().map(|m| m.reason).collect();
        let (gone, hidden) = (Absence::NoSuchVersion, Absence::Unavailable);
        assert_eq!(reasons, [Some(gone), Some(hidden)]);
        // Of a run that would have to say what it matters for.
        assert!(report(&[READY, none, &all[0]]).violation.is_some());

        // That names what a run lacks, which does not know why.
        let lack = Lack {
            test: COMPILES.into(),
            modules: vec![serde_json::from_str(DEP).unwrap()],
        };
        assert!(!lack.is_nowhere());
        let lack = lack.explained_by(&fetched.missing);
        assert!(lack.is_nowhere());
        let says = "example.com/dep v1.0.0: the version does not exist, as far as";
        assert!(lack.to_string().contains(says), "{lack}");
        let mut both = lack.clone();
        both.modules.push(fetched.missing[1].clone());
        assert!(!both.is_nowhere());
        assert!(both
            .to_string()
            .contains("; example.com/own v1.0.0: it could not be"));
        // Nor is it if nobody knows which it is.
        both.modules.clear();
        assert!(!both.is_nowhere());
        assert!(both.to_string().contains("nobody can tell here which"));
    }

    /// Whoever wrote go.mod wrote these names.
    #[test]
    fn a_reason_is_never_long_and_stays_on_its_line() {
        let module = |n: usize| Missing {
            module: format!("example.com/{n}\n{}", "x".repeat(5_000)),
            version: format!("v1.0.0-{}", "y".repeat(5_000)),
            reason: None,
        };
        let lack = Lack {
            test: OWN_GO_MOD.into(),
            modules: (0..50).map(module).collect(),
        };
        let says = lack.to_string();
        assert!(
            !says.contains('\n') && says.contains("and 47 more"),
            "{says}"
        );
        assert!(says.len() < 2_000, "{}", says.len());
    }

    #[test]
    fn a_run_that_lacks_a_module_has_not_passed_and_not_failed() {
        let id = |test: &str| format!("{test:?}");
        // The rest of the report is there.
        let base = Alone {
            answer: Answer::Yes,
            text: String::new(),
            outside: Vec::new(),
            vendor_differs: false,
        };
        let own = OwnGoMod::Compare(&base);
        let found = format!(r#""event":"discovered","tests":["a","b","{OWN_GO_MOD}"]"#);
        let lacks = missing(&id(OWN_GO_MOD), DEP);
        let run = || judge_with(&[READY, &found, A_OK, B_OK, &lacks, DONE], own);
        let mut open = run();
        assert_eq!((&open.problem, open.has_failed()), (&None, false));
        assert!(!open.passed());
        let lack = open.lack.clone().unwrap();
        assert_eq!(lack.test, OWN_GO_MOD);
        open.does_not_tell();
        assert!(open.passed() && !open.own_go_mod);
        let mut failed = run();
        failed.lacks(&lack, "So.");
        assert!(!failed.passed() && failed.own_go_mod && !failed.was_cut_short());
        assert_eq!(failed.outcomes[OWN_GO_MOD], Outcome::Failed);
        assert_eq!(failed.count(Outcome::Failed), 1);

        // Or it ends there, perhaps before anybody knows which tests there are.
        for test in [COMPILES, TESTS_COMPILE] {
            let lacks = missing(&id(test), "");
            for lines in [&[READY, FOUND, A_OK, &lacks][..], &[READY, &lacks]] {
                let mut run = judge(lines);
                assert_eq!((&run.problem, run.has_failed()), (&None, false));
                assert!(!run.passed());
                let lack = run.lack.clone().unwrap();
                run.lacks(&lack, "So.");
                let failed: Vec<_> = run
                    .outcomes
                    .iter()
                    .filter(|o| *o.1 == Outcome::Failed)
                    .collect();
                assert_eq!(failed, [(&test.to_owned(), &Outcome::Failed)]);
            }
        }

        // It is not a way around the rest.
        let result = |test: &str| format!(r#""event":"result","test":"{test}","outcome":"passed""#);
        let own_ok = result(OWN_GO_MOD);
        let ends = missing(&id(COMPILES), DEP);
        let other = missing(&id("a"), DEP);
        for bad in [
            vec![READY, FOUND, A_OK, B_OK, &lacks, DONE],
            vec![READY, &found, A_OK, B_OK, &own_ok, &lacks, DONE],
            vec![READY, &found, A_OK, B_OK, &lacks, &own_ok, DONE],
            vec![READY, &found, A_OK, B_OK, &lacks, &lacks, DONE],
            vec![READY, &found, A_OK, B_OK, &ends, DONE],
            vec![READY, &found, B_OK, &other, DONE],
            vec![&lacks],
        ] {
            let run = judge_with(&bad, own);
            assert!(matches!(run.problem, Some(Problem::Report(_))), "{bad:?}");
            assert!(run.lack.is_none() && run.has_failed());
        }
        // Other tests have to have a result, and to be there.
        let run = judge_with(&[READY, &found, A_OK, &lacks, DONE], own);
        assert!(matches!(run.problem, Some(Problem::Report(_))));
        let less = found.replace(r#","b""#, "");
        let run = judge_with(&[READY, &less, A_OK, &lacks, DONE], own);
        assert_eq!(run.problem, Some(Problem::DeclaredTests));
    }

    #[test]
    fn only_tests_can_be_told_to_use_what_is_gone() {
        let found = format!(r#""event":"discovered","tests":["{COMPILES}","{TESTS_COMPILE}"]"#);
        let result =
            |test, outcome| format!(r#""event":"result","test":"{test}","outcome":"{outcome}""#);
        let uses = r#""event":"uses_gone","text":"a_test.go:1:2: undefined: prov.Old""#;
        let declared = [COMPILES, TESTS_COMPILE].map(String::from).into();
        let judge = |code, tests| {
            let lines = [
                READY,
                &found,
                &result(COMPILES, code),
                &result(TESTS_COMPILE, tests),
                uses,
                DONE,
            ];
            Run::judge(report(&lines), None, &declared, OwnGoMod::Skip)
        };
        let run = judge("passed", "failed");
        assert_eq!(run.problem, None);
        assert!(run.uses_gone.is_some() && !run.passed());
        for (code, tests) in [
            ("failed", "failed"),
            ("passed", "passed"),
            ("failed", "passed"),
        ] {
            let run = judge(code, tests);
            assert!(matches!(run.problem, Some(Problem::Report(_))));
            assert!(run.uses_gone.is_none());
        }
    }

    /// The code under test could say so itself, and its request would be given back for ever.
    #[test]
    fn an_adapter_for_python_has_nothing_to_say_of_modules() {
        let found = format!(r#""event":"discovered","tests":["{COMPILES}"]"#);
        for line in [
            &missing("null", DEP),
            &missing(&format!("{COMPILES:?}"), DEP),
            NOTE,
        ] {
            assert!(report(&[READY, line]).is_about_go(), "{line}");
        }
        assert!(!report(&[READY, &found, DONE]).is_about_go());
    }

    /// The compiler's lines are all that there is to see, so that nobody takes what the change
    /// removes for what was broken before.
    #[test]
    fn what_was_broken_before_has_failed_for_that_reason_alone() {
        let broken = |compiles, alone| Broken {
            text: "a.go:1:2: no".into(),
            compiles,
            tests_unknown: false,
            alone,
        };
        let was = TestExecution::BROKEN;
        let alone = TestExecution::BUILDS_ALONE;
        for (broken, passed, failed, says) in [
            (broken(false, None), &[][..], &[was][..], None),
            (broken(false, Some(Answer::Unknown)), &[], &[was], None),
            (
                broken(false, Some(Answer::Yes)),
                &[alone],
                &[was],
                Some("everything is in order"),
            ),
            (
                broken(false, Some(Answer::No)),
                &[],
                &[was, alone],
                Some("it is no better"),
            ),
            (broken(true, None), &[COMPILES], &[was], None),
            (
                broken(true, Some(Answer::Yes)),
                &[COMPILES, alone],
                &[was],
                Some("everything is in order"),
            ),
        ] {
            let run = Run::of_broken(&broken);
            assert!(!run.passed() && !run.was_cut_short());
            let with = |outcome| -> Vec<&str> {
                let all = run.outcomes.iter().filter(|(_, o)| **o == outcome);
                all.map(|(id, _)| id.as_str()).collect()
            };
            assert_eq!(with(Outcome::Passed), passed);
            assert_eq!(with(Outcome::Failed), failed);
            assert_eq!(run.output.bytes, b"a.go:1:2: no");
            assert_eq!(run.remarks.len(), usize::from(says.is_some()));
            assert!(says.map_or(true, |says| run.remarks[0].contains(says)));
        }
    }

    #[test]
    fn a_timeout_that_the_framework_noticed_is_one() {
        let run = judge(&[READY, FOUND, A_STARTS, r#""event":"timeout""#]);
        assert_eq!(run.problem, Some(Problem::Timeout));
        assert!(run.outcomes.contains_key(&interrupted("a")));
        assert_eq!(run.outcomes["mas-runner:timeout"], Outcome::Failed);
    }

    #[test]
    fn incomplete_and_impossible_reports_never_pass() {
        let run = judge(&[READY, FOUND, A_STARTS]);
        assert_eq!(run.outcomes[&interrupted("a")], Outcome::Failed);
        assert_eq!(run.outcomes["mas-runner:exited"], Outcome::Failed);
        assert!(!run.outcomes.contains_key("b"));

        let run = judge(&[READY, FOUND, A_OK, B_OK]);
        assert_eq!(run.outcomes["mas-runner:exited"], Outcome::Failed);

        let other = r#""event":"result","test":"c","outcome":"passed""#;
        for bad in [
            vec![READY, FOUND, A_OK, DONE],
            vec![READY, FOUND, A_OK, B_OK, other, DONE],
            vec![READY, FOUND, A_OK, B_OK, DONE, A_OK],
            vec![READY, FOUND, FOUND, A_OK, B_OK, DONE],
            vec![READY, FOUND, A_STARTS, A_STARTS, A_OK, B_OK, DONE],
            vec![READY, DONE],
            vec![READY, r#""event":"discovered","tests":["a"]"#, A_OK, DONE],
            vec![READY, FOUND, A_OK, B_OK, r#""event":"timeout""#, DONE],
        ] {
            let run = judge(&bad);
            assert!(!run.passed(), "{bad:?}");
            assert!(run.count(Outcome::Failed) > 0, "{bad:?}");
        }
        assert!(
            Report::read(b"{\"token\":\"x\",\"event\":\"ready\"}\n", "t")
                .violation
                .is_some()
        );
    }
}
