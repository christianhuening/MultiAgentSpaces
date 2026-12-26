//! Tickets from the label on GitHub to the closed issue, with everybody at work: hub, bridge, flow,
//! runner, merge actors and the workers of three people, each a process of its own, set up with "mas
//! init" from a manifest. GitHub is simulated, and the agents are scripts, mostly those of the demo.
//!
//! The shop belongs to ann and the pricing to ben, who also lets the agent of cleo work there.

use std::cell::RefCell;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use mas_github::fake::{FakeGithub, FakeIssue, Role, TOKEN};
use serde_json::{json, Value};
use tokio::runtime::Runtime;

use crate::group::{code, free_port, said, Group, A_MINUTE};

/// The account that the bridge's token belongs to.
const BOT: &str = "mas-bot";
const SHOP: &str = "acme/shop";
const PRICING: &str = "acme/pricing";
const LABEL: &str = "mas";
/// Everybody but the workers.
const ACTORS: [&str; 5] = ["flow", "runner", "merge-shop", "merge-pricing", "bridge"];
const AGENTS: [(&str, &str); 2] = [("test", "test"), ("code", "code")];

/// The group and its GitHub.
struct Work {
    // The processes end before what they talk to.
    g: Group,
    github: FakeGithub,
    _runtime: Runtime,
}

impl Work {
    /// A group whose hub is running and has everything in it that "mas apply" puts there.
    fn begin() -> Self {
        let runtime = Runtime::new().unwrap();
        let github = runtime.block_on(FakeGithub::start(BOT)).unwrap();
        for (repository, owner) in [(SHOP, "ann"), (PRICING, "ben")] {
            github.add_repository(repository);
            github.allow(repository, owner, Role::Write);
        }
        let demo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../demo/tickets");
        let mut g = Group::empty(demo.canonicalize().unwrap());
        for realm in ["shop", "pricing"] {
            g.repository(realm, realm);
        }
        let (port, api) = (free_port(), github.url());
        let git = g.path("git");
        let git = git.display();
        let manifest = format!(
            r#"
space_id = "acme-dev"
trust_domain = "acme"
[hub]
url = "http://127.0.0.1:{port}"
listen = "127.0.0.1:{port}"
[github]
api = "{api}"
poll = "500ms"
[[people]]
name = "ann"
[[people]]
name = "ben"
[[people]]
name = "cleo"
[[realms]]
name = "shop"
owner = "ann"
repo = "{git}/shop.git"
github = "{SHOP}"
[[realms]]
name = "pricing"
owner = "ben"
repo = "{git}/pricing.git"
github = "{PRICING}"
[realms.policy]
patch_from = ["cleo"]
"#
        );
        std::fs::write(g.path("space.toml"), manifest).unwrap();
        g.ok(&["init", "space.toml", "--out", "setup"]);
        g.retry_at_once();
        // What waits for something is not to wait long in a test.
        for (principal, table) in [
            ("agent-ann", "worker"),
            ("agent-ben", "worker"),
            ("agent-cleo", "worker"),
            ("merge-shop", "merge"),
            ("merge-pricing", "merge"),
            ("runner", "runner"),
        ] {
            let more = format!("[{table}]\nlease = \"3s\"\npoll = \"500ms\"\n");
            g.append(&g.profile(principal), &more);
        }
        g.serve();
        g.ok(&["apply", "space.toml", "--dir", "setup"]);
        g.env.insert("MAS_GITHUB_TOKEN".into(), TOKEN.into());
        Work {
            g,
            github,
            _runtime: runtime,
        }
    }

    /// Somebody who may opens an issue and sets a label.
    fn ask(&self, repository: &str, by: &str, title: &str, label: &str) -> u64 {
        let issue = self.github.open_issue(repository, by, title, "");
        self.github.label(repository, issue, by, label);
        issue
    }

    /// Waits until an issue looks like this.
    fn until(&mut self, what: &str, repository: &str, issue: u64, is: impl Fn(&FakeIssue) -> bool) {
        let github = &self.github;
        self.g
            .until(what, 2 * A_MINUTE, |_| is(&github.issue(repository, issue)));
    }

    /// Waits until a ticket looks like this in "mas status".
    fn until_status(&mut self, what: &str, ticket: &str, is: impl Fn(&Value) -> bool) {
        self.g.until(what, 2 * A_MINUTE, |g| {
            let status = g.run("admin", &["--json", "status", ticket]);
            let status = serde_json::from_slice(&status.stdout);
            status.is_ok_and(|status| is(&status))
        });
    }

    /// The commits of a branch after the one that it began with, oldest first: id, message and the
    /// files that it changes.
    fn landed(&self, realm: &str) -> Vec<(String, String, Vec<String>)> {
        let repo = format!("git/{realm}.git");
        let git = |args: &[&str]| self.g.git(&[&["-C", &repo], args].concat());
        let ids = git(&["rev-list", "--reverse", "main"]);
        let commits = ids.lines().skip(1).map(|id| {
            let files = git(&["diff", "--name-only", &format!("{id}^"), id]);
            let files = files.lines().map(str::to_owned).collect();
            (id.to_owned(), git(&["log", "-1", "--format=%B", id]), files)
        });
        commits.collect()
    }

    /// Whether the tests of a repository pass at a commit, run as anybody would run them.
    fn passes(&self, realm: &str, commit: &str) -> bool {
        let to = self.g.path(&format!("at-{commit}"));
        if !to.exists() {
            let from = self.g.path(&format!("git/{realm}.git"));
            self.g
                .git(&["clone", "-q", from.to_str().unwrap(), to.to_str().unwrap()]);
            self.g
                .git(&["-C", to.to_str().unwrap(), "checkout", "-q", commit]);
        }
        let mut python = Command::new("python3");
        python.args(["-I", "-B", "-m", "unittest", "discover", "-s", "tests"]);
        let output = python.current_dir(&to).output().unwrap();
        let text = said(&output);
        // Not just that there are none.
        assert!(text.contains("Ran ") && !text.contains("Ran 0"), "{text}");
        output.status.success()
    }

    /// One job was done in this repository: its tests, which failed there, and the code for them.
    fn has_one_job(&self, realm: &str, ticket: &str, job: &str) {
        let commits = self.landed(realm);
        let [(tests, of_tests, in_tests), (code, of_code, in_code)] = &commits[..] else {
            panic!("{realm}: {commits:#?}");
        };
        let is_test = |file: &String| file.starts_with("tests/");
        assert!(
            !in_tests.is_empty() && in_tests.iter().all(is_test),
            "{in_tests:?}"
        );
        assert!(
            !in_code.is_empty() && !in_code.iter().any(is_test),
            "{in_code:?}"
        );
        for message in [of_tests, of_code] {
            assert!(message.contains(ticket), "{message}");
            assert!(message.contains(&format!("job {job}")), "{message}");
        }
        assert_eq!(self.g.head_of(realm), *code);
        assert!(self.passes(realm, &format!("{tests}^")));
        assert!(!self.passes(realm, tests));
        assert!(self.passes(realm, code));
    }

    /// Who has finished which task of a ticket, by the books, sorted.
    fn work_on(&self, ticket: &str) -> Vec<String> {
        let usage = self.g.json("admin", &["scan", "usage"]);
        let usage = usage["tuples"].as_array().unwrap().iter();
        let of_ticket = usage.filter_map(|u| {
            let field = |name: &str| u["tuple"]["fields"][name].as_str().unwrap_or_default();
            let task = field("task");
            task.contains(ticket)
                .then(|| format!("{} {task}", field("person")))
        });
        let mut lines: Vec<_> = of_ticket.collect();
        lines.sort();
        lines
    }

    /// No task, patch, request or report is left of a ticket.
    fn nothing_is_left(&self, ticket: &str) {
        for kind in ["task", "patch", "verify-request", "report"] {
            let left = self
                .g
                .json("admin", &["scan", kind, &format!("contract={ticket}")]);
            assert_eq!(left["tuples"], json!([]), "{kind}");
        }
    }
}

fn is_closed(issue: &FakeIssue) -> bool {
    !issue.is_open
}

/// The comments of the bridge.
fn comments(issue: &FakeIssue) -> Vec<String> {
    let own = issue.comments.iter().filter(|c| c.author == BOT);
    own.map(|c| c.body.clone()).collect()
}

fn has_comment(issue: &FakeIssue, part: &str) -> bool {
    comments(issue).iter().any(|c| c.contains(part))
}

#[test]
fn a_ticket_that_needs_work_elsewhere_is_done_and_closed() {
    let mut w = Work::begin();
    let first = [w.g.head_of("shop"), w.g.head_of("pricing")];
    w.g.start(&ACTORS);
    for person in ["ann", "ben"] {
        w.g.worker_with(person, &AGENTS);
    }
    let title = "Customers can use a voucher";
    let issue = w.ask(SHOP, "ann", title, LABEL);
    let ticket = format!("acme.shop.{issue}");

    // Everything the comment has said on the way.
    let shown = RefCell::new(Vec::<String>::new());
    w.until("the issue is closed", SHOP, issue, |issue| {
        for comment in comments(issue) {
            if !shown.borrow().contains(&comment) {
                shown.borrow_mut().push(comment);
            }
        }
        is_closed(issue)
    });
    let has_said = |parts: &[&str]| {
        let shown = shown.borrow();
        let all = |comment: &&String| parts.iter().all(|part| comment.contains(part));
        assert!(shown.iter().any(|c| all(&c)), "{parts:?}: {shown:#?}");
    };
    let (one, two) = (
        format!("**1** {title} (shop): "),
        "**2** Quotes take the code of a voucher (pricing): ",
    );
    has_said(&[
        &format!("- [ ] {one}waits for 2"),
        &format!("- [ ] {two}in work"),
    ]);
    let of_pricing = format!("- [x] {two}done with {PRICING}@{}", w.g.head_of("pricing"));
    has_said(&[&format!("- [ ] {one}in work"), &of_pricing]);

    // One comment, kept up to date. The other thing that is wrong got an issue of its own.
    let closed = w.github.issue(SHOP, issue);
    assert_eq!(closed.reason.as_deref(), Some("completed"));
    let [last] = &comments(&closed)[..] else {
        panic!("{:#?}", closed.comments);
    };
    let of_shop = format!("- [x] {one}done with {SHOP}@{}", w.g.head_of("shop"));
    let issues = w.github.issues(SHOP);
    let [_, other] = &issues[..] else {
        panic!("{issues:#?}");
    };
    let link = format!("{}/{SHOP}/issues/{}", w.github.url(), other.number);
    for part in ["**Done.**", &of_shop, &of_pricing, &link] {
        assert!(last.contains(part), "{part}: {last}");
    }
    assert_eq!(other.author, BOT);
    assert!(other.is_open && other.labels.is_empty(), "{other:?}");
    assert!(other.title.contains("12.05 EUR is printed as 12.5 EUR"));
    assert!(other.body.contains("euros() in shop/"), "{}", other.body);
    assert!(
        other.body.contains(&format!("{SHOP}#{issue}")),
        "{}",
        other.body
    );
    assert_eq!(w.github.issues(PRICING), Vec::new());

    w.g.stop_actors();
    // Nothing was tried twice: having to wait for another job uses no round, so the second task for
    // the tests of the shop is the first one again.
    assert_eq!(
        w.work_on(&ticket),
        [
            format!("ann shop/code/{ticket}/1/1"),
            format!("ann shop/test/{ticket}/1/1"),
            format!("ann shop/test/{ticket}/1/1"),
            format!("ben pricing/code/{ticket}/2/1"),
            format!("ben pricing/test/{ticket}/2/1"),
        ]
    );
    for (realm, job, first) in [("shop", "1", &first[0]), ("pricing", "2", &first[1])] {
        w.has_one_job(realm, &ticket, job);
        let begun =
            w.g.git(&["-C", &format!("git/{realm}.git"), "rev-parse", "main~2"]);
        assert_eq!(begun.trim(), first);
    }
    w.nothing_is_left(&ticket);
    assert_eq!(w.g.json("admin", &["problem", "list"]), json!([]));
    w.g.nothing_has_leaked();
}
