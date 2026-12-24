use crate::digest::Digest;
use crate::error::TrustError;
use crate::policy::Policy;
use crate::statement::Delegation;
use crate::verifier::VerifiedStatement;
use chrono::{DateTime, Utc};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use std::fmt;

/// Compiles path globs. `*` and `?` stay within a path component, `**` crosses them.
/// With `include_dir`, `dir/**` also matches `dir` itself, which a patch could replace
/// by a file or symlink.
pub(crate) fn glob_set(patterns: &[String], include_dir: bool) -> Result<GlobSet, TrustError> {
    let invalid = |pattern: &str, why: String| TrustError::Invalid {
        what: "path glob",
        why: format!("{pattern:?}: {why}"),
    };
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        // Such a pattern could never match a repository path, so the rule would be void.
        if !is_plain_path(pattern) {
            return Err(invalid(pattern, "not a relative path pattern".into()));
        }
        let dir = pattern.strip_suffix("/**").filter(|_| include_dir);
        for p in [Some(pattern.as_str()), dir].into_iter().flatten() {
            let glob = GlobBuilder::new(p)
                .literal_separator(true)
                .build()
                .map_err(|e| invalid(pattern, e.to_string()))?;
            set.add(glob);
        }
    }
    set.build().map_err(|e| invalid("", e.to_string()))
}

/// Relative, `/`-separated, without empty, `.` or `..` components, and not in the quoted
/// form git uses for unusual names: what `git diff -z` reports.
fn is_plain_path(path: &str) -> bool {
    !path.starts_with('"') && !path.split('/').any(|c| matches!(c, "" | "." | ".."))
}

/// The touched paths that `policy.forbid_paths` protects, in the order given; empty means
/// the patch may proceed.
///
/// `touched` must hold every path the diff adds, changes or deletes, both sides of a
/// rename included, relative to the repository root. Callers must obtain the paths with
/// `git diff -z --no-renames --name-only` or equivalent: without `-z`, git quotes and
/// escapes unusual names, and no glob would match them. A path that is not in git's plain
/// form (quoted, absolute, or with empty, `.` or `..` components) counts as forbidden.
pub fn forbidden_paths<S: AsRef<str>>(
    policy: &Policy,
    touched: &[S],
) -> Result<Vec<String>, TrustError> {
    let set = glob_set(&policy.forbid_paths, true)?;
    Ok(touched
        .iter()
        .map(AsRef::as_ref)
        .filter(|p| !is_plain_path(p) || set.is_match(p))
        .map(str::to_owned)
        .collect())
}

/// Whether a person may offer a given patch to a realm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    /// Listed in `patch_from`.
    PatchFrom,
    /// Covered by the signed delegation with this statement digest.
    Delegated(Digest),
    /// Neither. Lists, for each delegation offered, why it does not cover the patch.
    Refused(Vec<(Digest, DelegationRefusal)>),
}

impl Admission {
    /// Whether the patch may be considered.
    pub fn is_admitted(&self) -> bool {
        !matches!(self, Admission::Refused(_))
    }
}

/// Why a delegation does not cover a patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DelegationRefusal {
    /// The statement is of another type.
    NotADelegation,
    /// It is for another realm.
    WrongRealm(String),
    /// It is for another person.
    WrongGrantee(String),
    /// It is for another contract.
    WrongContract(String),
    /// It has run out.
    Expired(DateTime<Utc>),
    /// The patch touches paths outside the allowlist.
    PathsOutsideAllowlist(Vec<String>),
}

impl fmt::Display for DelegationRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotADelegation => f.write_str("not a delegation"),
            Self::WrongRealm(r) => write!(f, "delegation is for realm {r:?}"),
            Self::WrongGrantee(g) => write!(f, "delegation is for person {g:?}"),
            Self::WrongContract(c) => write!(f, "delegation is for contract {c:?}"),
            Self::Expired(t) => write!(f, "delegation expired at {t}"),
            Self::PathsOutsideAllowlist(p) => {
                write!(f, "paths outside the allowlist: {}", p.join(", "))
            }
        }
    }
}

/// Decides whether `author` may offer a patch touching `touched` for `contract`.
///
/// Delegations arrive as [`VerifiedStatement`]s, so their signature by an owner of the
/// delegating realm has already been established. A single delegation must cover the
/// whole patch. This does not check `forbid_paths`, which binds everybody; see
/// [`forbidden_paths`].
pub fn is_patch_author_admitted<S: AsRef<str>>(
    policy: &Policy,
    author: &str,
    delegations: &[VerifiedStatement],
    now: DateTime<Utc>,
    contract: &str,
    touched: &[S],
) -> Admission {
    if policy.patch_from.iter().any(|p| p == author) {
        return Admission::PatchFrom;
    }
    let mut refusals = Vec::new();
    for statement in delegations {
        match covers(statement, policy, author, now, contract, touched) {
            Ok(()) => return Admission::Delegated(statement.digest().clone()),
            Err(why) => refusals.push((statement.digest().clone(), why)),
        }
    }
    Admission::Refused(refusals)
}

impl Delegation {
    /// Which of these paths the holder may not touch.
    pub fn not_covered<S: AsRef<str>>(&self, paths: &[S]) -> Vec<String> {
        // Globs were validated on verification; if they did not compile, nothing is allowed.
        let set = glob_set(&self.paths, false).unwrap_or_else(|_| GlobSet::empty());
        let paths = paths.iter().map(AsRef::as_ref);
        let outside = paths.filter(|p| !is_plain_path(p) || !set.is_match(p));
        outside.map(str::to_owned).collect()
    }
}

fn covers<S: AsRef<str>>(
    statement: &VerifiedStatement,
    policy: &Policy,
    author: &str,
    now: DateTime<Utc>,
    contract: &str,
    touched: &[S],
) -> Result<(), DelegationRefusal> {
    let d: &Delegation = statement.get().ok_or(DelegationRefusal::NotADelegation)?;
    if d.realm != policy.realm {
        return Err(DelegationRefusal::WrongRealm(d.realm.clone()));
    }
    if d.grantee != author {
        return Err(DelegationRefusal::WrongGrantee(d.grantee.clone()));
    }
    if d.contract != contract {
        return Err(DelegationRefusal::WrongContract(d.contract.clone()));
    }
    if now >= d.expires_at {
        return Err(DelegationRefusal::Expired(d.expires_at));
    }
    let outside = d.not_covered(touched);
    if outside.is_empty() {
        Ok(())
    } else {
        Err(DelegationRefusal::PathsOutsideAllowlist(outside))
    }
}
