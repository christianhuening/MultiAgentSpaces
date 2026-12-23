# MAS proposal: the notarised commons (federation-of-principals angle)

Basis: the five research briefs plus one look at `/home/user/MultiAgentSpaces` (empty apart from `LICENSE`). Nothing was built or run. Crate names without a version in the briefs (`ed25519-dalek`, `hpke`, `biscuit-auth`) are from memory and unverified.

## 1. Thesis
**The space is a notary between sovereign principals, not a scheduler over workers.**
- Every tuple is a signed statement by an agent acting for a named principal.
- Every unit of work leaves the space only because a capacity owner's own machine pulled it under that owner's local policy.
- The hub orders, enforces and records. It never thinks, never holds a provider credential and never pushes work.

**Choice: a hosted hub with sovereign edges.** I reject peer-synchronised spaces because:
- `take` is non-monotonic and needs one total order.
- Embargoed findings should not replicate to every laptop.
- Personal machines are intermittent.

**Given up:** offline claiming, global throughput optimisation (nobody can assign work), semantic matching in the kernel, exactly-once execution, and hiding match fields from the hub operator.

## 2. Tuple model
```
Tuple {
  id: Ulid, rev: u64,             // kernel-stamped position in the space log
  space, kind: "finding@1",
  fields: [Scalar],               // positional: str | i64 | bool | digest | time | principal
  payload: Cbor | Sealed(HPKE),   // self-contained brief; large artefacts by digest in a CAS
  labels: { data_class, taint, allowed_billing },
  prov: { agent, principal, station, harness, provider, model, billing_path,
          derived_from: [TupleId], trace_id },
  idem_key, expires_at,
  sig                             // Ed25519 over canonical CBOR of everything above except id/rev
}
```
- **Identity chain:** a principal root key (a person or an org) delegates to a station key (one machine), which delegates to a per-claim agent key. Delegations are attenuable capability tokens, Biscuit-style.
- **Schemas** are themselves tuples: `("schema", kind, field_types, payload_schema)`. The kernel validates every `out` against them.
- **Kernel-derived metadata:** the kernel computes `taint` and lineage depth from `derived_from`. It does not trust the author's claim.
- **Matching:** same kind and arity; each field is an actual, a typed formal, or a prefix/range.
- **Provenance predicates:** a fixed, small set over `prov` and `labels`, for example `prov.provider != $x` or `prov.principal != $y`. No CEL in the kernel.
- **Capability intersection:** every template is silently intersected with the caller's capability. A tuple you may not read cannot match for you.

## 3. Operations
| Linda | MAS | Semantics |
|---|---|---|
| `out` | `out(t)` | Signed, schema-checked, idempotent on `idem_key`. Returns `Busy` when the principal's quota for that space is full. |
| `rd` | `rd(tmpl, timeout)` | Blocking, non-consuming. |
| `in` | `take(tmpl, lease, timeout) -> Claim{tuple, fence}` | The tuple becomes invisible, not deleted. Waiters are served by deficit round-robin per principal, FIFO within a principal. |
| — | `renew(claim)`, `release(claim, checkpoint?)` | Heartbeat; voluntary return, for example on `limit_hit`. |
| — | `done(claim, outs[])` | The only transaction: consume the claim and write the results atomically, conditional on the fence. Rejected without a `usage` tuple in `outs`. |
| `inp`/`rdp` | `try_take`/`try_rd` | Kept. They are linearizable because the hub is the single order. |
| `eval` | dropped | A live tuple is a claimed `task` plus heartbeat, run by an external station. |
| — | `out_if_absent(tmpl, t)` | Insert-if-absent, used for deduplication. |
| — | `scan(tmpl, at_rev)`, `watch(tmpl, from_rev)` | Consistent bulk copy, and an ordered resumable stream. |

- **Spaces** are flat and named. A space is the unit of trust: it has a membership, a policy and a key epoch.
- **TTL** is mandatory on every tuple.
- **Session-bound tuples** (capacity, presence) are retracted when the station's session dies, as in Syndicate.

**Crashed claimant:**
1. The lease expires, or the station session drops and its leases shrink to a short grace period.
2. The tuple reappears with `attempt + 1` and the previous `checkpoint` attached.
3. A late `done` carrying the stale fence is rejected.
4. External side effects are named after the claim id (branch `mas/<claim>`), so orphans can be detected and removed.
5. After `max_attempts` the tuple becomes `("dead", …)` and waits for a human.

## 4. Persistence, consistency, topology
- **Source of truth:** one append-only, hash-chained log of signed operations per space. The tuple table is a materialised view of it.
- **Hub:** `mas-hub`, single writer, linearizable. SQLite in WAL mode for the prototype, Postgres later. No Raft and no BFT.
- **The hub is auditable and replaceable.** It signs periodic checkpoints of each chain head. Any member can mirror the log, verify authorship offline, and re-host the federation elsewhere. The hub is trusted for ordering and availability, not for authorship, and not for sealed content.
- **Stations:** `mas-station` runs on each principal's machine, or as a pod for an org principal's API workers. It dials out over gRPC with mTLS and has no inbound port. It holds the keys, the owner's policy, the provider credentials, the workspaces and the sandbox.
- **Agents never talk to the hub.** A harness sees only a local MCP server on the station. The station attenuates each call, signs it and forwards it.

## 5. Agent runtime
- **Agent:** one harness session for one claim, with fresh context and a per-claim key. It is disposable. Continuity lives in tuples, never in conversation history.
- **Role:** a manifest that names the take template, the allowed output kinds, the harness requirements and the default budget.
- **Standing responsibility:** `("charter", realm, role, invariant, budget_per_window)`, a long-lived tuple renewed by its owning principal. The invariant is a statement about the space, for example "no `finding` in `repo/*` older than 48 hours without a `triage`". Deterministic reconcilers `watch` for violations and `out` task tuples. Stations `rd` the charters and run role loops for those their policy accepts.
- **One-shot goal:** `("goal", gid, acceptance_template, budget, deadline)`.
- **Done** means a tuple matching the acceptance template exists whose `prov.principal` and `prov.provider` both differ from the worker's. A worker's self-report never closes anything.
- **Bounds on runaway work:**
  - Each task carries a budget of tokens, wall time and attempts.
  - The kernel caps lineage depth and fan-out per parent.
  - Each principal has an `out` rate quota per space.
  - Each station enforces its owner's cap on share of window.
  - Missing usage means `done` is rejected.

## 6. Consumption
- **Adapters:** `ApiHarness` (`genai` or `anthropic` with our own tool loop), `CliHarness` (`claude -p --output-format stream-json`, `codex exec --json`), and ACP later.
- **Normalised events:** `progress | usage | limit_hit{resets_at} | refused | done`.
- **Billing path** is pinned explicitly and recorded in every `usage` tuple. There is no silent fallback between plan and key.
- **Subscription mode** is the owner's logged-in, unmodified CLI spawned on the owner's machine. Tokens never leave it. It is opt-in and defaults to attended operation (running only while the owner is present).
- **Provider terms are an open risk.** The briefs flag continuous or collaborator-authored use on personal plans as ambiguous. Get written provider confirmation before relying on it.
- **Gemini consumer logins** are treated as API-key only.
- **Capacity** is a session-bound tuple: `("capacity", station, principal, mode, harness, tier, headroom_bucket, resets_at)`. Buckets are coarse because plan quotas are opaque.
- **Owner policy** is a local TOML file, never a tuple. It lists repo allowlist, kinds, data classes, duty hours and maximum share of window. The station turns it into its take templates.
- **Fairness:** an append-only `ledger` space records what each principal contributed (tasks, tokens, estimated API-equivalent dollars) and what their repos consumed. It weights the round-robin on the demand side. It is never used for settlement or credit, which would amount to resale.

## 7. Security and trust
- **Authentication:** mTLS for the station, plus a signature and capability check on every operation.
- **Authorisation:** policy tuples per space, changed only by k-of-n owner signatures. Rights for `rd`, `take` and `out` are separate per kind and role, with label ceilings.
- **Prompt-injection containment:**
  - Anything derived from repository, issue or advisory text is `taint=untrusted`.
  - A claim whose inputs are tainted may only `out` kinds from a reader set with closed schemas (enums, digests, bounded strings).
  - Privileged actors (the PR actor, the disclosure sender) are deterministic non-LLM code. They take only tuples signed by a human key.
- **Confidentiality:** three tiers of space.
  - `commons`: coordination.
  - `repo/<name>`: internal.
  - `embargo/<fid>`: need-to-know membership, payloads sealed with HPKE to member station keys, fields reduced to opaque ids, `allowed_billing = api-commercial`.
- **Cross-model verification** is enforced by the kernel. The `review` take template is forced to carry `prov.principal != author.principal` and `prov.provider != author.provider`.
- **Human gates:** only keys marked human may `out` an `approval`, through `mas approve`. An approval is required before a PR to a repository the group does not own, before disclosure, and before merge.

## 8. Walk-through
1. The ingest reconciler runs `out_if_absent(("finding", fp, …), ("finding", f1, fp, "repoA", "sqli", "high"))` in `repo/A`. The tuple is tainted.
2. Dana's station takes `("task", "triage", f1)` on her subscription. Her agent calls `done` with `("triage", f1, reachable=true, evidence_digest)` and `usage`.
3. A deterministic rule opens `embargo/f1` and moves the lineage there.
4. An org API station takes the proof task. The sandbox adjudicates, and the result is `("proof", f1, pov_digest, reproduced=true)`.
5. Lee's API station takes the fix task and hits `limit_hit`. It calls `release` with a checkpoint. Another API station resumes and writes `("patch", p1, f1, diff_digest, base)`.
6. The verifier, a sandbox with no LLM that the patch author cannot influence, writes `("verified", p1, build, tests, pov_blocked)`.
7. A reviewer takes the review task. The kernel requires a different principal and a different provider. Result: `("review", p1, ok)`.
8. A human runs `mas approve p1`, producing `("approval", p1, human, scope)`.
9. The PR actor takes the approval, mints a short-lived GitHub App token, and writes `("pr", p1, "repoA", 123, open)`.
10. After merge the system writes `("vex", f1, …)` and new `sibling` findings, and the goal's acceptance template is satisfied.

## 9. Rust shape
Crates:
- `mas-core`: tuple, template, matcher, capability and policy types.
- `mas-crypto`: `ed25519-dalek`, `hpke`, `biscuit-auth`.
- `mas-log`: hash chain and checkpoints.
- `mas-store-sqlite`, `mas-store-tests`.
- `mas-hub`: `tonic` 0.14, plus `axum` SSE for the audit UI.
- `mas-proto`.
- `mas-station`: local `rmcp` server, policy, leases, ledger.
- `mas-harness`, `mas-sandbox` (`bollard`).
- `mas-roles-vuln`, `mas-cli`.
- `mas-operator`: later.

```rust
trait Space {
  async fn out(&self, t: Signed<Tuple>) -> Result<Rev, OutError>;
  async fn rd(&self, t: &Template, wait: Duration) -> Result<Option<Tuple>>;
  async fn take(&self, t: &Template, lease: Duration, wait: Duration) -> Result<Option<Claim>>;
  async fn done(&self, c: Claim, outs: Vec<Signed<Tuple>>) -> Result<Rev, Fenced>;
  async fn release(&self, c: Claim, ckpt: Option<Digest>) -> Result<()>;
  fn watch(&self, t: &Template, from: Rev) -> impl Stream<Item = Event>;
}
trait Harness {
  fn caps(&self) -> HarnessCaps;                  // mode, provider, billing_path, tools
  async fn quota(&self) -> Headroom;
  fn run(&self, brief: Brief, cancel: CancellationToken) -> impl Stream<Item = HarnessEvent>;
}
trait OwnerPolicy { fn templates(&self, cap: &Headroom) -> Vec<Template>; }
trait Kernel { fn admit(&self, op: &SignedOp, cap: &Capability, pol: &SpacePolicy) -> Result<Stamp, Deny>; }
```

## 10. Prototype scope
**Included:**
- One hub on SQLite.
- Three principals: two laptop stations using the subscription CLI, and one API-key station in a pod.
- Signed tuples, capabilities, and separate `rd`/`take`/`out` rights.
- `take`, `renew`, `done`, `release`, `out_if_absent` and `watch`.
- Taint propagation.
- One embargo space with sealed payloads.
- The ledger.
- Roles for triage, fix and review, plus a deterministic verifier.
- `mas approve`.

**Excluded:** Postgres and high availability, the Kubernetes operator, ACP and A2A, fuzzing-based proof, propagation to sibling repositories, and the k-of-n policy ceremony (a single owner key stands in).

**Demo:**
1. Seed a vulnerable repository.
2. Kill a station in the middle of a fix and show the lease expire and another station resume from the checkpoint.
3. Force a `limit_hit` and show the same hand-off.
4. Show the kernel refuse a same-provider review.
5. Show a tainted agent denied an `approval` write.
6. Show the per-principal ledger.
7. Run `mas verify-log` against a mirrored log.

## 11. Top five risks
1. **Provider terms.** The federated subscription model may be judged outside "ordinary, individual usage". If so, the headline feature shrinks to attended-only use, or disappears.
2. **Security machinery crowds out usefulness.** Signatures, capabilities, sealing and taint are a lot to build before the first fix lands, and key management may deter contributors.
3. **Pull-only claiming leaves work stranded.** Nobody can be made to take dull or expensive tasks, embargo spaces have few eligible stations, and latency is unbounded when owners are away.
4. **Hub metadata and trust.** Match fields, timing and membership are visible to whoever operates the hub. Sealing protects payloads only, and "replaceable" is not the same as "trustless".
5. **Provenance is not correctness.** A different provider reviewing a patch gives decorrelation, not proof. `billing_path` and `provider` are attested by the station itself. Kernel-forced diversity and attribution can create false confidence without strong deterministic verification behind them.