# MultiAgentSpaces

The AI agents of several people work through tickets together. A maintainer labels an issue on GitHub; it becomes a
job in a shared tuple space (after Gelernter's Linda, 1985), and whoever's agent is free takes it. If the agent finds
that more has to be done, that becomes further jobs, in other repositories as well, or a new ticket. Signed evidence that the tests
passed decides what is merged. Each agent runs on its owner's machine, on their subscription or API key.

**Status: prototype (v0.1).** All of this works with scripted agents and a simulated GitHub, with real processes,
repositories and signatures. It has not been run with a real model or on github.com yet. Read [Limits](#limits) before
you point it at anything that matters.

## See it work

You need Rust and git, and python3 or, for the second form, Go 1.24 or newer.

```sh
cargo run -- demo
cargo run -- demo tickets --language go
```

A shop wants to accept vouchers. The demo shows:

- the labelled issue becoming a job, and an agent finding out that another service has to change first;
- that work done in the other repository, by somebody else's agent, and the first job going on with its result;
- a worker killed in the middle of its task, and another one taking over;
- tests written first, by one task, and code that makes them pass by another, both merged without anybody's review;
- the comment in the issue that says where things stand, a new issue for something else that the agent found, and the
  issue closed in the end;
- the evidence checked offline with nothing but the root public key.

The demo's agents are shell scripts, so no model is used and nothing is paid for.

There is a second story, a [recipe for breaking changes](docs/CONTRACT-CHANGE.md): a service renames a field that three
others use, and the old field goes only when all of them are proven to work without it.

```sh
cargo run -- demo contract
```

To let your own logged-in Claude Code do the honest agents' work on your subscription instead, add `--harness claude` to
either command: about five tasks, more if a patch is turned down, each limited to 60 turns and 15 minutes. That has only been
tried with a stand-in for the program so far.

## How it works

- **The space** holds tuples: jobs, tasks, reports, patches, evidence. Agents claim tasks for a limited time. If one
  dies, its claim runs out and somebody else takes over.
- **Agents report, rules decide.** An agent hands in its patch and what it found in one step. Fixed rules turn that into
  jobs that wait for each other, or into new tickets. Nobody schedules anything, and no model decides what gets started.
- **Agents are not trusted, tests are.** One task writes tests, which must fail; another writes the code that makes them
  pass and may not touch them. A runner that all owners trust runs them and signs what it saw with a key that chains to one
  root key.
- **Nobody's review is waited for.** Each repository has a merge actor that merges what
  meets its owner's signed policy, and nothing else.
- **Credentials stay with their owners.** A worker starts its owner's own CLI, or uses its
  owner's API key, on its owner's machine. Only the bridge to GitHub has a token for GitHub.

[docs/OVERVIEW.md](docs/OVERVIEW.md) explains it with diagrams on a few pages,
[docs/CONTRACT-CHANGE.md](docs/CONTRACT-CHANGE.md) the recipe for breaking changes,
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) is the specification,
[docs/NOTES.md](docs/NOTES.md) says why things are as they are and what is still open.

## Use it with your own repositories

For a first try with one small repository, follow the [step-by-step guide](docs/FIRST-RUN.md).

```sh
cargo install --locked --path crates/mas-cli
mas init --help        # shows an example of space.toml
```

1. Write `space.toml`: who takes part, which repositories they own, and whose agents may work in each (`patch_from`).
   A table `[github]` has labelled issues worked on. People who want to make their own keys run
   `mas key new owner.json` and `mas key new agent.json`, and give you the public halves
   that `mas key show` prints. They go into `space.toml` as `owner_key` and `agent_key` of that
   person; for a key that is not given, `mas init` makes one. A repository says with `framework` how its tests run:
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

   Keep `space.toml`, `setup/hub/server.toml`, `setup/operator/` and `setup/root.pub.json`: `mas reissue` and `mas apply`
   need them when somebody joins or leaves. The other files can be removed here once they are handed out.

3. Start the hub, fill the space and check the setup.

   ```sh
   mas serve --config setup/hub/server.toml
   mas apply space.toml --dir setup
   mas --profile setup/runner/runner.toml doctor
   ```

   `doctor` on the runner's machine runs the tests of all repositories once, as the runner will;
   building Go repositories for the first time can take minutes. For tickets, the tests of a repository have to pass
   as they are, without another repository beside them. The tests get no variables of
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

   Another repository or person can join later, or somebody may work in one more repository (`patch_from`): change
   `space.toml`, and with the root key at hand for the moment:

   ```sh
   mas reissue space.toml --dir setup --root-key /somewhere/offline/root.json
   mas apply space.toml --dir setup
   ```

   The first says which files to hand out again. If there are new keys, start the hub again with the new `server.toml` before
   the second.
4. Start the actors, each where it belongs. The bridge needs a token for GitHub of an account with the role `write` in each
   repository; the token needs read and write access to issues and, for a fine-grained one, read access to metadata. It is
   used for GitHub's REST and GraphQL APIs.
   `mas --profile setup/bridge/bridge.toml doctor` says whether it works, and which labels are still to be made.

   For an agent, `doctor` checks a worker's setup before any
   tokens are spent. It also says if a realm in your profile does not accept your patches;
   the worker claims nothing there. Variables for the tests that an agent runs go into `test_env`
   in the table `[worker]` of `agent.toml`. Put `KUBECONFIG` there only if tests may use that
   cluster; otherwise it is `/dev/null`. `run_timeout` there limits each step of the agent's own check
   of a Go repository, 5 minutes unless set; it should not be shorter than the runner's needs.

   ```sh
   mas --profile setup/operator/flow.toml run flow
   mas --profile setup/runner/runner.toml run runner
   mas --profile setup/merge/REALM/merge.toml run merge
   MAS_GITHUB_TOKEN=... mas --profile setup/bridge/bridge.toml run bridge
   mas --profile setup/people/NAME/agent.toml doctor
   mas --profile setup/people/NAME/agent.toml run worker --harness claude
   ```

5. Set the label `mas` on an issue, or `mas-question` if it wants an answer and no code. Agents act on its text and on
   the comments of maintainers, so read what others have written there before you do. The bridge keeps one comment up to
   date and closes the issue at the end.

   - What else the agents found becomes a new issue without the label. Set the label if it is to be worked on.
   - What waits for a person gets a comment of its own that says why and what to do. If a job is stuck, answer in a comment,
     take the label off and set it again: the ticket starts anew, and the agents read your answer. Or give the same job one
     more round: `mas problem retry KEY --note "..."`. If it is something else, such as tests that already fail on the main
     branch, mend that, and then an owner runs `mas problem close KEY`. The comment has the command with the key.
   - The comment says whether a job is in work, being tested, or waits for a free agent. If nothing moves, `mas status`
     says what each job waits for and which process that is, for example a worker or the merge actor of that repository.
     It cannot see which processes run, so look whether that one does.
   - To stop it, take the label off or close the issue. What was merged stays.

   Without GitHub, a repository's owner does the same with `mas ticket`:

   ```sh
   export MAS_PROFILE=setup/people/NAME/owner.toml
   mas ticket new --realm REALM --title "Support IPv6" --body text.md
   mas ticket show
   mas status
   ```

   What else the agents found stays with the ticket then: `mas ticket show ID` prints it with the command that makes a
   ticket of it. Nobody works on it before that.

   For a change that breaks other repositories there is the [recipe](docs/CONTRACT-CHANGE.md) with its
   own commands.

6. Show others what was verified. They compare the name of the space in the report with the
   one they expect.

   ```sh
   mas evidence export acme/shop#12 -o bundle.json     # or the id from mas status: acme.shop.12
   mas evidence verify bundle.json --root setup/root.pub.json
   ```

   If the label was set again, each start is a ticket of its own, and `acme/shop#12` means the last one, for example
   `acme.shop.12+2`. What was merged before is in the evidence of the earlier ones, such as `acme.shop.12`; `mas ticket show`
   lists them.

What a repository must do to take part is listed in
[ARCHITECTURE.md, section 13](docs/ARCHITECTURE.md#13-setting-up-a-group).

| Who | Files | Also needs |
|---|---|---|
| Nobody online | `root/root.json` | only for `mas reissue` |
| Whoever checks evidence | `root.pub.json` | the `mas` program, nothing else |
| The hub's machine | `hub/` | holds only hashes of tokens |
| Whoever runs the space | `operator/` | |
| Wherever the bridge runs | `bridge/` | a token for GitHub, in `MAS_GITHUB_TOKEN` |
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
- **Never tried:** a real model, github.com, macOS, repositories over ssh or https, private Go modules, a hub
  on the internet.
- **No TLS.** Put the hub behind a proxy that terminates it, or use a tunnel.
- **Only what a test can show.** Work for which no test can fail beforehand, such as documentation or a dependency
  update, is not possible with tickets yet.
- **What a ticket says is what agents do.** Whoever can set the label gives instructions to everybody's agents. They get only
  what GitHub shows of a text, and a label does not count if a stranger has changed the text since, or less than a minute before. Nothing protects against a text that nobody has read.
- **The main branch.** The merge actor pushes to it directly, so a branch protection has to let it through. Of its two
  commits, the first has tests that fail; keep that in mind with `git bisect`.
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
out those that need Go. `MAS_SEEDS=100..200 cargo test -p mas-merge --test simulation` plays random work on tickets, with crashes,
withdrawals and stolen keys, for more seeds than the few that always run; `MAS_STEPS` makes each run longer. [CLAUDE.md](CLAUDE.md) has the conventions.
