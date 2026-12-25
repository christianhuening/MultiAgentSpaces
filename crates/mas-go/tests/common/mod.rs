//! Small modules, and the adapter run on them the way the runner does.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use mas_go::{Alone, Answer, Go, Missing, Mode, Options, OwnGoMod, Settings, FROM_PROVIDER};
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

/// A program called `go` that does what `script` says.
pub fn launcher(dir: &Path, script: &str) -> PathBuf {
    let (text, path) = (dir.join("text"), dir.join("go"));
    std::fs::write(&text, format!("#!/bin/sh\n{script}\n")).unwrap();
    // By another process: what this one has open for writing while another test starts
    // something cannot be executed.
    let mut install = Command::new("install");
    let done = install.args(["-m", "755"]).args([&text, &path]).status();
    assert!(done.unwrap().success());
    path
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

/// A test that listens on a socket in its own directory, and says which that is. The system allows
/// a path of 107 characters.
pub const SERVES: &str = r#"
-- serves/a_test.go --
package serves

import (
	"fmt"
	"net"
	"path/filepath"
	"testing"
)

func TestServesOnASocket(t *testing.T) {
	path := filepath.Join(t.TempDir(), "server.sock")
	fmt.Println("listens on " + path)
	l, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	l.Close()
	if t.Name() != "TestServesOnASocket" {
		t.Error(t.Name())
	}
}
"#;

/// Where the tests in [`SERVES`] had their directories.
pub fn served_in(said: &str) -> Vec<String> {
    let paths = said.lines().filter_map(|l| l.split_once("listens on "));
    let above = paths.map(|(_, path)| path.split_once("/TestServesOnASocket").unwrap().0);
    above.map(str::to_owned).collect()
}

/// All files below a directory with their contents, and links with what they lead to.
pub fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let link = std::fs::read_link(&path);
            if link.is_err() && path.is_dir() {
                dirs.push(path);
            } else {
                let content = match link {
                    Ok(to) => to.into_os_string().into_encoded_bytes(),
                    Err(_) => std::fs::read(&path).unwrap(),
                };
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
    /// What was said of failed tests, for people.
    pub why: Vec<(Vec<String>, String)>,
    pub timeout: bool,
    /// What people are told besides.
    pub notes: Vec<String>,
    /// What the compiler says of tests that use what is gone.
    pub uses_gone: Option<String>,
    /// Modules that are not there, with the test that cannot be told for lack of them.
    pub missing: Vec<(Option<String>, Vec<Missing>)>,
    /// For a listing.
    pub broken: Option<String>,
    /// Whether it is only tests that are broken, whether nobody got as far as looking for tests, and
    /// whether all is well without the provider's checkout.
    pub compiles: bool,
    pub tests_unknown: bool,
    pub healthy_alone: Option<Answer>,
    pub alone: Option<Alone>,
    /// Files with tests that build constraints leave out, mistakes in the others, and whether
    /// tests get to the provider.
    pub ignored: Vec<String>,
    /// The same for packages that are left out.
    pub left_out: Vec<String>,
    /// Directories of other modules with tests.
    pub nested: Vec<String>,
    pub hopeless: Vec<String>,
    pub reaches_provider: Option<bool>,
    pub done: bool,
    pub success: bool,
    pub log: String,
}

impl Report {
    /// The outcome of a test, whose id is given without the module.
    #[track_caller]
    pub fn is(&self, test: &str, outcome: &str) {
        let id = match test.starts_with("go") {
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

    /// What was said of a test that has failed or passed, or `None` if it was not there.
    pub fn outcome(&self, id: &str) -> Option<&str> {
        self.outcomes.get(id).map(String::as_str)
    }

    /// What was said of a failed test, whose id is given in full.
    pub fn why(&self, id: &str) -> String {
        let about = |(tests, _): &&(Vec<String>, String)| tests.iter().any(|t| t == id);
        let said = self.why.iter().filter(about).map(|(_, text)| text.as_str());
        said.collect::<Vec<_>>().join("\n")
    }

    /// The id of the test that the provider's checkout is used, if it is there.
    pub fn uses_provider(&self) -> Option<&str> {
        let mut ids = self.discovered.iter().map(String::as_str);
        ids.find(|id| id.starts_with(FROM_PROVIDER))
    }

    /// The modules that were missing for a test, as `path version`.
    #[track_caller]
    pub fn missing_for(&self, test: &str) -> Vec<String> {
        assert_eq!(self.missing.len(), 1, "{self}");
        assert_eq!(self.missing[0].0.as_deref(), Some(test), "{self}");
        let modules = self.missing[0].1.iter();
        modules
            .map(|m| format!("{} {}", m.module, m.version))
            .collect()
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
        write!(
            f,
            "{:?}\nmissing: {:?}\ndone: {}\n{}",
            self.outcomes, self.missing, self.done, self.log
        )
    }
}

/// A consumer and a provider.
pub struct World {
    adapter: &'static Adapter,
    dir: TempDir,
    limit: Duration,
    pub settings: Settings,
    /// As the listing of the state before the change said it, and whether it is to be asked.
    from_provider: Option<String>,
    base: Option<Alone>,
    ask_alone: bool,
    /// The directory for a run, if it is to be a certain one.
    private: Option<PathBuf>,
    /// On top of the environment of the runner, and of that for the tests.
    env: BTreeMap<String, OsString>,
    /// Where the module is in the consumer's checkout.
    module: String,
    /// Its tests change the checkout.
    leaves_traces: bool,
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
            settings: Settings::default(),
            from_provider: None,
            base: None,
            ask_alone: false,
            private: None,
            env: BTreeMap::from([("GOPROXY".into(), "off".into())]),
            module: ".".into(),
            leaves_traces: false,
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

    /// Has runs use a directory whose path is that long. A runner has 40 characters.
    pub fn below(mut self, length: usize) -> Self {
        let above = self.path("").as_os_str().len();
        assert!(above < length, "TMPDIR is too long for this test");
        self.private = Some(self.path(&"p".repeat(length - above)));
        self
    }

    pub fn module_in(mut self, dir: &str) -> Self {
        std::fs::remove_file(self.consumer().join("go.mod")).unwrap();
        self.module = dir.into();
        self
    }

    /// Nobody minds if there is something else in the checkout after a run.
    pub fn leaves_traces(mut self) -> Self {
        self.leaves_traces = true;
        self
    }

    /// Has listings say whether it builds without the provider's checkout.
    pub fn asks_alone(mut self) -> Self {
        self.ask_alone = true;
        self
    }

    /// Fetches, lists and keeps what the listing says for the runs that follow, as the runner does
    /// with the state before a change.
    #[track_caller]
    pub fn is_the_base(&mut self) -> Report {
        self.ask_alone = true;
        (self.from_provider, self.base) = (None, None);
        let fetched = self.fetch();
        assert!(fetched.done, "{fetched}");
        let listed = self.list();
        assert!(listed.done, "{listed}");
        self.from_provider = listed.uses_provider().map(str::to_owned);
        self.base = listed.alone.clone();
        listed
    }

    /// Runs do not look at how it builds without the provider's checkout, as those of a
    /// provider's patch.
    pub fn only_with_the_provider(&mut self) {
        (self.base, self.ask_alone) = (None, false);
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
        let mut list = OpenOptions::new();
        let list = list.create(true).append(true);
        writeln!(list.open(versions.join("list")).unwrap(), "{version}").unwrap();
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
        self.start(Mode::Fetch, "on", &self.module)
    }
    pub fn list(&self) -> Report {
        self.start(Mode::List, "on", &self.module)
    }
    pub fn run(&self, old_path: &str) -> Report {
        self.start(Mode::Run, old_path, &self.module)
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
        let changes = mode == Mode::Run && self.leaves_traces;
        let before = (!changes).then(|| files(&self.consumer()));
        let fixture = match self.provider().is_dir() {
            true => self.provider(),
            false => self.consumer(),
        };
        let provided = files(&fixture);
        let temp = tempfile::tempdir().unwrap();
        let private = self.private.clone();
        let private = private.unwrap_or_else(|| temp.path().to_owned());
        let go = &self.adapter.go;
        let options = Options {
            settings: &self.settings,
            from_provider: self.from_provider.as_deref(),
            own_go_mod: match (&self.base, self.ask_alone) {
                (Some(base), _) if mode != Mode::List => OwnGoMod::Compare(base),
                (_, true) => OwnGoMod::Ask,
                _ => OwnGoMod::Skip,
            },
        };
        let args = go.arguments(mode, dir, self.limit, &options);
        let path = OsString::from("/usr/local/bin:/usr/bin:/bin");
        let env = go.environment(mode, &path, &private).unwrap();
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
        if let Some(before) = before {
            assert_eq!(before, files(&self.consumer()), "the consumer was changed");
        }
        // That is what the adapter calls a directory that it needs beside the checkout for a while.
        for entry in std::fs::read_dir(self.dir.path()).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            assert!(name.parse::<u64>().is_err(), "{name} was left");
        }
        assert_eq!(provided, files(&fixture), "the provider was changed");
        // The go command keeps no accounts there either, which it would do after its end.
        let left: Vec<_> = files(&private).into_keys().collect();
        let expected: &[&str] = match mode {
            Mode::Fetch => &[],
            Mode::List | Mode::Run => &["home/.config/go/telemetry/mode"],
        };
        if !changes {
            assert_eq!(left, expected.iter().map(Path::new).collect::<Vec<_>>());
        } else {
            // So that they can be removed.
            let mut chmod = Command::new("chmod");
            chmod
                .args(["-R", "u+rwX"])
                .arg(&private)
                .arg(self.consumer());
            assert!(chmod.status().unwrap().success());
        }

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
                "why" => {
                    let tests = line["tests"].as_array().unwrap().iter().map(text);
                    report.why.push((tests.collect(), text(&line["text"])));
                }
                "timeout" => report.timeout = true,
                "note" => report.notes.push(text(&line["text"])),
                "uses_gone" => report.uses_gone = Some(text(&line["text"])),
                "missing" => {
                    let modules = serde_json::from_value(line["modules"].clone()).unwrap();
                    let test = line["test"].as_str().map(str::to_owned);
                    report.missing.push((test, modules));
                }
                "broken" => {
                    report.broken = Some(text(&line["text"]));
                    report.compiles = line["compiles"].as_bool().unwrap();
                    report.tests_unknown = line["tests_unknown"].as_bool().unwrap();
                    let alone = serde_json::from_value(line["alone"].clone());
                    report.healthy_alone = alone.unwrap();
                }
                "alone" => report.alone = Some(serde_json::from_value(line.clone()).unwrap()),
                "seen" => {
                    let list = |of: &str| line[of].as_array().unwrap().iter().map(text).collect();
                    (report.ignored, report.left_out) = (list("ignored"), list("left_out"));
                    report.nested = list("nested");
                    report.hopeless = list("hopeless");
                    report.reaches_provider = line["reaches_provider"].as_bool();
                }
                "done" => report.done = true,
                other => panic!("{other}"),
            }
        }
        if mode == Mode::Run && report.done {
            for test in &report.discovered {
                if report
                    .missing
                    .iter()
                    .any(|(of, _)| of.as_ref() == Some(test))
                {
                    assert_eq!(report.outcome(test), None, "{report}");
                    continue;
                }
                assert!(report.outcomes.contains_key(test), "{test} has no result");
                let failed = report.outcomes[test] == "failed";
                let explained = !report.why(test).is_empty();
                // Up to a limit.
                assert!(
                    explained == failed || report.why.len() > 100,
                    "{test}\n{report}"
                );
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
