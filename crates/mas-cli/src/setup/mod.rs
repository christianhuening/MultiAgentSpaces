//! A group with repositories of its own: from one file that says who and what takes part to
//! a running space.
//!
//! - [`Manifest`] is that file, `space.toml`. It holds no secrets.
//! - [`init`] makes keys, tokens, the trust policy, the hub's configuration and a profile
//!   per participant from it; [`reissue`] does it again for a manifest that has changed, or
//!   to revoke a key.
//! - [`apply`] puts into the space what the manifest says: the trust policy as admin, and
//!   realms, their policies, dependencies and first contract versions as their owners.
//! - [`Identity`] names the participants.

mod apply;
mod identity;
mod issue;
mod manifest;

pub use apply::{apply, Applied, Change, Source};
pub use identity::Identity;
pub use issue::{init, reissue, Issued, Revoke, TRUST_POLICY_FILE};
pub(crate) use manifest::{check_framework, is_loopback};
pub use manifest::{
    ContractSource, Hub, KeySource, Manifest, Person, PolicySettings, RealmEntry, FRAMEWORKS,
};
