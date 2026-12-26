//! Tickets and jobs (section 14.3): what a report may say, and what counts, by a real kernel with
//! the standard permissions.

use std::time::Duration;

use mas_core::{OutOpts, Principal, Space, SpaceError, Step};
use mas_kernel::{Config, Handle, Kernel};
use mas_trust::*;
use mas_vocab::kinds::{
    FollowUp, FollowUpState, Found, IssueState, Job, JobState, OpenTo, Patch, Problem, Report,
    ReportOutcome, Task, TaskBrief, Tests, Ticket, TicketState, Wants,
};
use mas_vocab::{
    answered_task, consumed_tasks, follow_up_counts, job_counts, out_kind, roles, scan_kind,
    standard_rules, tests_in_force, ticket_counts, ticket_in_force, transition, CommitId, Kind,
    StepExt, Typed, VocabError, DEFAULT_SPACE as DEV,
};
use serde_json::json;

const NOW: Duration = Duration::ZERO;
const LEASE: Duration = Duration::from_secs(60);
const TICKET: &str = "acme.shop.12";

fn kernel() -> Kernel {
    let person = |name: &str, role: &str, person: &str| Principal {
        owner: Some(person.into()),
        ..Principal::new(name, role)
    };
    let config = Config {
        space_id: "hub".into(),
        principals: vec![
            person("ann", roles::OWNER, "ann"),
            person("carl", roles::OWNER, "carl"),
            person("agent-ann", roles::AGENT, "ann"),
            person("agent-bob", roles::AGENT, "bob"),
            person("agent-eve", roles::AGENT, "eve"),
            Principal::new("merge-shop", roles::MERGE_ACTOR),
            Principal::new("merge-pricing", roles::MERGE_ACTOR),
            Principal::new("flow", roles::FLOW),
            Principal::new("bridge", roles::BRIDGE),
        ],
        rules: standard_rules(DEV),
        ..Config::default()
    };
    Kernel::in_memory(config).unwrap()
}

fn verifier() -> Verifier {
    let root = KeyPair::from_seed([1; 32]);
    let key = |n, role, subject, realm: &str| {
        TrustedKey::new(
            KeyPair::from_seed([n; 32]).public(),
            role,
            subject,
            &[realm],
        )
    };
    let policy = TrustPolicy {
        audience: Audience::new("hub"),
        version: 1,
        trust_domain: "test".into(),
        keys: vec![
            key(2, Role::Owner, "ann", "shop"),
            key(3, Role::Owner, "carl", "pricing"),
            key(4, Role::MergeActor, "merge-shop", "shop"),
            key(5, Role::MergeActor, "merge-pricing", "pricing"),
        ],
        revoked: vec![],
    };
    let envelope = sign_statement(&Statement::new(policy).unwrap(), &root).unwrap();
    Verifier::new(root.public(), "hub", &envelope).unwrap()
}

fn commit(c: char) -> CommitId {
    CommitId::new(c.to_string().repeat(40)).unwrap()
}

fn ticket() -> Ticket {
    Ticket {
        ticket: TICKET.into(),
        realm: "shop".into(),
        state: TicketState::Open,
        wants: Wants::Code,
        title: "Discounts".into(),
        body: String::new(),
        url: None,
        shown: None,
        approved_by: None,
        approval: None,
    }
}

fn job(number: &str) -> Job {
    Job {
        ticket: TICKET.into(),
        job: number.into(),
        realm: "shop".into(),
        state: JobState::Open,
        wants: Wants::Code,
        role: TaskRole::Test,
        depth: 0,
        title: "Discounts".into(),
        description: String::new(),
        found_by: None,
        needs: vec![],
        result: None,
        why: None,
    }
}

fn report(task: &Task) -> Report {
    Report {
        ticket: task.contract.clone(),
        job: task.target.clone(),
        realm: task.realm.clone(),
        author: "bob".into(),
        role: task.role,
        round: task.round,
        task: task.key(),
        outcome: ReportOutcome::Done,
        offers: false,
        summary: "done".into(),
        needs: vec![],
        found: vec![],
    }
}

fn found(title: &str) -> Found {
    serde_json::from_value(json!({ "title": title })).unwrap()
}

async fn put<T: Kind>(who: &Handle, item: &T) -> Typed<T> {
    let out = out_kind(who, DEV, item).await.unwrap();
    assert!(out.created);
    out.tuple.try_into().unwrap()
}

/// Limits hold for whoever writes a report and for whoever reads one that got past that.
#[test]
fn a_report_keeps_to_its_limits() {
    let task = job("1").task(1, TaskBrief::default(), None);
    let good = Report {
        summary: "x".repeat(Report::MAX_TEXT_BYTES),
        found: vec![
            Found {
                // Characters, not bytes.
                title: "\u{fc}".repeat(Report::MAX_TITLE_CHARS),
                description: "x".repeat(Report::MAX_TEXT_BYTES),
                ..found("")
            };
            Report::MAX_FOUND
        ],
        ..report(&task)
    };
    let tuple = good.to_tuple(DEV).unwrap();
    assert_eq!(Report::from_tuple(&tuple).unwrap(), good);

    let long = "x".repeat(Report::MAX_TEXT_BYTES + 1);
    type Break<'a> = Box<dyn Fn(&mut Report) + 'a>;
    let cases: Vec<(Break, &str)> = vec![
        (
            Box::new(|r| r.summary = long.clone()),
            "the summary has 16385 bytes",
        ),
        (
            Box::new(|r| r.needs = vec!["1".into(); Report::MAX_NEEDS + 1]),
            "101 jobs in \"needs\"",
        ),
        (
            Box::new(|r| r.found.push(found("one more"))),
            "21 pieces of work",
        ),
        (
            Box::new(|r| r.found[1].title.push('x')),
            "entry 2 of \"found\" the title has 201 characters",
        ),
        (
            Box::new(|r| r.found[0].title = " \n".into()),
            "the title is empty",
        ),
        (
            Box::new(|r| r.found[2].description = long.clone()),
            "entry 3 of \"found\" the description has 16385 bytes",
        ),
        (
            Box::new(|r| r.found[0].realm = Some("a/b".into())),
            "the realm contains \"/\"",
        ),
        (
            Box::new(|r| r.needs = vec!["2".into(), "x".into()]),
            "\"x\" is not the number",
        ),
        (
            Box::new(|r| r.needs = vec!["02".into()]),
            "\"02\" is not the number",
        ),
    ];
    for (damage, want) in cases {
        let mut bad = good.clone();
        damage(&mut bad);
        let written = bad.to_tuple(DEV).unwrap_err().to_string();
        assert!(written.contains(want), "{written}");
        // As somebody would write it who does not use this crate.
        let mut tuple = tuple.clone();
        tuple.payload["summary"] = json!(bad.summary);
        tuple.payload["needs"] = json!(bad.needs);
        tuple.payload["found"] = json!(bad.found);
        assert_eq!(Report::from_tuple(&tuple).unwrap_err().to_string(), written);
    }
}

/// An agent holds one task. By the fields of its report it must not speak for another.
#[test]
fn a_report_is_about_one_task() {
    let code = Job {
        role: TaskRole::Code,
        ..job("1")
    };
    let task = code.task(2, TaskBrief::default(), None);
    assert_eq!(task.key(), "shop/code/acme.shop.12/1/2");
    assert_eq!((task.open_to, &task.obligation), (OpenTo::Owner, &None));
    let good = report(&task);
    good.to_tuple(DEV).unwrap();
    let bad_field = |edit: &dyn Fn(&mut Report), want: &str| {
        let mut bad = good.clone();
        edit(&mut bad);
        match bad.to_tuple(DEV) {
            Err(VocabError::BadField { field, .. }) => assert_eq!(field, want),
            other => panic!("{want}: {other:?}"),
        }
    };
    bad_field(&|r| r.job = "2".into(), "task");
    bad_field(&|r| r.ticket = "acme.shop.13".into(), "task");
    bad_field(&|r| r.realm = "pricing".into(), "task");
    bad_field(&|r| r.round = 3, "task");
    bad_field(&|r| r.job = "01".into(), "job");
    bad_field(&|r| r.role = TaskRole::Adapt, "role");
    // What is not done offers no patch.
    for outcome in [
        ReportOutcome::Blocked,
        ReportOutcome::TestsWrong,
        ReportOutcome::TestsDoNotApply,
    ] {
        let edit = |r: &mut Report| (r.offers, r.outcome) = (true, outcome);
        bad_field(&edit, "offers");
    }
    let about = |role: TaskRole| {
        let role_of = |j: Job| Job { role, ..j };
        report(&role_of(code.clone()).task(1, TaskBrief::default(), None))
    };
    let answer = Report {
        offers: true,
        ..about(TaskRole::Answer)
    };
    assert!(answer.to_tuple(DEV).is_err());
    // Only whoever writes code is given tests.
    for outcome in [ReportOutcome::TestsWrong, ReportOutcome::TestsDoNotApply] {
        for (role, fits) in [(TaskRole::Code, true), (TaskRole::Test, false)] {
            let wrong = Report {
                outcome,
                ..about(role)
            };
            assert_eq!(wrong.to_tuple(DEV).is_ok(), fits, "{outcome} by {role:?}");
        }
    }
}

#[test]
fn a_job_has_a_number_and_a_role_that_fits() {
    for number in ["0", "01", "x"] {
        assert!(job(number).to_tuple(DEV).is_err(), "{number}");
    }
    for (wants, role, fits) in [
        (Wants::Code, TaskRole::Test, true),
        (Wants::Code, TaskRole::Code, true),
        (Wants::Answer, TaskRole::Answer, true),
        (Wants::Code, TaskRole::Answer, false),
        (Wants::Answer, TaskRole::Code, false),
        (Wants::Code, TaskRole::Expand, false),
    ] {
        let job = Job {
            wants,
            role,
            ..job("1")
        };
        assert_eq!(job.to_tuple(DEV).is_ok(), fits, "{wants} {role:?}");
    }
    // What agents leave out has the meaning that costs least.
    let plain = found("x");
    assert_eq!((plain.wants, plain.needed), (Wants::Code, false));
    let misspelt = json!({"title": "x", "need": true});
    assert!(serde_json::from_value::<Found>(misspelt).is_err());
}

/// Two passes of the flow rules at once, or one that is run again, make one change.
#[tokio::test]
async fn there_is_one_tuple_per_job() {
    let k = kernel();
    let flow = k.handle("flow").unwrap();
    let old = put(&flow, &job("1")).await;
    assert!(!out_kind(&flow, DEV, &job("1")).await.unwrap().created);

    let done = old.with_state(JobState::Done);
    let failed = old.with_state(JobState::Failed);
    let (a, b) = tokio::join!(
        transition(&flow, &old, &done, NOW),
        transition(&flow, &old, &failed, NOW)
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert!(a.is_some() != b.is_some());
    // The key is that of the successor now, not free for a moment.
    let commit = a.or(b).unwrap();
    assert!(commit.outs[0].created);
    assert!(!out_kind(&flow, DEV, &job("1")).await.unwrap().created);
    let jobs = scan_kind(&flow, &Job::template().ticket(TICKET), 10).await;
    assert_eq!(jobs.unwrap().items.len(), 1);
}

#[tokio::test]
async fn a_job_that_fails_again_is_another_problem() {
    let k = kernel();
    let flow = k.handle("flow").unwrap();
    let mut keys = Vec::new();
    let mut now = put(&flow, &job("1")).await;
    for state in [JobState::Failed, JobState::Open, JobState::Failed] {
        let step = transition(&flow, &now, &now.with_state(state), NOW).await;
        let successor = step.unwrap().unwrap().outs.remove(0).tuple;
        now = successor.try_into().unwrap();
        if state == JobState::Failed {
            keys.push(Problem::job_failed(&now));
            assert_eq!(
                keys.last(),
                Some(&format!("{TICKET}/failed:1#{}", now.id()))
            );
        }
    }
    assert_ne!(keys[0], keys[1]);
    let problem = Problem {
        key: keys[1].clone(),
        state: IssueState::Open,
        text: String::new(),
    };
    put(&flow, &problem).await;
    let open = scan_kind(&flow, &Problem::about(DEV, TICKET), 10).await;
    assert_eq!(open.unwrap().items.len(), 1);
}

/// The hub knows roles, not realms, and lets every owner and merge actor write these.
#[tokio::test]
async fn unsigned_tuples_count_by_who_wrote_them() {
    let (k, v) = (kernel(), verifier());
    let (by_hand, again) = ("discounts-1a2b3c", "acme.shop.12+3");
    let (open, withdrawn) = (TicketState::Open, TicketState::Withdrawn);
    for (who, id, state, counts) in [
        ("bridge", TICKET, open, true),
        ("flow", TICKET, open, true),
        ("ann", by_hand, open, true),
        ("carl", by_hand, open, false),
        // The name of an issue is not for an owner to give, whichever run it is.
        ("ann", TICKET, open, false),
        ("ann", again, open, false),
        ("ann", again, TicketState::Done, false),
        ("ann", "acme.shop.012", open, true),
        // But one of the realm's can be withdrawn.
        ("ann", TICKET, withdrawn, true),
        ("carl", TICKET, withdrawn, false),
    ] {
        let of_who = k.handle(who).unwrap();
        let of_id = Ticket {
            ticket: id.into(),
            state,
            ..ticket()
        };
        let written = put(&of_who, &of_id).await;
        assert_eq!(ticket_counts(&v, &written), counts, "{who} {id} {state}");
        // So a tuple that occupies the key can be taken away.
        let bridge = k.handle("bridge").unwrap();
        let taken = bridge.step(&Step::new().take(written.this()), NOW).await;
        assert!(taken.unwrap().is_some());
    }

    let bridge = k.handle("bridge").unwrap();
    let flow = k.handle("flow").unwrap();
    assert!(job_counts(&put(&flow, &job("1")).await));
    let wanted = FollowUp {
        ticket: TICKET.into(),
        realm: "shop".into(),
        number: 1,
        state: FollowUpState::Wanted,
        title: "t".into(),
        body: String::new(),
        url: None,
    };
    let first = put(&flow, &wanted).await;
    assert!(follow_up_counts(&first));
    let filed = FollowUp {
        state: FollowUpState::Filed,
        ..wanted.clone()
    };
    let step = transition(&bridge, &first, &filed, NOW).await.unwrap();
    let filed: Typed<FollowUp> = step.unwrap().outs.remove(0).tuple.try_into().unwrap();
    assert!(follow_up_counts(&filed));
    let made_up = FollowUp {
        number: 2,
        ..wanted
    };
    assert!(!follow_up_counts(&put(&bridge, &made_up).await));

    // Nobody but the flow makes jobs, and a merge actor's tests are nobody's ticket.
    for who in ["ann", "bridge", "agent-bob", "merge-shop"] {
        let out = out_kind(&k.handle(who).unwrap(), DEV, &job("2")).await;
        let denied = matches!(out, Err(VocabError::Space(SpaceError::Denied { .. })));
        assert!(denied, "{who}");
    }
}

/// Another owner cannot have the ticket of an issue withdrawn before it has a job.
#[tokio::test]
async fn an_owners_ticket_does_not_come_before_the_bridges() {
    let (k, v) = (kernel(), verifier());
    let of_bridge = put(&k.handle("bridge").unwrap(), &ticket()).await;
    let withdrawn = Ticket {
        realm: "pricing".into(),
        state: TicketState::Withdrawn,
        ..ticket()
    };
    let tuple = withdrawn.to_tuple(DEV).unwrap();
    let carl = k.handle("carl").unwrap();
    let of_carl = carl.out(tuple, OutOpts::new()).await.unwrap().tuple;
    let of_carl = Typed::<Ticket>::try_from(of_carl).unwrap();
    assert!(ticket_counts(&v, &of_carl) && of_carl.id() > of_bridge.id());
    let both = [of_bridge, of_carl];
    let in_force = |tickets| ticket_in_force(&v, tickets, &[], TICKET).map(|t| t.id());
    assert_eq!(in_force(&both[..]), Some(both[0].id()));
    // The owner of the realm puts the successor in its place.
    assert_eq!(in_force(&both[1..]), Some(both[1].id()));
}

#[tokio::test]
async fn the_newest_tests_of_the_realms_merge_actor_are_in_force() {
    let (k, v) = (kernel(), verifier());
    let of = |c: char, job: &str| Tests {
        ticket: TICKET.into(),
        job: job.into(),
        realm: "shop".into(),
        round: 1,
        base: commit('a'),
        commit: commit(c),
        diff: Digest::of_bytes("diff"),
        patch: 1,
        author: "bob".into(),
        touched: vec![],
    };
    let elsewhere = Tests {
        realm: "pricing".into(),
        ..of('9', "1")
    };
    let shop = k.handle("merge-shop").unwrap();
    let pricing = k.handle("merge-pricing").unwrap();
    let mut all = vec![put(&shop, &of('1', "1")).await];
    let in_force = |all: &[Typed<Tests>]| {
        let tests = tests_in_force(&v, all, "shop", TICKET, "1");
        tests.map(|t| t.commit.clone())
    };
    assert_eq!(in_force(&all), Some(commit('1')));
    // Both of these are newer. One is not that actor's business, and the other, which is, is not
    // about this job, whose number and ticket it names.
    all.push(put(&pricing, &of('2', "1")).await);
    all.push(put(&pricing, &elsewhere).await);
    all.push(put(&shop, &of('3', "2")).await);
    assert_eq!(in_force(&all), Some(commit('1')));
    all.push(put(&shop, &of('4', "1")).await);
    all.reverse();
    assert_eq!(in_force(&all), Some(commit('4')));
    assert_eq!(in_force(&all[1..4]), None);
}

/// Ann publishes a version of the policy of her realm that accepts work from these persons.
async fn accept_from(k: &Kernel, version: u64, persons: &[&str]) {
    put_policy(k, "ann", 2, version, persons).await;
}

/// The same with whatever key.
async fn put_policy(k: &Kernel, by: &str, key: u8, version: u64, persons: &[&str]) {
    let line = RequireLine {
        phase: Phase::Green,
        oracle: vec![OracleClass::PreExisting],
        subject: SubjectSelector::Candidate,
        fixture_old_path: None,
        expect: TestResult::Passed,
        min_runs: 1,
        applies_to: Some(vec![TaskRole::Code]),
        kit: None,
    };
    let policy = Policy {
        audience: Audience::new("hub"),
        realm: "shop".into(),
        version,
        signers: SignerRule::default(),
        require: vec![line],
        non_vacuity: NonVacuity::default(),
        independence: Independence::default(),
        patch_from: persons.iter().map(|p| p.to_string()).collect(),
        forbid_paths: vec![],
        human_approval: HumanApproval::None,
    };
    let policy = mas_vocab::kinds::Policy::sign(&policy, &KeyPair::from_seed([key; 32])).unwrap();
    // Without its key, which another version could have.
    let tuple = policy.to_tuple(DEV).unwrap();
    let by = k.handle(by).unwrap();
    by.out(tuple, OutOpts::new()).await.unwrap();
}

/// Puts out a task as `from` and has `who` answer it in one step with `reports` and patches for the
/// tasks named in `patches`.
async fn answer(
    k: &Kernel,
    from: &str,
    who: &str,
    task: &Task,
    reports: &[Report],
    patches: &[&str],
) -> Vec<Typed<Report>> {
    put(&k.handle(from).unwrap(), task).await;
    let who = k.handle(who).unwrap();
    let mine = Task::template().target(&task.target);
    let claimed = who.claim(&mine, LEASE, NOW).await.unwrap().unwrap();
    let mut step = Step::new().guard(claimed.consume());
    for report in reports {
        step = step.out_kind(DEV, report).unwrap();
    }
    for name in patches {
        step = step.out(mas_core::Tuple::new(DEV, Patch::KIND).field("task", *name));
    }
    let mut outs = who.step(&step, NOW).await.unwrap().unwrap().outs;
    outs.truncate(reports.len());
    let reports = outs.into_iter().map(|o| o.tuple.try_into().unwrap());
    reports.collect()
}

#[tokio::test]
async fn a_report_counts_if_its_step_consumed_the_task() {
    let (k, v) = (kernel(), verifier());
    accept_from(&k, 1, &["bob", "eve"]).await;
    let flow = k.handle("flow").unwrap();
    let task = |number: &str| job(number).task(1, TaskBrief::default(), None);
    let counted = |report: Typed<Report>| {
        let (flow, v) = (&flow, &v);
        async move {
            let task = answered_task(flow, v, &report).await.unwrap();
            task.map(|t| t.key())
        }
    };

    // The flow puts out the first round, and the realm's merge actor may the next.
    for (number, from) in [("1", "flow"), ("2", "merge-shop")] {
        let task = task(number);
        let written = answer(&k, from, "agent-bob", &task, &[report(&task)], &[]).await;
        assert_eq!(counted(written[0].clone()).await, Some(task.key()));
        let consumed = consumed_tasks(&flow, &written[0]).await.unwrap();
        assert_eq!(consumed.len(), 1);
    }
    // Others may put out tasks as well, and could answer them themselves.
    for (number, from) in [("3", "merge-pricing"), ("4", "carl")] {
        let task = task(number);
        let written = answer(&k, from, "agent-bob", &task, &[report(&task)], &[]).await;
        assert_eq!(counted(written[0].clone()).await, None, "{from}");
        assert_eq!(consumed_tasks(&flow, &written[0]).await.unwrap().len(), 1);
    }

    // Without a task, although there is one like that and somebody works on it.
    let five = task("5");
    put(&flow, &five).await;
    let eve = k.handle("agent-eve").unwrap();
    let by_eve = Report {
        author: "eve".into(),
        ..report(&five)
    };
    assert_eq!(counted(put(&eve, &by_eve).await).await, None);
    // With one, about another: that would be a job somebody else has.
    let six = task("6");
    let written = answer(&k, "flow", "agent-eve", &six, &[by_eve], &[]).await;
    assert_eq!(counted(written[0].clone()).await, None);
    // Under another name.
    let seven = task("7");
    let written = answer(&k, "flow", "agent-eve", &seven, &[report(&seven)], &[]).await;
    assert_eq!(counted(written[0].clone()).await, None);
}

#[tokio::test]
async fn one_step_gives_one_report_and_says_truly_if_there_is_a_patch() {
    let (k, v) = (kernel(), verifier());
    accept_from(&k, 1, &["bob"]).await;
    let flow = k.handle("flow").unwrap();
    for (number, offers, patched, counts) in [
        ("1", true, true, true),
        ("2", true, false, false),
        ("3", false, true, false),
    ] {
        let task = job(number).task(1, TaskBrief::default(), None);
        let one = Report {
            offers,
            ..report(&task)
        };
        let key = task.key();
        // A patch for something else is none for this.
        let patches = if patched { [key.as_str()] } else { ["shop/x"] };
        let two = [one.clone(), one];
        let written = answer(&k, "flow", "agent-bob", &task, &two, &patches).await;
        let first = answered_task(&flow, &v, &written[0]).await.unwrap();
        assert_eq!(first.is_some(), counts, "{number}");
        let second = answered_task(&flow, &v, &written[1]).await.unwrap();
        assert!(second.is_none());
    }
}

/// Any agent can take any task, so it is the owner who says whose word counts.
#[tokio::test]
async fn a_report_counts_if_the_realm_accepts_work_from_its_author() {
    let (k, v) = (kernel(), verifier());
    let flow = k.handle("flow").unwrap();
    let number = std::cell::Cell::new(0);
    let counts = |person: &'static str| {
        number.set(number.get() + 1);
        let task = job(&number.get().to_string()).task(1, TaskBrief::default(), None);
        let by = Report {
            author: person.into(),
            ..report(&task)
        };
        let (k, v, flow) = (&k, &v, &flow);
        async move {
            let agent = format!("agent-{person}");
            let written = answer(k, "flow", &agent, &task, &[by], &[]).await;
            answered_task(flow, v, &written[0]).await.unwrap().is_some()
        }
    };
    // Nobody has said anything.
    assert!(counts("ann").await);
    assert!(!counts("bob").await);
    // The owner of another realm has no say in it.
    put_policy(&k, "carl", 3, 9, &["eve"]).await;
    assert!(!counts("eve").await);

    accept_from(&k, 2, &["bob"]).await;
    assert!(counts("bob").await);
    assert!(!counts("eve").await);
    assert!(counts("ann").await, "though nobody names her");
    // An older one changes nothing, whenever it comes.
    accept_from(&k, 1, &["eve"]).await;
    assert!(counts("bob").await);
    assert!(!counts("eve").await);
    accept_from(&k, 3, &["eve"]).await;
    assert!(!counts("bob").await);
    assert!(counts("eve").await);
}

/// Nor does an owner count any more than her policy once her key is revoked.
#[tokio::test]
async fn an_owner_whose_key_is_revoked_has_no_say_in_reports() {
    let (k, v) = (kernel(), verifier());
    let flow = k.handle("flow").unwrap();
    accept_from(&k, 1, &["bob"]).await;
    let mut written = Vec::new();
    for (number, person) in [("1", "ann"), ("2", "bob")] {
        let task = job(number).task(1, TaskBrief::default(), None);
        let by = Report {
            author: person.into(),
            ..report(&task)
        };
        let agent = format!("agent-{person}");
        written.extend(answer(&k, "flow", &agent, &task, &[by], &[]).await);
    }
    let mut trust = v.trust_policy().clone();
    trust.version = 2;
    trust.revoked.push(Revocation {
        key_id: trust.keys[0].key_id.clone(),
        distrust_from_rev: 0,
    });
    let root = KeyPair::from_seed([1; 32]);
    let trust = sign_statement(&Statement::new(trust).unwrap(), &root).unwrap();
    let revoked = Verifier::new(root.public(), "hub", &trust).unwrap();
    for report in &written {
        let counts = |v| answered_task(&flow, v, report);
        assert!(counts(&v).await.unwrap().is_some());
        assert!(counts(&revoked).await.unwrap().is_none());
    }
}
