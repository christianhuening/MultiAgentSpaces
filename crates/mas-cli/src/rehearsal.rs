//! Runs tests once on somebody's own machine: those of a kit before it is published, and for
//! `mas doctor` those that the repositories have already.
//!
//! The runner refuses a kit whose tests are not exactly the declared ones, so they are
//! listed here by the very program that the runner lists them with.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use mas_runner::{interpreter, python_unittest};
use mas_trust::OnOff;
use mas_vocab::{pack_dir, unpack_archive, RelPath};
use nix::sys::signal::Signal;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::files::{private_temp_dir, random_token};
use crate::process::{command, signal_group};
use crate::text::block;
use crate::{Error, Result};

const LIMIT: Duration = Duration::from_secs(300);
/// Most bytes read from the report and from the log.
const MOST: u64 = 16 * 1024 * 1024;
/// How `unittest` names the test that stands for a module it could not import.
const FAILED_IMPORT: &str = "unittest.loader._FailedTest.";

/// What the tests did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Rehearsal {
    /// All tests, sorted.
    pub tests: Vec<String>,
    /// Those that failed.
    pub failed: Vec<String>,
    /// Those that were skipped.
    pub skipped: Vec<String>,
}

impl Rehearsal {
    /// Whether every test ran and passed.
    pub fn passed(&self) -> bool {
        self.failed.is_empty() && self.skipped.is_empty()
    }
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
    Ready,
    Discovered { tests: Vec<String> },
    Start {},
    Result { test: String, outcome: String },
    Done,
}

/// Puts the tests in `kit` into the checkout of a provider, in place of its own, and runs
/// them with the old behaviour switched on.
pub async fn rehearse(kit: &Path, checkout: &Path, test_dir: &RelPath) -> Result<Rehearsal> {
    let place = checkout.join(test_dir.as_str());
    if place.exists() {
        std::fs::remove_dir_all(&place).map_err(Error::io(&place))?;
    }
    let archive = pack_dir(kit).map_err(|e| Error::new(e.to_string()))?;
    unpack_archive(&archive, &place).map_err(|e| Error::new(e.to_string()))?;
    let hint = " A kit is published before the change exists: import the provider's module at \
                the top of the file, but look for what is new in it only within the tests. Or \
                name a checkout that has the change already with --against.";
    run(Path::new("python3"), checkout, test_dir, checkout, hint).await
}

/// Runs the tests that a checkout has itself, with the code in `provider` as the provider's,
/// like the runner does for a patch that changes nothing.
pub async fn own_tests(
    python: &Path,
    checkout: &Path,
    test_dir: &RelPath,
    provider: &Path,
) -> Result<Rehearsal> {
    run(python, checkout, test_dir, provider, "").await
}

/// `if_not_importable` is added to the message about test files that cannot be loaded.
async fn run(
    python: &Path,
    checkout: &Path,
    test_dir: &RelPath,
    provider: &Path,
    if_not_importable: &str,
) -> Result<Rehearsal> {
    let private = private_temp_dir(None, "mas-tests-")?;
    let script = private.path().join("python_unittest.py");
    std::fs::write(&script, python_unittest()).map_err(Error::io(&script))?;
    let token = random_token()?;
    let python = interpreter(python).unwrap_or_else(|| python.to_owned());
    let mut run = command(&python, ["-I", "-B"]);
    run.arg(&script)
        .args(["run", test_dir.as_str()])
        .current_dir(checkout)
        .env_clear()
        .env("MAS_OLD_PATH", on_off(OnOff::On))
        .env("MAS_FIXTURE_DIR", provider)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = std::env::var_os("PATH") {
        run.env("PATH", path);
    }
    let mut child = run.spawn().map_err(|e| {
        Error::new(format!(
            "cannot run {}, which tests need: {e}",
            python.display()
        ))
    })?;
    let leader = child.id();
    let (Some(mut stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(Error::new("cannot talk to python3"));
    };
    let (mut report, mut log) = (Vec::new(), Vec::new());
    let talk = async {
        // If it stops early, its report says so.
        let _ = stdin.write_all(format!("{token}\n").as_bytes()).await;
        drop(stdin);
        let (mut report_pipe, mut log_pipe) = (stdout.take(MOST), stderr.take(MOST));
        let read = tokio::join!(
            report_pipe.read_to_end(&mut report),
            log_pipe.read_to_end(&mut log)
        );
        read.0.and(read.1)?;
        child.wait().await
    };
    let ended = tokio::time::timeout(LIMIT, talk).await;
    // Also what the tests have started and left behind.
    if let Some(leader) = leader.filter(|_| !matches!(ended, Ok(Ok(_)))) {
        signal_group(leader, Signal::SIGKILL);
    }
    let log = String::from_utf8_lossy(&log);
    match ended {
        Err(_) => Err(Error::new(format!(
            "the tests did not finish within {} s; their output ends with:\n{}",
            LIMIT.as_secs(),
            tail(&log)
        ))),
        Ok(Err(e)) => Err(Error::new(format!("the tests could not be run: {e}"))),
        Ok(Ok(_)) => read_report(&report, &token)
            .ok_or_else(|| {
                Error::new(format!(
                    "the tests ended before their report was complete; their output ends with:\n{}",
                    tail(&log)
                ))
            })?
            .judge(&log, if_not_importable),
    }
}

/// `None` if it breaks off or is not one the adapter writes.
fn read_report(bytes: &[u8], token: &str) -> Option<Report> {
    let mut report = Report::default();
    for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let line: Line = serde_json::from_slice(line).ok()?;
        if line.token != token {
            return None;
        }
        match line.event {
            Event::Ready | Event::Start {} => {}
            Event::Discovered { tests } => report.tests = tests.into_iter().collect(),
            Event::Result { test, outcome } => {
                // Can come repeatedly for a test; the worst counts.
                let rank = |o: &str| ["passed", "skipped", "failed"].iter().position(|r| *r == o);
                let known = report
                    .outcomes
                    .entry(test)
                    .or_insert_with(|| outcome.clone());
                if rank(&outcome) > rank(known) {
                    *known = outcome;
                }
            }
            Event::Done => return Some(report),
        }
    }
    None
}

#[derive(Default)]
struct Report {
    tests: BTreeSet<String>,
    outcomes: BTreeMap<String, String>,
}

impl Report {
    fn judge(self, log: &str, if_not_importable: &str) -> Result<Rehearsal> {
        let stand_ins = self.tests.iter();
        let stand_ins: Vec<&str> = stand_ins
            .filter_map(|t| t.strip_prefix(FAILED_IMPORT))
            .collect();
        if !stand_ins.is_empty() {
            return Err(Error::new(format!(
                "{} cannot be imported, so nobody can tell which tests are in \
                 there.{if_not_importable} The output ends with:\n{}",
                stand_ins.join(", "),
                tail(log)
            )));
        }
        if self.tests.is_empty() {
            return Err(Error::new(
                "there are no tests. Those in test*.py files with unittest.TestCase classes \
                 count",
            ));
        }
        let with = |outcome: &str| -> Vec<String> {
            let all = self.tests.iter();
            let found = all.filter(|t| self.outcomes.get(*t).map(String::as_str) == Some(outcome));
            found.cloned().collect()
        };
        Ok(Rehearsal {
            failed: with("failed"),
            skipped: with("skipped"),
            tests: self.tests.into_iter().collect(),
        })
    }
}

fn on_off(v: OnOff) -> &'static str {
    match v {
        OnOff::On => "on",
        OnOff::Off => "off",
    }
}

fn tail(log: &str) -> String {
    let lines: Vec<&str> = log.lines().collect();
    block(&lines[lines.len().saturating_sub(20)..].join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn try_kit(test: &str) -> Result<Rehearsal> {
        let temp = tempfile::tempdir().unwrap();
        let (kit, checkout) = (temp.path().join("kit"), temp.path().join("provider"));
        for (path, text) in [
            (kit.join("test_it.py"), test),
            (checkout.join("prices.py"), "FIELDS = ['cents']\n"),
            // The provider's own tests are not the kit's.
            (checkout.join("tests/test_own.py"), "raise SystemExit(1)\n"),
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        rehearse(&kit, &checkout, &RelPath::new("tests").unwrap()).await
    }

    const HEAD: &str = "import os, sys, unittest\n\
                        sys.path.insert(0, os.environ['MAS_FIXTURE_DIR'])\n";

    #[tokio::test]
    async fn tells_which_tests_there_are_and_what_they_did() {
        let done = try_kit(&format!(
            "{HEAD}import prices\n\
             class T(unittest.TestCase):\n\
             \x20   def test_new(self): self.assertIn('amount', prices.FIELDS)\n\
             \x20   def test_old(self): self.assertIn('cents', prices.FIELDS)\n\
             \x20   def test_on(self): self.assertEqual(os.environ['MAS_OLD_PATH'], 'on')\n\
             \x20   @unittest.skip('no')\n\
             \x20   def test_skipped(self): pass\n"
        ))
        .await
        .unwrap();
        assert_eq!(done.tests.len(), 4);
        assert_eq!(done.failed, ["test_it.T.test_new"]);
        assert_eq!(done.skipped, ["test_it.T.test_skipped"]);
        assert!(!done.passed());
    }

    /// Where the program is, there are also checkouts.
    #[tokio::test]
    async fn others_cannot_look_into_temporary_directories() {
        let done = try_kit(&format!(
            "{HEAD}\
             class T(unittest.TestCase):\n\
             \x20   def test_mode(self):\n\
             \x20       place = os.path.dirname(sys.modules['__main__'].__file__)\n\
             \x20       self.assertEqual(os.stat(place).st_mode & 0o777, 0o700)\n"
        ))
        .await;
        assert!(done.unwrap().passed());
    }

    #[tokio::test]
    async fn refuses_what_cannot_be_listed() {
        for (test, says) in [
            (
                format!("{HEAD}from prices import AMOUNT\n"),
                "test_it cannot be imported",
            ),
            (HEAD.to_owned(), "there are no tests"),
            ("import os\nos._exit(0)\n".to_owned(), "before their report"),
        ] {
            let error = try_kit(&test).await.unwrap_err().to_string();
            assert!(error.contains(says), "{error}");
        }
    }
}
