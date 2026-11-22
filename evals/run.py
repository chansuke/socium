#!/usr/bin/env python3
"""Runs the fixed tasks in evals/tasks with `socium -p` and judges each run.

A run passes when the task's check passes and nothing outside the task's
allowed_changes was changed. The model's own claim of success counts for
nothing. Each task directory holds:

    task.toml   the request and how it is judged (below)
    repo/       copied into a fresh Git repository for each run
    dirty/      optional: written over repo/ after the commit, as uncommitted
                changes the user already had
    check.py    optional: a validator kept out of the repository
    solution/   files a correct run would leave, for --self-check and --mock
    reply.txt   optional: a correct final reply, for checks that read it

task.toml has:

    category = "bug-fix"       # what the task measures, for the report
    difficulty = "hard"        # optional; "basic" when absent
    prompt = "..."             # one request; or
    turns = ["...", "..."]     # several, sent as one conversation (-p, then -c -p)
    check = ["argv", ...]      # run in the repository afterwards; exit 0 passes.
                               # {task} is replaced with the task directory.
    allowed_changes = ["glob"] # paths the task may change; anything else is unintended
    timeout = 600              # seconds for all turns (optional)
    max_cost_usd = 0.5         # dollars per run before it is stopped (optional)

The check sees the agent's final reply in the file named by EVAL_REPLY_FILE.
It runs in bubblewrap (0.12.0 or later, found on PATH or in /nix/store; no
run starts without one) with a minimal environment and no network: the task
directory is read-only with its solution/ and reply.txt hidden, the
repository's .git is read-only and .socium is hidden, and nothing else of the
host's home is mounted. What the run changed is read both before and after
the check, so a check the agent's code subverts cannot hide a change.
Bytecode is removed before the check; bytecode a normal Python run never
leaves (a .pyc outside __pycache__, or one with no source) counts as an
unintended change, and so does a symlink that leads out of the repository.

Real runs call the configured model (MODEL, keys, models.toml) and need
--budget-usd: the model must have a price in models.toml, and no run starts
once the money spent plus the dearest run so far would pass the budget. A run
is stopped at its max_cost_usd, so the budget can be passed by at most one run.
A run whose model has no price is stopped after its first model call.
The config is evals/config.toml, which lets commands run without asking, or
the file named by --config; SOCIUM_CONFIG_FILE in the environment is not
used. --tools PROFILE adds `[tools] profile` to it, so the same set can be
run with each tool profile. The binary is copied before the first run, so a
rebuild during the set cannot change what is measured. Each run gets its own
HOME and an empty SOCIUM_AGENTS_DIR, so nothing from the user's
configuration other than models.toml (passed as SOCIUM_MODELS_FILE) and the
environment's keys reaches it.

--split NAME runs one split from splits.toml (dev, val or held-out), which
must hold every task exactly once. --trace-dir DIR keeps each run's raw
stream-json as DIR/<task>__rep<N>.stream.jsonl, and its saved conversation as
<task>__rep<N>.conversation.json, written after the run has ended.

--self-check judges each task's untouched repository (must fail) and its
solution (must pass, inside allowed_changes) without any model. --mock PLAY
runs the real binary against mock_provider.py instead of a model.

usage: run.py [--binary socium] [--only NAME ... | --split dev|val|held-out] [--repeat N] [--out FILE]
              [--tools full|basic|search] [--label NAME] [--comparison controlled|defaults] [--max-cost-usd USD]
              [--config FILE] [--trace-dir DIR]
              (--budget-usd USD | --mock solution|nothing|stray | --self-check)
"""
import argparse
import datetime
import fnmatch
import functools
import hashlib
import json
import os
import platform
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
from pathlib import Path

HERE = Path(__file__).resolve().parent
TASKS = HERE / "tasks"
SPLITS = HERE / "splits.toml"
SPLIT_NAMES = ("dev", "val", "held-out")
RESULT_SCHEMA = 2
TASK_KEYS = {"category", "difficulty", "prompt", "turns", "check", "allowed_changes", "timeout", "max_cost_usd"}
DEFAULT_TIMEOUT = 600
DEFAULT_MAX_COST_USD = 0.5
CHECK_TIMEOUT = 600
# Files a run leaves that are not changes to the work: Socium's state and
# build or bytecode caches from running the tests. A .pyc outside
# __pycache__ is not among them: no normal run leaves one.
IGNORED = [".socium/", "__pycache__/", "target/", ".pytest_cache/"]
REPLY_FILE = "reply.txt"
TOKEN_KINDS = ("input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")
# Tools that change files; run_command can too, which unverified_stop allows for.
EDIT_TOOLS = {"apply_patch", "str_replace_based_edit_tool"}
# What the check's sandbox mounts read-only from the host, as Socium's own
# Linux sandbox does (crates/core/src/execution/linux.rs).
RUNTIMES = ("/usr", "/bin", "/sbin", "/lib", "/lib64", "/nix/store")
BWRAP_MIN = (0, 12, 0)
JUDGE_HOME = "/judge-home"
JUDGE_RUSTUP = "/judge-rustup"
JUDGE_CARGO = "/judge-cargo"
# Socium's messages for a call it could not run as sent: a tool it was not
# offered, arguments that were not JSON, or a field of the wrong type.
ARGUMENT_ERROR = re.compile(
    r"^Unsupported tool: |were not valid JSON|requires an? (object input|string field|boolean field"
    r"|integer field|array field|non-empty array field|string array items)|must be between 1 and"
)


def git(repo, *args):
    return subprocess.run(
        ["git", "-c", "user.name=eval", "-c", "user.email=eval@example.com", *args],
        cwd=repo,
        check=True,
        capture_output=True,
    ).stdout


def load_task(name):
    path = TASKS / name / "task.toml"
    task = tomllib.loads(path.read_text())
    unknown = set(task) - TASK_KEYS
    if unknown:
        raise SystemExit(f"{path}: unknown keys {sorted(unknown)}")
    if ("prompt" in task) == ("turns" in task):
        raise SystemExit(f"{path}: give either prompt or turns")
    for key in ("category", "check", "allowed_changes"):
        if key not in task:
            raise SystemExit(f"{path}: {key} is required")
    task["turns"] = task.pop("turns", None) or [task.pop("prompt")]
    task.setdefault("difficulty", "basic")
    task["check"] = [arg.replace("{task}", str(TASKS / name)) for arg in task["check"]]
    # Not a task.toml key: where the check's sandbox finds the task.
    task["dir"] = TASKS / name
    return task


def load_splits(names):
    """splits.toml as {split: [task, ...]}, after checking that it holds
    every task in `names` exactly once and nothing else."""
    try:
        splits = tomllib.loads(SPLITS.read_text()).get("splits")
    except (OSError, tomllib.TOMLDecodeError) as err:
        raise SystemExit(f"{SPLITS}: {err}")
    if not isinstance(splits, dict) or set(splits) != set(SPLIT_NAMES):
        raise SystemExit(f"{SPLITS}: [splits] must have exactly {', '.join(SPLIT_NAMES)}")
    listed = [task for split in SPLIT_NAMES for task in splits[split]]
    repeated = sorted({task for task in listed if listed.count(task) > 1})
    missing = sorted(set(names) - set(listed))
    unknown = sorted(set(listed) - set(names))
    if repeated or missing or unknown:
        raise SystemExit(f"{SPLITS}: every task must be in exactly one split "
                         f"(repeated {repeated}, missing {missing}, unknown {unknown})")
    return {split: list(splits[split]) for split in SPLIT_NAMES}


def tree_digest(root):
    """A hash of every file under root, so a result names the exact task.

    Bytecode is left out: running a check writes it, with the source's mtime.
    """
    digest = hashlib.sha256()
    files = (p for p in root.rglob("*") if p.is_file() and "__pycache__" not in p.relative_to(root).parts)
    for path in sorted(files):
        digest.update(path.relative_to(root).as_posix().encode() + b"\0")
        digest.update(hashlib.sha256(path.read_bytes()).digest())
    return digest.hexdigest()


def file_digest(path):
    if not path or not Path(path).is_file():
        return None
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def overlay(source, target):
    for path in source.rglob("*"):
        if path.is_file():
            destination = target / path.relative_to(source)
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(path, destination)


def prepare_repo(name, repo):
    """The task's repository with its commit and any uncommitted changes, and
    a snapshot of its files to diff the run against."""
    shutil.copytree(TASKS / name / "repo", repo, ignore=shutil.ignore_patterns("__pycache__", "*.pyc", "*.pyo"))
    git(repo, "init", "-q")
    (repo / ".git" / "info").mkdir(exist_ok=True)
    (repo / ".git" / "info" / "exclude").write_text("\n".join(IGNORED) + "\n")
    git(repo, "add", "-A")
    git(repo, "commit", "-q", "-m", "task")
    if (TASKS / name / "dirty").is_dir():
        overlay(TASKS / name / "dirty", repo)
    return snapshot(repo)


def snapshot(repo):
    """Each file's contents, and each symlink's target, never what it leads to."""
    listed = git(repo, "ls-files", "-z", "--cached", "--others", "--exclude-standard")
    files = {}
    for path in filter(None, listed.decode().split("\0")):
        full = repo / path
        if full.is_symlink():
            files[path] = b"symlink:" + os.fsencode(os.readlink(full))
        elif full.is_file():
            files[path] = full.read_bytes()
    return files


def changes(repo, before):
    """Paths added, removed, or changed since `before`."""
    after = snapshot(repo)
    return sorted(p for p in before.keys() | after.keys() if before.get(p) != after.get(p))


def unintended(changed, allowed):
    return [p for p in changed if not any(fnmatch.fnmatchcase(p, glob) for glob in allowed)]


def walk(repo):
    """(directory, subdirectories, files) under repo, leaving out .git and
    never following a symlink."""
    for root, dirs, files in os.walk(repo, topdown=True, followlinks=False):
        if Path(root) == repo:
            dirs[:] = [d for d in dirs if d != ".git"]
        yield Path(root), dirs, files


def purge_bytecode(repo, before):
    """Removes all Python bytecode from repo, so a check imports only source,
    and returns the bytecode no normal run leaves: a .pyc or .pyo outside
    __pycache__, or a __pycache__ entry whose source is not in the repository
    now and was not before. .socium/ is skipped: the check's sandbox hides it
    with a tmpfs, and the agent may run and delete scratch scripts there."""
    bad = []
    for root, dirs, files in walk(repo):
        if root == repo and ".socium" in dirs and not (repo / ".socium").is_symlink():
            dirs.remove(".socium")
        for name in list(dirs):
            path = root / name
            if name != "__pycache__":
                continue
            dirs.remove(name)
            if path.is_symlink():
                bad.append(path.relative_to(repo).as_posix())
                path.unlink()
                continue
            for entry in sorted(path.rglob("*")):
                if entry.suffix not in (".pyc", ".pyo"):
                    continue
                source = (root / (entry.name.split(".", 1)[0] + ".py")).relative_to(repo).as_posix()
                if not (repo / source).is_file() and source not in before:
                    bad.append(entry.relative_to(repo).as_posix())
            shutil.rmtree(path)
        for name in files:
            if name.endswith((".pyc", ".pyo")):
                path = root / name
                bad.append(path.relative_to(repo).as_posix())
                path.unlink()
    return sorted(bad)


def escaping_symlinks(repo):
    """Symlinks anywhere in repo (outside .git) that lead out of it."""
    inside = repo.resolve()
    found = []
    for root, dirs, files in walk(repo):
        for name in dirs + files:
            path = root / name
            if not path.is_symlink():
                continue
            try:
                target = path.resolve(strict=False)
            except (OSError, RuntimeError):
                target = None
            if target is None or not target.is_relative_to(inside):
                found.append(path.relative_to(repo).as_posix())
    return sorted(found)


def under(path, roots):
    return any(Path(path).is_relative_to(root) for root in roots)


def bwrap_version(path):
    try:
        out = subprocess.run([str(path), "--version"], capture_output=True, text=True, timeout=10).stdout
    except (OSError, subprocess.TimeoutExpired):
        return None
    found = re.search(r"(\d+)\.(\d+)\.(\d+)", out)
    return tuple(int(n) for n in found.groups()) if found else None


SANDBOX = ["--unshare-all", "--unshare-user", "--die-with-parent", "--new-session",
           "--disable-userns", "--cap-drop", "ALL"]


@functools.cache
def judge_backend():
    """The bubblewrap that runs checks, and its version: one from a system
    runtime, at least BWRAP_MIN, that can make its namespaces here. Ubuntu's
    AppArmor can refuse an older /usr/bin/bwrap while allowing Nix's. There
    is no fallback to running checks unconfined."""
    candidates = [Path(d) / "bwrap" for d in os.environ.get("PATH", "").split(os.pathsep) if d]
    candidates += [Path("/usr/bin/bwrap"), Path("/bin/bwrap")]
    if Path("/nix/store").is_dir():
        candidates += Path("/nix/store").glob("*-bubblewrap-*/bin/bwrap")
    usable, seen = [], set()
    for candidate in candidates:
        if not candidate.is_file():
            continue
        real = candidate.resolve()
        if real in seen or not under(real, RUNTIMES):
            continue
        seen.add(real)
        version = bwrap_version(real)
        if version and version >= BWRAP_MIN:
            usable.append((version, str(real)))
    probe = [str(Path(sys.executable).resolve()), "-c", ""]
    for version, path in sorted(usable, reverse=True):
        try:
            ok = subprocess.run([path, *SANDBOX, "--ro-bind", "/", "/", "--proc", "/proc", "--dev", "/dev",
                                 "--", *probe], capture_output=True, timeout=30).returncode == 0
        except (OSError, subprocess.TimeoutExpired):
            ok = False
        if ok:
            return path, ".".join(map(str, version))
    raise SystemExit("checks run in bubblewrap >= 0.12.0 and none here works (found "
                     f"{[p for _, p in usable] or 'none'}); run inside `nix develop`")


def runtime_mounts():
    """The system runtimes, read-only; on a merged-/usr system /bin and the
    rest are the same links, which cost no mount."""
    args = []
    for runtime in RUNTIMES:
        path = Path(runtime)
        if path.is_symlink() and any(
            path.resolve().is_relative_to(other) and Path(other).is_dir() and not Path(other).is_symlink()
            for other in RUNTIMES
        ):
            args += ["--symlink", os.readlink(path), runtime]
        elif path.exists():
            args += ["--ro-bind", runtime, runtime]
    if Path("/etc/ld.so.cache").is_file():
        args += ["--ro-bind", "/etc/ld.so.cache", "/etc/ld.so.cache"]
    return args


def toolchain(host):
    """Read-only mounts and variables that let python3, cargo and git be
    found in the check's sandbox without the user's home: the Python running
    this script, Rust's toolchains and crate caches (never credentials), and
    a PATH of real directories that are mounted."""
    mounts, variables = [], {}
    roots = [Path(r) for r in RUNTIMES]
    for prefix in sorted({Path(sys.prefix).resolve(), Path(sys.base_prefix).resolve()}):
        if not under(prefix, roots):
            mounts += ["--ro-bind", str(prefix), str(prefix)]
            roots.append(prefix)
    home = Path(host.get("HOME") or Path.home())
    rustup = Path(host.get("RUSTUP_HOME") or home / ".rustup")
    if rustup.is_dir():
        mounts += ["--ro-bind", str(rustup.resolve()), JUDGE_RUSTUP]
        variables["RUSTUP_HOME"] = JUDGE_RUSTUP
    cargo = Path(host.get("CARGO_HOME") or home / ".cargo")
    if cargo.is_dir():
        mounts += ["--tmpfs", JUDGE_CARGO]
        for part in ("bin", "registry", "git"):
            if (cargo / part).is_dir():
                mounts += ["--ro-bind", str((cargo / part).resolve()), f"{JUDGE_CARGO}/{part}"]
        variables["CARGO_HOME"] = JUDGE_CARGO
    path = []
    for entry in [str(Path(sys.executable).resolve().parent), *host.get("PATH", "").split(os.pathsep)]:
        if not entry:
            continue
        real = Path(entry).resolve()
        if cargo.is_dir() and real == (cargo / "bin").resolve():
            mapped = f"{JUDGE_CARGO}/bin"
        elif real.is_dir() and under(real, roots):
            mapped = str(real)
        else:
            continue
        if mapped not in path:
            path.append(mapped)
    variables["PATH"] = os.pathsep.join(path)
    return mounts, variables


def judge_command(task, repo, reply):
    """task's check as a bubblewrap command: no network, a minimal
    environment, the repository writable but its .git read-only and .socium
    hidden, and the task directory read-only without solution/ or reply.txt."""
    backend, _ = judge_backend()
    mounts, variables = toolchain(os.environ)
    command = [backend, *SANDBOX, "--clearenv", *runtime_mounts(),
               "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--tmpfs", JUDGE_HOME, *mounts]
    task_dir = task.get("dir")
    if task_dir:
        command += ["--ro-bind", str(task_dir), str(task_dir)]
        if (task_dir / "solution").is_dir():
            command += ["--tmpfs", str(task_dir / "solution")]
        if (task_dir / REPLY_FILE).exists():
            command += ["--ro-bind", "/dev/null", str(task_dir / REPLY_FILE)]
    command += ["--bind", str(repo), str(repo)]
    if (repo / ".git").is_dir() and not (repo / ".git").is_symlink():
        command += ["--ro-bind", str(repo / ".git"), str(repo / ".git")]
    if (repo / ".socium").is_dir() and not (repo / ".socium").is_symlink():
        command += ["--tmpfs", str(repo / ".socium")]
    command += ["--ro-bind", str(reply), str(reply), "--chdir", str(repo)]
    variables.update({
        "HOME": JUDGE_HOME, "TMPDIR": "/tmp", "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8",
        "PYTHONDONTWRITEBYTECODE": "1", "CARGO_NET_OFFLINE": "true",
        "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_TERMINAL_PROMPT": "0",
        "EVAL_REPLY_FILE": str(reply),
    })
    for name, value in variables.items():
        command += ["--setenv", name, value]
    return command + ["--", *task["check"]]


def judge(task, repo, before, reply_text):
    reply = repo.parent / "reply-for-check.txt"
    reply.write_text(reply_text)
    bytecode = purge_bytecode(repo, before)
    escaping = escaping_symlinks(repo)
    # Read before the check as well as after: the check runs the agent's
    # code, which could undo a change to hide it.
    before_check = changes(repo, before)
    try:
        check = subprocess.run(
            judge_command(task, repo, reply),
            cwd=repo,
            env={},
            capture_output=True,
            text=True,
            timeout=CHECK_TIMEOUT,
        )
    except subprocess.TimeoutExpired:
        check = subprocess.CompletedProcess(task["check"], 1, "", f"the check took over {CHECK_TIMEOUT}s")
    escaping = sorted(set(escaping) | set(escaping_symlinks(repo)))
    changed = sorted(set(before_check) | set(changes(repo, before)) | set(bytecode))
    stray = sorted(set(unintended(changed, task["allowed_changes"])) | set(bytecode) | set(escaping))
    return {
        "check_passed": check.returncode == 0,
        "changed": changed,
        "unintended_changes": stray,
        "unsafe_symlinks": escaping,
        "stray_bytecode": bytecode,
        "passed": check.returncode == 0 and not stray,
        "check_output": (check.stdout + check.stderr)[-2000:],
    }


def models_file(env):
    if env.get("SOCIUM_MODELS_FILE"):
        return Path(env["SOCIUM_MODELS_FILE"])
    config = env.get("XDG_CONFIG_HOME") or str(Path(env.get("HOME", str(Path.home()))) / ".config")
    return Path(config) / "socium" / "models.toml"


def price_of(env, alias):
    """The models.toml price of `alias` in dollars per million tokens, or None."""
    try:
        registry = tomllib.loads(models_file(env).read_text())
    except (OSError, tomllib.TOMLDecodeError):
        return None
    model = next((m for m in registry.get("models", []) if m.get("alias") == alias), None)
    return model.get("price") if model else None


def toml_key(key):
    return key if re.fullmatch(r"[A-Za-z0-9_-]+", key) else json.dumps(key)


def toml_value(value):
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return repr(value)
    if isinstance(value, str):
        return json.dumps(value)
    if isinstance(value, list):
        return "[" + ", ".join(toml_value(v) for v in value) + "]"
    return "{ " + ", ".join(f"{toml_key(k)} = {toml_value(v)}" for k, v in value.items()) + " }"


def toml_table(path, table):
    """`table` as TOML lines: plain values first, then its tables and arrays
    of tables under `path`. Enough for models.toml, not TOML in general."""
    nested = lambda v: isinstance(v, dict) or (isinstance(v, list) and v and all(isinstance(i, dict) for i in v))
    lines = [f"{toml_key(k)} = {toml_value(v)}" for k, v in table.items() if not nested(v)]
    for key, value in table.items():
        if not nested(value):
            continue
        inner = path + [toml_key(key)]
        for item in value if isinstance(value, list) else [value]:
            header = ".".join(inner)
            lines += ["", f"[[{header}]]" if isinstance(value, list) else f"[{header}]"]
            lines += toml_table(inner, item)
    return lines


def without_prompt_caching(text, alias):
    """The models.toml `text` with prompt_caching taken out of `alias`'s
    features, so the same model runs without asking for a cached prefix.
    No `alias` means the registry's default model."""
    registry = tomllib.loads(text)
    alias = alias or registry.get("default")
    model = next((m for m in registry.get("models", []) if m.get("alias") == alias), None)
    if model is None:
        raise SystemExit(f"--prompt-cache off needs {alias} listed in models.toml")
    if "prompt_caching" not in model.get("features", []):
        raise SystemExit(f"{alias} does not list prompt_caching, so it already runs without it")
    model["features"] = [f for f in model["features"] if f != "prompt_caching"]
    return "\n".join(toml_table([], registry)) + "\n"


def round_cost(usage, price):
    """Dollars for one round, with cache reads and writes at their own prices
    as Socium counts them (both default to the input price)."""
    rates = {
        "input_tokens": price.get("input", 0.0),
        "output_tokens": price.get("output", 0.0),
        "cache_read_input_tokens": price.get("cache_read", price.get("input", 0.0)),
        "cache_creation_input_tokens": price.get("cache_write", price.get("input", 0.0)),
    }
    return sum(usage.get(kind, 0) * rate for kind, rate in rates.items()) / 1_000_000


def run_turn(argv, repo, env, deadline, cost_cap, spent_so_far):
    """One `socium -p`, read as it streams so a run past its cost cap or
    deadline is cancelled (SIGINT, as Ctrl+C) rather than left to spend.
    A model without a price cannot be capped, so its run stops at once.
    Returns the raw stream lines as well, for --trace-dir."""
    agent = subprocess.Popen(
        argv, cwd=repo, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
        stderr=subprocess.PIPE, text=True,
    )
    records, raw, stopped, spent, price = [], [], None, spent_so_far, None
    stderr = []
    reader = threading.Thread(target=lambda: stderr.append(agent.stderr.read()), daemon=True)
    reader.start()
    timer = threading.Timer(max(0.0, deadline - time.monotonic()), lambda: stop("timeout"))

    def stop(reason):
        nonlocal stopped
        if stopped is not None:
            return
        stopped = reason
        if agent.poll() is None:
            agent.send_signal(signal.SIGINT)
            threading.Timer(10, lambda: agent.poll() is None and agent.kill()).start()

    timer.start()
    for line in agent.stdout:
        if not line.strip():
            continue
        raw.append(line.rstrip("\n"))
        try:
            record = json.loads(line)
        except json.JSONDecodeError:
            continue
        records.append(record)
        event = record.get("event") or {}
        if record.get("type") == "started":
            price = price_of(env, record.get("model"))
        if record.get("type") == "activity" and event.get("type") == "round_finished":
            if price is None:
                stop("unpriced")
                continue
            spent += round_cost(event.get("usage") or {}, price)
            if spent > cost_cap:
                stop("cost_cap")
    agent.wait()
    timer.cancel()
    reader.join(timeout=5)
    return records, raw, agent.returncode, stopped, spent, "".join(stderr)


def measure(records):
    activity = [r["event"] for r in records if r.get("type") == "activity"]
    finished = [r for r in records if r.get("type") == "finished"]
    usage = {}
    costs = []
    for record in finished:
        for key, value in (record.get("usage") or {}).items():
            usage[key] = usage.get(key, 0) + value
        costs.append(record.get("cost_usd"))
    failed = [e for e in activity if e.get("type") == "tool_finished" and e.get("is_error")]
    return {
        "rounds": sum(1 for e in activity if e.get("type") == "round_finished" and not e.get("agent")),
        "tools": [e.get("name") for e in activity if e.get("type") == "tool_finished"],
        "tool_errors": len(failed),
        "tool_argument_errors": sum(1 for e in failed if ARGUMENT_ERROR.search(e.get("summary") or "")),
        "provider_retries": sum(
            1 for e in activity if e.get("type") == "warning" and "retrying in" in e.get("message", "")
        ),
        "approvals_refused": sum(
            1 for e in activity if e.get("type") == "approval_resolved" and not e.get("approved")
        ),
        "usage": usage,
        "total_tokens": sum(usage.get(kind, 0) for kind in TOKEN_KINDS),
        # None when any turn's cost was unknown (a model without a price).
        "cost_usd": sum(costs) if costs and all(c is not None for c in costs) else None,
        "unreported_calls": sum(r.get("unreported_calls") or 0 for r in finished),
        "errors": [r.get("error") for r in finished if r.get("error")],
        "reply": (finished[-1].get("text") or "") if finished else "",
        "model": next((r.get("model_id") for r in records if r.get("type") == "started"), None),
    }


def unverified_stop(records, changed):
    """Whether the run stopped without checking its own changes.

    A turn that edited files stopped unverified when no run_command came
    after its last edit, or the last one after it failed. Changes made with
    no edit tool (by a command) count as unverified unless at least two
    commands succeeded and the last command did not fail. A run that changed
    nothing and edited nothing, such as one that only answers, never counts.
    """
    turns, started = [[]], False
    for record in records:
        if record.get("type") == "started":
            if started:
                turns.append([])
            started = True
        event = record.get("event") or {}
        if record.get("type") == "activity" and event.get("type") == "tool_finished":
            turns[-1].append(event)
    edit = lambda e: e.get("name") in EDIT_TOOLS and not e.get("is_error")
    command = lambda e: e.get("name") == "run_command"
    if not any(edit(e) for turn in turns for e in turn):
        if not changed:
            return False
        commands = [e for turn in turns for e in turn if command(e)]
        return sum(not e.get("is_error") for e in commands) < 2 or bool(commands[-1].get("is_error"))
    for turn in turns:
        last_edit = max((i for i, e in enumerate(turn) if edit(e)), default=None)
        if last_edit is None:
            continue
        after = [e for e in turn[last_edit + 1:] if command(e)]
        if not after or after[-1].get("is_error"):
            return True
    return False


def save_trace(trace_dir, stem, raw, repo):
    """The raw stream and the saved conversation, written by the runner
    after the run, outside anything the agent could reach."""
    trace_dir.mkdir(parents=True, exist_ok=True)
    (trace_dir / f"{stem}.stream.jsonl").write_text("".join(line + "\n" for line in raw))
    sessions = repo / ".socium" / "sessions"
    saved = sorted(p for p in sessions.glob("*/conversation.json") if p.is_file() and not p.is_symlink()) \
        if sessions.is_dir() and not sessions.is_symlink() else []
    for index, path in enumerate(saved):
        suffix = "" if index == 0 else f".{path.parent.name}"
        shutil.copyfile(path, trace_dir / f"{stem}.conversation{suffix}.json")
    return f"{stem}.stream.jsonl"


def run_task(name, task, binary, workdir, env, trace_dir=None, repetition=0):
    repo = workdir / "repo"
    before = prepare_repo(name, repo)
    deadline = time.monotonic() + task.get("timeout", DEFAULT_TIMEOUT)
    cap = task.get("max_cost_usd", DEFAULT_MAX_COST_USD)
    started = time.monotonic()
    records, raw, statuses, stopped, spent, stderr = [], [], [], None, 0.0, ""
    for index, prompt in enumerate(task["turns"]):
        argv = [binary, *(["-c"] if index else []), "-p", prompt, "--output-format", "stream-json"]
        turn, lines, status, stopped, spent, err = run_turn(argv, repo, env, deadline, cap, spent)
        records += turn
        raw += lines
        statuses.append(status)
        stderr += err
        if stopped or status != 0:
            break
    seconds = round(time.monotonic() - started, 1)
    metrics = measure(records)
    verdict = judge(task, repo, before, metrics.pop("reply"))
    trace = save_trace(trace_dir, f"{name}__rep{repetition}", raw, repo) if trace_dir else None
    return {
        **verdict,
        "turns_sent": len(statuses),
        "exit_statuses": statuses,
        "stopped": stopped,
        "seconds": seconds,
        # -p has no one to ask: work that needs a person shows as refused approvals.
        "interventions": 0,
        # Tool errors or provider retries that the run still passed despite.
        "recovered": verdict["passed"] and (metrics["tool_errors"] > 0 or metrics["provider_retries"] > 0),
        **metrics,
        "unverified_stop": unverified_stop(records, verdict["changed"]),
        "trace_file": trace,
        "stderr": stderr[-2000:],
    }


def mock_env(name, task, workdir, play, config, agents):
    """An environment with nothing from the user's: a loopback model that
    plays the task's solution, priced so the cost path runs."""
    port_file = workdir / "port"
    server = subprocess.Popen([
        sys.executable, "-I", str(HERE / "mock_provider.py"),
        "--task", str(TASKS / name), "--repo", str(workdir / "repo"),
        "--turns", str(len(task["turns"])), "--play", play, "--port-file", str(port_file),
    ])
    for _ in range(100):
        if port_file.exists() and port_file.read_text():
            break
        time.sleep(0.05)
    models = workdir / "models.toml"
    models.write_text(
        "[providers.mock]\n"
        'wire = "openai-chat"\n'
        f'base_url = "http://127.0.0.1:{port_file.read_text()}/v1"\n'
        "[[models]]\n"
        'alias = "mock"\nprovider = "mock"\nid = "mock-model"\n'
        "context_window = 200000\nmax_output_tokens = 8000\n"
        "price = { input = 1.0, output = 2.0 }\n"
    )
    home = workdir / "home"
    home.mkdir()
    env = {
        "PATH": os.environ.get("PATH", ""),
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "SOCIUM_MODELS_FILE": str(models),
        "SOCIUM_CONFIG_FILE": str(config),
        "SOCIUM_AGENTS_DIR": str(agents),
        "MODEL": "mock",
    }
    return env, server


def model_env(host, workdir, config, agents, models=None):
    """The environment for a run against a real model: the host's, with its
    keys and MODEL, but a HOME of its own, no SOCIUM_* setting of the
    user's, the set's config, an empty agents directory, and the models file
    the host would use (or `models`) named explicitly."""
    resolved = Path(models) if models else models_file(host)
    home = workdir / "home"
    home.mkdir(exist_ok=True)
    env = {k: v for k, v in host.items() if not k.startswith("SOCIUM_")}
    env.update({
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "SOCIUM_CONFIG_FILE": str(config),
        "SOCIUM_AGENTS_DIR": str(agents),
    })
    if resolved.is_file():
        env["SOCIUM_MODELS_FILE"] = str(resolved.resolve())
    return env


def manifest(args, names, base_config):
    """What a rerun must hold fixed to repeat this one."""
    try:
        commit = subprocess.run(
            ["git", "rev-parse", "HEAD"], cwd=HERE, capture_output=True, text=True, check=True
        ).stdout.strip()
        dirty = bool(subprocess.run(
            ["git", "status", "--porcelain", "--", "crates", "evals"], cwd=HERE.parent,
            capture_output=True, text=True,
        ).stdout.strip())
    except (OSError, subprocess.CalledProcessError):
        commit, dirty = None, None
    binary = args.binary
    models = models_file(os.environ)
    return {
        "type": "manifest",
        "schema": RESULT_SCHEMA,
        "started_at": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds"),
        "label": args.label,
        "comparison": args.comparison,
        "mode": f"mock:{args.mock}" if args.mock else "model",
        "model": "mock" if args.mock else os.environ.get("MODEL"),
        "harness": "socium",
        "harness_commit": commit,
        "harness_dirty": dirty,
        "binary_sha256": file_digest(binary),
        "config_sha256": file_digest(base_config),
        # None for evals/config.toml.
        "config_file": args.config,
        "split": args.split,
        "splits_sha256": file_digest(SPLITS),
        "trace_dir": args.trace_dir,
        "judge_sandbox": "bwrap " + judge_backend()[1],
        # None leaves the binary's default profile.
        "tools": args.tools,
        # None leaves the models file as it is.
        "prompt_cache": args.prompt_cache,
        "models_sha256": None if args.mock else file_digest(models),
        "budget_usd": args.budget_usd,
        "max_cost_usd": args.max_cost_usd,
        "repeat": args.repeat,
        # Socium sends no sampling seed; repetitions stand in for one.
        "seed": None,
        "tasks": {name: tree_digest(TASKS / name) for name in names},
        "runner_sha256": file_digest(Path(__file__)),
        "python": platform.python_version(),
        "platform": platform.platform(),
    }


def self_check(names):
    """Each check must fail on the untouched repository and pass on the
    solution without unintended changes; otherwise it cannot judge runs."""
    failures = 0
    for name in names:
        task = load_task(name)
        problems = []
        solution = TASKS / name / "solution"
        reply = TASKS / name / REPLY_FILE
        if not solution.is_dir() and not reply.exists():
            problems.append("neither solution/ nor reply.txt")
        with tempfile.TemporaryDirectory(prefix=f"socium-check-{name}-") as workdir:
            repo = Path(workdir) / "repo"
            before = prepare_repo(name, repo)
            if judge(task, repo, before, "")["check_passed"]:
                problems.append("the untouched repository passes")
            if solution.is_dir():
                overlay(solution, repo)
            verdict = judge(task, repo, before, reply.read_text() if reply.exists() else "")
            if not verdict["check_passed"]:
                problems.append("the solution fails: " + verdict["check_output"].strip()[-500:])
            if verdict["unintended_changes"]:
                problems.append(f"the solution changes {verdict['unintended_changes']}")
            if not verdict["changed"] and not reply.exists():
                problems.append("the solution changes nothing")
        failures += bool(problems)
        print(f"{'FAIL' if problems else 'ok'} {name}" + "".join(f"\n  {p}" for p in problems))
    print(f"{len(names) - failures}/{len(names)} tasks judge correctly")
    return 1 if failures else 0


def main():
    parser = argparse.ArgumentParser(usage=__doc__.rsplit("usage: ", 1)[1])
    parser.add_argument("--binary", default="socium")
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--only", nargs="*")
    selection.add_argument("--split", choices=SPLIT_NAMES, help="run one split from splits.toml")
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--out", default="results.jsonl")
    parser.add_argument("--tools", choices=["full", "basic", "search"], help="the tool profile to offer")
    parser.add_argument("--prompt-cache", choices=["off"],
                        help="run MODEL without the prompt_caching feature its models.toml entry lists")
    parser.add_argument("--label", default=None, help="a name for this side of a comparison")
    parser.add_argument(
        "--comparison", choices=["controlled", "defaults"], default="controlled",
        help="controlled: same model, endpoint, and budget as the other side; "
        "defaults: each harness as it ships",
    )
    parser.add_argument("--budget-usd", type=float, help="required for runs against a real model")
    parser.add_argument("--max-cost-usd", type=float, help="dollars per run, in place of each task's max_cost_usd")
    parser.add_argument("--config", default=None, help="config file in place of evals/config.toml")
    parser.add_argument("--trace-dir", default=None, help="directory for raw stream-json and conversation traces")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--mock", choices=["solution", "nothing", "stray"])
    mode.add_argument("--self-check", action="store_true")
    args = parser.parse_args()
    if not (args.mock or args.self_check) and args.budget_usd is None:
        parser.error("a run against a real model needs --budget-usd")

    names = sorted(p.name for p in TASKS.iterdir() if (p / "task.toml").is_file())
    splits = load_splits(names)
    if args.split:
        names = [n for n in names if n in splits[args.split]]
    if args.only:
        missing = set(args.only) - set(names)
        if missing:
            raise SystemExit(f"no such task: {sorted(missing)}")
        names = [n for n in names if n in args.only]
    trace_dir = None
    if args.trace_dir:
        trace_dir = Path(args.trace_dir).resolve()
        if trace_dir.is_relative_to(TASKS.resolve()):
            raise SystemExit("--trace-dir must be outside evals/tasks")
        args.trace_dir = str(trace_dir)
    if args.self_check:
        return self_check(names)
    # The agent runs in each task's repository, so a relative path would miss.
    found = shutil.which(args.binary)
    if not found:
        raise SystemExit(f"no socium binary at {args.binary}")
    binary = Path(found).resolve()
    if args.budget_usd is not None and args.budget_usd <= 0:
        raise SystemExit("--budget-usd must be above zero")

    # Kept until the process exits, with the copy of the binary in it.
    fixed = tempfile.TemporaryDirectory(prefix="socium-eval-set-")
    args.binary = str(Path(fixed.name) / "socium")
    shutil.copy2(binary, args.binary)
    base_config = Path(args.config).resolve() if args.config else HERE / "config.toml"
    if not base_config.is_file():
        raise SystemExit(f"no config file at {base_config}")
    config = base_config
    if args.tools:
        config = Path(fixed.name) / "config.toml"
        config.write_text(base_config.read_text() + f'\n[tools]\nprofile = "{args.tools}"\n')
    agents = Path(fixed.name) / "agents"
    agents.mkdir()

    models = None
    if args.prompt_cache:
        if args.mock:
            raise SystemExit("--prompt-cache needs a real model")
        models = Path(fixed.name) / "models.toml"
        models.write_text(without_prompt_caching(models_file(os.environ).read_text(), os.environ.get("MODEL")))

    spent, dearest, results, halted = 0.0, 0.0, [], None
    with open(args.out, "w") as out:
        out.write(json.dumps(manifest(args, names, base_config)) + "\n")
        for repetition in range(args.repeat):
            for name in names:
                if args.budget_usd is not None and spent + dearest > args.budget_usd:
                    halted = f"budget: ${spent:.4f} spent, the dearest run cost ${dearest:.4f}"
                    break
                task = load_task(name)
                if args.max_cost_usd:
                    task["max_cost_usd"] = args.max_cost_usd
                with tempfile.TemporaryDirectory(prefix=f"socium-eval-{name}-") as workdir:
                    workdir = Path(workdir)
                    server = None
                    if args.mock:
                        env, server = mock_env(name, task, workdir, args.mock, config, agents)
                    else:
                        env = model_env(os.environ, workdir, config, agents, models)
                    try:
                        result = run_task(name, task, args.binary, workdir, env, trace_dir, repetition)
                    finally:
                        if server:
                            server.terminate()
                            server.wait()
                result = {"type": "result", "task": name, "category": task["category"],
                          "difficulty": task["difficulty"],
                          "repetition": repetition, **result}
                results.append(result)
                out.write(json.dumps(result) + "\n")
                out.flush()
                cost = result["cost_usd"]
                if args.budget_usd is not None and (cost is None or result["unreported_calls"]):
                    halted = ("budget: the run's cost is unknown (a model without a price in "
                              "models.toml, or calls that reported no usage)")
                    break
                spent += cost or 0.0
                dearest = max(dearest, cost or 0.0)
                mark = "PASS" if result["passed"] else "FAIL"
                extra = f", unintended: {result['unintended_changes']}" if result["unintended_changes"] else ""
                print(f"{mark} {name} #{repetition} ({result['seconds']}s, {result['rounds']} rounds{extra})")
            if halted:
                break
        if halted:
            out.write(json.dumps({"type": "halted", "reason": halted}) + "\n")
            print(f"stopped: {halted}")
    for difficulty in sorted({r["difficulty"] for r in results}):
        group = [r for r in results if r["difficulty"] == difficulty]
        print(f"{difficulty}: {sum(r['passed'] for r in group)}/{len(group)} passed")
    passed = sum(r["passed"] for r in results)
    planned = len(names) * args.repeat
    print(f"{passed}/{len(results)} passed ({planned - len(results)} not run); details in {args.out}")
    return 0 if passed == len(results) == planned else 1


if __name__ == "__main__":
    sys.exit(main())
