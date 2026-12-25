//! What is different for each test framework: the program with which an agent tests its
//! change, and what agents are told that no other framework needs.

use std::io;
use std::path::Path;
use std::time::Duration;

use mas_go::{Check, Go, GoError, CHECK, OLD_PATH_OFF_TAG};
use mas_harness::exit_status;
use mas_trust::{FixtureRef, TaskRole};
use mas_vocab::kinds::Realm;
use mas_vocab::{Framework, RepoDir};

use crate::go_mod;
use crate::secrets::looks_secret;

/// Exit status of the program if there was no test to run.
pub(crate) const NOTHING_TESTED: i32 = 5;
/// The checkout an agent works in, in a run directory, and that of the provider.
pub(crate) const WORKSPACE: &str = "workspace";
pub(crate) const FIXTURE: &str = "fixture";
/// Longest time for running Go's tests once: what a runner takes unless told otherwise.
const GO_RUN: Duration = Duration::from_secs(300);

/// Why there is no program to test with.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CheckError {
    #[error("creating a workspace: {0}")]
    Io(#[from] io::Error),
    #[error("tests in Go cannot be run on this machine: {0}")]
    Go(#[from] GoError),
}

/// The tests of a realm, as an agent with a task of some role runs them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tests {
    framework: Framework,
    /// The realm's `test_dir`.
    dir: RepoDir,
    role: TaskRole,
}

impl Tests {
    /// `None` if they are of a kind the worker does not know.
    pub(crate) fn of(realm: &Realm, role: TaskRole) -> Option<Self> {
        Some(Tests {
            framework: Framework::named(&realm.framework)?,
            dir: realm.test_dir.clone(),
            role,
        })
    }

    /// The provider's checkout in the run directory, and the settings of `MAS_OLD_PATH` that
    /// are judged. A provider is its own.
    fn setting(&self) -> (&'static str, &'static [&'static str]) {
        match self.role {
            TaskRole::Adapt => (FIXTURE, &["on", "off"]),
            TaskRole::Expand | TaskRole::Contract => (WORKSPACE, &["on"]),
        }
    }

    /// Puts the program that runs the tests into a run directory. `go` is the go command, and
    /// `left` the time there is for the run. For Python, nothing is run here.
    pub(crate) async fn leave_check(
        &self,
        run_dir: &Path,
        go: &Path,
        left: Duration,
    ) -> Result<(), CheckError> {
        let (provider, old_path) = self.setting();
        match self.framework {
            Framework::PythonUnittest => {
                // A JSON string is a Python string as well, and so are lists of them.
                let dir = serde_json::Value::from(self.dir.as_str());
                let old_path = serde_json::Value::from(old_path);
                let body = include_str!("check.py");
                let script = format!(
                    "TEST_DIR = {dir}\nPROVIDER = \"{provider}\"\nOLD_PATH = {old_path}\n\n{body}"
                );
                std::fs::write(run_dir.join("check.py"), script)?;
            }
            Framework::GoTest => {
                let check = Check {
                    workspace: WORKSPACE.into(),
                    provider: provider.into(),
                    module: self.dir.to_string(),
                    old_path: old_path.iter().map(|s| (*s).to_owned()).collect(),
                    seconds: GO_RUN.min(left).as_secs().max(1),
                };
                let go = Go::find(go, run_dir).await?;
                go.leave_check(run_dir, &check).await?;
            }
        }
        Ok(())
    }

    /// Runs that program in the place of an agent. Returns its exit status, or `None` if it
    /// did not come to an end.
    pub(crate) async fn run_check(&self, run_dir: &Path, limit: Duration) -> Option<i32> {
        let workspace = run_dir.join(WORKSPACE);
        match self.framework {
            Framework::PythonUnittest => {
                let args = ["-B", "../check.py"];
                exit_status("python3", &args, &[], &workspace, limit).await
            }
            Framework::GoTest => {
                let env = environment();
                let env: Vec<_> = env.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
                exit_status(run_dir.join(CHECK), &[], &env, &workspace, limit).await
            }
        }
    }

    /// How to use the program. For agents that can.
    pub(crate) fn how_to_test(&self) -> String {
        let run = match self.framework {
            Framework::PythonUnittest => "python3 ../check.py".to_owned(),
            Framework::GoTest => format!("../{CHECK}"),
        };
        let off = format!("MAS_OLD_PATH=off and the build tag {OLD_PATH_OFF_TAG}");
        let what = match (self.role, self.framework) {
            (TaskRole::Adapt, Framework::PythonUnittest) => {
                "It runs this repository's tests the way they will be judged, once with the \
                 provider's old behaviour and once without."
                    .to_owned()
            }
            (TaskRole::Adapt, Framework::GoTest) => format!(
                "It builds everything and runs this repository's tests the way they will be \
                 judged, once with the provider's old behaviour and once without, that is with \
                 {off}."
            ),
            (TaskRole::Expand, Framework::PythonUnittest) => format!(
                "It runs this repository's tests with the old behaviour, and `{run} off` \
                 without: then tests of the old behaviour fail, and only they may."
            ),
            (TaskRole::Expand, Framework::GoTest) => format!(
                "It builds everything and runs this repository's tests with the old behaviour, \
                 and `{run} off` without, that is with {off}: then tests of the old behaviour \
                 fail, or all of their package if they do not compile any more, and nothing \
                 else may."
            ),
            (TaskRole::Contract, _) => {
                "It runs this repository's tests the way they will be judged.".to_owned()
            }
        };
        let slow = match self.framework {
            Framework::PythonUnittest => "",
            Framework::GoTest => " The first run can take minutes.",
        };
        format!(
            "To test your change, run `{run}`. {what}{slow} The variables MAS_FIXTURE_DIR and \
             MAS_OLD_PATH are set for you; do not set them yourself."
        )
    }

    /// What else to know about a change in this framework's language. Reads the checkouts in
    /// the run directory, so it blocks.
    pub(crate) fn how_to_change(
        &self,
        run_dir: &Path,
        fixture: Option<&FixtureRef>,
    ) -> Option<String> {
        const TAG: &str = OLD_PATH_OFF_TAG;
        match (self.framework, self.role) {
            (Framework::PythonUnittest, _) => None,
            (Framework::GoTest, TaskRole::Adapt) => go_requirement(&self.dir, run_dir, fixture?),
            (Framework::GoTest, TaskRole::Expand) => Some(format!(
                "The old behaviour has two switches. What is decided while the program runs, \
                 such as what it answers, leaves the old out if the environment variable \
                 MAS_OLD_PATH is \"off\". What only the compiler can leave out, such as a field \
                 of a struct or an exported function, goes into two files: one that begins with \
                 `//go:build !{TAG}` declares the old and the new, the other with \
                 `//go:build {TAG}` only the new. Mark the old with a `// Deprecated:` comment \
                 that names what to use instead."
            )),
            (Framework::GoTest, TaskRole::Contract) => Some(format!(
                "Where two files declare the same, one with the build tag {TAG} and one without, \
                 only what the one with the tag declares stays, without its `//go:build` line."
            )),
        }
    }

    /// How else than by a variable the provider's old behaviour is left out, as a sentence
    /// for whoever reads its code.
    pub(crate) fn about_fixture(&self) -> Option<String> {
        match self.framework {
            Framework::PythonUnittest => None,
            Framework::GoTest => Some(format!(
                "So does the build tag {OLD_PATH_OFF_TAG}: what it takes away is in files that \
                 begin with `//go:build !{OLD_PATH_OFF_TAG}`."
            )),
        }
    }
}

/// What a consumer has to know if the go.mod in `dir` requires modules that the provider has.
fn go_requirement(dir: &RepoDir, run_dir: &Path, fixture: &FixtureRef) -> Option<String> {
    let module = dir.in_checkout(&run_dir.join(WORKSPACE));
    let shared = go_mod::required_from(&module, &run_dir.join(FIXTURE));
    if shared.is_empty() {
        return None;
    }
    let versions: Vec<_> = shared
        .iter()
        .map(|path| format!("{path}@{}", fixture.commit))
        .collect();
    let place = match dir.below_root() {
        Some(dir) => format!(" in {dir}/"),
        None => String::new(),
    };
    let vendor = match module.join("vendor/modules.txt").is_file() {
        true => ", then `go mod vendor`",
        false => "",
    };
    Some(format!(
        "The provider has {}, which go.mod requires. The tests use ../fixture instead: add \
         neither a `replace` nor a go.work for that. But others must be able to build this \
         repository, too, so go.mod has to require a version with the new behaviour: run \
         `go get {}`{place}{vendor}. If that version cannot be had, leave go.mod and go.sum \
         alone and say so in your summary.",
        shared.join(" and "),
        versions.join(" "),
    ))
}

/// The environment of this process, as an agent's programs have it: git and Go need much of it
/// to get at private modules, and tests may as well. What belongs to the space, or looks like a
/// credential, is left out.
fn environment() -> Vec<(String, String)> {
    let all = std::env::vars_os();
    let readable = all.filter_map(|(n, v)| Some((n.into_string().ok()?, v.into_string().ok()?)));
    readable
        .filter(|(name, _)| !name.starts_with("MAS_") && !looks_secret(name))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROLES: [TaskRole; 3] = [TaskRole::Adapt, TaskRole::Expand, TaskRole::Contract];

    fn tests(framework: Framework, dir: &str, role: TaskRole) -> Tests {
        Tests {
            framework,
            dir: RepoDir::new(dir).unwrap(),
            role,
        }
    }

    #[test]
    fn python_is_told_nothing_about_go() {
        let nowhere = Path::new("/nonexistent");
        for role in ROLES {
            let tests = tests(Framework::PythonUnittest, "tests", role);
            let text = tests.how_to_test();
            assert!(text.starts_with("To test your change, run `python3 ../check.py`. It runs"));
            assert!(!text.contains("build"), "{text}");
            assert_eq!(tests.how_to_change(nowhere, None), None);
            assert_eq!(tests.about_fixture(), None);
        }
    }

    #[test]
    fn go_is_told_of_both_switches() {
        for role in ROLES {
            let tests = tests(Framework::GoTest, ".", role);
            let text = tests.how_to_test();
            assert!(text.starts_with("To test your change, run `../check/run`. It "));
            let more = tests.how_to_change(Path::new("/nonexistent"), None);
            // A consumer that does not require the provider's module has nothing to change
            // about that.
            assert_eq!(more.is_none(), role == TaskRole::Adapt);
            let all = text + &more.unwrap_or_default();
            assert!(all.contains("the build tag mas_old_path_off"), "{all}");
        }
    }

    #[test]
    fn the_requirement_is_raised_where_it_is() {
        let run = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = run.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("fixture/go.mod", "module example.com/p\n");
        write("fixture/api/go.mod", "module example.com/p/api\n");
        write("workspace/go.mod", "module example.com/root\n");
        write(
            "workspace/op/go.mod",
            "require (\n\texample.com/p v1.0.0\n\texample.com/p/api v1.0.0\n)\n",
        );
        write("workspace/op/vendor/modules.txt", "");
        let fixture = FixtureRef {
            realm: "p".into(),
            commit: "c0".into(),
        };
        let told = |dir: &str| {
            let tests = tests(Framework::GoTest, dir, TaskRole::Adapt);
            tests.how_to_change(run.path(), Some(&fixture))
        };
        assert_eq!(told("."), None);
        let text = told("op").unwrap();
        for part in [
            "The provider has example.com/p and example.com/p/api, which",
            "run `go get example.com/p@c0 example.com/p/api@c0` in op/, then `go mod vendor`. If",
        ] {
            assert!(text.contains(part), "{text}");
        }
    }

    #[test]
    fn programs_run_without_what_is_not_theirs() {
        std::env::set_var("MAS_FRAMEWORK_TEST", "x");
        std::env::set_var("FRAMEWORK_TEST_TOKEN", "x");
        let env = environment();
        let has = |name: &str| env.iter().any(|(n, _)| n == name);
        assert!(has("PATH") && !has("MAS_FRAMEWORK_TEST") && !has("FRAMEWORK_TEST_TOKEN"));
    }
}
