//! Running the tests of Go repositories (`docs/ARCHITECTURE.md` section 11.5).
//!
//! The work is done by a program of our own, the adapter, whose source is part of this crate
//! (`driver/`; the beginning of `main.go` says what it does and how to talk to it). It is built
//! with the machine's Go when it is needed. The runner starts it for test requests, `mas` for
//! trying kits and repositories, and a worker leaves it in the run directory for its agent:
//! so all of them see the same tests do the same thing.
//!
//! [`Go::find`] looks for the go command, [`Go::build_adapter`] builds the adapter,
//! [`Go::arguments`] and [`Go::environment`] are what it is started with, and
//! [`Go::leave_check`] prepares it for an agent.
//!
//! # The report
//!
//! It has one JSON object per line, each with the `token` that the adapter was given and an
//! `event`:
//!
//! - `ready` is the first.
//! - `note` has a `text` for people, such as that `GOFLAGS` is not used. It can come at any time.
//! - `discovered` has all `tests` that there will be a result for.
//! - `start` has a `test`, and `result` a `test` and its `outcome`: `passed`, `skipped` or
//!   `failed`. A test can have several.
//! - `why` has a `text` for people about `tests` that have failed: the end of what they printed, or
//!   what the compiler says. It is there for as many as there is room for.
//! - `uses_gone` has a `text`, too: the compiler's complaints about tests that use what the provider
//!   no longer has without its old behaviour. It is only there in a run without that in which
//!   [`COMPILES`] has passed and [`TESTS_COMPILE`] has failed. No change of other files than the
//!   tests can mend that.
//! - `missing` has `modules`, a list of [`Missing`] that are not on this machine. [`Mode::Fetch`]
//!   finds out why, with one event for each of them and null for the `test`. That need not matter: it
//!   does if one of the other modes says so, too. There `test` is what cannot be told for lack of
//!   them. If that is [`OWN_GO_MOD`], there is no result for it, and the report is complete otherwise.
//!   In any other case nothing follows, not even `done`; there may have been no `discovered` before.
//!   The list is empty if nobody knows which modules it is about. If a `go.mod` asks for a newer Go
//!   than there is, it is in the list as the module [`GO`].
//! - `timeout` says that there is no time left. Nothing follows. In [`Mode::Fetch`] there is a
//!   `missing` before it for each version that had not come by then, as far as anybody knows.
//! - `done` is at the end of a complete report.
//!
//! For [`Mode::List`] there are also these, between `discovered` and `done`:
//!
//! - `broken` if not everything compiles. `text` has the compiler's messages. `compiles` says whether
//!   it is only tests that do not compile, or that `go vet` objects to: [`COMPILES`] would pass.
//!   `tests_unknown` says that nobody got as far as looking for tests, because `go.mod` cannot be
//!   read, for example: then nothing is known of what that requires either. `alone` is an
//!   [`Answer`]: whether everything is in order, tests included, without the provider's checkout. It
//!   is null without [`OwnGoMod::Ask`], or if nothing is taken from the checkout.
//! - `alone` has the fields of [`Alone`] if [`OwnGoMod::Ask`] asked for it.
//! - `seen` is for people. Files are given as seen from the module. `ignored` are those with tests
//!   that build constraints leave out, and `left_out` those in packages that
//!   [`Settings::skip_packages`] leaves out. `nested` are the directories of other modules that have
//!   tests, as seen from the root of the repository. None of those is among the tests here.
//!   `hopeless` are the mistakes in files with tests that no change of other files can mend, if not
//!   everything compiles: what is no Go, and packages of modules that `go.mod` does not require.
//!   `reaches_provider` says whether a package with tests uses a module of the provider's, itself or
//!   through others. That is null without [`OwnGoMod::Ask`], or if `go.mod` requires none.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;

use serde::{Deserialize, Serialize};
use tokio::process::Command;

/// The build tag that is set while the provider leaves out its old behaviour. It is for what
/// a program cannot decide while it runs, such as the fields of a struct.
pub const OLD_PATH_OFF_TAG: &str = "mas_old_path_off";
/// Id of the test that all packages compile, without their tests.
pub const COMPILES: &str = "go build ./...";
/// Id of the test that all tests compile, too, and that `go vet` has no objection, as far as
/// `go test` asks it. A package that does not compile itself fails both. While a module has no
/// package at all, this is no test of it, and [`COMPILES`] passes.
pub const TESTS_COMPILE: &str = "go vet ./...";
/// How the id of the test begins that the provider's checkout is what is used of it. The paths of
/// the modules that this is about follow, sorted and separated by `", "`. If the code of the module
/// used none of their packages before the change, [`FOR_TESTS`] or [`FOR_NOTHING`] is at the end. It
/// is only there if `go.mod` requires modules that the provider has.
pub const FROM_PROVIDER: &str = "go.mod takes from the provider: ";
/// The end of an id with [`FROM_PROVIDER`] if only tests used the provider's packages.
pub const FOR_TESTS: &str = " (for tests only)";
/// The same if nothing did.
pub const FOR_NOTHING: &str = " (not used)";
/// Id of the test that everything compiles with the versions `go.mod` names itself, that is
/// without the provider's checkout, as it will for everybody else. With the provider's old
/// behaviour, it is also about the tests that use the provider and have passed: they must not fail
/// without the checkout, nor go on without end. For that they run again, with the checkout under test
/// as it was before, a new home directory and new ones for temporary files. It is in no listing, as only a machine that has
/// these versions can tell: a run has it if [`OwnGoMod::Compare`] says so.
pub const OWN_GO_MOD: &str = "go build -mod=readonly ./...";
/// What the log says before the reason why [`OWN_GO_MOD`] failed.
pub const NOT_ALONE: &str = "It does not build with its own go.mod: ";
/// The same if it is built, but tests fail that pass with the provider's checkout.
pub const TESTS_NOT_ALONE: &str = "Its tests do not pass with its own go.mod: ";
/// What [`Missing::module`] has if it is Go itself that is too old here. No module can be called that.
pub const GO: &str = "go";
/// What the log, or [`Alone::text`], says of a module that is not on this machine.
pub const NOT_DOWNLOADED: &str = "could not be downloaded";
/// What a message says of a package that is imported although `go.mod` names no module that has
/// it.
pub const NOT_IN_GO_MOD: &str = "go.mod does not require its module";
/// What the log says, before the limit, when time is up. Which tests were running follows, with
/// what they had printed, and then where they were.
pub const NO_TIME_LEFT: &str = "There is no time left after ";
/// `PATH` for tests, to which that of the go command is added.
pub const TEST_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
/// The oldest Go that reports failed builds in a way that can be read.
pub const OLDEST: (u32, u32) = (1, 24);
/// Directory of an agent's program, beside its workspace, and the program in it.
pub const CHECK: &str = "check/run";
/// A file that this program leaves if the code compiles without the provider's old behaviour, and
/// tests do not because they use what is gone then. It has the compiler's complaints, like the event
/// `uses_gone` of the adapter. After the next run without such tests it is not there any more.
pub const USES_GONE: &str = "check/uses-gone";

const SOURCES: [(&str, &str); 13] = [
    ("go.mod", include_str!("../driver/go.mod")),
    ("main.go", include_str!("../driver/main.go")),
    ("suite.go", include_str!("../driver/suite.go")),
    ("provider.go", include_str!("../driver/provider.go")),
    ("gone.go", include_str!("../driver/gone.go")),
    ("modules.go", include_str!("../driver/modules.go")),
    ("own.go", include_str!("../driver/own.go")),
    ("again.go", include_str!("../driver/again.go")),
    ("listing.go", include_str!("../driver/listing.go")),
    ("build.go", include_str!("../driver/build.go")),
    ("results.go", include_str!("../driver/results.go")),
    ("exec.go", include_str!("../driver/exec.go")),
    ("check.go", include_str!("../driver/check.go")),
];

/// How long the go command may take to say where things are.
const ASK: Duration = Duration::from_secs(60);
/// How long the adapter may take to build. The first time, much of the standard library is
/// built as well.
const BUILD: Duration = Duration::from_secs(600);

/// Why Go cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum GoError {
    /// There is no such program.
    #[error(
        "there is no program {} here, which tests in Go need. Install Go {}.{} or newer, or say \
         where it is with go = \"/path/to/go\" in the table [runner] or [worker] of the profile",
        .0.display(), OLDEST.0, OLDEST.1
    )]
    Missing(PathBuf),
    /// A program could not be started, or files not be written.
    #[error("{what}: {source}")]
    Io {
        /// What was being done.
        what: String,
        /// The cause.
        source: io::Error,
    },
    /// The go command failed.
    #[error("{what} failed: {output}")]
    Failed {
        /// The command.
        what: String,
        /// The end of what it said.
        output: String,
    },
    /// It is older than [`OLDEST`].
    #[error("{} is {version}, but the tests need Go {}.{} or newer", .program.display(), OLDEST.0, OLDEST.1)]
    TooOld {
        /// The program.
        program: PathBuf,
        /// What it says it is.
        version: String,
    },
}

fn io_error(what: impl Into<String>) -> impl FnOnce(io::Error) -> GoError {
    let what = what.into();
    move |source| GoError::Io { what, source }
}

/// A Go installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Go {
    program: PathBuf,
    version: String,
    cache: PathBuf,
    modules: PathBuf,
    /// Whether nobody else uses the cache of modules.
    own_modules: bool,
}

/// What the adapter is to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Download the modules that the tests need. Runs no code of a repository, and is the
    /// only one that uses the network.
    Fetch,
    /// Tell which tests there are, and whether everything compiles. Runs no code of a
    /// repository.
    List,
    /// Run the tests.
    Run,
}

/// What a realm says about building it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    /// Build tags that are always set. [`OLD_PATH_OFF_TAG`] must not be among them.
    pub build_tags: Vec<String>,
    /// Packages whose tests are only compiled, neither declared nor run, as patterns like
    /// `./test/e2e/...` that are relative to the module.
    pub skip_packages: Vec<String>,
}

/// What [`Go::arguments`] needs besides the place.
#[derive(Debug, Clone, Copy)]
pub struct Options<'a> {
    /// Those of the realm.
    pub settings: &'a Settings,
    /// For [`Mode::Run`], and [`Mode::Fetch`] before it: the whole id beginning with
    /// [`FROM_PROVIDER`] that the listing declared, if it did. It passes if `go.mod` still requires a
    /// module of the provider's, and if packages of these modules are still used where they were
    /// before: by the code, or by tests.
    pub from_provider: Option<&'a str>,
    /// Whether to look at how it builds without the provider's checkout.
    pub own_go_mod: OwnGoMod<'a>,
}

/// Whether to look at how a module builds without the provider's checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnGoMod<'a> {
    /// No.
    Skip,
    /// [`Mode::List`] tells, as the event `alone`. [`Mode::Fetch`] downloads what that needs.
    /// For [`Mode::Run`] it is the same as `Skip`.
    Ask,
    /// [`Mode::Run`] sees that it is not worse than before the change, of which a listing said
    /// this. If that built, there is a result for [`OWN_GO_MOD`], or the event `missing` because
    /// this machine cannot tell. Otherwise there is one only if the change adds one of the
    /// lines that [`Alone::outside`] is about, which fails it; if it does not, the log says
    /// why nothing was checked. It passes, and the log says so, if it builds and there is no time
    /// left for the tests. [`Mode::Fetch`] downloads what it needs.
    Compare(&'a Alone),
}

/// What a listing says of whether the module builds without the provider's checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alone {
    /// Whether it does.
    pub answer: Answer,
    /// Why, if it is not yes. If it is, this is empty, or says why nobody can tell on this machine
    /// whether the tests can be built as well. Then it is no fault of a change if they cannot.
    pub text: String,
    /// The lines of `go.mod` by which others do not get what the tests get: each `replace` that leads
    /// out of the repository or is about a module of the provider's, and a `toolchain` that is newer
    /// than the Go on this machine. A change may add none. A `replace` by another version of the same
    /// module is not among them, as that is the version that others get.
    pub outside: Vec<String>,
    /// There is a vendor directory, and it is not known to be what `go mod vendor` makes.
    pub vendor_differs: bool,
}

/// An answer that can depend on what a machine has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Answer {
    /// Yes.
    Yes,
    /// No, because of what is in the repository.
    No,
    /// This machine cannot tell.
    Unknown,
}

/// A version of a module that cannot be downloaded, as the event `missing` names it. It has nothing
/// of what was said about it: that is by programs that have the credentials of whoever runs them.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Missing {
    /// The path of the module, or [`GO`] if a `go.mod` asks for a newer Go than there is.
    pub module: String,
    /// The version. That of Go is like `1.27.0`.
    pub version: String,
    /// Why. Only [`Mode::Fetch`] finds out, but for Go it is always there.
    pub reason: Option<Absence>,
}

/// Why a version of a module cannot be downloaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Absence {
    /// Whoever has the module says that there is no such version. It can still be too new for a
    /// proxy.
    NoSuchVersion,
    /// Anything else. The version may well exist.
    Unavailable,
}

impl std::fmt::Display for Absence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Absence::NoSuchVersion => {
                "the version does not exist, as far as the module proxy or repository says"
            }
            Absence::Unavailable => {
                "it could not be downloaded here, for lack of access or of a network, for example"
            }
        })
    }
}

impl Missing {
    /// Takes the reason from what [`Mode::Fetch`] has said, if it has said anything of this version.
    pub fn explained_by(mut self, fetched: &[Missing]) -> Self {
        let same = |m: &&Missing| m.module == self.module && m.version == self.version;
        let known = fetched.iter().find(same).and_then(|m| m.reason);
        self.reason = known.or(self.reason);
        self
    }
}

impl std::fmt::Display for Missing {
    /// Without a reason it is the one that says the least.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.module == GO {
            return write!(f, "Go {}: the one on this machine is older", self.version);
        }
        let reason = self.reason.unwrap_or(Absence::Unavailable);
        write!(f, "{} {}: {reason}", self.module, self.version)
    }
}

/// The options as the adapter reads them.
#[derive(Serialize)]
struct Arguments<'a> {
    #[serde(flatten)]
    settings: &'a Settings,
    from_provider: &'a str,
    ask_alone: bool,
    base: Option<&'a Alone>,
    own_modules: bool,
}

/// How an agent's program runs the tests. Written beside it as JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    /// The checkout the agent works in, relative to the run directory.
    pub workspace: String,
    /// The provider's, likewise. The same if the workspace is its own provider.
    pub provider: String,
    /// The directory of `go.mod`, relative to the workspace.
    pub module: String,
    /// The settings of `MAS_OLD_PATH` to run the tests with.
    pub old_path: Vec<String>,
    /// Longest time for each step: downloading, a run of the tests, building and testing without
    /// the provider's checkout. If it is over, the program says that this is `run_timeout` in the
    /// table `[worker]` of the profile.
    pub seconds: u64,
    /// The commit that the agent begins with, in the workspace's repository.
    pub base: String,
    /// Those of the realm.
    #[serde(flatten)]
    pub settings: Settings,
    /// Variables for the tests besides those that a runner gives all of them.
    pub test_env: BTreeMap<String, String>,
}

/// What the program needs to know besides.
#[derive(Serialize)]
struct Arrangement<'a> {
    #[serde(flatten)]
    check: &'a Check,
    go: &'a Path,
    path: PathBuf,
    cache: &'a Path,
    modules: &'a Path,
    own_modules: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "UPPERCASE")]
struct GoEnv {
    #[serde(default)]
    goroot: PathBuf,
    #[serde(default)]
    gocache: PathBuf,
    #[serde(default)]
    gomodcache: PathBuf,
    #[serde(default)]
    goversion: String,
}

impl Go {
    /// Asks a go command, found in `PATH` if it is a bare name, for the installation behind
    /// it. What version managers put in `PATH` hence leads to the real one, which needs less
    /// of an environment. The caches are those of the current user; `fallback` is where they
    /// go if that has none.
    pub async fn find(program: &Path, fallback: &Path) -> Result<Go, GoError> {
        // A path is one from here, not from where the command is started.
        let program = match program.components().count() > 1 {
            true => std::path::absolute(program).map_err(io_error("go"))?,
            false => program.to_owned(),
        };
        let mut command = Command::new(&program);
        // Not in a repository, which could have a say in the version. The toolchain that is
        // installed is the one that is used.
        command
            .args([
                "env",
                "-json",
                "GOROOT",
                "GOCACHE",
                "GOMODCACHE",
                "GOVERSION",
            ])
            .current_dir("/")
            .envs(OFFLINE);
        let what = format!("{} env", program.display());
        let out = run(command, &what, ASK).await?;
        let env: GoEnv = serde_json::from_slice(&out).map_err(|e| GoError::Failed {
            what,
            output: e.to_string(),
        })?;
        let real = env.goroot.join("bin/go");
        let program = match real.is_absolute() && real.is_file() {
            true => real,
            false => program,
        };
        if !is_new_enough(&env.goversion) {
            return Err(GoError::TooOld {
                program,
                version: env.goversion,
            });
        }
        let or = |dir: PathBuf, name: &str| match dir.is_absolute() {
            true => dir,
            false => fallback.join(name),
        };
        Ok(Go {
            program,
            version: env.goversion,
            own_modules: !env.gomodcache.is_absolute(),
            cache: or(env.gocache, "go-build"),
            modules: or(env.gomodcache, "go-mod"),
        })
    }

    /// The go command itself.
    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Its version, like `go1.27.5`.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Builds the adapter in `dir`, which must exist, and returns the program.
    pub async fn build_adapter(&self, dir: &Path) -> Result<PathBuf, GoError> {
        let work = tempfile::Builder::new()
            .prefix("source-")
            .tempdir_in(dir)
            .map_err(io_error(dir.display().to_string()))?;
        let (source, temp) = (work.path().join("src"), work.path().join("tmp"));
        for dir in [&source, &temp] {
            std::fs::create_dir(dir).map_err(io_error(dir.display().to_string()))?;
        }
        for (name, text) in SOURCES {
            let path = source.join(name);
            std::fs::write(&path, text).map_err(io_error(path.display().to_string()))?;
        }
        let program = dir.join("go-test");
        let mut command = Command::new(&self.program);
        command
            .args(["build", "-trimpath", "-o"])
            .arg(&program)
            .arg(".")
            .current_dir(&source)
            .env("GOCACHE", &self.cache)
            .env("GOMODCACHE", &self.modules)
            .env("GOTMPDIR", &temp)
            .env("TMPDIR", &temp)
            .env("CGO_ENABLED", "0")
            // What "go env -w" has stored, such as another platform.
            .env("GOENV", "off")
            .envs(OFFLINE);
        run(command, "building the adapter for Go's tests", BUILD).await?;
        Ok(program)
    }

    /// The arguments with which the adapter works on the module in `dir`, relative to its
    /// working directory. It ends by itself before `limit` has passed since its start, and tells
    /// which tests were running. [`Mode::Fetch`] tells what it was waiting for, and keeps more of the
    /// time for that: a tenth, but at least 15 s, and at most half of it.
    pub fn arguments(
        &self,
        mode: Mode,
        dir: &str,
        limit: Duration,
        options: &Options<'_>,
    ) -> Vec<OsString> {
        let mode = match mode {
            Mode::Fetch => "fetch",
            Mode::List => "list",
            Mode::Run => "run",
        };
        let options = serde_json::json!(Arguments {
            settings: options.settings,
            from_provider: options.from_provider.unwrap_or_default(),
            ask_alone: options.own_go_mod == OwnGoMod::Ask,
            base: match options.own_go_mod {
                OwnGoMod::Compare(base) => Some(base),
                OwnGoMod::Skip | OwnGoMod::Ask => None,
            },
            own_modules: self.own_modules,
        });
        vec![
            mode.into(),
            dir.into(),
            self.program.clone().into(),
            limit.as_secs().max(1).to_string().into(),
            options.to_string().into(),
        ]
    }

    /// The variables that the adapter needs in any mode. For [`Mode::Fetch`] they go on top
    /// of the environment of whoever may use the modules; for the others they are all, with
    /// `PATH` made from `path`. `private` is a directory for this run alone, which the caller
    /// removes. Its path should have at most 40 characters: that of `t.TempDir()` then has 4 more
    /// before the name of the test, where it has `/tmp` with a plain `go test`, and a socket in it
    /// can have no more than 107.
    ///
    /// Tests are given a home directory with nothing of anybody's in it: programs look for one, and
    /// must not find the credentials in the real one.
    pub fn environment(
        &self,
        mode: Mode,
        path: &OsStr,
        private: &Path,
    ) -> io::Result<Vec<(&'static str, OsString)>> {
        std::fs::create_dir_all(private)?;
        let mut env: Vec<(&'static str, OsString)> = vec![
            ("GOCACHE", self.cache.clone().into()),
            ("GOMODCACHE", self.modules.clone().into()),
            // Not a directory in there: paths of sockets must be short.
            ("GOTMPDIR", private.into()),
        ];
        if mode != Mode::Fetch {
            let home = private.join("home");
            let accounts = home.join(NO_ACCOUNTS.0);
            std::fs::create_dir_all(accounts.parent().unwrap_or(&home))?;
            std::fs::write(accounts, NO_ACCOUNTS.1)?;
            env.push(("HOME", home.into()));
            env.push(("PATH", self.path(path)?));
        }
        Ok(env)
    }

    /// `path` with the directory of the go command, as tests may call it, too.
    fn path(&self, path: &OsStr) -> io::Result<OsString> {
        let bin = self.program.parent().map(Path::to_owned);
        let dirs = std::env::split_paths(path).chain(bin);
        std::env::join_paths(dirs).map_err(io::Error::other)
    }

    /// Leaves the adapter in a run directory for an agent, as [`CHECK`]: called without
    /// arguments from anywhere, it runs the tests like the runner will and tells what
    /// failed. It exits with 0 if all passed, with 5 if there was nothing to run, and with 1
    /// otherwise, also if the module no longer builds without the provider's checkout, or tests that
    /// pass with it fail without it. [`USES_GONE`] is there afterwards if it is for the owner of
    /// the tests to do something.
    ///
    /// Only what downloads modules, and git, get the environment that it is started in. Tests get
    /// what a runner gives them: [`TEST_PATH`], an empty home directory, Go's caches, and
    /// [`Check::test_env`]. What is written meanwhile is in the run directory.
    pub async fn leave_check(&self, run_dir: &Path, check: &Check) -> Result<(), GoError> {
        let program = run_dir.join(CHECK);
        let dir = program.parent().unwrap_or(run_dir);
        let failed = || io_error(dir.display().to_string());
        std::fs::create_dir_all(dir).map_err(failed())?;
        let settings = Arrangement {
            check,
            go: &self.program,
            path: self.path(TEST_PATH.as_ref()).map_err(failed())?.into(),
            cache: &self.cache,
            modules: &self.modules,
            own_modules: self.own_modules,
        };
        let settings =
            serde_json::to_vec_pretty(&settings).map_err(|e| failed()(io::Error::other(e)))?;
        std::fs::write(dir.join("settings.json"), settings).map_err(failed())?;
        let built = self.build_adapter(dir).await?;
        std::fs::rename(built, &program).map_err(failed())
    }
}

/// A file in a home directory, and its content, with which the go command keeps no accounts of how
/// it is used there. A process that it leaves behind would do so after its end, while the directory
/// is being removed. It is where Linux has such files.
const NO_ACCOUNTS: (&str, &str) = (".config/go/telemetry/mode", "off");

/// Go commands of ours download nothing and are not swayed by settings from elsewhere, such as
/// another platform that somebody usually builds for.
const OFFLINE: [(&str, &str); 7] = [
    ("GOOS", ""),
    ("GOARCH", ""),
    ("GOWORK", "off"),
    ("GOFLAGS", "-buildvcs=false"),
    ("GOTOOLCHAIN", "local"),
    ("GOPROXY", "off"),
    ("GOSUMDB", "off"),
];

/// Development versions, `devel go1.28-...`, count by the number in them.
fn is_new_enough(version: &str) -> bool {
    let number = version
        .split_whitespace()
        .find_map(|word| word.strip_prefix("go1."));
    let digits = |s: &str| {
        s.chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
    };
    number
        .and_then(|rest| digits(rest).parse::<u32>().ok())
        .is_some_and(|minor| (1, minor) >= OLDEST)
}

/// A process group, which is killed when this is dropped.
struct Group(Option<Pid>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(leader) = self.0 {
            // ESRCH: everybody is gone already.
            let _ = killpg(leader, Signal::SIGKILL);
        }
    }
}

/// Runs a command without input to its end and returns its standard output. If it takes too long,
/// or nobody waits any more, it is killed with everything that it has started.
async fn run(mut command: Command, what: &str, limit: Duration) -> Result<Vec<u8>, GoError> {
    let program = PathBuf::from(command.as_std().get_program());
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    let failed = |output: String| GoError::Failed {
        what: what.to_owned(),
        output,
    };
    let child = command.spawn().map_err(|source| match source.kind() {
        io::ErrorKind::NotFound => GoError::Missing(program.clone()),
        _ => GoError::Io {
            what: format!("cannot start {}", program.display()),
            source,
        },
    })?;
    let leader = child.id().and_then(|id| i32::try_from(id).ok());
    let done = child.wait_with_output();
    tokio::pin!(done);
    // Dropped before the child is waited for, so that nobody else can have its id.
    let mut group = Group(leader.map(Pid::from_raw));
    let done = match tokio::time::timeout(limit, &mut done).await {
        Ok(done) => done.map_err(io_error(what))?,
        Err(_) => return Err(failed(format!("not done after {} s", limit.as_secs()))),
    };
    group.0 = None;
    if done.status.success() {
        return Ok(done.stdout);
    }
    let text = String::from_utf8_lossy(&done.stderr);
    let text = text.trim();
    let skip = text.chars().count().saturating_sub(1000);
    let text: String = text.chars().skip(skip).collect();
    Err(failed(format!("{} ({text})", done.status)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        for new in [
            "go1.24",
            "go1.24rc1",
            "go1.27.5",
            "devel go1.28-abc123 Mon",
            "go1.24.1 X:y",
        ] {
            assert!(is_new_enough(new), "{new}");
        }
        for old in ["go1.23.9", "go1.9", "go1", "", "devel +abc", "gone"] {
            assert!(!is_new_enough(old), "{old}");
        }
    }

    /// A reason is only known of the version that was asked for.
    #[test]
    fn a_missing_module_is_explained_by_what_fetching_said() {
        let missing = |text: &str| serde_json::from_str::<Missing>(text).unwrap();
        let said = [
            missing(r#"{"module":"a.b/c","version":"v1.0.0","reason":"unavailable"}"#),
            missing(r#"{"module":"a.b/c","version":"v1.1.0","reason":"no-such-version"}"#),
        ];
        let found = missing(r#"{"module":"a.b/c","version":"v1.1.0","reason":null}"#);
        let known = found.clone().explained_by(&said);
        assert_eq!(known.reason, Some(Absence::NoSuchVersion));
        let text = "a.b/c v1.1.0: the version does not exist, as far as the module proxy or \
                    repository says";
        assert_eq!(known.to_string(), text);
        let unknown = found.explained_by(&said[..1]);
        assert_eq!(unknown.reason, None);
        assert!(unknown
            .to_string()
            .starts_with("a.b/c v1.1.0: it could not be"));
    }

    /// Others look for them in the report and in the log.
    #[test]
    fn the_adapter_has_the_same_texts() {
        let quoted = |text: &str| format!("= {}\n", serde_json::json!(text));
        for text in [
            OLD_PATH_OFF_TAG,
            COMPILES,
            TESTS_COMPILE,
            FROM_PROVIDER,
            OWN_GO_MOD,
            NOT_ALONE,
            TESTS_NOT_ALONE,
            GO,
            NOT_DOWNLOADED,
            NOT_IN_GO_MOD,
            FOR_TESTS,
            FOR_NOTHING,
        ] {
            let has = |(_, source): &(&str, &str)| source.contains(&quoted(text));
            assert!(SOURCES.iter().any(has), "{text}");
        }
    }
}
