//! Small modules, and the adapter run on them the way the runner does.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use mas_go::{Go, Mode};
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::OnceCell;

const TOKEN: &str = "a token";
/// Long enough for a slow machine. What is supposed to take too long gets another one.
const LIMIT: Duration = Duration::from_secs(300);

/// The adapter, built once for the tests of a file.
pub struct Adapter {
    pub go: Go,
    pub program: PathBuf,
}

static ADAPTER: OnceCell<Option<Adapter>> = OnceCell::const_new();

/// `None` if these tests are to be left out, which has to be asked for.
pub async fn adapter() -> Option<&'static Adapter> {
    let build = || async {
        if std::env::var_os("MAS_TEST_WITHOUT_GO").is_some() {
            eprintln!("left out: MAS_TEST_WITHOUT_GO is set");
            return None;
        }
        let name = std::env::current_exe().unwrap();
        let name = format!("adapter-{}", name.file_name().unwrap().to_str().unwrap());
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let go = Go::find(Path::new("go"), &dir).await.unwrap_or_else(|e| {
            panic!("{e}. These tests need Go; set MAS_TEST_WITHOUT_GO to leave them out")
        });
        let program = go.build_adapter(&dir).await.unwrap();
        Some(Adapter { go, program })
    };
    ADAPTER.get_or_init(build).await.as_ref()
}

/// Writes files given in one text, each after a line `-- its/path --`.
pub fn write(root: &Path, files: &str) {
    let mut path = None;
    let mut content = String::new();
    let flush = |path: &Option<PathBuf>, content: &mut String| {
        if let Some(path) = path {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, &*content).unwrap();
        }
        content.clear();
    };
    for line in files.lines() {
        let name = line.strip_prefix("-- ").and_then(|l| l.strip_suffix(" --"));
        if let Some(name) = name {
            flush(&path, &mut content);
            path = Some(root.join(name));
        } else {
            content.push_str(line);
            content.push('\n');
        }
    }
    flush(&path, &mut content);
}

/// All files below a directory with their contents.
pub fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let content = std::fs::read(&path).unwrap();
                found.insert(path.strip_prefix(root).unwrap().to_owned(), content);
            }
        }
    }
    found
}

/// What the adapter reported.
#[derive(Debug, Default)]
pub struct Report {
    pub discovered: Vec<String>,
    pub started: Vec<String>,
    pub outcomes: BTreeMap<String, String>,
    pub timeout: bool,
    pub done: bool,
    pub success: bool,
    pub log: String,
}

impl Report {
    /// The outcome of a test, whose id is given without the module.
    #[track_caller]
    pub fn is(&self, test: &str, outcome: &str) {
        let id = match test.starts_with("go build") {
            true => test.to_owned(),
            false => format!("example.com/cons{test}"),
        };
        let known = self.outcomes.get(&id).map(String::as_str);
        assert_eq!(known, Some(outcome), "{id}\n{self}");
    }

    #[track_caller]
    pub fn all(&self, outcome: &str) {
        assert!(self.done, "{self}");
        for id in &self.discovered {
            let known = self.outcomes.get(id).map(String::as_str);
            assert_eq!(known, Some(outcome), "{id}\n{self}");
        }
    }

    /// The report broke off, and this is why.
    #[track_caller]
    pub fn broke_off(&self, why: &str) {
        assert!(!self.done && !self.success, "{self}");
        assert!(self.log.contains(why), "{self}");
    }
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}\ndone: {}\n{}", self.outcomes, self.done, self.log)
    }
}

/// A consumer and a provider.
pub struct World {
    adapter: &'static Adapter,
    dir: TempDir,
    limit: Duration,
    own_go_mod: bool,
    /// On top of the environment of the runner, and of that for the tests.
    env: BTreeMap<String, OsString>,
}

impl World {
    /// `consumer` and `provider` are files for [`write`]. The consumer has a plain go.mod if
    /// it brings none.
    pub fn new(adapter: &'static Adapter, consumer: &str, provider: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let world = World {
            adapter,
            dir,
            limit: LIMIT,
            own_go_mod: false,
            env: BTreeMap::from([("GOPROXY".into(), "off".into())]),
        };
        std::fs::create_dir(world.provider()).unwrap();
        write(
            &world.consumer(),
            "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n",
        );
        write(&world.consumer(), consumer);
        write(&world.provider(), provider);
        world
    }

    /// Its tests are run for themselves.
    pub fn alone(adapter: &'static Adapter, files: &str) -> Self {
        let world = Self::new(adapter, files, "");
        std::fs::remove_dir(world.provider()).unwrap();
        world
    }

    pub fn limit(mut self, limit: Duration) -> Self {
        self.limit = limit;
        self
    }

    pub fn with_own_go_mod(mut self) -> Self {
        self.own_go_mod = true;
        self
    }

    pub fn env(mut self, name: &str, value: impl Into<OsString>) -> Self {
        self.env.insert(name.into(), value.into());
        self
    }

    /// Gives it a module cache of its own, and modules from the directory in the world.
    pub fn with_proxy(self) -> Self {
        let proxy = format!("file://{}", self.path("proxy").display());
        let cache = self.path("module-cache");
        self.env("GOPROXY", proxy)
            .env("GOSUMDB", "off")
            .env("GOMODCACHE", cache)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
    pub fn consumer(&self) -> PathBuf {
        self.path("cons")
    }
    pub fn provider(&self) -> PathBuf {
        self.path("prov")
    }

    /// Publishes a version of a module, with files for [`write`], to the proxy.
    pub fn publish(&self, module: &str, version: &str, files: &str) {
        let source = self.path("source").join(module).join(version);
        write(&source, files);
        let versions = self.path("proxy").join(module).join("@v");
        std::fs::create_dir_all(&versions).unwrap();
        let info = format!("{{\"Version\":\"{version}\",\"Time\":\"2024-01-01T00:00:00Z\"}}");
        std::fs::write(versions.join(format!("{version}.info")), info).unwrap();
        let go_mod = versions.join(format!("{version}.mod"));
        std::fs::copy(source.join("go.mod"), go_mod).unwrap();
        let zip = "import os, sys, zipfile
source, target, prefix = sys.argv[1:]
with zipfile.ZipFile(target, 'w') as z:
    for at, _, names in sorted(os.walk(source)):
        for name in sorted(names):
            path = os.path.join(at, name)
            z.write(path, prefix + '/' + os.path.relpath(path, source))
";
        let done = Command::new("python3")
            .args(["-I", "-c", zip])
            .arg(&source)
            .arg(versions.join(format!("{version}.zip")))
            .arg(format!("{module}@{version}"))
            .status()
            .unwrap();
        assert!(done.success());
    }

    /// A go command in the consumer, for what its author would do.
    pub fn go(&self, args: &[&str]) {
        let mut command = Command::new(self.adapter.go.program());
        command.args(args).current_dir(self.consumer());
        command.envs(&self.env).env("GOFLAGS", "");
        let done = command.output().unwrap();
        let said = String::from_utf8_lossy(&done.stderr);
        assert!(done.status.success(), "go {args:?}: {said}");
    }

    pub fn fetch(&self) -> Report {
        self.start(Mode::Fetch, "on", ".")
    }
    pub fn list(&self) -> Report {
        self.start(Mode::List, "on", ".")
    }
    pub fn run(&self, old_path: &str) -> Report {
        self.start(Mode::Run, old_path, ".")
    }

    /// The ids of the tests, without the consumer's name.
    #[track_caller]
    pub fn listed(&self) -> Vec<String> {
        let report = self.list();
        assert!(report.done, "{report}");
        let short = |id: &String| id.trim_start_matches("example.com/cons").to_owned();
        report.discovered.iter().map(short).collect()
    }

    /// Runs the adapter for the module in `dir`, and sees that it changes no checkout.
    pub fn start(&self, mode: Mode, old_path: &str, dir: &str) -> Report {
        let before = files(&self.consumer());
        let fixture = match self.provider().is_dir() {
            true => self.provider(),
            false => self.consumer(),
        };
        let provided = files(&fixture);
        let private = tempfile::tempdir().unwrap();
        let go = &self.adapter.go;
        let args = go.arguments(mode, dir, self.limit, self.own_go_mod);
        let path = OsString::from("/usr/local/bin:/usr/bin:/bin");
        let env = go.environment(mode, &path, private.path()).unwrap();
        let mut command = Command::new(&self.adapter.program);
        command.args(args).current_dir(self.consumer());
        if mode != Mode::Fetch {
            command.env_clear();
        }
        let mut child = command
            .envs(env)
            .envs(&self.env)
            .env("MAS_FIXTURE_DIR", &fixture)
            .env("MAS_OLD_PATH", old_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "{TOKEN}").unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(before, files(&self.consumer()), "the consumer was changed");
        assert_eq!(provided, files(&fixture), "the provider was changed");
        let left = std::fs::read_dir(private.path().join("go-tmp")).unwrap();
        assert_eq!(left.count(), 0, "something was left behind");

        let mut report = Report {
            success: output.status.success(),
            log: String::from_utf8_lossy(&output.stderr).into_owned(),
            ..Report::default()
        };
        let text = |v: &Value| v.as_str().unwrap().to_owned();
        for line in String::from_utf8(output.stdout).unwrap().lines() {
            let line: Value = serde_json::from_str(line).unwrap();
            assert_eq!(line["token"], TOKEN);
            assert!(!report.done && !report.timeout, "{line} after the end");
            match line["event"].as_str().unwrap() {
                "ready" => {}
                "discovered" => {
                    let tests = line["tests"].as_array().unwrap();
                    report.discovered = tests.iter().map(text).collect();
                }
                "start" => {
                    let test = text(&line["test"]);
                    assert!(report.discovered.contains(&test), "{test}");
                    assert!(!report.started.contains(&test), "{test} started twice");
                    report.started.push(test);
                }
                "result" => {
                    let (test, outcome) = (text(&line["test"]), text(&line["outcome"]));
                    assert!(report.discovered.contains(&test), "{test}");
                    let before = report.outcomes.insert(test, outcome.clone());
                    assert!(before.is_none() || before == Some(outcome));
                }
                "timeout" => report.timeout = true,
                "done" => report.done = true,
                other => panic!("{other}"),
            }
        }
        report
    }
}

impl Drop for World {
    fn drop(&mut self) {
        // What is in a module cache cannot be removed otherwise.
        let mut chmod = Command::new("chmod");
        let _ = chmod.args(["-R", "u+w"]).arg(self.dir.path()).status();
    }
}
