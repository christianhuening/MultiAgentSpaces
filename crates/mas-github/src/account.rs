//! Under which account the bridge writes.

use std::sync::atomic::{AtomicBool, Ordering};

use mas_vocab::one_line;

use crate::client::{Github, User};
use crate::config::same;
use crate::{BridgeConfig, BridgeError, GithubError};

/// The account that the token belongs to. By it and a mark the bridge finds again what it has
/// written.
#[derive(Debug)]
pub(crate) struct Account {
    pub login: String,
    /// Whether GitHub says that the token is that of this account. It does not do so for Apps;
    /// there the name comes from the settings and could be wrong.
    pub is_told: bool,
    /// Whether something that the bridge has written was by this account.
    is_proven: AtomicBool,
}

impl Account {
    /// Asks GitHub, and has the settings help where that does not tell.
    pub async fn find(github: &Github, config: &BridgeConfig) -> Result<Account, BridgeError> {
        let told = |login, is_told| {
            Ok(Account {
                login,
                is_told,
                is_proven: AtomicBool::new(false),
            })
        };
        match (github.account().await, config.account.as_deref()) {
            (Ok(user), Some(name)) if !same(&user.login, name) => {
                Err(wrong_account(&user.login, name))
            }
            (Ok(user), _) => told(user.login, true),
            // At least whether there is such an account can be found out before anything is written.
            (Err(GithubError::Refused { .. }), Some(name)) => match github.user(name).await {
                Ok(user) => told(user.login, false),
                Err(GithubError::Refused { .. }) => told(name.to_owned(), false),
                Err(GithubError::NotFound) => Err(BridgeError::Config(format!(
                    "GitHub knows no account {0}. That of a GitHub App has [bot] behind the name \
                     of the App, perhaps {0}[bot]",
                    one_line(name)
                ))),
                Err(e) => Err(e.into()),
            },
            (Err(e), None) if e.is_about_an_app() => Err(BridgeError::Config(format!(
                "GitHub does not tell whose token this is, as with all GitHub Apps ({e}). Enter \
                 the name of the account, for an App <its name>[bot]"
            ))),
            (Err(e), _) => Err(e.into()),
        }
    }

    /// Checks who the author of something is that the bridge has just written. If it is another,
    /// the bridge must stop: it would not find what it has written, and write it again in each
    /// pass.
    pub fn check_author(&self, author: Option<&User>) -> Result<(), BridgeError> {
        let Some(author) = author else {
            return Ok(());
        };
        if !same(&author.login, &self.login) {
            return Err(wrong_account(&author.login, &self.login));
        }
        self.is_proven.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// Checks who else has written something that looks like the bridge's, before it writes its
    /// own. Whoever sees a mark can copy it, but few of them are Apps. So if an App did, and it is
    /// not certain which one the bridge is, it could be the bridge itself under its right name.
    pub fn check_similar<'a>(
        &self,
        authors: impl IntoIterator<Item = Option<&'a User>>,
    ) -> Result<(), BridgeError> {
        if self.is_told || self.is_proven.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut authors = authors.into_iter().flatten();
        match authors.find(|user| user.is_bot() && !same(&user.login, &self.login)) {
            Some(bot) => Err(BridgeError::Trouble(format!(
                "{0} has already written there what the bridge is about to write as {1}. If the \
                 token belongs to {0}, enter that as the account. If not, delete what {0} wrote",
                one_line(&bot.login),
                one_line(&self.login)
            ))),
            None => Ok(()),
        }
    }
}

fn wrong_account(is: &str, named: &str) -> BridgeError {
    BridgeError::Config(format!(
        "the token belongs to the account {}, not to {}",
        one_line(is),
        one_line(named)
    ))
}
