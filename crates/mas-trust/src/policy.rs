use crate::admission::glob_set;
use crate::digest::Digest;
use crate::error::TrustError;
use crate::statement::{Audience, OnOff, OracleClass, Phase, Role, TaskRole, TestResult};
use serde::{Deserialize, Serialize};

/// A realm owner's rules for admitting patches (section 4.4).
///
/// Everything but `audience`, `realm`, `version` and `require` may be omitted from JSON; the
/// defaults are the strict ones. Unknown fields are refused, so that a misspelt rule is
/// an error rather than a rule that silently does nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// The space the rules are for. In another one, the same owner may ask for more.
    pub audience: Audience,
    /// The realm.
    pub realm: String,
    /// Increases with every change.
    pub version: u64,
    /// Whose signatures count, and how many are needed.
    #[serde(default)]
    pub signers: SignerRule,
    /// Evidence needed; every applicable line must be satisfied.
    pub require: Vec<RequireLine>,
    /// Rules against empty test runs.
    #[serde(default)]
    pub non_vacuity: NonVacuity,
    /// Rules against authors judging themselves.
    #[serde(default)]
    pub independence: Independence,
    /// Persons who may offer patches; signed delegations extend this.
    #[serde(default)]
    pub patch_from: Vec<String>,
    /// Globs a patch may not touch.
    #[serde(default)]
    pub forbid_paths: Vec<String>,
    /// Whether a person must approve.
    #[serde(default)]
    pub human_approval: HumanApproval,
}

/// Signature threshold over roles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignerRule {
    /// Number of distinct signer identities needed per line.
    pub threshold: u32,
    /// Roles that count.
    pub roles: Vec<Role>,
}

impl Default for SignerRule {
    fn default() -> Self {
        SignerRule {
            threshold: 1,
            roles: vec![Role::Runner],
        }
    }
}

/// Which commit of the realm a line is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SubjectSelector {
    /// The commit the patch applies to.
    Base,
    /// The patched commit.
    Candidate,
}

/// One piece of evidence a policy asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequireLine {
    /// Phase the evidence must be from.
    pub phase: Phase,
    /// Acceptable oracle classes.
    pub oracle: Vec<OracleClass>,
    /// Commit that must have been tested. For `provider-verify` this selects the commit
    /// the fixture must be at, because there the tested commit is the consumer's.
    pub subject: SubjectSelector,
    /// Required setting of the provider's old path; omitted means any, or no fixture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixture_old_path: Option<OnOff>,
    /// Required result.
    pub expect: TestResult,
    /// Least number of repetitions.
    #[serde(default = "one")]
    pub min_runs: u32,
    /// Roles of work the line applies to; see [`RequireLine::applies`]. Lets a provider demand
    /// `provider-verify` of its `contract` patch only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applies_to: Option<Vec<TaskRole>>,
    /// Manifest digest of the one kit that will do; omitted means any kit of an accepted
    /// oracle class.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kit: Option<Digest>,
}

impl RequireLine {
    /// Why no policy may contain this line, if so.
    pub(crate) fn defect(&self) -> Option<&'static str> {
        if self.min_runs == 0 {
            Some("min_runs is zero")
        } else if self.oracle.is_empty() {
            Some("a require line accepts no oracle class")
        } else {
            None
        }
    }

    /// Whether the line is about patches of this role. One without `applies_to` is about all
    /// roles of a contract change, but about none for tickets, where `control` and `green` run
    /// other tests: those that come with the patch.
    pub fn applies(&self, role: TaskRole) -> bool {
        match &self.applies_to {
            Some(roles) => roles.contains(&role),
            None => !role.is_for_ticket(),
        }
    }

    /// Whether the line asks for tests that fail before the patch, which some other line
    /// must want to see pass with it.
    pub(crate) fn is_control(&self) -> bool {
        self.phase == Phase::Control && self.expect == TestResult::Failed
    }

    /// Whether the line asks for tests that pass with the patch.
    pub(crate) fn is_green(&self) -> bool {
        self.phase == Phase::Green
            && self.expect == TestResult::Passed
            && self.subject == SubjectSelector::Candidate
    }

    /// Whether one run could fit this line, another one `control`, and the two differ in
    /// nothing but the patch: same tests, same setting of the old path.
    pub(crate) fn may_answer(&self, control: &RequireLine) -> bool {
        fn compatible<T: PartialEq>(a: &Option<T>, b: &Option<T>) -> bool {
            a.is_none() || b.is_none() || a == b
        }
        self.is_green()
            && compatible(&self.fixture_old_path, &control.fixture_old_path)
            && compatible(&self.kit, &control.kit)
            && self.oracle.iter().any(|o| control.oracle.contains(o))
    }
}

fn one() -> u32 {
    1
}

/// Limits on tests that were declared but did not run. At least one test must have been
/// executed whatever this says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct NonVacuity {
    /// Most tests that may have been skipped.
    pub max_skipped: u32,
    /// Whether every declared test must have been executed.
    pub require_declared_equals_executed: bool,
}

impl Default for NonVacuity {
    fn default() -> Self {
        NonVacuity {
            max_skipped: 0,
            require_declared_equals_executed: true,
        }
    }
}

/// Separation between the author of a patch and the author of its tests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Independence {
    /// Oracle classes never accepted, even if a line lists them.
    pub exclude_oracles: Vec<OracleClass>,
    /// Whether the kit's author must be somebody else than the patch's author.
    pub kit_author_ne_patch_author: bool,
}

impl Default for Independence {
    fn default() -> Self {
        Independence {
            exclude_oracles: vec![OracleClass::SelfAuthored],
            kit_author_ne_patch_author: true,
        }
    }
}

/// Human approval rule. v0.1 defines no approval statement, so `none` is the only value;
/// anything else is refused when the policy is parsed instead of being ignored.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HumanApproval {
    /// No person is asked.
    #[default]
    None,
}

impl Policy {
    /// Digest of the policy's canonical JSON, with defaults filled in.
    pub fn digest(&self) -> Result<Digest, TrustError> {
        Digest::of_json(self)
    }

    /// Refuses policies that would admit anything or that contain rules that can never
    /// take effect, and those by which patches of some role could never land because a
    /// `control` line applies to them that no `green` line can answer: one that asks for a
    /// pass on the candidate and leaves room for the same kit and the same setting of the
    /// old path. Patches of role `test` need no such line, as nothing makes their tests pass
    /// yet.
    pub fn validate(&self) -> Result<(), TrustError> {
        let bad = |why: &str| {
            Err(TrustError::Invalid {
                what: "policy",
                why: why.into(),
            })
        };
        if self.realm.is_empty() {
            return bad("realm is empty");
        }
        if self.require.is_empty() {
            return bad("no evidence is required");
        }
        if self.signers.threshold == 0 {
            return bad("signer threshold is zero");
        }
        if self.signers.roles.is_empty() {
            return bad("no signer roles are accepted");
        }
        if let Some(why) = self.require.iter().find_map(RequireLine::defect) {
            return bad(why);
        }
        for role in TaskRole::ALL.into_iter().filter(|r| *r != TaskRole::Test) {
            let lines = || self.require.iter().filter(|l| l.applies(role));
            let answered = |control: &RequireLine| lines().any(|l| l.may_answer(control));
            if lines().any(|l| l.is_control() && !answered(l)) {
                return bad("a control line has no green line to answer it");
            }
        }
        glob_set(&self.forbid_paths, true).map(|_| ())
    }
}
