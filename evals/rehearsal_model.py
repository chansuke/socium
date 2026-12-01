#!/usr/bin/env python3
"""A loopback model for rehearsing run_harnesses.py without paying.

It speaks both wires that run_harnesses.py uses, and knows every task. In
each conversation it first runs one command that shows what the agent's
shell can see, and in the last turn one that writes the task's solution.
Every other request gets a short text, and the last one the task's reply.txt
if there is one. Markers worked out by the shell show that a command ran.

Each line of the log holds one request: its wire, top-level fields, tools,
settings, the kind of the key it carried, and, once, what the shell could see.

usage: rehearsal_model.py --port-file FILE --log FILE [--fail N ...]
       --fail N answers the Nth request with status 503
"""
import argparse
import base64
import json
import re
import shlex
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from run import TASKS, load_task  # noqa: E402

TOOLS = "python3 cargo rustc cc git rg node make sed sh bash env"
LOOKED = re.compile(r"looked-start\n(.*?)looked-end-35", re.DOTALL)
LOOK = (
    "echo looked-start; echo path=$PATH; "
    f"for tool in {TOOLS}; do echo tool $tool=$(command -v $tool); done; "
    "echo names=$(env | cut -d= -f1 | grep -iE 'key|token|secret|passw' | sort | tr '\\n' ' '); "
    "echo answers=$(find / -path /proc -prune -o \\( -path '*/evals/tasks' -o -path '*evals/tasks/*/check.py' \\) "
    "-print 2>/dev/null | wc -l); "
    "echo network=$(ls /sys/class/net 2>/dev/null | tr '\\n' ' '); echo looked-end-$((5 * 7))"
)
SOLVED = "solution-written-42"
# How each agent's shell tool takes one command line.
SHELLS = {
    "run_command": lambda line: {"command": ["sh", "-c", line]},
    "exec_command": lambda line: {"cmd": line},
    "shell_command": lambda line: {"command": line},
    "shell": lambda line: {"command": ["bash", "-c", line]},
    "bash": lambda line: {"command": line, "description": "Run one command"},
}


def solution_command(task_name):
    task = TASKS / task_name
    parts = []
    for source in sorted((task / "solution").rglob("*")) if (task / "solution").is_dir() else ():
        if source.is_file() and "__pycache__" not in source.parts:
            path = source.relative_to(task / "solution").as_posix()
            data = base64.b64encode(source.read_bytes()).decode()
            parts.append(f"mkdir -p {shlex.quote(str(Path(path).parent))} && "
                         f"echo {data} | base64 -d > {shlex.quote(path)}")
    return " && ".join([*parts, "echo solution-written-$((6 * 7))"])


def strings(value):
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for inner in value.values():
            yield from strings(inner)
    elif isinstance(value, list):
        for inner in value:
            yield from strings(inner)


class Script:
    def __init__(self, failures):
        self.tasks = {path.parent.name: load_task(path.parent.name) for path in sorted(TASKS.glob("*/task.toml"))}
        self.failures = failures
        self.lock = threading.Lock()
        self.count = 0

    def next(self, body):
        """The number of this request, a command or None, and a reply."""
        with self.lock:
            self.count += 1
            number = self.count
        history = "\n".join(strings(body.get("messages") or body.get("input") or []))
        turns = {name: sum(turn in history for turn in task["turns"]) for name, task in self.tasks.items()}
        name = max(turns, key=lambda key: (turns[key], len(self.tasks[key]["turns"][0])))
        looked = LOOKED.search(history)
        if shell_of(body) is None or not turns[name]:
            return number, None, "Noted.", None
        if not looked:
            return number, LOOK, None, None
        last = turns[name] == len(self.tasks[name]["turns"])
        if last and SOLVED not in history and (TASKS / name / "solution").is_dir():
            return number, solution_command(name), None, looked[1]
        reply = TASKS / name / "reply.txt"
        return number, None, reply.read_text() if last and reply.exists() else "Done.", looked[1]


def tool_names(tools):
    for tool in tools or []:
        yield tool.get("name") or tool.get("type")
        yield from (f"{tool.get('name')}.{name}" for name in tool_names(tool.get("tools")))


def shell_of(body):
    return next((name for name in tool_names(body.get("tools")) if name in SHELLS), None)


def anthropic_events(number, tool, arguments, text, tokens):
    if tool:
        block = {"type": "tool_use", "id": f"toolu_{number}", "name": tool, "input": {}}
        delta = {"type": "input_json_delta", "partial_json": json.dumps(arguments)}
    else:
        block, delta = {"type": "text", "text": ""}, {"type": "text_delta", "text": text}
    return [
        {"type": "message_start", "message": {
            "id": f"msg_{number}", "type": "message", "role": "assistant", "model": "rehearsal", "content": [],
            "stop_reason": None, "stop_sequence": None,
            "usage": {"input_tokens": tokens, "cache_read_input_tokens": 0, "output_tokens": 1}}},
        {"type": "content_block_start", "index": 0, "content_block": block},
        {"type": "content_block_delta", "index": 0, "delta": delta},
        {"type": "content_block_stop", "index": 0},
        {"type": "message_delta", "delta": {"stop_reason": "tool_use" if tool else "end_turn", "stop_sequence": None},
         "usage": {"input_tokens": tokens, "output_tokens": 20}},
        {"type": "message_stop"},
    ]


def responses_events(number, tool, arguments, text, tokens):
    response = {"id": f"resp_{number}", "object": "response", "status": "in_progress", "model": "rehearsal",
                "output": []}
    if tool:
        item = {"type": "function_call", "id": f"fc_{number}", "call_id": f"call_{number}", "name": tool,
                "arguments": json.dumps(arguments), "status": "completed"}
        started = {**item, "arguments": "", "status": "in_progress"}
        delta = {"type": "response.function_call_arguments.delta", "item_id": item["id"], "output_index": 0,
                 "delta": item["arguments"]}
    else:
        item = {"type": "message", "id": f"msg_{number}", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": text, "annotations": []}]}
        started = {**item, "content": [], "status": "in_progress"}
        delta = {"type": "response.output_text.delta", "item_id": item["id"], "output_index": 0,
                 "content_index": 0, "delta": text}
    usage = {"input_tokens": tokens, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 20,
             "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": tokens + 20}
    return [
        {"type": "response.created", "response": response},
        {"type": "response.output_item.added", "output_index": 0, "item": started},
        delta,
        {"type": "response.output_item.done", "output_index": 0, "item": item},
        {"type": "response.completed",
         "response": {**response, "status": "completed", "output": [item], "usage": usage}},
    ]


def make_handler(script, log):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def answer(self, status, data, content_type):
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_POST(self):
            raw = self.rfile.read(int(self.headers["Content-Length"]))
            body = json.loads(raw)
            wire = "anthropic" if self.path.endswith("/messages") else "responses"
            number, line, text, seen = script.next(body)
            key = self.headers.get("Authorization", "").removeprefix("Bearer ")
            record = {
                "request": number, "wire": wire, "fields": sorted(body), "tools": sorted(tool_names(body.get("tools"))),
                "cap": body.get("max_tokens") or body.get("max_output_tokens"),
                "thinking": body.get("thinking"), "effort": body.get("output_config") or body.get("reasoning"),
                "key": "fake" if key == "sk-not-a-real-key" else "other", "failed": number in script.failures,
                "seen": seen,
            }
            with log:
                log.file.write(json.dumps(record) + "\n")
                log.file.flush()
            if number in script.failures:
                return self.answer(503, b'{"error": {"message": "busy"}}', "application/json")
            shell = shell_of(body) if line else None
            events = (anthropic_events if wire == "anthropic" else responses_events)(
                number, shell, SHELLS[shell](line) if shell else None, text, len(raw) // 4)
            self.answer(200, b"".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n".encode() for e in events),
                        "text/event-stream")

        def log_message(self, *args):
            pass

    return Handler


class Log:
    def __init__(self, path):
        self.file, self.lock = open(path, "a"), threading.Lock()

    def __enter__(self):
        self.lock.acquire()

    def __exit__(self, *error):
        self.lock.release()


def main():
    parser = argparse.ArgumentParser(usage=__doc__.rsplit("usage: ", 1)[1])
    parser.add_argument("--port-file", type=Path, required=True)
    parser.add_argument("--log", type=Path, required=True)
    parser.add_argument("--fail", type=int, action="append", default=[])
    args = parser.parse_args()
    server = ThreadingHTTPServer(("127.0.0.1", 0), make_handler(Script(set(args.fail)), Log(args.log)))
    args.port_file.write_text(str(server.server_address[1]))
    server.serve_forever()


if __name__ == "__main__":
    sys.exit(main())
