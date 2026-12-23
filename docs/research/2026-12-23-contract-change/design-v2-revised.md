## 1. Revised design in five sentences

A contract is a `lineage` with one head digest; a breaking change, a revision and a stacked change are all the same `step` that advances the head, and each dependent realm holds exactly one `obligation` per lineage whose target follows it. Inference stays federated and untrusted (P5): any admitted person's agent may offer a `patch`, but only the realm's deterministic merge actor lands it, in two phases, behind a forge ref rule. Only runner-signed `evidence` moves state (P2); the runner accepts just subjects plus a kit digest, because image, command and network mode live inside the signed kit manifest, and it computes non-vacuity facts itself. The consumer's oracle is by default recorded by the runner from the consumer's pre-existing tests against a new-only provider fixture; every statement carries an oracle class, and removal counts only oracles not authored by the patch's author. Removal is an admission decision (P3) over realm-signed verdicts, a signed consumer manifest and observer-signed old-path-quiet evidence, under a root floor policy owners may only tighten; a weak specification (P1) shows as a weaker strength vector in each verdict, not as a stall.

## 2. Change log

| Finding (lens) | Decision | What changed |
|---|---|---|
| Hub decides integrity (trust 1) | Accepted; co-signing bounded | Merge actor verifies the bundle locally and signs `verdict` over bundle digest plus checkpoint rev. Removal guards on signed verdicts/waivers and a signed `consumer-manifest`. `dependency` is consumer-signed. Witnessed checkpoints detect equivocation, not omission. |
| Requester picks inputs (trust 2, gaming 2) | Accepted | Kit is a signed manifest covering tests, entrypoint, image, network mode. Request is subjects plus kit digest only. |
| Tested ≠ merged ≠ running (trust 3, liveness 5, premise 2) | Accepted | Ref rule admits only the merge actor; compare-and-swap push through the merge queue; `merge-intent` then confirmed `merge-record`; reconciler for orphans. Leases count hub-serving time; a patch from an expired but unreclaimed claim stays admissible. |
| Authority on one login (trust 4) | Accepted; hardware bounded | Owner key versus scoped agent certificate. Independence per person. Obligations pin the policy digest; later versions only tighten. Root-signed floor. Delegation scoped by lineage, paths, expiry; never kit authorship. Prototype uses a separate key file, not hardware. |
| Runner key, revocation (trust 5) | Accepted | `distrust_from_rev` plus a re-verification rule; statements bind the space id; signers are a threshold over (trust domain, role), 1-of-1 today. |
| Self-authored oracle (gaming 1, premise 1) | Accepted | Runner-recorded kits, oracle class, three non-vacuity checks; removal ignores `self`. `provider-compat` no longer runs on consumers. |
| Retry-to-green versus flake poisoning (gaming 3, liveness 3, premise 3) | Accepted, reconciled | Failure memory is keyed (obligation, kit, test) and survives subject changes. A mixed result becomes `suspect`, gets one nonce-keyed confirmation batch charged to budget; reproduced opens a `problem`, otherwise a `flake` owned by the kit author. `quarantine` lowers strength. |
| Log order is not TDD; overfitting (gaming 4) | Bounded | Claim narrowed to "the test existed first and fails on base". Differential replay and checkpoint-derived seeds accepted. Sealed kits deferred for scope. |
| `K_A` shares author with A's patches (gaming 5) | Accepted | Independence evaluated per `require` line. A's own merges rest on differential replay and consumer-recorded kits. |
| `proven` is point-in-time (liveness 1) | Accepted; `floor` rejected | Ratchet: recorded kit joins the realm's regression set until contraction. A deploy floor is rejected: deployment is outside the kernel, so it would be narrative. Old-path-quiet covers rollback, skew and undeclared callers. |
| Undischargeable obligations (liveness 2) | Accepted | `discharged-noop`, `kit-delta`, and `exhausted` plus one `problem`. |
| Kit-delta in a one-person realm (liveness 2 versus trust 4) | Bounded | Same-person delta allowed only for tests the runner saw touching diffed operations; those tests are classed `self`. |
| Revision/stacking deadlock (liveness 4) | Accepted | Obligation keyed (lineage, realm) with target. Only the contract owner closes questions; problems close on evidence; both carry escalating TTLs. |
| Drop pair kits (premise 2) | Bounded | A pair run against the provider fixture is now the default verification form. Separately authored integration kits stay in the design, out of the prototype. |
| No payer (premise 3, 4) | Accepted | Runner-minutes charged to the requesting realm, delegated work to the grantee; ledger derived from the log. A failed pair blocks the change; change owner is default claimant; reopening a consumer needs triage evidence. |
| Re-implementation (premise 5) | Accepted in part | S-ladder replaced by a strength vector. Runner identity is (issuer, workflow@ref), so a root-owned reusable CI workflow can be the runner. Rejected: "reject Y until X contracts"; lineage advance makes stacking free and avoids the freeze. |

## 3. Tuple vocabulary

| Kind | Key fields | Dedup key | May out | Signed |
|---|---|---|---|---|
| `trust-policy` | keys by class (owner, agent-cert, runner, observer), trust domain, expiry, `revoke{key, distrust_from_rev}` | version | root | root |
| `floor-policy` | minimum `require` lines | version | root | root |
| `lineage` | contract id, head digest, live digests | contract id | contract owner | owner |
| `change` | lineage, from/to digest, operation-level diff, kit refs, `answers` | (lineage, to) | contract owner | author |
| `dependency` | realm, lineage, caller identity | (realm, lineage) | consumer realm; others as hints | consumer |
| `consumer-manifest` | lineage, dependency-set digest, rev N | (lineage, rev) | contract owner | owner |
| `obligation` | lineage, realm, target, pinned policy digest, state, attempt, `blocked_on` | (lineage, realm) | fan-out rule | no (never guarded on at removal) |
| `task` | obligation, target, base | (obligation, attempt) | rules | no |
| `test-kit` | manifest: test ids, entrypoint, image digest, network mode, fail-to-pass set, role, oracle class | manifest digest | author realm; runner for `recorded` | author |
| `kit-delta` | base kit, retired/replaced tests, operations justifying it | (kit, delta) | realm agent or change owner | author |
| `fixture` | provider commit, `old_path: on/off`, image digest | (commit, mode) | runner | runner |
| `patch` | realm, base, diff digest, task, fence, author person | (realm, base, diff) | persons admitted by policy or delegation | author |
| `verify-request` | subjects, kit digest, phase, nonce (confirm only), charged-to | all fields | merge actor, rules; agents against own budget | no |
| `evidence` | statement of §4 | statement digest | runner, observer | yes |
| `suspect` / `flake` / `quarantine` | obligation, kit, test | that triple | rule; kit author signs quarantine | quarantine only |
| `problem` | key, default claimant, TTL, symptom evidence | key | rule, agent | no |
| `question` | lineage, locus, proposed kit, TTL | (lineage, locus) | any participant; closed by contract owner | author |
| `verdict` | policy digest, bundle digest, checkpoint rev, strength vector, cumulative failures, consumer commits (removal) | (policy, subject) | merge actor | yes |
| `merge-intent` / `merge-record` | realm, base, candidate; record adds observed ref | (realm, candidate) | merge actor | yes |
| `policy` | §4, parent digest | (realm, version) | realm owner key | yes |
| `delegation` | realm, grantee person, lineage, path allowlist, expiry | (realm, grantee, lineage) | realm owner key | yes |
| `waiver` | obligation, reason, expiry | obligation | realm owner key; root delegate after deadline | yes |
| `supersede` | absorbed problem or kit, into | absorbed id | default claimant or target owner | yes |
| `capacity`, `budget` | absent-until; runner-minutes, max attempts | scope | person; owner or root | budget only |
| `checkpoint` | rev, log hash | rev | kernel; merge actors countersign | yes |

## 4. Signed evidence and acceptance policy

**Chain.** Offline root key signs `trust-policy` and `floor-policy`. Runner and observer keys sign DSSE statements. Owner keys sign `policy`, `delegation`, `waiver`. Agent certificates are short-lived and scoped to tuple kinds.

**Test-execution statement** (in-toto Statement v1 in DSSE; own predicate type, a superset of test-result v0.1):

```
subject: [{name: git+realm, digest: {gitCommit, gitTree}}]      # candidate; provider fixture as second subject
predicate:
  result: PASSED | FAILED
  audience{space_id}        runner{identity, trust_domain}
  kit{manifest_digest, role, oracle: provider|pre-existing|recorded|independent|self,
      author_person, out_rev}
  lineage{id, target_digest}   fixture{provider_commit, old_path}
  phase: record | control | green | noop | differential | provider-verify | confirm
  discharges{obligation, attempt, fence}   base{commit}
  runs{n, passed}   seed{checkpoint_rev}   nonce
  non_vacuity{declared, executed, skipped, control_red, ops_diffed[], ops_exercised[]}
  policy{digest}   trust_policy{version}   log{checkpoint_rev, checkpoint_hash}
  passedTests[]   failedTests[]
```

The old-path-quiet statement is the same envelope from the observer role: `{lineage, digest, window, calls_by_caller, through_rev}`.

**Runner-computed checks, none authored.**
- Manifest equality: PASSED only if executed equals declared and skipped is zero.
- Negative control: the unadapted consumer at base against the new-only fixture must fail on the same kit.
- Wire coverage: a recording proxy lists contract operations exercised.

**Test-first as log facts.** `kit.out_rev` precedes the task's claim; control FAILED on base; green on the candidate with the same kit digest; kits mounted read-only by digest. This proves order and discrimination, not intent.

**Example policy.**

```yaml
kind: policy  realm: B  version: 7  parent: sha256:<v6>  signed_by: owner-key:B
floor: sha256:<root floor>          # pinned into obligations at fan-out; later versions only add lines
signers: {threshold: 1, of: [{domain: dev-system, role: runner}]}
require:
  - control: {kit: recorded(B), subject: B@base, fixture: A[old=off], expect: FAILED}
  - green:   {kit: recorded(B), subject: B@candidate, fixture: A[old=off], runs: 3/3}
  - green:   {kit: regression@base minus kit-delta, subject: B@candidate, fixture: A[old=on]}
  - non_vacuity: {skipped: 0, ops_exercised: covers(ops_hit_at_base ∩ ops_diffed)}
  - independent_oracles: {min: 1, not_class: self, author_person: "!= patch.author_person"}
no_open: [problem, suspect]
patch_from: [person:B]              # delegation tuples extend this, scoped
kit_delta: {only_tests_touching: ops_diffed}
human_approval: none                # optional owner policy only
```

## 5. Scenario trace

1. A: `step{guards: rev(lineage api-a head == d0); ops: out(test-kit K_A), out(change X{d0→d1}), lineage.head := d1}`.
2. Fan-out rule: `scan(dependency{lineage}, at_rev)`, then `out(obligation{api-a, realm, target d1, policy digest}, idem=api-a/realm)` for B, C, D; `watch(dependency)` stays open.
3. Expand. A's agent `claim(task)`, `out(patch)`. A's merge actor `out(verify-request)` for K_old, K_A and differential replay on operations the diff declares unchanged. Runner `claim(verify-request)`, `out(evidence)`, `out(fixture{A@expanded, old=off})`.
4. Record. Rule `out(verify-request{phase: record, B@base})`. Runner `out(test-kit{recorded(B), author: runner})` and control evidence.
5. B's agent `watch(obligation{realm: B})`, `claim(task, ttl)`, codes on B's subscription, `out(patch{base, diff, fence})`.
6. B's merge actor builds the candidate, requests evidence, verifies envelopes locally, then
   `step{guards: fence(merge claim), present(evidence) per require line, absent(problem open), absent(suspect), rev(obligation.target == d1); ops: out(verdict), out(merge-intent)}`.
   It pushes compare-and-swap through the merge queue, then
   `step{guards: fence, present(merge-intent); ops: out(merge-record{observed ref}), obligation → proven, ratchet recorded(B) into regression}`.
7. Contract. A's agent `out(patch R)`. Runner outs provider-verify evidence for each recorded kit against A@R plus differential. Observer outs old-path-quiet. A `out(consumer-manifest{digest, rev N})`.
8. A's merge actor:
   `step{guards: present(verdict{realm, target == head}) or present(waiver) per manifest entry, present(evidence provider-verify) per entry, present(old-path-quiet{d0, through_rev ≥ N}), absent(question open), absent(problem open), rev(dependency set == manifest); ops: out(verdict{consumer commits}), out(merge-intent)}`; confirmation sets d0 retired and releases ratchets. Nothing schedules this; it retries on `watch`.

**D absent.** `capacity` or lease expiry marks the obligation `stalled`. With a `delegation`, A's agent claims D's task on A's subscription and budget; the oracle is `recorded(D)`, never A-authored. D's late patch on the old fence is rejected. If D's tests never touch the wire, evidence is non-discriminating and cannot discharge. Undeployed D keeps the old path noisy, so removal stays blocked. Deadlines only widen who may waive.

**C under-specified.** C `out(question{locus, proposed kit red on A@expanded})`; obligation `blocked_on`. A answers with the same lineage step to d1', closing the question and bumping task fences. A rule re-verifies merged commits against the new kits: green keeps B proven for runner minutes only; red reopens.

**Second change Y.** Same step; `rev(lineage head)` makes the stale proposer lose. Obligation targets advance. A keeps every digest live until its own quiet window closes; removal is per digest.

**B green alone.** Verification against the real fixture catches most cases before merge. If B's tests mock A, zero operations are exercised and the obligation cannot reach `proven`; the change owner is default claimant for an independent integration kit. A later FAILED goes `suspect`, then confirmed, then `problem{key: hash(lineage, operation)}`, one atom across A–B and A–C (P4). It blocks the change; B reopens only on triage evidence.

## 6. What the tuple space adds

- One cross-owner ordered log, so a contract or kit revision mechanically stales evidence in every repository and re-earns it without inference.
- Leased, fenced claims across owners: a delegate takes over a stalled task and the late commit is rejected.
- Removal as one guarded decision over verdicts, questions, problems and the dependency set at one revision.
- Silence, exhaustion and missing independent oracles as queryable states.
- A per-person cost ledger derived from the same log.

**Re-implementation:** the evidence matrix (Pact broker `can-i-deploy`), fan-out (dependency bots), merge serialisation (merge queue), runner and DSSE (CI plus attestations), timers (workflow engine). The design should feed these, not replace them.

## 7. Prototype cut

Hub binary on SQLite; local repos A, B, D with bare remotes whose pre-receive hook admits only the merge-actor key; one containerised runner that also holds the observer role, static key in a root-signed `trust-policy`; two agent logins.

Demo script:
1. Change, fan-out, recorded kit, control red, B's patch, green, two-phase merge.
2. Kill hub and merge actor between intent and push; restart; no double merge, no lost obligation.
3. D absent; A's agent delivers under delegation; D's expired-fence patch is rejected.
4. Mid-flight revision; B's evidence re-earned with zero tokens.
5. Removal blocked by one live old-path call, then admitted.
6. Negatives: tests edited in a patch, self-signed evidence, requester-chosen image, no-op rebase after a failure.
7. Print the ledger.

Out: Sigstore/SPIRE, multiple organisations, sealed kits, authored integration kits, waiver escalation, multi-witness checkpoints.

## 8. Unresolved risks

- A signed pass still certifies only the oracle that exists. Recorded kits are as good as the consumer's old tests; mock-only consumers yield no independent oracle.
- The runner remains the concentrated trust point; thresholds help only once there are several trust domains.
- `absent()` guards still trust the hub not to withhold.
- Old-path-quiet is a heuristic: rare callers (a monthly batch) outlive any window, and it needs observable caller identity.
- Re-verification waves and flaky pair runs cost runner minutes on every revision.
- Readable kits can be overfitted.
- An always-on merge actor landing delegated patches is a supply-chain surface that the path allowlist narrows but does not close.
- Tuple text can carry prompt injection into agents; scoped certificates limit the damage, not the attempt.

## 9. Decisions for the author

| Decision | Options | Recommended default | Downstream effect |
|---|---|---|---|
| Trust domain across organisations | One root and runner per development system; per-organisation roots with 2-of-2 pair proofs | One root now, threshold format from day one | Decides who reads whose source and whether the hub is trusted or witnessed |
| Who sets the evidence floor | Root; each realm owner | Root floor (one independent discriminating oracle, zero skips), realms tighten | Whether a thin owner policy can discharge an obligation |
| Is contracting the provider's right | Provider's right after deadline; consumer-granted | Consumer-granted; after deadline a root delegate may waive; shim cost shown against the laggard | Makes deadline policy terminal; decides who carries shim or breakage |
| Runner implementation | Own runner; root-owned reusable workflow on existing CI | Own minimal runner in the prototype, CI workflow after | Build effort, and who operates the trust point |
| Delegation and always-on merge actor | Off; standing; per lineage | Per-lineage opt-in with path allowlist | Whether an absent owner stalls the change or is carried |
| Which tuples need the owner key | All authority tuples; only trust-affecting ones | Owner key for `policy`, `delegation`, `waiver`; `change` and question closing on agent certificate | Where a human touch remains (authority, not review) |