"""Checks that comparing harnesses keeps the key, this machine and the answers
out of an agent's reach, with a fake key and loopback models.

    nix develop -c python3 -m unittest evals/test_harnesses.py

The tests of real containers run when HARNESS_EVAL_IMAGE names an image that
Docker has.
"""
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import run as runner  # noqa: E402
from agent_tree import MAX_FILE_BYTES, changed_paths, snapshot_tree  # noqa: E402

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


if __name__ == "__main__":
    unittest.main()
