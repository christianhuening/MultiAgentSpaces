use std::path::Path;
use std::time::Duration;

use mas_client::{Client, Info};
use mas_core::{Space, SpaceError};
use mas_trust::{KeyPair, Verifier};
use mas_vocab::kinds::{MergeRecord, Policy, TrustPolicy};
use mas_vocab::{scan_kind, scan_pages, Kind, Typed};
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

    /// A verifier for the newest trust policy in the space that the pinned root key signed;
    /// `None` if there is none.
    pub async fn verifier(&self) -> Result<Option<Verifier>> {
        Ok(self.look_for_verifier().await?.0)
    }

    async fn look_for_verifier(&self) -> Result<(Option<Verifier>, u64)> {
        let template = TrustPolicy::template_in(&self.profile.space);
        let mut found = scan_kind(&self.client, &template, POLICIES).await?;
        found.items.sort_by_key(|p| p.version);
        let envelopes = found.items.iter().map(|p| &p.item.envelope);
        let Profile { root, space_id, .. } = &self.profile;
        Ok((newest_verifier(root, space_id, envelopes), found.rev))
    }

    /// Like [`Self::verifier`], and fails if there is none, or if the hub serves another
    /// space than the profile is for, whose statements would all be refused.
    pub async fn require_verifier(&self) -> Result<Verifier> {
        self.confirm().await?;
        self.verifier().await?.ok_or_else(|| {
            Error::new("the space has no trust policy signed by the root key the profile pins")
        })
    }

    /// Looks for policies from when statements did not name the space they are for. They do
    /// not count any more.
    ///
    /// Fails if the space has no others and something was merged under them. All that work
    /// would be done and paid for a second time, and still not come to an end. Otherwise it is
    /// only that some owner uses an earlier version of mas; returns what to tell about each.
    pub async fn check_policies(&self, verifier: &Verifier) -> Result<Vec<String>> {
        let space = &self.profile.space;
        let template = Policy::template_in(space);
        let all = scan_pages(&self.client, &template, POLICIES).await?.items;
        let is_old = |p: &Typed<Policy>| {
            verifier.is_policy_without_audience(&p.item.envelope, &p.realm, p.observed())
        };
        let old: Vec<_> = all.iter().filter(|p| is_old(p)).collect();
        let Some(one) = old.first() else {
            return Ok(Vec::new());
        };
        // Whoever signed one that counts has gone on with this version, even if the key was
        // revoked since.
        let before = verifier.without_revocations();
        if !all.iter().any(|p| p.verify(&before).is_ok()) {
            let merged = MergeRecord::template_in(space).into();
            if self.client.rd(&merged, Duration::ZERO).await?.is_some() {
                return Err(Error::new(format!(
                    "this space was begun with an earlier version of mas, whose signatures do \
                     not name the space they are for (the policy of {}, tuple {}, for one). They \
                     do not count any more, so the space cannot be continued: make a new one with \
                     mas init",
                    one.realm,
                    one.id()
                )));
            }
        }
        let version =
            |p: &Typed<Policy>| verifier.policy_version(&p.item.envelope, &p.realm, p.observed());
        let in_place_of = |new: &Typed<Policy>, old: &Typed<Policy>| {
            let (new_version, old_version) = (version(new), version(old));
            new.realm == old.realm
                && (new_version > old_version || (new_version == old_version && !is_old(new)))
        };
        let last = old
            .into_iter()
            .filter(|old| !all.iter().any(|new| in_place_of(new, old)));
        Ok(last
            .map(|p| {
                format!(
                    "version {} of the policy of {realm} was signed with an earlier version of \
                     mas, whose signatures do not name the space they are for (tuple {} of {}). \
                     It does not count, but it has replaced the one before, so nothing is merged \
                     into {realm} until its owner has installed this version of mas and run mas \
                     apply again",
                    version(p).unwrap_or(p.version),
                    p.id(),
                    p.envelope.author,
                    realm = p.realm,
                )
            })
            .collect())
    }

    /// Waits for a trust policy signed by the pinned root key. `None` if cancelled.
    pub async fn wait_for_verifier(&self, cancel: &CancellationToken) -> Result<Option<Verifier>> {
        let (mut told, mut away) = (false, false);
        let look = async {
            loop {
                let rev = match self.look_for_verifier().await {
                    Ok((Some(verifier), _)) => return Ok(verifier),
                    Ok((None, rev)) => rev,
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
                    tracing::warn!(
                        "waiting for a trust policy signed by the root key the profile pins"
                    );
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
/// signed. Give them in the order of their versions.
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
