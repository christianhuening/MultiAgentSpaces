//! Tickets and their jobs, section 14 of `docs/ARCHITECTURE.md`.

mod board;
mod briefs;
mod rules;
mod status;
mod text;
mod verdict;

pub(crate) use status::{lasted, Lines};
pub use status::{
    shell_word, tickets, Activity, Awaits, FollowUpStatus, JobStatus, TicketStatus, Tickets,
};
