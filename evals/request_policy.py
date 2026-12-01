"""What a harness may send to the model, and the one form it is sent in.

The meter bounds what a call can cost by the bytes it sends. That holds only
if the provider cannot add input of its own, such as search results, stored
conversations, images or files. Each request is therefore parsed and rebuilt
from lists of known fields, and any other field is refused. Only text passes,
and only tools that the harness itself runs. Web tools are refused even when
the harness runs them, because no side may have them.

Every request is sent with the same output cap, thinking and effort, and
without sampling settings, whatever the harness asked for.

The fields and types come from the provider's documentation, as of
2026-12-01: https://api-docs.deepseek.com/guides/anthropic_api and
https://api-docs.deepseek.com/guides/responses_api/
"""
import json
import re
from dataclasses import dataclass

WEB_TOOL = re.compile(r"^deepseek_|web_?search|web_?fetch|read_url", re.IGNORECASE)


@dataclass(frozen=True)
class Terms:
    """What every call is held to, whichever harness makes it."""

    model: str
    # Dollars per million tokens.
    price: dict
    # Sent with every call in place of what the harness asks for.
    output_cap: int
    effort: str
    # The most the model can ever write in one call.
    model_max_output: int


@dataclass(frozen=True)
class Prepared:
    """A request as it will be sent, and how it differs from the one asked for."""

    body: bytes
    asked: dict
    sent: dict
    tools: list


class Refused(Exception):
    """A request that must not be sent."""


def parse(raw):
    def unique(pairs):
        keys = dict(pairs)
        if len(keys) != len(pairs):
            raise Refused("a key is repeated")
        return keys

    def constant(name):
        raise Refused(f"{name} is not JSON")

    try:
        return json.loads(raw, object_pairs_hook=unique, parse_constant=constant)
    except (ValueError, RecursionError) as error:
        raise Refused(f"not valid JSON: {type(error).__name__}") from error


def fields(where, value, kept, dropped=()):
    """The `kept` fields of `value`; any other that is not null or `dropped`
    is refused."""
    if not isinstance(value, dict):
        raise Refused(f"{where} is not an object")
    if unknown := sorted(k for k, v in value.items() if v is not None and k not in kept and k not in dropped):
        raise Refused(f"{where} has {', '.join(unknown)}")
    return {k: v for k, v in value.items() if k in kept and v is not None}


def items(where, value):
    if not isinstance(value, list):
        raise Refused(f"{where} is not a list")
    return value


def text(where, value):
    if not isinstance(value, str):
        raise Refused(f"{where} is not text")
    return value


def one_of(where, value, allowed):
    if not isinstance(value, str) or value not in allowed:
        raise Refused(f"{where} is {str(value)[:60]!r}")
    return value


def texts(where, value, types, dropped=("cache_control", "citations", "annotations", "logprobs")):
    """Text, or a list of text parts of these types."""
    if isinstance(value, str):
        return value
    parts = []
    for part in items(where, value):
        part = fields(where, part, ("type", "text"), dropped)
        one_of(f"a part of {where}", part.get("type"), types)
        text(where, part.get("text"))
        parts.append(part)
    return parts


def asked_cap(value):
    if value is not None and (type(value) is not int or value <= 0):
        raise Refused("the output cap is not a positive whole number")
    return value


def own_tool_name(value):
    if WEB_TOOL.search(text("a tool's name", value)):
        raise Refused(f"the tool {value} reaches the web or runs at the provider")
    return value


# The Messages wire.

MESSAGE_BLOCKS = {
    "text": ("type", "text"),
    "thinking": ("type", "thinking", "signature"),
    "tool_use": ("type", "id", "name", "input"),
    "tool_result": ("type", "tool_use_id", "content", "is_error"),
    "tool_addition": ("type", "tool"),
    "tool_removal": ("type", "tool"),
}


def message_block(block):
    kind = one_of("a content block", block.get("type") if isinstance(block, dict) else None, MESSAGE_BLOCKS)
    block = fields(f"a {kind} block", block, MESSAGE_BLOCKS[kind], ("cache_control", "citations"))
    for key in ("text", "thinking"):
        if key in block:
            text(key, block[key])
    if kind == "tool_result":
        block["content"] = texts("a tool result", block.get("content", ""), ("text",))
    elif kind in ("tool_addition", "tool_removal"):
        block["tool"] = fields("a tool reference", block.get("tool"), ("type", "name"))
        one_of("a tool reference", block["tool"].get("type"), ("tool_reference",))
        own_tool_name(block["tool"].get("name"))
    return block


def message(value):
    value = fields("a message", value, ("role", "content"))
    one_of("a role", value.get("role"), ("user", "assistant", "system"))
    content = value.get("content")
    value["content"] = content if isinstance(content, str) else [
        message_block(block) for block in items("a message's content", content)]
    return value


def messages_tool(tool):
    # A type would select a tool that runs at the provider.
    tool = fields("a tool", tool, ("name", "description", "input_schema", "defer_loading"), ("cache_control",))
    own_tool_name(tool.get("name"))
    if not isinstance(tool.get("input_schema"), dict):
        raise Refused("a tool has no input schema, so the provider would run it")
    return tool


def messages_request(body, terms):
    out = fields("the request", body, ("model", "stream", "system", "messages", "tools", "tool_choice",
                                       "stop_sequences"),
                 ("max_tokens", "thinking", "output_config", "temperature", "top_p", "metadata", "cache_control",
                  # What dsh tells DeepSeek about its plugins.
                  "dsh_plugin_packages"))
    if "system" in out:
        out["system"] = texts("the system prompt", out["system"], ("text",))
    out["messages"] = [message(m) for m in items("messages", out.get("messages"))]
    if "tools" in out:
        out["tools"] = [messages_tool(tool) for tool in items("tools", out["tools"])]
    if "tool_choice" in out:
        out["tool_choice"] = fields("tool_choice", out["tool_choice"], ("type",), ("disable_parallel_tool_use",))
        one_of("tool_choice", out["tool_choice"].get("type"), ("auto", "none"))
    asked = {"output_cap": asked_cap(body.get("max_tokens")),
             "effort": fields("output_config", body.get("output_config") or {}, ("effort",)).get("effort"),
             "thinking": fields("thinking", body.get("thinking") or {},
                                ("type",), ("budget_tokens", "display")).get("type")}
    out.update({"max_tokens": terms.output_cap, "thinking": {"type": "enabled"},
                "output_config": {"effort": terms.effort}})
    return out, asked, [tool["name"] for tool in out.get("tools", [])]


# The Responses wire.

PASSED_THROUGH = ("encrypted_content", "internal_chat_message_metadata_passthrough")
RESPONSE_ITEMS = {
    "message": ("type", "id", "status", "role", "content", "phase"),
    "reasoning": ("type", "id", "status", "summary", "content"),
    "function_call": ("type", "id", "status", "call_id", "name", "namespace", "arguments"),
    "function_call_output": ("type", "id", "status", "call_id", "name", "namespace", "output"),
    "custom_tool_call": ("type", "id", "status", "call_id", "name", "namespace", "input"),
    "custom_tool_call_output": ("type", "id", "status", "call_id", "name", "output"),
    "tool_search_call": ("type", "id", "status", "call_id", "execution", "arguments"),
    "tool_search_output": ("type", "id", "status", "call_id", "execution", "tools"),
    "additional_tools": ("type", "id", "role", "tools"),
    "agent_message": ("type", "id", "author", "recipient", "content"),
}


def response_item(value):
    kind = one_of("an input item", value.get("type", "message") if isinstance(value, dict) else None, RESPONSE_ITEMS)
    value = fields(f"a {kind} item", value, RESPONSE_ITEMS[kind], PASSED_THROUGH)
    if kind in ("message", "agent_message"):
        value["content"] = texts("a message", value.get("content"), ("input_text", "output_text", "text"))
    elif kind == "reasoning":
        for key, types in (("summary", ("summary_text",)), ("content", ("reasoning_text", "text"))):
            if key in value:
                value[key] = texts(key, value[key], types)
    elif kind in ("function_call_output", "custom_tool_call_output"):
        value["output"] = texts("a tool's output", value.get("output"), ("input_text", "output_text", "text"))
    elif "execution" in value:
        one_of("a tool search", value["execution"], ("client",))
    if "tools" in value:
        value["tools"] = [responses_tool(tool) for tool in items("tools", value["tools"])]
    return value


def responses_tool(tool):
    kinds = {
        "function": ("type", "name", "description", "strict", "parameters", "defer_loading"),
        "custom": ("type", "name", "description", "format", "defer_loading"),
        "namespace": ("type", "name", "description", "tools"),
        "tool_search": ("type", "execution", "description", "parameters"),
    }
    kind = one_of("a tool", tool.get("type") if isinstance(tool, dict) else None, kinds)
    tool = fields(f"a {kind} tool", tool, kinds[kind], ("output_schema",))
    if kind == "tool_search":
        one_of("a tool search", tool.get("execution"), ("client",))
    elif kind == "custom":
        one_of("a custom tool", tool.get("name"), ("apply_patch",))
    else:
        own_tool_name(tool.get("name"))
    if kind == "namespace":
        tool["tools"] = [responses_tool(inner) for inner in items("a namespace's tools", tool.get("tools"))]
    return tool


def tool_names(tools):
    names = []
    for tool in tools:
        names += [f"{tool['name']}.{name}" for name in tool_names(tool["tools"])] if "tools" in tool else [
            tool.get("name", tool["type"])]
    return names


def responses_request(body, terms):
    out = fields("the request", body, ("model", "stream", "instructions", "input", "tools", "tool_choice"),
                 ("max_output_tokens", "reasoning", "temperature", "top_p", "parallel_tool_calls", "store",
                  "include", "text", "prompt_cache_key", "client_metadata", "stream_options"))
    if body.get("store") not in (None, False):
        raise Refused("store is on")
    if any(entry != "reasoning.encrypted_content" for entry in items("include", body.get("include") or [])):
        raise Refused("include asks for more than encrypted reasoning")
    fields("text", body.get("text") or {}, (), ("verbosity",))
    if "instructions" in out:
        text("instructions", out["instructions"])
    entries = out.get("input")
    out["input"] = entries if isinstance(entries, str) else [response_item(i) for i in items("input", entries)]
    if "tools" in out:
        out["tools"] = [responses_tool(tool) for tool in items("tools", out["tools"])]
    if "tool_choice" in out:
        one_of("tool_choice", out["tool_choice"], ("auto", "none", "required"))
    asked = {"output_cap": asked_cap(body.get("max_output_tokens")),
             "effort": fields("reasoning", body.get("reasoning") or {}, ("effort",), ("summary",)).get("effort"),
             "thinking": None}
    # An effort other than "none" turns thinking on.
    out.update({"max_output_tokens": terms.output_cap, "reasoning": {"effort": terms.effort}})
    return out, asked, tool_names(out.get("tools", []))


WIRES = {"anthropic": messages_request, "responses": responses_request}


def prepare(wire, raw, terms):
    """The request to send for `raw`, or Refused."""
    body = parse(raw)
    try:
        out, asked, tools = WIRES[wire](body, terms)
        if out.get("model") != terms.model:
            raise Refused(f"only {terms.model} may be called")
        if not isinstance(out.get("stream", False), bool):
            raise Refused("stream is not true or false")
        data = json.dumps(out, allow_nan=False, separators=(",", ":")).encode("ascii")
    except (ValueError, RecursionError) as error:
        raise Refused(f"cannot be sent: {type(error).__name__}") from error
    return Prepared(data, asked, {"output_cap": terms.output_cap, "effort": terms.effort, "thinking": "enabled"},
                    tools)
