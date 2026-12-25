//! The world itself: reproducible, and signed consistently.

#[macro_use]
mod common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use mas_demo::{names, repo_fixtures_dir, DemoError, DemoOptions, DemoWorld, Language};
use mas_go::{Go, Mode, Options, OwnGoMod, Settings};
use mas_trust::{Digest, KeyPair, KitManifest, Observed, Policy, TaskRole};
use mas_vocab::{
    tree_digest, unpack_archive, BlobStore, Framework, Git, RepoDir, TestFiles, VocabError,
};
use serde_json::{json, Value};
use tempfile::TempDir;

async fn world(language: Language) -> (TempDir, DemoWorld) {
    let dir = tempfile::tempdir().unwrap();
    let options = DemoOptions {
        language,
        ..DemoOptions::default()
    };
    let world = DemoWorld::create(&language.fixtures_dir(), dir.path(), options)
        .await
        .unwrap();
    (dir, world)
}

in_each_language! {
    two_worlds_differ_only_in_their_paths,
    repositories_and_contract_versions_match_the_fixtures,
    policies_are_those_of_the_specification,
    kits_are_complete_and_declare_what_is_found,
    a_world_can_be_opened_again,
}

async fn two_worlds_differ_only_in_their_paths(language: Language) {
    let ((dir1, one), (dir2, two)) = (world(language).await, world(language).await);
    assert_ne!(one.work_dir(), two.work_dir());

    assert_eq!(one.realms().len(), 4);
    for (x, y) in one.realms().iter().zip(two.realms()) {
        assert_eq!(x.head, y.head);
        assert_eq!(x.signed_policy, y.signed_policy);
        assert_ne!(x.tuple.repo_url, y.tuple.repo_url);
    }
    assert_eq!(one.kits(), two.kits());
    assert_eq!(one.trust_policy(), two.trust_policy());
    assert_eq!((one.d0(), one.d1()), (two.d0(), two.d1()));
    assert_eq!(
        one.delegation("d", "alice").unwrap(),
        two.delegation("d", "alice").unwrap()
    );

    // Root, runner, and three per realm; all different.
    let ids = |w: &DemoWorld| -> Vec<_> { w.keys().values().map(KeyPair::key_id).collect() };
    assert_eq!(ids(&one), ids(&two));
    let mut distinct = ids(&one);
    distinct.sort();
    distinct.dedup();
    assert_eq!(distinct.len(), 14);
    for (name, key) in one.keys() {
        let loaded = KeyPair::load(one.key_path(name).unwrap()).unwrap();
        assert_eq!(loaded.key_id(), key.key_id());
    }
    drop((dir1, dir2));
}

fn run(program: &Path, cwd: &Path) {
    let status = Command::new(program).current_dir(cwd).status().unwrap();
    assert!(status.success(), "{}", program.display());
}

async fn repositories_and_contract_versions_match_the_fixtures(language: Language) {
    let (dir, world) = world(language).await;
    for realm in world.realms() {
        let t = &realm.tuple;
        let head = Git::new()
            .branch_head(&t.repo_url, &t.branch)
            .await
            .unwrap();
        assert_eq!(head.as_ref(), Some(&realm.head));
        let export = dir.path().join(format!("export-{}", t.realm));
        Git::new()
            .export_commit(&t.repo_url, &realm.head, &export)
            .await
            .unwrap();
        let service = language.fixtures_dir().join(format!("service-{}", t.realm));
        assert_eq!(
            tree_digest(&export).unwrap(),
            tree_digest(&service).unwrap()
        );
        assert!(t.test_dir.in_checkout(&export).is_dir());
        assert_eq!(t.framework, language.framework().name());
    }

    // The expand script really leads from d0 to d1.
    let a = dir.path().join("export-a");
    let version = || {
        let file = std::fs::read(a.join(language.contract_file())).unwrap();
        Digest::of_bytes(file).to_string()
    };
    assert_eq!(version(), world.d0());
    run(&world.agents().expand, &a);
    assert_eq!(version(), world.d1());
    assert_ne!(world.d0(), world.d1());
    let document = &world.change().context[0];
    assert_eq!(Digest::of_bytes(&document.content).as_str(), world.d1());
    assert_eq!(document.name, language.contract_file());

    // The other scripts are there and run.
    run(&world.agents().contract, &a);
    run(&world.agents().adapt, &dir.path().join("export-b"));
    run(&world.agents().bad_edit_tests, &dir.path().join("export-c"));
    run(&world.agents().noop, dir.path());
    let slow = Command::new(&world.agents().slow).arg("0").status();
    assert!(slow.unwrap().success());
}

async fn policies_are_those_of_the_specification(language: Language) {
    let (_dir, world) = world(language).await;
    let tests = match language {
        Language::Python => json!(["tests/**"]),
        Language::Go => json!(["**/*_test.go", "**/testdata/**"]),
    };
    let parse = |v| serde_json::from_value::<Policy>(v).unwrap();
    for (realm, owner) in [("b", "bob"), ("c", "carol"), ("d", "dave")] {
        let want = parse(json!({
            "audience": {"space_id": world.space_id()},
            "realm": realm,
            "version": 1,
            "signers": {"threshold": 1, "roles": ["runner"]},
            "require": [
                {"phase": "control", "oracle": ["pre-existing"], "subject": "base",
                 "fixture_old_path": "off", "expect": "FAILED"},
                {"phase": "green", "oracle": ["pre-existing"], "subject": "candidate",
                 "fixture_old_path": "off", "expect": "PASSED", "min_runs": 2},
                {"phase": "regression", "oracle": ["pre-existing"], "subject": "candidate",
                 "fixture_old_path": "on", "expect": "PASSED"},
            ],
            "non_vacuity": {"max_skipped": 0, "require_declared_equals_executed": true},
            "independence": {"exclude_oracles": ["self"], "kit_author_ne_patch_author": true},
            "patch_from": [owner],
            "forbid_paths": tests,
            "human_approval": "none",
        }));
        assert_eq!(world.realm(realm).unwrap().policy, want);
    }
    let want = parse(json!({
        "audience": {"space_id": world.space_id()},
        "realm": "a",
        "version": 1,
        "require": [
            {"phase": "regression", "oracle": ["pre-existing"], "subject": "candidate",
             "expect": "PASSED"},
            {"phase": "provider-verify", "oracle": ["pre-existing"], "subject": "candidate",
             "expect": "PASSED", "applies_to": ["contract"]},
        ],
        "independence": {"kit_author_ne_patch_author": false},
        "patch_from": ["alice"],
        "forbid_paths": tests,
    }));
    assert_eq!(world.provider().policy, want);
    for realm in world.realms() {
        assert_eq!(realm.signed_policy.digest, realm.policy.digest().unwrap());
    }

    let kits = world.kits();
    let require = serde_json::to_value(world.change().require).unwrap();
    let pinned = |kit: &Digest| {
        json!({"phase": "green", "oracle": ["provider"], "subject": "candidate",
               "expect": "PASSED", "min_runs": 1, "kit": kit})
    };
    let with = |kit, old_path: &str| {
        let mut line = pinned(kit);
        line["fixture_old_path"] = json!(old_path);
        line
    };
    assert_eq!(
        require,
        json!({
            "expand": [
                with(&kits.v2.digest, "on"),
                with(&kits.v2.digest, "off"),
                with(&kits.v1.digest, "on"),
            ],
            "contract": [pinned(&kits.qty_removed.digest)],
        })
    );
    assert_eq!(world.change().require.lines(TaskRole::Expand).len(), 3);
}

/// What Python finds in a kit.
fn python_finds(tests: &Path) -> Vec<String> {
    let list = "import sys, unittest\n\
                def walk(s):\n\
                \x20   for t in s:\n\
                \x20       if isinstance(t, unittest.TestSuite): walk(t)\n\
                \x20       else: print(t.id())\n\
                walk(unittest.defaultTestLoader.discover(sys.argv[1]))\n";
    let output = Command::new("python3")
        .args(["-B", "-c", list])
        .arg(tests)
        .env("MAS_FIXTURE_DIR", repo_fixtures_dir().join("service-a"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    stdout.lines().map(String::from).collect()
}

/// The program that runs Go's tests for the runner.
struct GoAdapter {
    go: Go,
    program: PathBuf,
}

impl GoAdapter {
    /// `None` if the tests are to do without Go.
    async fn build(dir: &Path) -> Option<Self> {
        if std::env::var_os("MAS_TEST_WITHOUT_GO").is_some() {
            return None;
        }
        let go = Go::find(Path::new("go"), dir)
            .await
            .expect("this test needs Go; with MAS_TEST_WITHOUT_GO=1 it is left out");
        let program = go.build_adapter(dir).await.unwrap();
        Some(GoAdapter { go, program })
    }

    /// What it finds in a kit, put into a provider that serves both shapes, so that all kits
    /// compile.
    fn finds(&self, world: &DemoWorld, tests: &Path, dir: &Path) -> Vec<String> {
        let (checkout, private) = (dir.join("checkout"), dir.join("private"));
        let copied = Command::new("cp")
            .arg("-R")
            .arg(world.language().fixtures_dir().join("service-a"))
            .arg(&checkout)
            .status();
        assert!(copied.unwrap().success());
        run(&world.agents().expand, &checkout);
        TestFiles::new(Framework::GoTest, RepoDir::new(".").unwrap())
            .unwrap()
            .put_kit(&checkout, tests)
            .unwrap();

        std::fs::create_dir(&private).unwrap();
        let path = "/usr/local/bin:/usr/bin:/bin".as_ref();
        let limit = Duration::from_secs(300);
        let options = Options {
            settings: &Settings::default(),
            from_provider: None,
            own_go_mod: OwnGoMod::Skip,
        };
        let mut adapter = Command::new(&self.program)
            .args(self.go.arguments(Mode::List, ".", limit, &options))
            .current_dir(&checkout)
            .env_clear()
            .envs(self.go.environment(Mode::List, path, &private).unwrap())
            .env("MAS_FIXTURE_DIR", &checkout)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        adapter.stdin.take().unwrap().write_all(b"t\n").unwrap();
        let output = adapter.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let events = stdout.lines().map(|l| serde_json::from_str(l).unwrap());
        let found = events.filter(|e: &Value| e["event"] == "discovered");
        let found: Vec<_> = found.map(|e| e["tests"].clone()).collect();
        assert_eq!(found.len(), 1);
        serde_json::from_value(found[0].clone()).unwrap()
    }
}

/// Archive, tree digest and declared tests of each kit agree with what a runner will see.
async fn kits_are_complete_and_declare_what_is_found(language: Language) {
    let (dir, world) = world(language).await;
    let go = match language {
        Language::Python => None,
        Language::Go => GoAdapter::build(dir.path()).await,
    };
    for kit in world.kits().all() {
        let archive = world.blobs().get(&kit.archive).await.unwrap();
        let place = dir.path().join(&kit.name);
        let tests = place.join("tests");
        unpack_archive(&archive, &tests).unwrap();
        assert_eq!(tree_digest(&tests).unwrap(), kit.tree);

        let verified = world
            .verifier()
            .verify(&kit.envelope, Observed::default())
            .unwrap();
        let manifest: &KitManifest = verified.get().unwrap();
        assert_eq!(verified.digest(), &kit.digest);
        assert_eq!(manifest.realm.as_deref(), Some("a"));
        assert_eq!(verified.signers()[0].subject, kit.author);

        assert_eq!(manifest.framework, language.framework().name());
        let mut found = match (language, &go) {
            (Language::Python, _) => python_finds(&tests),
            (Language::Go, Some(go)) => go.finds(&world, &tests, &place),
            (Language::Go, None) => continue,
        };
        found.sort();
        assert_eq!(manifest.declared_tests, found);
    }
}

fn assert_same(one: &DemoWorld, two: &DemoWorld) {
    assert_eq!(one.work_dir(), two.work_dir());
    assert_eq!(one.realms(), two.realms());
    assert_eq!(one.provider(), two.provider());
    assert_eq!(one.realm("c").unwrap(), two.realm("c").unwrap());
    assert_eq!(one.root_public(), two.root_public());
    assert_eq!(one.trust_policy(), two.trust_policy());
    assert_eq!(one.verifier().trust_policy(), two.verifier().trust_policy());
    assert_eq!(one.kits(), two.kits());
    assert_eq!(one.agents(), two.agents());
    assert_eq!((one.d0(), one.d1()), (two.d0(), two.d1()));
    assert_eq!(one.space_id(), two.space_id());
    assert_eq!(one.kernel_config(), two.kernel_config());
    assert_eq!(one.change(), two.change());
    assert_eq!(one.expand_task(), two.expand_task());
}

async fn a_world_can_be_opened_again(language: Language) {
    let dir = tempfile::tempdir().unwrap();
    let work_dir = dir.path().join("w");
    let options = DemoOptions {
        space_id: "another-space".into(),
        omit_dependencies: vec!["c".into()],
        language,
    };
    let made = DemoWorld::create(&language.fixtures_dir(), &work_dir, options)
        .await
        .unwrap();
    // However the directory is called.
    let opened = DemoWorld::open(&work_dir.join("keys/..")).unwrap();
    assert_same(&made, &opened);
    assert_eq!(opened.space_id(), "another-space");
    assert_eq!(opened.language(), language);
    let ids = |w: &DemoWorld| -> Vec<_> {
        let keys = w.keys().iter();
        keys.map(|(name, key)| (name.clone(), key.key_id(), w.key_path(name).unwrap()))
            .collect()
    };
    assert_eq!(ids(&made), ids(&opened));
    assert_eq!(
        made.delegation("d", "alice").unwrap(),
        opened.delegation("d", "alice").unwrap()
    );
    // One blob store.
    for kit in opened.kits().all() {
        assert!(opened.blobs().contains(&kit.archive).await.unwrap());
    }
    let blob = made.blobs().put(b"new").await.unwrap();
    assert_eq!(opened.blobs().get(&blob).await.unwrap(), b"new");
}

#[tokio::test]
async fn a_participant_needs_no_key_but_its_own() {
    let (dir, made) = world(Language::Python).await;
    for name in made.keys().keys() {
        if *name != names::agent("bob") {
            std::fs::remove_file(made.key_path(name).unwrap()).unwrap();
        }
    }
    let opened = DemoWorld::open(dir.path()).unwrap();
    assert_same(&made, &opened);
    assert_eq!(opened.keys().len(), 1);
    assert!(opened.key(&names::agent("bob")).is_ok());
    let root = opened.key(names::ROOT);
    assert!(matches!(root, Err(DemoError::Unknown { .. })), "{root:?}");
    assert!(opened.key_path(names::ROOT).is_err());

    // What is left tells no secrets.
    for file in ["world.json", "keys/root.pub.json"] {
        let bytes = std::fs::read(dir.path().join(file)).unwrap();
        for (name, key) in made.keys() {
            assert!(!key.is_secret_in(&bytes), "{file} has the key {name}");
        }
    }
}

#[tokio::test]
async fn only_a_complete_world_can_be_opened() {
    let (dir, made) = world(Language::Python).await;
    let open = || DemoWorld::open(dir.path());
    let nothing = tempfile::tempdir().unwrap();
    for missing in [nothing.path(), &nothing.path().join("w")] {
        let world = DemoWorld::open(missing);
        assert!(matches!(world, Err(DemoError::Io { .. })), "{world:?}");
    }

    let path = dir.path().join("world.json");
    let good = std::fs::read_to_string(&path).unwrap();
    let json: serde_json::Value = serde_json::from_str(&good).unwrap();
    let changed = |change: &dyn Fn(&mut serde_json::Value)| {
        let mut json = json.clone();
        change(&mut json);
        std::fs::write(&path, json.to_string()).unwrap();
        open().unwrap_err()
    };
    let other_format = changed(&|w| w["format"] = json!(0));
    assert!(
        other_format.to_string().contains("format 0"),
        "{other_format}"
    );
    let elsewhere = changed(&|w| w["work_dir"] = json!("/elsewhere"));
    assert!(elsewhere.to_string().contains("/elsewhere"), "{elsewhere}");
    let no_realms = changed(&|w| w["realms"] = json!([]));
    assert!(matches!(no_realms, DemoError::World { .. }), "{no_realms}");
    let other_kit = changed(&|w| {
        w["kits"]["v1"]["fields"]["digest"] = json!(made.kits().v2.digest);
    });
    let mismatch = matches!(
        other_kit,
        DemoError::Vocab(VocabError::Mismatch {
            field: "digest",
            ..
        })
    );
    assert!(mismatch, "{other_kit}");
    std::fs::write(&path, &good[..good.len() / 2]).unwrap();
    assert!(matches!(open(), Err(DemoError::World { .. })));
    std::fs::write(&path, &good).unwrap();
    open().unwrap();

    // Signatures count from the root key that is pinned.
    let root = dir.path().join("keys/root.pub.json");
    let runner = made.key(names::RUNNER).unwrap().public();
    let other = json!({"key_id": runner.key_id(), "public": runner});
    std::fs::write(&root, other.to_string()).unwrap();
    assert!(matches!(open(), Err(DemoError::Trust(_))));
    let mixed = json!({"key_id": runner.key_id(), "public": made.root_public()});
    std::fs::write(&root, mixed.to_string()).unwrap();
    assert!(matches!(open(), Err(DemoError::World { .. })));

    // As after a creation that was interrupted.
    std::fs::remove_file(&path).unwrap();
    assert!(matches!(open(), Err(DemoError::Io { .. })));
}

#[tokio::test]
async fn misuse_is_refused() {
    let (dir, world) = world(Language::Python).await;
    // A second world in the same place would mix two sets of repositories.
    let again = DemoWorld::create(&repo_fixtures_dir(), dir.path(), DemoOptions::default()).await;
    assert!(matches!(again, Err(DemoError::Io { .. })), "{again:?}");

    let elsewhere = tempfile::tempdir().unwrap();
    let options = DemoOptions {
        omit_dependencies: vec!["a".into()],
        ..DemoOptions::default()
    };
    let unknown = DemoWorld::create(&repo_fixtures_dir(), elsewhere.path(), options).await;
    assert!(matches!(unknown, Err(DemoError::Unknown { .. })));
    let options = DemoOptions::default();
    let empty = DemoWorld::create(elsewhere.path(), &elsewhere.path().join("w"), options).await;
    assert!(matches!(empty, Err(DemoError::Fixtures(_))));
    // Fixtures in another language than the options say.
    for (language, other) in [
        (Language::Python, Language::Go),
        (Language::Go, Language::Python),
    ] {
        let elsewhere = tempfile::tempdir().unwrap();
        let options = DemoOptions {
            language,
            ..DemoOptions::default()
        };
        let mixed = DemoWorld::create(&other.fixtures_dir(), elsewhere.path(), options).await;
        assert!(mixed.is_err(), "{language:?}");
    }

    assert!(world.key(names::RUNNER).is_ok());
    assert!(world.key("owner-eve").is_err());
    assert!(world.realm("e").is_err());
    assert!(world.delegation("d", "eve").is_err());
}
