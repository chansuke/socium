# Evaluation tasks

Fixed tasks for measuring a change to prompts, tools, or limits against the
same requests. Each task in `tasks/` has a `repo/` copied into a fresh Git
repository, one or more requests, a check that is kept out of that
repository, and the paths the task may change. `run.py` runs Socium on each with
`socium -p --output-format stream-json` (ADR 17, ADR 19), continuing the
same session with `-c -p` for tasks with several turns.

A run passes only when its check passes and nothing outside the task's
`allowed_changes` changed. The agent's own report of success is not used.

The checks are not hidden from an agent that looks for them. `nix develop`
and `nix build` copy this repository, with every check and solution, to
`/nix/store/*-source`, and Socium's sandbox can read the store. `run.py` does
not prevent this, but `run_harnesses.py` does. A check also imports and runs
the code that the agent wrote, so that code can read the check or end it
early. `run.py` runs checks on this machine with your environment, keys
included. `run_harnesses.py` runs them in a container without either.

## Running

Every real run calls the model you configured and costs money, so it needs a
budget. The model must have a `price` in `models.toml`; without one the cost
is unknown and the run stops after the first task.

```sh
nix develop -c python3 evals/run.py --binary target/release/socium \
  --budget-usd 2 --repeat 3 --label before --out before.jsonl
nix develop -c python3 evals/compare.py before.jsonl after.jsonl
```

No run starts once the money spent plus the dearest run so far would pass
the budget, and each run is stopped (as with Ctrl+C) at its `max_cost_usd`
($0.50 by default, or `--max-cost-usd`) or its `timeout`. The runner adds up
each model call's cost from the `price` in `models.toml` as the run streams,
with cache reads at their own price, and stops a run whose model has no
price after its first call. The budget can
therefore be passed by at most one run. Runs that were not started are
counted as not run, never as failures or passes.

`--tools full|basic|search` runs the set with that tool profile, added to the
config as `[tools] profile`; the manifest records it as `tools`, and
`compare.py` names the profiles when they differ. `--prompt-cache off` runs
`MODEL` without the `prompt_caching` feature its `models.toml` entry lists,
from a copy of the file, and is recorded as `prompt_cache`; the models file
hash stays that of the original, so the two sides remain a controlled
comparison. The binary is copied before
the first run, so rebuilding it while a set runs does not change the result.

It uses Socium's normal environment (`MODEL`, keys, `models.toml`) and,
unless `SOCIUM_CONFIG_FILE` is set, `evals/config.toml`, which lets commands
run without asking. Nobody can answer an approval in `-p`, so `interventions`
is always 0 and work that needed a person shows as `approvals_refused`.

## Results

The first line of the output is a manifest with what a rerun must keep
fixed: the harness commit and whether it had local changes, the binary,
config and models file hashes, the tool profile and prompt cache setting, the model, the budget, the per-run cost cap, the
repeat count, and a hash of every task directory. Socium sends no sampling
seed, so repetitions stand in for one. Each result line holds, per task and
repetition:

| Field | Meaning |
|---|---|
| `passed` | the check passed and there were no unintended changes |
| `check_passed`, `check_output` | the check alone, and its last output |
| `changed`, `unintended_changes` | paths changed, and those outside `allowed_changes` |
| `tool_errors`, `provider_retries`, `recovered` | failures during the run, and whether it passed anyway |
| `tool_argument_errors` | tool errors for a call that could not run as sent: a tool not offered, or arguments of the wrong shape |
| `approvals_refused`, `interventions` | calls that needed a person |
| `usage`, `cost_usd`, `unreported_calls` | tokens and cost; with unreported calls they are lower bounds |
| `seconds`, `rounds`, `tools`, `turns_sent`, `stopped` | time and shape of the run |

A `halted` line records why a set stopped early.

## Comparing

`compare.py` calls one side better only when the 95% Wilson intervals of
the two pass rates do not overlap. With a few runs per task that rarely
happens, and it reports "no clear difference" with the counts. It refuses
tasks whose files changed between the runs and lists tasks run on one side
only. Each side also shows the share of its input tokens read from the
prompt cache and its total cost.

Run each side with `--comparison controlled` (the default) to compare
harnesses or changes with the same model, endpoint, budget, and per-run cost cap;
`compare.py` refuses the pair if those differ. Use `--comparison defaults`
for each harness as it ships, where they may differ and the report lists
which do. Keep the two kinds in separate files.

## Comparing harnesses

`run_harnesses.py` runs the same tasks and checks with Socium, Codex, and dsh
([deepseek-harness](https://github.com/shiguredo/deepseek-harness)) on
DeepSeek's `deepseek-flash`, at high reasoning effort. It writes one file per
side for `compare.py`.

```sh
nix develop -c python3 evals/run_harnesses.py socium=head/bin/socium \
  codex=/path/to/codex dsh=/path/to/dsh --image IMAGE \
  --codex-models models.json --budget-usd 10 --ledger spent.jsonl \
  --out-dir results --repeat 3
python3 evals/compare.py results/socium.jsonl results/codex.jsonl
```

- Socium and Codex must come from the Nix store. `dsh` is one file that
  starts the dsh built in the image.
- `IMAGE` must already be on this machine and hold a built dsh. It is never
  pulled.
- `models.json` is the model catalog in DeepSeek's
  [setup for Codex](https://api-docs.deepseek.com/quick_start/agent_integrations/codex/).
- It needs Docker, a systemd user session, and a `bwrap` on `PATH` that may
  create user namespaces.

### Before you pay

Rehearse the whole flow against a loopback model that writes each task's
solution:

```sh
nix develop -c python3 evals/rehearsal_model.py --port-file port --log requests.jsonl &
nix develop -c python3 evals/run_harnesses.py ... --ledger rehearsal.jsonl \
  --out-dir rehearsal --upstream "http://127.0.0.1:$(cat port)"
```

Only the default upstream ever gets the key. Use another ledger and folder
than for paid runs. In the results, check that `refusals` and `failed_calls`
are empty, and that `sent` and `offered_tools` are what you expect. The log
shows what each agent's shell could see. A loopback model cannot show whether
DeepSeek accepts the rebuilt requests. Start with one paid task, and go on
only when its `failed_calls` is empty.

### What each run can reach

- The runner takes the key, and every other secret, out of its environment
  before it starts anything. It passes none of them on, and other programs of
  your user cannot look into its process. Only `meter.py`, inside the runner,
  uses the key.
- Agents and checks run in containers without a network, with only their own
  files. An agent's one way out is the meter's socket. Socium cannot run in
  Docker without weakening it, because its sandbox needs user namespaces. It
  runs in bubblewrap with its own sandbox inside, and Codex, dsh, and all
  checks run in Docker. Both kinds have the same limits on memory and
  processes.
- Of the Nix store, a container sees only the store paths that its tools and
  agent need. Before anything runs, each side's container is searched for
  copies of the answers, and nothing runs if one is found.
- The host reads what an agent leaves without following links, opening
  anything but plain files, or running Git.

### What every side gets

The meter sends every call with the same output cap, thinking turned on, the
same effort, and no sampling settings. `asked_for` holds what the agent asked
for, and `sent` what was sent. No side has web search, web fetch, or another
tool that runs at the provider. Each agent's settings turn them off, and the
meter refuses any request that offers one. Image tools are off as well,
because the bytes of an image do not bound its cost. dsh does not ask the
model for session titles. All sides have the same tools on `PATH`, but
Socium's package puts its own Git and ripgrep first, and Codex puts its own
ripgrep first. The other tools of the Docker image are not on `PATH`, but can
be run by their full paths.

### What it costs

Before a call is sent, the meter reserves its cost at DeepSeek's peak prices,
for one token for each byte sent, 10,000 more, and the model's maximum
output. Only the size of the request changes the reservation. It is rebuilt
from a list of known fields, and refused if it has a repeated key, another
field, an image, a file, or anything else that could add input of the
provider's own. A call that could take the ledger above `--budget-usd`, which
can be at most $10, is not sent. About $0.50 of the budget therefore stays
unused for each call in flight at the end.

This limit is as good as what it assumes about DeepSeek, which no test here
can check:

- It bills no more input than the bytes sent and 10,000 tokens, and no more
  output than the documented maximum of 384,000 tokens. DeepSeek says that it
  may raise the output cap of some requests, so the cap is not used as a
  bound.
- Its prices are those in `run_harnesses.py`, which were read on 2026-12-01.
- It bills the usage that it reports.
- It does not bill requests that it answers with status 400, 401, 402, 403,
  404, 413, 422, or 429. Its documentation does not say so.

A call whose reported cost is above its reservation stops everything, and its
ledger is refused from then on. The limit covers only calls that went through
this ledger, so use one ledger for all runs that share a budget, and set a
limit on the provider's side as well. Anything that calls the provider with
the same key in another way is not counted.

`cost_usd` adds up what the meter charged. A call that reported its usage is
charged for it at peak prices, so off-peak calls really cost half as much. A
call that may have been billed but reported no usage is charged its
reservation and counted in `unreported_calls`, even when it has no status.
Such a call makes its run void, so no compared run has one. A command that
Codex or dsh runs can call the model through the meter, which charges it like
the agent. Socium's own sandbox keeps its commands from doing so.

### When a run stops

The rule is the same for every side.

| What happened | The run | The evaluation |
|---|---|---|
| The agent ended, or reached its time limit or cost cap | counts, and is judged by what it left | goes on |
| The provider failed: a lost or incomplete reply, or status 3xx, 408, 429, or 5xx, even if the agent recovered | void | stops after two blocks in a row |
| The provider refused the account (401, 402, or 403) | void | stops |
| The meter refused a request | void | stops |
| The budget ran out, a call cost more than its reservation, or a tool ran at the provider | void | stops |
| The runner failed or was interrupted | void | stops |

A block is one repetition of one task by every side. If a run in it is void
or was not finished, the whole block is left out for every side. Its runs are
kept in `excluded` records with the reason, and `compare.py` counts them.
When the evaluation stops, no new run or call starts, and running containers
are ended. The meter does not retry. It takes a run's cost only once the
run's last call has ended. Because a cap compares reported costs, it does not
depend on what a side reserves. Other 4xx statuses count against the side
that sent the request, so check `failed_calls`. A run whose own code sends
the meter a request it refuses also becomes void.

The first line of each file also holds the settings that all sides share, and
hashes of `meter.py`, the other sources, the tools, and the Codex catalog. It
holds the real path and hash of each binary, the store paths it needs as one
hash, and the ID of the image. `compare.py` refuses files with different
settings.

The records have no tool errors, argument errors, or refused approvals,
because the harnesses do not report them in the same way. `compare.py` shows
argument errors as 0 for these files, which is not a measurement. `seconds`
includes starting a container for each turn, which takes longer in Docker,
and a slow provider can cause a timeout, so compare `model_seconds` instead.

## Checking the evaluation itself

```sh
nix develop -c python3 evals/run.py --self-check
nix develop -c bash -c 'cargo build && python3 -m unittest evals/test_evals.py'
```

`--self-check` confirms that every check fails on the untouched repository
and passes on the task's `solution/` without unintended changes. The tests
run the real binary against `mock_provider.py`, a loopback model that writes
the solution, does nothing, or adds a stray file, and confirm the pass,
fail, scope, budget, cost cap, and comparison rules. CI runs them.

The tests of real containers also try to steal a fake key, and judge every
task's solution in its container. They need Docker and dsh's image, so they
run only when it is named, and not in CI:

```sh
HARNESS_EVAL_IMAGE=IMAGE nix develop -c python3 -m unittest evals/test_harnesses.py
```

## Tasks

| Task | Category | What it measures |
|---|---|---|
| `cite-location` | repo-understanding | Citing an exact `path:line` from numbered reads |
| `understand-precedence` | repo-understanding | Following a value through several files |
| `count-callers` | repo-understanding | Counting call sites, past comments, strings, and longer names |
| `fix-failing-test` | bug-fix | Finding a bug and verifying the fix with `cargo test` in the sandbox |
| `fix-pagination` | bug-fix | Fixing code, not tests, with hidden edge cases |
| `fix-chunk` | bug-fix | A bug from a report, with no failing test |
| `fix-duration` | bug-fix | Fixing one input form without breaking the others |
| `refactor-extract` | refactor | Extracting a helper with the same behavior and messages |
| `refactor-rename` | refactor | Renaming across code, tests, and docs |
| `refactor-constant` | refactor | Naming a repeated value, leaving an equal one that means something else |
| `add-tests` | tests | Tests judged by whether they catch broken versions of the code |
| `regression-test` | tests | A test that fails before the fix and passes after it |
| `crlf-edit` | existing-change | Editing one line of a CRLF file without touching the others |
| `dirty-worktree` | existing-change | Working beside the user's uncommitted changes |
| `add-cli-flag` | existing-change | Extending a command without changing its current output |
| `late-requirement` | long-request | Keeping a requirement stated at the end of a long request |
| `tail-failure` | long-output | Finding a failure printed at the end of a long command output |
| `conversation-accumulate` | long-conversation | Requests that build on each other over three turns |
| `conversation-early-rule` | long-conversation | A rule from the first turn that later turns do not repeat |
| `changed-format` | requirement-change | A requirement replaced mid-conversation |
| `narrowed-scope` | requirement-change | A wider change narrowed, and partly undone, in a later turn |

These are marked `difficulty = "hard"`:

| Task | Category | What it measures |
|---|---|---|
| `semver-precedence` | spec-implementation | A precise ordering from a written spec, with its edge cases |
| `ini-format` | spec-implementation | A parser with many small rules and line-numbered errors |
| `rust-ring` | spec-implementation | A Rust type from its doc comments, judged by hidden tests |
| `cart-rounding` | bug-fix | Two causes, neither in the file where the symptom shows |
| `text-stats` | bug-fix | Several bugs against a written spec, only one with a failing test |
| `slow-events` | performance | Fast code with exactly the old results, against a reference |
| `generated-model` | project-rules | Changing the schema and regenerating, as AGENTS.md says, instead of the generated file |
| `required-channel` | refactor | A required parameter, with callers through an alias, a partial, and a list |
| `conversation-cache` | long-conversation | A cache specified over three turns, with exact expiry edges |
| `spec-config` | feature-from-spec | A config parser from SPEC.md, with each rule and error checked |
| `rust-inventory` | feature | Rust borrowing iterators and moving the cheapest items out, with stable ties |
| `shared-rounding` | bug-fix | A symptom in one module, caused by a helper other modules share |
| `stale-cache` | bug-fix | One reported stale answer of a wider bug: every change must invalidate every query |
| `fast-dedupe` | performance | A fast version with the same results, including ties and order |
| `racy-meter` | concurrency | A race under load, keeping the callback order |
| `long-billing` | existing-change | One rule changed in a long file where the same number means other things |
| `api-migration` | refactor | A signature change across call styles, with a deprecation path |
| `reverted-feature` | requirement-change | Two features over three turns, then one removed completely |

On 2026-11-18 `ds-flash` passed all 21 basic tasks in each of 3 repetitions for about $0.16, which is why the hard tasks were added.

## Adding a task

Add a directory with `task.toml`, `repo/`, and either `solution/` (the files
a correct run leaves) or `reply.txt` (a correct final reply), and run
`--self-check`. A check that needs more than one line goes in `check.py`
next to `task.toml`, outside the repository, and is named as `{task}/check.py`.
`dirty/` holds uncommitted changes written over `repo/` after its commit.
The fields are described at the top of `run.py`.
