# MAS: API-key vs subscription LLM consumption (Dec 2026)

Evidence tags: **[F]** primary page fetched this run; **[S]** search summary only, page not opened; **(unverified)** from memory. `developers.openai.com` was unreachable from this session, so every OpenAI claim is [S] at best.

## 1. API-key mode: what the space must know
- **Cost per task.** Adapters emit a `usage` tuple per task (model, input/output/cache-read/cache-write tokens, $). Claude cache writes cost about 1.25x input and Batch is 50% off, async, with unordered results (Claude API reference bundled with this session, cached 2026-12-10).
- **Cache affinity.** Caches are prefix-matched and model-scoped, with a short TTL (5 min default, unverified). Task tuples should carry a `context_key` (repo + system prompt + tool list) so follow-ups go to a worker that holds it warm.
- **Backpressure.** A 429 carries `retry-after` and `anthropic-ratelimit-{requests,tokens,input-tokens,output-tokens}-{limit,remaining,reset}` headers. The adapter publishes `("backpressure", pool, model, until)` and claimers stop taking work instead of retry-storming.
- **Batch** suits scan sweeps and re-triage, not fix loops.
- **Gateways (API mode only)** [S]:
  - LiteLLM: virtual keys, spend tracking, fallbacks; two 2026 CVEs reportedly on CISA KEV.
  - agentgateway (kgateway's Rust data plane): virtual keys, per-key token budgets, token and dollar attribution.
  - Envoy AI Gateway: token-aware rate limiting, provider fallback.
  - OpenRouter: one hosted key for many providers (unverified).
  - None showed prompt-cache-aware routing, so MAS must do affinity itself.

## 2. Subscription harnesses

| Harness | Headless and output | Limits | Terms and 2026 changes |
|---|---|---|---|
| **Claude Code** (Pro/Max/Ultra/Team) | `claude -p`, `--output-format json\|stream-json`; `system/api_retry` events expose `usage_limit.resets_at` and `rate_limit_type` (e.g. `seven_day`); `claude setup-token` gives a one-year token "for CI pipelines and scripts" [F] | Rolling 5h plus rolling 7d, shared across Claude apps [S] | See below |
| **Codex CLI** (ChatGPT plans) | `codex exec --json` [S] | Plus: 5h window (restored Aug 25) plus weekly; Pro 5x/20x: weekly only [S] | Docs recommend an API key for programmatic use; ChatGPT auth in CI only on trusted private runners, one `auth.json` per machine or serialized job stream [S]. Sept 2026: "Sign in with ChatGPT" for participating third-party tools (one news report [S]). Credential-sharing ban (unverified) |
| **Gemini CLI / Antigravity CLI** | `gemini -p`, `--output-format json\|stream-json` [F]; `agy -p` [S] | Not published in what I read | Free and AI Pro/Ultra logins moved to Antigravity CLI on Jun 18; Gemini CLI now targets Code Assist Standard/Enterprise, API key, Vertex [F]. Google staff: `agy -p` is for "a user's own direct scripting and CI"; wrapping it in a third-party app with a consumer login is not allowed, use `GEMINI_API_KEY`. Feb 2026 ban wave, partly lifted Mar 12 [S, forum replies, not formal terms] |
| **Copilot CLI / coding agent** | `copilot -p`, `--max-ai-credits` per-run cap [S] | Token-based "AI Credits" since Jun 1; session and weekly limits on Pro/Pro+ since Apr 20; coding agent also uses Actions minutes [S] | No automation clause found |
| **Cursor CLI** (renamed Grok Build Nov 30 [S]) | `agent -p --output-format stream-json`; `CURSOR_API_KEY`; enterprise service accounts; admins can disable headless [S] | Monthly dollar budget, no published RPM [S] | Account sharing against ToS; may not offer third parties Cursor-powered usage under your account (forum/staff [S]) |
| **opencode / Goose / Aider** | opencode headless run (unverified); `goose run`, whose ACP providers drive the vendor's own CLI and login [S]; `aider --message --yes` [S] | Whatever sits underneath | Claude plan login in opencode is blocked and unsanctioned [S]. All three are safest in API mode |

**Anthropic, verbatim [F]:**
- OAuth is "intended exclusively for purchasers" of plans and "ordinary use of Claude Code and other native Anthropic applications".
- Plan limits "assume ordinary, individual usage of Claude Code and the Agent SDK".
- Developers building products, including on the Agent SDK, "should use API key authentication".
- Third parties may not "route requests through Free, Pro, Max, or Ultra plan credentials on behalf of their users" or "collect, store, or intermediate" credentials.
- Platforms hosting Claude Code must run the unmodified binary, each end user authenticating with their own credentials, and "may not pay for, resell, or intermediate Claude usage".
- Consumer Terms: no sharing login or credentials, no making the account "available to anyone else", no resale, and automation only via API key "or where we otherwise explicitly permit it".

**Anthropic 2026 timeline:**
- Jan 9: server-side block of third-party OAuth clients [S].
- Feb 19: docs clarification [S].
- Apr 4: third-party harnesses lose plan coverage [S].
- May 13: a separate "Agent SDK credit" announced for Jun 15 [S].
- Jun 15: that change paused; `claude -p`, Agent SDK and third-party-app usage still draw from plan limits [F].
- Oct 7: Max/Ultra/Team get monthly API credits usable with a linked Console key [F]; $100 for Max 5x and $200 for Max 20x [S].

## 3. The line
**Acceptable.** Each person runs a worker on their own machine or environment, signs in themselves through the vendor's flow, and the vendor's unmodified harness does the inference. MAS only spawns that binary locally and exchanges work and result tuples. Tokens never enter the space.

**Clearly unacceptable.**
- Pooled or proxied OAuth tokens.
- A central server calling providers with other people's subscription credentials.
- A `setup-token` token deployed to infrastructure another collaborator operates.
- Lifting tokens into other clients.
- Paying or crediting people for subscription capacity (resale).
- One account used by several humans.

**Ambiguous.**
1. *"Ordinary, individual usage" vs a 24/7 worker.* Headless is documented, but a continuous fleet is not obviously ordinary.
2. *"Make your Account available to anyone else".* A worker executing collaborator-authored tasks is defensible when the owner is a real participant choosing tasks; it is weak as capacity donation.
3. *MAS as a third-party tool.* Anthropic currently counts third-party-app usage against plan limits, after several reversals this year. Google staff disallow wrapping `agy -p` on consumer logins, so treat Gemini as API-key only.
4. *Embedding the Agent SDK with plan login.* Docs point products to API keys, so spawn the CLI instead.

Recommendation: make API mode the default and subscription mode a per-person opt-in at the owner's risk, and get written provider confirmation before relying on it.

## 4. Design consequences
- **Harness adapter trait:** `capabilities()`, `quota()`, `run(task) -> event stream`, `checkpoint()`, `cancel()`. It normalizes NDJSON events into `progress`, `usage`, `limit_hit{resets_at, kind}`, `refused`, `done`.
- **Pin the billing path.** In `-p` mode a present `ANTHROPIC_API_KEY` is always used, and `--bare` (slated to become the `-p` default) ignores plan login [F]. Record the path actually used in every `usage` tuple and never fall back silently.
- **Capacity tuples:** `("capacity", worker, owner, mode, harness, model_tier, tools[], window_kind, resets_at, headroom_bucket, ttl)`. Plan quotas are opaque, so advertise coarse buckets and reset times.
- **Pull-only claiming.** Workers `in` tasks matching owner policy (repo allowlist, duty cycle, data class, share of window). Nothing is pushed onto someone's subscription.
- **Limit mid-task.** Use lease tuples with heartbeats. On `limit_hit`, write a checkpoint tuple (branch ref, findings, remaining plan) and `out` the task again with `resume_from`; any eligible worker continues.
- **Accounting.** Keep an append-only ledger of tasks, tokens and API-equivalent dollars per owner (client-side estimates), for transparency and fair-share scheduling only, never settlement.
- **Privacy.** Whoever claims a task sends that code to their provider under their own terms, often consumer ones. Tasks need `data_class` and `allowed_providers`; embargoed vulnerability details should go only to commercial-terms API workers; no secrets in tuples.
- **Cross-checking.** Template constraints such as `verifier.provider != finder.provider` and a separate fix reviewer. Safety refusals on exploit-adjacent prompts are a routable outcome, not a failure.

## 5. Comparison

| | API mode | Subscription mode |
|---|---|---|
| Control | Central or gateway: keys, budgets, routing | Each owner; coordinator can only offer work |
| Cost predictability | Metered and attributable, but unbounded without budgets | Flat fee, opaque quota, vendor-changeable |
| Throughput | Rate-limit tiers, parallel, batch | Bursty 5h/weekly windows, low concurrency |
| Automation risk | Low; the intended path | Medium to high; terms volatile |
| Operations | Kubernetes workers plus gateway | Daemon on personal machines, intermittent |

Sources: [Claude Code legal](https://code.claude.com/docs/en/legal-and-compliance.md) · [headless](https://code.claude.com/docs/en/headless.md) · [authentication](https://code.claude.com/docs/en/authentication.md) · [Consumer Terms](https://www.anthropic.com/legal/consumer-terms) · [Agent SDK with plan](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan) · [Register, Feb 2026](https://www.theregister.com/2026/02/20/anthropic_clarifies_ban_third_party_claude_access) · [Gemini CLI README](https://github.com/google-gemini/gemini-cli/blob/main/README.md) · [InfoWorld on Antigravity](https://infoworld.com/article/4255695/google-limits-antigravity-bans-to-the-coding-tool-spells-out-banned-agent-setups.html) · [Codex CI auth](https://developers.openai.com/codex/auth/ci-cd-auth) · [Copilot billing](https://github.blog/changelog/2026-06-01-updates-to-github-copilot-billing-and-plans/) · [Cursor headless](https://cursor.com/docs/cli/headless) · [Goose ACP providers](https://goose-docs.ai/docs/guides/acp-providers) · [agentgateway virtual keys](https://agentgateway.dev/docs/kubernetes/main/llm/virtual-keys/) · [Envoy AI Gateway](https://aigateway.envoyproxy.io/docs/capabilities/)