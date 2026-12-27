#!/usr/bin/env python3
"""Run every test of test_evals.py, several at a time.

The slowest tests wait for timeouts, so side by side they take little longer
than one of them. Each class runs in a process of its own; MockRuns, which
holds most of the slow tests, runs each test in one.

usage: run_tests.py   (after `cargo build`, in `nix develop`)
"""
import re
import subprocess
import sys
import time
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
SPLIT = {"MockRuns"}
AT_ONCE = 6


def tests(suite):
    for test in suite:
        if isinstance(test, unittest.TestSuite):
            yield from tests(test)
        else:
            yield test


def run(part):
    started = time.monotonic()
    done = subprocess.run(
        [sys.executable, "-m", "unittest", f"test_evals.{part}"],
        cwd=HERE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
    )
    ran = re.search(r"^Ran (\d+) tests?", done.stdout, re.MULTILINE)
    skipped = re.search(r"skipped=(\d+)", done.stdout)
    return (part, done, int(ran[1]) if ran else 0, int(skipped[1]) if skipped else 0,
            time.monotonic() - started)


def main():
    sys.path.insert(0, str(HERE))
    parts = {}
    for test in tests(unittest.defaultTestLoader.loadTestsFromName("test_evals")):
        # A module that does not load is a test that fails, from unittest.
        name = type(test).__name__
        part = f"{name}.{test._testMethodName}" if name in SPLIT else name
        parts[part] = parts.get(part, 0) + 1
    # The slow ones first, so that none of them is left for the end.
    order = sorted(parts, key=lambda part: part.split(".")[0] not in SPLIT | {"SelfCheck"})
    failed = ran = skipped = 0
    with ThreadPoolExecutor(max_workers=AT_ONCE) as pool:
        for part, done, count, left_out, seconds in pool.map(run, order):
            good = done.returncode == 0 and count == parts[part]
            print(f"{'ok' if good else 'FAIL'} {part}: {count} of {parts[part]} tests, {seconds:.0f}s")
            if not good:
                print(done.stdout)
            failed += not good
            ran += count
            skipped += left_out
    print(f"{ran} of {sum(parts.values())} tests ran, {skipped} of them skipped; {failed} parts failed")
    return 1 if failed or not parts else 0


if __name__ == "__main__":
    sys.exit(main())
