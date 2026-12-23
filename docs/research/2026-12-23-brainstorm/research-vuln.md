# MAS use case 1: continuous vulnerability discovery and remediation on a tuple space

Checked in this run via web search unless marked "(unverified)". arxiv.org is outside this session's allowed hosts, so the AIxCC SoK paper is cited through press coverage only.

## 1. State of the art (to Dec 2026)

- **The bottleneck has moved from discovery to remediation.** A June 2026 Cloud Security Alliance note says Anthropic's Project Glasswing (Claude Mythos Preview) had disclosed 1,596 vulnerabilities across 281 open-source projects by May 22, with only 97 confirmed patched (~6%). Anthropic's own update counts 530 high/critical disclosed after scanning 1,000+ projects; the two figures are not reconciled.
- **AIxCC finals (Aug 2025):** Atlantis (Team Atlanta) first, Buttercup (Trail of Bits) second, RoboDuck (Theori) third. DARPA reports finalists found 86% of synthetic vulnerabilities, up from 37% at semifinals.
  - Atlantis: an ensemble of separate modules (C, Java, multilang fuzzing, LLM-augmented mutation, patching).
  - Buttercup: orchestrator, seed generator, fuzzer, program model and multi-agent patcher, deployed on Kubernetes; a `redis` directory suggests queue-based coordination (unverified). Reported 28 vulnerabilities, 90% accuracy, $181/point, using non-reasoning models.
  - RoboDuck: "LLM-first", minimal classical fuzzing.
  - All three were coordinated by a conventional orchestrator plus queues; none used a blackboard or tuple space (unverified).
  - The USENIX Security 2026 SoK, per Georgia Tech coverage: reliability mattered as much as capability, and 38–46% of AI patches were semantically incorrect.
- **Patch correctness is the weak point elsewhere too.** A March 2026 arXiv study found over 40% of patches that pass basic tests fail stronger PoC-based testing; a Vul4J study found 24.8% fully correct.
- **Google:** CodeMender had upstreamed 72 fixes at its Oct 2025 launch, all human-reviewed. Big Sleep found a SQLite bug (CVE-2025-6965) before exploitation; I found no 2026 totals.
- **OpenAI:** Aardvark became Codex Security (research preview, March 2026). Self-reported: 92% recall on "golden" repos; 1.2M commits scanned in 30 days yielding 792 critical and 10,561 high findings; false positives down more than 50% (relative, no baseline given).
- **Anthropic:** `/security-review` command and GitHub Action (2025); Claude Code Security (Feb 2026) with 500+ open-source vulnerabilities claimed using Opus 4.6. Checkmarx showed the review command passing vulnerable code.
- **Vendors:** GitHub agentic autofix entered public preview in July 2026, "best-effort". Snyk Agent Fix went agentic in May 2026. Semgrep Assistant does auto-triage. Endor does function-level reachability. I found no independent fix-rate benchmarks.
- **XBOW:** #1 on HackerOne US (June 2025). Its key design is a separate validator, often programmatic, that confirms each finding. An independent arXiv study found AI agents had higher false-positive rates than human participants.
- **Maintainer reaction:** curl ended its bug bounty on Jan 31, 2026 over AI slop, while Stenberg acknowledges 100+ good AI-assisted reports. FFmpeg called Big Sleep reports "CVE slop" and asked for patches or funding. OpenSSF and CNCF published "Securing Open Source in the Age of AI" (May 2026), and CNCF blogged on the shift (Apr 2026).
- **What this means for MAS:** reports without a proof and a verified patch are a liability, not an asset.

## 2. Classical tools per stage

| Stage | Tools |
|---|---|
| Inventory | Syft; CycloneDX / SPDX SBOMs |
| Advisories / SCA | OSV, GHSA, NVD; osv-scanner, Trivy, Grype |
| SAST / secrets | Semgrep, CodeQL (SARIF output); gitleaks / trufflehog (unverified) |
| Dynamic | OSS-Fuzz / libFuzzer harnesses, sanitizers |
| Reachability | govulncheck, CodeQL call graphs, Endor (unverified) |
| Updates | Renovate, Dependabot (do not re-implement version bumps) |
| Closure | OpenVEX; in-toto / SLSA provenance; Sigstore cosign; Scorecard as policy input |

## 3. Tuple vocabulary and roles

Conventions: every tuple carries `(space, label, provenance)`. A stage claims work with destructive `in` plus a lease tuple, which gives an exactly-once claim; lease expiry re-`out`s the work. Large artifacts go to a content-addressed store and tuples hold digests.

| Stage | Consumes → produces | Kind |
|---|---|---|
| Ingest | feeds, SARIF, SBOM diffs → `("signal", source, repo, commit, digest)` | Deterministic |
| Dedup | `signal` → `("finding", fid, fingerprint, repo, class, sev)`; `rdp` on fingerprint first | Deterministic; LLM only for fuzzy merges |
| Triage / reachability | `finding` → `("triage", fid, reachable, verdict, evidence)` | Tools first, LLM for the residue |
| Proof | `triage(reachable)` → `("proof", fid, pov_digest, sandbox_image, reproduced)` | LLM authors, sandbox adjudicates |
| Fix | `proof` → `("patch", pid, fid, diff_digest, base, author_model)` | LLM; Renovate for pure bumps |
| Verify | `patch` → `("verified", pid, build, tests, pov_blocked, fuzz_minutes)` | Deterministic |
| Review | `verified` → `("review", pid, reviewer_model, verdict)`; the template enforces a different provider than `author_model` | LLM |
| Gate | `review(ok)` → `("approval", pid, human, scope)` | Human |
| PR | `approval` → `("pr", pid, repo, number, state)` | Deterministic |
| Follow-up | `("ci-event", pr, …)`, `("comment", pr, …)` → revised `patch` | LLM, bounded retries |
| Propagation | merged `pr` → `("sibling", fid, repo2, match)` via SBOM and code-clone search → new `finding` | Search deterministic, adaptation LLM |
| Closure | → `("vex", fid, product, status, justification)`, signed attestation | Deterministic |

Three properties fall out of the model:
- **Dedup is a tuple-space primitive.** The fingerprint lookup and the atomic `in` claim prevent two agents working the same finding.
- **Not-reachable is a first-class exit.** It emits `vex(not_affected)` instead of a patch.
- **Budget is a tuple.** `("budget", principal, provider, remaining)` lets a subscription-backed worker `in` only work its owner's capacity and policy allow.

## 4. Hazards

- **Prompt injection.** Repo content, advisories, issues and PR comments are attacker-controlled. Documented cases: PromptPwnd (Aikido, Dec 2025), Microsoft's write-up on the Claude Code GitHub Action (June 2026), GitInject (arXiv 2026), and Noma's private-repo leak via a crafted issue (July 2026). Mitigation: a taint label on tuples, and no agent that reads untrusted text also holds write credentials or secrets. Readers emit structured tuples; a separate privileged actor acts on them.
- **Embargo.** Plain Linda `rd` lets everyone see everything. MAS needs partitioned spaces and labels (allowed principals, allowed providers, TLP) enforced by the space, not by agents. A personal-subscription worker sends finding text to that person's provider account, so its use must be opt-in per repo, and proof artifacts must be encrypted at rest.
- **Supply chain.** No auto-merge. Agent identity is distinct from humans; commits are signed with provenance; branch protection and CODEOWNERS apply. Verification runs in an environment the patch author cannot influence.
- **PR spam and trust.** Per-repo rate limits, one PR per finding, mandatory proof plus regression test, private advisory channels for third-party repos, and AI disclosure.
- **Exploit sandboxing.** Ephemeral microVMs or gVisor, no egress, no credentials, resource caps.
- **Credentials.** Short-lived, per-repo GitHub App tokens, minted only for the PR actor after an `approval` tuple.
- **Human gates.** Before any external disclosure, before a PR to a repo the group does not own, and before merge.

## 5. Efficiency metrics

- Time-to-remediate, median and p90, from signal to merged fix and to VEX published; split into queue wait and work time.
- Tokens and cost per merged fix, and per rejected finding (the cost of waste).
- False-positive rate at each gate: triage, proof, review, maintainer.
- Proof rate: findings with a reproduced proof divided by findings triaged.
- Patch survival: merged without human rewrite, and reverted within 30 days.
- Duplicate-work rate: lease collisions, duplicate fingerprints, duplicate PRs.
- Human-review minutes per merged fix, and maintainer rejection rate.
- Propagation yield: sibling fixes per original finding.
- Per-contributor capacity used against capacity contributed, as a fairness measure.

Sources:
- [DARPA AIxCC results](https://darpa.mil/news/2025/aixcc-results)
- [Trail of Bits: Buttercup 2nd place](https://blog.trailofbits.com/2025/08/09/trail-of-bits-buttercup-wins-2nd-place-in-aixcc-challenge/)
- [Buttercup repository](https://github.com/trailofbits/buttercup)
- [AIxCC SoK, arXiv 2602.07666](https://arxiv.org/abs/2602.07666)
- [Georgia Tech on AIxCC lessons](https://www.cc.gatech.edu/news/georgia-tech-researchers-share-ai-cyber-challenge-lessons-usenix-security-2026)
- [Patch validation study, arXiv 2603.06858](https://arxiv.org/abs/2603.06858)
- [DeepMind CodeMender](https://deepmind.google/discover/blog/introducing-codemender-an-ai-agent-for-code-security/)
- [Google Big Sleep update](https://cloud.google.com/blog/products/identity-security/cloud-ciso-perspectives-our-big-sleep-agent-makes-big-leap)
- [OpenAI Codex Security](https://openai.com/index/codex-security-now-in-research-preview)
- [OpenAI Aardvark](https://openai.com/index/introducing-aardvark)
- [Anthropic Claude Code Security](https://www.anthropic.com/news/claude-code-security)
- [Anthropic Glasswing initial update](https://www.anthropic.com/research/glasswing-initial-update)
- [CSA on the Glasswing patching deficit](https://cloudsecurityalliance.org/artifacts/project-glasswing-ai-discovery-outpaces-open-source-patching-capacity)
- [XBOW: how it reached #1](https://xbow.com/blog/top-1-how-xbow-did-it/)
- [GitHub agentic autofix changelog](https://github.blog/changelog/2026-07-10-agentic-autofix-for-code-scanning-alerts-in-public-preview/)
- [The Register: curl ends bug bounty](https://www.theregister.com/2026/01/21/curl_ends_bug_bounty/)
- [The New Stack: FFmpeg to Google](https://thenewstack.io/ffmpeg-to-google-fund-us-or-stop-sending-bugs/)
- [CNCF: AI-driven shift in vulnerability discovery](https://cncf.io/blog/2026/04/16/the-ai-driven-shift-in-vulnerability-discovery-what-maintainers-and-bug-finders-need-to-know/)
- [OpenSSF: Securing Open Source in the Age of AI](https://openssf.org/wp-content/uploads/2026/05/Securing-Open-Source-in-the-Age-of-AI.pdf)
- [Aikido PromptPwnd](https://aikido.dev/blog/promptpwnd-github-actions-ai-agents)
- [Microsoft: Claude Code GitHub Action case](https://microsoft.com/en-us/security/blog/2026/06/05/securing-ci-cd-in-agentic-world-claude-code-github-action-case)
- [GitInject, arXiv 2606.09935](https://arxiv.org/html/2606.09935)
- [The Register: GitHub agent leaks private repos](https://theregister.com/security/2026/07/07/github-ai-agent-leaks-private-repos-when-asked-nicely/5267924)