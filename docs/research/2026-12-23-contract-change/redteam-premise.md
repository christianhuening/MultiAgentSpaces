## (a) Findings, ranked

**1. The consumer oracle is either self-authored or unreachable (P2 and P3 bite hardest here).**
- Scenario: B's adaptation must update fixtures that encode the old response shape. §4.5 says "test edits inside a patch are never executed", so B needs a new kit. B has one principal, so `kit.author != patch.author` fails, or passes vacuously via person key versus agent key of the same human. For absent D nobody authors E_D, yet step 8 needs `provider-verify, kit: E_x` "per obligation". B's policy also runs `provider-compat` red/green on B, although K_A tests A.
- Consequence: deadlock, or a signed green over an oracle the implementer chose (the 16–28% class), on which A then removes.
- Design: admits it (§10.1: "labels this weakness; it does not reduce it"); silent on D's kit.
- Fix: stop authoring E_x.
  - A publishes a runnable provider fixture: A@expanded with the old path disabled.
  - The runner records the consumer's `regression@base` interactions against it and emits E_x itself (author = runner).
  - Red = regression@base fails against new-only A; green = the candidate passes.
  - Test amendments become a separate kit-delta tuple. Each statement carries `oracle: provider|pre-existing|recorded|self`, and A's removal guard ignores `self`.

**2. Removal is guarded on merge evidence, not on what is running.**
- Scenario: B, C and D are all `proven`. D's patch merged by delegation, but D's owner is away and nothing is deployed; or an undeclared consumer exists. Step 8 passes and A ships R.
- Consequence: the outage expand/contract exists to prevent, with a valid signature chain behind it.
- Design: "→ proven once B's released commit carries pair evidence"; the tripwire is out of scope (§9, §10.3). "It then pushes" is also silent on a crash between step and push, which leaves `adapted` without a commit.
- Fix: swap scope. Drop pair kits from v1 and add `old-path-quiet{window}` evidence, signed by an observer of A's shim counter and required in step 8. Split the merge into an intent step and a confirming step guarded on observed head == candidate tree.

**3. Verification cost and livelock, with no defined payer.**
- Scenario: §5 costs 9 runner jobs per attempt (1 red + 3 + 1 + 1 + 3 pair).
  - Ordinary commits to B move the head, and "the cycle repeats on the new base".
  - C's question triggers X' and a re-verification wave across all realms.
  - If a pair suite false-fails 5% per run (an assumed rate), 3/3 rejects about 14% of correct candidates.
- Consequence: the rule opens a `problem` and `task attempt+1`, and B's owner pays tokens chasing runner noise. The platform pays unbounded runner minutes.
- Design: `budget` exists, but budget mechanics are out of scope; any agent may out `verify-request`; silent on mixed k/N results.
- Fix:
  - Kernel quota in runner-minutes, charged to the requesting realm; delegated work charges A.
  - The merge actor feeds the forge's existing merge queue instead of racing it.
  - Mixed k/N results yield a `flake` tuple owned by the kit author, never a reopen.
  - A per-principal cost ledger is derived from the log.

**4. P5 leaves commons work without a payer.**
- Scenario: the A–B pair fails. §7 step 3 auto-reopens B's obligation, while step 4 says the fix lands in "whichever realm is at fault".
- Consequence: if A's shim is wrong, B, C and D each spend their own subscription on three differently keyed problems (the key includes test id and realm pair). Nobody owns triage, integration-kit authoring or the `supersede`.
- Design: "may be claimed by A's or B's agent" — may, not must.
- Fix:
  - A FAILED pair blocks the change, not the consumer.
  - `problem.default_claimant` = change owner, with a TTL before others may claim.
  - Reopening a consumer requires triage evidence: the test is green for consumer@base on the old path and red on the candidate.
  - This is consistent with P4: atomicity stays a modelling act, but someone is assigned to perform it.

**5. Half the design re-implements commodity tooling, and the prototype builds that half.**
- Re-implemented:
  - evidence matrix and removal query (Pact broker `can-i-deploy`, pending/WIP pacts);
  - fan-out (dependency bot, batch changes);
  - merge actor and `rev` guard (merge queue);
  - runner and DSSE (CI plus artifact attestations);
  - timers (workflow engine).
- Gained — one cross-owner ordered log in which:
  - a contract or kit revision mechanically stales evidence in every repo;
  - a leased, fenced claim lets A's agent take D's task and rejects the late commit;
  - removal is one `absent()`-guarded decision over obligations, questions and dependencies at one revision;
  - silence is a state.
- Over-engineered for v1: own runner, pair kits, `stacks_on`/`supersedes` (reject Y until X contracts), S-levels, waiver escalation.
- Fix: use existing CI as the runner, named in the root-signed `trust-policy` as (issuer, repo, workflow@ref), and surface the verdict as a required check on a real forge.
- Demo a sceptic needs:
  - a mid-flight revision re-earns B's evidence with zero tokens;
  - hub and merge actor are killed mid-merge with no double merge and no lost obligation;
  - an expired-fence patch is rejected after takeover;
  - removal is blocked by one live old-path call;
  - the cost ledger is printed.

## (b) Sound; do not touch
- Signed evidence, not narrative, moves state. The observer signs, not the job. Statements bind candidate tree, kit, contract digest and fence.
- "Pre-dates" is a log revision, combined with a signed red on base.
- Only principal independence is enforced; provider diversity is advisory.
- The deadline never auto-passes; it only widens who may waive. The consumer set stays open until removal.
- Digest-keyed staleness re-runs merged commits before reopening anything.

## (c) Question for the author
When A, B, C and D sit in different organisations, who operates and funds the root of trust and the runner? And will each owner accept an always-on merge actor holding write credentials that lands another organisation's agent patch, on tests alone, while they are away? The design can encode either answer; it cannot choose.