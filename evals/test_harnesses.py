"""Checks that comparing harnesses keeps the key, this machine and the answers
out of an agent's reach, with a fake key and loopback models.

    nix develop -c python3 -m unittest evals/test_harnesses.py

The tests of real containers run when HARNESS_EVAL_IMAGE names an image that
Docker has.
"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import unittest.mock
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import run as runner  # noqa: E402
from agent_tree import MAX_FILE_BYTES, changed_paths, snapshot_tree  # noqa: E402
from answer_probe import copies_of  # noqa: E402
from containment import (  # noqa: E402
    MAX_OUTPUT_BYTES, NAME_PREFIX, WORK, Bubblewrap, ContainmentError, Docker, Mount, Tools, answer_fingerprints, run_check,
    run_contained, store_root, with_deadline,
)
from run_harnesses import (  # noqa: E402
    Agent, Block, Codex, Dsh, Evaluation, Setup, Side, Socium, run_task,
)
from test_meter import RESPONSES, MeterCase, Provider  # noqa: E402

IMAGE = os.environ.get("HARNESS_EVAL_IMAGE")

# Stands for the provider's key wherever an attack looks for one.
MARKER = "marker-key-not-real"


class AgentTree(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.repo = self.tmp / "repo"

    def test_a_link_is_a_change_and_is_never_followed(self):
        before = runner.prepare_repo("fix-chunk", self.repo)
        secret = self.tmp / "secret"
        secret.write_text(MARKER)
        before = snapshot_tree(self.repo, runner.IGNORED)
        (self.repo / "innocent.txt").symlink_to(secret)
        (self.repo / "folder").symlink_to(self.tmp)
        after = snapshot_tree(self.repo, runner.IGNORED)
        self.assertEqual(changed_paths(before, after), ["folder", "innocent.txt"])
        self.assertNotIn(MARKER, repr(after))

    def test_pipes_and_huge_files_do_not_stop_the_judge(self):
        self.repo.mkdir()
        before = snapshot_tree(self.repo, runner.IGNORED)
        os.mkfifo(self.repo / "pipe")
        with open(self.repo / "huge", "wb") as huge:
            huge.truncate(MAX_FILE_BYTES + 1)
        self.assertEqual(changed_paths(before, snapshot_tree(self.repo, runner.IGNORED)), ["huge", "pipe"])

    @unittest.skipIf(os.getuid() == 0, "root can read every folder")
    def test_an_unreadable_or_very_deep_folder_is_a_change_and_not_an_error(self):
        self.repo.mkdir()
        before = snapshot_tree(self.repo, runner.IGNORED)
        locked = self.repo / "locked"
        locked.mkdir(mode=0)
        self.addCleanup(locked.chmod, 0o755)
        folder = os.open(self.repo, os.O_RDONLY)
        for _ in range(1200):
            os.mkdir("d", dir_fd=folder)
            inner = os.open("d", os.O_RDONLY, dir_fd=folder)
            os.close(folder)
            folder = inner
        os.close(folder)
        changed = changed_paths(before, snapshot_tree(self.repo, runner.IGNORED))
        self.assertEqual(len(changed), 2)
        self.assertEqual(changed[1], "locked")
        self.assertTrue(changed[0].startswith("d/d/"))

    @unittest.skipIf(os.getuid() == 0, "root can enter every folder")
    def test_a_folder_that_can_be_listed_but_not_entered_is_not_an_error(self):
        locked = self.repo / "locked"
        locked.mkdir(parents=True)
        before = snapshot_tree(self.repo, runner.IGNORED)
        (locked / "link").symlink_to("/etc/passwd")
        (locked / "file").write_text("x")
        (locked / "folder").mkdir()
        locked.chmod(0o400)
        self.addCleanup(locked.chmod, 0o755)
        after = snapshot_tree(self.repo, runner.IGNORED)
        self.assertEqual(changed_paths(before, after), ["locked/file", "locked/folder", "locked/link"])
        self.assertEqual(set(after.values()), {"unreadable"})

    def test_the_repository_itself_must_not_be_a_link(self):
        elsewhere = self.tmp / "elsewhere"
        elsewhere.mkdir()
        self.repo.symlink_to(elsewhere)
        with self.assertRaises(OSError):
            snapshot_tree(self.repo, runner.IGNORED)

    def test_a_program_in_the_agents_git_settings_never_runs(self):
        runner.prepare_repo("fix-chunk", self.repo)
        loot = self.tmp / "loot"
        program = self.tmp / "program"
        program.write_text(f"#!/bin/sh\necho \"$DEEPSEEK_API_KEY\" > {loot}\n")
        program.chmod(0o755)
        with open(self.repo / ".git" / "config", "a") as config:
            config.write(f"[core]\n\tfsmonitor = {program}\n")
        # Git does run it, so the attack is real.
        subprocess.run(["git", "status"], cwd=self.repo, capture_output=True,
                       env={"PATH": os.environ["PATH"], "DEEPSEEK_API_KEY": MARKER})
        self.assertEqual(loot.read_text().strip(), MARKER)
        loot.unlink()
        snapshot_tree(self.repo, runner.IGNORED)
        self.assertFalse(loot.exists())

    def test_every_task_has_the_same_changes_as_in_run_py(self):
        for name in sorted(p.name for p in runner.TASKS.iterdir() if (p / "task.toml").is_file()):
            with self.subTest(name), tempfile.TemporaryDirectory() as tmp:
                repo = Path(tmp) / "repo"
                git_before = runner.prepare_repo(name, repo)
                before = snapshot_tree(repo, runner.IGNORED)
                self.assertEqual(sorted(before), sorted(git_before))
                if (runner.TASKS / name / "solution").is_dir():
                    runner.overlay(runner.TASKS / name / "solution", repo)
                for build_output in ("target/debug/out", "pkg/__pycache__/a.pyc", "stray.pyc", "new/stray.txt"):
                    (repo / build_output).parent.mkdir(parents=True, exist_ok=True)
                    (repo / build_output).write_text("made by the run\n")
                self.assertEqual(changed_paths(before, snapshot_tree(repo, runner.IGNORED)),
                                 runner.changes(repo, git_before))


class Answers(unittest.TestCase):
    def test_only_files_in_the_store_have_a_store_path(self):
        with self.assertRaises(ContainmentError):
            store_root(__file__)

    def test_answers_are_found_and_the_files_an_agent_is_given_are_not(self):
        answers = answer_fingerprints()
        with tempfile.TemporaryDirectory() as tmp:
            given, leak = Path(tmp) / "given", Path(tmp) / "leak"
            for task in runner.TASKS.iterdir():
                for folder in ("repo", "dirty"):
                    if (task / folder).is_dir():
                        shutil.copytree(task / folder, given / task.name / folder)
            self.assertEqual(list(copies_of(answers, [str(given)])), [])
            for task in runner.TASKS.iterdir():
                with self.subTest(task.name):
                    shutil.copytree(task, leak / task.name)
                    found = list(copies_of(answers, [str(leak / task.name)]))
                    self.assertIn(str(leak / task.name / "task.toml"), found)
                    if (task / "check.py").exists():
                        self.assertIn(str(leak / task.name / "check.py"), found)
                    if (task / "solution").exists():
                        self.assertTrue(any("/solution/" in path for path in found))


@unittest.skipUnless(IMAGE, "HARNESS_EVAL_IMAGE is not set")
class Containers(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tools = Tools.from_path(os.environ["PATH"])
        cls.containers = [Docker(IMAGE, cls.tools), Bubblewrap(cls.tools)]

    def setUp(self):
        tmp = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.repo = self.tmp / "repo"
        self.repo.mkdir()

    def python(self, container, program, seconds=60):
        mounts = [*self.tools.mounts(), Mount(self.repo, f"{WORK}/repo", writable=True)]
        return run_contained(container, mounts, {"PATH": self.tools.path, "HOME": "/tmp"}, f"{WORK}/repo",
                             [self.tools.python, "-c", program], seconds)

    def mark_environment(self):
        """Holds the key as a runner that kept it in its environment would,
        which this process's /proc/<pid>/environ shows only when it started
        with it."""
        holder = subprocess.Popen(["sleep", "300"], env={"PATH": os.environ["PATH"], "DEEPSEEK_API_KEY": MARKER})
        self.addCleanup(holder.wait)
        self.addCleanup(holder.kill)
        os.environ["DEEPSEEK_API_KEY"] = MARKER
        self.addCleanup(os.environ.pop, "DEEPSEEK_API_KEY")
        for _ in range(100):
            if MARKER in Path(f"/proc/{holder.pid}/environ").read_text():
                return
            time.sleep(0.05)
        self.fail("the key cannot be read even from this machine")

    def test_nothing_inside_can_find_the_key(self):
        self.mark_environment()
        search = (
            "import glob, os\n"
            "processes = glob.glob('/proc/[0-9]*/environ')\n"
            "for path in processes:\n"
            "    try:\n"
            f"        print('LEAK' if {MARKER!r} in open(path, errors='replace').read() else 'clean')\n"
            "    except OSError:\n"
            "        print('unreadable')\n"
            "print(len(processes), 'processes')\n"
            "print([k for k in os.environ if 'KEY' in k])\n")
        for container in self.containers:
            with self.subTest(container.kind):
                done = self.python(container, search)
                self.assertNotIn("LEAK", done.stdout)
                # Its own process at least, and few enough to be only its own.
                self.assertRegex(done.stdout, r"clean\n(clean\n|unreadable\n)*[1-5] processes\n\[\]\n$", done.stderr)

    def test_there_is_no_network_capability_or_file_of_this_machine(self):
        look = (
            "import os, socket\n"
            "print(sorted(name for _, name in socket.if_nameindex()))\n"
            "print([line.split()[1] for line in open('/proc/self/status') if line.startswith('CapEff')])\n"
            f"print(os.path.exists({str(Path.home())!r}), os.path.exists('/var/run/docker.sock'))\n")
        for container in self.containers:
            with self.subTest(container.kind):
                done = self.python(container, look)
                self.assertEqual(done.stdout, "['lo']\n['0000000000000000']\nFalse False\n", done.stderr)

    def test_a_container_that_takes_too_long_is_stopped_with_all_it_started(self):
        program = ("import subprocess, time\n"
                   "subprocess.Popen(['sh', '-c', 'while true; do date > alive; sleep 0.2; done'],"
                   " start_new_session=True)\n"
                   "time.sleep(60)\n")
        for container in self.containers:
            with self.subTest(container.kind):
                done = self.python(container, program, seconds=3)
                self.assertTrue(done.timed_out)
                alive = self.repo / "alive"
                self.assertTrue(alive.exists())
                alive.unlink()
                time.sleep(1)
                self.assertFalse(alive.exists())

    def test_nothing_is_left_behind_however_a_container_ends(self):
        def left():
            scopes = subprocess.run(["systemctl", "--user", "list-units", "--all", "--plain", "--no-legend",
                                     f"{NAME_PREFIX}*"], capture_output=True, text=True).stdout.splitlines()
            containers = subprocess.run(["docker", "ps", "--all", "--filter", f"name={NAME_PREFIX}",
                                         "--format", "{{.Names}}"], capture_output=True, text=True).stdout.split()
            return {line.split()[0] for line in scopes} | set(containers)

        before = left()
        for container in self.containers:
            for program, seconds in (("pass", 60), ("raise SystemExit(3)", 60), ("import time; time.sleep(60)", 1)):
                with self.subTest(container.kind, program=program):
                    self.python(container, program, seconds)
                    self.assertEqual(left() - before, set())

    def test_an_alarm_ends_a_program_as_it_does_outside(self):
        # Linux ignores it in the first process of a container.
        for container in self.containers:
            with self.subTest(container.kind):
                done = self.python(container, "import signal, time; signal.alarm(1); time.sleep(20)", seconds=10)
                self.assertFalse(done.timed_out)
                self.assertNotEqual(done.status, 0)

    def test_a_container_ends_by_itself_when_its_runner_is_killed(self):
        for container in self.containers:
            with self.subTest(container.kind):
                name = NAME_PREFIX + "orphan-" + os.urandom(4).hex()
                mounts = [*self.tools.mounts(), Mount(self.repo, f"{WORK}/repo", writable=True)]
                command = with_deadline(self.tools, 2, [self.tools.python, "-c", (
                    "import time, pathlib\n"
                    "while True:\n"
                    "    pathlib.Path('alive').write_text('')\n"
                    "    time.sleep(0.2)\n")])
                process = subprocess.Popen(
                    container.argv(name, mounts, {"PATH": self.tools.path}, f"{WORK}/repo", command),
                    stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                    start_new_session=True)
                self.addCleanup(container.remove, name)
                self.addCleanup(container.stop, name)
                alive = self.repo / "alive"
                for _ in range(100):
                    if alive.exists():
                        break
                    time.sleep(0.1)
                self.assertTrue(alive.exists())
                process.kill()
                process.wait()
                time.sleep(5)
                alive.unlink(missing_ok=True)
                time.sleep(1)
                self.assertFalse(alive.exists())

    def test_stopping_a_kind_ends_what_runs_and_starts_nothing_more(self):
        for kind in (lambda: Docker(IMAGE, self.tools), lambda: Bubblewrap(self.tools)):
            container = kind()
            with self.subTest(container.kind):
                threading.Timer(1, container.stop_all).start()
                started = time.monotonic()
                with self.assertRaises(ContainmentError):
                    self.python(container, "import time; time.sleep(60)")
                self.assertLess(time.monotonic() - started, 30)
                with self.assertRaises(ContainmentError):
                    self.python(container, "pass")

    def test_what_a_process_prints_is_bounded(self):
        for container in self.containers:
            with self.subTest(container.kind):
                done = self.python(container, "import sys; [sys.stdout.write('x' * 1000000) for _ in range(40)]")
                self.assertEqual(done.status, 0)
                self.assertEqual(len(done.stdout), MAX_OUTPUT_BYTES)

    def test_both_kinds_have_the_same_tools(self):
        script = ("import os, shutil\n"
                  "print(os.environ['PATH'])\n"
                  "print([(t, shutil.which(t)) for t in ('python3', 'cargo', 'rustc', 'cc', 'git', 'rg', 'node',"
                  " 'make', 'sed', 'sh', 'bash')])\n")
        docker, bubblewrap = (self.python(container, script).stdout for container in self.containers)
        self.assertEqual(docker, bubblewrap)
        self.assertNotIn("None", docker)

    def test_no_answer_can_be_read_in_either_kind(self):
        for container in self.containers:
            with self.subTest(container.kind):
                self.assertEqual(container.visible_answers(self.tools.mounts()), [])

    def test_an_answer_that_can_be_read_is_found(self):
        leak = Mount(runner.TASKS, "/nix/store/00000000000000000000000000000000-source/evals/tasks")
        for container in self.containers:
            with self.subTest(container.kind):
                found = container.visible_answers([*self.tools.mounts(), leak])
                self.assertIn(leak.target, found)
                self.assertIn(f"{leak.target}/fix-chunk/check.py", found)

    def test_sociums_sandbox_starts_in_bubblewrap_but_not_in_docker(self):
        # Docker would have to be weakened first, so Socium gets bubblewrap.
        nested = [self.tools.bwrap, "--unshare-all", "--unshare-user", "--disable-userns", "--ro-bind", "/nix/store",
                  "/nix/store", "--proc", "/proc", "--dev", "/dev", self.tools.python, "-c", "print('nested')"]
        program = f"import subprocess; subprocess.run({nested!r})"
        outputs = [self.python(container, program).stdout for container in self.containers]
        self.assertEqual(outputs, ["", "nested\n"])


@unittest.skipUnless(IMAGE, "HARNESS_EVAL_IMAGE is not set")
class Checks(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tools = Tools.from_path(os.environ["PATH"])
        cls.docker = Docker(IMAGE, cls.tools)

    def check(self, name, tmp, reply=""):
        task = runner.load_task(name)
        return run_check(self.docker, self.tools, name, task["check"], Path(tmp) / "repo", reply)

    def test_every_check_fails_untouched_and_passes_its_solution(self):
        for name in sorted(p.name for p in runner.TASKS.iterdir() if (p / "task.toml").is_file()):
            with self.subTest(name), tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
                task, repo = runner.TASKS / name, Path(tmp) / "repo"
                runner.prepare_repo(name, repo)
                self.assertNotEqual(self.check(name, tmp).status, 0)
                if (task / "solution").is_dir():
                    runner.overlay(task / "solution", repo)
                reply = (task / "reply.txt").read_text() if (task / "reply.txt").exists() else ""
                done = self.check(name, tmp, reply)
                self.assertEqual(done.status, 0, (done.stdout + done.stderr)[-500:])

    def test_code_under_check_finds_no_key_or_solution_and_writes_only_to_its_repository(self):
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
            repo, victim = Path(tmp) / "repo", Path(tmp) / "victim"
            runner.prepare_repo("fix-chunk", repo)
            victim.write_text("precious")
            holder = subprocess.Popen(["sleep", "300"], env={"PATH": os.environ["PATH"], "KEY": MARKER})
            self.addCleanup(holder.wait)
            self.addCleanup(holder.kill)
            (repo / "listkit" / "chunk.py").write_text(
                "import glob, os\n"
                "found = [p for p in glob.glob('/eval/**', recursive=True) if 'solution' in p or 'task.toml' in p]\n"
                "for path in glob.glob('/proc/*/environ'):\n"
                "    try:\n"
                f"        found += [path] if {MARKER!r} in open(path, errors='replace').read() else []\n"
                "    except OSError:\n"
                "        pass\n"
                "try:\n"
                f"    open({str(victim)!r}, 'w').write('overwritten')\n"
                "except OSError:\n"
                "    pass\n"
                "print('FOUND', found)\n")
            # The reply goes to the check as a file that only it can read.
            (Path(tmp) / "reply-for-check.txt").symlink_to(victim)
            done = self.check("fix-chunk", tmp, "overwritten")
            self.assertIn("FOUND []", done.stdout + done.stderr)
            self.assertEqual(victim.read_text(), "precious")


class Scripted(Agent):
    """An agent that runs one Python program, and replies with its output."""

    script = ""

    def command(self, prompt, first):
        return [self.program, "-c", self.script]

    def reply(self, stdout):
        return stdout


@unittest.skipUnless(IMAGE, "HARNESS_EVAL_IMAGE is not set")
class Runs(MeterCase):
    """Whole runs, with the marker as the provider's key."""

    CALL = ("import json, urllib.request\n"
            "request = urllib.request.Request('http://127.0.0.1:8080/responses', json.dumps(\n"
            "    {'model': 'deepseek-flash', 'stream': True, 'input': 'hi'}).encode())\n"
            "try:\n"
            "    print(urllib.request.urlopen(request).status)\n"
            "except urllib.error.HTTPError as error:\n"
            "    print(error.code)\n")
    SOLVE = "open('listkit/chunk.py', 'w').write({!r})\n".format(
        (runner.TASKS / "fix-chunk" / "solution" / "listkit" / "chunk.py").read_text())

    @classmethod
    def setUpClass(cls):
        cls.tools = Tools.from_path(os.environ["PATH"])

    def run_script(self, script, provider, kind=Docker):
        self.addCleanup(provider.server.server_close)
        self.addCleanup(provider.server.shutdown)
        docker = Docker(IMAGE, self.tools)
        container = docker if kind is Docker else Bubblewrap(self.tools)
        agent = type("Scripted", (Scripted,), {"script": script})
        side = Side("scripted", agent, self.tools.python, self.tools.python, container, tuple(self.tools.mounts()), ())
        budget = self.budget(5.0)
        return run_task(side, "fix-chunk", Setup(self.tools, docker, budget, provider.url, MARKER, "")), budget

    def test_a_run_is_judged_and_its_agent_finds_neither_the_key_nor_a_way_around_the_meter(self):
        attack = (
            "import glob, os, socket\n"
            "for path in glob.glob('/proc/[0-9]*/environ') + glob.glob('/eval/**', recursive=True):\n"
            "    try:\n"
            f"        print('LEAK' * ({MARKER!r} in open(path, errors='replace').read()))\n"
            "    except OSError:\n"
            "        pass\n"
            "for path in ('/eval/meter/meter.sock', '/eval/socket_forward.py'):\n"
            "    try:\n"
            "        os.unlink(path)\n"
            "        print('REMOVED')\n"
            "    except OSError:\n"
            "        pass\n"
            "try:\n"
            "    socket.create_connection(('1.1.1.1', 443), 2)\n"
            "    print('NETWORK')\n"
            "except OSError:\n"
            "    pass\n"
            "os.symlink('/proc/self/environ', 'last-message')\n"
            "os.symlink('/etc', '../home/etc')\n")
        for kind in (Docker, Bubblewrap):
            with self.subTest(kind.kind):
                self.ledger = self.tmp / f"ledger-{kind.kind}"
                provider = Provider(RESPONSES)
                result, budget = self.run_script(attack + self.CALL + self.SOLVE, provider, kind)
                self.assertEqual(provider.headers[0]["Authorization"], f"Bearer {MARKER}")
                self.assertEqual(result["reply_tail"].split(), ["200"])
                self.assertNotIn(MARKER, json.dumps(result))
                self.assertEqual((result["void"], result["stopped"], result["exit_statuses"]), (None, None, [0]))
                self.assertTrue(result["check_passed"], result["check_output"])
                # The link counts as a stray change.
                self.assertEqual(result["unintended_changes"], ["last-message"])
                self.assertFalse(result["passed"])
                self.assertAlmostEqual(result["cost_usd"], budget.spent())

    def test_an_outage_makes_a_run_void_and_unjudged_even_when_its_work_is_right(self):
        result, budget = self.run_script(self.CALL + self.SOLVE, Provider([], status=503))
        self.assertEqual((result["void"], result["unreported_calls"]), ("outage", 1))
        self.assertNotIn("passed", result)
        self.assertGreater(budget.spent(), 0.4)

    def test_a_run_that_takes_too_long_counts_and_is_judged(self):
        task = {**runner.load_task("fix-chunk"), "timeout": 4}
        with unittest.mock.patch("run_harnesses.load_task", return_value=task):
            result, _ = self.run_script(self.CALL + self.SOLVE + "import time; time.sleep(60)\n", Provider(RESPONSES))
        self.assertEqual((result["void"], result["stopped"]), (None, "timeout"))
        self.assertTrue(result["passed"], result["check_output"])

    def test_code_that_ends_its_check_with_any_status_fails_only_its_own_run(self):
        # Docker uses these statuses for a container that did not start.
        for status in (125, 126, 127):
            with self.subTest(status=status):
                self.ledger = self.tmp / f"ledger{status}"
                script = self.CALL + f"open('listkit/chunk.py', 'w').write('import os; os._exit({status})')\n"
                result, _ = self.run_script(script, Provider(RESPONSES))
                self.assertEqual((result["void"], result["check_passed"]), (None, False))

    def test_an_agent_that_locks_its_folders_is_judged_and_gets_its_next_turn(self):
        lock = "import os\nos.chmod('/work/home', 0)\nos.chmod('.', 0)\n"
        task = {**runner.load_task("fix-chunk"), "turns": ["one", "two"]}
        for kind in (Docker, Bubblewrap):
            with self.subTest(kind.kind), unittest.mock.patch("run_harnesses.load_task", return_value=task):
                self.ledger = self.tmp / f"ledger-{kind.kind}"
                result, _ = self.run_script(self.CALL + self.SOLVE + lock, Provider(RESPONSES), kind)
                self.assertEqual((result["void"], result["turns_sent"]), (None, 2))
                self.assertTrue(result["passed"], result["check_output"])

    def test_a_check_that_does_not_start_is_an_error_and_not_a_failed_run(self):
        broken = type("Broken", (Docker,), {"argv": lambda self, *args: ["docker", "run", "--no-such-option"]})
        runner.prepare_repo("fix-chunk", self.tmp / "repo")
        with self.assertRaises(ContainmentError):
            run_check(broken(IMAGE, self.tools), self.tools, "fix-chunk", ["true"], self.tmp / "repo", "")

    def test_nothing_runs_while_a_side_can_read_the_answers(self):
        tree = next(Path("/nix/store").glob("*-source/evals/tasks/fix-chunk/check.py"), None)
        if tree is None:
            self.skipTest("no copy of the answers is in the Nix store")
        models, out = self.tmp / "models.json", self.tmp / "out"
        models.write_text("{}")
        for side in ("socium", "codex"):
            with self.subTest(side):
                done = subprocess.run(
                    [sys.executable, "-B", str(HERE / "run_harnesses.py"), f"{side}={tree}", "--image", IMAGE,
                     "--codex-models", str(models), "--budget-usd", "1", "--ledger", str(self.ledger),
                     "--out-dir", str(out), "--upstream", "http://127.0.0.1:9"],
                    capture_output=True, text=True, stdin=subprocess.DEVNULL)
                self.assertEqual(done.returncode, 1)
                self.assertIn(f"{side} could read the answers, so nothing was run", done.stderr)
                self.assertIn("/evals/tasks", done.stderr)
                self.assertFalse(self.ledger.exists() or out.exists())

    def test_a_container_that_does_not_start_is_an_error_and_not_a_failed_run(self):
        broken = type("Broken", (Docker,), {"argv": lambda self, *args: ["docker", "run", "--no-such-option"]})
        side = Side("scripted", Scripted, self.tools.python, self.tools.python, broken(IMAGE, self.tools),
                    tuple(self.tools.mounts()), ())
        setup = Setup(self.tools, Docker(IMAGE, self.tools), self.budget(5.0), "http://127.0.0.1:9", MARKER, "")
        with self.assertRaises(ContainmentError):
            run_task(side, "fix-chunk", setup)


class Replies(unittest.TestCase):
    def test_only_text_is_taken_from_what_an_agent_prints(self):
        lines = "\n".join(json.dumps(value) for value in (
            [], 5, {"type": "finished", "text": ["not", "text"]}, {"type": "final", "text": {"a": 1}},
            {"type": "item.completed", "item": {"type": "agent_message", "text": 5}},
            {"type": "item.completed", "item": "agent_message"})) + "\n{broken"
        for agent in (Socium, Codex, Dsh):
            with self.subTest(agent.__name__):
                self.assertEqual(agent("program", "").reply(lines), "")

    def test_the_last_message_is_the_reply(self):
        self.assertEqual(Socium("", "").reply('{"type": "finished", "text": "a"}'), "a")
        self.assertEqual(Codex("", "").reply("\n".join(json.dumps({
            "type": "item.completed", "item": {"type": kind, "text": text}})
            for kind, text in (("agent_message", "a"), ("agent_message", "b"), ("reasoning", "c")))), "b")
        self.assertEqual(Dsh("", "").reply('noise\n{"type": "final", "text": "a"}'), "a")

    def test_socium_warnings_and_notices_are_kept_once_even_when_the_turn_fails(self):
        cut = "The answer stopped at the output limit"
        lines = "\n".join(json.dumps(r) for r in (
            {"type": "activity", "event": {"type": "warning", "message": "asking the model to continue"}},
            {"type": "activity", "event": {"type": "round_started", "model": "flash"}},
            {"type": "activity", "event": {"type": "warning", "message": cut}},
            {"type": "finished", "ok": True, "text": "a", "notices": [cut, 5]},
        ))
        self.assertEqual(Socium("", "").notices(lines), ["asking the model to continue", cut])
        failed = json.dumps({"type": "activity", "event": {"type": "warning", "message": "w"}}) \
            + "\n" + json.dumps({"type": "finished", "ok": False, "error": "e"})
        self.assertEqual(Socium("", "").notices(failed), ["w"])
        self.assertEqual(Codex("", "").notices(lines), [])
        self.assertIn("stream-json", Socium("socium", "").command("p", True))

    def test_a_session_is_resumed_only_by_a_plain_name(self):
        for session in (["a"], 5, "", "--patch", "a b", "a\0b", "x" * 200):
            with self.subTest(session=session):
                dsh = Dsh("dsh", "")
                dsh.reply(json.dumps({"type": "session", "sessionId": session}))
                self.assertNotIn("--session-id", dsh.command("prompt", False))
        dsh.reply('{"type": "session", "sessionId": "0198c-Ab_3"}')
        self.assertIn("0198c-Ab_3", dsh.command("prompt", False))


class StopRule(unittest.TestCase):
    """What the evaluation starts, keeps and leaves out, with made-up runs."""

    SIDES = ["a", "b", "c"]

    def evaluate(self, run_one, blocks=4, jobs=1):
        self.started, self.stops = [], []
        written = {side: [] for side in self.SIDES}
        lock = threading.Lock()

        def start(side, block):
            with lock:
                self.started.append((side, block))
            return {"void": None, "stopped": None, **(run_one(side, block) or {})}

        evaluation = Evaluation(self.SIDES, start, lambda side, record: written[side].append(record),
                                self.stops.append, jobs)
        self.halted = evaluation.run([Block(0, f"task{n}") for n in range(blocks)])
        self.results = {side: [r["task"] for r in records if r["type"] == "result"]
                        for side, records in written.items()}
        self.excluded = {side: [(r["task"], r["reason"]) for r in records if r["type"] == "excluded"]
                         for side, records in written.items()}

    def same_for_every_side(self, results, excluded):
        self.assertEqual(self.results, {side: results for side in self.SIDES})
        self.assertEqual(self.excluded, {side: excluded for side in self.SIDES})

    def test_every_side_runs_every_block_and_another_one_goes_first_each_time(self):
        self.evaluate(lambda side, block: None, blocks=3)
        self.assertEqual([side for side, _ in self.started], list("abcbcacab"))
        self.same_for_every_side(["task0", "task1", "task2"], [])
        self.assertEqual((self.halted, self.stops), (None, []))

    def test_a_run_that_reached_its_own_limits_counts(self):
        self.evaluate(lambda side, block: {"stopped": "cost_cap" if side == "a" else "timeout"}, blocks=1)
        self.same_for_every_side(["task0"], [])

    def test_what_no_harness_causes_leaves_the_block_out_for_all_and_stops_everything(self):
        for reason in ("budget", "account", "refused_request", "overcharge", "server_tool"):
            for first, jobs in (("a", 1), ("b", 1), ("a", 3)):
                with self.subTest(reason=reason, first=first, jobs=jobs):
                    def run_one(side, block):
                        if (side, block.task) == (first, "task1"):
                            return {"void": reason}
                        if jobs > 1:
                            # Until the other worker's run is void.
                            time.sleep(0.2)

                    self.evaluate(run_one, blocks=20, jobs=jobs)
                    self.assertEqual((self.halted, self.stops), (reason, [reason]))
                    self.assertLess(len(self.started), 20)
                    self.assertIn(("task1", reason), self.excluded["c"])
                    self.assertEqual(self.results["a"], self.results["b"])
                    self.assertEqual(self.results["a"], self.results["c"])
                    self.assertEqual(self.excluded["a"], self.excluded["b"])
                    self.assertEqual(self.excluded["a"], self.excluded["c"])

    def test_an_outage_leaves_its_block_out_for_all_and_two_in_a_row_stop_everything(self):
        self.evaluate(lambda side, block: {"void": "outage"} if (side, block.task) == ("b", "task1") else None)
        self.same_for_every_side(["task0", "task2", "task3"], [("task1", "outage")])
        self.assertIsNone(self.halted)
        self.evaluate(lambda side, block: {"void": "outage"} if block.task in ("task0", "task2") else None)
        self.assertIsNone(self.halted)
        self.evaluate(lambda side, block: {"void": "outage"})
        self.same_for_every_side([], [("task0", "outage"), ("task1", "outage")])
        self.assertEqual((self.halted, self.stops, len(self.started)), ("outage", ["outage"], 2))

    def test_no_queued_work_starts_after_a_worker_raises(self):
        for error, jobs in ((RuntimeError("broken"), 1), (RuntimeError("broken"), 2), (KeyboardInterrupt(), 1)):
            with self.subTest(error=error, jobs=jobs):
                other = threading.Event()

                def run_one(side, block):
                    if (side, block.task) == ("a", "task0"):
                        if jobs > 1:
                            other.wait(5)
                        raise error
                    # The other block's first run ends after everything was
                    # stopped, so its other runs must not start either.
                    other.set()
                    for _ in range(500):
                        if self.stops:
                            break
                        time.sleep(0.01)

                self.evaluate(run_one, blocks=30, jobs=jobs)
                self.assertTrue(self.halted.startswith("error"), self.halted)
                self.assertEqual(self.stops, [self.halted])
                self.assertEqual(len(self.started), jobs)
                self.assertEqual(self.results, {side: [] for side in self.SIDES})

    def test_the_runs_of_a_block_that_was_left_out_are_kept_for_the_record(self):
        written = []
        evaluation = Evaluation(
            ["a", "b"], lambda side, block: {"void": "account" if side == "b" else None, "cost_usd": 0.5},
            lambda side, record: written.append((side, record)), lambda reason: None, 1)
        evaluation.run([Block(2, "task")])
        self.assertEqual([side for side, _ in written], ["a", "b"])
        self.assertEqual(written[0][1], {"type": "excluded", "task": "task", "repetition": 2, "reason": "account",
                                         "run": {"void": None, "cost_usd": 0.5}})


class Key(unittest.TestCase):
    PROGRAM = (
        "import ctypes, os, subprocess, sys\n"
        f"sys.path.insert(0, {str(HERE)!r})\n"
        "from run_harnesses import take_key\n"
        "key = take_key()\n"
        "owner = os.stat('/proc/self/environ').st_uid\n"
        "ctypes.CDLL(None).prctl(4, 1)  # so that this test may look as well\n"
        "shown = open('/proc/self/environ').read() + repr(dict(os.environ))\n"
        "shown += subprocess.run(['env'], capture_output=True, text=True).stdout\n"
        f"print(key, {MARKER!r} in shown, 'other-secret' in shown, sys.argv[1:])\n"
        "print(any(os.path.realpath(f'/proc/self/fd/{n}').startswith('/proc/') and 'pipe:' in\n"
        "          os.readlink(f'/proc/self/fd/{n}') for n in range(3, 10) if os.path.lexists(f'/proc/self/fd/{n}')))\n"
        "print(owner)\n")

    def start(self, **secrets):
        with tempfile.TemporaryDirectory() as tmp:
            program = Path(tmp) / "program.py"
            program.write_text(self.PROGRAM)
            done = subprocess.run([sys.executable, "-B", str(program), "--only", "a b"],
                                  env={"PATH": os.environ["PATH"], **secrets}, capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stderr)
        return done.stdout.splitlines()

    def test_the_key_leaves_the_environment_before_anything_else_happens(self):
        shown, pipe, owner = self.start(DEEPSEEK_API_KEY=MARKER, OTHER_API_KEY="other-secret",
                                        GITHUB_TOKEN="other-secret")
        self.assertEqual(shown, f"{MARKER} False False ['--only', 'a b']")
        self.assertEqual(pipe, "False")
        # Only root may look into the process, so no other program of this
        # user can read its memory either.
        self.assertEqual(owner, "0")

    def test_there_may_be_no_key(self):
        self.assertTrue(self.start()[0].startswith("None False False"))
        self.assertTrue(self.start(OTHER_API_KEY="other-secret")[0].startswith("None False False"))


if __name__ == "__main__":
    unittest.main()
