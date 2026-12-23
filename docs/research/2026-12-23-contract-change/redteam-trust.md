## (a) Findings, ranked

**1. The hub decides integrity, not just ordering.**
- **Scenario:** the hub (bug, operator or compromise) drops D's `dependency` before fan-out, or hides an open `question`, a `supersede` or a FAILED statement. A's removal step passes.
- **Consequence:** A removes the old behaviour while D still depends on it, and the record looks verifiable.
- **Design:** everything that would make the removal wrong is unsigned (`obligation`, `task`, `problem`: "Signed: no"; `dependency`: "envelope only"). `absent(...)` is a non-membership claim that no signature covers. It is silent on who checks the DSSE signature inside `present(evidence…)`. Weakness 4 concedes the point, yet §2 still says "trusted for ordering and liveness only".
- **Fix:**
  - The merge actor re-verifies the full bundle locally before pushing and signs `verdict` over bundle digest plus checkpoint rev.
  - Removal guards on each realm's signed `verdict` or `waiver`, not on obligation state.
  - A's owner signs a closed consumer-set manifest (dependency-set digest at rev N) that the removal verdict cites; consumers sign their own `dependency`.
  - Realm merge actors co-sign hub checkpoints so withholding or equivocation is detectable.

**2. PASSED proves "something exited 0", because the requester picks the inputs.**
- **Scenario:** B's agent outs an unsigned `verify-request{subjects, kits, image, phase}` naming an image whose test binary is a no-op. Or it resubmits a flaky pair run with a varied image until one shows 3/3.
- **Consequence:** a genuine runner signature on a hollow or cherry-picked run.
- **Design:** the guard is `present(evidence{subject: candidate, kit, contract: change.to})`, with no image, no command and no `absent(FAILED)`. The offline check "compares kit/contract/image digests with the policy", but the §5 policy pins neither image nor command, and the origin of `command` is silent. "No retry-to-green" holds only within one job.
- **Fix:**
  - A kit becomes a signed manifest whose digest covers tests, entrypoint, image digest and network mode.
  - Policy names kits by digest; the runner takes only subjects and kit digest from a request.
  - Add `absent(evidence{FAILED, same subject+kit+contract})`: a FAILED is sticky until the subject changes or the owner signs a `quarantine`.

**3. Tested tree ≠ merged tree ≠ running thing.**
- **Scenario:** the owner, a bot or the forge UI pushes to B's main after the candidate is built.
- **Consequence:** the step commits `verdict` and `obligation → adapted` before the push. The push then fails (state lies) or the actor rebases (an untested tree merges).
- **Design:** `rev(realm head == base)` guards hub state, and git head lives outside the kernel. So "If the head moved, the `rev` guard has already failed" is false. "Only the merge actor writes" is asserted, not enforced. "Proven once B's released commit carries pair evidence" binds a commit, not what runs against A at removal.
- **Fix:**
  - A forge ref rule admits only the merge-actor identity.
  - Push is a compare-and-swap on base, fast-forwarding to exactly the attested commit.
  - `merge-record{intent}` is followed by `{confirmed, ref read-back}`; the obligation moves only on confirmed.
  - The removal verdict enumerates the consumer commits it was proven against.

**4. Authority collapses onto one login.**
- **Scenario (a):** the agent "runs under its person's login". Injected text in a `question` or foreign patch makes B's agent out `policy v8 {require: []}` or a `waiver`.
- **Scenario (b):** D is absent. A's agent authors K_A, the patch and (no E_D exists) the expectations. `kit.author != patch.author` either blocks the delegation or is satisfied by A's second principal.
- **Consequence:** a policy downgrade nobody chose, or A self-certifying code into D's repository.
- **Design:** "signs authorship claims only" is a table entry, not a mechanism. Policy has no chaining, floor or pinning. Weakness 4 admits delegated patches are "gated only by tests".
- **Fix:**
  - Two key classes in `trust-policy`: a hardware-held owner key (policy, waiver, delegation, supersede) and short-lived agent certificates scoped to tuple kinds.
  - Independence is evaluated per person, not per principal.
  - Obligations pin the policy digest at creation; mid-flight changes may only tighten; root signs a floor policy.
  - `delegation` carries a path allowlist (no CI config, build scripts or dependency manifests), an expiry and a per-change scope.
  - Delegated patches require kits authored in D's realm before the change, at minimum regression@base derived by the runner.

**5. One static runner key, no revocation semantics, no second root.**
- **Scenario:** the runner key is lifted for three days (the May 2026 precedent) and the attacker signs PASSED at will. Root then rotates the key.
- **Consequence:** evidence, verdicts and merges issued in the window stay accepted. With two organisations, statements also replay across hubs.
- **Design:** silent on the fate of anything signed in the window. Statements carry no audience. Federation is deferred, although the pair line already needs a runner that reads both realms.
- **Fix:**
  - Revocation carries `distrust_from_rev`; a rule re-requests verification for every verdict citing evidence in that window.
  - Statements bind the space id.
  - `signers` becomes a threshold over (trust domain, role) from day one: 1-of-1 now, one runner per organisation later.

## (b) Sound; do not touch

- The runner signs and the author never does; the supervisor outside the sandbox signs the observed exit status.
- Kits are mounted read-only by digest.
- Evidence binds the merge-candidate tree, kit and contract digest; staleness comes from digest mismatch, not timestamps.
- TDD order is expressed as log facts (`kit.out_rev` < claim rev), with signed FAILED statements and red/green pairing.
- Model provenance is treated as self-declared and never load-bearing.
- Deadlines never auto-pass; they only widen who may sign a waiver.
- Root is offline and signs only `trust-policy`.

## (c) Question for the author

When A and D sit in different organisations, who operates the hub and the runner, and under whose root? Either D's organisation lets a foreign runner read its source and accepts its signature, or each side attests only its own half. The second choice makes every pair proof 2-of-2 and makes the hub operator a party both sides must witness rather than trust.