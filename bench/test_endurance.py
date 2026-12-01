"""Checks endurance.py's rules with a small agent that makes one chosen mistake.

    python3 -m unittest bench/test_endurance.py
"""
import json
import subprocess
import sys
import unittest
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import endurance  # noqa: E402

EXPECTED = {
    "none": None,
    "lose-newest-result": "a step ran more than once",
    "drop-middle-result": "results were missing that no summary stands for",
    "drop-oldest-results": "results were missing that no summary stands for",
    "forget-prompt": "a request held neither the prompt nor the summary",
    "reply-on-stderr": "the final reply never reached stdout",
}


def agent(url, mistake, prompt):
    history, lost = [{"role": "user", "content": prompt}], False
    for turn in range(40):
        body = {"model": "mock-model", "tools": [{"name": "bash"}], "messages": history}
        request = urllib.request.Request(url, json.dumps(body).encode(), {"Content-Type": "application/json"})
        with urllib.request.urlopen(request) as reply:
            lines = reply.read().decode().splitlines()
        events = [json.loads(line[5:]) for line in lines if line.startswith("data:")]
        block = next(e["content_block"] for e in events if e["type"] == "content_block_start")
        delta = next(e["delta"] for e in events if e["type"] == "content_block_delta")
        if block["type"] == "text":
            print(delta["text"], file=sys.stderr if mistake == "reply-on-stderr" else sys.stdout)
            return 0
        call = json.loads(delta["partial_json"])
        result = subprocess.run(["sh", "-c", call["command"]], capture_output=True, text=True).stdout
        if mistake == "lose-newest-result" and turn == 4 and not lost:
            lost = True
            continue
        history += [
            {"role": "assistant", "content": [{**block, "input": call}]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": block["id"], "content": result}]},
        ]
        if turn == 4:
            if mistake == "drop-middle-result":
                del history[3:5]
            elif mistake == "drop-oldest-results":
                del history[1:5]
            elif mistake == "forget-prompt":
                del history[0]
    return 3


class Rules(unittest.TestCase):
    def test_each_mistake_fails_for_its_own_reason_and_a_correct_run_passes(self):
        for mistake, failure in EXPECTED.items():
            with self.subTest(mistake):
                endurance.AGENTS["fake"] = lambda port, home, window, mistake=mistake: (
                    {}, [__file__, f"http://127.0.0.1:{port}/v1/messages", mistake, endurance.PROMPT])
                self.addCleanup(endurance.AGENTS.pop, "fake", None)
                result = endurance.run_once("fake", sys.executable, "rounds-10")
                self.assertEqual(result["failure"], failure, result["output_tail"])


if __name__ == "__main__":
    sys.exit(agent(*sys.argv[1:]))
