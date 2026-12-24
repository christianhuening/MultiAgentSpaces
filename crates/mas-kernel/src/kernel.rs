use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use mas_core::{
    Claimed, Commit, EventBatch, Lease, LogRecord, OutOpts, OutResult, Principal, Result, Snapshot,
    Space, SpaceError, Step, Stored, Template, Tuple,
};
use tokio::sync::oneshot;

use crate::engine::ReplayReport;
use crate::state::Key;
use crate::{Clock, Config, Engine, Location, SystemClock};

/// How long the kernel's thread sleeps when nothing is waiting or timed.
const IDLE: Duration = Duration::from_secs(60);
/// Longest pause between two tries to expire what is due while the store fails.
const MAX_RETRY: Duration = Duration::from_secs(1);
/// How long the same failure is not logged again.
const QUIET: Duration = Duration::from_secs(60);
/// How often waiters whose caller has gone away are dropped.
const PURGE_EVERY: Duration = Duration::from_secs(1);

/// A running space. Cheap to clone; the space closes when the last clone and the last
/// [`Handle`] are gone, or on [`Kernel::shutdown`].
#[derive(Clone)]
pub struct Kernel {
    config: Arc<Config>,
    tx: Sender<Cmd>,
}

/// Access to a [`Kernel`] as one principal; implements [`Space`].
#[derive(Clone)]
pub struct Handle {
    who: Arc<Principal>,
    tx: Sender<Cmd>,
}

type Interest = Box<dyn FnOnce(&Engine) -> HashSet<Key> + Send>;

enum Cmd {
    Call(Box<dyn FnOnce(&mut Engine) + Send>),
    Wait {
        who: Arc<Principal>,
        /// `None` waits forever.
        deadline: Option<Instant>,
        interest: Interest,
        waiter: Box<dyn Waiter>,
    },
    Shutdown(oneshot::Sender<Result<()>>),
}

fn closed() -> SpaceError {
    SpaceError::unavailable("the kernel has shut down")
}

async fn call<T: Send + 'static>(
    tx: &Sender<Cmd>,
    f: impl FnOnce(&mut Engine) -> Result<T> + Send + 'static,
) -> Result<T> {
    let (reply, answer) = oneshot::channel();
    tx.send(Cmd::Call(Box::new(move |engine| {
        let _ = reply.send(f(engine));
    })))
    .map_err(|_| closed())?;
    answer.await.map_err(|_| closed())?
}

impl Kernel {
    /// Opens or creates the space stored in a file.
    pub fn open(path: impl AsRef<Path>, config: Config) -> Result<Kernel> {
        Self::open_with_clock(
            &Location::from(path.as_ref()),
            config,
            Arc::new(SystemClock::new()),
        )
    }

    /// Creates a space that lives in memory only.
    pub fn in_memory(config: Config) -> Result<Kernel> {
        Self::open_with_clock(&Location::Memory, config, Arc::new(SystemClock::new()))
    }

    /// Opens a space that takes lease, backoff and time-to-live instants from `clock`.
    /// Timeouts of blocking operations always run in real time.
    pub fn open_with_clock(
        location: &Location,
        config: Config,
        clock: Arc<dyn Clock>,
    ) -> Result<Kernel> {
        let engine = Engine::open(location, config.clone(), clock.clone())?;
        let (tx, rx) = channel();
        let writer = Writer::new(engine, clock);
        std::thread::Builder::new()
            .name("mas-kernel".into())
            .spawn(move || writer.run(rx))
            .map_err(|e| SpaceError::internal(format!("cannot start the kernel thread: {e}")))?;
        Ok(Kernel {
            config: Arc::new(config),
            tx,
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn space_id(&self) -> &str {
        &self.config.space_id
    }

    /// A handle acting as the named principal. Whoever calls this has authenticated it.
    pub fn handle(&self, principal: &str) -> Result<Handle> {
        Ok(Handle {
            who: Arc::new(self.config.resolve(principal)?),
            tx: self.tx.clone(),
        })
    }

    /// The revision of the last commit.
    pub async fn rev(&self) -> Result<u64> {
        call(&self.tx, |e| Ok(e.rev())).await
    }

    /// Raw log records after `from_rev`, at most `max`. Not subject to permissions.
    pub async fn log(&self, from_rev: u64, max: usize) -> Result<Vec<LogRecord>> {
        call(&self.tx, move |e| e.log(from_rev, max)).await
    }

    /// Rebuilds the state from the log and compares.
    pub async fn verify_replay(&self) -> Result<ReplayReport> {
        call(&self.tx, |e| e.verify_replay()).await
    }

    /// Reads the clock, expires what is due and serves whoever was waiting for it.
    /// Returns once that is done.
    pub async fn tick(&self) -> Result<()> {
        call(&self.tx, Engine::tick).await
    }

    /// Closes the space. Waiting and later operations fail as unavailable. Once this
    /// returns the database file can be opened again.
    pub async fn shutdown(&self) -> Result<()> {
        let (reply, answer) = oneshot::channel();
        self.tx.send(Cmd::Shutdown(reply)).map_err(|_| closed())?;
        answer.await.map_err(|_| closed())?
    }
}

/// An operation that has not succeeded yet.
trait Waiter: Send {
    /// Tries once. Returns whether it is finished; it always is if this is the last try.
    fn attempt(&mut self, engine: &mut Engine, last: bool) -> bool;
    /// Finishes with an error instead of waiting.
    fn refuse(&mut self, e: SpaceError);
    /// Whether nobody is interested in the answer any more.
    fn abandoned(&self) -> bool;
}

struct Pending<T, F, U> {
    reply: Option<oneshot::Sender<Result<Option<T>>>>,
    op: F,
    /// Called with a result that could not be delivered.
    undelivered: U,
}

impl<T, F, U> Waiter for Pending<T, F, U>
where
    T: Send,
    F: FnMut(&mut Engine, bool) -> Result<Option<T>> + Send,
    U: FnMut(&mut Engine, T) + Send,
{
    fn attempt(&mut self, engine: &mut Engine, last: bool) -> bool {
        // Do not commit on behalf of a caller who will not hear about it.
        if self.abandoned() {
            return true;
        }
        let result = (self.op)(engine, last);
        if matches!(result, Ok(None)) && !last {
            return false;
        }
        if let Some(reply) = self.reply.take() {
            if let Err(Ok(Some(value))) = reply.send(result) {
                (self.undelivered)(engine, value);
            }
        }
        true
    }

    fn refuse(&mut self, e: SpaceError) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(Err(e));
        }
    }

    fn abandoned(&self) -> bool {
        self.reply.as_ref().map_or(true, |r| r.is_closed())
    }
}

struct Waiting {
    who: Arc<Principal>,
    interest: HashSet<Key>,
    deadline: Option<Instant>,
    waiter: Box<dyn Waiter>,
}

/// The kernel's thread: the only one to touch the engine. Every operation, waiting or
/// not, takes effect here, one after the other, which makes them linearizable.
struct Writer {
    engine: Engine,
    clock: Arc<dyn Clock>,
    /// By order of arrival.
    waiters: BTreeMap<u64, Waiting>,
    /// Number of waiters by name of the principal.
    counts: HashMap<String, usize>,
    deadlines: BTreeSet<(Instant, u64)>,
    /// Waiters to try again because something they are interested in changed.
    woken: BTreeSet<u64>,
    next_seq: u64,
    last_purge: Instant,
    /// Ticks in a row that have failed.
    failed_ticks: u32,
    /// What was logged last about them, and when.
    said: Option<(String, Instant)>,
}

impl Writer {
    fn new(engine: Engine, clock: Arc<dyn Clock>) -> Writer {
        Writer {
            engine,
            clock,
            waiters: BTreeMap::new(),
            counts: HashMap::new(),
            deadlines: BTreeSet::new(),
            woken: BTreeSet::new(),
            next_seq: 0,
            last_purge: Instant::now(),
            failed_ticks: 0,
            said: None,
        }
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        loop {
            match rx.recv_timeout(self.pause()) {
                Ok(cmd) => {
                    // What became available by now belongs to those already waiting,
                    // before the new operation gets its turn.
                    self.tick();
                    match cmd {
                        Cmd::Call(f) => f(&mut self.engine),
                        Cmd::Wait {
                            who,
                            deadline,
                            interest,
                            waiter,
                        } => self.enqueue(who, deadline, interest, waiter),
                        Cmd::Shutdown(reply) => {
                            let _ = reply.send(self.engine.close());
                            return;
                        }
                    }
                    self.pump();
                }
                Err(RecvTimeoutError::Timeout) => {
                    if self.engine.config().auto_tick {
                        self.tick();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    if let Err(e) = self.engine.close() {
                        tracing::error!("closing the space: {e}");
                    }
                    return;
                }
            }
            self.time_out();
        }
    }

    /// How long nothing will happen by itself.
    fn pause(&self) -> Duration {
        let mut pause = IDLE;
        if let Some((at, _)) = self.deadlines.first() {
            pause = pause.min(at.saturating_duration_since(Instant::now()));
        }
        if !self.waiters.is_empty() {
            pause = pause.min(PURGE_EVERY);
        }
        let config = self.engine.config();
        if let (true, Some(due)) = (config.auto_tick, self.engine.next_due()) {
            let until = due
                .since(self.clock.now())
                .min(Duration::from_millis(config.heartbeat_ms));
            // What is due stays due while the store fails, on a full disk for example.
            let least = Duration::from_millis(1 << self.failed_ticks.min(10)).min(MAX_RETRY);
            pause = pause.min(until.max(least));
        }
        pause
    }

    fn tick(&mut self) {
        match self.engine.tick() {
            Ok(()) => {
                if self.said.take().is_some() {
                    tracing::info!("expiring tuples works again");
                }
                self.failed_ticks = 0;
            }
            Err(e) => {
                // Retried on the next tick. Meanwhile expired leases count as lost.
                self.failed_ticks = self.failed_ticks.saturating_add(1);
                let e = e.to_string();
                let known = |(old, at): &(String, Instant)| *old == e && at.elapsed() < QUIET;
                if !self.said.as_ref().is_some_and(known) {
                    tracing::error!("expiring tuples: {e}");
                    self.said = Some((e, Instant::now()));
                }
            }
        }
        self.pump();
    }

    fn enqueue(
        &mut self,
        who: Arc<Principal>,
        deadline: Option<Instant>,
        interest: Interest,
        mut waiter: Box<dyn Waiter>,
    ) {
        let last = deadline.is_some_and(|d| d <= Instant::now());
        if waiter.attempt(&mut self.engine, last) {
            return;
        }
        let max = self.engine.config().limits.max_waiters_per_principal;
        if self.waiting(&who) >= max {
            self.purge();
        }
        if self.waiting(&who) >= max {
            waiter.refuse(SpaceError::limit(format!(
                "{} already has {max} operations waiting",
                who.name
            )));
            return;
        }
        *self.counts.entry(who.name.clone()).or_default() += 1;
        let seq = self.next_seq;
        self.next_seq += 1;
        if let Some(d) = deadline {
            self.deadlines.insert((d, seq));
        }
        let interest = interest(&self.engine);
        self.waiters.insert(
            seq,
            Waiting {
                who,
                interest,
                deadline,
                waiter,
            },
        );
    }

    fn waiting(&self, who: &Principal) -> usize {
        self.counts.get(&who.name).copied().unwrap_or(0)
    }

    /// Tries waiters affected by recent changes, oldest first, until nothing moves. A
    /// waiter's own commit may wake others, including older ones.
    fn pump(&mut self) {
        loop {
            let dirty = self.engine.take_dirty();
            if !dirty.is_empty() {
                let hit = self
                    .waiters
                    .iter()
                    .filter(|(_, w)| !w.interest.is_disjoint(&dirty))
                    .map(|(seq, _)| *seq);
                self.woken.extend(hit);
            }
            let Some(seq) = self.woken.pop_first() else {
                return;
            };
            if let Some(w) = self.waiters.get_mut(&seq) {
                if w.waiter.attempt(&mut self.engine, false) {
                    self.remove(seq);
                }
            }
        }
    }

    fn time_out(&mut self) {
        let now = Instant::now();
        while let Some((at, seq)) = self.deadlines.first().copied() {
            if at > now {
                break;
            }
            self.deadlines.pop_first();
            if let Some(mut w) = self.remove(seq) {
                w.waiter.attempt(&mut self.engine, true);
            }
            self.pump();
        }
        if now.duration_since(self.last_purge) >= PURGE_EVERY {
            self.last_purge = now;
            self.purge();
        }
    }

    /// Drops waiters whose caller has gone away.
    fn purge(&mut self) {
        let gone: Vec<u64> = self
            .waiters
            .iter()
            .filter(|(_, w)| w.waiter.abandoned())
            .map(|(seq, _)| *seq)
            .collect();
        for seq in gone {
            self.remove(seq);
        }
    }

    fn remove(&mut self, seq: u64) -> Option<Waiting> {
        let w = self.waiters.remove(&seq)?;
        if let Some(d) = w.deadline {
            self.deadlines.remove(&(d, seq));
        }
        if let Some(n) = self.counts.get_mut(&w.who.name) {
            *n -= 1;
            if *n == 0 {
                self.counts.remove(&w.who.name);
            }
        }
        Some(w)
    }
}

impl Handle {
    pub fn principal(&self) -> &Principal {
        &self.who
    }

    async fn wait<T: Send + 'static>(
        &self,
        timeout: Duration,
        interest: impl FnOnce(&Engine) -> HashSet<Key> + Send + 'static,
        op: impl FnMut(&mut Engine, bool) -> Result<Option<T>> + Send + 'static,
        undelivered: impl FnMut(&mut Engine, T) + Send + 'static,
    ) -> Result<Option<T>> {
        let (reply, answer) = oneshot::channel();
        self.tx
            .send(Cmd::Wait {
                who: self.who.clone(),
                deadline: Instant::now().checked_add(timeout),
                interest: Box::new(interest),
                waiter: Box::new(Pending {
                    reply: Some(reply),
                    op,
                    undelivered,
                }),
            })
            .map_err(|_| closed())?;
        answer.await.map_err(|_| closed())?
    }
}

fn key(t: &Template) -> HashSet<Key> {
    HashSet::from([(t.space.clone(), t.kind.clone())])
}

fn claiming(
    who: Arc<Principal>,
    t: Template,
    ttl: Duration,
) -> impl FnMut(&mut Engine, bool) -> Result<Option<Claimed>> + Send + 'static {
    move |e, _| e.claim(&who, &t, ttl)
}

/// Undoes a claim whose claimer went away while it was being made.
fn giving_back(who: Arc<Principal>) -> impl FnMut(&mut Engine, Claimed) + Send + 'static {
    move |e, c| {
        if let Err(err) = e.release(&who, c.id(), c.fence, "claimer went away") {
            tracing::warn!("releasing an undelivered claim: {err}");
        }
    }
}

/// Dropping the future of a blocking operation withdraws it. If it was already served:
/// a claim whose result was not picked up ends with its lease; a step stays committed,
/// which its idempotency key can reveal.
#[async_trait]
impl Space for Handle {
    async fn out(&self, tuple: Tuple, opts: OutOpts) -> Result<OutResult> {
        let who = self.who.clone();
        call(&self.tx, move |e| e.out(&who, tuple, &opts)).await
    }

    async fn rd(&self, template: &Template, timeout: Duration) -> Result<Option<Stored>> {
        let (who, t, keys) = (self.who.clone(), template.clone(), key(template));
        self.wait(timeout, |_| keys, move |e, _| e.rd(&who, &t), |_, _| {})
            .await
    }

    async fn scan(&self, template: &Template, limit: usize) -> Result<Snapshot> {
        let (who, t) = (self.who.clone(), template.clone());
        call(&self.tx, move |e| e.scan(&who, &t, limit)).await
    }

    async fn events(
        &self,
        template: &Template,
        from_rev: u64,
        max: usize,
        timeout: Duration,
    ) -> Result<EventBatch> {
        let (who, t, keys) = (self.who.clone(), template.clone(), key(template));
        let mut from = from_rev;
        let op = move |e: &mut Engine, last| {
            let batch = e.events(&who, &t, from, max)?;
            from = batch.next_rev;
            Ok((last || !batch.events.is_empty()).then_some(batch))
        };
        let batch = self.wait(timeout, |_| keys, op, |_, _| {}).await?;
        Ok(batch.unwrap_or_else(|| EventBatch {
            events: Vec::new(),
            next_rev: from_rev,
        }))
    }

    async fn claim(
        &self,
        template: &Template,
        ttl: Duration,
        timeout: Duration,
    ) -> Result<Option<Claimed>> {
        let keys = key(template);
        let op = claiming(self.who.clone(), template.clone(), ttl);
        let undelivered = giving_back(self.who.clone());
        self.wait(timeout, |_| keys, op, undelivered).await
    }

    async fn renew(&self, id: u64, fence: u64, ttl: Duration) -> Result<Lease> {
        let who = self.who.clone();
        call(&self.tx, move |e| e.renew(&who, id, fence, ttl)).await
    }

    async fn release(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        let (who, reason) = (self.who.clone(), reason.to_owned());
        call(&self.tx, move |e| e.release(&who, id, fence, &reason)).await
    }

    async fn fail(&self, id: u64, fence: u64, reason: &str) -> Result<()> {
        let (who, reason) = (self.who.clone(), reason.to_owned());
        call(&self.tx, move |e| e.fail(&who, id, fence, &reason)).await
    }

    async fn step(&self, step: &Step, timeout: Duration) -> Result<Option<Commit>> {
        let who = self.who.clone();
        let step = Arc::new(step.clone());
        let watched = step.clone();
        self.wait(
            timeout,
            move |e| e.interest(&watched),
            move |e, _| e.step(&who, &step),
            |_, _| {},
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ManualClock;

    fn writer() -> Writer {
        writer_at(Arc::new(ManualClock::new(0)))
    }

    fn writer_at(clock: Arc<ManualClock>) -> Writer {
        let engine = Engine::open(&Location::Memory, Config::open("t"), clock.clone());
        Writer::new(engine.unwrap(), clock)
    }

    /// Nothing can be expired while the disk is full. That must neither keep the processor
    /// busy nor fill what is left of the disk with the same message.
    #[test]
    fn a_failing_store_is_tried_less_and_less_often() {
        let clock = Arc::new(ManualClock::new(0));
        let mut w = writer_at(clock.clone());
        let bob = w.engine.principal("bob").unwrap();
        let short = OutOpts::new().ttl(Duration::from_millis(5));
        w.engine.out(&bob, Tuple::new("s", "a"), &short).unwrap();
        clock.advance(Duration::from_secs(1));
        w.engine.refuse_writes(true);
        let mut before = w.pause();
        assert!(before <= Duration::from_millis(1));
        w.tick();
        let first = w.said.clone().unwrap();
        for _ in 0..20 {
            w.tick();
            let pause = w.pause();
            assert!(pause >= before && pause <= MAX_RETRY, "{pause:?}");
            before = pause;
        }
        assert!(before > Duration::from_millis(900), "{before:?}");
        assert_eq!(w.said, Some(first), "said once");

        w.engine.refuse_writes(false);
        w.tick();
        assert_eq!((w.failed_ticks, w.said.take()), (0, None));
        assert!(w
            .engine
            .rd(&bob, &Template::new("s", "a"))
            .unwrap()
            .is_none());
    }

    impl Writer {
        fn wait<T: Send + 'static>(
            &mut self,
            who: &str,
            reply: oneshot::Sender<Result<Option<T>>>,
            op: impl FnMut(&mut Engine, bool) -> Result<Option<T>> + Send + 'static,
            undelivered: impl FnMut(&mut Engine, T) + Send + 'static,
        ) {
            let who = Arc::new(self.engine.principal(who).unwrap());
            let waiter = Pending {
                reply: Some(reply),
                op,
                undelivered,
            };
            self.enqueue(
                who,
                Instant::now().checked_add(Duration::from_secs(600)),
                Box::new(|_| key(&Template::new("s", "a"))),
                Box::new(waiter),
            );
        }
    }

    /// The caller disappears between the check that it is still there and the delivery.
    #[test]
    fn an_undeliverable_claim_goes_to_the_next_waiter() {
        let mut w = writer();
        let who = |w: &Writer, n| Arc::new(w.engine.principal(n).unwrap());
        let (t, ttl) = (Template::new("s", "a"), Duration::from_secs(60));

        let (reply, answer) = oneshot::channel();
        let mut claim = claiming(who(&w, "gone"), t.clone(), ttl);
        let give_back = giving_back(who(&w, "gone"));
        let mut answer = Some(answer);
        let claim_and_go = move |e: &mut Engine, last| {
            let claimed = claim(e, last);
            if matches!(claimed, Ok(Some(_))) {
                drop(answer.take());
            }
            claimed
        };
        w.wait("gone", reply, claim_and_go, give_back);
        let (reply, mut next) = oneshot::channel();
        let claim = claiming(who(&w, "next"), t, ttl);
        let give_back = giving_back(who(&w, "next"));
        w.wait("next", reply, claim, give_back);
        assert_eq!(w.waiters.len(), 2);

        let bob = who(&w, "bob");
        w.engine
            .out(&bob, Tuple::new("s", "a"), &OutOpts::new())
            .unwrap();
        w.pump();
        let got = next.try_recv().unwrap().unwrap().unwrap();
        let e = &got.tuple.envelope;
        assert_eq!((e.attempt, e.not_before), (0, None));
        assert_eq!(e.lease.as_ref().unwrap().holder, "next");
        assert!(w.waiters.is_empty() && w.deadlines.is_empty() && w.counts.is_empty());
        let ops: Vec<String> = w
            .engine
            .log(0, 10)
            .unwrap()
            .into_iter()
            .map(|r| r.op)
            .collect();
        assert_eq!(ops, ["out", "claim", "release", "claim"]);
    }

    #[test]
    fn abandoned_waiters_are_dropped_without_a_change_or_a_timeout() {
        let mut w = writer();
        let mut answers = vec![];
        for _ in 0..10 {
            let (reply, answer) = oneshot::channel::<Result<Option<()>>>();
            w.wait("a", reply, |_, _| Ok(None), |_, _| {});
            answers.push(answer);
        }
        answers.truncate(1);
        w.time_out();
        assert_eq!(w.waiters.len(), 10, "not on every turn");
        w.last_purge = Instant::now().checked_sub(PURGE_EVERY).unwrap();
        w.time_out();
        assert_eq!((w.waiters.len(), w.deadlines.len()), (1, 1));
        assert_eq!(w.counts["a"], 1);
    }
}
