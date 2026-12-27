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

What the work is comes from tickets (§14): a ticket becomes a job, agents that work on it report what else has to
be done, and that becomes further jobs or tickets. The change of a contract that others depend on is a recipe beside
it (§6); it was built first, so sections 4 to 13 often take it as their example.

## 2. Crates

```
crates/
  mas-core      pure types: Value, Tuple, Envelope, Template, matcher, Step, Space trait, errors
  mas-kernel    the space: SQLite store, step executor, leases, reaper, waiters, permissions
  mas-trust     keys, DSSE envelopes, in-toto statements, trust policy, realm policy, evaluation
  mas-harness   Harness trait; mock, CLI-subprocess (subscription) and API-key harnesses
  mas-vocab     typed tuple kinds <-> tuples, content-addressed blob store, git helpers
    mas-go        runs the tests of Go modules for runner, worker and CLI
  mas-server    HTTP/JSON front end over a kernel; mas-client implements Space over HTTP
  mas-client
  mas-runner    trusted runner: executes kits, signs test-execution evidence
  mas-flow      deterministic rules: tickets and jobs; fan-out, stall detection, removal gate
  mas-merge     per-realm merge actor: admission, verification requests, two-phase merge, reconciler
  mas-worker    realm agent: claims tasks, drives a harness, offers patches
  mas-github    bridge to GitHub: labelled issues in, one status comment, follow-up issues out
  mas-demo      the world of `mas demo contract`: repositories, keys, policies, kits; where the
                repositories of both stories are
  mas-cli       the `mas` binary; holds no rules of the protocol. Setup: key | init | reissue |
                apply | doctor. Hub and actors: serve | run {flow,runner,merge,worker,bridge}. Owners:
                ticket | kit | propose | delegate | undelegate | ask | close | problem. Insight: status |
                ledger | info | evidence | watch | log | replay. By hand: out | rd | scan | claim |
                renew | release | fail | step | blob. Demo: world | demo
```

Dependency direction: `mas-core` ← `mas-kernel`, `mas-client`, `mas-vocab`;
`mas-trust`, `mas-harness` and `mas-go` depend on neither kernel nor each other;
`mas-vocab` ← `mas-runner`, `mas-flow`, `mas-merge`, `mas-worker`, `mas-github`; `mas-cli` depends on all.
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
| `out(tuple, opts)` | Insert. `opts`: `dedup` key (unique among live tuples of the same space and kind; on a hit the existing tuple is returned with `created = false`), `ttl`, `max_attempts`, `trace`, `idem`. Permission- and quota-checked; may be refused; never blocks. On a dedup hit, a caller who is neither the author nor allowed to read gets only id, rev, space, kind and dedup key back. |
| `rd(template, timeout)` | Blocking non-consuming read of one match. A timeout asserts nothing about absence. Sees leased tuples; does not see dead ones unless `meta.dead = true`. |
| `scan(template, limit)` | Consistent snapshot of all matches plus the revision it was taken at. |
| `events(template, from_rev, max, timeout)` | Long-poll watch: ordered events with `rev > from_rev` whose tuple matches. Kinds: `out`, `taken`, `claimed`, `released`, `failed`, `expired`, `dead`, `ttl`. Resumable from any revision. |
| `claim(template, ttl, timeout)` | Leased take: sets a lease on one unleased, non-dead match whose `not_before` has passed. The tuple stays visible to `rd`/`scan`, invisible to other claims and takes. Returns the tuple and a fencing token. |
| `renew(id, fence, ttl)` | Heartbeat. Fails if the lease was lost. |
| `release(id, fence, reason)` | Voluntary give-back; does not increment `attempt`. |
| `fail(id, fence, reason)` | The holder gives the tuple back and the attempt counts: the state change of a lease expiry, logged `failed` (and `dead`). Needs the current fence and the right to claim. |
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
- `fail` does the same at the holder's request and is logged `failed`; `release` counts
  nothing. Failed attempts are therefore bounded by `max_attempts` across all workers
  and restarts.
- A late `consume`/`holds`/`renew` with a stale fence fails. This is how a worker that
  lost its lease is prevented from committing.
- **Lease clocks are frozen while the kernel is down.** On restart every lease, `not_before`
  and TTL is shifted by the downtime, so a restart never mass-expires claims. A
  holder must therefore not conclude from silence that its lease is lost: it goes on
  renewing until the space answers `LeaseLost`. If only the connection was broken, the
  fence keeps a late result from counting.
- TTL expiry removes the tuple (`ttl` event).
- Expiries due at the same instant may be split over several revisions (bounded
  commits); one tuple's `expired` and `dead` stay in one revision.
- The per-author quota counts live tuples only. Blocked operations per principal are
  limited (`Limits::max_waiters_per_principal`); beyond it a call that would have to
  wait returns `Limit`.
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

1. Conservation: under any interleaving of out, claim, renew, release, fail, consume
   and lease expiry, a tuple is in exactly one of {open, leased, consumed once, dead}.
2. Fencing: no operation carrying a stale fence ever commits.
3. Atomicity: a step either applies all of its takes and outs or none.
4. Replay: folding the log reproduces the live state.
5. Restart: leases held before a restart are still held after it, with the same
   remaining time.
6. Dedup and idempotency behave as specified under retries.

## 4. Trust model (`mas-trust`)

### 4.1 Keys and roles

Ed25519 throughout. A key id is `ed25519:` plus the hex SHA-256 of the public key.

- **Root key** (offline): signs the `trust-policy`. Its public key and the id of the
  space are pinned in every actor's configuration. `mas evidence verify` takes the id from
  the bundle and names it in its report.
- **Trust policy** (root-signed): audience, version, trust domain, and a list of
  `{key_id, public, role, subject, realms, not_after}` with roles `runner`, `owner`,
  `merge-actor`, `agent`; plus `revoked: [{key_id, distrust_from_rev}]`. `realms` is
  mandatory for owner and merge-actor keys and must be absent for the others. A verifier
  never goes back to an older version.
- **Runner key**: signs test-execution statements. Only the runner holds it.
- **Owner keys** (one per realm owner): sign realm `policy` and `delegation` (a
  signed `waiver` is planned, not in v0.1).
- **Merge-actor keys** (one per realm): sign `verdict` and merge records.
- **Agent keys**: sign patches (authorship claim only; never evidence).

Revocation and expiry are judged by the hub-observed revision and time of the tuple
that carried the envelope (`Observed`); a statement's own values can only count
against it. A revoked key stays listed in `keys`.

What is not signed counts by the name of its author, and that name passes to the next key.
A key therefore vouches for unsigned tuples only from the revision at which the first trust
policy that lists it was published. What was written under a key distrusted since is not
restored by its successor: the owner writes it again.

Two things outlive a revocation: a dependency declared before the revocation was
published, because the consumer still exists, and the fact that work was merged, so that
it is not done twice. Neither replaces evidence.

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
| `urn:mas:trust-policy:v0.1` | root | audience, §4.1 |
| `urn:mas:kit-manifest:v0.1` | kit author, or runner for `pre-existing` kits | name, realm (provider kits), role, oracle class, framework, test dir, tree digest, declared test ids, network mode |
| `urn:mas:policy:v0.1` | realm owner | audience, §4.4 |
| `urn:mas:delegation:v0.1` | realm owner | audience, realm, grantee person, contract, path allowlist, expiry |
| `urn:mas:patch:v0.1` | authoring agent | realm, base commit, diff digest, task id, author person |
| `urn:mas:test-execution:v0.1` | runner | §4.3 |
| `urn:mas:verdict:v0.1` | merge actor | audience, realm, obligation, candidate commit, policy digest, digest of the change's lines, bundle digest (hash of the sorted evidence statement digests), satisfied |
| `urn:mas:merge-record:v0.1` | merge actor | audience, realm, base, candidate, observed ref, role, lineage {contract, target} |

Readers compare a tuple's matchable fields with the signed ones; a record that
disagrees counts for nothing.

Everything that decides something carries `audience: {space_id}`, the id of the kernel's
space (not the name of a tuple space): trust policies, policies, delegations, test
executions, verdicts and merge records. A verifier works for one space and refuses what
was made for another, with a reason that names both. So two spaces with the same root and
the same keys cannot be played off against each other. Kit manifests are bound by the
digest that pins them; patches claim authorship only.

### 4.3 Test-execution statement

```
subject:   [{name: "git+<realm>", digest: {gitCommit}}]
predicate:
  result: PASSED | FAILED
  audience:   {space_id}                       # the space it was made for, see §4.2
  runner:     {identity, trust_domain}
  phase:      control | green | regression | provider-verify
  kit:        {manifest_digest, role, oracle, author}
  tests:      {tree_digest, source_commit?}    # the tests actually executed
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

`tests.source_commit` is mandatory for `pre-existing` kits and absent for published
kits, whose tests come from the kit archive.

What it proves: the named runner identity executed those tests (by digest), against
that commit and that provider fixture, and observed that result. What it does not
prove: that the tests are adequate (premise 1), or that the runner was not compromised.
The runner's adapter keeps the code under test from faking results by accident, not on
purpose: in Python that code shares the test process and can change the framework, in Go it
can write what the framework writes. If parts of `unittest` are found replaced at the end,
the run fails. A passing run is evidence against mistakes, not against a dishonest author.

Oracle classes: `provider` (written by the contract owner), `pre-existing` (the
consumer's own tests as they were at the base commit, taken by the runner, not by the
patch author), `independent` (written by a third person), `self` (written by the
patch's author). Policies decide which classes count.

### 4.4 Realm policy and evaluation

```yaml
audience: {space_id: acme-dev}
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
human_approval: none              # the only value in v0.1 (premise 3)
```

A `require` line may pin a kit by manifest digest (`kit`) and name the work roles it
applies to (`applies_to: [adapt]`); without that, it applies to all. The contract owner's
`change` tuple may add pinned lines for the provider's own expand and contract patches
(§11.4); the merge actor evaluates the realm policy plus those lines.

Each `control` line expecting FAILED must be answered by a `green` line expecting PASSED
**on the candidate**. The two runs may differ in nothing but the patch: same kit
manifest, same test tree, same setting of the old path (or no fixture in either). Every
test that failed in control must have passed in green. A policy with a control line that
none of its green lines could answer is invalid; the same in a change's lines defers the
patch. If the context names an obligation, evidence must name it.
A line with `fixture_old_path` needs a provider commit in the context. A `provider` kit
manifest names the contract owner's realm and must be signed by an owner key of that
realm. `passed_tests` and `failed_tests` together list each executed test exactly once.

The policy in force is the newest version an owner of the realm signed for this space. One
made for another space is ignored, however new it is; one that names no space cannot be
followed. If the merge
actor cannot follow it (invalid, or a rule it does not know), it decides nothing and
names the policy. It never goes back to an older version, which may be laxer.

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
| `trust-policy` | `version` | version | admin | root |
| `policy` | `realm`, `version`, `digest` | realm/version | owner | owner |
| `delegation` | `realm`, `grantee`, `contract` | realm/grantee/contract | owner | owner |
| `lineage` | `contract`, `head` | contract | contract owner | no |
| `change` | `contract`, `from`, `to`, `breaking`, `realm` | contract/to | contract owner | no |
| `dependency` | `realm`, `contract` | realm/contract | consumer owner | no |
| `obligation` | `contract`, `realm`, `target`, `state`, `round` | contract/realm | flow, merge actor, owner | no |
| `task` | `realm`, `role`, `contract`, `target`, `round` | realm/role/contract/target/round | flow, merge actor (next round), owner (expand task, retry) | no |
| `test-kit` | `digest`, `realm`, `role`, `oracle`, `author` | digest | kit author, runner | yes |
| `patch` | `realm`, `base`, `diff`, `task`, `author`, `role`, `contract`, `target` | realm/base/diff | agents | agent |
| `verify-request` | `realm`, `subject`, `phase`, `kit`, `fixture_commit`, `old_path`, `contract`, `target` | all fields | merge actor | no |
| `evidence` | `realm`, `subject`, `phase`, `kit`, `result`, `contract`, `target`, `statement` | statement digest | runner | runner |
| `verdict` | `realm`, `subject`, `contract`, `target`, `satisfied` | none (see below) | merge actor | merge actor |
| `merge-intent` | `realm`, `base`, `candidate`, `contract`, `target`, `role` | none | merge actor | no |
| `merge-record` | `realm`, `base`, `candidate`, `contract`, `target`, `role` | none | merge actor | merge actor |
| `rejection` | `realm`, `patch`, `reason` | none | merge actor | no |
| `question` | `contract`, `locus`, `state` | contract/locus | anyone | no |
| `problem` | `key`, `state` | key | anyone | no |
| `supersede` | `absorbed`, `into` | absorbed | owner | no |
| `capacity` | `person`, `mode`, `provider`, `state` | person/mode | workers (leased by TTL) | no |
| `usage` | `person`, `realm`, `task`, `provider`, `billing_path` | principal/task id/fence | workers | no |

The kinds for tickets, `ticket`, `job`, `report`, `tests` and `follow-up`, are in §14.3. In the kinds above, `contract` and
`target` name the ticket and the job if the work is for a ticket.

The records of a merge actor (verdict, merge intent, merge record, rejection) and the
problems that the rules raise carry no dedup key: permissions are per kind, not per realm,
so another merge actor could occupy the key and a stale tuple would silently absorb the
genuine one. Uniqueness comes from step guards on the actor's own tuples and from the
history. More than one such tuple per candidate may exist. **Readers first drop what does
not verify; recency alone means nothing.** Among the valid merge records of one realm,
role, contract and target, each statement counted once, the newest counts.

Permissions are per role, not per realm. `realm` and `change` tuples therefore count only
if an owner of the realm they name wrote them, and a change only if that realm provides
the contract. Flow, merge actor and runner share these checks (`mas-vocab::authority`).
`status()` lists under `unverified` what does not count.

Unsigned tuples count by who wrote them:

- An `obligation` or `task` counts if the flow, the realm's merge actor or, where the
  rules allow it, the realm's owner wrote it. The flow puts stolen obligations and lost
  tasks out again.
- A `dependency` counts if the owner of the realm declared it. By the space's history it
  stays in force until that owner withdraws it; if somebody else takes the tuple, nothing
  changes. One declared by a stranger makes nobody wait. If the owner's key is revoked, a
  declaration still counts if it was made before the revocation was published. A
  withdrawal counts only if the key was still trusted at that revision (before
  `distrust_from_rev`): a thief's withdrawal would free the removal of what the realm
  still uses. In doubt, the dependency is in force. A present owner of the realm can
  declare it anew and so take it over; `mas apply --withdraw` does both.
- A `merge-intent` stands until a merge actor of its realm withdraws it. If somebody else
  takes the tuple, the space's history still shows it, and the realm's merge actor puts it
  back.
- A `problem` that the rules raise counts as raised only if the flow wrote it, and an
  `exhausted:` one only if the realm's merge actor did. The same key used by somebody else
  silences nothing. Most problems wait for a person, who closes them. `runner-cannot-run` is about what a runner cannot do, and `no-runner` says that there is none. Both pass by themselves: the merge actor that raised one closes it, and no merge waits for it. For a ticket, it also closes its `tests-fail-without-patch` (§14.6). That is why merge actors may take `problem` tuples; permissions
  are per kind, so any merge actor could take any problem. Closing one dismisses no evidence,
  but it stops holding up removals. The flow may take them, too: it closes what it raised about a job once the ticket is withdrawn. Merge actors may take `verify-request` tuples as well, to take
  back what nobody waits for any more (§11.6). If one takes a request that somebody else waits for,
  that actor asks again.
- A `delegation` counts only while the tuple that the realm's owner put out is there. A new
  one for the same grantee and contract replaces the old one.

`obligation.state`: `open` → `proven` | `stalled` | `waived` | `exhausted`.
Every state but `proven` blocks the removal, and `proven` counts only together with a
valid merge record. `waived` settles nothing in v0.1, because no owner can sign it; the
realm can still prove the obligation.

`supersede` is only recorded: nothing acts on it in v0.1, and an absorbed problem has to be
closed as well.

`task.role`: `expand`, `adapt` and `contract` for the change of a contract, `test`, `code` and `answer` for tickets. Large artefacts (diffs, kits, logs) live in a
content-addressed blob store; tuples carry digests.

## 6. Flow for the change of a contract

The reference scenario: service A changes an API contract in a breaking way; B, C and D consume it.

1. **Propose.** A's owner:
   `step{ take(lineage{contract, head: d0}) → out(lineage{head: d1}), out(change{d0→d1}), out(task{realm: A, role: expand}) }`.
   A competing proposal from the same `d0` finds no match and loses. Stacking a second
   change is the same step from `d1`.
2. **Expand.** A's agent claims the expand task, codes (both shapes served; the old
   path can be switched off), and offers a `patch`. A's merge actor verifies it against
   A's own regression tests and the provider kit, then merges (step 5 mechanics).
3. **Fan-out.** The flow rule waits for `merge-record{realm: A, role: expand, target: d1}`
   and then, per `dependency{contract}`, outs one `obligation` and one `adapt` task
   (dedup-keyed, so re-running the rule is harmless). A consumer adapts to one contract of
   a provider at a time; the next is fanned out when the work for the one before has
   merged.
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
   with the observed ref. If the push did not land, the intent is no licence to push
   later: the patch is judged again by the rules, keys, consumers and questions of that
   moment. A decision that is still the same is not written a second time, and a patch is
   not rejected if its candidate has reached the branch meanwhile. The reconciler asks for
   missing evidence but does not wait for it, so a merge left behind holds up no other
   patch. No model and no human takes part in step 5.
6. **Remove.** The flow rule issues one blocking step:
   `step{ read(merge-record{realm: A, role: expand, target: d1}), absent(obligation{contract, target: d1, state ∈ {open, stalled, waived, exhausted}}), absent(question{contract, state: open}), absent(problem{state: open}) → out(task{realm: A, role: contract}) }`.
   Nothing schedules this; it becomes satisfiable when the last consumer is proven.
   The gate additionally requires that fan-out covers the dependency set as it is now
   and that every proven consumer's merge is on record. The removal counts as issued
   only if the flow rules wrote the task; one written by another realm's merge actor
   neither replaces it nor blocks it. An open problem about any contract holds the removal
   back, with one exception: that the flow found no consumer for another contract.
   A's contract patch is admitted only with `provider-verify` evidence (each consumer's
   main branch as it is now, with its own tests, passing against A's candidate) **and** a pinned
   removal kit that positively asserts the old behaviour is gone. Consumer runs alone
   cannot tell a removal from a no-op.

Complications:

- **A dependency is declared after the removal was issued.** Before the removal has merged, the flow
  raises the problem `<contract>/late-dependency/<realm>/<version>`. A realm that declares the
  contract after that, for the first time or again, has no part in the change; the next one is its
  first. If its code still uses the old, that change finds it out, as its tests fail without the
  patch as well (`tests-fail-without-patch`).
- **A consumer works with the new version as it is.** It cannot be proven, as its control
  does not fail. After the first agent run that changes nothing, the worker runs the tests
  of the unchanged checkout without the old behaviour, as the `control` would. If they pass,
  or if none ran, it raises `<contract>/nothing-to-adapt:<task key>`. If the agent did offer
  a patch, the merge actor finds the same out from the control: it turns the patch down
  without using a round and raises the same problem, one for all rounds. Workers leave the task
  alone while the problem is open. It lists three causes in the order to check them: the consumer
  does not use what changes; no test shows that it does; the provider's commit still has the old
  behaviour when it should be off. The last is mended by another expand patch for the same version,
  which is why the open problem does not hold up such a patch. Everything else about the contract
  waits for it.
- **Only a consumer's tests use what is to go.** Agents may not change tests. The worker or
  the merge actor raises `<contract>/tests-use-what-is-gone:<realm>/<target>` at once, and no
  round is used (§11.6).
- **A consumer withdraws its dependency while the work is under way.** An undecided patch for
  it is turned down without a new task. An attempt that failed holds the withdrawal up only
  until its pause is over.
- **No consumer is left.** A removal is proven by the consumers' tests, so without any the
  flow issues none but raises the problem `<contract>/no-consumer/<target>`. The change
  stays unfinished and holds up later ones of the same contract until a realm declares the
  dependency; if none does, the problem has to be closed as well. Removals for other
  contracts do not wait for it.
- **A merge actor's key is revoked.** Its records stop counting. While the merge intent is
  there, the flow waits: the merge actor either records the merge again under its new key,
  or withdraws the intent if the candidate is not in the branch. Without an intent the
  obligation is opened again and the work is done anew. While a removal is in doubt in this
  way, nobody is given adapt work for that change.
- **An owner is absent or out of capacity.** The task stays unclaimed; the flow rule
  marks the obligation `stalled` after a deadline. With a signed `delegation`, another
  person's agent claims the task and offers the patch under its own subscription. The
  absent realm's merge actor still decides admission from signed evidence; the oracle
  is the realm's pre-existing tests, never the delegate's.
- **Changes stacked on one contract** are processed strictly one after the other: nothing
  is fanned out for a change until the removals of all earlier breaking changes of that
  contract have merged. A removal that is stuck therefore holds up later changes, and
  the status says so.
- **A worker dies mid-task.** The lease expires, the task returns with `attempt + 1`,
  another worker takes over. The dead worker's late patch carries a stale fence.
- **A task is worn out.** An adapt task given up after too many failed attempts is put out
  once more for delegates. If they wear it out too, or if it was the provider's expand or
  removal task, the flow rule raises the problem `<contract>/given-up:<task key>#<tuple id>`,
  once per task tuple. Putting the task out again and closing the problem resumes the work.
- **The contract is under-specified.** A consumer outs a `question`; removal is blocked
  while any question on the contract is open. (Revising the contract mid-flight by
  advancing the lineage head is designed but not in v0.1.)
- **Green alone, broken together.** Consumer tests run against the real provider
  fixture, not a mock; a consumer whose tests never reach the provider cannot produce
  a discriminating `control`, so it cannot be proven. In Go a compile error makes the
  `control` red, too. A consumer that only stops compiling is therefore proven to compile,
  and nothing more; `mas doctor` warns of tests that do not reach the provider.

## 7. Server and client

HTTP/JSON (`axum`), one endpoint per kernel operation, long-polling for blocking calls
(server-side cap 30 s by default; the client re-issues). Bearer token → principal. `mas-client`
implements `Space`. gRPC, MCP and A2A front ends are deliberately not in v0.1.

- There is no TLS in v0.1: the server must sit behind a TLS terminator or a tunnel.
- `out` and `step` are retry-safe (the client reuses one idempotency key per logical
  call). `claim` is not idempotent: if its answer is lost, the tuple stays leased until
  the lease expires, which costs one attempt. The server gives a claim back, without
  counting an attempt, when it notices that the claimer has gone.

## 8. Harness (`mas-harness`)

```rust
#[async_trait]
trait Harness: Send + Sync {
    fn caps(&self) -> Caps;      // mode (api | seat | mock), provider, model, billing path, runs_programs
    async fn run(&self, brief: Brief, workspace: &Path, cancel: CancellationToken)
        -> Result<BoxStream<'static, HarnessEvent>, HarnessError>;
}
enum HarnessEvent {
    Progress { text }, Usage { input_tokens, output_tokens, cost_usd, billing_path },
    LimitHit { resets_at, kind }, Refused { reason }, Unavailable { error },
    Done { summary }, Failed { error },
}
```

`Unavailable` means there is no evidence that the model worked at all: provider not
reachable, login expired, request refused before any answer.

A brief says what kind of work it is for (`change`, `ticket` or `question`), which the worker sets from the
task's role; the end of the prompt and how documents are marked (§14.5) go by it.

- `MockHarness`: runs a configured command in the workspace, with the prompt on standard input. Used by tests and the demo.
  The command does not inherit provider credentials.
- `CliHarness` (subscription / seat mode): spawns the owner's own logged-in CLI in
  headless mode (`claude -p … --output-format stream-json --verbose`) in the workspace
  and normalises its NDJSON events. It never reads, stores or forwards credentials, and
  it pins the billing path: in seat mode it removes API-key variables from the child
  environment and records `billing_path = subscription` in every usage event.
- `ApiHarness` (API-key mode): a minimal tool loop over the Anthropic Messages API. File
  tools are confined to the workspace; `../fixture`, the provider's checkout, can be read.
  `run_command` is off by default; `mas run worker --allow-commands` turns it on,
  unconfined. A wrapper can be set in the library only. The key is read from the worker's own
  environment and masked in every event. `ApiHarness::env` sets variables for the commands. For ticket
  roles `finish` takes only the last message and the run ends as `Done`, as the report says whether
  the agent is blocked; for contract roles giving up is `Failed`.
- `CliHarness` passes `--setting-sources user` to Claude Code by default, so a
  repository's own settings, hooks and MCP servers cannot redirect a run to another
  gateway or credential. Conventions a task needs travel in the brief. A prompt too long for an
  argument (128 KiB) goes to Claude Code through standard input.

A harness edits files in a workspace; the worker turns the result into a patch. A
harness never talks to the space.

## 9. Runner (`mas-runner`)

Claims `verify-request` tuples. For each: fetch the subject commit into a fresh
directory; for `pre-existing` kits put the tests of the base commit in place of its own;
materialise the provider fixture commit and set the old-path switch; run the kit
through a **runner-owned** framework adapter (so output of the code under test is never
read as a result; for the limits see §4.3); compute declared/executed/skipped; sign the statement; out `evidence`.
The prototype isolates by fresh directory and scrubbed environment only. Container or
microVM isolation, and network denial, are required before any real use and are not in
v0.1.

## 10. What v0.1 leaves out

Replication and HA; Postgres; Kubernetes operator; Sigstore/SPIFFE; multiple organisations
and trust domains; embargoed spaces; container sandboxing; wire-recording kits and the
old-path-quiet observer; contract revision mid-flight; flake/suspect handling; human
approvals; effects of `supersede`; witnessed checkpoints; MCP/gRPC/A2A front ends; a web
UI; fairness scheduling beyond a read-only ledger.

## 11. Protocol details for v0.1

These are the conventions `mas-vocab`, `mas-runner`, `mas-flow`, `mas-merge` and
`mas-worker` share. Typed structs for every kind live in `mas-vocab`; nothing else
builds tuples by hand.

### 11.1 Identifiers

- Space: `dev`. Commits are full git SHA-1 hex. Blob and statement digests are
  `sha256:<hex>`.
- Obligation key: `<contract>/<realm>` (also its dedup key and the value of
  `discharges.obligation`).
- Task key: `<realm>/<role>/<contract>/<target>/<round>`. Rounds count from 1.
- A tree digest of a test directory is `sha256` over the sorted list of
  `(relative path, sha256 of content)` lines, ignoring `__pycache__/` and `*.pyc`.

### 11.2 Additional and refined kinds

| Kind | Fields | Payload | Dedup |
|---|---|---|---|
| `realm` | `realm`, `owner` | `{repo_url, branch, test_dir, framework, provides: [contract], go?: {build_tags, skip_packages}}` | realm |
| `task` | `realm`, `role`, `contract`, `target`, `round`, `open_to` (`owner` \| `delegates`), `obligation` | brief: `{objective, context: [{name, content}], constraints: [..], expected_output}` plus `{base_hint, fixture: {realm, commit} \| null}` | task key |
| `patch` | `realm`, `role`, `contract`, `target`, `round`, `base`, `diff`, `task`, `author` | `{envelope (signed Patch statement), summary, touched: [paths]}` | realm/base/diff |
| `verify-request` | `realm`, `subject`, `phase`, `kit` (manifest digest, or the literal `pre-existing`), `tests_from` (commit), `base`, `fixture_realm`, `fixture_commit`, `old_path` (`on` \| `off` \| `none`), `contract`, `target`, `role`, `obligation` (key or `none`), `runs`, `policy` (digest or `none`) | — | sha256 of all fields |
| `evidence` | as `verify-request` plus `result`, `statement` (digest), `kit_manifest` (digest actually used) | `{envelope, log: blob digest}` | statement digest |
| `test-kit` | `digest` (manifest digest), `realm`, `name`, `role`, `oracle`, `author`, `tree` | `{envelope (signed manifest), archive: blob digest}` | digest |
| `rejection` | `realm`, `patch` (tuple id), `task`, `reason` (code) | `{detail}` | none |
| `usage` | `person`, `realm`, `task`, `provider`, `mode`, `billing_path` | `{input_tokens, output_tokens, cost_usd, wall_ms}` | principal/task id/fence |

`go` in a `realm` is for realms in Go only (§11.9) and left out when empty. A tag has letters,
digits, `_` and `.`, and is not `mas_old_path_off`. A pattern begins with `./`, as in
`./test/e2e/...`, and has no `..`.

`open_to`: a task starts `owner`. The stall deadline is `created_at + stall_after`
(30 minutes unless set in `[flow]`);
claims, releases and expiries do not extend it. The first pass that finds an overdue
task unleased replaces it with `open_to = delegates` and marks the obligation `stalled`
(the owner may still claim it). A dead-lettered adapt task is replaced the same way at
once; if the replacement dies too, an open `problem` (`<contract>/given-up:<task key>#<tuple id>`) is
raised. An open problem (but none about a ticket, §14.4) blocks merge decisions on the contract and every removal gate
until an owner closes it.

### 11.3 Blobs and repositories

- `BlobStore { put(bytes) -> digest, get(digest) -> bytes }`. Filesystem
  implementation in `mas-vocab`; the server exposes `PUT /v1/blobs` and
  `GET /v1/blobs/<digest>` for remote participants. Diffs, kit archives (tar) and test
  logs are blobs. A blob whose `put` has returned survives a power failure.
- git runs with a cleared environment: `PATH`, its own configuration variables, no `HOME`.
  Commands that talk to a remote also get `SSH_AUTH_SOCK`, `HTTPS_PROXY`, `ALL_PROXY`,
  `NO_PROXY`, `SSL_CERT_FILE` and `SSL_CERT_DIR`. Access to a remote comes from the ssh
  agent, `~/.ssh` or `~/.netrc`; credential helpers are not used.
- Each realm's repository is reachable by the `repo_url` in its `realm` tuple (a local
  bare repository in the demo). Workers and the runner only fetch. Only the merge
  actor pushes: candidates to `refs/mas/candidates/<commit>`, and the branch by
  compare-and-swap (`--force-with-lease=<branch>:<base>`). In v0.1 this is convention;
  a forge ref rule or pre-receive hook must enforce it before real use.
- A patch is `git diff --binary <base>` of the worker's workspace. The merge actor
  reads `<base>` into an index of its own, runs `git apply --cached`, and commits as
  `mas-merge <realm> <mas-merge@mas.invalid>` with the message
  `mas-merge <realm>: <diff digest>` and the patch tuple's `created_at`, cut to whole
  seconds in UTC, so the candidate id is reproducible. Touched paths come from
  `git diff-tree -r -z --raw --no-renames`.
- **Submodules** are empty directories in every checkout, as `git clone` leaves them.
  **Symbolic links** are there if they are relative and lead to something in the same commit;
  others are left out, and `mas doctor` names them. The trees of tests (their digests,
  archives and exports) have plain files only: where a test is a link, there is what it leads
  to in that commit, at most 10,000 files and 100 MiB in all. Nothing is written or removed
  through a link.
- **A patch** cannot add or change a link or a submodule. It can delete a link, but not take
  away what a remaining one leads to. If it changes the code of a test through a link, that
  counts as a change of the test. Whatever tests only read through a link (`testdata/crds`
  that leads to `config/crds`) it may change; the runs still have the content of the base.

### 11.4 Verification requests per work role

The flow holds a verifier pinned to the root and follows newer root-signed trust
policies, like every other actor. `fixture` for consumers is the provider's merged expand
commit: the newest valid `merge-record{realm: provider, role: expand, contract, target}`.
The flow rules (task fixture), the merge actor and the runner (declared tests in
`provider-verify`) use the same selection.

| Role | Requests issued by the merge actor |
|---|---|
| `adapt` (consumer) | `control`: subject = base, kit `pre-existing`, tests from base, fixture old path off. `green`: subject = candidate, tests from base, old path off, `runs` = policy `min_runs`. `regression`: subject = candidate, tests from base, old path on. |
| `expand` (provider) | `regression`: subject = candidate, kit `pre-existing`, tests from base, no fixture. Plus one request per pinned line in `change.payload.require.expand` (provider kits run with the candidate itself as fixture). |
| `contract` (provider) | `regression` as above; pinned lines from `change.payload.require.contract`; and one `provider-verify` per consumer: subject = the head of the consumer's branch now, kit `pre-existing`, tests from that commit, fixture = this realm's candidate. |

The merge actor checks that each consumer's head still contains its adaptation, and looks
at the heads once more before it merges. The provider's merge actor therefore needs read
access to the consumers' repositories.

Requests are derived from every applicable line of the realm policy and the change, not
from this table; for the policies above the result is the same. Where a line leaves the
old path open, the default is `off` for `control` and `green` of consumers and `on` for
`regression`, pinned kits and `provider-verify`. A line nobody can answer (an oracle
class that cannot be supplied, a pinned kit that is not a published provider kit, a
signer threshold above 1, a `control` line without a `green` line for the same kit, the
same old-path setting and the candidate) defers the patch and names the line.

For a `pre-existing` kit the runner lists the tests in the test tree, mints a
deterministic kit manifest (so control and green share one manifest digest), signs it,
and publishes it as a `test-kit` if not already present.

`change.payload.require = { expand: [RequireLine], contract: [RequireLine] }`, each
line pinning a published provider kit by manifest digest.

### 11.5 Runner contract

- Runs each request in a fresh directory: export the subject commit; replace its test files
  by those of `tests_from` or of the kit; export the fixture commit beside it. Which files are
  tests depends on the framework (§11.9). Test files that the patch added are gone, too.
- Environment given to tests: `MAS_FIXTURE_DIR` (provider checkout, or the subject
  itself for provider kits), `MAS_OLD_PATH` (`on`/`off`), a minimal `PATH`, what the
  framework needs (§11.9), and the variables that the runner's operator lists as `test_env`;
  nothing else from the runner's environment, in particular no `MAS_*` credentials. `MAS_RUN` is a
  random value by which the runner finds the processes that tests leave behind.
- The table `[runner]` of the profile has `python`, `go`, `go_env`, `test_env`, `test_path`,
  `prepare_timeout`, `run_timeout`, `version_patience` and `work_dir`. `go_env` is for downloading modules, such as `GOPRIVATE`;
  `test_env` is for tests, such as `KUBEBUILDER_ASSETS`, and the code of every patch can read it.
  Neither is a place for a password or a token, not even within a proxy's address: those belong
  into `~/.netrc` or the ssh agent. Go knows modules by their https address only; for a host that
  is reached by ssh, `~/.gitconfig` needs `[url "ssh://git@HOST/"] insteadOf = https://HOST/`.
  `GOFLAGS` and `GOTOOLCHAIN` are refused, as they would have no effect.
- `prepare_timeout` covers fetching repositories and modules, the first build and the listing;
  `run_timeout` covers one run, compiling included.
- The checkouts of a run are at `run/subject-xxxxxxxxxx` and `run/fixture-xxxxxxxxxx` below the actor's
  work directory (`run-1` for a second run at the same time). The ten digits depend on the whole content
  of both, so a path is used again only for the same code. Go's build cache knows packages by their path:
  further runs of the same code compile nothing again, which matters most with `vendor/`, and nothing
  that was built or vetted for another commit is ever taken. Go does not notice all differences itself,
  such as a C header in another directory or a file that build constraints leave out: with a path that
  did not say so, patches that fail were signed as passed.
- Whether a test passes is never taken from a cache. Go commands that a test starts get `-count=1` in
  `GOFLAGS` for the same reason, unless the test sets `GOFLAGS` itself.
- When a run ends, what it started is ended too: its process group, what has its `MAS_RUN`, and what
  works in or was started from one of its directories without the `MAS_RUN` of another. The last two need
  `/proc`.
- Requests are taken in this order: the one that this runner has given back least often, then the
  oldest. The pause after a failure doubles up to `retry_max` and is at least as long as the try, so
  a host that does not answer delays the requests of others by one try. If fetching runs out of
  time, the reason names the modules that had not arrived.
- A runner without `python3` starts if there is a go command, warns, and gives back every request
  for tests in Python; and the other way round.
- `mas_runner::Trial` runs tests once in the same way, with the same `PATH` and time limits, and
  takes a kit as the archive that a runner gets, but without a space or a signature. `mas kit
  publish` and `mas doctor` use it.
- Framework adapters are owned by the runner and report the declared tests and the outcome of
  each. What the code under test prints is not taken for a result unless it is made to look
  like one on purpose (§4.3).
- The statement follows §4.3; `discharges` is set whenever `obligation != none`;
  for `provider-verify` with a `pre-existing` kit `tests.source_commit` is the subject.
- In `provider-verify` the declared tests are listed against the provider's **merged
  expand commit** (the newest valid one), not against the candidate, so a candidate cannot shrink the list.
- A run that was cut off (timeout, signal, early exit, missing report, altered test
  tree) is `FAILED` and additionally lists a pseudo-test `mas-runner:<why>` as failed.
  No green run can pass a pseudo-test, so such a control never proves anything. A test
  that was running or had not run when the run ended is listed as
  `mas-runner:interrupted:<test>` and counts neither as passed nor as failed; a test that
  failed before that has failed.
- If the base of a consumer in Go does not even compile with the old behaviour on, or `go vet`
  objects to it, `control` is signed as `FAILED` with the pseudo-test
  `mas-runner:broken-without-change`, and no test is run. The log has what the compiler says. Such
  a control proves nothing, satisfies no policy and is not asked for again. The other phases run as
  usual. Two more facts are in the evidence: `go build ./...` has passed if only the tests or vet
  are the trouble, and `mas-runner:builds-with-its-own-versions` has passed or failed, depending on
  whether the base is in order without the provider's checkout. If it is, the provider broke it.
- `mas-runner:tests-use-what-is-gone` is failed if, without the old behaviour, a consumer's code
  compiles and its tests do not, because they name something of the provider's packages that is no
  longer there. It is known from what the compiler says about `*_test.go` files. Not recognised:
  packages imported with a dot, types that a test only has through its own module, and
  `cannot use ...` complaints; these are ordinary failures.
- `declared` counts the tests that the run was to execute: those of the kit, the pseudo-tests that
  the runner knows a result for, and in Go the check of the realm's own `go.mod` where a run has it
  (§11.9). A `green` may have that check and its `control` not.
- **Go modules that the runner cannot get** are no verdict: the request is given back, and the reason
  names module, version and one of two classes. *It could not be downloaded here*: whoever runs
  the runner has to give it access. *The version does not exist*, as far as the proxy or the repository
  says. If only the patch asks for it, waiting must end: after `version_patience` (30 minutes unless
  set) the run is signed as failed, by the test that needs the module, and the log says what to do.
  That is so for a version that does not exist, and for a module, whatever the reason, that neither
  `go.mod` nor `go.sum` names at the base or in the provider's checkout; agents make modules up. The
  patience is there because proxies remember for a while that a version was not there, and to give
  the runner access. What the base or the provider names is never held against a patch, and nothing
  is signed for a `control`. A `go` line that asks for a newer Go than the runner's is treated in the
  same way, as the module `go`. What the download says is only in the runner's own log.
- Evidence and the `test-kit` tuple name every test. With the hub's default limit of 1 MiB for a
  tuple there is room for about 7,600 tests with ids of 100 bytes.
- The runner re-checks before each claim and before publishing that its own key is
  still accepted by the newest root-signed trust policy, and stops if it is not.
- Completion is one step: `consume(request lease) → out(evidence)`. A failed run is
  still evidence (`FAILED`), not an error. Infrastructure errors release the request.
- What a hostile test can still do in v0.1, because it runs as the runner's own OS
  user: find and overwrite the report, or read the runner's key file.

### 11.6 Merge actor loop

For its realm: claim a `patch`; verify the signed authorship statement; admission
(`patch_from` or signed delegation, `forbid_paths`, base equals branch head); build and
publish the candidate; out the verify-requests of §11.4 (dedup makes this idempotent);
wait for matching `evidence`, verifying each envelope with `Observed::at(tuple rev, tuple
time)`; evaluate; on success the two-phase merge of §6 step 5; on a definite failure out a
`rejection` and re-open the task with `round + 1`, or mark the obligation `exhausted` and
raise the problem `<contract>/exhausted:<task key>` after `max_rounds` (default 3, exactly
three attempts). Until that is settled, nothing about the contract merges. It renews its
patch lease while waiting and gives up cleanly if the lease is lost. Trust policy, realm
and policy are re-read and authorship and paths re-checked for as long as it waits, and
the verdict step fails if any of them changed, so a decision is always made by the rules
in force at that moment. Missing or no longer valid evidence defers the patch; it never
counts as a failure. The verdict on a `contract` patch also requires that no question on
the contract is open. If one step offers several patches for a task, one of them answers
for it. A reconciler handles `merge-intent` without `merge-record` as described in §6 step
5. A candidate can therefore have several verdicts; the last one before the merge counts.
Scans have no upper limit: an actor pages through all matches, so tuples that do not count
cannot hide or block the genuine ones.

- A patch with a stale base, one that was given up, one with a bad signature and one by
  somebody without permission do not use up a round. After 20 of them they do.
- What a rejection says and the diff that was turned down go into the brief of the next task, but only if the patch came from somebody the realm accepts work from. Otherwise (`author-not-admitted`, `bad-signature`, `not-asked-for`, and any other reason if signature or author do not hold) the brief gets the reason and one fixed sentence, and nothing that is in the patch, not even the name of a file: any agent can take any task, and the next one works for somebody else. The `rejection` tuple keeps the whole detail for people. The diff and test output of an earlier patch by somebody accepted stay in the brief.
- A run that was cut off without a failed test is asked for again until there are three
  such runs; then it counts. Otherwise the first complete answer to a request stands, and
  later ones change nothing.
- Runs of a realm's own tests are compared only if they are about the same list of tests, that is,
  the same kit manifest. The newest manifest counts. If the realm's settings, the runner or its
  version have changed in between, the earlier runs are out of date: they are asked for again, and
  no round is used. If that happens three times to one request, two runners disagree, and
  `<contract>/runners-disagree:<realm>#<evidence id>` names the tests that only one of them has.
- If a request that a merge actor waits for has been given back at least `stuck_tries` times (3) over
  at least `stuck_after` (5 minutes), it raises `<contract>/runner-cannot-run:<realm>` with the run and
  the runner's last reason, and closes it when the evidence is there. Merges do not wait for it, but
  the runner spends time on each try.
- If requests that a merge actor waits for are out and no runner has taken any request in the space for longer than `evidence_timeout` (10 minutes), it raises `<contract>/no-runner:<realm>`, with the realm whose patch waits. The text names `mas run runner`. A runner takes whatever there is, one run after the other, so one that holds any request, or has begun with one since the merge actor looked last, is there. Of the time between two looks at most half of `evidence_timeout` counts, as no runner can take anything either while the hub is out of reach. The merge actor closes the problem once a runner has taken a request or nobody waits any more; a restart of the merge actor does not close it. It is not raised as long as `runner-cannot-run` holds for the same contract, and no merge waits for it.
- When a patch is decided, and in each pass, the merge actor takes back its realm's open requests that
  no patch and no unrecorded merge needs. One that a runner has begun is left to it. A space made by
  an older version lacks the permission until `mas reissue`; the actor says so once.
- An expand patch for a change whose removal has merged is rejected (`already-removed`).
- A merge that is in the branch and is recorded again under a new key is judged by what was
  so when it was decided, which is when its first `merge-intent` was written. For a removal
  these are the consumers that had adapted or depended on the contract by then, and the
  commits of theirs that it was tried with, as long as those are in their branches. If the
  evidence for such a commit no longer counts, the tests are run for that commit again. If
  the result does not satisfy the policy, the merge actor raises
  `<contract>/merge-not-vouched-for:<realm>#<evidence id>`. Closing it (owner of the realm or
  of the provider) has the tests run again; otherwise the owner publishes a policy that the
  merge satisfies, or takes the commit out of the branch.
- If tests fail with a patch, the same tests are run without it. If they fail there too, or do
  not count because more tests are skipped than the policy allows, no round is used and the
  problem `<contract>/tests-fail-without-patch:<realm>#<id>` is raised. The tests run again
  when an owner of the realm or of the provider closes it; nobody else's word takes evidence
  back. Reasons and problems name a log by the command that prints it: `mas blob get sha256:…`.
- The same problem is raised, with the lines of the compiler and without using a round, if the
  branch of a consumer in Go did not compile before the change either. The problem says who probably
  broke it: the consumer's branch, or the provider's first patch if the branch builds with its
  own `go.mod`. It also says so if only `go vet` objects.
- If a consumer's tests in Go use what is to go (`mas-runner:tests-use-what-is-gone`), no patch can
  help, and none loses a round: `<contract>/tests-use-what-is-gone:<realm>/<target>` is raised for the
  owner. The owner raises the provider's version in `go.mod` to the commit of the expand patch,
  where there is the old and the new, changes the tests, pushes, and closes the problem. If only the
  tests used the old, there is nothing left to adapt then, and the text says to withdraw the
  dependency until the change is finished.
- Every rejection and every `exhausted:` problem names the tests that failed, and says in the words of
  the adapter or the runner why the module does not fit its own `go.mod`, which module is missing, or
  why a run was cut off. What tests have printed is not taken for such a reason. If a second patch fails
  the same test in the same way, no further round is paid for: the problem then says that the
  tests or their data (YAML, JSON) may still have the old. Two failures are enough for that, as
  nobody can tell from runs whether the patch or the test is wrong.
- A patch for an adaptation whose `control` passes is turned down as `nothing-to-adapt`, one for a
  dependency that was withdrawn as `dependency-withdrawn`; neither uses a round.
- While a patch waits for evidence, the merge actor looks at the branch once a minute. If it has
  moved, the patch is turned down for its stale base.
- If a removal fails only at a consumer, the rejection names that consumer's owner, as the
  consumer's branch may be at fault, too.
- If patches wore a task out by failing a kit that the change pins, the problem says that the kit
  cannot be exchanged, and what that means (§13).
- The brief of the next round has the ends of at most three logs (4 KiB each) and the
  rejected diff (at most 16 KiB).
- The realm's owner opens an exhausted obligation again with `mas problem retry`, with a
  new round, also if its problem was closed already. Only a task that the flow, the realm's
  merge actor or an owner wrote is put out again.

### 11.7 Worker loop

Configuration: person, agent key, owned realms, harness. Claims `task` tuples for
owned realms, and for realms where a signed `delegation` names the person and the task
is `open_to = delegates`. It claims nothing while its key is not listed, revoked or expired,
and nothing in an owned realm whose newest policy does not name the person in `patch_from`,
unless a delegation covers the task: the merge actor would turn the patch down. It logs the
reason once. For a claimed task: fetch the realm at its branch head into a
fresh workspace, materialise the fixture if the brief names one, run the harness with
the task's brief, renew the lease on progress, and on `Done` compute the diff, store
it as a blob, sign a Patch statement and out the `patch`, then consume the task in the
same step. Usage events are summed into one `usage` tuple per run.

- The agent ran and delivered nothing (it failed, changed nothing, reached the wall-clock
  limit or added a secret): the worker calls `fail` and the attempt counts.
- `LimitHit`, `Refused`, `Unavailable` or a failure before the agent started: it calls
  `release`, no attempt is burned. After a limit it publishes `capacity{state: limit}` with
  a TTL; after an outage it backs off locally. It leaves a task alone after `max_refusals`
  refusals, a count kept in memory.
- A worker that is asked to stop (SIGINT, SIGTERM, or SIGHUP unless ignored at the start)
  ends its agent and releases its task, so neither the lease nor an attempt is lost. If it
  is killed or cannot reach the space, the lease runs out and the attempt counts.
- It waits up to 5 minutes for the decision on its own undecided patch before it starts
  another task in that realm, and it follows newer trust policies.
- The environment for tests depends on the role: an adapting agent gets the provider's
  checkout, a provider's agent its own. A program in the run directory runs the tests with the
  old behaviour on and off, if the harness can run programs: `../check.py` for Python,
  `../check/run` for Go. It ends with 0 if all passed, 5 if no test ran (none found, or all
  skipped) and 1 otherwise. For Go it is built for each run with the person's own go command. If
  there is none, the task is released with a reason that says so, and no attempt is counted.
- `../check/run` uses the person's environment only to download modules. Building and testing get
  what a runner gives them (§11.9): an empty `HOME`, the runner's `PATH`, no access to modules
  over the network, and the variables in `test_env` of the table `[worker]`, nothing else. The same
  holds when the worker runs it itself. It also ends with 1 if the module no longer builds, or its
  tests no longer pass, without the provider's checkout (§11.9), and it says so if the tests use
  what is gone, which the agent is not to mend. A step is cut off after `run_timeout` of the table
  `[worker]` (300 s unless set), and the brief says so. If tests leave something in the workspace, or
  change it, the check says what, and goes on with a copy of what was there at the beginning.
- `../check.py` runs tests in Python with the person's environment, but with an empty `HOME`,
  without the variables of a cluster, and with the packages the person has installed.
- Every agent, whatever the language, gets the variables in `test_env`, and
  `KUBECONFIG=/dev/null` unless `test_env` has another one. `KUBERNETES_SERVICE_HOST` and
  `KUBERNETES_SERVICE_PORT` are taken away, so an agent in a pod does not find that cluster.
  That keeps tests from using a cluster by accident. It is no sandbox: the agent keeps the
  person's home directory and can start tests in its own way.
- The agent of a provider in Go is told about both switches for the old behaviour. That of a
  consumer is told that neither belongs into its code. If its `go.mod` requires the provider's
  module, it is told to raise the version with `go get <module>@<commit of the fixture>`, then to
  run `go mod tidy` and, if there is a `vendor` directory, `go mod vendor`, and to leave `go.mod`
  alone and say so if that version cannot be had.
- If the repository has submodules or links, the agent is told which directories are empty and what
  a patch cannot do (§11.3).
- An agent that works by delegation is told which files the delegation covers. If `go.mod`,
  `go.sum` or `vendor/` are not among them, it leaves them alone and says in its summary which
  `go get` the owner has to run. The worker does not check this; the merge actor does.
- A patch leaves out bytecode, swap files and nested repositories. In realms in Go it also leaves
  out what Go leaves behind: new programs built by Go, new coverage profiles, and a new `go.work`
  that leads out of the repository. These are recognised by content. Files of the base commit are
  never removed, nor are they after they were moved or copied. The end of the patch's summary
  names what was left out, except for bytecode and what `.gitignore` leaves out anyway.
- Workers of one person take turns in a realm: none starts anything there while another
  holds a task, even one whose delegation was taken back. If two claim at the same time,
  the earlier claim goes on and the other task is given back.

### 11.8 Processes

An agent or test run ends with the process that started it, even if that is killed: a
guard process leads its process group and kills it when the parent is gone. Each actor
keeps its temporary files in one locked directory that only its user can read; the next
actor to start with the same parent directory removes abandoned ones. After a request to
stop, writes to a space that does not answer are given up after about 5 seconds, except
the offer of a finished patch. The runner's `python` may be a name, which is resolved to
the real interpreter, or a path, which is started as it is and may be a wrapper that
confines tests. An actor whose token the hub does not know ends.

A second SIGINT or SIGTERM ends a process at once and leaves behind what a crash does:
leases run out. A repeat within 200 ms counts as the first. With `--once --wait`, an actor
that has claimed nothing gives up after that time, also if the hub never answers; what it
has claimed it finishes. The demo, `mas doctor` and `mas kit publish` work in such a directory as
well; a demo that is kept on purpose has a file `keep` in it.

### 11.9 Test frameworks

`framework` in the `realm` tuple and in kit manifests names the adapter; `test_dir` says where
it works.

| | `python-unittest` | `go-test` |
|---|---|---|
| `test_dir` | a directory that has nothing but tests (default `tests`) | the directory of `go.mod` (default `.`, the root) |
| The test files | everything below `test_dir` | below `test_dir`, every `*_test.go` and everything in a `testdata` directory |
| `forbid_paths` unless set | `<test_dir>/**` | `**/*_test.go`, `**/testdata/**`, below `test_dir` |
| Test ids | `module.Class.test` | `<import path>.<TestName>`, and three about the whole module, see below |
| How the consumer gets at the provider | imports from `MAS_FIXTURE_DIR` | the provider's modules replace those in `go.mod`; other files from `MAS_FIXTURE_DIR` |
| Old behaviour off | `MAS_OLD_PATH=off` | the same, and the provider's code is compiled as with the build tag `mas_old_path_off` |

Everything that is said about "the tests" (tree digest, archive of a kit, `tests from base`)
is about the test files, with paths relative to `test_dir`. A published kit takes the place of all
test files, with one exception: in Go the provider's `testdata` directories stay, as its code may
embed them, and the kit's files are put over them. If a file of the kit has changed after the run,
or there is another `*_test.go`, the run fails.

For Go:

- The adapter is a program of the runner's (its source is in `mas-go`), built with the machine's
  Go, 1.24 or newer, when the first request needs it, and again if a test has changed it. None
  of the repository's code runs in its process. It calls `go test -json ./...` and reads the
  results from the events; the output of tests goes to the log.
- **Declared tests** are read from the source by the rules of `go test`: tests, fuzz tests
  (with their seeds) and examples with an output, in the files that the platform builds. Hence
  a package that does not compile still has its tests. A subtest counts for its test: one that
  fails or is skipped makes the test failed or skipped. Of two tests with one name, in a package
  and its external test package, the second gets the id `X#2`. A package whose `TestMain` ends
  without running the tests has failed. A Ginkgo suite counts as skipped if specs of it were;
  pending ones are only logged. What tests print can make a result worse, never better.
- **Settings of a realm.** `build_tags` are set for every build. The tests of packages that match
  `skip_packages`, such as end-to-end tests that need a cluster, are compiled but neither
  declared nor run. `GOFLAGS` has no effect, so that everybody builds the same.
- **The provider.** If the module requires one that is in the fixture (nested modules
  included), the adapter works with a copy of `go.mod` in which `replace` directives point to
  the fixture; so do those for what the provider's modules require of each other. The checkout
  itself is not changed. The requirements that the provider's new version adds are taken in. If
  nothing is required from it, `go.mod` and `vendor/` are used as they are. A nested `go.mod` of the
  provider that cannot be read is logged and left out. `go.work` is ignored; if that is why a module
  is missing, the message names the `replace` that `go.mod` needs instead. No other toolchain is
  downloaded.
- **The old behaviour off.** A module that is tested for itself, as the provider with its own
  tests and kits, gets the build tag. For a consumer, only the provider's files are compiled as if
  the tag were set (`go build -overlay`). The consumer's own are compiled as in everybody's build, so
  code that hides the old behind the same tag has not adapted. `MAS_OLD_PATH` is in the
  environment of both. A test that starts the go command on `MAS_FIXTURE_DIR` itself has to pass the
  tag. Files that are left out stay in place with a constraint that is never true, so they can still
  be embedded, and no other module can take the place of a package that is gone. A provider with more
  than 10,000 files and directories by way of links to directories cannot be tested that way.
- **Compile errors count.** Tests in a package that does not compile have failed. In addition
  two tests about the whole module are always declared: `go build ./...`, that all packages compile
  and all programs link, without their tests; and `go vet ./...`, that all tests compile, too, and
  that vet has no objection, as `go test` runs it. A module without any package declares only the
  first, so that a patch can add the first package, but none can take the last one away. So a
  consumer that uses a field which goes with the old behaviour has a red `control`. One that does not compile with the old behaviour on either
  proves nothing (§11.5). A build that fails for another reason than the code (no space left, a
  damaged cache, a Go that is too old, a signal, a fault in Go's own files) ends the run without a
  result, as a timeout does. In doubt it was the machine: a red `control` for such a reason would
  prove something false. For modules that are not there, see §11.5. A program whose `main` is only
  in files that build constraints leave out on this system does not count; the log names it.
- **What comes from the provider.** `go.mod takes from the provider: <modules>` is declared if
  `go.mod` requires any of the provider's modules. It passes if `go.mod` still requires one, and if
  packages of the provider's are still in the build where they were at the base: in the code, or only
  in the tests, which the name of the test then says. So an adaptation that copies the provider's
  code instead of using it fails. One remaining import is enough. A required module that is gone
  fails nothing by itself; if a package of it is used, `go build ./...` fails and says so. A realm
  that no longer uses the provider at all withdraws its dependency instead.
- **The consumer's own `go.mod`.** `go build -mod=readonly ./...` builds without the fixture, with
  the versions that `go.mod` names or with `vendor/`, which has to be what `go mod vendor` makes.
  A patch that uses a new field without raising the requirement would break the consumer's branch,
  and fails here. In `regression` and in the agent's check it is about tests, too: those that use the
  provider are run once more that way, and one that passed with the checkout and fails now makes this
  fail. That second run finds the repository as the first one did, and new directories for `HOME` and
  temporary files, so tests may leave files behind; the provider's checkout is the same for both. If
  time runs out meanwhile, the log says that they were not checked; tests that take more
  than three times as long as before count as hanging, and fail. Only a machine that can download
  these versions can tell, so this is never declared: a run without network must not have another kit
  than one with it. `green` and `regression` of an adaptation report it in addition if the base built
  that way on the same runner; otherwise the log says that it was not checked, and why. A new
  `replace` of one of the provider's modules by a path or by another module fails it in any case; one
  by a version of the same module, the usual way to pin it, is judged like a requirement. It also
  fails for a `vendor/` that cannot be made again for a reason in the repository, and for a new
  `toolchain` line that names a newer Go than the runner's: others could not run the branch as it
  was tested.
- **Time.** There is one limit for a whole run. When nine tenths of it are over, the log names the
  tests that are running, what they printed and where they hang.
- **Network.** Before the tests are listed and run, the adapter fetches modules with the
  runner's own environment (without its `MAS_*` variables) and `go_env`, for access to private
  modules. No code of a repository runs then. What the go command says while it fetches is only
  in the runner's local log, as it could have credentials in it. A part of the time is kept back
  to find out what is missing: a tenth, at least 15 s, at most half.
- **Environment of the tests**: `PATH` with the go command, an empty `HOME`, `KUBECONFIG=/dev/null`,
  `GOTMPDIR`, Go's caches, which all tests share, and `GOPROXY=off`, `GOSUMDB=off`, `GOWORK=off`,
  `GOTOOLCHAIN=local`. They do not get `go_env`.
- **Sockets.** A Unix socket's path may have 107 characters at most, and tests like to put one into
  `t.TempDir()`. That is at most 40 characters longer than with plain `go test`, provided that an
  actor's work directory, `<work_dir>/mas-actor-00` or the next number that is free, has at most 28;
  it has 17 with `/tmp`.
  `mas doctor` warns if it is longer.

Tests in Python get an empty `HOME` and `KUBECONFIG=/dev/null` from the runner as well, and still find
the packages that the runner's user has installed.

## 12. Evidence bundles

A bundle is about one contract or one ticket. For a ticket the patch may have been made for an older head than the merge names; there is no change, fixture or delegation, and what the policy asks is evaluated for role `code`.
Instead, the bundle has the ticket, its jobs, and the tests accepted for them with their signed patches. Export reads what refers to something before what
it refers to, so work may go on meanwhile.

Only role `code` counts as a merge of a ticket. The verdict has to go by the policy version in force at that time, and that policy has to take tickets. The merge
intent has to be there, and so do the tests in force before the merge: their signed patch by an author the realm accepts, and the run by which they were
accepted. Every test that passed in `regression` has to have passed in `green`. The unsigned fields of an evidence tuple (role, `tests_from`, policy) have to agree with what is signed. If the key by which the tests were accepted has been revoked
for that time, the merge still counts once it has been judged and recorded again with a new key; who wrote the tests has to be shown all the same, and the report says so.

The headline counts merges and says how many jobs are not done: `VERIFIED: 2 merges for ticket X in space Y. NOT DONE: 1 of its 3 jobs`. Jobs that are done without a merge
are listed as such. A bundle without a valid merge record does not verify.

Not shown for a ticket is that the tests say what it asks for, or that two people's agents did tests and code; the report names the tests that failed without the change and pass
with it. The ticket's text, the list of its jobs and their states are the hub's word and unsigned, and answers are not proven. A missing job number, or a missing job that something else in the
bundle names, makes verification fail; a last job that was removed with every trace of it cannot be noticed, so the report never says that the ticket is complete.
Every merge actor can add `tests` and `merge-record` tuples about any ticket, and nobody can take them away. So `export` leaves out, by name, tests that are not for a job of the ticket in their realm, records of a realm that has no job in the ticket, and records that no intent of the realm's merge actor announced just like that, the number of the patch included. `verify` does not take tests of a realm without a job in the ticket for a sign that a job is missing.

`mas evidence export` writes the trust policies, realms (with the addresses of their
repositories), realm policies, kits, changes, dependencies, obligations, patches,
delegations, evidence, verdicts, merge records and the merge intents that announced them,
of one contract, to one file. `mas evidence verify` needs that file and the root public
key, no hub and no profile. It verifies every signature and that each statement was made
for the space the bundle names, evaluates the policies again and compares the verdicts.
`export` leaves statements of other spaces out and says so. A removal needs an earlier
merge of every declared consumer, and the report lists the consumers covered, including
those whose owner's key was revoked since.

A merge recorded again under a new key is judged by the time of its first intent.
The number of the patch in a merge record is not signed, so anybody can put a copy up with another one. A record that does not hold is no failure if an earlier one in the bundle has the same signed statement and holds. A later copy never makes up for an earlier record that does not hold.

It does not prove: revisions and times (they are the hub's word), that the tests really
ran (the runner's word), that a commit is what its patch makes of its base, that all
consumers declared themselves, that the bundle is complete, or where the main branches are
today.

## 13. Setting up a group

A group describes itself in one file without secrets, `space.toml`: people, realms,
contracts and policy settings. `mas init` makes the root key, a key and a token per
participant, the root-signed trust policy, the hub's configuration and one profile per
participant. People can make their keys themselves and give only the public halves. The
root key goes offline and is needed again only for `mas reissue`: somebody joins or
leaves, or a key is revoked. `mas apply` puts the manifest into the space (the admin the
trust policy; each owner their own realms, policies, dependencies and first contract
versions) and can be repeated without effect.
`mas reissue` works with `hub/server.toml`, `operator/trust-policy.json` and `root.pub.json` as `mas init` or the last `mas reissue` wrote them, and `mas apply --dir` with `operator/`; these stay with whoever keeps the manifest, and `mas reissue` names those that are missing. The hub has to be started again to learn new
tokens and forget withdrawn ones. The id of a space cannot change, as everything signed
names it. A space made before 2026-12-24, whose trust policy names no space, cannot be
continued. After an update of MAS, `mas reissue` adds the permissions that the new version needs
to the hub's configuration and says which; the hub then needs the new `server.toml` and a
restart. If an older version has brought the obligation of a finished change back, the new one takes
it away again; an open `nothing-to-adapt` or `late-dependency` about such a change has to be closed once. Go kits that an older version published without `go vet ./...` have to be published
again; `mas propose` refuses them.

`mas reissue --revoke` takes a principal or the id of a key. The id of a key that is revoked
already, with an earlier `--from-rev`, distrusts it from that revision on and leaves the
current key alone. After an owner's key is revoked, `mas apply` publishes the realms,
policies and dependencies again that no longer count. Changes, test kits and delegations
from that revision on have to be made again: kits under another name, a change with another
name for the new version (`mas propose --to`). Tickets that such an owner wrote
from that revision on end (§14.4, rule 9): the problem `ticket-does-not-count` names each one that
was not done, and the owner writes those that are still wanted again under another id.

When an owner leaves, the realms that nobody takes over are withdrawn first, with the
leaver's own profile: `mas --profile people/NAME/owner.toml apply MANIFEST --withdraw`. If
that was forgotten and the key is revoked, `mas apply` warns that the realm is still in the
space and what waits for it. The way out: enter it in the manifest under a present owner,
without `consumes`; `mas reissue`; start the hub again; `mas apply --withdraw`; then take it
out of the manifest.

What a repository must do to take part:

1. Its tests are found by `unittest` below `test_dir`, or run by `go test ./...` in `test_dir`,
   where `go.mod` is (§11.9), which is a real directory of the repository. It may have submodules and
   symbolic links (§11.3), but the tests cannot use what is in a submodule, nor what is outside of
   the repository; `skip_packages` leaves such packages out. A realm is one Go module. Tests in
   nested modules are neither run nor protected unless the module is a realm of its own; those
   behind build tags that `build_tags` does not name, and in packages under `skip_packages`, are not
   run either.
2. The provider's first patch keeps the old behaviour and leaves it out with
   `MAS_OLD_PATH=off`. In Go, what only the compiler can leave out, such as a field of a struct,
   is left out with the build tag `mas_old_path_off`: a file that begins with
   `//go:build !mas_old_path_off` declares the old and the new, another with
   `//go:build mas_old_path_off` only the new. The tag is for the provider's code and kits only.
3. Consumers' tests and kits in Python import the provider from `MAS_FIXTURE_DIR`. In Go the
   consumer's `go.mod` requires the provider's module, which is replaced by its checkout. If it
   does not, its tests get nothing of the provider but `MAS_FIXTURE_DIR`.
4. A consumer's tests fail against the new version with the old behaviour off; otherwise
   its adaptation cannot be proven. In Go it is enough that something does not compile. The
   tests themselves must not use what is to go, such as the old field, and neither must their data
   (YAML, JSON): agents may not change them, so the owner does that by hand, best before the change
   is proposed. Where that is not possible, the problem `tests-use-what-is-gone` says what to do
   after the provider's first patch has merged (§11.6); it costs no round. Old test data is only
   noticed when two patches have failed.
5. A removal kit fails while the old behaviour can still be had. In Python it sets
   `MAS_OLD_PATH=on` before importing the provider. In Go it should compile while the old
   behaviour is there, for example by looking for a field with `reflect`, and also check
   something that no build tag changes, such as the resource's definition. A change without a
   removal kit is never finished and holds up later changes of the contract.
6. After the first patch has merged and before the removal, the provider's own assertions
   about the old behaviour are taken out of its tests, by hand, on the main branch.
7. No test is skipped, or the policy of the realm and that of every provider it consumes
   from allow it (`max_skipped`, 0 unless set): the provider's policy also judges the
   consumers' tests when the old behaviour is removed. `mas doctor` on the runner's machine
   checks this.

A kit that a change pins cannot be exchanged. If it is wrong, the change is never finished: the
old behaviour stays, and later changes of the contract wait. So a kit has to be tried thoroughly
before `mas propose`, for example with `--against` on a checkout that has the new behaviour.

`mas kit publish` tries a kit once and prints why tests fail. In Go it refuses a kit that could
never pass or would not be run: syntax errors, packages of modules that the provider's `go.mod` does
not require, files that build constraints or `skip_packages` leave out, files in a nested module.
One in Go for behaviour that does not exist yet does not
compile, which counts as failing. A removal kit in that state is published with a warning, as
its failing proves nothing; an old-shape kit is refused. With `--against` every kit has to
compile. In Go a field that is declared but never set is 0 and nothing complains, so a
new-shape kit should compare the old and the new field.

A delegation for a consumer in Go has to cover `go.mod`, `go.sum` and, where there is one,
`vendor/**`: adapting raises the provider's version there.

Go's build cache grows by what has changed. Only agents' runs compile everything of a repository
again, as their directories have a new name each time. `go clean -cache` empties it, but not while a
runner is testing. Tests are built from the module cache of the runner's user; a
dependency changed there by hand is not noticed.

The reference scenario exists twice, with the same names: `demo/fixtures` in Python, and
`demo/fixtures-go` with a Kubernetes operator that owns a custom resource, whose definition is
the contract, and controllers that read it, reduced to what the change touches.


## 14. Tickets and jobs

General work is the core of MAS: a ticket comes in, agents work on it, find out what else is
needed, and others pick that up. The contract change of §6 is one recipe beside it and uses the
same space, worker, runner and merge actor.

### 14.1 The idea

1. The **bridge** sees a ticket in GitHub that a maintainer has labelled, and puts it into the
   space. `mas ticket new` does the same without GitHub.
2. The **flow** makes it the first **job** and puts out a task for it.
3. An agent takes the task. It hands in, in one step, its result and a **report**: what it did,
   and what other work it found.
4. The flow turns found work that the ticket needs into further jobs, and other agents take them.
   A job that cannot go on without them waits, and goes on with their results. Found work that
   the ticket does not need becomes a **follow-up**, for which the bridge opens a new ticket.
5. Code is written tests first: one task writes tests that fail, another makes them pass. The
   runner signs both runs, and the merge actor of the repository merges.
6. The bridge keeps one comment in the ticket up to date and closes the ticket when all its jobs
   are done. If something waits for a person, a comment of its own says what and what a person can do.

No model decides any of this. The flow and the bridge are deterministic; agents only do jobs and
report.

### 14.2 Names

- A **ticket id** is a name in the sense of §11.1. For GitHub it is `<owner>.<repository>.<number>`,
  which is unambiguous, as an owner has no dot. If a ticket is started again it is
  `<id>+2`, `<id>+3` and so on.
  Any other ending belongs to the name. `mas ticket new` refuses an id that is the name of a contract.
- A **job** is a number within its ticket, from `1`, written as a string without leading zeros or sign.
- Kinds that existed before (`task`, `patch`, `verify-request`, `evidence`, `verdict`,
  `merge-intent`, `merge-record`, `rejection`, `problem`) say in the fields `contract` and
  `target` what a piece of work belongs to. For a ticket these are the ticket id and the job.
- `TaskRole` has three more values, the **ticket roles**: `test` (write tests that fail), `code`
  (make them pass) and `answer` (find something out; nothing is merged). A task of such a role has
  neither a fixture nor an obligation, and `open_to` is `owner`.

### 14.3 Kinds

| Kind | Fields | Payload | Written by |
|---|---|---|---|
| `ticket` | `ticket`, `realm`, `state` (`open` \| `done` \| `withdrawn`), `wants` (`code` \| `answer`) | `title`, `body`; optional `url`, `shown` (how people call it, `acme/shop#12`), `approved_by`, `approval` | bridge, owner, flow |
| `job` | `ticket`, `job`, `realm`, `state` (`open` \| `waiting` \| `done` \| `failed` \| `dropped`), `wants`, `role` (of its present or last task), `depth` | `title`, `description`; optional `found_by` (job), `needs` ([job]), `result` (`{summary, commit?}`), `why` (why it failed) | flow only |
| `report` | `ticket`, `job`, `realm`, `role`, `round`, `task` (key), `author` (person), `outcome` (`done` \| `blocked` \| `tests-wrong` \| `tests-do-not-apply`; the last two only with role `code`, and the last one only from the worker itself, before any agent has begun), `offers` (whether the same step offered a patch) | `summary`; optional `needs` ([job]), `found` ([`{title, description, realm?, wants, needed}`]) | agents |
| `tests` | `ticket`, `job`, `realm`, `round`, `base`, `commit`, `diff`, `patch` (id) | `author` (person), `touched` | merge actor |
| `follow-up` | `ticket` (it was found in), `number`, `realm`, `state` (`wanted` \| `filed`) | `title`, `body`; optional `url` | flow, bridge |

There is exactly one `ticket` tuple per id and one `job` tuple per ticket and number (dedup keys `<ticket>` and `<ticket>/<job>`, for a
follow-up `<ticket>/<number>`); a change of state replaces it in one step. `tests` and `report` are only ever added by their
writers and have no such key, as somebody else could occupy it; the flow takes reports. A `ticket` that does not count but
occupies the key of one is taken away by the bridge before it writes its own.

Role `bridge` is new among the principals. Permissions besides reading, and raising questions and problems like every role: bridge out/take `ticket` and
`follow-up`; owner out/take `ticket`; flow out/take `ticket`, `job`, `follow-up` and take `report` and `problem`;
agent out `report`; merge actor out `tests`.

What counts (§5, "unsigned tuples count by who wrote them"):

- a `ticket` if the bridge, the flow or an owner of its realm wrote it. One whose id has the form of an issue's (`<owner>.<repository>.<number>`, also with `+N`; `GithubIssue::of_ticket`) counts only from the bridge or the flow, as
  an owner could otherwise start work under the name of somebody else's issue; an owner's counts only if its state is `withdrawn`. If there are several, one by the bridge or the flow comes before an owner's;
- a `job` or `follow-up` if the flow did (a `filed` one also by the bridge);
- a `task` of a ticket role if the flow or a merge actor of its realm did, not an owner (`task_counts`);
- a `report` if the step that wrote it consumed the task it names, by the space's history, that task was the flow's or the realm's
  merge actor's, `author` is the person the hub saw, `offers` agrees with whether that step offered a patch, it is the first report
  on the task in that step, and the realm of the job accepts its author: `patch_from` of the newest valid policy of that realm, or the realm's owner. Without a valid policy only the owner counts.
  Otherwise the flow takes it away and puts the task out again: a stranger to the realm can neither answer nor add work;
- `tests` if a merge actor of the realm wrote it. The newest that counts is the one in force. It says which patch was accepted; its diff and author are taken from that signed patch, and are held against the present policies with every
  patch for the code (§14.6).

### 14.4 The flow rules for tickets

Each rule is one step whose guards repeat what it relies on, so passes can be repeated, cut short or
run twice.

1. **Start.** An `open` ticket without a job gets job `1` with the ticket's title, body, realm and
   `wants`, `depth` 0. If its realm is not known (no `realm` by its owner), or has no valid policy although code is wanted, nothing happens, and `mas status` and the comment on GitHub say so.
   A question needs no policy.
2. **Task.** An `open` job without a live task, undecided patch or merge gets the task of its `role`: `test` first if it
   wants code, else `answer`. If no owner declares the job's realm any more, the job becomes `failed` instead, and the reason says that whoever owns the realm has to declare it again with `mas apply`. When there are `tests` for the job that are newer than its last task, `role` becomes `code` and the `code`
   task is put out with `base_hint` = the `commit` of the tests. A rejection puts the next round out itself (§11.6), for `code` with
   `T` rebuilt on the present head as `base_hint`; the flow puts back a task that vanished otherwise. The commit in `base_hint` only says which tests are meant: the worker puts them on the head of the moment (§14.5), so a
   task that goes out after a wait or an owner's retry begins with everything merged since. Rounds count per role and never start again within a job.
   A task that vanishes without a report or patch that counts is put out again at most 10 times in a round; then the job becomes `failed`, and the problem names who took it last.
   If no work on a ticket could satisfy the realm's policy, a job that wants code becomes `failed` with that reason: no `control` for `test` and `code` or no `green` for `code`, a threshold above 1,
   no runner's signature, lines that only the change of a contract can meet. This is looked at while a patch waits, too. Once the policy is mended, that patch is turned down (`not-asked-for`) as long as the job has failed; if the problem is closed first, it is judged. So does a job that is found later for a realm without a valid policy.
3. **Report.** `take(report), take(job) → out(job), out(new jobs)…, out(follow-ups)…`, all in one step:
   - Found work with `needed` becomes a job with `depth` + 1 and `found_by`. If the ticket has a job with the same
     realm, `wants` and title (ignoring case and spacing), that one is meant instead.
   - A ticket that wants an answer gets no code merged. Needed work that wants code becomes a follow-up there. If the outcome is `blocked` and nothing else is named that the job could wait for, the job becomes `failed`, and
     the reason says that the agent holds a change of code necessary, which this ticket does not ask for.
   - Found work without it becomes a follow-up, once per realm and title and ticket, and not if a job of the ticket is the same, one of this report included. The follow-ups of earlier runs of the ticket (`<id>`, `<id>+2`, … with a lower number) count as well if they are `filed`, or `wanted` for a run that is not withdrawn. One that was only `wanted` when its run was withdrawn was never filed, and can be found again. Numbers and `max_follow_ups` are for each run.
   - `outcome: blocked`: the job becomes `waiting` for the found `needed` jobs and those in `needs`. Naming
     none that exists, only itself, or only jobs that are done, counts as a failed round. A report that names and finds no work at all is a question: the job becomes `failed` at
     once with the agent's words, so that a person is asked, as other rounds would only ask the same. Jobs that would wait for each
     other in a circle: the reporting job becomes `failed` and says which.
   - `outcome: tests-wrong` (role `code` only): the job goes back to `test`, the reason in the brief, the last tests as a document;
     at most twice, then it becomes `failed`.
   - `outcome: tests-do-not-apply` (role `code` only, by the worker): the job goes back to `test`, as after the merge actor's rejection of that name (rule 6). It uses no round, and the job's `result`
     stays as it is, as no agent has said anything.
   - `outcome: done`: with a patch, the job stays `open` until the patch is decided. For `answer` it is `done`, with the summary as
     its result. For `test` and `code` without a patch it is `done` only if something was merged for a job that it has waited for, and that after the tests in force for the job were accepted, if there
     are any, as those failed with everything before. An answer has done nobody else's work. Otherwise it is a failed round.
   - The summary of every report that counts goes into the job's `result` at once; it is final when the job is done.
   - A **failed round** puts the task out again with `round` + 1 and a document that says what the last agent
     said; after `max_rounds` (3) the job becomes `failed`.
4. **Go on.** A `waiting` job all of whose `needs` are `done` becomes `open`, and its task goes out again, with a document per
   needed job: title, summary, and the commit that was merged. If one of them `failed`, it keeps waiting.
5. **Merged.** A valid merge record of role `code` for ticket and job makes the job `done`, with the commit
   and the summary of the report as its result. A job that has `failed` stays so until its problem is closed, even if a patch of it merges meanwhile.
6. **Stuck.** A job becomes `failed` if its task was given up by the space, or if the merge actor turned the patch down for its last task and put
   out no other (rounds used up, `not-in-policy`). Two of its reasons are different: after `tests-do-not-apply`, whether the merge actor turned a patch down with it or a worker reported it, the job goes back to `test`,
   which uses a round neither of the tests nor of the code, at most 10 times per job in all; after `ticket-withdrawn` the task goes out again, without using a round, if the ticket is open nevertheless. If no tests that count are left, as the merge actor's key is no longer trusted, it goes back to `test` too.
   If the last patch was turned down, the reason has the words of the agent's last report, cut to 4 KiB, and then what the merge actor says; for ticket roles that names only the lines of the policy that are not satisfied, as people read it on GitHub.
   The flow raises the problem `<ticket>/failed:<job>#<id of the job tuple>`; the merge actor raises none for ticket roles, so that there is one to close. When an owner of the
   job's realm or of the ticket's closes it (`mas problem retry KEY --note TEXT`, or `close`), the job is `open` again and gets one more attempt with the owner's note in the brief, at its present `role`, or at `code` if there are
   tests in force that no `code` task has followed yet.
   If the last rejection is `author-not-admitted`, `bad-signature` or `not-asked-for`, the reason of the job, and so the problem and the next brief, says so without the detail of the rejection, which can quote the patch.
7. **Done.** An `open` ticket all of whose jobs are `done`, with no report left, becomes `done`.
8. **Withdrawn.** The jobs of a `withdrawn` ticket that are not done become `dropped`, their tasks are taken,
   and `wanted` follow-ups too. What was merged stays. An undecided patch is turned down by the merge actor (`ticket-withdrawn`, no new round), also if the ticket is `done`.
   If the ticket's tuple is missing, a patch waits. Once a ticket is `withdrawn` or `done`, the flow closes the open problems that ask for help with it, as nobody has to help any more: its own about failed jobs, and
   `tests-fail-without-patch` by merge actors. `merge-not-vouched-for` and `runners-disagree` stay open, as they are about the branch and the runners.
   A task that a worker holds cannot be taken: the worker sees that its job is `dropped`, `failed` or `done`, stops the agent and gives the task back, and then the flow takes it. What was used is recorded.
9. **Lost.** A ticket with unfinished jobs that somebody took, or replaced by one of another realm, is put back from the space's history, also if its jobs are done but it had not become `done` yet. Tasks
   of a ticket role that an owner wrote are taken away, as no report on them would count.
   If no version of the ticket in the history counts any more, as the key of whoever wrote it is not trusted any more or not for that realm, it is not put back: in one step its unfinished jobs become `dropped`, its `wanted`
   follow-ups are taken away and the problem `<ticket>/ticket-does-not-count#<id of its first job>` is raised, once. It tells an owner of the realm to write the ticket again, with `mas ticket new` and under another id, and
   then to close the problem. What was merged stays.

Problems about a ticket (keys that begin with the id of a ticket that counts, unless a contract of that name is known) hold up no other work, in particular no removal step of a contract change (§6).

**Limits** (settings of the flow): at most 20 jobs (`max_jobs`), 3 levels (`max_depth`) and 10 follow-ups
(`max_follow_ups`) per ticket. `max_depth` is the largest depth a job can have, so there are at most four in a row. If any needed work of a report goes beyond the
first two, none of it becomes a job and the reporting job becomes `failed`, with what it found in the reason; its follow-ups are kept. `max_jobs` and `max_rounds` are kept within 1 to 1000, the others within 0 to 1000. Follow-ups beyond the limit are named in the result of the job. A needed job in a realm the space does
not know does the same; a follow-up in one goes to the realm of the job, and says which was meant.

### 14.5 The brief and the report

The flow writes the brief: objective from the role and the job's title; as documents the ticket's text, the
job's description, the other jobs of the ticket with number, realm, title and state, the realms of the
space, the results of needed jobs, what earlier runs of the ticket have done (those of `<id>`, `<id>+2`, … that the space knows, whatever their numbers), with the follow-ups they have found, by realm, title and link, so that they are not reported again, and why the last round failed.
For a ticket that wants an answer it also says that nothing is changed for it anywhere.

The worker adds how to report, as it reads the result: the agent leaves `MAS_REPORT.json` at the root of its workspace:

```json
{"outcome": "done", "summary": "…",
 "needs": ["2"],
 "found": [{"title": "…", "description": "…", "realm": "pricing", "wants": "code", "needed": true}]}
```

For role `answer` the example has `"wants": "answer"`. Everything is optional; without the file, the outcome is `done` and the summary is the agent's last message, cut to 16 KiB; it also takes the place of a blank `summary`. The worker takes
the file out before it makes the diff. It has to be a plain file of at most 1 MiB with these members only; at most 20 found and 100 `needs`, titles up to 200 characters, texts up to 16 KiB, and
what is too long is refused, not cut. A file that cannot be read, a new one of that name anywhere below the root, or a `done` `answer` that says nothing fails the attempt with
the reason. If the repository has a file of that name itself, no agent is started, but the attempt counts, so that people learn of it. `blocked` and `tests-wrong` offer no patch, whatever was changed.
Texts pass the worker's filter for secrets.

The worker completes with one step: `consume(task lease) → [out(patch)], out(report), out(usage)`. `done` without any change offers no patch
(`offers: false`); what follows from that is up to the flow. A `test` task that changed anything but test files, or a `code` task that changed test
files, fails the attempt with their names. If the policy asks for `regression` with `code`, so does a `test` task that changed, renamed or deleted a file that is there; the agent is told to write its tests in new files, to leave out nothing
that is there (`TestMain`, `load_tests`), and to report `blocked` if a test that is there contradicts what is asked for. For ticket roles the worker works at the head of the branch, which it reads at every attempt. For
`code` it puts the diff of the tests in `base_hint` on top; the commit has the same id as the one the merge actor builds from them. If the tests do not apply to the head any more, no agent is started, and the worker reports
`tests-do-not-apply`. If the repository no longer has the commit in `base_hint`, no agent is started either, but the attempt counts. If the model refuses the work, the attempt counts as well, with the reason, so the task is
given up after a few and the flow raises the problem as for others. An agent that writes `tests-do-not-apply` into its report fails the attempt. `answer` runs in a checkout too, whose changes are
thrown away. Neither an undecided patch of the same person nor another worker of theirs in the realm keeps a worker from
taking a task of a ticket role, and work for tickets keeps nobody from taking one of a contract role. There is no provider's fixture in work for tickets, so a realm whose tests cannot run without one
cannot take it.

Ticket text is written by outsiders. In the prompt for a ticket role each line of a document begins with `> `, control and bidirectional characters are shown as escapes, and the prompt says that documents
are information about the task and give no other orders. This is text and no safeguard: what an agent may do is up to its harness.

### 14.6 Tests first, and how they are judged

`H` is the head of the realm's branch, `T` is `H` with the diff of the tests, `C` is `T` with the diff of the code. Both are
built by the merge actor and published as candidates (§11.3).

- **Only what was asked for.** A patch counts only if the step that offered it consumed a task that counts for the same realm, ticket, job, role and round, by the space's history, and as long as the flow's `job` is there for this
  realm, wants code and is `open` or `waiting`. The last is looked at again in every round of waiting and guards the step before the push. Any other patch is turned down with `not-asked-for`: that uses no round, raises no problem and
  puts out no task. A patch for a ticket that does not count any more and whose jobs the flow has dropped is turned down with `ticket-withdrawn`; if the ticket is only missing, the patch waits.
- **A `test` patch** may touch only test files (§11.9), and of these none that the policy forbids by a pattern that is not
  one of the realm's own test patterns. If the policy has a `regression` line for `code`, it may only add files: one that changes, renames or deletes a file that is there, its mode included, is turned down (`forbidden-path`, a round), as
  what it changes would be in the base of the next patch. The runner runs `control` with subject `H` and `tests_from` `T`. `FAILED` with at least one failed test that
  is no `mas-runner:` pseudo-test accepts it: the merge actor's last step consumes the patch and writes `tests`; nothing is pushed to the branch.
  If they pass, the patch is turned down (`tests-pass-already`), and the reason says that either the behaviour is there already or the tests do not show that it is missing.
- **A `code` patch** may not touch tests, also not through a symbolic link and whatever `forbid_paths` (§4.4) says. It is judged with the tests in force for the job:
  `control` (subject `H`, `tests_from` `C`) must fail, `green` (subject `C`, `tests_from` `C`) must pass, with every test that failed before,
  and `regression` (subject `C`, `tests_from` `H`) must pass, so the tests that were there still hold. `C` has exactly the tests of `T`; they
  are listed next to the code, as they need not even compile without it.
  Every test that passes in `regression` has to pass in `green` as well. If one does not, the tests of the job keep it from passing or from being run, for example with `load_tests`, an `__init__.py` or a `TestMain`; the two runs
  differ in nothing else. Then the tests are out (`tests-do-not-apply`, with the names). If a test of the job fails, or `green` does not compile, the code is to blame.
- **The branch may move on.** Several jobs work in one repository at the same time. For ticket roles a base that is no longer the head is no
  reason to turn a patch down: the merge actor builds `T` and `C` anew on the head and has them tested there. Evidence always
  names the head it was made for. Only if a diff no longer applies is the patch turned down. If it is the diff of the code (`does-not-apply`), this uses a round only if the patch was made for the very commit it is
  applied to. If the tests in force are no use for the patch (`tests-do-not-apply`: their diff no longer applies, they do not fail at the head without the code, their content is gone, the policy
  now forbids what they touch, their signature no longer verifies with the trust policy in force or the realm's policy no longer accepts their author, or they keep other tests from passing), it uses none, and the job goes back to `test`. At most 20 rejections of a task are free. If the branch moves while a patch is being judged or pushed, the patch is given back and judged again.
- What reaches the branch are the two commits `T` and `C`. Their messages name ticket and job.
- An open problem holds up no merge of a ticket role. A delegation never covers one. The author is checked before anything else, so a stranger's patch costs no round. A diff that is missing from
  the store or corrupt counts as one that does not apply. While the realm's policy can take no work on tickets, patches wait.
- **Tests that already fail at `H`.** If all tests that fail with the code fail at `H` without it as well, the merge actor raises `<ticket>/tests-fail-without-patch:<realm>#<id>` and the patch waits, without using a round. There is at most one such open problem per ticket and realm, however many patches wait and however often the branch moves: its key stays the same, and its text is replaced only if other tests fail. An owner of the realm who closes it dismisses all evidence for the ticket up to then, and the tests run again. Nobody has to close it once the tests are mended: the merge actor does, as soon as a patch with code for the ticket gets past them, whether it is merged or turned down for faults of its own. That dismisses no evidence. A patch with tests says nothing about those that are there, and closes nothing. If only some of the tests that fail with the code fail at `H` as well, the patch is turned down and the detail names those.

In the policy, `control` and `green` lines for `test` and `code` therefore mean the candidate's tests, and `regression` those of
the base. `mas init` writes these lines: `control` for `test` and `code`, `green` (twice) and `regression` for
`code`. With `regression` for `code`, the tests that are there stay as they are: work on tickets only adds test files, and a test that is no longer right is for a person to
change. If a realm's owner leaves out `regression`, tickets may change what existing tests say. A policy without any line for `code` takes no
ticket work: the flow marks the job `failed` with that reason. A line without `applies_to` is about the three roles of a contract change only.

The runner does not call a `control` for a ticket role broken if it does not compile: that code is missing is what the tests are to show. For Go it lists the tests next to `H`,
so that a module the code makes up counts against it; for Python next to `C`. Evidence for ticket roles must have no fixture, so a line with `fixture_old_path` cannot be satisfied for them.

What this proves: the tests failed without the change and pass with it, and whoever wrote the code could not change them. Not proven is which of the
tests are new (one that failed before counts as well), that the tests say what the ticket asks for (premise 1), nor that two different people wrote them: it is two runs of an agent that know nothing of each other.
New test files are code that runs next to the old tests. That these pass in both runs is shown; that they still test the same after the merge is not, as a new file could put something else in the place of what they use.
An answer is not proven at all.

### 14.7 The bridge to GitHub (`mas-github`)

A process of its own, as it alone holds the GitHub token (environment variable `MAS_GITHUB_TOKEN`, or the one the profile names). It holds
no state: everything is in the space or in GitHub. Every pass, by default each 30 s, and sooner if the space changes:

1. **Take in.** For each repository: the open issues (no pull requests) with the label. One counts if the newest `labeled` event for the label is by somebody with
   the permission `triage`, `write`, `maintain` or `admin`; labels that an issue template sets for a stranger do not count. It does not count either if somebody without such
   a permission has changed the title or the text after it was set, or less than 60 seconds before, as whoever set it may not have seen that. When a ticket is about to start, the bridge asks for this: GitHub's GraphQL
   API tells when a text was last edited and by whom (`lastEditedAt`, `editor`), the events tell of titles. If the label does not count, the bridge says so in a comment, once per approval, and asks to read again and set the
   label again; for labels set by people without the permission it says nothing. Comments void no label. If GitHub does not answer, the ticket waits for the next pass; if the token may not ask, no ticket starts, and the log and
   `mas doctor` say so. The id of the event is the `approval`; each approval starts
   a ticket once in the history of the space. So removing the label and setting it again starts the ticket
   anew, as `+2`. An issue has one open ticket at a time; if it has both labels, the one set last counts. The text is the issue's, and the comments up to the approval by people with such a permission, unless somebody without it was the last to edit them.
   Agents get what GitHub shows, as the maintainer saw no more: the bridge asks for the HTML that GitHub makes of a text (`body_html`) and turns it into simple Markdown. Only what stands between the tags counts, and besides that
   where a link leads to and whether a box is ticked. Pictures, formulas and drawings become `[picture]`, `[formula]` and `[diagram]`, without their source; so does anything between `$$` and `$$` in one paragraph. An element that the bridge
   does not know becomes `[left out]`, and so does the rest of a text whose HTML is not well-formed. Characters without a glyph are dropped. If GitHub does not send the HTML of a text, the issue is not started, and a comment says so.
   An open ticket under the id of an issue counts only if the bridge or the flow wrote it (§14.3); one that an owner wrote makes way for the bridge's. If the ticket of an approval is gone from the space, the bridge says so on the issue, once, and starts no other until the label is set again.
2. **Withdraw.** An `open` ticket is replaced by a `withdrawn` one if GitHub has a record of it: a `closed`, `unlabeled` or new `labeled` event after the approval, or the answer that
   the issue was deleted or moved. If it only seems so (not found, a state without an event), it has to seem so in 20 passes in a row. An issue that was closed and opened again counts as closed. Turning off the issues of a repository withdraws nothing.
3. **Follow-ups.** For each `wanted` one in a repository of the bridge: look for an issue by this account with the hidden mark of the follow-up;
   if there is none, create one, without the label, naming the ticket it comes from; then replace it by a `filed` one. If another issue was recorded meanwhile, the bridge closes its own as not planned. For a withdrawn ticket nothing is filed.
   Whether the fleet works on it is for a maintainer to say, with the label.
4. **Show.** One comment per ticket, found again by a hidden mark and its author: the state, a checklist of the jobs with realm, state and commit, and the
   follow-ups. It is only written if it differs. An open job `waits for a free agent` if nobody has its task, is `in work` if an agent has it, and for its patch the runs that are out decide: it `waits to be tested` as long as no runner has begun with any of them, and is `being tested` if one has. A merge actor holds a patch only from time to time while it waits for these runs, so that says nothing. If no runs are out, it is `being tested` if a merge actor has the patch, and `waits to be tested` otherwise. If nobody has anything of the ticket, the head says that nobody works on it. That somebody has taken a task or a patch does not wake the bridge, so a job without trouble costs about five
   edits. If the ticket cannot be started (rule 1 of §14.4), the comment says what an owner has to do.
   What waits for a person gets a comment of its own, as an edit notifies nobody, and the head says that a person is needed. If somebody works on another part of the ticket meanwhile, the head says both. The line of a job says that it needs a person if it is `failed`, or if its patch waits because of a problem with the tests or the runner. It does not if an agent has its task, or if runs for its patch are out again and the problem is `tests-fail-without-patch`. For a job that is `failed` it says why, that answering and setting the label
   again starts anew, and, if the space has the problem, `mas problem retry` with its key. For every other open problem whose key begins with `<ticket>/`, there is one comment for each key, with the text of the problem and
   `mas problem close`; one that passes by itself (`runner-cannot-run`, `no-runner`) says that nobody has to close it. As everybody in the space may raise problems, at most five of these are written per ticket at a time, those by agents
   last, and keys over 600 bytes are ignored. Once the job goes on or the problem is closed, its comment is edited to say so and keeps the reason. For a withdrawn ticket the comment about a failed job stays as it is, as it
   asks for the label to be taken off and set again. Tickets that are over are looked at for seven more days.
5. **Close.** When the ticket is `done`: the answer as a comment if it wanted one, the last state, then close the issue as completed, if the label is still there, nobody has closed the issue or changed the label since the
   approval, no other ticket of the issue is open, and the other label was not set after the approval and is still there. If somebody opens it again, it stays open.

The bridge looks after tickets with an `approval` and the id of an issue in one of its repositories that it or the flow wrote, and those that an owner of that repository's realm has withdrawn. Others, such as those of `mas ticket new`, it
neither shows nor withdraws nor closes, but it files their follow-ups. It asks GitHub whose token it has; GitHub does not tell Apps, so for them the profile names the `account`, `<app>[bot]`, and the bridge checks that there is one before it writes anything.
The account needs the role `write` in each repository, as GitHub tells only such accounts who may do what. Custom roles count by what they allow.

Trouble with one repository does not hold up the others: if it is archived, has no issues, cannot be found or is entered twice under two names, the bridge says so and tries again in the next pass. Only a rate limit, a
refused token or no connection ends a pass, and only wrong settings or a refusal by the space end the bridge. It reads with ETags, so a pass without news does not count against GitHub's limit of 5000 requests an hour. A ticket that starts costs a few more, one of them to the GraphQL API.
What GitHub refuses is asked for again after ten minutes.

Text by agents is defused before it goes to GitHub: no mentions, no hidden marks, no closing keywords with a reference, no lines that begin with a slash command such as `/approve`, cut to GitHub's limit. The token is sent to the configured host only, over https unless that is this machine, never follows a
redirect elsewhere, and is in no message or log. Rate limits are waited out as GitHub says.

### 14.8 Setting it up

```toml
[github]
label = "mas"                    # default
answer_label = "mas-question"    # default; the ticket wants an answer, not code
# api = "https://github.example.com/api/v3"   # its GraphQL API is then at https://github.example.com/api/graphql
# account = "my-app[bot]"        # only for the token of a GitHub App
# token_env = "MAS_GITHUB_TOKEN"  # the variable with the token; the token itself is refused here
# poll = "30s"

[[realms]]
name = "shop"
repo = "https://github.com/acme/shop"   # gives acme/shop; or github = "acme/shop"
```

A repository belongs to one realm and a realm to one repository. Without `github`, a realm has the repository that its `repo` names if that is on the host of `api`; `github = ""` is for a realm that takes
no tickets from GitHub, such as the second of two realms in one repository. Ticket ids keep the spelling of the profile. `mas init` and `mas reissue` make the principal and profile of the bridge if `[github]` is there; `mas run bridge` runs it. An agent's profile
serves every realm whose policy accepts patches from its person.

On an older setup, `mas reissue` adds the bridge and the hub's new permissions; the lines for tickets get into the policies when each owner runs `mas apply` again. Until then nothing is merged for tickets
there, and `mas ticket new` and `mas doctor` say so. `max_rounds` in `[flow]` of the flow's profile and in `[merge]` of every merge actor's have to be the same; no program can compare them.

- `mas ticket new --realm R --title T [--body FILE|-] [--answer] [--id ID]`, `mas ticket withdraw ID` and `mas ticket show [ID]` are for owners who do without GitHub; the last two also take the name on GitHub,
  `acme/shop#12`. An id that nobody gives is made from the title and six random digits. One that is the name of a contract, looks like that of a GitHub issue or was used before is refused.
- `mas ticket show ID` prints the ticket's text, the whole answer if it wants one, and the text of every follow-up that nobody has taken up. Without GitHub nothing makes a ticket of a follow-up, so the command for it is
  printed, too. One counts as taken up if there is a newer ticket for the same realm with the same title, apart from case and spaces. `mas ticket show` and `mas status` give the number of those that are not, also of tickets
  that are done. If a bridge has written anything in the space, they name the bridge instead, which opens an issue for each.
- `mas status` shows the open tickets with their jobs, then the contracts, or only what is named. For a job that nobody is at work on it says what it waits for and which process that is: a worker for a free task, the merge
  actor of the realm for a patch that none holds, a runner if none has taken a test run that was asked for, the flow rules if there is neither task nor patch, or a person if the merge actor has raised a problem. It cannot say
  which processes run: they show themselves in the space only by what they hold. `mas ledger`, `mas problem list` and `mas evidence export` take a ticket as well, by its id or its name on GitHub, which means its last run (earlier ones have ids of their own), and fail for a name that nobody knows. If there are other runs, `mas ledger` and `mas evidence export` name them by their ids; in the JSON of the ledger they are in `other_runs`, and `name` is the id that it is about. The bundle does not say it, so `mas evidence verify` cannot either.
- `mas problem retry` and `mas problem close` give a job that has failed one more attempt; what `--note` says goes to its agent. Both refuse if the caller owns neither the realm of the job nor that of the ticket.
- For the bridge, `mas doctor` asks GitHub about the token, the repositories and the labels, and whether the token may know who has changed a text. On the runner it also runs each realm's tests without a provider, as for tickets.
  For an agent it fails if no policy has the person in `patch_from` and nobody has delegated anything, or if the profile names none of the realms that accept the person. The worker logs the same as a warning when it starts, and
  goes on, as a delegation can still come.
- `mas demo [tickets|contract]` plays a whole story with a process for every actor. `tickets`, the default, sets up a group with `mas init`, `mas serve` and `mas apply` and runs a ticket against a simulated
  GitHub in the demo's own process; `contract` is the scenario of §6. Both take `--language python|go` and `--harness scripted|claude`; `--model` and `--claude-bin` need the latter, and what is wrong with the options is said before anything is played. The simulated GitHub
  (feature `fake` of `mas-github`) is in the program for this only.

### 14.9 What is left out for now

Changes for which no failing test can be written, such as documentation or a dependency update; pull requests instead of a push to the branch; more
than one ticket system; tests of one repository against the unmerged work of another, which is what the contract change is for; webhooks.
