#!/usr/bin/env python3
"""Runs the tasks in evals/tasks with several coding agents on one model.

run.py measures changes to Socium. This compares Socium with Codex and dsh
(deepseek-harness) on the same tasks, judged by the same checks. It writes one
file per side, in run.py's record format, for compare.py.

The key. This program takes the provider's key out of its environment before
anything else, and gives it to nothing it starts. Agents, and the checks that
run their code, run in containers without a network or this machine's files
(containment.py). Their only way out is a socket to meter.py, which holds the
key. What an agent leaves is read without following links or running Git
(agent_tree.py).

Fairness. Every side has the same tools on PATH and the same limits. The meter
sends every call with the same output cap, thinking and effort, and records
what the agent asked for. No side has web search, web fetch, or any other tool
that runs at the provider: each agent's settings turn them off, and the meter
refuses a request that offers one. Image tools are off too, because the cost
of an image cannot be bounded. Before anything runs, each side's container is
searched for the answers to the tasks, and nothing runs if one is found.

The stop rule, the same for every side:

- A run that its agent ends, or that reaches its time limit or its cost cap,
  counts. It is judged by what it left. The cap compares what the run's calls
  cost, not what was reserved for them.
- A run is void when the provider refuses the account, when the provider
  fails (a lost or incomplete reply, or status 3xx, 408, 429 or 5xx), even if
  the agent recovered, when the meter refuses a request, or when the budget
  runs out, a call costs more than its reservation, or a tool runs at the
  provider.
- A block is one repetition of one task by every side, one after another. A
  block that holds a void run, or that was not finished, is left out for
  every side. Its runs are kept in "excluded" records, and their cost stays in
  the ledger.
- A void run stops the evaluation, and so does an error in this program. An
  outage alone does so only when it voids two blocks in a row. Once stopped,
  everything that still runs is ended and nothing more starts.

Calls are never retried here. A run is priced after its last call ends. The
side that goes first in a block changes from block to block.

usage: run_harnesses.py SIDE=PATH [SIDE=PATH ...] --image IMAGE --codex-models FILE
                        --budget-usd USD --ledger FILE --out-dir DIR
                        [--only NAME ...] [--repeat N] [--jobs N] [--upstream URL]
       SIDE is socium, codex or dsh, or SIDE:LABEL for two builds of one
"""
import argparse
import ctypes
import datetime
import hashlib
import json
import os
import platform
import re
import sys
import tempfile
import threading
import time
import traceback
from concurrent.futures import ThreadPoolExecutor, wait
from dataclasses import asdict, dataclass
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from agent_tree import changed_paths, snapshot_tree  # noqa: E402
from containment import (  # noqa: E402
    EVAL, MAX_PROCESSES, MEMORY_BYTES, STARTED, WORK, Bubblewrap, ContainmentError, Docker, Mount, Tools,
    after_start, closure, run_check, run_contained, store_root,
)
from meter import Budget, LedgerError, Meter, worst_cost  # noqa: E402
from request_policy import Terms  # noqa: E402
from run import (  # noqa: E402
    DEFAULT_MAX_COST_USD, DEFAULT_TIMEOUT, IGNORED, RESULT_SCHEMA, TASKS, file_digest, load_task, prepare_repo,
    tree_digest, unintended,
)

UPSTREAM = "https://api.deepseek.com"
KEY_ENV = "DEEPSEEK_API_KEY"
# Holds the number of the pipe that the key is read from after a restart.
KEY_PIPE_ENV = "HARNESS_EVAL_KEY_PIPE"
SECRET = re.compile(r"KEY|TOKEN|SECRET|PASSW|CREDENTIAL", re.IGNORECASE)
PR_SET_DUMPABLE = 4
# The most that may ever be asked for. The ledger holds what was spent.
HARD_LIMIT_USD = 10.0
TERMS = Terms(
    model="deepseek-flash",
    # Dollars per million tokens at peak hours, which are double the others
    # (https://api-docs.deepseek.com/quick_start/pricing, 2026-12-01).
    price={"input": 0.30, "cache_read": 0.006, "output": 1.20},
    output_cap=32_000,
    effort="high",
    # The documented maximum. The output cap is not used for the reservation,
    # because DeepSeek says that it may raise the cap for some requests.
    model_max_output=384_000,
)
CONTEXT_WINDOW = 1_000_000
PORT = 8080
FAKE_KEY = "sk-not-a-real-key"
OUTAGES_TO_STOP = 2
# Passed to dsh, so it must not look like an option.
SESSION = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_-]{0,99}")
# What decides a result besides each agent itself, named in the manifests.
SOURCES = ("run_harnesses.py", "meter.py", "request_policy.py", "containment.py", "agent_tree.py",
           "socket_forward.py", "answer_probe.py", "run.py")


def take_key():
    """The provider's key, or None, with every secret out of the environment.

    Another program of this user could read them there, and a program this one
    starts would get them. Removing a variable does not change what others can
    read of a running process, so this restarts the program without them and
    takes the key from a pipe. After that no other program of this user may
    look into this process, whose memory holds the key.
    """
    key = None
    if pipe := os.environ.pop(KEY_PIPE_ENV, None):
        with open(int(pipe), closefd=True) as pipe:
            key = pipe.read() or None
    elif secrets := [name for name in os.environ if SECRET.search(name)]:
        reader, writer = os.pipe()
        os.write(writer, os.environ.get(KEY_ENV, "").encode())
        os.close(writer)
        os.set_inheritable(reader, True)
        env = {name: value for name, value in os.environ.items() if name not in secrets}
        os.execve(sys.executable, [sys.executable, *sys.orig_argv[1:]], {**env, KEY_PIPE_ENV: str(reader)})
    if ctypes.CDLL(None, use_errno=True).prctl(PR_SET_DUMPABLE, 0) != 0:
        raise OSError(ctypes.get_errno(), "cannot keep other programs out of this process")
    return key


def json_lines(text):
    for line in text.splitlines():
        try:
            record = json.loads(line)
        except (json.JSONDecodeError, RecursionError):
            continue
        if isinstance(record, dict):
            yield record


def text_of(record):
    """An agent can print anything, so only text counts as its reply."""
    text = record.get("text")
    return text if isinstance(text, str) else ""


class Agent:
    """How one agent is set up and run for one task. Its paths are those
    inside its container."""

    def __init__(self, program, codex_models):
        self.program, self.codex_models = program, codex_models

    def settings(self):
        """Files that it reads but cannot change, by name in EVAL."""
        return {}

    def home(self):
        """Files in its home, which it can change."""
        return {}

    def env(self):
        return {}

    def notices(self, stdout):
        """What the agent reported beside its reply, such as an answer cut at
        the output limit, when its output carries that apart from stderr."""
        return []


class Socium(Agent):
    def settings(self):
        return {
            # web_search is off in Socium unless it is turned on here.
            "config.toml": (HERE / "config.toml").read_text(),
            "models.toml":
                '[providers.deepseek]\nwire = "anthropic"\napi_key_env = "EVAL_API_KEY"\n'
                f'base_url = "http://127.0.0.1:{PORT}/anthropic"\n'
                f'[[models]]\nalias = "flash"\nprovider = "deepseek"\nid = "{TERMS.model}"\n'
                f'features = ["effort"]\ncontext_window = {CONTEXT_WINDOW}\n'
                f'max_output_tokens = {TERMS.output_cap}\n',
        }

    def env(self):
        return {"SOCIUM_MODELS_FILE": f"{EVAL}/settings/models.toml",
                "SOCIUM_CONFIG_FILE": f"{EVAL}/settings/config.toml", "MODEL": "flash", "EFFORT": TERMS.effort,
                "EVAL_API_KEY": FAKE_KEY}

    def command(self, prompt, first):
        return [self.program, *([] if first else ["-c"]), "-p", prompt, "--output-format", "stream-json"]

    def reply(self, stdout):
        return next((text_of(r) for r in json_lines(stdout) if r.get("type") == "finished"), "")

    def notices(self, stdout):
        # Warnings arrive as activity even when the turn fails, such as one
        # that asked the model to continue a reply cut at the output limit.
        found = []
        for record in json_lines(stdout):
            event = record.get("event")
            if record.get("type") == "activity" and isinstance(event, dict) and event.get("type") == "warning":
                found.append(event.get("message"))
            elif record.get("type") == "finished" and isinstance(record.get("notices"), list):
                found.extend(record["notices"])
        return list(dict.fromkeys(n for n in found if isinstance(n, str)))


class Codex(Agent):
    def home(self):
        # DeepSeek's documented setup for Codex, with its model catalog
        # (https://api-docs.deepseek.com/quick_start/agent_integrations/codex/).
        return {
            ".codex/models.json": self.codex_models,
            ".codex/config.toml":
                f'model = "{TERMS.model}"\nmodel_provider = "deepseek"\nmodel_reasoning_effort = "{TERMS.effort}"\n'
                f'model_catalog_json = "{WORK}/home/.codex/models.json"\nweb_search = "disabled"\n'
                # A login shell would read the image's own PATH.
                "allow_login_shell = false\n"
                "[features]\nview_image = false\n"
                '[model_providers.deepseek]\nname = "deepseek"\nwire_api = "responses"\nenv_key = "EVAL_API_KEY"\n'
                f'base_url = "http://127.0.0.1:{PORT}/"\nsupports_websockets = false\n',
        }

    def env(self):
        return {"CODEX_HOME": f"{WORK}/home/.codex", "EVAL_API_KEY": FAKE_KEY}

    def command(self, prompt, first):
        return [self.program, "exec", *([] if first else ["resume", "--last"]), "--json", "--skip-git-repo-check",
                "--dangerously-bypass-approvals-and-sandbox", prompt]

    def reply(self, stdout):
        text = ""
        for record in json_lines(stdout):
            item = record.get("item")
            if record.get("type") == "item.completed" and isinstance(item, dict) \
                    and item.get("type") == "agent_message":
                text = text_of(item)
        return text


class Dsh(Agent):
    session = None

    def settings(self):
        return {"patch.yml": json.dumps([
            {"id": "tool-web", "disabled": True},
            {"id": "web-search-deepseek", "disabled": True},
            {"id": "tool-fs", "config": {"readImage": False}},
            # Codex and Socium do not ask the model for a title.
            {"id": "session-title-llm", "disabled": True},
            {"id": "llm-deepseek", "config": {
                "thinking": "enabled", "reasoningEffort": TERMS.effort, "maxTokens": TERMS.output_cap}},
        ])}

    def env(self):
        return {"DSH_HOME": f"{WORK}/home/.dsh", "DEEPSEEK_API_KEY": FAKE_KEY,
                "DEEPSEEK_BASE_URL": f"http://127.0.0.1:{PORT}/anthropic",
                "DSH_PERMISSION_MODE": "danger-full-access"}

    def command(self, prompt, first):
        resume = [] if first or not self.session else ["--session-id", self.session]
        return [self.program, "--profile", "headless", "--patch", f"{EVAL}/settings/patch.yml", "--json", *resume,
                prompt]

    def reply(self, stdout):
        text = ""
        for event in json_lines(stdout):
            session = event.get("sessionId")
            if event.get("type") == "session" and isinstance(session, str) and SESSION.fullmatch(session):
                self.session = session
            elif event.get("type") == "final":
                text = text_of(event)
        return text


@dataclass(frozen=True)
class Side:
    """One agent to compare: what it runs, and all that its container sees
    apart from its run's own files."""

    label: str
    agent: type
    binary: str
    program: str
    container: object
    mounts: tuple
    closure: tuple


def make_side(label, path, tools, docker, bubblewrap):
    agent = {"socium": Socium, "codex": Codex, "dsh": Dsh}[label.split(":")[0]]
    binary = os.path.realpath(path)
    if agent is Dsh:
        # Its wrapper, and nothing else from this machine. The rest is in
        # the image.
        program, needed, mounts = f"{EVAL}/dsh", (), [Mount(binary, f"{EVAL}/dsh")]
    else:
        program, needed, mounts = binary, tuple(closure([store_root(binary)])), []
    seen = sorted({*tools.closure, *needed})
    return Side(label, agent, binary, program, bubblewrap if agent is Socium else docker,
                (*(Mount(path, path) for path in seen), *mounts), needed)


@dataclass(frozen=True)
class Setup:
    """What every run shares."""

    tools: Tools
    docker: Docker
    budget: Budget
    upstream: str
    key: str
    codex_models: str


def write_files(folder, files):
    for name, content in files.items():
        path = folder / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)


def unlock(workdir):
    """Lets this program and the next container enter the agent's folders,
    which the agent can lock but, being mounted, cannot replace."""
    for name in ("repo", "home"):
        os.chmod(workdir / name, 0o755)


def run_agent(side, agent, setup, workdir, meter, prompt, first, seconds):
    """One turn of the agent's conversation, up to the end of everything it
    started."""
    env = {"PATH": setup.tools.path, "SHELL": setup.tools.shell, "HOME": f"{WORK}/home",
           "XDG_CONFIG_HOME": f"{WORK}/home/.config", "TERM": "dumb", "LANG": "C.UTF-8", **agent.env()}
    mounts = [*side.mounts, Mount(workdir / "repo", f"{WORK}/repo", writable=True),
              Mount(workdir / "home", f"{WORK}/home", writable=True),
              Mount(workdir / "settings", f"{EVAL}/settings"), Mount(meter.socket_path.parent, f"{EVAL}/meter"),
              Mount(HERE / "socket_forward.py", f"{EVAL}/socket_forward.py")]
    command = [setup.tools.python, "-B", f"{EVAL}/socket_forward.py", f"{EVAL}/meter/{meter.socket_path.name}",
               str(PORT), STARTED, *agent.command(prompt, first)]
    done = run_contained(side.container, mounts, env, f"{WORK}/repo", command, seconds)
    unlock(workdir)
    return after_start(done, f"the container of {side.label}")


def run_task(side, task_name, setup):
    """One side's run of one task. A void run is not judged."""
    task = load_task(task_name)
    agent = side.agent(side.program, setup.codex_models)
    # The agent's mounts are folders in here, never the folder itself.
    with tempfile.TemporaryDirectory(prefix="heval-", ignore_cleanup_errors=True) as tmp:
        workdir = Path(tmp)
        for name in ("home", "settings", "meter"):
            (workdir / name).mkdir()
        write_files(workdir / "home", agent.home())
        write_files(workdir / "settings", agent.settings())
        prepare_repo(task_name, workdir / "repo")
        before = snapshot_tree(workdir / "repo", IGNORED)
        meter = Meter(setup.budget, setup.upstream, setup.key, TERMS, task.get("max_cost_usd", DEFAULT_MAX_COST_USD),
                      workdir / "meter" / "meter.sock")
        started = time.monotonic()
        deadline = started + task.get("timeout", DEFAULT_TIMEOUT)
        statuses, reply, stderr, notices = [], "", "", []
        try:
            for index, prompt in enumerate(task["turns"]):
                done = run_agent(side, agent, setup, workdir, meter, prompt, index == 0,
                                 max(1.0, deadline - time.monotonic()))
                statuses.append(done.status)
                reply = agent.reply(done.stdout)
                notices += agent.notices(done.stdout)
                stderr += done.stderr
                if done.timed_out:
                    meter.stop("timeout")
                if done.status != 0 or meter.stopped:
                    break
            seconds = round(time.monotonic() - started, 1)
        finally:
            # Also ends the meter when a turn could not be run.
            totals = meter.finish()
        verdict = {} if meter.void else judge(task, task_name, setup, workdir / "repo", before, reply)
    calls = totals.pop("calls")
    unique = lambda values: sorted({json.dumps(value) for value in values})
    return {
        "type": "result", "task": task_name, "category": task["category"], "difficulty": task["difficulty"],
        "side": side.label, "void": meter.void, **verdict, "turns_sent": len(statuses), "turns": len(task["turns"]),
        "exit_statuses": statuses, "stopped": meter.stopped, "seconds": seconds,
        "rounds": sum(c["status"] == 200 for c in calls), **totals,
        "request_bytes": sum(c["bytes"] for c in calls),
        "model_seconds": round(sum(c["seconds"] for c in calls), 1),
        "asked_for": unique({"wire": c["wire"], **c["asked"]} for c in calls),
        "sent": unique({"wire": c["wire"], **c["sent"]} for c in calls),
        "offered_tools": unique(c["tools"] for c in calls),
        "failed_calls": sorted({str(c["status"] or c.get("error")) for c in calls if c["status"] != 200}),
        "reply_tail": reply[-500:], "stderr": stderr[-1000:], "notices": notices[-20:],
    }


def judge(task, task_name, setup, repo, before, reply):
    # Before the check runs the agent's code, which could change more.
    changed = changed_paths(before, snapshot_tree(repo, IGNORED))
    stray = unintended(changed, task["allowed_changes"])
    check = run_check(setup.docker, setup.tools, task_name, task["check"], repo, reply)
    passed = check.status == 0 and not check.timed_out
    return {
        "check_passed": passed, "changed": changed, "unintended_changes": stray, "passed": passed and not stray,
        "check_output": (check.stdout + check.stderr)[-2000:],
    }


@dataclass(frozen=True)
class Block:
    repetition: int
    task: str


class Evaluation:
    """Runs blocks by the stop rule at the top of this file. `run_one` runs
    one side of a block, `write` keeps a side's record, and
    `stop_everything` ends what still runs, once, with the reason."""

    def __init__(self, sides, run_one, write, stop_everything, jobs):
        self.sides, self.run_one, self.write = sides, run_one, write
        self.stop_everything, self.jobs = stop_everything, jobs
        self.lock = threading.Lock()
        self.halted = None
        self.outages = 0
        self.errors = []

    def halt(self, reason):
        with self.lock:
            if self.halted:
                return
            self.halted = reason
        self.stop_everything(reason)

    def run(self, blocks):
        """Why the evaluation stopped early, or None."""
        with ThreadPoolExecutor(self.jobs) as pool:
            running = [pool.submit(self.run_block, number, block) for number, block in enumerate(blocks)]
            try:
                wait(running)
            except BaseException as error:
                self.fail(error)
        return self.halted

    def fail(self, error):
        with self.lock:
            # What follows a halt is its effect, such as a stopped container.
            if not self.halted:
                self.errors.append(error)
        self.halt(f"error: {type(error).__name__}: {error}")

    def run_block(self, number, block):
        if self.halted:
            return
        runs, void = {}, None
        shift = number % len(self.sides)
        for side in self.sides[shift:] + self.sides[:shift]:
            if self.halted or void:
                break
            try:
                runs[side] = self.run_one(side, block)
            except BaseException as error:
                self.fail(error)
                break
            void = runs[side]["void"]
            if void and void != "outage":
                self.halt(void)
        try:
            self.keep(block, runs, void)
        except BaseException as error:
            self.fail(error)

    def keep(self, block, runs, void):
        complete = len(runs) == len(self.sides) and not void
        with self.lock:
            self.outages = self.outages + 1 if void == "outage" else 0
            outages = self.outages
            reason = None if complete else void or self.halted
            for side in self.sides:
                if complete:
                    self.write(side, {**runs[side], "task": block.task, "repetition": block.repetition,
                                      "type": "result"})
                else:
                    self.write(side, {"type": "excluded", "task": block.task, "repetition": block.repetition,
                                      "reason": reason, "run": runs.get(side)})
        if outages >= OUTAGES_TO_STOP:
            self.halt("outage")


def shared_settings(tools, docker, args):
    """What a fair comparison holds fixed between its sides."""
    return {
        "terms": asdict(TERMS), "context_window": CONTEXT_WINDOW, "default_timeout": DEFAULT_TIMEOUT,
        "default_max_cost_usd": DEFAULT_MAX_COST_USD, "memory_bytes": MEMORY_BYTES, "max_processes": MAX_PROCESSES,
        "image_id": docker.image, "path": tools.path,
        "tools_sha256": hashlib.sha256("\n".join(tools.closure).encode()).hexdigest(),
        "codex_models_sha256": file_digest(args.codex_models), "jobs": args.jobs, "upstream": args.upstream,
        "sources_sha256": {name: file_digest(HERE / name) for name in SOURCES},
    }


def manifest(side, settings, names, args):
    return {
        "type": "manifest", "schema": RESULT_SCHEMA, "label": side.label, "comparison": "controlled",
        "started_at": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"),
        "mode": "model" if args.upstream == UPSTREAM else "mock", "harness": side.label.split(":")[0],
        "harness_commit": None, "model": TERMS.model, "binary": side.binary, "binary_sha256": file_digest(side.binary),
        # The binary may only start another file; its store paths name all of them.
        "closure_sha256": hashlib.sha256("\n".join(side.closure).encode()).hexdigest() if side.closure else None,
        "container": side.container.kind,
        "meter_sha256": settings["sources_sha256"]["meter.py"], "codex_models_sha256": settings["codex_models_sha256"],
        "runner_sha256": settings["sources_sha256"]["run_harnesses.py"], "settings": settings,
        # One hash for both sides, so compare.py refuses files that were
        # made with other settings.
        "config_sha256": hashlib.sha256(json.dumps(settings, sort_keys=True).encode()).hexdigest(),
        "models_sha256": None, "budget_usd": args.budget_usd, "max_cost_usd": None, "repeat": args.repeat,
        "seed": None, "tasks": {name: tree_digest(TASKS / name) for name in names}, "platform": platform.platform(),
    }


def parse_arguments():
    parser = argparse.ArgumentParser(usage=__doc__.rsplit("usage: ", 1)[1])
    parser.add_argument("sides", nargs="+", metavar="SIDE=PATH")
    parser.add_argument("--image", required=True, help="the image that Codex, dsh and the checks run in")
    parser.add_argument("--codex-models", required=True, help="DeepSeek's model catalog for Codex")
    parser.add_argument("--budget-usd", type=float, required=True, help="the most the ledger may ever reach")
    parser.add_argument("--ledger", required=True, help="where the money spent is kept between runs")
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--only", nargs="*")
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--jobs", type=int, default=1, help="blocks to run at once")
    parser.add_argument("--upstream", default=UPSTREAM)
    args = parser.parse_args()
    if not 0 < args.budget_usd <= HARD_LIMIT_USD:
        parser.error(f"--budget-usd must be above 0 and at most {HARD_LIMIT_USD}")
    if args.jobs < 1 or args.repeat < 1:
        parser.error("--jobs and --repeat must be at least 1")
    paths = dict(item.partition("=")[::2] for item in args.sides)
    if len(paths) != len(args.sides):
        parser.error("two sides have the same name")
    for label, path in paths.items():
        if label.split(":")[0] not in ("socium", "codex", "dsh"):
            parser.error(f"unknown harness {label}")
        if not Path(path).is_file():
            parser.error(f"no file at {path}")
    names = sorted(p.name for p in TASKS.iterdir() if (p / "task.toml").is_file())
    if args.only:
        if missing := set(args.only) - set(names):
            parser.error(f"no such task: {sorted(missing)}")
        names = [n for n in names if n in args.only]
    return parser, args, paths, names


def main(key):
    parser, args, paths, names = parse_arguments()
    # Only the real provider gets the real key.
    if args.upstream != UPSTREAM:
        key = FAKE_KEY
    if not key:
        parser.error(f"{KEY_ENV} is not set")
    try:
        tools = Tools.from_path(os.environ["PATH"])
        docker, bubblewrap = Docker(args.image, tools), Bubblewrap(tools)
        sides = {label: make_side(label, path, tools, docker, bubblewrap) for label, path in paths.items()}
        for side in sides.values():
            if found := side.container.visible_answers(side.mounts):
                raise SystemExit(f"{side.label} could read the answers, so nothing was run:\n" + "\n".join(found[:20]))
        budget = Budget(args.ledger, args.budget_usd)
    except (ContainmentError, LedgerError) as error:
        raise SystemExit(f"nothing was run: {error}") from error
    if budget.spent() + worst_cost(0, TERMS) > args.budget_usd:
        raise SystemExit(f"nothing was run: ${budget.spent():.4f} of ${args.budget_usd} is spent, "
                         f"and one call may need ${worst_cost(0, TERMS):.2f}")
    setup = Setup(tools, docker, budget, args.upstream, key, Path(args.codex_models).read_text())
    settings = shared_settings(tools, docker, args)
    args.out_dir.mkdir(parents=True, exist_ok=True)
    files = {}
    for label, side in sides.items():
        files[label] = open(args.out_dir / f"{label.replace(':', '-')}.jsonl", "x")

    def write(label, record):
        files[label].write(json.dumps(record) + "\n")
        files[label].flush()
        if record["type"] == "result":
            print(f"{'PASS' if record['passed'] else 'FAIL'} {label} {record['task']} #{record['repetition']} "
                  f"({record['seconds']}s, {record['rounds']} calls, ${record['cost_usd']:.4f}"
                  f"{', ' + record['stopped'] if record['stopped'] else ''}; ${budget.spent():.3f} spent)", flush=True)
        elif record["type"] == "excluded" and record["run"]:
            print(f"left out: {label} {record['task']} #{record['repetition']}: {record['reason']}", flush=True)

    def stop_everything(reason):
        budget.halt(reason)
        docker.stop_all()
        bubblewrap.stop_all()

    for label, side in sides.items():
        write(label, manifest(side, settings, names, args))
    evaluation = Evaluation(list(sides), lambda label, block: run_task(sides[label], block.task, setup), write,
                            stop_everything, args.jobs)
    halted = evaluation.run([Block(repetition, name) for repetition in range(args.repeat) for name in names])
    for label, file in files.items():
        if halted:
            write(label, {"type": "halted", "reason": halted})
        file.close()
    for error in evaluation.errors:
        traceback.print_exception(error)
    print(f"${budget.spent():.4f} of ${args.budget_usd} spent or reserved"
          + (f"; stopped early: {halted}" if halted else ""))
    budget.close()
    return 1 if halted else 0


if __name__ == "__main__":
    sys.exit(main(take_key()))
