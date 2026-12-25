//! Running tests once, without a space.

mod common;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{served_in, without_go, write, SERVES};
use mas_go::{Absence, Answer, Missing, COMPILES, NOT_DOWNLOADED, OWN_GO_MOD, TESTS_COMPILE};
use mas_runner::{RunnerConfig, Step, Trial, TrialConfig, TrialError, TrialRun, Tried};
use mas_trust::OnOff::{self, Off, On};
use mas_vocab::kinds::GoSettings;
use mas_vocab::{pack_dir, Framework, PackagePattern, RepoDir, TestFiles};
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
        let go = GoSettings::default();
        let (consumer, provider) = (self.path("cons"), self.path("prov"));
        let what = TrialRun {
            tests: &in_python(),
            go: &go,
            kit: None,
            checkout: &consumer,
            provider: &provider,
            old_path: On,
        };
        Trial::new(config).unwrap().run(&what).await
    }

    async fn go(&self, old_path: OnOff) -> Result<Tried, TrialError> {
        self.go_with(TrialConfig::default(), old_path).await
    }

    async fn go_with(&self, config: TrialConfig, old_path: OnOff) -> Result<Tried, TrialError> {
        let go = GoSettings::default();
        let (consumer, provider) = (self.path("cons"), self.path("prov"));
        let what = TrialRun {
            tests: &in_go(),
            go: &go,
            kit: None,
            checkout: &consumer,
            provider: &provider,
            old_path,
        };
        Trial::new(offline(config)).unwrap().run(&what).await
    }
}

fn in_python() -> TestFiles {
    TestFiles::new(Framework::PythonUnittest, RepoDir::new("tests").unwrap()).unwrap()
}

fn in_go() -> TestFiles {
    TestFiles::new(Framework::GoTest, RepoDir::new(".").unwrap()).unwrap()
}

fn offline(config: TrialConfig) -> TrialConfig {
    TrialConfig {
        go_env: BTreeMap::from([("GOPROXY".into(), "off".into())]),
        ..config
    }
}

async fn python(test: String) -> Result<Tried, TrialError> {
    let place = Place::new(&[
        ("cons/tests/test_it.py", &test),
        ("prov/prices.py", "FIELDS = ['cents']\n"),
    ]);
    place.python(TrialConfig::default()).await
}

/// The reason that is given for a test.
fn reason<'a>(done: &'a Tried, test: &str) -> &'a str {
    let mut all = done.reasons.iter();
    let found = all.find(|r| r.tests.iter().any(|t| t == test));
    &found.unwrap_or_else(|| panic!("no reason for {test}")).text
}

const HEAD: &str = "import os, sys, unittest\n\
                    sys.path.insert(0, os.environ['MAS_FIXTURE_DIR'])\n";

/// Whoever tries tests is to see what the runner sees.
#[test]
fn has_the_limits_and_the_path_of_a_runner() {
    let (trial, runner) = (TrialConfig::default(), RunnerConfig::new("space"));
    assert_eq!(trial.test_path, runner.test_path);
    assert_eq!(trial.run_timeout, runner.run_timeout);
    assert_eq!(trial.prepare_timeout, runner.prepare_timeout);
}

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
    # Not that of the person who calls.
    def test_path(self): self.assertEqual(os.environ['PATH'], '/usr/local/bin:/usr/bin:/bin')
class U(unittest.TestCase):
    @classmethod
    def setUpClass(cls): raise ValueError('no \\x1b set-up')
    def test_a(self): pass
    def test_b(self): pass
"
    ));
    let done = done.await.unwrap();
    let mut all: Vec<_> = ["mode", "new", "old", "on", "path", "skipped"]
        .map(|t| format!("test_it.T.test_{t}"))
        .into();
    let both = ["test_it.U.test_a", "test_it.U.test_b"].map(String::from);
    all.extend(both.clone());
    assert_eq!(done.tests, all);
    assert_eq!(done.failed, ["test_it.T.test_new", &both[0], &both[1]]);
    assert_eq!(done.skipped, ["test_it.T.test_skipped"]);
    assert!(done.log.contains("'amount' not found"), "{}", done.log);
    assert!(done.took > Duration::ZERO);
    assert_eq!((&done.broken, &done.alone), (&None, &None));

    // One for each cause, without anything that a terminal would act on.
    assert_eq!(done.reasons.len(), 2, "{:?}", done.reasons);
    let why = reason(&done, "test_it.T.test_new");
    assert!(
        why.contains("AssertionError: 'amount' not found in ['cents']"),
        "{why}"
    );
    let why = reason(&done, &both[0]);
    assert_eq!(done.reasons[1].tests, both);
    assert!(why.contains("set-up") && !why.contains('\u{1b}'), "{why:?}");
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

    // A runner does not take this for an answer either.
    let test = "class T(unittest.TestCase):
    def test_a(self):
        with open(__file__, 'a') as f: f.write('#')
";
    let error = python(format!("{HEAD}{test}")).await.unwrap_err();
    assert!(matches!(&error, TrialError::NotCounted { .. }), "{error:?}");
    let error = error.to_string();
    assert!(
        error.contains("the test files were changed during the run"),
        "{error}"
    );

    let place = Place::new(&[("cons/tests/test_it.py", ""), ("prov/x", "")]);
    let error = place.python(TrialConfig {
        python: "no-such-python".into(),
        ..TrialConfig::default()
    });
    let error = error.await.unwrap_err();
    assert!(matches!(error, TrialError::NotRun(_)), "{error:?}");
    let error = error.to_string();
    assert!(error.contains("no program no-such-python found"), "{error}");
}

/// Tries with ever more time until what is to hang has begun: how long that takes nobody knows.
async fn cut_off<F: std::future::Future<Output = Result<Tried, TrialError>>>(
    has_begun: &Path,
    mut run: impl FnMut(Duration) -> F,
) -> (Duration, TrialError) {
    for seconds in [2, 6, 18, 54, 162, 486] {
        let limit = Duration::from_secs(seconds);
        let error = run(limit).await.unwrap_err();
        if has_begun.exists() {
            return (limit, error);
        }
    }
    panic!("it never began");
}

/// The step that was not done, its limit and setting, and the output.
fn too_long(error: &TrialError) -> (Step, Duration, &str, &str) {
    match error {
        TrialError::TooLong {
            step,
            limit,
            setting,
            output,
        } => (*step, *limit, setting, output),
        other => panic!("{other:?}"),
    }
}

/// Listing imports the tests, which has the same limit as running them.
#[tokio::test]
async fn tells_what_took_too_long_in_python() {
    for (step, says) in [(Step::Run, "running"), (Step::List, "listing")] {
        let marks = tempfile::tempdir().unwrap();
        let mark = marks.path().join("begun");
        let hang = format!(
            "print('last words', flush=True); open({mark:?}, 'w').close(); time.sleep(6000)\n"
        );
        let mut test = "import time, unittest\nclass T(unittest.TestCase):\n".to_owned();
        match step {
            Step::Run => test.push_str(&format!("    def test_a(self): {hang}")),
            _ => test.push_str(&format!("    def test_a(self): pass\n{hang}")),
        }
        let place = Place::new(&[("cons/tests/test_it.py", &test), ("prov/x", "")]);
        let run = |run_timeout| {
            place.python(TrialConfig {
                run_timeout,
                ..TrialConfig::default()
            })
        };
        let (limit, error) = cut_off(&mark, run).await;
        let (which, told, setting, output) = too_long(&error);
        assert_eq!((which, told, setting), (step, limit, "run_timeout"));
        assert!(output.contains("last words"), "{output}");
        let error = error.to_string();
        assert!(error.starts_with(&format!("{says} the tests")), "{error}");
        assert!(error.contains("run_timeout"), "{error}");
    }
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
const USES: &str = "go.mod takes from the provider: example.com/prov";

fn consumer() -> Place {
    Place::new(&[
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
    ])
}

#[tokio::test]
async fn tells_what_tests_in_go_did() {
    if without_go() {
        return;
    }
    let place = consumer();
    let done = place.go(On).await.unwrap();
    let all = [TEST_A, TEST_B, COMPILES, TESTS_COMPILE, USES];
    assert_eq!(done.tests, all);
    assert_eq!(done.failed, [""; 0], "{}", done.log);
    assert_eq!(done.skipped, [TEST_B]);
    assert_eq!((done.reasons.len(), &done.broken), (0, &None));
    assert!(done.log.contains("not here"), "{}", done.log);
    // The provider's module cannot be had here.
    let alone = done.alone.unwrap();
    assert_ne!(alone.answer, Answer::Yes);
    assert!(alone.text.contains("example.com/prov"), "{alone:?}");
    assert_eq!(done.ignored, [""; 0]);
    assert_eq!(done.reaches_provider, Some(true));
    assert!(done.nested.is_empty() && done.notes.is_empty());
    assert_eq!((done.broken_alone, done.uses_gone), (None, None));

    // That something does not compile is no error.
    let done = place.go(Off).await.unwrap();
    assert_eq!(done.tests, all);
    assert_eq!(done.failed, [TEST_A, COMPILES, TESTS_COMPILE]);
    assert_eq!(done.skipped, [TEST_B]);
    assert_eq!(done.broken, None);
    for test in [TEST_A, COMPILES, TESTS_COMPILE] {
        let why = reason(&done, test);
        assert!(why.contains("a/a.go:5:16: undefined: prov.Old"), "{why}");
    }

    // No tests are no error either: that it compiles is worth something. As it needs nobody, it
    // has to stay like that.
    std::fs::remove_dir_all(place.path("cons/a")).unwrap();
    std::fs::remove_file(place.path("cons/b/b_test.go")).unwrap();
    std::fs::write(place.path("cons/b/b.go"), "package b\n").unwrap();
    let go_mod = "module example.com/cons\n\ngo 1.24\n";
    std::fs::write(place.path(CONSUMER.0), go_mod).unwrap();
    let done = place.go(On).await.unwrap();
    assert_eq!(done.tests, [OWN_GO_MOD, COMPILES, TESTS_COMPILE]);
    assert!(done.failed.is_empty() && done.skipped.is_empty());
    assert_eq!(done.alone.unwrap().answer, Answer::Yes);
}

/// Before anything has changed. People have to mend that themselves.
#[tokio::test]
async fn tells_that_a_repository_in_go_is_broken() {
    if without_go() {
        return;
    }
    let place = consumer();
    let test = "package b\n\nimport \"testing\"\n\nfunc TestB(t *testing.T) { none() }\n";
    std::fs::write(place.path("cons/b/b_test.go"), test).unwrap();
    let tagged = "//go:build e2e\n\npackage b\n";
    std::fs::write(place.path("cons/b/e_test.go"), tagged).unwrap();
    std::fs::remove_file(place.path("cons/a/a_test.go")).unwrap();
    let done = place.go(On).await.unwrap();
    assert_eq!(done.ignored, ["b/e_test.go"]);
    assert_eq!(done.hopeless, [""; 0]);
    assert_eq!(done.reaches_provider, Some(false));
    let broken = done.broken.as_deref().unwrap();
    assert!(
        broken.contains("b/b_test.go:5:28: undefined: none"),
        "{broken}"
    );
    assert_eq!(done.failed, [TEST_B, TESTS_COMPILE]);
    assert_eq!(done.skipped, [""; 0]);
    // It does not build with its own go.mod either, as go.sum has no line for the provider.
    assert_eq!(done.broken_alone, Some(Answer::No));
    assert!(!done.tests_unknown);

    // Then nothing is known of what it requires.
    let go_mod = "module example.com/cons\n\ngo 1.24\n\nrequires example.com/prov v1.0.0\n";
    std::fs::write(place.path(CONSUMER.0), go_mod).unwrap();
    let done = place.go(On).await.unwrap();
    assert!(done.tests_unknown);
    let says = "go.mod:5: unknown directive: requires";
    assert_eq!(done.broken.as_deref(), Some(says));
    assert_eq!(done.failed, [COMPILES, TESTS_COMPILE]);
}

/// Of a repository that has more than one module, and of the machine.
#[tokio::test]
async fn tells_what_is_left_out_in_go() {
    if without_go() {
        return;
    }
    let place = consumer();
    write(
        &place.path("cons"),
        "-- e2e/go.mod --\nmodule example.com/e2e\n-- e2e/a_test.go --\npackage e2e\n\
         -- a/old_test.go --\npackage a\n\nimport (\n\t\"testing\"\n\n\t\"example.com/prov\"\n)\n\n\
         func TestOld(t *testing.T) { t.Log(prov.Old) }\n\
         -- a/a.go --\npackage a\n\nconst A = 1\n",
    );
    let config = TrialConfig {
        test_env: BTreeMap::from([("GOFLAGS".into(), "-tags=x".into())]),
        ..TrialConfig::default()
    };
    let trial = Trial::new(offline(config)).unwrap();
    let (tests, go) = (in_go(), GoSettings::default());
    let (consumer, provider) = (place.path("cons"), place.path("prov"));
    let run = |old_path| TrialRun {
        tests: &tests,
        go: &go,
        kit: None,
        checkout: &consumer,
        provider: &provider,
        old_path,
    };
    let done = trial.run(&run(Off)).await.unwrap();
    assert_eq!(done.nested, ["e2e"]);
    let [note] = &done.notes[..] else {
        panic!("{:?}", done.notes);
    };
    assert!(note.starts_with("GOFLAGS (-tags=x) is not used."), "{note}");
    // Everybody's tests, but nothing that only a runner makes of them.
    let old = "example.com/cons/a.TestOld";
    assert_eq!(done.failed, [TEST_A, old, TESTS_COMPILE], "{}", done.log);
    let gone = done.uses_gone.unwrap();
    assert!(gone.contains("undefined: prov.Old"), "{gone}");
    // Once is enough.
    let done = trial.run(&run(On)).await.unwrap();
    assert_eq!((&done.notes, &done.uses_gone), (&vec![], &None));
    // The code builds with its own go.mod, but the tests do not: go.sum has no line for the provider.
    assert_eq!(done.failed, [OWN_GO_MOD], "{}", done.log);
}

/// Whether to ask for access, or for another version, depends on why there is none.
#[tokio::test]
async fn tells_which_modules_there_are_none_of() {
    if without_go() {
        return;
    }
    let place = consumer();
    let versions = place.path("proxy/example.com/prov/@v");
    std::fs::create_dir_all(&versions).unwrap();
    for (name, text) in [
        ("list", "v0.9.0\n"),
        ("v0.9.0.info", "{\"Version\":\"v0.9.0\"}"),
        ("v0.9.0.mod", "module example.com/prov\n"),
    ] {
        std::fs::write(versions.join(name), text).unwrap();
    }
    let hash = "h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
    let sums = |module: &str| format!("{module} v1.0.0 {hash}\n{module} v1.0.0/go.mod {hash}\n");
    let sums = sums("example.com/prov") + &sums("example.com/dep");
    std::fs::write(place.path("cons/go.sum"), sums).unwrap();
    let proxy = format!("file://{}", place.path("proxy").display());
    let go = GoSettings::default();
    let (consumer, provider) = (place.path("cons"), place.path("prov"));
    let what = TrialRun {
        tests: &in_go(),
        go: &go,
        kit: None,
        checkout: &consumer,
        provider: &provider,
        old_path: On,
    };
    let trial = Trial::new(TrialConfig {
        go_env: BTreeMap::from([("GOPROXY".into(), proxy), ("GOSUMDB".into(), "off".into())]),
        ..TrialConfig::default()
    })
    .unwrap();
    // The provider's checkout is there, so its version matters only to the module's own go.mod.
    let done = trial.run(&what).await.unwrap();
    assert_eq!(done.failed, [""; 0], "{}", done.log);
    let missing = |module: &str, reason| Missing {
        module: module.into(),
        version: "v1.0.0".into(),
        reason: Some(reason),
    };
    let none = missing("example.com/prov", Absence::NoSuchVersion);
    assert_eq!(done.missing, [none]);
    assert_eq!(done.alone.unwrap().answer, Answer::Unknown);

    // The code needs this one.
    let go_mod = format!("{}require example.com/dep v1.0.0\n", CONSUMER.1);
    std::fs::write(place.path("cons/go.mod"), go_mod).unwrap();
    std::fs::create_dir_all(place.path("cons/c")).unwrap();
    let code = "package c\n\nimport _ \"example.com/dep\"\n";
    std::fs::write(place.path("cons/c/c.go"), code).unwrap();
    let error = trial.run(&what).await.unwrap_err();
    let TrialError::Incomplete(text) = &error else {
        panic!("{error:?}");
    };
    assert!(text.contains(NOT_DOWNLOADED), "{text}");
    let versions_of_dep = place.path("proxy/example.com/dep/@v");
    std::fs::create_dir_all(versions_of_dep.parent().unwrap()).unwrap();
    std::fs::rename(&versions, &versions_of_dep).unwrap();
    std::fs::write(
        versions_of_dep.join("v0.9.0.mod"),
        "module example.com/dep\n",
    )
    .unwrap();
    let error = trial.run(&what).await.unwrap_err();
    let TrialError::Incomplete(text) = &error else {
        panic!("{error:?}");
    };
    let says = format!("example.com/dep v1.0.0: {}", Absence::NoSuchVersion);
    assert!(
        text.contains(&says) && text.contains(NOT_DOWNLOADED),
        "{text}"
    );
}

/// What `doctor` tells people is what a runner does.
#[tokio::test]
async fn tests_in_go_can_listen_on_a_socket_in_their_directory() {
    if without_go() {
        return;
    }
    let place = consumer();
    write(&place.path("cons"), SERVES);
    // The path is as long as that of the command. Under the same name the next actor to start would
    // remove it, as nobody has locked it.
    let work_dir = tempfile::Builder::new()
        .prefix("mas-tests-")
        .tempdir()
        .unwrap();
    let seen_in = place.path("served");
    let config = TrialConfig {
        work_dir: work_dir.path().to_owned(),
        test_env: BTreeMap::from([("SEEN_IN".into(), seen_in.to_str().unwrap().into())]),
        ..TrialConfig::default()
    };
    let done = place.go_with(config, On).await.unwrap();
    assert_eq!(done.failed, [""; 0], "{}", done.log);
    served_in(&seen_in);
    assert_eq!(std::fs::read_dir(work_dir.path()).unwrap().count(), 0);
}

/// Whoever publishes a kit wants to know which of its tests fail, and why, in the way in which
/// the runner will see it.
#[tokio::test]
async fn runs_a_kit_in_go() {
    if without_go() {
        return;
    }
    let place = Place::new(&[
        PROVIDER,
        NEW,
        ("prov/own_test.go", "package prov\n\nfunc init() { gone() }\n"),
        ("prov/testdata/there", "yes\n"),
        ("prov/e2e/e2e.go", "package e2e\n"),
        (
            "kit/kit_test.go",
            "package prov\n\nimport (\n\t\"os\"\n\t\"os/exec\"\n\t\"testing\"\n)\n\n\
             func TestNew(t *testing.T) {\n\tif New != 3 {\n\t\tt.Error(\"New is\", New)\n\t}\n}\n\n\
             func TestThere(t *testing.T) {\n\
             \tif _, err := os.Stat(\"testdata/there\"); err != nil {\n\t\tt.Error(err)\n\t}\n}\n\n\
             func TestTool(t *testing.T) {\n\
             \tif out, err := exec.Command(\"testdata/tool.sh\").CombinedOutput(); err != nil {\n\
             \t\tt.Error(err, string(out))\n\t}\n}\n",
        ),
        (
            "kit/e2e/e2e_test.go",
            "package e2e\n\nimport \"testing\"\n\nfunc TestAll(t *testing.T) { t.Error() }\n",
        ),
        ("kit/testdata/tool.sh", "#!/bin/sh\nexit 0\n"),
    ]);
    // The archive does not say so, and the runner has nothing else.
    let tool = place.path("kit/testdata/tool.sh");
    std::fs::set_permissions(&tool, PermissionsExt::from_mode(0o755)).unwrap();
    let archive = pack_dir(&place.path("kit")).unwrap();
    let provider = place.path("prov");
    let before = pack_dir(&provider).unwrap();
    let go = GoSettings {
        skip_packages: vec![PackagePattern::new("./e2e/...").unwrap()],
        ..GoSettings::default()
    };
    let what = TrialRun {
        tests: &in_go(),
        go: &go,
        kit: Some(&archive),
        checkout: &provider,
        provider: &provider,
        old_path: On,
    };
    let trial = Trial::new(offline(TrialConfig::default())).unwrap();
    let done = trial.run(&what).await.unwrap();
    let test = |name: &str| format!("example.com/prov.{name}");
    let own = ["TestNew", "TestThere", "TestTool"].map(test);
    let [new, there, tool] = &own;
    assert_eq!(done.tests, [&new[..], there, tool, COMPILES, TESTS_COMPILE]);
    assert_eq!(done.failed, [&new[..], tool], "{}", done.log);
    let why = reason(&done, new);
    assert!(why.contains("kit_test.go:11: New is 2"), "{why}");
    let why = reason(&done, tool);
    assert!(why.contains("permission denied"), "{why}");
    // There is nobody else whose checkout it could do without.
    assert_eq!((&done.broken, &done.alone), (&None, &None));
    assert_eq!(done.left_out, ["e2e/e2e_test.go"]);
    assert_eq!(pack_dir(&provider).unwrap(), before);

    // What the runner refuses is refused here.
    std::fs::write(place.path("kit/more.go"), "package prov\n").unwrap();
    let archive = pack_dir(&place.path("kit")).unwrap();
    let kit = Some(archive.as_slice());
    let error = trial.run(&TrialRun { kit, ..what }).await.unwrap_err();
    assert!(matches!(&error, TrialError::NotRun(_)), "{error:?}");
    assert!(error.to_string().contains("more.go"), "{error}");
}

/// The tests are what a runner makes of them, so that both see the same.
#[tokio::test]
async fn links_in_go_are_what_a_runner_makes_of_them() {
    if without_go() {
        return;
    }
    let test = |name: &str| {
        format!(
            "package prov\n\nimport (\n\t\"os\"\n\t\"testing\"\n)\n\n\
             func {name}(t *testing.T) {{\n\
             \tif m, err := os.Lstat(\"testdata/in/data\"); err != nil || !m.Mode().IsRegular() {{\n\
             \t\tt.Error(m, err)\n\t}}\n\
             \tif m, err := os.Lstat(\"testdata/in\"); err != nil || !m.IsDir() {{\n\
             \t\tt.Error(m, err)\n\t}}\n}}\n"
        )
    };
    let (own, of_kit) = (test("TestOwn"), test("TestKit"));
    let place = Place::new(&[
        PROVIDER,
        ("prov/shared/data", "data\n"),
        ("prov/shared/own.txt", &own),
        ("kit/kit_test.go", &of_kit),
        ("kit/testdata/in/data", "of the kit\n"),
    ]);
    std::fs::create_dir_all(place.path("prov/hack/common")).unwrap();
    std::fs::create_dir(place.path("prov/testdata")).unwrap();
    for (link, target) in [
        ("prov/own_test.go", "shared/own.txt"),
        ("prov/testdata/in", "../shared"),
        ("prov/AGENTS.md", "go.mod"),
        ("prov/gone", "nothing"),
    ] {
        std::os::unix::fs::symlink(target, place.path(link)).unwrap();
    }
    let archive = pack_dir(&place.path("kit")).unwrap();
    let provider = place.path("prov");
    let trial = Trial::new(offline(TrialConfig::default())).unwrap();
    for (kit, name) in [(None, "TestOwn"), (Some(archive.as_slice()), "TestKit")] {
        let what = TrialRun {
            tests: &in_go(),
            go: &GoSettings::default(),
            kit,
            checkout: &provider,
            provider: &provider,
            old_path: On,
        };
        let done = trial.run(&what).await.unwrap();
        let test = format!("example.com/prov.{name}");
        assert_eq!(done.tests, [&test[..], COMPILES, TESTS_COMPILE]);
        assert_eq!(done.failed, [""; 0], "{}", done.log);
    }
    // It stays as it is.
    let data = std::fs::read(place.path("prov/shared/data")).unwrap();
    assert_eq!(data, b"data\n");
    assert!(place.path("prov/testdata/in").is_symlink());
}

#[tokio::test]
async fn runs_a_kit_in_python() {
    let place = Place::new(&[
        ("prov/prices.py", "FIELDS = ['cents']\n"),
        ("prov/tests/test_own.py", "import none\n"),
        (
            "kit/test_kit.py",
            "import os, unittest
class T(unittest.TestCase):
    def test_old(self): self.assertEqual(os.environ['MAS_OLD_PATH'], 'off')
    def test_mode(self):
        tool = os.path.join(os.path.dirname(__file__), 'tool.sh')
        self.assertFalse(os.access(tool, os.X_OK) and os.stat(tool).st_mode & 0o111)
",
        ),
        ("kit/tool.sh", "#!/bin/sh\n"),
    ]);
    let tool = place.path("kit/tool.sh");
    std::fs::set_permissions(&tool, PermissionsExt::from_mode(0o755)).unwrap();
    let archive = pack_dir(&place.path("kit")).unwrap();
    let provider = place.path("prov");
    let work_dir = tempfile::tempdir().unwrap();
    let config = TrialConfig {
        work_dir: work_dir.path().to_owned(),
        ..TrialConfig::default()
    };
    let trial = Trial::new(config).unwrap();
    let is_empty = || std::fs::read_dir(work_dir.path()).unwrap().count() == 0;
    assert!(!is_empty());
    let go = GoSettings::default();
    let what = TrialRun {
        tests: &in_python(),
        go: &go,
        kit: Some(&archive),
        checkout: &provider,
        provider: &provider,
        old_path: Off,
    };
    let done = trial.run(&what).await.unwrap();
    let tests = ["test_kit.T.test_mode", "test_kit.T.test_old"];
    assert_eq!(done.tests, tests);
    assert_eq!(done.failed, [""; 0], "{}", done.log);
    assert!(place.path("prov/tests/test_own.py").exists());
    drop(trial);
    assert!(is_empty());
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
    let error = place.go(On).await.unwrap_err();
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
    let error = place.go(On).await.unwrap_err();
    assert!(matches!(&error, TrialError::Incomplete(_)), "{error:?}");
    let error = error.to_string();
    assert!(
        error.contains("example.com/dep") && error.contains("GOPRIVATE"),
        "{error}"
    );
}

/// The run has a limit of its own, as every run builds in a new place, while what comes before
/// has another.
#[tokio::test]
async fn tells_what_took_too_long_in_go() {
    if without_go() {
        return;
    }
    let marks = tempfile::tempdir().unwrap();
    let mark = marks.path().join("begun");
    let test = format!(
        "package cons\n\nimport (\n\t\"os\"\n\t\"testing\"\n\t\"time\"\n)\n\n\
         func TestA(t *testing.T) {{\n\tos.WriteFile({mark:?}, nil, 0o600)\n\
         \tt.Log(\"last words\")\n\ttime.Sleep(time.Hour)\n}}\n"
    );
    let place = Place::new(&[CONSUMER, PROVIDER, NEW, ("cons/a_test.go", &test)]);
    let run = |run_timeout| {
        let config = TrialConfig {
            run_timeout,
            ..TrialConfig::default()
        };
        place.go_with(config, On)
    };
    let (limit, error) = cut_off(&mark, run).await;
    let (step, told, setting, output) = too_long(&error);
    assert_eq!((step, told, setting), (Step::Run, limit, "run_timeout"));
    for text in ["Still running: example.com/cons.TestA", "last words"] {
        assert!(output.contains(text), "{output}");
    }
    // Where it was is in the log, for whoever can read that.
    assert!(!output.contains("goroutine"), "{output}");

    let config = TrialConfig {
        prepare_timeout: Duration::ZERO,
        ..TrialConfig::default()
    };
    let error = place.go_with(config, On).await.unwrap_err();
    let (step, told, setting, _) = too_long(&error);
    let expected = (Step::Fetch, Duration::ZERO, "prepare_timeout");
    assert_eq!((step, told, setting), expected);

    // A go command that hangs once it is asked to build the tests, which is part of listing.
    std::fs::remove_file(&mark).unwrap();
    let mut real = std::process::Command::new("go");
    let real = real.args(["env", "GOROOT"]).output().unwrap().stdout;
    let real = String::from_utf8(real).unwrap();
    let real = real.trim();
    let root = marks.path().join("root");
    let slow = root.join("bin/go");
    std::fs::create_dir_all(root.join("bin")).unwrap();
    let script = format!(
        "#!/bin/sh\ncase \"$1\" in\n\
         env) '{real}/bin/go' \"$@\" | sed 's|\"GOROOT\": \".*\"|\"GOROOT\": \"{}\"|' ;;\n\
         test) : > '{}'; exec sleep 6000 ;;\n*) exec '{real}/bin/go' \"$@\" ;;\nesac\n",
        root.display(),
        mark.display()
    );
    std::fs::write(&slow, script).unwrap();
    std::fs::set_permissions(&slow, PermissionsExt::from_mode(0o755)).unwrap();
    let run = |prepare_timeout| {
        let config = TrialConfig {
            prepare_timeout,
            go: slow.clone(),
            ..TrialConfig::default()
        };
        place.go_with(config, On)
    };
    let (limit, error) = cut_off(&mark, run).await;
    let (step, told, setting, _) = too_long(&error);
    let expected = (Step::List, limit, "prepare_timeout");
    assert_eq!((step, told, setting), expected);
}

/// Needs no Go.
#[tokio::test]
async fn tells_what_is_missing() {
    let place = Place::new(&[CONSUMER, PROVIDER]);
    let config = TrialConfig {
        go: "no-such-go".into(),
        ..TrialConfig::default()
    };
    let error = place.go_with(config.clone(), On).await.unwrap_err();
    assert!(matches!(error, TrialError::NotRun(_)), "{error:?}");
    let error = error.to_string();
    assert!(
        error.contains("there is no program no-such-go here"),
        "{error}"
    );
    std::fs::remove_dir_all(place.path("cons")).unwrap();
    let error = place.go_with(config, On).await.unwrap_err();
    assert!(error.to_string().contains("/cons: "), "{error}");
}
