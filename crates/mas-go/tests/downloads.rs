//! Modules that a machine cannot get, or not yet. That says nothing about a patch.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::{adapter, write, World};
use mas_go::{Absence, Answer, Missing, Mode, COMPILES, NOT_DOWNLOADED, OWN_GO_MOD, TESTS_COMPILE};

/// Half of it is kept for telling what is missing.
const LIMIT: Duration = Duration::from_secs(12);

const DEP: &str = "-- go.mod --\nmodule example.com/dep\n-- dep.go --\npackage dep\n";

/// Invented lines for go.sum. Without any it would be the repository that lacks something.
fn sums(module: &str, version: &str) -> String {
    let hash = "h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
    format!("{module} {version} {hash}\n{module} {version}/go.mod {hash}\n")
}

/// A consumer of `module`, whose package is imported, with some lines for go.mod.
fn requiring(module: &str, version: &str, more: &str) -> String {
    format!(
        "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\nrequire {module} {version}\n{more}\n\
         -- go.sum --\n{}\
         -- a.go --\npackage cons\n\nimport _ \"{module}\"\n",
        sums(module, version)
    )
}

/// Has it require a version that there is, with the true sums.
fn requiring_what_is_there(world: &World, module: &str, version: &str) {
    write(&world.consumer(), &requiring(module, version, ""));
    std::fs::remove_file(world.consumer().join("go.sum")).unwrap();
    world.go(&["mod", "tidy"]);
}

/// Answers every request for a path with a status and a text, as a module proxy does.
fn proxy(answer: impl Fn(&str) -> (u16, String) + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            let request = lines.next().unwrap_or(Ok(String::new())).unwrap();
            while lines.next().is_some_and(|l| !l.unwrap().is_empty()) {}
            let (status, body) = answer(request.split(' ').nth(1).unwrap_or_default());
            let length = body.len();
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Type: text/plain; charset=utf-8\r\n\
                 Content-Length: {length}\r\nConnection: close\r\n\r\n{body}"
            );
        }
    });
    // Go gives no password to such an address.
    format!("http://{address}/secret")
}

/// What fetching says of `example.com/dep` or another module with the version given.
#[track_caller]
fn fetched(world: &World) -> Missing {
    let report = world.fetch();
    assert!(report.done && report.success, "{report}");
    assert_eq!(report.missing.len(), 1, "{report}");
    let (test, modules) = &report.missing[0];
    assert_eq!((test.as_deref(), modules.len()), (None, 1), "{report}");
    // The log is for whoever runs this. The rest gets around.
    let told = format!("{:?} {:?}", report.missing, report.notes);
    assert!(!told.contains("secret"), "{told}");
    modules[0].clone()
}

#[tokio::test]
async fn it_is_told_whether_a_version_does_not_exist_or_cannot_be_had() {
    let Some(adapter) = adapter().await else {
        return;
    };
    // Another version is there, so this one does not exist.
    let world = World::new(adapter, &requiring("example.com/dep", "v1.9.0", ""), "").with_proxy();
    world.publish("example.com/dep", "v1.1.0", DEP);
    let missing = |module: &str, version: &str, reason| Missing {
        module: module.into(),
        version: version.into(),
        reason: Some(reason),
    };
    let gone = missing("example.com/dep", "v1.9.0", Absence::NoSuchVersion);
    assert_eq!(fetched(&world), gone);
    // It is named by the runs as well, which do not know why.
    for report in [world.list(), world.run("on")] {
        report.broke_off(NOT_DOWNLOADED);
        assert_eq!(report.missing_for(COMPILES), ["example.com/dep v1.9.0"]);
        assert!(!report.log.contains("not because of what"), "{report}");
        let found = report.missing[0].1[0].clone();
        assert_eq!(found.reason, None);
        assert_eq!(found.explained_by(std::slice::from_ref(&gone)), gone);
    }

    // Of this one nothing can be had, whatever is in the cache from before.
    requiring_what_is_there(&world, "example.com/dep", "v1.1.0");
    assert_eq!(world.fetch().missing, []);
    let hidden = missing("example.com/dep", "v1.9.0", Absence::Unavailable);
    write(
        &world.consumer(),
        &requiring("example.com/dep", "v1.9.0", ""),
    );
    std::fs::rename(world.path("proxy"), world.path("other")).unwrap();
    assert_eq!(fetched(&world), hidden);

    let versions = |path: &str| match path.ends_with("/list") {
        true => (200, "v1.1.0\nv1.2.0\n".to_owned()),
        false if path.ends_with("v1.2.0.mod") => (200, "module example.com/dep\n".to_owned()),
        false if path.contains("v1.2.0") => (
            200,
            "{\"Version\":\"v1.2.0\",\"Time\":\"2024-01-01T00:00:00Z\"}".to_owned(),
        ),
        false => (404, "not found".to_owned()),
    };
    let unknown = "not found: example.com/dep@v1.9.0: invalid version: unknown revision v1.9.0";
    // That is what a proxy says that has no access itself.
    let private = "not found: example.com/dep@v1.9.0: invalid version: git ls-remote -q origin: \
                   exit status 128: fatal: could not read Username for 'https://example.com'";
    let mut world = world;
    for (url, reason) in [
        (proxy(versions), Absence::NoSuchVersion),
        (proxy(|_| (404, unknown.into())), Absence::NoSuchVersion),
        (proxy(|_| (404, private.into())), Absence::Unavailable),
        (proxy(|_| (404, "not found".into())), Absence::Unavailable),
        (proxy(|_| (403, "no".into())), Absence::Unavailable),
        (proxy(|_| (500, "no".into())), Absence::Unavailable),
        // Nobody listens there.
        ("http://a:secret@127.0.0.1:1".into(), Absence::Unavailable),
        ("off".into(), Absence::Unavailable),
    ] {
        world = world.env("GOPROXY", &url);
        let found = fetched(&world);
        assert_eq!(found.reason, Some(reason), "{url}");
        assert_eq!(found.module, "example.com/dep", "{url}");
    }

    // It is the module that takes its place that is missing.
    let replace = "\nreplace example.com/dep => example.com/fork v1.2.3\n";
    let files = requiring("example.com/dep", "v1.9.0", replace);
    write(&world.consumer(), &files);
    let sums = sums("example.com/fork", "v1.2.3");
    std::fs::write(world.consumer().join("go.sum"), sums).unwrap();
    let fork = missing("example.com/fork", "v1.2.3", Absence::Unavailable);
    assert_eq!(fetched(&world), fork);
    assert_eq!(
        world.run("on").missing_for(COMPILES),
        ["example.com/fork v1.2.3"]
    );
}

/// Private modules come from their repositories.
#[tokio::test]
async fn a_repository_without_the_version_is_told_from_one_that_nobody_may_read() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let module = "github.com/acme/dep";
    let world = World::new(adapter, &requiring(module, "v1.9.0", ""), "").with_proxy();
    let source = world.path("dep");
    write(&source, &DEP.replace("example.com/dep", module));
    let git = |args: &[&str]| {
        let mut command = Command::new("git");
        command.args(["-c", "user.name=a", "-c", "user.email=a@example.com"]);
        command.args(args).current_dir(&source);
        let done = command.env("GIT_CONFIG_GLOBAL", "/dev/null").output();
        assert!(done.as_ref().unwrap().status.success(), "{done:?}");
    };
    git(&["init", "--quiet"]);
    git(&["add", "--all"]);
    git(&["commit", "--quiet", "--message=x"]);
    git(&["tag", "v1.0.0"]);
    let instead = |of: &str, dir: &Path| {
        format!(
            "[url \"file://{}\"]\n\tinsteadOf = https://github.com/acme/{of}\n",
            dir.display()
        )
    };
    let config = world.path("gitconfig");
    let text = instead("dep", &source) + &instead("none", &world.path("none"));
    std::fs::write(&config, text).unwrap();
    let world = world
        .env("GIT_CONFIG_GLOBAL", &config)
        .env("GOPROXY", "direct");
    for (module, version, reason) in [
        (module, "v1.9.0", Absence::NoSuchVersion),
        (
            module,
            "v0.0.0-20240101000000-abcdefabcdef",
            Absence::NoSuchVersion,
        ),
        ("github.com/acme/none", "v1.0.0", Absence::Unavailable),
    ] {
        write(&world.consumer(), &requiring(module, version, ""));
        let found = fetched(&world);
        assert_eq!(found.reason, Some(reason), "{found:?}");
        assert_eq!((&*found.module, &*found.version), (module, version));
    }
    requiring_what_is_there(&world, module, "v1.0.0");
    assert_eq!(world.fetch().missing, []);
    world.run("on").all("passed");
}

/// Whoever waits in vain has to know for what. Nobody says so when they are ended.
#[tokio::test]
async fn what_did_not_come_in_time_is_named() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let hang = || loop {
        std::thread::sleep(Duration::from_secs(60));
    };
    let late = |world: &World, module: &str| {
        let begun = Instant::now();
        let report = world.fetch();
        assert!(begun.elapsed() < LIMIT, "{report}");
        assert!(
            report.timeout && !report.done && !report.success,
            "{report}"
        );
        let missing = Missing {
            module: module.into(),
            version: "v1.9.0".into(),
            reason: Some(Absence::Unavailable),
        };
        assert_eq!(report.missing, [(None, vec![missing])], "{report}");
        let said =
            format!("Downloading modules was not done after 6s. Still missing: {module} v1.9.0\n");
        assert!(report.log.contains(&said), "{report}");
        report
    };
    let world = World::new(adapter, &requiring("example.com/dep", "v1.9.0", ""), "")
        .with_proxy()
        .limit(LIMIT)
        .env("GOPROXY", proxy(move |_| hang()));
    late(&world, "example.com/dep");
    // Then nobody says whether there is another version.
    let world = world.env(
        "GOPROXY",
        proxy(move |path| match path.contains("v1.9.0") {
            true => (404, "not found".into()),
            false => hang(),
        }),
    );
    late(&world, "example.com/dep");

    // It is the same with a host of private modules, which are not looked up by way of a proxy.
    let module = "github.com/acme/dep";
    write(&world.consumer(), &requiring(module, "v1.9.0", ""));
    let config = world.path("gitconfig");
    let instead = format!(
        "[url \"{}/\"]\n\tinsteadOf = https://github.com/\n",
        proxy(move |_| hang())
    );
    std::fs::write(&config, instead).unwrap();
    let world = world
        .env("GOPRIVATE", "github.com/acme")
        .env("GIT_CONFIG_GLOBAL", &config)
        .env("GIT_ALLOW_PROTOCOL", "http:https")
        .env("no_proxy", "127.0.0.1");
    late(&world, module);
}

/// No access to a host helps then, as nobody publishes such a module by itself.
#[tokio::test]
async fn a_module_of_the_workspace_that_cannot_be_had_is_no_matter_of_access() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let files = "-- go.work --\ngo 1.24\n\nuse (\n\t./svc\n\t./api\n)\n\
        -- api/go.mod --\nmodule example.com/api\n\ngo 1.24\n-- api/a.go --\npackage api\n\
        -- svc/go.mod --\nmodule example.com/cons\n\ngo 1.24\n\nrequire example.com/api v0.1.0\n\
        -- svc/a.go --\npackage cons\n\nimport _ \"example.com/api\"\n";
    let hint = "go.work is not used here, as others who use this module have none. go.mod needs a \
                line \"replace example.com/api => ../api\"";
    let sums = "-- svc/go.sum --\n\
        example.com/api v0.1.0 h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=\n\
        example.com/api v0.1.0/go.mod h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=\n";
    // Nobody listens there.
    let world = World::alone(adapter, files).env("GOPROXY", "http://127.0.0.1:1");
    let says = |world: &World| {
        let log = world.start(Mode::Fetch, "on", "svc").log;
        let lines: Vec<_> = log.lines().filter(|line| *line == hint).collect();
        assert_eq!(lines.len(), 1, "{log}");
        log
    };
    says(&world);
    write(&world.consumer(), sums);
    says(&world);
    let listed = world.start(Mode::List, "on", "svc");
    listed.broke_off("could not be downloaded");
    let (before, _) = listed
        .log
        .split_once("whoever runs this needs access")
        .unwrap();
    assert!(
        before.ends_with(&format!("{hint}. If it is another module: ")),
        "{before}"
    );
    // It need not be required.
    write(
        &world.consumer(),
        "-- svc/go.mod --\nmodule example.com/cons\n\ngo 1.24\n",
    );
    says(&world);
    // Nor does it matter whether anybody answers.
    write(&world.consumer(), files);
    let world = world.limit(LIMIT).env(
        "GOPROXY",
        proxy(|_| loop {
            std::thread::sleep(Duration::from_secs(60));
        }),
    );
    let log = says(&world);
    assert!(
        log.contains("Still missing: example.com/api v0.1.0"),
        "{log}"
    );

    // It has nothing to do with what cannot be had otherwise.
    let world =
        World::alone(adapter, &files.replace("\t./api\n", "")).env("GOPROXY", "http://127.0.0.1:1");
    let log = world.start(Mode::Fetch, "on", "svc").log;
    assert!(
        log.contains("example.com/api") && !log.contains("go.work"),
        "{log}"
    );
}

const CONSUMER: &str = "-- go.mod --\nmodule example.com/cons\n\ngo 1.24\n\n\
    require example.com/prov v1.0.0\n\
    -- a.go --\npackage cons\n\nimport \"example.com/prov\"\n\nvar X = prov.Get().Qty\n\
    -- a_test.go --\npackage cons\n\nimport \"testing\"\n\nfunc TestA(t *testing.T) {}\n";
const PROVIDER: &str = "-- go.mod --\nmodule example.com/prov\n\ngo 1.24\n\
    -- a.go --\npackage prov\n\ntype Item struct{ Qty, Quantity int }\n\n\
    func Get() (i Item) { return }\n";

/// A runner without access to the version that a patch names says so, and all the rest.
#[tokio::test]
async fn only_what_needs_a_module_is_open_without_it() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let mut world = World::new(adapter, CONSUMER, PROVIDER).with_proxy();
    let first = PROVIDER.replace("Qty, Quantity", "Qty");
    world.publish("example.com/prov", "v1.0.0", &first);
    world.publish("example.com/prov", "v1.1.0", PROVIDER);
    world.go(&["mod", "tidy"]);
    assert_eq!(world.is_the_base().alone.unwrap().answer, Answer::Yes);
    write(
        &world.consumer(),
        "-- a.go --\npackage cons\n\nimport \"example.com/prov\"\n\nvar X = prov.Get().Quantity\n",
    );
    world.go(&["get", "example.com/prov@v1.1.0"]);
    world.run("off").all("passed");

    let there = world.path("proxy/example.com/prov/@v");
    let away = world.path("away");
    std::fs::rename(&there, &away).unwrap();
    std::fs::create_dir(&there).unwrap();
    for name in ["v1.0.0.info", "v1.0.0.mod", "v1.0.0.zip"] {
        std::fs::copy(away.join(name), there.join(name)).unwrap();
    }
    std::fs::write(there.join("list"), "v1.0.0\n").unwrap();
    world.go(&["clean", "-modcache"]);
    let missing = fetched(&world);
    assert_eq!(missing.reason, Some(Absence::NoSuchVersion));
    assert_eq!(missing.version, "v1.1.0");
    let report = world.run("off");
    assert!(report.done && report.success, "{report}");
    assert_eq!(report.missing_for(OWN_GO_MOD), ["example.com/prov v1.1.0"]);
    assert!(report.discovered.contains(&OWN_GO_MOD.to_owned()));
    assert_eq!(report.outcome(OWN_GO_MOD), None);
    for test in [COMPILES, TESTS_COMPILE, ".TestA"] {
        report.is(test, "passed");
    }
    let why = "the module with its own go.mod needs a module that could not be downloaded: \
               example.com/prov v1.1.0.";
    assert!(report.log.contains(why), "{report}");

    // By the time somebody asks again it may be there.
    std::fs::remove_dir_all(&there).unwrap();
    std::fs::rename(&away, &there).unwrap();
    assert_eq!(world.fetch().missing, []);
    world.run("off").all("passed");
}

/// A module that only tests need is noticed when these are built.
#[tokio::test]
async fn tests_can_lack_a_module_too() {
    let Some(adapter) = adapter().await else {
        return;
    };
    let files = requiring("example.com/dep", "v1.1.0", "").replace("-- a.go --", "-- a_test.go --");
    let world = World::new(adapter, &format!("{files}-- a.go --\npackage cons\n"), "").with_proxy();
    let mid =
        "-- go.mod --\nmodule example.com/dep\n\ngo 1.24\n\nrequire example.com/more v0.1.0\n\
               -- dep.go --\npackage dep\n\nimport _ \"example.com/more\"\n";
    world.publish("example.com/dep", "v1.1.0", mid);
    let more = "-- go.mod --\nmodule example.com/more\n-- a.go --\npackage more\n";
    world.publish("example.com/more", "v0.1.0", more);
    std::fs::remove_file(world.consumer().join("go.sum")).unwrap();
    world.go(&["mod", "tidy"]);
    world.go(&["clean", "-modcache"]);
    let report = world.run("on");
    report.broke_off(NOT_DOWNLOADED);
    let missing = report.missing_for(TESTS_COMPILE);
    assert_eq!(missing, ["example.com/dep v1.1.0"]);
    report.is(COMPILES, "passed");

    // One that it needs in turn, which nobody has any more.
    std::fs::remove_dir_all(world.path("proxy/example.com/more")).unwrap();
    let found = fetched(&world);
    assert_eq!(found.module, "example.com/more");
    assert_eq!(found.reason, Some(Absence::Unavailable));
    let report = world.run("on");
    let missing = report.missing_for(TESTS_COMPILE);
    assert_eq!(missing, ["example.com/more v0.1.0"]);
}
