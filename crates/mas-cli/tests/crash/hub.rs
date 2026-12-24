//! The hub is killed.

use std::time::{Duration, Instant};

use mas_client::ClientConfig;
use mas_core::{EventKind, Space, SpaceError, Step, Stored, Template, Timestamp, Tuple};
use mas_demo::names;
use mas_trust::TaskRole;
use mas_vocab::kinds::{MergeIntent, MergeRecord, Patch, Task, VerifyRequest};
use mas_vocab::{Kind, Typed};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::stage::{actors, Gate, Setup, Stage, HUB};

/// Clients that commit one step after the other for as long as they are let, so that a hub
/// that is killed is in the middle of a commit.
struct Hammer {
    stop: CancellationToken,
    chains: JoinSet<Chain>,
}

/// Every step of a chain takes the tuple that the step before has made.
struct Chain {
    name: String,
    /// Revisions of the steps the client was told of.
    commits: Vec<u64>,
    /// Steps that got no answer at first.
    interrupted: usize,
}

impl Hammer {
    const CHAINS: usize = 4;

    fn start(stage: &Stage) -> Self {
        let owner = stage.world.participant(&names::owner("alice")).unwrap();
        let space = owner.space().clone().with_config(ClientConfig {
            retries: 0,
            ..ClientConfig::default()
        });
        let stop = CancellationToken::new();
        let mut chains = JoinSet::new();
        for n in 0..Self::CHAINS {
            chains.spawn(chain(space.clone(), format!("hammer-{n}"), stop.clone()));
        }
        Hammer { stop, chains }
    }

    /// Ends the chains and checks that each step took effect exactly once, however often
    /// it was sent.
    async fn check(mut self, stage: &Stage) {
        self.stop.cancel();
        let space = stage.observer.space();
        let mut log = Vec::new();
        loop {
            let from = log.last().map_or(0, |r: &mas_core::LogRecord| r.rev);
            match space.log(from, 1_000).await.unwrap() {
                more if more.is_empty() => break,
                more => log.extend(more),
            }
        }
        let restarts: Vec<u64> = log
            .iter()
            .filter(|r| r.op == "restart")
            .map(|r| r.rev)
            .collect();
        let (mut interrupted, mut steps) = (0, 0);
        while let Some(chain) = self.chains.join_next().await {
            let chain = chain.unwrap();
            interrupted += chain.interrupted;
            steps += chain.commits.len();
            let logged = log.iter().filter(|r| {
                let key = r.idem.as_ref();
                key.is_some_and(|key| key.starts_with(&format!("{}/", chain.name)))
            });
            let logged: Vec<u64> = logged.map(|r| r.rev).collect();
            assert_eq!(logged, chain.commits, "{}", chain.name);
            let last = (chain.commits.len() - 1).to_string();
            let found = space.scan(&link(&chain.name, None), 10).await.unwrap();
            let found = found.tuples.iter().map(|t| t.tuple.get_str("locus"));
            assert_eq!(found.collect::<Vec<_>>(), [Some(last.as_str())]);
        }
        eprintln!(
            "{steps} steps, {interrupted} requests without an answer, {} restarts",
            restarts.len()
        );
        assert!(
            interrupted >= restarts.len(),
            "the hub was idle when killed"
        );
    }
}

fn link(chain: &str, n: Option<usize>) -> Template {
    let any = Template::new("dev", "question").eq("contract", chain);
    let locus = n.map(|n| n.to_string());
    locus.into_iter().fold(any, |t, n| t.eq("locus", n))
}

async fn chain(space: mas_client::Client, name: String, stop: CancellationToken) -> Chain {
    let mut chain = Chain {
        name,
        commits: Vec::new(),
        interrupted: 0,
    };
    for n in 0.. {
        if n > 0 && stop.is_cancelled() {
            break;
        }
        let next = Tuple::new("dev", "question")
            .field("contract", chain.name.as_str())
            .field("locus", n.to_string())
            .field("state", "closed")
            .payload(serde_json::json!({ "text": "next" }));
        let mut step = Step::new().out(next);
        if n > 0 {
            step = step.take(link(&chain.name, Some(n - 1)));
        }
        let step = step.idem(format!("{}/{n}", chain.name));
        loop {
            match space.step(&step, Duration::ZERO).await {
                Ok(Some(commit)) => {
                    chain.commits.push(commit.rev);
                    break;
                }
                Ok(None) => panic!("{} lost its tuple before step {n}", chain.name),
                Err(SpaceError::Unavailable { .. }) => chain.interrupted += 1,
                Err(e) => panic!("{}: {e}", chain.name),
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    chain
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_killed_at_every_turn_loses_nothing() {
    let mut stage = Stage::busy(Setup::default()).await;
    let hammer = Hammer::start(&stage);
    for round in 0u64.. {
        let turn = match round {
            0 => stage.claimed::<Task>(|_| true).await.0,
            1 => stage.event::<Patch>("a patch", |_, _| true).await.0,
            2 => stage.event::<MergeIntent>("an intent", |_, _| true).await.0,
            3 => stage.event::<MergeRecord>("a merge", |_, _| true).await.0,
            4 => stage.claimed::<Task>(|t| t.role == TaskRole::Adapt).await.0,
            5 => stage.claimed::<VerifyRequest>(|_| true).await.0,
            6 => {
                let adapted = |_: &_, i: &Typed<MergeIntent>| i.role == TaskRole::Adapt;
                stage
                    .event("the intent to merge a consumer", adapted)
                    .await
                    .0
            }
            7 => {
                let removal = |_: &_, t: &Typed<Task>| t.role == TaskRole::Contract;
                stage.event("the removal task", removal).await.0
            }
            8 => {
                let removal = |_: &_, i: &Typed<MergeIntent>| i.role == TaskRole::Contract;
                stage.event("the intent to remove", removal).await.0
            }
            _ => break,
        };
        // Not always at the same distance from the last commit.
        tokio::time::sleep(Duration::from_micros(turn.rev % 7 * 300)).await;
        stage.restart(HUB);
    }
    stage.removal().await;
    hammer.check(&stage).await;
    stage.finish().await;
}

fn now() -> Timestamp {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    Timestamp(i64::try_from(now.unwrap().as_millis()).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_keeps_its_remaining_time() {
    let mut stage = Stage::open(Setup::default()).await;
    stage.propose().await;
    let lease = Duration::from_secs(2);
    let alice = stage.world.participant(&names::agent("alice")).unwrap();
    let any = Template::new("dev", Task::KIND);
    let task = alice.space().claim(&any, lease, Duration::ZERO).await;
    let task = task.unwrap().unwrap();

    tokio::time::sleep(lease / 4).await;
    let killed = now().0;
    stage.kill(HUB);
    tokio::time::sleep(lease * 5 / 4).await;
    let started = now().0;
    stage.start(HUB);
    let ready = now().0;

    let found = stage.observer.space().rd(&any, Duration::ZERO).await;
    let found = found.unwrap().unwrap();
    assert_eq!(found.envelope.attempt, 0);
    let ends = |t: &Stored| t.envelope.lease.as_ref().unwrap().expires_at.0;
    let moved = ends(&found) - ends(&task.tuple);
    // The hub knows only to the next heartbeat when it went down, and errs to the
    // advantage of whoever holds a lease.
    let heartbeat = i64::try_from(stage.world.world.kernel_config().heartbeat_ms).unwrap();
    assert!(moved >= started - killed, "moved by {moved} ms only");
    assert!(moved <= ready - killed + heartbeat, "moved by {moved} ms");
    let (id, fence) = (task.id(), task.fence);
    alice.space().renew(id, fence, lease).await.unwrap();
    alice.space().release(id, fence, "").await.unwrap();
}

/// Everybody at work, with the expanded provider merged: bob's agent and a test run wait to
/// be let go, and the merge actors of c and d wait for evidence. Returns the two gates and
/// the number of the start that each of them holds.
async fn at_work(lease: Duration) -> (Stage, [(Gate, usize); 2]) {
    let mut stage = Stage::open(Setup {
        lease,
        gated: vec!["bob", names::RUNNER],
    })
    .await;
    let consumers = ["bob", "carol", "dave"].map(names::agent);
    let (late, first): (Vec<_>, Vec<_>) = actors()
        .into_iter()
        .partition(|name| consumers.contains(name));
    first.iter().for_each(|name| stage.start(name));
    stage.propose().await;
    stage.event::<MergeRecord>("a merge", |_, _| true).await;
    // The runner has nothing to do now.
    let (agent, tests) = (stage.gate("bob"), stage.gate(names::RUNNER));
    let next = tests.count() + 1;
    tests.hold(next);
    agent.hold(1);
    late.iter().for_each(|name| stage.start(name));
    agent.begun(1).await;
    tests.begun(next).await;
    for realm in ["c", "d"] {
        stage.claimed::<Patch>(|p| p.realm == realm).await;
    }
    (stage, [(agent, 1), (tests, next)])
}

/// The hub is away for longer than anything is leased, and the agent and the test run finish
/// in the meantime.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_outage_costs_nobody_an_attempt() {
    let lease = Duration::from_secs(4);
    let (mut stage, held) = at_work(lease).await;
    stage.kill(HUB);
    tokio::time::sleep(lease / 2).await;
    held.iter().for_each(|(gate, n)| gate.let_go(*n));
    tokio::time::sleep(lease * 3 / 4).await;
    stage.start(HUB);
    stage.removal().await;
    for kind in [Task::KIND, Patch::KIND, VerifyRequest::KIND] {
        let any = Template::new("dev", kind);
        let events = stage
            .observer
            .space()
            .events(&any, 0, 10_000, Duration::ZERO);
        let expired = events.await.unwrap().events.into_iter();
        let expired: Vec<_> = expired.filter(|e| e.kind == EventKind::Expired).collect();
        assert!(expired.is_empty(), "{expired:#?}");
    }
    stage.finish().await;
}

/// A hub that hangs accepts connections and never answers. Everybody can be asked to stop
/// all the same, whatever they are doing, and what they held is done later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_that_hangs_keeps_nobody_from_stopping() {
    let (mut stage, held) = at_work(Duration::from_secs(3)).await;
    stage.freeze(HUB);
    let asked = Instant::now();
    actors().iter().for_each(|name| stage.ask_to_end(name));
    for name in actors() {
        let status = stage.ended(&name);
        assert!(status.success(), "{name} ended with {status}");
        eprintln!("{name} ended after {:?}", asked.elapsed());
    }
    let took = asked.elapsed();
    assert!(took < Duration::from_secs(12), "it took them {took:?}");
    stage.no_strays().await;
    held.iter().for_each(|(gate, n)| gate.let_go(*n));
    stage.thaw(HUB);
    actors().iter().for_each(|name| stage.start(name));
    stage.finish().await;
}
