//! Tries the tests of a kit on their provider before anybody relies on them.
//!
//! The runner refuses a kit whose tests are not exactly the declared ones, so they are listed
//! here by the very adapter that the runner lists them with, from the same archive.

use std::path::Path;
use std::time::Duration;

use mas_go::{COMPILES, FROM_PROVIDER, OLD_PATH_OFF_TAG, OWN_GO_MOD, TESTS_COMPILE};
use mas_runner::{Reason, Trial, TrialConfig, TrialError, TrialRun, Tried};
use mas_trust::OnOff;
use mas_vocab::kinds::GoSettings;
use mas_vocab::{pack_dir, TestFiles};
use serde::Serialize;

use crate::checkout::files_below;
use crate::profile::RunnerTuning;
use crate::text::beginning;
use crate::{Error, Result};

/// Lines shown of what the compiler says.
pub(crate) const LINES: usize = 20;

/// Most characters of the path that [`trial`] works in, or tests in Go cannot listen on sockets in
/// directories of their own, see [`TrialConfig::work_dir`].
pub(crate) const SHORT: usize = 28;

/// What tests are given.
pub(crate) const ENVIRONMENT: &str =
    "Tests do not get the environment of your shell. In the table [runner] of the profile, \
     test_path is their PATH, and test_env has other variables";

/// What the tests of a kit did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Rehearsal {
    /// All tests, sorted.
    pub tests: Vec<String>,
    /// Those that failed.
    pub failed: Vec<String>,
    /// Those that were skipped.
    pub skipped: Vec<String>,
    /// Why some failed, apart from what does not compile.
    pub reasons: Vec<Reason>,
    /// What the compiler says, or `go vet`, if the kit and its provider do not compile together.
    /// The tests that this keeps from running have failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub does_not_compile: Option<String>,
}

impl Rehearsal {
    /// Whether every test ran and passed.
    pub fn passed(&self) -> bool {
        self.failed.is_empty() && self.skipped.is_empty()
    }
}

/// Whether a test in Go is one of the adapter's own, about the module as a whole. For the runner it
/// is a test like others, but not for people, who have written none.
pub(crate) fn is_about_the_module(test: &str) -> bool {
    [COMPILES, TESTS_COMPILE, OWN_GO_MOD].contains(&test) || test.starts_with(FROM_PROVIDER)
}

/// Runs tests like a runner with these settings does.
pub(crate) fn trial(tuning: &RunnerTuning) -> Result<Trial> {
    let usual = TrialConfig::default();
    let or = |set: Option<crate::Span>, usual| set.map_or(usual, Duration::from);
    let test_path = tuning.test_path.as_ref();
    Ok(Trial::new(TrialConfig {
        python: tuning.python.clone().unwrap_or(usual.python),
        go: tuning.go.clone().unwrap_or(usual.go),
        go_env: tuning.go_env.clone().unwrap_or_default(),
        test_env: tuning.test_env.clone().unwrap_or_default(),
        test_path: test_path.map_or(usual.test_path, |path| path.into()),
        run_timeout: or(tuning.run_timeout, usual.run_timeout),
        prepare_timeout: or(tuning.prepare_timeout, usual.prepare_timeout),
        work_dir: tempfile::env::temp_dir(),
    })?)
}

/// Runs the tests in `kit` in a copy of the checkout of their provider, in place of its own, with
/// the old behaviour switched on. `go` is what the provider's realm says.
///
/// Refuses a kit that could never pass, or that has tests which nobody would run.
pub async fn rehearse(
    kit: &Path,
    checkout: &Path,
    tests: &TestFiles,
    go: &GoSettings,
    tuning: &RunnerTuning,
) -> Result<Rehearsal> {
    // The runner gets the archive, in which files are not executable, for example.
    let archive = pack_dir(kit).map_err(|e| Error::new(e.to_string()))?;
    let trial = trial(tuning)?;
    let with = |old_path| TrialRun {
        tests,
        go,
        kit: Some(&archive),
        checkout,
        provider: checkout,
        old_path,
    };
    let on = trial.run(&with(OnOff::On)).await.map_err(|e| match e {
        TrialError::NotImportable { modules, output } => Error::new(format!(
            "{} cannot be imported, so nobody can tell which tests are in there. A kit is \
             published before the change exists: import the provider's module at the top of the \
             file, but look for what is new in it only within the tests. Or name a checkout that \
             has the change already with --against. The output ends with:\n{output}",
            modules.join(", "),
        )),
        other => other.into(),
    })?;
    let off = match has_tagged_files(kit)? {
        true => Some(trial.run(&with(OnOff::Off)).await?),
        false => None,
    };
    let off = off.as_ref().unwrap_or(&on);
    all_can_run(&on, off)?;
    fits_the_packages(kit, &on)?;
    let does_not_compile = on.broken.as_deref().map(|said| beginning(said, LINES));
    // In Python it is an error already.
    if on.tests.iter().all(|test| is_about_the_module(test)) {
        let why = does_not_compile.map_or(String::new(), |said| {
            format!(". It does not compile, which may be the reason:\n{said}")
        });
        return Err(Error::new(format!(
            "there are no tests: functions such as TestPrice(t *testing.T) in *_test.go files \
             count{why}"
        )));
    }
    same_tests(&on, off)?;
    let mut reasons = on.reasons;
    if let Some(said) = &on.broken {
        reasons.retain(|why| {
            let known = said.contains(why.text.trim());
            !known && !why.tests.iter().any(|test| is_about_the_module(test))
        });
    }
    Ok(Rehearsal {
        does_not_compile,
        tests: on.tests,
        failed: on.failed,
        skipped: on.skipped,
        reasons,
    })
}

/// Refuses a kit in Go that has files with tests which would not be run with the old behaviour nor
/// without, or that no change of the provider could make compile.
fn all_can_run(on: &Tried, off: &Tried) -> Result<()> {
    let both = |a: &[String], b: &[String]| -> String {
        let both: Vec<&str> = a.iter().filter(|x| b.contains(x)).map(|x| &**x).collect();
        both.join(", ")
    };
    let never = "so nobody would ever run what is in there";
    let ignored = both(&on.ignored, &off.ignored);
    if !ignored.is_empty() {
        return Err(Error::new(format!(
            "build constraints leave out {ignored}, {never}. Such a constraint is a line \
             //go:build, or the name of a system at the end of the file's name. Take it away; or if \
             it is a build tag that every build of the realm should have, name it in the manifest, \
             go = {{ build_tags = [\"TAG\"] }} under [[realms]], and apply that"
        )));
    }
    let left_out = both(&on.left_out, &off.left_out);
    if !left_out.is_empty() {
        return Err(Error::new(format!(
            "skip_packages of the realm leaves out the package of {left_out}, {never}. Put it into \
             another directory"
        )));
    }
    let mut hopeless = on.hopeless.clone();
    hopeless.extend(off.hopeless.iter().cloned());
    hopeless.sort();
    hopeless.dedup();
    if !hopeless.is_empty() {
        return Err(Error::new(format!(
            "no change of the code of the provider can make this compile, so it could never pass:\n{}\nWhat is \
             imported must be in the provider's own modules, or in one that its go.mod requires \
             already",
            hopeless.join("\n")
        )));
    }
    Ok(())
}

/// Refuses a kit in Go with a file of another package than those that it is put beside. The provider
/// would have to rename its package to mend that, or the kit has two in one directory.
fn fits_the_packages(kit: &Path, tried: &Tried) -> Result<()> {
    let Some(said) = &tried.broken else {
        return Ok(());
    };
    let files = files_below(kit)?;
    let is_of_the_kit = |name: &str| {
        let of_kit = |path: &String| path.rsplit('/').next() == Some(name);
        name.ends_with("_test.go") && files.iter().any(of_kit)
    };
    // found packages prices (price.go) and price (new_test.go) in prices
    let clash = said.lines().find(|line| {
        let named = line.split_once("found packages ");
        let named = named
            .into_iter()
            .flat_map(|(_, rest)| rest.split(['(', ')']));
        named.skip(1).step_by(2).any(is_of_the_kit)
    });
    // The directory is one that is gone by now, and the message would seem to be about that.
    let in_copy = |line: &str| -> Option<String> {
        let (said, dir) = line.rsplit_once(" in /")?;
        // Its name has a mark at the end: subject-6e8412.
        let (_, dir) = dir.rsplit_once("/subject-")?;
        let (_, dir) = dir.split_once('/')?;
        Some(format!("{said} in {dir}"))
    };
    match clash.map(|line| in_copy(line).unwrap_or(line.into())) {
        None => Ok(()),
        Some(line) => Err(Error::new(format!(
            "no change of the code of the provider can make this compile, so it could never \
             pass:\n{line}\nAll files in one directory must have the same line package, or the same \
             with _test at its end"
        ))),
    }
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
    use mas_vocab::{Framework, RepoDir};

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
        let go = GoSettings::default();
        rehearse(&kit, &checkout, &tests, &go, &RunnerTuning::default()).await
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
             \x20   def test_path(self): self.assertEqual(os.environ['PATH'], '{path}')\n\
             \x20   @unittest.skip('no')\n\
             \x20   def test_skipped(self): pass\n",
            path = mas_go::TEST_PATH
        ))
        .await
        .unwrap();
        assert_eq!(done.tests.len(), 5);
        assert_eq!(done.failed, ["test_it.T.test_new"]);
        assert_eq!(done.skipped, ["test_it.T.test_skipped"]);
        assert_eq!(done.reasons.len(), 1);
        let why = &done.reasons[0].text;
        assert!(why.contains("'amount' not found in ['cents']"), "{why}");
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

    fn tried(tests: &[&str]) -> Tried {
        Tried {
            tests: tests.iter().map(|t| (*t).to_owned()).collect(),
            ..Tried::default()
        }
    }

    /// A file can be there for one of the two settings only.
    #[test]
    fn what_is_run_with_one_setting_is_run() {
        let (mut on, mut off) = (tried(&["a.TestA"]), tried(&["a.TestA"]));
        on.ignored = vec!["a/off_test.go".into()];
        off.ignored = vec!["a/on_test.go".into()];
        all_can_run(&on, &off).unwrap();
        let error = all_can_run(&on, &on).unwrap_err().to_string();
        let says = "build constraints leave out a/off_test.go, so nobody";
        assert!(error.starts_with(says), "{error}");
        off.hopeless = vec!["a/off_test.go:1:1: no".into()];
        let error = all_can_run(&on, &off).unwrap_err().to_string();
        assert!(error.contains("pass:\na/off_test.go:1:1: no\n"), "{error}");
    }

    #[test]
    fn a_kit_has_the_same_tests_with_the_tag_and_without() {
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
