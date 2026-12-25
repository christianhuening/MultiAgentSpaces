//! Tries the tests of a kit on their provider before anybody relies on them.
//!
//! The runner refuses a kit whose tests are not exactly the declared ones, so they are
//! listed here by the very adapter that the runner lists them with.

use std::path::Path;
use std::time::Duration;

use mas_go::{COMPILES, OLD_PATH_OFF_TAG};
use mas_runner::{Trial, TrialConfig, TrialError, Tried};
use mas_trust::OnOff;
use mas_vocab::{Framework, TestFiles};
use serde::Serialize;

use crate::checkout::files_below;
use crate::profile::RunnerTuning;
use crate::text::block;
use crate::{Error, Result};

/// Longest time for tests in Python: what a runner takes unless told otherwise.
const LIMIT: Duration = Duration::from_secs(300);
/// The same for Go, where everything may have to be built for the first time.
const LIMIT_WITH_BUILD: Duration = Duration::from_secs(900);
/// Lines shown of what the compiler says.
const LINES: usize = 20;

/// What the tests of a kit did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Rehearsal {
    /// All tests, sorted.
    pub tests: Vec<String>,
    /// Those that failed.
    pub failed: Vec<String>,
    /// Those that were skipped.
    pub skipped: Vec<String>,
    /// What the compiler says, if the kit and its provider do not compile together. The tests
    /// that this keeps from running have failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub does_not_compile: Option<String>,
}

impl Rehearsal {
    /// Whether every test ran and passed.
    pub fn passed(&self) -> bool {
        self.failed.is_empty() && self.skipped.is_empty()
    }
}

/// Runs tests like a runner with these settings does, except that there is time enough to build
/// everything in Go for the first time. Later runs do not need it.
pub(crate) fn trial(tuning: &RunnerTuning, framework: Framework) -> Result<Trial> {
    let usual = TrialConfig::default();
    let limit = tuning.run_timeout.map_or(LIMIT, Duration::from);
    let test_path = tuning.test_path.as_ref();
    Ok(Trial::new(TrialConfig {
        python: tuning.python.clone().unwrap_or(usual.python),
        go: tuning.go.clone().unwrap_or(usual.go),
        go_env: tuning.go_env.clone().unwrap_or_default(),
        test_env: tuning.test_env.clone().unwrap_or_default(),
        test_path: test_path.map_or(usual.test_path, |path| path.into()),
        limit: match framework {
            Framework::PythonUnittest => limit,
            Framework::GoTest => limit.max(LIMIT_WITH_BUILD),
        },
    })?)
}

/// What the compiler said about code that does not compile: the lines with a position in a file,
/// or if there are none, the last ones.
pub(crate) fn compiler_messages(tried: &Tried) -> Option<String> {
    if !tried.failed.iter().any(|test| test == COMPILES) {
        return None;
    }
    // What tests say about a line of theirs is indented.
    let is_message = |line: &&str| line.contains(".go:") && !line.starts_with([' ', '\t']);
    let mut lines: Vec<&str> = tried.log.lines().filter(is_message).take(LINES).collect();
    if lines.is_empty() {
        lines = tried.log.trim().lines().collect();
        lines = lines.split_off(lines.len().saturating_sub(LINES));
    }
    Some(block(&lines.join("\n")))
}

/// Puts the tests in `kit` into the checkout of a provider, in place of its own, and runs
/// them with the old behaviour switched on.
pub async fn rehearse(
    kit: &Path,
    checkout: &Path,
    tests: &TestFiles,
    tuning: &RunnerTuning,
) -> Result<Rehearsal> {
    let tree = |e: mas_vocab::TreeError| Error::new(e.to_string());
    tests.replace(checkout, kit).map_err(tree)?;
    let trial = trial(tuning, tests.framework())?;
    let run = |old_path| trial.run(tests, checkout, checkout, old_path, false);
    let tried = run(OnOff::On).await.map_err(|e| match e {
        TrialError::NotImportable { modules, output } => Error::new(format!(
            "{} cannot be imported, so nobody can tell which tests are in there. A kit is \
             published before the change exists: import the provider's module at the top of the \
             file, but look for what is new in it only within the tests. Or name a checkout that \
             has the change already with --against. The output ends with:\n{output}",
            modules.join(", "),
        )),
        other => other.into(),
    })?;
    let does_not_compile = compiler_messages(&tried);
    if tried.tests == [COMPILES] {
        let why = does_not_compile.map_or(String::new(), |said| {
            format!(". It does not compile, which may be the reason:\n{said}")
        });
        return Err(Error::new(format!(
            "there are no tests: functions such as TestPrice(t *testing.T) in *_test.go files \
             count{why}"
        )));
    }
    if has_tagged_files(kit)? {
        same_tests(&tried, &run(OnOff::Off).await?)?;
    }
    Ok(Rehearsal {
        does_not_compile,
        tests: tried.tests,
        failed: tried.failed,
        skipped: tried.skipped,
    })
}

/// Whether some files of a kit are only there with the old behaviour, or without.
fn has_tagged_files(kit: &Path) -> Result<bool> {
    for file in files_below(kit)? {
        let path = kit.join(&file);
        if file.ends_with("_test.go") {
            let text = std::fs::read(&path).map_err(Error::io(&path))?;
            let text = String::from_utf8_lossy(&text);
            let mut constraints = text.lines().filter(|l| l.starts_with("//go:build"));
            if constraints.any(|line| line.contains(OLD_PATH_OFF_TAG)) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The runner takes a kit only if it finds the declared tests, whatever the old behaviour is
/// set to.
fn same_tests(on: &Tried, off: &Tried) -> Result<()> {
    let less = |a: &Tried, b: &Tried| -> Vec<String> {
        let missing = a.tests.iter().filter(|test| !b.tests.contains(test));
        missing.cloned().collect()
    };
    for (tests, only) in [(less(on, off), "without"), (less(off, on), "with")] {
        if !tests.is_empty() {
            return Err(Error::new(format!(
                "{} exist only {only} the build tag {OLD_PATH_OFF_TAG}, but a kit must have the \
                 same tests either way, or no run of it counts. Keep the tests in files without \
                 the tag, and let them call functions that the files with and without it define \
                 differently, or look at MAS_OLD_PATH",
                tests.join(", ")
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use mas_vocab::RepoDir;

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
        let dir = RepoDir::new("tests").unwrap();
        let tests = TestFiles::new(Framework::PythonUnittest, dir).unwrap();
        rehearse(&kit, &checkout, &tests, &RunnerTuning::default()).await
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
        assert_eq!(done.does_not_compile, None);
        assert!(!done.passed());
    }

    #[tokio::test]
    async fn refuses_what_cannot_be_listed() {
        for (test, says) in [
            (
                format!("{HEAD}from prices import AMOUNT\n"),
                "test_it cannot be imported, so nobody can tell which tests are in there. A kit",
            ),
            (HEAD.to_owned(), "there are no tests"),
            ("import os\nos._exit(0)\n".to_owned(), "before their report"),
        ] {
            let error = try_kit(&test).await.unwrap_err().to_string();
            assert!(error.contains(says), "{error}");
        }
    }

    #[test]
    fn the_compiler_is_told_from_the_tests() {
        let tried = |log: &str, failed: &[&str]| Tried {
            tests: Vec::new(),
            failed: failed.iter().map(|t| (*t).to_owned()).collect(),
            skipped: Vec::new(),
            log: log.into(),
        };
        let log = "    a_test.go:3: no amount\n# example.com/a\na/a.go:1:2: undefined: b\nFAIL\n";
        assert_eq!(compiler_messages(&tried(log, &["a.TestA"])), None);
        let messages = compiler_messages(&tried(log, &["a.TestA", COMPILES]));
        assert_eq!(messages.unwrap(), "a/a.go:1:2: undefined: b");
        let messages = compiler_messages(&tried("import cycle\u{1b}\n", &[COMPILES]));
        assert_eq!(messages.unwrap(), "import cycle\\u{1b}");
    }

    #[test]
    fn a_kit_has_the_same_tests_with_the_tag_and_without() {
        let tried = |tests: &[&str]| Tried {
            tests: tests.iter().map(|t| (*t).to_owned()).collect(),
            failed: Vec::new(),
            skipped: Vec::new(),
            log: String::new(),
        };
        let both = tried(&["a.TestA", COMPILES]);
        let more = tried(&["a.TestA", "a.TestB", COMPILES]);
        same_tests(&both, &both).unwrap();
        for (on, off, only) in [(&both, &more, "with"), (&more, &both, "without")] {
            let error = same_tests(on, off).unwrap_err().to_string();
            let says = format!("a.TestB exist only {only} the build tag");
            assert!(error.starts_with(&says), "{error}");
        }
    }
}
