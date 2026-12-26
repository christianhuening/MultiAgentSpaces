//! Evidence that somebody without access to the hub can check: a file with the signed
//! statements behind the merges for one contract or one ticket, and a check that needs nothing
//! else but the root public key.

mod bundle;
mod ticket;
mod verify;

pub use bundle::{export, Bundle, Exported, FORMAT};
pub use ticket::{JobTests, JobView, Shown, TicketView};
pub(crate) use verify::named_statements;
pub use verify::{read_root_key, verify, Consumer, Merge, Report, Run, LIMITS, TICKET_LIMITS};
