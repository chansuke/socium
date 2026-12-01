"""Runs agents, and the code they wrote, cut off from this machine.

Agents and checks run in containers that have no network, no capabilities
and no process table but their own. A container sees only what is mounted in
it: the Nix store paths it needs (never the whole store, where copies of this
repository hold every task's answers) and the files of its own run. Its
environment holds only what is passed to it.

There are two kinds. Docker runs Codex, dsh and every check. Socium needs
user namespaces for its own sandbox, which Docker would allow only with less
protection, so it runs in bubblewrap, with its sandbox inside. Both kinds
have the same tools on PATH and the same limits on memory and processes.
"""
import hashlib
import json
import os
import shutil
import signal
import subprocess
import tempfile
import threading
import time
import uuid
from dataclasses import dataclass, replace
from pathlib import Path

from run import CHECK_TIMEOUT, TASKS

HERE = Path(__file__).resolve().parent
STORE = Path("/nix/store")
WORK, EVAL = "/work", "/eval"
MEMORY_BYTES = 8 * 1024**3
MAX_PROCESSES = 2048
# The most that is kept of what a process prints, for each stream.
MAX_OUTPUT_BYTES = 32 * 1024 * 1024
STOP_SECONDS = 60
# How long a container whose runner is gone may outlive its time limit.
ORPHAN_SECONDS = 60
PROBE_SECONDS = 600
# The first line that a container prints to stderr, once it has started.
STARTED = "harness-eval: started"
# The container's name; nothing with another name is ever stopped.
NAME_PREFIX = "harness-eval-"
# What the commands that start containers need to find their services.
HOST_VARIABLES = ("PATH", "HOME", "USER", "LANG", "DOCKER_HOST", "NIX_REMOTE", "XDG_RUNTIME_DIR",
                  "DBUS_SESSION_BUS_ADDRESS")
# The files of a task that its check may read.
NOT_FOR_CHECKS = {"solution", "reply.txt", "task.toml", "__pycache__"}


class ContainmentError(Exception):
    """Something could not be run, or kept out, as this module promises."""


def host_env():
    return {name: os.environ[name] for name in HOST_VARIABLES if name in os.environ}


def host_command(*command):
    done = subprocess.run(command, env=host_env(), stdin=subprocess.DEVNULL, capture_output=True, text=True)
    if done.returncode != 0:
        raise ContainmentError(f"{' '.join(command[:3])} failed: {done.stderr.strip()[-300:]}")
    return done.stdout


def store_root(path):
    """The store path that holds `path`, after following links."""
    real = Path(os.path.realpath(path))
    if STORE not in real.parents:
        raise ContainmentError(f"{path} is not in the Nix store")
    return str(STORE / real.relative_to(STORE).parts[0])


def closure(paths):
    """The store paths that `paths` need at run time, themselves included."""
    return sorted(set(host_command("nix", "path-info", "-r", *paths).split()))


@dataclass(frozen=True)
class Mount:
    source: object
    target: str
    writable: bool = False


@dataclass(frozen=True)
class Tools:
    """The programs that every agent and check has on its PATH."""

    path: str
    closure: tuple
    python: str
    shell: str
    env: str
    timeout: str
    bwrap: str

    @classmethod
    def from_path(cls, search_path):
        """The Nix store's programs on `search_path`, and no others."""
        folders = [folder for folder in dict.fromkeys(search_path.split(":"))
                   if folder.startswith(f"{STORE}/") and os.path.isdir(folder)]
        path = ":".join(folders)
        found = {}
        for name, program in (("python", "python3"), ("shell", "bash"), ("env", "env"), ("timeout", "timeout"),
                              ("bwrap", "bwrap")):
            program = shutil.which(program, path=path)
            if not program:
                raise ContainmentError(f"no {name} from the Nix store on PATH; run this in `nix develop`")
            found[name] = os.path.realpath(program) if name == "bwrap" else program
        return cls(path=path, closure=tuple(closure([store_root(folder) for folder in folders])), **found)

    def mounts(self):
        return [Mount(path, path) for path in self.closure]


@dataclass(frozen=True)
class Finished:
    status: int
    stdout: str
    stderr: str
    timed_out: bool


class Container:
    """One kind of container, and those of that kind that are running."""

    def __init__(self, tools):
        self.tools = tools
        self.lock = threading.Lock()
        self.running = set()
        self.closed = False

    def stop_all(self):
        """Stops every container of this kind and starts no more."""
        with self.lock:
            self.closed = True
            names = list(self.running)
        for name in names:
            self.stop(name)

    def visible_answers(self, mounts):
        """The answers that can be read in a container with these mounts."""
        with tempfile.TemporaryDirectory(prefix="heval-probe-") as tmp:
            fingerprints = Path(tmp) / "fingerprints.json"
            fingerprints.write_text(json.dumps(answer_fingerprints()))
            extra = [Mount(HERE / "answer_probe.py", f"{EVAL}/answer_probe.py"),
                     Mount(fingerprints, f"{EVAL}/fingerprints.json")]
            done = run_contained(self, [*mounts, *extra], {"PATH": self.tools.path}, "/",
                                 [self.tools.python, "-B", f"{EVAL}/answer_probe.py", f"{EVAL}/fingerprints.json"],
                                 PROBE_SECONDS)
        *found, last = done.stdout.splitlines() or [""]
        if done.status != 0 or last != "done":
            raise ContainmentError(f"could not look for answers in {self.kind}: {done.stderr[-300:]}")
        return found


class Docker(Container):
    kind = "docker"

    def __init__(self, image, tools):
        super().__init__(tools)
        # A tag can move to another image during an evaluation.
        (inspected,) = json.loads(host_command("docker", "image", "inspect", image))
        self.image = inspected["Id"]

    def argv(self, name, mounts, env, cwd, command):
        # With --init, the command is not process 1, for which Linux ignores
        # signals such as SIGALRM unless the program handles them.
        argv = ["docker", "run", "--rm", "--init", "--pull", "never", "--name", name, "--network", "none",
                "--cap-drop", "ALL", "--security-opt", "no-new-privileges", "--pids-limit", str(MAX_PROCESSES),
                "--memory", str(MEMORY_BYTES), "--memory-swap", str(MEMORY_BYTES),
                "--user", f"{os.getuid()}:{os.getgid()}", "--workdir", cwd]
        for mount in mounts:
            argv += ["--mount", f"type=bind,source={mount.source},target={mount.target}"
                     + ("" if mount.writable else ",readonly")]
        for key, value in env.items():
            argv += ["--env", f"{key}={value}"]
        return [*argv, "--entrypoint", command[0], self.image, *command[1:]]

    def stop(self, name):
        subprocess.run(["docker", "kill", name], env=host_env(), stdin=subprocess.DEVNULL, capture_output=True)

    def remove(self, name):
        """Docker removes it, because of --rm."""


class Bubblewrap(Container):
    kind = "bubblewrap"

    def argv(self, name, mounts, env, cwd, command):
        argv = ["systemd-run", "--user", "--scope", "--quiet", "--collect", f"--unit={name}",
                "--property", f"MemoryMax={MEMORY_BYTES}", "--property", "MemorySwapMax=0",
                "--property", f"TasksMax={MAX_PROCESSES}", "--",
                self.tools.bwrap, "--unshare-all", "--unshare-user", "--die-with-parent", "--new-session",
                "--cap-drop", "ALL", "--clearenv", "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp",
                "--symlink", self.tools.shell, "/bin/sh", "--symlink", self.tools.env, "/usr/bin/env"]
        for mount in mounts:
            argv += ["--bind" if mount.writable else "--ro-bind", str(mount.source), mount.target]
        for key, value in env.items():
            argv += ["--setenv", key, value]
        return [*argv, "--chdir", cwd, "--", *command]

    def stop(self, name):
        subprocess.run(["systemctl", "--user", "kill", "--signal=KILL", f"{name}.scope"], env=host_env(),
                       stdin=subprocess.DEVNULL, capture_output=True)

    def remove(self, name):
        # systemd may not notice that a scope is empty, and keeps it then.
        subprocess.run(["systemctl", "--user", "stop", f"{name}.scope"], env=host_env(),
                       stdin=subprocess.DEVNULL, capture_output=True)


def keep_output(stream, kept):
    with stream:
        while data := stream.read1(65536):
            if len(kept) < MAX_OUTPUT_BYTES:
                kept += data[:MAX_OUTPUT_BYTES - len(kept)]


def with_deadline(tools, seconds, command):
    """`command`, ended from inside its container after `seconds`."""
    return [tools.timeout, "--kill-after=5", str(seconds), *command]


def run_contained(container, mounts, env, cwd, command, seconds):
    """Runs `command` in a new container, and returns once everything in it
    has ended."""
    name = NAME_PREFIX + uuid.uuid4().hex[:12]
    argv = container.argv(name, mounts, env, cwd,
                          with_deadline(container.tools, seconds + ORPHAN_SECONDS, command))
    with container.lock:
        if container.closed:
            raise ContainmentError("no more containers may start")
        process = subprocess.Popen(argv, env=host_env(), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, start_new_session=True)
        container.running.add(name)
    outputs = [bytearray(), bytearray()]
    readers = [threading.Thread(target=keep_output, args=pair, daemon=True)
               for pair in ((process.stdout, outputs[0]), (process.stderr, outputs[1]))]
    for reader in readers:
        reader.start()
    deadline = time.monotonic() + seconds
    ended = False
    try:
        while not ended and not container.closed and (left := deadline - time.monotonic()) > 0:
            try:
                process.wait(min(1.0, left))
                ended = True
            except subprocess.TimeoutExpired:
                pass
    finally:
        give_up = time.monotonic() + STOP_SECONDS
        # A container that is still being set up cannot be stopped yet.
        while process.poll() is None and time.monotonic() < give_up:
            container.stop(name)
            try:
                process.wait(1.0)
            except subprocess.TimeoutExpired:
                pass
        container.remove(name)
        with container.lock:
            container.running.discard(name)
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
            raise ContainmentError(f"{name} could not be stopped")
    if container.closed and not ended:
        raise ContainmentError(f"{name} was stopped")
    for reader in readers:
        reader.join(STOP_SECONDS)
        if reader.is_alive():
            raise ContainmentError(f"something in {name} is still running")
    stdout, stderr = (output.decode(errors="replace") for output in outputs)
    return Finished(process.returncode, stdout, stderr, not ended)


def after_start(done, what):
    """`done` without the line that shows that its container started. Its
    exit status cannot show that, because the code in it can choose any."""
    first, _, rest = done.stderr.partition("\n")
    if first != STARTED:
        raise ContainmentError(f"{what} did not start: {done.stderr.strip()[-300:]}")
    return replace(done, stderr=rest)


def run_check(docker, tools, task_name, check, repo, reply):
    """A task's check of `repo` and the agent's `reply`, in a container of
    its own. The code in `repo` runs with it, and can read the check's files,
    but not the solution, and has no way to send them anywhere."""
    task = TASKS / task_name
    mounts = [*tools.mounts(), Mount(repo, f"{WORK}/repo", writable=True)]
    mounts += [Mount(path, f"{EVAL}/task/{path.name}") for path in sorted(task.iterdir())
               if path.name not in NOT_FOR_CHECKS]
    with tempfile.TemporaryDirectory(prefix="heval-reply-") as tmp:
        reply_file = Path(tmp) / "reply.txt"
        reply_file.write_text(reply, encoding="utf-8", errors="replace")
        done = run_contained(
            docker, [*mounts, Mount(reply_file, f"{EVAL}/reply.txt")],
            {"PATH": tools.path, "HOME": "/tmp", "LANG": "C.UTF-8", "PYTHONDONTWRITEBYTECODE": "1",
             "EVAL_REPLY_FILE": f"{EVAL}/reply.txt"},
            f"{WORK}/repo", [tools.shell, "-c", 'echo "$0" >&2; exec "$@"', STARTED,
                             *(arg.replace(str(task), f"{EVAL}/task") for arg in check)], CHECK_TIMEOUT)
    return after_start(done, f"the check of {task_name}")


def answer_fingerprints():
    """Name, size and hash of each file that gives away a task: all but the
    files the agent is given, and those that the solution leaves as they are."""
    found = []
    for task in sorted(p for p in TASKS.iterdir() if (p / "task.toml").is_file()):
        given = {path.read_bytes() for folder in ("repo", "dirty") for path in (task / folder).rglob("*")
                 if path.is_file()}
        for path in sorted(task.rglob("*")):
            inner = path.relative_to(task).parts
            if inner[0] in ("repo", "dirty") or "__pycache__" in inner or not path.is_file():
                continue
            data = path.read_bytes()
            if data and data not in given:
                found.append([path.name, len(data), hashlib.sha256(data).hexdigest()])
    return found
