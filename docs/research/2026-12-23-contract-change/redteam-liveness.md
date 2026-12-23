## (a) Findings, ranked

**1. `proven` is a point-in-time fact used as a standing one (skew, regression, rollback).**
- **Scenario:** B is `proven` at b7. Later B merges an unrelated patch that reintroduces an old-path call, or B's deploy rolls back to b5, or its fleet is half b5. A's step 8 still passes.
- **Consequence:** A removes the old behaviour and a known, "proven" consumer breaks. If `proven` instead lapses whenever a head moves, the N-way conjunction over independently moving heads never holds and removal livelocks.
- **Design:** silent. "→ proven once B's released commit carries pair evidence" names one commit. Step 8 guards state plus provider-verify only; pair(A@R, x@released) is in step 7 but not in the guard. Deployment is not modelled.
- **Fix:** ratchet. On `proven`, E_x and integration(A,x) join realm x's mandatory regression kit until X is `contracted`, making `proven` monotone under the single-writer rule. Add a merge-actor-signed `floor{realm, min deployable commit}` that step 8 requires ≥ the proven commit.

**2. Undischargeable obligations loop forever.**
- **Scenario:** (i) B's existing tests mock A's old response. Policy demands `green: regression@base` and "test edits inside a patch are never executed", so every correct adaptation is red. (ii) D was fanned out from a static `dependency` hint but never calls the changed path, so the `red` line cannot be met. Lease expires → attempt+1 → reclaimed.
- **Consequence:** unbounded attempts on the owner's own subscription (P5), three runner runs each; removal is blocked for a reason nobody can see.
- **Design:** `budget{max attempts}` exists, but exhaustion behaviour, regression-kit amendment and no-op discharge are all silent.
- **Fix:** three rule-driven exits.
  - `discharged-noop`: green on the unpatched head with K_A + E_x, red waived.
  - `kit-amendment`: lists retired tests, authored by a principal ≠ patch author, out before the claim.
  - Budget exhaustion → obligation `exhausted` plus one `problem` atom, no further task.

**3. Flakes poison and amplify.**
- **Scenario:** one of three pair runs fails spuriously. The `verify-request` dedup key is (subjects, kits, image, phase), so that tree can never be re-run. The FAILED evidence fires "obligation(X,B) → reopened, out(task attempt+1)" and the test joins B's acceptance set.
- **Consequence:** B's agent burns tokens on a non-bug it cannot show red for. Agents learn to perturb the tree to get a fresh run, which is retry-to-green by other means. At Google's 1.5% per-run rate, an 18-run removal wave (3 consumers × 2 kits × 3) has a false FAILED about 24% of the time, and every contract revision re-rolls for all realms.
- **Design:** "N-of-N runs with no retry-to-green; failures signed" is right for integrity and silent on liveness.
- **Fix:** mixed n/N, or FAILED after PASS on identical subjects+kit, becomes `suspect`. A rule requests one confirmation batch keyed by a nonce charged to `budget`. Reopen only on reproduced failure; otherwise a kit-author-signed `quarantine{test}` that lowers the recorded `spec_level`.

**4. Revision and stacking semantics deadlock the lineage.**
- **Scenario:** C's question leads A to out X'{d1→d1'} plus supersede(d1).
  - Step 1's guard `absent(change{contract: api-a, in-flight})` rejects X' itself.
  - If admitted, obligations are keyed (change, realm). X's need `evidence{contract: change.to}` = d1, now superseded, so they can never reach `proven`; fan-out on X' creates a duplicate set.
  - B's d1 claim is not fenced (the fence bump is specified only for `supersedes`), so B pays for work rejected at merge.
  - D stalls: Y "additionally requires X contracted" and every later change must stack, so one straggler blocks the whole lineage.
  - `question` ("any participant") and `problem` ("rule or agent") block steps and have no stated closer.
- **Consequence:** the contract freezes behind its slowest or noisiest participant, and shims accumulate.
- **Fix:**
  - Key obligations on (contract lineage, realm) with a target digest. A revision or stack advances it in one `step` that also bumps task fences.
  - Y's removal collapses X: remove d0 and d1 together once the lineage obligations reach head.
  - Only the contract owner closes questions; problems close on evidence. Both carry a TTL that escalates.

**5. Hub state and the outside world diverge.**
- **Scenario:** the merge `step` commits `verdict` and `obligation → adapted`; "It then pushes". The actor crashes, or a human or bot pushed to B meanwhile (the `rev` guard checks a tuple, not git). Separately, the hub is down for six hours and every lease expires together.
- **Consequence:** an obligation is adapted with no commit behind it, and A's removal can be admitted on it. On recovery there is mass attempt+1, fences void hours of paid inference, and claims stampede. On busy repositories every foreign commit restales red+green+pair, which is starvation.
- **Design:** "If the head moved, the rev guard has already failed" assumes a sole writer that nothing enforces. Outage is silent.
- **Fix:**
  - Two-phase merge: fenced `merge-intent` → push with lease → second `step` writes `merge-record` and the state change from the observed head. A reconciler rule resolves orphan intents.
  - Branch protection plus a merge queue, verifying on the queue tip.
  - Leases count hub-serving time, with a recovery grace period.
  - A patch from an expired but unreclaimed claim stays admissible.

## (b) Sound; do not touch
- Removal as a failing guard retried on `watch`: with no scheduler or coordinator, there is no orchestration deadlock.
- "The deadline never auto-passes" and silence as a visible state.
- Evidence binding the merge-candidate tree, obligation, fence and attempt; staleness by digest rather than by timestamp.
- Idempotent fan-out keyed (change, realm) with an open `watch(dependency)`.
- Verification and delegated patches needing none of D's inference.
- Signed failures.

## (c) Question for the author
When the deadline passes and a consumer is still unproven, or proven but able to roll back below its proven commit, is contracting the provider's right or a privilege each consumer grants? Whoever loses carries the cost (A the shim indefinitely, or D the breakage). Findings 1 and 4 need that decided before any deadline policy can be terminal.