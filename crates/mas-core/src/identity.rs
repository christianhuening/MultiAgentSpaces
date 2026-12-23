use std::fmt;

use serde::{Deserialize, Serialize};

/// An authenticated identity, as configured in the kernel. Envelopes are stamped from
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Principal {
    pub name: String,
    pub role: String,
    /// Person the principal acts for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl Principal {
    pub fn new(name: impl Into<String>, role: impl Into<String>) -> Self {
        Principal {
            name: name.into(),
            role: role.into(),
            owner: None,
            provider: None,
            model: None,
        }
    }

    /// Sets the person the principal acts for.
    pub fn owner(mut self, owner: impl Into<String>) -> Self {
        self.owner = Some(owner.into());
        self
    }
}

/// What a rule can permit.
///
/// `read` covers `rd`, `scan`, `events` and the `read` and `absent` guards; `take` the
/// `take` guard; `claim` covers `claim` and everything done with the resulting lease
/// (`renew`, `release`, `consume`, `holds`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verb {
    Out,
    Read,
    Take,
    Claim,
}

impl fmt::Display for Verb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Verb::Out => "out",
            Verb::Read => "read",
            Verb::Take => "take",
            Verb::Claim => "claim",
        })
    }
}

/// Grants verbs on the spaces and kinds matching two globs (`*` any run of characters,
/// `?` one) to a role or to one principal. If both are named, both must match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    pub space: String,
    pub kind: String,
    pub verbs: Vec<Verb>,
}

impl Rule {
    /// A rule for every principal of a role.
    pub fn role(
        role: impl Into<String>,
        space: impl Into<String>,
        kind: impl Into<String>,
        verbs: impl Into<Vec<Verb>>,
    ) -> Self {
        Rule {
            role: Some(role.into()),
            principal: None,
            space: space.into(),
            kind: kind.into(),
            verbs: verbs.into(),
        }
    }

    /// A rule for one principal.
    pub fn principal(
        name: impl Into<String>,
        space: impl Into<String>,
        kind: impl Into<String>,
        verbs: impl Into<Vec<Verb>>,
    ) -> Self {
        Rule {
            role: None,
            principal: Some(name.into()),
            space: space.into(),
            kind: kind.into(),
            verbs: verbs.into(),
        }
    }

    /// Whether this rule permits the action. A rule naming neither a role nor a
    /// principal permits nothing.
    pub fn permits(&self, who: &Principal, verb: Verb, space: &str, kind: &str) -> bool {
        (self.role.is_some() || self.principal.is_some())
            && self.role.as_ref().unwrap_or(&who.role) == &who.role
            && self.principal.as_ref().unwrap_or(&who.name) == &who.name
            && self.verbs.contains(&verb)
            && glob_match(&self.space, space)
            && glob_match(&self.kind, kind)
    }
}

/// Whether `text` matches `pattern`, where `*` stands for any run of characters and `?`
/// for exactly one.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    // Position after the last star, and the text position it currently extends to.
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            pi += 1;
            star = Some((pi, ti));
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some((after, reach)) = star {
            pi = after;
            ti = reach + 1;
            star = Some((after, ti));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}
