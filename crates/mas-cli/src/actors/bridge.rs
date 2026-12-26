use mas_github::{Bridge, BridgeConfig, Repository, Token};
use tokio_util::sync::CancellationToken;

use super::{join, Ended, Extent};
use crate::participant::Participant;
use crate::profile::check_token_env;
use crate::{Error, Result};

/// The settings in the profile and the token from the environment, ready for the bridge. No error
/// repeats the token.
pub(crate) fn settings(p: &Participant) -> Result<(BridgeConfig, Token)> {
    let Some(settings) = &p.profile.bridge else {
        return Err(Error::new(format!(
            "the profile of {} has no table [bridge]. The one of the bridge is bridge/bridge.toml in \
             the directory of mas init, which makes it if the manifest has a table [github]; for a \
             space that is there already, so does mas reissue",
            p.profile.principal
        )));
    };
    let name = &settings.token_env;
    check_token_env(name).map_err(|why| Error::new(format!("[bridge] {why}")))?;
    let repositories = settings.repositories.iter();
    let repositories = repositories.map(|(realm, name)| Repository::new(name, realm));
    let config = BridgeConfig {
        space: p.profile.space.clone(),
        repositories: repositories.collect::<Result<_, _>>()?,
        label: settings.label.clone(),
        answer_label: settings.answer_label.clone(),
        api: settings.api.clone(),
        poll: settings.poll.into(),
        account: settings.account.clone(),
    };
    let token = std::env::var(name).ok().filter(|t| !t.trim().is_empty());
    let token = token.ok_or_else(|| {
        Error::new(format!(
            "the environment variable {name}, which has to have the token for GitHub, is not set. \
             Make a token on GitHub that may read and write the issues of the repositories in the \
             profile, and set the variable to it where this command runs"
        ))
    })?;
    let token = Token::new(&token).map_err(|e| Error::new(format!("{name}: {e}")))?;
    Ok((config, token))
}

/// Turns issues on GitHub into tickets, and shows there what becomes of them. With
/// [`Extent::Once`] that is one pass, which waits for nothing but the hub; it fails if a part of
/// it did.
pub async fn bridge(p: &Participant, extent: Extent, cancel: &CancellationToken) -> Result<Ended> {
    let deadline = extent.deadline();
    // Said at once, and not only when the hub is there.
    let (config, token) = settings(p)?;
    let repositories: Vec<String> = config.repositories.iter().map(|r| r.to_string()).collect();
    let what = format!("bridge to GitHub for {}", repositories.join(", "));
    let verifier = match join(p, &what, deadline, cancel).await? {
        Ok(verifier) => verifier,
        Err(ended) => return Ok(ended),
    };
    let bridge = Bridge::new(p.space().clone(), verifier, token, config)?;
    if extent == Extent::Forever {
        bridge.run(cancel.clone()).await?;
        return Ok(Ended::Stopped);
    }
    // Cut short it has done a part, and the next pass does the rest.
    let Some(pass) = cancel.run_until_cancelled(bridge.once()).await else {
        return Ok(Ended::Stopped);
    };
    let pass = pass?;
    tracing::info!("{pass}");
    if !pass.failures.is_empty() {
        return Err(Error::new(format!(
            "not everything could be done:\n  {}",
            crate::text::block(&pass.failures.join("\n")).replace('\n', "\n  ")
        )));
    }
    Ok(match pass.is_idle() {
        true => Ended::Idle,
        false => Ended::Worked,
    })
}
