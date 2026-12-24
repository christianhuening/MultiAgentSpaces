//! Framework adapters: listing and running the tests of a checkout, and judging the report
//! of a run.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mas_trust::{OnOff, TestExecution};
use mas_vocab::RelPath;
use serde::Deserialize;
use tokio::process::Command;

use crate::process::{self, Captured};

const REPORT_LIMIT: usize = 16 * 1024 * 1024;

/// The Python program that lists and runs `unittest` tests for the runner, for others who
/// want to see what the runner will see. How to talk to it is said at its beginning.
pub fn python_unittest() -> &'static str {
    include_str!("python_unittest.py")
}

/// A test framework the runner has an adapter for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Framework {
    PythonUnittest,
}

impl Framework {
    pub(crate) fn named(name: &str) -> Option<Self> {
        (name == "python-unittest").then_some(Framework::PythonUnittest)
    }
}

/// How to start test processes.
#[derive(Debug, Clone)]
pub(crate) struct Sandbox {
    pub(crate) python: PathBuf,
    pub(crate) path: OsString,
    pub(crate) work_dir: PathBuf,
    pub(crate) timeout: Duration,
    pub(crate) log_limit: usize,
}

/// A checkout under test.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Target<'a> {
    pub(crate) framework: Framework,
    /// The checkout: a directory used for this one process only.
    pub(crate) subject: &'a Path,
    pub(crate) test_dir: &'a RelPath,
    /// The provider; the subject itself if it is its own.
    pub(crate) fixture: &'a Path,
    pub(crate) old_path: OnOff,
}

/// Why no report could be had at all, through no fault of the tests.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AdapterError {
    #[error("cannot run the test adapter: {0}")]
    Io(#[from] io::Error),
    #[error("the test adapter did not start ({status}): {output}")]
    NotStarted { status: String, output: String },
    #[error("the tests cannot be listed ({why}): {output}")]
    Listing { why: String, output: String },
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
    /// Code under test has replaced a part of the framework, which decides what passes.
    Replaced {
        what: String,
    },
    Done,
}

/// What the adapter reported.
#[derive(Debug, Default)]
struct Report {
    ready: bool,
    discovered: Option<BTreeSet<String>>,
    outcomes: BTreeMap<String, Outcome>,
    started: BTreeSet<String>,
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
        if self.done {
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
            Event::Replaced { what } => return Err(format!("the tested code replaced {what}")),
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
    /// What went wrong apart from failing tests.
    pub(crate) problem: Option<Problem>,
    pub(crate) output: Captured,
}

/// Why a run does not count as passed whatever its tests say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Problem {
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
const FAILED_IMPORT: &str = "unittest.loader._FailedTest.";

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
    fn judge(mut report: Report, exit: Option<String>, declared: &BTreeSet<String>) -> Self {
        report.attribute_failed_imports(declared);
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
            Some(exit.map_or(Problem::Timeout, Problem::Exited))
        } else if report
            .discovered
            .iter()
            .flatten()
            .any(|t| !outcomes.contains_key(t))
        {
            Some(Problem::Report("a test has no result".into()))
        } else if report.discovered.as_ref() != Some(declared) {
            Some(Problem::DeclaredTests)
        } else {
            None
        };
        let mut run = Run {
            outcomes,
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
    /// The ids of the tests in the target, sorted.
    pub(crate) async fn list(&self, target: Target<'_>) -> Result<Vec<String>, AdapterError> {
        let (report, exit, output) = self.start("list", target).await?;
        let why = match (report.violation, report.done, exit) {
            (None, true, _) => {
                return Ok(report.discovered.unwrap_or_default().into_iter().collect())
            }
            (Some(why), ..) => why,
            (None, false, Some(status)) => status,
            (None, false, None) => "timeout".into(),
        };
        Err(AdapterError::Listing {
            why,
            output: tail(&output),
        })
    }

    /// Runs the target's tests once.
    pub(crate) async fn run(
        &self,
        target: Target<'_>,
        declared: &BTreeSet<String>,
    ) -> Result<Run, AdapterError> {
        let (report, exit, output) = self.start("run", target).await?;
        Ok(Run {
            output,
            ..Run::judge(report, exit, declared)
        })
    }

    /// Runs the adapter. The second value is the exit status, `None` after a timeout.
    async fn start(
        &self,
        mode: &str,
        target: Target<'_>,
    ) -> Result<(Report, Option<String>, Captured), AdapterError> {
        let Framework::PythonUnittest = target.framework;
        // Written afresh each time, as earlier tests may have changed an old copy.
        let private = tempfile::Builder::new()
            .prefix("mas-adapter-")
            .tempdir_in(&self.work_dir)?;
        let script = private.path().join("python_unittest.py");
        std::fs::write(&script, python_unittest())?;
        let mut token = [0u8; 16];
        getrandom::getrandom(&mut token).map_err(io::Error::other)?;
        let token = hex::encode(token);

        let mut command = Command::new(&self.python);
        command
            .args(["-I", "-B"])
            .arg(&script)
            .args([mode, target.test_dir.as_str()])
            .current_dir(target.subject)
            .env_clear()
            .env("MAS_OLD_PATH", on_off(target.old_path))
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PATH", &self.path);
        let finished = process::run(
            &mut command,
            ("MAS_FIXTURE_DIR", target.fixture.into()),
            format!("{token}\n").as_bytes(),
            self.timeout,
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
                status: exit.unwrap_or_else(|| "timeout".into()),
                output: tail(&finished.stderr),
            });
        }
        Ok((report, exit, finished.stderr))
    }
}

fn on_off(v: OnOff) -> &'static str {
    match v {
        OnOff::On => "on",
        OnOff::Off => "off",
    }
}

/// The end of the output, short enough for a reason.
fn tail(output: &Captured) -> String {
    let text = String::from_utf8_lossy(&output.bytes);
    let text = text.trim_end();
    let skip = text.chars().count().saturating_sub(600);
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
        let declared = ["a", "b"].map(String::from).into();
        Run::judge(report(lines), Some("exit status: 0".into()), &declared)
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
