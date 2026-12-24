//! The reference scenario of `docs/ARCHITECTURE.md` section 6 as a reproducible world.
//!
//! Provider `a` serves the contract `inventory`; `b`, `c` and `d` consume it; the owners
//! are alice, bob, carol and dave. [`DemoWorld::create`] builds repositories, keys, the
//! trust policy, realm policies and provider kits from `demo/fixtures`. It starts
//! nothing: the caller runs a kernel with [`DemoWorld::kernel_config`], fills it with
//! [`DemoWorld::seed`] and plays the scenario's moves ([`DemoWorld::propose_change`] and
//! the others).
//!
//! ```no_run
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! use mas_demo::{names, repo_fixtures_dir, DemoOptions, DemoWorld};
//!
//! let work = std::env::temp_dir().join("mas-demo");
//! let world = DemoWorld::create(&repo_fixtures_dir(), &work, DemoOptions::default()).await?;
//! let kernel = mas_kernel::Kernel::in_memory(world.kernel_config())?;
//! world.seed(|principal| kernel.handle(principal)).await?;
//! let alice = kernel.handle(&names::owner("alice"))?;
//! assert!(world.propose_change(&alice).await?.is_some());
//! # Ok(()) }
//! ```
//!
//! # Taking part from another process
//!
//! [`DemoWorld::open`] gives a second process the same world. It reads what `create` has
//! left in the work directory:
//!
//! | Path | Contents |
//! |---|---|
//! | `repos/<realm>.git` | bare repository of each service |
//! | `keys/<name>.json` | key pair of each actor, by the names in [`names`] |
//! | `keys/root.pub.json` | the root **public** key, which verifiers pin: `{key_id, public}` |
//! | `blobs/` | blob store with the kits' archives |
//! | `world.json` | everything else: options, trust policy, realms with their policies, kits, contract versions, and where the scripted agents are. Written last, so it marks a complete world |
//!
//! Only the key files are secret. A participant needs the ones it signs with and no others,
//! least of all `keys/root.json`: with that one missing everything but
//! [`DemoWorld::key`]`(names::ROOT)` works.
//!
//! The directory cannot be moved, since the URLs of the repositories are absolute paths, and
//! the scripted agents stay in the fixtures.
//!
//! **The keys are derived from public seeds.** They make runs reproducible and protect
//! nothing.

mod error;
mod file;
mod kits;
pub mod names;
mod policies;
mod scenario;
mod world;

pub use error::DemoError;
pub use kits::DemoKits;
pub use world::{repo_fixtures_dir, AgentPrograms, DemoOptions, DemoRealm, DemoWorld};

/// The contract that changes.
pub const CONTRACT: &str = "inventory";
/// Realm that owns [`CONTRACT`].
pub const PROVIDER: &str = "a";
/// Realms that consume [`CONTRACT`].
pub const CONSUMERS: [&str; 3] = ["b", "c", "d"];
/// The persons, in the order of the realms they own.
pub const PERSONS: [&str; 4] = ["alice", "bob", "carol", "dave"];
/// Trust domain of the world's trust policy, which runner statements must name.
pub const TRUST_DOMAIN: &str = "mas-demo";
/// The test framework of all services and kits.
pub const FRAMEWORK: &str = "python-unittest";
/// The test directory of all services.
pub const TEST_DIR: &str = "tests";
