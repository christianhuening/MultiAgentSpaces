//! The scenario's writes against a real kernel under default-deny rules.

#[macro_use]
mod common;

use mas_core::{Space, SpaceError, Verb};
use mas_demo::{names, repo_fixtures_dir, DemoError, DemoOptions, DemoWorld, Language, CONTRACT};
use mas_kernel::{Handle, Kernel};
use mas_trust::{is_patch_author_admitted, Admission, DelegationRefusal, TaskRole, Verifier};
use mas_vocab::kinds::*;
use mas_vocab::{out_kind, scan_kind, Kind, SignedKind, Typed, VocabError, DEFAULT_SPACE};
use tempfile::TempDir;

struct Setup {
    _dir: TempDir,
    world: DemoWorld,
    kernel: Kernel,
}

impl Setup {
    async fn new(options: DemoOptions) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let fixtures = options.language.fixtures_dir();
        let world = DemoWorld::create(&fixtures, dir.path(), options)
            .await
            .unwrap();
        let config = world.kernel_config();
        assert!(!config.open_mode);
        let kernel = Kernel::in_memory(config).unwrap();
        world.seed(|p| kernel.handle(p)).await.unwrap();
        Setup {
            _dir: dir,
            world,
            kernel,
        }
    }

    fn handle(&self, name: &str) -> Handle {
        self.kernel.handle(name).unwrap()
    }

    fn owner(&self, person: &str) -> Handle {
        self.handle(&names::owner(person))
    }

    async fn all<T: Kind>(&self) -> Vec<Typed<T>> {
        let flow = self.handle(names::FLOW);
        let snapshot = scan_kind(&flow, &T::template(), 100).await.unwrap();
        assert!(snapshot.malformed.is_empty());
        snapshot.items
    }

    /// Every tuple of a signed kind verifies with what the hub observed.
    async fn verify_all<T: SignedKind>(&self, count: usize) {
        let items = self.all::<T>().await;
        assert_eq!(items.len(), count, "{}", T::KIND);
        for item in items {
            item.verify(self.world.verifier()).unwrap();
        }
    }
}

fn written_in(language: Language) -> DemoOptions {
    DemoOptions {
        language,
        ..DemoOptions::default()
    }
}

in_each_language! {
    seeding_writes_the_starting_state_as_the_right_principals,
    a_change_is_proposed_once,
    an_opened_world_takes_part_in_the_scenario,
    alice_may_patch_realm_d_outside_its_tests,
}

async fn seeding_writes_the_starting_state_as_the_right_principals(language: Language) {
    let s = Setup::new(written_in(language)).await;
    let realms = s.all::<Realm>().await;
    let names: Vec<_> = realms.iter().map(|r| r.realm.as_str()).collect();
    assert_eq!(names, ["a", "b", "c", "d"]);
    for r in &realms {
        assert_eq!(r.envelope.author, names::owner(&r.owner));
        assert_eq!(r.envelope.owner.as_deref(), Some(r.owner.as_str()));
        assert_eq!(r.item, s.world.realm(&r.realm).unwrap().tuple);
    }
    let lineage = s.all::<Lineage>().await;
    assert_eq!(lineage.len(), 1);
    assert_eq!(lineage[0].head, s.world.d0());
    let consumers: Vec<_> = s.all::<Dependency>().await;
    let consumers: Vec<_> = consumers.iter().map(|d| d.realm.as_str()).collect();
    assert_eq!(consumers, ["b", "c", "d"]);

    // A verifier that knows only the root key gets the rest from the space.
    let trust = s.all::<TrustPolicy>().await;
    assert_eq!(trust.len(), 1);
    assert_eq!(trust[0].envelope.author, names::ADMIN);
    let verifier = Verifier::new(
        s.world.root_public(),
        s.world.space_id(),
        &trust[0].item.envelope,
    )
    .unwrap();
    assert_eq!(verifier.trust_policy(), s.world.verifier().trust_policy());
    s.verify_all::<Policy>(4).await;
    s.verify_all::<TestKit>(3).await;

    // Again: nothing changes.
    let rev = s.kernel.rev().await.unwrap();
    s.world.seed(|p| s.kernel.handle(p)).await.unwrap();
    assert_eq!(s.kernel.rev().await.unwrap(), rev);
}

#[tokio::test]
async fn a_dependency_can_be_left_out() {
    let s = Setup::new(DemoOptions {
        omit_dependencies: vec!["c".into()],
        ..DemoOptions::default()
    })
    .await;
    let consumers = s.all::<Dependency>().await;
    let consumers: Vec<_> = consumers.iter().map(|d| d.realm.as_str()).collect();
    assert_eq!(consumers, ["b", "d"]);
    assert_eq!(s.all::<Realm>().await.len(), 4);
}

#[tokio::test]
async fn an_agent_may_write_neither_policy_nor_evidence() {
    let s = Setup::new(DemoOptions::default()).await;
    let agent = s.handle(&names::agent("alice"));
    let who = agent.principal().clone();
    assert_eq!(who.owner.as_deref(), Some("alice"));
    assert!(who.provider.is_some());

    // Genuine content; it is the principal that is wrong.
    let policy = &s.world.provider().signed_policy;
    let mut evidence = mas_core::Tuple::new(DEFAULT_SPACE, Evidence::KIND);
    evidence.payload = policy.to_tuple(DEFAULT_SPACE).unwrap().payload;
    let results = [
        out_kind(&agent, DEFAULT_SPACE, policy).await,
        agent
            .out(evidence.clone(), Default::default())
            .await
            .map_err(VocabError::from),
        // Nor does an owner write evidence.
        s.owner("alice")
            .out(evidence, Default::default())
            .await
            .map_err(VocabError::from),
    ];
    for result in results {
        assert!(
            matches!(
                result,
                Err(VocabError::Space(SpaceError::Denied {
                    verb: Verb::Out,
                    ..
                }))
            ),
            "{result:?}"
        );
    }
    // The same through the scenario: only an owner can move the lineage.
    let proposal = s.world.propose_change(&agent).await;
    assert!(matches!(
        proposal,
        Err(DemoError::Vocab(VocabError::Space(
            SpaceError::Denied { .. }
        )))
    ));
    assert!(s.world.propose_change(&s.owner("alice")).await.is_ok());
    assert!(matches!(
        s.kernel.handle("owner-eve"),
        Err(SpaceError::UnknownPrincipal { .. })
    ));
}

async fn a_change_is_proposed_once(language: Language) {
    let s = Setup::new(written_in(language)).await;
    let alice = s.owner("alice");
    let commit = s.world.propose_change(&alice).await.unwrap().unwrap();
    assert!(commit.outs.iter().all(|o| o.created));
    assert!(s.world.propose_change(&alice).await.unwrap().is_none());

    let lineage = s.all::<Lineage>().await;
    assert_eq!(lineage.len(), 1);
    assert_eq!(lineage[0].head, s.world.d1());
    let changes = s.all::<Change>().await;
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].item, s.world.change());
    let tasks = s.all::<Task>().await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].role, TaskRole::Expand);
    assert_eq!(
        tasks[0].key(),
        format!("a/expand/{CONTRACT}/{}/1", s.world.d1())
    );
    assert_eq!(tasks[0].base_hint.as_ref(), Some(&s.world.provider().head));
    // The provider's agent and everybody else are told about the switch.
    let switch = match language {
        Language::Python => "MAS_OLD_PATH",
        Language::Go => mas_go::OLD_PATH_OFF_TAG,
    };
    assert!(tasks[0].brief.objective.contains(switch));
    assert!(changes[0].description.contains(switch));
    assert!(tasks[0]
        .brief
        .expected_output
        .contains(language.contract_file()));
}

/// One process sets the space up, another one plays.
async fn an_opened_world_takes_part_in_the_scenario(language: Language) {
    let dir = tempfile::tempdir().unwrap();
    let options = written_in(language);
    let made = DemoWorld::create(&language.fixtures_dir(), dir.path(), options)
        .await
        .unwrap();
    let kernel = Kernel::in_memory(made.kernel_config()).unwrap();
    made.seed(|p| kernel.handle(p)).await.unwrap();
    let rev = kernel.rev().await.unwrap();

    let s = Setup {
        world: DemoWorld::open(dir.path()).unwrap(),
        _dir: dir,
        kernel,
    };
    // It would have seeded the same.
    s.world.seed(|p| s.kernel.handle(p)).await.unwrap();
    assert_eq!(s.kernel.rev().await.unwrap(), rev);

    let alice = s.owner("alice");
    assert!(s.world.propose_change(&alice).await.unwrap().is_some());
    assert!(made.propose_change(&alice).await.unwrap().is_none());
    let dave = s.owner("dave");
    let out = s.world.delegate(&dave, "d", "alice").await.unwrap();
    assert!(out.created);
    let delegation = &s.all::<Delegation>().await[0];
    delegation.verify(made.verifier()).unwrap();
    s.verify_all::<TestKit>(3).await;
}

async fn alice_may_patch_realm_d_outside_its_tests(language: Language) {
    let s = Setup::new(written_in(language)).await;
    let policy = &s.world.realm("d").unwrap().policy;
    let dave = s.owner("dave");
    let out = s.world.delegate(&dave, "d", "alice").await.unwrap();
    assert!(out.created);
    s.verify_all::<Delegation>(1).await;

    let tuple = &s.all::<Delegation>().await[0];
    let now = tuple.observed().time.unwrap();
    let verified = [tuple.verify(s.world.verifier()).unwrap()];
    assert_eq!(verified[0].signers()[0].subject, "dave");
    let admit = |author, touched: &[&str]| {
        is_patch_author_admitted(policy, author, &verified, now, CONTRACT, touched)
    };
    let (sources, test): (&[&str], _) = match language {
        Language::Python => (
            &["label_printer/__init__.py"],
            "tests/test_label_printer.py",
        ),
        Language::Go => (
            &["labelprinter/labelprinter.go", "cmd/label-printer/main.go"],
            "labelprinter/labelprinter_test.go",
        ),
    };
    assert!(matches!(admit("alice", sources), Admission::Delegated(_)));
    let Admission::Refused(why) = admit("alice", &[sources[0], test]) else {
        panic!("a patch to the tests was admitted");
    };
    assert_eq!(
        why[0].1,
        DelegationRefusal::PathsOutsideAllowlist(vec![test.into()])
    );
    assert!(!admit("bob", sources).is_admitted());
    // The paths meant are paths that exist.
    let service = language.fixtures_dir().join("service-d");
    for path in sources.iter().chain([&test]) {
        assert!(service.join(path).is_file(), "{path}");
    }
}

#[tokio::test]
async fn a_question_is_asked_by_an_agent_and_closed_by_an_owner() {
    let s = Setup::new(DemoOptions::default()).await;
    let carol = s.handle(&names::agent("carol"));
    let (w, alice) = (&s.world, s.owner("alice"));
    let locus = "quantity-type";
    let asked = w.ask_question(&carol, locus, "Can it be negative?").await;
    assert!(asked.unwrap().created);
    assert!(w.close_question(&carol, locus, "No.").await.is_err());
    assert!(w
        .close_question(&alice, "other", "No.")
        .await
        .unwrap()
        .is_none());
    let closed = w.close_question(&alice, locus, "No.").await.unwrap();
    assert!(closed.is_some());
    let questions = s.all::<Question>().await;
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].state, IssueState::Closed);
    assert_eq!(questions[0].text, "Can it be negative?");
    assert_eq!(questions[0].answer.as_deref(), Some("No."));
    assert!(w
        .close_question(&alice, locus, "No.")
        .await
        .unwrap()
        .is_none());
}

/// Actors run on multi-threaded runtimes, so the futures must be `Send`.
#[allow(dead_code)]
fn futures_are_send(world: &DemoWorld, kernel: &Kernel, space: &Handle) {
    fn send<T: Send>(_: T) {}
    let dir = repo_fixtures_dir();
    send(DemoWorld::create(&dir, &dir, DemoOptions::default()));
    send(world.seed(|p| kernel.handle(p)));
    send(world.propose_change(space));
    send(world.delegate(space, "d", "alice"));
    send(world.ask_question(space, "x", "y"));
    send(world.close_question(space, "x", "y"));
}
