#!/usr/bin/env python3
"""Runs the tasks in evals/tasks with several coding agents on one model.

run.py measures changes to Socium. This compares Socium with Codex and dsh
(deepseek-harness) on the same tasks, judged by the same checks. It writes one
file per side, in run.py's record format, for compare.py.

Every agent calls the model through meter.py, which holds the key, counts and
prices each call the same way, and records the reasoning effort that each
agent asks for. Prices are the model's peak prices at any hour, so a side
that ran at a cheaper hour does not look cheaper.

Socium runs on this machine in its own sandbox. Codex and dsh would need
their own sandboxes turned off to run unattended, so each runs in a container
with no network and no key: it sees the task's repository, the Nix store, and
a socket to the meter. All of them get the same tools on PATH, the ones from
the Nix store in this process's PATH.

No call is sent that could bring the money spent above --budget-usd. The
ledger keeps what was spent, so running this again with the same ledger and
limit cannot pass it. The evaluation also stops when the provider refuses the
account, as when its balance runs out. A run cut off by either, and those
never started, are left out, never counted as failures. Sides take turns on each task, so a busy hour at the
provider affects all of them.

usage: run_harnesses.py SIDE=PATH [SIDE=PATH ...] --image IMAGE --codex-models FILE
                        --budget-usd USD --ledger FILE --out-dir DIR
                        [--only NAME ...] [--repeat N] [--jobs N] [--upstream URL]
       SIDE is socium, codex or dsh, or SIDE:LABEL for two builds of one
"""
import argparse
import datetime
import json
import os
import platform
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from meter import Budget, Meter  # noqa: E402
from run import (  # noqa: E402
    DEFAULT_MAX_COST_USD, DEFAULT_TIMEOUT, RESULT_SCHEMA, TASKS, file_digest, judge, load_task, prepare_repo,
    tree_digest,
)

UPSTREAM = "https://api.deepseek.com"
KEY_ENV = "DEEPSEEK_API_KEY"
MODEL = "deepseek-flash"
# Dollars per million tokens at peak hours, double the off-peak price
# (https://api-docs.deepseek.com/quick_start/pricing, 2026-11-30).
PRICE = {"input": 0.30, "cache_read": 0.006, "output": 1.20}
CONTEXT_WINDOW = 1_000_000
# The most one call can return, for the cost reserved before it is sent.
MAX_OUTPUT_TOKENS = 384_000
EFFORT = "high"
CONTAINER_PORT = 8080
FAKE_KEY = "sk-not-a-real-key"


def store_path():
    """This process's PATH, without anything outside the Nix store."""
    return ":".join(p for p in os.environ.get("PATH", "").split(":") if p.startswith("/nix/store/"))


class Run:
    """One agent's conversation about one task."""

    def __init__(self, binary, workdir, port, args):
        self.binary, self.workdir, self.port, self.args = binary, workdir, port, args
        self.repo, self.home = workdir / "repo", workdir / "home"
        self.home.mkdir()
        self.setup()

    def env(self):
        return {"PATH": f"{store_path()}:/usr/bin:/bin", "HOME": str(self.home),
                "XDG_CONFIG_HOME": str(self.home / ".config"), "TERM": "dumb", "LANG": "C.UTF-8"}


class Socium(Run):
    contained = False

    def setup(self):
        (self.home / "models.toml").write_text(
            '[providers.deepseek]\nwire = "anthropic"\napi_key_env = "EVAL_API_KEY"\n'
            f'base_url = "http://127.0.0.1:{self.port}/anthropic"\n'
            f'[[models]]\nalias = "flash"\nprovider = "deepseek"\nid = "{MODEL}"\n'
            f'features = ["effort"]\ncontext_window = {CONTEXT_WINDOW}\nmax_output_tokens = 32000\n'
        )

    def env(self):
        return {**super().env(), "SOCIUM_MODELS_FILE": str(self.home / "models.toml"),
                "SOCIUM_CONFIG_FILE": str(HERE / "config.toml"), "MODEL": "flash", "EFFORT": EFFORT,
                "EVAL_API_KEY": FAKE_KEY}

    def argv(self, prompt, first):
        return [self.binary, *([] if first else ["-c"]), "-p", prompt, "--output-format", "json"]

    def reply(self, stdout):
        records = [json.loads(line) for line in stdout.splitlines() if line.startswith("{")]
        return next((r.get("text") or "" for r in records if r.get("type") == "finished"), "")


class Codex(Run):
    contained = True

    def setup(self):
        # DeepSeek's documented setup for Codex, with its model catalog
        # (https://api-docs.deepseek.com/quick_start/agent_integrations/codex/).
        home = self.home / ".codex"
        home.mkdir()
        shutil.copyfile(self.args.codex_models, home / "models.json")
        (home / "config.toml").write_text(
            f'model = "{MODEL}"\nmodel_provider = "deepseek"\nmodel_reasoning_effort = "{EFFORT}"\n'
            f'model_catalog_json = "{home / "models.json"}"\n'
            '[model_providers.deepseek]\nname = "deepseek"\nwire_api = "responses"\nenv_key = "EVAL_API_KEY"\n'
            f'base_url = "http://127.0.0.1:{CONTAINER_PORT}/"\nsupports_websockets = false\n'
        )

    def env(self):
        return {**super().env(), "CODEX_HOME": str(self.home / ".codex"), "EVAL_API_KEY": FAKE_KEY}

    def argv(self, prompt, first):
        last = self.home / "last-message"
        last.unlink(missing_ok=True)
        return [self.binary, "exec", *([] if first else ["resume", "--last"]), "--skip-git-repo-check",
                "--dangerously-bypass-approvals-and-sandbox", "-o", str(last), prompt]

    def reply(self, stdout):
        last = self.home / "last-message"
        return last.read_text() if last.exists() else ""


class Dsh(Run):
    contained = True
    session = None

    def setup(self):
        pass

    def env(self):
        return {**super().env(), "DSH_HOME": str(self.home / ".dsh"), "DEEPSEEK_API_KEY": FAKE_KEY,
                "DEEPSEEK_BASE_URL": f"http://127.0.0.1:{CONTAINER_PORT}/anthropic",
                "DSH_PERMISSION_MODE": "danger-full-access"}

    def argv(self, prompt, first):
        # dsh's default effort is already high; meter.py records what it sends.
        resume = [] if first or not self.session else ["--session-id", self.session]
        return [self.binary, "--profile", "headless", "--json", *resume, prompt]

    def reply(self, stdout):
        text = ""
        for line in stdout.splitlines():
            try:
                event = json.loads(line)
            except json.JSONDecodeError:
                continue
            if event.get("type") == "session":
                self.session = event["sessionId"]
            elif event.get("type") == "final":
                text = event.get("text") or ""
        return text


HARNESSES = {"socium": Socium, "codex": Codex, "dsh": Dsh}


def contained(argv, env, workdir, socket_path, harness_dir, image, name):
    """`argv` in a container whose only way out is the meter's socket."""
    mounts = [("/nix/store", "ro"), (str(HERE / "meter.py"), "ro"), (str(workdir), "rw"), (harness_dir, "ro")]
    command = ["docker", "run", "--rm", "--name", name, "--network", "none", "--cap-drop", "ALL",
               "--security-opt", "no-new-privileges", "--pids-limit", "2048", "--memory", "8g",
               "--user", f"{os.getuid()}:{os.getgid()}", "-w", str(workdir / "repo")]
    for path, mode in dict(mounts).items():
        command += ["-v", f"{path}:{path}:{mode}"]
    for key, value in env.items():
        command += ["-e", f"{key}={value}"]
    return [*command, "--entrypoint", "/usr/bin/python3", image, "-B", str(HERE / "meter.py"),
            str(socket_path), str(CONTAINER_PORT), *argv]


def run_turn(run, prompt, first, deadline, socket_path, meter, args):
    argv, env, name = run.argv(prompt, first), run.env(), None
    if run.contained:
        name = f"harness-eval-{uuid.uuid4().hex[:12]}"
        argv = contained(argv, env, run.workdir, socket_path, str(Path(run.binary).parent), args.image, name)
        # The docker client finds its daemon the usual way; the container
        # gets only what -e names above.
        env = {k: os.environ[k] for k in ("PATH", "HOME", "DOCKER_HOST") if k in os.environ}
    process = subprocess.Popen(argv, cwd=run.repo, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE, text=True, errors="replace", start_new_session=True)
    try:
        stdout, stderr = process.communicate(timeout=max(1.0, deadline - time.monotonic()))
    except subprocess.TimeoutExpired:
        meter.stop("timeout")
        if name:
            subprocess.run(["docker", "kill", name], capture_output=True)
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        stdout, stderr = process.communicate()
    return process.returncode, run.reply(stdout), stderr


def run_task(side, harness, binary, task_name, budget, key, args):
    task = load_task(task_name)
    with tempfile.TemporaryDirectory(prefix="heval-") as tmp:
        workdir = Path(tmp)
        before = prepare_repo(task_name, workdir / "repo")
        socket_path = workdir / "meter.sock"
        meter = Meter(budget, args.upstream, key, MODEL, PRICE, MAX_OUTPUT_TOKENS,
                      task.get("max_cost_usd", DEFAULT_MAX_COST_USD), socket_path)
        started = time.monotonic()
        deadline = started + task.get("timeout", DEFAULT_TIMEOUT)
        statuses, reply, stderr = [], "", ""
        try:
            run = HARNESSES[harness](binary, workdir, meter.port, args)
            for index, prompt in enumerate(task["turns"]):
                status, reply, errors = run_turn(run, prompt, index == 0, deadline, socket_path, meter, args)
                statuses.append(status)
                stderr += errors
                if status != 0 or meter.stopped:
                    break
        finally:
            meter.close()
        seconds = round(time.monotonic() - started, 1)
        # The check runs code the agent wrote, so it gets no keys either.
        judge_home = workdir / "judge-home"
        judge_home.mkdir()
        verdict = judge(task, workdir / "repo", before, reply,
                        {"PATH": os.environ.get("PATH", ""), "HOME": str(judge_home)})
    totals = meter.totals()
    calls = totals.pop("calls")
    return {
        "type": "result", "task": task_name, "category": task["category"], "difficulty": task["difficulty"],
        "side": side, **verdict, "turns_sent": len(statuses), "turns": len(task["turns"]),
        "exit_statuses": statuses, "stopped": meter.stopped, "seconds": seconds,
        "rounds": sum(c["status"] == 200 for c in calls), **totals,
        "request_bytes": sum(c["bytes"] for c in calls),
        "model_seconds": round(sum(c["seconds"] for c in calls), 1),
        "asked_for": sorted({f"{c['wire']} effort={c['effort']} thinking={c['thinking']}" for c in calls}),
        "failed_calls": sorted({str(c["status"] or c.get("error")) for c in calls if c["status"] != 200}),
        "reply_tail": reply[-500:], "stderr": stderr[-1000:],
    }


def main():
    parser = argparse.ArgumentParser(usage=__doc__.rsplit("usage: ", 1)[1])
    parser.add_argument("sides", nargs="+", metavar="SIDE=PATH")
    parser.add_argument("--image", required=True, help="the image Codex and dsh run in")
    parser.add_argument("--codex-models", required=True, help="DeepSeek's model catalog for Codex")
    parser.add_argument("--budget-usd", type=float, required=True, help="the most the ledger may ever reach")
    parser.add_argument("--ledger", required=True, help="where the money spent is kept between runs")
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--only", nargs="*")
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--jobs", type=int, default=1, help="tasks to run at once")
    parser.add_argument("--upstream", default=UPSTREAM)
    args = parser.parse_args()
    sides = {}
    for item in args.sides:
        side, path = item.split("=", 1)
        harness = side.split(":")[0]
        if harness not in HARNESSES:
            parser.error(f"unknown harness {harness}")
        if not Path(path).exists():
            parser.error(f"nothing at {path}")
        sides[side] = (harness, str(Path(path).absolute()))
    names = sorted(p.name for p in TASKS.iterdir() if (p / "task.toml").is_file())
    if args.only:
        if missing := set(args.only) - set(names):
            parser.error(f"no such task: {sorted(missing)}")
        names = [n for n in names if n in args.only]
    # Only the real provider gets the real key.
    key = os.environ.get(KEY_ENV) if args.upstream == UPSTREAM else FAKE_KEY
    if not key:
        parser.error(f"{KEY_ENV} is not set")

    budget = Budget(args.ledger, args.budget_usd)
    args.out_dir.mkdir(parents=True, exist_ok=True)
    files, lock = {}, threading.Lock()
    for side, (harness, binary) in sides.items():
        files[side] = open(args.out_dir / f"{side.replace(':', '-')}.jsonl", "x")
        files[side].write(json.dumps({
            "type": "manifest", "schema": RESULT_SCHEMA, "label": side, "comparison": "controlled",
            "started_at": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"),
            "mode": "model" if args.upstream == UPSTREAM else "mock", "harness": harness, "harness_commit": None,
            "model": MODEL, "effort": EFFORT, "price": PRICE, "binary": os.path.realpath(binary),
            "binary_sha256": file_digest(binary), "image": args.image if HARNESSES[harness].contained else None,
            # Each harness has its own configuration files, written above.
            "config_sha256": None, "models_sha256": None, "budget_usd": args.budget_usd,
            "max_cost_usd": None, "repeat": args.repeat, "jobs": args.jobs, "seed": None,
            "tasks": {name: tree_digest(TASKS / name) for name in names},
            "runner_sha256": file_digest(Path(__file__)), "platform": platform.platform(),
        }) + "\n")
        files[side].flush()

    halted, reasons = threading.Event(), set()

    def work(repetition, index, name):
        # The side that goes first changes, so none always meets a cold cache.
        order = list(sides)
        shift = (repetition + index) % len(order)
        for side in order[shift:] + order[:shift]:
            if halted.is_set():
                return
            harness, binary = sides[side]
            result = {**run_task(side, harness, binary, name, budget, key, args), "repetition": repetition}
            if result["stopped"] in ("budget", "account"):
                # Cut off by the limit or the provider, not by its own work.
                reasons.add(result["stopped"])
                halted.set()
                return
            with lock:
                files[side].write(json.dumps(result) + "\n")
                files[side].flush()
                print(f"{'PASS' if result['passed'] else 'FAIL'} {side} {name} #{repetition} "
                      f"({result['seconds']}s, {result['rounds']} calls, ${result['cost_usd']:.4f}; "
                      f"${budget.spent():.3f} spent)", flush=True)

    with ThreadPoolExecutor(args.jobs) as pool:
        pending = [pool.submit(work, repetition, index, name)
                   for repetition in range(args.repeat) for index, name in enumerate(names)]
        for future in pending:
            future.result()
    for side, out in files.items():
        if halted.is_set():
            out.write(json.dumps({"type": "halted", "reason": ", ".join(sorted(reasons))}) + "\n")
        out.close()
    print(f"${budget.spent():.4f} of ${args.budget_usd} spent in all" + (f", stopped early: {', '.join(sorted(reasons))}" if reasons else ""))
    budget.close()
    return 1 if halted.is_set() else 0


if __name__ == "__main__":
    sys.exit(main())
