# MultiAgentSpaces (MAS)

A Linda-derived tuple space, in Rust, that coordinates engineering work distributed
among many people and therefore many repositories. Each person's own AI coding agent
(own subscription or own API key) does the coding in the repos that person owns; the
space organises the work and carries signed evidence that it was verified.

Read before changing anything:

- `docs/OVERVIEW.md` — how MAS works and is meant to be used, for people who are new to it. Keep it short.
- `docs/ARCHITECTURE.md` — the specification the code is built against (kernel
  semantics, trust model, tuple vocabulary, flow, crate layout). It is the contract
  between crates; if code and this file disagree, fix one of them in the same change.
- `docs/NOTES.md` — decision log and reasoning: the author's fixed premises, what was
  rejected and why, open questions. Append to it when a decision is made or reversed.
- `docs/research/` — research briefs, competing design proposals and red-team reviews
  the design came from. Background only; external claims there carry their own
  verification tags.

## Premises fixed by the author (do not design them away)

1. Specification is always the limiting factor. Organise work around a spec of any
   strength; never make spec quality a precondition for starting.
2. Verification lives in runnable tests and a test-driven approach, with signed steps.
   One root of trust per development system; a successful test run is signed by an
   identity chaining to that root and is verifiable offline.
3. Human review capacity is not a gate. A human approval exists only as an optional
   policy of a repository owner.
4. A problem or root cause is atomic in the model. Recognising duplicates is a
   modelling matter; the substrate only provides an explicit merge (supersede) step.
5. Inference is federated. No pooling or proxying of anyone's subscription
   credentials; a subscription worker spawns the owner's own logged-in, unmodified CLI
   on the owner's machine. No credentials ever enter the space.

## Working conventions

- Cargo workspace, members `crates/*`. Each crate declares its own dependencies.
- `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings` and
  `cargo test --workspace` must pass before work is called done.
- No `unsafe`. No panics on untrusted input (`unwrap`/`expect` only in tests or where
  an invariant is proven in a comment).
- Tests must run offline and without an LLM. Anything that talks to a model or an
  external CLI sits behind the `Harness` trait and is tested against a fake.
- Subagents working in parallel: touch only the crate(s) you were assigned, and do not
  run `git commit`, `git push` or `git stash`; the lead session commits.
- Do not put model identifiers of the authoring assistant into code or commit text.
