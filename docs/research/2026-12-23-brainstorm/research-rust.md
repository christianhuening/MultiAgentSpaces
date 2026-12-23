# MAS: Rust ecosystem survey and recommendations (23 Dec 2026)

Versions and dates were read from crates.io in this run. "(unverified)" means from memory. GitHub repo pages were not reachable, so repo activity and "official" status rest on crates.io metadata only.

## 1. Tuple-space / Linda crates: nothing to reuse
| Crate | Latest, last publish | Verdict |
|---|---|---|
| `rustupolis` / `rustupolis_server` | 0.0.2, 2020 / 0.0.10, 2022 | alpha, dormant |
| `object-space` | 0.1.1, 2018 | dead |
| `linux_tuples_client`, `blackboard` | 2016, 2020 | dead |
| `f1r3fly-rspace-plus-plus` | 0.1.1, 2025-09 | tuple space with pattern matching; ~2k downloads |
| `ikigai-intray` | 0.8.1, 2026-12 | "intray as a tuplespace", active but tied to its own framework |

`linda` is an unrelated HTTP server. `tuplespace`, `tuple-space` and `linda-rs` do not exist. Build the core yourself; it is small. Take leases, transactions and notify from the JavaSpaces/TSpaces lineage rather than from these crates (unverified).

## 2. Storage
| Option | Crate | Fit |
|---|---|---|
| SQLite | `rusqlite` 0.44.0, `tokio-rusqlite` 0.11.0 | **Prototype pick.** One writer makes `in` atomic (`UPDATE … RETURNING`), and you get secondary indexes and JSON functions for free (unverified). |
| SQLite + Postgres, one API | `sqlx` 0.9.1 | Alternative if you want shared async queries across both. |
| libSQL / Turso | `libsql` 0.10.0, `turso` 0.8.4 (0.9 pre-release) | Still moving; skip. |
| Pure-Rust KV | `redb` 5.0.1, `fjall` 3.1.13 | Healthy, but you hand-build every index. Second backend at most. |
| sled | stable 0.34.7; 1.0 alpha last published 2024-10 | Avoid. |
| RocksDB | `rocksdb` 0.25.0 | C++ build cost, no gain at this scale. |
| Postgres | `sqlx` / `tokio-postgres` 0.7.19 | **Replicated pick.** `FOR UPDATE SKIP LOCKED` gives `in`; use LISTEN/NOTIFY only as a wake-up hint carrying a revision, then re-query (unverified). |
| NATS JetStream KV | `async-nats` 0.53.0 | Watch and revision CAS, but keyed, not associative, and no multi-key transactions (unverified). Event fan-out, not the store. |
| etcd | `etcd-client` 0.21.1 | Native leases, watch and txn, but small values and prefix-only queries (unverified). Wrong for artefact-bearing tuples. |
| FoundationDB | `foundationdb` 0.12.0 | Strong semantics, heavy to operate (unverified). |
| Raft | `openraft` 0.10.2, `hiqlite` 0.17.0 (Raft-based SQLite) | Only if "single binary, HA, no external DB" becomes a requirement. |

Put a `TupleStore` trait in front, with one conformance suite (`proptest` 1.12.0, `turmoil` 0.7.2) run against every backend.

## 3. Matching and indexing (design recommendation)
- **Tuple shape:** `(space, kind, fields[], payload, rev, lease_owner, lease_expires, attempt)`. `fields` are a short positional list of typed scalars; `payload` is opaque CBOR/JSON (`ciborium` 0.2.2 or `minicbor` 2.3.1).
- **Signature hash:** `hash(kind, arity, per-position type)`. Every template resolves to one signature bucket first.
- **Field-position indexes:** `(space, sig, f0)`, `(space, sig, f1)` and so on for the first three or four positions. Pick the bound field with the fewest candidates, then filter the rest in Rust.
- **Rich predicates:** optional CEL residual over fields and payload, with `cel` 0.16.1 (it supersedes `cel-interpreter`, last published 2025-07). Never make CEL the primary index.
- **Blocking `in`/`rd`:** an in-memory waiter table keyed by signature. Commit first, then wake waiters in FIFO order, and each re-claims through the store. A monotonic `rev` doubles as watch cursor and fencing token.
- **Leases:** `in` sets owner and expiry, and a reaper returns expired tuples with `attempt + 1`. This gives at-least-once delivery, so agent actions must be idempotent.

## 4. Transport
- **MCP:** `rmcp` 3.17.0 (repo `modelcontextprotocol/rust-sdk`). Expose `out`/`in`/`rd`/`inp`/`rdp`/`renew`/`ack` as tools so any MCP-capable harness can join. A blocking `in` needs a server-side timeout plus a poll-token, because tool calls should not hang indefinitely (unverified).
- **gRPC:** `tonic` 0.14.11 (repo now `grpc/grpc-rust`) with `prost` 0.14.6. Server-streaming `Watch` for native workers and the operator.
- **HTTP:** `axum` 0.8.9 with SSE for the UI and health. `connectrpc` 0.10.0 is an alternative.
- **ACP:** `agent-client-protocol` 5.10.0 (owned by the `agentclientprotocol` rust-maintainers team; 3.5M recent downloads). It is the vendor-neutral way to drive coding agents.
- **A2A:** no clearly official Rust SDK. `a2a-lf` 0.4.4 lists `a2aproject/a2a-rs` as its repo, but I could not confirm it. Community crates: `a2a-rs` 0.12.2, `ra2a` 0.10.1, `a2a-protocol-sdk` 0.16.0. Defer A2A.

## 5. LLM clients and CLI drivers
- **Anthropic:** an official Rust SDK now exists as crate `anthropic` 0.5.0 ("public beta", owner `anthropic-crates`). Anthropic's own reference says it has no tool runner and no MCP helpers, so you write the loop. The Agent SDK is documented for Python and TypeScript only. `claude-agent-sdk` 0.1.1 is individually owned and stale, and `anthropic-sdk` 0.1.5 is community and dates from 2024.
- **Multi-provider:** `genai` 0.7.7 (thin), `rig-core` 0.47.2 (framework), `async-openai` 0.43.0.
- **CLI subprocess:** `claude -p --output-format stream-json --verbose` emits NDJSON, including `system/init`, `api_retry` with `usage_limit.resets_at`, and rate-limit events. That is enough to publish per-contributor capacity tuples.
- **Codex and Gemini:** `codex exec --json` and `codex app-server` (JSON-RPC) are documented per search results. Gemini's headless flags are unverified.

**Subscription constraint (Claude Code legal page, read in this run).** This decides the architecture for requirement (b):
- Third parties may not "route requests through Free, Pro, Max, or Ultra plan credentials on behalf of their users", nor "collect, store, or intermediate" claude.ai credentials.
- An end user signing in to the unmodified binary with their own subscription is allowed.
- Plan limits "assume ordinary, individual usage".
- `--bare` does not use subscription login and is slated to become the `-p` default, so pin flags explicitly.

MAS should therefore never hold subscription tokens. Each contributor runs a local `mas-worker` that spawns their own logged-in CLI and pulls tuples. Use API keys for unattended 24/7 agents, and confirm continuous fleet use on subscriptions with the vendor.

## 6. Runtime
- **Async and cancellation:** `tokio` 1.55.0, plus `tokio-util` 0.7.20 `CancellationToken` tied to lease expiry.
- **Telemetry:** `tracing` 0.1.45, `tracing-opentelemetry` 0.34.0, `opentelemetry` / `opentelemetry-otlp` 0.33.1. Carry the trace id inside the tuple.
- **Sandboxing:** containers via `bollard` 0.22.0 for the prototype; Kubernetes Jobs with a gVisor RuntimeClass later (unverified). Lighter Linux options are `landlock` 0.4.8, `hakoniwa` 1.8.1 and `nono` 0.84.0 (Landlock + Seatbelt). MicroVM options are `microsandbox` 0.8.7 and `libkrun` 2.0.0. `firecracker-rs-sdk` 0.1.0 is immature.
- **Kubernetes:** `kube` 5.3.0 with `kube-runtime`, and `k8s-openapi` 0.29.0.

## 7. Recommended prototype stack
| Concern | Choice | Reason |
|---|---|---|
| Core | own `mas-core` | no viable crate |
| Store | `rusqlite`, single writer thread | atomic `in`, zero ops |
| HA later | Postgres via `sqlx` | SKIP LOCKED, standard K8s operators |
| Filter | signature + position indexes, `cel` residual | cheap and predictable |
| Agent API | `rmcp` | every harness speaks MCP |
| Native API | `tonic` streaming | typed watch |
| API-key LLM | `genai`, or `anthropic` if Claude-only | thin, multi-provider |
| Subscription | `mas-worker` + CLI stream-json, ACP next | credentials stay with their owner |
| Sandbox | `bollard` containers | simplest isolation |
| Telemetry | `tracing` + OTLP | CNCF-native |
| Tests | `proptest`, `turmoil` | Linda invariants, partitions |

```
mas/
  crates/
    mas-core/          # Tuple, Template, matcher, lease types, TupleStore trait
    mas-store-sqlite/
    mas-store-pg/      # later
    mas-store-tests/   # conformance suite
    mas-server/        # tonic + axum + rmcp front ends, waiter registry, reaper
    mas-proto/         # .proto + generated code
    mas-client/        # Rust client
    mas-llm/           # Provider trait: api (genai/anthropic), cli (subprocess), acp
    mas-worker/        # runs on a contributor's machine; capacity tuples
    mas-sandbox/       # bollard, later K8s Job
    mas-agents-vuln/   # discover / triage / fix / verify roles
    mas-operator/      # kube-rs, later
    mas-cli/
```

Sources: [crates.io API](https://crates.io/api/v1/crates/rmcp) · [Claude Code headless docs](https://code.claude.com/docs/en/headless.md) · [Claude Code legal and compliance](https://code.claude.com/docs/en/legal-and-compliance.md) · [rustupolis](https://github.com/micutio/rustupolis) · [ACP Rust library](https://agentclientprotocol.com/libraries/rust) · [Codex non-interactive mode](https://developers.openai.com/codex/noninteractive) · [The Register on third-party harnesses](https://www.theregister.com/2026/02/20/anthropic_clarifies_ban_third_party_claude_access)