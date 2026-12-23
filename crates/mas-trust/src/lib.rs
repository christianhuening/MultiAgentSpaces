//! Trust model of MultiAgentSpaces (`docs/ARCHITECTURE.md` section 4).
//!
//! The crate is pure: no kernel dependency, no async, and the only I/O is reading and
//! writing key files. The path from untrusted bytes to a merge decision is
//!
//! 1. a [`DsseEnvelope`] is received from the (untrusted) space;
//! 2. a [`Verifier`], pinned to the root public key, turns it into a
//!    [`VerifiedStatement`], or says why not. That type has no other constructor, so
//!    holding one is proof that the signature, role, expiry and revocation checks passed;
//! 3. [`evaluate`] decides, from a realm [`Policy`], an [`EvaluationContext`] and
//!    verified evidence, whether a candidate may land, explaining every line.
//!    [`evaluate_with`] does the same with further lines from a contract owner's change.
//!
//! [`is_patch_author_admitted`] and [`forbidden_paths`] cover the checks on the patch
//! itself; [`verdict_statement`] and [`merge_record_statement`] build what the merge
//! actor signs afterwards.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod admission;
mod digest;
mod dsse;
mod error;
mod evaluate;
mod keys;
mod policy;
mod statement;
mod verifier;

pub use admission::{forbidden_paths, is_patch_author_admitted, Admission, DelegationRefusal};
pub use digest::{canonical_json, Digest};
pub use dsse::{pae, DsseEnvelope, DsseSignature, IN_TOTO_PAYLOAD_TYPE};
pub use error::{SignatureRejection, TrustError};
pub use evaluate::{
    bundle_digest, evaluate, evaluate_with, extra_lines_digest, merge_record_statement,
    verdict_statement, ConsumerRef, Evaluation, EvaluationContext, LineFailure, LineOutcome,
    LineResult, Reason,
};
pub use keys::{KeyId, KeyPair, PublicKey};
pub use policy::{
    HumanApproval, Independence, NonVacuity, Policy, RequireLine, SignerRule, SubjectSelector,
};
pub use statement::{
    sign_statement, AnyPredicate, Audience, BaseRef, Delegation, Discharges, FixtureRef,
    FixtureRun, KitManifest, KitRef, Lineage, LogRef, MergeRecord, NonVacuityCounts, OnOff,
    OracleClass, Patch, Phase, PolicyRef, Predicate, Revocation, Role, RunCounts, RunnerIdentity,
    Statement, Subject, TaskRole, TestExecution, TestResult, TestsRef, TrustPolicy, TrustedKey,
    Verdict, STATEMENT_TYPE,
};
pub use verifier::{Observed, Signer, VerifiedStatement, Verifier};
