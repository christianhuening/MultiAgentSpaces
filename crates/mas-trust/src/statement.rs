use crate::digest::{canonical_json, Digest};
use crate::dsse::{DsseEnvelope, IN_TOTO_PAYLOAD_TYPE};
use crate::error::TrustError;
use crate::keys::{KeyId, KeyPair, PublicKey};
use crate::policy::Policy;
use chrono::{DateTime, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// `_type` of an in-toto Statement v1.
pub const STATEMENT_TYPE: &str = "https://in-toto.io/Statement/v1";

/// One in-toto subject: a name and its digest set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subject {
    /// What the digest identifies.
    pub name: String,
    /// Algorithm name to lowercase hex digest.
    pub digest: BTreeMap<String, String>,
}

impl Subject {
    /// `{name: "git+<realm>", digest: {gitCommit: <commit>}}`.
    pub fn commit(realm: &str, commit: &str) -> Self {
        Subject {
            name: format!("git+{realm}"),
            digest: BTreeMap::from([("gitCommit".into(), commit.into())]),
        }
    }

    /// `{name, digest: {sha256: <hex>}}`.
    pub fn blob(name: impl Into<String>, digest: &Digest) -> Self {
        Subject {
            name: name.into(),
            digest: BTreeMap::from([("sha256".into(), digest.hex().into())]),
        }
    }

    /// Realm and commit, if this is a [`Subject::commit`].
    pub fn as_commit(&self) -> Option<(&str, &str)> {
        let realm = self.name.strip_prefix("git+")?;
        let commit = self.digest.get("gitCommit")?;
        (self.digest.len() == 1).then_some((realm, commit))
    }
}

/// An in-toto Statement v1 with a typed predicate.
#[derive(Debug, Clone, PartialEq)]
pub struct Statement<P> {
    /// What the statement is about.
    pub subject: Vec<Subject>,
    /// The claim made about it.
    pub predicate: P,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawStatement {
    #[serde(rename = "_type")]
    pub type_: String,
    pub subject: Vec<Subject>,
    #[serde(rename = "predicateType")]
    pub predicate_type: String,
    pub predicate: Value,
}

impl<P: Predicate> Statement<P> {
    /// Builds the statement for a predicate that determines its own subject, which is
    /// every type except [`TestExecution`] (see [`Statement::test_execution`]).
    pub fn new(predicate: P) -> Result<Self, TrustError> {
        let subject = predicate
            .derived_subject()?
            .ok_or(TrustError::SubjectMismatch)?;
        Ok(Statement { subject, predicate })
    }

    /// The canonical JSON payload that gets signed.
    pub fn payload(&self) -> Result<Vec<u8>, TrustError> {
        canonical_json(&RawStatement {
            type_: STATEMENT_TYPE.into(),
            subject: self.subject.clone(),
            predicate_type: P::TYPE.into(),
            predicate: serde_json::to_value(&self.predicate)?,
        })
    }

    /// The statement's identity: the digest of [`Statement::payload`].
    pub fn digest(&self) -> Result<Digest, TrustError> {
        Ok(Digest::of_bytes(self.payload()?))
    }
}

impl Statement<TestExecution> {
    /// Builds a test-execution statement about `commit` of `realm`.
    pub fn test_execution(realm: &str, commit: &str, predicate: TestExecution) -> Self {
        Statement {
            subject: vec![Subject::commit(realm, commit)],
            predicate,
        }
    }
}

/// Validates a statement and signs it with one key. Use
/// [`DsseEnvelope::add_signature`] for further signers.
pub fn sign_statement<P: Predicate>(
    statement: &Statement<P>,
    key: &KeyPair,
) -> Result<DsseEnvelope, TrustError> {
    check(statement)?;
    let mut envelope = DsseEnvelope::unsigned(IN_TOTO_PAYLOAD_TYPE, &statement.payload()?);
    envelope.add_signature(key)?;
    Ok(envelope)
}

/// Checks applied on signing and again on verification: the predicate's own rules, that a
/// space is named if the type asks for one, and that the subject is the one the predicate
/// implies.
fn check<P: Predicate>(statement: &Statement<P>) -> Result<(), TrustError> {
    statement.predicate.validate()?;
    if let Some(audience) = statement.predicate.audience() {
        if audience.space_id.trim().is_empty() {
            return Err(invalid("audience", "space_id is empty"));
        }
    }
    let subject_ok = match statement.predicate.derived_subject()? {
        Some(expected) => statement.subject == expected,
        None => match statement.subject.as_slice() {
            [one] => one
                .as_commit()
                .is_some_and(|(realm, commit)| !realm.is_empty() && !commit.is_empty()),
            _ => false,
        },
    };
    if subject_ok {
        Ok(())
    } else {
        Err(TrustError::SubjectMismatch)
    }
}

/// Role a key plays in the trust policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    /// Trusted test runner.
    Runner,
    /// Owner of one or more realms.
    Owner,
    /// Deterministic merge actor of one or more realms.
    MergeActor,
    /// A person's coding agent. Its signature claims authorship, never evidence.
    Agent,
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Role::Runner => "runner",
            Role::Owner => "owner",
            Role::MergeActor => "merge-actor",
            Role::Agent => "agent",
        })
    }
}

/// A predicate type of section 4.2, with the rules that decide who may sign it.
pub trait Predicate: Serialize + DeserializeOwned + Clone {
    /// The `predicateType` URI.
    const TYPE: &'static str;

    /// Roles whose signature on this particular statement counts.
    /// Empty for the trust policy, which only the root key signs.
    fn signer_roles(&self) -> &'static [Role];

    /// The subject the predicate implies; `None` if it is free-standing information.
    fn derived_subject(&self) -> Result<Option<Vec<Subject>>, TrustError>;

    /// Rules on the content that the type system does not express.
    fn validate(&self) -> Result<(), TrustError> {
        Ok(())
    }

    /// Realm an owner or merge-actor key must have authority over to sign this.
    fn realm(&self) -> Option<&str> {
        None
    }

    /// Identity the statement claims, which one of its signers must hold.
    fn claimed_identity(&self) -> Option<&str> {
        None
    }

    /// Trust domain the statement names, if any.
    fn trust_domain(&self) -> Option<&str> {
        None
    }

    /// The only space the statement holds in; `None` if it holds wherever its signer is
    /// trusted.
    fn audience(&self) -> Option<&Audience> {
        None
    }

    /// Hub revision the statement itself records, if any. The signer chooses it, so the
    /// verifier only lets it count against the statement. Likewise [`Self::stated_time`].
    fn stated_rev(&self) -> Option<u64> {
        None
    }

    /// Time the statement itself records, if any.
    fn stated_time(&self) -> Option<DateTime<Utc>> {
        None
    }

    /// Borrows this type out of an [`AnyPredicate`].
    fn from_any(any: &AnyPredicate) -> Option<&Self>;
}

/// What a statement asks of the keys that sign it.
#[derive(Default)]
pub(crate) struct Needs {
    pub roles: &'static [Role],
    pub realm: Option<String>,
    pub rev: Option<u64>,
    pub time: Option<DateTime<Utc>>,
}

macro_rules! any_predicate {
    ($($name:ident),*) => {
        /// The predicate of a verified statement.
        #[derive(Debug, Clone, PartialEq)]
        #[allow(missing_docs)]
        pub enum AnyPredicate { $($name(Box<$name>)),* }

        /// The facts about a statement the verifier needs, independent of its type.
        pub(crate) struct Facts {
            pub any: AnyPredicate,
            pub needs: Needs,
            pub identity: Option<String>,
            pub trust_domain: Option<String>,
            pub audience: Option<Audience>,
        }

        /// Decodes and checks a raw statement by its predicate type.
        pub(crate) fn decode(raw: RawStatement) -> Result<(Vec<Subject>, Facts), TrustError> {
            if raw.type_ != STATEMENT_TYPE {
                return Err(TrustError::StatementType(raw.type_));
            }
            $(if raw.predicate_type == $name::TYPE {
                let predicate: $name = serde_json::from_value(raw.predicate)?;
                let st = Statement { subject: raw.subject, predicate };
                check(&st)?;
                let p = st.predicate;
                return Ok((st.subject, Facts {
                    needs: Needs {
                        roles: p.signer_roles(),
                        realm: p.realm().map(str::to_owned),
                        rev: p.stated_rev(),
                        time: p.stated_time(),
                    },
                    identity: p.claimed_identity().map(str::to_owned),
                    trust_domain: p.trust_domain().map(str::to_owned),
                    audience: p.audience().cloned(),
                    any: AnyPredicate::$name(Box::new(p)),
                }));
            })*
            Err(TrustError::PredicateType(raw.predicate_type))
        }

        impl AnyPredicate {
            /// The `predicateType` URI.
            pub fn predicate_type(&self) -> &'static str {
                match self { $(AnyPredicate::$name(_) => $name::TYPE),* }
            }
        }
    };
}

any_predicate!(
    TrustPolicy,
    KitManifest,
    Policy,
    Delegation,
    Patch,
    TestExecution,
    Verdict,
    MergeRecord
);

macro_rules! audience {
    () => {
        fn audience(&self) -> Option<&Audience> {
            Some(&self.audience)
        }
    };
}

macro_rules! from_any {
    ($name:ident) => {
        fn from_any(any: &AnyPredicate) -> Option<&Self> {
            match any {
                AnyPredicate::$name(p) => Some(p),
                _ => None,
            }
        }
    };
}

fn invalid(what: &'static str, why: impl Into<String>) -> TrustError {
    TrustError::Invalid {
        what,
        why: why.into(),
    }
}

// --- trust policy ------------------------------------------------------------------

/// Root-signed list of the keys a development system trusts, and for what.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustPolicy {
    /// The space the keys are trusted in. Revisions in `revoked` are those of its log.
    pub audience: Audience,
    /// Increases with every change; a verifier never goes back.
    pub version: u64,
    /// Name of the development system.
    pub trust_domain: String,
    /// Trusted keys. A key id appears once, so a key has exactly one role.
    pub keys: Vec<TrustedKey>,
    /// Keys no longer trusted from some revision on. Each must still be listed in `keys`;
    /// a key that is not listed is not trusted at any revision.
    #[serde(default)]
    pub revoked: Vec<Revocation>,
}

/// One entry of [`TrustPolicy::keys`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustedKey {
    /// Must be the id of `public`.
    pub key_id: KeyId,
    /// The public key.
    pub public: PublicKey,
    /// What the key may sign.
    pub role: Role,
    /// Identity behind the key: the person for `owner` and `agent`, the runner or merge
    /// actor identity otherwise.
    pub subject: String,
    /// Realms an `owner` or `merge-actor` key speaks for. Mandatory for these two
    /// roles, without which any owner could sign any realm's policy; not allowed for
    /// the others.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub realms: Vec<String>,
    /// Last instant at which statements by this key are accepted; `null` for no expiry.
    pub not_after: Option<DateTime<Utc>>,
}

impl TrustedKey {
    /// An entry without expiry.
    pub fn new(public: PublicKey, role: Role, subject: &str, realms: &[&str]) -> Self {
        TrustedKey {
            key_id: public.key_id(),
            public,
            role,
            subject: subject.into(),
            realms: realms.iter().map(|r| r.to_string()).collect(),
            not_after: None,
        }
    }
}

/// Withdraws trust from a key for everything from a log revision on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Revocation {
    /// The revoked key.
    pub key_id: KeyId,
    /// First revision at which its statements are refused.
    pub distrust_from_rev: u64,
}

impl Predicate for TrustPolicy {
    const TYPE: &'static str = "urn:mas:trust-policy:v0.1";
    fn signer_roles(&self) -> &'static [Role] {
        &[]
    }
    fn derived_subject(&self) -> Result<Option<Vec<Subject>>, TrustError> {
        let name = format!("trust-policy:{}", self.trust_domain);
        Ok(Some(vec![Subject::blob(name, &Digest::of_json(self)?)]))
    }
    fn validate(&self) -> Result<(), TrustError> {
        let mut seen = BTreeSet::new();
        for key in &self.keys {
            let bad = |why: &str| Err(invalid("trust policy", format!("{}: {why}", key.key_id)));
            if key.key_id != key.public.key_id() {
                return bad("key id does not match the public key");
            }
            if !seen.insert(&key.key_id) {
                return bad("key is listed twice");
            }
            if key.subject.is_empty() {
                return bad("subject is empty");
            }
            let per_realm = matches!(key.role, Role::Owner | Role::MergeActor);
            if per_realm && key.realms.is_empty() {
                return bad("owner and merge-actor keys must name their realms");
            }
            if !per_realm && !key.realms.is_empty() {
                return bad("realms apply only to owner and merge-actor keys");
            }
        }
        // A mistyped id would leave the key it was meant for trusted.
        if let Some(r) = self.revoked.iter().find(|r| !seen.contains(&r.key_id)) {
            let why = format!("{}: revoked key is not listed in keys", r.key_id);
            return Err(invalid("trust policy", why));
        }
        Ok(())
    }
    audience!();
    from_any!(TrustPolicy);
}

// --- kit manifest ------------------------------------------------------------------

/// Who wrote a test kit, relative to the patch it judges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OracleClass {
    /// The contract owner.
    Provider,
    /// The realm itself, before the patch: its tests at the base commit.
    PreExisting,
    /// A third person.
    Independent,
    /// The patch's own author.
    #[serde(rename = "self")]
    SelfAuthored,
}

/// Describes a set of tests. The kit's author is the signer's subject.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KitManifest {
    /// Human-readable name.
    pub name: String,
    /// What the kit is for.
    pub role: String,
    /// Oracle class. `pre-existing` is accepted only from a runner, `provider` only from
    /// an owner of `realm`.
    pub oracle: OracleClass,
    /// The contract owner's realm: mandatory for a `provider` kit, whose signer must
    /// have authority over it, and not allowed for other classes, where nothing would
    /// check it. A test-execution statement repeats only the class, so whoever requests
    /// or runs a `provider` kit must compare this with the realm that owns the contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realm: Option<String>,
    /// Test framework, which selects the runner's adapter.
    pub framework: String,
    /// Directory the tests live in, relative to the repository root.
    pub test_dir: String,
    /// Digest of the test tree.
    pub tree_digest: Digest,
    /// Ids of the tests the kit contains.
    pub declared_tests: Vec<String>,
    /// Network access the tests need, e.g. `none`.
    pub network: String,
}

impl Predicate for KitManifest {
    const TYPE: &'static str = "urn:mas:kit-manifest:v0.1";
    fn signer_roles(&self) -> &'static [Role] {
        match self.oracle {
            OracleClass::PreExisting => &[Role::Runner],
            OracleClass::Provider => &[Role::Owner],
            OracleClass::Independent | OracleClass::SelfAuthored => &[Role::Agent, Role::Owner],
        }
    }
    fn derived_subject(&self) -> Result<Option<Vec<Subject>>, TrustError> {
        let name = format!("kit:{}", self.name);
        Ok(Some(vec![Subject::blob(name, &self.tree_digest)]))
    }
    fn validate(&self) -> Result<(), TrustError> {
        let named = self.realm.as_deref().is_some_and(|r| !r.is_empty());
        match self.oracle {
            OracleClass::Provider if !named => Err(invalid(
                "kit manifest",
                "a provider kit must name its realm",
            )),
            OracleClass::Provider => Ok(()),
            _ if self.realm.is_some() => Err(invalid(
                "kit manifest",
                "realm applies only to provider kits",
            )),
            _ => Ok(()),
        }
    }
    fn realm(&self) -> Option<&str> {
        self.realm.as_deref()
    }
    from_any!(KitManifest);
}

// --- realm policy, delegation, patch --------------------------------------------------

impl Predicate for Policy {
    const TYPE: &'static str = "urn:mas:policy:v0.1";
    fn signer_roles(&self) -> &'static [Role] {
        &[Role::Owner]
    }
    fn derived_subject(&self) -> Result<Option<Vec<Subject>>, TrustError> {
        let name = format!("policy:{}", self.realm);
        Ok(Some(vec![Subject::blob(name, &self.digest()?)]))
    }
    fn validate(&self) -> Result<(), TrustError> {
        Policy::validate(self)
    }
    fn realm(&self) -> Option<&str> {
        Some(&self.realm)
    }
    audience!();
    from_any!(Policy);
}

/// Lets a person outside `patch_from` offer patches to a realm, within limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delegation {
    /// The space it holds in.
    pub audience: Audience,
    /// Realm whose owner delegates.
    pub realm: String,
    /// Person who may offer patches.
    pub grantee: String,
    /// Only for work on this contract.
    pub contract: String,
    /// Globs; every path a patch touches must match one. Empty allows nothing.
    pub paths: Vec<String>,
    /// First instant at which the delegation no longer holds.
    pub expires_at: DateTime<Utc>,
}

impl Predicate for Delegation {
    const TYPE: &'static str = "urn:mas:delegation:v0.1";
    fn signer_roles(&self) -> &'static [Role] {
        &[Role::Owner]
    }
    fn derived_subject(&self) -> Result<Option<Vec<Subject>>, TrustError> {
        let name = format!(
            "delegation:{}/{}/{}",
            self.realm, self.grantee, self.contract
        );
        Ok(Some(vec![Subject::blob(name, &Digest::of_json(self)?)]))
    }
    fn validate(&self) -> Result<(), TrustError> {
        crate::admission::glob_set(&self.paths, false).map(|_| ())
    }
    fn realm(&self) -> Option<&str> {
        Some(&self.realm)
    }
    audience!();
    from_any!(Delegation);
}

/// Authorship claim over a diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Patch {
    /// Realm the patch is for.
    pub realm: String,
    /// Commit the diff applies to.
    pub base: String,
    /// Digest of the diff.
    pub diff: Digest,
    /// Task the patch answers.
    pub task: String,
    /// Person whose agent wrote it; must be the subject of the signing key.
    pub author: String,
}

impl Predicate for Patch {
    const TYPE: &'static str = "urn:mas:patch:v0.1";
    fn signer_roles(&self) -> &'static [Role] {
        &[Role::Agent]
    }
    fn derived_subject(&self) -> Result<Option<Vec<Subject>>, TrustError> {
        let name = format!("diff:{}", self.realm);
        Ok(Some(vec![Subject::blob(name, &self.diff)]))
    }
    fn claimed_identity(&self) -> Option<&str> {
        Some(&self.author)
    }
    from_any!(Patch);
}

// --- test execution ------------------------------------------------------------------

/// Outcome of a test execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum TestResult {
    /// Every run passed.
    Passed,
    /// At least one test failed.
    Failed,
}

impl fmt::Display for TestResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TestResult::Passed => "PASSED",
            TestResult::Failed => "FAILED",
        })
    }
}

/// Which question a test execution answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    /// Do the tests fail on the base against the new contract?
    Control,
    /// Do they pass on the candidate against the new contract?
    Green,
    /// Do they still pass on the candidate against the old behaviour?
    Regression,
    /// Does a merged consumer pass against the provider's candidate?
    ProviderVerify,
}

/// State of the provider fixture's old behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnOff {
    /// Still served.
    On,
    /// Switched off.
    Off,
}

/// What kind of work a task asks for: a step of a contract change, or, for the ticket roles,
/// work on a job of a ticket (section 14).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskRole {
    /// Provider serves old and new.
    Expand,
    /// Consumer moves to the new shape.
    Adapt,
    /// Provider removes the old shape.
    Contract,
    /// Write tests that fail, as what they ask for is not there yet.
    Test,
    /// Make these tests pass.
    Code,
    /// Find something out. There is no patch, so no policy is asked about it.
    Answer,
}

impl TaskRole {
    /// All of them.
    pub const ALL: [TaskRole; 6] = [
        TaskRole::Expand,
        TaskRole::Adapt,
        TaskRole::Contract,
        TaskRole::Test,
        TaskRole::Code,
        TaskRole::Answer,
    ];

    /// Whether the work belongs to a ticket and not to a contract change. In its lineage the
    /// ticket then stands for the contract and the job for the target, and it has neither an
    /// obligation nor a provider to run against.
    pub fn is_for_ticket(self) -> bool {
        match self {
            TaskRole::Test | TaskRole::Code | TaskRole::Answer => true,
            TaskRole::Expand | TaskRole::Adapt | TaskRole::Contract => false,
        }
    }

    /// Whether the tests that a patch of this role is judged by come with it. Those of a
    /// contract change were there before the patch.
    pub(crate) fn brings_tests(self) -> bool {
        matches!(self, TaskRole::Test | TaskRole::Code)
    }
}

/// The runner's signed account of one test execution (section 4.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestExecution {
    /// What was observed.
    pub result: TestResult,
    /// The space the evidence is for.
    pub audience: Audience,
    /// Who ran it; `identity` must be the subject of a signing key.
    pub runner: RunnerIdentity,
    /// Which question was asked.
    pub phase: Phase,
    /// The kit that was run.
    pub kit: KitRef,
    /// The tests actually executed.
    pub tests: TestsRef,
    /// The provider the tests ran against, if any.
    pub fixture: Option<FixtureRun>,
    /// Contract and the version aimed at.
    pub lineage: Lineage,
    /// Obligation this run was made for, if any.
    pub discharges: Option<Discharges>,
    /// Base commit of the subject.
    pub base: BaseRef,
    /// Repetitions.
    pub runs: RunCounts,
    /// How many tests really ran.
    pub non_vacuity: NonVacuityCounts,
    /// Ids of tests that passed in every run.
    pub passed_tests: Vec<String>,
    /// Ids of tests that failed in some run.
    pub failed_tests: Vec<String>,
    /// Realm policy in force when the run was requested, if known.
    pub policy: Option<PolicyRef>,
    /// Hub log position.
    pub log: LogRef,
    /// Start of the first run.
    pub started_at: DateTime<Utc>,
    /// End of the last run.
    pub finished_at: DateTime<Utc>,
}

impl TestExecution {
    /// Begins the ids of pseudo-tests: what a runner has to say about a run beside the results
    /// of the tests.
    pub const PSEUDO: &'static str = "mas-runner:";
    /// The failed pseudo-test in [`Self::failed_tests`] that stands for a run killed at the
    /// runner's time limit.
    pub const TIMED_OUT: &'static str = "mas-runner:timeout";
    /// The same for a run whose process ended before it had reported on its tests.
    pub const EXITED: &'static str = "mas-runner:exited";
    /// Put before the id of a test that such a run did not get to the end of. The test has
    /// not failed, but not passed in every run either.
    pub const INTERRUPTED: &'static str = "mas-runner:interrupted:";
    /// The failed pseudo-test in a `control` run of a realm that does not even compile with the
    /// provider's old behaviour. Like the others it is passed by no `green` run, so that such a
    /// run is no proof that there was something to adapt.
    pub const BROKEN: &'static str = "mas-runner:broken-without-change";
    /// A passed or failed pseudo-test that such a run can have besides: whether the subject
    /// builds with the versions its own files name, without the provider's checkout. It is
    /// missing if that is not known.
    pub const BUILDS_ALONE: &'static str = "mas-runner:builds-with-its-own-versions";
    /// The failed pseudo-test of a run without the provider's old behaviour in which only the
    /// tests do not compile, and what the compiler misses is something of the provider's that
    /// they name themselves. It says why other tests failed and is no test of its own.
    pub const TESTS_USE_WHAT_IS_GONE: &'static str = "mas-runner:tests-use-what-is-gone";

    /// Whether the subject was broken before anything was changed, see [`Self::BROKEN`]. That
    /// says nothing about the change, and running the tests again does not help.
    pub fn was_broken(&self) -> bool {
        self.failed_tests.iter().any(|t| t == Self::BROKEN)
    }

    /// Whether a test has failed, and not only a pseudo-test. A run without that says nothing
    /// about what the tests ask for.
    pub fn has_failed_test(&self) -> bool {
        let is_test = |t: &String| !t.starts_with(Self::PSEUDO);
        self.failed_tests.iter().any(is_test)
    }

    /// Whether a run ended before its tests did. That may be the fault of the code tested, or
    /// of the machine; by itself it shows neither that the tests fail nor that they pass.
    pub fn was_cut_short(&self) -> bool {
        self.failed_tests
            .iter()
            .any(|t| [Self::TIMED_OUT, Self::EXITED].contains(&t.as_str()))
    }

    /// Whether it leaves open if the tests do what is `expected` of them, so that they have to
    /// be run again. A test that failed has failed, whatever cut a run short; but where tests
    /// are to fail, it takes all runs to tell which.
    pub fn leaves_open(&self, expected: TestResult) -> bool {
        let failed = |t: &String| {
            ![Self::TIMED_OUT, Self::EXITED].contains(&t.as_str())
                && !t.starts_with(Self::INTERRUPTED)
        };
        self.was_cut_short()
            && !self.was_broken()
            && (expected == TestResult::Failed || !self.failed_tests.iter().any(failed))
    }
}

/// The space a statement is made for. Two spaces can share a root key and the keys it
/// vouches for; without this, what is signed for one would hold in the other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Audience {
    /// Identifier of the space.
    pub space_id: String,
}

impl Audience {
    /// The space with this identifier.
    pub fn new(space_id: impl Into<String>) -> Self {
        Audience {
            space_id: space_id.into(),
        }
    }
}

/// The runner that signs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunnerIdentity {
    /// Subject of the runner's key.
    pub identity: String,
    /// Trust domain of the runner's trust policy.
    pub trust_domain: String,
}

/// Reference to the kit that was executed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KitRef {
    /// Digest of the signed kit manifest.
    pub manifest_digest: Digest,
    /// The kit's role.
    pub role: String,
    /// The kit's oracle class.
    pub oracle: OracleClass,
    /// Who wrote it (person, or runner identity for `pre-existing`).
    pub author: String,
}

/// The tests as executed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestsRef {
    /// Digest of the test tree.
    pub tree_digest: Digest,
    /// Commit the tests of a `pre-existing` kit were taken from: the base commit; in
    /// `provider-verify` the consumer's merged commit, i.e. the subject itself; and in
    /// `control` and `green` runs for a ticket the candidate, which has the new tests. Mandatory
    /// for this class and not allowed for the others, whose tests come from a published
    /// archive that `tree_digest` identifies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_commit: Option<String>,
}

/// A commit of a provider realm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureRef {
    /// Provider realm.
    pub realm: String,
    /// Provider commit.
    pub commit: String,
}

/// The provider fixture a run used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureRun {
    /// Provider realm.
    pub realm: String,
    /// Provider commit.
    pub commit: String,
    /// Whether the old behaviour was available.
    pub old_path: OnOff,
}

/// Contract and target version. For work on a ticket, `contract` is the id of the ticket and
/// `target` the job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lineage {
    /// Contract name.
    pub contract: String,
    /// Version digest the change leads to.
    pub target: String,
}

/// Obligation a run is meant to discharge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Discharges {
    /// Obligation identifier.
    pub obligation: String,
    /// Which attempt at it.
    pub attempt: u32,
}

/// Base commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaseRef {
    /// Commit id.
    pub commit: String,
}

/// Number of repetitions and how many of them passed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunCounts {
    /// Repetitions.
    pub n: u32,
    /// Repetitions in which every test passed.
    pub passed: u32,
}

/// Counts showing that tests really ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NonVacuityCounts {
    /// Tests the run was to execute: those the kit declares, and what the runner checks beside
    /// them. A `green` run may have such a check and its `control` not.
    pub declared: u32,
    /// Tests executed: as many as `passed_tests` and `failed_tests` list together.
    pub executed: u32,
    /// Tests skipped.
    pub skipped: u32,
}

/// Reference to a realm policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyRef {
    /// [`Policy::digest`].
    pub digest: Digest,
}

/// Position in the hub log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogRef {
    /// Revision observed.
    pub rev: u64,
}

impl Predicate for TestExecution {
    const TYPE: &'static str = "urn:mas:test-execution:v0.1";
    fn signer_roles(&self) -> &'static [Role] {
        &[Role::Runner]
    }
    fn derived_subject(&self) -> Result<Option<Vec<Subject>>, TrustError> {
        Ok(None)
    }
    /// Refuses blanks where a runner could not determine a fact, because an unknown author
    /// or commit must not pass for one that is known to differ.
    fn validate(&self) -> Result<(), TrustError> {
        let fixture = self.fixture.as_ref();
        let facts = [
            ("runner.identity", Some(&self.runner.identity)),
            ("kit.author", Some(&self.kit.author)),
            ("tests.source_commit", self.tests.source_commit.as_ref()),
            ("fixture.realm", fixture.map(|f| &f.realm)),
            ("fixture.commit", fixture.map(|f| &f.commit)),
            (
                "discharges.obligation",
                self.discharges.as_ref().map(|d| &d.obligation),
            ),
            ("base.commit", Some(&self.base.commit)),
        ];
        if let Some((name, _)) = facts
            .iter()
            .find(|(_, value)| value.is_some_and(|v| v.trim().is_empty()))
        {
            return Err(invalid("test execution", format!("{name} is empty")));
        }
        match (self.kit.oracle, &self.tests.source_commit) {
            (OracleClass::PreExisting, None) => Err(invalid(
                "test execution",
                "tests.source_commit is missing for a pre-existing kit",
            )),
            (OracleClass::PreExisting, Some(_)) | (_, None) => Ok(()),
            (_, Some(_)) => Err(invalid(
                "test execution",
                "tests.source_commit applies only to pre-existing kits",
            )),
        }
    }
    fn claimed_identity(&self) -> Option<&str> {
        Some(&self.runner.identity)
    }
    fn trust_domain(&self) -> Option<&str> {
        Some(&self.runner.trust_domain)
    }
    fn stated_rev(&self) -> Option<u64> {
        Some(self.log.rev)
    }
    fn stated_time(&self) -> Option<DateTime<Utc>> {
        Some(self.finished_at)
    }
    audience!();
    from_any!(TestExecution);
}

// --- verdict and merge record ----------------------------------------------------------

/// The merge actor's decision on a candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verdict {
    /// The space decided in.
    pub audience: Audience,
    /// Realm decided for.
    pub realm: String,
    /// Obligation the candidate would discharge, if any.
    pub obligation: Option<String>,
    /// Commit decided on.
    pub candidate: String,
    /// [`Policy::digest`] of the policy applied.
    pub policy_digest: Digest,
    /// [`crate::extra_lines_digest`] of the require lines applied on top of the policy;
    /// omitted if there were none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_lines_digest: Option<Digest>,
    /// [`crate::bundle_digest`] of the evidence relied on.
    pub bundle_digest: Digest,
    /// The decision.
    pub satisfied: bool,
}

impl Predicate for Verdict {
    const TYPE: &'static str = "urn:mas:verdict:v0.1";
    fn signer_roles(&self) -> &'static [Role] {
        &[Role::MergeActor]
    }
    fn derived_subject(&self) -> Result<Option<Vec<Subject>>, TrustError> {
        Ok(Some(vec![Subject::commit(&self.realm, &self.candidate)]))
    }
    fn realm(&self) -> Option<&str> {
        Some(&self.realm)
    }
    audience!();
    from_any!(Verdict);
}

/// The merge actor's account of a completed merge. It says what the merge was for, so that
/// nobody has to take the word of whoever wrote the tuple for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeRecord {
    /// The space the work was done in. The commit is the same everywhere, but it was
    /// verified against what this space asks for.
    pub audience: Audience,
    /// Realm merged into.
    pub realm: String,
    /// Commit the ref pointed at before.
    pub base: String,
    /// Commit it points at now.
    pub candidate: String,
    /// Name of the ref whose tip was observed to be `candidate`.
    pub observed_ref: String,
    /// What kind of work was merged.
    pub role: TaskRole,
    /// Contract and version the work was for, or ticket and job.
    pub lineage: Lineage,
}

impl Predicate for MergeRecord {
    const TYPE: &'static str = "urn:mas:merge-record:v0.1";
    fn signer_roles(&self) -> &'static [Role] {
        &[Role::MergeActor]
    }
    fn derived_subject(&self) -> Result<Option<Vec<Subject>>, TrustError> {
        Ok(Some(vec![Subject::commit(&self.realm, &self.candidate)]))
    }
    fn realm(&self) -> Option<&str> {
        Some(&self.realm)
    }
    audience!();
    from_any!(MergeRecord);
}
