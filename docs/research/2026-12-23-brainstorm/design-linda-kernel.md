## 1. Thesis

**One operation, one timed rule, one interpreted tuple kind.** The kernel does exactly three things: (a) `step`, an atomic guarded multiset rewrite (FT-Linda's AGS) of which `out`/`in`/`rd` are degenerate cases; (b) lease expiry that *undoes* a step; (c) a check of every operation against `grant` tuples that live in the space. Budgets, capacity, registry, schedules, approvals, goals and dead-lettering are ordinary tuples moved by ordinary agents. The payoff is semantics that fit on a page, a state machine with one log-record type (replayable, property-testable, later replicable), and no feature you cannot inspect with `rd`.

**Deliberately given up:** HA in v0, a kernel scheduler and priorities, rich queries (no CEL, no payload or semantic matching), kernel-enforced budgets, push delivery, and programmable reactions inside the medium (TuCSoN-style).

## 2. Tuple model

- **Tuple:** positional fields, at most 4 KiB. Field 0 is an `Atom` kind by convention.
- **Field types:** `Atom`, `Int`, `Bool`, `Time`, `Who` (principal), `Digest` (reference into a content-addressed blob store outside the kernel), `Tmpl` (a template as a value), and `Text` (free text: never matchable, always shown to LLMs inside a data fence).
- **Envelope:** kernel-stamped, unforgeable and matchable: `id, rev, space, author, parents[]` (tuples the producing step consumed or read), `until, restores, trace`.
- **Template:** per position `Is(v)` | `Any(type)` | `Range(lo,hi)` (Int/Time only) | `Me` (the caller). The same forms apply to envelope fields. Match means equal arity and per-field agreement. There is no negation or disjunction; formals bind left to right within a step.
- **Choice rule** (a refinement of Linda's nondeterminism): lowest `rev` wins; waiters are served FIFO.
- **No schema registry:** the grant template that authorises an `out` is the schema (kind, arity, types).

## 3. Operations and semantics

```
step { guards: [in(s,T) | rd(s,T) | no(s,T)]*,  outs: [(s, tuple-expr, until?)]*,  deadline, idem }
renew(ids, until)        // author only
```

- **`step`:** all guards must hold at one instant. The kernel consumes the `in` matches and emits the outs (which may use bound formals) as one log record. It blocks until satisfiable or the deadline passes; `Timeout` asserts nothing about absence. `idem` makes retries safe.
- **`out`/`in`/`rd`** are kept as sugar. `rd` takes `limit n`; with `rev > cursor` it gives an ordered, resumable watch and complete enumeration, which solves multiple-rd without copy-collect.
- **`inp`/`rdp` are dropped.** Absence is testable only as `no(T)` inside a step, where a single writer makes it linearizable. `step{ no(X) → out(X) }` is insert-if-absent (`cas`).
- **`eval` is kept as a concept, not a spawner.** A **live tuple** is an out with `until`.
- **Expiry rule:** if a live tuple still exists at `until`, the kernel atomically removes it and restores every tuple its producing step consumed via `in`, with a new `rev` and `restores+1`. With no ins this is plain TTL.
- **Crashed holder, precisely:**
  - Claim: `step{ in(ticket), in(credit) → out(("held",…,Me) until now+120s) }`.
  - The worker renews only on harness progress events.
  - Finish: `step{ in(held) → out(results…) }`, which cancels the debt.
  - On crash, stall or rate limit the lease lapses: `held` vanishes, and the ticket and credit reappear.
  - A zombie finishing late cannot match `in(held)`, so its step times out and its work is discarded. Fencing comes for free.
  - Delivery is at-least-once, so external effects need idempotent names.
- **Spaces:** multiple flat named spaces (Gelernter 1989), created by `out(("space",name))` into `sys`. Steps may span spaces.
- **Backpressure:** grants carry `max_live`. `out` never blocks but can be refused.

## 4. Persistence, consistency, topology

- **Single node, single writer thread.** Every step is one SQLite transaction (`rusqlite`, bundled) that appends to `log` and updates `live`. The step log is the source of truth.
- **In memory:** the signature index (kind, arity, types), per-position hash indexes, the waiter table and the lease wheel are rebuilt on boot. Lease clocks freeze during downtime, so a restart does not mass-expire claims.
- **Consistency:** linearizable by construction.
- **Later HA:** replicate the step log (`openraft`), since there is one deterministic record type. Not in v0.
- **Topology:** a star. Participants dial out over gRPC/HTTP2 (`tonic`); blocking operations are long-polls of at most 60 s, re-issued by the client. Laptops behind NAT work.
- **MCP is not a kernel protocol.** `mas mcp` is a stdio shim (`rmcp`) that a worker launches per task. It is a kernel client holding a task-scoped sub-principal and exposes only that task's narrowed operations to the LLM.

## 5. Agent runtime

- **Agent:** any process looping on a blocking `step`. There are three species: deterministic agents (ingest, dedup, verify, PR, ledger, budget, tick, janitor), LLM workers, and humans via the CLI.
- **LLM work = a live tuple.** Each claim starts a fresh harness process. The ticket plus its `rd`-able context tuples are the whole brief: objective, evidence digests, constraints and an output template.
- **Standing responsibility:** `("duty", role, space, when:Tmpl, brief:Digest)`. Workers `rd` their duties and wait on `when`; adding a responsibility is one `out`. A `tick` agent emits leased `("tick", period, t)` tuples for periodic sweeps. Duties never complete.
- **One-shot goal:** `("goal", gid, objective:Text, done:Tmpl, fuel)`. Done means a tuple matching `done` exists, authored by a verifier principal. It is never a worker's self-report.
- **Structure against swarm decay:** a fixed pipeline of kinds with deterministic validators as choke points. Single-threaded writes use the classic Linda mutex: one `("pen", repo)` tuple, taken in the claim step and auto-restored on crash.
- **Bounding burn:**
  - Credits are semaphore tuples: no credit means the claim blocks, and the fleet idles at zero cost.
  - Each goal mints `fuel` tuples that are consumed when a ticket is spawned.
  - The janitor moves tickets with `restores ≥ 3` to `dead`.
  - Grants set a `max_live` per principal.
  - The harness enforces per-claim turn and token caps.

## 6. Consumption

```rust
trait Harness { fn caps(&self) -> Caps;
  async fn run(&self, brief: Brief, ws: &Workspace, cancel: CancellationToken) -> BoxStream<'_, Event>; }
// Event: Progress | Usage{billing_path,..} | LimitHit{resets_at,kind} | Refused | Done(Output)
```

- **API worker:** a Deployment that holds the key and uses `genai`/`anthropic`. A budget agent mints `("credit","pool",tier,usd_cap)`.
- **Subscription worker:** `mas worker` runs on the owner's machine and spawns the owner's own logged-in, unmodified CLI (`claude -p --output-format stream-json`, `codex exec --json`). No token ever enters the space. The billing path is pinned and recorded in every `usage` tuple, with no silent fallback.
- **Capacity as tuples:**
  - The owner's worker mints `("credit", owner, tier) until resets_at` in coarse buckets. Only that owner has an `in` grant on them, so capacity is offered and never taken.
  - Presence is a leased `("worker", Me, owner, harness, mode, tier)` tuple.
  - On `LimitHit` the worker drains its credits, outs `("checkpoint", ticket, branch, notes)` and re-outs the ticket.
- **Owner policy** (repo allowlist, data class, duty cycle) is local config that shapes the claim template. Enforcement is pull-only.
- **Fairness:** a ledger agent folds `usage` into `("share", owner, window, given, used)`. Pool credits are minted deficit-round-robin per sponsor. The ledger is for transparency only, never settlement.
- **Defaults:** API mode is the default for unattended work. Subscription mode is per-person opt-in pending vendor confirmation; Gemini consumer logins are excluded.

## 7. Security and trust

- **Authn:** an ed25519 key per principal, registered as `("principal", name, key, owner, role)` in `sys`. Requests are signed and the kernel stamps `author`. SPIFFE comes later.
- **Authz:** an operation touches tuple *t* only if a `("grant", who|role, op, space, Tmpl, max_live)` matches *t*. `Me` in the holder position makes `held` tuples private to their claimant. Grant, schema and ACL are one mechanism.
- **Prompt-injection containment:**
  - Reader roles (triage, fix) can only `out` structured kinds.
  - `Text` is never matchable.
  - Privileged actors are deterministic code, and act only on tuples whose kernel-stamped `author` has role `human` or `verifier`.
  - The LLM sees only the task-scoped MCP shim.
- **Confidentiality:** `vault/<repo>` spaces are granted only to commercial-terms API workers; ungranted principals cannot observe that tuples exist. Blobs are age-encrypted per vault.
- **Human gates:** `approval` is a kind only humans may `out`, required before a PR to a non-owned repo, before disclosure and before merge. There is no auto-merge. GitHub App tokens are minted per PR by the PR actor.

## 8. Walk-through (one finding)

1. **Ingest:** `step{ no(("signal",dg)) → out(("signal","osv",repoA,commit,dg)) }`.
2. **Dedup:** `in(signal)`, then `step{ no(("finding",fp,…)) → out(("finding",fp,repoA,class,sev), ("ticket","triage",fp)) }`.
3. **Triage** (Alice's subscription): `step{ in(("ticket","triage",?fp)), in(("credit","alice",mid)) → out(("held","triage",fp,Me) until +120s) }`. It runs govulncheck and the CLI, then `step{ in(held) → out(("triage",fp,reachable,evidence), ("ticket","fix",fp), ("usage",…)) }`. If unreachable it outs `("vex",fp,"not_affected",…)`.
4. *Alice's laptop sleeps mid-task:* the lease lapses, the ticket and credit reappear, and Bob's worker claims.
5. **Fix:** `step{ in(ticket fix), in(credit), in(("pen",repoA)) → out(held) }`. The worker patches on branch `mas/<fp>`, then `step{ in(held) → out(("patch",pid,fp,diff,base,model), ("pen",repoA), ("ticket","verify",pid)) }`.
6. **Verify** (deterministic, sandboxed, separate principal): build, tests and rescan, then `("verified",pid,…)`. On failure it outs a new fix ticket and consumes one `fuel`.
7. **Review:** the dispatcher outs `("ticket","review",pid,provider≠author's)`, and a reviewer outs `("review",pid,"ok")`.
8. **Gate:** a human runs `mas approve pid`, which outs `("approval",pid,"pr")`.
9. **PR actor:** `step{ in(approval), rd(patch), no(("pr",pid,…)) → out(held) }`, opens the PR, and outs `("pr",pid,repoA,n,"open")`.
10. **Closure:** on merge it outs `("vex",fp,"fixed")`. The goal's `done` template now matches, and propagation outs sibling `signal`s.

## 9. Rust shape

```
mas-tuple   Field, Tuple, Template, Envelope, matcher (no I/O)
mas-kernel  step executor, lease wheel, grant check, waiters; trait Store
mas-store-sqlite
mas-wire    proto (Step, Renew) + client
mas-agent   Agent trait, loop helpers; stock: budget, ledger, tick, janitor, goal-watch
mas-harness Harness trait; api, claude-cli, codex-cli
mas-vuln    ingest/dedup/triage/fix/verify/pr roles
mas         one binary: serve | worker | agent | mcp | approve | top
```

```rust
trait Space { async fn step(&self, s: Step) -> Result<Commit, StepError>;
              async fn renew(&self, ids: &[TupleId], until: Time) -> Result<(), LeaseError>; }
trait Store { fn commit(&mut self, r: &StepRecord) -> Result<Rev>;
              fn replay(&self, from: Rev) -> Box<dyn Iterator<Item = StepRecord> + '_>; }
trait Agent { fn wait_on(&self) -> Step;
              async fn react(&mut self, cx: &Cx, bound: Bindings) -> Result<Step>; }
```

Storage is SQLite; transport is tonic plus the stdio MCP shim; sandboxing is `bollard`; telemetry is `tracing`/OTLP with the trace id in the envelope.

## 10. Prototype scope

- **In:** the kernel (step, renew, expiry-undo, grants); SQLite; gRPC; the MCP shim; a worker with an API harness and a `claude -p` harness; budget, ledger and janitor agents; the vuln slice `osv-scanner → dedup → triage (govulncheck + LLM) → fix → verify (container) → approve → PR` on two demo Go repos; a `mas top` TUI.
- **Out:** proof-of-vulnerability generation, vault encryption, replication, the operator, ACP/A2A, propagation and a web UI.
- **Demo:**
  - Two laptops on subscriptions plus one API worker.
  - `kill -9` a worker mid-fix; 120 s later the ticket, credit and pen reappear and another worker resumes from the checkpoint.
  - Drain the credits and the fleet goes idle.
  - `mas approve` opens the PR.
- **Test:** a `proptest`/`turmoil` conservation law, namely that under any crash schedule every ticket is open, held, or consumed by exactly one committed step.

## 11. Top risks

1. **Policy-as-templates is too weak.** With no negation, arithmetic or multi-guard obligations, a grant cannot force "claim must consume a credit". Pressure to add CEL or kernel reactions would erode the thesis.
2. **Emergent control is hard to debug.** The pipeline lives in conventions spread across agents, and "nothing is happening" means a blocked guard somewhere. This needs a read-only view of waiters, and may still decay like other flat swarms.
3. **Expiry-undo stops at the space boundary.** Pushed branches, opened PRs and spent tokens are not undone. At-least-once delivery plus a non-idempotent agent gives duplicate PRs.
4. **Single node, single writer.** It is a single point of failure and a throughput ceiling, and long-poll fan-out is costly. This is fine for tens of agents and wrong for an HA service.
5. **Positional tuples and subscription terms.** Arity and type changes silently break templates, and LLM-authored tuples need the shim to stay well-formed. Subscription mode rests on vendor terms that changed repeatedly in 2026 and could remove requirement (b) entirely.