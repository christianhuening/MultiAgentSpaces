# Notes for future agents: reasoning and decision log

This file records why MultiAgentSpaces looks the way it does. `docs/ARCHITECTURE.md`
says what is built; this says what was considered, what the author decided, and what
is still open. Append; do not rewrite history. Dates are UTC.

## How the design came about (2026-12-23)

Three rounds, all preserved under `docs/research/`:

1. **Brainstorm** (`2026-12-23-brainstorm/`): five research briefs (Linda lineage, prior
   art in LLM agent coordination, Rust ecosystem, API vs subscription consumption, the
   vulnerability use case), three independent architecture proposals (Linda-purist
   kernel, cloud-native control plane, federation of principals) and a red-team verdict.
2. **Author's reframing**: vulnerabilities are only one use case. The target is any
   engineering work distributed among many people and therefore many repositories,
   each person using their own agent.
3. **Scenario design** (`2026-12-23-contract-change/`): three more briefs (signed
   evidence, contract evolution, TDD integrity with LLM agents), one design, four
   red-team reviews (trust, test gaming, liveness, premise realism) and a revision.

Verification level of the research: provider terms and a few specifications were read
from primary pages in those runs; most 2026 industry figures and tool statuses come
from search summaries and are tagged as such inside the briefs. Re-check before
relying on any of them.

## The author's fixed premises

Stated by the author in conversation; treat as requirements, not hypotheses.

1. **Specification is always the limiting factor.** It cannot be healed, only organised
   around. So spec strength is a visible attribute of work, never a precondition.
2. **Verification is runnable tests, test-first, with signed steps.** One central root
   of trust per development system; a successful test-suite execution is signed by an
   identity chaining to that root.
3. **Human review capacity is not accepted as a gate.** "It defies the purpose of using
   AI." Human approval may exist only as an optional owner policy.
4. **Problems are atomic.** If one root cause shows up as two similar problems, that is
   a modelling/understanding issue, not a work-organisation issue.
5. **People use their individual agents.** Both API-key and personal-subscription
   consumption must be supported, the latter by several people who agree to collaborate.

## What the tuple space is for (and the honest limits)

What it buys that queues, issue graphs or a workflow engine do not:

- **Consumer-side associative pull.** A worker states what it can take now; producers
  name no queue and no worker. This is the only model that fits "work may only be
  offered to someone's subscription, never pushed".
- **One atomic guard across mixed state** (`step`): take a task and a lock and require
  the absence of an open problem, or nothing.
- **Dataflow blocking instead of a scheduler.** The removal of an old API is one step
  that simply becomes satisfiable when the last consumer is proven.
- **One ordered, inspectable log across owners.**

Honest limits recorded by the red team:

- What survives the necessary extensions is "leased claim + atomic step + watch with
  associative matching". It is Linda-derived, not Linda.
- Much of the surrounding machinery re-implements existing tools (Pact broker
  `can-i-deploy`, dependency bots, merge queues, CI attestations). Long term MAS should
  feed those, not replace them.
- **Kill criterion** (from the first verdict): if every template in real use is just
  `kind = X and state = Y`, the system is a queue and should move to Postgres.
- Published experience (Cursor, Google, Cognition, as summarised in the briefs) says
  flat self-organising swarms degrade. Hence: many may contribute, writes are
  single-threaded per realm, and deterministic rules decide what work exists.

## Decisions

| # | Decision | Chosen | Why | Reversible? |
|---|---|---|---|---|
| D1 | Destructive `in` | Replaced by leased `claim` with fencing | A crashed agent must not lose the tuple | No (core) |
| D2 | `inp`/`rdp`, `eval` | Dropped | Absence is only well defined inside an atomic step; the kernel must not spawn LLM work | No |
| D3 | Tuple shape | `kind` + named typed fields + opaque payload, open matching | Positional tuples break silently when arity changes; LLM-authored tuples need names | Yes, but touches everything |
| D4 | Expression language in templates | None (no CEL) | Keeps matching indexable and the semantics small | Yes |
| D5 | Storage | SQLite, single writer, log as source of truth | Zero ops; linearizable by construction; replay-testable | Yes: store sits behind the engine; Postgres later |
| D6 | Transport | HTTP/JSON with long-polling | Smallest thing that works behind NAT and is debuggable with curl | Yes: gRPC/MCP front ends can be added over the same `Space` trait |
| D7 | Trust split | Inference federated and untrusted; verification central and trusted | Premise 2 and 5 together; a laptop cannot attest its own test run because the key sits beside the untrusted code | No (core) |
| D8 | Evidence format | DSSE + in-toto Statement v1, Ed25519 key files | Same bytes can later be signed by Sigstore/SPIFFE identities | Keys: yes. Format: keep |
| D9 | Merge | Deterministic admission by a per-realm merge actor, two-phase (intent, record) | Premise 3; also lets an absent owner's repo progress on someone else's patch without sharing credentials | No (core) |
| D10 | Consumer oracle | The consumer's pre-existing tests, taken from the base commit by the runner, run against the real provider fixture | Stops a patch author from writing its own oracle; makes "test-first" a checkable fact (red on base, green on candidate, tests untouched) | Policy-level |
| D11 | Hub trust | Ordering and availability only; evidence verified offline against a pinned root | Softens the "who operates the hub" question | Partly: `absent()` guards still trust the hub not to withhold |
| D12 | Subscription mode | Worker spawns the owner's own logged-in, unmodified CLI; never touches credentials; billing path pinned and recorded | Provider terms (see brainstorm `research-consumption.md`) | Must stay |
| D13 | Kubernetes | Not required; standalone binary | Prototype reach. Later: operator + Postgres; tuples do not belong in etcd (size, churn, query model) | Yes |
| D14 | Problem identity | `problem` tuples with a canonical dedup key; explicit `supersede` | Premise 4 plus "understanding arrives late" | Yes |
| D15 | Transport and roles of the crates | Everything above the kernel is written against the `Space` trait | The same runner, rules, merge actor and worker run in-process and over HTTP | Keep |
| D16 | Removal of the old behaviour | Needs a pinned kit that asserts the old field is gone, besides the consumers' runs | Consumer runs cannot tell a removal from a no-op; found by review | Keep |
| D17 | Stacked breaking changes | Serialised per contract | Fanning out the second change replaced the proven obligations the first removal is checked against | Yes: needs obligations keyed by target |
| D18 | Merge-actor tuples | No dedup keys; readers select by signature | A stale verdict absorbed by dedup let a branch advance without a valid verdict; found by review | Yes, once permissions are per realm |
| D19 | Seat-mode CLI | Project-level settings of the target repository are ignored (`--setting-sources user`) | With the real CLI a repository's settings redirected the run to another gateway and token and ran its hooks | Opt-in per worker |
| D20 | `run_command` of the API harness | Off by default | Without a sandbox it can read the worker's environment and files outside the workspace | Opt-in with a wrapper |
| D21 | Failed agent runs | The kernel counts them (`fail`), the worker does not | A count kept in a worker's memory is reset by a restart, so tokens could be burned without bound; found by review | Keep |
| D22 | Provider outage | Not a failed attempt (`Unavailable` → `release`) | An expired login dead-lettered tasks although no model had run; found by review | Keep |
| D23 | A policy the merge actor cannot follow | The realm stops and names the policy | Falling back to the older version revived laxer rules; found by review | Keep |
| D24 | Who may speak for a realm | `realm` and `change` count only from an owner of that realm; one shared check for flow, merge actor and runner | Permissions are per role, so any owner could steer or block somebody else's contract; found by review | Until permissions are per realm |
| D25 | Waivers | Settle nothing in v0.1 | An unsigned waiver let any merge actor open another realm's gate; found by review | Add a signed `waiver` statement when question 3 below is decided |
| D26 | Consumers of a removal | The dependencies in force by the space's history, tried at the consumers' current main | Whoever may take a tuple could hide a consumer; and the commit where a consumer once adapted says nothing about its main today; found by review | Keep |
| D27 | Which rejections use up a round | Only failures of the patch itself; stale bases, interrupted runs, strangers' patches and tests that fail without the patch do not | Correct work was exhausted by circumstances; found by review | Keep |
| D28 | Participant | One 0600 profile (token, key path, pinned root key) per principal | One file to hand to a person; nothing else is needed to take part | Yes |
| D29 | Group setup | Declarative manifest, `init` / `apply` / `reissue` | Idempotent; each owner can apply only their own part; root key stays offline | Yes |
| D30 | Offline check | Evaluates the policies again instead of believing verdicts, and lists what it does not prove | A verdict is a claim of the merge actor | Keep |
| D31 | Stopped worker | Releases its task; a killed one costs an attempt | A clean stop is no failure | Keep |
| D32 | Change without a removal kit | `mas propose` refuses it unless told otherwise | Such a change can neither be finished nor amended | Keep |
| D33 | Audience | Everything signed that decides something names its space; `Verifier` is bound to one space and is the only place that checks it | Statements and trust policies could be replayed between spaces with the same root key; found by review | Keep |
| D34 | Decision not carried out | Judged again; the merge intent alone is no licence to push | Keys, consumers and questions may have changed since; found by review | Keep |
| D35 | Repeated answers | The first complete one stands; only an owner concerned can dismiss it | Otherwise a flaky test passes in the end, and anybody could dismiss a failure | Keep |
| D36 | Revoked owner key | A dependency outlives it if declared before the revocation was published; a withdrawal counts only if made before `distrust_from_rev` | A consumer does not vanish with a key, and a thief must not free a removal. In doubt the removal waits; found by review | Keep |
| D37 | Work recorded with a revoked merge key | Done again unless a merge intent is left to be decided | A record without an intent may be forged; waiting for ever told nobody | Keep |
| D38 | Who can silence a problem | Only the role that raises it | Any participant could take a key beforehand | Keep |
| D39 | Several contracts of one provider | One at a time per consumer | A correct adaptation to one was turned down because another was not adapted yet | Keep |
| D40 | Consumer with nothing to adapt | One agent run, then a problem | Control and green cannot prove it, and it cost ten runs | Until question 7 is decided |
| D41 | Breaking change without consumers | Problem instead of a removal; it holds up its own contract only | The removal could never be proven | Until question 8 is decided |
| D42 | Unsigned tuples after a key was replaced | A key vouches only from the revision its trust policy was published | The next key has the same name and brought a thief's tuples back into force; found by review | Keep |
| D43 | Merge recorded again | Judged by consumers and commits of the time it was decided; otherwise a problem | Consumers move on, and a finished removal could never be recorded again; found by review | Keep |
| D44 | Stolen merge intent | History decides; only the realm's merge actor calls a merge off | Any merge actor may take any intent; found by review | Until permissions are per realm |
| D45 | Worker that is not admitted | Claims nothing and says why | It paid for 63 runs whose patches were all turned down; found by review | Keep |
| D46 | Revoking by key id | Acts on that key only and can lower its revision | It revoked the current key instead; found by review | Keep |
| D47 | Second framework | `go test`, asked for by the author, whose repositories are mostly in Go | A framework is an adapter plus the answer to "which files are tests"; signatures, merging and removal did not change | Keep |
| D48 | Tests in Go | Recognised by name (`*_test.go`, `testdata`), not by directory | That is where Go has them; helpers in ordinary files are code, and a patch may change them unless the policy forbids it | Per realm, by `forbid_paths` |
| D49 | A compile failure | Counts as failed tests; that everything compiles is a declared test of its own | It is how a Go consumer notices a removed field. What was broken before proves nothing, see D61 | Keep |
| D50 | Leaving out the old in Go | Build tag `mas_old_path_off` beside `MAS_OLD_PATH`; since the review only for the provider's files, see D59 | A struct field can only vanish at compile time | Convention; could be a setting |
| D51 | Provider in a Go consumer's tests | Replaced in a copy of `go.mod` | A workspace or a changed `go.mod` in the checkout would be part of what is judged | Keep |
| D52 | The consumer's own `go.mod` | Must build alone after the patch if it did before; reported in addition, never declared, see D60 | With only the replaced provider, a consumer could merge what does not build in its own branch | Keep |
| D53 | Results from `go test -json` | Accepted although a hostile test can write such events | The same holds for Python, where a test can change the framework; only a sandbox helps against intent | With the sandbox |
| D54 | A build that failed, the reason in doubt | Counts as trouble of the machine: no result | A red control for a reason of the machine would be a false proof. Some real failures are asked for three times | Keep |
| D55 | No Go on a worker's machine | The task is released, not failed | The task is not at fault; the same person on another machine can take it | Keep |
| D56 | What Go leaves in a workspace | Removed only if new and recognised by content | A `go.work` that leads out of the repository breaks everybody's build while the tests, which ignore it, pass | Keep |
| D57 | Trying kits and `doctor` | Use the runner's own code (`mas_runner::Trial`) | A second copy of the protocol could disagree about which tests there are | Keep |
| D58 | Kits in Go that do not compile yet | New shape: counts as failing. Removal: warning. Old shape: refused | A typed kit cannot name a field that is not there; the merge actor has no control run for removal kits | Keep |
| D59 | The tag for the old behaviour | Applied to the provider's files only, by an overlay; the consumer's are compiled as in everybody's build | A consumer could hide its old code behind the same tag and count as adapted; found by review | Keep |
| D60 | Whether a consumer builds with its own `go.mod` | Not in the kit; `green` and `regression` report it beside the declared tests | It depends on the network, so control and green had different kits on different machines, and a patch never got its evidence; found by review | Keep |
| D61 | A consumer that was broken before the change | The control is signed as failed with `mas-runner:broken-without-change`, and its owner gets a problem | Giving the request back repeated it for ever, and nobody was told; found by review | Keep |
| D62 | Consumers' tests that name what is to go | A problem for the owner after the first patch, no round | Usual in typed Go; no agent may change tests, so all rounds were wasted; found by review | See question 11 |
| D63 | What a consumer takes from the provider | A declared test of its own | A removal that renamed the module was "verified" against the old published version; found by review | Keep |
| D64 | End-to-end tests and build tags | Settings of the realm, not of a machine | Everybody has to run the same tests; `GOFLAGS` and `GOTOOLCHAIN` in a profile are refused | Keep |
| D65 | What the agent's tests get | The runner's environment, not the person's; `KUBECONFIG=/dev/null` for the agent | End-to-end tests without a build tag created objects in the person's cluster; found by review with a fake API server | Python tests as well; a sandbox |
| D66 | Kits in Go | A kit that could never pass is refused when it is published, and what publishing prints says why tests fail | A change pins its kits, and a wrong one cannot be exchanged | See question 13 |
| D67 | Runs about different lists of tests | The newest kit manifest counts, older answers are asked for again | A setting such as `skip_packages` changed during a change made every later patch fail for want of a matching control; found by review. Putting the manifest into the request would have made old requests and evidence useless | Keep |
| D68 | A module the runner cannot get | Request given back with module, version and class. Signed as a failure only if the version does not exist for 30 minutes | Lack of access burnt rounds of right patches; but a version that somebody made up has to fail one day. Proxies remember a 404, and answer it for what they may not show | Patience per realm |
| D69 | Runs that no runner can do | A problem that the merge actor raises and closes itself, and that holds up nothing | Otherwise nobody is told that the runner lacks access; as an ordinary problem it would hold up unrelated removals | Keep |
| D70 | Tests that use what is to go | Recognised by what the compiler says about `*_test.go`, reported as a pseudo-test, the owner's problem at once | Guessing it from the pattern of failed runs blamed wrong patches and missed cases; found by review | See question 11 |
| D71 | The same test fails with two patches | No third round | Old values in YAML or JSON are invisible to the compiler, and each round costs an agent run | Setting, if two is too few |
| D72 | Nothing to adapt, found by the merge actor | The same problem as the worker raises, no round | A patch for it fails for ever, as its control passes | See question 7 |
| D73 | The provider in a consumer's build | Must still be in the build where it was, not only in `go.mod` | A patch could copy the one package it needed and keep the requirement; found by review | Keep |
| D74 | The consumer's own `go.mod` | Its tests that use the provider must pass that way, too; a hang counts as a failure, a plain lack of time does not | A patch passed that builds with the old version and fails its tests with it; found by review. A second run, not a declared test, for the reason of D60 | Keep |
| D75 | Submodules and symbolic links | Submodules are empty directories. Links stay if they lead to something in the same commit; trees of tests have plain files instead | All 15 openMCP repositories that were looked at have a submodule, and were refused; found by review. Links as links in trees of tests would let a patch change a test elsewhere | Fetch submodules, if somebody needs them |
| D76 | Sockets in tests | Short names for work directories, `mas doctor` warns of long ones | `t.TempDir()` was so long that no test could listen on a socket there; usual in CSI drivers and device plugins; found by review | Keep |
| D77 | Tests in Python and the person's cluster | Empty `HOME`, no `KUBECONFIG`, no variables of a cluster, as in Go | The same accident as D65 | A sandbox |
| D78 | Permissions of an existing hub | `mas reissue` adds the standard ones that are missing and says so | A new version can need new ones; replacing all would undo what an operator has changed | Keep |
| D79 | A contract declared again after the change | Whoever declares it after the removal has merged takes part from the next change on; no obligation, no problem | The finished obligation came back, started agents again and again, and blocked the next change; found by the third review. There is nothing left to prove, and the next change's control finds whoever still uses the old | Keep |
| D80 | A module that only a patch asks for | Counts against the patch after `version_patience`, whatever the reason; the same for a newer Go | Agents make modules up, and such a patch was given back for ever, with a text that blamed the runner. A private module that a patch rightly adds needs access within that time | Keep |
| D81 | Where checkouts are | A path that depends on the whole content of the subject and of the provider's checkout | Go's cache knows packages by path, but does not notice all that has changed: with a fixed path, patches that fail were signed as passed three times over (a C header elsewhere, a file that build constraints leave out, the result of a `go test` that a test runs). First only the files that are not Go code counted, which let the second through. Repeated runs of the same code are still fast; each new commit of a repository with `vendor/` is compiled once more (platform-service-gateway, 78 MB: 77 s and 1.2 GB of cache, then 3 s) | A path that leaves `vendor/` in peace, if that time matters |
| D82 | Pinning by `replace` | A `replace` by a version of the same module counts like a requirement | Usual around Kubernetes; right patches were refused in every round; found by the third review | Keep |
| D83 | Files that tests leave behind | The second run of the tests begins with the repository as it was, in the same path | A consumer whose test makes a file could not be adapted, and the text blamed `go.mod` | Keep |
| D84 | Order of the runner | The request that failed least often first, pauses at least as long as the try | One private module on a host that did not answer kept all other repositories waiting for good | Several runners, fairness across realms |
| D85 | Requests that nobody waits for | The merge actor takes them back, with a new permission | The runner went on testing patches that were decided, before those that were not | Keep |
| D86 | Nothing to adapt, because the provider forgot the switch | That open problem does not hold up another first patch of the provider for the same version | It is what mends the cause; closing the problem first had the consumer tested against the same commit again | A command that puts the provider's task out again; today `mas out task` |
| D87 | What tests leave running | Ended by where it works or what it runs, too, not only by group and variable | A server that a test had started with an environment of its own went on writing into the checkout of a later run, whose test then passed for a patch that crashes | A container per run, which ends everything |
| D88 | What MAS is for | Work for tickets, whatever it is about, is the core (`ARCHITECTURE.md` §14); the change of a contract is one recipe beside it | The author, 2026-12-26: it is odd to be "so obsessed with the shared field use case"; MAS should take a ticket, let agents work on it and find further work that others pick up, and keep the ticket up to date. Until then the reference scenario had shaped code and documents alike | No |
| D89 | What becomes a ticket | Only an issue whose label was set by somebody who may triage it; the event of the label is the approval, and what a stranger changes after it voids it | Whoever writes a ticket gives instructions to agents that run with somebody's rights and money | Label and rule per group |
| D90 | What becomes of work that an agent finds | A fixed rule: what the ticket needs is a job in the space, everything else a new ticket without the label | No model decides what gets started, and nobody's tokens are spent on work that no maintainer has asked for | Rule in `mas-flow` |
| D91 | Proof for a ticket | Two tasks: one writes tests that fail, another makes them pass and may not touch them; both runs are signed | Premise 2 without an outside oracle. That the tests say what the ticket asks for is premise 1 | Keep |
| D92 | How it reaches the branch | Pushed by the merge actor as two commits, tests and code; no pull request | Premise 3: a pull request would be a gate in all but name. The first commit alone has failing tests, so nobody should bisect between the two | A setting for pull requests |
| D93 | The branch moves while a ticket's patch is judged | The merge actor builds it anew on the new head and has it tested there | Several jobs work in one repository at the same time; giving the task out again would cost an agent run for each merge of another. Settles question 10 for tickets | Also for contract changes, see question 10 |
| D94 | Who may answer or add work | Only somebody whose patches the realm accepts (`patch_from`) | Permissions on the hub are per role, so any agent can claim any task; an answer has no evidence that would show whether it is good | Until permissions are per realm |
| D95 | Tickets in the existing kinds | `contract` and `target` carry the ticket and the job; `TaskRole` has `test`, `code` and `answer` | Tasks, patches, evidence, verdicts and merge records, their signatures and all that checks them stay as they are | Better names would touch every kind |
| D96 | The bridge | A process of its own, without rules of its own and without state | It alone holds the GitHub token; the flow works without GitHub (`mas ticket new`) and other ticket systems can get a bridge of theirs | Keep |
| D97 | Text that GitHub hides from readers | Left out of the ticket, and the ticket says so | The maintainer who sets the label approves what they see; an HTML comment is the simplest way to slip instructions to an agent past them. The bridge has a reader of its own for that (`visible.rs`, long); asking GitHub for the rendered text (`body_text`) would be shorter, but loses what is code and where links lead, and could not be tried here | By asking GitHub. Reversed by D102 |
| D98 | Problems about a stuck job | One, raised by the flow from the merge actor's rejection; it names what to do | Two actors raising one each left one open | Keep |
| D99 | Contract tasks beside tickets | Wait only for other work on contracts by the same person | Steady ticket work would have starved them | Keep |
| D100 | `mas demo` | Plays a ticket; the change of a contract is `mas demo contract` | The first thing people see should be the general case | Yes |
| D101 | An agent that is blocked and names no work | Has a question: a person is asked at once, not after three rounds | Asking an agent the same three times costs somebody three runs | Yes, if agents ask too readily |
| D102 | What agents get of an issue, and when a label counts | The HTML that GitHub shows (`body_html`), read by a small reader that knows which elements show their text; and no label counts if a stranger has edited or renamed the issue after it or less than 60 seconds before | Replaces D97. A review found definitions and link titles over two lines, and comments in formulas, that the bridge's own reading of Markdown let through; only GitHub knows its rules. Whatever is not known is left out. The REST API does not say who has edited a text, GraphQL does; so comments need not void a label any more. The sample in `mas-github/tests/fixtures/rendered` is real, the query was checked against GitHub's published schema, neither was tried with a token | If GitHub changes its HTML, `[left out]` appears in tickets: add the element |
| D103 | Existing tests in work for tickets | Stay as they are if the policy asks for `regression` with `code`, as `mas init` writes it: a patch with tests only adds files, and what passes in `regression` has to pass in `green` too | A review: a patch with tests could change or switch off the old ones, and with the next patch that was the base. Comparing the two runs shows what `load_tests` or `TestMain` leave out. A changed behaviour whose old test has to go needs a person, or a policy without `regression` | Leave out `regression` |
| D104 | Patches for tickets | Count only if the step that offered them consumed the task, and the job wants code | By the hub's permissions any agent can offer a patch in the name of any job; whoever the realm accepts could have merged what nobody asked for, or exchanged the tests | Keep |
| D105 | Names of issues | A ticket with the id of an issue counts only from the bridge or the flow; an owner can only withdraw it | An owner of any realm could occupy the name of an issue of another one before the bridge took it in | Keep |
| D106 | Done without a patch | Only if something was merged for a job it waited for, after the tests in force | A review: an answer, or the work of a job from before the tests, passed for the work itself | Keep |
| D107 | Where a `code` agent begins | At the head of the moment, with the tests put on top by the worker | After a wait the checkout lacked just the work that was waited for. The worker builds the same commit as the merge actor, so this needs no new tuple | Keep |
| D108 | Tickets that want an answer | Get no code merged; needed code becomes a follow-up, or a person is asked | The label `mas-question` says no code, and only a maintainer's label may start any | Keep |
| D109 | The model refuses work on a ticket | Counts as a failed attempt, so after a few a person is asked | It left the task to others for ever, and nobody was told | If one refused ticket holds up a person's other work too long: the pause after a refusal is still for all their workers |
| D110 | The author of a ticket loses the key | Unfinished jobs are dropped and a problem says how to write it again | The ticket vanished while its tasks went on | Keep |
| D111 | A random simulation of ticket work is part of the tests | 8 fixed seeds always, more with `MAS_SEEDS` | It uses the real rules, merge actors and git, with crashes, withdrawals and stolen keys, and finds six of the faults of the review when they are put back, most of them only with more seeds than 8 | Run some hundred seeds after changes to the rules |
| D112 | The comment on GitHub tells waiting from work, and every open problem with a ticket gets a comment | As in §14.7, at most five at a time | Tests that failed on the main branch, or a merge actor that was not running, left the issue silent | If agents raise problems that nobody has to look at |
| D113 | Nothing that somebody the realm does not accept has written gets into the next task | Reason and a fixed sentence only; the detail stays in the `rejection` tuple | Any agent can take any task, and its diff or the name of a file went into the brief of the next agent under the merge actor's name | If people miss the detail in the text of a failed job |
| D114 | One open problem per ticket and realm that tests fail without the patch, closed by the merge actor | The first keeps its key; closing by an owner dismisses all evidence for the ticket up to then | Each new head of the branch raised another problem and another comment on GitHub, and nobody closed them once the tests were mended | If one text cannot say what several jobs run into |
| D115 | That no runner takes any run becomes a problem that passes by itself (`no-runner`) | After `evidence_timeout` without a sign of a runner; one that is busy is a sign | The ticket looked as if it were being tested for ever | If runners get limited to some realms: then a run held for another realm is no sign any more |
| D116 | Follow-ups of earlier runs count as found | Compared by realm and title as within a run; one that was taken away with a withdrawn run does not count | Setting the label again filed the same issues once more | If the same title means something else in a later run |
| D117 | Tuples by which others could spoil the evidence for a ticket | Left out on export, by name; in verify a record that fails is forgiven only if an earlier one with the same signed statement holds | Any merge actor could keep a finished ticket from verifying for good. Without "earlier", a copy put up later could cover up a record that was made before there was a verdict | Keep |

## How the code was built, and what that says about it

Written by coding agents in layers (foundations, services, cross-crate hardening), each
track by one implementer, then an independent adversarial reviewer, then a fix pass that
had to reproduce every finding with a failing test first. Fixes were reviewed in turn, and
some had introduced new defects. Reviews found real defects in
every layer, including ones that defeated the trust argument (see D16, D18). Treat an
unreviewed change to `mas-kernel`, `mas-trust`, `mas-runner` or `mas-merge` as suspect.

## Positions taken in discussion that a future agent should know

- **On review** (agreed with the author, with a refinement): removing human diff-reading
  moves the bottleneck to the verifiers. An "army of review agents" fails by correlated
  error, so the model makes *independence* matchable (who authored the oracle, which
  person authored the patch) and ranks executed evidence above model opinion.
- **On subscriptions**: "each person's agent works on things that person participates
  in" is far closer to ordinary individual use than "people donate capacity to a
  fleet". It remains each provider's call; terms moved several times in 2026. API mode
  is the safe default for unattended work.
- **Envelope provenance (model, provider) is a self-declared claim, not evidence.**
  Nothing in the trust model may depend on it.
- **A signature proves the tests ran, not that they are good.** Accepted under premise 1.
  Test strength should itself become attested later (mutation testing, non-vacuity).

## Cut from the target design for v0.1

Listed in `ARCHITECTURE.md` §10. The most consequential cuts:

- **Runner isolation.** v0.1 uses a fresh directory and a scrubbed environment, not a
  container. The trust argument is only as strong as that isolation; do not present
  v0.1 evidence as secure.
- **Wire-recorded kits and the "old path quiet" observer.** Without them, removal relies
  on declared dependencies only; an undeclared consumer is not detected.
- **Contract revision mid-flight** (advancing the lineage head while obligations are
  open) is designed (revised design §5) but not implemented.
- **Flake handling.** A flaky test currently just fails a require line.

## Known gaps in v0.1

Found by the last check of the Go support (2026-12-25) and left, since none makes evidence wrong on its
own:

- What a consumer's tests write into the agent's workspace becomes part of the patch unless `.gitignore`
  has it. The agent's check names such files but still ends with "all passed". Better: run the check's
  first pass in the copy that it makes anyway.
- A `replace` in `go.mod` for a version that is not in force makes MAS think that the module did not
  build on its own before, so it does not check that for the patch either (`outside()` in the driver).
- If the agent forgets to raise `go.mod`, the rejection gives the compiler's line but not the remedy.
- A repository that joins after a removal and still uses what is gone is shown the wrong commit as the cause.
- `mas problem list` says that no old behaviour is removed while a problem is open, but not that
  other consumers' patches wait as well.
- `version_patience` is counted in the runner's memory, so a runner that is restarted more often than
  that never turns such a patch down (read, not tried).
- `no-runner` is raised by each merge actor for its own realm, so a ticket with patches in two realms gets two of them.
- A `wanted` follow-up of a ticket without a bridge stays `wanted` and counts as found in later runs.
- A merge actor whose realm has a job in a ticket can still keep the evidence from verifying, by announcing and signing a
  record for a job that is not there. Its signature is on it, and hiding it could hide a job that was removed.

## Work other than the change of a contract

Tickets are the general way since 2026-12-26 (D88). Before that, two kinds of work were tried by hand with
the `mas` command: a release whose jobs wait for each other, and an advisory that is checked per repository.
Kinds of their own (`work-job`, `work-done`) and one `[[kernel.rules]]` entry per role in `server.toml`
(`kind = "work-*"`) were enough, and `mas reissue` keeps that entry. This is still the way for work that is not in
a repository. One thing to know: a gate should `read` the results that it needs instead of requiring that no
job is left (`absent`), as a job that was given up is dead and no longer counts for `absent`, so the gate would open.

## Open questions for the author

From the scenario design's final section; defaults were assumed for v0.1.

1. Trust domain across organisations: one root per development system (assumed), or
   per-organisation roots with joint proofs?
2. Who sets the minimum evidence: a root-level floor that realms may only tighten
   (recommended, not yet implemented), or each realm owner alone (v0.1)?
3. Is removing the old behaviour the provider's right after a deadline, or must each
   consumer grant it (assumed: consumer-granted; waivers not implemented)?
4. Runner: own minimal runner (v0.1), or a root-owned reusable CI workflow as the
   trusted runner?
5. Delegation: off, standing, or per contract with a path allowlist (assumed: per
   contract)?
6. Which tuples need the owner's own key versus the agent's (assumed: policy and
   delegation need the owner key)?

From the reviews of the prototype:

7. How is a consumer settled whose tests pass with the new version as they are? Today it
   blocks the removal until its owner adds a test that uses the changed part, or withdraws
   the dependency. Alternatives: a signed passing run of the base without the old behaviour
   counts as proof (cheap, but shows nothing if the tests never reach the provider); or
   that run together with a waiver signed by the realm's owner (recommended).
8. How does a breaking change end that nobody consumes? Today it stays open and holds up
   later ones. Alternatives: the removal kit alone proves it (an undeclared consumer goes
   unnoticed); or the provider's owner signs it off, with the same waiver.
9. Is the hub's word enough for withdrawing a delegation or a dependency, or should that be
   signed? Today whoever runs the hub could hide a withdrawal.
10. May the merge actor re-base a patch that still applies cleanly? Today the task is put out
    again, which costs another agent run. For tickets it does (D93).

From the review of the Go support:

11. Who changes a consumer's tests that name what is to go? In typed Go that is the usual case.
    Today the owner does, by hand. An idea: a role "tests" of its own, whose patches may change
    only tests and must pass against the unchanged code with the old behaviour on; another
    person's agent than the one that adapts would do it. It would weaken "the tests are from
    before the change", so it is the author's decision.
12. Should the provider's first patch be tried against all consumers with the old behaviour on
    before it merges? Today a first patch that breaks a consumer after all is found when that
    consumer is to adapt. It would cost one run per consumer.
13. How is a change withdrawn, or a wrong kit in it exchanged? Today it cannot be, and it holds up
    later changes of the contract. The likeliest form: the provider's owner signs that the change
    ends, and consumers that have adapted already stay as they are.
14. Should a patch fail that takes packages out of the build, for example by a build constraint?
    Their tests from before the change are declared and fail; packages without tests go
    unnoticed.

## Environment notes

- The author keeps personal notes at `knot.huenix.de`, which is reachable only from
  the author's machine or VPN. Agents working from elsewhere document in this
  repository; the author confirmed that on 2026-12-23.
