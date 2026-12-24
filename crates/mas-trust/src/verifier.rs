use crate::digest::{canonical_json, Digest};
use crate::dsse::{pae, DsseEnvelope, DsseSignature, IN_TOTO_PAYLOAD_TYPE};
use crate::error::{SignatureRejection, TrustError};
use crate::keys::{KeyId, PublicKey};
use crate::policy::Policy;
use crate::statement::{
    decode, AnyPredicate, Audience, Facts, Needs, Predicate, RawStatement, Role, Subject,
    TrustPolicy, TrustedKey,
};
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;

/// When a statement was seen by the hub: the revision and creation time stamped on the
/// tuple that carried it.
///
/// Pass this whenever it is known: statements by a key that is revoked are refused without
/// a revision, and statements by a key that expires are refused without a time. What a
/// statement says about itself (`log.rev`, `finished_at`) is no substitute, since whoever
/// holds a leaked key chooses it freely; it only counts if it is later than this.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Observed {
    /// Revision of the commit that published the statement.
    pub rev: Option<u64>,
    /// Time of that commit.
    pub time: Option<DateTime<Utc>>,
}

impl Observed {
    /// Both facts known.
    pub fn at(rev: u64, time: DateTime<Utc>) -> Self {
        Observed {
            rev: Some(rev),
            time: Some(time),
        }
    }
}

/// An accepted signature, resolved through the trust policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signer {
    /// The key.
    pub key_id: KeyId,
    /// Its role.
    pub role: Role,
    /// The identity behind it.
    pub subject: String,
}

/// A statement whose signatures a [`Verifier`] has accepted. Cannot be built otherwise.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedStatement {
    digest: Digest,
    subject: Vec<Subject>,
    predicate: AnyPredicate,
    signers: Vec<Signer>,
}

impl VerifiedStatement {
    /// Digest of the signed payload.
    pub fn digest(&self) -> &Digest {
        &self.digest
    }
    /// What the statement is about.
    pub fn subject(&self) -> &[Subject] {
        &self.subject
    }
    /// The predicate, whatever its type.
    pub fn predicate(&self) -> &AnyPredicate {
        &self.predicate
    }
    /// The predicate, if it is a `P`.
    pub fn get<P: Predicate>(&self) -> Option<&P> {
        P::from_any(&self.predicate)
    }
    /// The accepted signers; at least one, each key once.
    pub fn signers(&self) -> &[Signer] {
        &self.signers
    }
}

/// Verifies envelopes offline, on behalf of one space, against a pinned root key and the
/// trust policy it signed.
#[derive(Debug, Clone)]
pub struct Verifier {
    root: PublicKey,
    space_id: String,
    trust: TrustPolicy,
    trust_digest: Digest,
    /// By key, the first revision at which a trust policy with it was published.
    listed: BTreeMap<KeyId, u64>,
    /// By key, the first revision at which its revocation was published.
    revoked: BTreeMap<KeyId, u64>,
}

impl Verifier {
    /// Accepts a trust policy if the pinned root signed it for the space `space_id`.
    /// Statements made for another space will be refused.
    pub fn new(
        root: PublicKey,
        space_id: &str,
        trust_policy: &DsseEnvelope,
    ) -> Result<Self, TrustError> {
        let (trust, trust_digest) = open_trust_policy(&root, space_id, trust_policy)?;
        Ok(Verifier {
            root,
            space_id: space_id.into(),
            trust,
            trust_digest,
            listed: BTreeMap::new(),
            revoked: BTreeMap::new(),
        })
    }

    /// Replaces the trust policy by a newer one for the same space. The version in force is
    /// accepted again unchanged; an older version, or a different document under the same
    /// version, is refused, so the hub cannot undo a revocation.
    ///
    /// Whether it is refused for that or not, the verifier learns from `observed` when the
    /// keys and revocations in it became known: see [`Verifier::known_since`] and
    /// [`Verifier::revoked_since`].
    pub fn update(
        &mut self,
        trust_policy: &DsseEnvelope,
        observed: Observed,
    ) -> Result<(), TrustError> {
        let (trust, digest) = open_trust_policy(&self.root, &self.space_id, trust_policy)?;
        if let Some(rev) = observed.rev {
            let listed = trust.keys.iter().map(|k| &k.key_id);
            let revoked = trust.revoked.iter().map(|r| &r.key_id);
            note(&mut self.listed, listed, rev);
            note(&mut self.revoked, revoked, rev);
        }
        if trust.version < self.trust.version
            || (trust.version == self.trust.version && digest != self.trust_digest)
        {
            return Err(TrustError::TrustPolicyRollback {
                current: self.trust.version,
                offered: trust.version,
            });
        }
        self.trust = trust;
        self.trust_digest = digest;
        Ok(())
    }

    /// The trust policy in force.
    pub fn trust_policy(&self) -> &TrustPolicy {
        &self.trust
    }

    /// The first revision at which a trust policy with this key was published, as far as
    /// [`Self::update`] was told; else 0.
    ///
    /// Before that, nobody can have acted by it. A signature shows by itself which key made
    /// it, but of what is not signed only the name of its author is known, and that passes to
    /// the next key.
    pub fn known_since(&self, key: &KeyId) -> u64 {
        self.listed.get(key).copied().unwrap_or(0)
    }

    /// The first revision at which a revocation of this key was published, as far as
    /// [`Self::update`] was told. It may have to be distrusted from an earlier one on.
    pub fn revoked_since(&self, key: &KeyId) -> Option<u64> {
        self.revoked.get(key).copied()
    }

    /// The same verifier as if no key had ever been revoked. Nothing it accepts may be
    /// trusted for that: it tells what somebody entitled to it has vouched for once from
    /// what nobody ever did.
    pub fn without_revocations(&self) -> Verifier {
        let mut before = self.clone();
        before.trust.revoked.clear();
        before
    }

    /// Turns an envelope into a [`VerifiedStatement`].
    ///
    /// Signatures that are not acceptable (unknown key, wrong role, and so on) are
    /// dropped, as DSSE prescribes for multi-signature envelopes; the call fails if none
    /// is left. Trust policies are not accepted here, only by [`Verifier::new`] and
    /// [`Verifier::update`].
    pub fn verify(
        &self,
        envelope: &DsseEnvelope,
        observed: Observed,
    ) -> Result<VerifiedStatement, TrustError> {
        let (payload, subject, facts) = open(envelope)?;
        if matches!(facts.any, AnyPredicate::TrustPolicy(_)) {
            return Err(TrustError::PredicateType(TrustPolicy::TYPE.into()));
        }
        let message = pae(&envelope.payload_type, &payload);

        let mut signers: Vec<Signer> = Vec::new();
        let mut rejected = Vec::new();
        for signature in &envelope.signatures {
            match self.accept(signature, &message, &facts.needs, observed) {
                Ok(key) if signers.iter().any(|s| s.key_id == key.key_id) => {}
                Ok(key) => signers.push(Signer {
                    key_id: key.key_id.clone(),
                    role: key.role,
                    subject: key.subject.clone(),
                }),
                Err(why) => rejected.push((signature.keyid.clone(), why)),
            }
        }
        if signers.is_empty() {
            return Err(TrustError::NoAcceptableSignature(rejected));
        }
        if let Some(domain) = facts.trust_domain {
            if domain != self.trust.trust_domain {
                return Err(TrustError::TrustDomain(domain));
            }
        }
        check_audience(facts.audience, &self.space_id)?;
        if let Some(claimed) = facts.identity {
            if !signers.iter().any(|s| s.subject == claimed) {
                return Err(TrustError::IdentityMismatch { claimed });
            }
        }
        Ok(VerifiedStatement {
            digest: Digest::of_bytes(&payload),
            subject,
            predicate: facts.any,
            signers,
        })
    }

    /// The version of the policy for `realm` that an owner of the realm has signed with this
    /// envelope, whether or not [`Self::verify`] accepts what else the policy says. `None`
    /// if it is no such policy, is one for another space, or no owner of the realm signed it.
    ///
    /// For telling a policy that is to be ignored from one that cannot be followed. The
    /// owner has replaced all older versions by the latter, so going back to one of them
    /// would apply rules that are no longer the owner's.
    pub fn policy_version(
        &self,
        envelope: &DsseEnvelope,
        realm: &str,
        observed: Observed,
    ) -> Option<u64> {
        if envelope.payload_type != IN_TOTO_PAYLOAD_TYPE {
            return None;
        }
        let payload = envelope.payload_bytes().ok()?;
        let statement: serde_json::Value = serde_json::from_slice(&payload).ok()?;
        let policy = &statement["predicate"];
        if statement["predicateType"] != Policy::TYPE || policy["realm"] != realm {
            return None;
        }
        // One that names no space at all may be meant for this one.
        let audience = policy["audience"]["space_id"].as_str();
        if audience.is_some_and(|space| space != self.space_id) {
            return None;
        }
        let version = policy["version"].as_u64()?;
        let needs = Needs {
            roles: &[Role::Owner],
            realm: Some(realm.to_owned()),
            ..Needs::default()
        };
        let message = pae(&envelope.payload_type, &payload);
        let mut signatures = envelope.signatures.iter();
        signatures
            .any(|s| self.accept(s, &message, &needs, observed).is_ok())
            .then_some(version)
    }

    fn accept(
        &self,
        signature: &DsseSignature,
        message: &[u8],
        needs: &Needs,
        observed: Observed,
    ) -> Result<&TrustedKey, SignatureRejection> {
        let key = self
            .trust
            .keys
            .iter()
            .find(|k| k.key_id == signature.keyid)
            .ok_or(SignatureRejection::UnknownKey)?;
        if !signature.verifies(&key.public, message) {
            return Err(SignatureRejection::BadSignature);
        }
        if !needs.roles.contains(&key.role) {
            return Err(SignatureRejection::RoleNotAllowed(key.role));
        }
        if let (Role::Owner | Role::MergeActor, Some(realm)) = (key.role, &needs.realm) {
            if !key.realms.contains(realm) {
                return Err(SignatureRejection::RealmNotAuthorized(realm.clone()));
            }
        }
        if let Some(not_after) = key.not_after {
            if needs.time.max(observed.time).is_some_and(|t| t > not_after) {
                return Err(SignatureRejection::Expired);
            }
            if observed.time.is_none() {
                return Err(SignatureRejection::TimeUnknown);
            }
        }
        let distrust_from = self
            .trust
            .revoked
            .iter()
            .filter(|r| r.key_id == key.key_id)
            .map(|r| r.distrust_from_rev)
            .min();
        if let Some(distrust_from_rev) = distrust_from {
            if let Some(rev) = needs
                .rev
                .max(observed.rev)
                .filter(|r| *r >= distrust_from_rev)
            {
                return Err(SignatureRejection::Revoked {
                    distrust_from_rev,
                    rev,
                });
            }
            if observed.rev.is_none() {
                return Err(SignatureRejection::RevisionUnknown);
            }
        }
        Ok(key)
    }
}

/// Lowers the revision noted for each of the keys to `rev`.
fn note<'a>(known: &mut BTreeMap<KeyId, u64>, keys: impl Iterator<Item = &'a KeyId>, rev: u64) {
    for key in keys {
        let first = known.entry(key.clone()).or_insert(rev);
        *first = rev.min(*first);
    }
}

/// Decodes an envelope's statement. Nothing about it is trusted yet.
fn open(envelope: &DsseEnvelope) -> Result<(Vec<u8>, Vec<Subject>, Facts), TrustError> {
    if envelope.payload_type != IN_TOTO_PAYLOAD_TYPE {
        return Err(TrustError::PayloadType(envelope.payload_type.clone()));
    }
    let payload = envelope.payload_bytes()?;
    // Requiring the canonical form rules out duplicate members and gives a statement
    // exactly one digest.
    let value: serde_json::Value = serde_json::from_slice(&payload)?;
    if canonical_json(&value)? != payload {
        return Err(TrustError::NonCanonicalPayload);
    }
    let raw: RawStatement = serde_json::from_value(value)?;
    let (subject, facts) = decode(raw)?;
    Ok((payload, subject, facts))
}

/// Refuses what was made for another space. To be asked once the signature is known to be
/// good, so that nobody else can bring this reason about.
fn check_audience(audience: Option<Audience>, space_id: &str) -> Result<(), TrustError> {
    match audience {
        Some(audience) if audience.space_id != space_id => Err(TrustError::Audience {
            actual: audience.space_id,
            expected: space_id.into(),
        }),
        _ => Ok(()),
    }
}

fn open_trust_policy(
    root: &PublicKey,
    space_id: &str,
    envelope: &DsseEnvelope,
) -> Result<(TrustPolicy, Digest), TrustError> {
    if !envelope.is_signed_by(root) {
        return Err(TrustError::NotSignedByRoot);
    }
    let (payload, _, facts) = open(envelope)?;
    check_audience(facts.audience, space_id)?;
    match facts.any {
        AnyPredicate::TrustPolicy(policy) => Ok((*policy, Digest::of_bytes(payload))),
        other => Err(TrustError::PredicateType(other.predicate_type().into())),
    }
}
