"""Checks that the meter keeps the money spent within its limit and counts
each wire's tokens correctly, with a loopback provider and no key.

    nix develop -c python3 -m unittest evals/test_meter.py
"""
import http.client
import json
import socket
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from meter import Budget, Meter  # noqa: E402

PRICE = {"input": 1.0, "cache_read": 0.1, "output": 10.0}
ANTHROPIC = [
    {"type": "message_start", "message": {"usage": {
        "input_tokens": 100, "cache_read_input_tokens": 1000, "output_tokens": 1}}},
    {"type": "message_delta", "usage": {"output_tokens": 50}},
    {"type": "message_stop"},
]
RESPONSES = [
    {"type": "response.created", "response": {}},
    {"type": "response.completed", "response": {"usage": {
        "input_tokens": 1100, "input_tokens_details": {"cached_tokens": 1000}, "output_tokens": 50}}},
]
# 100 new, 1,000 cached and 50 output tokens at PRICE.
CALL_USD = (100 * 1.0 + 1000 * 0.1 + 50 * 10.0) / 1_000_000


class Provider:
    """A loopback provider that counts the calls it gets."""

    def __init__(self, events, status=200, cut=False):
        self.calls, self.keys = 0, []
        provider = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self):
                self.rfile.read(int(self.headers["Content-Length"]))
                provider.calls += 1
                provider.keys.append(self.headers["Authorization"])
                data = b"".join(b"data: " + json.dumps(e).encode() + b"\n\n" for e in events)
                self.send_response(status)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Transfer-Encoding", "chunked")
                self.end_headers()
                self.wfile.write(f"{len(data):x}\r\n".encode() + data + b"\r\n")
                if cut:
                    self.close_connection = True
                    self.wfile.flush()
                    self.connection.shutdown(socket.SHUT_RDWR)
                else:
                    self.wfile.write(b"0\r\n\r\n")

            def log_message(self, *args):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()


class MeterTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.ledger = Path(tmp.name) / "ledger.jsonl"

    def meter(self, provider, limit=1.0, cap=1.0):
        self.addCleanup(provider.server.server_close)
        self.addCleanup(provider.server.shutdown)
        budget = Budget(self.ledger, limit)
        self.addCleanup(budget.close)
        meter = Meter(budget, provider.url, "real-key", "flash", PRICE, 1000, cap)
        self.addCleanup(meter.close)
        return meter, budget

    def call(self, meter, path="/anthropic/v1/messages", model="flash"):
        connection = http.client.HTTPConnection("127.0.0.1", meter.port, timeout=10)
        connection.request("POST", path, json.dumps({"model": model, "max_tokens": 1000}),
                           {"Authorization": "Bearer fake"})
        reply = connection.getresponse()
        try:
            reply.read()
        except http.client.IncompleteRead:
            pass
        connection.close()
        # The charge is settled just after the reply's last byte.
        for _ in range(200):
            if reply.status >= 400 or meter.totals()["calls"]:
                break
            threading.Event().wait(0.01)
        return reply.status

    def test_both_wires_report_the_same_tokens_and_cost(self):
        for path, events in (("/anthropic/v1/messages", ANTHROPIC), ("/responses", RESPONSES)):
            with self.subTest(path):
                self.ledger = self.ledger.with_name(path.replace("/", "_"))
                provider = Provider(events)
                meter, budget = self.meter(provider)
                self.assertEqual(self.call(meter, path), 200)
                totals = meter.totals()
                self.assertEqual(totals["usage"], {
                    "input_tokens": 100, "cache_read_input_tokens": 1000, "output_tokens": 50})
                self.assertAlmostEqual(totals["cost_usd"], CALL_USD)
                self.assertAlmostEqual(budget.spent(), CALL_USD)
                self.assertEqual(provider.keys, ["Bearer real-key"])

    def test_a_call_that_could_pass_the_limit_is_never_sent(self):
        provider = Provider(ANTHROPIC)
        # The most one call can cost is a little over 1,000 output tokens, $0.01.
        meter, budget = self.meter(provider, limit=0.009)
        self.assertEqual(self.call(meter), 400)
        self.assertEqual((provider.calls, meter.stopped, budget.spent()), (0, "budget", 0))

    def test_a_reply_that_breaks_off_is_charged_the_most_it_could_cost(self):
        meter, budget = self.meter(Provider(ANTHROPIC[:1], cut=True))
        self.call(meter)
        self.assertGreater(budget.spent(), 0.01)
        self.assertEqual(meter.totals()["unreported_calls"], 1)

    def test_refused_calls_cost_nothing_and_other_models_and_paths_are_not_sent(self):
        provider = Provider([], status=429)
        meter, budget = self.meter(provider)
        self.assertEqual(self.call(meter), 429)
        self.assertEqual(self.call(meter, model="pro"), 400)
        self.assertEqual(self.call(meter, path="/search"), 404)
        self.assertEqual((provider.calls, budget.spent()), (1, 0))

    def test_an_account_the_provider_refuses_stops_the_run(self):
        provider = Provider([], status=402)
        meter, budget = self.meter(provider)
        self.assertEqual(self.call(meter), 402)
        self.assertEqual(self.call(meter), 400)
        self.assertEqual((provider.calls, meter.stopped, budget.spent()), (1, "account", 0))

    def test_a_run_stops_at_its_own_cap(self):
        provider = Provider(ANTHROPIC)
        meter, _ = self.meter(provider, cap=CALL_USD)
        self.assertEqual(self.call(meter), 200)
        self.assertEqual(self.call(meter), 400)
        self.assertEqual((provider.calls, meter.stopped), (1, "cost_cap"))

    def test_the_ledger_keeps_unsettled_calls_and_allows_one_evaluation(self):
        budget = Budget(self.ledger, 1.0)
        budget.settle(budget.reserve(0.5), 0.1)
        budget.reserve(0.3)
        with self.assertRaises(BlockingIOError):
            Budget(self.ledger, 1.0)
        budget.close()
        reopened = Budget(self.ledger, 1.0)
        self.addCleanup(reopened.close)
        self.assertAlmostEqual(reopened.spent(), 0.4)
        self.assertIsNone(reopened.reserve(0.7))


if __name__ == "__main__":
    unittest.main()
