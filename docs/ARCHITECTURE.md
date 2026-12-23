# MultiAgentSpaces — architecture and prototype specification

Status: prototype v0.1 specification. This file is the contract between crates.
The reasoning behind it is in `docs/NOTES.md`; the full (larger) target design it was
cut from is `docs/research/2026-12-23-contract-change/design-v2-revised.md`.

## 1. The idea in six sentences

Work that spans many owners and repositories is represented as tuples in a shared
space. Agents never address each other; they state by template what they can take, and
producers name no recipient (generative communication, Gelernter 1985). Inference is
federated and untrusted: any admitted person's agent may offer a patch. Verification is
central and trusted: only a runner belonging to the development system executes tests
and signs that it did. Merging is deterministic admission: a realm's merge actor lands a
patch when the realm's signed policy is satisfied by signed evidence, with no model and
no human in that decision. The hub is trusted for ordering and availability only,
because evidence is verifiable offline.

## 2. Crates

```
crates/
  mas-core      pure types: Value, Tuple, Envelope, Template, matcher, Step, Space trait, errors
  mas-kernel    the space: SQLite store, step executor, leases, reaper, waiters, permissions
  mas-trust     keys, DSSE envelopes, in-toto statements, trust policy, realm policy, evaluation
  mas-harness   Harness trait; mock, CLI-subprocess (subscription) and API-key harnesses
  mas-vocab     typed tuple kinds <-> tuples, content-addressed blob store, git helpers
  mas-server    HTTP/JSON front end over a kernel; mas-client implements Space over HTTP
  mas-client
  mas-runner    trusted runner: executes kits, signs test-execution evidence
  mas-flow      deterministic rules: fan-out, verification requests, merge actor, removal gate
  mas-worker    realm agent: claims tasks, drives a harness, offers patches
  mas-cli       the `mas` binary: serve | keys | out | rd | scan | watch | claim | runner |
                flow | merge | worker | ledger | demo
```

Dependency direction: `mas-core` ← `mas-kernel`, `mas-client`, `mas-vocab`;
`mas-trust` and `mas-harness` depend on neither kernel nor each other;
`mas-vocab` ← `mas-runner`, `mas-flow`, `mas-worker`; `mas-cli` depends on all.
Everything above the kernel is written against the `Space` trait, so it runs
in-process or over HTTP unchanged.

## 3. Kernel

### 3.1 Data model

```rust
enum Value { Bool(bool), Int(i64), Str(String) }      // matchable scalars only

struct Tuple {
    space: String,                       // flat named space
    kind: String,
    fields: BTreeMap<String, Value>,     // matchable
    payload: serde_json::Value,          // never matched; opaque to the kernel
}

struct Envelope {                        // kernel-stamped, never client-supplied
    id: u64,                             // monotonic, unique
    rev: u64,                            // revision of the commit that created it
    author: String,                      // authenticated principal
    owner: Option<String>,               // person the principal acts for
    role: String,
    provider: Option<String>,            // self-declared provenance: a claim, not evidence
    model: Option<String>,
    parents: Vec<u64>,                   // tuples consumed or read by the creating step
    trace: Option<String>,
    created_at: Timestamp,
    attempt: u32,                        // incremented by lease expiry
    max_attempts: u32,
    not_before: Option<Timestamp>,       // backoff after expiry
    expires_at: Option<Timestamp>,       // TTL
    dedup: Option<String>,
    lease: Option<Lease>,                // holder, expires_at, fence
    dead: bool,                          // dead-lettered
}
struct Stored { envelope: Envelope, tuple: Tuple }
```

Departure from Linda: fields are named, and a template constrains only the fields it
names (open matching). `kind` plays the role of Linda's arity/type signature.

### 3.2 Templates

A template names a `space`, a `kind`, constraints on fields and constraints on
envelope attributes (`meta`: `id`, `author`, `owner`, `role`, `provider`, `model`,
`attempt`, `leased`, `dead`).

Constraints: `Eq(v)`, `Ne(v)`, `In([v])`, `Prefix(str)`, `Range{min,max}` (ints),
`Exists`, `Missing`, `Var(name)`. `Var` binds on first use and must be equal on every
later use within the same step, across guards, in guard order. There is no arbitrary
expression language.

JSON form (must be hand-writable for the CLI): a bare scalar is `Eq`; otherwise a
single-key object: `{"ne": v}`, `{"in": [..]}`, `{"prefix": "s"}`,
`{"range": {"min": 0, "max": 3}}`, `{"exists": true}`, `{"missing": true}`,
`{"var": "x"}`.

Selection among several matches: lowest `rev`, then lowest `id`. Blocked claimers are
served FIFO.

### 3.3 Operations

All operations are issued through a handle bound to an authenticated principal.

| Operation | Semantics |
|---|---|
| `out(tuple, opts)` | Insert. `opts`: `dedup` key (unique among live tuples of the same space and kind; on a hit the existing tuple is returned with `created = false`), `ttl`, `max_attempts`, `trace`, `idem`. Permission- and quota-checked; may be refused; never blocks. |
| `rd(template, timeout)` | Blocking non-consuming read of one match. A timeout asserts nothing about absence. Sees leased tuples; does not see dead ones unless `meta.dead = true`. |
| `scan(template, limit)` | Consistent snapshot of all matches plus the revision it was taken at. |
| `events(template, from_rev, max, timeout)` | Long-poll watch: ordered events with `rev > from_rev` whose tuple matches. Kinds: `out`, `taken`, `claimed`, `released`, `expired`, `dead`, `ttl`. Resumable from any revision. |
| `claim(template, ttl, timeout)` | Leased take: sets a lease on one unleased, non-dead match whose `not_before` has passed. The tuple stays visible to `rd`/`scan`, invisible to other claims and takes. Returns the tuple and a fencing token. |
| `renew(id, fence, ttl)` | Heartbeat. Fails if the lease was lost. |
| `release(id, fence, reason)` | Voluntary give-back; does not increment `attempt`. |
| `step(guards, ops, idem, timeout)` | The only atomic multi-tuple operation. Blocks until all guards hold at one instant or the timeout passes. |

Step guards:

- `take(template)` — consume one unleased, non-dead match.
- `read(template)` — require one match, do not consume.
- `absent(template)` — require that no live (non-dead) tuple matches.
- `consume(id, fence)` — consume a tuple the caller holds the lease on.
- `holds(id, fence)` — require that the caller still holds the lease; do not consume.

Step ops: `out(tuple expression, opts)`, where field values may reference variables
bound by guards (`{"$var": "x"}`). To change a tuple, take it and out its successor;
there is no in-place update. Outs of a step get the consumed and read tuples as
`parents`.

`idem`: a step or out repeated with the same idempotency key by the same principal
returns the original commit and changes nothing.

There is no `eval`, `inp` or `rdp`. Absence is testable only inside a step, where the
single writer makes it well defined.

### 3.4 Leases, expiry, dead-lettering

- A lease has a holder, an expiry and a fence (monotonic). When it expires the reaper
  clears it, increments `attempt`, sets `not_before` by exponential backoff and logs
  `expired`. At `attempt >= max_attempts` the tuple is dead-lettered (`dead = true`,
  logged `dead`); it is no longer claimable or takeable and no longer counts for
  `absent`.
- A late `consume`/`holds`/`renew` with a stale fence fails. This is how a worker that
  lost its lease is prevented from committing.
- **Lease clocks are frozen while the kernel is down.** On restart every lease and
  `not_before` is shifted by the downtime, so a restart never mass-expires claims.
- TTL expiry removes the tuple (`ttl` event).
- Delivery is at-least-once. Effects outside the space must be idempotent or
  two-phase (see merge intent/record in §6).

### 3.5 Persistence and concurrency

- One SQLite database (`rusqlite`, bundled), one writer. Every commit is one
  transaction that appends one record to `log` and updates the live-tuple table.
- The log is the source of truth: replaying it from empty must reproduce the live
  state exactly. This is a tested invariant.
- The engine is a deterministic state machine with an injected clock, so it can be
  tested under virtual time. An async handle wraps it and owns the waiter table for
  blocking operations.
- All operations are linearizable.

### 3.6 Identity and permissions

- `Principal { name, role, owner: Option<person>, provider, model }`, from kernel
  configuration. The kernel stamps the envelope from it.
- Rules: `(role or principal, space glob, kind glob, verbs ⊆ {out, read, take, claim})`,
  default deny. An "open" mode (no rules, any principal name, role `anon`) exists for
  tests and local experiments.
- Transport authentication (bearer tokens) is the server's job (§7).

### 3.7 Invariants the test suite must establish

1. Conservation: under any interleaving of out, claim, renew, release, consume and
   lease expiry, a tuple is in exactly one of {open, leased, consumed once, dead}.
2. Fencing: no operation carrying a stale fence ever commits.
3. Atomicity: a step either applies all of its takes and outs or none.
4. Replay: folding the log reproduces the live state.
5. Restart: leases held before a restart are still held after it, with the same
   remaining time.
6. Dedup and idempotency behave as specified under retries.

## 4. Trust model (`mas-trust`)

### 4.1 Keys and roles

Ed25519 throughout. A key id is `ed25519:` plus the hex SHA-256 of the public key.

- **Root key** (offline): signs the `trust-policy`. Its public key is pinned in every
  verifier's configuration.
- **Trust policy** (root-signed): version, trust domain, and a list of
  `{key_id, public, role, subject, not_after}` with roles `runner`, `owner`,
  `merge-actor`, `agent`; plus `revoked: [{key_id, distrust_from_rev}]`.
- **Runner key**: signs test-execution statements. Only the runner holds it.
- **Owner keys** (one per realm owner): sign realm `policy`, `delegation`, `waiver`.
- **Merge-actor keys** (one per realm): sign `verdict` and merge records.
- **Agent keys**: sign patches (authorship claim only; never evidence).

The prototype uses key files. The envelope and statement formats are DSSE and in-toto
Statement v1, so Sigstore/SPIFFE identities can replace key files later without
changing what is signed.

### 4.2 Envelopes and statements

- DSSE envelope: `{payloadType, payload (base64), signatures: [{keyid, sig}]}` with
  DSSE pre-authentication encoding.
- in-toto Statement v1: `{_type, subject: [{name, digest}], predicateType, predicate}`.
- Digests are `sha256:<hex>` over canonical JSON (object keys sorted, no insignificant
  whitespace) or over raw bytes for blobs.

Predicate types:

| Type | Signed by | Content |
|---|---|---|
| `urn:mas:trust-policy:v0.1` | root | §4.1 |
| `urn:mas:kit-manifest:v0.1` | kit author, or runner for `pre-existing` kits | name, role, oracle class, framework, test dir, tree digest, declared test ids, network mode |
| `urn:mas:policy:v0.1` | realm owner | §4.4 |
| `urn:mas:delegation:v0.1` | realm owner | realm, grantee person, contract, path allowlist, expiry |
| `urn:mas:patch:v0.1` | authoring agent | realm, base commit, diff digest, task id, author person |
| `urn:mas:test-execution:v0.1` | runner | §4.3 |
| `urn:mas:verdict:v0.1` | merge actor | realm, obligation, candidate commit, policy digest, bundle digest (hash of the sorted evidence statement digests), satisfied |
| `urn:mas:merge-record:v0.1` | merge actor | realm, base, candidate, observed ref |

### 4.3 Test-execution statement

```
subject:   [{name: "git+<realm>", digest: {gitCommit}}]
predicate:
  result: PASSED | FAILED
  audience:   {space_id}                       # replay protection across spaces
  runner:     {identity, trust_domain}
  phase:      control | green | regression | provider-verify
  kit:        {manifest_digest, role, oracle, author}
  tests:      {tree_digest, source_commit}     # the tests actually executed
  fixture:    {realm, commit, old_path: on|off} | null
  lineage:    {contract, target}
  discharges: {obligation, attempt} | null
  base:       {commit}
  runs:       {n, passed}
  non_vacuity:{declared, executed, skipped}
  passed_tests: [...]   failed_tests: [...]
  policy:     {digest} | null
  log:        {rev}                            # hub revision the runner observed
  started_at, finished_at
```

What it proves: the named runner identity executed those tests (by digest), against
that commit and that provider fixture, and observed that result. What it does not
prove: that the tests are adequate (premise 1), or that the runner was not compromised.

Oracle classes: `provider` (written by the contract owner), `pre-existing` (the
consumer's own tests as they were at the base commit, taken by the runner, not by the
patch author), `independent` (written by a third person), `self` (written by the
patch's author). Policies decide which classes count.

### 4.4 Realm policy and evaluation

```yaml
realm: B
version: 1
signers: {threshold: 1, roles: [runner]}
require:
  - {phase: control,    oracle: [pre-existing], subject: base,      fixture_old_path: off, expect: FAILED}
  - {phase: green,      oracle: [pre-existing], subject: candidate, fixture_old_path: off, expect: PASSED, min_runs: 2}
  - {phase: regression, oracle: [pre-existing], subject: candidate, fixture_old_path: on,  expect: PASSED}
non_vacuity: {max_skipped: 0, require_declared_equals_executed: true}
independence: {exclude_oracles: [self], kit_author_ne_patch_author: true}
patch_from: [bob]                 # persons; signed delegations extend this
forbid_paths: ["tests/**"]        # a patch may not touch the oracle
human_approval: none              # optional owner policy (premise 3)
```

`evaluate(policy, context, evidence) -> Evaluation` is a pure function. The context
gives realm, base, candidate, patch author, obligation and lineage target. Each
`require` line is satisfied by at least one verified statement that matches the line,
binds the same base/candidate/target, passes non-vacuity and passes independence. The
result lists, per line, the statement that satisfied it or the reason none did, so a
blocked merge is always explainable.

Test-first is checkable as facts: the tests are taken from the base commit (they
existed before the patch), `control` shows they fail on the base against the new
contract, `green` shows they pass on the candidate, and the candidate cannot change
them (`forbid_paths` plus the runner overlaying the base tests).

## 5. Tuple vocabulary (`mas-vocab`)

One space, `dev`, in the prototype. `payload` carries the DSSE envelope where "signed".

| Kind | Matchable fields | Dedup key | Written by | Signed |
|---|---|---|---|---|
| `trust-policy` | `version` | version | root | root |
| `policy` | `realm`, `version`, `digest` | realm/version | owner | owner |
| `delegation` | `realm`, `grantee`, `contract` | realm/grantee/contract | owner | owner |
| `lineage` | `contract`, `head` | contract | contract owner | no |
| `change` | `contract`, `from`, `to`, `breaking`, `realm` | contract/to | contract owner | no |
| `dependency` | `realm`, `contract` | realm/contract | consumer owner | no |
| `obligation` | `contract`, `realm`, `target`, `state`, `round` | contract/realm | flow, merge actor | no |
| `task` | `realm`, `role`, `contract`, `target`, `round` | realm/role/contract/target/round | flow | no |
| `test-kit` | `digest`, `realm`, `role`, `oracle`, `author` | digest | kit author, runner | yes |
| `patch` | `realm`, `base`, `diff`, `task`, `author`, `role`, `contract`, `target` | realm/base/diff | agents | agent |
| `verify-request` | `realm`, `subject`, `phase`, `kit`, `fixture_commit`, `old_path`, `contract`, `target` | all fields | merge actor, flow | no |
| `evidence` | `realm`, `subject`, `phase`, `kit`, `result`, `contract`, `target`, `statement` | statement digest | runner | runner |
| `verdict` | `realm`, `subject`, `contract`, `target`, `satisfied` | realm/subject | merge actor | merge actor |
| `merge-intent` | `realm`, `base`, `candidate`, `contract`, `target`, `role` | realm/candidate | merge actor | no |
| `merge-record` | `realm`, `base`, `candidate`, `contract`, `target`, `role` | realm/candidate | merge actor | merge actor |
| `rejection` | `realm`, `patch`, `reason` | realm/patch | merge actor | no |
| `question` | `contract`, `locus`, `state` | contract/locus | anyone | no |
| `problem` | `key`, `state` | key | anyone | no |
| `supersede` | `absorbed`, `into` | absorbed | owner | no |
| `capacity` | `person`, `mode`, `provider`, `state` | person/mode | workers (leased by TTL) | no |
| `usage` | `person`, `realm`, `task`, `provider`, `billing_path` | — | workers | no |

`obligation.state`: `open` → `proven` | `stalled` | `waived` | `exhausted`.
`task.role`: `expand`, `adapt`, `contract`. Large artefacts (diffs, kits, logs) live in a
content-addressed blob store; tuples carry digests.

## 6. Flow for the reference scenario

Service A changes an API contract in a breaking way; B, C and D consume it.

1. **Propose.** A's owner:
   `step{ take(lineage{contract, head: d0}) → out(lineage{head: d1}), out(change{d0→d1}), out(task{realm: A, role: expand}) }`.
   A competing proposal from the same `d0` finds no match and loses. Stacking a second
   change is the same step from `d1`.
2. **Expand.** A's agent claims the expand task, codes (both shapes served; the old
   path can be switched off), and offers a `patch`. A's merge actor verifies it against
   A's own regression tests and the provider kit, then merges (step 5 mechanics).
3. **Fan-out.** The flow rule waits for `merge-record{realm: A, role: expand, target: d1}`
   and then, per `dependency{contract}`, outs one `obligation` and one `adapt` task
   (dedup-keyed, so re-running the rule is harmless).
4. **Adapt.** A consumer's agent claims its task, codes against the expanded provider,
   and offers a `patch` (diff digest plus base commit). It never pushes.
5. **Admit.** The realm's merge actor claims the patch and, holding that lease:
   1. checks the signed authorship and that the author is in `patch_from` or holds a
      valid signed `delegation`; checks `forbid_paths`; checks the base is the realm's
      current head; otherwise outs a `rejection`;
   2. builds the candidate commit deterministically and publishes it under
      `refs/mas/candidates/<commit>`;
   3. outs the `verify-request`s the policy's `require` lines call for; the runner
      claims each, executes, and outs signed `evidence`;
   4. verifies every envelope offline against the pinned root, evaluates the policy,
      then `step{ holds(patch lease), absent(problem open for contract) → out(verdict), out(merge-intent) }`;
   5. advances the realm's main branch with a compare-and-swap push;
   6. `step{ consume(patch lease), take(obligation{open}) → out(merge-record), out(obligation{proven}) }`.
   A crash between 4 and 6 is repaired by a reconciler that compares `merge-intent`
   with the observed ref. No model and no human takes part in step 5.
6. **Remove.** The flow rule issues one blocking step:
   `step{ read(merge-record{realm: A, role: expand, target: d1}), absent(obligation{contract, target: d1, state ∈ {open, stalled, exhausted}}), absent(question{contract, state: open}), absent(problem{state: open}) → out(task{realm: A, role: contract}) }`.
   Nothing schedules this; it becomes satisfiable when the last consumer is proven.
   A's contract patch is admitted only with `provider-verify` evidence: each consumer's
   merged commit, with its own tests, passing against A's candidate with the old
   behaviour removed.

Complications:

- **An owner is absent or out of capacity.** The task stays unclaimed; the flow rule
  marks the obligation `stalled` after a deadline. With a signed `delegation`, another
  person's agent claims the task and offers the patch under its own subscription. The
  absent realm's merge actor still decides admission from signed evidence; the oracle
  is the realm's pre-existing tests, never the delegate's.
- **A worker dies mid-task.** The lease expires, the task returns with `attempt + 1`,
  another worker takes over. The dead worker's late patch carries a stale fence.
- **The contract is under-specified.** A consumer outs a `question`; removal is blocked
  while any question on the contract is open. (Revising the contract mid-flight by
  advancing the lineage head is designed but not in v0.1.)
- **Green alone, broken together.** Consumer tests run against the real provider
  fixture, not a mock; a consumer whose tests never reach the provider cannot produce
  a discriminating `control`, so it cannot be proven.

## 7. Server and client

HTTP/JSON (`axum`), one endpoint per kernel operation, long-polling for blocking calls
(server-side cap 60 s; the client re-issues). Bearer token → principal. `mas-client`
implements `Space`. gRPC, MCP and A2A front ends are deliberately not in v0.1.

## 8. Harness (`mas-harness`)

```rust
#[async_trait]
trait Harness: Send + Sync {
    fn caps(&self) -> Caps;      // mode (api | seat | mock), provider, model, billing path
    async fn run(&self, brief: Brief, workspace: &Path, cancel: CancellationToken)
        -> Result<BoxStream<'static, HarnessEvent>, HarnessError>;
}
enum HarnessEvent {
    Progress { text }, Usage { input_tokens, output_tokens, cost_usd, billing_path },
    LimitHit { resets_at, kind }, Refused { reason }, Done { summary }, Failed { error },
}
```

- `MockHarness`: runs a configured command in the workspace. Used by tests and the demo.
- `CliHarness` (subscription / seat mode): spawns the owner's own logged-in CLI in
  headless mode (`claude -p … --output-format stream-json --verbose`) in the workspace
  and normalises its NDJSON events. It never reads, stores or forwards credentials, and
  it pins the billing path: in seat mode it removes API-key variables from the child
  environment and records `billing_path = subscription` in every usage event.
- `ApiHarness` (API-key mode): a minimal tool loop over the Anthropic Messages API with
  file and command tools confined to the workspace; the key is read from the worker's
  own environment.

A harness edits files in a workspace; the worker turns the result into a patch. A
harness never talks to the space.

## 9. Runner (`mas-runner`)

Claims `verify-request` tuples. For each: fetch the subject commit into a fresh
directory; for `pre-existing` kits overlay the test directory from the base commit;
materialise the provider fixture commit and set the old-path switch; run the kit
through a **runner-owned** framework adapter (so the code under test cannot report its
own results); compute declared/executed/skipped; sign the statement; out `evidence`.
The prototype isolates by fresh directory and scrubbed environment only. Container or
microVM isolation, and network denial, are required before any real use and are not in
v0.1.

## 10. What v0.1 leaves out

Replication and HA; Postgres; Kubernetes operator; Sigstore/SPIFFE; multiple
organisations and trust domains; embargoed spaces; container sandboxing; wire-recording
kits and the old-path-quiet observer; contract revision mid-flight; flake/suspect
handling; witnessed checkpoints; MCP/gRPC/A2A front ends; a web UI; fairness scheduling
beyond a read-only ledger.
