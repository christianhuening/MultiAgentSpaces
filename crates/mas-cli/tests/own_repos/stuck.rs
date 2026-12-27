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

/// A test like one that makes a database in a file: it fails if the file is there already.
const LEAVES_A_FILE: &str = "package shop\n\nimport (\n\t\"os\"\n\t\"testing\"\n)\n\n\
    func TestCreatesADatabase(t *testing.T) {\n\
    \tif err := os.Mkdir(\"shop.db\", 0o700); err != nil {\n\t\tt.Fatal(err)\n\t}\n}\n";

/// Of two consumers in Go one lets a `replace` pin the provider's version, and the other needs a
/// module that the runner may not see. The agent of the first names what does not exist, twice, and
/// that of the second forgets go.mod until the owner is told. Nobody is held up for good, and each
/// is told what is wrong.
#[test]
fn go_mod_and_modules_that_the_runner_cannot_get() {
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
    let uses =
        "// Package shop has the shopping cart.\npackage shop\n\nimport \"example.com/extra\"\n\n\
                // Name is that of the shop.\nconst Name = extra.Name\n";
    write(&g.path("src/shop/svc/shop/name.go"), uses);
    let test = g.path("src/shop/svc/shop/database_test.go");
    write(&test, LEAVES_A_FILE);
    write(&g.path("src/shop/.gitignore"), "*.db\n");
    let pin = format!("go mod edit -replace {catalog}={catalog}@v1.0.0");
    let needs = format!("go mod edit -require {extra}@v1.0.0");
    for (realm, dir, edit) in [("invoice", ".", pin), ("shop", "svc", needs)] {
        let tidy = Command::new("sh")
            .args(["-c", &format!("{env}; {edit}; go mod tidy")])
            .current_dir(g.path(&format!("src/{realm}")).join(dir))
            .output();
        let tidy = tidy.unwrap();
        assert!(tidy.status.success(), "{}", said(&tidy));
        g.commit_all(realm);
    }
    // No two patches of an agent may be the same.
    let again = |who: &str| {
        let count = g.path(&format!("{who}.count"));
        format!(
            "{env}\necho >> '{0}'\nn=$(($(wc -l < '{0}')))\n\"$(dirname \"$0\")\"/adapt.sh",
            count.display()
        )
    };
    let pinned = format!(
        "{}
case $n in
1)
    go mod edit -require {catalog}@v1.9.9 -replace {catalog}={catalog}@v1.9.9
    go mod tidy
    ;;
2)
    go mod edit -require {catalog}@v1.1.0 -replace {catalog}={catalog}@v1.1.0
    go mod tidy
    go mod edit -require example.com/decimal@v1.3.1
    printf 'package invoice\\n\\nimport _ \"example.com/decimal\"\\n' > invoice/decimal.go
    ;;
*)
    go mod edit -require {catalog}@v1.1.0 -replace {catalog}={catalog}@v1.1.0
    go mod tidy
    ;;
esac",
        again("ann")
    );
    g.agent("pinned", &pinned);
    let forgets = "echo \"// $n\" >> svc/shop/shop.go";
    g.agent("forgetful", &format!("{}\n{forgets}", again("ben")));
    let raises = format!("cd svc\ngo get {catalog}@v1.1.0\ngo mod tidy");
    g.agent("careful", &format!("{}\n{raises}", again("ben")));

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
    let start = |g: &mut Group, bens: &str| {
        g.start(&ALL_ACTORS);
        let anns = [
            ("expand", "expand"),
            ("adapt", "pinned"),
            ("contract", "contract"),
        ];
        g.worker_with("ann", &anns);
        g.worker_with("ben", &[("adapt", bens)]);
    };
    start(&mut g, "forgetful");
    g.until("somebody is told", 3 * A_MINUTE, |g| {
        is_told(g, "runner-cannot-run:shop")
    });
    // What the branch needs already is no fault of a patch.
    assert_eq!(rejections(&g, "shop"), []);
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
    let passes =
        "See to what the problem says. The runs are tried again by themselves, and the problem closes";
    assert_has(
        &list,
        &[&format!("{number}: runs are not done for now: a runner could not do one, or there is none. {passes}")],
    );
    assert!(!list.contains("mas problem close NUMBER"), "{list}");
    let id = found["id"].to_string();
    let retry = g.run("owner-ben", &["problem", "retry", &id]);
    assert_eq!(code(&retry), 1);
    assert_has(
        &said(&retry),
        &["there is nothing to put out again", "by itself"],
    );

    // Whoever runs the runner gives it access. Then it finds what the patches lack.
    let library = g.path("extra-source");
    Modules { g: &g }.publish("runner", "v1.0.0", extra, &library);
    g.until("the owner is told", 4 * A_MINUTE, |g| {
        is_told(g, "exhausted:shop")
    });
    g.stop_actors();
    let found = problem(&g, "exhausted:shop").unwrap();
    let text = found["text"].as_str().unwrap();
    assert_has(
        text,
        &[
            "It does not build with its own go.mod: ",
            "p.Amount undefined",
        ],
    );
    g.json("owner-ben", &["problem", "retry", &found["id"].to_string()]);
    start(&mut g, "careful");
    // It may have had to wait for the shop's problem.
    g.until("the invoice is adapted", 4 * A_MINUTE, |g| {
        is_merged(g, "invoice", "adapt")
    });
    // What never turned up has cost a round each, and the next patch was told.
    assert_eq!(obligation(&g, "invoice"), Some((json!("proven"), json!(3))));
    let told = rejections(&g, "invoice");
    assert_eq!(told.len(), 2, "{told:?}");
    let version = "example.com/catalog v1.9.9: the version does not exist";
    assert_has(&told[0].1, &[version]);
    assert_has(&told[1].1, &["example.com/decimal v1.3.1"]);

    g.until("the removal is merged", 3 * A_MINUTE, Group::is_finished);
    g.stop_actors();
    let all = g.json("admin", &["problem", "list", "--all"]);
    let mut all = all.as_array().unwrap().iter();
    assert!(all.all(|p| p["state"] == "closed"), "{all:?}");
    // The tests ran twice in one checkout each time, and here once more.
    let doctor = said(&g.run("runner", &["doctor"]));
    assert_has(
        &doctor,
        &["ok       tests of shop with price: 3 run, none fails"],
    );
    assert!(!doctor.contains("go.mod of shop"), "{doctor}");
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
    // From now on he depends on it again, with code that nobody has adapted.
    std::fs::remove_file(g.path("src/shop/svc/shop/sells_test.go")).unwrap();
    for file in ["svc/shop/shop.go", "svc/shop/shop_test.go"] {
        let text = std::fs::read_to_string(g.given("repos/shop").join(file)).unwrap();
        g.commit("shop", file, &text);
    }
    let again = g.json("owner-ben", &["apply", "space.toml"]);
    let again = again["done"].as_array().unwrap().iter();
    let mut again = again.filter(|c| c["what"] == "shop depends on price");
    assert_eq!(again.next().unwrap()["changed"], true);
    takes_part_in_the_next_change_only(&mut g);
}

/// The change that has ended is no business of the shop, which depends on the contract again. In the
/// next one it is told what is wrong with its code, and gets on like all others then.
fn takes_part_in_the_next_change_only(g: &mut Group) {
    let next = |file: &str| next_change(&std::fs::read_to_string(g.given(file)).unwrap());
    for (kit, role) in [
        ("price-old/prices/old_test.go", "old-shape"),
        ("price-new/prices/new_test.go", "new-shape"),
        ("price-cents-gone/prices/cents_gone_test.go", "removal"),
    ] {
        let name = kit.split_once('/').unwrap().0;
        write(&g.path("next").join(kit), &next(&format!("kits/{kit}")));
        let dir = g.path("next").join(name).display().to_string();
        let name = format!("{name}-2");
        let publish = ["kit", "publish", &dir, "--realm", "catalog"];
        let named = ["--name", &name, "--role", role];
        g.json("owner-ann", &[&publish[..], &named].concat());
    }
    for agent in ["expand", "adapt", "contract"] {
        let script = next(&format!("agents/{agent}.sh"));
        g.agent(&format!("{agent}-2"), &script);
    }
    write(&g.path("next/price.json"), &next("price-new.json"));

    g.start(&ALL_ACTORS);
    let first = [("expand", "expand-2"), ("adapt", "adapt-2")];
    let last = [("contract", "contract-2")];
    g.worker_with("ann", &[&first[..], &last].concat());
    g.worker_with("ben", &first);
    let propose = "propose --contract price --new next/price.json --place contract/price.json \
                   --expand-kit price-new-2 --expand-kit price-old-2 --removal-kit price-cents-gone-2";
    let propose: Vec<_> = propose.split_whitespace().collect();
    let done = g.run("owner-ann", &propose);
    assert_eq!(code(&done), 0, "{}", said(&done));

    let slug = "tests-fail-without-patch:shop#";
    g.until("the shop is told", 2 * A_MINUTE, |g| is_told(g, slug));
    let open = g.json("admin", &["problem", "list"]);
    assert_eq!(open.as_array().unwrap().len(), 1, "{open}");
    let text = open[0]["text"].as_str().unwrap().to_owned();
    let undefined = "shop/shop.go:10:32: p.Cents undefined";
    assert_has(
        &text,
        &[
            undefined,
            "The owner of realm \"shop\", \"ben\", corrects by hand",
        ],
    );
    assert_eq!(obligation(g, "shop").unwrap().1, 1);
    // What the agent would have done in the last change.
    let adapt = g.given("agents/adapt.sh");
    let adapted = Command::new(adapt).current_dir(g.path("src/shop")).status();
    assert!(adapted.unwrap().success());
    g.commit_all("shop");
    let id = open[0]["id"].to_string();
    g.json("owner-ben", &["problem", "close", &id]);
    let removals = |g: &Group| {
        let found = g.json("admin", &["scan", "merge-record", "role=contract"]);
        found["tuples"].as_array().unwrap().len()
    };
    g.until("the next removal is merged", 3 * A_MINUTE, |g| {
        removals(g) == 2
    });
    g.stop_actors();
    assert_eq!(g.json("admin", &["problem", "list"]), json!([]));
    let shop = g.file_on_main("shop", "svc/shop/shop.go");
    assert!(shop.contains("p.Value"), "{shop}");
    let found = g.json("admin", &["scan", "merge-record", "realm=shop"]);
    assert_eq!(found["tuples"].as_array().unwrap().len(), 1, "{found}");
    let export = ["evidence", "export", "price", "-o", "bundle.json"];
    let done = g.run("owner-ann", &export);
    assert_eq!(code(&done), 0, "{}", said(&done));
    let root = "setup/root.pub.json";
    g.ok(&["evidence", "verify", "bundle.json", "--root", root]);
}

/// From the kits and agents of one change those for the next: Value takes the place of Amount as
/// Amount has taken that of Cents.
fn next_change(text: &str) -> String {
    let mut text = text.to_owned();
    for (from, to) in [
        // What is old now is a text and no number.
        ("Cents int", "Cents string"),
        ("Cents: cents", "Cents: amount"),
        ("cents <= 0", "cents == \"\""),
        ("Amount", "Value"),
        ("amount", "value"),
        ("Cents", "Amount"),
        ("cents", "amount"),
    ] {
        text = text.replace(from, to);
    }
    text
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
    let (_, blob) = list.split_once("mas blob get sha256:").unwrap();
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
