use std::path::Path;
use std::time::Duration;

use mas_client::{Client, Info};
use mas_core::{Space, SpaceError};
use mas_trust::{KeyPair, Verifier};
use mas_vocab::kinds::TrustPolicy;
use mas_vocab::{scan_kind, Kind};
use tokio_util::sync::CancellationToken;

use crate::blobs::HttpBlobStore;
use crate::files::check_private;
use crate::profile::Profile;
use crate::{Error, Result};

/// Most trust policies looked at.
const POLICIES: usize = 10_000;
const PAUSE: Duration = Duration::from_secs(1);
/// Longest wait for a trust policy in one request.
const WAIT: Duration = Duration::from_secs(30);

/// Somebody who takes part with nothing but a profile, the key file it names and network
/// access.
#[derive(Debug, Clone)]
pub struct Participant {
    /// The profile it was made from.
    pub profile: Profile,
    client: Client,
}

impl Participant {
    /// Does not connect yet.
    pub fn new(profile: Profile) -> Result<Self> {
        let client = Client::new(&profile.url, profile.token.reveal())?;
        Ok(Participant { profile, client })
    }

    /// Reads the profile at `path`.
    pub fn load(path: &Path) -> Result<Self> {
        Self::new(Profile::load(path)?)
    }

    /// The space, as this participant's principal.
    pub fn space(&self) -> &Client {
        &self.client
    }

    /// The hub's blob store.
    pub fn blobs(&self) -> HttpBlobStore {
        HttpBlobStore::new(self.client.clone())
    }

    /// The key this participant signs with.
    pub fn key(&self) -> Result<KeyPair> {
        let who = &self.profile.principal;
        let path = self.profile.key.as_ref();
        let path =
            path.ok_or_else(|| Error::new(format!("the profile of {who} names no key file")))?;
        check_private(path)?;
        Ok(KeyPair::load(path)?)
    }

    /// The person behind the principal.
    pub fn person(&self) -> Result<&str> {
        let who = &self.profile.principal;
        let person = self.profile.person.as_deref();
        person.ok_or_else(|| Error::new(format!("the profile of {who} names no person")))
    }

    /// Asks the hub who this is and which space it serves, and fails if the profile says
    /// something else.
    pub async fn confirm(&self) -> Result<Info> {
        let info = self.client.info().await?;
        let profile = &self.profile;
        for (what, wanted, found) in [
            ("space", &profile.space_id, &info.space_id),
            ("principal", &profile.principal, &info.principal.name),
        ] {
            if wanted != found {
                return Err(Error::new(format!(
                    "the profile is for {what} {wanted:?}, but the hub at {} says {found:?}",
                    profile.url
                )));
            }
        }
        Ok(info)
    }

    /// Like [`Self::confirm`], but waits for a hub that is not there yet. `None` if
    /// cancelled.
    pub async fn wait_for_hub(&self, cancel: &CancellationToken) -> Result<Option<Info>> {
        let mut told = false;
        loop {
            match cancel.run_until_cancelled(self.confirm()).await {
                None => return Ok(None),
                Some(Err(e)) if e.is_unavailable() => {
                    if !std::mem::replace(&mut told, true) {
                        tracing::warn!("waiting for the hub at {}: {e}", self.profile.url);
                    }
                    let _ = cancel.run_until_cancelled(tokio::time::sleep(PAUSE)).await;
                }
                Some(result) => return result.map(Some),
            }
        }
    }

    /// A verifier for the newest trust policy in the space that the pinned root key signed
    /// for it; `None` if there is none.
    pub async fn verifier(&self) -> Result<Option<Verifier>> {
        Ok(self.look_for_verifier().await?.0.ok())
    }

    /// The verifier, or what to say if there is none, and the revision of the look.
    async fn look_for_verifier(&self) -> Result<(std::result::Result<Verifier, String>, u64)> {
        let template = TrustPolicy::template_in(&self.profile.space);
        let mut found = scan_kind(&self.client, &template, POLICIES).await?;
        found.items.sort_by_key(|p| p.version);
        let envelopes = found.items.iter().map(|p| &p.item.envelope);
        let Profile { root, space_id, .. } = &self.profile;
        let verifier = newest_verifier(root, space_id, envelopes).ok_or_else(|| {
            let last = found.items.last();
            let why = last.and_then(|p| {
                let why = Verifier::new(root.clone(), space_id, &p.item.envelope).err()?;
                Some(format!(". That of tuple {} does not count: {why}", p.id()))
            });
            format!(
                "the space has no trust policy signed for it by the root key the profile pins; \
                 the admin publishes it with mas apply{}",
                why.unwrap_or_default()
            )
        });
        Ok((verifier, found.rev))
    }

    /// Like [`Self::verifier`], and fails if there is none, or if the hub serves another
    /// space than the profile is for, whose statements would all be refused.
    pub async fn require_verifier(&self) -> Result<Verifier> {
        self.confirm().await?;
        self.look_for_verifier().await?.0.map_err(Error::new)
    }

    /// Waits for a trust policy signed by the pinned root key. `None` if cancelled.
    pub async fn wait_for_verifier(&self, cancel: &CancellationToken) -> Result<Option<Verifier>> {
        let (mut told, mut away) = (false, false);
        let look = async {
            loop {
                let (why, rev) = match self.look_for_verifier().await {
                    Ok((Ok(verifier), _)) => return Ok(verifier),
                    Ok((Err(why), rev)) => (why, rev),
                    Err(e) if e.is_unavailable() => {
                        if !std::mem::replace(&mut away, true) {
                            tracing::warn!("waiting for the hub at {}: {e}", self.profile.url);
                        }
                        tokio::time::sleep(PAUSE).await;
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                if !std::mem::replace(&mut told, true) {
                    tracing::warn!("waiting for a trust policy: {why}");
                }
                let template = TrustPolicy::template_in(&self.profile.space);
                match self.client.events(&template.into(), rev, 1, WAIT).await {
                    Ok(_) => {}
                    Err(SpaceError::Unavailable { .. }) => tokio::time::sleep(PAUSE).await,
                    Err(e) => return Err(e.into()),
                }
            }
        };
        cancel.run_until_cancelled(look).await.transpose()
    }
}

/// A verifier for the space `space_id` with the newest of the trust policies that `root`
/// signed for it. Give them in the order of their versions.
pub(crate) fn newest_verifier<'a>(
    root: &mas_trust::PublicKey,
    space_id: &str,
    envelopes: impl IntoIterator<Item = &'a mas_trust::DsseEnvelope>,
) -> Option<Verifier> {
    let mut current: Option<Verifier> = None;
    for envelope in envelopes {
        match current.as_mut() {
            // Fails for what the root did not sign and for older versions.
            Some(verifier) => drop(verifier.update(envelope)),
            None => current = Verifier::new(root.clone(), space_id, envelope).ok(),
        }
    }
    current
}
