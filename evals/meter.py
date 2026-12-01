"""A relay that meters every model call of an evaluation.

Harnesses report their own token use differently, or not at all, so all of
them call the model through this relay. It alone holds the provider's key,
counts each call's tokens from the provider's reply, and prices every
harness the same way. It listens on a Unix socket, which only the container
of its run can reach.

`Budget` keeps the money spent within one limit across runs of the
evaluation. Before a call is sent, the most it can cost is reserved, and a
call that could pass the limit is not sent. Reservations are written to a
ledger first and settled with the real cost after. One that was never
settled counts in full.

Nothing in a request can lower its reservation, which is for every byte sent
(request_policy.py lets the provider add no other input, and a token is at
least one byte), HIDDEN_INPUT_TOKENS more, and the most the model can write.
This rests on assumptions about the provider that no test here can check:
that it adds no more than HIDDEN_INPUT_TOKENS of its own, that the model
never writes more than its documented maximum, that the prices are right,
that the usage it reports is what it bills, and that it does not bill a
request it answers with one of FREE_STATUSES. A call that costs more than
its reservation shows that one of them is wrong, and stops everything.
"""
import fcntl
import http.client
import json
import math
import os
import socketserver
import threading
import time
from http.server import BaseHTTPRequestHandler
from urllib.parse import urlsplit

from request_policy import Refused, prepare

# How long to wait for the next byte of a reply, and for a whole reply.
READ_TIMEOUT = 300
CALL_TIMEOUT = 1800
MAX_REQUEST_BYTES = 32 * 1024 * 1024
# Input the provider adds itself, such as instructions for using tools.
HIDDEN_INPUT_TOKENS = 10_000
# The wires a harness may use. Anything else, such as a search or file API,
# would cost money that is not metered.
ROUTES = {
    "/anthropic/v1/messages": "anthropic",
    "/responses": "responses",
    "/v1/responses": "responses",
}
# The account cannot make calls: a bad key, no balance, or no access.
ACCOUNT_ERRORS = (401, 402, 403)
# The provider turns these requests away before the model runs.
FREE_STATUSES = (400, 401, 402, 403, 404, 413, 422, 429)
# Replies that say nothing about the harness: the provider could not serve it.
OUTAGE_STATUSES = (408, 429)


class LedgerError(Exception):
    """A ledger that does not show what was spent."""


def cost_of(usage, price):
    """Dollars for one call; `price` is in dollars per million tokens."""
    return (usage["input_tokens"] * price["input"]
            + usage["cache_read_input_tokens"] * price["cache_read"]
            + usage["output_tokens"] * price["output"]) / 1_000_000


def worst_cost(sent_bytes, terms):
    return cost_of({"input_tokens": sent_bytes + HIDDEN_INPUT_TOKENS, "cache_read_input_tokens": 0,
                    "output_tokens": terms.model_max_output}, terms.price)


def is_amount(value):
    return type(value) in (int, float) and math.isfinite(value) and value >= 0


class Budget:
    def __init__(self, ledger, limit_usd):
        self.limit = limit_usd
        self.lock = threading.Lock()
        self.reserved, self.settled = {}, {}
        # Why no call may be sent any more, for every run.
        self.halted = None
        self.ledger = open(ledger, "a+")
        try:
            # Two evaluations that share a ledger could each spend what is left.
            fcntl.flock(self.ledger, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self._load()
        except BlockingIOError:
            self.ledger.close()
            raise LedgerError("another evaluation is using the ledger") from None
        except LedgerError:
            self.ledger.close()
            raise

    def _load(self):
        self.ledger.seek(0)
        for number, line in enumerate(self.ledger, 1):
            try:
                record = json.loads(line)
                charge_id, kind, usd = record["id"], record["kind"], record["usd"]
            except (ValueError, KeyError, TypeError):
                raise LedgerError(f"line {number} of the ledger cannot be read") from None
            new = kind == "reserved" and charge_id not in self.reserved
            done = kind == "settled" and charge_id in self.reserved and charge_id not in self.settled
            if type(charge_id) is not int or not is_amount(usd) or not line.endswith("\n") or not (new or done):
                raise LedgerError(f"line {number} of the ledger makes no sense")
            if done and usd > self.reserved[charge_id]:
                raise LedgerError(f"charge {charge_id} cost more than was reserved for it, so the limit "
                                  "cannot be trusted until that is explained")
            (self.reserved if new else self.settled)[charge_id] = usd
        self.next_id = max(self.reserved, default=0) + 1

    def _total(self):
        return math.fsum(self.settled.get(charge_id, usd) for charge_id, usd in self.reserved.items())

    def spent(self):
        with self.lock:
            return self._total()

    def halt(self, reason):
        with self.lock:
            self.halted = self.halted or reason

    def _write(self, charge_id, kind, usd):
        """Whether the ledger now holds this. If not, nothing more is sent."""
        try:
            self.ledger.write(json.dumps({"id": charge_id, "kind": kind, "usd": usd}) + "\n")
            self.ledger.flush()
            os.fsync(self.ledger.fileno())
        except (OSError, ValueError):
            self.halted = self.halted or "ledger"
            return False
        return True

    def reserve(self, usd):
        """An id to settle, or None when no call like this may be sent."""
        with self.lock:
            if self.halted:
                return None
            if self._total() + usd > self.limit:
                self.halted = "budget"
                return None
            charge_id, self.next_id = self.next_id, self.next_id + 1
            self.reserved[charge_id] = usd
            return charge_id if self._write(charge_id, "reserved", usd) else None

    def settle(self, charge_id, usd):
        with self.lock:
            self.settled[charge_id] = usd
            if usd > self.reserved[charge_id]:
                self.halted = "overcharge"
            elif self._total() >= self.limit:
                self.halted = self.halted or "budget"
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
                except (ValueError, KeyError, TypeError, AttributeError):
                    pass

    def _event(self, event):
        kind = event.get("type")
        if kind == "message_start":
            self.found.update(event["message"].get("usage") or {})
        elif kind == "message_delta" and event.get("usage"):
            self.found.update(event["usage"])
            self.complete = True
        elif kind in ("response.completed", "response.incomplete", "response.failed"):
            if usage := event["response"].get("usage"):
                self.found.update(usage)
                self.complete = True

    def usage(self):
        """Tokens with cache reads apart from other input, or None when the
        reply did not report them in full."""
        if not self.streamed:
            try:
                self.found = json.loads(self.buffer).get("usage") or {}
                self.complete = bool(self.found)
            except (ValueError, AttributeError):
                return None
        if not self.complete:
            return None
        counted = lambda value: type(value) is int and value >= 0
        sent, output = self.found.get("input_tokens"), self.found.get("output_tokens")
        if self.wire == "anthropic":
            # The provider's input_tokens leaves out cache reads on this wire.
            cached = self.found.get("cache_read_input_tokens") or 0
            written = self.found.get("cache_creation_input_tokens") or 0
            if not counted(sent) or not counted(written):
                return None
            sent += written
        else:
            # On the Responses wire input_tokens includes them.
            details = self.found.get("input_tokens_details") or {}
            cached = details.get("cached_tokens") or 0 if isinstance(details, dict) else None
            if not counted(sent) or not counted(cached) or cached > sent:
                return None
            sent -= cached
        if not counted(output) or not counted(cached):
            return None
        return {"input_tokens": sent, "cache_read_input_tokens": cached, "output_tokens": output}

    def server_tools_ran(self):
        used = self.found.get("server_tool_use")
        return any(used.values()) if isinstance(used, dict) else bool(used)


class Meter:
    """One run's relay. `stopped` says why it sends no more calls, and `void`
    why the run says nothing about its harness."""

    def __init__(self, budget, upstream, key, terms, run_cap_usd, socket_path):
        self.budget, self.upstream, self.key = budget, urlsplit(upstream), key
        self.terms, self.run_cap, self.socket_path = terms, run_cap_usd, socket_path
        self.changed = threading.Condition()
        self.calls, self.refusals = [], []
        self.in_flight = 0
        self.closed = False
        self.stopped = None
        self.void = None
        self.server = SocketServer(str(socket_path), make_handler(self))
        os.chmod(socket_path, 0o600)
        threading.Thread(target=self.server.serve_forever, args=(0.05,), daemon=True).start()

    def stop(self, reason, void=False):
        with self.changed:
            self.stopped = self.stopped or reason
            if void:
                self.void = self.void or reason

    def refuse_request(self, why):
        with self.changed:
            self.refusals.append(why)
        self.stop("refused_request", void=True)

    def start_call(self, worst):
        """A charge to settle, or why the call may not be sent."""
        with self.changed:
            # Reported costs only. They do not depend on what was reserved.
            spent = math.fsum(call["usd"] for call in self.calls if call["usage"])
            if not self.stopped and not self.closed and spent >= self.run_cap:
                self.stopped = "cost_cap"
            if self.stopped or self.closed:
                return None, f"the run was stopped: {self.stopped or 'it ended'}"
            charge = self.budget.reserve(worst)
            if charge is None:
                self.stopped = self.void = self.budget.halted
                return None, f"the evaluation was stopped: {self.budget.halted}"
            self.in_flight += 1
            return charge, None

    def end_call(self, charge, call):
        with self.changed:
            self.budget.settle(charge, call["usd"])
            self.calls.append(call)
            if self.budget.halted:
                # By this call, or by another run's. Before the call counts
                # as ended, so that finish() returns only after this.
                self.stop(self.budget.halted, void=True)
            self.in_flight -= 1
            self.changed.notify_all()

    def finish(self):
        """Takes no more calls, waits for those in flight, and returns what
        the run's calls used and cost."""
        with self.changed:
            first = not self.closed
            self.closed = True
            self.changed.wait_for(lambda: self.in_flight == 0)
            calls, refusals = list(self.calls), list(self.refusals)
        if first:
            self.server.shutdown()
            self.server.server_close()
            os.unlink(self.socket_path)
        keys = ("input_tokens", "cache_read_input_tokens", "output_tokens")
        return {
            "usage": {k: sum((c["usage"] or {}).get(k, 0) for c in calls) for k in keys},
            "cost_usd": math.fsum(c["usd"] for c in calls),
            # Charged their reservation, because the provider did not say
            # what they used.
            "unreported_calls": sum(c["usage"] is None and c["usd"] > 0 for c in calls),
            "refusals": refusals,
            "calls": calls,
        }


class SocketServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True
    request_queue_size = 64

    def handle_error(self, request, client_address):
        # A harness may hang up at any time; its call is charged all the same.
        pass


def make_handler(meter):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def address_string(self):
            # A Unix socket has no client address to format.
            return "local"

        def refuse(self, status, message):
            data = json.dumps({"type": "error", "error": {
                "type": "invalid_request_error", "message": message}}).encode()
            # A body that was not read would be taken for the next request.
            self.close_connection = True
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(data)

        def do_GET(self):
            self.refuse(404, "only model calls are relayed")

        def do_POST(self):
            length = self.headers.get("Content-Length", "")
            if not (length.isascii() and length.isdigit()) or self.headers.get("Transfer-Encoding"):
                return self.refuse(411, "a length is required")
            if int(length) > MAX_REQUEST_BYTES:
                meter.refuse_request("the request is too large")
                return self.refuse(413, "the request is too large")
            raw = self.rfile.read(int(length))
            if len(raw) < int(length):
                # The harness ended while it was sending.
                self.close_connection = True
                return None
            path = urlsplit(self.path).path
            wire = ROUTES.get(path)
            if wire is None:
                return self.refuse(404, "only model calls are relayed")
            try:
                request = prepare(wire, raw, meter.terms)
            except Refused as why:
                meter.refuse_request(str(why))
                return self.refuse(400, f"not allowed in this evaluation: {why}")
            worst = worst_cost(len(request.body), meter.terms)
            charge, why = meter.start_call(worst)
            if charge is None:
                return self.refuse(400, why)
            self.relay(path, wire, request, charge, worst)

        def relay(self, path, wire, request, charge, worst):
            started = time.monotonic()
            call = {
                "wire": wire, "bytes": len(request.body), "status": None, "usage": None, "usd": worst,
                "tools": request.tools, "asked": request.asked, "sent": request.sent,
            }
            kind = http.client.HTTPSConnection if meter.upstream.scheme == "https" else http.client.HTTPConnection
            connection = None
            headers = {"Content-Type": "application/json", "anthropic-version": "2023-06-01",
                       "Authorization": f"Bearer {meter.key}", "x-api-key": meter.key,
                       "User-Agent": "harness-eval", "Accept-Encoding": "identity"}
            answered = False
            # Until the reply shows otherwise.
            outage = True
            try:
                connection = kind(meter.upstream.netloc, timeout=READ_TIMEOUT)
                connection.request("POST", path, request.body, headers)
                reply = connection.getresponse()
                call["status"] = reply.status
                if reply.status in ACCOUNT_ERRORS:
                    # Its text can hold a part of the key, so it is not passed on.
                    call["usd"], outage, answered = 0.0, False, True
                    meter.stop("account", void=True)
                    return self.refuse(reply.status, "the provider refused the account")
                content_type = reply.getheader("Content-Type", "application/json")
                reader = UsageReader(wire, content_type.startswith("text/event-stream"))
                self.send_response(reply.status)
                self.send_header("Content-Type", content_type)
                if reply.getheader("Retry-After"):
                    self.send_header("Retry-After", reply.getheader("Retry-After"))
                self.send_header("Transfer-Encoding", "chunked")
                answered = listening = True
                try:
                    self.end_headers()
                except OSError:
                    listening = False
                while data := reply.read1(65536):
                    reader.feed(data)
                    if time.monotonic() - started > CALL_TIMEOUT:
                        raise TimeoutError("the reply took too long")
                    if listening:
                        try:
                            self.wfile.write(f"{len(data):x}\r\n".encode() + data + b"\r\n")
                            self.wfile.flush()
                        except OSError:
                            # The harness hung up. The call is still charged,
                            # so the rest is read for its usage.
                            listening = False
                            self.close_connection = True
                if 200 <= reply.status < 300:
                    call["usage"] = reader.usage()
                    if call["usage"]:
                        call["usd"] = cost_of(call["usage"], meter.terms.price)
                    if reader.server_tools_ran():
                        meter.budget.halt("server_tool")
                    outage = call["usage"] is None
                elif reply.status in FREE_STATUSES:
                    call["usd"] = 0.0
                    outage = reply.status in OUTAGE_STATUSES
            except (OSError, http.client.HTTPException) as error:
                call["error"] = type(error).__name__
                self.close_connection = True
            finally:
                if connection:
                    connection.close()
                call["seconds"] = round(time.monotonic() - started, 2)
                if outage:
                    meter.stop("outage", void=True)
                meter.end_call(charge, call)
            try:
                if not answered:
                    self.refuse(502, "the provider could not be reached")
                elif "error" not in call:
                    self.wfile.write(b"0\r\n\r\n")
            except OSError:
                self.close_connection = True

        def log_message(self, *args):
            pass

    return Handler
