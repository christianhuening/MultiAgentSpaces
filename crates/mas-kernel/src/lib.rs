//! The tuple space kernel.
//!
//! [`Engine`] is a synchronous, deterministic state machine over SQLite: given the same
//! calls and the same clock it produces the same log. It never waits, and its time only
//! moves on [`Engine::tick`]. [`Kernel`] puts one engine on a thread of its own, which
//! makes it the single writer, and adds everything about waiting: blocking operations,
//! first-come-first-served waiters and timers. [`Handle`] implements
//! [`mas_core::Space`] for one principal.
//!
//! ```
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> mas_core::Result<()> {
//! use std::time::Duration;
//! use mas_core::{OutOpts, Space, Step, Template, Tuple};
//! use mas_kernel::{Config, Kernel};
//!
//! let kernel = Kernel::in_memory(Config::open("example"))?;
//! let space = kernel.handle("worker")?;
//! space.out(Tuple::new("dev", "task").field("realm", "B"), OutOpts::new()).await?;
//! let task = space
//!     .claim(&Template::new("dev", "task"), Duration::from_secs(30), Duration::ZERO)
//!     .await?
//!     .expect("just inserted");
//! let done = Step::new().guard(task.consume()).out(Tuple::new("dev", "done"));
//! assert!(space.step(&done, Duration::ZERO).await?.is_some());
//! # Ok(())
//! # }
//! ```

mod clock;
mod config;
mod engine;
mod kernel;
mod state;
mod store;

pub use clock::{Clock, ManualClock, SystemClock};
pub use config::{Config, Limits};
pub use engine::{check_database, Engine, ReplayReport};
pub use kernel::{Handle, Kernel};
pub use store::Location;
