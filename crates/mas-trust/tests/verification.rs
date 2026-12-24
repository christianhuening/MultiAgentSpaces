//! From envelope to verified statement: signatures, roles, expiry, revocation, root.
mod common;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use common::*;
use mas_trust::*;

fn rejection(result: Result<VerifiedStatement, TrustError>) -> SignatureRejection {
    match result {
        Err(TrustError::NoAcceptableSignature(mut r)) if r.len() == 1 => r.remove(0).1,
        other => panic!("expected one rejected signature, got {other:?}"),
    }
}

fn kit(oracle: OracleClass) -> KitManifest {
    KitManifest {
        name: "orders".into(),
        role: "consumer".into(),
        realm: (oracle == OracleClass::Provider).then(|| "B".into()),
        oracle,
        framework: "pytest".into(),
        test_dir: "tests".into(),
        tree_digest: Digest::of_bytes("tree"),
        declared_tests: vec!["t1".into()],
        network: "none".into(),
    }
}

fn patch() -> Patch {
    Patch {
        realm: "B".into(),
        base: "base".into(),
        diff: Digest::of_bytes("diff"),
        task: "task-1".into(),
        author: "bob".into(),
    }
}

fn round_trip<P: Predicate + PartialEq + std::fmt::Debug>(p: P, key: &KeyPair) {
    let env = sign(p.clone(), key);
    // Also through the wire format.
    let env: DsseEnvelope = serde_json::from_str(&serde_json::to_string(&env).unwrap()).unwrap();
    let v = verifier().verify(&env, Observed::default()).unwrap();
    assert_eq!(v.get::<P>(), Some(&p));
    assert_eq!(v.predicate().predicate_type(), P::TYPE);
    assert_eq!(v.digest(), &env.statement_digest().unwrap());
    assert_eq!(v.signers()[0].key_id, key.key_id());
}

#[test]
fn every_predicate_round_trips() {
    assert_eq!(verifier().trust_policy(), &trust_policy());
    round_trip(kit(OracleClass::Independent), &agent_bob());
    round_trip(kit(OracleClass::PreExisting), &runner());
    round_trip(kit(OracleClass::Provider), &owner_b());
    round_trip(policy(), &owner_b());
    round_trip(delegation(), &owner_b());
    round_trip(patch(), &agent_bob());
    let v = verified("B", "cand", green());
    assert_eq!(v.get::<TestExecution>(), Some(&green()));
    assert_eq!(v.subject(), [Subject::commit("B", "cand")]);

    let (p, c) = (policy(), context());
    let eval = evaluate(&p, &c, &[]);
    round_trip(
        verdict_statement(&p, &c, &eval).unwrap().predicate,
        &merge_b(),
    );
    round_trip(
        merge_record_statement(&c, "refs/heads/main")
            .unwrap()
            .predicate,
        &merge_b(),
    );
}

#[test]
fn statement_has_the_specified_shape() {
    let env = run_envelope("B", "cand", green(), &runner());
    assert_eq!(env.payload_type, "application/vnd.in-toto+json");
    let v: serde_json::Value = serde_json::from_slice(&env.payload_bytes().unwrap()).unwrap();
    assert_eq!(v["_type"], "https://in-toto.io/Statement/v1");
    assert_eq!(v["predicateType"], "urn:mas:test-execution:v0.1");
    assert_eq!(
        v["subject"],
        serde_json::json!([{"name": "git+B", "digest": {"gitCommit": "cand"}}])
    );
    let p = &v["predicate"];
    assert_eq!(p["result"], "PASSED");
    assert_eq!(p["kit"]["oracle"], "pre-existing");
    assert_eq!(p["fixture"]["old_path"], "off");
    assert_eq!(p["policy"], serde_json::Value::Null);
    let mut keys: Vec<_> = p.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "audience",
            "base",
            "discharges",
            "failed_tests",
            "finished_at",
            "fixture",
            "kit",
            "lineage",
            "log",
            "non_vacuity",
            "passed_tests",
            "phase",
            "policy",
            "result",
            "runner",
            "runs",
            "started_at",
            "tests"
        ]
    );
}

#[test]
fn tampering_is_rejected() {
    let good = run_envelope("B", "cand", control(), &runner());
    let v = verifier();

    let mut env = good.clone();
    let text = String::from_utf8(env.payload_bytes().unwrap()).unwrap();
    env.payload = STANDARD.encode(text.replace("\"cand\"", "\"evil\""));
    assert_ne!(env.payload, good.payload);
    assert_eq!(
        rejection(v.verify(&env, Observed::default())),
        SignatureRejection::BadSignature
    );

    let mut env = good.clone();
    env.payload_type = "application/json".into();
    assert!(matches!(
        v.verify(&env, Observed::default()),
        Err(TrustError::PayloadType(_))
    ));
    // The type is authenticated, not only compared.
    assert!(good.is_signed_by(&runner().public()));
    assert!(!env.is_signed_by(&runner().public()));

    let mut env = good.clone();
    let mut sig = STANDARD.decode(&env.signatures[0].sig).unwrap();
    sig[5] ^= 1;
    env.signatures[0].sig = STANDARD.encode(sig);
    assert_eq!(
        rejection(v.verify(&env, Observed::default())),
        SignatureRejection::BadSignature
    );

    for garbage in ["", "!!!", "AAAA"] {
        let mut env = good.clone();
        env.signatures[0].sig = garbage.into();
        assert_eq!(
            rejection(v.verify(&env, Observed::default())),
            SignatureRejection::BadSignature
        );
    }

    // Another trusted key's id on the same signature.
    let mut env = good.clone();
    env.signatures[0].keyid = runner2().key_id();
    assert_eq!(
        rejection(v.verify(&env, Observed::default())),
        SignatureRejection::BadSignature
    );

    let mut env = good;
    env.signatures.clear();
    assert!(matches!(
        v.verify(&env, Observed::default()),
        Err(TrustError::NoAcceptableSignature(r)) if r.is_empty()
    ));
}

#[test]
fn malformed_payloads_are_errors_even_when_signed() {
    let signed = |payload: &str| {
        let mut e = DsseEnvelope::unsigned(IN_TOTO_PAYLOAD_TYPE, payload.as_bytes());
        e.add_signature(&runner()).unwrap();
        verifier().verify(&e, Observed::default()).unwrap_err()
    };
    let good = Statement::test_execution("B", "cand", green())
        .payload()
        .unwrap();
    let good = String::from_utf8(good).unwrap();

    assert!(matches!(signed("not json"), TrustError::Json(_)));
    assert!(matches!(signed("{}"), TrustError::Json(_)));
    assert!(matches!(
        signed(&format!("{good} ")),
        TrustError::NonCanonicalPayload
    ));
    // Duplicate member: two readers could see two different results.
    assert!(matches!(
        signed(&good.replace(
            "\"result\":\"PASSED\"",
            "\"result\":\"FAILED\",\"result\":\"PASSED\""
        )),
        TrustError::NonCanonicalPayload
    ));
    assert!(matches!(
        signed(&good.replace("Statement/v1", "Statement/v0")),
        TrustError::StatementType(_)
    ));
    assert!(matches!(
        signed(&good.replace("test-execution:v0.1", "test-execution:v9")),
        TrustError::PredicateType(_)
    ));
    assert!(matches!(
        signed(&good.replace("git+B", "B")),
        TrustError::SubjectMismatch
    ));
    let mut env = DsseEnvelope::unsigned(IN_TOTO_PAYLOAD_TYPE, b"");
    env.payload = "%%%".into();
    assert!(matches!(
        verifier().verify(&env, Observed::default()),
        Err(TrustError::PayloadEncoding)
    ));
}

#[test]
fn subject_must_agree_with_the_predicate() {
    let c = context();
    let mut st = merge_record_statement(&c, "refs/heads/main").unwrap();
    st.subject = vec![Subject::commit("B", "other")];
    assert!(matches!(
        sign_statement(&st, &merge_b()),
        Err(TrustError::SubjectMismatch)
    ));
    // And again on verification, for signers that do not use this crate.
    let mut env = DsseEnvelope::unsigned(IN_TOTO_PAYLOAD_TYPE, &st.payload().unwrap());
    env.add_signature(&merge_b()).unwrap();
    assert!(matches!(
        verifier().verify(&env, Observed::default()),
        Err(TrustError::SubjectMismatch)
    ));
}

#[test]
fn only_a_runner_yields_test_execution_evidence() {
    for (key, role) in [
        (agent_bob(), Role::Agent),
        (owner_b(), Role::Owner),
        (merge_b(), Role::MergeActor),
    ] {
        let env = run_envelope("B", "cand", green(), &key);
        assert_eq!(
            rejection(verifier().verify(&env, Observed::default())),
            SignatureRejection::RoleNotAllowed(role)
        );
    }
}

#[test]
fn wrong_roles_for_the_other_predicates() {
    let v = verifier();
    let role_of = |env| match rejection(v.verify(&env, Observed::default())) {
        SignatureRejection::RoleNotAllowed(r) => r,
        other => panic!("{other:?}"),
    };
    assert_eq!(role_of(sign(policy(), &agent_bob())), Role::Agent);
    assert_eq!(role_of(sign(policy(), &merge_b())), Role::MergeActor);
    assert_eq!(role_of(sign(delegation(), &agent_bob())), Role::Agent);
    assert_eq!(role_of(sign(patch(), &runner())), Role::Runner);
    let pre_existing = sign(kit(OracleClass::PreExisting), &agent_bob());
    assert_eq!(role_of(pre_existing), Role::Agent);
    let independent = sign(kit(OracleClass::Independent), &runner());
    assert_eq!(role_of(independent), Role::Runner);
    let record = merge_record_statement(&context(), "r").unwrap().predicate;
    assert_eq!(role_of(sign(record, &runner())), Role::Runner);
}

#[test]
fn owners_and_merge_actors_speak_only_for_their_realms() {
    let denied = SignatureRejection::RealmNotAuthorized("B".into());
    let v = verifier();
    assert_eq!(
        rejection(v.verify(&sign(policy(), &owner_c()), Observed::default())),
        denied
    );
    assert_eq!(
        rejection(v.verify(&sign(delegation(), &owner_c()), Observed::default())),
        denied
    );
    let mut c = context();
    c.realm = "C".into();
    let record = merge_record_statement(&c, "r").unwrap().predicate;
    assert_eq!(
        rejection(v.verify(&sign(record, &merge_b()), Observed::default())),
        SignatureRejection::RealmNotAuthorized("C".into())
    );
}

#[test]
fn unknown_key_is_rejected() {
    let env = run_envelope("B", "cand", green(), &key(99));
    assert_eq!(
        rejection(verifier().verify(&env, Observed::default())),
        SignatureRejection::UnknownKey
    );
}

#[test]
fn claimed_identities_must_belong_to_a_signer() {
    let mut p = patch();
    p.author = "alice".into();
    assert!(matches!(
        verifier().verify(&sign(p, &agent_bob()), Observed::default()),
        Err(TrustError::IdentityMismatch { claimed }) if claimed == "alice"
    ));
    let env = run_envelope("B", "cand", green(), &runner2());
    assert!(matches!(
        verifier().verify(&env, Observed::default()),
        Err(TrustError::IdentityMismatch { .. })
    ));
    let mut e = green();
    e.runner.trust_domain = "elsewhere".into();
    assert!(matches!(
        verifier().verify(
            &run_envelope("B", "cand", e, &runner()),
            Observed::default()
        ),
        Err(TrustError::TrustDomain(_))
    ));
}

/// A policy that cannot be followed still is the one its owner wants, unlike one that
/// somebody else has signed.
#[test]
fn the_version_of_a_refused_policy_is_its_owners_word() {
    let sealed = |predicate: serde_json::Value, key: &KeyPair| {
        let statement = serde_json::json!({
            "_type": STATEMENT_TYPE,
            "subject": [],
            "predicateType": <Policy as Predicate>::TYPE,
            "predicate": predicate,
        });
        let payload = canonical_json(&statement).unwrap();
        let mut envelope = DsseEnvelope::unsigned(IN_TOTO_PAYLOAD_TYPE, &payload);
        envelope.add_signature(key).unwrap();
        envelope
    };
    let v = verifier();
    let known = Observed::at(10, t(1));
    let mut unusable = serde_json::to_value(policy()).unwrap();
    unusable["version"] = 7.into();
    unusable["require"].as_array_mut().unwrap().remove(1);
    let mut unknown = unusable.clone();
    unknown["quorum"] = 2.into();
    // Of an older make, or for a space that cannot be told.
    let mut nowhere = unknown.clone();
    nowhere.as_object_mut().unwrap().remove("audience");
    let mut unclear = unknown.clone();
    unclear["audience"] = "space-2".into();
    for predicate in [&unusable, &unknown, &nowhere, &unclear] {
        let envelope = sealed(predicate.clone(), &owner_b());
        assert!(v.verify(&envelope, known).is_err());
        assert_eq!(v.policy_version(&envelope, "B", known), Some(7));
        let elsewhere = verifier_in("space-2").policy_version(&envelope, "B", known);
        let names_a_space = predicate["audience"]["space_id"].is_string();
        assert_eq!(elsewhere, (!names_a_space).then_some(7));
        assert_eq!(v.policy_version(&envelope, "C", known), None);
        for key in [owner_c(), merge_b(), runner(), agent_bob(), key(99)] {
            let envelope = sealed(predicate.clone(), &key);
            assert_eq!(v.policy_version(&envelope, "B", known), None);
        }
    }
    let good = sign(policy(), &owner_b());
    assert_eq!(v.policy_version(&good, "B", known), Some(1));
    // What the owner wants elsewhere does not stop the realm here.
    let elsewhere = verifier_in("space-2");
    assert_eq!(elsewhere.policy_version(&good, "B", known), None);

    // Not a version, not a policy, not what was signed, not signed by then.
    unusable["version"] = "7".into();
    let envelope = sealed(unusable, &owner_b());
    assert_eq!(v.policy_version(&envelope, "B", known), None);
    let other = sign(delegation(), &owner_b());
    assert_eq!(v.policy_version(&other, "B", known), None);
    let mut forged = sealed(unknown, &owner_b());
    forged.payload = good.payload.clone();
    assert_eq!(v.policy_version(&forged, "B", known), None);
    let mut trust = trust_policy();
    trust.revoked.push(Revocation {
        key_id: owner_b().key_id(),
        distrust_from_rev: 10,
    });
    let v = verifier_for(trust);
    let earlier = Observed::at(9, t(1));
    assert_eq!(v.policy_version(&good, "B", earlier), Some(1));
    assert_eq!(v.policy_version(&good, "B", known), None);
}

/// Two spaces with the same root key and the same keys, as `mas init --root-key` makes them.
#[test]
fn a_statement_holds_only_in_the_space_it_was_made_for() {
    let (p, c) = (policy(), context());
    let verdict = verdict_statement(&p, &c, &evaluate(&p, &c, &[])).unwrap();
    let merge_record = merge_record_statement(&c, "refs/heads/main").unwrap();
    let bound = [
        run_envelope("B", "cand", green(), &runner()),
        sign(policy(), &owner_b()),
        sign(delegation(), &owner_b()),
        sign(verdict.predicate, &merge_b()),
        sign(merge_record.predicate, &merge_b()),
    ];
    let here = verifier();
    let mut there = verifier_in("space-2");
    let mut newer = trust_policy();
    newer.audience = Audience::new("space-2");
    newer.version = 2;
    for _ in 0..2 {
        for envelope in &bound {
            here.verify(envelope, Observed::default()).unwrap();
            let refused = there.verify(envelope, Observed::default()).unwrap_err();
            assert!(matches!(refused, TrustError::Audience { .. }), "{refused}");
            assert_eq!(
                refused.to_string(),
                "statement was made for space \"space-1\", this is space \"space-2\""
            );
        }
        // Another trust policy does not make another space.
        there
            .update(&sign(newer.clone(), &root()), Observed::default())
            .unwrap();
    }
    // What nobody has signed is refused for that, whatever space it names.
    let mut forged = bound[1].clone();
    forged.signatures.clear();
    forged.add_signature(&key(99)).unwrap();
    assert_eq!(
        rejection(there.verify(&forged, Observed::default())),
        SignatureRejection::UnknownKey
    );
    // These hold wherever their signers are trusted.
    for envelope in [
        sign(kit(OracleClass::Provider), &owner_b()),
        sign(patch(), &agent_bob()),
    ] {
        there.verify(&envelope, Observed::default()).unwrap();
    }
}

#[test]
fn what_is_bound_to_a_space_has_to_name_one() {
    let refused = |payload: &serde_json::Value, key: &KeyPair| {
        let payload = canonical_json(payload).unwrap();
        let mut envelope = DsseEnvelope::unsigned(IN_TOTO_PAYLOAD_TYPE, &payload);
        envelope.add_signature(key).unwrap();
        verifier()
            .verify(&envelope, Observed::default())
            .unwrap_err()
    };
    let (p, c) = (policy(), context());
    let verdict = verdict_statement(&p, &c, &evaluate(&p, &c, &[])).unwrap();
    let merge_record = merge_record_statement(&c, "refs/heads/main").unwrap();
    for (payload, key) in [
        (Statement::new(p).unwrap().payload(), owner_b()),
        (Statement::new(delegation()).unwrap().payload(), owner_b()),
        (verdict.payload(), merge_b()),
        (merge_record.payload(), merge_b()),
    ] {
        let mut statement: serde_json::Value = serde_json::from_slice(&payload.unwrap()).unwrap();
        statement["predicate"]["audience"]["space_id"] = " ".into();
        let why = refused(&statement, &key).to_string();
        assert_eq!(why, "invalid audience: space_id is empty");
        let predicate = statement["predicate"].as_object_mut().unwrap();
        predicate.remove("audience").unwrap();
        let why = refused(&statement, &key).to_string();
        assert!(why.contains("missing field `audience`"), "{why}");
    }
    let mut blank = policy();
    blank.audience = Audience::new("");
    let statement = Statement::new(blank).unwrap();
    assert!(sign_statement(&statement, &owner_b()).is_err());
}

#[test]
fn unacceptable_co_signatures_are_dropped() {
    let mut env = run_envelope("B", "cand", green(), &runner());
    env.add_signature(&agent_bob()).unwrap();
    env.add_signature(&key(99)).unwrap();
    env.add_signature(&runner2()).unwrap();
    // The same signature twice is one signer.
    env.signatures.push(env.signatures[0].clone());
    let v = verifier().verify(&env, Observed::default()).unwrap();
    let who: Vec<_> = v.signers().iter().map(|s| s.subject.as_str()).collect();
    assert_eq!(who, ["runner-1", "runner-2"]);
}

#[test]
fn revocation_takes_effect_at_its_revision() {
    let mut tp = trust_policy();
    for key in [runner(), owner_b()] {
        tp.revoked.push(Revocation {
            key_id: key.key_id(),
            distrust_from_rev: 100,
        });
    }
    let v = verifier_for(tp);
    let at = |stated, observed| {
        let mut e = green();
        e.log.rev = stated;
        v.verify(
            &run_envelope("B", "cand", e, &runner()),
            Observed {
                rev: observed,
                time: None,
            },
        )
    };
    // The signer chooses the stated revision, so it proves nothing by itself.
    assert_eq!(rejection(at(0, None)), SignatureRejection::RevisionUnknown);
    assert!(at(99, Some(99)).is_ok());
    let revoked = |rev| SignatureRejection::Revoked {
        distrust_from_rev: 100,
        rev,
    };
    assert_eq!(rejection(at(100, None)), revoked(100));
    // Backdating does not help once the hub has seen the statement later.
    assert_eq!(rejection(at(5, Some(150))), revoked(150));

    // A statement without a revision of its own depends on the observed one.
    let env = sign(policy(), &owner_b());
    assert!(v.verify(&env, Observed::at(99, t(1))).is_ok());
    assert_eq!(
        rejection(v.verify(&env, Observed::at(100, t(1)))),
        revoked(100)
    );
    assert_eq!(
        rejection(v.verify(&env, Observed::default())),
        SignatureRejection::RevisionUnknown
    );
}

#[test]
fn expired_key_is_rejected() {
    let mut tp = trust_policy();
    for key in &mut tp.keys {
        key.not_after = Some(t(10));
    }
    let v = verifier_for(tp);
    let finished = |hour, observed| {
        let mut e = green();
        e.finished_at = t(hour);
        v.verify(
            &run_envelope("B", "cand", e, &runner()),
            Observed {
                rev: None,
                time: observed,
            },
        )
    };
    assert!(finished(10, Some(t(10))).is_ok());
    assert_eq!(
        rejection(finished(11, Some(t(10)))),
        SignatureRejection::Expired
    );
    // Backdating does not help, whether or not the hub's time is passed.
    assert_eq!(
        rejection(finished(1, Some(t(11)))),
        SignatureRejection::Expired
    );
    assert_eq!(
        rejection(finished(1, None)),
        SignatureRejection::TimeUnknown
    );
    let env = sign(patch(), &agent_bob());
    assert!(v.verify(&env, Observed::at(1, t(10))).is_ok());
    assert_eq!(
        rejection(v.verify(&env, Observed::at(1, t(11)))),
        SignatureRejection::Expired
    );
    assert_eq!(
        rejection(v.verify(&env, Observed::default())),
        SignatureRejection::TimeUnknown
    );
}

#[test]
fn trust_policy_must_be_signed_by_the_pinned_root() {
    let new = |env: &DsseEnvelope| Verifier::new(root().public(), SPACE, env);
    assert!(matches!(
        new(&sign(trust_policy(), &key(99))),
        Err(TrustError::NotSignedByRoot)
    ));
    // Relabelling the signature with the root's id does not help.
    let mut env = sign(trust_policy(), &key(99));
    env.signatures[0].keyid = root().key_id();
    assert!(matches!(new(&env), Err(TrustError::NotSignedByRoot)));
    // Nor does something else the root signed.
    assert!(matches!(
        new(&sign(policy(), &root())),
        Err(TrustError::PredicateType(_))
    ));
    // Trust policies do not enter as ordinary statements.
    assert!(matches!(
        verifier().verify(&sign(trust_policy(), &root()), Observed::default()),
        Err(TrustError::PredicateType(_))
    ));
}

#[test]
fn trust_policy_updates_only_go_forward() {
    let mut v = verifier();
    let version = |n, domain: &str| {
        let mut tp = trust_policy();
        tp.version = n;
        tp.trust_domain = domain.into();
        sign(tp, &root())
    };
    let seen = Observed::default();
    v.update(&version(2, "dev.example"), seen).unwrap();
    v.update(&version(2, "dev.example"), seen).unwrap();
    for stale in [version(1, "dev.example"), version(2, "other")] {
        assert!(matches!(
            v.update(&stale, seen),
            Err(TrustError::TrustPolicyRollback { current: 2, .. })
        ));
    }
    let mut tp = trust_policy();
    tp.version = 3;
    assert!(matches!(
        v.update(&sign(tp, &key(99)), seen),
        Err(TrustError::NotSignedByRoot)
    ));
    assert_eq!(v.trust_policy().version, 2);
}

/// In whichever order the versions are read, and whichever of them are out of date by then.
#[test]
fn it_is_known_since_when_a_key_counts_and_since_when_it_does_not() {
    let next = key(9);
    let mut second = trust_policy();
    second.version = 2;
    let of_merge_b = second.keys.iter().find(|k| k.subject == "merge-b");
    let successor = TrustedKey {
        key_id: next.key_id(),
        public: next.public(),
        ..of_merge_b.unwrap().clone()
    };
    second.keys.push(successor);
    second.revoked.push(Revocation {
        key_id: merge_b().key_id(),
        distrust_from_rev: 20,
    });
    let mut third = second.clone();
    third.version = 3;
    let versions = [(trust_policy(), 3), (second, 30), (third, 40)];
    let versions = versions.map(|(policy, rev)| (sign(policy, &root()), rev));
    for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
        let mut v = Verifier::new(root().public(), SPACE, &versions[order[0]].0).unwrap();
        // Nobody has said yet.
        assert_eq!(v.known_since(&next.key_id()), 0);
        assert_eq!(v.revoked_since(&merge_b().key_id()), None);
        for i in order {
            let (envelope, rev) = &versions[i];
            // Refused if there was a newer one, but heard.
            let _ = v.update(envelope, Observed::at(*rev, t(1)));
        }
        assert_eq!(v.trust_policy().version, 3);
        let known = [merge_b(), next.clone()].map(|k| v.known_since(&k.key_id()));
        assert_eq!(known, [3, 30]);
        let revoked = [merge_b(), next.clone()].map(|k| v.revoked_since(&k.key_id()));
        assert_eq!(revoked, [Some(30), None]);
    }

    // What the root did not sign teaches nothing.
    let mut v = verifier();
    let forged = sign(trust_policy(), &key(99));
    v.update(&forged, Observed::at(1, t(1))).unwrap_err();
    v.update(&versions[0].0, Observed::at(5, t(1))).unwrap();
    assert_eq!(v.known_since(&merge_b().key_id()), 5);
}

/// Whoever may put up trust policies in one space cannot bring those of another into force
/// there, with whose keys everything could be signed. Nor can its own be taken for that.
#[test]
fn a_trust_policy_holds_only_in_the_space_it_was_made_for() {
    let mut other = trust_policy();
    other.audience = Audience::new("space-2");
    other.version = 9;
    other.keys.remove(0);
    let other = sign(other, &root());
    let mut v = verifier();
    for refused in [
        Verifier::new(root().public(), SPACE, &other).map(drop),
        v.update(&other, Observed::default()),
    ] {
        let why = refused.unwrap_err().to_string();
        let expected = "statement was made for space \"space-2\", this is space \"space-1\"";
        assert_eq!(why, expected);
    }
    assert_eq!(v.trust_policy(), &trust_policy());
    let ours = run_envelope("B", "cand", green(), &runner());
    v.verify(&ours, Observed::default()).unwrap();

    // One that names none, as they all did once.
    let payload = Statement::new(trust_policy()).unwrap().payload().unwrap();
    let mut statement: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    let predicate = statement["predicate"].as_object_mut().unwrap();
    predicate.remove("audience").unwrap();
    let payload = canonical_json(&statement).unwrap();
    let mut nowhere = DsseEnvelope::unsigned(IN_TOTO_PAYLOAD_TYPE, &payload);
    nowhere.add_signature(&root()).unwrap();
    let why = v.update(&nowhere, Observed::default()).unwrap_err();
    let why = why.to_string();
    assert!(why.contains("missing field `audience`"), "{why}");
}

#[test]
fn inconsistent_trust_policies_are_refused() {
    let bad = |change: fn(&mut TrustPolicy)| {
        let mut tp = trust_policy();
        change(&mut tp);
        let st = Statement::new(tp).unwrap();
        assert!(matches!(
            sign_statement(&st, &root()),
            Err(TrustError::Invalid { .. })
        ));
    };
    bad(|tp| tp.keys[0].key_id = tp.keys[1].key_id.clone());
    // One key, two roles.
    bad(|tp| {
        let mut twin = tp.keys[6].clone();
        twin.role = Role::Runner;
        tp.keys.push(twin);
    });
    bad(|tp| tp.keys[3].realms.clear());
    bad(|tp| tp.keys[0].realms.push("B".into()));
    bad(|tp| tp.keys[0].subject.clear());
}

#[test]
fn earliest_of_several_revocations_applies() {
    let mut tp = trust_policy();
    for rev in [200, 100, 300] {
        tp.revoked.push(Revocation {
            key_id: runner().key_id(),
            distrust_from_rev: rev,
        });
    }
    let v = verifier_for(tp);
    let env = run_envelope("B", "cand", green(), &runner());
    assert!(v.verify(&env, Observed::at(99, t(1))).is_ok());
    assert_eq!(
        rejection(v.verify(&env, Observed::at(150, t(1)))),
        SignatureRejection::Revoked {
            distrust_from_rev: 100,
            rev: 150
        }
    );
}

#[test]
fn provider_kits_need_an_owner_of_the_named_realm() {
    let v = verifier();
    let verify = |key: &KeyPair| {
        let env = sign(kit(OracleClass::Provider), key);
        v.verify(&env, Observed::default())
    };
    assert!(verify(&owner_b()).is_ok());
    assert_eq!(
        rejection(verify(&agent_bob())),
        SignatureRejection::RoleNotAllowed(Role::Agent)
    );
    assert_eq!(
        rejection(verify(&owner_c())),
        SignatureRejection::RealmNotAuthorized("B".into())
    );

    let refused = |oracle, realm: Option<&str>| {
        let mut k = kit(oracle);
        k.realm = realm.map(str::to_owned);
        let st = Statement::new(k).unwrap();
        matches!(
            sign_statement(&st, &owner_b()),
            Err(TrustError::Invalid { .. })
        )
    };
    assert!(refused(OracleClass::Provider, None));
    assert!(refused(OracleClass::Provider, Some("")));
    // A realm nobody would check is not carried along as if it had been.
    assert!(refused(OracleClass::Independent, Some("B")));
}

#[test]
fn revocations_must_name_a_listed_key() {
    let id = runner().key_id().to_string();
    let hex = id.strip_prefix("ed25519:").unwrap();
    assert!(serde_json::from_value::<KeyId>(id.clone().into()).is_ok());
    for bad in [
        hex.to_uppercase(),
        hex.to_owned(),
        format!("ed25519:{}", hex.to_uppercase()),
        format!("ed25519:{}", &hex[1..]),
        format!("{id}0"),
        String::new(),
    ] {
        assert!(
            serde_json::from_value::<KeyId>(bad.clone().into()).is_err(),
            "{bad:?}"
        );
    }
    // Well-formed, but a typo all the same.
    let mut tp = trust_policy();
    tp.revoked.push(Revocation {
        key_id: key(99).key_id(),
        distrust_from_rev: 1,
    });
    let st = Statement::new(tp).unwrap();
    assert!(matches!(
        sign_statement(&st, &root()),
        Err(TrustError::Invalid { .. })
    ));
}

#[test]
fn test_executions_must_say_who_what_and_where() {
    let blank: [fn(&mut TestExecution); 11] = [
        |e| e.kit.author.clear(),
        |e| e.runner.identity.clear(),
        |e| e.audience.space_id.clear(),
        |e| e.base.commit.clear(),
        |e| e.tests.source_commit = Some(String::new()),
        // The tests of the realm come from a commit, those of a published kit do not.
        |e| e.tests.source_commit = None,
        |e| e.kit.oracle = OracleClass::Provider,
        |e| e.fixture.as_mut().unwrap().realm.clear(),
        |e| e.fixture.as_mut().unwrap().commit.clear(),
        |e| e.discharges.as_mut().unwrap().obligation.clear(),
        |e| e.kit.author = " ".into(),
    ];
    for (i, change) in blank.iter().enumerate() {
        let mut e = green();
        change(&mut e);
        let st = Statement::test_execution("B", "cand", e);
        assert!(
            matches!(
                sign_statement(&st, &runner()),
                Err(TrustError::Invalid { .. })
            ),
            "{i}"
        );
        // Also from a runner that signs without this crate.
        let mut env = DsseEnvelope::unsigned(IN_TOTO_PAYLOAD_TYPE, &st.payload().unwrap());
        env.add_signature(&runner()).unwrap();
        assert!(
            matches!(
                verifier().verify(&env, Observed::default()),
                Err(TrustError::Invalid { .. })
            ),
            "{i}"
        );
    }
    let mut published = green();
    published.kit.oracle = OracleClass::Provider;
    published.tests.source_commit = None;
    let json = serde_json::to_value(&published).unwrap();
    assert!(json["tests"].get("source_commit").is_none());
    verified("B", "cand", published);
}

#[test]
fn a_test_execution_is_about_exactly_one_commit() {
    let one = Subject::commit("B", "cand");
    let mut two_digests = one.clone();
    two_digests.digest.insert("sha256".into(), "00".into());
    for subject in [
        vec![],
        vec![one.clone(), Subject::commit("B", "other")],
        vec![one.clone(), one.clone()],
        vec![two_digests],
        vec![Subject::blob("git+B", &Digest::of_bytes("x"))],
        vec![Subject::commit("", "cand")],
        vec![Subject::commit("B", "")],
    ] {
        let st = Statement {
            subject: subject.clone(),
            predicate: green(),
        };
        let mut env = DsseEnvelope::unsigned(IN_TOTO_PAYLOAD_TYPE, &st.payload().unwrap());
        env.add_signature(&runner()).unwrap();
        assert!(
            matches!(
                verifier().verify(&env, Observed::default()),
                Err(TrustError::SubjectMismatch)
            ),
            "{subject:?}"
        );
    }
}

#[test]
fn weak_public_keys_are_refused() {
    // The identity, a point of order 2 and one of order 4.
    let hex = |first: u8, middle: u8, last: u8| {
        let mut b = [middle; 32];
        b[0] = first;
        b[31] = last;
        b.iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
    for weak in [hex(1, 0, 0), hex(0xec, 0xff, 0x7f), hex(0, 0, 0)] {
        match PublicKey::from_hex(&weak) {
            Err(TrustError::InvalidKey(why)) => assert!(why.contains("weak"), "{weak}: {why}"),
            other => panic!("{weak}: {other:?}"),
        }
    }
}
