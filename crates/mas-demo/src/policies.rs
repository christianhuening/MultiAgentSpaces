//! The realm policies and the evidence the change demands of the provider itself.

use mas_trust::{
    Audience, Digest, HumanApproval, Independence, NonVacuity, OnOff, OracleClass, Phase, Policy,
    RequireLine, SignerRule, SubjectSelector, TaskRole, TestResult,
};
use mas_vocab::kinds::ChangeRequire;
use mas_vocab::TestFiles;

use crate::DemoKits;

fn line(
    phase: Phase,
    subject: SubjectSelector,
    fixture_old_path: Option<OnOff>,
    expect: TestResult,
) -> RequireLine {
    RequireLine {
        phase,
        oracle: vec![OracleClass::PreExisting],
        subject,
        fixture_old_path,
        expect,
        min_runs: 1,
        applies_to: None,
        kit: None,
    }
}

fn policy(
    space_id: &str,
    realm: &str,
    owner: &str,
    tests: &TestFiles,
    require: Vec<RequireLine>,
) -> Policy {
    Policy {
        audience: Audience::new(space_id),
        realm: realm.into(),
        version: 1,
        signers: SignerRule::default(),
        require,
        non_vacuity: NonVacuity::default(),
        independence: Independence::default(),
        patch_from: vec![owner.into()],
        forbid_paths: tests.globs(),
        human_approval: HumanApproval::None,
    }
}

/// The policy of section 4.4.
pub(crate) fn consumer(space_id: &str, realm: &str, owner: &str, tests: &TestFiles) -> Policy {
    use SubjectSelector::{Base, Candidate};
    let (on, off) = (Some(OnOff::On), Some(OnOff::Off));
    let green = RequireLine {
        min_runs: 2,
        ..line(Phase::Green, Candidate, off, TestResult::Passed)
    };
    let require = vec![
        line(Phase::Control, Base, off, TestResult::Failed),
        green,
        line(Phase::Regression, Candidate, on, TestResult::Passed),
    ];
    policy(space_id, realm, owner, tests, require)
}

/// The provider's own tests for every patch, and its consumers' for the removal.
pub(crate) fn provider(space_id: &str, realm: &str, owner: &str, tests: &TestFiles) -> Policy {
    use SubjectSelector::Candidate;
    let consumers = RequireLine {
        applies_to: Some(vec![TaskRole::Contract]),
        ..line(Phase::ProviderVerify, Candidate, None, TestResult::Passed)
    };
    let require = vec![
        line(Phase::Regression, Candidate, None, TestResult::Passed),
        consumers,
    ];
    Policy {
        // The provider's kits and patches share an owner. Independence comes from the
        // consumers' runs.
        independence: Independence {
            kit_author_ne_patch_author: false,
            ..Independence::default()
        },
        ..policy(space_id, realm, owner, tests, require)
    }
}

/// Which provider kits the provider's own two patches must pass (README.md of the fixtures).
pub(crate) fn change_require(kits: &DemoKits) -> ChangeRequire {
    let pinned = |kit: &Digest, old_path| RequireLine {
        oracle: vec![OracleClass::Provider],
        kit: Some(kit.clone()),
        ..line(
            Phase::Green,
            SubjectSelector::Candidate,
            old_path,
            TestResult::Passed,
        )
    };
    ChangeRequire {
        expand: vec![
            pinned(&kits.v2.digest, Some(OnOff::On)),
            pinned(&kits.v2.digest, Some(OnOff::Off)),
            pinned(&kits.v1.digest, Some(OnOff::On)),
        ],
        contract: vec![pinned(&kits.qty_removed.digest, None)],
    }
}
