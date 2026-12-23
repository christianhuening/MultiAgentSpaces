# P2 research brief: root of trust for signed test execution (Dec 2026)

Sourcing: checked this run = in-toto predicate specs, Fulcio OIDC docs, gittuf README, crates.io (primary); SLSA, Sigstore, OCM, IETF items via search summaries only (slsa.dev and next.redhat.com were not reachable from this session). Everything tagged "(unverified)" is from memory.

## 1. in-toto
- **Layout** (unverified): owner-signed document listing steps, the functionary keys allowed per step with a threshold, artifact rules chaining materials to products across steps, and inspections. **Link** = functionary-signed record of one step's materials and products.
- **Attestation framework**: Statement v1 (`subject` digests + `predicateType` + `predicate`) in a DSSE envelope.
- **Test-result predicate** (`https://in-toto.io/attestation/test-result/v0.1`, checked): `result` PASSED|WARNED|FAILED, `configuration` (ResourceDescriptors), optional `url`, `passedTests`/`warnedTests`/`failedTests`. Subject = the source tested; one attestation = one suite invocation. It has no fields for runner or environment, so those must go into `configuration` or a companion provenance statement.
- **Verdict predicates**: SLSA VSA v1 (verifier, policy, input attestations, result) and the newer vetted Simple Verification Result v0.2 (`verifier.id`, `timeCreated`, `properties`; checked), which is not SLSA-specific.
- **Fit to "acceptance policy for a piece of work"**: structurally close (steps = write tests / implement / run suite / run integration; functionaries = authorised verifiers; artifact rules = "suite run on exactly the commit produced"). Gaps: layouts name keys rather than identities, are static per pipeline, and do not natively check predicate contents (unverified). Witness policies (steps + X.509 roots + Rego over attestations) are the closer practical model (unverified).

## 2. SLSA v1.2
- Released 24 Nov 2025; adds the Source track. Build L2 = hosted platform signs provenance; L3 = builds isolated from each other and signing material unreachable from user-defined steps, so tenants cannot forge provenance (wording unverified). Hermetic and reproducible builds are not required (unverified).
- Source track explicitly does not cover reviewer collusion or rubber-stamping, which is compatible with P3.
- Build Environment track is still draft (vTPM boot measurement; hardware-attested L4 only floated).
- A May 2026 SLSA post reports attackers lifting a legitimate OIDC token from runner memory and producing cryptographically valid attestations.

## 3. Sigstore
- Fulcio binds an ephemeral key to an OIDC identity in a short-lived certificate; Rekor logs the signing event. Rekor v2 went GA Oct 2025; cosign v3 is the current line.
- Clients obtain the trusted root and signing config via TUF, so a private Fulcio + Rekor + TUF repository is an organisation's root of trust; the TUF root keys are the actual root.
- policy-controller verifies issuer/subject plus predicate content at Kubernetes admission (unverified).
- Rust (crates.io, checked): `sigstore` 0.16.0 (self-described experimental), `sigstore-verify`/`sigstore-sign` 0.18.0, `tough` 0.24.1, `in_toto_attestation` 0.1.0, `spiffe` 0.20.1.

## 4. SPIFFE/SPIRE
- SPIRE issues short-lived SVIDs after node and workload attestation; federation = exchanging trust-domain bundles (unverified).
- Fulcio has a SPIFFE issuer type (checked): token `sub` must be `spiffe://<domain>/…`, the domain must equal the configured `SPIFFETrustDomain`, and the ID becomes the certificate's SAN URI.
- Chain: SPIRE attests runner → SVID → Fulcio certificate → DSSE signature → Rekor. I found no end-to-end guide for private Fulcio on a SPIRE trust domain.

## 5. Git- and CI-side tools
- **gittuf**: OpenSSF incubating, self-described beta (checked). Signed policy plus a reference state log in the repository; approvals recorded as in-toto attestations; verifiable without trusting the forge. Natural home for "A may delete the old behaviour only when B, C, D verdicts exist".
- **Signed commits**: prove key possession, nothing about execution.
- **GitHub artifact attestations**: `actions/attest` accepts custom predicate types; public repos use public-good Sigstore, private repos GitHub's own instance (Enterprise Cloud only); verify with `gh attestation verify --predicate-type`.
- **Tekton Chains**: a controller outside the task observes TaskRuns and signs. This "observer signs, not the job" pattern is the one to copy.
- **Witness/Archivista**: attestors, policy engine, attestation store (unverified).
- **Kyverno / Ratify / policy-controller**: verify at admission. The MAS analogue is a `step` guard `present(verdict)`.

## 6. OCM
- Signs the normalised component-descriptor digest, so signatures survive transport between registries and air gaps. v2 rebuild announced March 2026; governed under NeoNephos.
- Verification by public key or certificate (README, checked). Sigstore signing was still listed as "upcoming" in the docs found; current status unconfirmed.
- Usable as a cross-organisation envelope: one component version per change, with attestation bundles as resources. No Rust library known (unverified).

## 7. Agent-specific, 2025-2026
- IETF: `draft-klrc-aiagent-auth` (-03, July 2026, informational) and WG-adopted `draft-ietf-wimse-aims-00` (Sept 2026), combining SPIFFE, WIMSE and OAuth; many competing individual OAuth delegation drafts; no RFC.
- NIST AI Agent Standards Initiative (Feb 2026); Red Hat Kagenti (SPIFFE + token exchange).
- No vetted in-toto predicate for AI authorship; only proposals (TODO Group AI-BOM, July 2026; research papers).
- Consequence: the envelope's model/provider provenance is a self-declared claim, not evidence. P2 must not depend on it.

## 8. What the signature proves
- **Proves**: identity X asserted that suite S (digest), in environment E (image digest), on source C (commit/tree digest), returned PASSED at time T.
- **Does not prove**:
  - *Suite adequacy* (P1).
  - *Hermeticity or reproducibility*: network access and flaky tests are invisible unless the runner enforces and records them.
  - *Runner integrity*: the May 2026 incident is the cautionary case; mitigate with short-lived identities, per-job isolation, a transparency log, and re-verification by a second verifier.
  - *Validity at merge*: the check binds C, not the merge result. Attest the merge-candidate tree and guard the `step` on `rev`.
  - *Freshness*: an old PASSED is replayable unless the statement binds work-item id, claim fence and contract digest.
- **Why a laptop cannot self-attest**: attester and attested share one trust boundary; the key sits beside untrusted agent-generated code; there is no isolation, so SLSA-L3-style unforgeability fails by construction. A person's identity is not a property of an execution.
- **P5 gives the split**: inference and authorship on the laptop (signed claim "I produced C"); execution on a runner the author cannot write to (signed evidence "C passed S").

## 9. Smallest credible prototype
- **Root**: one offline key signs a trust-policy tuple (verifier identities, roles, expiry), pinned in kernel config. The kernel's append-only log serves as the transparency log.
- **Verifier**: one isolated runner service; `claim`s verify-requests, checks out by digest into a fresh container pinned by image digest, runs the suite, and `out`s a DSSE-wrapped test-result v0.1 statement:
  - subject = commit digest(s);
  - `configuration` = suite digest, image digest, contract digest, work-item id + fence.
- **Zero-infrastructure variant**: the verifier is a pinned GitHub Actions workflow using artifact attestations; trust root = (issuer, repository, workflow path@ref).
- **Acceptance policy**: owner-signed tuple per work item (layout analogue): required steps, allowed verifier identities, threshold.
- **Verification point**: the kernel, inside `step`; it then emits a signed SVR as the verdict tuple. Repositories re-verify at merge.
- **Scenario mapping**:
  - B's integration gap → a statement with two subjects (A and B digests) from a verifier that can read both.
  - C's under-specification → new contract digest, which mechanically stales earlier verdicts.
  - Second change in flight → verdicts are keyed by contract digest, so they cannot be confused.
  - D absent → verification needs none of D's LLM capacity, only D's policy.

**Upgrade path**
1. Static keys → private Sigstore with SPIRE-issued runner identities.
2. One trust domain per organisation; federate by exchanging SPIFFE bundles and Sigstore trusted roots; policies name (trust domain, SPIFFE-ID pattern) per step, with thresholds across organisations for integration steps.
3. Exchange SVR/VSA summaries rather than raw logs, carried in OCM component versions or OCI referrers.
4. gittuf for forge-independent enforcement in each repository.
5. TEE-attested runners as the SLSA Build Environment track matures.

Sources: [in-toto predicates](https://github.com/in-toto/attestation/tree/main/spec/predicates) · [SLSA v1.2](https://slsa.dev/blog/2025/11/announce-slsa-v1.2) · [SLSA May 2026 post](https://slsa.dev/blog/2026/05/mini-shai-hulud-what-slsa-can-and-cannot-do) · [Rekor v2 GA](https://blog.sigstore.dev/rekor-v2-ga/) · [Fulcio OIDC](https://github.com/sigstore/fulcio/blob/main/docs/oidc.md) · [gittuf](https://github.com/gittuf/gittuf) · [GitHub attestations](https://docs.github.com/en/actions/concepts/security/artifact-attestations) · [OCM](https://github.com/open-component-model/open-component-model) · [klrc draft](https://www.ietf.org/archive/id/draft-klrc-aiagent-auth-03.html) · [WIMSE AIMS](https://datatracker.ietf.org/doc/html/draft-ietf-wimse-aims-00) · [TODO Group](https://todogroup.org/blog/2026-07-14-verifiable-provenance-ai-assisted-contributions/)