//! Pure types of the MultiAgentSpaces tuple space.
//!
//! This crate has no I/O and no runtime. It defines what a tuple is ([`Tuple`],
//! [`Envelope`], [`Stored`]), how tuples are selected ([`Template`], [`Constraint`]),
//! the atomic multi-tuple operation ([`Step`]) and the [`Space`] trait every client of
//! the space is written against, in process or over HTTP.
//!
//! ```
//! use mas_core::{Step, Template, TupleExpr};
//!
//! // Advance a contract head, but only from the head we know.
//! let step = Step::new()
//!     .take(Template::new("dev", "lineage").eq("contract", "orders").eq("head", "d0"))
//!     .out(TupleExpr::new("dev", "lineage").field("contract", "orders").field("head", "d1"));
//! assert_eq!(step.guards.len(), 1);
//! ```

mod error;
mod identity;
mod log;
mod space;
mod step;
mod template;
mod tuple;
mod value;

pub use error::{Result, SpaceError};
pub use identity::{glob_match, Principal, Rule, Verb};
pub use log::{Change, Event, EventBatch, EventKind, LogRecord};
pub use space::{Claimed, Commit, OutResult, Snapshot, Space};
pub use step::{Expr, Guard, Op, OutOpts, Step, TupleExpr};
pub use template::{Bindings, Constraint, MetaKey, Range, Template};
pub use tuple::{Envelope, Lease, Stored, Tuple};
pub use value::{Timestamp, Value};
