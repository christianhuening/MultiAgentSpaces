## 1. Design in five sentences

A breaking change is one atomic `change` tuple that deterministically fans out into exactly one `obligation` per dependent realm; everything afterwards is dataflow on those obligations. Inference is federated and untrusted: any person's agent may offer a `patch`, but only a realm's deterministic merge actor writes to that realm's repository. The only fact that moves state is `evidence`: a DSSE-signed in-toto test-result statement issued by the development system's trusted runner, binding candidate tree, frozen test-kit digest, image digest, contract digest and the obligation/fence it discharges. Acceptance is an owner-signed `policy` tuple evaluated as a `step` guard, so merge and A's final removal are admission decisions, not LLM work or human review. Specification strength is derived from which test kits exist and is recorded in every statement, so a weak spec yields weaker, visibly labelled evidence instead of a stalled workflow.

## 2. Roles and identities

| Principal | Signs | May write to the space |
|---|---|---|
| **Root** (offline key) | `trust-policy`: runner keys and roles, realm-owner keys, expiry | `trust-policy` only |
| **Person / realm owner** | `policy`, `change` for own contracts, `waiver`, `delegation`, `supersede` | those, plus `capacity`, `budget` |
| **Agent** (runs under its person's login; model provenance self-declared) | authorship claims only (`patch`, `test-kit`, `question`) | `patch`, `test-kit`, `question`, `problem`, `verify-request`, `dependency` hints; `claim` on tasks |
| **Rule actors** (fan-out, stall timer, problem opener; no LLM) | nothing | `obligation`, `task`, `problem` |
| **Trusted runner** | `evidence`; sole holder of that role | `evidence`; `claim` on `verify-request` |
| **Merge actor** (per realm, always-on, holds the repo write credential, no LLM) | `verdict`, `merge-record` | those; obligation state transitions via `step` |
| **Kernel** | envelope stamp, log checkpoints | trusted for ordering and liveness only |

Departure from H3: "different model provider" cannot be an enforced independence constraint, because provenance is self-declared (attestation brief §7). Only principal independence is enforced; provider diversity is advisory.

## 3. Tuple vocabulary

| Kind | Key fields | Dedup key | May out | Signed |
|---|---|---|---|---|
| `trust-policy` | identities, roles, expiry | version | root | root |
| `change` | contract id, from/to digest, machine diff, classification, kit refs, deadline policy, `stacks_on`/`supersedes` | (contract, to-digest) | contract owner | owner |
| `dependency` | consumer realm, contract, `discovered_by` (declared/static/runtime) | (realm, contract) | consumer realm; others as hints | envelope only |
| `obligation` | change, realm, state, attempt, `blocked_on` | (change, realm) | fan-out rule | no |
| `task` | obligation, kit digests, base commit | (obligation, attempt) | rules, realm agent | no |
| `question` | change, locus digest, text, proposed test | (change, locus) | any participant | author |
| `test-kit` | role (provider-compat, consumer-expectation, integration, regression), content digest, fail-to-pass set | content digest | kit's author realm | author |
| `patch` | realm, base commit, diff digest, task, fence | (realm, base, diff) | any principal the policy admits | author |
| `verify-request` | subjects, kits, image, phase | (subjects, kits, image, phase) | agents, merge actor, rules | no |
| `evidence` | statement of §4 | statement digest | runner only | runner |
| `verdict` | policy version, evidence ids, result | (policy, subject) | merge actor | merge actor |
| `policy` | §5 | (realm, version) | realm owner | owner |
| `problem` | canonical key, symptom evidence ids, parents | key | rule or agent | no |
| `supersede` | absorbed, into (problem, change or kit) | absorbed id | owner of target | owner |
| `waiver` / `delegation` | obligation or realm scope, expiry | (scope, kind) | realm owner; root delegate after deadline | signer |
| `capacity` | principal, realm scope, available/absent until | (principal, scope) | person | no |
| `budget` | scope, runner-minutes, max attempts | scope | owner or root | owner |
| `merge-record` | realm, before/after commit, patch, verdict | (realm, after) | merge actor | merge actor |

## 4. Signed-evidence model

**Statement** (in-toto Statement v1, DSSE envelope, runner signature):

```
subject: [{name: git+realm-B, digest: {gitCommit, gitTree}}]   # merge-candidate; two subjects for pair runs
predicateType: https://in-toto.io/attestation/test-result/v0.1
predicate:
  result: PASSED | FAILED
  configuration:
    kit{digest, author, out_rev}  image{digest}  command{digest}
    contract{id, digest}  spec_level  phase: red|green|pair|provider-verify
    discharges{obligation, task, fence, attempt}  base{commit}
    runs: "3/3"  seeds  network: none  trust_policy{version}  log_rev
  passedTests / failedTests
```

**Chain:** offline root key → root-signed `trust-policy` (runner keys with role and expiry; realm-owner keys) → runner key signs DSSE; owner key signs `policy`. Static ed25519 in the prototype; private Fulcio with SPIRE-issued runner identities later.

**TDD ordering, checkable without trusting anyone's narrative** (sharpens H2: "pre-dates" is a log fact, not a timestamp):
1. `kit.out_rev` < rev of the task's `claim`.
2. `kit.author` ≠ `patch.author` (authenticated principals).
3. Red: a FAILED statement on the base commit whose `failedTests` contain the kit's declared fail-to-pass set.
4. Green: PASSED on the merge-candidate tree with the same kit digest, plus the regression kit pinned at base.
5. The runner mounts kits by digest, read-only, over the checkout, so test edits inside a patch are never executed.

**Offline check:** with root public key, `trust-policy`, `policy` and the envelopes, a verifier validates signatures, role and expiry, compares subject digest with the tree to be merged, compares kit/contract/image digests with the policy, and pairs red with green. Not offline: "not superseded". The hub signs hash-chained checkpoints so a verifier can pin "valid as of rev N".

**Runner guarantees:** checkout by digest; fresh container per job pinned by image digest; no network; the signing key lives in a supervisor outside the sandbox that observes the exit status (the Tekton Chains pattern); N-of-N runs with no retry-to-green; failures signed as well; seeds recorded.

## 5. Acceptance policy

```yaml
kind: policy   realm: B   version: 7   signed_by: owner:B
applies_to: obligation{realm: B}
require:
  - red:   {kit: provider-compat, on: base}
  - green: {kit: provider-compat, on: merge-candidate, runs: 3/3}
  - green: {kit: regression@base, on: merge-candidate}
  - green: {kit: consumer-expectation(B), on: merge-candidate}
  - pair:  {subjects: [A@expanded, B@merge-candidate], kit: integration(A,B), runs: 3/3}
signers: [role:runner]
independence: kit.author != patch.author
patch_from: [owner:B, principal:A/*]      # who may offer patches
human_approval: none
stale_if: contract or kit digest superseded
```

**Evaluation.** The merge actor builds the merge-candidate tree deterministically, outs `verify-request`s, then:

```
step{ guards: fence(merge claim), rev(realm head == base),
              present(evidence{subject: candidate, kit, contract: change.to}) per `require` line,
              absent(supersede{absorbed: contract digest or kit digest}),
              absent(problem{open, blocks: obligation}),
      ops: out(verdict), out(merge-record intent), obligation → adapted }
```

It then pushes. If the head moved, the `rev` guard has already failed and the cycle repeats on the new base. Evidence binds the candidate tree, never the patch head.

## 6. Scenario trace

1. A's agent: `step{guards: absent(change{contract: api-a, in-flight}); ops: out(test-kit K_A), out(change X{d0→d1, breaking, kit: K_A})}`.
2. Fan-out rule: `scan(dependency{contract: api-a}, at_rev)`, then `out(obligation{X, realm}, idem=X/realm)` for B, C, D. It keeps a `watch(dependency)` open, so a consumer discovered later gets an obligation until removal.
3. **Expand.** A's agent `out(patch)` serving old and new. Runner `claim(verify-request)` → `out(evidence)`: K_old and K_A both PASSED on A's candidate. A's merge actor `step` merges; change → expanded.
4. B's agent `watch(obligation{realm: B})`; `out(test-kit E_B)` (consumer expectations); `claim(task, ttl)`; codes locally on B's own subscription; `out(patch{base, diff, fence})`; `out(verify-request)` for red, green and pair.
5. Runner claims each request and outs evidence. B's merge actor runs the §5 step; obligation → adapted, then → proven once B's released commit carries pair evidence.
6. C and D proceed likewise.
7. **Contract.** A's agent `out(patch R)` removing old behaviour. Runner outs `provider-verify` evidence for each E_x against A@R, and pair evidence (A@R, x@released).
8. A's merge actor:
   `step{guards: absent(obligation{change: X, state ∉ {proven, waived}}), present(evidence{provider-verify, kit: E_x, subject: A@R}) per obligation, absent(question{change: X, open}), rev(dependency set unchanged); ops: out(merge-record), change → contracted}`.
   Until every obligation is discharged the step simply fails; nothing schedules it. A's actor retries on each `watch` event.

## 7. Complications

**D absent or out of capacity.**
1. D's person outs `capacity{absent_until}`, or the lease expires (attempt+1) and the stall rule marks the obligation `stalled`. Silence is a visible state, never an implicit pass.
2. If D's standing policy has `patch_from: principal:A/*`, A's agent claims D's task on A's subscription and outs a patch.
3. The runner verifies; D's merge actor admits it. No D inference and no D credential is used (H9).
4. If D's policy does not admit foreign patches, X stays in `migrating` and A keeps the shim. The deadline never auto-passes; it only widens who may sign a `waiver` (D's owner, then a root delegate).

Departure from H9: this works only if the merge actor is a realm service, not the owner's laptop, and only under a delegation the owner signed beforehand.

**C finds under-specification.**
1. C's agent `out(question{X, locus})`, ideally with a proposed `test-kit` that is red against A@expanded. C's obligation → `blocked_on(question)`.
2. Step 8 is blocked by `absent(question open)`.
3. A answers with `change X'{d1→d1', parents: X, answers: Q}`, kit K_A', and `supersede{d1 → d1'}`.
4. Evidence keyed to d1 no longer matches any guard. A rule outs `verify-request`s re-running B's already merged commit against K_A'. If green, B stays proven at the cost of runner minutes only; if red, B's obligation reopens.

**Second overlapping change Y.**
1. `out(change Y)` fails on `absent(in-flight change on api-a)`.
2. With `stacks_on: X`: Y.from = X.to; Y's obligations are parented to X's; Y's kit contains X's, so one consumer patch can discharge both; Y's removal step additionally requires X contracted.
3. With `supersedes: X`: one `step` consumes X's open obligations, outs Y's, and bumps fences. Late patches from X claims are rejected; existing commits are re-verified against Y's kit as above.

**B green alone, broken with A.**
1. If an integration kit exists, the pair line in B's policy fails before merge.
2. If the kit arrives later: pair evidence FAILED with two subjects → the rule outs `problem{key: hash(test id, contract digest, realm pair)}`, parented to both commits (P4: one atom, idempotent on key).
3. `step{guards: present(evidence FAILED); ops: obligation(X,B) → reopened, out(task attempt+1)}`. The failing test joins B's acceptance set, so the fix must show red then green on it.
4. The problem may be claimed by A's or B's agent; the fix lands as a patch to whichever realm is at fault. If the A–C pair later shows the same cause, `supersede{absorbed: P2, into: P1}` fences claims on P2 (H7 unchanged).

## 8. Specification strength

Derived from the tuples present, not declared:

| Level | Present |
|---|---|
| S0 | prose only |
| S1 | machine schema and diff classification |
| S2 | provider compatibility kit |
| S3 | consumer-expectation kits from every known consumer |
| S4 | pairwise integration kits and a runtime old-path tripwire |

Every statement records the level and exact kit digests it ran against. **Weak spec (S0–S1):** work starts anyway; `question`s and consumer-expectation kits carry the weight; revisions and re-verification are frequent; A's removal policy should demand S3 or keep the shim. **Strong spec (S2+):** obligations go straight to patch; A can offer codemod patches to all consumers; revisions are rare; removal follows as soon as the guards match.

Departure from H5: fan-out is deterministic, but the consumer set is not complete. It stays open until removal, and only the S4 tripwire closes it.

## 9. Prototype scope

**Out:** Sigstore/SPIRE, cross-organisation federation, TEE runners, gittuf, mutation scoring, runtime tripwire, review agents, capacity or budget markets, OCM transport, multiple hubs.

**Smallest demo:** one hub binary on SQLite; three local git repos (provider A, consumers B and D); one containerised runner whose static key is listed in a root-signed `trust-policy`; two agents under different logins. It shows:
- change → fan-out → B adapts with signed red and green;
- D absent, A's agent's patch admitted by D's merge actor;
- A's removal step failing, then succeeding once both obligations are proven;
- two negative cases: an agent editing tests (the frozen kit is run instead) and self-signed evidence (the guard rejects it).

## 10. Five weakest points

1. **A signed PASS certifies the oracle that was written.** Benchmarks report 16–28% wrong-but-passing patches. The consumer's agent authors both its expectation kit and its patch, so separation of authorship is real only for the provider kit. The design labels this weakness; it does not reduce it.
2. **The runner is a single, attractive point of trust.** It needs read access to every realm and holds the only key that moves state; the May 2026 token-lifting incident is the relevant precedent. Who operates it across organisations is unsolved.
3. **Unknown consumers.** The removal guard is only as good as the `dependency` tuples. A consumer nobody declared is indistinguishable from none until production breaks; the tripwire that would catch it is outside the prototype.
4. **The hub is trusted for more than H10 claims.** Staleness, supersession and every `absent()` guard depend on its ordering and on it not withholding tuples. Delegated patches into an absent owner's repository are a supply-chain surface gated only by tests.
5. **Integration tests have no natural owner and are the flakiest kind** (about 14% in Google's data). Pairs × versions grow combinatorially, N-of-N multiplies runner cost, and every contract revision triggers a re-verification wave.