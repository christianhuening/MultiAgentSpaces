//! Tickets from the label on GitHub to the closed issue, with everybody at work: hub, bridge, flow,
//! runner, merge actors and the workers of three people, each a process of its own, set up with "mas
//! init" from a manifest. GitHub is simulated, and the agents are scripts, mostly those of the demo.
//!
//! The shop belongs to ann and the pricing to ben, who also lets the agent of cleo work there.

use std::cell::RefCell;
use std::path::Path;
use std::process::Command;

use mas_github::fake::{FakeGithub, FakeIssue, Role, TOKEN};
use serde_json::{json, Value};
use tokio::runtime::Runtime;

use crate::group::{code, free_port, said, Group, A_MINUTE};

/// The account that the bridge's token belongs to.
const BOT: &str = "mas-bot";
const SHOP: &str = "acme/shop";
const PRICING: &str = "acme/pricing";
const LABEL: &str = "mas";
const QUESTION: &str = "mas-question";
/// Everybody but the workers.
const ACTORS: [&str; 5] = ["flow", "runner", "merge-shop", "merge-pricing", "bridge"];
/// Those that a ticket needs which is about pricing alone.
const OF_PRICING: [&str; 4] = ["flow", "runner", "merge-pricing", "bridge"];
const AGENTS: [(&str, &str); 2] = [("test", "test"), ("code", "code")];
/// What the scripted agents can do in pricing without needing anything else.
const VOUCHERS: &str = "Quotes take the code of a voucher";

/// Its id, its message and the files that it changes.
type Commit = (String, String, Vec<String>);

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
        Self::begin_with(&[])
    }

    /// The same with more realms and their owners. They take no tickets from GitHub, and have
    /// repositories like that of pricing.
    fn begin_with(others: &[(&str, &str)]) -> Self {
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
        let mut manifest = format!(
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
        for (realm, owner) in others {
            g.repository(realm, "pricing");
            manifest.push_str(&format!(
                "[[realms]]\nname = \"{realm}\"\nowner = \"{owner}\"\n\
                 repo = \"{git}/{realm}.git\"\ngithub = \"\"\n"
            ));
        }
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

    /// Lines for a script that say that it has come to this place, and then wait for
    /// [`Self::go_on`]. If the test ends before that, so do they.
    fn stops_at(&self, place: &str) -> String {
        let at = self.g.path(place);
        let at = at.display();
        format!(
            "echo $$ > {at}.new\nmv {at}.new {at}\n\
             while [ -e {at} ] && [ ! -e {at}.on ]; do sleep 0.05; done\n"
        )
    }

    /// Waits until a script has come to a place. Returns the id of its process.
    fn until_at(&mut self, place: &str) -> String {
        let at = self.g.path(place);
        self.g.until(place, 2 * A_MINUTE, |_| at.exists());
        std::fs::read_to_string(at).unwrap().trim().to_owned()
    }

    fn go_on(&self, place: &str) {
        std::fs::write(self.g.path(&format!("{place}.on")), "").unwrap();
    }

    /// Waits until a process has ended.
    fn until_gone(&mut self, process: &str) {
        self.g.until("the process ends", A_MINUTE, |_| {
            let command = std::fs::read(format!("/proc/{process}/cmdline"));
            // That of one that nobody has waited for yet is empty.
            command.is_ok_and(|c| c.is_empty()) || !Path::new("/proc").join(process).exists()
        });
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

    /// The commits of a branch after the one that it began with, oldest first.
    fn landed(&self, realm: &str) -> Vec<Commit> {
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

    /// One job was done in this repository, and nothing else.
    fn has_one_job(&self, realm: &str, ticket: &str, job: &str) {
        let commits = self.landed(realm);
        assert_eq!(commits.len(), 2, "{realm}: {commits:#?}");
        self.is_job(realm, &commits, ticket, job);
        assert_eq!(self.g.head_of(realm), commits[1].0);
    }

    /// These commits are a job: its tests, which failed there, and the code for them.
    fn is_job(&self, realm: &str, commits: &[Commit], ticket: &str, job: &str) {
        let [(tests, of_tests, in_tests), (code, of_code, in_code)] = commits else {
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
        assert!(self.passes(realm, &format!("{tests}^")));
        assert!(!self.passes(realm, tests));
        assert!(self.passes(realm, code));
    }

    /// All tuples of a kind that are there about a ticket.
    fn about(&self, kind: &str, ticket: &str) -> Vec<Value> {
        let of_ticket = format!("contract={ticket}");
        let found = self.g.json("admin", &["scan", kind, &of_ticket]);
        found["tuples"].as_array().unwrap().clone()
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
            assert_eq!(self.about(kind, ticket), Vec::<Value>::new(), "{kind}");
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

#[test]
fn another_person_takes_over_when_a_worker_is_killed() {
    let mut w = Work::begin();
    let slow = "echo '# Half of it.' >> pricing/__init__.py\n".to_owned() + &w.stops_at("busy");
    w.g.agent("slow", &slow);
    w.g.start(&OF_PRICING);
    w.g.worker_with("ben", &[("test", "test"), ("code", "slow")]);
    let issue = w.ask(PRICING, "ben", VOUCHERS, LABEL);
    let ticket = format!("acme.pricing.{issue}");

    let agent = w.until_at("busy");
    w.g.crash("agent-ben");
    // Nobody is left to hand in what it does.
    w.until_gone(&agent);
    w.g.worker_with("cleo", &AGENTS);
    w.until("the issue is closed", PRICING, issue, is_closed);
    w.g.stop_actors();

    w.has_one_job("pricing", &ticket, "1");
    assert_eq!(
        w.work_on(&ticket),
        [
            format!("ben pricing/test/{ticket}/1/1"),
            format!("cleo pricing/code/{ticket}/1/1"),
        ]
    );
    assert_eq!(w.about("merge-record", &ticket).len(), 1);
    w.nothing_is_left(&ticket);
    w.g.nothing_has_leaked();
}

#[test]
fn what_an_owner_notes_about_a_stuck_job_reaches_its_agent() {
    let mut w = Work::begin();
    let note = "The percentage of a voucher is in the price list; take it off per quote.";
    // Gets it wrong until somebody says that.
    let unsure = format!(
        r#"brief=$(cat)
case "$brief" in
*"{note}"*) echo "$brief" | "$(dirname "$0")/code.sh" ;;
*) echo '# No idea.' >> pricing/__init__.py; echo "I do not know what a voucher takes off." ;;
esac"#
    );
    w.g.agent("unsure", &unsure);
    w.g.start(&OF_PRICING);
    w.g.worker_with("ben", &[("test", "test"), ("code", "unsure")]);
    let issue = w.ask(PRICING, "ben", VOUCHERS, LABEL);
    let ticket = format!("acme.pricing.{issue}");

    let command = "mas problem retry \"";
    w.until("somebody is told", PRICING, issue, |i| {
        has_comment(i, command)
    });
    let stuck = w.github.issue(PRICING, issue);
    let told = comments(&stuck);
    let told = told.iter().find(|c| c.contains(command)).unwrap();
    for part in [
        "**Job 1 needs a person:**",
        "failed: test_voucher.VoucherTest.test_a_voucher_takes_something_off, ",
        "What the agent said: I do not know what a voucher takes off.",
        "answer here what is missing",
    ] {
        assert!(told.contains(part), "{part}: {told}");
    }
    // Only what is wrong, not every line of the policy.
    assert!(!told.contains("not applicable"), "{told}");
    // To be typed as it is there.
    let (_, key) = told.split_once(command).unwrap();
    let (key, _) = key.split_once('"').unwrap();
    let done =
        w.g.run("owner-ben", &["problem", "retry", key, "--note", note]);
    assert_eq!(code(&done), 0, "{}", said(&done));
    w.until("the issue is closed", PRICING, issue, is_closed);
    w.g.stop_actors();

    w.has_one_job("pricing", &ticket, "1");
    let code = |round: u32| format!("ben pricing/code/{ticket}/1/{round}");
    let tests = format!("ben pricing/test/{ticket}/1/1");
    assert_eq!(
        w.work_on(&ticket),
        [code(1), code(2), code(3), code(4), tests]
    );
    w.nothing_is_left(&ticket);
    assert_eq!(w.g.json("admin", &["problem", "list"]), json!([]));
}

#[test]
fn an_agent_that_asks_gets_the_answer_of_a_maintainer() {
    let mut w = Work::begin();
    let question = "Does a voucher take off a percentage or an amount?";
    let answer = "A percentage, which is in the price list.";
    // Asks unless the ticket says it. Nobody else can tell, so it names no job to wait for.
    let asks = format!(
        r#"brief=$(cat)
if echo "$brief" | sed -n '/^<document name="ticket"/,/^<\/document>/p' | grep -q "{answer}"; then
    echo "$brief" | "$(dirname "$0")/test.sh"
else
    echo '{{"outcome": "blocked", "summary": "{question}"}}' > MAS_REPORT.json
fi"#
    );
    w.g.agent("asks", &asks);
    w.g.start(&OF_PRICING);
    w.g.worker_with("ben", &[("test", "asks"), ("code", "code")]);
    let issue = w.ask(PRICING, "ben", VOUCHERS, LABEL);
    let ticket = format!("acme.pricing.{issue}");

    let needs = "**Job 1 needs a person:**";
    w.until("somebody is asked", PRICING, issue, |i| {
        has_comment(i, needs)
    });
    let asked = comments(&w.github.issue(PRICING, issue));
    let asked = asked.iter().find(|c| c.contains(needs)).unwrap();
    for part in [question, "answer here", "take the label `mas` off"] {
        assert!(asked.contains(part), "{part}: {asked}");
    }
    // One run is enough to know that.
    let tests = format!("ben pricing/test/{ticket}/1/1");
    assert_eq!(w.work_on(&ticket), [tests]);
    w.github.comment(PRICING, issue, "ben", answer);
    w.github.unlabel(PRICING, issue, "ben", LABEL);
    w.github.label(PRICING, issue, "ben", LABEL);
    w.until("the issue is closed", PRICING, issue, is_closed);
    w.g.stop_actors();

    let again = format!("{ticket}+2");
    w.has_one_job("pricing", &again, "1");
    let tests = format!("ben pricing/test/{again}/1/1");
    assert_eq!(
        w.work_on(&again),
        [format!("ben pricing/code/{again}/1/1"), tests]
    );
    let shown = comments(&w.github.issue(PRICING, issue));
    let [first, _, last] = &shown[..] else {
        panic!("{shown:#?}");
    };
    assert!(first.contains("**Agents do not work on this any more.**"));
    assert!(last.contains("**Done.**"), "{last}");
    for ticket in [&ticket, &again] {
        w.nothing_is_left(ticket);
    }
    // Nor is anybody asked for help with the first run any more.
    assert_eq!(w.g.json("admin", &["problem", "list"]), json!([]));
}

#[test]
fn closing_an_issue_ends_all_work_on_it() {
    let mut w = Work::begin();
    // One job waits for two others: one is in work, and nobody tests what is handed in for the
    // other, as the runner is not there.
    let busy = w.stops_at("busy");
    let finds = format!(
        r#"if grep -q 'Receipts have a date'; then
    {busy}
    exit 1
fi
cat > MAS_REPORT.json <<'JSON'
{{"outcome": "blocked", "summary": "Both have to be there first.", "found": [
  {{"title": "Receipts have a date", "description": "", "wants": "code", "needed": true}},
  {{"title": "{VOUCHERS}", "description": "", "realm": "pricing", "wants": "code", "needed": true}},
  {{"title": "Receipts are hard to read", "description": "", "wants": "code", "needed": false}}
]}}
JSON"#
    );
    w.g.agent("finds", &finds);
    w.g.start(&["flow", "merge-shop", "merge-pricing", "bridge"]);
    w.g.worker_with("ann", &[("test", "finds")]);
    w.g.worker_with("ben", &AGENTS);
    let issue = w.ask(SHOP, "ann", "Customers can use a voucher", LABEL);
    let ticket = format!("acme.shop.{issue}");
    let agent = w.until_at("busy");
    w.g.until("a patch waits for its tests", A_MINUTE, |g| {
        g.log_of("agent-ben").contains("offered patch")
    });

    w.github.close(SHOP, issue, "ann");
    let all_dropped = |issue: &FakeIssue| {
        let is_over = |c: &String| c.contains("**Agents do not work on this any more.**");
        let comment = comments(issue).into_iter().find(is_over);
        comment.is_some_and(|c| c.matches("): dropped\n").count() == 3)
    };
    w.until("the comment says so", SHOP, issue, all_dropped);
    // Nobody pays for an agent any longer whose work is not wanted.
    w.until_gone(&agent);
    w.until_status("nothing goes on", &ticket, |status| {
        let jobs = status["jobs"].as_array().unwrap();
        status["state"] == "withdrawn" && jobs.iter().all(|j| j["activity"].is_null())
    });
    w.g.stop_actors();
    w.nothing_is_left(&ticket);
    for realm in ["shop", "pricing"] {
        assert_eq!(w.landed(realm), []);
    }
    assert_eq!(comments(&w.github.issue(SHOP, issue)).len(), 1);
}

#[test]
fn a_question_is_answered_with_what_two_other_realms_know() {
    let mut w = Work::begin_with(&[("stock", "cleo")]);
    let asks = r#"brief=$(cat)
days() { echo "$brief" | sed -n "s/.*$1 \([0-9]*\) days.*/\1/p" | head -n 1; }
quotes=$(days "Quotes hold for")
tea=$(days "There is tea again in")
if [ -n "$quotes" ] && [ "$quotes" -ge "$tea" ]; then
    echo "Yes. Quotes hold for $quotes days, and there is tea again in $tea."
    exit 0
fi
cat > MAS_REPORT.json <<'JSON'
{"outcome": "blocked", "summary": "Two others have to say how long.", "found": [
  {"title": "How long do quotes hold?", "description": "", "realm": "pricing", "wants": "answer", "needed": true},
  {"title": "When is there tea again?", "description": "", "realm": "stock", "wants": "answer", "needed": true}
]}
JSON"#;
    w.g.agent("asks", asks);
    // The objective has the title in quotation marks.
    let knows = r#"case "$(cat)" in
*'"How long do quotes hold?"'*) echo "Quotes hold for 30 days." ;;
*'"When is there tea again?"'*) echo "There is tea again in 14 days." ;;
*) exit 1 ;;
esac"#;
    w.g.agent("knows", knows);
    w.g.start(&["flow", "bridge"]);
    w.g.worker_with("ann", &[("answer", "asks")]);
    w.g.worker_with("cleo", &[("answer", "knows")]);
    let question = "Can whoever has a quote for tea still buy it at that price?";
    let issue = w.ask(SHOP, "ann", question, QUESTION);
    let ticket = format!("acme.shop.{issue}");
    w.until("the issue is closed", SHOP, issue, is_closed);
    w.g.stop_actors();

    let closed = w.github.issue(SHOP, issue);
    assert_eq!(closed.reason.as_deref(), Some("completed"));
    let shown = comments(&closed);
    let [status, answer] = &shown[..] else {
        panic!("{shown:#?}");
    };
    assert!(status.contains("**Done.**"), "{status}");
    let whole = "\n\nYes. Quotes hold for 30 days, and there is tea again in 14.\n\n";
    assert!(answer.contains(whole), "{answer}");
    assert_eq!(
        w.work_on(&ticket),
        [
            format!("ann shop/answer/{ticket}/1/1"),
            format!("ann shop/answer/{ticket}/1/1"),
            format!("cleo pricing/answer/{ticket}/2/1"),
            format!("cleo stock/answer/{ticket}/3/1"),
        ]
    );
    w.nothing_is_left(&ticket);
    for realm in ["shop", "pricing", "stock"] {
        assert_eq!(w.landed(realm), []);
    }
}

#[test]
fn a_hub_that_is_killed_costs_no_work_and_nothing_is_done_twice() {
    let mut w = Work::begin();
    for actor in ["agent-ben", "merge-pricing"] {
        // It is about what is lost, not about what somebody else takes over.
        let file = w.g.profile(actor);
        w.g.replace(&file, "lease = \"3s\"", "lease = \"60s\"");
    }
    let slow = w.stops_at("busy") + "\"$(dirname \"$0\")/code.sh\" < /dev/null";
    w.g.agent("slow", &slow);
    let hook = "[ \"$1\" = refs/heads/main ] || exit 0\n".to_owned() + &w.stops_at("pushing");
    w.g.hook("pricing", "update", &hook);
    w.g.start(&OF_PRICING);
    w.g.worker_with("ben", &[("test", "test"), ("code", "slow")]);
    let issue = w.ask(PRICING, "ben", VOUCHERS, LABEL);
    let ticket = format!("acme.pricing.{issue}");

    // While an agent works, which ends when nobody is there to take what it has done.
    let agent = w.until_at("busy");
    w.g.crash_hub();
    w.go_on("busy");
    w.until_gone(&agent);
    w.g.serve();
    // Between the decision to merge and the record of it.
    let first = w.g.head_of("pricing");
    w.until_at("pushing");
    w.g.crash_hub();
    w.go_on("pushing");
    w.g.until("the branch has moved", A_MINUTE, |g| {
        g.head_of("pricing") != first
    });
    w.g.serve();
    w.until("the issue is closed", PRICING, issue, is_closed);
    w.g.stop_actors();

    w.has_one_job("pricing", &ticket, "1");
    assert_eq!(
        w.work_on(&ticket),
        [
            format!("ben pricing/code/{ticket}/1/1"),
            format!("ben pricing/test/{ticket}/1/1"),
        ]
    );
    for kind in ["tests", "merge-record"] {
        let there = w.g.json("admin", &["scan", kind]);
        assert_eq!(there["tuples"].as_array().unwrap().len(), 1, "{kind}");
    }
    assert_eq!(comments(&w.github.issue(PRICING, issue)).len(), 1);
    w.nothing_is_left(&ticket);
}

#[test]
fn two_tickets_at_the_same_time_land_one_upon_the_other() {
    let mut w = Work::begin();
    let items = "Somebody can ask what is sold";
    let met = w.g.path("met");
    std::fs::create_dir(&met).unwrap();
    // Each waits until the other one is there as well, so both begin with the same commit.
    let meets = |role: &str| {
        let at = format!("{}/{role}", met.display());
        format!(
            "brief=$(cat)\n: > {at}-$$\nuntil [ $(ls {at}-* | wc -l) -ge 2 ]; do sleep 0.05; done\n"
        )
    };
    let tests = meets("test")
        + &format!(
            r#"case "$brief" in *"{items}"*) ;; *) exec "$(dirname "$0")/test.sh" < /dev/null ;; esac
cat > tests/test_items.py <<'PY'
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from pricing.items import items  # noqa: E402


class ItemsTest(unittest.TestCase):
    def test_they_are_sorted(self):
        self.assertEqual(items(), ["mug", "tea"])
PY"#
        );
    let code = meets("code")
        + &format!(
            r#"case "$brief" in *"{items}"*) ;; *) exec "$(dirname "$0")/code.sh" < /dev/null ;; esac
cat > pricing/items.py <<'PY'
from pricing import _CENTS


def items():
    return sorted(_CENTS)
PY"#
        );
    w.g.agent("meets-test", &tests);
    w.g.agent("meets-code", &code);
    w.g.start(&OF_PRICING);
    for person in ["ben", "cleo"] {
        w.g.worker_with(person, &[("test", "meets-test"), ("code", "meets-code")]);
    }
    let first = w.g.head_of("pricing");
    let issues = [VOUCHERS, items].map(|title| w.ask(PRICING, "ben", title, LABEL));
    for issue in issues {
        w.until("both issues are closed", PRICING, issue, is_closed);
    }
    w.g.stop_actors();

    let commits = w.landed("pricing");
    assert_eq!(commits.len(), 4, "{commits:#?}");
    let mut tickets = issues.map(|issue| format!("acme.pricing.{issue}"));
    if !commits[0].1.contains(&tickets[0]) {
        tickets.reverse();
    }
    for (ticket, commits) in tickets.iter().zip(commits.chunks(2)) {
        w.is_job("pricing", commits, ticket, "1");
        // Both were written for the branch as it was at first.
        let of_ticket = format!("ticket={ticket}");
        let tests = w.g.json("admin", &["scan", "tests", &of_ticket]);
        assert_eq!(tests["tuples"][0]["tuple"]["fields"]["base"], json!(first));
        w.nothing_is_left(ticket);
        // Nobody had to do anything again.
        assert_eq!(w.work_on(ticket).len(), 2, "{:?}", w.work_on(ticket));
    }
}
