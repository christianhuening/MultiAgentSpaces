use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mas_core::{
    Bindings, Change, Claimed, Commit, Envelope, EventBatch, Guard, Lease, LogRecord, Op, OutOpts,
    OutResult, Principal, Result, Snapshot, SpaceError, Step, Stored, Template, Timestamp, Tuple,
    Verb,
};
use serde::{Deserialize, Serialize};

use crate::state::{key_of, Key, State};
use crate::store::{Location, Store};
use crate::{Clock, Config};

/// Deeper payloads could be written but not read back: the JSON parser stops at 128
/// levels, and a log record wraps the payload in several of its own.
const MAX_PAYLOAD_DEPTH: usize = 64;
const MAX_NAME_BYTES: usize = 256;
const MAX_KEY_BYTES: usize = 1024;
/// What one commit of [`Engine::tick`] holds at most, give or take a tuple. Storage has
/// a limit on the size of a record; a record above it could never be written, and
/// nothing would expire any more.
const EXPIRE_TUPLES: usize = 256;
const EXPIRE_BYTES: usize = 16 << 20;

/// The tuple space as a state machine. Operations never wait: a blocking operation that
/// cannot proceed returns `None`.
///
/// Time only moves on [`Engine::tick`], which also expires what is due. Call it before
/// an operation that should see the current time.
pub struct Engine {
    store: Store,
    state: State,
    config: Config,
    clock: Arc<dyn Clock>,
    now: Timestamp,
    last_beat: Timestamp,
    /// Spaces and kinds in which something changed since [`Engine::take_dirty`].
    dirty: HashSet<Key>,
}

/// Outcome of [`Engine::verify_replay`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayReport {
    pub rev: u64,
    /// Tuples in the space.
    pub live: usize,
    /// Where the replayed log disagrees with memory or with the live table. Empty when
    /// all three agree.
    pub differences: Vec<String>,
}

impl ReplayReport {
    pub fn is_ok(&self) -> bool {
        self.differences.is_empty()
    }
}

/// The state according to the live table.
fn load(store: &Store) -> Result<State> {
    let mut state = State::default();
    for tuple in store.live()? {
        state.put((tuple.id(), Some(tuple)));
    }
    if let Some(last) = store.last_record()? {
        state.rev = last.rev;
        state.last_id = last.last_id;
    }
    Ok(state)
}

/// Replays the log and holds the result against `memory` and the live table.
fn compare(store: &Store, memory: &State) -> Result<ReplayReport> {
    let mut replayed = State::default();
    let mut differences = Vec::new();
    store.records(0, |record| {
        if let Err(e) = replayed.replay(&record) {
            differences.push(format!("revision {}: {e}", record.rev));
            return Ok(false);
        }
        Ok(true)
    })?;
    if (replayed.rev, replayed.last_id) != (memory.rev, memory.last_id) {
        differences.push(format!(
            "log ends at revision {} and id {}, memory at {} and {}",
            replayed.rev, replayed.last_id, memory.rev, memory.last_id
        ));
    }
    let table = store.live()?.into_iter().map(|s| (s.id(), s));
    for (name, other) in [
        ("memory", memory.tuples().clone()),
        ("live table", table.collect()),
    ] {
        let ids: BTreeSet<u64> = replayed
            .tuples()
            .keys()
            .chain(other.keys())
            .copied()
            .collect();
        for id in ids {
            if replayed.get(id) != other.get(&id) {
                differences.push(format!("tuple {id} differs between log and {name}"));
            }
        }
    }
    Ok(ReplayReport {
        rev: memory.rev,
        live: memory.tuples().len(),
        differences,
    })
}

/// Like [`Engine::verify_replay`] for the database of a kernel that is not running, without
/// changing what is in it: opening the space would already add a record to the log. Also
/// returns the identifier of the space. Fails if a kernel has the database open.
pub fn check_database(path: impl AsRef<Path>) -> Result<(String, ReplayReport)> {
    let (store, space_id) = Store::open_existing(path.as_ref())?;
    let state = load(&store)?;
    let report = compare(&store, &state)?;
    Ok((space_id, report))
}

/// How the guards of a step are satisfied.
struct Solution {
    /// The tuple selected by each guard; `None` for `absent`.
    picks: Vec<Option<u64>>,
    bindings: Bindings,
}

impl Engine {
    /// Opens or creates a space. All leases, backoffs and times to live are moved by the
    /// time since the kernel was last known to run.
    pub fn open(location: &Location, config: Config, clock: Arc<dyn Clock>) -> Result<Engine> {
        config.validate()?;
        let store = Store::open(location, &config.space_id)?;
        let state = load(&store)?;
        let now = clock.now();
        let down_since = store.heartbeat()?;
        let mut engine = Engine {
            store,
            state,
            config,
            clock,
            now,
            last_beat: now,
            dirty: HashSet::new(),
        };
        // Negative if the machine's clock was set back; remaining times still hold.
        let by_ms = down_since.map_or(0, |t| now.0.saturating_sub(t.0));
        if by_ms != 0 && engine.state.any_timed() {
            engine.commit(None, "restart", None, vec![Change::Shifted { by_ms }], None)?;
        } else {
            engine.store.set_heartbeat(now)?;
        }
        Ok(engine)
    }

    /// Records that the kernel ran until now and closes the database.
    pub fn close(mut self) -> Result<()> {
        self.tick()?;
        self.store.set_heartbeat(self.now)
    }

    #[cfg(test)]
    pub(crate) fn state(&self) -> &State {
        &self.state
    }

    /// Lets every write fail, or not any more.
    #[cfg(test)]
    pub(crate) fn refuse_writes(&self, on: bool) {
        let pragma = format!("PRAGMA query_only = {on}");
        self.store.raw().execute_batch(&pragma).unwrap();
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The revision of the last commit; 0 if there is none.
    pub fn rev(&self) -> u64 {
        self.state.rev
    }

    /// Looks up a principal by name.
    pub fn principal(&self, name: &str) -> Result<Principal> {
        self.config.resolve(name)
    }

    /// Moves time to what the clock says, never backwards, and applies everything that
    /// became due: tuples past their time to live are removed and expired leases end.
    /// Usually that is one commit; if much is due it is several, one after the other. If
    /// one fails, the rest stays due for the next call.
    pub fn tick(&mut self) -> Result<()> {
        self.now = self.now.max(self.clock.now());
        let now = self.now;
        let mut changes = Vec::new();
        let (mut tuples, mut bytes) = (0, 0);
        let mut backoff_over = Vec::new();
        for id in self.state.due(now) {
            let Some(s) = self.state.get(id) else {
                continue;
            };
            let e = &s.envelope;
            let planned = changes.len();
            if e.expires_at.is_some_and(|t| t <= now) {
                changes.push(Change::Ttl { tuple: s.clone() });
            } else if let Some(lease) = e.lease.as_ref().filter(|l| l.expires_at <= now) {
                let lease = lease.clone();
                changes.extend(self.end_attempt(s, |tuple| Change::Expired { tuple, lease }));
            } else {
                backoff_over.push(key_of(s));
                continue;
            }
            tuples += 1;
            bytes += json_size(&changes[planned..])?;
            if tuples >= EXPIRE_TUPLES || bytes >= EXPIRE_BYTES {
                self.commit(None, "expire", None, std::mem::take(&mut changes), None)?;
                (tuples, bytes) = (0, 0);
            }
        }
        if !changes.is_empty() {
            self.commit(None, "expire", None, changes, None)?;
        }
        // A backoff that ended must stay ended after a restart, so the kernel has to be
        // on record as alive now, even if nothing else is timed from here on.
        let backoff_ended = !backoff_over.is_empty();
        self.dirty.extend(backoff_over);
        let beat_due = now.since(self.last_beat) >= Duration::from_millis(self.config.heartbeat_ms);
        if backoff_ended || (beat_due && self.state.next_timer().is_some()) {
            self.store.set_heartbeat(now)?;
            self.last_beat = now;
        }
        self.state.drop_due(now);
        Ok(())
    }

    /// Ends the lease on `s` and counts the attempt: backoff, or death if it was the last.
    /// `ended` makes the change that says why.
    fn end_attempt(&self, s: &Stored, ended: impl FnOnce(Stored) -> Change) -> Vec<Change> {
        let mut after = s.clone();
        let e = &mut after.envelope;
        e.lease = None;
        e.attempt = e.attempt.saturating_add(1);
        if e.attempt < e.max_attempts {
            e.not_before = Some(self.now.after(self.config.backoff(e.attempt)));
            return vec![ended(after)];
        }
        let mut dead = after.clone();
        dead.envelope.dead = true;
        vec![ended(after), Change::Dead { tuple: dead }]
    }

    /// The next instant at which [`Engine::tick`] will have something to do.
    pub fn next_due(&self) -> Option<Timestamp> {
        self.state.next_timer()
    }

    /// Inserts a tuple, or returns the living one with the same dedup key. Of a tuple
    /// the caller neither wrote nor may read, only id, revision, space, kind and dedup
    /// key are returned; everything else is blank.
    pub fn out(&mut self, who: &Principal, tuple: Tuple, opts: &OutOpts) -> Result<OutResult> {
        self.check_out(who, &tuple.space, &tuple.kind, &tuple.payload, opts)?;
        self.check_size(&tuple)?;
        let idem = opts.idem.as_deref();
        check_key("idempotency key", idem)?;
        let commit = match self.earlier(who, idem, "out")? {
            Some(commit) => commit,
            None => {
                let mut changes = Vec::new();
                let outs = self.plan_outs(who, vec![(tuple, opts)], &[], &[], &mut changes)?;
                let commit = self.result(outs);
                self.finish(who, "out", idem, changes, commit)?
            }
        };
        commit
            .outs
            .into_iter()
            .next()
            .ok_or_else(|| SpaceError::internal("an out without a result"))
    }

    /// The first match, if there is one.
    pub fn rd(&self, who: &Principal, t: &Template) -> Result<Option<Stored>> {
        self.permit(who, Verb::Read, &t.space, &t.kind)?;
        Ok(self.visible(t).next().cloned())
    }

    /// Up to `limit` matches and the current revision.
    pub fn scan(&self, who: &Principal, t: &Template, limit: usize) -> Result<Snapshot> {
        self.permit(who, Verb::Read, &t.space, &t.kind)?;
        let mut matches = self.visible(t);
        let tuples = matches.by_ref().take(limit).cloned().collect();
        Ok(Snapshot {
            rev: self.state.rev,
            tuples,
            truncated: matches.next().is_some(),
        })
    }

    /// Matching events after `from_rev`, finishing the revision in which `max` is
    /// reached.
    pub fn events(
        &self,
        who: &Principal,
        t: &Template,
        from_rev: u64,
        max: usize,
    ) -> Result<EventBatch> {
        self.permit(who, Verb::Read, &t.space, &t.kind)?;
        let mut batch = EventBatch {
            events: Vec::new(),
            next_rev: from_rev,
        };
        self.store.records(from_rev, |record| {
            batch
                .events
                .extend(record.events().filter(|e| t.matches(&e.tuple)));
            batch.next_rev = record.rev;
            Ok(batch.events.len() < max.max(1))
        })?;
        Ok(batch)
    }

    /// Leases the first available match.
    pub fn claim(
        &mut self,
        who: &Principal,
        t: &Template,
        ttl: Duration,
    ) -> Result<Option<Claimed>> {
        self.permit(who, Verb::Claim, &t.space, &t.kind)?;
        let Some(found) = self
            .state
            .open(t)
            .find(|s| s.available(self.now) && t.matches(s))
        else {
            return Ok(None);
        };
        let mut tuple = found.clone();
        // Revisions are unique and grow, and a commit makes at most one claim.
        let fence = self.state.rev + 1;
        tuple.envelope.not_before = None;
        tuple.envelope.lease = Some(Lease {
            holder: who.name.clone(),
            expires_at: self.now.after(self.config.lease(ttl)),
            fence,
        });
        let change = Change::Claimed {
            tuple: tuple.clone(),
        };
        self.commit(Some(who), "claim", None, vec![change], None)?;
        Ok(Some(Claimed { fence, tuple }))
    }

    /// Extends a held lease to `ttl` from now.
    pub fn renew(&mut self, who: &Principal, id: u64, fence: u64, ttl: Duration) -> Result<Lease> {
        self.held(who, id, fence)?;
        let lease = Lease {
            holder: who.name.clone(),
            expires_at: self.now.after(self.config.lease(ttl)),
            fence,
        };
        let change = Change::Renewed {
            id,
            lease: lease.clone(),
        };
        self.commit(Some(who), "renew", None, vec![change], None)?;
        Ok(lease)
    }

    /// Gives a held lease back; the attempt does not count.
    pub fn release(&mut self, who: &Principal, id: u64, fence: u64, reason: &str) -> Result<()> {
        check_key("reason", Some(reason))?;
        let mut tuple = self.held(who, id, fence)?.clone();
        let Some(lease) = tuple.envelope.lease.take() else {
            return Err(SpaceError::LeaseLost { id, fence });
        };
        let change = Change::Released {
            tuple,
            lease,
            reason: reason.to_owned(),
        };
        self.commit(Some(who), "release", None, vec![change], None)?;
        Ok(())
    }

    /// Ends a held lease as if it had run out: the attempt counts.
    pub fn fail(&mut self, who: &Principal, id: u64, fence: u64, reason: &str) -> Result<()> {
        check_key("reason", Some(reason))?;
        let held = self.held(who, id, fence)?;
        let Some(lease) = held.envelope.lease.clone() else {
            return Err(SpaceError::LeaseLost { id, fence });
        };
        let reason = reason.to_owned();
        let changes = self.end_attempt(held, |tuple| Change::Failed {
            tuple,
            lease,
            reason,
        });
        self.commit(Some(who), "fail", None, changes, None)?;
        Ok(())
    }

    /// Applies the step if its guards hold now.
    pub fn step(&mut self, who: &Principal, step: &Step) -> Result<Option<Commit>> {
        self.check_step(who, step)?;
        let idem = step.idem.as_deref();
        if let Some(commit) = self.earlier(who, idem, "step")? {
            return Ok(Some(commit));
        }
        let Some(solution) = self.solve(who, step)? else {
            return Ok(None);
        };

        let (mut taken, mut read) = (Vec::new(), Vec::new());
        for (guard, pick) in step.guards.iter().zip(&solution.picks) {
            let Some(s) = pick.and_then(|id| self.state.get(id)) else {
                continue;
            };
            match guard {
                Guard::Take(_) | Guard::Consume { .. } => taken.push(s.clone()),
                Guard::Read(_) | Guard::Holds { .. } => read.push(s.clone()),
                Guard::Absent(_) => {}
            }
        }
        let parents: BTreeSet<u64> = solution.picks.iter().flatten().copied().collect();
        let parents: Vec<u64> = parents.into_iter().collect();
        let mut changes: Vec<Change> = taken
            .iter()
            .map(|s| Change::Taken { tuple: s.clone() })
            .collect();
        let mut wanted = Vec::with_capacity(step.ops.len());
        for Op::Out { tuple, opts } in &step.ops {
            let tuple = tuple.eval(&solution.bindings)?;
            self.check_size(&tuple)?;
            wanted.push((tuple, opts));
        }
        let outs = self.plan_outs(who, wanted, &parents, &taken, &mut changes)?;
        let commit = Commit {
            taken,
            read,
            bindings: solution.bindings,
            ..self.result(outs)
        };
        self.finish(who, "step", idem, changes, commit).map(Some)
    }

    /// Log records after `from_rev`, at most `max`.
    pub fn log(&self, from_rev: u64, max: usize) -> Result<Vec<LogRecord>> {
        let mut out = Vec::new();
        if max > 0 {
            self.store.records(from_rev, |record| {
                out.push(record);
                Ok(out.len() < max)
            })?;
        }
        Ok(out)
    }

    /// Rebuilds the state from the log alone and compares it with the state in memory
    /// and the live table.
    pub fn verify_replay(&self) -> Result<ReplayReport> {
        compare(&self.store, &self.state)
    }

    /// Spaces and kinds in which something changed, or became available, since the
    /// last call.
    pub(crate) fn take_dirty(&mut self) -> HashSet<Key> {
        std::mem::take(&mut self.dirty)
    }

    /// Where a change could make a waiting step succeed or fail.
    pub(crate) fn interest(&self, step: &Step) -> HashSet<Key> {
        step.guards
            .iter()
            .filter_map(|g| match g {
                Guard::Take(t) | Guard::Read(t) | Guard::Absent(t) => {
                    Some((t.space.clone(), t.kind.clone()))
                }
                Guard::Consume { id, .. } | Guard::Holds { id, .. } => {
                    self.state.get(*id).map(key_of)
                }
            })
            .collect()
    }

    // --- permissions and limits ---

    fn permit(&self, who: &Principal, verb: Verb, space: &str, kind: &str) -> Result<()> {
        let rules = &self.config.rules;
        if self.config.open_mode || rules.iter().any(|r| r.permits(who, verb, space, kind)) {
            return Ok(());
        }
        Err(SpaceError::Denied {
            principal: who.name.clone(),
            verb,
            space: space.to_owned(),
            kind: kind.to_owned(),
        })
    }

    fn check_out(
        &self,
        who: &Principal,
        space: &str,
        kind: &str,
        payload: &serde_json::Value,
        opts: &OutOpts,
    ) -> Result<()> {
        for (what, name) in [("space", space), ("kind", kind)] {
            if name.is_empty() || name.len() > MAX_NAME_BYTES {
                return Err(SpaceError::invalid(format!(
                    "a {what} name has 1 to {MAX_NAME_BYTES} bytes"
                )));
            }
        }
        self.permit(who, Verb::Out, space, kind)?;
        check_key("dedup key", opts.dedup.as_deref())?;
        check_key("trace", opts.trace.as_deref())?;
        if opts.max_attempts == Some(0) {
            return Err(SpaceError::invalid("max_attempts must be at least 1"));
        }
        if opts.ttl_ms == Some(0) {
            return Err(SpaceError::invalid("ttl_ms must be at least 1"));
        }
        if !depth_within(payload, MAX_PAYLOAD_DEPTH) {
            return Err(SpaceError::limit(format!(
                "the payload is nested deeper than {MAX_PAYLOAD_DEPTH} levels"
            )));
        }
        Ok(())
    }

    fn check_size(&self, tuple: &Tuple) -> Result<()> {
        let size = json_size(tuple)?;
        let max = self.config.limits.max_tuple_bytes;
        if size > max {
            return Err(SpaceError::limit(format!(
                "the tuple has {size} bytes, more than {max}"
            )));
        }
        Ok(())
    }

    fn check_step(&self, who: &Principal, step: &Step) -> Result<()> {
        step.validate()?;
        check_key("idempotency key", step.idem.as_deref())?;
        let max = self.config.limits.max_step_parts;
        if step.guards.len() + step.ops.len() > max {
            return Err(SpaceError::limit(format!(
                "a step has at most {max} guards and ops"
            )));
        }
        for guard in &step.guards {
            let (verb, t) = match guard {
                Guard::Take(t) => (Verb::Take, t),
                Guard::Read(t) | Guard::Absent(t) => (Verb::Read, t),
                // Checked against the tuple once the lease is known to be held.
                Guard::Consume { .. } | Guard::Holds { .. } => continue,
            };
            self.permit(who, verb, &t.space, &t.kind)?;
        }
        for Op::Out { tuple, opts } in &step.ops {
            self.check_out(who, &tuple.space, &tuple.kind, &tuple.payload, opts)?;
        }
        Ok(())
    }

    // --- reading ---

    /// Matches as `rd` sees them: dead tuples only if the template mentions `dead`.
    fn visible<'a>(&'a self, t: &'a Template) -> impl Iterator<Item = &'a Stored> + 'a {
        let dead_too = t.mentions_dead();
        self.state
            .candidates(t)
            .filter(move |s| (dead_too || !s.envelope.dead) && t.matches(s))
    }

    /// The tuple, if `who` holds the lease with this fence and may still use it.
    fn held(&self, who: &Principal, id: u64, fence: u64) -> Result<&Stored> {
        let held = self.state.get(id).filter(|s| {
            s.envelope.lease.as_ref().is_some_and(|l| {
                l.fence == fence && l.holder == who.name && l.expires_at > self.now
            })
        });
        let s = held.ok_or(SpaceError::LeaseLost { id, fence })?;
        self.permit(who, Verb::Claim, &s.tuple.space, &s.tuple.kind)?;
        Ok(s)
    }

    /// Finds the first way, in guard order and creation order, to satisfy all guards.
    fn solve(&self, who: &Principal, step: &Step) -> Result<Option<Solution>> {
        // A lost lease never comes back, so report it even if other guards do not hold.
        for guard in &step.guards {
            if let Guard::Consume { id, fence } | Guard::Holds { id, fence } = guard {
                self.held(who, *id, *fence)?;
            }
        }
        if step.guards.len() > 1 && self.hopeless(&step.guards) {
            return Ok(None);
        }
        let mut search = Search {
            state: &self.state,
            now: self.now,
            guards: &step.guards,
            picks: Vec::with_capacity(step.guards.len()),
            taken: HashSet::new(),
            work: self.config.limits.max_step_work,
        };
        Ok(search.from(0, &Bindings::new())?.map(|bindings| Solution {
            picks: search.picks,
            bindings,
        }))
    }

    /// Whether some guard fails whatever the others select. Looking at each guard by
    /// itself first keeps one that cannot hold from being evaluated again for every
    /// choice of the guards before it. Gives up, answering no, on very large kinds.
    fn hopeless(&self, guards: &[Guard]) -> bool {
        let mut work = self.config.limits.max_step_work;
        // `None` once out of budget.
        let mut any = |hits: &mut dyn Iterator<Item = bool>| {
            for hit in hits {
                if hit {
                    return Some(true);
                }
                work = work.checked_sub(1)?;
            }
            Some(false)
        };
        guards.iter().any(|guard| match guard {
            Guard::Take(t) => {
                let hit = |s: &Stored| s.available(self.now) && t.matches(s);
                any(&mut self.state.open(t).map(hit)) == Some(false)
            }
            Guard::Read(t) => {
                let hit = |s: &Stored| (t.mentions_dead() || !s.envelope.dead) && t.matches(s);
                any(&mut self.state.candidates(t).map(hit)) == Some(false)
            }
            // With variables it depends on what they are bound to.
            Guard::Absent(t) if t.vars().next().is_none() => {
                let hit = |s: &Stored| !s.envelope.dead && t.matches(s);
                any(&mut self.state.candidates(t).map(hit)) == Some(true)
            }
            Guard::Absent(_) | Guard::Consume { .. } | Guard::Holds { .. } => false,
        })
    }

    /// The result of the commit this principal already made with this key.
    fn earlier(&self, who: &Principal, idem: Option<&str>, op: &str) -> Result<Option<Commit>> {
        let Some(key) = idem else {
            return Ok(None);
        };
        match self.store.by_idem(&who.name, key)? {
            None => Ok(None),
            Some(record) if record.op == op => record
                .result
                .map(Some)
                .ok_or_else(|| SpaceError::internal("a keyed commit without a result")),
            Some(_) => Err(SpaceError::IdemConflict { key: key.into() }),
        }
    }

    // --- writing ---

    /// Stamps new tuples for the next commit, resolving dedup keys against the space as
    /// it will be without `taken`, and against each other.
    fn plan_outs(
        &self,
        who: &Principal,
        wanted: Vec<(Tuple, &OutOpts)>,
        parents: &[u64],
        taken: &[Stored],
        changes: &mut Vec<Change>,
    ) -> Result<Vec<OutResult>> {
        let gone: HashSet<u64> = taken.iter().map(Stored::id).collect();
        let freed = taken
            .iter()
            .filter(|s| s.envelope.author == who.name)
            .count();
        let mut authored = self.state.authored(&who.name) - freed;
        let mut planned: HashMap<(Key, String), Stored> = HashMap::new();
        let mut next_id = self.state.last_id;
        let mut results = Vec::with_capacity(wanted.len());
        for (tuple, opts) in wanted {
            let dedup = opts
                .dedup
                .as_ref()
                .map(|d| ((tuple.space.clone(), tuple.kind.clone()), d.clone()));
            if let Some(key) = &dedup {
                let existing = planned
                    .get(key)
                    .or_else(|| self.state.by_dedup(key).filter(|s| !gone.contains(&s.id())));
                if let Some(s) = existing {
                    results.push(OutResult {
                        created: false,
                        tuple: self.disclose(who, s),
                    });
                    continue;
                }
            }
            authored += 1;
            if let Some(max) = self.config.limits.max_tuples_per_author {
                if authored > max {
                    return Err(SpaceError::limit(format!(
                        "{} already has {max} tuples in the space",
                        who.name
                    )));
                }
            }
            next_id += 1;
            let stored = Stored {
                envelope: Envelope {
                    id: next_id,
                    rev: self.state.rev + 1,
                    author: who.name.clone(),
                    owner: who.owner.clone(),
                    role: who.role.clone(),
                    provider: who.provider.clone(),
                    model: who.model.clone(),
                    parents: parents.to_vec(),
                    trace: opts.trace.clone(),
                    created_at: self.now,
                    attempt: 0,
                    max_attempts: opts
                        .max_attempts
                        .unwrap_or(self.config.default_max_attempts),
                    not_before: None,
                    expires_at: opts
                        .ttl_ms
                        .map(|ms| self.now.after(Duration::from_millis(ms))),
                    dedup: opts.dedup.clone(),
                    lease: None,
                    dead: false,
                },
                tuple,
            };
            if let Some(key) = dedup {
                planned.insert(key, stored.clone());
            }
            changes.push(Change::Out {
                tuple: stored.clone(),
            });
            results.push(OutResult {
                created: true,
                tuple: stored,
            });
        }
        Ok(results)
    }

    /// What `who` gets to see of a tuple whose dedup key they hit. The right to write is
    /// not the right to read, and dedup keys can be guessed.
    fn disclose(&self, who: &Principal, s: &Stored) -> Stored {
        let (e, t) = (&s.envelope, &s.tuple);
        if e.author == who.name || self.permit(who, Verb::Read, &t.space, &t.kind).is_ok() {
            return s.clone();
        }
        Stored {
            envelope: Envelope {
                id: e.id,
                rev: e.rev,
                author: String::new(),
                owner: None,
                role: String::new(),
                provider: None,
                model: None,
                parents: Vec::new(),
                trace: None,
                created_at: Timestamp(0),
                attempt: 0,
                max_attempts: 0,
                not_before: None,
                expires_at: None,
                dedup: e.dedup.clone(),
                lease: None,
                dead: false,
            },
            tuple: Tuple::new(&t.space, &t.kind),
        }
    }

    /// Commits an out or a step. With nothing to change and no key to remember there is
    /// no commit, and the result carries the current revision.
    fn finish(
        &mut self,
        who: &Principal,
        op: &str,
        idem: Option<&str>,
        changes: Vec<Change>,
        mut commit: Commit,
    ) -> Result<Commit> {
        if !changes.is_empty() || idem.is_some() {
            commit.rev += 1;
            let result = idem.is_some().then(|| commit.clone());
            self.commit(Some(who), op, idem, changes, result)?;
        }
        Ok(commit)
    }

    /// A result at the current revision, before anything is written.
    fn result(&self, outs: Vec<OutResult>) -> Commit {
        Commit {
            rev: self.state.rev,
            at: self.now,
            taken: Vec::new(),
            read: Vec::new(),
            outs,
            bindings: Bindings::new(),
        }
    }

    /// Writes the next revision, then applies it in memory. If writing fails nothing
    /// has changed.
    fn commit(
        &mut self,
        who: Option<&Principal>,
        op: &str,
        idem: Option<&str>,
        changes: Vec<Change>,
        result: Option<Commit>,
    ) -> Result<()> {
        let mut effects = Vec::with_capacity(changes.len());
        let mut last_id = self.state.last_id;
        for change in &changes {
            if let Change::Out { tuple } = change {
                last_id = last_id.max(tuple.id());
            }
            effects.extend(self.state.effects(change).map_err(SpaceError::internal)?);
        }
        // No template can tell a renewed lease from the one before.
        let visible = !matches!(changes[..], [Change::Renewed { .. }]);
        let record = LogRecord {
            rev: self.state.rev + 1,
            at: self.now,
            op: op.to_owned(),
            principal: who.map(|p| p.name.clone()),
            idem: idem.map(str::to_owned),
            last_id,
            changes,
            result,
        };
        self.store.append(&record, &effects)?;
        self.last_beat = self.now;
        self.state.rev = record.rev;
        self.state.last_id = last_id;
        for effect in effects {
            let key = self.state.put(effect);
            if visible {
                self.dirty.extend(key);
            }
        }
        Ok(())
    }
}

/// Backtracking over the choices of a step's guards.
struct Search<'a> {
    state: &'a State,
    now: Timestamp,
    guards: &'a [Guard],
    picks: Vec<Option<u64>>,
    taken: HashSet<u64>,
    work: usize,
}

impl Search<'_> {
    fn spend(&mut self) -> Result<()> {
        self.work = self.work.checked_sub(1).ok_or_else(|| {
            SpaceError::limit("the guards of the step take too many combinations to evaluate")
        })?;
        Ok(())
    }

    /// Satisfies the guards from index `i` on. On success `picks` holds the choices.
    fn from(&mut self, i: usize, bindings: &Bindings) -> Result<Option<Bindings>> {
        let guards = self.guards;
        let state = self.state;
        let Some(guard) = guards.get(i) else {
            return Ok(Some(bindings.clone()));
        };
        match guard {
            // Already known to be held.
            Guard::Consume { id, .. } | Guard::Holds { id, .. } => {
                self.pick(i, Some(*id), bindings)
            }
            Guard::Absent(t) => {
                for s in state.candidates(t) {
                    self.spend()?;
                    if !s.envelope.dead && t.match_with(s, bindings).is_some() {
                        return Ok(None);
                    }
                }
                self.pick(i, None, bindings)
            }
            Guard::Take(t) => {
                // Matches that bind the same values are interchangeable for the rest,
                // unless a later take could want one of them.
                let rival = |g: &Guard| matches!(g, Guard::Take(u) if (&u.space, &u.kind) == (&t.space, &t.kind));
                let alike = !guards[i + 1..].iter().any(rival);
                let mut tried = BTreeSet::new();
                for s in state.open(t) {
                    self.spend()?;
                    let id = s.id();
                    if !s.available(self.now) || self.taken.contains(&id) {
                        continue;
                    }
                    if let Some(bound) = t.match_with(s, bindings) {
                        if tried.contains(&bound) {
                            continue;
                        }
                        self.taken.insert(id);
                        if let Some(done) = self.pick(i, Some(id), &bound)? {
                            return Ok(Some(done));
                        }
                        self.taken.remove(&id);
                        if alike {
                            tried.insert(bound);
                        }
                    }
                }
                Ok(None)
            }
            Guard::Read(t) => {
                // Matches that bind the same values are interchangeable for the rest.
                let mut tried = BTreeSet::new();
                for s in state.candidates(t) {
                    self.spend()?;
                    if s.envelope.dead && !t.mentions_dead() {
                        continue;
                    }
                    if let Some(bound) = t.match_with(s, bindings) {
                        if tried.contains(&bound) {
                            continue;
                        }
                        if let Some(done) = self.pick(i, Some(s.id()), &bound)? {
                            return Ok(Some(done));
                        }
                        tried.insert(bound);
                    }
                }
                Ok(None)
            }
        }
    }

    fn pick(&mut self, i: usize, id: Option<u64>, bindings: &Bindings) -> Result<Option<Bindings>> {
        self.picks.push(id);
        let done = self.from(i + 1, bindings)?;
        if done.is_none() {
            self.picks.pop();
        }
        Ok(done)
    }
}

/// Size of a value in JSON.
fn json_size<T: Serialize + ?Sized>(v: &T) -> Result<usize> {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, v)
        .map_err(|e| SpaceError::invalid(format!("not JSON: {e}")))?;
    Ok(count.0)
}

fn check_key(what: &str, key: Option<&str>) -> Result<()> {
    match key {
        Some(k) if k.len() > MAX_KEY_BYTES => Err(SpaceError::limit(format!(
            "the {what} is longer than {MAX_KEY_BYTES} bytes"
        ))),
        _ => Ok(()),
    }
}

fn depth_within(v: &serde_json::Value, levels: usize) -> bool {
    match v {
        serde_json::Value::Array(items) => {
            levels > 0 && items.iter().all(|v| depth_within(v, levels - 1))
        }
        serde_json::Value::Object(map) => {
            levels > 0 && map.values().all(|v| depth_within(v, levels - 1))
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ManualClock;

    /// A commit that fails halfway through its rows leaves neither the database nor
    /// memory changed.
    #[test]
    fn failed_write_changes_nothing() {
        let clock = Arc::new(ManualClock::new(0));
        let mut e = Engine::open(&Location::Memory, Config::open("t"), clock).unwrap();
        let bob = e.principal("bob").unwrap();
        e.out(&bob, Tuple::new("s", "a"), &OutOpts::new()).unwrap();
        e.store
            .raw()
            .execute_batch(
                "CREATE TRIGGER refuse BEFORE INSERT ON live WHEN NEW.kind = 'bad'
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();
        let step = Step::new()
            .take(Template::new("s", "a"))
            .out(Tuple::new("s", "good"))
            .out(Tuple::new("s", "bad"))
            .idem("k");
        assert!(matches!(
            e.step(&bob, &step),
            Err(SpaceError::Internal { .. })
        ));
        assert_eq!(e.rev(), 1);
        assert!(e.rd(&bob, &Template::new("s", "a")).unwrap().is_some());
        assert!(e.rd(&bob, &Template::new("s", "good")).unwrap().is_none());
        assert!(e.verify_replay().unwrap().is_ok());

        e.store.raw().execute_batch("DROP TRIGGER refuse").unwrap();
        assert_eq!(e.step(&bob, &step).unwrap().unwrap().rev, 2);
        assert!(e.verify_replay().unwrap().is_ok());
    }

    /// The comparison is able to fail.
    #[test]
    fn verify_replay_notices_tampering() {
        let clock = Arc::new(ManualClock::new(0));
        let mut e = Engine::open(&Location::Memory, Config::open("t"), clock).unwrap();
        let bob = e.principal("bob").unwrap();
        e.out(&bob, Tuple::new("s", "a"), &OutOpts::new()).unwrap();
        e.store.raw().execute_batch("DELETE FROM live").unwrap();
        assert_eq!(e.verify_replay().unwrap().differences.len(), 1);
    }

    /// A renewal changes nothing a waiter could be waiting for.
    #[test]
    fn a_renewal_wakes_nobody() {
        let clock = Arc::new(ManualClock::new(0));
        let mut e = Engine::open(&Location::Memory, Config::open("t"), clock).unwrap();
        let bob = e.principal("bob").unwrap();
        let ttl = Duration::from_secs(1);
        let id = e.out(&bob, Tuple::new("s", "a"), &OutOpts::new());
        let id = id.unwrap().tuple.id();
        let c = e.claim(&bob, &Template::new("s", "a"), ttl).unwrap();
        let fence = c.unwrap().fence;
        assert_eq!(e.take_dirty().len(), 1);
        e.renew(&bob, id, fence, ttl).unwrap();
        assert!(e.take_dirty().is_empty());
        e.release(&bob, id, fence, "").unwrap();
        assert_eq!(e.take_dirty().len(), 1);
    }

    /// While the expiry of a lease cannot be written the lease is over all the same.
    #[test]
    fn an_expired_lease_is_lost_even_if_its_expiry_cannot_be_written() {
        let clock = Arc::new(ManualClock::new(0));
        let mut e = Engine::open(&Location::Memory, Config::open("t"), clock.clone()).unwrap();
        let bob = e.principal("bob").unwrap();
        let t = Template::new("s", "a");
        let ttl = Duration::from_millis(10);
        e.out(&bob, Tuple::new("s", "a"), &OutOpts::new()).unwrap();
        let c = e.claim(&bob, &t, ttl).unwrap().unwrap();
        e.store
            .raw()
            .execute_batch(
                r#"CREATE TRIGGER refuse BEFORE INSERT ON log
                   WHEN NEW.record LIKE '%"op":"expire"%'
                   BEGIN SELECT RAISE(ABORT, 'refused'); END;"#,
            )
            .unwrap();
        clock.advance(ttl);
        assert!(e.tick().is_err());
        let rev = e.rev();
        let lost = Err(SpaceError::LeaseLost {
            id: c.id(),
            fence: c.fence,
        });
        assert_eq!(e.renew(&bob, c.id(), c.fence, ttl).map(drop), lost);
        assert_eq!(e.release(&bob, c.id(), c.fence, ""), lost);
        assert_eq!(e.fail(&bob, c.id(), c.fence, ""), lost);
        for guard in [c.consume(), c.holds()] {
            let step = Step::new().guard(guard).out(Tuple::new("s", "done"));
            assert_eq!(e.step(&bob, &step).map(drop), lost);
        }
        assert!(e.claim(&bob, &t, ttl).unwrap().is_none(), "not yet free");
        assert_eq!(e.rev(), rev);

        // Caught up with once writing works again.
        e.store.raw().execute_batch("DROP TRIGGER refuse").unwrap();
        e.tick().unwrap();
        assert_eq!(e.rd(&bob, &t).unwrap().unwrap().envelope.attempt, 1);
        assert!(e.verify_replay().unwrap().is_ok());
    }
}
