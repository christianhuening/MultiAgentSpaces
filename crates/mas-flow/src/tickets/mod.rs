//! Tickets and their jobs, section 14 of `docs/ARCHITECTURE.md`.

mod board;
mod briefs;
mod rules;
mod status;
mod text;
mod verdict;

pub use status::{tickets, Activity, FollowUpStatus, JobStatus, TicketStatus, Tickets};
