//! The names of tickets (section 14.2).

use std::fmt;

use crate::ident::check_name;
use crate::IdentError;

/// GitHub's limits, with room for the owners of its enterprise edition. They keep every ticket id
/// within the length of a name.
const MAX_OWNER: usize = 60;
const MAX_REPOSITORY: usize = 100;

/// An issue on GitHub. Shown as people write it, `acme/shop#12`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GithubIssue {
    owner: String,
    repository: String,
    number: u64,
}

impl GithubIssue {
    /// Refuses names that GitHub does not give, as the ticket ids would not be unambiguous.
    pub fn new(owner: &str, repository: &str, number: u64) -> Result<Self, IdentError> {
        let plain = |c: char| c.is_ascii_alphanumeric() || "-_".contains(c);
        if owner.is_empty() || owner.len() > MAX_OWNER || !owner.chars().all(plain) {
            let why = "only letters, digits, - and _ are allowed, at most 60";
            return Err(IdentError::new("GitHub owner", owner, why));
        }
        let allowed = |c: char| plain(c) || c == '.';
        if [".", "..", ""].contains(&repository)
            || repository.len() > MAX_REPOSITORY
            || !repository.chars().all(allowed)
        {
            let why = "only letters, digits, -, _ and . are allowed, at most 100";
            return Err(IdentError::new("GitHub repository", repository, why));
        }
        if number == 0 {
            return Err(IdentError::new("issue number", "0", "issues begin with 1"));
        }
        Ok(GithubIssue {
            owner: owner.to_owned(),
            repository: repository.to_owned(),
            number,
        })
    }

    /// The issue that a ticket is about, in whichever run; `None` if its id is not made from one.
    pub fn of_ticket(id: &str) -> Option<Self> {
        let (base, _) = split_run(id);
        let (owner, rest) = base.split_once('.')?;
        let (repository, number) = rest.rsplit_once('.')?;
        let issue = Self::new(owner, repository, number.parse().ok()?).ok()?;
        // There is one id per issue, so 012 is none.
        (issue.ticket_id() == base).then_some(issue)
    }

    /// The id of the ticket in its first run: `<owner>.<repository>.<number>`. It is
    /// unambiguous, as an owner has no dot.
    pub fn ticket_id(&self) -> String {
        format!("{}.{}.{}", self.owner, self.repository, self.number)
    }

    /// The user or organisation.
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Name of the repository, without its owner.
    pub fn repository(&self) -> &str {
        &self.repository
    }

    /// Number of the issue.
    pub fn number(&self) -> u64 {
        self.number
    }
}

impl fmt::Display for GithubIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}#{}", self.owner, self.repository, self.number)
    }
}

/// Splits a ticket id into what all runs of the ticket have in common and the number of the run:
/// 1 for the first, whose id has no ending, 2 for `<id>+2` and so on. An ending that is not
/// written like that belongs to the name.
pub fn split_run(id: &str) -> (&str, u32) {
    let run = id.rsplit_once('+').and_then(|(base, run)| {
        let number: u32 = run.parse().ok()?;
        (number > 1 && !base.is_empty() && number.to_string() == run).then_some((base, number))
    });
    run.unwrap_or((id, 1))
}

/// The id of another run of a ticket, given the id of any. Fails if that is no name.
pub fn with_run(id: &str, run: u32) -> Result<String, IdentError> {
    let (base, _) = split_run(id);
    let id = match run {
        0 | 1 => base.to_owned(),
        _ => format!("{base}+{run}"),
    };
    check_name(&id).map_err(|why| IdentError::new("ticket id", &id, why))?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issues_and_tickets_name_each_other() {
        for (owner, repository, number, id, shown) in [
            ("acme", "shop", 12, "acme.shop.12", "acme/shop#12"),
            // The repository may have dots and may look like a number.
            ("a-b", "x.y.7", 1, "a-b.x.y.7.1", "a-b/x.y.7#1"),
            ("acme", ".github", 3, "acme..github.3", "acme/.github#3"),
        ] {
            let issue = GithubIssue::new(owner, repository, number).unwrap();
            assert_eq!(
                (issue.ticket_id().as_str(), &*issue.to_string()),
                (id, shown)
            );
            assert_eq!(GithubIssue::of_ticket(id).as_ref(), Some(&issue));
            let again = with_run(id, 3).unwrap();
            assert_eq!(GithubIssue::of_ticket(&again), Some(issue));
        }
        for other in [
            "",
            "shop",
            "acme.12",
            "acme.shop",
            "acme.shop.x",
            "acme.shop.0",
            "acme.shop.012",
            "acme.shop.+12",
            "acme.shop.12+1",
            "acme.shop.12+02",
            ".shop.12",
            "a b.shop.12",
            "acme...12",
            "acme.sh/op.12",
        ] {
            assert_eq!(GithubIssue::of_ticket(other), None, "{other:?}");
        }
    }

    #[test]
    fn names_that_could_be_mistaken_are_refused() {
        for (owner, repository, number) in [
            ("", "shop", 1),
            ("ac.me", "shop", 1),
            ("ac/me", "shop", 1),
            ("acme", "", 1),
            ("acme", "..", 1),
            ("acme", "shop+2", 1),
            ("acme", "sh/op", 1),
            ("acme", "sh\nop", 1),
            ("acme", "shop", 0),
        ] {
            assert!(GithubIssue::new(owner, repository, number).is_err());
        }
    }

    #[test]
    fn the_longest_id_is_a_name() {
        let (owner, repository) = ("o".repeat(MAX_OWNER), "r".repeat(MAX_REPOSITORY));
        let issue = GithubIssue::new(&owner, &repository, u64::MAX).unwrap();
        check_name(&issue.ticket_id()).unwrap();
        with_run(&issue.ticket_id(), u32::MAX).unwrap();
        assert!(with_run(&"x".repeat(200), 2).is_err());
        assert!(with_run("a/b", 2).is_err());
    }

    #[test]
    fn runs() {
        for (id, base, run) in [
            ("acme.shop.12", "acme.shop.12", 1),
            ("acme.shop.12+2", "acme.shop.12", 2),
            ("acme.shop.12+10", "acme.shop.12", 10),
            // Names that people have given.
            ("c++", "c++", 1),
            ("+2", "+2", 1),
            ("a+1", "a+1", 1),
            ("a+0", "a+0", 1),
            ("a+02", "a+02", 1),
            ("a+b", "a+b", 1),
        ] {
            assert_eq!(split_run(id), (base, run), "{id}");
            assert_eq!(with_run(id, run).unwrap(), id);
            let next = with_run(id, run + 1).unwrap();
            assert_eq!(split_run(&next), (base, run + 1), "{id}");
        }
    }
}
