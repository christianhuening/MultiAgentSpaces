# MultiAgentSpaces

People who own different repositories change something they share, together. Each person's
own coding agent works in that person's repositories, on that person's subscription or API
key. A shared tuple space (after Gelernter's Linda, 1985) organises the work and carries
signed evidence that the tests passed.

**Status: prototype (v0.1).** The whole flow works with scripted agents, over HTTP, with
real processes, repositories and signatures. It has not been run with a real model yet.
Read [Limits](#limits) before you point it at anything that matters.

## See it work

You need Rust and git, and python3 or, for the second form, Go 1.24 or newer.

```sh
cargo run -- demo
cargo run -- demo --language go
```

After the build this takes about 20 seconds, in Go up to a minute or two. Service A renames a
field in its API; services B, C and D consume it; four people own the four repositories. In Go,
A is a Kubernetes operator that owns a custom resource, and the others are controllers that read
it, reduced to what the change touches; no cluster is needed. The demo shows:

- the change fanning out to the consumers, and the old field being removed only when all of
  them are proven, without anybody scheduling it;
- a worker killed in the middle of its task, and another one taking over;
- an agent that edits the tests instead of the code, and is turned down;
- an absent owner whose work is done by a colleague's agent, on the colleague's account;
- the hub killed and restarted without losing anything;
- the evidence checked offline with nothing but the root public key.

The demo's agents are shell scripts, so no model is used and nothing is paid for. To let
your own logged-in Claude Code do the honest agents' work on your subscription instead
(about five tasks, each limited to 60 turns and 15 minutes):

```sh
cargo run -- demo --harness claude
```

## How it works

- **The space** holds tuples: tasks, obligations, patches, evidence. Agents claim tasks for
  a limited time. If one dies, its claim runs out and somebody else takes over.
- **Blocking instead of scheduling.** The removal of the old API is one step that waits for
  "no consumer is unproven, no question is open". It becomes possible when that is true.
- **Agents are not trusted, tests are.** An agent only offers a patch. A runner that all
  owners trust runs the repository's own tests, taken from before the patch: they must fail
  without the patch and pass with it. It signs what it saw with a key that chains to one
  root key.
- **Nobody's review is waited for.** Each repository has a merge actor that merges what
  meets its owner's signed policy, and nothing else.
- **Credentials stay with their owners.** A worker starts its owner's own CLI, or uses its
  owner's API key, on its owner's machine.

[docs/OVERVIEW.md](docs/OVERVIEW.md) explains it with diagrams on a few pages,
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) is the specification,
[docs/NOTES.md](docs/NOTES.md) says why things are as they are and what is still open.

## Use it with your own repositories

```sh
cargo install --locked --path crates/mas-cli
mas init --help        # shows an example of space.toml
```

1. Write `space.toml`: who takes part, which repositories they own, who provides and who
   consumes which contract. People who want to make their own keys run
   `mas key new owner.json` and `mas key new agent.json`, and give you the public halves
   that `mas key show` prints. A repository says with `framework` how its tests run:
   `python-unittest`, the default, or `go-test`. For Go, `test_dir` is the directory of
   `go.mod`, the root unless set, and
   `go = { build_tags = ["TAG"], skip_packages = ["./test/e2e/..."] }` sets tags that every build
   has, and names packages whose tests are compiled but not run, such as those that need a
   cluster. A module of its own inside a repository needs a realm of its own; otherwise its
   tests are neither run nor protected. Repositories with submodules and symbolic links can take
   part; the directories of submodules are empty for the tests.
2. Make the setup and take the root key offline. `setup/HANDOUT.txt` says who gets which file.

   ```sh
   mas init space.toml --out setup
   mv setup/root/root.json /somewhere/offline/
   ```

3. Start the hub, fill the space and check the setup.

   ```sh
   mas serve --config setup/hub/server.toml
   mas apply space.toml --dir setup
   mas --profile setup/runner/runner.toml doctor
   ```

   `doctor` on the runner's machine runs the tests of all repositories once, as the runner will;
   building Go repositories for the first time can take minutes. The tests get no variables of
   your shell. What they need, such as `KUBEBUILDER_ASSETS`, goes into `test_env` in the table
   `[runner]` of `runner.toml`, and `run_timeout` there limits a run. If a patch brings in a Go module
   that the runner cannot get, or needs a newer Go than the runner has, the runner waits
   `version_patience`, 30 minutes unless set, and then the patch is rejected. Give the runner access
   to your private modules before that. Keep
   `work_dir` or `TMPDIR` short: tests that put a Unix socket into `t.TempDir()` fail below a long
   path, and `doctor` warns.
   Owners whose files are not in `setup` run `mas --profile owner.toml apply space.toml`.
   The hub and the actors of step 4 run until you stop them; give each a terminal or a
   service.
4. Start the actors, each where it belongs. `doctor` checks a worker's setup before any
   tokens are spent. It also says if a realm in your profile does not accept your patches;
   the worker claims nothing there. Variables for the tests that an agent runs go into `test_env`
   in the table `[worker]` of `agent.toml`. Put `KUBECONFIG` there only if tests may use that
   cluster; otherwise it is `/dev/null`. `run_timeout` there limits each step of the agent's own check
   of a Go repository, 5 minutes unless set; it should not be shorter than the runner's needs.

   ```sh
   mas --profile setup/operator/flow.toml run flow
   mas --profile setup/runner/runner.toml run runner
   mas --profile setup/merge/REALM/merge.toml run merge
   mas --profile setup/people/NAME/agent.toml doctor
   mas --profile setup/people/NAME/agent.toml run worker --harness claude
   ```

5. As the provider, publish test kits and propose the change. A kit is a directory with
   `test*.py` files that import your code from `MAS_FIXTURE_DIR`; `demo/fixtures/kits` has
   examples. `new`: the new behaviour is there, and with `MAS_OLD_PATH=off` the old one is
   not. `old`: the old behaviour is there. `gone`: it is gone even with `MAS_OLD_PATH=on`.
   `new.json` describes the contract while both are served.

   For Go a kit has `*_test.go` files and `testdata` directories only and is laid out like the
   module: `kits/new/prices/price_test.go` becomes `prices/price_test.go`. The build tag
   `mas_old_path_off` stands beside `MAS_OLD_PATH=off` for what only the compiler can leave out; it
   is for the provider's code and kits, not for consumers.
   `mas kit publish --help` has the details, `demo/fixtures-go/kits` has examples.

   See from what `mas kit publish` prints that a kit fails for the reason you mean. A change pins
   its kits: a wrong one cannot be exchanged and blocks the contract.

   ```sh
   export MAS_PROFILE=setup/people/NAME/owner.toml
   mas kit publish kits/new  --realm REALM --name new  --role new-shape
   mas kit publish kits/old  --realm REALM --name old  --role old-shape
   mas kit publish kits/gone --realm REALM --name gone --role removal
   mas propose --contract CONTRACT --new new.json --place contract/new.json \
       --expand-kit new --expand-kit old --removal-kit gone --description "..."
   mas status CONTRACT
   ```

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

   Another repository can join later: enter it in `space.toml`, run `mas reissue`, start the hub again
   with the new `server.toml`, and run `mas apply`. If the removal of a change has merged by then, it
   takes part from the next change on.

6. Show others what was verified. They compare the name of the space in the report with the
   one they expect.

   ```sh
   mas evidence export CONTRACT -o bundle.json
   mas evidence verify bundle.json --root setup/root.pub.json
   ```

What a repository must do to take part is listed in
[ARCHITECTURE.md, section 13](docs/ARCHITECTURE.md#13-setting-up-a-group).

| Who | Files | Also needs |
|---|---|---|
| Nobody online | `root/root.json` | only for `mas reissue` |
| Whoever checks evidence | `root.pub.json` | the `mas` program, nothing else |
| The hub's machine | `hub/` | holds only hashes of tokens |
| Whoever runs the space | `operator/` | |
| A machine all owners trust | `runner/` | git, python3 or Go, read access to all repositories and to private Go modules |
| Whoever may push to a repository | `merge/REALM/` | push access; for a provider also read access to its consumers |
| Each person, as owner | `people/NAME/owner.*` | git, read access to their own repositories; python3 or Go to publish kits |
| Each person's own machine | `people/NAME/agent.*` | git, python3 or Go, read access, a logged-in agent CLI or an API key |

## Limits

- **No sandbox.** The runner executes everybody's code as its own user. Hostile code can
  reach the runner's key, and code under test can cheat the test framework it runs in. The
  evidence protects against mistakes, not against an attacker. Give the runner a container
  or a machine of its own, and work only with people you trust.
- **The same goes for each person's worker.** The agent runs your repository's tests against
  the provider's code, and may run python3, go and gofmt without asking, and with them any
  program, as you: beside your ssh keys, your logins and your signing key. Use a user account
  or a container of its own for it. The tests that MAS starts get an empty home directory, and
  `KUBECONFIG=/dev/null` keeps the agent from your current cluster by accident; one that looks for
  `~/.kube/config` itself still finds it.
  `mas kit publish` runs the kit's code on the owner's machine, too.
- **`--harness api` is limited.** The agent reads your repository and the provider's and edits
  yours, but it cannot run tests unless you add `--allow-commands`, which lets it run anything
  as you.
- **Cost.** `max_turns` is 100 with `--harness api` unless set; with `claude` there is no limit
  unless you set `max_turns` or `max_budget_usd` in the `[worker]` table of `agent.toml`.
- **Only Python's `unittest` and `go test`.** In Go a realm is one module. Files
  behind a build tag count only if `build_tags` names it. Go must be 1.24 or newer, and at least as
  new as the newest `go` line in the `go.mod` files of all repositories and their dependencies: no
  other toolchain is downloaded.
- **Never tried:** a real model, macOS, repositories over ssh or https, private Go modules, a hub
  on the internet.
- **No TLS.** Put the hub behind a proxy that terminates it, or use a tunnel.
- A consumer that does not declare its dependency is not noticed. One whose tests pass with the
  new version as they are cannot be proven: it costs one agent run, and then a person has to
  find out which of three causes it has, which the problem lists. A breaking change without any consumer cannot be finished.
- **Disk of the runner.** For a Go repository with a large `vendor/`, each new commit adds to Go's build
  cache: 1.2 GB and about a minute with one of 78 MB. Go removes what was not used for some days;
  `go clean -cache` empties it at once.
- One hub on one SQLite file; no replication.
- Whether a subscription may be used for unattended work is up to each provider's terms.
  API keys are the safe choice for that.

## Development

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The tests need python3 and Go, but no network and no model; `MAS_TEST_WITHOUT_GO=1` leaves
out those that need Go. [CLAUDE.md](CLAUDE.md) has the conventions.
