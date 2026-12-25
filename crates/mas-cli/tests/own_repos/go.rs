//! The same group with repositories in Go. The provider and one consumer are modules, the
//! module of the other consumer is in a directory of its own.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use mas_core::Step;
use mas_go::{COMPILES, TESTS_COMPILE};
use mas_trust::{DsseEnvelope, KeyPair, KitManifest};
use mas_vocab::kinds::TestKit;
use mas_vocab::Kind;

use crate::group::{code, own_files, said, Group, A_MINUTE};

/// Whether tests that need Go are to be left out, which has to be asked for. Fails if there is
/// none otherwise.
pub fn without_go() -> bool {
    if std::env::var_os("MAS_TEST_WITHOUT_GO").is_some() {
        eprintln!("left out: MAS_TEST_WITHOUT_GO is set");
        return true;
    }
    let found = std::process::Command::new("go").arg("version").output();
    assert!(
        found.is_ok_and(|o| o.status.success()),
        "there is no go command. These tests need Go; set MAS_TEST_WITHOUT_GO to leave them out"
    );
    false
}

pub fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// All that the manifest says is in the space.
fn group() -> Group {
    let mut g = founded();
    set_up(&mut g, "GOPROXY = \"off\"");
    g
}

/// There are the repositories and the manifest, and nothing in a space yet.
pub fn founded() -> Group {
    let g = Group::with(own_files().join("go"));
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    let shop = "name = \"shop\"\n";
    for (from, to) in [
        ("[[realms]]\n", "[[realms]]\nframework = \"go-test\"\n"),
        (shop, &format!("{shop}test_dir = \"svc\"\n")),
        // Each takes a second or two.
        ("min_green_runs = 3", "min_green_runs = 1"),
    ] {
        g.replace("space.toml", from, to);
    }
    g
}

/// The rest of [`group`], with what the runner's go command needs for downloads.
pub fn set_up(g: &mut Group, go_env: &str) {
    g.ok(&["init", "space.toml", "--out", "setup"]);
    let hand_out = std::fs::read_to_string(g.path("setup/HANDOUT.txt")).unwrap();
    let ssh = "\n    [url \"ssh://git@HOST/\"] insteadOf = https://HOST/\n";
    assert!(hand_out.contains(ssh), "{hand_out}");
    // What the machines of the runner and of ann's agent have.
    let assets = g.path("space.toml");
    let runner = format!(
        "\n[runner]\ngo = {:?}\ngo_env = {{ {go_env} }}\ntest_env = {{ SHOP_ASSETS = {assets:?} }}\n",
        go_of(g, "runner")
    );
    g.append("setup/runner/runner.toml", &runner);
    let agent = format!("\n[worker]\ngo = {:?}\n", go_of(g, "ann"));
    g.append("setup/people/ann/agent.toml", &agent);
    g.retry_at_once();
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);
}

/// A go command that leaves a file when it is used, `WHOSE/used`, and says that modules are in
/// `WHOSE/modules`.
pub fn go_of(g: &Group, whose: &str) -> std::path::PathBuf {
    let path = g.path(&format!("{whose}/go"));
    let [used, modules] = ["used", "modules"].map(|name| g.path(&format!("{whose}/{name}")));
    let text = format!(
        "#!/bin/sh\n: > '{}'\nexport GOMODCACHE='{}'\nexec go \"$@\"\n",
        used.display(),
        modules.display()
    );
    write(&path, &text);
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
    path
}

/// A test that listens on a socket in its own directory, as those do that start a server. The
/// system takes no path of more than 107 characters.
pub fn serves(package: &str) -> String {
    format!(
        "package {package}\n\nimport (\n\t\"net\"\n\t\"path/filepath\"\n\t\"testing\"\n)\n\n\
         func TestServesOnASocket(t *testing.T) {{\n\
         \tpath := filepath.Join(t.TempDir(), \"server.sock\")\n\
         \tlistener, err := net.Listen(\"unix\", path)\n\
         \tif err != nil {{\n\t\tt.Fatal(len(path), err)\n\t}}\n\tlistener.Close()\n}}\n"
    )
}

#[test]
fn a_change_in_go_from_the_manifest_to_the_finished_removal() {
    if without_go() {
        return;
    }
    let mut g = group();
    let claude = own_files().join("agents/fake-claude.sh");
    for who in g.everybody() {
        let healthy = g.run(&who, &["doctor", "--claude-bin", claude.to_str().unwrap()]);
        let says = said(&healthy);
        assert_eq!(code(&healthy), 0, "{who}: {says}");
        let needs_go = ["runner", "owner-", "agent-"];
        let needs_go = needs_go.iter().any(|start| who.starts_with(start));
        assert_eq!(
            says.contains("ok       go: go1."),
            needs_go,
            "{who}: {says}"
        );
        assert!(!says.contains("python"), "{who}: {says}");
        let untried = "No tests were run with it. What they need besides";
        assert_eq!(says.contains(untried), who.starts_with("agent-"), "{says}");
        for (realm, tests) in [("catalog", 2), ("invoice", 1), ("shop", 2)] {
            let tried = format!("tests of {realm} with price: {tests} run, none fails");
            assert_eq!(says.contains(&tried), who == "runner", "{who}: {says}");
        }
        // No version of the provider can be had here but its checkout.
        let alone = says.contains("WARNING  go.mod of invoice: with the version of the provider");
        assert_eq!(alone, who == "runner", "{who}: {says}");
    }
    for whose in ["runner", "ann"] {
        std::fs::remove_file(g.path(&format!("{whose}/used"))).unwrap();
    }

    // Whoever works for somebody else needs go.mod, too.
    let whom = ["shop", "ann", "--contract", "price"];
    let paths = ["--path", "svc/shop/**"];
    let done = g.run("owner-ben", &[&["delegate"][..], &whom, &paths].concat());
    let says = "ann may not change svc/go.mod, svc/go.sum.";
    assert!(
        code(&done) == 0 && said(&done).contains(says),
        "{}",
        said(&done)
    );
    let done = g.run("owner-ben", &[&["undelegate"][..], &whom].concat());
    assert_eq!(code(&done), 0, "{}", said(&done));

    g.publish_kits();
    let done = g.propose(&["--removal-kit", "price-cents-gone"]);
    let says = "For invoice and shop, the owners best see now that their tests do without that.";
    assert!(
        code(&done) == 0 && said(&done).contains(says),
        "{}",
        said(&done)
    );
    let task = g.json("admin", &["rd", "task"]).to_string();
    for says in [
        "Do not touch any *_test.go file, nor anything in a testdata directory",
        "the build tag mas_old_path_off",
    ] {
        assert!(task.contains(says), "{task}");
    }

    g.start(&[
        "flow",
        "runner",
        "merge-catalog",
        "merge-invoice",
        "merge-shop",
    ]);
    g.worker("ann", &["expand", "adapt", "contract"]);
    g.worker("ben", &["adapt"]);
    g.until("the removal is merged", 3 * A_MINUTE, Group::is_finished);
    g.stop_actors();
    assert_eq!(g.json("admin", &["problem", "list"]), serde_json::json!([]));
    assert!(g.path("runner/used").exists() && g.path("ann/used").exists());
    let price = g.file_on_main("catalog", "prices/price.go");
    assert!(
        price.contains("Amount") && !price.contains("Cents"),
        "{price}"
    );
    let shop = g.file_on_main("shop", "svc/shop/shop.go");
    assert!(shop.contains("p.Amount"), "{shop}");
    g.nothing_has_leaked();
}

#[test]
fn a_kit_in_go_is_tried_before_anybody_relies_on_it() {
    if without_go() {
        return;
    }
    let g = group();
    let publish = |dir: &Path, role: &str, more: &[&str]| {
        let kit = [
            "--json",
            "--profile",
            &g.profile("owner-ann"),
            "kit",
            "publish",
        ];
        let dir = [dir.to_str().unwrap(), "--realm", "catalog", "--role", role];
        g.mas(&[&kit[..], &dir, &["--name", "k"], more].concat())
    };
    let refused = |dir: &Path, role: &str, more: &[&str], says: &[&str]| {
        let output = publish(dir, role, more);
        assert_eq!(code(&output), 1, "{}", said(&output));
        for says in says {
            assert!(said(&output).contains(says), "{says}: {}", said(&output));
        }
    };
    let published = |dir: &Path, role: &str, more: &[&str], warning: Option<&str>| {
        let output = publish(dir, role, more);
        assert_eq!(code(&output), 0, "{}", said(&output));
        let kit: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let warnings = kit["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), warning.iter().count(), "{kit}");
        if let Some(warning) = warning {
            assert!(
                kit["warnings"][0].as_str().unwrap().contains(warning),
                "{kit}"
            );
        }
        kit["rehearsal"].clone()
    };
    let kit = |name: &str| g.given("kits").join(name);
    let (old, new, gone) = (kit("price-old"), kit("price-new"), kit("price-cents-gone"));

    // What has nothing but tests is a kit, and where they are matters.
    let catalog = g.path("src/catalog/prices");
    refused(
        &catalog,
        "new-shape",
        &[],
        &["price.go is no test file", "*_test.go files and"],
    );
    write(&g.path("empty/testdata/price.json"), "{}");
    refused(&g.path("empty"), "new-shape", &[], &["has no *_test.go"]);
    write(
        &g.path("helpers/prices/a_test.go"),
        "package prices\n\nconst a = 1\n",
    );
    refused(
        &g.path("helpers"),
        "new-shape",
        &[],
        &["there are no tests: functions such as"],
    );
    for (wrong, meant) in [(new.join("prices"), &new), (kit(""), &gone)] {
        let meant = format!("Did you mean {}?", meant.display());
        published(&wrong, "new-shape", &[], Some(&meant));
    }

    // What names the new does not compile yet. That is no more than failing for a kit that
    // wants the new, and a mistake in one that describes the old.
    let undefined = "prices/new_test.go:15:53: p.Amount undefined";
    let tried = published(&new, "new-shape", &[], None);
    let messages = tried["does_not_compile"].as_str().unwrap();
    assert!(messages.starts_with(undefined), "{messages}");
    assert_eq!(tried["failed"].as_array().unwrap().len(), 3, "{tried}");
    assert!(tried["tests"]
        .as_array()
        .unwrap()
        .contains(&COMPILES.into()));
    refused(
        &new,
        "old-shape",
        &[],
        &["it is to describe the behaviour that is there", undefined],
    );
    let says_nothing = "says nothing about whether it notices the old behaviour";
    published(&new, "removal", &[], Some(says_nothing));
    let tried = published(&gone, "removal", &[], None);
    assert_eq!(tried["failed"].as_array().unwrap().len(), 1, "{tried}");
    assert_eq!(tried["does_not_compile"], serde_json::Value::Null);
    published(&old, "removal", &[], Some("cannot tell a removal from"));

    // On a checkout that has both, all of them have to compile.
    let both = g.path("both");
    let copied = std::process::Command::new("cp")
        .arg("-r")
        .args([g.path("src/catalog"), both.clone()])
        .status();
    assert!(copied.unwrap().success());
    let now = ["--against", "src/catalog"];
    refused(
        &new,
        "new-shape",
        &now,
        &["a checkout that has the change", undefined],
    );
    refused(
        &new,
        "removal",
        &now,
        &["a checkout that has both behaviours", undefined],
    );
    let expand = std::process::Command::new(g.given("agents/expand.sh"))
        .current_dir(&both)
        .status();
    assert!(expand.unwrap().success());
    let both = ["--against", "both"];
    let tried = published(&new, "new-shape", &both, None);
    assert_eq!(tried["failed"], serde_json::json!([]), "{tried}");
    published(&gone, "removal", &both, None);

    // The runner takes a kit only if it has the same tests with the tag and without.
    let with_tag = |name: &str, body: &str| {
        let text = format!(
            "//go:build mas_old_path_off\n\npackage prices\n\nimport \"testing\"\n\n{body}\n"
        );
        write(&g.path(name).join("prices/off_test.go"), &text);
        let text = "package prices\n\nimport \"testing\"\n\nfunc TestA(t *testing.T) {}\n";
        write(&g.path(name).join("prices/a_test.go"), text);
    };
    with_tag("same", "func helper(t *testing.T) {}");
    published(&g.path("same"), "old-shape", &[], None);
    with_tag("other", "func TestOff(t *testing.T) {}");
    let only = "prices.TestOff exist only with the build tag mas_old_path_off";
    refused(&g.path("other"), "old-shape", &[], &[only]);

    write(&g.path("server/prices/server_test.go"), &serves("prices"));
    published(&g.path("server"), "old-shape", &[], None);

    // What tests need on this machine is in the profile.
    let assets = "package prices\n\nimport (\n\t\"os\"\n\t\"testing\"\n)\n\n\
                  func TestAssets(t *testing.T) {\n\tif os.Getenv(\"ASSETS\") == \"\" {\n\
                  \t\tt.Error(\"no assets\")\n\t}\n}\n";
    write(&g.path("assets/prices/a_test.go"), assets);
    published(&g.path("assets"), "old-shape", &[], Some("does not pass"));
    let setting = "\n[runner]\ntest_env = { ASSETS = \"x\" }\n";
    g.append("setup/people/ann/owner.toml", setting);
    published(&g.path("assets"), "old-shape", &[], None);
}

/// No agent may change tests. Those that name what is to go do not compile without it, whatever
/// the patch does, so their owner changes them by hand once there is something to change them to.
#[test]
fn tests_in_go_that_name_the_old_are_left_to_their_owner() {
    if without_go() {
        return;
    }
    let mut g = group();
    let test_of = |field: &str| {
        format!(
            "package shop\n\nimport (\n\t\"testing\"\n\n\t\"example.com/catalog/prices\"\n)\n\n\
             func TestPrice(t *testing.T) {{\n\tif p := (prices.Price{{{field}}}); p.SKU != \"\" {{\n\
             \t\tt.Error(p)\n\t}}\n}}\n"
        )
    };
    g.commit("shop", "svc/shop/price_test.go", &test_of("Cents: 3"));
    g.publish_kits();
    let done = g.propose(&["--removal-kit", "price-cents-gone"]);
    assert_eq!(code(&done), 0, "{}", said(&done));
    g.start(&[
        "flow",
        "runner",
        "merge-catalog",
        "merge-invoice",
        "merge-shop",
    ]);
    g.worker("ann", &["expand", "adapt", "contract"]);
    g.worker("ben", &["adapt"]);
    let open = |g: &Group| g.json("owner-ben", &["problem", "list"]);
    g.until("the tests of shop are a problem", 2 * A_MINUTE, |g| {
        open(g) != serde_json::json!([])
    });
    let problem = open(&g)[0].clone();
    let key = problem["key"].as_str().unwrap();
    assert!(
        key.starts_with("price/tests-use-what-is-gone:shop/"),
        "{key}"
    );
    assert_eq!(problem["author"], "merge-shop");
    let text = problem["text"].as_str().unwrap();
    let commit = g.head_of("catalog");
    for says in [
        "shop/price_test.go:10:24: unknown field Cents in struct literal",
        &format!("in go.mod to commit {commit} (go get MODULE@{commit})"),
        "The owner, \"ben\", does it by hand, on branch main",
        "Then close this problem: what is left is adapted by the next patch",
    ] {
        assert!(text.contains(says), "{says}: {text}");
    }
    let test = test_of("Amount: \"0.03\"");
    g.commit("shop", "svc/shop/price_test.go", &test);
    g.ok(&[
        "--profile",
        &g.profile("owner-ben"),
        "problem",
        "close",
        key,
    ]);
    g.until("the removal is merged", 3 * A_MINUTE, Group::is_finished);
    g.stop_actors();
    assert_eq!(open(&g), serde_json::json!([]));
    // It has cost nobody a round.
    let found = g.json("admin", &["scan", "obligation", "realm=shop"]);
    let fields = &found["tuples"][0]["tuple"]["fields"];
    assert_eq!(
        (&fields["state"], &fields["round"]),
        (&"proven".into(), &1.into())
    );
}

/// Whatever a runner has to say of tests in Go besides, a kit that was published before does not
/// declare. No run with it would count, and the change could never be finished.
#[test]
fn a_kit_of_an_older_version_is_found_out_before_a_change_pins_it() {
    if without_go() {
        return;
    }
    let g = group();
    g.publish_kits();
    let key = KeyPair::load(g.path("setup/people/ann/owner.json")).unwrap();
    // As they were published before, under the same names.
    let publish_older = |name: &str| {
        let kit = &g.json("admin", &["scan", "test-kit", &format!("name={name}")])["tuples"][0];
        let kit = &kit["tuple"]["payload"];
        let envelope: DsseEnvelope = serde_json::from_value(kit["envelope"].clone()).unwrap();
        let statement: serde_json::Value =
            serde_json::from_slice(&envelope.payload_bytes().unwrap()).unwrap();
        let predicate = statement["predicate"].clone();
        let mut manifest: KitManifest = serde_json::from_value(predicate).unwrap();
        manifest.declared_tests.retain(|test| test != TESTS_COMPILE);
        let archive = serde_json::from_value(kit["archive"].clone()).unwrap();
        let older = TestKit::sign(&manifest, "catalog", "ann", archive, &key).unwrap();
        g.step(
            "owner-ann",
            &Step::new().out(older.to_tuple("dev").unwrap()),
        );
        older.digest.to_string()
    };
    let refused = |output: std::process::Output, kit: &str, digest: &str| {
        let says = said(&output);
        assert_eq!(code(&output), 1, "{says}");
        for part in [
            format!(
                "test kit {kit} (sha256:{}",
                &digest["sha256:".len()..][..12]
            ),
            "was published with an older version of mas".into(),
            "\"go vet ./...\"".into(),
            "Publish the kit again with mas kit publish".into(),
        ] {
            assert!(says.contains(&part), "{part}: {says}");
        }
        let changes = g.json("admin", &["scan", "change"]);
        assert_eq!(changes["tuples"], serde_json::json!([]));
    };
    // One for the removal would only be missed at the very end.
    let removal = ["--removal-kit", "price-cents-gone"];
    let draft = [&removal[..], &["--draft", "draft.json"]].concat();
    let done = g.propose(&draft);
    assert_eq!(code(&done), 0, "{}", said(&done));
    let digest = publish_older("price-cents-gone");
    refused(g.propose(&removal), "price-cents-gone", &digest);
    // Somebody writes it into the draft.
    let draft = std::fs::read_to_string(g.path("draft.json")).unwrap();
    let expand = publish_older("price-new");
    let known = g.json("admin", &["scan", "test-kit", "name=price-new"]);
    let known = known["tuples"][0]["tuple"]["fields"]["digest"].as_str();
    let edited = draft.replace(known.unwrap(), &expand);
    assert_ne!(edited, draft);
    write(&g.path("draft.json"), &edited);
    refused(
        g.run("owner-ann", &["propose", "draft.json"]),
        "price-new",
        &expand,
    );
    // It is as easy as it says.
    write(&g.path("draft.json"), &draft);
    let done = g.run("owner-ann", &["propose", "draft.json"]);
    assert_eq!(code(&done), 0, "{}", said(&done));
}

/// A test that has time to pass with the runner has it with the agent, too, if both say so.
#[test]
fn the_check_of_the_agent_has_the_time_that_its_profile_says() {
    if without_go() {
        return;
    }
    let mut g = group();
    let log = g.path("check.log");
    let slow = "package prices\n\nimport (\n\t\"testing\"\n\t\"time\"\n)\n\n\
                func TestSlow(t *testing.T) { time.Sleep(time.Hour) }";
    let check = format!(
        "cat > prices/slow_test.go <<'GO'\n{slow}\nGO\n../check/run > '{0}.new' 2>&1 || true\n\
         mv '{0}.new' '{0}'\nexit 1",
        log.display()
    );
    g.agent("slow", &check);
    g.append("setup/people/ann/agent.toml", "run_timeout = \"5s\"\n");
    g.publish_kits();
    let done = g.propose(&["--removal-kit", "price-cents-gone"]);
    assert_eq!(code(&done), 0, "{}", said(&done));
    g.start(&["flow"]);
    g.worker_with("ann", &[("expand", "slow")]);
    g.until("the check is through", A_MINUTE, |_| log.exists());
    g.stop_actors();
    let log = std::fs::read_to_string(log).unwrap();
    for says in ["The limit of 5 s", "run_timeout in the table [worker]"] {
        assert!(log.contains(says), "{log}");
    }
}

/// A change pins its kits. One that can never pass would block the contract for good.
#[test]
fn a_kit_in_go_that_could_never_pass_is_refused() {
    if without_go() {
        return;
    }
    let g = group();
    let publish = |dir: &str, role: &str, more: &[&str]| {
        let kit = ["kit", "publish", dir, "--realm", "catalog", "--name", "k"];
        g.run("owner-ann", &[&kit[..], &["--role", role], more].concat())
    };
    let refused = |dir: &str, more: &[&str], says: &[&str]| {
        let output = publish(dir, "new-shape", more);
        assert_eq!(code(&output), 1, "{}", said(&output));
        for says in says {
            assert!(said(&output).contains(says), "{says}: {}", said(&output));
        }
    };
    let test_of = |package: &str| {
        format!(
            "package prices_test\n\nimport (\n\t\"testing\"\n\n\t\"{package}\"\n)\n\n\
             func TestNew(t *testing.T) {{ t.Log(prices.New()) }}\n"
        )
    };

    // An import that is not quite right, hidden behind one that the change will bring.
    let later = test_of("example.com/catalog/later/prices");
    write(&g.path("typo/prices/a_test.go"), &later);
    let typo = test_of("example.com/katalog/prices");
    write(&g.path("typo/prices/b_test.go"), &typo);
    write(
        &g.path("typo/prices/c_test.go"),
        "package prices_test\n\nfunc {\n",
    );
    refused(
        "typo",
        &[],
        &[
            "no change of the code of the provider can make this compile",
            "prices/b_test.go:6:2: example.com/katalog/prices is in no module that go.mod requires",
            "prices/c_test.go:3:6: expected",
        ],
    );
    std::fs::remove_file(g.path("typo/prices/b_test.go")).unwrap();
    std::fs::remove_file(g.path("typo/prices/c_test.go")).unwrap();
    // Named after the module, not after the directory it is put in.
    write(
        &g.path("other/prices/a_test.go"),
        &serves("catalog").replace("OnASocket", "All"),
    );
    refused(
        "other",
        &[],
        &[
            "no change of the code of the provider can make this compile",
            "found packages catalog (a_test.go) and prices (price.go) in prices\n",
            "the same line package",
        ],
    );
    let output = publish("typo", "new-shape", &[]);
    assert_eq!(code(&output), 0, "{}", said(&output));
    for says in [
        "tests: 1; failed on the provider as it is now: 1",
        "example.com/catalog/later/prices",
        "if nothing is missing but what the change is to add. Make sure of that: a change pins",
    ] {
        assert!(said(&output).contains(says), "{says}: {}", said(&output));
    }

    // Tests that nobody would run, beside others.
    let good = "package prices\n\nimport \"testing\"\n\nfunc TestA(t *testing.T) {}\n";
    write(&g.path("some/prices/a_test.go"), good);
    let tagged = format!("//go:build e2e\n\n{}", good.replace("TestA", "TestB"));
    write(&g.path("some/prices/b_test.go"), &tagged);
    refused(
        "some",
        &[],
        &[
            "build constraints leave out prices/b_test.go, so nobody would ever run",
            "build_tags",
        ],
    );
    std::fs::remove_file(g.path("some/prices/b_test.go")).unwrap();
    std::fs::rename(g.path("src/catalog"), g.path("nested")).unwrap();
    write(
        &g.path("nested/api/go.mod"),
        "module example.com/catalog/api\n\ngo 1.24\n",
    );
    write(
        &g.path("some/api/v1/uses_test.go"),
        &good.replace("prices", "v1"),
    );
    refused(
        "some",
        &["--against", "nested"],
        &[
            "api/v1/uses_test.go would be in another module of the provider, that of api/go.mod",
            "such as in some/conformance/",
        ],
    );
    std::fs::remove_dir_all(g.path("some/api")).unwrap();

    // What a kit fails for is shown. The runner gets it without the right to execute a file.
    let runs = "package prices\n\nimport (\n\t\"os/exec\"\n\t\"testing\"\n)\n\n\
                func TestTool(t *testing.T) {\n\
                \tif err := exec.Command(\"testdata/tool.sh\").Run(); err != nil {\n\
                \t\tt.Fatal(err)\n\t}\n}\n";
    write(&g.path("some/prices/tool_test.go"), runs);
    let tool = g.path("some/prices/testdata/tool.sh");
    write(&tool, "#!/bin/sh\n");
    std::fs::set_permissions(&tool, PermissionsExt::from_mode(0o755)).unwrap();
    let output = publish("some", "removal", &[]);
    assert_eq!(code(&output), 0, "{}", said(&output));
    for says in [
        "tests: 2; failed on the provider as it is now: 1",
        "example.com/catalog/prices.TestTool failed:\n  ",
        "tool_test.go:10: fork/exec testdata/tool.sh: permission denied",
        "if the old behaviour is what it objects to. Make sure of that",
    ] {
        assert!(said(&output).contains(says), "{says}: {}", said(&output));
    }
}

/// Tests can pass and still show less than one thinks, or fail for a reason that is not theirs.
#[test]
fn doctor_says_what_tests_in_go_do_not_show_and_why_they_fail() {
    if without_go() {
        return;
    }
    let g = group();
    let doctor = |says: &[&str], silent: &[&str]| {
        let output = g.run("runner", &["doctor"]);
        for says in says {
            assert!(said(&output).contains(says), "{says}: {}", said(&output));
        }
        for silent in silent {
            assert!(
                !said(&output).contains(silent),
                "{silent}: {}",
                said(&output)
            );
        }
        code(&output)
    };
    // A copy of the types, as many controllers have it.
    g.commit(
        "invoice",
        "go.mod",
        "module example.com/invoice\n\ngo 1.24\n",
    );
    let invoice = g.file_on_main("invoice", "invoice/invoice.go");
    let invoice = invoice.replace("example.com/catalog/prices", "example.com/invoice/prices");
    g.commit("invoice", "invoice/invoice.go", &invoice);
    for file in ["price.go", "prices.go"] {
        let text = g.file_on_main("catalog", &format!("prices/{file}"));
        g.commit("invoice", &format!("prices/{file}"), &text);
    }
    // Tests of something else, and one that nobody runs.
    g.commit("shop", "svc/shop/shop_test.go", "package shop\n");
    let other = "package text\n\nimport \"testing\"\n\nfunc TestText(t *testing.T) {}\n";
    g.commit("shop", "svc/text/text_test.go", other);
    let tagged = format!("//go:build e2e\n\n{}", other.replace("text", "shop"));
    g.commit("shop", "svc/shop/e2e_test.go", &tagged);
    let ended = doctor(
        &[
            "WARNING  go.mod of invoice: it requires no module of catalog",
            "start the provider from that directory",
            "WARNING  tests of shop: no package with tests uses catalog",
            "WARNING  files of shop: build constraints leave out shop/e2e_test.go.",
        ],
        &[
            "tests of invoice: no package",
            "files of invoice",
            "go.mod of catalog",
        ],
    );
    assert_eq!(ended, 0);

    // What the first failing test has printed, and what is to be set.
    let envtest = "package prices\n\nimport (\n\t\"fmt\"\n\t\"os\"\n\t\"testing\"\n)\n\n\
                   func TestMain(m *testing.M) {\n\tif os.Getenv(\"KUBEBUILDER_ASSETS\") == \"\" {\n\
                   \t\tfmt.Println(\"unable to start control plane itself\")\n\t\tos.Exit(1)\n\
                   \t}\n\tm.Run()\n}\n\nfunc TestReconcile(t *testing.T) {}\n";
    g.commit("catalog", "prices/env_test.go", envtest);
    // Something that vet objects to in a package without tests, and a missing requirement.
    let vetted = "package plain\n\nimport \"fmt\"\n\nfunc F() { fmt.Printf(\"%d\", \"x\") }\n";
    g.commit("shop", "svc/plain/plain.go", vetted);
    let missing = "package invoice\n\nimport _ \"example.com/nowhere/y\"\n";
    g.commit("invoice", "invoice/more.go", missing);
    let ended = doctor(
        &[
            "FAILED   tests of catalog with price: 3 fail without any patch: ",
            "         | unable to start control plane itself\n",
            "KUBEBUILDER_ASSETS in test_env",
            "test_path is their PATH",
            "go = { skip_packages = [",
            "FAILED   tests of shop with price: its tests do not compile, or go vet objects, \
             without any patch: plain/plain.go:5:24: fmt.Printf format %d",
            "FAILED   tests of invoice with price: it does not compile without any patch",
            "no required module provides package example.com/nowhere/y. Perhaps \"go mod tidy\"",
        ],
        &["GOPROXY", "0 of "],
    );
    assert_eq!(ended, 1);

    // The realm's settings reach the tests here as well.
    let runner = "setup/runner/runner.toml";
    let profile = std::fs::read_to_string(g.path(runner)).unwrap();
    let profile = profile.replace("test_env = {", "test_env = { KUBEBUILDER_ASSETS = \"x\",");
    std::fs::write(g.path(runner), profile).unwrap();
    let manifest = std::fs::read_to_string(g.path("space.toml")).unwrap();
    let shop = "test_dir = \"svc\"\n";
    let left_out = "go = { build_tags = [\"e2e\"], skip_packages = [\"./text/...\"] }\n";
    let manifest = manifest.replace(shop, &format!("{shop}{left_out}"));
    std::fs::write(g.path("space.toml"), manifest).unwrap();
    g.commit("shop", "svc/plain/plain.go", "package plain\n");
    let applied = g.ok(&["apply", "space.toml", "--dir", "setup"]);
    assert!(applied.contains("go.build_tags"), "{applied}");
    doctor(
        &[
            "ok       tests of catalog with price: 3 run, none fails",
            "ok       tests of shop with price: 1 run, none fails",
        ],
        &["files of shop"],
    );
}

/// What is outside of the module that is tested, and messages that are about go.mod itself.
#[test]
fn doctor_looks_beyond_the_module_and_at_what_go_says_of_go_mod() {
    if without_go() {
        return;
    }
    let mut g = founded();
    let test = |package: &str| {
        format!("package {package}\n\nimport \"testing\"\n\nfunc TestIt(t *testing.T) {{}}\n")
    };
    for module in ["api", "tools"] {
        let at = format!("src/catalog/{module}");
        let go_mod = format!("module example.com/catalog/{module}\n\ngo 1.24\n");
        write(&g.path(&format!("{at}/go.mod")), &go_mod);
        write(&g.path(&format!("{at}/it_test.go")), &test(module));
    }
    g.commit_all("catalog");
    // One of the two has a realm of its own.
    let api = format!(
        "[[realms]]\nframework = \"go-test\"\nname = \"api\"\nowner = \"ann\"\nrepo = {:?}\n\
         test_dir = \"api\"\nconsumes = [\"price\"]\n[contracts.price]\n",
        g.path("git/catalog.git")
    );
    g.replace("space.toml", "[contracts.price]\n", &api);
    // What only works with go.work, which no one else has who uses the module.
    let lib = "src/invoice/lib";
    write(
        &g.path(&format!("{lib}/go.mod")),
        "module example.com/lib\n\ngo 1.24\n",
    );
    write(&g.path(&format!("{lib}/lib.go")), "package lib\n");
    write(
        &g.path("src/invoice/go.work"),
        "go 1.24\n\nuse .\nuse ./lib\n",
    );
    let uses = "package invoice\n\nimport _ \"example.com/lib\"\n";
    g.commit("invoice", "invoice/lib.go", uses);
    // Nobody knows what this requires.
    let typo = g
        .file_on_main("shop", "svc/go.mod")
        .replace("require ", "requires ");
    g.commit("shop", "svc/go.mod", &typo);
    set_up(&mut g, "GOPROXY = \"off\"");
    g.env.insert("GOFLAGS".into(), "-tags=e2e".into());
    let doctor = g.run("runner", &["doctor"]);
    let says = said(&doctor);
    assert_eq!(code(&doctor), 1, "{says}");
    for line in [
        "WARNING  other modules of catalog: there are tests in tools, with a go.mod of its own",
        "need a realm of their own in the manifest, whose test_dir is that directory",
        "ok       tests of api with price: 1 run",
        "ok       settings of Go: GOFLAGS (-tags=e2e) is not used.",
        "FAILED   tests of invoice with price: it does not compile without any patch",
        "go.work is not used here, as others who use this module have none. go.mod needs a line \
         \"replace example.com/lib => ./lib\"",
        "FAILED   tests of shop with price: it cannot be built without any patch: go.mod:5: \
         unknown directive: requires",
    ] {
        assert!(says.contains(line), "{line}: {says}");
    }
    for wrong in [
        "other modules of api",
        "other modules of shop",
        "go mod tidy",
        "go.mod of shop",
        "tests of shop: no package",
        "could not be downloaded",
    ] {
        assert!(!says.contains(wrong), "{wrong}: {says}");
    }
    assert_eq!(says.matches("settings of Go").count(), 1, "{says}");
    assert_eq!(says.matches("other modules of").count(), 1, "{says}");

    // Whoever has required it gets nowhere with access to a host, as nobody publishes it.
    let go_mod = g.file_on_main("invoice", "go.mod");
    let required = format!("{go_mod}\nrequire example.com/lib v0.0.1\n");
    g.commit("invoice", "go.mod", &required);
    let says = said(&g.run("runner", &["doctor"]));
    let line = "FAILED   tests of invoice with price: a module could not be downloaded: ";
    let found = says.lines().find(|l| l.starts_with(line));
    let found = found.unwrap_or_else(|| panic!("{says}"));
    let at = |text: &str| {
        found
            .find(text)
            .unwrap_or_else(|| panic!("{text}: {found}"))
    };
    let hint = "go.mod needs a line \"replace example.com/lib => ./lib\". ";
    assert!(at(hint) < at("GOPRIVATE"), "{found}");

    // Tests that listen on sockets would fail wherever they are run, and nobody would know why.
    let long = g.path("somewhere-below-a-path-that-is-long");
    for (who, table) in [("owner-ann", "runner"), ("agent-ann", "worker")] {
        let doctor = || said(&g.run(who, &["doctor", "--harness", "command"]));
        let silent = "WARNING  work directory: ";
        assert!(!doctor().contains(silent), "{}", doctor());
        let profile = g.profile(who);
        let text = std::fs::read_to_string(g.path(&profile)).unwrap();
        let begin = match text.contains(&format!("\n[{table}]\n")) {
            true => String::new(),
            false => format!("[{table}]\n"),
        };
        g.append(&profile, &format!("{begin}work_dir = {long:?}\n"));
        let line = format!("{silent}{} is a long path", long.display());
        let says = doctor();
        assert!(says.contains(&line), "{says}");
        let table = format!("work_dir in the table [{table}] of the profile");
        assert!(says.contains(&table), "{says}");
    }
}

#[test]
fn what_keeps_tests_in_go_from_running_is_found_out_before() {
    if without_go() {
        return;
    }
    let g = group();
    let doctor = |who: &str, says: &[&str]| {
        let output = g.run(who, &["doctor", "--harness", "command"]);
        for says in says {
            assert!(said(&output).contains(says), "{says}: {}", said(&output));
        }
        code(&output)
    };
    let at_first = |realm: &str, file: &str| g.file_on_main(realm, file);

    // A private module that this machine has no access to.
    let go_mod = at_first("invoice", "go.mod");
    let money = "example.com/money v1.0.0";
    g.commit("invoice", "go.mod", &format!("{go_mod}\nrequire {money}\n"));
    let sum = "h1:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
    let go_sum = format!("{money} {sum}\n{money}/go.mod {sum}\n");
    g.commit("invoice", "go.sum", &go_sum);
    let uses = "package invoice\n\nimport _ \"example.com/money\"\n";
    g.commit("invoice", "invoice/money.go", uses);
    // Code that does not compile, whether anybody changes it or not.
    g.commit(
        "catalog",
        "prices/more.go",
        "package prices\n\nvar more = less\n",
    );
    // The module has moved.
    std::fs::rename(g.path("src/shop/svc"), g.path("src/shop/cart")).unwrap();
    g.commit_all("shop");
    let broken = "it does not compile without any patch, so 2 of 2 tests cannot run or fail: \
                  prices/more.go:3:12: undefined: less";
    let ended = doctor(
        "runner",
        &[
            &format!("FAILED   tests of catalog with price: {broken}"),
            "FAILED   tests of invoice with price: a module could not be downloaded: \
             invoice/money.go:3:8: ",
            "GOPRIVATE, from the environment or from go_env in the table [runner]",
            "~/.gitconfig has to have [url \"ssh://git@HOST/\"] insteadOf = https://HOST/ too",
            "FAILED   realm shop: ",
            "there is none in svc, but in cart at the head of main",
        ],
    );
    assert_eq!(ended, 1);

    // Mended, but a consumer without tests.
    g.commit("catalog", "prices/more.go", "package prices\n");
    g.commit("invoice", "invoice/money.go", "package invoice\n");
    g.commit("invoice", "invoice/invoice_test.go", "package invoice\n");
    std::fs::rename(g.path("src/shop/cart"), g.path("src/shop/svc")).unwrap();
    g.commit_all("shop");
    let untested = "WARNING  tests of invoice with price: it compiles, but there are no tests";
    assert_eq!(doctor("runner", &[untested]), 0);

    // Go that this machine cannot have at hand, as no other version is downloaded.
    let go_mod = at_first("invoice", "go.mod");
    g.commit("invoice", "go.mod", &go_mod.replace("go 1.24", "go 1.999"));
    let newer = |realm: &str, whose: &str| {
        format!(
            "FAILED   tests of {realm} with price: they cannot be run here: {whose}go.mod asks for \
             Go 1.999, but this machine has Go"
        )
    };
    let install = "Install Go 1.999 or newer";
    assert_eq!(doctor("runner", &[&newer("invoice", ""), install]), 1);
    g.commit("invoice", "go.mod", &go_mod);
    let provider = at_first("catalog", "go.mod");
    let asks = provider.replace("go 1.24", "go 1.999");
    g.commit("catalog", "go.mod", &asks);
    let (of_provider, of_consumer) = (newer("catalog", ""), newer("shop", "the provider's "));
    let output = said(&g.run("runner", &["doctor"]));
    for says in [&*of_provider, &of_consumer, install] {
        assert!(output.contains(says), "{says}: {output}");
    }
    assert!(!output.contains("GOPRIVATE"), "{output}");
    g.commit("catalog", "go.mod", &provider);
    // Somebody has forgotten to say that a repository is in Go.
    let manifest = std::fs::read_to_string(g.path("space.toml")).unwrap();
    let invoice = "name = \"invoice\"\n";
    let (before, after) = manifest.split_once(invoice).unwrap();
    let before = before.strip_suffix("framework = \"go-test\"\n").unwrap();
    std::fs::write(g.path("python.toml"), format!("{before}{invoice}{after}")).unwrap();
    g.ok(&["apply", "python.toml", "--dir", "setup"]);
    let meant = "there is no test directory tests at the head of main. But there is go.mod. For \
                 tests in Go, the manifest has to have framework = \"go-test\" for this realm";
    assert_eq!(doctor("runner", &[meant]), 1);
    g.ok(&["apply", "space.toml", "--dir", "setup"]);

    // Machines without Go.
    for (who, table, finding, ends) in [
        ("runner", "runner", "FAILED ", 1),
        ("agent-ann", "worker", "FAILED ", 1),
        ("owner-ann", "runner", "WARNING", 0),
    ] {
        let profile = g.profile(who);
        let text = std::fs::read_to_string(g.path(&profile)).unwrap();
        let text = text.split(&format!("[{table}]")).next().unwrap();
        std::fs::write(g.path(&profile), text).unwrap();
        g.append(&profile, &format!("[{table}]\ngo = \"/nonexistent/go\"\n"));
        let says = format!("{finding}  go: there is no program /nonexistent/go here");
        assert_eq!(doctor(who, &[&says, "go = \"/path/to/go\""]), ends, "{who}");
    }
}
