//! The `computer` tool as the providers that train their models on one of
//! their own take it (ADR 28). The conversation always holds Socium's form,
//! a list of actions in one call, so any model can go on with it. What a
//! provider needs back unchanged is kept beside the actions, in `wire`.
use crate::constants::COMPUTER_TOOL_NAME;
use crate::conversation::{
    AgentMessageRequest, ContentBlock, ImageRef, MessageContent, ToolContent,
};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

/// The field of a call's input that holds what only its provider reads.
const WIRE: &str = "wire";
const ANTHROPIC_IDS: &str = "anthropic_ids";
const OPENAI_ITEM: &str = "openai_item";

/// Anthropic's name for the toolset in each call and result.
pub(super) const TOOLSET_NAME: &str = "computer";
const TOOLSET_TYPE: &str = "computer_toolset_20260801";
/// The members of the toolset, which are Socium's actions.
const MEMBERS: &[&str] = &[
    "screenshot",
    "zoom",
    "left_click",
    "right_click",
    "middle_click",
    "double_click",
    "triple_click",
    "left_click_drag",
    "mouse_move",
    "left_mouse_down",
    "left_mouse_up",
    "cursor_position",
    "scroll",
    "type",
    "key",
    "hold_key",
    "wait",
];
/// The text Anthropic asks for, word for word
/// (https://platform.claude.com/docs/en/agents-and-tools/tool-use/computer-use-tool#batch-actions).
const NOT_EXECUTED: &str = "Not executed: an earlier computer action in this turn failed.";

/// Wheel movement that OpenAI's models mean by one step, in pixels.
const PIXELS_PER_STEP: i64 = 100;

/// A call's input without what only the provider that wrote it reads.
pub(crate) fn portable_input(name: &str, input: &Value) -> Value {
    let mut input = input.clone();
    if name == COMPUTER_TOOL_NAME
        && let Some(fields) = input.as_object_mut()
    {
        fields.remove(WIRE);
    }
    input
}

/// Adds a member call of Anthropic's toolset to a reply. Calls in a row are
/// one batch, which runs in order and stops at the first failure, so they
/// become one call. Returns that call's ID.
pub(super) fn push_member(
    reply: &mut Vec<ContentBlock>,
    id: String,
    member: &str,
    input: Value,
) -> String {
    let mut action = match input {
        Value::Object(fields) => fields,
        _ => Map::new(),
    };
    action.insert("action".into(), member.into());
    if let Some(ContentBlock::ToolUse {
        id: first,
        name,
        input,
    }) = reply.last_mut()
        && name == COMPUTER_TOOL_NAME
        && input[WIRE][ANTHROPIC_IDS].is_array()
    {
        if let Some(ids) = input[WIRE][ANTHROPIC_IDS].as_array_mut() {
            ids.push(id.into());
        }
        if let Some(actions) = input["actions"].as_array_mut() {
            actions.push(action.into());
        }
        return first.clone();
    }
    reply.push(ContentBlock::ToolUse {
        id: id.clone(),
        name: COMPUTER_TOOL_NAME.into(),
        input: json!({"actions": [action], WIRE: {ANTHROPIC_IDS: [id]}}),
    });
    id
}

struct Member {
    id: String,
    name: String,
    input: Value,
}

impl Member {
    fn returns_picture(&self) -> bool {
        matches!(self.name.as_str(), "screenshot" | "zoom")
    }

    fn call(&self) -> Value {
        json!({
            "type": "tool_use",
            "id": self.id,
            "name": self.name,
            "toolset_name": TOOLSET_NAME,
            "input": self.input,
        })
    }

    fn result(&self, content: Value, is_error: bool) -> Value {
        let mut result = json!({
            "type": "tool_result",
            "tool_use_id": self.id,
            "toolset_name": TOOLSET_NAME,
            "content": content,
        });
        if is_error {
            result["is_error"] = true.into();
        }
        result
    }
}

/// The member calls that stand for a `computer` call, at least one.
fn members(id: &str, input: &Value) -> Vec<Member> {
    let actions = input["actions"].as_array().map_or(&[][..], Vec::as_slice);
    let ids = input[WIRE][ANTHROPIC_IDS]
        .as_array()
        .filter(|ids| ids.len() == actions.len());
    let mut members: Vec<Member> = actions
        .iter()
        .enumerate()
        .map(|(index, action)| {
            let own = ids.and_then(|ids| ids[index].as_str());
            let id = match own {
                Some(id) => id.to_string(),
                None if index == 0 => id.to_string(),
                None => format!("{id}_{}", index + 1),
            };
            let name = action["action"].as_str().unwrap_or_default();
            if !MEMBERS.contains(&name) {
                return unnamed(id);
            }
            let mut fields = action.as_object().cloned().unwrap_or_default();
            fields.remove("action");
            fields.remove("path");
            Member {
                id,
                name: name.into(),
                input: fields.into(),
            }
        })
        .collect();
    if members.is_empty() {
        members.push(unnamed(id.into()));
    }
    members
}

/// Stands for a call another model got wrong, which failed: the API takes
/// only members it knows.
fn unnamed(id: String) -> Member {
    Member {
        id,
        name: "screenshot".into(),
        input: json!({}),
    }
}

/// Declares Anthropic's toolset in place of the `computer` tool, and writes
/// the calls and results of the history as its members. A request that does
/// not offer the tool keeps them as an ordinary tool's.
pub(super) fn use_anthropic_toolset(
    body: &mut Value,
    request: &AgentMessageRequest<'_>,
    native: bool,
) {
    let mut declared = false;
    for tool in body["tools"].as_array_mut().into_iter().flatten() {
        if native && tool["name"] == COMPUTER_TOOL_NAME {
            *tool = json!({"type": TOOLSET_TYPE});
            declared = true;
        }
    }
    let mut calls = HashMap::new();
    for (index, message) in request.messages.iter().enumerate() {
        let MessageContent::Blocks(blocks) = &message.content else {
            continue;
        };
        let Some(sent) = body["messages"][index]["content"].as_array_mut() else {
            continue;
        };
        let mut placed = Vec::with_capacity(sent.len());
        for (block, mut wire) in blocks.iter().zip(std::mem::take(sent)) {
            match block {
                ContentBlock::ToolUse { id, name, input } if name == COMPUTER_TOOL_NAME => {
                    if declared {
                        let members = members(id, input);
                        placed.extend(members.iter().map(Member::call));
                        calls.insert(id.as_str(), members);
                    } else {
                        wire["input"] = portable_input(name, input);
                        placed.push(wire);
                    }
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } if calls.contains_key(tool_use_id.as_str()) => placed.extend(member_results(
                    &calls[tool_use_id.as_str()],
                    content,
                    *is_error == Some(true),
                    request,
                )),
                _ => placed.push(wire),
            }
        }
        *sent = placed;
    }
}

/// One result for each member. The text, which tells of every action, goes
/// with the last one that ran.
fn member_results(
    members: &[Member],
    content: &ToolContent,
    is_error: bool,
    request: &AgentMessageRequest<'_>,
) -> Vec<Value> {
    let last = members.len() - 1;
    let failed = is_error.then(|| content.completed().unwrap_or(0).min(last));
    let done = failed.unwrap_or(members.len());
    let mut pictures = request
        .sendable_images(content)
        .map(|(image, data)| anthropic_image(image, data))
        .collect::<Vec<_>>();
    let taken = members[..done]
        .iter()
        .filter(|member| member.returns_picture())
        .count();
    // With one missing, which picture is whose is not known.
    let matched = pictures.len() == content.images().len() && pictures.len() >= taken;
    members
        .iter()
        .enumerate()
        .map(|(index, member)| {
            if index > done {
                return member.result(NOT_EXECUTED.into(), true);
            }
            if failed == Some(index) {
                // The API takes no picture in an error.
                return member.result(text_or(content, "The action failed").into(), true);
            }
            let text = if index == last {
                text_or(content, "OK")
            } else {
                "OK"
            };
            let mut parts = vec![json!({"type": "text", "text": text})];
            if index == last {
                parts.append(&mut pictures);
            } else if matched && member.returns_picture() {
                parts.push(pictures.remove(0));
            }
            member.result(parts.into(), false)
        })
        .collect()
}

/// The API refuses an empty text.
fn text_or<'a>(content: &'a ToolContent, instead: &'a str) -> &'a str {
    if content.as_str().is_empty() {
        instead
    } else {
        content.as_str()
    }
}

pub(super) fn anthropic_image(image: &ImageRef, data: &str) -> Value {
    json!({
        "type": "image",
        "source": {"type": "base64", "media_type": image.media_type, "data": data},
    })
}

/// The `computer` tool's input for a `computer_call` of OpenAI's.
pub(crate) fn from_openai(item: &Value) -> Value {
    let mut actions = item["actions"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(openai_action)
        .collect::<Vec<_>>();
    if actions.is_empty() {
        actions.push(json!({"action": "screenshot"}));
    }
    json!({"actions": actions, WIRE: {OPENAI_ITEM: item}})
}

fn openai_action(action: &Value) -> Vec<Value> {
    let at = json!([action["x"], action["y"]]);
    let keys = action["keys"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("+");
    let kind = action["type"].as_str().unwrap_or_default();
    let mut own = match kind {
        "click" => {
            let name = match action["button"].as_str() {
                Some("left") | None => "left_click".into(),
                Some("right") => "right_click".into(),
                Some("wheel") => "middle_click".into(),
                // Run as an unknown action, which tells the model.
                Some(other) => format!("click with the {other} button"),
            };
            json!({"action": name, "coordinate": at})
        }
        "double_click" => json!({"action": "double_click", "coordinate": at}),
        "move" => return vec![json!({"action": "mouse_move", "coordinate": at})],
        "drag" => {
            let path = action["path"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|point| json!([point["x"], point["y"]]))
                .collect::<Vec<_>>();
            json!({
                "action": "left_click_drag",
                "start_coordinate": path.first(),
                "coordinate": path.last(),
                "path": path,
            })
        }
        "scroll" => return openai_scroll(action, &at, &keys),
        "keypress" => return vec![json!({"action": "key", "text": keys})],
        "type" => return vec![json!({"action": "type", "text": action["text"]})],
        "wait" => return vec![json!({"action": "wait", "duration": 2})],
        other => return vec![json!({"action": other})],
    };
    if !keys.is_empty() {
        own["text"] = keys.into();
    }
    vec![own]
}

/// A scroll in pixels as wheel steps, one action for each direction.
fn openai_scroll(action: &Value, at: &Value, keys: &str) -> Vec<Value> {
    [("scroll_y", "up", "down"), ("scroll_x", "left", "right")]
        .into_iter()
        .filter_map(|(field, back, forth)| {
            let pixels = action[field].as_f64().unwrap_or(0.0) as i64;
            if pixels == 0 {
                return None;
            }
            let steps = pixels
                .unsigned_abs()
                .div_ceil(PIXELS_PER_STEP.unsigned_abs());
            let mut scroll = json!({
                "action": "scroll",
                "coordinate": at,
                "scroll_direction": if pixels < 0 { back } else { forth },
                "scroll_amount": steps,
            });
            if !keys.is_empty() {
                scroll["text"] = keys.into();
            }
            Some(scroll)
        })
        .collect()
}

/// The history's `computer` calls that go back to OpenAI as its own items,
/// by call ID. A call goes back that way only with a picture to answer it,
/// which is all its result can hold, and only when the user accepted its
/// safety checks. Any other is written as an ordinary function's.
pub(super) fn openai_calls<'a>(request: &AgentMessageRequest<'a>) -> HashMap<&'a str, OpenAiCall> {
    if !request
        .tools
        .iter()
        .any(|tool| tool.name == COMPUTER_TOOL_NAME)
    {
        return HashMap::new();
    }
    let blocks = || {
        request
            .messages
            .iter()
            .filter_map(|message| match &message.content {
                MessageContent::Blocks(blocks) => Some(blocks),
                MessageContent::Text(_) => None,
            })
            .flatten()
    };
    let items = blocks()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, name, input } if name == COMPUTER_TOOL_NAME => {
                let item = &input[WIRE][OPENAI_ITEM];
                item.is_object().then_some((id.as_str(), item))
            }
            _ => None,
        })
        .collect::<HashMap<_, _>>();
    blocks()
        .filter_map(|block| {
            let ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } = block
            else {
                return None;
            };
            let item = *items.get(tool_use_id.as_str())?;
            let checks = safety_checks(item);
            // Without a count of actions, the call ended before the first.
            let ran = *is_error != Some(true) || content.completed().is_some();
            if !ran && !checks.is_empty() {
                return None;
            }
            let (image, data) = request.sendable_images(content).last()?;
            let mut output = json!({
                "type": "computer_call_output",
                "call_id": tool_use_id,
                "output": {
                    "type": "computer_screenshot",
                    "image_url": super::data_url(image, data),
                    "detail": "original",
                },
            });
            if !checks.is_empty() {
                output["acknowledged_safety_checks"] = checks.into();
            }
            Some((
                tool_use_id.as_str(),
                OpenAiCall {
                    item: item.clone(),
                    output,
                    report: format!(
                        "Socium's report on computer call {tool_use_id}, not written by the user:\n{content}"
                    ),
                },
            ))
        })
        .collect()
}

/// A computer call and its result as OpenAI's items.
pub(super) struct OpenAiCall {
    pub(super) item: Value,
    pub(super) output: Value,
    /// What the result says besides its picture.
    pub(super) report: String,
}

fn safety_checks(item: &Value) -> &[Value] {
    item["pending_safety_checks"]
        .as_array()
        .map_or(&[], Vec::as_slice)
}

/// What OpenAI wants the user to confirm before the call with `input` runs.
pub(crate) fn pending_safety_checks(input: &Value) -> Vec<String> {
    safety_checks(&input[WIRE][OPENAI_ITEM])
        .iter()
        .map(|check| {
            ["message", "code"]
                .iter()
                .find_map(|field| check[*field].as_str().filter(|text| !text.is_empty()))
                .unwrap_or("unspecified")
                .to_string()
        })
        .collect()
}

/// Whether the call was written by OpenAI's built-in tool.
pub(super) fn is_openai_call(input: &Value) -> bool {
    input[WIRE][OPENAI_ITEM].is_object()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::{LoadedImages, Message, ToolDefinition};

    fn image(file: &str) -> ImageRef {
        ImageRef {
            file: file.into(),
            media_type: "image/png".into(),
            width: 10,
            height: 10,
            bytes: 1,
        }
    }

    fn tool() -> ToolDefinition {
        ToolDefinition {
            name: COMPUTER_TOOL_NAME.into(),
            description: String::new(),
            input_schema: json!({"type": "object"}),
        }
    }

    fn loaded(files: &[&str]) -> LoadedImages {
        let mut loaded = LoadedImages::default();
        for file in files {
            loaded.insert(&image(file), format!("data-{file}"));
        }
        loaded
    }

    /// The history of one `computer` call as Anthropic gets it.
    fn anthropic(reply: Vec<ContentBlock>, content: ToolContent, is_error: bool) -> Value {
        let ContentBlock::ToolUse { id, .. } = reply.last().unwrap() else {
            panic!("no call");
        };
        let result = ContentBlock::ToolResult {
            tool_use_id: id.clone(),
            content,
            is_error: is_error.then_some(true),
        };
        let messages = [
            Message::assistant_blocks(reply),
            Message::user_blocks(vec![result]),
        ];
        let tools = [tool()];
        let images = loaded(&["a", "b"]);
        let request = AgentMessageRequest::new("m", 10, &messages, &tools).with_images(&images);
        let mut body = serde_json::to_value(&request).unwrap();
        use_anthropic_toolset(&mut body, &request, true);
        body
    }

    fn batch() -> Vec<ContentBlock> {
        let mut reply = Vec::new();
        let click = json!({"coordinate": [1, 2]});
        assert_eq!(
            push_member(&mut reply, "t1".into(), "left_click", click),
            "t1"
        );
        assert_eq!(
            push_member(&mut reply, "t2".into(), "screenshot", json!({})),
            "t1"
        );
        let text = json!({"text": "hi"});
        assert_eq!(push_member(&mut reply, "t3".into(), "type", text), "t1");
        reply
    }

    #[test]
    fn a_batch_of_member_calls_is_one_call_and_goes_back_as_it_came() {
        let reply = batch();
        assert_eq!(reply.len(), 1);
        let content = ToolContent::with_images("all done".into(), vec![image("a"), image("b")]);
        let body = anthropic(reply, content, false);
        assert_eq!(body["tools"], json!([{"type": TOOLSET_TYPE}]));
        let calls = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[0],
            json!({"type": "tool_use", "id": "t1", "name": "left_click", "toolset_name": "computer", "input": {"coordinate": [1, 2]}})
        );
        assert_eq!(calls[1]["input"], json!({}));
        assert_eq!(calls[2]["id"], "t3");

        let results = body["messages"][1]["content"].as_array().unwrap();
        for (result, id) in results.iter().zip(["t1", "t2", "t3"]) {
            assert_eq!(result["tool_use_id"], id);
            assert_eq!(result["toolset_name"], "computer");
            assert!(result.get("is_error").is_none());
        }
        assert_eq!(results[0]["content"].as_array().unwrap().len(), 1);
        assert_eq!(results[1]["content"][1]["source"]["data"], "data-a");
        assert_eq!(results[2]["content"][0]["text"], "all done");
        assert_eq!(results[2]["content"][1]["source"]["data"], "data-b");
    }

    #[test]
    fn a_batch_that_failed_says_which_action_did_and_which_did_not_run() {
        let content = ToolContent::with_images("left_click failed".into(), vec![image("a")]);
        let body = anthropic(batch(), content.stopped_after(0), true);
        let results = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(results[0]["content"], "left_click failed");
        for skipped in &results[1..] {
            assert_eq!(skipped["content"], NOT_EXECUTED);
        }
        assert!(results.iter().all(|result| result["is_error"] == true));

        // The picture taken before the failure is still its action's.
        let content = ToolContent::with_images("type failed".into(), vec![image("a"), image("b")]);
        let body = anthropic(batch(), content.stopped_after(2), true);
        let results = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(results[1]["content"][1]["source"]["data"], "data-a");
        assert_eq!(results[2]["content"], "type failed");
        assert_eq!(results[2]["is_error"], true);
    }

    #[test]
    fn a_call_of_another_model_becomes_members_with_ids_of_their_own() {
        let call = ContentBlock::ToolUse {
            id: "call_1".into(),
            name: COMPUTER_TOOL_NAME.into(),
            input: json!({"actions": [{"action": "key", "text": "a"}, {"action": "dance"}]}),
        };
        let body = anthropic(vec![call], ToolContent::from("no").stopped_after(1), true);
        let calls = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(
            (&calls[0]["id"], &calls[0]["name"]),
            (&json!("call_1"), &json!("key"))
        );
        assert_eq!(calls[1]["id"], "call_1_2");
        assert_eq!(calls[1]["name"], "screenshot");
        let results = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(results[0]["content"][0]["text"], "OK");
        assert_eq!(results[1]["content"], "no");
    }

    #[test]
    fn without_the_toolset_calls_stay_an_ordinary_tools() {
        let messages = [Message::assistant_blocks(batch())];
        for (tools, native) in [(vec![], true), (vec![tool()], false)] {
            let request = AgentMessageRequest::new("m", 10, &messages, &tools);
            let mut body = serde_json::to_value(&request).unwrap();
            use_anthropic_toolset(&mut body, &request, native);
            let call = &body["messages"][0]["content"][0];
            assert_eq!(call["name"], "computer");
            assert!(call.get("toolset_name").is_none());
            assert_eq!(call["input"]["actions"].as_array().unwrap().len(), 3);
            assert!(call["input"].get(WIRE).is_none());
        }
    }

    #[test]
    fn openai_actions_become_the_tools_own() {
        let item = json!({"type": "computer_call", "actions": [
            {"type": "click", "button": "wheel", "x": 1, "y": 2, "keys": ["CTRL", "SHIFT"]},
            {"type": "scroll", "x": 1, "y": 2, "scroll_x": 0, "scroll_y": -250},
            {"type": "drag", "path": [{"x": 1, "y": 1}, {"x": 5, "y": 5}, {"x": 9, "y": 1}]},
            {"type": "keypress", "keys": ["CTRL", "S"]},
            {"type": "click", "button": "back", "x": 1, "y": 2},
            {"type": "wait"},
        ]});
        let input = from_openai(&item);
        assert_eq!(
            input["actions"],
            json!([
                {"action": "middle_click", "coordinate": [1, 2], "text": "CTRL+SHIFT"},
                {"action": "scroll", "coordinate": [1, 2], "scroll_direction": "up", "scroll_amount": 3},
                {"action": "left_click_drag", "start_coordinate": [1, 1], "coordinate": [9, 1], "path": [[1, 1], [5, 5], [9, 1]]},
                {"action": "key", "text": "CTRL+S"},
                {"action": "click with the back button", "coordinate": [1, 2]},
                {"action": "wait", "duration": 2},
            ])
        );
        assert!(is_openai_call(&input));
        assert!(!is_openai_call(&portable_input(COMPUTER_TOOL_NAME, &input)));
        assert_eq!(
            from_openai(&json!({"actions": []}))["actions"],
            json!([{"action": "screenshot"}])
        );
    }

    #[test]
    fn a_safety_check_is_acknowledged_only_after_the_user_accepted_it() {
        let check = json!({"id": "sc_1", "code": "irreversible", "message": "This sends money"});
        let item = json!({
            "type": "computer_call", "id": "cu_1", "call_id": "call_1", "status": "completed",
            "pending_safety_checks": [check], "actions": [{"type": "screenshot"}],
        });
        let input = from_openai(&item);
        assert_eq!(pending_safety_checks(&input), ["This sends money"]);
        let call = Message::assistant_blocks(vec![ContentBlock::ToolUse {
            id: "call_1".into(),
            name: COMPUTER_TOOL_NAME.into(),
            input,
        }]);
        let tools = [tool()];
        let images = loaded(&["a"]);
        let sent = |content: ToolContent, is_error: Option<bool>| {
            let messages = [
                call.clone(),
                Message::user_blocks(vec![ContentBlock::ToolResult {
                    tool_use_id: "call_1".into(),
                    content,
                    is_error,
                }]),
            ];
            let request = AgentMessageRequest::new("m", 10, &messages, &tools).with_images(&images);
            openai_calls(&request)
                .remove("call_1")
                .map(|call| (call.item, call.output))
        };
        let picture = || ToolContent::with_images("done".into(), vec![image("a")]);
        for (content, is_error) in [(picture(), None), (picture().stopped_after(0), Some(true))] {
            let (sent_item, output) = sent(content, is_error).unwrap();
            assert_eq!(sent_item, item);
            assert_eq!(output["acknowledged_safety_checks"], json!([check]));
            assert_eq!(
                output["output"]["image_url"],
                "data:image/png;base64,data-a"
            );
        }
        // Refused, and without a picture to answer with.
        assert!(sent(picture(), Some(true)).is_none());
        assert!(sent("done".into(), None).is_none());
    }
}
