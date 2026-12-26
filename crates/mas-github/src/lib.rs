//! The bridge between the issues of GitHub and the tickets of a space
//! (`docs/ARCHITECTURE.md` section 14.7). No model takes part.
//!
//! [`Bridge`] makes passes. Each one
//!
//! 1. starts a ticket for every open issue on which somebody who may has set the label, and
//!    withdraws those whose issue was closed or has lost it,
//! 2. opens issues for the follow-ups that agents found,
//! 3. says in one comment per ticket where it stands, in further ones what waits for a person and
//!    what the answer is, and closes the issues of tickets that are done.
//!
//! [`check`] looks without changing anything whether that could work, for people who set it up.
//!
//! # What crashes and failures can do
//!
//! The bridge keeps nothing between passes that it could not do without, so it can stop at any
//! point, and start again elsewhere.
//!
//! - **One approval, one ticket.** The ticket has the id of the event by which the label was set.
//!   No other is started for the same event, even if somebody has taken the ticket out of the
//!   space: its history tells. The key of the ticket sees to it that of two bridges only one
//!   starts it.
//! - **One issue per follow-up, one comment of each sort.** Both begin with a mark that does not
//!   show. Before the bridge writes one, it looks for the mark, so nothing is written twice after
//!   a crash or a lost answer. A request that changes something is never just sent again.
//! - **A failure withdraws nothing.** A ticket is withdrawn if GitHub has a record that somebody
//!   closed its issue or took the label off, or says that the issue was deleted or moved. If it
//!   only looks like that, it has to look so for a number of passes.
//! - **Trouble stays where it is.** If a repository is archived, has no issues or gives no answers,
//!   the others go on. Only what concerns all requests ends a pass: a limit, a token that is not
//!   accepted, or no connection. Only wrong settings end the bridge, and a space that refuses it.
//!
//! What cannot be excluded: two bridges at the same moment can both find nothing and both write,
//! as GitHub has no way to write something only once. The next pass of either deletes the surplus
//! comment. A surplus issue is closed at once by the bridge that did not get to record its own. It
//! has no label, so nobody works on it, even if it stays because that bridge crashes right then.
//! The same can happen to a single bridge if GitHub does not show something yet that it has taken
//! before. That is why a pass is followed by a pause if the answer to a change was missing.
//!
//! # Whom the bridge believes
//!
//! A label counts if whoever set it has the permission to triage. What strangers write reaches
//! agents only if such a person set the label afterwards, and at least a minute after the last
//! change by a stranger. Agents get what GitHub shows of a text, as that person has not seen more.
//! On the way back, whatever agents wrote is made harmless first: it calls nobody, closes nothing
//! and hides nothing.
//!
//! # Requests
//!
//! GitHub allows 5000 in an hour, but does not count those to which it answers that nothing has
//! changed. So a pass without news costs nothing, and one with news as many as there are changes.
//! Who has changed a text is asked for only when a ticket is about to start.
//! What GitHub refuses, it counts, so that is not asked for again for some minutes.
//!
//! # A simulated GitHub
//!
//! With the feature `fake`, the module `fake` has one for tests and the demo.

mod account;
mod bridge;
mod check;
mod client;
mod config;
#[cfg(feature = "fake")]
pub mod fake;
mod intake;
mod render;
mod show;
mod text;
mod visible;
mod world;

pub use bridge::{Bridge, Pass};
pub use check::{check, Check, RepositoryCheck};
pub use client::GithubError;
pub use config::{BridgeConfig, BridgeError, Repository, Token};
