use std::collections::{BTreeMap, BTreeSet, HashMap};

use mas_core::{Change, LogRecord, MetaKey, Stored, Template, Timestamp};

/// Space and kind: what a template selects first and what a waiter waits on.
pub(crate) type Key = (String, String);

/// New contents of one row: `None` removes it.
pub(crate) type Effect = (u64, Option<Stored>);

pub(crate) fn key_of(s: &Stored) -> Key {
    (s.tuple.space.clone(), s.tuple.kind.clone())
}

/// The live tuples in memory, with indexes derived from them. A fold over the log.
#[derive(Debug, Default)]
pub(crate) struct State {
    pub rev: u64,
    pub last_id: u64,
    tuples: BTreeMap<u64, Stored>,
    kinds: HashMap<Key, BTreeSet<u64>>,
    /// The living, unleased part of `kinds`. Some may still be backing off.
    open: HashMap<Key, BTreeSet<u64>>,
    /// Living tuples by dedup key.
    dedup: HashMap<(Key, String), u64>,
    /// Living tuples per author. Dead ones cannot be removed by anybody, so they must
    /// not use up a quota.
    authors: HashMap<String, usize>,
    timers: BTreeSet<(Timestamp, u64)>,
}

fn timers_of(s: &Stored) -> impl Iterator<Item = Timestamp> {
    let e = &s.envelope;
    [
        e.expires_at,
        e.not_before,
        e.lease.as_ref().map(|l| l.expires_at),
    ]
    .into_iter()
    .flatten()
}

fn is_open(s: &Stored) -> bool {
    !s.envelope.dead && s.envelope.lease.is_none()
}

fn unindex(index: &mut HashMap<Key, BTreeSet<u64>>, key: &Key, id: u64) {
    if let Some(ids) = index.get_mut(key) {
        ids.remove(&id);
        if ids.is_empty() {
            index.remove(key);
        }
    }
}

impl State {
    pub fn get(&self, id: u64) -> Option<&Stored> {
        self.tuples.get(&id)
    }

    pub fn tuples(&self) -> &BTreeMap<u64, Stored> {
        &self.tuples
    }

    pub fn by_dedup(&self, key: &(Key, String)) -> Option<&Stored> {
        self.dedup.get(key).and_then(|id| self.tuples.get(id))
    }

    pub fn authored(&self, author: &str) -> usize {
        self.authors.get(author).copied().unwrap_or(0)
    }

    /// Tuples of the template's space and kind, in order of creation. Ids grow with
    /// revisions, so id order is (revision, id) order.
    pub fn candidates<'a>(&'a self, t: &Template) -> Box<dyn Iterator<Item = &'a Stored> + 'a> {
        self.select(&self.kinds, t)
    }

    /// The candidates that are neither leased nor dead: what `claim` and `take` choose
    /// from. The caller still has to check the backoff.
    pub fn open<'a>(&'a self, t: &Template) -> impl Iterator<Item = &'a Stored> + 'a {
        self.select(&self.open, t).filter(|s| is_open(s))
    }

    fn select<'a>(
        &'a self,
        index: &'a HashMap<Key, BTreeSet<u64>>,
        t: &Template,
    ) -> Box<dyn Iterator<Item = &'a Stored> + 'a> {
        if let Some(mas_core::Constraint::Eq(v)) = t.meta.get(&MetaKey::Id) {
            let id = v.as_int().and_then(|i| u64::try_from(i).ok());
            return Box::new(id.and_then(|id| self.tuples.get(&id)).into_iter());
        }
        match index.get(&(t.space.clone(), t.kind.clone())) {
            Some(ids) => Box::new(ids.iter().filter_map(|id| self.tuples.get(id))),
            None => Box::new(std::iter::empty()),
        }
    }

    /// Tuples with a timer at or before `now`, in id order.
    pub fn due(&self, now: Timestamp) -> BTreeSet<u64> {
        self.timers
            .range(..=(now, u64::MAX))
            .map(|(_, id)| *id)
            .collect()
    }

    /// Forgets timers at or before `now`, once they have been acted on.
    pub fn drop_due(&mut self, now: Timestamp) {
        while self.timers.first().is_some_and(|(at, _)| *at <= now) {
            self.timers.pop_first();
        }
    }

    pub fn next_timer(&self) -> Option<Timestamp> {
        self.timers.first().map(|(at, _)| *at)
    }

    /// Whether any tuple carries a lease, backoff or time to live.
    pub fn any_timed(&self) -> bool {
        self.tuples.values().any(|s| timers_of(s).next().is_some())
    }

    /// What a change does to the rows. Fails if it does not fit the state.
    pub fn effects(&self, change: &Change) -> Result<Vec<Effect>, String> {
        Ok(match change {
            Change::Out { tuple }
            | Change::Claimed { tuple }
            | Change::Released { tuple, .. }
            | Change::Failed { tuple, .. }
            | Change::Expired { tuple, .. }
            | Change::Dead { tuple } => vec![(tuple.id(), Some(tuple.clone()))],
            Change::Taken { tuple } | Change::Ttl { tuple } => vec![(tuple.id(), None)],
            Change::Renewed { id, lease } => {
                let mut s = self
                    .get(*id)
                    .ok_or_else(|| format!("renewed tuple {id} does not exist"))?
                    .clone();
                s.envelope.lease = Some(lease.clone());
                vec![(*id, Some(s))]
            }
            Change::Shifted { by_ms } => self
                .tuples
                .values()
                .filter(|s| timers_of(s).next().is_some())
                .map(|s| {
                    let mut s = s.clone();
                    let e = &mut s.envelope;
                    e.expires_at = e.expires_at.map(|t| t.shifted(*by_ms));
                    e.not_before = e.not_before.map(|t| t.shifted(*by_ms));
                    if let Some(l) = &mut e.lease {
                        l.expires_at = l.expires_at.shifted(*by_ms);
                    }
                    (s.id(), Some(s))
                })
                .collect(),
        })
    }

    /// Sets or removes a row and returns its key, if there was or is one.
    pub fn put(&mut self, (id, row): Effect) -> Option<Key> {
        let old = self.tuples.remove(&id);
        if let Some(s) = &old {
            let key = key_of(s);
            for at in timers_of(s) {
                self.timers.remove(&(at, id));
            }
            unindex(&mut self.kinds, &key, id);
            unindex(&mut self.open, &key, id);
            if !s.envelope.dead {
                if let Some(n) = self.authors.get_mut(&s.envelope.author) {
                    *n -= 1;
                    if *n == 0 {
                        self.authors.remove(&s.envelope.author);
                    }
                }
            }
            if let Some(d) = &s.envelope.dedup {
                let d = (key, d.clone());
                if self.dedup.get(&d) == Some(&id) {
                    self.dedup.remove(&d);
                }
            }
        }
        let key = row.as_ref().or(old.as_ref()).map(key_of);
        if let (Some(s), Some(key)) = (row, &key) {
            self.timers.extend(timers_of(&s).map(|at| (at, id)));
            self.kinds.entry(key.clone()).or_default().insert(id);
            if is_open(&s) {
                self.open.entry(key.clone()).or_default().insert(id);
            }
            if !s.envelope.dead {
                *self.authors.entry(s.envelope.author.clone()).or_default() += 1;
                if let Some(d) = &s.envelope.dedup {
                    self.dedup.insert((key.clone(), d.clone()), id);
                }
            }
            self.tuples.insert(id, s);
        }
        key
    }

    /// Folds one log record in.
    pub fn replay(&mut self, record: &LogRecord) -> Result<(), String> {
        if record.rev != self.rev + 1 {
            return Err(format!("revision {} follows {}", record.rev, self.rev));
        }
        for change in &record.changes {
            for effect in self.effects(change)? {
                self.put(effect);
            }
        }
        self.rev = record.rev;
        self.last_id = record.last_id;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use mas_core::{OutOpts, Tuple};

    use super::*;
    use crate::{Config, Engine, Location, ManualClock};

    /// Claimers do not look at what others have leased, nor at the dead.
    #[test]
    fn the_open_index_holds_only_open_tuples() {
        let clock = Arc::new(ManualClock::new(0));
        let mut e = Engine::open(&Location::Memory, Config::open("t"), clock.clone()).unwrap();
        let bob = e.principal("bob").unwrap();
        let (t, ttl) = (Template::new("s", "a"), Duration::from_secs(1));
        let open =
            |e: &Engine| -> Vec<u64> { e.state().open.values().flatten().copied().collect() };
        for _ in 0..2 {
            let opts = OutOpts::new().max_attempts(1);
            e.out(&bob, Tuple::new("s", "a"), &opts).unwrap();
        }
        assert_eq!(open(&e), [1, 2]);
        let c = e.claim(&bob, &t, ttl).unwrap().unwrap();
        assert_eq!(open(&e), [2]);
        e.release(&bob, c.id(), c.fence, "").unwrap();
        assert_eq!(open(&e), [1, 2]);
        e.claim(&bob, &t, ttl).unwrap().unwrap();
        clock.advance(ttl);
        e.tick().unwrap();
        assert_eq!(open(&e), [2]);
        e.step(&bob, &mas_core::Step::new().take(t))
            .unwrap()
            .unwrap();
        assert!(e.state().open.is_empty());
    }
}
