//! Evidence for a ticket, checked by somebody who has nothing but the file and the root key.
//!
//! The bundles come from "mas evidence export", after a hub, the flow rules, a runner, the merge
//! actors of two realms and the scripted agents of three people have done a ticket, each a process
//! of its own. The shop belongs to ann and the pricing to ben, who also lets cleo's agent work there.
//! Then somebody tampers with a bundle, also with the help of people who sign what they should not.
#![cfg(unix)]

#[allow(dead_code)]
#[path = "own_repos/group.rs"]
mod group;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

use mas_cli::evidence::{self, Bundle, Report, Shown, LIMITS, TICKET_LIMITS};
use mas_core::{Step, Stored};
use mas_trust::{
    bundle_digest, sign_statement, Audience, Digest, DsseEnvelope, FixtureRun, KeyPair, OnOff,
    Phase, Predicate, PublicKey, Revocation, Role, Statement, TaskRole, TestExecution, TestResult,
    TrustedKey, Verifier,
};
use mas_vocab::kinds::{
    Delegation, Evidence, Job, JobState, MergeIntent, MergeRecord, Patch, Policy, Realm, Tests,
    Ticket, TicketState, TrustPolicy, Verdict,
};
use mas_vocab::{CommitId, Kind, Typed};
use serde::de::DeserializeOwned;
use serde_json::{from_value, json, Value};

use group::{code, free_port, said, Group, A_MINUTE};

const TICKET: &str = "voucher";
const SHOP: &str = "shop";
const PRICING: &str = "pricing";

/// Finds out that the shop needs two things from pricing: a change and an answer.
const TEST: &str = r#"
task=$(cat)
if [ -d shop ] && ! printf '%s\n' "$task" | grep -q '[a-z]_cents'; then
    cat > MAS_REPORT.json <<'JSON'
{
  "outcome": "blocked",
  "summary": "The shop only shows what pricing quotes.",
  "found": [
    {"title": "Quotes take the code of a voucher", "realm": "pricing", "needed": true},
    {"title": "Which vouchers are there?", "realm": "pricing", "wants": "answer", "needed": true}
  ]
}
JSON
    exit 0
fi
printf '%s\n' "$task" | "$(dirname "$0")/test.sh"
"#;

struct Finished {
    /// As exported when the change in pricing was merged and nothing else was done.
    early: Bundle,
    /// As exported at the end.
    bundle: Bundle,
    root: PublicKey,
    /// By principal, and that of the root.
    keys: BTreeMap<String, KeyPair>,
}

/// One run for all tests.
fn finished() -> &'static Finished {
    static FINISHED: OnceLock<Finished> = OnceLock::new();
    FINISHED.get_or_init(run)
}

fn group() -> Group {
    let demo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../demo/tickets");
    let mut g = Group::empty(demo.canonicalize().unwrap());
    for realm in [SHOP, PRICING] {
        g.repository(realm, realm);
    }
    let (port, git) = (free_port(), g.path("git"));
    let git = git.display();
    let manifest = format!(
        r#"
space_id = "acme-dev"
trust_domain = "acme"
[hub]
url = "http://127.0.0.1:{port}"
listen = "127.0.0.1:{port}"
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
[[realms]]
name = "pricing"
owner = "ben"
repo = "{git}/pricing.git"
[realms.policy]
patch_from = ["cleo"]
"#
    );
    std::fs::write(g.path("space.toml"), manifest).unwrap();
    g.ok(&["init", "space.toml", "--out", "setup"]);
    g.retry_at_once();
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
    g.agent("first", TEST);
    // While the code for pricing is being written, somebody commits something else by hand.
    let commit = format!(
        r#"
cd {here}/src/pricing
echo 'Prices are in cents.' > README.md
git add README.md
git -c user.name=Ben -c user.email=ben@example.org commit -qm 'By hand'
git push -q {here}/git/pricing.git main
"#,
        here = g.path("").display()
    );
    let late = format!("set -e\n({commit}) < /dev/null\nexec \"$(dirname \"$0\")/code.sh\"");
    g.agent("late", &late);
    let answer = "cat > /dev/null\necho 'There is WELCOME10.'";
    g.agent("answer", answer);
    g
}

/// All that somebody has to know to sign as anybody.
fn keys(g: &Group) -> BTreeMap<String, KeyPair> {
    let root = KeyPair::load(g.path("setup/root/root.json")).unwrap();
    let file = std::fs::read(g.path("setup/operator/trust-policy.json")).unwrap();
    let envelope: DsseEnvelope = serde_json::from_slice(&file).unwrap();
    let verifier = Verifier::new(root.public(), "acme-dev", &envelope).unwrap();
    let mut keys = BTreeMap::new();
    let mut dirs = vec![g.path("setup")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let Ok(pair) = KeyPair::load(&path) else {
                continue;
            };
            let mut known = verifier.trust_policy().keys.iter();
            let name = match known.find(|k| k.key_id == pair.key_id()) {
                Some(k) if k.role == Role::Owner => format!("owner-{}", k.subject),
                Some(k) if k.role == Role::Agent => format!("agent-{}", k.subject),
                Some(k) => k.subject.clone(),
                None => continue,
            };
            keys.insert(name, pair);
        }
    }
    keys.insert("root".into(), root);
    keys
}

fn export(g: &Group, ticket: &str) -> Bundle {
    let (bundle, text) = export_and_say(g, ticket);
    assert!(!text.contains("left out"), "{text}");
    bundle
}

/// The bundle, and what the command has said.
fn export_and_say(g: &Group, ticket: &str) -> (Bundle, String) {
    let path = g.path(&format!("{ticket}.json"));
    let file = path.to_str().unwrap();
    let output = g.run("owner-ann", &["evidence", "export", ticket, "-o", file]);
    assert_eq!(code(&output), 0, "{}", said(&output));
    (Bundle::load(&path).unwrap(), said(&output))
}

/// The end and the output of "mas evidence verify" for what was last exported.
fn verify(g: &Group, ticket: &str) -> (i32, String) {
    let file = format!("{ticket}.json");
    let output = g.mas(&["evidence", "verify", &file, "--root", "setup/root.pub.json"]);
    (code(&output), said(&output))
}

/// Does the ticket, and on the way tries the commands that look at it.
fn run() -> Finished {
    let mut g = group();
    let ask = |g: &Group, by: &str, id: &str, realm: &str, title: &str, more: &[&str]| {
        let new = ["ticket", "new", "--id", id, "--realm", realm, "--title"];
        let output = g.run(by, &[&new, &[title][..], more].concat());
        assert_eq!(code(&output), 0, "{}", said(&output));
    };
    ask(
        &g,
        "owner-ann",
        TICKET,
        SHOP,
        "Customers can use a voucher",
        &[],
    );
    g.start(&["flow", "runner", "merge-shop", "merge-pricing"]);
    for (person, code) in [("ann", "code"), ("ben", "late")] {
        g.worker_with(person, &[("test", "first"), ("code", code)]);
    }
    let status = |g: &Group, ticket: &str| g.json("admin", &["status", ticket]);
    let jobs = |g: &Group| {
        let status = status(g, TICKET);
        let jobs = status["jobs"].as_array().unwrap().iter();
        jobs.map(|j| j["state"].clone()).collect::<Vec<_>>()
    };
    g.until("the merge in pricing", 2 * A_MINUTE, |g| {
        jobs(g) == ["waiting", "done", "open"]
    });
    let early = export(&g, TICKET);
    assert_eq!(verify(&g, TICKET).0, 0);

    ask(
        &g,
        "owner-ben",
        "question",
        PRICING,
        "What is sold?",
        &["--answer"],
    );
    g.worker_with("cleo", &[("answer", "answer")]);
    for ticket in [TICKET, "question"] {
        let is_done = |g: &Group| status(g, ticket)["state"] == "done";
        g.until("both tickets are done", 2 * A_MINUTE, is_done);
    }
    // Nothing is merged for a question, so there is nothing to prove.
    export(&g, "question");
    let (end, text) = verify(&g, "question");
    assert_eq!(end, 1, "{text}");
    for says in [
        "NOT VERIFIED: ticket question in space acme-dev",
        "no valid merge record, so it proves nothing about the ticket",
        "Job 1 in realm pricing, done WITHOUT A MERGE: it is a question, and the answer is not \
         proven: What is sold?",
    ] {
        assert!(text.contains(says), "{says}: {text}");
    }

    let bundle = export(&g, TICKET);
    let (end, text) = verify(&g, TICKET);
    assert_eq!(end, 0, "{text}");
    the_books_are_right(&g);
    let root = evidence::read_root_key(&g.path("setup/root.pub.json")).unwrap();
    let keys = keys(&g);
    g.stop_actors();
    others_spoil_nothing(&mut g, &bundle);
    g.crash_hub();
    // Tickets are replayed like everything else: the log alone gives the same space.
    let replay = || g.ok_json(&["replay", "--database", "setup/hub/space.sqlite"]);
    let first = replay();
    assert_eq!(first["space_id"], "acme-dev");
    assert_eq!(first["report"]["differences"], json!([]), "{first}");
    assert!(first["report"]["rev"].as_u64().unwrap() >= bundle.exported.rev);
    // It only reads.
    assert_eq!(replay(), first);
    g.nothing_has_leaked();
    Finished {
        early,
        bundle,
        root,
        keys,
    }
}

/// Merge records and tests can be added by every merge actor, and nobody can take them away. Neither
/// one who works for the ticket, nor one who has nothing to do with it, can keep it from being
/// verified.
fn others_spoil_nothing(g: &mut Group, before: &Bundle) {
    g.repository("kiosk", SHOP);
    let repo = g.path("git/kiosk.git");
    let kiosk = format!("[[realms]]\nname = \"kiosk\"\nowner = \"cleo\"\nrepo = {repo:?}\n");
    g.append("space.toml", &kiosk);
    g.ok(&["reissue", "space.toml", "--dir", "setup"]);
    g.serve();
    g.ok(&["apply", "space.toml", "--dir", "setup"]);

    let tuple = |kind: &str, realm: &str| {
        let mut all = before.tuples.iter().map(|t| &t.tuple);
        let is = |t: &&mas_core::Tuple| t.kind == kind && t.get_str("realm") == Some(realm);
        all.find(is).unwrap().clone()
    };
    let shop = MergeRecord::from_tuple(&tuple(MergeRecord::KIND, SHOP)).unwrap();
    let mut left_out = Vec::new();
    let mut put = |by: &str, tuple: mas_core::Tuple| {
        let kind = tuple.kind.clone();
        let done = g.step(by, &Step::new().out(tuple));
        let id = done["outs"][0]["tuple"]["envelope"]["id"].clone();
        left_out.push(format!("left out {kind} tuple {id} "));
    };
    for (by, realm) in [("merge-pricing", PRICING), ("merge-kiosk", "kiosk")] {
        // For a job that there is not, and for one in another realm.
        for job in ["99", "1"] {
            let mut tests = Tests::from_tuple(&tuple(Tests::KIND, PRICING)).unwrap();
            (tests.realm, tests.job) = (realm.into(), job.into());
            put(by, tests.to_tuple("dev").unwrap());
        }
        // What stands beside the signature.
        let mut copy = shop.clone();
        copy.patch += 1;
        put(by, copy.to_tuple("dev").unwrap());
    }
    // One of its own, signed and announced, for work that nobody has asked it for.
    let mut own = shop.clone();
    own.realm = "kiosk".into();
    let mut says: mas_trust::MergeRecord = predicate(&own.envelope);
    says.realm = own.realm.clone();
    own.envelope = sign(says, &keys(g)["merge-kiosk"]);
    let mut intent = MergeIntent::from_tuple(&tuple(MergeIntent::KIND, SHOP)).unwrap();
    intent.realm = own.realm.clone();
    let announced = Step::new().out(intent.to_tuple("dev").unwrap());
    g.step("merge-kiosk", &announced);
    put("merge-kiosk", own.to_tuple("dev").unwrap());

    let (after, text) = export_and_say(g, TICKET);
    for line in &left_out {
        assert!(text.contains(line), "{line}: {text}");
    }
    assert_eq!(text.matches("left out").count(), left_out.len(), "{text}");
    // What the export has besides is about the new realm, not about the ticket.
    let news = after.tuples.iter().filter(|t| !before.tuples.contains(t));
    let news: Vec<_> = news.map(|t| &*t.tuple.kind).collect();
    assert_eq!(news, [TrustPolicy::KIND, Realm::KIND, Policy::KIND]);
    let (end, text) = verify(g, TICKET);
    assert_eq!(end, 0, "{text}");
}

/// Every run of an agent for a ticket is in the ledger, and no other.
fn the_books_are_right(g: &Group) {
    let books = |args: &[&str]| {
        let ledger = g.json("admin", &[&["ledger"], args].concat());
        let entries = ledger["entries"].as_array().unwrap().clone().into_iter();
        let of = |e: &Value, field: &str| e[field].as_str().unwrap().to_owned();
        let entries = entries.map(|e| (of(&e, "person"), of(&e, "realm"), e["runs"].clone()));
        entries.collect::<Vec<_>>()
    };
    let expected = |entries: &[(&str, &str, u32)]| {
        let entries = entries.iter();
        let entries = entries.map(|(p, r, runs)| ((*p).into(), (*r).into(), json!(runs)));
        entries.collect::<Vec<(String, String, Value)>>()
    };
    // Ann's agent had to stop once, as pricing had to do its part first.
    let all = [("ann", SHOP, 3), ("ben", PRICING, 2), ("cleo", PRICING, 2)];
    let of_ticket = [all[0], all[1], ("cleo", PRICING, 1)];
    assert_eq!(books(&[]), expected(&all));
    assert_eq!(books(&[TICKET]), expected(&of_ticket));
    assert_eq!(books(&["question"]), expected(&of_ticket[2..]));
    // The beginning of a name is not that name.
    let none = g.run("admin", &["ledger", "vouch"]);
    let says = "there is no ticket or contract vouch. ";
    assert_eq!(none.status.code(), Some(1), "{}", said(&none));
    assert!(said(&none).contains(says), "{}", said(&none));
}

#[test]
fn a_merge_for_a_ticket_can_be_checked_without_the_hub() {
    let report = Forger::new().report();
    assert_eq!(report.failures, Vec::<String>::new());
    assert!(report.verified && report.is_ticket, "{report}");
    let merges = report.merges.iter();
    let merges: Vec<_> = merges
        .map(|m| (&*m.target, &*m.realm, m.role, &*m.author, m.runs.len()))
        .collect();
    let expected = [
        ("2", PRICING, TaskRole::Code, "ben", 3),
        ("1", SHOP, TaskRole::Code, "ann", 3),
    ];
    assert_eq!(merges, expected);
    assert!(report.merges.iter().all(|m| m.delegation.is_none()));
    // The branch of pricing had moved on when the code was there, that of the shop had not.
    let moved = report.merges.iter();
    let moved = moved.map(|m| m.base != m.tests.as_ref().unwrap().base);
    assert_eq!(moved.collect::<Vec<_>>(), [true, false]);
    let tests = report.merges[1].tests.as_ref().unwrap();
    assert_eq!((&*tests.author, tests.runs.len()), ("ann", 1));
    assert_eq!(tests.runs[0].result, TestResult::Failed);
    assert_eq!(tests.made_to_pass.len(), 2, "{tests:?}");
    let ticket = report.ticket.as_ref().unwrap();
    let shown: Vec<_> = ticket.jobs.iter().map(|j| j.shown).collect();
    assert_eq!(shown, [Shown::Merge, Shown::Merge, Shown::NoMerge]);

    let text = report.to_string();
    let lines: Vec<_> = text.lines().collect();
    let verdict = "VERIFIED: 2 merges for ticket voucher in space acme-dev";
    assert_eq!((lines[0], *lines.last().unwrap()), (verdict, verdict));
    for says in [
        "No signature covers it, and that no job is missing is not shown.\n",
        "Ticket voucher, done: Customers can use a voucher\n",
        "Job 1 in realm shop, done, with the merge below: Customers can use a voucher\n",
        "Job 3 in realm pricing, done WITHOUT A MERGE: it is a question, and the answer is not \
         proven: Which vouchers are there?\n",
        "\nJob 1:\n",
        "FAILED the tests with those written for the ticket",
        "PASSED the tests with those written for the ticket",
        "PASSED the tests it had before the patch",
        "test_voucher.VoucherTest.test_pricing_is_told_the_code",
        "the tests failed without the change and pass with it.\n",
        "That the tests say what the ticket asks for.",
        "Answers. What an agent has found out is its own word.",
    ] {
        assert!(text.contains(says), "{says}: {text}");
    }
    assert!(!text.contains("contract"), "{text}");
    for limit in &TICKET_LIMITS {
        assert!(text.contains(limit), "{limit}: {text}");
    }
    // What is only about contracts is left out, and nothing else.
    let missing = LIMITS.into_iter().filter(|limit| !text.contains(limit));
    assert_eq!(missing.collect::<Vec<_>>(), [LIMITS[3], LIMITS[4]]);
}

/// Work goes on while somebody exports.
#[test]
fn jobs_that_are_not_done_are_named() {
    let f = finished();
    let report = evidence::verify(&f.early, &f.root);
    assert_eq!(report.failures, Vec::<String>::new());
    assert!(report.verified);
    let ticket = report.ticket.as_ref().unwrap();
    let shown: Vec<_> = ticket.jobs.iter().map(|j| j.shown).collect();
    assert_eq!(shown, [Shown::NotDone, Shown::Merge, Shown::NotDone]);
    let text = report.to_string();
    let verdict =
        "VERIFIED: 1 merge for ticket voucher in space acme-dev. NOT DONE: 2 of its 3 jobs";
    assert_eq!(text.lines().next(), Some(verdict));
    assert_eq!(text.lines().last(), Some(verdict));
    for says in [
        "Ticket voucher, open: ",
        "Job 1 in realm shop, NOT DONE, waiting for 2, 3: ",
        "Job 2 in realm pricing, done, with the merge below: ",
        "Job 3 in realm pricing, NOT DONE, open: ",
    ] {
        assert!(text.contains(says), "{says}: {text}");
    }
}

// --- what somebody could do to a bundle -----------------------------------------------------------

/// A copy of the bundle to tamper with, and the keys of everybody to sign with.
struct Forger {
    b: Bundle,
}

impl Forger {
    fn new() -> Self {
        let b = finished().bundle.clone();
        Forger { b }
    }

    fn report(&self) -> Report {
        // As a file, and with nothing else at hand.
        let bundle = Bundle::from_json(&self.b.to_json().unwrap()).unwrap();
        evidence::verify(&bundle, &finished().root)
    }

    /// The bundle is refused for this reason, and the text says so first and last.
    fn is_refused(&self, why: &str) {
        let report = self.report();
        let text = report.to_string();
        assert!(!report.verified, "{why}: {text}");
        assert!(
            report.failures.iter().any(|f| f.contains(why)),
            "{why}: {text}"
        );
        for line in [text.lines().next(), text.lines().last()] {
            assert_eq!(line, Some("NOT VERIFIED: ticket voucher in space acme-dev"));
        }
        assert!(!text.contains("What this proves"), "{text}");
    }

    /// Where the only tuple of a kind is that is such.
    fn at<T: Kind>(&self, is: impl Fn(&Typed<T>) -> bool) -> (usize, Typed<T>) {
        let all = self.b.tuples.iter().enumerate();
        let all = all.filter(|(_, t)| t.tuple.kind == T::KIND);
        let all = all.map(|(at, t)| (at, Typed::<T>::try_from(t.clone()).unwrap()));
        let mut found: Vec<_> = all.filter(|(_, t)| is(t)).collect();
        assert_eq!(found.len(), 1, "{}", T::KIND);
        found.remove(0)
    }

    fn remove<T: Kind>(&mut self, is: impl Fn(&Typed<T>) -> bool) {
        let (at, _) = self.at(is);
        self.b.tuples.remove(at);
    }

    /// Replaces what a tuple says, but not what the hub says of it.
    fn change<T: Kind>(&mut self, is: impl Fn(&Typed<T>) -> bool, change: impl Fn(&mut T)) {
        let (at, mut typed) = self.at(is);
        change(&mut typed.item);
        self.b.tuples[at].tuple = typed.item.to_tuple(&typed.space).unwrap();
    }

    /// Adds a tuple that the hub is to have seen after all others, or `at` a revision.
    fn add<T: Kind>(&mut self, item: &T, (author, role): (&str, &str), rev: Option<u64>) {
        let last = self.b.tuples.iter().map(Stored::id).max().unwrap();
        let mut stored = self.b.tuples[0].clone();
        stored.tuple = item.to_tuple("dev").unwrap();
        stored.envelope.id = last + 1;
        stored.envelope.rev = rev.unwrap_or(self.b.exported.rev + 1);
        stored.envelope.author = author.into();
        stored.envelope.role = role.into();
        stored.envelope.owner = author.split_once('-').map(|(_, name)| name.into());
        self.b.tuples.push(stored);
    }

    /// Has the runner say something else about a run for the tests or the code of job 1, in the
    /// shop, and the merge actor decide on it.
    fn sign_run(
        &mut self,
        role: TaskRole,
        phase: Phase,
        change: impl Fn(&mut String, &mut TestExecution),
    ) {
        let is = |e: &Typed<Evidence>| is_of_shop(e, role, phase);
        let (at, mut e) = self.at(is);
        let mut says: TestExecution = predicate(&e.item.envelope);
        let mut commit = e.request.subject.to_string();
        change(&mut commit, &mut says);
        let statement = Statement::test_execution(SHOP, &commit, says.clone());
        let before = e.item.statement.clone();
        // The tuple goes with it, so that nothing else is wrong.
        e.item.envelope = sign_statement(&statement, key("runner")).unwrap();
        e.item.statement = statement.digest().unwrap();
        e.item.result = says.result;
        e.item.request.subject = CommitId::new(commit).unwrap();
        e.item.request.base = CommitId::new(says.base.commit).unwrap();
        e.item.request.fixture = says.fixture;
        e.item.request.contract = says.lineage.contract;
        e.item.request.target = says.lineage.target;
        let from = says.tests.source_commit.unwrap();
        e.item.request.tests_from = CommitId::new(from).unwrap();
        self.b.tuples[at].tuple = e.item.to_tuple(&e.space).unwrap();
        let after = e.item.statement;
        self.decide(role, |named| {
            let at = named.iter().position(|d| *d == before).unwrap();
            named[at] = after.clone();
        });
    }

    /// Has the shop's merge actor sign that the tests or the code of job 1 are right, by other
    /// evidence.
    fn decide(&mut self, role: TaskRole, change: impl Fn(&mut Vec<Digest>)) {
        let candidate = match role {
            TaskRole::Test => self.at(|t: &Typed<Tests>| t.realm == SHOP).1.item.commit,
            _ => {
                let record = self.at(|r: &Typed<MergeRecord>| r.realm == SHOP).1;
                record.item.candidate
            }
        };
        let is = |v: &Typed<Verdict>| v.subject == candidate;
        let (at, mut v) = self.at(is);
        let mut says: mas_trust::Verdict = predicate(&v.item.envelope);
        let lines = v.evaluation["lines"].as_array().unwrap().iter();
        let named = lines.filter_map(|l| l["outcome"]["statements"].as_array());
        let named = named.flatten().map(|d| from_value(d.clone()).unwrap());
        let mut named: Vec<Digest> = named.collect();
        change(&mut named);
        says.bundle_digest = bundle_digest(&named);
        v.item.evaluation = json!({ "lines": [{ "outcome": { "statements": named } }] });
        v.item.envelope = sign(says, key("merge-shop"));
        self.b.tuples[at].tuple = v.item.to_tuple(&v.space).unwrap();
    }

    /// Has ann put another policy of the shop in the place of her first one, or beside it. Then the
    /// merge actor goes by it, if it `follows`.
    fn policy(&mut self, beside: bool, follows: bool, change: impl Fn(&mut mas_trust::Policy)) {
        let (at, old) = self.at::<Policy>(|p| p.realm == SHOP);
        let mut policy: mas_trust::Policy = predicate(&old.item.envelope);
        policy.version += u64::from(beside);
        change(&mut policy);
        let new = Policy::sign(&policy, key("owner-ann")).unwrap();
        match beside {
            true => self.add(&new, ("owner-ann", "owner"), Some(old.envelope.rev)),
            false => self.b.tuples[at].tuple = new.to_tuple("dev").unwrap(),
        }
        if !follows {
            return;
        }
        for t in &mut self.b.tuples {
            if t.tuple.kind != Verdict::KIND || t.tuple.get_str("realm") != Some(SHOP) {
                continue;
            }
            let mut v = Verdict::from_tuple(&t.tuple).unwrap();
            let mut says: mas_trust::Verdict = predicate(&v.envelope);
            says.policy_digest = policy.digest().unwrap();
            v.envelope = sign(says, key("merge-shop"));
            t.tuple = v.to_tuple("dev").unwrap();
        }
    }
}

fn key(name: &str) -> &'static KeyPair {
    &finished().keys[name]
}

fn sign<P: Predicate>(predicate: P, key: &KeyPair) -> DsseEnvelope {
    sign_statement(&Statement::new(predicate).unwrap(), key).unwrap()
}

/// What is signed in an envelope.
fn predicate<P: DeserializeOwned>(envelope: &DsseEnvelope) -> P {
    let payload = envelope.payload_bytes().unwrap();
    let mut statement: Value = serde_json::from_slice(&payload).unwrap();
    from_value(statement["predicate"].take()).unwrap()
}

fn is_of_shop(e: &Evidence, role: TaskRole, phase: Phase) -> bool {
    (&*e.request.realm, e.request.role, e.request.phase) == (SHOP, role, phase)
}

type Tamper = fn(&mut Forger);

fn all_are_refused(cases: &[(&str, Tamper, &str)]) {
    for (what, tamper, why) in cases {
        println!("{what}");
        let mut f = Forger::new();
        tamper(&mut f);
        f.is_refused(why);
    }
}

/// Everything of a kind is gone, in both realms.
#[test]
fn evidence_for_a_ticket_with_a_gap_is_not_accepted() {
    let without = |gone: &dyn Fn(&Stored) -> bool| {
        let mut f = Forger::new();
        let before = f.b.tuples.len();
        f.b.tuples.retain(|t| !gone(t));
        assert!(f.b.tuples.len() < before);
        f.report()
    };
    for phase in ["control", "green", "regression"] {
        let report = without(&|t: &Stored| {
            let is = |field, value| t.tuple.get_str(field) == Some(value);
            t.tuple.kind == Evidence::KIND && is("role", "code") && is("phase", phase)
        });
        assert!(!report.verified, "{phase}: {report}");
        assert!(report.merges.is_empty(), "{phase}: {report}");
        assert!(report.failures[0].contains("does not have the evidence"));
    }
    for (kind, says) in [
        ("patch", "does not have its signed patch"),
        ("verdict", "no positive verdict"),
        ("policy", "does not have the policy"),
        ("test-kit", "does not have the test kit"),
        ("merge-record", "no valid merge record"),
    ] {
        let report = without(&|t| t.tuple.kind == kind);
        assert!(!report.verified, "{kind}");
        assert!(report.merges.is_empty(), "{kind}: {report}");
        assert!(report.failures.iter().any(|f| f.contains(says)), "{report}");
    }
    // Another ticket's.
    let mut f = Forger::new();
    f.b.contract = "other".into();
    let report = f.report();
    assert!(!report.verified);
    assert!(report.failures[0].contains("it is about voucher"));
    // What is written beside the signature counts for nothing.
    let mut f = Forger::new();
    for t in &mut f.b.tuples {
        if t.tuple.kind == Evidence::KIND {
            t.tuple.fields.insert("result".into(), "PASSED".into());
        }
    }
    assert!(!f.report().verified);
}

#[test]
fn nothing_can_be_left_out() {
    let whole = Forger::new();
    let mut tried = 0;
    for at in 0..whole.b.tuples.len() {
        let mut f = Forger::new();
        let gone = f.b.tuples.remove(at);
        // That says where the repositories are, which is not looked at.
        if gone.tuple.kind == Realm::KIND {
            continue;
        }
        let report = f.report();
        assert!(!report.verified, "{:?}: {report}", gone.tuple);
        tried += 1;
    }
    // Per merge: two patches, four runs, two verdicts, tests, intent and record.
    assert!(tried > 2 * 11, "{tried}");

    all_are_refused(&[
        (
            "the run that shows that the tests failed",
            |f| f.remove(|e: &Typed<Evidence>| is_of_shop(e, TaskRole::Code, Phase::Control)),
            "the bundle does not have the evidence sha256:",
        ),
        (
            "the run with the code",
            |f| f.remove(|e: &Typed<Evidence>| is_of_shop(e, TaskRole::Code, Phase::Green)),
            "the bundle does not have the evidence sha256:",
        ),
        (
            "the run of the tests that were there",
            |f| {
                let is = |e: &Typed<Evidence>| is_of_shop(e, TaskRole::Code, Phase::Regression);
                f.remove(is);
            },
            "the bundle does not have the evidence sha256:",
        ),
        (
            "the run by which the tests were accepted",
            |f| f.remove(|e: &Typed<Evidence>| is_of_shop(e, TaskRole::Test, Phase::Control)),
            "the tests that its code was written for: the bundle does not have the evidence sha256:",
        ),
        (
            "the patch with the code",
            |f| f.remove(|p: &Typed<Patch>| (&*p.realm, p.role) == (SHOP, TaskRole::Code)),
            "the bundle does not have its signed patch",
        ),
        (
            "the patch with the tests",
            |f| f.remove(|p: &Typed<Patch>| (&*p.realm, p.role) == (SHOP, TaskRole::Test)),
            "the bundle does not have their signed patch",
        ),
        (
            "the tests",
            |f| f.remove(|t: &Typed<Tests>| t.realm == SHOP),
            "the bundle does not have the tests that its code was written for",
        ),
        (
            "the policy",
            |f| f.remove(|p: &Typed<Policy>| p.realm == SHOP),
            "the bundle does not have the policy sha256:",
        ),
        (
            "the merge intent",
            |f| f.remove(|i: &Typed<MergeIntent>| i.realm == SHOP),
            "the bundle does not have the merge intent that announced it",
        ),
        (
            "a merge, though its job is there",
            |f| f.remove(|r: &Typed<MergeRecord>| r.realm == SHOP),
            "but the bundle has no valid record of that merge",
        ),
        (
            "the ticket",
            |f| f.remove(|_: &Typed<Ticket>| true),
            "the bundle does not have the ticket",
        ),
    ]);
    let mut f = Forger::new();
    f.b.tuples.retain(|t| t.tuple.kind != Verdict::KIND);
    f.is_refused("the bundle has no positive verdict on this commit from before the merge");
    let mut f = Forger::new();
    f.b.tuples.retain(|t| t.tuple.kind != "test-kit");
    f.is_refused("the bundle does not have the test kit sha256:");
}

/// Whoever hides a job well enough is not found out. The report does not say that there are no
/// others.
#[test]
fn a_hidden_job_is_missed_or_nothing_is_said_about_it() {
    // The others name it, or it leaves a gap.
    for job in ["1", "2", "3"] {
        let mut f = Forger::new();
        f.remove(|j: &Typed<Job>| j.job == job);
        f.is_refused(&format!(
            "jobs of the ticket are missing in the bundle: {job}"
        ));
    }
    let mut f = Forger::new();
    f.change(|j: &Typed<Job>| j.job == "1", |j: &mut Job| j.needs.clear());
    f.b.tuples
        .retain(|t| t.tuple.get_str("realm") != Some(PRICING) || t.tuple.kind == "policy");
    let report = f.report();
    assert!(report.verified, "{report}");
    let text = report.to_string();
    assert!(text.starts_with("VERIFIED: 1 merge for ticket voucher in space acme-dev\n"));
    let on_jobs = "that no job is missing is not shown";
    let limit = "A bundle from which somebody has removed a job can look the same.";
    for says in [on_jobs, limit, "Ticket voucher, done: "] {
        assert!(text.contains(says), "{says}: {text}");
    }
    for claim in [
        "complete",
        "all jobs",
        "all its jobs",
        "all of its jobs",
        "every job",
    ] {
        assert!(!text.contains(claim), "{claim}: {text}");
    }
    // A gap stays one, whatever the others say.
    f.change(
        |j: &Typed<Job>| j.job == "1",
        |j: &mut Job| j.job = "3".into(),
    );
    f.is_refused("jobs of the ticket are missing in the bundle: 1, 2");
}

/// Without any key. What stands beside a signature counts for nothing.
#[test]
fn what_is_written_beside_the_signatures_is_not_believed() {
    all_are_refused(&[
        (
            "a failed run is made to look like a success",
            |f| {
                let is = |e: &Typed<Evidence>| is_of_shop(e, TaskRole::Code, Phase::Control);
                f.change(is, |e: &mut Evidence| e.result = TestResult::Passed);
            },
            "field \"result\" disagrees with the signed statement",
        ),
        (
            "the tests are said to be those from before",
            |f| {
                let is = |e: &Typed<Evidence>| is_of_shop(e, TaskRole::Code, Phase::Control);
                f.change(is, |e: &mut Evidence| {
                    e.request.tests_from = e.request.base.clone();
                });
            },
            "is said to have the tests of ",
        ),
        (
            "a run is said to be for the tests alone",
            |f| {
                let is = |e: &Typed<Evidence>| is_of_shop(e, TaskRole::Code, Phase::Control);
                f.change(is, |e: &mut Evidence| e.request.role = TaskRole::Test);
            },
            "is said to be for role Test, not Code",
        ),
        (
            "a run is said to be asked for by another policy",
            |f| {
                let is = |e: &Typed<Evidence>| is_of_shop(e, TaskRole::Code, Phase::Green);
                f.change(is, |e: &mut Evidence| e.request.policy = None);
            },
            "by another policy than it is signed for",
        ),
        (
            "the merge is said to be one of tests",
            |f| {
                let is = |r: &Typed<MergeRecord>| r.realm == SHOP;
                f.change(is, |r: &mut MergeRecord| r.role = TaskRole::Test);
            },
            "field \"role\" disagrees with the signed statement",
        ),
        (
            "the patch with the tests is said to have the code",
            |f| {
                f.remove(|p: &Typed<Patch>| (&*p.realm, p.role) == (SHOP, TaskRole::Code));
                let is = |p: &Typed<Patch>| p.realm == SHOP;
                f.change(is, |p: &mut Patch| p.role = TaskRole::Code);
            },
            "field \"task\" disagrees with the signed statement",
        ),
        (
            "the merge is said to be for the other job",
            |f| {
                let is = |r: &Typed<MergeRecord>| r.realm == SHOP;
                f.change(is, |r: &mut MergeRecord| r.target = "2".into());
            },
            "field \"target\" disagrees with the signed statement",
        ),
        (
            "the evidence of the other job stands in for one that is missing",
            |f| {
                let is = |e: &Typed<Evidence>| is_of_shop(e, TaskRole::Code, Phase::Regression);
                let (at, _) = f.at(is);
                let other = |e: &Typed<Evidence>| {
                    (&*e.request.realm, e.request.phase) == (PRICING, Phase::Regression)
                };
                let other = f.at(other).1.item.to_tuple("dev").unwrap();
                f.b.tuples[at].tuple = other;
            },
            "the bundle does not have the evidence sha256:",
        ),
        (
            "the verdict is said to rest on less",
            |f| {
                let candidate = f
                    .at(|r: &Typed<MergeRecord>| r.realm == SHOP)
                    .1
                    .item
                    .candidate;
                f.change(
                    |v: &Typed<Verdict>| v.subject == candidate,
                    |v: &mut Verdict| {
                        let lines = v.evaluation["lines"].as_array_mut().unwrap();
                        lines.retain(|l| l["line"]["phase"] != "regression");
                    },
                );
            },
            "the evidence listed with the verdict is not what the verdict signed",
        ),
        (
            "the tests are said to have been accepted by nothing",
            |f| {
                let commit = f.at(|t: &Typed<Tests>| t.realm == SHOP).1.item.commit;
                let is = |v: &Typed<Verdict>| v.subject == commit;
                f.change(is, |v: &mut Verdict| v.evaluation = json!({}));
            },
            "for: the evidence listed with the verdict is not what the verdict signed",
        ),
        (
            "the tests are by somebody else",
            |f| {
                let is = |t: &Typed<Tests>| t.realm == SHOP;
                f.change(is, |t: &mut Tests| t.author = "cleo".into());
            },
            "the bundle does not have their signed patch",
        ),
        (
            "other tests were accepted",
            |f| {
                let other = f.at(|t: &Typed<Tests>| t.realm == PRICING).1.item;
                let is = |t: &Typed<Tests>| t.realm == SHOP;
                f.change(is, |t: &mut Tests| t.diff = other.diff.clone());
            },
            "the bundle does not have their signed patch",
        ),
        (
            "the merge actor of another realm accepted the tests",
            |f| {
                let (at, _) = f.at(|t: &Typed<Tests>| t.realm == SHOP);
                f.b.tuples[at].envelope.author = "merge-pricing".into();
            },
            "the bundle does not have the tests that its code was written for",
        ),
        (
            "an agent has written a job",
            |f| {
                let (at, _) = f.at(|j: &Typed<Job>| j.job == "3");
                f.b.tuples[at].envelope.role = "agent".into();
            },
            "only the flow rules write jobs",
        ),
        (
            "there are two of a job",
            |f| {
                let mut job = f.at(|j: &Typed<Job>| j.job == "3").1.item;
                job.state = JobState::Dropped;
                f.add(&job, ("flow", "flow"), None);
            },
            "there are two jobs 3",
        ),
        (
            "a job has another merge than is shown",
            |f| {
                f.change(
                    |j: &Typed<Job>| j.job == "1",
                    |j: &mut Job| {
                        let result = j.result.as_mut().unwrap();
                        result.commit = Some(CommitId::new("ab".repeat(20)).unwrap());
                    },
                );
            },
            "but the bundle has no valid record of that merge",
        ),
        (
            "a job is in another realm than its merge",
            |f| {
                let is = |j: &Typed<Job>| j.job == "2";
                f.change(is, |j: &mut Job| j.realm = SHOP.into());
            },
            "job 2 is in realm shop, but the merge of ",
        ),
    ]);
    // Another ticket's.
    let mut f = Forger::new();
    f.b.contract = "other".into();
    let report = f.report();
    assert!(!report.verified);
    let failures = report.failures.join("\n");
    for why in [
        "it is about voucher",
        "it is not about this ticket",
        "does not have the ticket",
    ] {
        assert!(failures.contains(why), "{why}: {failures}");
    }
}

/// A runner or a merge actor signs what is not so, or an owner publishes other rules. The policy is
/// evaluated again, for the commits that the merge was signed for.
#[test]
fn a_signature_alone_does_not_make_it_right() {
    let mut f = Forger::new();
    // By itself, signing again changes nothing.
    f.sign_run(TaskRole::Code, Phase::Green, |_, _| ());
    f.sign_run(TaskRole::Test, Phase::Control, |_, _| ());
    f.policy(false, true, |_| ());
    assert_eq!(f.report().failures, Vec::<String>::new());

    all_are_refused(&[
        (
            "the merge actor of another realm records a merge",
            |f| {
                let is = |r: &Typed<MergeRecord>| r.realm == SHOP;
                f.change(is, |r: &mut MergeRecord| {
                    let says: mas_trust::MergeRecord = predicate(&r.envelope);
                    r.envelope = sign(says, key("merge-pricing"));
                });
            },
            "key has no authority over realm \"shop\"",
        ),
        (
            "a merge of tests alone",
            |f| {
                let is = |r: &Typed<MergeRecord>| r.realm == SHOP;
                f.change(is, |r: &mut MergeRecord| {
                    let mut says: mas_trust::MergeRecord = predicate(&r.envelope);
                    says.role = TaskRole::Test;
                    r.role = TaskRole::Test;
                    r.envelope = sign(says, key("merge-shop"));
                });
            },
            "nothing is merged for a patch of role Test",
        ),
        (
            "a run for the other job",
            |f| {
                f.sign_run(TaskRole::Code, Phase::Control, |_, run| {
                    run.lineage.target = "2".into()
                })
            },
            "evidence is for contract \"voucher\" target \"2\"",
        ),
        (
            "a run for another ticket",
            |f| {
                f.sign_run(TaskRole::Code, Phase::Green, |_, run| {
                    run.lineage.contract = "other".into()
                })
            },
            "evidence is for contract \"other\" target \"1\"",
        ),
        (
            "tests from before in the run that is to show that the new ones fail",
            |f| {
                f.sign_run(TaskRole::Code, Phase::Control, |_, run| {
                    run.tests.source_commit = Some(run.base.commit.clone());
                });
            },
            "not from candidate",
        ),
        (
            "the new tests in the run of those from before",
            |f| {
                f.sign_run(TaskRole::Code, Phase::Regression, |commit, run| {
                    run.tests.source_commit = Some(commit.clone());
                });
            },
            "not from base",
        ),
        (
            "a green run of another commit",
            |f| {
                f.sign_run(TaskRole::Code, Phase::Green, |commit, run| {
                    *commit = "ab".repeat(20);
                    run.tests.source_commit = Some(commit.clone());
                });
            },
            "tested commit is \"abababab",
        ),
        (
            "a run for another head of the branch",
            |f| {
                f.sign_run(TaskRole::Code, Phase::Green, |_, run| {
                    run.base.commit = "ab".repeat(20)
                })
            },
            "base commit is \"abababab",
        ),
        (
            "tests that passed without the code",
            |f| {
                f.sign_run(TaskRole::Code, Phase::Control, |_, run| {
                    run.result = TestResult::Passed;
                    run.runs.passed = run.runs.n;
                    run.passed_tests.append(&mut run.failed_tests);
                });
            },
            "result is PASSED, expected FAILED",
        ),
        (
            "tests that had passed when they were accepted",
            |f| {
                f.sign_run(TaskRole::Test, Phase::Control, |_, run| {
                    run.result = TestResult::Passed;
                    run.runs.passed = run.runs.n;
                    run.passed_tests.append(&mut run.failed_tests);
                });
            },
            "the tests that its code was written for: the evidence does not satisfy the policy: ",
        ),
        (
            "a test that failed before and is not among those that pass",
            |f| {
                f.sign_run(TaskRole::Code, Phase::Green, |_, run| {
                    let mut tests = run.passed_tests.iter_mut();
                    let test = tests.find(|t| t.contains("told_the_code")).unwrap();
                    *test = "another".into();
                });
            },
            "not passed by green run",
        ),
        (
            "a test from before that is not run next to the new ones",
            |f| {
                f.sign_run(TaskRole::Code, Phase::Green, |_, run| {
                    let tests = &mut run.passed_tests;
                    let old = tests.iter().position(|t| t.contains("test_receipt"));
                    tests.remove(old.unwrap());
                    // As with load_tests, by which the runner does not know that it is there.
                    run.non_vacuity.declared -= 1;
                    run.non_vacuity.executed -= 1;
                });
            },
            "but not next to its own tests: ",
        ),
        (
            "a run with a provider",
            |f| {
                f.sign_run(TaskRole::Code, Phase::Green, |commit, run| {
                    run.fixture = Some(FixtureRun {
                        realm: PRICING.into(),
                        commit: commit.clone(),
                        old_path: OnOff::On,
                    });
                });
            },
            "there is none in work for a ticket",
        ),
        (
            "a decision without the tests from before",
            |f| {
                let is = |e: &Typed<Evidence>| is_of_shop(e, TaskRole::Code, Phase::Regression);
                let regression = f.at(is).1.item.statement;
                f.decide(TaskRole::Code, |named| named.retain(|d| *d != regression));
            },
            "Regression: ",
        ),
        (
            "a run that an agent has signed",
            |f| {
                let is = |e: &Typed<Evidence>| is_of_shop(e, TaskRole::Code, Phase::Green);
                f.change(is, |e: &mut Evidence| {
                    e.envelope.signatures.clear();
                    e.envelope.add_signature(key("agent-ann")).unwrap();
                });
            },
            "no acceptable signature",
        ),
        (
            "a policy that is out of date",
            |f| f.policy(true, false, |_| ()),
            "made by version 1 of the policy, but version 2 was in force by then",
        ),
        (
            "a policy that does not ask whether the tests fail without the code",
            |f| {
                f.policy(false, true, |p| {
                    p.require.retain(|l| l.phase != Phase::Control)
                })
            },
            "no control line of the policy for code says that the tests have to fail",
        ),
        (
            "a policy that asks for more",
            |f| {
                f.policy(false, true, |p| {
                    let green = |l: &&mut mas_trust::RequireLine| l.phase == Phase::Green;
                    p.require
                        .iter_mut()
                        .filter(green)
                        .for_each(|l| l.min_runs += 5);
                });
            },
            "runs, at least",
        ),
        (
            "an author whom the realm does not accept",
            |f| f.policy(false, true, |p| p.patch_from = vec!["cleo".into()]),
            "its author ann is neither named by the policy nor covered by a delegation",
        ),
    ]);
}

/// The shop takes work from ann only. A delegation is about the change of a contract, also if it
/// names the ticket.
#[test]
fn neither_code_nor_tests_can_come_from_a_stranger() {
    for role in [TaskRole::Code, TaskRole::Test] {
        let mut f = Forger::new();
        let is = |p: &Typed<Patch>| (&*p.realm, p.role) == (SHOP, role);
        f.change(is, |p: &mut Patch| {
            let mut says: mas_trust::Patch = predicate(&p.envelope);
            says.author = "cleo".into();
            p.author = "cleo".into();
            p.envelope = sign(says, key("agent-cleo"));
        });
        if role == TaskRole::Test {
            let is = |t: &Typed<Tests>| t.realm == SHOP;
            f.change(is, |t: &mut Tests| t.author = "cleo".into());
        }
        let says = mas_trust::Delegation {
            audience: Audience::new("acme-dev"),
            realm: SHOP.into(),
            grantee: "cleo".into(),
            contract: TICKET.into(),
            paths: vec!["**".into()],
            expires_at: chrono::DateTime::from_timestamp(4_000_000_000, 0).unwrap(),
        };
        let delegation = Delegation {
            realm: SHOP.into(),
            grantee: "cleo".into(),
            contract: TICKET.into(),
            envelope: sign(says, key("owner-ann")),
        };
        let rev = f.at(|p: &Typed<Policy>| p.realm == SHOP).1.envelope.rev;
        f.add(&delegation, ("owner-ann", "owner"), Some(rev));
        f.is_refused("its author cleo is neither named by the policy nor covered by a delegation");
    }
}

/// The key of the shop's merge actor was stolen. With its next one the actor has judged the merge
/// again and put it on record, but it does not do so for the tests, as nothing rests on that.
#[test]
fn a_merge_judged_again_with_another_key_counts() {
    let mut f = Forger::new();
    let new = KeyPair::from_seed([7; 32]);
    let (_, trust) = f.at(|_: &Typed<TrustPolicy>| true);
    let mut trust: mas_trust::TrustPolicy = predicate(&trust.item.envelope);
    trust.version += 1;
    let next = TrustedKey::new(new.public(), Role::MergeActor, "merge-shop", &[SHOP]);
    trust.keys.push(next);
    trust.revoked.push(Revocation {
        key_id: key("merge-shop").key_id(),
        distrust_from_rev: 1,
    });
    let trust = TrustPolicy {
        version: trust.version,
        envelope: sign(trust, key("root")),
    };
    let actor = ("merge-shop", "merge-actor");
    let rev = f.b.exported.rev;
    f.add(&trust, ("admin", "admin"), Some(rev + 1));
    f.is_refused("no acceptable signature");

    let mut record = f.at(|r: &Typed<MergeRecord>| r.realm == SHOP).1.item;
    let mut verdict = f
        .at(|v: &Typed<Verdict>| v.subject == record.candidate)
        .1
        .item;
    // An export leaves out what does not count any more.
    f.b.tuples.retain(|t| {
        let of_actor = [Verdict::KIND, MergeRecord::KIND].contains(&&*t.tuple.kind);
        !of_actor || t.tuple.get_str("realm") != Some(SHOP)
    });
    f.is_refused("job 1 is done with ");
    verdict.envelope = sign(predicate::<mas_trust::Verdict>(&verdict.envelope), &new);
    f.add(&verdict, actor, Some(rev + 2));
    record.envelope = sign(predicate::<mas_trust::MergeRecord>(&record.envelope), &new);
    f.add(&record, actor, Some(rev + 3));
    let report = f.report();
    assert_eq!(report.failures, Vec::<String>::new());
    let merge = report.merges.iter().find(|m| m.realm == SHOP).unwrap();
    let tests = merge.tests.as_ref().unwrap();
    assert_eq!((&*tests.author, tests.runs.len()), ("ann", 0));
    let text = report.to_string();
    assert!(
        text.contains("The key they were accepted with has been revoked"),
        "{text}"
    );
    // Who wrote them still matters.
    f.remove(|p: &Typed<Patch>| (&*p.realm, p.role) == (SHOP, TaskRole::Test));
    f.is_refused("the bundle does not have their signed patch");
}

#[test]
fn a_policy_that_lets_tests_change_is_told() {
    let mut f = Forger::new();
    let is = |e: &Typed<Evidence>| is_of_shop(e, TaskRole::Code, Phase::Regression);
    let regression = f.at(is).1.item.statement;
    f.policy(false, true, |p| {
        p.require.retain(|l| l.phase != Phase::Regression)
    });
    f.decide(TaskRole::Code, |named| named.retain(|d| *d != regression));
    let report = f.report();
    assert_eq!(report.failures, Vec::<String>::new());
    let says = "the policy does not ask whether the tests from before still pass";
    assert_eq!(report.to_string().matches(says).count(), 1, "{report}");
}

/// A record can be put up again by anybody, and is still one merge.
#[test]
fn a_merge_is_counted_once() {
    let mut f = Forger::new();
    let record = f.at(|r: &Typed<MergeRecord>| r.realm == SHOP).1.item;
    f.add(&record, ("merge-pricing", "merge-actor"), None);
    let report = f.report();
    assert!(report.verified, "{report}");
    assert_eq!(report.merges.len(), 2);
}

/// The fields `patch` and `task` of a record are not signed, so anybody can put it up again with
/// others. That says nothing against the merge.
#[test]
fn a_spoilt_copy_of_a_record_does_not_count() {
    let copy = |f: &Forger| {
        let mut record = f.at(|r: &Typed<MergeRecord>| r.realm == SHOP).1.item;
        record.patch += 1;
        record
    };
    let stranger = ("merge-pricing", "merge-actor");
    let mut f = Forger::new();
    f.add(&copy(&f), stranger, None);
    let report = f.report();
    assert_eq!(report.failures, Vec::<String>::new());
    assert_eq!(report.merges.len(), 2, "{report}");
    // It does not help one that has nothing else.
    f.b.tuples.retain(|t| {
        let theirs = t.envelope.author == stranger.0;
        t.tuple.kind != MergeRecord::KIND || t.tuple.get_str("realm") != Some(SHOP) || theirs
    });
    f.is_refused("the bundle does not have the merge intent that announced it");

    // Nor does it stand in for a run that is missing.
    let mut f = Forger::new();
    f.add(&copy(&f), stranger, None);
    f.remove(|e: &Typed<Evidence>| is_of_shop(e, TaskRole::Code, Phase::Green));
    f.is_refused("the bundle does not have the evidence sha256:");
    assert_eq!(f.report().merges.len(), 1);
}

/// What is wrong with a record stays wrong if somebody puts the same up again later, when there is
/// more that speaks for it.
#[test]
fn a_later_copy_of_a_record_does_not_mend_it() {
    let mut f = Forger::new();
    let (_, record) = f.at(|r: &Typed<MergeRecord>| r.realm == SHOP);
    let is = |v: &Typed<Verdict>| v.subject == record.candidate;
    let (at, _) = f.at(is);
    f.b.tuples[at].envelope.rev = record.envelope.rev + 1;
    let why = "the bundle has no positive verdict on this commit from before the merge";
    f.is_refused(why);
    f.add(&record.item, ("merge-pricing", "merge-actor"), None);
    f.is_refused(why);
    assert_eq!(f.report().merges.len(), 2, "the copy by itself would do");
}

/// Another commit is another statement, whoever signed it and whatever verifies beside it.
#[test]
fn a_record_of_something_else_is_not_forgiven() {
    let mut f = Forger::new();
    let mut record = f.at(|r: &Typed<MergeRecord>| r.realm == SHOP).1.item;
    let mut says: mas_trust::MergeRecord = predicate(&record.envelope);
    says.candidate = "ab".repeat(20);
    record.candidate = CommitId::new(says.candidate.clone()).unwrap();
    record.envelope = sign(says, key("merge-shop"));
    f.add(&record, ("merge-shop", "merge-actor"), None);
    f.is_refused("the bundle does not have the merge intent that announced it");
}

/// The merge actor of a realm that has no job in the ticket cannot invent one. If the realm has
/// one, its tests still show that a job is gone.
#[test]
fn tests_tell_of_a_missing_job_only_if_the_realm_is_in_the_ticket() {
    let with_tests_of = |realm: &str| {
        let mut f = Forger::new();
        let mut tests = f.at(|t: &Typed<Tests>| t.realm == PRICING).1.item;
        (tests.realm, tests.job) = (realm.into(), "99".into());
        f.add(&tests, (&format!("merge-{realm}"), "merge-actor"), None);
        f
    };
    let report = with_tests_of("kiosk").report();
    assert_eq!(report.failures, Vec::<String>::new());
    with_tests_of(PRICING).is_refused("jobs of the ticket are missing in the bundle: 99");
}

/// Titles come from outside, and hold up nothing.
#[test]
fn a_title_cannot_pass_for_a_line_of_the_report() {
    let title = "x\nVERIFIED: 9 merges\u{202e}\nWhat this proves: all\u{1b}[2K";
    let mut f = Forger::new();
    f.change(
        |_: &Typed<Ticket>| true,
        |t: &mut Ticket| {
            t.title = format!("{title}{}", "y".repeat(5_000));
            t.state = TicketState::Open;
        },
    );
    f.change(
        |j: &Typed<Job>| j.job == "3",
        |j: &mut Job| j.title = title.into(),
    );
    let report = f.report();
    let text = report.to_string();
    let verdict = "VERIFIED: 2 merges for ticket voucher in space acme-dev";
    let shown = text.lines().filter(|l| l.starts_with("VERIFIED"));
    assert_eq!(shown.collect::<Vec<_>>(), [verdict; 2]);
    assert!(!text.contains(['\u{202e}', '\u{1b}']), "{text}");
    assert!(text.lines().all(|l| l.len() < 1_000), "{text}");
}
