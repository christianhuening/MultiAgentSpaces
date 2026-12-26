# How MultiAgentSpaces works

MultiAgentSpaces (MAS) coordinates work that is spread over several people and their AI agents. What
there is to do lies in a shared tuple space. Each person's own agent takes what it can do, and what has
to wait for something starts by itself once that is there.

It is a prototype (v0.1). Built in from end to end is one kind of work: changing something that several
Go or Python repositories share, where signed test runs decide what is merged. That works with scripted
agents, also on local copies of openMCP repositories. It has not been run with a real model yet.

## The problem it solves

When many people work on one thing, parts of it wait for each other, and somebody has to keep track of
who waits for what. Three examples:

| Example | What the agents take | What waits, and for what |
|---|---|---|
| **A release.** Version 2.4 needs a text, its translation, test data and an upgrade guide. | One job each, whoever is free and can do it. If an agent dies, its job goes to another. | The translation waits for the text. The release waits for all four. |
| **A vulnerability.** A library has a security hole, and twelve repositories of five people may use it. Two scanners report it; that makes one record, not two. | One repository each: check it, then fix it or note that it is not affected. | The case is closed when every repository has a result. |
| **A shared field.** `openmcp-operator` wants to rename a field in `ClusterSpec`. `platform-service-dns` and `platform-service-gateway` use it and belong to other people. | One repository each: move it to the new field. | The old field goes when both are proven to work without it. |

The third is the kind that is built in, and the rest of this document follows it. The owner of the
operator describes the change once, with tests for it. Agents then adapt the consumers, tests prove each
adaptation, and the old field is removed when the last consumer is proven to work without it.

For work like the first two, the space already does the coordination, with records of your own:
`mas out`, `mas claim` and `mas step`, and a permission for them in the hub's `server.toml`. Two things
are still missing: a worker that starts an agent for such a job, and proof that it is done. Until then the
space takes the word of whoever did it.

## The parts

```mermaid
flowchart TB
    worker["<b>Worker</b><br/>on each person's machine,<br/>starts their own agent"]
    merge["<b>Merge actor</b><br/>one per repository, merges<br/>what the evidence proves"]
    space[("<b>Space</b><br/>on the group's server:<br/>tasks, patches, evidence")]
    git[("Git repositories")]
    flow["<b>Flow</b><br/>on the group's server,<br/>makes tasks when due"]
    runner["<b>Runner</b><br/>on a machine all trust,<br/>runs tests, signs results"]

    worker <-->|"claims a task,<br/>offers a patch"| space
    merge <-->|"claims a patch,<br/>asks for tests"| space
    merge -->|"pushes<br/>to main"| git
    space <-->|"watches,<br/>adds tasks"| flow
    space <-->|"claims a test request,<br/>adds signed evidence"| runner
```

| Part | Started with | Trusted with |
|---|---|---|
| Hub, holds the space | `mas serve` | order and availability, not with results |
| Flow | `mas run flow` | creating tasks |
| Worker | `mas run worker` | nothing: its patches have to be proven |
| Runner | `mas run runner` | running the tests and reporting honestly |
| Merge actor | `mas run merge` | pushing to its repository |

Workers, runner and merge actors read the repositories directly. Only the merge actor writes to
them. It pushes to the main branch itself; there are no pull requests.

Subscriptions and API keys stay on their owners' machines. They never enter the space.

## How the space coordinates

The space holds small records, called tuples. `task {realm: gateway, role: adapt, contract: clusters}`
asks for the repository `gateway` (a *realm*) to be adapted to the new version of `clusters` (a
*contract*: what a provider promises its consumers). Each part describes what it can work on and takes
what matches, as in David Gelernter's Linda.

| Operation | What it is for |
|---|---|
| `out` | Add a tuple. |
| `rd` | Read a matching tuple, or wait for one. |
| `claim` | Take a tuple for a limited time. If the holder dies, the claim runs out and the tuple can be taken again. |
| `step` | Take and add several tuples at once, or none, as soon as all conditions hold. |

This takes the place of a scheduler. The removal of the old field, for example, is one `step` with
the condition "no consumer is unproven, no question and no problem is open".

## How a change runs

```mermaid
flowchart TB
    propose["<b>1. Propose</b><br/>The provider's owner writes<br/>tests and proposes"]
    expand["<b>2. Expand</b><br/>The provider's agent adds<br/>the new field, keeps the old"]
    dns["<b>3. Adapt</b><br/>platform-service-dns"]
    gateway["<b>3. Adapt</b><br/>platform-service-gateway"]
    gate{"All<br/>proven?"}
    remove["<b>4. Remove</b><br/>The provider's agent<br/>deletes the old field"]
    done(["Change finished"])

    propose --> expand
    expand -->|merged| dns
    expand -->|merged| gateway
    dns -->|merged| gate
    gateway -->|merged| gate
    gate -->|yes| remove
    remove -->|"merged, tested with<br/>every consumer"| done
```

Consumers are adapted at the same time. In step 2 the provider puts the old
field behind a switch, so that a consumer can be tested as if the field were gone already. In Go that
is the build tag `mas_old_path_off`, in Python the variable `MAS_OLD_PATH=off`.

Every patch, the provider's as well as the consumers', takes the same way:

```mermaid
sequenceDiagram
    participant W as Worker and agent
    participant S as Space
    participant M as Merge actor
    participant R as Runner
    participant G as Main branch
    W->>S: claim the task
    W->>W: agent edits a checkout
    W->>S: offer a signed patch
    S->>M: patch
    M->>S: ask for test runs
    S->>R: test requests
    R->>R: run the tests
    R->>S: signed results
    S->>M: results
    alt the owner's policy is met
        M->>G: push
        M->>S: record the merge
    else a test failed
        M->>S: reject, with the reason
        S->>W: next round, three at most
    end
```

## What counts as proof

The tests are the repository's own, taken from before the patch. A patch cannot change them. For an
adapted consumer the merge actor needs three results from the runner:

| Run | Code | Old field | Has to |
|---|---|---|---|
| Control | without the patch | gone | **fail**, so the tests do notice the change |
| Green | with the patch | gone | **pass**, twice |
| Regression | with the patch | still there | **pass**, so nothing else broke |

In Go, code that does not compile counts as a failed test. So a consumer whose tests do not reach the
changed code is only proven to compile; `mas doctor` warns of that. The patch also has to raise the
provider's version in `go.mod`. A commit on the provider's main branch is enough, no tag is needed.

The provider's patches have to pass its own tests and the tests published with the change. The
removal is also tested against the current main branch of every consumer.

```mermaid
flowchart LR
    root["<b>Root key</b><br/>kept offline"]
    trust["<b>Trust policy</b><br/>whose key counts<br/>for what"]
    ok["<b>Owner's key</b>"]
    rk["<b>Runner's key</b>"]
    mk["<b>Merge actor's key</b>"]
    policy["Policy: what a patch<br/>to this repository needs"]
    evidence["Evidence: which tests<br/>ran and what came out"]
    verdict["Verdict and<br/>merge record"]

    root -->|signs| trust
    trust --> ok
    trust --> rk
    trust --> mk
    ok -->|signs| policy
    rk -->|signs| evidence
    mk -->|signs| verdict
    policy --> verdict
    evidence --> verdict
```

Anyone with the root's public key can check all of this later, without access to the hub.

What the evidence does not say:

- that the tests are good enough;
- that nobody cheated: the tested code runs as the runner's user and could fake a result. This protects
  against mistakes, not against an attacker;
- that anything is rolled out: clusters may still run old versions or store old objects.

## Where people come in

No step waits for a review. People decide what should change, and they step in when MAS cannot go on.
It then opens a *problem* that says what is wrong and what to do. While it is open, nothing is merged
for that contract, not even for other consumers, unless only the runner is in trouble. Once the cause is
mended, an owner ends it with `mas problem close`, or with `mas problem retry` if the task has to go
out again.

| When | Who | What to do |
|---|---|---|
| A contract is to change | Provider's owner | Write the tests for the change and propose it. |
| A consumer's **tests** use the old field | Consumer's owner | After step 2: raise the provider's version in `go.mod`, change the tests by hand, push, close the problem. Agents may not change tests. Common in Go, where MAS names the lines. |
| The provider's own **tests** expect the old field | Provider's owner | Take that out by hand after step 2, before the last consumer is proven. The removal then starts by itself. |
| The tests pass without any adaptation | Consumer's owner | Find out which of three causes it is. The problem lists them. |
| An agent has used up its rounds | Realm's owner | Look at the reason, mend it, then `mas problem retry`. |
| An owner is away or has no worker | That owner, beforehand | `mas delegate` lets a colleague's agent do the work of a consumer. |
| The runner lacks a module, or its Go is too old | Whoever runs the runner | Give access or update Go. The run is repeated by itself. After 30 minutes, what only the patch asks for counts against the patch. |
| Something about the contract is unclear | Anybody | `mas ask`. The old field stays until an owner answers with `mas close`. |

## How to use it

**Try it first.** You need Rust, git and Go 1.24 or newer. After the build, this plays a whole change
with scripted agents in one or two minutes, without a cluster or a model:

```sh
cargo run -- demo --language go
```

**Set up once per group,** in this order. One file, `space.toml`, lists people, repositories, who
provides and consumes which contract, and what each owner demands before a merge.

| Who | Does | Profile |
|---|---|---|
| Organiser | `mas init space.toml --out setup`: makes the keys. Takes the root key offline and hands out the files | none |
| Operator | `mas serve --config server.toml`, then `mas apply space.toml`: publishes whose key counts for what. Then `mas run flow` | `admin.toml`, `flow.toml` |
| Repository owner | `mas apply space.toml`: signs what a patch to the repository needs. Then `mas run merge` | `owner.toml`, `merge.toml` |
| Operator of the runner | `mas doctor`: tries the tests of all repositories. Then `mas run runner` | `runner.toml` |
| Everybody with an agent | `mas doctor`, then `mas run worker --harness claude` for their own logged-in CLI, or `--harness api --model MODEL` for an API key | `agent.toml` |

Each command acts as the one whose profile it gets, by `--profile` or the variable `MAS_PROFILE`.

**For each change,** the provider's owner writes down the contract as it is after step 2, with the old and
the new field, and publishes three sets of tests:

| Tests | Show that |
|---|---|
| `new` | the new behaviour is there, and the old one can be switched off |
| `old` | the old behaviour is still there after the first patch |
| `gone` | the old behaviour is really gone after the removal |

```sh
mas kit publish kits/new  --realm operator --name new  --role new-shape
mas kit publish kits/old  --realm operator --name old  --role old-shape
mas kit publish kits/gone --realm operator --name gone --role removal
mas propose --contract clusters --new clusters-both.yaml \
    --place api/crds/manifests/clusters.openmcp.cloud_clusters.yaml \
    --expand-kit new --expand-kit old --removal-kit gone --description "..."
```

Before proposing, read in the output of `mas kit publish` why `new` and `gone` fail today. A proposed
change cannot be withdrawn, and a wrong set of tests blocks the contract.

**While it runs,** two commands show everything:

```sh
mas status clusters     # where the change stands and what it waits for
mas problem list        # what needs a person, and what to do
```

**Afterwards,** the proof goes into one file that others can check:

```sh
mas evidence export clusters -o bundle.json
mas evidence verify bundle.json --root root.pub.json
```

The [README](../README.md#use-it-with-your-own-repositories) has every step in full.

## When it fits

This is about the change of something shared, which is built in.

| Good fit | Poor fit |
|---|---|
| One provider, several consumers, different owners | Everything in one repository |
| A change that breaks consumers | A change that nobody consumes: it cannot be finished yet |
| Repositories with tests that reach what changes | Repositories without such tests |
| People who trust each other | Code from strangers: there is no sandbox yet |

## Limits of v0.1

- Only the change of something shared is built in. Other work is coordinated, but not started or proven.
- Never tried: a real model, macOS, git over ssh or https, private Go modules.
- An agent with `--harness api` cannot run tests unless you add `--allow-commands`. Its `mas doctor` needs
  `--harness api` as well.
- Agents and tests run with the rights of the user who starts them. Use a user account or a container
  of its own for the runner and for each worker.
- One hub with one SQLite file, no TLS of its own, no replication. No container image or Helm chart yet.
- A consumer that is missing from `space.toml` is not noticed.
- A push to the main branch while a patch is being judged discards that patch. The task goes out again.
- Files that tests leave in the agent's checkout become part of its patch. List them in `.gitignore`.
- Go modules are tested with `go test`, Python with `unittest`. A Go module inside another repository,
  such as `api/` with its own `go.mod`, needs an entry of its own. Otherwise its tests are neither run
  nor protected.

## Words

| Word | Meaning |
|---|---|
| Realm | One repository, or one Go module, with its owner |
| Contract | What a provider promises its consumers, such as a custom resource definition |
| Provider, consumer | The realm that owns a contract, and those that use it |
| Kit | A set of tests that is published with a change |
| Policy | What the owner of a realm demands before a patch is merged, signed by them |

More detail: [ARCHITECTURE.md](ARCHITECTURE.md) is the specification, [NOTES.md](NOTES.md) has the
reasons and the open questions.
