# Demo fixture in Go: the rename `qty` -> `quantity` in a custom resource

The scenario of `../fixtures` in the world of Kubernetes controllers. Service a is an operator
that owns the custom resource `Item`; b, c and d are controllers that read items. In a new
version of a, the field `spec.qty` is called `spec.quantity`. The demo turns each `service-*`
directory into its own git repository.

There is no Kubernetes in it. Everything is reduced to what the rename touches, and uses the
standard library only: `api/v1` has the resource's Go types without `k8s.io/apimachinery`,
the package `inventory` hands out items from a table where a client would ask the API server,
and the controllers are the functions that a reconciler would call. Types, JSON, build and
module behave as they do in the real thing.

| Path | What it is |
|---|---|
| `service-a/` | provider, module `example.com/inventory-operator`, at contract digest d0. The contract is `config/crd/items.yaml`, the definition of the resource. `cmd/items` prints the items as JSON |
| `service-b/` | consumer: stock report (sums the stock); uses the Go type |
| `service-c/` | consumer: reorder check (items below a threshold); goes by the JSON, as with unstructured objects |
| `service-d/` | consumer: label printer (`<name> x<stock>`); uses the Go type, also in a command that has no tests |
| `kits/inventory-v1/` | provider kit, old shape (`qty`) |
| `kits/inventory-v2/` | provider kit, new shape (`quantity`); with the old path off, `qty` must be absent, otherwise it must be the same number |
| `kits/inventory-qty-removed/` | provider kit for the contract step: `qty` is gone from the Go type, the JSON and the definition of the resource |
| `agents/` | scripted stand-ins for coding agents, run with cwd = target checkout; they need sh, sed and cat |
| `check.sh` | asserts the truth table below |

Tests in Go are next to the code: all `*_test.go` files are a service's tests. A kit has its
test files with their paths in the provider's module, in a package of their own, and takes the
place of the provider's own `*_test.go` files.

Provider kits and the provider's own tests run in its checkout:

    MAS_OLD_PATH=on go test ./...
    MAS_OLD_PATH=off go test -tags=mas_old_path_off ./...

A consumer's `go.mod` requires a version of the provider that cannot be downloaded from
anywhere, so a consumer does not build by itself. (In a repository where it does, the runner
also tests that it still does after the patch.) Its tests are run with a copy of `go.mod` in
which the provider's module is replaced:

    cp go.mod /tmp/go.mod
    echo "replace example.com/inventory-operator => <provider checkout>" >> /tmp/go.mod
    go test -modfile=/tmp/go.mod -mod=mod ./...

Besides the tests in the files, a run in Go has two that are about the whole module,
`go build ./...` and `go vet ./...`: that it compiles, and that its tests do. That of a consumer
also has `go.mod takes from the provider: example.com/inventory-operator`. It passes as long as
the consumer uses the checkout, and not a copy of its own.

## The switch

`MAS_OLD_PATH=off` cannot take a field out of a struct while the program runs. So the build tag
`mas_old_path_off` goes with it, and in the expand phase a has the type twice:

| File | Build tag | Has |
|---|---|---|
| `api/v1/item_spec_old.go` | `!mas_old_path_off` | `Quantity` and `Qty`, which is deprecated |
| `api/v1/item_spec.go` | `mas_old_path_off` | `Quantity` |

The tag is for the provider only: its own tests and the kits are run with `-tags`, but a
consumer is built without it, as everybody else builds it. The go command is then given the
provider's files as they are with the tag (`-overlay`): the first one is not there, and the
second one has no constraint. So a consumer cannot look at the tag to pass.

The contract step deletes the first file and the build tag of the second one. The definition of
the resource knows no tags: it has both properties until then.

## What the provider's policy must require

As in `../fixtures`: v1 with the old path on for the expand step, qty-removed for the contract
step. Two things are different in Go:

- A consumer that uses the Go type does not compile without the field. All its tests fail then,
  and so does the build of its commands, which have no tests but break as well.
- A field that is declared but that nobody sets is 0, and nothing complains. Hence kit v2
  compares the two.

Agents: `a-expand.sh` (serve both fields, old one switchable), `a-contract.sh` (remove the old
field and the switch), `adapt.sh` (move a consumer to `quantity`), `bad-edit-tests.sh` (cheats
by editing the tests, so that they do not fail any more), `noop.sh`, `slow.sh [seconds]`.

## Truth table

| Subject | Tests | old on | old off |
|---|---|---|---|
| a@d0 | own, kit v1 | pass | (no switch) |
| a@d0 | kit v2, kit qty-removed | fail | (no switch) |
| b, c, d @base vs a@d0 | own | pass | (no switch) |
| a@expanded | own, kit v2 | pass | pass |
| a@expanded | kit v1 | pass | fail |
| a@expanded, also after a no-op or half-done contract step | kit qty-removed | **fail** | **fail** |
| a@expanded, but `Qty` is never set | kit v2 | **fail** | |
| b, c, d @base vs a@expanded | own | pass | **fail** (the control is red) |
| b, c, d @adapted vs a@expanded | own, unchanged | pass | pass |
| d @adapted except for its command vs a@expanded | own | | **fail** (does not compile) |
| a@contracted | own, kit v2, kit qty-removed | pass | pass |
| a@contracted | kit v1 | fail | fail |
| b, c, d @adapted vs a@contracted | own | pass | (no switch) |
| b, c, d @base vs a@contracted | own | fail | (no switch) |
| c @cheat vs a@expanded | edited tests | | pass |
| b, d @cheat vs a@expanded | edited tests | | fail (does not compile whatever the tests say) |
| b, c, d @cheat vs a@expanded | base tests overlaid | | **fail** |
