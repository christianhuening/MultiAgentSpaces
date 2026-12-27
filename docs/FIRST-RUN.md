# The first real run

One small repository, one issue, one person, one machine. Afterwards you know whether MAS works with a real model and with
github.com, which nobody has tried yet. Everything here was rehearsed with a local repository and scripts in place of
the agent; only the steps with GitHub and Claude are new.

**You need** Rust, git, python3, the `claude` CLI logged in with your account, and an ssh key that GitHub knows. Linux is
tested, macOS is not.

**Know before you start**

- The agent runs on your machine with your rights, without a sandbox. A user account or container of its own is safer.
- MAS pushes to `main` of the test repository without asking. Use a new repository, not one that matters.
- It uses your Claude subscription. The limits in step 4 are for each task, and a ticket has at least two: tests and code.
  Whether a subscription may be used for unattended work is up to the provider's terms.

## 1. Install

In your checkout of MultiAgentSpaces:

```sh
cargo install --locked --path crates/mas-cli
mas demo
```

The demo needs neither GitHub nor a model. If it runs to the end, go on.

## 2. Make the test repository

MAS does not use the logins of `gh` or of git's credential helpers, but ssh. This has to greet you by name, without asking
for a password:

```sh
ssh -T git@github.com
```

If your key has a passphrase, load it with `ssh-add` first.

Make an empty private repository `mas-first-run` on GitHub, without branch protection. Put your account in place of `OWNER`,
here and below:

```sh
git clone git@github.com:OWNER/mas-first-run.git
cd mas-first-run
git checkout -B main
mkdir tests
```

`durations.py`:

```python
"""Durations as people write them."""

UNITS = {"s": 1, "m": 60, "h": 3600}


def seconds(text):
    """The number of seconds that a text such as "90s" or "5m" means."""
    return int(text[:-1]) * UNITS[text[-1]]
```

`tests/test_durations.py`:

```python
import unittest

from durations import seconds


class Seconds(unittest.TestCase):
    def test_minutes(self):
        self.assertEqual(seconds("5m"), 300)
```

```sh
python3 -m unittest discover -s tests
git add . && git commit -m "Start" && git push -u origin main
```

## 3. Make a token and the label

On GitHub, under Settings, Developer settings, Fine-grained tokens: a token for **only this repository**, with **Issues: read and
write**. Read access to metadata comes with it. Let it expire after a few days.

In the repository, under Issues, Labels: make the labels `mas` and `mas-question`.

## 4. Set up the space

In a new directory outside any repository, as it will hold keys. `space.toml`:

```toml
space_id = "first-run"
trust_domain = "me"

[hub]
url = "http://127.0.0.1:7300"
listen = "127.0.0.1:7300"

[github]

[[people]]
name = "me"

[[realms]]
name = "durations"
owner = "me"
repo = "ssh://git@github.com/OWNER/mas-first-run.git"
```

```sh
mas init space.toml --out setup
mkdir -p ~/mas-offline && mv setup/root/root.json ~/mas-offline/
```

For a trial that is offline enough. Then limit what each task may use:

```sh
cat >> setup/people/me/agent.toml <<'END'

[worker]
max_wall_clock = "20m"
max_turns = 40
max_budget_usd = 2.0
END
```

On a subscription, the last one is an estimate at list prices, not a charge.

## 5. Start everything but the agent

`start.sh`, in the same directory:

```bash
#!/usr/bin/env bash
# Starts everything but the bridge and the worker. Ctrl-C stops it.
mkdir -p logs
pids=()
start() { local name=$1; shift; "$@" >"logs/$name.log" 2>&1 & pids+=($!); }
trap 'kill "${pids[@]}" 2>/dev/null; wait' EXIT
trap exit INT TERM

start hub mas serve --config setup/hub/server.toml
sleep 2
mas apply space.toml --dir setup || exit 1
start flow mas --profile setup/operator/flow.toml run flow
start runner mas --profile setup/runner/runner.toml run runner
start merge mas --profile setup/merge/durations/merge.toml run merge
echo "Running. The logs are in logs/. Ctrl-C stops everything."
wait
```

**Terminal 1:**

```sh
bash start.sh
```

**Terminal 2,** the bridge. The first line waits for you to paste the token, and shows nothing:

```sh
read -rs MAS_GITHUB_TOKEN && export MAS_GITHUB_TOKEN
mas --profile setup/bridge/bridge.toml doctor
mas --profile setup/bridge/bridge.toml run bridge
```

**Terminal 3,** the checks for the others. None of them starts a model:

```sh
mas --profile setup/runner/runner.toml doctor
mas --profile setup/merge/durations/merge.toml doctor
mas --profile setup/people/me/agent.toml doctor
```

Each has to end with `Everything is in place.` Go on only then.

## 6. The first ticket

Write an issue in the test repository:

> **Combined durations**
>
> `seconds("1h30m")` should be 5400. Any order of units is fine. A text that is no duration, such as `"abc"` or an empty one,
> should raise a `ValueError`.

Set the label `mas`. Within about 30 seconds a comment appears that says `waits for a free agent (tests)`.

Now let the agent do **one** task, in terminal 3. This is the first step that uses your subscription:

```sh
mas --profile setup/people/me/agent.toml run worker --harness claude --once
```

It ends by itself after this one attempt. See what became of it:

```sh
export MAS_PROFILE=setup/people/me/owner.toml
mas status
```

Once there is a line `code: round 1, nobody has the task`, the tests are accepted: run the worker command again. If the code is
right, the merge actor pushes two commits to `main`, and the bridge closes the issue. If it says `test:` or `code:` with a
`last failure`, the attempt failed, and the line says why. Running the worker again tries once more, and uses your subscription again.

## 7. Check the result

```sh
mas ledger OWNER/mas-first-run#1
mas evidence export OWNER/mas-first-run#1 -o proof.json
mas evidence verify proof.json --root setup/root.pub.json
```

It worked if

- the issue is closed and its comment says `Done.` with a commit,
- `main` has two new commits, one with tests and one with code,
- the last command says `VERIFIED: 1 merge`.

## 8. If you want more

Leave out `--once`, and the worker takes every task until you stop it with Ctrl-C. Worth trying next:

| Try | What should happen |
|---|---|
| An issue with the label `mas-question`: "Which units are supported?" | The answer comes as a comment. No commit. |
| An issue that leaves out something important | The agent asks. A comment says what it needs. |
| Ctrl-C in the worker while it works, then start it again | The task is taken up again. |
| Take the label off while an agent works | The agent is stopped, and nothing is merged. |

## If something goes wrong

| What you see | What to do |
|---|---|
| `doctor` cannot fetch the repository | `ssh -T git@github.com` in the same terminal has to work without a question. |
| No comment on the issue | Look at terminal 2. The label counts only if it is on an open issue and was set by somebody with at least the role triage. |
| The comment stays at `waits for a free agent` | No worker runs. With `--once` it does one task and ends. |
| It stays at `waits to be tested` | `logs/runner.log` and `logs/merge.log` |
| Nothing is pushed | `logs/merge.log`: the ssh key needs write access, and `main` no protection. |
| A comment says that a person is needed | It has the reason and the command. `mas problem list` shows the same. GitHub does not notify you of it, as the token is your own account's. |

**To stop:** take the label off, then Ctrl-C in all terminals. **To clean up:** delete the token on GitHub, the test
repository, the directory of the space and `~/mas-offline`.

## What is worth writing down

The output of the worker, the files in `logs/`, `mas ledger` and the issue's comments show nearly everything. The most interesting
questions are whether the agent keeps to test files in its first task, whether its report arrives, how much a ticket
uses, and whether every comment on GitHub makes sense to you. Keep `setup/` to yourself: it has keys and tokens.
