//! Tickets from the command line: what people do with them, and what they are told.

use std::os::unix::fs::PermissionsExt;

use mas_cli::setup::Manifest;
use mas_core::{OutOpts, Step};
use mas_github::fake::{FakeGithub, Role, TOKEN};
use mas_trust::{sign_statement, KeyPair, RequireLine, Statement, TaskRole};
use mas_vocab::kinds::{IssueState, Policy, Problem};
use mas_vocab::Kind;
use serde_json::{json, Value};

use crate::group::{code, said, Group, A_MINUTE};

/// Nothing listens there.
const NO_GITHUB: &str = "api = \"http://127.0.0.1:9\"";

/// A group that has nothing but tickets, with its hub running.
fn set_up(github: &str) -> Group {
    let mut g = Group::new();
    let ben = g.own_keys("ben");
    g.write_ticket_manifest(&ben, github);
    g.ok(&["init", "space.toml", "--out", "setup"]);
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);
    g
}

/// Runs a command that has to fail and to say this.
fn refused(g: &Group, principal: &str, args: &[&str], says: &str) {
    let output = g.run(principal, args);
    let text = said(&output);
    assert_eq!(code(&output), 1, "{args:?}: {text}");
    assert!(text.contains(says), "{args:?}: {text}");
}

fn new<'a>(realm: &'a str, title: &'a str, more: &[&'a str]) -> Vec<&'a str> {
    [&["ticket", "new", "--realm", realm, "--title", title], more].concat()
}

/// Passes over the rules until nothing is left to do.
fn flow(g: &Group) {
    for _ in 0..20 {
        let output = g.run("flow", &["run", "flow", "--once"]);
        match code(&output) {
            0 => {}
            3 => return,
            _ => panic!("{}", said(&output)),
        }
    }
    panic!("the rules always find something to do");
}

/// The tasks for a ticket that are there.
fn tasks(g: &Group, ticket: &str) -> Vec<Value> {
    let found = g.json("admin", &["scan", "task", &format!("contract={ticket}")]);
    let found = found["tuples"].as_array().unwrap().iter();
    found.map(|t| t["tuple"].clone()).collect()
}

#[test]
fn a_ticket_can_be_started_followed_and_withdrawn() {
    let g = set_up(NO_GITHUB);
    g.git(&["init", "-q", "scratch"]);
    // Whatever somebody pastes into a text must not do anything to a terminal.
    std::fs::write(
        g.path("text.md"),
        "Take \u{1b}[31mall\u{1b}[0m of it.\nSecond line.\n",
    )
    .unwrap();
    let title = "Prices in whole cents, please!";
    let started = g.run("owner-ann", &new("catalog", title, &["--body", "text.md"]));
    let text = String::from_utf8(started.stdout).unwrap();
    assert_eq!(started.status.code(), Some(0), "{text}");
    let id = text.split_whitespace().nth(1).unwrap().to_owned();
    assert!(id.starts_with("prices-in-whole-cents-please-"), "{id}");
    assert!(text.contains(&format!("mas ticket show {id}\n")), "{text}");
    assert!(
        text.contains(&format!("mas ticket withdraw {id}")),
        "{text}"
    );

    // Without a contract, tickets are all that a realm's tests are for.
    let doctor = said(&g.run("runner", &["doctor"]));
    assert!(
        doctor.contains("ok       tests of catalog: 2 run, none fails"),
        "{doctor}"
    );
    assert!(doctor.contains("FAILED   tests of shop: "), "{doctor}");

    // Before anybody has seen it.
    let shown = g.ok(&["--profile", &g.profile("owner-ann"), "ticket", "show", &id]);
    assert!(shown.contains("no job yet"), "{shown}");
    flow(&g);
    assert_eq!(tasks(&g, &id)[0]["fields"]["role"], "test");
    let shown = g.ok(&["--profile", &g.profile("agent-ben"), "ticket", "show", &id]);
    for says in [
        title,
        "realm catalog",
        "    Second line.\n",
        "job 1",
        "nobody has the task, for less",
    ] {
        assert!(shown.contains(says), "{says}: {shown}");
    }
    assert!(
        !shown.contains('\u{1b}') && !shown.contains("no job yet"),
        "{shown}"
    );
    let shown = g.json("agent-ben", &["ticket", "show", &id]);
    assert_eq!(shown["ticket"], id.as_str());
    assert_eq!(
        shown["body"],
        "Take \u{1b}[31mall\u{1b}[0m of it.\nSecond line.\n"
    );
    assert_eq!(shown["jobs"][0]["job"], "1");
    // It is the same wherever one looks.
    assert_eq!(g.json("agent-ben", &["status", &id])["ticket"], id.as_str());
    let all = g.json("agent-ben", &["ticket", "show"]);
    assert_eq!(all["tickets"][0]["ticket"], id.as_str());
    assert_eq!(g.json("agent-ben", &["ledger", &id])["entries"], json!([]));

    // One with a name of its own, that asks a question.
    let asked = new("shop", "Why so slow?", &["--answer", "--id", "slow"]);
    let asked = g.json("owner-ben", &asked);
    assert_eq!(asked["ticket"], "slow");
    flow(&g);
    assert_eq!(tasks(&g, "slow")[0]["fields"]["role"], "answer");

    // Only its realm's owner can take it back, and only once.
    refused(
        &g,
        "owner-ann",
        &["ticket", "withdraw", "slow"],
        "realm shop belongs to ben, and this takes the profile of the owner, not that of owner-ann. \
         mas init has put it at people/ben/owner.toml",
    );
    refused(
        &g,
        "agent-ben",
        &["ticket", "withdraw", "slow"],
        "this takes the profile of the owner, not that of agent-ben. mas init has put it at \
         people/ben/owner.toml",
    );
    refused(
        &g,
        "owner-ben",
        &["ticket", "withdraw", "slo"],
        "there is no ticket slo",
    );
    let done = g.json("owner-ben", &["ticket", "withdraw", "slow"]);
    assert_eq!(done, json!({ "ticket": "slow", "state": "withdrawn" }));
    refused(
        &g,
        "owner-ben",
        &["ticket", "withdraw", "slow"],
        "is withdrawn already",
    );
    flow(&g);
    assert_eq!(tasks(&g, "slow"), Vec::<Value>::new());
    let all = g.run("flow", &["ticket", "show"]);
    let all = said(&all);
    let (open, over) = (all.find(&id).unwrap(), all.find("ticket slow, ").unwrap());
    assert!(open < over, "{all}");
    let status = said(&g.run("flow", &["status"]));
    assert!(status.contains(&id) && !status.contains("slow"), "{status}");

    // Taking it up again is another run, which knows the one before.
    let again = new("shop", "Why so slow?", &["--id", "slow"]);
    refused(&g, "owner-ben", &again, "give --id slow+2");
    let next = new("shop", "Why so slow?", &["--answer", "--id", "slow+2"]);
    g.json("owner-ben", &next);
    refused(
        &g,
        "owner-ben",
        &new("shop", "x", &["--id", "slow+3"]),
        "ticket slow+2 is open already",
    );
    // What was done in one is not taken for all.
    for (id, other) in [("slow+2", "slow"), ("slow", "slow+2")] {
        let ledger = g.json("flow", &["ledger", id]);
        assert_eq!(
            (&ledger["name"], &ledger["other_runs"]),
            (&json!(id), &json!([other]))
        );
        let says =
            format!("this is about {id} only. The same was started more than once: {other} ");
        for args in [
            &["ledger", id][..],
            &["evidence", "export", id, "-o", "runs.json"],
        ] {
            let text = said(&g.run("flow", args));
            assert!(text.contains(&says), "{says}: {text}");
        }
    }
    let all = g.json("flow", &["ledger"]);
    assert_eq!(
        (&all["name"], &all["other_runs"]),
        (&Value::Null, &json!([]))
    );
    // The tuples themselves can be read, too.
    for (kind, says) in [("ticket", title), ("job", title)] {
        let found = said(&g.run("admin", &["scan", kind]));
        assert!(found.contains(says), "{found}");
    }
    g.nothing_has_leaked();
}

#[test]
fn a_ticket_that_would_be_mistaken_or_not_count_is_refused() {
    let mut g = Group::new();
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    g.with_github(NO_GITHUB);
    g.ok(&["init", "space.toml", "--out", "setup"]);
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);
    let long = "x".repeat(201);
    for (realm, title, more, says) in [
        (
            "shop",
            "x",
            &[][..],
            "realm shop belongs to ben, and this takes the profile of the owner",
        ),
        (
            "nowhere",
            "x",
            &[],
            "there is no realm nowhere. Yours: catalog, invoice. ",
        ),
        ("catalog", " ", &[], "a title is one line"),
        ("catalog", "a\nb", &[], "a title is one line"),
        ("catalog", "a\u{1b}[2Jb", &[], "a title is one line"),
        ("catalog", &long, &[], "a title is one line"),
        (
            "catalog",
            "x",
            &["--id", "price"],
            "price is the name of a contract",
        ),
        ("catalog", "x", &["--id", "a/b"], "\"a/b\""),
        ("catalog", "x", &["--id", "a b"], "\"a b\" has a space"),
        (
            "catalog",
            "x",
            &["--id", "acme.shop.12"],
            "the issue acme/shop#12",
        ),
        ("catalog", "x", &["--body", "nowhere.md"], "nowhere.md"),
        ("catalog", "x", &["--body", "blob"], "blob is no text"),
    ] {
        std::fs::write(g.path("blob"), [0xff, 0xfe, 0]).unwrap();
        refused(&g, "owner-ann", &new(realm, title, more), says);
    }
    // Agents may write no tickets, and the hub knows it.
    let output = g.run("agent-ann", &new("catalog", "x", &[]));
    assert_eq!(code(&output), 1, "{}", said(&output));
    assert_eq!(g.json("admin", &["ticket", "show"])["tickets"], json!([]));
    // By hand, one gets no further.
    refused(&g, "owner-ann", &["out", "ticket", "ticket=odd"], "ticket");

    // The shop's tests use the catalog's code, which no work on a ticket has beside it.
    let doctor = g.run("runner", &["doctor"]);
    let text = said(&doctor);
    assert_eq!(code(&doctor), 0, "{text}");
    let warning = "WARNING  tests of shop for tickets: work for tickets has no provider beside it";
    assert!(text.contains(warning), "{text}");
    assert!(text.contains("ok       tests of shop with price"), "{text}");
    assert!(!text.contains("tests of catalog for tickets"), "{text}");

    // Changes of contracts are still there, after the tickets.
    g.json("owner-ann", &new("catalog", "In front", &["--id", "first"]));
    let status = said(&g.run("flow", &["status"]));
    let (ticket, contract) = (
        status.find("In front").unwrap(),
        status.find("price").unwrap(),
    );
    assert!(ticket < contract, "{status}");
    let of_contract = said(&g.run("flow", &["status", "price"]));
    let ticket = of_contract.find("In front").unwrap();
    assert!(ticket < of_contract.find("price").unwrap(), "{of_contract}");
    let all = g.json("flow", &["status"]);
    assert_eq!(all["tickets"][0]["ticket"], "first");
    assert_eq!(all["contracts"][0]["contract"], "price");
}

#[test]
fn a_job_that_got_stuck_goes_on_when_an_owner_says_so() {
    let mut g = set_up(NO_GITHUB);
    // It names a job that is not there. With none at all, a person would be asked at once.
    g.agent(
        "ask",
        "echo '{\"outcome\": \"blocked\", \"needs\": [\"9\"], \"summary\": \"Round \\u001b[1mup\\u001b[0m or down?\"}' > MAS_REPORT.json",
    );
    g.append("setup/operator/flow.toml", "[flow]\nmax_rounds = 2\n");
    g.json(
        "owner-ann",
        &new("catalog", "Round prices", &["--id", "round"]),
    );
    g.start(&["flow"]);
    g.worker_with("ann", &[("test", "ask")]);
    let problem = |g: &Group| {
        let open = g.json("admin", &["problem", "list", "--ticket", "round"]);
        let mut open = open.as_array().unwrap().iter();
        let failed = |p: &&Value| p["key"].as_str().unwrap().starts_with("round/failed:1#");
        open.find(failed).cloned()
    };
    g.until("the job asks", A_MINUTE, |g| problem(g).is_some());
    g.stop_actors();
    let first = problem(&g).unwrap();
    let key = first["key"].as_str().unwrap();
    let list = said(&g.run("owner-ann", &["problem", "list"]));
    for says in [
        "has failed: Round prices",
        "Round 2, its last",
        "mas problem retry NUMBER",
        "--note",
        "mas ticket withdraw",
    ] {
        assert!(list.contains(says), "{says}: {list}");
    }
    assert!(
        !list.contains('\u{1b}') && !list.contains("removal"),
        "{list}"
    );
    let ledger = g.json("flow", &["ledger", "round"]);
    assert_eq!(ledger["entries"][0]["person"], "ann");
    let unknown = "there is no ticket or contract other. ";
    refused(&g, "flow", &["ledger", "other"], unknown);
    refused(
        &g,
        "flow",
        &["problem", "list", "--ticket", "other"],
        unknown,
    );

    // One of the merge actor's, which holds up no removal of a contract's either.
    let waits = Problem {
        key: "round/tests-fail-without-patch:catalog#9".into(),
        state: IssueState::Open,
        text: "A test fails anyway.".into(),
    };
    g.step(
        "merge-catalog",
        &Step::new().out(waits.to_tuple("dev").unwrap()),
    );
    let list = said(&g.run("owner-ann", &["problem", "list"]));
    assert!(
        list.contains("mas problem close NUMBER lets the ticket go on"),
        "{list}"
    );
    assert!(!list.contains("removal"), "{list}");
    refused(
        &g,
        "owner-ann",
        &["problem", "retry", &waits.key],
        "mas problem close",
    );

    // From somebody else it would mean nothing.
    for command in ["close", "retry"] {
        let args = ["problem", command, key, "--note", "Down."];
        refused(&g, "owner-ben", &args, "realm catalog belongs to ann");
    }
    let retry = ["problem", "retry", key, "--note", "Up, always."];
    let done = g.json("owner-ann", &retry);
    assert_eq!(done, json!({ "ticket": "round", "job": "1" }));
    refused(&g, "owner-ann", &retry, "has gone on already");
    flow(&g);
    let task = tasks(&g, "round").remove(0);
    assert!(
        task["payload"].to_string().contains("Up, always."),
        "{task}"
    );

    // Closing it is the same by another name.
    g.start(&["flow"]);
    g.worker_with("ann", &[("test", "ask")]);
    g.until("the job asks again", A_MINUTE, |g| {
        problem(g).is_some_and(|p| p["key"] != key)
    });
    g.stop_actors();
    let second = problem(&g).unwrap();
    let id = second["id"].to_string();
    let closed = said(&g.run("owner-ann", &["problem", "close", &id, "--note", "Up!"]));
    assert!(
        closed.contains("Job 1 of ticket round gets one more attempt"),
        "{closed}"
    );
    flow(&g);
    let task = tasks(&g, "round").remove(0);
    assert!(task["payload"].to_string().contains("Up!"), "{task}");
}

/// Without GitHub, the answer and whatever else was found are to be read nowhere else.
#[test]
fn an_answer_and_what_else_was_found_can_be_read_in_full() {
    let mut g = set_up(NO_GITHUB);
    let answer =
        "Two places.\n\n".to_owned() + &"- prices/table.py\u{1b}[2J\n".repeat(40) + "The end.";
    let report = json!({
        "outcome": "done",
        "summary": answer,
        "found": [
            { "title": "Ben's shop rounds", "description": "In shop.py.\nTwice.\u{1b}[2J",
              "realm": "shop" },
            { "title": "A typo", "realm": "invoice" },
        ],
    });
    std::fs::write(g.path("report.json"), report.to_string()).unwrap();
    let report = g.path("report.json");
    g.agent("tell", &format!("cp {report:?} MAS_REPORT.json"));
    let asked = new("catalog", "Where?", &["--answer", "--id", "where"]);
    g.json("owner-ann", &asked);
    g.start(&["flow"]);
    g.worker_with("ann", &[("answer", "tell")]);
    let state = |g: &Group| g.json("admin", &["ticket", "show", "where"])["state"].clone();
    g.until("the answer is there", A_MINUTE, |g| state(g) == "done");
    g.stop_actors();

    let show =
        |g: &Group, name: &[&str]| said(&g.run("owner-ben", &[&["ticket", "show"], name].concat()));
    let text = show(&g, &["where"]);
    for says in [
        "  answer:\n    Two places.\n",
        "\n    - prices/table.py\\u{1b}[2J\n",
        "\n    The end.\n",
        "follow-up 1, realm shop, not taken up: Ben's shop rounds\n",
        "  text of follow-up 1:\n    In shop.py.\n    Twice.\\u{1b}[2J\n",
        "  follow-up 1: nobody works on it unless the owner of shop makes a ticket of it: mas \
         ticket new --realm shop --title 'Ben'\\''s shop rounds' --body FILE, with the text above in \
         FILE\n",
        "mas ticket new --realm invoice --title 'A typo'\n",
    ] {
        assert!(text.contains(says), "{says}: {text}");
    }
    assert!(
        !text.contains('\u{1b}') && !text.contains("last said"),
        "{text}"
    );
    assert!(!text.contains("bridge"), "{text}");
    let whole = g.json("owner-ben", &["ticket", "show", "where"]);
    assert_eq!(whole["jobs"][0]["summary"], answer);
    assert_eq!(
        whole["follow_ups"][0]["body"],
        "In shop.py.\nTwice.\u{1b}[2J"
    );

    // Of a ticket that is done, too.
    let left =
        "\nfollow-ups that nobody has taken up: 2, of where. That is other work that agents \
                have found; to read it: mas ticket show TICKET\n";
    let status = said(&g.run("owner-ben", &["status"]));
    assert!(status.contains(left), "{status}");
    assert!(!status.contains("Two places"), "{status}");
    let list = show(&g, &[]);
    assert!(list.contains(left), "{list}");
    let left = g.json("owner-ben", &["status"])["not_taken_up"].clone();
    assert_eq!(left.as_array().unwrap().len(), 2, "{left}");
    assert_eq!(left[0]["ticket"], "where");
    assert_eq!(left[0]["follow_up"]["title"], "Ben's shop rounds");

    let taken = new("shop", "Ben's shop rounds", &["--id", "rounds"]);
    g.json("owner-ben", &taken);
    let text = show(&g, &["where"]);
    let says = "follow-up 1, realm shop, taken up as ticket rounds: Ben's shop rounds\n";
    assert!(text.contains(says), "{text}");
    assert!(!text.contains("--realm shop"), "{text}");
    let status = said(&g.run("owner-ben", &["status"]));
    assert!(status.contains("taken up: 1, of where"), "{status}");
    g.nothing_has_leaked();
}

/// Neither has anything to do, and nobody could see why.
#[test]
fn whoever_no_policy_accepts_is_told() {
    let mut g = Group::new();
    let ben = g.own_keys("ben");
    g.write_ticket_manifest(&ben, NO_GITHUB);
    let people = "[[people]]\nname = \"sam\"\n[[people]]\nname = \"ben\"";
    g.replace("space.toml", "[[people]]\nname = \"ben\"", people);
    g.ok(&["init", "space.toml", "--out", "setup"]);
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);
    let says = "no repository has sam in patch_from, so your worker finds nothing to do. An owner \
                enters sam there in space.toml; then mas reissue, which makes a new agent.toml for \
                you, and mas apply";
    let doctor = |g: &Group| {
        let output = g.run("agent-sam", &["doctor", "--claude-bin", "/nowhere"]);
        (code(&output), said(&output))
    };
    let (ended, text) = doctor(&g);
    assert_eq!(ended, 1, "{text}");
    assert!(
        text.contains(&format!("FAILED   repositories: {says}")),
        "{text}"
    );
    g.worker("sam", &["test"]);
    g.until("the worker says so", A_MINUTE, |g| {
        g.log_of("agent-sam").contains("finds nothing to do")
    });
    let log = g.log_of("agent-sam");
    assert!(log.contains("WARN") && log.contains(says), "{log}");
    g.stop_actors();

    // Accepted by now, but still with the old profile.
    let old = std::fs::read_to_string(g.path("setup/people/sam/agent.toml")).unwrap();
    let shop = "name = \"shop\"\n";
    let open = format!("{shop}policy = {{ patch_from = [\"ben\", \"sam\"] }}\n");
    g.replace("space.toml", shop, &open);
    g.ok(&["reissue", "space.toml", "--dir", "setup"]);
    g.ok(&["apply", "space.toml", "--dir", "setup"]);
    let new = std::fs::read_to_string(g.path("setup/people/sam/agent.toml")).unwrap();
    assert_ne!(old, new);
    std::fs::write(g.path("setup/people/sam/agent.toml"), &old).unwrap();
    let (ended, text) = doctor(&g);
    assert_eq!(ended, 1, "{text}");
    let says = "These do: shop. Add them to realms in your profile";
    assert!(text.contains(says), "{text}");
    std::fs::write(g.path("setup/people/sam/agent.toml"), &new).unwrap();
    let (_, text) = doctor(&g);
    assert!(!text.contains("nothing to do"), "{text}");
    assert!(text.contains("realm shop"), "{text}");
}

#[test]
fn the_bridge_says_what_it_lacks_and_works_with_what_it_has() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let github = runtime.block_on(FakeGithub::start("mas-bot")).unwrap();
    for name in ["acme/catalog", "acme/shop"] {
        github.add_repository(name);
        github.add_label(name, "mas");
    }
    github.add_label("acme/shop", "mas-question");
    github.allow("acme/catalog", "ann", Role::Write);
    let mut g = set_up(&format!("api = \"{}\"", github.url()));

    let profile = std::fs::read_to_string(g.path("setup/bridge/bridge.toml")).unwrap();
    let mode = std::fs::metadata(g.path("setup/bridge/bridge.toml")).unwrap();
    assert_eq!(mode.permissions().mode() & 0o777, 0o600);
    let table = profile.parse::<toml::Table>().unwrap();
    assert_eq!(
        table["bridge"]["token_env"].as_str(),
        Some("MAS_GITHUB_TOKEN")
    );
    assert_eq!(
        table["bridge"]["repositories"]["shop"].as_str(),
        Some("acme/shop")
    );
    let hand_out = std::fs::read_to_string(g.path("setup/HANDOUT.txt")).unwrap();
    assert!(hand_out.contains("\nbridge/\n"), "{hand_out}");

    // Without a token nobody has to wait for the reason.
    let once = ["run", "bridge", "--once"];
    for args in [&once[..], &["run", "bridge"], &["doctor"]] {
        refused(&g, "bridge", args, "MAS_GITHUB_TOKEN");
    }
    refused(&g, "flow", &once, "no table [bridge]");

    let wrong = "ghp_wrong0123456789";
    g.env.insert("MAS_GITHUB_TOKEN".into(), wrong.into());
    for args in [&once[..], &["doctor"]] {
        let output = g.run("bridge", args);
        assert_eq!(code(&output), 1);
        assert!(!said(&output).contains(wrong), "{}", said(&output));
    }
    g.env.insert("MAS_GITHUB_TOKEN".into(), TOKEN.into());
    let doctor = g.run("bridge", &["doctor"]);
    let text = said(&doctor);
    assert_eq!(code(&doctor), 0, "{text}");
    for says in [
        "from mas-bot",
        "issues of acme/shop",
        "there is no label mas-question yet",
    ] {
        assert!(text.contains(says), "{says}: {text}");
    }
    assert_eq!(text.matches("there is no label").count(), 1, "{text}");

    assert_eq!(code(&g.run("bridge", &once)), 3);
    let issue = github.open_issue("acme/catalog", "ann", "Cheaper", "Half of it.");
    github.label("acme/catalog", issue, "ann", "mas");
    let done = g.run("bridge", &once);
    assert_eq!(code(&done), 0, "{}", said(&done));
    let name = format!("acme/catalog#{issue}");
    let shown = g.json("owner-ann", &["ticket", "show", &name]);
    assert_eq!(shown["ticket"], format!("acme.catalog.{issue}"));
    assert_eq!(shown["realm"], "catalog");
    // Whatever takes a ticket takes the name that it has there.
    assert_eq!(g.json("flow", &["ledger", &name])["entries"], json!([]));
    assert_eq!(
        g.json("flow", &["problem", "list", "--ticket", &name]),
        json!([])
    );
    let export = ["evidence", "export", &name, "--output", "-"];
    let exported = g.json("admin", &export);
    assert_eq!(exported["contract"], format!("acme.catalog.{issue}"));
    let started_again = "started more than once";
    for args in [&export[..], &["ledger", &name]] {
        let text = said(&g.run("admin", args));
        assert!(!text.contains(started_again), "{text}");
    }
    assert!(
        shown["body"].as_str().unwrap().contains("Half of it."),
        "{shown}"
    );
    let withdrawn = said(&g.run("owner-ann", &["ticket", "withdraw", &name]));
    assert!(withdrawn.contains("issue on GitHub stays"), "{withdrawn}");
    // With the label set anew, the name is that of the next run.
    github.unlabel("acme/catalog", issue, "ann", "mas");
    github.label("acme/catalog", issue, "ann", "mas");
    assert_eq!(code(&g.run("bridge", &once)), 0);
    let (first, second) = (shown["ticket"].clone(), format!("acme.catalog.{issue}+2"));
    // It is still JSON, and says no more than before.
    let exported = g.json("admin", &export);
    assert_eq!(exported["contract"], second.as_str());
    assert_eq!(exported.as_object().unwrap().len(), 5, "{exported}");
    let ledger = g.json("admin", &["ledger", &name]);
    assert_eq!(ledger["name"], second.as_str());
    assert_eq!(ledger["other_runs"], json!([first]));
    let first = first.as_str().unwrap();
    let says = format!("this is about {second} only. The same was {started_again}: {first} ");
    for args in [&export[..], &["ledger", &name]] {
        let text = said(&g.run("admin", args));
        assert!(text.contains(&says), "{says}: {text}");
    }
    for output in [text, said(&done), withdrawn] {
        assert!(!output.contains(TOKEN), "{output}");
    }
    g.nothing_has_leaked();
}

/// What was set up before there were tickets gets by "mas reissue" and "mas apply" what they need,
/// and until then everybody hears that it is missing.
#[test]
fn a_setup_from_before_there_were_tickets_can_be_brought_up_to_date() {
    let mut g = Group::new();
    let ben = g.own_keys("ben");
    g.write_manifest(&ben);
    g.ok(&["init", "space.toml", "--out", "setup"]);
    let path = g.path("setup/hub/server.toml");
    let config = || -> toml::Table { std::fs::read_to_string(&path).unwrap().parse().unwrap() };
    let is_new = |rule: &toml::Value| {
        let kind = rule.get("kind").and_then(|k| k.as_str());
        let kinds = ["ticket", "job", "report", "tests", "follow-up"];
        kind.is_some_and(|kind| kinds.contains(&kind))
            || rule.get("role").and_then(|r| r.as_str()) == Some("bridge")
    };
    let mut old = config();
    let rules = old["kernel"]["rules"].as_array_mut().unwrap();
    let before = rules.len();
    rules.retain(|rule| !is_new(rule));
    assert!(before - rules.len() > 5, "{before}");
    std::fs::write(&path, old.to_string()).unwrap();
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);
    // As the policy of the catalog was then.
    let manifest = Manifest::load(&g.path("space.toml")).unwrap();
    let catalog = manifest.realm("catalog").unwrap();
    let mut policy = manifest.policy(catalog, 2).unwrap();
    let is_for_tickets = |l: &RequireLine| l.applies(TaskRole::Test) || l.applies(TaskRole::Code);
    policy.require.retain(|line| !is_for_tickets(line));
    let key = KeyPair::load(g.path("setup/people/ann/owner.json")).unwrap();
    let policy = Policy {
        realm: "catalog".into(),
        version: 2,
        digest: policy.digest().unwrap(),
        envelope: sign_statement(&Statement::new(policy).unwrap(), &key).unwrap(),
    };
    let dedup = OutOpts::new().dedup(policy.dedup_key().unwrap());
    let policy = policy.to_tuple("dev").unwrap();
    g.step("owner-ann", &Step::new().out_with(policy, dedup));

    g.with_github(NO_GITHUB);
    let reissue = ["reissue", "space.toml", "--dir", "setup"];
    let issued = g.ok_json(&reissue);
    let (changes, to_do) = (issued["changes"].to_string(), issued["to_do"].to_string());
    assert!(changes.contains("hub: its permissions"), "{issued}");
    assert!(changes.contains("bridge"), "{issued}");
    assert!(to_do.contains("every owner runs mas apply"), "{issued}");
    assert_eq!(
        config()["kernel"]["rules"].as_array().unwrap().len(),
        before
    );
    assert_eq!(g.ok_json(&reissue)["changes"], json!([]));
    g.serve();
    let ticket = new("catalog", "Cheaper", &["--id", "cheaper"]);
    refused(
        &g,
        "owner-ann",
        &ticket,
        "nothing could be merged for a ticket",
    );
    refused(&g, "owner-ann", &ticket, "mas apply publishes the policy");
    let warning = "tickets for catalog: nothing can be merged for them";
    let doctor = said(&g.run("merge-catalog", &["doctor"]));
    assert!(doctor.contains(warning), "{doctor}");

    let applied = g.ok_json(&["apply", "space.toml", "--dir", "setup"]);
    let changed = applied["done"].as_array().unwrap().iter();
    let changed: Vec<_> = changed.filter(|c| c["changed"] == true).collect();
    assert!(!changed.is_empty(), "{applied}");
    let doctor = said(&g.run("merge-catalog", &["doctor"]));
    assert!(!doctor.contains(warning), "{doctor}");
    g.json("owner-ann", &ticket);
    // Whoever runs the bridge by now has to hear what is new for it, once.
    let own = g.path("setup/bridge/bridge.toml");
    std::fs::rename(&own, g.path("bridge.toml")).unwrap();
    g.replace(
        "space.toml",
        NO_GITHUB,
        &format!("{NO_GITHUB}\nlabel = \"fleet\""),
    );
    let to_do = g.ok_json(&reissue)["to_do"].to_string();
    assert!(to_do.contains("has to put the table [bridge]"), "{to_do}");
    let hand_out = std::fs::read_to_string(g.path("setup/HANDOUT.txt")).unwrap();
    assert!(hand_out.contains("label = \"fleet\""), "{hand_out}");
    assert_eq!(g.ok_json(&reissue)["to_do"], json!([]));
    // One whose token is lost gets a new one, and the old one opens nothing any more.
    let revoked = g.ok_json(&[&reissue[..], &["--revoke", "bridge", "--from-rev", "1"]].concat());
    assert!(
        revoked["changes"].to_string().contains("bridge"),
        "{revoked}"
    );
    assert!(own.exists());
    g.serve();
    let old = g.mas(&["--profile", "bridge.toml", "info"]);
    assert_eq!(code(&old), 1, "{}", said(&old));
    // The hub knows the bridge.
    let doctor = said(&g.run("bridge", &["doctor"]));
    assert!(
        doctor.contains("accepted as bridge, role bridge"),
        "{doctor}"
    );
}
