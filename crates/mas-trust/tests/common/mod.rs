#![allow(dead_code)]
use chrono::{DateTime, TimeZone, Utc};
use mas_trust::*;

/// Identifies the space of all statements here, unless a test says otherwise.
pub const SPACE: &str = "space-1";

pub fn key(n: u8) -> KeyPair {
    KeyPair::from_seed([n; 32])
}
pub fn root() -> KeyPair {
    key(1)
}
pub fn runner() -> KeyPair {
    key(2)
}
pub fn runner2() -> KeyPair {
    key(3)
}
/// Owner of realm B.
pub fn owner_b() -> KeyPair {
    key(4)
}
/// Owner of realm C.
pub fn owner_c() -> KeyPair {
    key(5)
}
pub fn merge_b() -> KeyPair {
    key(6)
}
pub fn agent_bob() -> KeyPair {
    key(7)
}
/// A second key of the identity behind `runner()`.
pub fn runner_spare() -> KeyPair {
    key(8)
}

pub fn t(hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, hour, 0, 0).unwrap()
}

pub fn trust_policy() -> TrustPolicy {
    let k = |key: KeyPair, role, subject, realms: &[&str]| {
        TrustedKey::new(key.public(), role, subject, realms)
    };
    TrustPolicy {
        audience: Audience::new(SPACE),
        version: 1,
        trust_domain: "dev.example".into(),
        keys: vec![
            k(runner(), Role::Runner, "runner-1", &[]),
            k(runner2(), Role::Runner, "runner-2", &[]),
            k(runner_spare(), Role::Runner, "runner-1", &[]),
            k(owner_b(), Role::Owner, "bob", &["B"]),
            k(owner_c(), Role::Owner, "carol", &["C"]),
            k(merge_b(), Role::MergeActor, "merge-b", &["B"]),
            k(agent_bob(), Role::Agent, "bob", &[]),
        ],
        revoked: vec![],
    }
}

pub fn sign<P: Predicate>(predicate: P, key: &KeyPair) -> DsseEnvelope {
    sign_statement(&Statement::new(predicate).unwrap(), key).unwrap()
}

pub fn verifier_for(policy: TrustPolicy) -> Verifier {
    Verifier::new(root().public(), SPACE, &sign(policy, &root())).unwrap()
}

/// The verifier of a space with the same root and trusted keys as all others.
pub fn verifier_in(space: &str) -> Verifier {
    let mut policy = trust_policy();
    policy.audience = Audience::new(space);
    Verifier::new(root().public(), space, &sign(policy, &root())).unwrap()
}

pub fn verifier() -> Verifier {
    verifier_for(trust_policy())
}

/// A green run by runner-1: realm B, candidate `cand`, provider A at `prov`, old path off.
pub fn green() -> TestExecution {
    TestExecution {
        result: TestResult::Passed,
        audience: Audience::new(SPACE),
        runner: RunnerIdentity {
            identity: "runner-1".into(),
            trust_domain: "dev.example".into(),
        },
        phase: Phase::Green,
        kit: KitRef {
            manifest_digest: Digest::of_bytes("kit"),
            role: "consumer".into(),
            oracle: OracleClass::PreExisting,
            author: "runner-1".into(),
        },
        tests: TestsRef {
            tree_digest: Digest::of_bytes("tests"),
            source_commit: Some("base".into()),
        },
        fixture: Some(FixtureRun {
            realm: "A".into(),
            commit: "prov".into(),
            old_path: OnOff::Off,
        }),
        lineage: Lineage {
            contract: "orders".into(),
            target: "d1".into(),
        },
        discharges: Some(Discharges {
            obligation: "ob-1".into(),
            attempt: 1,
        }),
        base: BaseRef {
            commit: "base".into(),
        },
        runs: RunCounts { n: 2, passed: 2 },
        non_vacuity: NonVacuityCounts {
            declared: 2,
            executed: 2,
            skipped: 0,
        },
        passed_tests: vec!["t1".into(), "t2".into()],
        failed_tests: vec![],
        policy: None,
        log: LogRef { rev: 50 },
        started_at: t(9),
        finished_at: t(10),
    }
}

pub fn control() -> TestExecution {
    let mut e = green();
    e.phase = Phase::Control;
    e.result = TestResult::Failed;
    e.runs = RunCounts { n: 1, passed: 0 };
    e.passed_tests = vec!["t1".into()];
    e.failed_tests = vec!["t2".into()];
    e
}

pub fn regression() -> TestExecution {
    let mut e = green();
    e.phase = Phase::Regression;
    e.fixture.as_mut().unwrap().old_path = OnOff::On;
    e
}

pub fn run_envelope(realm: &str, commit: &str, e: TestExecution, key: &KeyPair) -> DsseEnvelope {
    sign_statement(&Statement::test_execution(realm, commit, e), key).unwrap()
}

/// Signs as the runner and verifies in the space the evidence is for, for use as evidence.
pub fn verified(realm: &str, commit: &str, e: TestExecution) -> VerifiedStatement {
    verifier_in(&e.audience.space_id.clone())
        .verify(
            &run_envelope(realm, commit, e, &runner()),
            Observed::default(),
        )
        .unwrap()
}

/// The policy of section 4.4, as JSON.
pub fn policy() -> Policy {
    serde_json::from_str(
        r#"{
        "audience": {"space_id": "space-1"}, "realm": "B", "version": 1,
        "signers": {"threshold": 1, "roles": ["runner"]},
        "require": [
          {"phase": "control", "oracle": ["pre-existing"], "subject": "base", "fixture_old_path": "off", "expect": "FAILED"},
          {"phase": "green", "oracle": ["pre-existing"], "subject": "candidate", "fixture_old_path": "off", "expect": "PASSED", "min_runs": 2},
          {"phase": "regression", "oracle": ["pre-existing"], "subject": "candidate", "fixture_old_path": "on", "expect": "PASSED"}
        ],
        "non_vacuity": {"max_skipped": 0, "require_declared_equals_executed": true},
        "independence": {"exclude_oracles": ["self"], "kit_author_ne_patch_author": true},
        "patch_from": ["bob"],
        "forbid_paths": ["tests/**"],
        "human_approval": "none"
    }"#,
    )
    .unwrap()
}

pub fn context() -> EvaluationContext {
    EvaluationContext {
        space_id: SPACE.into(),
        realm: "B".into(),
        role: TaskRole::Adapt,
        base: "base".into(),
        candidate: "cand".into(),
        patch_author: "bob".into(),
        obligation: Some("ob-1".into()),
        lineage: Lineage {
            contract: "orders".into(),
            target: "d1".into(),
        },
        fixture: Some(FixtureRef {
            realm: "A".into(),
            commit: "prov".into(),
        }),
        consumers: vec![],
    }
}

pub fn delegation() -> Delegation {
    Delegation {
        audience: Audience::new(SPACE),
        realm: "B".into(),
        grantee: "dave".into(),
        contract: "orders".into(),
        paths: vec!["src/**".into(), "Cargo.toml".into()],
        expires_at: t(12),
    }
}
