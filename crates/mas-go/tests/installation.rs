//! Finding the go command and what belongs to it.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use common::{adapter, launcher, Adapter, World};
use mas_go::{Go, GoError, Mode};

async fn find(dir: &Path, script: &str) -> Result<Go, GoError> {
    Go::find(&launcher(dir, script), dir).await
}

#[tokio::test]
async fn a_launcher_leads_to_the_real_one() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let real = adapter.go.program();
    let script = format!("exec '{}' \"$@\"", real.display());
    assert_eq!(find(dir.path(), &script).await.unwrap(), adapter.go);

    // Somebody without a home, such as a service, has no caches.
    let script = format!("exec env -i PATH=/usr/bin:/bin '{}' \"$@\"", real.display());
    let go = find(dir.path(), &script).await.unwrap();
    assert_eq!(go.program(), real);
    let private = dir.path().join("private");
    let env = go.environment(Mode::Run, "".as_ref(), &private).unwrap();
    for (name, below) in [("GOCACHE", "go-build"), ("GOMODCACHE", "go-mod")] {
        let (_, value) = env.iter().find(|(n, _)| *n == name).unwrap();
        assert_eq!(Path::new(value), dir.path().join(below));
    }
}

/// Go lets nobody write to the modules it has downloaded, so that only root could remove them.
#[tokio::test]
async fn a_module_cache_of_ones_own_can_be_removed() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let real = adapter.go.program().display();
    let script = format!("exec env -i PATH=/usr/bin:/bin '{real}' \"$@\"");
    let homeless = Box::leak(Box::new(Adapter {
        go: find(dir.path(), &script).await.unwrap(),
        program: adapter.program.clone(),
    }));
    let require = |name: &str| {
        format!(
            "-- go.mod --\nmodule example.com/{}\n\ngo 1.24\n\nrequire example.com/{name} v1.0.0\n\
             -- a.go --\npackage a\n\nimport _ \"example.com/{name}\"\n",
            if name == "dep" { "prov" } else { "cons" }
        )
    };
    let world = World::new(homeless, &require("prov"), &require("dep"));
    let proxy = format!("file://{}", world.path("proxy").display());
    let world = world.env("GOPROXY", proxy).env("GOSUMDB", "off");
    let dep = "-- go.mod --\nmodule example.com/dep\n-- sub/a.go --\npackage sub\n-- a.go --\npackage a\n";
    world.publish("example.com/dep", "v1.0.0", dep);
    let report = world.fetch();
    assert!(report.done, "{report}");
    let module = dir.path().join("go-mod/example.com/dep@v1.0.0/sub");
    let mode = std::fs::metadata(&module).unwrap().permissions().mode();
    assert_eq!(mode & 0o200, 0o200, "{mode:o}");
}

#[tokio::test]
async fn what_cannot_be_used_is_said() {
    let dir = tempfile::tempdir().unwrap();
    let error = Go::find(Path::new("no-such-go"), dir.path()).await;
    let error = error.unwrap_err().to_string();
    assert_eq!(
        error,
        "there is no program no-such-go here, which tests in Go need. Install Go 1.24 or newer, or \
         say where it is with go = \"/path/to/go\" in the table [runner] or [worker] of the profile"
    );

    let old =
        r#"echo '{"GOROOT":"/none","GOCACHE":"/c","GOMODCACHE":"/m","GOVERSION":"go1.21.3"}'"#;
    let error = find(dir.path(), old).await;
    let error = error.unwrap_err().to_string();
    assert!(
        error.ends_with("/go is go1.21.3, but the tests need Go 1.24 or newer"),
        "{error}"
    );

    for script in ["echo oh; echo why >&2; exit 3", "echo why"] {
        let error = find(dir.path(), script).await;
        let error = error.unwrap_err().to_string();
        assert!(error.contains("/go env failed: "), "{error}");
    }
}

/// The ids of the processes that have this text in their environment.
fn processes_with(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap() {
        let path = entry.unwrap().path();
        let environment = std::fs::read(path.join("environ")).unwrap_or_default();
        if environment
            .windows(text.len())
            .any(|part| part == text.as_bytes())
        {
            found.push(path.file_name().unwrap().to_str().unwrap().to_owned());
        }
    }
    found
}

/// Begins to build the adapter and stops when it is time, as an actor can be stopped.
async fn interrupt(go: &Go, work: &Path, is_time: impl Fn() -> bool) {
    let build = go.build_adapter(work);
    tokio::pin!(build);
    let begun = Instant::now();
    while !is_time() {
        assert!(
            begun.elapsed() < Duration::from_secs(60),
            "it did not come to that"
        );
        let done = tokio::time::timeout(Duration::from_millis(5), &mut build).await;
        assert!(done.is_err(), "{done:?} came first");
    }
}

#[tokio::test]
async fn an_interrupted_build_leaves_nothing() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    // With an empty build cache it takes a while.
    let real = adapter.go.program().display();
    let cache = dir.path().join("cache");
    let script = format!("exec env GOCACHE='{}' '{real}' \"$@\"", cache.display());
    let go = find(dir.path(), &script).await.unwrap();
    let has_written = || {
        let source = std::fs::read_dir(&work).unwrap().next();
        let temp = source.map(|source| source.unwrap().path().join("tmp"));
        temp.is_some_and(|temp| {
            std::fs::read_dir(temp).is_ok_and(|mut files| files.next().is_some())
        })
    };
    interrupt(&go, &work, has_written).await;
    assert_eq!(std::fs::read_dir(&work).unwrap().count(), 0);

    // Compilers are processes of their own. This one does not end by itself.
    let script = r#"[ "$1" = build ] && { sleep 1000 & wait; }
        echo '{"GOROOT":"/none","GOCACHE":"/c","GOMODCACHE":"/m","GOVERSION":"go1.99"}'"#;
    let go = find(dir.path(), script).await.unwrap();
    let mark = work.display().to_string();
    interrupt(&go, &work, || processes_with(&mark).len() == 2).await;
    let begun = Instant::now();
    while begun.elapsed() < Duration::from_secs(10) && !processes_with(&mark).is_empty() {
        std::thread::sleep(Duration::from_millis(20));
    }
    let left = processes_with(&mark);
    for id in &left {
        let _ = std::process::Command::new("kill").arg(id).status();
    }
    assert!(left.is_empty(), "{left:?} were still there");
}

/// What is written in Go passes what a Go programmer would run.
#[tokio::test]
async fn the_adapter_itself_is_in_order() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("driver");
    let go = |program: &Path, args: &[&str]| {
        let mut command = std::process::Command::new(program);
        let output = command
            .args(args)
            .current_dir(&source)
            .env("GOFLAGS", "")
            .output();
        let output = output.unwrap();
        let said = [output.stdout, output.stderr].concat();
        (output.status.success(), String::from_utf8(said).unwrap())
    };
    let program = adapter.go.program();
    let formatted = go(&program.with_file_name("gofmt"), &["-l", "."]);
    assert_eq!(formatted, (true, String::new()));
    assert_eq!(go(program, &["vet", "."]), (true, String::new()));
    let (passed, said) = go(program, &["test", "."]);
    assert!(passed, "{said}");
}
