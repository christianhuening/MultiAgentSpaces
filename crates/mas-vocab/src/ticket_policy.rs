//! Which policies let work on tickets through (section 14.6).

use mas_trust::{OracleClass, Phase, Policy, Role, SubjectSelector, TaskRole, TestResult};

use crate::Field;

/// Whether tests and code for tickets can satisfy a policy at all. Otherwise says what is wrong
/// with it: then whatever agents do is for nothing, and only the realm's owner can change that.
pub fn takes_tickets(policy: &Policy) -> Result<(), String> {
    takes_tickets_for(policy, TaskRole::Test)?;
    takes_tickets_for(policy, TaskRole::Code)
}

/// The same for the patches of one ticket role.
///
/// The runner answers with the realm's own tests, and there is no provider. For both roles a line
/// has to say that the tests fail without the code, as nothing else would show that they ask for
/// anything, and for `code` another one that they pass with it.
pub fn takes_tickets_for(policy: &Policy, role: TaskRole) -> Result<(), String> {
    let signers = &policy.signers;
    if signers.threshold > 1 {
        // A request is consumed by the runner that answers it.
        return Err(format!(
            "the policy wants {} signers per line, but each request gets one answer",
            signers.threshold
        ));
    }
    if !signers.roles.contains(&Role::Runner) {
        return Err("the policy does not accept the signature of a runner".into());
    }
    let own = OracleClass::PreExisting;
    let excluded = policy.independence.exclude_oracles.contains(&own);
    let name = role.to_value().map_or_else(|e| e, |v| v.to_string());
    let (mut fails, mut passes) = (false, false);
    let lines = policy.require.iter().enumerate();
    for (i, line) in lines.filter(|(_, line)| line.applies(role)) {
        let why = if line.phase == Phase::ProviderVerify || line.fixture_old_path.is_some() {
            "a ticket has no provider"
        } else if line.kit.is_some() {
            "for a ticket only the realm's own tests are run"
        } else if role == TaskRole::Test && line.phase == Phase::Green {
            "nothing makes the tests pass as long as there is no code"
        } else if excluded || !line.oracle.contains(&own) {
            "the policy does not accept the oracle class pre-existing there"
        } else {
            ""
        };
        if !why.is_empty() {
            let phase = line.phase;
            return Err(format!(
                "line [{i}] ({phase:?}) for {name} cannot be answered: {why}"
            ));
        }
        let shows = (line.phase, line.expect, line.subject);
        fails |= shows == (Phase::Control, TestResult::Failed, SubjectSelector::Base);
        passes |= shows == (Phase::Green, TestResult::Passed, SubjectSelector::Candidate);
    }
    if !fails {
        return Err(format!(
            "no control line of the policy for {name} says that the tests have to fail at the \
             base, so nothing would show that they ask for anything"
        ));
    }
    if role == TaskRole::Code && !passes {
        return Err(format!(
            "no green line of the policy for {name} says that the tests have to pass with the code"
        ));
    }
    Ok(())
}

/// Whether the tests that a realm has stay as they are in work for tickets: the policy has the code
/// tested with those of the base as well. What is changed about them together with new tests would
/// be in the base of the next patch, so then a patch with tests may only add files.
pub fn keeps_tests(policy: &Policy) -> bool {
    let mut lines = policy.require.iter().filter(|l| l.applies(TaskRole::Code));
    let shows = (
        Phase::Regression,
        TestResult::Passed,
        SubjectSelector::Candidate,
    );
    lines.any(|l| (l.phase, l.expect, l.subject) == shows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mas_trust::{Audience, HumanApproval, Independence, OnOff, RequireLine, SignerRule};

    fn policy() -> Policy {
        let line = |phase, subject, expect, roles: &[TaskRole]| RequireLine {
            phase,
            oracle: vec![OracleClass::PreExisting],
            subject,
            fixture_old_path: None,
            expect,
            min_runs: 1,
            applies_to: Some(roles.to_vec()),
            kit: None,
        };
        let (base, candidate) = (SubjectSelector::Base, SubjectSelector::Candidate);
        let both = [TaskRole::Test, TaskRole::Code];
        Policy {
            audience: Audience::new("s"),
            realm: "r".into(),
            version: 1,
            signers: SignerRule::default(),
            require: vec![
                line(Phase::Control, base, TestResult::Failed, &both),
                line(Phase::Green, candidate, TestResult::Passed, &both[1..]),
                line(Phase::Regression, candidate, TestResult::Passed, &both[1..]),
            ],
            non_vacuity: Default::default(),
            independence: Independence::default(),
            patch_from: vec![],
            forbid_paths: vec![],
            human_approval: HumanApproval::None,
        }
    }

    #[test]
    fn a_policy_takes_tickets_if_anything_can_satisfy_it() {
        takes_tickets(&policy()).unwrap();
        // Their owner may let tickets change what the other tests say.
        let mut lax = policy();
        lax.require.pop();
        takes_tickets(&lax).unwrap();
        assert!(keeps_tests(&policy()) && !keeps_tests(&lax));
        // Such a line for contract changes says nothing about tickets.
        lax.require.push(RequireLine {
            applies_to: None,
            ..policy().require.remove(2)
        });
        assert!(!keeps_tests(&lax));
        // What is asked of a contract change is another matter.
        let mut strict = policy();
        strict.require.push(RequireLine {
            applies_to: None,
            fixture_old_path: Some(OnOff::Off),
            ..strict.require[1].clone()
        });
        takes_tickets(&strict).unwrap();
    }

    #[test]
    fn what_no_patch_for_a_ticket_can_satisfy_is_told() {
        type Edit = fn(&mut Policy);
        let edits: [(Edit, &str); 13] = [
            (|p| p.signers.threshold = 2, "2 signers"),
            (|p| p.signers.roles = vec![Role::Owner], "of a runner"),
            (
                |p| p.require[1].phase = Phase::ProviderVerify,
                "no provider",
            ),
            (
                |p| p.require[2].fixture_old_path = Some(OnOff::On),
                "no provider",
            ),
            (|p| p.require[0].applies_to = None, "for test says"),
            (
                |p| p.require[0].applies_to = Some(vec![TaskRole::Code]),
                "for test says",
            ),
            (
                |p| p.require[0].applies_to = Some(vec![TaskRole::Test]),
                "for code says",
            ),
            (|p| p.require[0].expect = TestResult::Passed, "have to fail"),
            (
                |p| p.require[0].subject = SubjectSelector::Candidate,
                "have to fail",
            ),
            (|p| p.require[1].applies_to = None, "have to pass"),
            (
                |p| p.require[1].applies_to = Some(vec![TaskRole::Test]),
                "there is no code",
            ),
            (
                |p| p.require[2].oracle = vec![OracleClass::Provider],
                "oracle class",
            ),
            (
                |p| p.independence.exclude_oracles = vec![OracleClass::PreExisting],
                "oracle class",
            ),
        ];
        for (i, (edit, says)) in edits.into_iter().enumerate() {
            let mut p = policy();
            edit(&mut p);
            let why = takes_tickets(&p).unwrap_err();
            assert!(why.contains(says), "{i}: {why}");
        }
    }
}
