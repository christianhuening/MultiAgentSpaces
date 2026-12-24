//! The loop, in real time.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{commit, Setup};
use mas_core::{EventKind, MetaKey, Space, SpaceError};
use mas_demo::names;
use mas_flow::FlowConfig;
use mas_kernel::Kernel;
use mas_trust::{KeyPair, Role, TaskRole, TrustedKey};
use mas_vocab::kinds::{IssueState, Obligation, ObligationState, OpenTo, Problem, Task};
use mas_vocab::{rd_kind, Kind, TemplateOf, VocabError};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const SOON: Duration = Duration::from_secs(5);

fn start(
    s: &Setup,
    space: Arc<dyn Space>,
    config: FlowConfig,
) -> (CancellationToken, JoinHandle<Result<(), VocabError>>) {
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let rules = s.rules_on(space, config);
    let run = tokio::spawn(async move { rules.run(token).await });
    (cancel, run)
}

async fn expect<T: Kind>(s: &Setup, t: TemplateOf<T>) {
    let found = rd_kind(&s.flow(), &t, SOON).await.unwrap();
    assert!(found.is_some(), "{t:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn events_drive_two_copies_from_the_proposal_to_the_removal() {
    let s = Setup::new().await;
    // Far too long to matter: only events can make this test pass in time.
    let config = FlowConfig {
        resync: Duration::from_secs(600),
        ..Setup::config()
    };
    let copies = [(); 2].map(|()| start(&s, Arc::new(s.flow()), config.clone()));
    s.expand().await;
    for realm in ["b", "c", "d"] {
        expect(&s, Obligation::template().realm(realm)).await;
    }
    let alice = s.owner("alice");
    s.world
        .ask_question(&alice, "unit", "Pieces?")
        .await
        .unwrap();
    s.prove_all().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(s.tasks(TaskRole::Contract).await.is_empty());
    s.world
        .close_question(&alice, "unit", "Yes")
        .await
        .unwrap()
        .unwrap();
    expect(&s, Task::template().role(TaskRole::Contract)).await;

    let asked = Instant::now();
    for (cancel, run) in copies {
        cancel.cancel();
        run.await.unwrap().unwrap();
    }
    assert!(asked.elapsed() < Duration::from_secs(1));
    assert_eq!(s.tasks(TaskRole::Contract).await.len(), 1);
    // Each was put out once.
    let adapt = Task::template().role(TaskRole::Adapt).into();
    let events = s.flow().events(&adapt, 0, 1_000, Duration::ZERO).await;
    let mut events = events.unwrap().events;
    events.retain(|e| e.kind == EventKind::Out);
    assert_eq!(events.len(), 3);
}

/// Everything works except that waiting for events never tells anything.
#[tokio::test]
async fn resync_alone_is_enough() {
    use async_trait::async_trait;
    use mas_core::*;

    struct Deaf(mas_kernel::Handle);
    #[async_trait]
    impl Space for Deaf {
        async fn out(&self, tuple: Tuple, opts: OutOpts) -> Result<OutResult> {
            self.0.out(tuple, opts).await
        }
        async fn rd(&self, t: &Template, d: Duration) -> Result<Option<Stored>> {
            self.0.rd(t, d).await
        }
        async fn scan(&self, t: &Template, n: usize) -> Result<Snapshot> {
            self.0.scan(t, n).await
        }
        async fn events(
            &self,
            t: &Template,
            from: u64,
            max: usize,
            d: Duration,
        ) -> Result<EventBatch> {
            if d.is_zero() {
                return self.0.events(t, from, max, d).await;
            }
            tokio::time::sleep(d).await;
            Ok(EventBatch {
                events: Vec::new(),
                next_rev: from,
            })
        }
        async fn claim(&self, t: &Template, l: Duration, d: Duration) -> Result<Option<Claimed>> {
            self.0.claim(t, l, d).await
        }
        async fn renew(&self, id: u64, fence: u64, l: Duration) -> Result<Lease> {
            self.0.renew(id, fence, l).await
        }
        async fn release(&self, id: u64, fence: u64, why: &str) -> Result<()> {
            self.0.release(id, fence, why).await
        }
        async fn fail(&self, id: u64, fence: u64, why: &str) -> Result<()> {
            self.0.fail(id, fence, why).await
        }
        async fn step(&self, step: &Step, d: Duration) -> Result<Option<Commit>> {
            self.0.step(step, d).await
        }
    }

    let s = Setup::new().await;
    let config = FlowConfig {
        resync: Duration::from_millis(20),
        ..Setup::config()
    };
    let (cancel, run) = start(&s, Arc::new(Deaf(s.flow())), config);
    s.expand().await;
    for realm in ["b", "c", "d"] {
        expect(&s, Obligation::template().realm(realm)).await;
    }
    s.prove_all().await;
    expect(&s, Task::template().role(TaskRole::Contract)).await;
    cancel.cancel();
    run.await.unwrap().unwrap();
}

/// A merge actor whose key is new may be faster than the policy that says so.
#[tokio::test]
async fn a_new_trust_policy_wakes_the_loop() {
    let s = Setup::new().await;
    let config = FlowConfig {
        resync: Duration::from_secs(600),
        ..Setup::config()
    };
    let (cancel, run) = start(&s, Arc::new(s.flow()), config);
    let new = KeyPair::from_seed([7; 32]);
    let record = s.merge_record("a", TaskRole::Expand, s.world.d1(), commit(1));
    s.plant("a", &s.signed_by(&new, record)).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(s.all::<Obligation>().await.is_empty());
    let entry = TrustedKey::new(new.public(), Role::MergeActor, "merge-a", &["a"]);
    s.trust(names::ROOT, 2, |t| t.keys.push(entry)).await;
    expect(&s, Obligation::template().realm("b")).await;
    cancel.cancel();
    run.await.unwrap().unwrap();
}

#[tokio::test]
async fn the_loop_wakes_up_when_a_task_is_due_to_stall() {
    let s = Setup::new().await;
    // The hub's clock stands still in these tests, so take one that does not.
    let kernel = Kernel::in_memory(s.world.kernel_config()).unwrap();
    s.world.seed(|p| kernel.handle(p)).await.unwrap();
    let s = Setup { kernel, ..s };
    s.world
        .propose_change(&s.owner("alice"))
        .await
        .unwrap()
        .unwrap();
    let config = FlowConfig {
        resync: Duration::from_secs(600),
        stall_after: Duration::from_millis(100),
        ..FlowConfig::default()
    };
    let (cancel, run) = start(&s, Arc::new(s.flow()), config);
    s.expand().await;
    for realm in ["b", "c", "d"] {
        let stalled = Obligation::template()
            .realm(realm)
            .state(ObligationState::Stalled);
        expect(&s, stalled).await;
        let open = Task::template().realm(realm).open_to(OpenTo::Delegates);
        expect(&s, open.meta(MetaKey::Leased, false)).await;
    }
    cancel.cancel();
    run.await.unwrap().unwrap();
}

#[tokio::test]
async fn the_loop_outlives_an_outage_but_not_a_refusal() {
    let s = Setup::new().await;
    let config = FlowConfig {
        retry_pause: Duration::from_millis(5),
        ..Setup::config()
    };
    let (cancel, run) = start(&s, Arc::new(s.flow()), config.clone());
    s.kernel.shutdown().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!run.is_finished());
    cancel.cancel();
    run.await.unwrap().unwrap();

    // Whoever may not do the work is told so.
    let s = Setup::new().await;
    s.expand().await;
    s.merge("b", TaskRole::Adapt, s.world.d1(), commit(1)).await;
    let (_cancel, run) = start(&s, Arc::new(s.owner("alice")), config);
    let refused = tokio::time::timeout(SOON, run).await.unwrap().unwrap();
    assert!(
        matches!(refused, Err(VocabError::Space(SpaceError::Denied { .. }))),
        "{refused:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn over_http_abandoned_polls_do_not_pile_up() {
    use mas_client::Client;
    use mas_server::{serve_on, BlobDir, Limits, ServerState, TokenEntry};
    use mas_vocab::{out_kind, DEFAULT_SPACE};

    let s = Setup::new().await;
    let mut config = s.world.kernel_config();
    // Room for a few passes' polls, not for those of all passes.
    config.limits.max_waiters_per_principal = 100;
    let kernel = Kernel::in_memory(config).unwrap();
    s.world.seed(|p| kernel.handle(p)).await.unwrap();
    let tokens = [TokenEntry::new(names::FLOW, "token-of-flow")];
    let blobs = BlobDir::open(s.dir.path().join("http-blobs")).unwrap();
    let state = ServerState::new(blobs, &tokens, Limits::default()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = serve_on(listener, kernel.clone(), state).unwrap();
    let s = Setup { kernel, ..s };
    let alice = s.owner("alice");
    s.world.propose_change(&alice).await.unwrap().unwrap();

    // Neither the resync nor a retry can save the day.
    let config = FlowConfig {
        resync: Duration::from_secs(600),
        retry_pause: Duration::from_secs(600),
        ..Setup::config()
    };
    let client = Client::new(&server.url(), "token-of-flow").unwrap();
    let (cancel, run) = start(&s, Arc::new(client), config);
    for n in 0..60 {
        let problem = Problem {
            key: format!("elsewhere/{n}"),
            state: IssueState::Closed,
            text: "Noise".into(),
        };
        out_kind(&alice, DEFAULT_SPACE, &problem).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    s.expand().await;
    for realm in ["b", "c", "d"] {
        expect(&s, Obligation::template().realm(realm)).await;
    }
    s.prove_all().await;
    expect(&s, Task::template().role(TaskRole::Contract)).await;
    cancel.cancel();
    run.await.unwrap().unwrap();
    server.shutdown().await.unwrap();
}
