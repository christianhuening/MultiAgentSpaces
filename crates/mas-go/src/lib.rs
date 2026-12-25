//! Running the tests of Go repositories (`docs/ARCHITECTURE.md` section 11.5).
//!
//! The work is done by a program of our own, the adapter, whose source is part of this crate
//! (`driver/main.go`; its beginning says what it does and how to talk to it). It is built
//! with the machine's Go when it is needed. The runner starts it for test requests, `mas` for
//! trying kits and repositories, and a worker leaves it in the run directory for its agent:
//! so all of them see the same tests do the same thing.
//!
//! [`Go::find`] looks for the go command, [`Go::build_adapter`] builds the adapter,
//! [`Go::arguments`] and [`Go::environment`] are what it is started with, and
//! [`Go::leave_check`] prepares it for an agent.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::process::Command;

/// The build tag that is set while the provider leaves out its old behaviour. It is for what
/// a program cannot decide while it runs, such as the fields of a struct.
pub const OLD_PATH_OFF_TAG: &str = "mas_old_path_off";
/// Id of the test that everything compiles, untested packages included.
pub const COMPILES: &str = "go build ./...";
/// Id of the test that everything compiles with the versions `go.mod` names itself, that is
/// without the provider's checkout, as it will for everybody else.
pub const OWN_GO_MOD: &str = "go build -mod=readonly ./...";
/// The oldest Go that reports failed builds in a way that can be read.
pub const OLDEST: (u32, u32) = (1, 24);
/// Directory of an agent's program, beside its workspace, and the program in it.
pub const CHECK: &str = "check/run";

const SOURCES: [(&str, &str); 2] = [
    ("go.mod", include_str!("../driver/go.mod")),
    ("main.go", include_str!("../driver/main.go")),
];

/// How long the go command may take to say where things are.
const ASK: Duration = Duration::from_secs(60);
/// How long the adapter may take to build. The first time, much of the standard library is
/// built as well.
const BUILD: Duration = Duration::from_secs(600);

/// Why Go cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum GoError {
    /// There is no such program, or files could not be written.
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
}

/// What the adapter is to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Download the modules that the tests need. Runs no code of a repository, and is the
    /// only one that uses the network.
    Fetch,
    /// Tell which tests there are, and see that everything compiles. Runs no code of a
    /// repository.
    List,
    /// Run the tests.
    Run,
}

/// How an agent's program runs the tests. Written beside it as JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    /// The checkout the agent works in, relative to the run directory.
    pub workspace: String,
    /// The provider's, likewise.
    pub provider: String,
    /// The directory of `go.mod`, relative to the workspace.
    pub module: String,
    /// The settings of `MAS_OLD_PATH` to run the tests with.
    pub old_path: Vec<String>,
    /// Longest time for one run.
    pub seconds: u64,
}

#[derive(Serialize)]
struct Settings<'a> {
    #[serde(flatten)]
    check: &'a Check,
    go: &'a Path,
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
        let source = tempfile::Builder::new()
            .prefix("source-")
            .tempdir_in(dir)
            .map_err(io_error(dir.display().to_string()))?;
        for (name, text) in SOURCES {
            let path = source.path().join(name);
            std::fs::write(&path, text).map_err(io_error(path.display().to_string()))?;
        }
        let program = dir.join("go-test");
        let mut command = Command::new(&self.program);
        command
            .args(["build", "-trimpath", "-o"])
            .arg(&program)
            .arg(".")
            .current_dir(source.path())
            .env("GOCACHE", &self.cache)
            .env("GOMODCACHE", &self.modules)
            .env("CGO_ENABLED", "0")
            // What "go env -w" has stored, such as another platform.
            .env("GOENV", "off")
            .envs(OFFLINE);
        run(command, "building the adapter for Go's tests", BUILD).await?;
        Ok(program)
    }

    /// The arguments with which the adapter works on the module in `dir`, relative to its
    /// working directory, for at most `limit`. With `own_go_mod` it also sees whether
    /// everything compiles with the versions `go.mod` names itself, [`OWN_GO_MOD`].
    pub fn arguments(
        &self,
        mode: Mode,
        dir: &str,
        limit: Duration,
        own_go_mod: bool,
    ) -> Vec<OsString> {
        let mode = match mode {
            Mode::Fetch => "fetch",
            Mode::List => "list",
            Mode::Run => "run",
        };
        let mut args: Vec<OsString> = vec![mode.into(), dir.into(), self.program.clone().into()];
        args.push(limit.as_secs().max(1).to_string().into());
        args.extend(own_go_mod.then(|| "own-go-mod".into()));
        args
    }

    /// The variables that the adapter needs in any mode. For [`Mode::Fetch`] they go on top
    /// of the environment of whoever may use the modules; for the others they are all, with
    /// `PATH` made from `path`. `private` is a directory for this run alone.
    ///
    /// Tests are given a home directory with nothing in it: programs look for one, and must
    /// not find the credentials in the real one.
    pub fn environment(
        &self,
        mode: Mode,
        path: &OsStr,
        private: &Path,
    ) -> io::Result<Vec<(&'static str, OsString)>> {
        let (temp, home) = (private.join("go-tmp"), private.join("home"));
        std::fs::create_dir_all(&temp)?;
        let mut env: Vec<(&'static str, OsString)> = vec![
            ("GOCACHE", self.cache.clone().into()),
            ("GOMODCACHE", self.modules.clone().into()),
            ("GOTMPDIR", temp.into()),
        ];
        if mode != Mode::Fetch {
            std::fs::create_dir_all(&home)?;
            env.push(("HOME", home.into()));
            // Tests may call the go command, too.
            let bin = self.program.parent().map(Path::to_owned);
            let dirs = std::env::split_paths(path).chain(bin);
            env.push((
                "PATH",
                std::env::join_paths(dirs).map_err(io::Error::other)?,
            ));
        }
        Ok(env)
    }

    /// Leaves the adapter in a run directory for an agent, as [`CHECK`]: called without
    /// arguments from anywhere, it runs the tests like the runner will and tells what
    /// failed. It exits with 0 if all passed, with 5 if there was nothing to run, and with 1
    /// otherwise.
    pub async fn leave_check(&self, run_dir: &Path, check: &Check) -> Result<(), GoError> {
        let program = run_dir.join(CHECK);
        let dir = program.parent().unwrap_or(run_dir);
        let failed = || io_error(dir.display().to_string());
        std::fs::create_dir_all(dir).map_err(failed())?;
        let settings = Settings {
            check,
            go: &self.program,
        };
        let settings =
            serde_json::to_vec_pretty(&settings).map_err(|e| failed()(io::Error::other(e)))?;
        std::fs::write(dir.join("settings.json"), settings).map_err(failed())?;
        let built = self.build_adapter(dir).await?;
        std::fs::rename(built, &program).map_err(failed())
    }
}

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

/// Runs a command without input to its end and returns its standard output.
async fn run(mut command: Command, what: &str, limit: Duration) -> Result<Vec<u8>, GoError> {
    let program = PathBuf::from(command.as_std().get_program());
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let failed = |output: String| GoError::Failed {
        what: what.to_owned(),
        output,
    };
    let done = match tokio::time::timeout(limit, command.output()).await {
        Ok(done) => done.map_err(io_error(format!("cannot start {}", program.display())))?,
        Err(_) => return Err(failed(format!("not done after {} s", limit.as_secs()))),
    };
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
}
