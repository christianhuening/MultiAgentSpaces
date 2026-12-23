//! Names of the kernel principals. A principal's signing key goes by the same name (see
//! [`crate::DemoWorld::key`]).

/// Installs the trust policy; has no key of its own, since the root key is offline.
pub const ADMIN: &str = "admin";
/// The flow rules; sign nothing.
pub const FLOW: &str = "flow";
/// The test runner; also its identity in the trust policy.
pub const RUNNER: &str = "runner";
/// The root key. Not a principal.
pub const ROOT: &str = "root";

/// A person acting as realm owner, e.g. `owner-alice`.
pub fn owner(person: &str) -> String {
    format!("owner-{person}")
}

/// A person's coding agent, e.g. `agent-alice`.
pub fn agent(person: &str) -> String {
    format!("agent-{person}")
}

/// A realm's merge actor, e.g. `merge-a`; also its identity in the trust policy.
pub fn merge_actor(realm: &str) -> String {
    format!("merge-{realm}")
}
