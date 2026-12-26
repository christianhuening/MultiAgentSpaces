//! Evidence that somebody without access to the hub can check: a file with the signed
//! statements behind the merges for one contract, and a check that needs nothing else but
//! the root public key.

mod bundle;
mod verify;

pub use bundle::{export, Bundle, Exported, FORMAT};
pub(crate) use verify::named_statements;
pub use verify::{read_root_key, verify, Consumer, Merge, Report, Run, LIMITS, TICKET_LIMITS};
