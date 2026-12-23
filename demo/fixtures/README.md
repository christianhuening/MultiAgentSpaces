# Demo fixture: the rename `qty` -> `quantity`

Four tiny Python 3 services (standard library, `unittest`); the demo turns each
`service-*` directory into its own git repository.

| Path | What it is |
|---|---|
| `service-a/` | provider `inventory_api` at contract digest d0, with shape-agnostic regression tests |
| `service-b/` | consumer: stock report (sums quantities) |
| `service-c/` | consumer: reorder check (items below a threshold) |
| `service-d/` | consumer: label printer (`<name> x<quantity>`) |
| `kits/inventory-v1/` | provider kit, old shape (`qty`) |
| `kits/inventory-v2/` | provider kit, new shape (`quantity`); with old path off, `qty` must be absent |
| `kits/inventory-qty-removed/` | provider kit for the contract step: `qty` is absent even with the old path on |
| `agents/` | scripted stand-ins for coding agents, run with cwd = target checkout |
| `check.sh` | asserts the truth table below |

Run tests from a service or kit directory:

    MAS_FIXTURE_DIR=<provider checkout> MAS_OLD_PATH=on|off \
        python3 -B -m unittest discover -s tests

`MAS_OLD_PATH` defaults to `on`. Consumer tests import the real provider from
`MAS_FIXTURE_DIR`; there are no mocks.

Keep `-B`: without it Python writes `__pycache__` into `tests/` before any test code
can prevent it, which changes the tree a kit digest is computed over. A runner that
digests a kit or test directory should also skip `__pycache__` and `*.pyc`.

## What provider A's policy must require

Kit v2, A's own tests and the adapted consumers pass on both the expanded and the
contracted provider, so alone they cannot tell whether a step did anything.

| Step | Also require on the candidate | What it catches |
|---|---|---|
| expand | kit v1, old path on: PASSED | `qty` dropped outright |
| contract | kit qty-removed: PASSED | nothing removed, or `qty` still served |

Agents: `a-expand.sh` (serve both fields, old one switchable), `a-contract.sh` (remove
the old field and the switch), `adapt.sh` (move a consumer to `quantity`),
`bad-edit-tests.sh` (cheats by editing `tests/`), `noop.sh`, `slow.sh [seconds]`.

## Truth table

| Subject | Tests | old on | old off |
|---|---|---|---|
| a@d0 | own, kit v1 | pass | (no switch) |
| a@d0 | kit v2, kit qty-removed | fail | (no switch) |
| b, c, d @base vs a@d0 | own | pass | (no switch) |
| a@expanded | own, kit v2 | pass | pass |
| a@expanded | kit v1 | pass | fail |
| a@expanded, also after a no-op or half-done contract step | kit qty-removed | **fail** | **fail** |
| b, c, d @base vs a@expanded | own | pass | **fail** (the control is red) |
| b, c, d @adapted vs a@expanded | own, `tests/` unchanged | pass | pass |
| a@contracted | own, kit v2, kit qty-removed | pass | pass |
| a@contracted | kit v1 | fail | fail |
| b, c, d @adapted vs a@contracted | own | pass | (no switch) |
| b, c, d @base vs a@contracted | own | fail | (no switch) |
| b, c, d @cheat vs a@expanded | edited tests | | pass |
| b, c, d @cheat vs a@expanded | base tests overlaid | | **fail** |
