# Tuple-space semantics and lineage: design brief

**Convention:** `[c]` = checked against search results in this run (snippets only; direct fetches of arxiv.org and en.wikipedia.org were refused). Anything without `[c]` is from memory, i.e. **(unverified)**.

## 1. Pure Linda (Gelernter, TOPLAS 1985)
- **Tuple**: ordered sequence of typed fields, e.g. `("vuln","repoA",42)`. **Template / anti-tuple**: same shape, mixing actuals and typed formals (`?int x`). Match = equal arity, type-equal per field, value-equal on actuals. Retrieval is purely associative: no addresses, no keys.
- `out(t)` adds a tuple and never blocks.
- `in(s)` blocks until a match exists, removes it atomically and binds formals. Choice among matching tuples, and among waiting processes, is nondeterministic.
- `rd(s)` is `in` without removal.
- `eval(t)` adds a **live tuple** whose fields are computed by new processes; it turns into an ordinary passive tuple when they finish. The 1985 paper has out/in/read; `eval`, `inp` and `rdp` came with C-Linda and "Linda in Context" (1989).
- **Generative communication**: a tuple exists independently of its creator and is bound to no receiver. This gives **space decoupling** (parties are anonymous) and **time decoupling** (lifetimes need not overlap).
- **`inp`/`rdp`** return false instead of blocking, which is troublesome for four reasons:
  - "No match" is a claim about global state at one instant, so a distributed kernel needs a total order or snapshot.
  - The result depends on whether `out` is instantaneous or asynchronous (Busi/Gorrieri/Zavattaro: expressiveness differs between ordered and unordered `out`).
  - The answer is stale on return.
  - It invites polling.

## 2. Weaknesses of the pure model
- **Destructive `in` + crash = lost tuple**: there is no claim state between "available" and "gone".
- **Multiple-rd problem** `[c]`: with repeated `rd` you cannot enumerate all matches, because it may return the same tuple forever. The `in`-all-then-`out` workaround needs a lock and blocks other readers.
- **No atomic multi-tuple operations**: "take A and write B" can be torn; there is no test-and-set.
- **No fairness or ordering**: a waiter can starve; there is no FIFO or priority.
- **No access control, one flat global space**: anyone can `in` anything; name collisions; no tenancy.
- **Matching cost**: naive matching is O(n) per operation. Real kernels partition by arity/type signature and hash the first actual field.
- **No failure semantics**: nothing is defined for process death, partition, kernel loss or durability. Tuples have no identity, version or expiry, so garbage accumulates. `out` is unbounded, so there is no backpressure.

## 3. Descendants: what each added and why
| System | Addition | Why |
|---|---|---|
| Multiple tuple spaces (Gelernter 1989) | First-class, nested spaces | Scoping, modularity |
| Bauhaus Linda (Carriero/Gelernter/Zuck 1994) | Tuples and spaces unified as nested multisets; match = multiset inclusion; `move` | Uniformity, hierarchy |
| `collect` (Butcher/Wood/Atkins 1994), `copy-collect` (Rowstron/Wood, COORDINATION 1996 `[c]`) | Bulk move / bulk copy of all matches into another space, returning a count | York's notes: collect replaces `inp`, copy-collect replaces `rdp` and solves multiple-rd `[c]` |
| PLinda (Jeong/Shasha), FT-Linda (Bakken/Schlichting 1995) | Transactions; replicated "stable" spaces; atomic guarded statements | First serious crash semantics |
| JavaSpaces / Jini (Sun 1998-99) | `write`/`read`/`take` (+`IfExists`); typed entries with null wildcards; **leases** on entries and registrations; **Jini transactions** (2PC; a taken entry is invisible until commit and restored on abort); `notify` | Partial failure as a first-class concern. Apache River, the last home, was retired to the Attic in 2022 `[c]` |
| IBM TSpaces (1998) | Database flavour: indexes, range/query templates, user-defined operators, ACLs, persistence, events | Tuple space as lightweight DB plus messaging |
| GigaSpaces (2000-) | Partitioned, replicated in-memory grid; FIFO; "space-based architecture" | Scale-out, commercial hardening |
| LIME (Picco/Murphy/Roman 1999) | Per-agent interface spaces **transiently shared** (merged on connectivity); location-scoped ops; reactions | Mobility without a central space |
| LighTS (2005) | Small local engine with pluggable matching (range, fuzzy) | Context-aware matching |
| KLAIM (De Nicola/Ferrari/Pugliese 1998) | Explicit **localities** (`out(t)@l`), code mobility, capability types | Makes distribution visible and typeable |
| Law-Governed Linda (Minsky/Leichter), SecOS, SecSpaces (Bologna ~2003), multi-capability Linda (York) | Laws on operations; key-locked fields; separate read vs remove rights; unforgeable capabilities | Open systems with mutually distrusting parties |
| MARS (Cabri/Leonardi/Zambonelli 2000), TuCSoN/ReSpecT (Omicini/Denti/Zambonelli 1999-2001) | **Programmable** spaces ("tuple centres"): reactions to operations run atomically inside the medium | Coordination policy lives in the space, not in agents |
| DepSpace (Bessani et al., EuroSys 2008 `[c]`) | BFT state-machine replication tolerating under 1/3 faulty replicas `[c]`; content-addressable confidentiality `[c]`; policy-enforced augmented space with `cas(template, tuple)` | `cas` makes the space consensus-capable; policies constrain Byzantine clients |

**2016-2026:**
- Buravlev/De Nicola/Mezzina compared maintained implementations (arXiv 1612.02979) `[c]`.
- pSpaces (goSpace/jSpace/dotSpace) offers minimal polyglot libraries.
- "Tuples in Space-Time" (ACSOS workshop 2020) gives tuples and operations spatial/temporal extent `[c]`.
- The Syndicate dataspace model ("Conversational Concurrency", arXiv 2409.04055 `[c]`): assertions are retracted automatically when their asserter dies. This answers the stale-tuple problem directly.
- Industrially, the ideas went into etcd/ZooKeeper (CAS, leases, watches) and queue visibility timeouts rather than "tuple space" products.
- Rust: only small or dormant crates exist, namely `rustupolis` 0.0.2 (2020), `object-space` (nightly), `rustuple` (only `out`) `[c]`. There is no incumbent.
- LLM era: blackboard revivals in 2025 (arXiv 2507.01701, 2510.01285, 2510.14312) `[c]`. A 2026 paper (arXiv 2605.03310) names Linda as a precursor and notes that free-form LLM messages drift in meaning `[c]`.
- The searches found no system using `out`/`in`/`rd` as the LLM-agent primitive `[c]`.

## 4. Contrasts
- **Blackboard (Hearsay-II)**: shared structured workspace with knowledge sources and an explicit *control component* scheduling who acts. Linda is a blackboard without the scheduler or level hierarchy; contention replaces control.
- **Publish/subscribe**: space-decoupled, but classically not time-decoupled (no subscriber means the event is lost) and non-consumptive. It has no mutual exclusion, so it cannot allocate work.
- **Message queue with visibility timeout (SQS-style)**: in effect `in` with a lease, where the message reappears unless acknowledged. It fixes crash-loss but addresses by queue name, not content, and has no `rd`.
- **Actors**: private state, addressed asynchronous mailboxes; coupled in space (you need the address). Supervision trees supply the failure semantics Linda lacks.
- **Kubernetes controllers over etcd**: persistent, versioned desired/observed state; watch plus periodic relist; idempotent reconcile; optimistic concurrency via `resourceVersion`; Lease objects. It is level-triggered `rd` + `notify` + CAS with no destructive take.
- **CRDT / local-first**: replicas merge without coordination; available under partition. They cannot express exclusive consumption (`in` is not monotonic), so they suit shared knowledge, not claims.

## 5. Minimal extensions a 2026 LLM-agent system cannot do without
1. **Leased claim instead of destructive `in`** (take leads to invisible-with-lease; ack, renew or expire-and-reappear): agents crash, stall, hit rate limits and exhaust context routinely.
2. **Atomic multi-operation / `cas`** (take-and-write, insert-if-absent): state transitions such as finding to claimed to patched must not tear or duplicate.
3. **Tuple identity, version and kernel-stamped provenance** (who, when, derived from): needed for optimistic concurrency, audit, deduplication and tracing a bad fix back to its source.
4. **TTL/leases on data tuples**: otherwise stale findings and abandoned plans poison later reasoning.
5. **Ordered, resumable watch plus consistent bulk scan** (notify with a resume token; copy-collect/snapshot): gives level-triggered reconciliation and solves multiple-rd ("all open findings for repo X").
6. **Multiple named/nested spaces**: boundaries per repository, tenant and trust level; flat global namespaces do not survive multi-project use.
7. **Authenticated principals and per-space, per-operation policy enforced in the kernel** (separate read/take/write rights, schema validation): LLM output is untrusted, prompt-injectable input, and collaborators are distinct people.
8. **Defined durability and failure semantics** (linearizable operations on a replicated log, idempotency keys on `out`): "what happens on crash" must be answerable for every primitive.
9. **Blocking operations with timeouts; `inp`/`rdp` only as linearizable reads**: avoids polling and undefined "absent" answers.
10. **Fairness, priority and bounded spaces** (FIFO among waiters, priorities, quotas/backpressure): prevents starvation and runaway agents flooding the space.
11. **Supervised external workers instead of `eval`**: a live tuple becomes a claim plus heartbeat. Workers pulling work with their own credentials is also what lets API-key and personal-subscription capacity coexist.
12. **Typed schemas with indexed and range/prefix matching**: keeps the kernel deterministic and fast. Semantic/embedding matching belongs outside the kernel as an advisory index.

Sources checked: [York Linda primitives](https://cs.york.ac.uk/linda/primi.html) · [Rowstron/Wood 1996](https://unpaywall.org/10.1007%2F3-540-61052-9_56) · [DepSpace](https://navigators.di.fc.ul.pt/software/depspace/) · [Apache River in the Attic](https://attic.apache.org/projects/river.html) · [arXiv 1612.02979](https://arxiv.org/pdf/1612.02979) · [arXiv 2605.03310](https://arxiv.org/pdf/2605.03310) · [arXiv 2507.01701](https://arxiv.org/html/2507.01701v1) · [arXiv 2510.01285](https://arxiv.org/abs/2510.01285v2) · [arXiv 2510.14312](https://arxiv.org/html/2510.14312v1) · [arXiv 2409.04055](https://arxiv.org/pdf/2409.04055) · [rustupolis](https://github.com/micutio/rustupolis) · [rs-object-space](https://github.com/tmt96/rs-object-space)