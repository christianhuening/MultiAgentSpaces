# Changing something that several repositories share

This is a recipe that MAS has beside its [work on tickets](OVERVIEW.md), for one case: a change that breaks
others. Say `openmcp-operator` renames a field in `ClusterSpec`, and `platform-service-dns` and
`platform-service-gateway` use it and belong to other people. The owner of the operator describes the change once, with tests
for it. Agents then adapt the consumers, tests prove each adaptation, and the old field is removed when
the last consumer is proven to work without it.

To see it, with scripted agents and four repositories:

```sh
cargo run -- demo contract --language go
```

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

Every patch takes the same way as one for a ticket: the merge actor asks for test runs, the runner signs
what came out, and the merge actor pushes to the main branch or sends the task back with the reason, three rounds at most.

The removal is one `step` in the space with the condition "no consumer is unproven, no question and no problem
is open". Nobody schedules it.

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

## Proposing one

The provider's owner writes down the contract as it is after step 2, with the old and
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

`mas status clusters` shows where the change stands and what it waits for. Afterwards
`mas evidence export clusters -o proof.json` writes the proof to a file, as for a ticket.

### Details

A kit is a directory with
the `test*.py` files directly in it, which import your code from `MAS_FIXTURE_DIR`; the directories
`demo/fixtures/kits/*/tests` are examples. `new`: the new behaviour is there, and with `MAS_OLD_PATH=off` the old one is
not. `old`: the old behaviour is there. `gone`: it is gone even with `MAS_OLD_PATH=on`.

For Go a kit has `*_test.go` files and `testdata` directories only and is laid out like the
module: `kits/new/prices/price_test.go` becomes `prices/price_test.go`. The build tag
`mas_old_path_off` stands beside `MAS_OLD_PATH=off` for what only the compiler can leave out; it
is for the provider's code and kits, not for consumers.
`mas kit publish --help` has the details, `demo/fixtures-go/kits` has examples.

See from what `mas kit publish` prints that a kit fails for the reason you mean. A change pins
its kits: a wrong one cannot be exchanged and blocks the contract.

If your own tests expect the old behaviour, take that out by hand after the first patch
has merged. If `mas status` names an open problem, `mas problem list` says what to do;
closing a problem does not put its task out again, `mas problem retry` does.
`mas delegate` lets a colleague's agent do an absent owner's work; for a consumer in Go it has
to allow `go.mod`, `go.sum` and, if there is one, `vendor/**` as well.

No agent may change tests or their data. In Go a consumer's test that names what is to go stops
compiling. If the test can do without that name, its owner best changes it before the proposal.
For a renamed field that is not possible, as the new one is not there yet: wait for the provider's
first patch to merge. The problem `tests-use-what-is-gone` then names the lines: raise the
provider's version in `go.mod` to the commit it says, change the test, push, and close it. If
nothing but tests used the old, there is no work left for an agent; the problem then says how to
withdraw the dependency until the change is finished. Old test data in YAML or JSON is only
noticed when two patches have failed.

A consumer's `go.mod` has to end up with a version of the provider that its code *and* its tests
work with. The agent raises it to the commit of the provider's first patch, so whoever runs
agents or the runner must be able to download that commit as a module version.

A repository that joins after the removal of a change has merged takes part from the next change on.

## Where people come in

When MAS cannot go on it opens a *problem* that says what is wrong and what to do. While it is open, nothing
is merged for that contract, not even for other consumers, unless only the runner is in trouble.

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

## When it fits

| Good fit | Poor fit |
|---|---|
| One provider, several consumers, different owners | Everything in one repository: use a ticket |
| A change that breaks consumers | A change that nobody consumes: it cannot be finished yet |
| Repositories with tests that reach what changes | Repositories without such tests |

## Words

| Word | Meaning |
|---|---|
| Contract | What a provider promises its consumers, such as a custom resource definition |
| Provider, consumer | The realm that owns a contract, and those that use it |
| Kit | A set of tests that is published with a change |

## Limits

- A consumer that does not declare its dependency is not noticed. One whose tests pass with the
  new version as they are cannot be proven: it costs one agent run, and then a person has to
  find out which of three causes it has, which the problem lists. A breaking change without any consumer cannot be finished.
- A push to a main branch while a patch is being judged discards that patch; the task goes out again.
