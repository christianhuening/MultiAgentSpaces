# MAS as a control plane: proposal (cloud-native angle)

## 1. Thesis
**The space is a system of record, not a mailbox.** Tuples are durable, typed, versioned objects in one linearizable log. Agents are level-triggered controllers that close the gap between declared and observed state. Linda keeps what makes it valuable: associative matching, generative (anonymous, time-decoupled) communication and pull-based consumption. Destructive `in` is replaced by leased claim + compare-and-swap.

Deliberately given up:
- Linda's minimalism and schemaless openness.
- Emergent, unstructured swarm behaviour.
- Availability under partition: the design is CP with a central kernel.
- Cheap ephemeral chatter: every write is logged and audited.

## 2. Tuple model
```
Tuple {
  space, kind, id (ULID), rev (global monotonic u64), generation,
  fields[],      // named, typed, indexed scalars declared by the kind
  spec,          // desired state, written by the author
  status,        // observed state: phase + conditions[], written by controllers/workers
  labels, owner_refs[],   // derivation graph, cascade GC
  dedup_key,     // unique per (space, kind)
  lease { holder, expires_at, attempt, token },
  expires_at,    // TTL
  provenance { principal, owner, worker, harness, model, billing_path,
               trace_id, cause_rev, depth, taint, data_class }   // kernel-stamped
}
```
- **Kinds are registered schemas, like CRDs.** Each declares a JSON Schema for spec/status, its indexed fields, a phase state machine, a dedup-key expression, retention and a default data class. Unregistered kinds are rejected.
- **Large artefacts** go to a content-addressed blob store; tuples carry digests.
- **Template** = `(space-prefix, kind, per-field actual | typed formal | prefix/range, label selector, optional CEL residual)`.
- **Matching:** `kind` replaces Linda's arity/type signature, indexed fields select candidates, CEL only filters the residue. `id` exists for CAS and references, but workers find work by content, never by address.

## 3. Operations
| Linda | MAS | Semantics |
|---|---|---|
| `out` | `out(tuple, idempotency_key)` | Schema-, policy- and quota-checked. Returns the existing tuple on a `dedup_key` hit (insert-if-absent). **Can be refused** on quota: bounded space. |
| `rd` | `rd(template, timeout)` | Blocking, non-consuming. |
| none | `scan(template, at_rev)` | Consistent snapshot (copy-collect); solves multiple-rd. |
| notify | `watch(template, from_rev)` | Ordered, resumable, with bookmarks; periodic relist is mandatory. |
| `in` | `claim(template, ttl)` | Atomically sets a lease on one match. The tuple stays visible to `rd`/`scan` but not to other claims. Returns a fencing token. Waiters are served FIFO within priority class. |
| none | `renew`, `release(reason)` | Heartbeat; voluntary give-back. |
| none | `txn(guards[(id, rev \| token)], ops[])` | Atomic multi-op; the only way to complete or delete. |
| `inp`/`rdp` | dropped | `scan … limit 1` answers "absent at rev N", which is well defined. |
| `eval` | dropped | A live tuple is a `Task` with a lease and heartbeat, run by a supervised external worker. |

Also: hierarchical named spaces (`org/project/repo`) carrying policy and quota; TTL on every kind; separate rights for `update-spec` and `update-status`.

**Crashed claimant.** Heartbeats stop. At `expires_at` the kernel reaper commits `LeaseExpired`: lease cleared, `attempt+1`, tuple claimable again after backoff. A zombie's later `txn` fails its token guard. External side effects embed the token (branch `mas/<task>/<attempt>`), so orphans are identifiable and discardable. After `max_attempts` the phase becomes `DeadLettered` and a human-visible condition is set. `Checkpoint` tuples owned by the Task let the next claimant resume.

**Is the departure worth it?** Yes. Every missing Linda property (claim state, atomicity, identity, enumeration, failure semantics) is one that the surveyed agent systems reinvent badly with lock files. The cost is that this is no longer a four-verb model.

## 4. Persistence, consistency, topology
- **Source of truth:** an append-only event log ordered by `rev`. Current-state tables are a materialised view. Replay gives audit, time-travel debugging and deterministic controller tests.
- **Prototype:** one `mas-server` process, SQLite in WAL mode behind a single writer thread, local blob directory. All operations are linearizable. Throughput is not a concern because LLM calls dominate.
- **Later:** Postgres behind the same `TupleStore` trait and conformance suite.
- **Connectivity:** everyone dials out to the server, so laptops behind NAT work. Native workers and controllers use gRPC streaming (`tonic`), harnesses use MCP tools (`rmcp`), UI and CLI use HTTP + SSE (`axum`).
- **Partition:** a cut-off worker cannot claim, and its lease expires. No federation in v1.

**Kubernetes later, never required:**
- Tuples do **not** live in etcd: wrong size, churn and query model.
- `mas-server` runs as a Deployment against CloudNativePG.
- `mas-operator` (kube-rs) projects `Space`, `AgentPool` and `Realm` CRDs into tuples.
- API workers are Deployments scaled by KEDA on claimable-Task depth.
- Sandboxes are Jobs under a gVisor RuntimeClass.
- SPIFFE for worker identity, OTel Collector for telemetry, agentgateway for API-key budgets.

## 5. Agent runtime
- **Agent = role × capacity.** An `AgentRole` tuple holds the claim template, brief template, tools, output kinds and budget. A worker supplies a harness.
- **Deterministic controllers decide what work exists.** They are plain Rust with no LLM. They derive `Task` tuples from state, with id = `hash(role, subject, generation)`, so re-derivation is idempotent.
- **LLM workers only execute Tasks.** This is the validation choke-point that the Cursor and Google lessons demand.
- **Task = self-contained brief:** objective, evidence digests, constraints, output schema, requirements. One Task is one fresh harness session.
- **Standing responsibility = `Realm`.** It is a selector plus invariants ("every Finding ≥ high in `org/*` reaches a terminal disposition within SLO") plus a budget per window. It never completes; resync emits Tasks for each gap.
- **One-shot = `Goal`.** `spec.acceptance` is a set of predicates over tuples. Done means an acceptance controller sets `Complete=True` from evidence tuples, never from worker self-report.
- **Bounding burn:**
  - `Budget` tuples per goal, realm, owner and space; a reservation is decremented inside the claim transaction and reconciled from `Usage` tuples.
  - `max_attempts`.
  - Kernel-stamped derivation `depth` cap.
  - Per-principal `out` quotas and claim concurrency.
  - `Backpressure` tuples published on 429s.
  - An exhausted budget sets a `BudgetExceeded` condition and blocks further claims.
- **Observability:** every operation is a span; `trace_id` travels in provenance, giving one trace per finding across workers. Metrics come from the log.

## 6. Consumption
```rust
trait Harness {
  fn capabilities(&self) -> Capabilities;
  async fn quota(&self) -> Quota;
  fn run(&self, brief: Brief, cancel: CancellationToken) -> BoxStream<'_, HarnessEvent>;
  // HarnessEvent: Progress | Usage | LimitHit{resets_at, kind} | Refused | Done
}
```
- **One protocol, two worker classes.**
  - `api`: runs anywhere, key held locally or behind a gateway.
  - `seat`: runs on the owner's machine and spawns the owner's own logged-in, unmodified CLI. The server never sees credentials and never pushes work.
- **Capacity.** Each worker holds a lease-bound `Capacity` tuple (mode, tier, tools, coarse headroom bucket, `resets_at`). It vanishes when the worker dies.
- **Owner policy.** Claim templates are intersected with `OwnerPolicy`: repo allowlist, data class, duty cycle, share of window.
- **Limit hit mid-task.** The worker writes a `Checkpoint` and releases; any eligible worker continues.
- **Billing path** is recorded in every `Usage` tuple, with no silent fallback.
- **Fairness.** A per-owner ledger of API-equivalent cost exists for transparency only, never settlement. Claim admission is deficit-weighted so no owner's goals monopolise others' seats.
- **Stance.** API mode is the default. Seat mode is per-person opt-in at the owner's risk, because provider terms are volatile and "ordinary individual usage" is ambiguous for continuous fleets. Get vendor confirmation before relying on it.

## 7. Security and trust
- **Principals:** human (OIDC), worker (credential bound to an owner), controller. RBAC is space × kind × verb, enforced in the kernel.
- **Prompt-injection containment:**
  - Tuples derived from untrusted text are stamped `taint=untrusted`, and taint propagates along `cause_rev`.
  - Reader roles have no secrets and no egress.
  - Privileged actors consume only schema-validated fields and digests, never free text.
- **Confidentiality:** `data_class` (TLP) plus `allowed_providers` are checked at claim time. Embargoed findings go only to commercial-terms API workers. Blobs are encrypted at rest.
- **Human gates:** the kind's state machine requires an `Approval` tuple that only a human principal may `out`. Gates sit before disclosure, before PRs to foreign repos and before merge.
- **Credentials:** short-lived per-repo tokens are minted only for the PR actor, after `Approval`.

## 8. Walk-through: one finding
1. Ingest: `out(Signal{osv, repo, commit, digest})`, tainted.
2. Dedup controller: `out(Finding{dedup_key = CVE×repo×path})`. A duplicate returns the existing tuple.
3. Finding controller sees no `Triaged` condition: `out(Task{triage})`.
4. Worker `claim(Task{triage, requirements ⊆ capacity})` and heartbeats. Then `txn[guard token]{ out(Triage{reachable, evidence}); Task→Succeeded; out(Usage) }`.
5. If not reachable: `out(Vex{not_affected})` and the Finding is `Closed`. Otherwise `Task{proof}`, and the sandbox, not the LLM, adjudicates `Proof{pov_digest, reproduced}`.
6. `Task{fix}`: the claim transaction also takes the per-repo `WriteLock` lease (single writer). A seat worker hits its 5h limit, writes a `Checkpoint` and releases. An API worker claims attempt 2 and commits `Patch{diff_digest, base, author_model}`.
7. Verify controller (deterministic sandbox job): `Verified{build, tests, pov_blocked}`.
8. `Task{review}` requires `provider ≠ author provider`: `Review{ok}`.
9. Human: `out(Approval{pid, scope})`.
10. PR actor claims, mints a token, opens the PR, `out(PR{number})`. CI events re-enter as Signals; revisions are bounded.
11. On merge: `out(Vex{fixed})`. The propagation controller scans SBOM tuples and creates sibling Findings.

## 9. Rust shape
Crates:
- `mas-core`: types, template, matcher, schema registry
- `mas-store-sqlite`, `mas-store-tests`: backend and conformance suite (proptest, turmoil)
- `mas-server`: kernel, reaper, waiters, RBAC, tonic + axum + rmcp front ends
- `mas-proto`, `mas-client`
- `mas-controller`: reconcile runtime, à la kube-runtime
- `mas-harness`: api via `genai`, CLI stream-json; ACP later
- `mas-worker`, `mas-sandbox` (bollard)
- `mas-vuln`: kinds, controllers, roles
- `mas-cli`
- later: `mas-store-pg`, `mas-operator`

```rust
trait TupleStore {
  async fn commit(&self, txn: Txn) -> Result<Commit>;
  async fn claim(&self, t: &Template, who: &Principal, ttl: Duration) -> Result<Option<Claimed>>;
  async fn scan(&self, t: &Template, at: Option<Rev>, page: Page) -> Result<Snapshot>;
  async fn events(&self, from: Rev, max: usize) -> Result<Vec<Event>>;
  async fn expire(&self, now: Timestamp) -> Result<Vec<Event>>;
}
trait Controller {
  fn watches(&self) -> Vec<Template>;
  async fn reconcile(&self, subject: TupleRef, space: &Space) -> Result<Requeue>;
}
```

## 10. Prototype slice
**In:**
- Single binary with SQLite.
- Operations: `out`, `rd`, `scan`, `watch`, `claim`, `renew`, `release`, `txn`, plus the reaper.
- About eight kinds: Signal, Finding, Task, Patch, Verified, Approval, Usage, Capacity.
- Three controllers: dedup, finding, verify.
- Two workers: one API-key, one seat driving a local CLI.
- Docker sandbox, token budgets, OTLP traces, `mas` CLI with `approve` and `log --replay`.

**Out:** Postgres/HA, operator, RBAC beyond static tokens, proof generation, propagation, VEX, real PRs to foreign repos, A2A/ACP.

**Demo:** two demo repos with a seeded vulnerable dependency.
1. Inject an OSV signal.
2. Follow one trace from finding to triage, fix, verification and human approval, ending in a local branch.
3. `kill -9` the fixer mid-task and show lease expiry and takeover.
4. Exhaust a budget and show the claim being refused.
5. Replay the log.

## 11. Top five risks
1. **Mini-Kubernetes before product proof.** Schema, registry and controller machinery may eat the prototype budget before any agent does useful work.
2. **Orchestrator in disguise.** Deterministic controllers encode the pipeline and sacrifice the opportunistic volunteering that makes blackboards interesting. The fair "why not Temporal, or CRDs plus Jobs?" question has only one answer: associative pull with capacity matching.
3. **Typed envelope, untyped substance.** Semantic drift and convergent duplicate work live in payloads and blobs, where leases and CAS do not reach. Dedup-key quality decides everything.
4. **Central CP kernel.** It is a single point of failure, offline seat workers are useless, and fencing cannot be enforced on GitHub, so at-least-once delivery can still produce duplicate PRs.
5. **Seat mode may not survive provider terms.** Capacity signals are opaque and the fairness ledger rests on client-side estimates. The differentiating requirement could collapse to API-only.