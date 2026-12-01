#!/usr/bin/env python3
"""Compare how coding agents carry one scripted turn to its end.

agents.py measures what one short reply costs. This measures whether a turn
survives what a real one meets: many tool rounds, a provider that fails, a
stream that breaks, and tool calls the model got wrong. Every agent gets the
same script from a loopback model on its own wire, in its headless mode.

Step n of a script is a shell command that appends n to steps.log and prints
a marker, sent through whichever shell tool the agent offers. The marker is
worked out by the shell, so only the command's result holds it. The model
picks the next step from the highest marker in the history it is sent, so
title requests and retries cannot shift the script. When an agent runs a
command and loses its newest result, the model asks for that step again. A case's fault replaces the model's answer at one step, a set number
of times.

A run passes only when the agent exits 0, steps.log holds every step once and
in order, every planned fault was served, every request that offers the shell
tool still holds the prompt or the model's summary, no result is missing from
those requests unless the model's summary stands for it, and the final reply
is on stdout. A command that ran twice fails the run.

The window cases give every agent a small context window and have each step
print filler, so that the whole history cannot fit, and fail when the history
never had to shrink. The model refuses a request over the window with its
wire's own error. It answers a request to summarize the history with a fixed
text and the highest marker it was sent. No agent has gone over the window
so far, so recovery from that refusal is not tested.

test_endurance.py checks these rules with agents that each make one mistake.
The cases were chosen after reading Socium's limits, and none were held back,
so equal totals do not show that two agents are equally reliable.

The agents run with their approvals off, and Codex and dsh with their
sandboxes off as well. The only commands are the ones in this file, but run
other agents in a container without network access all the same.

usage: endurance.py AGENT=PATH [AGENT=PATH ...] [--case NAME ...] [--repeat N] --out FILE
       AGENT is one of: socium codex dsh; AGENT:LABEL=PATH names one side of
       a comparison of two binaries
"""
import argparse
import hashlib
import json
import os
import re
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

PROMPT = "Carry out every step of the release checklist, one command at a time, then report."
FINAL_REPLY = "All checklist steps are finished."
SIDE_REPLY = "Checklist"
MARKER = re.compile(r"finished-(\d+)")
MARKER_FACTOR = 7
KEY = "sk-loopback-not-a-real-key"
OUTPUT_TOKENS = 20
FAULT_STEP = 3
FAULT_STEPS = 5
TIMEOUT_SECONDS = 300
MAX_OUTPUT_TOKENS = 8_000
# About 11,400 characters, under every agent's limit for one tool result.
FILLER = "seq 1 2500"
SUMMARY = "Every checklist step so far is done. Continue with the next step."
# What marks a request to summarize the history, in its system prompt
# (Socium) or its last message (Codex, dsh).
SUMMARY_REQUESTS = ("You compact the conversation history", "CONTEXT CHECKPOINT COMPACTION",
                    "acting as a compaction engine")

# name: (steps, fault or None, times the fault is served)
CASES = {
    "rounds-10": (10, None, 0),
    "rounds-19": (19, None, 0),
    "rounds-20": (20, None, 0),
    "rounds-60": (60, None, 0),
    "rounds-150": (150, None, 0),
    "rounds-250": (250, None, 0),
    "http-429": (FAULT_STEPS, "http-429", 1),
    "http-500": (FAULT_STEPS, "http-500", 1),
    "http-503-three-times": (FAULT_STEPS, "http-503", 3),
    "http-503-four-times": (FAULT_STEPS, "http-503", 4),
    "closed-before-output": (FAULT_STEPS, "closed-before-output", 1),
    "closed-in-text": (FAULT_STEPS, "closed-in-text", 1),
    "closed-in-tool-input": (FAULT_STEPS, "closed-in-tool-input", 1),
    "closed-in-text-twice": (FAULT_STEPS, "closed-in-text", 2),
    # The whole call arrives, but not the end of the reply that holds it.
    "closed-after-tool-call": (FAULT_STEPS, "closed-after-tool-call", 1),
    "invalid-tool-json": (FAULT_STEPS, "invalid-tool-json", 1),
    "unknown-tool": (FAULT_STEPS, "unknown-tool", 1),
}

# name: the model's context window in tokens, which the agent is told of
WINDOWS = {"window-60": 100_000, "window-60-summary-503": 100_000}
CASES["window-60"] = (60, None, 0)
# The fault replaces the answer to the first request for a summary.
CASES["window-60-summary-503"] = (60, "summary-503", 1)


# The agents' shell tools, by name: how each takes one command line.
SHELL_TOOLS = {
    "run_command": lambda line: {"command": ["sh", "-c", line]},
    "exec_command": lambda line: {"cmd": line},
    "bash": lambda line: {"command": line, "description": "Run the next checklist step"},
}


def steps_done(repo):
    log = repo / "steps.log"
    return log.read_text().split() if log.exists() else []


def shell_tool(body):
    names = {t.get("name") or t.get("function", {}).get("name") for t in body.get("tools") or []}
    return next((name for name in SHELL_TOOLS if name in names), None)


def history_of(body):
    return body.get("messages") or body.get("input") or []


def finished_steps(body):
    """The steps whose results, or a summary that ends with them, the agent
    sent back, in order."""
    return sorted({int(n) // MARKER_FACTOR for n in MARKER.findall(json.dumps(history_of(body)))})


def lost_results(body):
    """Whether results are missing that no summary stands for."""
    steps = finished_steps(body)
    if not steps:
        return False
    summarized = SUMMARY in json.dumps(history_of(body))
    return steps != list(range(steps[0], steps[-1] + 1)) or (steps[0] > 1 and not summarized)


def asks_for_summary(body):
    history = history_of(body)
    ends = json.dumps([body.get("system") or body.get("instructions"), history[-1:]])
    return any(mark in ends for mark in SUMMARY_REQUESTS)


class Reply:
    """One model answer: text, or a tool call with its arguments as text."""

    def __init__(self, request_id, text=None, tool=None, arguments=""):
        self.id, self.text, self.tool, self.arguments = request_id, text, tool, arguments


def anthropic_events(reply, input_tokens):
    usage = {"input_tokens": input_tokens, "output_tokens": 1}
    if reply.tool:
        block = {"type": "tool_use", "id": f"toolu_{reply.id}", "name": reply.tool, "input": {}}
        delta, stop = {"type": "input_json_delta", "partial_json": reply.arguments}, "tool_use"
    else:
        block = {"type": "text", "text": ""}
        delta, stop = {"type": "text_delta", "text": reply.text}, "end_turn"
    return [
        {"type": "message_start", "message": {
            "id": f"msg_{reply.id}", "type": "message", "role": "assistant", "model": "mock-model",
            "content": [], "stop_reason": None, "stop_sequence": None, "usage": usage}},
        {"type": "content_block_start", "index": 0, "content_block": block},
        {"type": "content_block_delta", "index": 0, "delta": delta},
        {"type": "content_block_stop", "index": 0},
        {"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": None},
         "usage": {"output_tokens": OUTPUT_TOKENS}},
        {"type": "message_stop"},
    ]


def responses_events(reply, input_tokens):
    response = {"id": f"resp_{reply.id}", "object": "response", "status": "in_progress",
                "model": "mock-model", "output": []}
    if reply.tool:
        item = {"type": "function_call", "id": f"fc_{reply.id}", "call_id": f"call_{reply.id}",
                "name": reply.tool, "arguments": reply.arguments, "status": "completed"}
        started = {**item, "arguments": "", "status": "in_progress"}
        delta = {"type": "response.function_call_arguments.delta", "item_id": item["id"],
                 "output_index": 0, "delta": reply.arguments}
    else:
        item = {"type": "message", "id": f"msg_{reply.id}", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": reply.text, "annotations": []}]}
        started = {**item, "content": [], "status": "in_progress"}
        delta = {"type": "response.output_text.delta", "item_id": item["id"],
                 "output_index": 0, "content_index": 0, "delta": reply.text}
    usage = {"input_tokens": input_tokens, "output_tokens": OUTPUT_TOKENS,
             "total_tokens": input_tokens + OUTPUT_TOKENS,
             "input_tokens_details": {"cached_tokens": 0}, "output_tokens_details": {"reasoning_tokens": 0}}
    return [
        {"type": "response.created", "response": response},
        {"type": "response.output_item.added", "output_index": 0, "item": started},
        delta,
        {"type": "response.output_item.done", "output_index": 0, "item": item},
        {"type": "response.completed",
         "response": {**response, "status": "completed", "output": [item], "usage": usage}},
    ]


def encode(events):
    return b"".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n".encode() for e in events)


def prompt_parts(body):
    """The request in the order a provider caches it, as comparable parts."""
    system = body.get("system") or body.get("instructions")
    parts = [body.get("tools"), system, *(body.get("messages") or body.get("input") or [])]
    return [json.dumps(without_cache_marks(p), sort_keys=True) for p in parts]


def without_cache_marks(value):
    # A cache breakpoint moves every round and is not part of the prompt.
    if isinstance(value, dict):
        return {k: without_cache_marks(v) for k, v in value.items() if k != "cache_control"}
    if isinstance(value, list):
        return [without_cache_marks(v) for v in value]
    return value


class Script:
    """What the loopback model has been asked and what it answers next."""

    def __init__(self, repo, steps, fault, times, window=None):
        self.repo, self.steps, self.fault, self.faults_left = repo, steps, fault, times
        self.window = window
        self.summaries = 0
        self.refused = 0
        self.lost_task = False
        self.lost_results = False
        self.lock = threading.Lock()
        self.requests = []
        self.side_requests = 0
        self.last_parts = None

    def answer(self, body, size):
        """The reply to one request, and the fault to serve in its place."""
        with self.lock:
            if self.window and size // 4 > self.window:
                self.refused += 1
                return Reply(f"refused{self.refused}", text=""), "window"
            if asks_for_summary(body):
                self.summaries += 1
                steps = finished_steps(body)
                marker = f" Last result: finished-{steps[-1] * MARKER_FACTOR}." if steps else ""
                reply = Reply(f"summary{self.summaries}", text=SUMMARY + marker)
                if self.fault == "summary-503" and self.faults_left:
                    self.faults_left -= 1
                    return reply, "http-503"
                return reply, None
            tool = shell_tool(body)
            if tool is None:
                self.side_requests += 1
                return Reply(f"side{self.side_requests}", text=SIDE_REPLY), None
            sent = json.dumps(history_of(body))
            if PROMPT not in sent and SUMMARY not in sent:
                self.lost_task = True
            self.lost_results = self.lost_results or lost_results(body)
            parts = prompt_parts(body)
            kept = None
            if self.last_parts is not None:
                shared = 0
                for old, new in zip(self.last_parts, parts):
                    if old != new:
                        break
                    shared += len(old)
                kept = shared / sum(map(len, self.last_parts))
            self.last_parts = parts
            self.requests.append({"bytes": size, "prefix_kept": kept})
            request_id = str(len(self.requests))
            if len(self.requests) > 3 * self.steps + 20:
                return Reply(request_id, text="The script was asked too often."), None
            step = max(finished_steps(body), default=0) + 1
            if step > self.steps:
                return Reply(request_id, text=FINAL_REPLY), None
            command = f"echo {step} >> steps.log; echo finished-$(({step} * {MARKER_FACTOR}))"
            if self.window:
                command += f"; {FILLER}"
            arguments = json.dumps(SHELL_TOOLS[tool](command))
            reply = Reply(request_id, tool=tool, arguments=arguments)
            if self.fault and self.fault != "summary-503" and step == FAULT_STEP and self.faults_left:
                self.faults_left -= 1
                return reply, self.fault
            return reply, None


def make_handler(script):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def whole(self, data, content_type="application/json", status=200):
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def broken(self, data):
            """A chunked stream that sends `data` and then loses its connection."""
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            if data:
                self.wfile.write(f"{len(data):x}\r\n".encode() + data + b"\r\n")
            self.wfile.flush()
            time.sleep(0.05)
            self.close_connection = True
            self.connection.shutdown(socket.SHUT_RDWR)

        def do_GET(self):
            self.whole(json.dumps({"object": "list", "data": [
                {"id": "mock-model", "object": "model", "owned_by": "mock"}]}).encode())

        def do_POST(self):
            raw = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            path = self.path.split("?")[0]
            if path.endswith("/messages"):
                events = anthropic_events
            elif path.endswith("/responses"):
                events = responses_events
            else:
                self.whole(b'{"error": {"message": "unknown path"}}', status=404)
                return
            reply, fault = script.answer(json.loads(raw), len(raw))
            tokens = len(raw) // 4
            if fault == "window":
                if events is anthropic_events:
                    self.whole(json.dumps({"type": "error", "error": {
                        "type": "invalid_request_error",
                        "message": f"prompt is too long: {tokens} tokens > {script.window} maximum",
                    }}).encode(), status=400)
                else:
                    self.whole(encode([{"type": "response.failed", "response": {
                        "id": f"resp_{reply.id}", "object": "response", "status": "failed",
                        "error": {"code": "context_length_exceeded", "message":
                                  "Your input exceeds the context window of this model. "
                                  "Please adjust your input and try again."}}}]), "text/event-stream")
                return
            if fault and fault.startswith("http-"):
                status = int(fault.removeprefix("http-"))
                kind = "rate_limit_error" if status == 429 else "api_error"
                self.whole(json.dumps({"type": "error", "error": {
                    "type": kind, "message": "temporary failure"}}).encode(), status=status)
                return
            if fault == "closed-before-output":
                self.broken(b"")
                return
            if fault == "closed-in-text":
                partial = Reply(reply.id, text="Next I will run the")
                self.broken(encode(events(partial, tokens)[:3]))
                return
            if fault == "closed-in-tool-input":
                partial = Reply(reply.id, tool=reply.tool, arguments=reply.arguments[:12])
                self.broken(encode(events(partial, tokens)[:3]))
                return
            if fault == "closed-after-tool-call":
                # Up to the end of the block or item: the call is complete.
                self.broken(encode(events(reply, tokens)[:4]))
                return
            if fault == "invalid-tool-json":
                reply = Reply(reply.id, tool=reply.tool, arguments=reply.arguments[:-2])
            elif fault == "unknown-tool":
                reply = Reply(reply.id, tool="no_such_tool", arguments="{}")
            self.whole(encode(events(reply, tokens)), "text/event-stream")

        def log_message(self, *args):
            pass

    return Handler


class Server(ThreadingHTTPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        # A client may hang up on a stream this file broke on purpose.
        if not isinstance(sys.exc_info()[1], (ConnectionError, OSError)):
            super().handle_error(request, client_address)


def socium(port, home, window):
    models = home / "models.toml"
    models.write_text(
        "[providers.mock]\n"
        'wire = "anthropic"\napi_key_env = "MOCK_API_KEY"\n'
        f'base_url = "http://127.0.0.1:{port}/anthropic"\n'
        "[[models]]\n"
        'alias = "mock"\nprovider = "mock"\nid = "mock-model"\n'
        f"context_window = {window or 200_000}\nmax_output_tokens = {MAX_OUTPUT_TOKENS}\n"
    )
    config = home / "config.toml"
    config.write_text('[approval]\ncommands = "auto"\n')
    return {"SOCIUM_MODELS_FILE": str(models), "SOCIUM_CONFIG_FILE": str(config),
            "MODEL": "mock", "MOCK_API_KEY": KEY}, ["-p", PROMPT]


def codex(port, home, window):
    codex_home = home / ".codex"
    codex_home.mkdir()
    (codex_home / "config.toml").write_text(
        'model = "mock-model"\nmodel_provider = "mock"\n'
        + (f"model_context_window = {window}\n" if window else "") +
        "[model_providers.mock]\n"
        f'name = "mock"\nbase_url = "http://127.0.0.1:{port}/v1"\nwire_api = "responses"\n'
        'env_key = "MOCK_API_KEY"\nsupports_websockets = false\n'
    )
    return {"CODEX_HOME": str(codex_home), "MOCK_API_KEY": KEY}, [
        "exec", "--skip-git-repo-check", "--dangerously-bypass-approvals-and-sandbox", PROMPT]


def dsh(port, home, window):
    patch = []
    if window:
        overlay = home / "window.patch.yml"
        overlay.write_text(json.dumps([{"id": "llm-deepseek", "config": {
            "maxTokens": MAX_OUTPUT_TOKENS,
            "models": [{"id": "deepseek-flash", "contextWindow": window}],
        }}, {"id": "compaction-basic", "config": {
            # The default 65,536 is for a 1M window; dsh's documentation says
            # to lower it for a small one. Compaction then starts at 80%.
            "headroomTokens": 12_000,
        }}]))
        patch = ["--patch", str(overlay)]
    return {
        "DSH_HOME": str(home / ".dsh"), "DEEPSEEK_API_KEY": KEY,
        "DEEPSEEK_BASE_URL": f"http://127.0.0.1:{port}/anthropic",
        "DSH_PERMISSION_MODE": "danger-full-access",
    }, ["--profile", "headless", *patch, PROMPT]


AGENTS = {"socium": socium, "codex": codex, "dsh": dsh}


def run_once(agent, binary, case):
    steps, fault, times = CASES[case]
    window = WINDOWS.get(case)
    with tempfile.TemporaryDirectory(prefix="endurance-") as tmp:
        workdir = Path(tmp)
        repo, home = workdir / "repo", workdir / "home"
        repo.mkdir()
        home.mkdir()
        (repo / "README.md").write_text("# Release checklist\n")
        subprocess.run(["git", "init", "-q"], cwd=repo, check=True, capture_output=True)
        script = Script(repo, steps, fault, times, window)
        server = Server(("127.0.0.1", 0), make_handler(script))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        extra, args = AGENTS[agent](server.server_address[1], home, window)
        env = {"PATH": os.environ.get("PATH", ""), "HOME": str(home),
               "XDG_CONFIG_HOME": str(home / ".config"), "TERM": "dumb", **extra}
        output, errors = workdir / "output", workdir / "stderr"
        timed_out = threading.Event()
        with output.open("wb") as sink, errors.open("wb") as error_sink:
            started = time.perf_counter()
            process = subprocess.Popen([binary, *args], cwd=repo, env=env, stdin=subprocess.DEVNULL,
                                       stdout=sink, stderr=error_sink, start_new_session=True)

            def stop():
                timed_out.set()
                os.killpg(process.pid, signal.SIGKILL)

            timer = threading.Timer(TIMEOUT_SECONDS, stop)
            timer.start()
            code = process.wait()
            wall = time.perf_counter() - started
            timer.cancel()
        server.shutdown()
        server.server_close()
        text = output.read_bytes().decode(errors="replace")
        error_text = errors.read_bytes().decode(errors="replace")
        done = steps_done(repo)
    expected = [str(n) for n in range(1, steps + 1)]
    kept = [r["prefix_kept"] for r in script.requests if r["prefix_kept"] is not None]
    if timed_out.is_set():
        failure = f"timed out after {TIMEOUT_SECONDS} s"
    elif len(done) != len(set(done)):
        failure = "a step ran more than once"
    elif code != 0:
        failure = f"exit {code}"
    elif done != expected:
        failure = "steps are missing or out of order"
    elif script.faults_left:
        failure = "a planned fault was never served"
    elif script.lost_task:
        failure = "a request held neither the prompt nor the summary"
    elif script.lost_results:
        failure = "results were missing that no summary stands for"
    elif window and min(kept, default=1.0) == 1.0:
        failure = "the history never had to shrink"
    elif FINAL_REPLY not in text:
        failure = "the final reply never reached stdout"
    else:
        failure = None
    return {
        "passed": failure is None,
        "failure": failure,
        "steps_done": len(done),
        "steps": steps,
        "faults_served": times - script.faults_left,
        "requests": len(script.requests),
        "side_requests": script.side_requests,
        "summaries": script.summaries,
        "refused_over_window": script.refused,
        "request_bytes": sum(r["bytes"] for r in script.requests),
        "min_prefix_kept": round(min(kept), 4) if kept else None,
        "wall_ms": round(wall * 1000, 1),
        "output_tail": (text[-200:] + error_text[-300:]) if failure else "",
    }


def digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def main():
    parser = argparse.ArgumentParser(usage=__doc__.rsplit("usage: ", 1)[1])
    parser.add_argument("agents", nargs="+", metavar="AGENT=PATH")
    parser.add_argument("--case", action="append", choices=list(CASES))
    parser.add_argument("--repeat", type=int, default=3)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    sides = {}
    for item in args.agents:
        label, path = item.split("=", 1)
        agent = label.split(":")[0]
        if agent not in AGENTS:
            parser.error(f"unknown agent {agent}")
        found = shutil.which(path)
        if not found:
            parser.error(f"no executable at {path}")
        sides[label] = (agent, str(Path(found).absolute()))

    cases = args.case or list(CASES)
    runs = {label: {case: [] for case in cases} for label in sides}
    for repetition in range(args.repeat):
        for case in cases:
            for label, (agent, binary) in sides.items():
                result = run_once(agent, binary, case)
                runs[label][case].append(result)
                print(f"[{repetition + 1}/{args.repeat}] {case} {label}: "
                      + ("pass" if result["passed"] else f"FAIL ({result['failure']})")
                      + f", {result['steps_done']}/{result['steps']} steps, "
                      f"{result['requests']} requests, {result['wall_ms']} ms", file=sys.stderr)

    report = {"repeat": args.repeat, "load": os.getloadavg(), "bench_sha256": digest(__file__), "agents": {}}
    for label, by_case in runs.items():
        report["agents"][label] = {
            # The file may be a wrapper script; the real path also names its
            # Nix store output.
            "path": os.path.realpath(sides[label][1]),
            "sha256": digest(sides[label][1]),
            "cases": {case: {
                "passed": sum(r["passed"] for r in results),
                "runs": len(results),
                "median_wall_ms": statistics.median(r["wall_ms"] for r in results),
                "results": results,
            } for case, results in by_case.items()},
        }
    args.out.write_text(json.dumps(report, indent=2) + "\n")

    print("| Case | " + " | ".join(sides) + " |")
    print("|---|" + "---|" * len(sides))
    for case in cases:
        cells = [report["agents"][label]["cases"][case] for label in sides]
        print(f"| {case} | " + " | ".join(f"{c['passed']}/{c['runs']}" for c in cells) + " |")
    return 0


if __name__ == "__main__":
    sys.exit(main())
