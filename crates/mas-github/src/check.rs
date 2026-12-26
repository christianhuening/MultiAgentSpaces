//! A look at the settings together with GitHub, for people who set the bridge up.

use mas_vocab::one_line;
use serde::Serialize;

use crate::account::Account;
use crate::bridge::same_repository;
use crate::client::{Github, Repo};
use crate::{BridgeConfig, BridgeError, GithubError, Repository, Token};

/// What [`check`] has found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    /// The account under which the bridge writes. GitHub does not tell it for the token of an App;
    /// then it is the one from the settings, if GitHub knows it.
    pub account: String,
    /// The repositories in the order of the settings.
    pub repositories: Vec<RepositoryCheck>,
}

/// What [`check`] has found out about one repository. Without a [`Self::problem`], everything else
/// is known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepositoryCheck {
    /// Its name in the settings, `acme/shop`.
    pub repository: String,
    /// Its realm.
    pub realm: String,
    /// Why the bridge cannot work here, for people: one sentence without a full stop, which can
    /// have words of GitHub in it.
    pub problem: Option<String>,
    /// Its present name on GitHub, which differs from [`Self::repository`] if somebody has changed
    /// it. That does no harm.
    pub full_name: Option<String>,
    /// Whether it has issues at all.
    pub issues_enabled: bool,
    /// Whether the token may write to issues. GitHub tells it only of some tokens; `None` means
    /// that the first comment will show it.
    pub may_write_issues: Option<bool>,
    /// Whether the label for work exists. If not, somebody has to create it before it can be set.
    pub label: bool,
    /// The same for the label that asks for an answer.
    pub answer_label: bool,
}

/// Asks GitHub whether the bridge could work with this token and these settings. Changes nothing.
///
/// Trouble with one repository is in its [`RepositoryCheck::problem`]. An error means that nothing
/// works at all: the settings are wrong, GitHub does not accept the token or cannot be reached.
/// Each text is fit for people and never has the token in it.
pub async fn check(token: &Token, config: &BridgeConfig) -> Result<Check, BridgeError> {
    config.check()?;
    let github = Github::new(&config.api, token.clone())?;
    let account = Account::find(&github, config).await?;
    let mut repositories = Vec::new();
    for repository in &config.repositories {
        let mut found = RepositoryCheck::new(repository);
        match found.look(&github, &account, config).await {
            Ok(problem) => found.problem = problem,
            Err(e) if e.is_general() => return Err(e.into()),
            Err(e) => found.problem = Some(e.to_string()),
        }
        repositories.push(found);
    }
    let paths = repositories.iter().map(|r| r.full_name.clone());
    let paths: Vec<_> = paths.collect();
    for (i, path) in paths.iter().enumerate() {
        let before = paths[..i].iter().position(|p| p.is_some() && p == path);
        if let Some(before) = before {
            let other = &repositories[before].repository;
            let why = same_repository(other);
            repositories[i].problem.get_or_insert(why);
        }
    }
    Ok(Check {
        account: account.login,
        repositories,
    })
}

impl RepositoryCheck {
    fn new(repository: &Repository) -> Self {
        RepositoryCheck {
            repository: repository.to_string(),
            realm: repository.realm().to_owned(),
            problem: None,
            full_name: None,
            issues_enabled: false,
            may_write_issues: None,
            label: false,
            answer_label: false,
        }
    }

    /// Fills in what there is to know and returns what is wrong.
    async fn look(
        &mut self,
        github: &Github,
        account: &Account,
        config: &BridgeConfig,
    ) -> Result<Option<String>, GithubError> {
        let repo = github.repository(&self.repository).await?;
        let path = repo.full_name.clone();
        self.full_name = Some(path.clone());
        self.issues_enabled = repo.has_issues;
        self.may_write_issues = may_write(&repo, account, github.scopes());
        if let Some(why) = repo.trouble() {
            return Ok(Some(why.to_owned()));
        }
        self.label = github.has_label(&path, &config.label).await?;
        self.answer_label = github.has_label(&path, &config.answer_label).await?;
        let newest = github.newest_issue(&path).await?;
        let ids: Vec<&str> = newest.iter().map(|i| i.node_id.as_str()).collect();
        let edits = github.edits(&ids).await;
        if let Err(e @ GithubError::Refused { .. }) = &edits {
            return Ok(Some(no_edits(e)));
        }
        edits?;
        let login = one_line(&account.login);
        // Without this the bridge does not know whose label counts.
        if let Err(e) = github.may_label(&path, &account.login).await {
            if e.is_general() {
                return Err(e);
            }
            return Ok(Some(format!(
                "GitHub does not tell {login} what others may do there. For that the account needs \
                 the role write ({e})"
            )));
        }
        Ok((self.may_write_issues == Some(false)).then(|| {
            format!(
                "{login} may not write to issues with this token. The account needs the role \
                 write, and the token the right to write issues"
            )
        }))
    }
}

/// Why no ticket can start if GitHub does not tell who has changed a text.
pub(crate) fn no_edits(e: &GithubError) -> String {
    format!(
        "GitHub does not tell with this token who has changed the text of an issue, and without \
         that no ticket starts. The token needs the right to read issues by GitHub's GraphQL API \
         ({e})"
    )
}

/// Whether the account may write to issues with a token that has these scopes, as far as GitHub
/// says so.
fn may_write(repo: &Repo, account: &Account, scopes: Option<&str>) -> Option<bool> {
    if repo.trouble().is_some() {
        return Some(false);
    }
    // What GitHub gives here for an App has no meaning.
    if !account.is_told {
        return None;
    }
    let role = repo.permissions.as_ref().map(|p| p.may_label());
    if role == Some(false) {
        return Some(false);
    }
    // Only the older sort of tokens has scopes, and GitHub does not say what a newer one may do.
    let mut scopes = scopes?.split(',').map(str::trim);
    let is_enough = scopes.any(|s| s == "repo" || s == "public_repo" && !repo.private);
    match is_enough {
        false => Some(false),
        true => role,
    }
}
