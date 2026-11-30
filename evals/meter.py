"""A loopback relay that meters every model call of an evaluation.

Harnesses report their own token use differently, or not at all, so all of
them call the model through this relay. It alone holds the provider's key,
counts each call's tokens from the provider's reply, and prices every
harness the same way.

`Budget` keeps the money spent within one limit across runs of the
evaluation. Before a call is sent, the most it can cost is reserved, and a
call that could pass the limit is refused. Reservations are written to a
ledger first and settled with the real cost after. One that was never
settled, because the relay died or the reply broke off, counts in full.
"""
import fcntl
import http.client
import json
import os
import socket
import socketserver
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit

UPSTREAM_TIMEOUT = 300
# The wires a harness may use; anything else, such as a search or file API,
# would cost money that is not metered.
ROUTES = {
    "/anthropic/v1/messages": "anthropic",
    "/responses": "responses",
    "/v1/responses": "responses",
}
# The account cannot make calls: a bad key, no balance, or no access. This
# says nothing about a harness, so the whole evaluation stops.
ACCOUNT_ERRORS = (401, 402, 403)
FORWARDED_HEADERS = ("content-type", "anthropic-version", "anthropic-beta")


def cost_of(usage, price):
    """Dollars for one call; `price` is in dollars per million tokens."""
    return (usage["input_tokens"] * price["input"]
            + usage["cache_read_input_tokens"] * price["cache_read"]
            + usage["output_tokens"] * price["output"]) / 1_000_000


class Budget:
    def __init__(self, ledger, limit_usd):
        self.limit = limit_usd
        self.lock = threading.Lock()
        self.charges = {}
        self.ledger = open(ledger, "a+")
        # Two evaluations that share a ledger could each spend what is left.
        fcntl.flock(self.ledger, fcntl.LOCK_EX | fcntl.LOCK_NB)
        self.ledger.seek(0)
        for line in self.ledger:
            record = json.loads(line)
            self.charges[record["id"]] = record["usd"]
        self.next_id = max(self.charges, default=0) + 1

    def spent(self):
        with self.lock:
            return sum(self.charges.values())

    def _write(self, charge_id, kind, usd):
        self.charges[charge_id] = usd
        self.ledger.write(json.dumps({"id": charge_id, "kind": kind, "usd": usd}) + "\n")
        self.ledger.flush()
        os.fsync(self.ledger.fileno())

    def reserve(self, usd):
        """An id to settle, or None when the call could pass the limit."""
        with self.lock:
            if sum(self.charges.values()) + usd > self.limit:
                return None
            charge_id, self.next_id = self.next_id, self.next_id + 1
            self._write(charge_id, "reserved", usd)
            return charge_id

    def settle(self, charge_id, usd):
        with self.lock:
            self._write(charge_id, "settled", usd)

    def close(self):
        self.ledger.close()


class UsageReader:
    """Reads a call's usage out of its reply as the bytes pass by."""

    def __init__(self, wire, streamed):
        self.wire, self.streamed = wire, streamed
        self.buffer = b""
        self.found = {}
        # Whether the reply's last usage report arrived.
        self.complete = False

    def feed(self, data):
        self.buffer += data
        if not self.streamed:
            return
        *lines, self.buffer = self.buffer.split(b"\n")
        for line in lines:
            if line.startswith(b"data:"):
                try:
                    self._event(json.loads(line[5:]))
                except json.JSONDecodeError:
                    pass

    def _event(self, event):
        kind = event.get("type")
        if kind == "message_start":
            self.found.update(event["message"].get("usage") or {})
        elif kind == "message_delta" and event.get("usage"):
            self.found.update(event["usage"])
            self.complete = True
        elif kind in ("response.completed", "response.incomplete", "response.failed"):
            usage = event["response"].get("usage")
            if usage:
                self.found.update(usage)
                self.complete = True

    def usage(self):
        """Tokens with cache reads apart from other input, or None when the
        reply did not report them."""
        if not self.streamed:
            try:
                self.found = json.loads(self.buffer).get("usage") or {}
                self.complete = bool(self.found)
            except json.JSONDecodeError:
                return None
        if not self.complete:
            return None
        sent, output = self.found.get("input_tokens", 0), self.found.get("output_tokens", 0)
        if self.wire == "anthropic":
            # DeepSeek's input_tokens leaves out cache reads on this wire.
            cached = self.found.get("cache_read_input_tokens") or 0
            sent += self.found.get("cache_creation_input_tokens") or 0
        else:
            # On the Responses wire input_tokens includes them.
            cached = (self.found.get("input_tokens_details") or {}).get("cached_tokens") or 0
            sent -= cached
        return {"input_tokens": sent, "cache_read_input_tokens": cached, "output_tokens": output}


class Meter:
    """One run's relay, on a loopback port and, for a container without a
    network, on a Unix socket as well."""

    def __init__(self, budget, upstream, key, model, price, max_output_tokens, run_cap_usd, unix_socket=None):
        self.budget, self.upstream, self.key = budget, urlsplit(upstream), key
        self.model, self.price = model, price
        self.max_output_tokens, self.run_cap = max_output_tokens, run_cap_usd
        self.lock = threading.Lock()
        self.calls = []
        self.spent = 0.0
        self.stopped = None
        handler = make_handler(self)
        self.servers = [TcpServer(("127.0.0.1", 0), handler)]
        self.port = self.servers[0].server_address[1]
        if unix_socket:
            self.servers.append(UnixServer(str(unix_socket), handler))
        for server in self.servers:
            threading.Thread(target=server.serve_forever, daemon=True).start()

    def close(self):
        for server in self.servers:
            server.shutdown()
            server.server_close()

    def stop(self, reason):
        with self.lock:
            self.stopped = self.stopped or reason

    def record(self, call):
        with self.lock:
            self.calls.append(call)
            self.spent += call["usd"]

    def totals(self):
        with self.lock:
            calls = list(self.calls)
        keys = ("input_tokens", "cache_read_input_tokens", "output_tokens")
        return {
            "usage": {k: sum((c["usage"] or {}).get(k, 0) for c in calls) for k in keys},
            "cost_usd": sum(c["usd"] for c in calls),
            "unreported_calls": sum(c["usage"] is None and c["status"] == 200 for c in calls),
            "calls": calls,
        }


class TcpServer(ThreadingHTTPServer):
    daemon_threads = True


class UnixServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True


def make_handler(meter):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def address_string(self):
            # A Unix socket has no client address to format.
            return "local"

        def refuse(self, status, message):
            data = json.dumps({"type": "error", "error": {
                "type": "invalid_request_error", "message": message}}).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            self.refuse(404, "only model calls are relayed")

        def do_POST(self):
            raw = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            path = urlsplit(self.path).path
            wire = ROUTES.get(path)
            if wire is None:
                return self.refuse(404, "only model calls are relayed")
            try:
                body = json.loads(raw)
            except ValueError:
                return self.refuse(400, "the request is not JSON")
            if body.get("model") != meter.model:
                return self.refuse(400, f"only {meter.model} may be called")
            asked = body.get("max_tokens") or body.get("max_output_tokens")
            output = min(asked or meter.max_output_tokens, meter.max_output_tokens)
            # A token is at least one byte, so this cannot be too low.
            worst = cost_of({"input_tokens": len(raw), "cache_read_input_tokens": 0,
                             "output_tokens": output}, meter.price)
            if meter.stopped:
                return self.refuse(400, f"the run was stopped: {meter.stopped}")
            if meter.spent >= meter.run_cap:
                meter.stop("cost_cap")
                return self.refuse(400, "the run reached its cost cap")
            charge = meter.budget.reserve(worst)
            if charge is None:
                meter.stop("budget")
                return self.refuse(400, "the evaluation's budget is spent")
            self.relay(path, wire, raw, body, charge, worst)

        def relay(self, path, wire, raw, body, charge, worst):
            started = time.monotonic()
            call = {
                "wire": wire, "bytes": len(raw), "status": None, "usage": None, "usd": worst,
                "tools": len(body.get("tools") or []),
                # What each harness asks for, to show they ask for the same.
                "effort": (body.get("output_config") or body.get("reasoning") or {}).get("effort"),
                "thinking": (body.get("thinking") or {}).get("type"),
            }
            kind = http.client.HTTPSConnection if meter.upstream.scheme == "https" else http.client.HTTPConnection
            connection = kind(meter.upstream.netloc, timeout=UPSTREAM_TIMEOUT)
            headers = {name: self.headers[name] for name in FORWARDED_HEADERS if self.headers[name]}
            headers.update({"Authorization": f"Bearer {meter.key}", "x-api-key": meter.key,
                            "User-Agent": "harness-eval", "Accept-Encoding": "identity"})
            answered = False
            try:
                connection.request("POST", path, raw, headers)
                reply = connection.getresponse()
                call["status"] = reply.status
                content_type = reply.getheader("Content-Type", "application/json")
                reader = UsageReader(wire, content_type.startswith("text/event-stream"))
                self.send_response(reply.status)
                self.send_header("Content-Type", content_type)
                if reply.getheader("Retry-After"):
                    self.send_header("Retry-After", reply.getheader("Retry-After"))
                self.send_header("Transfer-Encoding", "chunked")
                self.end_headers()
                answered = True
                listening = True
                while data := reply.read1(65536):
                    reader.feed(data)
                    if listening:
                        try:
                            self.wfile.write(f"{len(data):x}\r\n".encode() + data + b"\r\n")
                            self.wfile.flush()
                        except OSError:
                            # The harness hung up. The call is still charged,
                            # so the rest is read for its usage.
                            listening = False
                            self.close_connection = True
                if reply.status in ACCOUNT_ERRORS:
                    meter.stop("account")
                if reply.status >= 400:
                    call["usd"] = 0.0
                else:
                    call["usage"] = reader.usage()
                    if call["usage"]:
                        call["usd"] = cost_of(call["usage"], meter.price)
                if listening:
                    self.wfile.write(b"0\r\n\r\n")
            except (OSError, http.client.HTTPException) as error:
                # Sent, so possibly charged: the reservation stands.
                call["error"] = type(error).__name__
                self.close_connection = True
                if not answered:
                    try:
                        self.refuse(502, "the provider could not be reached")
                    except OSError:
                        pass
            finally:
                connection.close()
                call["seconds"] = round(time.monotonic() - started, 2)
                meter.budget.settle(charge, call["usd"])
                meter.record(call)

        def log_message(self, *args):
            pass

    return Handler


def forward(unix_socket, port):
    """Relays a container's loopback port to the meter's Unix socket, so the
    container needs no network of its own."""
    listener = socket.create_server(("127.0.0.1", port))

    def copy(source, sink):
        try:
            while data := source.recv(65536):
                sink.sendall(data)
        except OSError:
            pass
        for end in (source, sink):
            try:
                end.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    def serve():
        while True:
            client, _ = listener.accept()
            meter = socket.socket(socket.AF_UNIX)
            meter.connect(unix_socket)
            for pair in ((client, meter), (meter, client)):
                threading.Thread(target=copy, args=pair, daemon=True).start()

    threading.Thread(target=serve, daemon=True).start()


if __name__ == "__main__":
    # In a container: meter.py SOCKET PORT COMMAND..., which runs the command
    # with the port relayed.
    import subprocess
    import sys

    forward(sys.argv[1], int(sys.argv[2]))
    sys.exit(subprocess.run(sys.argv[3:], stdin=subprocess.DEVNULL).returncode)
