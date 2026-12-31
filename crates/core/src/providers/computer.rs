//! The `computer` tool as OpenAI's own computer tool writes and takes it
//! (ADR 28). Anthropic's is in `toolset`.
use super::toolset::WIRE;
use crate::constants::COMPUTER_TOOL_NAME;
use crate::conversation::{AgentMessageRequest, ContentBlock, MessageContent};
use serde_json::{Value, json};
use std::collections::HashMap;

const OPENAI_ITEM: &str = "openai_item";

/// Wheel movement that OpenAI's models mean by one step, in pixels.
const PIXELS_PER_STEP: i64 = 100;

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
    use super::super::toolset::portable_input;
    use super::*;
    use crate::conversation::{ImageRef, LoadedImages, Message, ToolContent, ToolDefinition};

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
        let mut images = LoadedImages::default();
        images.insert(&image("a"), "data-a".into());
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
