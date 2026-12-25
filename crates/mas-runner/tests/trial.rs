//! Running tests once, without a space.

mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use common::without_go;
use mas_go::{COMPILES, OWN_GO_MOD};
use mas_runner::{Trial, TrialConfig, TrialError, Tried};
use mas_trust::OnOff::{self, Off, On};
use mas_vocab::{Framework, RepoDir, TestFiles};
use tempfile::TempDir;

/// A consumer in `cons` and a provider in `prov`.
struct Place(TempDir);

impl Place {
    fn new(files: &[(&str, &str)]) -> Self {
        let place = Place(tempfile::tempdir().unwrap());
        for (path, text) in files {
            let path = place.path(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        place
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    async fn python(&self, config: TrialConfig) -> Result<Tried, TrialError> {
        let dir = RepoDir::new("tests").unwrap();
        let tests = TestFiles::new(Framework::PythonUnittest, dir).unwrap();
        let (consumer, provider) = (self.path("cons"), self.path("prov"));
        let trial = Trial::new(config).unwrap();
        trial.run(&tests, &consumer, &provider, On, false).await
    }

    async fn go(&self, old_path: OnOff, own: bool) -> Result<Tried, TrialError> {
        self.go_with(TrialConfig::default(), old_path, own).await
    }

    async fn go_with(
        &self,
        config: TrialConfig,
        old_path: OnOff,
        own: bool,
    ) -> Result<Tried, TrialError> {
        let config = TrialConfig {
            go_env: BTreeMap::from([("GOPROXY".into(), "off".into())]),
            ..config
        };
        let tests = TestFiles::new(Framework::GoTest, RepoDir::new(".").unwrap()).unwrap();
        let (consumer, provider) = (self.path("cons"), self.path("prov"));
        let trial = Trial::new(config).unwrap();
        trial.run(&tests, &consumer, &provider, old_path, own).await
    }
}

async fn python(test: String) -> Result<Tried, TrialError> {
    let place = Place::new(&[
        ("cons/tests/test_it.py", &test),
        ("prov/prices.py", "FIELDS = ['cents']\n"),
    ]);
    place.python(TrialConfig::default()).await
}

const HEAD: &str = "import os, sys, unittest\n\
                    sys.path.insert(0, os.environ['MAS_FIXTURE_DIR'])\n";

#[tokio::test]
async fn tells_what_tests_in_python_did() {
    let done = python(format!(
        "{HEAD}import prices
class T(unittest.TestCase):
    def test_new(self): self.assertIn('amount', prices.FIELDS)
    def test_old(self): self.assertIn('cents', prices.FIELDS)
    def test_on(self): self.assertEqual(os.environ['MAS_OLD_PATH'], 'on')
    @unittest.skip('no')
    def test_skipped(self): print('said meanwhile')
    # Others have no business in what is there.
    def test_mode(self):
        place = os.path.dirname(os.path.dirname(sys.modules['__main__'].__file__))
        self.assertEqual(os.stat(place).st_mode & 0o777, 0o700)
"
    ));
    let done = done.await.unwrap();
    let all = ["mode", "new", "old", "on", "skipped"].map(|t| format!("test_it.T.test_{t}"));
    assert_eq!(done.tests, all);
    assert_eq!(done.failed, ["test_it.T.test_new"]);
    assert_eq!(done.skipped, ["test_it.T.test_skipped"]);
    assert!(done.log.contains("'amount' not found"), "{}", done.log);
}

#[tokio::test]
async fn tells_why_tests_in_python_have_no_result() {
    let error = python(format!("{HEAD}from prices import AMOUNT\n")).await;
    match error.unwrap_err() {
        TrialError::NotImportable { modules, output } => {
            assert_eq!(modules, ["test_it"]);
            assert!(output.contains("cannot import name 'AMOUNT'"), "{output}");
        }
        other => panic!("{other:?}"),
    }
    let error = python(HEAD.to_owned()).await.unwrap_err();
    assert_eq!(error, TrialError::NoTests);
    for test in [
        "import os\nprint('last words', flush=True)\nos._exit(0)\n".to_owned(),
        format!(
            "{HEAD}class T(unittest.TestCase):
    def test_a(self): print('last words', flush=True); os._exit(0)
"
        ),
    ] {
        let error = python(test).await.unwrap_err();
        assert!(matches!(&error, TrialError::Incomplete(o) if o.contains("last words")));
        let error = error.to_string();
        assert!(
            error.contains("before their report was complete"),
            "{error}"
        );
    }

    let place = Place::new(&[(
        "cons/tests/test_it.py",
        "import time, unittest
class T(unittest.TestCase):
    def test_a(self): print('last words', flush=True); time.sleep(600)
",
    )]);
    std::fs::create_dir(place.path("prov")).unwrap();
    let limit = Duration::from_secs(2);
    let config = || TrialConfig {
        limit,
        ..TrialConfig::default()
    };
    match place.python(config()).await.unwrap_err() {
        TrialError::TooLong { limit: l, output } => {
            assert_eq!(l, limit);
            assert!(output.contains("last words"), "{output}");
        }
        other => panic!("{other:?}"),
    }
    let error = place.python(TrialConfig {
        python: "no-such-python".into(),
        ..config()
    });
    let error = error.await.unwrap_err();
    assert!(matches!(error, TrialError::NotRun(_)), "{error:?}");
    let error = error.to_string();
    assert!(error.contains("no program no-such-python found"), "{error}");
}

const CONSUMER: (&str, &str) = (
    "cons/go.mod",
    "module example.com/cons\n\ngo 1.24\n\nrequire example.com/prov v1.0.0\n",
);
const PROVIDER: (&str, &str) = ("prov/go.mod", "module example.com/prov\n\ngo 1.24\n");
const OLD: (&str, &str) = (
    "prov/old.go",
    "//go:build !mas_old_path_off\n\npackage prov\n\nconst Old = 1\n",
);
const NEW: (&str, &str) = ("prov/new.go", "package prov\n\nconst New = 2\n");
const TEST_A: &str = "example.com/cons/a.TestA";
const TEST_B: &str = "example.com/cons/b.TestB";

#[tokio::test]
async fn tells_what_tests_in_go_did() {
    if without_go() {
        return;
    }
    let place = Place::new(&[
        CONSUMER,
        PROVIDER,
        OLD,
        NEW,
        (
            "cons/a/a.go",
            "package a\n\nimport \"example.com/prov\"\n\nconst A = prov.Old\n",
        ),
        (
            "cons/a/a_test.go",
            "package a\n\nimport \"testing\"\n\nfunc TestA(t *testing.T) { t.Log(A) }\n",
        ),
        (
            "cons/b/b_test.go",
            "package b\n\nimport \"testing\"\n\n\
             func TestB(t *testing.T) { t.Skip(\"not here\") }\n",
        ),
    ]);
    let done = place.go(On, false).await.unwrap();
    assert_eq!(done.tests, [TEST_A, TEST_B, COMPILES]);
    assert_eq!(done.failed, [""; 0], "{}", done.log);
    assert_eq!(done.skipped, [TEST_B]);
    assert!(done.log.contains("not here"), "{}", done.log);

    // That something does not compile is no error.
    let done = place.go(Off, false).await.unwrap();
    assert_eq!(done.failed, [TEST_A, COMPILES]);
    assert_eq!(done.skipped, [TEST_B]);
    assert!(done.log.contains("undefined: prov.Old"), "{}", done.log);

    // The provider's module cannot be had. Whoever asks for that is told so.
    let done = place.go(On, true).await.unwrap();
    assert_eq!(done.tests, [TEST_A, TEST_B, OWN_GO_MOD, COMPILES]);
    assert_eq!(done.failed, [OWN_GO_MOD], "{}", done.log);

    // No tests are no error either: that it compiles is worth something.
    std::fs::remove_dir_all(place.path("cons/a")).unwrap();
    std::fs::remove_file(place.path("cons/b/b_test.go")).unwrap();
    std::fs::write(place.path("cons/b/b.go"), "package b\n").unwrap();
    let done = place.go(On, false).await.unwrap();
    assert_eq!(done.tests, [COMPILES]);
    assert!(done.failed.is_empty() && done.skipped.is_empty());
}

#[tokio::test]
async fn tells_why_tests_in_go_have_no_result() {
    if without_go() {
        return;
    }
    let test = "package cons\n\nimport (\n\t\"fmt\"\n\t\"syscall\"\n\t\"testing\"\n)\n\n\
                func TestA(t *testing.T) {\n\tfmt.Println(\"last words\")\n\
                \tsyscall.Kill(syscall.Getpid(), syscall.SIGKILL)\n}\n";
    let place = Place::new(&[CONSUMER, PROVIDER, NEW, ("cons/a_test.go", test)]);
    let error = place.go(On, false).await.unwrap_err();
    assert!(matches!(&error, TrialError::Incomplete(_)), "{error:?}");
    let error = error.to_string();
    for text in [
        "before their report was complete",
        "last words",
        "signal: killed",
    ] {
        assert!(error.contains(text), "{error}");
    }

    // A module that cannot be had. The runner keeps to itself why.
    let go_mod = format!("{}require example.com/dep v1.0.0\n", CONSUMER.1);
    let place = Place::new(&[
        ("cons/go.mod", &go_mod),
        (
            "cons/a.go",
            "package cons\n\nimport _ \"example.com/dep\"\n",
        ),
        PROVIDER,
        NEW,
    ]);
    let error = place.go(On, false).await.unwrap_err();
    assert!(matches!(&error, TrialError::Incomplete(_)), "{error:?}");
    let error = error.to_string();
    assert!(
        error.contains("example.com/dep") && error.contains("GOPRIVATE"),
        "{error}"
    );

    let place = Place::new(&[
        CONSUMER,
        PROVIDER,
        NEW,
        (
            "cons/a_test.go",
            "package cons\n\nimport (\n\t\"testing\"\n\t\"time\"\n)\n\n\
             func TestA(t *testing.T) { time.Sleep(time.Hour) }\n",
        ),
    ]);
    let config = TrialConfig {
        limit: Duration::from_secs(12),
        ..TrialConfig::default()
    };
    match place.go_with(config, On, false).await.unwrap_err() {
        TrialError::TooLong { output, .. } => {
            assert!(output.contains("the tests took too long"), "{output}");
        }
        other => panic!("{other:?}"),
    }
}

/// Needs no Go.
#[tokio::test]
async fn tells_what_is_missing() {
    let place = Place::new(&[CONSUMER, PROVIDER]);
    let config = TrialConfig {
        go: "no-such-go".into(),
        ..TrialConfig::default()
    };
    let error = place.go_with(config.clone(), On, false).await.unwrap_err();
    assert!(matches!(error, TrialError::NotRun(_)), "{error:?}");
    let error = error.to_string();
    assert!(error.contains("cannot start no-such-go"), "{error}");
    std::fs::remove_dir_all(place.path("cons")).unwrap();
    let error = place.go_with(config, On, false).await.unwrap_err();
    assert!(error.to_string().contains("/cons: "), "{error}");
}
