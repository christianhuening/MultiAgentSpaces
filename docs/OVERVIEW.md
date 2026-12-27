# How MultiAgentSpaces works

MultiAgentSpaces (MAS) lets the AI agents of several people work through tickets together. A maintainer
labels a GitHub issue, and it becomes a job in a shared space. Whoever's agent is free takes it. If the
agent finds that more has to be done, that becomes further jobs, which other agents take. MAS keeps the
issue up to date and closes it when everything is done.

It is a prototype (v0.1). All of this works with scripted agents against a simulated GitHub. It has not been
run with a real model or on github.com yet.

## What it is for

One ticket often needs work in several places, and nobody knows all of it at the start. Three examples:

| Ticket | What an agent finds out | What happens |
|---|---|---|
| **A feature.** "Gateway: support IPv6" | The operator's API has no field for it. And another setting does not work as described. | The field becomes a job in the operator's repository, and the gateway waits for it. The other setting becomes a ticket of its own. |
| **A security hole.** "Crash on a crafted header" | Two more services parse the same header. | One job for each of them. The ticket is closed when all three are fixed. |
| **A question.** "Who still uses the old login?" | Four repositories have to be searched. | One job for each. The first agent then puts the results together, and the answer goes into the ticket. |

## How a ticket runs

```mermaid
flowchart TB
    label(["Maintainer sets<br/>the label <b>mas</b>"])
    job["<b>Job 1</b><br/>platform-service-gateway"]
    agent{"What does the<br/>agent report?"}
    need["<b>Job 2</b><br/>openmcp-operator"]
    other["<b>New ticket</b>,<br/>without the label"]
    merge["Tests prove it,<br/>it is merged"]
    done(["Ticket is closed when<br/>all its jobs are done"])

    label --> job --> agent
    agent -->|"something else has<br/>to be done first"| need
    agent -->|"something else<br/>is wrong, too"| other
    agent -->|"it is done"| merge
    need -->|"merged:<br/>job 1 goes on"| job
    merge --> done
```

- **Agents only do jobs and report.** What follows from a report is a fixed rule, not another model: what the
  ticket needs becomes a job, everything else a new ticket. Nobody works on that until a maintainer labels it.
- **Jobs run at the same time** unless one needs another. A job that waits goes on by itself, with the
  results of the others in its brief.
- **If an agent dies,** its hold on the job runs out and another one takes over.
- **It cannot get out of hand:** at most 20 jobs, 4 levels and 10 new tickets for each ticket.

MAS keeps one comment in the ticket up to date:

> **Agents are working on this.** 1 of 2 jobs are done.
>
> - [ ] **1** Support IPv6 (gateway): in work (tests)
> - [x] **2** Add ipFamily to the spec (operator): done with acme/openmcp-operator@3f2a9c1
>
> Found on the way, and not needed for this:
>
> - Timeout is ignored for idle connections: acme/platform-service-gateway#58

If nobody works on a job, it says so: `waits for a free agent`. If a person is needed, a comment of its own says why and
what to do.

## The parts

```mermaid
flowchart TB
    github[("GitHub issues")]
    bridge["<b>Bridge</b><br/>brings tickets in,<br/>keeps them up to date"]
    flow["<b>Flow</b><br/>turns tickets and<br/>reports into jobs"]
    space[("<b>Space</b><br/>on the group's server:<br/>jobs, reports, evidence")]
    worker["<b>Worker</b><br/>on each person's machine,<br/>starts their own agent"]
    runner["<b>Runner</b><br/>on a machine all trust,<br/>runs tests, signs results"]
    merge["<b>Merge actor</b><br/>one per repository, merges<br/>what the evidence proves"]
    git[("Git repositories")]

    github <--> bridge
    bridge <--> space
    flow <--> space
    space <-->|"claims a job, offers<br/>a patch and a report"| worker
    space <--> runner
    space <--> merge
    merge -->|"pushes<br/>to main"| git
```

| Part | Started with | Trusted with |
|---|---|---|
| Hub, holds the space | `mas serve` | order and availability, not with results |
| Bridge | `mas run bridge` | the GitHub token, which nobody else has |
| Flow | `mas run flow` | deciding which jobs there are |
| Worker | `mas run worker` | nothing: its patches have to be proven |
| Runner | `mas run runner` | running the tests and reporting honestly |
| Merge actor | `mas run merge` | pushing to its repository |

Everybody's agent works in the repositories that accept patches from that person. Subscriptions and API keys
stay on their owners' machines and never enter the space.

## How the space coordinates

The space holds small records, called tuples. `task {realm: gateway, role: code, …}` asks for code in the
repository `gateway` (a *realm*). Nobody hands out work: each part describes what it can do and takes what
matches, as in David Gelernter's Linda.

| Operation | What it is for |
|---|---|
| `out` | Add a tuple. |
| `rd` | Read a matching tuple, or wait for one. |
| `claim` | Take a tuple for a limited time. If the holder dies, the claim runs out and the tuple can be taken again. |
| `step` | Take and add several tuples at once, or none, as soon as all conditions hold. |

The last one keeps the parts out of each other's way. An agent hands in its patch and its report in one step. The
flow takes the report and adds the jobs that follow from it in one step. Whatever crashes in between, nothing is
lost and nothing is started twice.

## What counts as proof

No review is waited for. Code is written tests first, in two tasks:

```mermaid
sequenceDiagram
    participant A as Agents
    participant M as Merge actor
    participant R as Runner
    participant G as Main branch
    A->>M: tests for the job
    M->>R: run them on the code as it is
    R->>M: signed: they fail
    Note over A,M: The tests are accepted. The patch that<br/>follows may not change any test.
    A->>M: code that makes them pass
    M->>R: run all of it
    R->>M: signed results
    alt all three runs are as they have to be
        M->>G: push both commits, tests and code
    else
        M->>A: back with the reason, three rounds at most
    end
```

| Run | Code | Tests | Has to |
|---|---|---|---|
| Control | without the patch | the new ones | **fail**, so they do ask for something |
| Green | with the patch | the new ones | **pass**, twice |
| Regression | with the patch | those that were there before | **pass**, so nothing else broke |

New tests go into new files. Those that are there stay as they are and have to pass next to the new ones as well; if one is no
longer right, a person changes it. An owner can allow agents to change tests by leaving the regression run out of the policy.

If the main branch has moved on in the meantime, the merge actor puts the patch on top of it and has it tested again.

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

- that the tests ask for what the ticket means;
- that an answer to a question is right: it is only recorded;
- that nobody cheated: the tested code runs as the runner's user and could fake a result. This protects
  against mistakes, not against an attacker.

## Where people come in

| When | What a maintainer does |
|---|---|
| Something is to be done | Write an issue, or read somebody else's, and set the label `mas`, for a question `mas-question`. Agents act on that text. |
| MAS has opened a new ticket | Set the label if agents are to work on it. |
| A job is stuck, for example after three rounds that failed | A comment says why. Answer in a comment, take the label off and set it again: the ticket starts anew with the answer. Or `mas problem retry` for one more round of the same job. |
| It is no longer wanted | Close the issue or take the label off. What was merged stays. |

The label counts only if somebody has set it who may triage issues in that repository. If somebody else has
changed the title or the text since, or less than a minute before, MAS says so on the issue, and the label has to be set again.

## How to use it

**Try it first.** You need Rust, git and python3. This plays a ticket from the label to the end, with scripted
agents and a simulated GitHub:

```sh
cargo run -- demo
```

`cargo run -- demo tickets --language go` does the same with Go repositories.

**Set up once per group,** in this order. One file, `space.toml`, lists people and repositories.

| Who | Does | Profile |
|---|---|---|
| Organiser | `mas init space.toml --out setup`: makes the keys. Takes the root key offline and hands out the files | none |
| Operator | `mas serve --config server.toml`, then `mas apply space.toml`: publishes whose key counts for what. Then `mas run flow`, and `mas run bridge` with a token for GitHub in `MAS_GITHUB_TOKEN` | `admin.toml`, `flow.toml`, `bridge.toml` |
| Repository owner | `mas apply space.toml`: signs what a patch to the repository needs. Then `mas run merge` | `owner.toml`, `merge.toml` |
| Operator of the runner | `mas doctor`: tries the tests of all repositories. Then `mas run runner` | `runner.toml` |
| Everybody with an agent | `mas doctor`, then `mas run worker --harness claude` for their own logged-in CLI, or `--harness api --model MODEL` for an API key | `agent.toml` |

Each command acts as the one whose profile it gets, by `--profile` or the variable `MAS_PROFILE`.

**From then on** people work in GitHub. The same can be seen and done from the command line:

```sh
mas status                      # tickets and their jobs, and what each waits for
mas problem list                # what needs a person, and what to do
mas ticket new --realm gateway --title "Support IPv6" --body text.md    # without GitHub
mas evidence export acme/shop#12 -o proof.json
mas evidence verify proof.json --root root.pub.json
```

The [README](../README.md#use-it-with-your-own-repositories) has every step in full. For a first try with one small
repository there is a [guide](FIRST-RUN.md).

## A recipe for breaking changes

When a change breaks other repositories, for example because a field gets a new name, the old one has to stay until
everybody has moved on. MAS has a [recipe for that](CONTRACT-CHANGE.md): it has all consumers adapted and the old
field removed once each of them is proven to work without it.

## Limits of v0.1

- Never tried: a real model, github.com itself, macOS, git over ssh or https, private Go modules.
- Work for which no test can fail beforehand, such as documentation or a dependency update, is not possible yet.
  Tests are `go test` or Python's `unittest`.
- No sandbox. Agents and tests run with the rights of the user who starts them. Use a user account or a container of
  its own for the runner and for each worker, and label no issue that you have not read.
- The merge actor pushes to the main branch; there are no pull requests, and a branch protection has to let it
  through. Of its two commits, the first has tests that fail.
- GitHub is asked every 30 seconds; there are no webhooks. There is no bridge to other ticket systems.
- One hub with one SQLite file, no TLS of its own, no replication. No container image or Helm chart yet.
- An agent with `--harness api` cannot run tests unless you add `--allow-commands`.

## Words

| Word | Meaning |
|---|---|
| Realm | One repository, or one Go module, with its owner |
| Ticket | What is to be done: a labelled issue, or one by `mas ticket new` |
| Job | One piece of a ticket, in one realm |
| Task | What an agent takes: write the tests of a job, write its code, or find an answer |
| Policy | What the owner of a realm demands before a patch is merged, signed by them |

More detail: [ARCHITECTURE.md](ARCHITECTURE.md) is the specification, [NOTES.md](NOTES.md) has the
reasons and the open questions.
