//! What is different about work on a ticket (section 14.5): what the agent is told, which files
//! it may change, and the file in which it reports.

use std::fs;
use std::io::{self, Read};
use std::path::Path;

use mas_trust::TaskRole;
use mas_vocab::kinds::{Found, Report, ReportOutcome, Wants};
use mas_vocab::{one_line, TestFiles, WorkspaceDiff};
use serde::Deserialize;

use crate::secrets::clip;
use crate::workspace::Contents;

/// Where an agent leaves its report, at the root of its workspace.
pub(crate) const REPORT_FILE: &str = "MAS_REPORT.json";
/// Longest one that is read. The largest report allowed takes a third of it, unless much in it is
/// written as escapes.
const MAX_FILE: u64 = 1 << 20;
/// Most jobs that one may name in `needs`, as in what is handed in.
const MAX_NEEDS: usize = Report::MAX_NEEDS;
/// How many files a reason names, and how much of the path of each.
const MAX_NAMED: usize = 5;
const MAX_PATH: usize = 120;

/// What is in that file. Agents write it themselves, so everything may be missing, but nothing
/// can be misspelt without a word: it would be lost.
#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct ReportFile {
    pub(crate) outcome: Option<ReportOutcome>,
    pub(crate) summary: Option<String>,
    pub(crate) needs: Vec<String>,
    pub(crate) found: Vec<Found>,
}

impl ReportFile {
    /// Takes the file out of the workspace, so that it does not get into the patch. If there is
    /// none, nothing is said in it. The error is a reason for people. Blocks.
    pub(crate) fn take(workspace: &Path) -> Result<Self, String> {
        let path = workspace.join(REPORT_FILE);
        let unreadable = |e: io::Error| format!("{REPORT_FILE} cannot be read: {e}");
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {}
            // A link could lead to a key of the person's, and a pipe may never end.
            Ok(_) => return Err(format!("{REPORT_FILE} is no plain file")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(unreadable(e)),
        }
        let mut text = Vec::new();
        let file = fs::File::open(&path).map_err(unreadable)?;
        let read = file.take(MAX_FILE + 1).read_to_end(&mut text);
        if read.map_err(unreadable)? as u64 > MAX_FILE {
            return Err(format!("{REPORT_FILE} has more than {MAX_FILE} bytes"));
        }
        let report: Self = serde_json::from_slice(&text)
            .map_err(|e| format!("{REPORT_FILE} is not as it was described: {e}"))?;
        if let Some(outcome @ ReportOutcome::TestsDoNotApply) = report.outcome {
            return Err(format!(
                "{REPORT_FILE} has the outcome \"{outcome}\", which is not for an agent to say"
            ));
        }
        if report.needs.len() > MAX_NEEDS {
            return Err(format!(
                "{REPORT_FILE} names {} jobs in \"needs\", at most {MAX_NEEDS} are allowed",
                report.needs.len()
            ));
        }
        fs::remove_file(&path).map_err(|e| format!("{REPORT_FILE} cannot be removed: {e}"))?;
        Ok(report)
    }
}

/// What an agent with a task of this role is told besides the task's brief. `files` are the
/// realm's tests, if the worker knows their kind. If `only_new`, those that are there have to stay
/// as they are ([`mas_vocab::keeps_tests`]).
pub(crate) fn instructions(
    role: TaskRole,
    files: Option<&TestFiles>,
    only_new: bool,
) -> Vec<String> {
    let tests = files.map_or_else(String::new, |files| {
        format!(
            ", which are those that match `{}`",
            files.globs().join("` or `")
        )
    });
    let mut told = match role {
        TaskRole::Test => vec![
            "Write tests that show what is asked for. They have to fail now, as the code for it is \
             missing; it does not matter if they cannot even be compiled or imported without it. \
             Leave that code to somebody else, who will see your tests but not you. So test what \
             the code does and not how, and nothing that is not asked for. The code has to pass the \
             tests that are there now as well, so do not contradict them."
                .to_owned(),
            match only_new {
                true => format!(
                    "Write your tests in new files{tests}. Work that changes, renames or deletes \
                     any file that is there, or adds others, is turned down, so remove what running \
                     the tests leaves behind. All tests that are there have to be run next to yours \
                     as they are without them, so add nothing that leaves some out, such as a \
                     `TestMain` or `load_tests`. If one of them contradicts what is asked for, \
                     report `blocked` and say which."
                ),
                false => format!(
                    "Change, add or delete only test files{tests}. Work that touches any other file \
                     is turned down, so remove what running the tests leaves behind."
                ),
            },
        ],
        TaskRole::Code => vec![
            "The tests for this are in the repository already, and fail. Write the code that makes \
             them pass, and keep the other tests passing."
                .to_owned(),
            format!(
                "Do not change, add or delete test files{tests}: such work is turned down. If the \
                 tests for this ask for the wrong thing, leave them and report `tests-wrong`."
            ),
        ],
        TaskRole::Answer => vec![
            "Find out what is asked, and write the answer for people who have not seen what you \
             have. You may change files to find out, but no change is kept."
                .to_owned(),
        ],
        TaskRole::Expand | TaskRole::Adapt | TaskRole::Contract => return Vec::new(),
    };
    told.extend(how_to_report(role));
    told
}

/// How the result is read.
fn how_to_report(role: TaskRole) -> [String; 3] {
    let tests_wrong = match role {
        TaskRole::Code => {
            ", or \"tests-wrong\" if the tests for this ask for the wrong thing: say in the \
             summary which, and why"
        }
        _ => "",
    };
    let (kept, summary, wants) = match role {
        TaskRole::Answer => (
            "",
            "is the whole answer, or what is in the way of one",
            Wants::Answer,
        ),
        _ => (
            " Unless it is \"done\", no change of yours is kept.",
            "says what you did, or what is in the way",
            Wants::Code,
        ),
    };
    [
        format!(
            "To report more than your last message can say, write the file {REPORT_FILE} in the \
             directory you begin in, with a JSON object like {{\"outcome\": \"done\", \"summary\": \
             \"...\", \"needs\": [\"2\"], \"found\": [{{\"title\": \"...\", \"description\": \
             \"...\", \"realm\": \"pricing\", \"wants\": \"{wants}\", \"needed\": true}}]}}. All of it \
             is optional but the titles, and nothing else may be in it. The file does not become \
             part of your work."
        ),
        format!(
            "`outcome` is \"done\", or \"blocked\" if you cannot go on before other work is \
             done{tests_wrong}.{kept} `summary` {summary}; without it, your last message counts as \
             that. If you are blocked by a question that only a person can answer, ask it there and \
             name no other work. The job then stands still until somebody answers, so decide \
             yourself what you can."
        ),
        format!(
            "`needs` has the numbers of those jobs of this ticket that have to be done first. \
             `found` has other work that you came across, for others to do: work in another \
             repository, whose `realm` you name, or work in this one beyond what you were asked. \
             `needed` is true if the ticket cannot do without it; the rest gets tickets of its own. \
             `wants` is \"code\" or \"answer\". The `description` is for somebody who has not seen \
             your work. `needs` may have {MAX_NEEDS} entries and `found` {}, with titles of {} \
             characters and descriptions of {} bytes at most, and as much in the summary.",
            Report::MAX_FOUND,
            Report::MAX_TITLE_CHARS,
            Report::MAX_TEXT_BYTES
        ),
    ]
}

/// Why nothing can be done with the work if the agent has put its report below the root, where
/// nobody looks for it. `before` and `now` are what was in its workspace and what is. Not even
/// git would tell where it is, as the repository can ignore that place.
pub(crate) fn misplaced(before: &Contents, now: &Contents) -> Option<String> {
    now.new_below(before, REPORT_FILE).map(not_at_the_root)
}

fn not_at_the_root(path: &str) -> String {
    let path = clip(&one_line(path), MAX_PATH);
    format!("the agent has left its report at {path}, not at the root of its workspace")
}

/// Why a patch with these changes would be turned down, if it would: who writes the tests does not
/// write the code, and who writes the code does not change what judges it. For `only_new`, see
/// [`instructions`].
pub(crate) fn out_of_place(
    role: TaskRole,
    files: Option<&TestFiles>,
    only_new: bool,
    diff: &WorkspaceDiff,
) -> Option<String> {
    let is_report = |path: &&String| path.rsplit('/').next() == Some(REPORT_FILE);
    if let Some(path) = diff.touched.iter().find(is_report) {
        return Some(not_at_the_root(path));
    }
    let files = files?;
    let (tests, others): (Vec<_>, Vec<_>) = diff.touched.iter().partition(|p| files.is_test(p));
    let (what, wrong) = match role {
        TaskRole::Test if others.is_empty() && only_new => (
            "was to leave the tests alone that are there",
            diff.existing.iter().collect(),
        ),
        TaskRole::Test => ("was to change nothing but tests", others),
        TaskRole::Code => ("was not to change any test", tests),
        _ => return None,
    };
    let wrong = wrong.into_iter().map(|p| clip(&one_line(p), MAX_PATH));
    let wrong: Vec<_> = wrong.collect();
    let total = wrong.len();
    let named = wrong.into_iter().take(MAX_NAMED).collect();
    (total > 0).then(|| format!("the agent {what}, but has changed {}", listed(named, total)))
}

/// These names, and how many more there are of `total`.
pub(crate) fn listed(mut named: Vec<String>, total: usize) -> String {
    if total > named.len() {
        named.push(format!("and {} more", total - named.len()));
    }
    named.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use mas_vocab::{Framework, RepoDir};

    fn write(text: impl AsRef<[u8]>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(REPORT_FILE), text).unwrap();
        dir
    }

    #[test]
    fn a_report_is_read_and_taken_away() {
        let dir = tempfile::tempdir().unwrap();
        let none = ReportFile::take(dir.path()).unwrap();
        assert_eq!(none, ReportFile::default());

        let dir = write(
            r#"{"outcome": "blocked", "needs": ["2"],
                "found": [{"title": "Caf\u00e9", "realm": "pricing", "needed": true}]}"#,
        );
        let report = ReportFile::take(dir.path()).unwrap();
        assert_eq!(report.outcome, Some(ReportOutcome::Blocked));
        assert_eq!(
            (report.summary, &*report.needs),
            (None, &["2".to_owned()][..])
        );
        assert_eq!(report.found[0].title, "Café");
        assert!(report.found[0].needed);
        assert!(!dir.path().join(REPORT_FILE).exists());
        assert_eq!(ReportFile::take(write("{}").path()).unwrap(), none);
    }

    #[test]
    fn what_is_no_report_is_refused() {
        let long = format!("{{\"summary\": \"{}\"}}", "x".repeat(MAX_FILE as usize));
        let deep = "[".repeat(100_000);
        let needs = |n| format!("{{\"needs\": [{}]}}", vec!["\"1\""; n].join(", "));
        let taken = ReportFile::take(write(needs(MAX_NEEDS)).path()).unwrap();
        assert_eq!(taken.needs.len(), MAX_NEEDS);
        let many = needs(MAX_NEEDS + 1);
        for (text, why) in [
            ("", "EOF"),
            ("Done.", "expected value"),
            ("{\"summary\": \"\u{1}\"}", "control character"),
            ("{} {}", "trailing"),
            (r#"{"sumary": "x"}"#, "unknown field `sumary`"),
            (r#"{"outcome": "finished"}"#, "unknown variant"),
            (r#"{"summary": "a", "summary": "b"}"#, "duplicate field"),
            (
                r#"{"found": [{"description": "x"}]}"#,
                "missing field `title`",
            ),
            (
                r#"{"found": [{"title": "x", "priority": 1}]}"#,
                "unknown field",
            ),
            (&deep, "is not as it was described"),
            (&long, "more than 1048576 bytes"),
            (
                &many,
                "names 101 jobs in \"needs\", at most 100 are allowed",
            ),
        ] {
            let said = ReportFile::take(write(text).path()).unwrap_err();
            assert!(
                said.starts_with(REPORT_FILE) && said.contains(why),
                "{said}"
            );
        }
        let said = ReportFile::take(write(b"{\"summary\": \"\xff\"}").path());
        assert!(said.is_err());
    }

    /// What such a link leads to would be published, and nobody writes to the pipe.
    #[cfg(unix)]
    #[test]
    fn only_a_plain_file_is_a_report() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(REPORT_FILE);
        let secret = dir.path().join("secret");
        fs::write(&secret, r#"{"summary": "a key"}"#).unwrap();
        let refused = || {
            let said = ReportFile::take(dir.path()).unwrap_err();
            assert_eq!(said, "MAS_REPORT.json is no plain file");
        };
        std::os::unix::fs::symlink(&secret, &path).unwrap();
        refused();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("nowhere", &path).unwrap();
        refused();
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        refused();
        fs::remove_dir(&path).unwrap();
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success());
        refused();
        assert!(secret.exists());
    }

    fn files(framework: Framework, dir: &str) -> TestFiles {
        TestFiles::new(framework, RepoDir::new(dir).unwrap()).unwrap()
    }

    #[test]
    fn each_role_keeps_to_its_files() {
        let python = files(Framework::PythonUnittest, "tests");
        let go = files(Framework::GoTest, ".");
        // What is there has a name with "old" in it.
        let changes = |touched: &[&str]| {
            let touched: Vec<_> = touched.iter().map(|p| (*p).to_owned()).collect();
            let existing = touched.iter().filter(|p| p.contains("old")).cloned();
            WorkspaceDiff {
                diff: Vec::new(),
                existing: existing.collect(),
                touched,
            }
        };
        let why = |role, files: &TestFiles, touched: &[&str]| {
            let found =
                [true, false].map(|n| out_of_place(role, Some(files), n, &changes(touched)));
            assert_eq!(found[0], found[1]);
            found[0].clone()
        };
        use TaskRole::{Code, Test};
        assert_eq!(
            why(Test, &python, &["tests/test_a.py", "tests/a.json"]),
            None
        );
        assert_eq!(why(Code, &python, &["app.py", "docs/tests.md"]), None);
        assert_eq!(why(Test, &go, &["a/x_test.go", "a/testdata/x"]), None);
        assert_eq!(why(Code, &go, &["a/x.go", "go.mod"]), None);
        assert_eq!(
            why(Test, &go, &["a/x_test.go", "a/x.go"]).unwrap(),
            "the agent was to change nothing but tests, but has changed a/x.go"
        );
        // One deleted test is enough.
        assert_eq!(
            why(Code, &python, &["app.py", "tests/test_a.py"]).unwrap(),
            "the agent was not to change any test, but has changed tests/test_a.py"
        );
        let changed = changes(&["tests/new.json", "tests/old.json", "tests/test_old.py"]);
        assert_eq!(out_of_place(Test, Some(&python), false, &changed), None);
        assert_eq!(
            out_of_place(Test, Some(&python), true, &changed).unwrap(),
            "the agent was to leave the tests alone that are there, but has changed \
             tests/old.json, tests/test_old.py"
        );
        let many = ["1", "2", "3", "4", "5", "6", "7"];
        let many = why(Test, &python, &many).unwrap();
        assert!(
            many.ends_with("has changed 1, 2, 3, 4, 5, and 2 more"),
            "{many}"
        );
        // It would be merged, and be in the way of every report after that.
        for role in [Test, Code] {
            let why = why(role, &go, &["a/MAS_REPORT.json"]).unwrap();
            assert!(
                why.contains("at a/MAS_REPORT.json, not at the root"),
                "{why}"
            );
        }
        // The next agent reads the reason, and people do in the log.
        for path in ["a\nb", "a\nb/MAS_REPORT.json"] {
            let why = why(Test, &python, &[path]).unwrap();
            assert!(why.contains("a\\nb") && !why.contains('\n'), "{why}");
        }
    }

    #[test]
    fn agents_are_told_their_part_and_no_other() {
        let go = files(Framework::GoTest, "op");
        let told = |role| instructions(role, Some(&go), false).join("\n");
        let globs = "`op/**/*_test.go` or `op/**/testdata/**`";
        let (test, code) = (told(TaskRole::Test), told(TaskRole::Code));
        assert!(
            test.contains("only test files") && test.contains(globs),
            "{test}"
        );
        assert!(
            code.contains("Do not change") && code.contains(globs),
            "{code}"
        );
        let only_new = instructions(TaskRole::Test, Some(&go), true).join("\n");
        assert!(
            only_new.contains(&format!("in new files, which are those that match {globs}")),
            "{only_new}"
        );
        assert!(!only_new.contains("Change, add or delete"), "{only_new}");
        for role in [TaskRole::Test, TaskRole::Code, TaskRole::Answer] {
            let text = told(role);
            assert!(text.contains(REPORT_FILE) && text.contains("\"blocked\""));
            let limits = "`needs` may have 100 entries and `found` 20,";
            assert!(text.contains(limits), "{text}");
            let may_say = text.contains("tests-wrong");
            assert_eq!(may_say, role == TaskRole::Code, "{text}");
        }
        assert!(instructions(TaskRole::Adapt, Some(&go), true).is_empty());
    }

    /// Whoever copies the example must not be turned down for it.
    #[test]
    fn the_example_is_a_report() {
        let [example, ..] = how_to_report(TaskRole::Test);
        let (from, to) = (example.find('{').unwrap(), example.rfind('}').unwrap());
        let report = ReportFile::take(write(&example[from..=to]).path()).unwrap();
        assert_eq!(report.found.len(), 1);
    }
}
