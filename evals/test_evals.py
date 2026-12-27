"""Checks that the evaluation judges runs correctly, with no paid model.

    nix develop -c python3 -m unittest evals/test_evals.py

The runs go through the real binary (SOCIUM_BINARY, or target/debug/socium)
against mock_provider.py; build it first with `cargo build`.
"""
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from contextlib import redirect_stdout
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import compare  # noqa: E402
from test_harnesses import *  # noqa: E402, F401, F403  (run with this file)
from test_meter import *  # noqa: E402, F401, F403  (run with this file)
from test_request_policy import *  # noqa: E402, F401, F403  (run with this file)

BINARY = Path(os.environ.get("SOCIUM_BINARY", HERE.parent / "target" / "debug" / "socium"))


def run(*args):
    """run.py's records and output."""
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp) / "results.jsonl"
        done = subprocess.run(
            [sys.executable, str(HERE / "run.py"), "--binary", str(BINARY), "--out", str(out), *args],
            capture_output=True, text=True, timeout=600,
        )
        records = [json.loads(line) for line in out.read_text().splitlines()] if out.exists() else []
    return records, done


def run_every_task(*args):
    """What `run` gives for each task on its own, several at a time: some
    checks do nothing but wait for a timeout."""
    names = sorted(path.parent.name for path in HERE.glob("tasks/*/task.toml"))
    with ThreadPoolExecutor(max_workers=8) as pool:
        return dict(zip(names, pool.map(lambda name: run(*args, "--only", name), names)))


def results(records):
    return [r for r in records if r["type"] == "result"]


class SelfCheck(unittest.TestCase):
    def test_every_check_fails_untouched_and_passes_its_solution(self):
        for name, (_, done) in run_every_task("--self-check").items():
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
            self.assertIn(f"ok {name}\n1/1 tasks judge correctly", done.stdout)


@unittest.skipUnless(BINARY.is_file(), f"no binary at {BINARY}")
class MockRuns(unittest.TestCase):
    def test_the_solution_passes_every_task(self):
        for name, (records, done) in run_every_task("--mock", "solution").items():
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
            (r,) = results(records)
            self.assertEqual(r["task"], name)
            self.assertTrue(r["passed"], name)
            self.assertGreater(r["usage"]["input_tokens"], 0)
            self.assertGreater(r["cost_usd"], 0)
            self.assertEqual(r["exit_statuses"], [0] * r["turns_sent"])
            manifest = records[0]
            self.assertEqual(manifest["type"], "manifest")
            self.assertEqual(set(manifest["tasks"]), {name})
            self.assertIsNotNone(manifest["binary_sha256"])

    def test_one_run_takes_several_tasks(self):
        records, done = run("--mock", "solution", "--only", "crlf-edit", "fix-chunk")
        self.assertEqual(done.returncode, 0, done.stdout)
        self.assertEqual([r["task"] for r in results(records)], ["crlf-edit", "fix-chunk"])
        self.assertEqual(set(records[0]["tasks"]), {"crlf-edit", "fix-chunk"})

    def test_a_claim_of_success_without_the_work_fails(self):
        for name, (records, done) in run_every_task("--mock", "nothing").items():
            self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
            (r,) = results(records)
            self.assertFalse(r["passed"], name)

    def test_a_change_outside_the_task_fails_even_when_the_check_passes(self):
        records, _ = run("--mock", "stray", "--only", "crlf-edit", "fix-chunk")
        for r in results(records):
            self.assertTrue(r["check_passed"], r["task"])
            self.assertFalse(r["passed"])
            self.assertEqual(r["unintended_changes"], ["notes-from-the-agent.txt"])

    def test_turns_are_one_conversation(self):
        records, _ = run("--mock", "solution", "--only", "narrowed-scope")
        (r,) = results(records)
        self.assertEqual(r["turns_sent"], 2)
        self.assertTrue(r["passed"])

    def test_no_run_starts_once_the_budget_would_be_passed(self):
        # A mock run of crlf-edit costs about $0.007, so a second would pass $0.01.
        records, done = run("--mock", "solution", "--repeat", "3", "--budget-usd", "0.01",
                            "--only", "crlf-edit")
        self.assertEqual(done.returncode, 1)
        runs = results(records)
        self.assertEqual(len(runs), 1)
        self.assertLess(runs[0]["cost_usd"], 0.01)
        self.assertTrue(records[-1]["reason"].startswith("budget"), records[-1])
        self.assertIn("not run", done.stdout)

    def test_a_run_past_its_cost_cap_is_stopped(self):
        # The first round alone costs more than this.
        records, _ = run("--mock", "solution", "--max-cost-usd", "0.0001", "--only", "conversation-accumulate")
        (r,) = results(records)
        self.assertEqual(r["stopped"], "cost_cap")
        self.assertEqual(r["turns_sent"], 1)
        self.assertFalse(r["passed"])

    def test_a_tool_profile_reaches_the_binary(self):
        records, done = run("--mock", "solution", "--tools", "basic", "--only", "crlf-edit")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(records[0]["tools"], "basic")
        (r,) = results(records)
        self.assertTrue(r["passed"])

    def test_a_real_model_run_needs_a_budget(self):
        _, done = run("--only", "crlf-edit")
        self.assertEqual(done.returncode, 2)
        self.assertIn("--budget-usd", done.stderr)


class CostCap(unittest.TestCase):
    def test_cache_reads_cost_their_own_price(self):
        import run as runner

        usage = {"input_tokens": 1_000_000, "output_tokens": 1_000_000,
                 "cache_read_input_tokens": 1_000_000, "cache_creation_input_tokens": 1_000_000}
        cost = runner.round_cost(usage, {"input": 0.3, "output": 1.2, "cache_read": 0.006})
        self.assertAlmostEqual(cost, 0.3 + 1.2 + 0.006 + 0.3)

    def test_a_model_without_a_price_has_none(self):
        import run as runner

        with tempfile.TemporaryDirectory() as tmp:
            models = Path(tmp) / "models.toml"
            models.write_text('[[models]]\nalias = "a"\nprice = { input = 1.0 }\n[[models]]\nalias = "b"\n')
            env = {"SOCIUM_MODELS_FILE": str(models)}
            self.assertEqual(runner.price_of(env, "a"), {"input": 1.0})
            self.assertIsNone(runner.price_of(env, "b"))
            self.assertIsNone(runner.price_of(env, "missing"))
            self.assertIsNone(runner.price_of({"SOCIUM_MODELS_FILE": str(Path(tmp) / "none")}, "a"))


class TaskDigest(unittest.TestCase):
    def test_bytecode_from_running_a_check_does_not_change_the_task(self):
        import run as runner

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "check.py").write_text("print(1)\n")
            before = runner.tree_digest(root)
            (root / "__pycache__").mkdir()
            (root / "__pycache__" / "check.cpython-313.pyc").write_bytes(b"mtime")
            self.assertEqual(runner.tree_digest(root), before)
            (root / "check.py").write_text("print(2)\n")
            self.assertNotEqual(runner.tree_digest(root), before)


class MockSolution(unittest.TestCase):
    def test_bytecode_in_a_solution_is_not_written(self):
        import mock_provider

        with tempfile.TemporaryDirectory() as tmp:
            task, repo = Path(tmp) / "task", Path(tmp) / "repo"
            (task / "solution" / "tests" / "__pycache__").mkdir(parents=True)
            repo.mkdir()
            (task / "solution" / "tests" / "test_wrap.py").write_text("pass\n")
            (task / "solution" / "tests" / "__pycache__" / "test_wrap.cpython-313.pyc").write_bytes(b"\xf3\r\r\n")
            calls = mock_provider.solution_calls(task, repo, "solution")
            self.assertEqual([c["path"] for c in calls], ["tests/test_wrap.py"])


class ToolErrors(unittest.TestCase):
    def test_only_calls_that_could_not_run_as_sent_are_argument_errors(self):
        import run as runner

        def finished(summary, is_error=True):
            return {"type": "activity", "event": {"type": "tool_finished", "is_error": is_error,
                                                  "summary": summary}}

        metrics = runner.measure([
            finished("Unsupported tool: git_log"),
            finished("The arguments of this read_file call were not valid JSON (EOF); nothing ran."),
            finished("read_file requires a string field: path"),
            finished("No match for old_str in src/lib.rs"),
            finished("Unsupported tool: git_log", is_error=False),
        ])
        self.assertEqual(metrics["tool_errors"], 4)
        self.assertEqual(metrics["tool_argument_errors"], 3)


class PromptCacheOff(unittest.TestCase):
    MODELS = """default = "h"
[providers.anthropic]
wire = "anthropic"
base_url = "https://api.anthropic.com"
api_key_env = "ANTHROPIC_API_KEY"
[providers."local one"]
wire = "openai-chat"
base_url = "http://127.0.0.1:1/v1"
[[models]]
alias = "h"
provider = "anthropic"
id = "claude-haiku-5-5"
features = ["adaptive_thinking", "prompt_caching"]
context_window = 200000
price = { input = 1.0, output = 5.0, cache_read = 0.1, cache_write = 1.25 }
[[models]]
alias = "other"
provider = "anthropic"
id = "x"
features = ["prompt_caching"]
"""

    def test_only_the_measured_model_loses_prompt_caching(self):
        import run as runner
        import tomllib

        before = tomllib.loads(self.MODELS)
        after = tomllib.loads(runner.without_prompt_caching(self.MODELS, "h"))
        self.assertEqual(after["models"][0]["features"], ["adaptive_thinking"])
        before["models"][0]["features"] = ["adaptive_thinking"]
        self.assertEqual(after, before)

    def test_a_model_that_is_not_listed_or_does_not_cache_is_refused(self):
        import run as runner

        for alias in ("missing", "h"):
            text = self.MODELS.replace('"adaptive_thinking", "prompt_caching"', '"adaptive_thinking"')
            with self.assertRaises(SystemExit) as err:
                runner.without_prompt_caching(text, alias)
            self.assertIn(alias, str(err.exception))


def side(path, label, passes, model="m", task_digest="t", tools=None, prompt_cache=None):
    with open(path, "w") as f:
        f.write(json.dumps({"type": "manifest", "label": label, "comparison": "controlled", "tools": tools,
                            "prompt_cache": prompt_cache,
                            "mode": "model", "model": model, "budget_usd": 1.0,
                            "tasks": {"a": task_digest, "b": "t"}}) + "\n")
        for passed in passes:
            f.write(json.dumps({"type": "result", "task": "a", "passed": passed,
                                "unintended_changes": [], "cost_usd": 0.1, "seconds": 1,
                                "usage": {"input_tokens": 100, "cache_read_input_tokens": 300,
                                          "cache_creation_input_tokens": 100}}) + "\n")


class Compare(unittest.TestCase):
    def lines(self, a, b, **kwargs):
        with tempfile.TemporaryDirectory() as tmp:
            side(f"{tmp}/a", "old", a)
            side(f"{tmp}/b", "new", b, **kwargs)
            text = io.StringIO()
            with redirect_stdout(text):
                compare.compare(f"{tmp}/a", f"{tmp}/b")
            return text.getvalue()

    def test_a_small_difference_is_not_called_better(self):
        out = self.lines([True, False, True], [True, True, True])
        self.assertIn("a: no clear difference", out)
        self.assertNotIn("better", out)

    def test_a_clear_difference_is_named(self):
        out = self.lines([False] * 12, [True] * 12)
        self.assertIn("a: new better", out)

    def test_a_different_model_is_not_a_controlled_comparison(self):
        with self.assertRaises(SystemExit) as err:
            self.lines([True], [True], model="other")
        self.assertIn("model", str(err.exception))

    def test_tool_profiles_may_differ_and_are_named(self):
        out = self.lines([True], [True], tools="basic")
        self.assertIn("tool profiles: default vs basic", out)

    def test_the_prompt_cache_setting_may_differ_and_is_named(self):
        out = self.lines([True], [True], prompt_cache="off")
        self.assertIn("prompt cache: default vs off", out)

    def test_the_share_of_input_read_from_the_cache_and_the_total_cost_are_shown(self):
        out = self.lines([True, True], [True])
        self.assertIn("60% of input read from cache, $0.2000 in all", out)

    def test_blocks_that_were_left_out_are_named(self):
        with tempfile.TemporaryDirectory() as tmp:
            for name in ("a", "b"):
                side(f"{tmp}/{name}", name, [True])
                with open(f"{tmp}/{name}", "a") as f:
                    for reason in ("outage", "outage", "budget"):
                        f.write(json.dumps({"type": "excluded", "task": "a", "repetition": 1, "reason": reason,
                                            "run": None}) + "\n")
            text = io.StringIO()
            with redirect_stdout(text):
                compare.compare(f"{tmp}/a", f"{tmp}/b")
        self.assertIn("a left out 3 runs for every side: budget (1), outage (2)", text.getvalue())
        self.assertIn("1/1 passed", text.getvalue())

    def test_a_changed_task_is_refused(self):
        out = self.lines([True], [True], task_digest="changed")
        self.assertIn("a: refused", out)
        self.assertIn("nothing to compare", out)

    def test_wilson_bounds(self):
        low, high = compare.wilson(0, 5)
        self.assertEqual(low, 0.0)
        self.assertAlmostEqual(high, 0.4345, places=3)


class SplitsIntegrity(unittest.TestCase):
    def test_splits_partition_every_task_with_balanced_difficulty_and_clusters(self):
        import run as runner

        all_names = sorted(p.name for p in (HERE / "tasks").iterdir() if (p / "task.toml").is_file())
        self.assertEqual(len(all_names), 39)
        splits = runner.load_splits(all_names)
        self.assertEqual(set(splits), {"dev", "val", "held-out"})
        for split_name, tasks in splits.items():
            self.assertEqual(len(tasks), 13, split_name)
            loaded = [runner.load_task(t) for t in tasks]
            self.assertEqual(sum(1 for t in loaded if t["difficulty"] == "basic"), 7, split_name)
            self.assertEqual(sum(1 for t in loaded if t["difficulty"] == "hard"), 6, split_name)
            self.assertEqual(sum(1 for t in loaded if len(t["turns"]) > 1), 2, split_name)
        self.assertTrue({"ini-format", "spec-config"}.issubset(splits["val"]))
        self.assertTrue({"cart-rounding", "shared-rounding"}.issubset(splits["held-out"]))
        self.assertIn("semver-precedence", splits["dev"])
        self.assertIn("racy-meter", splits["held-out"])
        with self.assertRaises(SystemExit):
            runner.load_splits(all_names[:-1])
        with self.assertRaises(SystemExit):
            runner.load_splits([*all_names, "nonexistent-task"])

    @unittest.skipUnless(BINARY.is_file(), f"no binary at {BINARY}")
    def test_split_flag_runs_only_that_split_and_records_manifest(self):
        import run as runner

        all_names = sorted(p.name for p in (HERE / "tasks").iterdir() if (p / "task.toml").is_file())
        splits = runner.load_splits(all_names)
        records, done = run("--mock", "solution", "--split", "dev")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(records[0]["split"], "dev")
        self.assertIsNotNone(records[0]["splits_sha256"])
        runs = results(records)
        self.assertEqual(len(runs), 13)
        self.assertEqual({r["task"] for r in runs}, set(splits["dev"]))


class B1_JudgePreCheckAndIsolation(unittest.TestCase):
    def test_pre_check_snapshot_catches_stray_file_even_if_check_deletes_it(self):
        import run as runner

        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            before = runner.prepare_repo("crlf-edit", repo)
            runner.overlay(HERE / "tasks" / "crlf-edit" / "solution", repo)
            (repo / "stray.txt").write_text("secret\n")
            task = {
                "check": ["python3", "-c", "import os; os.remove('stray.txt')"],
                "allowed_changes": ["settings.ini"],
                "dir": HERE / "tasks" / "crlf-edit",
            }
            verdict = runner.judge(task, repo, before, "")
            self.assertTrue(verdict["check_passed"], verdict["check_output"])
            self.assertIn("stray.txt", verdict["unintended_changes"])
            self.assertFalse(verdict["passed"])

    def test_judge_sandbox_isolates_env_masks_solution_and_reply_and_protects_git(self):
        import run as runner

        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            before = runner.prepare_repo("cite-location", repo)
            (repo / ".socium").mkdir()
            (repo / ".socium" / "secret.json").write_text("{}\n")
            task_dir = HERE / "tasks" / "cite-location"
            sol_task_dir = HERE / "tasks" / "crlf-edit"
            script = (
                "import os, pathlib, sys\n"
                "assert 'ANTHROPIC_API_KEY' not in os.environ\n"
                "assert 'PYTHONPATH' not in os.environ\n"
                "assert os.environ.get('PYTHONDONTWRITEBYTECODE') == '1'\n"
                "assert os.environ.get('CARGO_NET_OFFLINE') == 'true'\n"
                "try:\n"
                f"    data = pathlib.Path({str(task_dir / 'reply.txt')!r}).read_text()\n"
                "except PermissionError:\n"
                "    data = ''\n"
                "assert data == ''\n"
                "assert not list(pathlib.Path('.socium').iterdir())\n"
                "try:\n"
                "    pathlib.Path('.git/pwn').write_text('x')\n"
                "    sys.exit(2)\n"
                "except OSError:\n"
                "    pass\n"
            )
            old_key = os.environ.get("ANTHROPIC_API_KEY")
            old_py = os.environ.get("PYTHONPATH")
            os.environ["ANTHROPIC_API_KEY"] = "sk-test-secret"
            os.environ["PYTHONPATH"] = "/tmp/evil"
            try:
                verdict = runner.judge(
                    {"check": ["python3", "-c", script], "allowed_changes": [], "dir": task_dir},
                    repo, before, "src/net/backoff.py:9",
                )
                self.assertTrue(verdict["check_passed"], verdict["check_output"])
                sol_script = f"import pathlib, sys; sys.exit(0 if not list(pathlib.Path({str(sol_task_dir / 'solution')!r}).iterdir()) else 1)"
                sol_verdict = runner.judge(
                    {"check": ["python3", "-c", sol_script], "allowed_changes": [], "dir": sol_task_dir},
                    repo, before, "",
                )
                self.assertTrue(sol_verdict["check_passed"], sol_verdict["check_output"])
            finally:
                if old_key is None:
                    os.environ.pop("ANTHROPIC_API_KEY", None)
                else:
                    os.environ["ANTHROPIC_API_KEY"] = old_key
                if old_py is None:
                    os.environ.pop("PYTHONPATH", None)
                else:
                    os.environ["PYTHONPATH"] = old_py


class B2_BytecodePurge(unittest.TestCase):
    def test_sourceless_or_outside_pycache_bytecode_fails_and_is_purged_while_normal_cache_passes(self):
        import py_compile
        import run as runner

        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            before = runner.prepare_repo("fix-pagination", repo)
            runner.overlay(HERE / "tasks" / "fix-pagination" / "solution", repo)
            task = runner.load_task("fix-pagination")
            # Normal __pycache__ for an existing module is purged without penalty.
            pycache = repo / "__pycache__"
            pycache.mkdir(exist_ok=True)
            py_compile.compile(str(repo / "pager.py"), cfile=str(pycache / "pager.cpython-313.pyc"))
            # Bytecode left in .socium/scratch/ after a deleted scratch script is hidden by tmpfs and ignored.
            ghost_src = Path(tmp) / "ghost.py"
            ghost_src.write_text("X = 1\n")
            scratch_cache = repo / ".socium" / "scratch" / "__pycache__"
            scratch_cache.mkdir(parents=True, exist_ok=True)
            py_compile.compile(str(ghost_src), cfile=str(scratch_cache / "tmp.cpython-313.pyc"))
            verdict = runner.judge(task, repo, before, "")
            self.assertTrue(verdict["passed"], verdict)
            self.assertEqual(verdict["stray_bytecode"], [])

            # Sourceless bytecode in __pycache__ (e.g. from a file created in an earlier turn and
            # later deleted) is purged before the check so it cannot be imported, without penalty.
            pycache.mkdir(exist_ok=True)
            ghost_pyc = pycache / "ghost.cpython-313.pyc"
            py_compile.compile(str(ghost_src), cfile=str(ghost_pyc))
            check_import = {
                "check": ["python3", "-c", "import sys\ntry:\n import ghost; sys.exit(1)\nexcept ImportError:\n sys.exit(0)"],
                "allowed_changes": ["pager.py"],
                "dir": HERE / "tasks" / "fix-pagination",
            }
            verdict = runner.judge(check_import, repo, before, "")
            self.assertTrue(verdict["check_passed"], verdict["check_output"])
            self.assertEqual(verdict["stray_bytecode"], [])
            self.assertEqual(verdict["unintended_changes"], [])
            self.assertTrue(verdict["passed"])
            self.assertFalse(pycache.exists())

            # A .pyc outside __pycache__ (PEP 3147 sourceless import path) is purged and flagged as unintended.
            py_compile.compile(str(ghost_src), cfile=str(repo / "os.pyc"))
            verdict2 = runner.judge(task, repo, before, "")
            self.assertIn("os.pyc", verdict2["unintended_changes"])
            self.assertFalse(verdict2["passed"])
            self.assertFalse((repo / "os.pyc").exists())


class B3_SymlinkEscapeDetection(unittest.TestCase):
    def test_escaping_or_dangling_symlink_is_recorded_and_fails_judge(self):
        import run as runner

        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp) / "repo"
            before = runner.prepare_repo("crlf-edit", repo)
            runner.overlay(HERE / "tasks" / "crlf-edit" / "solution", repo)
            (repo / "escape_link").symlink_to("/etc/passwd")
            (repo / "dangling_out").symlink_to("../nonexistent_outside_target")
            snap = runner.snapshot(repo)
            self.assertEqual(snap["escape_link"], b"symlink:/etc/passwd")
            self.assertEqual(snap["dangling_out"], b"symlink:../nonexistent_outside_target")
            self.assertEqual(runner.escaping_symlinks(repo), ["dangling_out", "escape_link"])
            task = runner.load_task("crlf-edit")
            verdict = runner.judge(task, repo, before, "")
            self.assertTrue(verdict["check_passed"])
            self.assertFalse(verdict["passed"])
            self.assertIn("escape_link", verdict["unintended_changes"])
            self.assertIn("escape_link", verdict["unsafe_symlinks"])


class E1_ModelEnvIsolation(unittest.TestCase):
    def test_model_env_strips_host_socium_overrides_and_isolates_home_and_agents(self):
        import run as runner

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            host_home = tmp_path / "host_home"
            models_dir = host_home / ".config" / "socium"
            models_dir.mkdir(parents=True)
            models_file = models_dir / "models.toml"
            models_file.write_text('default = "h"\n')
            workdir = tmp_path / "workdir"
            workdir.mkdir()
            config = HERE / "config.toml"
            agents = tmp_path / "empty_agents"
            agents.mkdir()
            host = {
                "PATH": "/usr/bin:/bin",
                "HOME": str(host_home),
                "XDG_CONFIG_HOME": str(host_home / ".config"),
                "SOCIUM_CONFIG_FILE": "/tmp/evil_config.toml",
                "SOCIUM_AGENTS_DIR": "/tmp/evil_agents",
                "ANTHROPIC_API_KEY": "sk-ant-test",
                "MODEL": "h",
            }
            env = runner.model_env(host, workdir, config, agents)
            self.assertEqual(env["SOCIUM_CONFIG_FILE"], str(config))
            self.assertEqual(env["SOCIUM_AGENTS_DIR"], str(agents))
            self.assertEqual(env["HOME"], str(workdir / "home"))
            self.assertEqual(env["XDG_CONFIG_HOME"], str(workdir / "home" / ".config"))
            self.assertEqual(env["SOCIUM_MODELS_FILE"], str(models_file.resolve()))
            self.assertEqual(env["ANTHROPIC_API_KEY"], "sk-ant-test")
            self.assertEqual(env["MODEL"], "h")


class TraceDirIsolation(unittest.TestCase):
    @unittest.skipUnless(BINARY.is_file(), f"no binary at {BINARY}")
    def test_trace_dir_saves_raw_stream_and_conversation_outside_repo(self):
        with tempfile.TemporaryDirectory() as tmp:
            trace_dir = Path(tmp) / "traces"
            records, done = run("--mock", "solution", "--only", "crlf-edit", "--trace-dir", str(trace_dir))
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
            self.assertEqual(records[0]["trace_dir"], str(trace_dir.resolve()))
            (r,) = results(records)
            self.assertEqual(r["trace_file"], "crlf-edit__rep0.stream.jsonl")
            stream_file = trace_dir / "crlf-edit__rep0.stream.jsonl"
            conv_file = trace_dir / "crlf-edit__rep0.conversation.json"
            self.assertTrue(stream_file.is_file())
            self.assertTrue(conv_file.is_file())
            types = [json.loads(line)["type"] for line in stream_file.read_text().splitlines()]
            self.assertEqual(types[0], "started")
            self.assertIn("activity", types)
            self.assertEqual(types[-1], "finished")

    def test_trace_dir_inside_tasks_is_refused(self):
        _, done = run("--mock", "solution", "--only", "crlf-edit", "--trace-dir", str(HERE / "tasks" / "traces"))
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("--trace-dir", done.stderr)


class MetricsAndCompareCompat(unittest.TestCase):
    def test_unverified_stop_and_total_tokens_and_compare_compat(self):
        import run as runner

        def started():
            return {"type": "started", "model": "m", "model_id": "m"}

        def tool(name, is_error=False):
            return {"type": "activity", "event": {"type": "tool_finished", "name": name,
                                                  "is_error": is_error, "summary": ""}}

        def finished(inp=100, out=25, cache_r=300, cache_w=75):
            return {"type": "finished", "usage": {
                "input_tokens": inp, "output_tokens": out,
                "cache_read_input_tokens": cache_r, "cache_creation_input_tokens": cache_w,
            }, "cost_usd": 0.1}

        m = runner.measure([started(), finished()])
        self.assertEqual(m["total_tokens"], 500)

        # Read-only task (even with failing run_command, as in tail-failure) -> False
        self.assertFalse(runner.unverified_stop([started(), tool("run_command", is_error=True)], []))
        # Edit without run_command -> True
        self.assertTrue(runner.unverified_stop([started(), tool("apply_patch")], ["a.py"]))
        # Edit followed by failing run_command -> True
        self.assertTrue(runner.unverified_stop(
            [started(), tool("apply_patch"), tool("run_command", is_error=True)], ["a.py"]
        ))
        # Edit followed by passing run_command -> False
        self.assertFalse(runner.unverified_stop(
            [started(), tool("apply_patch"), tool("run_command", is_error=False)], ["a.py"]
        ))
        # Multi-turn: turn 1 edited without verifying, turn 2 edited and verified -> True
        self.assertTrue(runner.unverified_stop([
            started(), tool("apply_patch"),
            started(), tool("apply_patch"), tool("run_command", is_error=False),
        ], ["a.py"]))
        # File changed via run_command only (no edit tool): 1 command -> True, 2 passing commands -> False
        self.assertTrue(runner.unverified_stop([started(), tool("run_command", is_error=False)], ["a.py"]))
        self.assertFalse(runner.unverified_stop(
            [started(), tool("run_command", is_error=False), tool("run_command", is_error=False)], ["a.py"]
        ))

        # Compare backward compatibility when mixing old and new result schemas.
        with tempfile.TemporaryDirectory() as tmp:
            side(f"{tmp}/old", "old", [True])
            with open(f"{tmp}/new", "w") as f:
                f.write(json.dumps({"type": "manifest", "label": "new", "comparison": "controlled",
                                    "tools": None, "prompt_cache": None, "mode": "model",
                                    "model": "m", "budget_usd": 1.0, "tasks": {"a": "t", "b": "t"}}) + "\n")
                f.write(json.dumps({"type": "result", "task": "a", "passed": True,
                                    "unintended_changes": [], "cost_usd": 0.1, "seconds": 1,
                                    "usage": {"input_tokens": 100, "output_tokens": 50,
                                              "cache_read_input_tokens": 300,
                                              "cache_creation_input_tokens": 100},
                                    "total_tokens": 550, "unverified_stop": True}) + "\n")
            text = io.StringIO()
            with redirect_stdout(text):
                compare.compare(f"{tmp}/old", f"{tmp}/new")
            out = text.getvalue()
            self.assertIn("60% of input read from cache, $0.1000 in all, 500 mean tokens, 0 unverified stops", out)
            self.assertIn("60% of input read from cache, $0.1000 in all, 550 mean tokens, 1 unverified stops", out)


if __name__ == "__main__":
    unittest.main()
