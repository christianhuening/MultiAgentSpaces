//! What keeps a change from going on without an agent being able to do anything about it. Each
//! time somebody has to be told, no round may be used up, and what the text says has to help.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

use crate::go::{founded, set_up, without_go, write};
use crate::group::{code, said, Group, A_MINUTE};

const ALL_ACTORS: [&str; 5] = [
    "flow",
    "runner",
    "merge-catalog",
    "merge-invoice",
    "merge-shop",
];

/// Whether an open problem begins with `price/` and this.
fn problem(g: &Group, slug: &str) -> Option<Value> {
    let open = g.json("admin", &["problem", "list"]);
    let is_meant = |p: &&Value| {
        let key = p["key"].as_str().unwrap_or_default();
        key.starts_with(&format!("price/{slug}"))
    };
    open.as_array().unwrap().iter().find(is_meant).cloned()
}

fn is_told(g: &Group, slug: &str) -> bool {
    problem(g, slug).is_some()
}

/// State and round of what a consumer has to do.
fn obligation(g: &Group, realm: &str) -> Option<(Value, Value)> {
    let found = g.json("admin", &["scan", "obligation", &format!("realm={realm}")]);
    let fields = found["tuples"].get(0)?["tuple"]["fields"].clone();
    Some((fields["state"].clone(), fields["round"].clone()))
}

fn is_merged(g: &Group, realm: &str, role: &str) -> bool {
    let of = [format!("realm={realm}"), format!("role={role}")];
    let found = g.json("admin", &["scan", "merge-record", &of[0], &of[1]]);
    found["tuples"] != json!([])
}

/// The reasons and texts of all patches that were turned down for a realm.
fn rejections(g: &Group, realm: &str) -> Vec<(String, String)> {
    let found = g.json("admin", &["scan", "rejection", &format!("realm={realm}")]);
    let found = found["tuples"].as_array().unwrap().iter();
    let found = found.map(|r| {
        let reason = r["tuple"]["fields"]["reason"].as_str().unwrap();
        (reason.to_owned(), r["tuple"]["payload"].to_string())
    });
    found.collect()
}

fn propose(g: &Group) {
    g.publish_kits();
    let done = g.propose(&["--removal-kit", "price-cents-gone"]);
    assert_eq!(code(&done), 0, "{}", said(&done));
}

fn assert_has(text: &str, all: &[&str]) {
    for says in all {
        assert!(text.contains(says), "{says}: {text}");
    }
}

/// The owner of the shop takes it out of the consumers, as problems say.
fn withdraw(g: &Group) -> String {
    let manifest = std::fs::read_to_string(g.path("space.toml")).unwrap();
    let (before, shop) = manifest.split_once("name = \"shop\"").unwrap();
    let shop = shop.replacen("consumes = [\"price\"]\n", "", 1);
    let without = format!("{before}name = \"shop\"{shop}");
    assert_ne!(without, manifest);
    write(&g.path("space.toml"), &without);
    let done = g.run("owner-ben", &["apply", "space.toml", "--withdraw"]);
    let says = said(&done);
    assert_eq!(code(&done), 0, "{says}");
    assert!(says.contains("shop depends on price: withdrawn"), "{says}");
    write(&g.path("space.toml"), &manifest);
    says
}

/// Between two rounds the owner says that some tests are not to be run. What was run before with
/// them says nothing about the patches to come.
#[test]
fn tests_left_out_while_a_change_is_under_way_cost_no_patch() {
    if without_go() {
        return;
    }
    let mut g = founded();
    // Needs something that no runner has, and nobody has noticed.
    let slow = "package e2e\n\nimport \"testing\"\n\nfunc TestCluster(t *testing.T) {}\n";
    g.commit("shop", "svc/e2e/e2e_test.go", slow);
    set_up(&mut g, "GOPROXY = \"off\"");
    let [first, go_on] = ["first", "go-on"].map(|name| g.path(name));
    let agent = format!(
        "if [ ! -e '{0}' ]; then\n    : > '{0}'\n    \
         sed -i 's/p.Cents > most/p.Cents >= most/' svc/shop/shop.go\n    exit 0\nfi\n\
         while [ ! -e '{1}' ]; do sleep 0.1; done\n\"$(dirname \"$0\")\"/adapt.sh",
        first.display(),
        go_on.display()
    );
    g.agent("second-time-right", &agent);
    propose(&g);
    g.start(&ALL_ACTORS);
    g.worker("ann", &["expand", "adapt", "contract"]);
    g.worker_with("ben", &[("adapt", "second-time-right")]);
    g.until("the first patch is rejected", 2 * A_MINUTE, |g| {
        !rejections(g, "shop").is_empty()
    });
    // The agent has to mend what it is told, in the compiler's words.
    let told = &rejections(&g, "shop")[0];
    assert_eq!(told.0, "policy-unsatisfied", "{told:?}");
    assert_has(&told.1, &["shop/shop.go:10:32: p.Cents undefined"]);
    let (some, dir) = (
        "test_dir = \"svc\"\n",
        "go = { skip_packages = [\"./e2e/...\"] }\n",
    );
    g.replace("space.toml", some, &format!("{some}{dir}"));
    g.json("owner-ben", &["apply", "space.toml"]);
    write(&go_on, "");
    g.until("the removal is merged", 3 * A_MINUTE, Group::is_finished);
    g.stop_actors();
    assert_eq!(obligation(&g, "shop"), Some((json!("proven"), json!(2))));
    assert_eq!(rejections(&g, "shop").len(), 1);
    let all = g.json("admin", &["problem", "list", "--all"]);
    assert_eq!(all, json!([]));
}

/// Module proxies in directories: that of the runner, and that of who writes patches, who may know
/// more.
struct Modules<'a> {
    g: &'a Group,
}

impl Modules<'_> {
    fn proxy(&self, whose: &str) -> PathBuf {
        self.g.path(&format!("{whose}/proxy"))
    }

    fn publish(&self, whose: &str, version: &str, module: &str, source: &Path) {
        let versions = self.proxy(whose).join(module).join("@v");
        std::fs::create_dir_all(&versions).unwrap();
        let info = json!({ "Version": version, "Time": "2024-01-01T00:00:00Z" });
        write(&versions.join(format!("{version}.info")), &info.to_string());
        let list = versions.join("list");
        let known = std::fs::read_to_string(&list).unwrap_or_default();
        let go_mod = versions.join(format!("{version}.mod"));
        std::fs::copy(source.join("go.mod"), go_mod).unwrap();
        let zip = "import os, sys, zipfile
source, target, prefix = sys.argv[1:]
with zipfile.ZipFile(target, 'w') as z:
    for at, dirs, names in os.walk(source):
        dirs[:] = sorted(d for d in dirs if d != '.git')
        for name in sorted(names):
            path = os.path.join(at, name)
            z.write(path, prefix + '/' + os.path.relpath(path, source))
";
        let done = Command::new("python3")
            .args(["-I", "-c", zip])
            .arg(source)
            .arg(versions.join(format!("{version}.zip")))
            .arg(format!("{module}@{version}"))
            .status();
        assert!(done.unwrap().success());
        // Last, so that nobody takes a version that is not there as a whole.
        write(&list, &format!("{known}{version}\n"));
    }

    /// Settings for whoever writes patches.
    fn agent_env(&self) -> String {
        format!(
            "export GOPROXY='file://{}' GOSUMDB=off GOFLAGS=-modcacherw GOMODCACHE='{}'",
            self.proxy("writers").display(),
            self.g.path("writers/modules").display()
        )
    }
}

/// Somebody names a version that the runner has never heard of, and somebody else a module that
/// it may not see. Neither is known to be wrong at once.
#[test]
fn modules_that_the_runner_cannot_get_are_told_from_patches_that_are_wrong() {
    if without_go() {
        return;
    }
    let mut g = founded();
    let modules = Modules { g: &g };
    let (catalog, extra) = ("example.com/catalog", "example.com/extra");
    let expanded = g.path("expanded");
    let copied = Command::new("cp")
        .arg("-r")
        .args([g.path("src/catalog"), expanded.clone()])
        .status();
    assert!(copied.unwrap().success());
    let expand = Command::new(g.given("agents/expand.sh"))
        .current_dir(&expanded)
        .status();
    assert!(expand.unwrap().success());
    let library = g.path("extra-source");
    write(
        &library.join("go.mod"),
        "module example.com/extra\n\ngo 1.24\n",
    );
    write(
        &library.join("extra.go"),
        "// Package extra is private.\npackage extra\n\n// Name is a name.\nconst Name = \"shop\"\n",
    );
    for whose in ["runner", "writers"] {
        modules.publish(whose, "v1.0.0", catalog, &g.path("src/catalog"));
        modules.publish(whose, "v1.1.0", catalog, &expanded);
    }
    modules.publish("writers", "v1.9.9", catalog, &expanded);
    modules.publish("writers", "v1.0.0", extra, &library);
    let env = modules.agent_env();
    for (realm, dir) in [("invoice", "."), ("shop", "svc")] {
        let tidy = Command::new("sh")
            .args(["-c", &format!("{env}; go mod tidy")])
            .current_dir(g.path(&format!("src/{realm}")).join(dir))
            .output();
        let tidy = tidy.unwrap();
        assert!(tidy.status.success(), "{}", said(&tidy));
        g.commit_all(realm);
    }
    let first = g.path("first");
    let agent = format!(
        "{env}\nversion=v1.1.0\nif [ ! -e '{0}' ]; then version=v1.9.9; : > '{0}'; fi\n\
         \"$(dirname \"$0\")\"/adapt.sh\ngo get {catalog}@$version\ngo mod tidy",
        first.display()
    );
    g.agent("wrong-version", &agent);
    let uses =
        "// Package shop has the shopping cart.\npackage shop\n\nimport \"example.com/extra\"\n\n\
                // Name is that of the shop.\nconst Name = extra.Name\n";
    let agent = format!(
        "{env}\n\"$(dirname \"$0\")\"/adapt.sh\ncd svc\ncat > shop/name.go <<'GO'\n{uses}GO\n\
         go get {extra}@v1.0.0 {catalog}@v1.1.0\ngo mod tidy"
    );
    g.agent("private-module", &agent);

    let proxy = modules.proxy("runner");
    let go_env = format!(
        "GOPROXY = \"file://{}\", GOSUMDB = \"off\"",
        proxy.display()
    );
    set_up(&mut g, &go_env);
    g.append("setup/runner/runner.toml", "version_patience = \"1s\"\n");
    let stuck = "\n[merge]\nstuck_after = \"1s\"\nstuck_tries = 2\n";
    g.append("setup/merge/shop/merge.toml", stuck);
    propose(&g);
    g.start(&ALL_ACTORS);
    g.worker_with(
        "ann",
        &[
            ("expand", "expand"),
            ("adapt", "wrong-version"),
            ("contract", "contract"),
        ],
    );
    g.worker_with("ben", &[("adapt", "private-module")]);
    g.until("somebody is told", 3 * A_MINUTE, |g| {
        is_told(g, "runner-cannot-run:shop") && is_merged(g, "invoice", "adapt")
    });
    let found = problem(&g, "runner-cannot-run:shop").unwrap();
    assert_eq!(found["author"], "merge-shop");
    let text = found["text"].as_str().unwrap();
    assert_has(
        text,
        &[
            "example.com/extra v1.0.0: it could not be downloaded here",
            "GOPRIVATE",
        ],
    );
    assert!(!text.contains(proxy.to_str().unwrap()), "{text}");
    let list = said(&g.run("owner-ben", &["problem", "list"]));
    let number = format!("#{}", found["id"]);
    let passes = "Nothing waits for this problem, and it closes by itself once the run is through";
    assert_has(
        &list,
        &[&format!("{number}: a runner lacks something. {passes}")],
    );
    assert!(!list.contains("mas problem close NUMBER"), "{list}");
    let id = found["id"].to_string();
    let retry = g.run("owner-ben", &["problem", "retry", &id]);
    assert_eq!(code(&retry), 1);
    assert_has(
        &said(&retry),
        &["there is nothing to put out again", "by itself"],
    );

    // The version that never turned up has cost a round, and the next patch was told.
    assert_eq!(obligation(&g, "invoice"), Some((json!("proven"), json!(2))));
    let told = rejections(&g, "invoice");
    assert_eq!(told.len(), 1, "{told:?}");
    let version = "example.com/catalog v1.9.9: the version does not exist";
    assert_has(&told[0].1, &[version]);

    // Whoever runs the runner gives it access, and that is all there is to do.
    let library = g.path("extra-source");
    Modules { g: &g }.publish("runner", "v1.0.0", extra, &library);
    g.until("the removal is merged", 3 * A_MINUTE, Group::is_finished);
    g.stop_actors();
    assert_eq!(obligation(&g, "shop"), Some((json!("proven"), json!(1))));
    assert_eq!(rejections(&g, "shop"), []);
    let all = g.json("admin", &["problem", "list", "--all"]);
    let states: Vec<_> = all
        .as_array()
        .unwrap()
        .iter()
        .map(|p| &p["state"])
        .collect();
    assert_eq!(states, ["closed"], "{all}");
    // Go makes these so that nobody can remove them.
    let modules = ["runner", "writers"].map(|whose| g.path(&format!("{whose}/modules")));
    let removable = Command::new("chmod")
        .args(["-R", "u+w"])
        .args(modules)
        .status();
    assert!(removable.unwrap().success());
}

/// Code that does without the old, and a test that names it.
const SHOP: &str = "// Package shop has the shopping cart.\npackage shop\n\n\
    import \"example.com/catalog/prices\"\n\n\
    // Sells tells whether an article is for sale.\n\
    func Sells(sku string) bool {\n\t_, known := prices.Of(sku)\n\treturn known\n}\n";
const TEST: &str =
    "package shop\n\nimport (\n\t\"testing\"\n\n\t\"example.com/catalog/prices\"\n)\n\n\
    func TestSells(t *testing.T) {\n\tcap := prices.Price{SKU: \"cap\", Cents: 1250}\n\
    \tif !Sells(cap.SKU) {\n\t\tt.Error(cap)\n\t}\n}\n";

/// Whether the agent rightly changes nothing or anything at all makes no difference: only the
/// owner can change the tests, and hears of it at once.
#[test]
fn tests_that_alone_use_the_old_are_for_their_owner_at_once() {
    if without_go() {
        return;
    }
    let mut g = founded();
    std::fs::remove_file(g.path("src/shop/svc/shop/shop_test.go")).unwrap();
    write(&g.path("src/shop/svc/shop/shop.go"), SHOP);
    g.commit("shop", "svc/shop/sells_test.go", TEST);
    set_up(&mut g, "GOPROXY = \"off\"");
    g.agent("wrong", "mkdir contract\necho '{}' > contract/price.json");
    g.agent("lazy", "exit 0");
    propose(&g);
    let slug = "tests-use-what-is-gone:shop/";
    let mut texts = Vec::new();
    for (agent, author) in [("lazy", "agent-ben"), ("wrong", "merge-shop")] {
        g.start(&ALL_ACTORS);
        g.worker("ann", &["expand", "adapt"]);
        g.worker_with("ben", &[("adapt", agent)]);
        g.until("the owner is told", 2 * A_MINUTE, |g| is_told(g, slug));
        g.stop_actors();
        let found = problem(&g, slug).unwrap();
        assert_eq!(found["author"], author);
        let text = found["text"].as_str().unwrap();
        let unknown = "shop/sells_test.go:10:34: unknown field Cents in struct literal";
        assert_has(
            text,
            &[
                unknown,
                "without it, the code compiles as it is, and the tests do not",
                "takes \"price\" out of what \"shop\" consumes",
                "mas apply --withdraw",
            ],
        );
        texts.push(text.split_once(". No patch may").unwrap().0.to_owned());
        assert_eq!(obligation(&g, "shop"), Some((json!("open"), json!(1))));
        let list = said(&g.run("owner-ben", &["problem", "list"]));
        let number = &found["id"];
        assert_has(
            &list,
            &[&format!(
                "#{number}: once the cause is mended, mas problem close"
            )],
        );
        if agent == "lazy" {
            // He closes it without having done anything.
            let id = number.to_string();
            g.json("owner-ben", &["problem", "close", &id]);
        }
    }
    assert_eq!(texts[0], texts[1]);

    // He does what it says.
    let test = TEST.replace("Cents: 1250", "Amount: \"12.50\"");
    g.commit("shop", "svc/shop/sells_test.go", &test);
    let says = withdraw(&g);
    let id = problem(&g, slug).unwrap()["id"].to_string();
    assert_has(
        &says,
        &[
            &format!("hint      problem #{id}, price/{slug}"),
            &format!("mas problem close {id}"),
        ],
    );
    g.json("owner-ben", &["problem", "close", &id]);
    g.start(&ALL_ACTORS);
    g.worker("ann", &["adapt", "contract"]);
    g.until("the removal is merged", 3 * A_MINUTE, Group::is_finished);
    g.stop_actors();
    assert_eq!(g.json("admin", &["problem", "list"]), json!([]));
    // From now on he depends on it again.
    let again = g.json("owner-ben", &["apply", "space.toml"]);
    let again = again["done"].as_array().unwrap().iter();
    let mut again = again.filter(|c| c["what"] == "shop depends on price");
    assert_eq!(again.next().unwrap()["changed"], true);
}

/// Test data is no code: nothing shows that it has the old but that the same tests fail again.
#[test]
fn test_data_that_has_the_old_ends_the_rounds_and_is_named() {
    if without_go() {
        return;
    }
    let mut g = founded();
    std::fs::remove_file(g.path("src/shop/svc/shop/shop_test.go")).unwrap();
    let code_with = |field: &str, sum: &str| {
        format!(
            "// Package shop has the shopping cart.\npackage shop\n\nimport (\n\
             \t\"encoding/json\"\n\t\"math/big\"\n\n\t\"example.com/catalog/prices\"\n)\n\n\
             // Total adds up what is in a saved cart.\n\
             func Total(saved []byte) (string, error) {{\n\tvar cart []prices.Price\n\
             \terr := json.Unmarshal(saved, &cart)\n\ttotal := new(big.Rat)\n\
             \tfor _, p := range cart {{\n\t\t{sum}\n\t}}\n\
             \treturn total.FloatString(2) + \" {field}\", err\n}}\n"
        )
    };
    let old = "total.Add(total, big.NewRat(int64(p.Cents), 100))";
    let new = "if amount, ok := new(big.Rat).SetString(p.Amount); ok {\n\t\t\ttotal.Add(total, amount)\n\t\t}";
    write(&g.path("src/shop/svc/shop/shop.go"), &code_with("EUR", old));
    let test = "package shop\n\nimport (\n\t\"os\"\n\t\"testing\"\n)\n\n\
                func TestTotal(t *testing.T) {\n\tsaved, err := os.ReadFile(\"testdata/cart.json\")\n\
                \tif err != nil {\n\t\tt.Fatal(err)\n\t}\n\
                \tif got, err := Total(saved); got != \"13.70 EUR\" {\n\t\tt.Error(got, err)\n\t}\n}\n\n\
                func TestNothing(t *testing.T) {\n\tif got, _ := Total([]byte(\"[]\")); got != \"0.00 EUR\" {\n\
                \t\tt.Error(got)\n\t}\n}\n";
    write(&g.path("src/shop/svc/shop/total_test.go"), test);
    let cart = json!([{ "sku": "cap", "cents": 1250 }, { "sku": "pen", "cents": 120 }]);
    let data = "svc/shop/testdata/cart.json";
    g.commit("shop", data, &cart.to_string());
    set_up(&mut g, "GOPROXY = \"off\"");
    // Each patch is another one, and all are right.
    let count = g.path("count");
    let agent = format!(
        "echo x >> '{0}'\ncat > svc/shop/shop.go <<'GO'\n{1}GO\n\
         echo \"\n// Attempt $(wc -l < '{0}').\" >> svc/shop/shop.go",
        count.display(),
        code_with("EUR", new)
    );
    g.agent("total", &agent);
    propose(&g);
    g.start(&ALL_ACTORS);
    g.worker("ann", &["expand", "adapt", "contract"]);
    g.worker_with("ben", &[("adapt", "total")]);
    let slug = "exhausted:shop/adapt/";
    g.until("nobody tries any more", 3 * A_MINUTE, |g| is_told(g, slug));
    let found = problem(&g, slug).unwrap();
    // Of three rounds.
    assert_eq!(obligation(&g, "shop"), Some((json!("exhausted"), json!(2))));
    let text = found["text"].as_str().unwrap();
    assert_has(
        text,
        &[
            "example.com/shop/svc/shop.TestTotal",
            "test data",
            "\"ben\"",
            "mas problem retry",
        ],
    );
    assert!(!text.contains("TestNothing"), "{text}");
    for (_, told) in rejections(&g, "shop") {
        assert_has(&told, &["shop.TestTotal"]);
    }
    let id = found["id"].to_string();
    let list = said(&g.run("owner-ben", &["problem", "list"]));
    assert_has(
        &list,
        &[&format!(
            "#{id}: a task was given up or turned down too often"
        )],
    );
    // What it names can be fetched as it stands there.
    let (_, blob) = list.split_once("blob sha256:").unwrap();
    let digest = format!(
        "sha256:{}",
        blob.split(|c: char| !c.is_ascii_hexdigit()).next().unwrap()
    );
    let log = g.run("owner-ben", &["blob", "get", &digest]);
    assert_eq!(code(&log), 0, "{digest}: {}", said(&log));

    // By hand on the branch, where there is the old and the new.
    let cart = json!([
        { "sku": "cap", "cents": 1250, "amount": "12.50" },
        { "sku": "pen", "cents": 120, "amount": "1.20" },
    ]);
    g.commit("shop", data, &cart.to_string());
    g.json("owner-ben", &["problem", "retry", &id]);
    g.until("the removal is merged", 3 * A_MINUTE, Group::is_finished);
    g.stop_actors();
    assert_eq!(obligation(&g, "shop"), Some((json!("proven"), json!(3))));
    assert_eq!(g.json("admin", &["problem", "list"]), json!([]));
}

/// A consumer that uses nothing of what changes cannot prove anything. Its owner is told the same
/// whoever finds out, and is free as soon as he says that he does not depend on it.
#[test]
fn whoever_has_nothing_to_adapt_is_told_and_can_withdraw() {
    let mut g = Group::new();
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    write(
        &g.path("src/shop/shop/__init__.py"),
        "def open_on(day):\n    return day != \"Sunday\"\n",
    );
    let test = "import unittest\n\nimport shop\n\n\nclass ShopTest(unittest.TestCase):\n    \
                def test_open(self):\n        self.assertTrue(shop.open_on(\"Monday\"))\n";
    g.commit("shop", "tests/test_shop.py", test);
    g.ok(&["init", "space.toml", "--out", "setup"]);
    g.retry_at_once();
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);
    propose(&g);
    let slug = "nothing-to-adapt:shop/adapt/price/";
    let mut seen = Vec::new();
    for (agent, author) in [("wrong", "merge-shop"), ("lazy", "agent-ben")] {
        g.start(&ALL_ACTORS);
        g.worker("ann", &["expand", "adapt"]);
        g.worker_with("ben", &[("adapt", agent)]);
        g.until("the owner is told", 2 * A_MINUTE, |g| is_told(g, slug));
        g.stop_actors();
        let found = problem(&g, slug).unwrap();
        assert_eq!(found["author"], author);
        let text = found["text"].as_str().unwrap();
        assert_has(text, &["mas apply --withdraw"]);
        assert_eq!(obligation(&g, "shop"), Some((json!("open"), json!(1))));
        seen.push((found["key"].clone(), text.to_owned()));
        let id = found["id"].to_string();
        g.json("owner-ben", &["problem", "close", &id]);
    }
    assert_eq!(seen[0].0, seen[1].0);
    assert!(seen[0].1.starts_with(&seen[1].1), "{seen:?}");
    let reasons = rejections(&g, "shop");
    assert_eq!(reasons.len(), 1, "{reasons:?}");
    assert_eq!(reasons[0].0, "nothing-to-adapt");

    // There is another patch when he withdraws, and nobody has decided on it.
    g.agent(
        "other",
        "mkdir -p contract\necho '{}' > contract/other.json",
    );
    let patches = |g: &Group| {
        let found = g.json("admin", &["scan", "patch", "realm=shop"]);
        found["tuples"].as_array().unwrap().len()
    };
    assert_eq!(patches(&g), 0);
    g.start(&["flow"]);
    g.worker_with("ben", &[("adapt", "other")]);
    g.until("there is another patch", A_MINUTE, |g| patches(g) == 1);
    g.stop_actors();
    let says = withdraw(&g);
    assert!(!says.contains("hint"), "{says}");
    g.start(&ALL_ACTORS);
    g.worker("ann", &["adapt", "contract"]);
    g.worker_with("ben", &[("adapt", "other")]);
    g.until("the removal is merged", 2 * A_MINUTE, Group::is_finished);
    g.stop_actors();
    let reasons = rejections(&g, "shop");
    assert_eq!(reasons.len(), 2, "{reasons:?}");
    assert_eq!(reasons[1].0, "dependency-withdrawn");
    assert_eq!(patches(&g), 0);
    assert_eq!(g.json("admin", &["problem", "list"]), json!([]));
}
