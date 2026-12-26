use std::fmt;
use std::time::Duration;

use mas_core::SpaceError;
use mas_vocab::kinds::Wants;
use mas_vocab::{check_name, GithubIssue, IdentError, VocabError, DEFAULT_SPACE};

use crate::GithubError;

/// What proves to GitHub who the bridge is. Nothing shows it.
#[derive(Clone)]
pub struct Token(String);

impl Token {
    /// Refuses what cannot be sent. White space around it is dropped, as files and variables
    /// often end with a line break.
    pub fn new(token: &str) -> Result<Self, BridgeError> {
        let token = token.trim();
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
            let why = "the token for GitHub is empty or has characters that no token has";
            return Err(BridgeError::Config(why.into()));
        }
        Ok(Token(token.to_owned()))
    }

    pub(crate) fn reveal(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}

/// A repository whose issues are tickets, and its realm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repository {
    owner: String,
    name: String,
    realm: String,
}

impl Repository {
    /// `full_name` is that on GitHub, `acme/shop`. It becomes part of the ids of tickets, so it
    /// should stay the same, also when the repository gets another name.
    pub fn new(full_name: &str, realm: &str) -> Result<Self, BridgeError> {
        let (owner, name) = full_name.split_once('/').unwrap_or((full_name, ""));
        let bad = |e: IdentError| BridgeError::Config(e.to_string());
        GithubIssue::new(owner, name, 1).map_err(bad)?;
        let bad = |why| BridgeError::Config(format!("realm {realm:?} {why}"));
        check_name(realm).map_err(bad)?;
        Ok(Repository {
            owner: owner.to_owned(),
            name: name.to_owned(),
            realm: realm.to_owned(),
        })
    }

    /// The realm.
    pub fn realm(&self) -> &str {
        &self.realm
    }

    pub(crate) fn issue(&self, number: u64) -> Result<GithubIssue, IdentError> {
        GithubIssue::new(&self.owner, &self.name, number)
    }

    /// Whether the issue is one of this repository. GitHub's names ignore case.
    pub(crate) fn has(&self, issue: &GithubIssue) -> bool {
        self.owner.eq_ignore_ascii_case(issue.owner())
            && self.name.eq_ignore_ascii_case(issue.repository())
    }
}

/// As on GitHub, `acme/shop`.
impl fmt::Display for Repository {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

/// Settings of a [`crate::Bridge`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeConfig {
    /// Name of the tuple space.
    pub space: String,
    /// Where tickets come from and follow-ups go to.
    pub repositories: Vec<Repository>,
    /// Label by which a maintainer has an issue worked on.
    pub label: String,
    /// Label for an issue that wants an answer, not code.
    pub answer_label: String,
    /// Where GitHub's REST API is. The token goes there and nowhere else.
    pub api: String,
    /// Time between two passes if nothing changes in the space.
    pub poll: Duration,
    /// Name of the account that the token belongs to. Only needed where GitHub does not tell,
    /// which is so for GitHub Apps: there it is `<name of the app>[bot]`.
    pub account: Option<String>,
}

impl Default for BridgeConfig {
    /// No repositories yet; labels `mas` and `mas-question` on github.com, every 30 seconds.
    fn default() -> Self {
        BridgeConfig {
            space: DEFAULT_SPACE.into(),
            repositories: Vec::new(),
            label: "mas".into(),
            answer_label: "mas-question".into(),
            api: "https://api.github.com".into(),
            poll: Duration::from_secs(30),
            account: None,
        }
    }
}

impl BridgeConfig {
    pub(crate) fn check(&self) -> Result<(), BridgeError> {
        let bad = |why: String| Err(BridgeError::Config(why));
        for label in [&self.label, &self.answer_label] {
            // A comma separates labels in requests, a backtick ends them in comments.
            let odd = |c: char| c.is_control() || c == ',' || c == '`';
            if label.trim().is_empty() || label.contains(odd) {
                return bad(format!(
                    "{label:?} cannot be the label: it is empty or has a comma, a backtick or \
                     control characters"
                ));
            }
        }
        if same(&self.label, &self.answer_label) {
            return bad("the two labels are the same, so nobody knows what is wanted".into());
        }
        if self.repositories.is_empty() {
            return bad("there is no repository".into());
        }
        for (i, one) in self.repositories.iter().enumerate() {
            for other in &self.repositories[..i] {
                if same(&one.to_string(), &other.to_string()) || one.realm == other.realm {
                    return bad(format!(
                        "{one} for realm {:?} and {other} for realm {:?}: a repository has one \
                         realm, and a realm one repository",
                        one.realm, other.realm
                    ));
                }
            }
        }
        Ok(())
    }

    /// The label that asks for this.
    pub(crate) fn label_for(&self, wants: Wants) -> &str {
        match wants {
            Wants::Code => &self.label,
            Wants::Answer => &self.answer_label,
        }
    }
}

/// Whether two names of accounts, labels or repositories are the same to GitHub.
pub(crate) fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Why a pass, or a part of one, was not made.
#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    /// The settings cannot work; somebody has to change them.
    #[error("the bridge to GitHub: {0}")]
    Config(String),
    /// Something about one repository or issue is in the way. The others go on, and so does this
    /// one once somebody has seen to it.
    #[error("{0}")]
    Trouble(String),
    /// GitHub refused or failed a request.
    #[error(transparent)]
    Github(#[from] GithubError),
    /// The space refused or failed an operation.
    #[error(transparent)]
    Vocab(#[from] VocabError),
}

impl From<SpaceError> for BridgeError {
    fn from(e: SpaceError) -> Self {
        BridgeError::Vocab(e.into())
    }
}

impl From<IdentError> for BridgeError {
    fn from(e: IdentError) -> Self {
        BridgeError::Trouble(e.to_string())
    }
}

impl BridgeError {
    /// Whether it concerns more than the one issue or ticket being looked at.
    pub(crate) fn is_general(&self) -> bool {
        match self {
            BridgeError::Config(_) => true,
            BridgeError::Trouble(_) => false,
            BridgeError::Github(e) => e.is_general(),
            BridgeError::Vocab(VocabError::Space(e)) => matches!(
                e,
                SpaceError::Denied { .. }
                    | SpaceError::UnknownPrincipal { .. }
                    | SpaceError::Unavailable { .. }
                    | SpaceError::Internal { .. }
            ),
            BridgeError::Vocab(_) => false,
        }
    }

    /// Whether trying again later may help. GitHub's word that the token is not good is no
    /// reason to give up, as it has said so of good ones when it was in trouble.
    pub fn is_temporary(&self) -> bool {
        match self {
            BridgeError::Config(_) => false,
            BridgeError::Trouble(_) | BridgeError::Github(_) => true,
            BridgeError::Vocab(VocabError::Space(e)) => matches!(
                e,
                SpaceError::Unavailable { .. }
                    | SpaceError::Internal { .. }
                    | SpaceError::Limit { .. }
            ),
            BridgeError::Vocab(_) => false,
        }
    }
}
