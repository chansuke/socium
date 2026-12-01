"""Checks that the meter reserves, charges and stops as it says, with a
loopback provider and no key.

    nix develop -c python3 -m unittest evals/test_meter.py
"""
import contextlib
import http.client
import json
import socket
import sys
import tempfile
import threading
import unittest
import unittest.mock
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parent))
from meter import Budget, LedgerError, Meter  # noqa: E402
from request_policy import Terms  # noqa: E402

TERMS = Terms(model="flash", price={"input": 1.0, "cache_read": 0.1, "output": 10.0}, output_cap=1000,
              effort="high", model_max_output=2000)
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
# 100 new, 1,000 cached and 50 output tokens at the prices above.
CALL_USD = (100 * 1.0 + 1000 * 0.1 + 50 * 10.0) / 1_000_000
MESSAGES_PATH, RESPONSES_PATH = "/anthropic/v1/messages", "/responses"
MESSAGES_BODY = {"model": "flash", "max_tokens": 1, "stream": True, "messages": [{"role": "user", "content": "hi"}]}
RESPONSES_BODY = {"model": "flash", "stream": True, "input": "hi"}


def usage_events(**usage):
    return [{"type": "response.completed", "response": {"usage": usage}}]


class QuietServer(ThreadingHTTPServer):
    daemon_threads = True
    # So that closing it does not wait for a thread that holds a reply back.
    block_on_close = False

    def handle_error(self, request, client_address):
        # The meter hangs up on replies that this file breaks on purpose.
        pass


class Provider:
    """A loopback provider that keeps the calls it gets."""

    def __init__(self, events, status=200, cut=False, hold=None):
        self.bodies, self.headers = [], []
        provider = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self):
                provider.bodies.append(self.rfile.read(int(self.headers["Content-Length"])))
                provider.headers.append(dict(self.headers))
                if hold:
                    hold.wait(10)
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

        self.server = QuietServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        threading.Thread(target=self.server.serve_forever, args=(0.05,), daemon=True).start()


class SocketConnection(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("meter", timeout=10)
        self.path = str(path)

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.settimeout(10)
        try:
            self.sock.connect(self.path)
        except OSError:
            self.sock.close()
            raise


class MeterCase(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        self.ledger = self.tmp / "ledger.jsonl"
        self.sockets = 0

    def budget(self, limit=1.0):
        budget = Budget(self.ledger, limit)
        self.addCleanup(budget.close)
        return budget

    def meter(self, provider, limit=1.0, cap=1.0, budget=None):
        self.addCleanup(provider.server.server_close)
        self.addCleanup(provider.server.shutdown)
        self.sockets += 1
        meter = Meter(budget or self.budget(limit), provider.url, "real-key", TERMS, cap,
                      self.tmp / f"meter{self.sockets}.sock")
        self.addCleanup(meter.finish)
        return meter

    def send(self, meter, path=RESPONSES_PATH, body=RESPONSES_BODY, headers=()):
        raw = body if isinstance(body, bytes) else json.dumps(body).encode()
        connection = SocketConnection(meter.socket_path)
        connection.request("POST", path, raw, dict(headers))
        reply = connection.getresponse()
        try:
            reply.read()
        except http.client.IncompleteRead:
            pass
        connection.close()
        return reply.status


class Costs(MeterCase):
    def test_both_wires_report_the_same_tokens_and_cost(self):
        for path, body, events in ((MESSAGES_PATH, MESSAGES_BODY, ANTHROPIC),
                                   (RESPONSES_PATH, RESPONSES_BODY, RESPONSES)):
            with self.subTest(path):
                self.ledger = self.tmp / path.replace("/", "_")
                budget = self.budget()
                meter = self.meter(Provider(events), budget=budget)
                self.assertEqual(self.send(meter, path, body), 200)
                totals = meter.finish()
                self.assertEqual(totals["usage"], {
                    "input_tokens": 100, "cache_read_input_tokens": 1000, "output_tokens": 50})
                self.assertAlmostEqual(totals["cost_usd"], CALL_USD)
                self.assertAlmostEqual(budget.spent(), CALL_USD)
                self.assertEqual((totals["unreported_calls"], meter.void), (0, None))

    def test_the_provider_gets_the_checked_request_and_only_the_meters_headers(self):
        provider = Provider(RESPONSES)
        meter = self.meter(provider)
        raw = b'{ "model":"flash",  "stream":true, "input":"hi", "client_metadata":{"a":"b"} }'
        self.send(meter, body=raw, headers={"Authorization": "Bearer fake", "X-Extra": "1",
                                            "anthropic-beta": "files-api"})
        self.assertNotEqual(provider.bodies, [raw])
        self.assertEqual(json.loads(provider.bodies[0]), {
            "model": "flash", "stream": True, "input": "hi", "max_output_tokens": 1000,
            "reasoning": {"effort": "high"}})
        names = {name.lower() for name in provider.headers[0]}
        self.assertEqual(provider.headers[0]["Authorization"], "Bearer real-key")
        self.assertFalse(names & {"x-extra", "anthropic-beta"})

    def test_no_field_of_a_request_changes_what_is_reserved_for_its_output(self):
        for body in (RESPONSES_BODY, {**RESPONSES_BODY, "max_output_tokens": 1},
                     {**RESPONSES_BODY, "max_output_tokens": 10**9}):
            with self.subTest(body=body):
                self.ledger = self.tmp / f"ledger{len(json.dumps(body))}"
                provider = Provider(RESPONSES)
                self.send(self.meter(provider), body=body)
                reserved = json.loads(self.ledger.read_text().splitlines()[0])["usd"]
                # Every byte sent and 10,000 hidden tokens at $1, and the
                # model's 2,000 tokens, not the cap of 1,000, at $10, for
                # each million.
                self.assertAlmostEqual(reserved, (len(provider.bodies[0]) + 10_000 + 2_000 * 10) / 1_000_000)

    def test_a_rejected_request_is_free_and_any_other_failure_costs_its_reservation(self):
        for status, free in ((400, True), (422, True), (429, True), (402, True),
                             (302, False), (408, False), (500, False), (503, False), (504, False)):
            with self.subTest(status=status):
                self.ledger = self.tmp / f"ledger{status}"
                budget = self.budget()
                meter = self.meter(Provider([], status=status), budget=budget)
                self.send(meter)
                totals = meter.finish()
                self.assertEqual(budget.spent() == 0, free)
                self.assertEqual(totals["unreported_calls"], 0 if free else 1)

    def test_a_reply_that_breaks_off_or_reports_nonsense_costs_its_reservation(self):
        replies = [
            Provider(RESPONSES[:1], cut=True),
            Provider(usage_events(input_tokens=1, output_tokens=-5)),
            Provider(usage_events(input_tokens=1, output_tokens=True)),
            Provider(usage_events(input_tokens=10, input_tokens_details={"cached_tokens": 99}, output_tokens=1)),
            Provider(usage_events(output_tokens=1)),
            Provider([["not an event"]]),
        ]
        for number, provider in enumerate(replies):
            with self.subTest(number):
                self.ledger = self.tmp / f"ledger{number}"
                budget = self.budget()
                meter = self.meter(provider, budget=budget)
                self.send(meter)
                totals = meter.finish()
                self.assertGreater(budget.spent(), 0.02)
                self.assertEqual((totals["unreported_calls"], meter.void), (1, "outage"))

    def test_a_call_that_was_never_answered_is_charged_and_counted_as_unreported(self):
        provider = Provider([])
        budget = self.budget()
        meter = self.meter(provider, budget=budget)
        provider.server.shutdown()
        provider.server.server_close()
        self.assertEqual(self.send(meter), 502)
        totals = meter.finish()
        self.assertIsNone(totals["calls"][0]["status"])
        self.assertEqual((totals["unreported_calls"], meter.void), (1, "outage"))
        self.assertGreater(budget.spent(), 0.02)


class Stops(MeterCase):
    def test_a_call_that_could_pass_the_limit_is_never_sent_and_stops_everything(self):
        provider = Provider(RESPONSES)
        budget = self.budget(0.02)
        meter = self.meter(provider, budget=budget)
        other = self.meter(provider, budget=budget)
        self.assertEqual((self.send(meter), self.send(other)), (400, 400))
        self.assertEqual((provider.bodies, budget.spent(), budget.halted), ([], 0, "budget"))
        self.assertEqual((meter.void, other.void), ("budget", "budget"))

    def test_a_call_that_costs_more_than_its_reservation_stops_everything(self):
        provider = Provider(usage_events(input_tokens=10, output_tokens=900_000))
        budget = self.budget(100.0)
        meter = self.meter(provider, budget=budget, cap=100.0)
        self.send(meter)
        meter.finish()
        self.assertEqual((budget.halted, meter.void), ("overcharge", "overcharge"))
        self.assertAlmostEqual(budget.spent(), (10 + 9_000_000) / 1_000_000)
        other = self.meter(provider, budget=budget)
        self.assertEqual(self.send(other), 400)
        self.assertEqual(len(provider.bodies), 1)

    def test_a_finished_run_already_knows_that_its_last_call_stopped_everything(self):
        hold = threading.Event()
        provider = Provider(usage_events(input_tokens=10, output_tokens=900_000), hold=hold)
        meter = self.meter(provider, limit=100.0)
        stop = meter.stop

        def slow_stop(*args, **kwargs):
            threading.Event().wait(0.3)
            stop(*args, **kwargs)

        meter.stop = slow_stop
        calling = threading.Thread(target=self.send, args=(meter,))
        calling.start()
        while not provider.bodies:
            threading.Event().wait(0.01)
        threading.Timer(0.1, hold.set).start()
        # Returns as soon as the call has ended, which must include this.
        meter.finish()
        self.assertEqual(meter.void, "overcharge")
        calling.join(5)

    def test_a_provider_that_cannot_even_be_addressed_is_an_outage_and_not_a_hang(self):
        meter = self.meter(Provider([]))
        meter.upstream = urlsplit("http://127.0.0.1:not-a-port")
        # Reading what the meter did, not how it answers, because a handler
        # that fails answers nothing.
        with contextlib.suppress(http.client.HTTPException, OSError):
            self.send(meter)
        finishing = threading.Thread(target=meter.finish, daemon=True)
        finishing.start()
        finishing.join(5)
        self.assertFalse(finishing.is_alive(), "finish waits for a call that was never sent")
        self.assertEqual((meter.void, meter.finish()["unreported_calls"]), ("outage", 1))

    def test_a_ledger_that_cannot_be_written_stops_everything(self):
        provider = Provider(RESPONSES)
        for written in (0, 1):
            with self.subTest(written=written):
                self.ledger = self.tmp / f"ledger{written}"
                budget = self.budget()
                meter = self.meter(provider, budget=budget)
                real, full = budget.ledger, unittest.mock.Mock()
                full.write.side_effect = OSError("the disk is full")
                write = budget._write

                def fail_later(*args, left=[written]):
                    if left[0] == 0:
                        budget.ledger = full
                    left[0] -= 1
                    return write(*args)

                budget._write = fail_later
                calls = len(provider.bodies)
                self.send(meter)
                finishing = threading.Thread(target=meter.finish, daemon=True)
                finishing.start()
                finishing.join(5)
                self.assertFalse(finishing.is_alive(), "finish waits for a call that has ended")
                self.assertEqual(len(provider.bodies) - calls, written)
                self.assertEqual((budget.halted, meter.void), ("ledger", "ledger"))
                budget.ledger = real

    def test_an_overcharged_ledger_is_never_used_again(self):
        budget = self.budget()
        budget.settle(budget.reserve(0.1), 0.2)
        budget.close()
        with self.assertRaises(LedgerError):
            Budget(self.ledger, 1.0)

    def test_reaching_the_limit_stops_everything(self):
        budget = self.budget(0.5)
        budget.settle(budget.reserve(0.5), 0.5)
        self.assertEqual(budget.halted, "budget")

    def test_a_tool_that_ran_at_the_provider_stops_everything(self):
        provider = Provider(usage_events(input_tokens=10, output_tokens=1, server_tool_use={"tool_search": 1}))
        budget = self.budget()
        meter = self.meter(provider, budget=budget)
        self.send(meter)
        meter.finish()
        self.assertEqual((budget.halted, meter.void), ("server_tool", "server_tool"))

    def test_a_refused_request_is_not_sent_and_voids_the_run(self):
        provider = Provider(RESPONSES)
        meter = self.meter(provider)
        self.assertEqual(self.send(meter, body={**RESPONSES_BODY, "tools": [{"type": "web_search"}]}), 400)
        self.assertEqual((provider.bodies, meter.void), ([], "refused_request"))
        self.assertIn("web_search", meter.finish()["refusals"][0])

    def test_other_paths_and_missing_lengths_are_not_sent(self):
        provider = Provider(RESPONSES)
        meter = self.meter(provider)
        self.assertEqual(self.send(meter, path="/search"), 404)
        connection = SocketConnection(meter.socket_path)
        connection.putrequest("POST", RESPONSES_PATH)
        connection.endheaders()
        self.assertEqual(connection.getresponse().status, 411)
        connection.close()
        self.assertEqual((provider.bodies, meter.void), ([], None))

    def test_a_harness_that_is_killed_while_it_sends_a_request_does_not_void_its_run(self):
        provider = Provider(RESPONSES)
        meter = self.meter(provider)
        raw = json.dumps(RESPONSES_BODY).encode()
        connection = SocketConnection(meter.socket_path)
        connection.putrequest("POST", RESPONSES_PATH)
        connection.putheader("Content-Length", str(len(raw)))
        connection.endheaders()
        connection.send(raw[:5])
        connection.close()
        threading.Event().wait(0.2)
        meter.finish()
        self.assertEqual((provider.bodies, meter.void, meter.stopped), ([], None, None))

    def test_an_account_the_provider_refuses_stops_the_run(self):
        provider = Provider([], status=402)
        meter = self.meter(provider)
        self.assertEqual((self.send(meter), self.send(meter)), (402, 400))
        self.assertEqual((len(provider.bodies), meter.finish()["cost_usd"], meter.void), (1, 0, "account"))

    def test_a_reply_about_the_account_never_reaches_the_harness(self):
        # DeepSeek's reply to a bad key repeats the end of it.
        meter = self.meter(Provider([{"error": "Your api key: ****-key is invalid"}], status=401))
        connection = SocketConnection(meter.socket_path)
        connection.request("POST", RESPONSES_PATH, json.dumps(RESPONSES_BODY))
        reply = connection.getresponse()
        data = reply.read()
        connection.close()
        self.assertEqual(reply.status, 401)
        self.assertNotIn(b"-key", data)
        self.assertIn(b"account", data)

    def test_a_provider_outage_voids_the_run_even_when_the_harness_could_retry(self):
        for status in (408, 429, 500, 503):
            with self.subTest(status=status):
                self.ledger = self.tmp / f"ledger{status}"
                meter = self.meter(Provider([], status=status))
                self.send(meter)
                meter.finish()
                self.assertEqual((meter.void, meter.stopped), ("outage", "outage"))

    def test_a_run_stops_at_its_own_cap_which_counts_only_reported_cost(self):
        provider = Provider(RESPONSES)
        # Far below one reservation, which a cap must not depend on.
        meter = self.meter(provider, cap=CALL_USD)
        self.assertEqual((self.send(meter), self.send(meter)), (200, 400))
        meter.finish()
        self.assertEqual((len(provider.bodies), meter.stopped, meter.void), (1, "cost_cap", None))

    def test_finishing_waits_for_calls_in_flight_and_then_sends_no_more(self):
        hold = threading.Event()
        provider = Provider(RESPONSES, hold=hold)
        budget = self.budget()
        meter = self.meter(provider, budget=budget)
        calling = threading.Thread(target=self.send, args=(meter,))
        calling.start()
        while not provider.bodies:
            threading.Event().wait(0.01)
        done = []
        finishing = threading.Thread(target=lambda: done.append(meter.finish()))
        finishing.start()
        finishing.join(0.2)
        self.assertTrue(finishing.is_alive())
        hold.set()
        finishing.join(5)
        calling.join(5)
        self.assertAlmostEqual(done[0]["cost_usd"], CALL_USD)
        self.assertAlmostEqual(budget.spent(), CALL_USD)
        with self.assertRaises(OSError):
            self.send(meter)

    def test_a_client_that_hangs_up_does_not_hide_the_calls_cost(self):
        hold = threading.Event()
        provider = Provider(RESPONSES, hold=hold)
        meter = self.meter(provider)
        connection = SocketConnection(meter.socket_path)
        connection.request("POST", RESPONSES_PATH, json.dumps(RESPONSES_BODY))
        while not provider.bodies:
            threading.Event().wait(0.01)
        connection.close()
        hold.set()
        totals = meter.finish()
        self.assertAlmostEqual(totals["cost_usd"], CALL_USD)
        self.assertIsNone(meter.void)


class Ledger(MeterCase):
    def test_the_ledger_keeps_unsettled_calls_and_allows_one_evaluation(self):
        budget = Budget(self.ledger, 1.0)
        budget.settle(budget.reserve(0.5), 0.1)
        budget.reserve(0.3)
        with self.assertRaises(LedgerError):
            Budget(self.ledger, 1.0)
        budget.close()
        reopened = Budget(self.ledger, 1.0)
        self.addCleanup(reopened.close)
        self.assertAlmostEqual(reopened.spent(), 0.4)
        self.assertIsNone(reopened.reserve(0.7))

    def test_a_ledger_that_cannot_be_trusted_is_refused(self):
        for lines in ('{"id": 1, "kind": "reserved", "usd": -5}', '{"id": 1, "kind": "reserved", "usd": NaN}',
                      '{"id": 1, "kind": "reserved", "usd": 1}\n{"id": 1, "kind"', '{"id": 1, "kind": "settled", "usd": 1}',
                      '{"id": 1, "kind": "reserved", "usd": 1}\n{"id": 1, "kind": "reserved", "usd": 0}'):
            with self.subTest(lines=lines):
                self.ledger.write_text(lines + "\n")
                with self.assertRaises(LedgerError):
                    Budget(self.ledger, 10.0)


if __name__ == "__main__":
    unittest.main()
