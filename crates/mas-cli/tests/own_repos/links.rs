//! The same group in Go with repositories as they are in practice: with a submodule, as all of
//! them have for common scripts, and with symbolic links.

use std::os::unix::fs::symlink;

use crate::go::{founded, serves, set_up, without_go, write};
use crate::group::{code, said, Group, A_MINUTE};

/// Some commit of the repository that the submodule is. Nobody here can get it.
const COMMON: &str = "5716ce1573ce1573ce1573ce1573ce1573ce1573";

/// Gives the three repositories an entry `hack/common` for a submodule, and links.
fn add_links(g: &Group) {
    for realm in ["catalog", "invoice", "shop"] {
        let copy = format!("src/{realm}");
        write(
            &g.path(&format!("{copy}/.gitmodules")),
            "[submodule \"hack/common\"]\n\tpath = hack/common\n\turl = https://git.example/common\n",
        );
        // As after a clone.
        std::fs::create_dir_all(g.path(&format!("{copy}/hack/common"))).unwrap();
        let entry = format!("160000,{COMMON},hack/common");
        g.git(&["-C", &copy, "update-index", "--add", "--cacheinfo", &entry]);
    }
    let link = |target: &str, path: &str| {
        let path = g.path(&format!("src/{path}"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        symlink(target, path).unwrap();
    };
    // Test data that is a link, a directory of them, and a file of the code.
    link(
        "../../contract/price.json",
        "catalog/prices/testdata/contract.json",
    );
    let read = |package: &str, name: &str, file: &str, has: &str| {
        format!(
            "package {package}\n\nimport (\n\t\"os\"\n\t\"strings\"\n\t\"testing\"\n)\n\n\
             func {name}(t *testing.T) {{\n\ttext, err := os.ReadFile(\"{file}\")\n\
             \tif err != nil || !strings.Contains(string(text), \"{has}\") {{\n\
             \t\tt.Fatal(err, string(text))\n\t}}\n}}\n"
        )
    };
    let test = read(
        "prices",
        "TestDescription",
        "testdata/contract.json",
        "cents",
    );
    write(&g.path("src/catalog/prices/description_test.go"), &test);
    link("../shared/data", "invoice/invoice/testdata");
    write(&g.path("src/invoice/shared/data/terms.txt"), "30 days\n");
    let test = read("invoice", "TestTerms", "testdata/terms.txt", "30 days");
    write(&g.path("src/invoice/invoice/terms_test.go"), &test);
    link("../../data/colours", "shop/svc/shop/colours");
    write(&g.path("src/shop/data/colours"), "red\n");
    let test = read("shop", "TestColours", "colours", "red");
    write(&g.path("src/shop/svc/shop/colours_test.go"), &test);
    write(&g.path("src/shop/svc/shop/server_test.go"), &serves("shop"));
    link("/etc/hosts", "shop/hosts");
    for realm in ["catalog", "invoice", "shop"] {
        g.commit_all(realm);
    }
}

#[test]
fn repositories_with_a_submodule_and_links_take_part_from_doctor_to_the_removal() {
    if without_go() {
        return;
    }
    let mut g = founded();
    add_links(&g);
    set_up(&mut g, "GOPROXY = \"off\"");
    let doctor = g.run("runner", &["doctor"]);
    let says = said(&doctor);
    assert_eq!(code(&doctor), 0, "{says}");
    for line in [
        "tests of catalog with price: 3 run, none fails",
        "tests of invoice with price: 2 run, none fails",
        "tests of shop with price: 4 run, none fails",
        "WARNING  links of shop: ",
        "hosts -> /etc/hosts: its target is an absolute path",
    ] {
        assert!(says.contains(line), "{line}: {says}");
    }
    // Every repository of some groups has one, and hardly any test needs it.
    for quiet in [
        "submodules of",
        "links of catalog",
        "links of invoice",
        "work directory",
    ] {
        assert!(!says.contains(quiet), "{quiet}: {says}");
    }

    // The agent sees in its check what the runner will say.
    let checked = g.path("check.log");
    let check = format!(
        "\"$(dirname \"$0\")\"/adapt.sh\n../check/run > '{}' 2>&1",
        checked.display()
    );
    g.agent("adapt-and-check", &check);
    let needs = format!("\n[worker]\ntest_env = {{ SHOP_ASSETS = {checked:?} }}\n");
    g.append("setup/people/ben/agent.toml", &needs);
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
    g.worker_with("ben", &[("adapt", "adapt-and-check")]);
    g.until("the removal is merged", 3 * A_MINUTE, Group::is_finished);
    g.stop_actors();
    let checked = std::fs::read_to_string(checked).unwrap();
    assert!(checked.contains("== all passed"), "{checked}");
    assert_eq!(
        g.json("admin", &["problem", "list", "--all"]),
        serde_json::json!([])
    );
    let rejected = g.json("admin", &["scan", "rejection"]);
    assert_eq!(rejected["tuples"], serde_json::json!([]));

    // The patches have left all of it alone.
    for (realm, link) in [
        ("catalog", "prices/testdata/contract.json"),
        ("invoice", "invoice/testdata"),
        ("shop", "svc/shop/colours"),
        ("shop", "hosts"),
    ] {
        assert_eq!(g.kind_on_main(realm, link), "120000 blob", "{realm} {link}");
        assert_eq!(g.kind_on_main(realm, "hack/common"), "160000 commit");
    }
    let shop = g.file_on_main("shop", "svc/shop/shop.go");
    assert!(shop.contains("p.Amount"), "{shop}");
}

/// Whoever sets up a group hears of what would only turn up when a patch is waiting.
#[test]
fn tests_in_a_submodule_and_tests_that_need_one_are_pointed_out() {
    if without_go() {
        return;
    }
    let mut g = founded();
    add_links(&g);
    let needs = "package invoice\n\nimport (\n\t\"os\"\n\t\"testing\"\n)\n\n\
                 func TestScript(t *testing.T) {\n\
                 \tif _, err := os.Stat(\"../hack/common/build.sh\"); err != nil {\n\t\tt.Error(err)\n\t}\n}\n";
    g.commit("invoice", "invoice/script_test.go", needs);
    let (right, wrong) = ("test_dir = \"svc\"", "test_dir = \"hack/common\"");
    g.replace("space.toml", right, wrong);
    set_up(&mut g, "GOPROXY = \"off\"");
    // Nothing is refused: somebody may add the tests later.
    let applied = g.run("owner-ben", &["apply", "space.toml"]);
    let says = said(&applied);
    assert_eq!(code(&applied), 0, "{says}");
    let line = "hint      realm shop: ";
    assert!(says.contains(line) && says.contains("submodule"), "{says}");
    let hints = g.json("owner-ben", &["apply", "space.toml"])["hints"].clone();
    assert_eq!(hints.as_array().unwrap().len(), 1, "{hints}");

    let doctor = |who: &str| {
        let output = g.run(who, &["doctor", "--harness", "command"]);
        (code(&output), said(&output))
    };
    let (ended, says) = doctor("runner");
    assert_eq!(ended, 1, "{says}");
    for line in [
        "FAILED   realm shop: ",
        "FAILED   tests of invoice with price: 1 fail without any patch: ",
        "WARNING  submodules of invoice: ",
        "hack/common",
    ] {
        assert!(says.contains(line), "{line}: {says}");
    }
    assert!(!says.contains("submodules of catalog"), "{says}");
    assert!(!says.contains("submodules of shop"), "{says}");
    // The same for a kit that is to fail as things are, if that is why.
    write(
        &g.path("kit/prices/script_test.go"),
        &needs.replace("invoice", "prices"),
    );
    let kit = ["kit", "publish", "kit", "--realm", "catalog"];
    let kit = [&kit[..], &["--name", "k", "--role", "new-shape"]].concat();
    let kit = g.json("owner-ann", &kit);
    let warnings = kit["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{kit}");
    let warning = warnings[0].as_str().unwrap();
    assert!(warning.contains("hack/common (a submodule"), "{warning}");
    g.replace("space.toml", wrong, right);
    let hints = g.json("owner-ben", &["apply", "space.toml"])["hints"].clone();
    assert_eq!(hints, serde_json::json!([]));
}
