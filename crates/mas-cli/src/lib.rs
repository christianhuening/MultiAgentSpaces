//! The `mas` command as a library, so that tests and further commands can reuse its parts.
//!
//! - [`Profile`] is the file that makes somebody a participant, [`Participant`] the
//!   connection made from it, [`HttpBlobStore`] the hub's blob store over that connection.
//! - [`actors`] runs runner, flow rules, merge actor, worker and the bridge to GitHub from a
//!   participant.
//! - [`tickets`] starts, finds and withdraws tickets for groups without GitHub.
//! - [`world`] makes a demo world with a server configuration and profiles, [`Proposal`]
//!   is a change that an owner proposes, [`owner`] has the other moves people make.
//! - [`setup`] does the same for a group with repositories of its own, from a manifest;
//!   [`kits`], [`rehearsal`], [`contracts`] and [`moves`] are what its owners do then, and
//!   [`doctor`] checks a participant's setup.
//! - [`evidence`] exports and checks bundles, [`ledger`] sums up usage, [`watch`] follows
//!   events, [`describe`] puts tuples and events into words, [`spec`] reads them from
//!   command-line arguments.
//! - [`process`] runs programs under supervision, [`demo`] tells the reference story with
//!   it.
//! - [`cli`] is the command line itself.

pub mod actors;
mod blobs;
mod checkout;
pub mod cli;
pub mod contracts;
pub mod demo;
pub mod describe;
pub mod doctor;
mod error;
pub mod evidence;
pub mod files;
pub mod kits;
pub mod known;
pub mod ledger;
pub mod logging;
pub mod moves;
pub mod owner;
mod participant;
pub mod process;
pub mod profile;
mod proposal;
pub mod rehearsal;
pub mod setup;
mod signals;
mod span;
pub mod spec;
pub mod text;
pub mod tickets;
pub mod watch;
pub mod world;

pub use blobs::HttpBlobStore;
pub use error::{Error, Result};
pub use participant::Participant;
pub use profile::{Profile, Token};
pub use proposal::Proposal;
pub use signals::stop_token;
pub use span::Span;
