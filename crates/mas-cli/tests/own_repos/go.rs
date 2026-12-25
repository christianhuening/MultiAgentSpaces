//! The same group with repositories in Go. The provider and one consumer are modules, the
//! module of the other consumer is in a directory of its own.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use mas_go::COMPILES;

use crate::group::{code, own_files, said, Group, A_MINUTE};

/// Whether tests that need Go are to be left out, which has to be asked for. Fails if there is
/// none otherwise.
fn without_go() -> bool {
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

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// All that the manifest says is in the space.
fn group() -> Group {
    let mut g = Group::with(own_files().join("go"));
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    let path = g.path("space.toml");
    let manifest = std::fs::read_to_string(&path).unwrap();
    let manifest = manifest.replace("[[realms]]\n", "[[realms]]\nframework = \"go-test\"\n");
    let shop = "name = \"shop\"\n";
    let manifest = manifest.replace(shop, &format!("{shop}test_dir = \"svc\"\n"));
    // Each takes a second or two.
    let manifest = manifest.replace("min_green_runs = 3", "min_green_runs = 1");
    std::fs::write(path, manifest).unwrap();
    g.ok(&["init", "space.toml", "--out", "setup"]);
    // What the machines of the runner and of ann's agent have.
    let assets = g.path("space.toml");
    let runner = format!(
        "\n[runner]\ngo = {:?}\ngo_env = {{ GOPROXY = \"off\" }}\ntest_env = {{ SHOP_ASSETS = {assets:?} }}\n",
        go_of(&g, "runner")
    );
    g.append("setup/runner/runner.toml", &runner);
    let agent = format!("\n[worker]\ngo = {:?}\n", go_of(&g, "ann"));
    g.append("setup/people/ann/agent.toml", &agent);
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);
    g
}

/// A go command that leaves a file when it is used: `WHOSE/used`.
fn go_of(g: &Group, whose: &str) -> std::path::PathBuf {
    let path = g.path(&format!("{whose}/go"));
    let used = g.path(&format!("{whose}/used"));
    write(
        &path,
        &format!("#!/bin/sh\n: > '{}'\nexec go \"$@\"\n", used.display()),
    );
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
    path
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

    g.publish_kits();
    let done = g.propose(&["--removal-kit", "price-cents-gone"]);
    assert_eq!(code(&done), 0, "{}", said(&done));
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
        let says = format!("{finding}  go: cannot start /nonexistent/go");
        assert_eq!(doctor(who, &[&says]), ends, "{who}");
    }
}
