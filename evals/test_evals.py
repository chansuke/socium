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


def results(records):
    return [r for r in records if r["type"] == "result"]


class SelfCheck(unittest.TestCase):
    def test_every_check_fails_untouched_and_passes_its_solution(self):
        _, done = run("--self-check")
        self.assertEqual(done.returncode, 0, done.stdout)


@unittest.skipUnless(BINARY.is_file(), f"no binary at {BINARY}")
class MockRuns(unittest.TestCase):
    def test_the_solution_passes_every_task(self):
        records, done = run("--mock", "solution")
        self.assertEqual(done.returncode, 0, done.stdout)
        runs = results(records)
        self.assertEqual(len(runs), len(list(HERE.glob("tasks/*/task.toml"))))
        for r in runs:
            self.assertTrue(r["passed"], r["task"])
            self.assertGreater(r["usage"]["input_tokens"], 0)
            self.assertGreater(r["cost_usd"], 0)
            self.assertEqual(r["exit_statuses"], [0] * r["turns_sent"])
        manifest = records[0]
        self.assertEqual(manifest["type"], "manifest")
        self.assertEqual(set(manifest["tasks"]), {r["task"] for r in runs})
        self.assertIsNotNone(manifest["binary_sha256"])

    def test_a_claim_of_success_without_the_work_fails(self):
        records, done = run("--mock", "nothing")
        self.assertEqual(done.returncode, 1)
        self.assertEqual([r["task"] for r in results(records) if r["passed"]], [])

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


if __name__ == "__main__":
    unittest.main()
