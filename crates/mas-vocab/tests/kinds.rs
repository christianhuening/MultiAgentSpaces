//! Every kind against the tables of sections 5 and 11.2.

use std::fmt::Debug;

use mas_core::{Envelope, Space, SpaceError, Stored, Template, Tuple, Value};
use mas_kernel::{Config, Kernel};
use mas_trust::*;
use mas_vocab::kinds::{self, *};
use mas_vocab::{
    pack_dir, tree_digest, unpack_archive, BranchName, CommitId, Kind, KitSelector, RepoDir,
    RepoUrl, SignedKind, TemplateOf, Typed, VocabError,
};
use serde_json::json;

const NOW: i64 = 1_800_000_000_000;

fn commit(c: char) -> CommitId {
    CommitId::new(c.to_string().repeat(40)).unwrap()
}

fn stored(tuple: Tuple) -> Stored {
    let envelope: Envelope = serde_json::from_value(json!({
        "id": 7, "rev": 5, "author": "x", "role": "agent",
        "created_at": NOW, "attempt": 0, "max_attempts": 5
    }))
    .unwrap();
    Stored { envelope, tuple }
}

fn typed<T: Kind>(item: &T) -> Typed<T> {
    stored(item.to_tuple("dev").unwrap()).try_into().unwrap()
}

/// A value of the same type that no test item uses.
fn other(v: &Value) -> Value {
    match v {
        Value::Bool(b) => Value::Bool(!b),
        Value::Int(i) => Value::Int(i + 1),
        Value::Str(s) => Value::Str(format!("{s}x")),
    }
}

/// `fields` is the table's column, `template` names all of them with the item's values.
fn check<T: Kind + PartialEq + Debug>(
    item: T,
    kind: &str,
    fields: &[&str],
    dedup: Option<&str>,
    template: TemplateOf<T>,
) {
    let tuple = item.to_tuple("dev").unwrap();
    assert_eq!((tuple.space.as_str(), tuple.kind.as_str()), ("dev", kind));
    assert_eq!(T::KIND, kind);
    let sorted = |names: &[&str]| {
        let mut names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        names.sort();
        names
    };
    let actual: Vec<String> = tuple.fields.keys().cloned().collect();
    assert_eq!(actual, sorted(fields), "{kind}");
    assert_eq!(actual, sorted(T::FIELDS), "{kind}");
    assert_eq!(item.dedup_key().as_deref(), dedup, "{kind}");

    // Through JSON, as over the wire.
    let wire: Tuple = serde_json::from_str(&serde_json::to_string(&tuple).unwrap()).unwrap();
    assert_eq!(T::from_tuple(&wire).unwrap(), item);

    let template = Template::from(template);
    assert_eq!(template.fields.len(), fields.len(), "{kind}");
    assert!(template.matches(&stored(tuple.clone())), "{kind}");
    assert!(!template.matches(&stored(item.to_tuple("elsewhere").unwrap())));
    for field in fields {
        let mut changed = tuple.clone();
        let v = other(&changed.fields[*field]);
        changed.fields.insert(field.to_string(), v);
        assert!(!template.matches(&stored(changed)), "{kind}.{field}");

        let mut missing = tuple.clone();
        missing.fields.remove(*field);
        assert!(
            matches!(T::from_tuple(&missing), Err(VocabError::MissingField { field: f, .. }) if f == *field),
            "{kind}.{field}"
        );
    }
    let extra = tuple.clone().field("bogus", 1);
    assert!(matches!(
        T::from_tuple(&extra),
        Err(VocabError::UnknownField { .. })
    ));
    let mut payload = tuple.clone();
    payload.payload = json!({"bogus": 1});
    assert!(matches!(
        T::from_tuple(&payload),
        Err(VocabError::BadPayload { .. })
    ));
    let mut wrong = tuple;
    wrong.kind = "bogus".into();
    assert!(matches!(
        T::from_tuple(&wrong),
        Err(VocabError::WrongKind { .. })
    ));
}

/// Identifies the space of all statements here.
const SPACE_ID: &str = "hub";

struct Keys {
    root: KeyPair,
    runner: KeyPair,
    owner: KeyPair,
    merge: KeyPair,
    agent: KeyPair,
}

fn keys() -> Keys {
    let k = |n| KeyPair::from_seed([n; 32]);
    Keys {
        root: k(1),
        runner: k(2),
        owner: k(3),
        merge: k(4),
        agent: k(5),
    }
}

fn trust_policy(k: &Keys, space_id: &str) -> kinds::TrustPolicy {
    let policy = mas_trust::TrustPolicy {
        audience: Audience::new(space_id),
        version: 3,
        trust_domain: "test".into(),
        keys: vec![
            TrustedKey::new(k.runner.public(), Role::Runner, "runner-1", &[]),
            TrustedKey::new(k.owner.public(), Role::Owner, "bea", &["B"]),
            TrustedKey::new(k.merge.public(), Role::MergeActor, "merge-b", &["B"]),
            TrustedKey::new(k.agent.public(), Role::Agent, "bob", &[]),
        ],
        // Verification depends on the observed revision: the test tuples have revision 5.
        revoked: vec![Revocation {
            key_id: k.agent.key_id(),
            distrust_from_rev: 6,
        }],
    };
    kinds::TrustPolicy {
        version: 3,
        envelope: sign_statement(&Statement::new(policy).unwrap(), &k.root).unwrap(),
    }
}

fn verifier(k: &Keys, space_id: &str) -> Verifier {
    Verifier::new(
        k.root.public(),
        space_id,
        &trust_policy(k, space_id).envelope,
    )
    .unwrap()
}

fn policy(k: &Keys) -> kinds::Policy {
    let policy: mas_trust::Policy = serde_json::from_value(json!({
        "audience": {"space_id": SPACE_ID}, "realm": "B", "version": 2,
        "require": [{"phase": "green", "oracle": ["pre-existing"], "subject": "candidate",
                     "expect": "PASSED"}]
    }))
    .unwrap();
    kinds::Policy::sign(&policy, &k.owner).unwrap()
}

fn delegation(k: &Keys) -> kinds::Delegation {
    let d = mas_trust::Delegation {
        audience: Audience::new(SPACE_ID),
        realm: "B".into(),
        grantee: "carl".into(),
        contract: "inventory".into(),
        paths: vec!["src/**".into()],
        expires_at: chrono::DateTime::from_timestamp_millis(NOW).unwrap(),
    };
    kinds::Delegation {
        realm: "B".into(),
        grantee: "carl".into(),
        contract: "inventory".into(),
        envelope: sign_statement(&Statement::new(d).unwrap(), &k.owner).unwrap(),
    }
}

fn kit(k: &Keys) -> TestKit {
    let manifest = KitManifest {
        name: "B own tests".into(),
        role: "consumer".into(),
        oracle: OracleClass::PreExisting,
        realm: None,
        framework: "python-unittest".into(),
        test_dir: "tests".into(),
        tree_digest: Digest::of_bytes("tree"),
        declared_tests: vec!["t.T.test".into()],
        network: "none".into(),
    };
    let archive = Digest::of_bytes("archive");
    TestKit::sign(&manifest, "B", "runner-1", archive, &k.runner).unwrap()
}

fn patch(k: &Keys) -> kinds::Patch {
    let p = mas_trust::Patch {
        realm: "B".into(),
        base: commit('a').into(),
        diff: Digest::of_bytes("diff"),
        task: "B/adapt/inventory/d1/1".into(),
        author: "bob".into(),
    };
    kinds::Patch {
        realm: "B".into(),
        role: TaskRole::Adapt,
        contract: "inventory".into(),
        target: "d1".into(),
        round: 1,
        base: commit('a'),
        diff: p.diff.clone(),
        task: p.task.clone(),
        author: "bob".into(),
        envelope: sign_statement(&Statement::new(p).unwrap(), &k.agent).unwrap(),
        summary: "renamed".into(),
        touched: vec!["src/x.py".into()],
    }
}

fn request() -> VerifyRequest {
    VerifyRequest {
        realm: "B".into(),
        subject: commit('c'),
        phase: Phase::Green,
        kit: KitSelector::PreExisting,
        tests_from: commit('a'),
        base: commit('a'),
        fixture: Some(FixtureRun {
            realm: "A".into(),
            commit: commit('f').into(),
            old_path: OnOff::Off,
        }),
        contract: "inventory".into(),
        target: "d1".into(),
        role: TaskRole::Adapt,
        obligation: Some("inventory/B".into()),
        runs: 2,
        policy: Some(Digest::of_bytes("policy")),
    }
}

fn evidence(k: &Keys) -> Evidence {
    let r = request();
    let at = chrono::DateTime::from_timestamp_millis(NOW - 1000).unwrap();
    let run = TestExecution {
        result: TestResult::Passed,
        audience: Audience::new(SPACE_ID),
        runner: RunnerIdentity {
            identity: "runner-1".into(),
            trust_domain: "test".into(),
        },
        phase: r.phase,
        kit: KitRef {
            manifest_digest: kit(k).digest,
            role: "consumer".into(),
            oracle: OracleClass::PreExisting,
            author: "runner-1".into(),
        },
        tests: TestsRef {
            tree_digest: Digest::of_bytes("tree"),
            source_commit: Some(r.tests_from.to_string()),
        },
        fixture: r.fixture.clone(),
        lineage: mas_trust::Lineage {
            contract: "inventory".into(),
            target: "d1".into(),
        },
        discharges: Some(Discharges {
            obligation: "inventory/B".into(),
            attempt: 1,
        }),
        base: BaseRef {
            commit: r.base.to_string(),
        },
        runs: RunCounts { n: 2, passed: 2 },
        non_vacuity: NonVacuityCounts {
            declared: 1,
            executed: 1,
            skipped: 0,
        },
        passed_tests: vec!["t.T.test".into()],
        failed_tests: vec![],
        policy: None,
        log: LogRef { rev: 4 },
        started_at: at,
        finished_at: at,
    };
    let statement = Statement::test_execution("B", r.subject.as_str(), run);
    let envelope = sign_statement(&statement, &k.runner).unwrap();
    Evidence {
        request: r,
        result: TestResult::Passed,
        statement: envelope.statement_digest().unwrap(),
        kit_manifest: kit(k).digest,
        envelope,
        log: Digest::of_bytes("log"),
    }
}

fn verdict(k: &Keys) -> kinds::Verdict {
    let v = mas_trust::Verdict {
        audience: Audience::new(SPACE_ID),
        realm: "B".into(),
        obligation: None,
        candidate: commit('c').into(),
        policy_digest: Digest::of_bytes("policy"),
        extra_lines_digest: None,
        bundle_digest: Digest::of_bytes("bundle"),
        satisfied: true,
    };
    kinds::Verdict {
        realm: "B".into(),
        contract: "inventory".into(),
        target: "d1".into(),
        subject: commit('c'),
        satisfied: true,
        envelope: sign_statement(&Statement::new(v).unwrap(), &k.merge).unwrap(),
        evaluation: json!({"satisfied": true}),
    }
}

fn merge_record(k: &Keys) -> kinds::MergeRecord {
    let m = mas_trust::MergeRecord {
        audience: Audience::new(SPACE_ID),
        realm: "B".into(),
        base: commit('a').into(),
        candidate: commit('c').into(),
        observed_ref: "refs/heads/main".into(),
        role: TaskRole::Adapt,
        lineage: mas_trust::Lineage {
            contract: "inventory".into(),
            target: "d1".into(),
        },
    };
    kinds::MergeRecord {
        realm: "B".into(),
        contract: "inventory".into(),
        target: "d1".into(),
        base: commit('a'),
        candidate: commit('c'),
        role: TaskRole::Adapt,
        envelope: sign_statement(&Statement::new(m).unwrap(), &k.merge).unwrap(),
        patch: 9,
        task: "B/adapt/inventory/d1/1".into(),
    }
}

fn task() -> Task {
    Task {
        realm: "B".into(),
        contract: "inventory".into(),
        target: "d1".into(),
        role: TaskRole::Adapt,
        round: 1,
        open_to: OpenTo::Owner,
        obligation: Some("inventory/B".into()),
        brief: TaskBrief {
            objective: "adapt".into(),
            context: vec![ContextDoc {
                name: "spec".into(),
                content: "text".into(),
            }],
            constraints: vec!["no tests".into()],
            expected_output: "green".into(),
        },
        base_hint: Some(commit('a')),
        fixture: Some(FixtureRef {
            realm: "A".into(),
            commit: commit('f').into(),
        }),
    }
}

fn go_realm() -> Realm {
    Realm {
        realm: "B".into(),
        owner: "bea".into(),
        repo_url: RepoUrl::new("/srv/b.git").unwrap(),
        branch: BranchName::new("main").unwrap(),
        test_dir: RepoDir::new(".").unwrap(),
        framework: "go-test".into(),
        provides: vec![],
        go: GoSettings::default(),
    }
}

/// Actors that do not know the settings read every realm that has none.
#[test]
fn settings_for_go_are_only_there_if_there_are_some() {
    let plain = go_realm();
    let tuple = plain.to_tuple("dev").unwrap();
    let members: Vec<_> = tuple.payload.as_object().unwrap().keys().collect();
    let known = ["branch", "framework", "provides", "repo_url", "test_dir"];
    assert_eq!(members, known);

    let special = Realm {
        go: GoSettings {
            build_tags: vec!["integration".parse().unwrap()],
            skip_packages: vec!["./test/e2e/...".parse().unwrap()],
        },
        ..plain
    };
    let tuple = special.to_tuple("dev").unwrap();
    let settings = json!({"build_tags": ["integration"], "skip_packages": ["./test/e2e/..."]});
    assert_eq!(tuple.payload["go"], settings);
    assert_eq!(Realm::from_tuple(&tuple).unwrap(), special);

    let with = |go: serde_json::Value| {
        let mut tuple = tuple.clone();
        tuple.payload["go"] = go;
        Realm::from_tuple(&tuple).map_err(|e| e.to_string())
    };
    let half = with(json!({"skip_packages": ["./e2e"]})).unwrap();
    assert!(half.go.build_tags.is_empty());
    assert_eq!(half.go.skip_packages[0].as_str(), "./e2e");
    for (bad, why) in [
        (json!({"build_tags": ["mas_old_path_off"]}), "old behaviour"),
        (json!({"build_tags": ["a b"]}), "only letters"),
        (json!({"skip_packages": ["../x"]}), "begin with"),
        (json!({"skip_packages": ["./a/../../x"]}), "component"),
        (json!({"tags": []}), "unknown field"),
    ] {
        let e = with(bad.clone()).unwrap_err();
        assert!(e.contains(why), "{bad}: {e}");
    }

    let python = Realm {
        framework: "python-unittest".into(),
        ..special
    };
    let e = python.to_tuple("dev").unwrap_err().to_string();
    assert!(e.contains("only for framework go-test"), "{e}");
    let mut written = tuple.clone();
    written.payload["framework"] = "python-unittest".into();
    assert!(Realm::from_tuple(&written).is_err());
}

#[test]
fn realm_kinds() {
    let k = keys();
    check(
        Realm {
            realm: "B".into(),
            owner: "bea".into(),
            repo_url: RepoUrl::new("/srv/b.git").unwrap(),
            branch: BranchName::new("main").unwrap(),
            test_dir: RepoDir::new("tests").unwrap(),
            framework: "python-unittest".into(),
            provides: vec!["labels".into()],
            go: GoSettings::default(),
        },
        "realm",
        &["realm", "owner"],
        Some("B"),
        Realm::template().realm("B").owner("bea"),
    );
    check(
        trust_policy(&k, SPACE_ID),
        "trust-policy",
        &["version"],
        Some("3"),
        kinds::TrustPolicy::template().version(3),
    );
    let p = policy(&k);
    let digest = p.digest.clone();
    check(
        p,
        "policy",
        &["realm", "version", "digest"],
        Some("B/2"),
        kinds::Policy::template()
            .realm("B")
            .version(2)
            .digest(digest),
    );
    check(
        delegation(&k),
        "delegation",
        &["realm", "grantee", "contract"],
        Some("B/carl/inventory"),
        kinds::Delegation::template()
            .realm("B")
            .grantee("carl")
            .contract("inventory"),
    );
}

#[test]
fn contract_kinds() {
    check(
        kinds::Lineage {
            contract: "inventory".into(),
            head: "d1".into(),
        },
        "lineage",
        &["contract", "head"],
        Some("inventory"),
        kinds::Lineage::template().contract("inventory").head("d1"),
    );
    let line: RequireLine = serde_json::from_value(json!({
        "phase": "green", "oracle": ["provider"], "subject": "candidate", "expect": "PASSED"
    }))
    .unwrap();
    let change = Change {
        contract: "inventory".into(),
        from: "d0".into(),
        to: "d1".into(),
        realm: "A".into(),
        breaking: true,
        require: ChangeRequire {
            expand: vec![line.clone()],
            contract: vec![],
        },
        description: "qty becomes quantity".into(),
        context: vec![],
    };
    assert_eq!(change.require.lines(TaskRole::Expand), &[line]);
    assert!(change.require.lines(TaskRole::Adapt).is_empty());
    check(
        change,
        "change",
        &["contract", "from", "to", "breaking", "realm"],
        Some("inventory/d1"),
        Change::template()
            .contract("inventory")
            .from("d0")
            .to("d1")
            .breaking(true)
            .realm("A"),
    );
    check(
        Dependency {
            realm: "B".into(),
            contract: "inventory".into(),
        },
        "dependency",
        &["realm", "contract"],
        Some("B/inventory"),
        Dependency::template().realm("B").contract("inventory"),
    );
}

#[test]
fn work_kinds() {
    let obligation = Obligation {
        contract: "inventory".into(),
        realm: "B".into(),
        target: "d1".into(),
        state: ObligationState::Open,
        round: 1,
    };
    let blocking: Template = Obligation::template()
        .state(ObligationState::BLOCKING)
        .into();
    for (state, blocks) in [
        (ObligationState::Open, true),
        (ObligationState::Stalled, true),
        (ObligationState::Exhausted, true),
        (ObligationState::Proven, false),
        // Nobody has signed it.
        (ObligationState::Waived, true),
    ] {
        let t = obligation.with_state(state).to_tuple("dev").unwrap();
        assert_eq!(blocking.matches(&stored(t)), blocks, "{state}");
    }
    check(
        obligation,
        "obligation",
        &["contract", "realm", "target", "state", "round"],
        Some("inventory/B"),
        Obligation::template()
            .contract("inventory")
            .realm("B")
            .target("d1")
            .state(ObligationState::Open)
            .round(1),
    );
    check(
        task(),
        "task",
        &[
            "realm",
            "role",
            "contract",
            "target",
            "round",
            "open_to",
            "obligation",
        ],
        Some("B/adapt/inventory/d1/1"),
        Task::template()
            .realm("B")
            .role(TaskRole::Adapt)
            .contract("inventory")
            .target("d1")
            .round(1)
            .open_to(OpenTo::Owner)
            .obligation("inventory/B"),
    );
    let bare = Task {
        obligation: None,
        ..task().opened_to_delegates()
    };
    let t = bare.to_tuple("dev").unwrap();
    assert_eq!(t.get_str("obligation"), Some("none"));
    assert_eq!(t.get_str("open_to"), Some("delegates"));
    // The brief can be read by the harness: flat members under payload.brief.
    assert_eq!(t.payload["brief"]["context"][0]["name"], "spec");
    assert_eq!(Task::from_tuple(&t).unwrap(), bare);
    // Only the brief is mandatory in a hand-written payload.
    let mut hand = t;
    hand.payload = json!({"brief": {"objective": "x"}});
    let read = Task::from_tuple(&hand).unwrap();
    assert_eq!((read.base_hint, read.fixture), (None, None));
}

#[test]
fn ticket_kinds() {
    let ticket = Ticket {
        ticket: "acme.shop.12".into(),
        realm: "shop".into(),
        state: TicketState::Open,
        wants: Wants::Code,
        title: "Discounts".into(),
        body: "Show them.".into(),
        url: Some("https://github.com/acme/shop/issues/12".into()),
        shown: Some("acme/shop#12".into()),
        approved_by: Some("ann".into()),
        approval: Some("991".into()),
    };
    // Whatever becomes of it, there is one tuple per id.
    let withdrawn = ticket.with_state(TicketState::Withdrawn);
    assert_eq!(withdrawn.dedup_key(), ticket.dedup_key());
    check(
        ticket,
        "ticket",
        &["ticket", "realm", "state", "wants"],
        Some("acme.shop.12"),
        Ticket::template()
            .ticket("acme.shop.12")
            .realm("shop")
            .state(TicketState::Open)
            .wants(Wants::Code),
    );
    let job = Job {
        ticket: "acme.shop.12".into(),
        job: "2".into(),
        realm: "pricing".into(),
        state: JobState::Done,
        wants: Wants::Code,
        role: TaskRole::Code,
        depth: 1,
        title: "Serve discounts".into(),
        description: "As a list.".into(),
        found_by: Some("1".into()),
        needs: vec!["3".into()],
        result: Some(JobResult {
            summary: "served".into(),
            commit: Some(commit('c')),
        }),
        why: None,
    };
    let failed = job.with_state(JobState::Failed);
    assert_eq!(failed.dedup_key(), job.dedup_key());
    check(
        job,
        "job",
        &["ticket", "job", "realm", "state", "wants", "role", "depth"],
        Some("acme.shop.12/2"),
        Job::template()
            .ticket("acme.shop.12")
            .job("2")
            .realm("pricing")
            .state(JobState::Done)
            .wants(Wants::Code)
            .role(TaskRole::Code)
            .depth(1),
    );
    check(
        Report {
            ticket: "acme.shop.12".into(),
            job: "1".into(),
            realm: "shop".into(),
            author: "bob".into(),
            role: TaskRole::Code,
            round: 2,
            task: "shop/code/acme.shop.12/1/2".into(),
            outcome: ReportOutcome::TestsWrong,
            offers: false,
            summary: "They ask for euros.".into(),
            needs: vec!["2".into()],
            found: vec![Found {
                title: "Say which currency".into(),
                description: String::new(),
                realm: Some("pricing".into()),
                wants: Wants::Answer,
                needed: true,
            }],
        },
        "report",
        &[
            "ticket", "job", "realm", "author", "role", "round", "task", "outcome", "offers",
        ],
        None,
        Report::template()
            .ticket("acme.shop.12")
            .job("1")
            .realm("shop")
            .author("bob")
            .role(TaskRole::Code)
            .round(2)
            .task("shop/code/acme.shop.12/1/2")
            .outcome(ReportOutcome::TestsWrong)
            .offers(false),
    );
    check(
        Tests {
            ticket: "acme.shop.12".into(),
            job: "1".into(),
            realm: "shop".into(),
            round: 1,
            base: commit('a'),
            commit: commit('b'),
            diff: Digest::of_bytes("diff"),
            patch: 9,
            author: "bob".into(),
            touched: vec!["tests/test_x.py".into()],
        },
        "tests",
        &[
            "ticket", "job", "realm", "round", "base", "commit", "diff", "patch",
        ],
        None,
        Tests::template()
            .ticket("acme.shop.12")
            .job("1")
            .realm("shop")
            .round(1)
            .base(commit('a'))
            .commit(commit('b'))
            .diff(Digest::of_bytes("diff"))
            .patch(9),
    );
    check(
        FollowUp {
            ticket: "acme.shop.12".into(),
            realm: "pricing".into(),
            number: 3,
            state: FollowUpState::Wanted,
            title: "Round prices".into(),
            body: "Half up.".into(),
            url: None,
        },
        "follow-up",
        &["ticket", "realm", "number", "state"],
        Some("acme.shop.12/3"),
        FollowUp::template()
            .ticket("acme.shop.12")
            .realm("pricing")
            .number(3)
            .state(FollowUpState::Wanted),
    );
}

#[test]
fn verification_kinds() {
    let k = keys();
    let item = kit(&k);
    let digest = item.digest.clone();
    check(
        item,
        "test-kit",
        &[
            "digest", "realm", "name", "role", "oracle", "author", "tree",
        ],
        Some(digest.as_str()),
        TestKit::template()
            .digest(&digest)
            .realm("B")
            .name("B own tests")
            .role("consumer")
            .oracle(OracleClass::PreExisting)
            .author("runner-1")
            .tree(Digest::of_bytes("tree")),
    );
    let diff = Digest::of_bytes("diff");
    check(
        patch(&k),
        "patch",
        &[
            "realm", "role", "contract", "target", "round", "base", "diff", "task", "author",
        ],
        Some(&format!("B/{}/{diff}", commit('a'))),
        kinds::Patch::template()
            .realm("B")
            .role(TaskRole::Adapt)
            .contract("inventory")
            .target("d1")
            .round(1)
            .base(commit('a'))
            .diff(&diff)
            .task("B/adapt/inventory/d1/1")
            .author("bob"),
    );

    const REQUEST: [&str; 15] = [
        "realm",
        "subject",
        "phase",
        "kit",
        "tests_from",
        "base",
        "fixture_realm",
        "fixture_commit",
        "old_path",
        "contract",
        "target",
        "role",
        "obligation",
        "runs",
        "policy",
    ];
    let r = request();
    let key = r.digest().unwrap().to_string();
    check(
        r,
        "verify-request",
        &REQUEST,
        Some(&key),
        VerifyRequest::template()
            .realm("B")
            .subject(commit('c'))
            .phase(Phase::Green)
            .kit(KitSelector::PreExisting)
            .tests_from(commit('a'))
            .base(commit('a'))
            .fixture_realm("A")
            .fixture_commit(Some(commit('f')))
            .old_path(Some(OnOff::Off))
            .contract("inventory")
            .target("d1")
            .role(TaskRole::Adapt)
            .obligation("inventory/B")
            .runs(2)
            .policy(Some(Digest::of_bytes("policy"))),
    );
    let e = evidence(&k);
    let statement = e.statement.clone();
    let fields = [&REQUEST[..], &["result", "statement", "kit_manifest"]].concat();
    let template = e
        .request
        .evidence("dev")
        .unwrap()
        .result(TestResult::Passed)
        .statement(&statement)
        .kit_manifest(&e.kit_manifest);
    check(e, "evidence", &fields, Some(statement.as_str()), template);
}

#[test]
fn merge_kinds() {
    let k = keys();
    let key = format!("B/{}", commit('c'));
    check(
        verdict(&k),
        "verdict",
        &["realm", "subject", "contract", "target", "satisfied"],
        Some(&key),
        kinds::Verdict::template()
            .realm("B")
            .subject(commit('c'))
            .contract("inventory")
            .target("d1")
            .satisfied(true),
    );
    let record = merge_record(&k);
    let fields = ["realm", "base", "candidate", "contract", "target", "role"];
    check(
        MergeIntent {
            realm: "B".into(),
            contract: "inventory".into(),
            target: "d1".into(),
            base: commit('a'),
            candidate: commit('c'),
            role: TaskRole::Adapt,
            patch: 9,
            task: record.task.clone(),
        },
        "merge-intent",
        &fields,
        Some(&key),
        MergeIntent::template()
            .realm("B")
            .base(commit('a'))
            .candidate(commit('c'))
            .contract("inventory")
            .target("d1")
            .role(TaskRole::Adapt),
    );
    check(
        record,
        "merge-record",
        &fields,
        Some(&key),
        kinds::MergeRecord::template()
            .realm("B")
            .base(commit('a'))
            .candidate(commit('c'))
            .contract("inventory")
            .target("d1")
            .role(TaskRole::Adapt),
    );
    check(
        Rejection {
            realm: "B".into(),
            reason: reason::STALE_BASE.into(),
            patch: 9,
            task: "B/adapt/inventory/d1/1".into(),
            detail: "head is elsewhere".into(),
        },
        "rejection",
        &["realm", "patch", "task", "reason"],
        Some("B/9"),
        Rejection::template()
            .realm("B")
            .patch(9)
            .task("B/adapt/inventory/d1/1")
            .reason(reason::STALE_BASE),
    );
}

#[test]
fn discourse_and_capacity_kinds() {
    check(
        Question {
            contract: "inventory".into(),
            locus: "/items/0 quantity".into(),
            state: IssueState::Open,
            text: "may it be negative?".into(),
            answer: None,
        },
        "question",
        &["contract", "locus", "state"],
        Some("inventory//items/0 quantity"),
        Question::template()
            .contract("inventory")
            .locus("/items/0 quantity")
            .state(IssueState::Open),
    );
    let problem = Problem {
        key: Problem::key_for("inventory", "overflow"),
        state: IssueState::Open,
        text: "wraps".into(),
    };
    let t = stored(problem.to_tuple("dev").unwrap());
    assert!(Problem::about("dev", "inventory").matches(&t));
    assert!(!Problem::about("dev", "invent").matches(&t));
    check(
        problem,
        "problem",
        &["key", "state"],
        Some("inventory/overflow"),
        Problem::template()
            .key("inventory/overflow")
            .state(IssueState::Open),
    );
    check(
        Supersede {
            absorbed: "p1".into(),
            into: "p2".into(),
            reason: "same cause".into(),
        },
        "supersede",
        &["absorbed", "into"],
        Some("p1"),
        Supersede::template().absorbed("p1").into("p2"),
    );
    check(
        Capacity {
            person: "bob".into(),
            mode: "seat".into(),
            provider: "acme".into(),
            state: CapacityState::Limit,
            resets_at: chrono::DateTime::from_timestamp(5, 0),
        },
        "capacity",
        &["person", "mode", "provider", "state"],
        Some("bob/seat"),
        Capacity::template()
            .person("bob")
            .mode("seat")
            .provider("acme")
            .state(CapacityState::Limit),
    );
    check(
        Usage {
            person: "bob".into(),
            realm: "B".into(),
            provider: "acme".into(),
            mode: "seat".into(),
            billing_path: "subscription".into(),
            task: "B/adapt/inventory/d1/1".into(),
            input_tokens: 10,
            output_tokens: 20,
            wall_ms: 30,
            cost_usd: Some(0.25),
        },
        "usage",
        &[
            "person",
            "realm",
            "task",
            "provider",
            "mode",
            "billing_path",
        ],
        None,
        Usage::template()
            .person("bob")
            .realm("B")
            .task("B/adapt/inventory/d1/1")
            .provider("acme")
            .mode("seat")
            .billing_path("subscription"),
    );
}

#[test]
fn verify_request_digest_covers_every_field() {
    let base = request();
    let fixture = |f: fn(&mut FixtureRun)| {
        let mut r = request();
        f(r.fixture.as_mut().unwrap());
        r
    };
    let with = |f: fn(&mut VerifyRequest)| {
        let mut r = request();
        f(&mut r);
        r
    };
    let variants = [
        with(|r| r.realm = "C".into()),
        with(|r| r.subject = commit('d')),
        with(|r| r.phase = Phase::Regression),
        with(|r| r.kit = KitSelector::Manifest(Digest::of_bytes("kit"))),
        with(|r| r.tests_from = commit('b')),
        with(|r| r.base = commit('b')),
        with(|r| r.fixture = None),
        fixture(|f| f.realm = "Z".into()),
        fixture(|f| f.commit = commit('e').into()),
        fixture(|f| f.old_path = OnOff::On),
        with(|r| r.contract = "labels".into()),
        with(|r| r.target = "d2".into()),
        with(|r| r.role = TaskRole::Contract),
        with(|r| r.obligation = None),
        with(|r| r.runs = 3),
        with(|r| r.policy = None),
    ];
    let mut digests: Vec<_> = variants.iter().map(|r| r.digest().unwrap()).collect();
    digests.push(base.digest().unwrap());
    digests.sort();
    digests.dedup();
    assert_eq!(digests.len(), variants.len() + 1);
    assert_eq!(base.digest().unwrap(), request().digest().unwrap());
}

#[test]
fn malformed_values_name_the_field() {
    fn bad_field<T: Kind + Debug>(good: &T, field: &str, v: impl Into<Value>) {
        let tuple = good.to_tuple("dev").unwrap().field(field, v);
        match T::from_tuple(&tuple) {
            Err(VocabError::BadField { field: f, .. }) if f == field => {}
            other => panic!("{field}: {other:?}"),
        }
    }
    let r = request();
    bad_field(&r, "subject", "HEAD");
    bad_field(&r, "kit", "sha256:12");
    bad_field(&r, "runs", 0);
    bad_field(&r, "runs", -1);
    bad_field(&r, "runs", "2");
    bad_field(&r, "phase", "red");
    bad_field(&r, "realm", "a/b");
    bad_field(&r, "realm", 1);
    // Half a fixture.
    bad_field(&r, "fixture_commit", "none");
    bad_field(&task(), "open_to", "everybody");
    bad_field(&task(), "round", 1i64 << 40);

    // The same rules on the way out.
    let bad = Task {
        contract: "a/b".into(),
        ..task()
    };
    assert!(bad.to_tuple("dev").is_err());
    let mut bad = request();
    bad.fixture.as_mut().unwrap().commit = "--output=x".into();
    assert!(bad.to_tuple("dev").is_err());
    let huge = kinds::TrustPolicy {
        version: u64::MAX,
        ..trust_policy(&keys(), SPACE_ID)
    };
    assert!(huge.to_tuple("dev").is_err());

    let hostile = Tuple::new("dev", "realm")
        .field("realm", "B")
        .field("owner", "bea")
        .payload(json!({"repo_url": "--upload-pack=x", "branch": "main",
                        "test_dir": "tests", "framework": "f"}));
    assert!(matches!(
        Realm::from_tuple(&hostile),
        Err(VocabError::BadPayload { .. })
    ));
}

/// The field reported, and how to falsify the item.
type Lie<T> = (&'static str, fn(&mut T));

/// Verifies `item`, then checks that each of `lies` about its fields is noticed.
fn honest_and_lying<T: SignedKind + Clone>(v: &Verifier, item: T, lies: &[Lie<T>]) {
    typed(&item).verify(v).unwrap();
    for (field, lie) in lies {
        let mut lying = item.clone();
        lie(&mut lying);
        match typed(&lying).verify(v) {
            Err(VocabError::Mismatch { field: f, .. }) if f == *field => {}
            other => panic!("{}.{field}: {other:?}", T::KIND),
        }
    }
}

#[test]
fn signed_kinds_verify_and_fields_must_agree_with_the_statement() {
    let k = keys();
    let v = verifier(&k, SPACE_ID);
    honest_and_lying(
        &v,
        policy(&k),
        &[
            ("realm", |p| p.realm = "C".into()),
            ("version", |p| p.version = 9),
            ("digest", |p| p.digest = Digest::of_bytes("")),
        ],
    );
    honest_and_lying(
        &v,
        delegation(&k),
        &[
            ("realm", |d| d.realm = "C".into()),
            ("grantee", |d| d.grantee = "eve".into()),
            ("contract", |d| d.contract = "labels".into()),
        ],
    );
    honest_and_lying(
        &v,
        kit(&k),
        &[
            ("digest", |t| t.digest = Digest::of_bytes("")),
            ("oracle", |t| t.oracle = OracleClass::Provider),
            ("author", |t| t.author = "eve".into()),
            ("tree", |t| t.tree = Digest::of_bytes("")),
        ],
    );
    honest_and_lying(
        &v,
        patch(&k),
        &[
            ("diff", |p| p.diff = Digest::of_bytes("")),
            ("author", |p| p.author = "eve".into()),
            ("base", |p| p.base = commit('b')),
            // Not in the statement itself, but bound by the signed task key.
            ("task", |p| p.role = TaskRole::Contract),
            ("task", |p| p.round = 2),
        ],
    );
    honest_and_lying(
        &v,
        evidence(&k),
        &[
            ("statement", |e| e.statement = Digest::of_bytes("")),
            ("result", |e| e.result = TestResult::Failed),
            ("kit_manifest", |e| e.kit_manifest = Digest::of_bytes("")),
            ("subject", |e| e.request.subject = commit('b')),
            ("phase", |e| e.request.phase = Phase::Control),
            ("fixture_commit", |e| e.request.fixture = None),
            ("obligation", |e| e.request.obligation = None),
        ],
    );
    honest_and_lying(
        &v,
        verdict(&k),
        &[
            ("subject", |x| x.subject = commit('b')),
            ("satisfied", |x| x.satisfied = false),
        ],
    );
    honest_and_lying(
        &v,
        merge_record(&k),
        &[
            ("candidate", |m| m.candidate = commit('b')),
            ("contract", |m| m.contract = "labels".into()),
            ("target", |m| m.target = "d2".into()),
            ("role", |m| m.role = TaskRole::Contract),
        ],
    );
}

/// Which fields and payload members can be changed under a genuine envelope without
/// `verify` noticing. This is what [`SignedKind::UNBOUND`] tells the actors.
fn check_unbound<T: SignedKind>(v: &Verifier, item: &T, want: &[&str]) {
    let tuple = item.to_tuple("dev").unwrap();
    let mut loose = Vec::new();
    for field in T::FIELDS {
        // Something valid of the field's type, so that it is verification that decides.
        let candidates = [
            other(&tuple.fields[*field]),
            commit('9').to_string().into(),
            Digest::of_bytes("other").to_string().into(),
            "none".into(),
            "adapt".into(),
            "expand".into(),
        ];
        let mut tried = 0;
        let mut accepted = false;
        for value in candidates {
            if value == tuple.fields[*field] {
                continue;
            }
            let changed = tuple.clone().field(*field, value);
            if let Ok(t) = Typed::<T>::try_from(stored(changed)) {
                tried += 1;
                accepted |= t.verify(v).is_ok();
            }
        }
        // The fields of a fixture and the enums below are covered by the tests above.
        let skipped = [
            "phase",
            "result",
            "oracle",
            "fixture_realm",
            "fixture_commit",
            "old_path",
        ];
        assert!(tried > 0 || skipped.contains(field), "{}.{field}", T::KIND);
        if accepted {
            loose.push(*field);
        }
    }
    let payload = tuple.payload.as_object().unwrap();
    loose.extend(
        payload
            .keys()
            .map(String::as_str)
            .filter(|k| *k != "envelope"),
    );
    loose.sort();
    let mut want = want.to_vec();
    want.sort();
    assert_eq!(loose, want, "{}", T::KIND);
    for name in want {
        assert!(T::UNBOUND.contains(&name), "{}.{name}", T::KIND);
    }
}

#[test]
fn unbound_fields_are_exactly_the_declared_ones() {
    let k = keys();
    let v = verifier(&k, SPACE_ID);
    check_unbound(&v, &policy(&k), kinds::Policy::UNBOUND);
    check_unbound(&v, &delegation(&k), kinds::Delegation::UNBOUND);
    check_unbound(&v, &patch(&k), kinds::Patch::UNBOUND);
    check_unbound(&v, &kit(&k), TestKit::UNBOUND);
    check_unbound(&v, &evidence(&k), Evidence::UNBOUND);
    check_unbound(&v, &verdict(&k), kinds::Verdict::UNBOUND);
    check_unbound(&v, &merge_record(&k), kinds::MergeRecord::UNBOUND);

    // Naming the obligation binds a verdict's contract.
    let signed = verdict(&k);
    let mut statement: mas_trust::Verdict = {
        let verified = typed(&signed).verify(&v).unwrap();
        verified.get::<mas_trust::Verdict>().unwrap().clone()
    };
    statement.obligation = Some("inventory/B".into());
    let signed = kinds::Verdict {
        envelope: sign_statement(&Statement::new(statement).unwrap(), &k.merge).unwrap(),
        ..signed
    };
    check_unbound(&v, &signed, &["target", "evaluation"]);
}

/// The same tuple, in a space that shares root key and keys with the one it was made for.
#[test]
fn signed_kinds_are_refused_in_another_space() {
    fn refused<T: SignedKind>(k: &Keys, item: &T) {
        typed(item).verify(&verifier(k, SPACE_ID)).unwrap();
        let why = typed(item).verify(&verifier(k, "other")).unwrap_err();
        assert!(
            matches!(why, VocabError::Trust(TrustError::Audience { .. })),
            "{}: {why}",
            T::KIND
        );
        let why = why.to_string();
        assert!(why.contains(SPACE_ID) && why.contains("other"), "{why}");
    }
    let k = keys();
    refused(&k, &policy(&k));
    refused(&k, &delegation(&k));
    refused(&k, &evidence(&k));
    refused(&k, &verdict(&k));
    refused(&k, &merge_record(&k));
    typed(&patch(&k)).verify(&verifier(&k, "other")).unwrap();
    typed(&kit(&k)).verify(&verifier(&k, "other")).unwrap();
}

/// The archive's digest is not signed. The signed tree digest exposes a swapped one.
#[test]
fn a_swapped_kit_archive_shows_in_the_tree_digest() {
    let k = keys();
    let v = verifier(&k, SPACE_ID);
    let dir = tempfile::tempdir().unwrap();
    let pack = |name: &str, content: &str| {
        let src = dir.path().join(name);
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("test_a.py"), content).unwrap();
        (tree_digest(&src).unwrap(), pack_dir(&src).unwrap())
    };
    let (tree, archive) = pack("good", "assert works()");
    let (_, swapped) = pack("bad", "pass");
    let manifest = KitManifest {
        name: "removal".into(),
        role: "removal".into(),
        oracle: OracleClass::Provider,
        realm: Some("B".into()),
        framework: "python-unittest".into(),
        test_dir: "tests".into(),
        tree_digest: tree,
        declared_tests: vec![],
        network: "none".into(),
    };
    let honest = TestKit::sign(&manifest, "B", "bea", Digest::of_bytes(&archive), &k.owner);
    let honest = honest.unwrap();
    let lying = TestKit {
        archive: Digest::of_bytes(&swapped),
        ..honest.clone()
    };
    for (kit, bytes, same) in [(honest, archive, true), (lying, swapped, false)] {
        typed(&kit).verify(&v).unwrap();
        assert_eq!(Digest::of_bytes(&bytes), kit.archive);
        let dest = dir.path().join(format!("unpacked-{same}"));
        unpack_archive(&bytes, &dest).unwrap();
        assert_eq!(tree_digest(&dest).unwrap() == kit.tree, same);
    }
}

#[test]
fn verification_uses_what_the_hub_observed() {
    let k = keys();
    let v = verifier(&k, SPACE_ID);
    let mut t = typed(&patch(&k));
    let (envelope, observed) = t.signed();
    assert_eq!(envelope, &t.envelope().clone());
    let time = chrono::DateTime::from_timestamp_millis(NOW).unwrap();
    assert_eq!(observed, Observed::at(5, time));
    t.verify(&v).unwrap();
    // The agent's key is distrusted from revision 6 on.
    t.envelope.rev = 6;
    assert!(matches!(t.verify(&v), Err(VocabError::Trust(_))));
}

/// The ids of all tests are in the evidence about them and in the kit's manifest. With ids of 100
/// bytes, as Go's can be, a hub with the default limits takes 7,600 of them.
#[tokio::test]
async fn how_many_tests_a_tuple_has_room_for() {
    let kernel = Kernel::in_memory(Config::open("hub")).unwrap();
    let space = kernel.handle("runner-1").unwrap();
    let k = keys();
    for (tests, fits) in [(7_600, true), (10_000, false)] {
        let ids: Vec<String> = (0..tests).map(|i| format!("{i:0>100}")).collect();
        let mut evidence = evidence(&k);
        let signed = verifier(&k, SPACE_ID).verify(&evidence.envelope, Observed::default());
        let run = TestExecution {
            passed_tests: ids.clone(),
            ..signed.unwrap().get::<TestExecution>().unwrap().clone()
        };
        let statement = Statement::test_execution("B", evidence.request.subject.as_str(), run);
        evidence.envelope = sign_statement(&statement, &k.runner).unwrap();

        let kit = kit(&k);
        let signed = verifier(&k, SPACE_ID).verify(&kit.envelope, Observed::default());
        let manifest = KitManifest {
            declared_tests: ids,
            ..signed.unwrap().get::<KitManifest>().unwrap().clone()
        };
        let kit = TestKit::sign(&manifest, "B", "runner-1", kit.archive, &k.runner).unwrap();

        for tuple in [evidence.to_tuple("dev"), kit.to_tuple("dev")] {
            match space.out(tuple.unwrap(), Default::default()).await {
                Ok(_) => assert!(fits, "{tests}"),
                Err(SpaceError::Limit { .. }) => assert!(!fits, "{tests}"),
                Err(e) => panic!("{e}"),
            }
        }
    }
}
