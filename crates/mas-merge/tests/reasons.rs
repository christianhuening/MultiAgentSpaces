//! Whoever reads a rejection, or the problem after the last round, sees there why a run failed, and
//! does not have to fetch its log. The logs are what the adapter for Go has really written.

mod common;

use common::*;
use mas_demo::names;
use mas_merge::{MergeConfig, Next, Outcome};
use mas_trust::{Phase, TestExecution, TestResult};
use mas_vocab::kinds::VerifyRequest;
use mas_vocab::{out_kind, BlobStore, DEFAULT_SPACE as DEV};

const PATCH: &str = "stock_report/x.py";
const COMPILES: &str = mas_go::COMPILES;
const TESTS_COMPILE: &str = mas_go::TESTS_COMPILE;
const OWN: &str = mas_go::OWN_GO_MOD;
const SUM: &str = "example.com/b/report.TestSum";
const TIMED_OUT: &str = TestExecution::TIMED_OUT;
const EXITED: &str = TestExecution::EXITED;

const OWN_BUILD: &str = include_str!("logs/own-go-mod-build.txt");
const OWN_TESTS: &str = include_str!("logs/own-go-mod-tests.txt");
const KILLED: &str = include_str!("logs/killed.txt");
const HANGS: &str = include_str!("logs/hangs.txt");
const NO_SUCH_MODULE: &str = include_str!("logs/no-such-module.txt");
const NEWER_GO: &str = "== run 1 of 1: 0 passed, 1 failed, 0 skipped; the process ended early \
    (exit status: 1)\ngo.mod asks for Go 1.99.0, but this machine has Go 1.27.5. Install Go 1.99.0 \
    or newer\n\n";

/// What a runner says of modules that the patch brings in and nobody has.
fn lacks(test: &str) -> String {
    format!(
        "== run 1 of 1: 0 passed, 1 failed, 0 skipped\nexample.com/x: printed\n\nFAILED {test}\n\
         example.com/dep v1.9.9: the version does not exist. It has not turned up.\n"
    )
}

fn ran(passed: &[&'static str], failed: &[&'static str]) -> Answer {
    Answer::Ran(passed.to_vec(), failed.to_vec())
}

fn all_passed() -> Answer {
    ran(&[COMPILES, TESTS_COMPILE, SUM], &[])
}

/// Has the only patch fail with this answer and log, and returns the rejection and the text of the
/// problem.
async fn turned_down(log: &str, list: &'static str, answer: Answer) -> [String; 2] {
    let b = Bench::expanded().await;
    let runner = b.handle(names::RUNNER);
    let kit = own_tests(&b.world, "b", list);
    out_kind(&runner, DEV, &kit).await.unwrap();
    let log = b.world.blobs().put(log.as_bytes()).await.unwrap();
    let _runner = b.runner_with_log(log, move |r: &VerifyRequest| {
        let answer = match r.phase {
            Phase::Control => ran(&[], &[COMPILES, TESTS_COMPILE, SUM]),
            Phase::Green => answer.clone(),
            _ => all_passed(),
        };
        Answer::About(list, Box::new(answer))
    });
    b.offer("bob", "b", PATCH).await;
    let actor = b.actor_with(MergeConfig {
        max_rounds: 1,
        ..b.config("b")
    });
    let outcome = one(&actor).await;
    let Outcome::Rejected { detail, next, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(next, Next::Exhausted);
    let problem = b.problems().await.remove(0).text.clone();
    [detail, problem]
}

/// The lines that both texts have about the log.
fn lines([detail, problem]: &[String; 2]) -> Vec<&str> {
    assert!(problem.ends_with(detail), "{detail}\n{problem}");
    let all = detail.lines().skip_while(|l| !l.starts_with("log of the"));
    let all = all.skip(1).take_while(|l| l.starts_with("  "));
    all.map(str::trim_start).collect()
}

/// The commonest mistake of all: the code is adapted, and go.mod still names the old version.
#[tokio::test]
async fn why_it_does_not_build_with_its_own_go_mod() {
    assert!(OWN_BUILD.contains(mas_go::NOT_ALONE));
    let failed = ran(&[COMPILES, TESTS_COMPILE, SUM], &[OWN]);
    let texts = turned_down(OWN_BUILD, IN_GO, failed).await;
    let says =
        "It does not build with its own go.mod: invoice/invoice.go:14:40: p.Amount undefined \
                (type prices.Price has no field or method Amount)";
    assert_eq!(lines(&texts), [says]);
}

/// With the old version some tests fail. Their names, that version and what to do are there.
#[tokio::test]
async fn why_its_tests_do_not_pass_with_its_own_go_mod() {
    assert!(OWN_TESTS.contains(mas_go::TESTS_NOT_ALONE));
    let failed = ran(&[COMPILES, TESTS_COMPILE, SUM], &[OWN]);
    let texts = turned_down(OWN_TESTS, IN_GO, failed).await;
    let lines = lines(&texts);
    assert!(lines[0].starts_with(mas_go::TESTS_NOT_ALONE), "{lines:?}");
    assert!(lines[0].contains("example.com/catalog v1.0.0"), "{lines:?}");
    for i in 0..6 {
        let test = format!("example.com/invoice/invoice.TestLine{i}");
        assert_eq!(lines[i + 1], test);
    }
    assert!(lines[7].starts_with("go.mod has to require"), "{lines:?}");
    assert!(lines.len() <= 10, "{lines:?}");
}

/// A module that the patch has made up, once the runner has waited long enough for it. What counts
/// is what it says last, whichever test needed the module.
#[tokio::test]
async fn which_module_nobody_has() {
    for (test, failed) in [
        (OWN, ran(&[COMPILES, TESTS_COMPILE, SUM], &[OWN])),
        (COMPILES, ran(&[], &[COMPILES])),
        (TESTS_COMPILE, ran(&[COMPILES], &[TESTS_COMPILE])),
    ] {
        let texts = turned_down(&lacks(test), IN_GO, failed).await;
        let says = "example.com/dep v1.9.9: the version does not exist. It has not turned up.";
        assert_eq!(lines(&texts), [says], "{test}");
    }
}

/// The same as the runner writes it now. If the compiler complains as well, that comes after it.
#[tokio::test]
async fn what_the_runner_says_comes_before_the_compiler() {
    let other = "invoice/other.go:3:1: syntax error: unexpected }";
    let (head, rest) = NO_SUCH_MODULE.split_once('\n').unwrap();
    let both = format!("{head}\n{other}\n{rest}");
    for (log, more) in [(NO_SUCH_MODULE, None), (&both, Some(other))] {
        let texts = turned_down(log, IN_GO, ran(&[], &[COMPILES])).await;
        let lines = lines(&texts);
        assert!(
            lines[0].starts_with("example.com/decimal v1.3.1: "),
            "{lines:?}"
        );
        assert!(
            lines[2].starts_with("If it does not exist, take it out"),
            "{lines:?}"
        );
        assert_eq!(lines.get(3).copied(), more, "{lines:?}");
    }
}

/// The adapter has given up, and says why at the end. What tests have printed before is not taken
/// for that.
#[tokio::test]
async fn why_a_run_was_cut_off() {
    let killed = "the tests of example.com/invoice/invoice were killed, or not started: signal: \
                  killed";
    let newer = "go.mod asks for Go 1.99.0, but this machine has Go 1.27.5. Install Go 1.99.0 or \
                 newer";
    for (log, says) in [(KILLED, killed), (NEWER_GO, newer)] {
        let texts = turned_down(log, IN_GO, ran(&[], &[EXITED])).await;
        assert_eq!(lines(&texts), [says]);
    }
    assert!(HANGS.contains(mas_go::NO_TIME_LEFT));
    let texts = turned_down(HANGS, IN_GO, ran(&[], &[TIMED_OUT])).await;
    let says = [
        "There is no time left after 11s.",
        "Still running: example.com/invoice/invoice.TestHangs",
    ];
    assert_eq!(lines(&texts), says);
}

/// The adapter has not got to say anything: it was killed itself, or tests in Python have ended the
/// process that they share with it. Then there is only what the runner has seen.
#[tokio::test]
async fn what_tests_have_printed_is_not_taken_for_a_reason() {
    let log = |problem: &str| {
        format!("== run 1 of 1: 0 passed, 1 failed, 0 skipped; {problem}\nInstall Go 9\n\n")
    };
    for (list, exit) in [
        (IN_GO, "the process ended early (signal: 9 (SIGKILL))"),
        ("in python", "the process ended early (exit status: 1)"),
    ] {
        let texts = turned_down(&log(exit), list, ran(&[], &[EXITED])).await;
        assert_eq!(lines(&texts), [exit]);
    }
    // There is no other word of these.
    let why = "the report cannot be trusted: a test has no result";
    let texts = turned_down(&log(why), "in python", ran(&[], &["mas-runner:report"])).await;
    assert_eq!(lines(&texts), [why]);
    let why = "killed at the timeout";
    let texts = turned_down(&log(why), IN_GO, ran(&[], &[TIMED_OUT])).await;
    assert!(lines(&texts).is_empty());
    assert!(
        texts[0].contains("the time limit was reached"),
        "{}",
        texts[0]
    );
}

/// The same for a problem with a realm's tests without the patch.
#[tokio::test]
async fn a_problem_with_a_realm_says_why_too() {
    for (log, failed, says) in [
        (
            OWN_BUILD,
            ran(&[COMPILES, TESTS_COMPILE], &[OWN]),
            "p.Amount undefined",
        ),
        (KILLED, ran(&[], &[EXITED]), "were killed, or not started"),
    ] {
        let b = Bench::expanded().await;
        let kit = own_tests(&b.world, "b", IN_GO);
        out_kind(&b.handle(names::RUNNER), DEV, &kit).await.unwrap();
        let log = b.world.blobs().put(log.as_bytes()).await.unwrap();
        let _runner = b.runner_with_log(log, move |r| {
            let answer = match r.phase {
                Phase::Control => Answer::Signed(TestResult::Failed),
                _ => failed.clone(),
            };
            Answer::About(IN_GO, Box::new(answer))
        });
        b.offer("bob", "b", PATCH).await;
        deferred(one(&b.actor("b")).await);
        let text = b.problems().await.remove(0).text.clone();
        assert!(text.contains(says), "{text}");
        assert!(!text.contains("not the adapter"), "{text}");
    }
}
