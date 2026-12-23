**Provenance:** based on ~20 web searches in this run. I read search summaries, not the primary pages, so figures are as reported there. Items marked "(unverified)" are from memory.

## 1. Explicit Linda / blackboard / stigmergy work on LLM agents

- **Blackboard papers.** bMAS/LbMAS (arXiv 2507.01701) uses a shared board in place of per-agent memory and reports competitive, token-economical results on reasoning benchmarks. Salemi et al. (arXiv 2510.01285) post requests to a board and let agents volunteer, so no controller needs to know agent expertise; they report 13–57% relative gains in end-to-end success.
- **Stigmergy.** "Pressure Fields and Temporal Decay" (arXiv 2601.08129) has agents make locally greedy edits to a shared artifact, with no coordinator or messages. Its claims are self-reported.
- **Shared-state coding.**
  - CodeCRDT (arXiv 2510.18893) gets 100% textual convergence but an estimated 5–10% semantic conflicts, and explicitly contrasts itself with Linda's atomic/locking model.
  - AgentRoom (arXiv 2608.23740) reports 0% semantic conflicts using advisory file-level claims.
  - grite (arXiv 2606.19616) keeps task records in git refs with an append-only log and CRDT merge, and names a "race-to-close" failure.
- **Linda cited as theory.** "Coordination as an Architectural Layer" (arXiv 2605.03310) cites generative communication, and notes that LLM nondeterminism and free-text payloads break classical coordination-calculus assumptions.
- **Practitioner.** Fowler's "An Accidental Blackboard" describes agents spontaneously coordinating through in-progress marks in plan files. It names blackboard and tuple space, and announces Talwrn as an intentional tool.
- **Gap.** One targeted search found no Rust or Python tuple-space runtime for LLM agents, only pre-LLM Java/Kotlin systems (TuCSoN, TuSoW, JavaSpaces). That is suggestive, not proof of absence.

## 2. Mainstream coordination mechanisms

| System | Mechanism |
|---|---|
| LangGraph | Typed shared state with reducers and checkpoints, but control flow is a predefined graph (unverified) |
| AutoGen / Microsoft Agent Framework | Conversation and group chat; AutoGen in maintenance since Oct 2025, MAF 1.0 in April 2026 |
| CrewAI | Roles and tasks, sequential or hierarchical (unverified) |
| OpenAI Agents SDK | Handoffs and guardrails; control transfer, no shared space |
| Google ADK | Session state plus A2A (unverified) |
| MetaGPT | SOP roles over a publish/subscribe message pool; the closest mainstream blackboard (unverified) |
| Claude Code subagents | Hub-and-spoke, fresh context, result returned to parent |
| Claude Code agent teams (experimental) | Shared task list with lock-based claiming plus per-agent mailboxes |
| Anthropic C-compiler experiment | 16 agents, no orchestrator; claims via lock files in `current_tasks/`, git as arbiter. Locks stopped duplicate claims but not convergent work on the same underlying bug |
| Gas Town + Beads | "Mayor" hierarchy over a git-backed issue graph; 1.0 in April 2026; 20–30 agents sustained; heavy cost and operational roughness reported |
| Cursor | Flat self-coordination via a shared file and locks failed (bottlenecks, brittleness, risk aversion). Moved to planners, isolated workers and judges, with periodic fresh starts; planners still hit split-brain duplication |
| Devin | Manager plus "managed Devins" in isolated VMs (map-reduce-manage) |
| Worktree-per-agent, kanban/markdown boards | Widespread folk patterns: isolation plus a claim file (unverified) |

## 3. Protocols and where a tuple space sits

- **MCP** (agent to tools; under the Agentic AI Foundation since Dec 2025; Tasks is now an extension). This is the natural binding: expose `out/in/rd` as MCP tools so any harness, including subscription CLIs, can join without an SDK.
- **A2A** (agent to agent, addressed, task-oriented; Linux Foundation; v1.0 in 2026; IBM's ACP merged in). It is the opposite of generative communication, so use it only as a federation gateway at the edge.
- **ACP, Agent Client Protocol** (Zed/JetBrains; JSON-RPC over stdio between editor and agent). It is the harness-driving layer: a MAS worker could drive Claude Code, Codex or Gemini CLI uniformly through it.
- **AGNTCY SLIM** (MLS-encrypted group pub/sub over gRPC; IETF drafts). A possible transport or security layer beneath a distributed space, not a competitor.
- **NANDA** (index plus AgentFacts for discovery and identity). Irrelevant until cross-organisation federation.

None of these define shared coordination state; a tuple space fills that layer.

## 4. Published failure lessons

- **MAST** (arXiv 2503.13657): 14 failure modes in three groups: specification, inter-agent misalignment, verification. Most failures stem from system design, not model limits.
- **Anthropic research system:** about 15x the tokens of chat. It works because subtasks are self-contained and read-heavy; they state that shared-context or dependency-heavy domains fit poorly.
- **Cognition:** "Don't Build Multi-Agents" (2025) argued dispersed decisions and unshared context make systems fragile. The April 2026 follow-up says what works is many agents contributing intelligence while writes stay single-threaded; parallel-writer swarms remain unproven.
- **Google, "Science of Scaling Agent Systems"** (arXiv 2512.08296): independent agents amplify errors up to 17.2x versus 4.4x with a central validator. Returns go negative once the single-agent baseline passes about 45%, and tool-heavy tasks suffer most from overhead.
- **"Specification Gap"** (arXiv 2603.24284): two-agent integration accuracy falls from 58% to 25% as spec detail is removed.

## 5. Conclusions

**Genuinely differentiated**
- No LLM-agent runtime found here is built on named Linda semantics. Existing blackboards are append-only logs or documents without destructive, atomic, pattern-matched `in`.
- Atomic `in` is the claim primitive that others reinvent ad hoc with lock files, JSON task files and git races.
- Pull-based, identity- and time-decoupled consumption fits heterogeneous capacity. A subscription seat or an API worker takes a tuple only when it has quota, with no central scheduler needing to know who exists. None of the surveyed systems addresses pooling several people's subscriptions.
- Blocking `rd`/`in` gives reactive, standing responsibilities without polling prompts.

**Already well covered**
- Shared task lists with claiming (agent teams, Beads, grite), and worktree or VM isolation.
- Planner/worker/judge hierarchies (Cursor, Devin, Gas Town).
- Tool, agent and editor protocols (MCP, A2A, ACP).
- Blackboards for reasoning benchmarks, and durable graph state (LangGraph).

Novelty is therefore in substrate discipline and the capacity model, not in "shared state for agents".

**Five hardest lessons**
1. **Flat, self-organising swarms degrade.** Cursor and Google both found this. The space needs role structure and a validation choke-point (judge or merge-gate tuples), not pure emergence.
2. **Atomic claims do not prevent semantic duplication or conflict.** Evidence: the C-compiler convergent work, Cursor's split-brain, CodeCRDT's 5–10%. Add dedup keys (for example CVE × repo × path), coarse advisory claims, and single-threaded writes per repo or PR.
3. **Context does not travel in tuples by default.** Tuples must be self-contained briefs with objective, evidence, constraints and output schema; thin specs wreck integration (58% to 25%).
4. **Verification is its own failure class.** Completion must be an independently verified tuple (tests, rescan), never a worker's self-report, or "race-to-close" appears.
5. **Cost and liveness are architectural.** With roughly 15x token burn, crashed claimants and drift, classic Linda is insufficient. It needs leases/TTLs on `in`, per-contributor budgets and quota accounting, provenance on every tuple, and periodic fresh-context resets.