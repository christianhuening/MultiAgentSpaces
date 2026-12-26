//! Identifiers of section 11.1 and the validated strings that end up in file paths and
//! git command lines.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use mas_trust::{Digest, TaskRole};
use serde::{Deserialize, Serialize};

/// The literal that stands for an absent value in a matchable field.
pub const NONE: &str = "none";
/// The literal in a verify-request's `kit` field that asks for the realm's own tests.
pub const PRE_EXISTING: &str = "pre-existing";

/// The build tag with which a provider in Go is built without its old behaviour. It is for what
/// a program cannot decide while it runs, such as the fields of a struct.
pub const OLD_PATH_OFF_TAG: &str = "mas_old_path_off";

const MAX_NAME_BYTES: usize = 200;

/// A string that is not a valid identifier of its type.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {what} {value:?}: {why}")]
pub struct IdentError {
    /// The type of identifier.
    pub what: &'static str,
    /// The offending value, shortened and without the user part of a URL.
    pub value: String,
    /// The rule it breaks.
    pub why: &'static str,
}

impl IdentError {
    pub(crate) fn new(what: &'static str, value: &str, why: &'static str) -> Self {
        // Errors end up in logs, so what may be a password in a URL must not be in them.
        let shown = match (value.split_once("://"), value.rfind('@')) {
            (Some((scheme, _)), Some(at)) if at > scheme.len() => {
                format!("{scheme}://...{}", &value[at..])
            }
            _ => value.to_owned(),
        };
        IdentError {
            what,
            value: shown.chars().take(100).collect(),
            why,
        }
    }
}

macro_rules! validated_string {
    ($(#[$doc:meta])* $name:ident, $what:literal, $check:path) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            /// Validates `value`.
            pub fn new(value: impl Into<String>) -> Result<Self, IdentError> {
                let value = value.into();
                match $check(&value) {
                    Ok(()) => Ok($name(value)),
                    Err(why) => Err(IdentError::new($what, &value, why)),
                }
            }

            /// The string.
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl PartialEq<str> for $name {
            fn eq(&self, other: &str) -> bool {
                self.0 == other
            }
        }

        impl From<$name> for String {
            fn from(v: $name) -> String {
                v.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = IdentError;
            fn try_from(s: String) -> Result<Self, IdentError> {
                $name::new(s)
            }
        }

        impl FromStr for $name {
            type Err = IdentError;
            fn from_str(s: &str) -> Result<Self, IdentError> {
                $name::new(s)
            }
        }
    };
}

validated_string!(
    /// A full git SHA-1 commit id: 40 lowercase hex digits.
    CommitId,
    "commit id",
    check_commit
);
validated_string!(
    /// A branch name, without `refs/heads/`. Narrower than what git allows: ASCII
    /// letters, digits and `._/+-`, starting with a letter or digit.
    BranchName,
    "branch name",
    check_branch
);
validated_string!(
    /// Where a repository is fetched from: an absolute local path, or a `file://`,
    /// `https://` or `ssh://` URL. Passwords in URLs are refused, since the space must
    /// never hold credentials.
    RepoUrl,
    "repository url",
    check_url
);
validated_string!(
    /// A relative `/`-separated path that stays inside the directory it is joined to: no
    /// empty, `.`, `..` or `.git` component and no control characters.
    RelPath,
    "relative path",
    check_rel_path
);
validated_string!(
    /// A directory of a repository: a path like [`RelPath`], or `.` for its root.
    RepoDir,
    "directory",
    check_repo_dir
);

validated_string!(
    /// A build tag of Go: ASCII letters, digits, `_` and `.`. Not [`OLD_PATH_OFF_TAG`], which
    /// only the tests set.
    BuildTag,
    "build tag",
    check_build_tag
);
validated_string!(
    /// Packages of a Go module as the go command takes them, relative to its directory:
    /// `./cmd`, or `./test/e2e/...` for a directory with everything below it. `./` is the
    /// package in the directory itself.
    PackagePattern,
    "package pattern",
    check_package_pattern
);

impl RepoDir {
    /// The path from the root of the repository, `None` for the root itself.
    pub fn below_root(&self) -> Option<&str> {
        (self.0 != ".").then_some(self.0.as_str())
    }

    /// The directory in a checkout.
    pub fn in_checkout(&self, root: &Path) -> PathBuf {
        self.below_root()
            .map_or_else(|| root.to_owned(), |dir| root.join(dir))
    }
}

fn check_commit(s: &str) -> Result<(), &'static str> {
    let ok = s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    ok.then_some(()).ok_or("not 40 lowercase hex digits")
}

fn check_branch(s: &str) -> Result<(), &'static str> {
    if s.len() > MAX_NAME_BYTES {
        return Err("too long");
    }
    if !s.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return Err("must start with a letter or digit");
    }
    if !s
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"._/+-".contains(&b))
    {
        return Err("only letters, digits and ._/+- are allowed");
    }
    if s.contains("..") {
        return Err("contains \"..\"");
    }
    if s.split('/')
        .any(|c| c.is_empty() || c.starts_with('.') || c.ends_with('.') || c.ends_with(".lock"))
    {
        return Err("has a component git does not allow");
    }
    Ok(())
}

fn check_url(s: &str) -> Result<(), &'static str> {
    if s.chars().any(char::is_control) {
        return Err("contains control characters");
    }
    if s.starts_with('/') {
        return Ok(());
    }
    if s.contains(char::is_whitespace) {
        return Err("contains whitespace");
    }
    let Some((scheme, rest)) = s.split_once("://") else {
        // What `git clone` takes as well and hosting services show.
        return Err(match s.split_once(':') {
            Some((host, path)) if !host.is_empty() && !host.contains('/') && !path.is_empty() => {
                "written like for scp: write it as ssh://user@host/path"
            }
            _ => "neither an absolute path nor a URL",
        });
    };
    let authority = rest.split('/').next().unwrap_or("");
    match scheme {
        "file" if rest.starts_with('/') => Ok(()),
        "file" => Err("a file URL needs an absolute path"),
        "https" | "ssh" => {
            let (user, host) = authority.rsplit_once('@').unwrap_or(("", authority));
            if host.is_empty() || host.starts_with('-') || user.starts_with('-') {
                Err("has no usable host")
            } else if user.contains(':') || (scheme == "https" && !user.is_empty()) {
                Err("carries credentials")
            } else {
                Ok(())
            }
        }
        _ => Err("only file, https and ssh URLs are allowed"),
    }
}

fn check_rel_path(s: &str) -> Result<(), &'static str> {
    if s.chars().any(char::is_control) {
        return Err("contains control characters");
    }
    for component in s.split('/') {
        match component {
            "" => return Err("is empty, absolute or has an empty component"),
            "." | ".." => return Err("has a \".\" or \"..\" component"),
            c if c.eq_ignore_ascii_case(".git") => return Err("has a \".git\" component"),
            _ => {}
        }
    }
    Ok(())
}

fn check_repo_dir(s: &str) -> Result<(), &'static str> {
    match s {
        "." => Ok(()),
        _ => check_rel_path(s),
    }
}

fn check_build_tag(s: &str) -> Result<(), &'static str> {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"_.".contains(&b);
    if s.is_empty() {
        Err("is empty")
    } else if !s.bytes().all(allowed) {
        Err("only letters, digits, _ and . are allowed")
    } else if s == OLD_PATH_OFF_TAG {
        Err("leaves out a provider's old behaviour, which only its tests may do")
    } else {
        Ok(())
    }
}

/// Go builds no package whose path has other characters than these.
fn check_package_pattern(s: &str) -> Result<(), &'static str> {
    let Some(path) = s.strip_prefix("./") else {
        return Err("does not begin with \"./\"");
    };
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b);
    if !path.bytes().all(allowed) {
        return Err("only letters, digits and -._~+/ are allowed");
    }
    // The package in the directory of the module.
    if path.is_empty() {
        return Ok(());
    }
    for component in path.split('/') {
        match component {
            "" => return Err("has an empty component"),
            "." | ".." => return Err("has a \".\" or \"..\" component"),
            _ => {}
        }
    }
    Ok(())
}

/// Checks a name used in keys: realm, contract, version, person and the like. It must not
/// be empty, longer than 200 bytes, or contain `/` (which separates the parts of a key)
/// or control characters.
pub fn check_name(s: &str) -> Result<(), &'static str> {
    if s.is_empty() {
        Err("is empty")
    } else if s.len() > MAX_NAME_BYTES {
        Err("is longer than 200 bytes")
    } else if s.contains('/') {
        Err("contains \"/\"")
    } else if s.chars().any(char::is_control) {
        Err("contains control characters")
    } else {
        Ok(())
    }
}

/// Which tests a verify-request asks for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum KitSelector {
    /// The realm's own tests at `tests_from`; written `pre-existing`.
    PreExisting,
    /// The published kit with this manifest digest.
    Manifest(Digest),
}

impl fmt::Display for KitSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KitSelector::PreExisting => f.write_str(PRE_EXISTING),
            KitSelector::Manifest(d) => d.fmt(f),
        }
    }
}

impl FromStr for KitSelector {
    type Err = IdentError;
    fn from_str(s: &str) -> Result<Self, IdentError> {
        if s == PRE_EXISTING {
            return Ok(KitSelector::PreExisting);
        }
        s.parse().map(KitSelector::Manifest).map_err(|_| {
            IdentError::new(
                "kit selector",
                s,
                "neither \"pre-existing\" nor a sha256 digest",
            )
        })
    }
}

/// `<contract>/<realm>`: names an obligation, in its dedup key and in
/// `discharges.obligation` of the evidence for it.
pub fn obligation_key(contract: &str, realm: &str) -> String {
    format!("{contract}/{realm}")
}

/// `<ticket>/<job>`: names a job of a ticket.
pub fn job_key(ticket: &str, job: &str) -> String {
    format!("{ticket}/{job}")
}

/// The number of a job, which stands in fields and keys as a string; `None` if this is no such
/// string. There is one way to write each number, so equal jobs have equal names.
pub fn job_number(job: &str) -> Option<u32> {
    let number = job.parse().ok().filter(|n| *n > 0)?;
    (u32::to_string(&number) == job).then_some(number)
}

/// The round of the first attempt at a piece of work. A limit of `n` rounds hence allows
/// exactly `n` attempts.
pub const FIRST_ROUND: u32 = 1;

/// `<realm>/<role>/<contract>/<target>/<round>`: names a task. One for a ticket has the ticket in
/// the place of the contract and the job in that of the target.
pub fn task_key(realm: &str, role: TaskRole, contract: &str, target: &str, round: u32) -> String {
    let role = crate::field::enum_str(&role);
    format!("{realm}/{role}/{contract}/{target}/{round}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commits() {
        assert!(CommitId::new("0123456789abcdef0123456789abcdef01234567").is_ok());
        for bad in [
            "",
            "HEAD",
            "abc",
            "0123456789ABCDEF0123456789abcdef01234567",
        ] {
            assert!(CommitId::new(bad).is_err(), "{bad}");
        }
        assert!(CommitId::new(format!("{}\n", "a".repeat(39))).is_err());
    }

    #[test]
    fn build_tags() {
        for good in [
            "integration",
            "e2e",
            "go1.24",
            "386",
            "a_b",
            "Mas_old_path_off",
        ] {
            assert!(BuildTag::new(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "a,b",
            "a b",
            "!a",
            "a-b",
            "-a",
            "a\n",
            "ä",
            OLD_PATH_OFF_TAG,
        ] {
            assert!(BuildTag::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn package_patterns() {
        for good in [
            "./",
            "./...",
            "./cmd",
            "./test/e2e/...",
            "./a.b-c_d~e+f/x...",
            "./a..b",
        ] {
            assert!(PackagePattern::new(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            ".",
            "...",
            "cmd",
            "/cmd",
            "../x",
            "./../x",
            "./a/../../x",
            "./a/..",
            "./.",
            "./a/./b",
            "./a//b",
            "./a/",
            "./a b",
            "./a,./b",
            "./a\nb",
            "./a@v1",
            "-x",
        ] {
            assert!(PackagePattern::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn branches() {
        for good in ["main", "release/1.2", "feat/a-b_c+d"] {
            assert!(BranchName::new(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "-x",
            "--upload-pack=touch /tmp/x",
            "a..b",
            "a\nb",
            "a b",
            "/a",
            "a/",
            "a//b",
            "a.lock",
            "a/.b",
            "a:b",
            "a^",
            "a~1",
            "a@{1}",
            "+a",
            "a*",
            "ä",
        ] {
            assert!(BranchName::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn urls() {
        for good in [
            "/srv/git/b c.git",
            "file:///srv/b.git",
            "https://example.org/b.git",
            "ssh://git@example.org:22/b.git",
        ] {
            assert!(RepoUrl::new(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "-x",
            "--upload-pack=x",
            "b.git",
            "../b.git",
            "ext::sh -c x",
            "http://h/b",
            "file://host/b",
            "https:///b",
            "ssh://-oProxyCommand=x/b",
            "git@h:b.git",
            "https://user:pw@h/b",
            "https://token@h/b",
            "ssh://u:p@h/b",
            "/a\nb",
            "https://h/ b",
        ] {
            assert!(RepoUrl::new(bad).is_err(), "{bad}");
        }
        // The form hosting services show is the one people try first.
        let e = RepoUrl::new("git@example.org:team/b.git").unwrap_err();
        assert!(e.to_string().contains("ssh://user@host/path"), "{e}");
    }

    #[test]
    fn a_refused_url_does_not_show_its_credentials() {
        for bad in [
            "https://user:hunter2@h/b",
            "https://hunter2@h/b",
            "http://user:hunter2@h/b",
            "ssh://user:hunter2@/b",
            "ssh://user:hunter2@h/ b",
            "https://user:hunter2/x@h@/ b",
        ] {
            let e = RepoUrl::new(bad).unwrap_err();
            let told = format!("{e} {e:?}");
            assert!(!told.contains("hunter2"), "{told}");
            assert!(told.contains("/b") || told.contains("/ b"), "{told}");
        }
    }

    #[test]
    fn relative_paths() {
        for good in ["tests", "a/b.py", "-x", ".gitignore", "a..b"] {
            assert!(RelPath::new(good).is_ok(), "{good}");
        }
        for bad in [
            "", "/a", "a/", "a//b", ".", "../a", "a/../b", ".git/x", "a/.GIT", "a\nb",
        ] {
            assert!(RelPath::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn keys() {
        assert_eq!(obligation_key("inventory", "B"), "inventory/B");
        assert_eq!(
            task_key("B", TaskRole::Adapt, "inventory", "d1", 2),
            "B/adapt/inventory/d1/2"
        );
        assert_eq!(
            task_key("shop", TaskRole::Code, "acme.shop.12+2", "3", 1),
            "shop/code/acme.shop.12+2/3/1"
        );
    }

    #[test]
    fn a_job_has_one_name() {
        assert_eq!(job_number("1"), Some(1));
        assert_eq!(job_number("20"), Some(20));
        for bad in [
            "",
            "0",
            "01",
            "+1",
            "-1",
            " 1",
            "1 ",
            "1.0",
            "x",
            "4294967296",
        ] {
            assert_eq!(job_number(bad), None, "{bad:?}");
        }
    }
}
