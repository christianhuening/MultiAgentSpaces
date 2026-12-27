//! One struct per tuple kind (sections 5, 11.2 and 14.3).
//!
//! Names (realms, contracts, versions, persons and other parts of keys) are plain strings
//! that must be non-empty, at most 200 bytes and free of `/` and control characters; this
//! is checked when converting to and from tuples. An absent optional field is written as
//! the literal `none`.
//!
//! Several structs share their name with the statement they carry in `mas-trust`; the
//! ones here are the tuples.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use mas_core::{Constraint, Tuple, Value};
use mas_trust::{
    sign_statement, Digest, DsseEnvelope, FixtureRef, FixtureRun, KeyPair, KitManifest, OnOff,
    OracleClass, Phase, RequireLine, Statement, TaskRole, TestExecution, TestResult,
    VerifiedStatement,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Map;

use crate::field::{enum_field, Field};
use crate::ident::check_name;
use crate::{
    job_key, job_number, obligation_key, task_key, BranchName, BuildTag, CommitId, FieldArg,
    FieldReader, Framework, Kind, KitSelector, PackagePattern, RepoDir, RepoUrl, SignedKind,
    TemplateOf, VocabError,
};

/// The names of all kinds, in the order of the specification.
pub const ALL: [&str; 27] = [
    Realm::KIND,
    TrustPolicy::KIND,
    Policy::KIND,
    Delegation::KIND,
    Lineage::KIND,
    Change::KIND,
    Dependency::KIND,
    Obligation::KIND,
    Task::KIND,
    TestKit::KIND,
    Patch::KIND,
    VerifyRequest::KIND,
    Evidence::KIND,
    Verdict::KIND,
    MergeIntent::KIND,
    MergeRecord::KIND,
    Rejection::KIND,
    Question::KIND,
    Problem::KIND,
    Supersede::KIND,
    Capacity::KIND,
    Usage::KIND,
    Ticket::KIND,
    Job::KIND,
    Report::KIND,
    Tests::KIND,
    FollowUp::KIND,
];

// --- machinery -------------------------------------------------------------------------

type Fields = BTreeMap<String, Value>;

fn put<T: Field>(
    fields: &mut Fields,
    kind: &'static str,
    name: &'static str,
    v: &T,
) -> Result<(), VocabError> {
    let value = v
        .to_value()
        .map_err(|why| VocabError::field(kind, name, why))?;
    fields.insert(name.to_owned(), value);
    Ok(())
}

fn named(kind: &'static str, field: &'static str, v: &str) -> Result<(), VocabError> {
    check_name(v).map_err(|why| VocabError::field(kind, field, why))
}

fn put_payload<T: Serialize>(
    payload: &mut Map<String, serde_json::Value>,
    kind: &'static str,
    name: &'static str,
    v: &T,
) -> Result<(), VocabError> {
    let value = serde_json::to_value(v).map_err(|e| VocabError::BadPayload {
        kind,
        why: format!("{name:?}: {e}"),
    })?;
    payload.insert(name.to_owned(), value);
    Ok(())
}

fn build(
    space: &str,
    kind: &'static str,
    fields: Fields,
    p: Map<String, serde_json::Value>,
) -> Tuple {
    Tuple {
        space: space.to_owned(),
        kind: kind.to_owned(),
        fields,
        payload: if p.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::Value::Object(p)
        },
    }
}

fn expect_kind(kind: &'static str, tuple: &Tuple) -> Result<(), VocabError> {
    if tuple.kind == kind {
        Ok(())
    } else {
        Err(VocabError::WrongKind {
            expected: kind,
            found: tuple.kind.clone(),
        })
    }
}

/// Reads a payload member by member; a missing payload counts as an empty object.
struct PayloadReader {
    kind: &'static str,
    left: Map<String, serde_json::Value>,
}

impl PayloadReader {
    fn new(kind: &'static str, payload: &serde_json::Value) -> Result<Self, VocabError> {
        let left = match payload {
            serde_json::Value::Null => Map::new(),
            serde_json::Value::Object(m) => m.clone(),
            _ => {
                return Err(VocabError::BadPayload {
                    kind,
                    why: "is not an object".into(),
                })
            }
        };
        Ok(PayloadReader { kind, left })
    }

    fn bad(&self, why: String) -> VocabError {
        VocabError::BadPayload {
            kind: self.kind,
            why,
        }
    }

    fn opt<T: DeserializeOwned>(&mut self, name: &str) -> Result<Option<T>, VocabError> {
        match self.left.remove(name) {
            None => Ok(None),
            Some(v) => serde_json::from_value(v)
                .map(Some)
                .map_err(|e| self.bad(format!("{name:?}: {e}"))),
        }
    }

    fn get<T: DeserializeOwned>(&mut self, name: &str) -> Result<T, VocabError> {
        self.opt(name)?
            .ok_or_else(|| self.bad(format!("{name:?} is missing")))
    }

    fn finish(self) -> Result<(), VocabError> {
        match self.left.keys().next() {
            Some(k) => Err(self.bad(format!("unknown member {k:?}"))),
            None => Ok(()),
        }
    }
}

macro_rules! template_methods {
    ($kind:ident { $($f:ident: $t:ty),* $(,)? }) => {
        impl TemplateOf<$kind> {
            $(
                #[doc = concat!("Constrains the field `", stringify!($f), "`.")]
                pub fn $f(self, v: impl FieldArg<$t>) -> Self {
                    self.field(stringify!($f), v)
                }
            )*
        }
    };
}

/// Declares a kind. `names` are string fields that must be valid names, `fields` the other
/// matchable ones; `payload` members are mandatory, `optional` ones default when missing.
/// `rare` ones are not even written if they have their default, so that readers that do not know
/// them can read the others; `check` looks at the whole.
macro_rules! kind {
    (
        $(#[$doc:meta])*
        $name:ident = $kind:literal, dedup |$s:ident| $dedup:expr;
        names { $($(#[$nd:meta])* $n:ident),* $(,)? }
        fields { $($(#[$fd:meta])* $f:ident: $ft:ty),* $(,)? }
        payload { $($(#[$pd:meta])* $p:ident: $pt:ty),* $(,)? }
        optional { $($(#[$od:meta])* $o:ident: $ot:ty),* $(,)? }
        $(
            rare { $($(#[$rd:meta])* $r:ident: $rt:ty),* $(,)? }
            check $check:path
        )?
    ) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq)]
        pub struct $name {
            $($(#[$nd])* pub $n: String,)*
            $($(#[$fd])* pub $f: $ft,)*
            $($(#[$pd])* pub $p: $pt,)*
            $($(#[$od])* pub $o: $ot,)*
            $($($(#[$rd])* pub $r: $rt,)*)?
        }

        impl Kind for $name {
            const KIND: &'static str = $kind;
            const FIELDS: &'static [&'static str] =
                &[$(stringify!($n),)* $(stringify!($f),)*];

            fn dedup_key(&self) -> Option<String> {
                let $s = self;
                $dedup
            }

            fn to_tuple(&self, space: &str) -> Result<Tuple, VocabError> {
                $($check(self)?;)?
                #[allow(unused_mut)]
                let (mut fields, mut payload) = (Fields::new(), Map::new());
                $(
                    named($kind, stringify!($n), &self.$n)?;
                    put(&mut fields, $kind, stringify!($n), &self.$n)?;
                )*
                $(put(&mut fields, $kind, stringify!($f), &self.$f)?;)*
                $(put_payload(&mut payload, $kind, stringify!($p), &self.$p)?;)*
                $(put_payload(&mut payload, $kind, stringify!($o), &self.$o)?;)*
                $($(
                    if self.$r != <$rt>::default() {
                        put_payload(&mut payload, $kind, stringify!($r), &self.$r)?;
                    }
                )*)?
                Ok(build(space, $kind, fields, payload))
            }

            fn from_tuple(tuple: &Tuple) -> Result<Self, VocabError> {
                expect_kind($kind, tuple)?;
                let mut fields = FieldReader::new($kind, &tuple.fields);
                #[allow(unused_mut)]
                let mut payload = PayloadReader::new($kind, &tuple.payload)?;
                let item = $name {
                    $($n: {
                        let v: String = fields.get(stringify!($n))?;
                        named($kind, stringify!($n), &v)?;
                        v
                    },)*
                    $($f: fields.get(stringify!($f))?,)*
                    $($p: payload.get(stringify!($p))?,)*
                    $($o: payload.opt(stringify!($o))?.unwrap_or_default(),)*
                    $($($r: payload.opt(stringify!($r))?.unwrap_or_default(),)*)?
                };
                fields.finish()?;
                payload.finish()?;
                $($check(&item)?;)?
                Ok(item)
            }
        }

        template_methods!($name { $($n: String,)* $($f: $ft,)* });
    };
}

macro_rules! str_enum {
    ($(#[$doc:meta])* $name:ident { $($(#[$vd:meta])* $v:ident),* $(,)? }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "kebab-case")]
        pub enum $name { $($(#[$vd])* $v),* }
        enum_field!($name);
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&crate::field::enum_str(self))
            }
        }
    };
}

// --- realms and their rules ---------------------------------------------------------------

/// How the packages of a realm in Go are built and tested.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct GoSettings {
    /// Build tags that every build of the realm has.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub build_tags: Vec<BuildTag>,
    /// Packages whose tests are neither declared nor run, because they need a cluster for
    /// example. They have to compile all the same.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skip_packages: Vec<PackagePattern>,
}

/// Settings that nobody goes by would only look as if they had an effect.
fn go_settings_are_for_go(realm: &Realm) -> Result<(), VocabError> {
    if realm.go == GoSettings::default() || realm.framework == Framework::GoTest.name() {
        return Ok(());
    }
    Err(VocabError::BadPayload {
        kind: Realm::KIND,
        why: format!(
            "\"go\" is only for framework {}, not {}",
            Framework::GoTest,
            realm.framework
        ),
    })
}

kind! {
    /// A repository and who answers for it.
    Realm = "realm", dedup |s| Some(s.realm.clone());
    names {
        /// Name of the realm.
        realm,
        /// Person who owns it.
        owner,
    }
    fields {}
    payload {
        /// Where to fetch it.
        repo_url: RepoUrl,
        /// The branch patches land on.
        branch: BranchName,
        /// Where its own tests are; [`crate::TestFiles`] says which files that means.
        test_dir: RepoDir,
        /// Test framework, which selects the runner's adapter.
        framework: String,
    }
    optional {
        /// Contracts it is the provider of.
        provides: Vec<String>,
    }
    rare {
        /// What is special about its tests, if they are in Go.
        go: GoSettings,
    }
    check go_settings_are_for_go
}

kind! {
    /// The root-signed trust policy. Hand `envelope` to `Verifier::new` or `update`.
    TrustPolicy = "trust-policy", dedup |s| Some(s.version.to_string());
    names {}
    fields {
        /// Version of the signed policy.
        version: u64,
    }
    payload {
        /// Signed `mas_trust::TrustPolicy`.
        envelope: DsseEnvelope,
    }
    optional {}
}

kind! {
    /// A realm's admission policy.
    Policy = "policy", dedup |s| Some(format!("{}/{}", s.realm, s.version));
    names {
        /// The realm.
        realm,
    }
    fields {
        /// Version of the signed policy.
        version: u64,
        /// `mas_trust::Policy::digest`.
        digest: Digest,
    }
    payload {
        /// Signed `mas_trust::Policy`.
        envelope: DsseEnvelope,
    }
    optional {}
}

kind! {
    /// Permission for a person to offer patches to somebody else's realm.
    Delegation = "delegation",
    dedup |s| Some(format!("{}/{}/{}", s.realm, s.grantee, s.contract));
    names {
        /// Realm whose owner delegates.
        realm,
        /// Person who may offer patches.
        grantee,
        /// Contract the delegation is limited to.
        contract,
    }
    fields {}
    payload {
        /// Signed `mas_trust::Delegation`.
        envelope: DsseEnvelope,
    }
    optional {}
}

// --- contracts ----------------------------------------------------------------------------

kind! {
    /// The current version of a contract. Taking it is what makes proposals exclusive.
    Lineage = "lineage", dedup |s| Some(s.contract.clone());
    names {
        /// The contract.
        contract,
        /// Its newest version.
        head,
    }
    fields {}
    payload {}
    optional {}
}

/// Require lines a contract owner adds for the provider's own patches, each pinning a
/// published kit.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ChangeRequire {
    /// For the expand patch.
    pub expand: Vec<RequireLine>,
    /// For the contract patch.
    pub contract: Vec<RequireLine>,
}

impl ChangeRequire {
    /// The lines for a role; none for `adapt`, nor for tickets, which have no change.
    pub fn lines(&self, role: TaskRole) -> &[RequireLine] {
        match role {
            TaskRole::Expand => &self.expand,
            TaskRole::Contract => &self.contract,
            TaskRole::Adapt | TaskRole::Test | TaskRole::Code | TaskRole::Answer => &[],
        }
    }
}

kind! {
    /// A proposed step from one version of a contract to the next.
    Change = "change", dedup |s| Some(format!("{}/{}", s.contract, s.to));
    names {
        /// The contract.
        contract,
        /// Version it starts from.
        from,
        /// Version it leads to.
        to,
        /// The provider's realm.
        realm,
    }
    fields {
        /// Whether consumers must adapt.
        breaking: bool,
    }
    payload {}
    optional {
        /// Extra evidence demanded of the provider's own patches.
        require: ChangeRequire,
        /// What changes, in prose, for the briefs of the resulting tasks.
        description: String,
        /// Documents for those briefs, e.g. the contract itself.
        context: Vec<ContextDoc>,
    }
}

kind! {
    /// A realm's declaration that it consumes a contract.
    Dependency = "dependency", dedup |s| Some(format!("{}/{}", s.realm, s.contract));
    names {
        /// The consumer's realm.
        realm,
        /// The contract it consumes.
        contract,
    }
    fields {}
    payload {}
    optional {}
}

// --- work ---------------------------------------------------------------------------------

str_enum! {
    /// State of an [`Obligation`].
    ObligationState {
        /// Nothing proven yet.
        Open,
        /// The consumer's adaptation landed with evidence.
        Proven,
        /// Its task was not picked up in time; delegates may take it.
        Stalled,
        /// Somebody wrote that the owner gave it up. Every merge actor and the flow rules may
        /// write that about any realm, and v0.1 has no statement by which an owner could sign
        /// it. So it settles nothing: see [`ObligationState::BLOCKING`].
        Waived,
        /// Too many rounds failed.
        Exhausted,
    }
}

impl ObligationState {
    /// The states that hold back the removal of the old behaviour: all but
    /// [`ObligationState::Proven`], which only counts together with a signed merge record.
    pub const BLOCKING: [ObligationState; 4] = [
        ObligationState::Open,
        ObligationState::Stalled,
        ObligationState::Waived,
        ObligationState::Exhausted,
    ];
    /// The states from which an adaptation that lands proves the obligation and one that is
    /// turned down leads to another round. A waiver stops nobody from adapting after all.
    pub const PROVABLE: [ObligationState; 3] = [
        ObligationState::Open,
        ObligationState::Stalled,
        ObligationState::Waived,
    ];
}

kind! {
    /// A consumer realm's duty to move to a new contract version.
    Obligation = "obligation", dedup |s| Some(s.key());
    names {
        /// The contract.
        contract,
        /// The consumer's realm.
        realm,
        /// Version to move to.
        target,
    }
    fields {
        /// Where it stands.
        state: ObligationState,
        /// Which attempt, from [`crate::FIRST_ROUND`].
        round: u32,
    }
    payload {}
    optional {}
}

impl Obligation {
    /// The obligation key of section 11.1.
    pub fn key(&self) -> String {
        obligation_key(&self.contract, &self.realm)
    }

    /// The successor in another state.
    pub fn with_state(&self, state: ObligationState) -> Self {
        Obligation {
            state,
            ..self.clone()
        }
    }

    /// The successor in another round.
    pub fn with_round(&self, round: u32) -> Self {
        Obligation {
            round,
            ..self.clone()
        }
    }
}

str_enum! {
    /// Who may work on a [`Task`].
    OpenTo {
        /// The realm owner's agents.
        Owner,
        /// Also agents of persons with a signed delegation.
        Delegates,
    }
}

/// A named document for an agent. Same JSON as the harness's type of this name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextDoc {
    /// Name or path.
    pub name: String,
    /// Full text.
    pub content: String,
}

/// What an agent is asked to do. The harness's brief reads the same JSON.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskBrief {
    /// The goal, in prose.
    pub objective: String,
    /// Documents to read.
    #[serde(default)]
    pub context: Vec<ContextDoc>,
    /// Rules the result must respect.
    #[serde(default)]
    pub constraints: Vec<String>,
    /// What the workspace should look like at the end.
    #[serde(default)]
    pub expected_output: String,
}

kind! {
    /// Work for an agent. [`Job::task`] makes one for a ticket.
    Task = "task", dedup |s| Some(s.key());
    names {
        /// Realm to work in.
        realm,
        /// Contract the work is about, or the ticket.
        contract,
        /// Version aimed at, or the job.
        target,
    }
    fields {
        /// What kind of work.
        role: TaskRole,
        /// Which attempt, from [`crate::FIRST_ROUND`].
        round: u32,
        /// Who may claim it.
        open_to: OpenTo,
        /// Key of the obligation it serves.
        obligation: Option<String>,
    }
    payload {
        /// Instructions.
        brief: TaskBrief,
    }
    optional {
        /// Head of the realm's branch when the task was written; for role `code` the commit with
        /// the tests, [`Tests::commit`].
        base_hint: Option<CommitId>,
        /// Provider commit to work against.
        fixture: Option<FixtureRef>,
    }
}

impl Task {
    /// The task key of section 11.1.
    pub fn key(&self) -> String {
        task_key(
            &self.realm,
            self.role,
            &self.contract,
            &self.target,
            self.round,
        )
    }

    /// The same task opened to delegates.
    pub fn opened_to_delegates(&self) -> Self {
        Task {
            open_to: OpenTo::Delegates,
            ..self.clone()
        }
    }

    /// The task for another round.
    pub fn with_round(&self, round: u32) -> Self {
        Task {
            round,
            ..self.clone()
        }
    }
}

// --- kits, patches, evidence -----------------------------------------------------------------

kind! {
    /// A published test kit.
    TestKit = "test-kit", dedup |s| Some(s.digest.to_string());
    names {
        /// Realm the kit belongs to: the provider's for a `provider` kit, the tested one
        /// for a `pre-existing` kit.
        realm,
        /// Who wrote it: the subject of the key that signed the manifest.
        author,
    }
    fields {
        /// Manifest digest: the statement digest of the signed manifest.
        digest: Digest,
        /// Human-readable name.
        name: String,
        /// What the kit is for.
        role: String,
        /// Oracle class.
        oracle: OracleClass,
        /// Digest of the test tree.
        tree: Digest,
    }
    payload {
        /// Signed `mas_trust::KitManifest`.
        envelope: DsseEnvelope,
        /// Blob with the [`crate::pack_dir`] archive of the test directory. Not signed:
        /// after unpacking, compare [`crate::tree_digest`] with `tree`, which is.
        archive: Digest,
    }
    optional {}
}

impl TestKit {
    /// Signs a manifest and fills in the tuple. The manifest digest, by which requests,
    /// evidence and policy lines name the kit, is the digest of the signed statement.
    pub fn sign(
        manifest: &KitManifest,
        realm: &str,
        author: &str,
        archive: Digest,
        key: &KeyPair,
    ) -> Result<Self, VocabError> {
        let envelope = sign_statement(&Statement::new(manifest.clone())?, key)?;
        Ok(TestKit {
            realm: realm.to_owned(),
            author: author.to_owned(),
            digest: envelope.statement_digest()?,
            name: manifest.name.clone(),
            role: manifest.role.clone(),
            oracle: manifest.oracle,
            tree: manifest.tree_digest.clone(),
            envelope,
            archive,
        })
    }
}

impl Policy {
    /// Signs a policy and fills in the tuple.
    pub fn sign(policy: &mas_trust::Policy, key: &KeyPair) -> Result<Self, VocabError> {
        Ok(Policy {
            realm: policy.realm.clone(),
            version: policy.version,
            digest: policy.digest()?,
            envelope: sign_statement(&Statement::new(policy.clone())?, key)?,
        })
    }
}

kind! {
    /// An offered diff.
    Patch = "patch", dedup |s| Some(format!("{}/{}/{}", s.realm, s.base, s.diff));
    names {
        /// Realm it is for.
        realm,
        /// Contract the work is about.
        contract,
        /// Version aimed at.
        target,
        /// Person whose agent wrote it.
        author,
    }
    fields {
        /// What kind of work.
        role: TaskRole,
        /// Round of the task.
        round: u32,
        /// Commit it applies to.
        base: CommitId,
        /// Blob with the diff.
        diff: Digest,
        /// Key of the task it answers.
        task: String,
    }
    payload {
        /// Signed `mas_trust::Patch`.
        envelope: DsseEnvelope,
    }
    optional {
        /// The agent's own summary. A claim.
        summary: String,
        /// Paths the author says it touches. A claim: the merge actor uses
        /// [`crate::Candidate::touched`].
        touched: Vec<String>,
    }
}

/// A request to the runner. All of it is matchable, and its dedup key is
/// [`VerifyRequest::digest`].
///
/// `fixture` stands for the three fields `fixture_realm`, `fixture_commit` and `old_path`,
/// which are all `none` without a fixture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyRequest {
    /// Realm to test.
    pub realm: String,
    /// Commit to test.
    pub subject: CommitId,
    /// Which question is asked.
    pub phase: Phase,
    /// Which tests.
    pub kit: KitSelector,
    /// Commit a pre-existing kit is taken from.
    pub tests_from: CommitId,
    /// Base commit of the subject.
    pub base: CommitId,
    /// Provider checkout to run against.
    pub fixture: Option<FixtureRun>,
    /// Contract the work is about.
    pub contract: String,
    /// Version aimed at.
    pub target: String,
    /// What kind of work is being verified.
    pub role: TaskRole,
    /// Key of the obligation this may discharge.
    pub obligation: Option<String>,
    /// Repetitions, at least 1.
    pub runs: u32,
    /// Digest of the realm policy in force.
    pub policy: Option<Digest>,
}

macro_rules! verify_request_fields {
    ($m:ident, $kind:ident { $($extra:tt)* }) => {
        $m!($kind {
            realm: String,
            subject: CommitId,
            phase: Phase,
            kit: KitSelector,
            tests_from: CommitId,
            base: CommitId,
            fixture_realm: Option<String>,
            fixture_commit: Option<CommitId>,
            old_path: Option<OnOff>,
            contract: String,
            target: String,
            role: TaskRole,
            obligation: Option<String>,
            runs: u32,
            policy: Option<Digest>,
            $($extra)*
        });
    };
}
verify_request_fields!(template_methods, VerifyRequest {});
verify_request_fields!(
    template_methods,
    Evidence {
        result: TestResult,
        statement: Digest,
        kit_manifest: Digest,
    }
);

impl VerifyRequest {
    /// The dedup digest of section 11.1: sha256 over the canonical JSON object of all
    /// fields as they stand in the tuple.
    pub fn digest(&self) -> Result<Digest, VocabError> {
        Ok(Digest::of_json(&self.fields(Self::KIND)?)?)
    }

    /// Matches evidence produced for exactly this request, in the given space.
    pub fn evidence(&self, space: &str) -> Result<TemplateOf<Evidence>, VocabError> {
        let fields = self.fields(Self::KIND)?;
        Ok(fields
            .into_iter()
            .fold(Evidence::template_in(space), |t, (name, v)| {
                t.raw(&name, Constraint::Eq(v))
            }))
    }

    fn check(&self, kind: &'static str) -> Result<(), VocabError> {
        named(kind, "realm", &self.realm)?;
        named(kind, "contract", &self.contract)?;
        named(kind, "target", &self.target)?;
        if let Some(f) = &self.fixture {
            named(kind, "fixture_realm", &f.realm)?;
        }
        if self.runs == 0 {
            return Err(VocabError::field(kind, "runs", "must be at least 1"));
        }
        Ok(())
    }

    fn fields(&self, kind: &'static str) -> Result<Fields, VocabError> {
        self.check(kind)?;
        let fixture_commit = match &self.fixture {
            Some(f) => Some(
                CommitId::new(f.commit.as_str())
                    .map_err(|e| VocabError::field(kind, "fixture_commit", e.to_string()))?,
            ),
            None => None,
        };
        let mut m = Fields::new();
        put(&mut m, kind, "realm", &self.realm)?;
        put(&mut m, kind, "subject", &self.subject)?;
        put(&mut m, kind, "phase", &self.phase)?;
        put(&mut m, kind, "kit", &self.kit)?;
        put(&mut m, kind, "tests_from", &self.tests_from)?;
        put(&mut m, kind, "base", &self.base)?;
        let realm = self.fixture.as_ref().map(|f| f.realm.clone());
        put(&mut m, kind, "fixture_realm", &realm)?;
        put(&mut m, kind, "fixture_commit", &fixture_commit)?;
        let old_path = self.fixture.as_ref().map(|f| f.old_path);
        put(&mut m, kind, "old_path", &old_path)?;
        put(&mut m, kind, "contract", &self.contract)?;
        put(&mut m, kind, "target", &self.target)?;
        put(&mut m, kind, "role", &self.role)?;
        put(&mut m, kind, "obligation", &self.obligation)?;
        put(&mut m, kind, "runs", &self.runs)?;
        put(&mut m, kind, "policy", &self.policy)?;
        Ok(m)
    }

    fn read(kind: &'static str, r: &mut FieldReader<'_>) -> Result<Self, VocabError> {
        let fixture_realm: Option<String> = r.get("fixture_realm")?;
        let fixture_commit: Option<CommitId> = r.get("fixture_commit")?;
        let old_path: Option<OnOff> = r.get("old_path")?;
        let fixture = match (fixture_realm, fixture_commit, old_path) {
            (None, None, None) => None,
            (Some(realm), Some(commit), Some(old_path)) => Some(FixtureRun {
                realm,
                commit: commit.into(),
                old_path,
            }),
            _ => {
                let why = "fixture_realm, fixture_commit and old_path are all none or none is";
                return Err(VocabError::field(kind, "fixture_commit", why));
            }
        };
        let request = VerifyRequest {
            realm: r.get("realm")?,
            subject: r.get("subject")?,
            phase: r.get("phase")?,
            kit: r.get("kit")?,
            tests_from: r.get("tests_from")?,
            base: r.get("base")?,
            fixture,
            contract: r.get("contract")?,
            target: r.get("target")?,
            role: r.get("role")?,
            obligation: r.get("obligation")?,
            runs: r.get("runs")?,
            policy: r.get("policy")?,
        };
        request.check(kind)?;
        Ok(request)
    }
}

impl Kind for VerifyRequest {
    const KIND: &'static str = "verify-request";
    const FIELDS: &'static [&'static str] = &[
        "realm",
        "subject",
        "phase",
        "kit",
        "tests_from",
        "base",
        "fixture_realm",
        "fixture_commit",
        "old_path",
        "contract",
        "target",
        "role",
        "obligation",
        "runs",
        "policy",
    ];

    /// `None` only if the request is invalid, in which case `to_tuple` fails too.
    fn dedup_key(&self) -> Option<String> {
        self.digest().ok().map(String::from)
    }

    fn to_tuple(&self, space: &str) -> Result<Tuple, VocabError> {
        Ok(build(
            space,
            Self::KIND,
            self.fields(Self::KIND)?,
            Map::new(),
        ))
    }

    fn from_tuple(tuple: &Tuple) -> Result<Self, VocabError> {
        expect_kind(Self::KIND, tuple)?;
        let mut fields = FieldReader::new(Self::KIND, &tuple.fields);
        let request = VerifyRequest::read(Self::KIND, &mut fields)?;
        fields.finish()?;
        PayloadReader::new(Self::KIND, &tuple.payload)?.finish()?;
        Ok(request)
    }
}

/// The runner's signed answer to a [`VerifyRequest`].
#[derive(Debug, Clone, PartialEq)]
pub struct Evidence {
    /// The request, repeated field by field in the tuple.
    pub request: VerifyRequest,
    /// What was observed.
    pub result: TestResult,
    /// Digest of the signed statement.
    pub statement: Digest,
    /// Manifest digest of the kit actually used.
    pub kit_manifest: Digest,
    /// Signed `mas_trust::TestExecution`.
    pub envelope: DsseEnvelope,
    /// Blob with the test log.
    pub log: Digest,
}

impl Kind for Evidence {
    const KIND: &'static str = "evidence";
    const FIELDS: &'static [&'static str] = &[
        "realm",
        "subject",
        "phase",
        "kit",
        "tests_from",
        "base",
        "fixture_realm",
        "fixture_commit",
        "old_path",
        "contract",
        "target",
        "role",
        "obligation",
        "runs",
        "policy",
        "result",
        "statement",
        "kit_manifest",
    ];

    fn dedup_key(&self) -> Option<String> {
        Some(self.statement.to_string())
    }

    fn to_tuple(&self, space: &str) -> Result<Tuple, VocabError> {
        let mut fields = self.request.fields(Self::KIND)?;
        put(&mut fields, Self::KIND, "result", &self.result)?;
        put(&mut fields, Self::KIND, "statement", &self.statement)?;
        put(&mut fields, Self::KIND, "kit_manifest", &self.kit_manifest)?;
        let mut payload = Map::new();
        put_payload(&mut payload, Self::KIND, "envelope", &self.envelope)?;
        put_payload(&mut payload, Self::KIND, "log", &self.log)?;
        Ok(build(space, Self::KIND, fields, payload))
    }

    fn from_tuple(tuple: &Tuple) -> Result<Self, VocabError> {
        expect_kind(Self::KIND, tuple)?;
        let mut fields = FieldReader::new(Self::KIND, &tuple.fields);
        let mut payload = PayloadReader::new(Self::KIND, &tuple.payload)?;
        let evidence = Evidence {
            request: VerifyRequest::read(Self::KIND, &mut fields)?,
            result: fields.get("result")?,
            statement: fields.get("statement")?,
            kit_manifest: fields.get("kit_manifest")?,
            envelope: payload.get("envelope")?,
            log: payload.get("log")?,
        };
        fields.finish()?;
        payload.finish()?;
        Ok(evidence)
    }
}

// --- merging ---------------------------------------------------------------------------------

kind! {
    /// The merge actor's signed decision on a candidate.
    ///
    /// The signed statement does not name the `target`, and the `contract` only as part of
    /// the obligation, if there is one.
    Verdict = "verdict", dedup |s| Some(format!("{}/{}", s.realm, s.subject));
    names {
        /// Realm decided for.
        realm,
        /// Contract the work is about.
        contract,
        /// Version aimed at.
        target,
    }
    fields {
        /// The candidate commit.
        subject: CommitId,
        /// The decision.
        satisfied: bool,
    }
    payload {
        /// Signed `mas_trust::Verdict`.
        envelope: DsseEnvelope,
    }
    optional {
        /// The serialised `mas_trust::Evaluation`, so that the decision can be explained.
        evaluation: serde_json::Value,
    }
}

kind! {
    /// Announces that the branch is about to be advanced (first phase of a merge).
    MergeIntent = "merge-intent", dedup |s| Some(format!("{}/{}", s.realm, s.candidate));
    names {
        /// Realm merged into.
        realm,
        /// Contract the work is about.
        contract,
        /// Version aimed at.
        target,
    }
    fields {
        /// Commit the branch is expected at.
        base: CommitId,
        /// Commit it is to be advanced to.
        candidate: CommitId,
        /// What kind of work.
        role: TaskRole,
    }
    payload {
        /// Id of the patch tuple, for the reconciler.
        patch: u64,
        /// Key of the task the patch answers, for the reconciler.
        task: String,
    }
    optional {}
}

kind! {
    /// Records that the branch was advanced (second phase of a merge).
    ///
    /// The signed statement covers every matchable field, so after [`crate::Typed::verify`]
    /// it does not matter who wrote the tuple. `patch` and `task` remain the word of the
    /// writer.
    MergeRecord = "merge-record", dedup |s| Some(format!("{}/{}", s.realm, s.candidate));
    names {
        /// Realm merged into.
        realm,
        /// Contract the work is about.
        contract,
        /// Version arrived at.
        target,
    }
    fields {
        /// Commit the branch was at.
        base: CommitId,
        /// Commit it is at now.
        candidate: CommitId,
        /// What kind of work.
        role: TaskRole,
    }
    payload {
        /// Signed `mas_trust::MergeRecord`.
        envelope: DsseEnvelope,
        /// Id of the patch tuple.
        patch: u64,
        /// Key of the task the patch answered.
        task: String,
    }
    optional {}
}

/// Codes for [`Rejection::reason`]. The field is open: other codes are allowed.
pub mod reason {
    /// The patch tuple or its authorship statement did not verify.
    pub const BAD_SIGNATURE: &str = "bad-signature";
    /// The author is neither in `patch_from` nor covered by a delegation.
    pub const AUTHOR_NOT_ADMITTED: &str = "author-not-admitted";
    /// The patch touches a path the policy forbids.
    pub const FORBIDDEN_PATH: &str = "forbidden-path";
    /// The base is not the head of the branch.
    pub const STALE_BASE: &str = "stale-base";
    /// The diff does not apply, changes nothing or adds unsupported entries.
    pub const DOES_NOT_APPLY: &str = "does-not-apply";
    /// A patch with code for a ticket whose tests in force are of no use for it: they do not apply
    /// to the branch, do not fail without the code, are gone, or touch what the policy forbids by
    /// now, their author does not count any more, they keep other tests from passing, or there are
    /// none. The code may be all right; the tests have to be written anew.
    pub const TESTS_DO_NOT_APPLY: &str = "tests-do-not-apply";
    /// The tests in a patch for a ticket pass although nobody has written the code yet.
    pub const TESTS_PASS_ALREADY: &str = "tests-pass-already";
    /// The ticket was withdrawn. The work is not reopened.
    pub const TICKET_WITHDRAWN: &str = "ticket-withdrawn";
    /// The realm's policy has no line for work of this role on tickets, so nobody can merge any.
    /// The work is not reopened: it takes the owner of the realm to change that.
    pub const NOT_IN_POLICY: &str = "not-in-policy";
    /// The evidence does not satisfy the policy.
    pub const POLICY_UNSATISFIED: &str = "policy-unsatisfied";
    /// A patch for a ticket, but the step that offered it did not consume the task for it, or the
    /// job is over or wants no code from this realm. Costs no round.
    pub const NOT_ASKED_FOR: &str = "not-asked-for";
    /// Reasons that say that the realm accepts no such work from whoever offered it. Nothing of the
    /// patch may get into what others are told to do, and that includes the detail of the
    /// rejection, which can quote it.
    pub const OF_STRANGERS: [&str; 3] = [AUTHOR_NOT_ADMITTED, BAD_SIGNATURE, NOT_ASKED_FOR];
}

kind! {
    /// Says why a patch was turned down.
    Rejection = "rejection", dedup |s| Some(format!("{}/{}", s.realm, s.patch));
    names {
        /// Realm the patch was for.
        realm,
        /// Code, see [`reason`].
        reason,
    }
    fields {
        /// Id of the patch tuple.
        patch: u64,
        /// Key of the task that its step consumed, or [`NONE`](crate::NONE).
        task: String,
    }
    payload {
        /// Explanation for people and for the next round's brief.
        detail: String,
    }
    optional {}
}

// --- discourse ----------------------------------------------------------------------------------

str_enum! {
    /// State of a [`Question`] or [`Problem`].
    IssueState {
        /// Blocks the removal of old behaviour.
        Open,
        /// Settled.
        Closed,
    }
}

kind! {
    /// Something the specification leaves open.
    Question = "question", dedup |s| Some(format!("{}/{}", s.contract, s.locus));
    names {
        /// The contract.
        contract,
    }
    fields {
        /// What part of it, in any notation.
        locus: String,
        /// Whether it is settled.
        state: IssueState,
    }
    payload {
        /// The question.
        text: String,
    }
    optional {
        /// The answer.
        answer: Option<String>,
    }
}

kind! {
    /// A problem or root cause.
    ///
    /// `key` is canonical. For a problem with a contract use [`Problem::key_for`], so that
    /// [`Problem::about`] finds it: the kind has no `contract` field.
    Problem = "problem", dedup |s| Some(s.key.clone());
    names {}
    fields {
        /// Canonical key.
        key: String,
        /// Whether it is settled.
        state: IssueState,
    }
    payload {
        /// What is wrong.
        text: String,
    }
    optional {}
}

impl Problem {
    /// `<contract>/<slug>`: the key of a problem with a contract.
    pub fn key_for(contract: &str, slug: &str) -> String {
        format!("{contract}/{slug}")
    }

    /// Open problems with a contract, by the key convention of [`Problem::key_for`].
    pub fn about(space: &str, contract: &str) -> TemplateOf<Problem> {
        Problem::template_in(space)
            .key(Constraint::Prefix(format!("{contract}/")))
            .state(IssueState::Open)
    }
}

kind! {
    /// Merges one problem into another.
    ///
    /// The template has a method for the field `into`, which hides `Into::into`; convert
    /// with `Template::from`.
    Supersede = "supersede", dedup |s| Some(s.absorbed.clone());
    names {}
    fields {
        /// Key of the problem that is given up.
        absorbed: String,
        /// Key of the problem that covers it.
        into: String,
    }
    payload {}
    optional {
        /// Why they are the same.
        reason: String,
    }
}

// --- capacity ------------------------------------------------------------------------------------

str_enum! {
    /// State of a person's [`Capacity`].
    CapacityState {
        /// Ready for work.
        Available,
        /// Working.
        Busy,
        /// A usage limit is reached.
        Limit,
    }
}

kind! {
    /// What a person's worker can take on. Out it with a TTL.
    Capacity = "capacity", dedup |s| Some(format!("{}/{}", s.person, s.mode));
    names {
        /// Whose capacity.
        person,
        /// How the harness reaches a model: `api`, `seat` or `mock`.
        mode,
        /// Model provider.
        provider,
    }
    fields {
        /// Whether there is any.
        state: CapacityState,
    }
    payload {}
    optional {
        /// When a limit ends, if known.
        resets_at: Option<DateTime<Utc>>,
    }
}

kind! {
    /// Tokens spent on a task. Not deduplicated.
    Usage = "usage", dedup |_s| None;
    names {
        /// Who paid.
        person,
        /// Realm worked in.
        realm,
        /// Model provider.
        provider,
        /// How the harness reached the model: `api`, `seat` or `mock`.
        mode,
        /// `subscription`, `api` or `mock`.
        billing_path,
    }
    fields {
        /// Key of the task.
        task: String,
    }
    payload {
        /// Input tokens, cached ones included.
        input_tokens: u64,
        /// Output tokens.
        output_tokens: u64,
        /// Wall-clock time of the run in milliseconds.
        wall_ms: u64,
    }
    optional {
        /// Cost if known; an estimate on a subscription.
        cost_usd: Option<f64>,
    }
}

// --- tickets ------------------------------------------------------------------------------------

str_enum! {
    /// State of a [`Ticket`].
    TicketState {
        /// To be worked on.
        Open,
        /// All its jobs are done.
        Done,
        /// Not wanted any more.
        Withdrawn,
    }
}

str_enum! {
    /// What a [`Ticket`] or a [`Job`] is to lead to.
    Wants {
        /// A change of the realm's code, tests first.
        Code,
        /// Something to know. Nothing is merged.
        Answer,
    }
}

impl Wants {
    /// The role of the first task.
    pub fn first_role(self) -> TaskRole {
        match self {
            Wants::Code => TaskRole::Test,
            Wants::Answer => TaskRole::Answer,
        }
    }

    /// Whether tasks of this role lead there.
    fn allows(self, role: TaskRole) -> bool {
        match self {
            Wants::Code => matches!(role, TaskRole::Test | TaskRole::Code),
            Wants::Answer => role == TaskRole::Answer,
        }
    }
}

kind! {
    /// Something that somebody wants done, from outside of the space.
    ///
    /// There is one per id, which a successor in another state takes over in one step. The key
    /// can be taken by a tuple that does not count, see [`crate::ticket_counts`]: who finds
    /// that when putting out a ticket takes that one away.
    Ticket = "ticket", dedup |s| Some(s.ticket.clone());
    names {
        /// Its id, see [`crate::GithubIssue`] and [`crate::with_run`].
        ticket,
        /// Realm that it is about.
        realm,
    }
    fields {
        /// Where it stands.
        state: TicketState,
        /// What it is to lead to.
        wants: Wants,
    }
    payload {
        /// What it is about, in one line. Not by anybody of the space, like `body`.
        title: String,
        /// All of it.
        body: String,
    }
    optional {
        /// Where people read it.
        url: Option<String>,
        /// How people call it, `acme/shop#12`; the id if this is missing.
        shown: Option<String>,
        /// Who has said that the space is to work on it.
        approved_by: Option<String>,
        /// Which act of theirs that was. One approval starts a ticket once.
        approval: Option<String>,
    }
}

impl Ticket {
    /// The successor in another state.
    pub fn with_state(&self, state: TicketState) -> Self {
        Ticket {
            state,
            ..self.clone()
        }
    }
}

str_enum! {
    /// State of a [`Job`].
    JobState {
        /// Somebody works on it or is to.
        Open,
        /// It goes on when all jobs in [`Job::needs`] are done.
        Waiting,
        /// Finished.
        Done,
        /// Agents get no further; a person has to look.
        Failed,
        /// Its ticket was withdrawn before it was done.
        Dropped,
    }
}

/// What came out of a [`Job`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobResult {
    /// In the words of the last report: a claim, or the answer.
    pub summary: String,
    /// The commit that was merged, if one was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<CommitId>,
}

fn job_numbers<'a>(
    kind: &'static str,
    member: &str,
    jobs: impl IntoIterator<Item = &'a String>,
) -> Result<(), VocabError> {
    let mut jobs = jobs.into_iter();
    match jobs.find(|job| job_number(job).is_none()) {
        None => Ok(()),
        Some(job) => Err(VocabError::BadPayload {
            kind,
            why: format!("{member:?}: {job:?} is not the number of a job"),
        }),
    }
}

fn numbered(kind: &'static str, job: &str) -> Result<(), VocabError> {
    let why = "is not a number from 1, written without anything else";
    job_number(job)
        .map(|_| ())
        .ok_or_else(|| VocabError::field(kind, "job", why))
}

fn check_job(job: &Job) -> Result<(), VocabError> {
    numbered(Job::KIND, &job.job)?;
    if !job.wants.allows(job.role) {
        let why = format!("does not lead to what is wanted, {}", job.wants);
        return Err(VocabError::field(Job::KIND, "role", why));
    }
    job_numbers(Job::KIND, "found_by", &job.found_by)?;
    job_numbers(Job::KIND, "needs", &job.needs)
}

kind! {
    /// A piece of the work on a [`Ticket`], in one realm.
    Job = "job", dedup |s| Some(s.key());
    names {
        /// Id of the ticket.
        ticket,
        /// Its number within the ticket, from 1, see [`job_number`].
        job,
        /// Realm to work in.
        realm,
    }
    fields {
        /// Where it stands.
        state: JobState,
        /// What it is to lead to.
        wants: Wants,
        /// Role of its present task, or of its last.
        role: TaskRole,
        /// How many jobs led to it one by one; 0 for the first of the ticket.
        depth: u32,
    }
    payload {
        /// What it is about, in one line.
        title: String,
        /// All of it.
        description: String,
    }
    optional {
        /// The job whose agent found that this is needed.
        found_by: Option<String>,
        /// The jobs that it waits for, or has waited for.
        needs: Vec<String>,
        /// What came out, once it is done.
        result: Option<JobResult>,
        /// Why it has failed, if it has.
        why: Option<String>,
    }
    rare {}
    check check_job
}

impl Job {
    /// `<ticket>/<job>`.
    pub fn key(&self) -> String {
        job_key(&self.ticket, &self.job)
    }

    /// The successor in another state.
    pub fn with_state(&self, state: JobState) -> Self {
        Job {
            state,
            ..self.clone()
        }
    }

    /// The task for its present role: about the ticket instead of a contract and the job
    /// instead of a version, with neither an obligation nor a provider, and for the owner's
    /// agents only. `base_hint` is the commit with the tests if there are any.
    pub fn task(&self, round: u32, brief: TaskBrief, base_hint: Option<CommitId>) -> Task {
        Task {
            realm: self.realm.clone(),
            contract: self.ticket.clone(),
            target: self.job.clone(),
            role: self.role,
            round,
            open_to: OpenTo::Owner,
            obligation: None,
            brief,
            base_hint,
            fixture: None,
        }
    }
}

str_enum! {
    /// How the work on a task ended, in the words of the agent.
    ReportOutcome {
        /// It did what was asked.
        Done,
        /// It cannot go on before other jobs are done.
        Blocked,
        /// The tests that it is to make pass ask for the wrong thing.
        TestsWrong,
        /// They do not fit on the branch any more, as it has moved on. The worker says so, before
        /// any agent has begun.
        TestsDoNotApply,
    }
}

/// Other work that an agent came across. Agents write this JSON themselves, so whatever has a
/// sensible meaning if it is missing may be left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Found {
    /// What is to be done, in one line.
    pub title: String,
    /// All that somebody has to know who has not seen the work it was found in.
    #[serde(default)]
    pub description: String,
    /// Realm it is for; that of the job if this is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realm: Option<String>,
    /// What it is to lead to; code if this is missing.
    #[serde(default = "code")]
    pub wants: Wants,
    /// Whether the ticket needs it. Otherwise it becomes a [`FollowUp`].
    #[serde(default)]
    pub needed: bool,
}

fn code() -> Wants {
    Wants::Code
}

fn check_report(report: &Report) -> Result<(), VocabError> {
    let bad = |field, why: &str| Err(VocabError::field(Report::KIND, field, why));
    let Report {
        ticket,
        job,
        realm,
        role,
        round,
        ..
    } = report;
    numbered(Report::KIND, job)?;
    if !role.is_for_ticket() {
        return bad("role", "is not one for tickets");
    }
    // An agent has one task, and must not report on the job of another.
    if report.task != task_key(realm, *role, ticket, job, *round) {
        return bad(
            "task",
            "is not about this realm, role, ticket, job and round",
        );
    }
    let is_done = report.outcome == ReportOutcome::Done;
    if report.offers && (!is_done || *role == TaskRole::Answer) {
        return bad("offers", "there is no patch with this role and outcome");
    }
    let about_tests = [ReportOutcome::TestsWrong, ReportOutcome::TestsDoNotApply];
    if about_tests.contains(&report.outcome) && *role != TaskRole::Code {
        return bad("outcome", "only role code is given tests");
    }
    job_numbers(Report::KIND, "needs", &report.needs)?;
    report.check_texts().map_err(|why| VocabError::BadPayload {
        kind: Report::KIND,
        why,
    })
}

kind! {
    /// What an agent says about its work on a task for a ticket, written by the step that
    /// consumes the task.
    ///
    /// There is no dedup key: every agent may write one, so a stranger could occupy it, and the
    /// genuine report would vanish without a word. [`crate::answered_task`] says which counts.
    Report = "report", dedup |_s| None;
    names {
        /// Id of the ticket.
        ticket,
        /// The job.
        job,
        /// Realm worked in.
        realm,
        /// Person whose agent it is.
        author,
    }
    fields {
        /// Role of the task.
        role: TaskRole,
        /// Round of the task.
        round: u32,
        /// Key of the task.
        task: String,
        /// How it ended.
        outcome: ReportOutcome,
        /// Whether the same step offered a patch.
        offers: bool,
    }
    payload {
        /// What was done, or the answer.
        summary: String,
    }
    optional {
        /// Jobs that were there already and have to be done before.
        needs: Vec<String>,
        /// Other work.
        found: Vec<Found>,
    }
    rare {}
    check check_report
}

impl Report {
    /// Most entries in [`Self::found`].
    pub const MAX_FOUND: usize = 20;
    /// Most entries in [`Self::needs`].
    pub const MAX_NEEDS: usize = 100;
    /// Most characters in the title of one.
    pub const MAX_TITLE_CHARS: usize = 200;
    /// Most bytes in a summary or a description.
    pub const MAX_TEXT_BYTES: usize = 16 << 10;

    /// The limits of section 14.5. The reason is for the agent, too.
    fn check_texts(&self) -> Result<(), String> {
        let fits = |what: &str, text: &str| match text.len() {
            n if n <= Self::MAX_TEXT_BYTES => Ok(()),
            n => Err(format!(
                "{what} has {n} bytes, at most {} are allowed",
                Self::MAX_TEXT_BYTES
            )),
        };
        fits("the summary", &self.summary)?;
        if self.needs.len() > Self::MAX_NEEDS {
            return Err(format!(
                "{} jobs in \"needs\", at most {} are allowed",
                self.needs.len(),
                Self::MAX_NEEDS
            ));
        }
        if self.found.len() > Self::MAX_FOUND {
            return Err(format!(
                "{} pieces of work found, at most {} are allowed",
                self.found.len(),
                Self::MAX_FOUND
            ));
        }
        for (i, found) in self.found.iter().enumerate() {
            let which = format!("in entry {} of \"found\"", i + 1);
            let chars = found.title.chars().count();
            if found.title.trim().is_empty() {
                return Err(format!("{which} the title is empty"));
            }
            if chars > Self::MAX_TITLE_CHARS {
                let most = Self::MAX_TITLE_CHARS;
                return Err(format!(
                    "{which} the title has {chars} characters, at most {most} are allowed"
                ));
            }
            fits(&format!("{which} the description"), &found.description)?;
            if let Some(realm) = &found.realm {
                check_name(realm).map_err(|why| format!("{which} the realm {why}"))?;
            }
        }
        Ok(())
    }
}

kind! {
    /// Tests for a job that failed without the code they ask for, as signed evidence has shown.
    ///
    /// There is no dedup key, as for the other records of a merge actor: that of another realm
    /// could occupy it. [`crate::tests_in_force`] says which count.
    Tests = "tests", dedup |_s| None;
    names {
        /// Id of the ticket.
        ticket,
        /// The job.
        job,
        /// The realm.
        realm,
    }
    fields {
        /// Round of the task in which they were written.
        round: u32,
        /// Head of the branch they were tried at.
        base: CommitId,
        /// That with the tests on top. It is published as a candidate, not on the branch.
        commit: CommitId,
        /// Blob with the diff between the two.
        diff: Digest,
        /// Id of the patch tuple they came with.
        patch: u64,
    }
    payload {
        /// Person whose agent wrote them.
        author: String,
        /// Paths they touch.
        touched: Vec<String>,
    }
    optional {}
    rare {}
    check check_tests
}

fn check_tests(tests: &Tests) -> Result<(), VocabError> {
    numbered(Tests::KIND, &tests.job)
}

str_enum! {
    /// State of a [`FollowUp`].
    FollowUpState {
        /// There is no ticket for it yet.
        Wanted,
        /// There is one, at [`FollowUp::url`].
        Filed,
    }
}

kind! {
    /// Work that was found with a ticket, which does not need it itself.
    FollowUp = "follow-up", dedup |s| Some(s.key());
    names {
        /// Id of the ticket it was found with.
        ticket,
        /// Realm it is for.
        realm,
    }
    fields {
        /// Its number within that ticket, from 1.
        number: u32,
        /// Where it stands.
        state: FollowUpState,
    }
    payload {
        /// What is to be done, in one line.
        title: String,
        /// All of it.
        body: String,
    }
    optional {
        /// Where the new ticket is.
        url: Option<String>,
    }
}

impl FollowUp {
    /// `<ticket>/<number>`.
    pub fn key(&self) -> String {
        format!("{}/{}", self.ticket, self.number)
    }
}

// --- what the statements must agree on -----------------------------------------------------------

/// The first field whose check failed.
fn first<const N: usize>(checks: [(&'static str, bool); N]) -> Option<&'static str> {
    checks.into_iter().find(|(_, ok)| !ok).map(|(f, _)| f)
}

macro_rules! signed {
    ($kind:ident, unbound $unbound:expr, |$s:ident, $v:ident, $p:ident| $checks:expr) => {
        impl SignedKind for $kind {
            const UNBOUND: &'static [&'static str] = &$unbound;
            type Statement = mas_trust::$kind;
            fn envelope(&self) -> &DsseEnvelope {
                &self.envelope
            }
            fn mismatch(
                &self,
                $v: &VerifiedStatement,
                $p: &mas_trust::$kind,
            ) -> Option<&'static str> {
                let $s = self;
                first($checks)
            }
        }
    };
}

signed!(Policy, unbound [], |s, _v, p| [
    ("realm", s.realm == p.realm),
    ("version", s.version == p.version),
    ("digest", p.digest().is_ok_and(|d| d == s.digest)),
]);
signed!(Delegation, unbound [], |s, _v, p| [
    ("realm", s.realm == p.realm),
    ("grantee", s.grantee == p.grantee),
    ("contract", s.contract == p.contract),
]);
// The task key is signed, so comparing it with the other fields binds these too.
signed!(Patch, unbound ["summary", "touched"], |s, _v, p| [
    ("realm", s.realm == p.realm),
    ("base", s.base.as_str() == p.base),
    ("diff", s.diff == p.diff),
    ("author", s.author == p.author),
    (
        "task",
        s.task == p.task && s.task == task_key(&s.realm, s.role, &s.contract, &s.target, s.round)
    ),
]);
signed!(Verdict, unbound ["contract", "target", "evaluation"], |s, _v, p| [
    ("realm", s.realm == p.realm),
    (
        "contract",
        p.obligation
            .as_ref()
            .map_or(true, |o| *o == obligation_key(&s.contract, &s.realm))
    ),
    ("subject", s.subject.as_str() == p.candidate),
    ("satisfied", s.satisfied == p.satisfied),
]);
signed!(MergeRecord, unbound ["patch", "task"], |s, _v, p| [
    ("realm", s.realm == p.realm),
    ("contract", s.contract == p.lineage.contract),
    ("target", s.target == p.lineage.target),
    ("base", s.base.as_str() == p.base),
    ("candidate", s.candidate.as_str() == p.candidate),
    ("role", s.role == p.role),
]);

impl SignedKind for TestKit {
    type Statement = KitManifest;
    /// `realm` is signed for `provider` kits only.
    const UNBOUND: &'static [&'static str] = &["realm", "archive"];
    fn envelope(&self) -> &DsseEnvelope {
        &self.envelope
    }
    fn mismatch(&self, v: &VerifiedStatement, p: &KitManifest) -> Option<&'static str> {
        first([
            ("digest", self.digest == *v.digest()),
            ("name", self.name == p.name),
            ("role", self.role == p.role),
            ("oracle", self.oracle == p.oracle),
            ("tree", self.tree == p.tree_digest),
            ("realm", p.realm.as_ref().map_or(true, |r| *r == self.realm)),
            (
                "author",
                v.signers().iter().any(|s| s.subject == self.author),
            ),
        ])
    }
}

impl SignedKind for Evidence {
    type Statement = TestExecution;
    /// The statement does contain the source commit of the tests, the number of runs and
    /// the policy. What counts is there, and `mas_trust::evaluate` judges it; these fields
    /// repeat what was asked for.
    const UNBOUND: &'static [&'static str] = &["tests_from", "role", "runs", "policy", "log"];
    fn envelope(&self) -> &DsseEnvelope {
        &self.envelope
    }
    fn mismatch(&self, v: &VerifiedStatement, p: &TestExecution) -> Option<&'static str> {
        let r = &self.request;
        let subject = match v.subject() {
            [one] => one.as_commit(),
            _ => None,
        };
        let kit_ok = match &r.kit {
            KitSelector::PreExisting => p.kit.oracle == OracleClass::PreExisting,
            KitSelector::Manifest(d) => *d == self.kit_manifest,
        };
        first([
            ("statement", self.statement == *v.digest()),
            ("realm", subject.is_some_and(|(realm, _)| realm == r.realm)),
            (
                "subject",
                subject.is_some_and(|(_, commit)| commit == r.subject.as_str()),
            ),
            ("phase", r.phase == p.phase),
            ("result", self.result == p.result),
            ("kit", kit_ok),
            ("kit_manifest", self.kit_manifest == p.kit.manifest_digest),
            ("base", r.base.as_str() == p.base.commit),
            ("fixture_commit", r.fixture == p.fixture),
            ("contract", r.contract == p.lineage.contract),
            ("target", r.target == p.lineage.target),
            (
                "obligation",
                r.obligation.as_ref() == p.discharges.as_ref().map(|d| &d.obligation),
            ),
        ])
    }
}
