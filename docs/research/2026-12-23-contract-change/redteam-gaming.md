## (a) Findings, ranked

**1. The party that wants the obligation gone authors the oracle that discharges it.**
- **Scenario:** D is absent. A's agent claims D's task and outs the patch. `E_D` does not exist, so A's agent writes it too; A already authored `K_A`. D's regression kit mocks A's client and stays green. The same happens when B's agent writes a one-assertion `E_B`, or when a kit auto-skips for lack of a cluster or secret and reports PASSED.
- **Consequence:** A's removal guard `present(evidence{provider-verify, kit: E_x})` is satisfied and A removes the old behaviour, so D breaks in production. An empty kit also lifts the label to S3.
- **Design:** it concedes the point ("separation of authorship is real only for the provider kit… labels this weakness; it does not reduce it"). It is silent on skips and on who authors `E_D` under delegation. Spec level is "derived from the tuples present", i.e. presence, not content.
- **Smallest fix:** three runner-computed non-vacuity checks, none of them authored.
  - Manifest equality: PASSED only if `passedTests` equals the kit's declared test ids, with zero skipped.
  - Negative control: the unadapted consumer at base against A@R must be red on the same kit, otherwise the evidence is marked non-discriminating and cannot discharge.
  - Wire coverage: a recording proxy on the pair link lists the contract operations exercised, and policy requires every diffed operation the consumer hit at base.
  - Delegation never covers kit authorship. Derive the S-level from these checks.

**2. Policy, command and regression kit are softer than the tests.**
- **Scenario (harness):** B's agent outs a `verify-request` naming an image with a patched harness, or a command with `--skip`.
- **Scenario (regression kit):** a correct migration necessarily breaks `regression@base`, because fixtures encode the old shape. B's agent outs a replacement kit that also drops three unrelated assertions.
- **Scenario (policy):** the owner key sits beside the agent on the laptop, and policy v8 drops the `pair` line.
- **Consequence:** valid signatures over a weakened oracle.
- **Design:** the offline check "compares kit/contract/image digests with the policy", but the sample policy pins neither image nor command. Agents may out `verify-request`. The regression-kit amendment path is silent, and as written `independence` either deadlocks every migration or is waived. Mid-flight policy change is silent.
- **Smallest fix:**
  - Image and command come only from policy.
  - The obligation pins the policy version at fan-out; later versions may only add `require` lines.
  - A root-signed floor policy that realms can tighten but not lower.
  - Regression amendments limited to tests the runner observed touching diffed operations at base.

**3. Retry-to-green moves from the runner to the requester.**
- **Scenario:** the pair test fails. The agent rebases with a no-op, giving a new subject, a new dedup key `(subjects, kits, image, phase)` and a fresh 3/3 sample. Head movement re-rolls it for free.
- **Consequence:** a defect that shows in half of runs passes 3/3 with probability 12.5% per roll, about 55% after six rolls (illustrative arithmetic).
- **Design:** "N-of-N runs with no retry-to-green; failures signed as well" holds only per request. The guard is `present(PASSED)` with no memory of FAILED.
- **Smallest fix:**
  - Generalise the problem-opener rule: any FAILED gating test opens `problem{key: (obligation, kit, test id)}`.
  - The existing `absent(problem open)` guard then blocks until a diff-bearing red-to-green or a kit-owner-signed quarantine, which lowers the S-level.
  - The verdict records cumulative failures over runs for the obligation.

**4. Log order is not TDD, and a public frozen kit is a target.**
- **Scenario:** the agent writes the patch locally, fits a kit to it, outs the kit, claims, then outs the patch. Red on base is automatic for any test naming a new symbol. Separately, a patch special-cases the kit's fixture inputs or detects the sandbox.
- **Consequence:** signed red and green carry no information about intent.
- **Design:** `kit.out_rev < claim rev` orders tuples, not thinking, because inference is off-hub under P5. Nothing addresses overfitting to a readable kit, and mutation scoring is out of scope.
- **Smallest fix:**
  - Commit-reveal seeds: seed = hash of the hub checkpoint after the patch's rev, for generative tests.
  - A sealed kit partition readable only by the runner role, using existing space permissions.
  - Differential replay of A@base against A@candidate on operations the machine diff declares unchanged. The old implementation is the one oracle nobody authored.

**5. `K_A` and A's patches share one author and one misreading.**
- **Scenario:** trace steps 1 and 3 have A's agent out `K_A`, the expand patch and later R. A wrong reading of d1 is encoded in both kit and code. B, C and D adapt to the kit, and R's deletions from K_old are A's own choice.
- **Consequence:** everything is green and consistently wrong. C's `question` is the only corrective.
- **Design:** `independence: kit.author != patch.author` is contradicted by its own trace, and provider diversity is advisory only.
- **Smallest fix:**
  - Evaluate independence per `require` line; the verdict records the count of independent, discriminating oracles.
  - Removal requires at least one per obligation, plus the differential check from finding 4 on R.

## (b) Sound, do not touch
- The observer-signs runner, with the key outside the sandbox.
- Evidence bound to merge-candidate tree, kit digest, contract digest and fence, with staleness by digest.
- Kits mounted read-only by digest.
- Signed failures.
- Independence enforced on principals, not on self-declared providers.
- Silence as a visible state, and deadlines that never auto-pass.
- Non-LLM merge actors.
- Review agents kept out of attested facts.

## (c) Question for the author
With no human reading and every owner free to sign `human_approval: none` and a thin policy, whose signature sets the minimum evidence below which no obligation may discharge? Is it the root, per development system, or each realm owner? And when a realm's owner is absent, which principal that does not benefit from the removal is entitled to author that realm's expectations?