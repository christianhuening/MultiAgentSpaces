//! Everything that has happened in the space, as the demo has seen it.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use mas_core::{Event, EventKind, Template};
use mas_vocab::{Kind, Typed, DEFAULT_SPACE};
use mas_worker::COULD_NOT_WORK;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::{describe, watch, Participant, Result};

/// Events by revision, in the order of arrival within one.
type Events = BTreeMap<(u64, usize), Event>;

/// A growing record of events, filled by a task of its own.
#[derive(Clone, Default)]
pub(super) struct History {
    events: Arc<Mutex<Events>>,
    news: Arc<Notify>,
}

impl History {
    /// Follows the space from its beginning until cancelled.
    pub(super) fn follow(p: &Participant, echo: bool, cancel: CancellationToken) -> Self {
        let this = History::default();
        let (space, history) = (p.space().clone(), this.clone());
        tokio::spawn(async move {
            let templates = watch::interesting_kinds();
            let templates = templates.iter().map(|k| Template::new(DEFAULT_SPACE, k));
            let templates = templates.collect();
            let each = |event: &Event| {
                if echo {
                    tracing::debug!("{}", describe::event(event));
                }
                history.add(event.clone());
                true
            };
            if let Err(e) = watch::watch(&space, templates, Some(0), &cancel, each).await {
                tracing::error!("cannot follow the space any more: {e}");
            }
        });
        this
    }

    fn lock(&self) -> MutexGuard<'_, Events> {
        self.events.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(&self, event: Event) {
        let mut events = self.lock();
        let number = events.len();
        events.insert((event.rev, number), event);
        drop(events);
        self.news.notify_waiters();
    }

    /// Resolves when something has been added after the call.
    pub(super) fn news(&self) -> tokio::sync::futures::Notified<'_> {
        self.news.notified()
    }

    /// The events so far.
    pub(super) fn so_far(&self) -> Seen {
        Seen(self.lock().values().cloned().collect())
    }
}

/// Events up to some moment, oldest first.
#[derive(Debug, Clone)]
pub(super) struct Seen(pub(super) Vec<Event>);

impl Seen {
    /// Events of one sort about tuples of kind `T` that satisfy a condition.
    pub(super) fn of<'a, T: Kind + 'a>(
        &'a self,
        what: EventKind,
        matches: impl Fn(&Typed<T>) -> bool + 'a,
    ) -> impl DoubleEndedIterator<Item = (&'a Event, Typed<T>)> + 'a {
        self.0
            .iter()
            .filter(move |e| e.kind == what && e.tuple.tuple.kind == T::KIND)
            .filter_map(|e| Some((e, Typed::<T>::try_from(e.tuple.clone()).ok()?)))
            .filter(move |(_, t)| matches(t))
    }

    /// The first tuple of kind `T` put out that satisfies a condition.
    pub(super) fn first<T: Kind>(&self, matches: impl Fn(&Typed<T>) -> bool) -> Option<Typed<T>> {
        self.of(EventKind::Out, matches).next().map(|(_, t)| t)
    }

    /// A worker that has given a task back twice because its agent could not even begin, and
    /// the reason.
    pub(super) fn cannot_work(&self) -> Option<(&str, &str)> {
        let given_back = self.0.iter().filter(|e| e.kind == EventKind::Released);
        let failures: Vec<_> = given_back
            .filter_map(|e| {
                let why = e.reason.as_deref()?.strip_prefix(COULD_NOT_WORK)?;
                Some((e.principal.as_deref()?, why.trim_start_matches(": ")))
            })
            .collect();
        let again = |(who, _): &&(&str, &str)| failures.iter().filter(|f| f.0 == *who).count() > 1;
        failures.iter().rfind(again).copied()
    }

    /// All tuples of kind `T` put out that satisfy a condition.
    pub(super) fn all<T: Kind>(&self, matches: impl Fn(&Typed<T>) -> bool) -> Vec<Typed<T>> {
        self.of(EventKind::Out, matches).map(|(_, t)| t).collect()
    }
}

/// What went wrong, and who may know more.
#[derive(Debug)]
pub(super) enum Stop {
    /// Something expected did not happen.
    Waited {
        what: String,
        /// Names of the processes it depended on.
        on: Vec<String>,
    },
    /// A process has ended that should not have.
    Ended {
        name: String,
        how: std::process::ExitStatus,
    },
    /// Something else failed.
    Failed(crate::Error),
    /// The user has asked to stop.
    Interrupted,
}

impl<E: Into<crate::Error>> From<E> for Stop {
    fn from(e: E) -> Self {
        Stop::Failed(e.into())
    }
}

pub(super) type Told<T = ()> = Result<T, Stop>;

/// Fails unless something the story is about to claim is so.
pub(super) fn ensure(so: bool, claim: &str) -> Told {
    match so {
        true => Ok(()),
        false => {
            let why = format!("the story does not hold; it needs that {claim}");
            Err(crate::Error::new(why).into())
        }
    }
}
