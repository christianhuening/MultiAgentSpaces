//! Framework adapters: listing and running the tests of a checkout, and judging the report
//! of a run.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mas_go::{Alone, Answer, Go, GoError, Mode, Options, OwnGoMod, OWN_GO_MOD};
use mas_trust::{Digest, OnOff, TestExecution};
use mas_vocab::{Framework, TestFiles};
use serde::Deserialize;
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::process::{self, Captured};

const REPORT_LIMIT: usize = 16 * 1024 * 1024;
/// Most characters of what was printed that a reason ends with.
const TAIL: usize = 600;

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
    /// The compiler's messages, if it does not compile. Only for Go.
    pub(crate) broken: Option<String>,
    /// How it builds without the provider's checkout, if [`OwnGoMod::Ask`] asked for that.
    pub(crate) alone: Option<Alone>,
    pub(crate) seen: Seen,
}

/// What listing notices about tests in Go, for people.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct Seen {
    /// Files with tests that build constraints leave out.
    pub(crate) ignored: Vec<String>,
    /// Those in packages whose tests the realm leaves out.
    pub(crate) left_out: Vec<String>,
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
        "the modules that the tests need could not be fetched within {} s; the log of whoever \
         tried says more",
        .limit.as_secs()
    )]
    Fetching { limit: Duration, output: String },
    #[error("the test adapter did not start ({status}): {}", end_of(.output, TAIL))]
    NotStarted {
        status: String,
        /// There was no time left.
        late: bool,
        output: String,
    },
    #[error("the tests cannot be listed ({why}): {}", end_of(.output, TAIL))]
    Listing {
        why: String,
        /// There was no time left.
        late: bool,
        output: String,
    },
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
#[serde(tag = "event", rename_all = "lowercase")]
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
    /// A listing found that the subject does not compile.
    Broken {
        text: String,
    },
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
    broken: Option<String>,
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
        if self.done || self.timeout {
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
                self.outcomes
                    .entry(test)
                    .and_modify(|o| *o = outcome.max(*o))
                    .or_insert(outcome);
            }
            Event::Why { tests, text } => {
                tests.iter().try_for_each(known)?;
                self.why.push((tests, text));
            }
            Event::Broken { text } if self.discovered.is_some() => self.broken = Some(text),
            Event::Alone(alone) if self.discovered.is_some() => self.alone = Some(alone),
            Event::Seen(seen) if self.discovered.is_some() => self.seen = seen,
            Event::Replaced { what } => return Err(format!("the tested code replaced {what}")),
            Event::Timeout => self.timeout = true,
            Event::Done if self.discovered.is_some() => self.done = true,
            _ => return Err("the events are out of order".into()),
        }
        Ok(())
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
    /// What went wrong apart from failing tests.
    pub(crate) problem: Option<Problem>,
    pub(crate) output: Captured,
}

/// Why a run does not count as passed whatever its tests say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Problem {
    /// The subject did not even compile before the change.
    Broken,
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
            Problem::Broken => f.write_str("it does not compile without the change either"),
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
            Problem::Broken => TestExecution::BROKEN,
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
    /// The verdict on a subject that did not compile before the change, `why` being what the
    /// compiler says. There is no use in running its tests: that they fail shows nothing.
    pub(crate) fn of_broken(why: &str) -> Self {
        let mut run = Run {
            outcomes: BTreeMap::new(),
            why: Vec::new(),
            own_go_mod: false,
            problem: None,
            output: Captured {
                bytes: why.into(),
                truncated: false,
            },
        };
        run.fail(Problem::Broken);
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
        let is_expected = |t: &String| declared.contains(t) || own_go_mod && t == OWN_GO_MOD;
        let mut outcomes = report.outcomes;
        let problem = if let Some(why) = report.violation {
            outcomes.clear();
            Some(Problem::Report(why))
        } else if !report.done {
            // The test it was in the middle of did not pass, but did not fail either.
            for test in report.started {
                if !outcomes.contains_key(&test) {
                    outcomes.insert(interrupted(&test), Outcome::Failed);
                }
            }
            let exit = exit.filter(|_| !report.timeout);
            Some(exit.map_or(Problem::Timeout, Problem::Exited))
        } else if discovered.iter().any(|t| !outcomes.contains_key(t)) {
            Some(Problem::Report("a test has no result".into()))
        } else if !discovered.iter().all(is_expected)
            || discovered.len() != declared.len() + usize::from(own_go_mod)
        {
            Some(Problem::DeclaredTests)
        } else {
            None
        };
        let mut run = Run {
            outcomes,
            why: report.why,
            own_go_mod,
            problem: None,
            output: Captured::default(),
        };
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

    /// Whether it ended before its tests did.
    pub(crate) fn was_cut_short(&self) -> bool {
        matches!(self.problem, Some(Problem::Timeout | Problem::Exited(_)))
    }

    pub(crate) fn count(&self, outcome: Outcome) -> usize {
        self.outcomes.values().filter(|o| **o == outcome).count()
    }

    /// At least one test was executed and every executed one passed.
    pub(crate) fn passed(&self) -> bool {
        self.problem.is_none()
            && self.count(Outcome::Failed) == 0
            && self.count(Outcome::Passed) > 0
    }
}

impl Sandbox {
    /// Downloads what the target's tests need, for frameworks whose tests need something. None
    /// of the target's code is run. What cannot be had shows when the tests are run.
    ///
    /// Returns what was said about it, which is not for everybody; see
    /// [`AdapterError::Fetching`].
    pub(crate) async fn fetch(
        &self,
        target: Target<'_>,
        limit: Duration,
    ) -> Result<String, AdapterError> {
        if target.tests.framework() == Framework::PythonUnittest {
            return Ok(String::new());
        }
        let (_, exit, output) = self.start(Mode::Fetch, target, limit).await?;
        let output = String::from_utf8_lossy(&output.bytes);
        let lines = output.lines().filter(|l| {
            // What went well.
            !l.starts_with("go: downloading ") && !l.starts_with("go: finding ")
        });
        let output = end_of(&lines.collect::<Vec<_>>().join("\n"), 4_000);
        match exit {
            Some(_) => Ok(output),
            None => Err(AdapterError::Fetching { limit, output }),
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
    /// for that, see [`Self::listing_limit`].
    pub(crate) async fn list(
        &self,
        target: Target<'_>,
        limit: Duration,
    ) -> Result<Listing, AdapterError> {
        let limit = self.listing_limit(target.tests.framework(), limit);
        let (report, exit, output) = self.start(Mode::List, target, limit).await?;
        let output = text(&output);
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
        let (report, exit, output) = self.start(Mode::Run, target, self.timeout).await?;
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
        let private = tempfile::Builder::new()
            .prefix("mas-adapter-")
            .tempdir_in(&self.work_dir)?;
        let mut command = match target.tests.framework() {
            Framework::PythonUnittest => self.python_command(mode, target, private.path())?,
            Framework::GoTest => self.go_command(mode, target, private.path(), limit).await?,
        };
        let mut token = [0u8; 16];
        getrandom::getrandom(&mut token).map_err(io::Error::other)?;
        let token = hex::encode(token);
        command
            .current_dir(target.subject)
            .env("MAS_OLD_PATH", on_off(target.old_path));
        let finished = process::run(
            &mut command,
            ("MAS_FIXTURE_DIR", target.fixture.into()),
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

        let broken = r#""event":"broken","text":"a.go:1:2: no""#;
        let alone = r#""event":"alone","answer":"no","text":"x","outside":[],
            "vendor_differs":false"#
            .replace('\n', "");
        let seen = r#""event":"seen","ignored":["x_test.go"],"left_out":[],"hopeless":["y_test.go:1:1: no"],
            "reaches_provider":false"#
            .replace('\n', "");
        let listed = report(&[READY, FOUND, broken, &alone, &seen, DONE]);
        assert!(listed.done && listed.violation.is_none());
        assert_eq!(listed.broken.as_deref(), Some("a.go:1:2: no"));
        assert_eq!(listed.alone.unwrap().answer, Answer::No);
        assert_eq!(listed.seen.ignored, ["x_test.go"]);
        assert_eq!(listed.seen.hopeless, ["y_test.go:1:1: no"]);
        assert_eq!(listed.seen.reaches_provider, Some(false));
        for early in [broken, &alone, &seen, why] {
            assert!(report(&[READY, early]).violation.is_some(), "{early}");
        }
    }

    /// The compiler's lines are all that there is to see, so that nobody takes what the change
    /// removes for what was broken before.
    #[test]
    fn what_was_broken_before_has_failed_for_that_reason_alone() {
        let run = Run::of_broken("a.go:1:2: no");
        assert!(!run.passed() && !run.was_cut_short());
        let failed: Vec<_> = run.outcomes.into_iter().collect();
        assert_eq!(failed, [(TestExecution::BROKEN.into(), Outcome::Failed)]);
        assert_eq!(run.output.bytes, b"a.go:1:2: no");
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
