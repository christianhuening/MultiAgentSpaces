use std::fmt;
use std::path::PathBuf;

use mas_trust::Role;
use mas_vocab::roles;

/// A participant, as the hub and the trust policy know it. Shown as the name of its
/// principal.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Identity {
    /// Publishes trust policies. Signs nothing; the root key does that offline.
    Admin,
    /// Applies the flow rules. Signs nothing.
    Flow,
    /// Runs the tests.
    Runner,
    /// Turns issues on GitHub into tickets. Signs nothing.
    Bridge,
    /// Merges for this realm.
    Merge(String),
    /// This person as the owner of realms.
    Owner(String),
    /// This person's coding agent.
    Agent(String),
}

impl fmt::Display for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Identity::Admin => f.write_str("admin"),
            Identity::Flow => f.write_str("flow"),
            Identity::Runner => f.write_str("runner"),
            Identity::Bridge => f.write_str("bridge"),
            Identity::Merge(realm) => write!(f, "merge-{realm}"),
            Identity::Owner(person) => write!(f, "owner-{person}"),
            Identity::Agent(person) => write!(f, "agent-{person}"),
        }
    }
}

impl Identity {
    /// Its role on the hub.
    pub fn role(&self) -> &'static str {
        match self {
            Identity::Admin => roles::ADMIN,
            Identity::Flow => roles::FLOW,
            Identity::Runner => roles::RUNNER,
            Identity::Bridge => roles::BRIDGE,
            Identity::Merge(_) => roles::MERGE_ACTOR,
            Identity::Owner(_) => roles::OWNER,
            Identity::Agent(_) => roles::AGENT,
        }
    }

    /// The person behind it.
    pub fn person(&self) -> Option<&str> {
        match self {
            Identity::Owner(person) | Identity::Agent(person) => Some(person),
            _ => None,
        }
    }

    /// Role and subject of its key in the trust policy, if it signs.
    pub(super) fn signs_as(&self) -> Option<(Role, String)> {
        match self {
            Identity::Admin | Identity::Flow | Identity::Bridge => None,
            Identity::Runner => Some((Role::Runner, self.to_string())),
            // The merge actor's word counts only if principal and subject are the same.
            Identity::Merge(_) => Some((Role::MergeActor, self.to_string())),
            Identity::Owner(person) => Some((Role::Owner, person.clone())),
            Identity::Agent(person) => Some((Role::Agent, person.clone())),
        }
    }

    /// The one with this role and subject in a trust policy.
    pub(super) fn of_key(role: Role, subject: &str) -> Option<Identity> {
        match role {
            Role::Runner => Some(Identity::Runner),
            Role::MergeActor => subject
                .strip_prefix("merge-")
                .map(|realm| Identity::Merge(realm.into())),
            Role::Owner => Some(Identity::Owner(subject.into())),
            Role::Agent => Some(Identity::Agent(subject.into())),
        }
    }

    /// Whether a principal's name is one that this type gives out.
    pub(super) fn is_ours(name: &str) -> bool {
        matches!(name, "admin" | "flow" | "runner" | "bridge")
            || ["merge-", "owner-", "agent-"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
    }

    /// The directory with its files, for one receiver, and the stem of their names.
    fn place(&self) -> (PathBuf, &'static str) {
        match self {
            Identity::Admin => ("operator".into(), "admin"),
            Identity::Flow => ("operator".into(), "flow"),
            Identity::Runner => ("runner".into(), "runner"),
            Identity::Bridge => ("bridge".into(), "bridge"),
            Identity::Merge(realm) => (PathBuf::from("merge").join(realm), "merge"),
            Identity::Owner(person) => (PathBuf::from("people").join(person), "owner"),
            Identity::Agent(person) => (PathBuf::from("people").join(person), "agent"),
        }
    }

    /// Its profile, below the directory that `mas init` fills.
    pub fn profile_file(&self) -> PathBuf {
        let (dir, stem) = self.place();
        dir.join(format!("{stem}.toml"))
    }

    /// The name of its key file, beside the profile.
    pub(super) fn key_name(&self) -> String {
        format!("{}.json", self.place().1)
    }

    /// Its key file, below the directory that `mas init` fills.
    pub fn key_file(&self) -> PathBuf {
        self.place().0.join(self.key_name())
    }
}
