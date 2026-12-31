//! Anthropic's own computer and browser tools, which its models are trained
//! on, in place of Socium's `computer` and `browser` (ADR 27, ADR 28). Each
//! is a set of member tools. The conversation always holds Socium's form, a
//! list of actions in one call, so any model can go on with it. What a
//! provider needs back unchanged is kept beside the actions, in `wire`.
use crate::constants::{BROWSER_FILES_TOOL_NAME, BROWSER_TOOL_NAME, COMPUTER_TOOL_NAME};
use crate::conversation::{
    AgentMessageRequest, ContentBlock, ImageRef, MessageContent, OpenTab, ToolContent,
};
use crate::models::ModelFeatures;
use serde_json::{Map, Value, json};
use std::collections::HashMap;

/// The field of a call's input that holds what only its provider reads.
pub(super) const WIRE: &str = "wire";
const ANTHROPIC_IDS: &str = "anthropic_ids";

pub(super) struct Toolset {
    /// Socium's tool.
    tool: &'static str,
    /// Anthropic's name for it in each call and result.
    name: &'static str,
    kind: &'static str,
    /// Socium's actions that are members.
    members: &'static [&'static str],
    /// Members that are off unless asked for.
    optional: &'static [&'static str],
    /// The text Anthropic asks for, word for word, for a call after one that
    /// failed.
    not_executed: &'static str,
    /// Stands for an action that is no member: the API takes only those.
    stand_in: (&'static str, &'static str),
}

/// https://platform.claude.com/docs/en/agents-and-tools/tool-use/computer-use-tool#batch-actions
const COMPUTER: Toolset = Toolset {
    tool: COMPUTER_TOOL_NAME,
    name: "computer",
    kind: "computer_toolset_20260801",
    members: &[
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
    ],
    optional: &[],
    not_executed: "Not executed: an earlier computer action in this turn failed.",
    stand_in: ("screenshot", "{}"),
};

/// https://platform.claude.com/docs/en/agents-and-tools/tool-use/browser-use-tool
const BROWSER: Toolset = Toolset {
    tool: BROWSER_TOOL_NAME,
    name: "browser",
    kind: "browser_toolset_20260801",
    members: &[
        "navigate",
        "screenshot",
        "zoom",
        "left_click",
        "right_click",
        "middle_click",
        "double_click",
        "triple_click",
        "hover",
        "left_click_drag",
        "left_mouse_down",
        "left_mouse_up",
        "mouse_move",
        "scroll",
        "scroll_to",
        "type",
        "key",
        "hold_key",
        "wait",
        "read_page",
        "find",
        "get_page_text",
        "form_input",
        "file_upload",
        "read_console",
        "read_network",
        "javascript_exec",
        "new_tab",
        "list_tabs",
        "switch_tab",
        "close_tab",
    ],
    optional: &[
        "file_upload",
        "read_console",
        "read_network",
        "javascript_exec",
    ],
    not_executed: "Not executed: an earlier action in this turn failed.",
    stand_in: ("wait", r#"{"duration": 0}"#),
};

const TOOLSETS: [&Toolset; 2] = [&COMPUTER, &BROWSER];

/// Most characters of a title or URL that the API takes.
const MAX_TAB_TEXT: usize = 4_096;
const MAX_TABS: usize = 100;

/// The toolset that Anthropic calls `name`.
pub(super) fn named(name: Option<&str>) -> Option<&'static Toolset> {
    TOOLSETS
        .into_iter()
        .find(|toolset| Some(toolset.name) == name)
}

/// The toolset that stands for Socium's tool `name`.
fn standing_for(name: &str) -> Option<&'static Toolset> {
    TOOLSETS.into_iter().find(|toolset| toolset.tool == name)
}

/// A call's input without what only the provider that wrote it reads.
pub(crate) fn portable_input(name: &str, input: &Value) -> Value {
    let mut input = input.clone();
    if standing_for(name).is_some()
        && let Some(fields) = input.as_object_mut()
    {
        fields.remove(WIRE);
    }
    input
}

impl Toolset {
    /// Socium's name for the tool.
    pub(super) fn tool(&self) -> &'static str {
        self.tool
    }

    /// Adds a member call to a reply. Calls in a row are one batch, which
    /// runs in order and stops at the first failure, so they become one
    /// call. Returns that call's ID.
    pub(super) fn push_member(
        &self,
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
            && name == self.tool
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
            name: self.tool.into(),
            input: json!({"actions": [action], WIRE: {ANTHROPIC_IDS: [id]}}),
        });
        id
    }

    fn definition(&self) -> Value {
        let mut definition = json!({"type": self.kind});
        for member in self.optional {
            definition["configs"][*member] = json!({"enabled": true});
        }
        definition
    }

    /// The member calls that stand for a call of Socium's tool, at least
    /// one.
    fn members(&'static self, id: &str, input: &Value) -> Vec<Member> {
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
                if !self.members.contains(&name) {
                    return self.stand_in(id);
                }
                let mut fields = action.as_object().cloned().unwrap_or_default();
                fields.remove("action");
                if self.tool == COMPUTER_TOOL_NAME {
                    fields.remove("path");
                } else {
                    as_browser_member(name, &mut fields);
                }
                Member {
                    toolset: self,
                    id,
                    name: name.into(),
                    input: fields.into(),
                }
            })
            .collect();
        if members.is_empty() {
            members.push(self.stand_in(id.into()));
        }
        members
    }

    fn stand_in(&'static self, id: String) -> Member {
        let (name, input) = self.stand_in;
        Member {
            toolset: self,
            id,
            name: name.into(),
            input: serde_json::from_str(input).unwrap_or_default(),
        }
    }
}

/// Writes an action as other models give it the way the member takes it.
fn as_browser_member(name: &str, fields: &mut Map<String, Value>) {
    if let Some(tab) = fields.get_mut("tab_id")
        && tab.is_number()
    {
        *tab = tab.to_string().into();
    }
    if name != "read_page"
        && let Some(named) = fields.remove("ref")
    {
        fields.entry("target").or_insert(json!({"ref": named}));
    }
    for field in ["target", "from"] {
        if let Some(target) = fields.get_mut(field).and_then(Value::as_object_mut)
            && !target.contains_key("type")
        {
            let kind = match target.contains_key("ref") {
                true => "ref",
                false => "coordinate",
            };
            target.insert("type".into(), kind.into());
        }
    }
}

struct Member {
    toolset: &'static Toolset,
    id: String,
    name: String,
    input: Value,
}

impl Member {
    fn returns_picture(&self) -> bool {
        matches!(self.name.as_str(), "screenshot" | "zoom")
    }

    /// Whether the result is the open tabs, and nothing else.
    fn returns_tabs(&self) -> bool {
        matches!(
            self.name.as_str(),
            "new_tab" | "list_tabs" | "switch_tab" | "close_tab"
        )
    }

    fn call(&self) -> Value {
        json!({
            "type": "tool_use",
            "id": self.id,
            "name": self.name,
            "toolset_name": self.toolset.name,
            "input": self.input,
        })
    }

    fn result(&self, content: Value, is_error: bool) -> Value {
        let mut result = json!({
            "type": "tool_result",
            "tool_use_id": self.id,
            "toolset_name": self.toolset.name,
            "content": content,
        });
        if is_error {
            result["is_error"] = true.into();
        }
        result
    }

    /// The tabs as the API takes them, which refuses the whole request over
    /// one that breaks its rules.
    fn browser_state(&self, open: Option<&Vec<OpenTab>>) -> Value {
        let mut tabs: Vec<(String, String, String)> = Vec::new();
        let mut active = 0;
        for tab in open.into_iter().flatten() {
            if tabs.len() == MAX_TABS {
                // The active one has to be among them.
                if !tab.is_active {
                    continue;
                }
                tabs.pop();
            }
            if tab.is_active {
                active = tabs.len();
            }
            tabs.push((tab.id.to_string(), one_line(&tab.title), one_line(&tab.url)));
        }
        if tabs.is_empty() {
            // Not known any more. Some tab was open.
            let id = self.input["tab_id"].as_str().unwrap_or("1");
            tabs.push((id.into(), String::new(), "about:blank".into()));
        }
        let mut state = json!({"type": "browser_state"});
        if self.name == "new_tab" {
            state["state_changes"] = json!([{"type": "tab_opened", "tab_id": tabs[active].0}]);
        }
        state["tabs"] = tabs
            .into_iter()
            .enumerate()
            .map(|(index, (id, title, url))| {
                let mut tab = json!({"tab_id": id, "title": title, "url": url});
                if index == active {
                    tab["active"] = true.into();
                }
                tab
            })
            .collect();
        json!([state])
    }
}

/// `text` without what the API refuses in a title or URL.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{2028}' | '\u{2029}' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .take(MAX_TAB_TEXT)
        .collect()
}

/// Declares the toolsets in place of Socium's tools, and writes the calls
/// and results of the history as their members. A request that does not
/// offer a tool keeps its calls as an ordinary tool's.
pub(super) fn use_toolsets(
    body: &mut Value,
    request: &AgentMessageRequest<'_>,
    features: ModelFeatures,
) {
    let declared = declare(body, request, features);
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
                ContentBlock::ToolUse { id, name, input } => {
                    match declared.iter().find(|toolset| toolset.tool == name) {
                        Some(toolset) => {
                            let members = toolset.members(id, input);
                            placed.extend(members.iter().map(Member::call));
                            calls.insert(id.as_str(), members);
                        }
                        None => {
                            if standing_for(name).is_some() {
                                wire["input"] = portable_input(name, input);
                            }
                            placed.push(wire);
                        }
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

fn declare(
    body: &mut Value,
    request: &AgentMessageRequest<'_>,
    features: ModelFeatures,
) -> Vec<&'static Toolset> {
    let has = |name: &str| request.tools.iter().any(|tool| tool.name == name);
    let mut declared = Vec::new();
    if features.computer_use && has(COMPUTER_TOOL_NAME) {
        declared.push(&COMPUTER);
    }
    // Without the other tool, nothing would say how Socium's browser differs.
    if features.browser_use && has(BROWSER_TOOL_NAME) && has(BROWSER_FILES_TOOL_NAME) {
        declared.push(&BROWSER);
    }
    let mut about_the_browser = None;
    for tool in body["tools"].as_array_mut().into_iter().flatten() {
        let name = tool["name"].as_str().unwrap_or_default();
        if let Some(toolset) = declared.iter().find(|toolset| toolset.tool == name) {
            if toolset.tool == BROWSER_TOOL_NAME {
                about_the_browser = tool["description"].as_str().map(String::from);
            }
            *tool = toolset.definition();
        }
    }
    if let Some(about) = about_the_browser {
        for tool in body["tools"].as_array_mut().into_iter().flatten() {
            if tool["name"] == BROWSER_FILES_TOOL_NAME {
                tell_of_the_browser(tool, &about);
            }
        }
    }
    declared
}

/// The toolset takes no description and has no member that answers dialogs,
/// so both go to the tool beside it.
fn tell_of_the_browser(tool: &mut Value, about: &str) {
    let own = tool["description"].as_str().unwrap_or_default();
    tool["description"] = format!(
        "{own} It can also accept the confirm and prompt dialogs of pages, which are dismissed otherwise: \
         on_dialog is not among your tools, so call this with accept_dialogs before the action that opens one.\n\n\
         About the browser tools: {about}"
    )
    .into();
    let schema = &mut tool["input_schema"];
    schema["properties"]["accept_dialogs"] = json!({
        "type": "boolean",
        "description": "Whether dialogs are accepted during your next browser actions. Leave out directory if only this is meant."
    });
    if let Some(schema) = schema.as_object_mut() {
        schema.remove("required");
    }
}

/// One result for each member. The text, which tells of every action, goes
/// with the last one that ran and takes text.
fn member_results(
    members: &[Member],
    content: &ToolContent,
    is_error: bool,
    request: &AgentMessageRequest<'_>,
) -> Vec<Value> {
    let last = members.len() - 1;
    let failed = is_error.then(|| content.completed().unwrap_or(0).min(last));
    let done = failed.unwrap_or(members.len());
    let teller = members.iter().rposition(|member| !member.returns_tabs());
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
    let listing = members[..done]
        .iter()
        .filter(|member| member.returns_tabs())
        .count();
    let mut lists = content
        .tabs()
        .iter()
        .filter(|_| content.tabs().len() == listing);
    members
        .iter()
        .enumerate()
        .map(|(index, member)| {
            if index > done {
                return member.result(member.toolset.not_executed.into(), true);
            }
            if failed == Some(index) {
                // The API takes no picture in an error.
                return member.result(text_or(content, "The action failed").into(), true);
            }
            if member.returns_tabs() {
                return member.result(member.browser_state(lists.next()), false);
            }
            let tells = failed.is_none() && teller == Some(index);
            let text = if tells { text_or(content, "OK") } else { "OK" };
            let mut parts = vec![json!({"type": "text", "text": text})];
            if tells {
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

    fn tool(name: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.into(),
            description: format!("What {name} does."),
            input_schema: json!({"type": "object", "properties": {}, "required": ["directory"]}),
        }
    }

    fn tools() -> [ToolDefinition; 3] {
        [
            COMPUTER_TOOL_NAME,
            BROWSER_FILES_TOOL_NAME,
            BROWSER_TOOL_NAME,
        ]
        .map(tool)
    }

    fn loaded(files: &[&str]) -> LoadedImages {
        let mut loaded = LoadedImages::default();
        for file in files {
            loaded.insert(&image(file), format!("data-{file}"));
        }
        loaded
    }

    /// The history of one call as Anthropic gets it.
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
        let tools = tools();
        let images = loaded(&["a", "b"]);
        let request = AgentMessageRequest::new("m", 10, &messages, &tools).with_images(&images);
        let mut body = serde_json::to_value(&request).unwrap();
        use_toolsets(&mut body, &request, ModelFeatures::ALL);
        body
    }

    fn batch() -> Vec<ContentBlock> {
        let mut reply = Vec::new();
        let click = json!({"coordinate": [1, 2]});
        assert_eq!(
            COMPUTER.push_member(&mut reply, "t1".into(), "left_click", click),
            "t1"
        );
        assert_eq!(
            COMPUTER.push_member(&mut reply, "t2".into(), "screenshot", json!({})),
            "t1"
        );
        let text = json!({"text": "hi"});
        assert_eq!(
            COMPUTER.push_member(&mut reply, "t3".into(), "type", text),
            "t1"
        );
        reply
    }

    fn call(name: &str, actions: Value) -> Vec<ContentBlock> {
        vec![ContentBlock::ToolUse {
            id: "call_1".into(),
            name: name.into(),
            input: json!({"actions": actions}),
        }]
    }

    fn tab(id: u32, title: &str, is_active: bool) -> OpenTab {
        OpenTab {
            id,
            title: title.into(),
            url: format!("https://{id}.test/"),
            is_active,
        }
    }

    #[test]
    fn a_batch_of_member_calls_is_one_call_and_goes_back_as_it_came() {
        let reply = batch();
        assert_eq!(reply.len(), 1);
        let content = ToolContent::with_images("all done".into(), vec![image("a"), image("b")]);
        let body = anthropic(reply, content, false);
        assert_eq!(body["tools"][0], json!({"type": COMPUTER.kind}));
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
    fn calls_of_the_two_toolsets_in_a_row_stay_apart() {
        let mut reply = batch();
        let id = BROWSER.push_member(&mut reply, "t4".into(), "list_tabs", json!({}));
        assert_eq!((reply.len(), id.as_str()), (2, "t4"));
        assert!(
            matches!(&reply[1], ContentBlock::ToolUse { name, .. } if name == BROWSER_TOOL_NAME)
        );
    }

    #[test]
    fn a_batch_that_failed_says_which_action_did_and_which_did_not_run() {
        let content = ToolContent::with_images("left_click failed".into(), vec![image("a")]);
        let body = anthropic(batch(), content.stopped_after(0), true);
        let results = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(results[0]["content"], "left_click failed");
        for skipped in &results[1..] {
            assert_eq!(skipped["content"], COMPUTER.not_executed);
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
        let call = call(
            COMPUTER_TOOL_NAME,
            json!([{"action": "key", "text": "a"}, {"action": "dance"}]),
        );
        let body = anthropic(call, ToolContent::from("no").stopped_after(1), true);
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
        for (tools, features) in [
            (vec![], ModelFeatures::ALL),
            (tools().to_vec(), ModelFeatures::default()),
        ] {
            let request = AgentMessageRequest::new("m", 10, &messages, &tools);
            let mut body = serde_json::to_value(&request).unwrap();
            use_toolsets(&mut body, &request, features);
            let call = &body["messages"][0]["content"][0];
            assert_eq!(call["name"], "computer");
            assert!(call.get("toolset_name").is_none());
            assert_eq!(call["input"]["actions"].as_array().unwrap().len(), 3);
            assert!(call["input"].get(WIRE).is_none());
        }
    }

    #[test]
    fn the_browser_toolset_leaves_its_rules_and_dialogs_to_the_tool_beside_it() {
        let body = anthropic(batch(), "".into(), false);
        assert_eq!(body["tools"][2]["type"], BROWSER.kind);
        assert_eq!(
            body["tools"][2]["configs"]["file_upload"],
            json!({"enabled": true})
        );
        let beside = &body["tools"][1];
        let about = beside["description"].as_str().unwrap();
        assert!(about.contains("What browser does."), "{about}");
        assert_eq!(
            beside["input_schema"]["properties"]["accept_dialogs"]["type"],
            "boolean"
        );
        assert!(beside["input_schema"].get("required").is_none());

        // Alone, it stays Socium's own.
        let tools = [tool(BROWSER_TOOL_NAME)];
        let request = AgentMessageRequest::new("m", 10, &[], &tools);
        let mut body = serde_json::to_value(&request).unwrap();
        use_toolsets(&mut body, &request, ModelFeatures::ALL);
        assert_eq!(body["tools"][0]["name"], "browser");
    }

    #[test]
    fn an_action_on_tabs_is_answered_with_the_tabs_alone() {
        let call = call(
            BROWSER_TOOL_NAME,
            json!([
                {"action": "new_tab"},
                {"action": "left_click", "ref": "ref_2", "tab_id": 2},
                {"action": "switch_tab", "tab_id": 1},
            ]),
        );
        let lists = vec![
            vec![tab(1, "One", false), tab(2, "", true)],
            vec![tab(1, "On\ne", true), tab(2, "", false)],
        ];
        let content = ToolContent::from("all of it").with_tabs(lists);
        let body = anthropic(call, content, false);
        let calls = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(
            calls[1]["input"],
            json!({"target": {"type": "ref", "ref": "ref_2"}, "tab_id": "2"})
        );
        let results = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(
            results[0]["content"],
            json!([{
                "type": "browser_state",
                "tabs": [
                    {"tab_id": "1", "title": "One", "url": "https://1.test/"},
                    {"tab_id": "2", "title": "", "url": "https://2.test/", "active": true},
                ],
                "state_changes": [{"type": "tab_opened", "tab_id": "2"}],
            }])
        );
        assert_eq!(results[1]["content"][0]["text"], "all of it");
        let last = &results[2]["content"][0];
        assert_eq!(last["tabs"][0]["title"], "On e");
        assert_eq!(last["tabs"][0]["active"], true);
        assert!(last.get("state_changes").is_none());
    }

    #[test]
    fn tabs_that_are_unknown_or_too_many_still_make_a_valid_state() {
        let one = |actions: Value, lists: Vec<Vec<OpenTab>>| {
            let content = ToolContent::from("ok").with_tabs(lists);
            let body = anthropic(call(BROWSER_TOOL_NAME, actions), content, false);
            body["messages"][1]["content"][0]["content"].clone()
        };
        let unknown = one(json!([{"action": "switch_tab", "tab_id": 7}]), Vec::new());
        assert_eq!(
            unknown[0]["tabs"],
            json!([{"tab_id": "7", "title": "", "url": "about:blank", "active": true}])
        );
        let many = (1..=150).map(|id| tab(id, "", id == 150)).collect();
        let many = one(json!([{"action": "list_tabs"}]), vec![many]);
        let tabs = many[0]["tabs"].as_array().unwrap();
        assert_eq!(tabs.len(), MAX_TABS);
        assert_eq!(tabs.last().unwrap()["tab_id"], "150");
        assert_eq!(tabs.iter().filter(|tab| tab["active"] == true).count(), 1);
    }

    #[test]
    fn an_action_without_a_member_keeps_its_place() {
        let call = call(
            BROWSER_TOOL_NAME,
            json!([{"action": "on_dialog", "value": true}, {"action": "list_tabs"}, {"action": "find"}]),
        );
        let content = ToolContent::from("find failed")
            .with_tabs(vec![vec![tab(1, "", true)]])
            .stopped_after(2);
        let body = anthropic(call, content, true);
        let calls = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(calls[0]["name"], "wait");
        assert_eq!(calls[0]["input"], json!({"duration": 0}));
        let results = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(results[0]["content"][0]["text"], "OK");
        assert_eq!(results[1]["content"][0]["type"], "browser_state");
        assert_eq!(results[2]["content"], "find failed");
    }
}
