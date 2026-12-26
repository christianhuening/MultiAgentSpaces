//! What is different for each test framework: the program with which an agent tests its
//! change, and what agents are told that no other framework needs.

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;

use mas_go::{
    Check, Go, GoError, Settings, CHECK, COMPILES, OLD_PATH_OFF_TAG, TESTS_COMPILE, USES_GONE,
};
use mas_harness::exit_status;
use mas_trust::{Delegation, FixtureRef, TaskRole};
use mas_vocab::kinds::Realm;
use mas_vocab::{CommitId, Framework, RepoDir, TestFiles};

use crate::secrets::looks_secret;
use crate::{go_mod, WorkerConfig};

/// Exit status of the program if there was no test to run.
pub(crate) const NOTHING_TESTED: i32 = 5;
/// The checkout an agent works in, in a run directory, and that of the provider.
pub(crate) const WORKSPACE: &str = "workspace";
pub(crate) const FIXTURE: &str = "fixture";
/// Most that is read of what the program for Go says of tests that use what is gone.
const MAX_SAID: u64 = 64 * 1024;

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
    /// What the realm says about building it, if it is in Go.
    settings: Settings,
    role: TaskRole,
}

impl Tests {
    /// `None` if they are of a kind the worker does not know.
    pub(crate) fn of(realm: &Realm, role: TaskRole) -> Option<Self> {
        Some(Tests {
            framework: Framework::named(&realm.framework)?,
            dir: realm.test_dir.clone(),
            settings: Settings {
                build_tags: realm.go.build_tags.iter().map(|t| t.to_string()).collect(),
                skip_packages: realm
                    .go
                    .skip_packages
                    .iter()
                    .map(|p| p.to_string())
                    .collect(),
            },
            role,
        })
    }

    pub(crate) fn are_in_go(&self) -> bool {
        self.framework == Framework::GoTest
    }

    /// Which files of the repository they are.
    pub(crate) fn files(&self) -> Option<TestFiles> {
        TestFiles::new(self.framework, self.dir.clone()).ok()
    }

    /// The provider's checkout in the run directory, and the settings of `MAS_OLD_PATH` that
    /// are judged. A provider is its own. So is a repository with work for a ticket, as a runner
    /// has it: there is no other then, and no old behaviour to do without.
    fn setting(&self) -> (&'static str, &'static [&'static str]) {
        match self.role {
            TaskRole::Adapt => (FIXTURE, &["on", "off"]),
            TaskRole::Expand
            | TaskRole::Contract
            | TaskRole::Test
            | TaskRole::Code
            | TaskRole::Answer => (WORKSPACE, &["on"]),
        }
    }

    /// Puts the program that runs the tests into a run directory. `base` is the commit that the
    /// agent begins with, and `left` the time there is for the run. For Python, nothing is run
    /// here. Returns how many seconds each step may take, if there is a limit to that.
    pub(crate) async fn leave_check(
        &self,
        run_dir: &Path,
        config: &WorkerConfig,
        base: &CommitId,
        left: Duration,
    ) -> Result<Option<u64>, CheckError> {
        let (provider, old_path) = self.setting();
        match self.framework {
            Framework::PythonUnittest => {
                // A JSON string is a Python string as well, and so are lists and objects of them.
                let dir = serde_json::json!(self.dir.as_str());
                let old_path = serde_json::json!(old_path);
                let test_env = serde_json::json!(config.test_env);
                let body = include_str!("check.py");
                let script = format!(
                    "TEST_DIR = {dir}\nPROVIDER = \"{provider}\"\nOLD_PATH = {old_path}\n\
                     TEST_ENV = {test_env}\n\n{body}"
                );
                std::fs::write(run_dir.join("check.py"), script)?;
                Ok(None)
            }
            Framework::GoTest => {
                let seconds = config.run_timeout.min(left).as_secs().max(1);
                let check = Check {
                    workspace: WORKSPACE.into(),
                    provider: provider.into(),
                    module: self.dir.to_string(),
                    old_path: old_path.iter().map(|s| (*s).to_owned()).collect(),
                    seconds,
                    base: base.to_string(),
                    settings: self.settings.clone(),
                    test_env: config.test_env.clone(),
                };
                let go = Go::find(&config.go, run_dir).await?;
                go.leave_check(run_dir, &check).await?;
                Ok(Some(seconds))
            }
        }
    }

    /// Runs that program in the place of an agent, whose variables are `agent_env`, without the
    /// provider's old behaviour. Returns its exit status, or `None` if it did not come to an end.
    pub(crate) async fn run_check(
        &self,
        run_dir: &Path,
        agent_env: BTreeMap<String, String>,
        limit: Duration,
    ) -> Option<i32> {
        let workspace = run_dir.join(WORKSPACE);
        let (program, args, mut env) = match self.framework {
            Framework::PythonUnittest => {
                let args: &[&str] = &["-B", "../check.py", "off"];
                ("python3".into(), args, BTreeMap::new())
            }
            Framework::GoTest => (run_dir.join(CHECK), &["off"][..], for_modules()),
        };
        env.extend(agent_env);
        let env: Vec<_> = env.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
        exit_status(program, args, &env, &workspace, limit).await
    }

    /// What the compiler says of tests that use what the provider no longer has, if
    /// [`Self::run_check`] has found that the code compiles all the same. An agent can write that,
    /// too, so this is only for a run directory that it did not have. Blocks.
    pub(crate) fn uses_gone(&self, run_dir: &Path) -> Option<String> {
        let path = run_dir.join(USES_GONE);
        // A link could lead to anything.
        let is_file = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file());
        let file = is_file.then(|| std::fs::File::open(&path).ok())??;
        let mut said = Vec::new();
        file.take(MAX_SAID).read_to_end(&mut said).ok()?;
        let said = String::from_utf8_lossy(&said).trim().to_owned();
        (self.are_in_go() && !said.is_empty()).then_some(said)
    }

    /// How to use the program, whose steps may take so many seconds. For agents that can.
    pub(crate) fn how_to_test(&self, seconds: Option<u64>) -> String {
        let run = match self.framework {
            Framework::PythonUnittest => "python3 ../check.py".to_owned(),
            Framework::GoTest => format!("../{CHECK}"),
        };
        let what = match (self.role, self.framework) {
            (TaskRole::Adapt, Framework::PythonUnittest) => {
                "It runs this repository's tests the way they will be judged, once with the \
                 provider's old behaviour and once without."
                    .to_owned()
            }
            (TaskRole::Adapt, Framework::GoTest) => {
                "It builds everything and runs this repository's tests the way they will be \
                 judged, once with the provider's old behaviour and once without, as if that had \
                 been taken out of the provider's code."
                    .to_owned()
            }
            (TaskRole::Expand, Framework::PythonUnittest) => format!(
                "It runs this repository's tests with the old behaviour, and `{run} off` \
                 without: then tests of the old behaviour fail, and only they may."
            ),
            (TaskRole::Expand, Framework::GoTest) => format!(
                "It builds everything and runs this repository's tests with the old behaviour, \
                 and `{run} off` without, that is with MAS_OLD_PATH=off and the build tag \
                 {OLD_PATH_OFF_TAG}: then tests of the old behaviour fail, or, if they do not \
                 compile any more, all of their package and \"{TESTS_COMPILE}\". Nothing else \
                 may, least of all \"{COMPILES}\"."
            ),
            (TaskRole::Contract, _) => {
                "It runs this repository's tests the way they will be judged.".to_owned()
            }
            (TaskRole::Test, _) => {
                "It runs all of this repository's tests the way they will be judged. Your new ones \
                 have to be among those that fail, so \"some tests failed\" is how it should end. \
                 Of the others, none may fail but those that cannot be compiled or imported without \
                 the code that the new ones need."
                    .to_owned()
            }
            (TaskRole::Code, _) => {
                "It runs all of this repository's tests the way they will be judged, those for \
                 this job included. None may fail."
                    .to_owned()
            }
            (TaskRole::Answer, _) => "It runs all of this repository's tests.".to_owned(),
        };
        let mut more = match self.framework {
            Framework::PythonUnittest => String::new(),
            Framework::GoTest => self.about_settings() + " The first run can take minutes.",
        };
        if let Some(seconds) = seconds {
            // Many agents give up on a program after two.
            more += &format!(" A step is cut off after {seconds} s, not before.");
        }
        if !self.role.is_for_ticket() {
            more += " The variables MAS_FIXTURE_DIR and MAS_OLD_PATH are set for you; do not set \
                     them yourself.";
        }
        let begin = match self.role {
            TaskRole::Answer => "If you want to run the tests",
            _ => "To test your change",
        };
        format!("{begin}, run `{run}`. {what}{more}")
    }

    /// What an agent has to know of the realm's settings if it calls the go command itself.
    fn about_settings(&self) -> String {
        let Settings {
            build_tags,
            skip_packages,
        } = &self.settings;
        let mut text = String::new();
        if !build_tags.is_empty() {
            text += &format!(
                " Everything is built with `-tags={}`.",
                build_tags.join(",")
            );
        }
        if !skip_packages.is_empty() {
            text += &format!(
                " Tests in packages that match `{}` are compiled but not run: do not run them \
                 yourself either.",
                skip_packages.join("` or `")
            );
        }
        text
    }

    /// What else to know about a change in this framework's language. Somebody with a
    /// `delegation` may not change everything. Reads the checkouts in the run directory, so it
    /// blocks.
    pub(crate) fn how_to_change(
        &self,
        run_dir: &Path,
        fixture: Option<&FixtureRef>,
        delegation: Option<&Delegation>,
    ) -> Option<String> {
        const TAG: &str = OLD_PATH_OFF_TAG;
        match (self.framework, self.role) {
            (Framework::PythonUnittest, _)
            | (_, TaskRole::Test | TaskRole::Code | TaskRole::Answer) => None,
            (Framework::GoTest, TaskRole::Adapt) => {
                go_requirement(&self.dir, run_dir, fixture?, delegation)
            }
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

    /// What a consumer must not take over from the provider's code, as a sentence for whoever
    /// reads that. The tests cannot tell: nothing is switched off in the consumer's own files.
    pub(crate) fn about_fixture(&self) -> Option<&'static str> {
        match self.framework {
            Framework::PythonUnittest => None,
            Framework::GoTest => Some(
                "How it does that is its own business: neither MAS_OLD_PATH nor a build tag that \
                 you find in its files belongs into the code of this repository.",
            ),
        }
    }
}

/// What a consumer has to know if the go.mod in `dir` requires modules that the provider has.
fn go_requirement(
    dir: &RepoDir,
    run_dir: &Path,
    fixture: &FixtureRef,
    delegation: Option<&Delegation>,
) -> Option<String> {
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
    let mut written = vec!["go.mod", "go.sum"];
    // `go get` alone leaves go.sum without what the tests need of other modules.
    let mut steps = format!("`go get {}`, then `go mod tidy`", versions.join(" "));
    if module.join("vendor").is_dir() {
        written.push("vendor/modules.txt");
        steps += ", then `go mod vendor`";
    }
    let below = |file: &&str| match dir.below_root() {
        Some(dir) => format!("{dir}/{file}"),
        None => (*file).to_owned(),
    };
    let written: Vec<_> = written.iter().map(below).collect();
    let what_to_do = match delegation.is_some_and(|d| !d.not_covered(&written).is_empty()) {
        false => format!(
            ". When you have changed the code, run{place} {steps}. If that version cannot be had, \
             leave go.mod and go.sum alone and say so in your summary."
        ),
        true => format!(
            ". You may not change all of {}, though: leave them alone, and say in your summary \
             that the owner has to run{place} {steps}.",
            written.join(", ")
        ),
    };
    Some(format!(
        "The provider has {}, which go.mod requires. The tests use ../fixture instead: add \
         neither a `replace` nor a go.work for that. But others must be able to build and test \
         this repository, too, so go.mod has to require a version with the new behaviour{what_to_do}",
        shared.join(" and "),
    ))
}

/// The environment of this process, much of which git and Go may need to get at private modules.
/// The program gives it to them and to nothing else, least of all to tests. What belongs to the
/// space, or looks like a credential, is left out.
fn for_modules() -> BTreeMap<String, String> {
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
            settings: Settings::default(),
            role,
        }
    }

    #[test]
    fn python_is_told_nothing_about_go() {
        let nowhere = Path::new("/nonexistent");
        for role in ROLES {
            let tests = tests(Framework::PythonUnittest, "tests", role);
            let text = tests.how_to_test(None);
            assert!(text.starts_with("To test your change, run `python3 ../check.py`. It runs"));
            assert!(!text.contains("build"), "{text}");
            assert_eq!(tests.how_to_change(nowhere, None, None), None);
            assert_eq!(tests.about_fixture(), None);
        }
    }

    /// The second switch is the provider's. A consumer that knew of it could make its own files
    /// depend on it.
    #[test]
    fn a_provider_in_go_is_told_of_both_switches() {
        for role in ROLES {
            let tests = tests(Framework::GoTest, ".", role);
            let text = tests.how_to_test(None);
            assert!(text.starts_with("To test your change, run `../check/run`. It "));
            let more = tests.how_to_change(Path::new("/nonexistent"), None, None);
            // A consumer that does not require the provider's module has nothing to change
            // about that.
            let is_provider = role != TaskRole::Adapt;
            assert_eq!(more.is_some(), is_provider);
            let all = text + &more.unwrap_or_default() + tests.about_fixture().unwrap();
            let has = |text: &str| all.contains(text);
            assert_eq!(has("the build tag mas_old_path_off"), is_provider, "{all}");
            assert!(is_provider || !has("mas_old_path_off"), "{all}");
        }
    }

    /// Work for a ticket has neither, and an agent that reads of them looks for them.
    #[test]
    fn tickets_know_of_no_provider_and_no_old_behaviour() {
        for role in [TaskRole::Test, TaskRole::Code, TaskRole::Answer] {
            for framework in Framework::ALL {
                let tests = tests(framework, "tests", role);
                assert_eq!(tests.setting(), (WORKSPACE, &["on"][..]));
                assert_eq!(tests.how_to_change(Path::new("/"), None, None), None);
                let text = tests.how_to_test(Some(300));
                assert!(text.contains("after 300 s"), "{text}");
                for word in ["MAS_", "provider", "old behaviour", "mas_old_path_off"] {
                    assert!(!text.contains(word), "{text}");
                }
                let must_fail = text.contains("have to be among those that fail");
                assert_eq!(must_fail, role == TaskRole::Test, "{text}");
            }
        }
    }

    #[test]
    fn the_settings_of_a_realm_are_told() {
        let mut tests = tests(Framework::GoTest, ".", TaskRole::Contract);
        assert!(!tests.how_to_test(None).contains("-tags"));
        tests.settings = Settings {
            build_tags: vec!["a".into(), "b".into()],
            skip_packages: vec!["./e2e/...".into(), "./x".into()],
        };
        let text = tests.how_to_test(None);
        for part in [
            "`-tags=a,b`",
            "match `./e2e/...` or `./x` are compiled but not run",
        ] {
            assert!(text.contains(part), "{text}");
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
        let told = |dir: &str, may_change: Option<&[&str]>| {
            let tests = tests(Framework::GoTest, dir, TaskRole::Adapt);
            let delegation = may_change.map(|paths| Delegation {
                audience: mas_trust::Audience::new("x"),
                realm: "c".into(),
                grantee: "bob".into(),
                contract: "k".into(),
                paths: paths.iter().map(|p| (*p).to_owned()).collect(),
                expires_at: chrono::Utc::now(),
            });
            tests.how_to_change(run.path(), Some(&fixture), delegation.as_ref())
        };
        assert_eq!(told(".", None), None);
        let text = told("op", None).unwrap();
        for part in [
            "The provider has example.com/p and example.com/p/api, which",
            "run in op/ `go get example.com/p@c0 example.com/p/api@c0`, then `go mod tidy`, then \
             `go mod vendor`. If",
        ] {
            assert!(text.contains(part), "{text}");
        }

        // Nobody is told to do what somebody else's rules forbid.
        for enough in [&["op/**"][..], &["op/go.*", "op/vendor/**"]] {
            assert_eq!(told("op", Some(enough)).unwrap(), text);
        }
        for short in [&["op/*.go"][..], &["go.mod", "go.sum"], &["op/go.*"]] {
            let text = told("op", Some(short)).unwrap();
            for part in [
                "You may not change all of op/go.mod, op/go.sum, op/vendor/modules.txt, though",
                "the owner has to run in op/ `go get example.com/p@c0 example.com/p/api@c0`, then",
            ] {
                assert!(text.contains(part), "{text}");
            }
        }
    }

    #[test]
    fn programs_run_without_what_is_not_theirs() {
        std::env::set_var("MAS_FRAMEWORK_TEST", "x");
        std::env::set_var("FRAMEWORK_TEST_TOKEN", "x");
        let env = for_modules();
        let has = |name: &str| env.contains_key(name);
        assert!(has("PATH") && !has("MAS_FRAMEWORK_TEST") && !has("FRAMEWORK_TEST_TOKEN"));
    }
}
