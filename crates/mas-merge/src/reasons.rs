//! What the log of a run says about why it failed. People get these lines in rejections and
//! problems, where few would think of fetching a log.
//!
//! A log has what the adapter and the tests have printed, both. Only what the adapter says, or the
//! runner, is a reason; tests may print whatever they like.

use mas_trust::TestExecution;
use mas_vocab::Framework;

use crate::evidence::{Answer, BY_RUNNER, COMPILES, OWN_GO_MOD, OWN_GO_MOD_LOG, TESTS_COMPILE};
use crate::settle::cut;

/// Most lines shown of what the compiler says, and of the tests that a reason names; most
/// characters of each.
pub(crate) const LINES: usize = 10;
const LINE: usize = 300;
/// Most lines of any other reason.
const FEW: usize = 4;

/// Begins the line under a run whose tests have failed, in what the adapter and the runner write.
const FAILED: &str = "FAILED ";
/// What the adapter for Go says when there is no time left, and where it was then.
const NO_TIME: &str = "There is no time left after ";
const WHERE: [&str; 3] = ["Still running: ", "No test was running. ", "Packages were "];
/// How the runner says that the adapter ended by itself without a result. That for Go says why at
/// the end of its output, and nothing comes after that.
const GAVE_UP: &str = "(exit status: 1)";
/// How it says that the time was up.
const AT_THE_TIMEOUT: &str = "at the timeout";

/// The lines of a run's log that say why it failed, as far as the tests' names do not.
/// `framework` is that of the tests, if it is known.
pub(crate) fn reasons(answer: &Answer, log: &str, framework: Option<Framework>) -> Vec<String> {
    let mut found = Vec::new();
    if !answer.compiled() {
        for test in [COMPILES, TESTS_COMPILE] {
            if found.is_empty() && answer.failed(test) {
                found.extend(below_failed(log, test));
            }
        }
        // After that: what the runner says of a module that is missing explains the most.
        found.extend(complaints(log));
    }
    if answer.failed(OWN_GO_MOD) {
        found.extend(about_go_mod(log));
    }
    if ended_early(answer) {
        found.extend(why_it_ended(log, framework));
    }
    let lines = found.into_iter();
    lines.map(|line| cut(line.to_owned(), LINE)).collect()
}

/// The last lines of a log, if nothing in it is known to be a reason.
pub(crate) fn last_lines(log: &str) -> Vec<String> {
    let last = log.lines().rev().filter(|line| !line.trim().is_empty());
    let mut last: Vec<String> = last.take(LINES).map(|l| cut(l.to_owned(), LINE)).collect();
    last.reverse();
    last
}

/// The lines of a log in which Go's compiler or vet complains about a place in the code, each
/// once.
fn complaints(log: &str) -> Vec<&str> {
    let mut found = Vec::new();
    for line in log.lines() {
        let line = line.strip_prefix("vet: ").unwrap_or(line);
        // What tests print about a place is indented, or has no column.
        let Some((path, rest)) = line.split_once(".go:") else {
            continue;
        };
        let mut rest = rest.splitn(3, ':');
        let mut number = || {
            rest.next()
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        };
        // Nor does it matter what the adapter has not checked.
        let has_place = !path.contains(": ") && number() && number() && rest.next().is_some();
        if has_place && !path.starts_with(char::is_whitespace) && !found.contains(&line) {
            found.push(line);
            if found.len() == LINES {
                break;
            }
        }
    }
    found
}

/// Why a module does not fit its own go.mod. The adapter says it before it says that this failed,
/// and the runner after that.
fn about_go_mod(log: &str) -> Vec<&str> {
    let lines: Vec<&str> = log.lines().collect();
    let begins = |line: &&str| OWN_GO_MOD_LOG.iter().any(|b| line.starts_with(b));
    // Comes after all that the tests have printed.
    let Some(from) = lines.iter().rposition(begins) else {
        return below_failed(log, OWN_GO_MOD);
    };
    let (mut found, mut tests, mut others) = (Vec::new(), 0, 0);
    let said = lines[from..].iter().filter(|line| !line.trim().is_empty());
    for line in said.take_while(|line| !line.starts_with(FAILED)) {
        // Names of tests are right below the first line, one to a line, and have no spaces.
        let is_test = others == 1 && !line.contains(char::is_whitespace);
        let (count, most) = match is_test {
            true => (&mut tests, LINES),
            false => (&mut others, FEW),
        };
        *count += 1;
        if *count <= most {
            found.push(*line);
        }
    }
    found
}

/// What is right below the last line that says that a test has failed. The runner puts there what
/// it has to say about it.
fn below_failed<'a>(log: &'a str, test: &str) -> Vec<&'a str> {
    let lines: Vec<&str> = log.lines().collect();
    let has_failed = |line: &&str| line.strip_prefix(FAILED) == Some(test);
    let Some(at) = lines.iter().rposition(has_failed) else {
        return Vec::new();
    };
    // The adapter writes such a line, too, and tests may have run after it. There it follows the
    // reason, while an empty line comes before what the runner adds.
    if test != OWN_GO_MOD && at > 0 && !lines[at - 1].is_empty() {
        return Vec::new();
    }
    let below = lines[at + 1..].iter();
    let below = below.take_while(|line| !line.trim().is_empty() && !line.starts_with(FAILED));
    below.take(FEW).copied().collect()
}

/// Whether something else is wrong with a run than what its tests have shown, so that they may not
/// even have run.
fn ended_early(answer: &Answer) -> bool {
    let explained = [
        TestExecution::TESTS_USE_WHAT_IS_GONE,
        TestExecution::BROKEN,
        TestExecution::BUILDS_ALONE,
    ];
    let failed = answer.run().map_or(&[][..], |run| &run.failed_tests);
    let mut failed = failed.iter().map(String::as_str);
    failed.any(|test| test.starts_with(BY_RUNNER) && !explained.contains(&test))
}

/// What the adapter said when a run ended before it had a result, or else what the runner has seen.
fn why_it_ended(log: &str, framework: Option<Framework>) -> Vec<&str> {
    let Some((problem, said)) = first_bad_run(log) else {
        return Vec::new();
    };
    // The adapter for Python shares its process with the tests, so any word could be theirs.
    let in_go = framework == Some(Framework::GoTest);
    if in_go && problem.ends_with(GAVE_UP) {
        let last = said.into_iter().rev().find(|line| !line.trim().is_empty());
        return last.into_iter().collect();
    }
    if !problem.ends_with(AT_THE_TIMEOUT) {
        return vec![problem];
    }
    // That it was the time limit is known. Which tests were running then may be news.
    let no_time = said.iter().position(|line| line.starts_with(NO_TIME));
    let Some(at) = no_time.filter(|_| in_go) else {
        return Vec::new();
    };
    let is_where = |line: &&str| WHERE.iter().any(|begin| line.starts_with(begin));
    let more = said[at + 1..].iter().copied().filter(is_where);
    [said[at]].into_iter().chain(more.take(FEW - 1)).collect()
}

/// Several runs have one log. Of the first with which something was wrong, what the runner says of
/// that, and the output.
fn first_bad_run(log: &str) -> Option<(&str, Vec<&str>)> {
    let lines: Vec<&str> = log.lines().collect();
    let mut heads = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        if line.starts_with(&format!("== run {} of ", heads.len() + 1)) {
            heads.push(at);
        }
    }
    let ends = heads.iter().skip(1).copied().chain([lines.len()]);
    heads.iter().zip(ends).find_map(|(&head, end)| {
        let (_, problem) = lines[head].split_once("; ")?;
        Some((problem, lines[head + 1..end].to_vec()))
    })
}
