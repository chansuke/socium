"""Checks what a harness may send to the model, and the form it is sent in."""
import json
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from request_policy import Refused, Terms, prepare  # noqa: E402

TERMS = Terms(model="flash", price={"input": 1.0, "cache_read": 0.1, "output": 10.0}, output_cap=1000,
              effort="high", model_max_output=2000)
MESSAGES = {"model": "flash", "stream": True, "max_tokens": 5,
            "messages": [{"role": "user", "content": "hello"}]}
RESPONSES = {"model": "flash", "stream": True, "input": [
    {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]}]}


def sent(wire, body):
    raw = body if isinstance(body, bytes) else json.dumps(body).encode()
    return json.loads(prepare(wire, raw, TERMS).body)


class RequestPolicy(unittest.TestCase):
    def refused(self, wire, body):
        with self.assertRaises(Refused, msg=str(body)[:300]):
            sent(wire, body)

    def test_both_wires_get_the_same_output_cap_and_explicit_effort(self):
        for asked in (None, 5, 999_999):
            with self.subTest(asked=asked):
                limits = {} if asked is None else {"max_tokens": asked}
                body = sent("anthropic", {**{k: v for k, v in MESSAGES.items() if k != "max_tokens"}, **limits,
                                          "thinking": {"type": "disabled"}, "temperature": 0.2})
                self.assertEqual((body["max_tokens"], body["thinking"], body["output_config"]),
                                 (1000, {"type": "enabled"}, {"effort": "high"}))
                self.assertNotIn("temperature", body)
                limits = {} if asked is None else {"max_output_tokens": asked}
                body = sent("responses", {**RESPONSES, **limits, "reasoning": {"effort": "none", "summary": "auto"}})
                self.assertEqual((body["max_output_tokens"], body["reasoning"]), (1000, {"effort": "high"}))
                self.assertNotIn("max_tokens", body)

    def test_what_each_harness_asked_for_is_kept_for_the_record(self):
        prepared = prepare("anthropic", json.dumps({**MESSAGES, "output_config": {"effort": "low"}}).encode(), TERMS)
        self.assertEqual(prepared.asked, {"output_cap": 5, "effort": "low", "thinking": None})
        self.assertEqual(prepared.sent, {"output_cap": 1000, "effort": "high", "thinking": "enabled"})
        prepared = prepare("responses", json.dumps({**RESPONSES, "reasoning": {"effort": "low"}}).encode(), TERMS)
        self.assertEqual(prepared.asked, {"output_cap": None, "effort": "low", "thinking": None})
        self.assertEqual(prepared.sent, {"output_cap": 1000, "effort": "high", "thinking": "enabled"})

    def test_the_other_wires_output_field_is_refused(self):
        self.refused("responses", {**RESPONSES, "max_tokens": 1})
        self.refused("anthropic", {**MESSAGES, "max_output_tokens": 1})

    def test_an_output_cap_that_is_not_a_positive_whole_number_is_refused(self):
        for value in (0, -1, 1.5, "5", True, [5], float("1e400")):
            with self.subTest(value=value):
                self.refused("anthropic", json.dumps({**MESSAGES, "max_tokens": value}).encode())
                self.refused("responses", json.dumps({**RESPONSES, "max_output_tokens": value}).encode())

    def test_repeated_keys_at_any_depth_are_refused(self):
        self.refused("responses", b'{"model":"flash","input":"x","model":"flash"}')
        self.refused("responses", b'{"model":"flash","input":[{"type":"message","role":"user",'
                                  b'"content":[{"type":"input_text","text":"a","text":"b"}]}]}')

    def test_json_that_is_broken_or_too_deep_is_refused(self):
        for raw in (b"", b"[]", b"{", b'{"model":NaN}', b"\xff", b"[" * 100_000):
            with self.subTest(raw=raw[:20]):
                self.refused("responses", raw)

    def test_only_the_measured_model_may_be_called(self):
        self.refused("anthropic", {**MESSAGES, "model": "pro"})
        self.refused("responses", {k: v for k, v in RESPONSES.items() if k != "model"})

    def test_input_that_is_billed_beyond_the_requests_bytes_is_refused(self):
        for extra in ({"previous_response_id": "resp_1"}, {"conversation": "conv_1"}, {"service_tier": "priority"},
                      {"background": True}, {"store": True}, {"prompt": {"id": "p"}}, {"unknown": 1},
                      {"include": ["web_search_call.results"]}, {"tool_choice": {"type": "web_search"}},
                      {"text": {"format": {"type": "json_object"}}}):
            with self.subTest(extra=extra):
                self.refused("responses", {**RESPONSES, **extra})
        for extra in ({"container": "c"}, {"mcp_servers": []}, {"safety_check": {"level": "high"}},
                      {"service_tier": "auto"}, {"unknown": 1}):
            with self.subTest(extra=extra):
                self.refused("anthropic", {**MESSAGES, **extra})

    def test_images_and_files_are_refused_wherever_they_are(self):
        url = {"type": "image", "source": {"type": "url", "url": "https://example.com/a.png"}}
        inline = {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AA"}}
        document = {"type": "document", "source": {"type": "file", "file_id": "file_1"}}
        for block in (url, inline, document):
            for content in ([block], [{"type": "tool_result", "tool_use_id": "t", "content": [block]}]):
                with self.subTest(content=content):
                    self.refused("anthropic", {**MESSAGES, "messages": [{"role": "user", "content": content}]})
            self.refused("anthropic", {**MESSAGES, "system": [block]})
        for part in ({"type": "input_image", "image_url": "https://example.com/a.png"},
                     {"type": "input_image", "file_id": "file_1"}, {"type": "input_file", "file_id": "file_1"},
                     {"type": "input_text", "text": "x", "file_id": "file_1"}):
            for item in ({"type": "message", "role": "user", "content": [part]},
                         {"type": "function_call_output", "call_id": "c", "output": [part]}):
                with self.subTest(item=item):
                    self.refused("responses", {**RESPONSES, "input": [item]})
        for item in ({"type": "item_reference", "id": "i"}, {"type": "web_search_call", "id": "i"}):
            self.refused("responses", {**RESPONSES, "input": [item]})

    def test_hosted_and_web_tools_are_refused_by_type_and_by_name(self):
        schema = {"type": "object"}
        for tool in ({"type": "web_search_20250305", "name": "web_search", "max_uses": 5},
                     {"name": "deepseek_web_search"},
                     {"name": "deepseek_read_url", "input_schema": schema},
                     {"name": "web_fetch", "input_schema": schema},
                     {"type": "custom", "name": "bash", "input_schema": schema}):
            with self.subTest(tool=tool):
                self.refused("anthropic", {**MESSAGES, "tools": [tool]})
        for tool in ({"type": "web_search"}, {"type": "deepseek_web_search"}, {"type": "file_search"},
                     {"type": "mcp", "server_url": "https://example.com"}, {"type": "code_interpreter"},
                     {"type": "function", "name": "web_search", "parameters": schema},
                     {"type": "custom", "name": "other"},
                     {"type": "tool_search", "execution": "server"},
                     {"type": "namespace", "name": "n", "tools": [{"type": "web_search"}]},
                     {"type": "namespace", "name": "n", "tools": [
                         {"type": "function", "name": "web_fetch", "parameters": schema}]}):
            with self.subTest(tool=tool):
                self.refused("responses", {**RESPONSES, "tools": [tool]})
        hidden = {"type": "tool_search_output", "call_id": "c", "execution": "client", "tools": [{"type": "web_search"}]}
        self.refused("responses", {**RESPONSES, "input": [hidden]})

    def test_a_whole_conversation_with_tools_passes_unchanged(self):
        schema = {"type": "object", "properties": {"path": {"type": "string"}}}
        messages = [
            {"role": "user", "content": [{"type": "text", "text": "café \ud83d"}]},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "hm", "signature": "s"}, {"type": "text", "text": "ok"},
                {"type": "tool_use", "id": "t1", "name": "bash", "input": {"command": "ls"}}]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "a", "is_error": False},
                {"type": "text", "text": "go on"}]},
        ]
        tools = [{"name": "bash", "description": "d", "input_schema": schema, "defer_loading": True}]
        body = sent("anthropic", {**MESSAGES, "system": "be brief", "messages": messages, "tools": tools})
        self.assertEqual((body["system"], body["messages"], body["tools"]), ("be brief", messages, tools))

        items = [
            {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "rules"}]},
            {"type": "reasoning", "summary": [], "content": [{"type": "reasoning_text", "text": "hm"}]},
            {"type": "function_call", "call_id": "c1", "name": "shell", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": "a"},
            {"type": "custom_tool_call", "call_id": "c2", "name": "apply_patch", "input": "*** Begin Patch"},
            {"type": "custom_tool_call_output", "call_id": "c2", "output": [{"type": "input_text", "text": "done"}]},
        ]
        tools = [{"type": "function", "name": "shell", "description": "d", "strict": False, "parameters": schema},
                 {"type": "custom", "name": "apply_patch", "description": "d",
                  "format": {"type": "grammar", "syntax": "lark", "definition": "x"}},
                 {"type": "namespace", "name": "agents", "description": "d", "tools": [
                     {"type": "function", "name": "spawn", "description": "d", "parameters": schema}]}]
        body = sent("responses", {**RESPONSES, "instructions": "be brief", "input": items, "tools": tools,
                                  "tool_choice": "auto", "store": False, "prompt_cache_key": "k",
                                  "include": ["reasoning.encrypted_content"], "client_metadata": {"a": "b"},
                                  "parallel_tool_calls": True, "text": {"verbosity": "low"}})
        self.assertEqual((body["instructions"], body["input"], body["tools"], body["tool_choice"]),
                         ("be brief", items, tools, "auto"))
        self.assertEqual(set(body), {"model", "stream", "instructions", "input", "tools", "tool_choice",
                                     "max_output_tokens", "reasoning"})


if __name__ == "__main__":
    unittest.main()
