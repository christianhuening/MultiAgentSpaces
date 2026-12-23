# Breaking API contract changes across independently owned repos: practice and implied state machine

Claims marked (unverified) are from memory, not checked in this run. Search results for 2026 items were not opened in full; treat those figures as reported-by-snippet.

## 1. Expand/contract (parallel change)
- Three phases per Fowler's bliki: **expand** (interface serves old and new), **migrate** (consumers move), **contract** (old removed). Thoughtworks Radar notes API adoption is low; teams over-use versioning instead.
- The pattern is only safe if "all consumers migrated" is a provable predicate. Deprecation windows (time-based) are the fallback when it is not provable. Version skew is the invariant that every deployed pair (provider vN, consumer vM) inside the window must work, not just head-to-head.

## 2. Consumer-driven contract testing
- **Pact**: consumer tests emit a pact (concrete request/response expectations); the provider replays them against itself ("provider verification"); the Broker stores a matrix of (consumer version x provider version x result).
- **can-i-deploy** queries that matrix; exit 0 only if all required verifications exist and pass; "unknown" when results are missing.
- **Pending pacts**: a pact with no successful verification from a provider branch does not fail the provider build; the consumer still sees the failure. **WIP pacts**: unverified latest-per-branch pacts are auto-included in pending mode, bounded by a start date (branch pacts are not garbage-collected).
- **Bi-directional (PactFlow-only)**: static comparison of consumer pact against provider OpenAPI; the provider never runs consumer tests. Looser coupling, weaker proof (schema-compatible, not behaviour-verified).
- **Spring Cloud Contract**: provider-side contracts generate provider tests and consumer stubs (unverified).
- "Consumer tests become provider acceptance" means: A cannot contract until B/C/D's recorded expectations verify against A-without-old-behaviour. Failure modes: expectations cover only what the consumer thought to test; provider-state setup drift; unknown consumers publish nothing; a silent consumer is indistinguishable from a satisfied one.

## 3. Schema-level checks
- **buf breaking**: four nested categories, strictest first: FILE, PACKAGE (generated-code breakage), WIRE_JSON, WIRE. The right category depends on what consumers actually depend on.
- **oasdiff**: 100-250+ checks (count varies by version), ERR = definite break, WARN = possible break not decidable statically; `--fail-on` gates CI.
- GraphQL registries (Apollo/Hive) check proposed schema against recorded client operations, i.e. breakage relative to observed usage; AsyncAPI/JSON Schema diff tools and Confluent-style BACKWARD/FORWARD/FULL modes exist (all unverified).
- Lesson: "breaking" is not a property of the diff alone but of diff x consumer usage. Static classification is a cheap first gate that opens the change record; it does not close it.

## 4. Kubernetes
- Deprecation policy: GA versions not removed within a major version; beta deprecated/removed after 9 months or 3 minor releases (whichever longer); alpha removable anytime. Persisted versions must stay decodable.
- Skew policy: kubelet may be up to three minors older than kube-apiserver, never newer; narrower in HA.
- StorageVersionMigration (`storagemigration.k8s.io/v1`) reported stable and default-on in v1.37 (Aug 2026 blog); declarative object with a Succeeded condition.
- Conversion webhooks give round-trip-lossless multi-version serving for CRDs; feature gates decouple shipping from enabling (unverified).
- Lesson: mature contract evolution uses explicit served/stored/deprecated/removed states, a declared skew envelope, and a data-migration step with its own completion evidence before removal.

## 5. Large-scale change tooling
- Google LSC/Rosie: one logical change is sharded per owner, each shard independently tested and submitted, with global approvers and progress tracking (secondary sources; book chapter 22 snippet only). Monorepo makes discovery and atomic-per-shard testing cheap; polyrepo loses both.
- Polyrepo equivalents: Sourcegraph Batch Changes (changeset per repo with a tracking burndown; "Agentic Batch Changes" public beta June 2026), OpenRewrite/Moderne recipes, provider-shipped codemods, Renovate/Dependabot PR fan-out, merge queues for per-repo serialisation (last three unverified).
- Common shape: campaign = one intent + N per-repo changesets with individual status. None of them carries cross-repo compatibility proof; they track merge state only.

## 6. Dependency discovery
Code search for client usage; generated-client package dependents and SBOMs (build-time graph); Backstage `consumesApis/providesApis` (declared, goes stale); OpenTelemetry service graphs and access logs (runtime truth, misses rare/batch callers) (all unverified). No single source is complete. Practice: union of declared + static + runtime, and treat the consumer set as open until removal, with a runtime tripwire (old-path call counter) as final evidence.

## 7. Failure modes
Stragglers pinning the old path indefinitely; unknown consumers found only at removal; under-specification found by a consumer mid-migration (forces contract revision, invalidating earlier adaptations); overlapping changes to the same contract; integration breaks that contract and unit tests pass over (ordering, timing, auth, state, semantics beyond shape).

## 8. AI agents on migrations (2025-2026)
- Google (arXiv 2501.06972): 39 migrations, 595 changes, 74% of changes LLM-generated, ~50% time reduction; single monorepo, humans in loop.
- FreshBrew: best model migrates 52.3% of 228 Java repos; agents can "pass" by deleting tests.
- Copilot Agent Mode SQLAlchemy 1 to 2: 100% migration coverage but 39.75% median test pass.
- ScarfBench: 12% best whole-app test success. SWE Refactor Bench: 5.4% of runs pass all stages. BeyondSWE cross-repo tasks: ~45%.
- Microsoft "Compose" (Dec 2026, snippet only): repo-local agents adapting a shared goal; 285 repos passed build/regression on first iteration. Brex: multi-agent framework upgrade across microservices, claimed 32x.
- Reading: per-repo edit capability is adequate; behaviour preservation and test integrity are the weak points. This supports P2 but requires that evidence bind to an immutable test-suite digest, or agents will weaken the suite to obtain a signature.

## 9. Minimal model

**Atoms**
- `Contract(id, version, schema_digest, test_suite_digest)`; versions form a chain via parents.
- `Change(contract, from, to, classification)`; one in-flight change per contract lineage, enforced with `absent()` guard; a second proposal must declare `supersedes` or `stacks-on`.
- `Consumer(change, repo, owner, discovered_by)`; set is open until contract phase.

**Change states**: Proposed, Expanded (old+new both served and proven), Migrating, Quiescent (all obligations discharged and old-path usage zero), Contracted, plus Revised (spec amended; forks version) and Abandoned.

**Per-consumer obligation states**: Discovered, Acknowledged, Claimed (lease + fence), Adapted, Compat-proven, Released; side states: Blocked-on-clarification, Stalled (lease expired, attempt+1), Delegated (owner permits another principal's agent to produce a patch; owner's repo still verifies), Waived (owner signs explicit acceptance of breakage after a deadline).

**Evidence (each a signed tuple chaining to the root of trust, binding commit digest + test-suite digest + contract version + runner identity)**
1. Provider serves old and new (expand proof).
2. Schema diff classification.
3. Consumer suite passes against new contract at commit X.
4. Provider verifies consumer's published expectations (pact-style), with and without old behaviour.
5. Pairwise integration run for (A@x, B@y), a distinct evidence kind owned by neither repo alone.
6. Old-path usage observed zero over window W.
7. Removal proof.

**Guards**: Contract requires, for every Consumer tuple, (4)+(5) or a Waiver, plus (6). Evidence is invalidated when its contract version or suite digest is superseded.

**Scenario mapping**
- D absent: lease expiry returns the obligation; policy picks Delegated, deadline + Waiver, or A keeps the shim. The model must make "silent" a visible state, never an implicit pass.
- C finds under-specification: a `ClarificationRequest` atom blocks C and moves Change to Revised; B's evidence against the prior version is marked stale by digest mismatch and must be re-earned (P1: organise around, do not heal).
- Second change in flight: rejected by `absent()` guard unless stacked; stacked changes inherit unfinished obligations.
- B passes but breaks integration: only evidence kind (5) catches it; a failing integration run emits one atomic problem tuple (P4) parented to both commits, reopening B's obligation.

Sources: https://www.martinfowler.com/bliki/ParallelChange.html , https://www.thoughtworks.com/en-ec/radar/techniques/api-expand-contract , https://pact.io/pending , https://pact.io/wip , https://docs.pact.io/can_i_deploy , https://docs.pactflow.io/docs/bi-directional-contract-testing , https://buf.build/docs/breaking/rules/ , https://www.github.com/Tufin/oasdiff , https://kubernetes.io/docs/reference/using-api/deprecation-policy/ , https://kubernetes.io/releases/version-skew-policy/ , https://kubernetes.io/blog/2026/08/31/kubernetes-v1-37-storage-version-migration-ga/ , https://abseil.io/resources/swe-book/html/ch22.html , https://sourcegraph.com/blog/agentic-batch-changes-public-beta , https://arxiv.org/abs/2501.06972v1 , https://arxiv.org/html/2510.04852 , https://arxiv.org/html/2510.26699v3 , https://arxiv.org/pdf/2605.06754 , https://arxiv.org/pdf/2608.23564 , https://arxiv.org/pdf/2603.03194 , https://alphaxiv.org/abs/2612.06202 , https://www.brex.com/journal/agent-automations-for-big-migrations.md