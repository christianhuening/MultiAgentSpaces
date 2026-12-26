use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::select_all;
use mas_core::{Space, Template};
use mas_trust::Verifier;
use mas_vocab::kinds::{FollowUp, Job, Ticket};
use mas_vocab::{one_line, Kind};
use tokio::sync::OnceCell;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::account::Account;
use crate::client::{Github, Issue};
use crate::world::World;
use crate::{BridgeConfig, BridgeError, GithubError, Repository, Token};

/// Changes in the space often come several at a time. One pass is enough for them.
const SETTLE: Duration = Duration::from_secs(5);

/// Kinds that say something new about a ticket.
const WATCHED: [&str; 3] = [Ticket::KIND, Job::KIND, FollowUp::KIND];

/// What one pass did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Pass {
    /// Revision from which on to watch for changes this pass may not have seen.
    pub rev: u64,
    /// Ids of the tickets started.
    pub started: Vec<String>,
    /// Ids of the tickets withdrawn, and why.
    pub withdrawn: Vec<String>,
    /// Addresses of the issues that follow-ups have now.
    pub filed: Vec<String>,
    /// Issues that got a new comment, or a new text in one.
    pub commented: Vec<String>,
    /// Issues closed.
    pub closed: Vec<String>,
    /// Labels that count for nothing, and why. They stay so until somebody sets them again.
    pub ignored: Vec<String>,
    /// What could not be done for a reason of its own. The rest of the pass went on.
    pub failures: Vec<String>,
}

impl Pass {
    /// Whether the pass changed nothing, neither in the space nor on GitHub.
    pub fn is_idle(&self) -> bool {
        self.started.is_empty()
            && self.withdrawn.is_empty()
            && self.filed.is_empty()
            && self.commented.is_empty()
            && self.closed.is_empty()
    }

    /// Keeps what went wrong with `what`, unless it ends the whole pass.
    pub(crate) fn note<T>(
        &mut self,
        what: &impl fmt::Display,
        result: Result<T, BridgeError>,
    ) -> Result<Option<T>, BridgeError> {
        match result {
            Ok(done) => Ok(Some(done)),
            Err(e) if e.is_general() => Err(e),
            Err(e) => {
                self.failures.push(format!("{what}: {e}"));
                Ok(None)
            }
        }
    }
}

impl fmt::Display for Pass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut any = false;
        for (what, all) in [
            ("started", &self.started),
            ("withdrew", &self.withdrawn),
            ("opened", &self.filed),
            // New comments and changes to those there are.
            ("wrote on", &self.commented),
            ("closed", &self.closed),
            ("ignored", &self.ignored),
            ("failed", &self.failures),
        ] {
            for one in all {
                if any {
                    f.write_str("; ")?;
                }
                write!(f, "{what} {}", one_line(one))?;
                any = true;
            }
        }
        if !any {
            f.write_str("nothing to do")?;
        }
        Ok(())
    }
}

/// A repository that GitHub has answered for in this pass.
#[derive(Debug)]
pub(crate) struct Place<'a> {
    pub repository: &'a Repository,
    /// Its present full name.
    pub path: String,
    /// The open issues that have one of the labels.
    pub labelled: BTreeMap<u64, Issue>,
    /// Issues that could not be looked at in this pass.
    pub unsure: BTreeSet<u64>,
    /// The newest event of each issue that was looked at in this pass.
    pub seen: BTreeMap<u64, u64>,
}

/// The bridge between the issues of GitHub and the tickets of a space (section 14.7), to be run
/// with a principal of role `bridge`.
///
/// It keeps nothing that it could not do without. A pass can be repeated or cut short at any
/// point. Only one should run at a time; see the crate documentation for what two do.
pub struct Bridge<S> {
    pub(crate) space: S,
    /// Shared, so that no pass goes back to an older trust policy.
    verifier: Arc<Mutex<Verifier>>,
    pub(crate) config: BridgeConfig,
    pub(crate) github: Github,
    account: OnceCell<Account>,
    /// Tickets that seem not to be wanted any more, without a record of who said so, and for how
    /// many passes that has been so.
    pub(crate) doubts: Mutex<BTreeMap<String, u32>>,
}

impl<S: Space> Bridge<S> {
    /// Checks the settings; neither GitHub nor the space is asked anything yet. `verifier` tells
    /// which of the tickets that owners write count.
    pub fn new(
        space: S,
        verifier: Verifier,
        token: Token,
        config: BridgeConfig,
    ) -> Result<Self, BridgeError> {
        config.check()?;
        Ok(Bridge {
            space,
            verifier: Arc::new(Mutex::new(verifier)),
            github: Github::new(&config.api, token)?,
            config,
            account: OnceCell::new(),
            doubts: Mutex::default(),
        })
    }

    /// Makes passes until cancelled: one per [`BridgeConfig::poll`], and one soon after something
    /// has changed in the space. Whatever may pass by itself is logged and tried again. Ends with
    /// an error only if somebody has to change the settings, or if the space refuses this
    /// principal.
    pub async fn run(&self, cancel: CancellationToken) -> Result<(), BridgeError> {
        // Dropping a pass half way is as good as crashing, which is harmless.
        tokio::select! {
            biased;
            () = cancel.cancelled() => Ok(()),
            result = self.run_forever() => result,
        }
    }

    async fn run_forever(&self) -> Result<(), BridgeError> {
        let poll = self.config.poll;
        let mut told = BTreeSet::new();
        loop {
            let mut trouble = BTreeSet::new();
            let next = match self.once().await {
                Ok(pass) => {
                    if !pass.is_idle() {
                        info!(rev = pass.rev, "{pass}");
                    }
                    trouble.extend(pass.failures);
                    trouble.extend(pass.ignored);
                    // If the answer to a change was lost, GitHub gets the time to show it.
                    match self.github.is_unsure() {
                        true => Err(poll),
                        false => Ok(pass.rev),
                    }
                }
                Err(e) => {
                    trouble.insert(e.to_string());
                    Err(self.pause_after(e)?)
                }
            };
            for new in trouble.difference(&told) {
                warn!("{}", one_line(new));
            }
            told = trouble;
            let pause = match next {
                Ok(rev) => match self.changed(rev).await {
                    Ok(()) => continue,
                    Err(e) => self.pause_after(e)?,
                },
                Err(pause) => pause,
            };
            sleep(pause).await;
        }
    }

    /// How long to wait after an error. Gives it back if that does not help.
    fn pause_after(&self, e: BridgeError) -> Result<Duration, BridgeError> {
        let poll = self.config.poll;
        match &e {
            BridgeError::Github(GithubError::Limited { wait }) => Ok(poll.max(*wait)),
            BridgeError::Github(_) => Ok(poll),
            _ if e.is_temporary() => Ok(poll.min(SETTLE)),
            _ => Err(e),
        }
    }

    /// Waits for a change in the space after `rev`, or for the next pass to be due.
    async fn changed(&self, rev: u64) -> Result<(), BridgeError> {
        let polls = WATCHED.map(|kind| {
            let template = Template::new(&self.config.space, kind);
            let wait = self.config.poll;
            Box::pin(async move { self.space.events(&template, rev, 1, wait).await })
        });
        let (first, _, _) = select_all(polls).await;
        if !first?.events.is_empty() {
            sleep(self.config.poll.min(SETTLE)).await;
        }
        Ok(())
    }

    /// One pass over everything. Does not wait, not even for GitHub's limits: these end it with
    /// [`GithubError::Limited`]. So does whatever would stop all other requests, too.
    pub async fn once(&self) -> Result<Pass, BridgeError> {
        self.github.next_pass();
        let account = self.account().await?;
        let world = self.read().await?;
        let mut pass = Pass {
            rev: world.rev,
            ..Pass::default()
        };
        let mut places = Vec::new();
        let mut paths = BTreeMap::new();
        for repository in &self.config.repositories {
            self.github.next_repository();
            let place = self.place(repository, &mut paths).await;
            let Some(mut place) = pass.note(repository, place)? else {
                continue;
            };
            let done = self.take_in(&mut place, account, &world, &mut pass).await;
            if pass.note(repository, done)?.is_some() {
                places.push(place);
            }
        }
        let mut world = self.read().await?;
        self.file_follow_ups(&places, account, &mut world, &mut pass)
            .await?;
        self.show_all(&places, account, &world, &mut pass).await?;
        Ok(pass)
    }

    /// Asks GitHub for a repository. `paths` has those of this pass by their present names.
    async fn place<'a>(
        &self,
        repository: &'a Repository,
        paths: &mut BTreeMap<String, &'a Repository>,
    ) -> Result<Place<'a>, BridgeError> {
        let repo = self.github.repository(&repository.to_string()).await?;
        if let Some(why) = repo.trouble() {
            return Err(BridgeError::Trouble(why.to_owned()));
        }
        if let Some(other) = paths.insert(repo.full_name.clone(), repository) {
            paths.insert(repo.full_name, other);
            return Err(BridgeError::Trouble(same_repository(&other.to_string())));
        }
        Ok(Place {
            repository,
            path: repo.full_name,
            labelled: BTreeMap::new(),
            unsure: BTreeSet::new(),
            seen: BTreeMap::new(),
        })
    }

    async fn read(&self) -> Result<World, BridgeError> {
        let BridgeConfig {
            space,
            repositories,
            ..
        } = &self.config;
        Ok(World::read(&self.space, space, repositories, &self.verifier).await?)
    }

    async fn account(&self) -> Result<&Account, BridgeError> {
        let find = || Account::find(&self.github, &self.config);
        self.account.get_or_try_init(find).await
    }
}

/// Why a repository is of no use if another in the settings has led to it.
pub(crate) fn same_repository(other: &str) -> String {
    format!("it is the same repository as {other}, which has another name now")
}
