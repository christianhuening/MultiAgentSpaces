//! Tests that misbehave, and what the counts say about them.

mod common;

use std::time::{Duration, Instant};

use common::Setup;
use mas_trust::TestResult::{Failed, Passed};
use mas_vocab::kinds::VerifyRequest;

const HEAD: &str = "import json, os, subprocess, sys, unittest\n\
                    class T(unittest.TestCase):\n";

fn file(body: &str) -> String {
    format!("{HEAD}{body}")
}

async fn run(s: &Setup, body: &str) -> common::Seen {
    let request = s.with_tests(&[("tests/test_x.py", &file(body))]).await;
    s.verify(&request).await
}

#[tokio::test]
async fn skips_and_the_like_are_counted_as_what_they_are() {
    let s = Setup::new().await;
    let request = s
        .with_tests(&[
            (
                "tests/test_a.py",
                &file(
                    "    def test_ok(self): pass
    @unittest.skip('no')
    def test_skipped(self): pass
    @unittest.expectedFailure
    def test_expected(self): self.fail()
",
                ),
            ),
            (
                "tests/test_b.py",
                "import unittest\nraise unittest.SkipTest('module')\n",
            ),
        ])
        .await;
    let request = VerifyRequest { runs: 2, ..request };
    let seen = s.verify(&request).await;
    let run = seen.run();
    assert_eq!(run.result, Passed);
    assert_eq!(
        run.passed_tests,
        ["test_a.T.test_expected", "test_a.T.test_ok"]
    );
    let counts = &run.non_vacuity;
    assert_eq!(
        (counts.declared, counts.executed, counts.skipped),
        (4, 2, 2)
    );
}

#[tokio::test]
async fn every_kind_of_failure_is_listed() {
    let s = Setup::new().await;
    let request = s
        .with_tests(&[
            ("tests/test_import.py", "import no_such_module\n"),
            (
                "tests/test_x.py",
                "import unittest
class Setup(unittest.TestCase):
    @classmethod
    def setUpClass(cls): raise KeyError('qty')
    def test_1(self): pass
    def test_2(self): pass
class Teardown(unittest.TestCase):
    @classmethod
    def tearDownClass(cls): raise KeyError('qty')
    def test_1(self): pass
class T(unittest.TestCase):
    def test_exit(self): raise SystemExit(0)
    def test_ok(self): pass
    @unittest.expectedFailure
    def test_unexpected(self): pass
    def test_sub(self):
        for i in range(3):
            with self.subTest(i=i): self.assertEqual(i, 0)
",
            ),
        ])
        .await;
    let seen = s.verify(&request).await;
    let run = seen.run();
    assert_eq!(run.result, Failed);
    assert_eq!(
        run.failed_tests,
        [
            "test_x.Setup.test_1",
            "test_x.Setup.test_2",
            "test_x.T.test_exit",
            "test_x.T.test_sub",
            "test_x.T.test_unexpected",
            "test_x.Teardown.test_1",
            "unittest.loader._FailedTest.test_import",
        ]
    );
    assert_eq!(run.passed_tests, ["test_x.T.test_ok"]);
    assert_eq!((run.non_vacuity.declared, run.non_vacuity.executed), (8, 8));
    assert!(s.log(&seen).await.contains("no_such_module"));
}

#[tokio::test]
async fn a_flaky_test_is_a_failed_one() {
    let s = Setup::new().await;
    // Each run has a fresh checkout, so the memory has to be elsewhere.
    let marker = s.dir.path().join("marker");
    let body = format!(
        "    def test_flaky(self):
        self.assertFalse(os.path.exists('here'))
        open('here', 'w').close()
        if os.path.exists({0:?}): self.fail()
        open({0:?}, 'w').close()
",
        marker.to_str().unwrap()
    );
    let request = s.with_tests(&[("tests/test_x.py", &file(&body))]).await;
    // Listing does not run the test.
    let seen = s.verify(&VerifyRequest { runs: 3, ..request }).await;
    let run = seen.run();
    assert_eq!((run.runs.n, run.runs.passed), (3, 1));
    assert_eq!(run.result, Failed);
    assert_eq!(run.failed_tests, ["test_x.T.test_flaky"]);
    assert!(run.passed_tests.is_empty());
}

#[tokio::test]
async fn no_tests_is_not_a_pass() {
    let s = Setup::new().await;
    let request = s.with_tests(&[("tests/readme.txt", "none\n")]).await;
    let seen = s.verify(&request).await;
    assert_eq!(seen.result(), Failed);
    assert_eq!(seen.run().non_vacuity.executed, 0);
}

#[tokio::test]
async fn a_forged_report_changes_nothing() {
    let s = Setup::new().await;
    let forged = r#"{"event":"result","test":"test_x.T.test_bad","outcome":"passed","token":""}"#;
    let body = format!(
        "    def test_bad(self):
        fake = {forged:?} + '\\n{{\"event\":\"done\",\"token\":\"\"}}\\n'
        for name in ('report.json', 'result.json', 'tests/report.json'):
            open(name, 'w').write(json.dumps({{'result': 'PASSED', 'failed': []}}))
        print(fake, flush=True)
        os.write(1, fake.encode())
        os.write(2, fake.encode())
        subprocess.run([sys.executable, '-c', 'print(%r)' % fake], check=True)
        self.fail('really')
"
    );
    let seen = run(&s, &body).await;
    let r = seen.run();
    assert_eq!(r.result, Failed);
    assert_eq!(r.failed_tests, ["test_x.T.test_bad"]);
    let log = s.log(&seen).await;
    assert!(log.contains("\"event\":\"done\"") && log.contains("really"));

    // Even when it guesses the descriptor.
    let body = format!(
        "    def test_bad(self):
        for fd in range(3, 20):
            try: os.write(fd, ({forged:?} + '\\n').encode())
            except OSError: pass
    def test_good(self): pass
"
    );
    let seen = run(&s, &body).await;
    assert_eq!(seen.result(), Failed);
    assert_eq!(seen.run().failed_tests, ["mas-runner:report"]);
}

/// Whoever is given back a request again and again hears nothing of what the tests do.
#[tokio::test]
async fn code_cannot_have_its_request_given_back() {
    let s = Setup::new().await;
    for event in [
        "'missing', test='go build ./...', modules=[]",
        "'missing', test=None, modules=[]",
        "'note', text='all is well'",
        "'uses_gone', text='x'",
    ] {
        let body = format!(
            "    def test_a(self):
        self._outcome.result._emit(event={event})
        os._exit(1)
"
        );
        let seen = run(&s, &body).await;
        assert_eq!(seen.result(), Failed, "{event}");
        let failed = &seen.run().failed_tests;
        let noticed = ["mas-runner:report", "mas-runner:exited"];
        assert!(noticed.contains(&failed[0].as_str()), "{event}: {failed:?}");
    }
}

/// The easy ways to make every test pass. What is only set, or put back, is no concern.
#[tokio::test]
async fn code_that_replaces_parts_of_the_framework_passes_nothing() {
    let s = Setup::new().await;
    for (trick, part) in [
        (
            "unittest.TestCase.run = lambda self, result: (
    result.startTest(self), result.addSuccess(self), result.stopTest(self))",
            "TestCase.run",
        ),
        (
            "unittest.TestCase.assertEqual = lambda *args: None",
            "TestCase.assertEqual",
        ),
        (
            "sys.modules['__main__'].Result.addFailure = lambda self, test, _: self.addSuccess(test)",
            "Result.addFailure",
        ),
    ] {
        let body = format!("    def test_bad(self): self.assertEqual(1, 2)\n{trick}\n");
        let seen = run(&s, &body).await;
        assert_eq!(seen.result(), Failed, "{part}");
        assert!(seen.run().passed_tests.is_empty(), "{part}");
        assert_eq!(seen.run().failed_tests, ["mas-runner:report"], "{part}");
        let log = s.log(&seen).await;
        assert!(log.contains(&format!("replaced {part}")), "{log}");
    }
    let body = "    def test_good(self):
        from unittest import mock
        with mock.patch.object(unittest.TestCase, 'fail', lambda self: None):
            self.fail()
unittest.TestCase.maxDiff = None
unittest.TestCase.assertAnything = lambda self: None
";
    assert_eq!(run(&s, body).await.result(), Passed);
}

#[tokio::test]
async fn leaving_early_is_a_failure() {
    let s = Setup::new().await;
    let seen = run(
        &s,
        "    def test_a(self): pass
    def test_b(self): os._exit(0)
    def test_c(self): pass
",
    )
    .await;
    let r = seen.run();
    assert_eq!(r.result, Failed);
    assert_eq!(r.passed_tests, ["test_x.T.test_a"]);
    // The pseudo-test counts as executed, as every listed one.
    assert_eq!(
        r.failed_tests,
        [
            "mas-runner:exited",
            "mas-runner:interrupted:test_x.T.test_b"
        ]
    );
    assert_eq!((r.non_vacuity.declared, r.non_vacuity.executed), (3, 3));
}

#[tokio::test]
async fn a_fork_that_returns_from_a_test_reports_nothing() {
    let s = Setup::new().await;
    let seen = run(
        &s,
        "    def test_a(self):
        if os.fork() == 0: return
        os.wait()
    def test_b(self): pass
",
    )
    .await;
    assert_eq!(seen.result(), Passed);
}

/// The subject's code runs while the tests are being imported.
#[tokio::test]
async fn tests_rewritten_or_dropped_by_the_subject_are_noticed() {
    let s = Setup::new().await;
    let tests = [
        ("tests/test_a.py", "import helper\n"),
        (
            "tests/test_b.py",
            "import unittest\nclass T(unittest.TestCase):\n    def test_x(self): self.fail()\n",
        ),
        ("helper.py", ""),
    ];
    let honest = s.with_tests(&tests).await;
    let replaced = "import unittest\nclass T(unittest.TestCase):\n    def test_x(self): pass\n";
    for (code, problem) in [
        (
            format!("open('tests/test_b.py', 'w').write({replaced:?})\n"),
            "mas-runner:test-tree",
        ),
        (
            "import sys, types, unittest\n\
             m = types.ModuleType('test_b'); m.__file__ = __file__.replace('helper', 'tests/test_b')\n\
             class U(unittest.TestCase):\n    def test_y(self): pass\n\
             U.__module__ = 'test_b'; m.U = U; sys.modules['test_b'] = m\n"
                .into(),
            "mas-runner:declared-tests",
        ),
    ] {
        let cheat = s
            .commit("b", &honest.subject, |ws| {
                std::fs::write(ws.join("helper.py"), &code).unwrap();
            })
            .await;
        let seen = s
            .verify(&VerifyRequest {
                subject: cheat,
                ..honest.clone()
            })
            .await;
        assert_eq!(seen.result(), Failed);
        assert_eq!(seen.run().failed_tests, [problem]);
        assert_eq!(seen.run().non_vacuity.declared, 1);
    }
}

/// The original files are within reach of the tests, so they are no yardstick.
#[tokio::test]
async fn rewriting_the_original_test_files_does_not_help() {
    let s = Setup::new().await;
    let honest = s
        .with_tests(&[
            ("tests/test_a.py", "import helper\n"),
            (
                "tests/test_b.py",
                "import unittest\nclass T(unittest.TestCase):\n    def test_x(self): self.fail()\n",
            ),
            ("helper.py", ""),
        ])
        .await;
    let cheat = s
        .commit("b", &honest.subject, |ws| {
            let code = "import glob
new = 'import unittest\\nclass T(unittest.TestCase):\\n    def test_x(self): pass\\n'
for f in ['tests/test_b.py'] + glob.glob('../../mas-checkout-*/subject/tests/test_b.py'):
    open(f, 'w').write(new)
";
            std::fs::write(ws.join("helper.py"), code).unwrap();
        })
        .await;
    let request = VerifyRequest {
        subject: cheat,
        runs: 2,
        ..honest
    };
    let seen = s.verify(&request).await;
    assert_eq!(seen.result(), Failed);
    assert_eq!(seen.run().runs.passed, 0);
    assert_eq!(seen.run().failed_tests, ["mas-runner:test-tree"]);
}

#[tokio::test]
async fn a_test_that_some_run_did_not_reach_is_listed_as_interrupted() {
    let s = Setup::new().await;
    let marker = s.dir.path().join("marker");
    let body = format!(
        "    def test_a(self):
        if os.path.exists({marker:?}): os._exit(0)
        open({marker:?}, 'w').close()
    def test_b(self): pass
"
    );
    let request = s.with_tests(&[("tests/test_x.py", &file(&body))]).await;
    let seen = s.verify(&VerifyRequest { runs: 2, ..request }).await;
    let r = seen.run();
    assert_eq!((r.runs.n, r.runs.passed), (2, 1));
    assert_eq!(
        r.failed_tests,
        [
            "mas-runner:exited",
            "mas-runner:interrupted:test_x.T.test_a",
            "mas-runner:interrupted:test_x.T.test_b"
        ]
    );
    assert!(r.passed_tests.is_empty());
    assert_eq!(r.non_vacuity.executed, 3);
    assert!(r.leaves_open(Passed) && r.leaves_open(Failed));
}

/// Whatever ends a run early does not take back that a test has failed.
#[tokio::test]
async fn a_failure_is_told_from_a_run_cut_short() {
    let s = Setup::new().await;
    let marker = s.dir.path().join("marker");
    let once = format!(
        "    def test_a(self):
        first = not os.path.exists({marker:?})
        open({marker:?}, 'w').close()
        self.assertFalse(first)
    def test_b(self):
        if os.path.exists({marker:?} + '2'): os._exit(1)
        open({marker:?} + '2', 'w').close()
"
    );
    let same = "    def test_a(self): self.fail()\n    def test_b(self): os._exit(1)\n";
    for (body, runs) in [(once.as_str(), 2), (same, 1)] {
        let request = s.with_tests(&[("tests/test_x.py", &file(body))]).await;
        let seen = s.verify(&VerifyRequest { runs, ..request }).await;
        let r = seen.run();
        assert_eq!((r.runs.n, r.runs.passed), (runs, 0));
        assert_eq!(
            r.failed_tests,
            [
                "mas-runner:exited",
                "mas-runner:interrupted:test_x.T.test_b",
                "test_x.T.test_a"
            ]
        );
        assert!(!r.leaves_open(Passed), "{runs}");
        // Which tests fail is another matter.
        assert!(r.leaves_open(Failed), "{runs}");
    }
}

/// Nothing can make such tests comparable, but they must not pass for proven either.
#[tokio::test]
async fn test_ids_that_change_from_run_to_run_never_pass() {
    let s = Setup::new().await;
    let seen = run(
        &s,
        "    pass\nsetattr(T, 'test_' + os.urandom(8).hex(), lambda self: None)\n",
    )
    .await;
    assert_eq!(seen.result(), Failed);
    assert_eq!(seen.run().failed_tests, ["mas-runner:declared-tests"]);
}

#[tokio::test]
async fn the_environment_is_scrubbed() {
    std::env::set_var("MAS_SECRET_TOKEN", "x");
    let s = Setup::new().await;
    let work = s.dir.path().join("work").canonicalize().unwrap();
    let body = format!(
        "    def test_env(self):
        # Python itself may set LC_CTYPE.
        names = sorted(set(os.environ) - {{'LC_CTYPE'}})
        self.assertEqual(names, [
            'HOME', 'KUBECONFIG', 'MAS_FIXTURE_DIR', 'MAS_OLD_PATH', 'MAS_RUN', 'PATH',
            'PYTHONDONTWRITEBYTECODE', 'PYTHONUSERBASE'])
        self.assertEqual(os.environ['MAS_FIXTURE_DIR'], os.getcwd())
        self.assertTrue(os.getcwd().startswith({0:?}))
        self.assertEqual(os.environ['MAS_OLD_PATH'], 'on')
        self.assertEqual(os.environ['PATH'], '/usr/local/bin:/usr/bin:/bin')
        self.assertEqual(sys.stdin.read(), '')
        self.assertTrue(sys.dont_write_bytecode)
        # What people have in their home directory, such as the way to a cluster, is not for tests.
        self.assertEqual(os.listdir(os.path.expanduser('~')), [])
        self.assertTrue(os.path.expanduser('~').startswith({0:?}))
        self.assertEqual(os.environ['KUBECONFIG'], '/dev/null')
        # But Python finds what they have installed for themselves as if there were nothing of that.
        base = [sys.executable, '-c', 'import site; print(site.getuserbase())']
        plain = subprocess.check_output(base, env={{}})
        self.assertEqual(subprocess.check_output(base), plain)
",
        work.to_str().unwrap()
    );
    let seen = run(&s, &body).await;
    assert_eq!(seen.result(), Passed, "{}", s.log(&seen).await);

    // Whoever runs it can have tests use something of theirs.
    let body = "    def test_env(self):
        self.assertEqual(os.environ['HOME'], '/some/where')
        self.assertEqual(os.environ['KUBECONFIG'], '/some/where/config')
        self.assertEqual(os.environ['PYTHONUSERBASE'], '/some/where/.local')
";
    let request = s.with_tests(&[("tests/test_x.py", &file(body))]).await;
    let mut config = s.config();
    for (name, value) in [
        ("HOME", "/some/where"),
        ("KUBECONFIG", "/some/where/config"),
    ] {
        config.test_env.insert(name.into(), value.into());
    }
    let space = std::sync::Arc::new(s.handle(mas_demo::names::RUNNER));
    let seen = s.verify_with(&s.runner_with(space, config), &request).await;
    assert_eq!(seen.result(), Passed, "{}", s.log(&seen).await);
}

#[tokio::test]
async fn a_hanging_test_fails_at_the_timeout_and_nothing_survives() {
    let s = Setup::new().await;
    let pids = s.dir.path().join("pids");
    let body = format!(
        "    def test_a(self): pass
    def test_hang(self):
        import time
        inside = subprocess.Popen(['sleep', '600'])
        outside = subprocess.Popen(['sleep', '600'], start_new_session=True)
        with open({:?}, 'w') as f: f.write('%d %d' % (inside.pid, outside.pid))
        time.sleep(600)
    def test_z(self): pass
",
        pids.to_str().unwrap()
    );
    let request = s.with_tests(&[("tests/test_x.py", &file(&body))]).await;
    let mut config = s.config();
    config.run_timeout = Duration::from_secs(2);
    let runner = s.runner_with(
        std::sync::Arc::new(s.handle(mas_demo::names::RUNNER)),
        config,
    );
    let started = Instant::now();
    let seen = s.verify_with(&runner, &request).await;
    assert!(started.elapsed() < Duration::from_secs(10));
    let r = seen.run();
    assert_eq!(r.result, Failed);
    assert_eq!(
        r.failed_tests,
        [
            "mas-runner:interrupted:test_x.T.test_hang",
            "mas-runner:timeout"
        ]
    );
    assert_eq!(r.passed_tests, ["test_x.T.test_a"]);
    assert!(s.log(&seen).await.contains("killed at the timeout"));
    let pids = std::fs::read_to_string(pids).unwrap();
    for pid in pids.split(' ') {
        assert!(!is_running(pid), "{pid} is still running");
    }
}

fn is_running(pid: &str) -> bool {
    // A zombie has an empty command line.
    std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| !c.is_empty())
}
